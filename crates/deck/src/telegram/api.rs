//! The few Bot API methods the gateway uses, over `crate::http`.
//!
//! Every URL holds the bot token, so URLs never reach a log or an error:
//! `http` errors never name the URL, and the ones made here do not either.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{self, HttpError};

/// `getUpdates` waits this long for news, in seconds (long polling).
pub const POLL_SECS: u64 = 50;
/// The largest file `getFile` serves, and so the largest voice note.
pub const MAX_FILE: usize = 20 << 20;
/// The longest message Telegram takes, in characters.
pub const MAX_TEXT: usize = 4096;
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Bot {
    base: String,
    token: String,
}

impl Bot {
    pub fn new(base: &str, token: &str) -> Self {
        Self {
            base: base.to_owned(),
            token: token.to_owned(),
        }
    }

    fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let mut answer = http::post_json(&url, body, timeout).map_err(|e| why(&e))?;
        if answer.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(answer["result"].take())
        } else {
            Err("Telegram refused the request".to_owned())
        }
    }

    /// The bot's numeric id and `@username`.
    pub fn me(&self) -> Result<(i64, String), String> {
        let me = self.call("getMe", &json!({}), CALL_TIMEOUT)?;
        let id = me
            .get("id")
            .and_then(Value::as_i64)
            .ok_or("Telegram sent no bot id")?;
        let name = me.get("username").and_then(Value::as_str).unwrap_or("");
        Ok((id, format!("@{}", deck_proto::text::clean_line(name, 64))))
    }

    /// The updates from `offset` on, waiting up to [`POLL_SECS`] for one.
    pub fn updates(&self, offset: i64) -> Result<Vec<Value>, String> {
        let body = json!({
            "offset": offset,
            "timeout": POLL_SECS,
            "allowed_updates": ["message", "callback_query"],
        });
        let result = self.call("getUpdates", &body, Duration::from_secs(POLL_SECS + 15))?;
        match result {
            Value::Array(list) => Ok(list),
            _ => Err("Telegram sent updates in an unknown shape".to_owned()),
        }
    }

    /// Send plain text (no parse mode, so nothing in it is markup), with
    /// one row of inline buttons: `(label, callback data)`.
    pub fn send(&self, chat: i64, text: &str, buttons: &[(&str, String)]) -> Result<(), String> {
        let mut body = json!({ "chat_id": chat, "text": text });
        if !buttons.is_empty() {
            body["reply_markup"] = keyboard(buttons);
        }
        self.call("sendMessage", &body, CALL_TIMEOUT).map(drop)
    }

    /// Show "typing…" while the manager thinks. Only a hint: failures do
    /// not matter.
    pub fn typing(&self, chat: i64) {
        let body = json!({ "chat_id": chat, "action": "typing" });
        let _ = self.call("sendChatAction", &body, CALL_TIMEOUT);
    }

    /// Stop the button's spinner, with a short note.
    pub fn answer_callback(&self, id: &str, text: &str) -> Result<(), String> {
        let mut body = json!({ "callback_query_id": id });
        if !text.is_empty() {
            // Telegram takes at most 200 characters; `cut` adds one.
            body["text"] = Value::from(cut(text, 199));
        }
        self.call("answerCallbackQuery", &body, CALL_TIMEOUT)
            .map(drop)
    }

    /// Replace a message's text; its buttons go.
    pub fn edit(&self, chat: i64, message: i64, text: &str) -> Result<(), String> {
        let body = json!({ "chat_id": chat, "message_id": message, "text": text });
        self.call("editMessageText", &body, CALL_TIMEOUT).map(drop)
    }

    /// Download a file the chat sent, at most [`MAX_FILE`] bytes.
    pub fn download(&self, file_id: &str) -> Result<Vec<u8>, String> {
        let file = self.call("getFile", &json!({ "file_id": file_id }), CALL_TIMEOUT)?;
        let path = file
            .get("file_path")
            .and_then(Value::as_str)
            .filter(|p| file_path_ok(p))
            .ok_or("Telegram has no file for it")?;
        let url = format!("{}/file/bot{}/{path}", self.base, self.token);
        http::get_bytes(&url, MAX_FILE, FILE_TIMEOUT).map_err(|e| why(&e))
    }
}

fn keyboard(buttons: &[(&str, String)]) -> Value {
    let row: Vec<Value> = buttons
        .iter()
        .map(|(label, data)| json!({ "text": label, "callback_data": data }))
        .collect();
    json!({ "inline_keyboard": [row] })
}

/// An error in words: the Bot API's own `description` when it sent one.
fn why(e: &HttpError) -> String {
    match (e.status(), e.api_message()) {
        (Some(code), Some(msg)) => format!("Telegram answered {code}: {msg}"),
        (Some(code), None) => format!("Telegram answered {code}"),
        _ => format!("cannot reach Telegram: {e}"),
    }
}

/// A file path from `getFile` goes into a URL: letters, digits and `/._-`,
/// never `..`.
fn file_path_ok(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 256
        && !p.split('/').any(|part| part.is_empty() || part == "..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
}

/// The first `max` characters.
pub fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_owned(),
    }
}

/// Split a long text into messages Telegram takes, at line ends where it
/// can. At most `max_parts`; the last says when the rest was cut.
pub fn split(text: &str, max_parts: usize) -> Vec<String> {
    const PART: usize = 4000;
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut count = 0usize;
    for line in text.split_inclusive('\n') {
        let n = line.chars().count();
        if count + n > PART && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
            count = 0;
        }
        if n > PART {
            // One huge line: cut it into pieces.
            let mut rest = line;
            while let Some((end, _)) = rest.char_indices().nth(PART) {
                parts.push(rest[..end].to_owned());
                rest = &rest[end..];
            }
            cur.push_str(rest);
            count = rest.chars().count();
        } else {
            cur.push_str(line);
            count += n;
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    if parts.len() > max_parts {
        parts.truncate(max_parts);
        if let Some(last) = parts.last_mut() {
            last.push_str("\n… (cut)");
        }
    }
    parts
}

#[derive(Debug, Deserialize)]
pub struct Update {
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub callback_query: Option<Callback>,
}

#[derive(Debug, Deserialize)]
pub struct Message {
    pub message_id: i64,
    /// Unix seconds; 0 for a message the bot can no longer read.
    #[serde(default)]
    pub date: i64,
    pub chat: Chat,
    #[serde(default)]
    pub from: Option<User>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub voice: Option<Voice>,
    #[serde(default)]
    pub audio: Option<Voice>,
}

#[derive(Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub kind: String,
}

#[derive(Debug, Deserialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Voice {
    pub file_id: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct Callback {
    pub id: String,
    pub from: User,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub data: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_paths_never_climb_out() {
        assert!(file_path_ok("voice/file_3.oga"));
        for bad in ["", "../x", "voice/../../x", "a//b", "a b", "a?b", "/abs"] {
            assert!(!file_path_ok(bad), "{bad}");
        }
    }

    #[test]
    fn long_texts_split_at_line_ends_and_stop_at_the_limit() {
        let line = format!("{}\n", "x".repeat(3000));
        let parts = split(&line.repeat(3), 5);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.chars().count() <= 4000));
        let huge = "y".repeat(9000);
        let parts = split(&huge, 2);
        assert_eq!(parts.len(), 2);
        assert!(parts[1].ends_with("… (cut)"));
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(cut("abc", 3), "abc");
    }
}
