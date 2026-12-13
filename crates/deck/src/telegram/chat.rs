//! What the bot does with each update: pairing, commands, chat with the
//! manager, approval buttons and voice notes. Only the paired account gets
//! an answer; anyone else gets nothing, so a stranger learns nothing.

use deck_proto::manager::{MAX_MANAGER_TEXT, check_pending_id};
use deck_proto::tasks::MAX_SPEC;
use deck_proto::text::{clean_line, clean_paste};
use deck_proto::{
    MAX_TITLE, PendingAction, PendingState, Priority, Request, StepStatus, TaskDraft, TaskId,
    TaskInfo, TaskStatus, UsageReport, UsageWindowInfo,
};
use serde::de::DeserializeOwned;

use super::api::{self, Bot, Callback, Message, Update, User, Voice};
use super::{MAX_PAIR_FAILURES, PAIR_LOCK, Telegram, code_matches};
use crate::paths::now;
use crate::tasks::status_name;

/// A message older than this came from the backlog while deckd was away:
/// commands that act wait until you send them again.
const STALE: i64 = 15 * 60;
/// A reply is at most this many messages.
const MAX_PARTS: usize = 5;
/// Lines of a list.
const MAX_LIST: usize = 40;

const HELP: &str = "Commands:
/status – what the deck is doing
/tasks – open tasks
/queue – the queue
/task T-42 – one task
/new <text> – a new task in Backlog
/usage – quota left for each harness
/mute 1h, /mute 30m, /mute off – pause notifications (errors still come)
/help – this list
Anything else goes to the manager. Voice notes work too.";

/// What a `/pair` did.
enum Pairing {
    Paired,
    Wrong,
    Locked,
    /// No code is open: nothing happens.
    Closed,
}

impl Telegram {
    pub(super) fn handle(&self, bot: &Bot, update: Update) {
        if let Some(m) = update.message {
            self.message(bot, &m);
        } else if let Some(q) = update.callback_query {
            self.callback(bot, &q);
        }
    }

    fn message(&self, bot: &Bot, m: &Message) {
        if m.chat.kind != "private" {
            return;
        }
        let Some(from) = m.from.as_ref().filter(|u| !u.is_bot) else {
            return;
        };
        let text = m.text.as_deref().map(|t| clean_paste(t, MAX_MANAGER_TEXT));
        let cmd = text.as_deref().and_then(command);
        // Pairing is open to whoever holds the code.
        if let Some(("pair", code)) = cmd.as_ref().map(|(c, a)| (c.as_str(), *a)) {
            self.pair(bot, from, m.chat.id, code);
            return;
        }
        if self.read(|l| l.user_id) != Some(from.id) {
            return;
        }
        let chat = m.chat.id;
        if let Some(v) = m.voice.as_ref().or(m.audio.as_ref()) {
            self.voice(bot, chat, v);
            return;
        }
        let stale = now() - m.date > STALE;
        match (cmd, text.as_deref()) {
            (Some((name, arg)), _) => self.command(bot, chat, &name, arg, stale),
            (None, Some(t)) if !t.trim().is_empty() => self.chat(bot, chat, t),
            _ => self.reply(bot, chat, "I read text and voice notes."),
        }
    }

    fn pair(&self, bot: &Bot, from: &User, chat: i64, code: &str) {
        let at = now();
        let done = self.update(|l| {
            let open = l.pair_locked_until.is_none_or(|t| t <= at)
                && l.pair_expires.is_some_and(|t| t > at);
            let Some(hash) = l.pair_code_hash.as_deref().filter(|_| open) else {
                return Ok(Pairing::Closed);
            };
            if code_matches(hash, code) {
                l.user_id = Some(from.id);
                l.chat_id = Some(chat);
                l.name = Some(display_name(from));
                l.muted_until = None;
                l.pair_code_hash = None;
                l.pair_expires = None;
                l.pair_failures = 0;
                return Ok(Pairing::Paired);
            }
            l.pair_failures += 1;
            if l.pair_failures < MAX_PAIR_FAILURES {
                return Ok(Pairing::Wrong);
            }
            // The code is spent; a new one can be made once the lock ends.
            l.pair_failures = 0;
            l.pair_code_hash = None;
            l.pair_expires = None;
            l.pair_locked_until = Some(at + PAIR_LOCK);
            Ok(Pairing::Locked)
        });
        match done {
            Ok(Pairing::Paired) => {
                self.deck.log("telegram: paired");
                self.changed();
                self.reply(
                    bot,
                    chat,
                    "Paired with your deck. Send /help for the commands.",
                );
            }
            Ok(Pairing::Locked) => self.deck.log(&format!(
                "telegram: {MAX_PAIR_FAILURES} wrong pairing codes; pairing is locked for 10 minutes"
            )),
            Ok(Pairing::Wrong | Pairing::Closed) | Err(_) => {}
        }
    }

    fn command(&self, bot: &Bot, chat: i64, name: &str, arg: &str, stale: bool) {
        let text = match name {
            "start" | "help" => HELP.to_owned(),
            "status" => self.deck.digest(),
            "tasks" => self
                .fetch::<Vec<TaskInfo>>(Request::TaskList)
                .map_or_else(|e| e, |t| tasks_text(&t)),
            "queue" => self.queue_text(),
            "task" => self.task_text(arg),
            "usage" => self
                .fetch::<Vec<UsageReport>>(Request::UsageList)
                .map_or_else(|e| e, |u| usage_text(&u, now())),
            "new" | "mute" if stale => format!(
                "This /{name} came while the deck was away, more than 15 minutes ago. \
                 Send it again if you still want it."
            ),
            "new" => self.new_task(arg),
            "mute" => self.mute(arg),
            other => format!(
                "I don't know /{}. Send /help for the commands.",
                clean_line(other, 32)
            ),
        };
        self.reply(bot, chat, &text);
    }

    /// Free text: one manager turn, its answer, and a card with buttons for
    /// each action that needs your OK.
    fn chat(&self, bot: &Bot, chat: i64, text: &str) {
        bot.typing(chat);
        match self.deck.turn(text) {
            Ok(outcome) => {
                if !outcome.reply.trim().is_empty() {
                    self.reply(bot, chat, &outcome.reply);
                }
                for p in &outcome.pending {
                    self.ask(bot, chat, p);
                }
            }
            Err(e) => self.reply(bot, chat, &format!("The manager could not answer: {e}")),
        }
    }

    fn ask(&self, bot: &Bot, chat: i64, p: &PendingAction) {
        let minutes = ((p.expires - now()).max(0) + 59) / 60;
        let text = format!(
            "Approve? {}\n{} {}\nIt expires in {minutes} min.",
            clean_line(&p.summary, 300),
            clean_line(&p.tool, 64),
            api::cut(&clean_paste(&p.args, 8 * 1024), 1000),
        );
        let buttons = [
            ("Approve", format!("ap:{}", p.id)),
            ("Reject", format!("rj:{}", p.id)),
        ];
        if let Err(e) = bot.send(chat, &text, &buttons) {
            self.deck
                .log(&format!("telegram: cannot send an approval card: {e}"));
        }
    }

    fn callback(&self, bot: &Bot, q: &Callback) {
        let Some(user) = self.read(|l| l.user_id) else {
            return;
        };
        // Buttons are bound to the paired account: anyone else gets nothing.
        if q.from.id != user {
            return;
        }
        let data = q.data.as_deref().unwrap_or("");
        let (note, outcome) = match data.split_once(':') {
            Some(("ap", id)) => self.decide(id, user, true),
            Some(("rj", id)) => self.decide(id, user, false),
            _ if data == "sn" => (self.mute_for(3600), None),
            _ => (String::new(), None),
        };
        if let Err(e) = bot.answer_callback(&q.id, &note) {
            self.deck
                .log(&format!("telegram: cannot answer a button: {e}"));
        }
        if data == "st" {
            if let Some(chat) = self.read(|l| l.chat_id) {
                let digest = self.deck.digest();
                self.reply(bot, chat, &digest);
            }
        }
        if let (Some(line), Some(m)) = (outcome, q.message.as_ref()) {
            let before = m.text.as_deref().unwrap_or("");
            let text = if before.is_empty() {
                line
            } else {
                format!("{before}\n\n{line}")
            };
            if let Err(e) = bot.edit(m.chat.id, m.message_id, &api::cut(&text, api::MAX_TEXT - 1)) {
                self.deck
                    .log(&format!("telegram: cannot update an approval card: {e}"));
            }
        }
    }

    /// Approve or reject a pending action. Answers the button's note and
    /// the line that goes under the card.
    fn decide(&self, id: &str, user: i64, approve: bool) -> (String, Option<String>) {
        if check_pending_id(id).is_err() {
            return ("That button is not valid.".to_owned(), None);
        }
        let done = if approve {
            self.deck.approve(id, user)
        } else {
            self.deck.reject(id, user)
        };
        match done {
            Ok(p) => {
                let line = outcome_line(&p);
                (line.clone(), Some(line))
            }
            Err(e) => {
                let e = clean_line(&e, 500);
                (e.clone(), Some(format!("Not done: {e}")))
            }
        }
    }

    fn voice(&self, bot: &Bot, chat: i64, v: &Voice) {
        if !self.deck.speech_ready() {
            self.reply(bot, chat, crate::manager::NO_SPEECH_TOOL);
            return;
        }
        if v.file_size.is_some_and(|n| n > api::MAX_FILE as u64) {
            self.reply(
                bot,
                chat,
                "That voice note is too large: the limit is 20 MB.",
            );
            return;
        }
        let audio = match bot.download(&v.file_id) {
            Ok(a) => a,
            Err(e) => {
                self.reply(bot, chat, &format!("Could not fetch the voice note: {e}"));
                return;
            }
        };
        let mime = v
            .mime_type
            .as_deref()
            .filter(|m| mime_ok(m))
            .unwrap_or("audio/ogg");
        let ext = match mime {
            "audio/mpeg" => "mp3",
            "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
            "audio/wav" | "audio/x-wav" => "wav",
            "audio/webm" => "webm",
            _ => "ogg",
        };
        bot.typing(chat);
        let heard = match self.deck.transcribe(&audio, ext) {
            Ok(t) => clean_paste(t.trim(), MAX_MANAGER_TEXT),
            Err(e) => {
                self.reply(
                    bot,
                    chat,
                    &format!("Could not transcribe the voice note: {e}"),
                );
                return;
            }
        };
        if heard.trim().is_empty() {
            self.reply(bot, chat, "I heard no words in that voice note.");
            return;
        }
        self.reply(bot, chat, &format!("You said: {heard}"));
        self.chat(bot, chat, &heard);
    }

    fn new_task(&self, arg: &str) -> String {
        let (first, rest) = arg.split_once('\n').unwrap_or((arg, ""));
        let title = clean_line(first, MAX_TITLE - 1);
        if title.is_empty() {
            return "Send /new and what the task is, for example: /new Fix the login page"
                .to_owned();
        }
        let draft = TaskDraft {
            title,
            spec: clean_paste(rest.trim(), MAX_SPEC),
            priority: Priority::Normal,
            labels: Vec::new(),
            repo: None,
            workspace: None,
            scope: Vec::new(),
            steps: Vec::new(),
            status: TaskStatus::Backlog,
        };
        match self.fetch::<TaskInfo>(Request::TaskCreate(draft)) {
            Ok(t) => format!("Made {} in Backlog: {}", t.id, clean_line(&t.title, 200)),
            Err(e) => format!("Could not make the task: {e}"),
        }
    }

    fn mute(&self, arg: &str) -> String {
        let arg = arg.trim().to_ascii_lowercase();
        match arg.as_str() {
            "off" => match self.set_mute(None) {
                Ok(()) => "Notifications are on again.".to_owned(),
                Err(e) => format!("Could not change mute: {e}"),
            },
            "" => self.mute_for(3600),
            a => match span(a) {
                Some(secs) => self.mute_for(secs),
                None => "Send /mute 1h, /mute 30m or /mute off.".to_owned(),
            },
        }
    }

    fn mute_for(&self, secs: i64) -> String {
        match self.set_mute(Some(now() + secs)) {
            Ok(()) => format!(
                "Muted for {}. Errors still come through; /mute off ends it.",
                span_text(secs)
            ),
            Err(e) => format!("Could not change mute: {e}"),
        }
    }

    fn set_mute(&self, until: Option<i64>) -> Result<(), String> {
        self.update(|l| {
            l.muted_until = until;
            Ok(())
        })?;
        self.changed();
        Ok(())
    }

    fn task_text(&self, arg: &str) -> String {
        let arg = arg.trim();
        let id = if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) {
            format!("T-{arg}")
        } else {
            arg.to_ascii_uppercase()
        };
        let Ok(task) = TaskId::try_from(id) else {
            return "Send /task T-42 with a task id.".to_owned();
        };
        self.fetch::<TaskInfo>(Request::TaskGet { task })
            .map_or_else(|e| e, |t| task_text(&t))
    }

    fn queue_text(&self) -> String {
        let order = match self.fetch::<Vec<TaskId>>(Request::QueueList) {
            Ok(o) => o,
            Err(e) => return e,
        };
        if order.is_empty() {
            return "The queue is empty.".to_owned();
        }
        let tasks = self
            .fetch::<Vec<TaskInfo>>(Request::TaskList)
            .unwrap_or_default();
        let mut text = String::from("The queue, first to last:");
        for (i, id) in order.iter().enumerate().take(MAX_LIST) {
            let title = tasks
                .iter()
                .find(|t| &t.id == id)
                .map_or_else(String::new, |t| clean_line(&t.title, 80));
            text.push_str(&format!("\n{}. {id} {title}", i + 1));
        }
        more(&mut text, order.len());
        text
    }

    fn fetch<T: DeserializeOwned>(&self, req: Request) -> Result<T, String> {
        let v = self.deck.call(req)?;
        serde_json::from_value(v).map_err(|e| format!("deckd answered in an unknown shape: {e}"))
    }

    /// Send a reply in as many messages as it needs (at most five).
    fn reply(&self, bot: &Bot, chat: i64, text: &str) {
        let text = clean_paste(text, MAX_PARTS * api::MAX_TEXT * 4);
        for part in api::split(&text, MAX_PARTS) {
            if let Err(e) = bot.send(chat, &part, &[]) {
                self.deck
                    .log(&format!("telegram: cannot send a reply: {e}"));
                return;
            }
        }
    }
}

/// `/name@bot rest` → (`name`, `rest`).
fn command(text: &str) -> Option<(String, &str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (word, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let name = word.split('@').next().unwrap_or("").to_ascii_lowercase();
    Some((name, arg.trim()))
}

fn display_name(u: &User) -> String {
    let full = match &u.last_name {
        Some(last) => format!("{} {last}", u.first_name),
        None => u.first_name.clone(),
    };
    let name = clean_line(&full, 64);
    if !name.is_empty() {
        return name;
    }
    match u.username.as_deref().map(|n| clean_line(n, 64)) {
        Some(n) if !n.is_empty() => format!("@{n}"),
        _ => format!("user {}", u.id),
    }
}

fn mime_ok(m: &str) -> bool {
    m.len() <= 64
        && m.starts_with("audio/")
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/.+-".contains(&b))
}

/// `30m` or `2h`, from one minute to a day, in seconds.
fn span(s: &str) -> Option<i64> {
    let minutes = if let Some(n) = s.strip_suffix('m') {
        n.parse::<i64>().ok()?
    } else if let Some(n) = s.strip_suffix('h') {
        n.parse::<i64>().ok()?.checked_mul(60)?
    } else {
        return None;
    };
    (1..=24 * 60).contains(&minutes).then_some(minutes * 60)
}

fn span_text(secs: i64) -> String {
    if secs % 3600 == 0 {
        format!("{} h", secs / 3600)
    } else if secs >= 3600 {
        format!("{} h {} min", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{} min", (secs + 59) / 60)
    }
}

fn outcome_line(p: &PendingAction) -> String {
    let outcome = p
        .outcome
        .as_deref()
        .map(|o| clean_line(o, 500))
        .unwrap_or_default();
    match p.state {
        PendingState::Done if outcome.is_empty() => "Approved and done.".to_owned(),
        PendingState::Done => format!("Approved and done: {outcome}"),
        PendingState::Failed => format!("Approved, but it failed: {outcome}"),
        PendingState::Approved => "Approved.".to_owned(),
        PendingState::Rejected => "Rejected.".to_owned(),
        PendingState::Expired => "It expired before your answer.".to_owned(),
        PendingState::Waiting => "Still waiting.".to_owned(),
    }
}

fn more(text: &mut String, total: usize) {
    if total > MAX_LIST {
        text.push_str(&format!("\n… and {} more", total - MAX_LIST));
    }
}

fn tasks_text(tasks: &[TaskInfo]) -> String {
    let rank = |s: TaskStatus| match s {
        TaskStatus::Running => 0,
        TaskStatus::Review => 1,
        TaskStatus::Blocked => 2,
        TaskStatus::Ready => 3,
        TaskStatus::Backlog => 4,
        TaskStatus::Done => 5,
        TaskStatus::Cancelled => 6,
    };
    let mut open: Vec<&TaskInfo> = tasks
        .iter()
        .filter(|t| !matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled))
        .collect();
    if open.is_empty() {
        return "No open tasks.".to_owned();
    }
    open.sort_by_key(|t| (rank(t.status), t.id.number()));
    let mut text = format!("Open tasks ({}):", open.len());
    for t in open.iter().take(MAX_LIST) {
        text.push_str(&format!(
            "\n{} {} · {}",
            t.id,
            status_name(t.status),
            clean_line(&t.title, 80)
        ));
    }
    more(&mut text, open.len());
    text
}

fn task_text(t: &TaskInfo) -> String {
    let priority = match t.priority {
        Priority::High => "high",
        Priority::Normal => "normal",
        Priority::Low => "low",
    };
    let mut text = format!(
        "{} · {}\nStatus: {}, priority {priority}",
        t.id,
        clean_line(&t.title, 200),
        status_name(t.status)
    );
    if let Some(why) = &t.blocked {
        text.push_str(&format!("\nBlocked: {}", clean_line(why, 300)));
    }
    if !t.steps.is_empty() {
        text.push_str("\nSteps:");
        for (i, s) in t.steps.iter().enumerate() {
            text.push_str(&format!(
                "\n{}. {}: {}",
                i + 1,
                clean_line(&s.spec.name, 80),
                step_word(s.state.status)
            ));
        }
    }
    let spec = clean_paste(t.spec.trim(), MAX_SPEC);
    if !spec.is_empty() {
        text.push_str("\n\n");
        text.push_str(&api::cut(&spec, 1500));
    }
    text
}

fn step_word(s: StepStatus) -> &'static str {
    match s {
        StepStatus::Pending => "pending",
        StepStatus::Waiting => "waiting for your OK",
        StepStatus::Running => "running",
        StepStatus::Done => "done",
        StepStatus::Failed => "failed",
        StepStatus::Interrupted => "interrupted",
        StepStatus::Skipped => "skipped",
    }
}

fn usage_text(reports: &[UsageReport], now: i64) -> String {
    if reports.is_empty() {
        return "No usage read yet.".to_owned();
    }
    let mut text = String::from("Quota left:");
    let window = |w: &UsageWindowInfo| {
        let left = w
            .remaining_percent
            .map_or_else(|| "unknown".to_owned(), |p| format!("{p} % left"));
        match w.resets_at.filter(|t| *t > now) {
            Some(t) => format!(
                "{} {left}, resets in {}",
                clean_line(&w.name, 40),
                span_text(t - now)
            ),
            None => format!("{} {left}", clean_line(&w.name, 40)),
        }
    };
    for r in reports {
        text.push_str(&format!("\n{}: ", clean_line(&r.harness, 32)));
        if let Some(e) = &r.error {
            // A plain state (not installed, signed out) is no failure.
            if r.state.is_some() {
                text.push_str(&clean_line(e, 200));
            } else {
                text.push_str(&format!("could not read it ({})", clean_line(e, 200)));
            }
            continue;
        }
        if r.windows.is_empty() && r.accounts_without_usage.is_empty() {
            text.push_str("no windows");
        }
        // Windows with no account follow the harness; each account gets a
        // line of its own.
        for group in r.windows.chunk_by(|a, b| a.account == b.account) {
            let windows = group.iter().map(window).collect::<Vec<_>>().join("; ");
            match group.first().and_then(|w| w.account.as_deref()) {
                Some(account) => {
                    text.push_str(&format!("\n  {}: {windows}", clean_line(account, 80)));
                }
                None => text.push_str(&windows),
            }
        }
        for account in &r.accounts_without_usage {
            text.push_str(&format!(
                "\n  {}: no usage numbers",
                clean_line(account, 80)
            ));
        }
    }
    text
}
