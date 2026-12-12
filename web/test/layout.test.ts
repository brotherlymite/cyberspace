import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  leaf,
  leafIds,
  insertAt,
  insertAuto,
  grid,
  tidy,
  remove,
  swap,
  move,
  reconcile,
  clampRatio,
  setRatio,
  layout,
  dropZone,
  neighbor,
  MIN_RATIO,
} from '../src/layout.ts';
import { parsePaneId } from '../src/wire.ts';

const BOX = { x: 0, y: 0, w: 1600, h: 900 };
const WIDE_AREA = { width: 1600, height: 900 };
const p1 = parsePaneId('p1');
const p2 = parsePaneId('p2');
const p3 = parsePaneId('p3');
const p4 = parsePaneId('p4');
const p9 = parsePaneId('p9');

test('insertAt splits the target on the asked side', () => {
  const t = insertAt(leaf(p1), p2, p1, 'left');
  assert.deepEqual(t, { dir: 'row', ratio: 0.5, a: { id: p2 }, b: { id: p1 } });
  const u = insertAt(t, p3, p1, 'bottom');
  assert.deepEqual(u.b, { dir: 'col', ratio: 0.5, a: { id: p1 }, b: { id: p3 } });
  assert.deepEqual(leafIds(u), [p2, p1, p3]);
});

test('insertAt into an empty tree makes a leaf and never duplicates an id', () => {
  assert.deepEqual(insertAt(null, p1, p9, 'right'), { id: p1 });
  const t = insertAt(leaf(p1), p2, p1, 'right');
  assert.equal(insertAt(t, p2, p1, 'top'), t);
});

test('insertAuto splits a wide box side by side and a tall box top and bottom', () => {
  let t = insertAuto(null, p1, WIDE_AREA);
  t = insertAuto(t, p2, WIDE_AREA);
  assert.equal(t.dir, 'row');
  // Now two 800x900 halves: the first one is the largest and splits top and bottom.
  t = insertAuto(t, p3, WIDE_AREA);
  assert.equal(t.a.dir, 'col');
  assert.deepEqual(leafIds(t), [p1, p3, p2]);
  // The right half is now the largest.
  t = insertAuto(t, p4, WIDE_AREA);
  assert.equal(t.b.dir, 'col');
  const { tiles } = layout(t, BOX);
  for (const tile of tiles) {
    assert.equal(tile.w, 800);
    assert.equal(tile.h, 450);
  }
});

test('insertAuto splits the near leaf when it is given', () => {
  let t = reconcile(null, [p1, p2], WIDE_AREA);
  t = insertAuto(t, p3, { ...WIDE_AREA, near: p2 });
  assert.deepEqual(t.b, { dir: 'col', ratio: 0.5, a: { id: p2 }, b: { id: p3 } });
});

test('remove promotes the sibling and empties the tree on the last leaf', () => {
  let t = insertAt(leaf(p1), p2, p1, 'right');
  t = insertAt(t, p3, p2, 'bottom');
  const r = remove(t, p2);
  assert.deepEqual(r, { dir: 'row', ratio: 0.5, a: { id: p1 }, b: { id: p3 } });
  assert.deepEqual(remove(remove(r, p1), p3), null);
  assert.equal(remove(t, p9), t);
});

test('remove keeps the ratio of untouched splits', () => {
  let t = insertAt(leaf(p1), p2, p1, 'right');
  t = setRatio(t, '', 0.7);
  t = insertAt(t, p3, p2, 'bottom');
  assert.equal(remove(t, p3).ratio, 0.7);
});

test('swap exchanges two leaves and leaves the shape alone', () => {
  let t = insertAt(leaf(p1), p2, p1, 'right');
  t = insertAt(t, p3, p2, 'bottom');
  const s = swap(t, p1, p3);
  assert.deepEqual(leafIds(s), [p3, p2, p1]);
  assert.equal(s.b.dir, 'col');
  assert.equal(swap(t, p1, p9), t);
  assert.equal(swap(t, p1, p1), t);
});

test('move takes a leaf out and splits the target with it', () => {
  let t = reconcile(null, [p1, p2, p3], WIDE_AREA);
  t = move(t, p1, p2, 'top');
  assert.deepEqual(leafIds(t), [p3, p1, p2]);
  const { tiles } = layout(t, BOX);
  const one = tiles.find((x) => x.id === p1);
  const two = tiles.find((x) => x.id === p2);
  assert.equal(one.x, two.x);
  assert.ok(one.y < two.y, 'p1 sits above p2');
  assert.equal(move(t, p1, p1, 'left'), t);
});

test('reconcile drops gone leaves and adds new ones', () => {
  let t = reconcile(null, [p1, p2, p3], WIDE_AREA);
  t = reconcile(t, [p1, p3, p4], WIDE_AREA);
  assert.deepEqual(new Set(leafIds(t)), new Set([p1, p3, p4]));
  assert.equal(reconcile(t, [], WIDE_AREA), null);
});

test('clampRatio keeps both sides above the minimum', () => {
  assert.equal(clampRatio(0.001), MIN_RATIO);
  assert.equal(clampRatio(0.99), 1 - MIN_RATIO);
  assert.equal(clampRatio(0.4), 0.4);
  // 1000 px with a 200 px minimum: between 0.2 and 0.8.
  assert.equal(clampRatio(0.1, { total: 1000, minPx: 200 }), 0.2);
  assert.equal(clampRatio(0.95, { total: 1000, minPx: 200 }), 0.8);
  // Too small for two minimums: split in the middle.
  assert.equal(clampRatio(0.9, { total: 300, minPx: 200 }), 0.5);
  assert.equal(clampRatio(Number.NaN), 0.5);
});

test('setRatio changes only the split at the path and clamps', () => {
  let t = insertAt(leaf(p1), p2, p1, 'right');
  t = insertAt(t, p3, p2, 'bottom');
  const u = setRatio(t, 'b', 0.99);
  assert.equal(u.b.ratio, 1 - MIN_RATIO);
  assert.equal(u.ratio, 0.5);
  assert.equal(u.a, t.a);
  assert.equal(setRatio(t, 'a', 0.3), t, 'a leaf path changes nothing');
});

test('layout fills the box: tiles and gaps add up', () => {
  let t = reconcile(null, [p1, p2, p3], { width: 1000, height: 600, gap: 6 });
  t = setRatio(t, '', 0.3);
  const { tiles, dividers } = layout(t, { x: 10, y: 20, w: 1000, h: 600 }, 6);
  assert.equal(tiles.length, 3);
  assert.equal(dividers.length, 2);
  const root = dividers.find((d) => d.path === '');
  assert.equal(root.dir, 'row');
  assert.equal(root.w, 6);
  assert.equal(root.space, 994);
  // The tree is row(col(p1, p3), p2): p1 above p3 on the left, p2 on the right.
  const byId = Object.fromEntries(tiles.map((x) => [x.id, x]));
  assert.equal(byId.p1.x, 10);
  assert.equal(byId.p3.x, 10);
  assert.equal(byId.p1.w, Math.round(994 * 0.3));
  assert.equal(byId.p2.x, 10 + byId.p1.w + 6);
  assert.equal(byId.p1.w + 6 + byId.p2.w, 1000);
  assert.equal(byId.p2.h, 600);
  assert.equal(byId.p1.y, 20);
  assert.equal(byId.p1.h + 6 + byId.p3.h, 600);
});

test('dropZone finds edges and the center', () => {
  const r = { x: 100, y: 100, w: 400, h: 200 };
  assert.equal(dropZone(r, { x: 300, y: 200 }), 'center');
  assert.equal(dropZone(r, { x: 120, y: 200 }), 'left');
  assert.equal(dropZone(r, { x: 490, y: 200 }), 'right');
  assert.equal(dropZone(r, { x: 300, y: 110 }), 'top');
  assert.equal(dropZone(r, { x: 300, y: 295 }), 'bottom');
});

test('neighbor moves between tiles by direction', () => {
  const t = reconcile(null, [p1, p2, p3, p4], WIDE_AREA);
  // p1 top left, p3 bottom left, p2 top right, p4 bottom right.
  const { tiles } = layout(t, BOX, 6);
  assert.equal(neighbor(tiles, p1, 'right'), p2);
  assert.equal(neighbor(tiles, p1, 'down'), p3);
  assert.equal(neighbor(tiles, p4, 'left'), p3);
  assert.equal(neighbor(tiles, p4, 'up'), p2);
  assert.equal(neighbor(tiles, p1, 'left'), null);
  assert.equal(neighbor(tiles, p1, 'up'), null);
});

/** The tiles of a tree in rows, top to bottom, each row left to right. */
function rows(tree, area, gap) {
  const { tiles } = layout(tree, { x: 0, y: 0, w: area.width, h: area.height }, gap);
  const out = new Map();
  for (const t of [...tiles].sort((a, b) => a.y - b.y || a.x - b.x)) out.set(t.y, [...(out.get(t.y) ?? []), t]);
  return [...out.values()];
}

const ids = (n) => Array.from({ length: n }, (_, i) => parsePaneId(`p${i + 1}`));

test('grid lays twelve tiles on a wide area in even rows, in reading order, the same size', () => {
  const area = { width: 1600, height: 900, gap: 6 };
  const want = ids(12);
  const lines = rows(grid(want, area), area, 6);
  assert.deepEqual(lines.map((r) => r.length), [4, 4, 4]);
  assert.deepEqual(lines.flat().map((t) => t.id), want);
  for (const key of ['w', 'h']) {
    const sizes = lines.flat().map((t) => t[key]);
    assert.ok(Math.max(...sizes) - Math.min(...sizes) <= 1, `${key}: ${sizes}`);
  }
  for (const r of lines) {
    const last = r[r.length - 1];
    assert.equal(last.x + last.w, 1600, 'a row fills the width');
  }
});

test('grid puts the short row last and widens its tiles', () => {
  const area = { width: 1600, height: 900 };
  const lines = rows(grid(ids(5), area), area, 0);
  assert.deepEqual(lines.map((r) => r.length), [3, 2]);
  assert.equal(lines[1][0].w, 800);
});

test('grid follows the shape of the area: a tall one gets more rows than columns', () => {
  const area = { width: 500, height: 1500 };
  assert.deepEqual(rows(grid(ids(6), area), area, 0).map((r) => r.length), [2, 2, 2]);
  const square = { width: 900, height: 900 };
  assert.deepEqual(rows(grid(ids(9), square), square, 0).map((r) => r.length), [3, 3, 3]);
});

test('grid of nothing is empty and of one id is a leaf', () => {
  assert.equal(grid([], WIDE_AREA), null);
  assert.deepEqual(grid([p1], WIDE_AREA), { id: p1 });
});

test('tidy keeps the order the tiles show, so a tile moved to the top left stays first', () => {
  // row(col(p2 above p3), p1) after the swap: p2 top left, p1 right, p3 bottom left.
  const t = swap(reconcile(null, [p1, p2, p3], WIDE_AREA), p1, p2);
  const area = { ...WIDE_AREA, gap: 6 };
  const tidied = tidy(t, area);
  assert.deepEqual(rows(tidied, area, 6).flat().map((x) => x.id), [p2, p1, p3]);
  assert.deepEqual(tidy(tidied, area), tidied, 'a tidy Wall stays the same');
});
