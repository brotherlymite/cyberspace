// One tile on the stage: a header and a live terminal at any size (SPEC 13.2, 13.4).
// An ended pane keeps its terminal, since tmux holds its last screen; the
// header shows the exit state and its buttons.

import { syncBadge } from './badges.ts';
import { fill, h, lampEl } from './dom.ts';
import { END_CALL_TITLE, askWords } from './panevoicedata.ts';
import type { TileVoice } from './panevoice.ts';
import type { Cell } from './sizing.ts';
import { lampWord, paneEnded } from './store.ts';
import { LiveTerm, type AttachEnd, type TermSource } from './term.ts';
import { cleanLine, tildify } from './text.ts';
import { moreButton, type MenuItem } from './ui.ts';
import type { TileBox } from './layout.ts';
import type { PaneId, PaneInfo, SyncReport, TaskId } from './types.ts';
import { isLocalPane } from './wire.ts';

export interface TileHost {
  readonly view: 'wall' | 'focus';
  readonly zoomed: PaneId | null;
  readonly home: string | null;
  /** The 12 px cell of the terminal font; null until it is measured. */
  readonly cell: Cell | null;
  readonly linked: boolean;
  /** True in remote mode: panes run on the VPS. */
  readonly remote: boolean;
  /** The sync report of the workspace the pane works in, if it has one. */
  syncFor(pane: PaneInfo): SyncReport | null;
  select(id: PaneId): void;
  /** Draw every tile again. */
  refresh(): void;
  openFocus(id: PaneId): void;
  hide(id: PaneId): void;
  /** The Wall menu items that move this tile to another wall. */
  moveItems(id: PaneId): MenuItem[];
  closeShell(id: PaneId): void;
  closePane(id: PaneId): void;
  /** Start an ended agent again from its session. True when deckd did it. */
  resume(id: PaneId): Promise<boolean>;
  toggleZoom(id: PaneId): void;
  /** Pick the task this pane works for. */
  linkTask(id: PaneId): void;
  /** Open a task on the Tasks screen. */
  openTask(id: TaskId): void;
  /** A laptop terminal ended, or never started (`error`): its tile goes. */
  closeLocal(id: PaneId, error?: string): void;
  /** True for a laptop terminal the window brought back from its last run. */
  restoredLocal(id: PaneId): boolean;
  typed(id: PaneId): void;
  startDrag(id: PaneId, e: PointerEvent): void;
  /** A message from the app core did not parse and was dropped. */
  dropped(what: string, error: unknown): void;
  /** What the tile shows about a call with its program (SPEC 13.8). */
  voiceFor(id: PaneId): TileVoice;
  /** The pane asks for a call: you allow it. */
  allowCall(id: PaneId): void;
  /** The reply of the call waits for a click: play it. */
  hearCall(id: PaneId): void;
  /** The red dot: end the call. */
  endCall(): void;
  /** The sign-in page a program in the pane opened, while it waits for your click (SPEC 11.6). */
  signInFor(id: PaneId): TileSignIn | null;
  /** Open that page in your browser. */
  signIn(id: PaneId): void;
  /** Hand the address the browser ended on to the program in the pane. */
  finishSignIn(id: PaneId, typed: string): void;
  /** Take the sign-in bar away. */
  dropSignIn(id: PaneId): void;
}

export interface TileSignIn {
  /** What you sign in to: "Claude". */
  site: string;
  /** The page waits for your click, opens, waits for the address it ended on, or that address is on its way. */
  step: 'offer' | 'opening' | 'paste' | 'sending';
  /** What is wrong with the address you pasted; empty when nothing is. */
  error: string;
}

export class TileView {
  readonly el: HTMLDivElement;
  private readonly head: HTMLDivElement;
  private readonly body: HTMLDivElement;
  private readonly signBar: SignInBar;
  private pane: PaneInfo;
  private live: LiveTerm | null = null;
  /** How the attach ended. The terminal keeps showing its last screen. */
  private detached: AttachEnd | null = null;
  private resuming = false;
  // What the header last showed: redrawing only on a change keeps
  // buttons alive between pointerdown and click, and double-clicks working.
  private headSig = '';
  private readonly host: TileHost;

  constructor(pane: PaneInfo, host: TileHost) {
    this.pane = pane;
    this.host = host;
    this.head = h('div', { class: 'tile-head' });
    this.body = h('div', { class: 'tile-body' });
    this.signBar = new SignInBar(
      (typed) => this.host.finishSignIn(this.pane.id, typed),
      () => this.host.dropSignIn(this.pane.id),
    );
    this.el = h('div', { class: 'tile', attrs: { tabindex: '-1' } }, this.head, this.body);
    this.el.addEventListener('pointerdown', () => this.host.select(this.pane.id));
    this.el.addEventListener('focusin', () => this.host.select(this.pane.id));
    this.head.addEventListener('dblclick', (e) => {
      if (e.target instanceof Element && e.target.closest('button')) return;
      this.host.openFocus(this.pane.id);
    });
    this.head.addEventListener('pointerdown', (e) => {
      if (e.button !== 0 || (e.target instanceof Element && e.target.closest('button'))) return;
      this.host.startDrag(this.pane.id, e);
    });
  }

  /** Draw the tile for this pane at this box. Its terminal attaches once the link is up. */
  update(pane: PaneInfo, box: TileBox, focused: boolean): void {
    this.pane = pane;
    const s = this.el.style;
    s.left = `${box.x}px`;
    s.top = `${box.y}px`;
    s.width = `${box.w}px`;
    s.height = `${box.h}px`;
    this.el.dataset['kind'] = pane.kind;
    this.el.dataset['lamp'] = pane.lamp;
    this.el.classList.toggle('is-focused', focused);
    this.el.classList.toggle('is-unseen', pane.unseen);
    if (!this.live && this.host.linked && this.host.cell) this.attach(this.host.cell);
    this.drawHead();
  }

  private attach(cellAt12: Cell): void {
    const termHost = h('div', { class: 'term' });
    this.body.replaceChildren(termHost);
    const id = this.pane.id;
    const source: TermSource = isLocalPane(id) ? { kind: 'local', restored: this.host.restoredLocal(id) } : { kind: 'pane', pane: id };
    this.live = new LiveTerm(source, termHost, cellAt12, {
      onInput: () => this.host.typed(this.pane.id),
      onEnd: (reason) => {
        if (isLocalPane(this.pane.id)) {
          this.host.closeLocal(this.pane.id, 'error' in reason ? reason.error : undefined);
          return;
        }
        this.detached = reason;
        this.drawHead();
      },
      onBadMessage: (e) => this.host.dropped('terminal message', e),
    });
  }

  private drawHead(): void {
    const p = this.pane;
    const meta = p.kind === 'shell' ? 'shell' : [p.harness, p.model].filter(Boolean).join(' · ');
    const summary = p.summary ? cleanLine(p.summary, 300) : '';
    const ended = paneEnded(p);
    const canResume = ended && p.kind === 'agent' && p.session !== undefined && this.host.linked;
    const local = isLocalPane(p.id);
    // A laptop terminal that ended is gone: there is nothing to attach to again.
    const canAttach = this.detached !== null && this.host.linked && !local;
    const note = this.detached ? detachedNote(this.detached) : null;
    const sync = this.host.syncFor(p);
    // Laptop terminals have no voice.
    const voice = local ? null : this.host.voiceFor(p.id);
    const signIn = local ? null : this.host.signInFor(p.id);
    const sig = [
      p.title, summary, p.lamp, p.unseen, meta, p.exit, p.cwd, p.task, this.host.view, this.host.zoomed === p.id,
      canResume, canAttach, this.resuming, note?.detail, this.host.remote,
      sync ? JSON.stringify([sync.badge, sync.pending, sync.conflicts.length, sync.message]) : '',
      voice ? JSON.stringify(voice) : '',
      signIn ? JSON.stringify(signIn) : '',
    ].join('\u0000');
    if (sig === this.headSig) return;
    this.headSig = sig;

    const pasting = signIn?.step === 'paste' || signIn?.step === 'sending';
    if (signIn && pasting) {
      this.signBar.show(signIn);
      if (!this.signBar.el.isConnected) this.head.after(this.signBar.el);
    } else {
      this.signBar.hide();
    }

    const actions: HTMLButtonElement[] = [];
    if (signIn && !pasting) {
      const b = action(
        signIn.step === 'opening' ? 'Opening…' : `Sign in to ${signIn.site}`,
        `Open the ${signIn.site} sign-in page in your browser. This tile then says what to do next.`,
        () => this.host.signIn(p.id),
        signIn.step === 'opening',
      );
      b.classList.replace('btn-ghost', 'btn-primary');
      actions.push(b);
    }
    if (voice?.asking) actions.push(action(askWords(p.id, voice.program), 'Start the call this program asks for, with your mic and speaker', () => this.host.allowCall(p.id)));
    if (canAttach) {
      actions.push(
        action('Attach again', 'Attach the terminal to the pane again', () => {
          this.reattach();
          this.host.refresh();
        }),
      );
    }
    if (canResume) {
      actions.push(action('Resume', 'Start the agent again from its session', () => void this.resume(), this.resuming));
    }
    if (ended) {
      actions.push(
        action('Close', 'Close this pane', () => (p.kind === 'shell' ? this.host.closeShell(p.id) : this.host.closePane(p.id))),
      );
    }

    const where = [tildify(p.cwd, this.host.home), meta, local || !this.host.remote ? 'on this laptop' : 'on the VPS'].filter(Boolean).join(' · ');
    const task = p.task;
    fill(this.head,
      p.kind === 'agent'
        ? h('span', { class: 'tile-lamp', title: lampWord(p) }, lampEl(p.lamp))
        : h('span', { class: 'shell-mark', text: '$', title: lampWord(p), attrs: { 'aria-hidden': 'true' } }),
      h('span', { class: 'tile-title', text: cleanLine(p.title, 200), title: where }),
      // Empty without a summary: it still takes the free space, so the buttons sit on the right.
      h('span', { class: 'tile-summary', text: summary, title: summary }),
      h('span', { class: 'sr-only', text: lampWord(p) }),
      note ? h('span', { class: 'tile-note', text: note.word, title: note.detail }) : null,
      voice?.note ? h('span', { class: 'tile-note', text: voice.note, title: voice.note }) : null,
      voice?.live ? callButton(voice, () => this.host.endCall(), () => this.host.hearCall(p.id)) : null,
      p.unseen ? h('span', { class: 'unseen-mark', title: 'Unseen' }) : null,
      sync ? syncBadge(sync) : null,
      task
        ? h('button', { class: 'tile-task', text: task, title: 'Open the task', attrs: { type: 'button' }, on: { click: () => this.host.openTask(task) } })
        : null,
      local ? h('span', { class: 'badge', text: 'laptop', title: LAPTOP_BADGE_TITLE }) : null,
      ...actions,
      moreButton('Tile actions', () => this.menu(ended), 'tile-btn more-btn'),
    );
  }

  /** The less common actions of the tile. */
  private menu(ended: boolean): MenuItem[] {
    const p = this.pane;
    const items: MenuItem[] = [];
    if (this.host.view === 'focus') {
      const zoomed = this.host.zoomed === p.id;
      items.push({ text: zoomed ? 'Show all panes' : 'Zoom', hint: '⌃Space z', click: () => this.host.toggleZoom(p.id) });
    } else {
      items.push({ text: 'Open in Focus', hint: '⌃Space x', click: () => this.host.openFocus(p.id) });
      items.push({ text: 'Hide tile', title: 'The pane keeps running', click: () => this.host.hide(p.id) });
      items.push(...this.host.moveItems(p.id));
    }
    if (!isLocalPane(p.id)) items.push({ text: p.task ? `Linked to ${p.task}…` : 'Link to task…', click: () => this.host.linkTask(p.id), disabled: !this.host.linked });
    if (!ended && p.kind === 'shell') items.push({ text: 'Close terminal', danger: true, click: () => this.host.closeShell(p.id) });
    if (!ended && p.kind === 'agent') items.push({ text: 'Stop agent…', danger: true, click: () => this.host.closePane(p.id) });
    return items;
  }

  /** Start the ended agent again, then attach a fresh terminal to it. */
  private async resume(): Promise<void> {
    if (this.resuming) return;
    this.resuming = true;
    this.drawHead();
    const ok = await this.host.resume(this.pane.id);
    this.resuming = false;
    if (ok) this.dropTerminal();
    this.host.refresh();
  }

  /** Attach again after the attach ended. The next update makes the new terminal. */
  reattach(): void {
    if (this.detached !== null) this.dropTerminal();
  }

  private dropTerminal(): void {
    this.detached = null;
    this.live?.dispose();
    this.live = null;
  }

  focusInput(): void {
    if (this.live) this.live.focus();
    else this.el.focus({ preventScroll: true });
  }

  /** Put the keyboard in the sign-in bar, ready for the address. */
  focusSignIn(): void {
    this.signBar.focus();
  }

  /** Send keys to the live terminal, if there is one. */
  send(data: string): void {
    this.live?.send(data);
  }

  dispose(): void {
    this.live?.dispose();
    this.live = null;
    this.el.remove();
  }
}

/** On top of a pane while you sign in: what to do, and the box for the address (SPEC 11.6). It keeps its box across redraws, so a paste is never cut. */
class SignInBar {
  readonly el: HTMLDivElement;
  private readonly hint = h('p', { class: 'tile-signin-hint', attrs: { role: 'status' } });
  private readonly input: HTMLInputElement;
  private readonly send: HTMLButtonElement;

  constructor(finish: (typed: string) => void, close: () => void) {
    this.input = h('input', {
      class: 'input tile-signin-input',
      attrs: { maxlength: 8192, spellcheck: 'false', autocomplete: 'off', placeholder: 'http://localhost…', 'aria-label': 'The address of the last page' },
      on: {
        keydown: (e) => {
          if (e.key === 'Enter') this.send.click();
        },
      },
    });
    this.send = h('button', { class: 'btn btn-small btn-primary', attrs: { type: 'button' }, on: { click: () => finish(this.input.value) } });
    this.el = h('div', { class: 'tile-signin' },
      this.hint,
      this.input,
      this.send,
      h('button', { class: 'tile-btn', text: '×', title: 'Close this hint. You can still paste the address into the terminal.', attrs: { type: 'button', 'aria-label': 'Close this hint' }, on: { click: close } }),
    );
  }

  show(s: TileSignIn): void {
    const sending = s.step === 'sending';
    this.hint.textContent = s.error || `Sign in to ${s.site} in your browser. The last page will not load, and that is fine: copy its address and paste it here.`;
    this.hint.classList.toggle('is-error', s.error !== '');
    this.input.disabled = sending;
    this.send.disabled = sending;
    this.send.textContent = sending ? 'Sending…' : 'Finish sign-in';
  }

  /** The address holds a one-time code: it goes with the bar. */
  hide(): void {
    this.input.value = '';
    this.el.remove();
  }

  focus(): void {
    this.input.focus({ preventScroll: true });
  }
}

/** What a laptop terminal's badge says when you point at it (SPEC 8.3). */
const LAPTOP_BADGE_TITLE =
  'A shell on this laptop, run by the app. Quitting the app ends it; at the next start the tile opens a new shell in the same folder. Close the tile to remove it.';

/** A text button for the state of the pane, in the header. */
function action(text: string, title: string, click: () => void, disabled = false): HTMLButtonElement {
  return h('button', { class: 'btn btn-small btn-ghost tile-act', text, title, attrs: { type: 'button', disabled }, on: { click } });
}

/** A running call: the red dot, which ends it, and its state word, which plays a held-back reply on a click. */
function callButton(voice: TileVoice, end: () => void, hear: () => void): HTMLSpanElement {
  return h(
    'span',
    { class: 'tile-call' },
    h('button', {
      class: 'tile-btn rec-dot-btn',
      title: END_CALL_TITLE,
      attrs: { type: 'button', 'aria-label': 'End the call; the mic is live' },
      on: { click: end },
    }, h('span', { class: 'rec-dot', attrs: { 'aria-hidden': 'true' } })),
    voice.blocked
      ? h('button', { class: 'tile-voice tile-voice-btn', text: voice.word, title: 'Click to hear the reply', attrs: { type: 'button' }, on: { click: hear } })
      : h('span', { class: 'tile-voice', text: voice.word, title: voice.caption || voice.word }),
  );
}

/** The header word for an attach that ended, and the whole story for its tooltip. */
function detachedNote(end: AttachEnd): { word: string; detail: string } {
  if ('error' in end) return { word: 'Not attached', detail: `The terminal could not attach: ${cleanLine(end.error, 200)}` };
  return {
    word: 'Detached',
    detail: end.code === null ? 'The terminal attach closed.' : `The terminal attach closed with code ${end.code}.`,
  };
}
