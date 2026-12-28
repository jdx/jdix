//! Blocking HTTPS downloads for mise-pkg tools.
//!
//! Requests use [ureq] with rustls and the *ring* crypto provider, and trust
//! the system's root certificates as loaded by `rustls-native-certs`. That
//! crate reads `SSL_CERT_FILE` and `SSL_CERT_DIR` in place of the platform
//! store when either is set.
//!
//! Only `https://` URLs are fetched, redirects included, and at most
//! [MAX_REDIRECTS] redirects are followed. Nothing is read from the user's
//! environment beyond those root certificates: no credentials, no netrc, no
//! cookies and no proxy variables. A caller that honors a proxy passes it as
//! [Proxy], whose credentials go only to the proxy. Bodies are returned as sent, without content decoding. Callers
//! verify what they download against a signature or a pinned hash.
//!
//! Each response body is a [jdix_core::progress] task labeled
//! `downloading <url>`, counting bytes against the `Content-Length` when the
//! server sends one. It ends when the body is dropped, as failed if a read
//! failed.
use jdix_core::checks;
use jdix_core::progress::Task;
use jdix_core::redact;
use jdix_core::unavailable;
use std::fmt;
use std::io::{self, Read};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use ureq::config::{AutoHeaderValue, RedirectAuthHeaders};
use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, BodyReader, ResponseExt};

/// The most redirects followed for one request.
pub const MAX_REDIRECTS: u32 = 5;

/// How long one read or write on a connection may wait for progress. A slow
/// but moving download is never cut off.
pub const IO_TIMEOUT: Duration = Duration::from_secs(60);

/// How many times [Http::send_retrying] sends a request before it gives up.
pub const MAX_ATTEMPTS: u32 = 5;

/// The longest `Retry-After` that [Http::send_retrying] waits for. It gives up
/// at once if a server asks for more.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

const USER_AGENT: &str = concat!("mise-pkg-http/", env!("CARGO_PKG_VERSION"));

/// How often one request was sent, and whether to send it again. A caller that
/// asks several servers keeps one of these for each. See [Http::attempt].
#[derive(Debug, Default)]
pub struct Retry {
    sent: u32,
    wait: Option<Duration>,
}

impl Retry {
    /// How long to wait before the next attempt, or `None` if the last answer
    /// was final.
    pub fn wait(&mut self) -> Option<Duration> {
        self.wait.take()
    }

    /// Record an attempt that ended with `err`, and the wait the server asked for.
    pub fn failed(&mut self, err: &io::Error, retry_after: Option<Duration>) {
        self.sent += 1;
        let backoff = Duration::from_secs(1 << (self.sent - 1).min(6));
        let asked = retry_after.unwrap_or(backoff);
        self.wait = (is_temporary(err) && self.sent < MAX_ATTEMPTS && asked <= MAX_RETRY_AFTER)
            .then_some(asked);
    }
}

/// An HTTPS client.
///
/// Clients with the same `connect_timeout` share one connection pool in the
/// process, so repeated requests to a host can reuse a connection.
#[derive(Clone, Debug)]
pub struct Http {
    /// Refuse every request before any network access.
    pub offline: bool,
    /// Seconds allowed to connect, including the TLS handshake. 0 sets no
    /// limit of our own.
    pub connect_timeout: u64,
    /// Tunnel requests through this proxy.
    pub proxy: Option<Proxy>,
}

/// A proxy that requests go through, as upstream's downloads accept it:
/// `http://` and `https://` proxies tunnel with `CONNECT`, and `socks4://`,
/// `socks4a://`, `socks5://` and `socks5h://` are SOCKS proxies. Credentials
/// in the URL go only to the proxy, as Basic authentication to an HTTP(S)
/// proxy or RFC 1929 username and password to SOCKS5, and never appear in an
/// error. SOCKS4 has no password, so a SOCKS4 URL with credentials is an
/// error rather than a connection made without them.
#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub url: String,
    /// Hosts reached directly, as in `NO_PROXY`: a name, which also covers
    /// its subdomains, a `.domain`, an IP address, or `*` for every host.
    pub no_proxy: Vec<String>,
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("url", &self.redacted())
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

const PROXY_SCHEMES: [&str; 6] = ["http", "https", "socks4", "socks4a", "socks5", "socks5h"];

impl Proxy {
    /// The URL with any credentials replaced, for messages.
    pub fn redacted(&self) -> String {
        redact_url(&self.url)
    }

    fn agent_proxy(&self) -> io::Result<ureq::Proxy> {
        let url = self.redacted();
        let invalid = |why: &str| io::Error::other(format!("proxy '{url}': {why}"));
        let scheme = self.url.split_once("://").map(|(scheme, _)| scheme);
        if !scheme.is_some_and(|scheme| PROXY_SCHEMES.contains(&scheme)) {
            return Err(invalid(
                "unsupported scheme; use http, https, socks4, socks4a, socks5 or socks5h",
            ));
        }
        // ureq's own errors can quote the URL, credentials included.
        let parsed = ureq::Proxy::new(&self.url).map_err(|_| invalid("not a valid proxy URL"))?;
        if matches!(scheme, Some("socks4" | "socks4a")) && parsed.username().is_some() {
            return Err(invalid(
                "SOCKS4 proxies take no password; use socks5:// for an authenticated proxy",
            ));
        }
        let mut builder = ureq::Proxy::builder(parsed.protocol())
            .host(parsed.host())
            .port(parsed.port())
            .resolve_target(parsed.resolve_target());
        if let Some(user) = parsed.username() {
            builder = builder.username(user);
        }
        if let Some(password) = parsed.password() {
            builder = builder.password(password);
        }
        for host in &self.no_proxy {
            builder = builder.no_proxy(host);
        }
        builder
            .build()
            .map_err(|_| invalid("not a valid proxy URL"))
    }
}

/// `url` with anything that may be credentials replaced by `***`, for
/// messages: the user info, and the values in the query and fragment. When
/// the URL is malformed, as with an unescaped `/` in a password, more is
/// replaced rather than less. See [jdix_core::redact].
pub fn redact_url(url: &str) -> String {
    redact::url(url)
}

/// `url` for a question whether to use it: like [redact_url], but an error if
/// it is not certain which host a request for `url` goes to. A `file://` URL is
/// a local path and shown whole.
pub fn url_to_approve(url: &str) -> io::Result<String> {
    if url.starts_with("file://") {
        return Ok(url.to_owned());
    }
    let shown = redact_url(url);
    match (request_target(url), request_target(&shown)) {
        (Some(asked), Some(named)) if asked == named => Ok(shown),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the host of the URL '{shown}' is not certain"),
        )),
    }
}

/// The scheme, host and port that a request for `url` goes to.
fn request_target(url: &str) -> Option<(String, String, Option<u16>)> {
    let uri = url.parse::<ureq::http::Uri>().ok()?;
    let scheme = uri.scheme_str()?;
    let authority = uri.authority()?;
    let (host, port) = (authority.host(), authority.port_u16());
    // The parser ignores a port that is none, which can be half a password.
    let end = port.map_or(host.to_owned(), |_| format!("{host}:"));
    let place = authority.as_str().rsplit('@').next()?;
    let whole = match port {
        Some(_) => place.starts_with(&end),
        None => place == end,
    };
    (whole && !host.is_empty()).then(|| (scheme.to_owned(), host.to_owned(), port))
}

/// `text` with [redact_url] applied to every URL that it quotes, for messages.
pub fn redact_text(text: &str) -> String {
    redact::text(text).into_owned()
}

/// `text` with the credentials of `url` replaced by `***` wherever they
/// appear, for messages that may quote `url` in another form.
fn scrub(text: &str, url: &str) -> String {
    let text = redact::text(text);
    let authority = url.find("://").map_or(url, |at| &url[at + 3..]);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    match authority.rsplit_once('@') {
        Some((user, _)) if !user.is_empty() => text.replace(user, "***"),
        _ => text.into_owned(),
    }
}

/// An HTTP status that was not a success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(pub u16);

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP status {}", self.0)
    }
}

impl std::error::Error for Status {}

/// Whether an error is a definite 404.
pub fn is_not_found(err: &io::Error) -> bool {
    err.get_ref()
        .and_then(|e| e.downcast_ref::<Status>())
        .is_some_and(|s| s.0 == 404)
}

enum BodySource {
    Ureq(BodyReader<'static>),
    // Mutex preserves Body: Sync while Read::read uses get_mut() with no locking overhead.
    Boxed(Mutex<Box<dyn Read + Send>>),
}

/// A response body, read from the connection as the caller reads it.
pub struct Body {
    reader: BodySource,
    url: String,
    link: Option<String>,
    task: Option<Task>,
}

impl Body {
    /// Construct a body from an arbitrary streaming reader, final URL, and
    /// optional `Link` header lines. Used by custom transports.
    pub fn from_reader(reader: Box<dyn Read + Send>, url: String, link: Option<String>) -> Self {
        Self {
            reader: BodySource::Boxed(Mutex::new(reader)),
            url,
            link,
            task: None,
        }
    }

    /// The `Link` headers of the response that answered, one per line. After
    /// [Http::send_retrying_with_links], those of each redirect before it come
    /// first, in the order they came.
    pub fn link(&self) -> Option<&str> {
        self.link.as_deref()
    }

    /// The URL that answered, after any redirects.
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// How to follow redirects.
#[derive(Clone, Copy)]
enum Redirects<'a> {
    /// To any HTTPS URL.
    Any,
    /// To these hosts only.
    Within(&'a [&'a str]),
    /// To any HTTPS URL, and keep the `Link` headers on the way.
    Links,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = match &mut self.reader {
            BodySource::Ureq(reader) => reader.read(buf),
            BodySource::Boxed(reader) => reader
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .read(buf),
        };
        match result {
            Ok(n) => {
                if let Some(task) = &self.task {
                    task.advance(n as u64);
                }
                Ok(n)
            }
            Err(err) => {
                if let Some(task) = self.task.take() {
                    task.fail();
                }
                Err(read_error(err))
            }
        }
    }
}

/// `err` of reading a body. A timeout there is one like any other, but ureq gives it no kind.
fn read_error(err: io::Error) -> io::Error {
    let ureq = err.get_ref().and_then(|err| err.downcast_ref());
    match ureq {
        Some(ureq::Error::Timeout(_)) => io::Error::new(io::ErrorKind::TimedOut, err),
        _ => err,
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        // A caller may stop reading once it has what it needs.
        if let Some(task) = self.task.take() {
            task.finish();
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body").finish_non_exhaustive()
    }
}

// Transports hand bodies to other threads.
const _: fn() = || {
    fn send<T: Send>() {}
    send::<Body>();
};

impl Http {
    /// GET `url` and return the body. Non-2xx statuses are errors carrying [Status].
    pub fn get(&self, url: &str) -> io::Result<Body> {
        self.send(url, &[], None)
    }

    /// POST `body` to `url` when given, otherwise GET it, with extra `headers`.
    /// Non-2xx statuses are errors carrying [Status].
    pub fn send(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<Body> {
        self.check(url)?;
        let agent = shared_agent(self.connect_timeout, self.proxy.as_ref())?;
        request(&agent, url, headers, body, Redirects::Any, &mut None)
    }

    /// Like [Http::send], but sends the request up to [MAX_ATTEMPTS] times while
    /// the server answers with a temporary error: status 408, 429, 500, 502,
    /// 503 or 504. Only use it for a POST that is safe to repeat.
    ///
    /// It waits 1, 2, 4 and 8 seconds between attempts, or as long as a
    /// `Retry-After` in seconds asks, up to [MAX_RETRY_AFTER]. Failed
    /// connections and other statuses are not retried, nor is a body that
    /// breaks off while the caller reads it.
    pub fn send_retrying(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<Body> {
        self.check(url)?;
        let agent = shared_agent(self.connect_timeout, self.proxy.as_ref())?;
        request_retrying(
            &agent,
            url,
            headers,
            body,
            Redirects::Any,
            std::thread::sleep,
        )
    }

    /// Like [Http::send_retrying], but nothing is sent to a host that is not
    /// in `hosts`, not even after a redirect: that is an error. Each is a host
    /// name, which means port 443, or `host:port`.
    pub fn send_retrying_to(
        &self,
        hosts: &[&str],
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<Body> {
        self.check(url)?;
        let agent = shared_agent(self.connect_timeout, self.proxy.as_ref())?;
        request_retrying(
            &agent,
            url,
            headers,
            body,
            Redirects::Within(hosts),
            std::thread::sleep,
        )
    }

    /// Like [Http::send_retrying], but keeps the `Link` headers of every
    /// response on the way for [Body::link]. A server can send one with a
    /// redirect.
    pub fn send_retrying_with_links(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<Body> {
        self.check(url)?;
        let agent = shared_agent(self.connect_timeout, self.proxy.as_ref())?;
        request_retrying(
            &agent,
            url,
            headers,
            body,
            Redirects::Links,
            std::thread::sleep,
        )
    }

    /// GET `url` once and record a failure in `retry`, for a caller that waits
    /// and repeats the request itself. The rules are those of [Http::send_retrying].
    pub fn attempt(&self, url: &str, retry: &mut Retry) -> io::Result<Body> {
        self.check(url)?;
        let agent = shared_agent(self.connect_timeout, self.proxy.as_ref())?;
        attempt(&agent, url, &[], None, Redirects::Any, retry)
    }

    /// GET `url` once, for something that can also be had elsewhere. It is an error if
    /// looking up the host or the connection takes longer than `limit`, or if the server then sends nothing for
    /// that long, also in the body.
    pub fn get_within(&self, url: &str, limit: Duration) -> io::Result<Body> {
        self.check(url)?;
        let connect = match self.connect_timeout {
            0 => limit,
            seconds => limit.min(Duration::from_secs(seconds)),
        };
        let limits = Limits {
            resolve: Some(connect),
            connect: Some(connect),
            io: limit,
        };
        let agent = agent_within(limits, self.proxy.as_ref())?;
        request(&agent, url, &[], None, Redirects::Any, &mut None)
    }

    fn check(&self, url: &str) -> io::Result<()> {
        if self.offline {
            return Err(unavailable::error(
                io::ErrorKind::Other,
                format!("cannot download '{}' in offline mode", redact_url(url)),
            ));
        }
        if !url.starts_with("https://") {
            return Err(io::Error::other(format!(
                "refusing non-HTTPS URL '{}'",
                redact_url(url)
            )));
        }
        Ok(())
    }
}

/// Read a whole body with a limit.
pub fn read_limited(mut r: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(io::Error::other("response is too large"));
    }
    Ok(buf)
}

/// The process's agent for `connect_timeout` and `proxy`, built on first
/// use.
fn shared_agent(connect_timeout: u64, proxy: Option<&Proxy>) -> io::Result<Agent> {
    let connect = (connect_timeout > 0).then(|| Duration::from_secs(connect_timeout));
    agent_within(Limits::usual(connect), proxy)
}

/// How long an agent waits.
#[derive(Clone, Copy, PartialEq)]
struct Limits {
    /// For the address of the host.
    resolve: Option<Duration>,
    connect: Option<Duration>,
    /// For each read and write.
    io: Duration,
}

impl Limits {
    const fn usual(connect: Option<Duration>) -> Self {
        Self {
            resolve: None,
            connect,
            io: IO_TIMEOUT,
        }
    }
}

/// [shared_agent] with other limits.
fn agent_within(limits: Limits, proxy: Option<&Proxy>) -> io::Result<Agent> {
    type Agents = Vec<((Limits, Option<Proxy>), Agent)>;
    static AGENTS: Mutex<Agents> = Mutex::new(Vec::new());
    let key = (limits, proxy.cloned());
    let roots = system_roots()?;
    let mut agents = AGENTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, agent)) = agents.iter().find(|(k, _)| *k == key) {
        return Ok(agent.clone());
    }
    let agent = new_agent(limits, roots, proxy)?;
    agents.push((key, agent.clone()));
    Ok(agent)
}

/// The system's root certificates, loaded once per process.
fn system_roots() -> io::Result<RootCerts> {
    static ROOTS: OnceLock<Result<RootCerts, String>> = OnceLock::new();
    ROOTS
        .get_or_init(load_system_roots)
        .clone()
        .map_err(io::Error::other)
}

fn load_system_roots() -> Result<RootCerts, String> {
    let loaded = rustls_native_certs::load_native_certs();
    if loaded.certs.is_empty() {
        let mut msg = String::from(
            "no root certificates could be loaded from the system; \
             set SSL_CERT_FILE to a PEM bundle",
        );
        for err in &loaded.errors {
            msg.push_str(&format!(": {err}"));
        }
        return Err(msg);
    }
    Ok(RootCerts::from(
        loaded
            .certs
            .iter()
            .map(|cert| Certificate::from_der(cert).to_owned()),
    ))
}

/// rustls's *ring* provider. rustls deprecates it because *ring* has no
/// post-quantum key exchange, but the alternative, aws-lc-rs, bundles
/// OpenSSL-licensed code that the workspace's license policy does not allow.
#[expect(deprecated, reason = "aws-lc-rs is not license-compatible")]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn new_agent(limits: Limits, roots: RootCerts, proxy: Option<&Proxy>) -> io::Result<Agent> {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(roots)
        .unversioned_rustls_crypto_provider(Arc::new(ring_provider()))
        .build();
    let proxy = proxy.map(Proxy::agent_proxy).transpose()?;
    Ok(Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .proxy(proxy)
        .max_redirects(MAX_REDIRECTS)
        .max_redirects_will_error(true)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .user_agent(USER_AGENT)
        // Ask for the bytes as stored, even if another crate turns on ureq's
        // decompression features.
        .accept_encoding(AutoHeaderValue::None)
        .timeout_resolve(limits.resolve)
        .timeout_connect(limits.connect)
        .timeout_per_read(Some(limits.io))
        .timeout_per_write(Some(limits.io))
        .tls_config(tls)
        .build()
        .new_agent())
}

fn is_redirect_stripped_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("private-token")
}

fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn is_https_url(url: &str) -> bool {
    url.as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
}

fn resolve_redirect_url(base: &str, location: &str) -> io::Result<String> {
    if location.is_empty() {
        return Err(download_error(base, ureq::Error::RedirectFailed));
    }
    if has_uri_scheme(location) {
        return Ok(location.to_owned());
    }
    if location.starts_with("//") {
        return Ok(format!("https:{location}"));
    }
    let scheme_end = base
        .find("://")
        .map(|i| i + 3)
        .ok_or_else(|| download_error(base, ureq::Error::RedirectFailed))?;
    let rest = &base[scheme_end..];
    let path_start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let origin = &base[..scheme_end + path_start];
    if location.starts_with('/') {
        return Ok(format!("{origin}{location}"));
    }
    let base_path = rest[path_start..].split(['?', '#']).next().unwrap_or("");
    if location.starts_with('?') {
        let path = if base_path.is_empty() { "/" } else { base_path };
        return Ok(format!("{origin}{path}{location}"));
    }
    let dir = match base_path.rfind('/') {
        Some(i) => &base_path[..=i],
        None => "/",
    };
    Ok(format!("{origin}{dir}{location}"))
}

fn send_once(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    max_redirects: u32,
    max_redirects_will_error: bool,
) -> io::Result<ureq::http::Response<ureq::Body>> {
    let send = || match body {
        Some(body) => {
            let mut req = agent
                .post(url)
                .config()
                .max_redirects(max_redirects)
                .max_redirects_will_error(max_redirects_will_error)
                .build();
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            req.send(body)
        }
        None => {
            let mut req = agent
                .get(url)
                .config()
                .max_redirects(max_redirects)
                .max_redirects_will_error(max_redirects_will_error)
                .build();
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            req.call()
        }
    };
    let result = match needs_thread(agent, url, max_redirects) {
        true => {
            check_thread(url)?;
            catch_no_thread(url, send)?
        }
        false => send(),
    };
    result.map_err(|err| download_error(url, err))
}

/// Whether ureq may look up the name of a host or a proxy on a new thread. It does so if
/// there is a timeout for that. A redirect that it follows can lead from a host without the
/// proxy to one with it.
fn needs_thread(agent: &Agent, url: &str, max_redirects: u32) -> bool {
    let config = agent.config();
    if config.timeouts().resolve.is_some() {
        return true;
    }
    let Some(proxy) = config.proxy() else {
        return false;
    };
    let direct = || url.parse().is_ok_and(|uri| proxy.is_no_proxy(&uri));
    config.timeouts().connect.is_some() && (max_redirects > 0 || !direct())
}

/// ureq panics if the system refuses it a thread, so find out before that.
fn check_thread(url: &str) -> io::Result<()> {
    match std::thread::Builder::new().spawn(|| {}) {
        Ok(thread) => {
            let _ = thread.join();
            Ok(())
        }
        Err(err) => Err(no_thread(url, err.kind(), &err.to_string())),
    }
}

fn no_thread(url: &str, kind: io::ErrorKind, reason: &str) -> io::Error {
    io::Error::new(
        kind,
        format!(
            "unable to download '{}': the system allows no further thread: {reason}",
            redact_url(url)
        ),
    )
}

/// Run `send`, for which ureq may start a thread. The system can still refuse that one after
/// [check_thread], and then the panic of [std::thread::spawn] is an error here.
fn catch_no_thread<T>(url: &str, send: impl FnOnce() -> T) -> io::Result<T> {
    // Nothing that `send` borrows is used again but the agent, which has no lock then.
    std::panic::catch_unwind(AssertUnwindSafe(send)).or_else(|panic| {
        let reason = panic
            .downcast_ref::<String>()
            .and_then(|text| text.strip_prefix("failed to spawn thread: "));
        match reason {
            Some(reason) => Err(no_thread(url, io::ErrorKind::WouldBlock, reason)),
            None => std::panic::resume_unwind(panic),
        }
    })
}

fn request_retrying(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    redirects: Redirects<'_>,
    mut wait: impl FnMut(Duration),
) -> io::Result<Body> {
    let mut retry = Retry::default();
    loop {
        let result = attempt(agent, url, headers, body, redirects, &mut retry);
        match retry.wait() {
            Some(asked) if result.is_err() => wait(asked),
            _ => return result,
        }
    }
}

fn attempt(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    redirects: Redirects<'_>,
    retry: &mut Retry,
) -> io::Result<Body> {
    let mut retry_after = None;
    let result = request(agent, url, headers, body, redirects, &mut retry_after);
    if let Err(err) = &result {
        retry.failed(err, retry_after);
    }
    result
}

/// Whether `err` is a status that [Http::send_retrying] retries. curl's
/// `--retry` documents the same ones as transient.
fn is_temporary(err: &io::Error) -> bool {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<Status>())
        .is_some_and(|status| matches!(status.0, 408 | 429 | 500 | 502 | 503 | 504))
}

/// Where `response` redirects to, if it does: an HTTPS URL.
fn redirect_target(
    url: &str,
    response: &ureq::http::Response<ureq::Body>,
) -> io::Result<Option<String>> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(location) = response.headers().get("location") else {
        return Ok(None);
    };
    let location = location
        .to_str()
        .map_err(|_| download_error(url, ureq::Error::RedirectFailed))?;
    let target = resolve_redirect_url(url, location)?;
    if !is_https_url(&target) {
        return Err(refused_redirect(&target));
    }
    Ok(Some(target))
}

/// A server's answer leads to a URL without HTTPS.
fn refused_redirect(target: &str) -> io::Error {
    let message = format!("refusing non-HTTPS URL '{}'", redact_url(target));
    checks::refused(&message);
    io::Error::other(message)
}

fn redirect_headers<'a>(headers: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    headers
        .iter()
        .copied()
        .filter(|(name, _)| !is_redirect_stripped_header(name))
        .collect()
}

/// Whether a redirect repeats a POST as one.
fn keeps_body(response: &ureq::http::Response<ureq::Body>) -> bool {
    !matches!(response.status().as_u16(), 301..=303)
}

fn link_headers(response: &ureq::http::Response<ureq::Body>) -> Vec<String> {
    let values = response.headers().get_all("link").iter();
    values
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect()
}

/// Follow redirects here, to look at each host before anything is sent there
/// and at the headers of each response.
fn send_following(
    agent: &Agent,
    hosts: Option<&[&str]>,
    links: &mut Vec<String>,
    url: &str,
    headers: &[(&str, &str)],
    mut body: Option<&[u8]>,
) -> io::Result<ureq::http::Response<ureq::Body>> {
    let mut at = url.to_owned();
    let mut headers = headers.to_vec();
    for _ in 0..=MAX_REDIRECTS {
        if let Some(hosts) = hosts {
            check_host(hosts, url, &at)?;
        }
        let response = send_once(agent, &at, &headers, body, 0, false)?;
        links.extend(link_headers(&response));
        let Some(target) = redirect_target(&at, &response)? else {
            return Ok(response);
        };
        headers = redirect_headers(&headers);
        body = body.filter(|_| keeps_body(&response));
        at = target;
    }
    Err(download_error(url, ureq::Error::TooManyRedirects))
}

/// `at` is `url` or what it redirects to. Parsed as ureq does it.
fn check_host(hosts: &[&str], url: &str, at: &str) -> io::Result<()> {
    let uri: ureq::http::Uri = at
        .parse()
        .map_err(|_| download_error(url, ureq::Error::BadUri(at.to_owned())))?;
    let name = uri.host().unwrap_or_default();
    let port = uri.port_u16().unwrap_or(443);
    let full = format!("{name}:{port}");
    let is_this = |host: &&str| {
        host.eq_ignore_ascii_case(&full) || (port == 443 && host.eq_ignore_ascii_case(name))
    };
    if hosts.iter().any(is_this) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "refusing to send the request for '{}' to {full}: only {} may get it",
        redact_url(url),
        hosts.join(" and ")
    )))
}

/// Send one request. An error status sets `retry_after` if the server gave one
/// in seconds.
fn request(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    redirects: Redirects<'_>,
    retry_after: &mut Option<Duration>,
) -> io::Result<Body> {
    let has_private_token = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("private-token"));
    let mut links = Vec::new();
    let response = if let Redirects::Within(hosts) = redirects {
        send_following(agent, Some(hosts), &mut links, url, headers, body)?
    } else if let Redirects::Links = redirects {
        send_following(agent, None, &mut links, url, headers, body)?
    } else if has_private_token {
        // ureq's RedirectAuthHeaders::Never only strips Authorization, not
        // custom credential headers such as GitLab's PRIVATE-TOKEN. Handle the
        // first hop ourselves so any redirect drops both before ureq follows
        // the remaining hops.
        let first = send_once(agent, url, headers, body, 0, false)?;
        match redirect_target(url, &first)? {
            Some(target) => send_once(
                agent,
                &target,
                &redirect_headers(headers),
                body.filter(|_| keeps_body(&first)),
                MAX_REDIRECTS - 1,
                true,
            )?,
            None => first,
        }
    } else {
        send_once(agent, url, headers, body, MAX_REDIRECTS, true)?
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        *retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        return Err(io::Error::other(Status(status)));
    }
    let final_url = response.get_uri().to_string();
    if !matches!(redirects, Redirects::Links) {
        links = link_headers(&response);
    }
    let link = (!links.is_empty()).then(|| links.join("\n"));
    let body = response.into_body();
    let task = Task::bytes(
        format!("downloading {}", redact_url(url)),
        body.content_length(),
    );
    Ok(Body {
        reader: BodySource::Ureq(body.into_reader()),
        url: final_url,
        link,
        task: Some(task),
    })
}

/// Whether the name of a host could not be looked up, as without a network. The standard
/// library has no kind for that, only this text.
fn is_lookup(err: &io::Error) -> bool {
    err.to_string()
        .starts_with("failed to lookup address information")
}

fn download_error(url: &str, err: ureq::Error) -> io::Error {
    let kind = match &err {
        ureq::Error::RequireHttpsOnly(target) => {
            return refused_redirect(target);
        }
        ureq::Error::Io(err) => err.kind(),
        ureq::Error::Timeout(_) => io::ErrorKind::TimedOut,
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => io::ErrorKind::InvalidInput,
        _ => io::ErrorKind::Other,
    };
    // ureq's own message can quote the URL or a redirect, credentials included.
    let reason = match &err {
        ureq::Error::BadUri(target) => format!("bad uri: {}", redact_url(target)),
        err => scrub(&err.to_string(), url),
    };
    let message = format!("unable to download '{}': {reason}", redact_url(url));
    // Not what can also be an answer that was refused, such as a wrong certificate.
    let no_answer = match &err {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::Timeout(_) => true,
        ureq::Error::Io(err) => err.kind() == io::ErrorKind::UnexpectedEof || is_lookup(err),
        _ => false,
    };
    match no_answer {
        true => unavailable::error(kind, message),
        false => io::Error::new(kind, message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    const CONNECT: Option<Duration> = Some(Duration::from_secs(5));
    const LIMITS: Limits = Limits::usual(CONNECT);

    #[test]
    fn only_a_missing_answer_is_unavailable() {
        let made = |err| unavailable::is_unavailable(&download_error("https://a.example/", err));
        assert!(made(ureq::Error::HostNotFound));
        // Names below .invalid never exist, with a network or without one.
        let lookup = std::net::ToSocketAddrs::to_socket_addrs("cache.invalid:443");
        assert!(made(ureq::Error::Io(lookup.err().unwrap())));
        assert!(made(ureq::Error::ConnectionFailed));
        assert!(made(ureq::Error::Io(io::ErrorKind::ConnectionReset.into())));
        assert!(!made(ureq::Error::Tls("wrong certificate")));
        assert!(!made(ureq::Error::Io(io::ErrorKind::InvalidData.into())));
        assert!(!made(ureq::Error::RequireHttpsOnly("http://a".into())));
    }

    #[test]
    fn offline_refuses_before_network() {
        let http = Http {
            offline: true,
            connect_timeout: 1,
            proxy: None,
        };
        let err = http.get("https://example.invalid/x").unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot download 'https://example.invalid/x' in offline mode"
        );
        assert!(!is_not_found(&err));
    }

    #[test]
    fn a_server_that_says_nothing_is_not_waited_for() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/x", listener.local_addr().unwrap());
        for connect_timeout in [0, 60] {
            let http = Http {
                offline: false,
                connect_timeout,
                proxy: None,
            };
            let started = std::time::Instant::now();
            let err = http.get_within(&url, Duration::from_secs(1)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
            assert!(started.elapsed() < Duration::from_secs(20));
        }
    }

    #[test]
    fn refuses_non_https() {
        let http = Http {
            offline: false,
            connect_timeout: 1,
            proxy: None,
        };
        for url in [
            "http://example.invalid/x",
            "HTTPS://example.invalid",
            "file:///etc/passwd",
        ] {
            let err = http.send(url, &[], Some(b"x")).unwrap_err();
            assert_eq!(err.to_string(), format!("refusing non-HTTPS URL '{url}'"));
        }
    }

    #[test]
    fn not_found_only_for_404() {
        assert!(is_not_found(&io::Error::other(Status(404))));
        assert!(!is_not_found(&io::Error::other(Status(403))));
        assert!(!is_not_found(&io::Error::other("HTTP status 404")));
        assert!(!is_not_found(&io::Error::from(io::ErrorKind::NotFound)));
    }

    #[test]
    fn read_limited_allows_exactly_the_limit() {
        assert_eq!(read_limited(&b"abcd"[..], 4).unwrap(), b"abcd");
        assert_eq!(read_limited(&b""[..], 0).unwrap(), b"");
        assert_eq!(read_limited(&b"x"[..], u64::MAX).unwrap(), b"x");
        let err = read_limited(&b"abcde"[..], 4).unwrap_err();
        assert_eq!(err.to_string(), "response is too large");
    }

    struct Request {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Request {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    struct Response {
        status: u16,
        location: Option<String>,
        retry_after: Option<&'static str>,
        links: &'static [&'static str],
        body: Vec<u8>,
    }

    fn ok(body: impl Into<Vec<u8>>) -> Response {
        Response {
            status: 200,
            location: None,
            retry_after: None,
            links: &[],
            body: body.into(),
        }
    }

    fn redirect(location: String) -> Response {
        Response {
            status: 302,
            location: Some(location),
            retry_after: None,
            links: &[],
            body: Vec::new(),
        }
    }

    fn status(status: u16) -> Response {
        Response {
            status,
            location: None,
            retry_after: None,
            links: &[],
            body: b"error page".to_vec(),
        }
    }

    /// A TLS server on 127.0.0.1 with a fresh self-signed certificate. It
    /// answers each connection once, then closes it.
    struct Server {
        port: u16,
        cert: CertificateDer<'static>,
    }

    impl Server {
        fn start(handler: impl Fn(&Request, u16) -> Response + Send + 'static) -> Self {
            let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
            let cert = key.cert.der().clone();
            let private =
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()));
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(ring_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], private)
                .unwrap();
            let config = Arc::new(config);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for tcp in listener.incoming() {
                    let Ok(tcp) = tcp else { continue };
                    let conn = rustls::ServerConnection::new(config.clone()).unwrap();
                    let stream = rustls::StreamOwned::new(conn, tcp);
                    // A failed handshake is part of some tests.
                    let _ = answer(stream, &handler, port);
                }
            });
            Server { port, cert }
        }

        fn url(&self, path: &str) -> String {
            format!("https://127.0.0.1:{}{path}", self.port)
        }

        fn roots(&self) -> RootCerts {
            RootCerts::from([Certificate::from_der(&self.cert).to_owned()])
        }

        fn agent(&self) -> Agent {
            new_agent(LIMITS, self.roots(), None).unwrap()
        }
    }

    fn answer(
        stream: rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>,
        handler: &impl Fn(&Request, u16) -> Response,
        port: u16,
    ) -> io::Result<()> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut headers = Vec::new();
        loop {
            line.clear();
            reader.read_line(&mut line)?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_string(), value.trim().to_string()));
            }
        }
        let mut request = Request {
            method,
            path,
            headers,
            body: Vec::new(),
        };
        if let Some(end) = request.path.strip_prefix("/half/") {
            let mut stream = reader.into_inner();
            stream.write_all(b"HTTP/1.1 200 X\r\ncontent-length: 8\r\n\r\nhalf")?;
            stream.flush()?;
            if end == "stalls" {
                // Until the client goes.
                stream.sock.read_to_end(&mut Vec::new())?;
            }
            // The client has the first half by then. With a request that was not read to
            // its end, this resets the connection.
            std::thread::sleep(Duration::from_millis(300));
            return Ok(());
        }
        let length: usize = request
            .header("content-length")
            .map_or(0, |v| v.parse().unwrap());
        request.body.resize(length, 0);
        reader.read_exact(&mut request.body)?;
        let response = handler(&request, port);
        let mut stream = reader.into_inner();
        let mut head = format!(
            "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n",
            response.status,
            response.body.len()
        );
        if let Some(location) = response.location {
            head.push_str(&format!("location: {location}\r\n"));
        }
        if let Some(seconds) = response.retry_after {
            head.push_str(&format!("retry-after: {seconds}\r\n"));
        }
        for link in response.links {
            head.push_str(&format!("link: {link}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        stream.write_all(&response.body)?;
        stream.conn.send_close_notify();
        stream.flush()
    }

    fn fetch(
        server: &Server,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<Vec<u8>> {
        let body = request(
            &server.agent(),
            &server.url(path),
            headers,
            body,
            Redirects::Any,
            &mut None,
        )?;
        read_limited(body, 1 << 20)
    }

    #[test]
    fn a_timeout_in_an_answer_is_one_too() {
        let server = Server::start(|_, _| panic!("answered already"));
        let limits = Limits {
            io: Duration::from_secs(1),
            ..LIMITS
        };
        let agent = new_agent(limits, server.roots(), None).unwrap();
        let read = |end: &str, sent: Option<&[u8]>| {
            let url = server.url(&format!("/half/{end}"));
            let body = request(&agent, &url, &[], sent, Redirects::Any, &mut None);
            read_limited(body.unwrap(), 100).unwrap_err()
        };
        let err = read("stalls", None);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(unavailable::is_unavailable(&err));
        // The answer can be wrong, too, if it just ends.
        assert!(!unavailable::is_unavailable(&read("ends", None)));
        // So can one that is reset: ureq reports both in the same way.
        let err = read("resets", Some(&[0; 1 << 16]));
        assert!(!unavailable::is_unavailable(&err), "{err}");
    }

    /// Answer with `answers` in turn, repeating the last one. Returns the
    /// result, the waits in seconds and how many requests arrived.
    fn retry(
        answers: Vec<(u16, Option<&'static str>)>,
        body: Option<&[u8]>,
    ) -> (io::Result<Vec<u8>>, Vec<u64>, usize) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = Server::start(move |req, _| {
            let mut log = log.lock().unwrap();
            let (code, retry_after) = answers[log.len().min(answers.len() - 1)];
            log.push(req.body.clone());
            Response {
                status: code,
                location: None,
                retry_after,
                links: &[],
                body: b"body".to_vec(),
            }
        });
        let mut waits = Vec::new();
        let result = request_retrying(
            &server.agent(),
            &server.url("/x"),
            &[],
            body,
            Redirects::Any,
            |wait| {
                waits.push(wait.as_secs());
            },
        )
        .and_then(|body| read_limited(body, 1 << 20));
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|sent| sent == body.unwrap_or_default()));
        (result, waits, seen.len())
    }

    #[test]
    fn temporary_statuses_are_retried() {
        for code in [408, 429, 500, 502, 503, 504] {
            let (result, waits, requests) = retry(vec![(code, None), (200, None)], None);
            assert_eq!(result.unwrap(), b"body", "{code}");
            assert_eq!((waits, requests), (vec![1], 2), "{code}");
        }
        // A POST sends its whole body again.
        let (result, _, requests) = retry(vec![(503, None), (200, None)], Some(b"payload"));
        assert_eq!((result.unwrap(), requests), (b"body".to_vec(), 2));
    }

    #[test]
    fn retries_end_with_the_last_status() {
        let (result, waits, requests) = retry(vec![(503, None)], None);
        assert_eq!(result.unwrap_err().to_string(), "HTTP status 503");
        assert_eq!((waits, requests), (vec![1, 2, 4, 8], 5));
    }

    #[test]
    fn other_statuses_are_not_retried() {
        for code in [400, 401, 403, 404, 410, 501] {
            let (result, waits, requests) = retry(vec![(code, None), (200, None)], None);
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("HTTP status {code}")
            );
            assert_eq!((waits, requests), (vec![], 1), "{code}");
        }
    }

    #[test]
    fn retry_after_sets_the_wait_up_to_a_limit() {
        let date = "Wed, 21 Oct 2026 07:28:00 GMT";
        let answers = vec![
            (429, Some("7")),
            (429, Some(date)),
            (429, Some("60")),
            (200, None),
        ];
        let (result, waits, _) = retry(answers, None);
        assert_eq!((result.unwrap(), waits), (b"body".to_vec(), vec![7, 2, 60]));

        let (result, waits, requests) = retry(vec![(429, Some("61")), (200, None)], None);
        assert_eq!(result.unwrap_err().to_string(), "HTTP status 429");
        assert_eq!((waits, requests), (vec![], 1));
    }

    #[test]
    fn a_download_reports_its_bytes() {
        use jdix_core::progress::{Event, Outcome, Recorder, Unit, outcomes};
        let server = Server::start(|_, _| ok(vec![7; 3000]));
        let url = server.url("/nar");
        let (bytes, events) = Recorder::record(|| fetch(&server, "/nar", &[], None).unwrap());
        assert_eq!(bytes.len(), 3000);
        assert!(matches!(
            &events[0],
            Event::Start { label, unit: Unit::Bytes, total: Some(3000), parent: None, .. }
                if *label == format!("downloading {url}")
        ));
        let counted: u64 = events
            .iter()
            .map(|event| match event {
                Event::Advance { by, .. } => *by,
                _ => 0,
            })
            .sum();
        assert_eq!(counted, 3000);
        assert_eq!(
            outcomes(&events),
            [(format!("downloading {url}"), Outcome::Done)]
        );
    }

    #[test]
    fn a_failed_request_reports_nothing() {
        use jdix_core::progress::Recorder;
        let server = Server::start(|_, _| status(404));
        let (result, events) = Recorder::record(|| fetch(&server, "/missing", &[], None));
        assert!(result.is_err());
        assert_eq!(events, []);
    }

    #[test]
    fn get_and_post_round_trip() {
        let server = Server::start(|req, _| {
            ok(format!(
                "{} {} {} {} {}",
                req.method,
                req.path,
                req.header("x-test").unwrap_or("-"),
                req.header("accept-encoding").unwrap_or("-"),
                String::from_utf8_lossy(&req.body),
            ))
        });
        assert_eq!(
            fetch(&server, "/a?b=c", &[("X-Test", "1")], None).unwrap(),
            b"GET /a?b=c 1 - "
        );
        assert_eq!(
            fetch(&server, "/p", &[], Some(b"payload")).unwrap(),
            b"POST /p - - payload"
        );
    }

    #[test]
    fn statuses_become_errors() {
        let server = Server::start(|req, _| match req.path.as_str() {
            "/missing" => status(404),
            "/gone" => status(410),
            "/fail" => status(500),
            _ => status(304),
        });
        let err = fetch(&server, "/missing", &[], None).unwrap_err();
        assert!(is_not_found(&err));
        assert_eq!(err.to_string(), "HTTP status 404");
        for (path, code) in [("/gone", 410), ("/fail", 500), ("/other", 304)] {
            let err = fetch(&server, path, &[], None).unwrap_err();
            assert!(!is_not_found(&err));
            let status = err.get_ref().unwrap().downcast_ref::<Status>().unwrap();
            assert_eq!(*status, Status(code));
        }
    }

    /// `/r/N` redirects to `/r/N+1` until N reaches the number in the query.
    fn redirect_chain(req: &Request, port: u16) -> Response {
        let (path, stop) = req.path.split_once('?').unwrap();
        let n: u32 = path.strip_prefix("/r/").unwrap().parse().unwrap();
        let stop: u32 = stop.parse().unwrap();
        if n < stop {
            redirect(format!("https://127.0.0.1:{port}/r/{}?{stop}", n + 1))
        } else {
            ok(format!("{n}"))
        }
    }

    #[test]
    fn follows_at_most_five_redirects() {
        let server = Server::start(redirect_chain);
        assert_eq!(fetch(&server, "/r/0?5", &[], None).unwrap(), b"5");
        let err = fetch(&server, "/r/0?6", &[], None).unwrap_err();
        assert!(err.to_string().contains("too many redirects"), "{err}");
        assert!(!is_not_found(&err));
    }

    #[test]
    fn a_redirect_reaches_only_the_given_hosts() {
        let reached = Arc::new(Mutex::new(0));
        let count = reached.clone();
        let other = Server::start(move |_, _| {
            *count.lock().unwrap() += 1;
            ok("other")
        });
        let port = other.port;
        let server = Server::start(move |req, own| match req.path.as_str() {
            "/there" => redirect(format!("https://127.0.0.1:{port}/m@v1.zip")),
            "/twice" => redirect("/there".into()),
            "/odd" => redirect(format!("https://127.0.0.1:{own}@127.0.0.1:{port}/m")),
            "/plain" => redirect(format!("http://127.0.0.1:{own}/m")),
            _ => redirect_chain(req, own),
        });
        let (own, there) = (
            format!("127.0.0.1:{}", server.port),
            format!("127.0.0.1:{port}"),
        );
        let get = |hosts: &[&str], path: &str| {
            let (agent, url) = (server.agent(), server.url(path));
            request(&agent, &url, &[], None, Redirects::Within(hosts), &mut None)
                .map(|body| read_limited(body, 100).unwrap())
                .map_err(|err| err.to_string())
        };
        for path in ["/there", "/twice", "/odd"] {
            let err = get(&[&own], path).unwrap_err();
            assert!(
                err.contains(&format!("to {there}: only {own} may get it")),
                "{err}"
            );
        }
        assert_eq!(*reached.lock().unwrap(), 0);
        // The default port is not any port.
        let err = get(&["127.0.0.1"], "/r/0?0").unwrap_err();
        assert!(err.contains("only 127.0.0.1 may get it"), "{err}");
        assert!(get(&[&own], "/plain").unwrap_err().contains("non-HTTPS"));
        assert_eq!(get(&[&own], "/r/0?5").unwrap(), b"5");
        let err = get(&[&own], "/r/0?6").unwrap_err();
        assert!(err.contains("too many redirects"), "{err}");
    }

    #[test]
    fn a_body_keeps_the_links_of_each_response_if_asked() {
        let server = Server::start(|req, _| {
            let mut response = match req.path.as_str() {
                "/a" => redirect("/b".into()),
                "/b" => redirect("/c".into()),
                _ => ok("x"),
            };
            response.links = match req.path.as_str() {
                "/a" => &[
                    "<https://x.example/1>; rel=\"next\"",
                    "<https://x.example/2>",
                ],
                "/b" => &[],
                _ => &["<https://x.example/3>"],
            };
            response
        });
        let get = |redirects, headers: &[(&str, &str)]| {
            let (agent, url) = (server.agent(), server.url("/a"));
            request(&agent, &url, headers, None, redirects, &mut None).unwrap()
        };
        let token = [("PRIVATE-TOKEN", "glpat-top-secret")];
        for headers in [&[][..], &token] {
            let body = get(Redirects::Links, headers);
            assert_eq!(body.url(), server.url("/c"));
            let links = "<https://x.example/1>; rel=\"next\"\n<https://x.example/2>\n\
                         <https://x.example/3>";
            assert_eq!(body.link(), Some(links));
            assert_eq!(read_limited(body, 100).unwrap(), b"x");
        }
        assert_eq!(
            get(Redirects::Any, &[]).link(),
            Some("<https://x.example/3>")
        );
    }

    #[test]
    fn keeping_links_follows_redirects_as_strictly() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = Server::start(move |req, port| {
            for name in ["private-token", "authorization"] {
                if req.header(name).is_some() {
                    log.lock().unwrap().push(req.path.clone());
                }
            }
            match req.path.as_str() {
                "/plain" => redirect(format!("http://127.0.0.1:{port}/m")),
                _ => redirect_chain(req, port),
            }
        });
        let get = |path: &str, headers: &[(&str, &str)]| {
            let (agent, url) = (server.agent(), server.url(path));
            request(&agent, &url, headers, None, Redirects::Links, &mut None)
                .map(|body| read_limited(body, 100).unwrap())
                .map_err(|err| err.to_string())
        };
        let secrets = [("PRIVATE-TOKEN", "a"), ("Authorization", "Bearer b")];
        assert_eq!(get("/r/0?5", &secrets).unwrap(), b"5");
        assert_eq!(*seen.lock().unwrap(), ["/r/0?5", "/r/0?5"]);
        let err = get("/r/0?6", &[]).unwrap_err();
        assert!(err.contains("too many redirects"), "{err}");
        assert!(get("/plain", &[]).unwrap_err().contains("non-HTTPS"));
    }

    #[test]
    fn a_body_names_the_url_that_answered() {
        let server = Server::start(|req, _| match req.path.as_str() {
            "/old?q=1" => redirect("/new?q=1".into()),
            _ => Response {
                links: &[
                    "<https://a.org/1>; rel=\"next\"",
                    "<https://a.org/2>; title=\"\u{e9}\"",
                ],
                ..ok("x")
            },
        });
        let token = [("PRIVATE-TOKEN", "glpat-top-secret")];
        for headers in [&[][..], &token] {
            for (path, answered) in [("/old?q=1", "/new?q=1"), ("/new?q=1", "/new?q=1")] {
                let body = request(
                    &server.agent(),
                    &server.url(path),
                    headers,
                    None,
                    Redirects::Any,
                    &mut None,
                )
                .unwrap();
                assert_eq!(body.url(), server.url(answered));
                let links = "<https://a.org/1>; rel=\"next\"\n<https://a.org/2>; title=\"\u{e9}\"";
                assert_eq!(body.link(), Some(links));
            }
        }
    }

    #[test]
    fn refuses_redirect_to_http() {
        let server = Server::start(|_, port| redirect(format!("http://127.0.0.1:{port}/plain")));
        let refused = format!(
            "refusing non-HTTPS URL 'http://127.0.0.1:{}/plain'",
            server.port
        );
        // With a header the redirects are followed here, not by ureq.
        for headers in [&[][..], &[("PRIVATE-TOKEN", "a")]] {
            let (err, noted) = checks::watch(|| fetch(&server, "/start", headers, None));
            assert_eq!(err.unwrap_err().to_string(), refused);
            assert_eq!(noted.as_deref(), Some(&*refused));
        }
    }

    /// A CONNECT proxy that records each request line and tunnels it.
    fn connect_proxy() -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(client.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header == "\r\n" || header.is_empty() {
                            break;
                        }
                        if header
                            .to_ascii_lowercase()
                            .starts_with("proxy-authorization:")
                        {
                            log.lock().unwrap().push(header.trim_end().to_owned());
                        }
                    }
                    log.lock().unwrap().push(line.trim_end().to_owned());
                    let target = line.split(' ').nth(1).unwrap().to_owned();
                    let upstream = std::net::TcpStream::connect(target).unwrap();
                    let mut client_w = client.try_clone().unwrap();
                    client_w
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .unwrap();
                    let mut up_r = upstream.try_clone().unwrap();
                    let mut up_w = upstream;
                    std::thread::spawn(move || {
                        let _ = io::copy(&mut up_r, &mut client_w);
                    });
                    let _ = io::copy(&mut reader, &mut up_w);
                });
            }
        });
        (port, seen)
    }

    #[test]
    fn a_thread_is_only_needed_to_look_up_a_proxy() {
        let proxy = Proxy {
            url: "http://127.0.0.1:9".into(),
            no_proxy: vec!["direct.example".into()],
        };
        let agent =
            |timeout, proxy| new_agent(Limits::usual(timeout), RootCerts::WebPki, proxy).unwrap();
        let (direct, proxied) = ("https://direct.example/a", "https://a.example/a");
        for (timeout, proxy, url, redirects, needed) in [
            (CONNECT, Some(&proxy), proxied, 0, true),
            (CONNECT, Some(&proxy), proxied, 5, true),
            (CONNECT, Some(&proxy), direct, 0, false),
            // It can redirect to a host that goes through the proxy.
            (CONNECT, Some(&proxy), direct, 5, true),
            // Without a timeout, the lookup is on the same thread.
            (None, Some(&proxy), proxied, 5, false),
            (CONNECT, None, proxied, 5, false),
        ] {
            let found = needs_thread(&agent(timeout, proxy), url, redirects);
            assert_eq!(found, needed, "{timeout:?} {url} {redirects}");
        }
        // A limit for looking up the host itself takes one, too.
        let limits = Limits {
            resolve: CONNECT,
            ..Limits::usual(CONNECT)
        };
        let agent = new_agent(limits, RootCerts::WebPki, None).unwrap();
        assert_eq!(agent.config().timeouts().resolve, CONNECT);
        assert!(needs_thread(&agent, direct, 0));
    }

    #[test]
    fn a_thread_that_is_refused_late_is_an_error() {
        // What [std::thread::spawn] does then.
        let spawn = |reason: &str| -> io::Result<u8> { Err(io::Error::other(reason.to_owned())) };
        let refused = || spawn("no more").expect("failed to spawn thread");
        let err = catch_no_thread("https://me:secret@a.example/a", refused).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        let text = err.to_string();
        assert!(text.contains("allows no further thread: "), "{text}");
        assert!(
            text.contains("no more") && !text.contains("secret"),
            "{text}"
        );
        assert_eq!(catch_no_thread("https://a.example/a", || 1).unwrap(), 1);
        // Any other panic is a bug, and goes on.
        let other = || catch_no_thread("https://a.example/a", || -> u8 { panic!("a bug") });
        let panic = std::panic::catch_unwind(other).unwrap_err();
        assert_eq!(panic.downcast_ref(), Some(&"a bug"));
    }

    #[test]
    fn tunnels_through_a_proxy_unless_the_host_is_excluded() {
        let server = Server::start(|_, _| ok("through"));
        let (port, seen) = connect_proxy();
        let proxy = Proxy {
            url: format!("http://127.0.0.1:{port}"),
            no_proxy: Vec::new(),
        };
        let agent = new_agent(LIMITS, server.roots(), Some(&proxy)).unwrap();
        let body = request(
            &agent,
            &server.url("/"),
            &[],
            None,
            Redirects::Any,
            &mut None,
        )
        .unwrap();
        assert_eq!(read_limited(body, 100).unwrap(), b"through");
        assert_eq!(
            *seen.lock().unwrap(),
            [format!("CONNECT 127.0.0.1:{} HTTP/1.1", server.port)]
        );

        // Credentials go to the proxy as Basic authentication.
        let authenticated = Proxy {
            url: format!("http://user:secret@127.0.0.1:{port}"),
            no_proxy: Vec::new(),
        };
        let agent = new_agent(LIMITS, server.roots(), Some(&authenticated)).unwrap();
        let body = request(
            &agent,
            &server.url("/"),
            &[],
            None,
            Redirects::Any,
            &mut None,
        )
        .unwrap();
        assert_eq!(read_limited(body, 100).unwrap(), b"through");
        assert_eq!(
            seen.lock().unwrap()[1..],
            [
                "Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=".to_owned(),
                format!("CONNECT 127.0.0.1:{} HTTP/1.1", server.port)
            ]
        );
        seen.lock().unwrap().clear();

        let direct = Proxy {
            no_proxy: vec!["127.0.0.1".into()],
            ..proxy
        };
        let agent = new_agent(LIMITS, server.roots(), Some(&direct)).unwrap();
        let body = request(
            &agent,
            &server.url("/"),
            &[],
            None,
            Redirects::Any,
            &mut None,
        )
        .unwrap();
        assert_eq!(read_limited(body, 100).unwrap(), b"through");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn proxies_accept_upstreams_schemes_and_hide_credentials() {
        for url in [
            "http://p:3128",
            "https://p:443",
            "socks5h://p:1080",
            "socks4a://p:1080",
            "http://user:secret@p:3128",
            "socks5h://user:secret@p:1080",
        ] {
            let proxy = Proxy {
                url: url.into(),
                no_proxy: Vec::new(),
            };
            assert!(
                new_agent(LIMITS, RootCerts::WebPki, Some(&proxy)).is_ok(),
                "{url}"
            );
        }
        let proxy = Proxy {
            url: "ftp://user:secret@p:21".into(),
            no_proxy: Vec::new(),
        };
        let err = new_agent(LIMITS, RootCerts::WebPki, Some(&proxy)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "proxy 'ftp://***@p:21': unsupported scheme; use http, https, socks4, socks4a, socks5 or socks5h"
        );
        assert!(!err.to_string().contains("secret"));
        let proxy = Proxy {
            url: "socks4a://user:secret@p:1080".into(),
            no_proxy: Vec::new(),
        };
        let err = new_agent(LIMITS, RootCerts::WebPki, Some(&proxy)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "proxy 'socks4a://***@p:1080': SOCKS4 proxies take no password; use socks5:// for an authenticated proxy"
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 20_000,
            failure_persistence: None,
            ..Default::default()
        })]
        /// `ureq` asks the host and port of the `Uri` that it parses.
        #[test]
        fn the_host_shown_is_the_host_asked(
            scheme in proptest::sample::select(vec!["https://", "https://", "git+https://", ""]),
            parts in proptest::collection::vec(proptest::sample::select(vec![
                "@", "/", ":", "?", "#", "%40", "%2F", "%3A", "\\", ".", "&", "=", ",", ";", "'",
                "\"", " ", "\n", "é", "*", "[::1]", "[", "]", "80", "80x", "a", "user", "SECRET",
                "://", "https://", "h.example", "cache.nixos.org", "127.0.0.1", "ref=",
            ]), 0..12),
        ) {
            use proptest::prelude::{prop_assert, prop_assert_eq};
            let url = format!("{scheme}{}", parts.concat());
            let parse = |url: &str| url.parse::<ureq::http::Uri>().ok();
            let shown = redact_url(&url);
            let approved = url_to_approve(&url);
            let asked = parse(&url).filter(|uri| uri.scheme().is_some());
            // It takes `://h` and `80://h` too, which are never requested.
            if let Some(scheme) = asked.as_ref().and_then(|uri| uri.scheme_str())
                && !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            {
                return Ok(());
            }
            if let Some(asked) = asked {
                let authority = asked.authority().unwrap();
                let user = if authority.as_str().contains('@') { "***@" } else { "" };
                let port = asked.port_u16().map_or(String::new(), |port| format!(":{port}"));
                let (scheme, host) = (asked.scheme_str().unwrap(), authority.host());
                let place = format!("{scheme}://{user}{host}{port}");
                prop_assert!(shown.starts_with(&place), "{} {}", url, shown);
                // Only a port that the parser ignores follows it, and the path
                // is the same up to where it is cut.
                let rest = &shown[place.len()..];
                let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                let ignored = asked.port_u16().is_none() && [":", ":***"].contains(&&rest[..end]);
                prop_assert!(end == 0 || ignored, "{} {}", url, shown);
                let path = rest[end..].split(['?', '#']).next().unwrap();
                let same = path.split_once("***").map_or(path, |(path, _)| path);
                prop_assert!(asked.path().starts_with(same), "{} {}", url, shown);
                if approved.is_ok() {
                    let named = parse(&shown).unwrap();
                    prop_assert_eq!(asked.host(), named.host());
                    prop_assert_eq!(asked.port_u16(), named.port_u16());
                }
                if let Ok(approved) = approved {
                    prop_assert_eq!(approved, shown);
                }
            } else {
                prop_assert!(approved.is_err(), "{}", url);
                // What is shown in the place of a host is the parser's, hidden,
                // or all that was there.
                let place = |url: &str| {
                    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
                    rest.split(['/', '?', '#']).next().unwrap().to_owned()
                };
                let named = place(&shown);
                let named = named.strip_prefix("***@").unwrap_or(&named);
                let head = parse(&format!("https://{}", place(&url)));
                let real = head.as_ref().and_then(|uri| uri.host());
                prop_assert!(
                    named.is_empty() || named.starts_with("***")
                        || named == place(&url)
                        || real.is_some_and(|host| named.starts_with(host)),
                    "{} {}", url, shown
                );
            }
        }
    }

    #[test]
    fn redacts_credentials_even_in_malformed_urls() {
        for (url, expected) in [
            ("https://example.com/a@b", "https://example.com/a@b"),
            ("https://[::1]:8443/x", "https://[::1]:8443/x"),
            ("https://user:secret@h/x", "https://***@h/x"),
            ("https://tok@h:1/x?y=@", "https://***@h:1/x?y=***"),
            // An unescaped `/` or `#` in the password ends the authority.
            (
                "ftp://user:pass/secret@proxy.invalid:21",
                "ftp://user:***/***",
            ),
            ("https://user:pa#secret@h/x", "https://user:***#***"),
            ("user:secret@proxy:8080", "***@proxy:8080"),
            ("proxy:8080", "proxy:8080"),
        ] {
            assert_eq!(redact_url(url), expected, "{url}");
        }
        let proxy = Proxy {
            url: "ftp://user:pass/secret@proxy.invalid:21".into(),
            no_proxy: Vec::new(),
        };
        let err = new_agent(LIMITS, RootCerts::WebPki, Some(&proxy)).unwrap_err();
        assert!(!err.to_string().contains("secret"), "{err}");
        let http = Http {
            offline: true,
            connect_timeout: 1,
            proxy: None,
        };
        let err = http
            .get("https://user:secret@example.invalid/x")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot download 'https://***@example.invalid/x' in offline mode"
        );
    }

    #[test]
    fn refuses_untrusted_certificate() {
        let server = Server::start(|_, _| ok("secret"));
        let other = Server::start(|_, _| ok(""));
        let agent = new_agent(LIMITS, other.roots(), None).unwrap();
        let err = request(
            &agent,
            &server.url("/"),
            &[],
            None,
            Redirects::Any,
            &mut None,
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("unable to download"), "{err}");
        assert!(err.get_ref().unwrap().downcast_ref::<Status>().is_none());
    }

    #[test]
    fn drops_authorization_header_on_redirect() {
        let target_seen = Arc::new(Mutex::new(None));
        let target_seen_clone = target_seen.clone();
        let target = Server::start(move |req, _| {
            *target_seen_clone.lock().unwrap() = req.header("authorization").map(str::to_owned);
            ok("target")
        });
        let target_url = target.url("/dest");
        let source_seen = Arc::new(Mutex::new(None));
        let source_seen_clone = source_seen.clone();
        let source = Server::start(move |req, _| {
            *source_seen_clone.lock().unwrap() = req.header("authorization").map(str::to_owned);
            redirect(target_url.clone())
        });
        let roots = RootCerts::from([
            Certificate::from_der(&source.cert).to_owned(),
            Certificate::from_der(&target.cert).to_owned(),
        ]);
        let agent = new_agent(LIMITS, roots, None).unwrap();
        let body = request(
            &agent,
            &source.url("/start"),
            &[("Authorization", "Bearer top-secret")],
            None,
            Redirects::Any,
            &mut None,
        )
        .unwrap();
        assert_eq!(read_limited(body, 100).unwrap(), b"target");
        assert_eq!(
            source_seen.lock().unwrap().as_deref(),
            Some("Bearer top-secret")
        );
        assert_eq!(target_seen.lock().unwrap().as_deref(), None);
    }

    #[test]
    fn drops_private_token_header_on_redirect() {
        let target_seen = Arc::new(Mutex::new((None, None, None)));
        let target_seen_clone = target_seen.clone();
        let target = Server::start(move |req, _| {
            *target_seen_clone.lock().unwrap() = (
                req.header("private-token").map(str::to_owned),
                req.header("authorization").map(str::to_owned),
                req.header("x-keep").map(str::to_owned),
            );
            ok("target")
        });
        let target_url = target.url("/dest");
        let source_seen = Arc::new(Mutex::new(None));
        let source_seen_clone = source_seen.clone();
        let source = Server::start(move |req, _| {
            *source_seen_clone.lock().unwrap() = req.header("private-token").map(str::to_owned);
            redirect(target_url.clone())
        });
        let roots = RootCerts::from([
            Certificate::from_der(&source.cert).to_owned(),
            Certificate::from_der(&target.cert).to_owned(),
        ]);
        let agent = new_agent(LIMITS, roots, None).unwrap();
        let body = request(
            &agent,
            &source.url("/start"),
            &[
                ("PRIVATE-TOKEN", "glpat-top-secret"),
                ("Authorization", "Bearer top-secret"),
                ("X-Keep", "yes"),
            ],
            None,
            Redirects::Any,
            &mut None,
        )
        .unwrap();
        assert_eq!(read_limited(body, 100).unwrap(), b"target");
        assert_eq!(
            source_seen.lock().unwrap().as_deref(),
            Some("glpat-top-secret")
        );
        assert_eq!(
            *target_seen.lock().unwrap(),
            (None, None, Some("yes".to_owned()))
        );
    }

    #[test]
    fn private_token_redirect_enforces_limits_relative_and_https() {
        let server = Server::start(redirect_chain);
        let headers = [("PRIVATE-TOKEN", "glpat-top-secret")];
        assert_eq!(fetch(&server, "/r/0?5", &headers, None).unwrap(), b"5");
        let err = fetch(&server, "/r/0?6", &headers, None).unwrap_err();
        assert!(err.to_string().contains("too many redirects"), "{err}");

        let rel = Server::start(|req, _| match req.path.as_str() {
            "/a/start" => redirect("dest".to_owned()),
            "/a/dest" => ok(req.header("private-token").unwrap_or("stripped")),
            _ => status(404),
        });
        assert_eq!(
            fetch(&rel, "/a/start", &headers, None).unwrap(),
            b"stripped"
        );

        let downgrade = Server::start(|_, port| redirect(format!("http://127.0.0.1:{port}/plain")));
        let err = fetch(&downgrade, "/start", &headers, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "refusing non-HTTPS URL 'http://127.0.0.1:{}/plain'",
                downgrade.port
            )
        );
    }

    #[test]
    fn resolve_redirect_url_handles_relative_scheme_like_query_and_uppercase_https() {
        assert_eq!(
            resolve_redirect_url(
                "https://example.invalid/a/start",
                "/redirect?next=https://example.invalid"
            )
            .unwrap(),
            "https://example.invalid/redirect?next=https://example.invalid"
        );
        assert_eq!(
            resolve_redirect_url(
                "https://example.invalid/a/start",
                "redirect?next=https://example.invalid"
            )
            .unwrap(),
            "https://example.invalid/a/redirect?next=https://example.invalid"
        );
        assert_eq!(
            resolve_redirect_url(
                "https://example.invalid/a/start",
                "HTTPS://example.invalid/path"
            )
            .unwrap(),
            "HTTPS://example.invalid/path"
        );
        assert!(is_https_url("https://example.invalid/path"));
        assert!(is_https_url("HTTPS://example.invalid/path"));
        assert!(!is_https_url("http://example.invalid/path"));
        assert!(!is_https_url("https:example.invalid"));
        assert!(!is_https_url("ht"));
    }

    #[test]
    fn private_token_redirect_allows_relative_url_with_scheme_in_query_and_uppercase_https() {
        let headers = [("PRIVATE-TOKEN", "glpat-top-secret")];
        let server = Server::start(|req, port| match req.path.as_str() {
            "/start-query" => redirect("/redirect?next=https://example.invalid".to_owned()),
            "/redirect?next=https://example.invalid" => {
                ok(req.header("private-token").unwrap_or("stripped"))
            }
            "/start-upper" => redirect(format!("HTTPS://127.0.0.1:{port}/upper-dest")),
            "/upper-dest" => ok(req.header("private-token").unwrap_or("stripped")),
            _ => status(404),
        });
        assert_eq!(
            fetch(&server, "/start-query", &headers, None).unwrap(),
            b"stripped"
        );
        assert_eq!(
            fetch(&server, "/start-upper", &headers, None).unwrap(),
            b"stripped"
        );
    }
    #[test]
    fn nothing_shown_has_the_secret_of_a_url() {
        use jdix_core::progress::Recorder;
        // `/?q` answers, `/N` redirects to the Nth target.
        const TARGETS: [&str; 6] = [
            "http://user:SECRET@127.0.0.1/x",
            "http://127.0.0.1/x?token=SECRET",
            "ftp://127.0.0.1/x?token=SECRET#SECRET",
            "https://user:SECRET@127.0.0.1:1/x?token=SECRET",
            "https://user:SECRET@/x",
            "https://user:pa/SECRET@127.0.0.1/x",
        ];
        let server = Server::start(|req, _| {
            let path = req.path.split('?').next().unwrap();
            match path[1..].parse::<usize>() {
                Ok(n) => redirect(TARGETS[n].into()),
                Err(_) => ok("x"),
            }
        });
        let agent = server.agent();
        for headers in [&[][..], &[("PRIVATE-TOKEN", "SECRET")]] {
            for n in 0..TARGETS.len() {
                let url = server.url(&format!("/{n}?token=SECRET"));
                let err = match request(&agent, &url, headers, None, Redirects::Any, &mut None) {
                    Err(err) => err,
                    // ureq can take a target that is no URL for a path here.
                    Ok(body) => {
                        assert!(n > 3 && body.url().starts_with(&server.url("/")));
                        continue;
                    }
                };
                let shown = format!("{err} {err:?}");
                assert!(!shown.contains("SECRET"), "{shown}");
                assert!(
                    shown.contains("127.0.0.1")
                        || n > 3 && shown.contains("https://***")
                        || shown.contains("https://user:***/***"),
                    "{shown}"
                );
            }
        }
        for url in [
            "https://user:SECRET@127.0.0.1:1/x?token=SECRET",
            "https://user:SECRET@/x",
            "https://user:SECRET%40127.0.0.1/x",
            "https://127.0.0.1:1/ x?SECRET",
        ] {
            let err = request(&agent, url, &[], None, Redirects::Any, &mut None).unwrap_err();
            assert!(!format!("{err} {err:?}").contains("SECRET"), "{err}");
        }
        let url = server.url("/x?token=SECRET");
        let (body, events) = Recorder::record(|| {
            let body = request(&agent, &url, &[], None, Redirects::Any, &mut None).unwrap();
            // The caller still gets the whole URL.
            assert_eq!(body.url(), url);
            format!("{body:?}")
        });
        let shown = format!("{body} {events:?}");
        assert!(shown.contains("/x?token=***"), "{shown}");
        assert!(!shown.contains("SECRET"), "{shown}");
        let http = Http {
            offline: true,
            connect_timeout: 1,
            proxy: Some(Proxy {
                url: "http://user:SECRET@proxy.example:1".into(),
                no_proxy: Vec::new(),
            }),
        };
        let shown = format!("{http:?} {}", http.get(&url).unwrap_err());
        assert!(shown.contains("http://***@proxy.example:1"), "{shown}");
        assert!(!shown.contains("SECRET"), "{shown}");
    }
}
