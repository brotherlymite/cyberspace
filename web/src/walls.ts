// Pages of the Wall (SPEC 13.2). Each wall has its own tiles; a new pane
// opens on the wall you look at. Walls are shown by their place: 1, 2, 3.

import type { PaneId } from './types.ts';

/** A wall's id: it stays while the wall lives, even when walls before it close. */
export type WallId = number;

/** The most walls: one per digit key (Leader 1 to 9). */
export const MAX_WALLS = 9;

/** What the window keeps between runs (parsed back by `parseWallSave` in wire.ts). */
export interface WallSave {
  readonly pages: readonly WallId[];
  readonly current: WallId;
  readonly of: ReadonlyMap<PaneId, WallId>;
}

export class Walls {
  private pages: WallId[] = [1];
  private shown: WallId = 1;
  private nextId = 2;
  private readonly of = new Map<PaneId, WallId>();

  /** Walls from a save; a save that does not hold together starts fresh. */
  static from(save: WallSave | null): Walls {
    const w = new Walls();
    if (!save || save.pages.length === 0 || save.pages.length > MAX_WALLS) return w;
    const pages = [...new Set(save.pages)].filter((p) => Number.isSafeInteger(p) && p > 0);
    if (pages.length === 0) return w;
    w.pages = pages;
    w.shown = pages.includes(save.current) ? save.current : (pages[0] ?? 1);
    w.nextId = Math.max(...pages) + 1;
    for (const [id, wall] of save.of) if (pages.includes(wall)) w.of.set(id, wall);
    return w;
  }

  /** The walls in their order. */
  get list(): readonly WallId[] {
    return this.pages;
  }

  /** The wall you look at. */
  get current(): WallId {
    return this.shown;
  }

  /** The place of the wall you look at, from 0. */
  get index(): number {
    return Math.max(0, this.pages.indexOf(this.shown));
  }

  wallOf(id: PaneId): WallId | undefined {
    return this.of.get(id);
  }

  /** The ids that are on `wall`, in their order. */
  on<T extends { readonly id: PaneId }>(wall: WallId, panes: readonly T[]): T[] {
    return panes.filter((p) => this.of.get(p.id) === wall);
  }

  /**
   * Put the panes without a wall on the one you look at, and forget panes
   * that are gone. True when anything changed.
   */
  settle(ids: readonly PaneId[]): boolean {
    let changed = false;
    const live = new Set(ids);
    for (const id of [...this.of.keys()]) {
      if (!live.has(id)) {
        this.of.delete(id);
        changed = true;
      }
    }
    for (const id of ids) {
      if (!this.of.has(id)) {
        this.of.set(id, this.shown);
        changed = true;
      }
    }
    return changed;
  }

  /** Look at the wall in place `index`. False when there is none or it is shown already. */
  show(index: number): boolean {
    const wall = this.pages[index];
    if (wall === undefined || wall === this.shown) return false;
    this.shown = wall;
    return true;
  }

  /** Look at the next (1) or previous (-1) wall; it stops at the ends. */
  step(delta: number): boolean {
    return this.show(this.index + delta);
  }

  /** A new wall after the last one, shown at once. Null when there are 9. */
  add(): WallId | null {
    if (this.pages.length >= MAX_WALLS) return null;
    const wall = this.nextId;
    this.nextId += 1;
    this.pages.push(wall);
    this.shown = wall;
    return wall;
  }

  /**
   * The wall a closing wall's tiles move to: the one before it, or after it
   * for the first. Null for the last wall left, which cannot close.
   */
  heir(wall: WallId): WallId | null {
    const i = this.pages.indexOf(wall);
    if (i === -1 || this.pages.length < 2) return null;
    return this.pages[i === 0 ? 1 : i - 1] ?? null;
  }

  /** Close a wall. Its tiles, hidden ones too, move to its heir, which is then shown. */
  close(wall: WallId): WallId | null {
    const heir = this.heir(wall);
    if (heir === null) return null;
    for (const [id, w] of this.of) if (w === wall) this.of.set(id, heir);
    this.pages = this.pages.filter((p) => p !== wall);
    this.shown = heir;
    return heir;
  }

  /** Put a pane on another wall. */
  move(id: PaneId, wall: WallId): boolean {
    if (!this.pages.includes(wall) || this.of.get(id) === wall) return false;
    this.of.set(id, wall);
    return true;
  }

  /** A JSON value for the save; `keep` picks the panes worth keeping (deckd's, not the window's own). */
  toJSON(keep: (id: PaneId) => boolean): { pages: WallId[]; current: WallId; of: Record<string, WallId> } {
    const of: Record<string, WallId> = {};
    for (const [id, wall] of this.of) if (keep(id)) of[id] = wall;
    return { pages: [...this.pages], current: this.shown, of };
  }
}

/** A sideways swipe this long (in wheel pixels) turns the page. */
const SWIPE_PX = 140;
/** After a turn, the rest of the same swipe is ignored for this long. */
const SWIPE_REST_MS = 450;

/**
 * Turns sideways wheel motion (a two-finger trackpad swipe) into page turns.
 * Mostly-vertical motion is scrolling and resets it.
 */
export class Swipe {
  private x = 0;
  private until = 0;

  /** True when this motion is sideways (the caller then keeps it from the page). */
  static sideways(dx: number, dy: number): boolean {
    return Math.abs(dx) > Math.abs(dy) * 2;
  }

  /** Feed one wheel event: 1 for the next wall, -1 for the previous, 0 for none yet. */
  feed(dx: number, dy: number, now: number): -1 | 0 | 1 {
    if (!Swipe.sideways(dx, dy)) {
      this.x = 0;
      return 0;
    }
    if (now < this.until) return 0;
    this.x += dx;
    if (Math.abs(this.x) < SWIPE_PX) return 0;
    const turn = this.x > 0 ? 1 : -1;
    this.x = 0;
    this.until = now + SWIPE_REST_MS;
    return turn;
  }
}
