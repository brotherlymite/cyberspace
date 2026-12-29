//! The harness manifest (SPEC 11.1).

use std::collections::BTreeMap;
use std::path::{Component, Path};

use deck_proto::tasks::MAX_RESULT;
use deck_proto::{MAX_TITLE, PermissionLevel, ids, text};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::HarnessError;
use crate::template::{Template, Values, Var};

/// The longest prompt in bytes. Linux refuses a single argument of 128 KiB
/// or more.
pub const MAX_PROMPT: usize = 128 * 1024 - 1;
/// The largest usage report [`Manifest::parse_usage`] reads, in bytes.
pub const MAX_USAGE_JSON: usize = 1 << 20;
/// Year 10000 in Unix seconds: a reset time at or past it is junk.
const MAX_UNIX: f64 = 253_402_300_800.0;
/// The longest account name of a usage window, in characters.
const MAX_ACCOUNT: usize = 120;
/// The most pointers in `[usage] account` and in each list of
/// `[usage.without_usage]`.
const MAX_USAGE_POINTERS: usize = 4;
/// The most accounts without usage that one report keeps.
const MAX_WITHOUT_USAGE: usize = 50;

/// Where an agent runs. It sets the default permission level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKind {
    Laptop,
    Vps,
}

/// Which `[run]` template to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Interactive,
    Resume,
    Headless,
}

/// Values for the template placeholders. Each one is checked before use.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunVars<'a> {
    pub model: Option<&'a str>,
    pub session: Option<&'a str>,
    /// Passed as one argv element, as it is.
    pub prompt: Option<&'a str>,
    /// An absolute path to the hook file for this run.
    pub hooks_file: Option<&'a str>,
    /// One of the manifest's `efforts`.
    pub effort: Option<&'a str>,
}

/// How the harness's hooks are set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HooksMode {
    /// A flag on each run points at a hook file (`[hooks] flag`).
    Flag,
    /// The hook file is installed once for the user.
    Global,
    /// No hooks: screen rules decide the lamp.
    #[default]
    #[serde(rename = "none")]
    Off,
}

/// Where the session id comes from.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionKeys {
    /// A field of the hook input.
    pub from_hook: Option<String>,
    /// A JSON pointer into the headless output.
    pub from_stream: Option<String>,
}

/// The shape of headless output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StreamFormat {
    /// One JSON object when the run ends.
    Json,
    /// One JSON object per line while the run goes.
    StreamJson,
}

/// How to read a headless run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultSpec {
    pub format: StreamFormat,
    /// stream-json only: the answer is in the last line that matches. With
    /// no selector, it is in the last line that has `final_text`.
    pub line: Option<LineSelector>,
    /// A JSON pointer to the final answer: a string, or a list of parts
    /// whose `text` is joined for the parts of type `"text"`.
    pub final_text: Option<String>,
    /// A JSON pointer to the token usage.
    pub usage: Option<String>,
}

/// Picks lines of stream-json output: those where the string at `pointer`
/// is `equals`, for example `/type` = `"turn_end"`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineSelector {
    pub pointer: String,
    pub equals: String,
}

impl LineSelector {
    fn matches(&self, line: &Value) -> bool {
        line.pointer(&self.pointer).and_then(Value::as_str) == Some(self.equals.as_str())
    }
}

/// What a headless run printed, as [`Manifest::parse_result`] reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunResult {
    /// The final answer, without control characters other than newline and
    /// tab, cut to [`MAX_RESULT`] bytes.
    pub text: Option<String>,
    /// The session id (`[session] from_stream`), when it is a plain id.
    pub session: Option<String>,
}

/// One quota window from a usage report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageWindow {
    /// Empty when the report has no name for it.
    pub name: String,
    /// Whose window it is, from `[usage] account`: the parts found, joined
    /// with ` · ` (`anthropic · you@example.com`). None when the manifest
    /// names no account or the report has none of its parts.
    pub account: Option<String>,
    /// From 0 to 100.
    pub remaining_percent: Option<f64>,
    /// When the window resets, in Unix seconds.
    pub resets_at: Option<i64>,
}

/// A usage report as [`Manifest::parse_usage`] reads it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UsageRead {
    pub windows: Vec<UsageWindow>,
    /// Accounts that the report lists with no numbers
    /// (`[usage.without_usage]`), named like [`UsageWindow::account`],
    /// each once.
    pub accounts_without_usage: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    interactive: Template,
    resume: Option<Template>,
    headless: Option<Template>,
    readonly: Option<Template>,
    auto: Option<Template>,
    skip_permissions: Option<Template>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(try_from = "RawHooks")]
enum Hooks {
    #[default]
    Off,
    Flag {
        flag: Template,
        template: String,
    },
    Global {
        template: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHooks {
    mode: HooksMode,
    flag: Option<Template>,
    template: Option<String>,
}

impl TryFrom<RawHooks> for Hooks {
    type Error = String;

    fn try_from(raw: RawHooks) -> Result<Hooks, String> {
        if let Some(t) = &raw.template {
            check_rel_path("hooks.template", t)?;
        }
        match (raw.mode, raw.flag, raw.template) {
            (HooksMode::Flag, Some(flag), Some(template)) => {
                check_flags("hooks.flag", &flag)?;
                if !flag.uses(Var::HooksFile) {
                    return Err("hooks.flag must use {hooks_file}".into());
                }
                Ok(Hooks::Flag { flag, template })
            }
            (HooksMode::Flag, _, _) => Err("mode = \"flag\" needs flag and template".into()),
            (HooksMode::Global, None, Some(template)) => Ok(Hooks::Global { template }),
            (HooksMode::Global, _, _) => {
                Err("mode = \"global\" needs a template and no flag".into())
            }
            (HooksMode::Off, None, None) => Ok(Hooks::Off),
            (HooksMode::Off, _, _) => Err("mode = \"none\" takes no flag or template".into()),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Screen {
    rules: String,
}

/// `[voice]`: an extension through which the harness's own live voice
/// uses the Cyberspace window's mic and speaker (SPEC 13.8). On a VPS deckd
/// writes it into the harness's user extension folders; never on a laptop,
/// where the harness keeps its own audio.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Voice {
    /// The extension's file name, next to the manifest.
    extension: String,
    /// Where the file goes in each folder of `dirs`: plain relative parts,
    /// ending in `.ts` or `.js`.
    install_as: String,
    /// Names the deck gave the file before, in the same folders: a copy
    /// left there would run next to the new one, so it is removed.
    #[serde(default)]
    replaces: Vec<String>,
    /// The harness's agent folders: `~/` and plain parts. A part `*` stands
    /// for each folder that exists there (named profiles).
    dirs: Vec<String>,
    /// When deckd's own env sets this variable to an absolute path, that
    /// path is the first folder of `dirs` instead.
    #[serde(default)]
    dir_env: Option<String>,
}

/// Where a harness's voice extension is installed (`[voice]`), and its text.
#[derive(Debug, Clone, Copy)]
pub struct VoiceInstall<'a> {
    /// The extension's text, as shipped.
    pub text: &'a str,
    /// The file's path in each agent folder.
    pub install_as: &'a str,
    /// The paths the file had before; a copy there is removed.
    pub replaces: &'a [String],
    /// The agent folders: `~/` and plain parts, `*` for each folder there.
    pub dirs: &'a [String],
    /// The variable whose absolute value replaces the first folder.
    pub dir_env: Option<&'a str>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    #[serde(default)]
    patterns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    command: Vec<String>,
    /// A JSON pointer to the list of windows. A part that is just `*`
    /// stands for every item of the list there: `/reports/*/limits` joins
    /// the `limits` lists of all reports.
    items: Option<String>,
    name: Option<String>,
    /// 0 to 100.
    remaining_percent: Option<String>,
    /// 0 to 1: the other way to give what is left.
    remaining_fraction: Option<String>,
    resets_at: Option<String>,
    /// JSON pointers that name the account of a window. They are read on
    /// the item that the first `*` of `items` picks (one report of
    /// several), or on the whole report when `items` has no `*`.
    #[serde(default)]
    account: Vec<String>,
    without_usage: Option<WithoutUsage>,
}

/// Accounts that a usage report lists apart from the windows, with no
/// numbers: signed in, but their read failed, or the harness turned them
/// off.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct WithoutUsage {
    /// JSON pointers to lists of accounts, from the top of the report.
    lists: Vec<String>,
    /// JSON pointers that name each account in those lists.
    account: Vec<String>,
}

/// The shell that runs a harness's install script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallShell {
    Bash,
    Sh,
}

impl InstallShell {
    /// The program name, looked up on `PATH`.
    pub fn program(self) -> &'static str {
        match self {
            InstallShell::Bash => "bash",
            InstallShell::Sh => "sh",
        }
    }
}

/// `install = { script = "https://…", shell = "sh", args = […] }`, or
/// `install = { manual = "…" }` for a harness the deck cannot install.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Install {
    script: Option<String>,
    shell: Option<InstallShell>,
    #[serde(default)]
    args: Vec<String>,
    manual: Option<String>,
}

/// How a harness is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPlan<'a> {
    /// The deck downloads `url` with curl and runs it as `<shell> <file>
    /// <args…>`, as you, in a visible pane. Never through a shell string.
    Script {
        url: &'a str,
        shell: InstallShell,
        args: &'a [String],
    },
    /// The deck cannot install it; the text says how.
    Manual(&'a str),
}

/// The most arguments an install script takes.
const MAX_INSTALL_ARGS: usize = 32;

/// One harness, as its TOML file describes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    /// The program name looked up on `PATH`.
    pub binary: String,
    version: Vec<String>,
    /// How to install the harness. The deck runs a script install only in
    /// a visible pane, when you ask for it.
    install: Install,
    login: Vec<String>,
    /// Models offered in the launcher.
    #[serde(default)]
    pub models: Vec<String>,
    /// Effort levels the harness takes for `{effort}`.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// Extra environment for the harness's panes.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    run: Run,
    #[serde(default)]
    session: SessionKeys,
    result: Option<ResultSpec>,
    #[serde(default)]
    hooks: Hooks,
    screen: Option<Screen>,
    #[serde(default)]
    limits: Limits,
    usage: Option<Usage>,
    voice: Option<Voice>,
    /// The hook template's text, read by the registry.
    #[serde(skip)]
    hooks_text: Option<String>,
    /// The voice extension's text, read by the registry.
    #[serde(skip)]
    voice_text: Option<String>,
}

impl Manifest {
    /// Parses and checks one manifest. `file` names it in errors.
    pub(crate) fn parse(file: &str, text: &str) -> Result<Manifest, HarnessError> {
        let manifest: Manifest =
            toml::from_str(text).map_err(|e| HarnessError::invalid(file, e.to_string()))?;
        manifest
            .check()
            .map_err(|m| HarnessError::invalid(file, m))?;
        Ok(manifest)
    }

    fn check(&self) -> Result<(), String> {
        let id_err = |e: ids::IdError| e.to_string();
        ids::check_slug("harness id", &self.id, 32).map_err(id_err)?;
        check_text("name", &self.name, 64)?;
        check_binary(&self.binary)?;
        self.install.check()?;
        check_argv("version", &self.version)?;
        check_argv("login", &self.login)?;
        for m in &self.models {
            ids::check_model(m).map_err(id_err)?;
        }
        for e in &self.efforts {
            ids::check_slug("effort", e, 32).map_err(id_err)?;
        }
        for (k, v) in &self.env {
            ids::check_env_name(k).map_err(id_err)?;
            if v.len() > 4096 || v.chars().any(char::is_control) {
                return Err(format!(
                    "env {k}: the value is too long or holds a control character"
                ));
            }
        }

        check_base("run.interactive", &self.run.interactive)?;
        let optional = [
            ("run.resume", &self.run.resume),
            ("run.headless", &self.run.headless),
        ];
        for (kind, t) in optional {
            if let Some(t) = t {
                check_base(kind, t)?;
            }
        }
        let flags = [
            ("run.readonly", &self.run.readonly),
            ("run.auto", &self.run.auto),
            ("run.skip_permissions", &self.run.skip_permissions),
        ];
        for (kind, t) in flags {
            if let Some(t) = t {
                check_flags(kind, t)?;
            }
        }
        let uses_effort = self.templates().any(|t| t.uses(Var::Effort));
        if uses_effort && self.efforts.is_empty() {
            return Err("a template uses {effort} but efforts is empty".into());
        }
        if !uses_effort && !self.efforts.is_empty() {
            return Err("efforts is set but no template uses {effort}".into());
        }

        if let Some(f) = &self.session.from_hook {
            check_field("session.from_hook", f)?;
        }
        if let Some(p) = &self.session.from_stream {
            check_pointer("session.from_stream", p)?;
        }
        if let Some(r) = &self.result {
            for (kind, p) in [
                ("result.final_text", &r.final_text),
                ("result.usage", &r.usage),
            ] {
                if let Some(p) = p {
                    check_pointer(kind, p)?;
                }
            }
            if let Some(line) = &r.line {
                if r.format != StreamFormat::StreamJson {
                    return Err("result.line works only with format = \"stream-json\"".into());
                }
                check_pointer("result.line.pointer", &line.pointer)?;
                check_text("result.line.equals", &line.equals, 200)?;
            }
        }
        if let Some(s) = &self.screen {
            check_rel_path("screen.rules", &s.rules)?;
        }
        for p in &self.limits.patterns {
            check_text("limits.patterns", p, 200)?;
        }
        if let Some(u) = &self.usage {
            check_argv("usage.command", &u.command)?;
            if u.remaining_percent.is_some() && u.remaining_fraction.is_some() {
                return Err("usage: set remaining_percent or remaining_fraction, not both".into());
            }
            let pointers = [
                ("usage.items", &u.items),
                ("usage.name", &u.name),
                ("usage.remaining_percent", &u.remaining_percent),
                ("usage.remaining_fraction", &u.remaining_fraction),
                ("usage.resets_at", &u.resets_at),
            ];
            for (kind, p) in pointers {
                if let Some(p) = p {
                    check_pointer(kind, p)?;
                }
            }
            check_pointers("usage.account", &u.account)?;
            if let Some(w) = &u.without_usage {
                check_pointers("usage.without_usage.lists", &w.lists)?;
                check_pointers("usage.without_usage.account", &w.account)?;
            }
        }
        if let Some(v) = &self.voice {
            check_voice(v)?;
        }
        Ok(())
    }

    fn templates(&self) -> impl Iterator<Item = &Template> {
        let hook_flag = match &self.hooks {
            Hooks::Flag { flag, .. } => Some(flag),
            Hooks::Off | Hooks::Global { .. } => None,
        };
        [
            Some(&self.run.interactive),
            self.run.resume.as_ref(),
            self.run.headless.as_ref(),
            self.run.readonly.as_ref(),
            self.run.auto.as_ref(),
            self.run.skip_permissions.as_ref(),
            hook_flag,
        ]
        .into_iter()
        .flatten()
    }

    /// The hook template file, relative to the manifest's folder.
    pub(crate) fn hooks_file_name(&self) -> Option<&str> {
        match &self.hooks {
            Hooks::Flag { template, .. } | Hooks::Global { template } => Some(template),
            Hooks::Off => None,
        }
    }

    /// The screen rules file, relative to the manifest's folder.
    pub(crate) fn rules_file_name(&self) -> Option<&str> {
        self.screen.as_ref().map(|s| s.rules.as_str())
    }

    /// The voice extension file, relative to the manifest's folder.
    pub(crate) fn voice_file_name(&self) -> Option<&str> {
        self.voice.as_ref().map(|v| v.extension.as_str())
    }

    /// Keeps the voice extension's text; it must not be empty.
    pub(crate) fn set_voice_text(&mut self, file: &str, text: String) -> Result<(), HarnessError> {
        if text.trim().is_empty() {
            return Err(HarnessError::invalid(file, "the voice extension is empty"));
        }
        self.voice_text = Some(text);
        Ok(())
    }

    /// The voice extension and where it is installed, when the harness
    /// has one.
    pub fn voice_install(&self) -> Option<VoiceInstall<'_>> {
        let v = self.voice.as_ref()?;
        Some(VoiceInstall {
            text: self.voice_text.as_deref()?,
            install_as: &v.install_as,
            replaces: &v.replaces,
            dirs: &v.dirs,
            dir_env: v.dir_env.as_deref(),
        })
    }

    /// Checks the hook template and keeps it. It must be JSON once `{deck}`
    /// is filled in.
    pub(crate) fn set_hooks_text(&mut self, file: &str, text: String) -> Result<(), HarnessError> {
        if !text.contains("{deck}") {
            return Err(HarnessError::invalid(
                file,
                "the hook template never uses {deck}",
            ));
        }
        let sample = fill_deck(&text, "/opt/deck dir/it's/deck")
            .map_err(|m| HarnessError::invalid(file, m))?;
        serde_json::from_str::<Value>(&sample).map_err(|e| {
            HarnessError::invalid(file, format!("not JSON once {{deck}} is filled in: {e}"))
        })?;
        self.hooks_text = Some(text);
        Ok(())
    }

    /// The argv for a run: the template for `mode`, then the flags for
    /// `permission`, then the read-only flags when `readonly` is set, then
    /// the hook flag when `vars.hooks_file` is set and hooks use a flag.
    ///
    /// The added flags go in front of a literal `--` in the template, since
    /// everything after `--` is read as plain text (a prompt, say).
    ///
    /// `Auto` uses the `auto` flags, or the `skip_permissions` flags when the
    /// harness has no auto mode.
    pub fn argv(
        &self,
        mode: RunMode,
        permission: PermissionLevel,
        readonly: bool,
        vars: &RunVars<'_>,
    ) -> Result<Vec<String>, HarnessError> {
        let vals = self.values(vars)?;
        let base = match mode {
            RunMode::Interactive => Some(&self.run.interactive),
            RunMode::Resume => self.run.resume.as_ref(),
            RunMode::Headless => self.run.headless.as_ref(),
        };
        let base = base.ok_or_else(|| {
            self.unsupported(match mode {
                RunMode::Interactive => "interactive mode",
                RunMode::Resume => "resume template",
                RunMode::Headless => "headless mode",
            })
        })?;

        let mut extra = Vec::new();
        let permission_flags = match permission {
            PermissionLevel::Normal => None,
            PermissionLevel::Auto => Some(
                self.run
                    .auto
                    .as_ref()
                    .or(self.run.skip_permissions.as_ref())
                    .ok_or_else(|| self.unsupported("auto or skip-permission flags"))?,
            ),
            PermissionLevel::Skip => Some(
                self.run
                    .skip_permissions
                    .as_ref()
                    .ok_or_else(|| self.unsupported("skip-permission flags"))?,
            ),
        };
        if let Some(t) = permission_flags {
            self.expand(t, &vals, &mut extra)?;
        }
        if readonly {
            let t = self
                .run
                .readonly
                .as_ref()
                .ok_or_else(|| self.unsupported("read-only flags"))?;
            self.expand(t, &vals, &mut extra)?;
        }
        if let (Some(_), Hooks::Flag { flag, .. }) = (vars.hooks_file, &self.hooks) {
            self.expand(flag, &vals, &mut extra)?;
        }

        let mut argv = Vec::with_capacity(8 + extra.len());
        match self.expand(base, &vals, &mut argv)? {
            Some(at) => {
                argv.splice(at..at, extra);
            }
            None => argv.extend(extra),
        }
        Ok(argv)
    }

    fn expand(
        &self,
        t: &Template,
        vals: &Values<'_>,
        out: &mut Vec<String>,
    ) -> Result<Option<usize>, HarnessError> {
        t.expand(vals, out).map_err(|var| HarnessError::Missing {
            harness: self.id.clone(),
            name: var.name(),
        })
    }

    fn values<'a>(&self, vars: &RunVars<'a>) -> Result<Values<'a>, HarnessError> {
        let given = [
            (Var::Model, vars.model),
            (Var::Session, vars.session),
            (Var::Prompt, vars.prompt),
            (Var::HooksFile, vars.hooks_file),
            (Var::Effort, vars.effort),
        ];
        let mut vals = Values::default();
        for (var, value) in given {
            let Some(value) = value else { continue };
            self.check_value(var, value)
                .map_err(|reason| HarnessError::BadValue {
                    harness: self.id.clone(),
                    name: var.name(),
                    reason,
                })?;
            vals.set(var, value);
        }
        Ok(vals)
    }

    fn check_value(&self, var: Var, value: &str) -> Result<(), String> {
        // A value that looks like an option could turn into a flag. The
        // prompt is the one exception: it is text, and a template puts it
        // after `--` or as the value of a flag.
        if var != Var::Prompt && value.starts_with('-') {
            return Err(format!("{value:?} starts with '-'"));
        }
        match var {
            Var::Model => ids::check_model(value).map_err(|e| e.to_string()),
            Var::Session => ids::check_session(value).map_err(|e| e.to_string()),
            Var::Prompt => {
                if value.is_empty() {
                    Err("the prompt is empty".into())
                } else if value.len() > MAX_PROMPT {
                    Err(format!("the prompt is longer than {MAX_PROMPT} bytes"))
                } else if value.contains('\0') {
                    Err("the prompt holds a NUL byte".into())
                } else {
                    Ok(())
                }
            }
            Var::HooksFile => {
                let path = Path::new(value);
                if !path.is_absolute() || value.len() > 4096 || value.chars().any(char::is_control)
                {
                    Err(format!("{value:?} is not a plain absolute path"))
                } else {
                    Ok(())
                }
            }
            Var::Effort => {
                if self.efforts.iter().any(|e| e == value) {
                    Ok(())
                } else if self.efforts.is_empty() {
                    Err("this harness has no effort levels".into())
                } else {
                    Err(format!(
                        "{value:?} is not one of: {}",
                        self.efforts.join(", ")
                    ))
                }
            }
        }
    }

    fn unsupported(&self, what: &'static str) -> HarnessError {
        HarnessError::Unsupported {
            harness: self.id.clone(),
            what,
        }
    }

    /// The argv that prints the harness's version.
    pub fn version_argv(&self) -> &[String] {
        &self.version
    }

    /// The argv that starts the harness for a sign-in by hand.
    pub fn login_argv(&self) -> &[String] {
        &self.login
    }

    /// How to install the harness.
    pub fn install_plan(&self) -> InstallPlan<'_> {
        self.install.plan()
    }

    /// The install, as one line for you to read: the classic
    /// `curl -fsSL <url> | sh` for a script, or the manual text.
    pub fn install_shown(&self) -> String {
        match self.install.plan() {
            InstallPlan::Script { url, shell, args } => {
                let mut line = format!("curl -fsSL {url} | {}", shell.program());
                if !args.is_empty() {
                    line.push_str(" -s --");
                    for a in args {
                        line.push(' ');
                        line.push_str(&text::shell_quote(a).unwrap_or_else(|_| a.clone()));
                    }
                }
                line
            }
            InstallPlan::Manual(text) => text.to_owned(),
        }
    }

    /// `Normal` on the laptop. On the VPS, `Auto` when the harness has auto
    /// flags, else `Skip`.
    pub fn default_permission(&self, host: HostKind) -> PermissionLevel {
        match host {
            HostKind::Laptop => PermissionLevel::Normal,
            HostKind::Vps if self.run.auto.is_some() => PermissionLevel::Auto,
            HostKind::Vps => PermissionLevel::Skip,
        }
    }

    pub fn hooks_mode(&self) -> HooksMode {
        match self.hooks {
            Hooks::Off => HooksMode::Off,
            Hooks::Flag { .. } => HooksMode::Flag,
            Hooks::Global { .. } => HooksMode::Global,
        }
    }

    pub fn has_hooks(&self) -> bool {
        self.hooks_mode() != HooksMode::Off
    }

    /// The hook config file for this harness with `{deck}` replaced by the
    /// quoted deck path, or None when it has no hooks.
    ///
    /// The harness runs hook commands through a shell, so the path is
    /// shell-quoted, then escaped for the JSON string it sits in.
    pub fn render_hooks(&self, deck_path: &str) -> Option<Result<String, HarnessError>> {
        let text = self.hooks_text.as_deref()?;
        Some(
            fill_deck(text, deck_path).map_err(|reason| HarnessError::BadValue {
                harness: self.id.clone(),
                name: "deck",
                reason,
            }),
        )
    }

    pub fn session_keys(&self) -> &SessionKeys {
        &self.session
    }

    pub fn result(&self) -> Option<&ResultSpec> {
        self.result.as_ref()
    }

    /// Text that marks a usage limit, matched without regard to case.
    pub fn limit_patterns(&self) -> &[String] {
        &self.limits.patterns
    }

    /// The argv that prints the quota report as JSON.
    pub fn usage_argv(&self) -> Option<&[String]> {
        self.usage.as_ref().map(|u| u.command.as_slice())
    }

    /// Reads the output of [`Manifest::usage_argv`]. The text is untrusted:
    /// names are cleaned and cut to length. A reset time is a number of
    /// Unix seconds (above 10^12, milliseconds), a string holding one, or
    /// an RFC 3339 time; anything else is unknown. A list of accounts
    /// without usage that is missing, or an account in it with no name,
    /// is skipped.
    pub fn parse_usage(&self, json: &str) -> Result<UsageRead, HarnessError> {
        let usage = self
            .usage
            .as_ref()
            .ok_or_else(|| self.unsupported("usage command"))?;
        if json.len() > MAX_USAGE_JSON {
            return Err(self.bad_output(format!(
                "the usage report is larger than {MAX_USAGE_JSON} bytes"
            )));
        }
        let doc: Value = serde_json::from_str(json)
            .map_err(|e| self.bad_output(format!("the usage report is not JSON: {e}")))?;
        let items = usage.items.as_deref().unwrap_or("");
        let rows = usage_rows(&doc, items)
            .ok_or_else(|| self.bad_output(format!("the usage report has no list at {items:?}")))?;
        fn at<'v>(row: &'v Value, pointer: Option<&str>) -> Option<&'v Value> {
            row.pointer(pointer?)
        }
        let windows = rows
            .into_iter()
            .map(|(owner, row)| UsageWindow {
                name: at(row, usage.name.as_deref())
                    .and_then(short_text)
                    .unwrap_or_default(),
                account: account_name(owner, &usage.account),
                remaining_percent: at(row, usage.remaining_percent.as_deref())
                    .and_then(percent)
                    .or_else(|| at(row, usage.remaining_fraction.as_deref()).and_then(fraction)),
                resets_at: at(row, usage.resets_at.as_deref()).and_then(unix_seconds),
            })
            .collect();
        let mut accounts_without_usage: Vec<String> = Vec::new();
        if let Some(w) = &usage.without_usage {
            let items = w
                .lists
                .iter()
                .filter_map(|p| doc.pointer(p).and_then(Value::as_array))
                .flatten();
            for name in items.filter_map(|item| account_name(item, &w.account)) {
                if accounts_without_usage.len() == MAX_WITHOUT_USAGE {
                    break;
                }
                if !accounts_without_usage.contains(&name) {
                    accounts_without_usage.push(name);
                }
            }
        }
        Ok(UsageRead {
            windows,
            accounts_without_usage,
        })
    }

    /// Reads the output of a headless run with `[result]` and `[session]
    /// from_stream`. The output is untrusted: the answer is cleaned and cut,
    /// and a session id that is not a plain id is dropped.
    ///
    /// For stream-json, lines that are not JSON (a warning, say) are
    /// skipped; the session id comes from the first line that has its
    /// pointer, and the answer from the last line that `[result] line`
    /// picks. Output with no JSON line at all is an error.
    pub fn parse_result(&self, output: &str) -> Result<RunResult, HarnessError> {
        let spec = self
            .result
            .as_ref()
            .ok_or_else(|| self.unsupported("result format"))?;
        let text_at = spec.final_text.as_deref();
        let session_at = self.session.from_stream.as_deref();
        match spec.format {
            StreamFormat::Json => {
                let doc: Value = serde_json::from_str(output)
                    .map_err(|e| self.bad_output(format!("the result is not JSON: {e}")))?;
                Ok(RunResult {
                    text: text_at.and_then(|p| doc.pointer(p)).and_then(answer_text),
                    session: session_at.and_then(|p| doc.pointer(p)).and_then(session_id),
                })
            }
            StreamFormat::StreamJson => {
                let parse = |line: &str| serde_json::from_str::<Value>(line).ok();
                let mut any_json = false;
                let mut text = None;
                for line in output.lines().rev().filter_map(parse) {
                    any_json = true;
                    let picked = match &spec.line {
                        Some(selector) => selector.matches(&line),
                        None => text_at.is_some_and(|p| line.pointer(p).is_some()),
                    };
                    if picked {
                        text = text_at.and_then(|p| line.pointer(p)).and_then(answer_text);
                        break;
                    }
                }
                // The loop above read every line when it found none.
                if !any_json {
                    return Err(self.bad_output("the output has no JSON lines".into()));
                }
                let session = session_at.and_then(|p| {
                    output
                        .lines()
                        .filter_map(parse)
                        .find_map(|line| line.pointer(p).map(session_id))
                        .flatten()
                });
                Ok(RunResult { text, session })
            }
        }
    }

    fn bad_output(&self, reason: String) -> HarnessError {
        HarnessError::BadOutput {
            harness: self.id.clone(),
            reason,
        }
    }
}

/// The rows of a usage report, each with its owner: the item that the
/// first `*` picked, or the whole report when there is no `*`. `items` is
/// a JSON pointer in which a part that is just `*` stands for every item
/// of the list there. The path up to the first `*` must lead to a list;
/// past it, items that lack the rest of the path, or where it is not a
/// list, are skipped.
fn usage_rows<'v>(doc: &'v Value, items: &str) -> Option<Vec<(&'v Value, &'v Value)>> {
    let mut values = vec![(doc, doc)];
    let mut first = true;
    let mut path = String::new();
    for part in items.split('/').skip(1) {
        if part == "*" {
            values = list_items(&values, &path, first, first)?;
            path.clear();
            first = false;
        } else {
            path.push('/');
            path.push_str(part);
        }
    }
    list_items(&values, &path, first, false)
}

/// The items of the list at `path` in each value, in order, with their
/// owners. `strict`: every value must have a list there. `own`: each item
/// becomes its own owner.
fn list_items<'v>(
    values: &[(&'v Value, &'v Value)],
    path: &str,
    strict: bool,
    own: bool,
) -> Option<Vec<(&'v Value, &'v Value)>> {
    let mut out = Vec::new();
    for &(owner, v) in values {
        match v.pointer(path).and_then(Value::as_array) {
            Some(list) => out.extend(
                list.iter()
                    .map(|item| (if own { item } else { owner }, item)),
            ),
            None if strict => return None,
            None => {}
        }
    }
    Some(out)
}

/// The parts of `item` at `pointers` that are found, joined with ` · `,
/// as clean display text.
fn account_name(item: &Value, pointers: &[String]) -> Option<String> {
    let mut name = String::new();
    for part in pointers
        .iter()
        .filter_map(|p| item.pointer(p))
        .filter_map(short_text)
    {
        if !name.is_empty() {
            name.push_str(" · ");
        }
        name.push_str(&part);
    }
    let name = text::clean_line(&name, MAX_ACCOUNT);
    (!name.is_empty()).then_some(name)
}

/// A string or a number from untrusted JSON, as clean display text.
fn short_text(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => text::clean_line(s, MAX_TITLE),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

/// A number, or a string like `"42"` or `"42%"`, held to 0..=100.
fn percent(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().trim_end_matches('%').trim_end().parse().ok()?,
        _ => return None,
    };
    n.is_finite().then(|| n.clamp(0.0, 100.0))
}

/// A share from 0 to 1 (a number or a string holding one), as a percent.
fn fraction(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    n.is_finite().then(|| n.clamp(0.0, 1.0) * 100.0)
}

/// A time as Unix seconds: a number (milliseconds above 10^12), a string
/// holding one, or an RFC 3339 time with an offset.
fn unix_seconds(v: &Value) -> Option<i64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let s = s.trim();
            match s.parse::<f64>() {
                Ok(n) => n,
                Err(_) => {
                    let t = s.parse::<jiff::Timestamp>().ok()?.as_second();
                    return (t > 0).then_some(t);
                }
            }
        }
        _ => return None,
    };
    let secs = if n > 1e12 { n / 1000.0 } else { n };
    (secs.is_finite() && secs > 0.0 && secs < MAX_UNIX).then_some(secs as i64)
}

/// The answer of a run: a string, or the joined `text` of the parts of
/// type `"text"` in a list. Cleaned and cut; None when empty.
fn answer_text(v: &Value) -> Option<String> {
    let joined: String;
    let raw = match v {
        Value::String(s) => s.as_str(),
        Value::Array(parts) => {
            joined = parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            &joined
        }
        _ => return None,
    };
    let s = text::clean_paste(raw.trim(), MAX_RESULT);
    (!s.is_empty()).then_some(s)
}

fn session_id(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| ids::check_session(s).is_ok())
        .map(str::to_owned)
}

fn fill_deck(text: &str, deck_path: &str) -> Result<String, String> {
    if deck_path.is_empty() {
        return Err("the deck path is empty".into());
    }
    let quoted = text::shell_quote(deck_path).map_err(|e| e.to_string())?;
    // A JSON string literal; its inside goes into the template's string.
    let json = serde_json::to_string(&quoted).map_err(|e| e.to_string())?;
    Ok(text.replace("{deck}", &json[1..json.len() - 1]))
}

fn check_text(kind: &str, s: &str, max: usize) -> Result<(), String> {
    if s.trim().is_empty() || s.chars().count() > max || s.chars().any(char::is_control) {
        return Err(format!(
            "{kind}: want 1 to {max} characters with no control characters"
        ));
    }
    Ok(())
}

fn check_binary(s: &str) -> Result<(), String> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!("binary {s:?}: want a plain program name"))
    }
}

fn check_argv(kind: &str, argv: &[String]) -> Result<(), String> {
    let Some(first) = argv.first() else {
        return Err(format!("{kind} is empty"));
    };
    if first.starts_with('-') {
        return Err(format!("{kind}: the program {first:?} starts with '-'"));
    }
    for a in argv {
        if a.is_empty() || a.len() > 4096 || a.chars().any(char::is_control) {
            return Err(format!("{kind}: bad argument {a:?}"));
        }
    }
    Ok(())
}

fn check_base(kind: &str, t: &Template) -> Result<(), String> {
    match t.program() {
        Some(p) if !p.starts_with('-') => Ok(()),
        _ => Err(format!("{kind} must start with a plain program name")),
    }
}

fn check_flags(kind: &str, t: &Template) -> Result<(), String> {
    if t.is_empty() {
        return Err(format!("{kind} is empty"));
    }
    if t.has_end_of_options() {
        return Err(format!("{kind} cannot hold \"--\""));
    }
    Ok(())
}

/// The most agent folders `[voice] dirs` may name.
const MAX_VOICE_DIRS: usize = 8;
/// The most former names `[voice] replaces` may list.
const MAX_VOICE_REPLACES: usize = 8;

/// Where a voice extension goes in an agent folder: plain relative parts,
/// none hidden, ending in `.ts` or `.js`.
fn check_voice_file(kind: &str, p: &str) -> Result<(), String> {
    check_rel_path(kind, p)?;
    let script = [".ts", ".js"].iter().any(|e| p.ends_with(e));
    let hidden = Path::new(p)
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
    if !script || hidden {
        return Err(format!(
            "{kind} {p:?}: want a .ts or .js file that is not hidden"
        ));
    }
    Ok(())
}

fn check_voice(v: &Voice) -> Result<(), String> {
    let name_ok = !v.extension.contains('/') && !v.extension.starts_with('.');
    if !name_ok {
        return Err(format!(
            "voice.extension {:?}: want a file name next to the manifest",
            v.extension
        ));
    }
    check_rel_path("voice.extension", &v.extension)?;
    check_voice_file("voice.install_as", &v.install_as)?;
    if v.replaces.len() > MAX_VOICE_REPLACES {
        return Err(format!(
            "voice.replaces: want at most {MAX_VOICE_REPLACES} names"
        ));
    }
    for old in &v.replaces {
        check_voice_file("voice.replaces", old)?;
        if *old == v.install_as {
            return Err(format!(
                "voice.replaces {old:?}: this is the name the file has now"
            ));
        }
    }
    if v.dirs.is_empty() || v.dirs.len() > MAX_VOICE_DIRS {
        return Err(format!("voice.dirs: want 1 to {MAX_VOICE_DIRS} folders"));
    }
    for d in &v.dirs {
        let bad = || format!("voice.dirs {d:?}: want ~/ and plain parts, one of them may be *");
        let rest = d.strip_prefix("~/").ok_or_else(bad)?;
        let stars = rest.split('/').filter(|p| p.contains('*')).count();
        let whole = rest.split('/').all(|p| p == "*" || !p.contains('*'));
        let plain = rest.replace('*', "x");
        if stars > 1 || !whole || check_rel_path("voice.dirs", &plain).is_err() {
            return Err(bad());
        }
    }
    if let Some(name) = &v.dir_env {
        let ok = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && !name.starts_with(|c: char| c.is_ascii_digit());
        if !ok {
            return Err(format!("voice.dir_env {name:?}: want an env variable name"));
        }
    }
    Ok(())
}

/// A file next to the manifest: plain relative parts only.
fn check_rel_path(kind: &str, p: &str) -> Result<(), String> {
    let ok = !p.is_empty()
        && p.len() <= 200
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
    if ok {
        Ok(())
    } else {
        Err(format!("{kind} {p:?}: want a plain relative path"))
    }
}

fn check_field(kind: &str, f: &str) -> Result<(), String> {
    let ok = !f.is_empty()
        && f.len() <= 64
        && f.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!("{kind} {f:?}: want a field name"))
    }
}

/// A short list of JSON pointers, each checked.
fn check_pointers(kind: &str, list: &[String]) -> Result<(), String> {
    if list.len() > MAX_USAGE_POINTERS {
        return Err(format!(
            "{kind}: at most {MAX_USAGE_POINTERS} pointers, not {}",
            list.len()
        ));
    }
    list.iter().try_for_each(|p| check_pointer(kind, p))
}

/// A JSON pointer (RFC 6901): empty, or parts that each start with `/`.
fn check_pointer(kind: &str, p: &str) -> Result<(), String> {
    let ok =
        (p.is_empty() || p.starts_with('/')) && p.len() <= 200 && !p.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(format!("{kind} {p:?}: want a JSON pointer like \"/a/b\""))
    }
}

impl Install {
    /// Exactly one of `script` (with `shell`, and `args` if any) or `manual`.
    /// No argument may be `--`, which separates the steps of an install
    /// pane.
    fn check(&self) -> Result<(), String> {
        match (&self.script, &self.manual) {
            (Some(url), None) => {
                check_script_url(url)?;
                if self.shell.is_none() {
                    return Err("install: a script needs shell = \"bash\" or \"sh\"".into());
                }
                if self.args.len() > MAX_INSTALL_ARGS {
                    return Err(format!("install: at most {MAX_INSTALL_ARGS} arguments"));
                }
                for a in &self.args {
                    if a.is_empty()
                        || a == "--"
                        || a.len() > 1024
                        || a.chars().any(char::is_control)
                    {
                        return Err(format!("install: bad argument {a:?}"));
                    }
                }
                Ok(())
            }
            (None, Some(text)) => {
                if self.shell.is_some() || !self.args.is_empty() {
                    return Err("install: shell and args go with a script, not with manual".into());
                }
                check_text("install.manual", text, 1000)
            }
            _ => Err("install: set either script (with shell) or manual".into()),
        }
    }

    fn plan(&self) -> InstallPlan<'_> {
        match (&self.script, self.shell) {
            (Some(url), Some(shell)) => InstallPlan::Script {
                url,
                shell,
                args: &self.args,
            },
            _ => InstallPlan::Manual(self.manual.as_deref().unwrap_or_default()),
        }
    }
}

/// An `https://` URL with a host, no spaces and no control characters.
fn check_script_url(url: &str) -> Result<(), String> {
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .unwrap_or_default();
    let ok = !host.is_empty()
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "install.script {:?}: want an https:// URL",
            text::clean_line(url, 80)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = r#"
id = "demo"
name = "Demo"
binary = "demo"
version = ["demo", "--version"]
install = { script = "https://example.com/install.sh", shell = "sh" }
login = ["demo", "login"]
models = ["fast", "slow"]
"#;

    /// A manifest with the given body after the head.
    fn demo(body: &str) -> Manifest {
        Manifest::parse("demo.toml", &format!("{HEAD}{body}")).unwrap()
    }

    fn full() -> Manifest {
        demo(
            r#"
efforts = ["low", "high"]

[run]
interactive = ["demo", ["--model", "{model}"], ["--effort", "{effort}"]]
resume = ["demo", "--resume", "{session}"]
headless = ["demo", "-p", [["--model", "{model}:{effort}"], ["--model", "{model}"]], "--", "{prompt}"]
readonly = ["--plan"]
auto = ["--auto"]
skip_permissions = ["--yolo"]

[hooks]
mode = "flag"
flag = ["--settings", "{hooks_file}"]
template = "demo-hooks.json"
"#,
        )
    }

    fn minimal() -> Manifest {
        demo("[run]\ninteractive = [\"demo\"]\n")
    }

    fn vars<'a>() -> RunVars<'a> {
        RunVars::default()
    }

    const N: PermissionLevel = PermissionLevel::Normal;

    #[test]
    fn optional_groups_drop_when_no_value_is_set() {
        let m = full();
        assert_eq!(
            m.argv(RunMode::Interactive, N, false, &vars()).unwrap(),
            ["demo"]
        );
        let v = RunVars {
            model: Some("fast"),
            effort: Some("high"),
            ..vars()
        };
        assert_eq!(
            m.argv(RunMode::Interactive, N, false, &v).unwrap(),
            ["demo", "--model", "fast", "--effort", "high"]
        );
    }

    #[test]
    fn model_takes_the_effort_as_a_suffix_when_there_is_one() {
        let m = full();
        let v = RunVars {
            model: Some("fast"),
            effort: Some("low"),
            prompt: Some("go"),
            ..vars()
        };
        assert_eq!(
            m.argv(RunMode::Headless, N, false, &v).unwrap(),
            ["demo", "-p", "--model", "fast:low", "--", "go"]
        );
        let v = RunVars {
            model: Some("fast"),
            prompt: Some("go"),
            ..vars()
        };
        assert_eq!(
            m.argv(RunMode::Headless, N, false, &v).unwrap(),
            ["demo", "-p", "--model", "fast", "--", "go"]
        );
    }

    #[test]
    fn effort_must_be_listed() {
        let m = full();
        let v = RunVars {
            effort: Some("max"),
            ..vars()
        };
        let err = m.argv(RunMode::Interactive, N, false, &v).unwrap_err();
        assert!(
            matches!(err, HarnessError::BadValue { name: "effort", .. }),
            "{err}"
        );
        let err = minimal()
            .argv(
                RunMode::Interactive,
                N,
                false,
                &RunVars {
                    effort: Some("low"),
                    ..vars()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("no effort levels"), "{err}");
    }

    #[test]
    fn efforts_and_the_effort_placeholder_go_together() {
        let err = Manifest::parse(
            "demo.toml",
            &format!("{HEAD}efforts = [\"low\"]\n[run]\ninteractive = [\"demo\"]\n"),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("no template uses {effort}"),
            "{err}"
        );
        let err = Manifest::parse(
            "demo.toml",
            &format!("{HEAD}[run]\ninteractive = [\"demo\", [\"--effort\", \"{{effort}}\"]]\n"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("efforts is empty"), "{err}");
    }

    #[test]
    fn a_missing_required_value_is_an_error() {
        let err = full().argv(RunMode::Resume, N, false, &vars()).unwrap_err();
        assert!(
            matches!(
                err,
                HarnessError::Missing {
                    name: "session",
                    ..
                }
            ),
            "{err}"
        );
        let err = full()
            .argv(RunMode::Headless, N, false, &vars())
            .unwrap_err();
        assert!(
            matches!(err, HarnessError::Missing { name: "prompt", .. }),
            "{err}"
        );
    }

    #[test]
    fn option_like_values_are_refused() {
        let m = full();
        let cases = [
            (
                "model",
                RunVars {
                    model: Some("--dangerously-skip-permissions"),
                    ..vars()
                },
            ),
            (
                "session",
                RunVars {
                    session: Some("-rf"),
                    ..vars()
                },
            ),
            (
                "hooks_file",
                RunVars {
                    hooks_file: Some("-x"),
                    ..vars()
                },
            ),
            (
                "effort",
                RunVars {
                    effort: Some("-high"),
                    ..vars()
                },
            ),
        ];
        for (name, v) in cases {
            let err = m.argv(RunMode::Resume, N, false, &v).unwrap_err();
            match err {
                HarnessError::BadValue { name: got, .. } => assert_eq!(got, name),
                other => panic!("{name}: {other}"),
            }
        }
        let err = m
            .argv(
                RunMode::Interactive,
                N,
                false,
                &RunVars {
                    hooks_file: Some("rel/hooks.json"),
                    ..vars()
                },
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                HarnessError::BadValue {
                    name: "hooks_file",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn the_prompt_stays_one_element() {
        let prompt = "--yolo  fix the bug; then run `rm -rf build` and \"quote\"\nline two";
        let v = RunVars {
            prompt: Some(prompt),
            ..vars()
        };
        let argv = full().argv(RunMode::Headless, N, false, &v).unwrap();
        assert_eq!(argv, ["demo", "-p", "--", prompt]);
        let err = full()
            .argv(
                RunMode::Headless,
                N,
                false,
                &RunVars {
                    prompt: Some("a\0b"),
                    ..vars()
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, HarnessError::BadValue { name: "prompt", .. }),
            "{err}"
        );
    }

    #[test]
    fn added_flags_go_before_the_end_of_options() {
        let v = RunVars {
            prompt: Some("go"),
            hooks_file: Some("/run/deck/p3/hooks.json"),
            ..vars()
        };
        let argv = full()
            .argv(RunMode::Headless, PermissionLevel::Skip, true, &v)
            .unwrap();
        assert_eq!(
            argv,
            [
                "demo",
                "-p",
                "--yolo",
                "--plan",
                "--settings",
                "/run/deck/p3/hooks.json",
                "--",
                "go"
            ]
        );
        // Without a `--` they go at the end.
        let argv = full()
            .argv(RunMode::Interactive, PermissionLevel::Auto, false, &v)
            .unwrap();
        assert_eq!(
            argv,
            ["demo", "--auto", "--settings", "/run/deck/p3/hooks.json"]
        );
    }

    #[test]
    fn auto_falls_back_to_skip_permissions() {
        let m = demo("[run]\ninteractive = [\"demo\"]\nskip_permissions = [\"--yolo\"]\n");
        assert_eq!(
            m.argv(RunMode::Interactive, PermissionLevel::Auto, false, &vars())
                .unwrap(),
            ["demo", "--yolo"]
        );
        assert_eq!(m.default_permission(HostKind::Vps), PermissionLevel::Skip);
        assert_eq!(
            m.default_permission(HostKind::Laptop),
            PermissionLevel::Normal
        );
        assert_eq!(
            full().default_permission(HostKind::Vps),
            PermissionLevel::Auto
        );

        for level in [PermissionLevel::Auto, PermissionLevel::Skip] {
            let err = minimal()
                .argv(RunMode::Interactive, level, false, &vars())
                .unwrap_err();
            assert!(matches!(err, HarnessError::Unsupported { .. }), "{err}");
        }
    }

    #[test]
    fn readonly_needs_flags() {
        let err = minimal()
            .argv(RunMode::Interactive, N, true, &vars())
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
        let err = minimal()
            .argv(RunMode::Resume, N, false, &vars())
            .unwrap_err();
        assert!(
            matches!(
                err,
                HarnessError::Unsupported {
                    what: "resume template",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn the_hook_flag_is_added_only_in_flag_mode() {
        let global = demo(
            "[run]\ninteractive = [\"demo\"]\n[hooks]\nmode = \"global\"\ntemplate = \"hooks.json\"\n",
        );
        let v = RunVars {
            hooks_file: Some("/tmp/h.json"),
            ..vars()
        };
        assert_eq!(
            global.argv(RunMode::Interactive, N, false, &v).unwrap(),
            ["demo"]
        );
        assert!(global.has_hooks());
        assert!(!minimal().has_hooks());
    }

    const VOICE: &str = r#"
[run]
interactive = ["demo"]

[voice]
extension = "demo-voice.ts"
install_as = "extensions/cyberspace-voice.ts"
replaces = ["extensions/older-voice.ts"]
dirs = ["~/.demo/agent", "~/.demo/profiles/*/agent"]
dir_env = "DEMO_AGENT_DIR"
"#;

    #[test]
    fn a_voice_section_says_where_the_extension_goes_and_adds_no_flag() {
        let mut m = demo(VOICE);
        assert_eq!(m.voice_file_name(), Some("demo-voice.ts"));
        assert!(m.voice_install().is_none(), "no text read yet");
        m.set_voice_text("demo-voice.ts", "// voice\n".into())
            .unwrap();
        let v = m.voice_install().unwrap();
        assert_eq!(v.install_as, "extensions/cyberspace-voice.ts");
        assert_eq!(v.replaces, ["extensions/older-voice.ts"]);
        assert_eq!(v.dirs, ["~/.demo/agent", "~/.demo/profiles/*/agent"]);
        assert_eq!(v.dir_env, Some("DEMO_AGENT_DIR"));
        assert_eq!(
            m.argv(RunMode::Interactive, N, false, &vars()).unwrap(),
            ["demo"],
            "the harness finds the extension in its own folder"
        );
        assert!(minimal().voice_install().is_none());
    }

    #[test]
    fn bad_voice_sections_are_refused() {
        let ok_dirs = "dirs = [\"~/.demo/agent\"]\n";
        for (voice, want) in [
            (
                format!("extension = \"../x.ts\"\ninstall_as = \"x.ts\"\n{ok_dirs}"),
                "file name",
            ),
            (
                format!("extension = \"sub/x.ts\"\ninstall_as = \"x.ts\"\n{ok_dirs}"),
                "file name",
            ),
            (
                format!("extension = \"x y.ts\"\ninstall_as = \"x.ts\"\n{ok_dirs}"),
                "plain relative path",
            ),
            (
                format!("extension = \"x.ts\"\ninstall_as = \"../x.ts\"\n{ok_dirs}"),
                "install_as",
            ),
            (
                format!("extension = \"x.ts\"\ninstall_as = \"/etc/x.ts\"\n{ok_dirs}"),
                "install_as",
            ),
            (
                format!("extension = \"x.ts\"\ninstall_as = \"authorized_keys\"\n{ok_dirs}"),
                ".ts or .js",
            ),
            (
                format!("extension = \"x.ts\"\ninstall_as = \".x.ts\"\n{ok_dirs}"),
                ".ts or .js",
            ),
            (
                "extension = \"x.ts\"\ninstall_as = \"x.ts\"\ndirs = []\n".to_owned(),
                "1 to 8",
            ),
            (
                format!(
                    "extension = \"x.ts\"\ninstall_as = \"x.ts\"\nreplaces = [\"../y.ts\"]\n{ok_dirs}"
                ),
                "voice.replaces",
            ),
            (
                format!(
                    "extension = \"x.ts\"\ninstall_as = \"x.ts\"\nreplaces = [\"config.yml\"]\n{ok_dirs}"
                ),
                ".ts or .js",
            ),
            (
                format!(
                    "extension = \"x.ts\"\ninstall_as = \"x.ts\"\nreplaces = [\"x.ts\"]\n{ok_dirs}"
                ),
                "the name the file has now",
            ),
            (
                "extension = \"x.ts\"\ninstall_as = \"x.ts\"\ndirs = [\"/etc\"]\n".to_owned(),
                "voice.dirs",
            ),
            (
                "extension = \"x.ts\"\ninstall_as = \"x.ts\"\ndirs = [\"~/../x\"]\n".to_owned(),
                "voice.dirs",
            ),
            (
                "extension = \"x.ts\"\ninstall_as = \"x.ts\"\ndirs = [\"~/*/*\"]\n".to_owned(),
                "voice.dirs",
            ),
            (
                "extension = \"x.ts\"\ninstall_as = \"x.ts\"\ndirs = [\"~/a*\"]\n".to_owned(),
                "voice.dirs",
            ),
            (
                format!(
                    "extension = \"x.ts\"\ninstall_as = \"x.ts\"\n{ok_dirs}dir_env = \"a b\"\n"
                ),
                "dir_env",
            ),
            (
                format!("extension = \"x.ts\"\ninstall_as = \"x.ts\"\n{ok_dirs}flag = [\"--x\"]\n"),
                "unknown field",
            ),
        ] {
            let text = format!("{HEAD}[run]\ninteractive = [\"demo\"]\n[voice]\n{voice}");
            let err = Manifest::parse("v.toml", &text).unwrap_err().to_string();
            assert!(err.contains(want), "{voice}: {err}");
        }
        let text = format!("{HEAD}[run]\ninteractive = [\"demo\", \"{{voice_extension}}\"]\n");
        let err = Manifest::parse("v.toml", &text).unwrap_err().to_string();
        assert!(err.contains("unknown placeholder"), "{err}");
    }

    #[test]
    fn unknown_keys_name_the_file() {
        for body in [
            "colour = \"red\"\n[run]\ninteractive = [\"demo\"]\n",
            "[run]\ninteractive = [\"demo\"]\nheadles = [\"demo\"]\n",
            "[run]\ninteractive = [\"demo\"]\n[hooks]\nmode = \"none\"\nflags = []\n",
        ] {
            let err = Manifest::parse("my-harness.toml", &format!("{HEAD}{body}")).unwrap_err();
            let text = err.to_string();
            assert!(text.starts_with("my-harness.toml: "), "{text}");
            assert!(text.contains("unknown field"), "{text}");
        }
    }

    #[test]
    fn bad_manifests_are_refused() {
        for (body, why) in [
            (
                "[run]\ninteractive = [\"demo\", \"{prompts}\"]\n",
                "unknown placeholder {prompts}",
            ),
            (
                "[run]\ninteractive = [[\"--model\", \"{model}\"]]\n",
                "plain program name",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\nauto = [\"--a\", \"--\"]\n",
                "cannot hold",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\nreadonly = []\n",
                "run.readonly is empty",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[hooks]\nmode = \"flag\"\nflag = [\"--x\"]\ntemplate = \"h.json\"\n",
                "{hooks_file}",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[hooks]\nmode = \"flag\"\ntemplate = \"h.json\"\n",
                "needs flag",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[screen]\nrules = \"../x.toml\"\n",
                "plain relative path",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[session]\nfrom_stream = \"session_id\"\n",
                "JSON pointer",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[result]\nformat = \"json\"\nline = { pointer = \"/type\", equals = \"result\" }\n",
                "only with format = \"stream-json\"",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[result]\nformat = \"stream-json\"\nline = { pointer = \"type\", equals = \"result\" }\n",
                "result.line.pointer",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[usage]\ncommand = [\"demo\"]\nremaining_percent = \"/p\"\nremaining_fraction = \"/f\"\n",
                "not both",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[usage]\ncommand = [\"demo\"]\naccount = [\"provider\"]\n",
                "usage.account",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[usage]\ncommand = [\"demo\"]\naccount = [\"/a\", \"/b\", \"/c\", \"/d\", \"/e\"]\n",
                "at most 4 pointers",
            ),
            (
                "[run]\ninteractive = [\"demo\"]\n[usage]\ncommand = [\"demo\"]\n[usage.without_usage]\nlists = [\"accounts\"]\naccount = [\"/email\"]\n",
                "usage.without_usage.lists",
            ),
            (
                "env = { DECK_PANE = \"p1\" }\n[run]\ninteractive = [\"demo\"]\n",
                "env name",
            ),
        ] {
            let err = Manifest::parse("demo.toml", &format!("{HEAD}{body}")).unwrap_err();
            assert!(err.to_string().contains(why), "{body}: {err}");
        }
    }

    #[test]
    fn installs_are_an_https_script_or_manual_text() {
        let line = "install = { script = \"https://example.com/install.sh\", shell = \"sh\" }";
        assert!(HEAD.contains(line));
        let with = |install: &str| {
            Manifest::parse(
                "demo.toml",
                &format!(
                    "{}[run]\ninteractive = [\"demo\"]\n",
                    HEAD.replace(line, install)
                ),
            )
        };
        let m = minimal();
        assert_eq!(
            m.install_plan(),
            InstallPlan::Script {
                url: "https://example.com/install.sh",
                shell: InstallShell::Sh,
                args: &[],
            }
        );
        assert_eq!(
            m.install_shown(),
            "curl -fsSL https://example.com/install.sh | sh"
        );
        let m = with(
            "install = { script = \"https://x.dev/i.sh\", shell = \"bash\", args = [\"-y\", \"a b\"] }",
        )
        .unwrap();
        assert_eq!(
            m.install_shown(),
            "curl -fsSL https://x.dev/i.sh | bash -s -- -y 'a b'"
        );
        let m = with("install = { manual = \"brew install demo\" }").unwrap();
        assert_eq!(m.install_plan(), InstallPlan::Manual("brew install demo"));
        assert_eq!(m.install_shown(), "brew install demo");

        for (install, why) in [
            ("install = \"curl x | sh\"", "invalid type"),
            (
                "install = { script = \"http://x.dev/i.sh\", shell = \"sh\" }",
                "https:// URL",
            ),
            (
                "install = { script = \"https:///i.sh\", shell = \"sh\" }",
                "https:// URL",
            ),
            (
                "install = { script = \"https://x.dev/a b\", shell = \"sh\" }",
                "https:// URL",
            ),
            (
                "install = { script = \"https://x.dev/i.sh\" }",
                "needs shell",
            ),
            (
                "install = { script = \"https://x.dev/i.sh\", shell = \"zsh\" }",
                "unknown variant",
            ),
            (
                "install = { script = \"https://x.dev/i.sh\", shell = \"sh\", args = [\"--\"] }",
                "bad argument",
            ),
            (
                "install = { manual = \"x\", shell = \"sh\" }",
                "not with manual",
            ),
            (
                "install = { manual = \"x\", script = \"https://x.dev/i.sh\", shell = \"sh\" }",
                "either script",
            ),
            ("install = {}", "either script"),
        ] {
            let err = with(install).unwrap_err().to_string();
            assert!(err.contains(why), "{install}: {err}");
        }
    }

    #[test]
    fn usage_reports_are_read_with_the_manifest_pointers() {
        let m = demo(
            r#"
[run]
interactive = ["demo"]

[usage]
command = ["demo", "usage", "--json"]
items = "/quotas"
name = "/group"
remaining_percent = "/left/percent"
resets_at = "/resets_at"
"#,
        );
        assert_eq!(m.usage_argv().unwrap(), ["demo", "usage", "--json"]);
        let report = r#"{
          "quotas": [
            {"group": "Gemini Pro \u001b[31m(weekly)", "left": {"percent": 62.5}, "resets_at": "2026-12-14T00:00:00Z"},
            {"group": "Claude and GPT", "left": {"percent": "7%"}, "resets_at": 1765670400},
            {"group": "Flash", "left": {"percent": 140}, "resets_at": "2026-12-14T09:00:00+01:00"},
            {"group": "Lite", "left": {"percent": 3}, "resets_at": 1797152400000},
            {"group": "Odd", "left": {"percent": 3}, "resets_at": "next week"},
            {"left": {}}
          ]
        }"#;
        let read = m.parse_usage(report).unwrap();
        assert!(read.accounts_without_usage.is_empty());
        let window = |name: &str, remaining_percent, resets_at| UsageWindow {
            name: name.into(),
            account: None,
            remaining_percent,
            resets_at,
        };
        assert_eq!(
            read.windows,
            [
                window("Gemini Pro [31m(weekly)", Some(62.5), Some(1_797_206_400)),
                window("Claude and GPT", Some(7.0), Some(1_765_670_400)),
                window("Flash", Some(100.0), Some(1_797_235_200)),
                // Milliseconds become seconds.
                window("Lite", Some(3.0), Some(1_797_152_400)),
                window("Odd", Some(3.0), None),
                window("", None, None),
            ]
        );
        let err = m.parse_usage(r#"{"quotas": {}}"#).unwrap_err();
        assert!(err.to_string().contains("no list at \"/quotas\""), "{err}");
        assert!(matches!(
            minimal().parse_usage("[]"),
            Err(HarnessError::Unsupported { .. })
        ));
    }

    fn usage_demo(fields: &str) -> Manifest {
        demo(&format!(
            "[run]\ninteractive = [\"demo\"]\n[usage]\ncommand = [\"demo\", \"usage\"]\n{fields}"
        ))
    }

    #[test]
    fn wildcard_items_join_the_lists_of_every_report() {
        let m = usage_demo(
            "items = \"/reports/*/limits\"\nname = \"/label\"\nremaining_fraction = \"/amount/remainingFraction\"\nresets_at = \"/window/resetsAt\"\n",
        );
        let report = r#"{"reports": [
            {"provider": "a", "limits": [
                {"label": "A 5 Hour", "window": {"resetsAt": 1797152400000}, "amount": {"remainingFraction": 0.25}},
                {"label": "A 7 Day", "window": {"resetsAt": 1797500000000}, "amount": {"remainingFraction": "0.5"}}
            ]},
            {"provider": "broken", "error": "not signed in"},
            {"provider": "odd", "limits": {"label": "not a list"}},
            {"provider": "b", "limits": [
                {"label": "B Daily", "amount": {"remainingFraction": 1.5}}
            ]}
        ]}"#;
        let read = m.parse_usage(report).unwrap();
        let got: Vec<(&str, Option<f64>, Option<i64>)> = read
            .windows
            .iter()
            .map(|w| (w.name.as_str(), w.remaining_percent, w.resets_at))
            .collect();
        assert_eq!(
            got,
            [
                ("A 5 Hour", Some(25.0), Some(1_797_152_400)),
                ("A 7 Day", Some(50.0), Some(1_797_500_000)),
                ("B Daily", Some(100.0), None),
            ]
        );
        assert_eq!(
            m.parse_usage(r#"{"reports": []}"#).unwrap(),
            UsageRead::default()
        );
        // The path up to the first `*` must lead to a list.
        for bad in [r#"{"reports": {}}"#, "{}"] {
            let err = m.parse_usage(bad).unwrap_err();
            assert!(err.to_string().contains("no list at"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_wildcard_in_the_middle_of_nested_lists() {
        let m = usage_demo("items = \"/a/*/b/*/rows\"\nname = \"/n\"\n");
        let report = r#"{"a": [
            {"b": [{"rows": [{"n": "one"}]}, {"rows": [{"n": "two"}, {"n": "three"}]}]},
            {"b": [{"no_rows": 1}]},
            {"c": 1}
        ]}"#;
        let names: Vec<String> = m
            .parse_usage(report)
            .unwrap()
            .windows
            .into_iter()
            .map(|w| w.name)
            .collect();
        assert_eq!(names, ["one", "two", "three"]);
    }

    #[test]
    fn each_window_names_the_account_of_its_report() {
        let m = usage_demo(
            "items = \"/a/*/b/*/rows\"\nname = \"/n\"\naccount = [\"/provider\", \"/meta/email\", \"/missing\"]\n",
        );
        // The account comes from the item of the first `*`, not the second.
        let report = r#"{"a": [
            {"provider": "anthropic", "meta": {"email": "one@example.com"}, "b": [
                {"provider": "inner", "rows": [{"n": "5 Hour"}, {"n": "7 Day"}]}
            ]},
            {"provider": "anthropic", "meta": {"email": "two\u001b[2J@example.com"}, "b": [
                {"rows": [{"n": "7 Day"}]}
            ]},
            {"provider": 7, "b": [{"rows": [{"n": "Daily"}]}]},
            {"meta": {"email": ""}, "b": [{"rows": [{"n": "Nameless"}]}]}
        ]}"#;
        let got: Vec<(String, Option<String>)> = m
            .parse_usage(report)
            .unwrap()
            .windows
            .into_iter()
            .map(|w| (w.name, w.account))
            .collect();
        let row = |name: &str, account: Option<&str>| (name.to_owned(), account.map(String::from));
        assert_eq!(
            got,
            [
                row("5 Hour", Some("anthropic · one@example.com")),
                row("7 Day", Some("anthropic · one@example.com")),
                row("7 Day", Some("anthropic · two[2J@example.com")),
                row("Daily", Some("7")),
                row("Nameless", None),
            ]
        );

        // With no `*` the account is read on the whole report.
        let m = usage_demo("items = \"/quotas\"\nname = \"/n\"\naccount = [\"/user\"]\n");
        let read = m
            .parse_usage(r#"{"user": "me", "quotas": [{"n": "weekly"}]}"#)
            .unwrap();
        assert_eq!(read.windows[0].account.as_deref(), Some("me"));
    }

    #[test]
    fn accounts_without_usage_are_listed_once() {
        let m = usage_demo(
            r#"items = "/reports/*/limits"
name = "/label"
account = ["/provider", "/metadata/email"]
[usage.without_usage]
lists = ["/accountsWithoutUsage", "/disabledCredentials", "/gone"]
account = ["/provider", "/email"]
"#,
        );
        let empty = r#"{"reports": [], "accountsWithoutUsage": [], "disabledCredentials": [], "capacity": {}}"#;
        assert_eq!(m.parse_usage(empty).unwrap(), UsageRead::default());
        let report = r#"{"reports": [],
            "accountsWithoutUsage": [
                {"provider": "anthropic", "type": "oauth", "email": "a@example.com"},
                {"provider": "openai", "type": "api_key"},
                {"type": "oauth"}
            ],
            "disabledCredentials": [
                {"id": 3, "provider": "anthropic", "email": "a@example.com", "cause": "expired"},
                {"id": 4, "provider": "anthropic", "email": "b@example.com", "cause": "expired"}
            ]}"#;
        let read = m.parse_usage(report).unwrap();
        assert!(read.windows.is_empty());
        assert_eq!(
            read.accounts_without_usage,
            [
                "anthropic · a@example.com",
                "openai",
                "anthropic · b@example.com"
            ]
        );
    }

    fn result_demo(format: &str, extra: &str) -> Manifest {
        demo(&format!(
            "[run]\ninteractive = [\"demo\"]\n[session]\nfrom_stream = \"/id\"\n[result]\nformat = \"{format}\"\n{extra}"
        ))
    }

    #[test]
    fn only_the_last_selected_line_holds_the_answer() {
        let m = result_demo(
            "stream-json",
            "line = { pointer = \"/type\", equals = \"turn_end\" }\nfinal_text = \"/message/content\"\n",
        );
        let output = [
            r#"{"type":"session","version":3,"id":"0d8f6a52-1c4e-4f7e-9a51-6d1c2b3a4f5e","cwd":"/w"}"#,
            r#"{"type":"turn_start"}"#,
            r#"{"type":"turn_end","message":{"role":"assistant","id":"msg-1","content":[{"type":"text","text":"I'll read the file."},{"type":"tool_use","name":"read","input":{"path":"a.rs"}}]}}"#,
            "warning: not JSON",
            r#"{"type":"tool_result","id":"t1","content":"fn main() {}"}"#,
            r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"done"},{"type":"text","text":"All "},{"type":"text","text":"tests \u001b[31mpass.\n"}]}}"#,
            r#"{"type":"agent_end","messages":[{"content":[{"type":"text","text":"I'll read the file."}]}]}"#,
            "",
        ]
        .join("\n");
        assert_eq!(
            m.parse_result(&output).unwrap(),
            RunResult {
                text: Some("All tests [31mpass.".into()),
                session: Some("0d8f6a52-1c4e-4f7e-9a51-6d1c2b3a4f5e".into()),
            }
        );

        // The last turn has no text: there is no answer, even though an
        // earlier turn had some.
        let cut = [
            r#"{"type":"session","id":"s-1"}"#,
            r#"{"type":"turn_end","message":{"content":[{"type":"text","text":"Starting."}]}}"#,
            r#"{"type":"turn_end","message":{"content":[{"type":"tool_use","name":"bash"}]}}"#,
        ]
        .join("\n");
        assert_eq!(
            m.parse_result(&cut).unwrap(),
            RunResult {
                text: None,
                session: Some("s-1".into()),
            }
        );

        // The first line with the pointer names the session; a bad id there
        // is dropped, not replaced by a later `/id`.
        let bad_session = [
            r#"{"type":"session","id":"-rf /"}"#,
            r#"{"type":"turn_end","id":"msg-9","message":{"content":"plain text"}}"#,
        ]
        .join("\n");
        assert_eq!(
            m.parse_result(&bad_session).unwrap(),
            RunResult {
                text: Some("plain text".into()),
                session: None,
            }
        );

        let err = m.parse_result("Error: not signed in\n").unwrap_err();
        assert!(err.to_string().contains("no JSON lines"), "{err}");
        assert!(m.parse_result("").is_err());
    }

    #[test]
    fn without_a_selector_the_last_line_with_the_answer_counts() {
        let m = result_demo("stream-json", "final_text = \"/result\"\n");
        let output =
            "{\"id\":\"s1\",\"result\":\"first\"}\n{\"result\":\"second\"}\n{\"type\":\"stats\"}\n";
        assert_eq!(
            m.parse_result(output).unwrap(),
            RunResult {
                text: Some("second".into()),
                session: Some("s1".into()),
            }
        );
    }

    #[test]
    fn plain_json_results_read_the_whole_object() {
        // The shape of `claude -p --output-format json`.
        let m = demo(
            "[run]\ninteractive = [\"demo\"]\n[session]\nfrom_stream = \"/session_id\"\n[result]\nformat = \"json\"\nfinal_text = \"/result\"\n",
        );
        let output = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2310,
            "result":"Fixed the bug in parse_region.\n\nAll tests pass.",
            "session_id":"5f0c2a8e-3b1d-4c6f-8e2a-9d7b1c3e5a40","total_cost_usd":0.0123,
            "usage":{"input_tokens":12,"output_tokens":340}}"#;
        assert_eq!(
            m.parse_result(output).unwrap(),
            RunResult {
                text: Some("Fixed the bug in parse_region.\n\nAll tests pass.".into()),
                session: Some("5f0c2a8e-3b1d-4c6f-8e2a-9d7b1c3e5a40".into()),
            }
        );
        let err = m.parse_result("{\"result\": ").unwrap_err();
        assert!(err.to_string().contains("not JSON"), "{err}");
        // A long answer is cut.
        let long = format!("{{\"result\": \"{}\"}}", "x".repeat(MAX_RESULT + 10));
        let got = m.parse_result(&long).unwrap().text.unwrap();
        assert_eq!(got.len(), MAX_RESULT);
        assert!(matches!(
            minimal().parse_result("{}"),
            Err(HarnessError::Unsupported { .. })
        ));
    }
}
