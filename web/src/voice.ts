// Talking with the manager (SPEC 16.4). The webview opens a WebRTC peer
// (rtc.ts) with the microphone and an `oai-events` data channel; its SDP
// offer goes through the app core to deckd, which starts the live call with
// the manager's own ChatGPT sign-in (no token reaches the window) and
// answers with the SDP of OpenAI's realtime model. Audio then flows between
// the webview and OpenAI, and the reply plays in an <audio> element.
// Without a ChatGPT sign-in, deckd refuses the call and says what to do.
//
// Press once (the mic button or Leader v) to talk, and again to stop: the
// mic track is silenced, deckd hears `voice_mute`, and the manager answers.
// The call then stays up, muted, so the next press talks at once with no
// new signaling; deckd ends it after an idle window, and Esc ends it now.
// On the first press the microphone opens while the call is signaled.

import { deckCall, errorText } from './bridge.ts';
import { byId } from './dom.ts';
import { ReplyClock, replyNote } from './managerdata.ts';
import { Peer, VOICE_MISSING, audioContext, loudness, voiceSupported } from './rtc.ts';
import { cleanLine } from './text.ts';
import type { CallId, ManagerStatus, VoiceCaption } from './types.ts';
import { parseNull, parseRealtimeType, parseVoiceCall } from './wire.ts';

/** Larger data channel messages are dropped unread. */
const MAX_EVENT = 64 * 1024;

/**
 * off: no call. starting: the mic and the call open. talking: the mic is
 * open. answering: you stopped; the manager works on the reply. speaking:
 * the reply plays. ready: the call waits, muted, for your next press.
 */
export type VoiceState = 'off' | 'starting' | 'talking' | 'answering' | 'speaking' | 'ready';

export interface VoiceHost {
  /** Show a problem with the call in the dock, or clear it with null. */
  problem(text: string | null): void;
  /** The call's state changed. */
  state(state: VoiceState): void;
  /** How loud the microphone (while you talk) or the reply is, 0 to 1, for the core icon; null without a call. */
  level(value: number | null): void;
  /** The live caption changed; null clears it. */
  caption(caption: VoiceCaption | null): void;
  /** A measured time for the activity log. */
  timing(text: string): void;
  /** A data channel message did not parse and was dropped. */
  dropped(what: string, error: unknown): void;
  /** A call starts: the call with an agent in a pane ends first. */
  starting(): void;
}

interface Call {
  peer: Peer;
  id: CallId | null;
  muted: boolean;
  reply: ReplyClock;
  /** When you pressed to start the call, for the activity log. */
  pressed: number;
  /** The time to a ready call went to the activity log. */
  timed: boolean;
  /** deckd's voice phase went past connecting, so an idle phase now means deckd ended the call. */
  live: boolean;
}

export class Voice {
  private readonly host: VoiceHost;
  private readonly audio = byId('voice-out', HTMLAudioElement);
  private call: Call | null = null;
  private shown: VoiceState = 'off';
  private frame = 0;
  private readonly onEscape = (e: KeyboardEvent): void => {
    // An open dialog keeps its own Esc.
    if (e.key !== 'Escape' || !this.call || document.querySelector('dialog[open]')) return;
    e.preventDefault();
    e.stopPropagation();
    this.stop();
  };

  constructor(host: VoiceHost) {
    this.host = host;
  }

  get state(): VoiceState {
    const call = this.call;
    if (!call) return 'off';
    if (!call.peer.open || !call.peer.mic) return 'starting';
    if (!call.muted) return 'talking';
    return call.reply.phase(performance.now());
  }

  /** One press: start a call and talk, stop talking, or talk again. A press while the call opens cancels it. */
  press(): void {
    if (!voiceSupported()) {
      this.host.problem(VOICE_MISSING);
      return;
    }
    const ctx = audioContext();
    const call = this.call;
    if (!call) {
      void this.start(ctx);
      return;
    }
    const state = this.state;
    switch (state) {
      case 'starting':
        this.end(call, true);
        return;
      case 'talking':
        this.setMuted(call, true);
        call.reply.stop(performance.now());
        break;
      case 'speaking':
        // A press while the manager speaks silences it; the next press talks.
        call.reply.hush();
        call.peer.setReplyMuted(true);
        break;
      case 'answering':
      case 'ready':
      case 'off':
        call.reply.talk();
        call.peer.setReplyMuted(false);
        this.setMuted(call, false);
        break;
      default: {
        const _exhaustive: never = state;
        return _exhaustive;
      }
    }
    this.changed();
  }

  /** End the call now (Esc, or a call with an agent starts). */
  stop(): void {
    if (this.call) this.end(this.call, true);
  }

  /** deckd's voice phase: an idle or error phase after the call was live means deckd ended it. */
  phase(s: ManagerStatus): void {
    const call = this.call;
    if (!call || s.channel !== 'voice' || call.id === null) return;
    if (s.phase === 'idle' || s.phase === 'error') {
      if (!call.live) return;
      if (s.phase === 'error') this.host.problem(`The voice call ended: ${cleanLine(s.detail ?? 'an error', 300)}`);
      this.end(call, false);
      return;
    }
    if (s.phase !== 'connecting') call.live = true;
  }

  /** A caption from deckd, shown while a call runs. */
  caption(c: VoiceCaption): void {
    if (this.call) this.host.caption(c);
  }

  private async start(ctx: AudioContext): Promise<void> {
    this.host.starting();
    this.host.problem(null);
    let call: Call | null = null;
    const peer = new Peer(this.audio, ctx, {
      problem: (text, end) => {
        if (!call || this.call !== call) return;
        this.host.problem(text);
        if (end) this.end(call, true);
      },
      changed: () => {
        if (!call || this.call !== call) return;
        if (call.peer.open && call.peer.mic && !call.timed) {
          call.timed = true;
          this.host.timing(`Voice: the call was ready ${((performance.now() - call.pressed) / 1000).toFixed(2)} s after you pressed.`);
        }
        this.changed();
      },
      message: (data) => {
        if (call && this.call === call) this.onEvent(call, data);
      },
    });
    // The manager's call starts with your press: the mic opens with the offer.
    void peer.openMic();
    call = { peer, id: null, muted: false, reply: new ReplyClock(), pressed: performance.now(), timed: false, live: false };
    const current = call;
    this.call = current;
    window.addEventListener('keydown', this.onEscape, true);
    this.changed();
    this.levels();
    try {
      const sdp = await peer.offer();
      const answer = parseVoiceCall(await deckCall({ cmd: 'voice_start', args: { sdp } }));
      if (this.call !== current) {
        // The call ended while deckd made it: end it there too.
        this.tellEnd(answer.call_id);
        return;
      }
      current.id = answer.call_id;
      await peer.answer(answer.sdp);
    } catch (e) {
      if (this.call === current) {
        this.host.problem(`Voice could not start: ${cleanLine(errorText(e), 300)}`);
        this.end(current, true);
      }
    }
    await peer.micReady;
  }

  /** Silence or open the mic track, and tell deckd so it runs the idle window. */
  private setMuted(call: Call, muted: boolean): void {
    call.muted = muted;
    call.peer.setMicOn(!muted);
    if (call.id === null) return;
    deckCall({ cmd: 'voice_mute', args: { call_id: call.id, muted } })
      .then((v) => parseNull(v, 'voice mute'))
      .catch((e: unknown) => this.host.problem(`Could not tell deckd about the mic: ${cleanLine(errorText(e), 300)}`));
  }

  private onEvent(call: Call, data: unknown): void {
    if (typeof data !== 'string' || data.length > MAX_EVENT) return;
    let type: string;
    try {
      type = parseRealtimeType(data);
    } catch (e) {
      this.host.dropped('voice event', e);
      return;
    }
    this.measured(call.reply.event(type, performance.now()));
  }

  private measured(ms: number | null): void {
    if (ms !== null) this.host.timing(replyNote(ms));
  }

  private end(call: Call, tell: boolean): void {
    if (this.call !== call) return;
    this.call = null;
    window.removeEventListener('keydown', this.onEscape, true);
    call.peer.close();
    if (tell && call.id !== null) this.tellEnd(call.id);
    this.host.caption(null);
    this.changed();
  }

  private tellEnd(id: CallId): void {
    deckCall({ cmd: 'voice_end', args: { call_id: id } })
      .then((v) => parseNull(v, 'voice end'))
      .catch((e: unknown) => this.host.problem(`Could not end the voice call: ${cleanLine(errorText(e), 300)}`));
  }

  private changed(): void {
    const state = this.state;
    if (state === this.shown) return;
    this.shown = state;
    this.host.state(state);
  }

  /**
   * Once per frame during a call: feed the core icon the loudness of the
   * mic while you talk, else of the reply, and follow the reply's sound for
   * the state and the time to its first sound.
   */
  private levels(): void {
    cancelAnimationFrame(this.frame);
    const step = (): void => {
      const call = this.call;
      if (!call) {
        this.host.level(null);
        return;
      }
      const now = performance.now();
      const out = call.peer.outLevel ? loudness(call.peer.outLevel) : 0;
      this.measured(call.reply.level(out, now));
      const talking = !call.muted && call.peer.micLevel;
      this.host.level(talking ? loudness(talking) : out);
      this.changed();
      this.frame = requestAnimationFrame(step);
    };
    this.frame = requestAnimationFrame(step);
  }
}
