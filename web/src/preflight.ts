// "Add project" (SPEC 10.2, Checking): the preflight report of a laptop repo,
// read before the deck takes it in. You confirm, then the stages run in the
// app core and their progress arrives as project events.

import { byId, fill, h, type Child } from './dom.ts';
import { errorText, invoke } from './bridge.ts';
import { stageChip } from './badges.ts';
import { cleanLine, sizeText, tildify } from './text.ts';
import type { Preflight, ProjectInfo } from './types.ts';
import { parsePreflight, parseProjectInfo } from './wire.ts';
import { fold } from './ui.ts';

export interface PreflightHost {
  readonly home: string | null;
}

/** At most this many lines of each list show; the rest is counted. */
const MAX_SHOWN = 100;

export class PreflightDialog {
  private readonly dialog = byId('preflight', HTMLDialogElement);
  private readonly form = byId('preflight-form', HTMLFormElement);
  private readonly titleEl = byId('preflight-title');
  private readonly body = byId('preflight-body');
  private readonly error = byId('preflight-error');
  private readonly addBtn = byId('preflight-add', HTMLButtonElement);
  private readonly host: PreflightHost;

  private report: Preflight | null = null;
  private nameIn: HTMLInputElement | null = null;
  private busy = false;
  /** Bumps on every open, so a late answer for an earlier repo is dropped. */
  private seq = 0;
  private done: ((project: ProjectInfo | null) => void) | null = null;
  private added: ProjectInfo | null = null;

  constructor(host: PreflightHost) {
    this.host = host;
    this.form.addEventListener('submit', (e) => {
      e.preventDefault();
      void this.add();
    });
    byId('preflight-cancel').addEventListener('click', () => this.dialog.close());
    byId('preflight-close').addEventListener('click', () => this.dialog.close());
    this.dialog.addEventListener('cancel', (e) => {
      if (this.busy) e.preventDefault();
    });
    this.dialog.addEventListener('close', () => {
      const done = this.done;
      this.done = null;
      done?.(this.added);
    });
  }

  /** Check `repo` and show the report. Resolves to the project once added, or null when you cancel. */
  open(repo: string): Promise<ProjectInfo | null> {
    if (this.dialog.open) return Promise.resolve(null);
    this.seq += 1;
    const seq = this.seq;
    this.report = null;
    this.added = null;
    this.nameIn = null;
    this.error.textContent = '';
    this.addBtn.disabled = true;
    this.addBtn.textContent = 'Add project';
    this.titleEl.textContent = 'Add project';
    fill(
      this.body,
      h('p', { class: 'pf-loading', text: `Checking ${tildify(repo, this.host.home)}…` }),
    );
    const result = new Promise<ProjectInfo | null>((resolve) => {
      this.done = resolve;
    });
    this.dialog.showModal();
    void this.load(repo, seq);
    return result;
  }

  private async load(repo: string, seq: number): Promise<void> {
    try {
      const report = parsePreflight(await invoke('project_preflight', { repo }));
      if (seq !== this.seq || !this.dialog.open) return;
      this.report = report;
      this.draw(report);
      this.addBtn.disabled = false;
    } catch (e) {
      if (seq !== this.seq || !this.dialog.open) return;
      fill(this.body, h('p', { class: 'lnote', text: `The repo ${tildify(repo, this.host.home)} could not be checked.` }));
      this.error.textContent = cleanLine(errorText(e), 400);
    }
  }

  private async add(): Promise<void> {
    const r = this.report;
    if (!r || this.busy) return;
    const name = (this.nameIn?.value ?? r.name).trim();
    if (!name) {
      this.error.textContent = 'Give the project a name.';
      return;
    }
    this.busy = true;
    this.addBtn.disabled = true;
    this.addBtn.textContent = 'Adding…';
    this.error.textContent = '';
    try {
      this.added = parseProjectInfo(await invoke('project_setup', { repo: r.repo, name, defaultBranch: r.default_branch }));
      this.dialog.close();
    } catch (e) {
      this.error.textContent = `Could not add the project: ${cleanLine(errorText(e), 400)}`;
      this.addBtn.disabled = false;
    } finally {
      this.busy = false;
      this.addBtn.textContent = 'Add project';
    }
  }

  private draw(r: Preflight): void {
    const remote = r.mode === 'remote';
    const name = h('input', { class: 'input', attrs: { maxlength: 200, spellcheck: 'false', 'aria-label': 'Project name' } });
    name.value = r.name;
    this.nameIn = name;
    this.titleEl.textContent = `Add project · ${cleanLine(r.name, 60)}`;
    let lines: string[];
    if (remote) {
      const eco = r.ecosystems.length ? r.ecosystems.map((e) => cleanLine(e, 32)).join(', ') : 'no ecosystem found';
      const count = r.laptop_code.length;
      lines = [
        `${r.files.toLocaleString('en')} files · ${sizeText(r.bytes)} sync to the VPS`,
        `${r.stays_home.count.toLocaleString('en')} stay on this laptop · ${eco}`,
        count ? `${count} file${count === 1 ? '' : 's'} can run code here` : 'no hooks or tasks',
      ];
    } else {
      lines = [tildify(r.repo, this.host.home), branchLine(r)];
    }
    if (remote && r.head_commit === null) lines.push('The files reach the VPS with the first sync of each agent.');
    fill(
      this.body,
      h(
        'section',
        { class: 'pf-sec pf-top' },
        h('label', { class: 'field' }, h('span', { class: 'micro', text: 'Name' }), name),
        h('ul', { class: 'pf-summary' }, lines.map((l) => h('li', { text: l }))),
        r.existing ? h('p', { class: 'pf-existing' }, `Already project ${r.existing.id} `, stageChip(r.existing.stage), '. Adding it again runs its stages again.') : null,
      ),
      remote && r.secrets_found.length
        ? h(
            'section',
            { class: 'pf-sec pf-warn', attrs: { role: 'alert' } },
            h('div', { class: 'micro pf-warn-head', text: `Possible secrets · ${r.secrets_found.length}` }),
            h('p', {
              class: 'pf-warn-text',
              text: 'These would sync to the VPS. Remove them or add them to .gitignore first.',
            }),
            h(
              'ul',
              { class: 'pf-list' },
              r.secrets_found.slice(0, MAX_SHOWN).map((s) =>
                h('li', {}, h('span', { class: 'pf-path', text: `${cleanLine(s.path, 300)}:${s.line}` }), h('span', { class: 'pf-rule', text: cleanLine(s.rule, 80) })),
              ),
            ),
          )
        : null,
      remote ? h(
        'section',
        { class: 'pf-sec' },
        fold('pf-details', 'Details', [
          h(
            'dl',
            { class: 'facts pf-facts' },
            fact('Repo', tildify(r.repo, this.host.home)),
            fact('Branch', branchLine(r)),
            fact('Mode', 'agents run on the VPS'),
          ),
          pathList('Secrets that stay here', r.stays_home.secrets, 'None found.'),
          pathList('Dependencies and build output that stay here', r.stays_home.dependencies, 'None found.'),
          pathList('Can run code on your laptop (flagged when the sync changes them)', r.laptop_code, 'None found.'),
        ]),
      ) : null,
    );
  }
}

/** The default branch and its tip, or why there is none; the seed is empty without one. */
function branchLine(r: Preflight): string {
  if (!r.git) return 'Not a git repo: no branches or worktrees; agents work in the folder itself';
  if (r.default_branch === null) return 'No default branch (HEAD is detached)';
  const branch = cleanLine(r.default_branch, 120);
  return r.head_commit === null ? `Default branch: ${branch}, no commits yet` : `Default branch: ${branch} at ${r.head_commit.slice(0, 12)}`;
}

function fact(k: string, v: string): Child[] {
  return [h('dt', { class: 'micro', text: k }), h('dd', { text: v })];
}

function listBox(paths: readonly string[]): HTMLElement {
  return h('ul', { class: 'pf-list' }, paths.slice(0, MAX_SHOWN).map((p) => h('li', { class: 'pf-path', text: cleanLine(p, 300) })));
}

function pathList(title: string, paths: readonly string[], none: string): HTMLElement {
  return h('div', { class: 'pf-group' }, h('span', { class: 'pf-sub', text: title }), paths.length ? listBox(paths) : h('p', { class: 'lnote', text: none }));
}
