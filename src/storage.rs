//! Workspace persistence. Everything is stored as plain Postman-compatible JSON files:
//!   <data>/collections/<id>.postman_collection.json
//!   <data>/environments/<id>.postman_environment.json
//!   <data>/globals.json, history.json, settings.json, state.json, cookies.json
//! Data dir: `postmini-data` next to the executable (portable mode) if it exists,
//! else $POSTMINI_HOME, else the OS data dir (%APPDATA%\postmini on Windows).

use std::path::{Path, PathBuf};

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

pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

/// File names on Windows are not case sensitive
fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Read and parse a file. When it exists but cannot be parsed, a copy is kept next to it, because
/// the next save replaces the file with the defaults used instead.
fn read_or_keep<T>(path: &Path, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    let data = std::fs::read(path).ok()?;
    let r = std::str::from_utf8(&data).ok().and_then(parse);
    if r.is_none() && !data.is_empty() {
        let copy = format!("{}.damaged-{}", path.display(), chrono::Local::now().format("%Y%m%d-%H%M%S"));
        let _ = std::fs::write(copy, &data);
    }
    r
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

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(dir.join("collections"));
        let _ = std::fs::create_dir_all(dir.join("environments"));
        Store { dir }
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
                    if let Ok(t) = std::fs::read_to_string(e.path()) {
                        if let Ok(c) = crate::model::parse_collection(&t) {
                            if out.iter().any(|x: &Collection| x.id() == c.id()) {
                                continue;
                            }
                            // files dropped in manually (other name / missing ids): normalize to <id>.postman_collection.json
                            let canon = self.coll_path(c.id());
                            if !same_file(&canon, &e.path()) {
                                if self.save_collection(&c).is_ok() {
                                    let _ = std::fs::remove_file(e.path());
                                }
                            }
                            out.push(c);
                        }
                    }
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
                let Some(env) = std::fs::read_to_string(&p).ok().and_then(|t| Environment::parse(&t).ok()) else { continue };
                if out.iter().any(|x: &Environment| x.id == env.id) {
                    continue;
                }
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
        let mut e = e.clone();
        e.values.retain(|v| !v.key.is_empty());
        let s = serde_json::to_string_pretty(&e).map_err(|e| e.to_string())?;
        write_atomic(&self.env_path(&e.id), s.as_bytes()).map_err(|e| e.to_string())
    }
    pub fn delete_environment(&self, id: &str) {
        let _ = std::fs::remove_file(self.env_path(id));
    }

    pub fn load_globals(&self) -> Environment {
        read_or_keep(&self.dir.join("globals.json"), |t| Environment::parse(t).ok())
            .map(|mut g| {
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
        let mut g = g.clone();
        g.values.retain(|v| !v.key.is_empty());
        let s = serde_json::to_string_pretty(&g).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join("globals.json"), s.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn load<T: for<'de> Deserialize<'de> + Default>(&self, name: &str) -> T {
        read_or_keep(&self.dir.join(name), |t| serde_json::from_str(t).ok()).unwrap_or_default()
    }
    pub fn save<T: Serialize>(&self, name: &str, v: &T) -> Result<(), String> {
        let s = serde_json::to_string(v).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join(name), s.as_bytes()).map_err(|e| e.to_string())
    }
    pub fn load_settings(&self) -> Settings {
        self.load("settings.json")
    }
    pub fn save_settings(&self, s: &Settings) {
        if let Ok(t) = serde_json::to_string_pretty(s) {
            let _ = write_atomic(&self.dir.join("settings.json"), t.as_bytes());
        }
    }
    pub fn jar(&self) -> CookieJar {
        read_or_keep(&self.dir.join("cookies.json"), crate::http::jar_from_json).unwrap_or_else(crate::http::new_jar)
    }
    pub fn save_jar(&self, jar: &CookieJar) {
        if let Some(s) = crate::http::jar_to_json(jar) {
            let _ = write_atomic(&self.dir.join("cookies.json"), &s);
        }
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
        s.save_settings(&s.load_settings());
        s.save_jar(&s.jar());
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
}
