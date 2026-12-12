//! Opens a sign-in link in your browser with the system opener: `open` on
//! macOS, `xdg-open` on Linux. The link is one argv entry, never shell text,
//! and `check::https_url` has checked it first.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// `open` returns at once; some `xdg-open` setups wait for the browser.
const WAIT: Duration = Duration::from_secs(10);

#[cfg(target_os = "macos")]
fn opener() -> Result<Command, String> {
    Ok(Command::new("/usr/bin/open"))
}

#[cfg(target_os = "linux")]
fn opener() -> Result<Command, String> {
    let mut command = Command::new("xdg-open");
    // An app started from a desktop menu may have a bare PATH.
    command.env("PATH", &crate::loginpath::get().path);
    Ok(command)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn opener() -> Result<Command, String> {
    Err("opening links works on macOS and Linux: copy the link instead".into())
}

/// Hand `url` to the system opener. Done when the opener exits well, or
/// still runs after a while (then the browser has the link).
pub fn open(url: &str) -> Result<(), String> {
    let mut child = opener()?
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start the system opener: {e}"))?;
    let deadline = Instant::now() + WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!(
                    "the system opener failed ({status}): copy the link instead"
                ));
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                // Reap it when it ends; if no thread starts, it waits for the app's exit.
                let _ = thread::Builder::new()
                    .name("opener-wait".into())
                    .spawn(move || child.wait());
                return Ok(());
            }
            Err(e) => return Err(format!("could not wait for the system opener: {e}")),
        }
    }
}
