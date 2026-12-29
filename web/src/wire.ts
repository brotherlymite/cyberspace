// Parse functions for everything that crosses the IPC boundary: deck_call
// answers, the deck://event and deck://link events, the app core commands and
// terminal channel messages. Each one takes `unknown` (JSON from the app core)
// and returns a type from types.ts, or throws a WireError that names the bad
// field. Fields the window does not know are ignored, so a newer deckd can add
// fields without breaking an older window.

import {
  ACTORS,
  APP_MODES,
  CHANNELS,
  EVENT_KINDS,
  FOLDER_KINDS,
  GATES,
  INSTALL_KINDS,
  LAMP_VALUES,
  LINK_FIXES,
  LINK_STATES,
  LOGIN_PHASES,
  MANAGER_PHASES,
  NOTICE_LEVELS,
  PACKAGE_MANAGERS,
  PANE_KINDS,
  PANE_VOICE_PHASES,
  PANE_VOICE_ROLES,
  PERMISSION_LEVELS,
  PENDING_STATES,
  PRIORITIES,
  PROJECT_STAGES,
  ROLES,
  RUN_OUTCOMES,
  SCHEDULE_KINDS,
  SIGN_IN_SITES,
  STEP_MODES,
  STEP_STATUSES,
  SWEEP_KINDS,
  SYNC_BADGES,
  TASK_STATUSES,
  TELEGRAM_STATES,
  TERM_MESSAGE_TYPES,
  TOOL_KINDS,
  USAGE_STATES,
  WEEKDAYS,
  WORKSPACE_STAGES,
  type AppInfo,
  type BackupEntry,
  type CallId,
  type EventFrame,
  type HarnessInfo,
  type HistoryEntry,
  type HostInfo,
  type HostReport,
  type InstallHow,
  type LaptopTerm,
  type LinkState,
  type LoginProvider,
  type LoginState,
  type ManagerMessage,
  type ManagerSettings,
  type ManagerStatus,
  type PairCode,
  type PaneCallId,
  type PaneId,
  type PaneInfo,
  type PaneSignIn,
  type PaneVoiceCall,
  type PaneVoiceTranscript,
  type PaneVoiceUpdate,
  type PendingAction,
  type PendingId,
  type PermissionLevel,
  type Preflight,
  type ProjectId,
  type ProjectInfo,
  type ProjectProgress,
  type ProviderId,
  type RepoInfo,
  type RepoScan,
  type RepoStatus,
  type ScheduleId,
  type ScheduleInfo,
  type ScheduleKind,
  type ScheduleRun,
  type SecretFinding,
  type Seq,
  type SavedBackup,
  type ServiceInstall,
  type Settings,
  type SignInLink,
  type Snapshot,
  type StageEvent,
  type Step,
  type StepSpec,
  type StepState,
  type SweepItem,
  type SyncAlert,
  type SyncEvent,
  type SyncReport,
  type SyncStatus,
  type TelegramStatus,
  type TaskId,
  type TaskInfo,
  type TaskWorkspace,
  type TermId,
  type TermMessage,
  type ToolInfo,
  type UsageReport,
  type UsageWindowInfo,
  type VoiceCall,
  type VoiceCaption,
  type WorkspaceId,
  type WorkspaceInfo,
  type WorkspaceRemoval,
  type WorktreeInfo,
} from './types.ts';
import type { WallId, WallSave } from './walls.ts';

/** A value from the app core that does not have the expected shape. */
export class WireError extends Error {
  override name = 'WireError';
}

// ---- field readers ----

/** A JSON object, with its place in the whole value for error text. */
interface Fields {
  readonly at: string;
  readonly values: Readonly<Record<string, unknown>>;
}

/** Reads one field of an object; `at` names the field in error text. */
type Item<T> = (value: unknown, at: string) => T;

// Every property of a JSON object is `unknown` until read, so this guard holds.
function isObject(v: unknown): v is Readonly<Record<string, unknown>> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function isList(v: unknown): v is readonly unknown[] {
  return Array.isArray(v);
}

function isInt(v: unknown): v is number {
  return typeof v === 'number' && Number.isSafeInteger(v);
}

/** A short, safe description of a bad value: long strings are cut. */
function describe(v: unknown): string {
  if (v === undefined) return 'nothing';
  if (v === null) return 'null';
  if (typeof v === 'string') return JSON.stringify(v.length > 40 ? `${v.slice(0, 40)}…` : v);
  if (isList(v)) return 'a list';
  if (typeof v === 'object') return 'an object';
  return String(v);
}

function fail(at: string, want: string, got: unknown): never {
  throw new WireError(`${at}: want ${want}, got ${describe(got)}`);
}

/** Check that `v` is a JSON object. */
function record(v: unknown, at: string): Fields {
  if (!isObject(v)) fail(at, 'an object', v);
  return { at, values: v };
}

/** An own field of the object; a missing one is undefined. */
function get(f: Fields, key: string): unknown {
  return Object.hasOwn(f.values, key) ? f.values[key] : undefined;
}

function where(f: Fields, key: string): string {
  return `${f.at}.${key}`;
}

function str(f: Fields, key: string): string {
  const v = get(f, key);
  if (typeof v !== 'string') fail(where(f, key), 'a string', v);
  return v;
}

/** A string that may be missing or null: both give undefined. */
function optStr(f: Fields, key: string): string | undefined {
  const v = get(f, key);
  if (v === undefined || v === null) return undefined;
  if (typeof v !== 'string') fail(where(f, key), 'a string', v);
  return v;
}

/** A string that may be null (a missing one is null too). */
function nullStr(f: Fields, key: string): string | null {
  return optStr(f, key) ?? null;
}

/** A whole number that JavaScript holds exactly. */
function int(f: Fields, key: string): number {
  const v = get(f, key);
  if (!isInt(v)) fail(where(f, key), 'a whole number', v);
  return v;
}

/** A whole number that may be missing or null: both give undefined. */
function optInt(f: Fields, key: string): number | undefined {
  const v = get(f, key);
  if (v === undefined || v === null) return undefined;
  if (!isInt(v)) fail(where(f, key), 'a whole number', v);
  return v;
}

function bool(f: Fields, key: string): boolean {
  const v = get(f, key);
  if (typeof v !== 'boolean') fail(where(f, key), 'true or false', v);
  return v;
}

function member<T extends string>(values: readonly T[], v: unknown, at: string): T {
  const hit = typeof v === 'string' ? values.find((x) => x === v) : undefined;
  if (hit === undefined) fail(at, `one of ${values.join(', ')}`, v);
  return hit;
}

/** A reader for a string that must be one of `values`. */
function oneOf<T extends string>(values: readonly T[]): (f: Fields, key: string) => T {
  return (f, key) => member(values, get(f, key), where(f, key));
}

/** A list field, each item read by `item`. */
function list<T>(f: Fields, key: string, item: Item<T>): T[] {
  return listOf(get(f, key), where(f, key), item);
}

function listOf<T>(v: unknown, at: string, item: Item<T>): T[] {
  if (!isList(v)) fail(at, 'a list', v);
  return v.map((x, i) => item(x, `${at}[${i}]`));
}

/** A whole number from 0 to `max`, for Rust's unsigned fields. */
function uint(f: Fields, key: string, max: number): number {
  const v = get(f, key);
  if (!isInt(v) || v < 0 || v > max) fail(where(f, key), `a whole number from 0 to ${max}`, v);
  return v;
}

/** Like `uint`, but missing or null gives undefined. */
function optUint(f: Fields, key: string, max: number): number | undefined {
  const v = get(f, key);
  return v === undefined || v === null ? undefined : uint(f, key, max);
}

/** A field deck-proto reads with `#[serde(default)]`: missing gives `fallback`. */
function orDefault<T>(f: Fields, key: string, read: (f: Fields, key: string) => T, fallback: T): T {
  return get(f, key) === undefined ? fallback : read(f, key);
}

const U8 = 0xff;
const U32 = 0xffff_ffff;

/** A list of strings; a missing one is empty, the way deck-proto reads it. */
function strs(f: Fields, key: string): string[] {
  return get(f, key) === undefined ? [] : list(f, key, (v, at) => (typeof v === 'string' ? v : fail(at, 'a string', v)));
}

/**
 * An object with `key` set, or an empty one when `value` is undefined.
 * Spread it to fill an optional field, which must be missing rather than undefined.
 */
export function opt<K extends string, V>(key: K, value: V | undefined): Partial<Record<K, V>> {
  const out: Partial<Record<K, V>> = {};
  if (value !== undefined) out[key] = value;
  return out;
}

// ---- ids ----

// deck-proto's rule (crates/proto/src/ids.rs): p, then 1 to 12 digits, no leading zero.
const PANE_ID = /^p[1-9][0-9]{0,11}$/;

function isPaneId(s: string): s is PaneId {
  return PANE_ID.test(s);
}

/** The only way to make a PaneId of deckd. */
export function parsePaneId(v: unknown, at = 'pane id'): PaneId {
  if (typeof v !== 'string' || !isPaneId(v)) fail(at, 'a pane id (p and 1 to 12 digits)', v);
  return v;
}

// A laptop terminal belongs to the window, not to deckd: L, then digits. deckd never makes or sees such an id.
const LOCAL_ID = /^L[1-9][0-9]{0,11}$/;

function isLocalId(s: string): s is PaneId {
  return LOCAL_ID.test(s);
}

/** The id of the window's `n`th laptop terminal; `n` counts from 1. */
export function localPaneId(n: number): PaneId {
  const id = `L${n}`;
  if (!isLocalId(id)) fail('laptop terminal id', 'L and 1 to 12 digits', id);
  return id;
}

/** True for a laptop terminal: a tile of this window, not a deckd pane. */
export function isLocalPane(id: PaneId): boolean {
  return LOCAL_ID.test(id);
}

// deck-proto's rule for task and schedule ids: the prefix, then 1 to 12 digits, no leading zero.
const TASK_ID = /^T-[1-9][0-9]{0,11}$/;
const SCHEDULE_ID = /^S-[1-9][0-9]{0,11}$/;

function isTaskId(s: string): s is TaskId {
  return TASK_ID.test(s);
}

function isScheduleId(s: string): s is ScheduleId {
  return SCHEDULE_ID.test(s);
}

/** The only way to make a TaskId. */
export function parseTaskId(v: unknown, at = 'task id'): TaskId {
  if (typeof v !== 'string' || !isTaskId(v)) fail(at, 'a task id (T- and 1 to 12 digits)', v);
  return v;
}

/** The only way to make a ScheduleId. */
export function parseScheduleId(v: unknown, at = 'schedule id'): ScheduleId {
  if (typeof v !== 'string' || !isScheduleId(v)) fail(at, 'a schedule id (S- and 1 to 12 digits)', v);
  return v;
}

// deck-proto's rule for project and workspace ids: the prefix, then 1 to 12 digits, no leading zero.
const PROJECT_ID = /^pr-[1-9][0-9]{0,11}$/;
const WORKSPACE_ID = /^ws-[1-9][0-9]{0,11}$/;

function isProjectId(s: string): s is ProjectId {
  return PROJECT_ID.test(s);
}

function isWorkspaceId(s: string): s is WorkspaceId {
  return WORKSPACE_ID.test(s);
}

/** The only way to make a ProjectId. */
export function parseProjectId(v: unknown, at = 'project id'): ProjectId {
  if (typeof v !== 'string' || !isProjectId(v)) fail(at, 'a project id (pr- and 1 to 12 digits)', v);
  return v;
}

/** The only way to make a WorkspaceId. */
export function parseWorkspaceId(v: unknown, at = 'workspace id'): WorkspaceId {
  if (typeof v !== 'string' || !isWorkspaceId(v)) fail(at, 'a workspace id (ws- and 1 to 12 digits)', v);
  return v;
}

const MAX_TERM_ID = 0xffff_ffff;

function isTermId(v: unknown): v is TermId {
  return isInt(v) && v >= 0 && v <= MAX_TERM_ID;
}

/** The answer of term_open: the id of the new attach. The only way to make a TermId. */
export function parseTermId(v: unknown, at = 'term id'): TermId {
  if (!isTermId(v)) fail(at, 'a terminal id', v);
  return v;
}

// ---- deck-proto ----

const lamp = oneOf(LAMP_VALUES);
const paneKind = oneOf(PANE_KINDS);
const permission = oneOf(PERMISSION_LEVELS);
const noticeLevel = oneOf(NOTICE_LEVELS);
const eventKind = oneOf(EVENT_KINDS);
const taskStatus = oneOf(TASK_STATUSES);
const priority = oneOf(PRIORITIES);
const actor = oneOf(ACTORS);
const stepMode = oneOf(STEP_MODES);
const gate = oneOf(GATES);
const stepStatus = oneOf(STEP_STATUSES);
const runOutcome = oneOf(RUN_OUTCOMES);
const scheduleKind = oneOf(SCHEDULE_KINDS);
const projectStage = oneOf(PROJECT_STAGES);
const syncBadge = oneOf(SYNC_BADGES);

function parseSeq(v: unknown, at: string): Seq {
  if (!isList(v) || v.length !== 2) fail(at, 'a [boot, number] pair', v);
  const [boot, n] = v;
  if (!isInt(boot) || !isInt(n)) fail(at, 'a pair of whole numbers', v);
  return [boot, n];
}

/** A pane, and the answer of `pane_open`, `agent_open` and `pane_resume`. */
export function parsePaneInfo(v: unknown, at = 'pane'): PaneInfo {
  const f = record(v, at);
  return {
    id: parsePaneId(get(f, 'id'), where(f, 'id')),
    kind: paneKind(f, 'kind'),
    title: str(f, 'title'),
    cwd: str(f, 'cwd'),
    ...opt('harness', optStr(f, 'harness')),
    ...opt('model', optStr(f, 'model')),
    ...opt('workspace', optStr(f, 'workspace')),
    lamp: lamp(f, 'lamp'),
    unseen: bool(f, 'unseen'),
    ...opt('summary', optStr(f, 'summary')),
    ...opt('session', optStr(f, 'session')),
    ...opt('exit', optInt(f, 'exit')),
    ...opt('task', get(f, 'task') == null ? undefined : parseTaskId(get(f, 'task'), where(f, 'task'))),
    created: int(f, 'created'),
    // An older deckd sends no flag: no mic.
    voice: orDefault(f, 'voice', bool, false),
  };
}

/** The answer of `snapshot`. */
export function parseSnapshot(v: unknown): Snapshot {
  const f = record(v, 'snapshot');
  return {
    boot: int(f, 'boot'),
    seq: parseSeq(get(f, 'seq'), where(f, 'seq')),
    panes: list(f, 'panes', parsePaneInfo),
  };
}

/** One `deck://event` payload. */
export function parseEventFrame(v: unknown): EventFrame {
  const f = record(v, 'event');
  const seq = parseSeq(get(f, 'seq'), where(f, 'seq'));
  const kind = eventKind(f, 'event');
  const at = where(f, 'payload');
  switch (kind) {
    case 'pane_opened':
    case 'pane_updated':
      return { event: kind, payload: parsePaneInfo(get(f, 'payload'), at), seq };
    case 'pane_removed': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { pane: parsePaneId(get(p, 'pane'), where(p, 'pane')) }, seq };
    }
    case 'notice': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { level: noticeLevel(p, 'level'), text: str(p, 'text') }, seq };
    }
    case 'task_updated':
      return { event: kind, payload: parseTaskInfo(get(f, 'payload'), at), seq };
    case 'task_removed': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { task: parseTaskId(get(p, 'task'), where(p, 'task')) }, seq };
    }
    case 'queue_changed': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { order: list(p, 'order', parseTaskId) }, seq };
    }
    case 'schedule_updated':
      return { event: kind, payload: parseScheduleInfo(get(f, 'payload'), at), seq };
    case 'schedule_removed': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { schedule: parseScheduleId(get(p, 'schedule'), where(p, 'schedule')) }, seq };
    }
    case 'usage_updated':
      return { event: kind, payload: parseUsageReport(get(f, 'payload'), at), seq };
    case 'project_updated':
      return { event: kind, payload: parseProjectInfo(get(f, 'payload'), at), seq };
    case 'project_removed': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { project: parseProjectId(get(p, 'project'), where(p, 'project')) }, seq };
    }
    case 'workspace_updated':
      return { event: kind, payload: parseWorkspaceInfo(get(f, 'payload'), at), seq };
    case 'workspace_removed': {
      const p = record(get(f, 'payload'), at);
      return { event: kind, payload: { workspace: parseWorkspaceId(get(p, 'workspace'), where(p, 'workspace')) }, seq };
    }
    case 'manager_message':
      return { event: kind, payload: parseManagerMessage(get(f, 'payload'), at), seq };
    case 'pending_updated':
      return { event: kind, payload: parsePendingAction(get(f, 'payload'), at), seq };
    case 'manager_status':
      return { event: kind, payload: parseManagerStatus(get(f, 'payload'), at), seq };
    case 'telegram_status':
      return { event: kind, payload: parseTelegramStatus(get(f, 'payload'), at), seq };
    case 'voice_caption':
      return { event: kind, payload: parseVoiceCaption(get(f, 'payload'), at), seq };
    case 'manager_login':
      return { event: kind, payload: parseLoginState(get(f, 'payload'), at), seq };
    case 'pane_voice':
      return { event: kind, payload: parsePaneVoiceUpdate(get(f, 'payload'), at), seq };
    case 'pane_voice_request': {
      const p = record(get(f, 'payload'), at);
      return {
        event: kind,
        payload: {
          pane: parsePaneId(get(p, 'pane'), where(p, 'pane')),
          asking: bool(p, 'asking'),
          click: orDefault(p, 'click', bool, false),
          ...opt('program', optStr(p, 'program')),
        },
        seq,
      };
    }
    case 'pane_sign_in':
      return { event: kind, payload: parsePaneSignIn(get(f, 'payload'), at), seq };
    default: {
      const _exhaustive: never = kind;
      return _exhaustive;
    }
  }
}

function signInSite(link: string): string | undefined {
  return Object.entries(SIGN_IN_SITES).find(([page]) => link.startsWith(`${page}?`))?.[1];
}

function isSignInLink(s: string): s is SignInLink {
  return signInSite(s) !== undefined;
}

function parsePaneSignIn(v: unknown, at: string): PaneSignIn {
  const p = record(v, at);
  const link = str(p, 'link');
  const site = signInSite(link);
  // The error never holds the link.
  if (site === undefined || !isSignInLink(link)) fail(where(p, 'link'), 'a sign-in page the deck opens', null);
  return { pane: parsePaneId(get(p, 'pane'), where(p, 'pane')), link, site };
}

function parseHarness(v: unknown, at: string): HarnessInfo {
  const f = record(v, at);
  return {
    id: str(f, 'id'),
    name: str(f, 'name'),
    binary: str(f, 'binary'),
    installed: bool(f, 'installed'),
    ...opt('version', optStr(f, 'version')),
    install: str(f, 'install'),
    default_permission: permission(f, 'default_permission'),
    models: strs(f, 'models'),
    efforts: strs(f, 'efforts'),
    login: strs(f, 'login'),
  };
}

/** The answer of `harness_list`. */
export function parseHarnessList(v: unknown): HarnessInfo[] {
  return listOf(v, 'harnesses', parseHarness);
}

/** A permission level picked in the launcher. */
export function parsePermission(v: unknown): PermissionLevel {
  return member(PERMISSION_LEVELS, v, 'permission');
}

// ---- tasks, queue, schedules, usage (SPEC 14, 15, 11.7) ----

function optPaneId(f: Fields, key: string): PaneId | undefined {
  const v = get(f, key);
  return v === undefined || v === null ? undefined : parsePaneId(v, where(f, key));
}

function optPermission(f: Fields, key: string): PermissionLevel | undefined {
  const v = get(f, key);
  return v === undefined || v === null ? undefined : member(PERMISSION_LEVELS, v, where(f, key));
}

/** The spec fields of a step; deck-proto's defaults fill the missing ones. */
function stepSpec(f: Fields): StepSpec {
  return {
    name: str(f, 'name'),
    harness: str(f, 'harness'),
    ...opt('model', optStr(f, 'model')),
    ...opt('effort', optStr(f, 'effort')),
    ...opt('permission', optPermission(f, 'permission')),
    mode: orDefault(f, 'mode', stepMode, 'interactive'),
    readonly: orDefault(f, 'readonly', bool, false),
    gate: orDefault(f, 'gate', gate, 'auto'),
    prompt: str(f, 'prompt'),
    ...opt('max_minutes', optUint(f, 'max_minutes', U32)),
  };
}

function parseStepState(v: unknown, at: string): StepState {
  if (v === undefined) return { status: 'pending' };
  const f = record(v, at);
  return {
    status: orDefault(f, 'status', stepStatus, 'pending'),
    ...opt('pane', optPaneId(f, 'pane')),
    ...opt('exit', optInt(f, 'exit')),
    ...opt('result', optStr(f, 'result')),
    ...opt('started', optInt(f, 'started')),
    ...opt('ended', optInt(f, 'ended')),
  };
}

function parseStep(v: unknown, at: string): Step {
  const f = record(v, at);
  return { ...stepSpec(f), state: parseStepState(get(f, 'state'), where(f, 'state')) };
}

function parseWorkspace(v: unknown, at: string): TaskWorkspace {
  const f = record(v, at);
  return {
    folder: str(f, 'folder'),
    ...opt('laptop_folder', optStr(f, 'laptop_folder')),
    ...opt('branch', optStr(f, 'branch')),
  };
}

/** A task, and the answer of most task commands. */
export function parseTaskInfo(v: unknown, at = 'task'): TaskInfo {
  const f = record(v, at);
  const ws = get(f, 'workspace');
  return {
    id: parseTaskId(get(f, 'id'), where(f, 'id')),
    title: str(f, 'title'),
    spec: str(f, 'spec'),
    status: taskStatus(f, 'status'),
    priority: priority(f, 'priority'),
    labels: strs(f, 'labels'),
    ...opt('repo', optStr(f, 'repo')),
    ...opt('workspace', ws === undefined || ws === null ? undefined : parseWorkspace(ws, where(f, 'workspace'))),
    scope: strs(f, 'scope'),
    steps: orDefault(f, 'steps', (g, key) => list(g, key, parseStep), []),
    ...opt('blocked', optStr(f, 'blocked')),
    created_by: actor(f, 'created_by'),
    created: int(f, 'created'),
    updated: int(f, 'updated'),
    ...opt('started', optInt(f, 'started')),
    ...opt('done', optInt(f, 'done')),
    ...opt('queued', optUint(f, 'queued', U32)),
  };
}

/** The answer of `task_list`. */
export function parseTaskList(v: unknown): TaskInfo[] {
  return listOf(v, 'tasks', parseTaskInfo);
}

/** The answer of `queue_list`, `queue_add`, `queue_remove` and `queue_move`: first to last. */
export function parseQueue(v: unknown): TaskId[] {
  return listOf(v, 'queue', parseTaskId);
}

function parseHistoryEntry(v: unknown, at: string): HistoryEntry {
  const f = record(v, at);
  return { at: int(f, 'at'), who: actor(f, 'who'), text: str(f, 'text') };
}

/** The answer of `task_history`. */
export function parseHistory(v: unknown): HistoryEntry[] {
  return listOf(v, 'history', parseHistoryEntry);
}

/** The `kind` tag and its fields, which sit flat in a schedule. */
function parseScheduleKind(f: Fields): ScheduleKind {
  const kind = scheduleKind(f, 'kind');
  switch (kind) {
    case 'once':
      return { kind, at: int(f, 'at') };
    case 'repeat':
      return {
        kind,
        days: list(f, 'days', (v, at) => member(WEEKDAYS, v, at)),
        time: str(f, 'time'),
        time_zone: str(f, 'time_zone'),
      };
    case 'before_reset':
      return {
        kind,
        harness: str(f, 'harness'),
        window: str(f, 'window'),
        hours_before: uint(f, 'hours_before', U32),
        min_percent: uint(f, 'min_percent', U8),
        reserve_percent: uint(f, 'reserve_percent', U8),
        when_unknown_run: orDefault(f, 'when_unknown_run', bool, false),
      };
    default: {
      const _exhaustive: never = kind;
      return _exhaustive;
    }
  }
}

function parseScheduleRun(v: unknown, at: string): ScheduleRun {
  const f = record(v, at);
  return {
    planned_at: int(f, 'planned_at'),
    ...opt('started_at', optInt(f, 'started_at')),
    outcome: runOutcome(f, 'outcome'),
    ...opt('reason', optStr(f, 'reason')),
  };
}

/** A schedule, and the answer of `schedule_create`, `schedule_pause` and `schedule_skip_next`. */
export function parseScheduleInfo(v: unknown, at = 'schedule'): ScheduleInfo {
  const f = record(v, at);
  const last = get(f, 'last');
  return {
    ...parseScheduleKind(f),
    id: parseScheduleId(get(f, 'id'), where(f, 'id')),
    task: parseTaskId(get(f, 'task'), where(f, 'task')),
    grace_minutes: uint(f, 'grace_minutes', U32),
    retry_after_reset: bool(f, 'retry_after_reset'),
    paused: bool(f, 'paused'),
    ...opt('next_run', optInt(f, 'next_run')),
    ...opt('last', last === undefined || last === null ? undefined : parseScheduleRun(last, where(f, 'last'))),
    created: int(f, 'created'),
  };
}

/** The answer of `schedule_list`. */
export function parseScheduleList(v: unknown): ScheduleInfo[] {
  return listOf(v, 'schedules', parseScheduleInfo);
}

function parseUsageWindow(v: unknown, at: string): UsageWindowInfo {
  const f = record(v, at);
  return {
    name: str(f, 'name'),
    ...opt('account', optStr(f, 'account')),
    ...opt('remaining_percent', optUint(f, 'remaining_percent', U8)),
    ...opt('resets_at', optInt(f, 'resets_at')),
  };
}

const usageState = oneOf(USAGE_STATES);

/** A harness's last usage read, and the answer of `usage_refresh`. */
export function parseUsageReport(v: unknown, at = 'usage report'): UsageReport {
  const f = record(v, at);
  const quiet = strs(f, 'accounts_without_usage');
  return {
    harness: str(f, 'harness'),
    read_at: int(f, 'read_at'),
    windows: orDefault(f, 'windows', (g, key) => list(g, key, parseUsageWindow), []),
    ...opt('accounts_without_usage', quiet.length > 0 ? quiet : undefined),
    ...opt('error', optStr(f, 'error')),
    ...opt('state', get(f, 'state') === undefined ? undefined : usageState(f, 'state')),
  };
}

/** The answer of `usage_list`. */
export function parseUsageList(v: unknown): UsageReport[] {
  return listOf(v, 'usage', parseUsageReport);
}

// ---- projects, workspaces and sync (SPEC 9, 10) ----

/** The answer of `host_info`. */
export function parseHostInfo(v: unknown): HostInfo {
  const f = record(v, 'host info');
  return {
    version: str(f, 'version'),
    os: str(f, 'os'),
    arch: str(f, 'arch'),
    remote: bool(f, 'remote'),
    root: str(f, 'root'),
    work_root: str(f, 'work_root'),
    // Older deckd builds do not send it.
    home: optStr(f, 'home') ?? '',
  };
}

const toolKind = oneOf(TOOL_KINDS);
const installKind = oneOf(INSTALL_KINDS);
const sweepKind = oneOf(SWEEP_KINDS);

function parseInstallHow(v: unknown, at: string): InstallHow {
  const f = record(v, at);
  return { kind: installKind(f, 'kind'), shown: str(f, 'shown') };
}

function parseTool(v: unknown, at: string): ToolInfo {
  const f = record(v, at);
  const install = get(f, 'install');
  return {
    id: str(f, 'id'),
    name: str(f, 'name'),
    kind: toolKind(f, 'kind'),
    found: bool(f, 'found'),
    ...opt('version', optStr(f, 'version')),
    ...opt('path', optStr(f, 'path')),
    required: bool(f, 'required'),
    needed_by: strs(f, 'needed_by'),
    ...opt('install', install === undefined || install === null ? undefined : parseInstallHow(install, where(f, 'install'))),
  };
}

/** The answer of `host_tools`. */
export function parseToolList(v: unknown): ToolInfo[] {
  return listOf(v, 'tools', parseTool);
}

function parseSweepItem(v: unknown, at: string): SweepItem {
  const f = record(v, at);
  return {
    path: str(f, 'path'),
    kind: sweepKind(f, 'kind'),
    bytes: uint(f, 'bytes', Number.MAX_SAFE_INTEGER),
    modified: int(f, 'modified'),
    reason: str(f, 'reason'),
  };
}

/** The answer of `sweep_list`. */
export function parseSweepList(v: unknown): SweepItem[] {
  return listOf(v, 'sweep', parseSweepItem);
}

/** The answer of `sweep_delete`: the bytes freed. */
export function parseBytesFreed(v: unknown): number {
  if (!isInt(v) || v < 0) fail('bytes freed', 'a whole number from 0', v);
  return v;
}

/** A project, and the answer of `project_setup` and `project_retry`. */
export function parseProjectInfo(v: unknown, at = 'project'): ProjectInfo {
  const f = record(v, at);
  return {
    id: parseProjectId(get(f, 'id'), where(f, 'id')),
    name: str(f, 'name'),
    repo: str(f, 'repo'),
    default_branch: str(f, 'default_branch'),
    stage: projectStage(f, 'stage'),
    ...opt('error', optStr(f, 'error')),
    ...opt('seed_commit', optStr(f, 'seed_commit')),
    ...opt('seed_folder', optStr(f, 'seed_folder')),
    ecosystems: strs(f, 'ecosystems'),
    created: int(f, 'created'),
    updated: int(f, 'updated'),
  };
}

/** The answer of `project_list`. */
export function parseProjectList(v: unknown): ProjectInfo[] {
  return listOf(v, 'projects', parseProjectInfo);
}

export function parseSyncReport(v: unknown, at = 'sync report'): SyncReport {
  const f = record(v, at);
  return {
    badge: syncBadge(f, 'badge'),
    pending: orDefault(f, 'pending', (g, key) => uint(g, key, U32), 0),
    conflicts: strs(f, 'conflicts'),
    ...opt('message', optStr(f, 'message')),
    at: int(f, 'at'),
  };
}

function optSyncReport(f: Fields, key: string): SyncReport | undefined {
  const v = get(f, key);
  return v === undefined || v === null ? undefined : parseSyncReport(v, where(f, key));
}

/** A workspace, and the answer of `workspace_start`. */
export function parseWorkspaceInfo(v: unknown, at = 'workspace'): WorkspaceInfo {
  const f = record(v, at);
  const task = get(f, 'task');
  return {
    id: parseWorkspaceId(get(f, 'id'), where(f, 'id')),
    project: parseProjectId(get(f, 'project'), where(f, 'project')),
    laptop_folder: str(f, 'laptop_folder'),
    host_folder: str(f, 'host_folder'),
    ...opt('branch', optStr(f, 'branch')),
    ...opt('task', task === undefined || task === null ? undefined : parseTaskId(task, where(f, 'task'))),
    ...opt('sync', optSyncReport(f, 'sync')),
    created: int(f, 'created'),
  };
}

/** The answer of `workspace_list`. */
export function parseWorkspaceList(v: unknown): WorkspaceInfo[] {
  return listOf(v, 'workspaces', parseWorkspaceInfo);
}

// ---- the manager and Telegram (SPEC 16, 17) ----

const channel = oneOf(CHANNELS);
const role = oneOf(ROLES);
const pendingState = oneOf(PENDING_STATES);
const managerPhase = oneOf(MANAGER_PHASES);
const telegramState = oneOf(TELEGRAM_STATES);
const U64 = Number.MAX_SAFE_INTEGER;

// deck-proto's rule (check_pending_id): 16 lowercase hex characters.
const PENDING_ID = /^[0-9a-f]{16}$/;

function isPendingId(s: string): s is PendingId {
  return PENDING_ID.test(s);
}

/** The only way to make a PendingId. */
export function parsePendingId(v: unknown, at = 'pending action id'): PendingId {
  if (typeof v !== 'string' || !isPendingId(v)) fail(at, 'a pending action id (16 hex characters)', v);
  return v;
}

// The app core checks call ids with the same rule before they go back to deckd.
const CALL_ID = /^[A-Za-z0-9_.:-]{1,200}$/;

function isCallId(s: string): s is CallId {
  return CALL_ID.test(s);
}

/** A manager message, from `manager_history` or a `manager_message` event. */
export function parseManagerMessage(v: unknown, at = 'manager message'): ManagerMessage {
  const f = record(v, at);
  const pending = get(f, 'pending');
  return {
    id: uint(f, 'id', U64),
    channel: channel(f, 'channel'),
    role: role(f, 'role'),
    text: str(f, 'text'),
    at: int(f, 'at'),
    ...opt('tool', optStr(f, 'tool')),
    ...opt('pending', pending === undefined || pending === null ? undefined : parsePendingId(pending, where(f, 'pending'))),
  };
}

/** The answer of `manager_history`: oldest first. */
export function parseManagerHistory(v: unknown): ManagerMessage[] {
  return listOf(v, 'manager history', parseManagerMessage);
}

/** A pending action, from `pending_list`, `pending_approve`, `pending_reject` or a `pending_updated` event. */
export function parsePendingAction(v: unknown, at = 'pending action'): PendingAction {
  const f = record(v, at);
  return {
    id: parsePendingId(get(f, 'id'), where(f, 'id')),
    channel: channel(f, 'channel'),
    summary: str(f, 'summary'),
    tool: str(f, 'tool'),
    args: str(f, 'args'),
    created: int(f, 'created'),
    expires: int(f, 'expires'),
    state: pendingState(f, 'state'),
    ...opt('outcome', optStr(f, 'outcome')),
  };
}

/** The answer of `pending_list`. */
export function parsePendingList(v: unknown): PendingAction[] {
  return listOf(v, 'pending actions', parsePendingAction);
}

/** A `manager_status` event. */
export function parseManagerStatus(v: unknown, at = 'manager status'): ManagerStatus {
  const f = record(v, at);
  return {
    phase: managerPhase(f, 'phase'),
    channel: channel(f, 'channel'),
    ...opt('detail', optStr(f, 'detail')),
  };
}

/** The answer of `manager_settings_get` and `manager_settings_set`. */
export function parseManagerSettings(v: unknown): ManagerSettings {
  const f = record(v, 'manager settings');
  return {
    ...opt('model', optStr(f, 'model')),
    ...opt('voice', optStr(f, 'voice')),
    daily_tokens: uint(f, 'daily_tokens', U64),
    daily_voice_minutes: uint(f, 'daily_voice_minutes', U32),
    ...opt('quiet_from', optStr(f, 'quiet_from')),
    ...opt('quiet_to', optStr(f, 'quiet_to')),
    ...opt('time_zone', optStr(f, 'time_zone')),
  };
}

// deck-proto's rule (check_provider): lowercase letters, digits and -, not first, at most 64.
const PROVIDER_ID = /^[a-z0-9][a-z0-9-]{0,63}$/;

function isProviderId(s: string): s is ProviderId {
  return PROVIDER_ID.test(s);
}

/** The only way to make a ProviderId. */
export function parseProviderId(v: unknown, at = 'provider id'): ProviderId {
  if (typeof v !== 'string' || !isProviderId(v)) fail(at, 'a provider id (lowercase letters, digits and -)', v);
  return v;
}

const loginPhase = oneOf(LOGIN_PHASES);

function parseLoginProvider(v: unknown, at: string): LoginProvider {
  const f = record(v, at);
  return {
    id: parseProviderId(get(f, 'id'), where(f, 'id')),
    name: str(f, 'name'),
    available: bool(f, 'available'),
    authenticated: bool(f, 'authenticated'),
    ...opt('account', optStr(f, 'account')),
  };
}

/** The answer of `manager_login_providers`. */
export function parseLoginProviders(v: unknown): LoginProvider[] {
  return listOf(v, 'login providers', parseLoginProvider);
}

/** A `manager_login` event: how a sign-in goes. */
export function parseLoginState(v: unknown, at = 'login'): LoginState {
  const f = record(v, at);
  return {
    provider: parseProviderId(get(f, 'provider'), where(f, 'provider')),
    phase: loginPhase(f, 'phase'),
    ...opt('url', optStr(f, 'url')),
    ...opt('launch_url', optStr(f, 'launch_url')),
    ...opt('instructions', optStr(f, 'instructions')),
    ...opt('prompt', optStr(f, 'prompt')),
    ...opt('error', optStr(f, 'error')),
  };
}

/** The answer of `telegram_status`, and a `telegram_status` event. */
export function parseTelegramStatus(v: unknown, at = 'telegram status'): TelegramStatus {
  const f = record(v, at);
  return {
    state: telegramState(f, 'state'),
    ...opt('bot', optStr(f, 'bot')),
    ...opt('paired_name', optStr(f, 'paired_name')),
    ...opt('muted_until', optInt(f, 'muted_until')),
    ...opt('detail', optStr(f, 'detail')),
  };
}

/** The answer of `telegram_pair_code`: six digits. */
export function parsePairCode(v: unknown): PairCode {
  const f = record(v, 'pair code');
  const code = str(f, 'code');
  if (!/^[0-9]{6}$/.test(code)) fail(where(f, 'code'), 'six digits', code);
  return { code, expires: int(f, 'expires') };
}

/** The answer of `voice_start`. */
export function parseVoiceCall(v: unknown): VoiceCall {
  const f = record(v, 'voice call');
  const id = get(f, 'call_id');
  if (typeof id !== 'string' || !isCallId(id)) fail(where(f, 'call_id'), 'a call id (1 to 200 letters, digits and _-.:)', id);
  const sdp = str(f, 'sdp');
  if (!sdp.startsWith('v=0')) fail(where(f, 'sdp'), 'an SDP answer', sdp);
  return { call_id: id, sdp };
}

/** A `voice_caption` event. */
export function parseVoiceCaption(v: unknown, at = 'voice caption'): VoiceCaption {
  const f = record(v, at);
  return { role: role(f, 'role'), text: str(f, 'text'), final: bool(f, 'final') };
}

const PANE_CALL_ID = /^c[0-9a-f]{16}$/;
const paneVoicePhase = oneOf(PANE_VOICE_PHASES);
const paneVoiceRole = oneOf(PANE_VOICE_ROLES);
/** The longest SDP answer deckd passes on (it refuses larger ones). */
const MAX_PANE_SDP = 32 * 1024;

function isPaneCallId(s: string): s is PaneCallId {
  return PANE_CALL_ID.test(s);
}

function paneCallId(f: Fields, key: string): PaneCallId {
  const v = get(f, key);
  if (typeof v !== 'string' || !isPaneCallId(v)) fail(where(f, key), 'a pane call id (c and 16 hex digits)', v);
  return v;
}

/** The answer of `pane_voice_start`: the SDP answer of the agent's call, printable ASCII that starts with v=0. */
export function parsePaneVoiceCall(v: unknown): PaneVoiceCall {
  const f = record(v, 'pane voice call');
  const call = paneCallId(f, 'call');
  const sdp = str(f, 'sdp_answer');
  if (!sdp.startsWith('v=0') || sdp.length > MAX_PANE_SDP || !/^[\x20-\x7e\r\n]*$/.test(sdp)) {
    fail(where(f, 'sdp_answer'), 'an SDP answer', sdp);
  }
  return { call, sdp_answer: sdp };
}

function parsePaneVoiceTranscript(v: unknown, at: string): PaneVoiceTranscript {
  const f = record(v, at);
  return { role: paneVoiceRole(f, 'role'), text: str(f, 'text'), final: bool(f, 'final') };
}

/** A `pane_voice` event: a pane call's phase, transcript or end. */
export function parsePaneVoiceUpdate(v: unknown, at = 'pane voice'): PaneVoiceUpdate {
  const f = record(v, at);
  const phase = get(f, 'phase');
  const transcript = get(f, 'transcript');
  return {
    pane: parsePaneId(get(f, 'pane'), where(f, 'pane')),
    call: paneCallId(f, 'call'),
    ...opt('phase', phase == null ? undefined : paneVoicePhase(f, 'phase')),
    ...opt('transcript', transcript == null ? undefined : parsePaneVoiceTranscript(transcript, where(f, 'transcript'))),
    ended: orDefault(f, 'ended', bool, false),
    ...opt('error', optStr(f, 'error')),
  };
}

/** The `type` of one message on the voice call's `oai-events` data channel; OpenAI sends it, so it is untrusted. */
export function parseRealtimeType(text: unknown): string {
  if (typeof text !== 'string') fail('voice event', 'text', text);
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    fail('voice event', 'JSON', text);
  }
  return str(record(v, 'voice event'), 'type');
}

// ---- app core ----

/** The answer of `link_state` and the `deck://link` payload. */
export function parseLinkState(v: unknown): LinkState {
  const f = record(v, 'link');
  return {
    state: oneOf(LINK_STATES)(f, 'state'),
    ...opt('detail', optStr(f, 'detail')),
    ...opt('boot', optInt(f, 'boot')),
    ...opt('fix', get(f, 'fix') === undefined ? undefined : oneOf(LINK_FIXES)(f, 'fix')),
  };
}

/** The answer of `app_info`. */
export function parseAppInfo(v: unknown): AppInfo {
  const f = record(v, 'app info');
  return {
    version: str(f, 'version'),
    mode: oneOf(APP_MODES)(f, 'mode'),
    ...opt('host', optStr(f, 'host')),
    deck: str(f, 'deck'),
    home: str(f, 'home'),
    repo_folders: list(f, 'repo_folders', folderPath),
    mutagen_installed: bool(f, 'mutagen_installed'),
  };
}

/** The walls the window saved (in its own storage) at its last run. Entries that are not pane ids are left out. */
export function parseWallSave(v: unknown): WallSave {
  const f = record(v, 'walls');
  const pages = list(f, 'pages', (x, at) => (isInt(x) && x > 0 ? x : fail(at, 'a wall number', x)));
  const current = int(f, 'current');
  const of = new Map<PaneId, WallId>();
  const saved = record(get(f, 'of'), where(f, 'of'));
  for (const [id, wall] of Object.entries(saved.values)) {
    if ((isPaneId(id) || isLocalId(id)) && isInt(wall)) of.set(id, wall);
  }
  return { pages, current, of };
}

/** The laptop terminals the window saved (in its own storage) at its last run. */
export function parseLaptopTerms(v: unknown): LaptopTerm[] {
  return listOf(v, 'laptop terminals', (x, at) => {
    const f = record(x, at);
    const id = str(f, 'id');
    if (!isLocalId(id)) fail(where(f, 'id'), 'a laptop terminal id (L and 1 to 12 digits)', id);
    return { id, title: str(f, 'title'), cwd: str(f, 'cwd'), created: int(f, 'created') };
  });
}

/** The answer of `settings_get` and `settings_set`. */
export function parseSettings(v: unknown): Settings {
  const f = record(v, 'settings');
  return {
    mode: oneOf(APP_MODES)(f, 'mode'),
    host: nullStr(f, 'host'),
    ssh_config: nullStr(f, 'ssh_config'),
    deck: str(f, 'deck'),
  };
}

/** The answer of `host_test`. */
export function parseHostReport(v: unknown): HostReport {
  const f = record(v, 'host test');
  const pm = get(f, 'package_manager');
  return {
    ok: bool(f, 'ok'),
    ...opt('os', optStr(f, 'os')),
    ...opt('arch', optStr(f, 'arch')),
    ...opt('tmux_version', optStr(f, 'tmux_version')),
    ...opt('deck_version', optStr(f, 'deck_version')),
    ...opt('reason', optStr(f, 'reason')),
    root_exists: orDefault(f, 'root_exists', bool, false),
    // A test where ssh failed has an empty root.
    ...opt('root', optStr(f, 'root') || undefined),
    package_manager: pm === undefined || pm === null ? null : member(PACKAGE_MANAGERS, pm, where(f, 'package_manager')),
    service: orDefault(f, 'service', bool, false),
  };
}

/** The answer of a command that answers nothing, like `host_uninstall` or `manager_send`. */
export function parseNull(v: unknown, what: string): null {
  if (v !== null) fail(what, 'null', v);
  return null;
}

/** The answer of `host_install_deck`: the version the installed deck reports. */
export function parseInstalledVersion(v: unknown): string {
  if (typeof v !== 'string') fail('installed version', 'a string', v);
  return v;
}

/** The answer of `host_install_service`. */
export function parseServiceInstall(v: unknown): ServiceInstall {
  const f = record(v, 'service');
  return { linger: str(f, 'linger') };
}

// The app core's rule (crates/app/src/host.rs): letters, digits and . _ -, not
// first . or -, ending in .tar.gz, at most 200 characters. Never a path.
const BACKUP_NAME = /^[A-Za-z0-9_][A-Za-z0-9._-]*\.tar\.gz$/;

function backupName(f: Fields, key: string): string {
  const v = str(f, key);
  if (v.length > 200 || !BACKUP_NAME.test(v)) fail(where(f, key), 'a backup file name', v);
  return v;
}

/** The answer of `host_backup`. */
export function parseBackupFile(v: unknown): SavedBackup {
  const f = record(v, 'backup');
  return { file: backupName(f, 'file'), bytes: uint(f, 'bytes', Number.MAX_SAFE_INTEGER) };
}

function parseBackupEntry(v: unknown, at: string): BackupEntry {
  const f = record(v, at);
  return { name: backupName(f, 'name'), bytes: uint(f, 'bytes', Number.MAX_SAFE_INTEGER), modified: int(f, 'modified') };
}

/** The answer of `host_backups`, newest first. */
export function parseBackupList(v: unknown): BackupEntry[] {
  return listOf(v, 'backups', parseBackupEntry);
}

/** The answer of `host_restore`: the line deck printed. Untrusted. */
export function parseRestored(v: unknown): string {
  if (typeof v !== 'string') fail('restore', 'a string', v);
  return v;
}

function parseSecretFinding(v: unknown, at: string): SecretFinding {
  const f = record(v, at);
  return { path: str(f, 'path'), line: uint(f, 'line', U32), rule: str(f, 'rule') };
}

/** The answer of `project_preflight`. */
export function parsePreflight(v: unknown): Preflight {
  const f = record(v, 'preflight');
  const existing = get(f, 'existing');
  const base = {
    repo: str(f, 'repo'),
    name: str(f, 'name'),
    git: bool(f, 'git'),
    default_branch: nullStr(f, 'default_branch'),
    head_commit: nullStr(f, 'head_commit'),
    existing: existing === undefined || existing === null ? null : parseProjectInfo(existing, where(f, 'existing')),
  };
  const mode = oneOf(APP_MODES)(f, 'mode');
  if (mode === 'local') return { ...base, mode };
  const home = record(get(f, 'stays_home'), where(f, 'stays_home'));
  return {
    ...base,
    mode,
    files: uint(f, 'files', Number.MAX_SAFE_INTEGER),
    bytes: uint(f, 'bytes', Number.MAX_SAFE_INTEGER),
    ecosystems: strs(f, 'ecosystems'),
    stays_home: {
      secrets: strs(home, 'secrets'),
      dependencies: strs(home, 'dependencies'),
      count: uint(home, 'count', Number.MAX_SAFE_INTEGER),
    },
    secrets_found: orDefault(f, 'secrets_found', (g, key) => list(g, key, parseSecretFinding), []),
    laptop_code: strs(f, 'laptop_code'),
  };
}

/** The Tauri event `project_progress`. */
export function parseProjectProgress(v: unknown): ProjectProgress {
  const f = record(v, 'project progress');
  return {
    project: parseProjectId(get(f, 'project'), where(f, 'project')),
    sent: uint(f, 'sent', Number.MAX_SAFE_INTEGER),
  };
}

/** The Tauri event `workspace_stage`. */
export function parseStageEvent(v: unknown): StageEvent {
  const f = record(v, 'workspace stage');
  const ws = get(f, 'workspace');
  return {
    project: parseProjectId(get(f, 'project'), where(f, 'project')),
    workspace: ws === undefined || ws === null ? null : parseWorkspaceId(ws, where(f, 'workspace')),
    stage: oneOf(WORKSPACE_STAGES)(f, 'stage'),
    detail: orDefault(f, 'detail', str, ''),
  };
}

/** The Tauri event `sync`. */
export function parseSyncEvent(v: unknown): SyncEvent {
  const f = record(v, 'sync');
  return {
    workspace: parseWorkspaceId(get(f, 'workspace'), where(f, 'workspace')),
    report: parseSyncReport(get(f, 'report'), where(f, 'report')),
    old_sessions: uint(f, 'old_sessions', U32),
    laptop_folder: nullStr(f, 'laptop_folder'),
  };
}

/** The Tauri event `sync_alert`. */
export function parseSyncAlert(v: unknown): SyncAlert {
  const f = record(v, 'sync alert');
  return {
    workspace: parseWorkspaceId(get(f, 'workspace'), where(f, 'workspace')),
    paths: strs(f, 'paths'),
  };
}

function parseSyncStatus(v: unknown, at: string): SyncStatus {
  const f = record(v, at);
  return {
    workspace: parseWorkspaceId(get(f, 'workspace'), where(f, 'workspace')),
    report: parseSyncReport(get(f, 'report'), where(f, 'report')),
    old_sessions: uint(f, 'old_sessions', U32),
    laptop_folder: nullStr(f, 'laptop_folder'),
  };
}

/** The answer of `sync_status`. */
export function parseSyncStatusList(v: unknown): SyncStatus[] {
  return listOf(v, 'sync status', parseSyncStatus);
}

/** The answer of `workspace_remove`. */
export function parseWorkspaceRemoval(v: unknown): WorkspaceRemoval {
  const f = record(v, 'workspace removal');
  return { removed: bool(f, 'removed'), kept_reason: nullStr(f, 'kept_reason') };
}

function parseRepo(v: unknown, at: string): RepoInfo {
  const f = record(v, at);
  return {
    path: str(f, 'path'),
    name: str(f, 'name'),
    branch: nullStr(f, 'branch'),
    origin: nullStr(f, 'origin'),
    modified: int(f, 'modified'),
    git: bool(f, 'git'),
  };
}

function folderPath(v: unknown, at: string): string {
  if (typeof v !== 'string' || !v.startsWith('/')) fail(at, 'an absolute folder path', v);
  return v;
}

/** The native folder picker returns null if the user cancelled. */
export function parseRepoFolders(v: unknown): string[] | null {
  return v === null ? null : listOf(v, 'repo folders', folderPath);
}

/** The answer of `repos_scan`. */
export function parseRepoScan(v: unknown): RepoScan {
  const f = record(v, 'repo scan');
  return { repos: list(f, 'repos', parseRepo), unavailable: list(f, 'unavailable', folderPath) };
}

function parseWorktreeAt(v: unknown, at: string): WorktreeInfo {
  const f = record(v, at);
  return {
    path: str(f, 'path'),
    branch: nullStr(f, 'branch'),
    head: str(f, 'head'),
    locked: bool(f, 'locked'),
  };
}

/** The answer of `repo_status`. */
export function parseRepoStatus(v: unknown): RepoStatus {
  const f = record(v, 'repo status');
  return {
    kind: oneOf(FOLDER_KINDS)(f, 'kind'),
    branch: nullStr(f, 'branch'),
    changed: int(f, 'changed'),
    untracked: int(f, 'untracked'),
    worktrees: list(f, 'worktrees', parseWorktreeAt),
  };
}

/** One message on a terminal's channel. */
export function parseTermMessage(v: unknown): TermMessage {
  const f = record(v, 'terminal message');
  const type = oneOf(TERM_MESSAGE_TYPES)(f, 'type');
  switch (type) {
    case 'data':
      return { type, b64: str(f, 'b64') };
    case 'exit':
      return { type, code: optInt(f, 'code') ?? null };
    default: {
      const _exhaustive: never = type;
      return _exhaustive;
    }
  }
}
