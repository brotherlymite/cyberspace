//! `deck` called as `ssh` (the app's link for Mutagen) runs the real ssh
//! with the deck's options first, and never runs itself again.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

#[test]
fn deck_as_ssh_puts_the_options_first() {
    let temp = tempfile::tempdir().unwrap();
    let wrap = temp.path().join("wrap");
    let real = temp.path().join("real");
    fs::create_dir(&wrap).unwrap();
    fs::create_dir(&real).unwrap();
    symlink(env!("CARGO_BIN_EXE_deck"), wrap.join("ssh")).unwrap();
    // A stand-in for the real ssh that prints its arguments, one a line.
    let fake = real.join("ssh");
    fs::write(&fake, "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    // The link's own folder comes first on PATH: it must be skipped.
    let path = format!("{}:{}:/usr/bin:/bin", wrap.display(), real.display());
    let out = Command::new(wrap.join("ssh"))
        .args(["-p", "22", "me@vps", "mutagen-agent"])
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let args: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let options = [
        "ForwardAgent=no",
        "ForwardX11=no",
        "ClearAllForwardings=yes",
        "PermitLocalCommand=no",
        "ControlMaster=no",
        "ControlPath=none",
        "UpdateHostKeys=no",
    ];
    let expected: Vec<String> = options
        .iter()
        .flat_map(|o| ["-o".to_owned(), (*o).to_owned()])
        .chain(["-p", "22", "me@vps", "mutagen-agent"].map(str::to_owned))
        .collect();
    assert_eq!(args, expected);
}
