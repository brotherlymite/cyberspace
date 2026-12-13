//! Remote mode end to end, against a user-level OpenSSH server on
//! 127.0.0.1 with its own keys. The "host" is this machine: sshd's
//! `SetEnv` gives it a temp `HOME`, `DECK_HOME` and tmux socket, and its
//! `ForceCommand` runs each command from that `HOME` (sshd itself starts
//! in your real home folder; Mutagen finds its agent from the folder a
//! command starts in). Nothing touches `~/.ssh`, `~/.cyberspace`, your
//! Mutagen daemon or a real tmux server.
//!
//! Needs `/usr/sbin/sshd`, `ssh-keygen`, tmux, a built `deck` (run
//! `cargo build -p deck` first, or set `CYBERSPACE_DECK`), and for the sync
//! test `mutagen` on `PATH`.

use std::fs::Permissions;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use deck_proto::{
    EventFrame, PaneId, ProjectId, ProjectInfo, ProjectStage, Request, SyncBadge, SyncReport,
    WorkspaceId, WorkspaceInfo,
};
use deck_sync::{Act, Mutagen, Pick, SessionKey, SyncEngine};

use crate::host::{self, Platform};
use crate::link::{Launch, Link, LinkState, LinkStatus, Sink};
use crate::places::Places;
use crate::ssh::{self, Host, RemotePath, Target, Tty};
use crate::term::{self, Output, TermMsg, Terminals};
use crate::work::{self, Ctx, Events, Remote, Shared, Where};
use crate::{check, deckbin, lock, projects, syncmon, workspaces};

const TMUX_SOCKET: &str = "deck-test-remote";
const ALIAS: &str = "decktest";

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} is not on PATH"))
}

/// The sshd, its keys and the temp homes. Dropping it stops everything
/// the test started on the "host".
struct Rig {
    dir: tempfile::TempDir,
    port: u16,
    stopped: Arc<AtomicBool>,
    link: Option<Arc<Link>>,
}

impl Rig {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn deck_home(&self) -> PathBuf {
        self.path("home/.cyberspace")
    }

    fn start() -> Rig {
        // Short paths: the control socket's path must fit in 104 bytes.
        let dir = tempfile::Builder::new()
            .prefix("dk")
            .tempdir_in("/tmp")
            .unwrap();
        let rig = Rig {
            dir,
            port: TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port(),
            stopped: Arc::new(AtomicBool::new(false)),
            link: None,
        };
        let p = |name: &str| rig.path(name).display().to_string();
        std::fs::create_dir_all(rig.deck_home()).unwrap();
        // `deck doctor` fails a deck home that others can read.
        std::fs::set_permissions(rig.deck_home(), Permissions::from_mode(0o700)).unwrap();
        for key in ["host_key", "client_key"] {
            run(
                "ssh-keygen",
                &["-q", "-t", "ed25519", "-N", "", "-f", &p(key)],
            );
        }
        std::fs::copy(rig.path("client_key.pub"), rig.path("authorized_keys")).unwrap();
        let host_pub = std::fs::read_to_string(rig.path("host_key.pub")).unwrap();
        let host_pub: Vec<&str> = host_pub.split_whitespace().take(2).collect();
        std::fs::write(
            rig.path("known_hosts"),
            format!("[127.0.0.1]:{} {}\n", rig.port, host_pub.join(" ")),
        )
        .unwrap();
        let tmux_dir = on_path("tmux").parent().unwrap().display().to_string();
        std::fs::write(
            rig.path("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {key}\nPidFile {pid}\n\
                 AuthorizedKeysFile {auth}\nPasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\n\
                 SetEnv DECK_HOME={deck_home} DECK_TMUX_SOCKET={TMUX_SOCKET} HOME={home} \
                 PATH={tmux_dir}:/usr/bin:/bin:/usr/sbin:/sbin\n\
                 ForceCommand cd \"$HOME\" && eval \"$SSH_ORIGINAL_COMMAND\"\n",
                port = rig.port,
                key = p("host_key"),
                pid = p("sshd.pid"),
                auth = p("authorized_keys"),
                deck_home = rig.deck_home().display(),
                home = p("home"),
            ),
        )
        .unwrap();
        let user = run("id", &["-un"]);
        std::fs::write(
            rig.path("ssh_config"),
            format!(
                "Host {ALIAS}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  \
                 IdentityFile {key}\n  IdentitiesOnly yes\n  IdentityAgent none\n  \
                 UserKnownHostsFile {known}\n  GlobalKnownHostsFile /dev/null\n  \
                 UpdateHostKeys no\n",
                port = rig.port,
                user = user.trim(),
                key = p("client_key"),
                known = p("known_hosts"),
            ),
        )
        .unwrap();
        run(
            "/usr/sbin/sshd",
            &["-f", &p("sshd_config"), "-E", &p("sshd.log")],
        );
        let end = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", rig.port)).is_err() {
            assert!(Instant::now() < end, "sshd did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        rig
    }

    fn target(&self) -> Target {
        Target::new(
            Host::parse(ALIAS).unwrap(),
            Some(self.path("ssh_config")),
            ssh::control_dir(&self.path("laptop")).unwrap(),
        )
    }

    fn kill_pid_file(&self, file: &Path) {
        if let Ok(pid) = std::fs::read_to_string(file) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // No new `deck attach` from here on, and the running one ends.
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(link) = &self.link {
            link.restart();
        }
        self.kill_pid_file(&self.deck_home().join("run/serve.pid"));
        let _ = Command::new(on_path("tmux"))
            .args(["-L", TMUX_SOCKET, "kill-server"])
            .status();
        let control = self.path("laptop/ssh/%C").display().to_string();
        let config = self.path("ssh_config").display().to_string();
        let _ = Command::new("ssh")
            .args(["-F", &config, "-o", &format!("ControlPath={control}")])
            .args(["-O", "exit", ALIAS])
            .output();
        self.kill_pid_file(&self.path("sshd.pid"));
    }
}

struct Statuses(Mutex<mpsc::Sender<LinkStatus>>);

impl Sink for Statuses {
    fn event(&self, _frame: &EventFrame) {}
    fn link(&self, status: &LinkStatus) {
        let _ = lock(&self.0).send(status.clone());
    }
}

fn wait_up(rx: &Receiver<LinkStatus>) -> LinkStatus {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let status = rx.recv_timeout(left).expect("the link never came up");
        if status.state == LinkState::Up {
            return status;
        }
    }
}

struct Screen(Mutex<mpsc::Sender<TermMsg>>);

impl Output for Screen {
    fn send(&self, msg: TermMsg) -> bool {
        lock(&self.0).send(msg).is_ok()
    }
}

/// Read terminal output until `done` holds for it; `want` names it in a failure.
fn read_until(rx: &Receiver<TermMsg>, seen: &mut Vec<u8>, want: &str, done: impl Fn(&str) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done(&String::from_utf8_lossy(seen)) {
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(TermMsg::Data { b64 }) => seen.extend(BASE64.decode(b64).unwrap()),
            Ok(TermMsg::Exit { code }) => panic!(
                "the terminal ended with {code:?}: {:?}",
                String::from_utf8_lossy(seen)
            ),
            Err(_) => panic!(
                "no {want:?} in the terminal: {:?}",
                String::from_utf8_lossy(seen)
            ),
        }
    }
}

/// The `deck` this test run built.
fn built_deck() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let build_dir = exe.parent().and_then(Path::parent).unwrap().to_path_buf();
    deckbin::find(
        std::env::var_os(deckbin::ENV).as_deref(),
        Some(&build_dir),
        None,
    )
    .expect("build deck first: cargo build -p deck")
}

/// Start the link to the rig's deckd: ssh -T host deck attach.
fn start_link(rig: &mut Rig, target: &Target, deck: &RemotePath) -> (Arc<Link>, LinkStatus) {
    let (tx, rx) = mpsc::channel();
    let link = Link::new(Box::new(Statuses(Mutex::new(tx)))).unwrap();
    rig.link = Some(Arc::clone(&link));
    let stopped = Arc::clone(&rig.stopped);
    let (link_target, link_deck) = (target.clone(), deck.clone());
    link.start(move || {
        if stopped.load(Ordering::SeqCst) {
            return Err("the test is over".into());
        }
        Ok(Launch {
            command: link_target.command(Tty::No, &[link_deck.as_str(), "attach"])?,
            note: None,
            host: Some(link_target.host.clone()),
        })
    })
    .unwrap();
    let up = wait_up(&rx);
    (link, up)
}

#[test]
#[ignore = "needs /usr/sbin/sshd; run with --ignored"]
fn remote_mode_runs_over_a_real_sshd() {
    let laptop_deck = built_deck();
    let mut rig = Rig::start();
    let target = rig.target();
    // A setting from before the root folder: Install deck moves it.
    let saved = RemotePath::parse(ssh::LEGACY_DECK).unwrap();
    let deck = host::install_target(&saved);
    assert_eq!(deck, RemotePath::default());

    // The setup's host test.
    let report = host::test(&target, &deck);
    assert!(report.ok, "{report:?}");
    assert_eq!(report.os.as_deref(), Some("Darwin"), "{report:?}");
    assert_eq!(report.arch.as_deref(), Some("arm64"), "{report:?}");
    assert!(report.tmux_version.is_some(), "{report:?}");
    assert_eq!(report.deck_version, None, "not installed yet: {report:?}");
    assert_eq!(report.root, "~/cyberspace");
    assert!(!report.root_exists, "{report:?}");
    assert_eq!(report.package_manager, None, "probed on Linux only");
    assert!(!report.service, "{report:?}");
    assert_eq!(report.reason, None, "{report:?}");

    // A program of someone else's at the old path stays.
    let legacy = rig.path("home").join(ssh::LEGACY_DECK);
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, "#!/bin/sh\necho 'other 1.0'\n").unwrap();
    std::fs::set_permissions(&legacy, Permissions::from_mode(0o755)).unwrap();

    // Install deck: this host is like the laptop, so it gets the laptop's deck.
    let platform = host::platform(&target).unwrap();
    let binary = host::pick_binary(platform, Platform::laptop(), Path::new("/nowhere"), || {
        Ok(laptop_deck.clone())
    })
    .unwrap();
    assert_eq!(binary.path, laptop_deck);

    // A source checkout on the host is not an install, even with the same name.
    let checkout = rig.path("home/src/cyberspace");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    let other = RemotePath::parse("src/cyberspace/bin/deck").unwrap();
    let err = host::install_deck(&target, &other, platform, &binary).unwrap_err();
    assert!(err.contains("~/src/cyberspace"), "{err}");
    assert!(!checkout.join(".cyberspace-root").exists());
    assert!(!checkout.join("bin").exists());

    let version = host::install_deck(&target, &deck, platform, &binary).unwrap();
    assert_eq!(version, deck_proto::VERSION);
    let root = rig.path("home/cyberspace");
    assert!(!root.join("bin/deck.new").exists());
    assert_eq!(
        host::sha256_file(&root.join("bin/deck")).unwrap(),
        binary.sha256
    );
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        std::fs::read_to_string(root.join(".cyberspace-root")).unwrap(),
        "cyberspace\n"
    );
    assert_eq!(mode(&root.join(".cyberspace-root")), 0o600);
    assert_eq!(mode(&root), 0o700);
    assert!(legacy.is_file(), "a program that is not deck is kept");

    // The old deck of our own goes when deck is installed again.
    std::fs::copy(&laptop_deck, &legacy).unwrap();
    host::install_deck(&target, &deck, platform, &binary).unwrap();
    assert!(!legacy.exists(), "the old deck is removed");
    assert!(!rig.path("home/.local/bin/deck.old").exists());
    let report = host::test(&target, &deck);
    assert_eq!(report.deck_version.as_deref(), Some(deck_proto::VERSION));
    assert!(report.root_exists, "{report:?}");

    // A host terminal runs its ssh commands in turn in one PTY, and stops
    // at the first that fails.
    let terms = Arc::new(Terminals::default());
    let (tx, screen) = mpsc::channel();
    let step = |argv: &[&str]| term::Step {
        args: target
            .argv(Tty::Force, argv)
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect(),
        shown: Some(argv.join(" ")),
    };
    terms
        .open_steps(
            &ssh::program(),
            vec![
                step(&["echo", "first-step"]),
                step(&["test", "-d", "/no/such/folder"]),
                step(&["echo", "never-run"]),
            ],
            &crate::loginpath::get().path,
            80,
            24,
            Screen(Mutex::new(tx)),
        )
        .unwrap();
    let mut seen = Vec::new();
    let code = loop {
        match screen.recv_timeout(Duration::from_secs(20)).unwrap() {
            TermMsg::Data { b64 } => seen.extend(BASE64.decode(b64).unwrap()),
            TermMsg::Exit { code } => break code,
        }
    };
    let text = String::from_utf8_lossy(&seen);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("$ echo first-step"), "{text}");
    assert!(text.matches("first-step").count() >= 2, "it ran: {text}");
    assert!(text.contains("$ test -d /no/such/folder"), "{text}");
    assert!(!text.contains("never-run"), "{text}");

    let (link, up) = start_link(&mut rig, &target, &deck);
    assert_eq!(up.detail.as_deref(), Some("decktest over ssh"));
    assert!(
        rig.deck_home().join("run/serve.pid").is_file(),
        "deckd runs with the host's DECK_HOME"
    );

    // A shell pane, opened the way the window's deck_call does it.
    let home = rig.path("home").display().to_string();
    let req = check::request(serde_json::json!({ "cmd": "pane_open", "args": {
        "kind": "shell", "title": "shell", "cwd": home,
        "argv": ["/bin/sh", "-c", "exec \"${SHELL:-/bin/sh}\" -l"],
        "env": { "SHELL": "/bin/sh" },
    }}))
    .unwrap();
    let pane = link.call(req).unwrap();
    let pane = PaneId::try_from(pane["id"].as_str().unwrap()).unwrap();

    // A terminal on it: ssh -tt host deck pane-attach <pane>, in a local PTY,
    // on the first terminal connection.
    let terms = Arc::new(Terminals::default());
    let slots = Arc::new(ssh::Slots::default());
    let attach = [deck.as_str(), "pane-attach", pane.as_str()];
    let mut leases = vec![slots.take()];
    let (tx, screen) = mpsc::channel();
    let argv = target
        .in_slot(&leases[0])
        .argv(Tty::Force, &attach)
        .unwrap();
    let term = terms
        .open(
            &ssh::program(),
            &argv,
            &crate::loginpath::get().path,
            80,
            24,
            Screen(Mutex::new(tx)),
        )
        .unwrap();
    let mut seen = Vec::new();
    terms.write(term, b"echo rig-$((6*7))\r".to_vec()).unwrap();
    read_until(&screen, &mut seen, "rig-42", |s| s.contains("rig-42"));
    // A resize reaches the pane through the PTY, ssh and tmux. tmux resizes
    // panes on a short timer, so ask again until the new width shows.
    terms.resize(term, 100, 30).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    for n in 0.. {
        let ask = format!("echo size{n}-$(stty size | cut -d' ' -f2)-end\r");
        terms.write(term, ask.into_bytes()).unwrap();
        let wide = format!("size{n}-100-end");
        let narrow = format!("size{n}-80-end");
        read_until(&screen, &mut seen, &wide, |s| {
            s.contains(&wide) || s.contains(&narrow)
        });
        if String::from_utf8_lossy(&seen).contains(&wide) {
            break;
        }
        assert!(Instant::now() < end, "the pane never got 100 columns");
        std::thread::sleep(Duration::from_millis(100));
    }

    // More terminals than one connection carries (sshd allows 10 sessions
    // on one): every 8 get a connection of their own, so the host refuses
    // none and ssh never logs in again on its own.
    let mut more = Vec::new();
    for _ in 0..2 * ssh::TERMS_PER_SLOT {
        let lease = slots.take();
        let argv = target.in_slot(&lease).argv(Tty::Force, &attach).unwrap();
        leases.push(lease);
        let (tx, rx) = mpsc::channel();
        let id = terms
            .open(
                &ssh::program(),
                &argv,
                &crate::loginpath::get().path,
                80,
                24,
                Screen(Mutex::new(tx)),
            )
            .unwrap();
        more.push((id, rx));
    }
    assert_eq!(leases.last().map(ssh::Lease::slot), Some(3));
    // They all show the same pane, so what one types shows in each.
    terms.write(term, b"echo many-$((6*8))\r".to_vec()).unwrap();
    for (id, rx) in more {
        let mut seen = Vec::new();
        read_until(&rx, &mut seen, "many-48", |s| s.contains("many-48"));
        let text = String::from_utf8_lossy(&seen);
        assert!(!text.contains("refused"), "{text}");
        terms.close(id).unwrap();
    }
    let sockets: Vec<String> = std::fs::read_dir(&target.control)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for slot in ["-1", "-2", "-3"] {
        assert!(sockets.iter().any(|s| s.ends_with(slot)), "{sockets:?}");
    }
    terms.close(term).unwrap();
    drop(leases);

    // Uninstall from the host, which refuses while panes run: the pane goes
    // first. Then the link is held, as the app does, so no `deck attach`
    // starts a deckd while the root folder goes.
    link.call(Request::PaneClose { pane }).unwrap();
    rig.stopped.store(true, Ordering::SeqCst);
    link.restart();
    host::uninstall(&target, &deck, false).unwrap();
    assert!(!root.exists(), "the root folder is gone");
    let report = host::test(&target, &deck);
    assert_eq!(report.deck_version, None, "{report:?}");
    assert!(!report.root_exists, "{report:?}");
}

/// Hears what the work tells the window.
struct Heard(Mutex<mpsc::Sender<(String, serde_json::Value)>>);

impl Events for Heard {
    fn emit(&self, name: &str, payload: serde_json::Value) {
        let _ = lock(&self.0).send((name.to_owned(), payload));
    }
}

/// Mutagen with a data folder of its own, so your daemon and sessions are
/// never seen. Its daemon runs the deck's ssh wrapper, as the app's does:
/// `MUTAGEN_SSH_PATH` names a folder of links to the built `deck`, which
/// runs the first other `ssh` and `scp` on `PATH`: here ones that read the
/// rig's ssh config. Dropping it stops its daemon.
struct Sync {
    mutagen: Mutagen,
}

impl Sync {
    fn start(rig: &Rig) -> Sync {
        let bin = rig.path("sshbin");
        std::fs::create_dir(&bin).unwrap();
        let config = rig.path("ssh_config").display().to_string();
        // scp's old protocol runs `scp -t` as a command, which the rig's
        // ForceCommand starts in the host's HOME.
        for (name, program) in [("ssh", "/usr/bin/ssh"), ("scp", "/usr/bin/scp -O")] {
            let path = bin.join(name);
            std::fs::write(
                &path,
                format!("#!/bin/sh\nexec {program} -F '{config}' \"$@\"\n"),
            )
            .unwrap();
            std::fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        }
        let wrapper = rig.path("laptop/mutagen-ssh");
        work::ssh_wrapper(&wrapper, &built_deck()).unwrap();
        let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display());
        let mutagen = Mutagen::new(on_path("mutagen")).with_data_dir(rig.path("mutagen"));
        let started = Command::new(&mutagen.binary)
            .args(["daemon", "start"])
            .env("MUTAGEN_DATA_DIRECTORY", rig.path("mutagen"))
            .env("MUTAGEN_SSH_PATH", &wrapper)
            .env("PATH", path)
            .status()
            .unwrap();
        assert!(started.success(), "mutagen daemon start");
        Sync { mutagen }
    }
}

impl Drop for Sync {
    fn drop(&mut self) {
        if let Some(data) = &self.mutagen.data_dir {
            let _ = Command::new(&self.mutagen.binary)
                .args(["daemon", "stop"])
                .env("MUTAGEN_DATA_DIRECTORY", data)
                .status();
        }
    }
}

/// Wait up to a minute for `done`, flushing the sync of `key` between tries.
fn wait_for(sync: &Sync, key: &SessionKey, what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        let _ = sync.mutagen.act(Act::Flush, Pick::Key(key));
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_project(ctx: &Ctx, id: &ProjectId) -> ProjectInfo {
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        // deckd restarts once, as a remote deck, while Checking runs.
        if let Ok(project) = projects::find(ctx, id) {
            match project.stage {
                ProjectStage::Ready => return project,
                ProjectStage::Error => panic!("the project failed: {:?}", project.error),
                _ => {}
            }
        }
        assert!(Instant::now() < end, "the project {id} never got Ready");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The monitor's report of `ws` after one look.
fn report_of(ctx: &Ctx, ws: &WorkspaceId) -> SyncReport {
    syncmon::tick(ctx, ctx.remote().unwrap(), 1);
    syncmon::status(&ctx.shared.sync)
        .into_iter()
        .find(|s| s.workspace == ws.as_str())
        .map(|s| s.report)
        .expect("the monitor reports the workspace")
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
#[ignore = "needs /usr/sbin/sshd and mutagen; run with --ignored"]
fn a_remote_project_seeds_and_its_workspace_syncs_both_ways() {
    let mut rig = Rig::start();
    let target = rig.target();
    // An absolute deck path in a root folder of its own.
    let deck =
        RemotePath::parse(&rig.path("home/cyberspace/bin/deck").display().to_string()).unwrap();
    let platform = host::platform(&target).unwrap();
    let binary = host::pick_binary(platform, Platform::laptop(), Path::new("/nowhere"), || {
        Ok(built_deck())
    })
    .unwrap();
    host::install_deck(&target, &deck, platform, &binary).unwrap();
    assert!(rig.path("home/cyberspace/.cyberspace-root").is_file());
    let (link, _) = start_link(&mut rig, &target, &deck);
    let sync = Sync::start(&rig);

    // A repo with a lockfile, and a secret that never leaves the laptop.
    std::fs::create_dir_all(rig.path("code/shop/src")).unwrap();
    let repo = std::fs::canonicalize(rig.path("code/shop")).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README.md"), "shop\n").unwrap();
    std::fs::write(repo.join("package-lock.json"), "{}\n").unwrap();
    std::fs::write(repo.join("src/a.txt"), "a\n").unwrap();
    git(&repo, &["add", "README.md", "package-lock.json", "src"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    std::fs::write(repo.join(".env"), "TOKEN=laptop\n").unwrap();

    let (tx, heard) = mpsc::channel();
    let ctx = Ctx {
        link: Arc::clone(&link),
        at: Where::Remote(Remote {
            target: target.clone(),
            deck: deck.clone(),
            sync_host: Ok(ALIAS.to_owned()),
        }),
        mutagen: Ok(sync.mutagen.clone()),
        places: Places::new(rig.path("laptop/app")),
        sync_rules: Vec::new(),
        events: Arc::new(Heard(Mutex::new(tx))),
        shared: Arc::new(Shared::default()),
    };

    // The project: Checking (which makes deckd a remote deck), Seeding,
    // Ready.
    let preflight = projects::preflight(&ctx, &repo).unwrap();
    let projects::Destination::Remote(survey) = &preflight.destination else {
        panic!("expected a VPS survey");
    };
    assert_eq!(survey.stays_home.secrets, [".env"]);
    let project =
        projects::setup(&ctx, &repo, "shop", preflight.default_branch.as_deref()).unwrap();
    let err = projects::setup(&ctx, &repo, "shop", Some("main")).unwrap_err();
    assert!(
        err.contains("is running"),
        "a second runner is refused: {err}"
    );
    let project = wait_project(&ctx, &project.id);
    let seed = PathBuf::from(project.seed_folder.as_deref().unwrap());
    assert_eq!(
        std::fs::read_to_string(seed.join("README.md")).unwrap(),
        "shop\n"
    );
    assert!(!seed.join(".env").exists(), "the seed holds no secret");
    assert_eq!(project.seed_commit, preflight.head_commit);
    assert!(project.seed_commit.is_some());

    // A missing sync tool must not create a worktree or a VPS workspace.
    let no_sync = Ctx {
        link: Arc::clone(&link),
        at: Where::Remote(Remote {
            target: target.clone(),
            deck: deck.clone(),
            sync_host: Ok(ALIAS.to_owned()),
        }),
        mutagen: Err(work::MUTAGEN_MISSING.to_owned()),
        places: Places::new(rig.path("laptop/app")),
        sync_rules: Vec::new(),
        events: Arc::clone(&ctx.events),
        shared: Arc::clone(&ctx.shared),
    };
    let rejected = workspaces::Place::NewWorktree {
        from: "main".into(),
        slug: "blocked".into(),
        bring_changes: false,
    };
    let err = workspaces::start(&no_sync, &project.id, &rejected, None).unwrap_err();
    assert_eq!(err, work::MUTAGEN_MISSING);
    assert!(!rig.path("code/shop-wt/blocked").exists());
    let left: Vec<WorkspaceInfo> = ctx.call(Request::WorkspaceList).unwrap();
    assert!(left.is_empty(), "{left:?}");

    // A workspace on a new worktree.
    let place = workspaces::Place::NewWorktree {
        from: "main".into(),
        slug: "Feature".into(),
        bring_changes: false,
    };
    let ws = workspaces::start(&ctx, &project.id, &place, None).unwrap();
    let laptop = PathBuf::from(&ws.laptop_folder);
    let host_dir = PathBuf::from(&ws.host_folder);
    assert!(laptop.ends_with("shop-wt/feature"), "{laptop:?}");
    assert_eq!(
        std::fs::read_to_string(host_dir.join("src/a.txt")).unwrap(),
        "a\n"
    );
    let stages: Vec<String> = heard
        .try_iter()
        .filter(|(name, _)| name == "workspace_stage")
        .map(|(_, p)| p["stage"].as_str().unwrap().to_owned())
        .collect();
    // Laptop folder, host workdir, one sync, ready: nothing installs the
    // lockfile's dependencies.
    assert_eq!(
        stages[stages.len().saturating_sub(4)..],
        ["laptop", "workdir", "sync", "ready"]
    );
    assert!(!host_dir.join("node_modules").exists());
    let id = ws.id.as_str();
    let place = ctx.places.workspace(&ws.id).unwrap();
    assert_eq!(Path::new(&ws.laptop_folder), place.laptop);
    let key = work::session_key(&ws.id, &place, ALIAS).unwrap();
    // Mutagen reports the endpoints the deck gave it, so an older deck's
    // unlabeled session of this place can be told by them.
    let listed = sync.mutagen.list(id).unwrap();
    assert_eq!(
        listed[0].beta,
        Some(deck_sync::Endpoint::Ssh {
            host: ALIAS.to_owned(),
            path: ws.host_folder.clone()
        }),
        "{listed:?}"
    );
    assert_eq!(listed[0].laptop(), Some(place.laptop.as_path()));

    // The laptop's edits reach the host; its .env never does.
    std::fs::write(laptop.join("b.txt"), "from the laptop\n").unwrap();
    std::fs::write(laptop.join(".env"), "TOKEN=laptop\n").unwrap();
    wait_for(&sync, &key, "b.txt on the host", || {
        host_dir.join("b.txt").is_file()
    });
    assert!(!host_dir.join(".env").exists(), ".env stays on the laptop");

    // The host's edits reach the laptop; the host's .env stays there.
    std::fs::write(host_dir.join("c.txt"), "from the host\n").unwrap();
    std::fs::write(host_dir.join(".env"), "TOKEN=host\n").unwrap();
    wait_for(&sync, &key, "c.txt on the laptop", || {
        laptop.join("c.txt").is_file()
    });
    assert_eq!(
        std::fs::read_to_string(laptop.join(".env")).unwrap(),
        "TOKEN=laptop\n"
    );
    assert_eq!(report_of(&ctx, &ws.id).badge, SyncBadge::Synced);

    // Both sides change one file while the sync is paused: a conflict.
    syncmon::pause(&ctx, &ws.id).unwrap();
    std::fs::write(laptop.join("README.md"), "laptop side\n").unwrap();
    std::fs::write(host_dir.join("README.md"), "host side\n").unwrap();
    syncmon::resume(&ctx, &ws.id).unwrap();
    wait_for(&sync, &key, "the conflict", || {
        report_of(&ctx, &ws.id).conflicts == ["README.md"]
    });
    let report = report_of(&ctx, &ws.id);
    assert_eq!(report.badge, SyncBadge::Conflicts, "{report:?}");
    let told = heard.try_iter().any(|(name, p)| {
        name == "sync" && p["workspace"] == id && p["report"]["badge"] == "conflicts"
    });
    assert!(told, "the window heard of the conflict");

    // Keep the laptop's copy.
    syncmon::settle(&ctx, &ws.id, "README.md", syncmon::Keep::Laptop).unwrap();
    wait_for(&sync, &key, "the laptop's copy on the host", || {
        std::fs::read_to_string(host_dir.join("README.md")).is_ok_and(|t| t == "laptop side\n")
    });
    wait_for(&sync, &key, "the conflict to clear", || {
        report_of(&ctx, &ws.id).badge == SyncBadge::Synced
    });
    assert!(report_of(&ctx, &ws.id).conflicts.is_empty());

    // A switch to another host: this host's session pauses, and from there
    // it belongs to another host, so it is never resumed.
    let elsewhere = Ctx {
        at: Where::Remote(Remote {
            target: target.clone(),
            deck: deck.clone(),
            sync_host: Ok("decktest-next".to_owned()),
        }),
        ..ctx.clone()
    };
    let report = report_of(&elsewhere, &ws.id);
    assert_eq!(report.badge, SyncBadge::OtherHost, "{report:?}");
    assert!(
        sync.mutagen.list(id).unwrap().iter().all(|s| s.paused),
        "the session of the host left behind is paused"
    );
    let err = syncmon::resume(&elsewhere, &ws.id).unwrap_err();
    assert!(err.contains("never resumes here"), "{err}");
    assert!(sync.mutagen.list(id).unwrap().iter().all(|s| s.paused));
    // Back on this host, its own session resumes.
    assert_eq!(report_of(&ctx, &ws.id).badge, SyncBadge::Paused);
    syncmon::resume(&ctx, &ws.id).unwrap();
    wait_for(&sync, &key, "the sync to run again", || {
        report_of(&ctx, &ws.id).badge == SyncBadge::Synced
    });

    // Cleanup: the host workdir and the session go; the worktree has
    // untracked files, so it stays and says why.
    let removed = workspaces::remove(&ctx, &ws.id).unwrap();
    assert!(!removed.removed);
    let why = removed.kept_reason.unwrap();
    assert!(why.contains("untracked"), "{why}");
    assert!(!host_dir.exists(), "the host workdir is gone");
    assert!(
        sync.mutagen.list(id).unwrap().is_empty(),
        "the session is gone"
    );
    assert!(laptop.join("b.txt").is_file(), "the laptop folder is kept");

    projects::remove(&ctx, &project.id).unwrap();
    assert!(!seed.exists(), "the seed is gone");
}

/// Stops a seed at its first progress report, as Cancel in the window does.
struct CancelOnProgress(work::Stop);

impl Events for CancelOnProgress {
    fn emit(&self, name: &str, _payload: serde_json::Value) {
        if name == "project_progress" {
            self.0.stop();
        }
    }
}

/// Wait until the host's `deck seed-unpack` of a cut stream has ended and
/// taken its half-unpacked copy away.
fn wait_unpacked(project_dir: &Path) {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let staging = std::fs::read_dir(project_dir).map_or(0, |entries| {
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".seed-"))
                .count()
        });
        if staging == 0 {
            return;
        }
        assert!(
            Instant::now() < end,
            "a half-unpacked seed stays on the host"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "needs /usr/sbin/sshd; run with --ignored"]
fn seeds_from_no_commit_and_a_cancelled_seed_over_a_real_sshd() {
    use crate::places::ProjectPlace;
    use crate::work::Stop;

    let rig = Rig::start();
    let target = rig.target();
    let deck =
        RemotePath::parse(&rig.path("home/cyberspace/bin/deck").display().to_string()).unwrap();
    let platform = host::platform(&target).unwrap();
    let binary = host::pick_binary(platform, Platform::laptop(), Path::new("/nowhere"), || {
        Ok(built_deck())
    })
    .unwrap();
    host::install_deck(&target, &deck, platform, &binary).unwrap();
    let remote = Remote {
        target,
        deck,
        sync_host: Ok(ALIAS.to_owned()),
    };
    let id = ProjectId::new(1);
    let project_dir = rig.path("home/cyberspace/projects/pr-1");
    let seed_dir = project_dir.join("seed");
    let commit_file = project_dir.join("seed.commit");
    // With `cancel`, the seed is cancelled at its first progress report.
    let seed = |place: &ProjectPlace, cancel: bool| {
        let stop = Stop::default();
        let events: Arc<dyn Events> = if cancel {
            Arc::new(CancelOnProgress(stop.clone()))
        } else {
            Arc::new(work::testing::Quiet)
        };
        let ctx = Ctx {
            link: work::testing::link(),
            at: Where::Remote(remote.clone()),
            mutagen: Err("not needed for a seed".into()),
            places: Places::new(rig.path("laptop/app")),
            sync_rules: Vec::new(),
            events,
            shared: Arc::new(Shared::default()),
        };
        let policy = ctx.policy(&place.repo, &place.repo).unwrap();
        projects::seed(&ctx, &remote, &id, place, &policy, &stop)
    };
    let cancelled = |place: &ProjectPlace| {
        let started = Instant::now();
        let err = seed(place, true).unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(20));
        wait_unpacked(&project_dir);
    };

    // A repo with a large file, so the seed takes many writes.
    let big = rig.path("code/big");
    std::fs::create_dir_all(&big).unwrap();
    let big = std::fs::canonicalize(big).unwrap();
    git(&big, &["init", "-q"]);
    let data: Vec<u8> = (0..16u32 << 20).map(|i| (i % 251) as u8).collect();
    std::fs::write(big.join("big.bin"), &data).unwrap();
    std::fs::write(big.join("small.txt"), "small\n").unwrap();
    git(&big, &["add", "big.bin", "small.txt"]);
    git(&big, &["commit", "-q", "-m", "first"]);
    let place = ProjectPlace {
        repo: big.clone(),
        default_branch: Some("main".into()),
    };

    // Cancel before any seed: nothing counts as a seed on the host.
    cancelled(&place);
    assert!(!seed_dir.exists() && !commit_file.exists());

    // Retry seeds it whole.
    let first = seed(&place, false).unwrap().expect("a commit");
    assert_eq!(std::fs::read(seed_dir.join("big.bin")).unwrap(), data);
    assert_eq!(
        std::fs::read_to_string(&commit_file).unwrap(),
        format!("{first}\n")
    );

    // A cancelled refresh keeps the old seed and its commit.
    std::fs::write(big.join("small.txt"), "changed\n").unwrap();
    git(&big, &["commit", "-q", "-am", "second"]);
    cancelled(&place);
    assert_eq!(
        std::fs::read_to_string(seed_dir.join("small.txt")).unwrap(),
        "small\n"
    );
    assert_eq!(
        std::fs::read_to_string(&commit_file).unwrap(),
        format!("{first}\n")
    );

    // A repo with no commits yet, and a folder that is not a git repo,
    // seed an empty folder with no commit.
    let fresh = rig.path("code/fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    let fresh = std::fs::canonicalize(fresh).unwrap();
    git(&fresh, &["init", "-q"]);
    std::fs::write(fresh.join("a.txt"), "a\n").unwrap();
    let notes = rig.path("code/notes");
    std::fs::create_dir_all(&notes).unwrap();
    let notes = std::fs::canonicalize(notes).unwrap();
    std::fs::write(notes.join("todo.md"), "- x\n").unwrap();
    for place in [
        ProjectPlace {
            repo: fresh,
            default_branch: Some("main".into()),
        },
        ProjectPlace {
            repo: notes,
            default_branch: None,
        },
    ] {
        assert_eq!(seed(&place, false).unwrap(), None, "{place:?}");
        assert_eq!(std::fs::read_dir(&seed_dir).unwrap().count(), 0);
        assert!(!commit_file.exists());
    }
}
