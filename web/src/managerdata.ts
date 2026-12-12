// The manager's conversation and pending actions as the window keeps them
// (SPEC 16), and the pure helpers the dock draws from.

import { cleanLine } from './text.ts';
import type { Channel, LoginProvider, LoginState, ManagerMessage, ManagerPhase, ManagerSettings, ManagerStatus, PendingAction, PendingId, PendingState } from './types.ts';
import type { VoiceState } from './voice.ts';

/** How a voice call's state line looks: its dot and its word. */
export type VoiceTone = 'connect' | 'listen' | 'think' | 'speak' | 'wait';

/** What the dock says about a voice call: what happens now, and what a press of the mic does. */
export interface VoiceLine {
  tone: VoiceTone;
  word: string;
  hint: string;
}

/**
 * The state line of a live call. `deck` is deckd's voice status: while it
 * runs a request for the call (a tool), that shows instead of the model's
 * own pause, so you see that work goes on.
 */
export function voiceLine(state: Exclude<VoiceState, 'off'>, deck: ManagerStatus | undefined): VoiceLine {
  const working = deck?.phase === 'working' || deck?.phase === 'thinking';
  const tool = deck?.detail ? cleanLine(deck.detail, 40).replaceAll('_', ' ') : '';
  switch (state) {
    case 'starting':
      return { tone: 'connect', word: 'Connecting…', hint: '' };
    case 'talking':
      return { tone: 'listen', word: 'Listening', hint: 'Press the mic when you are done' };
    case 'answering':
    case 'ready':
      if (working) return { tone: 'think', word: tool ? `Working: ${tool}` : 'Working…', hint: '' };
      return state === 'answering'
        ? { tone: 'think', word: 'Thinking…', hint: '' }
        : { tone: 'wait', word: 'Press the mic to talk', hint: '' };
    case 'speaking':
      return { tone: 'speak', word: 'Speaking', hint: 'Press the mic to stop it' };
    default: {
      const _exhaustive: never = state;
      return _exhaustive;
    }
  }
}

/** The channels the dock shows: what you type there, and voice. Telegram has its own chat. */
const IN_DOCK: Record<Channel, boolean> = { dock: true, voice: true, telegram: false };
/** deckd keeps 200 messages per channel; the dock shows two channels. */
const MAX_MESSAGES = 400;
/** Pending actions the window remembers; finished ones go first. */
const MAX_PENDING = 200;

/** The states of the core icon (SPEC 23). */
export type CoreState = 'idle' | 'listening' | 'working' | 'speaking' | 'error';

export const PENDING_WORDS: Record<PendingState, string> = {
  waiting: 'Waiting for you',
  approved: 'Approved, running',
  rejected: 'Rejected',
  expired: 'Expired',
  failed: 'Failed',
  done: 'Done',
};

/** How far along each state is; an action never goes back. */
const PENDING_STEP: Record<PendingState, number> = { waiting: 0, approved: 1, rejected: 2, expired: 2, failed: 2, done: 2 };

const CHANNEL_RANK: Record<Channel, number> = { dock: 0, voice: 1, telegram: 2 };

/** Oldest first; the same second keeps each channel's own order. */
function byTime(a: ManagerMessage, b: ManagerMessage): number {
  return a.at - b.at || CHANNEL_RANK[a.channel] - CHANNEL_RANK[b.channel] || a.id - b.id;
}

export class ManagerData {
  /** Messages of the dock and voice channels, oldest first. */
  private msgs: ManagerMessage[] = [];
  readonly pending = new Map<PendingId, PendingAction>();
  readonly status = new Map<Channel, ManagerStatus>();
  /** True once the history has loaded from this deckd. */
  loaded = false;
  /** Grows on every change, so a view redraws only when something changed. */
  version = 0;

  get messages(): readonly ManagerMessage[] {
    return this.msgs;
  }

  /**
   * The history after a (re)load. Waiting actions come only from deckd's
   * list; finished ones the window saw stay, so their cards keep their outcome.
   */
  setHistory(messages: readonly ManagerMessage[], waiting: readonly PendingAction[]): void {
    this.msgs = messages.filter((m) => IN_DOCK[m.channel]).sort(byTime).slice(-MAX_MESSAGES);
    for (const [id, p] of this.pending) if (p.state === 'waiting') this.pending.delete(id);
    for (const p of waiting) this.pending.set(p.id, p);
    this.status.clear();
    this.loaded = true;
    this.version += 1;
  }

  /** Forget everything: deckd is a new one, or the link is gone. */
  clear(): void {
    this.msgs = [];
    this.pending.clear();
    this.status.clear();
    this.loaded = false;
    this.version += 1;
  }

  /** Add or replace one message. Returns false for a channel the dock does not show. */
  addMessage(m: ManagerMessage): boolean {
    if (!IN_DOCK[m.channel]) return false;
    const i = this.msgs.findIndex((x) => x.channel === m.channel && x.id === m.id);
    if (i >= 0) {
      this.msgs[i] = m;
    } else {
      // Messages come in order, so this is nearly always the end.
      let at = this.msgs.length;
      while (at > 0) {
        const prev = this.msgs[at - 1];
        if (!prev || byTime(prev, m) <= 0) break;
        at -= 1;
      }
      this.msgs.splice(at, 0, m);
      if (this.msgs.length > MAX_MESSAGES) this.msgs.splice(0, this.msgs.length - MAX_MESSAGES);
    }
    this.version += 1;
    return true;
  }

  /**
   * Add or replace one pending action. Returns the one it had before. An
   * action only moves forward (waiting, approved, then an end state), so a
   * late copy from before, like an event behind a command's answer, is dropped.
   */
  upsertPending(p: PendingAction): PendingAction | null {
    const old = this.pending.get(p.id) ?? null;
    if (old && PENDING_STEP[p.state] < PENDING_STEP[old.state]) return old;
    this.pending.set(p.id, p);
    if (this.pending.size > MAX_PENDING) this.prune();
    this.version += 1;
    return old;
  }

  setStatus(s: ManagerStatus): void {
    this.status.set(s.channel, s);
    this.version += 1;
  }

  /** Drop the oldest finished actions no shown message points at. */
  private prune(): void {
    const shown = new Set(this.msgs.flatMap((m) => (m.pending ? [m.pending] : [])));
    const old = [...this.pending.values()]
      .filter((p) => p.state !== 'waiting' && !shown.has(p.id))
      .sort((a, b) => a.created - b.created);
    for (const p of old) {
      if (this.pending.size <= MAX_PENDING) break;
      this.pending.delete(p.id);
    }
  }
}

/** One row of the dock's chat. */
export type ChatEntry =
  | { kind: 'message'; message: ManagerMessage; action: PendingAction | null }
  /** An action no shown message asks for: it came from Telegram, or its message is gone from the history. */
  | { kind: 'action'; action: PendingAction };

/** The chat rows, oldest first: the messages, and the actions no message holds, at the time they were made. */
export function chatEntries(messages: readonly ManagerMessage[], pending: ReadonlyMap<PendingId, PendingAction>): ChatEntry[] {
  const held = new Set<PendingId>();
  const rows: { at: number; entry: ChatEntry }[] = messages.map((m) => {
    if (m.pending) held.add(m.pending);
    return { at: m.at, entry: { kind: 'message', message: m, action: m.pending ? (pending.get(m.pending) ?? null) : null } };
  });
  const loose = [...pending.values()].filter((p) => !held.has(p.id)).map((p) => ({ at: p.created, entry: { kind: 'action', action: p } satisfies ChatEntry }));
  if (loose.length === 0) return rows.map((r) => r.entry);
  // A stable sort keeps the messages' own order within one second.
  return [...rows, ...loose].sort((a, b) => a.at - b.at).map((r) => r.entry);
}

/** The state to show: a waiting action past its expiry is shown expired before deckd says so. */
export function shownState(p: PendingAction, now: number): PendingState {
  return p.state === 'waiting' && p.expires <= now ? 'expired' : p.state;
}

/** Actions you can still approve. */
export function waitingCount(pending: Iterable<PendingAction>, now: number): number {
  let n = 0;
  for (const p of pending) if (shownState(p, now) === 'waiting') n += 1;
  return n;
}

/** "4:05" for the seconds left; "0:00" once the time is up. */
export function countdown(secondsLeft: number): string {
  const s = Math.max(0, Math.floor(secondsLeft));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

/** The arguments as indented JSON; text that is not JSON stays as it is. */
export function prettyArgs(args: string): string {
  try {
    return JSON.stringify(JSON.parse(args), null, 2);
  } catch {
    return args;
  }
}

/**
 * The phase the core icon shows: a live voice call first, then the dock's
 * turn, then a Telegram turn. Idle when nothing runs.
 */
export function shownPhase(status: ReadonlyMap<Channel, ManagerStatus>): ManagerStatus {
  for (const c of ['voice', 'dock', 'telegram'] as const) {
    const s = status.get(c);
    if (s && s.phase !== 'idle') return s;
  }
  return { phase: 'idle', channel: 'dock' };
}

export function coreState(phase: ManagerPhase): CoreState {
  switch (phase) {
    case 'idle':
      return 'idle';
    case 'thinking':
    case 'working':
    case 'connecting':
      return 'working';
    case 'listening':
      return 'listening';
    case 'speaking':
      return 'speaking';
    case 'error':
      return 'error';
    default: {
      const _exhaustive: never = phase;
      return _exhaustive;
    }
  }
}

/** The longest message deckd takes (deck-proto's MAX_MANAGER_TEXT), in UTF-8 bytes. */
export const MAX_MANAGER_TEXT = 8 * 1024;

/** Why a message cannot be sent, or null when it can. */
export function messageProblem(text: string): string | null {
  if (text.trim() === '') return 'Type a message first.';
  const bytes = new TextEncoder().encode(text).length;
  if (bytes > MAX_MANAGER_TEXT) return `The message is too long: ${bytes} bytes, at most ${MAX_MANAGER_TEXT}.`;
  return null;
}

// deck-proto's rule for the model and the voice: no leading -, so it never reads as an option.
const MODEL_NAME = /^(?!-)[A-Za-z0-9._:/-]{1,80}$/;
const HHMM = /^([01][0-9]|2[0-3]):[0-5][0-9]$/;

/** Why deckd would refuse these settings (deck-proto's `ManagerSettings::validate`), or null. */
export function settingsProblem(s: ManagerSettings): string | null {
  for (const [what, v] of [
    ['model', s.model],
    ['voice', s.voice],
  ] as const) {
    if (v !== undefined && !MODEL_NAME.test(v)) return `The ${what} must be 1 to 80 letters, digits or . _ - : /, and not start with -.`;
  }
  if ((s.quiet_from === undefined) !== (s.quiet_to === undefined)) return 'Quiet hours need a start and an end.';
  for (const t of [s.quiet_from, s.quiet_to]) {
    if (t !== undefined && !HHMM.test(t)) return `Quiet hours want HH:MM, not "${t}".`;
  }
  if (s.time_zone !== undefined) {
    try {
      new Intl.DateTimeFormat('en', { timeZone: s.time_zone });
    } catch {
      return `"${s.time_zone}" is not a time zone this window knows, like Europe/Berlin.`;
    }
  }
  return null;
}

/** deck-proto's MAX_SECRET, in UTF-8 bytes. */
const MAX_SECRET = 4 * 1024;
/** deck-proto's env name rule: capitals, digits and _, not starting with a digit or DECK_. */
const ENV_NAME = /^[A-Z_][A-Z0-9_]{0,63}$/;

/**
 * Why deckd would refuse a secret (deck-proto's `check_secret`), or null.
 * A secret is a literal, `env:NAME` or `!program args`. The text never names the value.
 */
export function secretProblem(value: string): string | null {
  const bytes = new TextEncoder().encode(value).length;
  // C0 and C1 controls and DEL, as Rust's char::is_control.
  if (bytes === 0 || bytes > MAX_SECRET || /[\u0000-\u001f\u007f-\u009f]/.test(value)) {
    return 'A secret must be 1 to 4096 characters with no control characters.';
  }
  if (value.startsWith('env:')) {
    const name = value.slice(4);
    if (!ENV_NAME.test(name) || name.startsWith('DECK_')) return 'After env: comes the name of a variable in capitals, like env:TELEGRAM_BOT_TOKEN (not DECK_…).';
  }
  return null;
}

// ---- signing the manager in (deckd's own ChatGPT sign-in) ----

/** The manager's one sign-in. */
export const CHATGPT = 'chatgpt';
/** The same sign-in, started with the browser link instead of a device code. */
export const CHATGPT_BROWSER = 'chatgpt-browser';

/** A sign-in still waits on deckd or on you. */
export function loginRunning(login: LoginState | null): boolean {
  return login !== null && login.phase !== 'done' && login.phase !== 'failed';
}

/** The device code in the instructions ("Enter code: ABCD-1234"), shown large; null when there is none. */
export function loginCode(instructions: string): string | null {
  return /\bcode:?\s+([A-Z0-9]{4,}(?:-[A-Z0-9]+)*)(?![\w-])/.exec(instructions)?.[1] ?? null;
}

/** The longest answer to a sign-in prompt deckd takes, in UTF-8 bytes. */
const MAX_LOGIN_INPUT = 4 * 1024;

/** Why deckd would refuse an answer to the sign-in's prompt, or null. The text never repeats the value. */
export function loginInputProblem(value: string): string | null {
  const text = value.trim();
  const bytes = new TextEncoder().encode(text).length;
  if (bytes === 0) return 'Paste the address first.';
  if (bytes > MAX_LOGIN_INPUT || /[\u0000-\u001f\u007f-\u009f]/.test(text)) return 'The answer must be one line of at most 4096 bytes.';
  return null;
}

/** The longest link the app core opens. */
const MAX_URL = 8 * 1024;
// The app core's rule (check::https_url): https, a ChatGPT sign-in host exactly, then printable ASCII.
const HTTPS_URL = /^https:\/\/(?:auth\.openai\.com|chatgpt\.com)(?:[/?#][\x21-\x7e]*)?$/;

/** A link the app core's `open_url` opens in your browser. */
export function isHttpsUrl(url: string): boolean {
  return url.length <= MAX_URL && HTTPS_URL.test(url);
}

/** A reply this loud (0 to 1, as the voice call measures it) is sound, not line noise. */
const SOUND_LEVEL = 0.06;
/** The manager still speaks this long after its last sound: the gaps between words. */
const SOUND_HOLD_MS = 450;
/** After you stop, the call shows that the manager answers for at most this long before any sound. */
const ANSWER_WAIT_MS = 20_000;

/** What a voice call does while your microphone is muted. */
export type ReplyPhase = 'answering' | 'speaking' | 'ready';

/**
 * Follows the reply of a voice call after you press to stop talking (SPEC
 * 16.4): whether the manager still works on it, speaks, or is done, and how
 * long the first sound took. Sound is known from the loudness of the reply
 * and from the `type`s of the call's `oai-events` data channel.
 */
export class ReplyClock {
  private stoppedAt: number | null = null;
  private playing = false;
  private soundUntil = 0;
  /** You silenced the reply: its sound no longer counts until you talk again. */
  private hushed = false;

  /** You stopped talking: a reply is awaited from `now`. */
  stop(now: number): void {
    this.stoppedAt = now;
  }

  /** You talk again: no reply is awaited. */
  talk(): void {
    this.stoppedAt = null;
    this.hushed = false;
  }

  /** You silenced the manager while it spoke: the call waits for your next press. */
  hush(): void {
    this.hushed = true;
    this.playing = false;
    this.soundUntil = 0;
    this.stoppedAt = null;
  }

  /** A data channel event. Returns the milliseconds from your stop to the reply's first sound when this is it, else null. */
  event(type: string, now: number): number | null {
    if (this.hushed) return null;
    switch (type) {
      case 'output_audio_buffer.started':
        this.playing = true;
        return this.sound(now);
      case 'output_audio_buffer.stopped':
      case 'output_audio_buffer.cleared':
        this.playing = false;
        return null;
      default:
        return null;
    }
  }

  /** The reply's loudness in one frame. Returns the milliseconds from your stop to the reply's first sound when this is it, else null. */
  level(value: number, now: number): number | null {
    if (this.hushed || value < SOUND_LEVEL) return null;
    this.soundUntil = now + SOUND_HOLD_MS;
    return this.sound(now);
  }

  phase(now: number): ReplyPhase {
    if (this.playing || now < this.soundUntil) return 'speaking';
    if (this.stoppedAt !== null && now - this.stoppedAt < ANSWER_WAIT_MS) return 'answering';
    return 'ready';
  }

  private sound(now: number): number | null {
    if (this.stoppedAt === null) return null;
    const ms = now - this.stoppedAt;
    this.stoppedAt = null;
    return ms;
  }
}

/** The activity line for one measured reply: from your stop to its first sound. */
export function replyNote(ms: number): string {
  return `Voice: the reply started ${(Math.max(0, ms) / 1000).toFixed(2)} s after you stopped.`;
}

/** Live voice signals with the manager's ChatGPT sign-in, as deckd checks before a call. */
export function voiceSignedIn(providers: readonly LoginProvider[]): boolean {
  return providers.some((p) => p.authenticated && p.id === CHATGPT);
}
