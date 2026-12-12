//! Blocking HTTPS for Telegram's Bot API (SPEC 17) and the manager's
//! ChatGPT sign-in, model and voice calls (SPEC 16).
//!
//! rustls with ring and the webpki roots. Only https URLs are allowed, or
//! http to 127.0.0.1 and localhost, where tests run fake servers. Every
//! call has a timeout and a cap on the answer's size. Errors never hold the
//! URL, a header or a request body: Telegram URLs carry the bot token, and
//! the manager's headers and forms carry its ChatGPT tokens.

use std::io::{BufRead, BufReader};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use ureq::Agent;
use ureq::http::Response;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// The largest answer read by [`post_json`].
const MAX_BODY: usize = 8 << 20;
/// The part of an error answer kept in [`HttpError::Status`].
const MAX_ERROR_BODY: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("only https URLs (or http on localhost) are allowed")]
    Url,
    /// A non-2xx answer. `body` is the start of the answer, raw; read it
    /// through [`HttpError::api_message`], which cleans it.
    #[error("the server answered {code}")]
    Status { code: u16, body: String },
    #[error("{0}")]
    Transport(String),
    #[error("the answer is larger than {0} bytes")]
    TooLarge(usize),
    #[error("the answer is not valid JSON")]
    Json,
}

impl HttpError {
    /// The server's own words for a non-2xx answer, cleaned and cut: the
    /// Bot API's `description`, an API's `error.message`, an OAuth server's
    /// `error_description`, or a `detail`.
    pub fn api_message(&self) -> Option<String> {
        let HttpError::Status { body, .. } = self else {
            return None;
        };
        let v: serde_json::Value = serde_json::from_str(body).ok()?;
        let text = [
            "/description",
            "/error/message",
            "/error_description",
            "/detail",
            "/message",
        ]
        .iter()
        .find_map(|p| v.pointer(p).and_then(serde_json::Value::as_str))?;
        Some(deck_proto::text::clean_line(text, 300))
    }

    /// The machine-readable code of a non-2xx answer: an OAuth `error`, or
    /// an API's `error.code`.
    pub fn code(&self) -> Option<String> {
        let HttpError::Status { body, .. } = self else {
            return None;
        };
        let v: serde_json::Value = serde_json::from_str(body).ok()?;
        let code = v
            .get("error")
            .and_then(serde_json::Value::as_str)
            .or_else(|| v.pointer("/error/code").and_then(serde_json::Value::as_str))?;
        Some(deck_proto::text::clean_line(code, 80))
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            HttpError::Status { code, .. } => Some(*code),
            _ => None,
        }
    }
}

/// An answer as it came: the status and the body.
type RawAnswer = (u16, Vec<u8>);

/// Refuse anything but https, or http to this machine.
pub fn check_url(url: &str) -> Result<(), HttpError> {
    let ok = (url.starts_with("https://") || is_local(url))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok { Ok(()) } else { Err(HttpError::Url) }
}

/// The proxy from the environment, never for this machine.
fn proxy(url: &str) -> Option<ureq::Proxy> {
    if is_local(url) {
        None
    } else {
        AGENT.config().proxy().cloned()
    }
}

fn is_local(url: &str) -> bool {
    [
        "http://127.0.0.1:",
        "http://127.0.0.1/",
        "http://localhost:",
        "http://localhost/",
    ]
    .iter()
    .any(|p| url.starts_with(p))
}

/// rustls on ring. rustls now leans to aws-lc-rs, which the static musl
/// build of the host binary cannot use as easily.
#[expect(deprecated, reason = "ring keeps the musl build free of aws-lc")]
pub(crate) fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

static AGENT: LazyLock<Agent> = LazyLock::new(|| {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(ring_provider())
        .build();
    Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        // Follow nothing: the answer comes from the host that was asked.
        .max_redirects(0)
        .user_agent(concat!("cyberspace/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
});

/// Request headers, as name and value.
pub type Headers<'a> = &'a [(&'a str, &'a str)];

/// POST a JSON body; the answer must be JSON (at most [`MAX_BODY`]).
pub fn post_json(
    url: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, HttpError> {
    post_json_with(url, &[], body, timeout)
}

/// [`post_json`] with request headers.
pub fn post_json_with(
    url: &str,
    headers: Headers<'_>,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, HttpError> {
    let (code, body) = post_raw(
        url,
        headers,
        "application/json",
        &json_bytes(body)?,
        timeout,
    )?;
    json_answer(code, &body)
}

/// POST a form (`application/x-www-form-urlencoded`); the answer must be JSON.
pub fn post_form(
    url: &str,
    form: &[(&str, &str)],
    timeout: Duration,
) -> Result<serde_json::Value, HttpError> {
    let body = form_encode(form);
    let (code, body) = post_raw(
        url,
        &[("accept", "application/json")],
        "application/x-www-form-urlencoded",
        body.as_bytes(),
        timeout,
    )?;
    json_answer(code, &body)
}

/// POST a JSON body whose 2xx answer is text, with the `Location` header
/// the server set (the voice call's signaling answers an SDP this way).
pub fn post_json_for_text(
    url: &str,
    headers: Headers<'_>,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<(String, Option<String>), HttpError> {
    check_url(url)?;
    let resp = request(AGENT.post(url), url, headers, timeout)
        .content_type("application/json")
        .send(&json_bytes(body)?[..]);
    let mut resp = resp.map_err(transport)?;
    let code = resp.status().as_u16();
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = read_body(&mut resp, MAX_BODY)?;
    if !(200..300).contains(&code) {
        return Err(status_error(code, &body));
    }
    let text = String::from_utf8(body).map_err(|_| HttpError::Json)?;
    Ok((text, location))
}

/// GET a JSON answer (at most [`MAX_BODY`]).
pub fn get_json(
    url: &str,
    headers: Headers<'_>,
    timeout: Duration,
) -> Result<serde_json::Value, HttpError> {
    check_url(url)?;
    let mut req = AGENT
        .get(url)
        .config()
        .timeout_global(Some(timeout))
        .proxy(proxy(url))
        .build();
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let (code, body) = finish(req.call(), MAX_BODY)?;
    json_answer(code, &body)
}

/// POST a JSON body and read the answer as server-sent events: `each` gets
/// every event's JSON data, in order, until it answers false or the stream
/// ends. A non-2xx answer is an error before any event. At most
/// [`MAX_BODY`] bytes are read.
pub fn post_events(
    url: &str,
    headers: Headers<'_>,
    body: &serde_json::Value,
    timeout: Duration,
    mut each: impl FnMut(serde_json::Value) -> bool,
) -> Result<(), HttpError> {
    check_url(url)?;
    let resp = request(AGENT.post(url), url, headers, timeout)
        .content_type("application/json")
        .send(&json_bytes(body)?[..]);
    let resp = resp.map_err(transport)?;
    let code = resp.status().as_u16();
    let mut body = resp.into_body();
    if !(200..300).contains(&code) {
        let mut reader = body.with_config().limit(MAX_ERROR_BODY as u64).reader();
        let mut text = Vec::new();
        // A cut or broken error answer still says its status.
        let _ = std::io::Read::read_to_end(&mut reader, &mut text);
        return Err(status_error(code, &text));
    }
    let reader = body.into_with_config().limit(MAX_BODY as u64).reader();
    let mut lines = BufReader::new(reader);
    let mut data = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = lines.read_line(&mut line).map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidData => HttpError::Json,
            std::io::ErrorKind::TimedOut => {
                HttpError::Transport("the request timed out".to_owned())
            }
            k => HttpError::Transport(format!("the answer broke off ({k})")),
        })?;
        let text = line.trim_end_matches(['\r', '\n']);
        if n == 0 || text.is_empty() {
            if !data.is_empty() {
                let event = std::mem::take(&mut data);
                if event != "[DONE]" {
                    let value = serde_json::from_str(&event).map_err(|_| HttpError::Json)?;
                    if !each(value) {
                        return Ok(());
                    }
                }
            }
            if n == 0 {
                return Ok(());
            }
            continue;
        }
        if let Some(d) = text.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
    }
}

fn json_bytes(body: &serde_json::Value) -> Result<Vec<u8>, HttpError> {
    serde_json::to_vec(body).map_err(|_| HttpError::Json)
}

/// A request with its timeout, proxy and headers.
fn request(
    builder: ureq::RequestBuilder<ureq::typestate::WithBody>,
    url: &str,
    headers: Headers<'_>,
    timeout: Duration,
) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    let mut req = builder
        .config()
        .timeout_global(Some(timeout))
        .proxy(proxy(url))
        .build();
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req
}

fn post_raw(
    url: &str,
    headers: Headers<'_>,
    content_type: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<RawAnswer, HttpError> {
    check_url(url)?;
    let resp = request(AGENT.post(url), url, headers, timeout)
        .content_type(content_type)
        .send(body);
    finish(resp, MAX_BODY)
}

/// `application/x-www-form-urlencoded` text of some pairs.
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Percent-encode everything but the unreserved characters of RFC 3986.
pub fn url_encode(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The pairs of a query string (`a=1&b=x%20y`), decoded; `+` is a space.
/// None when an escape is broken or a value is not UTF-8.
pub fn query_pairs(query: &str) -> Option<Vec<(String, String)>> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((url_decode(k)?, url_decode(v)?))
        })
        .collect()
}

fn url_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let hi = char::from(bytes.next()?).to_digit(16)?;
                let lo = char::from(bytes.next()?).to_digit(16)?;
                out.push(u8::try_from(hi * 16 + lo).ok()?);
            }
            b => out.push(b),
        }
    }
    String::from_utf8(out).ok()
}

/// GET a file, at most `max` bytes.
pub fn get_bytes(url: &str, max: usize, timeout: Duration) -> Result<Vec<u8>, HttpError> {
    check_url(url)?;
    let resp = AGENT
        .get(url)
        .config()
        .timeout_global(Some(timeout))
        .proxy(proxy(url))
        .build()
        .call();
    let (code, body) = finish(resp, max)?;
    if !(200..300).contains(&code) {
        return Err(status_error(code, &body));
    }
    Ok(body)
}

/// Lowercase hex of some bytes.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn finish(
    resp: Result<Response<ureq::Body>, ureq::Error>,
    max: usize,
) -> Result<RawAnswer, HttpError> {
    let mut resp = resp.map_err(transport)?;
    let code = resp.status().as_u16();
    let body = read_body(&mut resp, max)?;
    Ok((code, body))
}

fn read_body(resp: &mut Response<ureq::Body>, max: usize) -> Result<Vec<u8>, HttpError> {
    resp.body_mut()
        .with_config()
        .limit(max as u64)
        .read_to_vec()
        .map_err(|e| match e {
            ureq::Error::BodyExceedsLimit(_) => HttpError::TooLarge(max),
            e => transport(e),
        })
}

fn json_answer(code: u16, body: &[u8]) -> Result<serde_json::Value, HttpError> {
    if !(200..300).contains(&code) {
        return Err(status_error(code, body));
    }
    serde_json::from_slice(body).map_err(|_| HttpError::Json)
}

/// A non-2xx answer as an error, its body cut.
fn status_error(code: u16, body: &[u8]) -> HttpError {
    let end = body.len().min(MAX_ERROR_BODY);
    HttpError::Status {
        code,
        body: String::from_utf8_lossy(&body[..end]).into_owned(),
    }
}

/// ureq's errors in words that never hold the URL or a header.
fn transport(e: ureq::Error) -> HttpError {
    use ureq::Error as E;
    let what = match e {
        E::Timeout(_) => "the request timed out".to_owned(),
        E::HostNotFound => "the host was not found".to_owned(),
        E::ConnectionFailed => "the connection failed".to_owned(),
        E::Io(e) => format!("the connection failed ({})", e.kind()),
        E::BodyExceedsLimit(n) => {
            return HttpError::TooLarge(usize::try_from(n).unwrap_or(usize::MAX));
        }
        E::Rustls(e) => format!("TLS failed: {e}"),
        E::Tls(m) => format!("TLS failed: {m}"),
        E::BadUri(_) | E::RequireHttpsOnly(_) => return HttpError::Url,
        E::Http(_) => "a request header is not valid".to_owned(),
        E::BodyStalled => "the answer stalled".to_owned(),
        E::Protocol(_) => "the server broke the HTTP protocol".to_owned(),
        E::LargeResponseHeader(..) => "the answer's headers are too large".to_owned(),
        _ => "the request failed".to_owned(),
    };
    HttpError::Transport(what)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// Answer one request with `answer`; hand back what was sent.
    fn serve_once(answer: Vec<u8>) -> (String, thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = Vec::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                head.extend_from_slice(line.as_bytes());
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            head.extend_from_slice(&body);
            let mut stream = stream;
            stream.write_all(&answer).unwrap();
            head
        });
        (format!("http://127.0.0.1:{port}"), h)
    }

    fn answer(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn only_https_or_this_machine() {
        assert!(check_url("https://api.telegram.org").is_ok());
        assert!(check_url("http://127.0.0.1:9/v1").is_ok());
        assert!(check_url("http://localhost/x").is_ok());
        for bad in [
            "http://api.telegram.org",
            "http://localhost.evil.com/",
            "http://127.0.0.1.evil.com/",
            "ftp://x",
            "https://a b",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_keep_the_status_and_body_but_never_the_url() {
        let (base, h) = serve_once(answer(
            "401 Unauthorized",
            r#"{"ok":false,"description":"bad token\u001b[2J"}"#,
        ));
        let url = format!("{base}/bot123:SECRET/getMe");
        let e = post_json(&url, &serde_json::json!({"a": 1}), Duration::from_secs(5)).unwrap_err();
        let sent = String::from_utf8(h.join().unwrap()).unwrap();
        assert!(sent.starts_with("POST /bot123:SECRET/getMe "), "{sent}");
        assert!(sent.ends_with(r#"{"a":1}"#), "{sent}");
        assert_eq!(e.status(), Some(401));
        assert_eq!(e.api_message().as_deref(), Some("bad token[2J"));
        let shown = format!("{e} {e:?}");
        assert!(!e.to_string().contains("SECRET"), "{shown}");

        // A refused connection names nothing of the URL.
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        let e = get_bytes(
            &format!("http://127.0.0.1:{port}/bot1:SECRET/x"),
            100,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(!format!("{e}").contains("SECRET"), "{e}");
    }

    #[test]
    fn answers_over_the_cap_are_refused() {
        let big = "x".repeat(2000);
        let (base, h) = serve_once(answer("200 OK", &big));
        let e = get_bytes(&base, 1000, Duration::from_secs(5)).unwrap_err();
        assert!(matches!(e, HttpError::TooLarge(1000)), "{e:?}");
        let _ = h.join();
    }
}
