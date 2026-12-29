import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  WireError,
  isLocalPane,
  localPaneId,
  parseAppInfo,
  parseEventFrame,
  parseHarnessList,
  parseLinkState,
  parsePaneId,
  parsePermission,
  parseRepoFolders,
  parseRepoScan,
  parseRepoStatus,
  parseSnapshot,
  parseTermId,
  parseTermMessage,
} from '../src/wire.ts';

/** A pane the way deckd sends it, with every optional field. */
function fullPane(): Record<string, unknown> {
  return {
    id: 'p12',
    kind: 'agent',
    title: 'fix tests',
    cwd: '/r/app',
    harness: 'claude',
    model: 'opus',
    workspace: 'ws1',
    lamp: 'needs_you',
    unseen: true,
    summary: 'Waiting on a yes',
    session: 'abc-1',
    exit: 0,
    created: 1765000000,
    voice: true,
  };
}

function frame(event: string, payload: unknown): Record<string, unknown> {
  return { event, payload, seq: [7, 3] };
}

function refused(fn: () => unknown, where: RegExp): void {
  assert.throws(fn, (e: unknown) => e instanceof WireError && where.test(e.message));
}

test('a pane_opened frame parses into a pane with every field', () => {
  const f = parseEventFrame(frame('pane_opened', fullPane()));
  assert.deepEqual(f, { event: 'pane_opened', payload: fullPane(), seq: [7, 3] });
});

test('a sign-in page names its site, and any other link is refused without being quoted', () => {
  const link = 'https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback&state=s1';
  assert.deepEqual(parseEventFrame(frame('pane_sign_in', { pane: 'p4', link })), {
    event: 'pane_sign_in',
    payload: { pane: 'p4', link, site: 'Claude' },
    seq: [7, 3],
  });
  for (const bad of ['https://claude.ai.evil.example/oauth/authorize?state=s1', 'https://claude.ai/new?state=s1', 'javascript:alert(1)']) {
    refused(() => parseEventFrame(frame('pane_sign_in', { pane: 'p4', link: bad })), /link/);
    assert.throws(
      () => parseEventFrame(frame('pane_sign_in', { pane: 'p4', link: bad })),
      (e: unknown) => e instanceof Error && !e.message.includes(bad),
    );
  }
});

test('missing or null optional fields are left out of the pane', () => {
  const f = parseEventFrame(
    frame('pane_updated', { id: 'p1', kind: 'shell', title: 't', cwd: '/', lamp: 'running', unseen: false, created: 5, harness: null }),
  );
  assert.equal(f.event, 'pane_updated');
  assert.deepEqual(f.payload, { id: 'p1', kind: 'shell', title: 't', cwd: '/', lamp: 'running', unseen: false, created: 5, voice: false });
  assert.ok(!('harness' in f.payload));
});

test('pane_removed and notice frames parse', () => {
  assert.deepEqual(parseEventFrame(frame('pane_removed', { pane: 'p4' })), {
    event: 'pane_removed',
    payload: { pane: 'p4' },
    seq: [7, 3],
  });
  assert.deepEqual(parseEventFrame(frame('notice', { level: 'warning', text: 'disk is full' })), {
    event: 'notice',
    payload: { level: 'warning', text: 'disk is full' },
    seq: [7, 3],
  });
});

test('fields the window does not know are ignored', () => {
  const raw = { ...frame('pane_opened', { ...fullPane(), color: 'teal', tags: ['a'] }), origin: 'vps', v: 2 };
  assert.deepEqual(parseEventFrame(raw), { event: 'pane_opened', payload: fullPane(), seq: [7, 3] });
});

test('a frame with a bad lamp is refused and the error names the field', () => {
  refused(() => parseEventFrame(frame('pane_updated', { ...fullPane(), lamp: 'blinking' })), /^event\.payload\.lamp: .*"blinking"/);
});

test('a frame with a missing field is refused', () => {
  const { title: _title, ...noTitle } = fullPane();
  refused(() => parseEventFrame(frame('pane_opened', noTitle)), /^event\.payload\.title: want a string, got nothing/);
  refused(() => parseEventFrame({ event: 'notice', payload: { level: 'info', text: 'x' } }), /^event\.seq/);
  refused(() => parseEventFrame(frame('notice', { level: 'info' })), /^event\.payload\.text/);
});

test('a frame with a bad pane id is refused', () => {
  for (const id of ['p01', 'p0', 'x1', 'p', 'p1234567890123', 'p1 ', 12]) {
    refused(() => parseEventFrame(frame('pane_opened', { ...fullPane(), id })), /^event\.payload\.id: want a pane id/);
    refused(() => parseEventFrame(frame('pane_removed', { pane: id })), /^event\.payload\.pane: want a pane id/);
  }
});

test('an unknown event kind, a bad seq or a wrong field type is refused', () => {
  refused(() => parseEventFrame(frame('pane_moved', {})), /^event\.event: want one of/);
  refused(() => parseEventFrame({ ...frame('notice', { level: 'info', text: 'x' }), seq: [7] }), /^event\.seq/);
  refused(() => parseEventFrame({ ...frame('notice', { level: 'info', text: 'x' }), seq: [7, 1.5] }), /^event\.seq/);
  refused(() => parseEventFrame(frame('pane_opened', { ...fullPane(), unseen: 'yes' })), /^event\.payload\.unseen: want true or false/);
  refused(() => parseEventFrame(frame('pane_opened', { ...fullPane(), exit: 'x' })), /^event\.payload\.exit/);
  refused(() => parseEventFrame(null), /^event: want an object, got null/);
  refused(() => parseEventFrame([]), /^event: want an object, got a list/);
});

test('a pane carries the task it is linked to, and a bad task id is refused', () => {
  const base = { id: 'p1', kind: 'shell', title: 't', cwd: '/', lamp: 'running', unseen: false, created: 5 };
  assert.equal(parseEventFrame(frame('pane_updated', { ...base, task: 'T-12' })).payload.task, 'T-12');
  assert.ok(!('task' in parseEventFrame(frame('pane_updated', { ...base, task: null })).payload));
  refused(() => parseEventFrame(frame('pane_updated', { ...base, task: 'T-01' })), /task/);
});

test('laptop terminal ids never look like deckd pane ids', () => {
  const id = localPaneId(3);
  assert.equal(id, 'L3');
  assert.ok(isLocalPane(id));
  assert.ok(!isLocalPane(parsePaneId('p3')));
  refused(() => parsePaneId('L3'), /^pane id/);
});

test('pane ids follow the deck-proto rule', () => {
  assert.equal(parsePaneId('p1'), 'p1');
  assert.equal(parsePaneId('p123456789012'), 'p123456789012');
  for (const bad of ['p01', 'p0', 'P1', '', 'p1234567890123', 'p-1', undefined]) {
    refused(() => parsePaneId(bad), /^pane id: want a pane id/);
  }
});

test('a snapshot parses and refuses a bad pane inside it', () => {
  const snap = parseSnapshot({ boot: 9, seq: [9, 40], panes: [fullPane()], extra: true });
  assert.deepEqual(snap, { boot: 9, seq: [9, 40], panes: [fullPane()] });
  refused(() => parseSnapshot({ boot: 9, seq: [9, 40], panes: [{ ...fullPane(), kind: 'robot' }] }), /^snapshot\.panes\[0\]\.kind/);
  refused(() => parseSnapshot({ boot: 9, seq: [9, 40] }), /^snapshot\.panes: want a list/);
});

test('harness lists parse, with missing models, efforts and login read as empty', () => {
  const list = parseHarnessList([
    {
      id: 'claude',
      name: 'Claude Code',
      binary: 'claude',
      installed: true,
      version: '2.1',
      install: 'npm i -g x',
      default_permission: 'normal',
      models: ['opus'],
      efforts: ['low', 'high'],
      login: ['claude', 'login'],
    },
    { id: 'codex', name: 'Codex', binary: 'codex', installed: false, install: 'brew install codex', default_permission: 'auto' },
  ]);
  assert.deepEqual(list[1], {
    id: 'codex',
    name: 'Codex',
    binary: 'codex',
    installed: false,
    install: 'brew install codex',
    default_permission: 'auto',
    models: [],
    efforts: [],
    login: [],
  });
  assert.deepEqual(list[0]?.efforts, ['low', 'high']);
  assert.deepEqual(list[0]?.login, ['claude', 'login']);
  refused(() => parseHarnessList([{ ...list[1], default_permission: 'yolo' }]), /^harnesses\[0\]\.default_permission/);
  refused(() => parseHarnessList({}), /^harnesses: want a list/);
});

test('link states and app info parse', () => {
  assert.deepEqual(parseLinkState({ state: 'up', boot: 9 }), { state: 'up', boot: 9 });
  assert.deepEqual(parseLinkState({ state: 'down', detail: 'gone' }), { state: 'down', detail: 'gone' });
  // A down link may offer to update deck on the host; an unknown fix is refused.
  assert.deepEqual(parseLinkState({ state: 'down', detail: 'old', fix: 'install_deck' }), { state: 'down', detail: 'old', fix: 'install_deck' });
  assert.throws(() => parseLinkState({ state: 'down', fix: 'reboot' }));
  refused(() => parseLinkState({ state: 'sideways' }), /^link\.state/);
  assert.deepEqual(parseAppInfo({ version: '0.1.0', mode: 'local', deck: '', home: '/Users/me', repo_folders: [], mutagen_installed: true }), {
    version: '0.1.0',
    mode: 'local',
    deck: '',
    home: '/Users/me',
    repo_folders: [],
    mutagen_installed: true,
  });
  refused(() => parseAppInfo({ version: '0.1.0', mode: 'cloud', deck: '', home: '/' }), /^app info\.mode/);
  assert.deepEqual(parseAppInfo({ version: '0.1.0', mode: 'remote', host: 'me@vps', deck: '.local/bin/deck', home: '/Users/me', repo_folders: ['/work'], mutagen_installed: false }), {
    version: '0.1.0',
    mode: 'remote',
    host: 'me@vps',
    deck: '.local/bin/deck',
    home: '/Users/me',
    repo_folders: ['/work'],
    mutagen_installed: false,
  });
});

test('cancelling the folder picker differs from saving an empty list', () => {
  assert.equal(parseRepoFolders(null), null);
  assert.deepEqual(parseRepoFolders([]), []);
  refused(() => parseRepoFolders(['/repo', 3]), /^repo folders\[1\]/);
  refused(() => parseRepoFolders(['relative']), /^repo folders\[0\]/);
});

test('repo scans and repo status parse', () => {
  const repos = [
    { path: '/r/a', name: 'a', branch: null, origin: 'git@x:a', modified: 3, git: true },
    { path: '/r/notes', name: 'notes', branch: null, origin: null, modified: 2, git: false },
  ];
  assert.deepEqual(parseRepoScan({ repos, unavailable: ['/offline'] }), { repos, unavailable: ['/offline'] });
  refused(() => parseRepoScan({ repos, unavailable: [false] }), /^repo scan\.unavailable\[0\]/);
  const wt = { path: '/r/a-task', branch: 'cd/task', head: 'abc123', locked: false };
  assert.deepEqual(parseRepoStatus({ kind: 'git', branch: 'main', changed: 2, untracked: 0, worktrees: [wt] }), {
    kind: 'git',
    branch: 'main',
    changed: 2,
    untracked: 0,
    worktrees: [wt],
  });
  assert.equal(parseRepoStatus({ kind: 'folder', branch: null, changed: 0, untracked: 0, worktrees: [] }).kind, 'folder');
  refused(() => parseRepoStatus({ kind: 'svn', branch: null, changed: 0, untracked: 0, worktrees: [] }), /^repo status\.kind/);
  refused(() => parseRepoStatus({ kind: 'git', branch: 'main', changed: -0.5, untracked: 0, worktrees: [] }), /^repo status\.changed/);
  refused(() => parseRepoStatus({ kind: 'git', branch: 'main', changed: 1, untracked: 0, worktrees: [{ ...wt, locked: 1 }] }), /^repo status\.worktrees\[0\]\.locked/);
});

test('terminal messages and ids parse', () => {
  assert.deepEqual(parseTermMessage({ type: 'data', b64: 'aGk=' }), { type: 'data', b64: 'aGk=' });
  assert.deepEqual(parseTermMessage({ type: 'exit', code: null }), { type: 'exit', code: null });
  assert.deepEqual(parseTermMessage({ type: 'exit', code: 130 }), { type: 'exit', code: 130 });
  refused(() => parseTermMessage({ type: 'resize' }), /^terminal message\.type/);
  refused(() => parseTermMessage({ type: 'data' }), /^terminal message\.b64/);
  assert.equal(parseTermId(3), 3);
  for (const bad of [-1, 1.5, '3', 2 ** 32]) refused(() => parseTermId(bad), /^term id/);
});

test('a permission level must be one the deck knows', () => {
  assert.equal(parsePermission('skip'), 'skip');
  refused(() => parsePermission('always'), /^permission: want one of normal, auto, skip/);
});
