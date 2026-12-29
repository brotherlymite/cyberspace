//! `deck` as Mutagen's `ssh` and `scp` (SPEC 8.1, 20.2).
//!
//! Mutagen runs its own ssh and reads only `~/.ssh/config`, so a `Host`
//! entry that forwards your agent, X11 or ports would reach the sync
//! connection. The app links `ssh` and `scp` in a folder of its own to this
//! program and starts Mutagen's daemon with `MUTAGEN_SSH_PATH` set to that
//! folder. Called by one of those names, `deck` runs the real program with
//! the deck's options in front of Mutagen's arguments. Options on the
//! command line win over the config file, so they always hold. Nothing
//! here is a shell: the real program gets an argv.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// No agent, X11 or port forwarding, no local command, no shared
/// connection (it could carry forwards another ssh set up), and no changes
/// to `known_hosts` from the host.
pub const OPTIONS: [&str; 7] = [
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
    "PermitLocalCommand=no",
    "ControlMaster=no",
    "ControlPath=none",
    "UpdateHostKeys=no",
];

/// The program `deck` stands in for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Ssh,
    Scp,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Ssh => "ssh",
            Tool::Scp => "scp",
        }
    }
}

/// The tool `deck` was started as, by the file name it was called by.
pub fn called_as(arg0: &Path) -> Option<Tool> {
    match arg0.file_name()?.to_str()? {
        "ssh" => Some(Tool::Ssh),
        "scp" => Some(Tool::Scp),
        _ => None,
    }
}

/// The deck's options, then `args` as Mutagen gave them.
pub fn argv(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    OPTIONS
        .iter()
        .flat_map(|o| [OsString::from("-o"), OsString::from(o)])
        .chain(args)
        .collect()
}

/// The real program `name`: the first one on `PATH` (absolute folders only)
/// that is not this program, under any name.
pub fn real_program(name: &str, path: Option<OsString>) -> Option<PathBuf> {
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok());
    std::env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .filter(|p| p.is_file())
        .find(|p| std::fs::canonicalize(p).ok() != me)
}

/// Run the real `tool` with the deck's options. Returns only when it could
/// not start.
pub fn run(tool: Tool) -> ExitCode {
    let Some(program) = real_program(tool.name(), std::env::var_os("PATH")) else {
        eprintln!("deck: no {} on PATH", tool.name());
        return ExitCode::from(255);
    };
    let err = Command::new(&program)
        .args(argv(std::env::args_os().skip(1)))
        .exec();
    eprintln!("deck: could not run {}: {err}", program.display());
    ExitCode::from(255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_come_first() {
        let got = argv(["-p".into(), "22".into(), "vps".into(), "true".into()]);
        assert_eq!(got.len(), OPTIONS.len() * 2 + 4);
        assert_eq!(got[0], "-o");
        assert_eq!(got[1], "ForwardAgent=no");
        assert!(got.contains(&OsString::from("ClearAllForwardings=yes")));
        assert_eq!(got[OPTIONS.len() * 2..], ["-p", "22", "vps", "true"]);
    }

    #[test]
    fn only_ssh_and_scp_names_are_wrapped() {
        assert_eq!(called_as(Path::new("/x/mutagen-ssh/ssh")), Some(Tool::Ssh));
        assert_eq!(called_as(Path::new("scp")), Some(Tool::Scp));
        assert_eq!(called_as(Path::new("/usr/local/bin/deck")), None);
    }
}
