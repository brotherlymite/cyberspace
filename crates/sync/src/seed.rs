//! The project seed (SPEC 10.2): the default branch as a tar stream from
//! the laptop, unpacked into a folder on the host.
//!
//! [`filter_seed`] rewrites the output of `git archive` on the laptop. It
//! keeps what the sync rules let through, and only files, folders and links
//! that stay inside the tree, with plain modes and no owner names.
//! [`unpack_seed`] writes such a stream with strict checks, so a bad stream
//! never writes outside its folder.
//!
//! Both read the tar headers one by one ("raw"), so long names and pax
//! records have a size limit and are never read whole into memory.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use deck_proto::text::clean_line;
use serde::Serialize;
use tar::{EntryType, Header, PaxExtensions};

use crate::SyncError;

/// The most file bytes a seed holds by default: 2 GiB.
pub const MAX_SEED_BYTES: u64 = 2 << 30;
/// The most entries (files, folders and links) a seed holds by default.
pub const MAX_SEED_ENTRIES: u64 = 200_000;

/// The longest path or link target in a seed.
const MAX_PATH: usize = 4096;
/// The largest pax record kept.
const MAX_PAX: u64 = 64 * 1024;
/// The longest entry path shown in an error.
const MAX_SHOWN: usize = 300;
/// A tar block.
const BLOCK: usize = 512;
/// The most zero bytes taken after the first end block: the second end
/// block, and padding up to a 10 KiB tar record.
const MAX_END: usize = 20 * BLOCK;

/// What [`unpack_seed`] accepts at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedLimits {
    /// File bytes, summed over all files.
    pub max_bytes: u64,
    /// Entries: files, folders and links.
    pub max_entries: u64,
}

impl Default for SeedLimits {
    fn default() -> Self {
        SeedLimits {
            max_bytes: MAX_SEED_BYTES,
            max_entries: MAX_SEED_ENTRIES,
        }
    }
}

/// How much a seed holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct SeedCount {
    /// Files and links.
    pub files: u64,
    /// Bytes in the files.
    pub bytes: u64,
}

/// Rewrite the tar stream of `git archive` from `input` into `out`.
///
/// It keeps an entry only when `keep(path, is_dir)` says so (the sync
/// policy: `!policy.is_ignored(path, is_dir)`), and drops everything inside
/// a folder it drops. Only regular files, folders and links whose target
/// stays inside the tree pass; files get mode 0644 or 0755, folders 0755,
/// and no entry has an owner name. Paths that are not UTF-8 stay out.
pub fn filter_seed<R: Read, W: Write>(
    input: R,
    keep: impl Fn(&str, bool) -> bool,
    out: W,
) -> Result<SeedCount, SyncError> {
    let mut builder = tar::Builder::new(out);
    let mut dropped = BTreeSet::new();
    let mut count = SeedCount::default();
    each_member(input, u64::MAX, |member, data| {
        let Ok(path) = rel_path(&member.path) else {
            return Ok(());
        };
        if inside_any(&dropped, path) {
            return Ok(());
        }
        let written = match member.kind {
            Kind::Dir => {
                if !keep(path, true) {
                    dropped.insert(path.to_owned());
                    return Ok(());
                }
                let mut header = new_header(EntryType::Directory, 0o755, 0, member.mtime);
                builder.append_data(&mut header, path, io::empty())
            }
            Kind::File { exec } => {
                if !keep(path, false) {
                    return Ok(());
                }
                let mode = if exec { 0o755 } else { 0o644 };
                let mut header = new_header(EntryType::Regular, mode, member.size, member.mtime);
                count.files += 1;
                count.bytes = count.bytes.saturating_add(member.size);
                builder.append_data(&mut header, path, Exact::new(data, member.size))
            }
            Kind::Link(target) => {
                let Ok(target) = std::str::from_utf8(&target) else {
                    return Ok(());
                };
                if !keep(path, false) || !link_inside(path, target) {
                    return Ok(());
                }
                let mut header = new_header(EntryType::Symlink, 0o777, 0, member.mtime);
                count.files += 1;
                builder.append_link(&mut header, path, target)
            }
            Kind::Other(_) => return Ok(()),
        };
        written.map_err(SyncError::Tar)
    })?;
    builder.finish().map_err(SyncError::Tar)?;
    Ok(count)
}

/// Write a seed with no entries, for a folder with no commit to seed from
/// (a repo with no commits yet, or a folder that is not a git repo). Its
/// files reach the host with the first sync instead.
pub fn empty_seed(out: impl Write) -> Result<(), SyncError> {
    tar::Builder::new(out)
        .into_inner()
        .map(drop)
        .map_err(SyncError::Tar)
}

/// Unpack a seed tar stream into `dest`, which it replaces.
///
/// The stream is written into a new sibling folder first (mode 0700), and
/// moved to `dest` only when every entry passed and the stream ended with
/// tar's end blocks, so a refused or cut stream leaves `dest` as it was.
/// An existing `dest` folder is moved aside and removed after the new one
/// is in place.
///
/// Refused: absolute paths, `.` or `..` parts, paths that are not UTF-8,
/// hard links, devices and other special entries, links whose target
/// leaves the tree, an entry under a link, a path named twice, more bytes
/// or entries than `limits` allow, and a stream without its end blocks
/// (the sender stopped or the connection broke).
pub fn unpack_seed(
    mut input: impl Read,
    dest: &Path,
    limits: &SeedLimits,
) -> Result<SeedCount, SyncError> {
    let parent = match (dest.parent(), dest.file_name()) {
        (Some(parent), Some(_)) if !parent.as_os_str().is_empty() => parent,
        _ => {
            return Err(SyncError::BadPath {
                path: dest.display().to_string(),
                reason: "the seed folder needs a parent folder",
            });
        }
    };
    let staging = tempfile::Builder::new()
        .prefix(".seed-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|e| SyncError::io(parent, e))?;
    let root = staging.path();
    let mut count = SeedCount::default();
    each_member(&mut input, limits.max_entries, |member, data| {
        let path = rel_path(&member.path).map_err(|reason| refuse(&member.path, reason))?;
        match member.kind {
            Kind::Other(reason) => Err(refuse(&member.path, reason)),
            Kind::Dir => {
                let at = make_parents(root, path)?;
                match fs::symlink_metadata(&at) {
                    Ok(meta) if meta.is_dir() => Ok(()),
                    Ok(_) => Err(refuse(&member.path, "the archive names this path twice")),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => DirBuilder::new()
                        .mode(0o755)
                        .create(&at)
                        .map_err(|e| SyncError::io(&at, e)),
                    Err(e) => Err(SyncError::io(&at, e)),
                }
            }
            Kind::File { exec } => {
                count.bytes = count
                    .bytes
                    .checked_add(member.size)
                    .filter(|total| *total <= limits.max_bytes)
                    .ok_or(SyncError::SeedLimit {
                        what: "bytes",
                        limit: limits.max_bytes,
                    })?;
                let at = make_parents(root, path)?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(if exec { 0o755 } else { 0o644 })
                    .open(&at)
                    .map_err(|e| match e.kind() {
                        io::ErrorKind::AlreadyExists => {
                            refuse(&member.path, "the archive names this path twice")
                        }
                        _ => SyncError::io(&at, e),
                    })?;
                io::copy(&mut Exact::new(data, member.size), &mut file)
                    .map_err(|e| SyncError::io(&at, e))?;
                count.files += 1;
                Ok(())
            }
            Kind::Link(target) => {
                let target = std::str::from_utf8(&target)
                    .ok()
                    .filter(|target| link_inside(path, target))
                    .ok_or_else(|| refuse(&member.path, "the link points outside the folder"))?;
                let at = make_parents(root, path)?;
                std::os::unix::fs::symlink(target, &at).map_err(|e| match e.kind() {
                    io::ErrorKind::AlreadyExists => {
                        refuse(&member.path, "the archive names this path twice")
                    }
                    _ => SyncError::io(&at, e),
                })?;
                count.files += 1;
                Ok(())
            }
        }
    })?;
    check_end(&mut input)?;
    replace_dir(staging, dest, parent)?;
    Ok(count)
}

/// What follows the first end block, which the tar reader took. A stream
/// cut between two entries reads like a whole archive to it; only the
/// second end block tells the two apart.
fn check_end(input: &mut impl Read) -> Result<(), SyncError> {
    let mut rest = Vec::with_capacity(BLOCK);
    input
        .take(MAX_END as u64 + 1)
        .read_to_end(&mut rest)
        .map_err(SyncError::Tar)?;
    if rest.len() < BLOCK {
        return Err(bad_archive(
            "the archive ends early: the sender stopped or the connection broke",
        ));
    }
    if rest.len() > MAX_END || rest.iter().any(|b| *b != 0) {
        return Err(bad_archive("the archive has data after its end"));
    }
    Ok(())
}

/// Put the folder `staging` in place of `dest`.
fn replace_dir(staging: tempfile::TempDir, dest: &Path, parent: &Path) -> Result<(), SyncError> {
    match fs::symlink_metadata(dest) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::rename(staging.path(), dest).map_err(|e| SyncError::io(dest, e))?;
        }
        Err(e) => return Err(SyncError::io(dest, e)),
        Ok(meta) if !meta.is_dir() => {
            return Err(SyncError::BadPath {
                path: dest.display().to_string(),
                reason: "it exists and is not a folder",
            });
        }
        Ok(_) => {
            // An empty folder that the old seed replaces in one rename.
            let old = tempfile::Builder::new()
                .prefix(".seed-old-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(parent)
                .map_err(|e| SyncError::io(parent, e))?;
            fs::rename(dest, old.path()).map_err(|e| SyncError::io(dest, e))?;
            if let Err(e) = fs::rename(staging.path(), dest) {
                // Put the old seed back; the new one goes with `staging`.
                let _ = fs::rename(old.path(), dest);
                return Err(SyncError::io(dest, e));
            }
            // The new seed is in place; a failed cleanup only leaves the old
            // copy in a hidden sibling folder.
            let _ = old.close();
        }
    }
    // The folder now lives at `dest`; nothing is left to remove.
    let _ = staging.keep();
    Ok(())
}

/// A tar member after its extension headers.
struct Member {
    path: Vec<u8>,
    kind: Kind,
    size: u64,
    mtime: u64,
}

enum Kind {
    File {
        exec: bool,
    },
    Dir,
    Link(Vec<u8>),
    /// Anything else, with the reason it is refused.
    Other(&'static str),
}

/// Extension headers waiting for the member they describe.
#[derive(Default)]
struct Pending {
    name: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    pax: Option<Vec<u8>>,
}

/// Call `visit` with each file, folder, link or other member of a tar
/// stream, in order, after applying GNU long names and pax records.
/// Global pax headers count as entries and are skipped.
fn each_member<R: Read>(
    input: R,
    max_entries: u64,
    mut visit: impl FnMut(Member, &mut tar::Entry<'_, R>) -> Result<(), SyncError>,
) -> Result<(), SyncError> {
    let mut archive = tar::Archive::new(input);
    let mut pending = Pending::default();
    let mut entries = 0u64;
    for entry in archive.entries().map_err(SyncError::Tar)?.raw(true) {
        let mut entry = entry.map_err(SyncError::Tar)?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() {
            let name = read_ext(&mut entry, MAX_PATH as u64 + 1)?;
            set_once(&mut pending.name, trim_nul(name))?;
            continue;
        }
        if kind.is_gnu_longlink() {
            let link = read_ext(&mut entry, MAX_PATH as u64 + 1)?;
            set_once(&mut pending.link, trim_nul(link))?;
            continue;
        }
        if kind.is_pax_local_extensions() {
            let pax = read_ext(&mut entry, MAX_PAX)?;
            set_once(&mut pending.pax, pax)?;
            continue;
        }
        entries += 1;
        if entries > max_entries {
            return Err(SyncError::SeedLimit {
                what: "entries",
                limit: max_entries,
            });
        }
        if kind.is_pax_global_extensions() {
            continue;
        }
        let member = member(&entry, std::mem::take(&mut pending))?;
        visit(member, &mut entry)?;
    }
    if pending.name.is_some() || pending.link.is_some() || pending.pax.is_some() {
        return Err(bad_archive("the archive ends after an extension header"));
    }
    Ok(())
}

fn member<R: Read>(entry: &tar::Entry<'_, R>, pending: Pending) -> Result<Member, SyncError> {
    let header = entry.header();
    let mut path = pending
        .name
        .unwrap_or_else(|| header.path_bytes().into_owned());
    let mut link = pending.link;
    if let Some(pax) = &pending.pax {
        for record in PaxExtensions::new(pax) {
            let record = record.map_err(SyncError::Tar)?;
            match record.key_bytes() {
                b"path" => path = record.value_bytes().to_vec(),
                b"linkpath" => link = Some(record.value_bytes().to_vec()),
                // In raw mode the header size is the one used, so a pax size
                // that differs would split the stream in the wrong place.
                b"size" => {
                    let size = record.value().ok().and_then(|v| v.parse::<u64>().ok());
                    if size != Some(entry.size()) {
                        return Err(bad_archive("a pax size is not supported"));
                    }
                }
                _ => {}
            }
        }
    }
    let kind = match header.entry_type() {
        EntryType::Regular => Kind::File {
            exec: header.mode().unwrap_or(0o644) & 0o111 != 0,
        },
        EntryType::Directory => Kind::Dir,
        EntryType::Symlink => {
            match link.or_else(|| header.link_name_bytes().map(|l| l.into_owned())) {
                Some(target) => Kind::Link(target),
                None => Kind::Other("the link has no target"),
            }
        }
        EntryType::Link => Kind::Other("hard links are not allowed"),
        _ => Kind::Other("only files, folders and links are allowed"),
    };
    Ok(Member {
        path,
        kind,
        size: entry.size(),
        mtime: header.mtime().unwrap_or(0),
    })
}

/// Read a long name or pax record of at most `limit` bytes.
fn read_ext<R: Read>(entry: &mut tar::Entry<'_, R>, limit: u64) -> Result<Vec<u8>, SyncError> {
    if entry.size() > limit {
        return Err(bad_archive("a long name or pax record is too long"));
    }
    let mut buf = Vec::with_capacity(usize::try_from(entry.size()).unwrap_or(0));
    entry.read_to_end(&mut buf).map_err(SyncError::Tar)?;
    Ok(buf)
}

fn set_once(slot: &mut Option<Vec<u8>>, value: Vec<u8>) -> Result<(), SyncError> {
    if slot.replace(value).is_some() {
        return Err(bad_archive(
            "two extension headers of one kind for one entry",
        ));
    }
    Ok(())
}

fn trim_nul(mut bytes: Vec<u8>) -> Vec<u8> {
    if let Some(end) = bytes.iter().position(|b| *b == 0) {
        bytes.truncate(end);
    }
    bytes
}

/// An entry path as a relative path: UTF-8, not absolute, no empty, `.` or
/// `..` parts. One trailing `/` (a folder) is dropped.
fn rel_path(raw: &[u8]) -> Result<&str, &'static str> {
    let text = std::str::from_utf8(raw).map_err(|_| "the path is not UTF-8")?;
    let text = text.strip_suffix('/').unwrap_or(text);
    if text.is_empty() || text.len() > MAX_PATH {
        return Err("the path is empty or too long");
    }
    if text.starts_with('/') {
        return Err("the path is absolute");
    }
    if text
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("the path holds an empty, . or .. part");
    }
    Ok(text)
}

/// Whether a link at `link` (a checked relative path) with this target
/// stays inside the tree. The target is relative, its `..` parts all come
/// first, and they climb no higher than the link's own folder chain. A
/// `..` after a name is refused, because that name may itself be a link.
pub(crate) fn link_inside(link: &str, target: &str) -> bool {
    if target.is_empty() || target.len() > MAX_PATH || target.starts_with('/') {
        return false;
    }
    let mut depth = link.matches('/').count();
    let mut named = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if named || depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => named = true,
        }
    }
    true
}

/// Whether `path` is inside one of the `folders`.
fn inside_any(folders: &BTreeSet<String>, path: &str) -> bool {
    path.match_indices('/')
        .any(|(at, _)| folders.contains(&path[..at]))
}

/// Make the missing folders above `path` in `root`, and return where
/// `path` goes. A link or a file on the way is refused, so nothing is ever
/// written through a link.
fn make_parents(root: &Path, path: &str) -> Result<std::path::PathBuf, SyncError> {
    let mut at = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        if parts.peek().is_none() {
            break;
        }
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(refuse(
                    path.as_bytes(),
                    "a folder on its way is a link or a file",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => DirBuilder::new()
                .mode(0o755)
                .create(&at)
                .map_err(|e| SyncError::io(&at, e))?,
            Err(e) => return Err(SyncError::io(&at, e)),
        }
    }
    Ok(at)
}

fn new_header(kind: EntryType, mode: u32, size: u64, mtime: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(size);
    header.set_mtime(mtime);
    header.set_uid(0);
    header.set_gid(0);
    header
}

fn refuse(path: &[u8], reason: &'static str) -> SyncError {
    SyncError::SeedEntry {
        path: clean_line(&String::from_utf8_lossy(path), MAX_SHOWN),
        reason,
    }
}

fn bad_archive(reason: &'static str) -> SyncError {
    SyncError::Tar(io::Error::new(io::ErrorKind::InvalidData, reason))
}

/// A reader that gives exactly `left` bytes, and fails when the stream ends
/// sooner, so a cut archive never yields a short file.
struct Exact<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Exact<R> {
    fn new(inner: R, left: u64) -> Self {
        Exact { inner, left }
    }
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let max = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive ends inside a file",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_targets() {
        for (link, target) in [
            ("l", "a"),
            ("l", "./a"),
            ("l", "a/b/"),
            ("l", "."),
            ("d/l", ".."),
            ("d/l", "../x"),
            ("a/b/l", "../../x/y"),
            ("a/b/l", "../c"),
        ] {
            assert!(link_inside(link, target), "{link} -> {target} stays inside");
        }
        for (link, target) in [
            ("l", ".."),
            ("l", "../x"),
            ("d/l", "../../x"),
            ("l", "/etc/passwd"),
            ("l", ""),
            ("a/b/l", "x/../../.."),
            // `deep` may be a link to the root; `..` after it would leave.
            ("l", "a/deep/.."),
        ] {
            assert!(!link_inside(link, target), "{link} -> {target} leaves");
        }
    }

    #[test]
    fn entry_paths() {
        assert_eq!(rel_path(b"a/b.txt"), Ok("a/b.txt"));
        assert_eq!(rel_path(b"a/b/"), Ok("a/b"));
        for bad in [
            &b""[..],
            b"/",
            b"/etc/passwd",
            b"../x",
            b"a/../x",
            b"./a",
            b"a//b",
            b"a/./b",
            b"\xff",
        ] {
            assert!(rel_path(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn folders_drop_what_is_inside() {
        let set = BTreeSet::from(["node_modules".to_owned(), "a/b".to_owned()]);
        assert!(inside_any(&set, "node_modules/x/y.js"));
        assert!(inside_any(&set, "a/b/c"));
        assert!(!inside_any(&set, "a/bc"));
        assert!(!inside_any(&set, "node_modules"));
    }

    /// A tar stream built header by header, so it can hold what a normal
    /// writer refuses: absolute paths, `..`, hard links, devices.
    struct RawTar(tar::Builder<Vec<u8>>);

    impl RawTar {
        fn new() -> Self {
            RawTar(tar::Builder::new(Vec::new()))
        }

        fn entry(mut self, kind: EntryType, name: &[u8], link: &[u8], data: &[u8]) -> Self {
            let mut header = Header::new_gnu();
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link);
            header.set_entry_type(kind);
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_uid(0);
            header.set_gid(0);
            header.set_cksum();
            self.0.append(&header, data).unwrap();
            self
        }

        fn file(self, name: &str, data: &str) -> Self {
            self.entry(EntryType::Regular, name.as_bytes(), b"", data.as_bytes())
        }

        fn link(self, name: &str, target: &str) -> Self {
            self.entry(EntryType::Symlink, name.as_bytes(), target.as_bytes(), b"")
        }

        fn bytes(self) -> Vec<u8> {
            self.0.into_inner().unwrap()
        }
    }

    /// The entries of a tar stream: path, type byte, mode, link target.
    fn list(tar: &[u8]) -> Vec<(String, u8, u32, String)> {
        let mut archive = tar::Archive::new(tar);
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let h = e.header();
                assert_eq!(h.username_bytes(), Some(&b""[..]));
                assert_eq!(h.groupname_bytes(), Some(&b""[..]));
                assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (0, 0));
                (
                    String::from_utf8(e.path_bytes().into_owned()).unwrap(),
                    h.entry_type().as_byte(),
                    h.mode().unwrap(),
                    e.link_name_bytes()
                        .map(|l| String::from_utf8(l.into_owned()).unwrap())
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    #[test]
    fn the_filter_keeps_only_safe_allowed_entries() {
        let long = format!("deep/{}/file.txt", "n".repeat(120));
        let input = RawTar::new()
            .entry(
                EntryType::XGlobalHeader,
                b"pax_global_header",
                b"",
                b"52 comment=0123\n",
            )
            .entry(EntryType::Directory, b"src/", b"", b"")
            .file("src/main.rs", "fn main() {}\n")
            .entry(EntryType::Regular, b"run.sh", b"", b"#!/bin/sh\n")
            .file(".env", "TOKEN=x\n")
            .entry(EntryType::Directory, b"node_modules/", b"", b"")
            .file("node_modules/x.js", "x\n")
            .link("inside", "src/main.rs")
            .link("escape", "../../etc/passwd")
            .entry(EntryType::Link, b"hard", b"src/main.rs", b"")
            .entry(EntryType::Fifo, b"pipe", b"", b"")
            .entry(EntryType::Regular, b"bad\xff.txt", b"", b"x")
            .bytes();
        // A long path the way the tar writer spells it: a GNU long name.
        let mut builder = tar::Builder::new(input[..input.len() - 1024].to_vec());
        let mut header = new_header(EntryType::Regular, 0o755, 3, 0);
        builder
            .append_data(&mut header, &long, &b"abc"[..])
            .unwrap();
        let input = builder.into_inner().unwrap();

        let mut out = Vec::new();
        let count = filter_seed(
            &input[..],
            |path, _| path != ".env" && path != "node_modules",
            &mut out,
        )
        .unwrap();
        assert_eq!(
            count,
            SeedCount {
                files: 4,
                bytes: 13 + 10 + 3
            }
        );
        let entries = list(&out);
        let names: Vec<&str> = entries.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(
            names,
            ["src", "src/main.rs", "run.sh", "inside", long.as_str()]
        );
        assert_eq!(entries[0].1, b'5');
        assert_eq!(entries[0].2, 0o755);
        assert_eq!(entries[1].2, 0o644);
        assert_eq!(entries[3].3, "src/main.rs");
        assert_eq!(entries[4].2, 0o755);
    }

    #[test]
    fn a_filtered_seed_unpacks() {
        let input = RawTar::new()
            .entry(EntryType::Directory, b"a/", b"", b"")
            .file("a/b.txt", "hello\n")
            .entry(EntryType::Regular, b"a/c/run.sh", b"", b"#!/bin/sh\n")
            .link("a/link", "b.txt")
            .link("top", "a/c")
            .bytes();
        let mut seed = Vec::new();
        filter_seed(&input[..], |_, _| true, &mut seed).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("seed");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("stale.txt"), "old\n").unwrap();

        let count = unpack_seed(&seed[..], &dest, &SeedLimits::default()).unwrap();
        assert_eq!(
            count,
            SeedCount {
                files: 4,
                bytes: 16
            }
        );
        assert_eq!(fs::read_to_string(dest.join("a/b.txt")).unwrap(), "hello\n");
        assert_eq!(fs::read_to_string(dest.join("a/link")).unwrap(), "hello\n");
        assert_eq!(fs::read_link(dest.join("top")).unwrap(), Path::new("a/c"));
        assert!(!dest.join("stale.txt").exists(), "the old seed is replaced");
        let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("."), 0o700);
        assert_eq!(mode("a/b.txt") & 0o111, 0);
        // Only the new seed is left in the parent folder.
        let left: Vec<_> = fs::read_dir(parent.path()).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn bad_streams_are_refused_and_leave_the_old_seed() {
        let limits = SeedLimits::default();
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("absolute", RawTar::new().file("/tmp/evil", "x").bytes()),
            ("dot-dot", RawTar::new().file("../x", "x").bytes()),
            (
                "inner dot-dot",
                RawTar::new().file("a/../../x", "x").bytes(),
            ),
            (
                "hard link",
                RawTar::new()
                    .file("a", "x")
                    .entry(EntryType::Link, b"b", b"a", b"")
                    .bytes(),
            ),
            (
                "escaping link",
                RawTar::new().link("l", "../../etc").bytes(),
            ),
            ("absolute link", RawTar::new().link("l", "/etc").bytes()),
            (
                "write through a link",
                RawTar::new()
                    .entry(EntryType::Directory, b"sub/", b"", b"")
                    .link("l", "sub")
                    .file("l/x", "x")
                    .bytes(),
            ),
            ("twice", RawTar::new().file("a", "x").file("a", "y").bytes()),
            (
                "device",
                RawTar::new()
                    .entry(EntryType::Char, b"tty", b"", b"")
                    .bytes(),
            ),
            (
                "long name too long",
                RawTar::new()
                    .entry(EntryType::GNULongName, b"././@LongLink", b"", &[b'a'; 5000])
                    .file("x", "x")
                    .bytes(),
            ),
            (
                "cut inside a file",
                RawTar::new().file("a", "0123456789").bytes()[..515].to_vec(),
            ),
            (
                "cut between two entries",
                RawTar::new().file("a", "x").file("b", "y").bytes()[..2 * BLOCK].to_vec(),
            ),
            (
                "cut inside the end blocks",
                RawTar::new().file("a", "x").bytes()[..3 * BLOCK].to_vec(),
            ),
            ("nothing at all", Vec::new()),
            (
                "data after the end",
                [RawTar::new().file("a", "x").bytes(), vec![1; BLOCK]].concat(),
            ),
        ];
        for (name, tar) in cases {
            let parent = tempfile::tempdir().unwrap();
            let dest = parent.path().join("seed");
            fs::create_dir(&dest).unwrap();
            fs::write(dest.join("old.txt"), "old\n").unwrap();
            let result = unpack_seed(&tar[..], &dest, &limits);
            assert!(result.is_err(), "{name}: {result:?}");
            assert!(dest.join("old.txt").is_file(), "{name}: the old seed stays");
            assert_eq!(
                fs::read_dir(parent.path()).unwrap().count(),
                1,
                "{name}: nothing is left beside it"
            );
            assert!(!parent.path().join("x").exists() && !parent.path().join("evil").exists());
        }
    }

    #[test]
    fn an_empty_seed_unpacks_to_an_empty_folder() {
        let mut seed = Vec::new();
        empty_seed(&mut seed).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("seed");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("old.txt"), "old\n").unwrap();
        let count = unpack_seed(&seed[..], &dest, &SeedLimits::default()).unwrap();
        assert_eq!(count, SeedCount::default());
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    }

    #[test]
    fn limits_hold() {
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("seed");
        let five = (0..5)
            .fold(RawTar::new(), |t, i| t.file(&format!("f{i}"), "12345"))
            .bytes();
        let few = SeedLimits {
            max_entries: 4,
            ..SeedLimits::default()
        };
        let err = unpack_seed(&five[..], &dest, &few).unwrap_err();
        assert!(
            matches!(
                err,
                SyncError::SeedLimit {
                    what: "entries",
                    ..
                }
            ),
            "{err}"
        );
        let small = SeedLimits {
            max_bytes: 24,
            ..SeedLimits::default()
        };
        let err = unpack_seed(&five[..], &dest, &small).unwrap_err();
        assert!(
            matches!(err, SyncError::SeedLimit { what: "bytes", .. }),
            "{err}"
        );
        assert!(!dest.exists());
        let exact = SeedLimits {
            max_bytes: 25,
            max_entries: 5,
        };
        assert_eq!(
            unpack_seed(&five[..], &dest, &exact).unwrap(),
            SeedCount {
                files: 5,
                bytes: 25
            }
        );
        assert_eq!(MAX_SEED_BYTES, 2 * 1024 * 1024 * 1024);
        assert_eq!(SeedLimits::default().max_entries, 200_000);
    }
}
