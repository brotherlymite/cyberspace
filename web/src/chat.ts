// The manager chat in the dock (SPEC 16): the dock and voice conversation,
// the cards of actions that wait for your approval (Approve, Reject, a
// countdown to the expiry, the outcome after), the manager's phase, and the
// box you type in. Everything the manager says is untrusted text.

import { deckCall, errorText } from './bridge.ts';
import { byId, fill, h, type Child } from './dom.ts';
import {
  PENDING_WORDS,
  chatEntries,
  countdown,
  messageProblem,
  prettyArgs,
  shownState,
  type ChatEntry,
  voiceLine,
} from './managerdata.ts';
import type { Store } from './store.ts';
import { cleanBlock, cleanLine, clock } from './text.ts';
import type { Channel, ManagerMessage, PendingAction, PendingId, PendingState, Role, VoiceCaption } from './types.ts';
import { parseNull, parsePendingAction } from './wire.ts';
import { VOICE_MISSING } from './rtc.ts';
import type { VoiceState } from './voice.ts';

const ROLE_WORDS: Record<Role, string> = { you: 'You', manager: 'Manager', tool: 'Tool', deck: 'Deck' };
const CHANNEL_WORDS: Record<Channel, string> = { dock: 'dock', telegram: 'Telegram', voice: 'voice' };
/** The longest message text shown; deckd caps them too. */
const MAX_TEXT = 16_384;
/** A list scrolled to within this many pixels of its end follows new messages. */
const STICK_PX = 24;

/** The mic button's tooltip in each state of a call. */
const MIC_TITLES: Record<VoiceState, string> = {
  off: 'Talk to the manager (⌃Space v)',
  starting: 'Connecting… Press to cancel',
  talking: 'Stop talking (⌃Space v)',
  answering: 'Talk again (⌃Space v) · Esc ends the call',
  speaking: 'Stop the reply (⌃Space v) · Esc ends the call',
  ready: 'Talk again (⌃Space v) · Esc ends the call',
};

export interface ChatHost {
  readonly store: Store;
  readonly linked: boolean;
  /** Why the conversation did not load, or null. */
  readonly loadError: string | null;
  /** A pending action changed here: redraw what counts them. */
  changed(): void;
  openManagerSettings(): void;
  /** One press of the mic button: talk, or stop talking. */
  press(): void;
  /** End the voice call now. */
  endCall(): void;
  readonly voiceSupported: boolean;
}

/** The state line of a waiting card, which the countdown updates. */
interface Ticking {
  action: PendingAction;
  el: HTMLElement;
}

export class Chat {
  private readonly host: ChatHost;
  private readonly list = byId('chat');
  private readonly note = byId('chat-note');
  private readonly input = byId('composer-input', HTMLTextAreaElement);
  private readonly sendBtn = byId('composer-send', HTMLButtonElement);
  private readonly mic = byId('mic', HTMLButtonElement);
  private readonly voiceBar = byId('voice-bar');
  private readonly voiceState = byId('voice-state');
  private readonly voiceWord = byId('voice-word');
  private readonly voiceHint = byId('voice-hint');
  private readonly captionEl = byId('voice-caption');
  private readonly captionWho = byId('voice-caption-who');
  private readonly captionText = byId('voice-caption-text');
  /** Cards whose arguments you opened. */
  private readonly openArgs = new Set<PendingId>();
  /** Approve or Reject calls on their way. */
  private readonly busy = new Map<PendingId, 'approve' | 'reject'>();
  /** Why an Approve or Reject failed. */
  private readonly errors = new Map<PendingId, string>();
  private ticking: Ticking[] = [];
  private ticker: number | undefined;
  private sendError = '';
  private voiceProblem: string | null = null;
  /** Why voice cannot work before you press, such as a missing ChatGPT sign-in. */
  private voiceBlocked: string | null = null;
  private voice: VoiceState = 'off';
  /** The latest caption of each side of the call. */
  private captions: { you: VoiceCaption | null; manager: VoiceCaption | null } = { you: null, manager: null };
  /** Grows on every change made here, beside the data's own version. */
  private local = 0;
  private sig = '';

  constructor(host: ChatHost) {
    this.host = host;
    byId('composer').addEventListener('submit', (e) => {
      e.preventDefault();
      void this.send();
    });
    this.input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
        e.preventDefault();
        void this.send();
      }
    });
    this.input.addEventListener('input', () => this.fit());
    byId('chat-settings').addEventListener('click', () => this.host.openManagerSettings());
    this.bindMic();
  }

  /** Put the keyboard in the box, with the newest messages in view: the dock just opened. */
  focus(): void {
    this.list.scrollTop = this.list.scrollHeight;
    this.input.focus();
  }

  /** Scroll to the first card that waits for you. */
  showWaiting(): void {
    const card = this.list.querySelector('.pcard[data-state="waiting"]');
    if (card instanceof HTMLElement) {
      card.scrollIntoView({ block: 'nearest' });
      const approve = card.querySelector('.pcard-approve');
      if (approve instanceof HTMLButtonElement) approve.focus();
    }
  }

  setVoice(state: VoiceState): void {
    // A new turn of yours starts with empty captions.
    if (state === 'talking' && this.voice !== 'talking') this.captions = { you: null, manager: null };
    this.voice = state;
    if (state === 'starting') this.voiceProblem = null;
    this.local += 1;
    this.render();
  }

  setVoiceProblem(text: string | null): void {
    this.voiceProblem = text;
    this.local += 1;
    this.render();
  }

  /** Why voice cannot work yet (shown on the mic), or null when it can. */
  setVoiceBlocked(text: string | null): void {
    if (text === this.voiceBlocked) return;
    this.voiceBlocked = text;
    this.local += 1;
    this.render();
  }

  /** A live caption from the call; null clears both sides. Only the caption line is drawn again. */
  setCaption(c: VoiceCaption | null): void {
    if (c === null) this.captions = { you: null, manager: null };
    else if (c.role === 'you') this.captions.you = c;
    else if (c.role === 'manager') this.captions.manager = c;
    this.drawCaption();
  }

  render(): void {
    const data = this.host.store.manager;
    const linked = this.host.linked;
    const sig = `${data.version}|${this.local}|${linked}|${this.host.loadError ?? ''}`;
    if (sig === this.sig) return;
    this.sig = sig;
    this.drawNote();
    this.drawMic(linked);
    this.drawCaption();
    this.input.disabled = !linked;
    this.sendBtn.disabled = !linked;
    this.drawList();
  }

  private drawNote(): void {
    const text = this.voiceProblem ?? this.sendError;
    this.note.textContent = text;
    this.note.hidden = text === '';
    this.note.dataset['level'] = text ? 'error' : 'info';
  }

  /** The mic glyph follows the call; a problem shows on it and its reason on hover. */
  private drawMic(linked: boolean): void {
    const mic = this.mic;
    const state = this.voice;
    mic.disabled = !linked;
    mic.dataset['voice'] = state;
    mic.setAttribute('aria-pressed', String(state === 'talking'));
    mic.setAttribute('aria-label', state === 'off' ? 'Talk to the manager' : state === 'talking' ? 'Stop talking' : 'Talk again');
    const problem = !this.host.voiceSupported ? VOICE_MISSING : state === 'off' ? (this.voiceProblem ?? this.voiceBlocked) : null;
    mic.toggleAttribute('data-error', problem !== null);
    mic.title = problem ?? MIC_TITLES[state];
  }

  /** The call's state line (what happens now, what the mic does) and the words of the call under the mic. */
  private drawCaption(): void {
    const state = this.voice;
    const off = state === 'off';
    // During a call the state takes the text box's place; typing comes back when the call ends.
    this.voiceBar.hidden = off;
    this.input.hidden = !off;
    this.sendBtn.hidden = !off;
    this.captionEl.hidden = off;
    if (off) return;
    const line = voiceLine(state, this.host.store.manager.status.get('voice'));
    this.voiceState.dataset['tone'] = line.tone;
    this.voiceWord.textContent = line.word;
    this.voiceHint.textContent = line.hint;
    const c = state === 'talking' || state === 'answering' ? this.captions.you : state === 'speaking' ? this.captions.manager : null;
    const words = c ? cleanLine(c.text, 300) : '';
    this.captionEl.hidden = words === '';
    this.captionWho.textContent = c ? ROLE_WORDS[c.role] : '';
    this.captionText.textContent = words;
  }

  private drawList(): void {
    const data = this.host.store.manager;
    const stick = this.list.scrollHeight - this.list.scrollTop - this.list.clientHeight < STICK_PX;
    const top = this.list.scrollTop;
    const now = Math.floor(Date.now() / 1000);
    this.ticking = [];
    const entries = chatEntries(data.messages, data.pending);
    if (entries.length === 0) {
      fill(this.list, this.empty());
    } else {
      fill(this.list, entries.map((e) => this.row(e, now)));
    }
    this.list.scrollTop = stick ? this.list.scrollHeight : top;
    this.tick();
  }

  private empty(): HTMLElement {
    const error = this.host.loadError;
    const text = !this.host.linked
      ? 'Shows once the app reaches deckd.'
      : error
        ? error
        : !this.host.store.manager.loaded
          ? 'Reading the conversation from deckd…'
          : 'Ask about panes, tasks or the host.';
    return h('li', { class: 'chat-empty', data: { level: error && this.host.linked ? 'error' : 'info' }, text });
  }

  private row(e: ChatEntry, now: number): HTMLElement {
    if (e.kind === 'action') {
      return h('li', { class: 'msg msg-loose' }, this.card(e.action, now, `From ${CHANNEL_WORDS[e.action.channel]}`));
    }
    const m = e.message;
    // A tool call that needs you (from any channel, voice too) shows as its card, with Approve and Reject.
    if (m.role === 'tool' && m.pending) {
      return h(
        'li',
        { class: 'msg msg-loose', data: { role: m.role, channel: m.channel } },
        e.action ? this.card(e.action, now, `From ${CHANNEL_WORDS[m.channel]}`) : h('p', { class: 'msg-gone', text: 'This action is no longer waiting.' }),
      );
    }
    if (m.role === 'tool') {
      return h(
        'li',
        { class: 'msg msg-tool', data: { role: m.role, channel: m.channel } },
        h('time', { class: 'msg-time', text: clock(new Date(m.at * 1000)), attrs: { datetime: new Date(m.at * 1000).toISOString() } }),
        m.channel === 'voice' ? voiceMark() : null,
        h('span', { class: 'msg-tool-name', text: cleanLine(m.tool ?? 'tool', 60) }),
        h('span', { class: 'msg-tool-text', text: cleanLine(m.text, 400) }),
      );
    }
    return h(
      'li',
      { class: 'msg', data: { role: m.role, channel: m.channel } },
      this.head(m),
      h('div', { class: 'msg-text', text: cleanBlock(m.text, MAX_TEXT) }),
      m.pending
        ? e.action
          ? this.card(e.action, now, null)
          : h('p', { class: 'msg-gone', text: 'This action is no longer waiting.' })
        : null,
    );
  }

  private head(m: ManagerMessage): HTMLElement {
    const at = new Date(m.at * 1000);
    return h(
      'div',
      { class: 'msg-head' },
      h('span', { class: 'micro msg-who', text: ROLE_WORDS[m.role] }),
      m.channel === 'voice' ? voiceMark() : null,
      h('time', { class: 'msg-time', text: clock(at), attrs: { datetime: at.toISOString() } }),
    );
  }

  private card(p: PendingAction, now: number, from: string | null): HTMLElement {
    const state = shownState(p, now);
    const busy = this.busy.get(p.id);
    const error = this.errors.get(p.id);
    const args = h(
      'details',
      { class: 'pcard-args' },
      h('summary', { class: 'micro', text: 'Details' }),
      h('pre', { text: `${cleanLine(p.tool, 60)}\n${cleanBlock(prettyArgs(p.args), 4000)}` }),
    );
    args.open = this.openArgs.has(p.id);
    args.addEventListener('toggle', () => {
      if (args.open) this.openArgs.add(p.id);
      else this.openArgs.delete(p.id);
    });
    const stateEl = h('span', { class: 'pcard-state', text: stateWords(p, state, now) });
    if (state === 'waiting') this.ticking.push({ action: p, el: stateEl });
    const waiting = state === 'waiting';
    return h(
      'div',
      { class: 'pcard chamfer', data: { state } },
      h(
        'div',
        { class: 'pcard-head' },
        h('span', { class: 'pcard-mark', data: { state }, attrs: { 'aria-hidden': 'true' } }),
        h('span', { class: 'pcard-summary', text: cleanLine(p.summary, 200) }),
        waiting
          ? h(
              'span',
              { class: 'pcard-buttons' },
              h('button', {
                class: 'btn btn-small btn-ghost pcard-reject',
                text: busy === 'reject' ? 'Rejecting…' : 'Reject',
                title: 'Do not run this action',
                attrs: { type: 'button', disabled: busy !== undefined || !this.host.linked },
                on: { click: () => void this.decide(p.id, 'reject') },
              }),
              h('button', {
                class: 'btn btn-small btn-primary pcard-approve',
                text: busy === 'approve' ? 'Running…' : 'Approve',
                title: 'Run exactly this action, with these arguments',
                attrs: { type: 'button', disabled: busy !== undefined || !this.host.linked },
                on: { click: () => void this.decide(p.id, 'approve') },
              }),
            )
          : null,
      ),
      h('div', { class: 'pcard-foot' }, stateEl, from ? h('span', { class: 'micro pcard-from', text: from }) : null, args),
      p.outcome && !waiting ? h('p', { class: 'pcard-outcome', data: { state }, text: cleanBlock(p.outcome, 2000) }) : null,
      error ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: error }) : null,
    );
  }

  /** Update the countdowns once a second while a card waits; redraw when one runs out. */
  private tick(): void {
    window.clearTimeout(this.ticker);
    if (this.ticking.length === 0) return;
    const now = Math.floor(Date.now() / 1000);
    let expired = false;
    for (const t of this.ticking) {
      const state = shownState(t.action, now);
      if (state !== 'waiting') expired = true;
      t.el.textContent = stateWords(t.action, state, now);
    }
    if (expired) {
      this.local += 1;
      this.host.changed();
      return;
    }
    this.ticker = window.setTimeout(() => this.tick(), 1000 - (Date.now() % 1000) + 5);
  }

  private async decide(id: PendingId, how: 'approve' | 'reject'): Promise<void> {
    if (this.busy.has(id)) return;
    this.busy.set(id, how);
    this.errors.delete(id);
    this.local += 1;
    this.render();
    try {
      const raw = await deckCall({ cmd: how === 'approve' ? 'pending_approve' : 'pending_reject', args: { id } });
      this.host.store.manager.upsertPending(parsePendingAction(raw));
    } catch (e) {
      this.errors.set(id, `Could not ${how}: ${cleanLine(errorText(e), 400)}`);
    } finally {
      this.busy.delete(id);
      this.local += 1;
      this.host.changed();
    }
  }

  private async send(): Promise<void> {
    if (!this.host.linked) return;
    const text = this.input.value;
    const problem = messageProblem(text);
    if (problem) {
      this.sendError = text.trim() === '' ? '' : problem;
      this.local += 1;
      this.render();
      return;
    }
    // Your message comes back as an event before the turn runs; the answer comes once the turn ends.
    this.input.value = '';
    this.fit();
    this.sendError = '';
    this.local += 1;
    this.render();
    try {
      parseNull(await deckCall({ cmd: 'manager_send', args: { text } }), 'manager send');
    } catch (e) {
      if (this.input.value === '') {
        this.input.value = text;
        this.fit();
      }
      this.sendError = `Could not send: ${cleanLine(errorText(e), 400)}`;
      this.local += 1;
      this.render();
    }
  }

  /** Grow the box with its text, up to five lines. */
  private fit(): void {
    this.input.style.height = 'auto';
    this.input.style.height = `${Math.min(this.input.scrollHeight + 2, 110)}px`;
  }

  /** A click (or Space and Enter on the focused button) is one press: talk, or stop talking. */
  private bindMic(): void {
    this.mic.addEventListener('click', () => {
      if (!this.host.voiceSupported) {
        this.setVoiceProblem(VOICE_MISSING);
        return;
      }
      this.host.press();
    });
    byId('voice-end').addEventListener('click', () => this.host.endCall());
  }
}

function stateWords(p: PendingAction, state: PendingState, now: number): string {
  return state === 'waiting' ? `${PENDING_WORDS.waiting} · ${countdown(p.expires - now)} left` : PENDING_WORDS[state];
}

/** A small core mark: the line was spoken. */
function voiceMark(): Child {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('class', 'voice-mark');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('role', 'img');
  svg.setAttribute('aria-label', 'spoken');
  const hex = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  hex.setAttribute('d', 'M8 1.5 13.6 4.75v6.5L8 14.5 2.4 11.25v-6.5Z');
  const bars = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  bars.setAttribute('d', 'M5.6 7v2M8 5.5v5M10.4 7v2');
  svg.append(hex, bars);
  return svg;
}
