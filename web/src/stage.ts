// The stage draws a split tree of tiles: dividers to drag, tiles to drag onto each other.

import { h } from './dom.ts';
import {
  clampRatio,
  dropZone,
  layout,
  move,
  setRatio,
  swap,
  type Box,
  type DividerBox,
  type TileBox,
  type Zone,
  type Tree,
} from './layout.ts';
import { cleanLine } from './text.ts';
import { TileView, type TileHost } from './tile.ts';
import type { PaneId, PaneInfo } from './types.ts';
import { isLocalPane } from './wire.ts';

/** Space between tiles; the dividers fill it. */
export const GAP = 6;
/** The smallest tile side a divider drag leaves: the 30 px header and one terminal row. */
const MIN_TILE = 44;
/** How far the pointer moves before a header press becomes a drag. */
const DRAG_START = 5;

export interface StageHost extends TileHost {
  readonly focusId: PaneId | null;
  setTree(tree: Tree): void;
}

export class Stage {
  readonly el: HTMLDivElement;
  private readonly views = new Map<PaneId, TileView>();
  private readonly dividers = new Map<string, { el: HTMLDivElement; box: DividerBox }>();
  private tiles: TileBox[] = [];
  private tree: Tree | null = null;
  private panes = new Map<PaneId, PaneInfo>();
  private readonly host: StageHost;

  constructor(parent: HTMLElement, host: StageHost) {
    this.host = host;
    this.el = h('div', { class: 'stage-inner' });
    parent.append(this.el);
  }

  /** The inner size the tree is laid out in. */
  get size(): { w: number; h: number } {
    return { w: this.el.clientWidth, h: this.el.clientHeight };
  }

  get boxes(): readonly TileBox[] {
    return this.tiles;
  }

  view(id: PaneId): TileView | undefined {
    const view = this.views.get(id);
    return view?.el.hidden ? undefined : view;
  }

  allViews(): IterableIterator<TileView> {
    return this.views.values();
  }

  render(tree: Tree | null, panes: ReadonlyMap<PaneId, PaneInfo>): void {
    this.tree = tree;
    this.panes = new Map(panes);
    const box: Box = { x: 0, y: 0, w: this.el.clientWidth, h: this.el.clientHeight };
    const { tiles, dividers } = layout(tree, box, GAP);
    this.tiles = tiles;
    const keep = new Set<PaneId>();
    for (const t of tiles) {
      const pane = panes.get(t.id);
      if (!pane) continue;
      keep.add(t.id);
      let v = this.views.get(t.id);
      if (!v) {
        v = new TileView(pane, this.host);
        this.views.set(t.id, v);
        this.el.append(v.el);
      }
      if (v.el.hidden) v.el.hidden = false;
      v.update(pane, t, this.host.focusId === t.id);
    }
    for (const [id, v] of this.views) {
      if (keep.has(id)) continue;
      // A direct shell has no tmux session to reattach to. Keep its PTY
      // and scrollback across wall changes, hiding, and zoom.
      if (panes.has(id) && isLocalPane(id)) {
        if (!v.el.hidden) v.el.hidden = true;
      } else {
        v.dispose();
        this.views.delete(id);
      }
    }
    this.drawDividers(dividers);
  }

  /** Place the dividers. An element is kept while its split stays, so a drag keeps its pointer. */
  private drawDividers(boxes: DividerBox[]): void {
    const keep = new Set<string>();
    for (const box of boxes) {
      const key = `${box.path}:${box.dir}`;
      keep.add(key);
      let d = this.dividers.get(key);
      if (!d) {
        const el = h('div', {
          class: `divider divider-${box.dir}`,
          attrs: { role: 'separator', 'aria-orientation': box.dir === 'row' ? 'vertical' : 'horizontal' },
        });
        const entry = { el, box };
        el.addEventListener('pointerdown', (e) => this.dragDivider(entry.box, el, e));
        this.el.append(el);
        this.dividers.set(key, entry);
        d = entry;
      }
      d.box = box;
      const s = d.el.style;
      s.left = `${box.x}px`;
      s.top = `${box.y}px`;
      s.width = `${box.w}px`;
      s.height = `${box.h}px`;
    }
    for (const [key, d] of this.dividers) {
      if (!keep.has(key)) {
        d.el.remove();
        this.dividers.delete(key);
      }
    }
  }

  private dragDivider(d: DividerBox, el: HTMLDivElement, e: PointerEvent): void {
    if (e.button !== 0 || !this.tree) return;
    e.preventDefault();
    el.setPointerCapture(e.pointerId);
    el.classList.add('is-dragging');
    const origin = this.el.getBoundingClientRect();
    const onMove = (ev: PointerEvent): void => {
      if (!this.tree) return;
      const pos = d.dir === 'row' ? ev.clientX - origin.left : ev.clientY - origin.top;
      const ratio = clampRatio((pos - d.start - GAP / 2) / d.space, { total: d.space, minPx: MIN_TILE });
      this.host.setTree(setRatio(this.tree, d.path, ratio));
    };
    // The drag ends when the pointer is let go or the capture is lost.
    const onEnd = (): void => {
      el.removeEventListener('pointermove', onMove);
      el.removeEventListener('lostpointercapture', onEnd);
      el.classList.remove('is-dragging');
    };
    el.addEventListener('pointermove', onMove);
    el.addEventListener('lostpointercapture', onEnd);
  }

  /** Drag a tile by its header: drop in the middle of another tile to swap, on its edge to split there. */
  startDrag(id: PaneId, e: PointerEvent): void {
    const head = e.currentTarget;
    if (!(head instanceof HTMLElement)) return;
    const startX = e.clientX;
    const startY = e.clientY;
    let ghost: HTMLDivElement | null = null;
    let hint: HTMLDivElement | null = null;
    let target: { id: PaneId; zone: Zone } | null = null;
    head.setPointerCapture(e.pointerId);

    const onMove = (ev: PointerEvent): void => {
      if (!ghost) {
        if (Math.hypot(ev.clientX - startX, ev.clientY - startY) < DRAG_START) return;
        const pane = this.panes.get(id);
        ghost = h('div', { class: 'drag-ghost', text: cleanLine(pane?.title ?? id, 80) });
        hint = h('div', { class: 'drop-hint' });
        document.body.append(ghost);
        this.el.append(hint);
        this.el.classList.add('is-dragging');
      }
      ghost.style.left = `${ev.clientX + 12}px`;
      ghost.style.top = `${ev.clientY + 12}px`;
      const origin = this.el.getBoundingClientRect();
      const x = ev.clientX - origin.left;
      const y = ev.clientY - origin.top;
      const over = this.tiles.find((t) => t.id !== id && x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h);
      target = over ? { id: over.id, zone: dropZone(over, { x, y }) } : null;
      if (hint) placeHint(hint, over ?? null, target?.zone ?? 'center');
    };
    const onUp = (): void => {
      if (!target || !this.tree) return;
      const next = target.zone === 'center' ? swap(this.tree, id, target.id) : move(this.tree, id, target.id, target.zone);
      if (next && next !== this.tree) this.host.setTree(next);
    };
    // Capture ends after pointerup, on cancel, or when the tile goes away.
    const onEnd = (): void => {
      head.removeEventListener('pointermove', onMove);
      head.removeEventListener('pointerup', onUp);
      head.removeEventListener('lostpointercapture', onEnd);
      ghost?.remove();
      hint?.remove();
      this.el.classList.remove('is-dragging');
    };
    head.addEventListener('pointermove', onMove);
    head.addEventListener('pointerup', onUp);
    head.addEventListener('lostpointercapture', onEnd);
  }
}

function placeHint(hint: HTMLDivElement, over: TileBox | null, zone: Zone): void {
  hint.hidden = over === null;
  if (!over) return;
  let { x, y, w, h: hh } = over;
  if (zone === 'left') w /= 2;
  else if (zone === 'right') {
    x += w / 2;
    w /= 2;
  } else if (zone === 'top') hh /= 2;
  else if (zone === 'bottom') {
    y += hh / 2;
    hh /= 2;
  }
  hint.dataset['zone'] = zone;
  const s = hint.style;
  s.left = `${x}px`;
  s.top = `${y}px`;
  s.width = `${w}px`;
  s.height = `${hh}px`;
}
