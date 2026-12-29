//! Voice in a pane (SPEC 13.8). On a VPS a harness's own live voice (`/live`
//! in omp) uses the Cyberspace window's mic and speaker: the harness's voice
//! extension links to deckd as a `pane_ext` client, asks for a call, and
//! the window's WebRTC offer goes to it; the harness signals the call with
//! its own sign-in and answers. Audio flows between the window and OpenAI,
//! never through deckd or the host.
//!
//! There is no secret, and only a remote deck takes these links. deckd
//! links an extension to pane P only when the connecting process is P's
//! own front program: the leader of the front process group of P's
//! terminal (the `#{pane_tty}` of the tmux pane the deck recorded), in the
//! session of P's root process, and either that root process (the one
//! deckd started and stored, with its start time) or, in a shell pane, a
//! job of that root shell. A tool an agent runs, a background job, a
//! process of another pane or of a window another program adds, and
//! anything in a pane whose root process another program replaced (also
//! while deckd was down), never pass. The process is pinned right after
//! `accept`, and all of it is checked again before each ask and each offer.
//!
//! One pane call runs at a time. A pane's ask waits for the window: in an
//! agent pane it starts the call when you look at the pane's tile, else
//! when you click it; in a shell pane always with a click. After an ask
//! ends without a call, the pane waits before it may ask again.

use std::collections::BTreeMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::panevoice::{
    MAX_PANE_TRANSCRIPT, MAX_PANE_VOICE_ERROR, check_pane_call, check_pane_sdp,
};
use deck_proto::text::clean_line;
use deck_proto::{
    Answer, ClientFrame, ClientKind, Event, EventFrame, Hello, NoticeLevel, PaneId, PaneKind,
    PaneVoiceCall, PaneVoicePhase, PaneVoiceTranscript, PaneVoiceUpdate, Pong, Request, Seq,
    ServerFrame, VERSION,
};
use deck_runtime::TmuxPane;

use super::proc::{Pin, Term};
use super::{Deckd, QUEUE, State, proc, read_line, send, write_line, writer};
use crate::http::hex;
use crate::secrets::random_bytes;
use crate::voice::caption_text;

/// How long `pane_voice_start` waits for the extension's SDP answer.
const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// Transcripts of a turn still being said go out at most this often.
const CAPTION_EVERY: Duration = Duration::from_millis(100);
/// How long a pane's ask waits for the window to start the call.
pub(super) const ASK_LIFE: Duration = Duration::from_secs(45);
/// A program that took the front of a pane's terminal and tried to link
/// warns the windows at most this often for each pane.
const WARN_EVERY: Duration = Duration::from_secs(30);
/// A refused link is logged at most this often for each pane: every
/// process of an agent inherits the pane's env and may try.
const LOG_EVERY: Duration = Duration::from_secs(30);
/// An ask from a pane or link younger than this needs a click: the call
/// never starts by itself right after a pane opens or a program links.
const FRESH: Duration = Duration::from_secs(5);
/// After an ask ends without a call, the pane waits this long before it
/// may ask again, twice as long after each such ask, up to `MAX_BACKOFF`.
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Pane voice state, under deckd's lock.
#[derive(Default)]
pub(super) struct PaneVoices {
    /// The linked voice extension of each pane.
    links: BTreeMap<PaneId, Link>,
    /// The one pane call.
    call: Option<PaneCall>,
    /// The panes that ask for a call now.
    asks: BTreeMap<PaneId, Ask>,
    /// How long each pane waits before it may ask again.
    backoff: BTreeMap<PaneId, Backoff>,
    /// When the windows were last warned about a pane, by pane.
    warned: BTreeMap<PaneId, Instant>,
    /// When a refused link was last logged, by pane.
    logged: BTreeMap<PaneId, Instant>,
}

struct Link {
    conn: u64,
    tx: SyncSender<Arc<str>>,
    stream: UnixStream,
    /// The harness said it can make calls.
    ready: bool,
    /// The linked process, pinned right after `accept`.
    pin: Arc<Pin>,
    /// When it linked: an ask right after needs a click.
    since: Instant,
}

/// A pane's ask for a call.
struct Ask {
    at: Instant,
    /// The call starts only with a click.
    click: bool,
    /// The asking program's file, cleaned and cut.
    program: Option<String>,
}

/// The wait before a pane may ask again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Backoff {
    until: Instant,
    step: Duration,
}

impl Backoff {
    /// The wait after an ask that ended without a call: the first one, or
    /// twice the last, up to the most.
    fn after(last: Option<Backoff>, now: Instant) -> Backoff {
        let step = last.map_or(FIRST_BACKOFF, |b| (b.step * 2).min(MAX_BACKOFF));
        Backoff {
            until: now + step,
            step,
        }
    }
}

/// An ask needs a click: always in a shell pane (any program you or an
/// agent starts there could ask), and in an agent pane opened or linked in
/// the last seconds.
fn needs_click(kind: PaneKind, linked_for: Duration, open_for: Duration) -> bool {
    kind == PaneKind::Shell || linked_for < FRESH || open_for < FRESH
}

struct PaneCall {
    pane: PaneId,
    id: String,
    /// The window connection that started the call: its updates go there
    /// only.
    window: u64,
    /// The extension's link: only it may answer.
    conn: u64,
    /// `pane_voice_start` waits here for the SDP answer.
    waiter: Option<SyncSender<Result<String, String>>>,
    /// When the last transcript of a turn still being said went out.
    captioned: Option<Instant>,
}

/// What the link check found: the pane's root, to confirm under the lock
/// that nothing changed meanwhile.
struct Checked {
    root: u32,
    tmux_pane: TmuxPane,
}

/// Why a link or an ask was refused.
enum Refusal {
    /// A program leads the front of the pane's terminal but is neither the
    /// process deckd started nor a job of the pane's shell: something took
    /// the terminal.
    Intruder { pane: PaneId, why: String },
    /// Anything else, such as a process that is not in the front, or a
    /// pane not ready yet.
    Other(String),
}

impl Refusal {
    fn why(&self) -> &str {
        match self {
            Refusal::Intruder { why, .. } | Refusal::Other(why) => why,
        }
    }
}

impl PaneVoices {
    /// The pane has a linked extension.
    pub(super) fn knows(&self, pane: &PaneId) -> bool {
        self.links.contains_key(pane)
    }
}

/// The front-program rule on what was read: the peer `pid` and its `term`,
/// the pane's root process, its kind, and whether the peer's terminal is
/// the pane's.
fn front_program(
    pane: &PaneId,
    pid: u32,
    term: &Term,
    root: u32,
    kind: PaneKind,
    on_tty: bool,
) -> Result<(), Refusal> {
    let other = |why: String| Err(Refusal::Other(why));
    if !on_tty {
        return other(format!(
            "process {pid} does not run in the terminal of {pane}"
        ));
    }
    // macOS's `ps` may not tell the session (None); Linux always does.
    if term.sid.is_some_and(|sid| sid != root) {
        return other(format!(
            "process {pid} is not in the session of {pane}'s terminal"
        ));
    }
    if !term.leads_front(pid) {
        return other(format!(
            "process {pid} is not the program in the front of {pane}'s terminal"
        ));
    }
    // The front program must be the process deckd started, or a job the
    // pane's own shell started. A tool that made its own process group
    // and took the terminal is neither.
    let job_of_shell = kind == PaneKind::Shell && term.ppid == root;
    if pid != root && !job_of_shell {
        return Err(Refusal::Intruder {
            pane: pane.clone(),
            why: format!(
                "process {pid} took the front of {pane}'s terminal, but deckd did not start it{}",
                if kind == PaneKind::Shell {
                    " and the pane's shell did not either"
                } else {
                    ""
                }
            ),
        });
    }
    Ok(())
}

impl State {
    /// Show or hide whether a pane can talk. The flag is never stored.
    fn set_voice(&mut self, pane: &PaneId, on: bool) {
        let Some(live) = self.panes.get_mut(pane) else {
            return;
        };
        if live.row.info.voice == on {
            return;
        }
        live.row.info.voice = on;
        let info = live.row.info.clone();
        self.emit(Event::PaneUpdated(info));
    }

    /// An event line outside the windows' ring, for one extension or the
    /// windows open now. It carries the last seq and never moves it on.
    fn private_line(&self, event: Event) -> Arc<str> {
        let frame = EventFrame {
            event,
            seq: Seq(self.boot, self.seq),
        };
        Arc::from(ServerFrame::Event(frame).to_line())
    }

    /// A pane call's update for the window that started the call only.
    fn send_to_window(&mut self, window: u64, update: PaneVoiceUpdate) {
        let line = self.private_line(Event::PaneVoice(update));
        if let Some(w) = self.windows.iter().find(|w| w.id == window) {
            let _ = w.tx.try_send(line);
        }
    }

    /// The event of a pane's ask, or of its end.
    fn ask_event(pane: &PaneId, ask: Option<&Ask>) -> Event {
        Event::PaneVoiceRequest {
            pane: pane.clone(),
            asking: ask.is_some(),
            click: ask.is_some_and(|a| a.click),
            program: ask.and_then(|a| a.program.clone()),
        }
    }

    /// Send an event to the windows open now, outside the ring.
    pub(super) fn tell_windows(&self, event: Event) {
        let line = self.private_line(event);
        for w in &self.windows {
            let _ = w.tx.try_send(line.clone());
        }
    }

    /// Tell the windows open now that a pane asks for a call, or no more.
    fn tell_windows_ask(&self, pane: &PaneId, ask: Option<&Ask>) {
        self.tell_windows(Self::ask_event(pane, ask));
    }

    /// The asks of now, for a window that just connected.
    pub(super) fn ask_lines(&self) -> Vec<Arc<str>> {
        self.voices
            .asks
            .iter()
            .map(|(pane, ask)| self.private_line(Self::ask_event(pane, Some(ask))))
            .collect()
    }

    /// The pane's ask ends: the windows hear it. With `declined` no call
    /// came: the extension hears why, and the pane waits longer before it
    /// may ask again. True when there was one.
    fn end_ask(&mut self, pane: &PaneId, declined: Option<&str>) -> bool {
        if self.voices.asks.remove(pane).is_none() {
            return false;
        }
        self.tell_windows_ask(pane, None);
        if let Some(why) = declined {
            let last = self.voices.backoff.get(pane).copied();
            self.voices
                .backoff
                .insert(pane.clone(), Backoff::after(last, Instant::now()));
            let line = self.private_line(Event::PaneVoiceDeclined {
                why: why.to_owned(),
            });
            if let Some(link) = self.voices.links.get(pane) {
                let _ = link.tx.try_send(line);
            }
        }
        true
    }

    /// End the pane call that runs now, if `pick` takes it: the extension
    /// hangs up (hearing `why`), a waiting start fails, and its window
    /// hears it ended. True when a call ended.
    fn end_pane_call(&mut self, pick: impl FnOnce(&PaneCall) -> bool, why: Option<String>) -> bool {
        let Some(call) = self.voices.call.take_if(|c| pick(c)) else {
            return false;
        };
        if let Some(link) = self.voices.links.get(&call.pane) {
            let line = self.private_line(Event::PaneVoiceHangup {
                call: call.id.clone(),
                reason: why.clone(),
            });
            let _ = link.tx.try_send(line);
        }
        if let Some(w) = call.waiter {
            let _ = w.try_send(Err(why
                .clone()
                .unwrap_or_else(|| "the call was stopped".to_owned())));
        }
        self.send_to_window(
            call.window,
            PaneVoiceUpdate {
                pane: call.pane,
                call: call.id,
                phase: None,
                transcript: None,
                ended: true,
                error: why,
            },
        );
        true
    }

    /// A window connection closed: a call it started ends, since its
    /// WebRTC peer is gone. With no window left, every ask ends too.
    pub(super) fn window_gone(&mut self, window: u64) {
        self.end_pane_call(
            |c| c.window == window,
            Some("the Cyberspace window closed".to_owned()),
        );
        if self.windows.is_empty() {
            let asking: Vec<PaneId> = self.voices.asks.keys().cloned().collect();
            for pane in asking {
                self.end_ask(&pane, Some("the Cyberspace window closed"));
            }
        }
    }

    /// The pane's root is still the one the link check saw, and the pane
    /// may still link.
    fn same_root(&self, pane: &PaneId, checked: &Checked) -> bool {
        self.panes.get(pane).is_some_and(|l| {
            !l.row.ended
                && !l.voice_revoked
                && l.pid == Some(checked.root)
                && l.voice_root
                    .as_ref()
                    .is_some_and(|r| r.pid == checked.root && r.tmux_pane == checked.tmux_pane)
        })
    }

    /// Another program replaced the pane's root process: no voice in it
    /// from now on, also after a restart, until deckd starts it again.
    pub(super) fn revoke_voice(&mut self, pane: &PaneId, log: &crate::log::Log) {
        let Some(live) = self.panes.get_mut(pane) else {
            return;
        };
        live.voice_revoked = true;
        if let Err(e) = self.store.revoke_voice(pane) {
            log.line(format!("cannot save that voice is off in {pane}: {e}"));
        }
    }
}

impl Deckd {
    /// The pane ended, was closed, or starts again: its extension is
    /// unlinked, and its ask and its call end.
    pub(super) fn voice_forget(&self, pane: &PaneId) {
        let mut st = self.lock();
        st.end_ask(pane, None);
        st.end_pane_call(|c| c.pane == *pane, Some(format!("{pane} ended")));
        if let Some(link) = st.voices.links.remove(pane) {
            let _ = link.stream.shutdown(std::net::Shutdown::Both);
        }
        st.voices.warned.remove(pane);
        st.voices.logged.remove(pane);
        st.set_voice(pane, false);
    }

    /// Another program put a new process in the pane (`respawn-pane`): its
    /// voice goes, and stays off until deckd starts the pane again. You
    /// hear it: nothing of the deck replaces a pane's process this way.
    pub(super) fn voice_replaced(&self, pane: &PaneId) {
        self.voice_forget(pane);
        self.log.line(format!(
            "{pane}: a process the deck did not start now runs in its pane; voice is off"
        ));
        self.emit(Event::Notice {
            level: NoticeLevel::Warning,
            text: format!(
                "Another program replaced the program in {pane}. Voice in {pane} is off until you resume it from the deck."
            ),
        });
    }

    /// Asks the window did not answer in time end; the extension hears so.
    pub(super) fn expire_asks(&self) {
        let mut st = self.lock();
        let now = Instant::now();
        let old: Vec<PaneId> = st
            .voices
            .asks
            .iter()
            .filter(|(_, ask)| now.duration_since(ask.at) >= ASK_LIFE)
            .map(|(p, _)| p.clone())
            .collect();
        let why = format!(
            "the Cyberspace window did not start the call in {} s",
            ASK_LIFE.as_secs()
        );
        for pane in old {
            st.end_ask(&pane, Some(&why));
        }
    }

    /// `pane_voice_start` from the window connection `window`: the pane
    /// must ask for a call now, and its linked process must still pass the
    /// whole link check. Then its offer goes to the extension, and this
    /// waits for the answer. Any other pane call ends first ("voice moved").
    pub(super) fn pane_voice_start(
        &self,
        pane: &PaneId,
        sdp_offer: &str,
        window: u64,
    ) -> Result<PaneVoiceCall, String> {
        check_pane_sdp(sdp_offer).map_err(|e| e.to_string())?;
        let (pin, conn) = {
            let st = self.lock();
            if !st.voices.asks.contains_key(pane) {
                return Err(format!("{pane} does not ask for a call; type /live in it"));
            }
            let link = st
                .voices
                .links
                .get(pane)
                .filter(|l| l.ready)
                .ok_or_else(|| format!("the program in {pane} has no voice link"))?;
            (link.pin.clone(), link.conn)
        };
        let checked = match self.check_link(pane, &pin) {
            Ok(c) => c,
            Err(refusal) => {
                let why = format!("voice refused: {}", clean_line(refusal.why(), 200));
                self.lock().end_ask(pane, Some(&why));
                return Err(why);
            }
        };
        let mut random = [0u8; 8];
        random_bytes(&mut random)?;
        let id = format!("c{}", hex(&random));
        let (wtx, wrx) = mpsc::sync_channel(1);
        {
            let mut st = self.lock();
            let tx = st
                .voices
                .links
                .get(pane)
                .filter(|l| l.conn == conn)
                .map(|l| l.tx.clone());
            let current = st.same_root(pane, &checked) && st.voices.asks.contains_key(pane);
            let Some(tx) = tx.filter(|_| current) else {
                return Err(format!("{pane} stopped asking for a call"));
            };
            st.end_ask(pane, None);
            st.voices.backoff.remove(pane);
            st.end_pane_call(|_| true, Some(format!("voice moved to {pane}")));
            let line = st.private_line(Event::PaneVoiceOffer {
                call: id.clone(),
                sdp_offer: sdp_offer.to_owned(),
            });
            tx.try_send(line)
                .map_err(|_| format!("the voice link of {pane} is not answering"))?;
            st.voices.call = Some(PaneCall {
                pane: pane.clone(),
                id: id.clone(),
                window,
                conn,
                waiter: Some(wtx),
                captioned: None,
            });
            st.send_to_window(
                window,
                PaneVoiceUpdate {
                    pane: pane.clone(),
                    call: id.clone(),
                    phase: Some(PaneVoicePhase::Connecting),
                    transcript: None,
                    ended: false,
                    error: None,
                },
            );
        }
        let answer = match wrx.recv_timeout(ANSWER_WAIT) {
            Ok(answer) => answer,
            Err(_) => Err(format!(
                "the program in {pane} did not answer the call in {} s",
                ANSWER_WAIT.as_secs()
            )),
        };
        match answer {
            Ok(sdp_answer) => Ok(PaneVoiceCall {
                call: id,
                sdp_answer,
            }),
            Err(e) => {
                self.lock().end_pane_call(|c| c.id == id, Some(e.clone()));
                Err(e)
            }
        }
    }

    /// `pane_voice_stop`: you end the pane's call, if one runs.
    pub(super) fn pane_voice_stop(&self, pane: &PaneId, call: Option<&str>) -> Result<(), String> {
        if let Some(id) = call {
            check_pane_call(id).map_err(|e| e.to_string())?;
        }
        self.lock().end_pane_call(
            |c| c.pane == *pane && call.is_none_or(|id| id == c.id),
            None,
        );
        Ok(())
    }

    /// A `pane_ext` client: check it, link it to its pane, and serve its
    /// commands until it goes.
    pub(super) fn pane_ext(
        self: &Arc<Self>,
        mut stream: UnixStream,
        mut reader: BufReader<UnixStream>,
        hello: &Hello,
        pin: Option<Pin>,
    ) {
        let refuse = |stream: &mut UnixStream, pane: Option<&PaneId>, refusal: Refusal| {
            if let Refusal::Intruder { pane, why } = &refusal {
                self.warn_intruder(pane, why);
            }
            self.log_refusal(pane, refusal.why());
            let _ = write_line(stream, &self.hello_answer(false, false, Some("refused")));
        };
        // Nothing on a laptop links: there the harness keeps its own audio.
        if !self.remote {
            return refuse(
                &mut stream,
                None,
                Refusal::Other("voice in panes is for a remote deck only".to_owned()),
            );
        }
        let Some(pane) = hello.pane.clone() else {
            return refuse(
                &mut stream,
                None,
                Refusal::Other("the hello names no pane".to_owned()),
            );
        };
        let Some(pin) = pin.map(Arc::new) else {
            return refuse(
                &mut stream,
                Some(&pane),
                Refusal::Other("the connecting process could not be read".to_owned()),
            );
        };
        let checked = match self.check_link(&pane, &pin) {
            Ok(c) => c,
            Err(refusal) => return refuse(&mut stream, Some(&pane), refusal),
        };
        let peer = pin.pid;
        let (tx, rx) = mpsc::sync_channel::<Arc<str>>(QUEUE);
        let (Ok(write_half), Ok(kept)) = (stream.try_clone(), stream.try_clone()) else {
            return;
        };
        let conn = self.next_client.fetch_add(1, Ordering::Relaxed);
        {
            let mut st = self.lock();
            // Checked again under the lock: two links may race, and the pane
            // may have ended or started again since the checks.
            if !st.same_root(&pane, &checked) {
                drop(st);
                return refuse(
                    &mut stream,
                    Some(&pane),
                    Refusal::Other(format!("{pane} ended or started again")),
                );
            }
            if st.voices.links.contains_key(&pane) {
                drop(st);
                return refuse(
                    &mut stream,
                    Some(&pane),
                    Refusal::Other(format!("{pane} has a linked voice extension already")),
                );
            }
            st.voices.links.insert(
                pane.clone(),
                Link {
                    conn,
                    tx: tx.clone(),
                    stream: kept,
                    ready: false,
                    pin,
                    since: Instant::now(),
                },
            );
        }
        thread::spawn(move || writer(write_half, rx));
        let _ = tx.try_send(Arc::from(self.hello_answer(true, false, None)));
        self.log.line(format!(
            "linked the voice extension of {pane} (process {peer})"
        ));

        while let Ok(Some(line)) = read_line(&mut reader) {
            if line.trim().is_empty() {
                continue;
            }
            let cmd = match ClientFrame::parse(&line) {
                Ok(ClientFrame::Command(cmd)) => cmd,
                _ => break,
            };
            let answer = if cmd.req.allowed(ClientKind::PaneExt) {
                match self.ext_command(&pane, conn, cmd.req) {
                    Ok(v) => Answer {
                        id: cmd.id,
                        outcome: deck_proto::Outcome::Ok(v),
                    },
                    Err(e) => Answer::err(cmd.id, e),
                }
            } else {
                Answer::err(
                    cmd.id,
                    format!(
                        "{} is not allowed for a pane extension client",
                        cmd.req.name()
                    ),
                )
            };
            if send(&tx, answer).is_err() {
                break;
            }
        }

        let mut st = self.lock();
        if st.voices.links.get(&pane).is_some_and(|l| l.conn == conn) {
            st.voices.links.remove(&pane);
            st.end_ask(&pane, None);
            st.end_pane_call(
                |c| c.pane == pane,
                Some(format!("the voice link of {pane} closed")),
            );
            st.set_voice(&pane, false);
        }
        drop(st);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    /// The link check (see the module docs) of the process `pin` names.
    /// Answers what it saw, for a check under the lock that nothing
    /// changed meanwhile. Runs tmux (and `ps` on macOS): never call it with
    /// the lock held.
    fn check_link(&self, pane: &PaneId, pin: &Pin) -> Result<Checked, Refusal> {
        let other = |why: String| Refusal::Other(why);
        let pid = pin.pid;
        let (kind, root, server) = {
            let st = self.lock();
            let live = st
                .panes
                .get(pane)
                .ok_or_else(|| other(format!("no pane {pane}")))?;
            if live.row.ended {
                return Err(other(format!("{pane} ended")));
            }
            if live.voice_revoked {
                return Err(other(format!(
                    "another program replaced the program deckd started in {pane}"
                )));
            }
            let root = live.voice_root.clone().ok_or_else(|| {
                other(format!(
                    "deckd did not start (or did not record) the program in {pane}"
                ))
            })?;
            (live.row.info.kind, root, Arc::clone(&live.server))
        };
        let session = server
            .session(pane)
            .map_err(|e| other(e.to_string()))?
            .ok_or_else(|| other(format!("{pane} has no tmux session")))?;
        let deck = session.deck_pane(Some(root.tmux_pane)).ok_or_else(|| {
            other(format!(
                "the tmux pane the deck started for {pane} is not in its session"
            ))
        })?;
        if deck.doubtful {
            return Err(other(format!("tmux listed the pane of {pane} twice")));
        }
        if session.panes.len() != 1 {
            return Err(other(format!(
                "the tmux session of {pane} has {} panes; the deck made one",
                session.panes.len()
            )));
        }
        if deck.dead || deck.pid != Some(root.pid) {
            return Err(other(format!("the program deckd started in {pane} ended")));
        }
        let tty = deck
            .tty
            .clone()
            .ok_or_else(|| other(format!("tmux names no terminal for {pane}")))?;
        let root_term = proc::term(root.pid)
            .filter(|t| t.start == root.start)
            .ok_or_else(|| other(format!("the program deckd started in {pane} is gone")))?;
        let term = proc::term(pid).ok_or_else(|| other(format!("process {pid} is gone")))?;
        if !pin.holds(&term) {
            return Err(other(format!(
                "process {pid} is not the one that connected for {pane}"
            )));
        }
        // The pane's root leads the session of the pane's terminal (tmux
        // makes it so); the peer must be in that session.
        let on_tty =
            term.tty.is(Path::new(&tty)) && root_term.sid.is_none_or(|sid| sid == root.pid);

        front_program(pane, pid, &term, root.pid, kind, on_tty)?;
        Ok(Checked {
            root: root.pid,
            tmux_pane: root.tmux_pane,
        })
    }

    /// Log a refused link, at most every 30 s for each pane.
    fn log_refusal(&self, pane: Option<&PaneId>, why: &str) {
        if let Some(pane) = pane {
            let mut st = self.lock();
            let now = Instant::now();
            let recent = st
                .voices
                .logged
                .get(pane)
                .is_some_and(|at| now.duration_since(*at) < LOG_EVERY);
            if recent {
                return;
            }
            st.voices.logged.insert(pane.clone(), now);
        }
        self.log.line(format!(
            "refused a pane voice link: {}",
            clean_line(why, 300)
        ));
    }

    /// Tell the windows that a program which deckd did not start took the
    /// front of a pane's terminal and tried to link. At most every 30 s per
    /// pane.
    fn warn_intruder(&self, pane: &PaneId, why: &str) {
        let mut st = self.lock();
        let now = Instant::now();
        if st
            .voices
            .warned
            .get(pane)
            .is_some_and(|at| now.duration_since(*at) < WARN_EVERY)
        {
            return;
        }
        st.voices.warned.insert(pane.clone(), now);
        st.emit(Event::Notice {
            level: NoticeLevel::Warning,
            text: format!(
                "A program tried to use voice in {pane} and was refused ({}). Voice works only through the program deckd or the pane's shell started.",
                clean_line(why, 200)
            ),
        });
    }

    /// One command of a linked extension; it acts on its own pane only.
    fn ext_command(
        &self,
        pane: &PaneId,
        conn: u64,
        req: Request,
    ) -> Result<serde_json::Value, String> {
        let null = Ok(serde_json::Value::Null);
        match req {
            Request::Ping => serde_json::to_value(Pong {
                version: VERSION.to_owned(),
                boot: self.boot,
            })
            .map_err(|e| e.to_string()),
            Request::PaneVoiceRegister { supported } => {
                let mut st = self.lock();
                let Some(link) = st.voices.links.get_mut(pane).filter(|l| l.conn == conn) else {
                    return null;
                };
                if supported {
                    link.ready = true;
                    st.set_voice(pane, true);
                } else {
                    drop(st);
                    self.log.line(format!(
                        "the program in {pane} cannot make voice calls (an older version, or not interactive)"
                    ));
                }
                null
            }
            Request::PaneVoiceAnswer { call, sdp_answer } => {
                check_pane_call(&call).map_err(|e| e.to_string())?;
                let checked = check_pane_sdp(&sdp_answer)
                    .map(|()| sdp_answer)
                    .map_err(|e| format!("the program sent a bad SDP answer: {e}"));
                let mut st = self.lock();
                let waiter = st
                    .voices
                    .call
                    .as_mut()
                    .filter(|c| c.pane == *pane && c.id == call && c.conn == conn)
                    .and_then(|c| c.waiter.take());
                match waiter {
                    Some(w) => {
                        let _ = w.try_send(checked);
                    }
                    None => {
                        drop(st);
                        self.log.line(format!(
                            "dropped a voice answer from {pane}: not the current call"
                        ));
                    }
                }
                null
            }
            Request::PaneVoicePhase { call, phase } => {
                check_pane_call(&call).map_err(|e| e.to_string())?;
                self.ext_update(pane, conn, &call, Some(phase), None);
                null
            }
            Request::PaneVoiceTranscript { call, transcript } => {
                check_pane_call(&call).map_err(|e| e.to_string())?;
                if transcript.text.len() > MAX_PANE_TRANSCRIPT {
                    return Err(format!(
                        "a transcript is larger than {MAX_PANE_TRANSCRIPT} bytes"
                    ));
                }
                let transcript = PaneVoiceTranscript {
                    role: transcript.role,
                    text: caption_text(&transcript.text),
                    r#final: transcript.r#final,
                };
                self.ext_update(pane, conn, &call, None, Some(transcript));
                null
            }
            Request::PaneVoiceEnded { call, error } => {
                check_pane_call(&call).map_err(|e| e.to_string())?;
                if error
                    .as_ref()
                    .is_some_and(|e| e.len() > MAX_PANE_VOICE_ERROR)
                {
                    return Err(format!(
                        "the reason is larger than {MAX_PANE_VOICE_ERROR} bytes"
                    ));
                }
                let error = error.map(|e| clean_line(&e, 300));
                self.lock().end_pane_call(
                    |c| c.pane == *pane && c.id == call && c.conn == conn,
                    error.or_else(|| Some(format!("the call ended in {pane}"))),
                );
                null
            }
            Request::PaneVoiceAsk => self.ask(pane, conn).map(|()| serde_json::Value::Null),
            other => Err(format!(
                "{} is not allowed for a pane extension client",
                other.name()
            )),
        }
    }

    /// `/live` in the pane's program: ask the windows for a call, after the
    /// link check once more. Refused while the pane asks or talks already,
    /// while it waits after an ask that got no call, and with no window
    /// open.
    fn ask(&self, pane: &PaneId, conn: u64) -> Result<(), String> {
        let (pin, since) = {
            let st = self.lock();
            if let Some(b) = st.voices.backoff.get(pane) {
                let left = b.until.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    return Err(format!(
                        "the last ask got no call; ask again in {} s",
                        left.as_secs().max(1)
                    ));
                }
            }
            st.voices
                .links
                .get(pane)
                .filter(|l| l.conn == conn && l.ready)
                .map(|l| (l.pin.clone(), l.since))
                .ok_or_else(|| format!("{pane} has no voice link"))?
        };
        let checked = self
            .check_link(pane, &pin)
            .map_err(|r| format!("voice refused: {}", clean_line(r.why(), 200)))?;
        // Read outside the lock: on macOS this runs `ps`.
        let program = proc::program(pin.pid);
        let mut st = self.lock();
        if !st.same_root(pane, &checked) || st.voices.links.get(pane).is_none_or(|l| l.conn != conn)
        {
            return Err(format!("{pane} started again; try once more"));
        }
        if st.voices.call.as_ref().is_some_and(|c| c.pane == *pane) {
            return Err("a voice call runs here already".to_owned());
        }
        if st.voices.asks.contains_key(pane) {
            return Err("this pane asks already; the Cyberspace window shows it".to_owned());
        }
        if st.windows.is_empty() {
            return Err("the Cyberspace window is not open".to_owned());
        }
        let (kind, born) = st
            .panes
            .get(pane)
            .map(|l| (l.row.info.kind, l.born))
            .ok_or_else(|| format!("no pane {pane}"))?;
        let ask = Ask {
            at: Instant::now(),
            click: needs_click(kind, since.elapsed(), born.elapsed()),
            program,
        };
        st.tell_windows_ask(pane, Some(&ask));
        st.voices.asks.insert(pane.clone(), ask);
        Ok(())
    }

    /// A phase or transcript of the current call goes to the window that
    /// started it; one for any other call is dropped. Transcripts of a turn
    /// still being said go out at most every 100 ms.
    fn ext_update(
        &self,
        pane: &PaneId,
        conn: u64,
        call: &str,
        phase: Option<PaneVoicePhase>,
        transcript: Option<PaneVoiceTranscript>,
    ) {
        let mut st = self.lock();
        let Some(c) = st
            .voices
            .call
            .as_mut()
            .filter(|c| c.pane == *pane && c.id == call && c.conn == conn)
        else {
            return;
        };
        if let Some(t) = &transcript {
            let now = Instant::now();
            if !t.r#final && c.captioned.is_some_and(|at| now - at < CAPTION_EVERY) {
                return;
            }
            c.captioned = (!t.r#final).then_some(now);
        }
        let window = c.window;
        st.send_to_window(
            window,
            PaneVoiceUpdate {
                pane: pane.clone(),
                call: call.to_owned(),
                phase,
                transcript,
                ended: false,
                error: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::proc::Tty;
    use super::*;

    #[test]
    fn a_shell_pane_or_a_fresh_pane_or_link_needs_a_click() {
        let old = Duration::from_secs(60);
        let new = Duration::from_secs(1);
        assert!(!needs_click(PaneKind::Agent, old, old));
        assert!(needs_click(PaneKind::Agent, new, old), "a link just made");
        assert!(needs_click(PaneKind::Agent, old, new), "a pane just opened");
        assert!(
            needs_click(PaneKind::Shell, old, old),
            "a shell pane, always"
        );
    }

    #[test]
    fn the_wait_after_an_ask_without_a_call_doubles_up_to_five_minutes() {
        let now = Instant::now();
        let mut last = None;
        let mut steps = Vec::new();
        for _ in 0..6 {
            let b = Backoff::after(last, now);
            assert_eq!(b.until, now + b.step);
            steps.push(b.step.as_secs());
            last = Some(b);
        }
        assert_eq!(steps, [30, 60, 120, 240, 300, 300]);
    }

    fn term(ppid: u32, pgid: u32, sid: u32, tpgid: u32) -> Term {
        Term {
            ppid,
            pgid,
            sid: Some(sid),
            tpgid: Some(tpgid),
            tty: Tty::None,
            start: "1".into(),
        }
    }

    #[test]
    fn the_front_program_rule_takes_the_root_or_a_job_of_the_root_shell_in_its_session() {
        let p = PaneId::new(5);
        let why = |r: Result<(), Refusal>| match r {
            Ok(()) => "ok".to_owned(),
            Err(Refusal::Intruder { why, .. }) => format!("intruder: {why}"),
            Err(Refusal::Other(why)) => why,
        };
        // The agent deckd started, in the front of its own terminal.
        let root = term(1, 100, 100, 100);
        assert_eq!(
            why(front_program(&p, 100, &root, 100, PaneKind::Agent, true)),
            "ok"
        );
        // omp started from the pane's shell (pid 100).
        let job = term(100, 200, 100, 200);
        assert_eq!(
            why(front_program(&p, 200, &job, 100, PaneKind::Shell, true)),
            "ok"
        );
        // The same job in an agent pane is a tool of the agent that took the terminal.
        assert!(
            why(front_program(&p, 200, &job, 100, PaneKind::Agent, true)).starts_with("intruder")
        );
        // A grandchild that took the front of a shell pane's terminal.
        let deep = term(150, 200, 100, 200);
        assert!(
            why(front_program(&p, 200, &deep, 100, PaneKind::Shell, true)).starts_with("intruder")
        );
        // Another session on a terminal with the same numbers (a devpts of
        // its own): never, even as a job of the shell.
        let other = term(100, 200, 200, 200);
        assert!(
            why(front_program(&p, 200, &other, 100, PaneKind::Shell, true)).contains("session")
        );
        // Where the system cannot tell the session (macOS's `ps`), the
        // other checks still hold.
        let unknown = Term {
            sid: None,
            ..job.clone()
        };
        assert_eq!(
            why(front_program(&p, 200, &unknown, 100, PaneKind::Shell, true)),
            "ok"
        );
        // Not in the front: a background job, or a child in the front group.
        let bg = term(100, 200, 100, 300);
        assert!(why(front_program(&p, 200, &bg, 100, PaneKind::Shell, true)).contains("front"));
        let child = term(200, 200, 100, 200);
        assert!(why(front_program(&p, 201, &child, 100, PaneKind::Shell, true)).contains("front"));
        // Another terminal.
        assert!(
            why(front_program(&p, 100, &root, 100, PaneKind::Agent, false)).contains("terminal")
        );
    }
}
