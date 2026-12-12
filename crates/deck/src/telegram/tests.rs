//! The gateway against a fake Bot API on 127.0.0.1 and a fake deckd with
//! a real store in a temp folder.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::{
    Actor, Channel, Event, Lamp, ManagerSettings, PaneId, PaneInfo, PaneKind, PendingAction,
    PendingState, Presence, Priority, Request, Seq, Snapshot, TaskDraft, TaskId, TaskInfo,
    TaskStatus, TelegramState,
};
use serde_json::{Value, json};

use super::{Deck, Telegram};
use crate::manager::TurnOutcome;
use crate::manager::speech::Speech;
use crate::notify::{self, Observer};
use crate::paths::now;
use crate::store::{Store, TelegramRow};

const TOKEN: &str = "123:SECRET";
/// The paired account (a private chat has the user's id).
const ME: i64 = 1001;
const STRANGER: i64 = 666;
const PENDING: &str = "0123456789abcdef";

fn wait_until<T>(m: &Mutex<T>, cv: &Condvar, what: &str, f: impl Fn(&T) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut g = m.lock().unwrap();
    while !f(&g) {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for {what}");
        g = cv.wait_timeout(g, deadline - now).unwrap().0;
    }
}

// ---- the fake Bot API ----

#[derive(Default)]
struct BotState {
    updates: Vec<Value>,
    /// Every call: the method (or `file` for a download) and its body.
    calls: Vec<(String, Value)>,
    next_update: i64,
    next_message: i64,
}

#[derive(Clone)]
struct FakeBot {
    base: String,
    shared: Arc<(Mutex<BotState>, Condvar)>,
}

impl FakeBot {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let shared = Arc::new((Mutex::new(BotState::default()), Condvar::new()));
        let server = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                thread::spawn(move || serve(stream, &server));
            }
        });
        Self { base, shared }
    }

    /// Queue an update; answers its id.
    fn push(&self, mut update: Value) -> i64 {
        let (m, cv) = &*self.shared;
        let mut st = m.lock().unwrap();
        st.next_update += 1;
        let id = st.next_update;
        update["update_id"] = json!(id);
        st.updates.push(update);
        cv.notify_all();
        id
    }

    fn wait(&self, what: &str, f: impl Fn(&BotState) -> bool) {
        let (m, cv) = &*self.shared;
        wait_until(m, cv, what, f);
    }

    /// Wait until the poller asked for the updates after `id`: it asks
    /// only once it handled every update before.
    fn handled(&self, id: i64) {
        self.wait(&format!("update {id} to be handled"), |st| {
            st.calls
                .iter()
                .any(|(m, b)| m == "getUpdates" && b["offset"].as_i64().unwrap_or(0) > id)
        });
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        let st = self.shared.0.lock().unwrap();
        st.calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, b)| b.clone())
            .collect()
    }

    /// Messages without the notification buttons: (chat, text).
    fn replies(&self) -> Vec<(i64, String)> {
        self.calls("sendMessage")
            .into_iter()
            .filter(|b| !is_notification(b))
            .map(|b| (b["chat_id"].as_i64().unwrap(), text(&b)))
            .collect()
    }

    fn notifications(&self) -> Vec<String> {
        self.calls("sendMessage")
            .iter()
            .filter(|b| is_notification(b))
            .map(text)
            .collect()
    }
}

fn text(b: &Value) -> String {
    b["text"].as_str().unwrap_or_default().to_owned()
}

fn is_notification(b: &Value) -> bool {
    b["reply_markup"]
        .to_string()
        .contains("\"callback_data\":\"st\"")
}

fn notifications_in(st: &BotState) -> usize {
    st.calls
        .iter()
        .filter(|(m, b)| m == "sendMessage" && is_notification(b))
        .count()
}

fn serve(stream: TcpStream, shared: &(Mutex<BotState>, Condvar)) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, answer) = route(&path, body, shared);
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        answer.len()
    );
    let mut stream = stream;
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&answer);
}

fn route(path: &str, body: Value, shared: &(Mutex<BotState>, Condvar)) -> (&'static str, Vec<u8>) {
    let (m, cv) = shared;
    if let Some(file) = path.strip_prefix(&format!("/file/bot{TOKEN}/")) {
        m.lock()
            .unwrap()
            .calls
            .push(("file".to_owned(), json!(file)));
        cv.notify_all();
        return ("200 OK", b"OGGDATA".to_vec());
    }
    let Some(method) = path.strip_prefix(&format!("/bot{TOKEN}/")) else {
        return (
            "401 Unauthorized",
            br#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#.to_vec(),
        );
    };
    let mut st = m.lock().unwrap();
    st.calls.push((method.to_owned(), body.clone()));
    cv.notify_all();
    let result = match method {
        "getUpdates" => {
            let offset = body["offset"].as_i64().unwrap_or(0);
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                let fresh: Vec<Value> = st
                    .updates
                    .iter()
                    .filter(|u| u["update_id"].as_i64().unwrap() >= offset)
                    .cloned()
                    .collect();
                let now = Instant::now();
                if !fresh.is_empty() || now >= deadline {
                    break json!(fresh);
                }
                st = cv.wait_timeout(st, deadline - now).unwrap().0;
            }
        }
        "getMe" => json!({ "id": 1, "is_bot": true, "username": "deck_bot" }),
        "getFile" => json!({
            "file_id": body["file_id"],
            "file_path": "voice/file_1.oga",
            "file_size": 7,
        }),
        "sendMessage" => {
            st.next_message += 1;
            json!({
                "message_id": st.next_message,
                "date": 0,
                "chat": { "id": body["chat_id"], "type": "private" },
            })
        }
        _ => json!(true),
    };
    (
        "200 OK",
        serde_json::to_vec(&json!({ "ok": true, "result": result })).unwrap(),
    )
}

fn message(from: i64, text: &str, date: i64) -> Value {
    json!({ "message": {
        "message_id": 5,
        "date": date,
        "chat": { "id": from, "type": "private" },
        "from": { "id": from, "is_bot": false, "first_name": "Ann" },
        "text": text,
    }})
}

fn button(from: i64, data: &str) -> Value {
    json!({ "callback_query": {
        "id": format!("cb-{from}-{data}"),
        "from": { "id": from, "is_bot": false, "first_name": "Someone" },
        "message": {
            "message_id": 77,
            "date": now(),
            "chat": { "id": ME, "type": "private" },
            "text": "Approve? Mark T-4 Done",
        },
        "data": data,
    }})
}

// ---- the fake deckd ----

#[derive(Default)]
struct Seen {
    turns: Vec<String>,
    decisions: Vec<(String, bool, i64)>,
    created: Vec<TaskDraft>,
    /// Bytes and file type of each voice note handed to the speech tool.
    transcribed: Vec<(usize, String)>,
    events: Vec<Event>,
    logs: Vec<String>,
}

struct FakeDeck {
    store: Mutex<Store>,
    base: String,
    token: Option<String>,
    seen: Mutex<Seen>,
    cv: Condvar,
    window: AtomicBool,
    /// The rig's folder: `bin` (the speech tool, once installed), `tools`, `tmp`.
    root: PathBuf,
}

impl FakeDeck {
    fn new(db: &Path, base: &str, token: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            store: Mutex::new(Store::open(db).unwrap()),
            base: base.to_owned(),
            token: token.map(str::to_owned),
            seen: Mutex::new(Seen::default()),
            cv: Condvar::new(),
            window: AtomicBool::new(true),
            root: db.parent().unwrap().to_path_buf(),
        })
    }

    /// `PATH` with the rig's `bin` first.
    fn path(&self) -> std::ffi::OsString {
        format!("{}:/usr/bin:/bin", self.root.join("bin").display()).into()
    }

    fn note(&self, f: impl FnOnce(&mut Seen)) {
        f(&mut self.seen.lock().unwrap());
        self.cv.notify_all();
    }

    fn seen<R>(&self, f: impl FnOnce(&Seen) -> R) -> R {
        f(&self.seen.lock().unwrap())
    }

    fn row(&self) -> TelegramRow {
        self.store.lock().unwrap().telegram().unwrap()
    }
}

fn pending(id: &str, state: PendingState) -> PendingAction {
    PendingAction {
        id: id.to_owned(),
        channel: Channel::Telegram,
        summary: "Mark T-4 Done".to_owned(),
        tool: "complete_task".to_owned(),
        args: r#"{"task":"T-4"}"#.to_owned(),
        created: now(),
        expires: now() + 300,
        state,
        outcome: (state == PendingState::Done).then(|| "moved T-4 to Done".to_owned()),
    }
}

fn task_info(id: u64, draft: &TaskDraft) -> TaskInfo {
    TaskInfo {
        id: TaskId::new(id),
        title: draft.title.clone(),
        spec: draft.spec.clone(),
        status: draft.status,
        priority: Priority::Normal,
        labels: Vec::new(),
        repo: None,
        workspace: None,
        scope: Vec::new(),
        steps: Vec::new(),
        blocked: None,
        created_by: Actor::Telegram,
        created: now(),
        updated: now(),
        started: None,
        done: None,
        queued: None,
    }
}

impl Deck for FakeDeck {
    fn token(&self) -> Result<Option<String>, String> {
        Ok(self.token.clone())
    }

    fn token_set(&self) -> bool {
        self.token.is_some()
    }

    fn api_base(&self) -> Result<String, String> {
        Ok(self.base.clone())
    }

    fn load(&self) -> Result<TelegramRow, String> {
        self.store
            .lock()
            .unwrap()
            .telegram()
            .map_err(|e| e.to_string())
    }

    fn save(&self, row: &TelegramRow) -> Result<(), String> {
        self.store
            .lock()
            .unwrap()
            .put_telegram(row)
            .map_err(|e| e.to_string())
    }

    fn sent_log(&self, since: i64) -> Result<Vec<(String, i64)>, String> {
        self.store
            .lock()
            .unwrap()
            .notify_log(since)
            .map_err(|e| e.to_string())
    }

    fn put_sent(&self, key: &str, at: i64) -> Result<(), String> {
        self.store
            .lock()
            .unwrap()
            .put_notify_log(key, at)
            .map_err(|e| e.to_string())
    }

    fn settings(&self) -> ManagerSettings {
        ManagerSettings {
            model: None,
            voice: None,
            daily_tokens: 1000,
            daily_voice_minutes: 1,
            quiet_from: None,
            quiet_to: None,
            time_zone: None,
        }
    }

    fn digest(&self) -> String {
        "2 panes need you".to_owned()
    }

    fn turn(&self, text: &str) -> Result<TurnOutcome, String> {
        self.note(|s| s.turns.push(text.to_owned()));
        let pending = if text.contains("mark") {
            vec![pending(PENDING, PendingState::Waiting)]
        } else {
            Vec::new()
        };
        Ok(TurnOutcome {
            reply: format!("You asked: {text}"),
            pending,
        })
    }

    fn approve(&self, id: &str, user_id: i64) -> Result<PendingAction, String> {
        self.note(|s| s.decisions.push((id.to_owned(), true, user_id)));
        Ok(pending(id, PendingState::Done))
    }

    fn reject(&self, id: &str, user_id: i64) -> Result<PendingAction, String> {
        self.note(|s| s.decisions.push((id.to_owned(), false, user_id)));
        Ok(pending(id, PendingState::Rejected))
    }

    fn speech_ready(&self) -> bool {
        let path = self.path();
        let (tools, tmp) = (self.root.join("tools"), self.root.join("tmp"));
        Speech::find(&path, &tools, &tmp).is_some()
    }

    fn transcribe(&self, audio: &[u8], ext: &str) -> Result<String, String> {
        self.note(|s| s.transcribed.push((audio.len(), ext.to_owned())));
        let path = self.path();
        let (tools, tmp) = (self.root.join("tools"), self.root.join("tmp"));
        Speech::find(&path, &tools, &tmp)
            .ok_or("no speech tool")?
            .transcribe(audio, ext)
    }

    fn call(&self, req: Request) -> Result<Value, String> {
        match req {
            Request::TaskCreate(draft) => {
                let info = task_info(7, &draft);
                self.note(|s| s.created.push(draft));
                Ok(serde_json::to_value(info).unwrap())
            }
            Request::Snapshot => Ok(serde_json::to_value(Snapshot {
                boot: 1,
                seq: Seq(1, 0),
                panes: Vec::new(),
            })
            .unwrap()),
            Request::TaskList
            | Request::QueueList
            | Request::WorkspaceList
            | Request::UsageList => Ok(json!([])),
            other => Err(format!("{} is not in the fake", other.name())),
        }
    }

    fn emit(&self, event: Event) {
        self.note(|s| s.events.push(event));
    }

    fn log(&self, line: &str) {
        self.note(|s| s.logs.push(line.to_owned()));
    }

    fn disk_percent(&self) -> Result<u64, String> {
        Ok(10)
    }

    fn window_open(&self) -> bool {
        self.window.load(Ordering::Relaxed)
    }
}

// ---- the rig ----

struct Rig {
    bot: FakeBot,
    deck: Arc<FakeDeck>,
    tg: Arc<Telegram>,
    observer: Observer,
    db: PathBuf,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new(paired: bool) -> Self {
        Self::with_token(paired, Some(TOKEN))
    }

    fn with_token(paired: bool, token: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("deck.db");
        let bot = FakeBot::start();
        let deck = FakeDeck::new(&db, &bot.base, token);
        if paired {
            deck.save(&TelegramRow {
                user_id: Some(ME),
                chat_id: Some(ME),
                name: Some("Ann".to_owned()),
                ..TelegramRow::default()
            })
            .unwrap();
        }
        let (observer, notices) = notify::observer();
        let tg = Telegram::launch(deck.clone(), notices, 0);
        Self {
            bot,
            deck,
            tg,
            observer,
            db,
            _dir: dir,
        }
    }

    /// Stop deckd's gateway and start a new one on the same store.
    fn restart(&mut self) {
        self.tg.stop();
        self.deck = FakeDeck::new(&self.db, &self.bot.base, Some(TOKEN));
        let (observer, notices) = notify::observer();
        self.observer = observer;
        self.tg = Telegram::launch(self.deck.clone(), notices, 0);
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.tg.stop();
        // The token never reaches a log line or an event.
        self.deck.seen(|s| {
            for line in &s.logs {
                assert!(!line.contains("SECRET"), "{line}");
            }
            for e in &s.events {
                assert!(!format!("{e:?}").contains("SECRET"), "{e:?}");
            }
        });
    }
}

fn agent(id: u64, lamp: Lamp) -> PaneInfo {
    PaneInfo {
        id: PaneId::new(id),
        kind: PaneKind::Agent,
        title: format!("agent {id}"),
        cwd: "/w".to_owned(),
        harness: None,
        model: None,
        workspace: None,
        lamp,
        unseen: true,
        summary: None,
        session: None,
        exit: None,
        task: None,
        created: 0,
        voice: false,
    }
}

// ---- tests ----

#[test]
fn offsets_survive_a_restart_so_nothing_is_answered_twice() {
    let mut r = Rig::new(true);
    let first = r.bot.push(message(ME, "/status", now()));
    r.bot.handled(first);
    assert_eq!(r.bot.replies(), [(ME, "2 panes need you".to_owned())]);
    assert_eq!(r.deck.row().offset, first + 1);

    r.restart();
    let second = r.bot.push(message(ME, "/help", now()));
    r.bot.handled(second);
    let replies = r.bot.replies();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert!(replies[1].1.starts_with("Commands:"), "{replies:?}");
}

#[test]
fn a_stranger_gets_no_reply() {
    let r = Rig::new(true);
    r.bot.push(message(STRANGER, "/status", now()));
    r.bot.push(message(STRANGER, "what runs?", now()));
    r.bot.push(message(STRANGER, "/pair 123456", now()));
    // The paired account in a group is not a private chat either.
    let mut group = message(ME, "/status", now());
    group["message"]["chat"] = json!({ "id": -5, "type": "group" });
    r.bot.push(group);
    let last = r.bot.push(message(ME, "/help", now()));
    r.bot.handled(last);

    let replies = r.bot.replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0].0, ME);
    assert!(r.deck.seen(|s| s.turns.is_empty()));
    for method in ["sendMessage", "sendChatAction"] {
        assert!(
            r.bot
                .calls(method)
                .iter()
                .all(|b| b["chat_id"].as_i64() == Some(ME)),
            "{method} went to someone else"
        );
    }
}

#[test]
fn pairing_with_the_right_code_works_and_wrong_codes_get_no_answer() {
    let r = Rig::new(false);
    let code = r.tg.pair_code().unwrap();
    assert_eq!(code.code.len(), 6);
    assert!(code.code.bytes().all(|b| b.is_ascii_digit()));
    let stored = r.deck.row().pair_code_hash.unwrap();
    assert!(
        !stored.contains(&code.code),
        "the store keeps the code itself"
    );

    let wrong = if code.code == "000000" {
        "111111"
    } else {
        "000000"
    };
    r.bot.push(message(ME, &format!("/pair {wrong}"), now()));
    r.bot.push(message(ME, "/status", now()));
    let id = r
        .bot
        .push(message(ME, &format!("/pair {}", code.code), now()));
    r.bot.handled(id);

    assert_eq!(
        r.bot.replies(),
        [(
            ME,
            "Paired with your deck. Send /help for the commands.".to_owned()
        )]
    );
    let status = r.tg.status();
    assert_eq!(status.state, TelegramState::Paired);
    assert_eq!(status.paired_name.as_deref(), Some("Ann"));
    assert_eq!(status.bot.as_deref(), Some("@deck_bot"));
    let row = r.deck.row();
    assert_eq!((row.user_id, row.chat_id), (Some(ME), Some(ME)));
    assert_eq!(row.pair_code_hash, None);
    assert!(r.deck.seen(|s| s.events.iter().any(|e| matches!(
        e,
        Event::TelegramStatus(s) if s.state == TelegramState::Paired
    ))));

    // The code was single use.
    let again = r
        .bot
        .push(message(STRANGER, &format!("/pair {}", code.code), now()));
    r.bot.handled(again);
    assert_eq!(r.deck.row().user_id, Some(ME));
}

#[test]
fn five_wrong_codes_lock_pairing_for_ten_minutes() {
    let r = Rig::new(false);
    let code = r.tg.pair_code().unwrap();
    let wrong = if code.code == "000000" {
        "111111"
    } else {
        "000000"
    };
    for _ in 0..5 {
        r.bot
            .push(message(STRANGER, &format!("/pair {wrong}"), now()));
    }
    let last = r
        .bot
        .push(message(ME, &format!("/pair {}", code.code), now()));
    r.bot.handled(last);

    assert!(r.bot.replies().is_empty());
    assert_eq!(r.tg.status().state, TelegramState::Unpaired);
    let row = r.deck.row();
    assert_eq!(row.user_id, None);
    assert!(row.pair_locked_until.unwrap() >= now() + 9 * 60);
    let e = r.tg.pair_code().unwrap_err();
    assert!(e.contains("locked"), "{e}");
}

#[test]
fn status_and_new_work() {
    let r = Rig::new(true);
    r.bot.push(message(ME, "/status", now()));
    let id = r.bot.push(message(
        ME,
        "/new@deck_bot Fix the login page\nUsers see a 500.",
        now(),
    ));
    r.bot.handled(id);

    assert_eq!(
        r.bot.replies(),
        [
            (ME, "2 panes need you".to_owned()),
            (ME, "Made T-7 in Backlog: Fix the login page".to_owned()),
        ]
    );
    let created = r.deck.seen(|s| s.created.clone());
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].title, "Fix the login page");
    assert_eq!(created[0].spec, "Users see a 500.");
    assert_eq!(created[0].status, TaskStatus::Backlog);
}

#[test]
fn old_messages_are_answered_but_commands_that_act_wait() {
    let r = Rig::new(true);
    let old = now() - 20 * 60;
    r.bot.push(message(ME, "/new An old idea", old));
    r.bot.push(message(ME, "/mute 1h", old));
    let id = r.bot.push(message(ME, "what runs?", old));
    r.bot.handled(id);

    let replies = r.bot.replies();
    assert_eq!(replies.len(), 3, "{replies:?}");
    assert!(replies[0].1.contains("Send it again"), "{replies:?}");
    assert!(replies[1].1.contains("Send it again"), "{replies:?}");
    assert_eq!(replies[2].1, "You asked: what runs?");
    assert!(r.deck.seen(|s| s.created.is_empty()));
    assert_eq!(r.deck.row().muted_until, None);
}

#[test]
fn approve_buttons_work_only_for_the_paired_account() {
    let r = Rig::new(true);
    let id = r.bot.push(message(ME, "please mark T-4 done", now()));
    r.bot.handled(id);
    let cards: Vec<Value> = r
        .bot
        .calls("sendMessage")
        .into_iter()
        .filter(|b| {
            b["reply_markup"]
                .to_string()
                .contains(&format!("ap:{PENDING}"))
        })
        .collect();
    assert_eq!(cards.len(), 1);
    assert!(text(&cards[0]).starts_with("Approve? Mark T-4 Done"));
    assert!(
        cards[0]["reply_markup"]
            .to_string()
            .contains(&format!("rj:{PENDING}"))
    );

    r.bot.push(button(STRANGER, &format!("ap:{PENDING}")));
    let id = r.bot.push(button(ME, &format!("ap:{PENDING}")));
    r.bot.handled(id);
    assert_eq!(
        r.deck.seen(|s| s.decisions.clone()),
        [(PENDING.to_owned(), true, ME)]
    );
    let answers = r.bot.calls("answerCallbackQuery");
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(
        answers[0]["callback_query_id"],
        format!("cb-{ME}-ap:{PENDING}")
    );
    assert_eq!(answers[0]["text"], "Approved and done: moved T-4 to Done");
    let edits = r.bot.calls("editMessageText");
    assert_eq!(edits.len(), 1);
    assert_eq!(
        (
            edits[0]["chat_id"].as_i64(),
            edits[0]["message_id"].as_i64()
        ),
        (Some(ME), Some(77))
    );
    assert_eq!(
        text(&edits[0]),
        "Approve? Mark T-4 Done\n\nApproved and done: moved T-4 to Done"
    );

    // A button with a bad id never reaches the manager; Reject does.
    r.bot.push(button(ME, "ap:../../etc"));
    let id = r.bot.push(button(ME, &format!("rj:{PENDING}")));
    r.bot.handled(id);
    assert_eq!(
        r.deck.seen(|s| s.decisions.clone()),
        [
            (PENDING.to_owned(), true, ME),
            (PENDING.to_owned(), false, ME)
        ]
    );
    let answers = r.bot.calls("answerCallbackQuery");
    assert_eq!(answers[1]["text"], "That button is not valid.");
    assert_eq!(answers[2]["text"], "Rejected.");
}

#[test]
fn voice_notes_are_transcribed_on_the_host_shown_and_answered() {
    let r = Rig::new(true);
    let voice = || {
        let mut voice = message(ME, "", now());
        voice["message"].as_object_mut().unwrap().remove("text");
        voice["message"]["voice"] =
            json!({ "file_id": "F1", "mime_type": "audio/ogg", "file_size": 7, "duration": 2 });
        voice
    };
    // Without the speech tool nothing is fetched.
    let id = r.bot.push(voice());
    r.bot.handled(id);
    assert!(r.bot.calls("file").is_empty());
    assert_eq!(
        r.bot.replies(),
        [(
            ME,
            "Voice notes need the local speech tool: Settings → VPS setup → whisper.".to_owned()
        )]
    );

    crate::manager::speech::install_fake(&r.deck.root.join("bin"), "what is\n  running\n");
    let id = r.bot.push(voice());
    r.bot.handled(id);
    assert_eq!(r.bot.calls("file"), [json!("voice/file_1.oga")]);
    assert_eq!(
        r.deck.seen(|s| s.transcribed.clone()),
        [(7, "ogg".to_owned())]
    );
    assert_eq!(
        r.bot.replies()[1..],
        [
            (ME, "You said: what is running".to_owned()),
            (ME, "You asked: what is running".to_owned()),
        ]
    );
}

#[test]
fn notifications_go_out_when_away_and_snooze_leaves_only_errors() {
    let r = Rig::new(true);
    r.bot
        .wait("the start notice", |st| notifications_in(st) == 1);
    assert_eq!(r.bot.notifications(), ["deckd started again on the host."]);

    r.observer
        .observe(&Event::PaneUpdated(agent(1, Lamp::NeedsYou)));
    r.bot
        .wait("the first notice", |st| notifications_in(st) == 2);
    assert_eq!(r.bot.notifications()[1], "agent 1 (p1): needs you");

    let id = r.bot.push(button(ME, "sn"));
    r.bot.handled(id);
    assert!(r.tg.status().muted_until.is_some_and(|t| t > now() + 3500));
    assert_eq!(
        r.bot.calls("answerCallbackQuery")[0]["text"],
        "Muted for 1 h. Errors still come through; /mute off ends it."
    );

    r.observer
        .observe(&Event::PaneUpdated(agent(2, Lamp::NeedsYou)));
    r.observer
        .observe(&Event::PaneUpdated(agent(3, Lamp::Error)));
    r.bot
        .wait("the error notice", |st| notifications_in(st) == 3);
    assert_eq!(r.bot.notifications()[2], "agent 3 (p3): error");
}

#[test]
fn a_refused_token_shows_as_an_error_without_the_token() {
    let r = Rig::with_token(false, Some("999:SECRET"));
    let (m, cv) = (&r.deck.seen, &r.deck.cv);
    wait_until(m, cv, "an error status", |s| {
        s.events
            .iter()
            .any(|e| matches!(e, Event::TelegramStatus(t) if t.state == TelegramState::Error))
    });
    let status = r.tg.status();
    assert_eq!(status.state, TelegramState::Error);
    assert_eq!(
        status.detail.as_deref(),
        Some("Telegram answered 401: Unauthorized")
    );
    assert!(r.tg.pair_code().is_ok());

    let off = Rig::with_token(false, None);
    assert_eq!(off.tg.status().state, TelegramState::Off);
    assert!(off.tg.pair_code().is_err());
    assert!(off.tg.test().is_err());
}

#[test]
fn you_count_as_present_only_in_an_open_focused_window_used_in_the_last_5_minutes() {
    let r = Rig::new(true);
    let at = now();
    let present = |r: &Rig| r.tg.context(at, false, true).present;
    assert!(!present(&r), "no presence yet");
    r.tg.presence(Presence {
        focused: true,
        last_input: at - 60,
    });
    assert!(present(&r));
    r.deck.window.store(false, Ordering::Relaxed);
    assert!(!present(&r), "the app closed");
    r.deck.window.store(true, Ordering::Relaxed);
    r.tg.presence(Presence {
        focused: true,
        last_input: at - 5 * 60,
    });
    assert!(!present(&r), "idle for 5 minutes");
    r.tg.presence(Presence {
        focused: false,
        last_input: at,
    });
    assert!(!present(&r), "not focused");
    assert!(!r.tg.context(at, false, false).paired, "no token");
}

#[test]
fn a_new_bot_starts_from_its_first_update() {
    let mut r = Rig::new(true);
    r.tg.stop();
    // The offset of another bot, far above this bot's update ids.
    r.deck
        .save(&TelegramRow {
            bot_id: Some(99),
            offset: 500,
            user_id: Some(ME),
            chat_id: Some(ME),
            ..TelegramRow::default()
        })
        .unwrap();
    r.restart();
    let id = r.bot.push(message(ME, "/help", now()));
    r.bot.handled(id);
    assert_eq!(r.bot.replies().len(), 1);
    let row = r.deck.row();
    assert_eq!((row.bot_id, row.offset), (Some(1), id + 1));
}
