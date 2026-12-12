// Link a pane to a task from the Workbench: a small picker over the task
// list, with "New task: …" to make one from what you typed.

import { deckCall, errorText } from './bridge.ts';
import { byId, fill, h } from './dom.ts';
import { fuzzyFilter } from './fuzzy.ts';
import type { Store } from './store.ts';
import { checkTaskForm, STATUS_WORDS, taskDraft } from './taskdata.ts';
import { cleanLine } from './text.ts';
import type { PaneInfo, TaskId } from './types.ts';
import { parsePaneInfo, parseTaskInfo } from './wire.ts';

export interface TaskPickHost {
  readonly store: Store;
  readonly linked: boolean;
  refresh(): void;
}

/** One line of the list: a task to link, a new task, or unlink. */
type Choice = { kind: 'task'; id: TaskId; name: string; path: string } | { kind: 'new'; title: string } | { kind: 'unlink' };

const MAX_LIST = 40;

export class TaskPicker {
  private readonly dialog = byId('task-pick', HTMLDialogElement);
  private readonly query = byId('pick-q', HTMLInputElement);
  private readonly list = byId('pick-list', HTMLUListElement);
  private readonly error = byId('pick-error');
  private readonly host: TaskPickHost;
  private pane: PaneInfo | null = null;
  private shown: Choice[] = [];
  private index = 0;
  private busy = false;

  constructor(host: TaskPickHost) {
    this.host = host;
    this.query.addEventListener('input', () => {
      this.index = 0;
      this.draw();
    });
    this.query.addEventListener('keydown', (e) => {
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        const n = this.shown.length;
        if (n) this.index = (this.index + (e.key === 'ArrowDown' ? 1 : -1) + n) % n;
        this.draw();
      }
    });
    byId('pick-form', HTMLFormElement).addEventListener('submit', (e) => {
      e.preventDefault();
      const c = this.shown[this.index];
      if (c) void this.pick(c);
    });
    byId('pick-close').addEventListener('click', () => this.dialog.close());
    this.dialog.addEventListener('cancel', (e) => {
      if (this.busy) e.preventDefault();
    });
  }

  open(pane: PaneInfo): void {
    if (this.dialog.open || !this.host.linked) return;
    this.pane = pane;
    this.query.value = '';
    this.error.textContent = '';
    this.index = 0;
    byId('pick-title').textContent = `Link ${cleanLine(pane.title, 60)} to a task`;
    this.draw();
    this.dialog.showModal();
    this.query.focus();
  }

  private choices(): Choice[] {
    const q = this.query.value.trim();
    const tasks = [...this.host.store.tasks.values()]
      .filter((t) => t.status !== 'cancelled' && t.id !== this.pane?.task)
      .sort((a, b) => b.updated - a.updated)
      .map((t): Choice & { kind: 'task' } => ({ kind: 'task', id: t.id, name: cleanLine(t.title, 120), path: t.id }));
    const found: Choice[] = fuzzyFilter(tasks, q).slice(0, MAX_LIST);
    const exact = tasks.some((t) => t.name.toLowerCase() === q.toLowerCase());
    const out: Choice[] = q && !exact ? [...found, { kind: 'new', title: q }] : found;
    if (this.pane?.task) out.push({ kind: 'unlink' });
    return out;
  }

  private draw(): void {
    this.shown = this.choices();
    if (this.index >= this.shown.length) this.index = 0;
    const store = this.host.store;
    fill(
      this.list,
      this.shown.length === 0 ? h('li', { class: 'pick-none', text: 'No tasks yet. Type a title to make one.' }) : null,
      this.shown.map((c, i) => {
        let main: string;
        let side = '';
        switch (c.kind) {
          case 'task': {
            const t = store.tasks.get(c.id);
            main = c.name;
            side = t ? `${c.id} · ${STATUS_WORDS[t.status]}` : c.id;
            break;
          }
          case 'new':
            main = `New task: ${cleanLine(c.title, 120)}`;
            break;
          case 'unlink':
            main = `Unlink from ${this.pane?.task ?? ''}`;
            break;
          default: {
            const _exhaustive: never = c;
            return _exhaustive;
          }
        }
        return h(
          'li',
          {
            class: `repo pick-item${i === this.index ? ' is-selected' : ''}`,
            data: { kind: c.kind },
            attrs: { role: 'option', 'aria-selected': String(i === this.index) },
            on: { click: () => void this.pick(c) },
          },
          h('span', { class: 'repo-name', text: main }),
          h('span', { class: 'repo-path', text: side }),
        );
      }),
    );
    this.list.querySelector('.is-selected')?.scrollIntoView({ block: 'nearest' });
  }

  private async pick(c: Choice): Promise<void> {
    const pane = this.pane;
    if (!pane || this.busy) return;
    this.busy = true;
    this.error.textContent = '';
    try {
      let task: TaskId | null = null;
      if (c.kind === 'task') {
        task = c.id;
      } else if (c.kind === 'new') {
        const checked = checkTaskForm({ title: c.title, spec: '', priority: 'normal', labels: '', repo: '', scope: '', steps: [] });
        if (!checked.ok) {
          this.error.textContent = checked.error;
          return;
        }
        const made = parseTaskInfo(await deckCall({ cmd: 'task_create', args: taskDraft(checked.value, 'backlog') }));
        this.host.store.upsertTask(made);
        task = made.id;
      }
      this.host.store.upsert(parsePaneInfo(await deckCall({ cmd: 'pane_task', args: { pane: pane.id, task } })));
      this.dialog.close();
    } catch (e) {
      this.error.textContent = cleanLine(errorText(e), 300);
    } finally {
      this.busy = false;
      this.host.refresh();
    }
  }
}
