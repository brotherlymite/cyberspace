//! The voice extension in a harness's own extension folders (SPEC 13.8).
//!
//! On a VPS (`[host] remote = true`) deckd writes each harness's voice
//! extension, which ships inside the deck, into the harness's user
//! extension folders when it starts, so the harness's own live voice uses
//! the Cyberspace window's mic and speaker. On a laptop it takes the file out
//! again: there the harness keeps its own audio. `deck uninstall` takes it
//! out too.
//!
//! A copy under a name the deck used before goes as well: the harness loads
//! every file in the folder, only one copy can link to a pane, and the one
//! without the link may be the one that hears `/live`. deckd touches no
//! other file of the harness.
//!
//! The file is 0600. Missing folders are made 0700; folders that exist keep
//! their mode. The file is written to a new temp file in the same folder,
//! then renamed over the target, and never through a link: a target that is
//! a link or not a plain file of this user is left alone.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use deck_harness::{Registry, VoiceInstall};
use nix::fcntl::OFlag;

use crate::http::hex;
use crate::paths::user_home;
use crate::secrets::random_bytes;

/// The most folders a `*` part stands for: more profiles are left out.
const MAX_MATCHES: usize = 32;

/// Install (`install`) or remove every harness's voice extension. Answers a
/// line for the log about each file it wrote or removed and each failure.
pub fn apply(registry: &Registry, install: bool) -> Vec<String> {
    let home = match user_home() {
        Ok(h) => h,
        Err(e) => return vec![format!("voice extension: {e}")],
    };
    let mut lines = Vec::new();
    for h in registry.iter() {
        let Some(v) = h.manifest.voice_install() else {
            continue;
        };
        let env = v.dir_env.and_then(std::env::var_os);
        for dir in folders(&v, &home, env.as_deref()) {
            let file = dir.join(v.install_as);
            let done = if install {
                write_file(&file, v.text.as_bytes(), &home)
                    .map(|wrote| wrote.then_some("installed"))
            } else {
                remove_file(&file).map(|removed| removed.then_some("removed"))
            };
            // Without the new file, an old copy still works by itself.
            let keep_old = install && done.is_err();
            lines.extend(report(&h.manifest.id, &file, done));
            if keep_old {
                continue;
            }
            for old in v.replaces {
                let file = dir.join(old);
                let done =
                    remove_file(&file).map(|removed| removed.then_some("removed an old copy of"));
                lines.extend(report(&h.manifest.id, &file, done));
            }
        }
    }
    lines
}

/// The log line for what was done to `file`: None when that was nothing.
fn report(harness: &str, file: &Path, done: io::Result<Option<&str>>) -> Option<String> {
    let file = file.display();
    match done {
        Ok(what) => what.map(|w| format!("{w} the voice extension of {harness} at {file}")),
        Err(e) => Some(format!("voice extension of {harness} at {file}: {e}")),
    }
}

/// Each agent folder of `[voice] dirs`. `env` is the value of `dir_env` in
/// deckd's own env: an absolute path in it takes the place of the first
/// folder. A `*` part stands for each real folder (that one part is never a
/// link) with a plain name there, the first 32 by name. Links in the other
/// parts are followed, as the harness does.
fn folders(v: &VoiceInstall<'_>, home: &Path, env: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for (i, pattern) in v.dirs.iter().enumerate() {
        let Some(rest) = pattern.strip_prefix("~/") else {
            continue;
        };
        if i == 0 {
            if let Some(dir) = env.map(Path::new).filter(|p| plain_absolute(p)) {
                dirs.push(dir.to_path_buf());
                continue;
            }
        }
        match rest.split_once('*') {
            None => dirs.push(home.join(rest)),
            Some((before, after)) => {
                let base = home.join(before.trim_end_matches('/'));
                let after = after.trim_start_matches('/');
                let Ok(entries) = fs::read_dir(&base) else {
                    continue;
                };
                let mut found: Vec<PathBuf> = entries
                    .flatten()
                    .filter(|e| e.file_name().to_str().is_some_and(plain_name))
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| base.join(e.file_name()).join(after))
                    .collect();
                found.sort();
                found.truncate(MAX_MATCHES);
                dirs.extend(found);
            }
        }
    }
    dirs
}

/// A folder name as a profile may have: letters, digits, `-`, `_` and `.`,
/// not hidden.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn plain_absolute(p: &Path) -> bool {
    p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && p.to_str().is_some_and(|s| !s.chars().any(char::is_control))
}

/// Make the missing folders of `dir`, each 0700, from the top down. A
/// folder that exists keeps its mode; a part that is not a folder stops it.
/// Under `home`, only the parts below it are made.
fn make_dirs(dir: &Path, home: &Path) -> io::Result<()> {
    let mut path = PathBuf::new();
    for part in dir.components() {
        path.push(part);
        if home.starts_with(&path) && path != *home {
            continue;
        }
        match fs::metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} is not a folder",
                    path.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The target as a plain file of this user, None when it does not exist.
/// A link, a pipe, a folder or another user's file is an error: it stays.
fn plain_target(file: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(file) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return Err(io::Error::other("it is a symbolic link; left alone"));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::other("it is not a plain file; left alone"));
    }
    if meta.uid() != nix::unistd::geteuid().as_raw() {
        return Err(io::Error::other("another user owns it; left alone"));
    }
    Ok(Some(meta))
}

/// The file holds `text` and is 0600 already.
fn same_file(file: &Path, meta: &fs::Metadata, text: &[u8]) -> bool {
    if meta.mode() & 0o777 != 0o600 || meta.len() != text.len() as u64 {
        return false;
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(file);
    let Ok(f) = opened else {
        return false;
    };
    let mut have = Vec::with_capacity(text.len());
    f.take(text.len() as u64 + 1).read_to_end(&mut have).is_ok() && have == text
}

/// Write `text` to `file` (see the module docs). False when it held the
/// same text already.
pub fn write_file(file: &Path, text: &[u8], home: &Path) -> io::Result<bool> {
    let dir = file
        .parent()
        .ok_or_else(|| io::Error::other("no parent folder"))?;
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("no file name"))?;
    make_dirs(dir, home)?;
    if let Some(meta) = plain_target(file)? {
        if same_file(file, &meta, text) {
            return Ok(false);
        }
    }
    let mut random = [0u8; 8];
    random_bytes(&mut random).map_err(io::Error::other)?;
    let tmp = dir.join(format!(".{name}.{}.tmp", hex(&random)));
    let written = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
            .open(&tmp)?;
        f.write_all(text)?;
        f.sync_all()?;
        // Checked again just before the rename: the target may have become
        // a link meanwhile.
        plain_target(file)?;
        fs::rename(&tmp, file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map(|()| true)
}

/// Remove `file` when it is a plain file of this user. False when there
/// was none.
pub fn remove_file(file: &Path) -> io::Result<bool> {
    if plain_target(file)?.is_none() {
        return Ok(false);
    }
    match fs::remove_file(file) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o777
    }

    fn omp(dirs: &[String]) -> VoiceInstall<'_> {
        VoiceInstall {
            text: "// voice\n",
            install_as: "extensions/cyberspace-voice.ts",
            replaces: &[],
            dirs,
            dir_env: Some("PI_CODING_AGENT_DIR"),
        }
    }

    fn omp_dirs() -> Vec<String> {
        vec!["~/.omp/agent".into(), "~/.omp/profiles/*/agent".into()]
    }

    #[test]
    fn the_folders_are_the_agent_folder_and_each_real_profile_folder() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let profiles = h.join(".omp/profiles");
        fs::create_dir_all(profiles.join("work")).unwrap();
        fs::create_dir_all(profiles.join("play")).unwrap();
        fs::create_dir_all(profiles.join(".hidden")).unwrap();
        fs::write(profiles.join("file"), "x").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), profiles.join("linked")).unwrap();
        let dirs = omp_dirs();
        let v = omp(&dirs);
        assert_eq!(
            folders(&v, h, None),
            [
                h.join(".omp/agent"),
                profiles.join("play/agent"),
                profiles.join("work/agent"),
            ]
        );
        // deckd's own PI_CODING_AGENT_DIR moves the first folder; a relative
        // or odd value is ignored.
        let moved = folders(&v, h, Some(OsStr::new("/srv/omp-agent")));
        assert_eq!(moved[0], Path::new("/srv/omp-agent"));
        assert_eq!(moved.len(), 3);
        for odd in ["agent", "/srv/../etc", ""] {
            assert_eq!(
                folders(&v, h, Some(OsStr::new(odd)))[0],
                h.join(".omp/agent"),
                "{odd}"
            );
        }
    }

    #[test]
    fn a_star_stands_for_at_most_32_profiles() {
        let home = tempfile::tempdir().unwrap();
        let profiles = home.path().join(".omp/profiles");
        for n in 0..40 {
            fs::create_dir_all(profiles.join(format!("p{n:02}"))).unwrap();
        }
        let dirs = omp_dirs();
        let found = folders(&omp(&dirs), home.path(), None);
        assert_eq!(found.len(), 1 + MAX_MATCHES);
        assert!(found[MAX_MATCHES].starts_with(profiles.join("p31")));
    }

    #[test]
    fn install_makes_private_folders_keeps_existing_modes_and_removes_cleanly() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        // ~/.omp exists with the user's own mode; agent/extensions do not.
        fs::create_dir(h.join(".omp")).unwrap();
        fs::set_permissions(h.join(".omp"), fs::Permissions::from_mode(0o755)).unwrap();
        let file = h.join(".omp/agent/extensions/cyberspace-voice.ts");
        assert!(write_file(&file, b"// one\n", h).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "// one\n");
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&h.join(".omp/agent")), 0o700);
        assert_eq!(mode(&h.join(".omp/agent/extensions")), 0o700);
        assert_eq!(
            mode(&h.join(".omp")),
            0o755,
            "an existing folder keeps its mode"
        );
        assert!(
            !write_file(&file, b"// one\n", h).unwrap(),
            "the same text is not written again"
        );
        // A file someone opened up is made 0600 again with the new text.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(write_file(&file, b"// two\n", h).unwrap());
        assert_eq!(
            (fs::read_to_string(&file).unwrap().as_str(), mode(&file)),
            ("// two\n", 0o600)
        );
        // No temp file stays behind; the user's other files stay.
        let other = h.join(".omp/agent/extensions/mine.ts");
        fs::write(&other, "// mine\n").unwrap();
        let names: Vec<String> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(remove_file(&file).unwrap());
        assert!(!file.exists());
        assert!(!remove_file(&file).unwrap(), "nothing to remove");
        assert!(other.exists(), "only the deck's file goes");
        assert!(h.join(".omp/agent/extensions").is_dir(), "folders stay");
    }

    #[test]
    fn a_link_or_a_strange_file_in_the_targets_place_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let dir = h.join(".omp/agent/extensions");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cyberspace-voice.ts");
        // A link to a file elsewhere: neither followed nor replaced.
        let victim = h.join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &file).unwrap();
        let err = write_file(&file, b"// voice\n", h).unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert!(remove_file(&file).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(
            fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_file(&file).unwrap();
        // A pipe: never opened, so nothing waits on it.
        nix::unistd::mkfifo(&file, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let err = write_file(&file, b"// voice\n", h).unwrap_err();
        assert!(err.to_string().contains("not a plain file"), "{err}");
        fs::remove_file(&file).unwrap();
        // A folder.
        fs::create_dir(&file).unwrap();
        assert!(write_file(&file, b"// voice\n", h).is_err());
        assert!(remove_file(&file).is_err());
        assert!(file.is_dir());
        // A file where a folder should be.
        let blocked = h.join("blocked");
        fs::write(&blocked, "x").unwrap();
        assert!(write_file(&blocked.join("extensions/x.ts"), b"x", h).is_err());
    }
}
