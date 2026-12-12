//! Reading a harness's quota (SPEC 11.7): run its usage command and parse
//! the report with the manifest's pointers.

use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use deck_harness::{Harness, MAX_USAGE_JSON, UsageWindow};
use deck_proto::tasks::{UsageReport, UsageWindowInfo};
use deck_proto::text;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

/// The most of the command's stderr kept for an error message.
const MAX_STDERR: usize = 4096;
/// The longest error text in a report.
const MAX_ERROR: usize = 300;

/// Runs the harness's usage command and reads its windows. The command
/// runs from its argv with no shell, stdin closed and the manifest's env;
/// its stdout is capped at [`MAX_USAGE_JSON`], and it is killed with
/// everything it started when it takes longer than `timeout`. Every failure
/// ends up in [`UsageReport::error`], with no windows.
pub fn read(harness: &Harness, timeout: Duration) -> UsageReport {
    let m = &harness.manifest;
    let parsed =
        run(harness, timeout).and_then(|out| m.parse_usage(&out).map_err(|e| e.to_string()));
    let (windows, error) = match parsed {
        Ok(rows) => (rows.into_iter().map(window_info).collect(), None),
        Err(e) => (Vec::new(), Some(text::clean_line(&e, MAX_ERROR))),
    };
    UsageReport {
        harness: m.id.clone(),
        read_at: crate::paths::now(),
        windows,
        error,
    }
}

fn window_info(w: UsageWindow) -> UsageWindowInfo {
    UsageWindowInfo {
        name: w.name,
        // The harness holds it to 0..=100.
        remaining_percent: w.remaining_percent.map(|p| p.round() as u8),
        resets_at: w.resets_at,
    }
}

/// The command's stdout, when it exits 0 in time.
fn run(harness: &Harness, timeout: Duration) -> Result<String, String> {
    let m = &harness.manifest;
    let argv = m
        .usage_argv()
        .ok_or_else(|| format!("harness {} has no usage command", m.id))?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| format!("harness {}: the usage command is empty", m.id))?;
    let deadline = Instant::now() + timeout;
    let mut child = Command::new(program)
        .args(args)
        .envs(&m.env)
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
        return Err(format!(
            "the usage report is larger than {MAX_USAGE_JSON} bytes"
        ));
    }
    let status = status
        .recv_timeout(left())
        .map_err(|_| late())?
        .map_err(|e| format!("cannot wait for the usage command: {e}"))?;
    if !status.success() {
        let why = stderr
            .recv_timeout(left())
            .ok()
            .and_then(Result::ok)
            .map(|bytes| text::clean_line(&String::from_utf8_lossy(&bytes), 200))
            .unwrap_or_default();
        let how = match status.code() {
            Some(code) => format!("the usage command exited with code {code}"),
            None => "the usage command was killed by a signal".to_owned(),
        };
        return Err(if why.is_empty() {
            how
        } else {
            format!("{how}: {why}")
        });
    }
    String::from_utf8(out).map_err(|_| "the usage report is not UTF-8".to_owned())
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
    use std::path::Path;

    use deck_harness::Registry;

    use super::*;

    const OMP_USAGE: &str = r#"{"generatedAt":1796800000000,"reports":[
      {"provider":"anthropic","fetchedAt":1796800000000,"limits":[
        {"id":"anthropic:5h","label":"Claude 5 Hour","window":{"id":"5h","label":"5 Hour","durationMs":18000000,"resetsAt":1796810000000},
         "amount":{"used":4.5,"limit":100,"remaining":95.5,"usedFraction":0.045,"remainingFraction":0.955,"unit":"percent"},"status":"ok"},
        {"id":"anthropic:7d","label":"Claude 7 Day","window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1797152400000},
         "amount":{"used":5,"limit":100,"remaining":95,"usedFraction":0.05,"remainingFraction":0.95,"unit":"percent"},"status":"ok"}]},
      {"provider":"openai","fetchedAt":1796800000000,"limits":[
        {"id":"openai:7d","label":"GPT 7 Day","window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1797300000000},
         "amount":{"used":2,"limit":10,"remaining":8,"usedFraction":0.2,"remainingFraction":0.004,"unit":"requests"},"status":"ok"}]}
    ]}"#;

    /// A user harness `fake` whose usage command runs `script` with
    /// `/bin/sh`, from a temp harness folder.
    fn fake(dir: &Path, script: &str) -> Harness {
        let script_path = dir.join("usage.sh");
        fs::write(&script_path, script).unwrap();
        let manifest = format!(
            r#"
id = "fake"
name = "Fake"
binary = "fake"
version = ["fake", "--version"]
install = {{ manual = "true" }}
login = ["fake"]

[run]
interactive = ["fake"]

[usage]
command = ["/bin/sh", {:?}]
items = "/reports/*/limits"
name = "/label"
remaining_fraction = "/amount/remainingFraction"
resets_at = "/window/resetsAt"
"#,
            script_path.to_str().unwrap()
        );
        fs::write(dir.join("fake.toml"), manifest).unwrap();
        Registry::load(Some(dir))
            .unwrap()
            .get("fake")
            .unwrap()
            .clone()
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn reads_the_windows_of_every_provider() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("cat <<'EOF'\n{OMP_USAGE}\nEOF\n");
        let before = crate::paths::now();
        let report = read(&fake(dir.path(), &script), 10 * SECOND);
        assert_eq!(report.error, None);
        assert_eq!(report.harness, "fake");
        assert!(report.read_at >= before);
        let window = |name: &str, left, resets_at| UsageWindowInfo {
            name: name.into(),
            remaining_percent: Some(left),
            resets_at: Some(resets_at),
        };
        assert_eq!(
            report.windows,
            [
                // 95.5 rounds up; milliseconds become seconds.
                window("Claude 5 Hour", 96, 1_796_810_000),
                window("Claude 7 Day", 95, 1_797_152_400),
                window("GPT 7 Day", 0, 1_797_300_000),
            ]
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
        let report = read(&fake(dir.path(), &script), Duration::from_millis(300));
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
            10 * SECOND,
        );
        let error = report.error.unwrap();
        assert!(error.contains("not JSON"), "{error}");
        assert!(report.windows.is_empty());
    }

    #[test]
    fn a_failed_command_reports_its_code_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo '{}'\nprintf 'not signed in\\033[31m\\nrun /login\\n' >&2\nexit 3\n";
        let report = read(&fake(dir.path(), script), 10 * SECOND);
        assert_eq!(
            report.error.as_deref(),
            Some("the usage command exited with code 3: not signed in[31m run /login")
        );
    }

    #[test]
    fn output_past_the_cap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "head -c {} /dev/zero | tr '\\0' ' '\necho '{{\"reports\": []}}'\n",
            MAX_USAGE_JSON
        );
        let report = read(&fake(dir.path(), &script), 10 * SECOND);
        let error = report.error.unwrap();
        assert!(error.contains("larger than"), "{error}");
    }

    #[test]
    fn a_harness_with_no_usage_command_reports_it() {
        let reg = Registry::load(None).unwrap();
        let report = read(reg.get("claude").unwrap(), SECOND);
        let error = report.error.unwrap();
        assert!(error.contains("has no usage command"), "{error}");
    }
}
