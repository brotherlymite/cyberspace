// The bridge to the app core (Tauri 2). Outside the app there is no
// `window.__TAURI__`: `inTauri` is false and every call fails.
// Every answer and payload is `unknown` here: callers read it with a parse function from wire.ts.

import type { Request } from './types.ts';

const tauri = window.__TAURI__;

export const inTauri = Boolean(tauri?.core?.invoke && tauri?.event?.listen);
export const isMac = navigator.userAgent.includes('Macintosh');

export function invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown> {
  if (!tauri) return Promise.reject(new Error('not running inside the Cyberspace app'));
  return tauri.core.invoke(cmd, args);
}

/** Send one deck-proto request to deckd through the app core. */
export function deckCall(req: Request): Promise<unknown> {
  return invoke('deck_call', { req });
}

export function listen(event: string, fn: (payload: unknown) => void): Promise<() => void> {
  if (!tauri) return Promise.reject(new Error('not running inside the Cyberspace app'));
  return tauri.event.listen(event, (e) => fn(e.payload));
}

export function termChannel(onMessage: (m: unknown) => void): TauriChannel {
  if (!tauri) throw new Error('not running inside the Cyberspace app');
  const ch = new tauri.core.Channel();
  ch.onmessage = onMessage;
  return ch;
}

/** A readable message for a failed call: commands reject with a string. */
export function errorText(e: unknown): string {
  if (typeof e === 'string') return e;
  if (e instanceof Error) return e.message;
  return String(e);
}
