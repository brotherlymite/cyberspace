// Deck state from deckd: a snapshot and the task lists, then event frames (SPEC 22).
// The pure helpers below drive the header chips, "Next waiting" and the views.

import { ManagerData } from './managerdata.ts';
import { isLocalPane } from './wire.ts';
import type {
  EventFrame,
  HostInfo,
  Lamp,
  LoginState,
  ManagerMessage,
  ManagerStatus,
  NoticeLevel,
  PaneId,
  PaneInfo,
  PaneSignIn,
  PaneVoiceAsk,
  PaneVoiceUpdate,
  PendingAction,
  ProjectId,
  ProjectInfo,
  ProjectStage,
  ScheduleId,
  ScheduleInfo,
  Seq,
  Snapshot,
  SyncBadge,
  SyncReport,
  SyncStatus,
  TaskId,
  TaskInfo,
  TaskStatus,
  TelegramStatus,
  UsageReport,
  VoiceCaption,
  WorkspaceId,
  WorkspaceInfo,
} from './types.ts';

/** Lamps (SPEC 11.3): the word to show and the order of "Next waiting". */
export const LAMPS: Record<Lamp, { word: string; urgency: number | null }> = {
  needs_you: { word: 'Needs you', urgency: 0 },
  limit: { word: 'Limit', urgency: 1 },
  error: { word: 'Error', urgency: 2 },
  your_turn: { word: 'Your turn', urgency: 3 },
  working: { word: 'Working', urgency: null },
  idle: { word: 'Idle', urgency: null },
  ended: { word: 'Ended', urgency: null },
  running: { word: 'Running', urgency: null },
};

/** The lamps that have a chip in the header, in the order shown. */
export const CHIP_LAMPS = ['needs_you', 'your_turn', 'error', 'limit'] as const;
export type ChipLamp = (typeof CHIP_LAMPS)[number];

function isChipLamp(lamp: Lamp): lamp is ChipLamp {
  return CHIP_LAMPS.some((c) => c === lamp);
}

export function urgency(lamp: Lamp): number | null {
  return LAMPS[lamp].urgency;
}

/** The word for a pane's state. Shells show running or exited with the code. */
export function lampWord(pane: PaneInfo): string {
  if (pane.kind === 'shell' && (pane.lamp === 'ended' || pane.lamp === 'error')) {
    return pane.exit === undefined ? 'Exited' : `Exited ${pane.exit}`;
  }
  return LAMPS[pane.lamp].word;
}

/** True when the pane's process is gone. tmux keeps its last screen until the pane closes. */
export function paneEnded(pane: PaneInfo): boolean {
  return pane.lamp === 'ended' || pane.exit !== undefined;
}

/** Panes that share a workspace id, or the same folder when they have none. */
export function workspaceKey(pane: PaneInfo): string {
  return pane.workspace ? `w:${pane.workspace}` : `d:${pane.cwd}`;
}

function byAge(a: PaneInfo, b: PaneInfo): number {
  return a.created - b.created || Number(a.id.slice(1)) - Number(b.id.slice(1));
}

export type ChipCounts = Record<ChipLamp, { total: number; unseen: number }>;

/** For each chip lamp: how many panes are in it and how many of those are unseen. */
export function chipCounts(panes: readonly PaneInfo[]): ChipCounts {
  const out: ChipCounts = {
    needs_you: { total: 0, unseen: 0 },
    your_turn: { total: 0, unseen: 0 },
    error: { total: 0, unseen: 0 },
    limit: { total: 0, unseen: 0 },
  };
  for (const p of panes) {
    if (!isChipLamp(p.lamp)) continue;
    const c = out[p.lamp];
    c.total += 1;
    if (p.unseen) c.unseen += 1;
  }
  return out;
}

/** Unseen panes that want you, most urgent first, then oldest first. */
export function waitingOrder(panes: readonly PaneInfo[], lamp: Lamp | null = null): PaneInfo[] {
  return panes
    .filter((p) => p.unseen && urgency(p.lamp) !== null && (lamp === null || p.lamp === lamp))
    .sort((a, b) => (urgency(a.lamp) ?? 0) - (urgency(b.lamp) ?? 0) || byAge(a, b));
}

/**
 * The next (`step` 1) or previous (`step` -1) waiting pane after `current`.
 * Starts at the front (or the back) when `current` is not waiting. Null when nothing waits.
 */
export function nextWaiting(
  panes: readonly PaneInfo[],
  current: PaneId | null,
  step = 1,
  lamp: Lamp | null = null,
): PaneId | null {
  const order = waitingOrder(panes, lamp);
  const n = order.length;
  const i = order.findIndex((p) => p.id === current);
  const at = i === -1 ? (step > 0 ? 0 : n - 1) : (((i + step) % n) + n) % n;
  return order[at]?.id ?? null;
}

/** The panes on the Wall: every pane, agent or shell, that is not hidden, oldest first. */
export function wallPanes(panes: readonly PaneInfo[], hidden: ReadonlySet<PaneId>): PaneInfo[] {
  return panes.filter((p) => !hidden.has(p.id)).sort(byAge);
}

/** The panes of one workspace: agents first, then shells, oldest first. */
export function workspacePanes(panes: readonly PaneInfo[], key: string): PaneInfo[] {
  return panes
    .filter((p) => workspaceKey(p) === key)
    .sort((a, b) => (a.kind === b.kind ? byAge(a, b) : a.kind === 'agent' ? -1 : 1));
}

/** Stage words for a project (SPEC 10.2). */
export const STAGE_WORDS: Record<ProjectStage, string> = {
  added: 'added',
  checking: 'checking',
  seeding: 'seeding',
  ready: 'ready',
  error: 'error',
};

/** How bad each sync badge is; the rail foot shows the worst one. */
export const SYNC_RANK: Record<SyncBadge, number> = {
  synced: 0,
  syncing: 1,
  paused: 2,
  offline: 3,
  conflicts: 4,
  other_host: 5,
  error: 6,
  halted: 7,
};

/** The badge text (SPEC 9.8): `syncing 12`, `conflicts 2`. */
export function syncWord(r: SyncReport): string {
  switch (r.badge) {
    case 'synced':
      return 'synced';
    case 'syncing':
      return r.pending > 0 ? `syncing ${r.pending}` : 'syncing';
    case 'offline':
      return 'offline';
    case 'conflicts':
      return `conflicts ${r.conflicts.length || ''}`.trimEnd();
    case 'paused':
      return 'paused';
    case 'halted':
      return 'halted';
    case 'other_host':
      return 'other host';
    case 'error':
      return 'sync error';
    default: {
      const _exhaustive: never = r.badge;
      return _exhaustive;
    }
  }
}

/** True when `path` is `folder` or inside it. */
export function insideFolder(path: string, folder: string): boolean {
  const f = folder.endsWith('/') ? folder.slice(0, -1) : folder;
  return f !== '' && (path === f || path.startsWith(`${f}/`));
}

/** The workspace a pane works in: by its workspace id, else the deepest host folder that holds its folder. */
export function workspaceOf(pane: PaneInfo, workspaces: Iterable<WorkspaceInfo>): WorkspaceInfo | null {
  let best: WorkspaceInfo | null = null;
  for (const ws of workspaces) {
    if (pane.workspace === ws.id) return ws;
    if (insideFolder(pane.cwd, ws.host_folder) && (!best || ws.host_folder.length > best.host_folder.length)) best = ws;
  }
  return best;
}

/** A workspace's sync report: the laptop's own view whenever it has one, since deckd's copy is only what the laptop once sent it (SPEC 9.8); deckd's copy only until then. */
export function syncOf(ws: WorkspaceInfo, live: ReadonlyMap<WorkspaceId, SyncReport>): SyncReport | null {
  return live.get(ws.id) ?? ws.sync ?? null;
}

/** The entry with the worst badge; the first one wins a tie. Null for none. */
export function worstSync<T extends { report: SyncReport }>(items: Iterable<T>): T | null {
  let worst: T | null = null;
  for (const item of items) {
    if (!worst || SYNC_RANK[item.report.badge] > SYNC_RANK[worst.report.badge]) worst = item;
  }
  return worst;
}

/** What an applied frame changed, for the activity log. */
export type Change =
  | { type: 'opened'; pane: PaneInfo }
  | { type: 'updated'; pane: PaneInfo; from: Lamp | null }
  | { type: 'removed'; id: PaneId; pane: PaneInfo | null }
  | { type: 'notice'; level: NoticeLevel; text: string }
  | { type: 'task'; task: TaskInfo; from: TaskStatus | null }
  | { type: 'task_removed'; id: TaskId; task: TaskInfo | null }
  | { type: 'queue'; order: TaskId[] }
  | { type: 'schedule'; schedule: ScheduleInfo; old: ScheduleInfo | null }
  | { type: 'schedule_removed'; id: ScheduleId; schedule: ScheduleInfo | null }
  | { type: 'usage'; report: UsageReport }
  | { type: 'project'; project: ProjectInfo; old: ProjectInfo | null }
  | { type: 'project_removed'; id: ProjectId; project: ProjectInfo | null }
  | { type: 'workspace'; workspace: WorkspaceInfo; old: WorkspaceInfo | null }
  | { type: 'workspace_removed'; id: WorkspaceId; workspace: WorkspaceInfo | null }
  | { type: 'manager_message'; message: ManagerMessage }
  | { type: 'pending'; action: PendingAction; old: PendingAction | null }
  | { type: 'manager_status'; status: ManagerStatus }
  | { type: 'telegram'; status: TelegramStatus }
  | { type: 'voice_caption'; caption: VoiceCaption }
  | { type: 'manager_login'; login: LoginState }
  | { type: 'pane_voice'; update: PaneVoiceUpdate }
  | { type: 'pane_voice_request'; ask: PaneVoiceAsk }
  | { type: 'pane_sign_in'; ask: PaneSignIn };

export type FrameResult =
  | { status: 'pending' }
  | { status: 'reload' }
  | { status: 'stale' }
  | { status: 'applied'; change: Change };

/** The deck state of one deckd boot: panes, tasks, the queue, schedules, usage, projects and workspaces. */
export class Store {
  boot: number | null = null;
  seq: Seq | null = null;
  panes = new Map<PaneId, PaneInfo>();
  tasks = new Map<TaskId, TaskInfo>();
  /** Queued tasks, first to last. */
  queue: TaskId[] = [];
  schedules = new Map<ScheduleId, ScheduleInfo>();
  /** The last usage read of each harness, by harness id. */
  usage = new Map<string, UsageReport>();
  /** True once a task list has loaded. */
  tasksLoaded = false;
  projects = new Map<ProjectId, ProjectInfo>();
  workspaces = new Map<WorkspaceId, WorkspaceInfo>();
  /** The laptop's own view of each workspace's sync, from the app core (remote mode). */
  sync = new Map<WorkspaceId, SyncReport>();
  /** Sessions of each workspace id made for another host or other folders, from the app core. */
  oldSync = new Map<WorkspaceId, number>();
  /** The laptop folder of each workspace from the laptop's own record; null when it has none. */
  localFolder = new Map<WorkspaceId, string | null>();
  host: HostInfo | null = null;
  /** True once the project list has loaded. */
  projectsLoaded = false;
  /** The manager's dock and voice conversation, its pending actions and phases. */
  readonly manager = new ManagerData();
  /** The last Telegram status deckd sent; null until it says. */
  telegram: TelegramStatus | null = null;
  /** The manager's sign-in as deckd last told it; null when none ran in this deckd boot. */
  managerLogin: LoginState | null = null;

  applySnapshot(snap: Snapshot): void {
    // A sign-in lives in one deckd process: a new boot has none.
    if (snap.boot !== this.boot) this.managerLogin = null;
    this.boot = snap.boot;
    this.seq = snap.seq;
    // Laptop terminals belong to the window, so a new snapshot keeps them.
    const local = [...this.panes.values()].filter((p) => isLocalPane(p.id));
    this.panes = new Map([...local, ...snap.panes].map((p) => [p.id, p]));
  }

  list(): PaneInfo[] {
    return [...this.panes.values()];
  }

  /** Add or replace one pane, for example from a command's answer. */
  upsert(pane: PaneInfo): void {
    this.panes.set(pane.id, pane);
  }

  setTasks(tasks: readonly TaskInfo[]): void {
    this.tasks = new Map(tasks.map((t) => [t.id, t]));
    this.tasksLoaded = true;
  }

  setSchedules(schedules: readonly ScheduleInfo[]): void {
    this.schedules = new Map(schedules.map((s) => [s.id, s]));
  }

  setUsage(reports: readonly UsageReport[]): void {
    this.usage = new Map(reports.map((r) => [r.harness, r]));
  }

  setProjects(projects: readonly ProjectInfo[]): void {
    this.projects = new Map(projects.map((p) => [p.id, p]));
    this.projectsLoaded = true;
  }

  setWorkspaces(workspaces: readonly WorkspaceInfo[]): void {
    this.workspaces = new Map(workspaces.map((w) => [w.id, w]));
  }

  setSync(entries: readonly SyncStatus[]): void {
    this.sync = new Map(entries.map((e) => [e.workspace, e.report]));
    this.oldSync = new Map(entries.map((e) => [e.workspace, e.old_sessions]));
    this.localFolder = new Map(entries.map((e) => [e.workspace, e.laptop_folder]));
  }

  /** A project from a command's answer. An event may already have brought a newer version. */
  upsertProject(project: ProjectInfo): void {
    const old = this.projects.get(project.id);
    if (!old || old.updated <= project.updated) this.projects.set(project.id, project);
  }

  upsertWorkspace(ws: WorkspaceInfo): void {
    this.workspaces.set(ws.id, ws);
  }

  /** A VPS workspace can keep syncing after its agent exits. A local checkout is free then. */
  checkoutInUse(repo: string, remote: boolean): boolean {
    if (remote) {
      for (const ws of this.workspaces.values()) if (ws.laptop_folder === repo) return true;
    }
    for (const pane of this.panes.values()) {
      if (pane.kind === 'agent' && pane.cwd === repo && !paneEnded(pane)) return true;
    }
    return false;
  }

  /** The project of a laptop repo folder, if it is one. */
  projectForRepo(repo: string): ProjectInfo | null {
    for (const p of this.projects.values()) if (p.repo === repo) return p;
    return null;
  }

  /** The sync report to show for a workspace. */
  syncFor(ws: WorkspaceInfo): SyncReport | null {
    return syncOf(ws, this.sync);
  }

  /**
   * A task from a command's answer. An event may already have brought a
   * newer version, so an older answer is dropped.
   */
  upsertTask(task: TaskInfo): void {
    const old = this.tasks.get(task.id);
    if (!old || old.updated <= task.updated) this.tasks.set(task.id, task);
  }

  removeTask(id: TaskId): void {
    this.tasks.delete(id);
    this.queue = this.queue.filter((q) => q !== id);
  }

  /**
   * Apply one event frame: 'pending' before the first snapshot, 'reload' when
   * deckd restarted (a new boot id), 'stale' for a frame the snapshot already holds.
   */
  applyFrame(frame: EventFrame): FrameResult {
    if (this.boot === null) return { status: 'pending' };
    const [boot, n] = frame.seq;
    if (boot !== this.boot) return { status: 'reload' };
    // deckd sends a pane call's updates to the one window that started the
    // call, and asks for a call to the windows open now, outside the event
    // order: they carry the last seq and never move it on. The pane call
    // keeps its own state (panevoice.ts).
    if (frame.event === 'pane_voice') return { status: 'applied', change: { type: 'pane_voice', update: frame.payload } };
    if (frame.event === 'pane_voice_request') {
      return { status: 'applied', change: { type: 'pane_voice_request', ask: frame.payload } };
    }
    // A sign-in page goes to the windows open now too (SPEC 11.6).
    if (frame.event === 'pane_sign_in') return { status: 'applied', change: { type: 'pane_sign_in', ask: frame.payload } };
    if (this.seq && n <= this.seq[1]) return { status: 'stale' };
    this.seq = [boot, n];
    switch (frame.event) {
      case 'pane_opened':
        this.panes.set(frame.payload.id, frame.payload);
        return { status: 'applied', change: { type: 'opened', pane: frame.payload } };
      case 'pane_updated': {
        const old = this.panes.get(frame.payload.id);
        this.panes.set(frame.payload.id, frame.payload);
        return { status: 'applied', change: { type: 'updated', pane: frame.payload, from: old ? old.lamp : null } };
      }
      case 'pane_removed': {
        const id = frame.payload.pane;
        const old = this.panes.get(id) ?? null;
        this.panes.delete(id);
        return { status: 'applied', change: { type: 'removed', id, pane: old } };
      }
      case 'notice':
        return { status: 'applied', change: { type: 'notice', level: frame.payload.level, text: frame.payload.text } };
      case 'task_updated': {
        const old = this.tasks.get(frame.payload.id);
        this.tasks.set(frame.payload.id, frame.payload);
        return { status: 'applied', change: { type: 'task', task: frame.payload, from: old ? old.status : null } };
      }
      case 'task_removed': {
        const id = frame.payload.task;
        const old = this.tasks.get(id) ?? null;
        this.removeTask(id);
        return { status: 'applied', change: { type: 'task_removed', id, task: old } };
      }
      case 'queue_changed':
        this.queue = frame.payload.order;
        return { status: 'applied', change: { type: 'queue', order: frame.payload.order } };
      case 'schedule_updated': {
        const old = this.schedules.get(frame.payload.id) ?? null;
        this.schedules.set(frame.payload.id, frame.payload);
        return { status: 'applied', change: { type: 'schedule', schedule: frame.payload, old } };
      }
      case 'schedule_removed': {
        const id = frame.payload.schedule;
        const old = this.schedules.get(id) ?? null;
        this.schedules.delete(id);
        return { status: 'applied', change: { type: 'schedule_removed', id, schedule: old } };
      }
      case 'usage_updated':
        this.usage.set(frame.payload.harness, frame.payload);
        return { status: 'applied', change: { type: 'usage', report: frame.payload } };
      case 'project_updated': {
        const old = this.projects.get(frame.payload.id) ?? null;
        this.projects.set(frame.payload.id, frame.payload);
        return { status: 'applied', change: { type: 'project', project: frame.payload, old } };
      }
      case 'project_removed': {
        const id = frame.payload.project;
        const old = this.projects.get(id) ?? null;
        this.projects.delete(id);
        return { status: 'applied', change: { type: 'project_removed', id, project: old } };
      }
      case 'workspace_updated': {
        const old = this.workspaces.get(frame.payload.id) ?? null;
        this.workspaces.set(frame.payload.id, frame.payload);
        return { status: 'applied', change: { type: 'workspace', workspace: frame.payload, old } };
      }
      case 'workspace_removed': {
        const id = frame.payload.workspace;
        const old = this.workspaces.get(id) ?? null;
        this.workspaces.delete(id);
        this.sync.delete(id);
        this.oldSync.delete(id);
        this.localFolder.delete(id);
        return { status: 'applied', change: { type: 'workspace_removed', id, workspace: old } };
      }
      case 'manager_message':
        this.manager.addMessage(frame.payload);
        return { status: 'applied', change: { type: 'manager_message', message: frame.payload } };
      case 'pending_updated': {
        const old = this.manager.upsertPending(frame.payload);
        return { status: 'applied', change: { type: 'pending', action: frame.payload, old } };
      }
      case 'manager_status':
        this.manager.setStatus(frame.payload);
        return { status: 'applied', change: { type: 'manager_status', status: frame.payload } };
      case 'telegram_status':
        this.telegram = frame.payload;
        return { status: 'applied', change: { type: 'telegram', status: frame.payload } };
      case 'voice_caption':
        // Shown live by the voice call, never kept: the final words come as a message.
        return { status: 'applied', change: { type: 'voice_caption', caption: frame.payload } };
      case 'manager_login':
        this.managerLogin = frame.payload;
        return { status: 'applied', change: { type: 'manager_login', login: frame.payload } };
      default: {
        const _exhaustive: never = frame;
        return _exhaustive;
      }
    }
  }
}
