//! tmux control for deckd (SPEC 12).
//!
//! The deck runs its own tmux servers and one tmux session for each
//! pane. The session name is the pane id. Every call
//! runs tmux with an argv, never through a shell. Sessions are named with
//! the exact form `=<name>:` so tmux never matches a name by prefix; a pane's
//! screen and keys are addressed by its tmux pane id (`%12`), so a window
//! another program adds to a session never takes its place.
//!
//! The deck never kills its tmux server. Only tests do, on `deck-test-*`
//! sockets.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use deck_proto::PaneId;

/// The socket name of the deck's tmux server.
pub const DEFAULT_SOCKET: &str = "cyberspace";
/// The oldest tmux the deck supports.
pub const MIN_VERSION: (u32, u32) = (3, 2);

/// Variables that must not pass from the process that runs tmux into the
/// tmux server's global environment or into a nested attach.
const SCRUB_ENV: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "DECK_PANE",
    "DECK_LOCAL_APP",
    "DECK_HARNESS",
    "DECK_WORKSPACE",
    "DECK_TASK",
];

/// Server and global options (SPEC 12).
const OPTIONS: &[(&str, &str, &str)] = &[
    ("-s", "focus-events", "on"),
    ("-s", "set-clipboard", "on"),
    ("-s", "escape-time", "10"),
    ("-g", "history-limit", "50000"),
    ("-g", "status", "off"),
    ("-g", "mouse", "on"),
    ("-g", "detach-on-destroy", "on"),
    ("-gw", "window-size", "latest"),
    ("-gw", "remain-on-exit", "on"),
    ("-s", LEAVE_OPTION, LEAVE_SCROLLBACK),
];

/// The window sends these bytes before text you type after you scrolled or
/// selected with the mouse: a pane in tmux's copy mode goes back to its
/// live screen first, so the text reaches the program. They are a key of
/// the deck's own ([`LEAVE_KEY`]), which no keyboard sends. The window has
/// the same bytes in `web/src/clipboard.ts`.
pub const LEAVE_SCROLLBACK: &str = "\x1b[5;30900~";
const LEAVE_OPTION: &str = "user-keys[900]";
const LEAVE_KEY: &str = "User900";

/// Copy the selection. tmux's own binding then leaves copy mode, which
/// jumps to the live screen. The deck stays where you scrolled to, with the
/// text still marked; on the live screen there is nowhere to jump from.
const COPY: &str = r##"if-shell -F "#{scroll_position}" "send-keys -X copy-pipe-no-clear" "send-keys -X copy-pipe-and-cancel""##;
const COPY_WORD: &str = r##"select-pane ; send-keys -X select-word ; if-shell -F "#{scroll_position}" "send-keys -X copy-pipe-no-clear" "send-keys -X copy-pipe-and-cancel""##;
const COPY_LINE: &str = r##"select-pane ; send-keys -X select-line ; if-shell -F "#{scroll_position}" "send-keys -X copy-pipe-no-clear" "send-keys -X copy-pipe-and-cancel""##;
/// Scrolling down to the live screen leaves copy mode, however it began.
const SCROLL_DOWN: &str = r##"select-pane ; send-keys -X -N 5 scroll-down ; if-shell -F "#{==:#{scroll_position},0}" "send-keys -X cancel""##;

/// Mouse and window keys in copy mode (SPEC 12). tmux picks the first or
/// the second table by your `EDITOR`, so both get them.
const COPY_TABLES: [&str; 2] = ["copy-mode", "copy-mode-vi"];
const COPY_KEYS: &[(&str, &str)] = &[
    ("MouseDragEnd1Pane", COPY),
    ("DoubleClick1Pane", COPY_WORD),
    ("TripleClick1Pane", COPY_LINE),
    ("WheelDownPane", SCROLL_DOWN),
    (LEAVE_KEY, "send-keys -X cancel"),
];

/// Places to look for tmux when it is not on `PATH` (an app started from
/// the Finder gets a short `PATH`).
const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];

#[derive(Debug, thiserror::Error)]
pub enum TmuxError {
    #[error("bad tmux socket name {0:?}: use 1 to 64 letters, digits, '_' or '-'")]
    BadSocket(String),
    #[error("tmux was not found; install tmux {}.{} or newer", MIN_VERSION.0, MIN_VERSION.1)]
    NotFound,
    #[error("could not run tmux: {0}")]
    Io(std::io::Error),
    #[error("tmux {cmd} failed: {stderr}")]
    Failed { cmd: &'static str, stderr: String },
    #[error("{0}")]
    Invalid(String),
}

impl From<std::io::Error> for TmuxError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            TmuxError::NotFound
        } else {
            TmuxError::Io(e)
        }
    }
}

/// The format of one pane line: `list_sessions` and `session` read it.
/// Only values tmux makes go in it: a program's name (`pane_current_command`)
/// could hold a line end and forge a line for another pane. Fields are
/// split by spaces, not tabs: in the C locale (a VPS shell or a systemd
/// unit often has no UTF-8 locale) tmux prints a tab in a format as `_`.
/// The session name goes last, so a name with spaces stays whole.
const PANE_FORMAT: &str = "#{pane_id} #{pane_pid} #{pane_dead} #{pane_dead_status} #{pane_dead_signal} #{window_activity} #{pane_tty} #{session_name}";

/// A pane of the tmux server, `%` and its number, such as `%12`. The deck
/// records the id of each pane it starts and addresses the pane by it:
/// `=p3:` would follow whatever window or pane another program made
/// current in the session. A pane keeps its id when it moves between
/// sessions, so an id alone never says the deck started a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TmuxPane(u64);

impl TmuxPane {
    /// `%` and digits only.
    pub fn parse(s: &str) -> Option<Self> {
        let digits = s.strip_prefix('%')?;
        if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok().map(TmuxPane)
    }

    /// The pane as a tmux target.
    pub fn target(&self) -> String {
        format!("%{}", self.0)
    }
}

impl std::fmt::Display for TmuxPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// A pane that `new_session` started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewPane {
    pub pane: TmuxPane,
    /// Its process. The program runs through `/usr/bin/env`, which execs it,
    /// so this is the program's own process.
    pub pid: Option<u32>,
}

/// One pane of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneState {
    pub pane: TmuxPane,
    /// The process id of the pane, while it runs.
    pub pid: Option<u32>,
    /// The process ended; the pane stays because of `remain-on-exit`.
    pub dead: bool,
    /// The exit code, once the process ended normally.
    pub exit: Option<i32>,
    /// The name of the signal that ended the process (`term`, `kill`),
    /// when a signal did. Empty on tmux older than 3.3.
    pub signal: Option<String>,
    /// The pane's terminal (`/dev/pts/3`), while tmux has one for it. The
    /// voice link checks that the linking process runs on it (SPEC 13.8).
    pub tty: Option<String>,
    /// Unix seconds of the last output in the pane's window.
    pub activity: i64,
    /// Its id shows more than once in one listing, which tmux never does:
    /// a forged line. Nothing about the pane is known this time.
    pub doubtful: bool,
}

/// One session of `list_sessions`, with every pane in all its windows. A
/// deck session has one window with one pane; other programs can add more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// The tmux session name. For deck panes it is the pane id.
    pub name: String,
    /// In tmux's order.
    pub panes: Vec<PaneState>,
}

impl SessionInfo {
    /// The pane id, when the session belongs to a deck pane.
    pub fn pane(&self) -> Option<PaneId> {
        PaneId::try_from(self.name.as_str()).ok()
    }

    /// The pane the deck started in this session: `recorded` when the
    /// session holds it; without a record, the session's only pane. Never
    /// the lowest or the current pane: tmux keeps a pane's id when another
    /// program moves it between sessions (`swap-pane`, `join-pane`,
    /// `link-window`), so those say nothing about who started it.
    pub fn deck_pane(&self, recorded: Option<TmuxPane>) -> Option<&PaneState> {
        match recorded {
            Some(r) => self.panes.iter().find(|p| p.pane == r),
            None => match self.panes.as_slice() {
                [only] => Some(only),
                _ => None,
            },
        }
    }
}

/// A handle on one tmux server, chosen by its socket name.
#[derive(Debug, Clone)]
pub struct Tmux {
    socket: String,
    program: PathBuf,
    generation: Option<u64>,
}

impl Tmux {
    /// A handle on the server `tmux -L <socket>`. This does not start it.
    pub fn new(socket: &str) -> Result<Self, TmuxError> {
        Self::for_generation(socket, None)
    }

    /// A Mac app can start a fresh server without disturbing older panes.
    /// Only a numeric suffix can come from the store or an attach reply.
    pub fn for_generation(socket: &str, generation: Option<u64>) -> Result<Self, TmuxError> {
        let ok = !socket.is_empty()
            && socket.len() <= 64
            && !socket.starts_with('-')
            && socket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !ok {
            return Err(TmuxError::BadSocket(socket.to_owned()));
        }
        Ok(Self {
            socket: match generation {
                Some(n) => format!("{socket}-{n}"),
                None => socket.to_owned(),
            },
            program: find_tmux(),
            generation,
        })
    }

    /// The Mac server's boot id, or None for the shared server.
    pub fn generation(&self) -> Option<u64> {
        self.generation
    }

    pub fn socket(&self) -> &str {
        &self.socket
    }

    /// The tmux program this handle runs.
    pub fn program(&self) -> &Path {
        &self.program
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        // The server outlives deckd and its state folder.
        cmd.current_dir("/").env("PWD", "/");
        cmd.arg("-L").arg(&self.socket);
        for name in SCRUB_ENV {
            cmd.env_remove(name);
        }
        cmd.stdin(Stdio::null());
        cmd
    }

    fn run(&self, name: &'static str, args: &[&str]) -> Result<String, TmuxError> {
        let out = self.command().args(args).output()?;
        check(name, out)
    }

    /// [`Tmux::run`] for a command that starts a process. tmux gives the
    /// new process the PATH of the client that asked for it and ignores a
    /// `-e PATH=…`, so the client itself runs with the PATH of `env`.
    fn run_spawn(
        &self,
        name: &'static str,
        args: &[&str],
        env: &BTreeMap<String, String>,
    ) -> Result<String, TmuxError> {
        let mut cmd = self.command();
        if let Some(path) = env.get("PATH") {
            cmd.env("PATH", path);
        }
        check(name, cmd.args(args).output()?)
    }

    /// The output of `tmux -V`, for example `tmux 3.4`.
    pub fn version(&self) -> Result<String, TmuxError> {
        let out = Command::new(&self.program)
            .arg("-V")
            .stdin(Stdio::null())
            .output()?;
        Ok(check("-V", out)?.trim().to_owned())
    }

    /// Start the server when it does not run, and set the deck's options.
    /// It stays up while it holds no session.
    pub fn ensure_server(&self) -> Result<(), TmuxError> {
        let args = options_args(true);
        self.run("start-server", &args)?;
        Ok(())
    }

    /// True when the server runs. This never starts it.
    pub fn running(&self) -> bool {
        self.command()
            .args(["show-options", "-s", "exit-empty"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Let the server exit once its last session closes. A server that
    /// does not run stays down.
    pub fn exit_when_empty(&self) -> Result<(), TmuxError> {
        let out = self
            .command()
            .args(["set-option", "-s", "exit-empty", "on"])
            .output()?;
        if !out.status.success() && no_server(&String::from_utf8_lossy(&out.stderr)) {
            return Ok(());
        }
        check("set-option", out).map(drop)
    }

    /// Start a detached session `name` that runs `argv` in `cwd`, and
    /// answer its pane and process.
    ///
    /// The command goes through `/usr/bin/env`, so tmux always gets two or
    /// more arguments and runs the program directly, never through a shell.
    /// The server is started first when needed, with the deck's options, so
    /// `remain-on-exit` holds even for a program that ends at once.
    pub fn new_session(
        &self,
        name: &PaneId,
        cwd: &str,
        argv: &[String],
        env: &BTreeMap<String, String>,
        cols: u16,
        rows: u16,
    ) -> Result<NewPane, TmuxError> {
        check_command(cwd, argv, env)?;
        if !(1..=10_000).contains(&cols) || !(1..=10_000).contains(&rows) {
            return Err(TmuxError::Invalid(format!("bad size {cols}x{rows}")));
        }
        let argv = pane_command(cwd, argv);
        let cwd = escape_format(cwd);
        let cols = cols.to_string();
        let rows = rows.to_string();
        let pairs: Vec<String> = env
            .iter()
            .map(|(k, v)| escape(&format!("{k}={v}")).into_owned())
            .collect();

        // A Mac app server keeps the `exit-empty` it has: `deck attach`
        // starts it kept up while empty, and it exits when empty once new
        // panes go elsewhere. One this call starts exits with its last pane.
        let mut args = options_args(self.generation.is_none());
        args.extend([
            ";",
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id} #{pane_pid}",
            "-s",
            name.as_str(),
            "-c",
            &cwd,
            "-x",
            &cols,
            "-y",
            &rows,
        ]);
        for pair in &pairs {
            args.extend(["-e", pair.as_str()]);
        }
        args.push("--");
        args.extend(argv.iter().map(|a| a.as_ref()));
        let out = self.run_spawn("new-session", &args, env)?;
        let line = out
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        let (pane, pid) = line.split_once(' ').unwrap_or((line, ""));
        let pane = TmuxPane::parse(pane.trim()).ok_or_else(|| {
            TmuxError::Invalid("tmux did not say which pane it started".to_owned())
        })?;
        Ok(NewPane {
            pane,
            pid: pid.trim().parse().ok(),
        })
    }

    /// Run `argv` again in `pane`, in `cwd`: the old process is killed when
    /// it still runs. The pane keeps its id and its scrollback, so the new
    /// run's output follows the old run's. Same rules as
    /// [`Tmux::new_session`]: no shell, checked folder, argv and env.
    pub fn respawn(
        &self,
        pane: TmuxPane,
        cwd: &str,
        argv: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<(), TmuxError> {
        check_command(cwd, argv, env)?;
        let target = pane.target();
        let argv = pane_command(cwd, argv);
        let cwd = escape_format(cwd);
        let pairs: Vec<String> = env
            .iter()
            .map(|(k, v)| escape(&format!("{k}={v}")).into_owned())
            .collect();
        let mut args = vec!["respawn-pane", "-k", "-t", &target, "-c", &cwd];
        for pair in &pairs {
            args.extend(["-e", pair.as_str()]);
        }
        args.push("--");
        args.extend(argv.iter().map(|a| a.as_ref()));
        self.run_spawn("respawn-pane", &args, env)?;
        Ok(())
    }

    /// Stop the pane's process and remove its session. A session that is
    /// already gone is not an error.
    pub fn kill_session(&self, name: &PaneId) -> Result<(), TmuxError> {
        let target = target(name);
        match self.run("kill-session", &["kill-session", "-t", &target]) {
            Ok(_) => Ok(()),
            Err(TmuxError::Failed { .. }) if !self.has_session(name)? => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn has_session(&self, name: &PaneId) -> Result<bool, TmuxError> {
        let target = target(name);
        let out = self
            .command()
            .args(["has-session", "-t", &target])
            .output()?;
        Ok(out.status.success())
    }

    /// Every session of the server, with its panes. No server means no
    /// sessions.
    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>, TmuxError> {
        let out = self
            .command()
            .args(["list-panes", "-a", "-F", PANE_FORMAT])
            .output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // A server with no sessions has no current target to list from.
            if no_server(&stderr) || stderr.contains("no current target") {
                return Ok(Vec::new());
            }
            return Err(TmuxError::Failed {
                cmd: "list-panes",
                stderr: stderr.trim().to_owned(),
            });
        }
        Ok(sessions(&String::from_utf8_lossy(&out.stdout)))
    }

    /// One session with its panes, or None when it does not exist.
    pub fn session(&self, name: &PaneId) -> Result<Option<SessionInfo>, TmuxError> {
        let target = target(name);
        let out = self
            .command()
            .args(["list-panes", "-s", "-t", &target, "-F", PANE_FORMAT])
            .output()?;
        if !out.status.success() {
            if !self.has_session(name)? {
                return Ok(None);
            }
            return Err(TmuxError::Failed {
                cmd: "list-panes",
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(sessions(&stdout)
            .into_iter()
            .find(|s| s.name == name.as_str()))
    }

    /// The last `lines` lines of the pane: its scrollback and screen, with
    /// trailing blank lines dropped. `escapes` keeps colors and styles.
    pub fn capture(&self, pane: TmuxPane, lines: u16, escapes: bool) -> Result<String, TmuxError> {
        if lines == 0 {
            return Ok(String::new());
        }
        let target = pane.target();
        let start = format!("-{lines}");
        let mut args = vec!["capture-pane", "-p", "-S", &start, "-t", &target];
        if escapes {
            args.push("-e");
        }
        let text = self.run("capture-pane", &args)?;
        let all: Vec<&str> = text.lines().collect();
        let end = all
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .map_or(0, |i| i + 1);
        let begin = end.saturating_sub(usize::from(lines));
        let mut out = all[begin..end].join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        Ok(out)
    }

    /// Paste `text` as one bracketed paste (when the program asked for
    /// bracketed paste), then press Enter when `enter` is true. A pane that
    /// shows its scrollback goes back to the live screen first: there tmux
    /// would take the Enter itself, and the program would never see it.
    ///
    /// The caller cleans `text` with `deck_proto::text::clean_paste` first,
    /// so it holds no key presses.
    pub fn paste(&self, pane: TmuxPane, text: &str, enter: bool) -> Result<(), TmuxError> {
        let target = pane.target();
        self.run("copy-mode", &["copy-mode", "-q", "-t", &target])?;
        if !text.is_empty() {
            let buffer = format!("deck-{}", pane.0);
            let mut child = self
                .command()
                .args(["load-buffer", "-b", &buffer, "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                // A write error means tmux stopped reading; its status says why.
                let _ = stdin.write_all(text.as_bytes());
            }
            check("load-buffer", child.wait_with_output()?)?;
            let pasted = self.run(
                "paste-buffer",
                &["paste-buffer", "-p", "-d", "-b", &buffer, "-t", &target],
            );
            if let Err(e) = pasted {
                let _ = self.run("delete-buffer", &["delete-buffer", "-b", &buffer]);
                return Err(e);
            }
        }
        if enter {
            self.run("send-keys", &["send-keys", "-t", &target, "Enter"])?;
        }
        Ok(())
    }

    /// The argv that attaches a terminal to the session of `pane` and shows
    /// that pane. Run it with `TMUX` removed from the environment.
    pub fn attach_argv(&self, pane: TmuxPane) -> Vec<String> {
        vec![
            self.program.to_string_lossy().into_owned(),
            "-L".into(),
            self.socket.clone(),
            "attach-session".into(),
            "-t".into(),
            pane.target(),
        ]
    }
}

/// `tmux -V` text to `(major, minor)`: `tmux 3.2a` gives `(3, 2)`.
pub fn parse_version(text: &str) -> Option<(u32, u32)> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let rest = &text[start..];
    let (major, rest) = rest.split_once('.')?;
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn find_tmux() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(FALLBACK_DIRS.iter().map(PathBuf::from))
        .map(|dir| dir.join("tmux"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("tmux"))
}

/// `start-server`, the deck's options and its keys. `keep_up` also keeps the
/// server up while it holds no session; else `exit-empty` stays as the
/// server has it.
fn options_args<'a>(keep_up: bool) -> Vec<&'a str> {
    let mut args = vec!["start-server"];
    if keep_up {
        args.extend([";", "set-option", "-s", "exit-empty", "off"]);
    }
    for &(scope, name, value) in OPTIONS {
        args.extend([";", "set-option", scope, name, value]);
    }
    for table in COPY_TABLES {
        for &(key, command) in COPY_KEYS {
            args.extend([";", "bind-key", "-T", table, key, command]);
        }
    }
    // On the live screen the key does nothing: the program never sees it.
    args.extend([";", "bind-key", "-T", "root", LEAVE_KEY, "if-shell -F 0 ''"]);
    args
}

fn target(name: &PaneId) -> String {
    format!("={name}:")
}

fn check(name: &'static str, out: Output) -> Result<String, TmuxError> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(TmuxError::Failed { cmd: name, stderr })
    }
}

fn no_server(stderr: &str) -> bool {
    stderr.contains("no server running") || stderr.contains("error connecting to")
}

/// tmux reads an argument that ends with `;` as the end of a command, so
/// a pane's argv could otherwise run tmux commands. `x;` must be sent as
/// `x\;`, which tmux turns back into `x;`.
fn escape(arg: &str) -> Cow<'_, str> {
    match arg.strip_suffix(';') {
        Some(head) => Cow::Owned(format!("{head}\\;")),
        None => Cow::Borrowed(arg),
    }
}

/// An argument that tmux expands as a format (the start folder): `#`
/// starts a format, `##` is a plain `#`.
fn escape_format(arg: &str) -> String {
    escape(&arg.replace('#', "##")).into_owned()
}

/// tmux can skip `-c` when its own starting folder was deleted. On macOS,
/// enter the folder in the child too, so even an old server starts the
/// program in the right place or not at all. BusyBox env lacks `-C`.
fn pane_command<'a>(cwd: &'a str, argv: &'a [String]) -> Vec<Cow<'a, str>> {
    let mac = cfg!(target_os = "macos");
    let mut command = Vec::with_capacity(argv.len() + if mac { 4 } else { 1 });
    command.push(Cow::Borrowed("/usr/bin/env"));
    if mac {
        let dir = escape(cwd);
        let pwd = format!("PWD={dir}");
        command.extend([Cow::Borrowed("-C"), dir, Cow::Owned(pwd)]);
    }
    command.extend(argv.iter().map(|a| escape(a)));
    command
}

fn check_command(
    cwd: &str,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<(), TmuxError> {
    let bad = |msg: &str| Err(TmuxError::Invalid(msg.to_owned()));
    if !cwd.starts_with('/') || cwd.contains('\0') {
        return bad("the folder must be an absolute path");
    }
    let Some(program) = argv.first() else {
        return bad("no program to run");
    };
    // `env` would read a leading `-` as its own option and `NAME=value` as a variable.
    if program.is_empty() || program.starts_with('-') || program.contains('=') {
        return bad("the program name must not be empty, start with '-' or hold '='");
    }
    if argv.iter().any(|a| a.contains('\0')) {
        return bad("an argument holds a NUL byte");
    }
    for (k, v) in env {
        if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
            return bad("bad environment variable");
        }
    }
    Ok(())
}

/// One line of [`PANE_FORMAT`]: the session's name and the pane.
fn parse_pane(line: &str) -> Option<(String, PaneState)> {
    let mut f = line.splitn(8, ' ');
    let pane = TmuxPane::parse(f.next()?)?;
    let pid = f.next()?.parse().ok();
    let dead = f.next()? == "1";
    let exit = f.next()?.parse().ok();
    let signal = Some(f.next()?).filter(|s| !s.is_empty()).map(str::to_owned);
    let activity = f.next()?.parse().unwrap_or(0);
    let tty = Some(f.next()?)
        .filter(|t| t.starts_with("/dev/") && !t.contains(".."))
        .map(str::to_owned);
    let name = f.next()?.to_owned();
    Some((
        name,
        PaneState {
            pane,
            pid,
            dead,
            exit,
            signal,
            tty,
            activity,
            doubtful: false,
        },
    ))
}

/// Pane lines to sessions, each with its panes in tmux's order. A pane
/// id that shows more than once marks each of its lines doubtful.
fn sessions(text: &str) -> Vec<SessionInfo> {
    let lines: Vec<(String, PaneState)> = text.lines().filter_map(parse_pane).collect();
    let mut seen: BTreeMap<TmuxPane, usize> = BTreeMap::new();
    for (_, p) in &lines {
        *seen.entry(p.pane).or_default() += 1;
    }
    let mut by_name: BTreeMap<String, Vec<PaneState>> = BTreeMap::new();
    for (name, mut pane) in lines {
        pane.doubtful = seen.get(&pane.pane).is_some_and(|n| *n > 1);
        by_name.entry(name).or_default().push(pane);
    }
    by_name
        .into_iter()
        .map(|(name, panes)| SessionInfo { name, panes })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_names_are_checked() {
        assert!(Tmux::new("cyberspace").is_ok());
        assert!(Tmux::new("deck-test-1_2").is_ok());
        for bad in ["", "a b", "../x", "a/b", "-L", "x;y"] {
            assert!(Tmux::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn versions_parse() {
        assert_eq!(parse_version("tmux 3.2a"), Some((3, 2)));
        assert_eq!(parse_version("tmux 3.10"), Some((3, 10)));
        assert_eq!(parse_version("tmux next-3.5"), Some((3, 5)));
        assert_eq!(parse_version("tmux master"), None);
    }

    #[test]
    fn trailing_semicolons_are_escaped() {
        assert_eq!(escape("a;"), "a\\;");
        assert_eq!(escape("a\\;"), "a\\\\;");
        assert_eq!(escape("a;b"), "a;b");
        assert_eq!(escape_format("/x/#{h};"), "/x/##{h}\\;");
    }

    #[test]
    fn pane_lines_make_sessions_and_the_deck_pane_is_the_recorded_one() {
        let (name, p) = parse_pane("%7  1 3  1700000000 /dev/pts/3 p4").unwrap();
        assert_eq!(name, "p4");
        assert!(p.dead);
        assert_eq!(
            (p.pane, p.pid, p.exit, p.signal, p.activity),
            (TmuxPane(7), None, Some(3), None, 1_700_000_000)
        );
        assert_eq!(p.tty.as_deref(), Some("/dev/pts/3"));
        assert!(!p.doubtful);
        let odd = parse_pane("%7 1 0   1 /tmp/../dev/x p4").unwrap();
        assert_eq!(odd.1.tty, None, "a terminal outside /dev is not taken");
        assert!(parse_pane("7  1 3  1  p4").is_none(), "no %");
        let (spaced, _) = parse_pane("%8 1 0   1 /dev/pts/5 my work").unwrap();
        assert_eq!(spaced, "my work", "a session name with spaces stays whole");
        // A pane with a lower id was moved into p3 (swap-pane, join-pane):
        // only the recorded pane is the deck's, never the lowest.
        let text = "%9 900 0   5 /dev/pts/1 p3\n%2 200 0   5 /dev/pts/2 p3\n%4 812 0   5 /dev/pts/4 work\n";
        let all = sessions(text);
        assert_eq!(all.len(), 2);
        let p3 = &all[0];
        assert_eq!((p3.pane(), p3.panes.len()), (Some(PaneId::new(3)), 2));
        assert_eq!(
            p3.deck_pane(Some(TmuxPane(9)))
                .map(|p| (p.pid, p.tty.as_deref())),
            Some((Some(900), Some("/dev/pts/1")))
        );
        assert_eq!(
            p3.deck_pane(Some(TmuxPane(4))),
            None,
            "a pane of another session"
        );
        assert_eq!(p3.deck_pane(None), None, "no record and two panes");
        let work = &all[1];
        assert_eq!(
            (work.pane(), work.deck_pane(None).map(|p| p.pane)),
            (None, Some(TmuxPane(4)))
        );
    }

    #[test]
    fn a_line_end_in_a_value_cannot_forge_another_panes_line() {
        // Were a program's name in the listing, a name with a line end
        // could add a line for the deck's pane %9 in p3: that it ended.
        // tmux never lists an id twice, so both lines are doubtful.
        let forged = "%5 500 0   5 /dev/pts/7 a\n\
                      %9  1 0  5 /dev/pts/1 p3\n\
                      %9 900 0   5 /dev/pts/1 p3\n";
        let all = sessions(forged);
        let p3 = all.iter().find(|s| s.name == "p3").unwrap();
        assert!(p3.panes.iter().all(|p| p.doubtful), "{p3:?}");
        let a = all.iter().find(|s| s.name == "a").unwrap();
        assert!(!a.panes[0].doubtful);
    }

    #[test]
    fn tmux_pane_ids_are_percent_and_digits() {
        assert_eq!(TmuxPane::parse("%12"), Some(TmuxPane(12)));
        assert_eq!(TmuxPane(12).target(), "%12");
        for bad in ["", "%", "12", "%+1", "%1a", "=p1:", "%-1"] {
            assert_eq!(TmuxPane::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn bad_commands_are_refused_before_tmux() {
        let env = BTreeMap::new();
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(check_command("/tmp", &argv(&["sh"]), &env).is_ok());
        assert!(check_command("tmp", &argv(&["sh"]), &env).is_err());
        assert!(check_command("/tmp", &argv(&[]), &env).is_err());
        assert!(check_command("/tmp", &argv(&["-i", "sh"]), &env).is_err());
        assert!(check_command("/tmp", &argv(&["X=1", "sh"]), &env).is_err());
        assert!(check_command("/tmp", &argv(&["sh", "a\0b"]), &env).is_err());
        let env = BTreeMap::from([("A=B".to_owned(), "c".to_owned())]);
        assert!(check_command("/tmp", &argv(&["sh"]), &env).is_err());
    }
}
