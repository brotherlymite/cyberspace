//! The SQLite store (SPEC 21): panes, tasks, the queue, schedules, the
//! last usage reads, projects and workspaces, so a restart keeps them.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use deck_proto::{
    HistoryEntry, Lamp, PaneId, PaneInfo, PaneKind, ProjectId, ProjectInfo, ScheduleId,
    ScheduleInfo, ScheduleKind, ScheduleRun, TaskId, TaskInfo, UsageReport, WorkspaceId,
    WorkspaceInfo,
};
use deck_runtime::TmuxPane;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::tasks::{RunBy, TaskRow};

mod manager;

/// The schema this deck writes. A store with a higher number came from a
/// newer deck and does not open.
pub const SCHEMA: i64 = 7;

/// Runs kept for each schedule.
const KEEP_RUNS: i64 = 50;

/// Version 1: panes and the id counter.
const V1: &str = "
    CREATE TABLE pane (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL,
        host TEXT NOT NULL,
        title TEXT NOT NULL,
        cwd TEXT NOT NULL,
        harness TEXT,
        model TEXT,
        workspace TEXT,
        session_id TEXT,
        lamp TEXT NOT NULL,
        hook_lamp TEXT,
        unseen INTEGER NOT NULL DEFAULT 0,
        summary TEXT,
        exit_code INTEGER,
        state_time INTEGER NOT NULL DEFAULT 0,
        ended INTEGER NOT NULL DEFAULT 0,
        tmux_session TEXT NOT NULL,
        created INTEGER NOT NULL
    );
    CREATE TABLE counter (name TEXT PRIMARY KEY, value INTEGER NOT NULL);
    INSERT INTO counter (name, value) VALUES ('pane', 0);";

/// Version 2: tasks, their history, the queue, schedules and their runs,
/// and the last usage read of each harness. Lists and nested values are
/// JSON in TEXT columns, in the protocol's shape.
const V2: &str = "
    CREATE TABLE task (
        id INTEGER PRIMARY KEY,
        title TEXT NOT NULL,
        spec TEXT NOT NULL,
        status TEXT NOT NULL,
        priority TEXT NOT NULL,
        labels TEXT NOT NULL,
        repo TEXT,
        workspace TEXT,
        scope TEXT NOT NULL,
        steps TEXT NOT NULL,
        blocked TEXT,
        created_by TEXT NOT NULL,
        created INTEGER NOT NULL,
        updated INTEGER NOT NULL,
        started INTEGER,
        done INTEGER,
        run_by TEXT,
        archived INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE history (
        task INTEGER NOT NULL,
        at INTEGER NOT NULL,
        who TEXT NOT NULL,
        change TEXT NOT NULL
    );
    CREATE INDEX history_task ON history (task);
    CREATE TABLE queue (task INTEGER PRIMARY KEY, rank INTEGER NOT NULL);
    CREATE TABLE schedule (
        id INTEGER PRIMARY KEY,
        task INTEGER NOT NULL,
        kind TEXT NOT NULL,
        grace_minutes INTEGER NOT NULL,
        retry_after_reset INTEGER NOT NULL,
        paused INTEGER NOT NULL,
        next_run INTEGER,
        not_before INTEGER NOT NULL DEFAULT 0,
        retry_at INTEGER,
        active_run INTEGER,
        created INTEGER NOT NULL
    );
    CREATE TABLE schedule_run (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        schedule INTEGER NOT NULL,
        planned_at INTEGER NOT NULL,
        started_at INTEGER,
        outcome TEXT NOT NULL,
        reason TEXT
    );
    CREATE INDEX schedule_run_schedule ON schedule_run (schedule);
    CREATE TABLE usage (harness TEXT PRIMARY KEY, report TEXT NOT NULL);
    INSERT INTO counter (name, value) VALUES ('task', 0), ('schedule', 0);";

/// Version 3: projects and workspaces (SPEC 10.2, 10.3), in the shape of
/// `ProjectInfo` and `WorkspaceInfo`. A workspace keeps the task it was
/// made for and the laptop's last sync report (JSON).
const V3: &str = "
    CREATE TABLE project (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        repo TEXT NOT NULL UNIQUE,
        default_branch TEXT NOT NULL,
        stage TEXT NOT NULL,
        error TEXT,
        seed_commit TEXT,
        seed_folder TEXT,
        ecosystems TEXT NOT NULL,
        created INTEGER NOT NULL,
        updated INTEGER NOT NULL
    );
    CREATE TABLE workspace (
        id INTEGER PRIMARY KEY,
        project INTEGER NOT NULL,
        laptop_folder TEXT NOT NULL,
        host_folder TEXT NOT NULL,
        branch TEXT,
        task INTEGER,
        sync TEXT,
        created INTEGER NOT NULL
    );
    CREATE INDEX workspace_project ON workspace (project);
    INSERT INTO counter (name, value) VALUES ('project', 0), ('workspace', 0);";

/// Version 4: the manager and Telegram (SPEC 16, 17, 18). Conversations
/// keep their last messages (the turns send the last ones along); pending
/// actions keep who approved them; `budget` counts each day's tokens and
/// voice seconds; `telegram` is one row for the paired user and the poller;
/// `notify_log` groups notifications by when each key last sent one.
const V4: &str = "
    CREATE TABLE manager_message (
        channel TEXT NOT NULL,
        id INTEGER NOT NULL,
        role TEXT NOT NULL,
        text TEXT NOT NULL,
        tool TEXT,
        pending TEXT,
        at INTEGER NOT NULL,
        PRIMARY KEY (channel, id)
    );
    CREATE TABLE pending_action (
        id TEXT PRIMARY KEY,
        channel TEXT NOT NULL,
        summary TEXT NOT NULL,
        tool TEXT NOT NULL,
        args TEXT NOT NULL,
        created INTEGER NOT NULL,
        expires INTEGER NOT NULL,
        state TEXT NOT NULL,
        outcome TEXT,
        approver TEXT
    );
    CREATE INDEX pending_action_state ON pending_action (state);
    CREATE TABLE budget (
        day TEXT PRIMARY KEY,
        tokens INTEGER NOT NULL DEFAULT 0,
        voice_seconds INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE telegram (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        bot_id INTEGER,
        user_id INTEGER,
        chat_id INTEGER,
        name TEXT,
        offset INTEGER NOT NULL DEFAULT 0,
        muted_until INTEGER,
        pair_code_hash TEXT,
        pair_expires INTEGER,
        pair_failures INTEGER NOT NULL DEFAULT 0,
        pair_locked_until INTEGER
    );
    CREATE TABLE notify_log (key TEXT PRIMARY KEY, last_sent INTEGER NOT NULL);";

/// Version 5: the task a pane is linked to (a task step's own, or one you
/// picked on the Workbench).
const V5: &str = "ALTER TABLE pane ADD COLUMN task INTEGER;";

/// Version 6: the deck runs no setup, so the Preparing stage is gone. A
/// project left in it had its seed (remote) or its check (local) done, so
/// it is Ready.
const V6: &str = "UPDATE project SET stage = 'ready' WHERE stage = 'preparing';";

/// Version 7: the process deckd started in each pane, for voice (SPEC
/// 13.8): the tmux pane it recorded, the process and its start, and whether
/// another program replaced it. A restarted deckd trusts a pane for voice
/// only when all of these still match.
const V7: &str = "
    ALTER TABLE pane ADD COLUMN root_tmux TEXT;
    ALTER TABLE pane ADD COLUMN root_pid INTEGER;
    ALTER TABLE pane ADD COLUMN root_start TEXT;
    ALTER TABLE pane ADD COLUMN voice_revoked INTEGER NOT NULL DEFAULT 0;";

/// Each step takes the store from the version before it to its own.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, V1),
    (2, V2),
    (3, V3),
    (4, V4),
    (5, V5),
    (6, V6),
    (7, V7),
];

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("store: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("store: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "the store {path} was written by a newer deck (schema {found}, this deck knows {SCHEMA}); update deck"
    )]
    Newer { path: String, found: i64 },
    #[error("store: bad value {0:?}")]
    Bad(String),
}

/// A pane as deckd keeps it: what clients see, plus the state engine's memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRow {
    pub info: PaneInfo,
    /// The tmux server that owns this session. None for the shared socket.
    pub tmux_boot: Option<u64>,
    /// The last lamp a hook reported. Screen rules fall back to it.
    pub hook_lamp: Option<Lamp>,
    /// Unix seconds of the last hook report. Older state files are dropped.
    pub state_time: i64,
    /// The process ended (or its session is gone). Lamps from hooks and
    /// screens no longer change it.
    pub ended: bool,
}

/// The process deckd started in a pane (launch or resume), as it recorded
/// it: the pane voice link trusts only this process (SPEC 13.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRoot {
    pub tmux_pane: TmuxPane,
    pub pid: u32,
    /// When it started, as `serve::proc::start` reads it.
    pub start: String,
}

/// What a pane's voice may trust, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneVoiceRecord {
    pub root: Option<PaneRoot>,
    /// Another program replaced the root process: no voice until deckd
    /// starts the pane again.
    pub revoked: bool,
}

/// A schedule as deckd keeps it: what clients see, plus the scheduler's memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedRow {
    /// `last` is the newest row of `schedule_run`.
    pub info: ScheduleInfo,
    /// The next run is planned strictly after this time: the last planned
    /// run, or for "before reset" the reset it ran for.
    pub not_before: i64,
    /// A one-off retry after a usage limit, Unix seconds.
    pub retry_at: Option<i64>,
    /// The `schedule_run` row of the run that goes now.
    pub active_run: Option<i64>,
}

pub struct Store {
    conn: Connection,
}

/// Uninstall must find old Mac servers without creating or upgrading the store.
pub fn pane_generations(db: &Path) -> Result<Vec<u64>, StoreError> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare("SELECT DISTINCT substr(tmux_session, 1, instr(tmux_session, ':') - 1) FROM pane WHERE instr(tmux_session, ':') > 0")?;
    stmt.query_map([], |r| r.get::<_, String>(0))?
        .map(|n| {
            let n = n?;
            n.parse().map_err(|_| StoreError::Bad(n))
        })
        .collect()
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let mut conn = Connection::open(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA {
            return Err(StoreError::Newer {
                path: path.display().to_string(),
                found: version,
            });
        }
        for (to, sql) in MIGRATIONS.iter().filter(|(to, _)| *to > version) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", to)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// The next value of a counter: ids are never used twice.
    fn next(&self, counter: &str) -> Result<u64, StoreError> {
        let n: i64 = self.conn.query_row(
            "UPDATE counter SET value = value + 1 WHERE name = ?1 RETURNING value",
            params![counter],
            |r| r.get(0),
        )?;
        u64::try_from(n).map_err(|_| StoreError::Bad(n.to_string()))
    }

    /// A new pane id, never used before.
    pub fn next_pane(&self) -> Result<PaneId, StoreError> {
        Ok(PaneId::new(self.next("pane")?))
    }

    pub fn next_task(&self) -> Result<TaskId, StoreError> {
        Ok(TaskId::new(self.next("task")?))
    }

    pub fn next_schedule(&self) -> Result<ScheduleId, StoreError> {
        Ok(ScheduleId::new(self.next("schedule")?))
    }

    pub fn next_project(&self) -> Result<ProjectId, StoreError> {
        Ok(ProjectId::new(self.next("project")?))
    }

    pub fn next_workspace(&self) -> Result<WorkspaceId, StoreError> {
        Ok(WorkspaceId::new(self.next("workspace")?))
    }

    /// Make sure later ids are above `n`, for sessions the store forgot.
    pub fn reserve(&self, n: u64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE counter SET value = max(value, ?1) WHERE name = 'pane'",
            params![n as i64],
        )?;
        Ok(())
    }

    pub fn insert(&self, row: &PaneRow, host: &str) -> Result<(), StoreError> {
        let i = &row.info;
        self.conn.execute(
            "INSERT INTO pane (id, kind, host, title, cwd, harness, model, workspace, session_id,
                               lamp, hook_lamp, unseen, summary, exit_code, state_time, ended, tmux_session,
                               created, task)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                i.id.number() as i64,
                text(&i.kind),
                host,
                i.title,
                i.cwd,
                i.harness,
                i.model,
                i.workspace,
                i.session,
                text(&i.lamp),
                row.hook_lamp.as_ref().map(text),
                i.unseen,
                i.summary,
                i.exit,
                row.state_time,
                row.ended,
                match row.tmux_boot {
                    Some(boot) => format!("{boot}:{}", i.id),
                    None => i.id.to_string(),
                },
                i.created,
                i.task.as_ref().map(|t| t.number() as i64),
            ],
        )?;
        Ok(())
    }

    /// Save the parts of a pane that change after it opened.
    pub fn update(&self, row: &PaneRow) -> Result<(), StoreError> {
        let i = &row.info;
        self.conn.execute(
            "UPDATE pane SET session_id = ?2, lamp = ?3, hook_lamp = ?4, unseen = ?5, summary = ?6,
                             exit_code = ?7, state_time = ?8, ended = ?9, task = ?10
             WHERE id = ?1",
            params![
                i.id.number() as i64,
                i.session,
                text(&i.lamp),
                row.hook_lamp.as_ref().map(text),
                i.unseen,
                i.summary,
                i.exit,
                row.state_time,
                row.ended,
                i.task.as_ref().map(|t| t.number() as i64),
            ],
        )?;
        Ok(())
    }

    /// Record the process deckd started in a pane; its voice may link again.
    pub fn set_root(&self, id: &PaneId, root: &PaneRoot) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE pane SET root_tmux = ?2, root_pid = ?3, root_start = ?4, voice_revoked = 0
             WHERE id = ?1",
            params![
                id.number() as i64,
                root.tmux_pane.to_string(),
                i64::from(root.pid),
                root.start,
            ],
        )?;
        Ok(())
    }

    /// Another program replaced the pane's process: its voice stays off.
    pub fn revoke_voice(&self, id: &PaneId) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE pane SET voice_revoked = 1 WHERE id = ?1",
            params![id.number() as i64],
        )?;
        Ok(())
    }

    /// The voice record of each pane. A root that does not read back whole
    /// counts as none.
    pub fn voice_records(&self) -> Result<Vec<(PaneId, PaneVoiceRecord)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, root_tmux, root_pid, root_start, voice_revoked FROM pane ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, tmux, pid, start, revoked) = row?;
            let id = positive(id)?;
            let root = match (tmux.as_deref().and_then(TmuxPane::parse), pid, start) {
                (Some(tmux_pane), Some(pid), Some(start)) => u32::try_from(pid)
                    .ok()
                    .filter(|p| *p > 0)
                    .map(|pid| PaneRoot {
                        tmux_pane,
                        pid,
                        start,
                    }),
                _ => None,
            };
            out.push((PaneId::new(id), PaneVoiceRecord { root, revoked }));
        }
        Ok(out)
    }

    pub fn delete(&self, id: &PaneId) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM pane WHERE id = ?1",
            params![id.number() as i64],
        )?;
        Ok(())
    }

    pub fn panes(&self) -> Result<Vec<PaneRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, title, cwd, harness, model, workspace, session_id, lamp, hook_lamp,
                    unseen, summary, exit_code, state_time, created, ended, task, tmux_session
             FROM pane ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, bool>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, Option<i32>>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, i64>(14)?,
                r.get::<_, bool>(15)?,
                r.get::<_, Option<i64>>(16)?,
                r.get::<_, String>(17)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                kind,
                title,
                cwd,
                harness,
                model,
                workspace,
                session,
                lamp,
                hook_lamp,
                unseen,
                summary,
                exit,
                state_time,
                created,
                ended,
                task,
                tmux_session,
            ) = row?;
            let id = u64::try_from(id)
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| StoreError::Bad(id.to_string()))?;
            let (boot, name) = match tmux_session.split_once(':') {
                Some((n, name)) => (
                    Some(n.parse().map_err(|_| StoreError::Bad(n.into()))?),
                    name,
                ),
                None => (None, tmux_session.as_str()),
            };
            let id = PaneId::new(id);
            if name != id.as_str() {
                return Err(StoreError::Bad(tmux_session));
            }
            out.push(PaneRow {
                tmux_boot: boot,
                info: PaneInfo {
                    id,
                    kind: parse::<PaneKind>(&kind)?,
                    title,
                    cwd,
                    harness,
                    model,
                    workspace,
                    lamp: parse::<Lamp>(&lamp)?,
                    unseen,
                    summary,
                    session,
                    exit,
                    task: task.map(positive).transpose()?.map(TaskId::new),
                    created,
                    voice: false,
                },
                hook_lamp: hook_lamp.as_deref().map(parse::<Lamp>).transpose()?,
                state_time,
                ended,
            });
        }
        Ok(out)
    }

    // ---- tasks ----

    /// Insert or replace a task that is not archived.
    pub fn put_task(&self, row: &TaskRow) -> Result<(), StoreError> {
        let t = &row.info;
        self.conn.execute(
            "INSERT OR REPLACE INTO task (id, title, spec, status, priority, labels, repo, workspace,
                                          scope, steps, blocked, created_by, created, updated,
                                          started, done, run_by, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, 0)",
            params![
                t.id.number() as i64,
                t.title,
                t.spec,
                text(&t.status),
                text(&t.priority),
                json(&t.labels)?,
                t.repo,
                t.workspace.as_ref().map(json).transpose()?,
                json(&t.scope)?,
                json(&t.steps)?,
                t.blocked,
                text(&t.created_by),
                t.created,
                t.updated,
                t.started,
                t.done,
                row.run_by.as_ref().map(text),
            ],
        )?;
        Ok(())
    }

    /// The tasks that are not archived, by id.
    pub fn tasks(&self) -> Result<Vec<TaskRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, spec, status, priority, labels, repo, workspace, scope, steps,
                    blocked, created_by, created, updated, started, done, run_by
             FROM task WHERE archived = 0 ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                (
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ),
                (
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, i64>(13)?,
                    r.get::<_, Option<i64>>(14)?,
                    r.get::<_, Option<i64>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                ),
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                (id, title, spec, status, priority, labels, repo, workspace),
                (scope, steps, blocked, created_by, created, updated, started, done, run_by),
            ) = row?;
            out.push(TaskRow {
                info: TaskInfo {
                    id: TaskId::new(positive(id)?),
                    title,
                    spec,
                    status: parse(&status)?,
                    priority: parse(&priority)?,
                    labels: from_json(&labels)?,
                    repo,
                    workspace: workspace.as_deref().map(from_json).transpose()?,
                    scope: from_json(&scope)?,
                    steps: from_json(&steps)?,
                    blocked,
                    created_by: parse(&created_by)?,
                    created,
                    updated,
                    started,
                    done,
                    queued: None,
                },
                run_by: run_by.as_deref().map(parse::<RunBy>).transpose()?,
            });
        }
        Ok(out)
    }

    /// Move a task to the archive. Its history stays.
    pub fn archive_task(&self, id: &TaskId) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE task SET archived = 1 WHERE id = ?1",
            params![id.number() as i64],
        )?;
        Ok(())
    }

    pub fn add_history(&self, task: &TaskId, entry: &HistoryEntry) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO history (task, at, who, change) VALUES (?1, ?2, ?3, ?4)",
            params![task.number() as i64, entry.at, text(&entry.who), entry.text],
        )?;
        Ok(())
    }

    /// A task's history, oldest first.
    pub fn history(&self, task: &TaskId) -> Result<Vec<HistoryEntry>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT at, who, change FROM history WHERE task = ?1 ORDER BY rowid")?;
        let rows = stmt.query_map(params![task.number() as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (at, who, text) = row?;
            out.push(HistoryEntry {
                at,
                who: parse(&who)?,
                text,
            });
        }
        Ok(out)
    }

    // ---- the queue ----

    pub fn set_queue(&mut self, order: &[TaskId]) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM queue", [])?;
        for (rank, task) in order.iter().enumerate() {
            tx.execute(
                "INSERT INTO queue (task, rank) VALUES (?1, ?2)",
                params![task.number() as i64, rank as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn queue(&self) -> Result<Vec<TaskId>, StoreError> {
        let mut stmt = self.conn.prepare("SELECT task FROM queue ORDER BY rank")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for id in rows {
            out.push(TaskId::new(positive(id?)?));
        }
        Ok(out)
    }

    // ---- schedules ----

    /// Insert or replace a schedule. `info.last` is not saved here: runs
    /// have their own table.
    pub fn put_schedule(&self, row: &SchedRow) -> Result<(), StoreError> {
        let s = &row.info;
        self.conn.execute(
            "INSERT OR REPLACE INTO schedule (id, task, kind, grace_minutes, retry_after_reset, paused,
                                              next_run, not_before, retry_at, active_run, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                s.id.number() as i64,
                s.task.number() as i64,
                json(&s.kind)?,
                s.grace_minutes,
                s.retry_after_reset,
                s.paused,
                s.next_run,
                row.not_before,
                row.retry_at,
                row.active_run,
                s.created,
            ],
        )?;
        Ok(())
    }

    pub fn schedules(&self) -> Result<Vec<SchedRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, task, kind, grace_minutes, retry_after_reset, paused, next_run, not_before,
                    retry_at, active_run, created
             FROM schedule ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, u32>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, bool>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, i64>(10)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                task,
                kind,
                grace_minutes,
                retry_after_reset,
                paused,
                next_run,
                not_before,
                retry_at,
                active_run,
                created,
            ) = row?;
            let id = ScheduleId::new(positive(id)?);
            let last = self.runs(&id, 1)?.pop();
            out.push(SchedRow {
                info: ScheduleInfo {
                    id,
                    task: TaskId::new(positive(task)?),
                    kind: from_json::<ScheduleKind>(&kind)?,
                    grace_minutes,
                    retry_after_reset,
                    paused,
                    next_run,
                    last,
                    created,
                },
                not_before,
                retry_at,
                active_run,
            });
        }
        Ok(out)
    }

    /// Forget a schedule and its runs.
    pub fn delete_schedule(&self, id: &ScheduleId) -> Result<(), StoreError> {
        let n = id.number() as i64;
        self.conn
            .execute("DELETE FROM schedule_run WHERE schedule = ?1", params![n])?;
        self.conn
            .execute("DELETE FROM schedule WHERE id = ?1", params![n])?;
        Ok(())
    }

    /// Record a run and keep only the last 50 of the schedule. Returns its row.
    pub fn add_run(&self, schedule: &ScheduleId, run: &ScheduleRun) -> Result<i64, StoreError> {
        let n = schedule.number() as i64;
        let row: i64 = self.conn.query_row(
            "INSERT INTO schedule_run (schedule, planned_at, started_at, outcome, reason)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![
                n,
                run.planned_at,
                run.started_at,
                text(&run.outcome),
                run.reason
            ],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "DELETE FROM schedule_run WHERE schedule = ?1 AND id NOT IN
                 (SELECT id FROM schedule_run WHERE schedule = ?1 ORDER BY id DESC LIMIT ?2)",
            params![n, KEEP_RUNS],
        )?;
        Ok(row)
    }

    /// Change the outcome of a run that was recorded as started.
    pub fn update_run(&self, row: i64, run: &ScheduleRun) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE schedule_run SET started_at = ?2, outcome = ?3, reason = ?4 WHERE id = ?1",
            params![row, run.started_at, text(&run.outcome), run.reason],
        )?;
        Ok(())
    }

    /// The newest `limit` runs of a schedule, oldest first.
    pub fn runs(&self, schedule: &ScheduleId, limit: i64) -> Result<Vec<ScheduleRun>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT planned_at, started_at, outcome, reason FROM schedule_run
             WHERE schedule = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![schedule.number() as i64, limit], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (planned_at, started_at, outcome, reason) = row?;
            out.push(ScheduleRun {
                planned_at,
                started_at,
                outcome: parse(&outcome)?,
                reason,
            });
        }
        out.reverse();
        Ok(out)
    }

    // ---- usage ----

    /// Keep the last usage read of a harness.
    pub fn put_usage(&self, report: &UsageReport) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO usage (harness, report) VALUES (?1, ?2)",
            params![report.harness, json(report)?],
        )?;
        Ok(())
    }

    pub fn usage(&self) -> Result<Vec<UsageReport>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT report FROM usage ORDER BY harness")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(from_json(&row?)?);
        }
        Ok(out)
    }

    /// The task archive flag, for a clearer error on an archived task.
    pub fn is_archived(&self, id: &TaskId) -> Result<bool, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT archived FROM task WHERE id = ?1",
                params![id.number() as i64],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    // ---- projects and workspaces ----

    /// Insert or update a project. A second project for the same repo
    /// fails, so a mistake never replaces the first one.
    pub fn put_project(&self, p: &ProjectInfo) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO project (id, name, repo, default_branch, stage, error, seed_commit,
                                  seed_folder, ecosystems, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (id) DO UPDATE SET
                 name = excluded.name, repo = excluded.repo,
                 default_branch = excluded.default_branch, stage = excluded.stage,
                 error = excluded.error, seed_commit = excluded.seed_commit,
                 seed_folder = excluded.seed_folder, ecosystems = excluded.ecosystems,
                 created = excluded.created, updated = excluded.updated",
            params![
                p.id.number() as i64,
                p.name,
                p.repo,
                p.default_branch,
                text(&p.stage),
                p.error,
                p.seed_commit,
                p.seed_folder,
                json(&p.ecosystems)?,
                p.created,
                p.updated,
            ],
        )?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<ProjectInfo>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, repo, default_branch, stage, error, seed_commit, seed_folder,
                    ecosystems, created, updated
             FROM project ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                name,
                repo,
                default_branch,
                stage,
                error,
                seed_commit,
                seed_folder,
                ecosystems,
                created,
                updated,
            ) = row?;
            out.push(ProjectInfo {
                id: ProjectId::new(positive(id)?),
                name,
                repo,
                default_branch,
                stage: parse(&stage)?,
                error,
                seed_commit,
                seed_folder,
                ecosystems: from_json(&ecosystems)?,
                created,
                updated,
            });
        }
        Ok(out)
    }

    pub fn delete_project(&self, id: &ProjectId) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM project WHERE id = ?1",
            params![id.number() as i64],
        )?;
        Ok(())
    }

    /// Insert or replace a workspace. `task` is the task it was made for.
    pub fn put_workspace(&self, w: &WorkspaceInfo) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO workspace (id, project, laptop_folder, host_folder, branch,
                                               task, sync, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                w.id.number() as i64,
                w.project.number() as i64,
                w.laptop_folder,
                w.host_folder,
                w.branch,
                w.task.as_ref().map(|t| t.number() as i64),
                w.sync.as_ref().map(json).transpose()?,
                w.created,
            ],
        )?;
        Ok(())
    }

    pub fn workspaces(&self) -> Result<Vec<WorkspaceInfo>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, project, laptop_folder, host_folder, branch, task, sync, created
             FROM workspace ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, project, laptop_folder, host_folder, branch, task, sync, created) = row?;
            out.push(WorkspaceInfo {
                id: WorkspaceId::new(positive(id)?),
                project: ProjectId::new(positive(project)?),
                laptop_folder,
                host_folder,
                branch,
                task: task.map(positive).transpose()?.map(TaskId::new),
                sync: sync.as_deref().map(from_json).transpose()?,
                created,
            });
        }
        Ok(out)
    }

    pub fn delete_workspace(&self, id: &WorkspaceId) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM workspace WHERE id = ?1",
            params![id.number() as i64],
        )?;
        Ok(())
    }
}

/// The Telegram gateway's memory (SPEC 17): the paired account, the next
/// update to fetch, mute, and pairing. One row; the default when none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelegramRow {
    /// The bot whose updates `offset` counts: a new bot starts at 0.
    pub bot_id: Option<i64>,
    pub user_id: Option<i64>,
    pub chat_id: Option<i64>,
    pub name: Option<String>,
    /// Updates below it were handled; `getUpdates` starts here.
    pub offset: i64,
    pub muted_until: Option<i64>,
    /// `salt$sha256`, never the code itself.
    pub pair_code_hash: Option<String>,
    pub pair_expires: Option<i64>,
    /// Wrong codes since the last pairing code was made.
    pub pair_failures: u32,
    pub pair_locked_until: Option<i64>,
}

impl Store {
    pub fn telegram(&self) -> Result<TelegramRow, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT bot_id, user_id, chat_id, name, \"offset\", muted_until, pair_code_hash,
                        pair_expires, pair_failures, pair_locked_until
                 FROM telegram WHERE id = 1",
                [],
                |r| {
                    Ok(TelegramRow {
                        bot_id: r.get(0)?,
                        user_id: r.get(1)?,
                        chat_id: r.get(2)?,
                        name: r.get(3)?,
                        offset: r.get(4)?,
                        muted_until: r.get(5)?,
                        pair_code_hash: r.get(6)?,
                        pair_expires: r.get(7)?,
                        pair_failures: r.get(8)?,
                        pair_locked_until: r.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn put_telegram(&self, t: &TelegramRow) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO telegram (id, bot_id, user_id, chat_id, name, \"offset\",
                 muted_until, pair_code_hash, pair_expires, pair_failures, pair_locked_until)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                t.bot_id,
                t.user_id,
                t.chat_id,
                t.name,
                t.offset,
                t.muted_until,
                t.pair_code_hash,
                t.pair_expires,
                t.pair_failures,
                t.pair_locked_until
            ],
        )?;
        Ok(())
    }

    /// Notification keys that sent a message at `since` or later, with
    /// the time of their last one.
    pub fn notify_log(&self, since: i64) -> Result<Vec<(String, i64)>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, last_sent FROM notify_log WHERE last_sent >= ?1")?;
        let rows = stmt.query_map(params![since], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Note that `key` sent a message at `at`. Rows a day older go.
    pub fn put_notify_log(&self, key: &str, at: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO notify_log (key, last_sent) VALUES (?1, ?2)",
            params![key, at],
        )?;
        self.conn.execute(
            "DELETE FROM notify_log WHERE last_sent < ?1",
            params![at - 24 * 3600],
        )?;
        Ok(())
    }
}

/// An enum's wire name, the same text the protocol uses.
fn text<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}

fn parse<T: DeserializeOwned>(s: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|_| StoreError::Bad(s.to_owned()))
}

fn json<T: Serialize>(v: &T) -> Result<String, StoreError> {
    serde_json::to_string(v).map_err(|e| StoreError::Bad(e.to_string()))
}

fn from_json<T: DeserializeOwned>(s: &str) -> Result<T, StoreError> {
    serde_json::from_str(s).map_err(|e| StoreError::Bad(format!("{e}: {}", cut(s))))
}

fn cut(s: &str) -> &str {
    let mut end = s.len().min(80);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn positive(n: i64) -> Result<u64, StoreError> {
    u64::try_from(n)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| StoreError::Bad(n.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u64) -> PaneRow {
        PaneRow {
            tmux_boot: None,
            info: PaneInfo {
                id: PaneId::new(n),
                kind: PaneKind::Agent,
                title: "T-1".into(),
                cwd: "/tmp".into(),
                harness: Some("h".into()),
                model: None,
                workspace: None,
                lamp: Lamp::Idle,
                unseen: false,
                summary: None,
                session: None,
                exit: None,
                task: None,
                created: 5,
                voice: false,
            },
            hook_lamp: None,
            state_time: 0,
            ended: false,
        }
    }

    #[test]
    fn panes_round_trip_and_ids_never_repeat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        let store = Store::open(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let a = store.next_pane().unwrap();
        let b = store.next_pane().unwrap();
        assert_eq!((a.number(), b.number()), (1, 2));
        let mut r = row(b.number());
        r.tmux_boot = Some(462);
        r.info.task = Some(TaskId::new(2));
        store.insert(&r, "laptop").unwrap();
        assert_eq!(store.panes().unwrap(), vec![r.clone()]);
        r.info.lamp = Lamp::YourTurn;
        r.info.unseen = true;
        r.info.summary = Some("Done.".into());
        r.info.exit = Some(3);
        r.hook_lamp = Some(Lamp::YourTurn);
        r.state_time = 9;
        r.ended = true;
        r.info.task = Some(TaskId::new(7));
        store.update(&r).unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.panes().unwrap(), vec![r.clone()]);
        store.delete(&r.info.id).unwrap();
        assert!(store.panes().unwrap().is_empty());
        assert_eq!(
            store.next_pane().unwrap().number(),
            3,
            "a deleted id is not used again"
        );
        store.reserve(40).unwrap();
        assert_eq!(store.next_pane().unwrap().number(), 41);
    }

    #[test]
    fn a_panes_voice_record_survives_a_reopen_and_a_resume_clears_its_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        let store = Store::open(&path).unwrap();
        let id = store.next_pane().unwrap();
        store.insert(&row(id.number()), "vps").unwrap();
        assert_eq!(
            store.voice_records().unwrap(),
            [(id.clone(), PaneVoiceRecord::default())],
            "a pane with no recorded root has no voice"
        );
        let root = PaneRoot {
            tmux_pane: TmuxPane::parse("%12").unwrap(),
            pid: 4242,
            start: "987654".into(),
        };
        store.set_root(&id, &root).unwrap();
        store.revoke_voice(&id).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let want = PaneVoiceRecord {
            root: Some(root.clone()),
            revoked: true,
        };
        assert_eq!(store.voice_records().unwrap(), [(id.clone(), want)]);
        store.set_root(&id, &root).unwrap();
        assert!(!store.voice_records().unwrap()[0].1.revoked);
    }

    #[test]
    fn a_newer_store_does_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        let store = Store::open(&path).unwrap();
        let found: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(found, SCHEMA);
        store
            .conn
            .execute_batch(&format!("PRAGMA user_version = {};", SCHEMA + 1))
            .unwrap();
        drop(store);
        assert!(matches!(
            Store::open(&path),
            Err(StoreError::Newer { found, .. }) if found == SCHEMA + 1
        ));
    }

    #[test]
    fn a_version_1_store_migrates_and_keeps_its_panes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        // A store exactly as the first deck wrote it.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!("BEGIN; {V1} PRAGMA user_version = 1; COMMIT;"))
            .unwrap();
        conn.execute(
            "INSERT INTO pane (id, kind, host, title, cwd, lamp, tmux_session, created)
             VALUES (7, 'agent', 'laptop', 'old', '/tmp', 'idle', 'p7', 3)",
            [],
        )
        .unwrap();
        conn.execute("UPDATE counter SET value = 7 WHERE name = 'pane'", [])
            .unwrap();
        drop(conn);

        let mut store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA);
        let panes = store.panes().unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(
            (panes[0].info.id.number(), panes[0].info.title.as_str()),
            (7, "old")
        );
        assert_eq!(store.next_pane().unwrap().number(), 8);
        let t = store.next_task().unwrap();
        assert_eq!(t.as_str(), "T-1");
        assert_eq!(store.next_schedule().unwrap().as_str(), "S-1");
        assert!(store.tasks().unwrap().is_empty());
        store.set_queue(&[t]).unwrap();
        drop(store);
        // Opening again runs no migration twice.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.queue().unwrap().len(), 1);
        assert_eq!(store.next_task().unwrap().as_str(), "T-2");
    }

    #[test]
    fn a_version_2_store_migrates_and_gains_projects_and_workspaces() {
        use deck_proto::{ProjectStage, SyncBadge, SyncReport};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        // A store exactly as the second deck wrote it, with a task in it.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "BEGIN; {V1} {V2} PRAGMA user_version = 2; COMMIT;"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO task (id, title, spec, status, priority, labels, scope, steps,
                               created_by, created, updated)
             VALUES (4, 'kept', '', 'ready', 'normal', '[]', '[]', '[]', 'cli', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute("UPDATE counter SET value = 4 WHERE name = 'task'", [])
            .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA);
        let tasks = store.tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].info.title, "kept");
        assert_eq!(store.next_task().unwrap().as_str(), "T-5");
        assert!(store.projects().unwrap().is_empty());
        assert!(store.workspaces().unwrap().is_empty());

        let pr = store.next_project().unwrap();
        assert_eq!(pr.as_str(), "pr-1");
        let mut project = ProjectInfo {
            id: pr.clone(),
            name: "api".into(),
            repo: "/Users/me/api".into(),
            default_branch: "main".into(),
            stage: ProjectStage::Added,
            error: None,
            seed_commit: None,
            seed_folder: None,
            ecosystems: vec![],
            created: 1,
            updated: 1,
        };
        store.put_project(&project).unwrap();
        project.stage = ProjectStage::Error;
        project.error = Some("no seed".into());
        project.seed_commit = Some("a".repeat(40));
        project.seed_folder = Some("/home/me/cyberspace/projects/pr-1/seed".into());
        project.ecosystems = vec!["node".into(), "rust".into()];
        project.updated = 2;
        store.put_project(&project).unwrap();
        let twin = ProjectInfo {
            id: store.next_project().unwrap(),
            ..project.clone()
        };
        assert!(
            store.put_project(&twin).is_err(),
            "a second project for one repo is refused"
        );

        let ws = store.next_workspace().unwrap();
        assert_eq!(ws.as_str(), "ws-1");
        let workspace = WorkspaceInfo {
            id: ws.clone(),
            project: pr.clone(),
            laptop_folder: "/Users/me/api-wt/fix".into(),
            host_folder: "/home/me/cyberspace/work/ws-1".into(),
            branch: Some("cd/fix".into()),
            task: Some(TaskId::new(4)),
            sync: Some(SyncReport {
                badge: SyncBadge::Conflicts,
                pending: 3,
                conflicts: vec!["src/a.rs".into()],
                message: None,
                at: 9,
            }),
            created: 5,
        };
        store.put_workspace(&workspace).unwrap();
        drop(store);

        // Opening again runs no migration twice and keeps the rows.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.projects().unwrap(), vec![project]);
        assert_eq!(store.workspaces().unwrap(), vec![workspace]);
        assert_eq!(store.next_workspace().unwrap().as_str(), "ws-2");
        store.delete_workspace(&ws).unwrap();
        store.delete_project(&pr).unwrap();
        assert!(store.projects().unwrap().is_empty());
        assert!(store.workspaces().unwrap().is_empty());
        assert_eq!(store.next_project().unwrap().as_str(), "pr-3");
    }

    #[test]
    fn a_version_4_store_migrates_and_its_panes_gain_a_task_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        // A store exactly as the fourth deck wrote it, with a pane in it.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "BEGIN; {V1} {V2} {V3} {V4} PRAGMA user_version = 4; COMMIT;"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO pane (id, kind, host, title, cwd, harness, lamp, tmux_session, created)
             VALUES (3, 'agent', 'vps', 'old', '/w', 'omp', 'idle', 'p3', 2)",
            [],
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA);
        let mut panes = store.panes().unwrap();
        assert_eq!(panes.len(), 1);
        let mut p = panes.remove(0);
        assert_eq!(
            (
                p.info.title.as_str(),
                p.info.harness.as_deref(),
                p.info.task.as_ref()
            ),
            ("old", Some("omp"), None),
            "an old pane keeps its fields and has no link"
        );
        p.info.task = Some(TaskId::new(9));
        store.update(&p).unwrap();
        drop(store);

        // Opening again runs no migration twice and keeps the link.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.panes().unwrap(), vec![p]);
    }

    #[test]
    fn a_version_5_store_moves_a_preparing_project_to_ready() {
        use deck_proto::ProjectStage;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "BEGIN; {V1} {V2} {V3} {V4} {V5} PRAGMA user_version = 5; COMMIT;"
        ))
        .unwrap();
        for (id, repo, stage) in [(1, "/r/a", "preparing"), (2, "/r/b", "seeding")] {
            conn.execute(
                "INSERT INTO project (id, name, repo, default_branch, stage, seed_commit,
                                      ecosystems, created, updated)
                 VALUES (?1, 'p', ?2, 'main', ?3, 'abc', '[\"node\"]', 1, 1)",
                params![id, repo, stage],
            )
            .unwrap();
        }
        drop(conn);

        let store = Store::open(&path).unwrap();
        let stages: Vec<_> = store
            .projects()
            .unwrap()
            .into_iter()
            .map(|p| (p.repo, p.stage, p.seed_commit))
            .collect();
        assert_eq!(
            stages,
            [
                (
                    "/r/a".to_owned(),
                    ProjectStage::Ready,
                    Some("abc".to_owned())
                ),
                (
                    "/r/b".to_owned(),
                    ProjectStage::Seeding,
                    Some("abc".to_owned())
                ),
            ]
        );
    }

    #[test]
    fn tasks_history_schedules_and_usage_round_trip() {
        use deck_proto::{
            Actor, Priority, RunOutcome, Step, StepMode, StepSpec, StepState, StepStatus,
            TaskStatus, TaskWorkspace, UsageWindowInfo,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.db");
        let store = Store::open(&path).unwrap();
        let id = store.next_task().unwrap();
        let row = TaskRow {
            info: TaskInfo {
                id: id.clone(),
                title: "Fix".into(),
                spec: "## Goal\nx".into(),
                status: TaskStatus::Running,
                priority: Priority::High,
                labels: vec!["api".into()],
                repo: Some("/r".into()),
                workspace: Some(TaskWorkspace {
                    folder: "/w".into(),
                    laptop_folder: None,
                    branch: Some("b".into()),
                }),
                scope: vec!["src/**".into()],
                steps: vec![Step {
                    spec: StepSpec {
                        name: "one".into(),
                        harness: "h".into(),
                        model: None,
                        effort: None,
                        permission: None,
                        mode: StepMode::Headless,
                        readonly: true,
                        gate: deck_proto::Gate::Manual,
                        prompt: "p".into(),
                        max_minutes: Some(5),
                    },
                    state: StepState {
                        status: StepStatus::Running,
                        pane: Some(PaneId::new(3)),
                        started: Some(10),
                        ..Default::default()
                    },
                }],
                blocked: None,
                created_by: Actor::Cli,
                created: 1,
                updated: 2,
                started: Some(10),
                done: None,
                queued: None,
            },
            run_by: Some(RunBy::Queue),
        };
        store.put_task(&row).unwrap();
        let entry = HistoryEntry {
            at: 5,
            who: Actor::You,
            text: "made".into(),
        };
        store.add_history(&id, &entry).unwrap();

        let sid = store.next_schedule().unwrap();
        let mut sched = SchedRow {
            info: ScheduleInfo {
                id: sid.clone(),
                task: id.clone(),
                kind: ScheduleKind::Once { at: 100 },
                grace_minutes: 60,
                retry_after_reset: true,
                paused: false,
                next_run: Some(100),
                last: None,
                created: 1,
            },
            not_before: 0,
            retry_at: Some(400),
            active_run: None,
        };
        for n in 0..60 {
            let run = ScheduleRun {
                planned_at: n,
                started_at: None,
                outcome: RunOutcome::Skipped,
                reason: Some(format!("r{n}")),
            };
            sched.active_run = Some(store.add_run(&sid, &run).unwrap());
        }
        let finished = ScheduleRun {
            planned_at: 59,
            started_at: Some(60),
            outcome: RunOutcome::Finished,
            reason: None,
        };
        store
            .update_run(sched.active_run.unwrap(), &finished)
            .unwrap();
        store.put_schedule(&sched).unwrap();
        let report = UsageReport {
            harness: "h".into(),
            read_at: 9,
            windows: vec![UsageWindowInfo {
                name: "7 Day".into(),
                account: Some("anthropic · one@example.com".into()),
                remaining_percent: Some(95),
                resets_at: Some(1_797_152_400),
            }],
            accounts_without_usage: vec!["anthropic · two@example.com".into()],
            error: None,
            state: None,
        };
        store.put_usage(&report).unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.tasks().unwrap(), vec![row]);
        assert_eq!(store.history(&id).unwrap(), vec![entry]);
        let runs = store.runs(&sid, 1000).unwrap();
        assert_eq!(runs.len(), 50, "only the last 50 runs stay");
        assert_eq!(runs[0].planned_at, 10);
        let loaded = store.schedules().unwrap();
        sched.info.last = Some(finished);
        assert_eq!(loaded, vec![sched]);
        assert_eq!(store.usage().unwrap(), vec![report]);
        store.archive_task(&id).unwrap();
        assert!(store.tasks().unwrap().is_empty());
        assert!(store.is_archived(&id).unwrap());
        assert_eq!(store.history(&id).unwrap().len(), 1, "history stays");
        store.delete_schedule(&sid).unwrap();
        assert!(store.schedules().unwrap().is_empty());
        assert!(store.runs(&sid, 10).unwrap().is_empty());
    }
}
