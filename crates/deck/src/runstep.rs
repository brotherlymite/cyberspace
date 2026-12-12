//! `deck run-step`: what the pane of a headless step runs (SPEC 15.2, 15.4).
//!
//! It runs the harness with stdin at `/dev/null`, copies its stdout to the
//! terminal (so you can watch it in the pane) and to a log that deckd reads
//! when the pane ends, passes on Ctrl-C and stop signals, and exits with
//! the harness's exit code.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// The log stops growing at this size; the terminal still gets everything.
pub const MAX_LOG: u64 = 32 << 20;
/// deckd puts this in the harness's arguments instead of the prompt, and
/// `--prompt-file` holds the prompt. tmux cannot pass a long prompt to a
/// new pane (its messages are small), so the prompt travels as a file.
pub const PROMPT_MARKER: &str = "{{deck:prompt-file}}";
/// After a stop signal, the harness gets this long before it is killed.
const KILL_AFTER: Duration = Duration::from_secs(5);
/// The exit code when the harness cannot be started, as a shell uses.
const CANNOT_RUN: u8 = 127;
/// The longest prompt file read.
const MAX_PROMPT_FILE: u64 = 1 << 20;

/// Run `argv` and return the exit code to end with: the harness's own, or
/// 128 plus the signal that ended it.
pub fn run(log: &Path, prompt_file: Option<&Path>, argv: &[String]) -> u8 {
    let argv = match prompt_file.map(read_prompt).transpose() {
        Ok(Some(prompt)) => argv
            .iter()
            .map(|a| a.replace(PROMPT_MARKER, &prompt))
            .collect(),
        Ok(None) => argv.to_vec(),
        Err(e) => {
            eprintln!("deck run-step: {e}");
            return CANNOT_RUN;
        }
    };
    match run_child(log, &argv) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("deck run-step: {e}");
            CANNOT_RUN
        }
    }
}

fn read_prompt(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_PROMPT_FILE).read_to_string(&mut text))
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(text)
}

fn run_child(log: &Path, argv: &[String]) -> Result<u8, String> {
    let (program, args) = argv.split_first().ok_or("no program to run")?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(log)
        .map_err(|e| format!("cannot open {}: {e}", log.display()))?;
    // Caught before the harness starts, so a stop that comes early is held
    // for it instead of ending us and leaving the harness behind.
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])
        .map_err(|e| format!("cannot catch signals: {e}"))?;
    let handle = signals.handle();
    // The harness gets a process group of its own, so Ctrl-C in the pane
    // reaches it once, through us, and a stop reaches its children too.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let group = Pid::from_raw(i32::try_from(child.id()).map_err(|e| e.to_string())?);
    let done = Arc::new(AtomicBool::new(false));
    let forward_done = done.clone();
    let forwarder = thread::spawn(move || {
        for sig in signals.forever() {
            if forward_done.load(Ordering::SeqCst) {
                break;
            }
            if sig == SIGINT {
                let _ = killpg(group, Signal::SIGINT);
                continue;
            }
            let _ = killpg(group, Signal::SIGTERM);
            let done = forward_done.clone();
            thread::spawn(move || {
                thread::sleep(KILL_AFTER);
                if !done.load(Ordering::SeqCst) {
                    let _ = killpg(group, Signal::SIGKILL);
                }
            });
        }
    });

    if let Some(mut out) = child.stdout.take() {
        copy(&mut out, &mut file);
    }
    let status = child.wait().map_err(|e| e.to_string());
    done.store(true, Ordering::SeqCst);
    handle.close();
    let _ = forwarder.join();
    let status = status?;
    let code = match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(sig)) => 128 + sig,
        (None, None) => 1,
    };
    Ok(u8::try_from(code).unwrap_or(1))
}

/// Copy the harness's stdout to ours and to the log, until it closes. The
/// log keeps the first [`MAX_LOG`] bytes. A terminal that went away does
/// not stop the copy, so the harness never blocks on a full pipe.
fn copy(from: &mut impl Read, log: &mut impl Write) {
    let mut stdout = io::stdout().lock();
    let mut terminal = true;
    let mut logged: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let chunk = &buf[..n];
        if terminal
            && stdout
                .write_all(chunk)
                .and_then(|()| stdout.flush())
                .is_err()
        {
            terminal = false;
        }
        if logged < MAX_LOG {
            let take = usize::try_from(MAX_LOG - logged).map_or(n, |left| left.min(n));
            if log.write_all(&chunk[..take]).is_err() {
                logged = MAX_LOG;
            } else {
                logged += take as u64;
            }
        }
    }
    let _ = log.flush();
}
