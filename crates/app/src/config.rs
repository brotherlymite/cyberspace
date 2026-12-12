//! The app's settings: `~/.config/cyberspace/config.toml`. The file is optional.
//!
//! ```toml
//! scan = ["~/code", "/work/repos"]   # folders to look for repos in
//! mode = "remote"                    # "local" (the default) or "remote"
//!
//! [remote]
//! host = "vps"                       # a Host from ~/.ssh/config, or user@host[:port]
//! ssh_config = "~/.ssh/deck_config"  # optional: given to ssh as -F
//! deck = "cyberspace/bin/deck"       # optional: deck on the host, from your home there
//!
//! [[sync]]                           # optional, one for each repo (SPEC 9.4 point 5)
//! repo = "~/code/app"
//! ignore = ["fixtures/big/"]         # more paths that never sync
//! allow = ["certs/dev.pem"]          # exact paths that sync although a rule ignores them
//! ```

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use deck_sync::UserSyncConfig;
use serde::{Deserialize, Serialize};

use crate::ssh::{Host, RemotePath};

/// A settings file larger than this is refused.
const MAX_SIZE: u64 = 64 * 1024;

/// The file as written, before `~` is expanded and values are checked.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scan: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<RemoteFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sync: Vec<SyncFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RemoteFile {
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deck: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SyncFile {
    repo: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ignore: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allow: Vec<String>,
}

/// One repo's own sync rules. They are checked when a session is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSync {
    /// An absolute path, `~` expanded.
    pub repo: PathBuf,
    pub rules: UserSyncConfig,
}

/// Where agents run (SPEC 7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Local,
    Remote,
}

/// The host of remote mode, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub host: Host,
    /// An absolute path, `~` expanded.
    pub ssh_config: Option<PathBuf>,
    pub deck: RemotePath,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// Only the folders the user chose. No folders means no discovery.
    pub scan: Vec<PathBuf>,
    pub mode: Mode,
    /// Set whenever the file names a host, in local mode too.
    pub remote: Option<Remote>,
    pub sync: Vec<RepoSync>,
}

impl Config {
    /// The host to use: `Some` in remote mode only.
    pub fn active_remote(&self) -> Option<&Remote> {
        match self.mode {
            Mode::Remote => self.remote.as_ref(),
            Mode::Local => None,
        }
    }
}

/// The sync rules for the repo at `repo` (a real path): those of the
/// `[[sync]]` entry that names it, else none.
pub fn sync_rules(list: &[RepoSync], repo: &Path) -> UserSyncConfig {
    list.iter()
        .find(|s| s.repo == repo || std::fs::canonicalize(&s.repo).is_ok_and(|p| p == repo))
        .map(|s| s.rules.clone())
        .unwrap_or_default()
}

/// The settings the window reads and writes, as written in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settings {
    pub mode: Mode,
    pub host: Option<String>,
    pub ssh_config: Option<String>,
    /// The deck path on the host; the default when the file names none.
    pub deck: String,
}

pub fn path(home: &Path) -> PathBuf {
    home.join(".config").join("cyberspace").join("config.toml")
}

/// Read the settings file. A missing file gives the defaults.
pub fn load(home: &Path) -> Result<Config, String> {
    match read(home)? {
        Some(text) => parse(&text, home).map_err(|e| format!("{}: {e}", path(home).display())),
        None => Ok(Config::default()),
    }
}

/// The file's text, or `None` when there is no file.
fn read(home: &Path) -> Result<Option<String>, String> {
    let file = path(home);
    let meta = match std::fs::metadata(&file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", file.display())),
    };
    if meta.len() > MAX_SIZE {
        return Err(format!("{} is larger than 64 KiB", file.display()));
    }
    std::fs::read_to_string(&file)
        .map(Some)
        .map_err(|e| format!("could not read {}: {e}", file.display()))
}

fn parse_file(text: &str) -> Result<File, String> {
    toml::from_str(text).map_err(|e| e.message().to_owned())
}

pub fn parse(text: &str, home: &Path) -> Result<Config, String> {
    check(parse_file(text)?, home)
}

fn check(file: File, home: &Path) -> Result<Config, String> {
    let scan = file
        .scan
        .iter()
        .map(|s| expand(s, home, "scan folder"))
        .collect::<Result<_, _>>()?;
    let remote = file
        .remote
        .map(|r| {
            Ok::<_, String>(Remote {
                host: Host::parse(&r.host)?,
                ssh_config: r
                    .ssh_config
                    .map(|c| expand(&c, home, "ssh_config"))
                    .transpose()?,
                deck: r
                    .deck
                    .map(|d| RemotePath::parse(&d))
                    .transpose()?
                    .unwrap_or_default(),
            })
        })
        .transpose()?;
    let mode = file.mode.unwrap_or_default();
    if mode == Mode::Remote && remote.is_none() {
        return Err("mode is \"remote\", but there is no [remote] host".into());
    }
    let sync = file
        .sync
        .into_iter()
        .map(|s| {
            Ok::<_, String>(RepoSync {
                repo: expand(&s.repo, home, "sync repo")?,
                rules: UserSyncConfig {
                    ignore: s.ignore,
                    allow: s.allow,
                },
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(Config {
        scan,
        mode,
        remote,
        sync,
    })
}

/// `~` and `~/…` become your home folder. Every other path must be absolute.
pub fn expand(raw: &str, home: &Path, what: &str) -> Result<PathBuf, String> {
    let p = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if raw.chars().any(char::is_control) || raw.len() > 4096 || !p.is_absolute() {
        return Err(format!(
            "{what} {raw:?} must be an absolute path or start with ~/"
        ));
    }
    Ok(p)
}

/// The settings as the window sees them.
pub fn settings(home: &Path) -> Result<Settings, String> {
    Ok(view(&read_file(home)?))
}

fn read_file(home: &Path) -> Result<File, String> {
    match read(home)? {
        Some(text) => parse_file(&text).map_err(|e| {
            format!(
                "{}: {e}. Fix the file or remove it, then save again",
                path(home).display()
            )
        }),
        None => Ok(File::default()),
    }
}

/// Only the native picker supplies folders to add.
pub(crate) enum FolderChange {
    Add(Vec<PathBuf>),
    Remove(String),
}

/// Change only discovery. Saving folders must not restart the link or
/// close terminals. Keep missing folders until the user removes them.
pub(crate) fn repo_folders(home: &Path, change: FolderChange) -> Result<Vec<PathBuf>, String> {
    let mut file = read_file(home)?;
    match change {
        FolderChange::Add(paths) => {
            let home_dir = std::fs::canonicalize(home).map_err(|e| e.to_string())?;
            for path in paths {
                let real = crate::repos::checked_folder(&home_dir, &path)?;
                if !file.scan.iter().any(|raw| {
                    expand(raw, home, "scan folder").is_ok_and(|p| p == real || p == path)
                }) {
                    file.scan.push(crate::work::path_text(&real)?.to_owned());
                }
            }
        }
        FolderChange::Remove(path) => {
            file.scan.retain(|raw| {
                !expand(raw, home, "scan folder").is_ok_and(|p| p == Path::new(&path))
            });
        }
    }
    let mut draft = make_draft(file, home)?;
    let scan = std::mem::take(&mut draft.config.scan);
    draft.write(home)?;
    Ok(scan)
}

fn view(file: &File) -> Settings {
    let remote = file.remote.as_ref();
    Settings {
        mode: file.mode.unwrap_or_default(),
        host: remote.map(|r| r.host.clone()),
        ssh_config: remote.and_then(|r| r.ssh_config.clone()),
        deck: remote
            .and_then(|r| r.deck.clone())
            .unwrap_or_else(|| crate::ssh::DEFAULT_DECK.to_owned()),
    }
}

/// Settings checked but not written yet: [`Draft::write`] saves them.
pub struct Draft {
    /// What the settings will be once written.
    pub config: Config,
    settings: Settings,
    text: String,
}

/// Check the mode and the host before they are written. Everything else in
/// the file (`scan`) is kept; comments are not. Without a host the
/// `[remote]` table goes. A file that does not parse is left alone: fix it
/// or remove it first.
pub fn draft(
    home: &Path,
    mode: Mode,
    host: Option<&str>,
    ssh_config: Option<&str>,
    deck: Option<&str>,
) -> Result<Draft, String> {
    let mut file = read_file(home)?;
    let blank = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    file.mode = Some(mode);
    file.remote = blank(host).map(|host| RemoteFile {
        host,
        ssh_config: blank(ssh_config),
        deck: blank(deck).filter(|d| d != crate::ssh::DEFAULT_DECK),
    });
    make_draft(file, home)
}

fn make_draft(file: File, home: &Path) -> Result<Draft, String> {
    let text = toml::to_string(&file).map_err(|e| format!("could not write the settings: {e}"))?;
    if text.len() as u64 > MAX_SIZE {
        return Err("The settings would be larger than 64 KiB.".into());
    }
    // What is written must load again.
    let settings = view(&file);
    let config = check(file, home)?;
    Ok(Draft {
        config,
        settings,
        text,
    })
}

impl Draft {
    /// Write the settings file.
    pub fn write(self, home: &Path) -> Result<Settings, String> {
        let file_path = path(home);
        let dir = file_path
            .parent()
            .ok_or_else(|| "the settings file has no folder".to_owned())?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        write_private(&file_path, self.text.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", file_path.display()))?;
        Ok(self.settings)
    }
}

/// Write the mode and the host, as [`draft`] checks them.
pub fn save(
    home: &Path,
    mode: Mode,
    host: Option<&str>,
    ssh_config: Option<&str>,
    deck: Option<&str>,
) -> Result<Settings, String> {
    draft(home, mode, host, ssh_config, deck)?.write(home)
}

/// Set the deck path on the host and keep everything else: Install deck
/// moved the program to `deck`.
pub fn save_deck(home: &Path, deck: &RemotePath) -> Result<Settings, String> {
    let now = settings(home)?;
    save(
        home,
        now.mode,
        now.host.as_deref(),
        now.ssh_config.as_deref(),
        Some(deck.as_str()),
    )
}

/// Write a file with mode 0600 in one step: a temp file in the same folder,
/// then a rename over the target, so a reader never sees half a file.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::Error::other("no parent folder"));
    };
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn tilde_is_expanded() {
        let home = Path::new("/home/me");
        let c = parse(r#"scan = ["~/code", "~", "/srv/repos"]"#, home).unwrap();
        assert_eq!(
            c.scan,
            [
                PathBuf::from("/home/me/code"),
                PathBuf::from("/home/me"),
                PathBuf::from("/srv/repos"),
            ]
        );
    }

    #[test]
    fn unknown_keys_are_errors() {
        let err = parse("scan = []\nscna = [\"~/x\"]", Path::new("/h")).unwrap_err();
        assert!(err.contains("scna"), "{err}");
        let err = parse("[remote]\nhost = \"vps\"\nport = 22", Path::new("/h")).unwrap_err();
        assert!(err.contains("port"), "{err}");
    }

    #[test]
    fn relative_and_other_users_paths_are_refused() {
        assert!(parse(r#"scan = ["code"]"#, Path::new("/h")).is_err());
        assert!(parse(r#"scan = ["~bob/code"]"#, Path::new("/h")).is_err());
        assert!(parse(r#"scan = "~/code""#, Path::new("/h")).is_err());
    }

    #[test]
    fn an_empty_file_means_the_defaults() {
        let c = parse("", Path::new("/h")).unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.mode, Mode::Local);
        assert_eq!(c.active_remote(), None);
    }

    #[test]
    fn a_missing_file_means_the_defaults() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load(home.path()).unwrap(), Config::default());
        let s = settings(home.path()).unwrap();
        assert_eq!(s.mode, Mode::Local);
        assert_eq!(s.host, None);
        assert_eq!(s.deck, "cyberspace/bin/deck");
    }

    #[test]
    fn remote_mode_reads_the_host_and_its_options() {
        let home = Path::new("/home/me");
        let c = parse(
            "mode = \"remote\"\n[remote]\nhost = \"me@vps:2222\"\nssh_config = \"~/.ssh/deck\"\ndeck = \"/opt/deck/deck\"\n",
            home,
        )
        .unwrap();
        let r = c.active_remote().unwrap();
        assert_eq!(r.host.to_string(), "me@vps:2222");
        assert_eq!(
            r.ssh_config.as_deref(),
            Some(Path::new("/home/me/.ssh/deck"))
        );
        assert_eq!(r.deck.as_str(), "/opt/deck/deck");

        let c = parse("mode = \"remote\"\n[remote]\nhost = \"vps\"\n", home).unwrap();
        assert_eq!(
            c.active_remote().unwrap().deck.as_str(),
            "cyberspace/bin/deck"
        );
        // The old default, saved by hand, still loads; installing moves it.
        let c = parse(
            "mode = \"remote\"\n[remote]\nhost = \"vps\"\ndeck = \".local/bin/deck\"\n",
            home,
        )
        .unwrap();
        assert_eq!(c.active_remote().unwrap().deck.as_str(), ".local/bin/deck");
        // A host kept for later does not make local mode remote.
        let c = parse("[remote]\nhost = \"vps\"\n", home).unwrap();
        assert_eq!(c.mode, Mode::Local);
        assert!(c.remote.is_some() && c.active_remote().is_none());
    }

    #[test]
    fn bad_remote_settings_are_refused() {
        let home = Path::new("/h");
        for text in [
            "mode = \"remote\"",
            "mode = \"cloud\"",
            "[remote]\nhost = \"-oProxyCommand=x\"",
            "[remote]\nhost = \"vps x\"",
            "[remote]\nhost = \"vps\"\ndeck = \"../deck\"",
            "[remote]\nhost = \"vps\"\ndeck = \"deck\"",
            "[remote]\nhost = \"vps\"\ndeck = \"bin/$(id)\"",
            "[remote]\nhost = \"vps\"\nssh_config = \"cfg\"",
        ] {
            assert!(parse(text, home).is_err(), "{text}");
        }
    }

    #[test]
    fn the_file_is_read_from_the_config_folder() {
        let home = tempfile::tempdir().unwrap();
        let code = home.path().join("code");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::create_dir_all(path(home.path()).parent().unwrap()).unwrap();
        std::fs::write(path(home.path()), "scan = [\"~/code\", \"~/gone\"]\n").unwrap();
        let c = load(home.path()).unwrap();
        assert_eq!(c.scan, [code, home.path().join("gone")]);

        std::fs::write(path(home.path()), "scan = 3\n").unwrap();
        let err = load(home.path()).unwrap_err();
        assert!(err.contains("config.toml"), "{err}");
    }

    #[test]
    fn discovery_starts_and_ends_empty_and_keeps_other_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let default = home.join("code");
        let desktop = home.join("Desktop/misc/projects");
        let elsewhere = home.join("work & study");
        for path in [&default, &desktop, &elsewhere] {
            std::fs::create_dir_all(path).unwrap();
        }
        let file = path(&home);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "mode = 'remote'\n[remote]\nhost = 'vps'\n[[sync]]\nrepo = '~/code/app'\nignore = ['big/']\n",
        )
        .unwrap();
        assert!(load(&home).unwrap().scan.is_empty());
        let alias = home.join("alias");
        std::os::unix::fs::symlink(&desktop, &alias).unwrap();
        let picked = repo_folders(&home, FolderChange::Add(vec![desktop.clone(), alias])).unwrap();
        assert_eq!(picked, std::slice::from_ref(&desktop));
        repo_folders(
            &home,
            FolderChange::Add(vec![elsewhere.clone(), desktop.clone()]),
        )
        .unwrap();
        let config = load(&home).unwrap();
        assert_eq!(config.scan, [desktop.clone(), elsewhere.clone()]);
        assert_eq!(config.active_remote().unwrap().host.to_string(), "vps");
        assert_eq!(config.sync[0].rules.ignore, ["big/"]);
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for path in [&desktop, &elsewhere] {
            repo_folders(&home, FolderChange::Remove(path.display().to_string())).unwrap();
            assert!(path.is_dir());
        }
        assert!(load(&home).unwrap().scan.is_empty());
    }

    #[test]
    fn invalid_or_inaccessible_picks_leave_the_whole_scan_list_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let good = home.join("code");
        std::fs::create_dir(&good).unwrap();
        let file = path(&home);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let old = "scan = ['~/unmounted']\n";
        std::fs::write(&file, old).unwrap();
        let home_link = home.join("alias");
        std::os::unix::fs::symlink(&home, &home_link).unwrap();
        let mut refused = vec![home_link, home.join("missing"), file.clone(), "/".into()];
        let denied = home.join("denied");
        std::fs::create_dir(&denied).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Some CI users can read mode 000 directories.
        if std::fs::read_dir(&denied).is_err() {
            refused.push(denied.clone());
        }
        for path in refused {
            let change = FolderChange::Add(vec![good.clone(), path]);
            assert!(repo_folders(&home, change).is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
        }
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o700)).unwrap();
        let added = repo_folders(&home, FolderChange::Add(vec![good.clone()])).unwrap();
        assert_eq!(added, [home.join("unmounted"), good]);
    }

    #[test]
    fn saving_keeps_scan_and_writes_a_private_file() {
        let home = tempfile::tempdir().unwrap();
        let file = path(home.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "# mine\nscan = [\"~/code\"]\n").unwrap();

        let saved = save(
            home.path(),
            Mode::Remote,
            Some(" vps "),
            Some("~/.ssh/deck"),
            Some("cyberspace/bin/deck"),
        )
        .unwrap();
        assert_eq!(saved.host.as_deref(), Some("vps"));
        let c = load(home.path()).unwrap();
        assert_eq!(c.scan, [home.path().join("code")]);
        assert_eq!(c.active_remote().unwrap().host.to_string(), "vps");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("deck ="),
            "the default deck path is not written: {text}"
        );
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(settings(home.path()).unwrap(), saved);

        // Back to local without a host: the table goes, scan stays.
        save(home.path(), Mode::Local, None, None, None).unwrap();
        let c = load(home.path()).unwrap();
        assert_eq!(c.mode, Mode::Local);
        assert_eq!(c.remote, None);
        assert_eq!(c.scan, [home.path().join("code")]);
        let leftovers = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "no temp files are left behind");
    }

    #[test]
    fn repo_sync_rules_are_read_and_kept_on_save() {
        let home = tempfile::tempdir().unwrap();
        let file = path(home.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "[[sync]]\nrepo = \"~/code/app\"\nignore = [\"big/\"]\nallow = [\"dev.pem\"]\n",
        )
        .unwrap();
        let rules = |c: &Config| sync_rules(&c.sync, &home.path().join("code/app"));
        let c = load(home.path()).unwrap();
        assert_eq!(rules(&c).ignore, ["big/"]);
        assert_eq!(rules(&c).allow, ["dev.pem"]);
        assert_eq!(
            sync_rules(&c.sync, Path::new("/other")),
            UserSyncConfig::default()
        );
        save(home.path(), Mode::Local, Some("vps"), None, None).unwrap();
        let c = load(home.path()).unwrap();
        assert_eq!(rules(&c).ignore, ["big/"], "saving keeps [[sync]]");
        assert!(parse("[[sync]]\nrepo = \"code\"\n", home.path()).is_err());
    }

    #[test]
    fn saving_refuses_bad_values_and_never_overwrites_a_broken_file() {
        let home = tempfile::tempdir().unwrap();
        assert!(save(home.path(), Mode::Remote, None, None, None).is_err());
        assert!(save(home.path(), Mode::Remote, Some("-oX=y"), None, None).is_err());
        assert!(save(home.path(), Mode::Remote, Some("vps"), None, Some("../x")).is_err());
        assert!(!path(home.path()).exists(), "nothing was written");

        let file = path(home.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "scan = [\n").unwrap();
        let err = save(home.path(), Mode::Local, None, None, None).unwrap_err();
        assert!(err.contains("Fix the file"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "scan = [\n");
    }

    #[test]
    fn a_new_settings_folder_is_private() {
        let home = tempfile::tempdir().unwrap();
        save(home.path(), Mode::Local, Some("vps"), None, None).unwrap();
        let dir = path(home.path()).parent().unwrap().to_path_buf();
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_moved_deck_is_saved_with_the_rest_kept() {
        let home = tempfile::tempdir().unwrap();
        save(
            home.path(),
            Mode::Remote,
            Some("vps"),
            Some("~/.ssh/deck"),
            Some(crate::ssh::LEGACY_DECK),
        )
        .unwrap();
        let saved = save_deck(home.path(), &RemotePath::default()).unwrap();
        assert_eq!(saved.deck, "cyberspace/bin/deck");
        assert_eq!(saved.mode, Mode::Remote);
        assert_eq!(saved.ssh_config.as_deref(), Some("~/.ssh/deck"));
        let text = std::fs::read_to_string(path(home.path())).unwrap();
        assert!(!text.contains("deck ="), "{text}");
    }
}
