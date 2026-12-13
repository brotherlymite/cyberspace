// The launcher (SPEC 10.2, 10.3, 10.4): pick a project, a place, a program
// and a title, then start. Projects come first with their stage; a repo that
// is not a project yet offers "Add project". Start runs the workspace stages
// in the app core and shows their progress, then opens the pane in the workdir.

import { stageChip, stageRows } from './badges.ts';
import { deckCall, errorText, invoke } from './bridge.ts';
import type { Activity } from './dock.ts';
import { byId, fill, h } from './dom.ts';
import { fuzzyFilter } from './fuzzy.ts';
import { folderNotice, scanRepos, type FolderChange } from './repos.ts';
import { fold, tip } from './ui.ts';
import type { Store } from './store.ts';
import { baseName, cleanLine, isSlug, MAX_SLUG, sizeText, slugify, tildify } from './text.ts';
import type {
  HarnessInfo,
  PaneInfo,
  Place,
  ProjectId,
  ProjectInfo,
  ProjectProgress,
  RepoInfo,
  RepoStatus,
  Request,
  StageEvent,
  WorkspaceInfo,
} from './types.ts';
import {
  opt,
  parseHarnessList,
  parsePaneInfo,
  parsePermission,
  parseProjectInfo,
  parseRepoStatus,
  parseWorkspaceInfo,
} from './wire.ts';

/** The one fixed shell command the window sends: your login shell. */
export const SHELL_ARGV = ['/bin/sh', '-c', 'exec "${SHELL:-/bin/sh}" -l'];

export function shellRequest(shell: { title: string; cwd: string; workspace?: string | undefined }): Request {
  const { title, cwd, workspace } = shell;
  return { cmd: 'pane_open', args: { kind: 'shell', title, cwd, argv: SHELL_ARGV, env: {}, ...opt('workspace', workspace) } };
}

const MAX_LIST = 60;
const SHELL = 'shell';
/** The harness the launcher picks when it is installed. */
const DEFAULT_HARNESS = 'omp';

type PlaceKind = Place['kind'];

/** One line of the project list: a project (with its repo when the scan found it) or a plain repo. */
interface Entry {
  name: string;
  path: string;
  project: ProjectInfo | null;
  repo: RepoInfo | null;
}

export interface LauncherHost {
  readonly home: string | null;
  readonly linked: boolean;
  /** True in remote mode: panes run on the host. */
  readonly remote: boolean;
  readonly store: Store;
  changeRepoFolders(action: FolderChange): Promise<boolean>;
  started(pane: PaneInfo): void;
  /** Show the preflight of a repo; resolves to the project once you add it. */
  addProject(repo: string): Promise<ProjectInfo | null>;
  log(entry: Activity): void;
}

export class Launcher {
  private readonly dialog = byId('launcher', HTMLDialogElement);
  private readonly form = byId('launcher-form', HTMLFormElement);
  private readonly query = byId('repo-q', HTMLInputElement);
  private readonly list = byId('repo-list', HTMLUListElement);
  private readonly repoNote = byId('repo-note');
  private readonly pick = byId('repo-pick', HTMLButtonElement);
  private readonly projBox = byId('proj-box');
  private readonly steps = byId('launch-steps');
  private readonly placeCurrent = byId('place-current');
  private readonly placeWorktree = byId('place-worktree');
  private readonly placeExisting = byId('place-existing');
  private readonly worktreeOpts = byId('worktree-opts');
  private readonly existingOpts = byId('existing-opts');
  private readonly from = byId('wt-from', HTMLSelectElement);
  private readonly slug = byId('wt-slug', HTMLInputElement);
  private readonly bring = byId('wt-bring', HTMLInputElement);
  private readonly existing = byId('wt-existing', HTMLSelectElement);
  private readonly placeNote = byId('place-note');
  private readonly program = byId('program', HTMLSelectElement);
  private readonly programNote = byId('program-note');
  private readonly agentOpts = byId('agent-opts');
  private readonly model = byId('model', HTMLInputElement);
  private readonly modelList = byId('model-list', HTMLDataListElement);
  private readonly permission = byId('permission', HTMLSelectElement);
  private readonly effortField = byId('effort-field');
  private readonly effort = byId('effort', HTMLSelectElement);
  private readonly title = byId('ltitle', HTMLInputElement);
  private readonly stagesEl = byId('ws-stages');
  private readonly error = byId('launcher-error');
  private readonly start = byId('launcher-start', HTMLButtonElement);

  private repos: RepoInfo[] = [];
  private shown: Entry[] = [];
  /** The path of the picked entry; entries are made again on each draw. */
  private selected: string | null = null;
  private status: RepoStatus | null = null;
  private harnesses: HarnessInfo[] = [];
  private titleEdited = false;
  private slugEdited = false;
  private placeTouched = false;
  /** Why a new worktree was picked for you, shown after the branch. */
  private placeWhy = '';
  private busy = false;
  private listSig = '';
  private boxSig = '';
  /** The project a start runs for, and the stage events it got. */
  private starting: ProjectId | null = null;
  private events: StageEvent[] = [];
  /** Bytes of each project's seed sent so far, while it seeds. */
  private readonly sent = new Map<ProjectId, number>();
  /** Projects whose stages you asked to cancel, until the answer comes. */
  private readonly cancelling = new Set<ProjectId>();
  private readonly host: LauncherHost;

  constructor(host: LauncherHost) {
    this.host = host;
    this.pick.addEventListener('click', () => void this.pickFolders());
    this.query.addEventListener('input', () => this.filter());
    this.query.addEventListener('keydown', (e) => this.onQueryKey(e));
    for (const r of this.placeRadios()) {
      r.addEventListener('change', () => {
        this.placeTouched = true;
        this.placeWhy = '';
        this.drawPlace();
        this.prefillTitle();
      });
    }
    this.from.addEventListener('change', () => this.drawPlace());
    this.slug.addEventListener('input', () => {
      this.slugEdited = true;
    });
    this.program.addEventListener('change', () => this.onProgram());
    this.title.addEventListener('input', () => {
      this.titleEdited = true;
      this.prefillSlug();
    });
    this.form.addEventListener('submit', (e) => {
      e.preventDefault();
      void this.submit();
    });
    this.dialog.addEventListener('cancel', (e) => {
      // A start in progress keeps the dialog, so its progress and result stay in view.
      if (this.busy) e.preventDefault();
    });
    byId('launcher-cancel').addEventListener('click', () => this.close());
    byId('launcher-close').addEventListener('click', () => this.close());
  }

  get isOpen(): boolean {
    return this.dialog.open;
  }

  open(): void {
    if (this.dialog.open || !this.host.linked) return;
    byId('launcher-title').textContent = this.host.remote ? 'Start an agent on the VPS' : 'Start a local agent';
    this.error.textContent = '';
    this.query.value = '';
    this.titleEdited = false;
    this.slugEdited = false;
    this.events = [];
    this.starting = null;
    this.selected = null;
    this.drawStages();
    this.dialog.showModal();
    this.query.focus();
    this.filter();
    void this.loadRepos();
    void this.loadHarnesses();
  }

  private close(): void {
    if (!this.busy) this.dialog.close();
  }

  /** Draw again after the projects or workspaces changed. */
  render(): void {
    if (!this.dialog.open) return;
    this.filter();
  }

  /** A `workspace_stage` event from the app core. */
  onStage(e: StageEvent): void {
    if (this.starting !== e.project) return;
    this.events.push(e);
    this.drawStages();
  }

  /** A `project_progress` event: how much of the seed went to the host. */
  onProgress(e: ProjectProgress): void {
    this.sent.set(e.project, e.sent);
    if (this.dialog.open && this.entry()?.project?.id === e.project) this.drawProject();
  }

  private placeRadios(): HTMLInputElement[] {
    return [...this.form.querySelectorAll('input[name="place"]')].filter((el) => el instanceof HTMLInputElement);
  }

  private get placeKind(): PlaceKind {
    const v = this.placeRadios().find((r) => r.checked)?.value;
    return v === 'new_worktree' || v === 'existing' ? v : 'current';
  }

  private setPlace(kind: PlaceKind): void {
    for (const r of this.placeRadios()) r.checked = r.value === kind;
  }

  /** Never put results from an old folder list back after a change. */
  foldersChanged(): void {
    this.repos = [];
    if (this.dialog.open) {
      this.query.value = '';
      this.filter();
      void this.loadRepos();
    }
  }

  private async pickFolders(): Promise<void> {
    if (this.busy) return;
    this.pick.disabled = true;
    try {
      await this.host.changeRepoFolders({ kind: 'pick' });
    } catch (e) {
      this.repoNote.textContent = `Could not add the folders: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.pick.disabled = false;
    }
  }

  private async loadRepos(): Promise<void> {
    this.repoNote.textContent = 'Looking for repos…';
    try {
      const scan = await scanRepos();
      this.repos = scan.repos;
      this.repoNote.textContent = folderNotice(scan.unavailable) ||
        (this.repos.length || this.host.store.projects.size ? '' : 'No repos found. Choose a Git repo or a folder that holds your repos.');
    } catch (e) {
      this.repoNote.textContent = `Could not list repos: ${cleanLine(errorText(e), 300)}`;
    }
    this.filter();
  }

  private async loadHarnesses(): Promise<void> {
    try {
      this.harnesses = parseHarnessList(await deckCall({ cmd: 'harness_list' }));
    } catch (e) {
      this.harnesses = [];
      this.programNote.textContent = `Could not list harnesses: ${cleanLine(errorText(e), 300)}`;
    }
    const keep = this.program.value;
    // omp is the default harness when it is installed; else the first installed one.
    const installed = this.harnesses.filter((x) => x.installed);
    const firstInstalled = (installed.find((x) => x.id === DEFAULT_HARNESS) ?? installed[0])?.id ?? SHELL;
    this.program.replaceChildren(
      ...this.harnesses.map((x) =>
        h('option', {
          text: x.installed ? `${x.name}${x.version ? ` · ${cleanLine(x.version, 40)}` : ''}` : `${x.name} (not installed)`,
          attrs: { value: x.id },
        }),
      ),
      h('option', { text: 'Shell', attrs: { value: SHELL } }),
    );
    this.program.value = [...this.program.options].some((o) => o.value === keep) ? keep : firstInstalled;
    this.onProgram();
  }

  /** Projects first, by name; then the scanned repos that are not projects, most recent first. */
  private entries(): Entry[] {
    const byPath = new Map(this.repos.map((r) => [r.path, r]));
    const projects = [...this.host.store.projects.values()].sort((a, b) => a.name.localeCompare(b.name));
    const taken = new Set(projects.map((p) => p.repo));
    return [
      ...projects.map((p) => ({ name: p.name, path: p.repo, project: p, repo: byPath.get(p.repo) ?? null })),
      ...this.repos.filter((r) => !taken.has(r.path)).map((r) => ({ name: r.name, path: r.path, project: null, repo: r })),
    ];
  }

  private entry(): Entry | null {
    return this.shown.find((e) => e.path === this.selected) ?? null;
  }

  private filter(): void {
    this.shown = fuzzyFilter(this.entries(), this.query.value).slice(0, MAX_LIST);
    if (!this.busy && !this.shown.some((e) => e.path === this.selected)) this.select(this.shown[0]?.path ?? null);
    this.drawList();
    this.drawProject();
  }

  private drawList(): void {
    const sig = JSON.stringify([this.shown.map((e) => [e.path, e.name, e.project?.stage, e.repo?.branch]), this.selected]);
    if (sig === this.listSig) return;
    this.listSig = sig;
    fill(
      this.list,
      this.shown.map((e) =>
        h(
          'li',
          {
            class: e.path === this.selected ? 'repo is-selected' : 'repo',
            attrs: { role: 'option', 'aria-selected': String(e.path === this.selected) },
            on: { click: () => this.select(e.path) },
          },
          h('span', { class: 'repo-name', text: cleanLine(e.name, 80) }),
          e.project ? stageChip(e.project.stage) : h('span', { class: 'stage-chip', data: { stage: 'none' }, text: e.repo?.git === false ? 'folder' : 'repo' }),
          e.repo?.branch ? h('span', { class: 'repo-branch', text: cleanLine(e.repo.branch, 60) }) : h('span'),
          h('span', { class: 'repo-path', text: tildify(e.path, this.host.home) }),
        ),
      ),
    );
    this.list.querySelector('.is-selected')?.scrollIntoView({ block: 'nearest' });
  }

  private onQueryKey(e: KeyboardEvent): void {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    e.preventDefault();
    if (this.shown.length === 0 || this.busy) return;
    const i = this.shown.findIndex((x) => x.path === this.selected);
    const n = this.shown.length;
    this.select(this.shown[(i + (e.key === 'ArrowDown' ? 1 : -1) + n) % n]?.path ?? null);
  }

  private select(path: string | null): void {
    if (path === this.selected || this.busy) return;
    this.selected = path;
    this.status = null;
    this.placeTouched = false;
    this.placeWhy = '';
    this.slugEdited = false;
    this.error.textContent = '';
    this.events = [];
    this.drawStages();
    this.drawList();
    this.drawProject();
    if (path) void this.loadStatus(path);
  }

  /** The project box: Add project, the stage of a project that is not Ready, or nothing. */
  private drawProject(): void {
    const e = this.entry();
    const p = e?.project ?? null;
    const ready = p?.stage === 'ready';
    this.steps.hidden = !ready;
    this.start.hidden = !ready;
    const seeding = p?.stage === 'seeding';
    const sent = p && seeding ? this.sent.get(p.id) : undefined;
    const cancelling = p !== null && this.cancelling.has(p.id);
    const sig = JSON.stringify([e?.path, p, this.host.linked, sent, cancelling]);
    if (sig === this.boxSig) return;
    this.boxSig = sig;
    this.projBox.hidden = !e || ready;
    if (!e || ready) {
      if (ready) this.prefillTitle();
      return;
    }
    if (!p) {
      fill(
        this.projBox,
        h(
          'div',
          { class: 'tp-row' },
          h('span', { class: 'proj-text', text: 'Not a project yet' }),
          tip(
            this.host.remote
              ? 'Adding it checks what would sync and copies the default branch to the host. You or the agent install its dependencies there.'
              : 'Adding it checks the repo and its default branch.',
          ),
          h('button', {
            class: 'btn btn-primary btn-small',
            text: 'Add project',
            attrs: { type: 'button', disabled: !this.host.linked },
            on: { click: () => void this.addProject(e.path) },
          }),
        ),
      );
      return;
    }
    const failed = p.stage === 'error';
    const progress = sent === undefined ? '' : ` ${sizeText(sent)} sent so far.`;
    fill(
      this.projBox,
      h('p', { class: 'proj-text' }, stageChip(p.stage), failed ? ' A stage failed.' : ` Getting ready…${progress}`),
      failed && p.error ? h('p', { class: 'proj-error', text: cleanLine(p.error, 500) }) : null,
      failed
        ? h('div', { class: 'tp-row' }, h('button', {
            class: 'btn btn-small',
            text: 'Retry',
            title: 'Run the stages again from the one that failed',
            attrs: { type: 'button', disabled: !this.host.linked },
            on: { click: () => void this.retry(p) },
          }))
        : h('div', { class: 'tp-row' }, h('button', {
            class: 'btn btn-small',
            text: cancelling ? 'Cancelling…' : 'Cancel',
            title: seeding ? 'Stop copying the project to the host; Retry starts it again' : 'Stop the stages; Retry starts them again',
            attrs: { type: 'button', disabled: !this.host.linked || cancelling },
            on: { click: () => void this.cancelProject(p) },
          })),
    );
  }

  private async cancelProject(p: ProjectInfo): Promise<void> {
    this.error.textContent = '';
    this.cancelling.add(p.id);
    this.drawProject();
    try {
      this.host.store.upsertProject(parseProjectInfo(await invoke('project_cancel', { project: p.id })));
    } catch (e) {
      this.error.textContent = `Could not cancel: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.cancelling.delete(p.id);
      this.sent.delete(p.id);
    }
    this.boxSig = '';
    this.filter();
  }

  private async addProject(path: string): Promise<void> {
    const project = await this.host.addProject(path);
    if (!project) return;
    this.host.store.upsertProject(project);
    this.boxSig = '';
    this.filter();
  }

  private async retry(p: ProjectInfo): Promise<void> {
    this.error.textContent = '';
    this.sent.delete(p.id);
    try {
      this.host.store.upsertProject(parseProjectInfo(await invoke('project_retry', { project: p.id })));
    } catch (e) {
      this.error.textContent = `Could not retry: ${cleanLine(errorText(e), 300)}`;
    }
    this.boxSig = '';
    this.filter();
  }

  private async loadStatus(path: string): Promise<void> {
    this.placeNote.textContent = 'Reading git status…';
    try {
      const status = parseRepoStatus(await invoke('repo_status', { path }));
      if (this.selected !== path) return;
      this.status = status;
      const inUse = this.host.store.checkoutInUse(path, this.host.remote);
      // Only a repo with commits can make a new worktree.
      const worktree = inUse && status.kind === 'git';
      if (!this.placeTouched) this.setPlace(worktree ? 'new_worktree' : 'current');
      if (!this.placeTouched && inUse) this.placeWhy = worktree ? 'in use, so a new worktree' : 'in use by another agent';
    } catch (e) {
      if (this.selected !== path) return;
      this.placeWhy = `could not read git status: ${cleanLine(errorText(e), 300)}`;
    }
    this.drawPlace();
    this.prefillTitle();
  }

  private branch(): string | null {
    return this.status?.branch ?? this.entry()?.repo?.branch ?? null;
  }

  private drawPlace(): void {
    const e = this.entry();
    const branch = this.branch();
    const s = this.status;
    const kind = s?.kind ?? 'git';
    this.placeCurrent.textContent = kind === 'folder' ? 'The folder' : 'Current';
    const facts =
      kind === 'folder'
        ? ['not a git repo: no worktrees']
        : [branch ? cleanLine(branch, 60) : '', kind === 'no_commits' ? 'no commits yet' : '', s ? `${s.changed} changed, ${s.untracked} new` : ''];
    this.placeNote.textContent = [...facts, this.placeWhy].filter(Boolean).join(' · ');

    // New worktree: from the current branch (or commit) or the default branch.
    const keep = this.from.value;
    const froms: [string, string][] = [];
    froms.push(branch ? [branch, `${cleanLine(branch, 60)} (current)`] : ['HEAD', 'the current commit']);
    const def = e?.project?.default_branch;
    if (def && def !== branch) froms.push([def, `${cleanLine(def, 60)} (default branch)`]);
    fill(this.from, froms.map(([v, text]) => h('option', { text, attrs: { value: v } })));
    this.from.value = froms.some(([v]) => v === keep) ? keep : (froms[0]?.[0] ?? 'HEAD');
    const fromCurrent = this.from.selectedIndex === 0;
    const dirty = s !== null && s.changed + s.untracked > 0;
    this.bring.disabled = !fromCurrent || !dirty;
    if (this.bring.disabled) this.bring.checked = false;
    this.placeWorktree.textContent = 'New worktree';
    // A new branch needs a commit to start from.
    const worktreeRadio = this.placeRadios().find((r) => r.value === 'new_worktree');
    if (worktreeRadio) worktreeRadio.disabled = kind !== 'git';
    if (kind !== 'git' && this.placeKind === 'new_worktree') this.setPlace('current');
    this.worktreeOpts.hidden = this.placeKind !== 'new_worktree';

    // Existing worktree: every worktree of the repo but the main folder.
    const others = (s?.worktrees ?? []).filter((w) => w.path !== e?.path);
    const keepWt = this.existing.value;
    fill(
      this.existing,
      others.map((w) =>
        h('option', {
          text: `${cleanLine(baseName(w.path), 60)} · ${w.branch ? cleanLine(w.branch, 60) : 'detached'}${w.locked ? ' · locked' : ''}`,
          title: tildify(w.path, this.host.home),
          attrs: { value: w.path },
        }),
      ),
    );
    if (others.some((w) => w.path === keepWt)) this.existing.value = keepWt;
    const existingRadio = this.placeRadios().find((r) => r.value === 'existing');
    if (existingRadio) existingRadio.disabled = others.length === 0;
    this.placeExisting.textContent = others.length ? `Existing (${others.length})` : 'Existing';
    if (others.length === 0 && this.placeKind === 'existing') this.setPlace('current');
    this.existingOpts.hidden = this.placeKind !== 'existing';
  }

  private prefillTitle(): void {
    const e = this.entry();
    if (this.titleEdited || !e) return;
    const name = cleanLine(e.name, 80);
    const branch = this.branch();
    this.title.value = this.placeKind === 'new_worktree' ? `${name} task` : branch ? `${name} · ${cleanLine(branch, 60)}` : name;
    this.prefillSlug();
  }

  private prefillSlug(): void {
    if (!this.slugEdited) this.slug.value = slugify(this.title.value);
  }

  private harness(): HarnessInfo | null {
    return this.harnesses.find((x) => x.id === this.program.value) ?? null;
  }

  private onProgram(): void {
    const x = this.harness();
    this.agentOpts.hidden = x === null;
    if (!x) {
      fill(this.programNote);
      this.start.disabled = this.busy;
      return;
    }
    this.modelList.replaceChildren(...x.models.map((m) => h('option', { attrs: { value: m } })));
    this.model.value = '';
    this.model.placeholder = x.models.length ? `default (${x.models.join(', ')})` : 'default';
    // Effort: none picked means the harness's own default.
    this.effortField.hidden = x.efforts.length === 0;
    this.effort.replaceChildren(
      h('option', { text: 'default', attrs: { value: '' } }),
      ...x.efforts.map((e) => h('option', { text: e, attrs: { value: e } })),
    );
    this.effort.value = '';
    this.permission.value = x.default_permission;
    if (x.installed) {
      fill(this.programNote);
      this.start.disabled = this.busy;
    } else {
      fill(
        this.programNote,
        h('span', { class: 'lwarn', text: `${cleanLine(x.name, 60)} is not installed${this.host.remote ? ' on the host' : ''}.` }),
        fold('launch-install', 'Details', [h('code', { class: 'set-inline', text: cleanLine(x.install, 400) })]),
      );
      this.start.disabled = true;
    }
  }

  /** The place you picked, or the reason it cannot be used. */
  private place(): Place | string {
    switch (this.placeKind) {
      case 'current':
        return { kind: 'current' };
      case 'new_worktree': {
        const slug = this.slug.value.trim();
        if (!isSlug(slug)) return `The branch name takes lowercase letters, digits and -, at most ${MAX_SLUG}: cd/<name>.`;
        return { kind: 'new_worktree', from: this.from.value || 'HEAD', slug, bringChanges: this.bring.checked };
      }
      case 'existing':
        return this.existing.value ? { kind: 'existing', folder: this.existing.value } : 'Pick a worktree.';
      default: {
        const _exhaustive: never = this.placeKind;
        return _exhaustive;
      }
    }
  }

  private drawStages(): void {
    this.stagesEl.hidden = this.events.length === 0 && this.starting === null;
    if (this.stagesEl.hidden) return;
    fill(this.stagesEl, stageRows(this.events, this.host.remote));
    this.stagesEl.scrollIntoView({ block: 'nearest' });
  }

  private async submit(): Promise<void> {
    if (this.busy) return;
    const e = this.entry();
    const project = e?.project;
    const title = this.title.value.trim();
    if (!e || !project) {
      this.error.textContent = 'Pick a project first.';
      return;
    }
    if (project.stage !== 'ready') {
      this.error.textContent = 'The project is not Ready yet.';
      return;
    }
    if (!title) {
      this.error.textContent = 'Give the pane a title.';
      return;
    }
    const place = this.place();
    if (typeof place === 'string') {
      this.error.textContent = place;
      return;
    }
    const harness = this.harness();
    const model = this.model.value.trim();
    const effort = this.effort.value;
    const permission = harness ? parsePermission(this.permission.value) : null;
    const before = new Set((this.status?.worktrees ?? []).map((w) => w.path));
    this.busy = true;
    this.start.disabled = true;
    this.start.textContent = 'Starting…';
    this.error.textContent = '';
    this.starting = project.id;
    this.events = [];
    this.drawStages();
    let ws: WorkspaceInfo | null = null;
    try {
      ws = parseWorkspaceInfo(await invoke('workspace_start', { project: project.id, place }));
      this.host.store.upsertWorkspace(ws);
      this.start.textContent = 'Starting…';
      const req: Request = harness
        ? {
            cmd: 'agent_open',
            args: {
              harness: harness.id,
              title,
              cwd: ws.host_folder,
              ...opt('model', model || undefined),
              ...opt('effort', harness.efforts.includes(effort) ? effort : undefined),
              ...opt('permission', permission ?? undefined),
              workspace: ws.id,
            },
          }
        : shellRequest({ title, cwd: ws.host_folder, workspace: ws.id });
      const pane = parsePaneInfo(await deckCall(req));
      this.busy = false;
      this.starting = null;
      this.dialog.close();
      this.host.started(pane);
    } catch (err) {
      const why = cleanLine(errorText(err), 400);
      this.error.textContent = ws ? `The workspace ${ws.id} is ready, but the pane did not start: ${why}` : `Could not start: ${why}`;
      if (!ws) this.host.log({ text: `Workspace for ${cleanLine(project.name, 60)} did not start: ${why}`, level: 'error' });
      if (!ws && place.kind === 'new_worktree') void this.reuseNewWorktree(e.path, before);
    } finally {
      this.busy = false;
      this.start.textContent = 'Start';
      this.start.disabled = harness !== null && !harness.installed;
    }
  }

  /**
   * After a failed start, a worktree the laptop stage made stays (finished
   * stages stay, SPEC 10.3). Pick it, so Start again uses it.
   */
  private async reuseNewWorktree(path: string, before: ReadonlySet<string>): Promise<void> {
    try {
      const status = parseRepoStatus(await invoke('repo_status', { path }));
      if (this.selected !== path) return;
      this.status = status;
      const made = status.worktrees.find((w) => w.path !== path && !before.has(w.path));
      this.drawPlace();
      if (!made) return;
      this.setPlace('existing');
      this.placeTouched = true;
      this.placeWhy = `${baseName(made.path)} was made; Start again uses it`;
      this.drawPlace();
      this.existing.value = made.path;
    } catch {
      // The status only helps the next try; the error above says what failed.
    }
  }
}
