//! deckd: `deck serve` (SPEC 6, 10.2, 10.3, 11.4, 12, 14, 15, 19, 21, 22).
//!
//! One process for each host, guarded by a lock file. It keeps the panes,
//! tasks, the queue, schedules, projects and workspaces in SQLite, runs
//! panes in tmux, decides their lamps, runs task steps, makes host workdirs
//! from project seeds, installs tools and sweeps the root, and speaks the
//! line protocol on a unix socket that only this user can reach.

mod engine;
mod host;
mod loops;
mod panevoice;
mod proc;
mod projects;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::manager::check_manager_text;
use deck_proto::text::clean_paste;
use deck_proto::{
    Actor, AgentOpen, Answer, BUILD, Captured, Channel, ClientFrame, ClientKind, Command, Event,
    EventFrame, Hello, HelloAnswer, Lamp, MAX_CAPTURE_LINES, MAX_LINE, MAX_PASTE, PROTO, PaneId,
    PaneInfo, PaneKind, PaneOpen, Pong, ProjectId, ProjectInfo, Request, ScheduleId, SecretName,
    Seq, ServerFrame, SignInLink, Snapshot, StateReport, TaskId, UsageReport, VERSION, WorkspaceId,
    WorkspaceInfo,
};
use deck_runtime::{NewPane, SessionInfo, Tmux, TmuxPane};
use nix::fcntl::{Flock, FlockArg};

use crate::agents::{self, Harnesses};
use crate::lamps::{self, Process};
use crate::log::{Host, Log, load_settings};
use crate::loginpath::LoginPath;
use crate::manager::{Approver, Manager, Recent};
use crate::notify::{self, Notices};
use crate::opener;
use crate::paths::{Paths, now, tmux_socket, write_private};
use crate::secrets::Secrets;
use crate::store::{PaneRoot, PaneRow, PaneVoiceRecord, SchedRow, Store};
use crate::tasks::{self as task_rules, Stop, TaskRow};
use crate::telegram::Telegram;
use crate::tools;
use crate::work::Work;

/// While panes work in a deck-made workdir, its time is set this often:
/// the sweep calls a workdir idle when its time is old (`crate::sweep`).
const STAMP_EVERY: Duration = Duration::from_secs(600);

/// Events a window can catch up on after a short break (SPEC 8.2).
const RING: usize = 2000;
/// Lines waiting for a slow client. A window that falls this far behind is
/// dropped; it reconnects and resumes.
const QUEUE: usize = 4096;
/// Commands of one client that run at the same time.
const IN_FLIGHT: usize = 16;
/// The size of a new pane before a terminal attaches.
const COLS: u16 = 200;
const ROWS: u16 = 50;
/// Lines of the screen that screen rules read.
const SCREEN_LINES: u16 = 40;
/// A quiet screen is read this often; a changing one every second.
const QUIET_CAPTURE: Duration = Duration::from_secs(5);
/// The largest capture sent to a client, so its answer fits in a line.
const MAX_CAPTURE_BYTES: usize = MAX_LINE / 2;
/// The largest state file read.
pub const MAX_STATE_FILE: u64 = 64 * 1024;

pub fn run() -> Result<(), String> {
    let paths = Paths::from_env()?;
    let moved = paths.create()?;
    let _lock = take_lock(&paths)?;
    let log = Log::open(&paths.logs.join("serve.log"));
    if let Some(note) = moved {
        log.line(note);
    }
    let (deckd, notices) = Deckd::start(paths, log)?;
    let deckd = Arc::new(deckd);
    // Telegram holds deckd, so it starts once deckd exists.
    let _ = deckd.telegram.set(Telegram::start(deckd.clone(), notices));
    let result = deckd.serve();
    deckd.log.line(match &result {
        Ok(()) => "stopped".to_owned(),
        Err(e) => format!("stopped: {e}"),
    });
    let _ = fs::remove_file(&deckd.paths.sock);
    let _ = fs::remove_file(&deckd.paths.pid);
    result
}

/// The single-instance lock, held while deckd runs.
fn take_lock(paths: &Paths) -> Result<Flock<File>, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&paths.lock)
        .map_err(|e| format!("cannot open {}: {e}", paths.lock.display()))?;
    let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|_| {
        let pid = fs::read_to_string(&paths.pid).unwrap_or_default();
        format!("another deck serve runs (pid {})", pid.trim())
    })?;
    write_private(&paths.pid, format!("{}\n", std::process::id()).as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", paths.pid.display()))?;
    Ok(lock)
}

/// A new boot id. It fits in 53 bits, so JavaScript reads it exactly.
fn new_boot() -> u64 {
    let mut b = [0u8; 8];
    let random = File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    let n = match random {
        Ok(()) => u64::from_le_bytes(b),
        Err(_) => (now() as u64) << 20 ^ u64::from(std::process::id()),
    };
    (n & ((1 << 53) - 1)).max(1)
}

pub(crate) struct Deckd {
    pub(crate) paths: Paths,
    /// The tmux server for new panes. The Mac app's `deck attach` can name
    /// another one (`tmux_server`); panes stay on the server they started on.
    tmux: Mutex<Arc<Tmux>>,
    boot: u64,
    host: Host,
    /// `[host] remote = true`: workdirs are copies of project seeds, and
    /// deckd owns them (SPEC 10.3).
    remote: bool,
    /// Where seeds and workdirs live.
    work: Work,
    /// The login shell's PATH: the base of harness lookups and panes' PATH.
    login: LoginPath,
    /// Queued tasks that may run at once (`[queue] concurrency`).
    concurrency: usize,
    pub(crate) log: Log,
    harnesses: Harnesses,
    /// This `deck` binary, for hooks, and its folder, first on panes' `PATH`.
    deck_path: PathBuf,
    deck_dir: PathBuf,
    stop: Arc<AtomicBool>,
    next_client: AtomicU64,
    /// Wake the queue or the scheduler now instead of at their next tick.
    queue_wake: Sender<()>,
    sched_wake: Sender<()>,
    /// The receiving ends, taken by the loops when deckd starts serving.
    wakers: Mutex<Option<(Receiver<()>, Receiver<()>)>>,
    state: Mutex<State>,
    /// The Telegram token (SPEC 20).
    pub(crate) secrets: Arc<Secrets>,
    pub(crate) manager: Manager,
    /// Set once, right after deckd starts.
    telegram: OnceLock<Arc<Telegram>>,
}

/// A pane and the state engine's memory of its screen.
struct Live {
    row: PaneRow,
    /// Pane numbers are unique only inside the server that started them.
    server: Arc<Tmux>,
    born: Instant,
    activity: i64,
    captured: Option<Instant>,
    /// The pane's process, while it runs (from the last tmux listing).
    pid: Option<u32>,
    /// The tmux pane the deck started for it: screens, keys and voice links
    /// go to it, never to a window another program adds to the session.
    /// Learned from tmux after a restart: the session's only pane.
    tmux_pane: Option<TmuxPane>,
    /// When `pid` started, read once: a reused pid has another start. The
    /// voice link checks that the pane's root is still this process (SPEC
    /// 13.8).
    start: Option<String>,
    /// deckd knows the process of the pane's current run: it started it,
    /// or it was the first one seen after deckd started. A new process in
    /// the pane that deckd did not start is another program's.
    run_known: bool,
    /// The process deckd itself started in the pane (launch, resume), as
    /// stored: the only one voice trusts (SPEC 13.8). None for a pane
    /// whose process deckd did not record.
    voice_root: Option<PaneRoot>,
    /// Another program replaced that process (also while deckd was down):
    /// no voice until deckd starts the pane again. Stored.
    voice_revoked: bool,
}

struct Window {
    id: u64,
    tx: SyncSender<Arc<str>>,
    stream: UnixStream,
}

/// A step's process that deckd is stopping: Ctrl-C (or a stop signal)
/// first, then harder signals while it does not end.
struct Stopping {
    since: Instant,
    /// 0: asked to stop, 1: told to end, 2: killed.
    stage: u8,
    why: Stop,
    /// The pane runs `deck run-step`, which passes signals on to the harness.
    headless: bool,
    task: TaskId,
    step: usize,
}

struct State {
    boot: u64,
    store: Store,
    panes: BTreeMap<PaneId, Live>,
    /// Agent panes being started, by the folder they claim.
    pending: BTreeMap<PaneId, PathBuf>,
    seq: u64,
    ring: VecDeque<(u64, Arc<str>)>,
    windows: Vec<Window>,
    tasks: BTreeMap<TaskId, TaskRow>,
    /// The queue, first to last.
    queue: Vec<TaskId>,
    schedules: BTreeMap<ScheduleId, SchedRow>,
    /// The last usage read of each harness.
    usage: BTreeMap<String, UsageReport>,
    /// Tasks with a step start or end under way outside the lock.
    busy: BTreeSet<TaskId>,
    stops: BTreeMap<PaneId, Stopping>,
    projects: BTreeMap<ProjectId, ProjectInfo>,
    /// Workspaces as stored: `task` is the task each was made for.
    workspaces: BTreeMap<WorkspaceId, WorkspaceInfo>,
    /// Workspaces whose workdir is being copied outside the lock.
    making: BTreeMap<WorkspaceId, ProjectId>,
    /// Projects and workspaces whose folders are being deleted outside the lock.
    dropping: BTreeSet<ProjectId>,
    clearing: BTreeSet<WorkspaceId>,
    /// Install panes (`tool_install`) that have not ended yet.
    installs: BTreeSet<PaneId>,
    /// Recent changes, for the manager's `recent_events`.
    recent: Recent,
    /// Passes events on to Telegram's notifications.
    observer: notify::Observer,
    /// Pane voice links, asks and the one pane call (SPEC 13.8).
    voices: panevoice::PaneVoices,
}

impl State {
    /// Send an event to every window and keep it in the ring.
    fn emit(&mut self, event: Event) {
        self.observer.observe(&event);
        self.recent.observe(&event);
        self.seq += 1;
        let frame = EventFrame {
            event,
            seq: Seq(self.boot, self.seq),
        };
        let line: Arc<str> = Arc::from(ServerFrame::Event(frame).to_line());
        if self.ring.len() == RING {
            self.ring.pop_front();
        }
        self.ring.push_back((self.seq, line.clone()));
        self.windows.retain(|w| match w.tx.try_send(line.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                let _ = w.stream.shutdown(std::net::Shutdown::Both);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        });
    }

    /// The events after `since`, when the ring still has all of them.
    fn missed(&self, since: Seq) -> Option<Vec<Arc<str>>> {
        let Seq(boot, n) = since;
        if boot != self.boot || n > self.seq {
            return None;
        }
        let first = self.ring.front().map_or(self.seq + 1, |(s, _)| *s);
        if n + 1 < first {
            return None;
        }
        Some(
            self.ring
                .iter()
                .filter(|(s, _)| *s > n)
                .map(|(_, l)| l.clone())
                .collect(),
        )
    }

    fn save(&self, row: &PaneRow, log: &Log) {
        if let Err(e) = self.store.update(row) {
            log.line(format!("cannot save {}: {e}", row.info.id));
        }
    }

    /// Change one pane; save it and tell the windows when it changed.
    fn change(
        &mut self,
        id: &PaneId,
        log: &Log,
        f: impl FnOnce(&mut PaneRow) -> bool,
    ) -> Option<bool> {
        let live = self.panes.get_mut(id)?;
        if !f(&mut live.row) {
            return Some(false);
        }
        let row = live.row.clone();
        self.save(&row, log);
        self.emit(Event::PaneUpdated(row.info));
        Some(true)
    }

    /// The agent that already works in `folder`, or in a folder inside or
    /// around it. Shells never count.
    fn folder_owner(&self, folder: &Path) -> Option<String> {
        for (id, live) in &self.panes {
            let row = &live.row;
            if row.info.kind == PaneKind::Agent
                && !row.ended
                && agents::folders_overlap(&agents::real_folder(&row.info.cwd), folder)
            {
                return Some(agents::folder_taken(id, &row.info.title));
            }
        }
        self.pending
            .iter()
            .find(|(_, f)| agents::folders_overlap(f, folder))
            .map(|(id, _)| agents::folder_taken(id, "starting"))
    }

    /// Refuse a link to a task that does not exist or is in the archive.
    fn linkable(&self, task: &TaskId) -> Result<(), String> {
        if self.tasks.contains_key(task) {
            Ok(())
        } else {
            Err(format!(
                "cannot link {task}: there is no such task, or it is in the archive"
            ))
        }
    }

    /// Write "linked pane p3" or "unlinked pane p3" in the task's history,
    /// unless the task went to the archive meanwhile.
    fn link_note(&mut self, task: &TaskId, pane: &PaneId, linked: bool, who: Actor, log: &Log) {
        if !self.tasks.contains_key(task) {
            return;
        }
        let verb = if linked { "linked" } else { "unlinked" };
        self.note(task, who, format!("{verb} pane {pane}"), log);
        self.task_changed(task, log);
    }
}

/// What a new pane runs, from `pane_open`, `agent_open` or a task step.
struct Launch {
    kind: PaneKind,
    title: String,
    cwd: String,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    harness: Option<String>,
    model: Option<String>,
    workspace: Option<String>,
    /// The lamp it opens with.
    lamp: Lamp,
    /// The linked task: the one whose step it runs, or one picked in the
    /// window. Passed to the pane as `DECK_TASK`.
    task: Option<TaskId>,
}

impl Deckd {
    fn start(paths: Paths, log: Log) -> Result<(Self, Notices), String> {
        // The login shell answers while the rest starts.
        let login = LoginPath::start();
        let boot = new_boot();
        let settings = load_settings(&paths.config)?;
        let work = Work::at(paths.layout.work.clone())?;
        let store = Store::open(&paths.db).map_err(|e| e.to_string())?;
        // A detached Mac server can outlive the app that had access to Desktop.
        // Start new panes under this app, but leave older sessions on their server.
        let socket = tmux_socket();
        let local_app = cfg!(target_os = "macos")
            && !settings.remote
            && std::env::var_os("DECK_LOCAL_APP").is_some();
        let tmux = Arc::new(
            Tmux::for_generation(&socket, local_app.then_some(boot)).map_err(|e| e.to_string())?,
        );
        if !local_app {
            if let Err(e) = tmux.ensure_server() {
                log.line(format!("tmux: {e}"));
            }
        }
        let deck_path =
            std::env::current_exe().map_err(|e| format!("cannot find the deck binary: {e}"))?;
        let deck_dir = deck_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        let harnesses = Harnesses::load(agents::user_dir(), settings.host());
        if let Err(e) = harnesses.current().as_ref() {
            log.line(e);
        }
        let rows = store.panes().map_err(|e| e.to_string())?;
        let mut records: BTreeMap<PaneId, PaneVoiceRecord> = store
            .voice_records()
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        let mut servers = BTreeMap::new();
        if !local_app {
            servers.insert(None, Arc::clone(&tmux));
        }
        for row in &rows {
            if let std::collections::btree_map::Entry::Vacant(slot) = servers.entry(row.tmux_boot) {
                let server =
                    Tmux::for_generation(&socket, row.tmux_boot).map_err(|e| e.to_string())?;
                slot.insert(Arc::new(server));
            }
        }
        let mut running = BTreeMap::new();
        for (&generation, server) in &servers {
            let sessions = server.list_sessions().unwrap_or_default();
            // Sessions the store forgot keep their names: new ids go above them.
            if let Some(top) = sessions
                .iter()
                .filter_map(SessionInfo::pane)
                .map(|p| p.number())
                .max()
            {
                store.reserve(top).map_err(|e| e.to_string())?;
            }
            running.insert(
                generation,
                sessions
                    .into_iter()
                    .map(|s| s.name)
                    .collect::<BTreeSet<_>>(),
            );
        }
        let born = Instant::now();
        let panes = rows
            .into_iter()
            .map(|row| {
                let record = records.remove(&row.info.id).unwrap_or_default();
                // A pane whose process deckd stored is watched from that
                // process on: the first tick revokes its voice when another
                // one runs there now, or the same pid with another start.
                let root = record.root.as_ref();
                (
                    row.info.id.clone(),
                    Live {
                        server: Arc::clone(&servers[&row.tmux_boot]),
                        row,
                        born,
                        activity: 0,
                        captured: None,
                        pid: root.map(|r| r.pid),
                        tmux_pane: root.map(|r| r.tmux_pane),
                        start: None,
                        run_known: root.is_some(),
                        voice_root: record.root,
                        voice_revoked: record.revoked,
                    },
                )
            })
            .collect();
        let err = |e: crate::store::StoreError| e.to_string();
        let tasks = store
            .tasks()
            .map_err(err)?
            .into_iter()
            .map(|t| (t.info.id.clone(), t))
            .collect();
        let queue = store.queue().map_err(err)?;
        let schedules = store
            .schedules()
            .map_err(err)?
            .into_iter()
            .map(|s| (s.info.id.clone(), s))
            .collect();
        let usage = store
            .usage()
            .map_err(err)?
            .into_iter()
            .map(|u| (u.harness.clone(), u))
            .collect();
        let projects = store
            .projects()
            .map_err(err)?
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();
        let workspaces = store
            .workspaces()
            .map_err(err)?
            .into_iter()
            .map(|w| (w.id.clone(), w))
            .collect();
        let (observer, notices) = notify::observer();
        let mut state = State {
            boot,
            store,
            panes,
            pending: BTreeMap::new(),
            seq: 0,
            ring: VecDeque::with_capacity(RING),
            windows: Vec::new(),
            tasks,
            queue,
            schedules,
            usage,
            busy: BTreeSet::new(),
            stops: BTreeMap::new(),
            projects,
            workspaces,
            making: BTreeMap::new(),
            dropping: BTreeSet::new(),
            clearing: BTreeSet::new(),
            installs: BTreeSet::new(),
            recent: Recent::default(),
            observer,
            voices: panevoice::PaneVoices::default(),
        };
        state.recover(&running, &log);
        log.line(format!(
            "start boot {boot} pid {} tmux -L {}",
            std::process::id(),
            tmux.socket()
        ));
        let (queue_wake, queue_rx) = mpsc::channel();
        let (sched_wake, sched_rx) = mpsc::channel();
        let secrets = Arc::new(Secrets::new(&paths.home));
        match secrets.drop_old() {
            Ok(true) => log.line(
                "removed the old OpenAI key from secrets.toml: the manager signs in to ChatGPT now",
            ),
            Ok(false) => {}
            Err(e) => log.line(format!("secrets: {e}")),
        }
        let manager = Manager::new(&paths.config, secrets.clone(), &log);
        let deckd = Self {
            paths,
            tmux: Mutex::new(tmux),
            boot,
            host: settings.host(),
            remote: settings.remote,
            work,
            login,
            concurrency: settings.concurrency,
            log,
            harnesses,
            deck_path,
            deck_dir,
            stop: Arc::new(AtomicBool::new(false)),
            next_client: AtomicU64::new(1),
            queue_wake,
            sched_wake,
            wakers: Mutex::new(Some((queue_rx, sched_rx))),
            state: Mutex::new(state),
            secrets,
            manager,
            telegram: OnceLock::new(),
        };
        Ok((deckd, notices))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The tmux server for new panes.
    fn tmux(&self) -> Arc<Tmux> {
        Arc::clone(&self.tmux.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Start new panes on the server `deck attach` started for the Mac app
    /// run that is open now (SPEC 12): macOS gives a pane the app's folder
    /// access only while the app run that started its server lives. The
    /// server used before exits once its last pane closes.
    fn use_tmux_server(&self, generation: u64) -> Result<(), String> {
        if self.remote {
            return Err("a remote deck keeps its own tmux server".to_owned());
        }
        if !(1..1 << 53).contains(&generation) {
            return Err(format!("bad tmux server number {generation}"));
        }
        if self.tmux().generation() == Some(generation) {
            return Ok(());
        }
        let next =
            Tmux::for_generation(&tmux_socket(), Some(generation)).map_err(|e| e.to_string())?;
        // deckd must not start it: then it would run under deckd's app run.
        if !next.running() {
            return Err(format!("tmux server {} does not run", next.socket()));
        }
        let socket = next.socket().to_owned();
        let before = std::mem::replace(
            &mut *self.tmux.lock().unwrap_or_else(|e| e.into_inner()),
            Arc::new(next),
        );
        // The shared server stays up, as always; only a Mac app server goes.
        if before.generation().is_some() {
            if let Err(e) = before.exit_when_empty() {
                self.log.line(format!("tmux: {e}"));
            }
        }
        self.log
            .line(format!("new panes start on tmux -L {socket}"));
        Ok(())
    }

    /// Send an event to every window.
    pub(crate) fn emit(&self, event: Event) {
        self.lock().emit(event);
    }

    /// Use the store under deckd's lock. Keep `f` short: no I/O.
    pub(crate) fn with_store<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        f(&self.lock().store)
    }

    /// Windows connected now.
    pub(crate) fn windows(&self) -> usize {
        self.lock().windows.len()
    }

    /// What changed at or after `at` (Unix seconds), oldest first.
    pub(crate) fn recent(&self, at: i64) -> Vec<(i64, String)> {
        self.lock().recent.since(at)
    }

    pub(crate) fn telegram(&self) -> Result<&Arc<Telegram>, String> {
        self.telegram
            .get()
            .ok_or_else(|| "Telegram is still starting".to_owned())
    }

    fn serve(self: &Arc<Self>) -> Result<(), String> {
        for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            signal_hook::flag::register(sig, self.stop.clone()).map_err(|e| e.to_string())?;
        }
        // A closed terminal must not stop deckd: SIGHUP only sets a flag nobody reads.
        signal_hook::flag::register(
            signal_hook::consts::SIGHUP,
            Arc::new(AtomicBool::new(false)),
        )
        .map_err(|e| e.to_string())?;

        // Adopt live sessions and read state files before the first client.
        self.tick();
        // Voice extensions ship inside the deck. On a VPS they go into the
        // harnesses' own extension folders, so `/live` there talks through
        // the window's mic and speaker; on a laptop they come out, so local
        // harnesses keep their own audio (SPEC 13.8).
        for line in self.harnesses.voice_files(self.remote) {
            self.log.line(line);
        }
        // Sign-in pages opened on a VPS go to the window (SPEC 11.6).
        if let Err(e) = opener::install(&self.paths.shims, &self.deck_path, self.remote) {
            self.log.line(format!(
                "sign-in pages will not reach the window: {}: {e}",
                self.paths.shims.display()
            ));
        }

        let sock = &self.paths.sock;
        let _ = fs::remove_file(sock);
        let listener = UnixListener::bind(sock)
            .map_err(|e| format!("cannot listen on {}: {e}", sock.display()))?;
        fs::set_permissions(sock, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;

        let monitor = self.clone();
        thread::spawn(move || monitor.monitor());
        let wakers = self.wakers.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((queue_rx, sched_rx)) = wakers {
            let me = self.clone();
            thread::spawn(move || me.queue_loop(&queue_rx));
            let me = self.clone();
            thread::spawn(move || me.scheduler_loop(&sched_rx));
        }
        let me = self.clone();
        thread::spawn(move || me.usage_loop());
        let me = self.clone();
        thread::spawn(move || match me.login.get() {
            Ok(_) => me.log.line("read the PATH of the login shell"),
            Err(e) => me.log.line(format!(
                "cannot read the PATH of the login shell ({e}); using deckd's own PATH"
            )),
        });

        while !self.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let me = self.clone();
                    thread::spawn(move || me.client(stream));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.log.line(format!("accept: {e}"));
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
        Ok(())
    }

    // ---- clients ----

    fn client(self: Arc<Self>, stream: UnixStream) {
        if let Err(e) = same_user(&stream) {
            self.log.line(format!("refused a client: {e}"));
            return;
        }
        // The peer, read right after `accept`, before its hello: a pane
        // voice link checks it was this very process (SPEC 13.8). Only a
        // remote deck takes such links.
        let pin = self.remote.then(|| proc::Pin::read(&stream).ok()).flatten();
        if stream.set_nonblocking(false).is_err() {
            return;
        }
        let Ok(read_half) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(read_half);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let hello = match read_line(&mut reader) {
            Ok(Some(line)) => ClientFrame::parse(&line).ok(),
            _ => None,
        };
        let mut stream = stream;
        let hello = match hello {
            Some(ClientFrame::Hello(h)) => h,
            _ => {
                let _ = write_line(
                    &mut stream,
                    &self.hello_answer(false, false, Some("the first line must be a hello")),
                );
                return;
            }
        };
        if let Some(why) = hello_problem(&hello) {
            let _ = write_line(&mut stream, &self.hello_answer(false, false, Some(&why)));
            return;
        }
        let _ = stream.set_read_timeout(None);
        if hello.client == ClientKind::PaneExt {
            self.pane_ext(stream, reader, &hello, pin);
            return;
        }

        let (tx, rx) = mpsc::sync_channel::<Arc<str>>(QUEUE);
        let Ok(write_half) = stream.try_clone() else {
            return;
        };
        thread::spawn(move || writer(write_half, rx));

        let client = hello.client;
        let window_id = self.next_client.fetch_add(1, Ordering::Relaxed);
        if client == ClientKind::Window {
            let mut st = self.lock();
            let missed = hello.since.and_then(|s| st.missed(s));
            let answer = self.hello_answer(true, missed.is_some(), None);
            let _ = tx.try_send(Arc::from(answer));
            for line in missed.into_iter().flatten() {
                let _ = tx.try_send(line);
            }
            // Asks for a call live outside the ring: a new window hears the
            // ones of now.
            for line in st.ask_lines() {
                let _ = tx.try_send(line);
            }
            if let Ok(s) = stream.try_clone() {
                st.windows.push(Window {
                    id: window_id,
                    tx: tx.clone(),
                    stream: s,
                });
            }
        } else {
            let _ = tx.send(Arc::from(self.hello_answer(true, false, None)));
        }

        self.read_commands(&mut reader, client, window_id, &tx);

        let mut st = self.lock();
        st.windows.retain(|w| w.id != window_id);
        st.window_gone(window_id);
        drop(st);
        let _ = stream.shutdown(std::net::Shutdown::Read);
    }

    fn hello_answer(&self, ok: bool, resumed: bool, why: Option<&str>) -> String {
        ServerFrame::Hello(HelloAnswer {
            ok,
            proto: PROTO,
            version: VERSION.to_owned(),
            build: BUILD.to_owned(),
            boot: self.boot,
            resumed,
            why: why.map(str::to_owned),
        })
        .to_line()
    }

    fn read_commands(
        self: &Arc<Self>,
        reader: &mut BufReader<UnixStream>,
        client: ClientKind,
        conn: u64,
        tx: &SyncSender<Arc<str>>,
    ) {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut ordered: Option<mpsc::Sender<Command>> = None;
        loop {
            let line = match read_line(reader) {
                Ok(Some(line)) => line,
                Ok(None) | Err(_) => return,
            };
            if line.trim().is_empty() {
                continue;
            }
            let cmd = match ClientFrame::parse(&line) {
                Ok(ClientFrame::Command(cmd)) => cmd,
                Ok(ClientFrame::Hello(_)) => return,
                Err(e) => {
                    // Answer a bad command when its id can be read, else hang up.
                    let id = serde_json::from_str::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|v| v.get("id")?.as_u64());
                    match id {
                        Some(id) => {
                            if send(tx, Answer::err(id, format!("bad command: {e}"))).is_err() {
                                return;
                            }
                            continue;
                        }
                        None => return,
                    }
                }
            };
            if !cmd.req.allowed(client) {
                let msg = format!(
                    "{} is not allowed for a {} client",
                    cmd.req.name(),
                    kind_name(client)
                );
                if send(tx, Answer::err(cmd.id, msg)).is_err() {
                    return;
                }
                continue;
            }
            if cmd.req.ordered() {
                let worker = ordered.get_or_insert_with(|| {
                    let (otx, orx) = mpsc::channel::<Command>();
                    let me = self.clone();
                    let tx = tx.clone();
                    thread::spawn(move || {
                        for cmd in orx {
                            let _ = send(&tx, me.answer(cmd, client, conn));
                        }
                    });
                    otx
                });
                if worker.send(cmd).is_err() {
                    return;
                }
            } else if in_flight.load(Ordering::Relaxed) >= IN_FLIGHT {
                // Too many at once: run this one here, which stops reading for a while.
                if send(tx, self.answer(cmd, client, conn)).is_err() {
                    return;
                }
            } else {
                in_flight.fetch_add(1, Ordering::Relaxed);
                let me = self.clone();
                let tx = tx.clone();
                let count = in_flight.clone();
                thread::spawn(move || {
                    let _ = send(&tx, me.answer(cmd, client, conn));
                    count.fetch_sub(1, Ordering::Relaxed);
                });
            }
        }
    }

    /// Answer one command of the connection `conn`.
    fn answer(self: &Arc<Self>, cmd: Command, client: ClientKind, conn: u64) -> Answer {
        let name = cmd.req.name();
        match self.dispatch(cmd.req, client, task_rules::actor(client), Some(conn)) {
            Ok(value) => Answer {
                id: cmd.id,
                outcome: deck_proto::Outcome::Ok(value),
            },
            Err(e) => {
                self.log.line(format!("{name}: {e}"));
                Answer::err(cmd.id, e)
            }
        }
    }

    /// Run a command from inside deckd: the manager's tools (manager
    /// scope), approved actions (window scope), Telegram. The scope of
    /// `client` applies as for a client; `who` goes into task histories.
    pub(crate) fn run_as(
        self: &Arc<Self>,
        req: Request,
        client: ClientKind,
        who: Actor,
    ) -> Result<serde_json::Value, String> {
        if !req.allowed(client) {
            return Err(format!(
                "{} is not allowed for a {} client",
                req.name(),
                kind_name(client)
            ));
        }
        self.dispatch(req, client, who, None)
    }

    /// Run one command. `conn` is the client connection that sent it; None
    /// from inside deckd.
    fn dispatch(
        self: &Arc<Self>,
        req: Request,
        client: ClientKind,
        who: Actor,
        conn: Option<u64>,
    ) -> Result<serde_json::Value, String> {
        fn json<T: serde::Serialize>(v: &T) -> Result<serde_json::Value, String> {
            serde_json::to_value(v).map_err(|e| e.to_string())
        }
        let null = || Ok(serde_json::Value::Null);
        match req {
            Request::TmuxServer { generation } => {
                self.use_tmux_server(generation)?;
                null()
            }
            Request::Ping => json(&Pong {
                version: VERSION.to_owned(),
                boot: self.boot,
            }),
            Request::Snapshot => {
                let st = self.lock();
                let panes = st.panes.values().map(|l| l.row.info.clone()).collect();
                json(&Snapshot {
                    boot: self.boot,
                    seq: Seq(self.boot, st.seq),
                    panes,
                })
            }
            Request::HarnessList => json(&self.harnesses.list(&self.search_path(None))?),
            Request::PaneOpen(p) => json(&self.pane_open(p, who)?),
            Request::AgentOpen(a) => json(&self.agent_open(a)?),
            Request::PaneClose { pane } => {
                self.pane_close(&pane)?;
                null()
            }
            Request::PaneCapture { pane, lines } => json(&self.pane_capture(&pane, lines)?),
            Request::PaneSeen { pane } => {
                let mut st = self.lock();
                st.change(&pane, &self.log, |row| {
                    std::mem::replace(&mut row.info.unseen, false)
                })
                .ok_or_else(|| no_pane(&pane))?;
                null()
            }
            Request::PanePaste { pane, text, enter } => {
                let (server, target) = self.tmux_pane(&pane)?;
                let text = clean_paste(&text, MAX_PASTE);
                server
                    .paste(target, &text, enter)
                    .map_err(|e| e.to_string())?;
                null()
            }
            Request::StateReport(report) => {
                self.state_report(report)?;
                null()
            }
            Request::PaneTask { pane, task } => json(&self.pane_task(&pane, task, who)?),
            Request::PaneResume { pane } => json(&self.pane_resume(&pane)?),
            Request::TaskList => json(&self.task_list()),
            Request::TaskGet { task } => json(&self.task_get(&task)?),
            Request::TaskCreate(draft) => json(&self.task_create(draft, who)?),
            Request::TaskUpdate { task, patch } => json(&self.task_update(&task, patch, who)?),
            Request::TaskMove { task, status } => json(&self.task_move(&task, status, client)?),
            Request::TaskNote { task, text } => json(&self.task_note(&task, &text, who)?),
            Request::TaskArchive { task } => {
                self.task_archive(&task, who)?;
                null()
            }
            Request::TaskHistory { task } => json(&self.task_history(&task)?),
            Request::TaskStart { task } => {
                json(&self.start_task(&task, engine::Start::asked(who))?)
            }
            Request::TaskStop { task } => json(&self.task_stop(&task, who)?),
            Request::StepDone { task } => json(&self.step_done(&task, who)?),
            Request::StepApprove { task } => json(&self.step_approve(&task, who)?),
            Request::QueueList => json(&self.lock().queue),
            Request::QueueAdd { task } => json(&self.queue_add(&task, who)?),
            Request::QueueRemove { task } => json(&self.queue_remove(&task, who)?),
            Request::QueueMove { task, rank } => json(&self.queue_move(&task, rank, who)?),
            Request::ScheduleList => json(&self.schedule_list()),
            Request::ScheduleCreate(draft) => json(&self.schedule_create(draft, who)?),
            Request::SchedulePause { schedule, paused } => {
                json(&self.schedule_pause(&schedule, paused)?)
            }
            Request::ScheduleSkipNext { schedule } => json(&self.schedule_skip_next(&schedule)?),
            Request::ScheduleDelete { schedule } => {
                self.schedule_delete(&schedule)?;
                null()
            }
            Request::UsageList => json(&self.lock().usage.values().collect::<Vec<_>>()),
            Request::UsageRefresh { harness } => json(&self.usage_refresh(&harness)?),
            Request::HostInfo => json(&self.host_info()),
            Request::ProjectList => json(&self.project_list()),
            Request::ProjectAdd(draft) => json(&self.project_add(draft)?),
            Request::ProjectStage(set) => json(&self.project_stage(set)?),
            Request::ProjectRemove { project } => {
                self.project_remove(&project)?;
                null()
            }
            Request::WorkspaceList => json(&self.workspace_list()),
            Request::WorkspaceCreate(draft) => json(&self.workspace_create(draft)?),
            Request::WorkspaceRemove { workspace } => {
                self.workspace_remove(&workspace)?;
                null()
            }
            Request::WorkspaceRemovePath { workspace, path } => {
                self.workspace_remove_path(&workspace, &path)?;
                null()
            }
            Request::SyncReport { workspace, report } => {
                self.sync_report(&workspace, report)?;
                null()
            }
            Request::HostTools => json(&self.host_tools()),
            Request::ToolInstall { tool } => json(&self.tool_install(&tool)?),
            Request::SweepList => json(&self.sweep_list()),
            Request::SweepDelete { paths } => json(&self.sweep_delete(&paths)?),
            Request::ManagerSend { text } => {
                check_manager_text(&text).map_err(|e| e.to_string())?;
                // The answer comes as events; a failed turn shows as a deck note.
                let _ = self.manager.turn(self, Channel::Dock, &text);
                null()
            }
            Request::ManagerHistory { channel } => json(&self.manager.history(self, channel)?),
            Request::PendingList => json(&self.manager.pending_list(self)?),
            Request::PendingApprove { id } => {
                json(&self.manager.approve(self, &id, Approver::Window)?)
            }
            Request::PendingReject { id } => {
                json(&self.manager.reject(self, &id, Approver::Window)?)
            }
            Request::ManagerSettingsGet => json(&self.manager.settings()),
            Request::ManagerSettingsSet(s) => json(&self.manager.set_settings(s)?),
            Request::SecretSet { name, value } => {
                self.secrets.set(name, &value)?;
                self.secret_changed(name)?;
                null()
            }
            Request::SecretClear { name } => {
                self.secrets.clear(name)?;
                self.secret_changed(name)?;
                null()
            }
            Request::TelegramStatus => json(&self.telegram()?.status()),
            Request::TelegramPairCode => json(&self.telegram()?.pair_code()?),
            Request::TelegramUnpair => {
                self.telegram()?.unpair()?;
                null()
            }
            Request::TelegramTest => {
                self.telegram()?.test()?;
                null()
            }
            Request::Presence(p) => {
                self.telegram()?.presence(p);
                null()
            }
            Request::VoiceStart { sdp } => json(&self.manager.voice.start(self, &sdp)?),
            Request::VoiceEnd { call_id } => {
                self.manager.voice.end(&call_id)?;
                null()
            }
            Request::VoiceMute { call_id, muted } => {
                self.manager.voice.mute(self, &call_id, muted)?;
                null()
            }
            Request::ManagerLoginProviders => json(&self.manager.login_providers(self)?),
            Request::ManagerLogin { provider } => {
                self.manager.login(self, &provider)?;
                null()
            }
            Request::ManagerLoginInput { provider, value } => {
                self.manager.login_input(self, &provider, &value)?;
                null()
            }
            Request::ManagerLoginCancel => {
                self.manager.login_cancel(self);
                null()
            }
            Request::ManagerLogout { provider } => {
                self.manager.logout(self, &provider)?;
                null()
            }
            Request::PaneVoiceStart { pane, sdp_offer } => {
                let window = conn.ok_or("only a window connection can start a voice call")?;
                json(&self.pane_voice_start(&pane, &sdp_offer, window)?)
            }
            Request::PaneTmux { pane } => {
                let (server, target) = self.tmux_pane(&pane)?;
                json(&(server.generation(), target.to_string()))
            }
            Request::PaneSignIn { pane, link } => {
                self.pane_sign_in(pane, link)?;
                null()
            }
            Request::PaneVoiceStop { pane, call } => {
                self.pane_voice_stop(&pane, call.as_deref())?;
                null()
            }
            Request::PaneVoiceRegister { .. }
            | Request::PaneVoiceAnswer { .. }
            | Request::PaneVoicePhase { .. }
            | Request::PaneVoiceTranscript { .. }
            | Request::PaneVoiceEnded { .. }
            | Request::PaneVoiceAsk => {
                Err("only a pane's voice extension sends this, on its own link".to_owned())
            }
        }
    }

    /// A secret was stored or removed: the Telegram gateway reads its token again.
    fn secret_changed(&self, name: SecretName) -> Result<(), String> {
        match name {
            SecretName::TelegramToken => self.telegram()?.reload(),
        }
        Ok(())
    }

    /// Opening a folder can succeed even when macOS denies reading its contents.
    fn check_agent_folder(&self, cwd: &str) -> Result<(), String> {
        if self.tmux().generation().is_some() {
            fs::read_dir(cwd).and_then(|mut entries| entries.next().transpose()).map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    format!("macOS blocked access to {cwd}. Choose the folder again in Cyberspace or allow it in System Settings → Privacy & Security → Files and Folders.")
                } else {
                    format!("cannot read {cwd}: {e}")
                }
            })?;
        }
        Ok(())
    }

    /// Show the windows a sign-in page that a program in `pane` opened.
    /// Nothing about the link is stored or logged.
    fn pane_sign_in(&self, pane: PaneId, link: SignInLink) -> Result<(), String> {
        if !self.remote {
            return Err("this deck runs on the laptop, where links open by themselves".to_owned());
        }
        let st = self.lock();
        if !st.panes.contains_key(&pane) {
            return Err(no_pane(&pane));
        }
        if st.windows.is_empty() {
            return Err("the Cyberspace window is not open".to_owned());
        }
        st.tell_windows(Event::PaneSignIn { pane, link });
        Ok(())
    }

    /// The tmux pane of a deck pane, for its screen and keys.
    fn tmux_pane(&self, pane: &PaneId) -> Result<(Arc<Tmux>, TmuxPane), String> {
        let st = self.lock();
        let live = st.panes.get(pane).ok_or_else(|| no_pane(pane))?;
        live.tmux_pane
            .map(|target| (Arc::clone(&live.server), target))
            .ok_or_else(|| format!("the terminal of {pane} is not ready"))
    }

    /// `PATH` for harness lookups and panes: `base` when a client gave one,
    /// else the login shell's PATH before deckd's own, else deckd's own.
    /// The folder of this `deck` always comes first, then the runtimes
    /// installed under the root.
    pub(crate) fn search_path(&self, base: Option<&str>) -> OsString {
        let base = match base {
            Some(b) => Some(OsString::from(b)),
            None => match self.login.get() {
                Ok(login) => Some(login),
                Err(_) => std::env::var_os("PATH"),
            },
        };
        let mut first = vec![self.deck_dir.clone()];
        first.extend(tools::tool_dirs(&self.paths.layout.tools()));
        agents::search_path(&first, base.as_deref())
    }

    // ---- commands ----

    fn pane_open(&self, p: PaneOpen, who: Actor) -> Result<PaneInfo, String> {
        p.validate().map_err(|e| e.to_string())?;
        if let Some(t) = &p.task {
            self.lock().linkable(t)?;
        }
        let info = self.launch(Launch {
            lamp: lamps::first_lamp(p.kind),
            kind: p.kind,
            title: p.title,
            cwd: p.cwd,
            argv: p.argv,
            env: p.env,
            harness: p.harness,
            model: p.model,
            workspace: p.workspace,
            task: p.task,
        })?;
        if let Some(t) = &info.task {
            self.lock().link_note(t, &info.id, true, who, &self.log);
        }
        Ok(info)
    }

    /// Link a pane to a task, or unlink it with `None`. Each task it
    /// leaves or joins gets a history line.
    fn pane_task(
        &self,
        pane: &PaneId,
        task: Option<TaskId>,
        who: Actor,
    ) -> Result<PaneInfo, String> {
        let mut st = self.lock();
        if let Some(t) = &task {
            st.linkable(t)?;
        }
        let mut old = None;
        let changed = st
            .change(pane, &self.log, |row| {
                if row.info.task == task {
                    return false;
                }
                old = std::mem::replace(&mut row.info.task, task.clone());
                true
            })
            .ok_or_else(|| no_pane(pane))?;
        if changed {
            if let Some(o) = &old {
                st.link_note(o, pane, false, who, &self.log);
            }
            if let Some(t) = &task {
                st.link_note(t, pane, true, who, &self.log);
            }
        }
        st.panes
            .get(pane)
            .map(|l| l.row.info.clone())
            .ok_or_else(|| no_pane(pane))
    }

    fn agent_open(&self, a: AgentOpen) -> Result<PaneInfo, String> {
        a.validate().map_err(|e| e.to_string())?;
        self.open_agent(a, None)
    }

    /// Open an agent pane from its manifest; `task` when a task step runs it.
    fn open_agent(&self, a: AgentOpen, task: Option<TaskId>) -> Result<PaneInfo, String> {
        let folder = fs::canonicalize(&a.cwd)
            .map_err(|e| format!("cannot open the folder {}: {e}", a.cwd))?;
        if !folder.is_dir() {
            return Err(format!("{} is not a folder", a.cwd));
        }
        let cwd = folder
            .to_str()
            .ok_or("the folder is not a UTF-8 path")?
            .to_owned();
        let plan = self
            .harnesses
            .plan(&a, self.deck_str()?, &self.paths.hooks)?;
        self.launch(Launch {
            kind: PaneKind::Agent,
            title: a.title,
            cwd,
            argv: plan.argv,
            env: plan.env,
            harness: Some(a.harness),
            model: a.model,
            workspace: a.workspace,
            lamp: lamps::first_lamp(PaneKind::Agent),
            task,
        })
    }

    fn deck_str(&self) -> Result<&str, String> {
        self.deck_path
            .to_str()
            .ok_or_else(|| "the deck binary is not at a UTF-8 path".to_owned())
    }

    /// Start a pane in its own tmux session and remember it.
    fn launch(&self, l: Launch) -> Result<PaneInfo, String> {
        if l.kind == PaneKind::Agent {
            self.check_agent_folder(&l.cwd)?;
        }
        let folder = (l.kind == PaneKind::Agent).then(|| agents::real_folder(&l.cwd));
        let id = {
            let mut st = self.lock();
            if let Some(owner) = folder.as_deref().and_then(|f| st.folder_owner(f)) {
                return Err(owner);
            }
            let id = st.store.next_pane().map_err(|e| e.to_string())?;
            if let Some(f) = folder {
                st.pending.insert(id.clone(), f);
            }
            id
        };
        let pane_env = || {
            self.pane_env(
                &id,
                &l.env,
                l.harness.as_deref(),
                l.workspace.as_deref(),
                l.task.as_ref(),
            )
        };
        let mut env = pane_env();
        // A program you installed after deckd started is on the login
        // shell's PATH but not on the one read at start: ask the shell again
        // before giving up, so the pane does not die at once with
        // "env: 'pnpm': No such file or directory".
        let program = l.argv.first().map(String::as_str).unwrap_or_default();
        let found = |env: &BTreeMap<String, String>| {
            let path = env.get("PATH").map(OsString::from).unwrap_or_default();
            agents::find_program(program, &path).is_some()
        };
        if !found(&env) {
            let _ = self.login.refresh();
            env = pane_env();
        }
        if !found(&env) {
            self.lock().pending.remove(&id);
            let program = deck_proto::text::clean_line(program, 80);
            return Err(format!(
                "{program} is not installed on this host, or not on the PATH of your login \
                 shell there. Install it, check that `{program}` runs in a new ssh session, \
                 then try again"
            ));
        }
        let server = self.tmux();
        let started = server.new_session(&id, &l.cwd, &l.argv, &env, COLS, ROWS);
        // Read before the lock: on macOS this runs `ps`.
        let start = match &started {
            Ok(NewPane { pid: Some(pid), .. }) => proc::start(*pid),
            _ => None,
        };
        let mut st = self.lock();
        st.pending.remove(&id);
        let started = match started {
            Ok(p) => p,
            Err(e) => return Err(e.to_string()),
        };
        // The task may have gone to the archive while the pane started.
        if let Some(e) = l.task.as_ref().and_then(|t| st.linkable(t).err()) {
            drop(st);
            let _ = server.kill_session(&id);
            return Err(e);
        }
        let info = PaneInfo {
            id: id.clone(),
            kind: l.kind,
            title: l.title,
            cwd: l.cwd,
            harness: l.harness,
            model: l.model,
            workspace: l.workspace,
            lamp: l.lamp,
            unseen: false,
            summary: None,
            session: None,
            exit: None,
            task: l.task,
            created: now(),
            voice: false,
        };
        let row = PaneRow {
            tmux_boot: server.generation(),
            info: info.clone(),
            hook_lamp: None,
            state_time: 0,
            ended: false,
        };
        if let Err(e) = st.store.insert(&row, self.host.as_str()) {
            drop(st);
            let _ = server.kill_session(&id);
            return Err(e.to_string());
        }
        let voice_root = self.record_root(&mut st, &id, started, start.as_deref());
        st.panes.insert(
            id.clone(),
            Live {
                server,
                row,
                born: Instant::now(),
                activity: 0,
                captured: None,
                pid: started.pid,
                tmux_pane: Some(started.pane),
                start,
                run_known: started.pid.is_some(),
                voice_root,
                voice_revoked: false,
            },
        );
        st.emit(Event::PaneOpened(info.clone()));
        drop(st);
        let harness = info.harness.as_deref().unwrap_or("-");
        self.log
            .line(format!("open {id} {:?} harness {harness}", info.kind));
        Ok(info)
    }

    /// Store the process deckd just started in a pane, the only one its
    /// voice trusts, and clear a revocation. None without a pid or start.
    fn record_root(
        &self,
        st: &mut State,
        pane: &PaneId,
        started: NewPane,
        start: Option<&str>,
    ) -> Option<PaneRoot> {
        let root = PaneRoot {
            tmux_pane: started.pane,
            pid: started.pid?,
            start: start?.to_owned(),
        };
        if let Err(e) = st.store.set_root(pane, &root) {
            self.log
                .line(format!("{pane} has no voice: cannot save its process: {e}"));
            return None;
        }
        Some(root)
    }

    /// The pane's env: what the client or manifest asked for, then the
    /// deck's own variables, which always win (SPEC 12).
    fn pane_env(
        &self,
        id: &PaneId,
        base: &BTreeMap<String, String>,
        harness: Option<&str>,
        workspace: Option<&str>,
        task: Option<&TaskId>,
    ) -> BTreeMap<String, String> {
        let mut env = base.clone();
        let mut path = self.search_path(env.get("PATH").map(String::as_str));
        if self.remote {
            path = agents::search_path(std::slice::from_ref(&self.paths.shims), Some(&path));
        }
        env.insert("PATH".into(), path.to_string_lossy().into_owned());
        // The homes of runtimes under the root: cargo finds its toolchain
        // only through RUSTUP_HOME. A client's own value wins.
        for (k, v) in tools::tool_env(&self.paths.layout.tools()) {
            env.entry(k).or_insert(v);
        }
        env.retain(|k, _| !k.starts_with("DECK_"));
        env.insert("DECK_PANE".into(), id.to_string());
        env.insert(
            "DECK_HOME".into(),
            self.paths.home.to_string_lossy().into_owned(),
        );
        env.insert(
            "DECK_SOCK".into(),
            self.paths.sock.to_string_lossy().into_owned(),
        );
        env.insert("DECK_TMUX_SOCKET".into(), tmux_socket());
        if let Some(h) = harness {
            env.insert("DECK_HARNESS".into(), h.to_owned());
        }
        if let Some(w) = workspace {
            env.insert("DECK_WORKSPACE".into(), w.to_owned());
        }
        if let Some(t) = task {
            env.insert("DECK_TASK".into(), t.to_string());
        }
        env
    }

    /// Start an ended agent again in its own pane with the manifest's resume
    /// template and its session id (SPEC 11.5). After a reboot the tmux
    /// session is gone, so it is made again under the same name.
    fn pane_resume(&self, pane: &PaneId) -> Result<PaneInfo, String> {
        let (row, session, harness, recorded, server) = {
            let mut st = self.lock();
            let live = st.panes.get(pane).ok_or_else(|| no_pane(pane))?;
            let row = live.row.clone();
            let recorded = live.tmux_pane;
            let server = Arc::clone(&live.server);
            if row.info.kind != PaneKind::Agent {
                return Err(format!("{pane} is not an agent pane"));
            }
            if !row.ended {
                return Err(format!("{pane} still runs"));
            }
            let session = row
                .info
                .session
                .clone()
                .ok_or_else(|| format!("{pane} has no session id to resume"))?;
            let harness = row
                .info
                .harness
                .clone()
                .ok_or_else(|| format!("{pane} has no harness"))?;
            let folder = agents::real_folder(&row.info.cwd);
            if let Some(owner) = st.folder_owner(&folder) {
                return Err(owner);
            }
            st.pending.insert(pane.clone(), folder);
            (row, session, harness, recorded, server)
        };
        self.voice_forget(pane);
        let started = (|| {
            let plan = self.harnesses.resume_plan(
                &harness,
                row.info.model.as_deref(),
                &session,
                self.deck_str()?,
                &self.paths.hooks,
            )?;
            let env = self.pane_env(
                pane,
                &plan.env,
                Some(&harness),
                row.info.workspace.as_deref(),
                None,
            );
            let cwd = &row.info.cwd;
            self.check_agent_folder(cwd)?;
            let fail = |e: deck_runtime::TmuxError| e.to_string();
            let started = match server.session(pane).map_err(fail)? {
                Some(s) => {
                    // Only the pane the deck started is run again, and only
                    // when its process ended; the session is never killed, so
                    // no pane another program moved in dies with it.
                    let deck = s.deck_pane(recorded).ok_or_else(|| {
                        format!(
                            "the tmux session of {pane} holds panes the deck did not start; close them, then resume again"
                        )
                    })?;
                    if !deck.dead {
                        return Err(format!("the agent of {pane} still runs in its tmux pane"));
                    }
                    let target = deck.pane;
                    server
                        .respawn(target, cwd, &plan.argv, &env)
                        .map_err(fail)?;
                    let pid = server
                        .session(pane)
                        .map_err(fail)?
                        .and_then(|n| n.deck_pane(Some(target)).and_then(|p| p.pid));
                    NewPane { pane: target, pid }
                }
                None => server
                    .new_session(pane, cwd, &plan.argv, &env, COLS, ROWS)
                    .map_err(fail)?,
            };
            let start = started.pid.and_then(proc::start);
            Ok::<_, String>((started, start))
        })();
        let mut st = self.lock();
        st.pending.remove(pane);
        let (started, start) = started?;
        // deckd started this process itself: it may use voice again.
        let voice_root = self.record_root(&mut st, pane, started, start.as_deref());
        let live = st.panes.get_mut(pane).ok_or_else(|| no_pane(pane))?;
        // The next tmux listing may predate the respawn; it must not end the pane again.
        live.born = Instant::now();
        live.captured = None;
        live.pid = started.pid;
        live.tmux_pane = Some(started.pane);
        live.start = start;
        live.run_known = started.pid.is_some();
        live.voice_root = voice_root;
        live.voice_revoked = false;
        st.change(pane, &self.log, |row| {
            row.ended = false;
            row.info.exit = None;
            row.info.lamp = lamps::first_lamp(PaneKind::Agent);
            row.hook_lamp = None;
            true
        });
        let info = st
            .panes
            .get(pane)
            .map(|l| l.row.info.clone())
            .ok_or_else(|| no_pane(pane))?;
        drop(st);
        self.log.line(format!("resume {pane} harness {harness}"));
        Ok(info)
    }

    fn pane_close(&self, pane: &PaneId) -> Result<(), String> {
        let server = self
            .lock()
            .panes
            .get(pane)
            .map(|live| Arc::clone(&live.server))
            .ok_or_else(|| no_pane(pane))?;
        server.kill_session(pane).map_err(|e| e.to_string())?;
        let mut st = self.lock();
        st.installs.remove(pane);
        let Some(gone) = st.panes.remove(pane) else {
            return Ok(());
        };
        st.store.delete(pane).map_err(|e| e.to_string())?;
        st.emit(Event::PaneRemoved { pane: pane.clone() });
        drop(st);
        let _ = fs::remove_file(state_file(&self.paths, pane));
        self.voice_forget(pane);
        // The workdir it worked in is idle from now on.
        self.stamp_workdirs(Some(&gone.row.info.cwd));
        self.log.line(format!("close {pane}"));
        Ok(())
    }

    fn pane_capture(&self, pane: &PaneId, lines: u16) -> Result<Captured, String> {
        let (server, target) = self.tmux_pane(pane)?;
        let text = server
            .capture(target, lines.min(MAX_CAPTURE_LINES), false)
            .map_err(|e| e.to_string())?;
        Ok(Captured {
            text: keep_end(text, MAX_CAPTURE_BYTES),
        })
    }

    fn state_report(&self, mut report: StateReport) -> Result<(), String> {
        report.sanitize().map_err(|e| e.to_string())?;
        let mut st = self.lock();
        st.change(&report.pane, &self.log, |row| {
            lamps::apply_report(row, &report)
        })
        .ok_or_else(|| no_pane(&report.pane))?;
        Ok(())
    }

    // ---- the monitor ----

    fn monitor(self: Arc<Self>) {
        let mut stamped: Option<Instant> = None;
        while !self.stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(1));
            if self.tick() {
                let me = self.clone();
                thread::spawn(move || me.after_install());
            }
            self.check_steps();
            self.escalate_stops();
            self.expire_asks();
            if stamped.is_none_or(|t| t.elapsed() >= STAMP_EVERY) {
                self.stamp_workdirs(None);
                stamped = Some(Instant::now());
            }
        }
    }

    /// One pass of the state engine: process exits, screen rules, and
    /// state files that hooks wrote while deckd was away. True when an
    /// install pane ended in this pass.
    fn tick(&self) -> bool {
        let listed_at = Instant::now();
        let mut servers = BTreeMap::new();
        for live in self.lock().panes.values() {
            servers
                .entry(live.row.tmux_boot)
                .or_insert_with(|| Arc::clone(&live.server));
        }
        let mut listings = BTreeMap::new();
        for (generation, server) in servers {
            match server.list_sessions() {
                Ok(sessions) => {
                    listings.insert(generation, sessions);
                }
                Err(e) => self.log.line(format!("tmux: {e}")),
            }
        }
        let by_name: HashMap<_, _> = listings
            .iter()
            .flat_map(|(&generation, sessions)| {
                sessions
                    .iter()
                    .map(move |s| ((generation, s.name.as_str()), s))
            })
            .collect();

        let mut installed = false;
        // Panes that ended in this pass; their voice links go.
        let mut ended_voice = Vec::new();

        let harness_set = self.harnesses.current();
        let mut screens = Vec::new();
        // Panes whose process start is not read yet.
        let mut unstarted = Vec::new();
        // Panes whose process another program replaced (`respawn-pane`).
        let mut replaced = Vec::new();
        {
            let mut st = self.lock();
            // A headless step prints JSON, not a screen: rules would misread it.
            let headless = st.headless_panes();
            let ids: Vec<PaneId> = st.panes.keys().cloned().collect();
            for id in ids {
                // A pane being resumed changes its process under deckd's
                // own hand: the listing may show the new one before resume
                // records it.
                if st.pending.contains_key(&id) {
                    continue;
                }
                let Some(live) = st.panes.get_mut(&id) else {
                    continue;
                };
                if live.born > listed_at {
                    continue;
                }
                // The deck's pane is the one it recorded, wherever the
                // session's current window is; when it left the session, the
                // deck's pane is gone. Without a record (after a restart) the
                // session's only pane is taken; with more there is no telling.
                if !listings.contains_key(&live.row.tmux_boot) {
                    continue;
                }
                let session = by_name.get(&(live.row.tmux_boot, id.as_str())).copied();
                let deck = session.and_then(|s| s.deck_pane(live.tmux_pane));
                // A pane id tmux listed twice: a forged line. Nothing about
                // this pane is known this time.
                if deck.is_some_and(|p| p.doubtful) {
                    continue;
                }
                if let Some(p) = deck {
                    live.tmux_pane.get_or_insert(p.pane);
                } else if let Some(s) =
                    session.filter(|_| live.tmux_pane.is_none() && !live.row.ended)
                {
                    self.log.line(format!(
                        "{id}: its tmux session has {} panes and none is known as the deck's; counted as ended",
                        s.panes.len()
                    ));
                }
                let pid = deck.and_then(|p| p.pid);
                let mut foreign = false;
                if live.pid != pid {
                    // deckd records the process of each run it starts (launch,
                    // resume); any other new process in the pane was started by
                    // another program. The first process seen after deckd
                    // starts is taken on.
                    foreign = live.run_known && pid.is_some();
                    live.pid = pid;
                    live.start = None;
                    live.run_known |= pid.is_some();
                }
                if let (Some(pid), None, false) = (live.pid, &live.start, foreign) {
                    unstarted.push((id.clone(), pid));
                }
                if foreign {
                    // No voice link from now on, until deckd starts the
                    // pane's process again.
                    st.revoke_voice(&id, &self.log);
                    replaced.push(id.clone());
                }
                let process = match deck {
                    None => Process::Gone,
                    Some(p) if p.dead => Process::Exited { exit: p.exit },
                    Some(_) => Process::Running,
                };
                let ended = st.change(&id, &self.log, |row| lamps::apply_process(row, &process));
                if ended == Some(true) && st.installs.remove(&id) {
                    installed = true;
                }
                if ended == Some(true)
                    && st.panes.get(&id).is_some_and(|l| l.row.ended)
                    && st.voices.knows(&id)
                {
                    ended_voice.push(id.clone());
                }

                let Some(live) = st.panes.get_mut(&id) else {
                    continue;
                };
                let row = &live.row;
                let (Some(deck), Some(harness)) = (deck, row.info.harness.as_deref()) else {
                    continue;
                };
                if row.ended
                    || row.info.kind != PaneKind::Agent
                    || headless.contains(&id)
                    || agents::screen(&harness_set, harness).is_none()
                {
                    continue;
                }
                let quiet = live.captured.is_some_and(|t| t.elapsed() < QUIET_CAPTURE);
                if deck.activity == live.activity && quiet {
                    continue;
                }
                live.activity = deck.activity;
                live.captured = Some(Instant::now());
                if let Some(tp) = live.tmux_pane {
                    screens.push((id, harness.to_owned(), Arc::clone(&live.server), tp));
                }
            }
        }

        for (id, harness, server, tp) in screens {
            let Some((rules, has_hooks)) = agents::screen(&harness_set, &harness) else {
                continue;
            };
            let Ok(screen) = server.capture(tp, SCREEN_LINES, false) else {
                continue;
            };
            let found = rules.classify(&screen).map(|c| c.lamp);
            let mut st = self.lock();
            st.change(&id, &self.log, |row| {
                lamps::apply_screen(row, has_hooks, found)
            });
        }

        for (id, pid) in unstarted {
            let Some(start) = proc::start(pid) else {
                continue;
            };
            let mut st = self.lock();
            let Some(live) = st.panes.get_mut(&id).filter(|l| l.pid == Some(pid)) else {
                continue;
            };
            // The stored process's pid with another start: deckd's process
            // is gone and another one has its pid.
            let reused = !live.voice_revoked
                && live
                    .voice_root
                    .as_ref()
                    .is_some_and(|r| r.pid == pid && r.start != start);
            live.start = Some(start);
            if reused {
                st.revoke_voice(&id, &self.log);
                replaced.push(id);
            }
        }
        for id in replaced {
            self.voice_replaced(&id);
        }
        for id in &ended_voice {
            self.voice_forget(id);
        }
        self.read_state_files();
        installed
    }

    /// Apply the reports that `deck state` saved to files when it could not
    /// reach deckd. Each file is taken (renamed) before it is read, so a
    /// newer report written meanwhile is never lost.
    fn read_state_files(&self) {
        let Ok(entries) = fs::read_dir(&self.paths.state) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            let Ok(pane) = PaneId::try_from(stem) else {
                continue;
            };
            let taken = self.paths.state.join(format!(".taken-{stem}"));
            if fs::rename(entry.path(), &taken).is_err() {
                continue;
            }
            let report = read_state_file(&taken);
            let _ = fs::remove_file(&taken);
            let Some(mut report) = report.filter(|r| r.pane == pane) else {
                continue;
            };
            if report.sanitize().is_err() {
                continue;
            }
            let mut st = self.lock();
            st.change(&pane, &self.log, |row| {
                report.time >= row.state_time && lamps::apply_report(row, &report)
            });
        }
    }
}

/// The fallback file of a pane's hook reports.
pub fn state_file(paths: &Paths, pane: &PaneId) -> PathBuf {
    paths.state.join(format!("{pane}.json"))
}

pub fn read_state_file(path: &Path) -> Option<StateReport> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX_STATE_FILE)
        .read_to_string(&mut text)
        .ok()?;
    serde_json::from_str(&text).ok()
}

fn hello_problem(h: &Hello) -> Option<String> {
    // A voice extension is a file deckd installs, not a build of the deck:
    // only the protocol must match.
    let version_ok = h.version == VERSION || h.client == ClientKind::PaneExt;
    (h.proto != PROTO || !version_ok).then(|| {
        format!(
            "deckd speaks proto {PROTO} at version {VERSION}, the client proto {} at version {}; update deck",
            h.proto, h.version
        )
    })
}

fn kind_name(k: ClientKind) -> &'static str {
    match k {
        ClientKind::Window => "window",
        ClientKind::Cli => "cli",
        ClientKind::Hook => "hook",
        ClientKind::Manager => "manager",
        ClientKind::PaneExt => "pane extension",
    }
}

fn no_pane(pane: &PaneId) -> String {
    format!("no pane {pane}")
}

/// The end of `text`, at most `max` bytes, cut at a line start when it can be.
fn keep_end(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let cut = &text[start..];
    if text.as_bytes()[start - 1] == b'\n' {
        return cut.to_owned();
    }
    cut.find('\n').map_or(cut, |i| &cut[i + 1..]).to_owned()
}

fn send(tx: &SyncSender<Arc<str>>, answer: Answer) -> Result<(), ()> {
    tx.send(Arc::from(ServerFrame::Answer(answer).to_line()))
        .map_err(|_| ())
}

/// The one thread that writes to a client's socket.
fn writer(mut stream: UnixStream, rx: Receiver<Arc<str>>) {
    for line in rx {
        if write_line(&mut stream, &line).is_err() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
    }
}

fn write_line(stream: &mut UnixStream, line: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    stream.write_all(&buf)
}

/// One line, without its newline. `None` at the end of the stream. A line
/// longer than `MAX_LINE` or not UTF-8 is an error.
fn read_line(reader: &mut BufReader<UnixStream>) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Refuse a peer that runs as another user.
fn same_user(stream: &UnixStream) -> Result<(), String> {
    let me = nix::unistd::geteuid();
    let peer = peer_uid(stream).map_err(|e| format!("cannot read the peer's user: {e}"))?;
    if peer == me {
        Ok(())
    } else {
        Err(format!("peer uid {peer} is not {me}"))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> nix::Result<nix::unistd::Uid> {
    let cred = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?;
    Ok(nix::unistd::Uid::from_raw(cred.uid()))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_uid(stream: &UnixStream) -> nix::Result<nix::unistd::Uid> {
    nix::unistd::getpeereid(stream).map(|(uid, _)| uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_ids_fit_javascript_numbers() {
        for _ in 0..100 {
            let b = new_boot();
            assert!(b > 0 && b < (1 << 53));
        }
        assert_ne!(new_boot(), new_boot());
    }

    #[test]
    fn captures_keep_whole_lines_at_the_end() {
        assert_eq!(keep_end("a\nb\nc\n".into(), 100), "a\nb\nc\n");
        assert_eq!(keep_end("aaaa\nbb\ncc\n".into(), 7), "bb\ncc\n");
        assert_eq!(keep_end("aaaa\nbb\ncc\n".into(), 6), "bb\ncc\n");
        assert_eq!(keep_end("aaaa\nbb\ncc\n".into(), 5), "cc\n");
        assert_eq!(keep_end("ééé\nx\n".into(), 3), "x\n");
    }
}
