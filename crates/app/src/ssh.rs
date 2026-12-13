//! Every ssh call the app makes goes through here (SPEC 8.1): one argv
//! builder with the deck's fixed options, the checks on the host and the
//! paths, a runner with a time limit, and plain reasons for ssh's common
//! failures (SPEC 19, step 2).

use std::fs::{DirBuilder, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::text::{clean_line, shell_join};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::work::Stop;

/// How often a feeding ssh call looks whether it should stop.
const STOP_CHECK: Duration = Duration::from_millis(100);

/// Options in front of `ControlPath`. Options on the command line win over
/// your ssh config, so these always hold.
const OPTIONS_BEFORE: [&str; 7] = [
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "ForwardAgent=no",
    "ForwardX11=no",
    // No call made here forwards a port. A port forward (SPEC 8.5) asks the
    // shared connection with `ssh -O forward` instead.
    "ClearAllForwardings=yes",
    // The host may not add or drop its own keys in known_hosts.
    "UpdateHostKeys=no",
    "ControlMaster=auto",
];
const OPTIONS_AFTER: [&str; 3] = [
    "ControlPersist=10m",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=3",
];
/// Output past this is dropped.
const MAX_OUTPUT: usize = 64 * 1024;
/// The longest line kept from ssh's stderr for a message.
const MAX_REASON: usize = 300;
/// The deck's root folder on the host when its program lives elsewhere:
/// `~/cyberspace`, from your home there.
pub const DEFAULT_ROOT: &str = "cyberspace";
/// The deck path on the host when the settings name none: the program in
/// the root folder.
pub const DEFAULT_DECK: &str = "cyberspace/bin/deck";
/// Where the deck went before it had a root folder. A saved setting may
/// still name it; installing the deck moves it to [`DEFAULT_DECK`].
pub const LEGACY_DECK: &str = ".local/bin/deck";

/// An ssh destination from the settings: a `Host` alias from your ssh
/// config, or `user@host[:port]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    raw: String,
    /// What ssh gets after `--`: the alias, the name or `user@name`.
    dest: String,
    port: Option<u16>,
}

impl Host {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let bad = |why: &str| format!("bad host {:?}: {why}", clean_line(raw, 80));
        if raw.is_empty() || raw.len() > 255 {
            return Err(bad("it must have 1 to 255 characters"));
        }
        if raw.starts_with('-') {
            return Err(bad("it may not start with -"));
        }
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad("it may not hold spaces or control characters"));
        }
        let (user, rest) = match raw.split_once('@') {
            Some((user, rest)) => (Some(user), rest),
            None => (None, raw),
        };
        if let Some(user) = user {
            if !is_name(user) {
                return Err(bad("the user name may hold letters, digits and . _ -"));
            }
        }
        let (name, port) = match rest.rsplit_once(':') {
            Some((name, port)) => (name, Some(parse_port(port).ok_or_else(|| bad("bad port"))?)),
            None => (rest, None),
        };
        if !is_name(name) {
            return Err(bad(
                "the host name may hold letters, digits and . _ - (for IPv6, add a Host entry to your ssh config)",
            ));
        }
        let dest = match user {
            Some(user) => format!("{user}@{name}"),
            None => name.to_owned(),
        };
        Ok(Self {
            raw: raw.to_owned(),
            dest,
            port,
        })
    }

    /// What ssh connects to: the alias, the name or `user@name`.
    pub fn dest(&self) -> &str {
        &self.dest
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// The words for `ssh` or `ssh-copy-id` in a message: `-p 2222 me@vps`.
    fn words(&self) -> String {
        match self.port {
            Some(port) => format!("-p {port} {}", self.dest),
            None => self.dest.clone(),
        }
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.raw)
    }
}

/// A user or host name that can never look like an option.
fn is_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['-', '.'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|p| *p > 0)
}

/// The `deck` program on the host. A relative path starts in the folder
/// ssh runs commands in: your home there. An absolute path is allowed too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePath(String);

impl RemotePath {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let parts = raw.strip_prefix('/').unwrap_or(raw).split('/');
        let ok = !raw.is_empty()
            && raw.len() <= 512
            && raw.contains('/')
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b))
            && parts
                .into_iter()
                .all(|p| !p.is_empty() && p != "." && p != ".." && !p.starts_with('-'));
        if ok {
            Ok(Self(raw.to_owned()))
        } else {
            Err(format!(
                "bad deck path {:?}: write it like {DEFAULT_DECK}, with letters, digits \
                 and . _ + - /, a folder, no .. and no part that starts with -",
                clean_line(raw, 80)
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_absolute(&self) -> bool {
        self.0.starts_with('/')
    }

    /// The folder that holds the program.
    pub fn parent(&self) -> &str {
        match self.0.rsplit_once('/') {
            Some(("", _)) => "/",
            Some((dir, _)) => dir,
            None => ".",
        }
    }

    /// The root folder the program names: `<…>/cyberspace` for a program in
    /// `<…>/cyberspace/bin`, which the install marks so `deck` takes it as
    /// its root. Other paths name none, and `deck` uses `~/cyberspace`; the
    /// app never marks a folder it did not name, such as `~/.local`.
    pub fn root(&self) -> Option<&str> {
        let (root, bin) = self.parent().rsplit_once('/')?;
        let name = root.rsplit('/').next();
        (bin == "bin" && name == Some(DEFAULT_ROOT)).then_some(root)
    }

    /// The deck's root folder on the host: [`Self::root`], else `~/cyberspace`.
    pub fn root_or_default(&self) -> &str {
        self.root().unwrap_or(DEFAULT_ROOT)
    }
}

impl Default for RemotePath {
    fn default() -> Self {
        Self(DEFAULT_DECK.to_owned())
    }
}

/// Where one host is reached.
#[derive(Debug, Clone)]
pub struct Target {
    pub host: Host,
    /// Passed as `-F`: an ssh config file read instead of `~/.ssh/config`.
    pub config: Option<PathBuf>,
    /// The folder of the shared-connection sockets, from [`control_dir`].
    pub control: PathBuf,
    /// The shared connection used: 0 for the link and the host commands,
    /// 1 and up for terminals, from a [`Lease`].
    slot: usize,
}

/// Remote terminals on one shared connection at most. sshd allows 10
/// sessions on a connection by default (`MaxSessions`); past that, ssh
/// gives up the shared connection and logs in again for each terminal.
pub const TERMS_PER_SLOT: usize = 8;

/// The shared connections of remote terminals: how many terminals use each
/// one, from slot 1 on.
#[derive(Debug, Default)]
pub struct Slots {
    live: Mutex<Vec<usize>>,
}

impl Slots {
    /// A place for one more terminal: the lowest slot with room.
    pub fn take(self: &Arc<Self>) -> Lease {
        let mut live = crate::lock(&self.live);
        let index = live
            .iter()
            .position(|&n| n < TERMS_PER_SLOT)
            .unwrap_or(live.len());
        match live.get_mut(index) {
            Some(n) => *n += 1,
            None => live.push(1),
        }
        Lease {
            slots: Arc::clone(self),
            index,
        }
    }
}

/// One terminal's place on a shared connection. Dropping it frees the place.
#[derive(Debug)]
pub struct Lease {
    slots: Arc<Slots>,
    index: usize,
}

impl Lease {
    pub fn slot(&self) -> usize {
        self.index + 1
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(n) = crate::lock(&self.slots.live).get_mut(self.index) {
            *n = n.saturating_sub(1);
        }
    }
}

/// Whether the remote command gets a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tty {
    /// `-T`: a byte stream, for the link and the host commands.
    No,
    /// `-tt`: a terminal, for `pane-attach` in a local PTY.
    Force,
}

impl Target {
    /// A host on the shared connection of the link and the host commands.
    pub fn new(host: Host, config: Option<PathBuf>, control: PathBuf) -> Self {
        Self {
            host,
            config,
            control,
            slot: 0,
        }
    }

    /// The same host on the shared connection a terminal's lease names.
    pub fn in_slot(&self, lease: &Lease) -> Self {
        Self {
            slot: lease.slot(),
            ..self.clone()
        }
    }

    /// ssh's arguments for one remote command, without the program. `remote`
    /// is an argv; it reaches ssh as one string from `shell_join`, after
    /// `--` and the destination, so nothing after the options is read as one.
    pub fn argv<S: AsRef<str>>(&self, tty: Tty, remote: &[S]) -> Result<Vec<String>, String> {
        let control = self
            .control
            .to_str()
            .filter(|s| {
                s.starts_with('/')
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._+-/@".contains(&b))
            })
            .ok_or_else(|| {
                format!(
                    "ssh cannot keep its shared connection in {}: the path must be absolute, \
                     with letters, digits and . _ + - / @ only",
                    self.control.display()
                )
            })?;
        let command = shell_join(remote).map_err(|e| format!("bad remote command: {e}"))?;
        let mut args = Vec::with_capacity(2 * (OPTIONS_BEFORE.len() + OPTIONS_AFTER.len()) + 10);
        for option in OPTIONS_BEFORE {
            args.extend(["-o".to_owned(), option.to_owned()]);
        }
        let path = match self.slot {
            0 => format!("ControlPath={control}/%C"),
            slot => format!("ControlPath={control}/%C-{slot}"),
        };
        args.extend(["-o".to_owned(), path]);
        for option in OPTIONS_AFTER {
            args.extend(["-o".to_owned(), option.to_owned()]);
        }
        if let Some(config) = &self.config {
            let config = config
                .to_str()
                .filter(|_| config.is_absolute())
                .ok_or_else(|| format!("bad ssh config path {}", config.display()))?;
            args.extend(["-F".to_owned(), config.to_owned()]);
        }
        if let Some(port) = self.host.port {
            args.extend(["-p".to_owned(), port.to_string()]);
        }
        args.push(
            match tty {
                Tty::No => "-T",
                Tty::Force => "-tt",
            }
            .to_owned(),
        );
        args.push("--".to_owned());
        args.push(self.host.dest.clone());
        args.push(command);
        Ok(args)
    }

    /// The `ssh` command for one remote command, with the login PATH, so a
    /// `ProxyCommand` in your ssh config finds its program.
    pub fn command<S: AsRef<str>>(&self, tty: Tty, remote: &[S]) -> Result<Command, String> {
        let mut command = Command::new(program());
        command
            .args(self.argv(tty, remote)?)
            .env("PATH", &crate::loginpath::get().path);
        Ok(command)
    }
}

/// The `ssh` program: the first one on the login PATH, else `/usr/bin/ssh`.
pub fn program() -> PathBuf {
    std::env::split_paths(&crate::loginpath::get().path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("ssh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/usr/bin/ssh"))
}

/// The deck's home on the laptop: `DECK_HOME` when set, else `~/.cyberspace`.
pub fn deck_home(home: &Path) -> PathBuf {
    match std::env::var_os("DECK_HOME") {
        Some(h) if Path::new(&h).is_absolute() => PathBuf::from(h),
        _ => home.join(".cyberspace"),
    }
}

/// `<deck home>/ssh`, mode 0700: whoever can open a control socket has your
/// logged-in session on the host.
pub fn control_dir(deck_home: &Path) -> Result<PathBuf, String> {
    let dir = deck_home.join("ssh");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .and_then(|()| std::fs::set_permissions(&dir, Permissions::from_mode(0o700)))
        .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Why ssh itself failed (it exits with 255), with the fix. `stderr` is
/// what ssh wrote; its last line is ssh's own reason.
pub fn explain(host: &Host, stderr: &str) -> String {
    let last = stderr
        .lines()
        .map(|l| clean_line(l, MAX_REASON))
        .rfind(|l| !l.is_empty());
    let Some(last) = last else {
        return format!("ssh could not reach {host} and gave no reason");
    };
    let has = |needle: &str| stderr.contains(needle);
    let words = host.words();
    let fix = if has("REMOTE HOST IDENTIFICATION HAS CHANGED") || has("has changed and you have") {
        format!(
            "The host key of {host} has changed. Find out why before you trust it, \
             then fix its line in your known_hosts file"
        )
    } else if has("Host key verification failed") || has("host key is known") {
        format!(
            "Connect once in a terminal with `ssh {words}`, check the host key fingerprint \
             yourself, and accept it"
        )
    } else if has("Permission denied") {
        format!(
            "{host} refused your key. Copy it there with `ssh-copy-id {words}`, \
             or add it to your ssh-agent"
        )
    } else if has("Could not resolve hostname") {
        "Check the name, or add a Host entry for it to ~/.ssh/config".to_owned()
    } else if has("Connection refused") {
        format!("Check that sshd runs on {host} and that the port is right")
    } else if has("timed out") {
        format!("{host} did not answer: check the address, the port and your network")
    } else if has("No route to host") || has("Network is unreachable") {
        "Check your network connection".to_owned()
    } else {
        return format!("ssh to {host} failed: {last}");
    };
    format!("{}. {fix}.", last.trim_end_matches('.'))
}

/// What a finished ssh call left.
#[derive(Debug)]
pub struct Ran {
    /// `None` when a signal ended ssh.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// What ssh reads on stdin.
pub enum Input<'a> {
    Nothing,
    /// A few bytes, written by a helper thread.
    Bytes(Vec<u8>),
    /// A whole file, read by ssh itself.
    File(&'a Path),
}

/// Run one ssh call to its end, or stop it after `limit`. Without
/// `keep_stdout` its stdout goes to `/dev/null`.
pub fn run(
    mut command: Command,
    input: Input<'_>,
    keep_stdout: bool,
    limit: Duration,
) -> Result<Ran, String> {
    let stdin = match &input {
        Input::Nothing => Stdio::null(),
        Input::Bytes(_) => Stdio::piped(),
        Input::File(path) => Stdio::from(
            File::open(path).map_err(|e| format!("could not read {}: {e}", path.display()))?,
        ),
    };
    let stdout = if keep_stdout {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = command
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start ssh: {e}"))?;
    if let (Input::Bytes(bytes), Some(mut pipe)) = (input, child.stdin.take()) {
        // A failed write shows up in ssh's exit code and stderr.
        let _ = thread::Builder::new()
            .name("ssh-stdin".into())
            .spawn(move || pipe.write_all(&bytes));
    }
    let out = child.stdout.take().map(read_all);
    let err = child.stderr.take().map(read_all);
    let status = wait_limited(&mut child, limit)?;
    Ok(Ran {
        code: status.code(),
        stdout: collect(out),
        stderr: collect(err),
    })
}

/// Run one ssh call whose stdout goes into `out`, such as a file being
/// written, to its end, or stop it after `limit`. Nothing is read on stdin,
/// and `Ran::stdout` stays empty. ssh is stopped once more than `max_bytes`
/// came, and the answer is `None`: `out` then holds a cut copy.
pub fn run_into(
    mut command: Command,
    mut out: File,
    limit: Duration,
    max_bytes: u64,
) -> Result<Option<Ran>, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start ssh: {e}"))?;
    let err = child.stderr.take().map(read_all);
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("could not read ssh's output".into());
    };
    let over = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&over);
    let copier = thread::spawn(move || {
        let copied = std::io::copy(&mut stdout.take(max_bytes.saturating_add(1)), &mut out)?;
        if copied > max_bytes {
            seen.store(true, Ordering::SeqCst);
        }
        Ok::<(), std::io::Error>(())
    });
    let status = wait_until(&mut child, limit, || over.load(Ordering::SeqCst))?;
    let copied = copier
        .join()
        .map_err(|_| "the copy of ssh's output failed".to_owned())?;
    if over.load(Ordering::SeqCst) {
        return Ok(None);
    }
    copied.map_err(|e| format!("could not keep ssh's output: {e}"))?;
    Ok(Some(Ran {
        code: status.code(),
        stdout: String::new(),
        stderr: collect(err),
    }))
}

/// Wait for ssh to end; stop it after `limit`.
fn wait_limited(child: &mut Child, limit: Duration) -> Result<ExitStatus, String> {
    wait_until(child, limit, || false)
}

/// Wait for ssh to end; stop it after `limit`, or as soon as `stop` says.
fn wait_until(
    child: &mut Child,
    limit: Duration,
    stop: impl Fn() -> bool,
) -> Result<ExitStatus, String> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if stop() => {
                let _ = child.kill();
                return child
                    .wait()
                    .map_err(|e| format!("could not wait for ssh: {e}"));
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ssh did not finish within {} s", limit.as_secs()));
            }
            Err(e) => return Err(format!("could not wait for ssh: {e}")),
        }
    }
}

/// The text [`read_all`] kept, once the pipe has ended.
fn collect(rx: Option<mpsc::Receiver<Vec<u8>>>) -> String {
    rx.and_then(|rx| rx.recv_timeout(Duration::from_secs(2)).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// Run one ssh call whose stdin `feed` writes on this thread, while helper
/// threads keep its stdout and stderr. ssh runs in a process group of its
/// own, which is killed after `limit` or as soon as `stop` is asked: a
/// write to its stdin then fails, which ends `feed`, and the remote command
/// reads the end of its input. Returns what ssh left and what `feed`
/// returned; a failed write usually means the remote command ended early,
/// and its exit code says why.
pub fn run_feeding<T>(
    mut command: Command,
    limit: Duration,
    stop: &Stop,
    feed: impl FnOnce(&mut ChildStdin) -> Result<T, String>,
) -> Result<(Ran, Result<T, String>), String> {
    let mut child = command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start ssh: {e}"))?;
    let out = child.stdout.take().map(read_all);
    let err = child.stderr.take().map(read_all);
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("could not open ssh's stdin".into());
    };
    let child = Arc::new(Mutex::new(child));
    let timed_out = Arc::new(AtomicBool::new(false));
    let (done, wait) = mpsc::channel::<()>();
    let (watched, flag, asked) = (Arc::clone(&child), Arc::clone(&timed_out), stop.clone());
    let end = Instant::now() + limit;
    let watcher = thread::Builder::new()
        .name("ssh-limit".into())
        .spawn(move || {
            while wait.recv_timeout(STOP_CHECK) == Err(RecvTimeoutError::Timeout) {
                let late = Instant::now() >= end;
                if late || asked.stopped() {
                    flag.store(late, Ordering::SeqCst);
                    kill_group(&mut crate::lock(&watched));
                    return;
                }
            }
        });
    if let Err(e) = watcher {
        let mut child = crate::lock(&child);
        kill_group(&mut child);
        let _ = child.wait();
        return Err(format!("could not start a thread: {e}"));
    }
    let fed = feed(&mut stdin);
    // Closing stdin tells the remote command that the input ended.
    drop(stdin);
    let status = loop {
        let polled = crate::lock(&child).try_wait();
        match polled {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("could not wait for ssh: {e}")),
        }
    };
    drop(done);
    if timed_out.load(Ordering::SeqCst) {
        return Err(format!("ssh did not finish within {} s", limit.as_secs()));
    }
    let ran = Ran {
        code: status.code(),
        stdout: collect(out),
        stderr: collect(err),
    };
    Ok((ran, fed))
}

/// Kill `child` and the rest of its process group. Only while it has not
/// ended: once it is waited for, its group id may belong to others.
fn kill_group(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    match i32::try_from(child.id()) {
        Ok(pid) => {
            // It ended in the meantime when this fails; nothing to do then.
            let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
        }
        Err(_) => {
            let _ = child.kill();
        }
    }
}

/// Read a pipe to its end on a thread and keep the first [`MAX_OUTPUT`] bytes.
fn read_all(pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    // If the thread cannot start, the channel closes and the text is lost.
    let _ = thread::Builder::new()
        .name("ssh-out".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let mut pipe = pipe;
            let _ = pipe.by_ref().take(MAX_OUTPUT as u64).read_to_end(&mut kept);
            // Drain the rest, so ssh never blocks on a full pipe.
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            let _ = tx.send(kept);
        });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(host: &str, config: Option<&str>) -> Target {
        Target::new(
            Host::parse(host).unwrap(),
            config.map(PathBuf::from),
            PathBuf::from("/home/me/.cyberspace/ssh"),
        )
    }

    #[test]
    fn the_argv_has_the_fixed_options_then_one_quoted_command() {
        let argv = target("vps", None)
            .argv(Tty::No, &[DEFAULT_DECK, "attach"])
            .unwrap();
        assert_eq!(
            argv,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPath=/home/me/.cyberspace/ssh/%C",
                "-o",
                "ControlPersist=10m",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-T",
                "--",
                "vps",
                "cyberspace/bin/deck attach",
            ]
        );
    }

    #[test]
    fn a_terminal_a_port_and_a_config_file_go_before_the_destination() {
        let argv = target("me@box.example:2222", Some("/tmp/cfg"))
            .argv(Tty::Force, &["/opt/deck", "pane-attach", "p3"])
            .unwrap();
        let tail = &argv[argv.len() - 8..];
        assert_eq!(
            tail,
            [
                "-F",
                "/tmp/cfg",
                "-p",
                "2222",
                "-tt",
                "--",
                "me@box.example",
                "/opt/deck pane-attach p3",
            ]
        );
        assert_eq!(argv[argv.len() - 9], "ServerAliveCountMax=3");
    }

    #[test]
    fn terminals_fill_the_lowest_slot_with_room_and_free_it_when_they_end() {
        let slots = Arc::new(Slots::default());
        let mut first: Vec<Lease> = (0..TERMS_PER_SLOT).map(|_| slots.take()).collect();
        assert!(first.iter().all(|l| l.slot() == 1));
        let ninth = slots.take();
        assert_eq!(ninth.slot(), 2, "slot 1 is full");
        let tenth = slots.take();
        assert_eq!(tenth.slot(), 2);
        drop(first.pop());
        assert_eq!(slots.take().slot(), 1, "a closed terminal frees its place");
        drop(first);
        drop(ninth);
        drop(tenth);
        assert_eq!(slots.take().slot(), 1);
    }

    #[test]
    fn a_terminal_slot_gets_a_control_path_of_its_own() {
        let slots = Arc::new(Slots::default());
        let lease = slots.take();
        let base = target("vps", None);
        let path = |t: &Target| {
            t.argv(Tty::Force, &["true"])
                .unwrap()
                .into_iter()
                .find(|a| a.starts_with("ControlPath="))
                .unwrap()
        };
        assert_eq!(path(&base), "ControlPath=/home/me/.cyberspace/ssh/%C");
        assert_eq!(
            path(&base.in_slot(&lease)),
            "ControlPath=/home/me/.cyberspace/ssh/%C-1"
        );
    }

    #[test]
    fn every_remote_argument_is_quoted() {
        let argv = target("vps", None)
            .argv(Tty::No, &["echo", "$(id)", "a b", "it's"])
            .unwrap();
        assert_eq!(argv.last().unwrap(), r"echo '$(id)' 'a b' 'it'\''s'");
        assert!(target("vps", None).argv(Tty::No, &["x\0y"]).is_err());
    }

    #[test]
    fn a_control_folder_ssh_would_misread_is_refused() {
        for control in [
            "/home/my user/.cyberspace/ssh",
            "/home/100%/ssh",
            "relative/ssh",
        ] {
            let t = Target {
                control: PathBuf::from(control),
                ..target("vps", None)
            };
            assert!(t.argv(Tty::No, &["true"]).is_err(), "{control}");
        }
    }

    #[test]
    fn hosts_that_could_be_options_or_odd_are_refused() {
        for good in [
            "vps",
            "my-vps.example.com",
            "me@10.0.0.2",
            "me@vps:22",
            "a_b:65535",
        ] {
            assert!(Host::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "me@-oProxyCommand=x",
            "-me@vps",
            "vps -p 22",
            "vps\n",
            "a b",
            "vps:0",
            "vps:+22",
            "vps:99999",
            "vps:",
            "me@",
            "@vps",
            "a@b@c",
            "fe80::1",
            "vps;rm",
            "$(id)",
            ".hidden",
        ] {
            assert!(Host::parse(bad).is_err(), "{bad:?}");
        }
        let host = Host::parse("me@vps:2200").unwrap();
        assert_eq!(host.dest, "me@vps");
        assert_eq!(host.port, Some(2200));
        assert_eq!(host.to_string(), "me@vps:2200");
    }

    #[test]
    fn deck_paths_are_plain_and_never_climb() {
        for good in [
            ".local/bin/deck",
            "bin/deck",
            "/opt/cyberspace/deck",
            "/deck",
            "a+b/deck_2",
        ] {
            assert!(RemotePath::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "deck",
            "~/bin/deck",
            "../deck",
            "bin/../deck",
            "./deck",
            "bin//deck",
            "bin/deck/",
            "-x/deck",
            "bin/-deck",
            "bin/de ck",
            "bin/$(id)",
            "bin/deck\n",
            "bin/%h",
        ] {
            assert!(RemotePath::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(RemotePath::default().parent(), "cyberspace/bin");
        assert_eq!(RemotePath::default().root(), Some("cyberspace"));
        let root = |p: &str| RemotePath::parse(p).unwrap().root().map(str::to_owned);
        assert_eq!(
            root("/srv/cyberspace/bin/deck").as_deref(),
            Some("/srv/cyberspace")
        );
        // Folders the deck does not own never become its root.
        for other in [
            LEGACY_DECK,
            "bin/deck",
            "/usr/local/bin/deck",
            "cyberspace/deck",
        ] {
            assert_eq!(root(other), None, "{other}");
            assert_eq!(
                RemotePath::parse(other).unwrap().root_or_default(),
                "cyberspace"
            );
        }
        assert_eq!(RemotePath::parse("/deck").unwrap().parent(), "/");
        assert!(RemotePath::parse("/opt/deck").unwrap().is_absolute());
    }

    #[test]
    fn ssh_failures_get_a_reason_and_a_fix() {
        let host = Host::parse("me@vps:2222").unwrap();
        let cases = [
            (
                "No ED25519 host key is known for [vps]:2222 and you have requested strict checking.\nHost key verification failed.\n",
                "Host key verification failed. Connect once in a terminal with `ssh -p 2222 me@vps`",
            ),
            (
                "@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@\nHost key verification failed.\n",
                "has changed",
            ),
            (
                "me@vps: Permission denied (publickey).\n",
                "`ssh-copy-id -p 2222 me@vps`",
            ),
            (
                "ssh: Could not resolve hostname vps: nodename nor servname provided, or not known\n",
                "add a Host entry",
            ),
            (
                "ssh: connect to host 1.2.3.4 port 2222: Connection refused\n",
                "sshd runs on me@vps:2222",
            ),
            (
                "ssh: connect to host 1.2.3.4 port 22: Operation timed out\n",
                "did not answer",
            ),
            (
                "ssh: connect to host 1.2.3.4 port 22: Connection timed out\n",
                "did not answer",
            ),
            (
                "kex_exchange_identification: read: Connection reset by peer\n",
                "ssh to me@vps:2222 failed: kex_exchange",
            ),
            ("", "gave no reason"),
        ];
        for (stderr, want) in cases {
            let why = explain(&host, stderr);
            assert!(why.contains(want), "{stderr:?} gave {why:?}");
            assert!(!why.contains('\n'), "one line: {why:?}");
        }
        assert!(explain(&host, "ssh: x\x1b[31m\n").contains("x[31m"));
    }

    #[test]
    fn run_keeps_output_and_the_exit_code_and_feeds_stdin() {
        let mut cat = Command::new("/bin/sh");
        cat.args(["-c", "cat; echo oops >&2; exit 3"]);
        let ran = run(
            cat,
            Input::Bytes(b"hello".to_vec()),
            true,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(ran.code, Some(3));
        assert_eq!(ran.stdout, "hello");
        assert_eq!(ran.stderr, "oops\n");

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("in");
        std::fs::write(&file, "from a file").unwrap();
        let mut cat = Command::new("/bin/cat");
        cat.arg("-");
        let ran = run(cat, Input::File(&file), true, Duration::from_secs(10)).unwrap();
        assert_eq!(ran.stdout, "from a file");

        let mut slow = Command::new("/bin/sleep");
        slow.arg("30");
        let err = run(slow, Input::Nothing, false, Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("did not finish"), "{err}");
    }

    /// A remote command that never reads its input (as a stuck seed) and
    /// the helper it started end at once when the feed is stopped, and the
    /// feed's blocked write fails instead of hanging.
    #[test]
    fn a_stopped_feed_kills_the_whole_group_and_frees_the_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("helper.pid");
        let mut stuck = Command::new("/bin/sh");
        stuck
            .args([
                "-c",
                "sleep 60 & echo $! > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; wait",
            ])
            .arg("sh")
            .arg(&pid_file);
        let stop = Stop::default();
        let (asked, watched) = (stop.clone(), pid_file.clone());
        let stopper = thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(10);
            while !watched.is_file() && Instant::now() < end {
                thread::sleep(Duration::from_millis(20));
            }
            asked.stop();
        });
        let started = Instant::now();
        let (ran, fed) = run_feeding::<()>(stuck, Duration::from_secs(60), &stop, |stdin| {
            let block = [0u8; 64 * 1024];
            loop {
                stdin.write_all(&block).map_err(|e| e.to_string())?;
            }
        })
        .unwrap();
        stopper.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(ran.code, None, "ended by a signal");
        assert!(fed.is_err());
        let helper: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Its new parent reaps it soon after the kill.
        let end = Instant::now() + Duration::from_secs(5);
        while nix::sys::signal::kill(Pid::from_raw(helper), None).is_ok() {
            assert!(Instant::now() < end, "the helper {helper} still runs");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_control_folder_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".cyberspace");
        std::fs::create_dir_all(home.join("ssh")).unwrap();
        std::fs::set_permissions(home.join("ssh"), Permissions::from_mode(0o755)).unwrap();
        let dir = control_dir(&home).unwrap();
        assert_eq!(dir, home.join("ssh"));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
