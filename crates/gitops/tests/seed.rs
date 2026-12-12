//! The project seed (SPEC 10.2) from a throwaway repo, unpacked again the
//! way the host does it.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers fail loudly on purpose"
)]

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use deck_gitops::{Git, GitError};
use deck_sync::{PolicyOptions, SeedLimits, SyncError, build_policy, unpack_seed};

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

/// A repo in a temporary folder with `files` committed.
fn repo_with(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let repo = fs::canonicalize(temp.path()).unwrap().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    for (path, body) in files {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    (temp, repo)
}

fn commit_all(repo: &Path) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "seed"]);
}

#[test]
fn seed_round_trip_keeps_only_what_syncs() {
    let long = format!("deep/{}/file.txt", "n".repeat(120));
    let (temp, repo) = repo_with(&[
        ("src/main.rs", "fn main() {}\n"),
        ("src/lib/util.rs", "pub fn f() {}\n"),
        ("README.md", "hello\n"),
        (".gitignore", "dist/\n"),
        (".env", "TOKEN=laptop-only\n"),
        (".env.example", "TOKEN=\n"),
        ("config/id_rsa", "-----BEGIN OPENSSH PRIVATE KEY-----\n"),
        ("node_modules/pkg/index.js", "x\n"),
        ("run.sh", "#!/bin/sh\n"),
        (&long, "deep\n"),
    ]);
    fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(repo.join("docs")).unwrap();
    symlink("../README.md", repo.join("docs/readme")).unwrap();
    symlink("../../outside.txt", repo.join("escape")).unwrap();
    symlink("/etc/passwd", repo.join("absolute")).unwrap();
    commit_all(&repo);
    // Uncommitted work is not part of the seed.
    fs::write(repo.join("README.md"), "changed\n").unwrap();
    fs::write(repo.join("new.txt"), "new\n").unwrap();

    let policy = build_policy(&repo, &PolicyOptions::default()).unwrap();
    let mut tar = Vec::new();
    let summary = Git::open(&repo)
        .unwrap()
        .seed_archive("main", |path, dir| !policy.is_ignored(path, dir), &mut tar)
        .unwrap();
    assert_eq!(summary.commit, git(&repo, &["rev-parse", "HEAD"]).trim());

    // Plain modes, no owners.
    let mut archive = tar::Archive::new(&tar[..]);
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let header = entry.header();
        assert_eq!(header.username_bytes(), Some(&b""[..]));
        assert_eq!(header.groupname_bytes(), Some(&b""[..]));
        assert_eq!((header.uid().unwrap(), header.gid().unwrap()), (0, 0));
        let mode = header.mode().unwrap();
        assert!([0o644, 0o755, 0o777].contains(&mode), "mode {mode:o}");
    }

    fs::create_dir(temp.path().join("host")).unwrap();
    let dest = temp.path().join("host/seed");
    let count = unpack_seed(&tar[..], &dest, &SeedLimits::default()).unwrap();
    assert_eq!((count.files, count.bytes), (summary.files, summary.bytes));

    let read = |p: &str| fs::read_to_string(dest.join(p)).unwrap();
    assert_eq!(read("src/main.rs"), "fn main() {}\n");
    assert_eq!(read("src/lib/util.rs"), "pub fn f() {}\n");
    assert_eq!(read("README.md"), "hello\n");
    assert_eq!(read(".env.example"), "TOKEN=\n");
    assert_eq!(read(&long), "deep\n");
    assert_eq!(read("docs/readme"), "hello\n");
    assert_eq!(
        fs::read_link(dest.join("docs/readme")).unwrap(),
        Path::new("../README.md")
    );
    for gone in [
        ".env",
        "config/id_rsa",
        "node_modules",
        "escape",
        "absolute",
        "new.txt",
    ] {
        assert!(
            fs::symlink_metadata(dest.join(gone)).is_err(),
            "{gone} must stay out of the seed"
        );
    }
    let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("run.sh") & 0o111, 0o111);
    assert_eq!(mode("README.md") & 0o111, 0);
    // README, main.rs, util.rs, .gitignore, .env.example, run.sh, the long
    // file, and the one link that stays inside.
    assert_eq!(summary.files, 8);
}

#[test]
fn seed_refuses_a_bad_rev() {
    let (_temp, repo) = repo_with(&[("a.txt", "one\n")]);
    commit_all(&repo);
    let git = Git::open(&repo).unwrap();
    for rev in ["--output=/tmp/seed-escape.tar", "no-such-branch", ""] {
        let err = git.seed_archive(rev, |_, _| true, io::sink()).unwrap_err();
        assert!(matches!(err, GitError::BadBase(_)), "{rev:?}: {err}");
    }
    assert!(!Path::new("/tmp/seed-escape.tar").exists());
}

/// A writer that fails after `left` bytes.
struct Full {
    left: usize,
}

impl Write for Full {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(io::Error::other("disk full"));
        }
        let n = buf.len().min(self.left);
        self.left -= n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failed_write_stops_git_and_says_why() {
    // Big enough that git is still writing when the writer gives up.
    let big = "x".repeat(4 << 20);
    let (_temp, repo) = repo_with(&[("big.txt", &big), ("small.txt", "s\n")]);
    commit_all(&repo);
    let err = Git::open(&repo)
        .unwrap()
        .seed_archive("HEAD", |_, _| true, Full { left: 4096 })
        .unwrap_err();
    assert!(matches!(err, GitError::Seed(SyncError::Tar(_))), "{err}");
}
