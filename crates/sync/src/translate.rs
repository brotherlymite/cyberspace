//! Turn gitignore lines into Mutagen ignore patterns (SPEC 9.4).
//!
//! Git and Mutagen read a pattern almost the same way. The difference is
//! where it applies: a `.gitignore` in `a/b/` speaks about paths under
//! `a/b/`, while every Mutagen pattern speaks about the whole sync root.
//! So each line is rewritten to name its folder:
//!
//! | Line in `a/b/.gitignore` | Mutagen pattern  |
//! |--------------------------|------------------|
//! | `dist`                   | `/a/b/**/dist`   |
//! | `/build`, `x/y`          | `/a/b/build`, `/a/b/x/y` |
//! | `!keep.log`              | `!/a/b/**/keep.log` |
//!
//! A line of the root file keeps its meaning: `dist` stays `dist`, an
//! anchored `x/y` becomes `/x/y`.

/// Characters that act as a glob. A literal path must escape them. Git
/// does not treat `{` and `}` as special, but Mutagen and the `ignore`
/// crate do, so they are escaped too.
const GLOB_CHARS: &[char] = &['\\', '*', '?', '[', ']', '{', '}'];

/// Escape a literal path so that no character in it acts as a glob.
pub(crate) fn escape_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 4);
    for c in path.chars() {
        if GLOB_CHARS.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Rewrite one line of the gitignore file found in folder `dir`: `""` for
/// the root, else a relative path like `a/b` with no slash at either end.
///
/// Returns `None` for blank lines and comments, and for patterns that git
/// would never match (an unclosed `[`, a trailing lone `\`).
pub(crate) fn translate_line(line: &str, dir: &str) -> Option<String> {
    if line.starts_with('#') {
        return None;
    }
    let line = trim_trailing_spaces(line);
    let (negated, body) = match line.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let (body, dir_only) = match body.strip_suffix('/') {
        Some(rest) => (rest, true),
        None => (body, false),
    };
    // Git anchors a pattern to its folder when it holds a slash at the
    // start or in the middle. A trailing slash alone does not anchor.
    let anchored = body.contains('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let core = normalize(body)?;

    let mut out = String::with_capacity(dir.len() + core.len() + 8);
    if negated {
        out.push('!');
    }
    if !dir.is_empty() {
        out.push('/');
        out.push_str(&escape_path(dir));
        out.push_str(if anchored { "/" } else { "/**/" });
    } else if anchored {
        out.push('/');
    }
    out.push_str(&core);
    if dir_only {
        out.push('/');
    }
    Some(out)
}

/// Git drops trailing spaces unless a backslash quotes them.
fn trim_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' => {}
            b'\\' => {
                // The backslash and the byte it quotes both stay.
                i += 1;
                end = (i + 1).min(bytes.len());
            }
            _ => end = i + 1,
        }
        i += 1;
    }
    &line[..end]
}

/// Check the glob part of a pattern and bring it to a form that git,
/// Mutagen and the `ignore` crate read the same way:
///
/// - `{` and `}` outside a `[…]` class are escaped (literal in git).
/// - A run of `*` that is not a whole path part becomes one `*`, which is
///   what git does with it.
///
/// Returns `None` when git would never match the pattern, and for the few
/// patterns that git and Mutagen would read in different ways.
fn normalize(body: &str) -> Option<String> {
    if body.is_empty() || body.starts_with('/') || body.contains("//") {
        return None;
    }
    if body.split('/').any(|part| part == "." || part == "..") {
        // Git never matches these. Mutagen would clean the path first and
        // match something else.
        return None;
    }
    if body.chars().any(char::is_control) {
        // No real file name holds a control character, and Mutagen would
        // read a line break inside a flag as the end of the value.
        return None;
    }
    let chars: Vec<char> = body.chars().collect();
    let last = *chars.last()?;
    if last.is_whitespace() && !body.ends_with("\\ ") {
        // A space-like character at the end other than a plain space: git
        // keeps it, the `ignore` crate drops it. No real file name ends
        // that way, so the pattern is dropped rather than read two ways.
        return None;
    }
    let mut out = String::with_capacity(body.len() + 4);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                // A lone backslash at the end never matches in git.
                let next = *chars.get(i + 1)?;
                out.push('\\');
                out.push(next);
                i += 2;
            }
            '*' => {
                let start = i;
                while i < chars.len() && chars[i] == '*' {
                    i += 1;
                }
                let whole_part = (start == 0 || chars[start - 1] == '/')
                    && (i == chars.len() || chars[i] == '/');
                out.push_str(if i - start >= 2 && whole_part {
                    "**"
                } else {
                    "*"
                });
            }
            '[' => {
                let end = class_end(&chars, i)?;
                out.extend(&chars[i..=end]);
                i = end + 1;
            }
            '{' | '}' => {
                out.push('\\');
                out.push(c);
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

/// The index of the `]` that closes the class opened at `open`, or `None`
/// when the class is never closed.
fn class_end(chars: &[char], open: usize) -> Option<usize> {
    let mut j = open + 1;
    if matches!(chars.get(j), Some('!' | '^')) {
        j += 1;
    }
    // A `]` right after the opening is a literal member of the class.
    if chars.get(j) == Some(&']') {
        j += 1;
    }
    while j < chars.len() {
        match chars[j] {
            '\\' => j += 2,
            ']' => return Some(j),
            _ => j += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(line: &str) -> Option<String> {
        translate_line(line, "")
    }

    fn nested(line: &str) -> Option<String> {
        translate_line(line, "a/b")
    }

    #[test]
    fn root_lines_keep_their_meaning() {
        assert_eq!(root("dist").as_deref(), Some("dist"));
        assert_eq!(root("dist/").as_deref(), Some("dist/"));
        assert_eq!(root("/dist").as_deref(), Some("/dist"));
        assert_eq!(root("docs/*.tmp").as_deref(), Some("/docs/*.tmp"));
        assert_eq!(root("**/deep/out").as_deref(), Some("/**/deep/out"));
        assert_eq!(root("lib/**").as_deref(), Some("/lib/**"));
        assert_eq!(root("!keep.log").as_deref(), Some("!keep.log"));
        assert_eq!(root("!/keep/x.log").as_deref(), Some("!/keep/x.log"));
    }

    #[test]
    fn nested_lines_name_their_folder() {
        assert_eq!(nested("dist").as_deref(), Some("/a/b/**/dist"));
        assert_eq!(nested("dist/").as_deref(), Some("/a/b/**/dist/"));
        assert_eq!(nested("/build").as_deref(), Some("/a/b/build"));
        assert_eq!(nested("x/y").as_deref(), Some("/a/b/x/y"));
        assert_eq!(nested("!keep.log").as_deref(), Some("!/a/b/**/keep.log"));
        assert_eq!(nested("!/out/").as_deref(), Some("!/a/b/out/"));
        assert_eq!(nested("**/gen").as_deref(), Some("/a/b/**/gen"));
    }

    #[test]
    fn folder_names_are_escaped() {
        assert_eq!(
            translate_line("x", "we[ir]d/{a}*").as_deref(),
            Some("/we\\[ir\\]d/\\{a\\}\\*/**/x")
        );
    }

    #[test]
    fn comments_blanks_and_escapes() {
        assert_eq!(root("# a comment"), None);
        assert_eq!(root(""), None);
        assert_eq!(root("   "), None);
        assert_eq!(root("!"), None);
        assert_eq!(root("/"), None);
        assert_eq!(root("\\#hash").as_deref(), Some("\\#hash"));
        assert_eq!(root("\\!bang").as_deref(), Some("\\!bang"));
        assert_eq!(nested("\\#hash").as_deref(), Some("/a/b/**/\\#hash"));
    }

    #[test]
    fn trailing_spaces_go_unless_quoted() {
        assert_eq!(root("trail.txt   ").as_deref(), Some("trail.txt"));
        assert_eq!(root("esc\\ ").as_deref(), Some("esc\\ "));
        assert_eq!(root("esc\\  ").as_deref(), Some("esc\\ "));
        assert_eq!(root("tab\t"), None);
    }

    #[test]
    fn globs_are_brought_to_one_reading() {
        assert_eq!(root("a**b").as_deref(), Some("a*b"));
        assert_eq!(root("***/x").as_deref(), Some("/**/x"));
        assert_eq!(root("file{1,2}").as_deref(), Some("file\\{1,2\\}"));
        assert_eq!(root("[{]x").as_deref(), Some("[{]x"));
        assert_eq!(root("[]a]x").as_deref(), Some("[]a]x"));
        assert_eq!(root("[!ab]x").as_deref(), Some("[!ab]x"));
    }

    #[test]
    fn patterns_git_never_matches_are_dropped() {
        assert_eq!(root("[abc"), None);
        assert_eq!(root("foo\\"), None);
        assert_eq!(root("a//b"), None);
        assert_eq!(root("//x"), None);
        assert_eq!(root("a/../.env"), None);
        assert_eq!(root("./x"), None);
        assert_eq!(nested("!.."), None);
        assert_eq!(root("bad\u{7}bell"), None);
    }
}
