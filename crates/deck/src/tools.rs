//! The host's tools (SPEC 19): what this host has, what the deck and the
//! projects need, and how deckd installs what is missing.
//!
//! Runtimes go under `<root>/tools`, each through its installer's own
//! folder setting, and never into your shell profile where the installer
//! allows it:
//!
//! ```text
//! tools/fnm                      fnm; node is tools/fnm/aliases/default/bin
//! tools/pnpm                     PNPM_HOME
//! tools/yarn/bin                 corepack's yarn
//! tools/bun                      BUN_INSTALL
//! tools/uv/bin, tools/uv/python  UV_UNMANAGED_INSTALL, UV_PYTHON_INSTALL_DIR
//! tools/cargo, tools/rustup      CARGO_HOME, RUSTUP_HOME
//! tools/go                       the go.dev tarball
//! ```
//!
//! deckd puts every `tools/*/bin` (and `tools/pnpm`, node's folder) first
//! on the PATH of panes and lookups, and the homes above in panes' env.
//!
//! An install is a list of argv steps that `deck run-steps` runs in a
//! visible pane. A script is downloaded with curl (https only) into
//! `<root>/tmp` and run as `<shell> <file> <args>`: a program with an
//! argv, never a shell string. System packages are `sudo <package
//! manager> …` in the same pane, where you type your password.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use deck_harness::{InstallPlan, Registry};
use deck_proto::text::{clean_line, shell_quote};
use deck_proto::{InstallHow, InstallKind, ProjectInfo, ToolInfo, ToolKind};
use deck_runtime::{MIN_VERSION, parse_version};

use crate::agents;
use crate::manager::speech::PROGRAM as WHISPER_PROGRAM;
use crate::work::Work;

/// Where Go's latest version number is published.
const GO_VERSION_URL: &str = "https://go.dev/VERSION?m=text";
/// The speech model Telegram voice notes use, fetched when whisper installs.
const WHISPER_MODEL: &str = "small";

/// A system package manager, found by its program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Apt,
    Dnf,
    Yum,
    Apk,
}

impl PackageManager {
    /// The first of `apt-get`, `dnf`, `yum`, `apk` on `path`.
    pub fn find(path: &OsStr) -> Option<Self> {
        [
            (Self::Apt, "apt-get"),
            (Self::Dnf, "dnf"),
            (Self::Yum, "yum"),
            (Self::Apk, "apk"),
        ]
        .into_iter()
        .find(|(_, program)| agents::find_program(program, path).is_some())
        .map(|(pm, _)| pm)
    }

    /// The commands that install `packages`, without `sudo`.
    fn steps(self, packages: &[&str]) -> Vec<Vec<String>> {
        let argv = |head: &[&str]| -> Vec<String> {
            head.iter()
                .chain(packages)
                .map(|s| (*s).to_owned())
                .collect()
        };
        match self {
            Self::Apt => vec![
                vec!["apt-get".to_owned(), "update".to_owned()],
                argv(&["apt-get", "install", "-y"]),
            ],
            Self::Dnf => vec![argv(&["dnf", "install", "-y"])],
            Self::Yum => vec![argv(&["yum", "install", "-y"])],
            Self::Apk => vec![argv(&["apk", "add"])],
        }
    }
}

/// The host as the tool list sees it.
#[derive(Debug, Clone)]
pub struct Host<'a> {
    /// `<root>/tools` and `<root>/tmp`.
    pub tools: &'a Path,
    pub tmp: &'a Path,
    /// The PATH lookups use: the runtimes under the root first.
    pub path: &'a OsStr,
    /// The homes of runtimes under the root ([`tool_env`]).
    pub env: BTreeMap<String, String>,
    pub pm: Option<PackageManager>,
    /// Running as root: system packages need no `sudo`.
    pub root_user: bool,
    /// macOS (local mode): system tools come from Homebrew, by hand.
    pub mac: bool,
}

impl<'a> Host<'a> {
    pub fn new(tools: &'a Path, tmp: &'a Path, path: &'a OsStr) -> Self {
        Self {
            tools,
            tmp,
            path,
            env: tool_env(tools),
            pm: PackageManager::find(path),
            root_user: nix::unistd::geteuid().is_root(),
            mac: cfg!(target_os = "macos"),
        }
    }

    fn has(&self, program: &str) -> bool {
        agents::find_program(program, self.path).is_some()
    }

    fn tool(&self, rel: &str) -> String {
        self.tools.join(rel).to_string_lossy().into_owned()
    }
}

/// The folders of runtimes under the root that go first on PATH: every
/// `tools/*/bin`, node's folder from fnm, and `tools/pnpm` (pnpm 10 links
/// itself there). Only folders that exist.
pub fn tool_dirs(tools: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = match fs::read_dir(tools) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.path().join("bin"))
            .filter(|d| d.is_dir())
            .collect(),
        Err(_) => Vec::new(),
    };
    dirs.sort();
    for extra in ["fnm/aliases/default/bin", "pnpm"] {
        let dir = tools.join(extra);
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The homes of runtimes installed under the root, for panes and version
/// checks: cargo and rustc find their toolchains only through
/// `RUSTUP_HOME`, and global installs of pnpm, bun and uv stay in the root.
pub fn tool_env(tools: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (var, rel) in [
        ("CARGO_HOME", "cargo"),
        ("FOUNDRY_DIR", "foundry"),
        ("RUSTUP_HOME", "rustup"),
        ("PNPM_HOME", "pnpm"),
        ("BUN_INSTALL", "bun"),
        ("UV_PYTHON_INSTALL_DIR", "uv/python"),
        ("UV_PYTHON_BIN_DIR", "uv/bin"),
    ] {
        let dir = tools.join(rel);
        if dir.is_dir() {
            env.insert(var.to_owned(), dir.to_string_lossy().into_owned());
        }
    }
    env
}

/// The tools a project needs, for the tool list's "needed by": those of
/// its recorded ecosystems, then those the files at the top of `files`
/// name. Each tool once. The deck installs none of them for a project;
/// you click Install (SPEC 9.7, 19).
pub fn needed_tools(ecosystems: &[String], files: Option<&Path>) -> Vec<&'static str> {
    let named = ecosystems.iter().filter_map(|e| match e.as_str() {
        "node" => Some("node"),
        "python" => Some("python3"),
        "rust" => Some("cargo"),
        "maven" => Some("mvn"),
        "gradle" => Some("gradle"),
        _ => None,
    });
    let found = files.into_iter().flat_map(|root| {
        TOOL_FILES
            .iter()
            .filter(move |(file, _)| fs::metadata(root.join(file)).is_ok_and(|m| m.is_file()))
            .flat_map(|(_, tools)| tools.iter().copied())
    });
    let mut needs: Vec<&'static str> = Vec::new();
    for tool in named.chain(found) {
        if !needs.contains(&tool) {
            needs.push(tool);
        }
    }
    needs
}

/// Files at the top of a project, and the tools each one names.
const TOOL_FILES: &[(&str, &[&str])] = &[
    ("mise.toml", &["mise"]),
    (".tool-versions", &["mise"]),
    (".nvmrc", &["mise"]),
    (".node-version", &["mise"]),
    ("pnpm-lock.yaml", &["pnpm", "node"]),
    ("package-lock.json", &["node"]),
    ("yarn.lock", &["yarn", "node"]),
    ("bun.lock", &["bun"]),
    ("bun.lockb", &["bun"]),
    ("uv.lock", &["uv"]),
    ("poetry.lock", &["poetry"]),
    ("requirements.txt", &["python3"]),
    ("Cargo.lock", &["cargo"]),
    ("go.sum", &["go"]),
    ("Gemfile.lock", &["bundle"]),
    ("composer.lock", &["composer"]),
    // A Foundry (Solidity) project: forge builds and tests it.
    ("foundry.toml", &["foundry"]),
];

/// Where a project's lockfiles are on this host: its seed on a remote
/// host, the repo itself in local mode.
pub fn project_files(p: &ProjectInfo, work: Option<&Work>, remote: bool) -> Option<PathBuf> {
    match work.filter(|w| w.has_seed(&p.id)) {
        Some(w) => Some(w.seed(&p.id)),
        None if !remote && Path::new(&p.repo).is_dir() => Some(PathBuf::from(&p.repo)),
        None => None,
    }
}

/// One tool the deck knows.
struct Spec {
    id: &'static str,
    name: &'static str,
    kind: ToolKind,
    /// Every one must be on PATH.
    programs: &'static [&'static str],
    version: &'static [&'static str],
    required: bool,
    /// Listed even when nothing needs it.
    always: bool,
}

const fn spec(
    id: &'static str,
    name: &'static str,
    kind: ToolKind,
    programs: &'static [&'static str],
    version: &'static [&'static str],
    always: bool,
) -> Spec {
    Spec {
        id,
        name,
        kind,
        programs,
        version,
        required: false,
        always,
    }
}

/// The deck's own tools, then the runtimes, then the optional system
/// packages. Harnesses come after `curl`.
const SPECS: &[Spec] = &[
    Spec {
        required: true,
        ..spec(
            "tmux",
            "tmux",
            ToolKind::System,
            &["tmux"],
            &["tmux", "-V"],
            true,
        )
    },
    Spec {
        required: true,
        ..spec(
            "curl",
            "curl",
            ToolKind::System,
            &["curl"],
            &["curl", "--version"],
            true,
        )
    },
    spec(
        "node",
        "Node.js (with npm)",
        ToolKind::Runtime,
        &["node"],
        &["node", "--version"],
        true,
    ),
    spec(
        "pnpm",
        "pnpm",
        ToolKind::Runtime,
        &["pnpm"],
        &["pnpm", "--version"],
        true,
    ),
    spec(
        "yarn",
        "Yarn",
        ToolKind::Runtime,
        &["yarn"],
        &["yarn", "--version"],
        false,
    ),
    spec(
        "bun",
        "Bun",
        ToolKind::Runtime,
        &["bun"],
        &["bun", "--version"],
        true,
    ),
    spec(
        "uv",
        "uv (Python)",
        ToolKind::Runtime,
        &["uv"],
        &["uv", "--version"],
        true,
    ),
    spec(
        "cargo",
        "Rust (cargo)",
        ToolKind::Runtime,
        &["cargo"],
        &["cargo", "--version"],
        true,
    ),
    spec(
        "go",
        "Go",
        ToolKind::Runtime,
        &["go"],
        &["go", "version"],
        true,
    ),
    spec(
        "mise",
        "mise",
        ToolKind::Runtime,
        &["mise"],
        &["mise", "--version"],
        false,
    ),
    spec(
        "poetry",
        "Poetry",
        ToolKind::Runtime,
        &["poetry"],
        &["poetry", "--version"],
        false,
    ),
    spec(
        "bundle",
        "Bundler",
        ToolKind::Runtime,
        &["bundle"],
        &["bundle", "--version"],
        false,
    ),
    spec(
        "composer",
        "Composer",
        ToolKind::Runtime,
        &["composer"],
        &["composer", "--version"],
        false,
    ),
    spec(
        "mvn",
        "Maven",
        ToolKind::Runtime,
        &["mvn"],
        &["mvn", "--version"],
        false,
    ),
    spec(
        "gradle",
        "Gradle",
        ToolKind::Runtime,
        &["gradle"],
        &["gradle", "--version"],
        false,
    ),
    // Solidity toolkit: forge, cast, anvil and chisel, through foundryup.
    spec(
        "foundry",
        "Foundry",
        ToolKind::Runtime,
        &["forge"],
        &["forge", "--version"],
        true,
    ),
    // Speech to text for Telegram voice notes, on the host (no key).
    spec(
        "whisper",
        "Whisper (voice notes)",
        ToolKind::Runtime,
        &[WHISPER_PROGRAM],
        &[WHISPER_PROGRAM, "--version"],
        true,
    ),
    spec(
        "unzip",
        "unzip",
        ToolKind::System,
        &["unzip"],
        &["unzip", "-v"],
        true,
    ),
    spec(
        "build-tools",
        "Build tools (cc, make)",
        ToolKind::System,
        &["cc", "make"],
        &["cc", "--version"],
        true,
    ),
    spec(
        "python3",
        "Python 3",
        ToolKind::System,
        &["python3"],
        &["python3", "--version"],
        true,
    ),
];

/// A project, as far as the tool list needs it.
#[derive(Debug, Clone, Copy)]
pub struct ProjectUse<'a> {
    pub name: &'a str,
    pub ecosystems: &'a [String],
    /// Where its lockfiles are: the seed on a host, the repo in local mode.
    pub files: Option<&'a Path>,
}

/// One row before its version is read.
struct Row {
    id: String,
    name: String,
    kind: ToolKind,
    path: Option<PathBuf>,
    version_argv: Vec<String>,
    /// tmux older than the deck needs counts as missing.
    min_tmux: bool,
    required: bool,
    needed_by: Vec<String>,
    install: InstallHow,
}

/// Every tool the deck installs or needs, with what is found on this host.
/// Versions are read at the same time, each with a 2 s limit.
pub fn list(
    host: &Host<'_>,
    harnesses: Option<&Registry>,
    projects: &[ProjectUse<'_>],
) -> Vec<ToolInfo> {
    let needs: Vec<(&str, Vec<&str>)> = projects
        .iter()
        .map(|p| (p.name, needed_tools(p.ecosystems, p.files)))
        .collect();
    let users = |ids: &[&str]| -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for (name, list) in &needs {
            let uses = list.iter().any(|tool| ids.contains(tool));
            if uses && !names.iter().any(|n| n == name) {
                names.push((*name).to_owned());
            }
        }
        names
    };
    let mut rows: Vec<Row> = Vec::new();
    for s in SPECS {
        let needed_by = match s.id {
            "tmux" | "curl" => vec!["deck".to_owned()],
            // The node and bun installers unpack zip files.
            "unzip" => users(&["node", "bun"]),
            // Rust needs a linker; Python packages build C code.
            "build-tools" => users(&["cargo", "python3"]),
            "whisper" => vec!["Telegram voice notes".to_owned()],
            id => users(&[id]),
        };
        let found: Option<Vec<PathBuf>> = s
            .programs
            .iter()
            .map(|p| agents::find_program(p, host.path))
            .collect();
        let path = found.and_then(|paths| paths.into_iter().next());
        if !s.always && needed_by.is_empty() && path.is_none() {
            continue;
        }
        rows.push(Row {
            id: s.id.to_owned(),
            name: s.name.to_owned(),
            kind: s.kind,
            path,
            version_argv: s.version.iter().map(|a| (*a).to_owned()).collect(),
            min_tmux: s.id == "tmux",
            required: s.required,
            needed_by,
            install: how(host, &recipe(host, s.id)),
        });
        if s.id == "curl" {
            rows.extend(harness_rows(host, harnesses));
        }
    }
    let versions: Vec<Option<String>> = std::thread::scope(|scope| {
        let jobs: Vec<_> = rows
            .iter()
            .map(|r| {
                let env = &host.env;
                scope.spawn(move || {
                    r.path
                        .as_ref()
                        .and_then(|_| agents::version_in(&r.version_argv, host.path, env))
                })
            })
            .collect();
        jobs.into_iter().map(|j| j.join().ok().flatten()).collect()
    });
    rows.into_iter()
        .zip(versions)
        .map(|(r, version)| {
            let new_enough = !r.min_tmux
                || version
                    .as_deref()
                    .and_then(parse_version)
                    .is_some_and(|v| v >= MIN_VERSION);
            ToolInfo {
                found: r.path.is_some() && new_enough,
                id: r.id,
                name: r.name,
                kind: r.kind,
                version,
                path: r.path.map(|p| p.to_string_lossy().into_owned()),
                required: r.required,
                needed_by: r.needed_by,
                install: Some(r.install),
            }
        })
        .collect()
}

fn harness_rows(host: &Host<'_>, harnesses: Option<&Registry>) -> Vec<Row> {
    let Some(registry) = harnesses else {
        return Vec::new();
    };
    registry
        .iter()
        .map(|h| {
            let m = &h.manifest;
            Row {
                id: m.id.clone(),
                name: m.name.clone(),
                kind: ToolKind::Harness,
                path: agents::find_program(&m.binary, host.path),
                version_argv: m.version_argv().to_vec(),
                min_tmux: false,
                required: false,
                needed_by: vec!["harness".to_owned()],
                install: match m.install_plan() {
                    InstallPlan::Script { .. } => InstallHow {
                        kind: InstallKind::Script,
                        shown: m.install_shown(),
                    },
                    InstallPlan::Manual(text) => InstallHow {
                        kind: InstallKind::Manual,
                        shown: text.to_owned(),
                    },
                },
            }
        })
        .collect()
}

/// How one tool is installed.
enum Recipe {
    /// System packages, through the package manager.
    Packages(Vec<&'static str>),
    Script(Script),
    /// yarn through corepack, which comes with node.
    Corepack,
    /// `whisper-ctranslate2` through `uv tool install`, under `tools/uv`,
    /// with its speech model fetched into `tools/hf`.
    Whisper,
    /// The go.dev tarball, unpacked into `tools/go`.
    Go,
    Manual(String),
}

/// An official install script.
struct Script {
    url: String,
    shell: &'static str,
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
    /// Commands after the script, like `uv python install`.
    then: Vec<Vec<String>>,
    /// Shown instead of the generated line (a harness's own text).
    shown: Option<String>,
}

impl Script {
    fn new(url: &str, shell: &'static str) -> Self {
        Self {
            url: url.to_owned(),
            shell,
            args: Vec::new(),
            env: Vec::new(),
            then: Vec::new(),
            shown: None,
        }
    }
}

fn recipe(host: &Host<'_>, id: &str) -> Recipe {
    let t = |rel: &str| host.tool(rel);
    match id {
        "tmux" | "curl" | "unzip" | "build-tools" | "python3" => system_recipe(host, id),
        "node" => {
            let mut s = Script::new("https://fnm.vercel.app/install", "bash");
            s.args = vec!["--install-dir".into(), t("fnm"), "--skip-shell".into()];
            if host.mac {
                // Else the script uses Homebrew, outside the root.
                s.args.push("--force-install".into());
            }
            s.then = vec![vec![
                t("fnm/fnm"),
                "--fnm-dir".into(),
                t("fnm"),
                "install".into(),
                "--lts".into(),
            ]];
            Recipe::Script(s)
        }
        "pnpm" => {
            let mut s = Script::new("https://get.pnpm.io/install.sh", "sh");
            s.env = vec![
                ("PNPM_HOME", t("pnpm")),
                ("PNPM_NO_MODIFY_PATH", "1".into()),
            ];
            Recipe::Script(s)
        }
        "bun" => {
            let mut s = Script::new("https://bun.sh/install", "bash");
            // A shell it has no profile for: it only prints the PATH line.
            s.env = vec![("BUN_INSTALL", t("bun")), ("SHELL", "/bin/sh".into())];
            Recipe::Script(s)
        }
        "uv" => {
            let mut s = Script::new("https://astral.sh/uv/install.sh", "sh");
            s.env = vec![
                ("UV_UNMANAGED_INSTALL", t("uv/bin")),
                ("UV_NO_MODIFY_PATH", "1".into()),
                ("UV_PYTHON_INSTALL_DIR", t("uv/python")),
                ("UV_PYTHON_BIN_DIR", t("uv/bin")),
            ];
            s.then = vec![vec![t("uv/bin/uv"), "python".into(), "install".into()]];
            Recipe::Script(s)
        }
        "cargo" => {
            let mut s = Script::new("https://sh.rustup.rs", "sh");
            s.args = ["-y", "--no-modify-path", "--profile", "minimal"]
                .map(String::from)
                .to_vec();
            s.env = vec![("CARGO_HOME", t("cargo")), ("RUSTUP_HOME", t("rustup"))];
            Recipe::Script(s)
        }
        "yarn" => Recipe::Corepack,
        "go" => Recipe::Go,
        "foundry" => {
            // The installer puts foundryup in FOUNDRY_DIR/bin and edits no
            // profile; foundryup then installs forge, cast, anvil and chisel
            // next to it.
            let mut s = Script::new("https://foundry.paradigm.xyz", "sh");
            s.args = vec!["-y".into()];
            s.env = vec![("FOUNDRY_DIR", t("foundry"))];
            s.then = vec![vec![t("foundry/bin/foundryup")]];
            Recipe::Script(s)
        }
        "whisper" => Recipe::Whisper,
        other => Recipe::Manual(manual_hint(other, host.mac)),
    }
}

fn system_recipe(host: &Host<'_>, id: &str) -> Recipe {
    if host.mac {
        return Recipe::Manual(
            match id {
                "build-tools" => "xcode-select --install",
                "python3" => "brew install python",
                "curl" => "brew install curl",
                "unzip" => "brew install unzip",
                _ => "brew install tmux",
            }
            .to_owned(),
        );
    }
    let Some(pm) = host.pm else {
        let what = if id == "build-tools" {
            "gcc and make"
        } else {
            id
        };
        return Recipe::Manual(format!("install {what} with your system's package manager"));
    };
    Recipe::Packages(match (id, pm) {
        ("build-tools", PackageManager::Apt) => vec!["build-essential"],
        ("build-tools", PackageManager::Apk) => vec!["build-base"],
        ("build-tools", _) => vec!["gcc", "gcc-c++", "make"],
        ("python3", PackageManager::Apt) => vec!["python3", "python3-venv"],
        ("python3", _) => vec!["python3"],
        ("curl", _) => vec!["curl"],
        ("unzip", _) => vec!["unzip"],
        _ => vec!["tmux"],
    })
}

/// How to install a tool the deck has no installer for.
fn manual_hint(tool: &str, mac: bool) -> String {
    let pick = |m: &str, l: &str| if mac { m.to_owned() } else { l.to_owned() };
    match tool {
        "poetry" => "pipx install poetry".into(),
        "bundle" => "gem install bundler".into(),
        "composer" => pick("brew install composer", "sudo apt install composer"),
        "mise" => "curl https://mise.run | sh".into(),
        "mvn" => pick("brew install maven", "sudo apt install maven"),
        "gradle" => pick("brew install gradle", "sudo apt install gradle"),
        other => format!("install {other}"),
    }
}

/// Go's name for this host in its download file names.
fn go_target() -> Option<String> {
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    Some(format!("{os}-{arch}"))
}

/// `curl` that only speaks https, also after a redirect.
fn download(url: &str, file: &Path) -> Vec<String> {
    let mut argv: Vec<String> = [
        "curl",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "-o",
    ]
    .map(String::from)
    .to_vec();
    argv.push(file.to_string_lossy().into_owned());
    argv.push(url.to_owned());
    argv
}

/// An argv as text for you to read.
fn shown_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|a| shell_quote(a).unwrap_or_else(|_| a.clone()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn sudo(host: &Host<'_>, steps: Vec<Vec<String>>) -> Vec<Vec<String>> {
    if host.root_user {
        return steps;
    }
    steps
        .into_iter()
        .map(|s| std::iter::once("sudo".to_owned()).chain(s).collect())
        .collect()
}

fn how(host: &Host<'_>, recipe: &Recipe) -> InstallHow {
    let (kind, shown) = match recipe {
        Recipe::Packages(packages) => {
            let Some(pm) = host.pm else {
                return manual("install it with your system's package manager");
            };
            let steps = pm.steps(packages);
            if host.root_user || host.has("sudo") {
                (InstallKind::Sudo, joined(&sudo(host, steps)))
            } else {
                (InstallKind::Manual, format!("as root: {}", joined(&steps)))
            }
        }
        Recipe::Script(s) => (InstallKind::Script, script_shown(s)),
        Recipe::Corepack if host.has("corepack") => {
            (InstallKind::Script, shown_argv(&corepack_argv(host)))
        }
        Recipe::Corepack => (
            InstallKind::Manual,
            "install node first, then: corepack enable yarn".to_owned(),
        ),
        Recipe::Whisper if host.has("uv") => (InstallKind::Script, joined(&whisper_steps(host))),
        Recipe::Whisper => (
            InstallKind::Manual,
            format!("install uv first, then: uv tool install {WHISPER_PROGRAM}"),
        ),
        Recipe::Go => match go_target() {
            Some(target) => (
                InstallKind::Script,
                format!(
                    "curl -fsSL https://go.dev/dl/go<latest>.{target}.tar.gz | tar -xz -C {}",
                    shell_quote(&host.tool("")).unwrap_or_default()
                ),
            ),
            None => (
                InstallKind::Manual,
                "see https://go.dev/doc/install".to_owned(),
            ),
        },
        Recipe::Manual(text) => (InstallKind::Manual, text.clone()),
    };
    InstallHow { kind, shown }
}

fn manual(text: &str) -> InstallHow {
    InstallHow {
        kind: InstallKind::Manual,
        shown: text.to_owned(),
    }
}

fn joined(steps: &[Vec<String>]) -> String {
    steps
        .iter()
        .map(|s| shown_argv(s))
        .collect::<Vec<_>>()
        .join(" && ")
}

/// The classic `curl -fsSL <url> | <env> <shell>` line, then what follows.
fn script_shown(s: &Script) -> String {
    let mut line = match &s.shown {
        Some(text) => text.clone(),
        None => {
            let mut line = format!("curl -fsSL {} |", s.url);
            for (k, v) in &s.env {
                line.push_str(&format!(" {k}={}", shell_quote(v).unwrap_or_default()));
            }
            line.push(' ');
            line.push_str(s.shell);
            if !s.args.is_empty() {
                line.push_str(" -s -- ");
                line.push_str(&shown_argv(&s.args));
            }
            line
        }
    };
    for step in &s.then {
        line.push_str(" && ");
        line.push_str(&shown_argv(step));
    }
    line
}

/// `uv tool install` of the speech tool, then its model fetched once, so
/// the first voice note does not wait for the download.
fn whisper_steps(host: &Host<'_>) -> Vec<Vec<String>> {
    let python = host.tool(&format!("uv/tools/{WHISPER_PROGRAM}/bin/python"));
    vec![
        ["uv", "tool", "install", "--python", "3.12", WHISPER_PROGRAM]
            .map(str::to_owned)
            .to_vec(),
        vec![
            python,
            "-c".to_owned(),
            format!("from faster_whisper import download_model; download_model('{WHISPER_MODEL}')"),
        ],
    ]
}

/// uv's tool and Python folders and the model cache, all under the root.
fn whisper_env(host: &Host<'_>) -> BTreeMap<String, String> {
    [
        ("UV_TOOL_DIR", "uv/tools"),
        ("UV_TOOL_BIN_DIR", "uv/bin"),
        ("UV_PYTHON_INSTALL_DIR", "uv/python"),
        ("HF_HOME", "hf"),
    ]
    .iter()
    .map(|(k, rel)| ((*k).to_owned(), host.tool(rel)))
    .collect()
}

fn corepack_argv(host: &Host<'_>) -> Vec<String> {
    vec![
        "corepack".into(),
        "enable".into(),
        "--install-directory".into(),
        host.tool("yarn/bin"),
        "yarn".into(),
    ]
}

/// What an install pane runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Each step's argv, in order; `deck run-steps` stops at the first
    /// that fails.
    pub steps: Vec<Vec<String>>,
    /// More environment for the pane (an installer's folder settings).
    pub env: BTreeMap<String, String>,
    /// Downloads that `deck run-steps` deletes when it ends.
    pub remove: Vec<PathBuf>,
    /// Folders to make first (mode 0700).
    pub dirs: Vec<PathBuf>,
    /// A folder under `tools` to delete first: an old Go tree, which a new
    /// one must not be unpacked over.
    pub clear: Option<&'static str>,
}

/// The install of `id`, a tool or a harness. Go's latest version is asked
/// of go.dev here, with curl.
pub fn plan(host: &Host<'_>, id: &str, harnesses: Option<&Registry>) -> Result<Plan, String> {
    let recipe = if SPECS.iter().any(|s| s.id == id) {
        recipe(host, id)
    } else if let Some(h) = harnesses.and_then(|r| r.get(id)) {
        let m = &h.manifest;
        match m.install_plan() {
            InstallPlan::Script { url, shell, args } => {
                let mut s = Script::new(url, shell.program());
                s.args = args.to_vec();
                s.shown = Some(m.install_shown());
                Recipe::Script(s)
            }
            InstallPlan::Manual(text) => Recipe::Manual(text.to_owned()),
        }
    } else {
        return Err(format!("no tool {id:?} on this host"));
    };
    let mut plan = Plan {
        steps: Vec::new(),
        env: BTreeMap::new(),
        remove: Vec::new(),
        dirs: Vec::new(),
        clear: None,
    };
    let need = |program: &str| -> Result<(), String> {
        if host.has(program) {
            Ok(())
        } else {
            Err(format!(
                "{program} is not installed on this host; install it first"
            ))
        }
    };
    match recipe {
        Recipe::Packages(packages) => {
            let pm = host
                .pm
                .ok_or("no package manager (apt-get, dnf, yum or apk) found")?;
            let steps = pm.steps(&packages);
            if !host.root_user && !host.has("sudo") {
                return Err(format!(
                    "sudo is not installed; as root run: {}",
                    joined(&steps)
                ));
            }
            plan.steps = sudo(host, steps);
        }
        Recipe::Script(s) => {
            need("curl")?;
            need(s.shell)?;
            let file = host.tmp.join(format!("install-{id}.sh"));
            plan.steps.push(download(&s.url, &file));
            let mut run = vec![s.shell.to_owned(), file.to_string_lossy().into_owned()];
            run.extend(s.args);
            plan.steps.push(run);
            plan.steps.extend(s.then);
            plan.env = s.env.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            plan.remove.push(file);
            plan.dirs.push(host.tmp.to_path_buf());
            plan.dirs.push(host.tools.to_path_buf());
        }
        Recipe::Corepack => {
            need("corepack").map_err(|_| "install node first: yarn comes through its corepack")?;
            plan.steps.push(corepack_argv(host));
            plan.dirs.push(host.tools.join("yarn/bin"));
        }
        Recipe::Whisper => {
            need("uv").map_err(|_| "install uv first: whisper comes through uv")?;
            plan.steps = whisper_steps(host);
            plan.env = whisper_env(host);
            plan.dirs = ["uv/tools", "uv/bin", "hf"]
                .iter()
                .map(|rel| host.tools.join(rel))
                .collect();
        }
        Recipe::Go => {
            need("curl")?;
            need("tar")?;
            let target = go_target().ok_or("go.dev has no Go for this system")?;
            let version = latest_go(host.path)?;
            let file = host.tmp.join("go.tgz");
            plan.steps.push(download(
                &format!("https://go.dev/dl/{version}.{target}.tar.gz"),
                &file,
            ));
            plan.steps.push(vec![
                "tar".into(),
                "-xzf".into(),
                file.to_string_lossy().into_owned(),
                "-C".into(),
                host.tool(""),
            ]);
            plan.remove.push(file);
            plan.dirs.push(host.tmp.to_path_buf());
            plan.dirs.push(host.tools.to_path_buf());
            plan.clear = Some("go");
        }
        Recipe::Manual(text) => {
            return Err(format!("the deck cannot install {id} here; {text}"));
        }
    }
    Ok(plan)
}

/// The latest Go release, like `go1.25.5`, from go.dev.
fn latest_go(path: &OsStr) -> Result<String, String> {
    let curl = agents::find_program("curl", path).ok_or("curl is not installed")?;
    let out = Command::new(curl)
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "15",
            GO_VERSION_URL,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or_default().trim();
    let ok = out.status.success()
        && first.len() <= 32
        && first
            .strip_prefix("go")
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    if ok {
        Ok(first.to_owned())
    } else {
        Err(format!(
            "cannot read the latest Go version from {GO_VERSION_URL} ({})",
            clean_line(first, 60)
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn program(dir: &Path, name: &str, script: &str) {
        let p = dir.join(name);
        fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        // macOS checks a new program the first time it runs, which can
        // pass the 2 s version limit while many tests run at once.
        let _ = Command::new(&p).output();
    }

    fn host<'a>(tools: &'a Path, tmp: &'a Path, path: &'a OsStr) -> Host<'a> {
        Host {
            tools,
            tmp,
            path,
            env: tool_env(tools),
            pm: PackageManager::find(path),
            root_user: false,
            mac: false,
        }
    }

    fn row<'a>(list: &'a [ToolInfo], id: &str) -> &'a ToolInfo {
        list.iter()
            .find(|t| t.id == id)
            .unwrap_or_else(|| panic!("no {id} in {list:?}"))
    }

    #[test]
    fn tools_come_from_ecosystems_and_lockfiles_once() {
        let tmp = tempfile::tempdir().unwrap();
        for f in [
            "pnpm-lock.yaml",
            "package-lock.json",
            "uv.lock",
            "go.sum",
            ".nvmrc",
        ] {
            fs::write(tmp.path().join(f), "").unwrap();
        }
        // A folder with a lockfile's name names nothing.
        fs::create_dir(tmp.path().join("Cargo.lock")).unwrap();
        assert_eq!(
            needed_tools(&["node".into(), "gradle".into()], Some(tmp.path())),
            ["node", "gradle", "mise", "pnpm", "uv", "go"]
        );
        // With no seed, only the ecosystems count.
        assert_eq!(
            needed_tools(&["python".into(), "rust".into()], None),
            ["python3", "cargo"]
        );
    }

    #[test]
    fn the_list_shows_what_is_found_with_versions_and_who_needs_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        program(&bin, "tmux", "echo 'tmux 3.4'");
        program(&bin, "node", "echo v22.11.0");
        program(&bin, "make", "exit 0");
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("pnpm-lock.yaml"), "").unwrap();
        let tools = dir.path().join("root/tools");
        let tmp = dir.path().join("root/tmp");
        let path = bin.clone().into_os_string();
        let h = host(&tools, &tmp, &path);
        let eco = vec!["node".to_owned()];
        let rust = vec!["rust".to_owned()];
        let projects = [
            ProjectUse {
                name: "api",
                ecosystems: &eco,
                files: Some(&repo),
            },
            ProjectUse {
                name: "engine",
                ecosystems: &rust,
                files: None,
            },
        ];
        let list = list(&h, None, &projects);

        let tmux = row(&list, "tmux");
        assert!(tmux.found && tmux.required, "{tmux:?}");
        assert_eq!(tmux.version.as_deref(), Some("tmux 3.4"));
        assert_eq!(
            tmux.path.as_deref(),
            Some(bin.join("tmux").to_str().unwrap())
        );
        assert_eq!(tmux.needed_by, ["deck"]);
        let curl = row(&list, "curl");
        assert!(!curl.found && curl.required && curl.version.is_none());
        // No package manager on this PATH: by hand.
        assert_eq!(curl.install.as_ref().unwrap().kind, InstallKind::Manual);

        let node = row(&list, "node");
        assert!(node.found);
        assert_eq!(node.version.as_deref(), Some("v22.11.0"));
        assert_eq!(node.needed_by, ["api"]);
        let pnpm = row(&list, "pnpm");
        assert!(!pnpm.found && !pnpm.required);
        assert_eq!(pnpm.needed_by, ["api"]);
        let how = pnpm.install.as_ref().unwrap();
        assert_eq!(how.kind, InstallKind::Script);
        assert!(
            how.shown.contains("https://get.pnpm.io/install.sh"),
            "{how:?}"
        );
        assert!(
            how.shown.contains(tools.join("pnpm").to_str().unwrap()),
            "{how:?}"
        );
        assert_eq!(row(&list, "cargo").needed_by, ["engine"]);
        assert!(row(&list, "go").needed_by.is_empty(), "listed, optional");
        // cc is missing, so the build tools are, and a rust project needs them.
        let build = row(&list, "build-tools");
        assert!(!build.found);
        assert_eq!(build.needed_by, ["engine"]);
        assert_eq!(row(&list, "unzip").needed_by, ["api"]);
        // Tools nobody needs and nobody has are not listed.
        assert!(list.iter().all(|t| t.id != "yarn" && t.id != "mise"));

        // A tmux older than 3.2 is not good enough.
        program(&bin, "tmux", "echo 'tmux 3.1c'");
        let list = super::list(&h, None, &[]);
        let tmux = row(&list, "tmux");
        assert!(!tmux.found);
        assert_eq!(tmux.version.as_deref(), Some("tmux 3.1c"));
    }

    #[test]
    fn runtimes_under_the_root_go_first_with_their_homes() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        for d in [
            "bun/bin",
            "cargo/bin",
            "rustup",
            "pnpm",
            "fnm/node-versions/v22/installation/bin",
            "fnm/aliases",
            "go/bin",
            "notes",
        ] {
            fs::create_dir_all(tools.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(
            tools.join("fnm/node-versions/v22/installation"),
            tools.join("fnm/aliases/default"),
        )
        .unwrap();
        let dirs = tool_dirs(&tools);
        let want: Vec<PathBuf> = [
            "bun/bin",
            "cargo/bin",
            "go/bin",
            "fnm/aliases/default/bin",
            "pnpm",
        ]
        .iter()
        .map(|d| tools.join(d))
        .collect();
        assert_eq!(dirs, want);
        let env = tool_env(&tools);
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["BUN_INSTALL", "CARGO_HOME", "PNPM_HOME", "RUSTUP_HOME"]
        );
        assert!(tool_dirs(&dir.path().join("none")).is_empty());
    }

    #[test]
    fn installs_are_argv_steps_with_downloads_into_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        for p in ["curl", "bash", "sh", "apt-get", "sudo"] {
            program(&bin, p, "exit 0");
        }
        let tools = dir.path().join("root/tools");
        let tmp = dir.path().join("root/tmp");
        let path = bin.clone().into_os_string();
        let h = host(&tools, &tmp, &path);
        let s = |p: &Path| p.to_str().unwrap().to_owned();

        let bun = plan(&h, "bun", None).unwrap();
        let file = tmp.join("install-bun.sh");
        assert_eq!(
            bun.steps,
            [
                download("https://bun.sh/install", &file),
                vec!["bash".to_owned(), s(&file)],
            ]
        );
        assert_eq!(
            bun.steps[0][..8],
            [
                "curl",
                "-fsSL",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--tlsv1.2",
                "-o"
            ]
        );
        assert_eq!(bun.env.get("BUN_INSTALL"), Some(&s(&tools.join("bun"))));
        assert_eq!(bun.remove, [file]);
        assert!(bun.dirs.contains(&tmp));

        // Foundry: the installer into tools/foundry, then foundryup itself,
        // both with FOUNDRY_DIR there; nothing in your home.
        let foundry = plan(&h, "foundry", None).unwrap();
        let file = tmp.join("install-foundry.sh");
        assert_eq!(
            foundry.steps,
            [
                download("https://foundry.paradigm.xyz", &file),
                vec!["sh".to_owned(), s(&file), "-y".to_owned()],
                vec![s(&tools.join("foundry/bin/foundryup"))],
            ]
        );
        assert_eq!(
            foundry.env.get("FOUNDRY_DIR"),
            Some(&s(&tools.join("foundry")))
        );
        let project = dir.path().join("sol");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("foundry.toml"), "[profile.default]\n").unwrap();
        assert_eq!(needed_tools(&[], Some(&project)), ["foundry"]);

        let cargo = plan(&h, "cargo", None).unwrap();
        assert_eq!(
            cargo.steps[1],
            [
                "sh",
                &s(&tmp.join("install-cargo.sh")),
                "-y",
                "--no-modify-path",
                "--profile",
                "minimal"
            ]
        );
        assert_eq!(
            cargo.env.get("RUSTUP_HOME"),
            Some(&s(&tools.join("rustup")))
        );
        let uv = plan(&h, "uv", None).unwrap();
        assert_eq!(uv.steps.len(), 3);
        assert_eq!(
            uv.steps[2],
            [
                s(&tools.join("uv/bin/uv")),
                "python".into(),
                "install".into()
            ]
        );

        // whisper comes through uv, and everything it fetches stays in the root.
        assert!(
            plan(&h, "whisper", None)
                .unwrap_err()
                .contains("install uv first")
        );
        program(&bin, "uv", "exit 0");
        let whisper = plan(&h, "whisper", None).unwrap();
        assert_eq!(
            whisper.steps[0],
            [
                "uv",
                "tool",
                "install",
                "--python",
                "3.12",
                "whisper-ctranslate2"
            ]
        );
        assert_eq!(
            whisper.steps[1][0],
            s(&tools.join("uv/tools/whisper-ctranslate2/bin/python"))
        );
        for (var, rel) in [
            ("UV_TOOL_DIR", "uv/tools"),
            ("UV_TOOL_BIN_DIR", "uv/bin"),
            ("HF_HOME", "hf"),
        ] {
            assert_eq!(whisper.env.get(var), Some(&s(&tools.join(rel))), "{var}");
        }

        // System packages: two steps in the pane, each with sudo.
        let curl = plan(&h, "curl", None).unwrap();
        assert_eq!(
            curl.steps,
            [
                ["sudo", "apt-get", "update"].map(String::from).to_vec(),
                ["sudo", "apt-get", "install", "-y", "curl"]
                    .map(String::from)
                    .to_vec(),
            ]
        );
        let list = list(&h, None, &[]);
        let how = row(&list, "tmux").install.clone().unwrap();
        assert_eq!(how.kind, InstallKind::Sudo);
        assert_eq!(
            how.shown,
            "sudo apt-get update && sudo apt-get install -y tmux"
        );
        let root = Host {
            root_user: true,
            ..h.clone()
        };
        assert_eq!(plan(&root, "unzip", None).unwrap().steps[1][0], "apt-get");

        // A harness installs from its manifest's script.
        let reg = Registry::load(None).unwrap();
        let omp = plan(&h, "omp", Some(&reg)).unwrap();
        let file = tmp.join("install-omp.sh");
        assert_eq!(
            omp.steps,
            [
                download("https://omp.sh/install", &file),
                vec!["sh".to_owned(), s(&file)],
            ]
        );
        assert_eq!(omp.remove, [file]);
        let list = super::list(&h, Some(&reg), &[]);
        let omp_row = row(&list, "omp");
        assert_eq!(omp_row.kind, ToolKind::Harness);
        assert_eq!(omp_row.needed_by, ["harness"]);
        assert_eq!(
            omp_row.install.as_ref().unwrap().shown,
            "curl -fsSL https://omp.sh/install | sh"
        );

        // Nothing the deck cannot do runs.
        assert!(
            plan(&h, "mvn", None)
                .unwrap_err()
                .contains("cannot install")
        );
        assert!(plan(&h, "nope", None).unwrap_err().contains("no tool"));
        let yarn = plan(&h, "yarn", None).unwrap_err();
        assert!(yarn.contains("install node first"), "{yarn}");
        fs::remove_file(bin.join("curl")).unwrap();
        assert!(
            plan(&h, "bun", None)
                .unwrap_err()
                .contains("curl is not installed")
        );
    }
}
