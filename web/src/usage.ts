// The usage panel on the Schedules tab (SPEC 11.7): the quota windows of each
// harness with a usage command, how much is left and when each one resets.
// A harness signed in to several accounts shows each account's windows under
// its name.

import { deckCall, errorText } from './bridge.ts';
import { fill, h } from './dom.ts';
import type { Store } from './store.ts';
import { dayTime, relTime } from './taskdata.ts';
import { cleanLine, stamp } from './text.ts';
import type { UsageReport, UsageWindowInfo } from './types.ts';
import { parseUsageReport } from './wire.ts';

export interface UsageHost {
  readonly store: Store;
  readonly linked: boolean;
  harnessName(id: string): string;
  refresh(): void;
}

/** Below this share left a bar shows as low, below the next as middle. */
const LOW = 20;
const MID = 50;

export class UsagePanel {
  private readonly el: HTMLElement;
  private readonly host: UsageHost;
  /** Harnesses with a refresh on the way. */
  private readonly busy = new Set<string>();
  /** The last failed refresh of each harness. */
  private readonly failed = new Map<string, string>();
  private sig = '';

  constructor(el: HTMLElement, host: UsageHost) {
    this.el = el;
    this.host = host;
  }

  render(now: number): void {
    const reports = [...this.host.store.usage.values()].sort((a, b) => a.harness.localeCompare(b.harness));
    const sig = JSON.stringify([reports, [...this.busy], [...this.failed], this.host.linked, Math.floor(now / 60)]);
    if (sig === this.sig) return;
    this.sig = sig;
    fill(
      this.el,
      h('div', { class: 'panel-head' }, h('span', { class: 'micro', text: 'Usage left' })),
      h(
        'div',
        { class: 'usage-body' },
        reports.length === 0
          ? h('p', { class: 'usage-none', text: 'No harness reports its usage.', title: 'A harness needs a usage command in its manifest.' })
          : reports.map((r) => this.report(r, now)),
      ),
    );
  }

  private report(r: UsageReport, now: number): HTMLElement {
    const busy = this.busy.has(r.harness);
    const failed = this.failed.get(r.harness);
    return h(
      'section',
      { class: 'usage-card' },
      h(
        'div',
        { class: 'usage-head' },
        h('span', { class: 'usage-name', text: cleanLine(this.host.harnessName(r.harness), 60) }),
        h('span', { class: 'usage-read', text: `read ${relTime(r.read_at, now)}`, title: `Read at ${stamp(r.read_at)}` }),
        h('button', {
          class: 'icon-btn usage-refresh',
          text: busy ? '…' : '↻',
          title: 'Read the usage now',
          attrs: { type: 'button', 'aria-label': 'Refresh', disabled: busy || !this.host.linked },
          on: { click: () => void this.refreshOne(r.harness) },
        }),
      ),
      // "Not installed" and "signed out" are states to know about, not failures.
      r.error ? h('p', { class: r.state ? 'usage-note' : 'usage-error', text: cleanLine(r.error, 300) }) : null,
      failed ? h('p', { class: 'usage-error', text: failed }) : null,
      r.windows.length === 0 && !r.error && !r.accounts_without_usage
        ? h('p', { class: 'usage-none', text: 'The last read had no quota windows.' })
        : null,
      this.accounts(r, now),
    );
  }

  /** The windows, each account's under its name, then the accounts that gave no numbers. */
  private accounts(r: UsageReport, now: number): HTMLElement[] {
    const out: HTMLElement[] = [];
    r.windows.forEach((w, i) => {
      if (w.account !== undefined && w.account !== r.windows[i - 1]?.account) out.push(this.account(w.account));
      out.push(this.window(w, now));
    });
    for (const a of r.accounts_without_usage ?? []) {
      out.push(this.account(a), h('p', { class: 'usage-note', text: 'No usage numbers came back for this account.' }));
    }
    return out;
  }

  private account(name: string): HTMLElement {
    const text = cleanLine(name, 120);
    return h('div', { class: 'usage-account', text, title: text });
  }

  private window(w: UsageWindowInfo, now: number): HTMLElement {
    const pct = w.remaining_percent === undefined ? undefined : Math.min(100, w.remaining_percent);
    const level = pct === undefined ? 'unknown' : pct < LOW ? 'low' : pct < MID ? 'mid' : 'high';
    const name = cleanLine(w.name, 60);
    const fillEl = h('span', { class: 'ubar-fill' });
    fillEl.style.width = `${pct ?? 0}%`;
    return h(
      'div',
      { class: 'uwin', data: { level } },
      h(
        'div',
        { class: 'uwin-top' },
        h('span', { class: 'uwin-name', text: name }),
        h('span', { class: 'uwin-pct', text: pct === undefined ? 'unknown' : `${pct} % left` }),
      ),
      h(
        'div',
        {
          class: 'ubar',
          attrs: {
            role: 'meter',
            'aria-label': `${name}: ${pct === undefined ? 'unknown' : `${pct} % left`}`,
            'aria-valuemin': 0,
            'aria-valuemax': 100,
            'aria-valuenow': pct,
          },
        },
        fillEl,
      ),
      h('div', {
        class: 'uwin-reset',
        text: w.resets_at === undefined ? 'reset time unknown' : `resets ${relTime(w.resets_at, now)} · ${dayTime(w.resets_at, now)}`,
      }),
    );
  }

  private async refreshOne(harness: string): Promise<void> {
    if (this.busy.has(harness)) return;
    this.busy.add(harness);
    this.host.refresh();
    try {
      const report = parseUsageReport(await deckCall({ cmd: 'usage_refresh', args: { harness } }));
      this.host.store.usage.set(report.harness, report);
      this.failed.delete(harness);
    } catch (e) {
      this.failed.set(harness, `Could not read the usage: ${cleanLine(errorText(e), 300)}`);
    } finally {
      this.busy.delete(harness);
      this.host.refresh();
    }
  }
}
