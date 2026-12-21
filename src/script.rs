//! Script sandbox: runs pre-request / test scripts in QuickJS with a Postman-compatible `pm` API.
//! A runtime is created per execution and dropped afterwards, so it costs no memory when idle.

use std::time::{Duration, Instant};

use rquickjs::{Coerced, Context, Function, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::http::{CookieJar, HttpResponse};
use crate::settings::Settings;
use crate::vars::{dynamic_variable, VarContext};

const PRELUDE: &str = include_str!("../js/prelude.js");

fn lib_source(name: &str) -> Option<&'static str> {
    Some(match name {
        "chai" => include_str!("../js/lib/chai.min.js"),
        "lodash" => include_str!("../js/lib/lodash.min.js"),
        "crypto-js" => include_str!("../js/lib/crypto-js.min.js"),
        "moment" => include_str!("../js/lib/moment.min.js"),
        "ajv" => include_str!("../js/lib/ajv.min.js"),
        "tv4" => include_str!("../js/lib/tv4.min.js"),
        _ => return None,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TestResult {
    pub name: String,
    pub passed: bool,
    #[serde(default)]
    pub skipped: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ScriptResult {
    pub tests: Vec<TestResult>,
    pub console: Vec<(String, String)>,
    pub errors: Vec<String>,
    /// Some(None) => setNextRequest(null) i.e. stop the run
    pub next: Option<Option<String>>,
    pub skip: bool,
    pub request: Option<Value>,
    pub visualizer: Option<Value>,
    /// the body given in `ScriptRun`
    pub body: Vec<u8>,
}

pub struct ScriptRun<'a> {
    pub event: &'a str,
    pub scripts: &'a [(String, String)],
    pub request: Value,
    pub response: Option<Value>,
    /// The response body. It is lent to the script and handed back in the result: scripts read it
    /// through functions, so that a large body is not copied several times for nothing.
    pub body: Vec<u8>,
    pub cookies: Value,
    pub info: Value,
    pub settings: &'a Settings,
    pub jar: Option<CookieJar>,
}

fn is_binary(ct: &str) -> bool {
    !(ct.is_empty() || ct.contains("json") || ct.contains("text") || ct.contains("xml") || ct.contains("javascript") || ct.contains("html") || ct.contains("x-www-form-urlencoded"))
}

/// Response representation passed to scripts (pm.response), without the body
pub fn response_json(r: &HttpResponse) -> Value {
    let headers: Vec<Value> = r.headers.iter().map(|(k, v)| json!({"key": k, "value": v})).collect();
    json!({
        "code": r.status,
        "status": r.reason,
        "header": headers,
        "responseTime": r.timings.total_ms.round() as i64,
        "responseSize": r.body.len(),
        "cookies": parse_set_cookies(r),
    })
}

fn base64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

pub fn parse_set_cookies(r: &HttpResponse) -> Value {
    let host = crate::http::parse_url(&r.sent.url, false).map(|u| u.host).unwrap_or_default();
    let list: Vec<Value> = r
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .filter_map(|(_, v)| cookie::Cookie::parse(v.clone()).ok())
        .map(|c| {
            json!({
                "name": c.name(), "value": c.value(),
                "domain": c.domain().map(|d| d.to_string()).unwrap_or_else(|| host.clone()),
                "path": c.path().unwrap_or("/"),
                "expires": c.expires_datetime().map(|t| t.to_string()),
                "httpOnly": c.http_only().unwrap_or(false), "secure": c.secure().unwrap_or(false)
            })
        })
        .collect();
    Value::Array(list)
}

fn vars_json(v: &VarContext) -> Value {
    json!({
        "locals": v.locals.to_json(),
        "data": v.data.to_json(),
        "environment": v.environment.to_json(),
        "envName": v.env_name,
        "collection": v.collection.to_json(),
        "globals": v.globals.to_json(),
    })
}

/// Returns the response without its body, and the body
fn native_send(def: &str, settings: &Settings, jar: Option<CookieJar>) -> Result<(Value, Vec<u8>), String> {
    let r: crate::model::Request = serde_json::from_str(def).map_err(|e| format!("Invalid request: {e}"))?;
    let empty = VarContext::default();
    let auth = r.auth.clone();
    let prepared = crate::prepare::prepare(&r, auth.as_ref(), &empty, &serde_json::Map::new(), settings, jar)?;
    let resp = crate::prepare::send(&prepared)?;
    let mut v = response_json(&resp);
    if is_binary(&resp.content_type()) {
        v["bodyBase64"] = Value::String(base64(&resp.body));
    }
    Ok((v, resp.body))
}

fn native_jar(op: &str, args: &str, jar: &Option<CookieJar>) -> String {
    let Some(jar) = jar else { return json!({"error": "Cookie jar is not available"}).to_string() };
    let a: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let url_s = a.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
    let url_s = if url_s.contains("://") { url_s } else { format!("https://{url_s}") };
    let Ok(u) = url::Url::parse(&url_s) else { return json!({"error": format!("Invalid URL: {url_s}")}).to_string() };
    let name = a.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
    let mut store = jar.lock().unwrap();
    match op {
        "get" => {
            let v = store.get_request_values(&u).find(|(n, _)| *n == name).map(|(_, v)| v.to_string());
            json!({ "result": v }).to_string()
        }
        "getAll" => {
            let all: Vec<Value> = store.matches(&u).iter().map(|c| json!({"name": c.name(), "value": c.value(), "path": &*c.path, "domain": u.host_str(), "httpOnly": c.http_only().unwrap_or(false), "secure": c.secure().unwrap_or(false)})).collect();
            json!({ "result": all }).to_string()
        }
        "set" => {
            let value = a.get("value").and_then(|n| n.as_str()).unwrap_or("");
            let mut s = format!("{name}={value}");
            if let Some(p) = a.get("path").and_then(|p| p.as_str()) {
                s.push_str(&format!("; Path={p}"));
            } else {
                s.push_str("; Path=/");
            }
            if let Some(d) = a.get("domain").and_then(|p| p.as_str()) {
                s.push_str(&format!("; Domain={d}"));
            }
            if a.get("httpOnly").and_then(|p| p.as_bool()).unwrap_or(false) {
                s.push_str("; HttpOnly");
            }
            if a.get("secure").and_then(|p| p.as_bool()).unwrap_or(false) {
                s.push_str("; Secure");
            }
            match store.parse(&s, &u) {
                Ok(_) => json!({"result": {"name": name, "value": value}}).to_string(),
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        "unset" | "clear" => {
            let host = u.host_str().unwrap_or("").to_string();
            let victims: Vec<(String, String, String)> = store
                .matches(&u)
                .iter()
                .filter(|c| op == "clear" || c.name() == name)
                .map(|c| {
                    let d = match &c.domain {
                        cookie_store::CookieDomain::HostOnly(h) | cookie_store::CookieDomain::Suffix(h) => h.clone(),
                        _ => host.clone(),
                    };
                    (d, c.path.to_string(), c.name().to_string())
                })
                .collect();
            for (d, p, n) in victims {
                store.remove(&d, &p, &n);
            }
            json!({"result": null}).to_string()
        }
        _ => json!({"error": "unknown op"}).to_string(),
    }
}

fn too_large(ctx: &rquickjs::Ctx) -> rquickjs::Error {
    let _ = ctx.catch();
    rquickjs::Exception::throw_message(ctx, "The response is too large for a script (memory limit of scripts: 256 MB)")
}

/// pm.response.json(): parsed directly from the received bytes, without a JavaScript string of the text.
fn body_json<'js>(ctx: &rquickjs::Ctx<'js>, body: &[u8]) -> rquickjs::Result<rquickjs::Value<'js>> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim_start_matches('\u{feff}');
    if text.contains('\0') {
        return Err(rquickjs::Exception::throw_syntax(ctx, "unexpected character: NUL"));
    }
    match ctx.json_parse(text) {
        Err(rquickjs::Error::Exception) => {
            let e = ctx.catch();
            let msg = e.as_exception().and_then(|x| x.message());
            if msg.as_deref().is_none_or(|m| m.contains("out of memory")) {
                return Err(too_large(ctx));
            }
            Err(ctx.throw(e))
        }
        r => r,
    }
}

fn js_err(ctx: &rquickjs::Ctx, e: rquickjs::Error) -> String {
    if let rquickjs::Error::Exception = e {
        let v = ctx.catch();
        if let Some(ex) = v.as_exception() {
            let msg = ex.message().unwrap_or_default();
            let name: String = ex.get::<_, Option<String>>("name").ok().flatten().unwrap_or_else(|| "Error".into());
            if msg.contains("interrupted") {
                return "Script execution timed out".into();
            }
            return format!("{name}: {msg}");
        }
        return v.get::<Coerced<String>>().map(|c| c.0).unwrap_or_else(|_| "Unknown error".into());
    }
    e.to_string()
}

pub fn has_code(scripts: &[(String, String)]) -> bool {
    scripts.iter().any(|(_, c)| {
        c.lines().any(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("//")
        })
    })
}

struct NativeEnv {
    settings: Settings,
    jar: Option<CookieJar>,
    /// body of pm.response
    body: Vec<u8>,
    /// body of the last pm.sendRequest, until the script has taken it
    sent: Vec<u8>,
    /// files that pm.sendRequest was not allowed to read
    denied: Vec<String>,
}

fn js_text<'js>(ctx: &rquickjs::Ctx<'js>, b: &[u8]) -> rquickjs::Result<rquickjs::Value<'js>> {
    rquickjs::String::from_str(ctx.clone(), &String::from_utf8_lossy(b)).map(|s| s.into_value()).map_err(|_| too_large(ctx))
}

/// Tells the compiler that the result of `f` belongs to the context it gets
fn native<F: for<'js> Fn(rquickjs::Ctx<'js>) -> rquickjs::Result<rquickjs::Value<'js>>>(f: F) -> F {
    f
}

/// A QuickJS runtime + context with the prelude and libraries loaded, reused for
/// all script executions on the same thread (like postman-sandbox's persistent context).
struct Engine {
    rt: Runtime,
    ctx: Context,
    deadline: Arc<AtomicU64>,
    epoch: Instant,
    env: Rc<RefCell<NativeEnv>>,
}

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

thread_local! {
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
}

impl Engine {
    fn new() -> Result<Engine, String> {
        let rt = Runtime::new().map_err(|e| format!("Cannot create JS runtime: {e}"))?;
        rt.set_memory_limit(256 * 1024 * 1024);
        // must stay well below the native stack: spawned threads have 2 MB, the main thread on Windows 1 MB
        rt.set_max_stack_size(512 * 1024);
        let epoch = Instant::now();
        let deadline = Arc::new(AtomicU64::new(u64::MAX));
        let d2 = deadline.clone();
        rt.set_interrupt_handler(Some(Box::new(move || epoch.elapsed().as_millis() as u64 > d2.load(Ordering::Relaxed))));
        let ctx = Context::full(&rt).map_err(|e| format!("Cannot create JS context: {e}"))?;
        let env = Rc::new(RefCell::new(NativeEnv { settings: Settings::default(), jar: None, body: vec![], sent: vec![], denied: vec![] }));
        let e2 = env.clone();
        let e3 = env.clone();
        let (e4, e5, e6, e7) = (env.clone(), env.clone(), env.clone(), env.clone());
        let d3 = deadline.clone();
        let d4 = deadline.clone();
        ctx.with(|ctx| -> Result<(), String> {
            let g = ctx.globals();
            let m = |e: rquickjs::Error| e.to_string();
            g.set("__dyn", Function::new(ctx.clone(), |name: String| -> Option<String> { dynamic_variable(&name) }).map_err(m)?).map_err(m)?;
            g.set("__lib", Function::new(ctx.clone(), |name: String| -> Option<String> { lib_source(&name).map(|s| s.to_string()) }).map_err(m)?).map_err(m)?;
            g.set(
                "__sleep",
                Function::new(ctx.clone(), move |ms: f64| {
                    let left = d3.load(Ordering::Relaxed).saturating_sub(epoch.elapsed().as_millis() as u64);
                    std::thread::sleep(Duration::from_millis((ms.max(0.0) as u64).min(left)));
                })
                .map_err(m)?,
            )
            .map_err(m)?;
            g.set(
                "__send",
                Function::new(ctx.clone(), move |def: String| -> String {
                    let (mut s, j) = {
                        let e = e2.borrow();
                        (e.settings.clone(), e.jar.clone())
                    };
                    let left = d4.load(Ordering::Relaxed).saturating_sub(epoch.elapsed().as_millis() as u64).max(1);
                    s.timeout_ms = if s.timeout_ms == 0 { left } else { s.timeout_ms.min(left) };
                    match native_send(&def, &s, j) {
                        Ok((v, body)) => {
                            e2.borrow_mut().sent = body;
                            v.to_string()
                        }
                        Err(e) => {
                            if crate::prepare::denied_file(&e).is_some() {
                                e2.borrow_mut().denied.push(e.clone());
                            }
                            json!({ "error": e }).to_string()
                        }
                    }
                })
                .map_err(m)?,
            )
            .map_err(m)?;
            g.set(
                "__jar",
                Function::new(ctx.clone(), move |op: String, args: String| -> String {
                    let j = e3.borrow().jar.clone();
                    native_jar(&op, &args, &j)
                })
                .map_err(m)?,
            )
            .map_err(m)?;
            g.set("__sentBody", Function::new(ctx.clone(), native(move |ctx| js_text(&ctx, &std::mem::take(&mut e4.borrow_mut().sent)))).map_err(m)?).map_err(m)?;
            g.set("__body", Function::new(ctx.clone(), native(move |ctx| js_text(&ctx, &e5.borrow().body))).map_err(m)?).map_err(m)?;
            g.set("__bodyBase64", Function::new(ctx.clone(), move || -> String { base64(&e6.borrow().body) }).map_err(m)?).map_err(m)?;
            g.set("__bodyJson", Function::new(ctx.clone(), native(move |ctx| body_json(&ctx, &e7.borrow().body))).map_err(m)?).map_err(m)?;
            ctx.eval::<(), _>(PRELUDE).map_err(|e| format!("prelude: {}", js_err(&ctx, e)))?;
            ctx.eval::<(), _>(
                "globalThis.__base = new Set(Object.getOwnPropertyNames(globalThis));\
                 globalThis.__clean = function () { Object.getOwnPropertyNames(globalThis).forEach(function (k) { if (!__base.has(k) && k.indexOf('__') !== 0) { try { delete globalThis[k]; } catch (e) {} } }); };",
            )
            .map_err(|e| js_err(&ctx, e))?;
            Ok(())
        })?;
        Ok(Engine { rt, ctx, deadline, epoch, env })
    }

    fn drain(&self) {
        loop {
            while self.rt.is_job_pending() {
                if self.timed_out() {
                    return;
                }
                let _ = self.rt.execute_pending_job();
            }
            let more = self.ctx.with(|ctx| ctx.eval::<bool, _>("__runNextTimer()").unwrap_or(false));
            if !more || self.timed_out() {
                break;
            }
        }
    }

    fn timed_out(&self) -> bool {
        self.epoch.elapsed().as_millis() as u64 > self.deadline.load(Ordering::Relaxed)
    }
}

/// Execute scripts and write back variable changes into `vars`.
pub fn run(mut run: ScriptRun, vars: &mut VarContext) -> ScriptResult {
    let mut result = ScriptResult::default();
    if !has_code(run.scripts) {
        result.body = run.body;
        return result;
    }
    ENGINE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            match Engine::new() {
                Ok(e) => *slot = Some(e),
                Err(e) => {
                    result.errors.push(e);
                    result.body = std::mem::take(&mut run.body);
                    return;
                }
            }
        }
        let engine = slot.as_ref().unwrap();
        let ok = run_in(engine, &mut run, vars, &mut result);
        engine.deadline.store(u64::MAX, Ordering::Relaxed);
        {
            let mut env = engine.env.borrow_mut();
            result.body = std::mem::take(&mut env.body);
            env.sent = vec![];
            for e in env.denied.drain(..) {
                result.console.push(("error".into(), format!("pm.sendRequest: {e}")));
            }
        }
        if !ok {
            // timed out / broken: start fresh next time
            *slot = None;
        }
    });
    result
}

fn run_in(engine: &Engine, run: &mut ScriptRun, vars: &mut VarContext, result: &mut ScriptResult) -> bool {
    let timeout_ms = if run.settings.script_timeout_ms == 0 { 600_000 } else { run.settings.script_timeout_ms };
    engine.deadline.store(engine.epoch.elapsed().as_millis() as u64 + timeout_ms, Ordering::Relaxed);
    {
        let mut env = engine.env.borrow_mut();
        env.settings = run.settings.clone();
        env.jar = run.jar.clone();
        env.body = std::mem::take(&mut run.body);
        env.denied.clear();
    }
    let ctx_json = json!({
        "vars": vars_json(vars),
        "request": run.request,
        "response": run.response,
        "cookies": run.cookies,
        "info": run.info,
    })
    .to_string();
    let setup = engine.ctx.with(|ctx| -> Result<(), String> {
        ctx.eval::<(), _>("__clean();").map_err(|e| js_err(&ctx, e))?;
        ctx.globals().set("__ctxJson", ctx_json.as_str()).map_err(|e| e.to_string())?;
        ctx.eval::<(), _>("globalThis.__ctx = JSON.parse(globalThis.__ctxJson); delete globalThis.__ctxJson; __setup(globalThis);").map_err(|e| js_err(&ctx, e))?;
        Ok(())
    });
    if let Err(e) = setup {
        result.errors.push(e);
        return false;
    }
    let mut healthy = true;
    for (name, code) in run.scripts.iter() {
        if code.trim().is_empty() {
            continue;
        }
        let wrapped = format!("(async function () {{\n{}\n}})().catch(__reportError);", code);
        let r = engine.ctx.with(|ctx| ctx.eval::<(), _>(wrapped.as_str()).map_err(|e| js_err(&ctx, e)));
        if let Err(e) = r {
            result.errors.push(format!("{e} (in {} {})", name, run.event));
        }
        engine.drain();
        if engine.timed_out() {
            result.errors.push(format!("Script execution timed out after {timeout_ms} ms"));
            healthy = false;
            break;
        }
    }
    if !healthy {
        engine.deadline.store(u64::MAX, Ordering::Relaxed);
    }
    let out: Result<String, String> = engine.ctx.with(|ctx| ctx.eval::<String, _>("__finish()").map_err(|e| js_err(&ctx, e)));
    match out {
        Ok(s) => {
            let v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
            if let Some(t) = v.get("tests") {
                result.tests = serde_json::from_value(t.clone()).unwrap_or_default();
            }
            if let Some(Value::Array(c)) = v.get("console") {
                for e in c {
                    if let Some(a) = e.as_array() {
                        result.console.push((a.first().and_then(|x| x.as_str()).unwrap_or("log").into(), a.get(1).and_then(|x| x.as_str()).unwrap_or("").into()));
                    }
                }
            }
            if let Some(Value::Array(es)) = v.get("errors") {
                for e in es {
                    result.errors.push(e.as_str().unwrap_or("").to_string());
                }
            }
            result.skip = v.get("skip").and_then(|s| s.as_bool()).unwrap_or(false);
            if let Some(n) = v.get("next") {
                result.next = Some(n.as_str().map(|s| s.to_string()));
            }
            if let Some(vz) = v.get("visualizer").filter(|v| !v.is_null()) {
                result.visualizer = Some(vz.clone());
            }
            result.request = v.get("request").cloned();
            if let Some(vs) = v.get("vars") {
                vars.locals.update_from_json(&vs["locals"]);
                vars.environment.update_from_json(&vs["environment"]);
                vars.collection.update_from_json(&vs["collection"]);
                vars.globals.update_from_json(&vs["globals"]);
            }
        }
        Err(e) => {
            result.errors.push(format!("finish: {e}"));
            healthy = false;
        }
    }
    // release per-run memory (response bodies etc.)
    let _ = engine.ctx.with(|ctx| ctx.eval::<(), _>("globalThis.__ctx = undefined; globalThis.pm = undefined;"));
    engine.rt.run_gc();
    healthy
}

/// Apply a request modified by a pre-request script back to the model.
pub fn apply_request_changes(r: &mut crate::model::Request, before: &Value, after: &Value) {
    if before == after {
        return;
    }
    if before.get("method") != after.get("method") {
        if let Some(m) = after.get("method").and_then(|m| m.as_str()) {
            r.method = m.to_string();
        }
    }
    if before.get("url") != after.get("url") {
        if let Some(u) = after.get("url").and_then(|m| m.as_str()) {
            r.url.raw = u.to_string();
            r.url.sync_from_raw();
        }
    }
    if before.get("header") != after.get("header") {
        if let Some(h) = after.get("header") {
            r.header = serde_json::from_value(h.clone()).unwrap_or_default();
        }
    }
    if before.get("body") != after.get("body") {
        if let Some(b) = after.get("body") {
            let mut nb: crate::model::Body = serde_json::from_value(b.clone()).unwrap_or_default();
            if let Some(old) = &r.body {
                if nb.options.is_none() {
                    nb.options = old.options.clone();
                }
            }
            r.body = Some(nb);
        }
    }
    if before.get("auth") != after.get("auth") {
        if let Some(a) = after.get("auth") {
            r.auth = serde_json::from_value(a.clone()).ok();
        }
    }
}

/// Request JSON as seen by scripts (pm.request)
pub fn request_json(r: &crate::model::Request, name: &str, id: &str) -> Value {
    let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        m.insert("url".into(), Value::String(r.url.raw.clone()));
        m.insert("name".into(), Value::String(name.into()));
        m.insert("id".into(), Value::String(id.into()));
        m.insert("pathVariables".into(), json!(r.url.variable.iter().map(|v| json!({"key": v.key, "value": v.value})).collect::<Vec<_>>()));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run_script(code: &str, vars: &mut VarContext) -> ScriptResult {
        let settings = Settings::default();
        run(ScriptRun { event: "test", scripts: &[("t".into(), code.into())], request: json!({}), response: None, body: vec![], cookies: json!([]), info: json!({}), settings: &settings, jar: Some(crate::http::new_jar()) }, vars)
    }

    /// Runaway recursion has to end as a script error; it used to overflow the native stack and kill the process.
    #[test]
    fn deep_recursion_is_a_script_error() {
        for code in ["function f(n) { return f(n + 1) + 1; } f(0);", "var a = []; for (var i = 0; i < 200000; i++) a = [a]; JSON.stringify(a);", "function g(o) { return [1].map(function () { return g(o); }); } g({});"] {
            let r = run_script(code, &mut VarContext::default());
            assert!(!r.errors.is_empty(), "{code}");
        }
    }

    #[test]
    fn jar_unset_removes_cookies_without_path_attribute() {
        let jar = crate::http::new_jar();
        jar.lock().unwrap().parse("a=1", &url::Url::parse("http://example.com/foo/bar").unwrap()).unwrap();
        native_jar("unset", r#"{"url":"http://example.com/foo/x","name":"a"}"#, &Some(jar.clone()));
        assert!(crate::http::list_cookies(&jar).is_empty());
    }

    /// A server that accepts the connection and never answers.
    fn silent_server() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let held: Vec<_> = l.incoming().collect();
            drop(held);
        });
        port
    }
    #[test]
    fn send_request_is_bound_by_the_script_timeout() {
        let port = silent_server();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let settings = Settings { script_timeout_ms: 500, proxy_mode: "none".into(), ..Default::default() };
            let code = format!("pm.sendRequest('http://127.0.0.1:{port}/', function () {{}});");
            let r = run(ScriptRun { event: "test", scripts: &[("t".into(), code)], request: json!({}), response: None, body: vec![], cookies: json!([]), info: json!({}), settings: &settings, jar: None }, &mut VarContext::default());
            let _ = tx.send(r.errors.len());
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).expect("sendRequest still blocks") > 0);
    }

    /// Echo server: answers every request with the request body.
    fn echo_server() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{BufRead, Read, Write};
            for s in l.incoming().flatten() {
                let mut rd = std::io::BufReader::new(s);
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if rd.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut b = vec![0u8; len];
                let _ = rd.read_exact(&mut b);
                let mut s = rd.into_inner();
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n");
                let _ = s.write_all(&b);
            }
        });
        port
    }
    fn send_and_get(req_js: &str, vars: &mut VarContext) -> String {
        let port = echo_server();
        let code = format!("const r = await pm.sendRequest({}); pm.variables.set('out', r.text());", req_js.replace("URL", &format!("'http://127.0.0.1:{port}/'")));
        let r = run_script(&code, vars);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        vars.lookup("out").unwrap_or_default()
    }
    #[test]
    fn send_request_resolves_values_with_quotes() {
        let mut v = VarContext::default();
        v.globals.set("payload", Value::String("{\"a\": \"x\ny\\\\z\"}".into()));
        assert_eq!(send_and_get("{ url: URL, method: 'POST', body: { mode: 'raw', raw: '{{payload}}' } }", &mut v), "{\"a\": \"x\ny\\\\z\"}");
    }

    #[test]
    fn send_request_accepts_a_string_body() {
        assert_eq!(send_and_get("{ url: URL, method: 'POST', body: 'hello' }", &mut VarContext::default()), "hello");
    }
    #[test]
    fn string_timer_delay_is_a_number() {
        let t = Instant::now();
        let r = run_script("await new Promise(function (r) { setTimeout(r, '20'); }); pm.test('ok', function () {});", &mut VarContext::default());
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    /// Runs `code` as a test script after a response with this body.
    fn run_after(body: &[u8], content_type: &str, code: &str) -> ScriptResult {
        let resp = HttpResponse { status: 200, headers: vec![("Content-Type".into(), content_type.into())], body: body.to_vec(), ..Default::default() };
        let settings = Settings::default();
        let r = run(ScriptRun { event: "test", scripts: &[("t".into(), code.into())], request: json!({}), response: Some(response_json(&resp)), body: resp.body, cookies: json!([]), info: json!({}), settings: &settings, jar: None }, &mut VarContext::default());
        assert_eq!(r.body, body, "the body is handed back");
        r
    }

    #[test]
    fn response_body_in_scripts() {
        let checks = r#"
            pm.test('json', function () { pm.expect(pm.response.json().a).to.eql([1, 'ő']); });
            pm.test('twice', function () { var j = pm.response.json(); j.a = 0; pm.expect(pm.response.json().a.length).to.eql(2); });
            pm.test('reviver', function () { pm.expect(pm.response.json(function (k, v) { return v === 1 ? 7 : v; }).a[0]).to.eql(7); });
            pm.test('text', function () { pm.expect(pm.response.text()).to.include('"ő"'); pm.expect(pm.response.text()).to.eql(responseBody); });
            pm.test('stream', function () { pm.expect(pm.response.stream.toString()).to.eql(pm.response.text()); });
            pm.test('assertion', function () { pm.response.to.have.jsonBody('a'); pm.response.to.be.json; });
            pm.test('export', function () { pm.expect(JSON.parse(JSON.stringify(pm.response)).body).to.eql(pm.response.text()); });
            responseBody = 'mine'; pm.test('assigned', function () { pm.expect(responseBody).to.eql('mine'); });
        "#;
        let r = run_after("\u{feff}{\"a\": [1, \"ő\"]}".as_bytes(), "application/json", checks);
        assert!(r.errors.is_empty() && r.tests.len() == 8 && r.tests.iter().all(|t| t.passed), "{:?} {:?}", r.errors, r.tests);
        let r = run_after(&[0, 255, 1], "image/png", "pm.test('b', function () { pm.expect(pm.response.stream.toString('base64')).to.eql('AP8B'); });");
        assert!(r.tests[0].passed, "{:?}", r.tests);
    }

    #[test]
    fn invalid_json_names_the_problem() {
        for (body, want) in [("{bad", "in \"{bad\""), ("", "JSONError"), ("[1,\0]", "JSONError")] {
            let r = run_after(body.as_bytes(), "application/json", "pm.response.json();");
            assert!(r.errors.len() == 1 && r.errors[0].contains("JSONError") && r.errors[0].contains(want), "{body:?} {:?}", r.errors);
        }
    }

    /// 40 MB: five copies of it did not fit into the memory limit of the engine.
    #[test]
    fn large_bodies_can_be_parsed() {
        let mut body = b"{\"n\": 1, \"list\": [".to_vec();
        for i in 0..40 {
            body.extend(format!("{}\"{}\"", if i > 0 { "," } else { "" }, "x".repeat(1_000_000)).bytes());
        }
        body.extend(b"]}");
        let r = run_after(&body, "application/json", "pm.test('n', function () { pm.expect(pm.response.json().list.length).to.eql(40); }); pm.test('t', function () { pm.expect(pm.response.text().length).to.be.above(4e7); });");
        assert!(r.errors.is_empty() && r.tests.iter().all(|t| t.passed), "{:?} {:?}", r.errors, r.tests);
    }

    #[test]
    fn body_beyond_the_memory_limit_is_a_clear_error() {
        // many small objects: the parsed form is about ten times larger than the text
        let body = format!("[{}{{}}]", "{\"a\":1,\"b\":[]},".repeat(3_000_000));
        let r = run_after(body.as_bytes(), "application/json", "pm.response.json();");
        assert!(r.errors.iter().any(|e| e.contains("too large for a script")), "{:?}", r.errors);
        // the engine works afterwards
        assert!(run_after(b"[1]", "", "pm.test('x', function () { pm.expect(pm.response.json()[0]).to.eql(1); });").tests[0].passed);
    }

    #[test]
    fn scripts_cannot_send_any_file() {
        let f = std::env::temp_dir().join(format!("postmini-test-{}", crate::model::new_id()));
        std::fs::write(&f, "private").unwrap();
        let port = echo_server();
        let code = format!("pm.sendRequest({{ url: 'http://127.0.0.1:{port}/', method: 'POST', body: {{ mode: 'file', file: {{ src: {} }} }} }}, function (e, r) {{ console.log(e ? 'denied' : r.text()); }});", json!(f.to_string_lossy()));
        let text = |settings: Settings| {
            let r = run(ScriptRun { event: "test", scripts: &[("t".into(), code.clone())], request: json!({}), response: None, body: vec![], cookies: json!([]), info: json!({}), settings: &Settings { proxy_mode: "none".into(), ..settings }, jar: None }, &mut VarContext::default());
            r.console.into_iter().map(|c| c.1).collect::<Vec<_>>().join("|")
        };
        let t = text(Settings::default());
        // also reported when the script hides it
        assert!(t.contains("denied") && !t.contains("private") && t.contains("File access not allowed"), "{t}");
        assert_eq!(text(Settings { working_dir: std::env::temp_dir().to_string_lossy().into_owned(), ..Default::default() }), "private");
        assert_eq!(text(Settings { read_any_file: true, ..Default::default() }), "private");
    }
}
