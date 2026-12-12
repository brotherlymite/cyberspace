import { test } from 'node:test';
import assert from 'node:assert/strict';
import { fontFor } from '../src/sizing.ts';

// A 12 px cell of the terminal font.
const CELL = { w: 7.2, h: 15 };

test('a tile with room for 80 columns keeps the 12 px font', () => {
  assert.deepEqual(fontFor({ width: 1000, height: 600, cellAt12: CELL }), { fontSize: 12, cols: 138, rows: 40 });
});

test('a narrow tile steps the font down to get closer to 80 columns', () => {
  // 69 columns at 12 px, 75 at 11, 83 at 10, 92 at 9: 10 px is closest.
  assert.deepEqual(fontFor({ width: 500, height: 300, cellAt12: CELL }), { fontSize: 10, cols: 83, rows: 24 });
});

test('the font stays when a smaller one would miss 80 columns by more', () => {
  // 77 columns at 12 px, 84 at 11.
  assert.equal(fontFor({ width: 560, height: 300, cellAt12: CELL }).fontSize, 12);
});

test('a very narrow tile stops at 9 px', () => {
  assert.deepEqual(fontFor({ width: 300, height: 200, cellAt12: CELL }), { fontSize: 9, cols: 55, rows: 17 });
});

test('a tiny tile still gets a terminal of at least 2 columns and 1 row', () => {
  for (const [width, height] of [[10, 5], [0, 0], [-20, -8]] as const) {
    const { fontSize, cols, rows } = fontFor({ width, height, cellAt12: CELL });
    assert.ok(fontSize >= 9 && fontSize <= 12, `${fontSize} px at ${width}x${height}`);
    assert.ok(cols >= 2 && rows >= 1, `${cols}x${rows} at ${width}x${height}`);
  }
});
