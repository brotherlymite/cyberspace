//! The host's tools and its root in deckd (SPEC 19): the tool list, install
//! panes, the sweep, and the times that tell an idle workdir.

use std::path::{Path, PathBuf};

use deck_proto::host::check_sweep;
use deck_proto::ids::check_slug;
use deck_proto::{PaneInfo, PaneKind, ProjectInfo, SweepItem, SweepKind, ToolInfo, WorkspaceId};

use super::{Deckd, Launch};
use crate::agents;
use crate::lamps;
use crate::paths::{mkdir_private, now};
use crate::sweep::{self, Places, Records};
use crate::tools::{self, ProjectUse};
use crate::work::remove_below;

impl Deckd {
    pub(super) fn host_tools(&self) -> Vec<ToolInfo> {
        let path = self.search_path(None);
        let tools_dir = self.paths.layout.tools();
        let tmp_dir = self.paths.layout.tmp();
        let host = tools::Host::new(&tools_dir, &tmp_dir, &path);
        let projects: Vec<ProjectInfo> = self.lock().projects.values().cloned().collect();
        let files: Vec<Option<PathBuf>> = projects
            .iter()
            .map(|p| tools::project_files(p, Some(&self.work), self.remote))
            .collect();
        let uses: Vec<ProjectUse<'_>> = projects
            .iter()
            .zip(&files)
            .map(|(p, f)| ProjectUse {
                name: &p.name,
                ecosystems: &p.ecosystems,
                files: f.as_deref(),
            })
            .collect();
        let loaded = self.harnesses.reload();
        tools::list(&host, agents::registry(&loaded).ok(), &uses)
    }

    /// Open a visible pane titled `install · <tool>` that runs the tool's
    /// install steps through `deck run-steps`. When it ends, deckd reads
    /// the login PATH and the harnesses again.
    pub(super) fn tool_install(&self, tool: &str) -> Result<PaneInfo, String> {
        check_slug("tool", tool, 32).map_err(|e| e.to_string())?;
        let path = self.search_path(None);
        let tools_dir = self.paths.layout.tools();
        let tmp_dir = self.paths.layout.tmp();
        let host = tools::Host::new(&tools_dir, &tmp_dir, &path);
        let loaded = self.harnesses.reload();
        let plan = tools::plan(&host, tool, agents::registry(&loaded).ok())?;
        let root = &self.paths.layout.root;
        for dir in std::iter::once(root).chain(&plan.dirs) {
            mkdir_private(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        }
        if let Some(rel) = plan.clear {
            remove_below(&tools_dir, rel)?;
        }
        let mut argv = vec![self.deck_str()?.to_owned(), "run-steps".to_owned()];
        for file in &plan.remove {
            argv.push("--remove".into());
            argv.push(file.to_string_lossy().into_owned());
        }
        for step in plan.steps {
            argv.push("--".into());
            argv.extend(step);
        }
        let info = self.launch(Launch {
            kind: PaneKind::Shell,
            title: format!("install · {tool}"),
            cwd: self.paths.layout.root_text(),
            argv,
            env: plan.env,
            harness: None,
            model: None,
            workspace: None,
            lamp: lamps::first_lamp(PaneKind::Shell),
            task: None,
        })?;
        let mut st = self.lock();
        let ended = st.panes.get(&info.id).is_none_or(|l| l.row.ended);
        if !ended {
            st.installs.insert(info.id.clone());
        }
        drop(st);
        self.log.line(format!("install {tool} in {}", info.id));
        if ended {
            // It ended before the monitor could see it as an install.
            self.after_install();
        }
        Ok(info)
    }

    /// An install pane ended: a profile may have a new PATH line, and a
    /// harness may be there now. Windows ask for the tool list again.
    pub(super) fn after_install(&self) {
        let _ = self.login.renew();
        self.harnesses.reload();
        self.log.line("an install ended; read the login PATH again");
    }

    /// Everything under the root that can go now.
    pub(super) fn sweep_list(&self) -> Vec<SweepItem> {
        let layout = &self.paths.layout;
        let places = Places {
            root: &layout.root,
            work: self.work.root(),
            data: &layout.data,
            home: &layout.home,
        };
        sweep::scan(&places, &self.sweep_records(), now())
    }

    fn sweep_records(&self) -> Records {
        let (cwds, mut rec) = {
            let st = self.lock();
            let cwds: Vec<String> = st.panes.values().map(|l| l.row.info.cwd.clone()).collect();
            let rec = Records {
                workspaces: st
                    .workspaces
                    .values()
                    .filter(|w| self.owns_workdir(&w.id, &w.host_folder))
                    .map(|w| w.id.clone())
                    .collect(),
                projects: st.projects.keys().cloned().collect(),
                tasks: st.tasks.keys().cloned().collect(),
                making: st.making.keys().cloned().collect(),
                panes: st.pending.values().cloned().collect(),
                installing: !st.installs.is_empty(),
            };
            (cwds, rec)
        };
        rec.panes
            .extend(cwds.iter().map(|c| agents::real_folder(c)));
        rec
    }

    /// The workspace's host folder is the workdir deckd made for it.
    fn owns_workdir(&self, id: &WorkspaceId, host_folder: &str) -> bool {
        self.remote && Path::new(host_folder) == self.work.workdir(id)
    }

    /// Delete paths from the sweep list. The list is made again first and
    /// every path must still be on it, else nothing is deleted. An idle
    /// workdir goes with its workspace. Answers the bytes freed.
    pub(super) fn sweep_delete(&self, paths: &[String]) -> Result<u64, String> {
        check_sweep(paths).map_err(|e| e.to_string())?;
        let listed = self.sweep_list();
        let mut picked: Vec<&SweepItem> = Vec::new();
        for p in paths {
            let item = listed.iter().find(|i| i.path == *p).ok_or_else(|| {
                format!(
                    "{p} is not on the clean-up list any more (it may be in use again); list again"
                )
            })?;
            if !picked.iter().any(|i| i.path == item.path) {
                picked.push(item);
            }
        }
        let mut freed = 0u64;
        for (n, item) in picked.iter().enumerate() {
            let done = match item.kind {
                SweepKind::IdleWorkdir => workspace_of(&item.path)
                    .ok_or_else(|| format!("{} is not a workdir", item.path))
                    .and_then(|id| self.workspace_remove(&id)),
                SweepKind::Workdir => self.remove_unused(&item.path, workspace_of(&item.path)),
                _ => self.remove_unused(&item.path, None),
            };
            if let Err(e) = done {
                return Err(if n == 0 {
                    e
                } else {
                    format!("deleted {n} of {} ({freed} bytes), then: {e}", picked.len())
                });
            }
            freed = freed.saturating_add(item.bytes);
            self.log.line(format!("sweep: deleted {}", item.path));
        }
        Ok(freed)
    }

    /// Delete `rel` below the root unless a pane works in it, or its
    /// workspace is being made or removed.
    fn remove_unused(&self, rel: &str, ws: Option<WorkspaceId>) -> Result<(), String> {
        let root = &self.paths.layout.root;
        let real = agents::real_folder(&root.join(rel).to_string_lossy());
        {
            let st = self.lock();
            if let Some(user) = st.folder_user(&real) {
                return Err(user);
            }
            if let Some(id) = &ws {
                if st.making.contains_key(id)
                    || st.clearing.contains(id)
                    || st.workspaces.contains_key(id)
                {
                    return Err(format!("{rel} is in use by {id}"));
                }
            }
        }
        remove_below(root, rel).map(drop)
    }

    /// Set the time of each deck-made workdir that a pane works in, or of
    /// the one that holds `closed` (a pane that just closed there).
    pub(super) fn stamp_workdirs(&self, closed: Option<&str>) {
        if !self.remote {
            return;
        }
        let (cwds, owned) = {
            let st = self.lock();
            let cwds: Vec<String> = match closed {
                Some(c) => vec![c.to_owned()],
                None => st.panes.values().map(|l| l.row.info.cwd.clone()).collect(),
            };
            let owned: Vec<WorkspaceId> = st
                .workspaces
                .values()
                .filter(|w| self.owns_workdir(&w.id, &w.host_folder))
                .map(|w| w.id.clone())
                .collect();
            (cwds, owned)
        };
        if cwds.is_empty() {
            return;
        }
        let real: Vec<PathBuf> = cwds.iter().map(|c| agents::real_folder(c)).collect();
        for id in owned {
            let dir = agents::real_folder(&self.work.workdir(&id).to_string_lossy());
            if real.iter().any(|c| c.starts_with(&dir)) {
                self.work.stamp_workdir(&id);
            }
        }
    }
}

/// The workspace of `work/ws-N`.
fn workspace_of(rel: &str) -> Option<WorkspaceId> {
    let name = rel.strip_prefix("work/")?;
    WorkspaceId::try_from(name).ok()
}
