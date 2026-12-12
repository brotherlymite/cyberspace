//! The glue between deckd and `deck-harness`: the harness list, the argv
//! of a new agent, and the one-agent-per-folder rule.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use deck_harness::{HostKind, Manifest, Registry, RunMode, RunVars, ScreenRules};
use deck_proto::{AgentOpen, HarnessInfo, PaneId, PermissionLevel, StepSpec, text::clean_line};

use crate::log::Host;
use crate::paths::write_private;

/// How long `version_argv` may run.
const VERSION_TIMEOUT: Duration = Duration::from_secs(2);

/// The manifests as last read, or why they did not load.
pub type Loaded = Arc<Result<Registry, String>>;

/// The harnesses this host knows. The manifests are read again when the
/// launcher lists them and when an agent starts, so a new file in the user
/// folder counts without a restart.
pub struct Harnesses {
    user_dir: Option<PathBuf>,
    host: Host,
    current: Mutex<Loaded>,
}

/// What a new agent pane runs.
pub struct AgentPlan {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Harnesses {
    pub fn load(user_dir: Option<PathBuf>, host: Host) -> Self {
        let first = Arc::new(read(user_dir.as_deref()));
        Self {
            user_dir,
            host,
            current: Mutex::new(first),
        }
    }

    /// The manifests as last read.
    pub fn current(&self) -> Loaded {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Read the manifests again.
    pub fn reload(&self) -> Loaded {
        let fresh = Arc::new(read(self.user_dir.as_deref()));
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        fresh
    }

    fn host_kind(&self) -> HostKind {
        match self.host {
            Host::Laptop => HostKind::Laptop,
            Host::Vps => HostKind::Vps,
        }
    }

    /// Every harness, with its install state. Versions are read at the same
    /// time, each with a 2 s limit.
    pub fn list(&self, path: &OsStr) -> Result<Vec<HarnessInfo>, String> {
        let loaded = self.reload();
        let registry = registry(&loaded)?;
        let host = self.host_kind();
        let list = std::thread::scope(|s| {
            let jobs: Vec<_> = registry
                .iter()
                .map(|h| {
                    let m = &h.manifest;
                    s.spawn(move || {
                        let installed = find_program(&m.binary, path).is_some();
                        let version = if installed {
                            version(m.version_argv(), path)
                        } else {
                            None
                        };
                        HarnessInfo {
                            id: m.id.clone(),
                            name: m.name.clone(),
                            binary: m.binary.clone(),
                            installed,
                            version,
                            install: m.install_shown(),
                            default_permission: m.default_permission(host),
                            models: m.models.clone(),
                            efforts: m.efforts.clone(),
                            login: m.login_argv().to_vec(),
                        }
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        Ok(list)
    }

    /// The argv and env of a new agent. When the harness has hooks, its
    /// hook file is written to `hooks_dir/<id>.json` first.
    pub fn plan(
        &self,
        req: &AgentOpen,
        deck_path: &str,
        hooks_dir: &Path,
    ) -> Result<AgentPlan, String> {
        let loaded = self.reload();
        let m = manifest(&loaded, &req.harness)?;
        let permission = req
            .permission
            .unwrap_or_else(|| m.default_permission(self.host_kind()));
        let hooks_file = hooks_file(m, deck_path, hooks_dir)?;
        let vars = RunVars {
            model: req.model.as_deref(),
            effort: req.effort.as_deref(),
            hooks_file: hooks_file.as_deref(),
            ..Default::default()
        };
        let argv = m
            .argv(RunMode::Interactive, permission, false, &vars)
            .map_err(|e| e.to_string())?;
        Ok(AgentPlan {
            argv,
            env: m.env.clone(),
        })
    }

    /// The argv and env of a headless step (SPEC 15.2). A headless run
    /// cannot ask you anything, so its permission level, the step's or else
    /// the host's default, must be auto or skip; it is never raised for you.
    pub fn headless_plan(
        &self,
        n: usize,
        step: &StepSpec,
        prompt: &str,
    ) -> Result<AgentPlan, String> {
        let loaded = self.reload();
        let m = manifest(&loaded, &step.harness)?;
        let permission = step
            .permission
            .unwrap_or_else(|| m.default_permission(self.host_kind()));
        if permission == PermissionLevel::Normal {
            return Err(format!(
                "step {n} runs headless with permission normal, and a headless run cannot ask you; set the step's permission to auto or skip"
            ));
        }
        let vars = RunVars {
            model: step.model.as_deref(),
            effort: step.effort.as_deref(),
            prompt: Some(prompt),
            ..Default::default()
        };
        let argv = m
            .argv(RunMode::Headless, permission, step.readonly, &vars)
            .map_err(|e| e.to_string())?;
        Ok(AgentPlan {
            argv,
            env: m.env.clone(),
        })
    }

    /// The argv and env that start an ended agent again with its session
    /// (SPEC 11.5), at the host's default permission level.
    pub fn resume_plan(
        &self,
        harness: &str,
        model: Option<&str>,
        session: &str,
        deck_path: &str,
        hooks_dir: &Path,
    ) -> Result<AgentPlan, String> {
        let loaded = self.reload();
        let m = manifest(&loaded, harness)?;
        let hooks_file = hooks_file(m, deck_path, hooks_dir)?;
        let vars = RunVars {
            model,
            session: Some(session),
            hooks_file: hooks_file.as_deref(),
            ..Default::default()
        };
        let argv = m
            .argv(
                RunMode::Resume,
                m.default_permission(self.host_kind()),
                false,
                &vars,
            )
            .map_err(|e| e.to_string())?;
        Ok(AgentPlan {
            argv,
            env: m.env.clone(),
        })
    }

    /// Put each harness's voice extension in its user extension folders
    /// (`install`), or take it out (SPEC 13.8). Answers what it did and
    /// what failed, for the log.
    pub fn voice_files(&self, install: bool) -> Vec<String> {
        let loaded = self.current();
        let Ok(registry) = registry(&loaded) else {
            return Vec::new();
        };
        crate::voicefile::apply(registry, install)
    }

    /// The id, binary and version argv of each harness, for `deck doctor`.
    pub fn binaries(&self) -> Result<Vec<(String, String, Vec<String>)>, String> {
        let loaded = self.current();
        Ok(registry(&loaded)?
            .iter()
            .map(|h| {
                (
                    h.manifest.id.clone(),
                    h.manifest.binary.clone(),
                    h.manifest.version_argv().to_vec(),
                )
            })
            .collect())
    }

    /// The harnesses with a usage command, and that command (SPEC 11.7).
    pub fn usage_commands(&self) -> Result<Vec<(String, String, Vec<String>)>, String> {
        let loaded = self.current();
        Ok(registry(&loaded)?
            .iter()
            .filter_map(|h| {
                let argv = h.manifest.usage_argv()?;
                Some((
                    h.manifest.id.clone(),
                    h.manifest.binary.clone(),
                    argv.to_vec(),
                ))
            })
            .collect())
    }
}

fn read(user_dir: Option<&Path>) -> Result<Registry, String> {
    Registry::load(user_dir).map_err(|e| format!("the harness manifests did not load: {e}"))
}

pub fn registry(loaded: &Loaded) -> Result<&Registry, String> {
    loaded.as_ref().as_ref().map_err(Clone::clone)
}

/// One harness's manifest, or an error that names the missing harness.
pub fn manifest<'a>(loaded: &'a Loaded, id: &str) -> Result<&'a Manifest, String> {
    registry(loaded)?
        .get(id)
        .map(|h| &h.manifest)
        .ok_or_else(|| format!("no harness {id:?} on this host"))
}

/// Write the harness's hook file to `hooks_dir/<id>.json` when it has
/// hooks, and return its path.
fn hooks_file(m: &Manifest, deck_path: &str, hooks_dir: &Path) -> Result<Option<String>, String> {
    let Some(text) = m.render_hooks(deck_path) else {
        return Ok(None);
    };
    let text = text.map_err(|e| e.to_string())?;
    let path = hooks_dir.join(format!("{}.json", m.id));
    write_private(&path, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(Some(
        path.to_str()
            .ok_or("the hooks folder is not a UTF-8 path")?
            .to_owned(),
    ))
}

/// The screen rules of a harness, and whether its hooks report lamps.
pub fn screen<'a>(loaded: &'a Loaded, id: &str) -> Option<(&'a ScreenRules, bool)> {
    let h = loaded.as_ref().as_ref().ok()?.get(id)?;
    Some((h.rules.as_ref()?, h.manifest.has_hooks()))
}

/// The folder where user manifests live: `~/.config/cyberspace/harnesses`
/// (or under `XDG_CONFIG_HOME`).
pub fn user_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) if Path::new(&d).is_absolute() => PathBuf::from(d),
        _ => crate::paths::user_home().ok()?.join(".config"),
    };
    Some(base.join("cyberspace").join("harnesses"))
}

/// The full path of `program`: itself when it holds a `/`, else the first
/// executable file of that name in `path`.
pub fn find_program(program: &str, path: &OsStr) -> Option<PathBuf> {
    let executable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let p = PathBuf::from(program);
        return executable(&p).then_some(p);
    }
    if program.is_empty() {
        return None;
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_absolute() && executable(p))
}

/// The first line of what `argv` prints, or None when it fails or takes
/// longer than 2 s.
pub fn version(argv: &[String], path: &OsStr) -> Option<String> {
    version_in(argv, path, &BTreeMap::new())
}

/// [`version`] with more environment: a runtime under the root needs its
/// home (`RUSTUP_HOME` for cargo) to answer.
pub fn version_in(argv: &[String], path: &OsStr, env: &BTreeMap<String, String>) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let program = find_program(program, path)?;
    let mut child = Command::new(program)
        .args(args)
        .envs(env)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut out).take(64 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + VERSION_TIMEOUT;
    let output = rx.recv_timeout(VERSION_TIMEOUT).ok();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if !status?.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output?).into_owned();
    let line = clean_line(text.lines().find(|l| !l.trim().is_empty())?, 100);
    (!line.is_empty()).then_some(line)
}

/// `PATH` with `first` in front (the folder of the running `deck`, so
/// panes and hooks find this `deck`, then the runtimes under the root),
/// each folder once.
pub fn search_path(first: &[PathBuf], base: Option<&OsStr>) -> OsString {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let later = base.into_iter().flat_map(std::env::split_paths);
    for dir in first.iter().cloned().chain(later) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(&dirs).unwrap_or_else(|_| {
        first
            .first()
            .map(|d| d.as_os_str().to_owned())
            .unwrap_or_default()
    })
}

/// The real folder of `cwd`, with links resolved. A folder that cannot be
/// resolved stays as it is.
pub fn real_folder(cwd: &str) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd))
}

/// The same folder, or one inside the other.
pub fn folders_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The message for a second agent in a folder.
pub fn folder_taken(pane: &PaneId, title: &str) -> String {
    format!(
        "pane {pane} ({title}) already works in this folder; start a new worktree for a second agent"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_is_by_path_component() {
        let a = Path::new("/w/api");
        assert!(folders_overlap(a, Path::new("/w/api")));
        assert!(folders_overlap(a, Path::new("/w/api/src")));
        assert!(folders_overlap(Path::new("/w/api/src"), a));
        assert!(folders_overlap(a, Path::new("/w")));
        assert!(!folders_overlap(a, Path::new("/w/api-wt/x")));
        assert!(!folders_overlap(a, Path::new("/w/web")));
    }

    #[test]
    fn programs_are_found_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let prog = dir.path().join("fake-harness");
        std::fs::write(
            &prog,
            "#!/bin/sh\nprintf '\\n  fake 1.2.3 \\033[1m\\n2nd\\n'\n",
        )
        .unwrap();
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "x").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = search_path(
            &[dir.path().to_path_buf()],
            Some(OsStr::new("/usr/bin:/bin")),
        );
        assert_eq!(find_program("fake-harness", &path), Some(prog.clone()));
        assert_eq!(find_program("plain", &path), None, "not executable");
        assert_eq!(find_program("no-such-program-here", &path), None);
        assert_eq!(
            version(&["fake-harness".into()], &path).as_deref(),
            Some("fake 1.2.3 [1m")
        );
        assert_eq!(version(&["false".into()], &path), None);
    }

    #[test]
    fn slow_versions_time_out() {
        let start = Instant::now();
        let path = OsString::from("/usr/bin:/bin");
        assert_eq!(version(&["sleep".into(), "5".into()], &path), None);
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}
