//! Helpers for untrusted text (SPEC 20) and for the one shell string the
//! deck builds: the remote command of `ssh`.

/// One line for display: a summary, a title, a Telegram message.
/// Newlines and tabs become spaces, every other control character goes
/// (this removes terminal escape sequences' introducer), runs of spaces
/// collapse, and the result is cut to `max` characters with `…`.
pub fn clean_line(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0usize;
    let mut last_space = true;
    for c in s.chars() {
        let c = match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count == max {
            trim_end_space(&mut out);
            out.push('…');
            return out;
        }
        out.push(c);
        count += 1;
    }
    trim_end_space(&mut out);
    out
}

fn trim_end_space(s: &mut String) {
    if s.ends_with(' ') {
        s.pop();
    }
}

/// Text to paste into a pane: newlines and tabs stay, `\r\n` becomes `\n`,
/// every other control character goes, so pasted text can never press a
/// key or end a bracketed paste early. Cut to `max_bytes` on a character
/// boundary.
pub fn clean_paste(s: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_bytes));
    // A `\r` is a control character, so it goes too: `\r\n` becomes `\n`.
    for c in s.chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShellError {
    #[error("an argument holds a NUL byte")]
    Nul,
    #[error("no command")]
    Empty,
}

/// Quote one argument for a POSIX shell. Plain words stay as they are;
/// anything else goes in single quotes, with `'` written as `'\''`.
pub fn shell_quote(arg: &str) -> Result<String, ShellError> {
    if arg.contains('\0') {
        return Err(ShellError::Nul);
    }
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:=@%+,-".contains(&b));
    if plain {
        return Ok(arg.to_owned());
    }
    Ok(format!("'{}'", arg.replace('\'', r"'\''")))
}

/// The remote command for `ssh host <command>`. ssh joins its arguments
/// with spaces and the remote login shell parses the result, so every
/// argument must be quoted. This is the only place the deck builds a shell
/// string (AGENTS.md).
pub fn shell_join<S: AsRef<str>>(args: &[S]) -> Result<String, ShellError> {
    if args.is_empty() {
        return Err(ShellError::Empty);
    }
    let parts = args
        .iter()
        .map(|a| shell_quote(a.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_line_strips_controls_and_escapes() {
        let s = "Done.\x1b[31m red\x1b[0m\n31 tests\tpass\u{9b}2J";
        assert_eq!(clean_line(s, 100), "Done.[31m red[0m 31 tests pass2J");
        assert_eq!(clean_line("  a   b  ", 100), "a b");
        assert_eq!(clean_line("abcdef", 3), "abc…");
        assert_eq!(clean_line("ab cdef", 3), "ab…");
        assert_eq!(clean_line("", 3), "");
    }

    #[test]
    fn clean_paste_keeps_lines_but_no_keys() {
        assert_eq!(clean_paste("a\r\nb\tc\x03\x1b[201~d", 100), "a\nb\tc[201~d");
        assert_eq!(clean_paste("ééé", 4), "éé");
    }

    #[test]
    fn shell_quote_cases() {
        assert_eq!(shell_quote("deck").unwrap(), "deck");
        assert_eq!(shell_quote("p12").unwrap(), "p12");
        assert_eq!(shell_quote("").unwrap(), "''");
        assert_eq!(shell_quote("a b").unwrap(), "'a b'");
        assert_eq!(shell_quote("$(rm -rf ~)").unwrap(), "'$(rm -rf ~)'");
        assert_eq!(shell_quote("it's").unwrap(), r"'it'\''s'");
        assert_eq!(shell_quote("a\nb").unwrap(), "'a\nb'");
        assert_eq!(shell_quote("x\0y"), Err(ShellError::Nul));
        assert_eq!(
            shell_join(&["deck", "pane-attach", "p3"]).unwrap(),
            "deck pane-attach p3"
        );
        assert_eq!(shell_join::<&str>(&[]), Err(ShellError::Empty));
    }
}
