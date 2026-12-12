// The inspector: facts and actions of the pane in focus and of its workspace
// (SPEC 13.6): sync state, conflicts with Keep laptop / Keep VPS, the
// laptop-code alert, Rebuild, Pause or Resume, and Remove workspace.

import { syncBadge } from './badges.ts';
import { errorText, invoke } from './bridge.ts';
import { ask } from './confirm.ts';
import type { Activity } from './dock.ts';
import { byId, h, lampEl, type Child } from './dom.ts';
import { lampWord, type Store } from './store.ts';
import { clock, cleanLine, stamp, tildify } from './text.ts';
import type { PaneId, PaneInfo, SyncReport, WorkspaceId, WorkspaceInfo } from './types.ts';
import { parseWorkspaceRemoval } from './wire.ts';

export interface InspectorHost {
  readonly home: string | null;
  readonly linked: boolean;
  /** True in remote mode. */
  readonly remote: boolean;
  /** Where panes run: the ssh host, or "this laptop". */
  readonly hostName: string;
  readonly store: Store;
  markSeen(id: PaneId): void;
  closePane(id: PaneId): void;
  toggleInspector(open?: boolean): void;
  /** Paths the host changed that run code on the laptop, until you dismiss them. */
  alert(ws: WorkspaceId): readonly string[] | undefined;
  dismissAlert(ws: WorkspaceId): void;
  log(entry: Activity): void;
  refresh(): void;
}

type Keep = 'laptop' | 'host';

export class Inspector {
  private readonly el = byId('inspector');
  private readonly body = byId('inspector-body');
  private sig = '';
  private readonly host: InspectorHost;
  /** The action running now, for its button. */
  private busy: string | null = null;
  private error = '';
  /** What the last workspace action said, shown until the selection changes. */
  private note = '';
  private noteFor = '';

  constructor(host: InspectorHost) {
    this.host = host;
    byId('inspector-close').addEventListener('click', () => this.host.toggleInspector(false));
  }

  get open(): boolean {
    return !this.el.hidden;
  }

  render(pane: PaneInfo | null, ws: WorkspaceInfo | null): void {
    if (!this.open) return;
    // A removed workspace drops out of view; its note stays until you pick something else.
    const context = pane?.id ?? ws?.id ?? '';
    if (context !== this.noteFor && context !== '') {
      this.noteFor = context;
      this.note = '';
      this.error = '';
    }
    const synced = this.host.remote ? ws : null;
    const report = synced ? this.host.store.syncFor(synced) : null;
    const old = synced ? (this.host.store.oldSync.get(synced.id) ?? 0) : 0;
    const alert = synced ? this.host.alert(synced.id) : undefined;
    const project = ws ? this.host.store.projects.get(ws.project) : undefined;
    const local = ws ? this.host.store.localFolder.get(ws.id) : undefined;
    const sig = JSON.stringify([pane, ws, report, old, local, alert, project?.name, this.host.linked, this.host.hostName, this.busy, this.error, this.note]);
    if (sig === this.sig) return;
    this.sig = sig;
    if (!pane && !ws) {
      this.body.replaceChildren(
        h('p', { class: 'inspector-empty', text: 'Select a pane to see its facts.' }),
        this.note ? h('p', { class: 'insp-note', text: this.note }) : '',
      );
      return;
    }
    // SPEC 13.6 order: the workspace and its sync first, then the pane, then the actions.
    this.body.replaceChildren(
      ...(ws ? this.workspaceFacts(ws, report, old, alert, project?.name ?? ws.project) : []),
      ...(pane ? this.paneSection(pane, ws === null) : []),
      ...(ws ? this.workspaceActions(ws, report, old) : []),
      ...(this.note && !ws ? [h('p', { class: 'insp-note', text: this.note })] : []),
    );
  }

  setOpen(open: boolean): void {
    this.el.hidden = !open;
    this.sig = '';
  }

  private paneSection(pane: PaneInfo, first: boolean): HTMLElement[] {
    const facts: [string, Node | string][] = [
      ['Title', cleanLine(pane.title, 200)],
      ['Kind', pane.kind],
      ['Harness', pane.harness ?? '—'],
      ['Model', pane.model ?? 'default'],
      ['Lamp', h('span', { class: 'fact-lamp' }, pane.kind === 'agent' ? lampEl(pane.lamp) : null, lampWord(pane))],
      ['Seen', pane.unseen ? 'no' : 'yes'],
      ['Folder', this.host.remote ? cleanLine(pane.cwd, 400) : tildify(pane.cwd, this.host.home)],
      ['Workspace', pane.workspace ?? '—'],
      ['Session', pane.session ?? '—'],
      ['Exit', pane.exit === undefined ? '—' : String(pane.exit)],
      ['Created', stamp(pane.created)],
      ['Pane', pane.id],
      ['Host', cleanLine(this.host.hostName, 120)],
    ];
    const id = pane.id;
    return [
      h('div', { class: first ? 'micro inspector-section insp-first' : 'micro inspector-section', text: 'Pane' }),
      h('dl', { class: 'facts' }, facts.map(([k, v]) => [h('dt', { class: 'micro', text: k }), h('dd', {}, v)])),
      h('div', { class: 'micro inspector-section', text: 'Actions' }),
      h(
        'div',
        { class: 'inspector-actions' },
        h('button', {
          class: 'btn',
          text: 'Mark seen',
          attrs: { type: 'button', disabled: !pane.unseen || !this.host.linked },
          on: { click: () => this.host.markSeen(id) },
        }),
        h('button', {
          class: 'btn btn-danger',
          text: pane.kind === 'agent' ? 'Stop agent and close pane' : 'Close pane',
          attrs: { type: 'button', disabled: !this.host.linked },
          on: { click: () => this.host.closePane(id) },
        }),
      ),
    ];
  }

  private workspaceFacts(ws: WorkspaceInfo, report: SyncReport | null, old: number, alert: readonly string[] | undefined, project: string): HTMLElement[] {
    const remote = this.host.remote;
    const off = this.busy !== null || !this.host.linked;
    const facts: [string, string][] = [
      ['Id', ws.id],
      ['Project', cleanLine(project, 120)],
      ['Branch', ws.branch ? cleanLine(ws.branch, 120) : '—'],
    ];
    // The laptop's own record names the folder; deckd's copy is display only (SPEC 20.2).
    const local = this.host.store.localFolder.get(ws.id);
    if (local === undefined) facts.push(['Laptop', tildify(ws.laptop_folder, this.host.home)]);
    else if (local === null) facts.push(['Laptop', 'no folder on this laptop']);
    else {
      facts.push(['Laptop', tildify(local, this.host.home)]);
      if (local !== ws.laptop_folder) facts.push(['deckd says', `${tildify(ws.laptop_folder, this.host.home)} (not used)`]);
    }
    if (ws.host_folder !== ws.laptop_folder) facts.push(['Host path', cleanLine(ws.host_folder, 400)]);
    if (ws.task) facts.push(['Task', ws.task]);
    const out: HTMLElement[] = [
      h('div', { class: 'micro inspector-section insp-first', text: 'Workspace' }),
      h('dl', { class: 'facts' }, facts.map(([k, v]) => [h('dt', { class: 'micro', text: k }), h('dd', { text: v })])),
    ];
    if (alert?.length) {
      out.push(
        h(
          'div',
          { class: 'insp-alert', attrs: { role: 'alert' } },
          h('span', { class: 'micro insp-alert-head', text: 'Laptop code changed' }),
          h('p', { text: 'Files that can run code on your laptop changed while the sync ran. If you did not change them, the VPS side did: look at the change before you run git or open an editor there.' }),
          h('ul', { class: 'insp-paths' }, alert.slice(0, 50).map((p) => h('li', { text: cleanLine(p, 300) }))),
          h('button', {
            class: 'btn btn-small',
            text: 'I have looked',
            title: 'Dismiss this alert',
            attrs: { type: 'button' },
            on: { click: () => this.host.dismissAlert(ws.id) },
          }),
        ),
      );
    }
    if (remote) {
      out.push(h('div', { class: 'micro inspector-section', text: 'Sync' }));
      if (!report) out.push(h('p', { class: 'inspector-empty', text: 'No sync report yet.' }));
      else {
        out.push(
          h('div', { class: 'insp-sync' }, syncBadge(report), h('span', { class: 'insp-at', text: `read ${clock(new Date(report.at * 1000))}` })),
          report.message ? h('p', { class: 'insp-message', text: cleanLine(report.message, 500) }) : h('span'),
        );
        if (report.conflicts.length) out.push(this.conflicts(ws, report.conflicts, off));
      }
      if (old > 0 && report?.badge !== 'other_host') {
        const sessions = `${old} ${old === 1 ? 'session' : 'sessions'}`;
        out.push(h('p', { class: 'insp-hint', text: `Old sync of ${ws.id}: ${sessions} made for another host or other folders. Paused, and never resumed here.` }));
      }
    }
    return out;
  }

  private workspaceActions(ws: WorkspaceInfo, report: SyncReport | null, old: number): HTMLElement[] {
    const off = this.busy !== null || !this.host.linked;
    const paused = report?.badge === 'paused';
    const halted = report?.badge === 'halted';
    const otherHost = report?.badge === 'other_host';
    const failed = report?.badge === 'error';
    const folder = this.host.store.localFolder.get(ws.id) ?? null;
    const actions: Child[] = [];
    if (report) {
      if (paused) actions.push(this.button('Resume sync', 'resume', 'Start the sync again', () => this.call('resume', `resume the sync of ${ws.id}`, 'sync_resume', ws.id), off));
      else if (!halted && !otherHost) actions.push(this.button('Pause sync', 'pause', 'Stop moving files until you resume', () => this.call('pause', `pause the sync of ${ws.id}`, 'sync_pause', ws.id), off));
      if ((halted || paused || otherHost || failed) && folder !== null) {
        actions.push(this.button('Rebuild sync', 'rebuild', 'Make the sync session again', () => void this.rebuild(ws, folder), off, halted || otherHost ? 'btn btn-primary' : 'btn'));
      }
    }
    if (old > 0) actions.push(this.button('Remove old sync', 'remove-old', 'End the sync made for another host or other folders, with no last sync', () => void this.removeOld(ws), off));
    const removeHint = this.host.remote ? 'Stop sync, delete the host workdir and remove a clean worktree' : 'Remove the workspace and any clean linked worktree';
    actions.push(this.button('Remove workspace', 'remove', removeHint, () => void this.remove(ws), off, 'btn btn-danger'));
    const out: HTMLElement[] = [
      h('div', { class: 'micro inspector-section', text: 'Workspace actions' }),
      h('div', { class: 'inspector-actions' }, actions),
    ];
    if (this.error) out.push(h('p', { class: 'insp-error', attrs: { role: 'alert' }, text: this.error }));
    if (this.note) out.push(h('p', { class: 'insp-note', text: this.note }));
    return out;
  }

  private conflicts(ws: WorkspaceInfo, paths: readonly string[], off: boolean): HTMLElement {
    return h(
      'div',
      { class: 'insp-conflicts' },
      h('span', { class: 'micro insp-conflict-head', text: `Conflicts · ${paths.length}` }),
      h('p', { class: 'insp-hint', text: 'Both sides changed these files. Keep one copy; the other is deleted and the kept one syncs across.' }),
      h(
        'ul',
        { class: 'insp-conflict-list' },
        paths.map((p) =>
          h(
            'li',
            {},
            h('span', { class: 'insp-path', text: cleanLine(p, 300), title: cleanLine(p, 1000) }),
            h(
              'span',
              { class: 'insp-keep' },
              this.button('Keep laptop', `laptop:${p}`, 'Delete the VPS copy', () => void this.resolve(ws, p, 'laptop'), off, 'btn btn-small'),
              this.button('Keep VPS', `host:${p}`, 'Delete the laptop copy', () => void this.resolve(ws, p, 'host'), off, 'btn btn-small'),
            ),
          ),
        ),
      ),
    );
  }

  private button(text: string, key: string, title: string, click: () => void, disabled: boolean, cls = 'btn'): HTMLButtonElement {
    return h('button', {
      class: cls,
      text: this.busy === key ? `${text}…` : text,
      title,
      attrs: { type: 'button', disabled },
      on: { click },
    });
  }

  private async resolve(ws: WorkspaceInfo, path: string, keep: Keep): Promise<void> {
    const shown = cleanLine(path, 200);
    const question =
      keep === 'laptop'
        ? `Keep the laptop copy of ${shown}? The VPS copy is deleted, and the laptop copy then syncs to the VPS.`
        : `Keep the VPS copy of ${shown}? The laptop copy is deleted, and the VPS copy then syncs to the laptop.`;
    if (!(await ask(question, keep === 'laptop' ? 'Delete the VPS copy' : 'Delete the laptop copy', true))) return;
    await this.run(`${keep}:${path}`, `resolve ${shown}`, async () => {
      await invoke('sync_resolve', { workspace: ws.id, path, keep });
      this.host.log({ text: `${ws.id}: kept the ${keep === 'laptop' ? 'laptop' : 'VPS'} copy of ${shown}.` });
    });
  }

  /** `folder` is the laptop folder from the laptop's own record; the app refuses a rebuild of any other. */
  private async rebuild(ws: WorkspaceInfo, folder: string): Promise<void> {
    const question = `Rebuild the sync of ${ws.id} in ${tildify(folder, this.host.home)} on this laptop? The session is made again: the side that still holds the files goes first and copies over the other side where they differ. The deck never does this on its own.`;
    if (!(await ask(question, 'Rebuild', true))) return;
    await this.run('rebuild', `rebuild the sync of ${ws.id}`, async () => {
      await invoke('sync_rebuild', { workspace: ws.id, folder });
      this.host.log({ text: `${ws.id}: sync rebuilt.` });
    });
  }

  private async removeOld(ws: WorkspaceInfo): Promise<void> {
    const question = `Remove the old sync of ${ws.id}? The session made for another host or other folders ends with no last sync. The laptop folder keeps its files; work left on the old host stays there.`;
    if (!(await ask(question, 'Remove old sync', true))) return;
    await this.run('remove-old', `remove the old sync of ${ws.id}`, async () => {
      await invoke('sync_remove_old', { workspace: ws.id });
      this.host.log({ text: `${ws.id}: old sync removed.` });
    });
  }

  private async remove(ws: WorkspaceInfo): Promise<void> {
    const host = this.host.remote ? ' The last sync runs, then sync stops and the host workdir is deleted.' : '';
    const question = `Remove workspace ${ws.id}?${host} The laptop takes a snapshot and removes a linked worktree only if it is clean. The current checkout always stays.`;
    if (!(await ask(question, 'Remove workspace', true))) return;
    await this.run('remove', `remove ${ws.id}`, async () => {
      const r = parseWorkspaceRemoval(await invoke('workspace_remove', { workspace: ws.id }));
      const text = r.removed
        ? `Removed ${ws.id} and its worktree.`
        : `Removed ${ws.id}. The laptop folder stays${r.kept_reason ? `: ${cleanLine(r.kept_reason, 300)}` : '.'}`;
      this.host.log({ text, level: r.removed ? 'info' : 'warning' });
      this.note = text;
    });
  }

  private async call(key: string, what: string, cmd: 'sync_pause' | 'sync_resume', workspace: WorkspaceId): Promise<void> {
    await this.run(key, what, async () => {
      await invoke(cmd, { workspace });
    });
  }

  private async run(key: string, what: string, work: () => Promise<void>): Promise<void> {
    if (this.busy) return;
    this.busy = key;
    this.error = '';
    this.note = '';
    this.host.refresh();
    try {
      await work();
    } catch (e) {
      this.error = `Could not ${what}: ${cleanLine(errorText(e), 400)}`;
    } finally {
      this.busy = null;
      this.host.refresh();
    }
  }
}
