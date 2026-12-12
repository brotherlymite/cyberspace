//! Model calls on the ChatGPT backend's Codex Responses endpoint (SPEC
//! 16.3), with the deck's own sign-in: function tools, `store: false`, the
//! answer read as a stream of events until the response completes.

use std::time::Duration;

use deck_proto::text::clean_line;
use serde_json::{Value, json};

use super::chatgpt::{AuthError, CLIENT_VERSION, ChatGpt, Creds, ORIGINATOR, words};
use crate::http::{self, HttpError};
use crate::secrets::Secrets;

/// One model call, the tool calls included, may take this long.
const CALL_TIMEOUT: Duration = Duration::from_secs(180);
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// The model used when the settings name none.
pub const DEFAULT_MODEL: &str = "gpt-5.5";
/// The note when the plan's usage limit is reached.
const LIMIT_NOTE: &str =
    "Your ChatGPT plan's usage limit is reached for now; the manager works again once it resets.";

/// One call: the conversation so far and the tools.
pub struct Ask<'a> {
    pub model: &'a str,
    /// The deck's rules; sent as the first developer message.
    pub instructions: &'a str,
    pub input: &'a [Value],
    pub tools: &'a [Value],
    /// Keeps the backend's prompt cache for one conversation.
    pub session: &'a str,
    /// `low` for a spoken answer, None for the model's default.
    pub effort: Option<&'a str>,
}

/// What the model gave back.
pub struct Reply {
    /// The output items: messages, function calls, reasoning.
    pub output: Vec<Value>,
    /// Tokens that count into the day's budget.
    pub tokens: u64,
}

/// Why a call failed.
#[derive(Debug)]
pub enum CallError {
    Auth(AuthError),
    Failed(String),
}

impl CallError {
    pub fn note(&self) -> String {
        match self {
            CallError::Auth(a) => a.note(),
            CallError::Failed(f) => f.clone(),
        }
    }
}

/// Ask the model once. A refused token is renewed and the call tried again.
pub fn respond(chatgpt: &ChatGpt, secrets: &Secrets, ask: &Ask<'_>) -> Result<Reply, CallError> {
    let creds = chatgpt.access(secrets).map_err(CallError::Auth)?;
    match call(chatgpt, &creds, ask) {
        Err(Attempt::Refused) => {
            let creds = chatgpt
                .after_refusal(secrets, &creds)
                .map_err(CallError::Auth)?;
            call(chatgpt, &creds, ask).map_err(|e| match e {
                Attempt::Refused => CallError::Auth(AuthError::Expired(
                    "the model refused the renewed sign-in".to_owned(),
                )),
                Attempt::Failed(f) => CallError::Failed(f),
            })
        }
        Err(Attempt::Failed(f)) => Err(CallError::Failed(f)),
        Ok(r) => Ok(r),
    }
}

enum Attempt {
    /// 401: the token was not taken.
    Refused,
    Failed(String),
}

fn call(chatgpt: &ChatGpt, creds: &Creds, ask: &Ask<'_>) -> Result<Reply, Attempt> {
    let mut input = Vec::with_capacity(ask.input.len() + 1);
    input.push(message("developer", ask.instructions));
    input.extend(ask.input.iter().cloned());
    let mut body = json!({
        "model": ask.model,
        "input": input,
        "tools": ask.tools,
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": ask.session,
    });
    if let Some(effort) = ask.effort {
        body["reasoning"] = json!({"effort": effort});
    }
    let mut headers = backend_headers(creds);
    headers.push(("session-id", ask.session.to_owned()));
    headers.push(("x-client-request-id", ask.session.to_owned()));
    headers.push(("accept", "text/event-stream".to_owned()));
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut output = Vec::new();
    let mut end: Option<Result<u64, String>> = None;
    let streamed = http::post_events(
        &format!("{}/codex/responses", chatgpt.endpoints.backend),
        &headers,
        &body,
        CALL_TIMEOUT,
        |event| {
            match event["type"].as_str().unwrap_or("") {
                "response.output_item.done" => {
                    if event["item"].is_object() {
                        output.push(event["item"].clone());
                    }
                }
                "response.completed" | "response.done" => {
                    let r = &event["response"];
                    if output.is_empty() {
                        if let Some(items) = r["output"].as_array() {
                            output.extend(items.iter().cloned());
                        }
                    }
                    end = Some(Ok(tokens(&r["usage"])));
                    return false;
                }
                "response.incomplete" => {
                    let why = event
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str)
                        .unwrap_or("no reason given");
                    end = Some(Err(format!(
                        "the model stopped before it finished ({})",
                        clean_line(why, 80)
                    )));
                    return false;
                }
                "response.failed" | "error" => {
                    end = Some(Err(stream_error(&event)));
                    return false;
                }
                _ => {}
            }
            true
        },
    );
    if let Err(e) = streamed {
        return Err(match e.status() {
            Some(401) => Attempt::Refused,
            _ => Attempt::Failed(call_error(&e)),
        });
    }
    match end {
        Some(Ok(tokens)) => Ok(Reply { output, tokens }),
        Some(Err(e)) => Err(Attempt::Failed(e)),
        None => Err(Attempt::Failed(
            "the model's answer broke off before it finished".to_owned(),
        )),
    }
}

/// The headers of every call to the ChatGPT backend.
pub fn backend_headers(creds: &Creds) -> Vec<(&'static str, String)> {
    let mut h = creds.headers();
    h.push(("originator", ORIGINATOR.to_owned()));
    h.push(("version", CLIENT_VERSION.to_owned()));
    h
}

/// The models the signed-in plan offers, in the backend's order.
pub fn models(chatgpt: &ChatGpt, secrets: &Secrets) -> Result<Vec<String>, CallError> {
    let creds = chatgpt.access(secrets).map_err(CallError::Auth)?;
    let mut headers = backend_headers(&creds);
    headers.push(("accept", "application/json".to_owned()));
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let data = http::get_json(
        &format!(
            "{}/codex/models?client_version={CLIENT_VERSION}",
            chatgpt.endpoints.backend
        ),
        &headers,
        LIST_TIMEOUT,
    )
    .map_err(|e| CallError::Failed(format!("the model list could not be read: {}", words(&e))))?;
    let list = data["models"]
        .as_array()
        .or_else(|| data["data"].as_array())
        .ok_or_else(|| {
            CallError::Failed("the model list came in a shape this deck does not know".to_owned())
        })?;
    Ok(list
        .iter()
        .filter(|m| {
            !matches!(
                m["visibility"]
                    .as_str()
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("hide" | "hidden")
            )
        })
        .filter_map(|m| m["slug"].as_str().or_else(|| m["id"].as_str()))
        .filter(|s| !s.is_empty() && s.len() <= 80)
        .map(|s| clean_line(s, 80))
        .collect())
}

/// A text message item.
pub fn message(role: &str, text: &str) -> Value {
    let kind = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]})
}

/// An output item as the next call's input: without its id, which a
/// conversation that is not stored cannot point at.
pub fn replay(item: &Value) -> Value {
    let mut item = item.clone();
    if let Some(o) = item.as_object_mut() {
        o.remove("id");
        o.remove("status");
    }
    item
}

/// The visible text of the output: its assistant messages.
pub fn text_of(output: &[Value]) -> String {
    output
        .iter()
        .filter(|i| i["type"] == "message" && i["role"] == "assistant")
        .flat_map(|i| i["content"].as_array().into_iter().flatten())
        .filter(|c| c["type"] == "output_text")
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
        .trim()
        .to_owned()
}

/// Tokens that count into the day's budget: what the model read new and
/// wrote. Cached input is not counted: a long conversation reads its whole
/// cached past with every call.
fn tokens(usage: &Value) -> u64 {
    let n = |p: &str| usage.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let total = if usage["total_tokens"].is_u64() {
        n("/total_tokens")
    } else {
        n("/input_tokens") + n("/output_tokens")
    };
    total.saturating_sub(n("/input_tokens_details/cached_tokens"))
}

/// A failure inside the stream, in words.
fn stream_error(event: &Value) -> String {
    let e = event
        .pointer("/response/error")
        .filter(|e| e.is_object())
        .unwrap_or(event);
    let code = e["code"].as_str().unwrap_or("");
    let message = e["message"]
        .as_str()
        .map(|m| clean_line(m, 300))
        .unwrap_or_else(|| "no reason given".to_owned());
    limit_note(code).unwrap_or_else(|| format!("The model failed: {message}"))
}

/// A failed request in words.
fn call_error(e: &HttpError) -> String {
    if e.status() == Some(429) {
        return limit_note("usage_limit_reached").unwrap_or_default();
    }
    let code = e.code().unwrap_or_default();
    limit_note(&code).unwrap_or_else(|| format!("The model failed ({})", words(e)))
}

fn limit_note(code: &str) -> Option<String> {
    let limited = code.contains("usage_limit") || code == "rate_limit_exceeded";
    limited.then(|| LIMIT_NOTE.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayed_items_lose_their_ids_and_text_comes_from_messages() {
        let output = vec![
            json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "x"}),
            json!({"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "list_panes", "arguments": "{}", "status": "completed"}),
            json!({"type": "message", "id": "m1", "role": "assistant", "content": [
                {"type": "output_text", "text": "Two "}, {"type": "output_text", "text": "agents."}]}),
        ];
        assert_eq!(text_of(&output), "Two agents.");
        assert_eq!(
            replay(&output[1]),
            json!({"type": "function_call", "call_id": "c1", "name": "list_panes", "arguments": "{}"})
        );
        assert_eq!(replay(&output[0])["encrypted_content"], "x");
        assert_eq!(
            tokens(
                &json!({"input_tokens": 900, "output_tokens": 20, "total_tokens": 920,
                           "input_tokens_details": {"cached_tokens": 800}})
            ),
            120
        );
        assert_eq!(tokens(&Value::Null), 0);
    }

    #[test]
    fn a_usage_limit_says_so_in_plain_words() {
        let e = stream_error(&json!({"type": "response.failed", "response": {"error": {
            "code": "usage_limit_reached", "message": "limit"}}}));
        assert_eq!(e, LIMIT_NOTE);
        let e = stream_error(&json!({"type": "error", "message": "boom\u{1b}[2J"}));
        assert_eq!(e, "The model failed: boom[2J");
    }
}
