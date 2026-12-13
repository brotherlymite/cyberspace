import { test } from 'node:test';
import assert from 'node:assert/strict';
import { MAX_WALLS, Swipe, Walls } from '../src/walls.ts';
import { localPaneId, parseLaptopTerms, parsePaneId, parseWallSave } from '../src/wire.ts';

const p1 = parsePaneId('p1');
const p2 = parsePaneId('p2');
const p3 = parsePaneId('p3');
const tiles = (...ids: string[]) => ids.map((id) => ({ id: parsePaneId(id) }));

test('new panes open on the wall you look at', () => {
  const w = new Walls();
  w.settle([p1]);
  const two = w.add();
  assert.equal(w.current, two);
  w.settle([p1, p2]);
  assert.deepEqual(w.on(w.current, tiles('p1', 'p2')).map((t) => t.id), [p2]);
  assert.equal(w.wallOf(p1), 1);
});

test('closing a wall moves its tiles to the wall before it and shows that wall', () => {
  const w = new Walls();
  w.settle([p1]);
  const two = w.add();
  w.settle([p1, p2, p3]);
  assert.ok(two !== null);
  assert.equal(w.close(two), 1);
  assert.deepEqual(w.list, [1]);
  assert.equal(w.current, 1);
  assert.deepEqual(w.on(1, tiles('p1', 'p2', 'p3')).map((t) => t.id), [p1, p2, p3]);
});

test('the first wall hands its tiles to the next one, and the last wall cannot close', () => {
  const w = new Walls();
  w.settle([p1]);
  const two = w.add();
  assert.equal(w.close(1), two);
  assert.equal(w.wallOf(p1), two);
  assert.equal(two === null ? 'none' : w.close(two), null);
});

test('closed walls keep later walls numbered by place, and pane ids stay put', () => {
  const w = new Walls();
  const two = w.add();
  const three = w.add();
  w.settle([p3]);
  assert.ok(two !== null && three !== null);
  w.close(two);
  assert.equal(w.list.indexOf(three), 1, 'wall 3 is now shown as wall 2');
  assert.equal(w.wallOf(p3), three);
});

test('panes that are gone are forgotten, and moving checks the wall', () => {
  const w = new Walls();
  w.settle([p1, p2]);
  const two = w.add();
  assert.ok(two !== null);
  assert.equal(w.move(p1, two), true);
  assert.equal(w.move(p1, two), false, 'already there');
  assert.equal(w.move(p1, 99), false, 'no such wall');
  assert.equal(w.settle([p1]), true);
  assert.equal(w.wallOf(p2), undefined);
});

test('there are at most nine walls, and stepping stops at the ends', () => {
  const w = new Walls();
  for (let i = 1; i < MAX_WALLS; i += 1) assert.notEqual(w.add(), null);
  assert.equal(w.add(), null);
  assert.equal(w.step(1), false);
  assert.equal(w.show(0), true);
  assert.equal(w.step(-1), false);
  assert.equal(w.step(1), true);
  assert.equal(w.index, 1);
});

test('walls survive a save and a read, laptop terminals included', () => {
  const laptop = localPaneId(1);
  const w = new Walls();
  w.settle([p1]);
  const two = w.add();
  w.settle([p1, p2, laptop]);
  const back = Walls.from(parseWallSave(JSON.parse(JSON.stringify(w.toJSON()))));
  assert.deepEqual(back.list, [1, two]);
  assert.equal(back.current, two);
  assert.equal(back.wallOf(p1), 1);
  assert.equal(back.wallOf(p2), two);
  assert.equal(back.wallOf(laptop), two);
  // A new wall after a read gets a fresh id.
  assert.equal(back.add(), 3);
});

test('saved laptop terminals read back, and a deckd pane id is refused', () => {
  const saved = [{ id: 'L4', title: 'laptop', cwd: '/Users/me', created: 9 }];
  assert.deepEqual(parseLaptopTerms(JSON.parse(JSON.stringify(saved))), saved);
  assert.throws(() => parseLaptopTerms([{ ...saved[0], id: 'p4' }]), /laptop terminal id/);
});

test('a broken save starts fresh with one wall', () => {
  assert.throws(() => parseWallSave({ pages: 'x' }));
  const w = Walls.from(parseWallSave({ pages: [], current: 1, of: {} }));
  assert.deepEqual(w.list, [1]);
  const stray = Walls.from(parseWallSave({ pages: [4], current: 7, of: { p1: 9, L1: 4 } }));
  assert.equal(stray.current, 4);
  assert.equal(stray.wallOf(p1), undefined);
});

test('a sideways swipe turns one page; scrolling and the rest of the swipe do not', () => {
  const s = new Swipe();
  assert.equal(s.feed(0, 80, 0), 0, 'scrolling');
  assert.equal(s.feed(60, 2, 10), 0);
  assert.equal(s.feed(60, 2, 20), 0);
  assert.equal(s.feed(60, 2, 30), 1);
  assert.equal(s.feed(200, 0, 100), 0, 'the same swipe goes on');
  assert.equal(s.feed(-200, 0, 600), -1);
});
