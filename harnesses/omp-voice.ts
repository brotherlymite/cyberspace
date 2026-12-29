// Cyberspace voice for omp (SPEC 13.8).
//
// On a Cyberspace VPS, deckd writes this file into omp's user extension
// folder. It makes omp's own `/live` talk through the Cyberspace window's mic
// and speaker on your laptop: the window's WebRTC peer sends an SDP offer
// through deckd, and omp signals the call with its own sign-in. omp opens no
// mic or speaker on this host; audio flows between the window and OpenAI.
//
// It does nothing unless omp runs in a deck pane (DECK_SOCK and DECK_PANE
// are set and well formed). It only connects, as a client, to deckd's Unix
// socket: no server, no port, no network, no child process. deckd links it
// only when this omp is the program in the front of its pane's terminal.
//
// `/live` asks the window for a call. The window starts it at once when you
// look at this pane's tile, else when you click the tile. `/live` again (or
// omp's live key) ends the call. When omp has `registerLiveMedia`, the live
// key works too, and `/live` is left to omp.
//
// Plain TypeScript with no packages: omp runs it under Bun.

import { createConnection, type Socket } from "node:net";

/** The parts of omp's extension API this file uses. */
interface LiveTranscript {
	role: string;
	text: string;
	final: boolean;
}
interface LiveSession {
	sdpAnswer: string;
	stop(): Promise<void>;
}
interface LiveOptions {
	sdpOffer: string;
	onPhase?(phase: string): void;
	onTranscript?(transcript: LiveTranscript): void;
	onEnd?(error?: Error): void;
}
interface LiveMediaOffer extends LiveOptions {
	onAnswer(session: LiveSession): void;
}
interface LiveMediaProvider {
	start(ctx: Context, signal: AbortSignal): Promise<LiveMediaOffer | undefined>;
}
interface Context {
	mode?: string;
	ui: { notify(message: string, type?: "info" | "warning" | "error"): void };
	startLive?(options: LiveOptions): Promise<LiveSession>;
}
interface Api {
	on(event: string, handler: (event: unknown, ctx: Context) => unknown): void;
	registerLiveMedia?(provider: LiveMediaProvider): void;
}

const PROTO = 1;
/** A longer line from deckd ends the link. */
const MAX_LINE = 1 << 20;
/** Limits deckd checks too: an SDP, a transcript, an error, in characters well under its byte limits. */
const MAX_SDP = 32 * 1024;
const MAX_TRANSCRIPT = 4000;
const MAX_ERROR = 500;
/** Waits before linking again after the link closed: one more step each time, then the last one. */
const RETRY_MS = [1000, 2000, 5000, 10000, 30000];
/** Waits after deckd refused the link (this omp is not the pane's front program): longer. */
const REFUSED_MS = [5000, 15000, 60000];
/** `/live` without a link tries to link at once: for this long, this often. */
const LINK_WAIT_MS = 3000;
const LINK_STEP_MS = 300;
const PANE = /^p[1-9][0-9]{0,11}$/;
const CALL = /^c[0-9a-f]{16}$/;
const PHASES: Record<string, true> = { connecting: true, listening: true, working: true, speaking: true, muted: true, error: true };
/** One link per omp process: other sessions in the same process (subagents) stay out. */
const HUB = Symbol.for("cyberspace.pane-voice");

function record(v: unknown): Record<string, unknown> | undefined {
	return typeof v === "object" && v !== null && !Array.isArray(v) ? Object.fromEntries(Object.entries(v)) : undefined;
}

function errorText(e: unknown): string {
	return (e instanceof Error ? e.message : String(e)).slice(0, MAX_ERROR);
}

/** printable ASCII and line ends, starting with v=0, as deckd checks. */
function plainSdp(v: unknown): v is string {
	return typeof v === "string" && v.length <= MAX_SDP && v.startsWith("v=0") && /^[\r\n\x20-\x7e]*$/.test(v);
}

export default function cyberspaceVoice(pi: Api): void {
	const sock = process.env.DECK_SOCK;
	const pane = process.env.DECK_PANE;
	// An absolute socket path that fits a Unix socket address, and a pane id.
	if (!sock?.startsWith("/") || sock.length >= 104 || /[\0\r\n]/.test(sock) || !pane || !PANE.test(pane)) return;

	const me = Symbol("instance");
	let ctx: Context | undefined;
	let socket: Socket | undefined;
	let linked = false;
	let closed = false;
	let retries = 0;
	let refusals = 0;
	/** The timer of the next try to link, and whether deckd refused the last one. */
	let nextTry: NodeJS.Timeout | undefined;
	let refusedLast = false;
	let nextId = 1;
	const waiting = new Map<number, (err: string | null) => void>();
	/** The ask that waits for the window's offer. */
	let asking: { offer(call: string, sdp: string): void; declined(why: string): void } | null = null;
	/** The call deckd offered last, and omp's live session once it answered. */
	let call: string | null = null;
	let session: LiveSession | null = null;

	const owner = (): boolean => Reflect.get(globalThis, HUB) === me;

	function claim(c: Context): boolean {
		if (owner()) return true;
		if (Reflect.get(globalThis, HUB) !== undefined) return false;
		if (c.mode !== "tui" || typeof c.startLive !== "function") return false;
		Reflect.set(globalThis, HUB, me);
		return true;
	}

	function dispose(): void {
		if (!owner()) return;
		closed = true;
		asking = null;
		void hangUp();
		socket?.destroy();
		Reflect.deleteProperty(globalThis, HUB);
	}

	function notify(message: string, type: "info" | "warning" = "info"): void {
		ctx?.ui.notify(`Voice: ${message}`, type);
	}

	function send(cmd: string, args?: Record<string, unknown>): Promise<string | null> {
		if (!socket || !linked) return Promise.resolve("Cyberspace is not linked to this pane.");
		const id = nextId++;
		socket.write(`${JSON.stringify(args === undefined ? { id, cmd } : { id, cmd, args })}\n`);
		const { promise, resolve } = Promise.withResolvers<string | null>();
		waiting.set(id, resolve);
		return promise;
	}

	function link(): void {
		if (closed || socket || !sock) return;
		clearTimeout(nextTry);
		const s = createConnection({ path: sock });
		socket = s;
		let buffer = "";
		let helloDone = false;
		let refused = false;
		s.setEncoding("utf8");
		s.on("connect", () => {
			s.write(`${JSON.stringify({ hello: { proto: PROTO, version: "", client: "pane_ext", pane } })}\n`);
		});
		s.on("data", (chunk: string) => {
			buffer += chunk;
			if (buffer.length > MAX_LINE) {
				s.destroy();
				return;
			}
			let end = buffer.indexOf("\n");
			while (end >= 0) {
				const line = buffer.slice(0, end);
				buffer = buffer.slice(end + 1);
				end = buffer.indexOf("\n");
				let frame: Record<string, unknown> | undefined;
				try {
					frame = record(JSON.parse(line));
				} catch {
					frame = undefined;
				}
				if (!frame) continue;
				if (!helloDone) {
					helloDone = true;
					if (record(frame.hello)?.ok !== true) {
						refused = true;
						s.destroy();
						return;
					}
					linked = true;
					retries = 0;
					refusals = 0;
					void send("pane_voice_register", { supported: true });
					continue;
				}
				onFrame(frame);
			}
		});
		s.on("error", () => {});
		s.on("close", () => {
			if (socket === s) socket = undefined;
			linked = false;
			refusedLast = refused;
			for (const resolve of waiting.values()) resolve("The link to Cyberspace closed.");
			waiting.clear();
			asking?.declined("the link to Cyberspace closed");
			asking = null;
			// Without deckd nobody can end the window's call: end it here.
			void hangUp();
			if (closed) return;
			const steps = refused ? REFUSED_MS : RETRY_MS;
			const n = refused ? refusals++ : retries++;
			nextTry = setTimeout(link, steps[Math.min(n, steps.length - 1)]);
		});
	}

	function onFrame(frame: Record<string, unknown>): void {
		if (typeof frame.id === "number") {
			const resolve = waiting.get(frame.id);
			waiting.delete(frame.id);
			resolve?.(typeof frame.err === "string" ? frame.err.slice(0, MAX_ERROR) : null);
			return;
		}
		const payload = record(frame.payload);
		if (frame.event === "pane_voice_declined") {
			const why = typeof payload?.why === "string" ? payload.why.slice(0, MAX_ERROR) : "no call";
			asking?.declined(why);
			asking = null;
			return;
		}
		const id = payload?.call;
		if (typeof id !== "string" || !CALL.test(id)) return;
		if (frame.event === "pane_voice_offer") {
			if (!plainSdp(payload?.sdp_offer)) {
				void send("pane_voice_ended", { call: id, error: "Cyberspace sent a bad offer." });
				return;
			}
			if (!asking) {
				void send("pane_voice_ended", { call: id, error: "omp did not ask for a call." });
				return;
			}
			asking.offer(id, payload.sdp_offer);
			asking = null;
		} else if (frame.event === "pane_voice_hangup" && id === call) {
			const reason = typeof payload?.reason === "string" ? payload.reason.slice(0, MAX_ERROR) : null;
			void hangUp();
			notify(reason ? `${reason}.` : "the call was ended from the Cyberspace window.");
		}
	}

	/** The options of omp's live call for the offered call `id`: phases, transcripts and the end go to deckd. */
	function liveOptions(id: string, sdpOffer: string): LiveOptions {
		let ended = false;
		return {
			sdpOffer,
			onPhase: (phase) => {
				if (call === id && Object.hasOwn(PHASES, phase)) void send("pane_voice_phase", { call: id, phase });
			},
			onTranscript: (t) => {
				if (call !== id || typeof t.text !== "string") return;
				const role = t.role === "user" ? "you" : "agent";
				void send("pane_voice_transcript", { call: id, transcript: { role, text: t.text.slice(-MAX_TRANSCRIPT), final: t.final === true } });
			},
			onEnd: (error) => {
				if (ended) return;
				ended = true;
				if (call === id) {
					call = null;
					session = null;
				}
				void send("pane_voice_ended", error ? { call: id, error: errorText(error) } : { call: id });
			},
		};
	}

	/** omp answered call `id`: send its SDP answer, unless the call was hung up meanwhile. */
	function answered(id: string, live: LiveSession): void {
		if (call !== id) {
			void live.stop().catch(() => {});
			return;
		}
		if (!plainSdp(live.sdpAnswer)) {
			void hangUp();
			void send("pane_voice_ended", { call: id, error: "omp made a bad SDP answer." });
			return;
		}
		session = live;
		void send("pane_voice_answer", { call: id, sdp_answer: live.sdpAnswer });
	}

	async function hangUp(): Promise<void> {
		const live = session;
		call = null;
		session = null;
		if (live) {
			try {
				await live.stop();
			} catch {}
		}
	}

	/** Link now, not at the next try, which may be a minute away: deckd may be back already, or drop this omp's last link only now. */
	async function linkNow(): Promise<void> {
		const until = Date.now() + LINK_WAIT_MS;
		while (!linked && !closed && Date.now() < until) {
			// These tries do not slow down the ones that come by themselves.
			retries = 0;
			refusals = 0;
			link();
			const { promise, resolve } = Promise.withResolvers<void>();
			setTimeout(resolve, LINK_STEP_MS);
			await promise;
		}
	}

	/** Ask deckd for a call. Answers why not, or null when the window was asked. The handlers wait from the ask on: the offer may come before the answer. */
	async function ask(handlers: NonNullable<typeof asking>, signal?: AbortSignal): Promise<string | null> {
		if (!linked) await linkNow();
		if (signal?.aborted) return "cancelled.";
		if (!linked) {
			return refusedLast
				? "the deck refused to link this pane; its log (logs/serve.log in the deck's home) says why."
				: "the deck does not answer. Open the Cyberspace window, then try again.";
		}
		// A second `/live` came while the first one waited for the link.
		if (asking) return "this pane asks already.";
		asking = handlers;
		const err = await send("pane_voice_ask");
		if (err !== null && asking === handlers) asking = null;
		return err;
	}

	const lookNote = "asked the Cyberspace window. Look at this pane's tile there, or click it.";

	if (typeof pi.registerLiveMedia === "function") {
		// omp asks this first when `/live` or its live key starts a call.
		pi.registerLiveMedia({
			start: (c, signal) => {
				if (!owner()) return Promise.resolve(undefined);
				ctx = c;
				const { promise, resolve, reject } = Promise.withResolvers<LiveMediaOffer | undefined>();
				const stop = (): void => {
					asking = null;
					reject(new Error("Voice: cancelled."));
				};
				signal.addEventListener("abort", stop, { once: true });
				void ask({
					offer: (id, sdp) => {
						signal.removeEventListener("abort", stop);
						call = id;
						resolve({ ...liveOptions(id, sdp), onAnswer: (live) => answered(id, live) });
					},
					declined: (why) => {
						signal.removeEventListener("abort", stop);
						reject(new Error(`Voice: ${why}.`));
					},
				}, signal).then((err) => {
					if (err === null) notify(lookNote);
					else {
						signal.removeEventListener("abort", stop);
						reject(new Error(`Voice: ${err}`));
					}
				});
				return promise;
			},
		});
	} else {
		// omp runs extension input hooks before its own slash commands.
		pi.on("input", async (event, c) => {
			const e = record(event);
			if (!owner() || e?.source !== "interactive" || typeof e.text !== "string" || e.text.trim() !== "/live") return undefined;
			ctx = c;
			// A call runs: omp's own `/live` ends it.
			if (session || call) return undefined;
			if (asking) {
				asking = null;
				notify("the request is cancelled.");
				return { handled: true };
			}
			const err = await ask({
				offer: (id, sdp) => void startCall(id, sdp),
				declined: (why) => notify(`${why}.`, "warning"),
			});
			if (err === null) notify(lookNote);
			else notify(err, "warning");
			return { handled: true };
		});
	}

	/** Without `registerLiveMedia`: start omp's live call from the window's offer. */
	async function startCall(id: string, sdpOffer: string): Promise<void> {
		const start = ctx?.startLive;
		if (!ctx || typeof start !== "function") {
			void send("pane_voice_ended", { call: id, error: "This omp cannot start a voice call." });
			return;
		}
		call = id;
		const options = liveOptions(id, sdpOffer);
		try {
			answered(id, await start.call(ctx, options));
		} catch (e) {
			options.onEnd?.(e instanceof Error ? e : new Error(errorText(e)));
		}
	}

	function remember(c: Context): void {
		if (!claim(c)) return;
		ctx = c;
		link();
	}

	pi.on("session_start", (_event, c) => remember(c));
	pi.on("session_switch", (_event, c) => remember(c));
	pi.on("session_shutdown", () => dispose());
}
