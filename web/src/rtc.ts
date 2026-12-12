// The window's WebRTC peer for a voice call (SPEC 16.4, 13.8): one sendrecv
// audio track with the microphone and an `oai-events` data channel. The
// reply plays in an <audio> element. Both calls use it: the one with the
// manager and the one with a pane's program. Audio flows between the peer
// and OpenAI; no token reaches the window. The peer has no ICE servers: no
// STUN or TURN server of ours, and nothing relayed through the deck.

import { errorText } from './bridge.ts';
import { cleanLine } from './text.ts';

/** How long a peer waits for its ICE candidates before it offers what it has. */
const GATHER_MS = 1500;

/** What the mic button says on a webview without WebRTC, like Linux WebKitGTK. */
export const VOICE_MISSING = 'Voice needs the macOS app.';

/** True when this webview can make a WebRTC call with the microphone. */
export function voiceSupported(): boolean {
  return typeof RTCPeerConnection === 'function' && typeof navigator.mediaDevices?.getUserMedia === 'function';
}

let shared: AudioContext | null = null;

/** The window's one AudioContext. It only starts inside a user gesture, so presses make and resume it here. */
export function audioContext(): AudioContext {
  shared ??= new AudioContext();
  void shared.resume();
  return shared;
}

export interface PeerHost {
  /** Something went wrong with the call; with `end` it cannot go on. */
  problem(text: string, end: boolean): void;
  /** The data channel opened or the mic came: the call's state may differ. */
  changed(): void;
  /** One message on the data channel. Untrusted. */
  message(data: unknown): void;
}

const samples = new Uint8Array(256);

export class Peer {
  private readonly pc = new RTCPeerConnection();
  private readonly channel: RTCDataChannel;
  private readonly audio: HTMLAudioElement;
  private readonly ctx: AudioContext | null;
  private readonly host: PeerHost;
  private readonly sender: RTCRtpSender;
  /** The audio nodes of this call, let go when it closes. */
  private readonly nodes: AudioNode[] = [];
  private closed = false;
  /** Opened by `openMic`, while the call is signaled; null until then. */
  mic: MediaStream | null = null;
  /** The data channel is open: audio flows. */
  open = false;
  micLevel: AnalyserNode | null = null;
  outLevel: AnalyserNode | null = null;
  /** Resolves once the microphone attached or failed; set by `openMic`. */
  micReady: Promise<void> = Promise.resolve();

  constructor(audio: HTMLAudioElement, ctx: AudioContext | null, host: PeerHost) {
    this.audio = audio;
    this.ctx = ctx;
    this.host = host;
    // The track comes once the mic is open; the offer does not wait for it.
    this.sender = this.pc.addTransceiver('audio', { direction: 'sendrecv' }).sender;
    this.channel = this.pc.createDataChannel('oai-events');
    this.pc.addEventListener('track', (e) => {
      const stream = e.streams[0] ?? new MediaStream([e.track]);
      this.audio.srcObject = stream;
      void this.audio.play().catch((err: unknown) => this.host.problem(`The reply cannot play: ${cleanLine(errorText(err), 200)}`, false));
      this.outLevel = this.analyser(stream);
    });
    this.pc.addEventListener('connectionstatechange', () => {
      const state = this.pc.connectionState;
      if ((state === 'failed' || state === 'closed') && !this.closed) this.host.problem('The voice connection failed.', true);
    });
    this.channel.addEventListener('open', () => {
      this.open = true;
      this.host.changed();
    });
    this.channel.addEventListener('message', (e) => this.host.message(e.data));
  }

  /** Open the microphone and send it on the call. Only once a call is approved: a peer kept ready has no mic. */
  openMic(): Promise<void> {
    if (this.mic || this.closed) return this.micReady;
    this.micReady = navigator.mediaDevices
      .getUserMedia({ audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true } })
      .then(
        (stream) => this.attachMic(stream),
        (e: unknown) => {
          if (!this.closed) this.host.problem(micProblem(e), true);
        },
      );
    return this.micReady;
  }

  /** The SDP offer for the signaling. With `gather`, it waits for the ICE candidates first (a peer kept ready). */
  async offer(gather = false): Promise<string> {
    const offer = await this.pc.createOffer();
    await this.pc.setLocalDescription(offer);
    if (gather && this.pc.iceGatheringState !== 'complete') {
      await new Promise<void>((done) => {
        const timer = setTimeout(done, GATHER_MS);
        this.pc.addEventListener('icegatheringstatechange', () => {
          if (this.pc.iceGatheringState === 'complete') {
            clearTimeout(timer);
            done();
          }
        });
      });
    }
    return this.pc.localDescription?.sdp ?? offer.sdp ?? '';
  }

  /** Apply the SDP answer of the signaled call. */
  async answer(sdp: string): Promise<void> {
    await this.pc.setRemoteDescription({ type: 'answer', sdp });
  }

  /** Silence or open the microphone track. */
  setMicOn(on: boolean): void {
    for (const t of this.mic?.getAudioTracks() ?? []) t.enabled = on;
  }

  /** Silence or play the reply. */
  setReplyMuted(muted: boolean): void {
    this.audio.muted = muted;
  }

  /** Play the reply again: a press is the gesture a refused play waited for. */
  replay(): void {
    if (!this.audio.srcObject) return;
    void this.audio.play().catch((err: unknown) => this.host.problem(`The reply cannot play: ${cleanLine(errorText(err), 200)}`, false));
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    for (const t of this.mic?.getTracks() ?? []) t.stop();
    this.channel.close();
    this.pc.close();
    for (const n of this.nodes) n.disconnect();
    this.audio.srcObject = null;
    this.audio.muted = false;
  }

  /** The mic opened: send it on the call, unless the call closed meanwhile. */
  private async attachMic(stream: MediaStream): Promise<void> {
    if (this.closed) {
      for (const t of stream.getTracks()) t.stop();
      return;
    }
    this.mic = stream;
    this.micLevel = this.analyser(stream);
    try {
      await this.sender.replaceTrack(stream.getAudioTracks()[0] ?? null);
    } catch (e) {
      if (!this.closed) this.host.problem(`Voice could not use the microphone: ${cleanLine(errorText(e), 300)}`, true);
      return;
    }
    this.host.changed();
  }

  /** An analyser of the stream's loudness. */
  private analyser(stream: MediaStream): AnalyserNode | null {
    if (!this.ctx) return null;
    const node = this.ctx.createAnalyser();
    node.fftSize = samples.length;
    const source = this.ctx.createMediaStreamSource(stream);
    source.connect(node);
    this.nodes.push(source, node);
    return node;
  }
}

/** The root mean square of the wave, scaled so speech fills most of 0 to 1. */
export function loudness(node: AnalyserNode): number {
  node.getByteTimeDomainData(samples);
  let sum = 0;
  for (const b of samples) sum += ((b - 128) / 128) ** 2;
  return Math.min(1, Math.sqrt(sum / samples.length) * 4);
}

function micProblem(e: unknown): string {
  if (e instanceof DOMException && (e.name === 'NotAllowedError' || e.name === 'SecurityError')) {
    return 'The microphone is blocked. Allow Cyberspace in System Settings → Privacy & Security → Microphone.';
  }
  if (e instanceof DOMException && e.name === 'NotFoundError') return 'No microphone was found.';
  return `Could not open the microphone: ${cleanLine(errorText(e), 300)}`;
}
