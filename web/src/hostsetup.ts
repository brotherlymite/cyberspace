// The host setup checklist (SPEC 19): how far each step is, which step comes
// next, and what "Install all missing" installs. Plain logic over the host
// test and `host_tools`, so tests run it without a window.

import type { HostReport, PackageManager, ToolInfo } from './types.ts';

/** The checklist steps, in the order you take them. */
export const SETUP_STEPS = ['basics', 'deck', 'service', 'harnesses', 'runtimes', 'optional'] as const;
export type SetupStep = (typeof SETUP_STEPS)[number];

/** How far a step is: done, to do, needs a look, or not needed. */
export type StepState = 'done' | 'todo' | 'warn' | 'skip';

/** What the checklist reads. */
export interface SetupFacts {
  /** The deck runs on a VPS; false in local mode. */
  remote: boolean;
  /** The last host test, when it ran with the host fields as they are now. */
  report: HostReport | null;
  /** This app's version: the deck on the host should be the same. */
  appVersion: string | null;
  /** The service is installed: the host test or an install in this session says so. */
  service: boolean;
  /** The link to deckd is up. */
  linked: boolean;
  /** `host_tools`, or null until it loads. */
  tools: readonly ToolInfo[] | null;
}

/** The tools of each step: system basics are the required system tools, optional the rest. */
export interface ToolGroups {
  basics: ToolInfo[];
  harnesses: ToolInfo[];
  runtimes: ToolInfo[];
  optional: ToolInfo[];
}

export function groupTools(tools: readonly ToolInfo[]): ToolGroups {
  const g: ToolGroups = { basics: [], harnesses: [], runtimes: [], optional: [] };
  for (const t of tools) {
    switch (t.kind) {
      case 'system':
        (t.required ? g.basics : g.optional).push(t);
        break;
      case 'harness':
        g.harnesses.push(t);
        break;
      case 'runtime':
        g.runtimes.push(t);
        break;
      default: {
        const _exhaustive: never = t.kind;
        void _exhaustive;
      }
    }
  }
  return g;
}

/** True when the tool is missing and the deck can install it with one click: its script, or sudo in a pane. */
export function canInstall(tool: ToolInfo): boolean {
  return !tool.found && tool.install !== undefined && tool.install.kind !== 'manual';
}

/** The harnesses "Install all missing" installs, in list order. */
export function installAllCovers(tools: readonly ToolInfo[]): ToolInfo[] {
  return tools.filter((t) => t.kind === 'harness' && canInstall(t));
}

/** Runtimes a project needs that the host does not have. */
export function neededRuntimes(tools: readonly ToolInfo[]): ToolInfo[] {
  return tools.filter((t) => t.kind === 'runtime' && !t.found && t.needed_by.length > 0);
}

/** What the System basics terminal runs on the host, as you would type it. */
export function basicsCommand(pm: PackageManager): string {
  switch (pm) {
    case 'apt':
      return 'sudo apt-get update && sudo apt-get install -y tmux curl';
    case 'dnf':
    case 'yum':
      return `sudo ${pm} install -y tmux curl`;
    case 'apk':
      return 'sudo apk add tmux curl';
    default: {
      const _exhaustive: never = pm;
      return _exhaustive;
    }
  }
}

function basicsState(f: SetupFacts): StepState {
  if (f.tools) return groupTools(f.tools).basics.every((t) => t.found) ? 'done' : 'todo';
  const r = f.report;
  // Before deck runs, only the host test can tell, and it reads tmux alone.
  if (!f.remote || !r?.ok || !r.tmux_version) return 'todo';
  return r.reason ? 'warn' : 'done';
}

function deckState(f: SetupFacts): StepState {
  if (!f.remote) return 'skip';
  const r = f.report;
  if (r?.ok) {
    if (!r.deck_version) return 'todo';
    return f.appVersion !== null && r.deck_version !== f.appVersion ? 'warn' : 'done';
  }
  // The link checks that deckd is this app's build.
  return f.linked ? 'done' : 'todo';
}

function serviceState(f: SetupFacts): StepState {
  if (!f.remote) return 'skip';
  const os = f.report?.ok ? f.report.os : undefined;
  if (os !== undefined && os !== 'Linux') return 'skip';
  return f.service ? 'done' : 'todo';
}

/** The state of each step. */
export function stepStates(f: SetupFacts): Record<SetupStep, StepState> {
  const tools = f.tools;
  const groups = tools ? groupTools(tools) : null;
  return {
    basics: basicsState(f),
    deck: deckState(f),
    service: serviceState(f),
    harnesses: groups ? (groups.harnesses.some((t) => t.found) ? 'done' : 'todo') : 'todo',
    runtimes: tools ? (neededRuntimes(tools).length ? 'todo' : 'done') : 'todo',
    // Optional tools are never a step you must take.
    optional: groups && groups.optional.every((t) => t.found) ? 'done' : 'skip',
  };
}

/** The first step still to do, or null when the host is ready. */
export function nextStep(states: Record<SetupStep, StepState>): SetupStep | null {
  return SETUP_STEPS.find((s) => states[s] === 'todo' || states[s] === 'warn') ?? null;
}
