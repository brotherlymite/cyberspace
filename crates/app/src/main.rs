//! Cyberspace: the window around deckd (SPEC 6, 13, 22). The core here keeps
//! the link to deckd, runs the live terminals and does laptop git. The
//! webview only reaches it through the commands below.
//!
//! Webview limits (`tauri.conf.json`, `capabilities/default.json`):
//! - Only the commands in `build.rs` exist for the page, and the main window
//!   may only call those, listen to events and read window facts. No shell,
//!   file or http plugins. `open_url` and `pane_sign_in` hand one checked
//!   https link to the system opener as argv, for a sign-in page.
//!   `clipboard_write` puts text on the clipboard; nothing here reads it.
//! - The CSP allows nothing from the network. `style-src` has
//!   `'unsafe-inline'` because xterm.js writes `<style>` elements and style
//!   attributes for its cells. Tauri's style nonce is turned off
//!   (`dangerousDisableAssetCspModification: ["style-src"]`), since a nonce
//!   would make browsers ignore `'unsafe-inline'`. Scripts stay `'self'` only.
//! - Voice (SPEC 16.4): the webview's WebRTC peer talks to OpenAI directly,
//!   but its SDP goes through `deck_call` to deckd, which starts the call
//!   with its own ChatGPT sign-in, so `connect-src` stays closed (ICE and media
//!   are not fetches). `media-src` adds `mediastream:` and `blob:` for the
//!   reply's `<audio>` element; both come only from the page's own scripts.
//!   `Info.plist` holds the microphone purpose, which the dev build embeds
//!   and the bundle merges; wry grants the webview's media capture request,
//!   and macOS asks you once.

mod check;
mod clipboard;
mod config;
mod deckbin;
mod host;
mod link;
mod loginpath;
mod opener;
mod places;
mod projects;
mod repos;
#[cfg(test)]
mod rig;
mod ssh;
mod syncmon;
mod term;
mod work;
mod workspaces;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use deck_proto::{
    EventFrame, ProjectId, ProjectInfo, Request, SignInLink, TaskId, WorkspaceId, WorkspaceInfo,
};
use deck_sync::{HostKey, Mutagen};
use serde::Serialize;
use serde_json::Value;
use tauri::ipc::Channel;
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::config::{Mode, Settings};
use crate::link::{Launch, Link, LinkStatus, Sink};
use crate::repos::RepoStatus;
use crate::ssh::{Host, RemotePath, Target, Tty};
use crate::syncmon::Keep;
use crate::term::{Output, TermMsg, Terminals};
use crate::work::{Ctx, Events, Shared};
use crate::workspaces::Removed;

/// Lock a mutex. A panic in another thread does not make the data unusable
/// here, so a poisoned lock is taken as it is.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct App {
    link: Arc<Link>,
    terms: Arc<Terminals>,
    /// The shared ssh connections of remote terminals.
    slots: Arc<ssh::Slots>,
    home: PathBuf,
    shared: Arc<Shared>,
    events: Arc<dyn Events>,
    /// Set while the deck is taken off the host or its state is restored,
    /// so the link does not start a deckd there meanwhile.
    link_held: Arc<AtomicBool>,
}

/// Run one project, workspace or sync command off the main thread and the
/// async workers, with a context made from the settings as they are now
/// (making it may wait for the login PATH).
async fn with_ctx<T, F>(app: &App, work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&Ctx) -> Result<T, String> + Send + 'static,
{
    let home = app.home.clone();
    let (link, shared, events) = (
        Arc::clone(&app.link),
        Arc::clone(&app.shared),
        Arc::clone(&app.events),
    );
    blocking(move || work(&Ctx::from_settings(&home, &link, &shared, &events)?)).await
}

/// Sends project, workspace and sync news to the window.
struct WindowEvents(AppHandle);

impl Events for WindowEvents {
    fn emit(&self, name: &str, payload: Value) {
        // Fails only while the app shuts down.
        let _ = self.0.emit(name, payload);
    }
}

/// Sends link news to the window.
struct WindowSink(AppHandle);

impl Sink for WindowSink {
    fn event(&self, frame: &EventFrame) {
        // Fails only while the app shuts down.
        let _ = self.0.emit("deck://event", frame);
    }

    fn link(&self, status: &LinkStatus) {
        let _ = self.0.emit("deck://link", status);
    }
}

impl Output for Channel<TermMsg> {
    fn send(&self, msg: TermMsg) -> bool {
        Channel::send(self, msg).is_ok()
    }
}

/// A remote terminal's output, which holds its place on a shared ssh
/// connection until the terminal's output ends.
struct InSlot<O> {
    out: O,
    _lease: ssh::Lease,
}

impl<O: Output> Output for InSlot<O> {
    fn send(&self, msg: TermMsg) -> bool {
        self.out.send(msg)
    }
}

/// Run slow work off the main thread and the async workers.
async fn blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| format!("the work stopped: {e}"))?
}

/// Where deckd and the panes run, from the settings (SPEC 7).
enum Place {
    Local,
    Remote { target: Target, deck: RemotePath },
}

/// How to reach `host`, with the shared-connection folder made.
fn target(home: &Path, host: Host, config: Option<PathBuf>) -> Result<Target, String> {
    Ok(Target::new(
        host,
        config,
        ssh::control_dir(&ssh::deck_home(home))?,
    ))
}

fn place(home: &Path) -> Result<Place, String> {
    match config::load(home)?.active_remote() {
        None => Ok(Place::Local),
        Some(remote) => Ok(Place::Remote {
            target: target(home, remote.host.clone(), remote.ssh_config.clone())?,
            deck: remote.deck.clone(),
        }),
    }
}

/// The host in the settings, in either mode: the setup installs on it
/// before it switches to remote mode.
fn settings_host(home: &Path) -> Result<(Target, RemotePath, Mode), String> {
    let config = config::load(home)?;
    let remote = config
        .remote
        .ok_or_else(|| "no host is set: save one in the settings first".to_owned())?;
    let target = target(home, remote.host, remote.ssh_config)?;
    Ok((target, remote.deck, config.mode))
}

/// Mutagen with the deck's ssh wrapper, for a pause; `None` when Mutagen is
/// not installed, so no session can run.
fn pausing_mutagen(home: &Path) -> Result<Option<Mutagen>, String> {
    if work::mutagen_binary().is_none() {
        return Ok(None);
    }
    work::find_mutagen(home).map(Some)
}

/// Pause every sync session of the host `target` reaches, before its
/// workdirs or the deck's state there change under them (Uninstall,
/// Restore). Only a pause, never a flush; resume a workspace's session from
/// the inspector afterwards.
fn pause_host(home: &Path, target: &Target) -> Result<(), String> {
    let Some(mutagen) = pausing_mutagen(home)? else {
        return Ok(());
    };
    let host = HostKey::of(target.host.dest());
    work::pause_where(&mutagen, |s| s.made_for(&host))
        .map(drop)
        .map_err(|e| format!("{e}, so nothing on {} was changed", target.host))
}

/// An optional text from the window: missing and blank are the same.
fn given(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn project_id(raw: &str) -> Result<ProjectId, String> {
    ProjectId::try_from(raw).map_err(|e| e.to_string())
}

fn workspace_id(raw: &str) -> Result<WorkspaceId, String> {
    WorkspaceId::try_from(raw).map_err(|e| e.to_string())
}

/// Forward one request to deckd. `req` is a `deck_proto::Request` in its
/// wire form, such as `{"cmd":"snapshot"}`.
#[tauri::command]
async fn deck_call(app: State<'_, App>, req: Value) -> Result<Value, String> {
    let req = check::request(req)?;
    let limit = call_limit(&req);
    let link = Arc::clone(&app.link);
    blocking(move || link.call_within(req, limit)).await
}

/// How long the window waits for deckd's answer. A manager turn answers once
/// the model is done (deckd stops it after 5 minutes); an approval may
/// prepare a workspace; a voice call, a secret (`!program` runs up to 10 s),
/// a Telegram test and the sign-in commands wait on another program or the
/// network.
fn call_limit(req: &Request) -> Duration {
    match req {
        Request::ManagerSend { .. } => Duration::from_secs(330),
        Request::PendingApprove { .. } | Request::PendingReject { .. } => Duration::from_secs(120),
        Request::VoiceStart { .. }
        | Request::ManagerLoginProviders
        | Request::ManagerLogin { .. }
        | Request::ManagerLogout { .. } => Duration::from_secs(60),
        Request::SecretSet { .. } | Request::TelegramTest => Duration::from_secs(30),
        // deckd waits up to 20 s for the agent's answer.
        Request::PaneVoiceStart { .. } => Duration::from_secs(30),
        _ => link::CALL_TIMEOUT,
    }
}

/// Open the manager's sign-in page in your browser. Only https links on the
/// ChatGPT sign-in hosts (`check::https_url`), run as argv with the system
/// opener.
#[tauri::command]
async fn open_url(url: String) -> Result<(), String> {
    check::https_url(&url)?;
    blocking(move || opener::open(&url)).await
}

/// Open the sign-in page a program in a pane on the VPS asked for, after a
/// click. `SignInLink` takes only known pages (SPEC 11.6).
#[tauri::command]
async fn pane_sign_in(link: String) -> Result<(), String> {
    let link = SignInLink::try_from(link).map_err(|e| e.to_string())?;
    blocking(move || opener::open(link.as_str())).await
}

/// Put text you copied in a terminal on the laptop's clipboard.
#[tauri::command]
async fn clipboard_write(app: AppHandle, text: String) -> Result<(), String> {
    let text = clipboard::checked(&text)?;
    blocking(move || clipboard::write(&app, text)).await
}

#[tauri::command]
fn link_state(app: State<'_, App>) -> Result<LinkStatus, String> {
    Ok(app.link.status())
}

#[tauri::command]
async fn term_open(
    app: State<'_, App>,
    pane: String,
    cols: u16,
    rows: u16,
    on_data: Channel<TermMsg>,
) -> Result<u32, String> {
    let pane = check::pane(&pane)?;
    check::term_size(cols, rows)?;
    let terms = Arc::clone(&app.terms);
    let slots = Arc::clone(&app.slots);
    let home = app.home.clone();
    blocking(move || {
        let path = &loginpath::get().path;
        let args = term::attach_args(&pane);
        match place(&home)? {
            Place::Local => {
                let deck = deckbin::locate()?;
                terms.open(&deck, &args, path, cols, rows, on_data)
            }
            Place::Remote { target, deck } => {
                let [verb, pane] = args;
                let lease = slots.take();
                let argv = target
                    .in_slot(&lease)
                    .argv(Tty::Force, &[deck.as_str(), verb, pane])?;
                let out = InSlot {
                    out: on_data,
                    _lease: lease,
                };
                terms.open(&ssh::program(), &argv, path, cols, rows, out)
            }
        }
    })
    .await
}

/// Typed input. A sync command: it runs on the main thread in the order the
/// window sent it, and only hands the bytes to the terminal's writer thread.
#[tauri::command]
fn term_write(
    app: State<'_, App>,
    term: u32,
    data: String,
    binary: Option<bool>,
) -> Result<(), String> {
    let bytes = check::term_input(data, binary.unwrap_or(false))?;
    app.terms.write(term, bytes)
}

#[tauri::command]
fn term_resize(app: State<'_, App>, term: u32, cols: u16, rows: u16) -> Result<(), String> {
    check::term_size(cols, rows)?;
    app.terms.resize(term, cols, rows)
}

#[tauri::command]
fn term_close(app: State<'_, App>, term: u32) -> Result<(), String> {
    app.terms.close(term)
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FolderAction {
    Pick,
    Remove { path: String },
}

/// Only the native picker can add paths. Removing a path never deletes files.
/// A cancelled picker leaves the config and the launcher's cached scan alone.
#[tauri::command]
async fn repo_folders(
    app: State<'_, App>,
    action: FolderAction,
) -> Result<Option<Vec<PathBuf>>, String> {
    use config::FolderChange;
    let home = app.home.clone();
    blocking(move || {
        let change = match action {
            FolderAction::Pick => {
                let Some(paths) = rfd::FileDialog::new()
                    .set_title("Choose folders with Git repositories")
                    .pick_folders()
                else {
                    return Ok(None);
                };
                FolderChange::Add(paths)
            }
            FolderAction::Remove { path } => FolderChange::Remove(path),
        };
        config::repo_folders(&home, change).map(Some)
    })
    .await
}

#[tauri::command]
async fn repos_scan(app: State<'_, App>) -> Result<repos::RepoScan, String> {
    let home = app.home.clone();
    blocking(move || repos::scan(&home, config::load(&home)?.scan)).await
}

#[tauri::command]
async fn repo_status(path: String) -> Result<RepoStatus, String> {
    blocking(move || repos::status(&check::project_dir(&path)?)).await
}

/// What taking `repo` in as a project means (SPEC 10.2, Checking). Reads
/// the laptop repo only.
#[tauri::command]
async fn project_preflight(
    app: State<'_, App>,
    repo: String,
) -> Result<projects::Preflight, String> {
    with_ctx(&app, move |ctx| {
        projects::preflight(ctx, &check::project_dir(&repo)?)
    })
    .await
}

/// Add the project (or take the one the repo is) and run its stages in
/// the background; progress comes as deckd `project_updated` events.
#[tauri::command]
async fn project_setup(
    app: State<'_, App>,
    repo: String,
    name: String,
    default_branch: Option<String>,
) -> Result<ProjectInfo, String> {
    with_ctx(&app, move |ctx| {
        let repo = check::project_dir(&repo)?;
        let name = check::title(&name)?;
        projects::setup(ctx, &repo, &name, given(default_branch).as_deref())
    })
    .await
}

#[tauri::command]
async fn project_retry(app: State<'_, App>, project: String) -> Result<ProjectInfo, String> {
    with_ctx(&app, move |ctx| {
        projects::retry(ctx, &project_id(&project)?)
    })
    .await
}

/// Stop the stages that run for `project` (a stuck seed, for one). A
/// project left in Checking or Seeding with nothing running, as after the
/// app stopped, goes to Error, so Retry can start it again.
#[tauri::command]
async fn project_cancel(app: State<'_, App>, project: String) -> Result<ProjectInfo, String> {
    with_ctx(&app, move |ctx| {
        projects::cancel(ctx, &project_id(&project)?)
    })
    .await
}

#[tauri::command]
async fn project_remove(app: State<'_, App>, project: String) -> Result<(), String> {
    with_ctx(&app, move |ctx| {
        projects::remove(ctx, &project_id(&project)?)
    })
    .await
}

/// Run the stages of a new workspace; returns when it is ready. Progress
/// comes as `workspace_stage` events.
#[tauri::command]
async fn workspace_start(
    app: State<'_, App>,
    project: String,
    place: Value,
    task: Option<String>,
) -> Result<WorkspaceInfo, String> {
    with_ctx(&app, move |ctx| {
        let project = project_id(&project)?;
        let place = workspaces::Place::parse(place)?;
        let task = given(task)
            .map(|t| TaskId::try_from(t).map_err(|e| e.to_string()))
            .transpose()?;
        workspaces::start(ctx, &project, &place, task.as_ref())
    })
    .await
}

#[tauri::command]
async fn workspace_remove(app: State<'_, App>, workspace: String) -> Result<Removed, String> {
    with_ctx(&app, move |ctx| {
        workspaces::remove(ctx, &workspace_id(&workspace)?)
    })
    .await
}

#[tauri::command]
fn sync_status(app: State<'_, App>) -> Vec<syncmon::Status> {
    syncmon::status(&app.shared.sync)
}

#[tauri::command]
async fn sync_resolve(
    app: State<'_, App>,
    workspace: String,
    path: String,
    keep: Keep,
) -> Result<(), String> {
    with_ctx(&app, move |ctx| {
        syncmon::settle(ctx, &workspace_id(&workspace)?, &path, keep).map(drop)
    })
    .await
}

/// Rebuild the sync of a workspace. `folder` is the laptop folder the
/// window named in its question: the deck refuses when it would use
/// another one.
#[tauri::command]
async fn sync_rebuild(
    app: State<'_, App>,
    workspace: String,
    folder: String,
) -> Result<(), String> {
    with_ctx(&app, move |ctx| {
        syncmon::rebuild_sync(ctx, &workspace_id(&workspace)?, &folder).map(drop)
    })
    .await
}

#[tauri::command]
async fn sync_pause(app: State<'_, App>, workspace: String) -> Result<(), String> {
    with_ctx(&app, move |ctx| {
        syncmon::pause(ctx, &workspace_id(&workspace)?).map(drop)
    })
    .await
}

#[tauri::command]
async fn sync_resume(app: State<'_, App>, workspace: String) -> Result<(), String> {
    with_ctx(&app, move |ctx| {
        syncmon::resume(ctx, &workspace_id(&workspace)?).map(drop)
    })
    .await
}

/// Remove old sync: end the sessions of a workspace id made for another
/// host or other folders, with no flush first.
#[tauri::command]
async fn sync_remove_old(app: State<'_, App>, workspace: String) -> Result<(), String> {
    with_ctx(&app, move |ctx| {
        syncmon::remove_old(ctx, &workspace_id(&workspace)?).map(drop)
    })
    .await
}

#[derive(Serialize)]
struct AppInfo {
    version: &'static str,
    mode: Mode,
    /// The ssh host in remote mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    /// The `deck` program the link runs: on the laptop, or the path on the
    /// host in remote mode. Empty when none was found on the laptop.
    deck: String,
    home: String,
    /// Saved paths only. Starting the app does not read these folders.
    repo_folders: Vec<PathBuf>,
    /// Settings can show a missing tool without running it at startup.
    mutagen_installed: bool,
}

#[tauri::command]
async fn app_info(app: State<'_, App>) -> Result<AppInfo, String> {
    let home = app.home.clone();
    // Off the UI thread: finding `deck` may wait for the login PATH.
    blocking(move || {
        let config = config::load(&home)?;
        let (host, deck) = match config.active_remote() {
            Some(remote) => (
                Some(remote.host.to_string()),
                remote.deck.as_str().to_owned(),
            ),
            None => (
                None,
                deckbin::locate()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
        };
        Ok(AppInfo {
            version: deck_proto::VERSION,
            mode: config.mode,
            host,
            deck,
            home: home.display().to_string(),
            repo_folders: config.scan,
            mutagen_installed: work::mutagen_binary().is_some(),
        })
    })
    .await
}

#[tauri::command]
async fn settings_get(app: State<'_, App>) -> Result<Settings, String> {
    let home = app.home.clone();
    blocking(move || config::settings(&home)).await
}

/// Save the mode and the host. First the sync sessions of every other host
/// pause (all of them for local mode), never flushed: a host you leave gets
/// nothing more from the laptop, and the laptop folders keep their work.
/// When they cannot pause, nothing is saved. Then open terminals close and
/// the link starts again, so both follow the new settings.
#[tauri::command]
async fn settings_set(
    app: State<'_, App>,
    mode: Mode,
    host: Option<String>,
    ssh_config: Option<String>,
    deck: Option<String>,
) -> Result<Settings, String> {
    let home = app.home.clone();
    let saved = blocking(move || {
        let draft = config::draft(
            &home,
            mode,
            given(host).as_deref(),
            given(ssh_config).as_deref(),
            given(deck).as_deref(),
        )?;
        // Every session that no workspace of the new place owns pauses.
        if let Some(mutagen) = pausing_mutagen(&home)? {
            let places = places::Places::new(work::place_dir(&home, &draft.config));
            let next = work::sync_dest(&draft.config);
            syncmon::pause_strays(&mutagen, &places, next.as_deref())
                .map_err(|e| format!("{e}, so the settings were not changed"))?;
        }
        draft.write(&home)
    })
    .await?;
    app.terms.close_all();
    app.link.restart();
    Ok(saved)
}

/// Test a host before it is saved: `uname -sm`, `tmux -V`, `<deck>
/// --version`, the root folder, and on Linux the package manager and the
/// service, over ssh (SPEC 19, steps 2 and 3).
#[tauri::command]
async fn host_test(
    app: State<'_, App>,
    host: String,
    ssh_config: Option<String>,
    deck: Option<String>,
) -> Result<host::Report, String> {
    let home = app.home.clone();
    blocking(move || {
        let host = Host::parse(host.trim())?;
        let config = given(ssh_config)
            .map(|c| config::expand(&c, &home, "ssh_config"))
            .transpose()?;
        let deck = given(deck)
            .map(|d| RemotePath::parse(&d))
            .transpose()?
            .unwrap_or_default();
        Ok(host::test(&target(&home, host, config)?, &deck))
    })
    .await
}

/// Copy `deck` to the host in the settings. Returns the version it reports.
/// A deck saved at the old `.local/bin/deck` moves into the root folder,
/// and the settings then name the new path.
#[tauri::command]
async fn host_install_deck(app: State<'_, App>) -> Result<String, String> {
    let home = app.home.clone();
    let (version, mode, moved) = blocking(move || {
        let (target, saved, mode) = settings_host(&home)?;
        let platform = host::platform(&target)?;
        let binary = host::pick_binary(
            platform,
            host::Platform::laptop(),
            &host::host_bin_dir()?,
            deckbin::locate,
        )?;
        let deck = host::install_target(&saved);
        let version = host::install_deck(&target, &deck, platform, &binary)?;
        let moved = deck != saved;
        if moved {
            config::save_deck(&home, &deck)?;
        }
        Ok((version, mode, moved))
    })
    .await?;
    // Terminals still run the old program; they follow the new path.
    if moved {
        app.terms.close_all();
    }
    // A link that failed for want of deck can come up now.
    if mode == Mode::Remote {
        app.link.restart();
    }
    Ok(version)
}

/// Run `deck serve` on the host in the settings as a systemd user unit
/// (Linux hosts). Returns the linger command for you to run there.
#[tauri::command]
async fn host_install_service(app: State<'_, App>) -> Result<host::Service, String> {
    let home = app.home.clone();
    blocking(move || {
        let (target, deck, _) = settings_host(&home)?;
        host::install_service(&target, &deck)
    })
    .await
}

/// A terminal on the host in the settings, for setup work that needs your
/// sudo password before the deck runs there: `ssh -tt host sudo …`, each
/// command of the preset in turn in one local PTY. Returns a terminal id;
/// its output and end come like those of `term_open`.
#[tauri::command]
async fn host_terminal(
    app: State<'_, App>,
    preset: host::Preset,
    cols: u16,
    rows: u16,
    on_data: Channel<TermMsg>,
) -> Result<u32, String> {
    check::term_size(cols, rows)?;
    let terms = Arc::clone(&app.terms);
    let slots = Arc::clone(&app.slots);
    let home = app.home.clone();
    blocking(move || {
        let (target, _, _) = settings_host(&home)?;
        let commands = match preset {
            host::Preset::SystemBasics => {
                let pm = host::package_manager(&target)?.ok_or_else(|| {
                    format!(
                        "{} has none of apt-get, dnf, yum or apk. Install tmux and curl there \
                         by hand",
                        target.host
                    )
                })?;
                pm.basics(host::is_root(&target)?)
            }
        };
        let lease = slots.take();
        let on = target.in_slot(&lease);
        let steps = commands
            .iter()
            .map(|argv| {
                Ok(term::Step {
                    args: on
                        .argv(Tty::Force, argv)?
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    shown: Some(format!("{}   (on {})", argv.join(" "), target.host)),
                })
            })
            .collect::<Result<_, String>>()?;
        let path = &loginpath::get().path;
        let out = InSlot {
            out: on_data,
            _lease: lease,
        };
        terms.open_steps(&ssh::program(), steps, path, cols, rows, out)
    })
    .await
}

/// A plain terminal on the laptop in remote mode: your login shell
/// (`$SHELL -l`) in a local PTY, in your home folder, with the login PATH.
/// There is no tmux on the laptop to keep it, so it ends with the app; the
/// window keeps its tile and starts a new shell there at its next start.
/// Returns a terminal id; its output and end come like those of `term_open`.
#[tauri::command]
async fn local_terminal(
    app: State<'_, App>,
    cols: u16,
    rows: u16,
    on_data: Channel<TermMsg>,
) -> Result<u32, String> {
    check::term_size(cols, rows)?;
    let terms = Arc::clone(&app.terms);
    blocking(move || {
        let path = &loginpath::get().path;
        let shell = loginpath::shell();
        terms.open(&shell, &term::LOGIN_SHELL_ARGS, path, cols, rows, on_data)
    })
    .await
}

/// Take the deck off the host in the settings: its service, its root
/// folder, and Mutagen's `~/.mutagen` when `remove_mutagen` holds. Panes
/// still running there stop it before anything changes (`deck` refuses
/// them too); close them first. The sync sessions of that host pause first,
/// so a half-deleted workdir never reaches the laptop. The settings stay;
/// the link then says that deck is not installed.
#[tauri::command]
async fn host_uninstall(app: State<'_, App>, remove_mutagen: bool) -> Result<(), String> {
    let home = app.home.clone();
    let link = Arc::clone(&app.link);
    let (target, deck, mode) = blocking(move || {
        let (target, deck, mode) = settings_host(&home)?;
        // Only a remote link reaches the host's deckd; a down link leaves
        // the check to `deck uninstall`.
        if mode == Mode::Remote {
            if let Ok(snap) = link.call(deck_proto::Request::Snapshot) {
                let panes = snap["panes"].as_array().map_or(0, Vec::len);
                if panes > 0 {
                    return Err(format!(
                        "{panes} panes still run on {}: close them first",
                        target.host
                    ));
                }
            }
        }
        pause_host(&home, &target)?;
        Ok((target, deck, mode))
    })
    .await?;
    let remote = mode == Mode::Remote;
    if remote {
        app.link_held.store(true, Ordering::SeqCst);
        app.terms.close_all();
        app.link.restart();
    }
    let done = blocking(move || host::uninstall(&target, &deck, remove_mutagen)).await;
    if remote {
        app.link_held.store(false, Ordering::SeqCst);
        app.link.restart();
    }
    done
}

/// Save the deck's state on the host in the settings to this laptop (SPEC
/// 19): tasks, schedules, manager history, settings and secrets, as a file
/// in `~/.cyberspace/backups`. Returns its name and size.
#[tauri::command]
async fn host_backup(app: State<'_, App>) -> Result<host::SavedBackup, String> {
    let home = app.home.clone();
    blocking(move || {
        let (target, deck, _) = settings_host(&home)?;
        host::backup(&target, &deck, &host::backups_dir(&home))
    })
    .await
}

/// The backups on this laptop, newest first.
#[tauri::command]
async fn host_backups(app: State<'_, App>) -> Result<Vec<host::BackupFile>, String> {
    let home = app.home.clone();
    blocking(move || host::list_backups(&host::backups_dir(&home))).await
}

/// Put the backup `name` (one `host_backups` lists) in place of the deck's
/// state on the host in the settings. deckd there stops, and the old state
/// stays in a before-restore folder on the host. The sync sessions of that
/// host pause first, since the restored workspaces may name other folders.
/// In remote mode the link waits meanwhile, then starts deckd again.
/// Returns what deck said.
#[tauri::command]
async fn host_restore(app: State<'_, App>, name: String) -> Result<String, String> {
    let home = app.home.clone();
    let (target, deck, mode, file) = blocking(move || {
        let file = host::backup_file(&host::backups_dir(&home), &name)?;
        let (target, deck, mode) = settings_host(&home)?;
        pause_host(&home, &target)?;
        Ok((target, deck, mode, file))
    })
    .await?;
    let remote = mode == Mode::Remote;
    if remote {
        app.link_held.store(true, Ordering::SeqCst);
        // Pane ids may mean other panes once the old state is back.
        app.terms.close_all();
        app.link.restart();
    }
    let done = blocking(move || host::restore(&target, &deck, &file)).await;
    if remote {
        app.link_held.store(false, Ordering::SeqCst);
        app.link.restart();
    }
    done
}

/// The number of this run of the app (53 bits, never 0), the same for each
/// link try.
#[cfg(target_os = "macos")]
static APP_RUN: std::sync::LazyLock<Result<u64, String>> = std::sync::LazyLock::new(|| {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|e| format!("no random bytes for the app run id: {e}"))?;
    Ok((u64::from_le_bytes(b) & ((1 << 53) - 1)).max(1))
});

/// How the link starts: `deck attach` with the login PATH, or ssh running
/// it on the host. Runs on the link thread before each try.
fn launch(home: &Path) -> Result<Launch, String> {
    let login = loginpath::get();
    let note = login.warning.map(str::to_owned);
    match place(home)? {
        Place::Local => {
            let mut command = std::process::Command::new(deckbin::locate()?);
            command.arg("attach").env("PATH", &login.path);
            // New local panes need this app run's macOS folder access:
            // deck attach starts a tmux server for the run (SPEC 12).
            #[cfg(target_os = "macos")]
            command.env(
                "DECK_LOCAL_APP",
                APP_RUN.as_ref().map_err(Clone::clone)?.to_string(),
            );
            Ok(Launch {
                command,
                note,
                host: None,
            })
        }
        Place::Remote { target, deck } => Ok(Launch {
            command: target.command(Tty::No, &[deck.as_str(), "attach"])?,
            note,
            host: Some(target.host),
        }),
    }
}

fn main() -> ExitCode {
    let started = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            deck_call,
            link_state,
            term_open,
            term_write,
            term_resize,
            term_close,
            repo_folders,
            repos_scan,
            repo_status,
            app_info,
            settings_get,
            settings_set,
            host_test,
            host_install_deck,
            host_install_service,
            host_terminal,
            local_terminal,
            host_uninstall,
            host_backup,
            host_backups,
            host_restore,
            project_preflight,
            project_setup,
            project_retry,
            project_cancel,
            project_remove,
            workspace_start,
            workspace_remove,
            sync_status,
            sync_resolve,
            sync_rebuild,
            sync_pause,
            sync_resume,
            sync_remove_old,
            open_url,
            pane_sign_in,
            clipboard_write,
        ])
        .setup(|app| {
            let home = app.path().home_dir()?;
            let link = Link::new(Box::new(WindowSink(app.handle().clone())))?;
            let link_home = home.clone();
            let link_held = Arc::new(AtomicBool::new(false));
            let held = Arc::clone(&link_held);
            link.start(move || {
                if held.load(Ordering::SeqCst) {
                    return Err("the deck on the host is being uninstalled or restored".into());
                }
                launch(&link_home)
            })?;
            let shared = Arc::new(Shared::default());
            let events: Arc<dyn Events> = Arc::new(WindowEvents(app.handle().clone()));
            let mon_link = Arc::clone(&link);
            let mon_shared = Arc::clone(&shared);
            let mon_events = Arc::clone(&events);
            syncmon::start(home.clone(), move |home| {
                Ctx::from_settings(home, &mon_link, &mon_shared, &mon_events)
            })?;
            app.manage(App {
                link,
                terms: Arc::new(Terminals::default()),
                slots: Arc::default(),
                home,
                shared,
                events,
                link_held,
            });
            Ok(())
        })
        .on_page_load(|webview, payload| {
            if payload.event() == PageLoadEvent::Started {
                if let Some(app) = webview.try_state::<App>() {
                    app.terms.close_all();
                }
            }
        })
        .run(tauri::generate_context!());
    match started {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Cyberspace could not start: {e}");
            ExitCode::FAILURE
        }
    }
}
