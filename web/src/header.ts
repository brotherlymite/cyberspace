// The header: state chips, "Next waiting" and "+N hidden" (SPEC 13.1).

import { byId, fill, h } from './dom.ts';
import { CHIP_LAMPS, type ChipCounts, type ChipLamp } from './store.ts';
import { cleanLine } from './text.ts';
import type { PaneId, PaneInfo } from './types.ts';

export interface HeaderHost {
  openChip(lamp: ChipLamp): void;
  nextWaiting(step: number): void;
  unhide(id: PaneId | null): void;
}

export class Header {
  private readonly chips = new Map<ChipLamp, HTMLButtonElement>();
  private readonly next = byId('next-waiting', HTMLButtonElement);
  private readonly hiddenBtn = byId('hidden-btn', HTMLButtonElement);
  private readonly hiddenMenu = byId('hidden-menu');
  private readonly host: HeaderHost;

  constructor(host: HeaderHost) {
    this.host = host;
    for (const lamp of CHIP_LAMPS) {
      const chip = document.querySelector(`.chip[data-lamp="${lamp}"]`);
      if (!(chip instanceof HTMLButtonElement)) throw new Error(`missing chip ${lamp}`);
      chip.addEventListener('click', () => this.host.openChip(lamp));
      this.chips.set(lamp, chip);
    }
    this.next.addEventListener('click', () => this.host.nextWaiting(1));
    this.hiddenBtn.addEventListener('click', () => this.toggleMenu());
    document.addEventListener('pointerdown', (e) => {
      if (!this.hiddenMenu.hidden && !(e.target instanceof Element && e.target.closest('.hidden-wrap'))) this.toggleMenu(false);
    });
  }

  render(counts: ChipCounts, waiting: number, hidden: PaneInfo[]): void {
    for (const lamp of CHIP_LAMPS) {
      const chip = this.chips.get(lamp);
      if (!chip) continue;
      const c = counts[lamp];
      const count = chip.querySelector('.chip-count');
      if (count) count.textContent = String(c.total);
      chip.classList.toggle('is-zero', c.total === 0);
      chip.classList.toggle('has-unseen', c.unseen > 0);
      const word = chip.querySelector('.chip-label')?.textContent ?? lamp;
      chip.title = c.total === 0 ? `${word}: none` : `${word}: ${c.total}${c.unseen ? `, ${c.unseen} unseen` : ''}. Open the next one.`;
      chip.disabled = c.total === 0;
    }
    this.next.disabled = waiting === 0;
    this.next.classList.toggle('has-waiting', waiting > 0);

    this.hiddenBtn.hidden = hidden.length === 0;
    this.hiddenBtn.textContent = `+${hidden.length} hidden`;
    if (hidden.length === 0) this.toggleMenu(false);
    fill(this.hiddenMenu,
      ...hidden.map((p) =>
        h('button', {
          class: 'menu-item',
          text: cleanLine(p.title, 80),
          attrs: { type: 'button', role: 'menuitem' },
          on: {
            click: () => {
              this.toggleMenu(false);
              this.host.unhide(p.id);
            },
          },
        }),
      ),
      hidden.length > 1
        ? h('button', {
            class: 'menu-item menu-all',
            text: 'Show all',
            attrs: { type: 'button', role: 'menuitem' },
            on: {
              click: () => {
                this.toggleMenu(false);
                this.host.unhide(null);
              },
            },
          })
        : null,
    );
  }

  private toggleMenu(open = this.hiddenMenu.hidden): void {
    this.hiddenMenu.hidden = !open;
    this.hiddenBtn.setAttribute('aria-expanded', String(open));
  }
}
