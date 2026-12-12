//! The manager and Telegram (SPEC 16, 17, 18).
//!
//! The manager is an LLM inside deckd that acts through the same commands as
//! the window, with the manager's narrower scope. Actions that need you are
//! never run by the model: they become [`PendingAction`]s that you approve
//! outside the model (the dock's Confirm button or a Telegram button from
//! your paired id), bound to the exact tool and arguments, single use, and
//! expiring after [`PENDING_TTL_SECS`].

use serde::{Deserialize, Serialize};

use crate::{ProtoError, invalid};

/// How long a pending action waits for your approval.
pub const PENDING_TTL_SECS: i64 = 5 * 60;
/// The longest message you can send the manager.
pub const MAX_MANAGER_TEXT: usize = 8 * 1024;
/// The longest SDP offer or answer.
pub const MAX_SDP: usize = 64 * 1024;
/// The longest secret value.
pub const MAX_SECRET: usize = 4 * 1024;

/// Where a manager conversation happens. Each keeps its own history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Dock,
    Telegram,
    Voice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    You,
    Manager,
    /// A tool call and its short result, shown small.
    Tool,
    /// A note from the deck: budget reached, key missing, an error.
    Deck,
}

/// One line of a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerMessage {
    /// Grows by one for each message of the channel.
    pub id: u64,
    pub channel: Channel,
    pub role: Role,
    pub text: String,
    pub at: i64,
    /// For `Role::Tool`: the tool's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// A pending action this message asks you to approve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingState {
    Waiting,
    Approved,
    Rejected,
    Expired,
    /// Approved, run, and it failed.
    Failed,
    Done,
}

/// An action the manager wants to take that needs your approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAction {
    /// Random, 16 hex characters.
    pub id: String,
    pub channel: Channel,
    /// Plain words: "Mark T-42 Done".
    pub summary: String,
    pub tool: String,
    /// The exact arguments, as JSON text, shown to you.
    pub args: String,
    pub created: i64,
    pub expires: i64,
    pub state: PendingState,
    /// The result or error once it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// What the manager is doing, for the dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerPhase {
    Idle,
    Thinking,
    /// Running a tool.
    Working,
    /// Voice: the call is being set up.
    Connecting,
    Listening,
    Speaking,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerStatus {
    pub phase: ManagerPhase,
    pub channel: Channel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The manager's settings. deckd signs the manager in to ChatGPT with its
/// own OAuth sign-in, so there is no API key here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSettings {
    /// A model your ChatGPT plan offers (`gpt-5.5`); `None` uses the deck's
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The live voice (`sol`, `marin`…); `None` uses the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    /// Tokens the text loop may spend each day (0 = no limit). Subscriptions
    /// have their own limits; this keeps a runaway loop from eating them.
    pub daily_tokens: u64,
    /// Minutes of voice each day (0 = no voice).
    pub daily_voice_minutes: u32,
    /// Quiet hours in the host's time zone, `HH:MM`; both or neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

impl ManagerSettings {
    pub fn validate(&self) -> Result<(), ProtoError> {
        for (what, v) in [("model", &self.model), ("voice", &self.voice)] {
            if let Some(v) = v {
                let ok = !v.is_empty()
                    && v.len() <= 80
                    && !v.starts_with('-')
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b));
                if !ok {
                    return Err(invalid(format!("bad {what} {v:?}")));
                }
            }
        }
        match (&self.quiet_from, &self.quiet_to) {
            (Some(a), Some(b)) => {
                crate::tasks::parse_hhmm(a)?;
                crate::tasks::parse_hhmm(b)?;
            }
            (None, None) => {}
            _ => return Err(invalid("quiet hours need a start and an end")),
        }
        Ok(())
    }
}

/// A sign-in the manager offers: `chatgpt`, run by deckd itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginProvider {
    pub id: String,
    pub name: String,
    pub available: bool,
    pub authenticated: bool,
    /// Who is signed in: an email, or the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginPhase {
    /// deckd is starting the sign-in.
    Starting,
    /// Open `url` in your browser (on any machine) and finish there, with
    /// the device code in `instructions`.
    Open,
    /// Open `url`, sign in, and paste the address the browser ends on:
    /// answer with `manager_login_input`.
    Input,
    Done,
    Failed,
}

/// Progress of a sign-in, pushed as `manager_login` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginState {
    pub provider: String,
    pub phase: LoginPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A short link to copy instead of `url`, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_url: Option<String>,
    /// What to do, such as a device code to enter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// For `Input`: what the sign-in asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Sign-in ids: lowercase letters, digits and `-`.
pub fn check_provider(id: &str) -> Result<(), ProtoError> {
    crate::ids::check_slug("provider", id, 64).map_err(ProtoError::from)
}

/// Which secret a [`crate::Request::SecretSet`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretName {
    TelegramToken,
}

/// Check a secret before it is stored: a literal, `env:NAME`, or
/// `!program args…` (run as argv, never through a shell).
pub fn check_secret(value: &str) -> Result<(), ProtoError> {
    if value.is_empty() || value.len() > MAX_SECRET || value.chars().any(char::is_control) {
        return Err(invalid(
            "a secret must be 1 to 4096 characters with no control characters",
        ));
    }
    if let Some(name) = value.strip_prefix("env:") {
        crate::ids::check_env_name(name)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramState {
    /// No token stored.
    Off,
    /// Token stored, polling, nobody paired yet.
    Unpaired,
    Paired,
    /// Polling fails; `detail` says why.
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramStatus {
    pub state: TelegramState,
    /// The bot's `@username`, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    /// The paired user's display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_name: Option<String>,
    /// Muted until, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A one-time pairing code: send `/pair <code>` to the bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairCode {
    pub code: String,
    pub expires: i64,
}

/// The window's presence, for the notification policy (SPEC 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presence {
    pub focused: bool,
    /// Your last key or mouse input in the window, Unix seconds.
    pub last_input: i64,
}

/// The answer to a voice call request: the call's SDP answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceCall {
    pub call_id: String,
    pub sdp: String,
}

/// What a voice call heard or says right now, for the caption under the
/// mic button: one turn's text so far, which later captions of the same
/// role replace until `final`. The text is untrusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceCaption {
    /// [`Role::You`] or [`Role::Manager`].
    pub role: Role,
    pub text: String,
    pub r#final: bool,
}

pub fn check_sdp(sdp: &str) -> Result<(), ProtoError> {
    if sdp.is_empty() || sdp.len() > MAX_SDP || !sdp.starts_with("v=0") {
        return Err(invalid("not an SDP offer"));
    }
    if sdp
        .chars()
        .any(|c| c.is_control() && c != '\r' && c != '\n')
    {
        return Err(invalid("the SDP has a control character"));
    }
    Ok(())
}

pub fn check_manager_text(text: &str) -> Result<(), ProtoError> {
    if text.trim().is_empty() || text.len() > MAX_MANAGER_TEXT {
        return Err(invalid(format!(
            "a message must have 1 to {MAX_MANAGER_TEXT} bytes"
        )));
    }
    Ok(())
}

/// Pending action ids: 16 lowercase hex characters.
pub fn check_pending_id(id: &str) -> Result<(), ProtoError> {
    if id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(invalid(format!("bad pending action id {id:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> ManagerSettings {
        ManagerSettings {
            model: Some("opus".into()),
            voice: None,
            daily_tokens: 200_000,
            daily_voice_minutes: 20,
            quiet_from: None,
            quiet_to: None,
            time_zone: None,
        }
    }

    #[test]
    fn settings_check_names_and_quiet_hours() {
        assert!(settings().validate().is_ok());
        assert!(
            ManagerSettings {
                model: None,
                ..settings()
            }
            .validate()
            .is_ok()
        );
        for bad in ["gpt 5", "--yolo", ""] {
            let s = ManagerSettings {
                model: Some(bad.into()),
                ..settings()
            };
            assert!(s.validate().is_err(), "{bad}");
        }
        let half = ManagerSettings {
            quiet_from: Some("22:00".into()),
            ..settings()
        };
        assert!(half.validate().is_err());
        let quiet = ManagerSettings {
            quiet_from: Some("22:00".into()),
            quiet_to: Some("07:30".into()),
            ..settings()
        };
        assert!(quiet.validate().is_ok());
        assert!(check_provider("chatgpt-browser").is_ok());
        assert!(check_provider("../x").is_err());
    }

    #[test]
    fn secrets_sdp_and_ids() {
        assert!(check_secret("sk-abc").is_ok());
        assert!(check_secret("env:TELEGRAM_TOKEN").is_ok());
        assert!(check_secret("env:bad name").is_err());
        assert!(check_secret("!op read op://v/k").is_ok());
        assert!(check_secret("a\nb").is_err());
        assert!(check_sdp("v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n").is_ok());
        assert!(check_sdp("hello").is_err());
        assert!(check_pending_id("0123456789abcdef").is_ok());
        assert!(check_pending_id("0123456789ABCDEF").is_err());
    }
}
