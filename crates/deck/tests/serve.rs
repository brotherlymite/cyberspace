//! `deck serve` end to end: a temp `DECK_HOME`, a `deck-test-*` tmux
//! server, and clients that speak the line protocol.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers fail loudly on purpose"
)]

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use deck_proto::{
    ClientFrame, ClientKind, Command as Cmd, Event, EventFrame, Gate, Hello, HelloAnswer,
    HistoryEntry, HostInfo, Lamp, NoticeLevel, Outcome, PaneId, PaneInfo, PaneKind, PaneOpen,
    PaneVoiceCall, PaneVoicePhase, PaneVoiceRole, PaneVoiceTranscript, PaneVoiceUpdate,
    PermissionLevel, ProjectDraft, ProjectId, ProjectInfo, ProjectStage, ProjectStageSet, Request,
    RunOutcome, ScheduleDraft, ScheduleInfo, ScheduleKind, Seq, ServerFrame, Snapshot, StepMode,
    StepSpec, StepStatus, SyncBadge, SyncReport, TaskDraft, TaskId, TaskInfo, TaskPatch,
    TaskStatus, TaskWorkspace, WorkspaceDraft, WorkspaceId, WorkspaceInfo,
};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;

const DECK: &str = env!("CARGO_BIN_EXE_deck");
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The login shell of deckd's PATH probe in these tests: its PATH has
/// `$TEST_LOGIN_PATH` first, like a profile that adds `~/.local/bin`, and
/// before it the folder named in `$TEST_LOGIN_PATH.extra` when that file
/// exists, like a profile line an installer adds later.
/// One file for every test: macOS checks each new program the first time
/// it runs, and many new ones at once slow every start down.
static LOGIN_SHELL: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let shell = dir.join("deck-test-login-shell");
    let text = "#!/bin/sh\nif [ \"$1\" = -i ]; then PATH=\"$TEST_LOGIN_PATH:$PATH\"; if [ -f \"$TEST_LOGIN_PATH.extra\" ]; then PATH=\"$(cat \"$TEST_LOGIN_PATH.extra\"):$PATH\"; fi; export PATH; exec /bin/sh -c \"$4\"; fi\nexec /bin/sh \"$@\"\n";
    if std::fs::read_to_string(&shell).ok().as_deref() != Some(text) {
        let tmp = dir.join(format!("deck-test-login-shell.{}", std::process::id()));
        std::fs::write(&tmp, text).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &shell).unwrap();
    }
    shell
});

/// A deckd of its own, stopped and cleaned up on drop, with its tmux server.
struct Deck {
    dir: tempfile::TempDir,
    socket: String,
    child: Option<Child>,
}

impl Deck {
    fn start() -> Self {
        let mut deck = Self::new();
        deck.serve();
        deck
    }

    /// A deckd that serves as the VPS of a remote deck (`[host] remote`):
    /// only such a deck links pane voice (SPEC 13.8).
    fn start_remote() -> Self {
        let mut deck = Self::new();
        deck.remote();
        deck.serve();
        deck
    }

    /// A home and a tmux socket name, with no deckd yet.
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        // A short path: unix socket paths are limited to about 100 bytes.
        let dir = tempfile::Builder::new()
            .prefix("dk")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        std::fs::create_dir_all(dir.path().join("login-bin")).unwrap();
        std::fs::create_dir_all(dir.path().join("config/cyberspace/harnesses")).unwrap();
        std::fs::create_dir_all(dir.path().join("me")).unwrap();
        Self {
            dir,
            socket: format!("deck-test-{}-{n}", std::process::id()),
            child: None,
        }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// deckd's `HOME`: never yours, since deckd writes the voice extension
    /// for omp there (SPEC 13.8).
    fn user_home(&self) -> PathBuf {
        self.dir.path().join("me")
    }

    fn sock(&self) -> PathBuf {
        self.home().join("run/deck.sock")
    }

    fn work(&self, name: &str) -> String {
        let p = std::fs::canonicalize(self.dir.path())
            .unwrap()
            .join("work")
            .join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_str().unwrap().to_owned()
    }

    /// Where seeds and workdirs go, never `~/cyberspace`.
    fn work_root(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path())
            .unwrap()
            .join("work-root")
    }

    fn command(&self, args: &[&str]) -> Command {
        let path = format!(
            "{}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin",
            self.dir.path().join("bin").display()
        );
        let mut c = Command::new(DECK);
        c.args(args)
            .env("DECK_HOME", self.home())
            .env("DECK_WORK", self.work_root())
            .env("DECK_TMUX_SOCKET", &self.socket)
            .env("HOME", self.user_home())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("SHELL", &*LOGIN_SHELL)
            .env("TEST_LOGIN_PATH", self.dir.path().join("login-bin"))
            .env("PATH", path)
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("DECK_PANE")
            .env_remove("DECK_LOCAL_APP")
            .env_remove("DECK_SOCK")
            .env_remove("TMUX");
        c
    }

    fn serve(&mut self) {
        self.start_server(self.command(&["serve"]));
    }

    fn start_server(&mut self, mut command: Command) {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        wait_for("deckd to listen", || UnixStream::connect(self.sock()).ok());
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
            let status = child.wait().unwrap();
            assert!(status.success(), "deck serve stopped with {status}");
        }
    }

    fn tmux(&self, args: &[&str]) -> std::process::Output {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap()
    }

    fn client(&self, kind: ClientKind) -> Client {
        let (c, hello) = Client::connect(&self.sock(), Hello::new(kind));
        assert!(hello.ok, "{hello:?}");
        c
    }

    /// Put a fake harness on the PATH and its manifest in the user folder.
    fn harness(&self, id: &str, manifest_extra: &str, files: &[(&str, &str)], script: &str) {
        let bin = self.dir.path().join("bin").join(id);
        std::fs::write(&bin, format!("#!/bin/sh\n{script}")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = self.dir.path().join("config/cyberspace/harnesses");
        let manifest = format!(
            "id = \"{id}\"\nname = \"Fake {id}\"\nbinary = \"{id}\"\nversion = [\"{id}\", \"--version\"]\n\
             install = {{ manual = \"true\" }}\nlogin = [\"{id}\"]\nmodels = [\"m1\"]\nenv = {{ FAKE_MODE = \"on\" }}\n{manifest_extra}"
        );
        std::fs::write(dir.join(format!("{id}.toml")), manifest).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
    }
}

impl Drop for Deck {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        } else if let Ok(pid) = std::fs::read_to_string(self.home().join("run/serve.pid")) {
            // A deckd that `deck attach` started.
            if let Ok(pid) = pid.trim().parse::<i32>() {
                let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
            }
        }
        assert!(self.socket.starts_with("deck-test-"));
        // tmux leaves its socket file behind, so remove it too.
        let path = self.tmux(&["display-message", "-p", "#{socket_path}"]);
        let _ = self.tmux(&["kill-server"]);
        let path = String::from_utf8_lossy(&path.stdout).trim().to_owned();
        if !path.is_empty() {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    events: VecDeque<EventFrame>,
}

impl Client {
    fn connect(sock: &Path, hello: Hello) -> (Self, HelloAnswer) {
        let stream = UnixStream::connect(sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut c = Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next: 1,
            events: VecDeque::new(),
        };
        c.send(&ClientFrame::Hello(hello).to_line());
        match c.read() {
            Some(ServerFrame::Hello(h)) => (c, h),
            other => panic!("want a hello, got {other:?}"),
        }
    }

    fn send(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
    }

    /// The next frame, or None when deckd closed the connection.
    fn read(&mut self) -> Option<ServerFrame> {
        let mut line = String::new();
        if self.reader.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        Some(ServerFrame::parse(line.trim_end()).unwrap())
    }

    fn call(&mut self, req: Request) -> Result<Value, String> {
        let id = self.next;
        self.next += 1;
        self.send(&ClientFrame::Command(Cmd { id, req }).to_line());
        loop {
            match self.read().expect("deckd hung up") {
                ServerFrame::Answer(a) if a.id == id => {
                    return match a.outcome {
                        Outcome::Ok(v) => Ok(v),
                        Outcome::Err(e) => Err(e),
                    };
                }
                ServerFrame::Event(e) => self.events.push_back(e),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// The first event, seen or to come, that `pick` accepts.
    fn event<T>(&mut self, what: &str, mut pick: impl FnMut(&EventFrame) -> Option<T>) -> T {
        if let Some(i) = self.events.iter().position(|e| pick(e).is_some()) {
            let e = self.events.remove(i).unwrap();
            return pick(&e).unwrap();
        }
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            match self.read() {
                Some(ServerFrame::Event(e)) => match pick(&e) {
                    Some(v) => return v,
                    None => self.events.push_back(e),
                },
                Some(other) => panic!("unexpected {other:?}"),
                None => panic!("deckd hung up while waiting for {what}"),
            }
        }
    }

    fn update(&mut self, pane: &PaneId, mut ok: impl FnMut(&PaneInfo) -> bool) -> PaneInfo {
        self.event(&format!("an update of {pane}"), |e| match &e.event {
            Event::PaneUpdated(p) if p.id == *pane && ok(p) => Some(p.clone()),
            _ => None,
        })
    }

    fn open(&mut self, kind: PaneKind, cwd: &str, argv: &[&str]) -> Result<PaneInfo, String> {
        let req = Request::PaneOpen(PaneOpen {
            kind,
            title: format!("{kind:?} pane"),
            cwd: cwd.to_owned(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            env: BTreeMap::new(),
            harness: None,
            model: None,
            workspace: None,
            task: None,
        });
        self.call(req).map(|v| serde_json::from_value(v).unwrap())
    }

    fn snapshot(&mut self) -> Snapshot {
        serde_json::from_value(self.call(Request::Snapshot).unwrap()).unwrap()
    }

    fn capture(&mut self, pane: &PaneId) -> String {
        let v = self
            .call(Request::PaneCapture {
                pane: pane.clone(),
                lines: 50,
            })
            .unwrap();
        v["text"].as_str().unwrap().to_owned()
    }

    fn wait_screen(&mut self, pane: &PaneId, text: &str) -> String {
        wait_for(text, || {
            Some(self.capture(pane)).filter(|s| s.contains(text))
        })
    }
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Run `deck state` as a hook would, with `input` on stdin.
fn hook(deck: &Deck, pane: &PaneId, args: &[&str], input: &str) -> std::process::Output {
    let mut all = vec!["state"];
    all.extend_from_slice(args);
    let mut cmd = deck.command(&all);
    cmd.env("DECK_PANE", pane.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

const TURN_INPUT: &str = r#"{"session_id":"abc","last_assistant_message":"Done.\nmore"}"#;
const TURN_ARGS: &[&str] = &[
    "turn",
    "--session-field",
    "session_id",
    "--summary-field",
    "last_assistant_message",
];

#[test]
fn hello_and_version_checks() {
    let deck = Deck::start();
    let (_c, hello) = Client::connect(&deck.sock(), Hello::new(ClientKind::Window));
    assert!(hello.ok && hello.boot > 0 && !hello.resumed);

    let mut old = Hello::new(ClientKind::Window);
    old.version = "0.0.1".into();
    let (mut c, hello) = Client::connect(&deck.sock(), old);
    assert!(!hello.ok);
    assert!(hello.why.unwrap().contains("0.0.1"));
    assert!(c.read().is_none(), "deckd closes after a refused hello");

    let mut other = Hello::new(ClientKind::Cli);
    other.proto = 99;
    let (_c, hello) = Client::connect(&deck.sock(), other);
    assert!(!hello.ok);

    // The home is private.
    assert_eq!(mode(&deck.home()), 0o700);
    assert_eq!(mode(&deck.home().join("run")), 0o700);
    assert_eq!(mode(&deck.sock()), 0o600);
    assert_eq!(mode(&deck.home().join("deck.db")), 0o600);
}

#[test]
fn scopes_are_enforced() {
    let deck = Deck::start();
    let mut hook = deck.client(ClientKind::Hook);
    let cwd = deck.work("a");
    let err = hook.open(PaneKind::Shell, &cwd, &["sh"]).unwrap_err();
    assert!(err.contains("not allowed"), "{err}");
    assert!(hook.call(Request::Snapshot).is_err());
    assert!(hook.call(Request::Ping).is_ok());

    let mut window = deck.client(ClientKind::Window);
    assert!(window.snapshot().panes.is_empty(), "nothing was opened");
    // A bad command gets an error answer, not a hang-up.
    window.send(r#"{"id":77,"cmd":"rm_rf"}"#);
    match window.read() {
        Some(ServerFrame::Answer(a)) => assert!(a.id == 77 && matches!(a.outcome, Outcome::Err(_))),
        other => panic!("{other:?}"),
    }
    let err = window.call(Request::StateReport(deck_proto::StateReport {
        pane: PaneId::new(1),
        event: deck_proto::StateEvent::Turn,
        session: None,
        summary: None,
        time: 0,
    }));
    assert!(err.unwrap_err().contains("not allowed"));
}

#[test]
fn shell_pane_output_hook_report_and_close() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let cwd = deck.work("shell");
    let script = "echo hello-deck; echo \"[$DECK_PANE]\"; echo \"umask:$(umask)\"; sleep 30";
    let pane = w
        .open(PaneKind::Shell, &cwd, &["sh", "-c", script])
        .unwrap();
    assert_eq!(pane.lamp, Lamp::Running);
    let opened = w.event("pane_opened", |e| match &e.event {
        Event::PaneOpened(p) => Some(p.clone()),
        _ => None,
    });
    assert_eq!(opened, pane);
    let screen = w.wait_screen(&pane.id, "umask:");
    assert!(screen.contains("hello-deck"), "{screen}");
    assert!(
        screen.contains(&format!("[{}]", pane.id)),
        "the pane knows its id: {screen}"
    );
    // The pane keeps the umask of whoever started deckd.
    let ours = Command::new("sh").args(["-c", "umask"]).output().unwrap();
    let ours = String::from_utf8_lossy(&ours.stdout).trim().to_owned();
    assert!(screen.contains(&format!("umask:{ours}")), "{screen}");

    let out = hook(&deck, &pane.id, TURN_ARGS, TURN_INPUT);
    assert!(out.status.success());
    let p = w.update(&pane.id, |p| p.lamp == Lamp::YourTurn);
    assert!(p.unseen);
    assert_eq!(p.summary.as_deref(), Some("Done."));
    assert_eq!(p.session.as_deref(), Some("abc"));
    assert!(
        !deck.home().join(format!("state/{}.json", pane.id)).exists(),
        "deckd took the report"
    );

    w.call(Request::PaneSeen {
        pane: pane.id.clone(),
    })
    .unwrap();
    assert!(!w.update(&pane.id, |_| true).unseen);

    w.call(Request::PaneClose {
        pane: pane.id.clone(),
    })
    .unwrap();
    let gone = w.event("pane_removed", |e| match &e.event {
        Event::PaneRemoved { pane } => Some(pane.clone()),
        _ => None,
    });
    assert_eq!(gone, pane.id);
    assert!(w.snapshot().panes.is_empty());
    let has = deck.tmux(&["has-session", "-t", &format!("={}:", pane.id)]);
    assert!(!has.status.success(), "the session is gone");
    assert!(
        w.call(Request::PaneCapture {
            pane: pane.id.clone(),
            lines: 5
        })
        .is_err()
    );
}

#[test]
fn paste_reaches_the_pane() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let cwd = deck.work("paste");
    let pane = w
        .open(
            PaneKind::Shell,
            &cwd,
            &["sh", "-c", "read line; echo \"got:$line\"; sleep 30"],
        )
        .unwrap();
    w.call(Request::PanePaste {
        pane: pane.id.clone(),
        text: "abc\x1b[201~def".into(),
        enter: false,
    })
    .unwrap();
    w.wait_screen(&pane.id, "abc[201~def");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !w.capture(&pane.id).contains("got:"),
        "no Enter, so the line is not read"
    );
    w.call(Request::PanePaste {
        pane: pane.id.clone(),
        text: String::new(),
        enter: true,
    })
    .unwrap();
    w.wait_screen(&pane.id, "got:abc[201~def");
}

#[test]
fn exits_set_ended_or_error() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let cwd = deck.work("exit");
    let failed = w
        .open(PaneKind::Shell, &cwd, &["sh", "-c", "sleep 0.3; exit 3"])
        .unwrap();
    let fine = w
        .open(PaneKind::Shell, &cwd, &["sh", "-c", "sleep 0.3"])
        .unwrap();
    let p = w.update(&failed.id, |p| p.lamp != Lamp::Running);
    assert_eq!((p.lamp, p.exit, p.unseen), (Lamp::Error, Some(3), true));
    let p = w.update(&fine.id, |p| p.lamp != Lamp::Running);
    assert_eq!((p.lamp, p.exit), (Lamp::Ended, Some(0)));
    // The screen of an ended pane can still be read.
    assert!(
        w.call(Request::PaneCapture {
            pane: fine.id.clone(),
            lines: 5
        })
        .is_ok()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn mac_agents_read_the_project_without_reusing_an_older_apps_server() {
    let mut deck = Deck::start();
    let old = deck
        .client(ClientKind::Window)
        .open(
            PaneKind::Shell,
            &deck.work("old"),
            &["sh", "-c", "echo original; cat"],
        )
        .unwrap();
    deck.stop();
    deck.harness(
        "readcwd",
        "[run]\ninteractive = [\"readcwd\"]\n",
        &[],
        "[ \"$1\" = --version ] && exit 0\nls . >/dev/null && echo \"read:$(pwd -P)\"; cat\n",
    );
    let start_app = |deck: &mut Deck| {
        let mut cmd = deck.command(&["serve"]);
        cmd.env("DECK_LOCAL_APP", "1");
        deck.start_server(cmd);
        deck.client(ClientKind::Window)
    };
    let mut w = start_app(&mut deck);
    let cwd = deck.work("agent folder");
    let agent: PaneInfo = serde_json::from_value(
        w.call(Request::AgentOpen(deck_proto::AgentOpen {
            harness: "readcwd".into(),
            title: "read folder".into(),
            cwd: cwd.clone(),
            model: None,
            effort: None,
            permission: None,
            workspace: None,
        }))
        .unwrap(),
    )
    .unwrap();
    w.wait_screen(&agent.id, &format!("read:{cwd}"));
    let target = |id: &PaneId| deck_proto::Request::PaneTmux { pane: id.clone() };
    let mut cli = deck.client(ClientKind::Cli);
    let a = cli.call(target(&old.id)).unwrap();
    let b = cli.call(target(&agent.id)).unwrap();
    assert!(a[0].is_null());
    assert_eq!(b[0], w.call(Request::Ping).unwrap()["boot"]);
    assert_eq!(a[1], b[1], "two first panes share a number, not a server");
    drop(cli);
    drop(w);
    deck.stop();

    let mut w = start_app(&mut deck);
    assert_eq!(
        deck.client(ClientKind::Cli)
            .call(target(&agent.id))
            .unwrap(),
        b
    );
    w.call(Request::PanePaste {
        pane: agent.id.clone(),
        text: "agent only".into(),
        enter: true,
    })
    .unwrap();
    w.wait_screen(&agent.id, "agent only");
    assert!(!w.wait_screen(&old.id, "original").contains("agent only"));
    w.call(Request::PaneClose { pane: old.id }).unwrap();
    let out = deck
        .command(&["uninstall", "--yes"])
        .env("DECK_ROOT", deck.work_root())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("still run"),
        "{out:?}"
    );
    w.call(Request::PaneClose { pane: agent.id }).unwrap();
}

#[test]
fn restart_keeps_panes_and_reads_state_files() {
    let mut deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let cwd = deck.work("restart");
    let live = w.open(PaneKind::Agent, &cwd, &["sleep", "60"]).unwrap();
    let killed = w.open(PaneKind::Shell, &cwd, &["sleep", "60"]).unwrap();
    let boot = w.call(Request::Ping).unwrap()["boot"].as_u64().unwrap();
    drop(w);
    deck.stop();

    // While deckd is away: a hook reports, and a session disappears.
    let start = Instant::now();
    let out = hook(&deck, &live.id, TURN_ARGS, TURN_INPUT);
    let took = start.elapsed();
    assert!(out.status.success());
    assert!(
        took < Duration::from_millis(100),
        "deck state took {took:?} with no deckd"
    );
    let file = deck.home().join(format!("state/{}.json", live.id));
    assert_eq!(mode(&file), 0o600);
    assert!(
        deck.tmux(&["kill-session", "-t", &format!("={}:", killed.id)])
            .status
            .success()
    );

    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let snap = w.snapshot();
    assert_ne!(snap.boot, boot, "a new boot id");
    let find = |id: &PaneId| snap.panes.iter().find(|p| p.id == *id).unwrap().clone();
    let adopted = find(&live.id);
    assert_eq!(adopted.lamp, Lamp::YourTurn, "the state file was read");
    assert_eq!(
        (adopted.summary.as_deref(), adopted.session.as_deref()),
        (Some("Done."), Some("abc"))
    );
    assert!(adopted.unseen);
    assert!(!file.exists());
    let gone = find(&killed.id);
    assert_eq!((gone.lamp, gone.exit), (Lamp::Ended, None));

    // The adopted pane still runs, and new ids do not repeat old ones.
    assert!(
        deck.tmux(&["has-session", "-t", &format!("={}:", live.id)])
            .status
            .success()
    );
    let next = w.open(PaneKind::Shell, &cwd, &["sleep", "60"]).unwrap();
    assert!(next.id.number() > killed.id.number());
}

#[test]
fn a_second_deckd_does_not_start() {
    let deck = Deck::start();
    let out = deck.command(&["serve"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("another deck serve runs"));
    // The first one still answers.
    deck.client(ClientKind::Cli).call(Request::Ping).unwrap();
}

#[test]
fn windows_resume_from_the_ring() {
    let deck = Deck::start();
    let cwd = deck.work("resume");
    let mut a = deck.client(ClientKind::Window);
    a.open(PaneKind::Shell, &cwd, &["sleep", "60"]).unwrap();
    let seen = a.event("the first open", |e| {
        matches!(e.event, Event::PaneOpened(_)).then_some(e.seq)
    });
    drop(a);

    let mut b = deck.client(ClientKind::Window);
    let second = b.open(PaneKind::Shell, &cwd, &["sleep", "60"]).unwrap();
    b.call(Request::PaneClose {
        pane: second.id.clone(),
    })
    .unwrap();

    let mut hello = Hello::new(ClientKind::Window);
    hello.since = Some(seen);
    let (mut back, answer) = Client::connect(&deck.sock(), hello);
    assert!(answer.ok && answer.resumed);
    let first = back.event("the missed open", |e| match &e.event {
        Event::PaneOpened(p) => Some((e.seq, p.id.clone())),
        _ => None,
    });
    assert_eq!(first, (Seq(seen.0, seen.1 + 1), second.id.clone()));
    let removed = back.event("the missed close", |e| match &e.event {
        Event::PaneRemoved { pane } => Some(pane.clone()),
        _ => None,
    });
    assert_eq!(removed, second.id);

    // Another boot, or a future seq, cannot resume.
    for since in [Seq(seen.0 + 1, 0), Seq(seen.0, seen.1 + 1000)] {
        let mut hello = Hello::new(ClientKind::Window);
        hello.since = Some(since);
        let (_c, answer) = Client::connect(&deck.sock(), hello);
        assert!(answer.ok && !answer.resumed, "{since:?}");
    }
}

#[test]
fn one_agent_for_each_folder() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let root = deck.work("repo");
    let sub = deck.work("repo/src");
    let first = w.open(PaneKind::Agent, &root, &["sleep", "60"]).unwrap();

    let err = w
        .open(PaneKind::Agent, &root, &["sleep", "60"])
        .unwrap_err();
    assert!(
        err.contains(&format!(
            "pane {} (Agent pane) already works in this folder",
            first.id
        )),
        "{err}"
    );
    assert!(
        w.open(PaneKind::Agent, &sub, &["sleep", "60"]).is_err(),
        "a folder inside"
    );
    // The same folder through a link is the same folder.
    let link = deck.dir.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    assert!(
        w.open(PaneKind::Agent, link.to_str().unwrap(), &["sleep", "60"])
            .is_err()
    );
    assert!(
        w.open(PaneKind::Shell, &root, &["sleep", "60"]).is_ok(),
        "shells never count"
    );
    assert!(
        w.open(PaneKind::Agent, &deck.work("repo-wt/x"), &["sleep", "60"])
            .is_ok(),
        "a sibling folder is fine"
    );

    w.call(Request::PaneClose {
        pane: first.id.clone(),
    })
    .unwrap();
    let second = w
        .open(PaneKind::Agent, &sub, &["sh", "-c", "exit 0"])
        .unwrap();
    w.update(&second.id, |p| p.lamp == Lamp::Ended);
    assert!(
        w.open(PaneKind::Agent, &root, &["sleep", "60"]).is_ok(),
        "an ended agent does not count"
    );
}

#[test]
fn agents_start_from_their_manifest() {
    let deck = Deck::start();
    let hooks = "[hooks]\nmode = \"flag\"\nflag = [\"--settings\", \"{hooks_file}\"]\ntemplate = \"fakehooks.json\"\n\
                 [run]\ninteractive = [\"fakehooks\", [\"--model\", \"{model}\"]]\n";
    deck.harness(
        "fakehooks",
        hooks,
        &[("fakehooks.json", "{\"command\": \"{deck} state turn\"}\n")],
        "[ \"$1\" = --version ] && { echo 'fakehooks 1.2.3'; exit 0; }\necho \"args:$*\"; echo \"env:$FAKE_MODE:$DECK_HARNESS\"; sleep 60\n",
    );
    let mut w = deck.client(ClientKind::Window);
    // The version check has a short limit; under a full parallel test run
    // the first answer can miss it, so ask again for a few seconds.
    let end = Instant::now() + Duration::from_secs(15);
    let fake = loop {
        let list: Vec<deck_proto::HarnessInfo> =
            serde_json::from_value(w.call(Request::HarnessList).unwrap()).unwrap();
        let fake = list
            .into_iter()
            .find(|h| h.id == "fakehooks")
            .expect("the user manifest is listed");
        if fake.version.is_some() || Instant::now() > end {
            break fake;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(fake.installed);
    assert_eq!(fake.version.as_deref(), Some("fakehooks 1.2.3"));
    assert_eq!(fake.default_permission, deck_proto::PermissionLevel::Normal);

    let cwd = deck.work("agent");
    let open = |harness: &str, cwd: &str| {
        Request::AgentOpen(deck_proto::AgentOpen {
            harness: harness.into(),
            title: "T-1".into(),
            cwd: cwd.into(),
            model: Some("m1".into()),
            effort: None,
            permission: None,
            workspace: None,
        })
    };
    assert!(w.call(open("nosuch", &cwd)).unwrap_err().contains("nosuch"));
    let pane: PaneInfo = serde_json::from_value(w.call(open("fakehooks", &cwd)).unwrap()).unwrap();
    assert_eq!(
        (pane.kind, pane.lamp, pane.harness.as_deref()),
        (PaneKind::Agent, Lamp::Idle, Some("fakehooks"))
    );
    let hooks_file = deck.home().join("hooks/fakehooks.json");
    let screen = w.wait_screen(&pane.id, "env:");
    assert!(
        screen.contains(&format!(
            "args:--model m1 --settings {}",
            hooks_file.display()
        )),
        "{screen}"
    );
    assert!(screen.contains("env:on:fakehooks"), "{screen}");
    assert_eq!(mode(&hooks_file), 0o600);
    let text = std::fs::read_to_string(&hooks_file).unwrap();
    assert_eq!(text, format!("{{\"command\": \"{DECK} state turn\"}}\n"));
    assert!(
        w.call(open("fakehooks", &cwd))
            .unwrap_err()
            .contains("already works in this folder")
    );
}

#[test]
fn screen_rules_decide_without_hooks() {
    let deck = Deck::start();
    let rules = "[[rules]]\nid = \"busy\"\nstate = \"working\"\npriority = 10\nregion = \"last_non_empty_line\"\ncontains = [\"esc to interrupt\"]\n\
                 [[rules]]\nid = \"ready\"\nstate = \"idle\"\npriority = 10\nregion = \"last_non_empty_line\"\ncontains = [\"> ready\"]\n";
    deck.harness(
        "fakescreen",
        "[run]\ninteractive = [\"fakescreen\"]\n[screen]\nrules = \"fakescreen-rules.toml\"\n",
        &[("fakescreen-rules.toml", rules)],
        "echo 'thinking, esc to interrupt'; sleep 2; echo '> ready'; sleep 60\n",
    );
    let mut w = deck.client(ClientKind::Window);
    let req = Request::AgentOpen(deck_proto::AgentOpen {
        harness: "fakescreen".into(),
        title: "T-2".into(),
        cwd: deck.work("screen"),
        model: None,
        effort: None,
        permission: None,
        workspace: None,
    });
    let pane: PaneInfo = serde_json::from_value(w.call(req).unwrap()).unwrap();
    let p = w.update(&pane.id, |p| p.lamp == Lamp::Working);
    assert!(!p.unseen);
    let p = w.update(&pane.id, |p| p.lamp != Lamp::Working);
    assert_eq!(
        (p.lamp, p.unseen),
        (Lamp::YourTurn, true),
        "idle right after working is your turn"
    );
}

#[test]
fn attach_starts_deckd_and_bridges_lines() {
    let deck = Deck::new();
    let mut attach = deck
        .command(&["attach"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = attach.stdin.take().unwrap();
    let mut stdout = BufReader::new(attach.stdout.take().unwrap());
    let hello = ClientFrame::Hello(Hello::new(ClientKind::Window)).to_line();
    let ping = ClientFrame::Command(Cmd {
        id: 5,
        req: Request::Ping,
    })
    .to_line();
    stdin
        .write_all(format!("{hello}\n{ping}\n").as_bytes())
        .unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(matches!(ServerFrame::parse(line.trim_end()).unwrap(), ServerFrame::Hello(h) if h.ok));
    line.clear();
    stdout.read_line(&mut line).unwrap();
    assert!(
        matches!(ServerFrame::parse(line.trim_end()).unwrap(), ServerFrame::Answer(a) if a.id == 5)
    );

    // Closing stdin ends the bridge, and stdout reaches its end even though
    // the deckd it started keeps running.
    drop(stdin);
    line.clear();
    assert_eq!(stdout.read_line(&mut line).unwrap(), 0);
    assert!(attach.wait().unwrap().success());
    deck.client(ClientKind::Cli).call(Request::Ping).unwrap();
}

/// tmux servers a test started besides the deck's own; all `deck-test-*`.
struct TestServers(Vec<String>);

impl TestServers {
    fn up(&self, i: usize) -> bool {
        Command::new("tmux")
            .args(["-L", &self.0[i], "show-options", "-s", "exit-empty"])
            .output()
            .unwrap()
            .status
            .success()
    }
}

impl Drop for TestServers {
    fn drop(&mut self) {
        // tmux leaves its socket file behind, so remove it too.
        let dir = PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
            .join(format!("tmux-{}", nix::unistd::getuid()));
        for socket in &self.0 {
            assert!(socket.starts_with("deck-test-"));
            let _ = Command::new("tmux")
                .args(["-L", socket, "kill-server"])
                .output();
            let _ = std::fs::remove_file(dir.join(socket));
        }
    }
}

/// `deck attach` as the Mac app runs it in its run `run`, up to deckd's
/// hello answer.
fn app_attach(deck: &Deck, run: u64) -> Child {
    let mut attach = deck
        .command(&["attach"])
        .env("DECK_LOCAL_APP", run.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let hello = ClientFrame::Hello(Hello::new(ClientKind::Window)).to_line();
    let stdin = attach.stdin.as_mut().unwrap();
    stdin.write_all(format!("{hello}\n").as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(attach.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(
        matches!(ServerFrame::parse(line.trim_end()).unwrap(), ServerFrame::Hello(h) if h.ok),
        "{line}"
    );
    attach
}

#[test]
fn each_app_run_starts_new_panes_on_its_own_tmux_server() {
    let deck = Deck::new();
    let runs = [1, 2].map(|n| u64::from(std::process::id()) * 10 + n);
    let servers = TestServers(runs.map(|r| format!("{}-{r}", deck.socket)).to_vec());
    let cwd = deck.work("runs");
    let server_of = |id: &PaneId| {
        deck.client(ClientKind::Cli)
            .call(Request::PaneTmux { pane: id.clone() })
            .unwrap()[0]
            .as_u64()
    };
    let mut panes = Vec::new();
    for run in runs {
        let mut attach = app_attach(&deck, run);
        let pane = deck
            .client(ClientKind::Window)
            .open(PaneKind::Shell, &cwd, &["sh", "-c", "echo up; cat"])
            .unwrap();
        assert_eq!(server_of(&pane.id), Some(run));
        panes.push(pane.id);
        // The app quits: its attach ends, deckd and the pane keep running.
        drop(attach.stdin.take());
        assert!(attach.wait().unwrap().success());
    }

    let mut w = deck.client(ClientKind::Window);
    for (id, run) in panes.iter().zip(runs) {
        assert_eq!(server_of(id), Some(run), "a pane stays on its server");
        let text = format!("still here {run}");
        w.call(Request::PanePaste {
            pane: id.clone(),
            text: text.clone(),
            enter: true,
        })
        .unwrap();
        w.wait_screen(id, &text);
    }
    // The earlier run's server exits with its last pane. The server of the
    // last run stays up while empty: panes made while the app is closed
    // still start there.
    for id in panes {
        w.call(Request::PaneClose { pane: id }).unwrap();
    }
    wait_for("the earlier run's server to exit", || {
        (!servers.up(0)).then_some(())
    });
    assert!(servers.up(1));
}

#[test]
fn pane_attach_marks_the_pane_seen() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let pane = w
        .open(PaneKind::Agent, &deck.work("seen"), &["sleep", "60"])
        .unwrap();
    assert!(hook(&deck, &pane.id, &["needs"], "").status.success());
    assert!(w.update(&pane.id, |p| p.lamp == Lamp::NeedsYou).unseen);

    // With no terminal, tmux cannot attach, but the pane is seen first.
    let out = deck
        .command(&["pane-attach", pane.id.as_str()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let p = w.update(&pane.id, |p| !p.unseen);
    assert_eq!(p.lamp, Lamp::NeedsYou);

    let out = deck
        .command(&["pane-attach", "p1;kill-server"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("bad pane id"));
    assert!(
        deck.tmux(&["has-session", "-t", &format!("={}:", pane.id)])
            .status
            .success()
    );
}

#[test]
fn doctor_flags_an_open_home() {
    let deck = Deck::start();
    let out = deck.command(&["doctor"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("deckd answers"), "{text}");
    assert!(!text.contains("FAIL"), "{text}");
    std::fs::set_permissions(deck.home(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = deck.command(&["doctor"]).output().unwrap();
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains(&format!("FAIL  {} mode 755", deck.home().display())),
        "{text}"
    );
}

// ---- tasks, steps, the queue and schedules ----

/// A fake harness for task steps. Headless runs print omp-shaped JSON
/// lines; what they do depends on how the prompt starts.
const FAKE_STEPS: &str = r#"[ "$1" = --version ] && { echo 'fakejson 1.0'; exit 0; }
if [ "$1" = --resume ]; then echo "resumed:$2"; sleep 30; exit 0; fi
if [ "$1" != -p ]; then echo 'ready>'; read line; echo "got:$line"; sleep 30; exit 0; fi
for a; do last="$a"; done
echo 'not json: a warning first'
echo '{"type":"session","version":3,"id":"sess-1","cwd":"x"}'
case "$last" in
  "Write slowly"*) sleep 1; printf '%s\n' "$last" > out.txt
    echo '{"type":"turn_end","message":{"content":[{"type":"text","text":"wrote slowly"}]}}' ;;
  Write*) printf '%s\n' "$last" > out.txt
    echo '{"type":"turn_end","message":{"content":[{"type":"text","text":"draft"}]}}'
    echo '{"type":"turn_end","message":{"content":[{"type":"text","text":"wrote out.txt"}]}}' ;;
  Review*) printf '%s' "$last" > ../review-prompt.txt
    echo '{"type":"turn_end","message":{"content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"looks "},{"type":"text","text":"fine"}]}}' ;;
  Hang*) sleep 30 ;;
  Limit*) echo 'Error: usage limit reached'; exit 3 ;;
esac
"#;

const FAKE_MANIFEST: &str = r#"[run]
interactive = ["fakejson"]
resume = ["fakejson", "--resume", "{session}"]
headless = ["fakejson", "-p", "--", "{prompt}"]
auto = ["--auto"]
[session]
from_stream = "/id"
[result]
format = "stream-json"
line = { pointer = "/type", equals = "turn_end" }
final_text = "/message/content"
[limits]
patterns = ["usage limit"]
"#;

fn fake_steps(deck: &Deck) {
    deck.harness("fakejson", FAKE_MANIFEST, &[], FAKE_STEPS);
}

fn step(name: &str, mode: StepMode, prompt: &str) -> StepSpec {
    StepSpec {
        name: name.into(),
        harness: "fakejson".into(),
        model: None,
        effort: None,
        permission: (mode == StepMode::Headless).then_some(PermissionLevel::Auto),
        mode,
        readonly: false,
        gate: Gate::Auto,
        prompt: prompt.into(),
        max_minutes: None,
    }
}

fn draft(title: &str, folder: Option<&str>, steps: Vec<StepSpec>) -> TaskDraft {
    TaskDraft {
        title: title.into(),
        spec: "## Goal\nShip it.\n## Acceptance criteria\n- [ ] it works\n".into(),
        priority: Default::default(),
        labels: vec![],
        repo: None,
        workspace: folder.map(|f| TaskWorkspace {
            folder: f.into(),
            laptop_folder: None,
            branch: None,
        }),
        scope: vec![],
        steps,
        status: TaskStatus::Ready,
    }
}

fn as_task(v: Value) -> TaskInfo {
    serde_json::from_value(v).unwrap()
}

impl Client {
    fn create(&mut self, d: TaskDraft) -> TaskInfo {
        as_task(self.call(Request::TaskCreate(d)).unwrap())
    }

    fn task(&mut self, id: &TaskId) -> TaskInfo {
        as_task(self.call(Request::TaskGet { task: id.clone() }).unwrap())
    }

    /// The first update of task `id`, seen or to come, that `ok` accepts.
    fn task_update(
        &mut self,
        id: &TaskId,
        mut ok: impl FnMut(&TaskInfo) -> bool,
    ) -> (Seq, TaskInfo) {
        self.event(&format!("an update of {id}"), |e| match &e.event {
            Event::TaskUpdated(t) if t.id == *id && ok(t) => Some((e.seq, (**t).clone())),
            _ => None,
        })
    }

    fn history(&mut self, id: &TaskId) -> Vec<HistoryEntry> {
        let v = self
            .call(Request::TaskHistory { task: id.clone() })
            .unwrap();
        serde_json::from_value(v).unwrap()
    }
}

#[test]
fn headless_steps_run_to_review_with_results_and_changes() {
    let deck = Deck::start();
    fake_steps(&deck);
    let mut w = deck.client(ClientKind::Window);
    let work = deck.work("task");
    std::fs::write(format!("{work}/keep.txt"), "old\n").unwrap();
    let mut first = step(
        "write",
        StepMode::Headless,
        "Write {{task.title}} in {{workdir}}",
    );
    first.permission = None;
    let review = step(
        "review",
        StepMode::Headless,
        "Review: {{prev.result}}\n{{changes}}",
    );

    // Unknown placeholders are refused when the task is saved.
    let mut bad = step("bad", StepMode::Headless, "{{task.name}}");
    bad.permission = Some(PermissionLevel::Auto);
    let err = w
        .call(Request::TaskCreate(draft("Bad", Some(&work), vec![bad])))
        .unwrap_err();
    assert!(err.contains("task.name"), "{err}");

    let t = w.create(draft(
        "Ship T1",
        Some(&work),
        vec![first.clone(), review.clone()],
    ));
    assert_eq!(
        (t.id.as_str(), t.status),
        ("T-1", TaskStatus::Ready),
        "a refused draft takes no id"
    );

    // A laptop's default permission is normal, which a headless run cannot
    // use: the start is refused, never raised behind your back.
    let err = w
        .call(Request::TaskStart { task: t.id.clone() })
        .unwrap_err();
    assert!(err.contains("permission normal"), "{err}");
    assert_eq!(
        w.task(&t.id).status,
        TaskStatus::Ready,
        "a refused start changes nothing"
    );
    first.permission = Some(PermissionLevel::Auto);
    let patch = TaskPatch {
        steps: Some(vec![first, review]),
        ..Default::default()
    };
    w.call(Request::TaskUpdate {
        task: t.id.clone(),
        patch,
    })
    .unwrap();

    let started = as_task(w.call(Request::TaskStart { task: t.id.clone() }).unwrap());
    assert_eq!(started.status, TaskStatus::Running);
    assert_eq!(started.steps[0].state.status, StepStatus::Running);
    let pane = started.steps[0].state.pane.clone().unwrap();
    let opened = w.event("the step's pane", |e| match &e.event {
        Event::PaneOpened(p) if p.id == pane => Some(p.clone()),
        _ => None,
    });
    assert_eq!(
        opened.kind,
        PaneKind::Agent,
        "a headless run shows on the Workbench"
    );
    assert_eq!(opened.harness.as_deref(), Some("fakejson"));
    assert_eq!(
        opened.task.as_ref(),
        Some(&t.id),
        "a step's pane is linked to its task"
    );
    // Steps cannot change while one runs.
    let err = w
        .call(Request::TaskUpdate {
            task: t.id.clone(),
            patch: TaskPatch {
                steps: Some(vec![]),
                ..Default::default()
            },
        })
        .unwrap_err();
    assert!(err.contains("a step runs"), "{err}");

    let (_, done) = w.task_update(&t.id, |t| {
        matches!(t.status, TaskStatus::Done | TaskStatus::Blocked)
    });
    assert_eq!(done.status, TaskStatus::Done, "{done:?}");
    let results: Vec<_> = done
        .steps
        .iter()
        .map(|s| (s.state.status, s.state.exit, s.state.result.as_deref()))
        .collect();
    assert_eq!(
        results,
        vec![
            (StepStatus::Done, Some(0), Some("wrote out.txt")),
            (StepStatus::Done, Some(0), Some("looks fine")),
        ],
        "the last turn_end line's text parts"
    );

    // The second step got the first one's result and the diff of the workdir.
    let prompt = std::fs::read_to_string(deck.dir.path().join("work/review-prompt.txt")).unwrap();
    assert!(prompt.starts_with("Review: wrote out.txt\n"), "{prompt}");
    assert!(prompt.contains("out.txt"), "{prompt}");
    assert!(
        prompt.contains(&format!("+Write Ship T1 in {work}")),
        "{prompt}"
    );
    assert!(
        !prompt.contains("keep.txt"),
        "unchanged files are not in the diff: {prompt}"
    );

    // The run's pane learned its session from the stream, so it can resume.
    let snap = w.snapshot();
    let p = snap.panes.iter().find(|p| p.id == pane).unwrap();
    assert_eq!(
        (p.session.as_deref(), p.lamp),
        (Some("sess-1"), Lamp::Ended)
    );
    let log = deck.home().join(format!("tasks/{}/step-1.log", t.id));
    assert_eq!(mode(&log), 0o600);
    assert_eq!(mode(&deck.home().join("baselines")), 0o700);
    let history: Vec<String> = w.history(&t.id).into_iter().map(|h| h.text).collect();
    assert!(
        history.iter().any(|h| h.contains("every step is done")),
        "{history:?}"
    );
    assert!(
        history.iter().any(|h| h == "changed the steps"),
        "{history:?}"
    );
}

#[test]
fn a_failed_step_blocks_its_task_with_the_reason() {
    let deck = Deck::start();
    fake_steps(&deck);
    let mut w = deck.client(ClientKind::Window);
    let work = deck.work("limit");
    let t = w.create(draft(
        "Limited",
        Some(&work),
        vec![
            step("one", StepMode::Headless, "Limit me"),
            step("two", StepMode::Headless, "Write never"),
        ],
    ));
    w.call(Request::TaskStart { task: t.id.clone() }).unwrap();
    let (_, blocked) = w.task_update(&t.id, |t| t.status == TaskStatus::Blocked);
    assert_eq!(blocked.blocked.as_deref(), Some("step 1 hit a usage limit"));
    assert_eq!(blocked.steps[0].state.status, StepStatus::Failed);
    assert_eq!(blocked.steps[0].state.exit, Some(3));
    assert_eq!(
        blocked.steps[1].state.status,
        StepStatus::Pending,
        "no blind retry"
    );
    let notice = w.event("a notice", |e| match &e.event {
        Event::Notice { text, .. } if text.contains("blocked") => Some(text.clone()),
        _ => None,
    });
    assert!(notice.contains(t.id.as_str()), "{notice}");
}

fn history_texts(w: &mut Client, id: &TaskId) -> Vec<String> {
    w.history(id).into_iter().map(|h| h.text).collect()
}

fn pane_task(w: &mut Client, pane: &PaneId, task: Option<&TaskId>) -> Result<PaneInfo, String> {
    w.call(Request::PaneTask {
        pane: pane.clone(),
        task: task.cloned(),
    })
    .map(|v| serde_json::from_value(v).unwrap())
}

#[test]
fn panes_link_to_live_tasks_and_the_history_says_so() {
    let mut deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let cwd = deck.work("link");
    let a = w.create(draft("Link A", None, vec![]));
    let b = w.create(draft("Link B", None, vec![]));

    // A pane opened for a task knows it, and so does its env.
    let open = |task: &TaskId| {
        Request::PaneOpen(PaneOpen {
            kind: PaneKind::Shell,
            title: "linked".into(),
            cwd: cwd.clone(),
            argv: ["/bin/sh", "-c", "echo task=$DECK_TASK; sleep 60"]
                .map(String::from)
                .to_vec(),
            env: BTreeMap::new(),
            harness: None,
            model: None,
            workspace: None,
            task: Some(task.clone()),
        })
    };
    let p: PaneInfo = serde_json::from_value(w.call(open(&a.id)).unwrap()).unwrap();
    assert_eq!(p.task.as_ref(), Some(&a.id));
    w.wait_screen(&p.id, &format!("task={}", a.id));
    let linked = format!("linked pane {}", p.id);
    let unlinked = format!("unlinked pane {}", p.id);
    assert!(history_texts(&mut w, &a.id).contains(&linked));

    // Moving the link writes a line in both tasks and tells the windows.
    let moved = pane_task(&mut w, &p.id, Some(&b.id)).unwrap();
    assert_eq!(moved.task.as_ref(), Some(&b.id));
    w.update(&p.id, |i| i.task.as_ref() == Some(&b.id));
    assert!(history_texts(&mut w, &a.id).contains(&unlinked));
    assert!(history_texts(&mut w, &b.id).contains(&linked));

    // Only live tasks and known panes.
    let err = pane_task(&mut w, &p.id, Some(&TaskId::new(99))).unwrap_err();
    assert!(err.contains("cannot link T-99"), "{err}");
    w.call(Request::TaskArchive { task: a.id.clone() }).unwrap();
    let err = pane_task(&mut w, &p.id, Some(&a.id)).unwrap_err();
    assert!(err.contains("archive"), "{err}");
    let err = w.call(open(&a.id)).unwrap_err();
    assert!(err.contains("archive"), "{err}");
    assert!(pane_task(&mut w, &PaneId::new(999), None).is_err());

    // `null` unlinks.
    let free = pane_task(&mut w, &p.id, None).unwrap();
    assert_eq!(free.task, None);
    assert!(history_texts(&mut w, &b.id).contains(&unlinked));

    // The link outlives a restart, and goes when its task is archived.
    pane_task(&mut w, &p.id, Some(&b.id)).unwrap();
    drop(w);
    deck.stop();
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let snap = w.snapshot();
    let kept = snap.panes.iter().find(|i| i.id == p.id).unwrap();
    assert_eq!(kept.task.as_ref(), Some(&b.id));
    w.call(Request::TaskArchive { task: b.id.clone() }).unwrap();
    w.update(&p.id, |i| i.task.is_none());
}

#[test]
fn done_comes_only_from_the_window_and_the_cli_works() {
    let deck = Deck::start();
    let work = deck.work("cli");
    let out = deck
        .command(&[
            "task",
            "add",
            "--title",
            "Fix login",
            "--folder",
            &work,
            "--ready",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.starts_with("T-1     ready"), "{text}");

    let out = deck
        .command(&["task", "move", "T-1", "done"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("only you can move a task to done"), "{err}");
    let out = deck
        .command(&["task", "note", "T-1", "half", "way"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let out = deck
        .command(&["task", "move", "T-1", "blocked"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    // The CLI may not start work; the window may set Done.
    let mut cli = deck.client(ClientKind::Cli);
    let err = cli
        .call(Request::TaskStart {
            task: TaskId::new(1),
        })
        .unwrap_err();
    assert!(err.contains("not allowed"), "{err}");
    let mut w = deck.client(ClientKind::Window);
    let t = as_task(
        w.call(Request::TaskMove {
            task: TaskId::new(1),
            status: TaskStatus::Done,
        })
        .unwrap(),
    );
    assert!(t.status == TaskStatus::Done && t.done.is_some());

    let out = deck
        .command(&["task", "show", "T-1", "--json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let history: Vec<HistoryEntry> = serde_json::from_value(v["history"].clone()).unwrap();
    let lines: Vec<(String, String)> = history
        .iter()
        .map(|h| (format!("{:?}", h.who), h.text.clone()))
        .collect();
    assert_eq!(
        lines,
        vec![
            ("Cli".into(), "made the task".into()),
            ("Cli".into(), "note: half way".into()),
            ("Cli".into(), "moved from ready to blocked".into()),
            ("You".into(), "moved from blocked to done".into()),
        ]
    );
    let out = deck.command(&["task", "list"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("T-1     done      normal Fix login"),
        "{text}"
    );
    for args in [&["schedule", "list"][..], &["usage"][..]] {
        let out = deck.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
}

#[test]
fn the_queue_runs_one_task_at_a_time_by_default() {
    let deck = Deck::start();
    fake_steps(&deck);
    let mut w = deck.client(ClientKind::Window);
    let slow = |n: &str| vec![step(n, StepMode::Headless, "Write slowly")];
    let a = w.create(draft("A", Some(&deck.work("qa")), slow("a")));
    let b = w.create(draft("B", Some(&deck.work("qb")), slow("b")));
    let mut idea = draft("Idea", Some(&deck.work("qc")), slow("c"));
    idea.status = TaskStatus::Backlog;
    let idea = w.create(idea);
    let err = w.call(Request::QueueAdd { task: idea.id }).unwrap_err();
    assert!(err.contains("only a ready task"), "{err}");
    let nowhere = w.create(draft("Nowhere", None, slow("d")));
    let err = w.call(Request::QueueAdd { task: nowhere.id }).unwrap_err();
    assert!(err.contains("no workspace"), "{err}");

    w.call(Request::QueueAdd { task: a.id.clone() }).unwrap();
    w.call(Request::QueueAdd { task: b.id.clone() }).unwrap();
    let (a_run, _) = w.task_update(&a.id, |t| t.status == TaskStatus::Running);
    let (a_done, _) = w.task_update(&a.id, |t| t.status == TaskStatus::Done);
    let (b_run, b_info) = w.task_update(&b.id, |t| t.status == TaskStatus::Running);
    assert!(a_run < a_done && a_done < b_run, "B waited for A");
    assert_eq!(b_info.queued, None, "a started task leaves the queue");
    w.task_update(&b.id, |t| t.status == TaskStatus::Done);
    let queue: Vec<TaskId> = serde_json::from_value(w.call(Request::QueueList).unwrap()).unwrap();
    assert!(queue.is_empty());
}

#[test]
fn interactive_steps_paste_without_enter_and_end_on_step_done() {
    let deck = Deck::start();
    fake_steps(&deck);
    let mut w = deck.client(ClientKind::Window);
    let work = deck.work("interactive");
    let t = w.create(draft(
        "Talk",
        Some(&work),
        vec![step("talk", StepMode::Interactive, "Hello {{task.title}}")],
    ));
    let started = as_task(w.call(Request::TaskStart { task: t.id.clone() }).unwrap());
    let pane = started.steps[0].state.pane.clone().unwrap();
    w.wait_screen(&pane, "Hello Talk");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!w.capture(&pane).contains("got:"), "no Enter");
    // One writer per folder: the task's agent holds it.
    let err = w
        .open(PaneKind::Agent, &work, &["sleep", "60"])
        .unwrap_err();
    assert!(err.contains("already works in this folder"), "{err}");

    let err = w
        .call(Request::StepApprove { task: t.id.clone() })
        .unwrap_err();
    assert!(err.contains("waits for your OK"), "{err}");
    let done = as_task(w.call(Request::StepDone { task: t.id.clone() }).unwrap());
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(done.steps[0].state.status, StepStatus::Done);
    assert!(
        deck.tmux(&["has-session", "-t", &format!("={pane}:")])
            .status
            .success(),
        "the agent stays for you after the last step"
    );
}

#[test]
fn stop_and_restart_interrupt_running_steps() {
    let mut deck = Deck::start();
    fake_steps(&deck);
    let mut w = deck.client(ClientKind::Window);
    let work = deck.work("stop");
    let t = w.create(draft(
        "Hang",
        Some(&work),
        vec![step("hang", StepMode::Headless, "Hang on")],
    ));
    let started = as_task(w.call(Request::TaskStart { task: t.id.clone() }).unwrap());
    let pane = started.steps[0].state.pane.clone().unwrap();
    w.wait_screen(&pane, "sess-1");
    let stopped = as_task(w.call(Request::TaskStop { task: t.id.clone() }).unwrap());
    assert_eq!(stopped.status, TaskStatus::Blocked);
    assert_eq!(stopped.steps[0].state.status, StepStatus::Interrupted);
    // Ctrl-C reaches the harness through `deck run-step`; the pane stays to read.
    let p = w.update(&pane, |p| p.exit.is_some() || p.lamp == Lamp::Error);
    assert_eq!(p.exit, Some(130), "{p:?}");
    assert!(w.snapshot().panes.iter().any(|p| p.id == pane));

    // Start it again, then lose its pane while deckd is down.
    let again = as_task(w.call(Request::TaskStart { task: t.id.clone() }).unwrap());
    let pane = again.steps[0].state.pane.clone().unwrap();
    assert_eq!(again.status, TaskStatus::Running);
    drop(w);
    deck.stop();
    assert!(
        deck.tmux(&["kill-session", "-t", &format!("={pane}:")])
            .status
            .success()
    );
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let after = w.task(&t.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.steps[0].state.status, StepStatus::Interrupted);
    assert!(after.blocked.unwrap().contains("cut off"));
}

#[test]
fn schedules_run_or_are_missed_after_a_restart() {
    let mut deck = Deck::start();
    fake_steps(&deck);
    let mut w = deck.client(ClientKind::Window);
    let once = |n: &str| vec![step(n, StepMode::Headless, "Write on time")];
    let late = w.create(draft("Late", Some(&deck.work("s1")), once("a")));
    let runs = w.create(draft("Runs", Some(&deck.work("s2")), once("b")));
    let talk = w.create(draft(
        "Talk",
        Some(&deck.work("s3")),
        vec![step("t", StepMode::Interactive, "hi")],
    ));
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 2;
    let create = |w: &mut Client, task: &TaskId, kind: ScheduleKind, grace: u32| {
        w.call(Request::ScheduleCreate(ScheduleDraft {
            task: task.clone(),
            kind,
            grace_minutes: Some(grace),
            retry_after_reset: false,
        }))
    };
    let mars = ScheduleKind::Repeat {
        days: vec![deck_proto::Weekday::Mon],
        time: "07:00".into(),
        time_zone: "Mars/Olympus".into(),
    };
    let err = create(&mut w, &late.id, mars, 60).unwrap_err();
    assert!(err.contains("unknown time zone"), "{err}");
    let err = create(&mut w, &talk.id, ScheduleKind::Once { at }, 60).unwrap_err();
    assert!(err.contains("interactive"), "{err}");
    let missed: ScheduleInfo =
        serde_json::from_value(create(&mut w, &late.id, ScheduleKind::Once { at }, 0).unwrap())
            .unwrap();
    let ran: ScheduleInfo =
        serde_json::from_value(create(&mut w, &runs.id, ScheduleKind::Once { at }, 60).unwrap())
            .unwrap();
    assert_eq!(ran.next_run, Some(at));

    // deckd is down when the runs are due.
    drop(w);
    deck.stop();
    std::thread::sleep(Duration::from_millis(3200));
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let list = wait_for("both runs", || {
        let list: Vec<ScheduleInfo> =
            serde_json::from_value(w.call(Request::ScheduleList).unwrap()).unwrap();
        let finished = list.iter().any(|s| {
            s.last
                .as_ref()
                .is_some_and(|r| r.outcome == RunOutcome::Finished)
        });
        finished.then_some(list)
    });
    let find = |id| list.iter().find(|s| s.id == id).unwrap().clone();
    let m = find(missed.id).last.unwrap();
    assert_eq!(m.outcome, RunOutcome::Missed);
    assert!(m.reason.unwrap().contains("grace"));
    let r = find(ran.id.clone());
    assert_eq!(r.next_run, None, "a one-off is done");
    assert!(r.last.unwrap().started_at.is_some());
    assert_eq!(w.task(&runs.id).status, TaskStatus::Done);
    assert_eq!(
        w.task(&late.id).status,
        TaskStatus::Ready,
        "a missed run starts nothing"
    );
    w.call(Request::ScheduleDelete { schedule: ran.id })
        .unwrap();
    w.call(Request::TaskArchive {
        task: runs.id.clone(),
    })
    .unwrap();
    assert!(
        w.call(Request::TaskGet { task: runs.id })
            .unwrap_err()
            .contains("archive")
    );
}

#[test]
fn an_ended_agent_resumes_its_session_in_the_same_pane() {
    let deck = Deck::start();
    let script = "[ \"$1\" = --version ] && { echo 'fakeresume 1'; exit 0; }\n\
                  if [ \"$1\" = --resume ]; then echo \"resumed:$2\"; sleep 30; exit 0; fi\n\
                  echo first-run; exit 0\n";
    deck.harness(
        "fakeresume",
        "[run]\ninteractive = [\"fakeresume\"]\nresume = [\"fakeresume\", \"--resume\", \"{session}\"]\n",
        &[],
        script,
    );
    let mut w = deck.client(ClientKind::Window);
    let req = Request::AgentOpen(deck_proto::AgentOpen {
        harness: "fakeresume".into(),
        title: "agent".into(),
        cwd: deck.work("resume"),
        model: None,
        effort: None,
        permission: None,
        workspace: None,
    });
    let pane: PaneInfo = serde_json::from_value(w.call(req).unwrap()).unwrap();
    w.update(&pane.id, |p| p.lamp == Lamp::Ended);
    let err = w
        .call(Request::PaneResume {
            pane: pane.id.clone(),
        })
        .unwrap_err();
    assert!(err.contains("no session id"), "{err}");
    let out = hook(
        &deck,
        &pane.id,
        &["session", "--session-field", "session_id"],
        r#"{"session_id":"abc-1"}"#,
    );
    assert!(out.status.success());
    w.update(&pane.id, |p| p.session.as_deref() == Some("abc-1"));
    let back: PaneInfo = serde_json::from_value(
        w.call(Request::PaneResume {
            pane: pane.id.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (back.id.clone(), back.lamp, back.exit),
        (pane.id.clone(), Lamp::Idle, None)
    );
    let screen = w.wait_screen(&pane.id, "resumed:abc-1");
    assert!(
        screen.contains("first-run"),
        "the old output stays: {screen}"
    );
    std::thread::sleep(Duration::from_millis(1500));
    let snap = w.snapshot();
    let now = snap.panes.iter().find(|p| p.id == pane.id).unwrap();
    assert_eq!(now.lamp, Lamp::Idle, "the resumed agent runs: {now:?}");
}

#[test]
fn run_step_copies_output_and_forwards_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let out = Command::new(DECK)
        .args(["run-step", "--log"])
        .arg(&log)
        .args(["--", "sh", "-c", "echo out-line; echo err-line >&2; exit 7"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "out-line\n");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "out-line\n",
        "stderr is not logged"
    );
    assert_eq!(mode(&log), 0o600);

    // The prompt comes from a file, in place of its marker.
    let prompt = dir.path().join("prompt");
    std::fs::write(&prompt, "two words; and more").unwrap();
    let out = Command::new(DECK)
        .args(["run-step", "--log"])
        .arg(&log)
        .arg("--prompt-file")
        .arg(&prompt)
        .args([
            "--",
            "sh",
            "-c",
            "printf '[%s]' \"$1\"",
            "sh",
            "{{deck:prompt-file}}",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[two words; and more]"
    );

    // A stop signal reaches the harness, and its end is passed on.
    let mut child = Command::new(DECK)
        .args(["run-step", "--log"])
        .arg(&log)
        .args([
            "--",
            "sh",
            "-c",
            "trap 'echo got-term; exit 9' TERM; echo ready; while :; do sleep 0.1; done",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(9));
    assert!(std::fs::read_to_string(&log).unwrap().contains("got-term"));

    let out = Command::new(DECK)
        .args(["run-step", "--log"])
        .arg(&log)
        .args(["--", "/nonexistent/harness"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
}

// ---- the host: projects, workspaces, seeds, stop, doctor ----

fn as_project(v: Value) -> ProjectInfo {
    serde_json::from_value(v).unwrap()
}

fn as_workspace(v: Value) -> WorkspaceInfo {
    serde_json::from_value(v).unwrap()
}

fn stage_set(project: &ProjectId, stage: ProjectStage) -> ProjectStageSet {
    ProjectStageSet {
        project: project.clone(),
        stage,
        error: None,
        seed_commit: None,
        ecosystems: None,
    }
}

fn report(badge: SyncBadge, pending: u32, at: i64) -> SyncReport {
    SyncReport {
        badge,
        pending,
        conflicts: vec![],
        message: None,
        at,
    }
}

/// A seed as the laptop streams it: a folder, a file, a program and a link.
fn seed_tar() -> Vec<u8> {
    let header = |kind: tar::EntryType, mode: u32, size: usize| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_size(size as u64);
        h.set_mtime(1_700_000_000);
        h
    };
    let main = b"fn main() {}\n";
    let run = b"#!/bin/sh\necho hi\n";
    let mut b = tar::Builder::new(Vec::new());
    b.append_data(
        &mut header(tar::EntryType::Directory, 0o755, 0),
        "src",
        std::io::empty(),
    )
    .unwrap();
    b.append_data(
        &mut header(tar::EntryType::Regular, 0o644, main.len()),
        "src/main.rs",
        &main[..],
    )
    .unwrap();
    b.append_data(
        &mut header(tar::EntryType::Regular, 0o755, run.len()),
        "run.sh",
        &run[..],
    )
    .unwrap();
    b.append_link(
        &mut header(tar::EntryType::Symlink, 0o777, 0),
        "main-link",
        "src/main.rs",
    )
    .unwrap();
    b.into_inner().unwrap()
}

impl Deck {
    /// Make this deck the VPS of a remote deck, before deckd starts.
    fn remote(&self) {
        let out = self.command(&["host-mode", "remote"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "remote\n");
    }

    /// `deck seed-unpack` with `input` on stdin.
    fn seed_unpack(&self, project: &str, commit: &str, input: &[u8]) -> std::process::Output {
        self.seed_unpack_argv(
            &["seed-unpack", "--project", project, "--commit", commit],
            input,
        )
    }

    fn seed_unpack_argv(&self, argv: &[&str], input: &[u8]) -> std::process::Output {
        let mut child = self
            .command(argv)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // A refused run may stop reading early.
        let _ = stdin.write_all(input);
        drop(stdin);
        child.wait_with_output().unwrap()
    }
}

impl Client {
    fn add_project(&mut self, name: &str, repo: &str) -> Result<ProjectInfo, String> {
        self.call(Request::ProjectAdd(ProjectDraft {
            name: name.into(),
            repo: repo.into(),
            default_branch: "main".into(),
        }))
        .map(as_project)
    }

    fn stage(&mut self, project: &ProjectId, stage: ProjectStage) -> Result<ProjectInfo, String> {
        self.call(Request::ProjectStage(stage_set(project, stage)))
            .map(as_project)
    }

    fn make_workspace(
        &mut self,
        project: &ProjectId,
        laptop_folder: &str,
    ) -> Result<WorkspaceInfo, String> {
        self.call(Request::WorkspaceCreate(WorkspaceDraft {
            project: project.clone(),
            laptop_folder: laptop_folder.into(),
            branch: Some("cd/fix".into()),
            task: None,
        }))
        .map(as_workspace)
    }

    fn workspaces(&mut self) -> Vec<WorkspaceInfo> {
        serde_json::from_value(self.call(Request::WorkspaceList).unwrap()).unwrap()
    }

    fn projects(&mut self) -> Vec<ProjectInfo> {
        serde_json::from_value(self.call(Request::ProjectList).unwrap()).unwrap()
    }

    /// The next workspace event of any kind.
    fn workspace_event(&mut self) -> Event {
        self.event("a workspace event", |e| match &e.event {
            Event::WorkspaceUpdated(_) | Event::WorkspaceRemoved { .. } => Some(e.event.clone()),
            _ => None,
        })
    }
}

#[test]
fn version_prints_only_the_name_and_number() {
    let out = Command::new(DECK).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("deck {}\n", deck_proto::VERSION)
    );
}

#[test]
fn host_mode_sets_the_config_and_host_info_reports_it() {
    let mut deck = Deck::new();
    deck.remote();
    let config = deck.home().join("config.toml");
    assert_eq!(mode(&config), 0o600);
    assert_eq!(mode(&deck.home()), 0o700);
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("remote = true")
    );
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let info: HostInfo = serde_json::from_value(w.call(Request::HostInfo).unwrap()).unwrap();
    assert!(info.remote);
    assert_eq!(info.version, deck_proto::VERSION);
    assert!(["Linux", "Darwin"].contains(&info.os.as_str()), "{info:?}");
    assert_eq!(info.arch, std::env::consts::ARCH);
    assert_eq!(Path::new(&info.work_root), deck.work_root());
    // No DECK_ROOT and no marker: DECK_WORK stands for the root.
    assert_eq!(Path::new(&info.root), deck.work_root());
    assert!(
        !deck.work_root().exists(),
        "the work root is made when needed"
    );
}

#[test]
fn local_projects_follow_their_stages_and_use_the_laptop_folder() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let repo = deck.work("repo");
    let p = w.add_project("api", &repo).unwrap();
    assert_eq!((p.id.as_str(), p.stage), ("pr-1", ProjectStage::Added));
    w.event("the new project", |e| match &e.event {
        Event::ProjectUpdated(u) if u.id == p.id => Some(()),
        _ => None,
    });
    for twin in [repo.clone(), format!("{repo}/")] {
        let err = w.add_project("again", &twin).unwrap_err();
        assert!(err.contains("already the project pr-1"), "{err}");
    }
    let mut cli = deck.client(ClientKind::Cli);
    assert!(cli.add_project("cli", "/elsewhere").is_err(), "window only");
    assert_eq!(cli.projects().len(), 1);

    let refused = |w: &mut Client, s| w.stage(&p.id, s).unwrap_err();
    assert!(refused(&mut w, ProjectStage::Ready).contains("cannot go from Added to Ready"));
    w.stage(&p.id, ProjectStage::Checking).unwrap();
    // Local mode has no seed.
    assert!(refused(&mut w, ProjectStage::Seeding).contains("local mode"));
    let ready_err = w.make_workspace(&p.id, &deck.work("wt")).unwrap_err();
    assert!(ready_err.contains("only a Ready project"), "{ready_err}");
    let mut set = stage_set(&p.id, ProjectStage::Ready);
    set.ecosystems = Some(vec!["node".into()]);
    let ready = as_project(w.call(Request::ProjectStage(set)).unwrap());
    assert_eq!(ready.ecosystems, ["node"]);
    assert_eq!(ready.seed_folder, None);

    // The workdir is the laptop folder itself.
    let missing = format!("{repo}-gone");
    assert!(w.make_workspace(&p.id, &missing).is_err());
    let wt = deck.work("wt");
    let ws = w.make_workspace(&p.id, &wt).unwrap();
    assert_eq!(
        (ws.id.as_str(), ws.host_folder.as_str()),
        ("ws-1", wt.as_str())
    );
    assert!(matches!(w.workspace_event(), Event::WorkspaceUpdated(u) if u.id == ws.id));
    let twice = w.make_workspace(&p.id, &wt).unwrap_err();
    assert!(twice.contains("ws-1 already uses"), "{twice}");
    let err = w
        .call(Request::WorkspaceRemovePath {
            workspace: ws.id.clone(),
            path: "a.txt".into(),
        })
        .unwrap_err();
    assert!(err.contains("local mode"), "{err}");
    let err = w
        .call(Request::ProjectRemove {
            project: p.id.clone(),
        })
        .unwrap_err();
    assert!(err.contains("still has workspaces (ws-1)"), "{err}");

    // A pane in the folder keeps the workspace.
    std::fs::create_dir_all(Path::new(&wt).join("src")).unwrap();
    let pane = w
        .open(PaneKind::Shell, &format!("{wt}/src"), &["sleep", "60"])
        .unwrap();
    let remove = Request::WorkspaceRemove {
        workspace: ws.id.clone(),
    };
    let err = w.call(remove.clone()).unwrap_err();
    assert!(err.contains(&format!("pane {}", pane.id)), "{err}");
    w.call(Request::PaneClose { pane: pane.id }).unwrap();
    w.call(remove).unwrap();
    assert!(
        Path::new(&wt).join("src").is_dir(),
        "local mode never deletes the laptop's folder"
    );
    assert!(w.workspaces().is_empty());

    // Error needs a reason; Retry goes to an earlier stage, never to Ready.
    assert!(refused(&mut w, ProjectStage::Error).contains("reason"));
    let mut failed = stage_set(&p.id, ProjectStage::Error);
    failed.error = Some("pnpm is missing".into());
    let p2 = as_project(w.call(Request::ProjectStage(failed)).unwrap());
    assert_eq!(p2.error.as_deref(), Some("pnpm is missing"));
    assert!(refused(&mut w, ProjectStage::Ready).contains("Error to Ready"));
    let retried = w.stage(&p.id, ProjectStage::Checking).unwrap();
    assert_eq!(
        (retried.stage, retried.error),
        (ProjectStage::Checking, None)
    );

    w.call(Request::ProjectRemove {
        project: p.id.clone(),
    })
    .unwrap();
    w.event("the removal", |e| match &e.event {
        Event::ProjectRemoved { project } if *project == p.id => Some(()),
        _ => None,
    });
    assert!(w.projects().is_empty());
    assert!(Path::new(&repo).is_dir(), "the repo is never touched");
}

#[test]
fn remote_workspaces_copy_the_seed_and_clean_up_after_themselves() {
    let mut deck = Deck::new();
    deck.remote();
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let p = w.add_project("api", "/Users/me/api").unwrap();
    w.stage(&p.id, ProjectStage::Checking).unwrap();
    let err = w.stage(&p.id, ProjectStage::Ready).unwrap_err();
    assert!(err.contains("remote mode"), "{err}");
    w.stage(&p.id, ProjectStage::Seeding).unwrap();
    let err = w.stage(&p.id, ProjectStage::Ready).unwrap_err();
    assert!(err.contains("seed-unpack"), "{err}");

    // The seed arrives through the CLI.
    let commit = "c0ffee".repeat(6) + "abcd";
    let tar = seed_tar();
    assert!(!deck.seed_unpack("pr-x", &commit, &tar).status.success());
    assert!(!deck.seed_unpack("pr-1", "abc", &tar).status.success());
    let out = deck.seed_unpack("pr-1", &commit, &tar);
    assert!(out.status.success(), "{out:?}");
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary, serde_json::json!({"files": 3, "bytes": 31}));
    let root = deck.work_root();
    let seed = root.join("projects/pr-1/seed");
    for dir in [
        root.clone(),
        root.join("projects"),
        root.join("projects/pr-1"),
    ] {
        assert_eq!(mode(&dir), 0o700, "{}", dir.display());
    }
    assert_eq!(
        std::fs::read_to_string(seed.join("src/main.rs")).unwrap(),
        "fn main() {}\n"
    );
    assert!(mode(&seed.join("run.sh")) & 0o100 != 0);
    assert!(mode(&seed.join("src/main.rs")) & 0o111 == 0);
    assert_eq!(
        std::fs::read_to_string(root.join("projects/pr-1/seed.commit")).unwrap(),
        format!("{commit}\n")
    );
    // A stream that leaves its folder is refused and the seed stays.
    let mut bad = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_size(0);
    h.set_mode(0o777);
    bad.append_link(&mut h, "escape", "../../outside").unwrap();
    let out = deck.seed_unpack("pr-1", &commit, &bad.into_inner().unwrap());
    assert!(!out.status.success());
    assert!(seed.join("src/main.rs").is_file());

    let ready = w.stage(&p.id, ProjectStage::Ready).unwrap();
    assert_eq!(
        ready.seed_folder.as_deref().map(Path::new),
        Some(seed.as_path())
    );
    assert_eq!(ready.seed_commit.as_deref(), Some(commit.as_str()));

    // A task already names the workdir the workspace will get.
    let workdir = root.join("work/ws-1");
    let task = w.create(draft("fix", Some(workdir.to_str().unwrap()), vec![]));
    let ws = w.make_workspace(&p.id, "/Users/me/api-wt/fix").unwrap();
    assert_eq!(Path::new(&ws.host_folder), workdir);
    assert_eq!(ws.task.as_ref(), Some(&task.id));
    assert!(
        std::fs::symlink_metadata(workdir.join("main-link"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "a link in the seed stays a link"
    );
    assert_eq!(
        std::fs::read_link(workdir.join("main-link")).unwrap(),
        Path::new("src/main.rs")
    );
    assert!(mode(&workdir.join("run.sh")) & 0o100 != 0);
    assert!(matches!(w.workspace_event(), Event::WorkspaceUpdated(u) if u.id == ws.id));

    // Sync reports: only a change in more than the time tells the windows.
    let sync = |w: &mut Client, r: SyncReport| {
        w.call(Request::SyncReport {
            workspace: ws.id.clone(),
            report: r,
        })
        .unwrap();
    };
    sync(&mut w, report(SyncBadge::Syncing, 3, 10));
    match w.workspace_event() {
        Event::WorkspaceUpdated(u) => assert_eq!(u.sync.map(|s| s.pending), Some(3)),
        other => panic!("{other:?}"),
    }
    sync(&mut w, report(SyncBadge::Syncing, 3, 11));
    sync(&mut w, report(SyncBadge::Synced, 0, 12));
    match w.workspace_event() {
        Event::WorkspaceUpdated(u) => {
            assert_eq!(u.sync.map(|s| s.badge), Some(SyncBadge::Synced));
        }
        other => panic!("the report with only a new time made {other:?}"),
    }
    assert_eq!(w.workspaces()[0].sync.as_ref().map(|s| s.at), Some(12));
    let bad_report = Request::SyncReport {
        workspace: ws.id.clone(),
        report: SyncReport {
            conflicts: vec!["../x".into()],
            ..report(SyncBadge::Conflicts, 0, 13)
        },
    };
    assert!(w.call(bad_report).is_err());

    // Removing one path: never outside the workdir, never through a link.
    let outside = deck.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "mine").unwrap();
    std::os::unix::fs::symlink(&outside, workdir.join("out")).unwrap();
    let remove_path = |w: &mut Client, path: &str| {
        w.call(Request::WorkspaceRemovePath {
            workspace: ws.id.clone(),
            path: path.into(),
        })
    };
    for bad in ["../x", "/etc/passwd", "src/../../x"] {
        assert!(remove_path(&mut w, bad).is_err(), "{bad}");
    }
    let err = remove_path(&mut w, "out/keep.txt").unwrap_err();
    assert!(err.contains("symbolic link"), "{err}");
    assert!(outside.join("keep.txt").is_file());
    remove_path(&mut w, "src/main.rs").unwrap();
    assert!(!workdir.join("src/main.rs").exists());
    assert!(workdir.join("src").is_dir());
    remove_path(&mut w, "src/never-there").unwrap();

    // A pane inside keeps the workspace; its removal takes the workdir and
    // the task's baseline, and no link inside is followed.
    let baseline = deck.home().join("baselines").join(task.id.as_str());
    std::fs::create_dir_all(&baseline).unwrap();
    std::fs::write(baseline.join("f"), "x").unwrap();
    let err = w
        .call(Request::ProjectRemove {
            project: p.id.clone(),
        })
        .unwrap_err();
    assert!(err.contains("still has workspaces"), "{err}");
    let pane = w
        .open(
            PaneKind::Shell,
            workdir.join("src").to_str().unwrap(),
            &["sleep", "60"],
        )
        .unwrap();
    let remove = Request::WorkspaceRemove {
        workspace: ws.id.clone(),
    };
    let err = w.call(remove.clone()).unwrap_err();
    assert!(err.contains(&format!("pane {}", pane.id)), "{err}");
    assert!(workdir.is_dir());
    w.call(Request::PaneClose { pane: pane.id }).unwrap();
    w.call(remove).unwrap();
    assert!(matches!(
        w.workspace_event(),
        Event::WorkspaceRemoved { workspace } if workspace == ws.id
    ));
    assert!(!workdir.exists());
    assert!(!baseline.exists());
    assert!(outside.join("keep.txt").is_file());

    // The records survive a restart.
    drop(w);
    deck.stop();
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let projects = w.projects();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].stage, ProjectStage::Ready);
    w.call(Request::ProjectRemove {
        project: p.id.clone(),
    })
    .unwrap();
    assert!(!root.join("projects/pr-1").exists());
    let next = w.add_project("again", "/Users/me/api").unwrap();
    assert_eq!(next.id, ProjectId::try_from("pr-2").unwrap());
    assert!(
        w.make_workspace(&next.id, "/x").is_err(),
        "an Added project gets no workspace"
    );
    assert_eq!(
        w.workspaces().first().map(|ws| ws.id.clone()),
        None::<WorkspaceId>
    );
}

#[test]
fn harnesses_on_the_login_shell_path_are_found() {
    let mut deck = Deck::new();
    deck.harness(
        "loginonly",
        "[run]\ninteractive = [\"loginonly\"]\n",
        &[],
        "[ \"$1\" = --version ] && echo 'loginonly 2.0'\n",
    );
    let bin = deck.dir.path().join("bin/loginonly");
    let login = deck.dir.path().join("login-bin/loginonly");
    std::fs::rename(&bin, &login).unwrap();
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    // The version check has a 2 s limit; with many deckds starting at once a
    // first answer can miss it, so ask again for a few seconds.
    let end = Instant::now() + Duration::from_secs(15);
    let found = loop {
        let list: Vec<deck_proto::HarnessInfo> =
            serde_json::from_value(w.call(Request::HarnessList).unwrap()).unwrap();
        let found = list.into_iter().find(|h| h.id == "loginonly").unwrap();
        if found.version.is_some() || Instant::now() > end {
            break found;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(found.installed, "{found:?}");
    assert_eq!(found.version.as_deref(), Some("loginonly 2.0"));

    // Panes get the same PATH: the login shell's, then deckd's own.
    let pane = w
        .open(
            PaneKind::Shell,
            &deck.work("path"),
            &["sh", "-c", "echo \"P=$PATH\"; sleep 30"],
        )
        .unwrap();
    let screen = w.wait_screen(&pane.id, "P=");
    let joined: String = screen.lines().map(str::trim_end).collect();
    let login_dir = deck.dir.path().join("login-bin");
    let bin_dir = deck.dir.path().join("bin:");
    let at = |d: &Path| joined.find(d.to_str().unwrap());
    assert!(
        at(&login_dir).is_some() && at(&bin_dir).is_some(),
        "{joined}"
    );
    assert!(at(&login_dir) < at(&bin_dir), "{joined}");
}

#[test]
fn a_program_installed_after_deckd_started_is_found_and_a_missing_one_is_named() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    // deckd read the login PATH at start. Now an installer adds a folder
    // to the profile, like pnpm's setup adding ~/.local/share/pnpm.
    let late = deck.dir.path().join("late-bin");
    std::fs::create_dir_all(&late).unwrap();
    let program = late.join("latecomer");
    std::fs::write(&program, "#!/bin/sh\necho LATE-OK\nsleep 30\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        deck.dir.path().join("login-bin.extra"),
        late.to_str().unwrap(),
    )
    .unwrap();
    let pane = w
        .open(PaneKind::Shell, &deck.work("late"), &["latecomer"])
        .unwrap();
    w.wait_screen(&pane.id, "LATE-OK");

    // A program that is nowhere: a clear error, and no pane that dies at once.
    let err = w
        .open(PaneKind::Shell, &deck.work("none"), &["no-such-tool-xyz"])
        .unwrap_err();
    assert!(
        err.contains("no-such-tool-xyz is not installed on this host"),
        "{err}"
    );
    let snap: deck_proto::Snapshot =
        serde_json::from_value(w.call(Request::Snapshot).unwrap()).unwrap();
    assert_eq!(snap.panes.len(), 1, "{:?}", snap.panes);
}
#[test]
fn stop_ends_deckd_and_keeps_the_panes() {
    let mut deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let pane = w
        .open(PaneKind::Shell, &deck.work("stop"), &["sleep", "60"])
        .unwrap();
    drop(w);
    let out = deck.command(&["stop"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped deck serve"));
    let status = deck.child.take().unwrap().wait().unwrap();
    assert!(status.success(), "deck serve ended with {status}");
    let lock = std::fs::File::open(deck.home().join("run/serve.lock")).unwrap();
    assert!(
        nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusiveNonblock).is_ok(),
        "the lock is free"
    );
    assert!(
        deck.tmux(&["has-session", "-t", &format!("={}:", pane.id)])
            .status
            .success(),
        "the pane keeps running"
    );
    let again = deck.command(&["stop"]).output().unwrap();
    assert!(again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("not running"));

    // The next deckd takes the pane back.
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    assert!(w.snapshot().panes.iter().any(|p| p.id == pane.id));

    // A home with no deckd at all.
    let empty = Deck::new();
    assert!(empty.command(&["stop"]).output().unwrap().status.success());
}

#[test]
fn doctor_json_lists_checks_and_the_tools_projects_need() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let repo = deck.work("doc-repo");
    for f in ["go.sum", "package-lock.json"] {
        std::fs::write(Path::new(&repo).join(f), "").unwrap();
    }
    let go_path = deck.dir.path().join("bin/go");
    std::fs::write(&go_path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&go_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let p = w.add_project("doc", &repo).unwrap();
    w.stage(&p.id, ProjectStage::Checking).unwrap();
    let mut set = stage_set(&p.id, ProjectStage::Ready);
    set.ecosystems = Some(vec!["node".into()]);
    w.call(Request::ProjectStage(set)).unwrap();

    let out = deck.command(&["doctor", "--json"]).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    let list = v["checks"].as_array().unwrap();
    for c in list {
        let keys: Vec<&String> = c.as_object().unwrap().keys().collect();
        assert!(
            keys.iter()
                .all(|k| ["name", "level", "detail", "fix"].contains(&k.as_str())),
            "{c}"
        );
        assert!(c["name"].is_string() && c["detail"].is_string(), "{c}");
        assert!(
            ["ok", "warn", "fail"].contains(&c["level"].as_str().unwrap()),
            "{c}"
        );
        assert!(c.get("fix").is_none_or(Value::is_string), "{c}");
    }
    let find = |name: &str| -> Value {
        list.iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("no check {name} in {list:?}"))
            .clone()
    };
    for name in ["host", "tmux", "deckd", "login path", "disk"] {
        find(name);
    }
    assert_eq!(find("deckd")["level"], "ok");
    assert_eq!(find("login path")["level"], "ok");

    // The tool list, with who needs what.
    let tools: Vec<deck_proto::ToolInfo> = serde_json::from_value(v["tools"].clone()).unwrap();
    let tool = |id: &str| tools.iter().find(|t| t.id == id).unwrap().clone();
    assert!(tool("tmux").found && tool("tmux").required);
    assert_eq!(tool("node").needed_by, ["doc"]);
    let go = tool("go");
    assert_eq!(go.path.as_deref(), Some(go_path.to_str().unwrap()));
    assert_eq!(go.needed_by, ["doc"]);
}

// ---- the root: tools, installs, the sweep, uninstall ----

/// Set the modification time of `path` (a file or a folder) `secs` ago.
fn age(path: &Path, secs: u64) {
    let t = std::time::SystemTime::now() - Duration::from_secs(secs);
    std::fs::File::open(path).unwrap().set_modified(t).unwrap();
}

fn executable(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn tools(w: &mut Client) -> Vec<deck_proto::ToolInfo> {
    serde_json::from_value(w.call(Request::HostTools).unwrap()).unwrap()
}

#[test]
fn run_steps_stop_at_the_first_failure_with_its_code() {
    let deck = Deck::new();
    let never = deck.dir.path().join("never");
    let script = deck.dir.path().join("install-x.sh");
    std::fs::write(&script, "#!/bin/sh\n").unwrap();
    let out = deck
        .command(&[
            "run-steps",
            "--remove",
            script.to_str().unwrap(),
            "--",
            "true",
            "--",
            "sh",
            "-c",
            "exit 3",
            "--",
            "touch",
            never.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("[1/3] true"), "{text}");
    assert!(text.contains("[2/3] sh -c 'exit 3'"), "{text}");
    assert!(
        text.contains("step 2 of 3 failed with exit code 3"),
        "{text}"
    );
    assert!(!text.contains("[3/3]"), "{text}");
    assert!(!never.exists(), "no step runs after a failure");
    assert!(!script.exists(), "the download is removed");

    let ok = deck
        .command(&["run-steps", "--", "true", "--", "true"])
        .output()
        .unwrap();
    assert!(ok.status.success(), "{ok:?}");
    assert!(String::from_utf8_lossy(&ok.stdout).contains("done"));
}

#[test]
fn a_tool_installs_into_the_root_in_a_visible_pane_and_is_then_found() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let root = deck.work_root();
    let tools_bin = root.join("tools/bun/bin/bun");

    // The downloader: a curl that serves https URLs from files of this
    // test, so nothing comes from the network.
    let fixture = deck.dir.path().join("fixtures/bun-install.sh");
    std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
    std::fs::write(
        &fixture,
        "set -e\nmkdir -p \"$BUN_INSTALL/bin\"\nprintf '#!/bin/sh\\necho 1.3.0\\n' > \"$BUN_INSTALL/bin/bun\"\nchmod 755 \"$BUN_INSTALL/bin/bun\"\necho FAKE-BUN-INSTALLED\n",
    )
    .unwrap();
    executable(
        &deck.dir.path().join("login-bin/curl"),
        &format!(
            "#!/bin/sh\nout=\nurl=\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) out=\"$2\"; shift 2;; --proto|--proto-redir) shift 2;; -*) shift;; *) url=\"$1\"; shift;; esac; done\n\
             case \"$url\" in https://bun.sh/install) cp {} \"$out\";; *) echo \"no fake for $url\" >&2; exit 22;; esac\n",
            fixture.display()
        ),
    );

    let before = tools(&mut w);
    let bun = before.iter().find(|t| t.id == "bun").unwrap();
    assert_ne!(bun.path.as_deref(), Some(tools_bin.to_str().unwrap()));
    let how = bun.install.as_ref().unwrap();
    assert_eq!(how.kind, deck_proto::InstallKind::Script);
    assert!(how.shown.contains("https://bun.sh/install"), "{how:?}");
    assert!(
        how.shown.contains(root.join("tools/bun").to_str().unwrap()),
        "{how:?}"
    );

    let pane: PaneInfo =
        serde_json::from_value(w.call(Request::ToolInstall { tool: "bun".into() }).unwrap())
            .unwrap();
    assert_eq!(pane.title, "install · bun");
    assert_eq!(pane.kind, PaneKind::Shell);
    let screen = w.wait_screen(&pane.id, "done");
    assert!(screen.contains("FAKE-BUN-INSTALLED"), "{screen}");
    assert!(screen.contains("https://bun.sh/install"), "{screen}");
    let ended = w.update(&pane.id, |p| p.lamp != Lamp::Running);
    assert_eq!((ended.lamp, ended.exit), (Lamp::Ended, Some(0)));
    assert!(
        !root.join("tmp/install-bun.sh").exists(),
        "the script is removed after it ran"
    );

    // The version check has a 2 s limit; under a full parallel test run the
    // first answer can miss it, so ask again for a few seconds.
    let end = Instant::now() + Duration::from_secs(15);
    let bun = loop {
        let after = tools(&mut w);
        let bun = after.into_iter().find(|t| t.id == "bun").unwrap();
        if bun.version.is_some() || Instant::now() > end {
            break bun;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(bun.found, "{bun:?}");
    assert_eq!(bun.path.as_deref(), Some(tools_bin.to_str().unwrap()));
    assert_eq!(bun.version.as_deref(), Some("1.3.0"));
    // Panes find it too: the runtimes under the root come first on PATH.
    // A pane that ends at once may lose its output, so this one waits.
    let shell = w
        .open(
            PaneKind::Shell,
            &deck.work("use-bun"),
            &["sh", "-c", "bun; sleep 30"],
        )
        .unwrap();
    w.wait_screen(&shell.id, "1.3.0");

    // A failing installer shows its failure in the pane and leaves no script.
    let err = w
        .call(Request::ToolInstall { tool: "mvn".into() })
        .unwrap_err();
    assert!(err.contains("cannot install"), "{err}");
    let err = w
        .call(Request::ToolInstall {
            tool: "../x".into(),
        })
        .unwrap_err();
    assert!(err.contains("tool"), "{err}");
    let pane: PaneInfo = serde_json::from_value(
        w.call(Request::ToolInstall {
            tool: "pnpm".into(),
        })
        .unwrap(),
    )
    .unwrap();
    let failed = w.update(&pane.id, |p| p.lamp != Lamp::Running);
    assert_eq!((failed.lamp, failed.exit), (Lamp::Error, Some(22)));
    assert!(
        w.capture(&pane.id)
            .contains("no fake for https://get.pnpm.io/install.sh")
    );
    assert!(!root.join("tmp/install-pnpm.sh").exists());
}

#[test]
fn a_cut_seed_is_refused_and_a_seed_from_no_commit_drops_the_old_commit() {
    let mut deck = Deck::new();
    deck.remote();
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let p = w.add_project("api", "/Users/me/api").unwrap();
    w.stage(&p.id, ProjectStage::Checking).unwrap();
    w.stage(&p.id, ProjectStage::Seeding).unwrap();
    let commit = "c0ffee".repeat(6) + "abcd";
    assert!(
        deck.seed_unpack("pr-1", &commit, &seed_tar())
            .status
            .success()
    );
    let root = deck.work_root();
    let seed = root.join("projects/pr-1/seed");
    let commit_file = root.join("projects/pr-1/seed.commit");

    // The laptop stopped after the folder and the first file: the stream
    // ends between two entries, without tar's end blocks.
    let other = "beef".repeat(10);
    let cut = &seed_tar()[..3 * 512];
    let out = deck.seed_unpack("pr-1", &other, cut);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ends early"),
        "{out:?}"
    );
    assert!(seed.join("run.sh").is_file(), "the whole old seed stays");
    assert_eq!(
        std::fs::read_to_string(&commit_file).unwrap(),
        format!("{commit}\n")
    );

    // A repo with no commits yet seeds an empty folder with no commit.
    let empty = tar::Builder::new(Vec::new()).into_inner().unwrap();
    let out = deck.seed_unpack_argv(&["seed-unpack", "--project", "pr-1"], &empty);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read_dir(&seed).unwrap().count(), 0);
    assert!(!commit_file.exists());
    let ready = w.stage(&p.id, ProjectStage::Ready).unwrap();
    assert_eq!(ready.seed_commit, None);
    assert_eq!(
        ready.seed_folder.as_deref().map(Path::new),
        Some(seed.as_path())
    );
}

#[test]
fn the_sweep_lists_leftovers_deletes_only_listed_paths_and_refuses_a_used_one() {
    let mut deck = Deck::new();
    deck.remote();
    deck.serve();
    let mut w = deck.client(ClientKind::Window);
    let p = w.add_project("api", &deck.work("api-repo")).unwrap();
    w.stage(&p.id, ProjectStage::Checking).unwrap();
    w.stage(&p.id, ProjectStage::Seeding).unwrap();
    let commit = "c0ffee".repeat(6) + "abcd";
    assert!(
        deck.seed_unpack("pr-1", &commit, &seed_tar())
            .status
            .success()
    );
    w.stage(&p.id, ProjectStage::Ready).unwrap();
    let ws = w.make_workspace(&p.id, "/Users/me/api-wt/a").unwrap();
    let root = deck.work_root();
    let workdir = root.join("work/ws-1");
    assert_eq!(Path::new(&ws.host_folder), workdir);

    // An orphan workdir, a dead copy, an install download, and the
    // workspace's workdir unused for 8 days.
    let orphan = root.join("work/ws-9");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("left.txt"), "left behind").unwrap();
    let half = root.join("work/.ws-7.tmp");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("x"), "half").unwrap();
    age(&half, 2 * 3600);
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    std::fs::write(root.join("tmp/install-x.sh"), "#!/bin/sh\n").unwrap();
    age(&workdir, 8 * 86_400);

    let list: Vec<deck_proto::SweepItem> =
        serde_json::from_value(w.call(Request::SweepList).unwrap()).unwrap();
    let kind = |path: &str| list.iter().find(|i| i.path == path).map(|i| i.kind);
    assert_eq!(
        kind("work/ws-9"),
        Some(deck_proto::SweepKind::Workdir),
        "{list:?}"
    );
    assert_eq!(kind("work/.ws-7.tmp"), Some(deck_proto::SweepKind::Temp));
    assert_eq!(kind("tmp/install-x.sh"), Some(deck_proto::SweepKind::Temp));
    assert_eq!(kind("work/ws-1"), Some(deck_proto::SweepKind::IdleWorkdir));
    assert_eq!(kind("projects/pr-1"), None, "the project's seed stays");
    let orphan_item = list.iter().find(|i| i.path == "work/ws-9").unwrap();
    assert_eq!(orphan_item.bytes, 11);

    // A pane that starts in the orphan after the list keeps it.
    let pane = w
        .open(PaneKind::Shell, orphan.to_str().unwrap(), &["sleep", "30"])
        .unwrap();
    let delete = |w: &mut Client, paths: &[&str]| {
        w.call(Request::SweepDelete {
            paths: paths.iter().map(|p| p.to_string()).collect(),
        })
    };
    let err = delete(&mut w, &["work/.ws-7.tmp", "work/ws-9"]).unwrap_err();
    assert!(
        err.contains("work/ws-9 is not on the clean-up list"),
        "{err}"
    );
    assert!(
        orphan.join("left.txt").exists() && half.exists(),
        "nothing went"
    );
    for bad in [&["../x"][..], &[], &["/etc"]] {
        assert!(delete(&mut w, bad).is_err(), "{bad:?}");
    }
    assert!(delete(&mut w, &["work/ws-5"]).is_err(), "never listed");

    // Listed paths go, and nothing else; the idle workdir takes its workspace.
    let freed = delete(&mut w, &["work/.ws-7.tmp", "work/ws-1"]).unwrap();
    assert!(freed.as_u64().unwrap() > 0, "{freed}");
    assert!(!half.exists() && !workdir.exists());
    assert!(orphan.join("left.txt").exists());
    assert!(root.join("tmp/install-x.sh").exists());
    assert!(root.join("projects/pr-1/seed").is_dir());
    w.event("the workspace removed", |e| match &e.event {
        Event::WorkspaceRemoved { workspace } if *workspace == ws.id => Some(()),
        _ => None,
    });
    assert!(w.workspaces().is_empty());

    // Once its pane is closed, the orphan can go.
    w.call(Request::PaneClose { pane: pane.id }).unwrap();
    assert_eq!(delete(&mut w, &["work/ws-9"]).unwrap().as_u64(), Some(11));
    assert!(!orphan.exists());
}

#[test]
fn uninstall_refuses_a_root_without_the_marker_and_deletes_a_marked_one() {
    let mut deck = Deck::start();
    let me = deck.dir.path().join("me");
    let root = deck.dir.path().join("deckroot");
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::write(root.join("notes.txt"), "mine").unwrap();
    std::fs::create_dir_all(me.join(".mutagen/agents")).unwrap();
    let uninstall = |args: &[&str]| {
        let mut all = vec!["uninstall"];
        all.extend_from_slice(args);
        deck.command(&all)
            .env("DECK_ROOT", &root)
            .env("HOME", &me)
            .output()
            .unwrap()
    };

    let out = uninstall(&["--yes"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(".cyberspace-root"), "{err}");
    assert!(root.join("notes.txt").exists() && deck.sock().exists());

    std::fs::write(root.join(".cyberspace-root"), "cyberspace\n").unwrap();
    let out = uninstall(&[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--yes"));
    assert!(root.exists());

    // A pane that still runs keeps everything.
    let mut w = deck.client(ClientKind::Window);
    let pane = w
        .open(PaneKind::Shell, &deck.work("busy"), &["sleep", "30"])
        .unwrap();
    let out = uninstall(&["--yes"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("still run"));
    w.call(Request::PaneClose { pane: pane.id }).unwrap();
    drop(w);

    let out = uninstall(&["--yes", "--mutagen"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("stopped deck serve"), "{text}");
    assert!(!root.exists());
    assert!(!me.join(".mutagen").exists());
    assert!(me.is_dir(), "your home stays");
    let status = deck.child.take().unwrap().wait().unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn an_old_home_moves_into_the_root_when_the_deck_first_uses_it() {
    let deck = Deck::new();
    let me = deck.dir.path().join("me");
    let root = me.join("cyberspace");
    let old = me.join(".cyberspace");
    std::fs::create_dir_all(old.join("tasks/T-3")).unwrap();
    std::fs::write(old.join("config.toml"), "[queue]\nconcurrency = 2\n").unwrap();
    let host_mode = || {
        deck.command(&["host-mode", "remote"])
            .env_remove("DECK_HOME")
            .env_remove("DECK_WORK")
            .env("DECK_ROOT", &root)
            .env("HOME", &me)
            .output()
            .unwrap()
    };
    let out = host_mode();
    assert!(out.status.success(), "{out:?}");
    assert!(!old.exists());
    let config = std::fs::read_to_string(root.join("home/config.toml")).unwrap();
    assert!(
        config.contains("concurrency = 2") && config.contains("remote = true"),
        "{config}"
    );
    assert!(root.join("tasks/T-3").is_dir());

    // An old home that comes back is left alone.
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("config.toml"), "old").unwrap();
    assert!(host_mode().status.success());
    assert_eq!(
        std::fs::read_to_string(old.join("config.toml")).unwrap(),
        "old"
    );
    assert!(
        std::fs::read_to_string(root.join("home/config.toml"))
            .unwrap()
            .contains("concurrency = 2")
    );
}

#[test]
fn a_window_another_program_adds_to_a_pane_takes_no_keys_or_screen() {
    let deck = Deck::start();
    let mut w = deck.client(ClientKind::Window);
    let pane = w
        .open(
            PaneKind::Shell,
            &deck.work("windows"),
            &["sh", "-c", "echo first-pane; exec cat"],
        )
        .unwrap();
    w.wait_screen(&pane.id, "first-pane");
    // It becomes the session's current window.
    deck.tmux(&[
        "new-window",
        "-t",
        &format!("={}:", pane.id),
        "sh",
        "-c",
        "echo other-window; exec cat",
    ]);
    w.call(Request::PanePaste {
        pane: pane.id.clone(),
        text: "typed-here".into(),
        enter: true,
    })
    .unwrap();
    let screen = w.wait_screen(&pane.id, "typed-here");
    assert!(!screen.contains("other-window"), "{screen}");
    let other = deck.tmux(&["capture-pane", "-p", "-t", &format!("={}:", pane.id)]);
    let other = String::from_utf8_lossy(&other.stdout);
    assert!(
        other.contains("other-window") && !other.contains("typed-here"),
        "{other}"
    );
    // The pane still runs: its lamp follows the pane the deck started.
    let snap = w.snapshot();
    let p = snap.panes.iter().find(|p| p.id == pane.id).unwrap();
    assert_eq!(p.lamp, Lamp::Running);
}

/// The tmux pane deckd recorded for a deck pane, as `deck pane-attach` asks.
fn recorded_pane(deck: &Deck, pane: &PaneId) -> String {
    let mut cli = deck.client(ClientKind::Cli);
    let v = cli.call(Request::PaneTmux { pane: pane.clone() }).unwrap();
    let id = v[1].as_str().unwrap().to_owned();
    assert!(id.starts_with('%'), "{id}");
    id
}

/// A session of another program, made before the deck's panes so its pane
/// has a lower id than theirs. Answers its pane id.
fn intruder(deck: &Deck, name: &str, text: &str) -> String {
    let out = deck.tmux(&[
        "new-session",
        "-d",
        "-s",
        name,
        "-P",
        "-F",
        "#{pane_id}",
        "sh",
        "-c",
        &format!("echo {text}; exec cat"),
    ]);
    let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(id.starts_with('%'), "{id}");
    id
}

fn tmux_line(deck: &Deck, args: &[&str]) -> String {
    String::from_utf8_lossy(&deck.tmux(args).stdout)
        .trim()
        .to_owned()
}

/// Wait for a file the test makes, so a pane program can pause between steps.
fn wait_file(path: &Path) {
    wait_for(&format!("{}", path.display()), || {
        path.exists().then_some(())
    });
}

/// A file a pane program writes, once it is there.
fn read_step(dir: &Path, name: &str) -> String {
    let path = dir.join(name);
    wait_for(&format!("{}", path.display()), || {
        std::fs::read_to_string(&path)
            .ok()
            .filter(|t| !t.is_empty())
    })
}

/// A pane voice extension's hello.
fn voice_hello(pane: &PaneId) -> Hello {
    let mut h = Hello::new(ClientKind::PaneExt);
    h.pane = Some(pane.clone());
    h
}

/// deckd's socket, the pane, and the test's step folder, from a pane
/// program's env.
fn voice_env() -> (PathBuf, PaneId, PathBuf) {
    let sock = PathBuf::from(std::env::var("DECK_SOCK").unwrap());
    let pane = PaneId::try_from(std::env::var("DECK_PANE").unwrap().as_str()).unwrap();
    let dir = PathBuf::from(std::env::var("FAKE_VOICE_DIR").unwrap());
    (sock, pane, dir)
}

/// Run `fake_voice_try` as a child of this process: a tool the program
/// runs. `own_group` puts it in a process group of its own (a background
/// job); `take_front` makes it take the front of the terminal too.
fn try_child(label: &str, pane: &PaneId, own_group: bool, take_front: bool) {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--exact",
        "fake_voice_try",
        "--nocapture",
        "--test-threads=1",
    ])
    .env_remove("FAKE_VOICE")
    .env("FAKE_TRY", label)
    .env("FAKE_TRY_PANE", pane.as_str());
    if own_group {
        c.process_group(0);
    }
    if take_front {
        c.env("FAKE_TRY_FRONT", "1");
    }
    assert!(c.status().unwrap().success());
}

/// Not a test on its own: a process that tries to link to `FAKE_TRY_PANE`
/// and writes `ok=<linked>` to the file `FAKE_TRY` in `FAKE_VOICE_DIR`.
/// With `FAKE_TRY_FRONT` it first takes the front of its terminal, as a
/// tool can that blocks SIGTTOU, and gives it back after. With
/// `FAKE_TRY_LOOP` it tries for 4 s.
#[test]
fn fake_voice_try() {
    use nix::sys::signal::{SigSet, SigmaskHow, sigprocmask};
    use nix::unistd::{getpgrp, tcgetpgrp, tcsetpgrp};
    let Some(label) = std::env::var_os("FAKE_TRY") else {
        return;
    };
    let sock = PathBuf::from(std::env::var("DECK_SOCK").unwrap());
    let dir = PathBuf::from(std::env::var("FAKE_VOICE_DIR").unwrap());
    let pane = std::env::var("FAKE_TRY_PANE")
        .or_else(|_| std::env::var("DECK_PANE"))
        .unwrap();
    let pane = PaneId::try_from(pane.as_str()).unwrap();
    let mut back = None;
    if std::env::var_os("FAKE_TRY_FRONT").is_some() {
        let mut ttou = SigSet::empty();
        ttou.add(Signal::SIGTTOU);
        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&ttou), None).unwrap();
        back = Some(tcgetpgrp(std::io::stdin()).unwrap());
        tcsetpgrp(std::io::stdin(), getpgrp()).unwrap();
    }
    let end = Instant::now() + Duration::from_secs(8);
    let looping = std::env::var_os("FAKE_TRY_LOOP").is_some();
    let ok = loop {
        // With FAKE_TRY_LOOP it may start while deckd is away.
        let up = UnixStream::connect(&sock).is_ok();
        let ok = up && Client::connect(&sock, voice_hello(&pane)).1.ok;
        if ok || !looping || Instant::now() > end {
            break ok;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    if let Some(pgid) = back {
        tcsetpgrp(std::io::stdin(), pgid).unwrap();
    }
    std::fs::write(dir.join(label), format!("ok={ok}")).unwrap();
    if std::env::var_os("FAKE_TRY_HOLD").is_some() {
        std::thread::sleep(Duration::from_secs(30));
    }
}

/// Not a test on its own: a shell pane runs this as a job, in the front
/// of its terminal, as omp started from the shell runs (SPEC 13.8). It
/// writes what the test needs to its step folder, and waits for the
/// test's files between steps.
#[test]
fn fake_voice_program() {
    if std::env::var_os("FAKE_VOICE").is_none() {
        return;
    }
    let (sock, pane, dir) = voice_env();
    let step = |name: &str, text: String| std::fs::write(dir.join(name), text).unwrap();
    step("pid", std::process::id().to_string());
    // Tools it runs: in its own process group, a background job, and a
    // tool that takes the front of the terminal. None may link.
    try_child("child", &pane, false, false);
    try_child("bg", &pane, true, false);
    try_child("intruder", &pane, true, true);

    let (mut ext, answer) = Client::connect(&sock, voice_hello(&pane));
    assert!(answer.ok, "{answer:?}");
    ext.call(Request::PaneVoiceRegister { supported: true })
        .unwrap();
    let (_second, second) = Client::connect(&sock, voice_hello(&pane));
    step("second", format!("ok={}", second.ok));

    wait_file(&dir.join("go-ask"));
    step("ask1", format!("{:?}", ext.call(Request::PaneVoiceAsk)));
    step("ask1b", format!("{:?}", ext.call(Request::PaneVoiceAsk)));
    let (call, offer) = ext.event("an offer", |e| match &e.event {
        Event::PaneVoiceOffer { call, sdp_offer } => Some((call.clone(), sdp_offer.clone())),
        _ => None,
    });
    ext.call(Request::PaneVoicePhase {
        call: "c0000000000000000".into(),
        phase: PaneVoicePhase::Speaking,
    })
    .unwrap();
    ext.call(Request::PaneVoiceAnswer {
        call: call.clone(),
        sdp_answer: "v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\ns=fake answer\r\n".into(),
    })
    .unwrap();
    ext.call(Request::PaneVoicePhase {
        call: call.clone(),
        phase: PaneVoicePhase::Listening,
    })
    .unwrap();
    ext.call(Request::PaneVoiceTranscript {
        call: call.clone(),
        transcript: PaneVoiceTranscript {
            role: PaneVoiceRole::You,
            text: "hello\u{1b}[2J agent".into(),
            r#final: true,
        },
    })
    .unwrap();
    step("offer", format!("ok={}", offer.contains("o=- 1 1")));
    let reason = ext.event("the hang-up", |e| match &e.event {
        Event::PaneVoiceHangup { call: c, reason } if *c == call => Some(reason.clone()),
        _ => None,
    });
    step("hangup", format!("{reason:?}"));
    step("ask2", format!("{:?}", ext.call(Request::PaneVoiceAsk)));
    // The test stops this process now (Ctrl-Z): its shell takes the front
    // back, and the window's offer is refused.
    let why = ext.event("the ask's end", |e| match &e.event {
        Event::PaneVoiceDeclined { why } => Some(why.clone()),
        _ => None,
    });
    step("declined", why);
    // An ask that got no call: the next one must wait.
    step("ask3", format!("{:?}", ext.call(Request::PaneVoiceAsk)));
    std::thread::sleep(Duration::from_secs(30));
}

/// Not a test on its own: an agent pane runs this as its program, as
/// deckd starts omp. It links, registers and answers one offer.
#[test]
fn fake_voice_agent() {
    if std::env::var_os("FAKE_VOICE_AGENT").is_none() {
        return;
    }
    let (sock, pane, dir) = voice_env();
    let (mut ext, answer) = Client::connect(&sock, voice_hello(&pane));
    assert!(answer.ok, "{answer:?}");
    ext.call(Request::PaneVoiceRegister { supported: true })
        .unwrap();
    std::fs::write(dir.join("linked"), "").unwrap();
    wait_file(&dir.join("go-ask"));
    ext.call(Request::PaneVoiceAsk).unwrap();
    let call = ext.event("an offer", |e| match &e.event {
        Event::PaneVoiceOffer { call, .. } => Some(call.clone()),
        _ => None,
    });
    ext.call(Request::PaneVoiceAnswer {
        call,
        sdp_answer: "v=0\r\ns=agent answer\r\n".into(),
    })
    .unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// Wait for a file a pane program makes, empty or not.
fn read_step_file(dir: &Path, name: &str) {
    wait_file(&dir.join(name));
}

/// Not a test on its own: an agent pane runs this as its program. It links
/// and registers, and links again each time deckd comes back, writing
/// `linked-<n>` each time.
#[test]
fn fake_voice_relink() {
    use std::io::ErrorKind;
    if std::env::var_os("FAKE_VOICE_RELINK").is_none() {
        return;
    }
    let (sock, pane, dir) = voice_env();
    for n in 1..10 {
        let end = Instant::now() + Duration::from_secs(20);
        let mut ext = loop {
            if UnixStream::connect(&sock).is_ok() {
                let (c, answer) = Client::connect(&sock, voice_hello(&pane));
                if answer.ok {
                    break c;
                }
            }
            assert!(Instant::now() < end, "no link {n}");
            std::thread::sleep(Duration::from_millis(200));
        };
        ext.call(Request::PaneVoiceRegister { supported: true })
            .unwrap();
        std::fs::write(dir.join(format!("linked-{n}")), "").unwrap();
        // Until deckd goes away.
        let mut line = String::new();
        loop {
            line.clear();
            match ext.reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
    }
}

#[test]
fn a_restarted_deckd_trusts_a_pane_for_voice_only_when_its_stored_process_still_runs() {
    let mut deck = Deck::new();
    deck.remote();
    deck.serve();
    let steps = deck.dir.path().join("steps");
    std::fs::create_dir_all(&steps).unwrap();
    let exe = std::env::current_exe().unwrap();
    deck.harness(
        "fakerelink",
        "[run]\ninteractive = [\"fakerelink\"]\n",
        &[],
        &format!(
            "FAKE_VOICE_RELINK=1 FAKE_VOICE_DIR='{}' exec '{}' --exact fake_voice_relink --nocapture --test-threads=1\n",
            steps.display(),
            exe.display()
        ),
    );
    let mut w = deck.client(ClientKind::Window);
    let req = Request::AgentOpen(deck_proto::AgentOpen {
        harness: "fakerelink".into(),
        title: "T-4".into(),
        cwd: deck.work("relink"),
        model: None,
        effort: None,
        permission: Some(PermissionLevel::Normal),
        workspace: None,
    });
    let pane: PaneInfo = serde_json::from_value(w.call(req).unwrap()).unwrap();
    read_step_file(&steps, "linked-1");
    let recorded = recorded_pane(&deck, &pane.id);
    drop(w);

    // A plain restart: the stored process still runs, so it links again.
    deck.stop();
    deck.serve();
    read_step_file(&steps, "linked-2");

    // Another program replaces the agent while deckd is down. The new
    // process is the pane's root and in the front, yet when deckd comes
    // back it is not the process deckd stored: voice is off, and it never
    // links.
    deck.stop();
    let sock = deck.sock();
    let out = deck.tmux(&[
        "respawn-pane",
        "-k",
        "-t",
        &recorded,
        "-e",
        "FAKE_TRY=respawned",
        "-e",
        "FAKE_TRY_LOOP=1",
        "-e",
        "FAKE_TRY_HOLD=1",
        "-e",
        &format!("FAKE_TRY_PANE={}", pane.id),
        "-e",
        &format!("FAKE_VOICE_DIR={}", steps.display()),
        "-e",
        &format!("DECK_SOCK={}", sock.display()),
        "--",
        &exe.to_string_lossy(),
        "--exact",
        "fake_voice_try",
        "--nocapture",
        "--test-threads=1",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    deck.serve();
    assert_eq!(read_step(&steps, "respawned"), "ok=false");
    let log = std::fs::read_to_string(deck.home().join("logs/serve.log")).unwrap();
    assert!(log.contains("a process the deck did not start"), "{log}");
    let mut w = deck.client(ClientKind::Window);
    let snap = w.snapshot();
    assert!(!snap.panes.iter().find(|p| p.id == pane.id).unwrap().voice);

    // The revocation is stored: it holds after one more restart.
    deck.stop();
    deck.serve();
    let db = rusqlite::Connection::open(deck.home().join("deck.db")).unwrap();
    let revoked: bool = db
        .query_row(
            "SELECT voice_revoked FROM pane WHERE id = ?1",
            [pane.id.number() as i64],
            |r| r.get(0),
        )
        .unwrap();
    assert!(revoked);
}

#[test]
fn a_laptop_deck_links_no_pane_voice() {
    let deck = Deck::start();
    let steps = deck.dir.path().join("steps");
    std::fs::create_dir_all(&steps).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut w = deck.client(ClientKind::Window);
    // The pane's own root process, in the front of its terminal: a remote
    // deck would link it.
    let cmd = format!(
        "FAKE_TRY=local FAKE_TRY_HOLD=1 FAKE_VOICE_DIR='{}' exec '{}' --exact fake_voice_try --nocapture --test-threads=1",
        steps.display(),
        exe.display()
    );
    w.open(PaneKind::Shell, &deck.work("local"), &["sh", "-c", &cmd])
        .unwrap();
    assert_eq!(read_step(&steps, "local"), "ok=false");
    let log = std::fs::read_to_string(deck.home().join("logs/serve.log")).unwrap();
    assert!(log.contains("remote deck only"), "{log}");
}

/// The front process group of a process's terminal, from `ps`.
fn front_group(pid: &str) -> String {
    let out = Command::new("ps")
        .args(["-o", "tpgid=", "-p", pid])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn only_the_front_program_of_a_shell_pane_gets_voice_and_it_is_checked_again_at_each_offer() {
    let deck = Deck::start_remote();
    let steps = deck.dir.path().join("steps");
    std::fs::create_dir_all(&steps).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut w = deck.client(ClientKind::Window);
    // What the program says reaches only the window that started the call.
    let mut other = deck.client(ClientKind::Window);
    // You type the program's command in an interactive shell, which runs
    // it as a job in the front of its terminal, as you run omp in a shell
    // pane.
    let pane = w
        .open(
            PaneKind::Shell,
            &deck.work("shellvoice"),
            &["env", "ENV=/dev/null", "sh", "-i"],
        )
        .unwrap();
    w.call(Request::PanePaste {
        pane: pane.id.clone(),
        text: format!(
            "FAKE_VOICE=1 FAKE_VOICE_DIR='{}' '{}' --exact fake_voice_program --nocapture --test-threads=1",
            steps.display(),
            exe.display()
        ),
        enter: true,
    })
    .unwrap();

    // A tool of the program, a background job and a tool that took the
    // front of the terminal are refused; the last one warns the window.
    assert_eq!(read_step(&steps, "child"), "ok=false");
    assert_eq!(read_step(&steps, "bg"), "ok=false");
    assert_eq!(read_step(&steps, "intruder"), "ok=false");

    let warning = w.event("a warning", |e| match &e.event {
        Event::Notice { level, text } if *level == NoticeLevel::Warning => Some(text.clone()),
        _ => None,
    });
    assert!(
        warning.contains(pane.id.as_str()) && warning.contains("refused"),
        "{warning}"
    );

    // The program in the front links: one link per pane.
    w.update(&pane.id, |p| p.voice);
    assert_eq!(read_step(&steps, "second"), "ok=false");

    // The process of another pane, and one in a window another program
    // adds to the pane's session, are refused for this pane.
    let try_cmd = |label: &str| {
        format!(
            "FAKE_TRY={label} FAKE_TRY_PANE={} FAKE_TRY_HOLD=1 FAKE_VOICE_DIR='{}' exec '{}' --exact fake_voice_try --nocapture --test-threads=1",
            pane.id,
            steps.display(),
            exe.display()
        )
    };
    w.open(
        PaneKind::Shell,
        &deck.work("otherpane"),
        &["sh", "-c", &try_cmd("otherpane")],
    )
    .unwrap();
    assert_eq!(read_step(&steps, "otherpane"), "ok=false");
    let sock = deck.sock();
    let window = tmux_line(
        &deck,
        &[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{window_id}",
            "-t",
            &format!("={}:", pane.id),
            "-e",
            &format!("DECK_SOCK={}", sock.display()),
            "sh",
            "-c",
            &try_cmd("window"),
        ],
    );
    assert!(window.starts_with('@'), "{window}");
    assert_eq!(read_step(&steps, "window"), "ok=false");
    deck.tmux(&["kill-window", "-t", &window]);
    // The test process is not in any pane.
    let (_c, outside) = Client::connect(&deck.sock(), voice_hello(&pane.id));
    assert!(!outside.ok);

    // The window cannot start a call nobody asked for.
    let offer = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\n";
    let start = |w: &mut Client| {
        w.call(Request::PaneVoiceStart {
            pane: pane.id.clone(),
            sdp_offer: offer.into(),
        })
    };
    assert!(start(&mut w).unwrap_err().contains("does not ask"));

    // `/live`: the windows hear the ask; a second ask is refused.
    std::fs::write(steps.join("go-ask"), "").unwrap();
    let asking = |want: bool| {
        let id = pane.id.clone();
        move |e: &EventFrame| match &e.event {
            Event::PaneVoiceRequest {
                pane: p,
                asking,
                click,
                program,
            } if *p == id && *asking == want => Some((*click, program.clone())),
            _ => None,
        }
    };
    // In a plain terminal every call needs your click, and the ask names
    // the program that asks.
    let (click, program) = w.event("the ask", asking(true));
    assert!(click, "a shell pane's ask needs a click");
    let name = exe.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        program.as_deref().is_some_and(|p| p.ends_with(&name)),
        "{program:?}"
    );
    assert_eq!(read_step(&steps, "ask1"), "Ok(Null)");
    assert!(read_step(&steps, "ask1b").contains("asks already"));

    // The call: the offer reaches the program and its answer comes back.
    let call: PaneVoiceCall = serde_json::from_value(start(&mut w).unwrap()).unwrap();
    assert!(call.sdp_answer.contains("fake answer"), "{call:?}");
    w.event("the ask's end", asking(false));
    let pick = |want: fn(&PaneVoiceUpdate) -> bool| {
        let id = call.call.clone();
        move |e: &EventFrame| match &e.event {
            Event::PaneVoice(u) if u.call == id && want(u) => Some(u.clone()),
            _ => None,
        }
    };
    w.event(
        "the listening phase",
        pick(|u| u.phase == Some(PaneVoicePhase::Listening)),
    );
    let said = w.event("a transcript", pick(|u| u.transcript.is_some()));
    assert_eq!(said.transcript.unwrap().text, "hello[2J agent");
    assert!(
        !w.events.iter().any(|e| matches!(&e.event,
            Event::PaneVoice(u) if u.phase == Some(PaneVoicePhase::Speaking))),
        "a phase for another call is dropped"
    );
    assert_eq!(read_step(&steps, "offer"), "ok=true");
    other.call(Request::Ping).unwrap();
    assert!(
        !other
            .events
            .iter()
            .any(|e| matches!(&e.event, Event::PaneVoice(_))),
        "{:?}",
        other.events
    );

    // You end the call: the program hangs up.
    w.call(Request::PaneVoiceStop {
        pane: pane.id.clone(),
        call: Some(call.call.clone()),
    })
    .unwrap();
    w.event("the call's end", pick(|u| u.ended));
    assert_eq!(read_step(&steps, "hangup"), "None");

    // It asks again, then stops (Ctrl-Z): its shell takes the front back,
    // and the offer is refused on the check right before it goes out.
    assert_eq!(read_step(&steps, "ask2"), "Ok(Null)");
    w.event("the second ask", asking(true));
    let pid = read_step(&steps, "pid");
    kill(Pid::from_raw(pid.parse().unwrap()), Signal::SIGSTOP).unwrap();
    wait_for("the shell to take the front back", || {
        (front_group(&pid) != pid).then_some(())
    });
    let refused = start(&mut w).unwrap_err();
    assert!(
        refused.contains("not the program in the front"),
        "{refused}"
    );
    w.event("the ask's end", asking(false));
    kill(Pid::from_raw(pid.parse().unwrap()), Signal::SIGCONT).unwrap();
    assert!(read_step(&steps, "declined").contains("front"));
    assert!(read_step(&steps, "ask3").contains("ask again in"));
}

#[test]
fn the_agent_deckd_started_gets_voice_and_loses_it_when_another_program_replaces_it() {
    let deck = Deck::start_remote();
    let steps = deck.dir.path().join("steps");
    std::fs::create_dir_all(&steps).unwrap();
    let exe = std::env::current_exe().unwrap();
    deck.harness(
        "fakevoice",
        "[run]\ninteractive = [\"fakevoice\"]\n",
        &[],
        &format!(
            "FAKE_VOICE_AGENT=1 FAKE_VOICE_DIR='{}' exec '{}' --exact fake_voice_agent --nocapture --test-threads=1\n",
            steps.display(),
            exe.display()
        ),
    );
    let mut w = deck.client(ClientKind::Window);
    let req = Request::AgentOpen(deck_proto::AgentOpen {
        harness: "fakevoice".into(),
        title: "T-3".into(),
        cwd: deck.work("agentvoice"),
        model: None,
        effort: None,
        permission: Some(PermissionLevel::Normal),
        workspace: None,
    });
    let pane: PaneInfo = serde_json::from_value(w.call(req).unwrap()).unwrap();
    // The agent deckd started is the pane's root and in the front: it links.
    w.update(&pane.id, |p| p.voice);
    read_step_file(&steps, "linked");
    // An ask from a pane and link a few seconds old may start the call by
    // itself, when you look at the tile.
    std::thread::sleep(Duration::from_millis(5200));
    std::fs::write(steps.join("go-ask"), "").unwrap();
    let click = w.event("the ask", |e| match &e.event {
        Event::PaneVoiceRequest {
            pane: p,
            asking: true,
            click,
            ..
        } if *p == pane.id => Some(*click),
        _ => None,
    });
    assert!(!click);
    let call: PaneVoiceCall = serde_json::from_value(
        w.call(Request::PaneVoiceStart {
            pane: pane.id.clone(),
            sdp_offer: "v=0\r\ns=-\r\n".into(),
        })
        .unwrap(),
    )
    .unwrap();
    assert!(call.sdp_answer.contains("agent answer"));

    // Another program runs its own process in the deck's pane. It is the
    // root and in the front of the pane's terminal, but deckd did not
    // start it: the call ends, voice goes, and it never links.
    let recorded = recorded_pane(&deck, &pane.id);
    let sock = deck.sock();
    let out = deck.tmux(&[
        "respawn-pane",
        "-k",
        "-t",
        &recorded,
        "-e",
        "FAKE_TRY=respawned",
        "-e",
        "FAKE_TRY_LOOP=1",
        "-e",
        "FAKE_TRY_HOLD=1",
        "-e",
        &format!("FAKE_TRY_PANE={}", pane.id),
        "-e",
        &format!("FAKE_VOICE_DIR={}", steps.display()),
        "-e",
        &format!("DECK_SOCK={}", sock.display()),
        "--",
        &exe.to_string_lossy(),
        "--exact",
        "fake_voice_try",
        "--nocapture",
        "--test-threads=1",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    w.update(&pane.id, |p| !p.voice);
    let warning = w.event("a warning", |e| match &e.event {
        Event::Notice { level, text } if *level == NoticeLevel::Warning => Some(text.clone()),
        _ => None,
    });
    assert!(warning.contains("replaced the program"), "{warning}");
    w.event("the call's end", |e| match &e.event {
        Event::PaneVoice(u) if u.call == call.call && u.ended => Some(()),
        _ => None,
    });
    assert_eq!(read_step(&steps, "respawned"), "ok=false");
    let log = std::fs::read_to_string(deck.home().join("logs/serve.log")).unwrap();
    assert!(log.contains("a process the deck did not start"), "{log}");
}

#[test]
fn a_vps_deck_puts_the_voice_extension_in_omps_folders_and_a_laptop_deck_takes_it_out() {
    use std::os::unix::fs::DirBuilderExt;
    let mut deck = Deck::new();
    let me = deck.user_home();
    let omp = me.join(".omp");
    std::fs::create_dir_all(omp.join("profiles/work")).unwrap();
    // A profile whose extension file is a link to something else: left alone.
    let odd = omp.join("profiles/odd/agent/extensions");
    std::fs::create_dir_all(&odd).unwrap();
    let victim = me.join("victim.txt");
    std::fs::write(&victim, "keep").unwrap();
    std::os::unix::fs::symlink(&victim, odd.join("cyberspace-voice.ts")).unwrap();
    // Copies under the file's former name, one of them next to that link,
    // and an extension of your own.
    let old = omp.join("profiles/old/agent/extensions");
    std::fs::create_dir_all(&old).unwrap();
    for dir in [&old, &odd] {
        std::fs::write(dir.join("cyberdeck-voice.ts"), "// old\n").unwrap();
    }
    std::fs::write(old.join("mine.ts"), "// mine\n").unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(deck.home())
        .unwrap();
    let config = deck.home().join("config.toml");
    std::fs::write(&config, "[host]\nremote = true\n").unwrap();
    deck.serve();

    let builtins = deck_harness::Registry::load(None).unwrap();
    let text = builtins
        .get("omp")
        .unwrap()
        .manifest
        .voice_install()
        .unwrap()
        .text;
    let main = omp.join("agent/extensions/cyberspace-voice.ts");
    let work = omp.join("profiles/work/agent/extensions/cyberspace-voice.ts");
    for file in [&main, &work] {
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            text,
            "{}",
            file.display()
        );
        assert_eq!(mode(file), 0o600);
    }
    assert_eq!(mode(&omp.join("agent")), 0o700);
    assert_eq!(mode(&omp.join("agent/extensions")), 0o700);
    assert_eq!(mode(&omp.join("profiles/work/agent")), 0o700);
    assert_ne!(mode(&omp), 0o700, "a folder that existed keeps its mode");
    let link = std::fs::symlink_metadata(odd.join("cyberspace-voice.ts")).unwrap();
    assert!(link.file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    let log = std::fs::read_to_string(deck.home().join("logs/serve.log")).unwrap();
    assert!(log.contains("symbolic link; left alone"), "{log}");
    // The old copy goes only where the new one is in place.
    assert!(old.join("cyberspace-voice.ts").exists());
    assert!(!old.join("cyberdeck-voice.ts").exists(), "{log}");
    assert!(old.join("mine.ts").exists(), "only the deck's files go");
    assert!(odd.join("cyberdeck-voice.ts").exists());

    // As a laptop deck it takes the files out again; the link stays.
    deck.stop();
    std::fs::write(&config, "[host]\nremote = false\n").unwrap();
    std::fs::write(old.join("cyberdeck-voice.ts"), "// old\n").unwrap();
    deck.serve();
    assert!(!main.exists() && !work.exists());
    assert!(!old.join("cyberdeck-voice.ts").exists());
    assert!(omp.join("agent/extensions").is_dir(), "folders stay");
    assert!(std::fs::symlink_metadata(odd.join("cyberspace-voice.ts")).is_ok());
}

const SIGN_IN: &str = "https://claude.ai/oauth/authorize?client_id=9d1c&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback&state=s-1";

/// A stand-in for the host's own `xdg-open`, which says what it got.
fn real_opener(deck: &Deck) {
    let real = deck.dir.path().join("login-bin/xdg-open");
    std::fs::write(&real, "#!/bin/sh\necho \"real[$1]\"\n").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_sign_in_page_opened_on_the_vps_reaches_the_window() {
    let deck = Deck::start_remote();
    real_opener(&deck);
    let mut w = deck.client(ClientKind::Window);
    let script = "xdg-open \"$1\"; echo \"code=$?\"; xdg-open https://example.com/x; exec cat";
    let pane = w
        .open(
            PaneKind::Shell,
            &deck.work("a"),
            &["sh", "-c", script, "sh", SIGN_IN],
        )
        .unwrap();
    let link = w.event("the sign-in page", |e| match &e.event {
        Event::PaneSignIn { pane: p, link } if *p == pane.id => Some(link.clone()),
        _ => None,
    });
    assert_eq!(link.as_str(), SIGN_IN);
    // Any other page is left to the host's own opener.
    let screen = w.wait_screen(&pane.id, "real[https://example.com/x]");
    assert!(screen.contains("code=0"), "{screen}");
    assert!(!screen.contains("real[https://claude.ai"), "{screen}");
    let log = std::fs::read_to_string(deck.home().join("logs/serve.log")).unwrap();
    assert!(!log.contains("s-1"), "the link is not logged: {log}");
    assert_eq!(mode(&deck.home().join("shims")), 0o700);
}

#[test]
fn a_sign_in_page_opens_as_always_without_a_window_or_on_a_laptop() {
    let mut deck = Deck::start_remote();
    real_opener(&deck);
    let shim = deck.home().join("shims/xdg-open");
    // Called as the pane would, but no window is open.
    let open = |deck: &Deck| {
        let out = Command::new(&shim)
            .arg(SIGN_IN)
            .env("DECK_HOME", deck.home())
            .env("DECK_SOCK", deck.sock())
            .env("DECK_PANE", "p1")
            .env("PATH", deck.dir.path().join("login-bin"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(open(&deck), format!("real[{SIGN_IN}]\n"));

    deck.stop();
    let config = deck.home().join("config.toml");
    std::fs::write(&config, "[host]\nremote = false\n").unwrap();
    deck.serve();
    assert!(
        std::fs::symlink_metadata(&shim).is_err(),
        "a laptop has its own"
    );
    let mut cli = deck.client(ClientKind::Cli);
    let _w = deck.client(ClientKind::Window);
    let err = cli
        .call(Request::PaneSignIn {
            pane: PaneId::new(1),
            link: SIGN_IN.to_owned().try_into().unwrap(),
        })
        .unwrap_err();
    assert!(err.contains("laptop"), "{err}");
}

#[test]
fn panes_moved_in_from_elsewhere_never_become_the_decks_pane() {
    let deck = Deck::start();
    // Made first, so their panes have lower ids than the deck's.
    let joined = intruder(&deck, "intruder-a", "joined-pane");
    let swapped = intruder(&deck, "intruder-b", "swapped-pane");
    let mut w = deck.client(ClientKind::Window);
    let a = w
        .open(
            PaneKind::Shell,
            &deck.work("a"),
            &["sh", "-c", "echo deck-a; exec cat"],
        )
        .unwrap();
    let b = w
        .open(
            PaneKind::Shell,
            &deck.work("b"),
            &["sh", "-c", "echo deck-b; exec cat"],
        )
        .unwrap();
    w.wait_screen(&a.id, "deck-a");
    w.wait_screen(&b.id, "deck-b");
    let pane_a = recorded_pane(&deck, &a.id);
    let pane_b = recorded_pane(&deck, &b.id);

    // join-pane: another program's pane, with a lower id, joins a's window
    // and becomes its active pane.
    let out = deck.tmux(&["join-pane", "-s", &joined, "-t", &pane_a]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        tmux_line(
            &deck,
            &[
                "display-message",
                "-p",
                "-t",
                &format!("={}:", a.id),
                "#{pane_id}"
            ]
        ),
        joined
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(recorded_pane(&deck, &a.id), pane_a);
    let snap = w.snapshot();
    let now = snap.panes.iter().find(|p| p.id == a.id).unwrap();
    assert_eq!(now.lamp, Lamp::Running, "the deck's pane still runs");
    w.call(Request::PanePaste {
        pane: a.id.clone(),
        text: "typed-to-deck".into(),
        enter: true,
    })
    .unwrap();
    let screen = w.wait_screen(&a.id, "typed-to-deck");
    assert!(
        screen.contains("deck-a") && !screen.contains("joined-pane"),
        "{screen}"
    );
    let other = tmux_line(&deck, &["capture-pane", "-p", "-t", &joined]);
    assert!(!other.contains("typed-to-deck"), "{other}");

    // swap-pane: another program's pane takes the place of b's; b's own
    // pane now sits in the other session. b counts as ended, and the
    // stranger never becomes its pane.
    let out = deck.tmux(&["swap-pane", "-s", &swapped, "-t", &pane_b]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    w.update(&b.id, |p| p.lamp == Lamp::Ended);
    assert_eq!(recorded_pane(&deck, &b.id), pane_b);
    let screen = w.capture(&b.id);
    assert!(
        screen.contains("deck-b") && !screen.contains("swapped-pane"),
        "{screen}"
    );
}

#[test]
fn resume_never_kills_a_session_that_holds_a_live_deck_pane() {
    let deck = Deck::start();
    let stranger = intruder(&deck, "intruder-c", "stranger-pane");
    let script = "[ \"$1\" = --version ] && { echo 'fakealive 1'; exit 0; }\n\
                  if [ \"$1\" = --resume ]; then echo \"resumed:$2\"; sleep 30; exit 0; fi\n\
                  echo alive-run; exec sleep 60\n";
    deck.harness(
        "fakealive",
        "[run]\ninteractive = [\"fakealive\"]\nresume = [\"fakealive\", \"--resume\", \"{session}\"]\n",
        &[],
        script,
    );
    let mut w = deck.client(ClientKind::Window);
    let req = Request::AgentOpen(deck_proto::AgentOpen {
        harness: "fakealive".into(),
        title: "agent".into(),
        cwd: deck.work("alive"),
        model: None,
        effort: None,
        permission: None,
        workspace: None,
    });
    let pane: PaneInfo = serde_json::from_value(w.call(req).unwrap()).unwrap();
    w.wait_screen(&pane.id, "alive-run");
    let out = hook(
        &deck,
        &pane.id,
        &["session", "--session-field", "session_id"],
        r#"{"session_id":"abc-2"}"#,
    );
    assert!(out.status.success());
    w.update(&pane.id, |p| p.session.as_deref() == Some("abc-2"));
    let recorded = recorded_pane(&deck, &pane.id);
    let dead = |id: &str| tmux_line(&deck, &["display-message", "-p", "-t", id, "#{pane_dead}"]);

    // Another program swaps its pane in: the agent's pane leaves the
    // session, which counts as ended while the agent still runs elsewhere.
    let out = deck.tmux(&["swap-pane", "-s", &stranger, "-t", &recorded]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    w.update(&pane.id, |p| p.lamp == Lamp::Ended);
    let err = w
        .call(Request::PaneResume {
            pane: pane.id.clone(),
        })
        .unwrap_err();
    assert!(err.contains("did not start"), "{err}");
    let session = format!("={}:", pane.id);
    assert!(deck.tmux(&["has-session", "-t", &session]).status.success());
    assert_eq!(
        (dead(&stranger), dead(&recorded)),
        ("0".to_owned(), "0".to_owned())
    );

    // Swapped back, the agent's pane is in its session and still runs:
    // resume refuses instead of killing it.
    let out = deck.tmux(&["swap-pane", "-s", &recorded, "-t", &stranger]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = w
        .call(Request::PaneResume {
            pane: pane.id.clone(),
        })
        .unwrap_err();
    assert!(err.contains("still runs"), "{err}");
    assert_eq!(dead(&recorded), "0");
    let screen = w.capture(&pane.id);
    assert!(
        screen.contains("alive-run") && !screen.contains("resumed:"),
        "{screen}"
    );
}
