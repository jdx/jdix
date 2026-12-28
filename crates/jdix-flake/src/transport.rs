//! Pluggable blocking HTTP transport for `jdix-flake`.
//!
//! By default `jdix-flake` enables the `http` feature and uses `jdix-http`
//! (`ureq` + `rustls`). Embedders such as `mise` can compile `jdix-flake` with
//! `default-features = false` and supply their own [`Transport`] via
//! [`Session::with_transport`](crate::Session::with_transport), avoiding a
//! second HTTP/TLS stack.
//!
//! All security invariants — HTTPS-only URLs and redirects, stripping
//! `Authorization` and `Private-Token` headers across redirects, per-request
//! host allowlists, `Link` header collection, retry backoff with `Retry-After`,
//! offline enforcement, and URL credential redaction — are enforced by this
//! module around any [`Transport`] implementation.

use jdix_core::checks;
use jdix_core::progress::Task;
use jdix_core::redact;
use jdix_core::unavailable;
use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::time::Duration;

/// The most redirects followed for one request.
pub const MAX_REDIRECTS: u32 = 5;

/// How many times a retrying request is sent before giving up.
pub const MAX_ATTEMPTS: u32 = 5;

/// The longest `Retry-After` waited for before giving up.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// HTTP method for an [`HttpRequest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpMethod {
    Get,
    Post,
    Head,
}

/// A single-hop HTTP request passed to [`Transport::send`].
#[non_exhaustive]
pub struct HttpRequest<'a> {
    /// HTTP method (`GET`, `POST`, or `HEAD`).
    pub method: HttpMethod,
    /// Target `https://` URL.
    pub url: &'a str,
    /// Additional request headers `(name, value)`.
    pub headers: &'a [(&'a str, &'a str)],
    /// Optional request body (present for `POST`).
    pub body: Option<&'a [u8]>,
    /// Connect timeout from [`Settings::connect_timeout`](crate::Settings::connect_timeout)
    /// when non-zero.
    pub connect_timeout: Option<Duration>,
    /// Per-operation timeout (e.g. a short limit for cache shortcuts).
    pub timeout: Option<Duration>,
}

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("private-token")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
}

impl fmt::Debug for HttpRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|&(k, v)| (k, if is_sensitive_header(k) { "***" } else { v }))
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &redact::url(self.url))
            .field("headers", &headers)
            .field("body_len", &self.body.map(<[u8]>::len))
            .field("connect_timeout", &self.connect_timeout)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// A response returned by [`Transport::send`].
#[non_exhaustive]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`, `302`, `404`, `503`).
    pub status: u16,
    /// Response headers `(name, value)`.
    pub headers: Vec<(String, String)>,
    /// Raw, uncompressed response body stream.
    pub body: Box<dyn Read + std::marker::Send>,
    /// Final URL that answered, if different from the requested URL.
    ///
    /// Transports should normally leave this `None` and return 3xx responses
    /// without following redirects so `jdix-flake` can enforce redirect
    /// policies itself.
    pub final_url: Option<String>,
}

impl HttpResponse {
    /// Construct a response with a status code, headers, and streaming body.
    pub fn new(
        status: u16,
        headers: Vec<(String, String)>,
        body: Box<dyn Read + std::marker::Send>,
    ) -> Self {
        Self {
            status,
            headers,
            body,
            final_url: None,
        }
    }

    /// Record the final URL that answered, if different from the requested URL.
    pub fn with_final_url(mut self, url: impl Into<String>) -> Self {
        self.final_url = Some(url.into());
        self
    }

    /// The first header matching `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// All header values matching `name` (case-insensitive), in order.
    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Omit header values altogether so URL-bearing or credential-bearing
        // headers (Location, Link, Set-Cookie, etc.) are never exposed in logs.
        let headers: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        let final_url = self.final_url.as_deref().map(redact::url);
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &headers)
            .field("final_url", &final_url)
            .finish_non_exhaustive()
    }
}

/// An HTTP status that was not a success, carried inside `io::Error::other(...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpStatus(pub u16);

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP status {}", self.0)
    }
}

impl std::error::Error for HttpStatus {}

/// Blocking HTTP transport for `jdix-flake`.
///
/// Embedders (such as `mise`) can compile `jdix-flake` with
/// `default-features = false` and pass their own `Transport` implementation to
/// [`Session::with_transport`](crate::Session::with_transport), avoiding a
/// second HTTP/TLS stack.
///
/// # Contract
///
/// - Implementations **must** perform strict TLS server certificate and
///   hostname verification (for example, against the system's root
///   certificates) for every HTTPS request. Requests may carry
///   `Authorization` or `Private-Token` credentials before response signatures
///   or pinned hashes are verified, so disabling certificate or hostname
///   verification would expose credentials and private requests to MITM
///   attackers.
/// - Implementations must be blocking, thread-safe (`Send + Sync`), and
///   perform a single HTTP request **without** following redirects
///   automatically: return 3xx responses with their `Location` header so
///   `jdix-flake` can enforce HTTPS-only redirects, strip `Authorization` /
///   `Private-Token` headers on redirect, enforce per-request host allowlists,
///   and collect `Link` headers.
/// - Non-2xx HTTP responses should be returned as `Ok(HttpResponse)` with
///   their status code and headers (including `Retry-After` when present), not
///   converted to `Err`, so `jdix-flake` can distinguish 404 misses, 3xx
///   redirects, and transient 408/429/5xx statuses.
/// - Response bodies must be returned raw, without automatic content
///   decompression (i.e. do not request or decode `gzip`/`br`/`zstd`).
/// - A body that ends early should fail its read. `jdix-flake` compares a body
///   with its `Content-Length` itself, but only the transport sees a chunked
///   response that is cut short.
/// - Implementations should honor `request.connect_timeout` and
///   `request.timeout` when set. Most requests have no `timeout`, because a
///   download can take long, so a transport needs a limit of its own for a
///   server that stops sending.
/// - A proxy is up to the transport. `Settings::proxy` is only for the built-in
///   client.
/// - Error messages must never include credentials from URLs or headers. A
///   `request.url` can end in a `#fragment`, which must not be sent.
pub trait Transport: std::marker::Send + Sync {
    /// Execute a single HTTP request and return the response.
    fn send(&self, request: &HttpRequest<'_>) -> io::Result<HttpResponse>;
}

struct TrackedReader {
    reader: Box<dyn Read + std::marker::Send>,
    task: Option<Task>,
    /// The bytes that the `Content-Length` still promises.
    left: Option<u64>,
}

impl TrackedReader {
    /// Read, and refuse a body of another length than the response has said. A new lock
    /// would otherwise keep the hash of a part.
    fn read_promised(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read(buf)?;
        if let Some(left) = &mut self.left {
            if n == 0 && *left > 0 && !buf.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("the response ended {left} bytes early"),
                ));
            }
            *left = left.checked_sub(n as u64).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the response is longer than its Content-Length",
                )
            })?;
        }
        Ok(n)
    }
}

impl Read for TrackedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.read_promised(buf) {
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
                Err(err)
            }
        }
    }
}

impl Drop for TrackedReader {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.finish();
        }
    }
}

/// A streamed HTTP response body produced by a custom [`Transport`].
pub struct Body {
    reader: TrackedReader,
    url: String,
    link: Option<String>,
}

impl Body {
    /// The `Link` headers of the response that answered, one per line.
    pub fn link(&self) -> Option<&str> {
        self.link.as_deref()
    }

    /// The URL that answered, after any redirects.
    pub fn url(&self) -> &str {
        &self.url
    }

    #[cfg(feature = "http")]
    fn into_http_body(self) -> jdix_http::Body {
        jdix_http::Body::from_reader(Box::new(self.reader), self.url, self.link)
    }
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body").finish_non_exhaustive()
    }
}

const _: fn() = || {
    fn send<T: std::marker::Send>() {}
    send::<Body>();
    send::<HttpResponse>();
};

/// The response body type returned by [`crate::realise::Send`].
#[cfg(feature = "http")]
pub(crate) type SendBody = jdix_http::Body;

/// The response body type returned by [`crate::realise::Send`].
#[cfg(not(feature = "http"))]
pub(crate) type SendBody = Body;

/// Extract the HTTP status code from an `io::Error` carrying either
/// [`HttpStatus`] or (with the `http` feature) `jdix_http::Status`.
pub(crate) fn status_code(err: &io::Error) -> Option<u16> {
    let inner = err.get_ref()?;
    if let Some(status) = inner.downcast_ref::<HttpStatus>() {
        return Some(status.0);
    }
    #[cfg(feature = "http")]
    if let Some(status) = inner.downcast_ref::<jdix_http::Status>() {
        return Some(status.0);
    }
    None
}

/// Whether an error is a definite HTTP 404.
pub(crate) fn is_not_found(err: &io::Error) -> bool {
    status_code(err) == Some(404)
}

/// Whether an HTTP status code is transient and eligible for retry.
fn is_temporary(err: &io::Error) -> bool {
    status_code(err).is_some_and(|code| matches!(code, 408 | 429 | 500 | 502 | 503 | 504))
}

/// Read a whole reader with an upper byte limit.
pub(crate) fn read_limited(mut r: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(io::Error::other("response is too large"));
    }
    Ok(buf)
}

/// Retry state for a single request sequence.
#[derive(Debug, Default)]
pub(crate) struct Retry {
    sent: u32,
    wait: Option<Duration>,
}

impl Retry {
    pub(crate) fn wait(&mut self) -> Option<Duration> {
        self.wait.take()
    }

    pub(crate) fn failed(&mut self, err: &io::Error, retry_after: Option<Duration>) {
        self.sent += 1;
        let backoff = Duration::from_secs(1 << (self.sent - 1).min(6));
        let asked = retry_after.unwrap_or(backoff);
        self.wait = (is_temporary(err) && self.sent < MAX_ATTEMPTS && asked <= MAX_RETRY_AFTER)
            .then_some(asked);
    }
}

/// Unified retry state across `jdix-http` and custom [`Transport`] backends.
#[derive(Debug, Default)]
pub(crate) struct RetryState {
    #[cfg(feature = "http")]
    http: jdix_http::Retry,
    custom: Retry,
}

impl RetryState {
    pub(crate) fn wait(&mut self) -> Option<Duration> {
        #[cfg(feature = "http")]
        if let Some(d) = self.http.wait() {
            return Some(d);
        }
        self.custom.wait()
    }

    #[cfg(test)]
    pub(crate) fn failed(&mut self, err: &io::Error, retry_after: Option<Duration>) {
        self.custom.failed(err, retry_after);
    }
}

/// Internal HTTP backend used by [`Session`](crate::Session) and its helpers.
#[derive(Clone)]
pub(crate) enum Backend {
    #[cfg(feature = "http")]
    Default(jdix_http::Http),
    Custom {
        transport: Arc<dyn Transport>,
        offline: bool,
        connect_timeout: u64,
    },
}

#[derive(Clone, Copy)]
enum RedirectPolicy<'a> {
    Any,
    Within(&'a [&'a str]),
    Links,
}

impl Backend {
    pub(crate) fn offline(&self) -> bool {
        match self {
            #[cfg(feature = "http")]
            Self::Default(http) => http.offline,
            Self::Custom { offline, .. } => *offline,
        }
    }

    pub(crate) fn send_retrying(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<SendBody> {
        match self {
            #[cfg(feature = "http")]
            Self::Default(http) => http.send_retrying(url, headers, body),
            Self::Custom {
                transport,
                offline,
                connect_timeout,
            } => {
                check_request(*offline, url)?;
                let body = request_retrying(
                    transport.as_ref(),
                    url,
                    CallOptions {
                        connect_timeout: connect_timeout_duration(*connect_timeout),
                        timeout: None,
                        headers,
                        body,
                        policy: RedirectPolicy::Any,
                    },
                    std::thread::sleep,
                )?;
                Ok(into_send_body(body))
            }
        }
    }

    pub(crate) fn send_retrying_to(
        &self,
        hosts: &[&str],
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<SendBody> {
        match self {
            #[cfg(feature = "http")]
            Self::Default(http) => http.send_retrying_to(hosts, url, headers, body),
            Self::Custom {
                transport,
                offline,
                connect_timeout,
            } => {
                check_request(*offline, url)?;
                let body = request_retrying(
                    transport.as_ref(),
                    url,
                    CallOptions {
                        connect_timeout: connect_timeout_duration(*connect_timeout),
                        timeout: None,
                        headers,
                        body,
                        policy: RedirectPolicy::Within(hosts),
                    },
                    std::thread::sleep,
                )?;
                Ok(into_send_body(body))
            }
        }
    }

    pub(crate) fn send_retrying_with_links(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<SendBody> {
        match self {
            #[cfg(feature = "http")]
            Self::Default(http) => http.send_retrying_with_links(url, headers, body),
            Self::Custom {
                transport,
                offline,
                connect_timeout,
            } => {
                check_request(*offline, url)?;
                let body = request_retrying(
                    transport.as_ref(),
                    url,
                    CallOptions {
                        connect_timeout: connect_timeout_duration(*connect_timeout),
                        timeout: None,
                        headers,
                        body,
                        policy: RedirectPolicy::Links,
                    },
                    std::thread::sleep,
                )?;
                Ok(into_send_body(body))
            }
        }
    }

    pub(crate) fn attempt(&self, url: &str, retry: &mut RetryState) -> io::Result<Box<dyn Read>> {
        match self {
            #[cfg(feature = "http")]
            Self::Default(http) => http
                .attempt(url, &mut retry.http)
                .map(|b| Box::new(b) as Box<dyn Read>),
            Self::Custom {
                transport,
                offline,
                connect_timeout,
            } => {
                check_request(*offline, url)?;
                let mut retry_after = None;
                let result = send_request(
                    transport.as_ref(),
                    url,
                    CallOptions {
                        connect_timeout: connect_timeout_duration(*connect_timeout),
                        timeout: None,
                        headers: &[],
                        body: None,
                        policy: RedirectPolicy::Any,
                    },
                    &mut retry_after,
                );
                if let Err(err) = &result {
                    retry.custom.failed(err, retry_after);
                }
                result.map(|b| Box::new(b) as Box<dyn Read>)
            }
        }
    }

    pub(crate) fn get_within(&self, url: &str, limit: Duration) -> io::Result<Box<dyn Read>> {
        match self {
            #[cfg(feature = "http")]
            Self::Default(http) => http
                .get_within(url, limit)
                .map(|b| Box::new(b) as Box<dyn Read>),
            Self::Custom {
                transport,
                offline,
                connect_timeout,
            } => {
                check_request(*offline, url)?;
                let connect = match *connect_timeout {
                    0 => limit,
                    seconds => limit.min(Duration::from_secs(seconds)),
                };
                let mut retry_after = None;
                send_request(
                    transport.as_ref(),
                    url,
                    CallOptions {
                        connect_timeout: Some(connect),
                        timeout: Some(limit),
                        headers: &[],
                        body: None,
                        policy: RedirectPolicy::Any,
                    },
                    &mut retry_after,
                )
                .map(|b| Box::new(b) as Box<dyn Read>)
            }
        }
    }
}

#[cfg(feature = "http")]
fn into_send_body(body: Body) -> SendBody {
    body.into_http_body()
}

#[cfg(not(feature = "http"))]
fn into_send_body(body: Body) -> SendBody {
    body
}

fn connect_timeout_duration(seconds: u64) -> Option<Duration> {
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

fn check_request(offline: bool, url: &str) -> io::Result<()> {
    if offline {
        return Err(unavailable::error(
            io::ErrorKind::Other,
            format!("cannot download '{}' in offline mode", redact::url(url)),
        ));
    }
    if !url.starts_with("https://") {
        return Err(io::Error::other(format!(
            "refusing non-HTTPS URL '{}'",
            redact::url(url)
        )));
    }
    Ok(())
}

fn is_https_url(url: &str) -> bool {
    url.as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
}

fn refused_redirect(target: &str) -> io::Error {
    let message = format!("refusing non-HTTPS URL '{}'", redact::url(target));
    checks::refused(&message);
    io::Error::other(message)
}

fn is_redirect_stripped_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("private-token")
}

fn redirect_headers<'a>(headers: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    headers
        .iter()
        .copied()
        .filter(|(name, _)| !is_redirect_stripped_header(name))
        .collect()
}

fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn resolve_redirect_url(base: &str, location: &str) -> io::Result<String> {
    if location.is_empty()
        || location.bytes().any(|b| b.is_ascii_control())
        || location.starts_with('\\')
        || location.starts_with("/\\")
    {
        return Err(io::Error::other(format!(
            "unable to download '{}': invalid redirect location",
            redact::url(base)
        )));
    }
    if has_uri_scheme(location) {
        return Ok(location.to_owned());
    }
    if location.starts_with("//") {
        return Ok(format!("https:{location}"));
    }
    let scheme_end = base.find("://").map(|i| i + 3).ok_or_else(|| {
        io::Error::other(format!(
            "unable to download '{}': invalid redirect base URL",
            redact::url(base)
        ))
    })?;
    let rest = &base[scheme_end..];
    let path_start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[..path_start].contains('\\') {
        return Err(io::Error::other(format!(
            "unable to download '{}': invalid redirect base URL",
            redact::url(base)
        )));
    }
    let origin = &base[..scheme_end + path_start];
    if location.starts_with('/') {
        return Ok(format!("{origin}{location}"));
    }
    if location.starts_with('#') {
        let without_fragment = base.split('#').next().unwrap_or(base);
        return Ok(format!("{without_fragment}{location}"));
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

fn is_valid_userinfo(user: &str) -> bool {
    user.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'%'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
            )
    })
}

fn is_valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

fn is_valid_ipv6_literal(host: &str) -> bool {
    let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    !inner.is_empty()
        && inner
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
}

fn parse_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port_str.parse::<u16>().ok()
}

fn parse_https_host_port(at: &str) -> Option<(&str, u16)> {
    if !is_https_url(at) {
        return None;
    }
    // Reject ASCII control/whitespace anywhere in the URL so WHATWG parsers
    // (which strip tabs/newlines) cannot disagree with our authority boundary.
    if at
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let rest = &at[8..];
    let authority = rest.split(['/', '?', '#']).next()?;
    // Reject backslashes in authority: WHATWG URL parsers treat `\` as a path
    // delimiter for `https://`, so `https://evil.com\@allowed.com/` would be
    // sent to `evil.com` if allowed.
    if authority.is_empty() || authority.contains('\\') {
        return None;
    }
    let hostport = match authority.split_once('@') {
        Some((user, hp)) => {
            // Reject multiple `@` or malformed userinfo to prevent cross-parser
            // host smuggling.
            if hp.contains('@') || !is_valid_userinfo(user) {
                return None;
            }
            hp
        }
        None => authority,
    };
    if hostport.is_empty() {
        return None;
    }
    if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        let host = &hostport[..=end];
        if !is_valid_ipv6_literal(host) {
            return None;
        }
        let tail = &hostport[end + 1..];
        let port = if tail.is_empty() {
            443
        } else {
            parse_port(tail.strip_prefix(':')?)?
        };
        Some((host, port))
    } else if let Some((host, port_str)) = hostport.split_once(':') {
        if !is_valid_hostname(host) {
            return None;
        }
        Some((host, parse_port(port_str)?))
    } else {
        if !is_valid_hostname(hostport) {
            return None;
        }
        Some((hostport, 443))
    }
}

fn check_host(hosts: &[&str], url: &str, at: &str) -> io::Result<()> {
    let Some((name, port)) = parse_https_host_port(at) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unable to download '{}': bad uri: {}",
                redact::url(url),
                redact::url(at)
            ),
        ));
    };
    let full = format!("{name}:{port}");
    let is_this = |host: &&str| {
        host.eq_ignore_ascii_case(&full) || (port == 443 && host.eq_ignore_ascii_case(name))
    };
    if hosts.iter().any(is_this) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "refusing to send the request for '{}' to {full}: only {} may get it",
        redact::url(url),
        hosts.join(" and ")
    )))
}

fn scrub_error(err: io::Error, url: &str) -> io::Error {
    if status_code(&err).is_some() {
        return err;
    }
    let original = err.to_string();
    let mut scrubbed = redact::text(&original).into_owned();
    let authority = url.find("://").map_or(url, |at| &url[at + 3..]);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some((user, _)) = authority.rsplit_once('@')
        && !user.is_empty()
    {
        scrubbed = scrubbed.replace(user, "***");
    }
    if scrubbed == original {
        err
    } else {
        unavailable::reworded(&err, err.kind(), scrubbed)
    }
}

fn redirect_target(url: &str, response: &HttpResponse) -> io::Result<Option<String>> {
    if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(location) = response.header("location") else {
        return Ok(None);
    };
    let target = resolve_redirect_url(url, location)?;
    if !is_https_url(&target) {
        return Err(refused_redirect(&target));
    }
    Ok(Some(target))
}

#[derive(Clone, Copy)]
struct CallOptions<'a> {
    connect_timeout: Option<Duration>,
    timeout: Option<Duration>,
    headers: &'a [(&'a str, &'a str)],
    body: Option<&'a [u8]>,
    policy: RedirectPolicy<'a>,
}

fn request_retrying(
    transport: &dyn Transport,
    url: &str,
    options: CallOptions<'_>,
    mut wait: impl FnMut(Duration),
) -> io::Result<Body> {
    let mut retry = Retry::default();
    loop {
        let mut retry_after = None;
        let result = send_request(transport, url, options, &mut retry_after);
        if let Err(err) = &result {
            retry.failed(err, retry_after);
        }
        match retry.wait() {
            Some(asked) if result.is_err() => wait(asked),
            _ => return result,
        }
    }
}

/// The length that the body has to have. It can be repeated, but only with one value
/// (RFC 9110, section 8.6). A Transfer-Encoding overrides it (RFC 9112, section 6.3).
fn content_length(response: &HttpResponse) -> io::Result<Option<u64>> {
    if response.header("transfer-encoding").is_some() {
        return Ok(None);
    }
    let mut length = None;
    let values = response.headers_named("content-length");
    for value in values.flat_map(|values| values.split(',')) {
        let value = value.trim().parse::<u64>().ok();
        if value.is_none() || length.is_some_and(|length| Some(length) != value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the response has an invalid Content-Length",
            ));
        }
        length = value;
    }
    Ok(length)
}

fn send_request(
    transport: &dyn Transport,
    url: &str,
    options: CallOptions<'_>,
    retry_after: &mut Option<Duration>,
) -> io::Result<Body> {
    let CallOptions {
        connect_timeout,
        timeout,
        headers,
        mut body,
        policy,
    } = options;
    let hosts = match policy {
        RedirectPolicy::Within(hosts) => Some(hosts),
        RedirectPolicy::Any | RedirectPolicy::Links => None,
    };
    let mut at = url.to_owned();
    let mut current_headers = headers.to_vec();
    let mut links = Vec::new();
    let mut final_response = None;

    for _ in 0..=MAX_REDIRECTS {
        if let Some(hosts) = hosts {
            check_host(hosts, url, &at)?;
        }
        let method = if body.is_some() {
            HttpMethod::Post
        } else {
            HttpMethod::Get
        };
        let req = HttpRequest {
            method,
            url: &at,
            headers: &current_headers,
            body,
            connect_timeout,
            timeout,
        };
        let response = transport.send(&req).map_err(|err| scrub_error(err, &at))?;
        if matches!(policy, RedirectPolicy::Links) {
            links.extend(response.headers_named("link").map(str::to_owned));
        }
        if let Some(target) = redirect_target(&at, &response)? {
            current_headers = redirect_headers(&current_headers);
            if matches!(response.status, 301..=303) {
                body = None;
            }
            at = target;
            continue;
        }
        if let Some(ref reported_url) = response.final_url {
            if !is_https_url(reported_url) {
                return Err(refused_redirect(reported_url));
            }
            if let Some(hosts) = hosts {
                check_host(hosts, url, reported_url)?;
            }
            at = reported_url.clone();
        }
        final_response = Some(response);
        break;
    }

    let Some(response) = final_response else {
        return Err(io::Error::other(format!(
            "unable to download '{}': too many redirects",
            redact::url(url)
        )));
    };

    if !(200..300).contains(&response.status) {
        *retry_after = response
            .header("retry-after")
            .and_then(|value| value.trim().parse().ok())
            .map(Duration::from_secs);
        return Err(io::Error::other(HttpStatus(response.status)));
    }

    if !matches!(policy, RedirectPolicy::Links) {
        links = response.headers_named("link").map(str::to_owned).collect();
    }
    let link = (!links.is_empty()).then(|| links.join("\n"));
    let content_length = content_length(&response)?;
    // The fragment of a redirect is not a part of what was requested.
    if let Some(fragment) = at.find('#') {
        at.truncate(fragment);
    }
    let task = Task::bytes(format!("downloading {}", redact::url(url)), content_length);
    Ok(Body {
        reader: TrackedReader {
            reader: response.body,
            task: Some(task),
            left: content_length,
        },
        url: at,
        link,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::Mutex;

    struct RecordedRequest {
        method: HttpMethod,
        url: String,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
        connect_timeout: Option<Duration>,
        timeout: Option<Duration>,
    }

    struct MockTransport {
        responses: Mutex<VecDeque<io::Result<HttpResponse>>>,
        recorded: Mutex<Vec<RecordedRequest>>,
    }

    impl MockTransport {
        fn new(responses: Vec<io::Result<HttpResponse>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                recorded: Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<RecordedRequest> {
            self.recorded.lock().unwrap().drain(..).collect()
        }
    }

    impl Transport for MockTransport {
        fn send(&self, request: &HttpRequest<'_>) -> io::Result<HttpResponse> {
            self.recorded.lock().unwrap().push(RecordedRequest {
                method: request.method,
                url: request.url.to_owned(),
                headers: request
                    .headers
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
                body: request.body.map(<[u8]>::to_vec),
                connect_timeout: request.connect_timeout,
                timeout: request.timeout,
            });
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request")
        }
    }

    fn ok_response(body: &[u8]) -> io::Result<HttpResponse> {
        Ok(HttpResponse::new(
            200,
            Vec::new(),
            Box::new(Cursor::new(body.to_vec())),
        ))
    }

    fn read_body(headers: &[(&str, &str)], body: &[u8]) -> io::Result<Vec<u8>> {
        let headers = (headers.iter())
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let response = HttpResponse::new(200, headers, Box::new(Cursor::new(body.to_vec())));
        let transport = MockTransport::new(vec![Ok(response)]);
        let options = CallOptions {
            connect_timeout: None,
            timeout: None,
            headers: &[],
            body: None,
            policy: RedirectPolicy::Any,
        };
        let mut body = request_retrying(&transport, "https://a.example/x", options, |_| {})?;
        let mut read = Vec::new();
        body.read_to_end(&mut read)?;
        Ok(read)
    }

    #[test]
    fn a_body_has_the_length_that_the_response_said() {
        let kind = |length, body| {
            read_body(&[("Content-Length", length)], body)
                .map_err(|err| err.kind())
                .map(|read| read.len())
        };
        assert_eq!(kind("5", b"hello"), Ok(5));
        assert_eq!(kind("0", b""), Ok(0));
        assert_eq!(kind("100", b"hello"), Err(io::ErrorKind::UnexpectedEof));
        assert_eq!(kind("1", b""), Err(io::ErrorKind::UnexpectedEof));
        assert_eq!(kind("4", b"hello"), Err(io::ErrorKind::InvalidData));
        assert_eq!(kind("5, 5", b"hello"), Ok(5));
        assert_eq!(kind("5, 5", b"hel"), Err(io::ErrorKind::UnexpectedEof));
        for invalid in ["5, 6", "", "-1", "five", "5,", "99999999999999999999"] {
            assert_eq!(kind(invalid, b"hello"), Err(io::ErrorKind::InvalidData));
        }
        let twice = |second| {
            read_body(
                &[("content-length", "5"), ("Content-Length", second)],
                b"hello",
            )
        };
        assert_eq!(twice("5").unwrap(), b"hello");
        assert!(twice("6").is_err());
        assert_eq!(read_body(&[], b"hello").unwrap(), b"hello");
        let chunked = [("content-length", "100"), ("transfer-encoding", "chunked")];
        assert_eq!(read_body(&chunked, b"hello").unwrap(), b"hello");
    }

    #[test]
    fn the_url_that_answered_has_no_fragment() {
        let to = |location: &str| {
            let headers = vec![("location".to_owned(), location.to_owned())];
            Ok(HttpResponse::new(302, headers, Box::new(io::empty())))
        };
        let transport = MockTransport::new(vec![to("/y?a=b#part"), ok_response(b"")]);
        let options = CallOptions {
            connect_timeout: None,
            timeout: None,
            headers: &[],
            body: None,
            policy: RedirectPolicy::Any,
        };
        let body = request_retrying(&transport, "https://a.example/x", options, |_| {}).unwrap();
        assert_eq!(body.url(), "https://a.example/y?a=b");
    }

    #[test]
    fn refuses_non_https_initial_url_and_offline() {
        let transport = Arc::new(MockTransport::new(vec![]));
        let backend = Backend::Custom {
            transport: transport.clone(),
            offline: false,
            connect_timeout: 5,
        };
        let err = backend
            .send_retrying("http://user:SECRET@example.com/file", &[], None)
            .unwrap_err();
        assert!(err.to_string().contains("refusing non-HTTPS URL"));
        assert!(!err.to_string().contains("SECRET"));
        assert!(transport.recorded().is_empty());

        let offline = Backend::Custom {
            transport: transport.clone(),
            offline: true,
            connect_timeout: 5,
        };
        let err = offline
            .send_retrying("https://user:SECRET@example.com/file", &[], None)
            .unwrap_err();
        assert!(unavailable::is_unavailable(&err));
        assert!(!err.to_string().contains("SECRET"));
        assert!(transport.recorded().is_empty());
    }

    #[test]
    fn redirect_strips_auth_and_refuses_http_downgrade() {
        let transport = Arc::new(MockTransport::new(vec![
            Ok(HttpResponse::new(
                302,
                vec![
                    ("Location".into(), "https://cdn.example.com/tarball".into()),
                    (
                        "Link".into(),
                        "<https://immutable.example/1>; rel=\"immutable\"".into(),
                    ),
                ],
                Box::new(Cursor::new(Vec::new())),
            )),
            Ok(HttpResponse::new(
                200,
                vec![(
                    "Link".into(),
                    "<https://immutable.example/2>; rel=\"immutable\"".into(),
                )],
                Box::new(Cursor::new(b"payload".to_vec())),
            )),
        ]));
        let mut retry_after = None;
        let mut body = send_request(
            transport.as_ref(),
            "https://origin.example.com/archive",
            CallOptions {
                connect_timeout: Some(Duration::from_secs(10)),
                timeout: None,
                headers: &[
                    ("Authorization", "Bearer TOPSECRET"),
                    ("Private-Token", "PRIVSECRET"),
                    ("Accept", "application/octet-stream"),
                ],
                body: None,
                policy: RedirectPolicy::Links,
            },
            &mut retry_after,
        )
        .unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"payload");
        assert_eq!(body.url(), "https://cdn.example.com/tarball");
        assert_eq!(
            body.link(),
            Some(
                "<https://immutable.example/1>; rel=\"immutable\"\n<https://immutable.example/2>; rel=\"immutable\""
            )
        );

        let reqs = transport.recorded();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, HttpMethod::Get);
        assert_eq!(reqs[0].url, "https://origin.example.com/archive");
        assert_eq!(reqs[0].body, None);
        assert_eq!(reqs[0].timeout, None);
        assert_eq!(reqs[0].headers.len(), 3);
        assert_eq!(reqs[1].url, "https://cdn.example.com/tarball");
        assert_eq!(
            reqs[1].headers,
            vec![("Accept".into(), "application/octet-stream".into())]
        );

        // Downgrade to http:// on redirect must be refused and noted by checks.
        let downgrade = Arc::new(MockTransport::new(vec![Ok(HttpResponse::new(
            302,
            vec![("Location".into(), "http://evil.example.com/file".into())],
            Box::new(Cursor::new(Vec::new())),
        ))]));
        let (result, refused) = checks::watch(|| {
            send_request(
                downgrade.as_ref(),
                "https://origin.example.com/archive",
                CallOptions {
                    connect_timeout: None,
                    timeout: None,
                    headers: &[],
                    body: None,
                    policy: RedirectPolicy::Any,
                },
                &mut None,
            )
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("refusing non-HTTPS URL")
        );
        assert!(refused.is_some());
    }

    #[test]
    fn host_allowlist_blocks_disallowed_initial_and_redirect_hosts() {
        let transport = Arc::new(MockTransport::new(vec![Ok(HttpResponse::new(
            302,
            vec![("Location".into(), "https://other.example.com/mod".into())],
            Box::new(Cursor::new(Vec::new())),
        ))]));
        let err = send_request(
            transport.as_ref(),
            "https://allowed.example.com/mod",
            CallOptions {
                connect_timeout: None,
                timeout: None,
                headers: &[],
                body: None,
                policy: RedirectPolicy::Within(&["allowed.example.com"]),
            },
            &mut None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("other.example.com:443"));
        // Second hop was never sent.
        assert_eq!(transport.recorded().len(), 1);
    }

    #[test]
    fn host_allowlist_rejects_backslash_and_userinfo_smuggling() {
        for smuggled in [
            "https://evil.com\\@allowed.example.com/",
            "https://evil.com\\@allowed.example.com/mod",
            "https://allowed.example.com\\@evil.com/",
            "https://evil.com\\path",
            "https://a@b@allowed.example.com/",
            "https://evil.com\t@allowed.example.com/",
            "https://evil.com\n@allowed.example.com/",
            "https://allowed.example.com:+443/",
            "https://user:pass@evil.com\\@allowed.example.com/",
        ] {
            assert_eq!(
                parse_https_host_port(smuggled),
                None,
                "expected parse_https_host_port to reject {smuggled:?}"
            );
            let transport = Arc::new(MockTransport::new(vec![]));
            let err = send_request(
                transport.as_ref(),
                smuggled,
                CallOptions {
                    connect_timeout: None,
                    timeout: None,
                    headers: &[],
                    body: None,
                    policy: RedirectPolicy::Within(&["allowed.example.com"]),
                },
                &mut None,
            )
            .unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "{smuggled:?}: {err}"
            );
            assert!(
                transport.recorded().is_empty(),
                "must not send {smuggled:?}"
            );
        }

        // Redirect Location using WHATWG backslash scheme-relative tricks must be rejected.
        for bad_location in [
            "https://evil.com\\@allowed.example.com/mod",
            "//evil.com\\@allowed.example.com/mod",
            "/\\evil.com/mod",
            "\\\\evil.com/mod",
            "\\evil.com/mod",
        ] {
            let transport = Arc::new(MockTransport::new(vec![Ok(HttpResponse::new(
                302,
                vec![("Location".into(), bad_location.into())],
                Box::new(Cursor::new(Vec::new())),
            ))]));
            let err = send_request(
                transport.as_ref(),
                "https://allowed.example.com/start",
                CallOptions {
                    connect_timeout: None,
                    timeout: None,
                    headers: &[],
                    body: None,
                    policy: RedirectPolicy::Within(&["allowed.example.com"]),
                },
                &mut None,
            )
            .unwrap_err();
            assert_eq!(
                transport.recorded().len(),
                1,
                "redirect to {bad_location:?} must not be followed (err: {err})"
            );
        }

        // Valid HTTPS URLs with normal host, port, IPv6, and clean userinfo still parse.
        assert_eq!(
            parse_https_host_port("https://allowed.example.com/mod"),
            Some(("allowed.example.com", 443))
        );
        assert_eq!(
            parse_https_host_port("https://allowed.example.com:8443/mod"),
            Some(("allowed.example.com", 8443))
        );
        assert_eq!(
            parse_https_host_port("https://[::1]:8443/mod"),
            Some(("[::1]", 8443))
        );
        assert_eq!(
            parse_https_host_port("https://user:pass@allowed.example.com/mod"),
            Some(("allowed.example.com", 443))
        );
    }

    #[test]
    fn resolve_redirect_url_preserves_path_and_query_for_fragment_only_location() {
        assert_eq!(
            resolve_redirect_url("https://example.com/dir/file?rev=1", "#result").unwrap(),
            "https://example.com/dir/file?rev=1#result"
        );
        assert_eq!(
            resolve_redirect_url("https://example.com/dir/file?rev=1#old", "#new").unwrap(),
            "https://example.com/dir/file?rev=1#new"
        );
        assert_eq!(
            resolve_redirect_url("https://example.com", "#top").unwrap(),
            "https://example.com#top"
        );
    }

    #[test]
    fn retries_transient_statuses_and_honors_retry_after() {
        let transport = Arc::new(MockTransport::new(vec![
            Ok(HttpResponse::new(
                503,
                vec![("Retry-After".into(), "7".into())],
                Box::new(Cursor::new(Vec::new())),
            )),
            ok_response(b"ok"),
        ]));
        let mut waited = Vec::new();
        let mut body = request_retrying(
            transport.as_ref(),
            "https://cache.example.com/item",
            CallOptions {
                connect_timeout: Some(Duration::from_secs(15)),
                timeout: None,
                headers: &[],
                body: None,
                policy: RedirectPolicy::Any,
            },
            |d| waited.push(d),
        )
        .unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"ok");
        assert_eq!(waited, vec![Duration::from_secs(7)]);
        let reqs = transport.recorded();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].connect_timeout, Some(Duration::from_secs(15)));
    }

    #[test]
    fn post_redirect_policy_and_get_within_timeout() {
        let transport = Arc::new(MockTransport::new(vec![
            Ok(HttpResponse::new(
                307,
                vec![("Location".into(), "https://origin.example/step2".into())],
                Box::new(Cursor::new(Vec::new())),
            )),
            Ok(HttpResponse::new(
                303,
                vec![("Location".into(), "https://origin.example/final".into())],
                Box::new(Cursor::new(Vec::new())),
            )),
            ok_response(b"done"),
            ok_response(b"fast"),
        ]));
        let mut body = send_request(
            transport.as_ref(),
            "https://origin.example/start",
            CallOptions {
                connect_timeout: None,
                timeout: None,
                headers: &[],
                body: Some(b"post-data"),
                policy: RedirectPolicy::Any,
            },
            &mut None,
        )
        .unwrap();
        let mut out = Vec::new();
        body.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"done");

        let backend = Backend::Custom {
            transport: transport.clone(),
            offline: false,
            connect_timeout: 30,
        };
        let mut fast = Vec::new();
        backend
            .get_within("https://cache.example/key", Duration::from_secs(5))
            .unwrap()
            .read_to_end(&mut fast)
            .unwrap();
        assert_eq!(fast, b"fast");

        let reqs = transport.recorded();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].method, HttpMethod::Post);
        assert_eq!(reqs[0].body.as_deref(), Some(&b"post-data"[..]));
        // 307 preserves POST + body.
        assert_eq!(reqs[1].method, HttpMethod::Post);
        assert_eq!(reqs[1].body.as_deref(), Some(&b"post-data"[..]));
        // 303 switches to GET without body.
        assert_eq!(reqs[2].method, HttpMethod::Get);
        assert_eq!(reqs[2].body, None);
        // get_within clamps connect_timeout to limit and sets timeout.
        assert_eq!(reqs[3].connect_timeout, Some(Duration::from_secs(5)));
        assert_eq!(reqs[3].timeout, Some(Duration::from_secs(5)));
    }

    #[test]
    fn debug_redacts_secrets_in_request() {
        let req = HttpRequest {
            method: HttpMethod::Get,
            url: "https://user:SECRET@example.com/path?token=QUERYSECRET",
            headers: &[
                ("Authorization", "Bearer HEADERSECRET"),
                ("Private-Token", "PRIVSECRET"),
                ("Accept", "text/plain"),
            ],
            body: None,
            connect_timeout: None,
            timeout: None,
        };
        let shown = format!("{req:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("text/plain"), "{shown}");
    }

    #[test]
    fn debug_redacts_secrets_in_response() {
        let resp = HttpResponse::new(
            302,
            vec![
                (
                    "Location".into(),
                    "https://user:LOCSECRET@cdn.example.com/file?sig=SIGSECRET".into(),
                ),
                (
                    "Link".into(),
                    "<https://cdn.example.com/archive?token=LINKSECRET>; rel=\"immutable\"".into(),
                ),
                ("Set-Cookie".into(), "session=COOKIESECRET".into()),
            ],
            Box::new(Cursor::new(Vec::new())),
        )
        .with_final_url("https://user:FINALSECRET@origin.example.com/p?k=QUERYSECRET");
        let shown = format!("{resp:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("Location"), "{shown}");
        assert!(shown.contains("Link"), "{shown}");
    }
}
