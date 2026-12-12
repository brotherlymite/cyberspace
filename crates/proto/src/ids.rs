//! Ids and names that reach tmux, the store or the file system.
//!
//! Every id is checked when it is made or read from the wire, so a bad value
//! never gets as far as a tmux target or a path.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("bad pane id {0:?}: want p followed by 1 to 12 digits")]
    Pane(String),
    #[error("bad {kind} {value:?}")]
    Name { kind: &'static str, value: String },
}

/// A pane id: `p` and 1 to 12 digits, with no leading zero. It is also the
/// name of the pane's tmux session (SPEC 12).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PaneId(String);

impl PaneId {
    pub fn new(n: u64) -> Self {
        Self(format!("p{n}"))
    }

    pub fn number(&self) -> u64 {
        // Checked at construction: the rest is 1 to 12 digits.
        self.0[1..].parse().unwrap_or(0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PaneId {
    type Error = IdError;

    fn try_from(s: String) -> Result<Self, IdError> {
        let digits = s.strip_prefix('p').unwrap_or("");
        let ok = (1..=12).contains(&digits.len())
            && digits.bytes().all(|b| b.is_ascii_digit())
            && !digits.starts_with('0');
        if ok {
            Ok(Self(s))
        } else {
            Err(IdError::Pane(s))
        }
    }
}

impl TryFrom<&str> for PaneId {
    type Error = IdError;

    fn try_from(s: &str) -> Result<Self, IdError> {
        Self::try_from(s.to_owned())
    }
}

impl From<PaneId> for String {
    fn from(id: PaneId) -> String {
        id.0
    }
}

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Checks `<prefix><digits>` with 1 to 12 digits and no leading zero.
fn numbered(s: &str, prefix: &str) -> Option<u64> {
    let digits = s.strip_prefix(prefix)?;
    let ok = (1..=12).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0');
    if ok { digits.parse().ok() } else { None }
}

macro_rules! numbered_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal, $kind:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(n: u64) -> Self {
                Self(format!(concat!($prefix, "{}"), n))
            }

            pub fn number(&self) -> u64 {
                numbered(&self.0, $prefix).unwrap_or(0)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(s: String) -> Result<Self, IdError> {
                if numbered(&s, $prefix).is_some() {
                    Ok(Self(s))
                } else {
                    Err(IdError::Name { kind: $kind, value: s })
                }
            }
        }

        impl TryFrom<&str> for $name {
            type Error = IdError;

            fn try_from(s: &str) -> Result<Self, IdError> {
                Self::try_from(s.to_owned())
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

numbered_id!(
    /// A task id: `T-` and 1 to 12 digits (SPEC 14.1).
    TaskId,
    "T-",
    "task id"
);

numbered_id!(
    /// A schedule id: `S-` and 1 to 12 digits (SPEC 15.6).
    ScheduleId,
    "S-",
    "schedule id"
);

numbered_id!(
    /// A project id: `pr-` and 1 to 12 digits (SPEC 10.2). Lowercase, so it
    /// is also a valid folder name and Mutagen label value.
    ProjectId,
    "pr-",
    "project id"
);

numbered_id!(
    /// A workspace id: `ws-` and 1 to 12 digits (SPEC 10.3). It names the
    /// host workdir and the workspace's sync session.
    WorkspaceId,
    "ws-",
    "workspace id"
);

/// A short machine name: a harness id, a workspace id, a profile name.
/// Lowercase ASCII letters, digits and `-`, starting with a letter or digit.
pub fn check_slug(kind: &'static str, value: &str, max: usize) -> Result<(), IdError> {
    let ok = !value.is_empty()
        && value.len() <= max
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(IdError::Name {
            kind,
            value: value.to_owned(),
        })
    }
}

/// A model name as a harness takes it: `opus`, `openai/gpt-5.2`, `opus:high`.
pub fn check_model(value: &str) -> Result<(), IdError> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@+-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(IdError::Name {
            kind: "model",
            value: value.to_owned(),
        })
    }
}

/// A session id that a harness reports: letters, digits, `.`, `_`, `-`.
pub fn check_session(value: &str) -> Result<(), IdError> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && !value.starts_with(['-', '.'])
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(IdError::Name {
            kind: "session id",
            value: value.to_owned(),
        })
    }
}

/// An environment variable name. Names that start with `DECK_` belong to
/// deckd (SPEC 12) and cannot come from a client.
pub fn check_env_name(value: &str) -> Result<(), IdError> {
    let mut bytes = value.bytes();
    let first_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_');
    let ok = first_ok
        && value.len() <= 64
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !value.starts_with("DECK_");
    if ok {
        Ok(())
    } else {
        Err(IdError::Name {
            kind: "env name",
            value: value.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_ids_are_strict() {
        for good in ["p1", "p42", "p999999999999"] {
            assert!(PaneId::try_from(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "p",
            "p0",
            "p01",
            "q1",
            "P1",
            "p1;rm",
            "p-1",
            "p 1",
            "p1234567890123",
            "=p1",
        ] {
            assert!(PaneId::try_from(bad).is_err(), "{bad}");
        }
        assert_eq!(PaneId::new(7).number(), 7);
    }

    #[test]
    fn pane_ids_are_checked_on_the_wire() {
        assert!(serde_json::from_str::<PaneId>("\"p3\"").is_ok());
        assert!(serde_json::from_str::<PaneId>("\"p3:0\"").is_err());
    }

    #[test]
    fn names_reject_option_like_and_odd_values() {
        assert!(check_slug("harness", "claude", 32).is_ok());
        assert!(check_slug("harness", "-rf", 32).is_err());
        assert!(check_slug("harness", "Claude", 32).is_err());
        assert!(check_model("openai/gpt-5.2:high").is_ok());
        assert!(check_model("--dangerously-skip-permissions").is_err());
        assert!(check_model("opus high").is_err());
        assert!(check_session("4f2a9c1e-77").is_ok());
        assert!(check_session("../etc").is_err());
        assert!(check_env_name("NODE_ENV").is_ok());
        assert!(check_env_name("DECK_PANE").is_err());
        assert!(check_env_name("1A").is_err());
        assert!(check_env_name("lower").is_err());
    }
}
