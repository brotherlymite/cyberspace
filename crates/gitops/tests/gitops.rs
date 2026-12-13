//! Tests with throwaway repos in temporary folders. Test commits set their
//! own user name and address with `-c`, so no user config is needed.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers fail loudly on purpose"
)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use deck_gitops::{Git, GitError, NewWorktree, scan_repos};

/// Runs git for test setup, with hooks off, and returns its output.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8 output")
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git")
        .status
        .success()
}

/// A temporary folder by its real path (on macOS `/var` is a link).
fn temp_root() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = fs::canonicalize(temp.path()).expect("canonical temp dir");
    (temp, root)
}

/// A repo with one commit holding `a.txt`.
fn new_repo(path: &Path) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q"]);
    fs::write(path.join("a.txt"), "one\n").unwrap();
    git(path, &["add", "a.txt"]);
    git(path, &["commit", "-q", "-m", "first"]);
    fs::canonicalize(path).unwrap()
}

fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn task(title: &str) -> NewWorktree {
    NewWorktree {
        title: title.to_owned(),
        base: None,
        prefix: "cd/".to_owned(),
    }
}

#[test]
fn scan_finds_repos_within_depth_and_sorts_by_recency() {
    let (_temp, top) = temp_root();
    let root = top.join("scan");
    let a = new_repo(&root.join("a"));
    new_repo(&a.join("inner"));
    let b = new_repo(&root.join("x/b"));
    let c = new_repo(&root.join("x/y/c"));
    new_repo(&root.join(".hidden/d"));
    new_repo(&root.join("node_modules/e"));
    new_repo(&root.join("target/f"));
    // A link to a repo outside the root is never followed.
    new_repo(&top.join("outside/g"));
    symlink(top.join("outside"), root.join("link")).unwrap();
    let w = root.join("w");
    git(
        &a,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "w",
            "--",
            w.to_str().unwrap(),
        ],
    );
    git(
        &a,
        &[
            "remote",
            "add",
            "origin",
            "https://me:secret-token@example.com/a.git",
        ],
    );

    set_mtime(&a.join(".git/HEAD"), 1_000);
    set_mtime(&b.join(".git/HEAD"), 3_000);
    set_mtime(&a.join(".git/worktrees/w/HEAD"), 2_000);

    let repos = scan_repos(std::slice::from_ref(&root), 2);
    let paths: Vec<&Path> = repos.iter().map(|r| r.path.as_path()).collect();
    assert_eq!(paths, [b.as_path(), w.as_path(), a.as_path()]);
    assert_eq!(repos[0].modified, 3_000);
    assert_eq!(repos[1].modified, 2_000);
    assert_eq!(repos[2].modified, 1_000);

    let repo_a = &repos[2];
    assert_eq!(repo_a.name, "a");
    assert_eq!(repo_a.branch.as_deref(), Some("main"));
    assert_eq!(repo_a.origin.as_deref(), Some("https://example.com/a.git"));
    assert_eq!(repos[1].branch.as_deref(), Some("w"));
    assert_eq!(repos[0].origin, None);

    // One level deeper finds `c`; overlapping roots list each repo once.
    let deeper = scan_repos(&[root.clone(), root.join("x")], 3);
    let mut paths: Vec<PathBuf> = deeper.into_iter().map(|r| r.path).collect();
    paths.sort();
    let mut want = vec![a, b, c, w];
    want.sort();
    assert_eq!(paths, want);
}

#[test]
fn scan_reports_a_detached_head() {
    let (_temp, root) = temp_root();
    let a = new_repo(&root.join("a"));
    git(&a, &["checkout", "-q", "--detach"]);
    let repos = scan_repos(&[root], 1);
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].branch, None);
}

#[test]
fn repo_state_is_read() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    fs::create_dir(repo.join("sub")).unwrap();
    let git_repo = Git::open(&repo.join("sub")).unwrap();
    assert_eq!(git_repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(
        git_repo.head().unwrap(),
        git(&repo, &["rev-parse", "HEAD"]).trim()
    );

    fs::write(repo.join("a.txt"), "changed\n").unwrap();
    fs::write(repo.join("sub/n1.txt"), "1").unwrap();
    fs::write(repo.join("sub/n2.txt"), "2").unwrap();
    let status = git_repo.status_summary().unwrap();
    assert_eq!((status.changed, status.untracked), (1, 2));

    let worktrees = git_repo.worktrees().unwrap();
    assert_eq!(worktrees.len(), 1);
    assert_eq!(worktrees[0].path, repo);
    assert_eq!(worktrees[0].branch.as_deref(), Some("main"));

    git(&repo, &["checkout", "-q", "--detach"]);
    assert_eq!(git_repo.current_branch().unwrap(), None);

    assert!(matches!(Git::open(&root), Err(GitError::NotRepo { .. })));
}

#[test]
fn create_worktree_makes_a_sibling_folder_and_branch() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();

    let first = git_repo.create_worktree(&task("Fix the Login")).unwrap();
    assert_eq!(first.path, root.join("app-wt/fix-the-login"));
    assert_eq!(first.branch.as_deref(), Some("cd/fix-the-login"));
    assert_eq!(first.head, head);
    assert!(!first.locked);
    assert_eq!(
        fs::read_to_string(first.path.join("a.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(
        git(&first.path, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "cd/fix-the-login"
    );
    assert_eq!(mode(&root.join("app-wt")), 0o700);
    assert_eq!(mode(&first.path), 0o700);

    let second = git_repo.create_worktree(&task("Fix the Login")).unwrap();
    assert_eq!(second.path, root.join("app-wt/fix-the-login-2"));
    assert_eq!(second.branch.as_deref(), Some("cd/fix-the-login-2"));

    // A folder in the way, or a branch that exists, moves on to `-2`.
    fs::create_dir(root.join("app-wt/blocked")).unwrap();
    let blocked = git_repo.create_worktree(&task("Blocked")).unwrap();
    assert_eq!(blocked.path, root.join("app-wt/blocked-2"));
    git(&repo, &["branch", "cd/taken"]);
    let taken = git_repo.create_worktree(&task("Taken")).unwrap();
    assert_eq!(taken.branch.as_deref(), Some("cd/taken-2"));
    assert_eq!(taken.path, root.join("app-wt/taken-2"));

    // From another base.
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.join("b.txt"), "feature\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    git(&repo, &["commit", "-q", "-m", "feature"]);
    let feature = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&repo, &["checkout", "-q", "main"]);
    let from_feature = git_repo
        .create_worktree(&NewWorktree {
            base: Some("feature".to_owned()),
            ..task("Feature work")
        })
        .unwrap();
    assert_eq!(from_feature.head, feature);
    assert!(from_feature.path.join("b.txt").is_file());

    let listed: Vec<PathBuf> = git_repo
        .worktrees()
        .unwrap()
        .into_iter()
        .map(|w| w.path)
        .collect();
    assert_eq!(listed.len(), 6);
    assert_eq!(listed[0], repo);
    assert!(listed.contains(&second.path));
}

#[test]
fn bad_branch_and_base_are_refused() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    for prefix in ["-x", "a..b", "../x", "with space/", "x@{"] {
        let req = NewWorktree {
            prefix: prefix.to_owned(),
            ..task("Fix")
        };
        let err = git_repo.create_worktree(&req).unwrap_err();
        assert!(matches!(err, GitError::BadBranch(_)), "{prefix:?}: {err}");
    }
    for base in ["-x", "a..b", "../x", "no-such-branch", ""] {
        let req = NewWorktree {
            base: Some(base.to_owned()),
            ..task("Fix")
        };
        let err = git_repo.create_worktree(&req).unwrap_err();
        assert!(matches!(err, GitError::BadBase(_)), "{base:?}: {err}");
    }
    assert!(!root.join("app-wt").exists());
    assert_eq!(git(&repo, &["branch", "--list", "cd/*"]), "");
}

#[test]
fn a_repo_with_no_commits_reads_but_refuses_a_new_worktree() {
    let (_temp, root) = temp_root();
    let repo = root.join("fresh");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("staged.txt"), "s\n").unwrap();
    fs::write(repo.join("new.txt"), "n\n").unwrap();
    git(&repo, &["add", "staged.txt"]);
    let git_repo = Git::open(&repo).unwrap();

    assert_eq!(git_repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(git_repo.head_commit().unwrap(), None);
    assert_eq!(git_repo.find_commit("refs/heads/main").unwrap(), None);
    assert!(matches!(
        git_repo.find_commit("-x"),
        Err(GitError::BadBase(_))
    ));
    let status = git_repo.status_summary().unwrap();
    assert_eq!((status.changed, status.untracked), (1, 1));
    let worktrees = git_repo.worktrees().unwrap();
    assert_eq!(worktrees.len(), 1);
    assert_eq!(worktrees[0].branch.as_deref(), Some("main"));

    // A new branch needs a commit to start from, so nothing is made.
    for base in [None, Some("main"), Some("HEAD"), Some("refs/heads/main")] {
        let req = NewWorktree {
            base: base.map(str::to_owned),
            ..task("Fix")
        };
        let err = git_repo.create_worktree(&req).unwrap_err();
        assert!(matches!(err, GitError::NoCommits), "{base:?}: {err}");
    }
    let err = git_repo
        .create_worktree(&NewWorktree {
            base: Some("other".to_owned()),
            ..task("Fix")
        })
        .unwrap_err();
    assert!(matches!(err, GitError::BadBase(_)), "{err}");
    assert!(!root.join("fresh-wt").exists());
    assert_eq!(git(&repo, &["branch", "--list"]), "");

    // A snapshot still keeps the work, and the branch gets no commit.
    let snap = git_repo
        .snapshot(&repo, "ws-1")
        .unwrap()
        .expect("a snapshot");
    let show = |path: &str| git(&repo, &["show", &format!("{snap}:{path}")]);
    assert_eq!(show("staged.txt"), "s\n");
    assert_eq!(show("new.txt"), "n\n");
    assert_eq!(git_repo.find_commit("refs/heads/main").unwrap(), None);
}

#[test]
fn commit_resolves_branches_tags_and_ids() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&repo, &["tag", "v1"]);
    git(&repo, &["checkout", "-q", "-b", "other"]);
    fs::write(repo.join("b.txt"), "two\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    git(&repo, &["commit", "-q", "-m", "second"]);
    assert_eq!(git_repo.commit("main").unwrap(), head);
    assert_eq!(git_repo.commit("v1").unwrap(), head);
    assert_eq!(git_repo.commit(&head).unwrap(), head);
    assert_ne!(git_repo.commit("other").unwrap(), head);
    for bad in ["-x", "", "no-such-branch"] {
        let err = git_repo.commit(bad).unwrap_err();
        assert!(matches!(err, GitError::BadBase(_)), "{bad:?}: {err}");
    }
}

#[test]
fn excludes_file_reads_core_excludes_file() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let file = root.join("my-excludes");
    git(
        &repo,
        &["config", "core.excludesFile", file.to_str().unwrap()],
    );
    assert_eq!(
        Git::open(&repo).unwrap().excludes_file().unwrap(),
        Some(file)
    );
    // A relative setting is read from the top of the work tree.
    git(&repo, &["config", "core.excludesFile", "rel/ignore"]);
    assert_eq!(
        Git::open(&repo).unwrap().excludes_file().unwrap(),
        Some(repo.join("rel/ignore"))
    );
}

#[test]
fn remove_worktree_only_when_clean() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    let wt = git_repo.create_worktree(&task("Cleanup")).unwrap();

    fs::write(wt.path.join("a.txt"), "edited\n").unwrap();
    match git_repo.remove_worktree(&wt.path) {
        Err(GitError::Dirty {
            changed: 1,
            untracked: 0,
            ..
        }) => {}
        other => panic!("changed file: {other:?}"),
    }
    git(&wt.path, &["checkout", "--", "a.txt"]);

    fs::write(wt.path.join("new.txt"), "new\n").unwrap();
    match git_repo.remove_worktree(&wt.path) {
        Err(GitError::Dirty {
            changed: 0,
            untracked: 1,
            ..
        }) => {}
        other => panic!("untracked file: {other:?}"),
    }
    assert!(wt.path.join("new.txt").is_file());
    fs::remove_file(wt.path.join("new.txt")).unwrap();

    // An ignored file (a local database, a .env) would go with the folder.
    fs::write(repo.join(".git/info/exclude"), "local.db\n").unwrap();
    fs::write(wt.path.join("local.db"), "rows\n").unwrap();
    match git_repo.remove_worktree(&wt.path) {
        Err(GitError::Dirty {
            changed: 0,
            untracked: 0,
            ignored: 1,
            ..
        }) => {}
        other => panic!("ignored file: {other:?}"),
    }
    fs::remove_file(wt.path.join("local.db")).unwrap();

    // The repo and its listed worktree are places; a folder inside is not.
    assert_eq!(
        git_repo.place(&repo).unwrap(),
        fs::canonicalize(&repo).unwrap()
    );
    assert!(git_repo.place(&wt.path).is_ok());
    fs::create_dir(repo.join("sub")).unwrap();
    assert!(git_repo.place(&repo.join("sub")).is_err());
    assert!(git_repo.place(&root).is_err());

    assert!(matches!(
        git_repo.remove_worktree(&repo),
        Err(GitError::NotWorktree(_))
    ));

    git_repo.remove_worktree(&wt.path).unwrap();
    assert!(!wt.path.exists());
    assert_eq!(git_repo.worktrees().unwrap().len(), 1);
    // The branch stays.
    assert!(git_ok(
        &repo,
        &["rev-parse", "--verify", "--quiet", "refs/heads/cd/cleanup"]
    ));
}

#[test]
fn snapshot_records_changes_and_leaves_the_repo_alone() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
    fs::write(repo.join("b.txt"), "b\n").unwrap();
    git(&repo, &["add", ".gitignore", "b.txt"]);
    git(&repo, &["commit", "-q", "-m", "second"]);

    fs::write(repo.join("b.txt"), "b staged\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    fs::write(repo.join("a.txt"), "one changed\n").unwrap();
    fs::write(repo.join("new.txt"), "brand new\n").unwrap();
    fs::write(repo.join("debug.log"), "ignored\n").unwrap();

    let status_args = [
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
    ];
    let status_before = git(&repo, &status_args);
    let index_before = fs::read(repo.join(".git/index")).unwrap();
    let head_before = git(&repo, &["rev-parse", "HEAD"]);
    let refs_before = git(
        &repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    );

    let git_repo = Git::open(&repo).unwrap();
    let snap = git_repo
        .snapshot(&repo, "ws-1")
        .unwrap()
        .expect("a snapshot");
    assert!(snap.starts_with("refs/cyberspace/snap/ws-1/"), "{snap}");

    assert_eq!(git(&repo, &status_args), status_before);
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index_before);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        git(
            &repo,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads"
            ]
        ),
        refs_before
    );
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one changed\n"
    );

    let show = |path: &str| git(&repo, &["show", &format!("{snap}:{path}")]);
    assert_eq!(show("a.txt"), "one changed\n");
    assert_eq!(show("b.txt"), "b staged\n");
    assert_eq!(show("new.txt"), "brand new\n");
    assert!(!git_ok(
        &repo,
        &["cat-file", "-e", &format!("{snap}:debug.log")]
    ));
    assert_eq!(git(&repo, &["rev-parse", &format!("{snap}^")]), head_before);
    assert_eq!(
        git(
            &repo,
            &["log", "-1", "--format=%an <%ae>|%cn <%ce>|%s", &snap]
        )
        .trim(),
        "Cyberspace <cyberspace@localhost>|Cyberspace <cyberspace@localhost>|cyberspace snapshot ws-1"
    );
}

#[test]
fn snapshot_of_a_linked_worktree_lands_in_the_repo() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    let wt = git_repo.create_worktree(&task("Agent work")).unwrap();
    fs::write(wt.path.join("agent.txt"), "from the agent\n").unwrap();

    let snap = git_repo
        .snapshot(&wt.path, "agent-work")
        .unwrap()
        .expect("a snapshot");
    assert_eq!(
        git(&repo, &["show", &format!("{snap}:agent.txt")]),
        "from the agent\n"
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{snap}^")]).trim(),
        wt.head
    );
    assert!(wt.path.join("agent.txt").is_file());
    assert_eq!(git(&wt.path, &["status", "--porcelain"]), "?? agent.txt\n");
}

#[test]
fn snapshot_of_a_clean_tree_is_none() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    assert_eq!(git_repo.snapshot(&repo, "ws").unwrap(), None);
    assert_eq!(git(&repo, &["for-each-ref", "refs/cyberspace"]), "");
}

#[test]
fn snapshot_refuses_bad_input() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let other = new_repo(&root.join("other"));
    fs::write(other.join("x.txt"), "x").unwrap();
    let git_repo = Git::open(&repo).unwrap();
    for workspace in ["../x", "-rf", "Ws", "a/b", ""] {
        assert!(
            matches!(git_repo.snapshot(&repo, workspace), Err(GitError::Id(_))),
            "{workspace:?}"
        );
    }
    assert!(matches!(
        git_repo.snapshot(&other, "ws"),
        Err(GitError::NotWorktree(_))
    ));
    assert_eq!(git(&other, &["for-each-ref", "refs/cyberspace"]), "");
}

#[test]
fn prune_removes_old_snapshots_only() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let git_repo = Git::open(&repo).unwrap();
    fs::write(repo.join("a.txt"), "changed\n").unwrap();
    let fresh = git_repo.snapshot(&repo, "ws").unwrap().expect("a snapshot");
    let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    for name in [
        "refs/cyberspace/snap/ws/1000",
        "refs/cyberspace/snap/old/2000",
        "refs/cyberspace/snap/ws/not-a-time",
    ] {
        git(&repo, &["update-ref", name, &head]);
    }

    let week = 7 * 24 * 3600;
    assert_eq!(git_repo.prune_snapshots(week).unwrap(), 2);
    let left = git(
        &repo,
        &["for-each-ref", "--format=%(refname)", "refs/cyberspace"],
    );
    let mut left: Vec<&str> = left.lines().collect();
    left.sort_unstable();
    assert_eq!(left, [fresh.as_str(), "refs/cyberspace/snap/ws/not-a-time"]);
    assert_eq!(git_repo.prune_snapshots(week).unwrap(), 0);
}

#[test]
fn repo_hooks_do_not_run_during_create_worktree() {
    let (_temp, root) = temp_root();
    let repo = new_repo(&root.join("app"));
    let marker = root.join("hook-ran");
    let hook = repo.join(".git/hooks/post-checkout");
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    // Control: plain git with the repo's hooks runs this hook.
    let hooks_dir = format!("core.hooksPath={}", repo.join(".git/hooks").display());
    git(
        &repo,
        &["-c", &hooks_dir, "checkout", "-q", "-b", "control"],
    );
    assert!(marker.exists(), "the control checkout should run the hook");
    fs::remove_file(&marker).unwrap();
    git(&repo, &["checkout", "-q", "main"]);

    let wt = Git::open(&repo)
        .unwrap()
        .create_worktree(&task("Hooked"))
        .unwrap();
    assert!(wt.path.join("a.txt").is_file());
    assert!(!marker.exists(), "create_worktree ran a repo hook");
}
