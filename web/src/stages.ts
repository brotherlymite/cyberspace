// The workspace stages of SPEC 10.3 as a list to show while `workspace_start`
// runs, made from its `workspace_stage` events. Pure, so it is tested alone.

import type { StageEvent, WorkspaceStage } from './types.ts';

/** The stages in order; local mode has no sync. */
const REMOTE_STAGES = ['laptop', 'workdir', 'sync', 'ready'] as const satisfies readonly WorkspaceStage[];
const LOCAL_STAGES: readonly StepStage[] = ['laptop', 'workdir', 'ready'];

export type StepStage = (typeof REMOTE_STAGES)[number];

export const STAGE_LABELS: Record<StepStage, { remote: string; local: string }> = {
  laptop: { remote: 'Laptop folder', local: 'Folder' },
  workdir: { remote: 'Host workdir', local: 'Workdir' },
  sync: { remote: 'Sync', local: 'Sync' },
  ready: { remote: 'Ready', local: 'Ready' },
};

/** One row of the stage list. */
export interface StageStep {
  stage: StepStage;
  state: 'done' | 'active' | 'failed' | 'pending';
  /** Untrusted. */
  detail: string;
}

/**
 * The rows of the stage list from the events of one start: stages before the
 * last one seen are done, and an error marks the last one seen as failed.
 */
export function stageSteps(events: readonly StageEvent[], remote: boolean): StageStep[] {
  const seen = new Map<WorkspaceStage, string>();
  let last: StepStage | null = null;
  let failed: string | null = null;
  for (const e of events) {
    if (e.stage === 'error') {
      failed = e.detail;
    } else {
      seen.set(e.stage, e.detail);
      last = e.stage;
      failed = null;
    }
  }
  const order: readonly StepStage[] = remote ? REMOTE_STAGES : LOCAL_STAGES;
  const at = last ? order.indexOf(last) : -1;
  return order.map((stage, i): StageStep => {
    const detail = seen.get(stage) ?? '';
    if (i < at) return { stage, state: 'done', detail };
    if (i === at) {
      if (failed !== null) return { stage, state: 'failed', detail: failed || detail };
      return { stage, state: stage === 'ready' ? 'done' : 'active', detail };
    }
    if (at === -1 && i === 0) return failed !== null ? { stage, state: 'failed', detail: failed } : { stage, state: 'active', detail: '' };
    return { stage, state: 'pending', detail: '' };
  });
}
