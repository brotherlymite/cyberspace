//! File sync between the laptop and the host (SPEC 9).
//!
//! This crate decides what never leaves the laptop, so it is strict:
//!
//! - [`build_policy`] makes the ignore rules of a sync session: the repo's
//!   own ignores, dependency folders, secrets (always on), and the user's
//!   own extras and exceptions. [`Policy::is_ignored`] previews them.
//! - [`scan_secrets`] warns about secrets in files that will sync.
//! - [`runs_on_laptop`] names files that can run code on the laptop.
//! - [`SyncEngine`] creates and drives sync sessions. [`Mutagen`] is the
//!   one engine. A [`SessionKey`] ties each session to its workspace, host
//!   and folders, so a session made for another host is never resumed or
//!   flushed. [`ensure`] keeps a workspace's session in line with its
//!   settings, [`SessionStatus::badge`] says how it is doing, and
//!   [`resolve`] with [`remove_on_laptop`] settles a conflict.
//! - [`filter_seed`] and [`unpack_seed`] carry the project seed to the
//!   host (SPEC 10.2).

mod conflict;
mod engine;
mod laptop;
mod mutagen;
mod policy;
mod secrets;
mod seed;
mod translate;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub use conflict::{Removal, remove_on_laptop, resolve};
pub use engine::{
    Act, Badge, Conflict, Endpoint, Ensured, Halt, HostKey, Pick, SessionId, SessionKey,
    SessionSpec, SessionStatus, Side, Step, SyncEngine, SyncMode, bootstrap_steps, ensure, ids,
    needs_rebuild, rebuild, run_bootstrap,
};
pub use laptop::runs_on_laptop;
pub use mutagen::Mutagen;
pub use policy::{Ecosystem, Policy, PolicyOptions, UserSyncConfig, build_policy};
pub use secrets::{Finding, MAX_SCAN_FILE, scan_secrets};
pub use seed::{
    MAX_SEED_BYTES, MAX_SEED_ENTRIES, SeedCount, SeedLimits, empty_seed, filter_seed, unpack_seed,
};

/// Everything that can go wrong in this crate.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("{} is not a folder", .0.display())]
    NotDir(PathBuf),
    #[error("cannot read or write {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{} is larger than {limit} bytes", path.display())]
    TooLarge { path: PathBuf, limit: u64 },
    #[error("bad sync.ignore pattern {pattern:?}: {reason}")]
    Ignore { pattern: String, reason: String },
    #[error("bad sync.allow path {path:?}: {reason}")]
    Allow { path: String, reason: &'static str },
    #[error("cannot build the ignore rules: {0}")]
    Rules(String),
    #[error(transparent)]
    Id(#[from] deck_proto::IdError),
    #[error("bad sync endpoint {value:?}: {reason}")]
    Endpoint { value: String, reason: &'static str },
    #[error("cannot run {}: {source}", program.display())]
    Spawn { program: PathBuf, source: io::Error },
    #[error("mutagen {command} failed: {detail}")]
    Mutagen { command: String, detail: String },
    #[error("cannot read the mutagen session list: {0}")]
    Parse(String),
    #[error("the sync session of {workspace} stopped: {halt}. Rebuild it to go on")]
    Halted { workspace: String, halt: Halt },
    #[error(
        "the sync settings of {workspace} changed, but it has {conflicts} conflicts: \
         resolve them first"
    )]
    ConflictsBlockRebuild { workspace: String, conflicts: u64 },
    #[error("bad path {path:?}: {reason}")]
    BadPath { path: String, reason: &'static str },
    #[error("cannot read or write the seed archive: {0}")]
    Tar(#[source] io::Error),
    #[error("the seed entry {path:?} is refused: {reason}")]
    SeedEntry { path: String, reason: &'static str },
    #[error("the seed holds more than {limit} {what}")]
    SeedLimit { what: &'static str, limit: u64 },
}

impl SyncError {
    fn io(path: &Path, source: io::Error) -> Self {
        SyncError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Bytes as lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 0xf)]));
    }
    out
}

/// Read a small regular file as text.
///
/// `Ok(None)` when the file does not exist or is not a regular file (a
/// folder, a FIFO, a device), so a hostile repo cannot make the deck block
/// on a read. Symbolic links are followed.
pub(crate) fn read_small(path: &Path, limit: u64) -> Result<Option<String>, SyncError> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(SyncError::io(path, e)),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let too_large = || SyncError::TooLarge {
        path: path.to_path_buf(),
        limit,
    };
    if meta.len() > limit {
        return Err(too_large());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    fs::File::open(path)
        .and_then(|f| f.take(limit + 1).read_to_end(&mut buf))
        .map_err(|e| SyncError::io(path, e))?;
    if buf.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Join a relative folder path and an entry name with `/`.
pub(crate) fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Folder entries sorted by name, so every walk is deterministic.
pub(crate) fn sorted_entries(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}
