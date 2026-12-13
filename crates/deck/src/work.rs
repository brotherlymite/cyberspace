//! The host's work root (SPEC 10.2, 10.3): project seeds and workspace
//! workdirs, and the careful file work on them.
//!
//! ```text
//! <work root>/projects/<pr-N>/seed         the seed, from `deck seed-unpack`
//! <work root>/projects/<pr-N>/seed.commit  the commit it was made from
//! <work root>/work/<ws-N>                  a workdir, a copy of the seed
//! ```
//!
//! Nothing here follows a symbolic link below the root. Removals walk with
//! `openat` and `O_NOFOLLOW`, so an agent that swaps a folder for a link
//! cannot steer a delete outside its tree. Copies make links again instead
//! of reading through them.

use std::ffi::{CStr, CString, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use deck_proto::projects::{check_commit, check_rel_path};
use deck_proto::text::clean_line;
use deck_proto::{ProjectId, WorkspaceId};
use deck_sync::{SeedLimits, unpack_seed};
use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, SFlag, fchmod, fstatat, futimens};
use nix::sys::time::TimeSpec;
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::paths::{Layout, mkdir_private, write_private};

/// The most of `cp`'s error output kept for a message.
const MAX_CP_ERROR: usize = 300;

/// Where seeds and workdirs live on this host.
#[derive(Debug, Clone)]
pub struct Work {
    root: PathBuf,
}

impl Work {
    /// `DECK_WORK` when set, else the root (`~/cyberspace` by default).
    pub fn from_env() -> Result<Self, String> {
        Self::at(Layout::from_env()?.work)
    }

    pub fn at(root: PathBuf) -> Result<Self, String> {
        if !root.is_absolute() {
            return Err(format!(
                "DECK_WORK must be an absolute path, not {}",
                root.display()
            ));
        }
        if root.to_str().is_none() {
            return Err("the work root must be a UTF-8 path".into());
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The root as text; it was checked to be UTF-8.
    pub fn root_text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    pub fn seed(&self, id: &ProjectId) -> PathBuf {
        self.root.join(project_rel(id)).join("seed")
    }

    pub fn seed_commit_file(&self, id: &ProjectId) -> PathBuf {
        self.root.join(project_rel(id)).join("seed.commit")
    }

    pub fn workdir(&self, id: &WorkspaceId) -> PathBuf {
        self.root.join(workdir_rel(id))
    }

    /// The seed is there as a real folder, with no link on the way from
    /// the root.
    pub fn has_seed(&self, id: &ProjectId) -> bool {
        open_below(&self.root, &format!("{}/seed", project_rel(id))).is_ok_and(|fd| fd.is_some())
    }

    /// The commit of the seed on this host, when `seed.commit` holds one.
    pub fn seed_commit(&self, id: &ProjectId) -> Option<String> {
        let mut text = String::new();
        File::open(self.seed_commit_file(id))
            .ok()?
            .take(256)
            .read_to_string(&mut text)
            .ok()?;
        let commit = text.trim();
        check_commit(commit).ok()?;
        Some(commit.to_owned())
    }

    /// Make `projects/<id>` (mode 0700, like every folder above it the
    /// deck makes) and check that no part of it is a link.
    pub fn make_project_dir(&self, id: &ProjectId) -> Result<PathBuf, String> {
        let dir = self.root.join(project_rel(id));
        mkdir_private(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        match open_below(&self.root, &project_rel(id))? {
            Some(_) => Ok(dir),
            None => Err(format!("{} is gone", dir.display())),
        }
    }

    /// Remove a project's folder: its seed and `seed.commit`.
    pub fn remove_project(&self, id: &ProjectId) -> Result<(), String> {
        remove_below(&self.root, &project_rel(id)).map(drop)
    }

    /// Remove a workdir and everything in it.
    pub fn remove_workdir(&self, id: &WorkspaceId) -> Result<(), String> {
        remove_below(&self.root, &workdir_rel(id)).map(drop)
    }

    /// Remove one path inside a workdir. `rel` must have passed
    /// `check_rel_path`. A link in any folder on the way is refused; a link
    /// at the end is removed itself. Nothing there is not an error.
    pub fn remove_in_workdir(&self, id: &WorkspaceId, rel: &str) -> Result<(), String> {
        check_rel_path(rel).map_err(|e| e.to_string())?;
        if open_below(&self.root, &workdir_rel(id))?.is_none() {
            return Err(format!("the workdir of {id} is gone"));
        }
        remove_below(&self.root, &format!("{}/{rel}", workdir_rel(id))).map(drop)
    }

    /// Make the workdir of `ws` as a copy of the seed of `project`. The copy
    /// goes to a hidden sibling first and is renamed into place when whole.
    pub fn copy_seed(&self, project: &ProjectId, ws: &WorkspaceId) -> Result<PathBuf, String> {
        let seed = self.seed(project);
        if !self.has_seed(project) {
            return Err(format!(
                "{project} has no seed on this host at {}; seed it first",
                seed.display()
            ));
        }
        let parent = self.root.join("work");
        mkdir_private(&parent).map_err(|e| format!("cannot make {}: {e}", parent.display()))?;
        if open_below(&self.root, "work")?.is_none() {
            return Err(format!("{} is gone", parent.display()));
        }
        let dest = self.workdir(ws);
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(format!("{} already exists", dest.display()));
        }
        let tmp_name = format!(".{ws}.tmp");
        let tmp = parent.join(&tmp_name);
        let tmp_rel = format!("work/{tmp_name}");
        remove_below(&self.root, &tmp_rel)?;
        let copied = match cp(&seed, &tmp) {
            Ok(()) => Ok(()),
            // No clone support, or no `cp` that takes these flags: copy here.
            Err(cp_error) => remove_below(&self.root, &tmp_rel).and_then(|_| {
                copy_tree(&seed, &tmp).map_err(|e| {
                    format!(
                        "cannot copy the seed to {}: {e} (cp: {cp_error})",
                        tmp.display()
                    )
                })
            }),
        };
        let placed = copied.and_then(|()| {
            fs::rename(&tmp, &dest).map_err(|e| format!("cannot move {}: {e}", tmp.display()))
        });
        if let Err(e) = placed {
            // No half copy stays behind.
            let _ = remove_below(&self.root, &tmp_rel);
            return Err(e);
        }
        // `cp -a` kept the seed's time; the workdir's own time says when a
        // pane last used it (see `stamp_workdir`).
        self.stamp_workdir(ws);
        Ok(dest)
    }

    /// Set the workdir's modification time to now: a workdir with no pane
    /// is idle from this time on (the sweep's IdleWorkdir). Its files are
    /// not touched, and a link in its place is not followed.
    pub fn stamp_workdir(&self, id: &WorkspaceId) {
        if let Ok(Some(fd)) = open_below(&self.root, &workdir_rel(id)) {
            let _ = futimens(&fd, &TimeSpec::UTIME_OMIT, &TimeSpec::UTIME_NOW);
        }
    }
}

/// `deck seed-unpack`: unpack the seed tar on stdin into
/// `projects/<id>/seed` with the strict checks of [`unpack_seed`], then
/// write `seed.commit`, or remove it for a seed made from no commit. A
/// refused or cut stream leaves the old seed and its `seed.commit` as they
/// were. Prints `{"files":N,"bytes":M}`. It does not talk to deckd: the
/// laptop moves the project to its next stage after this.
pub fn seed_unpack(project: &str, commit: Option<&str>) -> Result<(), String> {
    let id = ProjectId::try_from(project).map_err(|e| e.to_string())?;
    if let Some(commit) = commit {
        check_commit(commit).map_err(|e| e.to_string())?;
    }
    let work = Work::from_env()?;
    work.make_project_dir(&id)?;
    let count = unpack_seed(io::stdin().lock(), &work.seed(&id), &SeedLimits::default())
        .map_err(|e| e.to_string())?;
    let file = work.seed_commit_file(&id);
    match commit {
        Some(commit) => write_private(&file, format!("{commit}\n").as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", file.display()))?,
        None => match fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(format!("cannot remove {}: {e}", file.display()));
            }
            _ => {}
        },
    }
    let line = serde_json::to_string(&count).map_err(|e| e.to_string())?;
    println!("{line}");
    Ok(())
}

fn project_rel(id: &ProjectId) -> String {
    format!("projects/{id}")
}

fn workdir_rel(id: &WorkspaceId) -> String {
    format!("work/{id}")
}

/// `uname -s` style: `Linux`, `Darwin`.
pub fn os_name() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        other => other,
    }
}

/// `uname -m` style on Linux: `x86_64`, `aarch64` (also for Apple silicon).
pub fn arch_name() -> &'static str {
    std::env::consts::ARCH
}

/// The parts of a relative path made by the deck or checked by
/// `check_rel_path`. Anything else is refused here too.
fn parts(rel: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(format!("bad path {rel:?}"));
    }
    Ok(parts)
}

const DIR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

/// Open the folder `rel` below `root`, refusing a link in any part of
/// `rel`. `root` itself may be a link: it is your choice of place. None
/// when a part does not exist.
fn open_below(root: &Path, rel: &str) -> Result<Option<OwnedFd>, String> {
    open_parts(root, &parts(rel)?, rel)
}

/// [`open_below`] for the first parts of `rel`; no parts open `root`.
fn open_parts(root: &Path, parts: &[&str], rel: &str) -> Result<Option<OwnedFd>, String> {
    let shown = |e: Errno| format!("{}: {e}", root.join(rel).display());
    let mut dir = match openat(
        AT_FDCWD,
        root,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => return Err(shown(e)),
    };
    for part in parts {
        dir = match openat(&dir, *part, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(Errno::ELOOP | Errno::ENOTDIR) => {
                return Err(format!(
                    "{}: {part} is a symbolic link or not a folder",
                    root.join(rel).display()
                ));
            }
            Err(e) => return Err(shown(e)),
        };
    }
    Ok(Some(dir))
}

/// Remove `rel` below `root` and everything in it, never following a link:
/// a link in a folder on the way is refused, a link at the end is removed
/// itself. False when there was nothing to remove.
pub fn remove_below(root: &Path, rel: &str) -> Result<bool, String> {
    let all = parts(rel)?;
    let Some((last, folders)) = all.split_last() else {
        return Err(format!("bad path {rel:?}"));
    };
    let Some(dir) = open_parts(root, folders, rel)? else {
        return Ok(false);
    };
    let name = CString::new(*last).map_err(|_| format!("bad path {rel:?}"))?;
    remove_entry(&dir, &name)
        .map_err(|e| format!("cannot remove {}: {e}", root.join(rel).display()))
}

/// Remove the entry `name` of the open folder `dir`, and when it is a
/// folder, everything in it first.
fn remove_entry(dir: &impl AsFd, name: &CStr) -> Result<bool, Errno> {
    let st = match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => return Err(e),
    };
    if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR {
        // O_NOFOLLOW: a folder swapped for a link since the stat fails here.
        let fd = openat(dir, name, DIR_FLAGS, Mode::empty())?;
        let mode = Mode::from_bits_truncate(st.st_mode);
        if !mode.contains(Mode::S_IRWXU) {
            // A read-only folder: its entries cannot go until it is writable.
            fchmod(&fd, mode | Mode::S_IRWXU)?;
        }
        empty_dir(fd)?;
        unlinkat(dir, name, UnlinkatFlags::RemoveDir)?;
    } else {
        unlinkat(dir, name, UnlinkatFlags::NoRemoveDir)?;
    }
    Ok(true)
}

fn empty_dir(fd: OwnedFd) -> Result<(), Errno> {
    let mut dir = Dir::from_fd(fd)?;
    let mut names = Vec::new();
    for entry in dir.iter() {
        let name = entry?.file_name().to_owned();
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    for name in names {
        remove_entry(&dir, &name)?;
    }
    Ok(())
}

/// The system's fast copy: `cp -a --reflink=auto` on Linux (a reflink
/// where the file system has them), `cp -c -R -p` on macOS (clonefile).
/// Neither follows links inside the tree.
fn cp(src: &Path, dest: &Path) -> Result<(), String> {
    let flags: &[&str] = match std::env::consts::OS {
        "linux" => &["-a", "--reflink=auto"],
        "macos" => &["-c", "-R", "-p"],
        _ => return Err("no fast copy on this system".into()),
    };
    let out = Command::new("cp")
        .args(flags)
        .arg("--")
        .arg(src)
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("cannot run cp: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&out.stderr);
        Err(clean_line(text.trim(), MAX_CP_ERROR))
    }
}

/// Copy the tree `src` to the new path `dest` without following links:
/// folders, files with their modes and times, and links as links. Other
/// entries (pipes, sockets, devices) are left out.
fn copy_tree(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        symlink(fs::read_link(src)?, dest)
    } else if kind.is_dir() {
        DirBuilder::new().mode(0o700).create(dest)?;
        // Read the whole folder first, so no folder stays open while the
        // copy goes deeper.
        let mut names: Vec<OsString> = Vec::new();
        for entry in fs::read_dir(src)? {
            names.push(entry?.file_name());
        }
        for name in &names {
            copy_tree(&src.join(name), &dest.join(name))?;
        }
        fs::set_permissions(dest, meta.permissions())
    } else if kind.is_file() {
        // O_NONBLOCK: a pipe swapped in since the stat does not block the open.
        let mut from = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(src)?;
        if !from.metadata()?.is_file() {
            return Ok(());
        }
        let mut to = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)?;
        io::copy(&mut from, &mut to)?;
        to.set_permissions(fs::Permissions::from_mode(
            meta.permissions().mode() & 0o7777,
        ))?;
        to.set_modified(meta.modified()?)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> (tempfile::TempDir, Work) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("cyberspace");
        (tmp, Work::at(root).unwrap())
    }

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn the_work_root_must_be_absolute() {
        assert!(Work::at(PathBuf::from("cyberspace")).is_err());
        assert!(Work::at(PathBuf::from("/w")).is_ok());
    }

    #[test]
    fn removal_never_follows_a_link() {
        let (tmp, work) = work();
        let outside = tmp.path().join("outside");
        put(&outside.join("keep.txt"), "mine");
        let ws = WorkspaceId::new(1);
        let dir = work.workdir(&ws);
        put(&dir.join("src/a.rs"), "a");
        symlink(&outside, dir.join("link")).unwrap();
        symlink(&outside, dir.join("src/inner-link")).unwrap();

        // A link in a folder on the way is refused.
        let err = work.remove_in_workdir(&ws, "link/keep.txt").unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(outside.join("keep.txt").exists());
        // A link at the end goes, its target stays.
        work.remove_in_workdir(&ws, "link").unwrap();
        assert!(fs::symlink_metadata(dir.join("link")).is_err());
        assert!(outside.join("keep.txt").exists());
        // Nothing there is fine.
        work.remove_in_workdir(&ws, "nothing/here").unwrap();
        for bad in ["../x", "/etc/passwd", "a/../../x", ""] {
            assert!(work.remove_in_workdir(&ws, bad).is_err(), "{bad}");
        }

        // A whole tree, with a read-only folder and a link inside.
        fs::set_permissions(dir.join("src"), fs::Permissions::from_mode(0o500)).unwrap();
        work.remove_workdir(&ws).unwrap();
        assert!(!dir.exists());
        assert!(outside.join("keep.txt").exists());
        assert!(!remove_below(work.root(), "work/ws-1").unwrap());
    }

    #[test]
    fn a_linked_workdir_is_not_entered() {
        let (tmp, work) = work();
        let outside = tmp.path().join("outside");
        put(&outside.join("keep.txt"), "mine");
        fs::create_dir_all(work.root().join("work")).unwrap();
        let ws = WorkspaceId::new(2);
        symlink(&outside, work.workdir(&ws)).unwrap();
        assert!(work.remove_in_workdir(&ws, "keep.txt").is_err());
        // Removing the workdir removes the link only.
        work.remove_workdir(&ws).unwrap();
        assert!(outside.join("keep.txt").exists());
    }

    #[test]
    fn copies_keep_links_modes_and_times() {
        let (tmp, work) = work();
        let pr = ProjectId::new(1);
        let seed = work.seed(&pr);
        put(&seed.join("src/main.rs"), "fn main() {}\n");
        put(&seed.join("run.sh"), "#!/bin/sh\n");
        fs::set_permissions(seed.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("src/main.rs", seed.join("main-link")).unwrap();
        symlink("/etc/hosts", seed.join("abs-link")).unwrap();

        // The fallback copy on its own.
        let dest = tmp.path().join("copy");
        copy_tree(&seed, &dest).unwrap();
        assert_eq!(
            fs::read_link(dest.join("main-link")).unwrap(),
            Path::new("src/main.rs")
        );
        assert_eq!(
            fs::read_link(dest.join("abs-link")).unwrap(),
            Path::new("/etc/hosts")
        );
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dest.join("run.sh")), 0o755);
        assert_eq!(
            fs::metadata(dest.join("run.sh"))
                .unwrap()
                .modified()
                .unwrap(),
            fs::metadata(seed.join("run.sh"))
                .unwrap()
                .modified()
                .unwrap()
        );
        assert_eq!(
            fs::read_to_string(dest.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );

        // The workdir copy, through cp.
        let ws = WorkspaceId::new(4);
        let dir = work.copy_seed(&pr, &ws).unwrap();
        assert_eq!(dir, work.workdir(&ws));
        assert!(
            fs::symlink_metadata(dir.join("main-link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(mode(&dir.join("run.sh")), 0o755);
        assert!(!work.root().join("work/.ws-4.tmp").exists());
        assert!(
            work.copy_seed(&pr, &ws)
                .unwrap_err()
                .contains("already exists")
        );
        assert!(
            work.copy_seed(&ProjectId::new(9), &WorkspaceId::new(5))
                .unwrap_err()
                .contains("no seed")
        );
    }

    #[test]
    fn a_failed_copy_leaves_no_half_workdir() {
        if nix::unistd::geteuid().is_root() {
            // root reads a file of mode 000, so nothing fails.
            return;
        }
        let (_tmp, work) = work();
        let pr = ProjectId::new(1);
        let seed = work.seed(&pr);
        put(&seed.join("a/ok.txt"), "x");
        put(&seed.join("b/locked.txt"), "y");
        fs::set_permissions(seed.join("b/locked.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        let ws = WorkspaceId::new(7);
        let copied = work.copy_seed(&pr, &ws);
        fs::set_permissions(seed.join("b/locked.txt"), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(copied.is_err());
        assert!(!work.root().join("work/.ws-7.tmp").exists());
        assert!(!work.workdir(&ws).exists());
        assert!(work.root().join("work").is_dir());
    }

    #[test]
    fn a_new_workdir_is_stamped_now_not_with_the_seed_time() {
        let (_tmp, work) = work();
        let pr = ProjectId::new(1);
        let seed = work.seed(&pr);
        put(&seed.join("f"), "x");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
        File::open(&seed).unwrap().set_modified(old).unwrap();
        let dir = work.copy_seed(&pr, &WorkspaceId::new(1)).unwrap();
        let age = fs::metadata(&dir)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(age.as_secs() < 3600, "{age:?}");
    }

    #[test]
    fn a_seed_behind_a_link_does_not_count() {
        let (tmp, work) = work();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("seed")).unwrap();
        fs::create_dir_all(work.root().join("projects")).unwrap();
        let pr = ProjectId::new(3);
        symlink(&elsewhere, work.root().join("projects/pr-3")).unwrap();
        assert!(!work.has_seed(&pr));
        assert!(work.make_project_dir(&pr).is_err());
        work.remove_project(&pr).unwrap();
        assert!(elsewhere.join("seed").is_dir(), "only the link went");
    }

    #[test]
    fn the_seed_commit_is_read_only_when_valid() {
        let (_tmp, work) = work();
        let pr = ProjectId::new(1);
        work.make_project_dir(&pr).unwrap();
        assert_eq!(work.seed_commit(&pr), None);
        let c = "a".repeat(40);
        fs::write(work.seed_commit_file(&pr), format!("{c}\n")).unwrap();
        assert_eq!(work.seed_commit(&pr), Some(c));
        fs::write(work.seed_commit_file(&pr), "nope\n").unwrap();
        assert_eq!(work.seed_commit(&pr), None);
    }
}
