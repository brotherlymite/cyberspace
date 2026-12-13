// The Tasks screen (SPEC 14.4, 15): the queue strip, the board with its
// filters, the Schedules tab with the usage panel, and the task panel.

import { ask } from './confirm.ts';
import { deckCall, errorText } from './bridge.ts';
import { folderNotice, scanRepos } from './repos.ts';
import type { Activity } from './dock.ts';
import { byId, fill, h, lampEl } from './dom.ts';
import { LAMPS, type Store } from './store.ts';
import { ScheduleDialog, SchedulesView } from './schedules.ts';
import {
  STATUS_WORDS,
  boardColumns,
  checkTaskForm,
  choose,
  dayTime,
  isPlain,
  nextRun,
  progressText,
  shortWhen,
  specGaps,
  taskDraft,
  type BoardFilter,
} from './taskdata.ts';
import { TaskPanel } from './taskpanel.ts';
import { baseName, cleanLine, tildify } from './text.ts';
import {
  TASK_STATUSES,
  type HarnessInfo,
  type PaneId,
  type PaneInfo,
  type ProjectInfo,
  type RepoInfo,
  type ScheduleInfo,
  type StageEvent,
  type TaskId,
  type TaskInfo,
  type TaskStatus,
} from './types.ts';
import { UsagePanel } from './usage.ts';
import { parseHarnessList, parseQueue, parseTaskInfo } from './wire.ts';

/** How far the pointer moves before a press on a card becomes a drag. */
const DRAG_START = 5;

type Tab = 'board' | 'schedules';

export interface TasksHost {
  readonly store: Store;
  readonly home: string | null;
  readonly linked: boolean;
  /** True in remote mode. */
  readonly remote: boolean;
  /** Why there is nothing to show: not linked, loading, or a failed load. Null when the tasks are there. */
  blank(): { title: string; text: string } | null;
  showPane(id: PaneId): void;
  log(entry: Activity): void;
  refresh(): void;
  /** Show the preflight of a repo; resolves to the project once you add it. */
  addProject(repo: string): Promise<ProjectInfo | null>;
}

export class TasksScreen {
  private readonly el = byId('tasks');
  private readonly title = byId('tasks-title');
  private readonly filters = byId('board-filters');
  private readonly query = byId('task-q', HTMLInputElement);
  private readonly labelSel = byId('task-label', HTMLSelectElement);
  private readonly repoSel = byId('task-repo', HTMLSelectElement);
  private readonly cancelledBtn = byId('task-cancelled', HTMLButtonElement);
  private readonly filtersBtn = byId('task-filters', HTMLButtonElement);
  private readonly moreFilters = byId('more-filters');
  private readonly quickForm = byId('quick-add', HTMLFormElement);
  private readonly quickTitle = byId('quick-title', HTMLInputElement);
  private readonly noteEl = byId('tasks-note');
  private readonly noteText = byId('tasks-note-text');
  private readonly boardView = byId('board-view');
  private readonly schedView = byId('schedules-view');
  private readonly queueEl = byId('queue');
  private readonly boardEl = byId('board');
  private readonly empty = byId('tasks-empty');
  private readonly tabBoard = byId('tab-board', HTMLButtonElement);
  private readonly tabSchedules = byId('tab-schedules', HTMLButtonElement);

  private readonly host: TasksHost;
  private readonly panel: TaskPanel;
  private readonly schedules: SchedulesView;
  private readonly dialog: ScheduleDialog;
  private readonly usage: UsagePanel;

  private tab: Tab = 'board';
  private readonly filter: BoardFilter = { text: '', label: '', repo: '', cancelled: false };
  private harnessList: HarnessInfo[] = [];
  private harnessLoad: Promise<void> | null = null;
  private boardSig = '';
  private queueSig = '';
  private filterSig = '';
  /** A card drag is on: the board waits to redraw until it ends. */
  private dragging = false;
  /** Tasks with a move or queue change on the way. */
  private readonly busy = new Set<TaskId>();
  private visible = false;
  private quickBusy = false;
  private timer: number | undefined;

  constructor(host: TasksHost) {
    this.host = host;
    this.panel = new TaskPanel({
      store: host.store,
      get home() {
        return host.home;
      },
      get linked() {
        return host.linked;
      },
      get remote() {
        return host.remote;
      },
      pane: (id) => host.store.panes.get(id),
      showPane: (id) => host.showPane(id),
      harnesses: () => this.harnessList,
      loadHarnesses: () => this.loadHarnesses(true),
      repos: () => this.repos(),
      newSchedule: (task) => this.dialog.open(task, now()),
      move: (task, status) => this.move(task, status),
      closed: () => host.refresh(),
      refresh: () => host.refresh(),
      log: (entry) => host.log(entry),
      addProject: (repo) => host.addProject(repo),
    });
    const views = {
      store: host.store,
      get linked() {
        return host.linked;
      },
      harnessName: (id: string) => this.harnessName(id),
      refresh: () => host.refresh(),
      openTask: (id: TaskId) => this.openTask(id),
      note: (text: string) => this.note(text),
    };
    this.schedules = new SchedulesView(byId('sched-list'), views);
    this.usage = new UsagePanel(byId('usage'), views);
    this.dialog = new ScheduleDialog({
      store: host.store,
      harnessName: (id) => this.harnessName(id),
      created: (s) => this.scheduleMade(s),
    });
    this.tabBoard.addEventListener('click', () => this.setTab('board'));
    this.tabSchedules.addEventListener('click', () => this.setTab('schedules'));
    this.query.addEventListener('input', () => {
      this.filter.text = this.query.value;
      host.refresh();
    });
    this.labelSel.addEventListener('change', () => {
      this.filter.label = this.labelSel.value;
      host.refresh();
    });
    this.repoSel.addEventListener('change', () => {
      this.filter.repo = this.repoSel.value;
      host.refresh();
    });
    this.cancelledBtn.addEventListener('click', () => {
      this.filter.cancelled = !this.filter.cancelled;
      this.cancelledBtn.setAttribute('aria-pressed', String(this.filter.cancelled));
      host.refresh();
    });
    this.filtersBtn.addEventListener('click', () => {
      this.moreFilters.hidden = !this.moreFilters.hidden;
      this.filtersBtn.setAttribute('aria-pressed', String(!this.moreFilters.hidden));
    });
    this.quickForm.addEventListener('submit', (e) => {
      e.preventDefault();
      void this.quickAdd();
    });
    byId('tasks-note-close').addEventListener('click', () => this.note(''));
    this.el.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && this.panel.isOpen && !document.querySelector('dialog[open]')) {
        e.preventDefault();
        void this.panel.requestClose();
      }
    });
  }

  /** Show or hide the screen. Relative times tick while it shows. */
  setVisible(visible: boolean): void {
    if (visible === this.visible) return;
    this.visible = visible;
    this.el.hidden = !visible;
    window.clearInterval(this.timer);
    if (visible) {
      this.timer = window.setInterval(() => this.host.refresh(), 30_000);
      if (this.host.linked) void this.loadHarnesses(false);
    }
  }

  openTask(id: TaskId): void {
    void this.panel.openTask(id);
  }

  /** A `workspace_stage` event from the app core. */
  onStage(e: StageEvent): void {
    this.panel.onStage(e);
  }

  render(): void {
    if (!this.visible) return;
    const t = now();
    const blank = this.host.blank();
    const store = this.host.store;
    this.empty.hidden = blank === null;
    this.boardView.hidden = blank !== null || this.tab !== 'board';
    this.schedView.hidden = blank !== null || this.tab !== 'schedules';
    this.filters.hidden = this.tab !== 'board';
    this.quickTitle.disabled = !this.host.linked || blank !== null;
    if (blank) {
      byId('tasks-empty-title').textContent = blank.title;
      byId('tasks-empty-text').textContent = blank.text;
      this.title.textContent = '';
      if (this.panel.isOpen && !store.tasksLoaded) void this.panel.requestClose();
      return;
    }
    const tasks = [...store.tasks.values()];
    const queued = store.queue.length;
    this.title.textContent = `${tasks.length} task${tasks.length === 1 ? '' : 's'}${queued ? ` · ${queued} queued` : ''}`;
    if (this.tab === 'board') {
      this.renderFilters(tasks);
      this.renderQueue();
      this.renderBoard(t);
    } else {
      this.schedules.render(t);
      this.usage.render(t);
    }
    this.panel.render(t);
  }

  private setTab(tab: Tab): void {
    this.tab = tab;
    this.tabBoard.classList.toggle('is-active', tab === 'board');
    this.tabSchedules.classList.toggle('is-active', tab === 'schedules');
    this.tabBoard.setAttribute('aria-selected', String(tab === 'board'));
    this.tabSchedules.setAttribute('aria-selected', String(tab === 'schedules'));
    this.host.refresh();
  }

  /** Show deckd's error text above the board; '' hides it. */
  note(text: string): void {
    this.noteText.textContent = text;
    this.noteEl.hidden = text === '';
  }

  // ---- data the panel and the views need ----

  private async loadHarnesses(again: boolean): Promise<void> {
    if (this.harnessLoad && !again) return this.harnessLoad;
    this.harnessLoad = (async () => {
      try {
        this.harnessList = parseHarnessList(await deckCall({ cmd: 'harness_list' }));
      } catch (e) {
        this.note(`Could not list harnesses: ${cleanLine(errorText(e), 300)}`);
      }
      this.host.refresh();
    })();
    return this.harnessLoad;
  }

  private harnessName(id: string): string {
    return this.harnessList.find((x) => x.id === id)?.name ?? id;
  }

  private async repos(): Promise<RepoInfo[]> {
    try {
      const scan = await scanRepos();
      if (scan.unavailable.length) this.note(folderNotice(scan.unavailable));
      return scan.repos;
    } catch (e) {
      this.note(`Could not list repos: ${cleanLine(errorText(e), 300)}`);
      return [];
    }
  }

  private scheduleMade(s: ScheduleInfo): void {
    this.host.store.schedules.set(s.id, s);
    this.host.log({ text: `New schedule ${s.id} for ${s.task}` });
    this.host.refresh();
  }

  /** Add a plain task from its title alone: Enter, and it is on the board in Backlog. */
  private async quickAdd(): Promise<void> {
    const title = this.quickTitle.value.trim();
    if (!title || !this.host.linked || this.quickBusy) return;
    const checked = checkTaskForm({ title, spec: '', priority: 'normal', labels: '', repo: '', scope: '', steps: [] });
    if (!checked.ok) {
      this.note(checked.error);
      return;
    }
    this.quickBusy = true;
    try {
      const made = parseTaskInfo(await deckCall({ cmd: 'task_create', args: taskDraft(checked.value, 'backlog') }));
      this.host.store.upsertTask(made);
      this.quickTitle.value = '';
      this.note('');
    } catch (e) {
      this.note(`Could not add the task: ${cleanLine(errorText(e), 300)}`);
    } finally {
      this.quickBusy = false;
      this.host.refresh();
    }
  }

  // ---- moves and the queue ----

  /** Move a task to another column. Resolves to deckd's error text, or null when it moved. */
  async move(task: TaskInfo, status: TaskStatus): Promise<string | null> {
    if (task.status === status) return null;
    // The spec check is for agent work; a plain to-do has no spec to fill in.
    if (status === 'ready' && task.steps.length > 0) {
      const gaps = specGaps(task.spec);
      const text = `The ${gaps.join(' and the ')} of ${task.id}'s spec ${gaps.length > 1 ? 'are' : 'is'} empty. Move it to Ready anyway?`;
      if (gaps.length && !(await ask(text, 'Move to Ready'))) return null;
    }
    this.busy.add(task.id);
    this.host.refresh();
    try {
      this.host.store.upsertTask(parseTaskInfo(await deckCall({ cmd: 'task_move', args: { task: task.id, status } })));
      this.note('');
      return null;
    } catch (e) {
      const text = `Could not move ${task.id} to ${STATUS_WORDS[status]}: ${cleanLine(errorText(e), 300)}`;
      this.note(text);
      return text;
    } finally {
      this.busy.delete(task.id);
      this.host.refresh();
    }
  }

  private async queueCall(id: TaskId, what: string, req: { cmd: 'queue_move'; args: { task: TaskId; rank: number } } | { cmd: 'queue_remove'; args: { task: TaskId } }): Promise<void> {
    this.busy.add(id);
    this.host.refresh();
    try {
      this.host.store.queue = parseQueue(await deckCall(req));
    } catch (e) {
      this.note(`Could not ${what} ${id}: ${cleanLine(errorText(e), 300)}`);
    } finally {
      this.busy.delete(id);
      this.host.refresh();
    }
  }

  // ---- drawing ----

  private renderFilters(tasks: readonly TaskInfo[]): void {
    const labels = [...new Set(tasks.flatMap((t) => t.labels))].sort();
    const repos = [...new Set(tasks.flatMap((t) => (t.repo ? [t.repo] : [])))].sort((a, b) => baseName(a).localeCompare(baseName(b)));
    const sig = JSON.stringify([labels, repos]);
    if (sig === this.filterSig) return;
    this.filterSig = sig;
    if (this.filter.label && !labels.includes(this.filter.label)) this.filter.label = '';
    if (this.filter.repo && !repos.includes(this.filter.repo)) this.filter.repo = '';
    fill(
      this.labelSel,
      h('option', { text: 'All labels', attrs: { value: '' } }),
      labels.map((l) => h('option', { text: `#${cleanLine(l, 32)}`, attrs: { value: l } })),
    );
    this.labelSel.value = this.filter.label;
    fill(
      this.repoSel,
      h('option', { text: 'All repos', attrs: { value: '' } }),
      repos.map((r) => h('option', { text: cleanLine(baseName(r), 60), title: tildify(r, this.host.home), attrs: { value: r } })),
    );
    this.repoSel.value = this.filter.repo;
  }

  private renderQueue(): void {
    const store = this.host.store;
    const order = store.queue;
    const tasks = order.map((id) => store.tasks.get(id));
    const sig = JSON.stringify([order, tasks.map((t) => t && [t.title, t.status]), [...this.busy], this.host.linked]);
    if (sig === this.queueSig) return;
    this.queueSig = sig;
    const off = !this.host.linked;
    this.queueEl.hidden = order.length === 0;
    fill(
      this.queueEl,
      h('span', { class: 'micro queue-label', title: 'Runs one task at a time', text: `Queue · ${order.length}` }),
      order.length === 0
        ? null
        : h(
            'ol',
            { class: 'queue-list' },
            order.map((id, i) => {
              const t = store.tasks.get(id);
              const busy = off || this.busy.has(id);
              return h(
                'li',
                { class: 'qitem', data: { status: t?.status ?? 'ready' } },
                h('span', { class: 'qrank', text: `#${i + 1}` }),
                h('button', {
                  class: 'link-btn qtitle',
                  text: t ? `${id} · ${cleanLine(t.title, 60)}` : id,
                  title: 'Open the task',
                  attrs: { type: 'button' },
                  on: { click: () => this.openTask(id) },
                }),
                h('button', {
                  class: 'icon-btn step-btn',
                  text: '↑',
                  title: 'Run earlier',
                  attrs: { type: 'button', 'aria-label': `Move ${id} up`, disabled: busy || i === 0 },
                  on: { click: () => void this.queueCall(id, 'move', { cmd: 'queue_move', args: { task: id, rank: i - 1 } }) },
                }),
                h('button', {
                  class: 'icon-btn step-btn',
                  text: '↓',
                  title: 'Run later',
                  attrs: { type: 'button', 'aria-label': `Move ${id} down`, disabled: busy || i === order.length - 1 },
                  on: { click: () => void this.queueCall(id, 'move', { cmd: 'queue_move', args: { task: id, rank: i + 1 } }) },
                }),
                h('button', {
                  class: 'icon-btn step-btn',
                  text: '×',
                  title: 'Remove from the queue',
                  attrs: { type: 'button', 'aria-label': `Remove ${id} from the queue`, disabled: busy },
                  on: { click: () => void this.queueCall(id, 'remove', { cmd: 'queue_remove', args: { task: id } }) },
                }),
              );
            }),
          ),
    );
  }

  private renderBoard(t: number): void {
    if (this.dragging) return;
    const store = this.host.store;
    const cols = boardColumns(store.tasks.values(), store.queue, this.filter);
    const schedules = [...store.schedules.values()];
    const panesOf = (task: TaskInfo): PaneInfo[] =>
      task.steps.flatMap((s) => {
        const p = s.state.pane ? store.panes.get(s.state.pane) : undefined;
        return p ? [p] : [];
      });
    const cards = [...cols.values()].flat();
    const sig = JSON.stringify([
      [...cols].map(([s, list]) => [s, list.map((c) => c.id)]),
      cards,
      cards.map((c) => [nextRun(schedules, c.id), panesOf(c).map((p) => [p.id, p.lamp, p.unseen])]),
      store.queue,
      [...this.busy],
      this.panel.taskId,
      this.panel.isOpen,
      Math.floor(t / 60),
    ]);
    if (sig === this.boardSig) return;
    this.boardSig = sig;
    fill(
      this.boardEl,
      [...cols].map(([status, list]) =>
        h(
          'section',
          { class: 'col', data: { status }, attrs: { 'aria-label': STATUS_WORDS[status] } },
          h(
            'div',
            { class: 'col-head' },
            h('span', { class: 'col-mark', data: { status }, attrs: { 'aria-hidden': 'true' } }),
            h('span', { class: 'micro col-name', text: STATUS_WORDS[status] }),
            h('span', { class: 'col-count', text: String(list.length) }),
          ),
          h(
            'div',
            { class: 'col-body' },
            list.map((task) => this.card(task, panesOf(task), nextRun(schedules, task.id), t)),
          ),
        ),
      ),
    );
  }

  private card(task: TaskInfo, panes: readonly PaneInfo[], next: number | undefined, t: number): HTMLElement {
    const rank = this.host.store.queue.indexOf(task.id);
    const selected = this.panel.isOpen && this.panel.taskId === task.id;
    const needsYou = panes.some((p) => p.lamp === 'needs_you');
    const plain = isPlain(task);
    const done = task.status === 'done';
    // One status line: the id, then only what is worth a look.
    const blocked = task.status === 'blocked' && task.blocked ? cleanLine(task.blocked, 200) : '';
    const bits = [
      task.priority === 'high' ? '▲ high' : task.priority === 'low' ? '▽ low' : '',
      rank >= 0 ? `#${rank + 1} in queue` : '',
      blocked || cleanLine(progressText(task), 80),
      next === undefined ? '' : shortWhen(next, t),
    ].filter(Boolean);
    const check = plain
      ? h('input', {
          class: 'card-check',
          attrs: { type: 'checkbox', 'aria-label': done ? `Open ${task.id} again` : `Mark ${task.id} done`, title: done ? 'Open again' : 'Mark done', disabled: !this.host.linked || this.busy.has(task.id) },
        })
      : null;
    if (check) {
      check.checked = done;
      // A press on the box is not a press on the card: no drag, no panel.
      check.addEventListener('pointerdown', (e) => e.stopPropagation());
      check.addEventListener('click', (e) => e.stopPropagation());
      check.addEventListener('change', () => void this.move(task, check.checked ? 'done' : 'backlog'));
    }
    const el = h(
      'article',
      {
        class: `card${selected ? ' is-selected' : ''}${this.busy.has(task.id) ? ' is-busy' : ''}${needsYou ? ' needs-you' : ''}`,
        data: { status: task.status, priority: task.priority, plain: String(plain) },
        attrs: { tabindex: 0, role: 'button', 'aria-label': `${task.id} ${cleanLine(task.title, 120)}` },
      },
      h(
        'div',
        { class: 'card-top' },
        check,
        h('div', { class: 'card-title', text: cleanLine(task.title, 200) }),
        panes.map((p) => (p.kind === 'agent' ? h('span', { class: 'card-lamp', title: `${p.id}: ${LAMPS[p.lamp].word}` }, lampEl(p.lamp)) : null)),
      ),
      h(
        'div',
        { class: `card-line${blocked ? ' is-blocked' : ''}`, title: [task.repo ? tildify(task.repo, this.host.home) : '', next === undefined ? '' : `Next run ${dayTime(next, t)}`, blocked].filter(Boolean).join(' · ') },
        h('span', { class: 'card-id', text: task.id }),
        bits.length ? h('span', { class: 'card-bits', text: bits.join(' · ') }) : null,
      ),
      labelRow(task.labels),
    );
    el.addEventListener('pointerdown', (e) => this.press(task, el, e));
    el.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        this.openTask(task.id);
      }
    });
    return el;
  }

  /** A press on a card: a click opens the panel, a drag moves it to the column it is let go over. */
  private press(task: TaskInfo, card: HTMLElement, e: PointerEvent): void {
    if (e.button !== 0) return;
    const startX = e.clientX;
    const startY = e.clientY;
    let ghost: HTMLElement | null = null;
    let over: HTMLElement | null = null;
    let target: TaskStatus | null = null;
    card.setPointerCapture(e.pointerId);

    const onMove = (ev: PointerEvent): void => {
      if (!ghost) {
        if (Math.hypot(ev.clientX - startX, ev.clientY - startY) < DRAG_START) return;
        ghost = h('div', { class: 'drag-ghost', text: `${task.id} · ${cleanLine(task.title, 60)}` });
        document.body.append(ghost);
        this.dragging = true;
        this.boardEl.classList.add('is-dragging');
        card.classList.add('is-dragged');
      }
      ghost.style.left = `${ev.clientX + 12}px`;
      ghost.style.top = `${ev.clientY + 12}px`;
      const col = document.elementFromPoint(ev.clientX, ev.clientY)?.closest('.col');
      const next = col instanceof HTMLElement && this.boardEl.contains(col) ? col : null;
      if (next !== over) {
        over?.classList.remove('is-over');
        over = next;
        target = choose(TASK_STATUSES, over?.dataset['status'] ?? '') ?? null;
        if (over && target !== task.status) over.classList.add('is-over');
      }
    };
    const onUp = (): void => {
      if (!ghost) {
        this.openTask(task.id);
        return;
      }
      if (target && target !== task.status) void this.move(task, target);
    };
    const onEnd = (): void => {
      card.removeEventListener('pointermove', onMove);
      card.removeEventListener('pointerup', onUp);
      card.removeEventListener('lostpointercapture', onEnd);
      ghost?.remove();
      over?.classList.remove('is-over');
      card.classList.remove('is-dragged');
      this.boardEl.classList.remove('is-dragging');
      if (this.dragging) {
        this.dragging = false;
        this.boardSig = '';
        this.host.refresh();
      }
    };
    card.addEventListener('pointermove', onMove);
    card.addEventListener('pointerup', onUp);
    card.addEventListener('lostpointercapture', onEnd);
  }
}

function now(): number {
  return Math.floor(Date.now() / 1000);
}

/** The most labels a card shows; the rest is a count. */
const CARD_LABELS = 4;

/** A task's labels under its status line, or nothing when it has none. */
function labelRow(labels: readonly string[]): HTMLElement | null {
  if (labels.length === 0) return null;
  const shown = labels.slice(0, CARD_LABELS).map((l) => cleanLine(l, 32));
  const more = labels.length - shown.length;
  return h(
    'div',
    { class: 'card-labels', attrs: { title: labels.map((l) => `#${cleanLine(l, 32)}`).join(' ') } },
    shown.map((l) => h('span', { class: 'card-label', text: `#${l}` })),
    more > 0 ? h('span', { class: 'card-label is-more', text: `+${more}` }) : null,
  );
}
