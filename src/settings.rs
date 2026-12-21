use serde::{Deserialize, Serialize};

use crate::http::{ClientCert, ProxyCfg};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub timeout_ms: u64,
    pub verify_ssl: bool,
    pub follow_redirects: bool,
    pub max_redirects: u32,
    pub send_no_cache: bool,
    pub send_postman_token: bool,
    pub user_agent: String,
    pub trim_keys_values: bool,
    pub max_response_mb: u64,
    /// "none" | "system" | "custom"
    pub proxy_mode: String,
    pub proxy: ProxyCfg,
    pub client_certs: Vec<ClientCert>,
    pub ca_file: String,
    pub dark: bool,
    pub zoom: f32,
    pub font_size: f32,
    pub auto_persist_vars: bool,
    pub history_limit: usize,
    pub script_timeout_ms: u64,
    pub working_dir: String,
    /// files outside the working directory that requests may send, chosen by the user
    pub allowed_files: Vec<String>,
    pub read_any_file: bool,
    /// encrypt stored secrets with the Windows account
    pub protect_secrets: bool,
    pub auto_save: bool,
    pub wrap_body: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            timeout_ms: 0,
            verify_ssl: true,
            follow_redirects: true,
            max_redirects: 10,
            send_no_cache: true,
            send_postman_token: true,
            user_agent: format!("postmini/{}", env!("CARGO_PKG_VERSION")),
            trim_keys_values: false,
            max_response_mb: 50,
            proxy_mode: "system".into(),
            proxy: ProxyCfg { url: String::new(), bypass: "localhost,127.0.0.1".into(), http: true, https: true },
            client_certs: vec![],
            ca_file: String::new(),
            dark: true,
            zoom: 1.0,
            font_size: 13.0,
            auto_persist_vars: true,
            history_limit: 300,
            script_timeout_ms: 10_000,
            working_dir: String::new(),
            allowed_files: vec![],
            read_any_file: false,
            protect_secrets: true,
            auto_save: false,
            wrap_body: false,
        }
    }
}

impl Settings {
    pub fn effective_proxy(&self) -> Option<ProxyCfg> {
        match self.proxy_mode.as_str() {
            "custom" if !self.proxy.url.trim().is_empty() => Some(self.proxy.clone()),
            "system" => system_proxy(),
            _ => None,
        }
    }
}

/// System proxy from environment variables (HTTP_PROXY / HTTPS_PROXY / NO_PROXY),
/// and on Windows from the Internet Settings registry key.
pub fn system_proxy() -> Option<ProxyCfg> {
    if let Some(p) = env_proxy(|k| std::env::var(k).ok().or_else(|| std::env::var(k.to_lowercase()).ok())) {
        return Some(p);
    }
    // the cache belongs to the process: the test of `cached` needs it for itself
    #[cfg(windows)]
    if !cfg!(test) {
        if let Some(p) = cached(windows_proxy) {
            return Some(p);
        }
    }
    None
}

fn env_proxy(var: impl Fn(&str) -> Option<String>) -> Option<ProxyCfg> {
    let get = |k: &str| var(k).filter(|s| !s.is_empty());
    let https = get("HTTPS_PROXY");
    let http = get("HTTP_PROXY");
    // a domain in NO_PROXY covers its subdomains too
    let no: Vec<String> = get("NO_PROXY")
        .unwrap_or_default()
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(|p| if p.contains('*') { p.to_string() } else if p.starts_with('.') { format!("*{p}") } else { format!("{p},*.{p}") })
        .collect();
    let http_too = http.is_some() || https.is_none();
    let url = https.or(http).or_else(|| get("ALL_PROXY"))?;
    Some(ProxyCfg { url, bypass: no.join(","), http: http_too, https: true })
}

/// Stale-while-revalidate cache for the OS proxy lookup. On Windows the lookup starts `reg.exe`,
/// which takes tens of milliseconds at best and seconds when antivirus inspects the new process -
/// far too slow to repeat for every request. Only the very first call waits for `load`; later
/// calls answer from the cache and refresh it in the background once it is older than `PROXY_TTL`.
#[cfg_attr(not(windows), allow(dead_code))]
fn cached(load: fn() -> Option<ProxyCfg>) -> Option<ProxyCfg> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    const PROXY_TTL: Duration = Duration::from_secs(30);
    static CACHE: Mutex<Option<(Instant, Option<ProxyCfg>)>> = Mutex::new(None);
    static REFRESHING: AtomicBool = AtomicBool::new(false);

    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    match &*guard {
        Some((at, value)) => {
            let value = value.clone();
            if at.elapsed() > PROXY_TTL && !REFRESHING.swap(true, Ordering::AcqRel) {
                drop(guard);
                let spawned = std::thread::Builder::new().name("proxy".into()).spawn(move || {
                    let fresh = load();
                    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), fresh));
                    REFRESHING.store(false, Ordering::Release);
                });
                if spawned.is_err() {
                    REFRESHING.store(false, Ordering::Release);
                }
            }
            value
        }
        None => {
            // concurrent first callers wait here instead of each starting their own lookup
            let value = load();
            *guard = Some((Instant::now(), value.clone()));
            value
        }
    }
}

#[cfg(windows)]
fn windows_proxy() -> Option<ProxyCfg> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings"])
        .creation_flags(0x08000000)
        .output()
        .ok()?;
    parse_internet_settings(&String::from_utf8_lossy(&out.stdout))
}

/// Output of `reg query` for the Internet Settings key
#[cfg(any(windows, test))]
fn parse_internet_settings(text: &str) -> Option<ProxyCfg> {
    let mut enabled = false;
    let mut server = String::new();
    let mut bypass = String::new();
    for l in text.lines() {
        let parts: Vec<&str> = l.split_whitespace().collect();
        if parts.len() >= 3 {
            match parts[0] {
                "ProxyEnable" => enabled = parts[2] == "0x1",
                "ProxyServer" => server = parts[2..].join(" "),
                "ProxyOverride" => bypass = parts[2..].join(" ").replace(';', ","),
                _ => {}
            }
        }
    }
    if !enabled || server.is_empty() {
        return None;
    }
    // like Windows itself, never send loopback addresses to the proxy unless told so
    if !bypass.contains("<-loopback>") {
        bypass = [bypass.as_str(), "localhost,127.*,::1"].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(",");
    }
    // "http=host:port;https=host:port;socks=host:port" or "host:port"; a scheme that is not listed goes direct
    let (url, http, https) = if server.contains('=') {
        let find = |k: &str| server.split(';').find_map(|s| s.trim().strip_prefix(k)).map(|s| s.to_string());
        match (find("http="), find("https="), find("socks=")) {
            (h, Some(s), _) => (s, h.is_some(), true),
            (Some(h), None, _) => (h, true, false),
            (None, None, Some(s)) => (format!("socks5://{s}"), true, true),
            _ => return None,
        }
    } else {
        (server, true, true)
    };
    let url = if url.contains("://") { url } else { format!("http://{url}") };
    Some(ProxyCfg { url, bypass, http, https })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn os_proxy_lookup_runs_once() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn load() -> Option<ProxyCfg> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Some(ProxyCfg { url: "http://proxy:8080".into(), ..Default::default() })
        }
        for _ in 0..50 {
            assert_eq!(cached(load).map(|p| p.url).as_deref(), Some("http://proxy:8080"));
        }
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    fn env(vars: &'static [(&'static str, &'static str)]) -> Option<ProxyCfg> {
        env_proxy(|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.to_string()))
    }
    #[test]
    fn proxy_environment_variables() {
        let p = env(&[("ALL_PROXY", "socks5://p:1080"), ("NO_PROXY", "example.com, .corp,10.0.0.1")]).unwrap();
        assert!(p.http && p.https);
        // a domain in NO_PROXY covers its subdomains
        assert_eq!(p.bypass, "example.com,*.example.com,*.corp,10.0.0.1,*.10.0.0.1");
        let p = env(&[("HTTPS_PROXY", "http://p:1")]).unwrap();
        assert!(!p.http && p.https);
        assert!(env(&[]).is_none());
    }
    fn registry(server: &str, bypass: &str) -> Option<ProxyCfg> {
        parse_internet_settings(&format!("\r\nHKEY_CURRENT_USER\\...\r\n    ProxyEnable    REG_DWORD    0x1\r\n    ProxyServer    REG_SZ    {server}\r\n    ProxyOverride    REG_SZ    {bypass}\r\n"))
    }
    #[test]
    fn windows_internet_settings() {
        let p = registry("proxy:8080", "192.168.*;<local>").unwrap();
        assert_eq!((p.url.as_str(), p.http, p.https), ("http://proxy:8080", true, true));
        assert_eq!(p.bypass, "192.168.*,<local>,localhost,127.*,::1");
        assert!(!registry("p:1", "<-loopback>").unwrap().bypass.contains("localhost"));
        assert_eq!(registry("http://proxy:8080", "").unwrap().url, "http://proxy:8080");
        let p = registry("http=a:1;https=b:2", "").unwrap();
        assert_eq!((p.url.as_str(), p.http, p.https), ("http://b:2", true, true));
        let p = registry("http=a:1", "").unwrap();
        assert_eq!((p.url.as_str(), p.http, p.https), ("http://a:1", true, false));
        assert_eq!(registry("socks=s:1080", "").unwrap().url, "socks5://s:1080");
        assert!(parse_internet_settings("ProxyEnable REG_DWORD 0x0\r\nProxyServer REG_SZ p:1").is_none());
    }
}
