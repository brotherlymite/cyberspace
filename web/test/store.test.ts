import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  Store,
  chipCounts,
  nextWaiting,
  waitingOrder,
  wallPanes,
  workspacePanes,
  workspaceKey,
  lampWord,
} from '../src/store.ts';
import type { Lamp, PaneInfo } from '../src/types.ts';
import { localPaneId, parsePaneId } from '../src/wire.ts';

const p1 = parsePaneId('p1');
const p2 = parsePaneId('p2');
const p3 = parsePaneId('p3');
const p5 = parsePaneId('p5');
const p9 = parsePaneId('p9');

function pane(id: string, lamp: Lamp, more: Partial<PaneInfo> = {}): PaneInfo {
  return {
    id: parsePaneId(id),
    kind: 'agent',
    title: id,
    cwd: '/r/' + id,
    lamp,
    unseen: false,
    created: Number(id.slice(1)),
    ...more,
  };
}

test('chipCounts counts each chip lamp and its unseen panes', () => {
  const panes = [
    pane('p1', 'needs_you', { unseen: true }),
    pane('p2', 'needs_you'),
    pane('p3', 'your_turn', { unseen: true }),
    pane('p4', 'working', { unseen: true }),
    pane('p5', 'limit'),
  ];
  assert.deepEqual(chipCounts(panes), {
    needs_you: { total: 2, unseen: 1 },
    your_turn: { total: 1, unseen: 1 },
    error: { total: 0, unseen: 0 },
    limit: { total: 1, unseen: 0 },
  });
});

test('waitingOrder puts Needs you, Limit, Error, Your turn first, then the oldest', () => {
  const panes = [
    pane('p1', 'your_turn', { unseen: true }),
    pane('p2', 'error', { unseen: true }),
    pane('p3', 'needs_you', { unseen: true, created: 50 }),
    pane('p4', 'needs_you', { unseen: true, created: 10 }),
    pane('p5', 'limit', { unseen: true }),
    pane('p6', 'needs_you', { unseen: false }),
    pane('p7', 'working', { unseen: true }),
  ];
  assert.deepEqual(
    waitingOrder(panes).map((p) => p.id),
    ['p4', 'p3', 'p5', 'p2', 'p1'],
  );
  assert.deepEqual(
    waitingOrder(panes, 'needs_you').map((p) => p.id),
    ['p4', 'p3'],
  );
});

test('nextWaiting cycles forward and back and wraps', () => {
  const panes = [
    pane('p1', 'your_turn', { unseen: true }),
    pane('p2', 'needs_you', { unseen: true }),
    pane('p3', 'error', { unseen: true }),
  ];
  assert.equal(nextWaiting(panes, null), p2);
  assert.equal(nextWaiting(panes, p2), p3);
  assert.equal(nextWaiting(panes, p3), p1);
  assert.equal(nextWaiting(panes, p1), p2);
  assert.equal(nextWaiting(panes, p2, -1), p1);
  assert.equal(nextWaiting(panes, null, -1), p1);
  assert.equal(nextWaiting(panes, p9, 1, 'error'), p3);
  assert.equal(nextWaiting(panes, null, 1, 'limit'), null);
  assert.equal(nextWaiting([pane('p1', 'idle', { unseen: true })], null), null);
});

test('wallPanes shows every pane that is not hidden, shells in a shared folder too, oldest first', () => {
  const panes = [
    pane('p5', 'idle'),
    pane('p1', 'working'),
    pane('p2', 'running', { kind: 'shell', cwd: '/r/p1' }),
    pane('p4', 'running', { kind: 'shell', cwd: '/r/home' }),
    pane('p3', 'running', { kind: 'shell', cwd: '/r/home' }),
  ];
  assert.deepEqual(wallPanes(panes, new Set()).map((p) => p.id), ['p1', 'p2', 'p3', 'p4', 'p5']);
  assert.deepEqual(wallPanes(panes, new Set([p5, p3])).map((p) => p.id), ['p1', 'p2', 'p4']);
});

test('workspacePanes groups by workspace id, or by folder without one', () => {
  const panes = [
    pane('p3', 'running', { kind: 'shell', cwd: '/r/a' }),
    pane('p1', 'working', { cwd: '/r/a' }),
    pane('p2', 'working', { cwd: '/r/b', workspace: 'ws1' }),
    pane('p4', 'running', { kind: 'shell', cwd: '/r/c', workspace: 'ws1' }),
  ];
  assert.deepEqual(workspacePanes(panes, workspaceKey(panes[1])).map((p) => p.id), ['p1', 'p3']);
  assert.deepEqual(workspacePanes(panes, 'w:ws1').map((p) => p.id), ['p2', 'p4']);
});

test('lampWord shows exit codes for shells', () => {
  assert.equal(lampWord(pane('p1', 'needs_you')), 'Needs you');
  assert.equal(lampWord(pane('p1', 'error', { kind: 'shell', exit: 2 })), 'Exited 2');
  assert.equal(lampWord(pane('p1', 'running', { kind: 'shell' })), 'Running');
});

test('Store applies frames in order, skips old ones and asks for a reload on a new boot', () => {
  const s = new Store();
  assert.equal(s.applyFrame({ event: 'notice', payload: { level: 'info', text: 'x' }, seq: [7, 1] }).status, 'pending');
  s.applySnapshot({ boot: 7, seq: [7, 4], panes: [pane('p1', 'working')] });
  const old = s.applyFrame({ event: 'pane_removed', payload: { pane: p1 }, seq: [7, 4] });
  assert.equal(old.status, 'stale');
  assert.ok(s.panes.has(p1));
  const upd = s.applyFrame({ event: 'pane_updated', payload: pane('p1', 'needs_you', { unseen: true }), seq: [7, 5] });
  assert.equal(upd.status, 'applied');
  assert.equal(upd.change.from, 'working');
  assert.equal(s.panes.get(p1).lamp, 'needs_you');
  const opened = s.applyFrame({ event: 'pane_opened', payload: pane('p2', 'working'), seq: [7, 6] });
  assert.equal(opened.change.type, 'opened');
  const gone = s.applyFrame({ event: 'pane_removed', payload: { pane: p1 }, seq: [7, 7] });
  assert.equal(gone.change.pane.title, 'p1');
  assert.deepEqual([...s.panes.keys()], [p2]);
  assert.deepEqual(s.seq, [7, 7]);
  assert.equal(s.applyFrame({ event: 'pane_opened', payload: pane('p3', 'working'), seq: [8, 1] }).status, 'reload');
  assert.ok(!s.panes.has(p3));
});

test('a new snapshot keeps the laptop terminals of the window and replaces the deckd panes', () => {
  const s = new Store();
  s.applySnapshot({ boot: 7, seq: [7, 1], panes: [pane('p1', 'working')] });
  const local: PaneInfo = { id: localPaneId(1), kind: 'shell', title: 'laptop', cwd: '/Users/me', lamp: 'running', unseen: false, created: 9 };
  s.upsert(local);
  s.applySnapshot({ boot: 8, seq: [8, 1], panes: [pane('p2', 'idle')] });
  assert.deepEqual(s.list().map((p) => p.id).sort(), ['L1', 'p2']);
});
