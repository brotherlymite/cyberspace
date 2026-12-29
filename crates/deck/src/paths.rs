//! Where the deck keeps its files, and how it writes them (SPEC 19, and
//! SPEC 20: folders 0700, files 0600).
//!
//! Everything the deck puts on a host lives in one folder, the root:
//!
//! ```text
//! <root>/bin/deck            the program (the app installs it there)
//! <root>/.cyberspace-root    marks a root the app made
//! <root>/home                deckd's state: deck.db, run/, logs/, state/, hooks/
//! <root>/projects, work      seeds and workdirs (crate::work)
//! <root>/tasks, baselines    task prompts, logs and changes; baselines
//! <root>/tools               runtimes the deck installs (crate::tools)
//! <root>/tmp                 install scripts while they run
//! ```
//!
//! The root is `DECK_ROOT`, else the folder of a marked install (the
//! running program is `<dir>/bin/deck` and `<dir>/.cyberspace-root` is a
//! file), else `~/cyberspace`. Without `DECK_ROOT` or the marker (the
//! laptop, an older host) the home stays `~/.cyberspace` and tasks stay in
//! it. `DECK_HOME` and `DECK_WORK` override their parts; `DECK_WORK` alone
//! also stands for the root, as it did before there was one.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use deck_runtime::DEFAULT_SOCKET;
use nix::fcntl::{Flock, FlockArg};

/// The file that marks a root the app made. Its text is not read.
pub const MARKER: &str = ".cyberspace-root";
/// The home of a deck from before the root, in your home folder.
const OLD_HOME: &str = ".cyberspace";

/// Where the root came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootFrom {
    /// `DECK_ROOT`.
    Env,
    /// The running program is `<root>/bin/deck` next to the marker.
    Marker,
    /// `DECK_WORK` or `~/cyberspace`, with the home at `~/.cyberspace`.
    Default,
}

/// The root and the folders in it, as this run of `deck` resolved them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub root: PathBuf,
    pub from: RootFrom,
    /// deckd's state.
    pub home: PathBuf,
    /// Where `projects/` and `work/` live.
    pub work: PathBuf,
    /// Where `tasks/` and `baselines/` live: the root, or the home of a
    /// deck without one.
    pub data: PathBuf,
    /// `~/.cyberspace`, when this deck keeps its home in the root and so
    /// takes over an old home found there.
    pub old_home: Option<PathBuf>,
}

/// What root resolution reads, given by the caller so tests can choose.
#[derive(Debug, Clone, Copy, Default)]
pub struct RootInputs<'a> {
    /// `DECK_ROOT`, `DECK_HOME`, `DECK_WORK`.
    pub root: Option<&'a OsStr>,
    pub home: Option<&'a OsStr>,
    pub work: Option<&'a OsStr>,
    /// The running program, links resolved.
    pub exe: Option<&'a Path>,
    /// `HOME`.
    pub user_home: Option<&'a Path>,
}

impl Layout {
    /// The layout from the environment and the running program.
    pub fn from_env() -> Result<Self, String> {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|e| fs::canonicalize(e).ok());
        let user_home = user_home().ok();
        let root = std::env::var_os("DECK_ROOT");
        let home = std::env::var_os("DECK_HOME");
        let work = std::env::var_os("DECK_WORK");
        Self::resolve(&RootInputs {
            root: root.as_deref(),
            home: home.as_deref(),
            work: work.as_deref(),
            exe: exe.as_deref(),
            user_home: user_home.as_deref(),
        })
    }

    pub fn resolve(i: &RootInputs<'_>) -> Result<Self, String> {
        let given = |v: Option<&OsStr>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
        let user_home = || {
            i.user_home
                .map(Path::to_path_buf)
                .ok_or_else(|| "HOME is not set".to_owned())
        };
        let env_work = given(i.work);
        let (root, from) = if let Some(r) = given(i.root) {
            (r, RootFrom::Env)
        } else if let Some(dir) = i.exe.and_then(marked_root) {
            (dir, RootFrom::Marker)
        } else if let Some(w) = &env_work {
            (w.clone(), RootFrom::Default)
        } else {
            (user_home()?.join("cyberspace"), RootFrom::Default)
        };
        check_dir("DECK_ROOT", &root)?;
        let in_root = from != RootFrom::Default;
        let (home, old_home) = match given(i.home) {
            Some(h) => (h, None),
            None if in_root => (root.join("home"), Some(user_home()?.join(OLD_HOME))),
            None => (user_home()?.join(OLD_HOME), None),
        };
        check_dir("DECK_HOME", &home)?;
        let work = env_work.unwrap_or_else(|| root.clone());
        check_dir("DECK_WORK", &work)?;
        let data = if in_root { root.clone() } else { home.clone() };
        Ok(Self {
            root,
            from,
            home,
            work,
            data,
            old_home,
        })
    }

    /// The root as text; it was checked to be UTF-8.
    pub fn root_text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    pub fn tools(&self) -> PathBuf {
        self.root.join("tools")
    }

    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn tasks(&self) -> PathBuf {
        self.data.join("tasks")
    }

    pub fn baselines(&self) -> PathBuf {
        self.data.join("baselines")
    }
}

/// `<dir>` when `exe` is `<dir>/bin/<program>` and `<dir>/.cyberspace-root`
/// is a file.
fn marked_root(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    let dir = bin.parent()?;
    fs::symlink_metadata(dir.join(MARKER))
        .ok()?
        .is_file()
        .then(|| dir.to_path_buf())
}

fn check_dir(name: &str, dir: &Path) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err(format!(
            "{name} must be an absolute path, not {}",
            dir.display()
        ));
    }
    if dir.to_str().is_none() {
        return Err(format!("{name} must be a UTF-8 path"));
    }
    Ok(())
}

/// Move an old home (`~/.cyberspace`) to `<root>/home`, and its `tasks` and
/// `baselines` into the root, once: only while `<root>/home` does not
/// exist, and only while no deckd runs on the old home. A rename, so both
/// must be on one file system. Says what it did, for deckd's log.
pub fn migrate_old_home(layout: &Layout) -> Result<Option<String>, String> {
    let Some(old) = &layout.old_home else {
        return Ok(None);
    };
    // A link or a file there is not a home this deck made.
    if !fs::symlink_metadata(old).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    if fs::symlink_metadata(&layout.home).is_ok() {
        return Ok(None);
    }
    let lock_path = old.join("run/serve.lock");
    // Held until the move is done, so no old deckd starts meanwhile.
    let _lock = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(f) => Some(
            Flock::lock(f, FlockArg::LockExclusiveNonblock).map_err(|_| {
                format!(
                    "a deck serve still runs on the old home {}; stop it (`deck stop` with \
                     the old deck), then start again so its state moves to {}",
                    old.display(),
                    layout.home.display()
                )
            })?,
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot open {}: {e}", lock_path.display())),
    };
    mkdir_private(&layout.root)
        .map_err(|e| format!("cannot make {}: {e}", layout.root.display()))?;
    fs::rename(old, &layout.home).map_err(|e| {
        format!(
            "cannot move the old home {} to {}: {e}; move it by hand",
            old.display(),
            layout.home.display()
        )
    })?;
    for name in ["tasks", "baselines"] {
        let from = layout.home.join(name);
        let to = layout.data.join(name);
        if from != to
            && fs::symlink_metadata(&from).is_ok_and(|m| m.is_dir())
            && fs::symlink_metadata(&to).is_err()
        {
            fs::rename(&from, &to).map_err(|e| format!("cannot move {}: {e}", from.display()))?;
        }
    }
    Ok(Some(format!(
        "moved the old home {} to {}",
        old.display(),
        layout.home.display()
    )))
}

/// The deck's home folder and the files in it.
#[derive(Debug, Clone)]
pub struct Paths {
    pub layout: Layout,
    pub home: PathBuf,
    pub run: PathBuf,
    pub sock: PathBuf,
    pub lock: PathBuf,
    pub pid: PathBuf,
    pub state: PathBuf,
    pub hooks: PathBuf,
    /// Programs the panes of a remote deck find first (`opener`).
    pub shims: PathBuf,
    pub logs: PathBuf,
    pub db: PathBuf,
    pub config: PathBuf,
}

impl Paths {
    /// The paths of [`Layout::from_env`].
    pub fn from_env() -> Result<Self, String> {
        Ok(Self::new(Layout::from_env()?))
    }

    pub fn new(layout: Layout) -> Self {
        let home = layout.home.clone();
        let run = home.join("run");
        Self {
            sock: run.join("deck.sock"),
            lock: run.join("serve.lock"),
            pid: run.join("serve.pid"),
            run,
            state: home.join("state"),
            hooks: home.join("hooks"),
            shims: home.join("shims"),
            logs: home.join("logs"),
            db: home.join("deck.db"),
            config: home.join("config.toml"),
            home,
            layout,
        }
    }

    /// The socket for clients that run inside a pane: `DECK_SOCK` when set.
    pub fn client_sock(&self) -> PathBuf {
        match std::env::var_os("DECK_SOCK") {
            Some(s) if !s.is_empty() => PathBuf::from(s),
            _ => self.sock.clone(),
        }
    }

    /// Take over an old home ([`migrate_old_home`]), then make every folder
    /// of the home. `run/` always ends up 0700, since it holds the socket.
    /// Says what the take-over did.
    pub fn create(&self) -> Result<Option<String>, String> {
        let moved = migrate_old_home(&self.layout)?;
        let made = (|| {
            for dir in [&self.home, &self.run, &self.state, &self.hooks, &self.logs] {
                mkdir_private(dir)?;
            }
            fs::set_permissions(&self.run, fs::Permissions::from_mode(0o700))
        })();
        made.map_err(|e| format!("cannot make {}: {e}", self.home.display()))?;
        Ok(moved)
    }
}

/// The user's home folder.
pub fn user_home() -> Result<PathBuf, String> {
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h)),
        _ => Err("HOME is not set".into()),
    }
}

/// The name of the deck's tmux server: `DECK_TMUX_SOCKET`, else `cyberspace`.
pub fn tmux_socket() -> String {
    match std::env::var("DECK_TMUX_SOCKET") {
        Ok(s) if !s.is_empty() => s,
        _ => DEFAULT_SOCKET.to_owned(),
    }
}

/// Make a folder and its parents with mode 0700.
pub fn mkdir_private(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Write a file with mode 0600 in one step: a temp file in the same
/// folder, then a rename over the target. A reader sees the old file or
/// the new one, never a half-written one.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("no parent folder"))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The current time in unix seconds.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(
        root: Option<&str>,
        home: Option<&str>,
        work: Option<&str>,
        exe: Option<&Path>,
        user_home: &Path,
    ) -> Result<Layout, String> {
        Layout::resolve(&RootInputs {
            root: root.map(OsStr::new),
            home: home.map(OsStr::new),
            work: work.map(OsStr::new),
            exe,
            user_home: Some(user_home),
        })
    }

    #[test]
    fn the_root_comes_from_the_env_then_the_marker_then_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let me = tmp.path().join("me");
        let marked = tmp.path().join("marked");
        fs::create_dir_all(marked.join("bin")).unwrap();
        fs::write(marked.join(MARKER), "cyberspace\n").unwrap();
        let exe = marked.join("bin/deck");
        let plain_exe = tmp.path().join("target/debug/deck");

        // DECK_ROOT wins, and the home and tasks go inside it.
        let l = resolve(Some("/srv/deck"), None, None, Some(&exe), &me).unwrap();
        assert_eq!(l.from, RootFrom::Env);
        assert_eq!(l.root, Path::new("/srv/deck"));
        assert_eq!(l.home, Path::new("/srv/deck/home"));
        assert_eq!(l.work, Path::new("/srv/deck"));
        assert_eq!(l.tasks(), Path::new("/srv/deck/tasks"));
        assert_eq!(l.baselines(), Path::new("/srv/deck/baselines"));
        assert_eq!(l.tools(), Path::new("/srv/deck/tools"));
        assert_eq!(l.tmp(), Path::new("/srv/deck/tmp"));
        assert_eq!(l.old_home, Some(me.join(".cyberspace")));

        // A program at <dir>/bin/deck next to the marker.
        let l = resolve(None, None, None, Some(&exe), &me).unwrap();
        assert_eq!((l.from, &l.root), (RootFrom::Marker, &marked));
        assert_eq!(l.home, marked.join("home"));
        // No marker, or not in a bin folder: the old places.
        fs::create_dir_all(tmp.path().join("nomark/bin")).unwrap();
        for exe in [plain_exe.as_path(), &tmp.path().join("nomark/bin/deck")] {
            let l = resolve(None, None, None, Some(exe), &me).unwrap();
            assert_eq!(l.from, RootFrom::Default);
            assert_eq!(l.root, me.join("cyberspace"));
            assert_eq!(l.home, me.join(".cyberspace"));
            assert_eq!(l.work, me.join("cyberspace"));
            assert_eq!(l.tasks(), me.join(".cyberspace/tasks"));
            assert_eq!(l.old_home, None);
        }
        // A marker that is a folder does not count.
        fs::create_dir_all(tmp.path().join("odd/bin")).unwrap();
        fs::create_dir_all(tmp.path().join("odd").join(MARKER)).unwrap();
        let l = resolve(
            None,
            None,
            None,
            Some(&tmp.path().join("odd/bin/deck")),
            &me,
        )
        .unwrap();
        assert_eq!(l.from, RootFrom::Default);

        // DECK_HOME and DECK_WORK override their parts; DECK_WORK alone is the root.
        let l = resolve(None, Some("/h"), Some("/w"), Some(&plain_exe), &me).unwrap();
        assert_eq!(
            (l.root.as_path(), l.home.as_path()),
            (Path::new("/w"), Path::new("/h"))
        );
        assert_eq!(l.work, Path::new("/w"));
        assert_eq!(l.tasks(), Path::new("/h/tasks"));
        let l = resolve(None, Some("/h"), Some("/w"), Some(&exe), &me).unwrap();
        assert_eq!(
            (l.root.as_path(), l.work.as_path()),
            (marked.as_path(), Path::new("/w"))
        );
        assert_eq!(l.home, Path::new("/h"));
        assert_eq!(l.old_home, None, "an explicit home takes nothing over");

        for (root, home, work) in [
            (Some("rel"), None, None),
            (None, Some("rel"), None),
            (None, None, Some("rel")),
        ] {
            assert!(resolve(root, home, work, None, &me).is_err());
        }
    }

    #[test]
    fn an_old_home_moves_into_the_root_once() {
        let tmp = tempfile::tempdir().unwrap();
        let me = tmp.path().join("me");
        let old = me.join(".cyberspace");
        fs::create_dir_all(old.join("run")).unwrap();
        fs::create_dir_all(old.join("tasks/T-1")).unwrap();
        fs::create_dir_all(old.join("baselines/T-1")).unwrap();
        fs::write(old.join("deck.db"), "db").unwrap();
        fs::write(old.join("run/serve.lock"), "").unwrap();
        let root = tmp.path().join("me/cyberspace");
        let root_text = root.to_str().unwrap().to_owned();
        let layout = resolve(Some(&root_text), None, None, None, &me).unwrap();

        // A deckd that still runs on the old home holds its lock: nothing moves.
        let held = Flock::lock(
            OpenOptions::new()
                .write(true)
                .open(old.join("run/serve.lock"))
                .unwrap(),
            FlockArg::LockExclusiveNonblock,
        )
        .unwrap();
        let err = migrate_old_home(&layout).unwrap_err();
        assert!(err.contains("still runs"), "{err}");
        assert!(old.join("deck.db").exists());
        drop(held);

        let note = migrate_old_home(&layout).unwrap().unwrap();
        assert!(note.contains("moved the old home"), "{note}");
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(root.join("home/deck.db")).unwrap(), "db");
        assert!(root.join("tasks/T-1").is_dir());
        assert!(root.join("baselines/T-1").is_dir());
        assert!(!root.join("home/tasks").exists());

        // An old home that shows up again is never moved over the new one.
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("deck.db"), "older").unwrap();
        assert_eq!(migrate_old_home(&layout).unwrap(), None);
        assert_eq!(fs::read_to_string(root.join("home/deck.db")).unwrap(), "db");
        assert_eq!(fs::read_to_string(old.join("deck.db")).unwrap(), "older");

        // Paths::create does the same, then makes the home's folders.
        let paths = Paths::new(layout);
        assert_eq!(paths.create().unwrap(), None);
        assert!(paths.run.is_dir());
        // A deck without a root never touches ~/.cyberspace.
        let plain = resolve(None, None, None, None, &me).unwrap();
        assert_eq!(migrate_old_home(&plain).unwrap(), None);
    }
}
