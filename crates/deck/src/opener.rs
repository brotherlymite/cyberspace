//! `deck` as `xdg-open` in the panes of a remote deck (SPEC 11.6).
//!
//! A program that signs you in, such as omp's `/login`, runs `xdg-open`
//! with the sign-in page. On a VPS there is no browser to open. So a remote
//! deckd links `xdg-open` in a folder of its own to this program and puts
//! that folder first on its panes' PATH. Called by that name, `deck` hands a
//! sign-in link to the windows, where a click opens it in your browser.
//! Anything else goes to the real `xdg-open`, with the same arguments.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use deck_proto::{ClientKind, PaneId, Request, SignInLink};

use crate::conn::Conn;
use crate::paths::{Paths, mkdir_private};
use crate::sshwrap::real_program;

const NAME: &str = "xdg-open";
/// The programs that open a link wait for `xdg-open`, so it answers soon.
const SEND_WAIT: Duration = Duration::from_secs(2);
/// `xdg-open`'s own exit code for "a required tool could not be found".
const NO_TOOL: u8 = 3;

/// True when `deck` was started as `xdg-open`.
pub fn called_as(arg0: &Path) -> bool {
    arg0.file_name().is_some_and(|n| n == NAME)
}

/// Make `dir` (0700) hold `xdg-open` as a link to `deck` on a remote deck;
/// take the link out on a laptop, where links open as always.
pub fn install(dir: &Path, deck: &Path, remote: bool) -> io::Result<()> {
    let link = dir.join(NAME);
    if remote {
        mkdir_private(dir)?;
        if fs::read_link(&link).is_ok_and(|to| to == deck) {
            return Ok(());
        }
    }
    match fs::remove_file(&link) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if remote {
        std::os::unix::fs::symlink(deck, &link)?;
    }
    Ok(())
}

/// Hand a sign-in link to the windows, or run the real `xdg-open`.
pub fn run() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let [link] = args.as_slice() {
        if let Some(link) = link
            .to_str()
            .and_then(|l| SignInLink::try_from(l.to_owned()).ok())
        {
            match hand_over(link) {
                Ok(()) => return ExitCode::SUCCESS,
                Err(e) => eprintln!("deck: the window cannot open this sign-in page: {e}"),
            }
        }
    }
    let Some(program) = real_program(NAME, std::env::var_os("PATH")) else {
        eprintln!("deck: this host has no {NAME}, so it cannot open links");
        return ExitCode::from(NO_TOOL);
    };
    let err = Command::new(&program).args(args).exec();
    eprintln!("deck: could not run {}: {err}", program.display());
    ExitCode::from(NO_TOOL)
}

fn hand_over(link: SignInLink) -> Result<(), String> {
    let pane = std::env::var("DECK_PANE").map_err(|_| "this is not a deck pane".to_owned())?;
    let pane = PaneId::try_from(pane).map_err(|e| e.to_string())?;
    let sock = Paths::from_env()?.client_sock();
    Conn::open(&sock, ClientKind::Cli, Instant::now() + SEND_WAIT)?
        .call(Request::PaneSignIn { pane, link })
        .map(drop)
}
