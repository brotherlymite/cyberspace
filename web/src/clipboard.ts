// Copying from a terminal to the laptop (SPEC 8.3). tmux, and programs in a
// pane, send a copy as an OSC 52 sequence. A pane is untrusted, so a copy
// counts only right after you used that terminal yourself, and nothing here
// ever answers a request to read the clipboard.

import { b64ToBytes } from './text.ts';

/** The longest text one copy may hold, in bytes; the app core has the same limit. */
const MAX_COPY = 1 << 20;
/** A copy counts this long after your last key or click in the terminal: the way to the VPS and back, and tmux's wait on a double click. */
export const COPY_WAIT_MS = 3000;

/**
 * Sent before text you type after you scrolled or selected with the mouse:
 * tmux goes back to the live screen first. The same bytes are in
 * `crates/runtime/src/lib.rs` (`LEAVE_SCROLLBACK`), where tmux takes them as
 * a key of the deck's own, so no program sees them.
 */
export const LEAVE_SCROLLBACK = '\x1b[5;30900~';

/** The text of an OSC 52 copy (`c;<base64>`), or null for a question (`c;?`) or anything malformed. */
export function osc52Text(data: string): string | null {
  const at = data.indexOf(';');
  const b64 = data.slice(at + 1);
  if (at < 0 || b64 === '' || b64 === '?' || b64.length > Math.ceil(MAX_COPY / 3) * 4) return null;
  try {
    return new TextDecoder('utf-8', { fatal: true }).decode(b64ToBytes(b64));
  } catch {
    return null;
  }
}

/** What xterm hands over as input: text you typed or pasted, a report xterm sends by itself (mouse, focus, an answer to a query), or another key. */
export type InputKind = 'text' | 'report' | 'key';

export function inputKind(data: string): InputKind {
  // A paste comes in brackets when the program (here tmux) asked for them.
  if (data.startsWith('\x1b[200~')) return 'text';
  if (/^\x1b(?:\[(?:[<M?>]|[IO]$|\d+(?:;\d+)*[Rnc]$)|[\]P])/.test(data)) return 'report';
  return /^[^\x00-\x1f\x7f]/.test(data) ? 'text' : 'key';
}

/** What a terminal says after a copy: "Copied 3 lines", or the characters of a single line. */
export function copiedWords(text: string): string {
  const body = text.replace(/\n+$/, '');
  const lines = body.split('\n').length;
  if (lines > 1) return `Copied ${lines} lines`;
  const chars = Array.from(body).length;
  return `Copied ${chars} character${chars === 1 ? '' : 's'}`;
}
