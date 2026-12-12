//! Argv templates (SPEC 11.1).
//!
//! A template is a list. Each element is one of:
//!
//! - a string: always one argv element;
//! - a list of strings: an optional group, dropped whole when one of its
//!   placeholders has no value, so `["--model", "{model}"]` disappears when
//!   no model is set;
//! - a list of such lists: alternatives. The first group whose placeholders
//!   all have values is used; when none fits, nothing is added. For example
//!   `[["--model", "{model}:{effort}"], ["--model", "{model}"]]` adds the
//!   effort as a suffix when there is one.
//!
//! Strings may hold placeholders: `{model}`, `{session}`, `{prompt}`,
//! `{hooks_file}` and `{effort}`. `{{` and `}}` stand for literal braces.
//! A placeholder in a plain string that has no value is an error. A value is
//! never split: each element stays one argv element, and nothing goes
//! through a shell.

use std::fmt;

use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};

/// A placeholder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Var {
    Model,
    Session,
    Prompt,
    HooksFile,
    Effort,
}

impl Var {
    const ALL: [Var; 5] = [
        Var::Model,
        Var::Session,
        Var::Prompt,
        Var::HooksFile,
        Var::Effort,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Var::Model => "model",
            Var::Session => "session",
            Var::Prompt => "prompt",
            Var::HooksFile => "hooks_file",
            Var::Effort => "effort",
        }
    }

    fn from_name(name: &str) -> Option<Var> {
        Var::ALL.into_iter().find(|v| v.name() == name)
    }
}

/// Values for the placeholders. The caller checks them first.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Values<'a>([Option<&'a str>; 6]);

impl<'a> Values<'a> {
    pub(crate) fn set(&mut self, var: Var, value: &'a str) {
        self.0[var as usize] = Some(value);
    }

    fn get(&self, var: Var) -> Option<&'a str> {
        self.0[var as usize]
    }
}

#[derive(Debug, Clone)]
enum Piece {
    Text(String),
    Var(Var),
}

/// One argv element: text and placeholders.
#[derive(Debug, Clone)]
struct Arg(Vec<Piece>);

impl Arg {
    fn parse(s: &str) -> Result<Arg, String> {
        let mut pieces = Vec::new();
        let mut text = String::new();
        let mut rest = s;
        while let Some(i) = rest.find(['{', '}']) {
            text.push_str(&rest[..i]);
            let brace = &rest[i..i + 1];
            let after = &rest[i + 1..];
            if let Some(more) = after.strip_prefix(brace) {
                text.push_str(brace);
                rest = more;
                continue;
            }
            if brace == "}" {
                return Err(format!("a lone '}}' in {s:?} (write '}}}}' for a brace)"));
            }
            let end = after
                .find('}')
                .ok_or_else(|| format!("an open '{{' in {s:?} (write '{{{{' for a brace)"))?;
            let name = &after[..end];
            let var = Var::from_name(name)
                .ok_or_else(|| format!("unknown placeholder {{{name}}} in {s:?}"))?;
            if !text.is_empty() {
                pieces.push(Piece::Text(std::mem::take(&mut text)));
            }
            pieces.push(Piece::Var(var));
            rest = &after[end + 1..];
        }
        text.push_str(rest);
        if text.chars().any(char::is_control) {
            return Err(format!("a control character in {s:?}"));
        }
        if !text.is_empty() {
            pieces.push(Piece::Text(text));
        }
        if pieces.is_empty() {
            return Err("an empty argument".into());
        }
        Ok(Arg(pieces))
    }

    fn vars(&self) -> impl Iterator<Item = Var> + '_ {
        self.0.iter().filter_map(|p| match p {
            Piece::Var(v) => Some(*v),
            Piece::Text(_) => None,
        })
    }

    /// The text when the element has no placeholders.
    fn literal(&self) -> Option<&str> {
        match self.0.as_slice() {
            [Piece::Text(t)] => Some(t),
            _ => None,
        }
    }

    fn ready(&self, vals: &Values<'_>) -> bool {
        self.vars().all(|v| vals.get(v).is_some())
    }

    fn render(&self, vals: &Values<'_>) -> Result<String, Var> {
        let mut out = String::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(t) => out.push_str(t),
                Piece::Var(v) => out.push_str(vals.get(*v).ok_or(*v)?),
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone)]
enum Elem {
    One(Arg),
    Group(Vec<Arg>),
    Choice(Vec<Vec<Arg>>),
}

impl Elem {
    fn args(&self) -> Box<dyn Iterator<Item = &Arg> + '_> {
        match self {
            Elem::One(a) => Box::new(std::iter::once(a)),
            Elem::Group(g) => Box::new(g.iter()),
            Elem::Choice(c) => Box::new(c.iter().flatten()),
        }
    }
}

/// A parsed argv template. See the module docs.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "Vec<Raw>")]
pub(crate) struct Template(Vec<Elem>);

impl Template {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn uses(&self, var: Var) -> bool {
        self.0
            .iter()
            .flat_map(Elem::args)
            .any(|a| a.vars().any(|v| v == var))
    }

    /// The program: the first element, when it is a plain word.
    pub(crate) fn program(&self) -> Option<&str> {
        match self.0.first() {
            Some(Elem::One(a)) => a.literal(),
            _ => None,
        }
    }

    /// The template holds a literal `--` (the end of options).
    pub(crate) fn has_end_of_options(&self) -> bool {
        self.0
            .iter()
            .flat_map(Elem::args)
            .any(|a| a.literal() == Some("--"))
    }

    /// Appends the argv to `out`. Returns the index in `out` of the first
    /// literal `--`, if one was added, or the placeholder that has no value.
    pub(crate) fn expand(
        &self,
        vals: &Values<'_>,
        out: &mut Vec<String>,
    ) -> Result<Option<usize>, Var> {
        let mut end = None;
        let mut push = |arg: &Arg, out: &mut Vec<String>| -> Result<(), Var> {
            if end.is_none() && arg.literal() == Some("--") {
                end = Some(out.len());
            }
            out.push(arg.render(vals)?);
            Ok(())
        };
        for elem in &self.0 {
            match elem {
                Elem::One(a) => push(a, out)?,
                Elem::Group(g) => {
                    if g.iter().all(|a| a.ready(vals)) {
                        for a in g {
                            push(a, out)?;
                        }
                    }
                }
                Elem::Choice(c) => {
                    if let Some(g) = c.iter().find(|g| g.iter().all(|a| a.ready(vals))) {
                        for a in g {
                            push(a, out)?;
                        }
                    }
                }
            }
        }
        Ok(end)
    }
}

/// An element as TOML gives it: a string or a list.
#[derive(Debug)]
enum Raw {
    Str(String),
    List(Vec<Raw>),
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Raw, D::Error> {
        struct RawVisitor;

        impl<'de> Visitor<'de> for RawVisitor {
            type Value = Raw;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a list")
            }

            fn visit_str<E: de::Error>(self, s: &str) -> Result<Raw, E> {
                Ok(Raw::Str(s.to_owned()))
            }

            fn visit_string<E: de::Error>(self, s: String) -> Result<Raw, E> {
                Ok(Raw::Str(s))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Raw, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Raw>()? {
                    items.push(item);
                }
                Ok(Raw::List(items))
            }
        }

        d.deserialize_any(RawVisitor)
    }
}

const SHAPE: &str = "an element is a string, a list of strings (an optional group), \
                     or a list of such lists (alternatives)";

fn group(items: Vec<Raw>) -> Result<Vec<Arg>, String> {
    if items.is_empty() {
        return Err("an empty group".into());
    }
    items
        .into_iter()
        .map(|item| match item {
            Raw::Str(s) => Arg::parse(&s),
            Raw::List(_) => Err(SHAPE.into()),
        })
        .collect()
}

impl TryFrom<Vec<Raw>> for Template {
    type Error = String;

    fn try_from(raw: Vec<Raw>) -> Result<Template, String> {
        let mut elems = Vec::with_capacity(raw.len());
        for item in raw {
            let elem = match item {
                Raw::Str(s) => Elem::One(Arg::parse(&s)?),
                Raw::List(items) if matches!(items.first(), Some(Raw::List(_))) => {
                    let groups = items
                        .into_iter()
                        .map(|g| match g {
                            Raw::List(g) => group(g),
                            Raw::Str(_) => Err(SHAPE.to_owned()),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Elem::Choice(groups)
                }
                Raw::List(items) => Elem::Group(group(items)?),
            };
            elems.push(elem);
        }
        Ok(Template(elems))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Doc {
        t: Template,
    }

    fn parse(t: &str) -> Result<Template, String> {
        toml::from_str::<Doc>(&format!("t = {t}"))
            .map(|d| d.t)
            .map_err(|e| e.to_string())
    }

    fn run(t: &Template, pairs: &[(Var, &'static str)]) -> Result<Vec<String>, Var> {
        let mut vals = Values::default();
        for (var, value) in pairs {
            vals.set(*var, value);
        }
        let mut out = Vec::new();
        t.expand(&vals, &mut out)?;
        Ok(out)
    }

    #[test]
    fn placeholders_join_text_and_braces_escape() {
        let t = parse(r#"["x", "--model={model}", "{{literal}}", "a}}b"]"#).unwrap();
        assert_eq!(
            run(&t, &[(Var::Model, "opus")]).unwrap(),
            ["x", "--model=opus", "{literal}", "a}b"]
        );
    }

    #[test]
    fn a_group_drops_whole_when_any_value_is_missing() {
        let t = parse(r#"["x", ["--pair", "{model}", "{session}"]]"#).unwrap();
        assert_eq!(run(&t, &[(Var::Model, "m")]).unwrap(), ["x"]);
        assert_eq!(
            run(&t, &[(Var::Model, "m"), (Var::Session, "s")]).unwrap(),
            ["x", "--pair", "m", "s"]
        );
    }

    #[test]
    fn alternatives_take_the_first_group_that_fits() {
        let t = parse(
            r#"["x", [["--model", "{model}:{effort}"], ["--model", "{model}"], ["--thinking", "{effort}"]]]"#,
        )
        .unwrap();
        assert_eq!(
            run(&t, &[(Var::Model, "opus"), (Var::Effort, "high")]).unwrap(),
            ["x", "--model", "opus:high"]
        );
        assert_eq!(
            run(&t, &[(Var::Model, "opus")]).unwrap(),
            ["x", "--model", "opus"]
        );
        assert_eq!(
            run(&t, &[(Var::Effort, "low")]).unwrap(),
            ["x", "--thinking", "low"]
        );
        assert_eq!(run(&t, &[]).unwrap(), ["x"]);
    }

    #[test]
    fn a_plain_element_without_a_value_is_an_error() {
        let t = parse(r#"["x", "--resume", "{session}"]"#).unwrap();
        assert_eq!(run(&t, &[]), Err(Var::Session));
    }

    #[test]
    fn bad_templates_are_refused() {
        for (bad, why) in [
            (r#"["x", "{modle}"]"#, "unknown placeholder {modle}"),
            (r#"["x", "{model"]"#, "an open '{'"),
            (r#"["x", "a}b"]"#, "a lone '}'"),
            (r#"["x", ""]"#, "an empty argument"),
            (r#"["x", []]"#, "an empty group"),
            (r#"["x", [["a"], "b"]]"#, "optional group"),
            (r#"["x", ["a", ["b"]]]"#, "optional group"),
            (r#"["x", [[["a"]]]]"#, "optional group"),
            (r#"["x", 3]"#, "a string or a list"),
            (r#"["x", "a\u0007"]"#, "control character"),
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.contains(why), "{bad}: {err}");
        }
    }

    #[test]
    fn end_of_options_is_found_where_it_lands() {
        let t = parse(r#"["x", ["--model", "{model}"], "--", "{prompt}"]"#).unwrap();
        let mut vals = Values::default();
        vals.set(Var::Prompt, "--");
        let mut out = Vec::new();
        // The prompt is "--" too, but only the literal one counts.
        assert_eq!(t.expand(&vals, &mut out), Ok(Some(1)));
        assert_eq!(out, ["x", "--", "--"]);
        assert!(t.has_end_of_options());
        assert_eq!(t.program(), Some("x"));
        assert!(t.uses(Var::Model) && !t.uses(Var::Session));
    }
}
