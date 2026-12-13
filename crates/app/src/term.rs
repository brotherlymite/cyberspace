//! Live terminals (SPEC 8.3). Each one runs `deck pane-attach <pane>` in a
//! local PTY, or in remote mode `ssh -tt host deck pane-attach <pane>`;
//! xterm.js in the window draws the bytes. ssh passes `TERM` and the size
//! changes of the PTY on to the host. A host terminal of the setup runs a
//! few ssh commands one after another as one terminal, so you can answer
//! sudo in it. A laptop terminal runs your login shell itself: no pane,
//! no tmux, so it ends with the app (the window starts a new one in its
//! place at the next start).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use deck_proto::PaneId;
use portable_pty::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system,
};
use serde::Serialize;

use crate::lock;

/// The arguments of `deck` for one terminal: `pane-attach <pane>`.
pub fn attach_args(pane: &PaneId) -> [&str; 2] {
    ["pane-attach", pane.as_str()]
}

/// The arguments of your shell in a laptop terminal: a login shell, which
/// reads your profile like a new terminal window does.
pub const LOGIN_SHELL_ARGS: [&str; 1] = ["-l"];

/// At most this many terminals are open at once: enough for a crowded Wall.
/// Remote ones share ssh connections, 8 to each (`ssh::Slots`).
pub const MAX_TERMS: usize = 64;
/// The largest single write from the window.
pub const MAX_WRITE: usize = 1 << 20;
/// Output is sent in pieces of at most this size...
const BATCH_BYTES: usize = 64 * 1024;
/// ...or after this long, whichever comes first.
const BATCH_WAIT: Duration = Duration::from_millis(8);
const READ_CHUNK: usize = 16 * 1024;
/// How often a terminal looks whether its program has exited.
const REAP_EVERY: Duration = Duration::from_millis(50);

/// One program run of a terminal: the arguments after the program, and
/// the command line shown before it starts (none for a pane attach).
pub struct Step {
    pub args: Vec<OsString>,
    pub shown: Option<String>,
}

type Program = Box<dyn Child + Send + Sync>;
type Killer = Box<dyn ChildKiller + Send + Sync>;

/// A message on a terminal's channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TermMsg {
    Data { b64: String },
    Exit { code: Option<i32> },
}

/// Where a terminal's output goes: a Tauri channel in the app, an mpsc
/// channel in tests. `send` returns false once nobody listens.
pub trait Output: Send + 'static {
    fn send(&self, msg: TermMsg) -> bool;
}

/// What the writer thread of a terminal gets.
enum In {
    /// Bytes typed in the window.
    Bytes(Vec<u8>),
    /// The PTY of the next program: typed bytes go there from now on.
    Writer(Box<dyn Write + Send>),
}

struct Term {
    input: mpsc::Sender<In>,
    /// The PTY of the program that runs now.
    master: Box<dyn MasterPty + Send>,
    /// Signals the program that runs now; `None` once it is reaped.
    killer: Option<Killer>,
    /// The size the window asked for last, for the PTY of a next program.
    size: PtySize,
}

/// One program started in a PTY of its own. Every program gets a new PTY:
/// macOS takes a PTY away from all who hold it once the program that
/// leads its session exits.
struct Started {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Program,
    /// Ends once the program, and all it started, let go of the PTY.
    reading: JoinHandle<()>,
}

/// What every program of one terminal starts with.
struct Launcher {
    program: PathBuf,
    path: OsString,
}

impl Launcher {
    /// Show the step's command line on `screen`, then start the step in a
    /// new PTY whose output goes to `screen` too.
    fn start(
        &self,
        step: &Step,
        size: PtySize,
        screen: &mpsc::Sender<Vec<u8>>,
    ) -> Result<Started, String> {
        if let Some(shown) = &step.shown {
            // A window that stopped listening is noticed by the output thread.
            let _ = screen.send(format!("$ {shown}\r\n").into_bytes());
        }
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| format!("could not open a terminal: {e}"))?;
        let mut cmd = CommandBuilder::new(&self.program);
        cmd.args(&step.args);
        cmd.env("TERM", "xterm-256color");
        cmd.env("PATH", &self.path);
        if let Some(home) = std::env::var_os("HOME") {
            cmd.cwd(home);
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("could not start {}: {e}", self.program.display()))?;
        // Only the child keeps the terminal side open, so reads end when it exits.
        drop(pair.slave);
        let streams = pair
            .master
            .try_clone_reader()
            .and_then(|reader| Ok((reader, pair.master.take_writer()?)))
            .map_err(|e| format!("could not open a terminal: {e}"))
            .and_then(|(reader, writer)| {
                let reading = spawn_reader(reader, screen.clone())
                    .map_err(|e| format!("could not start a thread: {e}"))?;
                Ok((writer, reading))
            });
        match streams {
            Ok((writer, reading)) => Ok(Started {
                master: pair.master,
                writer,
                child,
                reading,
            }),
            Err(why) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(why)
            }
        }
    }
}

#[derive(Default)]
pub struct Terminals {
    next_id: AtomicU32,
    open: Mutex<HashMap<u32, Term>>,
}

impl Terminals {
    /// Start `program` with `args` in a new PTY, with `path` as its PATH:
    /// `deck pane-attach <pane>`, or ssh running it on the host. Returns
    /// the terminal id.
    pub fn open<S: AsRef<OsStr>>(
        self: &Arc<Self>,
        program: &Path,
        args: &[S],
        path: &OsStr,
        cols: u16,
        rows: u16,
        out: impl Output,
    ) -> Result<u32, String> {
        let step = Step {
            args: args.iter().map(|a| a.as_ref().to_os_string()).collect(),
            shown: None,
        };
        self.open_steps(program, vec![step], path, cols, rows, out)
    }

    /// Run `program` once for each step, one after another as one terminal,
    /// with `path` as its PATH. A step starts only when the one before it
    /// exited 0; the exit message carries the code of the last step run.
    /// Returns the terminal id.
    pub fn open_steps(
        self: &Arc<Self>,
        program: &Path,
        steps: Vec<Step>,
        path: &OsStr,
        cols: u16,
        rows: u16,
        out: impl Output,
    ) -> Result<u32, String> {
        if lock(&self.open).len() >= MAX_TERMS {
            return Err(too_many());
        }
        let mut steps = steps.into_iter();
        let first = steps
            .next()
            .ok_or_else(|| "a terminal needs a program to run".to_owned())?;
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let launcher = Launcher {
            program: program.to_path_buf(),
            path: path.to_os_string(),
        };
        let (screen, chunks) = mpsc::channel::<Vec<u8>>();
        let Started {
            master,
            writer,
            mut child,
            reading,
        } = launcher.start(&first, size, &screen)?;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (input, input_wait) = mpsc::channel::<In>();
        {
            let mut open = lock(&self.open);
            if open.len() >= MAX_TERMS {
                drop(open);
                let _ = child.kill();
                let _ = child.wait();
                return Err(too_many());
            }
            open.insert(
                id,
                Term {
                    input,
                    master,
                    killer: Some(child.clone_killer()),
                    size,
                },
            );
        }

        let started = spawn_writer(writer, input_wait).and_then(|()| {
            let (ended, exit_code) = mpsc::channel();
            let terms = Arc::clone(self);
            thread::Builder::new()
                .name(format!("term-{id}-run"))
                .spawn(move || {
                    let code = terms.run(id, child, reading, steps, &launcher, &screen);
                    // The output ends once the last reader lets go too.
                    drop(screen);
                    let _ = ended.send(code);
                })?;
            let terms = Arc::clone(self);
            thread::Builder::new()
                .name(format!("term-{id}-out"))
                .spawn(move || {
                    forward(&chunks, &out, || terms.close(id));
                    terms.forget(id);
                    let code = exit_code.recv().ok().flatten();
                    out.send(TermMsg::Exit { code });
                })
        });
        if let Err(e) = started {
            let _ = self.close(id);
            return Err(format!("could not start a thread: {e}"));
        }
        Ok(id)
    }

    /// Wait for each program to end, and start the next step once the one
    /// before exited 0 and the terminal is still open. Returns the exit
    /// code of the last program run; `None` when a signal ended it or a
    /// step could not start.
    fn run(
        &self,
        id: u32,
        mut child: Program,
        mut reading: JoinHandle<()>,
        mut rest: impl Iterator<Item = Step>,
        launcher: &Launcher,
        screen: &mpsc::Sender<Vec<u8>>,
    ) -> Option<i32> {
        loop {
            let code = self.reap(id, &mut child);
            // All its output is on the screen before the next command line.
            let _ = reading.join();
            let next = rest.next().filter(|_| code == Some(0));
            let size = lock(&self.open).get(&id).map(|t| t.size);
            let (Some(step), Some(size)) = (next, size) else {
                return code;
            };
            let started = match launcher.start(&step, size, screen) {
                Ok(started) => started,
                Err(why) => {
                    let _ = screen.send(format!("{why}\r\n").into_bytes());
                    return None;
                }
            };
            child = started.child;
            reading = started.reading;
            let mut open = lock(&self.open);
            let Some(term) = open.get_mut(&id) else {
                // The terminal was closed while the step started.
                drop(open);
                let _ = child.kill();
                let _ = child.wait();
                return None;
            };
            term.master = started.master;
            term.killer = Some(child.clone_killer());
            // The writer thread runs as long as the terminal is open.
            let _ = term.input.send(In::Writer(started.writer));
        }
    }

    /// Wait for `child` to exit and return its code, `None` after a signal.
    /// It is reaped under the map lock, where its killer goes too, so a
    /// close never signals a process id that was reused. `try_wait` does
    /// not block, so the lock is held only for a moment.
    fn reap(&self, id: u32, child: &mut Program) -> Option<i32> {
        loop {
            let mut open = lock(&self.open);
            let polled = child.try_wait();
            if !matches!(polled, Ok(None)) {
                if let Some(term) = open.get_mut(&id) {
                    term.killer = None;
                }
                return polled.ok().flatten().as_ref().and_then(exit_code);
            }
            drop(open);
            thread::sleep(REAP_EVERY);
        }
    }

    /// Bytes typed in the window.
    pub fn write(&self, id: u32, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.len() > MAX_WRITE {
            return Err("the input is larger than 1 MiB".into());
        }
        let input = lock(&self.open).get(&id).map(|t| t.input.clone());
        let input = input.ok_or_else(|| no_such(id))?;
        input
            .send(In::Bytes(bytes))
            .map_err(|_| "the terminal has ended".to_owned())
    }

    pub fn resize(&self, id: u32, cols: u16, rows: u16) -> Result<(), String> {
        let mut open = lock(&self.open);
        let term = open.get_mut(&id).ok_or_else(|| no_such(id))?;
        term.size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        term.master
            .resize(term.size)
            .map_err(|e| format!("could not resize the terminal: {e}"))
    }

    /// Stop the terminal's process. The pane itself keeps running in tmux.
    pub fn close(&self, id: u32) -> Result<(), String> {
        // Signal while the map is locked: a program is reaped under the
        // same lock, so its process id cannot have been reused yet.
        let mut open = lock(&self.open);
        let mut term = open.remove(&id).ok_or_else(|| no_such(id))?;
        if let Some(killer) = term.killer.as_mut() {
            let _ = killer.kill();
        }
        drop(open);
        drop(term);
        Ok(())
    }

    /// Stop every terminal. Used when the page loads again: the terminals
    /// of the old page have nobody to draw them.
    pub fn close_all(&self) {
        let mut open = lock(&self.open);
        for killer in open.values_mut().filter_map(|t| t.killer.as_mut()) {
            let _ = killer.kill();
        }
        open.clear();
    }

    fn forget(&self, id: u32) {
        let term = lock(&self.open).remove(&id);
        drop(term);
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        lock(&self.open).len()
    }
}

/// A program's exit code; `None` when a signal ended it.
fn exit_code(status: &ExitStatus) -> Option<i32> {
    if status.signal().is_some() {
        None
    } else {
        i32::try_from(status.exit_code()).ok()
    }
}

fn too_many() -> String {
    format!("at most {MAX_TERMS} terminals can be open at once; hide or close a tile first")
}

fn no_such(id: u32) -> String {
    format!("no terminal {id}")
}

fn spawn_writer(
    mut writer: Box<dyn Write + Send>,
    input: mpsc::Receiver<In>,
) -> std::io::Result<()> {
    thread::Builder::new()
        .name("term-in".into())
        .spawn(move || {
            for msg in input {
                match msg {
                    In::Writer(next) => writer = next,
                    // A program that has ended takes no input; the next may.
                    In::Bytes(bytes) => {
                        let _ = writer.write_all(&bytes).and_then(|()| writer.flush());
                    }
                }
            }
        })?;
    Ok(())
}

fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    chunks: mpsc::Sender<Vec<u8>>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("term-read".into())
        .spawn(move || {
            let mut buf = vec![0u8; READ_CHUNK];
            // A read error is how the PTY reports that the child is gone on Linux.
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || chunks.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        })
}

/// Send output in batches of up to [`BATCH_BYTES`], waiting at most
/// [`BATCH_WAIT`] for more after the first bytes. Calls `gone` when the
/// window stops listening. Returns when the output ends.
fn forward(
    chunks: &mpsc::Receiver<Vec<u8>>,
    out: &impl Output,
    gone: impl FnOnce() -> Result<(), String>,
) {
    while let Ok(mut batch) = chunks.recv() {
        let deadline = Instant::now() + BATCH_WAIT;
        let mut ended = false;
        while batch.len() < BATCH_BYTES {
            let left = deadline.saturating_duration_since(Instant::now());
            match chunks.recv_timeout(left) {
                Ok(more) => batch.extend_from_slice(&more),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    ended = true;
                    break;
                }
            }
        }
        for piece in batch.chunks(BATCH_BYTES) {
            if !out.send(TermMsg::Data {
                b64: BASE64.encode(piece),
            }) {
                let _ = gone();
                // Drain until the reader sees the end.
                for _ in chunks.iter() {}
                return;
            }
        }
        if ended {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct TestOut(Mutex<mpsc::Sender<TermMsg>>);

    impl Output for TestOut {
        fn send(&self, msg: TermMsg) -> bool {
            lock(&self.0).send(msg).is_ok()
        }
    }

    const TEST_PATH: &str = "/usr/bin:/bin";

    fn fake_deck(dir: &Path, body: &str) -> std::path::PathBuf {
        let p = dir.join("deck");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    /// Collect output until the exit message.
    fn collect(rx: &mpsc::Receiver<TermMsg>) -> (Vec<u8>, Option<i32>) {
        let mut bytes = Vec::new();
        loop {
            match rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the terminal never ended")
            {
                TermMsg::Data { b64 } => bytes.extend(BASE64.decode(b64).unwrap()),
                TermMsg::Exit { code } => return (bytes, code),
            }
        }
    }

    #[test]
    fn a_terminal_runs_pane_attach_and_reports_its_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = fake_deck(
            tmp.path(),
            r#"echo "args=$1 $2 term=$TERM path=$PATH size=$(stty size)"; exit 3"#,
        );
        let terms = Arc::new(Terminals::default());
        let (tx, rx) = mpsc::channel();
        let id = terms
            .open(
                &deck,
                &attach_args(&PaneId::new(12)),
                OsStr::new(TEST_PATH),
                100,
                30,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        assert!(id > 0);
        let (bytes, code) = collect(&rx);
        let text = String::from_utf8_lossy(&bytes);
        let want = format!("args=pane-attach p12 term=xterm-256color path={TEST_PATH} size=30 100");
        assert!(text.contains(&want), "{text}");
        assert_eq!(code, Some(3));
        assert_eq!(terms.count(), 0, "an ended terminal frees its slot");
        assert!(terms.write(id, b"x".to_vec()).is_err());
    }

    #[test]
    fn input_reaches_the_program_and_close_stops_it() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = fake_deck(
            tmp.path(),
            r#"stty -echo; read line; echo "got:$line"; sleep 30"#,
        );
        let terms = Arc::new(Terminals::default());
        let (tx, rx) = mpsc::channel();
        let id = terms
            .open(
                &deck,
                &attach_args(&PaneId::new(1)),
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        terms.resize(id, 120, 40).unwrap();
        // Give the shell a moment to turn echo off.
        thread::sleep(Duration::from_millis(300));
        terms.write(id, b"hello\r".to_vec()).unwrap();

        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&seen).contains("got:hello") {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left).expect("no echo from the program") {
                TermMsg::Data { b64 } => seen.extend(BASE64.decode(b64).unwrap()),
                TermMsg::Exit { code } => panic!("exited early with {code:?}"),
            }
        }
        terms.close(id).unwrap();
        assert_eq!(terms.count(), 0);
        let (_, code) = collect(&rx);
        assert_eq!(code, None, "a stopped terminal has no exit code");
        assert!(terms.close(id).is_err(), "closing twice is an error");
    }

    #[test]
    fn a_direct_login_shell_can_list_a_nested_project_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("Desktop/misc/projects");
        std::fs::create_dir_all(projects.join("local-repo")).unwrap();
        let terms = Arc::new(Terminals::default());
        let (tx, rx) = mpsc::channel();
        let id = terms
            .open(
                Path::new("/bin/sh"),
                &LOGIN_SHELL_ARGS,
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        let cd = deck_proto::text::shell_join(&["cd", projects.to_str().unwrap()]).unwrap();
        terms
            .write(id, format!("{cd} && /bin/ls -1; exit $?\r").into_bytes())
            .unwrap();
        let (out, code) = collect(&rx);
        let text = String::from_utf8_lossy(&out);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.lines().any(|line| line == "local-repo"), "{text}");
    }

    #[test]
    fn a_laptop_terminal_runs_a_login_shell_in_the_home_folder() {
        let terms = Arc::new(Terminals::default());
        let (tx, rx) = mpsc::channel();
        let id = terms
            .open(
                Path::new("/bin/sh"),
                &LOGIN_SHELL_ARGS,
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        // The answer is worked out by the shell, so it is not the echo of
        // the typed line.
        terms
            .write(id, b"echo \"at:$(pwd -P) sum:$((6 * 7))\"\r".to_vec())
            .unwrap();
        let home = std::fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap();
        let answer = format!("at:{} sum:42", home.display());
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&seen).contains(&answer) {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left).expect("no answer from the shell") {
                TermMsg::Data { b64 } => seen.extend(BASE64.decode(b64).unwrap()),
                TermMsg::Exit { code } => panic!("exited early with {code:?}"),
            }
        }
        let text = String::from_utf8_lossy(&seen);
        assert!(text.contains("echo \"at:"), "the typed line shows: {text}");
        terms.close(id).unwrap();
        let (_, code) = collect(&rx);
        assert_eq!(code, None, "a closed terminal has no exit code");
        assert_eq!(terms.count(), 0);
    }

    fn step(args: &[&str], shown: &str) -> Step {
        Step {
            args: args.iter().map(OsString::from).collect(),
            shown: Some(shown.to_owned()),
        }
    }

    #[test]
    fn steps_run_in_turn_and_a_failed_one_ends_the_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let program = fake_deck(tmp.path(), r#"echo "ran $1"; exit "$2""#);
        let terms = Arc::new(Terminals::default());
        let (tx, rx) = mpsc::channel();
        let steps = vec![
            step(&["one", "0"], "first step"),
            step(&["two", "4"], "second step"),
            step(&["three", "0"], "third step"),
        ];
        terms
            .open_steps(
                &program,
                steps,
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        let (bytes, code) = collect(&rx);
        let text = String::from_utf8_lossy(&bytes);
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("no {needle:?} in {text:?}"))
        };
        assert!(at("$ first step") < at("ran one"), "{text}");
        assert!(at("ran one") < at("$ second step"), "{text}");
        assert!(at("$ second step") < at("ran two"), "{text}");
        assert!(!text.contains("third"), "{text}");
        assert_eq!(code, Some(4), "the code of the step that failed");
        assert_eq!(terms.count(), 0);
    }

    #[test]
    fn a_terminal_closed_during_a_step_starts_no_more_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let program = fake_deck(
            tmp.path(),
            r#"if [ "$1" = wait ]; then echo ready; sleep 30; fi; echo "ran $1""#,
        );
        let terms = Arc::new(Terminals::default());
        let (tx, rx) = mpsc::channel();
        let id = terms
            .open_steps(
                &program,
                vec![step(&["wait"], "waiting"), step(&["next"], "next step")],
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&seen).contains("ready") {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left).expect("the first step never ran") {
                TermMsg::Data { b64 } => seen.extend(BASE64.decode(b64).unwrap()),
                TermMsg::Exit { code } => panic!("exited early with {code:?}"),
            }
        }
        terms.close(id).unwrap();
        let (rest, code) = collect(&rx);
        seen.extend(rest);
        let text = String::from_utf8_lossy(&seen);
        assert_eq!(code, None, "a stopped terminal has no exit code");
        assert!(!text.contains("next"), "{text}");
    }

    #[test]
    fn opening_past_the_limit_is_refused_until_one_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = fake_deck(tmp.path(), "sleep 30");
        let terms = Arc::new(Terminals::default());
        let mut ids = Vec::new();
        for n in 1..=MAX_TERMS as u64 {
            let (tx, _rx) = mpsc::channel();
            ids.push(
                terms
                    .open(
                        &deck,
                        &attach_args(&PaneId::new(n)),
                        OsStr::new(TEST_PATH),
                        80,
                        24,
                        TestOut(Mutex::new(tx)),
                    )
                    .unwrap(),
            );
        }
        let (tx, _rx) = mpsc::channel();
        let err = terms
            .open(
                &deck,
                &attach_args(&PaneId::new(99)),
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap_err();
        assert!(err.contains("at most 64 terminals"), "{err}");
        terms.close(ids[0]).unwrap();
        let (tx, _rx) = mpsc::channel();
        let id = terms
            .open(
                &deck,
                &attach_args(&PaneId::new(99)),
                OsStr::new(TEST_PATH),
                80,
                24,
                TestOut(Mutex::new(tx)),
            )
            .unwrap();
        terms.close_all();
        assert_eq!(terms.count(), 0);
        assert!(terms.write(id, b"x".to_vec()).is_err());
        assert!(terms.close(ids[1]).is_err());
    }

    #[test]
    fn output_is_batched_and_split_at_64_kib() {
        let (tx, rx) = mpsc::channel();
        let (chunks_tx, chunks) = mpsc::channel();
        for _ in 0..10 {
            chunks_tx.send(vec![b'a'; READ_CHUNK]).unwrap(); // 160 KiB in all
        }
        drop(chunks_tx);
        forward(&chunks, &TestOut(Mutex::new(tx)), || Ok(()));
        let sizes: Vec<usize> = rx
            .try_iter()
            .map(|m| match m {
                TermMsg::Data { b64 } => BASE64.decode(b64).unwrap().len(),
                TermMsg::Exit { .. } => panic!("forward never sends the exit"),
            })
            .collect();
        assert_eq!(
            sizes,
            [BATCH_BYTES, BATCH_BYTES, 10 * READ_CHUNK - 2 * BATCH_BYTES]
        );
    }

    #[test]
    fn messages_have_the_documented_shape() {
        let data = serde_json::to_value(TermMsg::Data { b64: "aGk=".into() }).unwrap();
        assert_eq!(data, serde_json::json!({ "type": "data", "b64": "aGk=" }));
        let exit = serde_json::to_value(TermMsg::Exit { code: None }).unwrap();
        assert_eq!(exit, serde_json::json!({ "type": "exit", "code": null }));
    }
}
