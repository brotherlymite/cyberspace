//! The sync monitor (SPEC 9.8 to 9.10) and the sync actions of the window.
//!
//! In remote mode a thread reads Mutagen's own list of every deck session
//! each [`TICK`], whatever deckd says. A session that no workspace of the
//! laptop's record ([`Places`]) owns on the host in the settings is paused:
//! one of another host, of other folders, or one deckd's list never named.
//! For every workspace of the record the monitor sends the badge to the
//! window (event `sync`) and, without laptop details, to deckd
//! (`sync_report`); pauses the session when the laptop folder switches
//! branch; takes a safety snapshot every 10 minutes while it syncs; and
//! raises `sync_alert` when a file that can run code on the laptop changed,
//! also while the app was closed. In local mode every deck session pauses,
//! once after each switch.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use deck_gitops::Git;
use deck_proto::projects::{MAX_CONFLICTS, check_rel_path};
use deck_proto::text::clean_line;
use deck_proto::{Request, SyncBadge, SyncReport, WorkspaceId, WorkspaceInfo};
use deck_sync::{
    Act, Badge, Mutagen, Pick, Policy, SessionKey, SessionStatus, Side, SyncEngine, ids, rebuild,
    remove_on_laptop, resolve, runs_on_laptop,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::link::LinkState;
use crate::lock;
use crate::places::{Places, WsPlace, check_folder, picked_folder};
use crate::work::{
    Ctx, MAX_MESSAGE, Remote, fingerprint, fit, now, session_key, session_spec, start_daemon, walk,
};

/// How often the monitor looks.
pub const TICK: Duration = Duration::from_secs(3);
/// Safety snapshots while a session syncs, and how long they are kept.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(600);
const SNAPSHOT_KEEP: i64 = 7 * 24 * 3600;
/// The laptop-code watch walks the folder every this many looks.
const CODE_EVERY: u64 = 5;
/// The sync rules the watch walks with are made again after this.
const POLICY_AGE: Duration = Duration::from_secs(300);
/// The most paths one `sync_alert` names.
const MAX_ALERT: usize = 100;

/// The monitor's view of every workspace.
#[derive(Default)]
pub struct View {
    /// The last entry of each workspace, for `sync_status`.
    reports: Mutex<HashMap<String, Status>>,
    /// What the monitor remembers between looks. A look takes its entry
    /// out and puts it back, so no lock is held while it runs programs.
    watches: Mutex<HashMap<String, Watch>>,
}

struct Watch {
    /// The last report deckd took.
    sent: Option<SyncReport>,
    snapshot_at: Instant,
    /// The files that can run code on the laptop, with their fingerprints,
    /// at the last walk; `None` before the first one in this run of the
    /// app, which compares with the record's copy instead.
    code: Option<BTreeMap<String, String>>,
    /// The session ran (not paused or halted) at the last walk.
    code_running: bool,
    policy: Option<(Instant, Arc<Policy>)>,
    /// The monitor paused the session for a branch switch.
    branch_paused: bool,
    /// The count of old sessions the window last heard of.
    old: u32,
}

impl Default for Watch {
    fn default() -> Self {
        Watch {
            sent: None,
            // The first look takes a snapshot at once.
            snapshot_at: Instant::now()
                .checked_sub(SNAPSHOT_EVERY)
                .unwrap_or_else(Instant::now),
            code: None,
            code_running: false,
            policy: None,
            branch_paused: false,
            old: 0,
        }
    }
}

impl View {
    fn take(&self, id: &str) -> Watch {
        lock(&self.watches).remove(id).unwrap_or_default()
    }

    fn put(&self, id: &str, watch: Watch) {
        lock(&self.watches).insert(id.to_owned(), watch);
    }

    /// Forget a workspace that is gone.
    pub fn forget(&self, id: &str) {
        lock(&self.watches).remove(id);
        lock(&self.reports).remove(id);
    }

    fn keep_only(&self, known: impl Fn(&str) -> bool) {
        lock(&self.watches).retain(|id, _| known(id));
        lock(&self.reports).retain(|id, _| known(id));
    }

    fn clear(&self) {
        lock(&self.watches).clear();
        lock(&self.reports).clear();
    }
}

/// One entry of `sync_status`.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub workspace: String,
    pub report: SyncReport,
    /// Sessions of this workspace id made for another host or other
    /// folders. They stay paused and never resume here; Remove old sync
    /// ends them.
    pub old_sessions: u32,
    /// The laptop folder from the laptop's record, or the one Rebuild would
    /// make for a workspace the record lacks; `None` when there is none.
    pub laptop_folder: Option<String>,
}

/// The copy that wins a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    Laptop,
    Host,
}

/// Start the monitor thread. `ctx` makes a fresh context from the
/// settings before each look, so a switch of mode or host is followed.
pub fn start(
    home: PathBuf,
    ctx: impl Fn(&Path) -> Result<Ctx, String> + Send + 'static,
) -> std::io::Result<()> {
    thread::Builder::new()
        .name("sync-monitor".into())
        .spawn(move || {
            let mut local_quiet = false;
            for n in 0u64.. {
                thread::sleep(TICK);
                let Ok(ctx) = ctx(&home) else { continue };
                if let Some(remote) = ctx.remote() {
                    local_quiet = false;
                    tick(&ctx, remote, n);
                } else if !local_quiet {
                    ctx.shared.sync.clear();
                    local_quiet = pause_previous_sessions(&home, &ctx.places).is_ok();
                }
            }
        })?;
    Ok(())
}

/// After leaving a VPS, pause its sessions even if the settings were edited
/// outside the app. A fresh laptop has no Mutagen data and needs no daemon.
fn pause_previous_sessions(home: &Path, places: &Places) -> Result<(), String> {
    let data = std::env::var_os("MUTAGEN_DATA_DIRECTORY")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".mutagen"));
    if matches!(data.try_exists(), Ok(false)) {
        return Ok(());
    }
    if let Some(mutagen) = crate::pausing_mutagen(home)? {
        pause_strays(&mutagen, places, None)?;
    }
    Ok(())
}

/// The keys of the record's workspaces on `host`; none without a host.
fn owners(places: &Places, host: Option<&str>) -> Vec<SessionKey> {
    let Some(host) = host else {
        return Vec::new();
    };
    places
        .workspaces()
        .iter()
        .filter_map(|(id, place)| session_key(id, place, host).ok())
        .collect()
}

/// Pause every running deck session that no workspace of `places` owns on
/// `host` (every one for no host: local mode). Never a flush: a host you
/// left gets nothing more from the laptop, and the laptop folders keep
/// their files. The record is read after Mutagen's list, so a session a
/// start just made is already the record's. Returns the list.
pub fn pause_strays(
    mutagen: &Mutagen,
    places: &Places,
    host: Option<&str>,
) -> Result<Vec<SessionStatus>, String> {
    start_daemon(mutagen)?;
    let sessions = mutagen.list_all().map_err(|e| e.to_string())?;
    let keys = owners(places, host);
    let strays = ids(sessions
        .iter()
        .filter(|s| s.runs() && !keys.iter().any(|k| k.owns(s))));
    mutagen
        .act(Act::Pause, Pick::Ids(&strays))
        .map_err(|e| format!("could not pause the sync sessions: {e}"))?;
    Ok(sessions)
}

/// One look at every deck session and every workspace of the record.
/// Workspaces that a start, a removal or a sync action holds are left for
/// the next look.
pub fn tick(ctx: &Ctx, remote: &Remote, n: u64) {
    let Ok(mutagen) = ctx.mutagen() else {
        return;
    };
    let host = remote.sync_host.as_ref().ok().map(String::as_str);
    let Ok(sessions) = pause_strays(mutagen, &ctx.places, host) else {
        return;
    };
    let places = ctx.places.workspaces();
    // deckd's list only names workspaces the laptop lacks; the sync never
    // depends on it.
    let listed: Option<Vec<WorkspaceInfo>> = (ctx.link.status().state == LinkState::Up)
        .then(|| ctx.call(Request::WorkspaceList).ok())
        .flatten();
    for (id, place) in &places {
        let Ok(_looking) = ctx
            .shared
            .runs
            .claim(id.as_str(), "a look of the sync monitor")
        else {
            continue;
        };
        let deckd = listed
            .as_ref()
            .and_then(|list| list.iter().find(|w| w.id == *id));
        look(ctx, remote, id, place, &sessions, deckd, n);
    }
    if let Some(list) = &listed {
        for ws in list
            .iter()
            .filter(|w| !places.iter().any(|(id, _)| *id == w.id))
        {
            not_here(ctx, ws);
        }
    }
    ctx.shared.sync.keep_only(|id| {
        places.iter().any(|(p, _)| p.as_str() == id)
            || listed
                .as_ref()
                .is_some_and(|list| list.iter().any(|w| w.id.as_str() == id))
    });
}

/// Look at one workspace of the record, tell the window and deckd (when
/// it lists the workspace) when its report changed, and return the report.
fn look(
    ctx: &Ctx,
    remote: &Remote,
    id: &WorkspaceId,
    place: &WsPlace,
    sessions: &[SessionStatus],
    deckd: Option<&WorkspaceInfo>,
    n: u64,
) -> SyncReport {
    let mut watch = ctx.shared.sync.take(id.as_str());
    let mine: Vec<&SessionStatus> = sessions
        .iter()
        .filter(|s| s.workspace.as_deref() == Some(id.as_str()))
        .collect();
    let (mut report, old) = read(ctx, remote, id, place, &mine, &mut watch, n);
    if deckd.is_some_and(|w| Path::new(&w.laptop_folder) != place.laptop) {
        let note = format!(
            "deckd names another laptop folder for {id}; the sync uses this laptop's own record \
             ({})",
            place.laptop.display()
        );
        report.message = Some(fit(
            &match report.message {
                Some(m) => format!("{m}. {note}"),
                None => note,
            },
            MAX_MESSAGE,
        ));
    }
    publish(
        ctx,
        id,
        Some(place),
        &mut watch,
        &report,
        old,
        deckd.is_some(),
    );
    ctx.shared.sync.put(id.as_str(), watch);
    report
}

/// The report of the workspace's own session, and the count of the
/// sessions of its id made for another host or other folders.
fn read(
    ctx: &Ctx,
    remote: &Remote,
    id: &WorkspaceId,
    place: &WsPlace,
    sessions: &[&SessionStatus],
    watch: &mut Watch,
    n: u64,
) -> (SyncReport, u32) {
    let mutagen = match ctx.mutagen() {
        Ok(m) => m,
        Err(e) => return (problem(&e), 0),
    };
    let host = match &remote.sync_host {
        Ok(host) => host,
        Err(e) => return (problem(e), 0),
    };
    let key = match session_key(id, place, host) {
        Ok(key) => key,
        Err(e) => return (problem(&e), 0),
    };
    let (own, old): (Vec<&SessionStatus>, Vec<&SessionStatus>) =
        sessions.iter().partition(|s| key.owns(s));
    let old_count = u32::try_from(old.len()).unwrap_or(u32::MAX);
    let Some(first) = own.first() else {
        return (no_session(id, !old.is_empty(), host), old_count);
    };
    let own_ids = ids(own.iter().copied());
    let mut session = (*first).clone();
    let mut message = None;
    let switched = branch_switch(place);
    match &switched {
        Some((want, now)) => {
            if !session.paused {
                match mutagen.act(Act::Pause, Pick::Ids(&own_ids)) {
                    Ok(()) => {
                        session.paused = true;
                        watch.branch_paused = true;
                    }
                    Err(e) => message = Some(format!("could not pause after a branch switch: {e}")),
                }
            }
            if session.paused {
                message = Some(format!(
                    "Paused: the laptop folder switched from {want} to {now}, which would pour \
                     a whole branch of changes into the host. Switch back to {want} to go on, \
                     or rebuild the sync to follow {now}"
                ));
            }
        }
        // You switched back: the pause was the monitor's, so it ends.
        None if session.paused && watch.branch_paused => {
            if mutagen.act(Act::Resume, Pick::Ids(&own_ids)).is_ok() {
                session.paused = false;
                watch.branch_paused = false;
            }
        }
        None => {}
    }
    let mut report = to_report(&session);
    if let Some(m) = message {
        report.message = Some(fit(&m, MAX_MESSAGE));
    }
    let syncing = matches!(
        report.badge,
        SyncBadge::Synced | SyncBadge::Syncing | SyncBadge::Conflicts
    );
    if syncing && watch.snapshot_at.elapsed() >= SNAPSHOT_EVERY {
        watch.snapshot_at = Instant::now();
        if let Err(e) = snapshot(&place.laptop, id) {
            report.message.get_or_insert_with(|| {
                fit(&format!("The safety snapshot failed: {e}"), MAX_MESSAGE)
            });
        }
    }
    let running = session.runs();
    watch_code(ctx, id, place, watch, running, switched.is_some(), n);
    (report, old_count)
}

/// The branch the sync follows and the one the laptop folder is on, when
/// they differ. Both come from the laptop.
fn branch_switch(place: &WsPlace) -> Option<(String, String)> {
    let want = place.branch.as_ref()?;
    let now = Git::open(&place.laptop)
        .ok()?
        .current_branch()
        .ok()?
        .unwrap_or_else(|| "a detached HEAD".into());
    (now != *want).then(|| (clean_line(want, 100), clean_line(&now, 100)))
}

/// A safety snapshot of the laptop folder, when it is a git repo: a
/// folder that is not one has no git to keep it in.
fn snapshot(laptop: &Path, ws: &WorkspaceId) -> Result<(), String> {
    if !crate::places::has_git(laptop) {
        return Ok(());
    }
    let git = Git::open(laptop).map_err(|e| e.to_string())?;
    git.snapshot(laptop, ws.as_str())
        .map_err(|e| e.to_string())?;
    git.prune_snapshots(SNAPSHOT_KEEP)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// A folder that looks like a git repo's own folder (`HEAD`, `objects/`,
/// `refs/`) under another name. Your git would take it as a repo, and its
/// `config` can name programs that run.
pub(crate) fn hidden_git_folder(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir()
}

/// Walk the laptop folder for files that can run code on the laptop and for
/// hidden git folders, and raise `sync_alert` for those that changed while
/// the session ran. The first walk in a run of the app compares with the
/// copy in the record, so changes made while the app was closed (the
/// daemon syncs on) are found too. A walk also comes when the session stops
/// or starts running, so changes from before a pause are caught and your
/// own edits during it are not.
fn watch_code(
    ctx: &Ctx,
    id: &WorkspaceId,
    place: &WsPlace,
    watch: &mut Watch,
    running: bool,
    branch_switched: bool,
    n: u64,
) {
    let due = watch.code.is_none() || watch.code_running != running || n % CODE_EVERY == 0;
    if !due {
        return;
    }
    let laptop = place.laptop.as_path();
    let repo = ctx
        .places
        .project(&place.project)
        .map_or_else(|_| laptop.to_path_buf(), |p| p.repo);
    let fresh = watch
        .policy
        .as_ref()
        .filter(|(made, _)| made.elapsed() < POLICY_AGE)
        .map(|(_, p)| Arc::clone(p));
    let policy = match fresh {
        Some(p) => p,
        None => match ctx.policy(&repo, laptop) {
            Ok(p) => {
                let p = Arc::new(p);
                watch.policy = Some((Instant::now(), Arc::clone(&p)));
                p
            }
            Err(_) => return,
        },
    };
    let mut seen = BTreeMap::new();
    walk(laptop, &policy, |rel, meta, ignored| {
        if ignored {
            return;
        }
        let path = laptop.join(rel);
        if meta.is_dir() {
            if hidden_git_folder(&path) {
                let config = path.join("config");
                let print = fs::symlink_metadata(&config)
                    .map_or_else(|_| "git folder".into(), |m| fingerprint(&config, &m));
                seen.insert(format!("{rel}/"), print);
            }
        } else if runs_on_laptop(rel) {
            seen.insert(rel.to_owned(), fingerprint(&path, meta));
        }
    });
    let first = watch.code.is_none();
    // The first walk compares with what the record kept: a change made while
    // the app was closed may come from the host.
    let before = watch.code.take().or_else(|| place.code.clone());
    if let Some(old) = &before {
        // A branch switch changes such files on the laptop itself.
        if (watch.code_running || first) && !branch_switched {
            let changed: Vec<String> = old
                .iter()
                .filter(|(path, print)| seen.get(*path) != Some(*print))
                .map(|(path, _)| path)
                .chain(seen.keys().filter(|path| !old.contains_key(*path)))
                .take(MAX_ALERT)
                .map(|path| clean_line(path, 300))
                .collect();
            if !changed.is_empty() {
                ctx.emit("sync_alert", json!({ "workspace": id, "paths": changed }));
            }
        }
    }
    if place.code.as_ref() != Some(&seen) {
        let kept = WsPlace {
            code: Some(seen.clone()),
            ..place.clone()
        };
        // Tried again at the next walk when it fails.
        let _ = ctx.places.save_workspace(id, &kept);
    }
    watch.code = Some(seen);
    watch.code_running = running;
}

/// Tell the window and deckd, when more than the time changed. deckd gets
/// only the badge, the counts and the conflict paths, never a message: a
/// message may hold laptop paths or git and Mutagen errors (SPEC 20.2).
fn publish(
    ctx: &Ctx,
    id: &WorkspaceId,
    place: Option<&WsPlace>,
    watch: &mut Watch,
    report: &SyncReport,
    old: u32,
    to_deckd: bool,
) {
    let same = |sent: &SyncReport| {
        sent.badge == report.badge
            && sent.pending == report.pending
            && sent.conflicts == report.conflicts
            && sent.message == report.message
    };
    let unchanged = watch.sent.as_ref().is_some_and(same);
    if unchanged && watch.old == old {
        return;
    }
    let sent = unchanged
        || !to_deckd
        || ctx
            .call::<Value>(Request::SyncReport {
                workspace: id.clone(),
                report: SyncReport {
                    message: None,
                    ..report.clone()
                },
            })
            .is_ok();
    let laptop_folder = place.map(|p| p.laptop.display().to_string());
    lock(&ctx.shared.sync.reports).insert(
        id.to_string(),
        Status {
            workspace: id.to_string(),
            report: report.clone(),
            old_sessions: old,
            laptop_folder: laptop_folder.clone(),
        },
    );
    ctx.emit(
        "sync",
        json!({
            "workspace": id,
            "report": report,
            "old_sessions": old,
            "laptop_folder": laptop_folder,
        }),
    );
    watch.old = old;
    // When deckd did not take it, the next look sends it again.
    if sent {
        watch.sent = Some(report.clone());
    }
}

/// A workspace deckd lists that the laptop's record lacks: it never syncs
/// here until a start takes it up or a rebuild makes its folder.
fn not_here(ctx: &Ctx, ws: &WorkspaceInfo) {
    let picked = ctx
        .places
        .project(&ws.project)
        .and_then(|p| picked_folder(&p.repo, &ws.id))
        .ok();
    let why = match &picked {
        Some(folder) => format!(
            "{} has no folder on this laptop, so it does not sync here. Start it again from the \
             launcher on its folder, or rebuild the sync to make {} from the host",
            ws.id,
            folder.display()
        ),
        None => format!(
            "{} has no folder on this laptop, and its project is not one of this laptop's: add \
             the project again from its repo folder",
            ws.id
        ),
    };
    let report = problem(&why);
    let mut watch = ctx.shared.sync.take(ws.id.as_str());
    let same = watch
        .sent
        .as_ref()
        .is_some_and(|s| s.badge == report.badge && s.message == report.message);
    if !same {
        let laptop_folder = picked.map(|p| p.display().to_string());
        lock(&ctx.shared.sync.reports).insert(
            ws.id.to_string(),
            Status {
                workspace: ws.id.to_string(),
                report: report.clone(),
                old_sessions: 0,
                laptop_folder: laptop_folder.clone(),
            },
        );
        ctx.emit(
            "sync",
            json!({
                "workspace": ws.id,
                "report": report,
                "old_sessions": 0,
                "laptop_folder": laptop_folder,
            }),
        );
        watch.sent = Some(report);
    }
    ctx.shared.sync.put(ws.id.as_str(), watch);
}

fn problem(why: &str) -> SyncReport {
    SyncReport {
        badge: SyncBadge::Error,
        pending: 0,
        conflicts: Vec::new(),
        message: Some(fit(why, MAX_MESSAGE)),
        at: now(),
    }
}

/// The report of a workspace with no session of its own on `host`. A
/// session of its id made for another host or other folders (`old`) does
/// not count: it never resumes here.
fn no_session(ws: &WorkspaceId, old: bool, host: &str) -> SyncReport {
    if !old {
        return problem(&format!(
            "{ws} has no sync session. Rebuild the sync to make it again"
        ));
    }
    SyncReport {
        badge: SyncBadge::OtherHost,
        pending: 0,
        conflicts: Vec::new(),
        message: Some(fit(&other_host(ws, host), MAX_MESSAGE)),
        at: now(),
    }
}

/// Why the session of `ws` does not run on `host`.
fn other_host(ws: &WorkspaceId, host: &str) -> String {
    format!(
        "{ws} has only a sync session made for another host or other folders, not for {host} \
         and this workspace. It stays paused and never resumes here. Rebuild the sync to make \
         one for {host} from the laptop folder; Remove old sync ends the old one without a flush"
    )
}

/// Resume only a session made for this host and this workspace's folders.
fn resumable(
    sessions: &[SessionStatus],
    key: &SessionKey,
    ws: &WorkspaceId,
    host: &str,
) -> Result<(), String> {
    if sessions.iter().any(|s| key.owns(s)) {
        Ok(())
    } else if sessions.is_empty() {
        Err(format!(
            "{ws} has no sync session. Rebuild the sync to make it again"
        ))
    } else {
        Err(other_host(ws, host))
    }
}

/// The report of one session (SPEC 9.8).
fn to_report(session: &SessionStatus) -> SyncReport {
    let (badge, pending, message) = match session.badge() {
        Badge::Synced => (SyncBadge::Synced, 0, None),
        Badge::Syncing { pending } => (
            SyncBadge::Syncing,
            pending.map_or(0, |p| u32::try_from(p).unwrap_or(u32::MAX)),
            None,
        ),
        Badge::Offline => (
            SyncBadge::Offline,
            0,
            Some(
                "The laptop or the host cannot be reached. Each side keeps working, and the \
                 sync goes on when both are back"
                    .to_owned(),
            ),
        ),
        Badge::Conflicts { n } => (
            SyncBadge::Conflicts,
            0,
            Some(format!(
                "{n} {} changed on both sides: keep the laptop's or the host's copy of each",
                if n == 1 { "file" } else { "files" }
            )),
        ),
        Badge::Paused => (
            SyncBadge::Paused,
            0,
            Some("Paused. Resume it to go on".to_owned()),
        ),
        Badge::Halted { why } => (
            SyncBadge::Halted,
            0,
            Some(format!(
                "Mutagen stopped the sync because {why}. Rebuild it to go on"
            )),
        ),
        Badge::Error { msg } => (SyncBadge::Error, 0, Some(msg)),
    };
    SyncReport {
        badge,
        pending,
        conflicts: session
            .conflicts
            .iter()
            .map(|c| c.path.clone())
            .filter(|p| check_rel_path(p).is_ok())
            .take(MAX_CONFLICTS)
            .collect(),
        message: message.map(|m| fit(&m, MAX_MESSAGE)),
        at: now(),
    }
}

/// The current view, for a window that just opened.
pub fn status(view: &View) -> Vec<Status> {
    let mut list: Vec<Status> = lock(&view.reports).values().cloned().collect();
    list.sort_by(|a, b| a.workspace.cmp(&b.workspace));
    list
}

/// What a sync action needs, all from the laptop's record: the remote side,
/// the sync host, the workspace's place and its project's repo. An id the
/// record lacks is refused.
struct Local<'a> {
    remote: &'a Remote,
    host: String,
    place: WsPlace,
    repo: PathBuf,
}

fn local<'a>(ctx: &'a Ctx, id: &WorkspaceId) -> Result<Local<'a>, String> {
    let remote = ctx
        .remote()
        .ok_or("local mode has no sync: the workspace is the laptop folder itself")?;
    let host = remote.sync_host.clone()?;
    let place = ctx.places.workspace(id).ok_or_else(|| {
        format!(
            "{id} has no folder on this laptop: start it from the launcher on its folder, or \
             rebuild its sync"
        )
    })?;
    let repo = ctx.places.project(&place.project)?.repo;
    Ok(Local {
        remote,
        host,
        place,
        repo,
    })
}

/// The deck sessions of `id`, split into its own on this host and folders
/// and the rest.
fn split(
    mutagen: &Mutagen,
    id: &WorkspaceId,
    key: &SessionKey,
) -> Result<(Vec<SessionStatus>, Vec<SessionStatus>), String> {
    Ok(mutagen
        .list(id.as_str())
        .map_err(|e| e.to_string())?
        .into_iter()
        .partition(|s| key.owns(s)))
}

/// Look at one workspace again after an action.
fn relook(ctx: &Ctx, remote: &Remote, id: &WorkspaceId) -> Result<SyncReport, String> {
    let mutagen = ctx.mutagen()?;
    let sessions = mutagen.list(id.as_str()).map_err(|e| e.to_string())?;
    let place = ctx
        .places
        .workspace(id)
        .ok_or_else(|| format!("{id} has no folder on this laptop"))?;
    let deckd: Option<WorkspaceInfo> = ctx
        .call::<Vec<WorkspaceInfo>>(Request::WorkspaceList)
        .ok()
        .and_then(|list| list.into_iter().find(|w| w.id == *id));
    Ok(look(ctx, remote, id, &place, &sessions, deckd.as_ref(), 0))
}

/// Settle a conflict (SPEC 9.8): delete the losing copy, then flush, so
/// Mutagen carries the winner across. The laptop copy is found under the
/// record's folder.
pub fn settle(ctx: &Ctx, id: &WorkspaceId, path: &str, keep: Keep) -> Result<SyncReport, String> {
    let _running = ctx.shared.runs.claim_soon(id.as_str(), "a sync action")?;
    let at = local(ctx, id)?;
    let key = session_key(id, &at.place, &at.host)?;
    let mutagen = ctx.mutagen()?;
    let (own, _) = split(mutagen, id, &key)?;
    let conflict = own
        .iter()
        .flat_map(|s| &s.conflicts)
        .find(|c| c.path == path)
        .ok_or_else(|| {
            format!(
                "{id} has no conflict at {}; it may be settled already",
                fit(path, 300)
            )
        })?;
    let winner = match keep {
        Keep::Laptop => Side::Alpha,
        Keep::Host => Side::Beta,
    };
    let removal = resolve(conflict, winner).map_err(|e| e.to_string())?;
    match removal.side {
        Side::Beta => {
            ctx.call::<Value>(Request::WorkspaceRemovePath {
                workspace: id.clone(),
                path: removal.rel_path,
            })?;
        }
        Side::Alpha => {
            let laptop = check_folder(&at.repo, &at.place.laptop, Some(id))?;
            remove_on_laptop(&laptop, &removal.rel_path).map_err(|e| e.to_string())?;
        }
    }
    mutagen
        .act(Act::Flush, Pick::Ids(&ids(&own)))
        .map_err(|e| e.to_string())?;
    relook(ctx, at.remote, id)
}

/// The laptop folder a rebuild of `id` uses: the record's, or for a
/// workspace the host made while the laptop was away, one the app picks
/// beside the repo's worktrees. Never one deckd names.
pub fn rebuild_folder(ctx: &Ctx, id: &WorkspaceId) -> Result<(WsPlace, PathBuf), String> {
    if let Some(place) = ctx.places.workspace(id) {
        let repo = ctx.places.project(&place.project)?.repo;
        return Ok((place, repo));
    }
    let ws = ctx
        .call::<Vec<WorkspaceInfo>>(Request::WorkspaceList)?
        .into_iter()
        .find(|w| w.id == *id)
        .ok_or_else(|| format!("no workspace {id}"))?;
    let repo = ctx.places.project(&ws.project)?.repo;
    let place = WsPlace {
        project: ws.project,
        laptop: picked_folder(&repo, id)?,
        host_folder: ws.host_folder,
        branch: None,
        code: None,
    };
    Ok((place, repo))
}

/// End the session and make it again with the bootstrap (SPEC 9.3): the
/// way on from a halt, a stale pause, a branch switch, a session made for
/// another host, or a workspace the host made while the laptop was away.
/// `folder` is the laptop folder the window showed in its question; it
/// must be the one the deck uses ([`rebuild_folder`]). Only that folder
/// is made, never a parent beyond the repo's `-wt` folder. The side that
/// still holds the files goes first: the laptop folder unless it is empty.
/// The sync then follows the branch the laptop folder is on.
pub fn rebuild_sync(ctx: &Ctx, id: &WorkspaceId, folder: &str) -> Result<SyncReport, String> {
    let _running = ctx
        .shared
        .runs
        .claim_soon(id.as_str(), "rebuilding the sync")?;
    let remote = ctx
        .remote()
        .ok_or("local mode has no sync: the workspace is the laptop folder itself")?;
    let host = remote.sync_host.clone()?;
    let (mut place, repo) = rebuild_folder(ctx, id)?;
    if Path::new(folder) != place.laptop {
        return Err(format!(
            "the sync of {id} uses {}, not the folder you confirmed",
            place.laptop.display()
        ));
    }
    let laptop = check_folder(&repo, &place.laptop, Some(id))?;
    let mutagen = ctx.mutagen()?;
    start_daemon(mutagen)?;
    if !laptop.is_dir() {
        let picked = picked_folder(&repo, id)?;
        if laptop == picked {
            if let Some(holder) = picked.parent().filter(|h| !h.is_dir()) {
                make_folder(holder)?;
            }
        }
        make_folder(&laptop)?;
    }
    let first = if has_content(&laptop) {
        Side::Alpha
    } else {
        Side::Beta
    };
    place.laptop = laptop;
    place.branch = if crate::places::has_git(&place.laptop) {
        Git::open(&place.laptop)
            .and_then(|g| g.current_branch())
            .ok()
            .flatten()
    } else {
        None
    };
    ctx.places.save_workspace(id, &place)?;
    let policy = ctx.policy(&repo, &place.laptop)?;
    let spec = session_spec(id, &place, &host, &policy);
    rebuild(mutagen, &spec, first).map_err(|e| e.to_string())?;
    let mut watch = ctx.shared.sync.take(id.as_str());
    watch.branch_paused = false;
    watch.code = None;
    ctx.shared.sync.put(id.as_str(), watch);
    relook(ctx, remote, id)
}

/// One folder, mode 0700; its parent must exist.
fn make_folder(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("could not make {}: {e}", path.display()))
}

/// Pause by hand. It stays paused until you resume it.
pub fn pause(ctx: &Ctx, id: &WorkspaceId) -> Result<SyncReport, String> {
    let _running = ctx.shared.runs.claim_soon(id.as_str(), "a sync action")?;
    let at = local(ctx, id)?;
    let key = session_key(id, &at.place, &at.host)?;
    let mutagen = ctx.mutagen()?;
    let (own, _) = split(mutagen, id, &key)?;
    mutagen
        .act(Act::Pause, Pick::Ids(&ids(&own)))
        .map_err(|e| e.to_string())?;
    let mut watch = ctx.shared.sync.take(id.as_str());
    watch.branch_paused = false;
    ctx.shared.sync.put(id.as_str(), watch);
    relook(ctx, at.remote, id)
}

/// Resume. Refused for a session made for another host or other folders,
/// and while the laptop folder is on another branch than the one the sync
/// follows.
pub fn resume(ctx: &Ctx, id: &WorkspaceId) -> Result<SyncReport, String> {
    let _running = ctx.shared.runs.claim_soon(id.as_str(), "a sync action")?;
    let at = local(ctx, id)?;
    let key = session_key(id, &at.place, &at.host)?;
    let mutagen = ctx.mutagen()?;
    let sessions = mutagen.list(id.as_str()).map_err(|e| e.to_string())?;
    resumable(&sessions, &key, id, &at.host)?;
    if let Some((want, now)) = branch_switch(&at.place) {
        return Err(format!(
            "the laptop folder is on {now}, but the sync follows {want}. Switch back to {want}, \
             or rebuild the sync to follow {now}"
        ));
    }
    let own = ids(sessions.iter().filter(|s| key.owns(s)));
    mutagen
        .act(Act::Resume, Pick::Ids(&own))
        .map_err(|e| e.to_string())?;
    let mut watch = ctx.shared.sync.take(id.as_str());
    watch.branch_paused = false;
    ctx.shared.sync.put(id.as_str(), watch);
    relook(ctx, at.remote, id)
}

/// Remove old sync: end the sessions of this workspace id made for another
/// host or other folders, with no flush first. Files stay where they are:
/// the laptop folder keeps its work, and the old host keeps its own.
pub fn remove_old(ctx: &Ctx, id: &WorkspaceId) -> Result<SyncReport, String> {
    let _running = ctx.shared.runs.claim_soon(id.as_str(), "a sync action")?;
    let at = local(ctx, id)?;
    let key = session_key(id, &at.place, &at.host)?;
    let mutagen = ctx.mutagen()?;
    let (_, old) = split(mutagen, id, &key)?;
    mutagen
        .act(Act::Terminate, Pick::Ids(&ids(&old)))
        .map_err(|e| e.to_string())?;
    relook(ctx, at.remote, id)
}

/// A folder with something in it besides `.git`.
fn has_content(path: &Path) -> bool {
    fs::read_dir(path)
        .is_ok_and(|mut entries| entries.any(|e| e.is_ok_and(|e| e.file_name() != ".git")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_proto::ProjectId;

    fn place(laptop: &str) -> WsPlace {
        WsPlace {
            project: ProjectId::new(1),
            laptop: PathBuf::from(laptop),
            host_folder: "/home/me/cyberspace/work/ws-1".to_owned(),
            branch: None,
            code: None,
        }
    }

    /// A session of ws-1 as Mutagen lists it, made for `host`.
    fn made_for(place: &WsPlace, host: &str) -> SessionStatus {
        let id = WorkspaceId::new(1);
        let key = session_key(&id, place, host).unwrap();
        SessionStatus {
            id: None,
            name: format!("deck-{id}"),
            workspace: Some(id.to_string()),
            status: "watching".to_owned(),
            paused: true,
            alpha: None,
            beta: None,
            alpha_connected: true,
            beta_connected: true,
            conflicts: Vec::new(),
            more_conflicts: 0,
            pending: None,
            spec: None,
            host: Some(key.host().as_str().to_owned()),
            dest: Some(key.dest().to_owned()),
            last_error: None,
        }
    }

    #[test]
    fn a_session_of_another_host_or_other_folders_never_resumes_here() {
        let id = WorkspaceId::new(1);
        let ws = place("/Users/me/code/app");
        let here = session_key(&id, &ws, "me@vps-b").unwrap();
        let left_behind = made_for(&ws, "me@vps-a");
        let other_folders = made_for(&place("/Users/me/code/other"), "me@vps-b");
        for old in [&left_behind, &other_folders] {
            let err = resumable(std::slice::from_ref(old), &here, &id, "me@vps-b").unwrap_err();
            assert!(err.contains("never resumes here"), "{err}");
        }
        let report = no_session(&id, true, "me@vps-b");
        assert_eq!(report.badge, SyncBadge::OtherHost);
        assert!(report.message.is_some_and(|m| m.contains("another host")));

        // Its own session resumes, with the old one still beside it.
        let own = made_for(&ws, "me@vps-b");
        assert!(resumable(&[left_behind, own], &here, &id, "me@vps-b").is_ok());
        // With no session at all, there is nothing of another host to show.
        assert_eq!(no_session(&id, false, "me@vps-b").badge, SyncBadge::Error);
        let none = resumable(&[], &here, &id, "me@vps-b").unwrap_err();
        assert!(none.contains("no sync session"), "{none}");
    }

    #[test]
    fn a_hidden_git_folder_is_seen() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("vendor-cache");
        fs::create_dir_all(dir.join("objects")).unwrap();
        fs::create_dir_all(dir.join("refs")).unwrap();
        assert!(!hidden_git_folder(&dir));
        fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(hidden_git_folder(&dir));
        assert!(!hidden_git_folder(temp.path()));
    }

    /// A record and a project of this laptop, in `root`.
    fn recorded(root: &Path, laptop: &Path, repo: &Path) -> Places {
        let places = Places::new(root.join("record"));
        places
            .save_project(
                &ProjectId::new(1),
                &crate::places::ProjectPlace {
                    repo: repo.to_path_buf(),
                    default_branch: Some("main".into()),
                },
            )
            .unwrap();
        places
            .save_workspace(
                &WorkspaceId::new(1),
                &WsPlace {
                    laptop: laptop.to_path_buf(),
                    host_folder: "~/cyberspace/work/ws-1".into(),
                    ..place("/unused")
                },
            )
            .unwrap();
        places
    }

    #[test]
    fn a_rebuild_never_makes_or_syncs_a_folder_outside_the_repo() {
        use crate::work::testing;
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo = testing::repo(&root.join("app"));
        let aws = root.join(".aws");
        fs::create_dir(&aws).unwrap();
        let id = WorkspaceId::new(1);
        let ctx_with = |laptop: &Path| {
            testing::ctx(
                testing::link(),
                testing::remote("vps", &root.join("ssh")),
                Err("no Mutagen in this test".into()),
                recorded(&root, laptop, &repo),
            )
        };
        let text = |p: &Path| p.to_str().unwrap().to_owned();

        let err = rebuild_sync(&ctx_with(&aws), &id, &text(&aws)).unwrap_err();
        assert!(err.contains("not a folder the deck may sync"), "{err}");

        let missing = root.join("gone/deep");
        let err = rebuild_sync(&ctx_with(&missing), &id, &text(&missing)).unwrap_err();
        assert!(err.contains("not a folder the deck may sync"), "{err}");
        assert!(!root.join("gone").exists(), "nothing was made");

        // The window's question named another folder than the record's.
        let err = rebuild_sync(&ctx_with(&repo), &id, &text(&aws)).unwrap_err();
        assert!(err.contains("not the folder you confirmed"), "{err}");
    }

    /// The monitor reads Mutagen's own list: it pauses a deck session the
    /// record does not know, and snapshots and reports the record's
    /// workspace while deckd lists nothing at all (the link is down here).
    /// Needs `mutagen` on PATH.
    #[test]
    fn the_monitor_follows_mutagen_and_the_record_not_deckd() {
        use crate::work::testing;
        use std::process::Command;
        let Some(found) = Mutagen::on_path() else {
            println!("skipped: mutagen is not on PATH");
            return;
        };
        let data = tempfile::Builder::new()
            .prefix("dkmon")
            .tempdir_in("/tmp")
            .unwrap();
        let mutagen = found.with_data_dir(data.path());
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo = testing::repo(&root.join("app"));
        let places = recorded(&root, &repo, &repo);
        let policy = deck_sync::build_policy(&repo, &deck_sync::PolicyOptions::default()).unwrap();
        let make = |ws: &WorkspaceId, place: &WsPlace, laptop: &Path, host: &Path| {
            fs::create_dir_all(laptop).unwrap();
            fs::create_dir_all(host).unwrap();
            let mut args = Mutagen::create_args(&session_spec(ws, place, "vps", &policy)).unwrap();
            args.truncate(args.len() - 2);
            args.extend([laptop, host].map(|p| p.to_str().unwrap().to_owned()));
            let ok = Command::new(&mutagen.binary)
                .args(&args)
                .env("MUTAGEN_DATA_DIRECTORY", data.path())
                .status()
                .unwrap()
                .success();
            assert!(ok, "mutagen sync create");
        };
        let ws1 = WorkspaceId::new(1);
        let ours = places.workspace(&ws1).unwrap();
        make(&ws1, &ours, &repo, &root.join("host-1"));
        // A deck session no workspace of the record owns.
        let ws2 = WorkspaceId::new(2);
        make(
            &ws2,
            &place("/elsewhere"),
            &root.join("other"),
            &root.join("host-2"),
        );
        let end = Instant::now() + Duration::from_secs(20);
        while !mutagen
            .list(ws1.as_str())
            .unwrap()
            .iter()
            .any(|s| s.status == "watching")
        {
            assert!(Instant::now() < end, "the session never watched");
            thread::sleep(Duration::from_millis(50));
        }

        // Uncommitted work: what a snapshot keeps.
        fs::write(repo.join("work.txt"), "not committed\n").unwrap();
        let ctx = testing::ctx(
            testing::link(),
            testing::remote("vps", &root.join("ssh")),
            Ok(mutagen.clone()),
            places,
        );
        tick(&ctx, ctx.remote().unwrap(), 0);
        let paused = |ws: &WorkspaceId| mutagen.list(ws.as_str()).unwrap()[0].paused;
        assert!(paused(&ws2), "the stray session is paused");
        assert!(!paused(&ws1), "the record's session runs");
        let snaps = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "for-each-ref",
                "--format=%(refname)",
                "refs/cyberspace/snap/",
            ])
            .output()
            .unwrap();
        let snaps = String::from_utf8(snaps.stdout).unwrap();
        let shown = status(&ctx.shared.sync);
        assert!(
            snaps.contains("refs/cyberspace/snap/ws-1/"),
            "{snaps:?} {shown:?}"
        );
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(shown[0].laptop_folder.as_deref(), repo.to_str());
        let _ = Command::new(&mutagen.binary)
            .args(["daemon", "stop"])
            .env("MUTAGEN_DATA_DIRECTORY", data.path())
            .status();
    }
}
