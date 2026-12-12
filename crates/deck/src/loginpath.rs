//! The PATH of your login shell, for deckd and `deck doctor`.
//!
//! A deckd started by `ssh host deck attach` or by a systemd unit gets a
//! bare PATH, so it would not find harnesses and tools installed under
//! `~/.local/bin`, `~/.bun/bin` and the like. Once per start, your login
//! shell prints its PATH; the result goes before the process's own PATH.
//! When the shell gives no answer, the process's PATH is used as it is.
//!
//! The shell runs one fixed command with no data put into it (the same one
//! the app runs). The PATH value is never logged.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Marks the PATH in the shell's output, so text that the shell's start
/// files print is skipped.
const MARK: &str = "__CYBERSPACE_PATH__";
/// The fixed command. Keep `MARK` in step.
const SCRIPT: &str = r#"printf '\n__CYBERSPACE_PATH__%s__CYBERSPACE_PATH__\n' "$PATH""#;
const TIMEOUT: Duration = Duration::from_secs(5);
/// Asking the shell again sooner than this gives the last answer.
const REFRESH_GAP: Duration = Duration::from_secs(10);
/// More output than this is not read.
const MAX_OUTPUT: usize = 64 * 1024;
/// The longest PATH passed on, and the longest single entry.
const MAX_PATH: usize = 16 * 1024;
const MAX_ENTRY: usize = 1024;

type Answer = Result<OsString, String>;

/// The login PATH, read on a thread of its own from the start of deckd,
/// and read again when a program is not found on it (you may have
/// installed it since deckd started).
pub struct LoginPath {
    first: LazyLock<Answer, Box<dyn FnOnce() -> Answer + Send>>,
    /// The last answer of [`LoginPath::refresh`], and when it came.
    fresh: Mutex<Option<(Answer, Instant)>>,
}

impl LoginPath {
    /// Start reading the PATH now; [`LoginPath::get`] waits for it.
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("login-path".into())
            .spawn(move || {
                let _ = tx.send(read());
            });
        let wait: Box<dyn FnOnce() -> Answer + Send> = match started {
            Ok(_) => Box::new(move || {
                rx.recv()
                    .unwrap_or_else(|_| Err("the PATH reader stopped".into()))
            }),
            Err(e) => Box::new(move || Err(format!("could not start a thread: {e}"))),
        };
        Self {
            first: LazyLock::new(wait),
            fresh: Mutex::new(None),
        }
    }

    /// The login shell's PATH, then the process's: the latest answer. Waits
    /// for the shell the first time, at most a few seconds.
    pub fn get(&self) -> Answer {
        let fresh = self.fresh.lock().unwrap_or_else(PoisonError::into_inner);
        match &*fresh {
            Some((answer, _)) => answer.clone(),
            None => self.first.clone(),
        }
    }

    /// Ask the login shell again, unless it was asked in the last few
    /// seconds. Blocks for as long as the shell takes to start.
    pub fn refresh(&self) -> Answer {
        let mut fresh = self.fresh.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((answer, at)) = &*fresh {
            if at.elapsed() < REFRESH_GAP {
                return answer.clone();
            }
        }
        let answer = read();
        *fresh = Some((answer.clone(), Instant::now()));
        answer
    }

    /// Ask the login shell again now, however fresh the last answer is:
    /// an install just ended and may have changed your profile.
    pub fn renew(&self) -> Answer {
        let answer = read();
        *self.fresh.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((answer.clone(), Instant::now()));
        answer
    }
}

/// Ask the login shell now: its PATH, then the process's.
pub fn read() -> Answer {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let login = probe(&shell(), TIMEOUT)?;
    Ok(merge([login.as_str(), &current.to_string_lossy()]))
}

/// Your shell from `SHELL`, or `/bin/sh` when that is not set to a program.
fn shell() -> OsString {
    std::env::var_os("SHELL")
        .filter(|s| {
            let p = Path::new(s);
            p.is_absolute()
                && std::fs::metadata(p)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| "/bin/sh".into())
}

/// Run `<shell> -i -l -c <SCRIPT>` and return the PATH it prints.
fn probe(shell: &OsStr, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(shell)
        .args(["-i", "-l", "-c", SCRIPT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", Path::new(shell).display()))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("no output pipe".into());
    };
    let (tx, rx) = mpsc::channel();
    // The reader stops at the second mark: a program that the start files
    // leave running in the background may keep the pipe open.
    let reader = thread::Builder::new()
        .name("login-path-read".into())
        .spawn(move || {
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            let found = loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break extract(&out),
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
                if let Some(path) = extract(&out) {
                    break Some(path);
                }
                if out.len() > MAX_OUTPUT {
                    break None;
                }
            };
            let _ = tx.send(found);
        });
    let result = match reader {
        Ok(_) => match rx.recv_timeout(timeout) {
            Ok(Some(path)) => Ok(path),
            Ok(None) => Err("the shell did not print its PATH".to_owned()),
            Err(_) => Err(format!(
                "the shell did not answer within {} s",
                timeout.as_secs()
            )),
        },
        Err(e) => Err(format!("could not start a thread: {e}")),
    };
    // The shell has done its part, or failed: stop it if it still runs.
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// The text between the two marks, once both have arrived.
fn extract(out: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(out);
    let start = text.find(MARK)? + MARK.len();
    let len = text[start..].find(MARK)?;
    Some(text[start..start + len].to_owned())
}

/// Join PATH lists in order. Only absolute entries without control
/// characters are kept, each once, so an empty entry or `.` (the current
/// folder) never gets in. Stops before the result passes [`MAX_PATH`].
fn merge<'a>(lists: impl IntoIterator<Item = &'a str>) -> OsString {
    let mut seen: Vec<&str> = Vec::new();
    let mut len = 0usize;
    for list in lists {
        for entry in list.split(':') {
            let ok = entry.starts_with('/')
                && entry.len() <= MAX_ENTRY
                && !entry.chars().any(char::is_control);
            if !ok || seen.contains(&entry) {
                continue;
            }
            let add = entry.len() + usize::from(!seen.is_empty());
            if len + add > MAX_PATH {
                return seen.join(":").into();
            }
            len += add;
            seen.push(entry);
        }
    }
    seen.join(":").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_shell(dir: &Path, body: &str) -> OsString {
        let p = dir.join("shell");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p.into_os_string()
    }

    #[test]
    fn the_path_is_read_past_start_file_noise() {
        let tmp = tempfile::tempdir().unwrap();
        // Like a real login shell: start files print text and set PATH, then
        // the command runs. "$4" is the command after -i -l -c.
        let shell = fake_shell(
            tmp.path(),
            "echo 'Welcome!'\nPATH=/opt/tools/bin:/usr/bin\nexport PATH\n/bin/sh -c \"$4\"\necho bye",
        );
        assert_eq!(probe(&shell, TIMEOUT).unwrap(), "/opt/tools/bin:/usr/bin");
    }

    #[test]
    fn a_shell_that_hangs_or_prints_nothing_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let shell = fake_shell(tmp.path(), "sleep 30");
        let err = probe(&shell, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("did not answer"), "{err}");
        let shell = fake_shell(tmp.path(), "echo hello");
        assert!(
            probe(&shell, TIMEOUT)
                .unwrap_err()
                .contains("did not print")
        );
        assert!(probe(OsStr::new("/nonexistent/shell"), TIMEOUT).is_err());
    }

    #[test]
    fn merge_keeps_order_and_only_absolute_entries() {
        let merged = merge([
            "/home/me/.local/bin:/usr/local/bin:relative::.:/usr/bin:/bad\u{7}dir",
            "/usr/bin:/bin:/usr/local/bin:",
        ]);
        assert_eq!(
            merged,
            OsString::from("/home/me/.local/bin:/usr/local/bin:/usr/bin:/bin")
        );
        let long: Vec<String> = (0..100)
            .map(|n| format!("/{}{n:03}", "d".repeat(200)))
            .collect();
        let merged = merge([long.join(":").as_str()]);
        assert!(merged.len() <= MAX_PATH);
    }
}
