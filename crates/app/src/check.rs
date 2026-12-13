//! Checks on everything the webview sends, before it reaches deckd, git or
//! the file system. The webview is treated as untrusted.

use std::path::{Component, Path, PathBuf};

use deck_proto::manager::{
    check_manager_text, check_pending_id, check_provider, check_sdp, check_secret,
};
use deck_proto::panevoice::{check_pane_call, check_pane_sdp};
use deck_proto::{ClientKind, MAX_CAPTURE_LINES, MAX_PASTE, MAX_TITLE, PaneId, Request};
use serde_json::Value;

/// The longest voice call id deckd hands out (it uses at most 128).
const MAX_CALL_ID: usize = 200;
/// The longest answer to the sign-in's prompt that deckd takes.
const MAX_LOGIN_INPUT: usize = 4096;
/// The longest link `open_url` opens; sign-in links carry long query strings.
const MAX_URL: usize = 8192;

/// A request for deckd in its wire form, such as `{"cmd":"snapshot"}`.
pub fn request(raw: Value) -> Result<Request, String> {
    let req: Request = serde_json::from_value(raw).map_err(|e| format!("bad request: {e}"))?;
    if !req.allowed(ClientKind::Window) {
        return Err(format!("the window may not send {}", req.name()));
    }
    let checked = match &req {
        Request::PaneOpen(open) => open.validate(),
        Request::AgentOpen(open) => open.validate(),
        Request::PanePaste { text, .. } if text.len() > MAX_PASTE => {
            return Err("the paste is larger than 64 KiB".into());
        }
        Request::PaneCapture { lines, .. } if *lines == 0 || *lines > MAX_CAPTURE_LINES => {
            return Err(format!("lines must be 1 to {MAX_CAPTURE_LINES}"));
        }
        Request::ManagerSend { text } => check_manager_text(text),
        Request::PendingApprove { id } | Request::PendingReject { id } => check_pending_id(id),
        Request::ManagerSettingsSet(settings) => settings.validate(),
        // The error text never holds the value.
        Request::SecretSet { value, .. } => check_secret(value),
        Request::VoiceStart { sdp } => check_sdp(sdp),
        Request::PaneVoiceStart { sdp_offer, .. } => check_pane_sdp(sdp_offer),
        Request::PaneVoiceStop {
            call: Some(call), ..
        } => check_pane_call(call),
        Request::VoiceEnd { call_id } | Request::VoiceMute { call_id, .. }
            if !call_id_ok(call_id) =>
        {
            return Err("bad voice call id".into());
        }
        Request::ManagerLogin { provider } | Request::ManagerLogout { provider } => {
            check_provider(provider)
        }
        // The error text never holds the answer: it may be a code or a
        // redirect address with one in it.
        Request::ManagerLoginInput { value, .. } if !login_input_ok(value) => {
            return Err(format!(
                "the answer must be one line of 1 to {MAX_LOGIN_INPUT} bytes"
            ));
        }
        Request::ManagerLoginInput { provider, .. } => check_provider(provider),
        _ => Ok(()),
    };
    checked.map_err(|e| e.to_string())?;
    Ok(req)
}

/// A call id from `voice_start`'s answer: ASCII letters, digits and `_.:-`.
fn call_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CALL_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// An answer for the sign-in's prompt, as deckd takes it once trimmed.
fn login_input_ok(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value.len() <= MAX_LOGIN_INPUT && !value.chars().any(char::is_control)
}

/// The hosts `open_url` opens links on: the ChatGPT sign-in pages the
/// manager shows. deckd sends the link, so any other host is refused.
pub const OPEN_HOSTS: [&str; 2] = ["auth.openai.com", "chatgpt.com"];

/// A link for the system opener: `https://` and one of [`OPEN_HOSTS`]
/// exactly (no port, no user part), then an optional path, query or
/// fragment of printable ASCII only. It starts with `https://`, so the
/// opener can never read it as an option.
pub fn https_url(raw: &str) -> Result<(), String> {
    let refused = || {
        format!(
            "the deck opens only https links on {}",
            OPEN_HOSTS.join(" or ")
        )
    };
    let rest = raw.strip_prefix("https://").ok_or_else(refused)?;
    let (host, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let ok = raw.len() <= MAX_URL
        && OPEN_HOSTS.contains(&host)
        && tail.bytes().all(|b| b.is_ascii_graphic());
    if ok { Ok(()) } else { Err(refused()) }
}

/// An absolute path to a folder that exists. Returns it without symlinks.
pub fn existing_dir(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
        return Err("bad path".into());
    }
    let path = Path::new(raw);
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("{raw:?} is not an absolute path"));
    }
    let real = std::fs::canonicalize(path).map_err(|e| format!("{raw}: {e}"))?;
    if !real.is_dir() {
        return Err(format!("{raw} is not a folder"));
    }
    Ok(real)
}

/// A project folder: the top folder of a git repo or worktree, or a folder
/// that is not a git repo (`places::check_repo`).
pub fn project_dir(raw: &str) -> Result<PathBuf, String> {
    crate::places::check_repo(&existing_dir(raw)?)
}

/// A task or worktree title, with the same rules deckd uses for pane titles.
pub fn title(raw: &str) -> Result<String, String> {
    let title = raw.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE {
        return Err(format!("the title must have 1 to {MAX_TITLE} characters"));
    }
    if title.chars().any(char::is_control) {
        return Err("the title has a control character".into());
    }
    Ok(title.to_owned())
}

/// A base to branch from: a branch, tag or commit name. Strict on purpose,
/// so it can never look like an option or a revision range.
pub fn base_ref(raw: Option<String>) -> Result<Option<String>, String> {
    let Some(base) = raw else { return Ok(None) };
    let ok = !base.is_empty()
        && base.len() <= 200
        && !base.starts_with(['-', '/', '.'])
        && !base.ends_with(['/', '.'])
        && !base.ends_with(".lock")
        && !base.contains("..")
        && !base.contains("//")
        && !base.contains("@{")
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-+@".contains(&b));
    if ok {
        Ok(Some(base))
    } else {
        Err(format!("bad base {base:?}"))
    }
}

pub fn pane(raw: &str) -> Result<PaneId, String> {
    PaneId::try_from(raw).map_err(|e| e.to_string())
}

/// A terminal size from xterm.js.
pub fn term_size(cols: u16, rows: u16) -> Result<(), String> {
    if !(2..=1000).contains(&cols) || !(1..=1000).contains(&rows) {
        return Err(format!("bad terminal size {cols}x{rows}"));
    }
    Ok(())
}

/// Text from xterm.js. `binary` input (from `onBinary`) holds one byte per
/// character, each below 256.
pub fn term_input(data: String, binary: bool) -> Result<Vec<u8>, String> {
    if !binary {
        return Ok(data.into_bytes());
    }
    data.chars()
        .map(|c| {
            u8::try_from(u32::from(c))
                .map_err(|_| "binary input holds a character above 255".to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_come_in_wire_form_and_are_scoped() {
        assert_eq!(
            request(json!({ "cmd": "snapshot" })).unwrap(),
            Request::Snapshot
        );
        let close = request(json!({ "cmd": "pane_close", "args": { "pane": "p4" } })).unwrap();
        assert_eq!(
            close,
            Request::PaneClose {
                pane: PaneId::new(4)
            }
        );
        // Hooks report state; the window may not.
        let report =
            json!({ "cmd": "state_report", "args": { "pane": "p1", "event": "turn", "time": 0 } });
        assert!(request(report).unwrap_err().contains("may not"));
        assert!(request(json!({ "cmd": "pane_close", "args": { "pane": "p1;rm" } })).is_err());
        assert!(request(json!({ "cmd": "shell", "args": "rm -rf ~" })).is_err());
        assert!(
            request(json!("{\"cmd\":\"ping\"}")).is_err(),
            "a raw line is not a request"
        );
    }

    #[test]
    fn pane_requests_are_validated() {
        let open = |cwd: &str, env: Value| {
            json!({ "cmd": "pane_open", "args": {
                "kind": "shell", "title": "shell", "cwd": cwd,
                "argv": ["/bin/sh", "-c", "exec \"${SHELL:-/bin/sh}\" -l"], "env": env,
            }})
        };
        assert!(request(open("/tmp", json!({}))).is_ok());
        assert!(request(open("tmp", json!({}))).is_err());
        assert!(request(open("/tmp", json!({ "DECK_PANE": "p9" }))).is_err());
        let agent = json!({ "cmd": "agent_open", "args": {
            "harness": "../x", "title": "t", "cwd": "/tmp" }});
        assert!(request(agent).is_err());
        let big = json!({ "cmd": "pane_paste", "args": {
            "pane": "p1", "text": "x".repeat(MAX_PASTE + 1), "enter": false }});
        assert!(request(big).unwrap_err().contains("64 KiB"));
        let capture = json!({ "cmd": "pane_capture", "args": { "pane": "p1", "lines": 5000 }});
        assert!(request(capture).is_err());
    }

    #[test]
    fn manager_requests_are_validated_before_deckd() {
        let send = |text: &str| request(json!({ "cmd": "manager_send", "args": { "text": text } }));
        assert!(send("what waits on me?").is_ok());
        assert!(send("  \n").is_err());
        assert!(send(&"x".repeat(8 * 1024 + 1)).is_err());

        let approve = |id: &str| request(json!({ "cmd": "pending_approve", "args": { "id": id } }));
        assert!(approve("0123456789abcdef").is_ok());
        assert!(approve("0123456789ABCDEF").is_err());
        assert!(request(json!({ "cmd": "pending_reject", "args": { "id": "../x" } })).is_err());

        let settings = |model: &str| {
            request(json!({ "cmd": "manager_settings_set", "args": {
                "model": model, "daily_tokens": 0, "daily_voice_minutes": 20,
            }}))
        };
        assert!(settings("gpt-5.5").is_ok());
        assert!(settings("--yolo").is_err());
        assert!(
            request(json!({ "cmd": "manager_settings_set", "args": {
                "daily_tokens": 200000, "daily_voice_minutes": 20,
            }}))
            .is_ok(),
            "no model means the deck's default"
        );

        let voice = request(
            json!({ "cmd": "voice_start", "args": { "sdp": "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n" } }),
        );
        assert!(voice.is_ok());
        assert!(
            request(json!({ "cmd": "voice_start", "args": { "sdp": "GET / HTTP/1.1" } })).is_err()
        );
        let end = |id: &str| request(json!({ "cmd": "voice_end", "args": { "call_id": id } }));
        assert!(end("rtc_u1_9c6574da8b8a41a1").is_ok());
        assert!(end("").is_err());
        assert!(end("rtc 1").is_err());
        assert!(end(&"a".repeat(201)).is_err());
        let mute = |id: &str| {
            request(json!({ "cmd": "voice_mute", "args": { "call_id": id, "muted": true } }))
        };
        assert!(mute("v0123456789abcdef").is_ok());
        assert!(mute("v1; rm").is_err());

        let pane_voice = |sdp: &str| {
            request(
                json!({ "cmd": "pane_voice_start", "args": { "pane": "p3", "sdp_offer": sdp } }),
            )
        };
        assert!(pane_voice("v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n").is_ok());
        assert!(pane_voice("v=0\r\na=\u{1b}[2J\r\n").is_err());
        assert!(pane_voice(&format!("v=0\r\n{}", "a".repeat(40 * 1024))).is_err());
        assert!(
            request(json!({ "cmd": "pane_voice_start", "args": { "pane": "../p3", "sdp_offer": "v=0\r\n" } }))
                .is_err()
        );
        assert!(request(json!({ "cmd": "pane_voice_stop", "args": { "pane": "p3" } })).is_ok());
        let stop = |call: &str| {
            request(json!({ "cmd": "pane_voice_stop", "args": { "pane": "p3", "call": call } }))
        };
        assert!(stop("c0123456789abcdef").is_ok());
        assert!(stop("c01; rm").is_err());
        // Only a pane's voice extension sends these.
        let ask = request(json!({ "cmd": "pane_voice_ask" }));
        assert!(ask.unwrap_err().contains("may not"));
        let answer = json!({ "cmd": "pane_voice_answer", "args": { "call": "c0123456789abcdef", "sdp_answer": "v=0\r\n" } });
        assert!(request(answer).unwrap_err().contains("may not"));
    }

    #[test]
    fn sign_in_requests_are_validated_and_never_echo_the_answer() {
        let login = |cmd: &str, provider: &str| {
            request(json!({ "cmd": cmd, "args": { "provider": provider } }))
        };
        for cmd in ["manager_login", "manager_logout"] {
            assert!(login(cmd, "chatgpt").is_ok(), "{cmd}");
            assert!(login(cmd, "../chatgpt").is_err(), "{cmd}");
            assert!(login(cmd, "--help").is_err(), "{cmd}");
        }
        assert_eq!(
            request(json!({ "cmd": "manager_login_providers" })).unwrap(),
            Request::ManagerLoginProviders
        );
        assert_eq!(
            request(json!({ "cmd": "manager_login_cancel" })).unwrap(),
            Request::ManagerLoginCancel
        );

        let input = |provider: &str, value: &str| {
            request(
                json!({ "cmd": "manager_login_input", "args": { "provider": provider, "value": value } }),
            )
        };
        assert!(input("anthropic", "  abc123#state-xyz\n").is_ok());
        assert!(input("Anthropic", "abc").is_err());
        assert!(input("anthropic", " \n ").is_err());
        assert!(input("anthropic", &"x".repeat(4097)).is_err());
        let err = input("anthropic", "code-very-secret\u{7}rest").unwrap_err();
        assert!(!err.contains("very-secret"), "{err}");
    }

    #[test]
    fn only_https_links_on_the_sign_in_hosts_reach_the_system_opener() {
        for good in [
            "https://auth.openai.com/codex/device",
            "https://auth.openai.com/oauth/authorize?code=true&client_id=9d1c&state=a%2Fb#x",
            "https://chatgpt.com",
            "https://chatgpt.com/#settings",
        ] {
            assert!(https_url(good).is_ok(), "{good}");
        }
        for bad in [
            "http://auth.openai.com/",
            "https://",
            "https://:443/",
            "https://claude.ai/oauth/authorize",
            "https://evil.example/",
            "https://auth.openai.com.evil.example/",
            "https://evil.chatgpt.com/",
            "https://auth.openai.com:8443/",
            "https://user@auth.openai.com/",
            "https://localhost:8443",
            "https://chatgpt.com/\n",
            "https://chatgpt.com/é",
            " https://chatgpt.com/",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "-a Calculator",
        ] {
            assert!(https_url(bad).is_err(), "{bad:?}");
        }
        assert!(https_url(&format!("https://chatgpt.com/{}", "a".repeat(MAX_URL))).is_err());
    }

    #[test]
    fn a_refused_secret_is_never_named_in_the_error() {
        let secret = "123456789:AA-very-secret\u{7}value";
        let err = request(
            json!({ "cmd": "secret_set", "args": { "name": "telegram_token", "value": secret } }),
        )
        .unwrap_err();
        assert!(!err.contains("very-secret"), "{err}");
        let ok = request(
            json!({ "cmd": "secret_set", "args": { "name": "telegram_token", "value": "env:TELEGRAM_BOT_TOKEN" } }),
        );
        assert!(ok.is_ok());
        // The manager has no key: deckd signs it in to ChatGPT.
        assert!(
            request(json!({ "cmd": "secret_clear", "args": { "name": "openai_key" } })).is_err()
        );
    }

    #[test]
    fn paths_must_be_absolute_existing_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        assert_eq!(
            existing_dir(dir).unwrap(),
            std::fs::canonicalize(dir).unwrap()
        );
        assert!(existing_dir("relative/path").is_err());
        assert!(existing_dir("").is_err());
        assert!(existing_dir(&format!("{dir}/../x")).is_err());
        assert!(existing_dir(&format!("{dir}/missing")).is_err());
        assert!(existing_dir(&format!("{dir}\n")).is_err());
        let file = tmp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(
            existing_dir(file.to_str().unwrap())
                .unwrap_err()
                .contains("not a folder")
        );
    }

    #[test]
    fn a_project_folder_may_be_a_plain_folder_but_not_a_broken_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        assert!(project_dir(dir).is_ok());
        // A worktree's .git file that points nowhere.
        std::fs::write(tmp.path().join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert!(
            project_dir(dir)
                .unwrap_err()
                .contains("not the top folder of a git repo")
        );
    }

    #[test]
    fn titles_follow_the_proto_rules() {
        assert_eq!(title("  Rate limiting  ").unwrap(), "Rate limiting");
        assert!(title("   ").is_err());
        assert!(title(&"x".repeat(MAX_TITLE + 1)).is_err());
        assert!(
            title(&"é".repeat(MAX_TITLE)).is_ok(),
            "the limit counts characters"
        );
        assert!(title("a\x1b]0;x\x07").is_err());
    }

    #[test]
    fn bases_cannot_look_like_options_or_ranges() {
        for good in [
            "main",
            "origin/main",
            "v1.2.0",
            "feature/x-y_z",
            "3f2a9c1",
            "HEAD",
        ] {
            assert_eq!(
                base_ref(Some(good.into())).unwrap().as_deref(),
                Some(good),
                "{good}"
            );
        }
        for bad in [
            "",
            "-b",
            "--upload-pack=x",
            "main..dev",
            "a b",
            "main@{1}",
            "x.lock",
            "/abs",
            "a//b",
            "a\nb",
        ] {
            assert!(base_ref(Some(bad.into())).is_err(), "{bad:?}");
        }
        assert_eq!(base_ref(None).unwrap(), None);
    }

    #[test]
    fn panes_and_sizes() {
        assert_eq!(pane("p7").unwrap(), PaneId::new(7));
        assert!(pane("=p7").is_err());
        assert!(term_size(80, 24).is_ok());
        assert!(term_size(0, 24).is_err());
        assert!(term_size(80, 5000).is_err());
    }

    #[test]
    fn binary_input_keeps_bytes() {
        assert_eq!(term_input("é".into(), false).unwrap(), "é".as_bytes());
        assert_eq!(
            term_input("\u{1b}[M\u{ff}".into(), true).unwrap(),
            [0x1b, b'[', b'M', 0xff]
        );
        assert!(term_input("ā".into(), true).is_err());
    }
}
