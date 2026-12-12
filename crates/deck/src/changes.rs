//! A task's baseline and the diff against it, for hosts with no git
//! (SPEC 15.5). Both cover the synced files only: the sync policy of the
//! workdir decides, so secrets, dependency and build folders and `.git`
//! never get in. Files larger than [`MAX_FILE`] and symbolic links are left
//! out, and no link is ever followed.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

use deck_sync::{Policy, PolicyOptions, build_policy};
use nix::errno::Errno;
use nix::fcntl::OFlag;
use similar::TextDiff;

/// The largest file in a baseline and a diff.
pub const MAX_FILE: u64 = 1 << 20;
/// How long the diff of one file may take before it gets coarser.
const DIFF_TIMEOUT: Duration = Duration::from_secs(1);

/// The diff of a workdir against its baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    /// A unified diff, at most `max_bytes` long, cut at a line end.
    pub text: String,
    /// How many files changed, counted in full even when `text` is cut.
    pub files: usize,
    /// Whether `text` was cut.
    pub truncated: bool,
}

/// Copies the workdir's synced files to `dest` (folders 0700, files 0600),
/// replacing what was there. The copy is made next to `dest` and then
/// renamed into place, so `dest` is never half-written. `dest` must be
/// outside `folder`.
pub fn take_baseline(folder: &Path, dest: &Path) -> Result<(), String> {
    let policy = policy(folder)?;
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("bad baseline path {}", dest.display()))?;
    let parent = dest
        .parent()
        .ok_or_else(|| format!("bad baseline path {}", dest.display()))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| io_error(parent, &e))?;
    let real_folder = fs::canonicalize(folder).map_err(|e| io_error(folder, &e))?;
    let real_parent = fs::canonicalize(parent).map_err(|e| io_error(parent, &e))?;
    if real_parent.join(name).starts_with(&real_folder) {
        return Err(format!(
            "the baseline {} must be outside the workdir",
            dest.display()
        ));
    }

    let files = walk(folder, &policy)?;
    let tmp = parent.join(format!(".{name}.new"));
    remove_tree(&tmp)?;
    DirBuilder::new()
        .mode(0o700)
        .create(&tmp)
        .map_err(|e| io_error(&tmp, &e))?;
    let copied = copy_files(folder, &tmp, &files.small)
        .and_then(|()| remove_tree(dest))
        .and_then(|()| fs::rename(&tmp, dest).map_err(|e| io_error(dest, &e)));
    if copied.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    copied
}

/// The unified diff from `baseline` to `folder`: text files added, removed
/// and changed; binary files and files that grew past [`MAX_FILE`] by name
/// only. A file counts as binary when it is not UTF-8 or holds a control
/// character other than tab, newline and carriage return, so the text never
/// carries terminal escapes. Paths the workdir's policy skips now are left
/// out on both sides.
pub fn diff(folder: &Path, baseline: &Path, max_bytes: usize) -> Result<Changes, String> {
    if !baseline.is_dir() {
        return Err(format!("no baseline at {}", baseline.display()));
    }
    let policy = policy(folder)?;
    let now = walk(folder, &policy)?;
    let base = walk(baseline, &policy)?;
    let mut out = Out {
        text: String::new(),
        max: max_bytes,
        truncated: false,
    };
    let mut files = 0;
    for rel in base.small.union(&now.small) {
        let old = if base.small.contains(rel) {
            read_file(&baseline.join(rel))?
        } else {
            None
        };
        let new = if now.small.contains(rel) {
            read_file(&folder.join(rel))?
        } else {
            None
        };
        let piece = match (&old, &new) {
            (Some(o), Some(n)) if o == n => continue,
            (None, None) => continue,
            (Some(_), None) if now.large.contains(rel) => format!(
                "Large file {} changed (over {MAX_FILE} bytes, not shown)\n",
                shown("b/", rel)
            ),
            _ if out.truncated => String::new(),
            _ => file_diff(rel, old.as_deref(), new.as_deref()),
        };
        files += 1;
        out.push(&piece);
    }
    Ok(Changes {
        text: out.text,
        files,
        truncated: out.truncated,
    })
}

/// The diff text, kept to `max` bytes.
struct Out {
    text: String,
    max: usize,
    truncated: bool,
}

impl Out {
    /// Adds `piece`, or the whole lines of it that fit, then nothing more.
    fn push(&mut self, piece: &str) {
        if self.truncated {
            return;
        }
        if self.text.len() + piece.len() <= self.max {
            self.text.push_str(piece);
            return;
        }
        let room = self.max - self.text.len();
        // Cutting just after a '\n' is always on a character boundary.
        let cut = piece.as_bytes()[..room]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        self.text.push_str(&piece[..cut]);
        self.truncated = true;
    }
}

fn file_diff(rel: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> String {
    let a = match old {
        Some(_) => shown("a/", rel),
        None => "/dev/null".to_owned(),
    };
    let b = match new {
        Some(_) => shown("b/", rel),
        None => "/dev/null".to_owned(),
    };
    let (old_text, new_text) = match (old.map(as_text), new.map(as_text)) {
        (Some(None), _) | (_, Some(None)) => return format!("Binary files {a} and {b} differ\n"),
        (o, n) => (o.flatten().unwrap_or(""), n.flatten().unwrap_or("")),
    };
    let text = TextDiff::configure()
        .timeout(DIFF_TIMEOUT)
        .diff_lines(old_text, new_text)
        .unified_diff()
        .context_radius(3)
        .header(&a, &b)
        .to_string();
    if text.is_empty() {
        // An empty file added or removed has no lines to show.
        format!("--- {a}\n+++ {b}\n")
    } else {
        text
    }
}

/// The file as text, or None when it is binary.
fn as_text(bytes: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(bytes).ok()?;
    let plain = !s
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'));
    plain.then_some(s)
}

/// A path for a diff header. A name with a control character, a quote or a
/// backslash is quoted and escaped, so it cannot break the diff's lines.
fn shown(prefix: &str, rel: &str) -> String {
    if rel.chars().any(|c| c.is_control() || c == '"' || c == '\\') {
        format!("{:?}", format!("{prefix}{rel}"))
    } else {
        format!("{prefix}{rel}")
    }
}

fn policy(folder: &Path) -> Result<Policy, String> {
    build_policy(folder, &PolicyOptions::default()).map_err(|e| e.to_string())
}

/// The regular files under a root that `policy` keeps, as relative paths
/// with `/`: those up to [`MAX_FILE`], and the larger ones apart.
#[derive(Default)]
struct Files {
    small: BTreeSet<String>,
    large: BTreeSet<String>,
}

/// Walks `root` without following links and without entering skipped
/// folders. Names that are not UTF-8 are left out. Entries that vanish
/// during the walk (the agent may be working) are skipped.
fn walk(root: &Path, policy: &Policy) -> Result<Files, String> {
    let mut files = Files::default();
    let mut dirs = vec![String::new()];
    while let Some(rel_dir) = dirs.pop() {
        let dir = root.join(&rel_dir);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(io_error(&dir, &e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| io_error(&dir, &e))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            // Neither call follows a link.
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error(&entry.path(), &e)),
            };
            if kind.is_dir() {
                if !policy.is_ignored(&rel, true) {
                    dirs.push(rel);
                }
            } else if kind.is_file() && !policy.is_ignored(&rel, false) {
                let len = match entry.metadata() {
                    Ok(meta) => meta.len(),
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(io_error(&entry.path(), &e)),
                };
                if len <= MAX_FILE {
                    files.small.insert(rel);
                } else {
                    files.large.insert(rel);
                }
            }
        }
    }
    Ok(files)
}

/// Opens a regular file without following a link in its last part and
/// without blocking on a FIFO swapped in after the walk. None when it is
/// gone or no longer a regular file.
fn open_regular(path: &Path) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(f) => f,
        Err(e)
            if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(Errno::ELOOP as i32) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(io_error(path, &e)),
    };
    let meta = file.metadata().map_err(|e| io_error(path, &e))?;
    Ok(meta.is_file().then_some(file))
}

/// Up to [`MAX_FILE`] bytes of a regular file.
fn read_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = open_regular(path)? else {
        return Ok(None);
    };
    let mut buf = Vec::new();
    file.take(MAX_FILE)
        .read_to_end(&mut buf)
        .map_err(|e| io_error(path, &e))?;
    Ok(Some(buf))
}

fn copy_files(from: &Path, to: &Path, files: &BTreeSet<String>) -> Result<(), String> {
    let mut made = String::new();
    for rel in files {
        let Some(src) = open_regular(&from.join(rel))? else {
            continue;
        };
        if let Some((dir, _)) = rel.rsplit_once('/') {
            // Sorted paths: the files of one folder come together.
            if made != dir {
                let path = to.join(dir);
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&path)
                    .map_err(|e| io_error(&path, &e))?;
                dir.clone_into(&mut made);
            }
        }
        let path = to.join(rel);
        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| io_error(&path, &e))?;
        io::copy(&mut src.take(MAX_FILE), &mut dst).map_err(|e| io_error(&path, &e))?;
    }
    Ok(())
}

/// Removes a folder and everything in it; a missing one is fine. Links
/// inside are removed, never followed.
fn remove_tree(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(path, &e)),
    }
}

fn io_error(path: &Path, e: &io::Error) -> String {
    format!("{}: {e}", path.display())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::*;

    fn put(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// Every entry under `root`, links included, as sorted relative paths.
    fn list(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut dirs = vec![PathBuf::new()];
        while let Some(rel) = dirs.pop() {
            for entry in fs::read_dir(root.join(&rel)).unwrap() {
                let entry = entry.unwrap();
                let child = rel.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(child);
                } else {
                    out.push(child.to_str().unwrap().to_owned());
                }
            }
        }
        out.sort();
        out
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    struct Setup {
        _tmp: tempfile::TempDir,
        work: PathBuf,
        base: PathBuf,
        outside: PathBuf,
    }

    fn setup() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let base = tmp.path().join("deck/baselines/T-1");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&work).unwrap();
        put(&outside, "secret.txt", b"outside secret\n");
        Setup {
            work,
            base,
            outside,
            _tmp: tmp,
        }
    }

    #[test]
    fn the_baseline_keeps_only_synced_files() {
        let s = setup();
        put(&s.work, "src/main.rs", b"fn main() {}\n");
        put(&s.work, ".env", b"TOKEN=hunter2\n");
        put(&s.work, ".env.example", b"TOKEN=\n");
        put(
            &s.work,
            "certs/server.pem",
            b"-----BEGIN PRIVATE KEY-----\n",
        );
        put(
            &s.work,
            "node_modules/left-pad/index.js",
            b"module.exports = 1;\n",
        );
        put(&s.work, ".git/config", b"[core]\n");
        put(&s.work, "big.log", &vec![b'x'; MAX_FILE as usize + 1]);
        symlink(s.outside.join("secret.txt"), s.work.join("link.txt")).unwrap();
        symlink(&s.outside, s.work.join("linkdir")).unwrap();
        // An old baseline is replaced.
        put(&s.base, "stale.txt", b"old\n");

        take_baseline(&s.work, &s.base).unwrap();

        assert_eq!(list(&s.base), [".env.example", "src/main.rs"]);
        assert_eq!(
            fs::read(s.base.join("src/main.rs")).unwrap(),
            b"fn main() {}\n"
        );
        assert_eq!(mode(&s.base), 0o700);
        assert_eq!(mode(&s.base.join("src")), 0o700);
        assert_eq!(mode(&s.base.join("src/main.rs")), 0o600);
        // No temp folder is left next to it.
        assert_eq!(
            list(s.base.parent().unwrap()),
            [".env.example", "src/main.rs"].map(|f| format!("T-1/{f}"))
        );
    }

    #[test]
    fn the_baseline_must_be_outside_the_workdir() {
        let s = setup();
        put(&s.work, "a.txt", b"a\n");
        let err = take_baseline(&s.work, &s.work.join(".deck/base")).unwrap_err();
        assert!(err.contains("outside the workdir"), "{err}");
        assert!(!s.work.join(".deck/base").exists());
    }

    #[test]
    fn diff_shows_added_removed_and_changed_files() {
        let s = setup();
        put(
            &s.work,
            "src/main.rs",
            b"fn main() {\n    println!(\"old\");\n}\n",
        );
        put(&s.work, "gone.txt", b"bye\n");
        put(&s.work, "keep.txt", b"same\n");
        put(&s.work, "logo.png", b"\x89PNG\r\n\x1a\n\0\0\0\x01");
        put(&s.work, "grow.txt", b"small\n");
        put(&s.work, ".env", b"A=1\n");
        take_baseline(&s.work, &s.base).unwrap();

        put(
            &s.work,
            "src/main.rs",
            b"fn main() {\n    println!(\"new\");\n}\n",
        );
        fs::remove_file(s.work.join("gone.txt")).unwrap();
        put(&s.work, "notes/new.txt", b"hello\n");
        put(&s.work, "empty.txt", b"");
        put(&s.work, "logo.png", b"\x89PNG\r\n\x1a\n\0\0\0\x02");
        put(&s.work, "data.bin", b"\0\x01\x02secret-ish bytes");
        put(&s.work, "esc.txt", b"red \x1b[31mtext\n");
        put(&s.work, "grow.txt", &vec![b'y'; MAX_FILE as usize + 1]);
        put(&s.work, ".env", b"A=2\n");
        symlink(s.outside.join("secret.txt"), s.work.join("link.txt")).unwrap();

        let c = diff(&s.work, &s.base, 1 << 20).unwrap();
        let t = &c.text;
        assert!(!c.truncated);
        assert_eq!(c.files, 8, "{t}");
        let expect = [
            "Binary files /dev/null and b/data.bin differ\n",
            "--- /dev/null\n+++ b/empty.txt\n",
            "Binary files /dev/null and b/esc.txt differ\n",
            "--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n",
            "Large file b/grow.txt changed",
            "Binary files a/logo.png and b/logo.png differ\n",
            "--- /dev/null\n+++ b/notes/new.txt\n@@ -0,0 +1 @@\n+hello\n",
            "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,3 @@\n fn main() {\n-    println!(\"old\");\n+    println!(\"new\");\n }\n",
        ];
        let mut from = 0;
        for piece in expect {
            let at = t[from..]
                .find(piece)
                .unwrap_or_else(|| panic!("{piece:?} not in order in:\n{t}"));
            from += at + piece.len();
        }
        for absent in [
            "keep.txt",
            ".env",
            "A=2",
            "outside secret",
            "link.txt",
            "\0",
            "\x1b",
        ] {
            assert!(!t.contains(absent), "{absent:?} in:\n{t}");
        }
    }

    #[test]
    fn a_long_diff_is_cut_at_a_line_end_and_counts_every_file() {
        let s = setup();
        let body = |word: &str| -> Vec<u8> {
            (0..40)
                .map(|i| format!("line {i} {word}\n"))
                .collect::<String>()
                .into_bytes()
        };
        for i in 0..12 {
            put(&s.work, &format!("f{i:02}.txt"), &body("old"));
        }
        take_baseline(&s.work, &s.base).unwrap();
        for i in 0..12 {
            put(&s.work, &format!("f{i:02}.txt"), &body("new"));
        }

        let full = diff(&s.work, &s.base, usize::MAX).unwrap();
        assert!(!full.truncated);
        assert_eq!(full.files, 12);

        let cut = diff(&s.work, &s.base, 700).unwrap();
        assert!(cut.truncated);
        assert_eq!(cut.files, 12);
        assert!(cut.text.len() <= 700 && !cut.text.is_empty());
        assert!(cut.text.ends_with('\n'));
        assert!(full.text.starts_with(&cut.text));

        let nothing = diff(&s.work, &s.base, 0).unwrap();
        assert!(nothing.truncated && nothing.text.is_empty());
        assert_eq!(nothing.files, 12);
    }

    #[test]
    fn an_unchanged_workdir_has_no_diff() {
        let s = setup();
        put(&s.work, "a.txt", b"a\n");
        take_baseline(&s.work, &s.base).unwrap();
        let c = diff(&s.work, &s.base, 1000).unwrap();
        assert_eq!(
            c,
            Changes {
                text: String::new(),
                files: 0,
                truncated: false
            }
        );
        let err = diff(&s.work, &s.work.join("missing"), 1000).unwrap_err();
        assert!(err.contains("no baseline"), "{err}");
    }
}
