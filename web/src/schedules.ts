// Schedules (SPEC 15.6 to 15.8): the list on the Schedules tab, and the
// New schedule dialog that the task panel opens.

import { ask } from './confirm.ts';
import { deckCall, errorText } from './bridge.ts';
import { byId, fill, h } from './dom.ts';
import type { Store } from './store.ts';
import {
  OUTCOME_WORDS,
  WEEKDAY_WORDS,
  choose,
  dayTime,
  relTime,
  scheduleDraft,
  scheduleSummary,
  stepFinished,
  unixToLocal,
  type ScheduleForm,
} from './taskdata.ts';
import { cleanLine } from './text.ts';
import { moreButton } from './ui.ts';
import { SCHEDULE_KINDS, WEEKDAYS, type ScheduleInfo, type TaskId, type TaskInfo, type Weekday } from './types.ts';
import { parseScheduleInfo } from './wire.ts';

export interface SchedulesHost {
  readonly store: Store;
  readonly linked: boolean;
  harnessName(id: string): string;
  openTask(id: TaskId): void;
  /** Show an error above the board and the list. */
  note(text: string): void;
  refresh(): void;
}

/** The list of schedules, soonest run first. */
export class SchedulesView {
  private readonly el: HTMLElement;
  private readonly host: SchedulesHost;
  private readonly busy = new Set<string>();
  private sig = '';

  constructor(el: HTMLElement, host: SchedulesHost) {
    this.el = el;
    this.host = host;
  }

  render(now: number): void {
    const { store } = this.host;
    const list = [...store.schedules.values()].sort(
      (a, b) =>
        Number(a.paused) - Number(b.paused) ||
        (a.next_run ?? Number.MAX_SAFE_INTEGER) - (b.next_run ?? Number.MAX_SAFE_INTEGER) ||
        a.id.localeCompare(b.id),
    );
    const titles = list.map((s) => store.tasks.get(s.task)?.title ?? null);
    const sig = JSON.stringify([list, titles, [...this.busy], this.host.linked, Math.floor(now / 60)]);
    if (sig === this.sig) return;
    this.sig = sig;
    fill(
      this.el,
      h(
        'div',
        { class: 'panel-head' },
        h('span', { class: 'micro', text: 'Schedules' }),
      ),
      list.length === 0
        ? h('p', { class: 'sched-none', text: 'No schedules yet. Add one from a task.' })
        : h('div', { class: 'sched-list' }, list.map((s) => this.row(s, now))),
    );
  }

  private row(s: ScheduleInfo, now: number): HTMLElement {
    const task = this.host.store.tasks.get(s.task);
    const busy = this.busy.has(s.id) || !this.host.linked;
    const extras = [`grace ${s.grace_minutes} min`, s.retry_after_reset ? 'retry after reset' : ''].filter(Boolean).join(' · ');
    let next: string;
    if (s.paused) next = 'Paused';
    else if (s.next_run === undefined) next = 'None planned';
    else next = `${dayTime(s.next_run, now)} · ${relTime(s.next_run, now)}`;
    return h(
      'article',
      { class: 'sched', data: { paused: String(s.paused), outcome: s.last?.outcome ?? 'none' } },
      h(
        'div',
        { class: 'sched-task' },
        h('span', { class: 'card-id', text: s.id }),
        h('button', {
          class: 'link-btn',
          text: task ? `${s.task} · ${cleanLine(task.title, 80)}` : s.task,
          title: 'Open the task',
          attrs: { type: 'button' },
          on: { click: () => this.host.openTask(s.task) },
        }),
      ),
      h(
        'div',
        { class: 'sched-kind' },
        h('span', { class: 'sched-summary', text: cleanLine(scheduleSummary(s, now), 200), title: extras }),
      ),
      h('div', { class: 'sched-col' }, h('span', { class: 'micro', text: 'Next' }), h('span', { class: 'sched-next', text: next })),
      h(
        'div',
        { class: 'sched-col' },
        h('span', { class: 'micro', text: 'Last' }),
        s.last
          ? h(
              'span',
              { class: 'sched-last' },
              h('span', { class: 'outcome', data: { outcome: s.last.outcome }, text: OUTCOME_WORDS[s.last.outcome] }),
              ` ${dayTime(s.last.started_at ?? s.last.planned_at, now)}`,
              s.last.reason ? h('span', { class: 'sched-reason', text: cleanLine(s.last.reason, 200) }) : null,
            )
          : h('span', { class: 'sched-last', text: 'No run yet' }),
      ),
      h(
        'div',
        { class: 'sched-act' },
        moreButton(`${s.id} actions`, () => [
          { text: s.paused ? 'Resume' : 'Pause', disabled: busy, click: () => void this.act(s, s.paused ? 'resume' : 'pause', { cmd: 'schedule_pause', args: { schedule: s.id, paused: !s.paused } }) },
          {
            text: 'Skip next run',
            disabled: busy || s.paused || s.next_run === undefined,
            click: () => void this.act(s, 'skip the next run of', { cmd: 'schedule_skip_next', args: { schedule: s.id } }),
          },
          { text: 'Delete…', danger: true, disabled: busy, click: () => void this.remove(s, now) },
        ]),
      ),
    );
  }

  private async act(
    s: ScheduleInfo,
    what: string,
    req: { cmd: 'schedule_pause'; args: { schedule: ScheduleInfo['id']; paused: boolean } } | { cmd: 'schedule_skip_next'; args: { schedule: ScheduleInfo['id'] } },
  ): Promise<void> {
    this.busy.add(s.id);
    this.host.refresh();
    try {
      const next = parseScheduleInfo(await deckCall(req));
      this.host.store.schedules.set(next.id, next);
    } catch (e) {
      this.host.note(`Could not ${what} ${s.id}: ${cleanLine(errorText(e), 300)}`);
    } finally {
      this.busy.delete(s.id);
      this.host.refresh();
    }
  }

  private async remove(s: ScheduleInfo, now: number): Promise<void> {
    const summary = cleanLine(scheduleSummary(s, now), 200);
    if (!(await ask(`Delete schedule ${s.id} of ${s.task} (${summary})? Its planned runs are dropped.`, 'Delete schedule', true))) return;
    this.busy.add(s.id);
    this.host.refresh();
    try {
      await deckCall({ cmd: 'schedule_delete', args: { schedule: s.id } });
      this.host.store.schedules.delete(s.id);
    } catch (e) {
      this.host.note(`Could not delete ${s.id}: ${cleanLine(errorText(e), 300)}`);
    } finally {
      this.busy.delete(s.id);
      this.host.refresh();
    }
  }
}

export interface ScheduleDialogHost {
  readonly store: Store;
  harnessName(id: string): string;
  /** A schedule was made. */
  created(schedule: ScheduleInfo): void;
}

/** The New schedule dialog (SPEC 15.8). */
export class ScheduleDialog {
  private readonly dialog = byId('sched-dialog', HTMLDialogElement);
  private readonly form = byId('sched-form', HTMLFormElement);
  private readonly taskText = byId('sched-task');
  private readonly taskNote = byId('sched-task-note');
  private readonly once = byId('sched-once');
  private readonly repeat = byId('sched-repeat');
  private readonly before = byId('sched-before');
  private readonly date = byId('sched-date', HTMLInputElement);
  private readonly time = byId('sched-time', HTMLInputElement);
  private readonly daysEl = byId('sched-days');
  private readonly repeatTime = byId('sched-rtime', HTMLInputElement);
  private readonly zone = byId('sched-zone', HTMLInputElement);
  private readonly zones = byId('sched-zones', HTMLDataListElement);
  private readonly harness = byId('sched-harness', HTMLSelectElement);
  private readonly window = byId('sched-window', HTMLInputElement);
  private readonly windows = byId('sched-windows', HTMLDataListElement);
  private readonly hours = byId('sched-hours', HTMLInputElement);
  private readonly min = byId('sched-min', HTMLInputElement);
  private readonly reserve = byId('sched-reserve', HTMLInputElement);
  private readonly unknown = byId('sched-unknown', HTMLInputElement);
  private readonly beforeNote = byId('sched-before-note');
  private readonly grace = byId('sched-grace', HTMLInputElement);
  private readonly retry = byId('sched-retry', HTMLInputElement);
  private readonly error = byId('sched-error');
  private readonly create = byId('sched-create', HTMLButtonElement);
  private readonly host: ScheduleDialogHost;
  private readonly days = new Set<Weekday>();
  private readonly dayButtons = new Map<Weekday, HTMLButtonElement>();
  private task: TaskInfo | null = null;
  private busy = false;

  constructor(host: ScheduleDialogHost) {
    this.host = host;
    for (const d of WEEKDAYS) {
      const b = h('button', {
        class: 'day',
        text: WEEKDAY_WORDS[d],
        attrs: { type: 'button', 'aria-pressed': 'false' },
        on: { click: () => this.toggleDay(d) },
      });
      this.dayButtons.set(d, b);
      this.daysEl.append(b);
    }
    for (const r of this.kindRadios()) r.addEventListener('change', () => this.showKind());
    this.harness.addEventListener('change', () => this.fillWindows(true));
    this.form.addEventListener('submit', (e) => {
      e.preventDefault();
      void this.submit();
    });
    byId('sched-cancel').addEventListener('click', () => this.dialog.close());
    byId('sched-close').addEventListener('click', () => this.dialog.close());
  }

  open(task: TaskInfo, now: number): void {
    if (this.dialog.open) return;
    this.task = task;
    this.error.textContent = '';
    this.taskText.textContent = `${task.id} · ${cleanLine(task.title, 120)}`;
    this.taskText.title = cleanLine(task.title, 200);
    const interactive = task.steps.find((s) => s.mode === 'interactive' && !stepFinished(s));
    this.taskNote.textContent =
      task.steps.length === 0
        ? 'No steps yet: a run has nothing to do.'
        : interactive
          ? `Step "${cleanLine(interactive.name, 60)}" is interactive and would wait for you. Make it headless.`
          : '';
    // The next full hour, as a start for the time fields.
    const start = unixToLocal(Math.ceil(now / 3600) * 3600 + 3600);
    this.date.value = start.date;
    this.time.value = start.time;
    const local = Intl.DateTimeFormat().resolvedOptions().timeZone;
    this.days.clear();
    for (const d of WEEKDAYS) this.dayButtons.get(d)?.setAttribute('aria-pressed', 'false');
    this.repeatTime.value = start.time;
    this.zone.value = local;
    if (this.zones.childElementCount === 0) {
      this.zones.replaceChildren(...Intl.supportedValuesOf('timeZone').map((z) => h('option', { attrs: { value: z } })));
    }
    const reports = [...this.host.store.usage.keys()].sort();
    this.harness.replaceChildren(...reports.map((id) => h('option', { text: cleanLine(this.host.harnessName(id), 60), attrs: { value: id } })));
    const beforeRadio = this.kindRadios().find((r) => r.value === 'before_reset');
    if (beforeRadio) beforeRadio.disabled = reports.length === 0;
    this.beforeNote.textContent = reports.length === 0 ? 'No harness reports its usage.' : '';
    this.fillWindows(true);
    this.hours.value = '8';
    this.min.value = '20';
    this.reserve.value = '5';
    this.unknown.checked = false;
    this.grace.value = '';
    this.retry.checked = false;
    for (const r of this.kindRadios()) r.checked = r.value === 'once';
    this.showKind();
    this.dialog.showModal();
    this.date.focus();
  }

  private kindRadios(): HTMLInputElement[] {
    return [...this.form.querySelectorAll('input[name="sched-kind"]')].filter((el) => el instanceof HTMLInputElement);
  }

  private get kind(): ScheduleForm['kind'] {
    return choose(SCHEDULE_KINDS, this.kindRadios().find((r) => r.checked)?.value ?? '') ?? 'once';
  }

  private showKind(): void {
    const kind = this.kind;
    this.once.hidden = kind !== 'once';
    this.repeat.hidden = kind !== 'repeat';
    this.before.hidden = kind !== 'before_reset';
    byId('sched-zone-field').hidden = kind !== 'repeat';
    byId('sched-before-adv').hidden = kind !== 'before_reset';
    byId('sched-unknown-row').hidden = kind !== 'before_reset';
    this.error.textContent = '';
  }

  private toggleDay(d: Weekday): void {
    if (this.days.has(d)) this.days.delete(d);
    else this.days.add(d);
    this.dayButtons.get(d)?.setAttribute('aria-pressed', String(this.days.has(d)));
  }

  /**
   * Offer the window names of the picked harness's last usage read. With
   * several accounts, a plain name matches every account's window (deckd
   * follows the one that resets first), and `account · name` picks one.
   */
  private fillWindows(pick: boolean): void {
    const windows = this.host.store.usage.get(this.harness.value)?.windows ?? [];
    const plain = windows.map((w) => w.name);
    const named = windows.flatMap((w) => (w.account === undefined ? [] : [`${w.account} · ${w.name}`]));
    // deck-proto takes a window name of at most 64 bytes.
    const names = [...new Set([...plain, ...named])].filter((n) => new TextEncoder().encode(n).length <= 64);
    this.windows.replaceChildren(...names.map((n) => h('option', { attrs: { value: n } })));
    if (pick) this.window.value = names.find((n) => /week/i.test(n)) ?? names[0] ?? 'weekly';
  }

  private async submit(): Promise<void> {
    const task = this.task;
    if (this.busy || !task) return;
    const now = Math.floor(Date.now() / 1000);
    const checked = scheduleDraft(
      task.id,
      {
        kind: this.kind,
        date: this.date.value,
        time: this.time.value,
        days: [...this.days],
        repeatTime: this.repeatTime.value,
        timeZone: this.zone.value,
        harness: this.harness.value,
        window: this.window.value,
        hoursBefore: this.hours.value,
        minPercent: this.min.value,
        reservePercent: this.reserve.value,
        whenUnknownRun: this.unknown.checked,
        grace: this.grace.value,
        retryAfterReset: this.retry.checked,
      },
      now,
    );
    if (!checked.ok) {
      this.error.textContent = checked.error;
      return;
    }
    this.busy = true;
    this.create.disabled = true;
    this.create.textContent = 'Creating…';
    this.error.textContent = '';
    try {
      const made = parseScheduleInfo(await deckCall({ cmd: 'schedule_create', args: checked.value }));
      this.dialog.close();
      this.host.created(made);
    } catch (e) {
      this.error.textContent = `Could not create the schedule: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = false;
      this.create.disabled = false;
      this.create.textContent = 'Create schedule';
    }
  }
}
