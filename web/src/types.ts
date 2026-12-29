// Wire types from deck-proto (crates/proto) and the app core commands, in their JSON form.
// src/wire.ts turns `unknown` JSON into these types; the rest of the window trusts them.

/** The value lists the parsers check against; each union type below comes from its list. */
export const LAMP_VALUES = ['working', 'needs_you', 'your_turn', 'idle', 'limit', 'error', 'ended', 'running'] as const;
export const PANE_KINDS = ['agent', 'shell'] as const;
export const PERMISSION_LEVELS = ['normal', 'auto', 'skip'] as const;
export const NOTICE_LEVELS = ['info', 'warning', 'error'] as const;
export const LINK_STATES = ['connecting', 'up', 'down'] as const;
/** A fix the window can offer while the link is down. */
export const LINK_FIXES = ['install_deck'] as const;
export const APP_MODES = ['local', 'remote'] as const;
export const TASK_STATUSES = ['backlog', 'ready', 'running', 'blocked', 'review', 'done', 'cancelled'] as const;
export const PRIORITIES = ['high', 'normal', 'low'] as const;
export const ACTORS = ['you', 'manager', 'telegram', 'cli', 'agent', 'deck'] as const;
export const STEP_MODES = ['interactive', 'headless'] as const;
export const GATES = ['auto', 'manual'] as const;
export const STEP_STATUSES = ['pending', 'waiting', 'running', 'done', 'failed', 'interrupted', 'skipped'] as const;
export const WEEKDAYS = ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'] as const;
export const RUN_OUTCOMES = ['started', 'finished', 'skipped', 'missed', 'failed', 'stopped'] as const;
export const PROJECT_STAGES = ['added', 'checking', 'seeding', 'ready', 'error'] as const;
export const SYNC_BADGES = ['synced', 'syncing', 'offline', 'conflicts', 'paused', 'halted', 'other_host', 'error'] as const;
export const WORKSPACE_STAGES = ['laptop', 'workdir', 'sync', 'ready', 'error'] as const;
export const TOOL_KINDS = ['harness', 'runtime', 'system'] as const;
export const INSTALL_KINDS = ['script', 'sudo', 'manual'] as const;
export const SWEEP_KINDS = ['workdir', 'idle_workdir', 'seed', 'temp', 'task_files', 'log'] as const;
export const PACKAGE_MANAGERS = ['apt', 'dnf', 'yum', 'apk'] as const;
/** The fixed commands `host_terminal` runs; `system_basics` installs tmux and curl with sudo. */
export const HOST_PRESETS = ['system_basics'] as const;
export const CHANNELS = ['dock', 'telegram', 'voice'] as const;
export const ROLES = ['you', 'manager', 'tool', 'deck'] as const;
export const PENDING_STATES = ['waiting', 'approved', 'rejected', 'expired', 'failed', 'done'] as const;
export const MANAGER_PHASES = ['idle', 'thinking', 'working', 'connecting', 'listening', 'speaking', 'error'] as const;
/** The phase of a call with an agent in a pane, as its harness reports it (SPEC 13.8). */
export const PANE_VOICE_PHASES = ['connecting', 'listening', 'working', 'speaking', 'muted', 'error'] as const;
export const PANE_VOICE_ROLES = ['you', 'agent'] as const;
export const SECRET_NAMES = ['telegram_token'] as const;
export const LOGIN_PHASES = ['starting', 'open', 'input', 'done', 'failed'] as const;
export const TELEGRAM_STATES = ['off', 'unpaired', 'paired', 'error'] as const;
/** Why a usage read has no windows when that is no failure. */
export const USAGE_STATES = ['not_installed', 'signed_out'] as const;

export type Lamp = (typeof LAMP_VALUES)[number];
export type PaneKind = (typeof PANE_KINDS)[number];
export type PermissionLevel = (typeof PERMISSION_LEVELS)[number];
export type NoticeLevel = (typeof NOTICE_LEVELS)[number];
export type LinkStateName = (typeof LINK_STATES)[number];
export type LinkFix = (typeof LINK_FIXES)[number];
export type AppMode = (typeof APP_MODES)[number];
export type TaskStatus = (typeof TASK_STATUSES)[number];
export type Priority = (typeof PRIORITIES)[number];
export type Actor = (typeof ACTORS)[number];
export type StepMode = (typeof STEP_MODES)[number];
export type Gate = (typeof GATES)[number];
export type StepStatus = (typeof STEP_STATUSES)[number];
export type Weekday = (typeof WEEKDAYS)[number];
export type RunOutcome = (typeof RUN_OUTCOMES)[number];
export type ProjectStage = (typeof PROJECT_STAGES)[number];
export type SyncBadge = (typeof SYNC_BADGES)[number];
export type WorkspaceStage = (typeof WORKSPACE_STAGES)[number];
export type ToolKind = (typeof TOOL_KINDS)[number];
export type InstallKind = (typeof INSTALL_KINDS)[number];
export type SweepKind = (typeof SWEEP_KINDS)[number];
export type PackageManager = (typeof PACKAGE_MANAGERS)[number];
export type HostPreset = (typeof HOST_PRESETS)[number];
export type Channel = (typeof CHANNELS)[number];
export type Role = (typeof ROLES)[number];
export type PendingState = (typeof PENDING_STATES)[number];
export type ManagerPhase = (typeof MANAGER_PHASES)[number];
export type PaneVoicePhase = (typeof PANE_VOICE_PHASES)[number];
export type PaneVoiceRole = (typeof PANE_VOICE_ROLES)[number];
export type SecretName = (typeof SECRET_NAMES)[number];
export type LoginPhase = (typeof LOGIN_PHASES)[number];
export type TelegramState = (typeof TELEGRAM_STATES)[number];
export type UsageState = (typeof USAGE_STATES)[number];

/** A pane id: `p` and 1 to 12 digits, no leading zero. Made only by `parsePaneId` in wire.ts. */
export type PaneId = string & { readonly __brand: 'PaneId' };

/** The id of an open terminal attach in the app core. Made only by `parseTermId` in wire.ts. */
export type TermId = number & { readonly __brand: 'TermId' };

/** A task id: `T-` and 1 to 12 digits, no leading zero. Made only by `parseTaskId` in wire.ts. */
export type TaskId = string & { readonly __brand: 'TaskId' };

/** A schedule id: `S-` and 1 to 12 digits, no leading zero. Made only by `parseScheduleId` in wire.ts. */
export type ScheduleId = string & { readonly __brand: 'ScheduleId' };

/** A project id: `pr-` and 1 to 12 digits, no leading zero. Made only by `parseProjectId` in wire.ts. */
export type ProjectId = string & { readonly __brand: 'ProjectId' };

/** A workspace id: `ws-` and 1 to 12 digits, no leading zero. Made only by `parseWorkspaceId` in wire.ts. */
export type WorkspaceId = string & { readonly __brand: 'WorkspaceId' };

/** A pending action id: 16 lowercase hex characters. Made only by `parsePendingId` in wire.ts. */
export type PendingId = string & { readonly __brand: 'PendingId' };

/** A voice call id from deckd: 1 to 200 ASCII letters, digits and `_-.:`. Made only by `parseVoiceCall` in wire.ts. */
export type CallId = string & { readonly __brand: 'CallId' };

/** A pane call id from deckd: `c` and 16 lowercase hex characters. Made only by wire.ts. */
export type PaneCallId = string & { readonly __brand: 'PaneCallId' };

/** An event's place: deckd's boot id and a counter. */
export type Seq = [number, number];

export interface PaneInfo {
  id: PaneId;
  kind: PaneKind;
  title: string;
  cwd: string;
  harness?: string;
  model?: string;
  workspace?: string;
  lamp: Lamp;
  unseen: boolean;
  summary?: string;
  session?: string;
  exit?: number;
  /** The task this pane works for, when it is linked to one. */
  task?: TaskId;
  /** Unix seconds. */
  created: number;
  /** The pane's program linked its voice extension: the window may keep an offer ready for it (SPEC 13.8). */
  voice: boolean;
}

/** A laptop terminal the window keeps between runs: at the next start it opens a new shell in its place (SPEC 8.3). */
export interface LaptopTerm {
  id: PaneId;
  title: string;
  cwd: string;
  /** Unix seconds. */
  created: number;
}

export interface Snapshot {
  boot: number;
  seq: Seq;
  panes: PaneInfo[];
}

/** What a step runs: one harness run in the task's workspace (SPEC 15.2). */
export interface StepSpec {
  name: string;
  harness: string;
  model?: string;
  effort?: string;
  /** Missing: the host's default for the harness. */
  permission?: PermissionLevel;
  mode: StepMode;
  readonly: boolean;
  gate: Gate;
  /** The prompt template: `{{task.title}}`, `{{task.spec}}`, `{{prev.result}}`, `{{changes}}`, `{{workdir}}`. */
  prompt: string;
  max_minutes?: number;
}

/** What happened to a step. Set by deckd only. */
export interface StepState {
  status: StepStatus;
  pane?: PaneId;
  exit?: number;
  /** The final text of a headless run. Untrusted: clean it before showing it. */
  result?: string;
  started?: number;
  ended?: number;
}

/** A step on the wire: its spec fields, flattened, plus its state. */
export interface Step extends StepSpec {
  state: StepState;
}

export interface TaskWorkspace {
  folder: string;
  laptop_folder?: string;
  branch?: string;
}

export interface TaskInfo {
  id: TaskId;
  title: string;
  /** Markdown (SPEC 14.3). */
  spec: string;
  status: TaskStatus;
  priority: Priority;
  labels: string[];
  /** The repo folder on the laptop. */
  repo?: string;
  workspace?: TaskWorkspace;
  /** Paths or globs the task should touch. Empty: the whole repo. */
  scope: string[];
  steps: Step[];
  /** Why the task is Blocked. */
  blocked?: string;
  created_by: Actor;
  created: number;
  updated: number;
  started?: number;
  done?: number;
  /** Place in the queue, from 0. */
  queued?: number;
}

export interface TaskDraft {
  title: string;
  spec: string;
  priority: Priority;
  labels: string[];
  repo?: string;
  workspace?: TaskWorkspace;
  scope: string[];
  steps: StepSpec[];
  /** Backlog or Ready. */
  status: TaskStatus;
}

/** A change to a task: missing fields stay; `repo` and `workspace` set to null clear them. */
export interface TaskPatch {
  title?: string;
  spec?: string;
  priority?: Priority;
  labels?: string[];
  repo?: string | null;
  workspace?: TaskWorkspace | null;
  scope?: string[];
  steps?: StepSpec[];
}

/** One line of a task's history (SPEC 14.7). */
export interface HistoryEntry {
  at: number;
  who: Actor;
  /** Untrusted. */
  text: string;
}

/** When a schedule runs (SPEC 15.6, 15.7). On the wire its fields sit flat next to the schedule's. */
export type ScheduleKind =
  | { kind: 'once'; at: number }
  | { kind: 'repeat'; days: Weekday[]; time: string; time_zone: string }
  | {
      kind: 'before_reset';
      harness: string;
      window: string;
      hours_before: number;
      min_percent: number;
      reserve_percent: number;
      when_unknown_run: boolean;
    };

export const SCHEDULE_KINDS = ['once', 'repeat', 'before_reset'] as const satisfies readonly ScheduleKind['kind'][];

export type ScheduleDraft = ScheduleKind & {
  task: TaskId;
  grace_minutes?: number;
  retry_after_reset: boolean;
};

export interface ScheduleRun {
  planned_at: number;
  started_at?: number;
  outcome: RunOutcome;
  /** Untrusted. */
  reason?: string;
}

export type ScheduleInfo = ScheduleKind & {
  id: ScheduleId;
  task: TaskId;
  grace_minutes: number;
  retry_after_reset: boolean;
  paused: boolean;
  /** The next planned start, Unix seconds. */
  next_run?: number;
  last?: ScheduleRun;
  created: number;
};

/** One quota window of a harness (SPEC 11.7). */
export interface UsageWindowInfo {
  name: string;
  /** Whose window it is when the harness has several accounts: `anthropic · you@example.com`. Untrusted. */
  account?: string;
  remaining_percent?: number;
  resets_at?: number;
}

export interface UsageReport {
  harness: string;
  read_at: number;
  windows: UsageWindowInfo[];
  /** Signed-in accounts that gave no numbers, named like `UsageWindowInfo.account`. Untrusted. */
  accounts_without_usage?: string[];
  /** Why the last read has no windows: a failure, or the words for `state`. Untrusted. */
  error?: string;
  /** Set when `error` is a plain state, not a failure. */
  state?: UsageState;
}

/** What the host knows about itself (`host_info`). */
export interface HostInfo {
  version: string;
  /** `Linux`, `Darwin`. */
  os: string;
  arch: string;
  /** True when deckd runs on another machine than the window. */
  remote: boolean;
  /** The one folder that holds everything the deck put on the host. */
  root: string;
  /** Where seeds and workdirs live on the host (inside `root`). */
  work_root: string;
  /** The login folder of the user deckd runs as; empty when deckd does not say. */
  home: string;
}

/** How the deck installs a missing tool. */
export interface InstallHow {
  kind: InstallKind;
  /** The commands, for you to read before they run. */
  shown: string;
}

/** One tool on the host (`host_tools`). */
export interface ToolInfo {
  /** `tmux`, `omp`, `node`, `pnpm`… */
  id: string;
  name: string;
  kind: ToolKind;
  found: boolean;
  version?: string;
  path?: string;
  /** The deck cannot work without it. */
  required: boolean;
  /** Why it is listed: `deck`, `harness`, or the projects that need it. Empty: optional. */
  needed_by: string[];
  install?: InstallHow;
}

/** Something under the root that can go (`sweep_list`). */
export interface SweepItem {
  /** Relative to the root, for example `work/ws-7`. */
  path: string;
  kind: SweepKind;
  bytes: number;
  /** Last change, Unix seconds. */
  modified: number;
  /** Why it is listed. Untrusted. */
  reason: string;
}

/** A repo the deck has taken in (SPEC 10.2). */
export interface ProjectInfo {
  id: ProjectId;
  name: string;
  /** The repo folder on the laptop. */
  repo: string;
  default_branch: string;
  stage: ProjectStage;
  /** Why the last stage failed. Untrusted. */
  error?: string;
  seed_commit?: string;
  seed_folder?: string;
  ecosystems: string[];
  created: number;
  updated: number;
}

/** The sync state of a workspace as one badge (SPEC 9.8). */
export interface SyncReport {
  badge: SyncBadge;
  /** Files waiting to move, when known. */
  pending: number;
  /** Conflict paths, relative to the workspace root. */
  conflicts: string[];
  /** Untrusted. */
  message?: string;
  /** When the laptop read it, Unix seconds. */
  at: number;
}

export interface WorkspaceInfo {
  id: WorkspaceId;
  project: ProjectId;
  laptop_folder: string;
  /** The workdir on the host. In local mode it is the laptop folder. */
  host_folder: string;
  branch?: string;
  task?: TaskId;
  /** deckd's copy of the last report; none in local mode. */
  sync?: SyncReport;
  created: number;
}

/** One line of a manager conversation (SPEC 16). */
export interface ManagerMessage {
  /** Grows by one for each message of the channel. */
  id: number;
  channel: Channel;
  role: Role;
  /** Untrusted: the model wrote it, or a tool result. */
  text: string;
  /** Unix seconds. */
  at: number;
  /** For a tool line: the tool's name. */
  tool?: string;
  /** A pending action this message asks you to approve. */
  pending?: PendingId;
}

/** An action the manager wants to take; it waits for your approval (SPEC 16.2). */
export interface PendingAction {
  id: PendingId;
  channel: Channel;
  /** Plain words, like "Mark T-42 Done". Untrusted. */
  summary: string;
  tool: string;
  /** The exact arguments, as JSON text. Untrusted. */
  args: string;
  created: number;
  expires: number;
  state: PendingState;
  /** The result or error once it ran. Untrusted. */
  outcome?: string;
}

export interface ManagerStatus {
  phase: ManagerPhase;
  channel: Channel;
  /** Untrusted. */
  detail?: string;
}

/**
 * The manager's settings. The manager runs on omp on the host and signs in
 * with your subscription through omp's own login, so there is no key here.
 */
export interface ManagerSettings {
  /** An omp model selector (`opus`, `gpt-5.2`); missing uses omp's default model. */
  model?: string;
  /** The live voice; missing uses omp's. */
  voice?: string;
  /** Tokens the text chat may spend each day; 0 means no limit. */
  daily_tokens: number;
  /** Minutes of voice each day; 0 turns voice off. */
  daily_voice_minutes: number;
  /** Quiet hours, `HH:MM`: both or neither. */
  quiet_from?: string;
  quiet_to?: string;
  time_zone?: string;
}

/** A sign-in id of deckd's, like `chatgpt`. Made only by `parseProviderId` in wire.ts. */
export type ProviderId = string & { readonly __brand: 'ProviderId' };

/** The manager's sign-in, from `manager_login_providers`. */
export interface LoginProvider {
  id: ProviderId;
  /** Its name. Untrusted. */
  name: string;
  available: boolean;
  authenticated: boolean;
  /** Who is signed in: an email or the plan. Untrusted. */
  account?: string;
}

/** Progress of a sign-in, from `manager_login` events. Every text in it is untrusted. */
export interface LoginState {
  provider: ProviderId;
  phase: LoginPhase;
  /** The page to open in your browser, on any machine. */
  url?: string;
  /** A short loopback link to the same page, on the host. */
  launch_url?: string;
  /** What to do there, such as a device code to enter. */
  instructions?: string;
  /** For `input`: what the sign-in asks for. */
  prompt?: string;
  error?: string;
}

export interface TelegramStatus {
  state: TelegramState;
  /** The bot's @username, once known. */
  bot?: string;
  /** The paired user's display name. Untrusted. */
  paired_name?: string;
  /** Muted until, Unix seconds. */
  muted_until?: number;
  /** Untrusted. */
  detail?: string;
}

/** A one-time pairing code: send `/pair <code>` to the bot. */
export interface PairCode {
  code: string;
  expires: number;
}

/** The window's focus and last input, for the notification policy (SPEC 18). */
export interface Presence {
  focused: boolean;
  /** Unix seconds. */
  last_input: number;
}

/** The answer of `voice_start`: the SDP answer for the webview's peer. */
export interface VoiceCall {
  call_id: CallId;
  sdp: string;
}

/** What a voice call heard or says right now, from a `voice_caption` event. Later captions of the same role replace it until `final`. */
export interface VoiceCaption {
  role: Role;
  /** Untrusted. */
  text: string;
  final: boolean;
}

/** The answer of `pane_voice_start`: the SDP answer of the agent's live call. */
export interface PaneVoiceCall {
  call: PaneCallId;
  sdp_answer: string;
}

/** One turn's text so far; later ones of the same role replace it until `final`. */
export interface PaneVoiceTranscript {
  role: PaneVoiceRole;
  /** Untrusted. */
  text: string;
  final: boolean;
}

/** A `pane_voice_request` event: a pane asks for a call (`/live`), or no more. */
export interface PaneVoiceAsk {
  pane: PaneId;
  asking: boolean;
  /** The call starts only with a click: a shell pane, or a pane or link made in the last seconds. */
  click: boolean;
  /** The asking program's file, as deckd read it. Untrusted. */
  program?: string;
}

/** A sign-in page a program in a pane opened: https on a page in `SIGN_IN_SITES`. Made only by wire.ts; the app core checks it again. */
export type SignInLink = string & { readonly __brand: 'SignInLink' };

/** The sign-in pages the deck opens, and what you sign in to there. */
export const SIGN_IN_SITES = {
  'https://claude.ai/oauth/authorize': 'Claude',
  'https://auth.openai.com/oauth/authorize': 'ChatGPT',
} as const;

/** A `pane_sign_in` event: a program in the pane on the VPS opened a sign-in page (SPEC 11.6). */
export interface PaneSignIn {
  pane: PaneId;
  link: SignInLink;
  /** What you sign in to. */
  site: string;
}

/** A `pane_voice` event: a pane call's phase, a transcript, or its end. */
export interface PaneVoiceUpdate {
  pane: PaneId;
  call: PaneCallId;
  phase?: PaneVoicePhase;
  transcript?: PaneVoiceTranscript;
  ended: boolean;
  /** Why the call ended. Untrusted. */
  error?: string;
}

export type DeckEvent =
  | { event: 'pane_opened'; payload: PaneInfo }
  | { event: 'pane_updated'; payload: PaneInfo }
  | { event: 'pane_removed'; payload: { pane: PaneId } }
  | { event: 'notice'; payload: { level: NoticeLevel; text: string } }
  | { event: 'task_updated'; payload: TaskInfo }
  | { event: 'task_removed'; payload: { task: TaskId } }
  | { event: 'queue_changed'; payload: { order: TaskId[] } }
  | { event: 'schedule_updated'; payload: ScheduleInfo }
  | { event: 'schedule_removed'; payload: { schedule: ScheduleId } }
  | { event: 'usage_updated'; payload: UsageReport }
  | { event: 'project_updated'; payload: ProjectInfo }
  | { event: 'project_removed'; payload: { project: ProjectId } }
  | { event: 'workspace_updated'; payload: WorkspaceInfo }
  | { event: 'workspace_removed'; payload: { workspace: WorkspaceId } }
  | { event: 'manager_message'; payload: ManagerMessage }
  | { event: 'pending_updated'; payload: PendingAction }
  | { event: 'manager_status'; payload: ManagerStatus }
  | { event: 'telegram_status'; payload: TelegramStatus }
  | { event: 'voice_caption'; payload: VoiceCaption }
  | { event: 'manager_login'; payload: LoginState }
  | { event: 'pane_voice'; payload: PaneVoiceUpdate }
  | { event: 'pane_voice_request'; payload: PaneVoiceAsk }
  | { event: 'pane_sign_in'; payload: PaneSignIn };

export const EVENT_KINDS = [
  'pane_opened',
  'pane_updated',
  'pane_removed',
  'notice',
  'task_updated',
  'task_removed',
  'queue_changed',
  'schedule_updated',
  'schedule_removed',
  'usage_updated',
  'project_updated',
  'project_removed',
  'workspace_updated',
  'workspace_removed',
  'manager_message',
  'pending_updated',
  'manager_status',
  'telegram_status',
  'voice_caption',
  'manager_login',
  'pane_voice',
  'pane_voice_request',
  'pane_sign_in',
] as const satisfies readonly DeckEvent['event'][];

export type EventFrame = DeckEvent & { seq: Seq };

export interface HarnessInfo {
  id: string;
  name: string;
  binary: string;
  installed: boolean;
  version?: string;
  install: string;
  default_permission: PermissionLevel;
  models: string[];
  /** Reasoning efforts, lowest first; empty when the harness has none. */
  efforts: string[];
  /** The argv that signs you in; empty when the harness has none. */
  login: string[];
}

export interface PaneOpen {
  kind: PaneKind;
  title: string;
  cwd: string;
  argv: string[];
  env: Record<string, string>;
  harness?: string;
  model?: string;
  workspace?: string;
  /** Link the new pane to this task. */
  task?: TaskId;
}

export interface AgentOpen {
  harness: string;
  title: string;
  cwd: string;
  model?: string;
  effort?: string;
  permission?: PermissionLevel;
  workspace?: string;
}

/** A deck-proto `Request` in its wire form. */
export type Request =
  | { cmd: 'ping' }
  | { cmd: 'snapshot' }
  | { cmd: 'harness_list' }
  | { cmd: 'pane_open'; args: PaneOpen }
  | { cmd: 'agent_open'; args: AgentOpen }
  | { cmd: 'pane_close'; args: { pane: PaneId } }
  | { cmd: 'pane_resume'; args: { pane: PaneId } }
  | { cmd: 'pane_seen'; args: { pane: PaneId } }
  | { cmd: 'pane_paste'; args: { pane: PaneId; text: string; enter: boolean } }
  | { cmd: 'pane_task'; args: { pane: PaneId; task: TaskId | null } }
  | { cmd: 'task_list' }
  | { cmd: 'task_get'; args: { task: TaskId } }
  | { cmd: 'task_create'; args: TaskDraft }
  | { cmd: 'task_update'; args: { task: TaskId; patch: TaskPatch } }
  | { cmd: 'task_move'; args: { task: TaskId; status: TaskStatus } }
  | { cmd: 'task_note'; args: { task: TaskId; text: string } }
  | { cmd: 'task_archive'; args: { task: TaskId } }
  | { cmd: 'task_history'; args: { task: TaskId } }
  | { cmd: 'task_start'; args: { task: TaskId } }
  | { cmd: 'task_stop'; args: { task: TaskId } }
  | { cmd: 'step_done'; args: { task: TaskId } }
  | { cmd: 'step_approve'; args: { task: TaskId } }
  | { cmd: 'queue_list' }
  | { cmd: 'queue_add'; args: { task: TaskId } }
  | { cmd: 'queue_remove'; args: { task: TaskId } }
  | { cmd: 'queue_move'; args: { task: TaskId; rank: number } }
  | { cmd: 'schedule_list' }
  | { cmd: 'schedule_create'; args: ScheduleDraft }
  | { cmd: 'schedule_pause'; args: { schedule: ScheduleId; paused: boolean } }
  | { cmd: 'schedule_skip_next'; args: { schedule: ScheduleId } }
  | { cmd: 'schedule_delete'; args: { schedule: ScheduleId } }
  | { cmd: 'usage_list' }
  | { cmd: 'usage_refresh'; args: { harness: string } }
  | { cmd: 'host_info' }
  | { cmd: 'project_list' }
  | { cmd: 'workspace_list' }
  | { cmd: 'host_tools' }
  | { cmd: 'tool_install'; args: { tool: string } }
  | { cmd: 'sweep_list' }
  | { cmd: 'sweep_delete'; args: { paths: string[] } }
  | { cmd: 'manager_send'; args: { text: string } }
  | { cmd: 'manager_history'; args: { channel: Channel } }
  | { cmd: 'pending_list' }
  | { cmd: 'pending_approve'; args: { id: PendingId } }
  | { cmd: 'pending_reject'; args: { id: PendingId } }
  | { cmd: 'manager_settings_get' }
  | { cmd: 'manager_settings_set'; args: ManagerSettings }
  | { cmd: 'secret_set'; args: { name: SecretName; value: string } }
  | { cmd: 'secret_clear'; args: { name: SecretName } }
  | { cmd: 'telegram_status' }
  | { cmd: 'telegram_pair_code' }
  | { cmd: 'telegram_unpair' }
  | { cmd: 'telegram_test' }
  | { cmd: 'presence'; args: Presence }
  | { cmd: 'voice_start'; args: { sdp: string } }
  | { cmd: 'voice_end'; args: { call_id: CallId } }
  | { cmd: 'voice_mute'; args: { call_id: CallId; muted: boolean } }
  | { cmd: 'manager_login_providers' }
  | { cmd: 'manager_login'; args: { provider: ProviderId } }
  | { cmd: 'manager_login_input'; args: { provider: ProviderId; value: string } }
  | { cmd: 'manager_login_cancel' }
  | { cmd: 'manager_logout'; args: { provider: ProviderId } }
  | { cmd: 'pane_voice_start'; args: { pane: PaneId; sdp_offer: string } }
  | { cmd: 'pane_voice_stop'; args: { pane: PaneId; call?: PaneCallId } };

export interface LinkState {
  state: LinkStateName;
  detail?: string;
  boot?: number;
  /** install_deck: deck on the host is missing or another build than this app. */
  fix?: LinkFix;
}

export interface AppInfo {
  version: string;
  mode: AppMode;
  /** The ssh host in remote mode. */
  host?: string;
  deck: string;
  home: string;
  /** User-selected paths, without probing their contents on startup. */
  repo_folders: string[];
  /** Whether VPS setup can find Mutagen on the login PATH. */
  mutagen_installed: boolean;
}

/** The settings as the file holds them (`settings_get`, `settings_set`). */
export interface Settings {
  mode: AppMode;
  host: string | null;
  ssh_config: string | null;
  /** The deck path on the host. */
  deck: string;
}

/** The answer of `host_test`. A missing `deck_version` means deck is not installed there. */
export interface HostReport {
  /** ssh reached the host. */
  ok: boolean;
  os?: string;
  arch?: string;
  tmux_version?: string;
  deck_version?: string;
  /** What is wrong, with its fix. Untrusted. */
  reason?: string;
  /** The deck's one folder exists on the host. */
  root_exists: boolean;
  /** The folder as the host test shows it, like `~/cyberspace`; missing when ssh failed. */
  root?: string;
  /** The package manager found on the host; null when there is none the deck knows. */
  package_manager: PackageManager | null;
  /** The deck's systemd user unit is enabled (Linux hosts). */
  service: boolean;
}

/** The answer of `host_install_service`. */
export interface ServiceInstall {
  /** The `sudo loginctl enable-linger …` line for you to run on the host. */
  linger: string;
}

/** The answer of `host_backup`: the new backup on this laptop. */
export interface SavedBackup {
  /** The file name in the backups folder, never a path. */
  file: string;
  bytes: number;
}

/** One backup on this laptop (`host_backups`). */
export interface BackupEntry {
  /** The file name in the backups folder, never a path. */
  name: string;
  bytes: number;
  /** Last change, Unix seconds. */
  modified: number;
}

export interface SecretFinding {
  path: string;
  line: number;
  rule: string;
}

/** The answer of `project_preflight`: what adding the repo means (SPEC 10.2, Checking). */
export type Preflight = {
  repo: string;
  name: string;
  /** False for a folder that is not a git repo: no branches, no worktrees. */
  git: boolean;
  /** The branch the seed is made from; null when there is none. */
  default_branch: string | null;
  /** Its tip; null when it has no commits yet, so the seed is empty. */
  head_commit: string | null;
  existing: ProjectInfo | null;
} & ({ mode: 'local' } | RemotePreflight);

interface RemotePreflight {
  mode: 'remote';
  /** What will sync or seed. */
  files: number;
  bytes: number;
  ecosystems: string[];
  /** Examples of what never leaves the laptop; `count` is all of them. */
  stays_home: { secrets: string[]; dependencies: string[]; count: number };
  /** Secret scan hits in files that would sync. */
  secrets_found: SecretFinding[];
  /** Files that can run code on the laptop. */
  laptop_code: string[];
}

/** Where `workspace_start` puts the laptop folder (SPEC 10.4, Place). */
export type Place =
  | { kind: 'current' }
  | { kind: 'new_worktree'; from: string; slug: string; bringChanges: boolean }
  | { kind: 'existing'; folder: string };

/** The Tauri event `project_progress`: how much of the seed went to the host. */
export interface ProjectProgress {
  project: ProjectId;
  /** Bytes sent so far. */
  sent: number;
}

/** The Tauri event `workspace_stage`: progress of `workspace_start`. */
export interface StageEvent {
  project: ProjectId;
  workspace: WorkspaceId | null;
  stage: WorkspaceStage;
  /** Untrusted. */
  detail: string;
}

/** The Tauri event `sync`: the laptop's view of one workspace's sync. */
export interface SyncEvent {
  workspace: WorkspaceId;
  report: SyncReport;
  /** Sessions of this workspace id made for another host or other folders; they never resume here. */
  old_sessions: number;
  /** The laptop folder from the laptop's own record (the folder Rebuild would make for a workspace the record lacks); null for none. */
  laptop_folder: string | null;
}

/** The Tauri event `sync_alert`: the host changed files that run code on the laptop. */
export interface SyncAlert {
  workspace: WorkspaceId;
  paths: string[];
}

/** One entry of `sync_status`. */
export interface SyncStatus {
  workspace: WorkspaceId;
  report: SyncReport;
  /** Sessions of this workspace id made for another host or other folders. */
  old_sessions: number;
  /** As in {@link SyncEvent}. */
  laptop_folder: string | null;
}

/** The answer of `workspace_remove`. */
export interface WorkspaceRemoval {
  removed: boolean;
  /** Why the laptop worktree was kept. Untrusted. */
  kept_reason: string | null;
}

/** Keep usable repos visible when another chosen folder cannot be read. */
export interface RepoScan {
  repos: RepoInfo[];
  unavailable: string[];
}

export interface RepoInfo {
  path: string;
  name: string;
  branch: string | null;
  origin: string | null;
  modified: number;
  /** False for a picked folder that is not a git repo. */
  git: boolean;
}

export interface WorktreeInfo {
  path: string;
  branch: string | null;
  head: string;
  locked: boolean;
}

/** What a project folder is: a repo, a repo whose branch has no commits yet, or not a repo. */
export const FOLDER_KINDS = ['git', 'no_commits', 'folder'] as const;
export type FolderKind = (typeof FOLDER_KINDS)[number];

export interface RepoStatus {
  kind: FolderKind;
  branch: string | null;
  changed: number;
  untracked: number;
  worktrees: WorktreeInfo[];
}

/** Messages on a terminal's channel. */
export type TermMessage = { type: 'data'; b64: string } | { type: 'exit'; code: number | null };

export const TERM_MESSAGE_TYPES = ['data', 'exit'] as const satisfies readonly TermMessage['type'][];
