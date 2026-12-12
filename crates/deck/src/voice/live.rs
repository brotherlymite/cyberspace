//! The live call's wire (SPEC 16.4): signaling the call on the ChatGPT
//! backend with the deck's sign-in, and the call's control socket.
//!
//! The webview's SDP offer and the session (model, instructions, voice,
//! client delegation) go to `{backend}/codex/realtime/calls`; the answer is
//! the SDP and a `Location` with the call id. deckd then opens the call's
//! control socket, `{live}/v1/live/<call id>`, with the same headers. One
//! thread owns the socket: it writes what deckd queues and reads events.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use deck_proto::manager::check_sdp;
use deck_proto::text::clean_line;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

use crate::http;
use crate::manager::chatgpt::{CLIENT_VERSION, ChatGpt, Creds, words};
use crate::secrets::Secrets;

/// The model of live calls.
const LIVE_MODEL: &str = "gpt-live-1.1-codex";
/// The client name the live endpoint expects in `originator` and the user
/// agent.
const LIVE_CLIENT: &str = "Codex Desktop";
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TRIES: u32 = 5;
/// The socket thread looks for queued messages this often.
const POLL: Duration = Duration::from_millis(50);
/// Context appended to a delegation goes in pieces of at most this many bytes.
const CHUNK: usize = 500;
/// The largest event read from the socket.
const MAX_EVENT: usize = 1 << 20;

/// A signaled call: the SDP answer and the headers its socket opens with.
pub struct Signaled {
    pub sdp: String,
    pub call: String,
    headers: Vec<(&'static str, String)>,
}

/// The headers of the live endpoint. `session` names the deck's
/// conversation; `realtime` this call.
fn headers(creds: &Creds, session: &str, realtime: &str) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("authorization", format!("Bearer {}", creds.access)),
        ("openai-alpha", "quicksilver=v2".to_owned()),
        ("user-agent", format!("{LIVE_CLIENT}/{CLIENT_VERSION}")),
        ("x-session-id", realtime.to_owned()),
        ("originator", LIVE_CLIENT.to_owned()),
        ("version", CLIENT_VERSION.to_owned()),
        ("session-id", session.to_owned()),
        ("thread-id", session.to_owned()),
    ];
    if let Some(id) = &creds.account_id {
        h.push(("chatgpt-account-id", id.clone()));
    }
    h
}

/// Signal the call with the webview's offer. A refused token is renewed
/// and the call signaled again.
pub fn signal(
    chatgpt: &ChatGpt,
    secrets: &Secrets,
    offer: &str,
    instructions: &str,
    voice: &str,
    session: &str,
) -> Result<Signaled, String> {
    let creds = chatgpt.access(secrets).map_err(|e| e.note())?;
    let mut random = [0u8; 16];
    crate::secrets::random_bytes(&mut random)?;
    let realtime = crate::manager::uuid(&random);
    let body = json!({
        "sdp": offer,
        "session": {
            "model": LIVE_MODEL,
            "instructions": instructions,
            "audio": {"output": {"voice": voice}},
            "delegation": {"type": "client"},
        },
    });
    let url = format!(
        "{}/codex/realtime/calls?intent=quicksilver&architecture=avas",
        chatgpt.endpoints.backend
    );
    let post = |creds: &Creds| {
        let mut h = headers(creds, session, &realtime);
        h.push(("accept", "*/*".to_owned()));
        let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        http::post_json_for_text(&url, &h, &body, SIGNAL_TIMEOUT)
    };
    let (answer, location, creds) = match post(&creds) {
        Err(e) if e.status() == Some(401) => {
            let creds = chatgpt
                .after_refusal(secrets, &creds)
                .map_err(|e| e.note())?;
            let (a, l) = post(&creds).map_err(|e| signal_error(&e))?;
            (a, l, creds)
        }
        Err(e) => return Err(signal_error(&e)),
        Ok((a, l)) => (a, l, creds),
    };
    check_sdp(&answer).map_err(|_| "the voice call answered without an SDP answer".to_owned())?;
    let call = location
        .as_deref()
        .and_then(call_id)
        .ok_or("the voice call answered without a call id")?;
    Ok(Signaled {
        sdp: answer,
        headers: headers(&creds, session, &realtime),
        call,
    })
}

fn signal_error(e: &http::HttpError) -> String {
    format!("the voice call was refused ({})", words(e))
}

/// The `rtc_…` call id in a `Location` header.
fn call_id(location: &str) -> Option<String> {
    location
        .split(['?', '#'])
        .next()?
        .split('/')
        .find(|s| {
            s.len() > 4
                && s.len() <= 128
                && s.starts_with("rtc_")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .map(str::to_owned)
}

/// A plain or TLS connection under the socket.
enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => s.get_ref(),
        }
    }
}

/// Open the call's control socket, trying a few times: the call may need
/// a moment before its socket takes connections.
pub fn connect(
    live: &str,
    signaled: &Signaled,
) -> Result<WebSocket<impl Read + Write + Send + use<>>, String> {
    let url = format!("{live}/v1/live/{}", signaled.call);
    let mut last = String::new();
    for attempt in 0..CONNECT_TRIES {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(200 << attempt));
        }
        match open(&url, &signaled.headers) {
            Ok(ws) => return Ok(ws),
            Err(e) => last = e,
        }
    }
    Err(format!(
        "the voice call's control socket did not open: {last}"
    ))
}

fn open(url: &str, headers: &[(&'static str, String)]) -> Result<WebSocket<Stream>, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url
        .strip_prefix("ws://127.0.0.1:")
        .or_else(|| url.strip_prefix("ws://localhost:"))
    {
        (false, r)
    } else {
        return Err("only wss URLs (or ws on this machine) are allowed".to_owned());
    };
    let authority = if tls {
        rest.split('/').next().unwrap_or("")
    } else {
        ""
    };
    let (host, port) = if tls {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "bad port")?),
            None => (authority, 443),
        }
    } else {
        let port = rest.split('/').next().unwrap_or("");
        ("127.0.0.1", port.parse::<u16>().map_err(|_| "bad port")?)
    };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|_| "the host was not found".to_owned())?
        .next()
        .ok_or("the host was not found")?;
    let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("the connection failed ({})", e.kind()))?;
    tcp.set_read_timeout(Some(CONNECT_TIMEOUT))
        .and_then(|()| tcp.set_write_timeout(Some(CONNECT_TIMEOUT)))
        .and_then(|()| tcp.set_nodelay(true))
        .map_err(|e| format!("the connection failed ({})", e.kind()))?;
    let stream = if tls {
        let name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| "bad host name".to_owned())?;
        let conn = rustls::ClientConnection::new(tls_config()?, name)
            .map_err(|e| format!("TLS failed: {e}"))?;
        Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
    } else {
        Stream::Plain(tcp)
    };
    let mut request = url
        .into_client_request()
        .map_err(|_| "bad socket URL".to_owned())?;
    for (k, v) in headers {
        let v = HeaderValue::from_str(v).map_err(|_| "a header is not valid".to_owned())?;
        request.headers_mut().insert(*k, v);
    }
    let (mut ws, _) = tungstenite::client(request, stream).map_err(|e| match e {
        tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
            format!("the socket was refused ({})", r.status().as_u16())
        }
        tungstenite::HandshakeError::Failure(e) => clean_line(&e.to_string(), 200),
        tungstenite::HandshakeError::Interrupted(_) => "the socket handshake stalled".to_owned(),
    })?;
    ws.get_mut()
        .tcp()
        .set_read_timeout(Some(POLL))
        .map_err(|e| format!("the connection failed ({})", e.kind()))?;
    ws.set_config(|c| {
        c.max_message_size = Some(MAX_EVENT);
        c.max_frame_size = Some(MAX_EVENT);
    });
    Ok(ws)
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(http::ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// What deckd queues for the socket.
pub enum Out {
    Send(Value),
    /// Close the session and the socket.
    Close,
}

/// The sender side of a running socket thread.
#[derive(Clone)]
pub struct Link {
    tx: Sender<Out>,
}

impl Link {
    pub fn send(&self, v: Value) {
        let _ = self.tx.send(Out::Send(v));
    }

    pub fn close(&self) {
        let _ = self.tx.send(Out::Close);
    }

    /// Hand a delegation's answer to the call, in pieces it takes.
    pub fn answer(&self, delegation: &str, text: &str) {
        let context = format!("\"Agent Final Message\":\n\n{text}");
        for piece in chunks(&context, CHUNK) {
            self.send(json!({
                "type": "delegation.context.append",
                "delegation_item_id": delegation,
                "content": [{"type": "input_text", "text": piece}],
            }));
        }
    }
}

/// Run the socket on its own thread: `event` gets each event, `ended` the
/// reason the socket ended (None when deckd closed it).
pub fn run(
    ws: WebSocket<impl Read + Write + Send + 'static>,
    event: impl Fn(Value) + Send + 'static,
    ended: impl FnOnce(Option<String>) + Send + 'static,
) -> Link {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || ended(pump(ws, &rx, &event)));
    Link { tx }
}

fn pump(
    mut ws: WebSocket<impl Read + Write>,
    rx: &Receiver<Out>,
    event: &impl Fn(Value),
) -> Option<String> {
    loop {
        loop {
            match rx.try_recv() {
                Ok(Out::Send(v)) => {
                    if let Err(e) = ws.send(Message::text(v.to_string())) {
                        return Some(format!("the control socket failed ({})", short(&e)));
                    }
                }
                Ok(Out::Close) | Err(TryRecvError::Disconnected) => {
                    let _ = ws.send(Message::text(json!({"type": "session.close"}).to_string()));
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    return None;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    event(v);
                }
            }
            Ok(Message::Close(_)) => return Some("the call's control socket closed".to_owned()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Some("the call's control socket closed".to_owned());
            }
            Err(e) => return Some(format!("the control socket failed ({})", short(&e))),
        }
    }
}

fn short(e: &tungstenite::Error) -> String {
    clean_line(&e.to_string(), 120)
}

/// Text in pieces of at most `max` bytes, cut between characters.
fn chunks(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut end = max;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    out.push(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_call_id_comes_from_the_location() {
        assert_eq!(
            call_id("/v1/realtime/calls/rtc_abc-1?x=1").as_deref(),
            Some("rtc_abc-1")
        );
        assert_eq!(call_id("https://h/rtc_9/").as_deref(), Some("rtc_9"));
        assert_eq!(call_id("/calls/abc"), None);
        assert_eq!(call_id("/calls/rtc_a%2F..").as_deref(), None);
    }

    #[test]
    fn context_goes_in_pieces_cut_between_characters() {
        let text = "é".repeat(400);
        let pieces = chunks(&text, CHUNK);
        assert!(pieces.iter().all(|p| p.len() <= CHUNK));
        assert_eq!(pieces.concat(), text);
        assert_eq!(chunks("", CHUNK), [""]);
    }
}
