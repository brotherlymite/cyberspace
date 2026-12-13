import { test } from 'node:test';
import assert from 'node:assert/strict';
import { stageSteps } from '../src/stages.ts';
import { Store, insideFolder, syncOf, syncWord, workspaceOf, worstSync } from '../src/store.ts';
import { isSlug, sizeText, slugify } from '../src/text.ts';
import type { PaneInfo, StageEvent, SyncReport, WorkspaceInfo } from '../src/types.ts';
import {
  WireError,
  parseEventFrame,
  parseHostInfo,
  parseHostReport,
  parsePaneId,
  parsePreflight,
  parseProjectId,
  parseProjectInfo,
  parseProjectList,
  parseSettings,
  parseSnapshot,
  parseStageEvent,
  parseSyncAlert,
  parseSyncEvent,
  parseSyncStatusList,
  parseWorkspaceId,
  parseWorkspaceInfo,
  parseWorkspaceRemoval,
} from '../src/wire.ts';

function refused(fn: () => unknown, where: RegExp): void {
  assert.throws(fn, (e: unknown) => e instanceof WireError && where.test(e.message));
}

const project = {
  id: 'pr-3',
  name: 'shop',
  repo: '/Users/me/code/shop',
  default_branch: 'main',
  stage: 'seeding',
  ecosystems: ['node'],
  created: 100,
  updated: 120,
};

function report(more: Partial<SyncReport> = {}): SyncReport {
  return { badge: 'synced', pending: 0, conflicts: [], at: 1000, ...more };
}

function workspace(id: string, host: string, more: Partial<WorkspaceInfo> = {}): WorkspaceInfo {
  return {
    id: parseWorkspaceId(id),
    project: parseProjectId('pr-3'),
    laptop_folder: `/Users/me/code/shop-wt/${id}`,
    host_folder: host,
    created: 5,
    ...more,
  };
}

function pane(cwd: string, more: Partial<PaneInfo> = {}): PaneInfo {
  return { id: parsePaneId('p1'), kind: 'agent', title: 't', cwd, lamp: 'working', unseen: false, created: 1, ...more };
}

test('project and workspace ids follow deck-proto: prefix, then digits without a leading zero', () => {
  assert.equal(parseProjectId('pr-12'), 'pr-12');
  assert.equal(parseWorkspaceId('ws-7'), 'ws-7');
  for (const bad of ['pr-012', 'PR-1', 'pr-', 'ws-1', 'pr-1 ']) refused(() => parseProjectId(bad), /^project id/);
  refused(() => parseWorkspaceId('ws-0'), /^workspace id/);
});

test('the four project and workspace events parse', () => {
  const up = parseEventFrame({ event: 'project_updated', payload: { ...project, error: null }, seq: [7, 4] });
  assert.equal(up.event, 'project_updated');
  assert.deepEqual(up.payload, project);

  const ws = { id: 'ws-2', project: 'pr-3', laptop_folder: '/l', host_folder: '/h', task: 'T-9', sync: { badge: 'conflicts', conflicts: ['a.ts'], at: 5 }, created: 6 };
  const wu = parseEventFrame({ event: 'workspace_updated', payload: ws, seq: [7, 5] });
  assert.deepEqual(wu.payload, { ...ws, sync: { badge: 'conflicts', pending: 0, conflicts: ['a.ts'], at: 5 } });

  assert.deepEqual(parseEventFrame({ event: 'project_removed', payload: { project: 'pr-3' }, seq: [7, 6] }).payload, { project: 'pr-3' });
  assert.deepEqual(parseEventFrame({ event: 'workspace_removed', payload: { workspace: 'ws-2' }, seq: [7, 7] }).payload, { workspace: 'ws-2' });
  refused(() => parseEventFrame({ event: 'workspace_removed', payload: { workspace: 'p2' }, seq: [7, 8] }), /^event\.payload\.workspace/);
  refused(() => parseEventFrame({ event: 'project_updated', payload: { ...project, stage: 'done' }, seq: [7, 9] }), /^event\.payload\.stage/);
});

test('a sync report with an unknown badge or a bad count is refused', () => {
  refused(() => parseWorkspaceInfo({ id: 'ws-1', project: 'pr-1', laptop_folder: '/l', host_folder: '/h', created: 1, sync: { badge: 'meh', at: 1 } }), /^workspace\.sync\.badge/);
  refused(() => parseSyncEvent({ workspace: 'ws-1', report: { badge: 'syncing', pending: -1, at: 1 }, old_sessions: 0, laptop_folder: '/l' }), /^sync\.report\.pending/);
  refused(() => parseSyncEvent({ workspace: 'ws-1', report: { badge: 'other_host', at: 1 }, old_sessions: -1, laptop_folder: '/l' }), /^sync\.old_sessions/);
  refused(() => parseSyncEvent({ workspace: 'ws-1', report: { badge: 'synced', at: 1 }, old_sessions: 0, laptop_folder: 3 }), /^sync\.laptop_folder/);
  assert.equal(parseSyncEvent({ workspace: 'ws-1', report: { badge: 'error', at: 1 }, old_sessions: 0, laptop_folder: null }).laptop_folder, null);
});

test('adding a local project needs no VPS file survey', () => {
  const local = { repo: '/r/shop', name: 'shop', git: true, default_branch: 'main', head_commit: 'a'.repeat(40), mode: 'local', existing: null };
  assert.deepEqual(parsePreflight(local), local);
  refused(() => parsePreflight({ ...local, mode: 'remote' }), /^preflight\.stays_home/);
  // A repo with no commits yet, and a folder that is not a git repo.
  const fresh = { ...local, head_commit: null };
  assert.deepEqual(parsePreflight(fresh), fresh);
  const plain = { ...local, git: false, default_branch: null, head_commit: null };
  assert.deepEqual(parsePreflight(plain), plain);
  refused(() => parsePreflight({ ...local, git: 'no' }), /^preflight\.git/);
});

test('a failed local agent frees the checkout but a VPS workspace still uses it', () => {
  const store = new Store();
  const cwd = project.repo;
  store.upsertWorkspace(workspace('ws-3', cwd, { laptop_folder: cwd }));
  store.upsert(pane(cwd));
  assert.ok(store.checkoutInUse(cwd, false));
  store.upsert(pane(cwd, { lamp: 'error', exit: 7 }));
  assert.ok(!store.checkoutInUse(cwd, false));
  assert.ok(store.checkoutInUse(cwd, true));
});

test('the preflight report parses, with and without an existing project', () => {
  const raw = {
    repo: '/r/shop',
    name: 'shop',
    git: true,
    default_branch: 'main',
    head_commit: 'a'.repeat(40),
    mode: 'remote',
    files: 1234,
    bytes: 5_600_000,
    ecosystems: ['node', 'rust'],
    stays_home: { secrets: ['.env'], dependencies: ['node_modules/'], count: 812 },
    secrets_found: [{ path: 'config/dev.json', line: 12, rule: 'aws-key' }],
    laptop_code: ['.husky/pre-commit'],
    existing: null,
  };
  const p = parsePreflight(raw);
  assert.equal(p.mode, 'remote');
  assert.equal(p.existing, null);
  assert.equal(p.stays_home.count, 812);
  assert.deepEqual(p.secrets_found, [{ path: 'config/dev.json', line: 12, rule: 'aws-key' }]);
  assert.equal(parsePreflight({ ...raw, existing: project }).existing?.id, 'pr-3');
  refused(() => parsePreflight({ ...raw, stays_home: { secrets: [], dependencies: [] } }), /^preflight\.stays_home\.count/);
  refused(() => parsePreflight({ ...raw, secrets_found: [{ path: 'x', line: 'one', rule: 'r' }] }), /^preflight\.secrets_found\[0\]\.line/);
});

test('settings, host tests, stage events, alerts, sync status and removals parse', () => {
  assert.deepEqual(parseSettings({ mode: 'local', host: null, ssh_config: null, deck: '.local/bin/deck' }), {
    mode: 'local',
    host: null,
    ssh_config: null,
    deck: '.local/bin/deck',
  });
  assert.deepEqual(parseHostReport({ ok: true, os: 'Linux', arch: 'x86_64', tmux_version: '3.4' }), {
    ok: true,
    os: 'Linux',
    arch: 'x86_64',
    tmux_version: '3.4',
    root_exists: false,
    package_manager: null,
    service: false,
  });
  assert.deepEqual(parseHostReport({ ok: false, reason: 'Permission denied' }), { ok: false, reason: 'Permission denied', root_exists: false, package_manager: null, service: false });
  assert.deepEqual(parseHostInfo({ version: '0.1.0', os: 'Linux', arch: 'aarch64', remote: true, root: '/home/me/cyberspace', work_root: '/home/me/cyberspace' }).remote, true);
  assert.deepEqual(parseStageEvent({ project: 'pr-3', workspace: null, stage: 'laptop', detail: 'git worktree add' }), {
    project: 'pr-3',
    workspace: null,
    stage: 'laptop',
    detail: 'git worktree add',
  });
  refused(() => parseStageEvent({ project: 'pr-3', workspace: null, stage: 'agent', detail: '' }), /^workspace stage\.stage/);
  assert.deepEqual(parseSyncAlert({ workspace: 'ws-4', paths: ['.vscode/tasks.json'] }), { workspace: 'ws-4', paths: ['.vscode/tasks.json'] });
  assert.deepEqual(parseSyncStatusList([{ workspace: 'ws-4', report: { badge: 'other_host', at: 3, message: 'made for another host' }, old_sessions: 1, laptop_folder: '/l/ws-4' }]), [
    { workspace: 'ws-4', report: { badge: 'other_host', pending: 0, conflicts: [], message: 'made for another host', at: 3 }, old_sessions: 1, laptop_folder: '/l/ws-4' },
  ]);
  assert.deepEqual(parseWorkspaceRemoval({ removed: false, kept_reason: '3 changed files' }), { removed: false, kept_reason: '3 changed files' });
  assert.deepEqual(parseProjectList([]), []);
});

test('the store applies project and workspace frames; a removed workspace drops its sync view', () => {
  const store = new Store();
  store.applySnapshot(parseSnapshot({ boot: 7, seq: [7, 1], panes: [] }));
  store.sync.set(parseWorkspaceId('ws-2'), report({ badge: 'syncing', pending: 3 }));
  store.oldSync.set(parseWorkspaceId('ws-2'), 1);
  store.localFolder.set(parseWorkspaceId('ws-2'), '/l');
  const added = store.applyFrame(parseEventFrame({ event: 'project_updated', payload: project, seq: [7, 2] }));
  assert.deepEqual(added.status === 'applied' && added.change.type === 'project' ? added.change.old : 'no', null);
  const ready = store.applyFrame(parseEventFrame({ event: 'project_updated', payload: { ...project, stage: 'ready', updated: 130 }, seq: [7, 3] }));
  assert.equal(ready.status === 'applied' && ready.change.type === 'project' ? ready.change.old?.stage : 'no', 'seeding');
  assert.equal(store.projectForRepo('/Users/me/code/shop')?.stage, 'ready');

  // An older command answer does not undo the newer event.
  store.upsertProject({ ...parseProjectInfo(project), stage: 'checking', updated: 110 });
  assert.equal(store.projects.get(parseProjectId('pr-3'))?.stage, 'ready');

  store.applyFrame(parseEventFrame({ event: 'workspace_updated', payload: { id: 'ws-2', project: 'pr-3', laptop_folder: '/l', host_folder: '/h', created: 1 }, seq: [7, 4] }));
  assert.equal(store.workspaces.size, 1);
  store.applyFrame(parseEventFrame({ event: 'workspace_removed', payload: { workspace: 'ws-2' }, seq: [7, 5] }));
  assert.equal(store.workspaces.size, 0);
  assert.equal(store.sync.size, 0);
  assert.equal(store.oldSync.size, 0);
  assert.equal(store.localFolder.size, 0);
});

test("the laptop's own sync view wins over deckd's copy, which is only a fallback", () => {
  const ws = workspace('ws-1', '/h/ws-1', { sync: report({ badge: 'synced', at: 30 }) });
  const live = new Map([[ws.id, report({ badge: 'conflicts', conflicts: ['a'], at: 20 })]]);
  // deckd's copy may be newer or say anything; the laptop's own view still wins.
  assert.equal(syncOf(ws, live)?.badge, 'conflicts');
  assert.equal(syncOf(ws, new Map())?.badge, 'synced');
  assert.equal(syncOf(workspace('ws-1', '/h'), new Map()), null);
});

test('the worst badge wins the rail summary', () => {
  const items = [
    { id: 1, report: report({ badge: 'syncing', pending: 4 }) },
    { id: 2, report: report({ badge: 'conflicts', conflicts: ['x'] }) },
    { id: 3, report: report({ badge: 'halted' }) },
    { id: 4, report: report({ badge: 'offline' }) },
  ];
  assert.equal(worstSync(items)?.id, 3);
  assert.equal(worstSync(items.slice(0, 2))?.id, 2);
  assert.equal(worstSync([]), null);
});

test('badge words carry their counts', () => {
  assert.equal(syncWord(report({ badge: 'syncing', pending: 12 })), 'syncing 12');
  assert.equal(syncWord(report({ badge: 'syncing' })), 'syncing');
  assert.equal(syncWord(report({ badge: 'conflicts', conflicts: ['a', 'b'] })), 'conflicts 2');
  assert.equal(syncWord(report({ badge: 'error' })), 'sync error');
  assert.equal(syncWord(report({ badge: 'other_host' })), 'other host');
});

test('a pane belongs to the deepest workspace folder that holds it, never to a sibling with a longer name', () => {
  const a = workspace('ws-1', '/home/me/cyberspace/work/ws-1');
  const b = workspace('ws-10', '/home/me/cyberspace/work/ws-10');
  const outer = workspace('ws-3', '/home/me/cyberspace/work');
  assert.equal(workspaceOf(pane('/home/me/cyberspace/work/ws-10/src'), [a, b, outer])?.id, 'ws-10');
  assert.equal(workspaceOf(pane('/home/me/cyberspace/work/ws-1'), [outer, a, b])?.id, 'ws-1');
  assert.equal(workspaceOf(pane('/elsewhere'), [a, b]), null);
  // The pane's own workspace id wins over folders.
  assert.equal(workspaceOf(pane('/home/me/cyberspace/work/ws-1', { workspace: 'ws-10' }), [a, b])?.id, 'ws-10');
  assert.equal(insideFolder('/a/b', '/a/b/'), true);
  assert.equal(insideFolder('/a/bc', '/a/b'), false);
});

function ev(stage: StageEvent['stage'], detail = ''): StageEvent {
  return { project: parseProjectId('pr-1'), workspace: null, stage, detail };
}

test('the stage list marks done, active and failed stages', () => {
  assert.deepEqual(
    stageSteps([], true).map((s) => s.state),
    ['active', 'pending', 'pending', 'pending'],
  );
  const running = stageSteps([ev('laptop'), ev('workdir'), ev('sync', 'laptop first')], true);
  assert.deepEqual(running.map((s) => s.state), ['done', 'done', 'active', 'pending']);
  assert.equal(running[2]?.detail, 'laptop first');
  const ready = stageSteps([ev('laptop'), ev('workdir'), ev('sync'), ev('ready')], true);
  assert.deepEqual(ready.map((s) => s.state), ['done', 'done', 'done', 'done']);
  const failed = stageSteps([ev('laptop'), ev('workdir'), ev('sync'), ev('error', 'mutagen: no such host')], true);
  assert.deepEqual(failed.map((s) => [s.stage, s.state]).slice(2, 3), [['sync', 'failed']]);
  assert.equal(failed[2]?.detail, 'mutagen: no such host');
  assert.deepEqual(stageSteps([ev('error', 'not a repo')], false).map((s) => s.state), ['failed', 'pending']);
  assert.deepEqual(stageSteps([ev('laptop'), ev('ready')], false).map((s) => [s.stage, s.state]), [['laptop', 'done'], ['ready', 'done']]);
});

test('slugs are lowercase ASCII with dashes, at most 40 characters', () => {
  assert.equal(slugify('Fix the Login page!'), 'fix-the-login-page');
  assert.equal(slugify('  Résumé — export  '), 'resume-export');
  const long = slugify('a'.repeat(39) + ' bcd');
  assert.equal(long, 'a'.repeat(39));
  assert.ok(isSlug(long));
  assert.ok(!isSlug('-x'));
  assert.ok(!isSlug('Upper'));
  assert.ok(!isSlug(''));
  assert.equal(slugify('日本語'), '');
});

test('sizes read in decimal units', () => {
  assert.equal(sizeText(999), '999 B');
  assert.equal(sizeText(5_600_000), '5.6 MB');
  assert.equal(sizeText(123_000_000), '123 MB');
});
