// Small helpers for untrusted text. Pane output and summaries come from agents:
// strip escape sequences and control characters and cap the length before showing them.

// CSI and OSC sequences, then other two-byte escapes.
const ESCAPES = /\u001b\[[0-?]*[ -/]*[@-~]|\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)|\u001b[@-_]/g;
// C0 and C1 controls except tab, plus DEL; bidi overrides that can disguise text.
const CONTROLS = /[\u0000-\u0008\u000a-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g;

/** One line of plain text: no escapes, no controls, tabs turned into spaces, at most `max` characters. */
export function cleanLine(text: string | null | undefined, max = 300): string {
  const s = String(text ?? '')
    .replace(ESCAPES, '')
    .replace(CONTROLS, '')
    .replace(/\t/g, '  ')
    .trimEnd();
  const chars = Array.from(s);
  return chars.length > max ? chars.slice(0, max - 1).join('') + '…' : s;
}

/** Many lines of plain text: each line cleaned like `cleanLine`, at most `max` characters in all. */
export function cleanBlock(text: string | null | undefined, max = 16_384): string {
  const s = String(text ?? '')
    .split(/\r?\n/)
    .map((l) => cleanLine(l, max))
    .join('\n')
    .trimEnd();
  const chars = Array.from(s);
  return chars.length > max ? chars.slice(0, max - 1).join('') + '…' : s;
}

/** Show a path under the home folder as ~/… */
export function tildify(path: string, home: string | null | undefined): string {
  if (!home || !path) return path;
  const h = home.endsWith('/') ? home.slice(0, -1) : home;
  if (path === h) return '~';
  return path.startsWith(h + '/') ? '~' + path.slice(h.length) : path;
}

/** The last part of a path. */
export function baseName(path: string): string {
  const parts = path.split('/').filter(Boolean);
  return parts.at(-1) ?? '/';
}

/** Decode base64 into bytes. */
export function b64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function pad(n: number): string {
  return String(n).padStart(2, '0');
}

/** "14:03:22" for a Date. */
export function clock(d: Date): string {
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

/** "2026-12-09 14:03" for Unix seconds. */
export function stamp(secs: number): string {
  const d = new Date(secs * 1000);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** The most characters of a worktree slug (SPEC 10.5). */
export const MAX_SLUG = 40;
const SLUG = /^[a-z0-9](?:[a-z0-9-]{0,38}[a-z0-9])?$/;

/** A branch slug from a title: lowercase ASCII letters, digits and `-`, at most 40 characters. */
export function slugify(title: string): string {
  return title
    .normalize('NFKD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+/, '')
    .slice(0, MAX_SLUG)
    .replace(/-+$/, '');
}

/** True when `slug` is a slug that `slugify` could make. */
export function isSlug(slug: string): boolean {
  return SLUG.test(slug);
}

/** "12.4 MB" for a byte count. */
export function sizeText(bytes: number): string {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let n = bytes;
  let i = 0;
  while (n >= 1000 && i < units.length - 1) {
    n /= 1000;
    i += 1;
  }
  return i === 0 ? `${n} ${units[i]}` : `${n < 10 ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}

/** Show an argv the way a shell would read it: words with spaces or quotes are single-quoted. */
export function argvText(argv: readonly string[]): string {
  return argv.map((a) => (/^[\w@%+=:,./-]+$/.test(a) ? a : `'${a.replace(/'/g, `'\\''`)}'`)).join(' ');
}
