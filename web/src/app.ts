// The window: state, views and the wiring between them (SPEC 13).

import { syncBadge } from './badges.ts';
import { Chat } from './chat.ts';
import { ask } from './confirm.ts';
import { Dock, type Activity } from './dock.ts';
import { byId, fill, h, typingTarget } from './dom.ts';
import { Header } from './header.ts';
import { Inspector } from './inspector.ts';
import { Launcher, shellRequest } from './launcher.ts';
import { isLeaf, leaf, neighbor, reconcile, tidy, type Dir, type Tree } from './layout.ts';
import { Leader, type LeaderAction } from './leader.ts';
import { PENDING_WORDS, coreState, shownPhase, voiceLine, voiceSignedIn, waitingCount, type CoreState } from './managerdata.ts';
import { PresenceReporter } from './presence.ts';
import { PreflightDialog } from './preflight.ts';
import { repoFolders, type FolderChange } from './repos.ts';
import { SettingsScreen, type SettingsTab } from './settings.ts';
import type { Cell } from './sizing.ts';
import { GAP, Stage } from './stage.ts';
import {
  LAMPS,
  STAGE_WORDS,
  SYNC_RANK,
  Store,
  chipCounts,
  nextWaiting,
  paneEnded,
  syncWord,
  wallPanes,
  workspaceKey,
  workspaceOf,
  workspacePanes,
  waitingOrder,
  worstSync,
  type Change,
  type ChipLamp,
} from './store.ts';
import { deckCall, errorText, inTauri, invoke, isMac, listen } from './bridge.ts';
import { OUTCOME_WORDS, STATUS_WORDS } from './taskdata.ts';
import { TasksScreen } from './tasks.ts';
import { TaskPicker } from './taskpick.ts';
import { measureCell } from './term.ts';
import { returnedAddress } from './signin.ts';
import { baseName, cleanLine, tildify } from './text.ts';
import { showMenu, type MenuItem } from './ui.ts';
import { PaneVoice, type TileVoice } from './panevoice.ts';
import type { TileSignIn } from './tile.ts';
import { readyOfferPane } from './panevoicedata.ts';
import { VOICE_MISSING, voiceSupported } from './rtc.ts';
import { Voice, type VoiceState } from './voice.ts';
import { MAX_WALLS, Swipe, Walls, type WallId } from './walls.ts';
import type {
  AppInfo,
  EventFrame,
  HostInfo,
  LaptopTerm,
  LinkState,
  LinkStateName,
  ManagerMessage,
  PaneId,
  PaneInfo,
  PaneSignIn,
  PendingAction,
  ProjectInfo,
  ScheduleInfo,
  StageEvent,
  SyncAlert,
  SyncEvent,
  SyncReport,
  SyncStatus,
  TaskId,
  TaskInfo,
  UsageReport,
  WorkspaceId,
  WorkspaceInfo,
} from './types.ts';
import {
  opt,
  parseAppInfo,
  parseEventFrame,
  parseHostInfo,
  parseInstalledVersion,
  parseLaptopTerms,
  parseLinkState,
  parseLoginProviders,
  parseManagerHistory,
  parseNull,
  isLocalPane,
  localPaneId,
  parsePaneInfo,
  parsePendingList,
  parseProjectList,
  parseQueue,
  parseScheduleList,
  parseSnapshot,
  parseProjectProgress,
  parseStageEvent,
  parseSyncAlert,
  parseSyncEvent,
  parseSyncStatusList,
  parseTaskList,
  parseUsageList,
  parseWallSave,
  parseWorkspaceList,
} from './wire.ts';

/** omp waits 5 minutes for a sign-in. The tile stops a little sooner, so a late address never lands in omp's chat. */
const SIGN_IN_WAIT_MS = 285_000;
/** Focus on an unseen pane for this long marks it seen (SPEC 11.3). */
const SEEN_AFTER_MS = 2000;
/** The log notes at most this many different bad messages, so a broken stream cannot grow memory. */
const MAX_WIRE_NOTES = 100;
/** Past this many tiles the Wall bar shows Tidy as its main action. */
const CROWDED = 12;
/** Where the window keeps its walls, for each place the panes run. */
const WALLS_KEY = 'cyberspace.walls';
/** Where the window keeps its laptop terminals, to open them again at its next start (SPEC 8.3). */
const LAPTOP_KEY = 'cyberspace.laptop-terminals';

type View = 'wall' | 'focus';

/** The screen the rail picks (SPEC 13.1). */
type Screen = 'workbench' | 'tasks' | 'settings';

/** The most paths of one workspace's laptop-code alert the window keeps. */
const MAX_ALERT_PATHS = 200;

/** How the window shows the link: 'none' outside the app. */
type LinkView = LinkStateName | 'none';

const LINK_WORDS: Record<LinkView, string> = {
  none: 'not linked',
  connecting: 'connecting',
  up: 'linked',
  down: 'link down',
};

/** The voice button's look during a call. */
const VOICE_CORE: Record<Exclude<VoiceState, 'off'>, CoreState> = {
  starting: 'working',
  talking: 'listening',
  answering: 'working',
  speaking: 'speaking',
  ready: 'idle',
};
/** The dock asks deckd for the manager's sign-in at most this often; deckd renews a token about to expire, which readies voice. */
const VOICE_WARM_MS = 60_000;
/** Why voice cannot work when ChatGPT is not signed in, as the mic says on hover. */
const VOICE_NEEDS_CHATGPT = 'Voice needs the manager\'s ChatGPT sign-in: Settings → Manager → Sign in with ChatGPT.';

export class App {
  readonly store = new Store();
  /** Why the task lists did not load, or null. */
  private tasksError: string | null = null;
  /** Why the projects did not load, or null. */
  private projectsError: string | null = null;
  /** Why the manager conversation did not load, or null. */
  private managerError: string | null = null;
  private screen: Screen = 'workbench';
  private info: AppInfo | null = null;
  private link: LinkState | null = null;
  private loading = false;
  private reloadAgain = false;
  private buffered: EventFrame[] = [];
  /** Bad messages already in the activity log: each one shows once. */
  private readonly wireNotes = new Set<string>();
  /** Files that run code on the laptop which the host changed, by workspace, until you dismiss them (SPEC 9.10). */
  private readonly alerts = new Map<WorkspaceId, string[]>();
  /** A workspace the inspector shows without a pane, picked from the rail's sync summary. */
  private inspectWs: WorkspaceId | null = null;

  view: View = 'wall';
  /** The tiles on screen at the last draw: the wall you look at, or Focus. */
  private onScreen = new Set<PaneId>();
  private focusKey: string | null = null;
  zoomed: PaneId | null = null;
  focusId: PaneId | null = null;
  private readonly hidden = new Set<PaneId>();
  /** The pages of the Wall and the pane each one holds (SPEC 13.2). */
  private walls = new Walls();
  /** The storage key the walls were read from; null before the first read. */
  private wallsKey: string | null = null;
  private readonly wallTrees = new Map<WallId, Tree | null>();
  private readonly swipe = new Swipe();
  private readonly focusTrees = new Map<string, Tree | null>();
  cell: Cell | null = null;

  private seenTimer: number | undefined;
  private seenFor: PaneId | null = null;
  private readonly seenSent = new Set<PaneId>();
  /** The sign-in pages that programs in panes opened and you did not yet (SPEC 11.6). */
  private readonly signIns = new Map<PaneId, { ask: PaneSignIn } & Pick<TileSignIn, 'step' | 'error'>>();

  private readonly stage: Stage;
  private readonly header: Header;
  private readonly inspector: Inspector;
  private readonly dock: Dock;
  private readonly launcher: Launcher;
  private readonly taskPick: TaskPicker;
  /** The number of the last laptop terminal; the next one gets the number after it. */
  private localCount = 0;
  /** Laptop terminals brought back from the last run: their shells are new ones. */
  private readonly restored = new Set<PaneId>();
  private readonly tasks: TasksScreen;
  private readonly settings: SettingsScreen;
  private readonly preflight: PreflightDialog;
  private readonly chat: Chat;
  private readonly voice: Voice;
  private readonly paneVoice: PaneVoice;
  /** When the dock last readied voice (null: not yet), and whether that ask is on its way. */
  private voiceWarmed: number | null = null;
  private voiceWarming = false;
  /** Update deck on the VPS runs now. */
  private updatingDeck = false;
  private readonly presence: PresenceReporter;

  constructor() {
    this.stage = new Stage(byId('stage'), this);
    this.header = new Header({
      openChip: (lamp) => this.openChip(lamp),
      nextWaiting: (step) => this.nextWaiting(step),
      unhide: (id) => this.unhide(id),
    });
    this.inspector = new Inspector(this);
    this.dock = new Dock({
      toggle: () => this.toggleDock(),
      talk: () => this.talk(),
      warm: () => this.warmVoice(),
      showWaiting: () => this.showWaiting(),
      endPaneCall: () => this.paneVoice.stop(),
      allowPaneCall: (pane) => this.allowCall(pane),
    });
    this.launcher = new Launcher(this);
    this.taskPick = new TaskPicker(this);
    this.preflight = new PreflightDialog(this);
    const app = this;
    this.chat = new Chat({
      store: this.store,
      get linked() {
        return app.linked;
      },
      get loadError() {
        return app.managerError;
      },
      changed: () => this.render(),
      openManagerSettings: () => this.showSettings('manager'),
      press: () => this.voice.press(),
      endCall: () => this.voice.stop(),
      voiceSupported: voiceSupported(),
    });
    this.voice = new Voice({
      // A problem with the call shows in the dock, so it opens to say why.
      problem: (text) => {
        this.chat.setVoiceProblem(text);
        if (text !== null) this.dock.setOpen(true);
      },
      state: (state) => {
        this.chat.setVoice(state);
        this.renderCore();
      },
      level: (value) => this.dock.setLevel(value),
      caption: (caption) => this.chat.setCaption(caption),
      timing: (text) => this.dock.log({ text }),
      dropped: (what, error) => this.dropped(what, error),
      starting: () => this.paneVoice.stop(),
    });
    // A call with a pane's program: its state shows on the tile (SPEC 13.8).
    this.paneVoice = new PaneVoice({
      changed: () => this.render(),
      managerTalking: () => this.voice.state !== 'off',
      endManager: () => this.voice.stop(),
      presence: (pane) => ({
        windowFocused: document.hasFocus(),
        focused: this.focusId,
        onScreen: this.onScreen.has(pane),
      }),
      log: (text) => this.dock.log({ text }),
    });
    this.presence = new PresenceReporter({
      get linked() {
        return app.linked;
      },
      failed: (error) => this.noteOnce(`Could not tell deckd whether you use the window: ${errorText(error)}`),
    });
    this.tasks = new TasksScreen({
      store: this.store,
      get home() {
        return app.home;
      },
      get linked() {
        return app.linked;
      },
      get remote() {
        return app.remote;
      },
      blank: () => this.tasksBlank(),
      showPane: (id) => this.reveal(id),
      log: (entry) => this.dock.log(entry),
      refresh: () => this.render(),
      addProject: (repo) => this.addProject(repo),
    });
    this.settings = new SettingsScreen({
      store: this.store,
      get info() {
        return app.info;
      },
      get linked() {
        return app.linked;
      },
      get cell() {
        return app.cell;
      },
      log: (entry) => this.dock.log(entry),
      saved: () => this.readAppInfo(),
      changeRepoFolders: (action) => this.changeRepoFolders(action),
      opened: (pane) => {
        this.store.upsert(pane);
        this.hidden.delete(pane.id);
        this.render();
      },
      showPane: (id) => {
        this.setScreen('workbench');
        this.reveal(id);
      },
      dropped: (what, error) => this.dropped(what, error),
    });
    new Leader(
      (action) => this.runLeader(action),
      () => this.focusedView()?.send('\u0000'),
    );
    this.bindChrome();
    this.restoreLaptopTerms();
  }

  // ---- facts the views read ----

  get home(): string | null {
    return this.info?.home ?? null;
  }

  get linked(): boolean {
    return this.link?.state === 'up' && this.store.boot !== null;
  }

  /** True in remote mode: panes run on the host and workspaces sync. */
  get remote(): boolean {
    return this.info?.mode === 'remote';
  }

  /** Where panes run: the ssh host in remote mode, else this laptop. */
  get hostName(): string {
    return this.remote && this.info?.host ? this.info.host : 'this laptop';
  }

  /** The sync report of the workspace a pane works in; none in local mode, where nothing syncs. */
  syncFor(pane: PaneInfo): SyncReport | null {
    const ws = this.remote ? workspaceOf(pane, this.store.workspaces.values()) : null;
    return ws ? this.store.syncFor(ws) : null;
  }

  alert(ws: WorkspaceId): readonly string[] | undefined {
    return this.alerts.get(ws);
  }

  dismissAlert(ws: WorkspaceId): void {
    this.alerts.delete(ws);
    this.render();
  }

  log(entry: Activity): void {
    this.dock.log(entry);
  }

  /** Show the preflight of a repo; resolves to the project once you add it (SPEC 10.2). */
  async addProject(repo: string): Promise<ProjectInfo | null> {
    const project = await this.preflight.open(repo);
    if (project) {
      this.store.upsertProject(project);
      this.dock.log({ text: `Added project ${cleanLine(project.name, 60)} (${project.id}); its stages run now.` });
      this.render();
    }
    return project;
  }

  // ---- start ----

  async start(): Promise<void> {
    this.dock.setCore('idle', 'idle', '');
    this.cell = await measureCell();
    if (!inTauri) {
      this.render();
      return;
    }
    await this.readAppInfo();
    await listen('deck://event', (raw) => {
      const frame = this.parsePushed('event frame', raw, parseEventFrame);
      if (frame) this.onFrame(frame);
    });
    await listen('deck://link', (raw) => {
      const link = this.parsePushed('link state', raw, parseLinkState);
      if (link) this.onLink(link);
    });
    await listen('workspace_stage', (raw) => {
      const e = this.parsePushed('workspace stage', raw, parseStageEvent);
      if (e) this.onStage(e);
    });
    await listen('project_progress', (raw) => {
      const e = this.parsePushed('project progress', raw, parseProjectProgress);
      if (e) this.launcher.onProgress(e);
    });
    await listen('sync', (raw) => {
      if (!this.remote) return;
      const e = this.parsePushed('sync report', raw, parseSyncEvent);
      if (e) this.onSync(e);
    });
    await listen('sync_alert', (raw) => {
      if (!this.remote) return;
      const e = this.parsePushed('sync alert', raw, parseSyncAlert);
      if (e) this.onAlert(e);
    });
    try {
      this.onLink(parseLinkState(await invoke('link_state')));
    } catch (e) {
      this.onLink({ state: 'down', detail: errorText(e) });
    }
  }

  /** Read the app info: the mode and the host change when the settings are saved. */
  private async readAppInfo(): Promise<void> {
    try {
      this.info = parseAppInfo(await invoke('app_info'));
      byId('version').textContent = `v${this.info.version}`;
    } catch (e) {
      this.dock.log({ text: `Could not read app info: ${errorText(e)}`, level: 'error' });
    }
    this.render();
  }

  /** The picker, launcher and Settings all use the saved paths, never guesses. */
  async changeRepoFolders(action: FolderChange): Promise<boolean> {
    const folders = await repoFolders(action);
    if (!folders) return false;
    if (this.info) this.info.repo_folders = folders;
    this.launcher.foldersChanged();
    this.render();
    return true;
  }

  private bindChrome(): void {
    byId('new-btn').addEventListener('click', () => void this.newTerminal());
    const newMenu = byId('new-menu', HTMLButtonElement);
    newMenu.addEventListener('click', () =>
      showMenu(newMenu, [
        { text: this.remote ? 'Terminal on the VPS' : isMac ? 'Terminal on this Mac' : 'Terminal', hint: '⌃Space ↵', click: () => void this.newTerminal() },
        ...(this.remote ? [{ text: 'Terminal on this laptop', click: () => this.newLaptopTerminal() }] : []),
        { text: this.remote ? 'Start an agent on the VPS…' : 'Start a local agent…', hint: '⌃Space n', click: () => this.launcher.open() },
      ]),
    );
    byId('empty-terminal').addEventListener('click', () => void this.newTerminal());
    byId('empty-settings').addEventListener('click', () => this.showSettings('deck'));
    byId('inspector-btn').addEventListener('click', () => this.toggleInspector());
    byId('nav-workbench').addEventListener('click', () => this.showWall());
    byId('nav-tasks').addEventListener('click', () => this.showTasks());
    byId('nav-settings').addEventListener('click', () => this.showSettings());
    byId('sync-sum').addEventListener('click', () => this.inspectWorstSync());
    byId('banner-fix').addEventListener('click', () => void this.updateDeck());
    byId('back-btn').addEventListener('click', () => this.showWall());
    byId('zoom-btn').addEventListener('click', () => this.focusId && this.toggleZoom(this.focusId));
    byId('tidy-btn').addEventListener('click', () => this.tidy());
    byId('shell-btn').addEventListener('click', () => void this.newShell());
    new ResizeObserver(() => this.render()).observe(byId('stage'));
    // A sideways two-finger swipe on the Wall turns the page.
    byId('stage').addEventListener('wheel', (e) => this.onWheel(e), { capture: true, passive: false });
    window.addEventListener('focus', () => this.scheduleSeen(true));
    window.addEventListener('blur', () => this.scheduleSeen(true));
    // Keys without the leader: only when no text field or terminal has focus.
    window.addEventListener('keydown', (e) => {
      if (e.defaultPrevented || e.ctrlKey || e.metaKey || e.altKey || typingTarget(document.activeElement)) return;
      if (document.querySelector('dialog[open]')) return;
      if (e.key === '+') {
        e.preventDefault();
        this.launcher.open();
      }
    });
  }

  // ---- link and events ----

  /** Parse a value the app core pushed. A bad one is dropped and noted in the log. */
  private parsePushed<T>(what: string, raw: unknown, parse: (v: unknown) => T): T | null {
    try {
      return parse(raw);
    } catch (e) {
      this.dropped(what, e);
      return null;
    }
  }

  /** A message from the app core did not parse: say so once in the activity log. */
  dropped(what: string, error: unknown): void {
    this.noteOnce(`Dropped a bad ${what}: ${errorText(error)}`);
  }

  /** What a tile shows about a call with its program. */
  voiceFor(id: PaneId): TileVoice {
    return this.paneVoice.tile(id);
  }

  /** A click on "wants to talk", on a tile or in the dock (SPEC 13.8). */
  allowCall(id: PaneId): void {
    if (!this.linked) {
      this.dock.log({ text: 'Voice works once the app reaches deckd.', level: 'warning' });
      return;
    }
    this.paneVoice.allow(id);
  }

  /** A click on "Click to hear" on a tile. */
  hearCall(id: PaneId): void {
    this.paneVoice.hear(id);
  }

  /** The tile's red dot. */
  endCall(): void {
    this.paneVoice.stop();
  }

  signInFor(id: PaneId): TileSignIn | null {
    const s = this.signIns.get(id);
    return s ? { site: s.ask.site, step: s.step, error: s.error } : null;
  }

  /** A program in a pane opened a sign-in page: its tile offers it until you finish, or it goes stale. */
  private askSignIn(ask: PaneSignIn): void {
    const entry = { ask, step: 'offer', error: '' } as const;
    this.signIns.set(ask.pane, entry);
    window.setTimeout(() => {
      if (this.signIns.get(ask.pane) !== entry) return;
      this.signIns.delete(ask.pane);
      this.render();
      this.dock.log({ text: `The ${ask.site} sign-in in ${ask.pane} ran out of time. Start it there again.` });
    }, SIGN_IN_WAIT_MS);
  }

  /** The tile's sign-in button: the app core opens the page in your browser, and the tile then asks for the address it ends on. */
  signIn(id: PaneId): void {
    const s = this.signIns.get(id);
    if (s?.step !== 'offer') return;
    s.step = 'opening';
    this.render();
    const { link, site } = s.ask;
    invoke('pane_sign_in', { link })
      .then((v) => {
        parseNull(v, 'pane sign in');
        s.step = 'paste';
        this.render();
        // A page opened again meanwhile has its own button.
        if (this.signIns.get(id) === s) this.stage.view(id)?.focusSignIn();
      })
      .catch((e: unknown) => {
        s.step = 'offer';
        this.render();
        this.dock.log({ text: `Could not open the ${site} sign-in page: ${errorText(e)}`, level: 'error' });
      });
  }

  /** The address the browser ended on: checked, then pasted into the pane, where the program waits for it. */
  finishSignIn(id: PaneId, typed: string): void {
    const s = this.signIns.get(id);
    if (s?.step !== 'paste') return;
    const back = returnedAddress(s.ask.link, typed);
    if ('error' in back) {
      s.error = back.error;
      this.render();
      return;
    }
    s.step = 'sending';
    s.error = '';
    this.render();
    deckCall({ cmd: 'pane_paste', args: { pane: id, text: back.address, enter: true } })
      .then((v) => {
        parseNull(v, 'pane paste');
        if (this.signIns.get(id) === s) this.dropSignIn(id);
      })
      .catch((e: unknown) => {
        s.step = 'paste';
        s.error = `Could not send the address: ${cleanLine(errorText(e), 200)}`;
        this.render();
      });
  }

  /** Done, or you closed the bar: the keyboard goes back to the terminal. */
  dropSignIn(id: PaneId): void {
    this.signIns.delete(id);
    this.render();
    this.stage.view(id)?.focusInput();
  }

  /** A warning in the activity log that shows once, so a broken stream or a failing call cannot flood it. */
  private noteOnce(text: string): void {
    if (this.wireNotes.has(text) || this.wireNotes.size >= MAX_WIRE_NOTES) return;
    this.wireNotes.add(text);
    this.dock.log({ text, level: 'warning' });
  }

  private onLink(next: LinkState): void {
    const prev = this.link;
    this.link = next;
    if (prev?.state !== next.state) {
      if (next.state === 'up') this.dock.log({ text: 'Linked to deckd.' });
      else if (next.state === 'down' && prev) {
        this.dock.log({ text: `Link down${next.detail ? `: ${next.detail}` : '.'}`, level: 'warning' });
      }
    }
    // Load a fresh snapshot after every link up: deckd may have restarted.
    if (next.state === 'up') {
      void this.loadSnapshot();
    }
    this.render();
  }

  private async loadSnapshot(): Promise<void> {
    if (this.loading) {
      this.reloadAgain = true;
      return;
    }
    this.loading = true;
    try {
      do {
        this.reloadAgain = false;
        const snap = parseSnapshot(await deckCall({ cmd: 'snapshot' }));
        const lists = await this.loadTaskLists();
        const projects = await this.loadProjects();
        const manager = await this.loadManager();
        this.store.applySnapshot(snap);
        if (lists) {
          this.store.setTasks(lists.tasks);
          this.store.queue = lists.queue;
          this.store.setSchedules(lists.schedules);
          this.store.setUsage(lists.usage);
        }
        if (projects) {
          this.store.setProjects(projects.projects);
          this.store.setWorkspaces(projects.workspaces);
          this.store.setSync(projects.sync);
          this.store.host = projects.host;
        }
        if (manager) this.store.manager.setHistory(manager.messages, manager.pending);
        else this.store.manager.clear();
        const frames = this.buffered;
        this.buffered = [];
        for (const f of frames) this.apply(f);
      } while (this.reloadAgain);
      this.seenSent.clear();
      for (const v of this.stage.allViews()) v.reattach();
      this.presence.send();
    } catch (e) {
      this.dock.log({ text: `Could not load the panes: ${errorText(e)}`, level: 'error' });
    } finally {
      this.loading = false;
      this.render();
    }
  }

  /**
   * The tasks, the queue, the schedules and the usage, read after the
   * snapshot. Events that come meanwhile wait in the buffer, like pane events.
   */
  private async loadTaskLists(): Promise<{
    tasks: TaskInfo[];
    queue: TaskId[];
    schedules: ScheduleInfo[];
    usage: UsageReport[];
  } | null> {
    try {
      const [tasks, queue, schedules, usage] = await Promise.all([
        deckCall({ cmd: 'task_list' }).then(parseTaskList),
        deckCall({ cmd: 'queue_list' }).then(parseQueue),
        deckCall({ cmd: 'schedule_list' }).then(parseScheduleList),
        deckCall({ cmd: 'usage_list' }).then(parseUsageList),
      ]);
      this.tasksError = null;
      return { tasks, queue, schedules, usage };
    } catch (e) {
      const text = cleanLine(`Could not load the tasks: ${errorText(e)}`, 300);
      if (text !== this.tasksError) this.dock.log({ text, level: 'error' });
      this.tasksError = text;
      return null;
    }
  }

  /** The dock and voice conversation and the actions that wait, read after the snapshot like the task lists (SPEC 16). */
  private async loadManager(): Promise<{ messages: ManagerMessage[]; pending: PendingAction[] } | null> {
    try {
      const [dock, voice, pending] = await Promise.all([
        deckCall({ cmd: 'manager_history', args: { channel: 'dock' } }).then(parseManagerHistory),
        deckCall({ cmd: 'manager_history', args: { channel: 'voice' } }).then(parseManagerHistory),
        deckCall({ cmd: 'pending_list' }).then(parsePendingList),
      ]);
      this.managerError = null;
      return { messages: [...dock, ...voice], pending };
    } catch (e) {
      const text = cleanLine(`Could not load the manager conversation: ${errorText(e)}`, 300);
      if (text !== this.managerError) this.dock.log({ text, level: 'error' });
      this.managerError = text;
      return null;
    }
  }

  /**
   * The projects, the workspaces, their sync and the host's facts, read
   * after the snapshot like the task lists (SPEC 10.2, 9.8).
   */
  private async loadProjects(): Promise<{
    projects: ProjectInfo[];
    workspaces: WorkspaceInfo[];
    sync: SyncStatus[];
    host: HostInfo;
  } | null> {
    try {
      const [projects, workspaces, sync, host] = await Promise.all([
        deckCall({ cmd: 'project_list' }).then(parseProjectList),
        deckCall({ cmd: 'workspace_list' }).then(parseWorkspaceList),
        this.remote ? invoke('sync_status').then(parseSyncStatusList) : [],
        deckCall({ cmd: 'host_info' }).then(parseHostInfo),
      ]);
      this.projectsError = null;
      return { projects, workspaces, sync, host };
    } catch (e) {
      const text = cleanLine(`Could not load the projects: ${errorText(e)}`, 300);
      if (text !== this.projectsError) this.dock.log({ text, level: 'error' });
      this.projectsError = text;
      return null;
    }
  }

  /** Progress of a workspace start (SPEC 10.3): the launcher, the task panel and the log show it. */
  private onStage(e: StageEvent): void {
    this.launcher.onStage(e);
    this.tasks.onStage(e);
    const name = this.store.projects.get(e.project)?.name ?? e.project;
    const detail = e.detail ? `: ${cleanLine(e.detail, 300)}` : '';
    this.dock.log({
      text: `${cleanLine(name, 60)}${e.workspace ? ` ${e.workspace}` : ''}: ${e.stage === 'error' ? 'workspace start failed' : e.stage}${detail}`,
      level: e.stage === 'error' ? 'error' : 'info',
    });
  }

  /** The laptop's sync view of one workspace (SPEC 9.8). A turn for the worse goes in the log. */
  private onSync(e: SyncEvent): void {
    const ws = this.store.workspaces.get(e.workspace);
    const before = ws ? this.store.syncFor(ws) : (this.store.sync.get(e.workspace) ?? null);
    this.store.sync.set(e.workspace, e.report);
    this.store.oldSync.set(e.workspace, e.old_sessions);
    this.store.localFolder.set(e.workspace, e.laptop_folder);
    const r = e.report;
    if (before?.badge !== r.badge && (SYNC_RANK[r.badge] >= SYNC_RANK.conflicts || r.badge === 'paused' || (before && SYNC_RANK[before.badge] >= SYNC_RANK.conflicts))) {
      this.dock.log({
        text: `${e.workspace} sync: ${syncWord(r)}${r.message ? `: ${cleanLine(r.message, 300)}` : ''}`,
        level: SYNC_RANK[r.badge] >= SYNC_RANK.conflicts ? 'warning' : 'info',
      });
    }
    this.render();
  }

  /** The host changed files that can run code on the laptop (SPEC 9.10). */
  private onAlert(a: SyncAlert): void {
    const paths = [...new Set([...(this.alerts.get(a.workspace) ?? []), ...a.paths])].slice(0, MAX_ALERT_PATHS);
    this.alerts.set(a.workspace, paths);
    const shown = a.paths.slice(0, 3).map((p) => cleanLine(p, 120)).join(', ');
    const more = a.paths.length > 3 ? ` and ${a.paths.length - 3} more` : '';
    this.dock.log({
      text: `${a.workspace}: files that can run code on your laptop changed while the sync ran: ${shown}${more}. If you did not change them, the VPS side did: look before you run git there.`,
      level: 'warning',
    });
    this.render();
  }

  private onFrame(frame: EventFrame): void {
    if (this.loading) {
      this.buffered.push(frame);
      return;
    }
    if (this.apply(frame)) this.render();
  }

  /** Apply one frame. Returns true when the state changed. */
  private apply(frame: EventFrame): boolean {
    const r = this.store.applyFrame(frame);
    if (r.status === 'pending' || r.status === 'reload') {
      this.buffered.push(frame);
      if (this.link?.state === 'up') void this.loadSnapshot();
      return false;
    }
    if (r.status === 'stale') return false;
    this.logChange(r.change);
    if (r.change.type === 'updated' && !r.change.pane.unseen) this.seenSent.delete(r.change.pane.id);
    if (r.change.type === 'removed') {
      this.hidden.delete(r.change.id);
      this.seenSent.delete(r.change.id);
      this.signIns.delete(r.change.id);
      if (this.focusId === r.change.id) this.focusId = null;
      if (this.zoomed === r.change.id) this.zoomed = null;
    }
    return true;
  }

  private logChange(c: Change): void {
    switch (c.type) {
      case 'opened':
        this.dock.log({
          text: `Opened ${this.label(c.pane)} in ${tildify(c.pane.cwd, this.home)}`,
          ...opt('lamp', c.pane.kind === 'agent' ? c.pane.lamp : undefined),
        });
        break;
      case 'updated':
        if (c.from !== c.pane.lamp) {
          const from = c.from ? LAMPS[c.from].word : '?';
          this.dock.log({
            text: `${this.label(c.pane)}: ${from} → ${LAMPS[c.pane.lamp].word}`,
            ...opt('lamp', c.pane.kind === 'agent' ? c.pane.lamp : undefined),
          });
        }
        break;
      case 'removed':
        this.dock.log({ text: `Closed ${c.pane ? this.label(c.pane) : c.id}` });
        break;
      case 'notice':
        this.dock.log({ text: c.text, level: c.level });
        break;
      case 'task': {
        const t = c.task;
        const title = cleanLine(t.title, 80);
        if (c.from === null) this.dock.log({ text: `New task ${t.id}: ${title}` });
        else if (c.from !== t.status) {
          const why = t.status === 'blocked' && t.blocked ? `: ${cleanLine(t.blocked, 200)}` : '';
          this.dock.log({
            text: `${t.id} ${title}: ${STATUS_WORDS[c.from]} → ${STATUS_WORDS[t.status]}${why}`,
            level: t.status === 'blocked' ? 'warning' : 'info',
          });
        }
        break;
      }
      case 'task_removed':
        this.dock.log({ text: `Archived ${c.id}${c.task ? ` ${cleanLine(c.task.title, 80)}` : ''}` });
        break;
      case 'schedule': {
        const s = c.schedule;
        const last = s.last;
        if (c.old === null) this.dock.log({ text: `New schedule ${s.id} for ${s.task}` });
        else if (last && JSON.stringify(last) !== JSON.stringify(c.old.last)) {
          const failed = last.outcome === 'failed' || last.outcome === 'missed' || last.outcome === 'skipped';
          this.dock.log({
            text: `Schedule ${s.id} of ${s.task}: ${OUTCOME_WORDS[last.outcome]}${last.reason ? `: ${cleanLine(last.reason, 200)}` : ''}`,
            level: failed ? 'warning' : 'info',
          });
        }
        break;
      }
      case 'schedule_removed':
        this.dock.log({ text: `Deleted schedule ${c.id}` });
        break;
      case 'project': {
        const p = c.project;
        if (c.old?.stage === p.stage) break;
        const name = `Project ${cleanLine(p.name, 60)}`;
        if (p.stage === 'error') {
          this.dock.log({ text: `${name}: ${c.old ? `${STAGE_WORDS[c.old.stage]} failed` : 'error'}${p.error ? `: ${cleanLine(p.error, 300)}` : ''}`, level: 'error' });
        } else {
          this.dock.log({ text: `${name}: ${STAGE_WORDS[p.stage]}${p.stage === 'ready' ? '. Agents can start.' : ''}` });
        }
        break;
      }
      case 'project_removed':
        this.dock.log({ text: `Removed project ${c.project ? cleanLine(c.project.name, 60) : c.id}` });
        break;
      case 'workspace':
        if (c.old === null) {
          const project = this.store.projects.get(c.workspace.project);
          this.dock.log({ text: `Workspace ${c.workspace.id}${project ? ` of ${cleanLine(project.name, 60)}` : ''} in ${tildify(c.workspace.laptop_folder, this.home)}` });
        }
        break;
      case 'workspace_removed':
        this.alerts.delete(c.id);
        if (this.inspectWs === c.id) this.inspectWs = null;
        this.dock.log({ text: `Workspace ${c.id} removed` });
        break;
      case 'manager_message': {
        const m = c.message;
        if (!this.dock.open && (m.role === 'manager' || m.role === 'deck')) this.dock.showLine(m.text, m.role === 'deck' ? 'warning' : 'info');
        break;
      }
      case 'pending': {
        const p = c.action;
        // A stale copy was dropped by the store, or nothing moved.
        if (this.store.manager.pending.get(p.id) !== p || c.old?.state === p.state) break;
        const summary = cleanLine(p.summary, 120);
        if (p.state === 'waiting') {
          this.dock.log({ text: `The manager wants to: ${summary}. It waits for your approval.`, lamp: 'needs_you' });
          if (!this.dock.open) this.dock.showLine(`Waits for your approval: ${summary}`, 'warning');
        } else {
          const outcome = p.outcome ? `: ${cleanLine(p.outcome, 200)}` : '';
          this.dock.log({ text: `Manager action "${summary}": ${PENDING_WORDS[p.state]}${outcome}`, level: p.state === 'failed' ? 'warning' : 'info' });
        }
        break;
      }
      case 'manager_status':
        this.voice.phase(c.status);
        if (c.status.phase === 'error') {
          this.dock.log({ text: `Manager error${c.status.detail ? `: ${cleanLine(c.status.detail, 300)}` : ''}`, level: 'warning' });
        }
        break;
      case 'manager_login': {
        const l = c.login;
        if (l.phase === 'done') this.dock.log({ text: 'The manager is signed in to ChatGPT.' });
        else if (l.phase === 'failed') this.dock.log({ text: `The manager's ChatGPT sign-in did not finish${l.error ? `: ${cleanLine(l.error, 300)}` : '.'}`, level: 'warning' });
        if (l.phase === 'done') {
          this.voiceWarmed = null;
          if (this.dock.open) this.warmVoice();
        }
        break;
      }
      case 'voice_caption':
        this.voice.caption(c.caption);
        break;
      case 'pane_voice':
        this.paneVoice.update(c.update);
        break;
      case 'pane_voice_request':
        this.paneVoice.request(c.ask);
        break;
      case 'pane_sign_in':
        this.askSignIn(c.ask);
        this.dock.log({ text: `${c.ask.pane} wants you to sign in to ${c.ask.site}. Click the button on its tile.`, lamp: 'needs_you' });
        break;
      case 'queue':
      case 'usage':
      case 'telegram':
        break;
      default: {
        const _exhaustive: never = c;
        void _exhaustive;
      }
    }
  }

  private label(p: PaneInfo): string {
    return `${cleanLine(p.title, 80)} (${p.id})`;
  }

  // ---- render ----

  render(): void {
    const panes = this.store.list();
    this.renderLink();
    this.settleWalls(panes);
    const wall = this.walls.on(this.walls.current, wallPanes(panes, this.hidden));
    const hiddenPanes = wallPanes(panes.filter((p) => this.hidden.has(p.id)), new Set());
    this.header.render(chipCounts(panes), nextWaiting(panes, null) ? 1 : 0, hiddenPanes);

    const key = this.view === 'focus' ? this.focusKey : null;
    const inFocus = key ? workspacePanes(panes, key) : [];
    if (this.view === 'focus' && inFocus.length === 0) {
      this.view = 'wall';
      this.zoomed = null;
    }
    const { w, h } = this.stage.size;
    let ids: PaneId[];
    let tree: Tree | null;
    if (this.view === 'wall' || !key) {
      ids = wall.map((p) => p.id);
      tree = reconcile(this.wallTree, ids, { width: w, height: h, gap: GAP });
      this.wallTrees.set(this.walls.current, tree);
    } else {
      ids = inFocus.map((p) => p.id);
      const t = reconcile(this.focusTrees.get(key) ?? null, ids, { width: w, height: h, gap: GAP, near: this.focusId });
      this.focusTrees.set(key, t);
      if (this.zoomed && !ids.includes(this.zoomed)) this.zoomed = null;
      tree = this.zoomed ? leaf(this.zoomed) : t;
    }
    if (this.focusId && !this.store.panes.has(this.focusId)) this.focusId = null;
    this.onScreen = new Set(this.screen === 'workbench' ? (this.view === 'focus' && this.zoomed ? [this.zoomed] : ids) : []);
    this.stage.render(tree, this.store.panes);
    this.renderViewbar(ids.length, hiddenPanes.length);
    this.renderWallTabs(panes);
    this.renderEmpty(panes.length, ids.length, this.walls.on(this.walls.current, panes).length);
    this.renderInspector();
    byId('new-btn', HTMLButtonElement).disabled = !this.linked;
    byId('new-menu', HTMLButtonElement).disabled = !this.linked;
    this.scheduleSeen(false);
    this.tasks.render();
    this.settings.render();
    this.launcher.render();
    this.renderManager();
    this.renderPaneVoice();
  }

  /** The red dot and asks in the dock bar, and the offer kept ready for the focused tile (SPEC 13.8). */
  private renderPaneVoice(): void {
    const calling = this.paneVoice.pane;
    this.dock.setPaneVoice(calling, this.paneVoice.asking.find((a) => !this.onScreen.has(a.pane)) ?? null);
    const focused = this.focusId ? (this.store.panes.get(this.focusId) ?? null) : null;
    this.paneVoice.keepReady(this.linked ? readyOfferPane(focused, calling !== null) : null);
  }

  /** The chat, the pending badge on the dock bar and the core icon. */
  private renderManager(): void {
    this.chat.render();
    this.dock.setPending(waitingCount(this.store.manager.pending.values(), Math.floor(Date.now() / 1000)));
    this.renderCore();
  }

  /** The bar's voice button follows the call; with no call it offers to talk, or shows the manager's work. */
  private renderCore(): void {
    const s = shownPhase(this.store.manager.status);
    const voice = this.voice.state;
    if (voice !== 'off') {
      const line = voiceLine(voice, this.store.manager.status.get('voice'));
      this.dock.setCore(VOICE_CORE[voice], line.word, 'Press to talk or stop (Leader v) · Esc ends the call');
    } else if (s.phase === 'idle') {
      this.dock.setCore('idle', 'Talk', 'Talk to the manager (Leader v)');
    } else {
      const where = s.channel === 'dock' ? '' : ` · ${s.channel}`;
      this.dock.setCore(coreState(s.phase), `${s.phase}${where}`, s.detail ? cleanLine(s.detail, 300) : 'Talk to the manager (Leader v)');
    }
  }

  private renderInspector(): void {
    const pane = this.focusId ? (this.store.panes.get(this.focusId) ?? null) : null;
    const ws = pane
      ? workspaceOf(pane, this.store.workspaces.values())
      : this.inspectWs
        ? (this.store.workspaces.get(this.inspectWs) ?? null)
        : null;
    this.inspector.render(pane, ws);
  }

  private renderLink(): void {
    const state: LinkView = this.link ? this.link.state : 'none';
    byId('link-dot').dataset['link'] = state;
    byId('host-state').textContent = LINK_WORDS[state];
    byId('host-name').textContent = cleanLine(this.hostName, 60);
    const where = this.remote ? `Host ${cleanLine(this.hostName, 120)}` : 'This laptop';
    byId('host').title = `${where}: ${LINK_WORDS[state]}${this.link?.detail ? ` (${cleanLine(this.link.detail, 300)})` : ''}`;
    this.renderSyncSummary();

    const banner = byId('banner');
    banner.dataset['link'] = state;
    banner.hidden = state === 'up' && this.store.boot !== null;
    const { title, text } = this.bannerText(state);
    byId('banner-title').textContent = title;
    byId('banner-text').textContent = text;
    const fix = byId('banner-fix', HTMLButtonElement);
    fix.hidden = !(this.remote && state !== 'up' && this.link?.fix === 'install_deck');
    fix.disabled = this.updatingDeck;
    fix.textContent = this.updatingDeck ? 'Updating deck…' : 'Update deck on the VPS';
  }

  /**
   * Copy this app's deck to the VPS in place of the one there, which is
   * missing or another build; the link then starts again with it (SPEC 19).
   */
  private async updateDeck(): Promise<void> {
    if (this.updatingDeck) return;
    this.updatingDeck = true;
    this.renderLink();
    try {
      const version = parseInstalledVersion(await invoke('host_install_deck'));
      this.dock.log({ text: `Updated deck on ${cleanLine(this.hostName, 80)} to ${cleanLine(version, 40)}; linking again.` });
    } catch (e) {
      this.dock.log({ text: `Could not update deck on ${cleanLine(this.hostName, 80)}: ${errorText(e)}`, level: 'error' });
    } finally {
      this.updatingDeck = false;
      this.renderLink();
    }
  }

  /** Each workspace with a sync report. */
  private syncReports(): { ws: WorkspaceInfo; report: SyncReport }[] {
    return [...this.store.workspaces.values()].flatMap((ws) => {
      const report = this.store.syncFor(ws);
      return report ? [{ ws, report }] : [];
    });
  }

  /** The worst sync badge of all workspaces, at the rail foot (SPEC 13.1). Remote mode only. */
  private renderSyncSummary(): void {
    const sum = byId('sync-sum', HTMLButtonElement);
    const reports = this.remote ? this.syncReports() : [];
    const worst = worstSync(reports);
    sum.hidden = worst === null;
    if (!worst) return;
    const n = reports.length;
    const word = syncWord(worst.report);
    sum.title = `Sync with ${cleanLine(this.hostName, 120)}: ${word} in ${worst.ws.id}${n > 1 ? ` (the worst of ${n} workspaces)` : ''}. Open it in the inspector.`;
    const sig = `${worst.report.badge}\u0000${word}\u0000${n}`;
    if (sum.dataset['sig'] === sig) return;
    sum.dataset['sig'] = sig;
    fill(sum, syncBadge(worst.report), h('span', { class: 'micro rail-label sync-sum-count', text: n > 1 ? `sync · worst of ${n}` : 'sync' }));
  }

  /** Show the workspace with the worst sync in the inspector, with its pane when it has one. */
  private inspectWorstSync(): void {
    const worst = worstSync(this.syncReports());
    if (!worst) return;
    const inWs = wallPanes(this.store.list(), new Set()).filter((p) => workspaceOf(p, [worst.ws]) !== null);
    const pane = inWs.find((p) => p.kind === 'agent') ?? inWs[0];
    this.setScreen('workbench');
    if (pane) {
      this.reveal(pane.id);
    } else {
      this.focusId = null;
      this.inspectWs = worst.ws.id;
    }
    this.toggleInspector(true);
  }

  private bannerText(state: LinkView): { title: string; text: string } {
    const detail = this.link?.detail;
    switch (state) {
      case 'none':
        return {
          title: 'Not linked',
          text: 'This page runs outside the Cyberspace app, so it cannot reach deckd. Open it from the app.',
        };
      case 'connecting':
        return { title: 'Connecting', text: detail ? cleanLine(detail, 300) : 'Starting deckd and linking to it…' };
      case 'down': {
        const parts: string[] = [];
        if (detail) parts.push(cleanLine(detail, 300));
        if (this.info?.deck === '') parts.push('No deck program was found, so deckd cannot start.');
        if (parts.length === 0) parts.push('deckd does not answer.');
        if (this.store.boot !== null) parts.push('The panes show their last known state.');
        return { title: 'Link down', text: parts.join(' ') };
      }
      case 'up':
        return { title: 'Loading', text: 'Reading the panes from deckd…' };
      default: {
        const _exhaustive: never = state;
        return _exhaustive;
      }
    }
  }

  private renderViewbar(count: number, hidden: number): void {
    const focus = this.view === 'focus';
    byId('view-name').textContent = focus ? 'Focus' : 'Wall';
    const first = focus && this.focusKey ? workspacePanes(this.store.list(), this.focusKey)[0] : undefined;
    byId('view-title').textContent = first
      ? `${baseName(first.cwd)} · ${tildify(first.cwd, this.home)}`
      : `${count} pane${count === 1 ? '' : 's'}${hidden ? `, ${hidden} hidden` : ''}`;
    const tidy = byId('tidy-btn');
    tidy.hidden = focus || count < 2;
    // On a crowded Wall, Tidy shows its word and becomes the main action.
    tidy.classList.toggle('btn-primary', !focus && count > CROWDED);
    byId('back-btn').hidden = !focus;
    byId('zoom-btn').hidden = !focus;
    byId('zoom-btn').textContent = this.zoomed ? 'Unzoom' : 'Zoom';
    byId('shell-btn').hidden = !focus;
    byId('shell-btn', HTMLButtonElement).disabled = !this.linked;
  }

  /** The wall tabs in the Wall bar: 1, 2, 3, a × on the one you look at, and + for a new wall. */
  private renderWallTabs(panes: readonly PaneInfo[]): void {
    const bar = byId('wall-tabs');
    const off = this.view !== 'wall' || this.store.boot === null;
    bar.hidden = off;
    if (off) return;
    const pages = this.walls.list;
    const counts = pages.map((w) => this.walls.on(w, panes).length);
    const waits = new Set(waitingOrder(panes).map((p) => this.walls.wallOf(p.id)));
    const current = this.walls.current;
    const sig = `${pages.join(',')}|${current}|${counts.join(',')}|${pages.map((w) => (waits.has(w) ? 1 : 0)).join('')}`;
    if (bar.dataset['sig'] === sig) return;
    bar.dataset['sig'] = sig;
    const tabs = pages.flatMap((w, i) => {
      const n = counts[i] ?? 0;
      const here = w === current;
      const waiting = !here && waits.has(w);
      const tab = h('button', {
        class: 'wall-tab',
        text: String(i + 1),
        title: `Wall ${i + 1}: ${n} tile${n === 1 ? '' : 's'}${waiting ? '; something there waits on you' : ''} (Leader ${i + 1})`,
        attrs: { type: 'button', role: 'tab', 'aria-selected': String(here) },
        data: { waiting: String(waiting) },
        on: { click: () => this.showWallAt(i) },
      });
      if (!here || pages.length < 2) return [tab];
      const heir = this.walls.heir(w);
      const to = heir === null ? 0 : pages.indexOf(heir) + 1;
      const close = h('button', {
        class: 'wall-close',
        text: '×',
        title: n > 0 ? `Close wall ${i + 1}; its ${n} tile${n === 1 ? '' : 's'} move to wall ${to} and keep running` : `Close wall ${i + 1}`,
        attrs: { type: 'button', 'aria-label': `Close wall ${i + 1}` },
        on: { click: () => this.closeWall(w) },
      });
      return [h('span', { class: 'wall-tab-group' }, tab, close)];
    });
    const add = h('button', {
      class: 'wall-tab wall-add',
      text: '+',
      title: pages.length >= MAX_WALLS ? `There are ${MAX_WALLS} walls, the most` : 'New wall (Leader W)',
      attrs: { type: 'button', 'aria-label': 'New wall', disabled: pages.length >= MAX_WALLS },
      on: { click: () => this.newWall() },
    });
    fill(bar, ...tabs, add);
  }

  private renderEmpty(total: number, shown: number, onWall: number): void {
    const empty = byId('empty');
    empty.hidden = shown > 0;
    if (shown > 0) return;
    const blank = this.linkBlank('panes');
    let { title, text } = blank ?? { title: 'Nothing running yet', text: '' };
    let acts = blank === null && total === 0;
    if (this.store.boot !== null && this.view === 'wall' && onWall > 0) {
      title = 'All tiles are hidden';
      text = 'Show them from "+N hidden" in the header.';
    } else if (this.store.boot !== null && total > 0) {
      title = `Wall ${this.walls.index + 1} is empty`;
      text = 'New terminals and agents open here. A tile moves here from its ⋯ menu.';
      acts = true;
    }
    byId('empty-title').textContent = title;
    byId('empty-text').textContent = text;
    byId('empty-text').hidden = text === '';
    byId('empty-acts').hidden = !acts;
  }

  /** The empty state while there is no deck to show, the same on both screens. Null once linked. */
  private linkBlank(what: string): { title: string; text: string } | null {
    if (!this.link) return { title: 'Not linked', text: 'There is no deck to show. Open Cyberspace from the app.' };
    if (this.store.boot === null) {
      return { title: this.link.state === 'down' ? 'Link down' : 'Connecting', text: `The ${what} show up once the app reaches deckd.` };
    }
    return null;
  }

  private tasksBlank(): { title: string; text: string } | null {
    const link = this.linkBlank('tasks');
    if (link) return link;
    if (this.tasksError) return { title: 'Tasks did not load', text: this.tasksError };
    if (!this.store.tasksLoaded) return { title: 'Loading', text: 'Reading the tasks from deckd…' };
    return null;
  }

  // ---- screens ----

  private setScreen(screen: Screen): void {
    if (this.screen === screen) return;
    this.screen = screen;
    const off = screen !== 'workbench';
    const bench = byId('workbench');
    // The Workbench only goes invisible, so its terminals keep their size.
    bench.classList.toggle('is-off', off);
    byId('app').dataset['screen'] = screen;
    for (const [id, on] of [
      ['nav-workbench', screen === 'workbench'],
      ['nav-tasks', screen === 'tasks'],
      ['nav-settings', screen === 'settings'],
    ] as const) {
      const nav = byId(id);
      nav.classList.toggle('is-active', on);
      if (on) nav.setAttribute('aria-current', 'page');
      else nav.removeAttribute('aria-current');
    }
    const active = document.activeElement;
    if (off && active instanceof HTMLElement && bench.contains(active)) active.blur();
    this.tasks.setVisible(screen === 'tasks');
    this.settings.setVisible(screen === 'settings');
    this.render();
  }

  showTasks(): void {
    this.setScreen('tasks');
  }

  /** The Settings screen, on one tab when given. */
  showSettings(tab?: SettingsTab): void {
    if (tab) this.settings.showTab(tab);
    this.setScreen('settings');
  }

  // ---- seen ----

  /** Mark the focused pane seen after it has had focus for 2 s. */
  private scheduleSeen(restart: boolean): void {
    const id = this.focusId;
    const pane = id ? this.store.panes.get(id) : undefined;
    const want = pane?.unseen && document.hasFocus() ? id : null;
    if (!restart && want === this.seenFor) return;
    window.clearTimeout(this.seenTimer);
    this.seenFor = want;
    if (!want) return;
    this.seenTimer = window.setTimeout(() => {
      this.seenFor = null;
      if (this.focusId === want && document.hasFocus()) this.markSeen(want);
    }, SEEN_AFTER_MS);
  }

  markSeen(id: PaneId): void {
    const pane = this.store.panes.get(id);
    if (!pane?.unseen || !this.linked || this.seenSent.has(id)) return;
    this.seenSent.add(id);
    deckCall({ cmd: 'pane_seen', args: { pane: id } }).catch((e: unknown) => {
      this.seenSent.delete(id);
      this.dock.log({ text: `Could not mark ${id} seen: ${errorText(e)}`, level: 'warning' });
    });
  }

  typed(id: PaneId): void {
    this.markSeen(id);
  }

  // ---- tiles and views ----

  refresh(): void {
    this.render();
  }

  select(id: PaneId): void {
    if (this.focusId === id) return;
    this.focusId = id;
    this.inspectWs = null;
    this.render();
  }

  private focusedView() {
    return this.focusId ? this.stage.view(this.focusId) : undefined;
  }

  /** Select a pane and put the keyboard in it; on the Wall, its wall is shown first. */
  private selectAndFocus(id: PaneId): void {
    this.setScreen('workbench');
    if (this.view === 'wall') this.showWallOf(id);
    this.select(id);
    this.focusedView()?.focusInput();
  }

  setTree(tree: Tree): void {
    if (this.view === 'wall') this.wallTrees.set(this.walls.current, tree);
    else if (this.focusKey && !this.zoomed) this.focusTrees.set(this.focusKey, tree);
    this.render();
  }

  startDrag(id: PaneId, e: PointerEvent): void {
    if (this.view === 'focus' && this.zoomed) return;
    this.stage.startDrag(id, e);
  }

  async resume(id: PaneId): Promise<boolean> {
    if (!this.linked) return false;
    try {
      this.store.upsert(parsePaneInfo(await deckCall({ cmd: 'pane_resume', args: { pane: id } })));
      return true;
    } catch (e) {
      this.dock.log({ text: `Could not resume ${id}: ${errorText(e)}`, level: 'error' });
      return false;
    }
  }

  openFocus(id: PaneId): void {
    const pane = this.store.panes.get(id);
    if (!pane) return;
    this.setScreen('workbench');
    this.view = 'focus';
    this.focusKey = workspaceKey(pane);
    this.zoomed = null;
    this.focusId = id;
    this.render();
    this.focusedView()?.focusInput();
  }

  showWall(): void {
    this.setScreen('workbench');
    this.view = 'wall';
    this.zoomed = null;
    // Back from Focus, the Wall shows the wall of the pane you worked in.
    const pane = this.focusId ? this.store.panes.get(this.focusId) : undefined;
    if (pane && !this.hidden.has(pane.id)) this.showWallOf(pane.id);
    this.render();
    // The pane you picked in Focus may be hidden on the Wall; pick another tile of its workspace.
    if (pane && !this.stage.view(pane.id)) {
      const key = workspaceKey(pane);
      const tile = this.walls.on(this.walls.current, wallPanes(this.store.list(), this.hidden)).find((p) => workspaceKey(p) === key);
      if (tile) this.select(tile.id);
    }
  }

  /** Lay the Wall's tiles out again as an even grid, in the order they have now. */
  private tidy(): boolean {
    const tree = this.wallTree;
    if (this.screen !== 'workbench' || this.view !== 'wall' || !tree || isLeaf(tree)) return false;
    const { w, h } = this.stage.size;
    this.wallTrees.set(this.walls.current, tidy(tree, { width: w, height: h, gap: GAP }));
    this.render();
    return true;
  }

  // ---- walls ----

  /** The layout of the wall you look at. */
  private get wallTree(): Tree | null {
    return this.wallTrees.get(this.walls.current) ?? null;
  }

  /** The storage key of the walls: they belong to the place the panes run. */
  private wallStoreKey(): string | null {
    if (!this.info) return null;
    return `${WALLS_KEY}:${this.remote ? (this.info.host ?? 'remote') : 'local'}`;
  }

  /** Read the walls when the place the panes run is known or changed; then give each pane a wall. */
  private settleWalls(panes: readonly PaneInfo[]): void {
    const key = this.wallStoreKey();
    if (key !== null && key !== this.wallsKey) {
      this.wallsKey = key;
      this.walls = Walls.from(this.readWalls(key));
      this.wallTrees.clear();
    }
    // Before deckd's panes are read, the list is empty: forgetting every wall's panes then would lose them.
    if (this.store.boot !== null && this.walls.settle(panes.map((p) => p.id))) this.saveWalls();
  }

  private readWalls(key: string) {
    try {
      const raw = window.localStorage.getItem(key);
      return raw === null ? null : parseWallSave(JSON.parse(raw));
    } catch (e) {
      this.noteOnce(`The saved walls could not be read, so the Wall starts with one: ${errorText(e)}`);
      return null;
    }
  }

  private saveWalls(): void {
    if (this.wallsKey === null) return;
    try {
      window.localStorage.setItem(this.wallsKey, JSON.stringify(this.walls.toJSON()));
    } catch (e) {
      this.noteOnce(`The walls could not be saved: ${errorText(e)}`);
    }
  }

  /** Show the wall in place `index` (from 0), sliding in from the side it is on. */
  private showWallAt(index: number): boolean {
    if (this.walls.list[index] === undefined) return false;
    const from = this.walls.index;
    if (this.walls.show(index)) {
      this.wallChanged(index > from ? 1 : -1);
    } else {
      // The wall is shown already: only leave Focus or another screen for it.
      this.setScreen('workbench');
      this.view = 'wall';
      this.zoomed = null;
      this.render();
    }
    return true;
  }

  private stepWall(delta: number): boolean {
    return this.showWallAt(this.walls.index + delta);
  }

  /** Show the wall a pane is on, when it is another one. */
  private showWallOf(id: PaneId): void {
    const wall = this.walls.wallOf(id);
    const index = wall === undefined ? -1 : this.walls.list.indexOf(wall);
    const from = this.walls.index;
    if (index !== -1 && this.walls.show(index)) {
      this.saveWalls();
      this.slide(index > from ? 1 : -1);
    }
  }

  private newWall(): boolean {
    if (this.walls.add() === null) return false;
    this.wallChanged(1);
    return true;
  }

  /** Close a wall: its tiles move to the wall before it and keep running. */
  private closeWall(wall: WallId): void {
    const n = this.walls.on(wall, this.store.list()).length;
    const place = this.walls.list.indexOf(wall) + 1;
    if (this.walls.close(wall) === null) return;
    this.wallTrees.delete(wall);
    if (n > 0) this.dock.log({ text: `Closed wall ${place}; its ${n} tile${n === 1 ? '' : 's'} moved to wall ${this.walls.index + 1}.` });
    this.wallChanged(-1);
  }

  /** The Wall's `⋯` menu items that move a tile to another wall. */
  moveItems(id: PaneId): MenuItem[] {
    const here = this.walls.wallOf(id);
    const items: MenuItem[] = this.walls.list.flatMap((w, i) => (w === here ? [] : [{ text: `Move to wall ${i + 1}`, click: () => this.moveToWall(id, w) }]));
    if (this.walls.list.length < MAX_WALLS) items.push({ text: 'Move to a new wall', click: () => this.moveToWall(id, null) });
    return items;
  }

  /** Put a tile on another wall; on a new wall it is then shown there. */
  private moveToWall(id: PaneId, wall: WallId | null): void {
    const target = wall ?? this.walls.add();
    if (target === null || !this.walls.move(id, target)) return;
    if (wall === null) {
      this.wallChanged(1);
      this.select(id);
      return;
    }
    if (this.focusId === id) this.focusId = null;
    this.saveWalls();
    this.render();
  }

  /** The wall you look at changed: save, slide, and show it. */
  private wallChanged(dir: 1 | -1): void {
    this.saveWalls();
    this.setScreen('workbench');
    this.view = 'wall';
    this.zoomed = null;
    if (this.focusId && this.walls.wallOf(this.focusId) !== this.walls.current) this.focusId = null;
    this.slide(dir);
    this.render();
  }

  /** A short slide of the stage toward the wall that comes in. */
  private slide(dir: 1 | -1): void {
    const el = this.stage.el;
    el.classList.remove('slide-next', 'slide-prev');
    void el.offsetWidth;
    el.classList.add(dir > 0 ? 'slide-next' : 'slide-prev');
  }

  private onWheel(e: WheelEvent): void {
    if (this.screen !== 'workbench' || this.view !== 'wall' || this.walls.list.length < 2) return;
    if (!Swipe.sideways(e.deltaX, e.deltaY)) {
      this.swipe.feed(e.deltaX, e.deltaY, e.timeStamp);
      return;
    }
    // Keep the sideways swipe from the webview, which could take it as Back.
    e.preventDefault();
    const turn = this.swipe.feed(e.deltaX, e.deltaY, e.timeStamp);
    if (turn !== 0) this.stepWall(turn);
  }

  hide(id: PaneId): void {
    this.hidden.add(id);
    if (this.focusId === id) this.focusId = null;
    this.render();
  }

  unhide(id: PaneId | null): void {
    if (id === null) this.hidden.clear();
    else this.hidden.delete(id);
    this.render();
    if (id) this.selectAndFocus(id);
  }

  toggleZoom(id: PaneId): void {
    if (this.view !== 'focus') return;
    this.zoomed = this.zoomed === id ? null : id;
    this.focusId = id;
    this.render();
    this.focusedView()?.focusInput();
  }

  async closeShell(id: PaneId): Promise<void> {
    const pane = this.store.panes.get(id);
    if (!pane) return;
    if (pane.lamp === 'running' && !(await ask(`The shell "${cleanLine(pane.title, 80)}" is still running. Close it and stop what runs in it?`, 'Close shell', true))) {
      return;
    }
    this.close(id);
  }

  async closePane(id: PaneId): Promise<void> {
    const pane = this.store.panes.get(id);
    if (!pane) return;
    const title = cleanLine(pane.title, 80);
    const ended = paneEnded(pane);
    const question = ended
      ? `Close "${title}"? The pane and its last screen are gone.`
      : `${pane.kind === 'agent' ? 'Stop the agent and close' : 'Close'} "${title}"? Its process stops and the pane is gone.`;
    if (!(await ask(question, pane.kind === 'agent' && !ended ? 'Stop agent' : 'Close pane', true))) return;
    this.close(id);
  }

  private close(id: PaneId): void {
    if (isLocalPane(id)) {
      this.closeLocal(id);
      return;
    }
    deckCall({ cmd: 'pane_close', args: { pane: id } }).catch((e: unknown) => {
      this.dock.log({ text: `Could not close ${id}: ${errorText(e)}`, level: 'error' });
    });
  }

  /** Open a shell in the folder of the pane in focus, then show its workspace. */
  async newShell(): Promise<void> {
    const pane = this.focusId ? this.store.panes.get(this.focusId) : undefined;
    const base = pane ?? (this.focusKey ? workspacePanes(this.store.list(), this.focusKey)[0] : undefined);
    if (base && isLocalPane(base.id)) {
      this.newLaptopTerminal();
      return;
    }
    if (!base || !this.linked) return;
    const title = `shell · ${cleanLine(baseName(base.cwd), 80) || 'folder'}`;
    try {
      const shell = parsePaneInfo(await deckCall(shellRequest({ title, cwd: base.cwd, workspace: base.workspace })));
      this.store.upsert(shell);
      this.openFocus(shell.id);
    } catch (e) {
      this.dock.log({ text: `Could not open a shell: ${errorText(e)}`, level: 'error' });
    }
  }

  /** A laptop terminal ended or was closed: its tile goes. The terminal closes with its tile. */
  closeLocal(id: PaneId, error?: string): void {
    if (error !== undefined) this.dock.log({ text: `The laptop terminal did not start: ${cleanLine(error, 300)}`, level: 'error' });
    if (!isLocalPane(id) || !this.store.panes.delete(id)) return;
    this.hidden.delete(id);
    this.restored.delete(id);
    this.saveLaptopTerms();
    this.render();
  }

  /**
   * A login shell on this laptop, as a tile of this window: no pane in deckd.
   * The shell ends when the app quits; the tile stays and gets a new shell at the next start.
   */
  newLaptopTerminal(): void {
    this.localCount += 1;
    this.started(laptopPane({ id: localPaneId(this.localCount), title: 'laptop', cwd: this.info?.home ?? '~', created: Math.floor(Date.now() / 1000) }));
    this.saveLaptopTerms();
  }

  restoredLocal(id: PaneId): boolean {
    return this.restored.has(id);
  }

  /** Bring back the laptop terminals of the last run, each with a new shell. */
  private restoreLaptopTerms(): void {
    let terms: LaptopTerm[];
    try {
      const raw = window.localStorage.getItem(LAPTOP_KEY);
      terms = raw === null ? [] : parseLaptopTerms(JSON.parse(raw));
    } catch (e) {
      this.noteOnce(`The laptop terminals of the last run could not be read, so they do not open again: ${errorText(e)}`);
      return;
    }
    for (const t of terms) {
      this.store.upsert(laptopPane(t));
      this.restored.add(t.id);
      this.localCount = Math.max(this.localCount, Number(t.id.slice(1)));
    }
  }

  private saveLaptopTerms(): void {
    const terms: LaptopTerm[] = this.store.list().flatMap((p) => (isLocalPane(p.id) ? [{ id: p.id, title: p.title, cwd: p.cwd, created: p.created }] : []));
    try {
      window.localStorage.setItem(LAPTOP_KEY, JSON.stringify(terms));
    } catch (e) {
      this.noteOnce(`The laptop terminals could not be saved: ${errorText(e)}`);
    }
  }

  /** Open a task on the Tasks screen. */
  openTask(id: TaskId): void {
    this.showTasks();
    this.tasks.openTask(id);
  }

  /** Pick the task a pane works for. */
  linkTask(id: PaneId): void {
    const pane = this.store.panes.get(id);
    if (pane) this.taskPick.open(pane);
  }

  /** A shell pane in tmux where the panes run: it keeps running after the app quits, until you close it. */
  async newTerminal(): Promise<void> {
    const host = this.store.host;
    if (!this.linked || !host) return;
    try {
      this.started(parsePaneInfo(await deckCall(shellRequest({ title: 'terminal', cwd: host.home || host.root }))));
    } catch (e) {
      this.dock.log({ text: `Could not open a terminal: ${errorText(e)}`, level: 'error' });
    }
  }

  started(pane: PaneInfo): void {
    this.store.upsert(pane);
    this.hidden.delete(pane.id);
    if (this.view === 'focus' && this.focusKey !== workspaceKey(pane)) this.view = 'wall';
    this.render();
    this.selectAndFocus(pane.id);
  }

  /** Go to a pane: on its wall when it has a tile, else in its workspace's Focus view. */
  private reveal(id: PaneId): void {
    if (this.view === 'wall' && !this.hidden.has(id) && this.walls.wallOf(id) !== undefined) {
      this.selectAndFocus(id);
      return;
    }
    if (this.stage.view(id)) {
      this.selectAndFocus(id);
      return;
    }
    this.openFocus(id);
  }

  private openChip(lamp: ChipLamp): void {
    const panes = this.store.list();
    const id =
      nextWaiting(panes, this.focusId, 1, lamp) ??
      nextInState(panes.filter((p) => p.lamp === lamp), this.focusId);
    if (id) this.reveal(id);
  }

  private nextWaiting(step: number): void {
    const id = nextWaiting(this.store.list(), this.focusId, step);
    if (id) this.reveal(id);
  }

  private moveFocus(dir: Dir): boolean {
    if (this.screen !== 'workbench') return false;
    const boxes = this.stage.boxes;
    const id = this.focusId ? neighbor(boxes, this.focusId, dir) : boxes[0]?.id;
    if (id) this.selectAndFocus(id);
    return true;
  }

  toggleInspector(open = !this.inspector.open): void {
    this.inspector.setOpen(open);
    byId('inspector-btn').setAttribute('aria-pressed', String(open));
    this.render();
  }

  private toggleDock(): void {
    this.dock.setOpen(!this.dock.open);
    if (this.dock.open) {
      this.chat.focus();
      this.warmVoice();
    }
  }

  /** The pending badge: open the dock at the first card that waits. */
  private showWaiting(): void {
    this.dock.setOpen(true);
    this.chat.showWaiting();
    this.warmVoice();
  }

  /**
   * The dock opened: ask deckd for the manager's sign-in. deckd renews a
   * token about to expire now, so the first press of the mic signals the
   * call at once; a missing sign-in shows on the mic.
   */
  private warmVoice(): void {
    if (!this.linked || !voiceSupported() || this.voiceWarming || this.voice.state !== 'off') return;
    if (this.voiceWarmed !== null && performance.now() - this.voiceWarmed < VOICE_WARM_MS) return;
    this.voiceWarming = true;
    deckCall({ cmd: 'manager_login_providers' })
      .then((v) => {
        this.voiceWarmed = performance.now();
        this.chat.setVoiceBlocked(voiceSignedIn(parseLoginProviders(v)) ? null : VOICE_NEEDS_CHATGPT);
      })
      .catch((e: unknown) => this.chat.setVoiceBlocked(cleanLine(errorText(e), 300)))
      .finally(() => {
        this.voiceWarming = false;
      });
  }

  /** The bar's voice button or Leader v: one press of the mic, talk or stop (SPEC 16.4). The dock opens only to show a problem. */
  private talk(): void {
    if (!voiceSupported()) {
      this.chat.setVoiceProblem(VOICE_MISSING);
      this.dock.setOpen(true);
      return;
    }
    if (!this.linked) {
      this.chat.setVoiceProblem('Voice works once the app reaches deckd.');
      this.dock.setOpen(true);
      return;
    }
    this.voice.press();
  }

  // ---- leader ----

  /** Run a leader action. Returns false when it does nothing right now. */
  private runLeader(action: LeaderAction): boolean {
    switch (action) {
      case 'launcher':
        this.launcher.open();
        return true;
      case 'terminal':
        if (!this.linked || !this.store.host) return false;
        void this.newTerminal();
        return true;
      case 'next-waiting':
        this.nextWaiting(1);
        return true;
      case 'previous-waiting':
        this.nextWaiting(-1);
        return true;
      case 'wall-or-focus':
        if (this.view === 'focus') this.showWall();
        else if (this.focusId) this.openFocus(this.focusId);
        else return false;
        return true;
      case 'zoom':
        if (this.view !== 'focus' || !this.focusId) return false;
        this.toggleZoom(this.focusId);
        return true;
      case 'shell':
        if (!this.focusId && !this.focusKey) return false;
        void this.newShell();
        return true;
      case 'move-left':
        return this.moveFocus('left');
      case 'move-down':
        return this.moveFocus('down');
      case 'move-up':
        return this.moveFocus('up');
      case 'move-right':
        return this.moveFocus('right');
      case 'inspector':
        this.toggleInspector();
        return true;
      case 'dock':
        this.toggleDock();
        return true;
      case 'talk':
        this.talk();
        return true;
      case 'wall':
        this.showWall();
        return true;
      case 'tidy':
        return this.tidy();
      case 'wall-next':
        return this.stepWall(1);
      case 'wall-previous':
        return this.stepWall(-1);
      case 'wall-new':
        return this.newWall();
      case 'wall-1':
      case 'wall-2':
      case 'wall-3':
      case 'wall-4':
      case 'wall-5':
      case 'wall-6':
      case 'wall-7':
      case 'wall-8':
      case 'wall-9':
        return this.showWallAt(Number(action.slice(5)) - 1);
      case 'tasks':
        this.showTasks();
        return true;
      case 'settings':
        this.showSettings();
        return true;
      default: {
        const _exhaustive: never = action;
        return _exhaustive;
      }
    }
  }
}

/** The tile of a laptop terminal: a shell of this window, not a deckd pane. */
function laptopPane(t: LaptopTerm): PaneInfo {
  return { ...t, kind: 'shell', lamp: 'running', unseen: false, voice: false };
}

/** The pane after `current` in a list ordered by age, wrapping around. */
function nextInState(panes: PaneInfo[], current: PaneId | null): PaneId | null {
  if (panes.length === 0) return null;
  const sorted = [...panes].sort((a, b) => a.created - b.created);
  const i = sorted.findIndex((p) => p.id === current);
  return sorted[(i + 1) % sorted.length]?.id ?? null;
}
