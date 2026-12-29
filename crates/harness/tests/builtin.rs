//! The built-in harnesses, the registry and the screen rules on sample
//! screens, through the public API.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers fail loudly on purpose"
)]

use std::fs;

use deck_harness::{
    HarnessError, HostKind, InstallPlan, InstallShell, Lamp, PermissionLevel, Registry, RunMode,
    RunVars, strip_ansi,
};

fn builtins() -> Registry {
    Registry::load(None).expect("the built-in harnesses load")
}

fn argv(
    id: &str,
    mode: RunMode,
    permission: PermissionLevel,
    readonly: bool,
    vars: RunVars<'_>,
) -> Vec<String> {
    builtins()
        .get(id)
        .unwrap()
        .manifest
        .argv(mode, permission, readonly, &vars)
        .unwrap()
}

const N: PermissionLevel = PermissionLevel::Normal;

#[test]
fn every_builtin_loads_with_its_files() {
    let reg = builtins();
    let ids: Vec<&str> = reg.iter().map(|h| h.manifest.id.as_str()).collect();
    assert_eq!(ids, ["agy", "claude", "omp"]);
    for h in reg.iter() {
        let m = &h.manifest;
        assert!(h.rules.is_some(), "{}: screen rules", m.id);
        assert_eq!(m.version_argv().first(), Some(&m.binary), "{}", m.id);
        assert_eq!(
            m.has_hooks(),
            m.render_hooks("/usr/local/bin/deck").is_some(),
            "{}",
            m.id
        );
    }
    assert!(reg.get("claude").unwrap().manifest.has_hooks());
    assert!(reg.get("nope").is_none());
}

#[test]
fn builtins_install_from_their_official_scripts() {
    let reg = builtins();
    for (id, url, shell) in [
        ("omp", "https://omp.sh/install", InstallShell::Sh),
        (
            "agy",
            "https://antigravity.google/cli/install.sh",
            InstallShell::Bash,
        ),
        ("claude", "https://claude.ai/install.sh", InstallShell::Bash),
    ] {
        let m = &reg.get(id).unwrap().manifest;
        assert_eq!(
            m.install_plan(),
            InstallPlan::Script {
                url,
                shell,
                args: &[]
            },
            "{id}"
        );
        assert_eq!(
            m.install_shown(),
            format!("curl -fsSL {url} | {}", shell.program())
        );
    }
}

#[test]
fn omp_puts_the_effort_on_the_model() {
    let v = RunVars {
        model: Some("opus"),
        effort: Some("high"),
        ..Default::default()
    };
    assert_eq!(
        argv("omp", RunMode::Interactive, N, false, v),
        ["omp", "--model", "opus:high"]
    );
    let v = RunVars {
        model: Some("opus"),
        ..Default::default()
    };
    assert_eq!(
        argv("omp", RunMode::Interactive, N, false, v),
        ["omp", "--model", "opus"]
    );
    let v = RunVars {
        effort: Some("low"),
        ..Default::default()
    };
    assert_eq!(
        argv("omp", RunMode::Interactive, N, false, v),
        ["omp", "--thinking", "low"]
    );
    assert_eq!(
        argv("omp", RunMode::Interactive, N, false, RunVars::default()),
        ["omp"]
    );

    let v = RunVars {
        session: Some("019c625b-b900-7000-8000-000000000001"),
        ..Default::default()
    };
    assert_eq!(
        argv("omp", RunMode::Resume, PermissionLevel::Auto, false, v),
        [
            "omp",
            "--resume",
            "019c625b-b900-7000-8000-000000000001",
            "--approval-mode",
            "write"
        ]
    );
}

#[test]
fn agy_takes_model_and_effort_as_flags() {
    let v = RunVars {
        model: Some("gemini-3-pro"),
        effort: Some("max"),
        ..Default::default()
    };
    assert_eq!(
        argv("agy", RunMode::Interactive, PermissionLevel::Auto, false, v),
        [
            "agy",
            "--model",
            "gemini-3-pro",
            "--effort",
            "max",
            "--mode",
            "auto"
        ]
    );
    let v = RunVars {
        session: Some("055a398f-db14-4c5f-abbb-1bf03f8120a7"),
        ..Default::default()
    };
    assert_eq!(
        argv("agy", RunMode::Resume, PermissionLevel::Skip, false, v),
        [
            "agy",
            "--conversation",
            "055a398f-db14-4c5f-abbb-1bf03f8120a7",
            "--dangerously-skip-permissions"
        ]
    );
    // Effort levels come from the manifest.
    let err = builtins()
        .get("agy")
        .unwrap()
        .manifest
        .argv(
            RunMode::Interactive,
            N,
            false,
            &RunVars {
                effort: Some("xhigh"),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(err, HarnessError::BadValue { name: "effort", .. }),
        "{err}"
    );
}

#[test]
fn the_prompt_is_one_element_even_when_it_looks_like_a_flag() {
    let prompt = "--dangerously-skip-permissions please; fix the tests && push";
    let v = RunVars {
        prompt: Some(prompt),
        ..Default::default()
    };
    assert_eq!(
        argv("agy", RunMode::Headless, N, false, v),
        ["agy", "-p", prompt, "--output-format", "json"]
    );
    assert_eq!(
        argv("omp", RunMode::Headless, N, false, v),
        ["omp", "-p", "--mode", "json", "--", prompt]
    );
    let v = RunVars {
        prompt: Some(prompt),
        model: Some("sonnet"),
        ..Default::default()
    };
    assert_eq!(
        argv("claude", RunMode::Headless, PermissionLevel::Skip, true, v),
        [
            "claude",
            "-p",
            "--model",
            "sonnet",
            "--output-format",
            "stream-json",
            "--verbose",
            "--dangerously-skip-permissions",
            "--permission-mode",
            "plan",
            "--",
            prompt,
        ]
    );
}

#[test]
fn option_like_model_and_session_are_refused() {
    let reg = builtins();
    for id in ["claude", "omp", "agy"] {
        let m = &reg.get(id).unwrap().manifest;
        let bad_model = RunVars {
            model: Some("--dangerously-skip-permissions"),
            ..Default::default()
        };
        let err = m
            .argv(RunMode::Interactive, N, false, &bad_model)
            .unwrap_err();
        assert!(
            matches!(err, HarnessError::BadValue { name: "model", .. }),
            "{id}: {err}"
        );
        let bad_session = RunVars {
            session: Some("-c"),
            ..Default::default()
        };
        let err = m.argv(RunMode::Resume, N, false, &bad_session).unwrap_err();
        assert!(
            matches!(
                err,
                HarnessError::BadValue {
                    name: "session",
                    ..
                }
            ),
            "{id}: {err}"
        );
        let err = m
            .argv(RunMode::Resume, N, false, &RunVars::default())
            .unwrap_err();
        assert!(
            matches!(
                err,
                HarnessError::Missing {
                    name: "session",
                    ..
                }
            ),
            "{id}: {err}"
        );
    }
}

#[test]
fn permission_defaults_and_fallbacks() {
    let reg = builtins();
    let m = |id| &reg.get(id).unwrap().manifest;
    for id in ["claude", "omp", "agy"] {
        assert_eq!(
            m(id).default_permission(HostKind::Laptop),
            PermissionLevel::Normal
        );
        assert_eq!(
            m(id).default_permission(HostKind::Vps),
            PermissionLevel::Auto
        );
    }
    // omp has no read-only flags.
    let err = m("omp")
        .argv(RunMode::Interactive, N, true, &RunVars::default())
        .unwrap_err();
    assert!(
        matches!(
            err,
            HarnessError::Unsupported {
                what: "read-only flags",
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn claude_hooks_render_as_json_with_the_quoted_deck_path() {
    let reg = builtins();
    let claude = &reg.get("claude").unwrap().manifest;
    let deck = "/Users/ann o'neil/.cyberspace/bin/deck";
    let text = claude.render_hooks(deck).unwrap().unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");

    let command = |event: &str| -> String {
        json["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let quoted = r"'/Users/ann o'\''neil/.cyberspace/bin/deck'";
    assert_eq!(
        command("UserPromptSubmit"),
        format!("{quoted} state working --session-field session_id")
    );
    assert_eq!(
        command("PreToolUse"),
        format!("{quoted} state working --session-field session_id")
    );
    assert_eq!(
        command("Notification"),
        format!("{quoted} state needs --session-field session_id")
    );
    assert_eq!(
        command("Stop"),
        format!(
            "{quoted} state turn --session-field session_id --summary-field last_assistant_message"
        )
    );
    assert_eq!(
        command("StopFailure"),
        format!("{quoted} state failure --session-field session_id")
    );
    assert_eq!(
        command("SessionStart"),
        format!("{quoted} state session --session-field session_id")
    );
    assert_eq!(
        json["hooks"]["Notification"][0]["matcher"],
        "permission_prompt|elicitation_dialog"
    );

    // A plain path needs no quotes.
    let plain = claude.render_hooks("/usr/local/bin/deck").unwrap().unwrap();
    assert!(
        plain.contains("\"/usr/local/bin/deck state turn "),
        "{plain}"
    );
    // A NUL cannot be quoted.
    assert!(claude.render_hooks("/bin/de\0ck").unwrap().is_err());
    assert!(
        builtins()
            .get("omp")
            .unwrap()
            .manifest
            .render_hooks("/x/deck")
            .is_none()
    );
}

/// A temp folder for user manifests.
fn user_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

const USER_OMP: &str = r#"
id = "omp"
name = "omp (mine)"
binary = "omp"
version = ["omp", "--version"]
install = { manual = "brew install omp" }
login = ["omp"]

[run]
interactive = ["omp", "--profile", "work", ["--model", "{model}"]]

[screen]
rules = "omp-rules.toml"
"#;

const USER_RULES: &str = r#"
[[rules]]
id = "mine"
state = "needs_you"
priority = 1
region = "last_non_empty_line"
contains = ["waiting on you"]
"#;

#[test]
fn a_user_manifest_replaces_the_builtin() {
    let dir = user_dir(&[
        ("omp.toml", USER_OMP),
        ("omp-rules.toml", USER_RULES),
        ("notes.txt", "not a manifest"),
    ]);
    let reg = Registry::load(Some(dir.path())).unwrap();
    assert_eq!(reg.iter().count(), 3);
    let omp = reg.get("omp").unwrap();
    assert_eq!(omp.manifest.name, "omp (mine)");
    assert_eq!(
        omp.manifest
            .argv(RunMode::Interactive, N, false, &RunVars::default())
            .unwrap(),
        ["omp", "--profile", "work"]
    );
    let got = omp
        .rules
        .as_ref()
        .unwrap()
        .classify("…\nwaiting on you\n")
        .unwrap();
    assert_eq!((got.lamp, got.rule.as_str()), (Lamp::NeedsYou, "mine"));
    // The other built-ins stay.
    assert_eq!(reg.get("claude").unwrap().manifest.name, "Claude Code");
}

#[test]
fn a_missing_user_folder_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let reg = Registry::load(Some(&dir.path().join("absent"))).unwrap();
    assert_eq!(reg.iter().count(), 3);
}

#[test]
fn user_file_errors_name_the_file() {
    let bad = USER_OMP.replace("[run]", "colour = \"red\"\n[run]");
    let dir = user_dir(&[("omp.toml", &bad), ("omp-rules.toml", USER_RULES)]);
    let err = Registry::load(Some(dir.path())).unwrap_err().to_string();
    let file = dir.path().join("omp.toml").display().to_string();
    assert!(err.starts_with(&format!("{file}: ")), "{err}");
    assert!(err.contains("unknown field `colour`"), "{err}");

    let dir = user_dir(&[
        ("omp.toml", USER_OMP),
        ("omp-rules.toml", &USER_RULES.replace("priority", "prio")),
    ]);
    let err = Registry::load(Some(dir.path())).unwrap_err().to_string();
    let file = dir.path().join("omp-rules.toml").display().to_string();
    assert!(err.starts_with(&format!("{file}: ")), "{err}");

    // A .toml file that is neither a manifest nor a rules file.
    let dir = user_dir(&[
        ("omp.toml", USER_OMP),
        ("omp-rules.toml", USER_RULES),
        ("stray.toml", "x = 1"),
    ]);
    let err = Registry::load(Some(dir.path())).unwrap_err().to_string();
    assert!(err.contains("stray.toml"), "{err}");

    // Two user files with one id.
    let dir = user_dir(&[
        ("a.toml", USER_OMP),
        ("b.toml", USER_OMP),
        ("omp-rules.toml", USER_RULES),
    ]);
    let err = Registry::load(Some(dir.path())).unwrap_err().to_string();
    assert!(err.contains("b.toml") && err.contains("\"omp\""), "{err}");
}

#[test]
fn usage_reports_parse_with_the_agy_manifest() {
    let reg = builtins();
    let agy = &reg.get("agy").unwrap().manifest;
    assert_eq!(agy.usage_argv().unwrap(), ["agy", "usage", "--json"]);
    let report = r#"{"quotas": [
        {"model_group": "Gemini Pro", "remaining_percent": 71, "reset_time": "2026-12-09T21:00:00Z"},
        {"model_group": "Claude and GPT", "remaining_percent": "12.5%"}
    ]}"#;
    let rows = agy.parse_usage(report).unwrap().windows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "Gemini Pro");
    assert_eq!(rows[0].remaining_percent, Some(71.0));
    assert_eq!(rows[0].resets_at, Some(1_796_850_000));
    assert_eq!(rows[1].remaining_percent, Some(12.5));
    assert_eq!(rows[1].resets_at, None);
    assert!(agy.parse_usage("not json").is_err());
    assert!(reg.get("claude").unwrap().manifest.usage_argv().is_none());
}

/// The shape of `omp usage --json`, verified with omp 19.5.1: one report
/// for each account, so two accounts of one provider repeat the window
/// names. The emails are made up.
const OMP_USAGE: &str = r#"{"generatedAt":1796800000000,"reports":[
  {"provider":"openai-codex","fetchedAt":1796800000000,"metadata":{"planType":"plus","email":"one@example.com","credentialId":1},"limits":[
    {"id":"openai-codex:primary","label":"7 days","window":{"id":"7d","label":"7 days","durationMs":604800000,"resetsAt":1797300000000},
     "amount":{"used":250000,"limit":1000000,"remaining":750000,"usedFraction":0.25,"remainingFraction":0.75,"unit":"tokens"},"status":"ok"}]},
  {"provider":"anthropic","fetchedAt":1796800000000,"metadata":{"email":"one@example.com","orgName":"Team","credentialId":6},"limits":[
    {"id":"anthropic:5h","label":"Claude 5 Hour","window":{"id":"5h","label":"5 Hour","durationMs":18000000},
     "amount":{"used":0,"limit":100,"remaining":100,"usedFraction":0,"remainingFraction":1,"unit":"percent"},"status":"ok"},
    {"id":"anthropic:7d","label":"Claude 7 Day","window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1797152400000},
     "amount":{"used":86,"limit":100,"remaining":14,"usedFraction":0.86,"remainingFraction":0.14,"unit":"percent"},"status":"ok"}]},
  {"provider":"anthropic","fetchedAt":1796800000000,"metadata":{"email":"two@example.com","credentialId":7},"limits":[
    {"id":"anthropic:5h","label":"Claude 5 Hour","window":{"id":"5h","label":"5 Hour","durationMs":18000000,"resetsAt":1796810000000},
     "amount":{"used":40,"limit":100,"remaining":60,"usedFraction":0.4,"remainingFraction":0.6,"unit":"percent"},"status":"ok"},
    {"id":"anthropic:7d","label":"Claude 7 Day","window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1797757200000},
     "amount":{"used":5,"limit":100,"remaining":95,"usedFraction":0.05,"remainingFraction":0.95,"unit":"percent"},"status":"ok"}]}
],
"accountsWithoutUsage":[{"provider":"anthropic","type":"oauth","email":"three@example.com"}],
"disabledCredentials":[{"id":9,"provider":"openai-codex","type":"oauth","email":"four@example.com","cause":"refresh failed"}],
"capacity":{}}"#;

#[test]
fn omp_usage_reads_every_account() {
    let reg = builtins();
    let omp = &reg.get("omp").unwrap().manifest;
    assert_eq!(omp.usage_argv().unwrap(), ["omp", "usage", "--json"]);
    let read = omp.parse_usage(OMP_USAGE).unwrap();
    let got: Vec<(&str, &str, Option<i64>, Option<i64>)> = read
        .windows
        .iter()
        .map(|w| {
            let left = w.remaining_percent.map(|p| p.round() as i64);
            (
                w.account.as_deref().unwrap(),
                w.name.as_str(),
                left,
                w.resets_at,
            )
        })
        .collect();
    let codex = "openai-codex · one@example.com";
    let (one, two) = ("anthropic · one@example.com", "anthropic · two@example.com");
    assert_eq!(
        got,
        [
            // The fraction works whatever the unit.
            (codex, "7 days", Some(75), Some(1_797_300_000)),
            (one, "Claude 5 Hour", Some(100), None),
            (one, "Claude 7 Day", Some(14), Some(1_797_152_400)),
            (two, "Claude 5 Hour", Some(60), Some(1_796_810_000)),
            (two, "Claude 7 Day", Some(95), Some(1_797_757_200)),
        ]
    );
    assert_eq!(
        read.accounts_without_usage,
        [
            "anthropic · three@example.com",
            "openai-codex · four@example.com"
        ]
    );
}

#[test]
fn omp_usage_with_no_account_reads_as_empty() {
    let reg = builtins();
    let omp = &reg.get("omp").unwrap().manifest;
    // What omp 19.5.1 prints with no sign-in at all.
    let none = r#"{"generatedAt":1796800000000,"reports":[],"accountsWithoutUsage":[],"disabledCredentials":[],"capacity":{}}"#;
    let read = omp.parse_usage(none).unwrap();
    assert!(read.windows.is_empty());
    assert!(read.accounts_without_usage.is_empty());
}

#[test]
fn omp_results_come_from_the_last_turn() {
    let reg = builtins();
    let omp = &reg.get("omp").unwrap().manifest;
    let output = [
        r#"{"type":"session","version":3,"id":"019c625b-b900-7000-8000-000000000001","cwd":"/home/ann/w"}"#,
        r#"{"type":"agent_start"}"#,
        r#"{"type":"turn_start"}"#,
        r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"Let me run the tests."},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
        r#"{"type":"tool_execution_end","toolCallId":"c1","result":{"content":[{"type":"text","text":"ok. 31 passed"}]}}"#,
        r#"{"type":"turn_start"}"#,
        r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"All green."},{"type":"text","text":"All 31 tests pass."}]}}"#,
        r#"{"type":"agent_end","messages":[{"role":"user","content":[{"type":"text","text":"run the tests"}]}]}"#,
    ]
    .join("\n");
    let got = omp.parse_result(&output).unwrap();
    assert_eq!(got.text.as_deref(), Some("All 31 tests pass."));
    assert_eq!(
        got.session.as_deref(),
        Some("019c625b-b900-7000-8000-000000000001")
    );
}

#[test]
fn claude_results_come_from_the_result_event() {
    let reg = builtins();
    let claude = &reg.get("claude").unwrap().manifest;
    let output = [
        r#"{"type":"system","subtype":"init","session_id":"5f0c2a8e-3b1d-4c6f-8e2a-9d7b1c3e5a40","tools":[]}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading."}]},"session_id":"5f0c2a8e-3b1d-4c6f-8e2a-9d7b1c3e5a40"}"#,
        r#"{"type":"result","subtype":"success","result":"Fixed it.","session_id":"5f0c2a8e-3b1d-4c6f-8e2a-9d7b1c3e5a40","usage":{"output_tokens":9}}"#,
    ]
    .join("\n");
    let got = claude.parse_result(&output).unwrap();
    assert_eq!(got.text.as_deref(), Some("Fixed it."));
    assert_eq!(
        got.session.as_deref(),
        Some("5f0c2a8e-3b1d-4c6f-8e2a-9d7b1c3e5a40")
    );
}

fn classify(id: &str, screen: &str) -> Option<(Lamp, String)> {
    let reg = builtins();
    let rules = reg.get(id).unwrap().rules.as_ref().unwrap();
    rules.classify(screen).map(|c| (c.lamp, c.rule))
}

fn check(id: &str, screen: &str, lamp: Lamp, rule: &str) {
    assert_eq!(
        classify(id, screen),
        Some((lamp, rule.to_owned())),
        "{id} screen:\n{}",
        strip_ansi(screen)
    );
}

const DIM: &str = "\x1b[2m";
const OFF: &str = "\x1b[0m";

fn claude_prompt_box() -> String {
    format!(
        "{DIM}──────────────────────────────────────────────────{OFF}\n\
         \x1b[1m❯\x1b[0m \x1b[7m \x1b[0m\n\
         {DIM}──────────────────────────────────────────────────{OFF}\n\
         \x20 {DIM}⏵⏵ accept edits on (shift+tab to cycle){OFF}\n"
    )
}

#[test]
fn claude_screens() {
    let working = format!(
        "\x1b[38;5;174m●\x1b[39m I'll read the failing test first.\n\
         \n\
         \x1b[38;5;174m●\x1b[39m \x1b[1mRead\x1b[22m(crates/harness/src/screen.rs)\n\
         \x20 ⎿  Read 212 lines (ctrl+o to expand)\n\
         \n\
         \x1b[38;5;216m✻\x1b[39m \x1b[38;5;216mPondering…\x1b[39m {DIM}(14s · ↑ 1.3k tokens · esc to interrupt){OFF}\n\
         \n{}",
        claude_prompt_box()
    );
    // The prompt box shows too; the running turn wins on priority.
    check("claude", &working, Lamp::Working, "turn-running");

    let idle = format!(
        "\x1b[38;5;174m●\x1b[39m All 31 tests pass. The bug was in \x1b[1mparse_region\x1b[22m.\n\n{}\n\n",
        claude_prompt_box()
    );
    check("claude", &idle, Lamp::Idle, "prompt-box");

    let permission = format!(
        "\x1b[38;5;174m●\x1b[39m \x1b[1mBash\x1b[22m(cargo test -p deck-harness)\n\
         \n\
         {DIM}────────────────────────────────────────────────────────────{OFF}\n\
         \x20\x1b[1mBash command\x1b[22m\n\
         \n\
         \x20  cargo test -p deck-harness\n\
         \x20  Run the harness tests\n\
         \n\
         \x20Do you want to proceed?\n\
         \x20\x1b[38;5;153m❯\x1b[39m \x1b[38;5;153m1. Yes\x1b[39m\n\
         \x20  2. Yes, and don't ask again for \x1b[1mcargo test\x1b[22m commands in /home/ann/cyberspace\n\
         \x20  3. No, and tell Claude what to do differently {DIM}(esc){OFF}\n\
         \n\
         \x20{DIM}Esc to cancel · Tab to amend · ctrl+e to explain{OFF}\n"
    );
    check("claude", &permission, Lamp::NeedsYou, "permission-dialog");

    let boxed = "╭────────────────────────────────────────────╮\n\
                 │ Edit file                                  │\n\
                 │ Do you want to proceed?                    │\n\
                 │ ❯ 1. Yes                                   │\n\
                 │   2. Yes, and don't ask again this session │\n\
                 │   3. No, and tell Claude what to do (esc)  │\n\
                 ╰────────────────────────────────────────────╯\n";
    check("claude", boxed, Lamp::NeedsYou, "permission-dialog");

    let trust = format!(
        "{DIM}────────────────────────────────────────{OFF}\n\
         \x20\x1b[1mDo you trust the files in this folder?\x1b[22m\n\
         \n\
         \x20/home/ann/cyberspace\n\
         \n\
         \x20❯ 1. Yes, proceed\n\
         \x20  2. No, exit\n\
         \n\
         \x20{DIM}Enter to confirm · Esc to exit{OFF}\n"
    );
    check("claude", &trust, Lamp::NeedsYou, "confirm-dialog");

    let limit = format!(
        "\x1b[38;5;174m●\x1b[39m Let me run the full suite.\n\
         \x20 ⎿  \x1b[31mClaude usage limit reached. Your limit will reset at 5pm (Europe/Berlin).\x1b[39m\n\
         \n\
         \x20    /upgrade to increase your usage limit.\n\n{}",
        claude_prompt_box()
    );
    check("claude", &limit, Lamp::Limit, "usage-limit");

    let error = format!(
        "\x1b[38;5;174m●\x1b[39m Now the store migration.\n\
         \x20 ⎿  \x1b[31mAPI Error: 529 {{\"type\":\"error\",\"error\":{{\"type\":\"overloaded_error\"}}}}\x1b[39m\n\n{}",
        claude_prompt_box()
    );
    check("claude", &error, Lamp::Error, "api-error");

    // Plain output with no prompt box: no rule.
    assert_eq!(
        classify(
            "claude",
            "\x1b[32m$\x1b[0m cargo build\n   Compiling deck v0.1.0\n"
        ),
        None
    );
}

#[test]
fn omp_screens() {
    let composer = format!(
        "{DIM}────────────────────────────────────────{OFF}\n\
         \x20\x1b[7m \x1b[0m\n\
         {DIM}────────────────────────────────────────{OFF}\n\
         \x20{DIM}~/cyberspace · opus:high · ↑12k ↓3.4k{OFF}\n"
    );
    let working = format!(
        " Reading the manifest parser.\n\n\x1b[36m⠹\x1b[0m Working… {DIM}(esc to interrupt){OFF}\n{composer}"
    );
    check("omp", &working, Lamp::Working, "turn-running");

    let spinner = format!(" Reading.\n\n\x1b[36m⠼\x1b[0m Thinking\n{composer}");
    check("omp", &spinner, Lamp::Working, "spinner");

    let approval = format!(
        " \x1b[1mbash\x1b[0m  cargo test -p deck-harness\n\
         \n\
         \x20\x1b[36m❯\x1b[0m \x1b[1mApprove\x1b[0m\n\
         \x20  Approve bash for this session\n\
         \x20  Deny\n\
         {composer}"
    );
    check("omp", &approval, Lamp::NeedsYou, "approval-prompt");

    let limit =
        format!(" \x1b[31mUsage limit reached for anthropic; resets at 17:00.\x1b[0m\n{composer}");
    check("omp", &limit, Lamp::Limit, "usage-limit");

    let idle = format!(" Done: 31 tests pass.\n\n{composer}\n");
    check("omp", &idle, Lamp::Idle, "composer");
}

#[test]
fn agy_screens() {
    let prompt_box = "╭──────────────────────────────────────────╮\n\
                      │ >                                        │\n\
                      ╰──────────────────────────────────────────╯\n";
    let working = format!(
        "  I'll check the failing test.\n\n\x1b[35m⠧\x1b[0m Analyzing the test failure\n\n{prompt_box}──── esc to cancel\n"
    );
    check("agy", &working, Lamp::Working, "turn-running");

    let idle = format!("  Done. All tests pass.\n\n{prompt_box}  {DIM}? for shortcuts{OFF}\n");
    check("agy", &idle, Lamp::Idle, "prompt-footer");

    let permission = format!(
        "  \x1b[1mRun command?\x1b[0m\n\
         \x20   cargo test\n\
         \x20 \x1b[36m❯\x1b[0m Allow once\n\
         \x20   Allow for this conversation\n\
         \x20   Deny\n\
         \n\
         \x20 {DIM}↑/↓ Navigate · tab Amend · ctrl+g edit/expand command{OFF}\n\
         \x20 {DIM}esc to cancel{OFF}\n"
    );
    check("agy", &permission, Lamp::NeedsYou, "permission-dialog");

    let trust = format!(
        "  \x1b[1mDo you trust the contents of this project?\x1b[0m\n\
         \x20 /home/ann/cyberspace\n\
         \x20 \x1b[36m❯\x1b[0m Yes, I trust this folder\n\
         \x20   No, exit\n\
         \x20 {DIM}↑/↓ Navigate · enter Confirm{OFF}\n"
    );
    check("agy", &trust, Lamp::NeedsYou, "trust-dialog");
}

#[test]
fn omp_ships_a_voice_extension_for_its_user_extension_folders_and_no_flag() {
    let reg = builtins();
    let m = &reg.get("omp").unwrap().manifest;
    let v = m.voice_install().expect("omp ships a voice extension");
    assert_eq!(v.install_as, "extensions/cyberspace-voice.ts");
    assert_eq!(v.replaces, ["extensions/cyberdeck-voice.ts"]);
    assert_eq!(v.dirs, ["~/.omp/agent", "~/.omp/profiles/*/agent"]);
    assert_eq!(v.dir_env, Some("PI_CODING_AGENT_DIR"));
    assert!(v.text.contains("pane_voice_register"), "the shipped file");
    assert_eq!(
        argv("omp", RunMode::Interactive, N, false, RunVars::default()),
        ["omp"]
    );
    for id in ["agy", "claude"] {
        assert!(
            reg.get(id).unwrap().manifest.voice_install().is_none(),
            "{id}"
        );
    }
}

/// The calls and modules the voice extension must never use: it runs inside
/// omp on the VPS and talks only to deckd's Unix socket, as a client
/// (SPEC 13.8, 20).
const FORBIDDEN_IN_VOICE: &[&str] = &[
    "listen(",
    "createServer",
    "Bun.serve",
    "Bun.listen",
    "Bun.connect",
    "Bun.spawn",
    "Bun.$",
    "fetch(",
    "XMLHttpRequest",
    "WebSocket",
    "http",
    "node:dgram",
    "node:tls",
    "node:dns",
    "node:fs",
    "child_process",
    "eval(",
    "new Function",
    "require(",
    "import(",
    "process.env.DECK_SOCK =",
];

#[test]
fn the_voice_extension_opens_no_port_and_talks_to_no_network() {
    let reg = builtins();
    let text = reg
        .get("omp")
        .unwrap()
        .manifest
        .voice_install()
        .unwrap()
        .text;
    for bad in FORBIDDEN_IN_VOICE {
        assert!(!text.contains(bad), "the voice extension uses {bad:?}");
    }
    // Its only import is node:net's client call; it never makes a server.
    let imports: Vec<&str> = text
        .lines()
        .filter(|l| l.trim_start().starts_with("import "))
        .collect();
    assert_eq!(
        imports,
        ["import { createConnection, type Socket } from \"node:net\";"],
        "{imports:?}"
    );
    assert_eq!(text.matches("createConnection(").count(), 1);
    assert!(
        text.contains("createConnection({ path: sock })"),
        "a Unix socket path only"
    );
}

#[test]
fn the_voice_check_catches_each_forbidden_call() {
    for bad in [
        "Bun.serve({ port: 1 })",
        "net.createServer()",
        "server.listen(80)",
        "await fetch(url)",
        "import { spawn } from \"node:child_process\"",
        "Bun.spawn([\"sh\"])",
        "import https from \"node:https\"",
    ] {
        assert!(
            FORBIDDEN_IN_VOICE.iter().any(|f| bad.contains(f)),
            "{bad} slips through"
        );
    }
}
