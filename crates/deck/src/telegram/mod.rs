//! The Telegram gateway (SPEC 17): long polling of the Bot API, pairing
//! with a one-time code, commands, chat with the manager, approval buttons
//! bound to the paired account, and voice notes. Notifications are decided
//! in `crate::notify` and sent from here.
//!
//! Two threads: the poller answers updates in order, one chat at a time;
//! the notifier turns deckd's events into messages. Both idle while no bot
//! token is stored. The token comes only from the secrets file and lives
//! only in request URLs, which are never logged.

mod api;
mod chat;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use deck_proto::text::clean_paste;
use deck_proto::{
    Actor, Channel, ClientKind, Event, ManagerSettings, PairCode, PendingAction, Presence, Request,
    SecretName, TelegramState, TelegramStatus,
};
use sha2::{Digest, Sha256};

use crate::manager::{Approver, TurnOutcome};
use crate::notify::{self, Ctx, Notices};
use crate::paths::now;
use crate::serve::Deckd;
use crate::store::TelegramRow;
use api::Bot;

/// A pairing code lives this long.
const PAIR_TTL: i64 = 10 * 60;
/// Wrong codes before pairing locks, and how long it stays locked.
const MAX_PAIR_FAILURES: u32 = 5;
const PAIR_LOCK: i64 = 10 * 60;
/// The wait after a failed poll, doubling from the first to the last.
const BACKOFF_MIN: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// With no token the poller looks again this often, since the secrets file
/// can change by hand.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
const DEFAULT_API: &str = "https://api.telegram.org";

/// What the gateway needs from deckd: `Deckd` in the product, a fake in
/// tests.
pub trait Deck: Send + Sync + 'static {
    /// The bot token from the secrets file; `None` when none is stored.
    fn token(&self) -> Result<Option<String>, String>;
    fn token_set(&self) -> bool;
    /// `[telegram] api_base`, checked.
    fn api_base(&self) -> Result<String, String>;
    fn load(&self) -> Result<TelegramRow, String>;
    fn save(&self, row: &TelegramRow) -> Result<(), String>;
    /// Notification keys and when they last sent a message, from `since` on.
    fn sent_log(&self, since: i64) -> Result<Vec<(String, i64)>, String>;
    fn put_sent(&self, key: &str, at: i64) -> Result<(), String>;
    /// The manager's settings, for quiet hours.
    fn settings(&self) -> ManagerSettings;
    /// The `status_digest` answer, for `/status`.
    fn digest(&self) -> String;
    /// One manager turn in the Telegram channel.
    fn turn(&self, text: &str) -> Result<TurnOutcome, String>;
    fn approve(&self, id: &str, user_id: i64) -> Result<PendingAction, String>;
    fn reject(&self, id: &str, user_id: i64) -> Result<PendingAction, String>;
    /// The local speech tool is installed.
    fn speech_ready(&self) -> bool;
    /// The words of a voice note; `ext` is its file type (`ogg`, `mp3`…).
    fn transcribe(&self, audio: &[u8], ext: &str) -> Result<String, String>;
    /// Run a deckd command with the manager's scope, as Telegram.
    fn call(&self, req: Request) -> Result<serde_json::Value, String>;
    fn emit(&self, event: Event);
    fn log(&self, line: &str);
    /// The percent used of the disk that holds deckd's home.
    fn disk_percent(&self) -> Result<u64, String>;
    /// A window is connected.
    fn window_open(&self) -> bool;
}

pub struct Telegram {
    deck: Arc<dyn Deck>,
    /// The `telegram` row; every change is written through to the store.
    link: Mutex<TelegramRow>,
    shown: Mutex<Shown>,
    presence: Mutex<Option<Presence>>,
    /// Bumped by `reload` (and by `stop` in tests); the poller sleeps on it.
    generation: Mutex<u64>,
    wake: Condvar,
    stop: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// What the status shows beyond the stored row.
#[derive(Default)]
struct Shown {
    bot: Option<String>,
    /// Why polling fails.
    error: Option<String>,
    /// The status last sent to the windows.
    last: Option<TelegramStatus>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Telegram {
    /// Start the poller and the notifier. They idle while no token is stored.
    pub fn start(deckd: Arc<Deckd>, notices: Notices) -> Arc<Self> {
        Self::launch(Arc::new(Live(deckd)), notices, notify::GATHER)
    }

    fn launch(deck: Arc<dyn Deck>, notices: Notices, gather: i64) -> Arc<Self> {
        let link = deck.load().unwrap_or_else(|e| {
            deck.log(&format!("telegram: {e}"));
            TelegramRow::default()
        });
        let tg = Arc::new(Self {
            deck,
            link: Mutex::new(link),
            shown: Mutex::new(Shown::default()),
            presence: Mutex::new(None),
            generation: Mutex::new(0),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
        });
        let poller = tg.clone();
        let notifier = tg.clone();
        let threads = vec![
            thread::spawn(move || poller.poll()),
            thread::spawn(move || notify::run(&notifier, &notices, gather)),
        ];
        *lock(&tg.threads) = threads;
        tg
    }

    pub fn status(&self) -> TelegramStatus {
        let at = now();
        let (paired, name, muted_until) = {
            let l = lock(&self.link);
            (
                l.user_id.is_some(),
                l.name.clone(),
                l.muted_until.filter(|t| *t > at),
            )
        };
        let token = self.deck.token_set();
        let shown = lock(&self.shown);
        let state = if !token {
            TelegramState::Off
        } else if shown.error.is_some() {
            TelegramState::Error
        } else if paired {
            TelegramState::Paired
        } else {
            TelegramState::Unpaired
        };
        TelegramStatus {
            state,
            bot: shown.bot.clone().filter(|_| token),
            paired_name: name.filter(|_| paired),
            muted_until,
            detail: shown.error.clone().filter(|_| token),
        }
    }

    /// A new one-time code for `/pair <code>`. Only its salted hash is kept.
    pub fn pair_code(&self) -> Result<PairCode, String> {
        if !self.deck.token_set() {
            return Err("add the bot token first".to_owned());
        }
        let at = now();
        let code = random_code()?;
        let hash = hash_code(&code)?;
        self.update(|l| {
            if let Some(until) = l.pair_locked_until.filter(|t| *t > at) {
                return Err(format!(
                    "pairing is locked for {} more minute(s) after {MAX_PAIR_FAILURES} wrong codes",
                    (until - at + 59) / 60
                ));
            }
            l.pair_code_hash = Some(hash);
            l.pair_expires = Some(at + PAIR_TTL);
            l.pair_failures = 0;
            l.pair_locked_until = None;
            Ok(())
        })?;
        Ok(PairCode {
            code,
            expires: at + PAIR_TTL,
        })
    }

    pub fn unpair(&self) -> Result<(), String> {
        self.update(|l| {
            l.user_id = None;
            l.chat_id = None;
            l.name = None;
            l.muted_until = None;
            Ok(())
        })?;
        self.changed();
        Ok(())
    }

    /// Send a test message to the paired chat.
    pub fn test(&self) -> Result<(), String> {
        self.send_plain("Test message from your deck. Its answers and notifications come here.")
    }

    /// The manager's `notify` tool: plain text to the paired chat.
    pub fn send_text(&self, text: &str) -> Result<(), String> {
        let text = clean_paste(text, 4 * api::MAX_TEXT);
        if text.trim().is_empty() {
            return Err("the message is empty".to_owned());
        }
        self.send_plain(&api::cut(&text, api::MAX_TEXT - 1))
    }

    /// The window's focus and last input, for the notification policy.
    pub fn presence(&self, p: Presence) {
        *lock(&self.presence) = Some(p);
    }

    /// The token changed: poll with the new one (or stop polling) now.
    pub fn reload(&self) {
        {
            let mut shown = lock(&self.shown);
            shown.bot = None;
            shown.error = None;
        }
        *lock(&self.generation) += 1;
        self.wake.notify_all();
        self.changed();
    }

    // ---- for the notifier ----

    pub(crate) fn deck(&self) -> &dyn Deck {
        &*self.deck
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// `token`: a bot token is stored, so messages can go out.
    pub(crate) fn context(&self, now: i64, quiet: bool, token: bool) -> Ctx {
        let (paired, muted) = {
            let l = lock(&self.link);
            (
                token && l.chat_id.is_some(),
                l.muted_until.is_some_and(|t| t > now),
            )
        };
        // A closed app counts as away, however recent its last input.
        let present = lock(&self.presence)
            .is_some_and(|p| p.focused && now - p.last_input < notify::PRESENT_FOR)
            && self.deck.window_open();
        Ctx {
            now,
            paired,
            present,
            muted,
            quiet,
        }
    }

    /// A notification, with its Status and Snooze buttons.
    pub(crate) fn notify(&self, text: &str) -> Result<(), String> {
        let (bot, chat) = self.paired_bot()?;
        let buttons = [("Status", "st".to_owned()), ("Snooze 1 h", "sn".to_owned())];
        bot.send(chat, &api::cut(text, api::MAX_TEXT - 1), &buttons)
    }

    // ---- inside ----

    fn send_plain(&self, text: &str) -> Result<(), String> {
        let (bot, chat) = self.paired_bot()?;
        bot.send(chat, text, &[])
    }

    fn paired_bot(&self) -> Result<(Bot, i64), String> {
        let chat = lock(&self.link)
            .chat_id
            .ok_or("nobody is paired with the bot yet")?;
        let bot = self.bot()?.ok_or("add the bot token first")?;
        Ok((bot, chat))
    }

    fn bot(&self) -> Result<Option<Bot>, String> {
        let Some(token) = self.deck.token()? else {
            return Ok(None);
        };
        let base = self.deck.api_base()?;
        Ok(Some(Bot::new(&base, &token)))
    }

    fn read<R>(&self, f: impl FnOnce(&TelegramRow) -> R) -> R {
        f(&lock(&self.link))
    }

    /// Change the row and store it when it changed; when it cannot be
    /// stored, nothing changes. The lock is held while it is written, so
    /// writes reach the store in order.
    fn update<R>(
        &self,
        f: impl FnOnce(&mut TelegramRow) -> Result<R, String>,
    ) -> Result<R, String> {
        let mut link = lock(&self.link);
        let mut next = link.clone();
        let r = f(&mut next)?;
        if next != *link {
            if let Err(e) = self.deck.save(&next) {
                self.deck
                    .log(&format!("telegram: cannot save its state: {e}"));
                return Err(e);
            }
            *link = next;
        }
        Ok(r)
    }

    /// Tell the windows when the status changed.
    fn changed(&self) {
        let status = self.status();
        {
            let mut shown = lock(&self.shown);
            if shown.last.as_ref() == Some(&status) {
                return;
            }
            shown.last = Some(status.clone());
        }
        self.deck.emit(Event::TelegramStatus(status));
    }

    /// Show why polling fails, and log each new reason once.
    fn set_error(&self, error: Option<String>) {
        let fresh = {
            let mut shown = lock(&self.shown);
            let fresh = error.is_some() && shown.error != error;
            shown.error.clone_from(&error);
            fresh
        };
        if let Some(e) = error.filter(|_| fresh) {
            self.deck.log(&format!("telegram: {e}"));
        }
        self.changed();
    }

    fn poll(&self) {
        let mut backoff = BACKOFF_MIN;
        while !self.stopped() {
            let seen = *lock(&self.generation);
            match self.poll_once() {
                Ok(true) => backoff = BACKOFF_MIN,
                Ok(false) => {
                    self.set_error(None);
                    self.sleep(seen, IDLE_RECHECK);
                }
                Err(e) => {
                    self.set_error(Some(e));
                    self.sleep(seen, backoff);
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }

    /// One long poll and the updates it brought. False with no token.
    fn poll_once(&self) -> Result<bool, String> {
        let Some(bot) = self.bot()? else {
            return Ok(false);
        };
        if lock(&self.shown).bot.is_none() {
            let (id, name) = bot.me()?;
            // Update ids count for one bot: a new bot starts from its first.
            self.update(|l| {
                if l.bot_id != Some(id) {
                    l.bot_id = Some(id);
                    l.offset = 0;
                }
                Ok(())
            })?;
            lock(&self.shown).bot = Some(name);
        }
        let offset = self.read(|l| l.offset);
        let updates = bot.updates(offset)?;
        self.set_error(None);
        let Some(last) = updates
            .iter()
            .filter_map(|u| u.get("update_id")?.as_i64())
            .max()
        else {
            return Ok(true);
        };
        // Stored before any is handled, so a restart never answers one
        // twice. When it cannot be stored, none is handled.
        self.update(|l| {
            l.offset = l.offset.max(last + 1);
            Ok(())
        })?;
        for u in updates {
            if let Ok(update) = serde_json::from_value::<api::Update>(u) {
                self.handle(&bot, update);
            }
        }
        Ok(true)
    }

    /// Sleep until `reload`, `stop` or the timeout.
    fn sleep(&self, seen: u64, timeout: Duration) {
        let generation = lock(&self.generation);
        let _ = self
            .wake
            .wait_timeout_while(generation, timeout, |g| *g == seen);
    }

    #[cfg(test)]
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        *lock(&self.generation) += 1;
        self.wake.notify_all();
        let threads = std::mem::take(&mut *lock(&self.threads));
        for t in threads {
            let _ = t.join();
        }
    }
}

/// A random 6-digit code.
fn random_code() -> Result<String, String> {
    loop {
        let mut b = [0u8; 4];
        crate::secrets::random_bytes(&mut b)?;
        let n = u32::from_le_bytes(b);
        // Below a multiple of a million, so every code is as likely.
        if n < 4_294_000_000 {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}

/// `salt$sha256(salt:code)`.
fn hash_code(code: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    crate::secrets::random_bytes(&mut salt)?;
    let salt = crate::http::hex(&salt);
    let hash = code_digest(&salt, code);
    Ok(format!("{salt}${hash}"))
}

fn code_digest(salt: &str, code: &str) -> String {
    crate::http::hex(&Sha256::digest(format!("{salt}:{code}").as_bytes()))
}

fn code_matches(stored: &str, code: &str) -> bool {
    stored
        .split_once('$')
        .is_some_and(|(salt, hash)| code_digest(salt, code) == hash)
}

/// `[telegram] api_base` in `config.toml`: https, or http on this machine
/// (tests run a fake Bot API there).
fn api_base(config: &Path) -> Result<String, String> {
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", config.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| format!("bad {}: {e}", config.display()))?;
    let base = table
        .get("telegram")
        .and_then(|t| t.get("api_base"))
        .and_then(toml::Value::as_str)
        .unwrap_or(DEFAULT_API)
        .trim_end_matches('/');
    crate::http::check_url(base).map_err(|_| {
        "[telegram] api_base must be an https URL (or http on localhost)".to_owned()
    })?;
    Ok(base.to_owned())
}

/// deckd itself.
struct Live(Arc<Deckd>);

impl Deck for Live {
    fn token(&self) -> Result<Option<String>, String> {
        self.0.secrets.get(SecretName::TelegramToken)
    }

    fn token_set(&self) -> bool {
        self.0.secrets.is_set(SecretName::TelegramToken)
    }

    fn api_base(&self) -> Result<String, String> {
        api_base(&self.0.paths.config)
    }

    fn load(&self) -> Result<TelegramRow, String> {
        self.0
            .with_store(|s| s.telegram())
            .map_err(|e| e.to_string())
    }

    fn save(&self, row: &TelegramRow) -> Result<(), String> {
        self.0
            .with_store(|s| s.put_telegram(row))
            .map_err(|e| e.to_string())
    }

    fn sent_log(&self, since: i64) -> Result<Vec<(String, i64)>, String> {
        self.0
            .with_store(|s| s.notify_log(since))
            .map_err(|e| e.to_string())
    }

    fn put_sent(&self, key: &str, at: i64) -> Result<(), String> {
        self.0
            .with_store(|s| s.put_notify_log(key, at))
            .map_err(|e| e.to_string())
    }

    fn settings(&self) -> ManagerSettings {
        self.0.manager.settings()
    }

    fn digest(&self) -> String {
        self.0.manager.digest(&self.0)
    }

    fn turn(&self, text: &str) -> Result<TurnOutcome, String> {
        self.0.manager.turn(&self.0, Channel::Telegram, text)
    }

    fn approve(&self, id: &str, user_id: i64) -> Result<PendingAction, String> {
        self.0
            .manager
            .approve(&self.0, id, Approver::Telegram { user_id })
    }

    fn reject(&self, id: &str, user_id: i64) -> Result<PendingAction, String> {
        self.0
            .manager
            .reject(&self.0, id, Approver::Telegram { user_id })
    }

    fn speech_ready(&self) -> bool {
        self.0.manager.speech_ready(&self.0)
    }

    fn transcribe(&self, audio: &[u8], ext: &str) -> Result<String, String> {
        self.0.manager.transcribe(&self.0, audio, ext)
    }

    fn call(&self, req: Request) -> Result<serde_json::Value, String> {
        self.0.run_as(req, ClientKind::Manager, Actor::Telegram)
    }

    fn emit(&self, event: Event) {
        self.0.emit(event);
    }

    fn log(&self, line: &str) {
        self.0.log.line(line);
    }

    fn disk_percent(&self) -> Result<u64, String> {
        crate::doctor::disk_use(&self.0.paths.home)
            .map(|(percent, _)| percent)
            .map_err(|e| e.to_string())
    }

    fn window_open(&self) -> bool {
        self.0.windows() > 0
    }
}
