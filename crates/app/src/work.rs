//! What the project, workspace and sync work share (SPEC 9, 10.2, 10.3):
//! where the deck runs, deckd calls, the runners going on, events for the
//! window, and the sync rules of a folder.

use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deck_gitops::Git;
use deck_proto::text::clean_line;
use deck_proto::{ProjectStage, Request, WorkspaceId};
use deck_sync::{
    Act, Endpoint, Mutagen, Pick, Policy, PolicyOptions, SessionKey, SessionSpec, SessionStatus,
    SyncEngine, SyncMode, build_policy, ids,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{self, Config, RepoSync};
use crate::link::Link;
use crate::places::{Places, WsPlace};
use crate::ssh::{self, Host, RemotePath, Target};
use crate::{lock, loginpath};

/// What a stage error, a sync message and an event detail may hold
/// (`deck_proto::projects::MAX_MESSAGE`).
pub const MAX_MESSAGE: usize = deck_proto::projects::MAX_MESSAGE;
/// deckd calls that copy or delete a whole folder.
pub const LONG_CALL: Duration = Duration::from_secs(600);
/// How long a sync action waits for the monitor to finish a look.
const CLAIM_WAIT: Duration = Duration::from_secs(15);
/// The most of a file hashed for the laptop-code watch; past it, the size
/// stands in for the content.
const MAX_HASHED: u64 = 4 << 20;

pub const MUTAGEN_MISSING: &str = "Mutagen is not installed on this laptop, and remote mode \
     needs it for sync. Install it with `brew install mutagen-io/mutagen/mutagen`";

/// Where the work tells the window what happens: Tauri events in the app,
/// a channel in tests.
pub trait Events: Send + Sync + 'static {
    fn emit(&self, name: &str, payload: Value);
}

/// The stage runners and sync actions going on, by project id, workspace
/// id or laptop folder. One at a time for each.
#[derive(Default)]
pub struct Runs(Mutex<HashMap<String, &'static str>>);

/// A claim on one key. Dropping it lets the next one run.
pub struct Running {
    runs: Arc<Runs>,
    key: String,
}

impl Runs {
    /// Claim `key` for `what` (like "the project stages"), or say what runs.
    pub fn claim(self: &Arc<Self>, key: &str, what: &'static str) -> Result<Running, String> {
        let mut map = lock(&self.0);
        if let Some(running) = map.get(key) {
            return Err(format!("{running} of {key} is running; wait for it to end"));
        }
        map.insert(key.to_owned(), what);
        Ok(Running {
            runs: Arc::clone(self),
            key: key.to_owned(),
        })
    }

    /// Like [`Runs::claim`], but waits a little for a short one to end:
    /// for sync actions, which meet the monitor's quick looks.
    pub fn claim_soon(self: &Arc<Self>, key: &str, what: &'static str) -> Result<Running, String> {
        let end = Instant::now() + CLAIM_WAIT;
        loop {
            match self.claim(key, what) {
                Ok(running) => return Ok(running),
                Err(e) if Instant::now() >= end => return Err(e),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.runs.0).remove(&self.key);
    }
}

/// A request to stop a long run, like the project stages. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// What lives as long as the app.
#[derive(Default)]
pub struct Shared {
    pub runs: Arc<Runs>,
    pub sync: crate::syncmon::View,
    /// The stage each project failed in, so Retry starts there.
    pub failed: Mutex<HashMap<String, ProjectStage>>,
    /// How to stop the project stages that run, by project id.
    pub stops: Mutex<HashMap<String, Stop>>,
}

/// Where deckd and the panes run.
#[derive(Clone)]
pub enum Where {
    Local,
    Remote(Remote),
}

#[derive(Clone)]
pub struct Remote {
    pub target: Target,
    pub deck: RemotePath,
    /// The host as Mutagen takes it, or why sync cannot reach it.
    pub sync_host: Result<String, String>,
}

/// The ssh host Mutagen connects to. Mutagen runs the system ssh with
/// `~/.ssh/config` only: it has no way to take another config file or a
/// port outside a Host entry.
pub fn sync_host(host: &Host, config: Option<&Path>) -> Result<String, String> {
    if let Some(config) = config {
        return Err(format!(
            "Sync runs through Mutagen, which reads only ~/.ssh/config, not the ssh config \
             file in the settings ({}). Put a Host entry for {host} in ~/.ssh/config, then \
             clear the ssh config setting",
            config.display()
        ));
    }
    if host.port().is_some() {
        return Err(format!(
            "Sync cannot take a port in the host ({host}). Add a Host entry with that Port \
             to ~/.ssh/config and use its name as the host"
        ));
    }
    Ok(host.dest().to_owned())
}

/// The host sync goes to under `config`, as Mutagen takes it. `None` in
/// local mode, and for a host Mutagen cannot reach: no session of the deck
/// syncs with it.
pub fn sync_dest(config: &Config) -> Option<String> {
    let remote = config.active_remote()?;
    sync_host(&remote.host, remote.ssh_config.as_deref()).ok()
}

/// The folder of the laptop's own record for the deck `config` names
/// (`places`): `<deck home>/app/local`, or one for each host and deck
/// path, since project and workspace ids are that deckd's own.
pub fn place_dir(home: &Path, config: &Config) -> PathBuf {
    let app = ssh::deck_home(home).join("app");
    match config.active_remote() {
        None => app.join("local"),
        Some(r) => {
            let mut hash = Sha256::new();
            for part in [r.host.dest().to_ascii_lowercase().as_str(), r.deck.as_str()] {
                hash.update(part.as_bytes());
                hash.update([0]);
            }
            app.join(format!(
                "remote-{}",
                crate::host::hex(&hash.finalize()[..8])
            ))
        }
    }
}

/// Pause every running deck session `stray` picks, with Mutagen's daemon
/// started first. Only a pause: a host gets no flush, and the laptop
/// folders keep their files (SPEC 9.10). Returns the sessions it read.
pub fn pause_where(
    mutagen: &Mutagen,
    stray: impl Fn(&SessionStatus) -> bool,
) -> Result<Vec<SessionStatus>, String> {
    start_daemon(mutagen)?;
    let sessions = mutagen.list_all().map_err(|e| e.to_string())?;
    let picked = ids(sessions.iter().filter(|s| s.runs() && stray(s)));
    mutagen
        .act(Act::Pause, Pick::Ids(&picked))
        .map_err(|e| format!("could not pause the sync sessions: {e}"))?;
    Ok(sessions)
}

/// Everything one command needs. Made fresh from the settings for each
/// command, so it follows them; tests make their own.
#[derive(Clone)]
pub struct Ctx {
    pub link: Arc<Link>,
    pub at: Where,
    /// The VPS sync tool, or why it is unavailable. Local commands do not set it up.
    pub mutagen: Result<Mutagen, String>,
    /// The laptop's own record of project and workspace folders.
    pub places: Places,
    pub sync_rules: Vec<RepoSync>,
    pub events: Arc<dyn Events>,
    pub shared: Arc<Shared>,
}

impl Ctx {
    pub fn from_settings(
        home: &Path,
        link: &Arc<Link>,
        shared: &Arc<Shared>,
        events: &Arc<dyn Events>,
    ) -> Result<Ctx, String> {
        let config = config::load(home)?;
        let at = match config.active_remote() {
            None => Where::Local,
            Some(r) => {
                let target = crate::target(home, r.host.clone(), r.ssh_config.clone())?;
                Where::Remote(Remote {
                    sync_host: sync_host(&target.host, target.config.as_deref()),
                    target,
                    deck: r.deck.clone(),
                })
            }
        };
        let mutagen = match &at {
            Where::Local => Err("Local workspaces do not sync".into()),
            Where::Remote(_) => find_mutagen(home),
        };
        Ok(Ctx {
            link: Arc::clone(link),
            at,
            mutagen,
            places: Places::new(place_dir(home, &config)),
            sync_rules: config.sync,
            events: Arc::clone(events),
            shared: Arc::clone(shared),
        })
    }

    pub fn remote(&self) -> Option<&Remote> {
        match &self.at {
            Where::Remote(r) => Some(r),
            Where::Local => None,
        }
    }

    pub fn mutagen(&self) -> Result<&Mutagen, String> {
        self.mutagen.as_ref().map_err(Clone::clone)
    }

    /// One deckd call, its answer read as `T`.
    pub fn call<T: DeserializeOwned>(&self, req: Request) -> Result<T, String> {
        answer(self.link.call(req)?)
    }

    pub fn call_long<T: DeserializeOwned>(&self, req: Request) -> Result<T, String> {
        answer(self.link.call_within(req, LONG_CALL)?)
    }

    pub fn emit(&self, name: &str, payload: impl Serialize) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.events.emit(name, value);
        }
    }

    /// The sync rules of the folder `root` of the project at `repo`: the
    /// repo's ignores, the built-in rules, your global excludes and the
    /// repo's own `[[sync]]` settings. A project folder that is not a git
    /// repo has no git settings, so no global excludes.
    pub fn policy(&self, repo: &Path, root: &Path) -> Result<Policy, String> {
        let global_excludes = if crate::places::has_git(repo) {
            Git::open(repo)
                .and_then(|g| g.excludes_file())
                .map_err(|e| e.to_string())?
        } else {
            None
        };
        let opts = PolicyOptions {
            global_excludes,
            user: config::sync_rules(&self.sync_rules, repo),
        };
        build_policy(root, &opts).map_err(|e| e.to_string())
    }
}

fn answer<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value)
        .map_err(|e| format!("deckd gave an answer that could not be read: {e}"))
}

/// One clean line of at most `max` bytes, for a record or an event.
pub fn fit(text: &str, max: usize) -> String {
    let line = clean_line(text, max);
    if line.len() <= max {
        return line;
    }
    let mut cut = max.saturating_sub('…'.len_utf8());
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &line[..cut])
}

/// Unix seconds.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A path as text, for deckd. The deck only takes UTF-8 paths.
pub fn path_text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("{} is not a UTF-8 path", path.display()))
}

/// The ecosystems of a policy by their names: `node`, `rust` and so on.
pub fn ecosystems(policy: &Policy) -> Vec<String> {
    policy
        .ecosystems
        .iter()
        .filter_map(|e| serde_json::to_value(e).ok())
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// The steady sync session of a workspace: its laptop folder against its
/// host workdir (SPEC 9.2), both from the laptop's record.
pub fn session_spec<'a>(
    id: &WorkspaceId,
    place: &WsPlace,
    host: &str,
    policy: &'a Policy,
) -> SessionSpec<'a> {
    let (alpha, beta) = endpoints(place, host);
    SessionSpec {
        workspace: id.to_string(),
        alpha,
        beta,
        mode: SyncMode::TwoWaySafe,
        policy,
    }
}

/// The key of a workspace's sessions on `host`: they sync its laptop
/// folder with its host workdir there. A session of its id made for
/// another host or other folders is not one of them.
pub fn session_key(id: &WorkspaceId, place: &WsPlace, host: &str) -> Result<SessionKey, String> {
    let (alpha, beta) = endpoints(place, host);
    SessionKey::new(id.as_str(), &alpha, &beta).map_err(|e| e.to_string())
}

fn endpoints(place: &WsPlace, host: &str) -> (Endpoint, Endpoint) {
    (
        Endpoint::Local(place.laptop.clone()),
        Endpoint::Ssh {
            host: host.to_owned(),
            path: place.host_folder.clone(),
        },
    )
}

/// Mutagen from the login PATH, so a Finder-started app finds Homebrew's.
pub fn mutagen_binary() -> Option<Mutagen> {
    std::env::split_paths(&loginpath::get().path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("mutagen"))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        .map(Mutagen::new)
}

/// Mutagen whose daemon runs the deck's ssh wrapper (SPEC 8.1): the links
/// `ssh` and `scp` to the laptop's `deck` in `<deck home>/mutagen-ssh`.
/// Without the wrapper the app does not run Mutagen at all.
pub fn find_mutagen(home: &Path) -> Result<Mutagen, String> {
    let mutagen = mutagen_binary().ok_or(MUTAGEN_MISSING)?;
    let dir = ssh::deck_home(home).join("mutagen-ssh");
    let deck = crate::deckbin::locate()
        .map_err(|e| format!("Mutagen needs the deck's ssh wrapper, which runs `deck`: {e}"))?;
    ssh_wrapper(&dir, &deck)?;
    Ok(mutagen.with_ssh_dir(dir))
}

/// Make `dir` (0700) hold `ssh` and `scp` as links to `deck`, which runs the
/// real ones with the deck's ssh options in front (`deck`'s `sshwrap`).
pub fn ssh_wrapper(dir: &Path, deck: &Path) -> Result<(), String> {
    let fail =
        |e: std::io::Error| format!("could not make the ssh wrapper in {}: {e}", dir.display());
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a folder", dir.display())),
        Err(_) => DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(fail)?,
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(fail)?;
    for name in ["ssh", "scp"] {
        let link = dir.join(name);
        if fs::read_link(&link).is_ok_and(|to| to == deck) {
            continue;
        }
        match fs::remove_file(&link) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(fail(e)),
        }
        std::os::unix::fs::symlink(deck, &link).map_err(fail)?;
    }
    Ok(())
}

/// The Mutagen data folders whose daemon this run of the app has started.
static STARTED: Mutex<Vec<Option<PathBuf>>> = Mutex::new(Vec::new());

/// Start Mutagen's daemon, once in a run of the app. It gets the login
/// PATH, so a `ProxyCommand` in your ssh config finds its program, and the
/// ssh wrapper. A daemon that was already running is stopped first, since
/// it may run without the wrapper; its sessions go on when it starts again.
/// Later sync calls that start it pass the wrapper too.
pub fn start_daemon(m: &Mutagen) -> Result<(), String> {
    if lock(&STARTED).contains(&m.data_dir) {
        return Ok(());
    }
    let daemon = |verb: &str| {
        let mut command = Command::new(&m.binary);
        command
            .args(["daemon", verb])
            .env("PATH", &loginpath::get().path)
            .stdin(Stdio::null());
        if let Some(dir) = &m.data_dir {
            command.env("MUTAGEN_DATA_DIRECTORY", dir);
        }
        if let Some(dir) = &m.ssh_dir {
            command.env("MUTAGEN_SSH_PATH", dir);
        }
        command
            .output()
            .map_err(|e| format!("could not run {}: {e}", m.binary.display()))
    };
    if m.ssh_dir.is_some() {
        // Not running is fine: the start below matters.
        daemon("stop")?;
    }
    let out = daemon("start")?;
    if !out.status.success() {
        return Err(format!(
            "Mutagen's daemon did not start: {}",
            fit(&String::from_utf8_lossy(&out.stderr), 300)
        ));
    }
    lock(&STARTED).push(m.data_dir.clone());
    Ok(())
}

/// Visit every entry under `root` except `.git`, sorted by name, with its
/// path from the root (`/` between parts), its metadata (links are not
/// followed) and whether the sync rules skip it. Skipped folders are
/// visited but not entered. Entries that cannot be read are left out.
pub fn walk(root: &Path, policy: &Policy, mut visit: impl FnMut(&str, &fs::Metadata, bool)) {
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<fs::DirEntry> = read.filter_map(Result::ok).collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        let mut dirs = Vec::new();
        for entry in entries {
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let path = if rel.is_empty() {
                name.to_owned()
            } else {
                format!("{rel}/{name}")
            };
            let ignored = policy.is_ignored(&path, meta.is_dir());
            visit(&path, &meta, ignored);
            if meta.is_dir() && !ignored {
                dirs.push((entry.path(), path));
            }
        }
        stack.extend(dirs.into_iter().rev());
    }
}

/// A short fingerprint of a file or link, to tell when it changed. Of a
/// `package.json` only its `scripts` count: they run on the laptop, and
/// the rest changes with every dependency.
pub fn fingerprint(path: &Path, meta: &fs::Metadata) -> String {
    if meta.file_type().is_symlink() {
        return match fs::read_link(path) {
            Ok(to) => format!("link:{}", to.display()),
            Err(_) => "link".into(),
        };
    }
    if meta.len() > MAX_HASHED {
        return format!("size:{}", meta.len());
    }
    let mut buf = Vec::new();
    if fs::File::open(path)
        .and_then(|f| f.take(MAX_HASHED).read_to_end(&mut buf))
        .is_err()
    {
        return "unreadable".into();
    }
    let scripts = (path.file_name().is_some_and(|n| n == "package.json"))
        .then(|| serde_json::from_slice::<Value>(&buf).ok())
        .flatten()
        .map(|v| v.get("scripts").map(Value::to_string).unwrap_or_default());
    let mut hash = Sha256::new();
    match scripts {
        Some(scripts) => hash.update(scripts.as_bytes()),
        None => hash.update(&buf),
    }
    crate::host::hex(&hash.finalize())
}

/// What the app's tests share: a context with a link of their choosing, and
/// a throwaway git repo.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Hears nothing.
    pub struct Quiet;

    impl crate::link::Sink for Quiet {
        fn event(&self, _frame: &deck_proto::EventFrame) {}
        fn link(&self, _status: &crate::link::LinkStatus) {}
    }

    impl Events for Quiet {
        fn emit(&self, _name: &str, _payload: Value) {}
    }

    pub fn link() -> Arc<Link> {
        Link::new(Box::new(Quiet)).unwrap()
    }

    pub fn ctx(
        link: Arc<Link>,
        at: Where,
        mutagen: Result<Mutagen, String>,
        places: Places,
    ) -> Ctx {
        Ctx {
            link,
            at,
            mutagen,
            places,
            sync_rules: Vec::new(),
            events: Arc::new(Quiet),
            shared: Arc::default(),
        }
    }

    /// Remote mode on `host`, as the settings would give it.
    pub fn remote(host: &str, control: &Path) -> Where {
        Where::Remote(Remote {
            target: Target::new(Host::parse(host).unwrap(), None, control.to_path_buf()),
            deck: RemotePath::default(),
            sync_host: Ok(host.to_owned()),
        })
    }

    pub fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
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
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    /// A repo at `dir` with one commit on `main`; its path without links.
    pub fn repo(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "-q", "-m", "one"]);
        fs::canonicalize(dir).unwrap()
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_runner_on_one_key_is_refused_until_the_first_ends() {
        let runs = Arc::new(Runs::default());
        let first = runs.claim("pr-1", "the project stages").unwrap();
        let err = runs.claim("pr-1", "the project stages").err().unwrap();
        assert!(
            err.contains("the project stages of pr-1 is running"),
            "{err}"
        );
        // Other keys are free meanwhile.
        let other = runs.claim("pr-2", "the project stages").unwrap();
        drop(first);
        runs.claim("pr-1", "the project stages").unwrap();
        drop(other);
    }

    #[test]
    fn a_runner_on_another_thread_holds_its_key_until_it_ends() {
        let runs = Arc::new(Runs::default());
        let running = runs.claim("ws-3", "a workspace start").unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let _running = running;
            rx.recv().unwrap();
        });
        assert!(runs.claim("ws-3", "a sync action").is_err());
        tx.send(()).unwrap();
        worker.join().unwrap();
        // A short wait gets the key once the runner ended.
        runs.claim_soon("ws-3", "a sync action").unwrap();
    }

    #[test]
    fn fit_cuts_on_a_character_boundary() {
        let long = "é".repeat(400);
        let cut = fit(&long, 500);
        assert!(cut.len() <= 500 && cut.ends_with('…'), "{}", cut.len());
        assert_eq!(fit("a\u{1b}[31mb\nc", 500), "a[31mb c");
    }
}
