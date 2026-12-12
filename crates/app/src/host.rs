//! Host bootstrap over ssh (SPEC 19, step 3): test the host, copy `deck`
//! into its root folder there, set up `deck serve` as a systemd user unit,
//! back up the deck's state to this laptop and put it back, and take it all
//! off again. Every remote command is a plain argv, quoted by `shell_join`;
//! none is a shell script.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use deck_proto::text::clean_line;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ssh::{self, Host, Input, LEGACY_DECK, Ran, RemotePath, Target, Tty};

/// Set this to the folder with the Linux builds of `deck`.
pub const HOST_BIN_ENV: &str = "CYBERSPACE_HOST_BIN";
/// A short command on the host.
const SHORT: Duration = Duration::from_secs(30);
/// Copying `deck` to the host.
const UPLOAD: Duration = Duration::from_secs(600);
/// `deck uninstall`, which deletes every workdir and seed.
const REMOVE: Duration = Duration::from_secs(600);
/// Streaming a backup down, copying one up, and `deck restore`.
const BACKUP: Duration = Duration::from_secs(1800);
/// The largest backup saved on this laptop. A deck's state is far smaller;
/// a host sending more is stopped, so it cannot fill the laptop's disk.
const MAX_BACKUP: u64 = 2 * 1024 * 1024 * 1024;
/// What a backup file's name ends with.
const BACKUP_EXT: &str = ".tar.gz";
/// The longest backup file name.
const MAX_BACKUP_NAME: usize = 200;
/// The oldest tmux the deck runs on (SPEC 12).
const TMUX_MIN: (u32, u32) = (3, 2);
/// The systemd user unit, from the home on the host.
const UNIT_DIR: &str = ".config/systemd/user";
const UNIT_NAME: &str = "cyberspace.service";
/// The file that marks the root folder; `deck` finds its root by it.
const ROOT_MARKER: &str = ".cyberspace-root";
const ROOT_MARKER_TEXT: &str = "cyberspace\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Darwin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    fn name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }
}

/// An OS and CPU that `deck` has builds for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
}

impl Platform {
    /// From the two words of `uname -sm`.
    pub fn from_uname(os: &str, arch: &str) -> Option<Self> {
        let os = match os {
            "Linux" => Os::Linux,
            "Darwin" => Os::Darwin,
            _ => return None,
        };
        let arch = match arch {
            "x86_64" | "amd64" => Arch::X86_64,
            "aarch64" | "arm64" => Arch::Aarch64,
            _ => return None,
        };
        Some(Self { os, arch })
    }

    /// The laptop this app runs on.
    pub fn laptop() -> Option<Self> {
        let os = match std::env::consts::OS {
            "linux" => Os::Linux,
            "macos" => Os::Darwin,
            _ => return None,
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => Arch::X86_64,
            "aarch64" => Arch::Aarch64,
            _ => return None,
        };
        Some(Self { os, arch })
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let os = match self.os {
            Os::Linux => "Linux",
            Os::Darwin => "macOS",
        };
        write!(f, "{os} {}", self.arch.name())
    }
}

/// What `host_test` returns. When `ok` is false, `reason` says why ssh
/// failed. When it is true the host answered; `reason` then names a
/// problem found on it, such as a missing tmux. A missing `deck_version`
/// means `deck` is not installed yet.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deck_version: Option<String>,
    /// The folder that holds everything the deck puts on the host, as you
    /// would type it there: `~/cyberspace`.
    pub root: String,
    pub root_exists: bool,
    /// Found on Linux hosts only.
    pub package_manager: Option<PackageManager>,
    /// The systemd user unit of `deck serve` is enabled.
    pub service: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A package manager on a Linux host, for the system basics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageManager {
    Apt,
    Dnf,
    Yum,
    Apk,
}

impl PackageManager {
    /// In the order they are looked for: `dnf` before `yum`, which newer
    /// Fedora and RHEL keep only as a name for `dnf`.
    const ALL: [PackageManager; 4] = [Self::Apt, Self::Dnf, Self::Yum, Self::Apk];

    fn program(self) -> &'static str {
        match self {
            Self::Apt => "apt-get",
            Self::Dnf => "dnf",
            Self::Yum => "yum",
            Self::Apk => "apk",
        }
    }

    /// The commands that install the system basics, tmux and curl: one
    /// argv each, run in turn. `sudo` goes in front unless you log in as root.
    pub fn basics(self, as_root: bool) -> Vec<Vec<&'static str>> {
        let steps = match self {
            Self::Apt => vec![
                vec!["apt-get", "update"],
                vec!["apt-get", "install", "-y", "tmux", "curl"],
            ],
            Self::Dnf | Self::Yum => vec![vec![self.program(), "install", "-y", "tmux", "curl"]],
            Self::Apk => vec![vec!["apk", "add", "tmux", "curl"]],
        };
        if as_root {
            return steps;
        }
        steps
            .into_iter()
            .map(|step| std::iter::once("sudo").chain(step).collect())
            .collect()
    }
}

/// A host terminal the setup can open (`host_terminal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// tmux and curl from the host's package manager, with sudo.
    SystemBasics,
}

impl Report {
    fn failed(reason: String) -> Self {
        Self {
            reason: Some(reason),
            ..Self::default()
        }
    }
}

/// Run one command on the host. ssh's own failures (exit 255) become an
/// error with their fix; the command's exit code is left to the caller.
pub fn call(
    target: &Target,
    remote: &[&str],
    input: Input<'_>,
    keep: bool,
    limit: Duration,
) -> Result<Ran, String> {
    let ran = ssh::run(target.command(Tty::No, remote)?, input, keep, limit)?;
    if ran.code == Some(255) {
        return Err(ssh::explain(&target.host, &ran.stderr));
    }
    Ok(ran)
}

/// Run one command on the host that must succeed. Returns its stdout.
pub fn must(
    target: &Target,
    remote: &[&str],
    input: Input<'_>,
    keep: bool,
    limit: Duration,
) -> Result<String, String> {
    let ran = call(target, remote, input, keep, limit)?;
    if ran.code == Some(0) {
        return Ok(ran.stdout);
    }
    Err(failed(remote, &target.host, &ran))
}

/// Why a command on the host failed: its exit code and the last line of
/// its stderr.
fn failed(remote: &[&str], host: &Host, ran: &Ran) -> String {
    let said = ran
        .stderr
        .lines()
        .map(|l| clean_line(l, 200))
        .rfind(|l| !l.is_empty());
    let code = ran
        .code
        .map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"));
    format!(
        "`{}` failed on {host} with {code}{}",
        clean_line(&remote.join(" "), 200),
        said.map(|s| format!(": {s}")).unwrap_or_default()
    )
}

fn short(target: &Target, remote: &[&str]) -> Result<String, String> {
    must(target, remote, Input::Nothing, true, SHORT)
}

/// The second word of `tmux 3.4` or `deck 0.1.0`.
fn version_word(out: &str) -> Option<String> {
    let word = out.split_whitespace().nth(1)?;
    let word = clean_line(word, 40);
    (!word.is_empty()).then_some(word)
}

/// `3.2a` and `next-3.4` read as (3, 2) and (3, 4).
fn tmux_number(version: &str) -> Option<(u32, u32)> {
    let v = version.strip_prefix("next-").unwrap_or(version);
    let (major, rest) = v.split_once('.')?;
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The OS and CPU words of `uname -sm`.
fn uname(target: &Target) -> Result<(String, String), String> {
    let out = short(target, &["uname", "-sm"])?;
    let mut words = out.split_whitespace();
    match (words.next(), words.next()) {
        (Some(os), Some(arch)) => Ok((clean_line(os, 40), clean_line(arch, 40))),
        _ => Err(format!(
            "{} answered `uname -sm` with {:?}",
            target.host,
            clean_line(&out, 80)
        )),
    }
}

/// Whether a command on the host exits 0.
fn succeeds(target: &Target, remote: &[&str]) -> Result<bool, String> {
    Ok(call(target, remote, Input::Nothing, false, SHORT)?.code == Some(0))
}

/// The root folder as you would type it on the host.
fn shown_root(root: &str) -> String {
    if root.starts_with('/') {
        root.to_owned()
    } else {
        format!("~/{root}")
    }
}

/// Test the connection and look at the host: OS, CPU, tmux, deck, its
/// root folder and service, and the package manager.
pub fn test(target: &Target, deck: &RemotePath) -> Report {
    let root = deck.root_or_default();
    let mut report = look(target, deck, root).unwrap_or_else(Report::failed);
    report.root = shown_root(root);
    report
}

fn look(target: &Target, deck: &RemotePath, root: &str) -> Result<Report, String> {
    let (os, arch) = uname(target)?;
    let optional = |remote: &[&str]| -> Result<Option<String>, String> {
        let ran = call(target, remote, Input::Nothing, true, SHORT)?;
        Ok(if ran.code == Some(0) {
            version_word(&ran.stdout)
        } else {
            None
        })
    };
    let tmux_version = optional(&["tmux", "-V"])?;
    let deck_version = optional(&[deck.as_str(), "--version"])?;
    let root_exists = succeeds(target, &["test", "-d", root])?;
    let (package_manager, service) = if os == "Linux" {
        (package_manager(target)?, service_enabled(target)?)
    } else {
        (None, false)
    };
    let reason = if Platform::from_uname(&os, &arch).is_none() {
        Some(format!("the deck has no build for {os} {arch}"))
    } else {
        match tmux_version.as_deref().map(tmux_number) {
            None => Some(
                "tmux is not installed on the host. Install tmux 3.2 or newer there: \
                 System basics in the setup does it"
                    .to_owned(),
            ),
            Some(Some(n)) if n < TMUX_MIN => Some(format!(
                "tmux {} on the host is older than 3.2. Install a newer tmux there",
                tmux_version.as_deref().unwrap_or_default()
            )),
            Some(_) => None,
        }
    };
    Ok(Report {
        ok: true,
        os: Some(os),
        arch: Some(arch),
        tmux_version,
        deck_version,
        root: String::new(),
        root_exists,
        package_manager,
        service,
        reason,
    })
}

/// The first package manager on the host that answers `--version`.
pub fn package_manager(target: &Target) -> Result<Option<PackageManager>, String> {
    for pm in PackageManager::ALL {
        if succeeds(target, &[pm.program(), "--version"])? {
            return Ok(Some(pm));
        }
    }
    Ok(None)
}

/// Whether you log in to the host as root, who needs no sudo.
pub fn is_root(target: &Target) -> Result<bool, String> {
    Ok(short(target, &["id", "-u"])?.trim() == "0")
}

/// Whether the deck's systemd user unit is enabled on the host.
fn service_enabled(target: &Target) -> Result<bool, String> {
    succeeds(
        target,
        &["systemctl", "--user", "is-enabled", "--quiet", UNIT_NAME],
    )
}

/// The `deck` binary to copy, with its sha256 (lowercase hex).
#[derive(Debug, PartialEq, Eq)]
pub struct Binary {
    pub path: PathBuf,
    pub sha256: String,
}

/// The folder with the Linux builds: `CYBERSPACE_HOST_BIN`, else `host-bin`
/// next to this program. A debug build run from the repo (`cargo run`) also
/// looks in the repo's `host-bin`, where `scripts/build-host-deck.sh` writes.
pub fn host_bin_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os(HOST_BIN_ENV).filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        if !dir.is_absolute() {
            return Err(format!("{HOST_BIN_ENV} must be an absolute path"));
        }
        return Ok(dir);
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let next_to_app = exe
        .parent()
        .ok_or_else(|| "this program has no folder".to_owned())?
        .join("host-bin");
    if cfg!(debug_assertions) && !next_to_app.is_dir() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-bin");
        if repo.is_dir() {
            return Ok(repo);
        }
    }
    Ok(next_to_app)
}

/// Pick the binary for the host. A host like the laptop gets the laptop's
/// own `deck` (from `laptop_deck`). A Linux host gets
/// `<host_bin>/deck-linux-<arch>`, which must match the sha256 in the
/// `.sha256` file next to it.
pub fn pick_binary(
    host: Platform,
    laptop: Option<Platform>,
    host_bin: &Path,
    laptop_deck: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<Binary, String> {
    if laptop == Some(host) {
        let path = laptop_deck()?;
        let sha256 = sha256_file(&path)?;
        return Ok(Binary { path, sha256 });
    }
    if host.os != Os::Linux {
        return Err(format!(
            "there is no deck build for a {host} host here: install deck there from a \
             {host} machine, or build it there with `cargo build -p deck`"
        ));
    }
    let name = format!("deck-linux-{}", host.arch.name());
    let path = host_bin.join(&name);
    let sums = host_bin.join(format!("{name}.sha256"));
    if !path.is_file() || !sums.is_file() {
        return Err(format!(
            "{} or its .sha256 file is missing. Build it with scripts/build-host-deck.sh \
             (a debug build of the app finds the repo's host-bin by itself), or set \
             {HOST_BIN_ENV} to that host-bin folder",
            path.display()
        ));
    }
    let want = read_sha256_file(&sums)?;
    let got = sha256_file(&path)?;
    if got != want {
        return Err(format!(
            "{} does not match {}. Build it again with scripts/build-host-deck.sh",
            path.display(),
            sums.display()
        ));
    }
    Ok(Binary { path, sha256: got })
}

/// The first word of a `.sha256` file: 64 hex digits.
fn read_sha256_file(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(4096).read_to_string(&mut text))
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    text.split_whitespace()
        .next()
        .filter(|w| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| format!("{} holds no sha256", path.display()))
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    Ok(hex(&hasher.finalize()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Find out what the host is, for [`pick_binary`].
pub fn platform(target: &Target) -> Result<Platform, String> {
    let (os, arch) = uname(target)?;
    Platform::from_uname(&os, &arch).ok_or_else(|| format!("the deck has no build for {os} {arch}"))
}

/// Where Install deck puts the program: the saved deck path, except the
/// old default `.local/bin/deck`, which moves into the root folder.
pub fn install_target(saved: &RemotePath) -> RemotePath {
    if saved.as_str() == LEGACY_DECK {
        RemotePath::default()
    } else {
        saved.clone()
    }
}

/// Copy `binary` to `deck` on the host: into `<deck>.new` first, check its
/// sha256 there, then move it over the old one. A deck in a root folder
/// (`…/cyberspace/bin/deck`) marks that folder with `.cyberspace-root`. Then
/// the deck of the old layout goes, and an enabled service is pointed at
/// the new program and restarted. Returns the version the installed `deck`
/// reports.
pub fn install_deck(
    target: &Target,
    deck: &RemotePath,
    host: Platform,
    binary: &Binary,
) -> Result<String, String> {
    let new = format!("{}.new", deck.as_str());
    if let Some(root) = deck.root() {
        prepare_root(target, root)?;
    }
    short(target, &["mkdir", "-p", "-m", "700", deck.parent()])?;
    // tee writes the file; what it copies to stdout is thrown away here.
    must(
        target,
        &["tee", &new],
        Input::File(&binary.path),
        false,
        UPLOAD,
    )?;
    short(target, &["chmod", "755", &new])?;
    if remote_sha256(target, host.os, &new)? != binary.sha256 {
        let _ = short(target, &["rm", "-f", &new]);
        return Err(format!(
            "the copy of deck on {} has a different sha256 than {}; it was removed. Try again",
            target.host,
            binary.path.display()
        ));
    }
    short(target, &["mv", "-f", &new, deck.as_str()])?;
    let out = short(target, &[deck.as_str(), "--version"])?;
    let version = version_word(&out).ok_or_else(|| {
        format!(
            "the installed deck answered --version with {:?}",
            clean_line(&out, 80)
        )
    })?;
    remove_legacy(target, Some(deck))?;
    if service_enabled(target)? {
        write_unit(target, deck)?;
        short(target, &["systemctl", "--user", "restart", UNIT_NAME])?;
    }
    Ok(version)
}

/// The sha256 of a file on the host, in lowercase hex.
fn remote_sha256(target: &Target, os: Os, path: &str) -> Result<String, String> {
    let argv: &[&str] = match os {
        Os::Linux => &["sha256sum", path],
        Os::Darwin => &["shasum", "-a", "256", path],
    };
    let out = short(target, argv)?;
    Ok(out
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase())
}

/// Only mark a folder we create. A checkout can also be named `cyberspace`,
/// and uninstall treats the marker as permission to delete the whole folder.
fn prepare_root(target: &Target, root: &str) -> Result<(), String> {
    let marker = format!("{root}/{ROOT_MARKER}");
    if succeeds(target, &["test", "-f", &marker])? {
        return Ok(());
    }
    if let Some((parent, _)) = root.rsplit_once('/').filter(|(p, _)| !p.is_empty()) {
        short(target, &["mkdir", "-p", parent])?;
    }
    // No -p here: an existing folder must not become ours.
    if !succeeds(target, &["mkdir", "-m", "700", root])? {
        return Err(format!(
            "Cannot create {} on the host. Choose a new folder or an existing Cyberspace install.",
            shown_root(root)
        ));
    }
    must(
        target,
        &["tee", &marker],
        Input::Bytes(ROOT_MARKER_TEXT.as_bytes().to_vec()),
        false,
        SHORT,
    )?;
    short(target, &["chmod", "600", &marker])?;
    Ok(())
}

/// Remove the deck of the old layout, `~/.local/bin/deck`, when it is
/// ours: its `--version` answers `deck …`. Its deckd is stopped, since the
/// new one cannot take over the old home while it runs. `installed`, when
/// given, is kept even when it is that same file.
fn remove_legacy(target: &Target, installed: Option<&RemotePath>) -> Result<(), String> {
    if let Some(deck) = installed {
        if succeeds(target, &["test", LEGACY_DECK, "-ef", deck.as_str()])? {
            return Ok(());
        }
    }
    let ran = call(
        target,
        &[LEGACY_DECK, "--version"],
        Input::Nothing,
        true,
        SHORT,
    )?;
    if ran.code != Some(0) || ran.stdout.split_whitespace().next() != Some("deck") {
        return Ok(());
    }
    // Moved aside first, so a link that tries again meanwhile cannot start
    // the old deckd after the stop.
    let aside = format!("{LEGACY_DECK}.old");
    short(target, &["mv", "-f", LEGACY_DECK, &aside])?;
    // It fails when no deckd of it runs, which is fine.
    call(target, &[&aside, "stop"], Input::Nothing, false, SHORT)?;
    short(target, &["rm", "-f", &aside])?;
    Ok(())
}

/// What `host_install_service` returns.
#[derive(Debug, Serialize)]
pub struct Service {
    /// For you to run on the host once, so deckd keeps running after you
    /// log out and starts after a reboot. The app never runs sudo.
    pub linger: String,
}

/// The unit file. `%h` is the home folder on the host. A user unit gets a
/// bare PATH, so `~/.local/bin` (where many harness installers put their
/// programs) goes in front of the usual folders; deckd puts the runtimes
/// of the root folder first by itself.
pub fn unit_text(deck: &RemotePath) -> String {
    let program = if deck.is_absolute() {
        deck.as_str().to_owned()
    } else {
        format!("%h/{}", deck.as_str())
    };
    format!(
        "[Unit]\n\
         Description=Cyberspace deckd\n\
         \n\
         [Service]\n\
         Environment=PATH=%h/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n\
         ExecStart={program} serve\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

/// Write the unit for `deck` and have systemd read it again.
fn write_unit(target: &Target, deck: &RemotePath) -> Result<(), String> {
    let unit = format!("{UNIT_DIR}/{UNIT_NAME}");
    short(target, &["mkdir", "-p", UNIT_DIR])?;
    must(
        target,
        &["tee", &unit],
        Input::Bytes(unit_text(deck).into_bytes()),
        false,
        SHORT,
    )?;
    short(target, &["systemctl", "--user", "daemon-reload"])?;
    Ok(())
}

/// Install and start `deck serve` as a systemd user unit (Linux hosts).
/// Done again, it writes the unit anew and restarts the service.
pub fn install_service(target: &Target, deck: &RemotePath) -> Result<Service, String> {
    let os = short(target, &["uname", "-s"])?;
    let os = os.trim();
    if os != "Linux" {
        return Err(format!(
            "the deck's service is a systemd unit, for Linux hosts; {} runs {}",
            target.host,
            clean_line(os, 40)
        ));
    }
    write_unit(target, deck)?;
    short(target, &["systemctl", "--user", "enable", UNIT_NAME])?;
    short(target, &["systemctl", "--user", "restart", UNIT_NAME])?;
    let user = short(target, &["id", "-un"])?;
    let user = user.trim();
    let plain = !user.is_empty()
        && user.len() <= 64
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if !plain {
        return Err(format!(
            "the user name on {} is not a plain name: {:?}",
            target.host,
            clean_line(user, 40)
        ));
    }
    Ok(Service {
        linger: format!("sudo loginctl enable-linger {user}"),
    })
}

/// Take the deck off the host: the service and its unit, then `deck
/// uninstall --yes`, which stops deckd and deletes the root folder (it
/// refuses a folder that does not look like one), with Mutagen's
/// `~/.mutagen` too when `remove_mutagen` holds. A deck of the old layout
/// goes as well. The settings stay as they are.
pub fn uninstall(target: &Target, deck: &RemotePath, remove_mutagen: bool) -> Result<(), String> {
    // The unit may be missing, or systemd itself on a macOS host.
    call(
        target,
        &["systemctl", "--user", "disable", "--now", UNIT_NAME],
        Input::Nothing,
        false,
        SHORT,
    )?;
    short(target, &["rm", "-f", &format!("{UNIT_DIR}/{UNIT_NAME}")])?;
    call(
        target,
        &["systemctl", "--user", "daemon-reload"],
        Input::Nothing,
        false,
        SHORT,
    )?;
    let mut argv = vec![deck.as_str(), "uninstall", "--yes"];
    if remove_mutagen {
        argv.push("--mutagen");
    }
    must(target, &argv, Input::Nothing, false, REMOVE)?;
    remove_legacy(target, None)
}

/// What `host_backup` returns: the new file's name in the backups folder.
#[derive(Debug, Serialize)]
pub struct SavedBackup {
    pub file: String,
    pub bytes: u64,
}

/// One backup on this laptop (`host_backups`).
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct BackupFile {
    pub name: String,
    pub bytes: u64,
    /// Unix seconds.
    pub modified: i64,
}

/// Where backups of the host's deck go on this laptop: `<deck home>/backups`.
pub fn backups_dir(home: &Path) -> PathBuf {
    ssh::deck_home(home).join("backups")
}

/// Save the deck's state on the host into `dir` (SPEC 19): `deck backup`
/// over ssh, its stdout straight into `<host>-<YYYYMMDD-HHMMSS>.tar.gz`
/// (UTC), mode 0600. The file holds the deck's secrets.
pub fn backup(target: &Target, deck: &RemotePath, dir: &Path) -> Result<SavedBackup, String> {
    let remote = [deck.as_str(), "backup"];
    let command = target.command(Tty::No, &remote)?;
    let name = backup_name(target.host.dest(), crate::work::now());
    save_backup(command, &target.host, &remote, dir, &name, MAX_BACKUP)
}

/// Run `command` with its stdout in `<dir>/<name>.part`, which becomes
/// `<name>` once it is a whole gzip file, and is removed otherwise.
fn save_backup(
    command: Command,
    host: &Host,
    remote: &[&str],
    dir: &Path,
    name: &str,
    max: u64,
) -> Result<SavedBackup, String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| fs::set_permissions(dir, Permissions::from_mode(0o700)))
        .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    let path = dir.join(name);
    let part = dir.join(format!("{name}.part"));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)
        .map_err(|e| format!("could not write {}: {e}", part.display()))?;
    let saved = stream_into(command, host, remote, &part, file, max).and_then(|bytes| {
        fs::rename(&part, &path).map_err(|e| format!("could not save {}: {e}", path.display()))?;
        Ok(bytes)
    });
    match saved {
        Ok(bytes) => Ok(SavedBackup {
            file: name.to_owned(),
            bytes,
        }),
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Run `command` with its stdout in `file` (at `part`); the bytes written.
fn stream_into(
    command: Command,
    host: &Host,
    remote: &[&str],
    part: &Path,
    file: File,
    max: u64,
) -> Result<u64, String> {
    let shown = |e: std::io::Error| format!("could not write {}: {e}", part.display());
    let kept = file.try_clone().map_err(shown)?;
    let Some(ran) = ssh::run_into(command, file, BACKUP, max)? else {
        return Err(format!(
            "{host} sent more than {} MiB for the backup, so it was stopped and nothing was saved",
            max / (1024 * 1024)
        ));
    };
    match ran.code {
        Some(0) => {}
        Some(255) => return Err(ssh::explain(host, &ran.stderr)),
        Some(127) => {
            return Err(format!(
                "deck is not installed on {host} (no {}): install it first",
                remote.first().copied().unwrap_or("deck")
            ));
        }
        _ => return Err(failed(remote, host, &ran)),
    }
    kept.sync_all().map_err(shown)?;
    let bytes = kept.metadata().map_err(shown)?.len();
    let mut head = [0u8; 2];
    File::open(part)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|_| format!("{host} sent no backup"))?;
    if head != [0x1f, 0x8b] {
        return Err(format!("what {host} sent is not a gzip file"));
    }
    Ok(bytes)
}

/// `<host name>-<YYYYMMDD-HHMMSS>.tar.gz`, in UTC. `dest` is what ssh
/// connects to (`name` or `user@name`); the name holds only letters,
/// digits and . _ -, and the filter keeps it so.
fn backup_name(dest: &str, now: i64) -> String {
    let name: String = dest
        .rsplit('@')
        .next()
        .unwrap_or(dest)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .take(64)
        .collect();
    format!("{name}-{}{BACKUP_EXT}", utc_stamp(now))
}

/// Unix seconds as `20261211-101500`, in UTC.
fn utc_stamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's method).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// A name `host_backup` makes: letters, digits and . _ -, ending in
/// `.tar.gz`. Never a path.
fn is_backup_name(name: &str) -> bool {
    name.len() > BACKUP_EXT.len()
        && name.len() <= MAX_BACKUP_NAME
        && name.ends_with(BACKUP_EXT)
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The backups in `dir`, newest first. Files with other names (a `.part`
/// still being written) and links are left out.
pub fn list_backups(dir: &Path) -> Result<Vec<BackupFile>, String> {
    let shown = |e: std::io::Error| format!("could not read {}: {e}", dir.display());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(shown(e)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(shown)?;
        let Some(name) = entry
            .file_name()
            .to_str()
            .filter(|n| is_backup_name(n))
            .map(str::to_owned)
        else {
            continue;
        };
        // Not followed: a link is not a backup this app made.
        let meta = entry.metadata().map_err(shown)?;
        if meta.is_file() {
            found.push(BackupFile {
                name,
                bytes: meta.len(),
                modified: meta.mtime(),
            });
        }
    }
    found.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.name.cmp(&a.name))
    });
    Ok(found)
}

/// The backup `name` in `dir`: a name `host_backups` lists, never a path.
pub fn backup_file(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if is_backup_name(name) && list_backups(dir)?.iter().any(|b| b.name == name) {
        Ok(dir.join(name))
    } else {
        Err(format!(
            "there is no backup {:?} in {}",
            clean_line(name, 80),
            dir.display()
        ))
    }
}

/// Put the backup `file` (from [`backup_file`]) in place of the deck's
/// state on the host (SPEC 19): copy it to `<root>/tmp` there, check its
/// sha256, then `deck restore`, which stops deckd and keeps the old state
/// in a before-restore folder. Returns the line deck printed.
pub fn restore(target: &Target, deck: &RemotePath, file: &Path) -> Result<String, String> {
    if !succeeds(target, &[deck.as_str(), "--version"])? {
        return Err(format!(
            "deck is not installed on {} (no {}): install it first",
            target.host,
            deck.as_str()
        ));
    }
    let os = platform(target)?.os;
    let root = deck.root_or_default();
    let tmp = format!("{root}/tmp");
    short(target, &["mkdir", "-p", &tmp])?;
    short(target, &["chmod", "700", root, &tmp])?;
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| format!("no random bytes for a file name: {e}"))?;
    let remote = format!("{tmp}/restore-{}{BACKUP_EXT}", hex(&random));
    let restored = upload_and_restore(target, deck, os, file, &remote);
    if restored.is_err() {
        // `deck restore` removes the file once it is restored, not before.
        let _ = call(target, &["rm", "-f", &remote], Input::Nothing, false, SHORT);
    }
    restored
}

fn upload_and_restore(
    target: &Target,
    deck: &RemotePath,
    os: Os,
    file: &Path,
    remote: &str,
) -> Result<String, String> {
    let sha256 = sha256_file(file)?;
    // Private before a byte of it is written: it holds the deck's secrets.
    short(target, &["touch", remote])?;
    short(target, &["chmod", "600", remote])?;
    // tee writes the file; what it copies to stdout is thrown away here.
    must(target, &["tee", remote], Input::File(file), false, BACKUP)?;
    if remote_sha256(target, os, remote)? != sha256 {
        return Err(format!(
            "the copy of {} on {} has a different sha256; try again",
            file.display(),
            target.host
        ));
    }
    let said = must(
        target,
        &[deck.as_str(), "restore", remote],
        Input::Nothing,
        true,
        BACKUP,
    )?;
    Ok(clean_line(said.trim(), 600))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const MAC_ARM: Platform = Platform {
        os: Os::Darwin,
        arch: Arch::Aarch64,
    };
    const LINUX_X86: Platform = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    const LINUX_ARM: Platform = Platform {
        os: Os::Linux,
        arch: Arch::Aarch64,
    };

    fn never() -> Result<PathBuf, String> {
        panic!("the laptop's deck was not wanted")
    }

    #[test]
    fn uname_words_map_to_platforms() {
        assert_eq!(Platform::from_uname("Linux", "x86_64"), Some(LINUX_X86));
        assert_eq!(Platform::from_uname("Linux", "aarch64"), Some(LINUX_ARM));
        assert_eq!(Platform::from_uname("Darwin", "arm64"), Some(MAC_ARM));
        assert_eq!(Platform::from_uname("FreeBSD", "amd64"), None);
        assert_eq!(Platform::from_uname("Linux", "riscv64"), None);
    }

    #[test]
    fn a_host_like_the_laptop_gets_the_laptops_deck() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = tmp.path().join("deck");
        std::fs::write(&deck, b"abc").unwrap();
        let found = deck.clone();
        let b = pick_binary(MAC_ARM, Some(MAC_ARM), Path::new("/nowhere"), || Ok(found)).unwrap();
        assert_eq!(b.path, deck);
        // sha256("abc")
        assert_eq!(
            b.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_linux_host_gets_the_checked_build_for_its_cpu() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();
        let err = pick_binary(LINUX_X86, Some(MAC_ARM), bin, never).unwrap_err();
        assert!(err.contains("scripts/build-host-deck.sh"), "{err}");
        assert!(err.contains("deck-linux-x86_64"), "{err}");

        std::fs::write(bin.join("deck-linux-x86_64"), b"abc").unwrap();
        std::fs::write(bin.join("deck-linux-aarch64"), b"other").unwrap();
        let err = pick_binary(LINUX_X86, Some(MAC_ARM), bin, never).unwrap_err();
        assert!(err.contains(".sha256 file is missing"), "{err}");

        std::fs::write(
            bin.join("deck-linux-x86_64.sha256"),
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  deck-linux-x86_64\n",
        )
        .unwrap();
        let b = pick_binary(LINUX_X86, Some(MAC_ARM), bin, never).unwrap();
        assert_eq!(b.path, bin.join("deck-linux-x86_64"));
        assert!(b.sha256.starts_with("ba7816bf"));

        // A build that does not match its sum is refused.
        std::fs::write(
            bin.join("deck-linux-aarch64.sha256"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n",
        )
        .unwrap();
        let err = pick_binary(LINUX_ARM, Some(MAC_ARM), bin, never).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        std::fs::write(bin.join("deck-linux-aarch64.sha256"), "not a sum\n").unwrap();
        let err = pick_binary(LINUX_ARM, Some(MAC_ARM), bin, never).unwrap_err();
        assert!(err.contains("holds no sha256"), "{err}");
    }

    #[test]
    fn a_mac_host_unlike_the_laptop_has_no_build() {
        let err = pick_binary(MAC_ARM, Some(LINUX_X86), Path::new("/x"), never).unwrap_err();
        assert!(err.contains("macOS aarch64"), "{err}");
    }

    #[test]
    fn versions_are_read_from_the_second_word() {
        assert_eq!(version_word("tmux 3.5a\n").as_deref(), Some("3.5a"));
        assert_eq!(version_word("deck 0.1.0\n").as_deref(), Some("0.1.0"));
        assert_eq!(version_word("deck\n"), None);
        assert_eq!(tmux_number("3.5a"), Some((3, 5)));
        assert_eq!(tmux_number("next-3.6"), Some((3, 6)));
        assert_eq!(tmux_number("2.9"), Some((2, 9)));
        assert!(tmux_number("3.1c").unwrap() < TMUX_MIN);
        assert_eq!(tmux_number("master"), None);
    }

    #[test]
    fn the_unit_runs_deck_serve_from_the_home_or_an_absolute_path() {
        let unit = unit_text(&RemotePath::default());
        assert!(
            unit.contains("ExecStart=%h/cyberspace/bin/deck serve\n"),
            "{unit}"
        );
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("Environment=PATH=%h/.local/bin:"), "{unit}");
        assert!(!unit.contains("UMask"), "agent files keep normal modes");
        let unit = unit_text(&RemotePath::parse("/opt/deck/deck").unwrap());
        assert!(unit.contains("ExecStart=/opt/deck/deck serve\n"), "{unit}");
    }

    #[test]
    fn the_old_deck_path_installs_into_the_root_folder() {
        let legacy = RemotePath::parse(LEGACY_DECK).unwrap();
        assert_eq!(install_target(&legacy), RemotePath::default());
        let own = RemotePath::parse("/opt/deck/deck").unwrap();
        assert_eq!(install_target(&own), own);
        assert_eq!(
            shown_root(RemotePath::default().root_or_default()),
            "~/cyberspace"
        );
        assert_eq!(shown_root("/srv/cyberspace"), "/srv/cyberspace");
    }

    #[test]
    fn system_basics_run_with_sudo_unless_you_are_root() {
        assert_eq!(
            PackageManager::Apt.basics(false),
            [
                vec!["sudo", "apt-get", "update"],
                vec!["sudo", "apt-get", "install", "-y", "tmux", "curl"],
            ]
        );
        assert_eq!(
            PackageManager::Yum.basics(false),
            [vec!["sudo", "yum", "install", "-y", "tmux", "curl"]]
        );
        assert_eq!(
            PackageManager::Apk.basics(true),
            [vec!["apk", "add", "tmux", "curl"]]
        );
        assert_eq!(
            serde_json::to_value(PackageManager::Dnf).unwrap(),
            serde_json::json!("dnf")
        );
        let preset: Preset = serde_json::from_value(serde_json::json!("system_basics")).unwrap();
        assert_eq!(preset, Preset::SystemBasics);
        assert!(serde_json::from_value::<Preset>(serde_json::json!("rm_rf")).is_err());
    }

    #[test]
    fn the_sha256_of_a_file_is_streamed() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("big");
        std::fs::write(&f, vec![0u8; 3 * 1024 * 1024 + 7]).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut h = Sha256::new();
        h.update(vec![0u8; 3 * 1024 * 1024 + 7]);
        assert_eq!(sha256_file(&f).unwrap(), hex(&h.finalize()));
    }

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn backup_names_carry_the_host_and_the_utc_time() {
        assert_eq!(
            backup_name("me@vps-1.example", 1_765_448_100),
            "vps-1.example-20251211-101500.tar.gz"
        );
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(951_782_400), "20000229-000000");
        assert!(is_backup_name("vps-20251211-101500.tar.gz"));
        for bad in [
            ".tar.gz",
            "../x.tar.gz",
            "a/b.tar.gz",
            ".hidden.tar.gz",
            "-x.tar.gz",
            "x.tar.gz.part",
            "x.tgz",
            "a b.tar.gz",
        ] {
            assert!(!is_backup_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_backup_streams_into_a_private_file_and_a_failure_leaves_none() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("backups");
        let host = Host::parse("vps").unwrap();
        let remote = ["cyberspace/bin/deck", "backup"];
        let name = "vps-20251211-101500.tar.gz";

        let saved = save_backup(
            sh("printf '\\037\\213data'"),
            &host,
            &remote,
            &dir,
            name,
            MAX_BACKUP,
        )
        .unwrap();
        assert_eq!(saved.file, name);
        assert_eq!(saved.bytes, 6);
        assert_eq!(names_in(&dir), [name]);
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"\x1f\x8bdata");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join(name)), 0o600);
        assert_eq!(mode(&dir), 0o700);

        let other = "vps-20251211-101501.tar.gz";
        let failures = [
            (
                sh("printf partial; echo 'no store' >&2; exit 3"),
                "code 3: no store",
            ),
            (sh("exit 127"), "deck is not installed on vps"),
            (sh("printf 'not gzip'"), "not a gzip file"),
            (sh("true"), "sent no backup"),
            // A host that never stops sending is stopped at the cap.
            (sh("cat /dev/zero"), "sent more than 4 MiB"),
        ];
        for (command, want) in failures {
            let err = save_backup(command, &host, &remote, &dir, other, 4 << 20).unwrap_err();
            assert!(err.contains(want), "{err}");
            assert_eq!(names_in(&dir), [name], "after {want}");
        }
    }

    #[test]
    fn backups_are_listed_newest_first_without_other_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("backups");
        assert!(list_backups(&dir).unwrap().is_empty());
        fs::create_dir_all(dir.join("folder.tar.gz")).unwrap();
        let at = |name: &str, secs: u64| {
            fs::write(dir.join(name), b"x").unwrap();
            File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        at("old-20250101-000000.tar.gz", 1_000);
        at("new-20250102-000000.tar.gz", 2_000);
        at("new-20250102-000000.tar.gz.part", 3_000);
        at(".hidden.tar.gz", 3_000);
        at("notes.txt", 3_000);
        std::os::unix::fs::symlink(
            dir.join("old-20250101-000000.tar.gz"),
            dir.join("link.tar.gz"),
        )
        .unwrap();
        let found = list_backups(&dir).unwrap();
        assert_eq!(
            found,
            [
                BackupFile {
                    name: "new-20250102-000000.tar.gz".into(),
                    bytes: 1,
                    modified: 2_000,
                },
                BackupFile {
                    name: "old-20250101-000000.tar.gz".into(),
                    bytes: 1,
                    modified: 1_000,
                },
            ]
        );
    }
}
