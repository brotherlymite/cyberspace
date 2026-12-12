// The pure part of a call with a pane's program (SPEC 13.8): when an ask
// (`/live` in the pane) starts the call at once and when it waits for your
// click (always in a shell pane), what one call at a time means for the call that runs, which
// updates from deckd belong to the call, when the mic may send, which pane
// keeps an offer ready, and the words the window shows. panevoice.ts runs
// the call.

import { paneEnded } from './store.ts';
import { cleanLine } from './text.ts';
import type { PaneCallId, PaneId, PaneInfo, PaneVoicePhase, PaneVoiceTranscript, PaneVoiceUpdate } from './types.ts';

/** After any call ends, asks wait for a click this long, even when you look at the tile. */
export const QUIET_AFTER_END_MS = 30_000;
/** An offer kept ready this long is made again. */
export const READY_OFFER_MS = 3 * 60_000;

/** What the window knows of the pane call. */
export interface PaneCallFacts {
  pane: PaneId;
  /** From `pane_voice_start`'s answer; null while deckd signals the call. */
  id: PaneCallId | null;
  /** The peer's data channel is open: audio flows. */
  connected: boolean;
  /** The program's last phase. `muted` asks the window to silence the mic. */
  phase: PaneVoicePhase;
  /** The reply could not play without a click: the mic stays silent until you click. */
  blocked: boolean;
  /** What was said last. */
  caption: PaneVoiceTranscript | null;
}

/** Where you are when a pane asks for a call. Nothing here reads your keys. */
export interface Presence {
  /** The Cyberspace window has the system's focus. */
  windowFocused: boolean;
  /** The focused tile, if any. */
  focused: PaneId | null;
  /** The asking pane's tile is on screen: on the wall you look at, or in Focus. */
  onScreen: boolean;
  /** When a pane call last ended (ms, `performance.now()`), or null. */
  endedAt: number | null;
  now: number;
}

/** What an ask does: start the call at once, or wait for a click on the tile or, when the tile is not on screen, in the dock. */
export type AskDecision = { kind: 'start' } | { kind: 'ask'; where: 'tile' | 'dock' };

/**
 * The presence rule: the call starts at once only when deckd lets it (`click` false: an agent
 * pane, not just opened or linked) and you look at the asking pane's tile in the focused window.
 */
export function decideAsk(pane: PaneId, click: boolean, p: Presence): AskDecision {
  const quiet = p.endedAt !== null && p.now - p.endedAt < QUIET_AFTER_END_MS;
  if (!click && p.windowFocused && p.focused === pane && p.onScreen && !quiet) return { kind: 'start' };
  return { kind: 'ask', where: p.onScreen ? 'tile' : 'dock' };
}

/** What starting a call with `pane` ends first: one call at a time, and never with the manager's voice. */
export interface CallMove {
  /** The pane whose call ends (its program hears "voice moved to …"), or null. */
  endPane: PaneId | null;
  /** The manager's voice call ends. */
  endManager: boolean;
}

export function moveCall(current: PaneId | null, pane: PaneId, managerTalking: boolean): CallMove {
  return { endPane: current !== null && current !== pane ? current : null, endManager: managerTalking };
}

/** The pane to keep an offer ready for: the focused tile's, when it can talk and no call runs. */
export function readyOfferPane(focused: PaneInfo | null, calling: boolean): PaneId | null {
  if (calling || !focused || !focused.voice || paneEnded(focused)) return null;
  return focused.id;
}

/** The offer kept ready for `kept` (made at `at`) may start a call with `pane` now. */
export function readyOfferFits(kept: { pane: PaneId; at: number } | null, pane: PaneId, now: number): boolean {
  return kept !== null && kept.pane === pane && now - kept.at < READY_OFFER_MS;
}

/** The mic track sends: the program did not ask for silence, and you can hear the reply. */
export function micOn(call: PaneCallFacts): boolean {
  return !call.blocked && call.phase !== 'muted';
}

/** What an update from deckd does to the call. */
export type UpdateEffect =
  | { kind: 'ignore' }
  /** It may belong to the call being signaled: keep it until the id is known. */
  | { kind: 'wait' }
  | { kind: 'end'; error: string | null }
  | { kind: 'apply'; call: PaneCallFacts };

export function applyUpdate(call: PaneCallFacts | null, u: PaneVoiceUpdate): UpdateEffect {
  if (!call || call.pane !== u.pane) return { kind: 'ignore' };
  if (call.id === null) return { kind: 'wait' };
  if (u.call !== call.id) return { kind: 'ignore' };
  if (u.ended) return { kind: 'end', error: u.error ?? null };
  return {
    kind: 'apply',
    call: { ...call, phase: u.phase ?? call.phase, caption: u.transcript ?? call.caption },
  };
}

/** The tooltip of the red dot. */
export const END_CALL_TITLE = 'The mic is live. Click to end the call.';

/** The word on the tile for its call. */
export function callWord(call: PaneCallFacts): string {
  if (!call.connected || call.id === null) return 'Connecting…';
  if (call.blocked) return 'Click to hear';
  return PHASE_WORDS[call.phase];
}

const PHASE_WORDS: Record<PaneVoicePhase, string> = {
  connecting: 'Connecting…',
  listening: 'Listening',
  working: 'Working',
  speaking: 'Speaking',
  muted: 'Muted',
  error: 'Error',
};

/** The words on a tile or in the dock for a pane that asks for a call, with the asking program's file when deckd read it. */
export function askWords(pane: PaneId, program: string | null): string {
  return program ? `${cleanLine(program, 200)} in ${pane} wants to talk — Allow` : `${pane} wants to talk — click to allow`;
}
