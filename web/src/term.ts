// A live terminal: xterm.js attached through the app core to a pane
// (term_open) or to a fixed command on the host in the settings
// (host_terminal), then term_write, term_resize and term_close. Each terminal
// picks its own font size from its box (sizing.ts) and sizes its grid again
// on every resize, from the cell measured at that font size.

import type { ITheme, Terminal } from '@xterm/xterm';
import { BASE_FONT, fontFor, type Cell } from './sizing.ts';
import { errorText, invoke, termChannel } from './bridge.ts';
import { COPY_WAIT_MS, LEAVE_SCROLLBACK, copiedWords, inputKind, osc52Text } from './clipboard.ts';
import { h } from './dom.ts';
import { b64ToBytes, cleanLine } from './text.ts';
import type { HostPreset, NoticeLevel, PaneId, TermId, TermMessage } from './types.ts';
import { parseNull, parseTermId, parseTermMessage } from './wire.ts';

export const FONT_FAMILY = 'ui-monospace, "SF Mono", Menlo, "DejaVu Sans Mono", "Liberation Mono", monospace';
/** The scroll bar width xterm keeps free when it cannot measure one (overlay scroll bars). */
const SCROLLBAR_W = 15;
/** Tell tmux a new size only after it holds this long, so a divider drag does not flood it. */
const RESIZE_WAIT_MS = 50;
/** How long "Copied" stays on the terminal. */
const NOTE_MS = 1800;
// xterm and tmux cope with tiny terminals, but not with an empty one.
const MIN_COLS = 2;
const MIN_ROWS = 1;

// A muted 16-color palette built from the theme tokens.
const THEME: ITheme = {
  background: '#111315',
  foreground: '#d3d6da',
  cursor: '#8f99a3',
  cursorAccent: '#111315',
  selectionBackground: 'rgba(143, 153, 163, 0.28)',
  black: '#1d2024',
  red: '#b06f68',
  green: '#7f9a86',
  yellow: '#b39561',
  blue: '#7f8fa3',
  magenta: '#8a84a3',
  cyan: '#7f9a9c',
  white: '#a2a8af',
  brightBlack: '#5a6068',
  brightRed: '#c28a83',
  brightGreen: '#97ae9c',
  brightYellow: '#c6ab7c',
  brightBlue: '#99a7b8',
  brightMagenta: '#a39eb8',
  brightCyan: '#98b0b1',
  brightWhite: '#d3d6da',
};

/** The 12 px cell of the terminal font, measured the way xterm does. Waits until the page's fonts are settled. */
export async function measureCell(): Promise<Cell> {
  await document.fonts.ready;
  return cellAt(BASE_FONT);
}

const cells = new Map<number, Cell>();

/** The cell of the terminal font at one size, measured once: 32 glyphs wide, the line height rounded up. */
function cellAt(fontSize: number): Cell {
  const known = cells.get(fontSize);
  if (known) return known;
  const probe = document.createElement('span');
  probe.className = 'cell-probe';
  probe.style.fontSize = `${fontSize}px`;
  probe.textContent = 'W'.repeat(32);
  document.body.append(probe);
  const r = probe.getBoundingClientRect();
  probe.remove();
  const cell = { w: r.width / 32, h: Math.ceil(r.height) };
  if (cell.w > 0 && cell.h > 0) cells.set(fontSize, cell);
  return cell;
}

/** How a terminal attach ended: the exit code of `deck attach` (null when stopped), or the error when it never started. */
export type AttachEnd = { code: number | null } | { error: string };

/**
 * What a terminal shows: a pane, a fixed command run over ssh on the host in
 * the settings (where you can type a sudo password), or a login shell on this
 * laptop that lives as long as the app. `restored`: the window brought the
 * terminal back from its last run, so the shell is a new one.
 */
export type TermSource = { kind: 'pane'; pane: PaneId } | { kind: 'host'; preset: HostPreset } | { kind: 'local'; restored: boolean };

/** The first line of a laptop terminal the window brought back from its last run. */
const RESTORED_NOTE = '\x1b[2mThis is a new shell. The one before it ended when the app closed.\x1b[0m\r\n';

export interface LiveTermEvents {
  /** You typed into the terminal. */
  onInput(): void;
  /** The attach ended: keys go nowhere now and the last screen stays. */
  onEnd(reason: AttachEnd): void;
  /** A channel message did not parse and was dropped. */
  onBadMessage(error: unknown): void;
}

export class LiveTerm {
  readonly term: Terminal;
  private readonly resize: ResizeObserver;
  private id: TermId | null = null;
  private closed = false;
  private ended = false;
  /** Input not sent yet. Runs of the same kind merge into one write. */
  private pending: { data: string; binary: boolean }[] = [];
  private writing = false;
  private layoutQueued = false;
  private sizeTimer: number | undefined;
  /** The size tmux last heard. */
  private sent = { cols: 0, rows: 0 };
  private readonly source: TermSource;
  private readonly host: HTMLElement;
  private readonly cell: Cell;
  private readonly events: LiveTermEvents;
  /** When you last pressed a key or a mouse button here: a copy counts only right after it. */
  private usedAt = Number.NEGATIVE_INFINITY;
  private pressed = false;
  /** You scrolled or selected with the mouse, so tmux may show its scrollback. */
  private mayScroll = false;
  private readonly note = h('div', { class: 'term-note', attrs: { role: 'status' } });
  private noteTimer: number | undefined;
  /** Takes the listeners away on dispose. */
  private readonly gone = new AbortController();

  constructor(source: TermSource, host: HTMLElement, cellAt12: Cell, events: LiveTermEvents) {
    this.source = source;
    this.host = host;
    this.cell = cellAt12;
    this.events = events;
    const Xterm = window.Terminal;
    if (!Xterm) throw new Error('the xterm script did not load');
    this.term = new Xterm({
      fontFamily: FONT_FAMILY,
      fontSize: this.grid().fontSize,
      lineHeight: 1,
      theme: THEME,
      cursorBlink: false,
      scrollback: 5000,
      macOptionIsMeta: true,
      // tmux takes the mouse; Option (Shift on Linux) selects in the window instead.
      macOptionClickForcesSelection: true,
      drawBoldTextInBrightColors: false,
    });
    this.term.open(host);
    if (source.kind === 'local' && source.restored) this.term.write(RESTORED_NOTE);
    this.layout();
    this.term.onData((d) => this.send(this.toLiveScreen(d)));
    // onBinary holds one byte per character (mouse reports outside UTF-8).
    this.term.onBinary((d) => this.send(d, true));
    this.term.parser.registerOscHandler(52, (data) => {
      const text = osc52Text(data);
      if (text && performance.now() - this.usedAt < COPY_WAIT_MS) void this.copy(text);
      return true;
    });
    this.watchUse();
    this.resize = new ResizeObserver(() => this.queueLayout());
    this.resize.observe(host);
    void this.attach();
  }

  /** Note your own keys and clicks here, and copy what you select in the window itself. */
  private watchUse(): void {
    const opts = { capture: true, signal: this.gone.signal };
    this.host.addEventListener('keydown', () => (this.usedAt = performance.now()), opts);
    this.host.addEventListener('wheel', () => (this.mayScroll = true), { ...opts, passive: true });
    this.host.addEventListener('pointerdown', () => (this.pressed = true), opts);
    // A selection can end outside the terminal.
    document.addEventListener(
      'pointerup',
      (e) => {
        if (!this.pressed) return;
        this.pressed = false;
        this.mayScroll = true;
        this.usedAt = performance.now();
        // xterm ends its own selection on `mouseup`, which comes next.
        if (e.button === 0) {
          window.setTimeout(() => {
            const text = this.closed ? '' : this.term.getSelection();
            if (text) void this.copy(text);
          });
        }
      },
      opts,
    );
  }

  /** Text you type after a scroll or a selection goes to the live screen, as in any terminal. */
  private toLiveScreen(data: string): string {
    const kind = inputKind(data);
    if (!this.mayScroll || kind === 'report') return data;
    // Another key first means you use tmux's scrollback by its keys.
    this.mayScroll = false;
    return kind === 'text' && this.source.kind === 'pane' ? LEAVE_SCROLLBACK + data : data;
  }

  /** The app core writes the clipboard: the webview may do so only while it handles a click. */
  private async copy(text: string): Promise<void> {
    try {
      parseNull(await invoke('clipboard_write', { text }), 'clipboard write');
      this.say(copiedWords(text));
    } catch (e) {
      this.say(`Could not copy: ${cleanLine(errorText(e), 120)}`, 'error');
    }
  }

  /** A short note in the corner of the terminal. */
  private say(text: string, level: NoticeLevel = 'info'): void {
    if (this.closed) return;
    this.note.textContent = text;
    this.note.dataset['level'] = level;
    this.host.append(this.note);
    window.clearTimeout(this.noteTimer);
    this.noteTimer = window.setTimeout(() => this.note.remove(), NOTE_MS);
  }

  /** The font size and grid for the box the terminal has now. */
  private grid(): { fontSize: number; cols: number; rows: number } {
    const width = this.host.clientWidth - SCROLLBAR_W;
    const height = this.host.clientHeight;
    const { fontSize } = fontFor({ width, height, cellAt12: this.cell });
    const cell = cellAt(fontSize);
    if (!(cell.w > 0 && cell.h > 0)) return { fontSize, cols: MIN_COLS, rows: MIN_ROWS };
    return {
      fontSize,
      cols: Math.max(MIN_COLS, Math.floor(width / cell.w)),
      rows: Math.max(MIN_ROWS, Math.floor(height / cell.h)),
    };
  }

  /** Set the font and grid for the box now. */
  private layout(): void {
    const { fontSize, cols, rows } = this.grid();
    if (this.term.options.fontSize !== fontSize) this.term.options.fontSize = fontSize;
    if (cols !== this.term.cols || rows !== this.term.rows) this.term.resize(cols, rows);
  }

  private async attach(): Promise<void> {
    const { cols, rows } = this.term;
    try {
      const ch = termChannel((m) => this.onMessage(m));
      const id = parseTermId(await this.open(ch, cols, rows));
      if (this.closed) {
        void invoke('term_close', { term: id }).catch(() => {});
        return;
      }
      this.id = id;
      this.sent = { cols, rows };
      // The tile may have changed size while the attach started.
      this.sendSize();
      this.flush();
    } catch (e) {
      if (!this.closed) this.end({ error: errorText(e) });
    }
  }

  private open(onData: TauriChannel, cols: number, rows: number): Promise<unknown> {
    const s = this.source;
    switch (s.kind) {
      case 'pane':
        return invoke('term_open', { pane: s.pane, cols, rows, onData });
      case 'host':
        return invoke('host_terminal', { preset: s.preset, cols, rows, onData });
      case 'local':
        return invoke('local_terminal', { cols, rows, onData });
      default: {
        const _exhaustive: never = s;
        return _exhaustive;
      }
    }
  }

  private onMessage(raw: unknown): void {
    if (this.closed) return;
    let m: TermMessage;
    try {
      m = parseTermMessage(raw);
    } catch (e) {
      this.events.onBadMessage(e);
      return;
    }
    switch (m.type) {
      case 'data':
        this.term.write(b64ToBytes(m.b64));
        break;
      case 'exit':
        this.end({ code: m.code });
        break;
      default: {
        const _exhaustive: never = m;
        void _exhaustive;
      }
    }
  }

  /** Send keys. Writes go one at a time, so they reach the pane in order. */
  send(data: string, binary = false): void {
    if (this.closed || this.ended) return;
    this.events.onInput();
    const last = this.pending[this.pending.length - 1];
    if (last && last.binary === binary) last.data += data;
    else this.pending.push({ data, binary });
    this.flush();
  }

  private flush(): void {
    if (this.writing || this.id === null) return;
    const next = this.pending.shift();
    if (!next) return;
    this.writing = true;
    const write = { term: this.id, data: next.data };
    invoke('term_write', next.binary ? { ...write, binary: true } : write)
      .catch(() => {})
      .finally(() => {
        this.writing = false;
        this.flush();
      });
  }

  private end(reason: AttachEnd): void {
    this.ended = true;
    this.id = null;
    this.pending = [];
    window.clearTimeout(this.sizeTimer);
    this.events.onEnd(reason);
  }

  private queueLayout(): void {
    if (this.layoutQueued) return;
    this.layoutQueued = true;
    requestAnimationFrame(() => {
      this.layoutQueued = false;
      if (!this.closed) this.relayout();
    });
  }

  /** Size the grid for the new box now; tmux hears the size once it holds. */
  private relayout(): void {
    if (!this.host.clientWidth || !this.host.clientHeight) return;
    this.layout();
    if (this.id === null) return;
    window.clearTimeout(this.sizeTimer);
    this.sizeTimer = window.setTimeout(() => this.sendSize(), RESIZE_WAIT_MS);
  }

  private sendSize(): void {
    const { cols, rows } = this.term;
    if (this.id === null || (cols === this.sent.cols && rows === this.sent.rows)) return;
    this.sent = { cols, rows };
    void invoke('term_resize', { term: this.id, cols, rows }).catch(() => {});
  }

  focus(): void {
    this.term.focus();
  }

  dispose(): void {
    if (this.closed) return;
    this.closed = true;
    this.gone.abort();
    window.clearTimeout(this.noteTimer);
    this.resize.disconnect();
    window.clearTimeout(this.sizeTimer);
    if (this.id !== null) void invoke('term_close', { term: this.id }).catch(() => {});
    this.id = null;
    this.term.dispose();
  }
}
