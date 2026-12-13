//! Reading a harness's quota (SPEC 11.7): run its usage command and parse
//! the report with the manifest's pointers.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use deck_harness::{MAX_USAGE_JSON, Manifest, UsageWindow, strip_ansi};
use deck_proto::tasks::{UsageReport, UsageState, UsageWindowInfo};
use deck_proto::text;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use crate::agents;

/// The most of the command's stderr kept for an error message.
const MAX_STDERR: usize = 4096;
/// The longest error text in a report.
const MAX_ERROR: usize = 300;

/// Why the usage command gave no report.
enum Failure {
    /// Its program is not on the search path.
    NotInstalled,
    Error(String),
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure::Error(e)
    }
}

/// Runs the harness's usage command and reads its windows. The program is
/// looked up on `path`, the PATH that panes get, and runs with that PATH,
/// from its argv with no shell, stdin closed and the manifest's env; its
/// stdout is capped at [`MAX_USAGE_JSON`], and it is killed with
/// everything it started when it takes longer than `timeout`. Every failure
/// ends up in [`UsageReport::error`], with no windows. A program that is
/// not on `path`, and a report with no account at all, are plain states
/// ([`UsageReport::state`]) with words in `error`.
pub fn read(m: &Manifest, path: &OsStr, timeout: Duration) -> UsageReport {
    let mut report = UsageReport {
        harness: m.id.clone(),
        read_at: crate::paths::now(),
        windows: Vec::new(),
        accounts_without_usage: Vec::new(),
        error: None,
        state: None,
    };
    let parsed = match run(m, path, timeout) {
        Ok(out) => m.parse_usage(&out).map_err(|e| e.to_string()),
        Err(Failure::Error(e)) => Err(e),
        Err(Failure::NotInstalled) => {
            report.error = Some(format!(
                "{} is not installed on this host",
                text::clean_line(&m.name, 60)
            ));
            report.state = Some(UsageState::NotInstalled);
            return report;
        }
    };
    match parsed {
        Ok(read) if read.windows.is_empty() && read.accounts_without_usage.is_empty() => {
            report.error = Some(signed_out(m));
            report.state = Some(UsageState::SignedOut);
        }
        Ok(read) => {
            report.windows = read.windows.into_iter().map(window_info).collect();
            report.accounts_without_usage = read.accounts_without_usage;
        }
        Err(e) => report.error = Some(text::clean_line(&e, MAX_ERROR)),
    }
    report
}

/// The words for a report with no account: run the manifest's sign-in
/// command.
fn signed_out(m: &Manifest) -> String {
    match text::shell_join(m.login_argv()) {
        Ok(login) if !login.is_empty() => format!(
            "No signed-in account. Run {} and sign in.",
            text::clean_line(&login, 80)
        ),
        _ => format!(
            "No signed-in account. Sign in to {}.",
            text::clean_line(&m.name, 60)
        ),
    }
}

fn window_info(w: UsageWindow) -> UsageWindowInfo {
    UsageWindowInfo {
        name: w.name,
        account: w.account,
        // The harness holds it to 0..=100.
        remaining_percent: w.remaining_percent.map(|p| p.round() as u8),
        resets_at: w.resets_at,
    }
}

/// The command's stdout, when it exits 0 in time.
fn run(m: &Manifest, path: &OsStr, timeout: Duration) -> Result<String, Failure> {
    let argv = m
        .usage_argv()
        .ok_or_else(|| format!("harness {} has no usage command", m.id))?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| format!("harness {}: the usage command is empty", m.id))?;
    let found = agents::find_program(program, path).ok_or(Failure::NotInstalled)?;
    let deadline = Instant::now() + timeout;
    let mut child = Command::new(found)
        .args(args)
        .envs(&m.env)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A group of its own, so a timeout also kills what it started.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let group = i32::try_from(child.id()).ok().map(Pid::from_raw);
    let kill = || {
        if let Some(group) = group {
            // It may be gone already; then there is nothing to kill.
            let _ = killpg(group, Signal::SIGKILL);
        }
    };
    let stdout = read_stdout(child.stdout.take());
    let stderr = read_stderr(child.stderr.take());
    let (status_tx, status) = mpsc::channel();
    thread::spawn(move || {
        let _ = status_tx.send(child.wait());
    });

    let left = || deadline.saturating_duration_since(Instant::now());
    let late = || {
        kill();
        format!(
            "the usage command did not finish in {:.1} s",
            timeout.as_secs_f64()
        )
    };
    let out = stdout
        .recv_timeout(left())
        .map_err(|_| late())?
        .map_err(|e| format!("cannot read the usage command's output: {e}"))?;
    if out.len() > MAX_USAGE_JSON {
        kill();
        return Err(format!("the usage report is larger than {MAX_USAGE_JSON} bytes").into());
    }
    let status = status
        .recv_timeout(left())
        .map_err(|_| late())?
        .map_err(|e| format!("cannot wait for the usage command: {e}"))?;
    if !status.success() {
        // What the harness says comes first: "not signed in" is the news,
        // the exit code only backs it up.
        let why = stderr
            .recv_timeout(left())
            .ok()
            .and_then(Result::ok)
            .map(|bytes| text::clean_line(&strip_ansi(&String::from_utf8_lossy(&bytes)), 200))
            .unwrap_or_default();
        let how = match status.code() {
            Some(code) => format!("the usage command exited with code {code}"),
            None => "the usage command was killed by a signal".to_owned(),
        };
        return Err(if why.is_empty() {
            how
        } else {
            format!("{why} ({how})")
        }
        .into());
    }
    String::from_utf8(out).map_err(|_| Failure::Error("the usage report is not UTF-8".to_owned()))
}

/// Reads stdout on a thread, one byte past the cap at most. Dropping the
/// pipe then makes a command that writes on fail instead of block.
fn read_stdout(pipe: Option<ChildStdout>) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let read = match pipe {
            Some(p) => p
                .take(MAX_USAGE_JSON as u64 + 1)
                .read_to_end(&mut buf)
                .map(|_| buf),
            None => Ok(buf),
        };
        let _ = tx.send(read);
    });
    rx
}

/// Reads all of stderr on a thread, so a chatty command never blocks on
/// it, and keeps the start for the error message.
fn read_stderr(pipe: Option<ChildStderr>) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let read = match pipe {
            Some(mut p) => {
                let mut chunk = [0u8; 4096];
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break Ok(kept),
                        Ok(n) => {
                            let room = MAX_STDERR.saturating_sub(kept.len());
                            kept.extend_from_slice(&chunk[..n.min(room)]);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => break Err(e),
                    }
                }
            }
            None => Ok(kept),
        };
        let _ = tx.send(read);
    });
    rx
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use deck_harness::Registry;

    use super::*;

    /// Enough of a PATH for the scripts below: `cat`, `sleep`, `head`.
    const SYSTEM_PATH: &str = "/usr/bin:/bin";

    fn system_path() -> &'static OsStr {
        OsStr::new(SYSTEM_PATH)
    }

    const OMP_USAGE: &str = r#"{"generatedAt":1796800000000,"reports":[
      {"provider":"anthropic","fetchedAt":1796800000000,"metadata":{"email":"one@example.com"},"limits":[
        {"id":"anthropic:5h","label":"Claude 5 Hour","window":{"id":"5h","label":"5 Hour","durationMs":18000000,"resetsAt":1796810000000},
         "amount":{"used":4.5,"limit":100,"remaining":95.5,"usedFraction":0.045,"remainingFraction":0.955,"unit":"percent"},"status":"ok"},
        {"id":"anthropic:7d","label":"Claude 7 Day","window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1797152400000},
         "amount":{"used":5,"limit":100,"remaining":95,"usedFraction":0.05,"remainingFraction":0.95,"unit":"percent"},"status":"ok"}]},
      {"provider":"anthropic","fetchedAt":1796800000000,"metadata":{"email":"two@example.com"},"limits":[
        {"id":"anthropic:7d","label":"Claude 7 Day","window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1797300000000},
         "amount":{"used":2,"limit":10,"remaining":8,"usedFraction":0.2,"remainingFraction":0.004,"unit":"requests"},"status":"ok"}]}
    ],"accountsWithoutUsage":[],"disabledCredentials":[]}"#;

    /// A user harness `fake` named "Fake" whose usage command is `command`,
    /// from a temp harness folder.
    fn manifest(dir: &Path, command: &[&str]) -> Manifest {
        let manifest = format!(
            r#"
id = "fake"
name = "Fake"
binary = "fake"
version = ["fake", "--version"]
install = {{ manual = "true" }}
login = ["fake", "login"]

[run]
interactive = ["fake"]

[usage]
command = {command:?}
items = "/reports/*/limits"
name = "/label"
remaining_fraction = "/amount/remainingFraction"
resets_at = "/window/resetsAt"
account = ["/provider", "/metadata/email"]

[usage.without_usage]
lists = ["/accountsWithoutUsage"]
account = ["/provider", "/email"]
"#
        );
        fs::write(dir.join("fake.toml"), manifest).unwrap();
        Registry::load(Some(dir))
            .unwrap()
            .get("fake")
            .unwrap()
            .manifest
            .clone()
    }

    /// [`manifest`] whose usage command runs `script` with `/bin/sh`.
    fn fake(dir: &Path, script: &str) -> Manifest {
        let script_path = dir.join("usage.sh");
        fs::write(&script_path, script).unwrap();
        manifest(dir, &["/bin/sh", script_path.to_str().unwrap()])
    }

    /// A script `name` in `dir` that the system can run.
    fn program(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn reads_the_windows_of_every_account() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("cat <<'EOF'\n{OMP_USAGE}\nEOF\n");
        let before = crate::paths::now();
        let report = read(&fake(dir.path(), &script), system_path(), 10 * SECOND);
        assert_eq!(report.error, None);
        assert_eq!(report.state, None);
        assert_eq!(report.harness, "fake");
        assert!(report.read_at >= before);
        let window = |account: &str, name: &str, left, resets_at| UsageWindowInfo {
            name: name.into(),
            account: Some(account.into()),
            remaining_percent: Some(left),
            resets_at: Some(resets_at),
        };
        let (one, two) = ("anthropic · one@example.com", "anthropic · two@example.com");
        assert_eq!(
            report.windows,
            [
                // 95.5 rounds up; milliseconds become seconds.
                window(one, "Claude 5 Hour", 96, 1_796_810_000),
                window(one, "Claude 7 Day", 95, 1_797_152_400),
                window(two, "Claude 7 Day", 0, 1_797_300_000),
            ]
        );
    }

    #[test]
    fn a_harness_found_only_on_the_search_path_runs_with_it() {
        // `fake-usage` is in a tools folder that is on the search path but
        // not on this process's PATH, and it finds its helper through the
        // PATH it is given, the way a harness finds its runtime.
        let manifests = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        program(tools.path(), "fake-usage", "exec fake-helper\n");
        program(
            tools.path(),
            "fake-helper",
            &format!("cat <<'EOF'\n{OMP_USAGE}\nEOF\n"),
        );
        let ours = std::env::var_os("PATH").unwrap_or_default();
        assert!(!std::env::split_paths(&ours).any(|d| d == tools.path()));
        let m = manifest(manifests.path(), &["fake-usage", "--json"]);

        let path =
            std::env::join_paths([tools.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let report = read(&m, &path, 10 * SECOND);
        assert_eq!(report.error, None);
        assert_eq!(report.windows.len(), 3);

        // Without the tools folder it is not installed, which is no error.
        let report = read(&m, system_path(), 10 * SECOND);
        assert_eq!(report.state, Some(UsageState::NotInstalled));
        assert_eq!(
            report.error.as_deref(),
            Some("Fake is not installed on this host")
        );
        assert!(report.windows.is_empty());
    }

    #[test]
    fn a_report_with_no_account_says_to_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let none =
            r#"{"reports":[],"accountsWithoutUsage":[],"disabledCredentials":[],"capacity":{}}"#;
        let report = read(
            &fake(dir.path(), &format!("echo '{none}'\n")),
            system_path(),
            10 * SECOND,
        );
        assert_eq!(report.state, Some(UsageState::SignedOut));
        assert_eq!(
            report.error.as_deref(),
            Some("No signed-in account. Run fake login and sign in.")
        );

        // An account that gave no numbers is signed in: it is listed, and
        // nothing is wrong with the read itself.
        let quiet = r#"{"reports":[],"accountsWithoutUsage":[{"provider":"anthropic","email":"one@example.com"}]}"#;
        let report = read(
            &fake(dir.path(), &format!("echo '{quiet}'\n")),
            system_path(),
            10 * SECOND,
        );
        assert_eq!((report.state, report.error), (None, None));
        assert_eq!(
            report.accounts_without_usage,
            ["anthropic · one@example.com"]
        );
    }

    #[test]
    fn a_command_that_runs_too_long_is_killed_with_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sleep.pid");
        let script = format!(
            "sleep 30 &\necho $! > {:?}\nwait\n",
            pid_file.to_str().unwrap()
        );
        let started = Instant::now();
        let report = read(
            &fake(dir.path(), &script),
            system_path(),
            Duration::from_millis(300),
        );
        assert!(started.elapsed() < 10 * SECOND, "{:?}", started.elapsed());
        let error = report.error.unwrap();
        assert!(error.contains("did not finish in 0.3 s"), "{error}");
        assert!(report.windows.is_empty());

        // The `sleep` the script started dies too. A zombie counts as dead:
        // in a container with no init, nobody may reap it.
        let pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let dead = || {
            nix::sys::signal::kill(Pid::from_raw(pid), None).is_err()
                || Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .is_ok_and(|o| o.stdout.starts_with(b"Z"))
        };
        let gone = (0..500).any(|_| {
            if dead() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
            false
        });
        assert!(gone, "sleep {pid} still runs");
    }

    #[test]
    fn output_that_is_not_json_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let report = read(
            &fake(dir.path(), "echo 'Usage: omp [options]'\n"),
            system_path(),
            10 * SECOND,
        );
        let error = report.error.unwrap();
        assert!(error.contains("not JSON"), "{error}");
        assert!(report.windows.is_empty());
    }

    #[test]
    fn a_failed_command_reports_its_stderr_then_its_code() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo '{}'\nprintf 'not signed in\\033[31m\\nrun /login\\n' >&2\nexit 3\n";
        let report = read(&fake(dir.path(), script), system_path(), 10 * SECOND);
        assert_eq!(
            report.error.as_deref(),
            Some("not signed in run /login (the usage command exited with code 3)")
        );
        assert_eq!(report.state, None);
    }

    #[test]
    fn output_past_the_cap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "head -c {} /dev/zero | tr '\\0' ' '\necho '{{\"reports\": []}}'\n",
            MAX_USAGE_JSON
        );
        let report = read(&fake(dir.path(), &script), system_path(), 10 * SECOND);
        let error = report.error.unwrap();
        assert!(error.contains("larger than"), "{error}");
    }

    #[test]
    fn a_harness_with_no_usage_command_reports_it() {
        let reg = Registry::load(None).unwrap();
        let report = read(&reg.get("claude").unwrap().manifest, system_path(), SECOND);
        let error = report.error.unwrap();
        assert!(error.contains("has no usage command"), "{error}");
    }
}
