import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Store } from '../src/store.ts';
import {
  boardColumns,
  checkTaskForm,
  isPlain,
  localToUnix,
  progressText,
  scheduleDraft,
  scheduleSummary,
  specGaps,
  SPEC_TEMPLATE,
  stepForm,
  taskPatch,
  withMode,
} from '../src/taskdata.ts';
import {
  WireError,
  parseEventFrame,
  parseHistory,
  parseQueue,
  parseScheduleInfo,
  parseScheduleList,
  parseTaskId,
  parseTaskInfo,
  parseTaskList,
  parseUsageList,
  parseUsageReport,
} from '../src/wire.ts';

function refused(fn: () => unknown, where: RegExp): void {
  assert.throws(fn, (e: unknown) => e instanceof WireError && where.test(e.message));
}

/** A task the way deckd sends it, with every optional field. */
function fullTask(): Record<string, unknown> {
  return {
    id: 'T-42',
    title: 'Fix the login form',
    spec: '## Goal\nWork.\n',
    status: 'blocked',
    priority: 'high',
    labels: ['ui', 'auth'],
    repo: '/r/app',
    workspace: { folder: '/r/app-t42', laptop_folder: '/r/app-t42', branch: 'cd/t42' },
    scope: ['src/login/**'],
    steps: [
      {
        name: 'implement',
        harness: 'claude',
        model: 'opus',
        effort: 'high',
        permission: 'auto',
        mode: 'headless',
        readonly: false,
        gate: 'auto',
        prompt: 'Do it.\n\n{{task.spec}}',
        max_minutes: 60,
        state: { status: 'done', pane: 'p7', exit: 0, result: 'All done.', started: 100, ended: 200 },
      },
      {
        name: 'review',
        harness: 'agy',
        mode: 'headless',
        readonly: true,
        gate: 'manual',
        prompt: 'Review {{changes}}',
        state: { status: 'waiting' },
      },
    ],
    blocked: 'waits for your OK',
    created_by: 'manager',
    created: 10,
    updated: 300,
    started: 100,
    done: 400,
    queued: 0,
  };
}

test('a task with every field parses, with its steps flattened', () => {
  const t = parseTaskInfo(fullTask());
  assert.deepEqual(t, fullTask());
  assert.equal(t.steps[0]?.state.pane, 'p7');
});

test('missing optional task and step fields take deck-proto defaults', () => {
  const t = parseTaskInfo({
    id: 'T-1',
    title: 't',
    spec: '',
    status: 'backlog',
    priority: 'normal',
    created_by: 'you',
    created: 1,
    updated: 1,
    repo: null,
    steps: [{ name: 's', harness: 'omp', prompt: 'p' }],
  });
  assert.deepEqual(t, {
    id: 'T-1',
    title: 't',
    spec: '',
    status: 'backlog',
    priority: 'normal',
    labels: [],
    scope: [],
    steps: [{ name: 's', harness: 'omp', mode: 'interactive', readonly: false, gate: 'auto', prompt: 'p', state: { status: 'pending' } }],
    created_by: 'you',
    created: 1,
    updated: 1,
  });
  assert.ok(!('repo' in t) && !('workspace' in t) && !('queued' in t));
});

test('bad enum strings in tasks are refused and the error names the field', () => {
  const step = (more: Record<string, unknown>): Record<string, unknown> => ({ ...fullTask(), steps: [{ name: 's', harness: 'h', prompt: 'p', ...more }] });
  refused(() => parseTaskInfo({ ...fullTask(), status: 'doing' }), /^task\.status: want one of backlog/);
  refused(() => parseTaskInfo({ ...fullTask(), priority: 'urgent' }), /^task\.priority/);
  refused(() => parseTaskInfo({ ...fullTask(), created_by: 'robot' }), /^task\.created_by/);
  refused(() => parseTaskInfo(step({ mode: 'batch' })), /^task\.steps\[0\]\.mode/);
  refused(() => parseTaskInfo(step({ gate: 'always' })), /^task\.steps\[0\]\.gate/);
  refused(() => parseTaskInfo(step({ permission: 'yolo' })), /^task\.steps\[0\]\.permission/);
  refused(() => parseTaskInfo(step({ state: { status: 'paused' } })), /^task\.steps\[0\]\.state\.status/);
  refused(() => parseTaskInfo(step({ state: { pane: 'p01' } })), /^task\.steps\[0\]\.state\.pane: want a pane id/);
  refused(() => parseTaskInfo({ ...fullTask(), queued: -1 }), /^task\.queued/);
  refused(() => parseTaskInfo({ ...fullTask(), workspace: { branch: 'x' } }), /^task\.workspace\.folder/);
});

test('task and schedule ids follow the deck-proto rule', () => {
  assert.equal(parseTaskId('T-1'), 'T-1');
  for (const bad of ['T-0', 'T-01', 't-1', 'T1', 'T-', 'T-1234567890123', 'S-1', 7]) {
    refused(() => parseTaskId(bad), /^task id: want a task id/);
  }
  refused(() => parseTaskInfo({ ...fullTask(), id: 'T-007' }), /^task\.id/);
  refused(() => parseQueue(['T-1', 'x']), /^queue\[1\]: want a task id/);
  assert.deepEqual(parseQueue(['T-3', 'T-1']), ['T-3', 'T-1']);
});

const repeat = {
  id: 'S-2',
  task: 'T-42',
  kind: 'repeat',
  days: ['mon', 'fri'],
  time: '07:30',
  time_zone: 'Europe/Berlin',
  grace_minutes: 60,
  retry_after_reset: false,
  paused: false,
  next_run: 2000,
  last: { planned_at: 1000, started_at: 1001, outcome: 'finished' },
  created: 5,
};

test('schedules parse each kind with its fields flat next to the schedule fields', () => {
  assert.deepEqual(parseScheduleInfo(repeat), repeat);
  const once = { id: 'S-1', task: 'T-1', kind: 'once', at: 1765310400, grace_minutes: 30, retry_after_reset: true, paused: true, created: 1 };
  assert.deepEqual(parseScheduleInfo(once), once);
  const before = {
    id: 'S-3',
    task: 'T-1',
    kind: 'before_reset',
    harness: 'agy',
    window: 'weekly',
    hours_before: 8,
    min_percent: 20,
    reserve_percent: 5,
    grace_minutes: 60,
    retry_after_reset: false,
    paused: false,
    last: { planned_at: 9, outcome: 'skipped', reason: 'agy had 6 % left, below your 20 %' },
    created: 1,
  };
  assert.deepEqual(parseScheduleInfo(before), { ...before, when_unknown_run: false });
  assert.equal(parseScheduleList([once, repeat]).length, 2);
});

test('bad schedule shapes are refused', () => {
  refused(() => parseScheduleInfo({ ...repeat, kind: 'monthly' }), /^schedule\.kind: want one of once, repeat, before_reset/);
  refused(() => parseScheduleInfo({ ...repeat, days: ['mon', 'funday'] }), /^schedule\.days\[1\]/);
  refused(() => parseScheduleInfo({ ...repeat, last: { planned_at: 1, outcome: 'exploded' } }), /^schedule\.last\.outcome/);
  refused(() => parseScheduleInfo({ ...repeat, id: 'S-0' }), /^schedule\.id: want a schedule id/);
  refused(() => parseScheduleInfo({ ...repeat, kind: 'once' }), /^schedule\.at/);
  refused(() => parseScheduleInfo({ ...repeat, paused: 'no' }), /^schedule\.paused/);
});

test('usage reports parse; a missing window list is empty and percents stay in range', () => {
  const r = { harness: 'agy', read_at: 50, windows: [{ name: 'weekly', remaining_percent: 38, resets_at: 99 }, { name: 'five hours' }], error: 'x' };
  assert.deepEqual(parseUsageReport(r), r);
  assert.deepEqual(parseUsageList([{ harness: 'omp', read_at: 1 }]), [{ harness: 'omp', read_at: 1, windows: [] }]);
  refused(() => parseUsageReport({ ...r, windows: [{ name: 'w', remaining_percent: 300 }] }), /^usage report\.windows\[0\]\.remaining_percent/);
  refused(() => parseUsageReport({ ...r, read_at: 'now' }), /^usage report\.read_at/);
});

test('usage reports carry accounts and plain states', () => {
  const accounts = {
    harness: 'omp',
    read_at: 5,
    windows: [{ name: 'Claude 7 Day', account: 'anthropic · one@example.com', remaining_percent: 14, resets_at: 99 }],
    accounts_without_usage: ['anthropic · two@example.com'],
  };
  assert.deepEqual(parseUsageReport(accounts), accounts);
  // An empty list reads like a missing one.
  assert.deepEqual(parseUsageReport({ ...accounts, accounts_without_usage: [] }), { harness: 'omp', read_at: 5, windows: accounts.windows });
  const missing = { harness: 'agy', read_at: 5, windows: [], error: 'Antigravity CLI is not installed on this host', state: 'not_installed' };
  assert.deepEqual(parseUsageReport(missing), missing);
  refused(() => parseUsageReport({ ...missing, state: 'asleep' }), /^usage report\.state/);
});

test('history entries parse and refuse an unknown actor', () => {
  assert.deepEqual(parseHistory([{ at: 3, who: 'telegram', text: 'moved' }]), [{ at: 3, who: 'telegram', text: 'moved' }]);
  refused(() => parseHistory([{ at: 3, who: 'ghost', text: 'x' }]), /^history\[0\]\.who/);
  assert.equal(parseTaskList([fullTask()]).length, 1);
});

test('the six task events parse', () => {
  const f = (event: string, payload: unknown) => parseEventFrame({ event, payload, seq: [7, 9] });
  assert.equal(f('task_updated', fullTask()).event, 'task_updated');
  assert.deepEqual(f('task_removed', { task: 'T-42' }).payload, { task: 'T-42' });
  assert.deepEqual(f('queue_changed', { order: ['T-2', 'T-1'] }).payload, { order: ['T-2', 'T-1'] });
  assert.deepEqual(f('schedule_updated', repeat).payload, repeat);
  assert.deepEqual(f('schedule_removed', { schedule: 'S-2' }).payload, { schedule: 'S-2' });
  assert.deepEqual(f('usage_updated', { harness: 'agy', read_at: 1, windows: [] }).payload, { harness: 'agy', read_at: 1, windows: [] });
  refused(() => f('task_removed', { task: 'T-x' }), /^event\.payload\.task/);
  refused(() => f('queue_changed', { order: 'T-1' }), /^event\.payload\.order: want a list/);
  refused(() => f('task_updated', { ...fullTask(), status: 'archived' }), /^event\.payload\.status/);
});

test('the store keeps tasks, the queue, schedules and usage fresh from events', () => {
  const s = new Store();
  s.applySnapshot({ boot: 7, seq: [7, 1], panes: [] });
  s.setTasks(parseTaskList([fullTask(), { ...fullTask(), id: 'T-2', status: 'ready' }]));
  s.queue = parseQueue(['T-42', 'T-2']);
  s.setSchedules([parseScheduleInfo(repeat)]);
  const upd = s.applyFrame(parseEventFrame({ event: 'task_updated', payload: { ...fullTask(), status: 'review', updated: 500 }, seq: [7, 2] }));
  assert.equal(upd.status, 'applied');
  assert.deepEqual(upd.change, { type: 'task', task: s.tasks.get(parseTaskId('T-42')), from: 'blocked' });
  s.applyFrame(parseEventFrame({ event: 'task_removed', payload: { task: 'T-42' }, seq: [7, 3] }));
  assert.deepEqual([...s.tasks.keys()], ['T-2']);
  assert.deepEqual(s.queue, ['T-2'], 'an archived task leaves the queue');
  s.applyFrame(parseEventFrame({ event: 'schedule_removed', payload: { schedule: 'S-2' }, seq: [7, 4] }));
  assert.equal(s.schedules.size, 0);
  s.applyFrame(parseEventFrame({ event: 'usage_updated', payload: { harness: 'agy', read_at: 9, windows: [] }, seq: [7, 5] }));
  assert.equal(s.usage.get('agy')?.read_at, 9);
  // An answer older than what an event brought does not win.
  const t2 = s.tasks.get(parseTaskId('T-2'));
  s.applyFrame(parseEventFrame({ event: 'task_updated', payload: { ...fullTask(), id: 'T-2', status: 'running', updated: 900 }, seq: [7, 6] }));
  if (t2) s.upsertTask(t2);
  assert.equal(s.tasks.get(parseTaskId('T-2'))?.status, 'running');
});

// ---- helpers of the board, the panel and the schedule dialog ----

function task(id: string, more: Record<string, unknown> = {}) {
  return parseTaskInfo({ ...fullTask(), id, queued: null, ...more });
}

test('the board puts queued tasks first, hides Cancelled, and filters by words, #label, repo: and prio:', () => {
  const tasks = [
    task('T-1', { status: 'ready', priority: 'low', labels: ['api'], repo: '/r/api', updated: 9 }),
    task('T-2', { status: 'ready', priority: 'high', labels: ['ui'], updated: 1 }),
    task('T-3', { status: 'ready', priority: 'normal', labels: [], updated: 5 }),
    task('T-4', { status: 'cancelled' }),
  ];
  const queue = [parseTaskId('T-3')];
  const all = { text: '', label: '', repo: '', cancelled: false };
  const cols = boardColumns(tasks, queue, all);
  assert.deepEqual(cols.get('ready')?.map((t) => t.id), ['T-3', 'T-2', 'T-1']);
  assert.ok(!cols.has('cancelled'));
  assert.deepEqual(boardColumns(tasks, queue, { ...all, cancelled: true }).get('cancelled')?.map((t) => t.id), ['T-4']);
  const ids = (text: string) => boardColumns(tasks, queue, { ...all, text }).get('ready')?.map((t) => t.id);
  assert.deepEqual(ids('#api'), ['T-1']);
  assert.deepEqual(ids('repo:app prio:high'), ['T-2']);
  assert.deepEqual(ids('login t-3'), ['T-3']);
  assert.deepEqual(boardColumns(tasks, queue, { ...all, label: 'ui' }).get('ready')?.map((t) => t.id), ['T-2']);
});

test('a task without steps, repo or workspace is a plain to-do', () => {
  const plain = { steps: [], repo: null, workspace: null };
  assert.ok(isPlain(task('T-1', plain)));
  assert.ok(!isPlain(task('T-1', { ...plain, steps: fullTask()['steps'] })));
  assert.ok(!isPlain(task('T-1', { ...plain, repo: '/r/app' })));
  assert.ok(!isPlain(task('T-1', { ...plain, workspace: { folder: '/w' } })));
});

test('step progress counts finished steps and names the current one', () => {
  assert.equal(progressText(task('T-1')), '1/2 · review');
  assert.equal(progressText(task('T-1', { steps: [] })), '');
});

test('schedule summaries read like the spec examples', () => {
  const now = localToUnix('2025-12-01', '08:00') ?? 0;
  const at = localToUnix('2025-12-09', '21:00') ?? 0;
  assert.equal(scheduleSummary({ kind: 'once', at }, now), 'Once on Tue 9 Dec 21:00');
  assert.equal(scheduleSummary({ kind: 'repeat', days: ['fri', 'mon'], time: '07:30', time_zone: 'Europe/Berlin' }, now), 'Mon, Fri at 07:30 Europe/Berlin');
  assert.equal(
    scheduleSummary(
      { kind: 'repeat', days: ['mon', 'tue', 'wed', 'thu', 'fri'], time: '22:00', time_zone: 'UTC' },
      now,
    ),
    'Weekdays at 22:00 UTC',
  );
  assert.equal(
    scheduleSummary(
      { kind: 'before_reset', harness: 'agy', window: 'weekly', hours_before: 8, min_percent: 20, reserve_percent: 5, when_unknown_run: false },
      now,
    ),
    "Before agy 'weekly' resets: last 8 h, run if ≥ 20 %, keep 5 %",
  );
});

function form(more: Record<string, unknown> = {}) {
  return {
    kind: 'before_reset' as const,
    date: '',
    time: '',
    days: [],
    repeatTime: '07:30',
    timeZone: 'Europe/Berlin',
    harness: 'agy',
    window: 'weekly',
    hoursBefore: '8',
    minPercent: '20',
    reservePercent: '5',
    whenUnknownRun: true,
    grace: '',
    retryAfterReset: true,
    ...more,
  };
}

test('the schedule dialog checks what proto checks and builds a flat draft', () => {
  const t = parseTaskId('T-9');
  const now = localToUnix('2026-12-09', '12:00') ?? 0;
  assert.deepEqual(scheduleDraft(t, form(), now), {
    ok: true,
    value: {
      kind: 'before_reset',
      harness: 'agy',
      window: 'weekly',
      hours_before: 8,
      min_percent: 20,
      reserve_percent: 5,
      when_unknown_run: true,
      task: 'T-9',
      retry_after_reset: true,
    },
  });
  const error = (more: Record<string, unknown>) => {
    const r = scheduleDraft(t, form(more), now);
    return r.ok ? '' : r.error;
  };
  assert.match(error({ reservePercent: '20' }), /reserve must be below/);
  assert.match(error({ minPercent: '101', reservePercent: '5' }), /reserve must be below/);
  assert.match(error({ hoursBefore: '0' }), /1 to 168/);
  assert.match(error({ hoursBefore: '169' }), /1 to 168/);
  assert.match(error({ window: '  ' }), /Name the usage window/);
  assert.match(error({ grace: '1441' }), /Grace/);
  assert.match(error({ kind: 'once', date: '2026-12-09', time: '11:00' }), /future/);
  assert.match(error({ kind: 'once', date: '2026-02-31', time: '11:00' }), /Pick a date/);
  assert.match(error({ kind: 'repeat', days: [] }), /at least one day/);
  assert.match(error({ kind: 'repeat', days: ['mon'], timeZone: 'Mars/Base' }), /Unknown time zone/);
  const once = scheduleDraft(t, form({ kind: 'once', date: '2026-12-10', time: '21:00', grace: '30' }), now);
  assert.deepEqual(once, { ok: true, value: { kind: 'once', at: localToUnix('2026-12-10', '21:00'), task: 'T-9', retry_after_reset: true, grace_minutes: 30 } });
  const rep = scheduleDraft(t, form({ kind: 'repeat', days: ['fri', 'mon'] }), now);
  assert.ok(rep.ok && rep.value.kind === 'repeat' && rep.value.days.join() === 'mon,fri');
});

test('a step switched to headless leaves permission normal for auto, and keeps skip', () => {
  const s = stepForm(parseTaskInfo(fullTask()).steps[1] ?? assert.fail('no step'));
  assert.equal(withMode({ ...s, permission: '' }, 'headless').permission, 'auto');
  assert.equal(withMode({ ...s, permission: 'normal' }, 'headless').permission, 'auto');
  assert.equal(withMode({ ...s, permission: 'skip' }, 'headless').permission, 'skip');
  assert.equal(withMode({ ...s, permission: 'normal' }, 'interactive').permission, 'normal');
});

test('a task patch holds only the changed fields, and null clears the repo', () => {
  const t = parseTaskInfo(fullTask());
  const values = (more: Record<string, unknown>) => {
    const r = checkTaskForm({
      title: t.title,
      spec: t.spec,
      priority: t.priority,
      labels: t.labels.join(', '),
      repo: t.repo ?? '',
      scope: t.scope.join('\n'),
      steps: t.steps.map(stepForm),
      ...more,
    });
    if (!r.ok) assert.fail(r.error);
    return r.value;
  };
  assert.deepEqual(taskPatch(t, values({})), {});
  assert.deepEqual(taskPatch(t, values({ repo: '', labels: '#ui auth docs' })), { labels: ['ui', 'auth', 'docs'], repo: null });
  const steps = t.steps.map(stepForm);
  const first = steps[0] ?? assert.fail('no step');
  steps[0] = { ...first, maxMinutes: '' };
  const p = taskPatch(t, values({ steps }));
  assert.deepEqual(Object.keys(p), ['steps']);
  assert.ok(p.steps && !('max_minutes' in (p.steps[0] ?? {})));
  const bad = checkTaskForm({ title: ' ', spec: '', priority: 'normal', labels: '', repo: '', scope: '', steps: [] });
  assert.deepEqual(bad, { ok: false, error: 'The title must have 1 to 200 characters.' });
  const badScope = checkTaskForm({ title: 'x', spec: '', priority: 'normal', labels: '', repo: '', scope: '../etc', steps: [] });
  assert.ok(!badScope.ok && /scope path/.test(badScope.error));
});

test('the spec template has an empty goal and empty acceptance criteria', () => {
  assert.deepEqual(specGaps(SPEC_TEMPLATE), ['goal', 'acceptance criteria']);
  assert.deepEqual(specGaps('## Goal\nShip it.\n## Acceptance criteria\n- [ ] tests pass\n'), []);
  assert.deepEqual(specGaps('just text'), ['goal', 'acceptance criteria']);
});
