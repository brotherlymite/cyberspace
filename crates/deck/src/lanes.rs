//! Repo lanes (SPEC 10.7, point 5): which queued tasks may start next to
//! the runs that already go.

use deck_proto::{TaskId, TaskInfo};

/// The lane of a task: its repo, else its workspace folder.
pub fn repo_key(task: &TaskInfo) -> Option<&str> {
    task.repo
        .as_deref()
        .or(task.workspace.as_ref().map(|w| w.folder.as_str()))
        .map(|k| k.trim_end_matches('/'))
}

/// The literal part of a scope before its first glob character. A scope
/// with no glob is a path: it covers itself and what is inside, so it
/// ends with `/` for the comparison.
fn prefix(scope: &str) -> String {
    let s = scope.trim().trim_start_matches("./");
    match s.find(['*', '?', '[', '{']) {
        Some(i) => s[..i].to_owned(),
        None => {
            let mut p = s.trim_end_matches('/').to_owned();
            p.push('/');
            p
        }
    }
}

/// Two scopes overlap when either is empty (the whole repo), or when the
/// literal prefix of one starts with the prefix of the other.
pub fn scopes_overlap(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let pb: Vec<String> = b.iter().map(|s| prefix(s)).collect();
    a.iter().map(|s| prefix(s)).any(|pa| {
        pb.iter()
            .any(|pb| pa.starts_with(pb.as_str()) || pb.starts_with(pa.as_str()))
    })
}

/// Why `task` may not start next to `running`, or None when its lane is free.
pub fn lane_conflict<'a>(
    task: &TaskInfo,
    running: impl IntoIterator<Item = &'a TaskInfo>,
) -> Option<String> {
    let key = repo_key(task)?;
    running
        .into_iter()
        .filter(|r| r.id != task.id && repo_key(r) == Some(key))
        .find(|r| scopes_overlap(&task.scope, &r.scope))
        .map(|r| {
            if task.scope.is_empty() || r.scope.is_empty() {
                format!(
                    "{} runs on the same repo and one of them has no scope",
                    r.id
                )
            } else {
                format!("{} runs on the same repo with an overlapping scope", r.id)
            }
        })
}

/// The queued tasks to start now, in queue order. `running` are the runs
/// that go (any start); `queue_runs` how many of them the queue started.
/// A task whose lane is busy, or whose folder `folder_busy` reports,
/// waits; a later task on another lane may start before it.
pub fn pick<'a>(
    queue: &[&'a TaskInfo],
    running: &[&'a TaskInfo],
    queue_runs: usize,
    concurrency: usize,
    folder_busy: impl Fn(&TaskInfo) -> bool,
) -> Vec<TaskId> {
    let mut started: Vec<&TaskInfo> = Vec::new();
    for task in queue {
        if queue_runs + started.len() >= concurrency {
            break;
        }
        let busy = lane_conflict(task, running.iter().chain(&started).copied()).is_some();
        if !busy && !folder_busy(task) {
            started.push(task);
        }
    }
    started.into_iter().map(|t| t.id.clone()).collect()
}

#[cfg(test)]
mod tests {
    use deck_proto::{Actor, Priority, TaskStatus, TaskWorkspace};

    use super::*;

    fn task(n: u64, repo: &str, scope: &[&str]) -> TaskInfo {
        TaskInfo {
            id: TaskId::new(n),
            title: format!("t{n}"),
            spec: String::new(),
            status: TaskStatus::Ready,
            priority: Priority::Normal,
            labels: vec![],
            repo: Some(repo.into()),
            workspace: Some(TaskWorkspace {
                folder: format!("/w/{n}"),
                laptop_folder: None,
                branch: None,
            }),
            scope: scope.iter().map(|s| s.to_string()).collect(),
            steps: vec![],
            blocked: None,
            created_by: Actor::You,
            created: 0,
            updated: 0,
            started: None,
            done: None,
            queued: None,
        }
    }

    #[test]
    fn same_repo_without_scope_is_exclusive() {
        let running = task(1, "/r/api", &[]);
        let next = task(2, "/r/api/", &["src/web/**"]);
        let why = lane_conflict(&next, [&running]).unwrap();
        assert!(why.contains("T-1") && why.contains("no scope"), "{why}");
        assert!(lane_conflict(&task(3, "/r/web", &[]), [&running]).is_none());
        // Two queued tasks with no scope on one repo: only the first starts.
        let (a, b) = (task(4, "/r/x", &[]), task(5, "/r/x", &[]));
        assert_eq!(pick(&[&a, &b], &[], 0, 5, |_| false), vec![a.id.clone()]);
    }

    #[test]
    fn disjoint_scopes_run_together() {
        let a = task(1, "/r/api", &["src/api/**", "docs/api.md"]);
        let b = task(2, "/r/api", &["src/web/*.ts", "docs/web.md"]);
        assert!(lane_conflict(&b, [&a]).is_none());
        assert_eq!(
            pick(&[&a, &b], &[], 0, 2, |_| false),
            vec![a.id.clone(), b.id.clone()]
        );
        // A path covers what is inside it, but not a sibling with a longer name.
        assert!(!scopes_overlap(
            &["src/api".into()],
            &["src/api-v2/**".into()]
        ));
    }

    #[test]
    fn overlapping_scopes_wait() {
        let a = task(1, "/r/api", &["src/**"]);
        let b = task(2, "/r/api", &["src/api/x.rs"]);
        let why = lane_conflict(&b, [&a]).unwrap();
        assert!(why.contains("overlapping scope"), "{why}");
        assert!(scopes_overlap(
            &["src/api".into()],
            &["src/api/mod.rs".into()]
        ));
        assert!(scopes_overlap(&["src/a*".into()], &["src/api/**".into()]));
        assert!(scopes_overlap(&["**/*.rs".into()], &["docs/x.md".into()]));
        // b waits for a, and a later task on another repo goes first.
        let c = task(3, "/r/web", &[]);
        assert_eq!(pick(&[&b, &c], &[&a], 0, 3, |_| false), vec![c.id.clone()]);
    }

    #[test]
    fn concurrency_and_busy_folders_hold_tasks_back() {
        let a = task(1, "/r/a", &[]);
        let b = task(2, "/r/b", &[]);
        assert_eq!(pick(&[&a, &b], &[], 1, 1, |_| false), Vec::<TaskId>::new());
        assert_eq!(pick(&[&a, &b], &[], 0, 1, |_| false), vec![a.id.clone()]);
        assert_eq!(
            pick(&[&a, &b], &[], 0, 2, |t| t.id == a.id),
            vec![b.id.clone()],
            "a folder another pane writes in"
        );
    }
}
