//! The manager's rows (SPEC 16): conversations, pending actions and the
//! daily budget.

use deck_proto::{Channel, ManagerMessage, PendingAction, PendingState, Role};
use rusqlite::{OptionalExtension, Row, params};

use super::{Store, StoreError, parse, text};
use crate::manager::Approver;

/// Messages kept for each channel.
const KEEP_MESSAGES: i64 = 200;
/// Days of budget rows kept.
const KEEP_DAYS: i64 = 31;

const PENDING_COLUMNS: &str = "id, channel, summary, tool, args, created, expires, state, outcome";

impl Store {
    /// The last `limit` messages of a channel, oldest first.
    pub fn manager_messages(
        &self,
        channel: Channel,
        limit: usize,
    ) -> Result<Vec<ManagerMessage>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, role, text, tool, pending, at FROM manager_message
             WHERE channel = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![text(&channel), limit], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, role, body, tool, pending, at) = row?;
            out.push(ManagerMessage {
                id: id.unsigned_abs(),
                channel,
                role: parse(&role)?,
                text: body,
                at,
                tool,
                pending,
            });
        }
        out.reverse();
        Ok(out)
    }

    /// Add a message with the channel's next id. Messages older than the
    /// last [`KEEP_MESSAGES`] go.
    pub fn add_manager_message(
        &self,
        channel: Channel,
        role: Role,
        body: &str,
        tool: Option<&str>,
        pending: Option<&str>,
        at: i64,
    ) -> Result<ManagerMessage, StoreError> {
        let ch = text(&channel);
        let id: i64 = self.conn.query_row(
            "INSERT INTO manager_message (channel, id, role, text, tool, pending, at)
             VALUES (?1, (SELECT COALESCE(MAX(id), 0) + 1 FROM manager_message WHERE channel = ?1),
                     ?2, ?3, ?4, ?5, ?6)
             RETURNING id",
            params![ch, text(&role), body, tool, pending, at],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "DELETE FROM manager_message WHERE channel = ?1 AND id <= ?2",
            params![ch, id - KEEP_MESSAGES],
        )?;
        Ok(ManagerMessage {
            id: id.unsigned_abs(),
            channel,
            role,
            text: body.to_owned(),
            at,
            tool: tool.map(str::to_owned),
            pending: pending.map(str::to_owned),
        })
    }

    pub fn add_pending(&self, p: &PendingAction) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO pending_action (id, channel, summary, tool, args, created, expires, state, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                p.id,
                text(&p.channel),
                p.summary,
                p.tool,
                p.args,
                p.created,
                p.expires,
                text(&p.state),
                p.outcome
            ],
        )?;
        Ok(())
    }

    pub fn pending_action(&self, id: &str) -> Result<Option<PendingAction>, StoreError> {
        let sql = format!("SELECT {PENDING_COLUMNS} FROM pending_action WHERE id = ?1");
        let raw = self
            .conn
            .query_row(&sql, params![id], raw_pending)
            .optional()?;
        raw.map(pending_from).transpose()
    }

    /// Actions that still wait, oldest first.
    pub fn waiting_pending(&self) -> Result<Vec<PendingAction>, StoreError> {
        let sql = format!(
            "SELECT {PENDING_COLUMNS} FROM pending_action WHERE state = 'waiting' ORDER BY created, id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], raw_pending)?;
        rows.map(|r| pending_from(r?)).collect()
    }

    /// Mark waiting actions whose time is up Expired. Answers them.
    pub fn expire_pending(&self, now: i64) -> Result<Vec<PendingAction>, StoreError> {
        let sql = format!(
            "UPDATE pending_action SET state = 'expired'
             WHERE state = 'waiting' AND expires <= ?1
             RETURNING {PENDING_COLUMNS}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![now], raw_pending)?;
        rows.map(|r| pending_from(r?)).collect()
    }

    /// Check and use up an approval in one step: the action still waits,
    /// is not expired, has exactly this tool and these arguments, and a
    /// Telegram approver is the paired user. True when it was claimed.
    pub fn claim_pending(
        &self,
        id: &str,
        tool: &str,
        args: &str,
        now: i64,
        by: Approver,
    ) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "UPDATE pending_action SET state = 'approved', approver = ?5
             WHERE id = ?1 AND tool = ?2 AND args = ?3 AND state = 'waiting' AND expires > ?4
               AND (?6 IS NULL OR EXISTS (SELECT 1 FROM telegram WHERE id = 1 AND user_id = ?6))",
            params![id, tool, args, now, by.to_string(), by.telegram_user()],
        )?;
        Ok(n == 1)
    }

    /// Refuse a waiting action. True when it waited (and a Telegram
    /// refuser is the paired user).
    pub fn reject_pending(&self, id: &str, by: Approver) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "UPDATE pending_action SET state = 'rejected', approver = ?2
             WHERE id = ?1 AND state = 'waiting'
               AND (?3 IS NULL OR EXISTS (SELECT 1 FROM telegram WHERE id = 1 AND user_id = ?3))",
            params![id, by.to_string(), by.telegram_user()],
        )?;
        Ok(n == 1)
    }

    /// Record how an approved action ended.
    pub fn finish_pending(
        &self,
        id: &str,
        state: PendingState,
        outcome: &str,
    ) -> Result<Option<PendingAction>, StoreError> {
        let sql = format!(
            "UPDATE pending_action SET state = ?2, outcome = ?3 WHERE id = ?1 AND state = 'approved'
             RETURNING {PENDING_COLUMNS}"
        );
        let raw = self
            .conn
            .query_row(&sql, params![id, text(&state), outcome], raw_pending)
            .optional()?;
        raw.map(pending_from).transpose()
    }

    /// The paired Telegram user, as the approval check sees it.
    pub fn approval_user(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT user_id FROM telegram WHERE id = 1", [], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .optional()?
            .flatten())
    }

    /// Tokens and voice seconds used on `day`.
    pub fn budget(&self, day: &str) -> Result<(u64, u64), StoreError> {
        let used = self
            .conn
            .query_row(
                "SELECT tokens, voice_seconds FROM budget WHERE day = ?1",
                params![day],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        Ok((used.0.unsigned_abs(), used.1.unsigned_abs()))
    }

    pub fn add_budget(&self, day: &str, tokens: u64, voice_seconds: u64) -> Result<(), StoreError> {
        let wide = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        self.conn.execute(
            "INSERT INTO budget (day, tokens, voice_seconds) VALUES (?1, ?2, ?3)
             ON CONFLICT (day) DO UPDATE SET tokens = tokens + excluded.tokens,
                                             voice_seconds = voice_seconds + excluded.voice_seconds",
            params![day, wide(tokens), wide(voice_seconds)],
        )?;
        self.conn.execute(
            "DELETE FROM budget WHERE day NOT IN (SELECT day FROM budget ORDER BY day DESC LIMIT ?1)",
            params![KEEP_DAYS],
        )?;
        Ok(())
    }
}

type RawPending = (
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    String,
    Option<String>,
);

fn raw_pending(r: &Row<'_>) -> rusqlite::Result<RawPending> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

fn pending_from(raw: RawPending) -> Result<PendingAction, StoreError> {
    let (id, channel, summary, tool, args, created, expires, state, outcome) = raw;
    Ok(PendingAction {
        id,
        channel: parse(&channel)?,
        summary,
        tool,
        args,
        created,
        expires,
        state: parse(&state)?,
        outcome,
    })
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{SCHEMA, V1, V2, V3};
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("deck.db")).unwrap();
        (dir, store)
    }

    fn action(id: &str, expires: i64) -> PendingAction {
        PendingAction {
            id: id.into(),
            channel: Channel::Dock,
            summary: "Mark T-1 Done".into(),
            tool: "complete_task".into(),
            args: r#"{"task":"T-1"}"#.into(),
            created: 100,
            expires,
            state: PendingState::Waiting,
            outcome: None,
        }
    }

    fn pair(store: &Store, user: i64) {
        store
            .conn
            .execute(
                "INSERT INTO telegram (id, user_id, chat_id, name, offset) VALUES (1, ?1, ?1, 'me', 5)
                 ON CONFLICT (id) DO UPDATE SET user_id = excluded.user_id",
                params![user],
            )
            .unwrap();
    }

    #[test]
    fn an_approval_is_single_use_bound_to_its_arguments_and_expires() {
        let (_d, s) = store();
        s.add_pending(&action("00000000000000aa", 400)).unwrap();
        let tool = "complete_task";
        let args = r#"{"task":"T-1"}"#;
        assert!(
            !s.claim_pending(
                "00000000000000aa",
                tool,
                r#"{"task":"T-2"}"#,
                200,
                Approver::Window
            )
            .unwrap()
        );
        assert!(
            !s.claim_pending(
                "00000000000000aa",
                "start_task",
                args,
                200,
                Approver::Window
            )
            .unwrap()
        );
        assert_eq!(
            s.pending_action("00000000000000aa").unwrap().unwrap().state,
            PendingState::Waiting,
            "a refused claim changes nothing"
        );
        assert!(
            s.claim_pending("00000000000000aa", tool, args, 200, Approver::Window)
                .unwrap()
        );
        assert!(
            !s.claim_pending("00000000000000aa", tool, args, 201, Approver::Window)
                .unwrap(),
            "a second approval is refused"
        );
        let done = s
            .finish_pending("00000000000000aa", PendingState::Done, "moved")
            .unwrap()
            .unwrap();
        assert_eq!(
            (done.state, done.outcome.as_deref()),
            (PendingState::Done, Some("moved"))
        );

        s.add_pending(&action("00000000000000bb", 300)).unwrap();
        assert!(
            !s.claim_pending("00000000000000bb", tool, args, 300, Approver::Window)
                .unwrap()
        );
        let gone = s.expire_pending(300).unwrap();
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].state, PendingState::Expired);
        assert!(s.waiting_pending().unwrap().is_empty());
        assert!(
            !s.reject_pending("00000000000000bb", Approver::Window)
                .unwrap()
        );
    }

    #[test]
    fn telegram_approvals_need_the_paired_user() {
        let (_d, s) = store();
        let (tool, args) = ("complete_task", r#"{"task":"T-1"}"#);
        s.add_pending(&action("00000000000000aa", 400)).unwrap();
        let by = |user_id| Approver::Telegram { user_id };
        assert!(
            !s.claim_pending("00000000000000aa", tool, args, 200, by(42))
                .unwrap(),
            "nobody is paired"
        );
        pair(&s, 42);
        assert!(
            !s.claim_pending("00000000000000aa", tool, args, 200, by(43))
                .unwrap()
        );
        assert!(!s.reject_pending("00000000000000aa", by(43)).unwrap());
        assert_eq!(s.approval_user().unwrap(), Some(42));
        assert!(
            s.claim_pending("00000000000000aa", tool, args, 200, by(42))
                .unwrap()
        );
        let approver: String = s
            .conn
            .query_row(
                "SELECT approver FROM pending_action WHERE id = '00000000000000aa'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(approver, "telegram:42");
    }

    #[test]
    fn conversations_keep_their_last_messages_with_growing_ids() {
        let (_d, s) = store();
        for i in 0..205 {
            s.add_manager_message(Channel::Dock, Role::You, &format!("m{i}"), None, None, i)
                .unwrap();
        }
        let t = s
            .add_manager_message(
                Channel::Telegram,
                Role::Tool,
                "ran",
                Some("list_tasks"),
                Some("00000000000000aa"),
                9,
            )
            .unwrap();
        assert_eq!(t.id, 1, "each channel counts on its own");
        let dock = s.manager_messages(Channel::Dock, 1000).unwrap();
        assert_eq!(dock.len(), 200);
        assert_eq!((dock[0].id, dock[0].text.as_str()), (6, "m5"));
        assert_eq!(dock[199].id, 205);
        let last = s.manager_messages(Channel::Telegram, 10).unwrap();
        assert_eq!(last, vec![t]);
    }

    #[test]
    fn budgets_add_up_by_day() {
        let (_d, s) = store();
        s.add_budget("2026-12-10", 100, 0).unwrap();
        s.add_budget("2026-12-10", 50, 30).unwrap();
        assert_eq!(s.budget("2026-12-10").unwrap(), (150, 30));
        assert_eq!(s.budget("2026-12-11").unwrap(), (0, 0));
    }

    #[test]
    fn a_version_3_store_migrates_and_gains_the_manager_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "BEGIN; {V1} {V2} {V3} PRAGMA user_version = 3; COMMIT;"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO task (id, title, spec, status, priority, labels, scope, steps,
                               created_by, created, updated)
             VALUES (4, 'kept', '', 'ready', 'normal', '[]', '[]', '[]', 'cli', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);
        let s = Store::open(&path).unwrap();
        let version: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA);
        assert_eq!(s.tasks().unwrap()[0].info.title, "kept");
        pair(&s, 7);
        let offset: i64 = s
            .conn
            .query_row("SELECT offset FROM telegram", [], |r| r.get(0))
            .unwrap();
        assert_eq!(offset, 5);
        s.conn
            .execute(
                "INSERT INTO notify_log (key, last_sent) VALUES ('p1', 3)",
                [],
            )
            .unwrap();
        assert!(s.manager_messages(Channel::Voice, 30).unwrap().is_empty());
    }
}
