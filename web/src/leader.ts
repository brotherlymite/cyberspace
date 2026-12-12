// The leader key: Ctrl+Space, then one key (SPEC 13.5).
// It listens in the capture phase on the window, so it sees keys before a
// terminal does. Without the leader, keys go where the focus is.

import { byId } from './dom.ts';

const TIMEOUT_MS = 1500;
const MISS_MS = 900;
const MODIFIERS: Record<string, true> = { Shift: true, Control: true, Alt: true, Meta: true, CapsLock: true };

/** What a key after the leader does. */
export type LeaderAction =
  | 'launcher'
  | 'terminal'
  | 'next-waiting'
  | 'previous-waiting'
  | 'wall-or-focus'
  | 'zoom'
  | 'shell'
  | 'move-left'
  | 'move-down'
  | 'move-up'
  | 'move-right'
  | 'inspector'
  | 'dock'
  | 'talk'
  | 'wall'
  | 'tidy'
  | 'wall-next'
  | 'wall-previous'
  | 'wall-new'
  | `wall-${1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9}`
  | 'tasks'
  | 'settings';

const ACTIONS: Record<string, LeaderAction> = {
  n: 'launcher',
  Enter: 'terminal',
  j: 'next-waiting',
  k: 'previous-waiting',
  x: 'wall-or-focus',
  z: 'zoom',
  s: 'shell',
  H: 'move-left',
  J: 'move-down',
  K: 'move-up',
  L: 'move-right',
  i: 'inspector',
  m: 'dock',
  v: 'talk',
  w: 'wall',
  g: 'tidy',
  ']': 'wall-next',
  '[': 'wall-previous',
  W: 'wall-new',
  '1': 'wall-1',
  '2': 'wall-2',
  '3': 'wall-3',
  '4': 'wall-4',
  '5': 'wall-5',
  '6': 'wall-6',
  '7': 'wall-7',
  '8': 'wall-8',
  '9': 'wall-9',
  t: 'tasks',
  ',': 'settings',
};

function isLeader(e: KeyboardEvent): boolean {
  return e.ctrlKey && !e.altKey && !e.metaKey && (e.code === 'Space' || e.key === ' ');
}

export class Leader {
  private armed = false;
  private timer: number | undefined;
  private readonly mark = byId('leader-mark');
  private readonly label = byId('leader-label');
  /** Runs an action. Returns false when it does nothing right now. */
  private readonly act: (action: LeaderAction) => boolean;
  /** Leader twice sends Ctrl+Space itself to the focused terminal. */
  private readonly literal: () => void;

  constructor(act: (action: LeaderAction) => boolean, literal: () => void) {
    this.act = act;
    this.literal = literal;
    window.addEventListener('keydown', (e) => this.onKey(e), true);
    window.addEventListener('blur', () => this.disarm());
  }

  private onKey(e: KeyboardEvent): void {
    if (e.isComposing) return;
    if (!this.armed) {
      if (!isLeader(e)) return;
      stop(e);
      this.arm();
      return;
    }
    if (MODIFIERS[e.key]) return;
    stop(e);
    this.disarm();
    if (isLeader(e)) {
      this.literal();
      return;
    }
    if (e.key === 'Escape') return;
    const action = ACTIONS[e.key];
    if (action === undefined || !this.act(action)) this.miss(e.key);
  }

  private arm(): void {
    this.armed = true;
    this.label.textContent = 'Leader';
    this.mark.classList.remove('is-miss');
    this.mark.hidden = false;
    // Restart the countdown bar.
    this.mark.classList.remove('is-counting');
    void this.mark.offsetWidth;
    this.mark.classList.add('is-counting');
    window.clearTimeout(this.timer);
    this.timer = window.setTimeout(() => this.disarm(), TIMEOUT_MS);
  }

  private disarm(): void {
    this.armed = false;
    window.clearTimeout(this.timer);
    this.mark.hidden = true;
    this.mark.classList.remove('is-counting', 'is-miss');
  }

  /** Say briefly that the key has no action. */
  private miss(key: string): void {
    this.label.textContent = `No action for ${key.length === 1 ? key : key.slice(0, 12)}`;
    this.mark.classList.add('is-miss');
    this.mark.hidden = false;
    this.timer = window.setTimeout(() => this.disarm(), MISS_MS);
  }
}

function stop(e: KeyboardEvent): void {
  e.preventDefault();
  e.stopImmediatePropagation();
}
