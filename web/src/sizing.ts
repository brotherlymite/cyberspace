// The text size of a tile's terminal (SPEC 13.2). Every tile is a live
// terminal at any size, and each one picks its own font: 12 px, or smaller
// in a narrow tile so it shows closer to 80 columns, but never below 9 px.

export interface Cell {
  w: number;
  h: number;
}

/** The font size of a terminal with room for 80 columns, and the size its cell is measured at. */
export const BASE_FONT = 12;
/** The smallest font a narrow tile steps down to. */
const MIN_FONT = 9;
/** The width a narrow tile's font aims for. */
const WANT_COLS = 80;
// xterm and tmux cope with tiny terminals, but not with an empty one.
const MIN_COLS = 2;
const MIN_ROWS = 1;

export interface FontChoice {
  fontSize: number;
  cols: number;
  rows: number;
}

/**
 * The font size for a terminal box and the grid it gives. Below 80 columns
 * the font steps down 1 px at a time while that brings it closer to 80.
 * The cell grows in step with the font, so the 12 px cell gives every size.
 */
export function fontFor({ width, height, cellAt12 }: { width: number; height: number; cellAt12: Cell }): FontChoice {
  const colsAt = (size: number): number => Math.floor(width / ((cellAt12.w * size) / BASE_FONT));
  const miss = (size: number): number => Math.abs(WANT_COLS - colsAt(size));
  let fontSize = BASE_FONT;
  while (fontSize > MIN_FONT && miss(fontSize - 1) < miss(fontSize)) fontSize -= 1;
  return {
    fontSize,
    cols: Math.max(MIN_COLS, colsAt(fontSize)),
    rows: Math.max(MIN_ROWS, Math.floor(height / ((cellAt12.h * fontSize) / BASE_FONT))),
  };
}
