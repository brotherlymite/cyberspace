// The manager dock: a 40 px bar with the voice button, which opens to a third
// of the window with the manager chat (chat.ts) and the activity log (SPEC 13.1, 16).

import { byId, h, lampEl } from './dom.ts';
import type { CoreState } from './managerdata.ts';
import { cleanLine, clock } from './text.ts';
import { END_CALL_TITLE, askWords } from './panevoicedata.ts';
import type { Lamp, NoticeLevel, PaneId } from './types.ts';

export interface Activity {
  text: string;
  lamp?: Lamp;
  level?: NoticeLevel;
}

export interface DockHost {
  toggle(): void;
  /** The bar's voice button: talk to the manager without opening the dock. */
  talk(): void;
  /** The pointer is on the voice button: get the call ready. */
  warm(): void;
  /** The pending badge on the bar: open the dock at the first waiting card. */
  showWaiting(): void;
  /** The pane call's red dot in the bar: end the call. */
  endPaneCall(): void;
  /** A pane that asks for a call, shown in the bar: allow it. */
  allowPaneCall(pane: PaneId): void;
}

const MAX_ENTRIES = 300;

export class Dock {
  private readonly el = byId('dock');
  private readonly body = byId('dock-body');
  private readonly list = byId('activity');
  private readonly last = byId('dock-last');
  private readonly count = byId('dock-count');
  private readonly core = byId('bar-voice', HTMLButtonElement);
  private readonly coreState = byId('core-state');
  private readonly pending = byId('dock-pending', HTMLButtonElement);
  private readonly pendingCount = byId('dock-pending-count');
  private readonly paneCall = byId('bar-pane-call', HTMLButtonElement);
  private readonly paneAsk = byId('bar-pane-ask', HTMLButtonElement);
  /** The pane the ask button allows. */
  private asking: PaneId | null = null;
  private entries = 0;

  constructor(host: DockHost) {
    this.core.addEventListener('click', () => host.talk());
    this.core.addEventListener('pointerenter', () => host.warm());
    byId('dock-expand').addEventListener('click', () => host.toggle());
    this.pending.addEventListener('click', () => host.showWaiting());
    this.paneCall.addEventListener('click', () => host.endPaneCall());
    this.paneAsk.addEventListener('click', () => {
      if (this.asking !== null) host.allowPaneCall(this.asking);
    });
  }

  /** The pane call that runs (its red dot), and a pane that asks for a call while its tile is not on screen. */
  setPaneVoice(calling: PaneId | null, asking: { pane: PaneId; program: string | null } | null): void {
    this.paneCall.hidden = calling === null;
    byId('bar-pane-call-text').textContent = calling ?? '';
    this.paneCall.title = calling === null ? '' : `${calling}: ${END_CALL_TITLE}`;
    this.asking = asking?.pane ?? null;
    this.paneAsk.hidden = asking === null;
    this.paneAsk.textContent = asking === null ? '' : askWords(asking.pane, asking.program);
  }

  get open(): boolean {
    return !this.body.hidden;
  }

  setOpen(open: boolean): void {
    this.body.hidden = !open;
    this.el.classList.toggle('is-open', open);
    byId('dock-expand').setAttribute('aria-expanded', String(open));
    byId('dock-expand').title = open ? 'Hide the manager and the activity log (Leader m)' : 'Show the manager and the activity log (Leader m)';
  }

  /** The voice button's state, the word on it, and its tooltip. */
  setCore(state: CoreState, word: string, detail: string): void {
    this.core.dataset['state'] = state;
    this.coreState.textContent = word;
    this.coreState.dataset['state'] = state;
    this.core.title = detail;
  }

  /** How loud the voice is, 0 to 1, for the ring on the voice button; null when no call runs. */
  setLevel(level: number | null): void {
    if (level === null) this.core.style.removeProperty('--level');
    else this.core.style.setProperty('--level', level.toFixed(3));
  }

  /** The count of actions that wait for your approval. */
  setPending(n: number): void {
    this.pending.hidden = n === 0;
    this.pendingCount.textContent = String(n);
    this.pending.title = `${n} action${n === 1 ? '' : 's'} of the manager wait${n === 1 ? 's' : ''} for your approval. Show ${n === 1 ? 'it' : 'them'}.`;
  }

  /** A new line from the manager: the bar shows it while the dock is closed. */
  showLine(text: string, level: NoticeLevel): void {
    const now = new Date();
    this.last.replaceChildren(h('span', { class: 'act-time', text: clock(now) }), ' ', h('span', { class: 'dock-who', text: 'Manager' }), ' ', cleanLine(text, 300));
    this.last.dataset['level'] = level;
  }

  /** Add an entry at the top of the log. */
  log(entry: Activity): void {
    const now = new Date();
    const text = cleanLine(entry.text, 400);
    const row = h(
      'li',
      { class: 'act', data: { level: entry.level ?? 'info' } },
      h('time', { class: 'act-time', text: clock(now), attrs: { datetime: now.toISOString() } }),
      h('span', { class: 'act-mark' }, entry.lamp ? lampEl(entry.lamp) : null),
      h('span', { class: 'act-text', text }),
    );
    this.list.prepend(row);
    while (this.list.childElementCount > MAX_ENTRIES) this.list.lastElementChild?.remove();
    this.entries += 1;
    this.last.replaceChildren(h('span', { class: 'act-time', text: clock(now) }), ' ', text);
    this.last.dataset['level'] = entry.level ?? 'info';
    this.count.textContent = `${this.entries} event${this.entries === 1 ? '' : 's'}`;
  }
}
