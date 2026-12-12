//! The link to deckd (SPEC 8.2): one `deck attach` child that carries JSON
//! lines both ways; in remote mode that child is `ssh -T host deck attach`.
//! A supervisor thread keeps it up and reconnects after 1, 2, 4 and 8
//! seconds, then every 15 seconds. A restart (new settings) starts over at once.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::{
    BUILD, ClientFrame, ClientKind, Command as DeckCommand, EventFrame, Hello, HelloAnswer,
    MAX_LINE, Outcome, PROTO, Request, Seq, ServerFrame, VERSION,
};
use serde::Serialize;
use serde_json::Value;

use crate::lock;
use crate::ssh::{self, Host};

/// How long a call waits for its answer.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `deck attach` may take to answer the hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Seconds to wait before each new try; after the last one, [`RETRY_MAX`].
const RETRY: [u64; 4] = [1, 2, 4, 8];
const RETRY_MAX: u64 = 15;
/// The longest error line kept from `deck attach`.
const MAX_DETAIL: usize = 300;
/// Why deckd is another build than this app, and the fix: on a host,
/// installing this app's deck there. None when they match.
fn mismatch(answer: &HelloAnswer, host: Option<&Host>) -> Option<(String, Option<LinkFix>)> {
    if answer.proto == PROTO && answer.version == VERSION && answer.build == BUILD {
        return None;
    }
    let build = match answer.build.as_str() {
        "" => "unknown".to_owned(),
        b => deck_proto::text::clean_line(b, 20),
    };
    let theirs = format!(
        "deck {} (protocol {}, build {build})",
        deck_proto::text::clean_line(&answer.version, 40),
        answer.proto,
    );
    let ours = format!("this app ({VERSION}, protocol {PROTO}, build {BUILD})");
    Some(match host {
        Some(_) => (
            format!("{theirs} on the host does not match {ours}. Update deck on the host"),
            Some(LinkFix::InstallDeck),
        ),
        None => (
            format!("{theirs} does not match {ours}: build both from the same source"),
            None,
        ),
    })
}

/// The last lines of stderr kept to tell why the child ended.
const STDERR_LINES: usize = 8;
/// How long a child whose stream ended may take to exit on its own.
const EXIT_WAIT: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Connecting,
    Up,
    Down,
}

/// A fix the window can offer while the link is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkFix {
    /// deck on the host is missing, or is another build than this app:
    /// installing this app's deck there fixes it.
    InstallDeck,
}

/// What `link_state` returns and `deck://link` carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkStatus {
    pub state: LinkState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<LinkFix>,
}

impl LinkStatus {
    fn new(state: LinkState, detail: Option<String>, boot: Option<u64>) -> Self {
        Self {
            state,
            detail,
            boot,
            fix: None,
        }
    }
}

/// Where the link sends what it hears: the window in the app, a channel in tests.
pub trait Sink: Send + Sync + 'static {
    fn event(&self, frame: &EventFrame);
    fn link(&self, status: &LinkStatus);
}

type Writer = Box<dyn Write + Send>;
type Shared = Arc<Mutex<Child>>;

pub struct Link {
    sink: Box<dyn Sink>,
    /// New for each start of the app (SPEC 22).
    instance: String,
    next_id: AtomicU64,
    status: Mutex<LinkStatus>,
    writer: Mutex<Option<Writer>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Outcome>>>,
    /// The last event seen, sent in the next hello to get the ones missed.
    last_seq: Mutex<Option<Seq>>,
    /// Counts restarts. A try started before the last restart is stopped.
    generation: Mutex<u64>,
    /// Wakes the supervisor from its pause between tries on a restart.
    wake: Condvar,
    /// The running child, so a restart can stop it.
    child: Mutex<Option<Shared>>,
}

/// How to start the link, made fresh before each try so new settings and a
/// new build are picked up: `deck attach`, or ssh running it on the host.
pub struct Launch {
    pub command: Command,
    /// Something the window should know once, such as a missing login PATH.
    /// It is shown in the `detail` of the next link status.
    pub note: Option<String>,
    /// The host in remote mode. The status names it, and ssh's exit codes
    /// are read as ssh failures (255) or a missing `deck` (127).
    pub host: Option<Host>,
}

/// How one connection ended.
struct Ended {
    /// The hello went through, so the link was up for a while.
    was_up: bool,
    why: String,
    fix: Option<LinkFix>,
}

impl Ended {
    fn early(why: impl Into<String>) -> Self {
        Self {
            was_up: false,
            why: why.into(),
            fix: None,
        }
    }
}

impl Link {
    pub fn new(sink: Box<dyn Sink>) -> Result<Arc<Link>, String> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|e| format!("no random bytes for the instance id: {e}"))?;
        let instance = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Arc::new(Link {
            sink,
            instance,
            next_id: AtomicU64::new(1),
            status: Mutex::new(LinkStatus::new(LinkState::Connecting, None, None)),
            writer: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            last_seq: Mutex::new(None),
            generation: Mutex::new(0),
            wake: Condvar::new(),
            child: Mutex::new(None),
        }))
    }

    pub fn status(&self) -> LinkStatus {
        lock(&self.status).clone()
    }

    /// Send one request to deckd and wait for its answer.
    pub fn call(&self, req: Request) -> Result<Value, String> {
        self.call_within(req, CALL_TIMEOUT)
    }

    /// [`Link::call`] with its own time limit, for work that takes long on
    /// deckd's side, like copying a seed.
    pub fn call_within(&self, req: Request, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = ClientFrame::Command(DeckCommand { id, req }).to_line();
        if line.len() > MAX_LINE {
            return Err("the request is too large".into());
        }
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(id, tx);
        if let Err(e) = self.send_line(&line) {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok(Outcome::Ok(value)) => Ok(value),
            Ok(Outcome::Err(message)) => Err(message),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                Err(format!(
                    "deckd did not answer within {} s",
                    timeout.as_secs()
                ))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err("the link to deckd closed before the answer came".into())
            }
        }
    }

    fn send_line(&self, line: &str) -> Result<(), String> {
        let mut writer = lock(&self.writer);
        match writer.as_mut() {
            Some(w) => write_line(w, line).map_err(|e| format!("could not write to deckd: {e}")),
            None => {
                drop(writer);
                let status = self.status();
                Err(match status.detail {
                    Some(detail) => format!("not connected to deckd: {detail}"),
                    None => "not connected to deckd yet".into(),
                })
            }
        }
    }

    fn set_status(&self, next: LinkStatus) {
        {
            let mut status = lock(&self.status);
            if *status == next {
                return;
            }
            *status = next.clone();
        }
        self.sink.link(&next);
    }

    /// Start the supervisor thread. `launch` runs on that thread before each try.
    pub fn start(
        self: &Arc<Self>,
        launch: impl Fn() -> Result<Launch, String> + Send + 'static,
    ) -> std::io::Result<()> {
        let link = Arc::clone(self);
        thread::Builder::new()
            .name("deck-link".into())
            .spawn(move || link.supervise(launch))?;
        Ok(())
    }

    /// Drop the current connection and connect again at once, with a fresh
    /// launch: used after the settings change.
    pub fn restart(&self) {
        *lock(&self.generation) += 1;
        self.wake.notify_all();
        let child = lock(&self.child).clone();
        if let Some(child) = child {
            // Killing an exited child fails harmlessly.
            let _ = lock(&child).kill();
        }
    }

    fn generation(&self) -> u64 {
        *lock(&self.generation)
    }

    /// Wait `delay`, or less when a restart comes. True on a restart.
    fn pause(&self, delay: Duration, generation: u64) -> bool {
        let guard = lock(&self.generation);
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, delay, |g| *g == generation)
            .unwrap_or_else(PoisonError::into_inner);
        *guard != generation
    }

    fn supervise(&self, launch: impl Fn() -> Result<Launch, String>) {
        let mut tries = 0usize;
        // While it tries again, the window still sees why the last try failed.
        let mut last_why = None;
        let mut last_fix = None;
        let mut noted = false;
        loop {
            let generation = self.generation();
            self.set_status(LinkStatus {
                fix: last_fix,
                ..LinkStatus::new(LinkState::Connecting, last_why.take(), None)
            });
            let mut note = None;
            let mut host = None;
            let ended = match launch() {
                Ok(l) => {
                    if !noted {
                        noted = true;
                        note = l.note;
                    }
                    host = l.host;
                    self.run_child(l.command, host.as_ref(), generation, &mut note)
                }
                Err(why) => Ended::early(why),
            };
            if self.generation() != generation {
                tries = 0;
                continue;
            }
            if ended.was_up {
                tries = 0;
            }
            let why = match note {
                Some(note) => format!("{}. {note}", ended.why),
                None => ended.why,
            };
            let why = match &host {
                Some(host) => format!("{host}: {why}"),
                None => why,
            };
            last_why = Some(why);
            last_fix = ended.fix;
            self.set_status(LinkStatus {
                fix: last_fix,
                ..LinkStatus::new(LinkState::Down, last_why.clone(), None)
            });
            if self.pause(retry_delay(tries), generation) {
                tries = 0;
                last_why = None;
                last_fix = None;
            } else {
                tries += 1;
            }
        }
    }

    /// Run the child and serve the link over its pipes until it ends.
    /// The note goes into the `up` status when the link comes up.
    fn run_child(
        &self,
        mut command: Command,
        host: Option<&Host>,
        generation: u64,
        note: &mut Option<String>,
    ) -> Ended {
        let spawned = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let program = Path::new(command.get_program()).display().to_string();
                return Ended::early(format!("could not start {program}: {e}"));
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            stop(&mut child);
            return Ended::early("could not open the pipes to deck attach");
        };
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_done = keep_tail(stderr, Arc::clone(&tail));

        let child = Arc::new(Mutex::new(child));
        *lock(&self.child) = Some(Arc::clone(&child));
        // A restart that came before the child was stored could not stop it.
        if self.generation() != generation {
            let _ = lock(&child).kill();
        }
        // Stop the child when the hello takes too long, so the read below ends.
        let (hello_done, hello_wait) = mpsc::channel::<()>();
        let watched = Arc::clone(&child);
        let watchdog = thread::Builder::new()
            .name("deck-link-hello".into())
            .spawn(move || {
                if hello_wait.recv_timeout(HELLO_TIMEOUT) == Err(RecvTimeoutError::Timeout) {
                    // Killing an exited child fails harmlessly.
                    let _ = lock(&watched).kill();
                }
            });
        if watchdog.is_err() {
            *lock(&self.child) = None;
            stop(&mut lock(&child));
            return Ended::early("could not start a thread");
        }

        let mut reader = BufReader::new(stdout);
        let hello = self
            .handshake(&mut reader, Box::new(stdin))
            .map_err(|why| (why, None))
            .and_then(|(answer, writer)| match mismatch(&answer, host) {
                Some(err) => Err(err),
                None => Ok((answer, writer)),
            });
        drop(hello_done);
        let ended = match hello {
            Ok((answer, writer)) => Ended {
                was_up: true,
                why: self.pump(&mut reader, writer, &answer, up_detail(host, note.take())),
                fix: None,
            },
            Err((why, fix)) => Ended {
                fix,
                ..Ended::early(why)
            },
        };
        *lock(&self.child) = None;
        let code = finish(&child);
        // Give the stderr thread a moment to read the last words of the child.
        let _ = stderr_done.recv_timeout(Duration::from_millis(200));
        let tail: Vec<String> = std::mem::take(&mut *lock(&tail)).into();
        let last = tail.last().map(String::as_str).unwrap_or_default();
        let fix = match (host, code) {
            (Some(_), Some(127)) => Some(LinkFix::InstallDeck),
            _ => ended.fix,
        };
        let why = match (host, code) {
            (Some(host), Some(255)) => ssh::explain(host, &tail.join("\n")),
            (Some(_), Some(127)) => format!(
                "deck was not found on the host at the path in the settings. \
                 Install it from the setup (Host, Install deck): {last}"
            ),
            _ if last.is_empty() => ended.why,
            _ => format!("{}: {last}", ended.why),
        };
        Ended { why, fix, ..ended }
    }

    /// Send the hello and read its answer.
    fn handshake(
        &self,
        reader: &mut impl BufRead,
        mut writer: Writer,
    ) -> Result<(HelloAnswer, Writer), String> {
        let hello = Hello {
            proto: PROTO,
            version: VERSION.to_owned(),
            build: BUILD.to_owned(),
            client: ClientKind::Window,
            instance: self.instance.clone(),
            since: *lock(&self.last_seq),
            pane: None,
        };
        write_line(&mut writer, &ClientFrame::Hello(hello).to_line())
            .map_err(|e| format!("could not send the hello: {e}"))?;
        let answer = match read_frame(reader)? {
            Some(ServerFrame::Hello(answer)) => answer,
            Some(_) => return Err("deckd did not answer the hello".into()),
            None => return Err("the link closed before deckd answered the hello".into()),
        };
        if !answer.ok {
            let why = answer
                .why
                .as_deref()
                .map(|w| deck_proto::text::clean_line(w, MAX_DETAIL));
            return Err(why.unwrap_or_else(|| "deckd refused the hello".into()));
        }
        Ok((answer, writer))
    }

    /// The link is up: route answers to their callers and events to the sink
    /// until the stream ends. Returns why it ended.
    fn pump(
        &self,
        reader: &mut impl BufRead,
        writer: Writer,
        answer: &HelloAnswer,
        detail: Option<String>,
    ) -> String {
        *lock(&self.writer) = Some(writer);
        self.set_status(LinkStatus::new(LinkState::Up, detail, Some(answer.boot)));
        let why = loop {
            match read_frame(reader) {
                Ok(Some(ServerFrame::Answer(a))) => {
                    let waiting = lock(&self.pending).remove(&a.id);
                    if let Some(tx) = waiting {
                        // The caller may have given up already.
                        let _ = tx.send(a.outcome);
                    }
                }
                Ok(Some(ServerFrame::Event(frame))) => {
                    *lock(&self.last_seq) = Some(frame.seq);
                    self.sink.event(&frame);
                }
                Ok(Some(ServerFrame::Hello(_))) => break "deckd sent a second hello".to_owned(),
                Ok(None) => break "deckd closed the link".to_owned(),
                Err(e) => break e,
            }
        };
        // Dropping the writer closes the child's stdin. Dropping the senders
        // ends every call that still waits.
        *lock(&self.writer) = None;
        lock(&self.pending).clear();
        why
    }

    #[cfg(test)]
    fn serve(&self, reader: &mut impl BufRead, writer: Writer, host: Option<&Host>) -> String {
        match self.handshake(reader, writer) {
            Ok((answer, writer)) => match mismatch(&answer, host) {
                Some((why, _)) => why,
                None => self.pump(reader, writer, &answer, up_detail(host, None)),
            },
            Err(e) => e,
        }
    }
}

/// The `up` status detail: the host in remote mode, then the note.
fn up_detail(host: Option<&Host>, note: Option<String>) -> Option<String> {
    match (host, note) {
        (Some(host), Some(note)) => Some(format!("{host} over ssh. {note}")),
        (Some(host), None) => Some(format!("{host} over ssh")),
        (None, note) => note,
    }
}

fn retry_delay(tries: usize) -> Duration {
    Duration::from_secs(RETRY.get(tries).copied().unwrap_or(RETRY_MAX))
}

fn write_line(w: &mut Writer, line: &str) -> std::io::Result<()> {
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}

/// Read one line of at most [`MAX_LINE`] bytes. `Ok(None)` at the end of the stream.
fn read_limited(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<Option<()>, String> {
    buf.clear();
    let n = reader
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', buf)
        .map_err(|e| format!("could not read from deck attach: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > MAX_LINE {
        return Err("deckd sent a line longer than 1 MiB".into());
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(Some(()))
}

/// Read the next frame. A line that does not parse is skipped, so a newer
/// event kind cannot break the link. `Ok(None)` at the end of the stream.
fn read_frame(reader: &mut impl BufRead) -> Result<Option<ServerFrame>, String> {
    let mut buf = Vec::new();
    loop {
        if read_limited(reader, &mut buf)?.is_none() {
            return Ok(None);
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = std::str::from_utf8(&buf)
            .map_err(|_| "deckd sent a line that is not UTF-8".to_owned())?;
        match ServerFrame::parse(line) {
            Ok(frame) => return Ok(Some(frame)),
            // Neither the line nor the parse error is logged: both may hold pane text.
            Err(_) => eprintln!("cyberspace: skipped a line from deckd that did not parse"),
        }
    }
}

/// Keep the last non-empty lines that the child writes to stderr, cleaned,
/// to show why the link went down. The returned channel closes when
/// stderr ends.
fn keep_tail(
    stderr: impl Read + Send + 'static,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> mpsc::Receiver<()> {
    let (done, done_wait) = mpsc::channel::<()>();
    // If the thread cannot start, the channel closes at once and only the
    // stderr text is lost.
    let _ = thread::Builder::new()
        .name("deck-link-stderr".into())
        .spawn(move || {
            let _done = done;
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            while let Ok(Some(())) = read_limited(&mut reader, &mut buf) {
                let line = deck_proto::text::clean_line(&String::from_utf8_lossy(&buf), MAX_DETAIL);
                if !line.is_empty() {
                    let mut tail = lock(&tail);
                    if tail.len() == STDERR_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            }
        });
    done_wait
}

/// Let a child whose stream ended exit on its own for a moment, then stop
/// it. Returns its exit code when it exited on its own.
fn finish(child: &Shared) -> Option<i32> {
    let end = Instant::now() + EXIT_WAIT;
    loop {
        // The lock is not held while sleeping: a restart may want to kill.
        let exited = lock(child).try_wait();
        match exited {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < end => thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    stop(&mut lock(child));
    None
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// A fake deckd for tests of the app's work: it answers the hello, then
/// each command with `answer` (an error answer for `Err`), until the link
/// ends. The link is up once this returns.
#[cfg(test)]
pub(crate) fn fake_deckd(
    link: &Arc<Link>,
    answer: impl Fn(&deck_proto::Request) -> Result<Value, String> + Send + 'static,
) {
    use deck_proto::{Answer, ClientFrame, HelloAnswer, PROTO, VERSION};
    use std::os::unix::net::UnixStream;
    let (near, far) = UnixStream::pair().unwrap_or_else(|e| panic!("socket pair: {e}"));
    let client = Arc::clone(link);
    let reader_end = near
        .try_clone()
        .unwrap_or_else(|e| panic!("socket clone: {e}"));
    thread::spawn(move || {
        let mut reader = BufReader::new(reader_end);
        client.serve(&mut reader, Box::new(near), None)
    });
    thread::spawn(move || {
        let Ok(mut out) = far.try_clone() else { return };
        let mut reader = BufReader::new(far);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            let reply = match ClientFrame::parse(line.trim_end()) {
                Ok(ClientFrame::Hello(_)) => ServerFrame::Hello(HelloAnswer {
                    ok: true,
                    proto: PROTO,
                    version: VERSION.into(),
                    build: deck_proto::BUILD.into(),
                    boot: 1,
                    resumed: false,
                    why: None,
                }),
                Ok(ClientFrame::Command(c)) => ServerFrame::Answer(match answer(&c.req) {
                    Ok(value) => Answer::ok(c.id, &value),
                    Err(why) => Answer::err(c.id, why),
                }),
                Err(_) => return,
            };
            if writeln!(out, "{}", reply.to_line()).is_err() {
                return;
            }
            line.clear();
        }
    });
    let end = Instant::now() + Duration::from_secs(10);
    while link.status().state != LinkState::Up {
        assert!(Instant::now() < end, "the fake deckd never came up");
        thread::sleep(Duration::from_millis(10));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use deck_proto::{Answer, Event, NoticeLevel};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    enum Heard {
        Event(Box<EventFrame>),
        Link(LinkStatus),
    }

    struct TestSink(Mutex<mpsc::Sender<Heard>>);

    impl Sink for TestSink {
        fn event(&self, frame: &EventFrame) {
            let _ = lock(&self.0).send(Heard::Event(Box::new(frame.clone())));
        }
        fn link(&self, status: &LinkStatus) {
            let _ = lock(&self.0).send(Heard::Link(status.clone()));
        }
    }

    fn test_link() -> (Arc<Link>, Receiver<Heard>) {
        let (tx, rx) = mpsc::channel();
        (Link::new(Box::new(TestSink(Mutex::new(tx)))).unwrap(), rx)
    }

    fn wait_for_link(rx: &Receiver<Heard>, state: LinkState) -> LinkStatus {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Heard::Link(s)) if s.state == state => return s,
                Ok(_) => {}
                Err(e) => panic!("no {state:?} status: {e}"),
            }
        }
    }

    fn hello_answer(boot: u64) -> String {
        ServerFrame::Hello(HelloAnswer {
            ok: true,
            proto: PROTO,
            version: VERSION.into(),
            build: BUILD.into(),
            boot,
            resumed: false,
            why: None,
        })
        .to_line()
    }

    /// A fake deckd on the far end of a socket pair. It answers the hello,
    /// then hands each command line to `answer`.
    fn fake_server(
        link: &Arc<Link>,
        serve: impl FnOnce(&mut BufReader<UnixStream>, &mut UnixStream) + Send + 'static,
    ) -> (thread::JoinHandle<String>, thread::JoinHandle<Hello>) {
        let (near, far) = UnixStream::pair().unwrap();
        let link = Arc::clone(link);
        let client = thread::spawn(move || {
            let mut reader = BufReader::new(near.try_clone().unwrap());
            link.serve(&mut reader, Box::new(near), None)
        });
        let server = thread::spawn(move || {
            let mut out = far.try_clone().unwrap();
            let mut reader = BufReader::new(far);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let ClientFrame::Hello(hello) = ClientFrame::parse(line.trim_end()).unwrap() else {
                panic!("the first line was not a hello: {line}");
            };
            writeln!(out, "{}", hello_answer(5)).unwrap();
            serve(&mut reader, &mut out);
            hello
        });
        (client, server)
    }

    fn read_command(reader: &mut impl BufRead) -> DeckCommand {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        match ClientFrame::parse(line.trim_end()).unwrap() {
            ClientFrame::Command(c) => c,
            ClientFrame::Hello(_) => panic!("a second hello"),
        }
    }

    #[test]
    fn answers_reach_their_callers_even_out_of_order() {
        let (link, rx) = test_link();
        let (client, server) = fake_server(&link, |reader, out| {
            // Read two commands, then answer the second one first.
            let a = read_command(reader);
            let b = read_command(reader);
            assert_ne!(a.id, b.id, "each call gets its own id");
            for c in [&b, &a] {
                let value = match &c.req {
                    Request::PaneSeen { pane } => serde_json::json!({ "seen": pane }),
                    other => serde_json::json!({ "cmd": other.name() }),
                };
                writeln!(
                    out,
                    "{}",
                    ServerFrame::Answer(Answer::ok(c.id, &value)).to_line()
                )
                .unwrap();
            }
        });
        let up = wait_for_link(&rx, LinkState::Up);
        assert_eq!(up.boot, Some(5));

        let first = {
            let link = Arc::clone(&link);
            thread::spawn(move || link.call(Request::Ping))
        };
        // Make sure the ping is written first, so the server sees it first.
        thread::sleep(Duration::from_millis(100));
        let pane = deck_proto::PaneId::new(3);
        let second = link.call(Request::PaneSeen { pane });
        assert_eq!(second.unwrap(), serde_json::json!({ "seen": "p3" }));
        assert_eq!(
            first.join().unwrap().unwrap(),
            serde_json::json!({ "cmd": "ping" })
        );

        let hello = server.join().unwrap();
        assert_eq!(hello.client, ClientKind::Window);
        assert_eq!(hello.instance.len(), 32);
        assert_eq!(hello.since, None);
        // The server hung up: the link ends and reports why.
        assert_eq!(client.join().unwrap(), "deckd closed the link");
    }

    #[test]
    fn error_answers_become_errors_and_events_reach_the_sink() {
        let (link, rx) = test_link();
        let (client, server) = fake_server(&link, |reader, out| {
            let c = read_command(reader);
            let ev = EventFrame {
                event: Event::Notice {
                    level: NoticeLevel::Info,
                    text: "hi".into(),
                },
                seq: Seq(5, 9),
            };
            writeln!(out, "{}", ServerFrame::Event(ev).to_line()).unwrap();
            writeln!(
                out,
                "{}",
                ServerFrame::Answer(Answer::err(c.id, "no such pane")).to_line()
            )
            .unwrap();
        });
        wait_for_link(&rx, LinkState::Up);
        let err = link
            .call(Request::PaneClose {
                pane: deck_proto::PaneId::new(1),
            })
            .unwrap_err();
        assert_eq!(err, "no such pane");
        server.join().unwrap();
        client.join().unwrap();
        let heard: Vec<EventFrame> = rx
            .try_iter()
            .filter_map(|h| match h {
                Heard::Event(f) => Some(*f),
                Heard::Link(_) => None,
            })
            .collect();
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].seq, Seq(5, 9));
        // The next hello asks for what came after the last event.
        assert_eq!(*lock(&link.last_seq), Some(Seq(5, 9)));
    }

    #[test]
    fn a_silent_server_times_out_and_a_closed_link_ends_waiting_calls() {
        let (link, rx) = test_link();
        let (release, hold) = mpsc::channel::<()>();
        let (client, server) = fake_server(&link, move |reader, _out| {
            read_command(reader); // never answered: times out
            read_command(reader); // still waiting when the link closes
            let _ = hold.recv();
        });
        wait_for_link(&rx, LinkState::Up);
        let err = link
            .call_within(Request::Ping, Duration::from_millis(200))
            .unwrap_err();
        assert!(err.contains("did not answer"), "{err}");
        assert!(
            lock(&link.pending).is_empty(),
            "a timed-out call leaves nothing behind"
        );

        let waiting = {
            let link = Arc::clone(&link);
            thread::spawn(move || link.call(Request::Snapshot))
        };
        thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
        server.join().unwrap();
        client.join().unwrap();
        let err = waiting.join().unwrap().unwrap_err();
        assert!(err.contains("closed"), "{err}");
        // With no link, calls fail at once.
        assert!(
            link.call(Request::Ping)
                .unwrap_err()
                .contains("not connected")
        );
    }

    #[test]
    fn a_refused_hello_and_a_version_mismatch_are_reported() {
        let (link, _rx) = test_link();
        // A deckd from an older build of the same version: no build field.
        let stale =
            format!(r#"{{"hello":{{"ok":true,"proto":1,"version":"{VERSION}","boot":1}}}}"#);
        for (answer, want) in [
            (
                r#"{"hello":{"ok":false,"proto":1,"version":"x","boot":1,"why":"proto 2 wanted"}}"#,
                "proto 2 wanted",
            ),
            (
                r#"{"hello":{"ok":true,"proto":1,"version":"9.9.9","boot":1}}"#,
                "9.9.9",
            ),
            (stale.as_str(), "does not match"),
            (r#"{"id":1,"ok":null}"#, "did not answer the hello"),
        ] {
            let (near, far) = UnixStream::pair().unwrap();
            let mut out = far.try_clone().unwrap();
            writeln!(out, "{answer}").unwrap();
            let mut reader = BufReader::new(near.try_clone().unwrap());
            let why = link.serve(&mut reader, Box::new(near), None);
            assert!(why.contains(want), "{why}");
            drop(far);
        }
        assert_eq!(
            link.status().state,
            LinkState::Connecting,
            "the link never came up"
        );
        // In remote mode a mismatch says how to fix the host.
        let (near, far) = UnixStream::pair().unwrap();
        let mut out = far.try_clone().unwrap();
        writeln!(
            out,
            r#"{{"hello":{{"ok":true,"proto":1,"version":"9.9.9","boot":1}}}}"#
        )
        .unwrap();
        let mut reader = BufReader::new(near.try_clone().unwrap());
        let host = Host::parse("vps").unwrap();
        let why = link.serve(&mut reader, Box::new(near), Some(&host));
        assert!(
            why.contains("9.9.9 (protocol 1, build unknown) on the host"),
            "{why}"
        );
        assert!(why.contains("Update deck on the host"), "{why}");
        let answer: HelloAnswer =
            serde_json::from_str(r#"{"ok":true,"proto":1,"version":"9.9.9","boot":1}"#).unwrap();
        assert_eq!(
            mismatch(&answer, Some(&host)).and_then(|(_, fix)| fix),
            Some(LinkFix::InstallDeck),
            "the window can offer to update deck"
        );
        assert_eq!(mismatch(&answer, None).and_then(|(_, fix)| fix), None);
    }

    #[test]
    fn long_lines_end_the_link_and_bad_lines_are_skipped() {
        let mut input = Vec::new();
        input.extend_from_slice(b"not json\n\n");
        input.extend_from_slice(br#"{"id":4,"ok":true}"#);
        input.push(b'\n');
        input.extend(std::iter::repeat_n(b'x', MAX_LINE + 10));
        let mut reader = &input[..];
        match read_frame(&mut reader).unwrap() {
            Some(ServerFrame::Answer(a)) => assert_eq!(a.id, 4),
            other => panic!("{other:?}"),
        }
        assert!(read_frame(&mut reader).unwrap_err().contains("longer"));
    }

    #[test]
    fn retries_back_off_to_fifteen_seconds() {
        let secs: Vec<u64> = (0..7).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 15, 15, 15]);
    }

    /// The supervisor runs a fake `deck attach`, sees it exit, reconnects and
    /// asks for the events it missed.
    #[test]
    fn the_supervisor_reconnects_and_resumes_from_the_last_event() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("hellos.log");
        let count = tmp.path().join("count");
        let deck = tmp.path().join("deck");
        let script = format!(
            r#"#!/bin/sh
[ "$1" = attach ] || exit 2
n=$(cat '{count}' 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > '{count}'
IFS= read -r hello
printf '%s\n' "$hello" >> '{log}'
printf '%s\n' '{answer}'
printf '{{"event":"notice","payload":{{"level":"info","text":"try %s"}},"seq":[7,%s]}}\n' "$n" "$n"
IFS= read -r cmd
id=$(printf '%s' "$cmd" | sed 's/^{{"id":\([0-9]*\),.*/\1/')
printf '{{"id":%s,"ok":"try %s"}}\n' "$id" "$n"
echo "attach ended" >&2
"#,
            count = count.display(),
            log = log.display(),
            answer = hello_answer(7),
        );
        std::fs::write(&deck, script).unwrap();
        std::fs::set_permissions(&deck, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();

        let (link, rx) = test_link();
        let found = deck.clone();
        link.start(move || {
            Ok(Launch {
                command: {
                    let mut c = Command::new(&found);
                    c.arg("attach");
                    c
                },
                note: Some("a note".into()),
                host: None,
            })
        })
        .unwrap();

        let up = wait_for_link(&rx, LinkState::Up);
        assert_eq!(up.boot, Some(7));
        assert_eq!(up.detail.as_deref(), Some("a note"));
        assert_eq!(
            link.call(Request::Ping).unwrap(),
            serde_json::json!("try 1")
        );
        let down = wait_for_link(&rx, LinkState::Down);
        let detail = down.detail.unwrap_or_default();
        assert!(detail.contains("attach ended"), "{detail}");
        assert!(
            !detail.contains("a note"),
            "the note is shown once: {detail}"
        );

        let up = wait_for_link(&rx, LinkState::Up);
        assert_eq!(up.detail, None, "the note is shown once");
        assert_eq!(
            link.call(Request::Ping).unwrap(),
            serde_json::json!("try 2")
        );

        let hellos = std::fs::read_to_string(&log).unwrap();
        let hellos: Vec<Hello> = hellos
            .lines()
            .map(|l| match ClientFrame::parse(l).unwrap() {
                ClientFrame::Hello(h) => h,
                ClientFrame::Command(_) => panic!("not a hello: {l}"),
            })
            .collect();
        assert_eq!(hellos[0].since, None);
        assert_eq!(hellos[1].since, Some(Seq(7, 1)));
        assert_eq!(
            hellos[0].instance, hellos[1].instance,
            "one instance id for the whole run"
        );
    }

    #[test]
    fn a_missing_deck_keeps_the_link_down_with_the_reason() {
        let (link, rx) = test_link();
        link.start(|| Err("could not find the `deck` program".into()))
            .unwrap();
        let down = wait_for_link(&rx, LinkState::Down);
        assert_eq!(
            down.detail.as_deref(),
            Some("could not find the `deck` program")
        );
        assert!(
            link.call(Request::Ping)
                .unwrap_err()
                .contains("could not find")
        );
    }

    /// A fake `deck attach` that answers the hello with the boot number in
    /// its first argument, then waits for its input to end.
    fn waiting_deck(dir: &Path) -> std::path::PathBuf {
        let deck = dir.join("deck");
        std::fs::write(
            &deck,
            "#!/bin/sh\nIFS= read -r hello\nprintf '{\"hello\":{\"ok\":true,\"proto\":%s,\"version\":\"%s\",\"build\":\"%s\",\"boot\":%s}}\\n' \"$2\" \"$3\" \"$4\" \"$1\"\ncat >/dev/null\n",
        )
        .unwrap();
        std::fs::set_permissions(&deck, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        deck
    }

    #[test]
    fn a_restart_connects_again_at_once_with_a_fresh_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = waiting_deck(tmp.path());
        let (link, rx) = test_link();
        let tries = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&tries);
        link.start(move || {
            let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
            let mut command = Command::new(&deck);
            command.args([
                n.to_string(),
                PROTO.to_string(),
                VERSION.to_owned(),
                BUILD.to_owned(),
            ]);
            Ok(Launch {
                command,
                note: None,
                host: Some(Host::parse("me@vps").unwrap()),
            })
        })
        .unwrap();
        let up = wait_for_link(&rx, LinkState::Up);
        assert_eq!(up.boot, Some(1));
        assert_eq!(up.detail.as_deref(), Some("me@vps over ssh"));

        let asked = Instant::now();
        link.restart();
        let up = wait_for_link(&rx, LinkState::Up);
        assert_eq!(up.boot, Some(2), "the second launch was used");
        assert!(
            asked.elapsed() < Duration::from_millis(900),
            "no retry pause after a restart"
        );
        assert_eq!(tries.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn ssh_failures_name_the_host_and_the_fix() {
        let tmp = tempfile::tempdir().unwrap();
        for (code, stderr, want) in [
            (
                255,
                "me@vps: Permission denied (publickey).",
                "vps: me@vps: Permission denied (publickey). vps refused your key. Copy it there with `ssh-copy-id vps`",
            ),
            (
                127,
                "bash: line 1: .local/bin/deck: No such file or directory",
                "vps: deck was not found on the host",
            ),
        ] {
            let ssh = tmp.path().join(format!("ssh{code}"));
            std::fs::write(
                &ssh,
                format!("#!/bin/sh\necho '{stderr}' >&2\nexit {code}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
            let (link, rx) = test_link();
            link.start(move || {
                Ok(Launch {
                    command: Command::new(&ssh),
                    note: None,
                    host: Some(Host::parse("vps").unwrap()),
                })
            })
            .unwrap();
            let down = wait_for_link(&rx, LinkState::Down);
            let detail = down.detail.unwrap_or_default();
            assert!(detail.starts_with(want), "{detail}");
        }
    }
}
