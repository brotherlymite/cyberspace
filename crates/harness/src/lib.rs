//! Harness manifests and the screen-rule engine (SPEC 11).
//!
//! A manifest teaches the deck one harness: how to start it, resume it and
//! run it headless, which flags set its permission level, and how its hooks
//! report state. Screen rules read a pane's text and pick a lamp when hooks
//! cannot. Nothing here runs a program: [`Manifest::argv`] only builds an
//! argv, and [`Manifest::install_plan`] only says how deckd may install the
//! harness (a script it downloads and runs in a visible pane, or text for
//! you).
//!
//! This crate never names a harness: built-in manifests come from the
//! `harnesses/` folder, embedded at build time.

mod error;
mod manifest;
mod registry;
mod screen;
mod template;

pub use deck_proto::{Lamp, PermissionLevel};
pub use error::HarnessError;
pub use manifest::{
    HooksMode, HostKind, InstallPlan, InstallShell, LineSelector, MAX_PROMPT, MAX_USAGE_JSON,
    Manifest, ResultSpec, RunMode, RunResult, RunVars, SessionKeys, StreamFormat, UsageRead,
    UsageWindow, VoiceInstall,
};
pub use registry::{Harness, Registry};
pub use screen::{Classified, ScreenRules, strip_ansi};
