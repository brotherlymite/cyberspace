//! Projects and workspaces in deckd (SPEC 10.2, 10.3, 9.8). The laptop
//! drives the stages and the sync; deckd keeps the records, makes the host
//! workdirs from project seeds, and keeps the laptop's sync reports.

use std::fs;
use std::path::Path;

use deck_proto::projects::check_rel_path;
use deck_proto::{
    Event, HostInfo, ProjectDraft, ProjectId, ProjectInfo, ProjectStage, ProjectStageSet,
    SyncReport, TaskId, VERSION, WorkspaceDraft, WorkspaceId, WorkspaceInfo,
};

use super::engine::no_task;
use super::{Deckd, State};
use crate::agents;
use crate::paths::now;
use crate::work::{self, remove_below};

fn no_project(id: &ProjectId) -> String {
    format!("no project {id}")
}

fn no_workspace(id: &WorkspaceId) -> String {
    format!("no workspace {id}")
}

fn stage_name(s: ProjectStage) -> &'static str {
    match s {
        ProjectStage::Added => "Added",
        ProjectStage::Checking => "Checking",
        ProjectStage::Seeding => "Seeding",
        ProjectStage::Ready => "Ready",
        ProjectStage::Error => "Error",
    }
}

/// Whether a project may go from `from` to `to` (SPEC 10.2): one stage
/// forward at a time, Error from anywhere, Retry from Error to an earlier
/// stage, and Ready back to Seeding to refresh the seed. Only a remote host
/// has seeds, so local mode goes from Checking straight to Ready.
pub(super) fn stage_allowed(from: ProjectStage, to: ProjectStage, remote: bool) -> bool {
    use ProjectStage::{Added, Checking, Error, Ready, Seeding};
    match (from, to) {
        (_, Error) | (Added, Checking) | (Error, Added | Checking) => true,
        (Checking | Error | Ready, Seeding) | (Seeding, Ready) => remote,
        (Checking, Ready) => !remote,
        _ => false,
    }
}

/// The same report, apart from when the laptop read it.
fn same_report(a: &SyncReport, b: &SyncReport) -> bool {
    a.badge == b.badge
        && a.pending == b.pending
        && a.conflicts == b.conflicts
        && a.message == b.message
}

impl State {
    /// A workspace as clients see it. Its task is the task whose workspace
    /// folder is its host folder, else the task it was made for while that
    /// task is not archived.
    pub(super) fn workspace_view(&self, w: &WorkspaceInfo) -> WorkspaceInfo {
        let host = Path::new(&w.host_folder);
        let matched = self
            .tasks
            .values()
            .find(|t| {
                t.info
                    .workspace
                    .as_ref()
                    .is_some_and(|ws| Path::new(&ws.folder) == host)
            })
            .map(|t| t.info.id.clone());
        let mut view = w.clone();
        view.task = matched.or_else(|| w.task.clone().filter(|t| self.tasks.contains_key(t)));
        view
    }

    /// A pane, agent or shell, whose folder is `folder` or inside it.
    pub(super) fn folder_user(&self, folder: &Path) -> Option<String> {
        let shown = folder.display();
        for (id, live) in &self.panes {
            if agents::real_folder(&live.row.info.cwd).starts_with(folder) {
                return Some(format!(
                    "pane {id} ({}) works in {shown}; close it first",
                    live.row.info.title
                ));
            }
        }
        self.pending
            .iter()
            .find(|(_, f)| f.starts_with(folder))
            .map(|(id, _)| format!("pane {id} is starting in {shown}; close it first"))
    }
}

impl Deckd {
    pub(super) fn host_info(&self) -> HostInfo {
        HostInfo {
            version: VERSION.to_owned(),
            os: work::os_name().to_owned(),
            arch: work::arch_name().to_owned(),
            remote: self.remote,
            root: self.paths.layout.root_text(),
            work_root: self.work.root_text(),
            home: crate::paths::user_home()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }

    pub(super) fn project_list(&self) -> Vec<ProjectInfo> {
        self.lock().projects.values().cloned().collect()
    }

    pub(super) fn project_add(&self, draft: ProjectDraft) -> Result<ProjectInfo, String> {
        draft.validate().map_err(|e| e.to_string())?;
        let mut st = self.lock();
        let repo = Path::new(&draft.repo);
        if let Some(p) = st.projects.values().find(|p| Path::new(&p.repo) == repo) {
            return Err(format!(
                "{} is already the project {} ({})",
                draft.repo, p.id, p.name
            ));
        }
        let id = st.store.next_project().map_err(|e| e.to_string())?;
        let at = now();
        let info = ProjectInfo {
            id,
            name: draft.name,
            repo: draft.repo,
            default_branch: draft.default_branch,
            stage: ProjectStage::Added,
            error: None,
            seed_commit: None,
            seed_folder: None,
            ecosystems: Vec::new(),
            created: at,
            updated: at,
        };
        st.store.put_project(&info).map_err(|e| e.to_string())?;
        st.projects.insert(info.id.clone(), info.clone());
        st.emit(Event::ProjectUpdated(Box::new(info.clone())));
        drop(st);
        self.log.line(format!("project {} added", info.id));
        Ok(info)
    }

    pub(super) fn project_stage(&self, set: ProjectStageSet) -> Result<ProjectInfo, String> {
        set.validate().map_err(|e| e.to_string())?;
        let id = &set.project;
        // The seed on disk is looked at before the lock is taken.
        let has_seed = self.work.has_seed(id);
        let disk_commit = if has_seed {
            self.work.seed_commit(id)
        } else {
            None
        };
        let mut st = self.lock();
        if st.dropping.contains(id) {
            return Err(format!("{id} is being removed"));
        }
        let mut p = st.projects.get(id).cloned().ok_or_else(|| no_project(id))?;
        if !stage_allowed(p.stage, set.stage, self.remote) {
            let mode = if self.remote { "remote" } else { "local" };
            return Err(format!(
                "{id} cannot go from {} to {} in {mode} mode",
                stage_name(p.stage),
                stage_name(set.stage)
            ));
        }
        if self.remote && set.stage == ProjectStage::Ready && !has_seed {
            return Err(format!(
                "{id} has no seed on this host yet; run deck seed-unpack first"
            ));
        }
        p.stage = set.stage;
        p.error = set.error;
        // A seed on this host knows its own commit; one made from no
        // commit has none, whatever an older seed had.
        p.seed_commit = if has_seed {
            set.seed_commit.or(disk_commit)
        } else {
            set.seed_commit.or(p.seed_commit)
        };
        if let Some(list) = set.ecosystems {
            p.ecosystems = list;
        }
        p.seed_folder = has_seed.then(|| self.work.seed(id).to_string_lossy().into_owned());
        p.updated = now();
        st.store.put_project(&p).map_err(|e| e.to_string())?;
        st.projects.insert(id.clone(), p.clone());
        st.emit(Event::ProjectUpdated(Box::new(p.clone())));
        drop(st);
        self.log
            .line(format!("project {id} stage {}", stage_name(p.stage)));
        Ok(p)
    }

    /// Forget a project and delete its folder on this host (its seed).
    /// Refused while it has workspaces. The repo on the laptop is never
    /// touched.
    pub(super) fn project_remove(&self, id: &ProjectId) -> Result<(), String> {
        {
            let mut st = self.lock();
            if !st.projects.contains_key(id) {
                return Err(no_project(id));
            }
            if st.dropping.contains(id) {
                return Err(format!("{id} is already being removed"));
            }
            let users: Vec<&str> = st
                .workspaces
                .values()
                .filter(|w| w.project == *id)
                .map(|w| w.id.as_str())
                .chain(
                    st.making
                        .iter()
                        .filter(|(_, p)| *p == id)
                        .map(|(w, _)| w.as_str()),
                )
                .collect();
            if !users.is_empty() {
                return Err(format!(
                    "{id} still has workspaces ({}); remove them first",
                    users.join(", ")
                ));
            }
            st.dropping.insert(id.clone());
        }
        let removed = self.work.remove_project(id);
        let mut st = self.lock();
        st.dropping.remove(id);
        removed?;
        st.store.delete_project(id).map_err(|e| e.to_string())?;
        st.projects.remove(id);
        st.emit(Event::ProjectRemoved {
            project: id.clone(),
        });
        drop(st);
        self.log.line(format!("project {id} removed"));
        Ok(())
    }

    pub(super) fn workspace_list(&self) -> Vec<WorkspaceInfo> {
        let st = self.lock();
        st.workspaces
            .values()
            .map(|w| st.workspace_view(w))
            .collect()
    }

    /// Make a workspace's host folder: a copy of the project seed on a
    /// remote host, the laptop folder itself in local mode.
    pub(super) fn workspace_create(&self, draft: WorkspaceDraft) -> Result<WorkspaceInfo, String> {
        draft.validate().map_err(|e| e.to_string())?;
        let local = !self.remote;
        if local {
            let meta = fs::metadata(&draft.laptop_folder)
                .map_err(|e| format!("cannot open {}: {e}", draft.laptop_folder))?;
            if !meta.is_dir() {
                return Err(format!("{} is not a folder", draft.laptop_folder));
            }
        }
        let id = {
            let mut st = self.lock();
            let p = st
                .projects
                .get(&draft.project)
                .ok_or_else(|| no_project(&draft.project))?;
            if p.stage != ProjectStage::Ready {
                return Err(format!(
                    "{} is in stage {}; only a Ready project gets workspaces",
                    p.id,
                    stage_name(p.stage)
                ));
            }
            if st.dropping.contains(&draft.project) {
                return Err(format!("{} is being removed", draft.project));
            }
            if let Some(t) = &draft.task {
                if !st.tasks.contains_key(t) {
                    return Err(no_task(t));
                }
            }
            if local {
                let folder = Path::new(&draft.laptop_folder);
                if let Some(w) = st
                    .workspaces
                    .values()
                    .find(|w| Path::new(&w.host_folder) == folder)
                {
                    return Err(format!("{} already uses {}", w.id, draft.laptop_folder));
                }
            }
            let id = st.store.next_workspace().map_err(|e| e.to_string())?;
            st.making.insert(id.clone(), draft.project.clone());
            id
        };
        let host_folder = if local {
            Ok(draft.laptop_folder.clone())
        } else {
            self.work
                .copy_seed(&draft.project, &id)
                .map(|p| p.to_string_lossy().into_owned())
        };
        let mut st = self.lock();
        st.making.remove(&id);
        let info = WorkspaceInfo {
            id,
            project: draft.project,
            laptop_folder: draft.laptop_folder,
            host_folder: host_folder?,
            branch: draft.branch,
            task: draft.task,
            sync: None,
            created: now(),
        };
        if let Err(e) = st.store.put_workspace(&info) {
            drop(st);
            if !local {
                let _ = self.work.remove_workdir(&info.id);
            }
            return Err(e.to_string());
        }
        st.workspaces.insert(info.id.clone(), info.clone());
        let view = st.workspace_view(&info);
        st.emit(Event::WorkspaceUpdated(Box::new(view.clone())));
        drop(st);
        self.log
            .line(format!("workspace {} made for {}", view.id, view.project));
        Ok(view)
    }

    /// Forget a workspace. On a remote host its workdir and the baselines
    /// of its tasks go too; in local mode nothing is deleted, since the
    /// laptop owns its worktrees (SPEC 10.5).
    pub(super) fn workspace_remove(&self, id: &WorkspaceId) -> Result<(), String> {
        let (owned, baselines) = {
            let mut st = self.lock();
            let w = st.workspaces.get(id).ok_or_else(|| no_workspace(id))?;
            if st.clearing.contains(id) {
                return Err(format!("{id} is already being removed"));
            }
            if let Some(user) = st.folder_user(&agents::real_folder(&w.host_folder)) {
                return Err(user);
            }
            // Only a workdir the deck made is ever deleted.
            let host = Path::new(&w.host_folder);
            let owned = self.remote && host == self.work.workdir(id);
            let baselines: Vec<TaskId> = if owned {
                st.tasks
                    .values()
                    .filter(|t| {
                        t.info
                            .workspace
                            .as_ref()
                            .is_some_and(|ws| Path::new(&ws.folder) == host)
                    })
                    .map(|t| t.info.id.clone())
                    .collect()
            } else {
                Vec::new()
            };
            st.clearing.insert(id.clone());
            (owned, baselines)
        };
        let removed = if owned {
            self.work.remove_workdir(id).and_then(|()| {
                baselines.iter().try_for_each(|t| {
                    remove_below(&self.paths.layout.data, &format!("baselines/{t}")).map(drop)
                })
            })
        } else {
            Ok(())
        };
        let mut st = self.lock();
        st.clearing.remove(id);
        removed?;
        st.store.delete_workspace(id).map_err(|e| e.to_string())?;
        st.workspaces.remove(id);
        st.emit(Event::WorkspaceRemoved {
            workspace: id.clone(),
        });
        drop(st);
        self.log.line(format!("workspace {id} removed"));
        Ok(())
    }

    /// Delete one path in a remote workdir: the losing copy of a sync
    /// conflict when you keep the laptop's (SPEC 9.8).
    pub(super) fn workspace_remove_path(&self, id: &WorkspaceId, path: &str) -> Result<(), String> {
        if !self.remote {
            return Err(
                "in local mode the laptop owns the workspace folder; deckd deletes nothing in it"
                    .into(),
            );
        }
        check_rel_path(path).map_err(|e| e.to_string())?;
        {
            let st = self.lock();
            let w = st.workspaces.get(id).ok_or_else(|| no_workspace(id))?;
            if Path::new(&w.host_folder) != self.work.workdir(id) {
                return Err(format!("{id} has no workdir that deckd made"));
            }
            if st.clearing.contains(id) {
                return Err(format!("{id} is being removed"));
            }
        }
        self.work.remove_in_workdir(id, path)?;
        self.log.line(format!("workspace {id}: removed a path"));
        Ok(())
    }

    /// Keep the laptop's view of a workspace's sync. Windows hear of it
    /// only when more than the read time changed.
    pub(super) fn sync_report(&self, id: &WorkspaceId, report: SyncReport) -> Result<(), String> {
        report.validate().map_err(|e| e.to_string())?;
        let mut st = self.lock();
        let w = st.workspaces.get_mut(id).ok_or_else(|| no_workspace(id))?;
        let changed = w.sync.as_ref().is_none_or(|old| !same_report(old, &report));
        w.sync = Some(report);
        let saved = w.clone();
        st.store.put_workspace(&saved).map_err(|e| e.to_string())?;
        if changed {
            let view = st.workspace_view(&saved);
            st.emit(Event::WorkspaceUpdated(Box::new(view)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_go_forward_one_at_a_time() {
        use ProjectStage::*;
        let all = [Added, Checking, Seeding, Ready, Error];
        let allowed = |remote: bool| {
            let mut out = Vec::new();
            for from in all {
                for to in all {
                    if stage_allowed(from, to, remote) {
                        out.push((from, to));
                    }
                }
            }
            out
        };
        let mut remote = vec![
            (Added, Checking),
            (Checking, Seeding),
            (Seeding, Ready),
            (Ready, Seeding),
            (Error, Added),
            (Error, Checking),
            (Error, Seeding),
        ];
        remote.extend(all.map(|s| (s, Error)));
        remote.sort_by_key(|(a, b)| (*a as u8, *b as u8));
        let mut got = allowed(true);
        got.sort_by_key(|(a, b)| (*a as u8, *b as u8));
        assert_eq!(got, remote);

        // Local mode has no seed.
        assert!(stage_allowed(Checking, Ready, false));
        assert!(!stage_allowed(Checking, Seeding, false));
        assert!(!stage_allowed(Ready, Seeding, false));
        assert!(!stage_allowed(Error, Seeding, false));
        assert!(!stage_allowed(Checking, Ready, true));
        // Never straight to Ready, never backwards but by Retry.
        for remote in [true, false] {
            assert!(!stage_allowed(Error, Ready, remote));
            assert!(!stage_allowed(Added, Ready, remote));
            assert!(!stage_allowed(Ready, Added, remote));
            assert!(!stage_allowed(Checking, Checking, remote));
        }
    }

    #[test]
    fn a_report_that_only_has_a_new_time_is_the_same() {
        let a = SyncReport {
            badge: deck_proto::SyncBadge::Syncing,
            pending: 3,
            conflicts: vec![],
            message: None,
            at: 1,
        };
        assert!(same_report(&a, &SyncReport { at: 9, ..a.clone() }));
        assert!(!same_report(
            &a,
            &SyncReport {
                pending: 2,
                ..a.clone()
            }
        ));
    }
}
