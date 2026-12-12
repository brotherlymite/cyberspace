//! Voice in an agent pane (SPEC 13.8). The window's WebRTC peer talks with
//! the agent's own live call: the harness's voice extension, inside the
//! pane, signals the call with the harness's own sign-in. deckd only passes
//! the SDP offer and answer between the window and the extension, and the
//! call's phase and transcripts back to the window.

use serde::{Deserialize, Serialize};

use crate::{PaneId, ProtoError, invalid, is_false};

/// The largest SDP offer or answer, in bytes.
pub const MAX_PANE_SDP: usize = 32 * 1024;
/// The longest transcript an extension may send, in bytes. deckd keeps the
/// end of it, cleaned, for the caption.
pub const MAX_PANE_TRANSCRIPT: usize = 16 * 1024;
/// The longest reason for an ended call an extension may send, in bytes.
pub const MAX_PANE_VOICE_ERROR: usize = 2048;

/// The phase of a pane call, as the harness reports it. `Muted` asks the
/// window to silence its microphone track until the next phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneVoicePhase {
    Connecting,
    Listening,
    Working,
    Speaking,
    Muted,
    Error,
}

/// Who said a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneVoiceRole {
    You,
    Agent,
}

/// One turn's text so far; later transcripts of the same role replace it
/// until `final`. Untrusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneVoiceTranscript {
    pub role: PaneVoiceRole,
    pub text: String,
    pub r#final: bool,
}

/// The answer of `pane_voice_start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneVoiceCall {
    pub call: String,
    pub sdp_answer: String,
}

/// A `pane_voice` event: a call's phase, a transcript, or its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneVoiceUpdate {
    pub pane: PaneId,
    pub call: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<PaneVoicePhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PaneVoiceTranscript>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ended: bool,
    /// Why the call ended, cleaned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// An SDP offer or answer for a pane call: it starts with `v=0`, holds only
/// printable ASCII and line ends, and is at most [`MAX_PANE_SDP`] bytes.
pub fn check_pane_sdp(sdp: &str) -> Result<(), ProtoError> {
    if sdp.len() > MAX_PANE_SDP {
        return Err(invalid(format!(
            "the SDP is larger than {} KiB",
            MAX_PANE_SDP / 1024
        )));
    }
    if !sdp.starts_with("v=0") {
        return Err(invalid("not an SDP description"));
    }
    if !sdp
        .bytes()
        .all(|b| b == b'\r' || b == b'\n' || (b' '..=b'~').contains(&b))
    {
        return Err(invalid(
            "the SDP holds a character that is not printable ASCII",
        ));
    }
    Ok(())
}

/// A pane call id as deckd makes them: `c` and 16 lowercase hex characters.
pub fn check_pane_call(id: &str) -> Result<(), ProtoError> {
    let ok = id.len() == 17
        && id.starts_with('c')
        && id
            .bytes()
            .skip(1)
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok {
        Ok(())
    } else {
        Err(invalid("bad pane call id"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_sdp_must_be_printable_ascii_that_starts_with_v0() {
        assert!(check_pane_sdp("v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\ns=-\r\n").is_ok());
        assert!(check_pane_sdp("").is_err());
        assert!(check_pane_sdp("GET / HTTP/1.1\r\n").is_err());
        assert!(check_pane_sdp("v=0\r\na=x\u{1b}[2J\r\n").is_err());
        assert!(check_pane_sdp("v=0\r\na=caf\u{e9}\r\n").is_err());
        assert!(check_pane_sdp("v=0\ta=x").is_err());
        let big = format!("v=0\r\n{}", "a".repeat(MAX_PANE_SDP));
        assert!(check_pane_sdp(&big).is_err());
        let fits = format!("v=0\r\n{}", "a".repeat(MAX_PANE_SDP - 5));
        assert!(check_pane_sdp(&fits).is_ok());
    }

    #[test]
    fn pane_call_ids_are_c_and_hex() {
        assert!(check_pane_call("c0123456789abcdef").is_ok());
        assert!(check_pane_call("v0123456789abcdef").is_err());
        assert!(check_pane_call("c0123456789ABCDEF").is_err());
        assert!(check_pane_call("c0123").is_err());
        assert!(check_pane_call("c0123456789abcde; ").is_err());
    }

    #[test]
    fn a_pane_voice_update_leaves_out_what_it_lacks() {
        let u = PaneVoiceUpdate {
            pane: PaneId::new(3),
            call: "c0123456789abcdef".into(),
            phase: Some(PaneVoicePhase::Listening),
            transcript: None,
            ended: false,
            error: None,
        };
        assert_eq!(
            serde_json::to_string(&u).unwrap(),
            r#"{"pane":"p3","call":"c0123456789abcdef","phase":"listening"}"#
        );
    }
}
