// Pure helpers of the Tasks screen (SPEC 14, 15): board order and filter, step
// progress, schedule text and checks, and form values turned into wire types.
// No DOM and no bridge here, so `node --test` runs them.

import { baseName } from './text.ts';
import {
  PERMISSION_LEVELS,
  WEEKDAYS,
  type Actor,
  type Gate,
  type HarnessInfo,
  type PermissionLevel,
  type Priority,
  type RunOutcome,
  type ScheduleDraft,
  type ScheduleInfo,
  type ScheduleKind,
  type Step,
  type StepMode,
  type StepSpec,
  type StepStatus,
  type TaskDraft,
  type TaskId,
  type TaskInfo,
  type TaskPatch,
  type TaskStatus,
  type Weekday,
} from './types.ts';

/** The board's columns, left to right. Cancelled shows only behind its filter. */
export const BOARD_COLUMNS = ['backlog', 'ready', 'running', 'blocked', 'done'] as const satisfies readonly TaskStatus[];

export const STATUS_WORDS: Record<TaskStatus, string> = {
  backlog: 'Backlog',
  ready: 'Ready',
  running: 'Running',
  blocked: 'Blocked',
  review: 'Review',
  done: 'Done',
  cancelled: 'Cancelled',
};

export const STEP_WORDS: Record<StepStatus, string> = {
  pending: 'Pending',
  waiting: 'Waits for your OK',
  running: 'Running',
  done: 'Done',
  failed: 'Failed',
  interrupted: 'Interrupted',
  skipped: 'Skipped',
};

export const OUTCOME_WORDS: Record<RunOutcome, string> = {
  started: 'Started',
  finished: 'Finished',
  skipped: 'Skipped',
  missed: 'Missed',
  failed: 'Failed',
  stopped: 'Stopped',
};

export const ACTOR_WORDS: Record<Actor, string> = {
  you: 'You',
  manager: 'Manager',
  telegram: 'Telegram',
  cli: 'CLI',
  agent: 'Agent',
  deck: 'Deck',
};

export const WEEKDAY_WORDS: Record<Weekday, string> = {
  mon: 'Mon',
  tue: 'Tue',
  wed: 'Wed',
  thu: 'Thu',
  fri: 'Fri',
  sat: 'Sat',
  sun: 'Sun',
};

const PRIORITY_RANK: Record<Priority, number> = { high: 0, normal: 1, low: 2 };

/** A new task's spec (SPEC 14.3). */
export const SPEC_TEMPLATE = '## Goal\n## Context\n## Acceptance criteria\n- [ ]\n## Constraints\n## Out of scope\n';

/** The values a step prompt may hold (SPEC 15.2). */
export const PLACEHOLDERS = ['{{task.title}}', '{{task.spec}}', '{{prev.result}}', '{{changes}}', '{{workdir}}'] as const;

/** The value of `values` equal to `v`, or undefined. Narrows a form field's string. */
export function choose<T extends string>(values: readonly T[], v: string): T | undefined {
  return values.find((x) => x === v);
}

// ---- board ----

export interface BoardFilter {
  /** Words, `#label`, `repo:name` and `prio:high` (SPEC 14.4). */
  text: string;
  /** One label, or '' for all. */
  label: string;
  /** One repo folder, or '' for all. */
  repo: string;
  cancelled: boolean;
}

/** True when the task passes the filter's text, label and repo. */
export function matchesFilter(task: TaskInfo, filter: BoardFilter): boolean {
  if (filter.label && !task.labels.includes(filter.label)) return false;
  if (filter.repo && task.repo !== filter.repo) return false;
  const repo = task.repo ? baseName(task.repo).toLowerCase() : '';
  const hay = `${task.id} ${task.title} ${task.labels.join(' ')} ${repo}`.toLowerCase();
  for (const token of filter.text.toLowerCase().split(/\s+/).filter(Boolean)) {
    if (token.startsWith('#') && token.length > 1) {
      if (!task.labels.includes(token.slice(1))) return false;
    } else if (token.startsWith('repo:') && token.length > 5) {
      if (!repo.includes(token.slice(5))) return false;
    } else if (token.startsWith('prio:') && token.length > 5) {
      if (task.priority !== token.slice(5)) return false;
    } else if (!hay.includes(token)) {
      return false;
    }
  }
  return true;
}

/**
 * The cards of each column: queued tasks first in queue order, then by
 * priority, then the most recently changed.
 */
export function boardColumns(
  tasks: Iterable<TaskInfo>,
  queue: readonly TaskId[],
  filter: BoardFilter,
): Map<TaskStatus, TaskInfo[]> {
  const out = new Map<TaskStatus, TaskInfo[]>();
  for (const s of BOARD_COLUMNS) out.set(s, []);
  if (filter.cancelled) out.set('cancelled', []);
  const rank = (id: TaskId): number => {
    const i = queue.indexOf(id);
    return i === -1 ? Number.MAX_SAFE_INTEGER : i;
  };
  for (const t of tasks) {
    // A task from before the board had no Review column shows as Done.
    if (matchesFilter(t, filter)) out.get(t.status === 'review' ? 'done' : t.status)?.push(t);
  }
  for (const list of out.values()) {
    list.sort((a, b) => rank(a.id) - rank(b.id) || PRIORITY_RANK[a.priority] - PRIORITY_RANK[b.priority] || b.updated - a.updated);
  }
  return out;
}

/** A step that has run to its end, or was skipped. */
export function stepFinished(step: Step): boolean {
  return step.state.status === 'done' || step.state.status === 'skipped';
}

/** The step that runs, waits, or comes next: the first one not finished. */
export function currentStep(task: TaskInfo): { step: Step; index: number } | null {
  const index = task.steps.findIndex((s) => !stepFinished(s));
  const step = task.steps[index];
  return step ? { step, index } : null;
}

/** A to-do with no agent work: no steps, no repo, no workspace. It shows as a title with a box to tick. */
export function isPlain(task: TaskInfo): boolean {
  return task.steps.length === 0 && !task.repo && !task.workspace;
}

/** "2/3 · review": finished steps, all steps and the current step's name. Empty without steps. */
export function progressText(task: TaskInfo): string {
  if (task.steps.length === 0) return '';
  const done = task.steps.filter(stepFinished).length;
  const current = currentStep(task);
  return current ? `${done}/${task.steps.length} · ${current.step.name}` : `${done}/${task.steps.length}`;
}

/** The earliest next run of the task's active schedules, Unix seconds. */
export function nextRun(schedules: Iterable<ScheduleInfo>, task: TaskId): number | undefined {
  let best: number | undefined;
  for (const s of schedules) {
    if (s.task !== task || s.paused || s.next_run === undefined) continue;
    if (best === undefined || s.next_run < best) best = s.next_run;
  }
  return best;
}

/**
 * The parts of the spec template that are empty (SPEC 14.3): a move to Ready
 * warns about them. A missing heading counts as empty.
 */
export function specGaps(spec: string): string[] {
  const sections = new Map<string, string[]>();
  let current: string[] | null = null;
  for (const line of spec.split('\n')) {
    const head = /^##\s+(.*)$/.exec(line.trim());
    if (head) {
      current = [];
      sections.set((head[1] ?? '').trim().toLowerCase(), current);
    } else if (current) {
      current.push(line);
    }
  }
  // A list item or checkbox with nothing after it, like the template's "- [ ]", is empty.
  const empty = (name: string): boolean =>
    !(sections.get(name) ?? []).some((line) => line.replace(/^\s*[-*]\s*(\[[ xX]?\])?/, '').trim() !== '');
  return ['goal', 'acceptance criteria'].filter(empty);
}

// ---- times ----

const DAY_NAMES = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'] as const;
const MONTH_NAMES = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'] as const;

function pad(n: number): string {
  return String(n).padStart(2, '0');
}

function hhmm(d: Date): string {
  return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** "Tue 9 Dec 21:00" in local time; the year is added when it is not this year's. */
export function dayTime(secs: number, now: number): string {
  const d = new Date(secs * 1000);
  const year = d.getFullYear() === new Date(now * 1000).getFullYear() ? '' : ` ${d.getFullYear()}`;
  return `${DAY_NAMES[d.getDay()] ?? ''} ${d.getDate()} ${MONTH_NAMES[d.getMonth()] ?? ''}${year} ${hhmm(d)}`;
}

/** A short local time for a badge: "21:00" today, "Tue 21:00" this week, else "9 Dec 21:00". */
export function shortWhen(secs: number, now: number): string {
  const d = new Date(secs * 1000);
  const today = new Date(now * 1000);
  const days = (new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime() - new Date(today.getFullYear(), today.getMonth(), today.getDate()).getTime()) / 86_400_000;
  if (days === 0) return hhmm(d);
  if (days > 0 && days < 7) return `${DAY_NAMES[d.getDay()] ?? ''} ${hhmm(d)}`;
  return `${d.getDate()} ${MONTH_NAMES[d.getMonth()] ?? ''} ${hhmm(d)}`;
}

/** "in 3 h 5 min", "2 d 4 h ago", "now". */
export function relTime(secs: number, now: number): string {
  const delta = secs - now;
  const a = Math.abs(delta);
  if (a < 60) return 'now';
  let text: string;
  if (a < 3600) {
    text = `${Math.floor(a / 60)} min`;
  } else if (a < 86_400) {
    const m = Math.floor((a % 3600) / 60);
    text = `${Math.floor(a / 3600)} h${m ? ` ${m} min` : ''}`;
  } else {
    const h = Math.floor((a % 86_400) / 3600);
    text = `${Math.floor(a / 86_400)} d${h ? ` ${h} h` : ''}`;
  }
  return delta > 0 ? `in ${text}` : `${text} ago`;
}

/** Unix seconds for a local date ("2026-12-09") and time ("21:00"); null when either is bad. */
export function localToUnix(date: string, time: string): number | null {
  const dm = /^(\d{4})-(\d{2})-(\d{2})$/.exec(date);
  const tm = /^(\d{2}):(\d{2})$/.exec(time);
  if (!dm || !tm) return null;
  const [y, mo, d, h, mi] = [dm[1], dm[2], dm[3], tm[1], tm[2]].map(Number);
  if (y === undefined || mo === undefined || d === undefined || h === undefined || mi === undefined) return null;
  const at = new Date(y, mo - 1, d, h, mi);
  // Date rolls 31 Feb over into March: refuse what does not come back the same.
  if (at.getFullYear() !== y || at.getMonth() !== mo - 1 || at.getDate() !== d || at.getHours() !== h || at.getMinutes() !== mi) {
    return null;
  }
  return Math.floor(at.getTime() / 1000);
}

/** The local date and time inputs' values for Unix seconds. */
export function unixToLocal(secs: number): { date: string; time: string } {
  const d = new Date(secs * 1000);
  return { date: `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`, time: hhmm(d) };
}

// ---- schedules ----

function daysText(days: readonly Weekday[]): string {
  const set = new Set(days);
  const has = (list: readonly Weekday[]): boolean => set.size === list.length && list.every((d) => set.has(d));
  if (has(WEEKDAYS)) return 'Every day';
  if (has(['mon', 'tue', 'wed', 'thu', 'fri'])) return 'Weekdays';
  if (has(['sat', 'sun'])) return 'Weekends';
  return WEEKDAYS.filter((d) => set.has(d))
    .map((d) => WEEKDAY_WORDS[d])
    .join(', ');
}

/**
 * When a schedule runs, in words: "Once on Tue 9 Dec 21:00",
 * "Mon, Fri at 07:30 Europe/Berlin", "Before agy 'weekly' resets: last 8 h, run if ≥ 20 %, keep 5 %".
 */
export function scheduleSummary(k: ScheduleKind, now: number): string {
  switch (k.kind) {
    case 'once':
      return `Once on ${dayTime(k.at, now)}`;
    case 'repeat':
      return `${daysText(k.days)} at ${k.time} ${k.time_zone}`;
    case 'before_reset':
      return (
        `Before ${k.harness} '${k.window}' resets: last ${k.hours_before} h, ` +
        `run if ≥ ${k.min_percent} %, keep ${k.reserve_percent} %${k.when_unknown_run ? ', run when unknown' : ''}`
      );
    default: {
      const _exhaustive: never = k;
      return _exhaustive;
    }
  }
}

export type Checked<T> = { ok: true; value: T } | { ok: false; error: string };

/** What the New schedule dialog holds, as typed. */
export interface ScheduleForm {
  kind: ScheduleKind['kind'];
  date: string;
  time: string;
  days: Weekday[];
  repeatTime: string;
  timeZone: string;
  harness: string;
  window: string;
  hoursBefore: string;
  minPercent: string;
  reservePercent: string;
  whenUnknownRun: boolean;
  grace: string;
  retryAfterReset: boolean;
}

/** A whole number typed in a field, or null. */
function wholeNumber(s: string): number | null {
  const t = s.trim();
  return /^\d{1,9}$/.test(t) ? Number(t) : null;
}

function bytes(s: string): number {
  return new TextEncoder().encode(s).length;
}

/** An IANA zone the way deck-proto checks it, and one this window's clock knows. */
export function validTimeZone(zone: string): boolean {
  const shape =
    zone.length > 0 &&
    zone.length <= 64 &&
    !/^[/.-]/.test(zone) &&
    !zone.includes('..') &&
    /^[A-Za-z0-9_+/-]+$/.test(zone);
  if (!shape) return false;
  try {
    new Intl.DateTimeFormat('en', { timeZone: zone });
    return true;
  } catch {
    return false;
  }
}

function scheduleKindOf(form: ScheduleForm, now: number): Checked<ScheduleKind> {
  switch (form.kind) {
    case 'once': {
      const at = localToUnix(form.date, form.time);
      if (at === null) return { ok: false, error: 'Pick a date and a time.' };
      if (at <= now) return { ok: false, error: 'Pick a time in the future.' };
      return { ok: true, value: { kind: 'once', at } };
    }
    case 'repeat': {
      const days = WEEKDAYS.filter((d) => form.days.includes(d));
      if (days.length === 0) return { ok: false, error: 'Pick at least one day.' };
      const tm = /^([01]\d|2[0-3]):[0-5]\d$/.exec(form.repeatTime);
      if (!tm) return { ok: false, error: 'Pick a time as HH:MM.' };
      const zone = form.timeZone.trim();
      if (!validTimeZone(zone)) return { ok: false, error: `Unknown time zone "${zone.slice(0, 64)}".` };
      return { ok: true, value: { kind: 'repeat', days, time: form.repeatTime, time_zone: zone } };
    }
    case 'before_reset': {
      if (!/^[a-z0-9][a-z0-9-]{0,31}$/.test(form.harness)) return { ok: false, error: 'Pick a harness.' };
      const window = form.window.trim();
      if (!window) return { ok: false, error: 'Name the usage window, for example weekly.' };
      if (bytes(window) > 64 || /\p{Cc}/u.test(window)) return { ok: false, error: 'The window name must be plain text of at most 64 bytes.' };
      const hours = wholeNumber(form.hoursBefore);
      if (hours === null || hours < 1 || hours > 168) return { ok: false, error: 'Hours before the reset must be 1 to 168.' };
      const min = wholeNumber(form.minPercent);
      const reserve = wholeNumber(form.reservePercent);
      if (min === null || reserve === null || min > 100 || reserve >= min) {
        return { ok: false, error: 'The reserve must be below the least percent left, both 0 to 100.' };
      }
      return {
        ok: true,
        value: {
          kind: 'before_reset',
          harness: form.harness,
          window,
          hours_before: hours,
          min_percent: min,
          reserve_percent: reserve,
          when_unknown_run: form.whenUnknownRun,
        },
      };
    }
    default: {
      const _exhaustive: never = form.kind;
      return _exhaustive;
    }
  }
}

/** A schedule draft from the dialog, checked the way deck-proto checks it. */
export function scheduleDraft(task: TaskId, form: ScheduleForm, now: number): Checked<ScheduleDraft> {
  const kind = scheduleKindOf(form, now);
  if (!kind.ok) return kind;
  let grace: number | undefined;
  if (form.grace.trim() !== '') {
    const g = wholeNumber(form.grace);
    if (g === null || g > 1440) return { ok: false, error: 'Grace must be 0 to 1440 minutes.' };
    grace = g;
  }
  const draft: ScheduleDraft = { ...kind.value, task, retry_after_reset: form.retryAfterReset };
  if (grace !== undefined) draft.grace_minutes = grace;
  return { ok: true, value: draft };
}

// ---- task form ----

/** One step in the steps editor, as typed. */
export interface StepForm {
  name: string;
  harness: string;
  model: string;
  effort: string;
  /** '' takes the host's default. */
  permission: PermissionLevel | '';
  mode: StepMode;
  readonly: boolean;
  gate: Gate;
  prompt: string;
  maxMinutes: string;
}

export interface TaskForm {
  title: string;
  spec: string;
  priority: Priority;
  /** Comma or space separated. */
  labels: string;
  /** A repo folder, or ''. */
  repo: string;
  /** One path or glob per line. */
  scope: string;
  steps: StepForm[];
}

/** The checked values of a task form. */
export interface TaskValues {
  title: string;
  spec: string;
  priority: Priority;
  labels: string[];
  repo: string | null;
  scope: string[];
  steps: StepSpec[];
}

export function stepForm(s: StepSpec): StepForm {
  return {
    name: s.name,
    harness: s.harness,
    model: s.model ?? '',
    effort: s.effort ?? '',
    permission: s.permission ?? '',
    mode: s.mode,
    readonly: s.readonly,
    gate: s.gate,
    prompt: s.prompt,
    maxMinutes: s.max_minutes === undefined ? '' : String(s.max_minutes),
  };
}

/** A new step for the editor: omp when installed, else the first installed harness; interactive, the host's permission. */
export function newStepForm(index: number, harnesses: readonly HarnessInfo[]): StepForm {
  const installed = harnesses.filter((x) => x.installed);
  const harness = installed.find((x) => x.id === 'omp') ?? installed[0] ?? harnesses[0];
  return {
    name: index === 0 ? 'implement' : `step ${index + 1}`,
    harness: harness?.id ?? '',
    model: '',
    effort: '',
    permission: '',
    mode: 'interactive',
    readonly: false,
    gate: 'auto',
    prompt: index === 0 ? 'Implement this task.\n\n{{task.spec}}' : '',
    maxMinutes: '',
  };
}

/**
 * Switch a step to headless or back. deckd refuses a headless step with
 * permission normal, since nobody is there to say yes, so headless starts at auto.
 */
export function withMode(step: StepForm, mode: StepMode): StepForm {
  const permission = mode === 'headless' && (step.permission === '' || step.permission === 'normal') ? 'auto' : step.permission;
  return { ...step, mode, permission };
}

/** The spec of a saved step, without its state, with keys in one order so specs compare as JSON. */
export function specOf(s: StepSpec): StepSpec {
  const out: StepSpec = { name: s.name, harness: s.harness, mode: s.mode, readonly: s.readonly, gate: s.gate, prompt: s.prompt };
  if (s.model !== undefined) out.model = s.model;
  if (s.effort !== undefined) out.effort = s.effort;
  if (s.permission !== undefined) out.permission = s.permission;
  if (s.max_minutes !== undefined) out.max_minutes = s.max_minutes;
  return out;
}

// Rust's char::is_control: C0, DEL and C1. The spec and prompts may hold newlines and tabs.
const CONTROL = /\p{Cc}/u;
const CONTROL_IN_TEXT = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/;
const SLUG = /^[a-z0-9][a-z0-9-]*$/;
const MODEL = /^[A-Za-z0-9._:/@+][A-Za-z0-9._:/@+-]{0,127}$/;

function checkTitle(what: string, title: string): string | null {
  const n = Array.from(title.trim()).length;
  if (n === 0 || n > 200) return `${what} must have 1 to 200 characters.`;
  if (CONTROL.test(title)) return `${what} has a control character.`;
  return null;
}

function checkStep(s: StepForm, n: number): Checked<StepSpec> {
  const bad = (error: string): Checked<StepSpec> => ({ ok: false, error: `Step ${n}: ${error}` });
  const nameError = checkTitle('the name', s.name);
  if (nameError) return bad(nameError);
  if (!SLUG.test(s.harness) || s.harness.length > 32) return bad('pick a harness.');
  const model = s.model.trim();
  if (model && !MODEL.test(model)) return bad(`"${model.slice(0, 40)}" is not a model name.`);
  if (s.effort && (!SLUG.test(s.effort) || s.effort.length > 16)) return bad('pick an effort from the list.');
  if (!s.prompt.trim()) return bad('write a prompt.');
  if (bytes(s.prompt) > 32 * 1024) return bad('the prompt is longer than 32 KiB.');
  if (CONTROL_IN_TEXT.test(s.prompt)) return bad('the prompt has a control character.');
  let max: number | undefined;
  if (s.maxMinutes.trim() !== '') {
    const m = wholeNumber(s.maxMinutes);
    if (m === null || m < 1 || m > 1440) return bad('max minutes must be 1 to 1440.');
    max = m;
  }
  const spec: StepSpec = { name: s.name.trim(), harness: s.harness, mode: s.mode, readonly: s.readonly, gate: s.gate, prompt: s.prompt };
  if (model) spec.model = model;
  if (s.effort) spec.effort = s.effort;
  const permission = choose(PERMISSION_LEVELS, s.permission);
  if (permission) spec.permission = permission;
  if (max !== undefined) spec.max_minutes = max;
  return { ok: true, value: specOf(spec) };
}

/** Labels from "ui, api #docs": lowercase slugs, at most 12, each once. */
export function parseLabels(text: string): Checked<string[]> {
  const labels = [...new Set(text.split(/[\s,]+/).map((l) => l.replace(/^#/, '').toLowerCase()).filter(Boolean))];
  const bad = labels.find((l) => !SLUG.test(l) || l.length > 32);
  if (bad !== undefined) return { ok: false, error: `"${bad.slice(0, 40)}" is not a label: use a-z, 0-9 and -, at most 32.` };
  if (labels.length > 12) return { ok: false, error: 'At most 12 labels.' };
  return { ok: true, value: labels };
}

/** Scope paths, one per line: relative, no "..", at most 32. */
export function parseScope(text: string): Checked<string[]> {
  const paths = text
    .split('\n')
    .map((l) => l.trim())
    .filter(Boolean);
  const bad = paths.find((p) => p.startsWith('/') || p.split('/').includes('..') || bytes(p) > 200 || CONTROL.test(p));
  if (bad !== undefined) return { ok: false, error: `Bad scope path "${bad.slice(0, 60)}": use a relative path or glob.` };
  if (paths.length > 32) return { ok: false, error: 'At most 32 scope paths.' };
  return { ok: true, value: paths };
}

/** Check a task form the way deck-proto checks a draft or a patch. */
export function checkTaskForm(form: TaskForm): Checked<TaskValues> {
  const titleError = checkTitle('The title', form.title);
  if (titleError) return { ok: false, error: titleError };
  if (bytes(form.spec) > 64 * 1024) return { ok: false, error: 'The spec is longer than 64 KiB.' };
  if (CONTROL_IN_TEXT.test(form.spec)) return { ok: false, error: 'The spec has a control character.' };
  const labels = parseLabels(form.labels);
  if (!labels.ok) return labels;
  const scope = parseScope(form.scope);
  if (!scope.ok) return scope;
  if (form.repo && !form.repo.startsWith('/')) return { ok: false, error: 'The repo must be an absolute folder.' };
  if (form.steps.length > 12) return { ok: false, error: 'At most 12 steps.' };
  const steps: StepSpec[] = [];
  for (const [i, s] of form.steps.entries()) {
    const checked = checkStep(s, i + 1);
    if (!checked.ok) return checked;
    steps.push(checked.value);
  }
  return {
    ok: true,
    value: {
      title: form.title.trim(),
      spec: form.spec,
      priority: form.priority,
      labels: labels.value,
      repo: form.repo || null,
      scope: scope.value,
      steps,
    },
  };
}

/** A new task from checked values. */
export function taskDraft(v: TaskValues, status: 'backlog' | 'ready'): TaskDraft {
  const draft: TaskDraft = { title: v.title, spec: v.spec, priority: v.priority, labels: v.labels, scope: v.scope, steps: v.steps, status };
  if (v.repo) draft.repo = v.repo;
  return draft;
}

function same(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Only the fields that differ from the task. Steps are sent only when they
 * changed, since deckd refuses a step change while a step runs.
 */
export function taskPatch(task: TaskInfo, v: TaskValues): TaskPatch {
  const patch: TaskPatch = {};
  if (v.title !== task.title) patch.title = v.title;
  if (v.spec !== task.spec) patch.spec = v.spec;
  if (v.priority !== task.priority) patch.priority = v.priority;
  if (!same(v.labels, task.labels)) patch.labels = v.labels;
  if (v.repo !== (task.repo ?? null)) patch.repo = v.repo;
  if (!same(v.scope, task.scope)) patch.scope = v.scope;
  if (!same(v.steps, task.steps.map(specOf))) patch.steps = v.steps;
  return patch;
}
