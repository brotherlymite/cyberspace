//! The PATH of your login shell.
//!
//! An app started from the Finder gets only `/usr/bin:/bin:/usr/sbin:/sbin`,
//! so deckd and the agents it starts would not find `claude` and the rest.
//! Once per app start, off the UI thread, the app asks your login shell for
//! its PATH and hands the result to the programs it starts.
//!
//! The shell runs one fixed command with no data put into it. Next to the
//! shell pane command and the laptop terminal (your shell, started with
//! `-l` and nothing else), this is the only time the app runs a shell. The
//! PATH value is never logged.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Marks the PATH in the shell's output, so text that the shell's start
/// files print is skipped.
const MARK: &str = "__CYBERSPACE_PATH__";
/// The fixed command. Keep `MARK` in step.
const SCRIPT: &str = r#"printf '\n__CYBERSPACE_PATH__%s__CYBERSPACE_PATH__\n' "$PATH""#;
const TIMEOUT: Duration = Duration::from_secs(5);
/// More output than this is not read.
const MAX_OUTPUT: usize = 64 * 1024;
/// The longest PATH the app passes on, and the longest single entry.
const MAX_PATH: usize = 16 * 1024;
const MAX_ENTRY: usize = 1024;
/// Common install folders, added when the login shell gives no answer.
const FALLBACK: [&str; 3] = ["~/.local/bin", "/opt/homebrew/bin", "/usr/local/bin"];

pub const WARNING: &str = "Could not read the PATH of your login shell, \
    so some agents may not be found. Using the app's PATH and common install folders.";

pub struct LoginPath {
    pub path: OsString,
    /// Set when the login shell gave no answer and the fallback is in use.
    pub warning: Option<&'static str>,
}

static LOGIN_PATH: LazyLock<LoginPath> = LazyLock::new(LoginPath::load);

/// The PATH to give the programs the app starts. The first call asks the
/// shell and may take up to 5 s, so never call it on the UI thread.
pub fn get() -> &'static LoginPath {
    &LOGIN_PATH
}

impl LoginPath {
    fn load() -> Self {
        let current = std::env::var_os("PATH").unwrap_or_default();
        let current = current.to_string_lossy();
        match probe(shell().as_os_str(), TIMEOUT) {
            Ok(login) => Self {
                path: merge([login.as_str(), &current]),
                warning: None,
            },
            Err(e) => {
                eprintln!("cyberspace: could not read the PATH of your login shell: {e}");
                let home = std::env::var_os("HOME").map(PathBuf::from);
                Self {
                    path: fallback(&current, home.as_deref()),
                    warning: Some(WARNING),
                }
            }
        }
    }
}

/// The current PATH, then the [`FALLBACK`] folders that exist.
fn fallback(current: &str, home: Option<&Path>) -> OsString {
    let extra: Vec<String> = FALLBACK
        .iter()
        .filter_map(|dir| match dir.strip_prefix("~/") {
            Some(rest) => home.map(|h| h.join(rest)),
            None => Some(PathBuf::from(dir)),
        })
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| dir.to_str().map(str::to_owned))
        .collect();
    merge(std::iter::once(current).chain(extra.iter().map(String::as_str)))
}

/// Your login shell: `SHELL` when it names a program, else `/bin/zsh` (the
/// macOS default), else `/bin/sh`.
pub fn shell() -> PathBuf {
    pick_shell(std::env::var_os("SHELL"))
}

fn pick_shell(env: Option<OsString>) -> PathBuf {
    env.map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/bin/zsh")])
        .find(|p| {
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
        .name("login-path".into())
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
    fn a_background_program_holding_the_pipe_does_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let shell = fake_shell(
            tmp.path(),
            "sleep 30 &\nPATH=/x/bin\nexport PATH\n/bin/sh -c \"$4\"\nwait",
        );
        let start = std::time::Instant::now();
        assert_eq!(probe(&shell, TIMEOUT).unwrap(), "/x/bin");
        assert!(start.elapsed() < Duration::from_secs(3));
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
            "/Users/me/.local/bin:/opt/homebrew/bin:relative::.:/usr/bin:/bad\u{7}dir",
            "/usr/bin:/bin:/usr/sbin:/opt/homebrew/bin:",
        ]);
        assert_eq!(
            merged,
            OsString::from("/Users/me/.local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin")
        );
    }

    #[test]
    fn merge_caps_the_length() {
        let long: Vec<String> = (0..100)
            .map(|n| format!("/{}{n:03}", "d".repeat(200)))
            .collect();
        let merged = merge([long.join(":").as_str()]);
        let merged = merged.to_str().unwrap();
        assert!(merged.len() <= MAX_PATH, "{}", merged.len());
        assert!(merged.starts_with(&long[0]), "order is kept");
        assert!(merge([format!("/{}", "x".repeat(MAX_ENTRY)).as_str()]).is_empty());
    }

    #[test]
    fn the_fallback_adds_existing_install_folders_after_the_current_path() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin");
        std::fs::create_dir_all(&local).unwrap();
        let path = fallback("/usr/bin:/bin", Some(home.path()));
        let entries: Vec<String> = path
            .to_str()
            .unwrap()
            .split(':')
            .map(str::to_owned)
            .collect();
        assert_eq!(entries[..3], ["/usr/bin", "/bin", local.to_str().unwrap()]);

        let empty = tempfile::tempdir().unwrap();
        let path = fallback("/usr/bin", Some(empty.path()));
        assert!(
            !path.to_str().unwrap().contains(".local/bin"),
            "missing folders are left out"
        );
    }

    #[test]
    fn extract_needs_both_marks() {
        assert_eq!(
            extract(b"motd\n__CYBERSPACE_PATH__/a:/b__CYBERSPACE_PATH__\n"),
            Some("/a:/b".into())
        );
        assert_eq!(extract(b"motd\n__CYBERSPACE_PATH__/a:/b"), None);
        assert_eq!(extract(b"nothing"), None);
    }

    #[test]
    fn a_shell_that_is_not_a_program_is_passed_over() {
        let tmp = tempfile::tempdir().unwrap();
        let mine = PathBuf::from(fake_shell(tmp.path(), "exit 0"));
        assert_eq!(pick_shell(Some(mine.clone().into_os_string())), mine);
        let fallback = if Path::new("/bin/zsh").is_file() {
            "/bin/zsh"
        } else {
            "/bin/sh"
        };
        for bad in [
            None,
            Some(OsString::from("zsh")),
            Some(tmp.path().join("missing").into_os_string()),
            Some(tmp.path().as_os_str().to_owned()),
        ] {
            assert_eq!(pick_shell(bad), Path::new(fallback));
        }
    }
}
