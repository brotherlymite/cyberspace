// Small marks for sync state and project stages (SPEC 9.8, 10.2).
// Each badge has a shape as well as a color; both come from CSS.

import { h } from './dom.ts';
import { STAGE_LABELS, stageSteps } from './stages.ts';
import { STAGE_WORDS, syncWord } from './store.ts';
import { cleanLine } from './text.ts';
import type { ProjectStage, StageEvent, SyncReport } from './types.ts';

/** A sync badge: its mark and its word. */
export function syncBadge(r: SyncReport): HTMLSpanElement {
  const word = syncWord(r);
  const title = r.message ? `Sync: ${word}. ${cleanLine(r.message, 300)}` : `Sync: ${word}`;
  return h(
    'span',
    { class: 'sync-badge', data: { badge: r.badge }, title },
    h('span', { class: 'sync-mark', attrs: { 'aria-hidden': 'true' } }),
    h('span', { class: 'sync-word', text: word }),
  );
}

/** A project's stage as a small chip. */
export function stageChip(stage: ProjectStage): HTMLSpanElement {
  return h('span', { class: 'stage-chip', data: { stage }, text: STAGE_WORDS[stage] });
}

/** The rows of the workspace stage list (SPEC 10.3) for the events of one start. */
export function stageRows(events: readonly StageEvent[], remote: boolean): HTMLLIElement[] {
  return stageSteps(events, remote).map((s) =>
    h(
      'li',
      { class: 'ws-stage', data: { state: s.state } },
      h('span', { class: 'ws-mark', attrs: { 'aria-hidden': 'true' } }),
      h('span', { class: 'ws-name', text: STAGE_LABELS[s.stage][remote ? 'remote' : 'local'] }),
      h('span', { class: 'ws-detail', text: cleanLine(s.detail, 200) }),
    ),
  );
}
