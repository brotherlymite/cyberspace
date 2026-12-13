//! `deck attach`, `deck pane-attach` and `deck stop`.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use deck_proto::{BUILD, ClientFrame, ClientKind, Hello, MAX_LINE, PaneId, Request, ServerFrame};
use deck_runtime::{Tmux, TmuxPane};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::conn::Conn;
use crate::paths::{Paths, tmux_socket};

/// How long `deck attach` waits for a deckd it started.
const START_WAIT: Duration = Duration::from_secs(5);
/// How long `deck stop` waits for deckd to end.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long `deck attach` waits for a running deckd's hello answer.
const HELLO_WAIT: Duration = Duration::from_secs(2);
/// How long `deck pane-attach` waits for deckd to name the pane's tmux pane.
const TARGET_WAIT: Duration = Duration::from_secs(5);

/// Copy stdin to deckd's socket and the socket to stdout until either side
/// closes (SPEC 8.2). Starts `deck serve` when none runs.
pub fn attach() -> Result<(), String> {
    let paths = Paths::from_env()?;
    let stream = connect_or_start(&paths)?;
    // Before any line of the app: its first pane already goes there.
    use_app_server(&paths);
    let mut up = stream.try_clone().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut up);
        // No more input: let deckd see the end, then it closes its side.
        let _ = up.shutdown(std::net::Shutdown::Write);
    });
    let mut down = stream;
    let mut out = io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match down.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("deckd: {e}")),
        };
        // The reader went away: stop quietly.
        if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
            return Ok(());
        }
    }
}

/// The Mac app passes the number of its run in `DECK_LOCAL_APP`. macOS
/// gives a pane the app's folder access only while the app run that
/// started its tmux server lives, and deckd outlives the app. So this
/// attach, a child of the run, starts the run's own server and asks deckd
/// to start new panes there (SPEC 12). Panes of earlier runs stay where
/// they are. When any step fails, deckd keeps the server it has.
fn use_app_server(paths: &Paths) {
    let Some(run) = std::env::var("DECK_LOCAL_APP")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let Ok(tmux) = Tmux::for_generation(&tmux_socket(), Some(run)) else {
        return;
    };
    if tmux.ensure_server().is_err() {
        return;
    }
    let told = Conn::open(&paths.sock, ClientKind::Cli, Instant::now() + HELLO_WAIT)
        .and_then(|mut c| c.call(Request::TmuxServer { generation: run }));
    // A server nobody uses must not stay up while empty.
    if told.is_err() {
        let _ = tmux.exit_when_empty();
    }
}

fn connect_or_start(paths: &Paths) -> Result<UnixStream, String> {
    // A deckd started by another build speaks other wire types: replace it
    // with ours. Its panes keep running in tmux and the new deckd adopts them.
    if running_build(&paths.sock).is_some_and(|build| build != BUILD) {
        stop_serve(paths)?;
    }
    if let Ok(s) = UnixStream::connect(&paths.sock) {
        return Ok(s);
    }
    start_serve(paths)?;
    let end = Instant::now() + START_WAIT;
    loop {
        match UnixStream::connect(&paths.sock) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= end => {
                return Err(format!(
                    "deck serve did not start in {} s ({e}); see {}",
                    START_WAIT.as_secs(),
                    paths.logs.join("serve.log").display()
                ));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// Start `deck serve` on its own: its own process group, no terminal, and
/// none of our stdio, so a reader of our stdout sees its end when we exit.
fn start_serve(paths: &Paths) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the deck binary: {e}"))?;
    // Takes over an old home first, so the deckd below finds it in place.
    paths.create()?;
    Command::new(exe)
        .arg("serve")
        .current_dir(&paths.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start deck serve: {e}"))?;
    Ok(())
}

/// Mark the pane seen, then become `tmux attach` on the tmux pane deckd
/// started for it (SPEC 8.3, 13.8).
pub fn pane_attach(pane: &str) -> Result<(), String> {
    let pane = PaneId::try_from(pane).map_err(|e| e.to_string())?;
    let paths = Paths::from_env()?;
    let (generation, target) = deck_pane(&paths.client_sock(), &pane)?;
    let tmux = Tmux::for_generation(&tmux_socket(), generation).map_err(|e| e.to_string())?;
    let argv = tmux.attach_argv(target);
    let err = Command::new(&argv[0])
        .args(&argv[1..])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .exec();
    Err(format!("cannot run tmux: {err}"))
}

/// Mark the pane seen (best effort), and ask deckd which tmux pane it
/// started for it. Only deckd knows: a pane another program moved into the
/// session, or the session's current window, must not take its place.
fn deck_pane(sock: &Path, pane: &PaneId) -> Result<(Option<u64>, TmuxPane), String> {
    let mut c = Conn::open(sock, ClientKind::Cli, Instant::now() + TARGET_WAIT)
        .map_err(|e| format!("cannot ask deckd for the terminal of {pane}: {e}"))?;
    let _ = c.call(Request::PaneSeen { pane: pane.clone() });
    let target = c.call(Request::PaneTmux { pane: pane.clone() })?;
    let (generation, id): (Option<u64>, String) = serde_json::from_value(target)
        .map_err(|_| format!("deckd did not name the terminal of {pane}"))?;
    let target = TmuxPane::parse(&id)
        .ok_or_else(|| format!("deckd did not name the tmux pane of {pane}"))?;
    Ok((generation, target))
}

/// End the deck serve of this deck home: SIGTERM to the process that holds
/// `run/serve.lock`, then wait until the lock is free. Nothing to stop is
/// fine. Panes keep running in tmux, and the next deck serve adopts them.
pub fn stop() -> Result<(), String> {
    let paths = Paths::from_env()?;
    match stop_serve(&paths)? {
        Some(pid) => println!("stopped deck serve (pid {pid})"),
        None => println!("deck serve is not running"),
    }
    Ok(())
}

/// Stop the deck serve of this home; its pid, or None when none ran.
pub fn stop_serve(paths: &Paths) -> Result<Option<i32>, String> {
    let Some(pid) = serve_pid(paths)? else {
        return Ok(None);
    };
    if !is_deck_serve(pid) {
        return Err(format!(
            "pid {pid} in {} is not a deck serve; it was not stopped",
            paths.pid.display()
        ));
    }
    match kill(Pid::from_raw(pid), Signal::SIGTERM) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(e) => return Err(format!("cannot stop deck serve (pid {pid}): {e}")),
    }
    let end = Instant::now() + STOP_WAIT;
    loop {
        if serve_pid(paths)?.is_none() {
            return Ok(Some(pid));
        }
        if Instant::now() >= end {
            return Err(format!(
                "deck serve (pid {pid}) did not stop within {} s",
                STOP_WAIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The wire build of the deckd on `sock`, read from its hello answer, even
/// one that refuses us. Empty from a deckd older than the build field; None
/// when it does not answer in time.
fn running_build(sock: &Path) -> Option<String> {
    let stream = UnixStream::connect(sock).ok()?;
    stream.set_read_timeout(Some(HELLO_WAIT)).ok()?;
    stream.set_write_timeout(Some(HELLO_WAIT)).ok()?;
    let mut writer = stream.try_clone().ok()?;
    let hello = ClientFrame::Hello(Hello::new(ClientKind::Cli)).to_line();
    writer.write_all(format!("{hello}\n").as_bytes()).ok()?;
    let mut line = String::new();
    BufReader::new(stream.take(MAX_LINE as u64))
        .read_line(&mut line)
        .ok()?;
    match ServerFrame::parse(line.trim_end()).ok()? {
        ServerFrame::Hello(answer) => Some(answer.build),
        _ => None,
    }
}

/// The pid of the deck serve that holds the home's lock; None when the
/// lock is free. Only `deck serve` takes that lock, and it writes its pid
/// right after.
fn serve_pid(paths: &Paths) -> Result<Option<i32>, String> {
    let file = match OpenOptions::new().read(true).open(&paths.lock) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open {}: {e}", paths.lock.display())),
    };
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        // Free: nobody serves. The lock goes again when `_free` drops.
        Ok(_free) => Ok(None),
        Err((_, Errno::EWOULDBLOCK)) => {
            let text = fs::read_to_string(&paths.pid).unwrap_or_default();
            text.trim()
                .parse::<i32>()
                .ok()
                .filter(|p| *p > 0)
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "a deck serve holds {} but {} has no pid yet; try again",
                        paths.lock.display(),
                        paths.pid.display()
                    )
                })
        }
        Err((_, e)) => Err(format!("cannot check {}: {e}", paths.lock.display())),
    }
}

/// The process runs `deck serve`: its program is named `deck…` and its
/// last argument is `serve`. A stale pid file must not stop another program.
fn is_deck_serve(pid: i32) -> bool {
    let deck = |program: &str| {
        Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("deck"))
    };
    if cfg!(target_os = "linux") {
        let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        let args: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        args.len() >= 2 && args.last().is_some_and(|a| a == "serve") && deck(&args[0])
    } else {
        // No /proc: `ps` prints the arguments joined by spaces.
        let Ok(out) = Command::new("ps")
            .args(["-o", "args=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        text.trim().strip_suffix(" serve").is_some_and(deck)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use deck_proto::{HelloAnswer, PROTO, VERSION};

    use super::*;

    /// A deckd stand-in that answers one hello with `answer` (a raw line).
    fn fake_deckd(dir: &Path, answer: String) -> std::path::PathBuf {
        let sock = dir.join("deck.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert!(line.starts_with(r#"{"hello":"#), "{line}");
            (&stream)
                .write_all(format!("{answer}\n").as_bytes())
                .unwrap();
        });
        sock
    }

    fn answer(build: &str, ok: bool) -> String {
        ServerFrame::Hello(HelloAnswer {
            ok,
            proto: PROTO,
            version: VERSION.into(),
            build: build.into(),
            boot: 1,
            resumed: false,
            why: None,
        })
        .to_line()
    }

    #[test]
    fn the_running_build_is_read_from_the_hello_even_when_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        for d in [&a, &b, &c] {
            fs::create_dir(d).unwrap();
        }
        assert_eq!(
            running_build(&fake_deckd(&a, answer(BUILD, true))).as_deref(),
            Some(BUILD)
        );
        assert_eq!(
            running_build(&fake_deckd(&b, answer("0123", false))).as_deref(),
            Some("0123")
        );
        // A deckd from before the build field: its answer has none, so it reads as empty.
        let old = r#"{"hello":{"ok":true,"proto":1,"version":"0.1.0","boot":7}}"#.to_owned();
        assert_eq!(running_build(&fake_deckd(&c, old)).as_deref(), Some(""));
        assert_eq!(running_build(&tmp.path().join("none.sock")), None);
    }
}
