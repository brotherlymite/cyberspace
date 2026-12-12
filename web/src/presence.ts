// The window's presence, for the notification policy (SPEC 18): deckd sends
// nothing to Telegram while the window has focus and you used it in the last
// five minutes. The window says when it gains or loses focus, and while you
// type or click, at most every 30 seconds.

import { deckCall } from './bridge.ts';
import { parseNull } from './wire.ts';

const EVERY_MS = 30_000;

export interface PresenceHost {
  readonly linked: boolean;
  /** A presence call failed. */
  failed(error: unknown): void;
}

export class PresenceReporter {
  private readonly host: PresenceHost;
  private lastInput = Date.now();
  private lastSent = 0;
  /** A send waiting for the 30 s gap to pass, for input since the last one. */
  private later: number | undefined;

  constructor(host: PresenceHost) {
    this.host = host;
    window.addEventListener('focus', () => this.send());
    window.addEventListener('blur', () => this.send());
    const input = (): void => this.input();
    for (const name of ['keydown', 'pointerdown', 'wheel'] as const) window.addEventListener(name, input, { capture: true, passive: true });
  }

  /** Tell deckd now: the link came up, or the focus changed. */
  send(): void {
    window.clearTimeout(this.later);
    this.later = undefined;
    if (!this.host.linked) return;
    this.lastSent = Date.now();
    deckCall({ cmd: 'presence', args: { focused: document.hasFocus(), last_input: Math.floor(this.lastInput / 1000) } })
      .then((v) => parseNull(v, 'presence'))
      .catch((e: unknown) => this.host.failed(e));
  }

  private input(): void {
    this.lastInput = Date.now();
    if (this.later !== undefined) return;
    const wait = this.lastSent + EVERY_MS - this.lastInput;
    if (wait <= 0) this.send();
    else this.later = window.setTimeout(() => this.send(), wait);
  }
}
