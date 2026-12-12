//! `deck state <event>`: what harness hooks run (SPEC 11.4).
//!
//! It must never slow down or break the harness: it does nothing without
//! `DECK_PANE`, waits at most 300 ms for deckd, writes a state file when
//! deckd cannot take the report, and always exits 0.

use std::io::{IsTerminal, Read};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deck_proto::{ClientKind, PaneId, Request, StateEvent, StateReport, ids::check_session};

use crate::conn::Conn;
use crate::paths::{Paths, now, write_private};
use crate::serve::{read_state_file, state_file};

/// The most hook input read from stdin.
const MAX_INPUT: u64 = 64 * 1024;
/// How long to wait for the hook input on stdin.
const INPUT_WAIT: Duration = Duration::from_millis(150);
/// How long to wait for deckd.
const SEND_WAIT: Duration = Duration::from_millis(300);

pub struct Args {
    pub event: String,
    pub session_field: Option<String>,
    pub summary_field: Option<String>,
}

/// Run the hook. Problems go to stderr; the exit code is always 0.
pub fn run(args: Args) {
    if let Err(e) = report(args) {
        eprintln!("deck state: {e}");
    }
}

fn report(args: Args) -> Result<(), String> {
    let Some(pane) = std::env::var_os("DECK_PANE") else {
        return Ok(());
    };
    let pane = PaneId::try_from(pane.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
    let event: StateEvent = serde_json::from_value(serde_json::Value::String(args.event.clone()))
        .map_err(|_| format!("unknown event {:?}", args.event))?;

    let wants_input = args.session_field.is_some() || args.summary_field.is_some();
    let input = if wants_input && !std::io::stdin().is_terminal() {
        read_input()
    } else {
        None
    };
    let field = |name: Option<&str>| -> Option<String> {
        let v = input.as_ref()?;
        let name = name?;
        let value = if name.starts_with('/') {
            v.pointer(name)
        } else {
            v.get(name)
        };
        value?.as_str().map(str::to_owned)
    };
    let session = field(args.session_field.as_deref()).filter(|s| check_session(s).is_ok());
    let summary = field(args.summary_field.as_deref())
        .and_then(|s| s.lines().find(|l| !l.trim().is_empty()).map(str::to_owned));
    let mut report = StateReport {
        pane,
        event,
        session,
        summary,
        time: now(),
    };
    report.sanitize().map_err(|e| e.to_string())?;

    let paths = Paths::from_env()?;
    let deadline = Instant::now() + SEND_WAIT;
    let sent = Conn::open(&paths.client_sock(), ClientKind::Hook, deadline)
        .and_then(|mut c| c.call(Request::StateReport(report.clone())));
    match sent {
        Ok(_) => Ok(()),
        Err(_) => save(&paths, report),
    }
}

/// The hook input as JSON. It must come within a short wait; a harness that
/// keeps stdin open gets no fields rather than a stuck hook.
fn read_input() -> Option<serde_json::Value> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = std::io::stdin()
            .lock()
            .take(MAX_INPUT)
            .read_to_end(&mut buf)
            .is_ok();
        let _ = tx.send(ok.then_some(buf));
    });
    let buf = rx.recv_timeout(INPUT_WAIT).ok()??;
    serde_json::from_slice(&buf).ok()
}

/// Keep the report for deckd. A session id from an earlier file stays
/// when this report has none.
fn save(paths: &Paths, mut report: StateReport) -> Result<(), String> {
    crate::paths::mkdir_private(&paths.state).map_err(|e| e.to_string())?;
    let path = state_file(paths, &report.pane);
    if report.session.is_none() {
        report.session = read_state_file(&path).and_then(|old| old.session);
    }
    let json = serde_json::to_vec(&report).map_err(|e| e.to_string())?;
    write_private(&path, &json).map_err(|e| format!("cannot write {}: {e}", path.display()))
}
