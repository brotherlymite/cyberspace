//! The laptop's own record of where things are (SPEC 20.2, "the laptop
//! owns path truth"): which repo folder each project is, and which laptop
//! folder and host workdir each workspace syncs. Only the app writes it,
//! from folders you picked or the app worked out itself. Every sync, seed,
//! snapshot, delete and git call reads its laptop paths from here, never
//! from deckd: deckd's copy of a path is only shown, and an id this record
//! does not know is refused.
//!
//! One folder for each deck the app talks to (`<deck home>/app/<place>`,
//! mode 0700), since project and workspace ids are a deckd's own: in it,
//! `projects/<id>.json` and `workspaces/<id>.json`, mode 0600.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use deck_gitops::{Git, GitError};
use deck_proto::projects::check_branch;
use deck_proto::{ProjectId, WorkspaceId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config;

/// A project as the laptop knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPlace {
    /// The repo's top folder, or a folder that is not a git repo, without
    /// links, as you picked it.
    pub repo: PathBuf,
    /// The branch whose tip seeds the host. Only `refs/heads/<it>` is read.
    /// `None` for a folder that is not a git repo, or a repo with no branch
    /// to seed from: its seed is empty.
    pub default_branch: Option<String>,
}

/// A workspace as the laptop knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsPlace {
    pub project: ProjectId,
    /// The laptop folder, without links.
    pub laptop: PathBuf,
    /// The workdir on the host, as deckd made it.
    pub host_folder: String,
    /// The laptop branch the sync follows; a switch away pauses it.
    #[serde(default)]
    pub branch: Option<String>,
    /// The files that can run code on the laptop and their fingerprints, at
    /// the last look, so changes made while the app was closed are found.
    #[serde(default)]
    pub code: Option<BTreeMap<String, String>>,
}

/// The record of one deck.
#[derive(Debug, Clone)]
pub struct Places {
    dir: PathBuf,
}

impl Places {
    pub fn new(dir: PathBuf) -> Places {
        Places { dir }
    }

    /// The project `id`, when you added it on this laptop.
    pub fn project(&self, id: &ProjectId) -> Result<ProjectPlace, String> {
        read(&self.file("projects", id.as_str())).ok_or_else(|| {
            format!(
                "{id} is not a project of this laptop: add it again from its repo folder, so the \
                 deck knows the folder from you and not from the host"
            )
        })
    }

    pub fn save_project(&self, id: &ProjectId, place: &ProjectPlace) -> Result<(), String> {
        if let Some(branch) = &place.default_branch {
            check_branch(branch).map_err(|e| e.to_string())?;
        }
        self.write("projects", id.as_str(), place)
    }

    pub fn forget_project(&self, id: &ProjectId) {
        // A missing file is the goal anyway.
        let _ = fs::remove_file(self.file("projects", id.as_str()));
    }

    /// The workspace `id`, when this laptop started it.
    pub fn workspace(&self, id: &WorkspaceId) -> Option<WsPlace> {
        read(&self.file("workspaces", id.as_str()))
    }

    pub fn save_workspace(&self, id: &WorkspaceId, place: &WsPlace) -> Result<(), String> {
        self.write("workspaces", id.as_str(), place)
    }

    pub fn forget_workspace(&self, id: &WorkspaceId) {
        let _ = fs::remove_file(self.file("workspaces", id.as_str()));
    }

    /// Every workspace this laptop knows, by id.
    pub fn workspaces(&self) -> Vec<(WorkspaceId, WsPlace)> {
        let Ok(entries) = fs::read_dir(self.dir.join("workspaces")) else {
            return Vec::new();
        };
        let mut list: Vec<(WorkspaceId, WsPlace)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name();
                let id = WorkspaceId::try_from(name.to_str()?.strip_suffix(".json")?).ok()?;
                let place = read(&e.path())?;
                Some((id, place))
            })
            .collect();
        list.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        list
    }

    fn file(&self, kind: &str, id: &str) -> PathBuf {
        self.dir.join(kind).join(format!("{id}.json"))
    }

    fn write(&self, kind: &str, id: &str, value: &impl Serialize) -> Result<(), String> {
        let dir = self.dir.join(kind);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        let path = self.file(kind, id);
        let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        config::write_private(&path, &bytes)
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    }
}

/// A file of the record; `None` when there is none or it is broken.
fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Your home folder, without links.
fn home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    fs::canonicalize(&home).ok().or(Some(home))
}

/// Refused when `real` is your home folder or a folder that holds it.
fn not_home(real: &Path) -> Result<(), String> {
    match home() {
        Some(home) if home.starts_with(real) => Err(format!(
            "{} is your home folder or holds it; the deck never syncs or changes it",
            real.display()
        )),
        _ => Ok(()),
    }
}

/// True when `dir` has a `.git` folder or file of its own: the top folder
/// of a git repo or worktree. Git steps run only in such folders, so a
/// folder that is not a git repo never reaches a repo around it.
pub fn has_git(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_dir() || m.is_file())
}

/// A project folder you picked, without links, never your home folder or
/// one that holds it: the top folder of a git repo or of a work tree its
/// git knows, or a folder that is not a git repo and not inside one.
pub fn check_repo(repo: &Path) -> Result<PathBuf, String> {
    let real = fs::canonicalize(repo).map_err(|e| format!("{}: {e}", repo.display()))?;
    not_home(&real)?;
    if !real.is_dir() {
        return Err(format!("{} is not a folder", real.display()));
    }
    if has_git(&real) {
        return Git::open(&real)
            .and_then(|git| git.place(&real))
            .map_err(|_| format!("{} is not the top folder of a git repo", real.display()));
    }
    if crate::syncmon::hidden_git_folder(&real) {
        return Err(format!(
            "{} is a git folder without a work tree (a bare repo); pick a work tree of it",
            real.display()
        ));
    }
    match Git::open(&real) {
        Err(GitError::NotRepo { .. }) => Ok(real),
        Err(e) => Err(e.to_string()),
        Ok(git) => Err(format!(
            "{} is inside the git repo {}; pick the repo's top folder",
            real.display(),
            git.worktrees()
                .ok()
                .and_then(|list| list.into_iter().next())
                .map_or_else(|| "around it".to_owned(), |w| w.path.display().to_string())
        )),
    }
}

/// The folder the app picks for a workspace the host made while the laptop
/// was away: `<repo parent>/<repo>-wt/<workspace>`, beside the worktrees.
pub fn picked_folder(repo: &Path, ws: &WorkspaceId) -> Result<PathBuf, String> {
    let (Some(parent), Some(name)) = (repo.parent(), repo.file_name()) else {
        return Err(format!("{} has no parent folder", repo.display()));
    };
    let mut holder = name.to_os_string();
    holder.push("-wt");
    Ok(parent.join(holder).join(ws.as_str()))
}

/// The path rule (SPEC 20.2): a laptop folder the deck syncs, snapshots or
/// removes must be the project's repo, a worktree the laptop's own git
/// lists for it, or the folder the app picked for workspace `ws`
/// ([`picked_folder`]); never your home folder or one that holds it. A
/// project folder that is not a git repo has no worktrees. A missing
/// folder passes only when git still lists it or the app picked it, so a
/// rebuild can make it again. Returns the folder without links.
pub fn check_folder(
    repo: &Path,
    folder: &Path,
    ws: Option<&WorkspaceId>,
) -> Result<PathBuf, String> {
    let refuse = |why: &str| {
        format!(
            "{} is not a folder the deck may sync: {why}",
            folder.display()
        )
    };
    if !folder.is_absolute() {
        return Err(refuse("the path is not absolute"));
    }
    let picked = ws.map(|ws| picked_folder(repo, ws)).transpose()?;
    let git = if has_git(repo) {
        Some(Git::open(repo).map_err(|e| refuse(&e.to_string()))?)
    } else {
        None
    };
    match fs::canonicalize(folder) {
        Ok(real) => {
            not_home(&real)?;
            if picked
                .as_ref()
                .is_some_and(|p| fs::canonicalize(p).is_ok_and(|p| p == real))
            {
                return Ok(real);
            }
            match &git {
                Some(git) => git
                    .place(&real)
                    .map_err(|_| refuse("it is neither the repo nor one of its worktrees")),
                None if fs::canonicalize(repo).is_ok_and(|r| r == real) => Ok(real),
                None => Err(refuse("it is not the project's folder")),
            }
        }
        Err(_) => {
            let listed = match &git {
                Some(git) => git
                    .worktrees()
                    .map_err(|e| refuse(&e.to_string()))?
                    .iter()
                    .any(|w| w.path == folder),
                None => false,
            };
            if listed || picked.as_deref() == Some(folder) {
                Ok(folder.to_path_buf())
            } else {
                Err(refuse("it is missing"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn only_the_repo_its_worktrees_and_the_picked_folder_pass() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo = root.join("app");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let wt = root.join("app-wt/fix");
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "fix", wt.to_str().unwrap()],
        );
        let ws = WorkspaceId::new(3);

        assert_eq!(check_repo(&repo).unwrap(), repo);
        assert_eq!(check_folder(&repo, &repo, Some(&ws)).unwrap(), repo);
        assert_eq!(check_folder(&repo, &wt, Some(&ws)).unwrap(), wt);
        // The folder the app picks, before and after it exists.
        let picked = picked_folder(&repo, &ws).unwrap();
        assert_eq!(picked, root.join("app-wt/ws-3"));
        assert!(check_folder(&repo, &picked, Some(&ws)).is_ok());
        assert!(check_folder(&repo, &picked, Some(&WorkspaceId::new(4))).is_err());

        // Anything else, like a secrets folder a host names, is refused.
        let aws = root.join(".aws");
        fs::create_dir(&aws).unwrap();
        for bad in [
            aws.as_path(),
            &repo.join("src"),
            &root,
            Path::new("relative"),
        ] {
            assert!(check_folder(&repo, bad, Some(&ws)).is_err(), "{bad:?}");
        }
        fs::create_dir(repo.join("src")).unwrap();
        assert!(check_folder(&repo, &repo.join("src"), Some(&ws)).is_err());
        let inside = check_repo(&repo.join("src")).unwrap_err();
        assert!(inside.contains("inside the git repo"), "{inside}");
    }

    #[test]
    fn a_folder_that_is_not_a_git_repo_is_its_own_only_place() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let notes = root.join("notes");
        fs::create_dir_all(notes.join("sub")).unwrap();
        fs::write(notes.join("a.md"), "a\n").unwrap();
        let ws = WorkspaceId::new(3);

        assert!(!has_git(&notes));
        assert_eq!(check_repo(&notes).unwrap(), notes);
        assert_eq!(check_folder(&notes, &notes, Some(&ws)).unwrap(), notes);
        let picked = picked_folder(&notes, &ws).unwrap();
        assert_eq!(check_folder(&notes, &picked, Some(&ws)).unwrap(), picked);
        for bad in [notes.join("sub"), root.clone(), root.join("notes-wt/ws-4")] {
            assert!(check_folder(&notes, &bad, Some(&ws)).is_err(), "{bad:?}");
        }
        assert!(check_repo(&notes.join("a.md")).is_err(), "a file");
    }

    #[test]
    fn the_record_keeps_what_the_app_wrote() {
        let temp = tempfile::tempdir().unwrap();
        let places = Places::new(temp.path().join("place"));
        let pr = ProjectId::new(1);
        assert!(
            places.project(&pr).is_err(),
            "an unknown project is refused"
        );
        let project = ProjectPlace {
            repo: PathBuf::from("/Users/me/code/app"),
            default_branch: Some("main".into()),
        };
        places.save_project(&pr, &project).unwrap();
        assert_eq!(places.project(&pr).unwrap(), project);
        assert!(
            places
                .save_project(
                    &pr,
                    &ProjectPlace {
                        default_branch: Some("-x".into()),
                        ..project.clone()
                    }
                )
                .is_err()
        );
        // A record from before, with the branch as a plain string.
        fs::write(
            temp.path().join("place/projects/pr-1.json"),
            r#"{"repo":"/Users/me/code/app","default_branch":"main"}"#,
        )
        .unwrap();
        assert_eq!(places.project(&pr).unwrap(), project);
        let ws = WorkspaceId::new(2);
        let place = WsPlace {
            project: pr,
            laptop: PathBuf::from("/Users/me/code/app"),
            host_folder: "/home/me/cyberspace/work/ws-2".into(),
            branch: Some("main".into()),
            code: None,
        };
        places.save_workspace(&ws, &place).unwrap();
        assert_eq!(places.workspaces(), vec![(ws.clone(), place)]);
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&temp.path().join("place/workspaces")), 0o700);
        assert_eq!(mode(&temp.path().join("place/workspaces/ws-2.json")), 0o600);
        places.forget_workspace(&ws);
        assert!(places.workspace(&ws).is_none());
    }
}
