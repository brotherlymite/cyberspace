//! `deck uninstall --yes [--mutagen]`: remove the deck from this host
//! (SPEC 19).
//!
//! It stops deckd, then deletes the root with the careful delete of
//! `crate::work` (no link is followed). It refuses a root that does not
//! look like the deck's: one without the `.cyberspace-root` marker, unless
//! it is the default `~/cyberspace` holding only the deck's own folders. It
//! also refuses while panes still run in the deck's tmux server, since
//! their folders would vanish under them. An old home (`~/.cyberspace`) of
//! a deck that keeps its home in the root goes too, and `~/.mutagen`
//! (Mutagen's agent) with `--mutagen`. The voice extension deckd put in
//! harnesses' own extension folders goes too (SPEC 13.8). The systemd unit
//! is the app's to remove.

use std::fs;
use std::path::Path;

use deck_runtime::Tmux;

use crate::attach::stop_serve;
use crate::paths::{MARKER, Paths, tmux_socket, user_home};
use crate::work::remove_below;

/// The names the deck makes in a root.
const LAYOUT: &[&str] = &[
    "bin",
    "home",
    "projects",
    "work",
    "tasks",
    "baselines",
    "tools",
    "tmp",
    MARKER,
];

pub fn run(yes: bool, mutagen: bool) -> Result<(), String> {
    let paths = Paths::from_env()?;
    let layout = &paths.layout;
    let me = user_home()?;
    let root = &layout.root;
    let exists = fs::symlink_metadata(root).is_ok();
    if exists {
        check_root(root, &me)?;
    }
    if !yes {
        return Err(format!(
            "this deletes {} and everything in it; run again with --yes",
            root.display()
        ));
    }
    refuse_live_panes(&paths.db)?;
    if let Some(old) = &layout.old_home {
        refuse_live_panes(&old.join("deck.db"))?;
    }
    stop(&paths)?;
    remove_voice_files();
    if let Some(old) = &layout.old_home {
        if fs::symlink_metadata(old).is_ok_and(|m| m.is_dir()) {
            let mut old_layout = layout.clone();
            old_layout.home = old.clone();
            stop(&Paths::new(old_layout))?;
            delete(old)?;
        }
    }
    if exists {
        delete(root)?;
    } else {
        println!("{} does not exist", root.display());
    }
    if mutagen {
        delete(&me.join(".mutagen"))?;
    }
    Ok(())
}

/// The root is the deck's: it has the marker, or it is `~/cyberspace` with
/// nothing in it the deck did not make. Never a link, your home folder or
/// a folder above it.
fn check_root(root: &Path, me: &Path) -> Result<(), String> {
    let shown = root.display();
    let meta = fs::symlink_metadata(root).map_err(|e| format!("{shown}: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{shown} is a symbolic link; delete what it points to by hand"
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{shown} is not a folder"));
    }
    if me.starts_with(root) || root.parent().is_none() {
        return Err(format!("{shown} holds your home folder; it stays"));
    }
    if fs::symlink_metadata(root.join(MARKER)).is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    if root == me.join("cyberspace") {
        let list = fs::read_dir(root).map_err(|e| format!("{shown}: {e}"))?;
        for entry in list.flatten() {
            let name = entry.file_name();
            if !LAYOUT.iter().any(|n| name == *n) {
                return Err(format!(
                    "{shown} holds {}, which the deck did not make; delete the folder by hand \
                     if you are sure",
                    name.to_string_lossy()
                ));
            }
        }
        return Ok(());
    }
    Err(format!(
        "{shown} has no {MARKER} file, so it may not be the deck's folder; delete it by hand \
         if you are sure"
    ))
}

/// Take the voice extension out of every harness's extension folders. A
/// failure is shown and the rest of the uninstall goes on.
fn remove_voice_files() {
    match deck_harness::Registry::load(crate::agents::user_dir().as_deref()) {
        Ok(registry) => {
            for line in crate::voicefile::apply(&registry, false) {
                println!("{line}");
            }
        }
        Err(e) => println!("cannot read the harness manifests, so voice extensions stay: {e}"),
    }
}

/// Check every server that could still hold a pane in this home.
fn refuse_live_panes(db: &Path) -> Result<(), String> {
    let socket = tmux_socket();
    let mut servers = std::collections::BTreeSet::from([None]);
    if cfg!(target_os = "macos") && db.is_file() {
        let boots = crate::store::pane_generations(db).map_err(|e| e.to_string())?;
        servers.extend(boots.into_iter().map(Some));
    }
    let mut live = 0;
    for generation in servers {
        let tmux = Tmux::for_generation(&socket, generation).map_err(|e| e.to_string())?;
        let sessions = tmux.list_sessions().unwrap_or_default();
        live += sessions
            .iter()
            .filter(|s| s.pane().is_some() && s.panes.iter().any(|p| !p.dead))
            .count();
    }
    if live > 0 {
        return Err(format!(
            "{live} pane(s) still run in tmux; close them in the window first"
        ));
    }
    Ok(())
}

fn stop(paths: &Paths) -> Result<(), String> {
    if let Some(pid) = stop_serve(paths)? {
        println!("stopped deck serve (pid {pid})");
    }
    Ok(())
}

/// Delete `path` and everything in it, never following a link.
fn delete(path: &Path) -> Result<(), String> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(format!("cannot delete {}", path.display()));
    };
    if remove_below(parent, name)? {
        println!("deleted {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_marked_root_or_the_plain_default_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let me = tmp.path().join("me");
        let default = me.join("cyberspace");
        fs::create_dir_all(default.join("home")).unwrap();
        fs::create_dir_all(default.join("work/ws-1")).unwrap();
        assert!(check_root(&default, &me).is_ok());
        fs::write(default.join("notes.txt"), "mine").unwrap();
        let err = check_root(&default, &me).unwrap_err();
        assert!(err.contains("notes.txt"), "{err}");

        let other = tmp.path().join("srv/deck");
        fs::create_dir_all(other.join("home")).unwrap();
        let err = check_root(&other, &me).unwrap_err();
        assert!(err.contains(MARKER), "{err}");
        fs::write(other.join(MARKER), "").unwrap();
        fs::write(other.join("anything"), "").unwrap();
        assert!(check_root(&other, &me).is_ok());

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(check_root(&link, &me).unwrap_err().contains("link"));
        fs::create_dir_all(&me).unwrap();
        fs::write(me.join(MARKER), "").unwrap();
        assert!(check_root(&me, &me).unwrap_err().contains("home folder"));
        assert!(check_root(tmp.path(), &me).is_err());
    }
}
