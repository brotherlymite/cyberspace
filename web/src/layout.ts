// Tiling layout: a binary tree of splits (SPEC 13.2, 13.3).
//
// A leaf is { id }. A split is { dir, ratio, a, b }:
// dir 'row' puts a left of b, dir 'col' puts a above b.
// ratio is the share of a, between MIN_RATIO and 1 - MIN_RATIO.
// Every function here is pure: it returns a new tree and never changes its input.

import type { PaneId } from './types.ts';

/** Only keeps a split from collapsing to nothing; real sizes come from the drag's pixel floor. */
export const MIN_RATIO = 0.02;
/** A leaf this much wider than tall splits side by side; otherwise it splits top and bottom. */
export const WIDE = 1.5;

export interface Leaf {
  id: PaneId;
}

export interface Split {
  dir: 'row' | 'col';
  ratio: number;
  a: Tree;
  b: Tree;
}

export type Tree = Leaf | Split;
export type Side = 'left' | 'right' | 'top' | 'bottom';
export type Zone = Side | 'center';
export type Dir = 'left' | 'right' | 'up' | 'down';

export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface Point {
  x: number;
  y: number;
}

export interface TileBox extends Box {
  id: PaneId;
}

export interface DividerBox extends Box {
  /** Steps from the root to the split: 'a' and 'b'. */
  path: string;
  dir: 'row' | 'col';
  /** Where the split's box starts on its axis. */
  start: number;
  /** The split's length on its axis, without the gap. */
  space: number;
}

/** Where `insertAuto` puts a new leaf: the area the tree fills, the gap between tiles and a leaf to split first. */
export interface Placing {
  width: number;
  height: number;
  gap?: number;
  near?: PaneId | null;
}

export function leaf(id: PaneId): Leaf {
  return { id };
}

export function isLeaf(node: Tree): node is Leaf {
  return 'id' in node;
}

export function leafIds(tree: Tree | null): PaneId[] {
  const out: PaneId[] = [];
  walk(tree, (l) => out.push(l.id));
  return out;
}

export function contains(tree: Tree | null, id: PaneId): boolean {
  let found = false;
  walk(tree, (l) => {
    if (l.id === id) found = true;
  });
  return found;
}

function walk(node: Tree | null, fn: (l: Leaf) => void): void {
  if (!node) return;
  if (isLeaf(node)) {
    fn(node);
    return;
  }
  walk(node.a, fn);
  walk(node.b, fn);
}

function mapLeaves(node: Tree, fn: (l: Leaf) => Tree): Tree {
  if (isLeaf(node)) return fn(node);
  const a = mapLeaves(node.a, fn);
  const b = mapLeaves(node.b, fn);
  return a === node.a && b === node.b ? node : { ...node, a, b };
}

/** Split the leaf `target` and put a new leaf `id` on `side` of it. */
export function insertAt(tree: Tree | null, id: PaneId, target: PaneId, side: Side): Tree {
  if (!tree) return leaf(id);
  if (contains(tree, id)) return tree;
  return mapLeaves(tree, (l) => (l.id === target ? split(l, id, side) : l));
}

function split(old: Leaf, id: PaneId, side: Side): Split {
  const dir = side === 'left' || side === 'right' ? 'row' : 'col';
  const fresh = leaf(id);
  const first = side === 'left' || side === 'top';
  return { dir, ratio: 0.5, a: first ? fresh : old, b: first ? old : fresh };
}

/** Remove a leaf. Its sibling takes the place of their split. */
export function remove(tree: Tree | null, id: PaneId): Tree | null {
  if (!tree) return null;
  if (isLeaf(tree)) return tree.id === id ? null : tree;
  const a = remove(tree.a, id);
  const b = remove(tree.b, id);
  if (!a) return b;
  if (!b) return a;
  return a === tree.a && b === tree.b ? tree : { ...tree, a, b };
}

/** Swap two leaves. */
export function swap(tree: Tree | null, x: PaneId, y: PaneId): Tree | null {
  if (!tree || x === y || !contains(tree, x) || !contains(tree, y)) return tree;
  return mapLeaves(tree, (l) => (l.id === x ? leaf(y) : l.id === y ? leaf(x) : l));
}

/** Take a leaf out and split `target` with it on `side`. */
export function move(tree: Tree | null, id: PaneId, target: PaneId, side: Side): Tree | null {
  if (!tree || id === target || !contains(tree, id) || !contains(tree, target)) return tree;
  return insertAt(remove(tree, id), id, target, side);
}

/**
 * Add a leaf where it fits best: split `near` when it is in the tree,
 * else the largest leaf. The split runs across the longer side.
 */
export function insertAuto(tree: Tree | null, id: PaneId, placing: Placing): Tree {
  if (!tree) return leaf(id);
  if (contains(tree, id)) return tree;
  const { width, height, gap = 0, near = null } = placing;
  const { tiles } = layout(tree, { x: 0, y: 0, w: width, h: height }, gap);
  let pick = near ? tiles.find((t) => t.id === near) : undefined;
  if (!pick) pick = tiles.reduce((big, t) => (t.w * t.h > big.w * big.h ? t : big));
  const side = pick.w >= pick.h * WIDE ? 'right' : 'bottom';
  return insertAt(tree, id, pick.id, side);
}

/** Make the leaves match `ids`: drop the ones not listed, add the missing ones in order. */
export function reconcile(tree: Tree | null, ids: readonly PaneId[], placing: Placing): Tree | null {
  const want = new Set(ids);
  let t = tree;
  for (const id of leafIds(tree)) {
    if (!want.has(id)) t = remove(t, id);
  }
  for (const id of ids) {
    if (!contains(t, id)) t = insertAuto(t, id, placing);
  }
  return t;
}

/**
 * The tree laid out again as an even grid (see `grid`), with the tiles in the
 * order they show now: so a tile you put at the top left stays there.
 */
export function tidy(tree: Tree | null, placing: Placing): Tree | null {
  const { tiles } = layout(tree, { x: 0, y: 0, w: placing.width, h: placing.height }, placing.gap);
  return grid(readingOrder(tiles), placing);
}

/**
 * Tile ids in reading order: lines top to bottom, each line left to right.
 * A tile is on a line when its top is above the middle of the line's first tile.
 */
function readingOrder(tiles: readonly TileBox[]): PaneId[] {
  const out: PaneId[] = [];
  let line: TileBox[] = [];
  let middle = -Infinity;
  const flush = (): void => {
    for (const t of line.sort((a, b) => a.x - b.x)) out.push(t.id);
  };
  for (const t of [...tiles].sort((a, b) => a.y - b.y || a.x - b.x)) {
    if (t.y >= middle) {
      flush();
      line = [];
      middle = t.y + t.h / 2;
    }
    line.push(t);
  }
  flush();
  return out;
}

/**
 * A balanced grid of `ids` in reading order: left to right, then top to bottom.
 * The columns follow the area's shape: about √n on a square area, more on a wide one.
 * Rows share the tiles evenly, so a short row is the last one and its tiles are wider.
 */
export function grid(ids: readonly PaneId[], placing: Placing): Tree | null {
  const n = ids.length;
  if (n === 0) return null;
  const { width, height, gap = 0 } = placing;
  const aspect = width > 0 && height > 0 ? width / height : 1;
  const cols = Math.min(n, Math.ceil(Math.sqrt(n * aspect)));
  const rows = Math.ceil(n / cols);
  const lines: Tree[] = [];
  let at = 0;
  for (let r = 0; r < rows; r++) {
    const count = Math.ceil((n - at) / (rows - r));
    const line = even(ids.slice(at, at + count).map(leaf), 'row', width, gap);
    if (line) lines.push(line);
    at += count;
  }
  return even(lines, 'col', height, gap);
}

/**
 * Nodes side by side ('row') or stacked ('col') in a balanced tree of splits,
 * each with the same share of `length` once the gaps between them are taken out.
 */
function even(nodes: readonly Tree[], dir: Split['dir'], length: number, gap: number): Tree | null {
  if (nodes.length <= 1) return nodes[0] ?? null;
  const half = Math.ceil(nodes.length / 2);
  // Each node gets (length - (k - 1) * gap) / k, so the first `half` with their gaps fill this much.
  const lengthA = (half * (length + gap)) / nodes.length - gap;
  const a = even(nodes.slice(0, half), dir, lengthA, gap);
  const b = even(nodes.slice(half), dir, length - lengthA - gap, gap);
  if (!a || !b) return a ?? b;
  const ratio = length > gap ? clampRatio(lengthA / (length - gap)) : half / nodes.length;
  return { dir, ratio, a, b };
}

/**
 * Keep a ratio inside MIN_RATIO and, when `limit` is given, so that both
 * sides get at least `minPx` of `total`.
 */
export function clampRatio(ratio: number, limit?: { total: number; minPx: number }): number {
  if (!Number.isFinite(ratio)) return 0.5;
  const lo = Math.max(MIN_RATIO, limit && limit.total > 0 ? limit.minPx / limit.total : 0);
  if (lo >= 0.5) return 0.5;
  return Math.min(1 - lo, Math.max(lo, ratio));
}

/** Set the ratio of the split at `path` (a string of 'a' and 'b' steps from the root). */
export function setRatio(tree: Tree, path: string, ratio: number): Tree {
  if (isLeaf(tree)) return tree;
  if (path === '') return { ...tree, ratio: clampRatio(ratio) };
  const step = path[0];
  if (step !== 'a' && step !== 'b') return tree;
  const child = setRatio(tree[step], path.slice(1), ratio);
  return child === tree[step] ? tree : { ...tree, [step]: child };
}

/** Boxes for every leaf and every divider inside `box`. A divider fills the `gap` of its split. */
export function layout(tree: Tree | null, box: Box, gap = 0): { tiles: TileBox[]; dividers: DividerBox[] } {
  const tiles: TileBox[] = [];
  const dividers: DividerBox[] = [];
  if (tree) place(tree, box, '', gap, tiles, dividers);
  return { tiles, dividers };
}

function place(node: Tree, box: Box, path: string, gap: number, tiles: TileBox[], dividers: DividerBox[]): void {
  if (isLeaf(node)) {
    tiles.push({ id: node.id, x: box.x, y: box.y, w: box.w, h: box.h });
    return;
  }
  const row = node.dir === 'row';
  const space = Math.max(0, (row ? box.w : box.h) - gap);
  const sizeA = Math.round(space * node.ratio);
  const sizeB = space - sizeA;
  let a: Box;
  let b: Box;
  if (row) {
    a = { x: box.x, y: box.y, w: sizeA, h: box.h };
    b = { x: box.x + sizeA + gap, y: box.y, w: sizeB, h: box.h };
    dividers.push({ path, dir: 'row', x: box.x + sizeA, y: box.y, w: gap, h: box.h, start: box.x, space });
  } else {
    a = { x: box.x, y: box.y, w: box.w, h: sizeA };
    b = { x: box.x, y: box.y + sizeA + gap, w: box.w, h: sizeB };
    dividers.push({ path, dir: 'col', x: box.x, y: box.y + sizeA, w: box.w, h: gap, start: box.y, space });
  }
  place(node.a, a, path + 'a', gap, tiles, dividers);
  place(node.b, b, path + 'b', gap, tiles, dividers);
}

/**
 * Where a dragged tile lands on `rect`: 'center' swaps, an edge splits there.
 * `edge` is the share of the width or height that makes an edge.
 */
export function dropZone(rect: Box, at: Point, edge = 0.25): Zone {
  const fx = rect.w > 0 ? (at.x - rect.x) / rect.w : 0.5;
  const fy = rect.h > 0 ? (at.y - rect.y) / rect.h : 0.5;
  const others: readonly (readonly [Side, number])[] = [
    ['right', 1 - fx],
    ['top', fy],
    ['bottom', 1 - fy],
  ];
  let best: readonly [Side, number] = ['left', fx];
  for (const s of others) if (s[1] < best[1]) best = s;
  return best[1] < edge ? best[0] : 'center';
}

/** The tile next to `id` in a direction, or null. Nearest first, then the one that overlaps most. */
export function neighbor(tiles: readonly TileBox[], id: PaneId, dir: Dir): PaneId | null {
  const cur = tiles.find((t) => t.id === id);
  if (!cur) return null;
  const horizontal = dir === 'left' || dir === 'right';
  let best: PaneId | null = null;
  let bestDist = Infinity;
  let bestOverlap = -Infinity;
  for (const t of tiles) {
    if (t.id === id) continue;
    const dist =
      dir === 'right'
        ? t.x - (cur.x + cur.w)
        : dir === 'left'
          ? cur.x - (t.x + t.w)
          : dir === 'down'
            ? t.y - (cur.y + cur.h)
            : cur.y - (t.y + t.h);
    if (dist < -1) continue;
    const overlap = horizontal
      ? Math.min(cur.y + cur.h, t.y + t.h) - Math.max(cur.y, t.y)
      : Math.min(cur.x + cur.w, t.x + t.w) - Math.max(cur.x, t.x);
    if (overlap <= 0) continue;
    const d = Math.max(0, dist);
    if (d < bestDist || (d === bestDist && overlap > bestOverlap)) {
      best = t.id;
      bestDist = d;
      bestOverlap = overlap;
    }
  }
  return best;
}
