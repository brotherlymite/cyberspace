//! The one way this crate runs git.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{ChildStdout, Command, ExitStatus, Stdio};
use std::thread;

use deck_proto::text::clean_line;

use crate::GitError;

/// Global options on every call. Hooks are off for every deck-run git
/// command: a hook file could have been changed by an agent through sync.
/// The deck runs no diff or log, so it needs no diff options; `--no-pager`
/// is on for every call anyway.
const SAFE_ARGS: [&str; 8] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "safe.bareRepository=explicit",
    "-c",
    "core.hooksPath=/dev/null",
    "--no-optional-locks",
    "--no-pager",
];

const SAFE_ENV: [(&str, &str); 3] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("LC_ALL", "C"),
];

/// Inherited variables that would point git at another repo, index or
/// config than the one named with `-C`. A git hook that runs the deck's
/// tests, for one, has `GIT_DIR` and `GIT_INDEX_FILE` set.
const CLEARED_ENV: [&str; 11] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_EXTERNAL_DIFF",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Longest piece of git's error text kept in an error.
const MAX_DETAIL: usize = 400;

/// Most of git's error output kept from a streamed call.
const MAX_STDERR: u64 = 64 * 1024;

/// One git call: `git -C <dir> <safe options> <sub> <args>`.
pub(crate) struct GitCmd {
    cmd: Command,
    sub: &'static str,
    input: Option<Vec<u8>>,
}

pub(crate) struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    pub fn failure(&self, sub: &'static str) -> GitError {
        let mut detail = clean_line(&String::from_utf8_lossy(&self.stderr), MAX_DETAIL);
        if detail.is_empty() {
            detail = match self.status.code() {
                Some(code) => format!("exit code {code}"),
                None => "stopped by a signal".to_owned(),
            };
        }
        GitError::Failed { cmd: sub, detail }
    }
}

impl GitCmd {
    pub fn new(dir: &Path, sub: &'static str) -> Self {
        Self::with_config(dir, &[], sub)
    }

    /// Like `new`, with extra `-c key=value` settings for this call.
    pub fn with_config(dir: &Path, config: &[&str], sub: &'static str) -> Self {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(SAFE_ARGS);
        for setting in config {
            cmd.arg("-c").arg(setting);
        }
        cmd.arg(sub);
        for name in CLEARED_ENV {
            cmd.env_remove(name);
        }
        cmd.envs(SAFE_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self {
            cmd,
            sub,
            input: None,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.cmd.arg(arg);
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd.args(args);
        self
    }

    pub fn env(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        self.cmd.env(key, value);
        self
    }

    /// Bytes to write to git's standard input.
    pub fn input(mut self, data: Vec<u8>) -> Self {
        self.cmd.stdin(Stdio::piped());
        self.input = Some(data);
        self
    }

    /// Runs git and returns its output whatever the exit code.
    pub fn output(mut self) -> Result<Output, GitError> {
        let mut child = self.cmd.spawn().map_err(GitError::Spawn)?;
        let stdin = child.stdin.take();
        let input = self.input.take();
        let out = thread::scope(|s| {
            if let (Some(mut pipe), Some(data)) = (stdin, input) {
                // A write error means git exited early; its exit code says why.
                s.spawn(move || {
                    let _ = pipe.write_all(&data);
                });
            }
            child.wait_with_output()
        })
        .map_err(GitError::Spawn)?;
        Ok(Output {
            status: out.status,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    /// Runs git and returns its standard output; a non-zero exit is an error.
    pub fn run(self) -> Result<Vec<u8>, GitError> {
        let sub = self.sub;
        let out = self.output()?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(out.failure(sub))
        }
    }

    /// Like `run`, for output that is one line of text.
    pub fn line(self) -> Result<String, GitError> {
        let sub = self.sub;
        first_line(&self.run()?).ok_or(GitError::Output(sub))
    }

    /// Runs git and hands its standard output to `read` while git writes
    /// it, so a large output is never held in memory. A non-zero exit is an
    /// error, and git's own error wins over the reader's. When `read`
    /// fails, git is stopped.
    pub fn stream<T>(
        mut self,
        read: impl FnOnce(&mut ChildStdout) -> Result<T, GitError>,
    ) -> Result<T, GitError> {
        let sub = self.sub;
        let mut child = self.cmd.spawn().map_err(GitError::Spawn)?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GitError::Output(sub));
        };
        thread::scope(|s| {
            let errors = s.spawn(move || {
                let mut kept = Vec::new();
                let _ = (&mut stderr).take(MAX_STDERR).read_to_end(&mut kept);
                // Keep the pipe empty so git never blocks on it.
                let _ = io::copy(&mut stderr, &mut io::sink());
                kept
            });
            let result = read(&mut stdout);
            if result.is_ok() {
                // The rest, like tar padding, so git never dies on a closed pipe.
                let _ = io::copy(&mut stdout, &mut io::sink());
            } else {
                let _ = child.kill();
            }
            drop(stdout);
            let status = child.wait().map_err(GitError::Spawn)?;
            let stderr = errors.join().unwrap_or_default();
            // A git that ended with an exit code (not stopped by the kill
            // above) failed on its own; its message says more.
            if !status.success() && (result.is_ok() || status.code().is_some()) {
                let out = Output {
                    status,
                    stdout: Vec::new(),
                    stderr,
                };
                return Err(out.failure(sub));
            }
            result
        })
    }
}

/// The first line of git's output, when it is UTF-8 and not empty.
pub(crate) fn first_line(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    let line = text.lines().next()?.trim_end();
    (!line.is_empty()).then(|| line.to_owned())
}
