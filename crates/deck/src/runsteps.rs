//! `deck run-steps`: what an install pane runs (SPEC 19).
//!
//! `deck run-steps [--remove FILE]… -- STEP… -- STEP…` runs each step's
//! argv in turn, with the pane's terminal, so you see every line and can
//! type a `sudo` password. Each command is printed before it runs. The
//! first step that fails stops the rest, and its exit code is ours. The
//! files named by `--remove` (downloaded install scripts) are deleted at
//! the end either way.

use std::fs;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use deck_proto::text::shell_quote;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

/// The exit code when a program cannot be started, as a shell uses.
const CANNOT_RUN: u8 = 127;
/// The exit code for bad arguments.
const BAD_ARGS: u8 = 2;
/// The exit code after Ctrl-C or a stop signal between steps.
const STOPPED: u8 = 130;

/// Run the steps in `args` (split at each `--`) and return the exit code.
pub fn run(remove: &[PathBuf], args: &[String]) -> u8 {
    let code = match split(args) {
        Ok(steps) => run_all(&steps),
        Err(e) => {
            eprintln!("deck run-steps: {e}");
            BAD_ARGS
        }
    };
    for file in remove {
        match fs::remove_file(file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("deck run-steps: cannot remove {}: {e}", file.display()),
        }
    }
    drain();
    code
}

/// Wait until the terminal has read everything printed, so the pane keeps
/// its last lines: a pty may drop what it still holds when its program
/// ends. Nothing to wait for when stdout is not a terminal.
fn drain() {
    let mut out = io::stdout();
    let _ = out.flush();
    let _ = nix::sys::termios::tcdrain(&out);
}

/// The steps between the `--` separators; none may be empty.
fn split(args: &[String]) -> Result<Vec<&[String]>, String> {
    if args.is_empty() {
        return Err("no steps".into());
    }
    args.split(|a| a == "--")
        .map(|step| {
            if step.is_empty() {
                Err("an empty step".to_owned())
            } else {
                Ok(step)
            }
        })
        .collect()
}

fn run_all(steps: &[&[String]]) -> u8 {
    // Ctrl-C reaches the running step through the terminal. This process
    // only notes it, so it can stop before the next step and still clean up.
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM, SIGHUP] {
        let _ = signal_hook::flag::register(sig, stop.clone());
    }
    let total = steps.len();
    for (n, step) in steps.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            println!("\nstopped before step {} of {total}", n + 1);
            return STOPPED;
        }
        let Some((program, rest)) = step.split_first() else {
            return BAD_ARGS;
        };
        println!("\n[{}/{total}] {}", n + 1, shown(step));
        let code = match Command::new(program).args(rest).status() {
            Ok(status) if status.success() => continue,
            Ok(status) => status
                .code()
                .map(|c| u8::try_from(c).unwrap_or(1))
                .or_else(|| {
                    status
                        .signal()
                        .map(|s| u8::try_from(128 + s).unwrap_or(255))
                })
                .unwrap_or(1)
                .max(1),
            Err(e) => {
                println!("cannot run {program}: {e}");
                CANNOT_RUN
            }
        };
        println!(
            "\nstep {} of {total} failed with exit code {code}; the rest did not run",
            n + 1
        );
        return code;
    }
    println!("\ndone");
    0
}

/// A step as text for you to read.
fn shown(step: &[String]) -> String {
    step.iter()
        .map(|a| shell_quote(a).unwrap_or_else(|_| a.clone()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn steps_split_at_each_separator() {
        let a = args(&["curl", "-o", "f", "--", "sh", "f", "-y"]);
        let steps = split(&a).unwrap();
        assert_eq!(steps, [&a[..3], &a[4..]]);
        assert!(split(&args(&[])).is_err());
        assert!(split(&args(&["true", "--"])).is_err());
        assert!(split(&args(&["true", "--", "--", "true"])).is_err());
    }
}
