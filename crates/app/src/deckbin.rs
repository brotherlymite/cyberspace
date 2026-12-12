//! Find the `deck` program that the link and the terminals run.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Set this to the full path of `deck` to pick a build by hand.
pub const ENV: &str = "CYBERSPACE_DECK";

const MISSING: &str = "could not find the `deck` program. \
    Build it with `cargo build -p deck`, or set CYBERSPACE_DECK to its full path";

/// Look in this order: `CYBERSPACE_DECK`, the folder of this program, then
/// the login PATH. The first call may wait for the login PATH; keep it off
/// the UI thread.
pub fn locate() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    find(
        std::env::var_os(ENV).as_deref(),
        exe_dir,
        Some(crate::loginpath::get().path.as_os_str()),
    )
}
/// The search behind [`locate`], with its inputs passed in.
pub fn find(
    env: Option<&OsStr>,
    exe_dir: Option<&Path>,
    path: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(value) = env.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(value);
        if !p.is_absolute() {
            return Err(format!("{ENV} must be an absolute path"));
        }
        if !is_program(&p) {
            return Err(format!(
                "{ENV} is set to {}, which is not a program",
                p.display()
            ));
        }
        return Ok(p);
    }
    if let Some(p) = exe_dir.map(|d| d.join("deck")).filter(|p| is_program(p)) {
        return Ok(p);
    }
    // Relative PATH entries are skipped: they would depend on the working folder.
    std::env::split_paths(path.unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("deck"))
        .find(|p| is_program(p))
        .ok_or_else(|| MISSING.to_owned())
}

fn is_program(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;

    fn program(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let p = dir.join("deck");
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn the_search_order_is_env_then_exe_folder_then_path() {
        let tmp = tempfile::tempdir().unwrap();
        let by_env = program(&tmp.path().join("env"));
        let by_exe = program(&tmp.path().join("exe"));
        let by_path = program(&tmp.path().join("path"));
        let path =
            std::env::join_paths([tmp.path().join("empty"), tmp.path().join("path")]).unwrap();
        let exe_dir = tmp.path().join("exe");

        let found = find(Some(by_env.as_os_str()), Some(&exe_dir), Some(&path)).unwrap();
        assert_eq!(found, by_env);
        let found = find(None, Some(&exe_dir), Some(&path)).unwrap();
        assert_eq!(found, by_exe);
        let found = find(
            Some(OsStr::new("")),
            Some(&tmp.path().join("empty")),
            Some(&path),
        )
        .unwrap();
        assert_eq!(found, by_path);
    }

    #[test]
    fn a_bad_env_value_is_an_error_not_a_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("exe");
        program(&exe_dir);
        let missing = tmp.path().join("nope/deck");
        let err = find(Some(missing.as_os_str()), Some(&exe_dir), None).unwrap_err();
        assert!(err.contains(ENV), "{err}");
        let err = find(Some(OsStr::new("deck")), Some(&exe_dir), None).unwrap_err();
        assert!(err.contains("absolute"), "{err}");
    }

    #[test]
    fn files_that_are_not_programs_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        fs::create_dir_all(plain.join("deck")).unwrap(); // a folder named deck
        let text = tmp.path().join("text");
        fs::create_dir_all(&text).unwrap();
        fs::write(text.join("deck"), "not runnable").unwrap(); // mode 0644
        let good = program(&tmp.path().join("good"));
        let path: OsString = std::env::join_paths([
            OsString::from("relative"),
            plain.into(),
            text.into(),
            good.parent().unwrap().into(),
        ])
        .unwrap();
        assert_eq!(find(None, None, Some(&path)).unwrap(), good);
    }

    #[test]
    fn missing_deck_names_the_build_command() {
        let tmp = tempfile::tempdir().unwrap();
        let err = find(None, Some(tmp.path()), Some(tmp.path().as_os_str())).unwrap_err();
        assert!(err.contains("cargo build -p deck"), "{err}");
    }
}
