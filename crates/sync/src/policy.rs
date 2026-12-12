//! The ignore rules of a sync session (SPEC 9.4).
//!
//! [`build_policy`] puts the rules in this order. Like gitignore, a later
//! rule wins over an earlier one:
//!
//! 1. The repo's own ignores: every `.gitignore`, `.git/info/exclude` and
//!    the global excludes file, rewritten to root-relative patterns.
//! 2. The `.git` file of a worktree, dependency folders, build output and
//!    caches.
//! 3. Secrets, always on. They come after the repo's rules, so a repo line
//!    like `!.env.production` cannot bring a secret back.
//! 4. `.npmrc` and `.yarnrc.yml` files that hold an auth token.
//! 5. The user's own extras (`sync.ignore`).
//! 6. The user's own exceptions (`sync.allow`): exact paths only.
//!
//! Files in the repo can only add ignores. Exceptions come only from the
//! user's deck config.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

use crate::translate::{escape_path, translate_line};
use crate::{SyncError, join_rel, read_small, sorted_entries};

/// The most a `.gitignore` or exclude file may hold.
const MAX_IGNORE_FILE: u64 = 1 << 20;
/// The most of an `.npmrc` or `.yarnrc.yml` the deck reads. A bigger one
/// is treated as if it held a token.
const MAX_TOKEN_FILE: u64 = 1 << 20;
/// The longest path `sync.allow` takes.
const MAX_ALLOW_PATH: usize = 4096;

/// The folders `--ignore-vcs` makes Mutagen skip. Mutagen skips them only
/// when they are folders.
pub(crate) const VCS_NAMES: &[&str] = &[".git", ".svn", ".hg", ".bzr", "_darcs"];

/// `--ignore-vcs` skips `.git` folders only, but in a worktree or a
/// submodule `.git` is a file that names a laptop path. This pattern
/// keeps that file home too.
const GIT_FILE: &str = ".git";

/// Secrets, exactly as SPEC 9.4 point 2 lists them. The order matters:
/// the template exceptions must follow `.env.*`.
pub(crate) const SECRET_PATTERNS: &[&str] = &[
    ".env",
    ".env.*",
    "!.env.example",
    "!.env.sample",
    "!.env.template",
    "!.env.dist",
    "!.env.defaults",
    ".envrc",
    ".dev.vars",
    ".netrc",
    ".pypirc",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.jks",
    "*.keystore",
    "*.ppk",
    "*.kdbx",
    "id_rsa*",
    "id_ecdsa*",
    "id_ed25519*",
    "secrets.*",
    "*.secret",
    "credentials.json",
    "*-credentials.json",
    "service-account*.json",
    "kubeconfig",
    "*.tfstate",
    "*.tfstate.*",
    ".aws/",
    ".ssh/",
    ".gnupg/",
    ".terraform/",
];

/// The `.env` templates that the secret rules let through.
const TEMPLATES: &[&str] = &[
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.dist",
    ".env.defaults",
];

/// Dependency and cache folders that never sync, in any repo.
const ALWAYS: &[&str] = &[
    "node_modules/",
    ".pnpm-store/",
    "bower_components/",
    "__pycache__/",
    ".DS_Store",
    ".cache/",
];

/// Build and cache folders of tools with no marker file of their own.
const OTHERS: &[&str] = &[
    ".dart_tool/",
    "Pods/",
    "DerivedData/",
    ".stack-work/",
    "zig-cache/",
];

/// Files that can hold a registry login. SPEC 9.4 names `.npmrc` and
/// `.yarnrc.yml`; `.yarnrc` (yarn v1) can hold the same kind of token.
const TOKEN_FILES: &[&str] = &[".npmrc", ".yarnrc.yml", ".yarnrc"];

/// Keys that mark a registry login in a token file. SPEC 9.4 names the
/// first two; the others are the same files' password and basic-auth keys.
const TOKEN_KEYS: &[&str] = &[
    "_authToken",
    "npmAuthToken",
    "_auth",
    "_password",
    "npmAuthIdent",
];

/// A language ecosystem found in the repo. Each one adds the folders its
/// tools install into or build into (SPEC 9.4 point 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    /// `package.json`
    Node,
    /// `pyproject.toml` or `requirements*.txt`
    Python,
    /// `Cargo.toml`
    Rust,
    /// `pom.xml`
    Maven,
    /// `build.gradle` or `build.gradle.kts`
    Gradle,
}

impl Ecosystem {
    pub const ALL: [Ecosystem; 5] = [
        Ecosystem::Node,
        Ecosystem::Python,
        Ecosystem::Rust,
        Ecosystem::Maven,
        Ecosystem::Gradle,
    ];

    /// The ecosystem a marker file names, if any.
    fn from_marker(name: &str) -> Option<Ecosystem> {
        match name {
            "package.json" => Some(Ecosystem::Node),
            "pyproject.toml" => Some(Ecosystem::Python),
            "Cargo.toml" => Some(Ecosystem::Rust),
            "pom.xml" => Some(Ecosystem::Maven),
            "build.gradle" | "build.gradle.kts" => Some(Ecosystem::Gradle),
            n if n.starts_with("requirements") && n.ends_with(".txt") => Some(Ecosystem::Python),
            _ => None,
        }
    }

    /// The patterns this ecosystem adds.
    pub fn patterns(self) -> &'static [&'static str] {
        match self {
            Ecosystem::Node => &[
                ".next/",
                ".nuxt/",
                ".svelte-kit/",
                ".turbo/",
                ".parcel-cache/",
                ".angular/",
                ".expo/",
                "coverage/",
            ],
            Ecosystem::Python => &[
                ".venv/",
                "venv/",
                ".mypy_cache/",
                ".pytest_cache/",
                ".ruff_cache/",
                ".tox/",
            ],
            Ecosystem::Rust | Ecosystem::Maven => &["target/"],
            Ecosystem::Gradle => &[".gradle/", "build/"],
        }
    }
}

/// The sync settings of one repo in the user's deck config (`sync.ignore`,
/// `sync.allow`). Never read from a file in the repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSyncConfig {
    /// More patterns to ignore, in gitignore syntax, relative to the root.
    /// Exceptions (`!…`) are refused: they belong in `allow`.
    pub ignore: Vec<String>,
    /// Exact relative paths that sync even though a rule ignores them.
    pub allow: Vec<String>,
}

/// What [`build_policy`] needs besides the repo itself.
#[derive(Debug, Clone, Default)]
pub struct PolicyOptions {
    /// The user's global git excludes file (`core.excludesFile`). Finding
    /// it is the caller's job. A missing file is skipped.
    pub global_excludes: Option<PathBuf>,
    pub user: UserSyncConfig,
}

/// The ignore rules of one sync session. Build it with [`build_policy`];
/// the fields are for display and must not be changed.
#[derive(Debug, Clone, Serialize)]
pub struct Policy {
    /// Mutagen ignore patterns, in order. A later pattern wins.
    pub patterns: Vec<String>,
    /// Always true: `.git` and the other version control folders never sync.
    pub ignore_vcs: bool,
    /// The ecosystems found in the repo.
    pub ecosystems: Vec<Ecosystem>,
    /// `.npmrc` and `.yarnrc.yml` files kept on the laptop because they
    /// hold a token. Relative paths.
    pub token_files: Vec<String>,
    /// `sync.allow` paths that a secret rule would ignore. The deck shows
    /// a warning for each.
    pub allowed_sensitive: Vec<String>,
    #[serde(skip)]
    matcher: Gitignore,
}

impl Policy {
    /// Whether the session will skip this path. `rel_path` is relative to
    /// the sync root, with `/` between parts. As in git and Mutagen, a path
    /// inside an ignored folder is ignored, whatever later rules say.
    /// Paths that leave the root (`..`, absolute) count as ignored.
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        ignored_top_down(&self.matcher, self.ignore_vcs, rel_path, is_dir)
    }

    /// The Mutagen flags for these rules: `--ignore-vcs`, then one
    /// `--ignore=<pattern>` for each pattern.
    ///
    /// Mutagen reads `--ignore` as a comma-separated list (CSV). So a
    /// pattern with a comma, a quote or a line break is passed as one
    /// quoted CSV field, `--ignore="a,b"`, or Mutagen would split it.
    pub fn mutagen_args(&self) -> Vec<String> {
        let mut args = Vec::with_capacity(self.patterns.len() + 1);
        if self.ignore_vcs {
            args.push("--ignore-vcs".to_owned());
        }
        args.extend(self.patterns.iter().map(|p| ignore_flag(p)));
        args
    }

    /// Whether the rules skip this entry, given that its folder is not
    /// skipped. For walks that never enter an ignored folder.
    pub(crate) fn ignored_entry(&self, rel: &str, is_dir: bool) -> bool {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        (self.ignore_vcs && is_dir && VCS_NAMES.contains(&name))
            || self.matcher.matched(rel, is_dir).is_ignore()
    }
}

/// Build the ignore rules for the repo or worktree at `root`.
pub fn build_policy(root: &Path, opts: &PolicyOptions) -> Result<Policy, SyncError> {
    if !root.is_dir() {
        return Err(SyncError::NotDir(root.to_path_buf()));
    }
    let found = walk_repo(root, opts.global_excludes.as_deref())?;
    let mut rules = Rules::new();
    // Secret and token rules alone, to tell which exceptions are sensitive.
    let mut secrets = Rules::new();

    // 1. The repo's own ignores.
    for pattern in found.repo_patterns {
        rules.add(pattern)?;
    }

    // 2. The `.git` file, then dependencies, build output and caches.
    rules.add(GIT_FILE)?;
    for pattern in ALWAYS.iter().chain(OTHERS) {
        rules.add(*pattern)?;
    }
    let mut seen = BTreeSet::new();
    for eco in &found.ecosystems {
        for pattern in eco.patterns() {
            if seen.insert(*pattern) {
                rules.add(*pattern)?;
            }
        }
    }

    // 3. Secrets.
    for pattern in SECRET_PATTERNS {
        rules.add(*pattern)?;
        secrets.add(*pattern)?;
    }
    // The template exceptions just above must not undo the repo's own
    // ignores: a template that the repo ignores stays ignored.
    for path in &found.ignored_templates {
        rules.add(anchored(path))?;
    }

    // 4. Token files.
    let mut token_files = found.token_files;
    for path in &token_files {
        rules.add(anchored(path))?;
        secrets.add(anchored(path))?;
    }

    // 5. The user's extras.
    for pattern in &opts.user.ignore {
        let pattern = check_user_ignore(pattern)?;
        rules.add_user(pattern)?;
    }

    // 6. The user's exceptions. Token files that an exception could open
    // count as secrets: the walk does not see them when the repo ignores
    // their folder.
    let allow = check_allows(&opts.user.allow)?;
    let opened_tokens = token_files_under(root, &allow)?;
    for path in &opened_tokens {
        if !token_files.contains(path) {
            secrets.add(anchored(path))?;
        }
    }
    let allowed_sensitive = add_allows(root, &allow, &mut rules, &secrets.matcher()?)?;

    // A token file inside an allowed folder stays ignored, unless the user
    // named that file itself. A named one syncs, and `allowed_sensitive`
    // lists it.
    for path in opened_tokens {
        if !allow.contains(&path.as_str()) && !token_files.contains(&path) {
            rules.add(anchored(&path))?;
            token_files.push(path);
        }
    }
    token_files.retain(|path| !allow.contains(&path.as_str()));
    token_files.sort();

    Ok(Policy {
        matcher: rules.matcher()?,
        patterns: rules.patterns,
        ignore_vcs: true,
        ecosystems: found.ecosystems.into_iter().collect(),
        token_files,
        allowed_sensitive,
    })
}

/// A list of patterns and a matcher for them, kept in step: a pattern
/// that the matcher cannot read never reaches Mutagen either.
struct Rules {
    patterns: Vec<String>,
    builder: GitignoreBuilder,
}

impl Rules {
    fn new() -> Self {
        // Root `.`: paths are matched as given, relative to the sync root.
        Rules {
            patterns: Vec::new(),
            builder: GitignoreBuilder::new("."),
        }
    }

    /// Add a pattern that the deck made. It is always valid.
    fn add(&mut self, pattern: impl Into<String>) -> Result<(), SyncError> {
        let pattern = pattern.into();
        self.builder
            .add_line(None, &pattern)
            .map_err(|e| SyncError::Rules(e.to_string()))?;
        self.patterns.push(pattern);
        Ok(())
    }

    /// Add a pattern from the user's config.
    fn add_user(&mut self, pattern: &str) -> Result<(), SyncError> {
        self.builder
            .add_line(None, pattern)
            .map_err(|e| SyncError::Ignore {
                pattern: pattern.to_owned(),
                reason: e.to_string(),
            })?;
        self.patterns.push(pattern.to_owned());
        Ok(())
    }

    fn matcher(&self) -> Result<Gitignore, SyncError> {
        self.builder
            .build()
            .map_err(|e| SyncError::Rules(e.to_string()))
    }
}

/// A pattern that matches exactly one path, from the root.
fn anchored(rel: &str) -> String {
    format!("/{}", escape_path(rel))
}

/// Whether a path is ignored, checked from the root down: once a folder
/// is ignored, nothing inside it can come back. This is how git and
/// Mutagen work, since neither looks inside an ignored folder.
pub(crate) fn ignored_top_down(m: &Gitignore, vcs: bool, rel: &str, is_dir: bool) -> bool {
    let rel = rel.strip_prefix("./").unwrap_or(rel);
    let (rel, is_dir) = match rel.strip_suffix('/') {
        Some(rest) => (rest, true),
        None => (rel, is_dir),
    };
    if rel.is_empty() {
        // The sync root itself.
        return false;
    }
    let mut start = 0;
    loop {
        let next = rel[start..].find('/').map(|i| start + i);
        let end = next.unwrap_or(rel.len());
        let part = &rel[start..end];
        if part.is_empty() || part == "." || part == ".." {
            // An absolute path, `a//b` or a path that leaves the root.
            return true;
        }
        let part_is_dir = next.is_some() || is_dir;
        if vcs && part_is_dir && VCS_NAMES.contains(&part) {
            return true;
        }
        if m.matched(&rel[..end], part_is_dir).is_ignore() {
            return true;
        }
        match next {
            Some(slash) => start = slash + 1,
            None => return false,
        }
    }
}

/// Check one `sync.ignore` pattern and return it without spaces at the ends.
fn check_user_ignore(pattern: &str) -> Result<&str, SyncError> {
    let refuse = |reason: &str| {
        Err(SyncError::Ignore {
            pattern: pattern.to_owned(),
            reason: reason.to_owned(),
        })
    };
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return refuse("it is empty");
    }
    if trimmed.chars().any(char::is_control) {
        return refuse("it holds a control character");
    }
    if trimmed.starts_with('!') {
        return refuse("exceptions belong in sync.allow, as exact paths");
    }
    if trimmed.starts_with('#') {
        return refuse("a pattern cannot start with #");
    }
    let body = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let body = body.strip_suffix('/').unwrap_or(body);
    if body
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        // Mutagen cleans such a path first and would match something else.
        return refuse("it must not hold ., .. or empty parts");
    }
    Ok(trimmed)
}

/// Check every `sync.allow` path and drop repeats.
fn check_allows(allow: &[String]) -> Result<Vec<&str>, SyncError> {
    let mut out: Vec<&str> = Vec::with_capacity(allow.len());
    for path in allow {
        check_allow(path)?;
        if !out.contains(&path.as_str()) {
            out.push(path);
        }
    }
    Ok(out)
}

/// An exception must name one exact path inside the repo.
fn check_allow(path: &str) -> Result<(), SyncError> {
    let refuse = |reason| {
        Err(SyncError::Allow {
            path: path.to_owned(),
            reason,
        })
    };
    if path.is_empty() {
        return refuse("it is empty");
    }
    if path.len() > MAX_ALLOW_PATH {
        return refuse("it is too long");
    }
    if path.starts_with('/') {
        return refuse("it must be relative to the repo root");
    }
    if path.trim() != path {
        return refuse("it starts or ends with a space");
    }
    if path.chars().any(char::is_control) {
        return refuse("it holds a control character");
    }
    for part in path.split('/') {
        if part.is_empty() {
            return refuse("it has an empty part");
        }
        if part == "." || part == ".." {
            return refuse("it must not hold . or ..");
        }
        if VCS_NAMES.contains(&part) {
            return refuse("version control folders never sync");
        }
    }
    if path.contains(['*', '?', '[', ']', '{', '}', '\\']) {
        return refuse("it must be an exact path, not a pattern");
    }
    Ok(())
}

/// Add the `sync.allow` exceptions and return the ones that a secret rule
/// would ignore.
///
/// git and Mutagen never look inside an ignored folder, so `!/a/b` alone
/// does nothing when `a/` is ignored. For such a path the deck opens each
/// ignored folder on the way (`!/a/`), ignores everything else in it again
/// (`/a/*`), and only then lets the path itself through. So exactly the
/// named path syncs, and nothing next to it.
fn add_allows(
    root: &Path,
    allow: &[&str],
    rules: &mut Rules,
    secrets: &Gitignore,
) -> Result<Vec<String>, SyncError> {
    if allow.is_empty() {
        return Ok(Vec::new());
    }
    let before = rules.matcher()?;
    // Ordered by depth, so a folder is opened before the folders inside it.
    let mut opened: BTreeSet<(usize, &str)> = BTreeSet::new();
    for path in allow {
        let mut open = false;
        for (depth, (slash, _)) in path.match_indices('/').enumerate() {
            let folder = &path[..slash];
            if allow.contains(&folder) {
                // The whole folder is an exception of its own.
                open = false;
                continue;
            }
            if open || before.matched(folder, true).is_ignore() {
                open = true;
                opened.insert((depth, folder));
            }
        }
    }
    for (_, folder) in &opened {
        let folder = escape_path(folder);
        rules.add(format!("!/{folder}/"))?;
        rules.add(format!("/{folder}/*"))?;
    }
    let mut sensitive = Vec::new();
    for path in allow {
        rules.add(format!("!{}", anchored(path)))?;
        let is_dir = fs::symlink_metadata(root.join(path)).is_ok_and(|m| m.is_dir());
        if ignored_top_down(secrets, true, path, is_dir) {
            sensitive.push((*path).to_owned());
        }
    }
    Ok(sensitive)
}

/// What one walk of the repo finds.
#[derive(Default)]
struct Found {
    /// Translated patterns of every ignore file, weakest first.
    repo_patterns: Vec<String>,
    ecosystems: BTreeSet<Ecosystem>,
    token_files: Vec<String>,
    /// `.env` templates that the repo's own rules ignore.
    ignored_templates: Vec<String>,
}

/// The translated rules of one ignore file, linked to the weaker ones.
struct Level {
    matcher: Gitignore,
    parent: Option<Rc<Level>>,
}

/// A folder waiting to be walked.
struct Frame {
    abs: PathBuf,
    rel: String,
    levels: Option<Rc<Level>>,
    /// Inside a build or dependency folder: marker files there do not
    /// count (a `package.json` deep in `.venv` is not a Node project).
    in_output: bool,
}

/// Walk the repo once: collect the ignore files, the ecosystems and the
/// token files. Folders that the repo ignores are not entered, so their
/// `.gitignore` files are not read, as in git. Neither are folders that
/// every policy ignores by name (`node_modules/`, `.aws/`, …), nor
/// version control folders. Symbolic links are not followed.
///
/// Build folders of an ecosystem (`target/`, `build/`, `.venv/`, …) wait
/// until the rest of the repo is walked. Then the ecosystems are known:
/// a build folder that the policy ignores is skipped, the others are
/// walked. Marker files inside build folders never count, so the answer
/// cannot change during that second part.
fn walk_repo(root: &Path, global: Option<&Path>) -> Result<Found, SyncError> {
    let mut found = Found::default();
    // The global file is weaker than `.git/info/exclude`, and both are
    // weaker than any `.gitignore`. Both speak about paths from the root.
    let mut levels = None;
    if let Some(path) = global {
        if let Some(text) = read_small(path, MAX_IGNORE_FILE)? {
            levels = push_level(levels, &text, "", &mut found.repo_patterns)?;
        }
    }
    if let Some(dir) = git_common_dir(root) {
        if let Some(text) = read_small(&dir.join("info").join("exclude"), MAX_IGNORE_FILE)? {
            levels = push_level(levels, &text, "", &mut found.repo_patterns)?;
        }
    }

    let mut stack = vec![Frame {
        abs: root.to_path_buf(),
        rel: String::new(),
        levels,
        in_output: false,
    }];
    let mut deferred = Vec::new();
    let mut second_part = false;
    loop {
        let Some(frame) = stack.pop() else {
            if second_part {
                break;
            }
            second_part = true;
            stack = deferred
                .drain(..)
                .rev()
                .filter(|f: &Frame| !build_folder_ignored(&found.ecosystems, file_name(&f.rel)))
                .collect();
            continue;
        };
        let mut levels = frame.levels;
        if let Some(text) = read_tree_file(&frame.abs.join(".gitignore"))? {
            levels = push_level(levels, &text, &frame.rel, &mut found.repo_patterns)?;
        }
        let entries = sorted_entries(&frame.abs).map_err(|e| SyncError::io(&frame.abs, e))?;
        let mut dirs = Vec::new();
        for entry in entries {
            let os_name = entry.file_name();
            // Mutagen only syncs names that are valid UTF-8.
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if VCS_NAMES.contains(&name) {
                continue;
            }
            let kind = entry
                .file_type()
                .map_err(|e| SyncError::io(&entry.path(), e))?;
            let rel = join_rel(&frame.rel, name);
            if repo_ignored(levels.as_deref(), &rel, kind.is_dir()) {
                if kind.is_file() && TEMPLATES.contains(&name) {
                    found.ignored_templates.push(rel);
                }
                continue;
            }
            if kind.is_dir() {
                if names_folder(ALWAYS, name)
                    || names_folder(OTHERS, name)
                    || names_folder(SECRET_PATTERNS, name)
                {
                    continue;
                }
                let is_build = Ecosystem::ALL
                    .iter()
                    .any(|e| names_folder(e.patterns(), name));
                let next = Frame {
                    abs: entry.path(),
                    rel,
                    levels: levels.clone(),
                    in_output: frame.in_output || is_build,
                };
                if !is_build {
                    dirs.push(next);
                } else if !second_part {
                    deferred.push(next);
                } else if !build_folder_ignored(&found.ecosystems, name) {
                    dirs.push(next);
                }
            } else if kind.is_file() {
                if let Some(eco) = Ecosystem::from_marker(name).filter(|_| !frame.in_output) {
                    found.ecosystems.insert(eco);
                }
                if TOKEN_FILES.contains(&name) && has_token(&entry.path()) {
                    found.token_files.push(rel);
                }
            }
        }
        stack.extend(dirs.into_iter().rev());
    }
    Ok(found)
}

/// Whether the ecosystems found make the policy ignore a folder by name.
fn build_folder_ignored(ecosystems: &BTreeSet<Ecosystem>, name: &str) -> bool {
    ecosystems.iter().any(|e| names_folder(e.patterns(), name))
}

/// The last part of a relative path.
fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Read an ignore file inside the repo. Like git, do not follow it when
/// it is a symbolic link.
fn read_tree_file(path: &Path) -> Result<Option<String>, SyncError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => read_small(path, MAX_IGNORE_FILE),
        _ => Ok(None),
    }
}

/// One `--ignore` flag. See [`Policy::mutagen_args`].
fn ignore_flag(pattern: &str) -> String {
    if pattern.contains([',', '"', '\n', '\r']) {
        format!("--ignore=\"{}\"", pattern.replace('"', "\"\""))
    } else {
        format!("--ignore={pattern}")
    }
}

/// Translate one ignore file found in folder `dir` and put its rules on
/// top of `parent`.
fn push_level(
    parent: Option<Rc<Level>>,
    text: &str,
    dir: &str,
    out: &mut Vec<String>,
) -> Result<Option<Rc<Level>>, SyncError> {
    let mut builder = GitignoreBuilder::new(".");
    let mut any = false;
    for line in text.lines() {
        let Some(pattern) = translate_line(line, dir) else {
            continue;
        };
        // A line the glob engine cannot read is dropped from both the walk
        // and the Mutagen list, so the two always agree.
        if builder.add_line(None, &pattern).is_ok() {
            out.push(pattern);
            any = true;
        }
    }
    if !any {
        return Ok(parent);
    }
    let matcher = builder
        .build()
        .map_err(|e| SyncError::Rules(e.to_string()))?;
    Ok(Some(Rc::new(Level { matcher, parent })))
}

/// Whether the repo's own rules ignore an entry whose folder is not
/// ignored. The strongest file decides: the deepest `.gitignore` first.
fn repo_ignored(levels: Option<&Level>, rel: &str, is_dir: bool) -> bool {
    let mut level = levels;
    while let Some(l) = level {
        match l.matcher.matched(rel, is_dir) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => level = l.parent.as_deref(),
        }
    }
    false
}

/// Whether one of `patterns` ignores the folder `name` by name.
fn names_folder(patterns: &[&str], name: &str) -> bool {
    patterns.iter().any(|p| p.strip_suffix('/') == Some(name))
}

/// Whether an `.npmrc` or `.yarnrc.yml` holds a registry login. A file
/// the deck cannot read, or one too big to read, counts as holding one:
/// when in doubt it stays on the laptop.
fn has_token(path: &Path) -> bool {
    let mut buf = Vec::new();
    let read = fs::File::open(path).and_then(|f| f.take(MAX_TOKEN_FILE + 1).read_to_end(&mut buf));
    if read.is_err() || buf.len() as u64 > MAX_TOKEN_FILE {
        return true;
    }
    TOKEN_KEYS
        .iter()
        .any(|key| buf.windows(key.len()).any(|w| w == key.as_bytes()))
}

/// Token files that the `sync.allow` paths name or hold, at any depth,
/// sorted. Skips version control folders and does not follow symbolic
/// links.
fn token_files_under(root: &Path, allow: &[&str]) -> Result<Vec<String>, SyncError> {
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for path in allow {
        let abs = root.join(path);
        match fs::symlink_metadata(&abs) {
            Ok(meta) if meta.is_dir() => stack.push((abs, (*path).to_owned())),
            Ok(meta)
                if meta.is_file() && TOKEN_FILES.contains(&file_name(path)) && has_token(&abs) =>
            {
                out.push((*path).to_owned());
            }
            _ => {}
        }
    }
    while let Some((abs, rel)) = stack.pop() {
        for entry in sorted_entries(&abs).map_err(|e| SyncError::io(&abs, e))? {
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if VCS_NAMES.contains(&name) {
                continue;
            }
            let kind = entry
                .file_type()
                .map_err(|e| SyncError::io(&entry.path(), e))?;
            if kind.is_dir() {
                stack.push((entry.path(), join_rel(&rel, name)));
            } else if kind.is_file() && TOKEN_FILES.contains(&name) && has_token(&entry.path()) {
                out.push(join_rel(&rel, name));
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The git folder that holds `info/exclude`. In a worktree, `.git` is a
/// file that points at the worktree's own git folder, and that folder
/// names the shared one in its `commondir` file.
fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else if meta.is_file() {
        let text = read_small(&dot_git, 4096).ok()??;
        let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        root.join(target)
    } else {
        return None;
    };
    match read_small(&git_dir.join("commondir"), 4096) {
        Ok(Some(common)) => Some(git_dir.join(common.trim())),
        _ => Some(git_dir),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::process::Command;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
        }
        dir
    }

    fn policy(dir: &tempfile::TempDir) -> Policy {
        build_policy(dir.path(), &PolicyOptions::default()).unwrap()
    }

    fn with_user(
        dir: &tempfile::TempDir,
        ignore: &[&str],
        allow: &[&str],
    ) -> Result<Policy, SyncError> {
        let user = UserSyncConfig {
            ignore: ignore.iter().map(|s| s.to_string()).collect(),
            allow: allow.iter().map(|s| s.to_string()).collect(),
        };
        build_policy(
            dir.path(),
            &PolicyOptions {
                global_excludes: None,
                user,
            },
        )
    }

    #[test]
    fn secrets_never_sync() {
        let dir = tree(&[]);
        let p = policy(&dir);
        for path in [
            ".env",
            ".env.local",
            "config/.env.production",
            "id_ed25519",
            "id_ed25519.pub",
            "deploy/id_rsa",
            "prod.tfstate",
            "infra/prod.tfstate.backup",
            "certs/server.pem",
            "app/secrets.yaml",
            "gcp/service-account-prod.json",
            ".envrc",
            ".netrc",
        ] {
            assert!(p.is_ignored(path, false), "{path} must be ignored");
        }
        assert!(p.is_ignored(".aws", true));
        assert!(p.is_ignored(".aws/credentials", false));
        assert!(p.is_ignored("home/.ssh/config", false));
        assert!(p.is_ignored(".terraform/providers/x", false));
        for path in [
            ".env.example",
            "web/.env.sample",
            ".env.template",
            ".env.dist",
            ".env.defaults",
        ] {
            assert!(!p.is_ignored(path, false), "{path} is a template and syncs");
        }
        assert!(!p.is_ignored("src/main.rs", false));
        assert!(!p.is_ignored("README.md", false));
    }

    #[test]
    fn repo_exceptions_cannot_bring_secrets_back() {
        let dir = tree(&[(".gitignore", "!.env.production\n!*.pem\n!.aws/\n")]);
        let p = policy(&dir);
        assert!(p.is_ignored(".env.production", false));
        assert!(p.is_ignored("config/.env.production", false));
        assert!(p.is_ignored("server.pem", false));
        assert!(p.is_ignored(".aws/config", false));
    }

    #[test]
    fn a_template_the_repo_ignores_stays_ignored() {
        let dir = tree(&[
            (".gitignore", ".env.example\n"),
            (".env.example", "A=1\n"),
            (".env.sample", "A=1\n"),
        ]);
        let p = policy(&dir);
        assert!(p.is_ignored(".env.example", false));
        assert!(!p.is_ignored(".env.sample", false));
    }

    #[test]
    fn nested_gitignore_speaks_about_its_own_folder() {
        let dir = tree(&[
            ("packages/web/.gitignore", "dist\n/build\n"),
            ("packages/web/package.json", "{}"),
        ]);
        let p = policy(&dir);
        assert!(p.patterns.contains(&"/packages/web/**/dist".to_owned()));
        assert!(p.patterns.contains(&"/packages/web/build".to_owned()));
        assert!(p.is_ignored("packages/web/dist", true));
        assert!(p.is_ignored("packages/web/x/dist", true));
        assert!(p.is_ignored("packages/web/x/dist/a.js", false));
        assert!(!p.is_ignored("dist", true));
        assert!(!p.is_ignored("packages/dist", true));
        assert!(p.is_ignored("packages/web/build", true));
        assert!(!p.is_ignored("packages/web/x/build", true));
        assert!(!p.is_ignored("build", true));
    }

    #[test]
    fn ignored_folders_are_not_read() {
        let dir = tree(&[
            (".gitignore", "vendor/\n"),
            ("vendor/.gitignore", "!keep.txt\nsecret-ish\n"),
            ("vendor/lib/package.json", "{}"),
            ("vendor/.npmrc", "//r/:_authToken=x\n"),
        ]);
        let p = policy(&dir);
        assert!(
            p.patterns.iter().all(|pat| !pat.contains("/vendor/")
                && !pat.contains("keep.txt")
                && !pat.contains("secret-ish")),
            "{:?}",
            p.patterns
        );
        assert!(p.ecosystems.is_empty());
        assert!(p.token_files.is_empty());
        assert!(p.is_ignored("vendor/keep.txt", false));
    }

    #[test]
    fn info_exclude_and_global_excludes_apply() {
        let dir = tree(&[(".git/info/exclude", "notes.txt\n")]);
        let global = dir.path().join("global-ignore");
        fs::write(&global, "*.swp\n").unwrap();
        let opts = PolicyOptions {
            global_excludes: Some(global),
            user: UserSyncConfig::default(),
        };
        let p = build_policy(dir.path(), &opts).unwrap();
        assert!(p.is_ignored("notes.txt", false));
        assert!(p.is_ignored("src/main.rs.swp", false));
        assert!(!p.is_ignored("src/main.rs", false));
        // The repo's own files win over the global file.
        fs::write(dir.path().join(".gitignore"), "!keep.swp\n").unwrap();
        let p = build_policy(dir.path(), &opts).unwrap();
        assert!(!p.is_ignored("keep.swp", false));
        assert!(p.is_ignored("other.swp", false));
    }

    #[test]
    fn worktree_reads_the_shared_exclude_file() {
        let base = tree(&[
            ("main/.git/info/exclude", "wt-only.txt\n"),
            ("main/.git/worktrees/wt/commondir", "../..\n"),
        ]);
        let gitdir = base.path().join("main/.git/worktrees/wt");
        fs::create_dir_all(base.path().join("wt")).unwrap();
        fs::write(
            base.path().join("wt/.git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        let p = build_policy(&base.path().join("wt"), &PolicyOptions::default()).unwrap();
        assert!(p.is_ignored("wt-only.txt", false));
        assert!(
            p.is_ignored(".git", false),
            "the .git file of a worktree never syncs"
        );
    }

    #[test]
    fn node_repo_ignores_its_dependencies() {
        let dir = tree(&[("package.json", "{}")]);
        let p = policy(&dir);
        assert_eq!(p.ecosystems, vec![Ecosystem::Node]);
        assert!(p.is_ignored("node_modules", true));
        assert!(p.is_ignored("packages/a/node_modules", true));
        assert!(p.is_ignored("packages/a/node_modules/x/index.js", false));
        assert!(p.is_ignored(".next", true));
        assert!(p.is_ignored("apps/site/.next/cache", false));
        assert!(!p.is_ignored("src/index.js", false));
    }

    #[test]
    fn node_folders_only_for_node() {
        let p = policy(&tree(&[("README.md", "")]));
        assert!(p.ecosystems.is_empty());
        assert!(!p.is_ignored(".next", true));
        assert!(!p.is_ignored("coverage", true));
        // These hold for every repo.
        assert!(p.is_ignored("node_modules", true));
        assert!(p.is_ignored("x/__pycache__", true));
        assert!(p.is_ignored(".DS_Store", false));
    }

    #[test]
    fn target_only_for_rust_and_maven() {
        assert!(policy(&tree(&[("Cargo.toml", "")])).is_ignored("target", true));
        assert!(policy(&tree(&[("pom.xml", "")])).is_ignored("target", true));
        assert!(policy(&tree(&[("crates/a/Cargo.toml", "")])).is_ignored("target", true));
        let none = policy(&tree(&[("package.json", "{}")]));
        assert!(!none.is_ignored("target", true));
        assert!(!none.is_ignored("build", true));
        let gradle = policy(&tree(&[("build.gradle.kts", "")]));
        assert_eq!(gradle.ecosystems, vec![Ecosystem::Gradle]);
        assert!(gradle.is_ignored("build", true));
        assert!(gradle.is_ignored("app/.gradle", true));
        assert!(!gradle.is_ignored("target", true));
        let both = policy(&tree(&[("Cargo.toml", ""), ("pom.xml", "")]));
        assert_eq!(both.patterns.iter().filter(|p| *p == "target/").count(), 1);
    }

    #[test]
    fn markers_inside_build_folders_do_not_count() {
        let p = policy(&tree(&[
            (".venv/lib/pkg/package.json", "{}"),
            ("target/x/pom.xml", ""),
        ]));
        assert!(p.ecosystems.is_empty(), "{:?}", p.ecosystems);
    }

    #[test]
    fn build_folders_wait_for_the_ecosystems() {
        let token = "//r/:_authToken=x\n";
        // `target/` comes before `zz/Cargo.toml` in the walk, yet the walk
        // knows it is ignored and does not read it.
        let rust = policy(&tree(&[
            ("target/.gitignore", "!keep\n"),
            ("target/x/.npmrc", token),
            ("zz/Cargo.toml", ""),
        ]));
        assert_eq!(rust.ecosystems, vec![Ecosystem::Rust]);
        assert!(rust.token_files.is_empty());
        assert!(
            rust.patterns.iter().all(|p| !p.contains("keep")),
            "{:?}",
            rust.patterns
        );
        assert!(rust.is_ignored("target/x/.npmrc", false));
        // Without Rust or Maven, `target/` syncs, so it is read like any folder.
        let other = policy(&tree(&[
            ("target/.gitignore", "*.o\n"),
            ("target/x/.npmrc", token),
        ]));
        assert_eq!(other.token_files, vec!["target/x/.npmrc".to_owned()]);
        assert!(other.is_ignored("target/x/a.o", false));
        assert!(!other.is_ignored("target/x/a.c", false));
    }

    #[test]
    fn python_markers() {
        let p = policy(&tree(&[("requirements-dev.txt", "")]));
        assert_eq!(p.ecosystems, vec![Ecosystem::Python]);
        assert!(p.is_ignored(".venv", true));
        assert!(p.is_ignored("svc/.pytest_cache", true));
    }

    #[test]
    fn npmrc_with_a_token_stays_home() {
        let dir = tree(&[
            (".npmrc", "//registry.npmjs.org/:_authToken=npm_abc\n"),
            (
                "packages/a/.yarnrc.yml",
                "npmRegistries:\n  x:\n    npmAuthToken: \"abc\"\n",
            ),
            ("packages/b/.yarnrc.yml", "nodeLinker: node-modules\n"),
            ("packages/c/.npmrc", "save-exact=true\n"),
        ]);
        let p = policy(&dir);
        assert_eq!(
            p.token_files,
            vec![".npmrc".to_owned(), "packages/a/.yarnrc.yml".to_owned()]
        );
        assert!(p.is_ignored(".npmrc", false));
        assert!(p.is_ignored("packages/a/.yarnrc.yml", false));
        assert!(!p.is_ignored("packages/b/.yarnrc.yml", false));
        assert!(!p.is_ignored("packages/c/.npmrc", false));
        // The pattern names that one file only.
        assert!(!p.is_ignored("other/.npmrc", false));
    }

    #[test]
    fn npmrc_without_a_token_syncs() {
        let p = policy(&tree(&[(
            ".npmrc",
            "registry=https://registry.npmjs.org/\n",
        )]));
        assert!(p.token_files.is_empty());
        assert!(!p.is_ignored(".npmrc", false));
    }

    #[test]
    fn user_extras_are_ignored() {
        let dir = tree(&[]);
        let p = with_user(&dir, &["docs/private/", " *.bak "], &[]).unwrap();
        assert!(p.is_ignored("docs/private", true));
        assert!(p.is_ignored("docs/private/plan.md", false));
        assert!(p.is_ignored("x/y.bak", false));
        assert!(!p.is_ignored("docs/public.md", false));
        assert!(p.patterns.contains(&"*.bak".to_owned()));
    }

    #[test]
    fn bad_user_extras_are_refused() {
        let dir = tree(&[]);
        for bad in [
            "!.env", "", "  ", "#x", "a\nb", "/", "a//b", "a/../b", "./x", "x/.",
        ] {
            assert!(
                matches!(with_user(&dir, &[bad], &[]), Err(SyncError::Ignore { .. })),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn allow_opens_exactly_one_path() {
        let dir = tree(&[("config/dev.key", "k"), ("config/prod.key", "k")]);
        let p = with_user(&dir, &[], &["config/dev.key", "src/a.rs"]).unwrap();
        assert!(!p.is_ignored("config/dev.key", false));
        assert!(p.is_ignored("config/prod.key", false));
        assert!(p.is_ignored("dev.key", false));
        assert!(p.is_ignored("other/config/dev.key", false));
        assert_eq!(p.allowed_sensitive, vec!["config/dev.key".to_owned()]);
        assert_eq!(p.patterns.last().map(String::as_str), Some("!/src/a.rs"));
    }

    #[test]
    fn allow_refuses_patterns_and_escapes() {
        let dir = tree(&[]);
        for bad in [
            "config/*.key",
            "config/dev.?ey",
            "[ab].key",
            "{a,b}.key",
            "a\\b",
            "../outside.key",
            "config/../x.key",
            "./x.key",
            "/etc/passwd",
            "a//b",
            "a/",
            "",
            " x.key",
            ".git/config",
            "sub/.git",
        ] {
            assert!(
                matches!(with_user(&dir, &[], &[bad]), Err(SyncError::Allow { .. })),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn allow_inside_an_ignored_folder() {
        let dir = tree(&[
            (".aws/config", ""),
            (".aws/credentials", ""),
            (".aws/sso/cache/x.json", ""),
        ]);
        let p = with_user(&dir, &[], &[".aws/config", ".aws/sso/cache/x.json"]).unwrap();
        assert!(!p.is_ignored(".aws", true));
        assert!(!p.is_ignored(".aws/config", false));
        assert!(p.is_ignored(".aws/credentials", false));
        assert!(p.is_ignored(".aws/other", true));
        assert!(!p.is_ignored(".aws/sso/cache/x.json", false));
        assert!(p.is_ignored(".aws/sso/cache/y.json", false));
        assert!(p.is_ignored(".aws/sso/z", false));
        assert_eq!(
            p.allowed_sensitive,
            vec![".aws/config".to_owned(), ".aws/sso/cache/x.json".to_owned()]
        );
    }

    #[test]
    fn allow_of_a_folder_and_a_path_inside_it() {
        let dir = tree(&[(".gitignore", "fixtures/\n"), ("fixtures/a.json", "")]);
        let p = with_user(&dir, &[], &["fixtures", "fixtures/b.pem"]).unwrap();
        assert!(!p.is_ignored("fixtures/a.json", false));
        assert!(!p.is_ignored("fixtures/b.pem", false));
        assert!(
            p.is_ignored("fixtures/c.pem", false),
            "secret rules still hold inside"
        );
        assert_eq!(p.allowed_sensitive, vec!["fixtures/b.pem".to_owned()]);
    }

    #[test]
    fn token_files_in_an_allowed_folder_stay_home() {
        let dir = tree(&[
            (".gitignore", "fixtures/\n"),
            ("fixtures/data.json", "{}"),
            ("fixtures/.npmrc", "//r/:_authToken=x\n"),
        ]);
        let p = with_user(&dir, &[], &["fixtures"]).unwrap();
        assert!(!p.is_ignored("fixtures/data.json", false));
        assert!(p.is_ignored("fixtures/.npmrc", false));
        assert_eq!(p.token_files, vec!["fixtures/.npmrc".to_owned()]);
        assert!(p.allowed_sensitive.is_empty());
        // Named on its own, the file syncs, with a warning.
        let p = with_user(&dir, &[], &["fixtures", "fixtures/.npmrc"]).unwrap();
        assert!(!p.is_ignored("fixtures/.npmrc", false));
        assert_eq!(p.allowed_sensitive, vec!["fixtures/.npmrc".to_owned()]);
    }

    #[test]
    fn version_control_never_syncs() {
        let dir = tree(&[(".gitignore", "!.git\n")]);
        let p = with_user(&dir, &[], &[]).unwrap();
        assert!(p.ignore_vcs);
        assert!(p.is_ignored(".git", true));
        assert!(p.is_ignored(".git/config", false));
        assert!(p.is_ignored("sub/.hg/store", false));
        assert!(p.is_ignored("x/_darcs", true));
        // The `.git` file of a worktree or submodule, which Mutagen's
        // `--ignore-vcs` does not cover.
        assert!(p.is_ignored(".git", false));
        assert!(p.is_ignored("vendor/lib/.git", false));
        // Mutagen skips the other names only as folders. The preview
        // must say the same.
        assert!(!p.is_ignored(".hg", false));
    }

    #[test]
    fn odd_paths() {
        let p = policy(&tree(&[]));
        assert!(!p.is_ignored("", true));
        assert!(!p.is_ignored("./src/main.rs", false));
        assert!(p.is_ignored("./.env", false));
        assert!(p.is_ignored("../x", false));
        assert!(p.is_ignored("/etc/passwd", false));
        assert!(p.is_ignored("a//b", false));
        assert!(
            p.is_ignored(".aws/", false),
            "a trailing slash means a folder"
        );
    }

    #[test]
    fn mutagen_args_keep_the_order() {
        let p = policy(&tree(&[(".gitignore", "dist/\n")]));
        let args = p.mutagen_args();
        assert_eq!(args[0], "--ignore-vcs");
        assert_eq!(args[1], "--ignore=dist/");
        assert_eq!(args.len(), p.patterns.len() + 1);
        let env = args.iter().position(|a| a == "--ignore=.env.*").unwrap();
        let example = args
            .iter()
            .position(|a| a == "--ignore=!.env.example")
            .unwrap();
        assert!(env < example);
    }

    #[test]
    fn root_must_be_a_folder() {
        let dir = tree(&[("file", "")]);
        assert!(matches!(
            build_policy(&dir.path().join("file"), &PolicyOptions::default()),
            Err(SyncError::NotDir(_))
        ));
    }

    /// Compare the translated rules with git itself on a tricky set of
    /// ignore files. Every file must be ignored by both or by neither.
    #[test]
    fn translation_agrees_with_git() {
        if Command::new("git").arg("--version").output().is_err() {
            println!("skipped: git is not on PATH");
            return;
        }
        let root_ignore = [
            "# a comment",
            "*.log",
            "!keep.log",
            "/rootonly.txt",
            "docs/*.tmp",
            "built/",
            "**/deep/out",
            "\\#hash.txt",
            "\\!bang.txt",
            "trail.txt   ",
            "esc\\ ",
            "a**b",
            "[ab]x.dat",
            "lib/**/gen",
            "vendor/",
            "",
        ]
        .join("\n");
        let root_ignore = root_ignore.as_str();
        let web_ignore = "dist\n/out\n*.gen.js\n!important.gen.js\nsub/*.txt\n";
        let src_ignore = "!local.log\n";
        let files = [
            "app.log",
            "keep.log",
            "sub/app.log",
            "sub/keep.log",
            "rootonly.txt",
            "sub/rootonly.txt",
            "docs/a.tmp",
            "docs/x/a.tmp",
            "built/x.o",
            "sub/built/y.o",
            "deep/out",
            "a/deep/out",
            "x/y/deep/out",
            "#hash.txt",
            "!bang.txt",
            "trail.txt",
            "esc ",
            "esc",
            "aXXb",
            "ab",
            "ax.dat",
            "bx.dat",
            "cx.dat",
            "lib/gen",
            "lib/a/b/gen",
            "packages/web/dist/a.js",
            "packages/web/x/dist",
            "dist/root.js",
            "packages/dist/a.js",
            "packages/web/out/a.js",
            "packages/web/x/out/a.js",
            "packages/web/a.gen.js",
            "packages/web/important.gen.js",
            "packages/web/sub/a.txt",
            "packages/web/sub/deep/a.txt",
            "packages/web/src/local.log",
            "packages/web/src/other.log",
            "vendor/x.txt",
            "vendor/keep.log",
            "plain.txt",
            "src/main.rs",
        ];
        let mut all: Vec<(&str, &str)> = files.iter().map(|f| (*f, "x")).collect();
        all.push((".gitignore", root_ignore));
        all.push(("packages/web/.gitignore", web_ignore));
        all.push(("packages/web/src/.gitignore", src_ignore));
        all.push(("vendor/.gitignore", "!x.txt\n"));
        let dir = tree(&all);

        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", dir.path())
                .env("XDG_CONFIG_HOME", dir.path().join("no-xdg"))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        git(&["init", "-q"]);
        let listed = git(&[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ]);
        let git_ignored: BTreeSet<String> = listed
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8(s.to_vec()).unwrap())
            .collect();

        let p = policy(&dir);
        let mut checked = 0;
        for (path, _) in &all {
            let ours = p.is_ignored(path, false);
            let theirs = git_ignored.contains(*path);
            assert_eq!(
                ours, theirs,
                "{path:?}: deck says {ours}, git says {theirs}\n{:#?}",
                p.patterns
            );
            checked += 1;
        }
        assert_eq!(checked, all.len());
        // The corpus really exercises both sides.
        assert!(git_ignored.len() > 15 && git_ignored.len() < all.len() - 10);
    }
}
