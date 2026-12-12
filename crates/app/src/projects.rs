//! Projects (SPEC 10.2): the preflight you read before a repo is taken in,
//! and the stages that take it in. The laptop drives the stages; deckd
//! keeps the record and tells every window through `project_updated`.
//!
//! Remote mode: Checking, then Seeding (the default branch tip as a tar
//! stream, filtered by the sync rules, into `deck seed-unpack` over ssh),
//! then Ready. Local mode: Checking, then Ready. The deck installs no
//! dependencies (SPEC 9.7).

use std::fs::DirBuilder;
use std::io::{BufWriter, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use deck_gitops::Git;
use deck_proto::projects::check_branch;
use deck_proto::text::clean_line;
use deck_proto::{
    HostInfo, ProjectDraft, ProjectId, ProjectInfo, ProjectStage, ProjectStageSet, Request,
};
use deck_sync::{
    Policy, PolicyOptions, UserSyncConfig, build_policy, runs_on_laptop, scan_secrets,
};
use serde::Serialize;
use serde_json::Value;

use crate::places::{ProjectPlace, check_repo};
use crate::ssh::{self, Input, Tty};
use crate::work::{Ctx, MAX_MESSAGE, Remote, ecosystems, fit, path_text, walk};
use crate::{host, lock};

/// Streaming a large repo to the host can take a while.
const SEED_LIMIT: Duration = Duration::from_secs(3600);
/// A short command on the host.
const SHORT: Duration = Duration::from_secs(30);
/// How long deckd may take to come back as a remote deck.
const RESTART_WAIT: Duration = Duration::from_secs(30);
/// The most examples and hits the preflight lists.
const MAX_EXAMPLES: usize = 50;
const MAX_HITS: usize = 100;
/// The most ignored entries sorted into secrets and dependencies.
const MAX_SORTED: usize = 2000;

/// What `project_preflight` returns.
#[derive(Debug, Serialize)]
pub struct Preflight {
    pub repo: String,
    pub name: String,
    pub default_branch: String,
    /// The tip of the default branch: the commit the seed is made from.
    pub head_commit: String,
    pub existing: Option<ProjectInfo>,
    #[serde(flatten)]
    pub destination: Destination,
}

/// Only a VPS needs a file survey before the user confirms the transfer.
#[derive(Debug, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum Destination {
    Local,
    Remote(Survey),
}

#[derive(Debug, Serialize)]
pub struct Survey {
    /// Files and links that will sync and seed, and their bytes.
    pub files: u64,
    pub bytes: u64,
    pub ecosystems: Vec<String>,
    pub stays_home: StaysHome,
    pub secrets_found: Vec<SecretHit>,
    pub laptop_code: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct StaysHome {
    /// Examples of secret files kept on the laptop.
    pub secrets: Vec<String>,
    /// Examples of dependency, build and cache folders kept on the laptop.
    pub dependencies: Vec<String>,
    /// Every entry the sync rules skip, a skipped folder counting once.
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct SecretHit {
    pub path: String,
    pub line: usize,
    pub rule: String,
}

/// Read the repo on the laptop and say what taking it in means.
pub fn preflight(ctx: &Ctx, repo: &Path) -> Result<Preflight, String> {
    let policy = ctx.remote().map(|_| ctx.policy(repo, repo)).transpose()?;
    let mut report = inspect(repo, policy.as_ref())?;
    // Only a hint: when deckd cannot be asked, setup still finds the project.
    report.existing = ctx
        .call::<Vec<ProjectInfo>>(Request::ProjectList)
        .ok()
        .and_then(|list| list.into_iter().find(|p| Path::new(&p.repo) == repo));
    Ok(report)
}

/// The laptop part of the preflight: no deckd, no network.
fn inspect(repo: &Path, policy: Option<&Policy>) -> Result<Preflight, String> {
    let git = Git::open(repo).map_err(|e| e.to_string())?;
    let default_branch = guess_default_branch(&git)?;
    let head_commit = git
        .commit(&branch_ref(&default_branch))
        .map_err(|e| e.to_string())?;
    let name = repo
        .file_name()
        .map(|n| clean_line(&n.to_string_lossy(), 200))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "repo".into());
    Ok(Preflight {
        repo: path_text(repo)?.to_owned(),
        name,
        default_branch,
        head_commit,
        existing: None,
        destination: match policy {
            Some(policy) => Destination::Remote(survey(repo, policy)),
            None => Destination::Local,
        },
    })
}

fn survey(repo: &Path, policy: &Policy) -> Survey {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut laptop_code = Vec::new();
    let mut skipped: Vec<(String, bool)> = Vec::new();
    let mut count = 0u64;
    walk(repo, policy, |rel, meta, ignored| {
        if ignored {
            count += 1;
            if skipped.len() < MAX_SORTED {
                skipped.push((rel.to_owned(), meta.is_dir()));
            }
        } else if !meta.is_dir() {
            files += 1;
            if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
            }
            if laptop_code.len() < MAX_HITS && runs_on_laptop(rel) {
                laptop_code.push(clean_line(rel, 300));
            }
        }
    });
    let (secrets, dependencies) = sort_skipped(&skipped, policy);
    let secrets_found = scan_secrets(repo, policy)
        .into_iter()
        .take(MAX_HITS)
        .map(|f| SecretHit {
            path: clean_line(&f.path, 300),
            line: f.line,
            rule: f.rule,
        })
        .collect();
    Survey {
        files,
        bytes,
        ecosystems: ecosystems(policy),
        stays_home: StaysHome {
            secrets,
            dependencies,
            count,
        },
        secrets_found,
        laptop_code,
    }
}

/// `main`, `master` or `trunk` when the repo has one, else the branch
/// checked out.
fn guess_default_branch(git: &Git) -> Result<String, String> {
    for name in ["main", "master", "trunk"] {
        if git.commit(&format!("refs/heads/{name}")).is_ok() {
            return Ok(name.to_owned());
        }
    }
    git.current_branch()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            "the repo has no main or master branch and nothing is checked out: name its \
             default branch"
                .to_owned()
        })
}

/// Sort skipped entries into secrets and dependencies (SPEC 9.4, points 2
/// to 4), up to [`MAX_EXAMPLES`] each. The sync rules say why: the same
/// rules are built for an empty copy of the paths, once with only the
/// built-in rules, once with each path as an exception, which names the
/// ones a secret rule holds back. Paths that cannot be exceptions (patterns,
/// odd names) are only counted.
fn sort_skipped(skipped: &[(String, bool)], policy: &Policy) -> (Vec<String>, Vec<String>) {
    let mut secrets = Vec::new();
    let mut dependencies = Vec::new();
    let Ok(shadow) = tempfile::Builder::new()
        .prefix("cyberspace-preflight-")
        .tempdir()
    else {
        return (secrets, dependencies);
    };
    let usable: Vec<&(String, bool)> = skipped.iter().filter(|(rel, _)| exact(rel)).collect();
    for (rel, is_dir) in &usable {
        if *is_dir {
            // Folders must be folders for folder rules like `.aws/` to match.
            let _ = DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(shadow.path().join(rel));
        }
    }
    let built_in = build_policy(shadow.path(), &PolicyOptions::default()).ok();
    let opened = build_policy(
        shadow.path(),
        &PolicyOptions {
            global_excludes: None,
            user: UserSyncConfig {
                ignore: Vec::new(),
                allow: usable.iter().map(|(rel, _)| rel.clone()).collect(),
            },
        },
    )
    .ok();
    for (rel, is_dir) in usable {
        let secret = policy.token_files.contains(rel)
            || opened
                .as_ref()
                .is_some_and(|p| p.allowed_sensitive.contains(rel));
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let dependency = !secret
            && (built_in
                .as_ref()
                .is_some_and(|p| p.is_ignored(rel, *is_dir))
                || (*is_dir
                    && policy
                        .ecosystems
                        .iter()
                        .any(|e| e.patterns().contains(&format!("{name}/").as_str()))));
        let list = if secret {
            &mut secrets
        } else if dependency {
            &mut dependencies
        } else {
            continue;
        };
        if list.len() < MAX_EXAMPLES {
            list.push(clean_line(rel, 300));
        }
    }
    (secrets, dependencies)
}

/// A path the sync rules take as an exact exception.
fn exact(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 4096
        && rel.trim() == rel
        && !rel.chars().any(char::is_control)
        && !rel.contains(['*', '?', '[', ']', '{', '}', '\\'])
        && rel.split('/').all(|p| {
            !p.is_empty() && !matches!(p, "." | ".." | ".git" | ".svn" | ".hg" | ".bzr" | "_darcs")
        })
}

/// A stage that runs on the laptop's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Checking,
    Seeding,
}

impl Step {
    fn stage(self) -> ProjectStage {
        match self {
            Step::Checking => ProjectStage::Checking,
            Step::Seeding => ProjectStage::Seeding,
        }
    }
}

/// Add the project, or take the one this repo already is, and run its
/// stages on a thread of their own. Returns at once. The laptop records
/// the repo you picked and the branch for the seed (SPEC 20.2): later
/// stages read them from there, never from deckd. An answer from deckd
/// that names another folder is refused.
pub fn setup(ctx: &Ctx, repo: &Path, name: &str, branch: &str) -> Result<ProjectInfo, String> {
    check_branch(branch).map_err(|e| e.to_string())?;
    let repo = check_repo(repo)?;
    let list: Vec<ProjectInfo> = ctx.call(Request::ProjectList)?;
    let project: ProjectInfo = match list.into_iter().find(|p| Path::new(&p.repo) == repo) {
        Some(p) => p,
        None => ctx.call(Request::ProjectAdd(ProjectDraft {
            name: name.to_owned(),
            repo: path_text(&repo)?.to_owned(),
            default_branch: branch.to_owned(),
        }))?,
    };
    if Path::new(&project.repo) != repo {
        return Err(format!(
            "deckd answered with project {} in another folder than the one you picked; nothing \
             was taken in",
            project.id
        ));
    }
    let place = ProjectPlace {
        repo,
        default_branch: branch.to_owned(),
    };
    ctx.places.save_project(&project.id, &place)?;
    let from = match project.stage {
        // Local mode has no seed to refresh.
        ProjectStage::Ready if ctx.remote().is_none() => return Ok(project),
        // The default branch may have moved: a new seed.
        ProjectStage::Ready => Step::Seeding,
        ProjectStage::Error => failed_step(ctx, &project.id),
        _ => Step::Checking,
    };
    launch(ctx, project, place, from)
}

/// Run the stages of a failed project again, from the one that failed.
pub fn retry(ctx: &Ctx, id: &ProjectId) -> Result<ProjectInfo, String> {
    let place = ctx.places.project(id)?;
    let project = find(ctx, id)?;
    if project.stage != ProjectStage::Error {
        return Err(format!(
            "{id} did not fail (its stage is {:?}); there is nothing to retry",
            project.stage
        ));
    }
    let from = failed_step(ctx, id);
    launch(ctx, project, place, from)
}

/// Forget the project and delete its seed on the host. deckd refuses
/// while it has workspaces. The repo on the laptop is never touched.
pub fn remove(ctx: &Ctx, id: &ProjectId) -> Result<(), String> {
    let _running = ctx.shared.runs.claim(id.as_str(), "removing the project")?;
    ctx.call_long::<Value>(Request::ProjectRemove {
        project: id.clone(),
    })?;
    lock(&ctx.shared.failed).remove(id.as_str());
    ctx.places.forget_project(id);
    Ok(())
}

pub fn find(ctx: &Ctx, id: &ProjectId) -> Result<ProjectInfo, String> {
    ctx.call::<Vec<ProjectInfo>>(Request::ProjectList)?
        .into_iter()
        .find(|p| p.id == *id)
        .ok_or_else(|| format!("no project {id}"))
}

fn failed_step(ctx: &Ctx, id: &ProjectId) -> Step {
    let failed = lock(&ctx.shared.failed).get(id.as_str()).copied();
    match failed {
        Some(ProjectStage::Seeding) if ctx.remote().is_some() => Step::Seeding,
        _ => Step::Checking,
    }
}

fn launch(
    ctx: &Ctx,
    project: ProjectInfo,
    place: ProjectPlace,
    from: Step,
) -> Result<ProjectInfo, String> {
    let running = ctx
        .shared
        .runs
        .claim(project.id.as_str(), "the project stages")?;
    let work = ctx.clone();
    let p = project.clone();
    thread::Builder::new()
        .name("project-stages".into())
        .spawn(move || {
            let _running = running;
            run(&work, &p, &place, from);
        })
        .map_err(|e| format!("could not start a thread: {e}"))?;
    Ok(project)
}

/// What deckd may hear of a laptop failure: the repo folder and your home
/// folder are named by `<repo>` and `~` (SPEC 20.2).
fn for_deckd(why: &str, repo: &Path) -> String {
    let mut text = why.replace(&repo.display().to_string(), "<repo>");
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        text = text.replace(&home.display().to_string(), "~");
    }
    text
}

/// Run the stages from `from` to Ready. A failure moves the project to
/// Error with the reason, and Retry starts at the failed stage.
fn run(ctx: &Ctx, project: &ProjectInfo, place: &ProjectPlace, from: Step) {
    let id = project.id.as_str();
    match stages(ctx, project, place, from) {
        Ok(()) => {
            lock(&ctx.shared.failed).remove(id);
        }
        Err((step, why)) => {
            lock(&ctx.shared.failed).insert(id.to_owned(), step.stage());
            // When even this fails, the link is down: the next setup or
            // retry finds the project half way and starts it over.
            let _ = set(
                ctx,
                &project.id,
                ProjectStage::Error,
                Some(fit(&for_deckd(&why, &place.repo), MAX_MESSAGE)),
                None,
                None,
            );
        }
    }
}

fn stages(
    ctx: &Ctx,
    project: &ProjectInfo,
    place: &ProjectPlace,
    from: Step,
) -> Result<(), (Step, String)> {
    let id = &project.id;
    let fail = |step: Step| move |why: String| (step, why);
    // A stage left half done, when the app stopped, goes on through Error.
    if !matches!(
        project.stage,
        ProjectStage::Added | ProjectStage::Error | ProjectStage::Ready
    ) {
        let why = format!("the app stopped during {:?}", project.stage);
        set(ctx, id, ProjectStage::Error, Some(why), None, None).map_err(fail(from))?;
    }
    let repo = place.repo.as_path();
    let mut step = from;
    let mut found = None;
    if step == Step::Checking {
        set(ctx, id, ProjectStage::Checking, None, None, None).map_err(fail(step))?;
        found = Some(check(ctx, place).map_err(fail(step))?);
    }
    let mut seed_commit = None;
    if let Some(remote) = ctx.remote() {
        step = Step::Seeding;
        set(ctx, id, ProjectStage::Seeding, None, None, found.take()).map_err(fail(step))?;
        let policy = ctx.policy(repo, repo).map_err(fail(step))?;
        seed_commit = Some(seed(remote, id, place, &policy).map_err(fail(step))?);
    }
    set(ctx, id, ProjectStage::Ready, None, seed_commit, found).map_err(fail(step))?;
    Ok(())
}

fn set(
    ctx: &Ctx,
    id: &ProjectId,
    stage: ProjectStage,
    error: Option<String>,
    seed_commit: Option<String>,
    ecosystems: Option<Vec<String>>,
) -> Result<ProjectInfo, String> {
    ctx.call(Request::ProjectStage(ProjectStageSet {
        project: id.clone(),
        stage,
        error,
        seed_commit,
        ecosystems,
    }))
}

/// Both modes need the repo and its default branch. Only a VPS needs
/// sync rules, Mutagen and a remote deck.
fn check(ctx: &Ctx, place: &ProjectPlace) -> Result<Vec<String>, String> {
    let repo = check_repo(&place.repo)?;
    let git = Git::open(&repo).map_err(|e| e.to_string())?;
    git.commit(&branch_ref(&place.default_branch))
        .map_err(|e| {
            format!(
                "the default branch {}: {e}",
                clean_line(&place.default_branch, 100)
            )
        })?;
    let Some(remote) = ctx.remote() else {
        return Ok(Vec::new());
    };
    let policy = ctx.policy(&repo, &repo)?;
    remote.sync_host.as_ref().map_err(Clone::clone)?;
    ctx.mutagen()?;
    remote_host_mode(ctx, remote)?;
    Ok(ecosystems(&policy))
}

/// deckd keeps seeds only as a remote deck (`[host] remote = true` in its
/// config). Set it with `deck host-mode remote` and restart deckd, which
/// reads it only when it starts; the link starts it again.
fn remote_host_mode(ctx: &Ctx, remote: &Remote) -> Result<(), String> {
    let info: HostInfo = ctx.call(Request::HostInfo)?;
    if info.remote {
        return Ok(());
    }
    let deck = remote.deck.as_str();
    for argv in [[deck, "host-mode", "remote"].as_slice(), &[deck, "stop"]] {
        host::must(&remote.target, argv, Input::Nothing, true, SHORT)?;
    }
    ctx.link.restart();
    let end = Instant::now() + RESTART_WAIT;
    loop {
        if ctx
            .call::<HostInfo>(Request::HostInfo)
            .is_ok_and(|info| info.remote)
        {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(format!(
                "deckd on {} did not come back as a remote deck after `deck host-mode remote`",
                remote.target.host
            ));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// The full name of a local branch, so a seed never reads a tag, a remote
/// branch or a revision expression.
fn branch_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

/// Seeding: stream the default branch tip, minus what never syncs, into
/// `deck seed-unpack` on the host. Returns the commit. Only
/// `refs/heads/<branch>` of the recorded repo is read.
fn seed(
    remote: &Remote,
    id: &ProjectId,
    place: &ProjectPlace,
    policy: &Policy,
) -> Result<String, String> {
    check_branch(&place.default_branch).map_err(|e| e.to_string())?;
    let git = Git::open(&check_repo(&place.repo)?).map_err(|e| e.to_string())?;
    let commit = git
        .commit(&branch_ref(&place.default_branch))
        .map_err(|e| e.to_string())?;
    let argv = [
        remote.deck.as_str(),
        "seed-unpack",
        "--project",
        id.as_str(),
        "--commit",
        commit.as_str(),
    ];
    let command = remote.target.command(Tty::No, &argv)?;
    let (ran, sent) = ssh::run_feeding(command, SEED_LIMIT, |stdin| {
        let mut out = BufWriter::with_capacity(256 * 1024, stdin);
        let summary = git
            .seed_archive(&commit, |p, d| !policy.is_ignored(p, d), &mut out)
            .map_err(|e| e.to_string())?;
        out.flush()
            .map_err(|e| format!("could not send the seed: {e}"))?;
        Ok(summary)
    })?;
    let host = &remote.target.host;
    match ran.code {
        Some(0) => sent.map(|_| commit),
        Some(255) => Err(ssh::explain(host, &ran.stderr)),
        code => {
            let said = ran
                .stderr
                .lines()
                .map(|l| clean_line(l, 300))
                .rfind(|l| !l.is_empty())
                .unwrap_or_else(|| {
                    code.map_or_else(
                        || "stopped by a signal".into(),
                        |c| format!("exit code {c}"),
                    )
                });
            Err(format!("deck seed-unpack failed on {host}: {said}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn preflight_keeps_secrets_and_dependencies_home_and_finds_what_to_warn_about() {
        let temp = tempfile::tempdir().unwrap();
        let repo = fs::canonicalize(temp.path()).unwrap().join("shop");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        write(&repo, "package.json", "{\"name\":\"shop\"}\n");
        write(&repo, "package-lock.json", "{}\n");
        write(&repo, "src/aws.js", "const key = 'AKIAIOSFODNN7EXAMPLE';\n");
        write(&repo, ".husky/pre-commit", "npm test\n");
        write(&repo, ".env", "TOKEN=real\n");
        write(&repo, ".env.example", "TOKEN=\n");
        write(
            &repo,
            "node_modules/left-pad/index.js",
            "module.exports = 1;\n",
        );
        git(
            &repo,
            &["add", "package.json", "package-lock.json", "src", ".husky"],
        );
        git(&repo, &["commit", "-q", "-m", "first"]);

        let policy = build_policy(&repo, &PolicyOptions::default()).unwrap();
        let preflight = inspect(&repo, Some(&policy)).unwrap();
        assert_eq!(preflight.name, "shop");
        assert_eq!(preflight.default_branch, "main");
        assert_eq!(preflight.head_commit.len(), 40);
        assert!(preflight.existing.is_none());
        let wire = serde_json::to_value(&preflight).unwrap();
        assert_eq!(wire["mode"], "remote");
        assert_eq!(wire["stays_home"]["count"], 2);
        let Destination::Remote(report) = preflight.destination else {
            panic!("expected the VPS survey");
        };
        assert_eq!(report.ecosystems, ["node"]);
        // package.json, the lockfile, src/aws.js, the hook and the template.
        assert_eq!(report.files, 5, "{report:?}");
        assert_eq!(report.stays_home.secrets, [".env"], "{report:?}");
        assert_eq!(
            report.stays_home.dependencies,
            ["node_modules"],
            "{report:?}"
        );
        assert_eq!(report.stays_home.count, 2);
        assert_eq!(report.secrets_found.len(), 1, "{report:?}");
        assert_eq!(report.secrets_found[0].path, "src/aws.js");
        assert_eq!(report.secrets_found[0].line, 1);
        assert_eq!(report.secrets_found[0].rule, "aws-access-key");
        assert_eq!(report.laptop_code, ["package.json", ".husky/pre-commit"]);
    }

    #[test]
    fn local_projects_ignore_invalid_vps_rules_and_need_no_mutagen() {
        use crate::config::RepoSync;
        use crate::places::Places;
        use crate::work::{Where, testing};

        let tmp = tempfile::tempdir().unwrap();
        let repo = testing::repo(&tmp.path().join("shop"));
        let mut ctx = testing::ctx(
            testing::link(),
            Where::Local,
            Err("no Mutagen".into()),
            Places::new(tmp.path().join("record")),
        );
        ctx.sync_rules.push(RepoSync {
            repo: repo.clone(),
            rules: UserSyncConfig {
                allow: vec!["*.pem".into()],
                ..UserSyncConfig::default()
            },
        });
        assert!(ctx.policy(&repo, &repo).is_err());
        let report = preflight(&ctx, &repo).unwrap();
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(wire["mode"], "local");
        assert_eq!(wire["default_branch"], "main");
        assert!(wire.get("stays_home").is_none());
        let mut place = ProjectPlace {
            repo,
            default_branch: report.default_branch,
        };
        assert!(check(&ctx, &place).unwrap().is_empty());
        place.default_branch = "missing".into();
        assert!(check(&ctx, &place).unwrap_err().contains("missing"));
    }

    #[test]
    fn the_checked_out_branch_is_the_default_without_main_or_master() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "develop"]);
        write(repo, "a.txt", "a\n");
        git(repo, &["add", "a.txt"]);
        git(repo, &["commit", "-q", "-m", "first"]);
        let git_repo = Git::open(repo).unwrap();
        assert_eq!(guess_default_branch(&git_repo).unwrap(), "develop");
        git(repo, &["branch", "master"]);
        assert_eq!(guess_default_branch(&git_repo).unwrap(), "master");
    }
}
