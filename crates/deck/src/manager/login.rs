//! Sign-in in the window (SPEC 16.6): deckd runs the ChatGPT sign-in and
//! tells the window each step as `manager_login` events; the window shows
//! the link and the device code and passes back the address you paste.
//!
//! `chatgpt` starts with a device code. When the server does not give one,
//! it goes on with a browser link. `chatgpt-browser` starts with the
//! browser link at once (and replaces a running device-code sign-in). Both
//! report as provider `chatgpt`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::text::clean_line;
use deck_proto::{Event, LoginPhase, LoginState};

use super::chatgpt::{Browser, Creds, DeviceCode};
use crate::serve::Deckd;

/// The provider the window shows and every event names.
pub const PROVIDER: &str = "chatgpt";
/// Start with the browser link instead of a device code.
pub const PROVIDER_BROWSER: &str = "chatgpt-browser";
/// The name the window shows.
pub const PROVIDER_NAME: &str = "ChatGPT Plus/Pro";
/// A sign-in may wait this long for you.
const LIMIT: Duration = Duration::from_secs(15 * 60);
/// How often a waiting device code looks whether it was cancelled.
const TICK: Duration = Duration::from_millis(200);
/// The longest answer taken.
pub const MAX_INPUT: usize = 4096;

pub const CANCELLED: &str = "Sign-in cancelled.";

/// The sign-in that runs now, if any. One at a time.
#[derive(Default)]
pub struct Login {
    current: Mutex<Option<Running>>,
    next: Mutex<u64>,
}

struct Running {
    id: u64,
    cancelled: Arc<AtomicBool>,
    /// A browser sign-in waits for the address you paste.
    browser: Option<Arc<Browser>>,
    /// The pasted address is being exchanged now.
    exchanging: bool,
}

fn state(phase: LoginPhase) -> LoginState {
    LoginState {
        provider: PROVIDER.to_owned(),
        phase,
        url: None,
        launch_url: None,
        instructions: None,
        prompt: None,
        error: None,
    }
}

fn emit(deckd: &Deckd, s: LoginState) {
    deckd.emit(Event::ManagerLogin(s));
}

impl Login {
    fn lock(&self) -> MutexGuard<'_, Option<Running>> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start a sign-in. Progress comes as events; the last is Done or Failed.
    pub fn start(&self, deckd: &Arc<Deckd>, provider: &str) -> Result<(), String> {
        let browser_first = match provider {
            PROVIDER => false,
            PROVIDER_BROWSER => true,
            other => {
                return Err(format!(
                    "unknown sign-in {:?}; the manager signs in with ChatGPT",
                    clean_line(other, 40)
                ));
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let id = {
            let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
            *next += 1;
            *next
        };
        {
            let mut current = self.lock();
            if let Some(r) = current.as_ref() {
                // The browser link may replace a device code that waits.
                if !(browser_first && r.browser.is_none()) {
                    return Err(
                        "a sign-in is already running; finish or cancel it first".to_owned()
                    );
                }
                r.cancelled.store(true, Ordering::Relaxed);
            }
            *current = Some(Running {
                id,
                cancelled: cancelled.clone(),
                browser: None,
                exchanging: false,
            });
        }
        emit(deckd, state(LoginPhase::Starting));
        deckd.log.line("manager sign-in to ChatGPT started");
        let deckd = deckd.clone();
        thread::spawn(move || {
            let login = &deckd.manager.login;
            if browser_first {
                login.offer_browser(&deckd, id, None);
            } else {
                login.device(&deckd, id, &cancelled);
            }
        });
        Ok(())
    }

    /// The device-code sign-in, on its own thread.
    fn device(&self, deckd: &Arc<Deckd>, id: u64, cancelled: &AtomicBool) {
        let chatgpt = &deckd.manager.chatgpt;
        let code: DeviceCode = match chatgpt.device_start() {
            Ok(c) => c,
            Err(e) => {
                let why = super::chatgpt::words(&e);
                deckd.log.line(format!(
                    "manager sign-in: no device code ({why}); offering the browser link"
                ));
                self.offer_browser(deckd, id, Some(&why));
                return;
            }
        };
        let mut open = state(LoginPhase::Open);
        open.url = Some(chatgpt.endpoints.device_page());
        open.instructions = Some(format!("Enter code: {}", clean_line(&code.code, 40)));
        if !self.mine(id) {
            return;
        }
        if cancelled.load(Ordering::Relaxed) {
            self.end(deckd, id, Err(CANCELLED.to_owned()));
            return;
        }
        emit(deckd, open);
        let until = Instant::now() + LIMIT;
        loop {
            let next = Instant::now() + code.interval;
            while Instant::now() < next {
                if cancelled.load(Ordering::Relaxed) {
                    self.end(deckd, id, Err(CANCELLED.to_owned()));
                    return;
                }
                thread::sleep(TICK);
            }
            if Instant::now() >= until {
                self.end(deckd, id, Err(timed_out()));
                return;
            }
            match chatgpt.device_poll(&code) {
                Ok(None) => {}
                Ok(Some(creds)) => {
                    if cancelled.load(Ordering::Relaxed) {
                        self.end(deckd, id, Err(CANCELLED.to_owned()));
                    } else {
                        self.end(deckd, id, Ok(creds));
                    }
                    return;
                }
                Err(e) => {
                    self.end(deckd, id, Err(e));
                    return;
                }
            }
        }
    }

    /// Show the browser link and wait for the address you paste.
    fn offer_browser(&self, deckd: &Arc<Deckd>, id: u64, device_failed: Option<&str>) {
        let browser = match deckd.manager.chatgpt.browser_start() {
            Ok(b) => Arc::new(b),
            Err(e) => {
                self.end(deckd, id, Err(e));
                return;
            }
        };
        let url = browser.url.clone();
        let cancelled = {
            let mut current = self.lock();
            let Some(r) = current.as_mut().filter(|r| r.id == id) else {
                return;
            };
            r.browser = Some(browser);
            r.cancelled.load(Ordering::Relaxed)
        };
        if cancelled {
            self.end(deckd, id, Err(CANCELLED.to_owned()));
            return;
        }
        let mut s = state(LoginPhase::Input);
        s.url = Some(url);
        let lead = match device_failed {
            Some(why) => format!("No device code this time ({why}). "),
            None => String::new(),
        };
        s.instructions = Some(clean_line(
            &format!(
                "{lead}Open the link and sign in. The browser then ends on a localhost:1455 page that does not load: copy that whole address."
            ),
            500,
        ));
        s.prompt = Some("Paste the address the browser ended on".to_owned());
        emit(deckd, s);
        // A browser sign-in that waits too long ends.
        let deckd = deckd.clone();
        thread::spawn(move || {
            thread::sleep(LIMIT);
            let login = &deckd.manager.login;
            let waiting = login
                .lock()
                .as_ref()
                .is_some_and(|r| r.id == id && !r.exchanging);
            if waiting {
                login.end(&deckd, id, Err(timed_out()));
            }
        });
    }

    /// The address you pasted for the browser sign-in.
    pub fn input(&self, deckd: &Arc<Deckd>, provider: &str, value: &str) -> Result<(), String> {
        if provider != PROVIDER {
            return Err(format!(
                "no sign-in to {} is running",
                clean_line(provider, 40)
            ));
        }
        let value = value.trim();
        if value.is_empty() || value.len() > MAX_INPUT || value.chars().any(char::is_control) {
            return Err(format!(
                "the answer must be 1 to {MAX_INPUT} bytes with no control characters"
            ));
        }
        let (id, browser) = {
            let mut current = self.lock();
            let Some(r) = current.as_mut() else {
                return Err("no sign-in is running".to_owned());
            };
            let Some(b) = r.browser.clone().filter(|_| !r.exchanging) else {
                return Err("the sign-in is not asking for anything now".to_owned());
            };
            r.exchanging = true;
            (r.id, b)
        };
        let value = value.to_owned();
        let deckd = deckd.clone();
        thread::spawn(move || {
            let login = &deckd.manager.login;
            match deckd.manager.chatgpt.browser_finish(&browser, &value) {
                Ok(creds) => login.end(&deckd, id, Ok(creds)),
                Err(e) => {
                    // A wrong paste asks again; the sign-in goes on.
                    let still = {
                        let mut current = login.lock();
                        match current.as_mut().filter(|r| r.id == id) {
                            Some(r) => {
                                r.exchanging = false;
                                true
                            }
                            None => false,
                        }
                    };
                    if still {
                        let mut s = state(LoginPhase::Input);
                        s.url = Some(browser.url.clone());
                        s.instructions = Some(clean_line(&format!("That did not work: {e}"), 500));
                        s.prompt = Some("Paste the address the browser ended on".to_owned());
                        emit(&deckd, s);
                    }
                }
            }
        });
        Ok(())
    }

    /// Stop the sign-in that runs; its last event is Failed. Nothing runs: fine.
    pub fn cancel(&self, deckd: &Arc<Deckd>) {
        let id = {
            let current = self.lock();
            let Some(r) = current.as_ref() else {
                return;
            };
            r.cancelled.store(true, Ordering::Relaxed);
            // A device code ends on its own thread at its next look.
            r.browser.as_ref().map(|_| r.id)
        };
        if let Some(id) = id {
            self.end(deckd, id, Err(CANCELLED.to_owned()));
        }
    }

    fn mine(&self, id: u64) -> bool {
        self.lock().as_ref().is_some_and(|r| r.id == id)
    }

    /// The sign-in `id` ended: store the tokens, tell the window. A sign-in
    /// that another one replaced ends quietly.
    fn end(&self, deckd: &Arc<Deckd>, id: u64, outcome: Result<Creds, String>) {
        {
            let mut current = self.lock();
            if current.as_ref().is_none_or(|r| r.id != id) {
                return;
            }
            *current = None;
        }
        let manager = &deckd.manager;
        let outcome = outcome.and_then(|c| manager.chatgpt.save(&deckd.secrets, &c).map(|()| c));
        match outcome {
            Ok(creds) => {
                deckd.log.line("manager signed in to ChatGPT");
                let mut s = state(LoginPhase::Done);
                s.instructions = Some(format!("Signed in as {}", creds.who()));
                emit(deckd, s);
            }
            Err(e) => {
                let e = clean_line(&e, 300);
                deckd
                    .log
                    .line(format!("manager sign-in to ChatGPT ended: {e}"));
                let mut s = state(LoginPhase::Failed);
                s.error = Some(e);
                emit(deckd, s);
            }
        }
    }
}

fn timed_out() -> String {
    format!(
        "the sign-in waited longer than {} minutes and was stopped",
        LIMIT.as_secs() / 60
    )
}
