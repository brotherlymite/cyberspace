//! Files that can run code on the laptop (SPEC 9.10, 20).
//!
//! When the host side changes one of them, the app flags the workspace
//! until you have looked at the change. A compromised agent could
//! otherwise plant a git hook or an editor task that runs on your laptop.
//!
//! The list covers git hooks, editor and agent settings, build and test
//! files that tools run when they open or build the folder, and CI
//! workflows, which run with your secrets after you push.

/// Folders whose whole content can run on the laptop.
const DIRS: &[&str] = &[
    ".husky",
    ".githooks",
    ".git-hooks",
    ".lefthook",
    ".vscode",
    ".idea",
    ".devcontainer",
    ".claude",
    ".cursor",
    ".zed",
    ".mvn",
];

/// Folders and files named by two parts, at any depth.
const PAIRS: &[[&str; 2]] = &[
    [".cargo", "config.toml"],
    [".cargo", "config"],
    [".github", "workflows"],
    ["gradle", "wrapper"],
];

/// Single files that can run on the laptop.
const FILES: &[&str] = &[
    "lefthook.yml",
    "lefthook-local.yml",
    ".pre-commit-config.yaml",
    ".nvim.lua",
    ".exrc",
    ".envrc",
    "rust-toolchain",
    "rust-toolchain.toml",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    ".pnpmfile.cjs",
    "package.json",
    ".mcp.json",
    "gradlew",
    "gradlew.bat",
    "mvnw",
    "mvnw.cmd",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "conftest.py",
    ".gitattributes",
];

/// File endings that can run on the laptop: editor workspaces.
const ENDINGS: &[&str] = &[".code-workspace"];

/// Other names lefthook reads its config from.
const LEFTHOOK_STEMS: &[&str] = &["lefthook", ".lefthook", "lefthook-local", ".lefthook-local"];
const LEFTHOOK_EXTS: &[&str] = &["yml", "yaml", "toml", "json", "jsonc"];

/// Whether a change to this path can make code run on the laptop.
/// `rel_path` is relative to the sync root, with `/` between parts.
///
/// The names match at any depth (an editor or direnv can be opened in a
/// sub-folder) and without regard to case: macOS folders usually ignore
/// case, so `.VSCode/tasks.json` from the host is `.vscode/tasks.json`
/// on the laptop.
pub fn runs_on_laptop(rel_path: &str) -> bool {
    let parts: Vec<&str> = rel_path
        .trim_end_matches('/')
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let pair = parts
        .windows(2)
        .any(|w| PAIRS.iter().any(|[a, b]| same(w[0], a) && same(w[1], b)));
    pair || parts.iter().enumerate().any(|(i, part)| {
        DIRS.iter().any(|d| same(d, part)) || (i + 1 == parts.len() && is_file(part))
    })
}

fn is_file(name: &str) -> bool {
    if FILES.iter().any(|f| f.eq_ignore_ascii_case(name)) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if ENDINGS
        .iter()
        .any(|e| lower.len() > e.len() && lower.ends_with(e))
    {
        return true;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) => {
            LEFTHOOK_STEMS.iter().any(|s| s.eq_ignore_ascii_case(stem))
                && LEFTHOOK_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_and_editor_config_run_on_the_laptop() {
        for path in [
            ".husky",
            ".husky/pre-commit",
            ".githooks/pre-push",
            ".git-hooks/commit-msg",
            ".lefthook/pre-commit/lint.sh",
            "lefthook.yml",
            "lefthook-local.yml",
            ".lefthook.yaml",
            ".pre-commit-config.yaml",
            ".vscode/tasks.json",
            ".vscode/",
            ".idea/workspace.xml",
            ".devcontainer/devcontainer.json",
            ".nvim.lua",
            ".exrc",
            ".envrc",
            "./.envrc",
            "packages/web/.vscode/settings.json",
            "sub/.envrc",
            ".cargo/config.toml",
            "crates/x/.cargo/config",
            "rust-toolchain.toml",
            ".npmrc",
            ".yarnrc.yml",
            ".pnpmfile.cjs",
            "web/package.json",
            ".mcp.json",
            ".claude/settings.json",
            ".cursor/rules",
            ".zed/tasks.json",
            "app.code-workspace",
            "gradle/wrapper/gradle-wrapper.jar",
            "gradlew",
            "build.gradle.kts",
            "settings.gradle",
            "tests/conftest.py",
            ".gitattributes",
            ".github/workflows/ci.yml",
            ".mvn/wrapper/maven-wrapper.properties",
        ] {
            assert!(runs_on_laptop(path), "{path} runs on the laptop");
        }
    }

    #[test]
    fn case_does_not_hide_a_hook() {
        assert!(runs_on_laptop(".HUSKY/pre-commit"));
        assert!(runs_on_laptop(".VSCode/tasks.json"));
        assert!(runs_on_laptop("LeftHook.YML"));
    }

    #[test]
    fn ordinary_files_do_not() {
        for path in [
            "src/main.rs",
            "README.md",
            "husky/pre-commit",
            "docs/.vscode.md",
            "lefthook.yml.bak",
            "lefthook",
            ".envrc.example/x",
            "my.exrc",
            ".github/CODEOWNERS",
            "cargo/config.toml",
            "gradle/libs.versions.toml",
            ".code-workspace.md",
            "",
        ] {
            assert!(!runs_on_laptop(path), "{path} does not run on the laptop");
        }
    }
}
