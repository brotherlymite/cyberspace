// The task panel (SPEC 14.4). A plain to-do shows its title, notes and a
// Done button. Agent work (repo, steps, workspace, schedules) waits behind
// one fold, open when the task already has some.

import { stageChip, stageRows } from './badges.ts';
import { ask } from './confirm.ts';
import { deckCall, errorText, invoke } from './bridge.ts';
import type { Activity } from './dock.ts';
import { byId, fill, h, lampEl, type Child } from './dom.ts';
import { LAMPS, type Store } from './store.ts';
import {
  ACTOR_WORDS,
  PLACEHOLDERS,
  SPEC_TEMPLATE,
  STATUS_WORDS,
  STEP_WORDS,
  checkTaskForm,
  choose,
  currentStep,
  dayTime,
  isPlain,
  newStepForm,
  scheduleSummary,
  specOf,
  stepForm,
  taskPatch,
  withMode,
  type StepForm,
} from './taskdata.ts';
import { baseName, cleanBlock, cleanLine, isSlug, MAX_SLUG, slugify, stamp, tildify } from './text.ts';
import { fold, moreButton, type MenuItem } from './ui.ts';
import {
  GATES,
  PERMISSION_LEVELS,
  PRIORITIES,
  STEP_MODES,
  type HarnessInfo,
  type HistoryEntry,
  type PaneId,
  type PaneInfo,
  type PermissionLevel,
  type Place,
  type ProjectId,
  type ProjectInfo,
  type RepoInfo,
  type RepoStatus,
  type Request,
  type ScheduleInfo,
  type StageEvent,
  type TaskId,
  type TaskInfo,
  type TaskStatus,
} from './types.ts';
import { parseHistory, parsePaneInfo, parseProjectInfo, parseQueue, parseRepoStatus, parseTaskInfo, parseWorkspaceInfo } from './wire.ts';

export interface PanelHost {
  readonly store: Store;
  readonly home: string | null;
  readonly linked: boolean;
  /** True in remote mode: workspaces live on the host. */
  readonly remote: boolean;
  pane(id: PaneId): PaneInfo | undefined;
  showPane(id: PaneId): void;
  harnesses(): readonly HarnessInfo[];
  loadHarnesses(): Promise<void>;
  repos(): Promise<RepoInfo[]>;
  newSchedule(task: TaskInfo): void;
  /** Move a task on the board; resolves to deckd's error text, or null. */
  move(task: TaskInfo, status: TaskStatus): Promise<string | null>;
  /** The panel closed. */
  closed(): void;
  refresh(): void;
  log(entry: Activity): void;
  /** Show the preflight of a repo; resolves to the project once you add it. */
  addProject(repo: string): Promise<ProjectInfo | null>;
}

interface Fields {
  title: HTMLInputElement;
  priority: HTMLSelectElement;
  labels: HTMLInputElement;
  repo: HTMLSelectElement;
  scope: HTMLTextAreaElement;
  spec: HTMLTextAreaElement;
}

/** "Prepare workspace" in progress: git status of the repo and the place you pick (SPEC 10.4). */
interface Prep {
  status: RepoStatus | null;
  place: Place['kind'];
  /** New worktree: the branch or commit to start from, the slug of `cd/<slug>`, and whether your changes come along. */
  from: string;
  slug: string;
  bring: boolean;
  /** Existing worktree: its folder. */
  folder: string;
  note: string;
  /** The project `workspace_start` runs for, while it runs, and its stage events. */
  running: ProjectId | null;
  events: StageEvent[];
}

const PRIORITY_WORDS: Record<(typeof PRIORITIES)[number], string> = { high: 'High', normal: 'Normal', low: 'Low' };
const PERMISSION_WORDS: Record<PermissionLevel | '', string> = {
  '': 'host default',
  normal: 'normal: asks first',
  auto: 'auto: safe actions',
  skip: 'skip: never asks',
};
const MAX_NOTE_BYTES = 4096;

function section(title: string, ...children: Child[]): HTMLElement {
  return h('section', { class: 'tp-sec' }, h('div', { class: 'micro tp-sec-head', text: title }), ...children);
}

function field(label: string, control: HTMLElement, wide = false): HTMLElement {
  return h('label', { class: wide ? 'field tp-wide' : 'field' }, h('span', { class: 'micro', text: label }), control);
}

function select(options: readonly (readonly [string, string])[], value: string, label: string, onChange: () => void): HTMLSelectElement {
  const el = h(
    'select',
    { class: 'input', attrs: { 'aria-label': label }, on: { change: onChange } },
    options.map(([v, text]) => h('option', { text, attrs: { value: v } })),
  );
  el.value = value;
  return el;
}

/** The fields you edit, as one string, to see whether deckd changed them. */
function editable(t: TaskInfo): string {
  return JSON.stringify([t.title, t.spec, t.priority, t.labels, t.repo ?? null, t.scope, t.steps.map(specOf)]);
}

export class TaskPanel {
  private readonly el = byId('task-panel');
  private readonly host: PanelHost;
  private readonly idEl = h('span', { class: 'card-id tp-id' });
  private readonly statusEl = h('span', { class: 'status-chip' });
  private readonly menuSlot = h('span', { class: 'tp-menu' });
  /** The blocked reason and the one main action. */
  private readonly topEl = h('div', { class: 'tp-live' });
  /** Title and notes. */
  private readonly mainEl = h('div', { class: 'tp-form' });
  /** Panes linked to the task. */
  private readonly panesEl = h('div', { class: 'tp-panes' });
  private readonly agentHead = h('span', { class: 'tp-agent-head' });
  private readonly agentForm = h('div', { class: 'tp-form' });
  private readonly agentLive = h('div', { class: 'tp-live' });
  /** Repo, steps, workspace, schedules: one fold, open when the task has agent work. */
  private readonly agentFold = h('details', { class: 'fold tp-agent' }, h('summary', { class: 'fold-head' }, this.agentHead), h('div', { class: 'fold-body' }, this.agentForm, this.agentLive));
  private readonly stepsEl = h('div', { class: 'steps-ed' });
  private readonly lockNote = h('p', { class: 'tp-hint', text: 'Steps are locked while one runs.' });
  private readonly historyHead = h('span', { text: 'History' });
  private readonly historyFold: HTMLDetailsElement;
  private readonly historyList = h('ol', { class: 'history' });
  private readonly noteInput = h('input', { class: 'input', attrs: { maxlength: 4000, placeholder: 'Add a note', 'aria-label': 'Note' } });
  private readonly staleEl = h('p', { class: 'tp-hint', text: 'Changed in deckd meanwhile. Save writes only your fields.' });
  private readonly errorEl = h('p', { class: 'tp-error', attrs: { role: 'alert' } });
  private readonly revertBtn = h('button', { class: 'btn btn-ghost', text: 'Revert', attrs: { type: 'button' } });
  private readonly saveBtn = h('button', { class: 'btn btn-primary', attrs: { type: 'button' } });
  private readonly buttonsEl = h('div', { class: 'tp-buttons' }, this.revertBtn, this.saveBtn);

  /** The task shown while open. */
  taskId: TaskId | null = null;
  private open = false;
  /** The version of the task the form was filled from. */
  private base: TaskInfo | null = null;
  private fields: Fields | null = null;
  private steps: StepForm[] = [];
  /** The step whose editor is open, or null. */
  private openStep: number | null = null;
  private dirty = false;
  private stale = false;
  private busy = false;
  private error = '';
  private prep: Prep | null = null;
  private history: HistoryEntry[] = [];
  private historyText = '';
  private historyStamp: number | null = null;
  private readonly openResults = new Set<number>();
  private liveSig = '';
  private listSeq = 0;
  private now = 0;

  constructor(host: PanelHost) {
    this.host = host;
    this.historyFold = h(
      'details',
      { class: 'fold tp-history' },
      h('summary', { class: 'fold-head' }, this.historyHead),
      h('div', { class: 'fold-body' }, h('div', { class: 'tp-row note-row' }, this.noteInput), this.historyList),
    );
    this.noteInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        void this.addNote();
      }
    });
    this.revertBtn.addEventListener('click', () => void this.revert());
    this.saveBtn.addEventListener('click', () => void this.save());
    this.el.replaceChildren(
      h(
        'div',
        { class: 'panel-head' },
        h('span', { class: 'tp-head' }, this.statusEl, this.idEl),
        h(
          'span',
          { class: 'tp-head-acts' },
          this.menuSlot,
          h('button', {
            class: 'icon-btn',
            text: '×',
            title: 'Close (Esc)',
            attrs: { type: 'button', 'aria-label': 'Close the task' },
            on: { click: () => void this.requestClose() },
          }),
        ),
      ),
      h('div', { class: 'tp-body' }, this.mainEl, this.topEl, this.panesEl, this.agentFold, this.historyFold),
      h('div', { class: 'tp-foot' }, this.staleEl, this.errorEl, this.buttonsEl),
    );
  }

  get isOpen(): boolean {
    return this.open;
  }

  /** Open a task. Asks first when the open one has unsaved changes. */
  async openTask(id: TaskId): Promise<void> {
    if (this.open && this.taskId === id) return;
    const task = this.host.store.tasks.get(id);
    if (!task || !(await this.dropChanges())) return;
    this.show(task);
  }

  /** Close, asking first when there are unsaved changes. */
  async requestClose(): Promise<void> {
    if (await this.dropChanges()) this.hide();
  }

  private async dropChanges(): Promise<boolean> {
    if (!this.open || !this.dirty) return true;
    return ask(`Drop your changes to ${this.taskId ?? 'the task'}?`, 'Drop changes', true);
  }

  private show(task: TaskInfo): void {
    this.open = true;
    this.taskId = task.id;
    this.error = '';
    this.prep = null;
    this.openStep = null;
    this.history = [];
    this.historyText = '';
    this.historyStamp = null;
    this.openResults.clear();
    this.liveSig = '';
    this.el.hidden = false;
    const schedules = [...this.host.store.schedules.values()].some((s) => s.task === task.id);
    this.agentFold.open = !isPlain(task) || schedules || task.scope.length > 0 || task.labels.length > 0 || task.priority !== 'normal';
    this.historyFold.open = false;
    this.fillForm(task);
    void this.host.loadHarnesses().then(() => {
      // The step editors need the harness list; keep what you type in focus.
      if (this.open && !this.stepsEl.contains(document.activeElement)) this.renderSteps();
    });
    this.host.refresh();
  }

  private hide(): void {
    this.open = false;
    this.taskId = null;
    this.base = null;
    this.fields = null;
    this.dirty = false;
    this.prep = null;
    this.el.hidden = true;
    this.host.closed();
  }

  /** Called on every render of the Tasks screen. */
  render(now: number): void {
    if (!this.open) return;
    this.now = now;
    const task = this.taskId ? this.host.store.tasks.get(this.taskId) : undefined;
    if (!task) {
      // Archived, here or elsewhere.
      this.hide();
      return;
    }
    if (this.base !== task) {
      const changed = this.base === null || editable(task) !== editable(this.base);
      if (!this.dirty) {
        if (changed) this.fillForm(task);
        else this.base = task;
      } else if (changed) {
        this.stale = true;
      }
    }
    this.idEl.textContent = task.id;
    this.statusEl.dataset['status'] = task.status;
    this.statusEl.textContent = STATUS_WORDS[task.status];
    this.lockNote.hidden = task.status !== 'running';
    const steps = task.steps.length;
    this.agentHead.textContent = isPlain(task)
      ? 'Add agent work'
      : ['Agent work', steps ? `${steps} step${steps === 1 ? '' : 's'}` : '', task.repo ? cleanLine(baseName(task.repo), 40) : ''].filter(Boolean).join(' · ');
    this.renderLive(task);
    if (task.updated !== this.historyStamp) {
      this.historyStamp = task.updated;
      void this.loadHistory(task.id);
    }
    this.noteInput.disabled = !this.host.linked;
    this.updateFoot();
  }

  // ---- form ----

  private markDirty(): void {
    if (this.dirty) return;
    this.dirty = true;
    this.updateFoot();
  }

  private fillForm(task: TaskInfo): void {
    this.base = task;
    this.dirty = false;
    this.stale = false;
    this.steps = task.steps.map(stepForm);
    const mark = (): void => this.markDirty();
    const title = h('input', {
      class: 'input tp-title',
      attrs: { maxlength: 200, spellcheck: 'true', placeholder: 'What should be done', 'aria-label': 'Title' },
      on: { input: mark },
    });
    title.value = task.title;
    const spec = h('textarea', {
      class: 'input tp-text tp-spec',
      attrs: { rows: 5, spellcheck: 'true', placeholder: 'Notes', 'aria-label': 'Notes' },
      on: { input: mark },
    });
    spec.value = task.spec;
    const priority = select(
      PRIORITIES.map((p) => [p, PRIORITY_WORDS[p]] as const),
      task.priority,
      'Priority',
      mark,
    );
    const labels = h('input', {
      class: 'input',
      attrs: { spellcheck: 'false', placeholder: 'ui, api', 'aria-label': 'Labels' },
      on: { input: mark },
    });
    labels.value = task.labels.join(', ');
    const repoSel = select([['', 'No repo']], '', 'Repo', () => {
      mark();
      this.renderLiveNow();
    });
    this.setRepoOptions(repoSel, [], task.repo ?? '');
    const scope = h('textarea', {
      class: 'input tp-text',
      attrs: { rows: 2, spellcheck: 'false', placeholder: 'src/api/** (empty: the whole repo)', 'aria-label': 'Scope' },
      on: { input: mark },
    });
    scope.value = task.scope.join('\n');
    this.fields = { title, priority, labels, repo: repoSel, scope, spec };
    const template = h('button', {
      class: 'link-btn',
      text: 'Use spec template',
      title: 'Goal, context, acceptance criteria, constraints, out of scope',
      attrs: { type: 'button' },
      on: {
        click: () => {
          spec.value = spec.value.trim() ? `${spec.value.trimEnd()}\n\n${SPEC_TEMPLATE}` : SPEC_TEMPLATE;
          template.hidden = true;
          mark();
          spec.focus();
        },
      },
    });
    template.hidden = /^##\s+goal/im.test(task.spec);
    fill(this.mainEl, title, spec);
    fill(
      this.agentForm,
      h('div', { class: 'tp-grid' }, field('Repo', repoSel, true), field('Priority', priority), field('Labels', labels), field('Scope', scope, true)),
      h('div', { class: 'tp-row' }, template),
      section(
        'Steps',
        this.lockNote,
        this.stepsEl,
        h('button', {
          class: 'btn btn-ghost btn-small',
          text: '+ Step',
          title: 'A step runs one harness in the task workspace',
          attrs: { type: 'button' },
          on: { click: () => this.addStep() },
        }),
      ),
    );
    this.renderSteps();
    void this.host.repos().then((list) => {
      if (this.fields?.repo === repoSel) this.setRepoOptions(repoSel, list, repoSel.value);
    });
  }

  private setRepoOptions(sel: HTMLSelectElement, repos: readonly RepoInfo[], value: string): void {
    const sorted = [...repos].sort((a, b) => a.name.localeCompare(b.name));
    const known = sorted.some((r) => r.path === value);
    fill(
      sel,
      h('option', { text: 'No repo', attrs: { value: '' } }),
      value && !known ? h('option', { text: tildify(value, this.host.home), attrs: { value } }) : null,
      sorted.map((r) => h('option', { text: `${cleanLine(r.name, 60)} · ${tildify(r.path, this.host.home)}`, attrs: { value: r.path } })),
    );
    sel.value = value;
  }

  // ---- steps: one compact row each, the editor of one open below it ----

  private addStep(): void {
    if (this.steps.length >= 12) {
      this.error = 'A task has at most 12 steps.';
      this.updateFoot();
      return;
    }
    this.steps.push(newStepForm(this.steps.length, this.host.harnesses()));
    this.openStep = this.steps.length - 1;
    this.markDirty();
    this.renderSteps();
    const name = this.stepsEl.querySelector('.step-ed .step-name');
    if (name instanceof HTMLInputElement) name.focus();
  }

  private moveStep(i: number, to: number): void {
    const [s] = this.steps.splice(i, 1);
    if (!s) return;
    this.steps.splice(to, 0, s);
    if (this.openStep === i) this.openStep = to;
    else if (this.openStep === to) this.openStep = i;
    this.markDirty();
    this.renderSteps();
  }

  private removeStep(i: number): void {
    this.steps.splice(i, 1);
    if (this.openStep === i) this.openStep = null;
    else if (this.openStep !== null && this.openStep > i) this.openStep -= 1;
    this.markDirty();
    this.renderSteps();
  }

  private toggleStep(i: number): void {
    this.openStep = this.openStep === i ? null : i;
    this.renderSteps();
  }

  private renderSteps(): void {
    const harnesses = this.host.harnesses();
    fill(
      this.stepsEl,
      this.steps.length === 0
        ? null
        : this.steps.map((s, i) => [this.stepRow(s, i, harnesses), this.openStep === i ? this.stepCard(s, i, harnesses) : null]),
    );
  }

  /** One line per step: its number, name and program; a click opens its editor. */
  private stepRow(s: StepForm, i: number, harnesses: readonly HarnessInfo[]): HTMLElement {
    const n = this.steps.length;
    const x = harnesses.find((hh) => hh.id === s.harness);
    const meta = [x?.name ?? s.harness, s.model, s.mode === 'interactive' ? 'interactive' : ''].filter(Boolean).join(' · ');
    const iconBtn = (text: string, label: string, disabled: boolean, click: () => void): HTMLButtonElement =>
      h('button', { class: 'icon-btn step-btn', text, title: label, attrs: { type: 'button', 'aria-label': label, disabled }, on: { click } });
    const open = this.openStep === i;
    return h(
      'div',
      { class: `step-row${open ? ' is-open' : ''}`, data: { index: String(i) } },
      h(
        'button',
        { class: 'step-row-main', title: open ? 'Close the editor' : 'Edit the step', attrs: { type: 'button', 'aria-expanded': String(open) }, on: { click: () => this.toggleStep(i) } },
        h('span', { class: 'step-num', text: String(i + 1) }),
        h('span', { class: 'step-row-name', text: cleanLine(s.name, 80) || 'unnamed' }),
        h('span', { class: 'step-row-meta', text: cleanLine(meta, 120) }),
      ),
      h(
        'span',
        { class: 'step-row-acts' },
        iconBtn('↑', 'Move up', i === 0, () => this.moveStep(i, i - 1)),
        iconBtn('↓', 'Move down', i === n - 1, () => this.moveStep(i, i + 1)),
        iconBtn('×', 'Remove the step', false, () => this.removeStep(i)),
      ),
    );
  }

  /** Draw one step's editor again after a change that alters its fields, and keep the focus on `focus`. */
  private redrawStep(i: number, focus: string): void {
    const old = this.stepsEl.querySelector(`.step-ed[data-index="${i}"]`);
    const s = this.steps[i];
    if (!old || !s) return;
    const card = this.stepCard(s, i, this.host.harnesses());
    old.replaceWith(card);
    const el = card.querySelector(`[data-k="${focus}"]`);
    if (el instanceof HTMLElement) el.focus();
  }

  private stepCard(s: StepForm, i: number, harnesses: readonly HarnessInfo[]): HTMLElement {
    const x = harnesses.find((hh) => hh.id === s.harness);
    const update = (patch: Partial<StepForm>): void => {
      const cur = this.steps[i];
      if (cur) this.steps[i] = { ...cur, ...patch };
      this.markDirty();
    };
    const seq = ++this.listSeq;

    const name = h('input', { class: 'input step-name', attrs: { maxlength: 200, spellcheck: 'false', 'aria-label': `Step ${i + 1} name` } });
    name.value = s.name;
    name.addEventListener('input', () => {
      update({ name: name.value });
      const label = this.stepsEl.querySelector(`.step-row[data-index="${i}"] .step-row-name`);
      if (label) label.textContent = cleanLine(name.value, 80) || 'unnamed';
    });

    const harnessOptions: [string, string][] = harnesses.map((hh) => [hh.id, hh.installed ? hh.name : `${hh.name} (not installed)`]);
    if (s.harness && !x) harnessOptions.push([s.harness, `${s.harness} (unknown here)`]);
    if (!s.harness) harnessOptions.unshift(['', 'pick a harness']);
    const harness = select(harnessOptions, s.harness, 'Harness', () => {
      update({ harness: harness.value, model: '', effort: '' });
      this.redrawStep(i, 'harness');
    });
    harness.dataset['k'] = 'harness';

    const listId = `step-models-${seq}`;
    const model = h('input', {
      class: 'input',
      attrs: { list: listId, spellcheck: 'false', placeholder: x?.models.length ? `default (${x.models.join(', ')})` : 'default', 'aria-label': 'Model' },
    });
    model.value = s.model;
    model.addEventListener('input', () => update({ model: model.value }));
    const models = h('datalist', { attrs: { id: listId } }, (x?.models ?? []).map((m) => h('option', { attrs: { value: m } })));

    const efforts = x?.efforts ?? [];
    const effortOptions: [string, string][] = [['', 'default'], ...efforts.map((e): [string, string] => [e, e])];
    if (s.effort && !efforts.includes(s.effort)) effortOptions.push([s.effort, s.effort]);
    const effort = select(effortOptions, s.effort, 'Effort', () => update({ effort: effort.value }));

    const warn = h('p', { class: 'step-warn', text: 'A headless step cannot ask: pick auto or skip permission.' });
    warn.hidden = !(s.mode === 'headless' && s.permission === 'normal');
    const permission = select(
      (['', ...PERMISSION_LEVELS] as const).map((p) => [p, PERMISSION_WORDS[p]] as const),
      s.permission,
      'Permission',
      () => {
        const p = choose(PERMISSION_LEVELS, permission.value) ?? '';
        update({ permission: p });
        warn.hidden = !(this.steps[i]?.mode === 'headless' && p === 'normal');
      },
    );

    const mode = select(
      STEP_MODES.map((m) => [m, m === 'headless' ? 'headless: alone' : 'interactive'] as const),
      s.mode,
      'Mode',
      () => {
        const cur = this.steps[i];
        if (!cur) return;
        this.steps[i] = withMode(cur, choose(STEP_MODES, mode.value) ?? 'interactive');
        this.markDirty();
        this.redrawStep(i, 'mode');
      },
    );
    mode.dataset['k'] = 'mode';

    const gate = select(
      GATES.map((g) => [g, g === 'manual' ? 'manual: your OK' : 'auto'] as const),
      s.gate,
      'Gate',
      () => update({ gate: choose(GATES, gate.value) ?? 'auto' }),
    );

    const max = h('input', { class: 'input', attrs: { type: 'number', min: 1, max: 1440, step: 1, placeholder: 'no limit', 'aria-label': 'Max minutes' } });
    max.value = s.maxMinutes;
    max.addEventListener('input', () => update({ maxMinutes: max.value }));

    const readonly = h('input', { attrs: { type: 'checkbox' } });
    readonly.checked = s.readonly;
    readonly.addEventListener('change', () => update({ readonly: readonly.checked }));

    const prompt = h('textarea', { class: 'input tp-text step-prompt', attrs: { rows: 5, spellcheck: 'false', 'aria-label': `Step ${i + 1} prompt` } });
    prompt.value = s.prompt;
    prompt.addEventListener('input', () => update({ prompt: prompt.value }));
    const insert = (token: string): void => {
      prompt.focus();
      prompt.setRangeText(token, prompt.selectionStart, prompt.selectionEnd, 'end');
      update({ prompt: prompt.value });
    };

    // Advanced opens by itself when a field there is set away from its default.
    const tuned = s.effort !== '' || s.permission !== '' || s.gate !== 'auto' || s.maxMinutes !== '' || s.readonly;
    return h(
      'div',
      { class: 'step-ed', data: { index: String(i) } },
      h('div', { class: 'step-grid' }, field('Name', name), field('Harness', harness), field('Model', model), models, field('Mode', mode)),
      warn,
      field('Prompt', prompt, true),
      h(
        'div',
        { class: 'ph-row' },
        h('span', { class: 'micro', text: 'Insert' }),
        PLACEHOLDERS.map((p) => h('button', { class: 'ph', text: p, attrs: { type: 'button' }, on: { click: () => insert(p) } })),
      ),
      fold(`step-adv-${this.taskId ?? ''}-${i}`, 'Advanced', [
        h(
          'div',
          { class: 'step-grid' },
          efforts.length || s.effort ? field('Effort', effort) : null,
          field('Permission', permission),
          field('Gate', gate),
          field('Max minutes', max),
          h('label', { class: 'check step-ro' }, readonly, h('span', { text: 'Read-only' })),
        ),
      ], tuned),
    );
  }

  // ---- save ----

  /** Save and Revert show only once you changed something. */
  private updateFoot(): void {
    this.errorEl.textContent = this.error;
    this.staleEl.hidden = !this.stale || !this.dirty;
    this.buttonsEl.hidden = !this.dirty && !this.busy;
    this.saveBtn.textContent = this.busy ? 'Working…' : 'Save';
    this.saveBtn.disabled = this.busy || !this.host.linked || !this.dirty;
    this.revertBtn.disabled = this.busy || !this.dirty;
  }

  private async revert(): Promise<void> {
    if (this.taskId === null) return;
    const task = this.host.store.tasks.get(this.taskId);
    if (!task) return;
    this.error = '';
    this.fillForm(task);
    this.updateFoot();
  }

  private async save(): Promise<void> {
    const f = this.fields;
    const base = this.base;
    if (!f || !base || this.busy) return;
    const checked = checkTaskForm({
      title: f.title.value,
      spec: f.spec.value,
      priority: choose(PRIORITIES, f.priority.value) ?? 'normal',
      labels: f.labels.value,
      repo: f.repo.value,
      scope: f.scope.value,
      steps: this.steps,
    });
    if (!checked.ok) {
      this.error = checked.error;
      this.updateFoot();
      return;
    }
    const patch = taskPatch(base, checked.value);
    if (Object.keys(patch).length === 0) {
      this.dirty = false;
      this.stale = false;
      this.updateFoot();
      return;
    }
    await this.run('save', async () => {
      const saved = parseTaskInfo(await deckCall({ cmd: 'task_update', args: { task: base.id, patch } }));
      this.host.store.upsertTask(saved);
      this.fillForm(this.host.store.tasks.get(saved.id) ?? saved);
    });
  }

  /** Run one deckd action; its error shows at the foot of the panel. */
  private async run(what: string, work: () => Promise<void>): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    this.error = '';
    this.updateFoot();
    this.host.refresh();
    try {
      await work();
    } catch (e) {
      this.error = `Could not ${what}: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = false;
      this.host.refresh();
    }
  }

  /** A task command whose answer is the task. */
  private call(what: string, req: Request): void {
    void this.run(what, async () => {
      this.host.store.upsertTask(parseTaskInfo(await deckCall(req)));
    });
  }

  /** A queue command whose answer is the queue. */
  private queueCall(what: string, req: Request): void {
    void this.run(what, async () => {
      this.host.store.queue = parseQueue(await deckCall(req));
    });
  }

  private async moveTo(task: TaskInfo, status: TaskStatus): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    this.error = '';
    this.updateFoot();
    const error = await this.host.move(task, status);
    this.busy = false;
    this.error = error ?? '';
    this.host.refresh();
  }

  private async archive(task: TaskInfo): Promise<void> {
    const title = cleanLine(task.title, 80);
    if (!(await ask(`Archive ${task.id} "${title}"? It leaves the board; its history stays.`, 'Archive', true))) return;
    await this.run('archive the task', async () => {
      await deckCall({ cmd: 'task_archive', args: { task: task.id } });
      this.dirty = false;
      this.host.store.removeTask(task.id);
    });
  }

  private async unlink(pane: PaneInfo): Promise<void> {
    await this.run(`unlink ${pane.id}`, async () => {
      this.host.store.upsert(parsePaneInfo(await deckCall({ cmd: 'pane_task', args: { pane: pane.id, task: null } })));
    });
  }

  // ---- live part: the main action, linked panes, run, workspace, schedules ----

  private renderLiveNow(): void {
    const task = this.taskId ? this.host.store.tasks.get(this.taskId) : undefined;
    this.liveSig = '';
    if (task) this.renderLive(task);
  }

  private renderLive(task: TaskInfo): void {
    const store = this.host.store;
    const schedules = [...store.schedules.values()].filter((s) => s.task === task.id);
    const panes = task.steps.map((s) => (s.state.pane ? (this.host.pane(s.state.pane) ?? null) : null));
    const linked = store.list().filter((p) => p.task === task.id);
    const sig = JSON.stringify([
      task,
      schedules,
      panes.map((p) => p && [p.id, p.lamp]),
      linked.map((p) => [p.id, p.title, p.lamp]),
      store.queue.indexOf(task.id),
      this.busy,
      // The slug is read from its field; typing it must not redraw the box.
      this.prep && { ...this.prep, slug: null },
      task.repo ? this.host.store.projectForRepo(task.repo) : null,
      this.host.linked,
      this.fields?.repo.value ?? null,
      Math.floor(this.now / 60),
    ]);
    if (sig === this.liveSig) return;
    this.liveSig = sig;
    const typing = document.activeElement instanceof HTMLInputElement && document.activeElement.dataset['prep'] === 'slug';
    fill(
      this.topEl,
      task.status === 'blocked' && task.blocked
        ? h('div', { class: 'tp-blocked' }, h('span', { class: 'micro', text: 'Blocked' }), h('span', { text: cleanLine(task.blocked, 400) }))
        : null,
      this.actions(task),
    );
    fill(this.menuSlot, moreButton('Task actions', () => this.menu(task)));
    fill(
      this.panesEl,
      linked.length
        ? section(
            'Panes',
            h(
              'ul',
              { class: 'tp-linked' },
              linked.map((p) =>
                h(
                  'li',
                  {},
                  p.kind === 'agent' ? lampEl(p.lamp) : h('span', { class: 'shell-mark', text: '$', attrs: { 'aria-hidden': 'true' } }),
                  h('span', { class: 'tp-linked-name', text: cleanLine(p.title, 80), title: `${p.id} · ${LAMPS[p.lamp].word}` }),
                  h('button', { class: 'btn btn-ghost btn-small', text: 'Show', attrs: { type: 'button' }, on: { click: () => this.host.showPane(p.id) } }),
                  moreButton(`${p.id} actions`, () => [{ text: 'Unlink from task', click: () => void this.unlink(p), disabled: !this.host.linked || this.busy }]),
                ),
              ),
            ),
          )
        : null,
    );
    fill(
      this.agentLive,
      task.steps.some((s) => s.state.status !== 'pending') ? this.runSection(task, panes) : null,
      isPlain(task) && !(this.fields?.repo.value ?? '') ? null : this.workspaceSection(task),
      this.schedulesSection(task, schedules),
    );
    if (typing) {
      const slug = this.agentLive.querySelector('input[data-prep="slug"]');
      if (slug instanceof HTMLInputElement) slug.focus();
    }
  }

  /** The one main action of the task now: Done for a plain to-do, Start or what the running step needs for agent work. */
  private actions(task: TaskInfo): HTMLElement | null {
    const s = task.status;
    const id = task.id;
    const cur = currentStep(task);
    const off = this.busy || !this.host.linked;
    const btn = (text: string, title: string, click: () => void, cls = 'btn btn-small btn-primary', disabled = off): HTMLButtonElement =>
      h('button', { class: cls, text, title, attrs: { type: 'button', disabled }, on: { click } });
    let main: HTMLButtonElement | null = null;
    if (cur?.step.state.status === 'waiting') {
      main = btn('Approve step', `Let step ${cur.index + 1} run`, () => this.call('approve the step', { cmd: 'step_approve', args: { task: id } }));
    } else if (cur?.step.state.status === 'running' && cur.step.mode === 'interactive') {
      main = btn('Step done', `You finished step ${cur.index + 1}`, () => this.call('finish the step', { cmd: 'step_done', args: { task: id } }));
    } else if (s === 'running') {
      main = btn('Stop', 'Stop the running step; the task becomes Blocked', () => this.call('stop the task', { cmd: 'task_stop', args: { task: id } }), 'btn btn-small');
    } else if (task.steps.length > 0 && s !== 'done' && s !== 'cancelled') {
      main = btn('Start', 'Run the next step now, in the task workspace', () => this.call('start the task', { cmd: 'task_start', args: { task: id } }));
    }
    const done =
      s === 'done' || s === 'cancelled'
        ? btn('Open again', 'Back to Backlog', () => void this.moveTo(task, 'backlog'), 'btn btn-small btn-ghost')
        : btn('Done', 'You finished it', () => void this.moveTo(task, 'done'), main ? 'btn btn-small btn-ghost' : 'btn btn-small btn-primary');
    return h('div', { class: 'tp-actions' }, main, done);
  }

  /** The rest of the task's actions, in the ⋯ menu of the head. */
  private menu(task: TaskInfo): MenuItem[] {
    const s = task.status;
    const id = task.id;
    const off = this.busy || !this.host.linked;
    const queued = this.host.store.queue.includes(id);
    const cur = currentStep(task);
    const items: MenuItem[] = [];
    if (s === 'backlog') items.push({ text: 'Mark ready', title: 'It can run and be queued', click: () => void this.moveTo(task, 'ready'), disabled: off });
    if (queued) items.push({ text: 'Remove from queue', click: () => this.queueCall('remove the task from the queue', { cmd: 'queue_remove', args: { task: id } }), disabled: off });
    else if (s === 'ready' && task.steps.length) items.push({ text: 'Add to queue', title: 'Run it after the tasks before it', click: () => this.queueCall('queue the task', { cmd: 'queue_add', args: { task: id } }), disabled: off });
    if (s === 'running' && cur?.step.mode === 'interactive') items.push({ text: 'Stop', title: 'Stop the running step', click: () => this.call('stop the task', { cmd: 'task_stop', args: { task: id } }), disabled: off });
    if (task.steps.length) items.push({ text: 'New schedule…', click: () => this.host.newSchedule(task), disabled: !this.host.linked });
    if (s !== 'done' && s !== 'cancelled') items.push({ text: 'Cancel task', click: () => void this.moveTo(task, 'cancelled'), disabled: off });
    items.push({ text: 'Archive…', danger: true, click: () => void this.archive(task), disabled: off });
    return items;
  }

  private runSection(task: TaskInfo, panes: readonly (PaneInfo | null)[]): HTMLElement {
    return section(
      'Run',
      h(
        'ol',
        { class: 'runs' },
        task.steps.map((s, i) => {
          const st = s.state;
          const pane = panes[i] ?? null;
          const facts = [
            s.harness,
            st.started === undefined ? '' : `started ${stamp(st.started)}`,
            st.ended === undefined ? '' : `ended ${stamp(st.ended)}`,
            st.exit === undefined ? '' : `exit ${st.exit}`,
          ]
            .filter(Boolean)
            .join(' · ');
          const result = st.result ? cleanBlock(st.result) : '';
          let details: HTMLDetailsElement | null = null;
          if (result) {
            const d = h('details', { class: 'run-result' }, h('summary', { text: `Result · ${result.split('\n').length} lines` }), h('pre', { text: result }));
            d.open = this.openResults.has(i);
            d.addEventListener('toggle', () => {
              if (d.open) this.openResults.add(i);
              else this.openResults.delete(i);
            });
            details = d;
          }
          return h(
            'li',
            { class: 'run', data: { state: st.status } },
            h(
              'div',
              { class: 'run-top', title: cleanLine(facts, 200) },
              h('span', { class: 'run-mark', data: { state: st.status }, attrs: { 'aria-hidden': 'true' } }),
              h('span', { class: 'run-name', text: `${i + 1} · ${cleanLine(s.name, 80)}` }),
              st.pane && pane ? [lampEl(pane.lamp), h('button', { class: 'link-btn', text: 'Show', title: `Go to ${pane.id}`, attrs: { type: 'button' }, on: { click: () => this.host.showPane(pane.id) } })] : null,
              h('span', { class: 'run-state', text: STEP_WORDS[st.status] }),
            ),
            details,
          );
        }),
      ),
    );
  }

  private workspaceSection(task: TaskInfo): HTMLElement {
    const ws = task.workspace;
    const facts: [string, string][] = [];
    if (ws) {
      facts.push(['Folder', this.host.remote ? cleanLine(ws.folder, 400) : tildify(ws.folder, this.host.home)]);
      if (ws.branch) facts.push(['Branch', cleanLine(ws.branch, 120)]);
      if (ws.laptop_folder && ws.laptop_folder !== ws.folder) facts.push(['Laptop', tildify(ws.laptop_folder, this.host.home)]);
    }
    const project = task.repo ? this.host.store.projectForRepo(task.repo) : null;
    return section(
      'Workspace',
      ws
        ? h('dl', { class: 'facts tp-facts' }, facts.map(([k, v]) => [h('dt', { class: 'micro', text: k }), h('dd', { text: v })]))
        : h('p', { class: 'tp-hint', text: 'No workspace yet. Start makes one.' }),
      this.prep && project ? this.prepBox(task, this.prep, project) : this.prepareRow(task, project),
    );
  }

  /** Prepare workspace, or what the repo needs first: Add project, or Retry of a failed project. */
  private prepareRow(task: TaskInfo, project: ProjectInfo | null): HTMLElement {
    const repo = task.repo;
    const off = this.busy || !this.host.linked;
    const repoEdited = this.fields !== null && (this.fields.repo.value || null) !== (repo ?? null);
    const clear = task.workspace
      ? h('button', {
          class: 'btn btn-ghost btn-small',
          text: 'Clear',
          title: 'Forget the workspace; its folder stays on disk',
          attrs: { type: 'button', disabled: off },
          on: { click: () => this.call('clear the workspace', { cmd: 'task_update', args: { task: task.id, patch: { workspace: null } } }) },
        })
      : null;
    if (!repo || repoEdited || project?.stage === 'ready') {
      const why = !repo ? 'Pick a repo and save first' : repoEdited ? 'Save the repo first' : 'Pick the current checkout, a new worktree or an existing one';
      return h(
        'div',
        { class: 'tp-row' },
        h('button', {
          class: 'btn btn-small',
          text: 'Prepare workspace',
          title: why,
          attrs: { type: 'button', disabled: !project || repoEdited || off },
          on: { click: () => project && void this.startPrep(task) },
        }),
        clear,
      );
    }
    if (!project) {
      return h(
        'div',
        { class: 'tp-prep' },
        h('p', { class: 'tp-hint', text: 'The repo is not a project yet.' }),
        h(
          'div',
          { class: 'tp-row' },
          h('button', {
            class: 'btn btn-small btn-primary',
            text: 'Add project',
            attrs: { type: 'button', disabled: off },
            on: { click: () => void this.addProject(repo) },
          }),
          clear,
        ),
      );
    }
    const failed = project.stage === 'error';
    return h(
      'div',
      { class: 'tp-prep' },
      h('p', { class: 'tp-hint' }, stageChip(project.stage), ` Project ${cleanLine(project.name, 60)} is not Ready yet.`),
      failed && project.error ? h('p', { class: 'tp-error', text: cleanLine(project.error, 400) }) : null,
      h(
        'div',
        { class: 'tp-row' },
        failed
          ? h('button', {
              class: 'btn btn-small',
              text: 'Retry',
              title: 'Run the project stages again from the one that failed',
              attrs: { type: 'button', disabled: off },
              on: { click: () => void this.retryProject(project) },
            })
          : h('button', {
              class: 'btn btn-small',
              text: 'Cancel',
              title: 'Stop the project stages, such as a long copy to the host; Retry starts them again',
              attrs: { type: 'button', disabled: off },
              on: { click: () => void this.cancelProject(project) },
            }),
        clear,
      ),
    );
  }

  private async cancelProject(project: ProjectInfo): Promise<void> {
    await this.run('cancel the project stages', async () => {
      this.host.store.upsertProject(parseProjectInfo(await invoke('project_cancel', { project: project.id })));
    });
  }

  private async addProject(repo: string): Promise<void> {
    const project = await this.host.addProject(repo);
    if (!project) return;
    this.host.store.upsertProject(project);
    this.renderLiveNow();
  }

  private async retryProject(project: ProjectInfo): Promise<void> {
    await this.run('retry the project', async () => {
      this.host.store.upsertProject(parseProjectInfo(await invoke('project_retry', { project: project.id })));
    });
  }

  private prepBox(task: TaskInfo, p: Prep, project: ProjectInfo): HTMLElement {
    const st = p.status;
    const branch = st?.branch ?? null;
    // Only a repo with commits can make a new worktree.
    const worktrees = st === null || st.kind === 'git';
    const counts = st ? `, ${st.changed} changed, ${st.untracked} untracked` : '';
    const dirty = st !== null && st.changed + st.untracked > 0;
    const others = (st?.worktrees ?? []).filter((w) => w.path !== task.repo);
    const running = p.running !== null;
    const current = branch ?? 'HEAD';
    const froms: [string, string][] = [[current, branch ? `${cleanLine(branch, 60)} (current)` : 'the current commit']];
    // An empty default branch: the project has none (not a git repo).
    if (project.default_branch && project.default_branch !== branch) froms.push([project.default_branch, `${cleanLine(project.default_branch, 60)} (default branch)`]);
    const radio = (place: Prep['place'], text: string, disabled = false): HTMLElement =>
      h(
        'label',
        { class: 'radio' },
        h('input', {
          attrs: { type: 'radio', name: 'prep-place', value: place, checked: p.place === place, disabled: disabled || running },
          on: {
            change: () => {
              p.place = place;
              this.renderLiveNow();
            },
          },
        }),
        h('span', { text }),
      );
    const fromSel = h(
      'select',
      {
        class: 'input',
        attrs: { 'aria-label': 'From', disabled: running },
        on: {
          change: (e) => {
            if (!(e.target instanceof HTMLSelectElement)) return;
            p.from = e.target.value;
            if (p.from !== current) p.bring = false;
            this.renderLiveNow();
          },
        },
      },
      froms.map(([v, text]) => h('option', { text, attrs: { value: v } })),
    );
    fromSel.value = p.from;
    const slugIn = h('input', {
      class: 'input',
      data: { prep: 'slug' },
      attrs: { maxlength: MAX_SLUG, spellcheck: 'false', 'aria-label': 'Branch name after cd/', disabled: running },
      on: {
        input: (e) => {
          if (e.target instanceof HTMLInputElement) p.slug = e.target.value;
        },
      },
    });
    slugIn.value = p.slug;
    const bring = h('input', {
      attrs: { type: 'checkbox', checked: p.bring, disabled: running || !dirty || p.from !== current },
      on: {
        change: (e) => {
          if (e.target instanceof HTMLInputElement) p.bring = e.target.checked;
        },
      },
    });
    const existing = h(
      'select',
      {
        class: 'input',
        attrs: { 'aria-label': 'Existing worktree', disabled: running },
        on: {
          change: (e) => {
            if (e.target instanceof HTMLSelectElement) p.folder = e.target.value;
          },
        },
      },
      others.map((w) => h('option', { text: `${cleanLine(baseName(w.path), 60)} · ${w.branch ? cleanLine(w.branch, 60) : 'detached'}`, attrs: { value: w.path } })),
    );
    existing.value = p.folder;
    return h(
      'div',
      { class: 'tp-prep' },
      radio(
        'current',
        st?.kind === 'folder'
          ? 'The folder itself (not a git repo)'
          : branch
            ? `Current checkout: branch ${cleanLine(branch, 60)}${st?.kind === 'no_commits' ? ', no commits yet' : ''}${counts}`
            : `Current checkout${counts}`,
      ),
      radio('new_worktree', worktrees ? 'New worktree' : 'New worktree (needs a commit to start from)', !worktrees),
      p.place === 'new_worktree'
        ? h(
            'div',
            { class: 'tp-sub' },
            field('From', fromSel),
            field('Branch cd/…', slugIn),
            h('label', { class: 'check' }, bring, h('span', { text: 'Bring my uncommitted changes' })),
          )
        : null,
      radio('existing', others.length ? `Existing worktree (${others.length})` : 'Existing worktree (none)', others.length === 0),
      p.place === 'existing' ? h('div', { class: 'tp-sub' }, existing) : null,
      p.note ? h('p', { class: 'lnote', text: p.note }) : null,
      running || p.events.length ? h('ol', { class: 'ws-stages' }, stageRows(p.events, this.host.remote)) : null,
      h(
        'div',
        { class: 'tp-row' },
        h('button', {
          class: 'btn btn-small btn-primary',
          text: running ? 'Starting…' : 'Use this place',
          attrs: { type: 'button', disabled: this.busy || !st || !this.host.linked },
          on: { click: () => void this.usePlace(task, p, project) },
        }),
        h('button', {
          class: 'btn btn-ghost btn-small',
          text: 'Cancel',
          attrs: { type: 'button', disabled: running },
          on: {
            click: () => {
              this.prep = null;
              this.renderLiveNow();
            },
          },
        }),
      ),
    );
  }

  private async startPrep(task: TaskInfo): Promise<void> {
    const repo = task.repo;
    if (!repo) return;
    const base: Prep = {
      status: null,
      place: 'current',
      from: 'HEAD',
      slug: slugify(task.title),
      bring: false,
      folder: '',
      note: 'Reading git status…',
      running: null,
      events: [],
    };
    this.prep = base;
    this.renderLiveNow();
    let next: Prep;
    try {
      const status = parseRepoStatus(await invoke('repo_status', { path: repo }));
      const inUse = this.host.store.checkoutInUse(repo, this.host.remote);
      // Only a repo with commits can make a new worktree.
      const worktree = inUse && status.kind === 'git';
      next = {
        ...base,
        status,
        place: worktree ? 'new_worktree' : 'current',
        from: status.branch ?? 'HEAD',
        folder: status.worktrees.find((w) => w.path !== repo)?.path ?? '',
        note: worktree ? 'The checkout is in use, so a new worktree is selected.' : inUse ? 'The folder is in use by another agent.' : '',
      };
    } catch (e) {
      next = { ...base, note: `Could not read git status: ${cleanLine(errorText(e), 300)}` };
    }
    if (this.prep !== base || this.taskId !== task.id) return;
    this.prep = next;
    this.renderLiveNow();
  }

  /** The place picked in the box, or why it cannot be used. */
  private placeOf(p: Prep): Place | string {
    switch (p.place) {
      case 'current':
        return { kind: 'current' };
      case 'new_worktree': {
        const slug = p.slug.trim();
        if (!isSlug(slug)) return `The branch name takes lowercase letters, digits and -, at most ${MAX_SLUG}: cd/<name>.`;
        return { kind: 'new_worktree', from: p.from, slug, bringChanges: p.bring };
      }
      case 'existing':
        return p.folder ? { kind: 'existing', folder: p.folder } : 'Pick a worktree.';
      default: {
        const _exhaustive: never = p.place;
        return _exhaustive;
      }
    }
  }

  private async usePlace(task: TaskInfo, p: Prep, project: ProjectInfo): Promise<void> {
    const place = this.placeOf(p);
    if (typeof place === 'string') {
      p.note = place;
      this.renderLiveNow();
      return;
    }
    if (this.busy) return;
    p.note = '';
    p.running = project.id;
    p.events = [];
    await this.run('prepare the workspace', async () => {
      try {
        const ws = parseWorkspaceInfo(await invoke('workspace_start', { project: project.id, place, task: task.id }));
        this.host.store.upsertWorkspace(ws);
        this.host.log({ text: `${task.id}: workspace ${ws.id} is ready.` });
        if (this.prep === p) this.prep = null;
      } finally {
        p.running = null;
      }
    });
  }

  /** A `workspace_stage` event from the app core. */
  onStage(e: StageEvent): void {
    if (!this.prep || this.prep.running !== e.project) return;
    this.prep.events.push(e);
    this.renderLiveNow();
  }

  private schedulesSection(task: TaskInfo, schedules: readonly ScheduleInfo[]): HTMLElement | null {
    if (schedules.length === 0 && task.steps.length === 0) return null;
    const now = this.now;
    return section(
      'Schedules',
      schedules.length
        ? h(
            'ul',
            { class: 'tp-scheds' },
            schedules.map((s) =>
              h(
                'li',
                {},
                h('span', { class: 'tp-sched-text', text: cleanLine(scheduleSummary(s, now), 200), title: s.id }),
                h('span', {
                  class: 'tp-sched-next',
                  text: s.paused ? 'paused' : s.next_run === undefined ? 'none planned' : `next ${dayTime(s.next_run, now)}`,
                }),
              ),
            ),
          )
        : null,
      h(
        'div',
        { class: 'tp-row' },
        h('button', {
          class: 'btn btn-ghost btn-small',
          text: '+ Schedule',
          title: 'Start the steps at a set time, unattended',
          attrs: { type: 'button', disabled: !this.host.linked },
          on: { click: () => this.host.newSchedule(task) },
        }),
      ),
    );
  }

  // ---- history ----

  private async loadHistory(id: TaskId): Promise<void> {
    let list: HistoryEntry[] | null = null;
    let text = '';
    try {
      list = parseHistory(await deckCall({ cmd: 'task_history', args: { task: id } }));
    } catch (e) {
      text = `Could not load the history: ${cleanLine(errorText(e), 300)}`;
    }
    if (this.taskId !== id) return;
    if (list) this.history = list;
    this.historyText = text;
    this.drawHistory();
  }

  private drawHistory(): void {
    const list = [...this.history].sort((a, b) => b.at - a.at);
    this.historyHead.textContent = list.length ? `History · ${list.length}` : 'History';
    fill(
      this.historyList,
      this.historyText ? h('li', { class: 'tp-hint', text: this.historyText }) : null,
      list.length === 0 && !this.historyText ? h('li', { class: 'tp-hint', text: 'No history yet.' }) : null,
      list.map((e) =>
        h(
          'li',
          { class: 'hist' },
          h('time', { class: 'hist-time', text: stamp(e.at) }),
          h('span', { class: 'hist-who', text: ACTOR_WORDS[e.who] }),
          h('span', { class: 'hist-text', text: cleanBlock(e.text, 4000) }),
        ),
      ),
    );
  }

  private async addNote(): Promise<void> {
    const id = this.taskId;
    const text = this.noteInput.value.trim();
    if (!id || !text || this.busy) return;
    if (new TextEncoder().encode(text).length > MAX_NOTE_BYTES || /\p{Cc}/u.test(text)) {
      this.error = 'A note is plain text of at most 4 KiB.';
      this.updateFoot();
      return;
    }
    await this.run('add the note', async () => {
      this.host.store.upsertTask(parseTaskInfo(await deckCall({ cmd: 'task_note', args: { task: id, text } })));
      this.noteInput.value = '';
    });
  }
}
