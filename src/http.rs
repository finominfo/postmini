//! Minimal, dependency-light HTTP/1.1 client with precise timings (like Postman's
//! network panel): DNS, TCP, TLS, request, first byte, download.
//! Supports HTTP & HTTPS, HTTP/CONNECT & SOCKS5 proxies, redirects, cookie jar,
//! gzip/deflate/brotli, client certificates, custom CA, insecure mode.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use serde::{Deserialize, Serialize};

pub type CookieJar = Arc<Mutex<cookie_store::CookieStore>>;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ProxyCfg {
    /// http://user:pass@host:port, socks5://host:port
    pub url: String,
    /// comma separated host patterns that bypass the proxy
    #[serde(default)]
    pub bypass: String,
    /// which schemes to proxy
    #[serde(default = "yes")]
    pub http: bool,
    #[serde(default = "yes")]
    pub https: bool,
}
fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientCert {
    /// host or host:port, may start with *.
    pub host: String,
    pub cert_path: String,
    pub key_path: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct HttpOptions {
    pub timeout_ms: u64,
    pub verify_ssl: bool,
    pub follow_redirects: bool,
    pub max_redirects: u32,
    pub follow_original_method: bool,
    pub follow_auth_header: bool,
    pub remove_referer_on_redirect: bool,
    pub disable_cookies: bool,
    pub disable_url_encoding: bool,
    pub proxy: Option<ProxyCfg>,
    pub client_certs: Vec<ClientCert>,
    pub ca_file: Option<String>,
    pub max_response_bytes: usize,
    pub jar: Option<CookieJar>,
}

impl Default for HttpOptions {
    fn default() -> Self {
        HttpOptions {
            timeout_ms: 0,
            verify_ssl: true,
            follow_redirects: true,
            max_redirects: 10,
            follow_original_method: false,
            follow_auth_header: false,
            remove_referer_on_redirect: false,
            disable_cookies: false,
            disable_url_encoding: false,
            proxy: None,
            client_certs: vec![],
            ca_file: None,
            max_response_bytes: 50 * 1024 * 1024,
            jar: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// names of the headers that carry credentials (set by the Authorization settings)
    pub secret_headers: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Timings {
    pub dns_ms: f64,
    pub tcp_ms: f64,
    pub tls_ms: f64,
    pub request_ms: f64,
    pub ttfb_ms: f64,
    pub download_ms: f64,
    pub total_ms: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SentRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body_len: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: String,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub header_bytes: usize,
    pub wire_body_bytes: usize,
    pub timings: Timings,
    pub remote_addr: String,
    pub local_addr: String,
    pub tls: Option<String>,
    pub sent: SentRequest,
    pub redirects: Vec<(u16, String)>,
    pub truncated: bool,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn content_type(&self) -> String {
        self.header("content-type").unwrap_or("").to_lowercase()
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn size_total(&self) -> usize {
        self.header_bytes + self.wire_body_bytes
    }
}

// ------------------------------------------------------------------ URL parsing

#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub scheme: String,
    pub userinfo: Option<String>,
    pub host: String,
    pub port: u16,
    pub port_explicit: bool,
    /// path + query (encoded)
    pub target: String,
}

impl ParsedUrl {
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.host_header())
    }
    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port_explicit && self.port != default_port(&self.scheme) {
            format!("{}:{}", h, self.port)
        } else {
            h
        }
    }
    pub fn to_string(&self) -> String {
        format!("{}{}", self.origin(), self.target)
    }
}

fn default_port(scheme: &str) -> u16 {
    match scheme {
        "https" | "wss" => 443,
        _ => 80,
    }
}

const fn is_unreserved_or_ok(b: u8) -> bool {
    // characters that we leave as-is (RFC3986 unreserved + reserved + '%')
    matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'@' | b'/' | b'?' | b'%' | b'[' | b']')
}

pub fn encode_target(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'%' {
            // keep valid escapes, encode lone %
            let valid = i + 2 < bytes.len() && bytes.get(i + 1).map(|c| c.is_ascii_hexdigit()).unwrap_or(false) && bytes.get(i + 2).map(|c| c.is_ascii_hexdigit()).unwrap_or(false);
            if valid {
                out.push('%');
            } else {
                out.push_str("%25");
            }
        } else if is_unreserved_or_ok(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn parse_url(raw: &str, encode: bool) -> Result<ParsedUrl, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("URL is empty".into());
    }
    // "://" after the first / ? or # belongs to the path or query (localhost/login?next=https://...)
    let (scheme, rest) = match raw.find("://").filter(|i| !raw[..*i].contains(['/', '?', '#'])) {
        Some(i) => (raw[..i].to_lowercase(), &raw[i + 3..]),
        None => ("http".to_string(), raw),
    };
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return Err(format!("Unsupported protocol: {scheme}"));
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let mut target = rest[end..].to_string();
    if let Some(h) = target.find('#') {
        target.truncate(h);
    }
    if target.is_empty() || target.starts_with('?') {
        target.insert(0, '/');
    }
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (Some(authority[..i].to_string()), &authority[i + 1..]),
        None => (None, authority),
    };
    let (host, port, explicit) = if let Some(stripped) = hostport.strip_prefix('[') {
        let close = stripped.find(']').ok_or("Invalid IPv6 host")?;
        let host = &stripped[..close];
        let after = &stripped[close + 1..];
        match after.strip_prefix(':') {
            Some(p) => (host.to_string(), p.parse::<u16>().map_err(|_| "Invalid port")?, true),
            None => (host.to_string(), default_port(&scheme), false),
        }
    } else {
        match hostport.rfind(':') {
            Some(i) => {
                let p = &hostport[i + 1..];
                (hostport[..i].to_string(), p.parse::<u16>().map_err(|_| format!("Invalid port: {p}"))?, true)
            }
            None => (hostport.to_string(), default_port(&scheme), false),
        }
    };
    if host.is_empty() {
        return Err("URL has no host".into());
    }
    if host.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err(format!("Invalid host: {host:?}"));
    }
    if host.contains("{{") {
        return Err(format!("Unresolved variable in host: {host}"));
    }
    let host = if host.is_ascii() { host.to_lowercase() } else { url::Host::parse(&host).map_err(|e| format!("Invalid host {host}: {e}"))?.to_string() };
    Ok(ParsedUrl { scheme, userinfo, host, port, port_explicit: explicit, target: if encode { encode_target(&target) } else { escape_control(&target) } })
}

/// Even without URL encoding a line break must not end the request line: it could inject headers.
fn escape_control(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_control() { format!("%{:02X}", c as u32) } else { c.to_string() }).collect()
}

// ------------------------------------------------------------------ TLS

fn root_store(ca_file: &Option<String>) -> Arc<rustls::RootCertStore> {
    static BASE: OnceLock<rustls::RootCertStore> = OnceLock::new();
    let base = BASE.get_or_init(|| {
        let mut store = rustls::RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let native = rustls_native_certs::load_native_certs();
        for c in native.certs {
            let _ = store.add(c);
        }
        store
    });
    let mut store = base.clone();
    if let Some(f) = ca_file {
        if !f.is_empty() {
            if let Ok(data) = std::fs::read(f) {
                let mut rd = io::BufReader::new(&data[..]);
                for c in rustls_pemfile::certs(&mut rd).flatten() {
                    let _ = store.add(c);
                }
            }
        }
    }
    Arc::new(store)
}

#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn host_matches(pattern: &str, host: &str, port: u16) -> bool {
    let pattern = pattern.trim().to_lowercase();
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let pattern = pattern.trim_start_matches("https://").trim_start_matches("http://");
    let (ph, pp) = match pattern.rfind(':') {
        Some(i) => (&pattern[..i], pattern[i + 1..].parse::<u16>().ok()),
        None => (pattern, None),
    };
    if let Some(p) = pp {
        if p != port {
            return false;
        }
    }
    if let Some(suffix) = ph.strip_prefix("*.") {
        host.ends_with(&format!(".{suffix}")) || host == suffix
    } else {
        ph == host
    }
}

/// Load the trust store in the background so the first HTTPS request does not pay for it.
pub fn prewarm() {
    let _ = std::thread::Builder::new().name("prewarm".into()).spawn(|| {
        let _ = root_store(&None);
    });
}

type TlsKey = (bool, String, Option<std::time::SystemTime>, bool);

/// Configs without a client certificate are cached: building one clones the whole trust store,
/// and reusing it keeps rustls' session cache, so later handshakes with the same server are resumed.
fn tls_cache() -> &'static Mutex<Vec<(TlsKey, Arc<rustls::ClientConfig>)>> {
    static CACHE: Mutex<Vec<(TlsKey, Arc<rustls::ClientConfig>)>> = Mutex::new(Vec::new());
    &CACHE
}

/// A certificate without a host is an unfinished setting and is not sent anywhere; `*` means every server.
fn client_cert_for<'a>(opts: &'a HttpOptions, host: &str, port: u16) -> Option<&'a ClientCert> {
    opts.client_certs.iter().find(|c| c.enabled && !c.host.trim().is_empty() && host_matches(&c.host, host, port))
}

pub fn tls_config(opts: &HttpOptions, host: &str, port: u16, alpn_http1: bool) -> Result<Arc<rustls::ClientConfig>, String> {
    let cert = client_cert_for(opts, host, port);
    let ca = opts.ca_file.clone().unwrap_or_default();
    let ca_mtime = if ca.is_empty() { None } else { std::fs::metadata(&ca).and_then(|m| m.modified()).ok() };
    let key: TlsKey = (opts.verify_ssl, ca, ca_mtime, alpn_http1);
    if cert.is_none() {
        if let Some((_, cfg)) = tls_cache().lock().unwrap().iter().find(|(k, _)| *k == key) {
            return Ok(cfg.clone());
        }
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().map_err(|e| e.to_string())?;
    let builder = if opts.verify_ssl {
        builder.with_root_certificates(root_store(&opts.ca_file))
    } else {
        builder.dangerous().with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
    };
    let mut cfg = match cert {
        Some(c) => {
            let cert_data = std::fs::read(&c.cert_path).map_err(|e| format!("Client cert {}: {e}", c.cert_path))?;
            let key_data = std::fs::read(if c.key_path.is_empty() { &c.cert_path } else { &c.key_path }).map_err(|e| format!("Client key: {e}"))?;
            let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut &cert_data[..]).flatten().collect();
            let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut &key_data[..]).map_err(|e| e.to_string())?.ok_or("No private key found in key file")?;
            builder.with_client_auth_cert(certs, key).map_err(|e| e.to_string())?
        }
        None => builder.with_no_client_auth(),
    };
    if alpn_http1 {
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    }
    let cfg = Arc::new(cfg);
    if cert.is_none() {
        let mut cache = tls_cache().lock().unwrap();
        if cache.len() >= 8 {
            cache.clear();
        }
        cache.push((key, cfg.clone()));
    }
    Ok(cfg)
}

// ------------------------------------------------------------------ streams

/// A connection whose reads end when the request is cancelled. On Unix `Cancel` wakes a blocked read
/// by shutting the connection down; Windows does not promise that, so there the read waits in steps.
pub struct Sock(TcpStream);

impl Read for Sock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(windows)]
        if current_cancel().is_some() {
            wait_readable(&self.0)?;
        }
        self.0.read(buf)
    }
}
impl Write for Sock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(windows)]
fn wait_readable(s: &TcpStream) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, WSAPOLLFD};
    let end = s.read_timeout()?.map(|t| Instant::now() + t);
    let mut fd = WSAPOLLFD { fd: s.as_raw_socket() as _, events: POLLRDNORM, revents: 0 };
    loop {
        if cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        // SAFETY: one valid entry; the socket lives as long as `s`
        match unsafe { WSAPoll(&mut fd, 1, 100) } {
            0 if end.is_some_and(|e| Instant::now() >= e) => return Err(io::ErrorKind::TimedOut.into()),
            0 => {}
            // readable, closed, or an error that the read reports
            _ => return Ok(()),
        }
    }
}

pub enum Stream {
    Plain(Sock),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Sock>>),
}

impl Stream {
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => &s.0,
            Stream::Tls(s) => &s.sock.0,
        }
    }
    pub fn set_timeout(&self, d: Option<Duration>) {
        let _ = self.tcp().set_read_timeout(d);
        let _ = self.tcp().set_write_timeout(d);
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => match s.read(buf) {
                // servers that close without close_notify
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                r => r,
            },
        }
    }
}
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// Stops the requests of another thread. The thread usually waits in a blocking read, so its
/// connection is shut down: that ends the read at once, also when no timeout is set.
#[derive(Default)]
pub struct Cancel {
    flag: AtomicBool,
    conn: Mutex<Option<TcpStream>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(s) = self.lock().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<TcpStream>> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn watch(&self, s: &TcpStream) {
        let mut conn = self.lock();
        *conn = s.try_clone().ok();
        // cancelled before the connection was known here
        if self.is_cancelled() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

thread_local! {
    static CANCEL: std::cell::RefCell<Option<Arc<Cancel>>> = const { std::cell::RefCell::new(None) };
}

/// Requests made on this thread (also those of scripts) end with an error when `c` is cancelled.
pub fn set_cancel(c: Option<Arc<Cancel>>) {
    CANCEL.with(|x| *x.borrow_mut() = c);
}

fn current_cancel() -> Option<Arc<Cancel>> {
    CANCEL.with(|c| c.borrow().clone())
}

fn cancelled() -> bool {
    CANCEL.with(|c| c.borrow().as_ref().is_some_and(|c| c.is_cancelled()))
}

/// Lets Cancel reach the connection while the value is alive.
struct Watched(Option<Arc<Cancel>>);

impl Watched {
    fn new() -> Self {
        Watched(current_cancel())
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        // the connection may go back to the pool: a later Cancel must not close it
        if let Some(c) = &self.0 {
            c.lock().take();
        }
    }
}

struct Deadline(Option<Instant>);
impl Deadline {
    fn remaining(&self) -> Result<Option<Duration>, String> {
        if cancelled() {
            return Err("Request cancelled".into());
        }
        match self.0 {
            None => Ok(None),
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    Err("Request timed out".into())
                } else {
                    Ok(Some(d - now))
                }
            }
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// `*` stands for any characters, as in the Windows proxy exceptions (192.168.*, *contoso*)
fn wildcard_match(pattern: &str, s: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = s.strip_prefix(first) else { return false };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else { return rest.is_empty() };
    for p in parts {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

fn bypass_proxy(cfg: &ProxyCfg, host: &str, port: u16) -> bool {
    cfg.bypass.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).any(|p| {
        if p == "<local>" {
            return !host.contains(['.', ':']);
        }
        if p == host || host_matches(&p, host, port) || (p.starts_with('.') && host.ends_with(&p)) {
            return true;
        }
        let (ph, pp) = match p.rsplit_once(':') {
            Some((h, n)) => (h, n.parse::<u16>().ok()),
            None => (p.as_str(), None),
        };
        p.contains('*') && (wildcard_match(&p, host) || (pp == Some(port) && wildcard_match(ph, host)))
    })
}

/// Connection result with timing info
pub struct Connected {
    pub stream: Stream,
    pub dns_ms: f64,
    pub tcp_ms: f64,
    pub tls_ms: f64,
    pub via_http_proxy: bool,
    pub proxy_auth: Option<String>,
    pub remote: String,
    pub local: String,
    pub tls_info: Option<String>,
    /// taken from the keep-alive pool (no DNS/TCP/TLS was needed)
    pub reused: bool,
}

fn resolve(host: &str, port: u16, deadline: &Deadline) -> Result<Vec<SocketAddr>, String> {
    let _ = deadline.remaining()?;
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs().map_err(|e| format!("getaddrinfo ENOTFOUND {host}: {e}"))?.collect();
    if addrs.is_empty() {
        return Err(format!("getaddrinfo ENOTFOUND {host}"));
    }
    Ok(addrs)
}

fn connect_err(e: &io::Error, a: &SocketAddr) -> String {
    let s = format!("connect {e} {a}");
    if s.contains("refused") {
        format!("ECONNREFUSED: {s}")
    } else {
        s
    }
}

/// Connect to the first address that answers. Addresses are tried in parallel with a short
/// head start for the earlier ones (like browsers' "happy eyeballs"), because a dead first
/// address is expensive: on Windows `localhost` resolves to ::1 before 127.0.0.1, and a refused
/// connection to ::1 alone takes about 2 seconds when the server only listens on IPv4.
fn tcp_connect(addrs: &[SocketAddr], deadline: &Deadline) -> Result<TcpStream, String> {
    let timeout = |d: &Deadline| -> Result<Duration, String> { Ok(d.remaining()?.unwrap_or(Duration::from_secs(30))) };
    let ready = |s: TcpStream| {
        let _ = s.set_nodelay(true);
        s
    };
    // connect_timeout cannot be interrupted, so a request that can be cancelled waits for a thread instead
    if let ([only], None) = (addrs, current_cancel()) {
        return TcpStream::connect_timeout(only, timeout(deadline)?).map(ready).map_err(|e| connect_err(&e, only));
    }
    let (tx, rx) = mpsc::channel::<(SocketAddr, io::Result<TcpStream>)>();
    let mut queue = addrs.iter().take(6);
    let mut pending = 0usize;
    let mut last = String::from("no address to connect to");
    let mut refused = false;
    loop {
        let wait = match queue.next() {
            Some(&a) => {
                let t = timeout(deadline)?;
                let tx = tx.clone();
                let spawned = std::thread::Builder::new().name("connect".into()).spawn(move || {
                    let _ = tx.send((a, TcpStream::connect_timeout(&a, t)));
                });
                match spawned {
                    Ok(_) => pending += 1,
                    Err(e) => last = format!("connect {e} {a}"),
                }
                // head start before the next address is tried as well
                if a.ip().is_loopback() {
                    Duration::ZERO
                } else {
                    Duration::from_millis(200)
                }
            }
            None if pending == 0 => return Err(last),
            // in short steps, so that Cancel works meanwhile
            None => timeout(deadline)?.min(Duration::from_millis(100)),
        };
        match rx.recv_timeout(wait) {
            Ok((_, Ok(s))) => return Ok(ready(s)),
            Ok((a, Err(e))) => {
                pending -= 1;
                // the attempts race: "refused" tells more than e.g. a missing IPv6 network, whichever ends last
                if !refused {
                    last = connect_err(&e, &a);
                    refused = e.kind() == io::ErrorKind::ConnectionRefused;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(last),
        }
    }
}

fn proxy_for(opts: &HttpOptions, u: &ParsedUrl) -> Option<(ParsedProxy, String)> {
    let p = opts.proxy.as_ref()?;
    if p.url.trim().is_empty() {
        return None;
    }
    let secure = matches!(u.scheme.as_str(), "https" | "wss");
    if (secure && !p.https) || (!secure && !p.http) || bypass_proxy(p, &u.host, u.port) {
        return None;
    }
    parse_proxy(&p.url).map(|pp| (pp, p.url.clone()))
}

pub struct ParsedProxy {
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub user: Option<(String, String)>,
}

fn parse_proxy(s: &str) -> Option<ParsedProxy> {
    let s = s.trim();
    let (kind, rest) = match s.find("://") {
        Some(i) => (s[..i].to_lowercase(), &s[i + 3..]),
        None => ("http".to_string(), s),
    };
    let rest = rest.trim_end_matches('/');
    let (user, hp) = match rest.rfind('@') {
        Some(i) => {
            let ui = &rest[..i];
            let (u, p) = match ui.find(':') {
                Some(j) => (&ui[..j], &ui[j + 1..]),
                None => (ui, ""),
            };
            let dec = |x: &str| percent_encoding::percent_decode_str(x).decode_utf8_lossy().into_owned();
            (Some((dec(u), dec(p))), &rest[i + 1..])
        }
        None => (None, rest),
    };
    let def = if kind.starts_with("socks") { 1080 } else if kind == "https" { 443 } else { 8080 };
    let (host, port) = match hp.rfind(':').filter(|i| !hp[*i..].contains(']')) {
        Some(i) => (&hp[..i], hp[i + 1..].parse().unwrap_or(def)),
        None => (hp, def),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    Some(ParsedProxy { kind, host, port, user })
}

/// Most bytes accepted for the status line and headers (or for one chunk size line).
const MAX_HEADER_BYTES: usize = 1024 * 1024;

fn read_err(e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "ESOCKETTIMEDOUT: Response timed out".into(),
        _ => e.to_string(),
    }
}

/// Read one line. `left` is the number of bytes the peer may still send, and the deadline is checked
/// for every read: a server that keeps sending bytes without a line break must not use up the memory
/// or keep the request alive forever.
fn read_line_raw<R: BufRead>(r: &mut R, left: &mut usize, deadline: &Deadline) -> Result<String, String> {
    let mut buf = Vec::new();
    loop {
        deadline.remaining()?;
        let (used, done) = match r.fill_buf() {
            Ok(b) => match b.iter().position(|c| *c == b'\n') {
                Some(i) => {
                    buf.extend_from_slice(&b[..=i]);
                    (i + 1, true)
                }
                None => {
                    buf.extend_from_slice(b);
                    (b.len(), b.is_empty())
                }
            },
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(read_err(e)),
        };
        r.consume(used);
        *left = left.checked_sub(used).ok_or("Response header is too large")?;
        if done {
            break;
        }
    }
    while buf.last() == Some(&b'\n') || buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn socks5_connect<S: Read + Write>(s: &mut S, host: &str, port: u16, user: &Option<(String, String)>) -> Result<(), String> {
    let e = |x: io::Error| format!("SOCKS5: {x}");
    // lengths are sent in one byte
    if host.len() > 255 || user.as_ref().is_some_and(|(u, p)| u.len() > 255 || p.len() > 255) {
        return Err("SOCKS5: host name, user name or password is longer than 255 bytes".into());
    }
    let methods: &[u8] = if user.is_some() { &[0x05, 0x02, 0x00, 0x02] } else { &[0x05, 0x01, 0x00] };
    s.write_all(methods).map_err(e)?;
    let mut resp = [0u8; 2];
    s.read_exact(&mut resp).map_err(e)?;
    if resp[1] == 0x02 {
        let (u, p) = user.clone().unwrap_or_default();
        let mut m = vec![0x01, u.len() as u8];
        m.extend(u.as_bytes());
        m.push(p.len() as u8);
        m.extend(p.as_bytes());
        s.write_all(&m).map_err(e)?;
        s.read_exact(&mut resp).map_err(e)?;
        if resp[1] != 0 {
            return Err("SOCKS5 authentication failed".into());
        }
    } else if resp[1] != 0 {
        return Err("SOCKS5: no acceptable auth method".into());
    }
    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend(host.as_bytes());
    req.extend(port.to_be_bytes());
    s.write_all(&req).map_err(e)?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).map_err(e)?;
    if head[1] != 0 {
        return Err(format!("SOCKS5 connect failed (code {})", head[1]));
    }
    let skip = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).map_err(e)?;
            l[0] as usize
        }
        _ => 0,
    } + 2;
    let mut tmp = vec![0u8; skip];
    s.read_exact(&mut tmp).map_err(e)?;
    Ok(())
}

pub fn connect(u: &ParsedUrl, opts: &HttpOptions, timeout_ms: u64, alpn_http1: bool) -> Result<Connected, String> {
    let deadline = Deadline(if timeout_ms > 0 { Some(Instant::now() + Duration::from_millis(timeout_ms)) } else { None });
    connect_dl(u, opts, &deadline, alpn_http1)
}

fn connect_dl(u: &ParsedUrl, opts: &HttpOptions, deadline: &Deadline, alpn_http1: bool) -> Result<Connected, String> {
    let secure = matches!(u.scheme.as_str(), "https" | "wss");
    let proxy = proxy_for(opts, u);
    let t0 = Instant::now();
    let (connect_host, connect_port) = match &proxy {
        Some((p, _)) => (p.host.clone(), p.port),
        None => (u.host.clone(), u.port),
    };
    let addrs = resolve(&connect_host, connect_port, deadline)?;
    let dns_ms = ms(t0.elapsed());
    let t1 = Instant::now();
    let tcp = tcp_connect(&addrs, deadline)?;
    if let Some(c) = current_cancel() {
        c.watch(&tcp);
    }
    let t = deadline.remaining()?.or(Some(Duration::from_secs(120)));
    let _ = tcp.set_read_timeout(t);
    let _ = tcp.set_write_timeout(t);
    let remote = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    let local = tcp.local_addr().map(|a| a.to_string()).unwrap_or_default();
    let mut tcp = Sock(tcp);
    let mut via_http_proxy = false;
    let mut proxy_auth = None;
    if let Some((p, _)) = &proxy {
        if p.kind.starts_with("socks") {
            socks5_connect(&mut tcp, &u.host, u.port, &p.user)?;
        } else {
            if let Some((user, pass)) = &p.user {
                proxy_auth = Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))));
            }
            if secure || u.scheme == "ws" {
                // CONNECT tunnel
                let h = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
                let mut req = format!("CONNECT {h}:{p} HTTP/1.1\r\nHost: {h}:{p}\r\n", p = u.port);
                if let Some(a) = &proxy_auth {
                    req.push_str(&format!("Proxy-Authorization: {a}\r\n"));
                }
                req.push_str("\r\n");
                tcp.write_all(req.as_bytes()).map_err(|e| format!("Proxy: {e}"))?;
                let mut rd = BufReader::new(&mut tcp);
                let mut left = MAX_HEADER_BYTES;
                let status = read_line_raw(&mut rd, &mut left, deadline).map_err(|e| format!("Proxy: {e}"))?;
                loop {
                    let l = read_line_raw(&mut rd, &mut left, deadline).map_err(|e| format!("Proxy: {e}"))?;
                    if l.is_empty() {
                        break;
                    }
                }
                let code: u16 = status.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
                if code != 200 {
                    return Err(format!("Proxy CONNECT failed: {status}"));
                }
            } else {
                via_http_proxy = true;
            }
        }
    }
    let tcp_ms = ms(t1.elapsed());
    let mut tls_ms = 0.0;
    let mut tls_info = None;
    let stream = if secure {
        let t2 = Instant::now();
        let cfg = tls_config(opts, &u.host, u.port, alpn_http1)?;
        let name = ServerName::try_from(u.host.clone()).map_err(|e| format!("Invalid server name: {e}"))?;
        let mut conn = rustls::ClientConnection::new(cfg, name).map_err(|e| e.to_string())?;
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp).map_err(|e| {
                let s = e.to_string();
                if s.contains("UnknownIssuer") || s.contains("certificate") {
                    format!("SSL Error: {s} (disable SSL certificate verification in Settings to ignore)")
                } else {
                    format!("TLS handshake failed: {s}")
                }
            })?;
        }
        tls_ms = ms(t2.elapsed());
        tls_info = Some(format!(
            "{:?} {:?}",
            conn.protocol_version().map(|v| format!("{v:?}")).unwrap_or_default(),
            conn.negotiated_cipher_suite().map(|c| format!("{:?}", c.suite())).unwrap_or_default()
        )
        .replace('"', ""));
        Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
    } else {
        Stream::Plain(tcp)
    };
    Ok(Connected { stream, dns_ms, tcp_ms, tls_ms, via_http_proxy, proxy_auth, remote, local, tls_info, reused: false })
}

// ------------------------------------------------------------------ request execution

struct BodyRead {
    data: Vec<u8>,
    /// bytes on the wire (before decompression, including chunk framing)
    wire: usize,
    truncated: bool,
    /// the body ended where the framing said it would, so the connection can be reused
    complete: bool,
    /// the connection ended earlier than the framing said
    cut_off: bool,
}

fn read_body<R: BufRead>(rd: &mut R, headers: &[(String, String)], method: &str, status: u16, limit: usize, deadline: &Deadline) -> Result<BodyRead, String> {
    let get = |n: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.trim().to_string());
    let mut out = BodyRead { data: Vec::new(), wire: 0, truncated: false, complete: true, cut_off: false };
    if method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status) {
        return Ok(out);
    }
    let mut buf = vec![0u8; 64 * 1024];
    // read exactly `len` bytes (or everything until EOF when None); false = the peer closed early
    let mut copy = |rd: &mut R, out: &mut BodyRead, len: Option<usize>, until_close: bool| -> Result<bool, String> {
        let mut left = len.unwrap_or(usize::MAX);
        while left > 0 {
            deadline.remaining()?;
            let n = match rd.read(&mut buf[..left.min(64 * 1024)]) {
                Ok(n) => n,
                Err(e) if until_close && matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) => 0,
                Err(e) => return Err(read_err(e)),
            };
            if n == 0 {
                return Ok(len.is_none());
            }
            left -= n;
            out.wire += n;
            let room = limit - out.data.len();
            out.data.extend_from_slice(&buf[..n.min(room)]);
            if n > room {
                // the rest is not read: it may never end
                out.truncated = true;
                return Ok(true);
            }
        }
        Ok(true)
    };
    let te = get("transfer-encoding").unwrap_or_default().to_lowercase();
    if te.contains("chunked") {
        loop {
            let line = read_line_raw(rd, &mut { MAX_HEADER_BYTES }, deadline)?;
            out.wire += line.len() + 2;
            let size_s = line.split(';').next().unwrap_or("").trim();
            if size_s.is_empty() {
                // connection ended in the middle of the chunk stream
                out.cut_off = true;
                break;
            }
            let size = usize::from_str_radix(size_s, 16).map_err(|_| format!("Invalid chunk size: {}", line.chars().take(40).collect::<String>()))?;
            if size == 0 {
                // trailers
                let mut left = MAX_HEADER_BYTES;
                loop {
                    let l = read_line_raw(rd, &mut left, deadline)?;
                    if l.is_empty() {
                        break;
                    }
                }
                break;
            }
            // the chunk is streamed through `buf`: its announced size is never allocated up front
            if !copy(rd, &mut out, Some(size), false)? {
                out.cut_off = true;
                break;
            }
            if out.truncated {
                break;
            }
            let mut crlf = [0u8; 2];
            if rd.read_exact(&mut crlf).is_err() {
                out.cut_off = true;
                break;
            }
            out.wire += 2;
        }
    } else if let Some(cl) = get("content-length").and_then(|c| c.parse::<usize>().ok()) {
        out.cut_off = !copy(rd, &mut out, Some(cl), false)?;
    } else {
        // no framing: the body ends when the server closes the connection
        copy(rd, &mut out, None, true)?;
        out.complete = false;
    }
    Ok(out)
}

/// Decode the body, keeping at most `limit` bytes: a small compressed body can expand to gigabytes.
/// `cut` tells that the compressed data itself is incomplete; what can be decoded of it is returned.
/// The second value is true when the result was cut at the limit.
pub fn decompress(body: Vec<u8>, encoding: &str, limit: usize, cut: bool) -> (Vec<u8>, bool) {
    if body.is_empty() {
        return (body, false);
    }
    let read = |r: &mut dyn Read| -> Option<Vec<u8>> {
        let mut out = Vec::new();
        // one more byte tells "exactly at the limit" from "too long"
        let ok = r.take((limit as u64).saturating_add(1)).read_to_end(&mut out).is_ok();
        (ok || (cut && !out.is_empty())).then_some(out)
    };
    let out = match encoding.trim().to_lowercase().as_str() {
        "gzip" | "x-gzip" => read(&mut flate2::read::MultiGzDecoder::new(&body[..])),
        "deflate" => read(&mut flate2::read::ZlibDecoder::new(&body[..])).or_else(|| read(&mut flate2::read::DeflateDecoder::new(&body[..]))),
        "br" => read(&mut brotli_decompressor::Decompressor::new(&body[..], 4096)),
        _ => None,
    };
    match out {
        Some(mut o) => {
            let over = o.len() > limit;
            o.truncate(limit);
            (o, over)
        }
        None => (body, false),
    }
}

fn add_cookie_header(opts: &HttpOptions, url: &str, headers: &mut Vec<(String, String)>) {
    if opts.disable_cookies {
        return;
    }
    let Some(jar) = &opts.jar else { return };
    let Ok(u) = url::Url::parse(url) else { return };
    let store = jar.lock().unwrap();
    let cookies: Vec<String> = store.get_request_values(&u).map(|(n, v)| format!("{n}={v}")).collect();
    if cookies.is_empty() {
        return;
    }
    let joined = cookies.join("; ");
    if let Some(h) = headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("cookie")) {
        // user-provided cookies take precedence: append jar cookies that are not already present
        let existing: Vec<String> = h.1.split(';').map(|c| c.trim().split('=').next().unwrap_or("").to_string()).collect();
        let extra: Vec<String> = cookies.into_iter().filter(|c| !existing.contains(&c.split('=').next().unwrap_or("").to_string())).collect();
        if !extra.is_empty() {
            h.1 = format!("{}; {}", h.1, extra.join("; "));
        }
    } else {
        headers.push(("Cookie".into(), joined));
    }
}

fn store_cookies(opts: &HttpOptions, url: &str, headers: &[(String, String)]) {
    if opts.disable_cookies {
        return;
    }
    let Some(jar) = &opts.jar else { return };
    let Ok(u) = url::Url::parse(url) else { return };
    let mut store = jar.lock().unwrap();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("set-cookie") {
            let _ = store.parse(v, &u);
        }
    }
}

// ------------------------------------------------------------------ keep-alive pool

/// Idle connections kept open for reuse. A new connection to a remote server costs a DNS lookup,
/// a TCP handshake and (for https) a TLS handshake - typically 100-500 ms that repeated requests
/// to the same server do not need to pay again.
struct Idle {
    key: String,
    conn: Connected,
    since: Instant,
}

const POOL_MAX_IDLE: Duration = Duration::from_secs(90);
const POOL_MAX_CONNS: usize = 12;

fn pool() -> &'static Mutex<Vec<Idle>> {
    static POOL: Mutex<Vec<Idle>> = Mutex::new(Vec::new());
    &POOL
}

/// Everything that makes two connections non-interchangeable.
fn pool_key(u: &ParsedUrl, opts: &HttpOptions) -> String {
    let proxy = proxy_for(opts, u).map(|(_, url)| url).unwrap_or_default();
    let cert = client_cert_for(opts, &u.host, u.port).map(|c| format!("{}|{}", c.cert_path, c.key_path)).unwrap_or_default();
    format!("{}://{}:{}|{}|{}|{}|{}", u.scheme, u.host, u.port, proxy, opts.verify_ssl, opts.ca_file.as_deref().unwrap_or(""), cert)
}

/// A healthy idle connection has nothing to read. EOF means the server closed it; pending
/// bytes (e.g. a TLS close_notify) mean it is about to.
fn is_idle_alive(s: &Stream) -> bool {
    let tcp = s.tcp();
    if tcp.set_nonblocking(true).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    let r = tcp.peek(&mut b);
    let restored = tcp.set_nonblocking(false).is_ok();
    restored && matches!(r, Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
}

#[cfg(test)]
thread_local! {
    /// lets the pool tests run against servers on 127.0.0.1
    static POOL_LOOPBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Connections to this machine are not kept: connecting costs nothing there, while simple
/// development servers (e.g. Python's http.server) write headers and body separately without
/// TCP_NODELAY, which on a reused connection stalls every response for one delayed-ACK period
/// (40 ms on Linux, 200 ms on Windows).
fn poolable(remote: &str) -> bool {
    #[cfg(test)]
    if POOL_LOOPBACK.with(|c| c.get()) {
        return true;
    }
    !remote.parse::<SocketAddr>().map(|a| a.ip().is_loopback()).unwrap_or(false)
}

fn pool_take(key: &str) -> Option<Connected> {
    let mut p = pool().lock().unwrap();
    p.retain(|i| i.since.elapsed() < POOL_MAX_IDLE);
    // newest first: it is the least likely to have been closed by the server
    while let Some(pos) = p.iter().rposition(|i| i.key == key) {
        let idle = p.remove(pos);
        if is_idle_alive(&idle.conn.stream) {
            return Some(idle.conn);
        }
    }
    None
}

fn pool_put(key: String, mut conn: Connected) {
    conn.reused = true;
    conn.dns_ms = 0.0;
    conn.tcp_ms = 0.0;
    conn.tls_ms = 0.0;
    let mut p = pool().lock().unwrap();
    p.retain(|i| i.since.elapsed() < POOL_MAX_IDLE);
    if p.len() >= POOL_MAX_CONNS {
        p.remove(0);
    }
    p.push(Idle { key, conn, since: Instant::now() });
}

/// Drop all idle connections (settings changed, tests).
pub fn close_idle_connections() {
    pool().lock().unwrap().clear();
}

fn has_token(headers: &[(String, String)], name: &str, token: &str) -> bool {
    headers.iter().any(|(k, v)| k.eq_ignore_ascii_case(name) && v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
}

/// CR/LF inside a header would let a value (e.g. from a variable) inject extra headers.
fn header_safe(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains(['\r', '\n']) {
        std::borrow::Cow::Owned(s.replace(['\r', '\n'], " "))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

enum ExchangeError {
    /// A reused connection turned out to be dead before any response byte arrived: retry on a new one.
    Stale,
    Failed(String),
}

impl From<String> for ExchangeError {
    fn from(s: String) -> Self {
        ExchangeError::Failed(s)
    }
}
impl From<&str> for ExchangeError {
    fn from(s: &str) -> Self {
        ExchangeError::Failed(s.to_string())
    }
}

/// Execute a single HTTP exchange (no redirects)
fn exchange(req: &HttpRequest, opts: &HttpOptions, deadline: &Deadline) -> Result<HttpResponse, String> {
    let u = parse_url(&req.url, !opts.disable_url_encoding)?;
    // the method can come from a variable too
    if req.method.is_empty() || !req.method.chars().all(|c| c.is_ascii_graphic()) {
        return Err(format!("Invalid HTTP method: {:?}", req.method));
    }
    let start = Instant::now();
    let key = pool_key(&u, opts);
    let watched = Watched::new();
    while let Some(conn) = pool_take(&key) {
        if let Some(c) = &watched.0 {
            c.watch(conn.stream.tcp());
        }
        match exchange_on(req, opts, deadline, &u, conn, &key, start) {
            Ok(r) => return Ok(r),
            Err(ExchangeError::Stale) => continue,
            Err(ExchangeError::Failed(e)) => return Err(e),
        }
    }
    let conn = connect_dl(&u, opts, deadline, true)?;
    match exchange_on(req, opts, deadline, &u, conn, &key, start) {
        Ok(r) => Ok(r),
        Err(ExchangeError::Failed(e)) => Err(e),
        Err(ExchangeError::Stale) => Err("socket hang up".into()),
    }
}

fn exchange_on(req: &HttpRequest, opts: &HttpOptions, deadline: &Deadline, u: &ParsedUrl, mut conn: Connected, key: &str, start: Instant) -> Result<HttpResponse, ExchangeError> {
    let reused = conn.reused;
    let poolable = poolable(&conn.remote);
    let request_target = if conn.via_http_proxy { u.to_string() } else { u.target.clone() };

    // assemble headers
    let mut headers: Vec<(String, String)> = Vec::new();
    if !req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        headers.push(("Host".into(), u.host_header()));
    }
    for (k, v) in &req.headers {
        headers.push((header_safe(k).into_owned(), header_safe(v).into_owned()));
    }
    if let Some(ui) = &u.userinfo {
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")) {
            let dec = percent_encoding::percent_decode_str(ui).decode_utf8_lossy().into_owned();
            headers.push(("Authorization".into(), format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(dec))));
        }
    }
    let full_url = u.to_string();
    add_cookie_header(opts, &full_url, &mut headers);
    let has_body = !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT" | "PATCH");
    if has_body && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding")) {
        headers.push(("Content-Length".into(), req.body.len().to_string()));
    }
    if let Some(pa) = &conn.proxy_auth {
        if conn.via_http_proxy {
            headers.push(("Proxy-Authorization".into(), pa.clone()));
        }
    }
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("connection")) {
        headers.push(("Connection".into(), if poolable { "keep-alive" } else { "close" }.into()));
    }

    let mut head = format!("{} {} HTTP/1.1\r\n", req.method, request_target);
    for (k, v) in &headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let t_req = Instant::now();
    conn.stream.set_timeout(deadline.remaining()?.or(Some(Duration::from_secs(300))));
    let written = conn.stream.write_all(head.as_bytes()).and_then(|_| if req.body.is_empty() { Ok(()) } else { conn.stream.write_all(&req.body) }).and_then(|_| conn.stream.flush());
    if let Err(e) = written {
        return Err(if reused { ExchangeError::Stale } else { ExchangeError::Failed(format!("Write failed: {e}")) });
    }
    let request_ms = ms(t_req.elapsed());
    let t_wait = Instant::now();
    let Connected { stream, dns_ms, tcp_ms, tls_ms, via_http_proxy, proxy_auth, remote, local, tls_info, .. } = conn;
    let mut rd = BufReader::with_capacity(64 * 1024, stream);
    // wait for first byte
    let first_len = match rd.fill_buf() {
        Ok(b) => b.len(),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => return Err("ESOCKETTIMEDOUT: Response timed out".into()),
        Err(_) if reused => return Err(ExchangeError::Stale),
        Err(e) => return Err(format!("Error reading response: {e}").into()),
    };
    if first_len == 0 {
        return Err(if reused { ExchangeError::Stale } else { "socket hang up (server closed connection without response)".into() });
    }
    let ttfb_ms = ms(t_wait.elapsed());
    let t_dl = Instant::now();

    // status + headers (skip 1xx)
    let mut left = MAX_HEADER_BYTES;
    let (status, reason, version, resp_headers, header_bytes) = loop {
        let status_line = read_line_raw(&mut rd, &mut left, deadline)?;
        let mut header_bytes = status_line.len() + 2;
        let mut parts = status_line.splitn(3, ' ');
        let version = parts.next().unwrap_or("").to_string();
        if !version.starts_with("HTTP/") {
            return Err(format!("Invalid HTTP response: {}", status_line.chars().take(80).collect::<String>()).into());
        }
        let status: u16 = parts.next().and_then(|s| s.parse().ok()).ok_or("Invalid status code")?;
        let reason = parts.next().unwrap_or("").to_string();
        let mut hs = Vec::new();
        loop {
            let l = read_line_raw(&mut rd, &mut left, deadline)?;
            header_bytes += l.len() + 2;
            if l.is_empty() {
                break;
            }
            if let Some(i) = l.find(':') {
                hs.push((l[..i].trim().to_string(), l[i + 1..].trim().to_string()));
            }
        }
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        break (status, reason, version.trim_start_matches("HTTP/").to_string(), hs, header_bytes);
    };
    let BodyRead { data, wire, truncated, complete, cut_off } = read_body(&mut rd, &resp_headers, &req.method, status, opts.max_response_bytes, deadline)?;
    if cut_off {
        return Err(format!("Response aborted: the server closed the connection before the whole body arrived ({} bytes received)", data.len()).into());
    }
    let enc = resp_headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-encoding")).map(|(_, v)| v.clone()).unwrap_or_default();
    let (body, over_limit) = decompress(data, &enc, opts.max_response_bytes, truncated);
    let truncated = truncated || over_limit;
    let download_ms = ms(t_dl.elapsed());
    store_cookies(opts, &full_url, &resp_headers);

    // hand the connection back if both sides agreed to keep it and nothing is left unread
    let keep = poolable && complete && !truncated && status != 101 && version == "1.1" && rd.buffer().is_empty() && !has_token(&resp_headers, "connection", "close") && !has_token(&headers, "connection", "close");
    if keep {
        pool_put(key.to_string(), Connected { stream: rd.into_inner(), dns_ms, tcp_ms, tls_ms, via_http_proxy, proxy_auth, remote: remote.clone(), local: local.clone(), tls_info: tls_info.clone(), reused: true });
    }
    Ok(HttpResponse {
        status,
        reason: if reason.is_empty() { status_text(status).to_string() } else { reason },
        version,
        headers: resp_headers,
        body,
        header_bytes,
        wire_body_bytes: wire,
        timings: Timings { dns_ms, tcp_ms, tls_ms, request_ms, ttfb_ms, download_ms, total_ms: ms(start.elapsed()) },
        remote_addr: remote,
        local_addr: local,
        tls: tls_info,
        sent: SentRequest { method: req.method.clone(), url: full_url, headers, body_len: req.body.len() },
        redirects: vec![],
        truncated,
    })
}

/// May credentials follow a redirect? Only to the same scheme, host and port, or when the server
/// upgrades from http to https on the standard ports.
fn same_service(a: &url::Url, b: &url::Url) -> bool {
    let upgrade = a.scheme() == "http" && b.scheme() == "https" && a.port().is_none() && b.port().is_none();
    a.host_str() == b.host_str() && (upgrade || (a.scheme() == b.scheme() && a.port_or_known_default() == b.port_or_known_default()))
}

/// Execute request following redirects according to options.
pub fn execute(req: &HttpRequest, opts: &HttpOptions) -> Result<HttpResponse, String> {
    let deadline = Deadline(if opts.timeout_ms > 0 { Some(Instant::now() + Duration::from_millis(opts.timeout_ms)) } else { None });
    let start = Instant::now();
    let mut cur = req.clone();
    let mut hops: Vec<(u16, String)> = vec![];
    let mut total_timings = Timings::default();
    loop {
        let resp = exchange(&cur, opts, &deadline);
        // Cancel ends a read as if the server had closed the connection
        if cancelled() {
            return Err("Request cancelled".into());
        }
        let mut resp = resp?;
        total_timings.dns_ms += resp.timings.dns_ms;
        total_timings.tcp_ms += resp.timings.tcp_ms;
        total_timings.tls_ms += resp.timings.tls_ms;
        let is_redirect = matches!(resp.status, 301 | 302 | 303 | 307 | 308);
        let location = resp.header("location").map(|s| s.to_string());
        if is_redirect && opts.follow_redirects && location.is_some() && (hops.len() as u32) < opts.max_redirects {
            let loc = location.unwrap();
            let base = url::Url::parse(&resp.sent.url).map_err(|e| e.to_string())?;
            let next = base.join(&loc).map_err(|e| format!("Invalid redirect location {loc}: {e}"))?;
            hops.push((resp.status, resp.sent.url.clone()));
            let mut nreq = cur.clone();
            nreq.url = next.to_string();
            if matches!(resp.status, 301 | 302 | 303) && !opts.follow_original_method && !(resp.status != 303 && cur.method == "HEAD") {
                if cur.method != "GET" && cur.method != "HEAD" {
                    nreq.method = "GET".into();
                    nreq.body.clear();
                    nreq.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type") && !k.eq_ignore_ascii_case("content-length"));
                }
            }
            if !same_service(&base, &next) && !opts.follow_auth_header {
                nreq.headers.retain(|(k, _)| !["authorization", "cookie"].contains(&k.to_ascii_lowercase().as_str()) && !cur.secret_headers.iter().any(|s| s.eq_ignore_ascii_case(k)));
            }
            nreq.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("host"));
            nreq.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("referer"));
            if !opts.remove_referer_on_redirect {
                nreq.headers.push(("Referer".into(), resp.sent.url.clone()));
            }
            cur = nreq;
            continue;
        }
        resp.redirects = hops;
        resp.timings.dns_ms = total_timings.dns_ms;
        resp.timings.tcp_ms = total_timings.tcp_ms;
        resp.timings.tls_ms = total_timings.tls_ms;
        resp.timings.total_ms = ms(start.elapsed());
        return Ok(resp);
    }
}

pub fn status_text(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        422 => "Unprocessable Entity",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// Cookie jar helpers
pub fn new_jar() -> CookieJar {
    Arc::new(Mutex::new(cookie_store::CookieStore::default()))
}

pub fn jar_from_json(s: &str) -> Option<CookieJar> {
    cookie_store::serde::json::load_all(s.as_bytes()).ok().map(|store| Arc::new(Mutex::new(store)))
}

pub fn jar_to_json(jar: &CookieJar) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let store = jar.lock().unwrap();
    cookie_store::serde::json::save_incl_expired_and_nonpersistent(&store, &mut out).ok()?;
    Some(out)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CookieInfo {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: String,
    pub http_only: bool,
    pub secure: bool,
}

pub fn list_cookies(jar: &CookieJar) -> Vec<CookieInfo> {
    let store = jar.lock().unwrap();
    store
        .iter_any()
        .map(|c| CookieInfo {
            name: c.name().to_string(),
            value: c.value().to_string(),
            domain: match &c.domain {
                cookie_store::CookieDomain::HostOnly(d) | cookie_store::CookieDomain::Suffix(d) => d.clone(),
                _ => c.domain().unwrap_or("").to_string(),
            },
            // not c.path(): that is the attribute as sent by the server, which is often missing
            path: c.path.to_string(),
            expires: match &c.expires {
                cookie_store::CookieExpiration::AtUtc(t) => t.to_string(),
                cookie_store::CookieExpiration::SessionEnd => "Session".into(),
            },
            http_only: c.http_only().unwrap_or(false),
            secure: c.secure().unwrap_or(false),
        })
        .collect()
}

pub fn remove_cookie(jar: &CookieJar, domain: &str, path: &str, name: &str) {
    let mut store = jar.lock().unwrap();
    store.remove(domain, path, name);
}

pub fn add_cookie(jar: &CookieJar, domain: &str, set_cookie: &str) -> Result<(), String> {
    let d = domain.trim().trim_start_matches('.');
    let u = url::Url::parse(&format!("https://{d}/")).map_err(|e| e.to_string())?;
    let mut store = jar.lock().unwrap();
    let raw = if set_cookie.to_lowercase().contains("domain=") { set_cookie.to_string() } else { format!("{set_cookie}; Domain={d}") };
    store.parse(&raw, &u).map(|_| ()).map_err(|e| e.to_string())
}

pub fn clear_cookies(jar: &CookieJar, domain: Option<&str>) {
    let mut store = jar.lock().unwrap();
    match domain {
        None => store.clear(),
        Some(d) => {
            let list: Vec<(String, String, String)> = store
                .iter_any()
                .filter(|c| c.domain().map(|x| x.trim_start_matches('.') == d.trim_start_matches('.')).unwrap_or(false) || matches!(&c.domain, cookie_store::CookieDomain::HostOnly(h) | cookie_store::CookieDomain::Suffix(h) if h == d))
                .map(|c| (match &c.domain {
                    cookie_store::CookieDomain::HostOnly(h) | cookie_store::CookieDomain::Suffix(h) => h.clone(),
                    _ => d.to_string(),
                }, c.path.to_string(), c.name().to_string()))
                .collect();
            for (d, p, n) in list {
                store.remove(&d, &p, &n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// Minimal server: `handler(request_no_on_this_connection, request_head)` returns the raw
    /// response, or None to close the connection without answering.
    fn serve(bind: &str, handler: impl Fn(usize, &str) -> Option<Vec<u8>> + Send + Sync + 'static) -> (u16, Arc<AtomicUsize>) {
        let l = TcpListener::bind(bind).unwrap();
        let port = l.local_addr().unwrap().port();
        let conns = Arc::new(AtomicUsize::new(0));
        let c2 = conns.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                c2.fetch_add(1, Ordering::SeqCst);
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let mut w = s.try_clone().unwrap();
                    let mut rd = BufReader::new(s);
                    for n in 0.. {
                        let mut head = String::new();
                        loop {
                            let mut line = String::new();
                            if rd.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" {
                                break;
                            }
                            head.push_str(&line);
                        }
                        let cl = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                        let mut body = vec![0u8; cl];
                        rd.read_exact(&mut body).unwrap();
                        match handler(n, &head) {
                            Some(resp) => {
                                w.write_all(&resp).unwrap();
                                if resp.windows(17).any(|x| x == b"Connection: close") {
                                    return;
                                }
                            }
                            None => return,
                        }
                    }
                });
            }
        });
        (port, conns)
    }

    fn get(url: String) -> HttpResponse {
        execute(&HttpRequest { method: "GET".into(), url, headers: vec![], body: vec![], ..Default::default() }, &HttpOptions::default()).unwrap()
    }

    #[test]
    fn local_connections_are_not_kept() {
        let (port, conns) = serve("127.0.0.1:0", |_, _| Some(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()));
        for _ in 0..2 {
            let r = get(format!("http://127.0.0.1:{port}/"));
            assert!(r.sent.headers.iter().any(|(k, v)| k == "Connection" && v == "close"));
        }
        assert_eq!(conns.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn keep_alive_reuses_connection() {
        POOL_LOOPBACK.with(|c| c.set(true));
        let (port, conns) = serve("127.0.0.1:0", |n, _| Some(format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{n}").into_bytes()));
        for i in 0..3 {
            let r = get(format!("http://127.0.0.1:{port}/"));
            assert_eq!(r.text(), i.to_string());
            assert_eq!(r.header("content-length"), Some("1"));
        }
        assert_eq!(conns.load(Ordering::SeqCst), 1);
        assert!(get(format!("http://127.0.0.1:{port}/")).sent.headers.iter().any(|(k, v)| k == "Connection" && v == "keep-alive"));
    }

    #[test]
    fn chunked_response_is_reusable() {
        POOL_LOOPBACK.with(|c| c.set(true));
        let (port, conns) = serve("127.0.0.1:0", |_, _| Some(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;ext=1\r\nde\r\n0\r\nX-Trailer: 1\r\n\r\n".to_vec()));
        assert_eq!(get(format!("http://127.0.0.1:{port}/")).text(), "abcde");
        assert_eq!(get(format!("http://127.0.0.1:{port}/")).text(), "abcde");
        assert_eq!(conns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn connection_close_and_unframed_bodies_are_not_reused() {
        POOL_LOOPBACK.with(|c| c.set(true));
        let (port, conns) = serve("127.0.0.1:0", |_, head| {
            if head.starts_with("GET /close") {
                Some(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec())
            } else {
                None
            }
        });
        assert_eq!(get(format!("http://127.0.0.1:{port}/close")).text(), "ok");
        assert_eq!(get(format!("http://127.0.0.1:{port}/close")).text(), "ok");
        assert_eq!(conns.load(Ordering::SeqCst), 2);

        // body delimited by the server closing the connection
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut b = [0u8; 4096];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\nuntil close");
            }
        });
        assert_eq!(get(format!("http://127.0.0.1:{port}/")).text(), "until close");
        assert_eq!(get(format!("http://127.0.0.1:{port}/")).text(), "until close");
    }

    #[test]
    fn stale_pooled_connection_is_retried() {
        POOL_LOOPBACK.with(|c| c.set(true));
        // every connection answers one request and then silently drops the next one
        let (port, conns) = serve("127.0.0.1:0", |n, _| if n == 0 { Some(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()) } else { None });
        for _ in 0..3 {
            let r = execute(&HttpRequest { method: "POST".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: b"x".to_vec(), ..Default::default() }, &HttpOptions::default()).unwrap();
            assert_eq!(r.text(), "ok");
        }
        assert!(conns.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn huge_chunk_size_does_not_allocate() {
        let (port, _) = serve("127.0.0.1:0", |_, _| Some(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nfffffffffff\r\nabc".to_vec()));
        let r = execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &HttpOptions::default());
        // would abort the process when the announced chunk size is allocated up front
        assert!(r.err().expect("accepted").contains("3 bytes received"));
    }

    #[test]
    fn response_limit_keeps_a_contiguous_prefix() {
        let (port, _) = serve("127.0.0.1:0", |_, _| Some(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\naaaa\r\n4\r\nbbbb\r\n1\r\nc\r\n0\r\n\r\n".to_vec()));
        let r = execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &HttpOptions { max_response_bytes: 6, ..Default::default() }).unwrap();
        assert!(r.truncated);
        assert_eq!(r.text(), "aaaabb");
    }

    #[test]
    fn localhost_does_not_wait_for_dead_ipv6() {
        // server on IPv4 only, like most dev servers; "localhost" may resolve to ::1 first
        let (port, _) = serve("127.0.0.1:0", |_, _| Some(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()));
        let t = Instant::now();
        assert_eq!(get(format!("http://localhost:{port}/")).text(), "ok");
        assert!(t.elapsed() < Duration::from_millis(1000), "took {:?}", t.elapsed());
        // a dead address in front of a live one must not block either
        let dead: SocketAddr = "[::1]:1".parse().unwrap();
        let live: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        assert!(tcp_connect(&[dead, live], &Deadline(None)).is_ok());
        assert!(tcp_connect(&[dead, "127.0.0.1:1".parse().unwrap()], &Deadline(None)).unwrap_err().contains("ECONNREFUSED"));
    }

    #[test]
    fn header_values_cannot_inject_headers() {
        let (port, _) = serve("127.0.0.1:0", |_, head| {
            let n = head.lines().filter(|l| l.to_lowercase().starts_with("x-evil")).count();
            Some(format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{n}").into_bytes())
        });
        let r = execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![("X-A".into(), "1\r\nX-Evil: 1".into())], body: vec![], ..Default::default() }, &HttpOptions::default()).unwrap();
        assert_eq!(r.text(), "0");
    }
    #[test]
    fn url_parsing() {
        let u = parse_url("https://Example.com:8443/a b?x=1 2&y=%20#frag", true).unwrap();
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, 8443);
        assert_eq!(u.target, "/a%20b?x=1%202&y=%20");
        let u = parse_url("localhost:3000", true).unwrap();
        assert_eq!(u.scheme, "http");
        assert_eq!(u.target, "/");
        let u = parse_url("http://[::1]:8080/x", true).unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.host_header(), "[::1]:8080");
    }

    #[test]
    fn decompressed_size_is_limited() {
        use std::io::Write as _;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(&vec![b'a'; 20_000_000]).unwrap();
        let gz = e.finish().unwrap();
        let (port, _) = serve("127.0.0.1:0", move |_, _| {
            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n", gz.len()).into_bytes();
            r.extend(&gz);
            Some(r)
        });
        let r = execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &HttpOptions { max_response_bytes: 1_000_000, ..Default::default() }).unwrap();
        assert!(r.truncated);
        assert_eq!(r.body.len(), 1_000_000);
        assert!(r.body.iter().all(|b| *b == b'a'));
    }

    /// Server that writes `first` and then `rest` again and again until the client goes away.
    fn endless(first: &'static [u8], rest: &'static [u8], pause: Duration) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    let _ = s.read(&mut b);
                    let _ = s.write_all(first);
                    while s.write_all(rest).is_ok() {
                        std::thread::sleep(pause);
                    }
                });
            }
        });
        port
    }

    #[test]
    fn endless_header_line_is_rejected() {
        let port = endless(b"HTTP/1.1 200 OK\r\nX: ", &[b'a'; 65536], Duration::ZERO);
        let t = Instant::now();
        let e = execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &HttpOptions { timeout_ms: 3000, ..Default::default() }).unwrap_err();
        assert!(e.contains("too large"), "{e}");
        assert!(t.elapsed() < Duration::from_millis(2500));
    }

    #[test]
    fn dripping_headers_respect_the_timeout() {
        let port = endless(b"HTTP/1.1 200 OK\r\nX: ", b"a", Duration::from_millis(50));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &HttpOptions { timeout_ms: 500, ..Default::default() }).is_err());
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(4)), Ok(true));
    }

    #[test]
    fn unencoded_url_and_method_cannot_inject_headers() {
        let (port, _) = serve("127.0.0.1:0", |_, head| {
            let n = head.lines().filter(|l| l.to_lowercase().starts_with("x-evil")).count();
            Some(format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{n}").into_bytes())
        });
        let opts = HttpOptions { disable_url_encoding: true, ..Default::default() };
        let r = execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/a?x=1 HTTP/1.1\r\nX-Evil: 1\r\nX-B: 1"), headers: vec![], body: vec![], ..Default::default() }, &opts).unwrap();
        assert_eq!(r.text(), "0");
        let r = execute(&HttpRequest { method: "GET / HTTP/1.1\r\nX-Evil: 1\r\nX-B:".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &opts);
        assert!(r.is_err() || r.unwrap().text() == "0");
    }

    #[test]
    fn cookies_without_path_attribute_can_be_removed() {
        let jar = new_jar();
        let set = |jar: &CookieJar| {
            jar.lock().unwrap().parse("a=1", &url::Url::parse("http://example.com/foo/bar").unwrap()).unwrap();
        };
        set(&jar);
        let c = list_cookies(&jar).remove(0);
        assert_eq!(c.path, "/foo");
        remove_cookie(&jar, &c.domain, &c.path, &c.name);
        assert!(list_cookies(&jar).is_empty());
        set(&jar);
        clear_cookies(&jar, Some("example.com"));
        assert!(list_cookies(&jar).is_empty());
    }

    #[test]
    fn schemeless_and_international_urls() {
        let u = parse_url("localhost:3000/cb?next=https://a.com/x", true).unwrap();
        assert_eq!((u.scheme.as_str(), u.host.as_str(), u.target.as_str()), ("http", "localhost", "/cb?next=https://a.com/x"));
        assert_eq!(parse_url("https://münchen.example/ő", true).unwrap().host, "xn--mnchen-3ya.example");
    }

    #[test]
    fn ipv6_proxy_address() {
        let p = parse_proxy("http://[::1]:3128").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("::1", 3128));
    }

    #[test]
    fn socks_lengths_are_checked() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let e = socks5_connect(&mut s, &"a".repeat(300), 80, &None).unwrap_err();
        assert!(e.contains("255"));
    }

    fn bypasses(list: &str, host: &str) -> bool {
        bypass_proxy(&ProxyCfg { url: "http://p:1".into(), bypass: list.into(), http: true, https: true }, host, 80)
    }
    #[test]
    fn proxy_bypass_patterns() {
        // Windows ProxyOverride
        assert!(bypasses("192.168.*,10.*", "192.168.1.5"));
        assert!(!bypasses("192.168.*", "192.169.1.5"));
        assert!(bypasses("*contoso*", "www.contoso.com"));
        assert!(bypasses("<local>", "intranet"));
        assert!(!bypasses("<local>", "example.com"));
        assert!(!bypasses("example.com", "api.example.com"));
        assert!(bypasses("*.example.com", "api.example.com"));
        assert!(bypasses(".example.com", "api.example.com"));
        assert!(!bypasses("example.com", "badexample.com"));
        assert!(bypasses("::1", "::1"));
        assert!(bypasses("example.com:80", "example.com") && !bypasses("example.com:81", "example.com"));
    }

    #[test]
    fn client_certificate_needs_a_host() {
        let with = |host: &str| HttpOptions { client_certs: vec![ClientCert { host: host.into(), enabled: true, ..Default::default() }], ..Default::default() };
        for (pattern, sent) in [("", false), ("  ", false), ("*", true), ("example.com", true), ("example.com:443", true), ("other.com", false)] {
            assert_eq!(client_cert_for(&with(pattern), "example.com", 443).is_some(), sent, "{pattern:?}");
        }
    }

    #[test]
    fn response_cut_off_by_the_server_is_an_error() {
        let run = |resp: &'static [u8]| {
            let (port, _) = serve("127.0.0.1:0", move |_, _| Some(resp.to_vec()));
            execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![], body: vec![], ..Default::default() }, &HttpOptions::default())
        };
        for r in [
            &b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 10\r\n\r\nabc"[..],
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc",
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
        ] {
            assert!(run(r).err().expect("accepted").contains("aborted"), "{}", String::from_utf8_lossy(r));
        }
        assert_eq!(run(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 3\r\n\r\nabc").unwrap().body, b"abc");
        assert_eq!(run(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc").unwrap().body, b"abc");
    }

    #[test]
    fn endless_body_ends_at_the_limit() {
        for head in [&b"HTTP/1.1 200 OK\r\n\r\n"[..], b"HTTP/1.1 200 OK\r\nContent-Length: 999999999999\r\n\r\n", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nfffffffffff\r\n"] {
            let port = endless(head, b"0123456789", Duration::ZERO);
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), ..Default::default() }, &HttpOptions { max_response_bytes: 100_003, ..Default::default() }));
            });
            let r = rx.recv_timeout(Duration::from_secs(10)).expect("still reading").unwrap();
            assert!(r.truncated && r.body.len() == 100_003 && r.body.ends_with(b"9012"));
        }
    }

    #[test]
    fn credentials_do_not_follow_a_redirect_to_another_service() {
        let seen = Arc::new(Mutex::new(String::new()));
        let s2 = seen.clone();
        let (target, _) = serve("127.0.0.1:0", move |_, h| {
            *s2.lock().unwrap() = h.to_lowercase();
            Some(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec())
        });
        let (port, _) = serve("127.0.0.1:0", move |_, _| Some(format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target}/\r\nContent-Length: 0\r\n\r\n").into_bytes()));
        let h = |k: &str| (k.to_string(), "s3cret".to_string());
        let req = HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), headers: vec![h("Authorization"), h("X-Api-Key"), h("Cookie"), ("X-Other".into(), "1".into())], secret_headers: vec!["x-api-key".into()], ..Default::default() };
        execute(&req, &HttpOptions::default()).unwrap();
        let got = seen.lock().unwrap().clone();
        assert!(!got.contains("s3cret") && got.contains("x-other"), "{got}");
        execute(&req, &HttpOptions { follow_auth_header: true, ..Default::default() }).unwrap();
        assert!(seen.lock().unwrap().contains("authorization: s3cret"));
    }

    #[test]
    fn same_service_rules() {
        let same = |a: &str, b: &str| same_service(&url::Url::parse(a).unwrap(), &url::Url::parse(b).unwrap());
        assert!(same("http://h/a", "http://h/b") && same("https://h/", "https://h:443/") && same("http://h/", "https://h/"));
        assert!(!same("https://h/", "http://h/") && !same("http://h:81/", "https://h/") && !same("http://h/", "http://h:81/") && !same("http://h/", "http://g/"));
    }

    /// Without a timeout, against servers that do not answer or stop in the middle.
    #[test]
    fn cancel_ends_a_waiting_request_at_once() {
        for first in [&b""[..], b"HTTP/1.1 200 OK\r\nContent-Le", b"HTTP/1.1 200 OK\r\n\r\nabc"] {
            let port = endless(first, b"", Duration::from_secs(1));
            let cancel = Arc::new(Cancel::default());
            let c2 = cancel.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                set_cancel(Some(c2));
                let _ = tx.send(execute(&HttpRequest { method: "GET".into(), url: format!("http://127.0.0.1:{port}/"), ..Default::default() }, &HttpOptions::default()));
            });
            assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
            cancel.cancel();
            let e = rx.recv_timeout(Duration::from_millis(1500)).expect("still waiting").unwrap_err();
            assert_eq!(e, "Request cancelled");
        }
    }

    #[test]
    fn cancel_does_not_reach_a_finished_connection() {
        POOL_LOOPBACK.with(|c| c.set(true));
        let (port, conns) = serve("127.0.0.1:0", |_, _| Some(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec()));
        let cancel = Arc::new(Cancel::default());
        set_cancel(Some(cancel.clone()));
        get(format!("http://127.0.0.1:{port}/"));
        set_cancel(None);
        cancel.cancel();
        get(format!("http://127.0.0.1:{port}/"));
        assert_eq!(conns.load(Ordering::SeqCst), 1);
    }
}
