//! Names for worktrees: the slug of a title and the folder it lives in.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Longest slug (SPEC 10.3).
const MAX_SLUG: usize = 40;

/// The slug of a task title: lowercase ASCII letters and digits, with one
/// `-` for each run of other characters, at most 40 characters. Apostrophes
/// are dropped, so "Don't" becomes "dont". An empty result becomes `task`.
pub fn slugify(title: &str) -> String {
    let mut slug = String::with_capacity(title.len().min(MAX_SLUG));
    let mut gap = false;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            let dash = gap && !slug.is_empty();
            if slug.len() + usize::from(dash) + 1 > MAX_SLUG {
                break;
            }
            if dash {
                slug.push('-');
            }
            slug.push(c.to_ascii_lowercase());
            gap = false;
        } else if c != '\'' && c != '\u{2019}' {
            gap = true;
        }
    }
    if slug.is_empty() {
        slug.push_str("task");
    }
    slug
}

/// Where the worktree for `slug` lives: `<parent>/<repo>-wt/<slug>`, outside
/// the repo, so watchers and test runners never see nested copies.
/// `slug` must come from [`slugify`].
pub fn worktree_path(repo: &Path, slug: &str) -> PathBuf {
    holder(repo).join(slug)
}

/// The folder that holds a repo's worktrees: `<parent>/<repo>-wt`.
pub(crate) fn holder(repo: &Path) -> PathBuf {
    let mut folder = repo
        .file_name()
        .map_or_else(|| OsString::from("repo"), OsStr::to_os_string);
    folder.push("-wt");
    repo.parent().unwrap_or(repo).join(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_makes_short_lowercase_names() {
        assert_eq!(slugify("Fix the Login Bug!"), "fix-the-login-bug");
        assert_eq!(slugify("  --Hello__World--  "), "hello-world");
        assert_eq!(slugify("Don't panic"), "dont-panic");
        assert_eq!(slugify("v2.0: Rust → Go"), "v2-0-rust-go");
        assert_eq!(slugify("café crème"), "caf-cr-me");
        assert_eq!(slugify(""), "task");
        assert_eq!(slugify("¿¡!?"), "task");
        assert_eq!(slugify("../../etc"), "etc");
    }

    #[test]
    fn slugify_cuts_at_forty_without_a_trailing_dash() {
        let long = format!("{} bcd", "a".repeat(39));
        assert_eq!(slugify(&long), "a".repeat(39));
        let longer = "word ".repeat(20);
        let slug = slugify(&longer);
        assert!(slug.len() <= MAX_SLUG);
        assert_eq!(slug, "word-word-word-word-word-word-word-word");
        assert_eq!(slugify(&"x".repeat(100)), "x".repeat(40));
    }

    #[test]
    fn slugs_are_valid_names() {
        for title in [
            "Fix it",
            "",
            "-rf /",
            "A--B",
            "ÅÄÖ 123",
            "x".repeat(80).as_str(),
        ] {
            let slug = slugify(title);
            assert!(
                deck_proto::ids::check_slug("slug", &slug, MAX_SLUG).is_ok(),
                "{title:?} gave {slug:?}"
            );
        }
    }

    #[test]
    fn worktree_path_is_a_sibling_of_the_repo() {
        assert_eq!(
            worktree_path(Path::new("/home/me/code/app"), "fix-it"),
            PathBuf::from("/home/me/code/app-wt/fix-it")
        );
        assert_eq!(
            worktree_path(Path::new("/home/me/code/app/"), "x"),
            PathBuf::from("/home/me/code/app-wt/x")
        );
    }
}
