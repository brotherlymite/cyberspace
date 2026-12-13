//! Workspaces (SPEC 10.3, 10.5): start one on a laptop folder, and clean
//! one up. The stages run in order and each one shows on the tile through
//! the `workspace_stage` event; a failed stage stops with its reason. A
//! workspace made by a start that failed before its first sync ended is
//! removed again, so it leaves nothing behind. The deck installs no
//! dependencies: you or the agent do that in the workdir (SPEC 9.7).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use deck_gitops::{Git, GitError, NewWorktree};
use deck_proto::{
    ProjectId, ProjectStage, Request, Snapshot, TaskId, TaskPatch, TaskWorkspace, WorkspaceDraft,
    WorkspaceId, WorkspaceInfo,
};
use deck_sync::{
    Act, Ensured, Mutagen, Pick, Policy, SessionStatus, Side, SyncEngine, ensure, ids,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::check;
use crate::places::{WsPlace, check_folder, has_git};
use crate::repos::BRANCH_PREFIX;
use crate::work::{
    Ctx, MAX_MESSAGE, fit, path_text, session_key, session_spec, start_daemon, walk,
};

/// Where the laptop folder of a new workspace comes from (SPEC 10.4).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Place {
    /// The repo folder as it is.
    Current,
    /// A new worktree on branch `cd/<slug>` from `from`.
    NewWorktree {
        from: String,
        slug: String,
        #[serde(rename = "bringChanges")]
        bring_changes: bool,
    },
    /// A worktree of the repo that exists.
    Existing { folder: String },
}

impl Place {
    /// Read and check a place from the window.
    pub fn parse(raw: Value) -> Result<Place, String> {
        let place: Place = serde_json::from_value(raw).map_err(|e| format!("bad place: {e}"))?;
        match &place {
            Place::Current => {}
            Place::NewWorktree { from, slug, .. } => {
                check::base_ref(Some(from.clone()))?;
                check::title(slug)?;
            }
            Place::Existing { folder } => {
                check::existing_dir(folder)?;
            }
        }
        Ok(place)
    }
}

/// What `workspace_remove` returns: whether the laptop worktree went, and
/// why not when it stayed.
#[derive(Debug, Serialize)]
pub struct Removed {
    pub removed: bool,
    pub kept_reason: Option<String>,
}

/// Tells the window which stage runs.
struct Progress<'a> {
    ctx: &'a Ctx,
    project: &'a ProjectId,
    workspace: Option<WorkspaceId>,
    /// The workspace this start made, until its first sync ends: a
    /// failure before then removes it again.
    made: Option<WorkspaceInfo>,
}

impl Progress<'_> {
    fn say(&self, stage: &str, detail: &str) {
        self.ctx.emit(
            "workspace_stage",
            json!({
                "project": self.project,
                "workspace": self.workspace,
                "stage": stage,
                "detail": fit(detail, MAX_MESSAGE),
            }),
        );
    }
}

/// Run the stages of SPEC 10.3 up to a ready workspace: `laptop`,
/// `workdir` and `sync` (VPS only), `ready`. A workspace that already uses
/// the laptop folder is taken up again. A workspace this start made is
/// removed when it fails before its first sync ends.
pub fn start(
    ctx: &Ctx,
    project: &ProjectId,
    place: &Place,
    task: Option<&TaskId>,
) -> Result<WorkspaceInfo, String> {
    let mut progress = Progress {
        ctx,
        project,
        workspace: None,
        made: None,
    };
    let started = stages(ctx, &mut progress, place, task).map_err(|why| {
        let Some(made) = progress.made.take() else {
            return why;
        };
        let why = why.trim_end_matches('.');
        let id = &made.id;
        match undo_create(ctx, &made) {
            Ok(()) => format!("{why}. The new workspace {id} was removed; start again"),
            Err(left) => format!("{why}. The new workspace {id} could not be removed: {left}"),
        }
    });
    if let Err(why) = &started {
        progress.say("error", why);
    }
    started
}

/// Remove the workspace a failed start made: its sync session on this host,
/// deckd's record and host workdir, and the laptop's record of it.
fn undo_create(ctx: &Ctx, ws: &WorkspaceInfo) -> Result<(), String> {
    let id = &ws.id;
    let _running = ctx
        .shared
        .runs
        .claim_soon(id.as_str(), "removing a failed start")?;
    let recorded = ctx.places.workspace(id);
    if let (Some(remote), Ok(mutagen), Some(place)) = (ctx.remote(), ctx.mutagen(), &recorded) {
        if let Ok(host) = &remote.sync_host {
            let key = session_key(id, place, host)?;
            let sessions = mutagen.list(id.as_str()).map_err(|e| e.to_string())?;
            let own = ids(sessions.iter().filter(|s| key.owns(s)));
            mutagen
                .act(Act::Terminate, Pick::Ids(&own))
                .map_err(|e| e.to_string())?;
        }
    }
    ctx.call_long::<Value>(Request::WorkspaceRemove {
        workspace: id.clone(),
    })?;
    ctx.places.forget_workspace(id);
    ctx.shared.sync.forget(id.as_str());
    Ok(())
}

fn stages(
    ctx: &Ctx,
    progress: &mut Progress<'_>,
    place: &Place,
    task: Option<&TaskId>,
) -> Result<WorkspaceInfo, String> {
    // Refuse incomplete VPS setup before creating even a laptop worktree.
    let target = if let Some(remote) = ctx.remote() {
        let host = remote.sync_host.as_deref().map_err(Clone::clone)?;
        let mutagen = ctx.mutagen()?;
        if !ctx.call::<deck_proto::HostInfo>(Request::HostInfo)?.remote {
            return Err("Finish VPS setup in Settings before starting a workspace".into());
        }
        Some((mutagen, host))
    } else {
        None
    };
    let project = crate::projects::find(ctx, progress.project)?;
    if project.stage != ProjectStage::Ready {
        return Err(format!(
            "{} is in stage {:?}; only a Ready project gets workspaces",
            project.id, project.stage
        ));
    }
    // The repo comes from the laptop's record, never from deckd.
    let repo = ctx.places.project(&project.id)?.repo;

    progress.say("laptop", "the laptop folder");
    let mut laptop = laptop_folder(ctx, &repo, place)?;
    laptop.folder = check_folder(&repo, &laptop.folder, None)?;
    let folder_text = path_text(&laptop.folder)?.to_owned();
    let _folder_run = ctx
        .shared
        .runs
        .claim(&format!("folder {folder_text}"), "a workspace start")?;

    let known = ctx
        .call::<Vec<WorkspaceInfo>>(Request::WorkspaceList)?
        .into_iter()
        .find(|w| w.project == project.id && Path::new(&w.laptop_folder) == laptop.folder);
    let ws = match known {
        Some(ws) => {
            progress.workspace = Some(ws.id.clone());
            if target.is_some() {
                progress.say("workdir", &format!("{} already has its workdir", ws.id));
            }
            ws
        }
        None => {
            if target.is_some() {
                progress.say(
                    "workdir",
                    "copying the project seed into a new host workdir",
                );
            }
            let ws: WorkspaceInfo = ctx.call_long(Request::WorkspaceCreate(WorkspaceDraft {
                project: project.id.clone(),
                laptop_folder: folder_text.clone(),
                branch: laptop.branch.clone(),
                task: task.cloned(),
            }))?;
            progress.workspace = Some(ws.id.clone());
            progress.made = Some(ws.clone());
            ws
        }
    };
    if ws.project != project.id
        || Path::new(&ws.laptop_folder) != laptop.folder
        || (target.is_none() && Path::new(&ws.host_folder) != laptop.folder)
    {
        return Err(format!(
            "workspace {} is for another project or folder",
            ws.id
        ));
    }
    // The monitor and sync actions leave the workspace alone meanwhile.
    let _ws_run = ctx
        .shared
        .runs
        .claim_soon(ws.id.as_str(), "a workspace start")?;
    let recorded = match ctx.places.workspace(&ws.id) {
        Some(kept) if kept.laptop != laptop.folder || kept.project != project.id => {
            return Err(format!(
                "{} is this laptop's workspace for {}, not for this folder",
                ws.id,
                kept.laptop.display()
            ));
        }
        Some(kept) => kept,
        None => WsPlace {
            project: project.id.clone(),
            laptop: laptop.folder.clone(),
            host_folder: ws.host_folder.clone(),
            branch: laptop.branch.clone(),
            code: None,
        },
    };
    ctx.places.save_workspace(&ws.id, &recorded)?;

    if let Some((mutagen, host)) = target {
        progress.say("sync", "the first sync, laptop first");
        sync(ctx, mutagen, host, &ws.id, &recorded, &repo)?;
    }

    // From here a failure keeps the workspace: its files are in place, and
    // the same start again takes it up.
    progress.made = None;

    if let Some(task) = task {
        let patch = TaskPatch {
            workspace: Some(Some(TaskWorkspace {
                folder: ws.host_folder.clone(),
                laptop_folder: Some(folder_text.clone()),
                branch: laptop.branch.clone(),
            })),
            ..TaskPatch::default()
        };
        ctx.call::<Value>(Request::TaskUpdate {
            task: task.clone(),
            patch,
        })?;
    }

    // Only a task link or a sync can have changed the record during this start.
    let ws = if task.is_some() || target.is_some() {
        let updated = ctx
            .call::<Vec<WorkspaceInfo>>(Request::WorkspaceList)?
            .into_iter()
            .find(|w| w.id == ws.id)
            .ok_or_else(|| format!("workspace {} was removed during startup", ws.id))?;
        if updated.host_folder != ws.host_folder
            || updated.project != ws.project
            || updated.laptop_folder != ws.laptop_folder
        {
            return Err(format!(
                "workspace {} changed folders during startup",
                ws.id
            ));
        }
        updated
    } else {
        ws
    };
    progress.say("ready", "");
    Ok(ws)
}

/// The laptop folder of a start.
struct Laptop {
    folder: PathBuf,
    branch: Option<String>,
}

fn laptop_folder(ctx: &Ctx, repo: &Path, place: &Place) -> Result<Laptop, String> {
    if !has_git(repo) {
        // No git: no branches and no worktrees, only the folder itself.
        return match place {
            Place::Current => Ok(Laptop {
                folder: repo.to_path_buf(),
                branch: None,
            }),
            Place::NewWorktree { .. } | Place::Existing { .. } => Err(format!(
                "{} is not a git repo, so it has no worktrees; start in the folder itself",
                repo.display()
            )),
        };
    }
    let git = Git::open(repo).map_err(|e| e.to_string())?;
    let branch_of = |git: &Git| git.current_branch().map_err(|e| e.to_string());
    match place {
        Place::Current => Ok(Laptop {
            folder: repo.to_path_buf(),
            branch: branch_of(&git)?,
        }),
        Place::Existing { folder } => {
            let folder = check::existing_dir(folder)?;
            let listed = git
                .worktrees()
                .map_err(|e| e.to_string())?
                .iter()
                .any(|w| fs::canonicalize(&w.path).is_ok_and(|p| p == folder));
            if !listed {
                return Err(format!(
                    "{} is not a worktree of {}",
                    folder.display(),
                    repo.display()
                ));
            }
            let branch = branch_of(&Git::open(&folder).map_err(|e| e.to_string())?)?;
            Ok(Laptop { folder, branch })
        }
        Place::NewWorktree {
            from,
            slug,
            bring_changes,
        } => {
            let explain = |e: GitError| match e {
                GitError::NoCommits => format!(
                    "the branch checked out in {} has no commits yet, so a new worktree has \
                     nothing to start from; commit once, or start in the current checkout",
                    repo.display()
                ),
                e => e.to_string(),
            };
            if *bring_changes {
                let head = git.head().map_err(explain)?;
                let base = git.commit(from).map_err(explain)?;
                if head != base {
                    return Err(format!(
                        "your uncommitted changes can only come along to a worktree that starts \
                         from the commit checked out in {}; {from} is another commit",
                        repo.display()
                    ));
                }
            }
            let made = git
                .create_worktree(&NewWorktree {
                    title: slug.clone(),
                    base: Some(from.clone()),
                    prefix: BRANCH_PREFIX.to_owned(),
                })
                .map_err(explain)?;
            let folder = fs::canonicalize(&made.path)
                .map_err(|e| format!("{}: {e}", made.path.display()))?;
            if *bring_changes {
                let policy = ctx.policy(repo, repo)?;
                bring(repo, &folder, &policy)?;
            }
            Ok(Laptop {
                folder,
                branch: made.branch,
            })
        }
    }
}

/// Bring the uncommitted changes of `from` (a work tree) to `to`, a new
/// worktree of the same commit: changed and new files are copied, deleted
/// ones are deleted. What never syncs stays where it is.
fn bring(from: &Path, to: &Path, policy: &Policy) -> Result<(), String> {
    let mut theirs = Vec::new();
    walk(from, policy, |rel, meta, ignored| {
        if !ignored && !meta.is_dir() {
            theirs.push(rel.to_owned());
        }
    });
    let mut ours = Vec::new();
    walk(to, policy, |rel, meta, ignored| {
        if !ignored && !meta.is_dir() {
            ours.push(rel.to_owned());
        }
    });
    for rel in &theirs {
        copy_if_changed(&from.join(rel), &to.join(rel))
            .map_err(|e| format!("could not bring {rel}: {e}"))?;
    }
    let kept: HashSet<&str> = theirs.iter().map(String::as_str).collect();
    for rel in ours.iter().filter(|rel| !kept.contains(rel.as_str())) {
        fs::remove_file(to.join(rel)).map_err(|e| format!("could not delete {rel}: {e}"))?;
    }
    Ok(())
}

fn copy_if_changed(src: &Path, dest: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let old = fs::symlink_metadata(dest).ok();
    if old.as_ref().is_some_and(fs::Metadata::is_dir) {
        return Err(std::io::Error::other("it is a folder in the new worktree"));
    }
    if meta.file_type().is_symlink() {
        let to = fs::read_link(src)?;
        if old.is_some() {
            if fs::read_link(dest).is_ok_and(|t| t == to) {
                return Ok(());
            }
            fs::remove_file(dest)?;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        return std::os::unix::fs::symlink(to, dest);
    }
    if let Some(old) = &old {
        if old.file_type().is_file()
            && old.len() == meta.len()
            && old.permissions() == meta.permissions()
            && fs::read(src)? == fs::read(dest)?
        {
            return Ok(());
        }
        fs::remove_file(dest)?;
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dest).map(drop)
}

/// The sync stage: Mutagen's daemon, then the steady session, made with
/// the bootstrap from the laptop when there is none for this host and
/// these folders, then one full cycle. A session of the workspace id made
/// for another host stays paused and is never flushed.
fn sync(
    ctx: &Ctx,
    mutagen: &Mutagen,
    host: &str,
    id: &WorkspaceId,
    place: &WsPlace,
    repo: &Path,
) -> Result<(), String> {
    start_daemon(mutagen)?;
    let policy = ctx.policy(repo, &place.laptop)?;
    let spec = session_spec(id, place, host, &policy);
    let ensured = ensure(mutagen, &spec, Side::Alpha).map_err(|e| e.to_string())?;
    if let Ensured::Paused { .. } = ensured {
        return Err(format!(
            "the sync of {id} is paused; resume it (or rebuild it), then start again"
        ));
    }
    let key = spec.key().map_err(|e| e.to_string())?;
    mutagen
        .act(Act::Flush, Pick::Key(&key))
        .map_err(|e| e.to_string())
}

/// SPEC 10.5 cleanup: refused while a pane works in the workdir. Then a
/// flush, a last snapshot, the end of the sync session, deckd's removal of
/// the workdir, and `git worktree remove` only for a clean linked
/// worktree. Your repo folder itself is never removed. Only this host's
/// session counts: one of the workspace id made for another host or other
/// folders is left alone. Every laptop step reads the laptop's record; a
/// workspace the record lacks is only removed on the host, and its laptop
/// folder is never touched.
pub fn remove(ctx: &Ctx, id: &WorkspaceId) -> Result<Removed, String> {
    let _running = ctx
        .shared
        .runs
        .claim_soon(id.as_str(), "removing the workspace")?;
    let ws = ctx
        .call::<Vec<WorkspaceInfo>>(Request::WorkspaceList)?
        .into_iter()
        .find(|w| w.id == *id)
        .ok_or_else(|| format!("no workspace {id}"))?;

    let snap: Snapshot = ctx.call(Request::Snapshot)?;
    if let Some(pane) = snap
        .panes
        .iter()
        .find(|p| Path::new(&p.cwd).starts_with(&ws.host_folder))
    {
        return Err(format!(
            "pane {} ({}) works in {}; close it first",
            pane.id,
            fit(&pane.title, 80),
            ws.host_folder
        ));
    }

    let Some(place) = ctx.places.workspace(id) else {
        ctx.call_long::<Value>(Request::WorkspaceRemove {
            workspace: id.clone(),
        })?;
        ctx.shared.sync.forget(id.as_str());
        return Ok(Removed {
            removed: false,
            kept_reason: Some(
                "it has no folder on this laptop, so nothing on the laptop was touched".into(),
            ),
        });
    };
    let repo = ctx.places.project(&place.project).ok().map(|p| p.repo);
    let laptop = match &repo {
        Some(repo) => Some(check_folder(repo, &place.laptop, Some(id))?),
        None => None,
    };

    // No session can sync with a host Mutagen cannot reach.
    let sync = match ctx.remote().map(|r| &r.sync_host) {
        Some(Ok(host)) => Some((ctx.mutagen()?, session_key(id, &place, host)?)),
        Some(Err(_)) | None => None,
    };
    let sessions: Vec<SessionStatus> = match &sync {
        Some((m, key)) => m
            .list(id.as_str())
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|s| key.owns(s))
            .collect(),
        None => Vec::new(),
    };
    let own = ids(&sessions);
    if let Some((m, _)) = sync.as_ref().filter(|_| !own.is_empty()) {
        if sessions.iter().any(|s| s.paused) {
            return Err(format!(
                "the sync of {id} is paused, so the host's last changes have not reached the \
                 laptop. Resume it first (switch back to its branch if the pause says so), or \
                 rebuild it"
            ));
        }
        // A halted session cannot flush; its laptop side is snapshotted below.
        if !sessions.iter().any(SessionStatus::halted) {
            m.act(Act::Flush, Pick::Ids(&own)).map_err(|e| {
                format!(
                    "could not bring the host's last changes to the laptop ({e}); the workspace \
                     stays. Try again when the host can be reached"
                )
            })?;
        }
    }

    // A folder that is not a git repo has no snapshots.
    if let Some(laptop) = laptop.as_deref().filter(|l| l.is_dir() && has_git(l)) {
        Git::open(laptop)
            .and_then(|g| g.snapshot(laptop, id.as_str()))
            .map_err(|e| format!("the last safety snapshot failed, so nothing was removed: {e}"))?;
    }
    if let Some((m, _)) = &sync {
        m.act(Act::Terminate, Pick::Ids(&own))
            .map_err(|e| e.to_string())?;
    }
    ctx.call_long::<Value>(Request::WorkspaceRemove {
        workspace: id.clone(),
    })?;
    ctx.places.forget_workspace(id);
    ctx.shared.sync.forget(id.as_str());

    let (removed, kept_reason) = match (&repo, &laptop) {
        (Some(repo), Some(laptop)) => remove_worktree(repo, laptop),
        _ => (
            false,
            Some("its project is not one of this laptop's, so the repo is not known".into()),
        ),
    };
    Ok(Removed {
        removed,
        kept_reason,
    })
}

/// `git worktree remove` for a clean linked worktree; else why it stays.
fn remove_worktree(repo: &Path, folder: &Path) -> (bool, Option<String>) {
    let same = |a: &Path| {
        fs::canonicalize(a).is_ok_and(|a| fs::canonicalize(folder).is_ok_and(|b| a == b))
    };
    if same(repo) {
        return (
            false,
            Some("it is the project's repo folder, which the deck never removes".into()),
        );
    }
    if !has_git(repo) {
        return (
            false,
            Some("the project is not a git repo, so the deck leaves this folder alone".into()),
        );
    }
    let git = match Git::open(repo) {
        Ok(git) => git,
        Err(e) => return (false, Some(e.to_string())),
    };
    let main = git
        .worktrees()
        .ok()
        .and_then(|list| list.into_iter().next());
    if main.is_some_and(|m| same(&m.path)) {
        return (
            false,
            Some("it is the repo's main checkout, which the deck never removes".into()),
        );
    }
    match git.remove_worktree(folder) {
        Ok(()) => (true, None),
        Err(GitError::Dirty {
            changed,
            untracked,
            ignored,
            ..
        }) => (
            false,
            Some(format!(
                "it has {changed} changed, {untracked} untracked and {ignored} ignored files \
                 (like a .env or a local database): commit or move them, then remove it with \
                 `git worktree remove`"
            )),
        ),
        Err(GitError::NotWorktree(_)) => (
            false,
            Some("it is not a linked worktree of the repo".into()),
        ),
        Err(e) => (false, Some(fit(&e.to_string(), MAX_MESSAGE))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_from_the_window_are_read() {
        assert_eq!(
            Place::parse(json!({"kind": "current"})).unwrap(),
            Place::Current
        );
        assert_eq!(
            Place::parse(json!({
                "kind": "new_worktree", "from": "main", "slug": "Fix login", "bringChanges": true
            }))
            .unwrap(),
            Place::NewWorktree {
                from: "main".into(),
                slug: "Fix login".into(),
                bring_changes: true
            }
        );
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_str().unwrap().to_owned();
        assert_eq!(
            Place::parse(json!({"kind": "existing", "folder": folder})).unwrap(),
            Place::Existing { folder }
        );
    }

    #[test]
    fn bad_places_are_refused() {
        for bad in [
            json!({"kind": "elsewhere"}),
            json!({"kind": "new_worktree", "from": "main", "slug": "x"}),
            json!({"kind": "new_worktree", "from": "-x", "slug": "x", "bringChanges": false}),
            json!({"kind": "new_worktree", "from": "a..b", "slug": "x", "bringChanges": false}),
            json!({"kind": "new_worktree", "from": "main", "slug": " ", "bringChanges": false}),
            json!({"kind": "new_worktree", "from": "main", "slug": "x", "bringChanges": false, "extra": 1}),
            json!({"kind": "existing", "folder": "relative/path"}),
            json!({"kind": "existing", "folder": "/no/such/folder/here"}),
            json!({"folder": "/tmp"}),
            json!("current"),
        ] {
            assert!(Place::parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn bringing_changes_copies_edits_and_new_files_and_applies_deletions() {
        let temp = tempfile::tempdir().unwrap();
        let from = temp.path().join("from");
        let to = temp.path().join("to");
        for dir in [&from, &to] {
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("same.txt"), "same\n").unwrap();
            fs::write(dir.join("src/edit.rs"), "old\n").unwrap();
            fs::write(dir.join("gone.txt"), "bye\n").unwrap();
        }
        fs::write(from.join("src/edit.rs"), "new\n").unwrap();
        fs::write(from.join("src/added.rs"), "added\n").unwrap();
        fs::remove_file(from.join("gone.txt")).unwrap();
        fs::write(from.join(".env"), "SECRET=1\n").unwrap();
        let policy = deck_sync::build_policy(&from, &deck_sync::PolicyOptions::default()).unwrap();
        bring(&from, &to, &policy).unwrap();
        assert_eq!(fs::read_to_string(to.join("src/edit.rs")).unwrap(), "new\n");
        assert_eq!(
            fs::read_to_string(to.join("src/added.rs")).unwrap(),
            "added\n"
        );
        assert_eq!(fs::read_to_string(to.join("same.txt")).unwrap(), "same\n");
        assert!(!to.join("gone.txt").exists());
        assert!(
            !to.join(".env").exists(),
            "what never syncs stays where it is"
        );
    }

    /// deckd answers `workspace_create` with another laptop folder (here a
    /// secrets folder): the start refuses it, removes the workspace again,
    /// and the laptop records nothing.
    #[test]
    fn a_deckd_answer_that_names_another_folder_is_refused() {
        use crate::places::{Places, ProjectPlace};
        use crate::work::Where;
        use crate::work::testing;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo = testing::repo(&root.join("app"));
        let aws = root.join(".aws");
        fs::create_dir(&aws).unwrap();
        let places = Places::new(root.join("record"));
        let pr = ProjectId::new(1);
        places
            .save_project(
                &pr,
                &ProjectPlace {
                    repo: repo.clone(),
                    default_branch: Some("main".into()),
                },
            )
            .unwrap();
        let project = json!({
            "id": "pr-1", "name": "app", "repo": repo, "default_branch": "main",
            "stage": "ready", "created": 1, "updated": 1,
        });
        let lying = json!({
            "id": "ws-1", "project": "pr-1", "laptop_folder": aws,
            "host_folder": aws, "created": 1,
        });
        let removed = Arc::new(AtomicBool::new(false));
        let heard = Arc::clone(&removed);
        let link = testing::link();
        crate::link::fake_deckd(&link, move |req| match req {
            Request::ProjectList => Ok(json!([project])),
            Request::WorkspaceList => Ok(json!([])),
            Request::WorkspaceCreate(_) => Ok(lying.clone()),
            Request::WorkspaceRemove { .. } => {
                heard.store(true, Ordering::SeqCst);
                Ok(json!({}))
            }
            other => Err(format!("unexpected {}", other.name())),
        });
        let ctx = testing::ctx(link, Where::Local, Err("none".into()), places);
        let err = start(&ctx, &pr, &Place::Current, None).unwrap_err();
        assert!(err.contains("another project or folder"), "{err}");
        assert!(
            removed.load(Ordering::SeqCst),
            "the new workspace went again"
        );
        assert!(ctx.places.workspace(&WorkspaceId::new(1)).is_none());
    }

    /// Local mode: a repo with no commits yet and a folder that is not a
    /// git repo both start in the folder itself; a new worktree is refused
    /// with the reason, and nothing is made for it.
    #[test]
    fn a_repo_with_no_commits_and_a_plain_folder_start_in_the_folder_itself() {
        use crate::places::{Places, ProjectPlace};
        use crate::work::{Where, testing};
        use std::sync::{Arc, Mutex};

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let fresh = root.join("fresh");
        fs::create_dir(&fresh).unwrap();
        testing::git(&fresh, &["init", "-q"]);
        fs::write(fresh.join("a.txt"), "a\n").unwrap();
        let notes = root.join("notes");
        fs::create_dir(&notes).unwrap();
        fs::write(notes.join("todo.md"), "- x\n").unwrap();

        for (folder, branch) in [(&fresh, Some("main")), (&notes, None)] {
            let places = Places::new(root.join("record").join(folder.file_name().unwrap()));
            let pr = ProjectId::new(1);
            let place = ProjectPlace {
                repo: folder.clone(),
                default_branch: branch.map(str::to_owned),
            };
            places.save_project(&pr, &place).unwrap();
            let project = json!({
                "id": "pr-1", "name": "p", "repo": folder,
                "default_branch": branch.unwrap_or_default(),
                "stage": "ready", "created": 1, "updated": 1,
            });
            let made = json!({
                "id": "ws-1", "project": "pr-1", "laptop_folder": folder,
                "host_folder": folder, "created": 1,
            });
            let drafts = Arc::new(Mutex::new(Vec::new()));
            let heard = Arc::clone(&drafts);
            let link = testing::link();
            crate::link::fake_deckd(&link, move |req| match req {
                Request::ProjectList => Ok(json!([project])),
                Request::WorkspaceList => Ok(json!([])),
                Request::WorkspaceCreate(draft) => {
                    crate::lock(&heard).push(draft.clone());
                    Ok(made.clone())
                }
                other => Err(format!("unexpected {}", other.name())),
            });
            let ctx = testing::ctx(link, Where::Local, Err("none".into()), places);

            let worktree = Place::NewWorktree {
                from: "main".into(),
                slug: "fix".into(),
                bring_changes: false,
            };
            let err = start(&ctx, &pr, &worktree, None).unwrap_err();
            let why = if branch.is_some() {
                "no commits yet"
            } else {
                "not a git repo"
            };
            assert!(err.contains(why), "{folder:?}: {err}");
            assert!(crate::lock(&drafts).is_empty(), "{folder:?}");

            let ws = start(&ctx, &pr, &Place::Current, None).unwrap();
            assert_eq!(Path::new(&ws.laptop_folder), folder.as_path());
            let drafts = crate::lock(&drafts);
            assert_eq!(drafts.len(), 1, "{folder:?}");
            assert_eq!(drafts[0].branch.as_deref(), branch, "{folder:?}");
            assert_eq!(
                ctx.places.workspace(&ws.id).map(|w| w.laptop),
                Some(folder.clone())
            );
        }
        assert!(!root.join("fresh-wt").exists() && !root.join("notes-wt").exists());
    }
}
