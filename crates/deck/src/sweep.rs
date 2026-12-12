//! The sweep (SPEC 19): what under the root can be deleted while the deck
//! runs, and why. deckd gives what it knows (records, panes, work under
//! way); this module reads the folders. deckd deletes only paths that a
//! fresh scan still lists, with the careful delete of `crate::work`.
//!
//! Listed: `work/*` with no workspace (Workdir) or with a workspace but no
//! pane for [`IDLE_DAYS`] (IdleWorkdir), `projects/*` with no project
//! (Seed), copies and unpacks that did not finish and leftover install
//! downloads (Temp), `tasks/*` and `baselines/*` of archived or missing
//! tasks (TaskFiles), and old logs (Log). Never a folder a pane works in.

use std::collections::BTreeSet;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use deck_proto::{ProjectId, SweepItem, SweepKind, TaskId, WorkspaceId};

/// A workdir with no pane for this many days is idle. Its own
/// modification time says when a pane last used it: deckd sets it when
/// it makes the workdir, while panes work in it, and when one closes.
pub const IDLE_DAYS: i64 = 7;
/// Log files older than this many days go.
pub const LOG_DAYS: i64 = 30;
/// A temp file or folder younger than this may belong to work under way.
const TEMP_AGE: i64 = 3600;
/// The most entries counted for the size of one item.
const MAX_WALK: usize = 1_000_000;
const DAY: i64 = 86_400;

/// The folders to look in. Only what is inside `root` is listed.
#[derive(Debug, Clone, Copy)]
pub struct Places<'a> {
    pub root: &'a Path,
    /// Holds `work/` and `projects/`.
    pub work: &'a Path,
    /// Holds `tasks/` and `baselines/`.
    pub data: &'a Path,
    /// deckd's home, with `logs/`.
    pub home: &'a Path,
}

/// What deckd knows, taken under its lock.
#[derive(Debug, Clone, Default)]
pub struct Records {
    /// Workspaces whose host folder is the workdir deckd made for them.
    pub workspaces: BTreeSet<WorkspaceId>,
    pub projects: BTreeSet<ProjectId>,
    /// Tasks that are not archived.
    pub tasks: BTreeSet<TaskId>,
    /// Workspaces whose workdir is being copied.
    pub making: BTreeSet<WorkspaceId>,
    /// The real folder of every pane, ended or not, and of panes starting.
    pub panes: Vec<PathBuf>,
    /// An install pane runs: `tmp/` holds its download.
    pub installing: bool,
}

impl Records {
    /// A pane works in `path` or below it.
    fn busy(&self, path: &Path) -> bool {
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.panes.iter().any(|p| p.starts_with(&real))
    }
}

/// Everything that can go, at time `now` (Unix seconds).
pub fn scan(places: &Places<'_>, rec: &Records, now: i64) -> Vec<SweepItem> {
    let mut out = Vec::new();
    let mut add = |path: &Path, meta: &Metadata, kind: SweepKind, reason: String| {
        let Some(rel) = path
            .strip_prefix(places.root)
            .ok()
            .and_then(Path::to_str)
            .filter(|r| !r.is_empty())
        else {
            return;
        };
        if rec.busy(path) {
            return;
        }
        out.push(SweepItem {
            path: rel.to_owned(),
            kind,
            bytes: size(path),
            modified: mtime(meta),
            reason,
        });
    };
    let old = |meta: &Metadata| now - mtime(meta) >= TEMP_AGE;

    for (path, name, meta) in entries(&places.work.join("work")) {
        if let Ok(id) = WorkspaceId::try_from(name.as_str()) {
            if rec.making.contains(&id) {
                continue;
            }
            if !rec.workspaces.contains(&id) {
                add(
                    &path,
                    &meta,
                    SweepKind::Workdir,
                    "no workspace uses it".into(),
                );
                continue;
            }
            let idle = now - mtime(&meta);
            if meta.is_dir() && idle >= IDLE_DAYS * DAY {
                let days = idle / DAY;
                add(
                    &path,
                    &meta,
                    SweepKind::IdleWorkdir,
                    format!("no pane for {days} days; removing it also removes the workspace"),
                );
            }
        } else if let Some(inner) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp")) {
            let copying = WorkspaceId::try_from(inner).is_ok_and(|id| rec.making.contains(&id));
            if !copying && old(&meta) {
                add(
                    &path,
                    &meta,
                    SweepKind::Temp,
                    "a copy that did not finish".into(),
                );
            }
        } else if name.ends_with(".tmp") && old(&meta) {
            add(
                &path,
                &meta,
                SweepKind::Temp,
                "left by work that did not finish".into(),
            );
        }
    }

    for (path, name, meta) in entries(&places.work.join("projects")) {
        match ProjectId::try_from(name.as_str()) {
            Ok(id) if !rec.projects.contains(&id) => {
                add(&path, &meta, SweepKind::Seed, "no project uses it".into());
            }
            Ok(_) if meta.is_dir() => {
                for (inner, iname, imeta) in entries(&path) {
                    let half = iname.starts_with(".seed-")
                        || iname.ends_with(".tmp")
                        || iname == "seed.new";
                    if half && old(&imeta) {
                        add(
                            &inner,
                            &imeta,
                            SweepKind::Temp,
                            "an unpack that did not finish".into(),
                        );
                    }
                }
            }
            Ok(_) => {}
            Err(_) if name.ends_with(".tmp") && old(&meta) => {
                add(
                    &path,
                    &meta,
                    SweepKind::Temp,
                    "left by work that did not finish".into(),
                );
            }
            Err(_) => {}
        }
    }

    if !rec.installing {
        for (path, _, meta) in entries(&places.root.join("tmp")) {
            add(&path, &meta, SweepKind::Temp, "left by an install".into());
        }
    }

    for sub in ["tasks", "baselines"] {
        for (path, name, meta) in entries(&places.data.join(sub)) {
            let gone = TaskId::try_from(name.as_str()).is_ok_and(|id| !rec.tasks.contains(&id));
            if gone {
                add(
                    &path,
                    &meta,
                    SweepKind::TaskFiles,
                    "its task is archived or gone".into(),
                );
            }
        }
    }

    for (path, name, meta) in entries(&places.home.join("logs")) {
        // The live log stays: deckd writes to it.
        let stale = now - mtime(&meta) >= LOG_DAYS * DAY;
        if meta.is_file() && name != "serve.log" && stale {
            add(
                &path,
                &meta,
                SweepKind::Log,
                format!("older than {LOG_DAYS} days"),
            );
        }
    }
    out
}

/// The entries of `dir` with UTF-8 names, by name, with their own
/// metadata (a link is not followed).
fn entries(dir: &Path) -> Vec<(PathBuf, String, Metadata)> {
    let Ok(list) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, String, Metadata)> = list
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let path = e.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            Some((path, name, meta))
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn mtime(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// The bytes of the files in `path`, without following links.
fn size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    let mut seen = 0usize;
    while let Some(p) = stack.pop() {
        seen += 1;
        if seen > MAX_WALK {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            if let Ok(list) = fs::read_dir(&p) {
                stack.extend(list.flatten().map(|e| e.path()));
            }
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    use super::*;

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn age(path: &Path, days: u64) {
        let t = SystemTime::now() - Duration::from_secs(days * 86_400);
        File::open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn the_scan_lists_leftovers_and_idle_workdirs_but_nothing_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("cyberspace");
        let w = |rel: &str| root.join(rel);
        put(&w("work/ws-1/a.txt"), "orphan"); // no workspace
        put(&w("work/ws-2/b.txt"), "idle!"); // a workspace, 8 days quiet
        age(&w("work/ws-2"), 8);
        put(&w("work/ws-3/c.txt"), "fresh"); // a workspace in use lately
        put(&w("work/ws-4/d.txt"), "pane"); // no workspace, but a pane in it
        put(&w("work/.ws-5.tmp/e.txt"), "half"); // a dead copy
        age(&w("work/.ws-5.tmp"), 1);
        put(&w("work/.ws-6.tmp/f.txt"), "copying"); // a copy under way
        age(&w("work/.ws-6.tmp"), 1);
        put(&w("work/.ws-8.tmp/g.txt"), "new"); // too new to tell
        put(&w("work/notes"), "not ours");
        put(&w("projects/pr-1/seed/x"), "kept");
        put(&w("projects/pr-1/.seed-abc/y"), "half unpack");
        age(&w("projects/pr-1/.seed-abc"), 1);
        put(&w("projects/pr-2/seed/z"), "no project");
        put(&w("tmp/install-bun.sh"), "#!/bin/sh");
        put(&w("tasks/T-1/step-1.log"), "live task");
        put(&w("tasks/T-2/step-1.log"), "archived");
        put(&w("baselines/T-2/f"), "b");
        put(&w("home/logs/serve.log"), "live");
        age(&w("home/logs/serve.log"), 40);
        put(&w("home/logs/serve.log.1"), "old");
        age(&w("home/logs/serve.log.1"), 40);
        put(&w("home/logs/recent.log"), "new");

        let rec = Records {
            workspaces: [2, 3].map(WorkspaceId::new).into(),
            projects: [ProjectId::new(1)].into(),
            tasks: [TaskId::new(1)].into(),
            making: [WorkspaceId::new(6)].into(),
            panes: vec![w("work/ws-4/sub")],
            installing: false,
        };
        let places = Places {
            root: &root,
            work: &root,
            data: &root,
            home: &root.join("home"),
        };
        let now = crate::paths::now();
        let list = scan(&places, &rec, now);
        let got: Vec<(&str, SweepKind)> = list.iter().map(|i| (i.path.as_str(), i.kind)).collect();
        assert_eq!(
            got,
            [
                ("work/.ws-5.tmp", SweepKind::Temp),
                ("work/ws-1", SweepKind::Workdir),
                ("work/ws-2", SweepKind::IdleWorkdir),
                ("projects/pr-1/.seed-abc", SweepKind::Temp),
                ("projects/pr-2", SweepKind::Seed),
                ("tmp/install-bun.sh", SweepKind::Temp),
                ("tasks/T-2", SweepKind::TaskFiles),
                ("baselines/T-2", SweepKind::TaskFiles),
                ("home/logs/serve.log.1", SweepKind::Log),
            ]
        );
        let idle = &list[2];
        assert!(idle.reason.starts_with("no pane for 8 days"), "{idle:?}");
        assert_eq!(list[1].bytes, 6, "the bytes of its files");

        // An install that runs keeps its download; in a week ws-3 is idle too.
        let rec = Records {
            installing: true,
            ..rec
        };
        let later = scan(&places, &rec, now + 8 * DAY);
        assert!(later.iter().all(|i| !i.path.starts_with("tmp/")));
        assert!(
            later
                .iter()
                .any(|i| i.path == "work/ws-3" && i.kind == SweepKind::IdleWorkdir)
        );
        assert!(later.iter().any(|i| i.path == "work/.ws-8.tmp"));
        assert!(
            later
                .iter()
                .all(|i| i.path != "work/ws-4" && i.path != "work/.ws-6.tmp")
        );

        // Nothing outside the root is listed.
        let elsewhere = fs::canonicalize(tmp.path()).unwrap().join("elsewhere");
        put(&elsewhere.join("work/ws-9/x"), "x");
        let outside = Places {
            work: &elsewhere,
            ..places
        };
        let list = scan(&outside, &Records::default(), now);
        assert!(list.iter().all(|i| !i.path.contains("ws-9")), "{list:?}");
    }
}
