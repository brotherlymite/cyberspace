//! Screen rules (SPEC 11.4, point 3): read a pane's text and pick a lamp.
//!
//! A rules file holds `[[rules]]`. Each rule has an `id`, a `state`, a
//! `priority` (higher wins), a `region` of the screen, and match fields:
//!
//! - `contains`: every string is in the region (case-insensitive);
//! - `any`: at least one string is in the region (case-insensitive);
//! - `not`: no string is in the region (case-insensitive);
//! - `regex`: every pattern matches the region;
//! - `line_regex`: every pattern matches some line of the region.
//!
//! Regions: `whole`, `bottom_lines(N)` (the last N lines, after blank lines
//! at the bottom are dropped) and `last_non_empty_line`.

use std::cell::OnceCell;
use std::collections::HashSet;
use std::iter::Peekable;
use std::str::Chars;

use deck_proto::{Lamp, MAX_CAPTURE_LINES};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;

use crate::HarnessError;

/// The longest pattern, and the most memory one compiled pattern may use.
const MAX_PATTERN: usize = 1000;
const REGEX_SIZE: usize = 1 << 20;

/// The rule that matched a screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    pub lamp: Lamp,
    /// The rule's id.
    pub rule: String,
}

/// The rules of one harness, highest priority first.
#[derive(Debug, Clone)]
pub struct ScreenRules {
    rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
struct Rule {
    id: String,
    lamp: Lamp,
    priority: i32,
    region: Region,
    /// Lowercase.
    contains: Vec<String>,
    any: Vec<String>,
    not: Vec<String>,
    regex: Vec<Regex>,
    line_regex: Vec<Regex>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
enum Region {
    Whole,
    BottomLines(usize),
    LastNonEmptyLine,
}

impl TryFrom<String> for Region {
    type Error = String;

    fn try_from(s: String) -> Result<Region, String> {
        match s.as_str() {
            "whole" => return Ok(Region::Whole),
            "last_non_empty_line" => return Ok(Region::LastNonEmptyLine),
            _ => {}
        }
        let n = s
            .strip_prefix("bottom_lines(")
            .and_then(|r| r.strip_suffix(')'))
            .and_then(|n| n.parse::<usize>().ok());
        match n {
            Some(n) if (1..=usize::from(MAX_CAPTURE_LINES)).contains(&n) => {
                Ok(Region::BottomLines(n))
            }
            _ => Err(format!(
                "bad region {s:?}: want whole, last_non_empty_line or bottom_lines(N) with N from 1 to {MAX_CAPTURE_LINES}"
            )),
        }
    }
}

/// The states a screen can show. "Your turn" comes from the state engine,
/// not from the screen.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScreenState {
    Working,
    NeedsYou,
    Idle,
    Limit,
    Error,
}

impl ScreenState {
    fn lamp(self) -> Lamp {
        match self {
            ScreenState::Working => Lamp::Working,
            ScreenState::NeedsYou => Lamp::NeedsYou,
            ScreenState::Idle => Lamp::Idle,
            ScreenState::Limit => Lamp::Limit,
            ScreenState::Error => Lamp::Error,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    rules: Vec<RawRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    id: String,
    state: ScreenState,
    priority: i32,
    region: Region,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    any: Vec<String>,
    #[serde(default)]
    not: Vec<String>,
    #[serde(default)]
    regex: Vec<String>,
    #[serde(default)]
    line_regex: Vec<String>,
}

impl ScreenRules {
    /// Parses and checks a rules file. `file` names it in errors.
    pub fn parse(file: &str, text: &str) -> Result<ScreenRules, HarnessError> {
        let raw: RulesFile =
            toml::from_str(text).map_err(|e| HarnessError::invalid(file, e.to_string()))?;
        if raw.rules.is_empty() {
            return Err(HarnessError::invalid(file, "no rules"));
        }
        let mut seen = HashSet::new();
        let mut rules = Vec::with_capacity(raw.rules.len());
        for r in raw.rules {
            let rule = Rule::build(r).map_err(|m| HarnessError::invalid(file, m))?;
            if !seen.insert(rule.id.clone()) {
                return Err(HarnessError::invalid(
                    file,
                    format!("two rules have the id {:?}", rule.id),
                ));
            }
            rules.push(rule);
        }
        // A stable sort: rules with the same priority keep the file's order.
        rules.sort_by(|a, b| b.priority.cmp(&a.priority));
        Ok(ScreenRules { rules })
    }

    /// The highest-priority rule that matches the screen, after escape
    /// sequences are stripped. On a tie, the rule earlier in the file wins.
    pub fn classify(&self, screen: &str) -> Option<Classified> {
        let text = strip_ansi(screen);
        let lines = Lines::new(&text);
        let lower_text = OnceCell::new();
        let lower_lines = OnceCell::new();
        for rule in &self.rules {
            let lower = if rule.uses_needles() {
                lower_lines
                    .get_or_init(|| Lines::new(lower_text.get_or_init(|| text.to_lowercase())))
                    .region(rule.region)
            } else {
                ""
            };
            if rule.matches(lines.region(rule.region), lower) {
                return Some(Classified {
                    lamp: rule.lamp,
                    rule: rule.id.clone(),
                });
            }
        }
        None
    }
}

impl Rule {
    fn build(r: RawRule) -> Result<Rule, String> {
        let id_ok = !r.id.is_empty()
            && r.id.len() <= 64
            && r.id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b));
        if !id_ok {
            return Err(format!(
                "rule id {:?}: want lowercase letters, digits, '_' and '-'",
                r.id
            ));
        }
        let id = r.id;
        if r.contains.is_empty()
            && r.any.is_empty()
            && r.regex.is_empty()
            && r.line_regex.is_empty()
        {
            return Err(format!(
                "rule {id}: needs contains, any, regex or line_regex"
            ));
        }
        let needles = |list: &[String]| -> Result<Vec<String>, String> {
            list.iter()
                .map(|s| {
                    if s.is_empty() || s.len() > MAX_PATTERN {
                        Err(format!("rule {id}: a match string is empty or too long"))
                    } else {
                        Ok(s.to_lowercase())
                    }
                })
                .collect()
        };
        let patterns = |list: &[String]| -> Result<Vec<Regex>, String> {
            list.iter()
                .map(|p| {
                    if p.len() > MAX_PATTERN {
                        return Err(format!(
                            "rule {id}: a pattern is longer than {MAX_PATTERN} bytes"
                        ));
                    }
                    RegexBuilder::new(p)
                        .size_limit(REGEX_SIZE)
                        .dfa_size_limit(REGEX_SIZE)
                        .build()
                        .map_err(|e| format!("rule {id}: bad pattern {p:?}: {e}"))
                })
                .collect()
        };
        Ok(Rule {
            lamp: r.state.lamp(),
            priority: r.priority,
            region: r.region,
            contains: needles(&r.contains)?,
            any: needles(&r.any)?,
            not: needles(&r.not)?,
            regex: patterns(&r.regex)?,
            line_regex: patterns(&r.line_regex)?,
            id,
        })
    }

    fn uses_needles(&self) -> bool {
        !(self.contains.is_empty() && self.any.is_empty() && self.not.is_empty())
    }

    /// `region` is the text as it is; `lower` is the same region in
    /// lowercase (empty when the rule has no strings to find).
    fn matches(&self, region: &str, lower: &str) -> bool {
        self.contains.iter().all(|n| lower.contains(n.as_str()))
            && (self.any.is_empty() || self.any.iter().any(|n| lower.contains(n.as_str())))
            && !self.not.iter().any(|n| lower.contains(n.as_str()))
            && self.regex.iter().all(|r| r.is_match(region))
            && self
                .line_regex
                .iter()
                .all(|r| region.lines().any(|l| r.is_match(l)))
    }
}

/// Line positions of a screen, to cut regions without copying.
struct Lines<'a> {
    text: &'a str,
    /// Byte start and end of each line.
    spans: Vec<(usize, usize)>,
    /// The index of the last line that is not blank.
    last: Option<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Lines<'a> {
        let mut spans = Vec::new();
        let mut last = None;
        let mut start = 0;
        for line in text.split('\n') {
            if !line.trim().is_empty() {
                last = Some(spans.len());
            }
            spans.push((start, start + line.len()));
            start += line.len() + 1;
        }
        Lines { text, spans, last }
    }

    fn region(&self, region: Region) -> &'a str {
        if region == Region::Whole {
            return self.text;
        }
        let Some(last) = self.last else { return "" };
        let first = match region {
            Region::BottomLines(n) => last.saturating_sub(n.saturating_sub(1)),
            Region::Whole | Region::LastNonEmptyLine => last,
        };
        &self.text[self.spans[first].0..self.spans[last].1]
    }
}

/// Removes terminal escape sequences (CSI, OSC, DCS and the like) and every
/// control character but newline and tab.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => skip_csi(&mut chars),
                Some(']' | 'P' | 'X' | '^' | '_') => skip_string(&mut chars),
                // Intermediate bytes, then one final byte: `ESC ( B`.
                Some('\x20'..='\x2f') => {
                    while chars.next_if(|c| ('\x20'..='\x2f').contains(c)).is_some() {}
                    chars.next();
                }
                // A two-byte sequence such as `ESC 7`, or a lone ESC.
                Some(_) | None => {}
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Parameter and intermediate bytes, then a final byte. Any other
/// character ends the sequence and is kept.
fn skip_csi(chars: &mut Peekable<Chars<'_>>) {
    while chars.next_if(|c| ('\x20'..='\x3f').contains(c)).is_some() {}
    chars.next_if(|c| ('\x40'..='\x7e').contains(c));
}

/// A string sequence ends at BEL or ST. It also ends at a newline, which is
/// kept, so one broken sequence cannot hide the rest of the screen.
fn skip_string(chars: &mut Peekable<Chars<'_>>) {
    while let Some(c) = chars.next_if(|c| *c != '\n') {
        match c {
            '\x07' | '\u{9c}' => return,
            '\x1b' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_sequences_and_controls() {
        let s = "\x1b[1;38;5;174m●\x1b[0m Done\x1b[K\r\n\
                 \x1b]0;✳ agent\x07title gone\n\
                 \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\n\
                 \x1b(Bcharset \x1b7saved\x1b8\n\
                 \u{9b}31mC1\u{9b}0m\ttab\x07\n\
                 \x1b]unterminated\nnext line";
        assert_eq!(
            strip_ansi(s),
            "● Done\ntitle gone\nlink\ncharset saved\nC1\ttab\n\nnext line"
        );
    }

    #[test]
    fn regions_skip_blank_lines_at_the_bottom() {
        let text = "one\ntwo\n\nthree\nfour\n   \n\n";
        let lines = Lines::new(text);
        assert_eq!(lines.region(Region::BottomLines(2)), "three\nfour");
        assert_eq!(lines.region(Region::BottomLines(3)), "\nthree\nfour");
        assert_eq!(
            lines.region(Region::BottomLines(99)),
            "one\ntwo\n\nthree\nfour"
        );
        assert_eq!(lines.region(Region::LastNonEmptyLine), "four");
        assert_eq!(lines.region(Region::Whole), text);
        assert_eq!(Lines::new("\n  \n").region(Region::BottomLines(3)), "");
    }

    fn rules(text: &str) -> ScreenRules {
        ScreenRules::parse("test.toml", text).unwrap()
    }

    #[test]
    fn priority_wins_and_ties_keep_file_order() {
        let r = rules(
            r#"
[[rules]]
id = "low"
state = "idle"
priority = 1
region = "whole"
contains = ["ready"]

[[rules]]
id = "high"
state = "needs_you"
priority = 9
region = "whole"
contains = ["ready"]

[[rules]]
id = "high-too"
state = "working"
priority = 9
region = "whole"
contains = ["ready"]
"#,
        );
        let got = r.classify("Ready.").unwrap();
        assert_eq!(
            got,
            Classified {
                lamp: Lamp::NeedsYou,
                rule: "high".into()
            }
        );
    }

    #[test]
    fn match_fields_combine() {
        let r = rules(
            r#"
[[rules]]
id = "all"
state = "error"
priority = 5
region = "bottom_lines(3)"
contains = ["API ERROR", "retry"]
any = ["500", "529"]
not = ["retrying in"]
regex = ['(?m)^\s*⎿']
line_regex = ['^\d+ tries$']
"#,
        );
        let hit = "older text\n  ⎿  API Error: 529 overloaded, retry later\n3 tries\n\n";
        assert_eq!(r.classify(hit).unwrap().lamp, Lamp::Error);
        // `not` blocks it.
        assert!(
            r.classify("⎿ API Error: 500, retrying in 5s, retry\n3 tries")
                .is_none()
        );
        // `any` needs one of its strings.
        assert!(r.classify("⎿ API Error: 401, retry\n3 tries").is_none());
        // `line_regex` must match a whole line of the region.
        assert!(
            r.classify("⎿ API Error: 500, retry\nafter 3 tries")
                .is_none()
        );
        // Out of the region: the bottom 3 lines only.
        assert!(
            r.classify("⎿ API Error: 500, retry\n3 tries\na\nb\nc")
                .is_none()
        );
    }

    #[test]
    fn idle_maps_to_the_idle_lamp() {
        let r = rules(
            "[[rules]]\nid = \"prompt\"\nstate = \"idle\"\npriority = 0\nregion = \"last_non_empty_line\"\nline_regex = ['^❯']\n",
        );
        assert_eq!(r.classify("text\n❯ \n\n").unwrap().lamp, Lamp::Idle);
        assert!(r.classify("❯ \ntext").is_none());
    }

    #[test]
    fn bad_rules_are_refused() {
        let head = "[[rules]]\nid = \"r\"\npriority = 1\n";
        for (body, why) in [
            (
                "state = \"idle\"\nregion = \"whole\"\nnot = [\"x\"]\n",
                "needs contains",
            ),
            (
                "state = \"busy\"\nregion = \"whole\"\ncontains = [\"x\"]\n",
                "unknown variant",
            ),
            (
                "state = \"idle\"\nregion = \"bottom_lines(0)\"\ncontains = [\"x\"]\n",
                "bad region",
            ),
            (
                "state = \"idle\"\nregion = \"top\"\ncontains = [\"x\"]\n",
                "bad region",
            ),
            (
                "state = \"idle\"\nregion = \"whole\"\ncontains = [\"\"]\n",
                "empty",
            ),
            (
                "state = \"idle\"\nregion = \"whole\"\nregex = ['(']\n",
                "bad pattern",
            ),
            (
                "state = \"idle\"\nregion = \"whole\"\nregex = ['\\w{1000}{1000}']\n",
                "bad pattern",
            ),
            (
                "state = \"idle\"\nregion = \"whole\"\ncontains = [\"x\"]\ncolour = 1\n",
                "unknown field",
            ),
        ] {
            let err = ScreenRules::parse("my-rules.toml", &format!("{head}{body}")).unwrap_err();
            let text = err.to_string();
            assert!(text.starts_with("my-rules.toml: "), "{text}");
            assert!(text.contains(why), "{body}: {text}");
        }
        let twice = format!("{head}state = \"idle\"\nregion = \"whole\"\ncontains = [\"x\"]\n");
        let err = ScreenRules::parse("x.toml", &format!("{twice}{twice}")).unwrap_err();
        assert!(err.to_string().contains("two rules"), "{err}");
    }
}
