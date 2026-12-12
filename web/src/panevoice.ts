// Talking with a pane's program (SPEC 13.8). `/live` in omp on the VPS asks
// deckd for a call; deckd tells this window. In an agent pane the call
// starts at once when you look at that pane's tile in the focused window;
// else, and always in a shell pane, the tile (or the dock, when the tile is
// not on screen) says "<program> in pN wants to talk — Allow". The window's WebRTC peer (rtc.ts) sends its offer through deckd to
// the pane's voice extension, which starts omp's own live call with omp's
// sign-in and answers. Audio flows between this window and OpenAI, never
// through the host.
//
// A red dot on the tile and in the dock shows while a call runs; a click on
// it ends the call. One pane call runs at a time, never together with the
// manager's. For the focused tile whose program can talk, a peer with its
// offer is kept ready, without the mic: the mic opens only for a call you
// allowed, together with the signaling.

import { deckCall, errorText } from './bridge.ts';
import { byId } from './dom.ts';
import {
  READY_OFFER_MS,
  applyUpdate,
  askWords,
  callWord,
  decideAsk,
  micOn,
  moveCall,
  readyOfferFits,
  type PaneCallFacts,
  type Presence,
} from './panevoicedata.ts';
import { Peer, VOICE_MISSING, audioContext, voiceSupported } from './rtc.ts';
import { cleanLine } from './text.ts';
import type { PaneCallId, PaneId, PaneVoiceAsk, PaneVoiceUpdate } from './types.ts';
import { opt, parseNull, parsePaneVoiceCall } from './wire.ts';

/** Updates kept while deckd signals the call, before its id is known. */
const MAX_WAITING = 64;

/** What a tile shows about voice. */
export interface TileVoice {
  /** A call with this pane runs: the red dot shows, and a click on it ends the call. */
  live: boolean;
  /** The call's state word; empty without a call. */
  word: string;
  /** The reply waits for a click before it can play. */
  blocked: boolean;
  /** What was said last, for the word's tooltip. */
  caption: string;
  /** The pane asks for a call: a click allows it. */
  asking: boolean;
  /** The asking program's file, when deckd read it. Untrusted. */
  program: string | null;
  /** A problem with this pane's voice. */
  note: string | null;
}

export interface PaneVoiceHost {
  /** The tiles show the call: draw them again. */
  changed(): void;
  /** The manager's voice call runs. */
  managerTalking(): boolean;
  /** End the manager's voice call: a pane call starts. */
  endManager(): void;
  /** Where you are, for the presence rule. Nothing here reads your keys. */
  presence(pane: PaneId): Omit<Presence, 'endedAt' | 'now'>;
  /** A line in the activity log. */
  log(text: string): void;
}

interface Call {
  facts: PaneCallFacts;
  peer: Peer;
  waiting: PaneVoiceUpdate[];
}

/** A peer and the call it serves, which comes later for a peer kept ready. */
interface Slot {
  peer: Peer;
  call: Call | null;
}

/** A peer kept ready for the focused tile: its offer is made and its ICE candidates gathered. No mic. */
interface Ready {
  pane: PaneId;
  slot: Slot;
  sdp: Promise<string>;
  at: number;
  timer: number;
}

export class PaneVoice {
  private readonly host: PaneVoiceHost;
  private readonly audio = byId('pane-voice-out', HTMLAudioElement);
  private call: Call | null = null;
  /** The panes that ask for a call now (deckd's `pane_voice_request`), with the asking program. */
  private readonly asks = new Map<PaneId, string | null>();
  private ready: Ready | null = null;
  /** When a call last ended here: asks wait for a click for a while after. */
  private endedAt: number | null = null;
  private readonly notes = new Map<PaneId, string>();

  constructor(host: PaneVoiceHost) {
    this.host = host;
  }

  /** What the tile of `pane` shows. */
  tile(pane: PaneId): TileVoice {
    const note = this.notes.get(pane) ?? null;
    const call = this.call;
    if (call?.facts.pane === pane) {
      const said = call.facts.caption;
      const caption = said ? `${said.role === 'you' ? 'You' : 'Agent'}: ${cleanLine(said.text, 300)}` : '';
      return { live: true, word: callWord(call.facts), blocked: call.facts.blocked, caption, asking: false, program: null, note };
    }
    const asking = this.asks.has(pane);
    return { live: false, word: '', blocked: false, caption: '', asking, program: this.asks.get(pane) ?? null, note };
  }

  /** The pane of the call that runs now. */
  get pane(): PaneId | null {
    return this.call?.facts.pane ?? null;
  }

  /** The panes that ask for a call now, with the asking program. */
  get asking(): { pane: PaneId; program: string | null }[] {
    return [...this.asks].map(([pane, program]) => ({ pane, program }));
  }

  /** deckd: a pane asks for a call, or no more. The presence rule says whether it starts now. */
  request(ask: PaneVoiceAsk): void {
    const pane = ask.pane;
    if (!ask.asking) {
      if (this.asks.delete(pane)) this.host.changed();
      return;
    }
    this.asks.set(pane, ask.program ?? null);
    this.notes.delete(pane);
    const decision = decideAsk(pane, ask.click, { ...this.host.presence(pane), endedAt: this.endedAt, now: performance.now() });
    if (decision.kind === 'start') {
      this.begin(pane);
      return;
    }
    this.host.log(`${askWords(pane, ask.program ?? null)}: click its ${decision.where === 'tile' ? 'tile' : 'line in the dock'}.`);
    this.host.changed();
  }

  /** A click on "wants to talk": start the call it asks for. */
  allow(pane: PaneId): void {
    // The audio starts only inside a gesture such as this click.
    audioContext();
    if (this.asks.has(pane)) this.begin(pane);
  }

  /** A click on "Click to hear": play the reply the webview held back, then open the mic. */
  hear(pane: PaneId): void {
    const call = this.call;
    if (!call || call.facts.pane !== pane || !call.facts.blocked) return;
    call.facts = { ...call.facts, blocked: false };
    call.peer.replay();
    call.peer.setMicOn(micOn(call.facts));
    this.notes.delete(pane);
    this.host.changed();
  }

  /** You end the call: the red dot, or the manager's call starts. */
  stop(): void {
    if (this.call) this.end(this.call, true, null);
  }

  /** A `pane_voice` event from deckd. */
  update(u: PaneVoiceUpdate): void {
    const call = this.call;
    if (!call) return;
    const effect = applyUpdate(call.facts, u);
    switch (effect.kind) {
      case 'ignore':
        return;
      case 'wait':
        if (call.waiting.length < MAX_WAITING) call.waiting.push(u);
        return;
      case 'end':
        this.end(call, false, effect.error);
        return;
      case 'apply':
        call.facts = effect.call;
        call.peer.setMicOn(micOn(call.facts));
        this.host.changed();
        return;
      default: {
        const _exhaustive: never = effect;
        return _exhaustive;
      }
    }
  }

  /** Keep a peer and its offer ready for `pane` (null: for none). The window calls this as the focus moves. */
  keepReady(pane: PaneId | null): void {
    if (pane !== null && readyOfferFits(this.ready, pane, performance.now())) return;
    this.dropReady();
    if (pane === null || !voiceSupported()) return;
    const slot = this.newSlot();
    const ready: Ready = {
      pane,
      slot,
      sdp: slot.peer.offer(true),
      at: performance.now(),
      // Made again after a while: the next draw keeps a fresh one.
      timer: window.setTimeout(() => {
        if (this.ready !== ready) return;
        this.dropReady();
        this.host.changed();
      }, READY_OFFER_MS),
    };
    ready.sdp.catch(() => {
      if (this.ready === ready) this.dropReady();
    });
    this.ready = ready;
  }

  private dropReady(): void {
    const r = this.ready;
    if (!r) return;
    this.ready = null;
    window.clearTimeout(r.timer);
    r.slot.peer.close();
  }

  /** Take the peer kept ready for `pane`, if it fits. */
  private takeReady(pane: PaneId): { slot: Slot; sdp: Promise<string> } | null {
    const r = this.ready;
    if (!r || !readyOfferFits(r, pane, performance.now())) return null;
    this.ready = null;
    window.clearTimeout(r.timer);
    return { slot: r.slot, sdp: r.sdp };
  }

  /** A new peer whose events go to the call its slot gets. */
  private newSlot(): Slot {
    const slot: Slot = {
      call: null,
      peer: new Peer(this.audio, null, {
        problem: (text, end) => {
          const call = slot.call;
          if (!call || this.call !== call) return;
          const pane = call.facts.pane;
          if (end) {
            this.notes.set(pane, text);
            this.end(call, true, null);
            return;
          }
          // The reply cannot play until you click: keep the mic silent meanwhile.
          call.facts = { ...call.facts, blocked: true };
          call.peer.setMicOn(false);
          this.host.changed();
        },
        changed: () => {
          const call = slot.call;
          if (!call || this.call !== call) return;
          call.facts = { ...call.facts, connected: call.peer.open };
          call.peer.setMicOn(micOn(call.facts));
          this.host.changed();
        },
        // The program's events come through deckd, checked there.
        message: () => {},
      }),
    };
    return slot;
  }

  private begin(pane: PaneId): void {
    if (!voiceSupported()) {
      this.notes.set(pane, VOICE_MISSING);
      this.host.changed();
      return;
    }
    const current = this.call;
    const move = moveCall(current?.facts.pane ?? null, pane, this.host.managerTalking());
    if (current && move.endPane === null) return;
    if (move.endManager) this.host.endManager();
    // deckd ends the other pane's call when this one starts, and its program
    // hears that voice moved here; the window drops its peer now.
    const moved = current ? { pane: current.facts.pane, id: current.facts.id } : null;
    if (current) this.end(current, false, null);
    this.asks.delete(pane);
    this.notes.delete(pane);
    const kept = this.takeReady(pane);
    const slot = kept?.slot ?? this.newSlot();
    const sdp = kept?.sdp ?? slot.peer.offer();
    const call: Call = {
      facts: { pane, id: null, connected: false, phase: 'connecting', blocked: false, caption: null },
      peer: slot.peer,
      waiting: [],
    };
    slot.call = call;
    this.call = call;
    // The mic opens together with the signaling, never before you allowed the call.
    void slot.peer.openMic();
    this.host.changed();
    void this.signal(call, sdp, moved);
  }

  private async signal(call: Call, sdp: Promise<string>, moved: { pane: PaneId; id: PaneCallId | null } | null): Promise<void> {
    const pane = call.facts.pane;
    try {
      const sdp_offer = await sdp;
      const answer = parsePaneVoiceCall(await deckCall({ cmd: 'pane_voice_start', args: { pane, sdp_offer } }));
      if (this.call !== call) {
        // The call ended while deckd set it up: end it there too.
        this.tellStop(pane, answer.call);
        return;
      }
      call.facts = { ...call.facts, id: answer.call };
      await call.peer.answer(answer.sdp_answer);
      for (const u of call.waiting.splice(0)) this.update(u);
      this.host.changed();
    } catch (e) {
      // deckd may have refused before it moved the call: end the old one there.
      if (moved) this.tellStop(moved.pane, moved.id);
      if (this.call === call) {
        this.notes.set(pane, `Voice could not start: ${cleanLine(errorText(e), 300)}`);
        this.end(call, true, null);
      }
    }
  }

  private end(call: Call, tell: boolean, error: string | null): void {
    if (this.call !== call) return;
    this.call = null;
    // Any end, not only yours: an ask right after waits for a click.
    this.endedAt = performance.now();
    call.peer.close();
    const pane = call.facts.pane;
    if (error !== null) this.notes.set(pane, `The call ended: ${cleanLine(error, 200)}`);
    if (tell) this.tellStop(pane, call.facts.id);
    this.host.changed();
  }

  private tellStop(pane: PaneId, id: PaneCallId | null): void {
    deckCall({ cmd: 'pane_voice_stop', args: { pane, ...opt('call', id ?? undefined) } })
      .then((v) => parseNull(v, 'pane voice stop'))
      .catch((e: unknown) => {
        this.notes.set(pane, `Could not end the call: ${cleanLine(errorText(e), 200)}`);
        this.host.changed();
      });
  }
}
