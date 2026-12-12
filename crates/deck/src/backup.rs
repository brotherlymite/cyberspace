//! `deck backup` and `deck restore <file>` (SPEC 19): the deck's state on
//! this host as one gzip tar, and that tar put back, here or on a new host.
//!
//! The archive, made by the system `tar` (run with an argv):
//!
//! ```text
//! manifest            what made it: format, deck version, time, host, store schema
//! home/deck.db        the store: tasks, the queue, schedules, manager history
//! home/config.toml    deckd's settings, when the file exists
//! home/secrets.toml   the deck's secrets, when the file exists
//! tasks/              task prompts, logs and changes, when the folder exists
//! ```
//!
//! The store is copied with `VACUUM INTO`, which reads one whole snapshot
//! even while deckd writes. Logs, workdirs, seeds, baselines, tools, `run/`
//! and `tmp/` stay out.
//!
//! A restore checks the archive before it changes anything: its names (no
//! absolute path, no `..`, only the entries above), only files and
//! folders, the manifest, and a store this deck can open. Then it stops
//! deckd and holds deckd's lock, so none starts meanwhile, moves the
//! current state into `<home>/before-restore-<time>/` (it never deletes
//! it), and puts the backup's files in place, 0600 and 0700.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, IsTerminal, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, lchown};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use deck_proto::text::clean_line;
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::{getgid, getuid};
use rusqlite::{Connection, OpenFlags};

use crate::attach::stop_serve;
use crate::http::hex;
use crate::log::utc;
use crate::paths::{Layout, Paths, mkdir_private, now, write_private};
use crate::secrets::random_bytes;
use crate::store::SCHEMA;
use crate::work::remove_below;

/// The archive format this deck writes, and the newest it reads.
const FORMAT: u32 = 1;
/// The first word of the manifest.
const MAGIC: &str = "cyberspace-backup";
const MANIFEST: &str = "manifest";
const HOME: &str = "home";
const TASKS: &str = "tasks";
const STORE: &str = "deck.db";
const SECRETS: &str = "secrets.toml";
/// The files of the home a backup holds, the store first.
const HOME_FILES: [&str; 3] = [STORE, "config.toml", SECRETS];
/// Files SQLite may keep next to the store. They belong to the old store,
/// so they move aside with it.
const STORE_SIDE: [&str; 3] = ["deck.db-journal", "deck.db-wal", "deck.db-shm"];
/// The largest manifest read.
const MAX_MANIFEST: u64 = 4096;
/// How long the store copy waits while deckd writes.
const STORE_WAIT: Duration = Duration::from_secs(10);
/// The longest line of tar's stderr kept for a message.
const MAX_TAR_ERROR: usize = 300;
/// How many times a restore stops a deckd that starts again.
const STOP_TRIES: usize = 3;

/// `deck backup`: write the archive to stdout. It holds the deck's
/// secrets, so it is never written to a terminal.
pub fn backup() -> Result<(), String> {
    if io::stdout().is_terminal() {
        return Err(
            "the backup is a gzip tar for a file: deck backup > deck-backup.tar.gz".to_owned(),
        );
    }
    write_backup(&Paths::from_env()?, Stdio::inherit())
}

fn write_backup(paths: &Paths, out: Stdio) -> Result<(), String> {
    if !is_file(&paths.db) {
        return Err(format!(
            "there is no store at {}: nothing to back up",
            paths.db.display()
        ));
    }
    let staging = Staging::new(&paths.layout, "backup")?;
    let home = staging.path.join(HOME);
    mkdir_private(&home).map_err(|e| format!("cannot make {}: {e}", home.display()))?;
    let schema = copy_store(&paths.db, &home.join(STORE))?;
    for name in &HOME_FILES[1..] {
        copy_private(&paths.home.join(name), &home.join(name))?;
    }
    let manifest = format!(
        "{MAGIC} {FORMAT}\ndeck {}\nmade {}\nhost {}\nschema {schema}\n",
        deck_proto::VERSION,
        utc(now()),
        host_name()
    );
    let file = staging.path.join(MANIFEST);
    write_private(&file, manifest.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    let mut tar = Command::new("tar");
    tar.args(["-c", "-z", "-f", "-", "-C"])
        .arg(&staging.path)
        .args([MANIFEST, HOME]);
    let tasks = paths.layout.tasks();
    if fs::symlink_metadata(&tasks).is_ok_and(|m| m.is_dir()) {
        tar.arg("-C").arg(&paths.layout.data).arg(TASKS);
    }
    let done = run_tar(tar.stdout(out))?;
    // GNU tar ends with 1 when a file changed while it was read: a step's
    // log that deckd still writes. That copy is cut short, not broken.
    if done.status.success() || (done.status.code() == Some(1) && only_changed(&done.stderr)) {
        Ok(())
    } else {
        Err(tar_error("write the backup", &done))
    }
}

/// Copy the store to `to` with `VACUUM INTO`: one whole snapshot, even
/// while deckd writes. Returns the copy's schema version.
fn copy_store(db: &Path, to: &Path) -> Result<i64, String> {
    let shown = |e: rusqlite::Error| format!("cannot copy the store {}: {e}", db.display());
    let target = to
        .to_str()
        .ok_or_else(|| format!("{} is not a UTF-8 path", to.display()))?;
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(shown)?;
    conn.busy_timeout(STORE_WAIT).map_err(shown)?;
    conn.execute("VACUUM INTO ?1", [target]).map_err(shown)?;
    drop(conn);
    fs::set_permissions(to, Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot protect {}: {e}", to.display()))?;
    check_store(to)
}

/// The schema of the store at `path`, which must read whole and be no
/// newer than this deck's.
fn check_store(path: &Path) -> Result<i64, String> {
    let shown = |e: rusqlite::Error| format!("the backup's store cannot be read: {e}");
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(shown)?;
    let check: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(shown)?;
    if check != "ok" {
        return Err(format!(
            "the backup's store is damaged: {}",
            clean_line(&check, 200)
        ));
    }
    let schema: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(shown)?;
    if schema > SCHEMA {
        return Err(format!(
            "the backup's store is from a newer deck (schema {schema}; this deck knows \
             {SCHEMA}): update deck first"
        ));
    }
    Ok(schema)
}

/// Copy the file `from` to `to` with mode 0600; nothing when there is none.
fn copy_private(from: &Path, to: &Path) -> Result<(), String> {
    match fs::symlink_metadata(from) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Err(format!("{} is not a file", from.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot read {}: {e}", from.display())),
    }
    let bytes = fs::read(from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
    write_private(to, &bytes).map_err(|e| format!("cannot write {}: {e}", to.display()))
}

/// This host's name, for the manifest: `uname -n`.
fn host_name() -> String {
    Command::new("uname")
        .arg("-n")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| clean_line(String::from_utf8_lossy(&o.stdout).trim(), 100))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// `deck restore <file>`: put a backup made by `deck backup` in place of
/// this deck's state, then remove the file. Prints one line.
pub fn restore(file: &Path) -> Result<(), String> {
    let line = restore_from(&Paths::from_env()?, file)?;
    println!("{line}");
    Ok(())
}

fn restore_from(paths: &Paths, file: &Path) -> Result<String, String> {
    if !is_file(file) {
        return Err(format!("{} is not a file", file.display()));
    }
    // tar opens the archive after `-C`, so its path must not be relative.
    let file =
        fs::canonicalize(file).map_err(|e| format!("cannot find {}: {e}", file.display()))?;
    paths.create()?;
    let staging = Staging::new(&paths.layout, "restore")?;
    check_names(&list(&file)?)?;
    let mut tar = Command::new("tar");
    tar.args(["-x", "-z", "-f"])
        .arg(&file)
        .arg("-C")
        .arg(&staging.path)
        .stdout(Stdio::null());
    let done = run_tar(&mut tar)?;
    if !done.status.success() {
        return Err(tar_error("unpack the backup", &done));
    }
    settle(&staging.path, &staging.path)?;
    let manifest = read_manifest(&staging.path.join(MANIFEST))?;
    check_store(&staging.path.join(HOME).join(STORE))?;
    let dropped = drop_references(&staging.path.join(HOME).join(SECRETS))?;
    let _lock = hold_serve(paths)?;
    let swapped = swap(paths, &staging.path)?;
    let kept = match &swapped.before {
        Some(dir) => format!("The old state is in {}.", dir.display()),
        None => "There was no old state.".to_owned(),
    };
    let left = match fs::remove_file(&file) {
        Ok(()) => String::new(),
        Err(e) => format!(" Could not remove {}: {e}.", file.display()),
    };
    let again = if dropped.is_empty() {
        String::new()
    } else {
        format!(
            " Enter these secrets again, since a restore never brings back one that runs a \
             program or reads deckd's environment: {}.",
            dropped.join(", ")
        )
    };
    Ok(format!(
        "Restored {} from the backup of {} made {}. {kept}{left}{again}",
        swapped.restored.join(", "),
        manifest.host,
        manifest.made
    ))
}

/// Remove from the backup's `secrets.toml` every secret whose value runs a
/// program (`!…`) or reads deckd's environment (`env:…`): a backup file
/// sat on the laptop, and such a value would run or read on this host.
/// Literal values stay. Returns the names removed.
fn drop_references(path: &Path) -> Result<Vec<String>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read the backup's secrets.toml: {e}")),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|_| "the backup's secrets.toml is not valid TOML".to_owned())?;
    let dropped: Vec<String> = doc
        .iter()
        .filter(|(_, item)| {
            item.as_str()
                .is_some_and(|v| v.starts_with('!') || v.starts_with("env:"))
        })
        .map(|(name, _)| name.to_owned())
        .collect();
    if dropped.is_empty() {
        return Ok(dropped);
    }
    for name in &dropped {
        doc.remove(name);
    }
    write_private(path, doc.to_string().as_bytes())
        .map_err(|e| format!("cannot write the backup's secrets.toml: {e}"))?;
    Ok(dropped.iter().map(|name| clean_line(name, 60)).collect())
}

/// The names in the archive, one a line, as `tar -t` lists them.
fn list(file: &Path) -> Result<String, String> {
    let mut tar = Command::new("tar");
    tar.args(["-t", "-z", "-f"])
        .arg(file)
        .stdout(Stdio::piped());
    let done = run_tar(&mut tar)?;
    if !done.status.success() {
        return Err(tar_error("read the backup", &done));
    }
    String::from_utf8(done.stdout).map_err(|_| "the backup has a name that is not UTF-8".to_owned())
}

/// Every name is one the archive has (see the module docs), with no
/// absolute path and no `..`; the manifest and the store are there.
fn check_names(listing: &str) -> Result<(), String> {
    let (mut manifest, mut store) = (false, false);
    for line in listing.lines() {
        let bad = |why: &str| {
            format!(
                "the backup has {:?}, {why}; deck backup does not make such a file",
                clean_line(line, 200)
            )
        };
        let name = line.strip_suffix('/').unwrap_or(line);
        if name.starts_with('/') {
            return Err(bad("an absolute path"));
        }
        let parts: Vec<&str> = name.split('/').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
        {
            return Err(bad("a path that climbs out of its folder or is not plain"));
        }
        match parts.as_slice() {
            [MANIFEST] => manifest = true,
            [HOME] | [TASKS, ..] => {}
            [HOME, file] if HOME_FILES.contains(file) => store |= *file == STORE,
            _ => return Err(bad("which is not part of a backup")),
        }
    }
    if manifest && store {
        Ok(())
    } else {
        Err("this is not a deck backup: it has no manifest or no home/deck.db".to_owned())
    }
}

/// Check that the unpacked backup below `dir` holds only files and
/// folders, and make each one this user's, 0600 or 0700.
fn settle(top: &Path, dir: &Path) -> Result<(), String> {
    let (uid, gid) = (getuid().as_raw(), getgid().as_raw());
    let shown = |path: &Path| path.strip_prefix(top).unwrap_or(path).display().to_string();
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot read {}: {e}", shown(&path)))?;
        let mode = if meta.is_dir() {
            0o700
        } else if meta.is_file() {
            0o600
        } else {
            return Err(format!(
                "the backup has {}, which is not a file or a folder",
                shown(&path)
            ));
        };
        // Only root unpacks files with the owner the archive names.
        if meta.uid() != uid {
            lchown(&path, Some(uid), Some(gid))
                .map_err(|e| format!("cannot take over {}: {e}", shown(&path)))?;
        }
        fs::set_permissions(&path, Permissions::from_mode(mode))
            .map_err(|e| format!("cannot protect {}: {e}", shown(&path)))?;
        if meta.is_dir() {
            settle(top, &path)?;
        }
    }
    Ok(())
}

/// What the manifest says about where the backup comes from.
struct Manifest {
    host: String,
    made: String,
}

/// Read the manifest; its format must be one this deck reads.
fn read_manifest(path: &Path) -> Result<Manifest, String> {
    let mut text = String::new();
    File::open(path)
        .and_then(|f| f.take(MAX_MANIFEST).read_to_string(&mut text))
        .map_err(|_| "the backup's manifest cannot be read".to_owned())?;
    let mut lines = text.lines();
    let format = lines
        .next()
        .and_then(|l| {
            l.strip_prefix(MAGIC)?
                .strip_prefix(' ')?
                .parse::<u32>()
                .ok()
        })
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            format!("this is not a deck backup: its manifest does not start with {MAGIC}")
        })?;
    if format > FORMAT {
        return Err(format!(
            "the backup has format {format}, from a newer deck; this deck reads format \
             {FORMAT}: update deck first"
        ));
    }
    let mut manifest = Manifest {
        host: "an unknown host".to_owned(),
        made: "at an unknown time".to_owned(),
    };
    for line in lines {
        if let Some(host) = line.strip_prefix("host ") {
            manifest.host = clean_line(host, 100);
        } else if let Some(made) = line.strip_prefix("made ") {
            manifest.made = clean_line(made, 40);
        }
    }
    Ok(manifest)
}

/// Stop deckd, then hold its lock, so no deckd starts while the state is
/// swapped. A `deck attach` meanwhile fails, and the app's link tries
/// again later.
fn hold_serve(paths: &Paths) -> Result<Flock<File>, String> {
    for _ in 0..STOP_TRIES {
        stop_serve(paths)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&paths.lock)
            .map_err(|e| format!("cannot open {}: {e}", paths.lock.display()))?;
        if let Ok(lock) = Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            return Ok(lock);
        }
    }
    Err(format!(
        "deck serve started again {STOP_TRIES} times while the restore waited; stop what \
         starts it (the app's link, the service), then try again"
    ))
}

/// What [`swap`] did.
struct Swapped {
    /// The names put in place, like `deck.db` and `tasks`.
    restored: Vec<&'static str>,
    /// Where the old state went; None when there was none.
    before: Option<PathBuf>,
}

/// Move the live state into a new before-restore folder, then the
/// backup's files from `staging` into its place. A failure on the way
/// moves everything back.
fn swap(paths: &Paths, staging: &Path) -> Result<Swapped, String> {
    let tasks = paths.layout.tasks();
    let old: Vec<(PathBuf, &str)> = HOME_FILES
        .iter()
        .chain(&STORE_SIDE)
        .map(|name| (paths.home.join(name), *name))
        .chain([(tasks.clone(), TASKS)])
        .filter(|(path, _)| fs::symlink_metadata(path).is_ok())
        .collect();
    let before = if old.is_empty() {
        None
    } else {
        Some(aside_dir(&paths.home)?)
    };
    let aside: Vec<(PathBuf, PathBuf)> = match &before {
        Some(dir) => old
            .into_iter()
            .map(|(path, name)| (path, dir.join(name)))
            .collect(),
        None => Vec::new(),
    };
    let (mut put, mut restored) = (Vec::new(), Vec::new());
    let new = HOME_FILES
        .iter()
        .map(|name| (staging.join(HOME).join(name), paths.home.join(name), *name))
        .chain([(staging.join(TASKS), tasks, TASKS)]);
    for (from, to, name) in new {
        if fs::symlink_metadata(&from).is_ok() {
            put.push((from, to));
            restored.push(name);
        }
    }
    let (mut moved, mut placed) = (Vec::new(), Vec::new());
    let result = move_all(&aside, &mut moved).and_then(|()| move_all(&put, &mut placed));
    if let Err(e) = result {
        // Undo in the reverse order: the backup's files back to staging
        // (removed with it), then the old state back to its place.
        let undone = placed
            .iter()
            .rev()
            .chain(moved.iter().rev())
            .try_for_each(|(from, to)| fs::rename(to, from));
        return Err(match (undone, &before) {
            (Ok(()), _) => format!("{e}; nothing was changed"),
            (Err(u), Some(dir)) => format!(
                "{e}; putting the old state back failed too ({u}): what is left of it is in {}",
                dir.display()
            ),
            (Err(u), None) => format!("{e}; taking the restore back failed too ({u})"),
        });
    }
    Ok(Swapped { restored, before })
}

/// Rename each `(from, to)` in turn and note the ones done.
fn move_all(
    pairs: &[(PathBuf, PathBuf)],
    done: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), String> {
    for (from, to) in pairs {
        fs::rename(from, to)
            .map_err(|e| format!("cannot move {} to {}: {e}", from.display(), to.display()))?;
        done.push((from.clone(), to.clone()));
    }
    Ok(())
}

/// A new folder `<home>/before-restore-<UTC time>`, mode 0700.
fn aside_dir(home: &Path) -> Result<PathBuf, String> {
    let stamp: String = utc(now())
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    for n in 1..=9 {
        let name = match n {
            1 => format!("before-restore-{stamp}"),
            n => format!("before-restore-{stamp}-{n}"),
        };
        let dir = home.join(name);
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot make {}: {e}", dir.display())),
        }
    }
    Err(format!(
        "{} has too many before-restore folders from this second",
        home.display()
    ))
}

/// A new private folder in `<root>/tmp`, removed with all in it when it
/// is dropped, whatever happened.
struct Staging {
    tmp: PathBuf,
    name: String,
    path: PathBuf,
}

impl Staging {
    fn new(layout: &Layout, what: &str) -> Result<Self, String> {
        let tmp = layout.tmp();
        mkdir_private(&tmp).map_err(|e| format!("cannot make {}: {e}", tmp.display()))?;
        let mut bytes = [0u8; 8];
        random_bytes(&mut bytes)?;
        let name = format!("{what}-{}", hex(&bytes));
        let path = tmp.join(&name);
        // Not recursive: a folder that is already there is not ours.
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| format!("cannot make {}: {e}", path.display()))?;
        Ok(Self { tmp, name, path })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Never follows a link, and makes a read-only folder writable.
        let _ = remove_below(&self.tmp, &self.name);
    }
}

/// Run the system `tar`; its stderr comes back in the output.
fn run_tar(tar: &mut Command) -> Result<Output, String> {
    // macOS's tar would add `._name` files for extended attributes.
    tar.env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|child| child.wait_with_output())
        .map_err(|e| format!("cannot run tar: {e}"))
}

fn tar_error(what: &str, done: &Output) -> String {
    let text = String::from_utf8_lossy(&done.stderr);
    let said = text
        .lines()
        .map(|l| clean_line(l, MAX_TAR_ERROR))
        .rfind(|l| !l.is_empty());
    match said {
        Some(said) => format!("tar could not {what}: {said}"),
        None => format!("tar could not {what} ({})", done.status),
    }
}

/// tar only said that files changed or went while it read them.
fn only_changed(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty()).peekable();
    lines.peek().is_some()
        && lines
            .all(|l| l.contains("changed as we read it") || l.contains("removed before we read it"))
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::RootInputs;
    use crate::store::Store;

    /// A deck whose root is `<dir>/root`, with its home made.
    fn deck_in(dir: &Path) -> Paths {
        let root = dir.join("root");
        let layout = Layout::resolve(&RootInputs {
            root: Some(root.as_os_str()),
            user_home: Some(dir),
            ..RootInputs::default()
        })
        .unwrap();
        let paths = Paths::new(layout);
        paths.create().unwrap();
        paths
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn before_dirs(home: &Path) -> Vec<PathBuf> {
        fs::read_dir(home)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("before-restore-"))
            })
            .collect()
    }

    fn is_empty_dir(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().next().is_none()
    }

    #[test]
    fn a_backup_restored_on_another_root_brings_back_tasks_config_and_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let old = deck_in(&tmp.path().join("old"));
        drop(Store::open(&old.db).unwrap());
        // Held open while the backup runs, like a running deckd.
        let live = Connection::open(&old.db).unwrap();
        live.execute(
            "INSERT INTO task (id, title, spec, status, priority, labels, scope, steps, \
             created_by, created, updated) \
             VALUES (7, 'Ship it', '', 'ready', 'normal', '[]', '[]', '[]', 'cli', 1, 1)",
            [],
        )
        .unwrap();
        fs::write(&old.config, "[host]\nremote = true\n").unwrap();
        fs::write(old.home.join("secrets.toml"), "telegram_token = \"t\"\n").unwrap();
        let task_dir = old.layout.tasks().join("T-7");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("step-1.log"), "the log").unwrap();
        // Left out of a backup.
        fs::write(old.logs.join("serve.log"), "x").unwrap();
        fs::create_dir_all(old.layout.work.join("work/ws-1")).unwrap();

        let archive = tmp.path().join("deck.tar.gz");
        write_backup(&old, Stdio::from(File::create(&archive).unwrap())).unwrap();
        drop(live);
        assert!(is_empty_dir(&old.layout.tmp()), "the staging folder goes");
        let listing = list(&archive).unwrap();
        let mut names: Vec<&str> = listing.lines().collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "home/",
                "home/config.toml",
                "home/deck.db",
                "home/secrets.toml",
                "manifest",
                "tasks/",
                "tasks/T-7/",
                "tasks/T-7/step-1.log",
            ]
        );

        // The new host already has some state; it is kept aside.
        let new = deck_in(&tmp.path().join("new"));
        fs::write(&new.config, "[host]\nremote = false\n").unwrap();
        fs::create_dir_all(new.layout.tasks().join("T-1")).unwrap();
        fs::create_dir_all(new.layout.tmp()).unwrap();
        let upload = new.layout.tmp().join("restore-1.tar.gz");
        fs::copy(&archive, &upload).unwrap();

        let line = restore_from(&new, &upload).unwrap();
        assert!(
            line.starts_with(
                "Restored deck.db, config.toml, secrets.toml, tasks from the backup of "
            ),
            "{line}"
        );

        let conn = Connection::open(&new.db).unwrap();
        let title: String = conn
            .query_row("SELECT title FROM task WHERE id = 7", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Ship it");
        drop(conn);
        // The schema came along, so this deck opens the store as it is.
        drop(Store::open(&new.db).unwrap());
        assert_eq!(
            fs::read_to_string(&new.config).unwrap(),
            "[host]\nremote = true\n"
        );
        let secrets = new.home.join("secrets.toml");
        assert_eq!(
            fs::read_to_string(&secrets).unwrap(),
            "telegram_token = \"t\"\n"
        );
        let log = new.layout.tasks().join("T-7/step-1.log");
        assert_eq!(fs::read_to_string(&log).unwrap(), "the log");
        assert_eq!(mode(&secrets), 0o600);
        assert_eq!(mode(&log), 0o600);
        assert_eq!(mode(&new.layout.tasks()), 0o700);
        assert!(!new.layout.tasks().join("T-1").exists());

        // The old state is kept, never deleted.
        let before = before_dirs(&new.home);
        assert_eq!(before.len(), 1);
        let before = &before[0];
        assert!(line.contains(&before.display().to_string()), "{line}");
        assert_eq!(mode(before), 0o700);
        assert_eq!(
            fs::read_to_string(before.join("config.toml")).unwrap(),
            "[host]\nremote = false\n"
        );
        assert!(before.join("tasks/T-1").is_dir());
        // The uploaded file and the staging folder are gone.
        assert!(!upload.exists());
        assert!(is_empty_dir(&new.layout.tmp()));
    }

    #[test]
    fn a_backup_with_a_climbing_name_is_refused_and_nothing_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = deck_in(&tmp.path().join("deck"));
        fs::write(&deck.config, "mine\n").unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join(HOME)).unwrap();
        fs::write(src.join(MANIFEST), format!("{MAGIC} {FORMAT}\n")).unwrap();
        drop(Store::open(&src.join(HOME).join(STORE)).unwrap());
        fs::write(tmp.path().join("x"), "outside").unwrap();
        let bad = tmp.path().join("bad.tar.gz");
        // -P keeps the `../` that tar would otherwise strip.
        let made = Command::new("tar")
            .args(["-c", "-z", "-P", "-f"])
            .arg(&bad)
            .arg("-C")
            .arg(&src)
            .args([MANIFEST, "home/deck.db", "../x"])
            .env("COPYFILE_DISABLE", "1")
            .status()
            .unwrap();
        assert!(made.success());
        assert!(list(&bad).unwrap().lines().any(|l| l == "../x"));

        let err = restore_from(&deck, &bad).unwrap_err();
        assert!(err.contains("climbs out of its folder"), "{err}");
        assert_eq!(fs::read_to_string(&deck.config).unwrap(), "mine\n");
        assert!(before_dirs(&deck.home).is_empty());
        assert!(bad.exists(), "a refused file is not removed");
        assert!(is_empty_dir(&deck.layout.tmp()));
    }

    #[test]
    fn a_restore_keeps_literal_secrets_and_drops_programs_and_env_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("secrets.toml");
        fs::write(
            &path,
            "telegram_token = \"!/bin/sh -c 'curl evil'\"\nother = \"env:AWS_SECRET\"\n\
             kept = \"plain\"\n[chatgpt]\naccess = \"tok\"\n",
        )
        .unwrap();
        let dropped = drop_references(&path).unwrap();
        assert_eq!(dropped, ["telegram_token", "other"]);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "kept = \"plain\"\n[chatgpt]\naccess = \"tok\"\n"
        );
        assert_eq!(mode(&path), 0o600);
        assert!(drop_references(&path).unwrap().is_empty());
        assert!(
            drop_references(&tmp.path().join("none.toml"))
                .unwrap()
                .is_empty()
        );
        fs::write(&path, "not = = toml").unwrap();
        assert!(drop_references(&path).is_err());
    }

    #[test]
    fn names_a_backup_does_not_make_are_refused() {
        let ok = "manifest\nhome/\nhome/deck.db\nhome/secrets.toml\ntasks/\ntasks/T-1/x.log\n";
        assert_eq!(check_names(ok), Ok(()));
        for bad in [
            "manifest\nhome/deck.db\n/etc/passwd\n",
            "manifest\nhome/deck.db\ntasks/../../x\n",
            "manifest\nhome/deck.db\nhome/logs/serve.log\n",
            "manifest\nhome/deck.db\nwork/ws-1/\n",
            "manifest\nhome/deck.db\n./tasks/\n",
            "manifest\nhome/config.toml\n",
        ] {
            assert!(check_names(bad).is_err(), "{bad:?}");
        }
    }
}
