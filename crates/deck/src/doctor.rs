//! `deck doctor`: checks this host (SPEC 9.7, 9.11, 11.6, 19).
//!
//! Each check has a name, a level (ok, warn, fail), a detail and, when
//! there is one, a fix. `--json` prints them as
//! `{"checks":[{"name":…,"level":…,"detail":…,"fix":…}],"tools":[…]}` for
//! the app, where `tools` is the host's tool list (`deck_proto::ToolInfo`,
//! as deckd's `host_tools` answers); without it, one line each. A failed
//! check makes the exit status 1.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use deck_proto::{ClientKind, ProjectInfo, Request, ToolInfo};
use deck_runtime::{MIN_VERSION, Tmux, parse_version};
use serde::Serialize;

use crate::agents::{self, Harnesses};
use crate::conn::Conn;
use crate::log::{Settings, load_settings};
use crate::loginpath;
use crate::paths::{Paths, tmux_socket};
use crate::tools::{self, ProjectUse};
use crate::work::{self, Work};

/// Disk use at or above this percent of the work root's file system warns.
const DISK_WARN: u64 = 80;
/// An inotify watch limit under this warns: sync of a large repo runs out.
const MIN_WATCHES: u64 = 65_536;
const INOTIFY_FILE: &str = "/proc/sys/fs/inotify/max_user_watches";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct Check {
    name: String,
    level: Level,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct Report {
    checks: Vec<Check>,
    tools: Vec<ToolInfo>,
}

impl Report {
    fn add(&mut self, name: impl Into<String>, level: Level, detail: impl Into<String>) {
        self.checks.push(Check {
            name: name.into(),
            level,
            detail: detail.into(),
            fix: None,
        });
    }

    fn ok(&mut self, name: impl Into<String>, detail: impl Into<String>) {
        self.add(name, Level::Ok, detail);
    }

    fn warn(&mut self, name: impl Into<String>, detail: impl Into<String>) {
        self.add(name, Level::Warn, detail);
    }

    fn fail(&mut self, name: impl Into<String>, detail: impl Into<String>) {
        self.add(name, Level::Fail, detail);
    }

    /// Give the last check a fix.
    fn fix(&mut self, fix: impl Into<String>) {
        if let Some(c) = self.checks.last_mut() {
            c.fix = Some(fix.into());
        }
    }

    fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.level == Level::Fail)
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for c in &self.checks {
            let label = match c.level {
                Level::Ok => "ok",
                Level::Warn => "warn",
                Level::Fail => "FAIL",
            };
            out.push_str(&format!("{label:<6}{}\n", c.detail));
            if let Some(fix) = &c.fix {
                out.push_str(&format!("      fix: {fix}\n"));
            }
        }
        for t in &self.tools {
            let state = match (&t.version, &t.path) {
                _ if !t.found && t.path.is_some() => "too old".to_owned(),
                (Some(v), _) if t.found => v.clone(),
                (None, Some(p)) if t.found => p.clone(),
                _ if t.found => "found".to_owned(),
                _ => "missing".to_owned(),
            };
            out.push_str(&format!("tool  {}: {state}\n", t.id));
            if let Some(how) = t.install.as_ref().filter(|_| !t.found) {
                out.push_str(&format!("      install: {}\n", how.shown));
            }
        }
        out
    }
}

/// Run every check and print them. Fails when a check fails.
pub fn run(json: bool) -> Result<(), String> {
    let paths = Paths::from_env()?;
    let layout = &paths.layout;
    let mut r = Report::default();
    r.ok("host", format!("{} {}", work::os_name(), work::arch_name()));
    check_tmux(&mut r);
    for (path, mode) in [
        (&paths.home, 0o700),
        (&paths.run, 0o700),
        (&paths.sock, 0o600),
        (&paths.db, 0o600),
    ] {
        check_mode(&mut r, path, mode);
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let conn = match Conn::open(&paths.sock, ClientKind::Cli, deadline)
        .and_then(|mut c| c.call(Request::Ping).map(|_| c))
    {
        Ok(c) => {
            r.ok(
                "deckd",
                format!("deckd answers on {}", paths.sock.display()),
            );
            Some(c)
        }
        Err(e) => {
            r.warn("deckd", format!("deckd: {e}"));
            r.fix("deck attach starts it");
            None
        }
    };
    // Asked now: the connection's time runs out during the slower checks.
    let projects = conn.map(|mut c| list_projects(&mut c));

    let settings = match load_settings(&paths.config) {
        Ok(s) => s,
        Err(e) => {
            r.fail("config", e);
            Settings {
                remote: false,
                concurrency: 1,
            }
        }
    };
    let tools_dir = layout.tools();
    let tmp_dir = layout.tmp();
    let path = search_path(&mut r, &tools_dir);
    let harnesses = Harnesses::load(agents::user_dir(), settings.host());
    check_harnesses(&mut r, &harnesses, &path);

    let work = match Work::from_env() {
        Ok(w) => {
            check_disk(&mut r, &w);
            Some(w)
        }
        Err(e) => {
            r.fail("work root", e);
            None
        }
    };
    if cfg!(target_os = "linux") {
        check_inotify(&mut r);
    }

    let host = tools::Host::new(&tools_dir, &tmp_dir, &path);

    let known: Vec<ProjectInfo> = projects.and_then(Result::ok).unwrap_or_default();
    let files: Vec<Option<PathBuf>> = known
        .iter()
        .map(|p| tools::project_files(p, work.as_ref(), settings.remote))
        .collect();
    let uses: Vec<ProjectUse<'_>> = known
        .iter()
        .zip(&files)
        .map(|(p, f)| ProjectUse {
            name: &p.name,
            ecosystems: &p.ecosystems,
            files: f.as_deref(),
        })
        .collect();
    let loaded = harnesses.current();
    r.tools = tools::list(&host, agents::registry(&loaded).ok(), &uses);

    if json {
        let line = serde_json::to_string(&r).map_err(|e| e.to_string())?;
        println!("{line}");
    } else {
        print!("{}", r.text());
    }
    if r.failed() {
        Err("some checks failed".into())
    } else {
        Ok(())
    }
}

fn check_tmux(r: &mut Report) {
    match Tmux::new(&tmux_socket()).and_then(|t| t.version()) {
        Ok(v) => match parse_version(&v) {
            Some(n) if n >= MIN_VERSION => r.ok("tmux", v),
            _ => {
                r.fail(
                    "tmux",
                    format!(
                        "{v}: the deck needs tmux {}.{} or newer",
                        MIN_VERSION.0, MIN_VERSION.1
                    ),
                );
                r.fix(tmux_install());
            }
        },
        Err(e) => {
            r.fail("tmux", e.to_string());
            r.fix(tmux_install());
        }
    }
}

fn tmux_install() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew install tmux"
    } else {
        "sudo apt install tmux"
    }
}

fn check_mode(r: &mut Report, path: &Path, want: u32) {
    let name = format!("mode {}", path.display());
    match path.metadata() {
        Ok(m) => {
            let mode = m.permissions().mode() & 0o777;
            if mode & 0o077 == 0 {
                r.ok(name, format!("{} mode {mode:o}", path.display()));
            } else {
                r.fail(
                    name,
                    format!("{} mode {mode:o}: others can reach it", path.display()),
                );
                r.fix(format!("chmod {want:o} {}", path.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            r.warn(name, format!("{} does not exist yet", path.display()));
        }
        Err(e) => r.fail(name, format!("{}: {e}", path.display())),
    }
}

/// The PATH deckd uses: the runtimes under the root, then the login
/// shell's, then this process's.
fn search_path(r: &mut Report, tools_dir: &Path) -> OsString {
    let base = match loginpath::read() {
        Ok(path) => {
            r.ok("login path", "read the PATH of your login shell");
            path
        }
        Err(e) => {
            r.warn(
                "login path",
                format!("cannot read the PATH of your login shell ({e}); using this PATH"),
            );
            r.fix("make your login shell start without waiting for input");
            std::env::var_os("PATH").unwrap_or_default()
        }
    };
    agents::search_path(&tools::tool_dirs(tools_dir), Some(&base))
}

fn check_harnesses(r: &mut Report, harnesses: &Harnesses, path: &OsStr) {
    match harnesses.binaries() {
        Ok(list) => {
            for (id, binary, version_argv) in list {
                let name = format!("harness {id}");
                match agents::find_program(&binary, path) {
                    Some(found) => {
                        let version = agents::version(&version_argv, path)
                            .unwrap_or_else(|| "version unknown".into());
                        r.ok(
                            name,
                            format!("harness {id}: {} ({version})", found.display()),
                        );
                    }
                    None => r.warn(name, format!("harness {id}: {binary} is not on PATH")),
                }
            }
        }
        Err(e) => r.fail("harnesses", e),
    }
    // Only the command's program is looked up, as deckd does before it
    // runs it: running it would cost time, not quota, but deckd reads
    // usage on its own every 15 minutes.
    if let Ok(list) = harnesses.usage_commands() {
        let found: Vec<String> = list
            .iter()
            .filter(|(_, argv)| {
                argv.first()
                    .is_some_and(|p| agents::find_program(p, path).is_some())
            })
            .map(|(id, argv)| format!("{id} ({})", argv.join(" ")))
            .collect();
        if found.is_empty() {
            r.warn(
                "usage commands",
                "usage commands: none found; before-reset schedules cannot read quotas",
            );
        } else {
            r.ok(
                "usage commands",
                format!("usage commands: {}", found.join(", ")),
            );
        }
    }
}

fn wide(n: impl Into<u64>) -> u64 {
    n.into()
}

/// Disk use of the file system that holds the work root (SPEC 9.7).
fn check_disk(r: &mut Report, work: &Work) {
    // The root may not exist yet: its nearest folder that does tells the
    // same file system.
    let Some(at) = work.root().ancestors().find(|p| p.is_dir()) else {
        r.warn(
            "disk",
            format!("no folder of {} exists", work.root().display()),
        );
        return;
    };
    let (percent, avail) = match disk_use(at) {
        Ok(u) => u,
        Err(e) => {
            r.warn(
                "disk",
                format!("cannot read the disk use of {}: {e}", at.display()),
            );
            return;
        }
    };
    let free_gib = avail as f64 / f64::from(1u32 << 30);
    let detail = format!(
        "{}: {percent} % used, {free_gib:.1} GiB free",
        work.root().display()
    );
    if percent >= DISK_WARN {
        r.warn("disk", detail);
        r.fix("free some space, or remove old workspaces");
    } else {
        r.ok("disk", detail);
    }
}

/// The use of the file system that holds `at`: percent used and bytes free,
/// as df counts them (blocks kept for root are not yours).
pub fn disk_use(at: &Path) -> nix::Result<(u64, u64)> {
    let st = nix::sys::statvfs::statvfs(at)?;
    let unit = wide(st.fragment_size());
    let used = wide(st.blocks()).saturating_sub(wide(st.blocks_free()));
    let avail = wide(st.blocks_available());
    let percent = (used * 100).div_ceil((used + avail).max(1));
    Ok((percent, avail.saturating_mul(unit)))
}

/// The inotify watch limit on Linux (SPEC 9.11).
fn check_inotify(r: &mut Report) {
    let watches = std::fs::read_to_string(INOTIFY_FILE)
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok());
    match watches {
        Some(n) if n < MIN_WATCHES => {
            r.warn(
                "inotify",
                format!(
                    "fs.inotify.max_user_watches is {n}: sync of a large repo runs out of watches"
                ),
            );
            r.fix(
                "echo fs.inotify.max_user_watches=524288 | sudo tee /etc/sysctl.d/90-cyberspace.conf && sudo sysctl --system",
            );
        }
        Some(n) => r.ok("inotify", format!("fs.inotify.max_user_watches is {n}")),
        None => r.warn("inotify", format!("cannot read {INOTIFY_FILE}")),
    }
}

fn list_projects(conn: &mut Conn) -> Result<Vec<ProjectInfo>, String> {
    serde_json::from_value(conn.call(Request::ProjectList)?)
        .map_err(|e| format!("bad project list from deckd: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_prints_as_text_and_json() {
        let mut r = Report::default();
        r.ok("tmux", "tmux 3.4");
        r.fail("mode /h", "/h mode 755: others can reach it");
        r.fix("chmod 700 /h");
        assert!(r.failed());
        assert_eq!(
            r.text(),
            "ok    tmux 3.4\nFAIL  /h mode 755: others can reach it\n      fix: chmod 700 /h\n"
        );
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"checks": [
                {"name": "tmux", "level": "ok", "detail": "tmux 3.4"},
                {"name": "mode /h", "level": "fail", "detail": "/h mode 755: others can reach it", "fix": "chmod 700 /h"},
            ], "tools": []})
        );

        r.tools.push(ToolInfo {
            id: "pnpm".into(),
            name: "pnpm".into(),
            kind: deck_proto::ToolKind::Runtime,
            found: false,
            version: None,
            path: None,
            required: false,
            needed_by: vec![],
            install: Some(deck_proto::InstallHow {
                kind: deck_proto::InstallKind::Script,
                shown: "curl -fsSL https://get.pnpm.io/install.sh | sh".into(),
            }),
        });
        assert!(r.text().ends_with(
            "tool  pnpm: missing\n      install: curl -fsSL https://get.pnpm.io/install.sh | sh\n"
        ));
    }
}
