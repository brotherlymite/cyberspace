//! Tests on a real tmux server. Each test gets its own `deck-test-*`
//! socket and kills that server at the end.
#![expect(clippy::unwrap_used, reason = "test helpers fail loudly on purpose")]

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use deck_proto::PaneId;
use deck_runtime::{PaneState, Tmux, TmuxPane};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Server {
    tmux: Tmux,
}

impl Server {
    fn start() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmux = Tmux::new(&format!("deck-test-{}-{n}", std::process::id())).unwrap();
        tmux.ensure_server().unwrap();
        Self { tmux }
    }

    fn open(&self, id: u64, argv: &[&str], env: &[(&str, &str)]) -> PaneId {
        let pane = PaneId::new(id);
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let env: BTreeMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        self.tmux
            .new_session(&pane, "/tmp", &argv, &env, 100, 30)
            .unwrap();
        pane
    }

    /// The only pane of the session, as `list_sessions` reports it.
    fn session(&self, pane: &PaneId) -> Option<PaneState> {
        self.tmux
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.name == pane.as_str())
            .and_then(|s| s.deck_pane(None).cloned())
    }

    /// The pane the session started with.
    fn first(&self, pane: &PaneId) -> TmuxPane {
        self.session(pane).unwrap().pane
    }

    fn raw(&self, args: &[&str]) -> String {
        let out = Command::new(self.tmux.program())
            .arg("-L")
            .arg(self.tmux.socket())
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        assert!(self.tmux.socket().starts_with("deck-test-"));
        // tmux leaves its socket file behind, so remove it too.
        let path = self.raw(&["display-message", "-p", "#{socket_path}"]);
        let _ = self.raw(&["kill-server"]);
        if !path.is_empty() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn screen_has(server: &Server, pane: &PaneId, text: &str) -> Option<String> {
    let screen = server.tmux.capture(server.first(pane), 50, false).unwrap();
    screen.contains(text).then_some(screen)
}

#[test]
fn options_are_set() {
    let s = Server::start();
    assert_eq!(s.raw(&["show-options", "-gwv", "remain-on-exit"]), "on");
    assert_eq!(s.raw(&["show-options", "-gwv", "window-size"]), "latest");
    assert_eq!(s.raw(&["show-options", "-sv", "escape-time"]), "10");
    assert_eq!(s.raw(&["show-options", "-gv", "history-limit"]), "50000");
}

#[test]
fn argv_env_and_folder_arrive_exactly() {
    let s = Server::start();
    let dir = tempfile::Builder::new()
        .prefix("dk#dir;")
        .tempdir_in("/tmp")
        .unwrap();
    let cwd = dir.path().to_str().unwrap().to_owned();
    let pane = PaneId::new(1);
    let argv: Vec<String> = [
        "sh",
        "-c",
        "echo \"[$DECK_X] [$1] [$2]\"; pwd; sleep 30",
        "sh",
        "two words;",
        "#{session_name}",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let env = BTreeMap::from([("DECK_X".to_owned(), "v;#{host}".to_owned())]);
    s.tmux
        .new_session(&pane, &cwd, &argv, &env, 100, 30)
        .unwrap();
    let screen = wait_for("output", || screen_has(&s, &pane, "dk#dir;"));
    assert!(
        screen.contains("[v;#{host}] [two words;] [#{session_name}]"),
        "{screen}"
    );
    assert!(s.tmux.has_session(&pane).unwrap());
    let live = s.session(&pane).unwrap();
    assert!(
        !live.dead && live.pid.is_some() && live.exit.is_none(),
        "{live:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn new_and_resumed_panes_enter_the_project_after_the_server_folder_is_replaced() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    let project = root.path().join("project #{session_name};");
    std::fs::create_dir(&state).unwrap();
    std::fs::create_dir(&project).unwrap();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let socket = format!("deck-test-{}-{n}", std::process::id());
    let server = Server {
        tmux: Tmux::new(&socket).unwrap(),
    };
    let started = Command::new(server.tmux.program())
        .current_dir(&state)
        .args([
            "-L",
            &socket,
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "--",
            "/usr/bin/env",
            "cat",
        ])
        .status()
        .unwrap();
    assert!(started.success());
    std::fs::remove_dir(&state).unwrap();
    std::fs::create_dir(&state).unwrap();

    let id = PaneId::new(1);
    let env = BTreeMap::new();
    let cwd = project.to_str().unwrap();
    let pane = server
        .tmux
        .new_session(&id, cwd, &["/bin/pwd".into(), "-P".into()], &env, 160, 24)
        .unwrap();
    let actual = project.canonicalize().unwrap();
    wait_for("the actual project folder", || {
        screen_has(&server, &id, actual.to_str().unwrap())
    });
    server
        .tmux
        .respawn(
            pane.pane,
            state.to_str().unwrap(),
            &["/bin/pwd".into(), "-P".into()],
            &env,
        )
        .unwrap();
    let replacement = state.canonicalize().unwrap();
    wait_for("the replacement folder", || {
        screen_has(&server, &id, replacement.to_str().unwrap())
    });
}

#[test]
fn capture_keeps_the_last_lines() {
    let s = Server::start();
    let pane = s.open(2, &["sh", "-c", "seq 1 100; sleep 30"], &[]);
    wait_for("seq", || screen_has(&s, &pane, "100"));
    assert_eq!(
        s.tmux.capture(s.first(&pane), 3, false).unwrap(),
        "98\n99\n100\n"
    );
}

#[test]
fn paste_without_enter_does_not_run() {
    let s = Server::start();
    let pane = s.open(3, &["sh"], &[("PS1", "$ "), ("ENV", "")]);
    wait_for("prompt", || screen_has(&s, &pane, "$"));
    s.tmux
        .paste(s.first(&pane), "echo $((40+2))x", false)
        .unwrap();
    wait_for("pasted text", || screen_has(&s, &pane, "echo $((40+2))x"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !s.tmux
            .capture(s.first(&pane), 50, false)
            .unwrap()
            .contains("42x")
    );
    s.tmux.paste(s.first(&pane), "", true).unwrap();
    wait_for("command output", || screen_has(&s, &pane, "42x"));
}

#[test]
fn exit_codes_are_seen() {
    let s = Server::start();
    let failed = s.open(4, &["sh", "-c", "exit 7"], &[]);
    let fine = s.open(5, &["true"], &[]);
    let killed = s.open(6, &["sh", "-c", "kill -TERM $$"], &[]);
    let f = wait_for("exit 7", || s.session(&failed).filter(|x| x.dead));
    assert_eq!(f.exit, Some(7));
    assert_eq!(f.pid, None);
    let ok = wait_for("exit 0", || s.session(&fine).filter(|x| x.dead));
    assert_eq!(ok.exit, Some(0));
    let k = wait_for("signal", || s.session(&killed).filter(|x| x.dead));
    assert_eq!((k.exit, k.signal.as_deref()), (None, Some("term")));
}

#[test]
fn respawn_runs_again_in_the_same_pane() {
    let s = Server::start();
    let pane = s.open(8, &["sh", "-c", "echo first-run; exit 3"], &[]);
    let dead = wait_for("exit 3", || s.session(&pane).filter(|x| x.dead));
    assert_eq!(dead.exit, Some(3));
    let argv: Vec<String> = [
        "sh",
        "-c",
        "echo \"again:$R:$1\"; pwd; sleep 30",
        "sh",
        "x;",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let env = BTreeMap::from([("R".to_owned(), "v;".to_owned())]);
    s.tmux.respawn(s.first(&pane), "/", &argv, &env).unwrap();
    let screen = wait_for("second run", || screen_has(&s, &pane, "again:"));
    assert!(
        screen.contains("first-run"),
        "the scrollback stays: {screen}"
    );
    assert!(screen.contains("again:v;:x;"), "{screen}");
    let live = wait_for("live pane", || s.session(&pane).filter(|x| !x.dead));
    assert!(live.pid.is_some() && live.exit.is_none(), "{live:?}");
    assert!(
        s.tmux
            .respawn(s.first(&pane), "/", &["-x".into()], &BTreeMap::new())
            .is_err()
    );
    assert!(
        s.tmux
            .respawn(
                TmuxPane::parse("%999").unwrap(),
                "/",
                &argv,
                &BTreeMap::new()
            )
            .is_err(),
        "no such pane"
    );
}

#[test]
fn the_pane_gets_the_path_it_is_given() {
    let s = Server::start();
    let path = |p: &str| BTreeMap::from([("PATH".to_owned(), p.to_owned())]);
    let argv = |tag: &str| -> Vec<String> {
        ["sh", "-c", &format!("echo \"{tag}=$PATH\"; sleep 30")]
            .iter()
            .map(|a| a.to_string())
            .collect()
    };
    let pane = PaneId::new(9);
    s.tmux
        .new_session(
            &pane,
            "/tmp",
            &argv("P"),
            &path("/deck-one/bin:/usr/bin:/bin"),
            100,
            30,
        )
        .unwrap();
    let screen = wait_for("the PATH", || screen_has(&s, &pane, "P="));
    assert!(screen.contains("P=/deck-one/bin:/usr/bin:/bin"), "{screen}");
    s.tmux
        .respawn(
            s.first(&pane),
            "/tmp",
            &argv("Q"),
            &path("/deck-two/bin:/usr/bin:/bin"),
        )
        .unwrap();
    let screen = wait_for("the new PATH", || screen_has(&s, &pane, "Q="));
    assert!(screen.contains("Q=/deck-two/bin:/usr/bin:/bin"), "{screen}");
}

#[test]
fn kill_removes_the_session() {
    let s = Server::start();
    let pane = s.open(7, &["sleep", "30"], &[]);
    assert!(s.tmux.has_session(&pane).unwrap());
    s.tmux.kill_session(&pane).unwrap();
    assert!(!s.tmux.has_session(&pane).unwrap());
    assert!(s.session(&pane).is_none());
    s.tmux.kill_session(&pane).unwrap();
    assert!(
        s.tmux
            .new_session(&pane, "/tmp", &["-x".into()], &BTreeMap::new(), 80, 24)
            .is_err()
    );
}

#[test]
fn no_server_means_no_sessions() {
    let tmux = Tmux::new(&format!("deck-test-{}-never", std::process::id())).unwrap();
    assert!(tmux.list_sessions().unwrap().is_empty());
    assert!(!tmux.has_session(&PaneId::new(1)).unwrap());
    assert!(tmux.session(&PaneId::new(1)).unwrap().is_none());
}

#[test]
fn attach_targets_the_pane_the_session_started_with() {
    let s = Server::start();
    s.open(12, &["sleep", "30"], &[]);
    let first = s.first(&PaneId::new(12));
    let argv = s.tmux.attach_argv(first);
    assert_eq!(
        &argv[1..],
        [
            "-L",
            s.tmux.socket(),
            "attach-session",
            "-t",
            &first.target()
        ]
    );
    // `=p1:` must not match the session p12.
    assert!(!s.tmux.has_session(&PaneId::new(1)).unwrap());
    assert!(s.tmux.session(&PaneId::new(1)).unwrap().is_none());
}

#[test]
fn a_second_window_does_not_take_over_the_session() {
    let s = Server::start();
    let id = PaneId::new(13);
    let started = s
        .tmux
        .new_session(
            &id,
            "/tmp",
            &[
                "sh".to_owned(),
                "-c".to_owned(),
                "echo first-pane; exec cat".to_owned(),
            ],
            &BTreeMap::new(),
            100,
            30,
        )
        .unwrap();
    let session = s.session(&id).unwrap();
    assert_eq!((session.pane, session.pid), (started.pane, started.pid));
    wait_for("the first pane", || screen_has(&s, &id, "first-pane"));
    // Another program opens a window in the session; it becomes current.
    s.raw(&[
        "new-window",
        "-t",
        "=p13:",
        "sh",
        "-c",
        "echo second-window; exec cat",
    ]);
    let session = wait_for("two panes", || {
        s.tmux.session(&id).unwrap().filter(|x| x.panes.len() == 2)
    });
    let deck = session.deck_pane(Some(started.pane)).unwrap();
    assert_eq!((deck.pane, deck.pid), (started.pane, started.pid));
    assert_eq!(session.deck_pane(None), None, "two panes and no record");
    let listed = s.tmux.list_sessions().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].panes.len(), 2);
    // Capture and paste still reach the first pane.
    let screen = s.tmux.capture(started.pane, 50, false).unwrap();
    assert!(
        screen.contains("first-pane") && !screen.contains("second-window"),
        "{screen}"
    );
    s.tmux.paste(started.pane, "pasted-here", true).unwrap();
    wait_for("the paste in the first pane", || {
        let screen = s.tmux.capture(started.pane, 50, false).unwrap();
        screen.contains("pasted-here").then_some(())
    });
    let other = s.raw(&["capture-pane", "-p", "-t", "=p13:"]);
    assert!(
        other.contains("second-window") && !other.contains("pasted-here"),
        "{other}"
    );
}

/// A VPS shell or a systemd unit often has no UTF-8 locale. tmux then
/// prints a tab in a format as `_`, so the deck's formats must not rely on
/// tabs. The check runs in a child of this test binary with the C locale.
#[test]
fn panes_open_and_list_in_the_c_locale() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["c_locale_child", "--exact", "--ignored", "--nocapture"])
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env_remove("LC_CTYPE")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "run by panes_open_and_list_in_the_c_locale with LC_ALL=C"]
fn c_locale_child() {
    assert_eq!(std::env::var("LC_ALL").as_deref(), Ok("C"));
    let s = Server::start();
    let pane = s.open(9, &["sleep", "30"], &[]);
    let state = s.session(&pane).expect("the pane is listed");
    assert!(state.pid.is_some(), "{state:?}");
    assert!(!state.dead);
}
