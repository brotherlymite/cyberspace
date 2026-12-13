//! One repo: its branch, status and worktrees (SPEC 10.3).

use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::GitError;
use crate::names::{holder, slugify};
use crate::run::GitCmd;

/// Most `-N` suffixes tried for a free worktree name.
const MAX_TRIES: usize = 1000;

/// Longest base revision accepted.
const MAX_REV: usize = 256;

/// Uncommitted files in a work tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StatusSummary {
    /// Tracked files that differ from `HEAD` (staged or not), and conflicts.
    pub changed: usize,
    /// Files git does not track and does not ignore.
    pub untracked: usize,
}

/// One work tree of a repo, as `git worktree list` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    /// The checked-out branch; `None` when detached.
    pub branch: Option<String>,
    /// The commit id of its `HEAD`.
    pub head: String,
    pub locked: bool,
}

/// What [`Git::create_worktree`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorktree {
    /// The task title; its slug names the branch and the folder.
    pub title: String,
    /// The commit, branch or tag to start from; `None` means `HEAD`.
    pub base: Option<String>,
    /// Put before the slug in the branch name, like `cd/`.
    pub prefix: String,
}

/// A git repo on the laptop, opened at one of its work trees.
#[derive(Debug, Clone)]
pub struct Git {
    /// The top folder of the work tree it was opened at.
    pub(crate) root: PathBuf,
    /// The git folder shared by all work trees of the repo.
    pub(crate) common: PathBuf,
}

/// A `git worktree list` entry, bare ones included.
#[derive(Debug, Default)]
struct Entry {
    path: PathBuf,
    head: String,
    branch: Option<String>,
    locked: bool,
    bare: bool,
}

impl Git {
    /// Opens the repo whose work tree holds `repo`.
    pub fn open(repo: &Path) -> Result<Git, GitError> {
        let (root, common) = locate(repo).map_err(|e| match e {
            GitError::Failed { detail, .. } => GitError::NotRepo {
                path: repo.to_owned(),
                detail,
            },
            e => e,
        })?;
        Ok(Git { root, common })
    }

    /// The checked-out branch, or `None` when `HEAD` is detached.
    pub fn current_branch(&self) -> Result<Option<String>, GitError> {
        symbolic_head(&self.root)
    }

    /// The commit id of `HEAD`.
    pub fn head(&self) -> Result<String, GitError> {
        self.head_commit()?.ok_or(GitError::NoCommits)
    }

    /// The commit id of `HEAD`, or `None` when the branch checked out has
    /// no commits yet.
    pub fn head_commit(&self) -> Result<Option<String>, GitError> {
        commit_of(&self.root, "HEAD")
    }

    /// The commit id that `rev` (a branch, tag or commit) names.
    pub fn commit(&self, rev: &str) -> Result<String, GitError> {
        self.base_commit(Some(rev))
    }

    /// The commit id that `rev` names, or `None` when it names none: a
    /// branch with no commits yet, or a name the repo does not have. A
    /// `rev` that could be read as an option or holds control characters
    /// is refused.
    pub fn find_commit(&self, rev: &str) -> Result<Option<String>, GitError> {
        check_rev(rev)?;
        commit_of(&self.root, rev)
    }

    /// Your global excludes file: `core.excludesFile` when it is set, else
    /// git's default `$XDG_CONFIG_HOME/git/ignore` (or
    /// `~/.config/git/ignore`) when that file exists. `None` when there is
    /// none.
    pub fn excludes_file(&self) -> Result<Option<PathBuf>, GitError> {
        let out = GitCmd::new(&self.root, "config")
            .args(["--path", "--get", "core.excludesFile"])
            .output()?;
        match out.status.code() {
            // git reads a relative path from the folder it runs in.
            Some(0) => crate::run::first_line(&out.stdout)
                .map(|line| Some(self.root.join(line)))
                .ok_or(GitError::Output("config")),
            Some(1) => Ok(default_excludes(
                env::var_os("XDG_CONFIG_HOME"),
                env::var_os("HOME"),
            )),
            _ => Err(out.failure("config")),
        }
    }

    /// Counts uncommitted files in the work tree, untracked ones one by one.
    pub fn status_summary(&self) -> Result<StatusSummary, GitError> {
        Ok(parse_status(&status(&self.root)?))
    }

    /// All work trees of the repo, the main one first. A bare main repo is
    /// left out.
    pub fn worktrees(&self) -> Result<Vec<WorktreeInfo>, GitError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|e| !e.bare)
            .map(|e| WorktreeInfo {
                path: e.path,
                branch: e.branch,
                head: e.head,
                locked: e.locked,
            })
            .collect())
    }

    /// Makes a worktree at `<parent>/<repo>-wt/<slug>` on a new branch
    /// `<prefix><slug>`, from `base` or `HEAD`. When the branch or the
    /// folder exists, it tries `<slug>-2`, `<slug>-3` and so on. Hooks do
    /// not run. A base with no commits (as in a repo with none yet) is
    /// refused: a new branch needs a commit to start from.
    pub fn create_worktree(&self, req: &NewWorktree) -> Result<WorktreeInfo, GitError> {
        let slug = slugify(&req.title);
        self.check_branch(&format!("{}{slug}", req.prefix))?;
        let head = self.base_commit(req.base.as_deref())?;
        let list = self.list()?;
        let main = list
            .first()
            .map_or(self.root.as_path(), |e| e.path.as_path());
        let holder = holder(main);
        if [main, self.root.as_path(), self.common.as_path()]
            .iter()
            .any(|inside| holder.starts_with(inside))
        {
            return Err(GitError::InsideRepo(holder));
        }
        make_holder(&holder)?;
        let branches = self.branch_refs()?;
        let taken: HashSet<&Path> = list.iter().map(|e| e.path.as_path()).collect();
        for n in 1..=MAX_TRIES {
            let name = if n == 1 {
                slug.clone()
            } else {
                format!("{slug}-{n}")
            };
            let branch = format!("{}{name}", req.prefix);
            let path = holder.join(&name);
            if branches.contains(&format!("refs/heads/{branch}"))
                || taken.contains(path.as_path())
                || fs::symlink_metadata(&path).is_ok()
            {
                continue;
            }
            if n > 1 {
                self.check_branch(&branch)?;
            }
            // Making the folder first claims the name; git fills an empty folder.
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(GitError::Io {
                        what: "make folder",
                        path,
                        source,
                    });
                }
            }
            let added = GitCmd::new(&self.root, "worktree")
                .args(["add", "--quiet", "-b", &branch, "--"])
                .arg(&path)
                .arg(&head)
                .run();
            if let Err(e) = added {
                // Only removes the folder when it is still empty.
                let _ = fs::remove_dir(&path);
                return Err(e);
            }
            return Ok(WorktreeInfo {
                path,
                branch: Some(branch),
                head,
                locked: false,
            });
        }
        Err(GitError::NoFreeName(slug))
    }

    /// Removes a linked worktree, only when it has no changes, no untracked
    /// files and no ignored files (a `.env` or a local database would go
    /// with it). Never forces. The branch stays. Then prunes stale worktree
    /// records.
    pub fn remove_worktree(&self, path: &Path) -> Result<(), GitError> {
        let target = self.linked(path)?;
        let out = GitCmd::new(&target, "status")
            .args([
                "--porcelain=v2",
                "-z",
                "--untracked-files=all",
                "--ignored=matching",
            ])
            .run()?;
        if !out.is_empty() {
            let StatusSummary { changed, untracked } = parse_status(&out);
            return Err(GitError::Dirty {
                path: target,
                changed,
                untracked,
                ignored: count_ignored(&out),
            });
        }
        GitCmd::new(&self.root, "worktree")
            .args(["remove", "--"])
            .arg(&target)
            .run()?;
        GitCmd::new(&self.root, "worktree").arg("prune").run()?;
        Ok(())
    }

    /// `path` without links, when it is a linked worktree of this repo.
    fn linked(&self, path: &Path) -> Result<PathBuf, GitError> {
        let not_ours = || GitError::NotWorktree(path.to_owned());
        let target = fs::canonicalize(path).map_err(|_| not_ours())?;
        let linked = self
            .list()?
            .iter()
            .skip(1)
            .any(|e| e.path == target || fs::canonicalize(&e.path).is_ok_and(|p| p == target));
        if linked { Ok(target) } else { Err(not_ours()) }
    }

    /// `path` without links, when it is the top folder of this repo's main
    /// work tree or of a worktree git lists for it. Nothing else: not a
    /// folder inside one, and not a bare repo.
    pub fn place(&self, path: &Path) -> Result<PathBuf, GitError> {
        let not_ours = || GitError::NotWorktree(path.to_owned());
        let target = fs::canonicalize(path).map_err(|_| not_ours())?;
        let listed = self
            .worktrees()?
            .iter()
            .any(|w| w.path == target || fs::canonicalize(&w.path).is_ok_and(|p| p == target));
        if listed { Ok(target) } else { Err(not_ours()) }
    }

    /// The top folder of `path`'s work tree, when it belongs to this repo.
    pub(crate) fn member(&self, path: &Path) -> Result<PathBuf, GitError> {
        let not_ours = || GitError::NotWorktree(path.to_owned());
        let (top, common) = locate(path).map_err(|e| match e {
            GitError::Failed { .. } => not_ours(),
            e => e,
        })?;
        if common == self.common {
            Ok(top)
        } else {
            Err(not_ours())
        }
    }

    fn list(&self) -> Result<Vec<Entry>, GitError> {
        let out = GitCmd::new(&self.root, "worktree")
            .args(["list", "--porcelain", "-z"])
            .run()?;
        Ok(parse_worktrees(&out))
    }

    fn branch_refs(&self) -> Result<HashSet<String>, GitError> {
        let out = GitCmd::new(&self.root, "for-each-ref")
            .args(["--format=%(refname)", "--", "refs/heads/"])
            .run()?;
        let text = String::from_utf8(out).map_err(|_| GitError::Output("for-each-ref"))?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// Refuses a branch name git would refuse, one that starts with `-`,
    /// and one git would expand (like `@{-1}`).
    fn check_branch(&self, name: &str) -> Result<(), GitError> {
        let bad = || GitError::BadBranch(name.to_owned());
        if name.is_empty() || name.starts_with('-') || name.chars().any(char::is_control) {
            return Err(bad());
        }
        // `check-ref-format` takes no `--`; the name cannot start with `-` here.
        let out = GitCmd::new(&self.root, "check-ref-format")
            .args(["--branch", name])
            .output()?;
        if out.status.success() && out.stdout.strip_suffix(b"\n") == Some(name.as_bytes()) {
            Ok(())
        } else {
            Err(bad())
        }
    }

    /// The commit id a base names; `None` means `HEAD`. `HEAD` or the
    /// branch checked out with no commits yet is [`GitError::NoCommits`],
    /// which says more than a bad name.
    pub(crate) fn base_commit(&self, base: Option<&str>) -> Result<String, GitError> {
        let Some(rev) = base else {
            return self.head();
        };
        if let Some(commit) = self.find_commit(rev)? {
            return Ok(commit);
        }
        let unborn = rev == "HEAD"
            || self.current_branch()?.is_some_and(|branch| {
                rev == branch || rev.strip_prefix("refs/heads/") == Some(branch.as_str())
            });
        Err(if unborn {
            GitError::NoCommits
        } else {
            GitError::BadBase(rev.to_owned())
        })
    }
}

/// Refuses a revision that is empty, too long, could be read as an option,
/// or holds control characters.
fn check_rev(rev: &str) -> Result<(), GitError> {
    if rev.is_empty()
        || rev.len() > MAX_REV
        || rev.starts_with('-')
        || rev.chars().any(char::is_control)
    {
        return Err(GitError::BadBase(rev.to_owned()));
    }
    Ok(())
}

/// The top folder and the shared git folder of the work tree at `path`.
fn locate(path: &Path) -> Result<(PathBuf, PathBuf), GitError> {
    let out = GitCmd::new(path, "rev-parse")
        .args([
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .run()?;
    let mut lines = out.split(|b| *b == b'\n').filter(|l| !l.is_empty());
    match (lines.next(), lines.next()) {
        (Some(top), Some(common)) => Ok((path_of(top), path_of(common))),
        _ => Err(GitError::Output("rev-parse")),
    }
}

/// git's default excludes file, when it exists: `<XDG_CONFIG_HOME>/git/ignore`,
/// or `<HOME>/.config/git/ignore` when `XDG_CONFIG_HOME` is not set.
fn default_excludes(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: OsString| Some(PathBuf::from(v)).filter(|p| p.is_absolute());
    let base = match xdg.and_then(absolute) {
        Some(xdg) => xdg,
        None => home.and_then(absolute)?.join(".config"),
    };
    let file = base.join("git").join("ignore");
    file.is_file().then_some(file)
}

/// The branch `HEAD` points to in the work tree at `dir`: `None` when
/// detached. A symbolic ref outside `refs/heads/` is given in full.
pub(crate) fn symbolic_head(dir: &Path) -> Result<Option<String>, GitError> {
    let out = GitCmd::new(dir, "symbolic-ref")
        .args(["--quiet", "HEAD"])
        .output()?;
    match out.status.code() {
        Some(0) => {
            let name =
                crate::run::first_line(&out.stdout).ok_or(GitError::Output("symbolic-ref"))?;
            Ok(Some(
                name.strip_prefix("refs/heads/")
                    .map(str::to_owned)
                    .unwrap_or(name),
            ))
        }
        Some(1) => Ok(None),
        _ => Err(out.failure("symbolic-ref")),
    }
}

/// The commit id `rev` names in the repo at `dir`, or `None` when it names
/// no commit.
pub(crate) fn commit_of(dir: &Path, rev: &str) -> Result<Option<String>, GitError> {
    let out = GitCmd::new(dir, "rev-parse")
        .args(["--verify", "--quiet", "--end-of-options"])
        .arg(format!("{rev}^{{commit}}"))
        .output()?;
    match out.status.code() {
        Some(0) => crate::run::first_line(&out.stdout)
            .map(Some)
            .ok_or(GitError::Output("rev-parse")),
        Some(1) => Ok(None),
        _ => Err(out.failure("rev-parse")),
    }
}

fn status(dir: &Path) -> Result<Vec<u8>, GitError> {
    GitCmd::new(dir, "status")
        .args(["--porcelain=v2", "-z", "--untracked-files=all"])
        .run()
}

/// Makes `<parent>/<repo>-wt` (mode 0700) unless it is there. A link or a
/// file in its place is refused.
fn make_holder(path: &Path) -> Result<(), GitError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(GitError::NotFolder(path.to_owned())),
        Err(e) if e.kind() == ErrorKind::NotFound => DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|source| GitError::Io {
                what: "make folder",
                path: path.to_owned(),
                source,
            }),
        Err(source) => Err(GitError::Io {
            what: "read",
            path: path.to_owned(),
            source,
        }),
    }
}

fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

/// Counts the records of `git status --porcelain=v2 -z`.
fn parse_status(out: &[u8]) -> StatusSummary {
    let mut summary = StatusSummary {
        changed: 0,
        untracked: 0,
    };
    let mut fields = out.split(|b| *b == 0);
    while let Some(field) = fields.next() {
        match field.first() {
            Some(b'1' | b'u') => summary.changed += 1,
            Some(b'2') => {
                summary.changed += 1;
                // A rename or copy record is followed by the old path.
                fields.next();
            }
            Some(b'?') => summary.untracked += 1,
            _ => {}
        }
    }
    summary
}

/// Counts the ignored records (`!`) of `git status --porcelain=v2 -z`.
fn count_ignored(out: &[u8]) -> usize {
    out.split(|b| *b == 0)
        .filter(|field| field.first() == Some(&b'!'))
        .count()
}

/// Reads `git worktree list --porcelain -z`.
fn parse_worktrees(out: &[u8]) -> Vec<Entry> {
    let mut list = Vec::new();
    let mut current: Option<Entry> = None;
    for field in out.split(|b| *b == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            list.extend(current.take());
            current = Some(Entry {
                path: path_of(path),
                ..Entry::default()
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if field.is_empty() {
            list.extend(current.take());
        } else if let Some(head) = field.strip_prefix(b"HEAD ") {
            entry.head = String::from_utf8_lossy(head).into_owned();
        } else if let Some(branch) = field.strip_prefix(b"branch ") {
            let branch = String::from_utf8_lossy(branch);
            let short = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
            entry.branch = Some(short.to_owned());
        } else if field == b"bare" {
            entry.bare = true;
        } else if field == b"locked" || field.starts_with(b"locked ") {
            entry.locked = true;
        }
    }
    list.extend(current);
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_records_are_counted() {
        let out = b"1 .M N... 100644 100644 100644 abc abc a.txt\0\
2 R. N... 100644 100644 100644 abc abc R100 new name\0old name\0\
u UU N... 100644 100644 100644 100644 a b c conflict\0\
? new file\0? dir/other\0";
        assert_eq!(
            parse_status(out),
            StatusSummary {
                changed: 3,
                untracked: 2
            }
        );
        assert_eq!(
            parse_status(b""),
            StatusSummary {
                changed: 0,
                untracked: 0
            }
        );
    }

    #[test]
    fn worktree_list_is_read() {
        let out = b"worktree /code/app\0HEAD 1111\0branch refs/heads/main\0\0\
worktree /code/app-wt/fix it\0HEAD 2222\0detached\0locked moved away\0\0\
worktree /code/bare.git\0bare\0\0";
        let list = parse_worktrees(out);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].path, PathBuf::from("/code/app"));
        assert_eq!(list[0].branch.as_deref(), Some("main"));
        assert_eq!(list[0].head, "1111");
        assert!(!list[0].locked);
        assert_eq!(list[1].path, PathBuf::from("/code/app-wt/fix it"));
        assert_eq!(list[1].branch, None);
        assert!(list[1].locked);
        assert!(list[2].bare);
    }

    #[test]
    fn default_excludes_follows_xdg_then_home() {
        let temp = tempfile::tempdir().unwrap();
        let xdg = temp.path().join("xdg");
        let home = temp.path().join("home");
        fs::create_dir_all(xdg.join("git")).unwrap();
        fs::create_dir_all(home.join(".config/git")).unwrap();
        let os = |p: &Path| Some(p.as_os_str().to_owned());
        // No file yet: nothing.
        assert_eq!(default_excludes(os(&xdg), os(&home)), None);
        fs::write(home.join(".config/git/ignore"), "*.log\n").unwrap();
        assert_eq!(
            default_excludes(None, os(&home)),
            Some(home.join(".config/git/ignore"))
        );
        // XDG_CONFIG_HOME wins, and its file must exist.
        assert_eq!(default_excludes(os(&xdg), os(&home)), None);
        fs::write(xdg.join("git/ignore"), "*.tmp\n").unwrap();
        assert_eq!(
            default_excludes(os(&xdg), os(&home)),
            Some(xdg.join("git/ignore"))
        );
        // A relative XDG_CONFIG_HOME is not used.
        assert_eq!(
            default_excludes(Some("rel".into()), os(&home)),
            Some(home.join(".config/git/ignore"))
        );
    }
}
