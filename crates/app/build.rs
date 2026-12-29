//! Tauri build step. Only the commands listed here can be called from the
//! webview, and each one must also be granted in `capabilities/default.json`.

use std::path::Path;
use std::process::ExitCode;

/// Keep in step with `tauri::generate_handler!` in `src/main.rs`.
const COMMANDS: &[&str] = &[
    "deck_call",
    "link_state",
    "term_open",
    "term_write",
    "term_resize",
    "term_close",
    "repo_folders",
    "repos_scan",
    "repo_status",
    "app_info",
    "settings_get",
    "settings_set",
    "host_test",
    "host_install_deck",
    "host_install_service",
    "host_terminal",
    "local_terminal",
    "host_uninstall",
    "host_backup",
    "host_backups",
    "host_restore",
    "project_preflight",
    "project_setup",
    "project_retry",
    "project_cancel",
    "project_remove",
    "workspace_start",
    "workspace_remove",
    "sync_status",
    "sync_resolve",
    "sync_rebuild",
    "sync_pause",
    "sync_resume",
    "sync_remove_old",
    "open_url",
    "pane_sign_in",
    "clipboard_write",
];

fn main() -> ExitCode {
    // The window is built from TypeScript into web/dist. This step never runs npm.
    let index = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist/index.html");
    println!("cargo:rerun-if-changed={}", index.display());
    if !index.is_file() {
        println!(
            "cargo:warning=web/dist/index.html is missing. Build the window first: \
             npm --prefix web ci && npm --prefix web run build"
        );
    }

    let manifest = tauri_build::AppManifest::new().commands(COMMANDS);
    match tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("the Tauri build step failed: {e:?}");
            ExitCode::FAILURE
        }
    }
}
