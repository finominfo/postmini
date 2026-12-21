//! Workspace persistence. Everything is stored as plain Postman-compatible JSON files:
//!   <data>/collections/<id>.postman_collection.json
//!   <data>/environments/<id>.postman_environment.json
//!   <data>/globals.json, history.json, settings.json, state.json, cookies.json
//! Data dir: `postmini-data` next to the executable (portable mode) if it exists,
//! else $POSTMINI_HOME, else the OS data dir (%APPDATA%\postmini on Windows).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use serde::{Deserialize, Serialize};

use crate::http::CookieJar;
use crate::model::{Collection, Environment, Request};
use crate::settings::Settings;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct HistoryEntry {
    pub id: String,
    pub time: String,
    pub name: String,
    pub method: String,
    pub url: String,
    pub status: u16,
    pub time_ms: f64,
    pub request: Request,
    /// the body was larger than `HISTORY_BODY_LIMIT` and is not in `request`
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub body_omitted: bool,
}

/// The history is kept in memory and rewritten at every send, so it does not store large bodies.
const HISTORY_BODY_LIMIT: usize = 256 * 1024;

impl HistoryEntry {
    pub fn drop_large_body(&mut self) {
        struct Count(usize);
        impl std::io::Write for Count {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0 += b.len();
                // the rest does not have to be serialized to know the answer
                if self.0 > HISTORY_BODY_LIMIT { Err(std::io::ErrorKind::Other.into()) } else { Ok(b.len()) }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        if self.request.body.as_ref().is_some_and(|b| serde_json::to_writer(Count(0), b).is_err()) {
            self.request.body = None;
            self.body_omitted = true;
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct State {
    pub active_env: Option<String>,
    #[serde(default)]
    pub open_tabs: Vec<String>,
    #[serde(default)]
    pub expanded: Vec<String>,
}

pub fn data_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            let p = d.join("postmini-data");
            if p.is_dir() {
                return p;
            }
        }
    }
    if let Ok(h) = std::env::var("POSTMINI_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("postmini")
}

/// The folder next to the executable: it moves between computers
fn is_portable(dir: &Path) -> bool {
    std::env::current_exe().is_ok_and(|e| e.parent().is_some_and(|d| d.join("postmini-data") == dir))
}

pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    // the files hold tokens and cookies: only for this user
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(data)?;
    // on the disk before the rename, otherwise a power loss can leave an empty file
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// Another running postmini would overwrite the files of this one and the other way round.
/// `Err` when there is one. The lock ends with the process, also after a crash.
pub fn lock(dir: &Path) -> Result<Option<std::fs::File>, String> {
    let _ = std::fs::create_dir_all(dir);
    // not every file system has locks: work without one there
    let Ok(f) = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(dir.join(".lock")) else { return Ok(None) };
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!("postmini is already running with the data directory {}.\n\nTwo windows would overwrite each other's changes. Use the one that is open, or set POSTMINI_HOME to another directory.", dir.display())),
        Err(std::fs::TryLockError::Error(_)) => Ok(None),
    }
}

/// File names on Windows are not case sensitive
fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}


pub fn safe_name(s: &str) -> String {
    let n: String = s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' || c == '.' { c } else { '_' }).collect();
    let n = n.trim().to_string();
    if n.is_empty() {
        "untitled".into()
    } else {
        n
    }
}

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
    portable: bool,
    /// encrypt secrets, see `secrets`
    protect: bool,
    /// files that could not be loaded, for the user
    problems: Arc<Mutex<Vec<String>>>,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        for d in ["collections", "environments"] {
            let _ = std::fs::create_dir_all(dir.join(d));
        }
        #[cfg(unix)]
        let _ = std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let portable = is_portable(&dir);
        Store { dir, portable, protect: !portable, problems: Default::default() }
    }

    /// Data that moves between computers cannot be tied to one account
    pub fn set_protect(&mut self, on: bool) {
        self.protect = on && !self.portable;
    }

    fn problem(&self, path: &Path, what: impl std::fmt::Display) {
        let name = path.strip_prefix(&self.dir).unwrap_or(path);
        self.problems.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{}: {what}", name.display()));
    }
    pub fn take_problems(&self) -> Vec<String> {
        std::mem::take(&mut *self.problems.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Read and parse a file. When it exists but cannot be parsed, a copy is kept next to it, because
    /// the next save replaces the file with the defaults used instead.
    fn read_or_keep<T>(&self, name: &str, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
        let path = self.dir.join(name);
        let data = std::fs::read(&path).ok()?;
        if data.is_empty() {
            return None;
        }
        let r = crate::secrets::open_file(data.clone()).and_then(|d| parse(std::str::from_utf8(&d).ok()?));
        if r.is_none() {
            let copy = format!("{name}.damaged-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
            let _ = write_atomic(&self.dir.join(&copy), &data);
            self.problem(&path, format!("cannot be read, it is damaged or was encrypted by another Windows account. Default values are used; the content was kept in {copy}"));
        }
        r
    }

    /// Write a file that only postmini reads
    fn write_private(&self, name: &str, data: Vec<u8>) -> Result<(), String> {
        let sealed = if self.protect { crate::secrets::seal_file(&data) } else { None };
        write_atomic(&self.dir.join(name), &sealed.unwrap_or(data)).map_err(|e| e.to_string())
    }

    fn open_secrets(&self, e: &mut Environment, path: &Path) {
        for v in &mut e.values {
            if let serde_json::Value::String(s) = &v.value {
                if crate::secrets::is_sealed(s) {
                    match crate::secrets::open_text(s) {
                        Some(t) => v.value = t.into(),
                        // stays as it is, so that saving does not destroy it
                        None => self.problem(path, format!("the secret variable \"{}\" was encrypted by another Windows account; enter its value again", v.key)),
                    }
                }
            }
        }
    }

    /// The form in which an environment is written
    fn stored(&self, e: &Environment) -> Environment {
        let mut e = e.clone();
        e.values.retain(|v| !v.key.is_empty());
        if self.protect {
            for v in e.values.iter_mut().filter(|v| v.kind == "secret") {
                if let Some(s) = v.value.as_str().and_then(crate::secrets::seal_text) {
                    v.value = s.into();
                }
            }
        }
        e
    }

    fn coll_path(&self, id: &str) -> PathBuf {
        self.dir.join("collections").join(format!("{}.postman_collection.json", safe_name(id)))
    }
    fn env_path(&self, id: &str) -> PathBuf {
        self.dir.join("environments").join(format!("{}.postman_environment.json", safe_name(id)))
    }

    pub fn load_collections(&self) -> Vec<Collection> {
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(self.dir.join("collections")) {
            for e in rd.flatten() {
                if e.path().extension().map(|x| x == "json").unwrap_or(false) {
                    let c = match std::fs::read_to_string(e.path()).map_err(|e| e.to_string()).and_then(|t| crate::model::parse_collection(&t)) {
                        Ok(c) => c,
                        Err(err) => {
                            self.problem(&e.path(), format!("not loaded: {err}. The file was not changed"));
                            continue;
                        }
                    };
                    if out.iter().any(|x: &Collection| x.id() == c.id()) {
                        self.problem(&e.path(), format!("not loaded: \"{}\" has the same id as another collection", c.info.name));
                        continue;
                    }
                    // files dropped in manually (other name / missing ids): normalize to <id>.postman_collection.json
                    let canon = self.coll_path(c.id());
                    if !same_file(&canon, &e.path()) && self.save_collection(&c).is_ok() {
                        let _ = std::fs::remove_file(e.path());
                    }
                    out.push(c);
                }
            }
        }
        out.sort_by(|a, b| a.info.name.to_lowercase().cmp(&b.info.name.to_lowercase()));
        out
    }
    pub fn save_collection(&self, c: &Collection) -> Result<(), String> {
        let s = serde_json::to_string_pretty(c).map_err(|e| e.to_string())?;
        write_atomic(&self.coll_path(c.id()), s.as_bytes()).map_err(|e| e.to_string())
    }
    pub fn delete_collection(&self, id: &str) {
        let _ = std::fs::rename(self.coll_path(id), self.dir.join(format!("deleted-{}.json", safe_name(id))));
    }

    pub fn load_environments(&self) -> Vec<Environment> {
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(self.dir.join("environments")) {
            let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
            // our own files first: they hold the saved edits when there is another copy with the same id
            files.sort_by_key(|p| !p.to_string_lossy().ends_with(".postman_environment.json"));
            for p in files {
                let mut env = match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|t| Environment::parse(&t)) {
                    Ok(e) => e,
                    Err(err) => {
                        self.problem(&p, format!("not loaded: {err}. The file was not changed"));
                        continue;
                    }
                };
                if out.iter().any(|x: &Environment| x.id == env.id) {
                    self.problem(&p, format!("not loaded: \"{}\" has the same id as another environment", env.name));
                    continue;
                }
                self.open_secrets(&mut env, &p);
                // as with collections: normalize to <id>.postman_environment.json, otherwise every save adds a copy
                if !same_file(&self.env_path(&env.id), &p) && self.save_environment(&env).is_ok() {
                    let _ = std::fs::remove_file(&p);
                }
                out.push(env);
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        out
    }
    pub fn save_environment(&self, e: &Environment) -> Result<(), String> {
        let e = self.stored(e);
        let s = serde_json::to_string_pretty(&e).map_err(|e| e.to_string())?;
        write_atomic(&self.env_path(&e.id), s.as_bytes()).map_err(|e| e.to_string())
    }
    pub fn delete_environment(&self, id: &str) {
        let _ = std::fs::remove_file(self.env_path(id));
    }

    pub fn load_globals(&self) -> Environment {
        self.read_or_keep("globals.json", |t| Environment::parse(t).ok())
            .map(|mut g| {
                self.open_secrets(&mut g, &self.dir.join("globals.json"));
                g.scope = "globals".into();
                g
            })
            .unwrap_or_else(|| {
                let mut g = Environment::new("Globals");
                g.scope = "globals".into();
                g
            })
    }
    pub fn save_globals(&self, g: &Environment) -> Result<(), String> {
        let g = self.stored(g);
        let s = serde_json::to_string_pretty(&g).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join("globals.json"), s.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn load<T: for<'de> Deserialize<'de> + Default>(&self, name: &str) -> T {
        self.read_or_keep(name, |t| serde_json::from_str(t).ok()).unwrap_or_default()
    }
    pub fn save<T: Serialize>(&self, name: &str, v: &T) -> Result<(), String> {
        self.write_private(name, serde_json::to_vec(v).map_err(|e| e.to_string())?)
    }
    pub fn load_settings(&self) -> Settings {
        let mut s: Settings = self.load("settings.json");
        match crate::secrets::open_text(&s.proxy.url) {
            Some(u) => s.proxy.url = u,
            None => {
                s.proxy.url.clear();
                self.problem(&self.dir.join("settings.json"), "the proxy address was encrypted by another Windows account; enter it again");
            }
        }
        s
    }
    pub fn save_settings(&self, s: &Settings) -> Result<(), String> {
        let mut s = s.clone();
        // the address can contain a password
        if self.protect && s.proxy.url.contains('@') {
            if let Some(u) = crate::secrets::seal_text(&s.proxy.url) {
                s.proxy.url = u;
            }
        }
        let t = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join("settings.json"), t.as_bytes()).map_err(|e| e.to_string())
    }
    pub fn jar(&self) -> CookieJar {
        self.read_or_keep("cookies.json", crate::http::jar_from_json).unwrap_or_else(crate::http::new_jar)
    }
    pub fn save_jar(&self, jar: &CookieJar) -> Result<(), String> {
        self.write_private("cookies.json", crate::http::jar_to_json(jar).ok_or("the cookies cannot be converted")?)
    }
}

// ------------------------------------------------------------------ saving in the background

/// What a job writes. A newer job for the same thing replaces the waiting one.
#[derive(Clone, PartialEq, Debug)]
pub enum Saved {
    Collection(String),
    Environment(String),
    Globals,
    History,
    State,
    Tabs,
    Cookies,
    Settings,
}

type Job = Box<dyn FnOnce(&Store) -> Result<(), String> + Send>;

#[derive(Default)]
struct Queue {
    /// at most one job per thing, so it cannot grow
    waiting: Vec<(Saved, Store, Job)>,
    running: bool,
    finished: Vec<(Saved, Result<(), String>)>,
    exit: bool,
}

/// Writes the files on its own thread: serializing and writing a large collection takes longer than
/// a frame. The jobs run one after the other, in the order in which they were added.
pub struct Saver {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    /// false when the thread could not be started: then `add` writes at once
    background: bool,
}

impl Saver {
    /// `wake` is called when results are waiting in `finished`.
    pub fn new(wake: impl Fn() + Send + 'static) -> Self {
        let shared: Arc<(Mutex<Queue>, Condvar)> = Default::default();
        let s2 = shared.clone();
        let background = std::thread::Builder::new().name("save".into()).spawn(move || {
            let (q, cv) = &*s2;
            let mut g = q.lock().unwrap();
            loop {
                if g.waiting.is_empty() {
                    if g.exit {
                        return;
                    }
                    g = cv.wait(g).unwrap();
                    continue;
                }
                let (what, store, job) = g.waiting.remove(0);
                g.running = true;
                drop(g);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&store))).unwrap_or_else(|_| Err("internal error".into()));
                g = q.lock().unwrap();
                g.running = false;
                g.finished.push((what, r));
                cv.notify_all();
                wake();
            }
        }).is_ok();
        Saver { shared, background }
    }

    pub fn add(&self, store: &Store, what: Saved, job: impl FnOnce(&Store) -> Result<(), String> + Send + 'static) {
        let mut g = self.shared.0.lock().unwrap();
        if !self.background {
            g.finished.push((what, job(store)));
            return;
        }
        g.waiting.retain(|w| w.0 != what);
        g.waiting.push((what, store.clone(), Box::new(job)));
        self.shared.1.notify_all();
    }

    pub fn finished(&self) -> Vec<(Saved, Result<(), String>)> {
        std::mem::take(&mut self.shared.0.lock().unwrap().finished)
    }

    /// Wait until everything is written, before the program ends.
    pub fn flush(&self) {
        let (q, cv) = &*self.shared;
        let _done = cv.wait_while(q.lock().unwrap(), |g| g.running || !g.waiting.is_empty()).unwrap();
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().exit = true;
        self.shared.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp_store() -> Store {
        Store::new(std::env::temp_dir().join(format!("postmini-test-{}", crate::model::new_id())))
    }
    /// An environment file dropped in under another name must not come back as a second copy.
    #[test]
    fn environment_files_are_normalized() {
        let s = temp_store();
        std::fs::write(s.dir.join("environments/mine.json"), r#"{"id":"e1","name":"E","values":[]}"#).unwrap();
        std::fs::write(s.dir.join("environments/noid.json"), r#"{"name":"N","values":[]}"#).unwrap();
        std::fs::write(s.dir.join("environments/e1.postman_environment.tmp"), r#"{"id":"e1","name":"E","values":[]}"#).unwrap();
        let envs = s.load_environments();
        assert_eq!(envs.len(), 2);
        for e in &envs {
            s.save_environment(e).unwrap();
        }
        assert_eq!(s.load_environments().len(), 2);
        for e in &envs {
            s.delete_environment(&e.id);
        }
        assert!(s.load_environments().is_empty());
    }

    /// Unreadable files used to be replaced by defaults on the next save, which lost their content.
    #[test]
    fn damaged_files_are_kept_aside() {
        let s = temp_store();
        for f in ["globals.json", "settings.json", "cookies.json", "history.json"] {
            std::fs::write(s.dir.join(f), "{ damaged").unwrap();
        }
        s.save_globals(&s.load_globals()).unwrap();
        s.save_settings(&s.load_settings()).unwrap();
        s.save_jar(&s.jar()).unwrap();
        s.save("history.json", &s.load::<Vec<HistoryEntry>>("history.json")).unwrap();
        for f in ["globals.json", "settings.json", "cookies.json", "history.json"] {
            let kept = std::fs::read_dir(&s.dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(f) && std::fs::read_to_string(e.path()).unwrap() == "{ damaged");
            assert!(kept, "{f}");
        }
    }

    /// On Windows both names are the same file, so it must not be removed after it was "moved".
    #[test]
    fn names_differing_only_in_case_are_the_same_file() {
        assert!(same_file(Path::new("C:\\d\\ABC.postman_collection.json"), Path::new("C:\\d\\abc.postman_collection.json")));
        assert!(!same_file(Path::new("a.json"), Path::new("b.json")));
    }

    #[test]
    fn history_does_not_keep_large_bodies() {
        let entry = |len: usize| {
            let mut e = HistoryEntry { request: Request { body: Some(crate::model::Body { mode: "raw".into(), raw: Some("x".repeat(len)), ..Default::default() }), ..Default::default() }, ..Default::default() };
            e.drop_large_body();
            e
        };
        assert!(entry(200 * 1024).request.body.is_some());
        let big = entry(1024 * 1024);
        assert!(big.request.body.is_none() && big.body_omitted);
    }

    #[test]
    fn unreadable_collections_and_environments_are_reported() {
        let s = temp_store();
        s.save_collection(&Collection::new("good")).unwrap();
        for f in ["collections/bad.json", "environments/bad.json"] {
            std::fs::write(s.dir.join(f), "{ damaged").unwrap();
        }
        let twin = std::fs::read(s.coll_path(s.load_collections()[0].id())).unwrap();
        s.take_problems();
        std::fs::write(s.dir.join("collections/twin.json"), twin).unwrap();
        assert_eq!((s.load_collections().len(), s.load_environments().len()), (1, 0));
        let p = s.take_problems();
        assert!(p.len() == 3 && p.iter().filter(|x| x.contains("bad.json")).count() == 2 && p.iter().any(|x| x.contains("same id")), "{p:?}");
        assert_eq!(std::fs::read_to_string(s.dir.join("collections/bad.json")).unwrap(), "{ damaged");
        assert!(s.take_problems().is_empty());
    }

    #[test]
    fn only_one_instance_uses_a_directory() {
        let dir = temp_store().dir;
        let first = lock(&dir).unwrap();
        assert!(first.is_some());
        assert!(lock(&dir).unwrap_err().contains("already running"));
        drop(first);
        assert!(lock(&dir).unwrap().is_some());
    }

    fn all_files(d: &Path) -> String {
        std::fs::read_dir(d).unwrap().flatten().map(|e| if e.path().is_dir() { all_files(&e.path()) } else { String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).into_owned() }).collect()
    }

    #[test]
    fn secrets_are_not_stored_as_plain_text() {
        let mut s = temp_store();
        let mut e = Environment::new("E");
        for (k, kind) in [("token", "secret"), ("host", "default")] {
            let mut v = crate::model::EnvVar::new(k, &format!("s3cret-{k}"));
            v.kind = kind.into();
            e.values.push(v);
        }
        let jar = crate::http::new_jar();
        jar.lock().unwrap().parse("sid=s3cret-cookie", &url::Url::parse("http://example.com/").unwrap()).unwrap();
        let settings = Settings { proxy: crate::http::ProxyCfg { url: "http://u:s3cret-proxy@p:1".into(), ..Default::default() }, ..Default::default() };
        let hist = vec![HistoryEntry { url: "http://h/?key=s3cret-history".into(), ..Default::default() }];
        let save = |s: &Store| {
            s.save_environment(&e).unwrap();
            s.save_globals(&e).unwrap();
            s.save_jar(&jar).unwrap();
            s.save_settings(&settings).unwrap();
            s.save("history.json", &hist).unwrap();
        };
        let check = |s: &Store| {
            let values = |e: &Environment| e.values.iter().map(|v| v.value.as_str().unwrap().to_string()).collect::<Vec<_>>();
            assert_eq!(values(&s.load_environments()[0]), ["s3cret-token", "s3cret-host"]);
            assert_eq!(values(&s.load_globals()), ["s3cret-token", "s3cret-host"]);
            assert_eq!(crate::http::list_cookies(&s.jar())[0].value, "s3cret-cookie");
            assert_eq!(s.load_settings().proxy.url, settings.proxy.url);
            assert_eq!(s.load::<Vec<HistoryEntry>>("history.json")[0].url, hist[0].url);
            assert!(s.take_problems().is_empty());
        };
        save(&s);
        let t = all_files(&s.dir);
        assert!(t.contains("s3cret-host") && !["token", "cookie", "proxy", "history"].iter().any(|k| t.contains(&format!("s3cret-{k}"))), "{t}");
        check(&s);
        // switched off: plain again, and files of both kinds can be read
        s.set_protect(false);
        check(&s);
        save(&s);
        assert!(all_files(&s.dir).contains("s3cret-token"));
        check(&s);
    }

    /// Data of another Windows account: nothing is destroyed, and the user is told
    #[test]
    fn foreign_secrets_are_kept() {
        let s = temp_store();
        std::fs::write(s.dir.join("environments/e1.postman_environment.json"), r#"{"id":"e1","name":"E","values":[{"key":"k","value":"postmini-protected:AAAA","type":"secret"}]}"#).unwrap();
        std::fs::write(s.dir.join("cookies.json"), "postmini-protected:other").unwrap();
        let e = s.load_environments();
        s.save_environment(&e[0]).unwrap();
        s.jar();
        assert_eq!(s.take_problems().len(), 2);
        let t = all_files(&s.dir.join("environments"));
        assert!(t.contains("postmini-protected:AAAA"));
        assert!(std::fs::read_dir(&s.dir).unwrap().flatten().any(|f| f.file_name().to_string_lossy().starts_with("cookies.json.damaged-")));
    }

    #[cfg(unix)]
    #[test]
    fn files_are_readable_only_for_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let s = temp_store();
        s.save("history.json", &1).unwrap();
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(s.dir.clone()), mode(s.dir.join("history.json"))), (0o700, 0o600));
    }

    #[test]
    fn saver_keeps_the_order_and_drops_outdated_jobs() {
        let s = temp_store();
        let saver = Saver::new(|| ());
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let written = Arc::new(Mutex::new(vec![]));
        saver.add(&s, Saved::Globals, move |_| {
            wait.recv().unwrap();
            Err("disk full".into())
        });
        for i in 0..100 {
            let w = written.clone();
            saver.add(&s, Saved::History, move |_| {
                w.lock().unwrap().push(i);
                Ok(())
            });
        }
        let c = Collection::new("c");
        let id = c.id().to_string();
        saver.add(&s, Saved::Tabs, |_| panic!("bug"));
        saver.add(&s, Saved::Collection(id.clone()), move |s| s.save_collection(&c));
        saver.add(&s, Saved::Collection(id.clone()), move |s| {
            s.delete_collection(&id);
            Ok(())
        });
        go.send(()).unwrap();
        saver.flush();
        assert_eq!(*written.lock().unwrap(), [99]);
        assert!(s.load_collections().is_empty());
        let r = saver.finished();
        assert!(r.len() == 4 && r[0] == (Saved::Globals, Err("disk full".into())) && r[1].1.is_ok() && r[2] == (Saved::Tabs, Err("internal error".into())) && r[3].1.is_ok(), "{r:?}");
    }
}
