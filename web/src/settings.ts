// The Settings screen (SPEC 19). The Deck tab: local or remote mode, the
// connection to the host, the one folder the deck keeps there, the setup
// checklist with one-click installs, a terminal for the steps that need you
// (a sudo password, a sign in), and Clean up. Saving restarts the link, so it
// asks first. The Manager and Telegram tabs are in managersettings.ts.

import { ask, askWith } from './confirm.ts';
import { deckCall, errorText, invoke } from './bridge.ts';
import type { Activity } from './dock.ts';
import { byId, fill, h, type Child } from './dom.ts';
import {
  SETUP_STEPS,
  basicsCommand,
  canInstall,
  groupTools,
  installAllCovers,
  neededRuntimes,
  nextStep,
  stepStates,
  type SetupFacts,
  type SetupStep,
  type StepState,
  type ToolGroups,
} from './hostsetup.ts';
import type { Cell } from './sizing.ts';
import { ManagerPanel, TelegramPanel } from './managersettings.ts';
import type { FolderChange } from './repos.ts';
import { paneEnded, type Store } from './store.ts';
import { relTime, shortWhen } from './taskdata.ts';
import { LiveTerm, type AttachEnd, type TermSource } from './term.ts';
import { argvText, cleanLine, sizeText, tildify } from './text.ts';
import { dot, fold, tip, type DotState } from './ui.ts';
import type { AppInfo, AppMode, BackupEntry, HarnessInfo, HostReport, PaneId, PaneInfo, Settings, SweepItem, SweepKind, ToolInfo } from './types.ts';
import {
  parseBackupFile,
  parseBackupList,
  parseBytesFreed,
  parseHarnessList,
  parseHostReport,
  parseInstalledVersion,
  parseNull,
  parsePaneInfo,
  parseRestored,
  parseServiceInstall,
  parseSettings,
  parseSweepList,
  parseToolList,
} from './wire.ts';

export const MUTAGEN_INSTALL = 'brew install mutagen-io/mutagen/mutagen';
/** The deck path on the host when the field is blank, relative to the ssh login folder. */
const DECK_DEFAULT = 'cyberspace/bin/deck';
/** The folder name when nothing has told the real one yet. */
const ROOT_DEFAULT = '~/cyberspace';
/** The most paths one Clean up deletes (deck-proto's MAX_SWEEP). */
const MAX_SWEEP = 200;

const SWEEP_WORDS: Record<SweepKind, string> = {
  workdir: 'Workdir',
  idle_workdir: 'Idle workdir',
  seed: 'Seed',
  temp: 'Temp',
  task_files: 'Task files',
  log: 'Log',
};

/** What the deck keeps in its folder on the host. */
const LAYOUT: readonly [string, string][] = [
  ['bin/deck', 'the deck program'],
  ['home/', "deckd's state: its database, logs, hooks and config"],
  ['projects/', 'a seed copy of each project'],
  ['work/', 'the workdirs agents work in'],
  ['tasks/', 'task prompts, logs and changes'],
  ['tools/', 'runtimes the deck installs: node, pnpm, bun, uv, cargo, go'],
];

export interface SettingsHost {
  readonly store: Store;
  readonly info: AppInfo | null;
  readonly linked: boolean;
  /** The 12 px cell of the terminal font; null until it is measured. */
  readonly cell: Cell | null;
  log(entry: Activity): void;
  /** The settings were saved: read the app info again. */
  saved(): Promise<void>;
  /** Save only the chosen folders, without restarting the link. */
  changeRepoFolders(action: FolderChange): Promise<boolean>;
  /** A pane opened from here: put it on the Workbench. */
  opened(pane: PaneInfo): void;
  /** Go to a pane on the Workbench. */
  showPane(id: PaneId): void;
  /** A message from the app core did not parse and was dropped. */
  dropped(what: string, error: unknown): void;
}

/** The host fields as typed. Blank optional fields are null, like the file. */
interface HostForm {
  host: string | null;
  ssh_config: string | null;
  deck: string;
}

type Busy = 'load' | 'folders' | 'test' | 'deck' | 'service' | 'save' | 'uninstall' | 'install' | 'delete' | 'backup' | 'restore' | null;

/** What the terminal in Settings runs. */
type Job =
  | { kind: 'basics' }
  | { kind: 'install'; tool: ToolInfo; pane: PaneId }
  | { kind: 'signin'; name: string; pane: PaneId };

/** The terminal in Settings and how its work went. */
interface MiniTerm {
  job: Job;
  live: LiveTerm;
  /** How the attach ended, once it has. */
  detached: AttachEnd | null;
  /** The work is over: the pane ended or closed, or the host command exited. */
  over: { code: number | null } | null;
}

/** One step of the checklist as drawn. */
interface StepView {
  title: string;
  text: string;
  actions: Child[];
  body: Child[];
}

export type SettingsTab = 'deck' | 'manager' | 'telegram';
const TABS: readonly SettingsTab[] = ['deck', 'manager', 'telegram'];

export class SettingsScreen {
  private readonly el = byId('settings');
  private readonly body = byId('settings-body');
  private readonly titleEl = byId('settings-title');
  private readonly host: SettingsHost;
  private readonly manager: ManagerPanel;
  private readonly telegram: TelegramPanel;
  private tab: SettingsTab = 'deck';
  /** The screen shows, on any tab. */
  private shown = false;

  private readonly modeLocal = h('input', { attrs: { type: 'radio', name: 'set-mode', value: 'local' } });
  private readonly modeRemote = h('input', { attrs: { type: 'radio', name: 'set-mode', value: 'remote' } });
  private readonly hostIn = h('input', {
    class: 'input',
    attrs: { maxlength: 255, spellcheck: 'false', placeholder: 'user@host or an ssh config Host', 'aria-label': 'Host' },
  });
  private readonly sshIn = h('input', {
    class: 'input',
    attrs: { maxlength: 4096, spellcheck: 'false', placeholder: '~/.ssh/config', 'aria-label': 'ssh config' },
  });
  private readonly deckIn = h('input', {
    class: 'input',
    attrs: { maxlength: 4096, spellcheck: 'false', placeholder: DECK_DEFAULT, 'aria-label': 'deck path on the host' },
  });
  /** The host field and its Test button: remote mode only. */
  private readonly hostRow: HTMLElement;
  private readonly testBox = h('span', { class: 'set-test' });
  private readonly advanced: HTMLElement;
  private readonly live = h('div', { class: 'set-live' });
  private readonly laptop = h('div', { class: 'set-laptop' });
  private readonly folderBox = h('section', { class: 'set-sec' });
  private readonly steps = h('ol', { class: 'setup-steps' });
  private readonly stepsHead = h('h2', { class: 'set-title' });
  /** The setup checklist with its installs: remote mode only. */
  private readonly setupSec: HTMLElement;
  private readonly termHead = h('div', { class: 'set-term-head' });
  /** Holds the terminal's element; never redrawn, so the terminal lives on. */
  private readonly termBox = h('div', { class: 'set-term-box' });
  private readonly termWrap = h('div', { class: 'set-term', attrs: { hidden: true } }, this.termHead, this.termBox);
  private readonly maint = h('div', { class: 'set-maint' });
  private readonly foot = h('div', { class: 'set-foot' });

  /** The Deck tab shows. */
  private visible = false;
  private saved: Settings | null = null;
  private loadError = '';
  /** The last test, with the host fields it ran with. */
  private test: { form: HostForm; report: HostReport } | null = null;
  private linger: string | null = null;
  private busy: Busy = null;
  private error = '';
  private note = '';
  private tools: ToolInfo[] | null = null;
  private toolsError = '';
  private harnesses: HarnessInfo[] | null = null;
  private sweep: SweepItem[] | null = null;
  private sweepError = '';
  private sweepLoading = false;
  /** What the last Clean up freed, until you pick again. */
  private freed: number | null = null;
  /** Why the last Uninstall from VPS was refused. Untrusted, cleaned. */
  private uninstallError = '';
  /** The backups on this laptop, newest first; null until read. */
  private backups: BackupEntry[] | null = null;
  private backupsError = '';
  /** Why the last Back up now or Restore failed. Untrusted, cleaned. */
  private backupError = '';
  /** The backup being restored now. */
  private restoring: string | null = null;
  /** Clean up paths you ticked. */
  private readonly picked = new Set<string>();
  /** The deckd boot the lists were read from; undefined makes the next draw read them again. */
  private listsBoot: number | null | undefined = undefined;
  private term: MiniTerm | null = null;
  /** Tools "Install all missing" installs after the one running now. */
  private queue: string[] = [];
  private sig = '';

  constructor(host: SettingsHost) {
    this.host = host;
    this.manager = new ManagerPanel(host);
    this.telegram = new TelegramPanel(host);
    for (const tab of TABS) byId(`tab-set-${tab}`).addEventListener('click', () => this.showTab(tab));
    for (const input of [this.modeLocal, this.modeRemote, this.hostIn, this.sshIn, this.deckIn]) {
      input.addEventListener('input', () => this.redraw());
      input.addEventListener('change', () => this.redraw());
    }
    this.hostIn.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        void this.runTest();
      }
    });
    this.hostRow = h('div', { class: 'set-hostrow' }, field('Host', this.hostIn), this.testBox);
    this.advanced = fold('set-advanced', 'Advanced', [h('div', { class: 'set-grid' }, field('ssh config', this.sshIn), field('deck path on the host', this.deckIn))]);
    this.setupSec = h('section', { class: 'set-sec' }, this.stepsHead, this.steps, this.termWrap);
    fill(
      this.body,
      h(
        'div',
        { class: 'set-page' },
        h(
          'section',
          { class: 'set-sec' },
          h(
            'div',
            { class: 'set-row' },
            h('h2', { class: 'set-title', text: 'Where agents run' }),
            h(
              'div',
              { class: 'seg', attrs: { role: 'radiogroup', 'aria-label': 'Mode' } },
              h('label', { title: 'Agents run on this laptop' }, this.modeLocal, 'This laptop'),
              h('label', { title: 'Agents run on a Linux host over ssh; files sync with Mutagen' }, this.modeRemote, 'VPS'),
            ),
          ),
          this.hostRow,
          this.live,
          this.advanced,
          this.laptop,
          this.foot,
        ),
        this.folderBox,
        this.setupSec,
        this.maint,
      ),
    );
  }

  /** Show or hide the screen. */
  setVisible(visible: boolean): void {
    if (visible === this.shown) return;
    this.shown = visible;
    this.el.hidden = !visible;
    this.applyTab();
  }

  /** Open a section: the deck's host (setup, Clean up), Manager or Telegram. */
  showTab(tab: SettingsTab): void {
    this.tab = tab;
    this.applyTab();
  }

  private applyTab(): void {
    for (const t of TABS) {
      const tabEl = byId(`tab-set-${t}`);
      tabEl.classList.toggle('is-active', t === this.tab);
      tabEl.setAttribute('aria-selected', String(t === this.tab));
    }
    this.body.hidden = this.tab !== 'deck';
    this.manager.setVisible(this.shown && this.tab === 'manager', this.shown);
    this.telegram.setVisible(this.shown && this.tab === 'telegram', this.shown);
    // The host section reads its state whenever Settings shows, so its dot in the list is true.
    this.showDeck(this.shown);
    this.drawNav();
  }

  /** The section list: a status dot and a few words for each. */
  private drawNav(): void {
    const remote = this.mode() === 'remote';
    const states = stepStates(this.facts());
    // On this laptop the deck installs nothing, so there is nothing to do here.
    const left = remote ? SETUP_STEPS.filter((s) => states[s] === 'todo' || states[s] === 'warn').length : 0;
    const known = this.onHost() || this.report() !== null;
    byId('name-set-deck').textContent = remote ? 'VPS' : 'This laptop';
    const deck: { dot: DotState; text: string } = !known ? { dot: 'off', text: '' } : left ? { dot: 'todo', text: `${left} to do` } : { dot: 'ok', text: 'Ready' };
    for (const [tab, s] of [
      ['deck', deck],
      ['manager', this.manager.status()],
      ['telegram', this.telegram.status()],
    ] as const) {
      byId(`dot-set-${tab}`).dataset['state'] = s.dot;
      byId(`state-set-${tab}`).textContent = s.text;
    }
    this.titleEl.textContent = this.tab === 'deck' && this.dirty() ? 'not saved' : '';
  }

  /** The Deck tab shows or hides. Its settings load each time it shows, unless you have unsaved changes. */
  private showDeck(visible: boolean): void {
    if (visible === this.visible) return;
    this.visible = visible;
    if (!visible) return;
    this.sig = '';
    this.listsBoot = undefined;
    void this.loadBackups();
    if (!this.saved || !this.dirty()) void this.load();
    this.render();
  }

  render(): void {
    this.manager.render();
    this.telegram.render();
    this.watchJob();
    if (!this.visible) return;
    this.drawNav();
    this.syncLists();
    const t = this.term;
    const sig = JSON.stringify([
      this.form(),
      this.mode(),
      this.saved,
      this.loadError,
      this.test,
      this.linger,
      this.busy,
      this.error,
      this.note,
      this.tools,
      this.toolsError,
      this.harnesses?.map((x) => [x.id, x.login]),
      this.sweep,
      this.sweepError,
      this.sweepLoading,
      this.freed,
      this.uninstallError,
      this.backups,
      this.backupsError,
      this.backupError,
      this.restoring,
      [...this.picked],
      t ? [t.job.kind, t.job.kind === 'basics' ? '' : t.job.pane, t.detached, t.over] : null,
      this.queue,
      this.host.info,
      this.host.linked,
      this.host.cell !== null,
      this.host.store.host,
    ]);
    if (sig === this.sig) return;
    this.sig = sig;
    this.drawLive();
    this.drawLaptop();
    this.drawFolders();
    this.drawSteps();
    this.drawTermHead();
    this.drawMaint();
    this.drawFoot();
  }

  private redraw(): void {
    this.note = '';
    this.freed = null;
    this.render();
  }

  // ---- loading ----

  private async load(): Promise<void> {
    this.busy = 'load';
    this.render();
    try {
      this.fillForm(parseSettings(await invoke('settings_get')));
      this.loadError = '';
    } catch (e) {
      this.loadError = `Could not read the settings: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = null;
      this.render();
    }
    // A saved remote host is tested at once, so the checklist starts from the truth.
    if (this.saved?.mode === 'remote' && this.hostSaved() && !this.report()) await this.runTest();
  }

  /** Read the tool and Clean up lists once per deckd boot while the screen shows. */
  private syncLists(): void {
    const boot = this.host.linked ? this.host.store.boot : null;
    if (boot === this.listsBoot) return;
    this.listsBoot = boot;
    if (boot === null) {
      this.tools = null;
      this.harnesses = null;
      this.sweep = null;
      this.picked.clear();
      return;
    }
    void this.loadTools();
    void this.loadSweep();
  }

  private async loadTools(): Promise<void> {
    try {
      const [tools, harnesses] = await Promise.all([
        deckCall({ cmd: 'host_tools' }).then(parseToolList),
        deckCall({ cmd: 'harness_list' }).then(parseHarnessList),
      ]);
      this.tools = tools;
      this.harnesses = harnesses;
      this.toolsError = '';
    } catch (e) {
      this.toolsError = `Could not read the tools on the host: ${cleanLine(errorText(e), 300)}`;
    }
    this.render();
  }

  private async loadSweep(): Promise<void> {
    this.sweepLoading = true;
    this.render();
    try {
      const items = parseSweepList(await deckCall({ cmd: 'sweep_list' }));
      this.sweep = items;
      this.sweepError = '';
      const listed = new Set(items.map((i) => i.path));
      for (const p of [...this.picked]) if (!listed.has(p)) this.picked.delete(p);
    } catch (e) {
      this.sweepError = `Could not list what can go: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.sweepLoading = false;
      this.render();
    }
  }

  private fillForm(s: Settings): void {
    this.saved = s;
    this.modeLocal.checked = s.mode === 'local';
    this.modeRemote.checked = s.mode === 'remote';
    this.hostIn.value = s.host ?? '';
    this.sshIn.value = s.ssh_config ?? '';
    this.deckIn.value = s.deck === DECK_DEFAULT ? '' : s.deck;
  }

  // ---- the form ----

  private mode(): AppMode {
    return this.modeRemote.checked ? 'remote' : 'local';
  }

  private form(): HostForm {
    const text = (el: HTMLInputElement): string | null => el.value.trim() || null;
    return { host: text(this.hostIn), ssh_config: text(this.sshIn), deck: text(this.deckIn) ?? DECK_DEFAULT };
  }

  private savedForm(): HostForm | null {
    const s = this.saved;
    return s ? { host: s.host, ssh_config: s.ssh_config, deck: s.deck } : null;
  }

  private dirty(): boolean {
    const s = this.saved;
    return s !== null && (s.mode !== this.mode() || !sameForm(this.form(), this.savedForm()));
  }

  /** True when the installs, which use the saved host, would go to the host typed here. */
  private hostSaved(): boolean {
    const f = this.form();
    return f.host !== null && sameForm(f, this.savedForm());
  }

  /**
   * The link reaches the deck this form points to. In VPS mode before the
   * host is saved and linked, the link still goes to this laptop's deck, so
   * its tools and versions say nothing about the VPS.
   */
  private onHost(): boolean {
    const info = this.host.info;
    if (!this.host.linked || !info) return false;
    if (this.mode() === 'local') return info.mode === 'local';
    // Saving restarts the link and reads the app info again, so a remote
    // link with the form as saved is the link to this host.
    return info.mode === 'remote' && this.hostSaved();
  }

  /** The last test, when it ran with the host fields as they are now. */
  private report(): HostReport | null {
    return this.test && sameForm(this.test.form, this.form()) ? this.test.report : null;
  }

  /** The deck's folder on the host, as the test or deckd names it. */
  private rootShown(): string {
    const info = this.host.store.host;
    // deckd's own answer counts only when it runs where the form points.
    const linked = info && info.remote === (this.mode() === 'remote') ? tildify(info.root, info.remote ? null : this.host.info?.home) : null;
    return this.report()?.root ?? linked ?? ROOT_DEFAULT;
  }

  private facts(): SetupFacts {
    const report = this.report();
    return {
      remote: this.mode() === 'remote',
      report,
      appVersion: this.host.info?.version ?? null,
      service: this.linger !== null || (report?.ok === true && report.service),
      linked: this.onHost(),
      tools: this.onHost() ? this.tools : null,
    };
  }

  /** True while the terminal here runs something: one job at a time. */
  private jobRunning(): boolean {
    return this.term !== null && this.term.over === null;
  }

  // ---- actions ----

  private async runTest(): Promise<void> {
    const form = this.form();
    if (!form.host) {
      this.error = 'Type a host first.';
      this.render();
      return;
    }
    await this.act('test', 'test the connection', async () => {
      const report = parseHostReport(await invoke('host_test', { host: form.host, sshConfig: form.ssh_config, deck: form.deck }));
      this.test = { form, report };
    });
  }

  private async installDeck(): Promise<void> {
    let version = '';
    const ok = await this.act('deck', 'install deck on the host', async () => {
      version = parseInstalledVersion(await invoke('host_install_deck'));
      // The install moves an old deck path to the one folder and saves it.
      const before = this.saved?.deck ?? DECK_DEFAULT;
      const s = parseSettings(await invoke('settings_get'));
      if (this.saved) this.saved = { ...this.saved, deck: s.deck };
      if (this.form().deck === before) this.deckIn.value = s.deck === DECK_DEFAULT ? '' : s.deck;
      this.host.log({ text: `Installed deck ${cleanLine(version, 40)} on ${cleanLine(this.saved?.host ?? 'the host', 80)}.` });
    });
    if (!ok) return;
    await this.host.saved();
    await this.runTest();
  }

  private async installService(): Promise<void> {
    await this.act('service', 'install the service', async () => {
      const service = parseServiceInstall(await invoke('host_install_service'));
      this.linger = service.linger;
      this.host.log({ text: `Installed the deck service on ${cleanLine(this.saved?.host ?? 'the host', 80)}. Run the linger line there yourself.` });
    });
  }

  private async uninstall(): Promise<void> {
    if (this.busy || this.jobRunning()) return;
    const host = cleanLine(this.saved?.host ?? 'the host', 80);
    const root = cleanLine(this.rootShown(), 200);
    this.uninstallError = '';
    const answer = await askWith({
      text: `Remove the deck from ${host}? deckd stops, its service goes, and ${root} is deleted with everything in it. Your repos on this laptop stay. Close every pane on the host first.`,
      action: 'Uninstall',
      option: "Also remove Mutagen's agent (~/.mutagen)",
      danger: true,
    });
    if (!answer.ok) return;
    const ok = await this.act('uninstall', 'uninstall the deck from the host', async () => {
      parseNull(await invoke('host_uninstall', { removeMutagen: answer.option }), 'uninstall');
      this.linger = null;
      this.host.log({ text: `Removed the deck from ${host}${answer.option ? ", with Mutagen's agent" : ''}.` });
    });
    if (!ok) {
      // Shown by the button, where you look: running panes are the usual reason.
      this.uninstallError = this.error;
      this.error = '';
      this.render();
      return;
    }
    await this.runTest();
    this.note = `Removed the deck from ${host}.`;
    this.render();
  }

  private async loadBackups(): Promise<void> {
    try {
      this.backups = parseBackupList(await invoke('host_backups'));
      this.backupsError = '';
    } catch (e) {
      this.backupsError = `Could not list the backups: ${cleanLine(errorText(e), 300)}`;
    }
    this.render();
  }

  /** Copy the deck's state on the host to a new file on this laptop. */
  private async backUp(): Promise<void> {
    if (this.busy || this.jobRunning()) return;
    const host = cleanLine(this.saved?.host ?? 'the host', 80);
    this.backupError = '';
    const ok = await this.act('backup', `back up the deck on ${host}`, async () => {
      const saved = parseBackupFile(await invoke('host_backup'));
      this.host.log({ text: `Backed up the deck on ${host} to ${saved.file} (${sizeText(saved.bytes)}).` });
    });
    if (!ok) this.keepBackupError();
    await this.loadBackups();
  }

  /** Put a saved backup in place of the deck's state on the host, after asking. */
  private async restore(b: BackupEntry): Promise<void> {
    if (this.busy || this.jobRunning()) return;
    const host = cleanLine(this.saved?.host ?? 'the host', 80);
    this.backupError = '';
    const made = new Date(b.modified * 1000).toLocaleString();
    const question = `Replace the deck's state on ${host} with ${b.name}, saved ${made}? Tasks, settings and secrets go back to that day. The current state is kept in a before-restore folder on the VPS.`;
    if (!(await ask(question, 'Restore', true))) return;
    this.restoring = b.name;
    const ok = await this.act('restore', `restore ${b.name}`, async () => {
      const said = cleanLine(parseRestored(await invoke('host_restore', { name: b.name })), 400);
      this.host.log({ text: said || `Restored ${b.name} on ${host}.` });
    });
    this.restoring = null;
    if (!ok) this.keepBackupError();
    this.render();
  }

  /** Show a failed backup or restore in its fold, where you look. */
  private keepBackupError(): void {
    this.backupError = this.error;
    this.error = '';
    this.render();
  }

  /** The terminal that installs tmux and curl with sudo, before deck runs there. */
  private openBasics(): void {
    if (this.busy || this.jobRunning()) return;
    this.error = '';
    if (this.openTerm({ kind: 'basics' })) this.host.log({ text: `Installing tmux and curl on ${cleanLine(this.saved?.host ?? 'the host', 80)} in the terminal in Settings.` });
    this.render();
  }

  /** Install one tool in a pane, shown in the terminal here. True when the pane opened. */
  private async installOne(tool: ToolInfo): Promise<boolean> {
    if (this.jobRunning()) return false;
    return this.act('install', `install ${cleanLine(tool.name, 60)}`, async () => {
      const pane = parsePaneInfo(await deckCall({ cmd: 'tool_install', args: { tool: tool.id } }));
      this.host.opened(pane);
      this.openTerm({ kind: 'install', tool, pane: pane.id });
      this.host.log({ text: `Installing ${cleanLine(tool.name, 60)} in pane ${pane.id}.` });
    });
  }

  private async installAll(): Promise<void> {
    const [first, ...rest] = installAllCovers(this.tools ?? []);
    if (!first) return;
    this.queue = rest.map((t) => t.id);
    if (!(await this.installOne(first))) this.queue = [];
    this.render();
  }

  /** The next tool of "Install all missing" that is still missing. */
  private async installNext(): Promise<void> {
    for (let id = this.queue.shift(); id !== undefined; id = this.queue.shift()) {
      const tool = this.tools?.find((t) => t.id === id);
      if (tool && canInstall(tool)) {
        if (!(await this.installOne(tool))) this.queue = [];
        break;
      }
    }
    this.render();
  }

  private async signIn(name: string, login: string[]): Promise<void> {
    const root = this.host.store.host?.root;
    if (!root || this.jobRunning()) return;
    await this.act('install', `open the sign in for ${cleanLine(name, 60)}`, async () => {
      const pane = parsePaneInfo(
        await deckCall({ cmd: 'pane_open', args: { kind: 'shell', title: `sign in · ${cleanLine(name, 60)}`, cwd: root, argv: login, env: {} } }),
      );
      this.host.opened(pane);
      this.openTerm({ kind: 'signin', name, pane: pane.id });
    });
  }

  /** Start the terminal for a job, in place of the last one. False when the terminal font is not measured yet. */
  private openTerm(job: Job): boolean {
    const cell = this.host.cell;
    if (!cell) return false;
    this.dropTerm();
    const box = h('div', { class: 'term' });
    this.termBox.replaceChildren(box);
    this.termWrap.hidden = false;
    const source: TermSource = job.kind === 'basics' ? { kind: 'host', preset: 'system_basics' } : { kind: 'pane', pane: job.pane };
    let mini: MiniTerm | null = null;
    const live = new LiveTerm(source, box, cell, {
      onInput: () => {},
      // An attach that cannot start ends inside the constructor, before `mini` is set.
      onEnd: (end) =>
        queueMicrotask(() => {
          if (!mini) return;
          mini.detached = end;
          // The host command has no pane: its terminal ending is the end of the work.
          if (mini.job.kind === 'basics' && !mini.over) this.finish(mini, 'code' in end ? end.code : null);
          this.render();
        }),
      onBadMessage: (e) => this.host.dropped('terminal message', e),
    });
    mini = { job, live, detached: null, over: null };
    this.term = mini;
    this.termWrap.scrollIntoView({ block: 'nearest' });
    live.focus();
    return true;
  }

  private dropTerm(): void {
    this.term?.live.dispose();
    this.term = null;
    this.termBox.replaceChildren();
  }

  /** A pane job is over once its pane ended or is gone. */
  private watchJob(): void {
    const t = this.term;
    if (!t || t.over || t.job.kind === 'basics') return;
    const pane = this.host.store.panes.get(t.job.pane);
    if (pane && !paneEnded(pane)) return;
    this.finish(t, pane?.exit ?? null);
  }

  /** The job ended: say how, read the tools again, and go on with "Install all missing". */
  private finish(t: MiniTerm, code: number | null): void {
    if (t.over) return;
    t.over = { code };
    const ok = code === 0;
    const job = t.job;
    switch (job.kind) {
      case 'basics':
        this.host.log({ text: ok ? 'tmux and curl are installed on the host.' : `Installing tmux and curl did not finish${exitWords(code)}.`, level: ok ? 'info' : 'warning' });
        void this.afterBasics();
        break;
      case 'install': {
        const name = cleanLine(job.tool.name, 60);
        this.host.log({ text: ok ? `Installed ${name}.` : `Installing ${name} did not finish${exitWords(code)}.`, level: ok ? 'info' : 'warning' });
        if (!ok && this.queue.length) {
          this.error = `Install all missing stopped: ${name} did not install${exitWords(code)}. Its terminal shows why.`;
          this.queue = [];
        }
        void this.afterInstall(ok);
        break;
      }
      case 'signin':
        void this.loadTools();
        break;
      default: {
        const _exhaustive: never = job;
        void _exhaustive;
      }
    }
  }

  private async afterBasics(): Promise<void> {
    if (this.host.linked) await this.loadTools();
    if (this.form().host) await this.runTest();
  }

  private async afterInstall(ok: boolean): Promise<void> {
    await this.loadTools();
    if (ok) await this.installNext();
  }

  /** Stop the job, or put away the terminal of one that is over. An install's pane closes with it. */
  private async closeJob(): Promise<void> {
    const t = this.term;
    if (!t) return;
    const job = t.job;
    if (!t.over) {
      const question =
        job.kind === 'basics'
          ? 'Stop installing tmux and curl? The command on the host stops where it is.'
          : job.kind === 'install'
            ? `Stop installing ${cleanLine(job.tool.name, 60)}? Its pane closes and the install stops where it is.`
            : `Close the sign in for ${cleanLine(job.name, 60)}? Its pane closes.`;
      if (!(await ask(question, 'Stop', true))) return;
    }
    if (job.kind !== 'basics') {
      try {
        await deckCall({ cmd: 'pane_close', args: { pane: job.pane } });
      } catch (e) {
        // A pane that is gone already needs no close.
        if (this.host.store.panes.has(job.pane)) {
          this.error = `Could not close ${job.pane}: ${cleanLine(errorText(e), 300)}`;
          this.render();
          return;
        }
      }
    }
    this.finish(t, t.over?.code ?? null);
    if (this.term === t) this.dropTerm();
    this.render();
  }

  private async deleteSwept(): Promise<void> {
    const items = (this.sweep ?? []).filter((i) => this.picked.has(i.path));
    if (!items.length || items.length > MAX_SWEEP || this.busy) return;
    const total = items.reduce((n, i) => n + i.bytes, 0);
    const idle = items.some((i) => i.kind === 'idle_workdir');
    const what = items.length === 1 ? cleanLine(items[0]?.path ?? '', 200) : `${items.length} items`;
    const question = `Delete ${what} (${sizeText(total)}) from ${cleanLine(this.rootShown(), 200)}?${idle ? ' An idle workdir takes its workspace with it.' : ''} This cannot be undone.`;
    if (!(await ask(question, 'Delete', true))) return;
    const ok = await this.act('delete', 'delete', async () => {
      const freed = parseBytesFreed(await deckCall({ cmd: 'sweep_delete', args: { paths: items.map((i) => i.path) } }));
      this.picked.clear();
      this.host.log({ text: `Clean up freed ${sizeText(freed)} in ${cleanLine(this.rootShown(), 200)}.` });
      this.freed = freed;
    });
    if (ok) await this.loadSweep();
  }

  private async save(): Promise<void> {
    if (this.busy) return;
    const mode = this.mode();
    const form = this.form();
    if (mode === 'remote' && !form.host) {
      this.error = 'Remote mode needs a host.';
      this.render();
      return;
    }
    const where = mode === 'remote' ? `remote mode on ${cleanLine(form.host ?? '', 80)}` : 'local mode';
    if (!(await ask(`Save the settings and switch to ${where}? Open terminals close, and the link to deckd starts again.`, 'Save'))) return;
    await this.act('save', 'save the settings', async () => {
      const saved = parseSettings(await invoke('settings_set', { mode, host: form.host, sshConfig: form.ssh_config, deck: form.deck }));
      this.fillForm(saved);
      this.note = 'Saved. The link starts again with these settings.';
      this.host.log({ text: `Settings saved: ${where}.` });
      await this.host.saved();
    });
  }

  private revert(): void {
    if (this.saved) this.fillForm(this.saved);
    this.error = '';
    this.render();
  }

  /** Run one action at a time. True when it worked; a failure shows in the window. */
  private async act(busy: Exclude<Busy, null>, what: string, work: () => Promise<void>): Promise<boolean> {
    if (this.busy) return false;
    this.busy = busy;
    this.error = '';
    this.note = '';
    this.render();
    try {
      await work();
      return true;
    } catch (e) {
      this.error = `Could not ${what}: ${cleanLine(errorText(e), 400)}`;
      return false;
    } finally {
      this.busy = null;
      this.render();
    }
  }

  private async copy(text: string, button: HTMLButtonElement): Promise<void> {
    try {
      await navigator.clipboard.writeText(text);
      button.textContent = 'Copied';
      window.setTimeout(() => {
        button.textContent = 'Copy';
      }, 1500);
    } catch {
      this.note = 'Could not copy. Select the text and copy it.';
      this.render();
    }
  }

  // ---- drawing ----

  private drawLive(): void {
    const remote = this.mode() === 'remote';
    this.hostRow.hidden = !remote;
    this.advanced.hidden = !remote;
    fill(
      this.testBox,
      btn(this.busy === 'test' ? 'Testing…' : 'Test', 'ssh to the host and read its OS, tmux, deck and folder', () => void this.runTest(), this.busy !== null || !this.form().host),
    );
    const report = remote ? this.report() : null;
    fill(this.live, report ? this.reportBox(report, this.host.info?.version ?? null) : null);
  }

  /** One line on how the host answered, its facts behind Details. */
  private reportBox(r: HostReport, version: string | null): HTMLElement {
    const deck = r.deck_version
      ? version && r.deck_version !== version
        ? `${cleanLine(r.deck_version, 40)} (app ${version})`
        : cleanLine(r.deck_version, 40)
      : 'not installed';
    const linux = r.os === 'Linux';
    const line = r.ok
      ? [cleanLine(`${r.os ?? ''} ${r.arch ?? ''}`, 80).trim(), r.tmux_version ? `tmux ${cleanLine(r.tmux_version, 40)}` : 'no tmux', `deck ${deck}`].filter(Boolean).join(' · ')
      : 'Could not reach the host';
    return h(
      'div',
      { class: 'set-report', data: { ok: String(r.ok && !r.reason) } },
      h('div', { class: 'set-report-line' }, dot(r.ok && !r.reason ? 'ok' : 'warn'), h('span', { text: line })),
      r.reason ? h('p', { class: 'set-reason', text: cleanLine(r.reason, 600) }) : null,
      r.ok
        ? fold('set-report', 'Details', [
            h(
              'dl',
              { class: 'facts set-facts' },
              linux ? fact('Packages', r.package_manager ?? 'no apt, dnf, yum or apk') : null,
              r.root ? fact('Folder', `${cleanLine(r.root, 200)}${r.root_exists ? '' : ' (not made yet)'}`) : null,
              linux ? fact('Service', r.service ? 'installed' : 'not installed') : null,
            ),
          ])
        : null,
    );
  }

  private codeBox(hint: string, line: string): HTMLElement {
    const copyBtn = h('button', { class: 'btn btn-small', text: 'Copy', attrs: { type: 'button' } });
    copyBtn.addEventListener('click', () => void this.copy(line, copyBtn));
    return h('div', { class: 'set-cmd' }, hint ? h('p', { class: 'set-hint', text: hint }) : null, h('div', { class: 'set-code' }, h('code', { text: line }), copyBtn));
  }

  private async changeFolders(action: FolderChange): Promise<void> {
    await this.act('folders', 'update repo folders', async () => {
      await this.host.changeRepoFolders(action);
    });
  }

  private drawFolders(): void {
    const folders = this.host.info?.repo_folders ?? [];
    const off = this.busy !== null;
    fill(
      this.folderBox,
      h('h2', { class: 'set-title', text: 'Repo folders' }),
      h('p', {
        class: 'set-hint',
        text: folders.length
          ? 'Only these folders are searched. Removing a folder keeps its files and any projects you added.'
          : 'Choose a Git repo or a folder of repos to search. Nothing is searched until you choose.',
      }),
      folders.map((path) => h('div', { class: 'set-row' },
        h('code', { class: 'set-repo-path', text: tildify(path, this.host.info?.home), title: path }),
        btn('Remove', `Stop searching ${path}`, () => void this.changeFolders({ kind: 'remove', path }), off),
      )),
      h('div', { class: 'set-row' },
        btn(folders.length ? 'Add folders…' : 'Choose folders…', 'Choose one or more folders on this laptop', () => void this.changeFolders({ kind: 'pick' }), off),
      ),
    );
  }

  /** Mutagen on this laptop: one warning line when remote mode needs it and it is missing. */
  private drawLaptop(): void {
    const info = this.host.info;
    const missing = this.mode() === 'remote' && info?.mutagen_installed === false;
    fill(
      this.laptop,
      missing
        ? [
            h('div', { class: 'set-warn-line' }, dot('warn'), h('span', { text: 'Mutagen is missing on this laptop' })),
            fold('set-mutagen', 'How to install', [this.codeBox('', MUTAGEN_INSTALL)], true),
          ]
        : null,
    );
  }

  private drawSteps(): void {
    const facts = this.facts();
    // Installs are for the VPS only: on this laptop you install what you want yourself.
    this.setupSec.hidden = !facts.remote;
    if (!facts.remote) return;
    const states = stepStates(facts);
    const next = nextStep(states);
    const groups = facts.tools ? groupTools(facts.tools) : null;
    this.stepsHead.textContent = 'VPS setup';
    fill(
      this.steps,
      SETUP_STEPS.map((id) => {
        const view = this.stepView(id, states[id], groups, facts);
        const open = view.body.length > 0 || view.actions.length > 0;
        const head: Child[] = [
          h('span', { class: 'check-mark', attrs: { 'aria-hidden': 'true' } }),
          h('span', { class: 'setup-title', text: view.title }),
          h('span', { class: 'setup-text', text: view.text }),
          id === next ? h('span', { class: 'micro setup-next', text: 'Next' }) : null,
        ];
        return h(
          'li',
          { class: 'setup-step', data: { state: states[id], next: String(id === next) } },
          open
            ? fold(`step-${id}`, head, [view.actions.length ? h('div', { class: 'tp-row' }, view.actions) : null, view.body], id === next, 'setup-fold')
            : h('div', { class: 'setup-head' }, head),
        );
      }),
    );
  }

  private stepView(id: SetupStep, state: StepState, groups: ToolGroups | null, facts: SetupFacts): StepView {
    switch (id) {
      case 'basics':
        return this.basicsView(state, groups, facts);
      case 'deck':
        return this.deckView(state, facts);
      case 'service':
        return this.serviceView(state, facts);
      case 'harnesses':
        return this.harnessesView(groups);
      case 'runtimes':
        return this.runtimesView(groups);
      case 'optional':
        return {
          title: 'Optional',
          text: groups ? 'Not needed to start' : this.toolsWaiting(),
          actions: [],
          body: groups ? [this.toolList('optional', groups.optional)] : [],
        };
      default: {
        const _exhaustive: never = id;
        return _exhaustive;
      }
    }
  }

  /** Why the tool lists are not here yet. */
  private toolsWaiting(): string {
    if (this.onHost()) return this.toolsError || 'Reading…';
    if (this.mode() === 'remote') return this.hostSaved() ? 'Once the deck on the VPS runs' : 'Save the host first';
    return 'Once deckd runs';
  }

  private basicsView(state: StepState, groups: ToolGroups | null, facts: SetupFacts): StepView {
    const title = 'System basics';
    const missing = groups?.basics.filter((t) => !t.found) ?? [];
    let text: string;
    if (groups) {
      text = missing.length ? `Missing: ${missing.map((t) => cleanLine(t.name, 40)).join(', ')}` : 'tmux and curl';
    } else if (!facts.remote) {
      text = this.toolsWaiting();
    } else if (!facts.report) {
      text = 'Test the host first';
    } else if (!facts.report.ok) {
      text = 'Host not reached';
    } else if (facts.report.tmux_version) {
      text = facts.report.reason ? 'tmux too old' : `tmux ${cleanLine(facts.report.tmux_version, 40)}`;
    } else {
      text = 'tmux is missing';
    }
    const r = facts.report;
    const actions: Child[] = [];
    const body: Child[] = [];
    // Once deckd runs, each missing tool has its own Install, in a pane.
    if (!groups && facts.remote && state !== 'done' && r?.ok && r.os === 'Linux') {
      if (r.package_manager) {
        const saved = this.hostSaved();
        actions.push(
          btn(
            'Install tmux and curl',
            saved ? 'Runs with sudo in a terminal here; type your password there' : 'Save the host first',
            () => this.openBasics(),
            this.busy !== null || !saved || this.jobRunning() || this.host.cell === null,
            'btn btn-small btn-primary',
          ),
        );
        body.push(fold('basics-cmd', 'Details', [h('code', { class: 'set-inline', text: basicsCommand(r.package_manager) })]));
      } else {
        body.push(h('p', { class: 'set-hint', text: 'No known package manager: install tmux 3.2+ and curl yourself.' }));
      }
    }
    if (groups) body.push(this.toolList('basics', groups.basics));
    return { title, text, actions, body };
  }

  private deckView(state: StepState, facts: SetupFacts): StepView {
    const title = 'Install deck';
    if (state === 'skip') return { title, text: 'Not needed here', actions: [], body: [] };
    const r = facts.report;
    const version = facts.appVersion;
    const saved = this.hostSaved();
    let text: string;
    if (r?.ok) {
      if (!r.deck_version) text = 'Not installed';
      else if (state === 'warn') text = `${cleanLine(r.deck_version, 40)}, app is ${version ?? '?'}`;
      else text = `deck ${cleanLine(r.deck_version, 40)}`;
    } else {
      text = facts.linked ? 'Runs' : 'Test the host first';
    }
    if (state === 'done') return { title, text, actions: [], body: [] };
    return {
      title,
      text,
      actions: [
        btn(
          this.busy === 'deck' ? 'Installing…' : 'Install deck',
          saved ? `Copy deck ${version ?? ''} to ${this.form().deck} on the host` : 'Save the host first',
          () => void this.installDeck(),
          this.busy !== null || !saved || !r?.ok,
          'btn btn-small btn-primary',
        ),
      ],
      body: saved ? [] : [h('p', { class: 'set-hint', text: 'Save the host first.' })],
    };
  }

  private serviceView(state: StepState, facts: SetupFacts): StepView {
    const title = 'Service';
    const r = facts.report;
    if (state === 'skip') return { title, text: facts.remote ? 'Linux hosts only' : 'Not needed here', actions: [], body: [] };
    const saved = this.hostSaved();
    const actions: Child[] = r?.ok
      ? [
          btn(
            this.busy === 'service' ? 'Installing…' : state === 'done' ? 'Install again' : 'Install service',
            saved ? 'Run deck serve as a systemd user unit, so deckd starts on its own' : 'Save the host first',
            () => void this.installService(),
            this.busy !== null || !saved || !r.deck_version,
            state === 'done' ? 'btn btn-small btn-ghost' : 'btn btn-small btn-primary',
          ),
        ]
      : [];
    return {
      title,
      text: state === 'done' ? 'Runs on its own' : 'Starts deckd on its own',
      actions,
      body: this.linger ? [this.codeBox('Run this once on the host:', cleanLine(this.linger, 300))] : [],
    };
  }

  private harnessesView(groups: ToolGroups | null): StepView {
    const title = 'Harnesses';
    if (!groups) return { title, text: this.toolsWaiting(), actions: [], body: [] };
    const found = groups.harnesses.filter((t) => t.found);
    const covers = installAllCovers(groups.harnesses);
    const text = found.length ? found.map((t) => cleanLine(t.name, 40)).join(', ') : 'None yet';
    const actions: Child[] = covers.length
      ? [
          btn(
            this.queue.length ? 'Installing all…' : `Install all missing (${covers.length})`,
            `Install ${covers.map((t) => cleanLine(t.name, 40)).join(', ')}, one after another`,
            () => void this.installAll(),
            this.busy !== null || this.jobRunning() || this.host.cell === null,
            found.length ? 'btn btn-small' : 'btn btn-small btn-primary',
          ),
        ]
      : [];
    return { title, text, actions, body: [this.toolList('harnesses', groups.harnesses)] };
  }

  private runtimesView(groups: ToolGroups | null): StepView {
    const title = 'Runtimes';
    if (!groups) return { title, text: this.toolsWaiting(), actions: [], body: [] };
    const needed = neededRuntimes(groups.runtimes);
    const text = needed.length ? `Needed: ${needed.map((t) => cleanLine(t.name, 40)).join(', ')}` : 'Your projects have them';
    return { title, text, actions: [], body: [this.toolList('runtimes', groups.runtimes)] };
  }

  /** The tools of a step; their paths and install commands wait behind Details. */
  private toolList(key: string, tools: readonly ToolInfo[]): HTMLElement {
    const lines = tools.flatMap((t) => {
      const line = t.found ? t.path : t.install?.shown;
      return line ? [h('li', {}, h('span', { class: 'tool-line-name', text: cleanLine(t.name, 60) }), h('code', { class: 'tool-line', text: cleanLine(line, 400) }))] : [];
    });
    return h(
      'div',
      { class: 'tools-box' },
      h('ul', { class: 'tools' }, tools.map((t) => this.toolRow(t))),
      lines.length ? fold(`tools-${key}`, 'Details', [h('ul', { class: 'tool-lines' }, lines)]) : null,
    );
  }

  private toolRow(t: ToolInfo): HTMLElement {
    const job = this.term?.job;
    const running = job?.kind === 'install' && job.tool.id === t.id && this.jobRunning();
    const waiting = this.queue.includes(t.id);
    const login = t.kind === 'harness' && t.found ? (this.harnesses?.find((x) => x.id === t.id)?.login ?? []) : [];
    const off = this.busy !== null || this.jobRunning() || this.host.cell === null;
    const state = t.found ? (t.version ? cleanLine(t.version, 40) : 'found') : running ? 'installing…' : waiting ? 'waiting' : 'missing';
    const actions: Child[] = [];
    const how = t.install;
    if (canInstall(t) && how) {
      const sudo = how.kind === 'sudo' ? '; sudo asks for your password there' : '';
      actions.push(btn('Install', `Runs in a terminal here${sudo}`, () => void this.installOne(t), off || !this.host.linked));
    }
    if (login.length) {
      const root = this.host.store.host?.root;
      actions.push(btn('Sign in', `Opens ${cleanLine(argvText(login), 200)} in a terminal here`, () => void this.signIn(t.name, login), off || !root, 'btn btn-small btn-ghost'));
    }
    return h(
      'li',
      { class: 'tool', data: { found: String(t.found) } },
      dot(t.found ? 'ok' : 'todo'),
      h('span', { class: 'tool-name', text: cleanLine(t.name, 60) }),
      h('span', { class: 'tool-state', text: state }),
      h('span', { class: 'tool-chips' }, t.kind === 'runtime' && t.needed_by.length ? h('span', { class: 'tool-need', text: `for ${t.needed_by.map((n) => cleanLine(n, 40)).join(', ')}` }) : null),
      h('span', { class: 'tool-acts' }, actions),
    );
  }

  private drawTermHead(): void {
    const t = this.term;
    this.termWrap.hidden = t === null;
    if (!t) return;
    const job = t.job;
    const title =
      job.kind === 'basics'
        ? `sudo · tmux and curl on ${cleanLine(this.saved?.host ?? 'the host', 80)}`
        : job.kind === 'install'
          ? `install · ${cleanLine(job.tool.name, 60)}`
          : `sign in · ${cleanLine(job.name, 60)}`;
    const failed = t.detached && 'error' in t.detached ? t.detached.error : null;
    const state = failed !== null
      ? 'Did not start'
      : t.over
        ? t.over.code === 0
          ? 'Finished'
          : t.over.code === null
            ? 'Ended'
            : `Failed · exit ${t.over.code}`
        : 'Running';
    fill(
      this.termHead,
      h('span', { class: 'set-term-title', text: title }),
      h('span', { class: 'micro set-term-state', data: { over: String(t.over !== null), ok: String(t.over?.code === 0) }, text: state }),
      job.kind === 'basics' && !t.over ? tip('sudo asks for your password in this terminal.') : null,
      h(
        'span',
        { class: 'setup-acts' },
        job.kind === 'basics' ? null : btn('Show on Workbench', 'Go to this pane on the Workbench', () => this.host.showPane(job.pane), false, 'btn btn-small btn-ghost'),
        btn(t.over ? 'Close' : 'Stop', t.over ? 'Put this terminal away' : 'Stop what runs here', () => void this.closeJob(), false),
      ),
      failed !== null ? h('p', { class: 'tp-error', text: cleanLine(failed, 400) }) : null,
    );
  }

  /** The folds at the foot: Clean up, and the deck's folder with Uninstall. */
  private drawMaint(): void {
    const remote = this.mode() === 'remote';
    const items = this.sweep;
    const total = items?.reduce((n, i) => n + i.bytes, 0) ?? 0;
    const cleanHead = !this.onHost() || items === null ? 'Clean up' : items.length ? `Clean up · ${sizeText(total)}` : 'Clean up · nothing to free';
    // On this laptop, Clean up shows only when it found something to free.
    const clean = remote || (this.onHost() && items !== null && items.length > 0);
    const saved = this.backups?.length ?? 0;
    fill(
      this.maint,
      clean ? fold('set-clean', cleanHead, [this.cleanBody()], false, 'set-maint-fold') : null,
      remote ? fold('set-backup', saved ? `Backup · ${saved} saved` : 'Backup', [this.backupBody()], this.backupError !== '', 'set-maint-fold') : null,
      remote ? fold('set-folder', 'Folder and uninstall', [this.folderBody()], this.uninstallError !== '', 'set-maint-fold') : null,
    );
  }

  private backupBody(): Child[] {
    const host = cleanLine(this.saved?.host ?? 'the host', 80);
    const saved = this.hostSaved();
    const off = this.busy !== null || !saved || this.jobRunning();
    const list = this.backups;
    const now = Math.floor(Date.now() / 1000);
    return [
      h('p', {
        class: 'set-hint',
        text: "Saves the deck's tasks, schedules, manager history, settings and secrets from the VPS to this laptop. Workdirs, seeds, tools and running panes are not in it.",
      }),
      h(
        'div',
        { class: 'tp-row' },
        btn(
          this.busy === 'backup' ? 'Backing up…' : 'Back up now',
          saved ? `Copy the deck's state on ${host} to ~/.cyberspace/backups; the file holds secrets and only you can read it` : 'Save the host first',
          () => void this.backUp(),
          off,
          'btn btn-small btn-primary',
        ),
      ),
      this.backupError ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.backupError }) : null,
      this.backupsError ? h('p', { class: 'tp-error', text: this.backupsError }) : null,
      list === null || list.length === 0
        ? h('p', { class: 'set-hint', text: list === null ? 'Reading…' : 'No backups on this laptop yet.' })
        : h(
            'div',
            {},
            h('p', { class: 'set-hint', text: "A restore brings back the state of the date shown, and a backup file is only as safe as this laptop. Secrets that run a program or read deckd's environment never come back: you enter them again." }),
            h('ul', { class: 'backup-list' }, list.map((b) => this.backupRow(b, now, off, host))),
          ),
    ];
  }

  private backupRow(b: BackupEntry, now: number, off: boolean, host: string): HTMLElement {
    const restoring = this.busy === 'restore' && this.restoring === b.name;
    return h(
      'li',
      { class: 'backup-row' },
      h('code', { class: 'backup-name', text: b.name }),
      h('span', { class: 'backup-size', text: sizeText(b.bytes) }),
      h('span', { class: 'backup-date', text: shortWhen(b.modified, now), title: new Date(b.modified * 1000).toLocaleString() }),
      btn(restoring ? 'Restoring…' : 'Restore to this VPS', `Put this backup in place of the deck's state on ${host}`, () => void this.restore(b), off, 'btn btn-small btn-ghost'),
    );
  }

  private folderBody(): Child[] {
    const root = cleanLine(this.rootShown(), 200);
    const saved = this.hostSaved();
    return [
      h('p', { class: 'set-hint', text: `Everything the deck puts on the host lives in ${root}.` }),
      fold('set-layout', "What's inside", [
        h('dl', { class: 'facts set-layout' }, LAYOUT.map(([path, what]) => fact(path, what))),
        h('p', { class: 'set-hint', text: "Outside it: the systemd unit, Mutagen's agent (~/.mutagen), tmux's socket in /tmp, and what harness installers write." }),
      ]),
      h(
        'div',
        { class: 'tp-row' },
        btn(
          this.busy === 'uninstall' ? 'Uninstalling…' : 'Uninstall from VPS',
          saved ? `Stop deckd, remove its service and delete ${root}` : 'Save the host first',
          () => void this.uninstall(),
          this.busy !== null || !saved || this.jobRunning(),
          'btn btn-small btn-danger',
        ),
      ),
      this.uninstallError ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.uninstallError }) : null,
    ];
  }

  private cleanBody(): Child[] {
    const items = this.sweep;
    if (!this.onHost() || items === null) {
      return [
        this.onHost() && this.sweepError ? h('p', { class: 'tp-error', text: this.sweepError }) : null,
        h('p', { class: 'set-hint', text: this.onHost() ? 'Reading…' : this.mode() === 'remote' ? 'Once the deck on the VPS runs.' : 'Once deckd runs.' }),
      ];
    }
    const picked = items.filter((i) => this.picked.has(i.path));
    const pickedBytes = picked.reduce((n, i) => n + i.bytes, 0);
    const all = h('input', { attrs: { type: 'checkbox', 'aria-label': 'Pick all' } });
    all.checked = items.length > 0 && picked.length === items.length;
    all.indeterminate = picked.length > 0 && picked.length < items.length;
    all.addEventListener('change', () => {
      if (all.checked) for (const i of items) this.picked.add(i.path);
      else this.picked.clear();
      this.redraw();
    });
    const now = Math.floor(Date.now() / 1000);
    return [
      this.sweepError ? h('p', { class: 'tp-error', text: this.sweepError }) : null,
      this.freed !== null ? h('p', { class: 'set-note', attrs: { role: 'status' }, text: `Freed ${sizeText(this.freed)}.` }) : null,
      items.length === 0
        ? h('p', { class: 'set-hint', text: 'Nothing to clean up.' })
        : [
            h(
              'div',
              { class: 'sweep-bar' },
              h('label', { class: 'check' }, all, h('span', { text: picked.length ? `${picked.length} of ${items.length} · ${sizeText(pickedBytes)}` : `${items.length} unused item${items.length === 1 ? '' : 's'}` })),
              tip(`What the deck left in ${cleanLine(this.rootShown(), 200)} that nothing uses: workdirs with no workspace, seeds with no project, half-made copies, files of archived tasks, old logs.`),
              h(
                'span',
                { class: 'setup-acts' },
                btn(this.sweepLoading ? 'Checking…' : 'Check again', 'List what can go again', () => void this.loadSweep(), this.sweepLoading || this.busy !== null, 'btn btn-small btn-ghost'),
                btn(
                  this.busy === 'delete' ? 'Deleting…' : 'Delete',
                  picked.length > MAX_SWEEP ? `Pick at most ${MAX_SWEEP} at once` : 'Delete the picked items',
                  () => void this.deleteSwept(),
                  this.busy !== null || picked.length === 0 || picked.length > MAX_SWEEP,
                  'btn btn-small btn-danger',
                ),
              ),
            ),
            picked.length > MAX_SWEEP ? h('p', { class: 'tp-error', text: `Pick at most ${MAX_SWEEP} at once.` }) : null,
            h('ul', { class: 'sweep' }, items.map((i) => this.sweepRow(i, now))),
          ],
    ];
  }

  private sweepRow(i: SweepItem, now: number): HTMLElement {
    const box = h('input', { attrs: { type: 'checkbox', 'aria-label': `Pick ${cleanLine(i.path, 200)}` } });
    box.checked = this.picked.has(i.path);
    box.addEventListener('change', () => {
      if (box.checked) this.picked.add(i.path);
      else this.picked.delete(i.path);
      this.redraw();
    });
    return h(
      'li',
      { class: 'sweep-item', data: { kind: i.kind } },
      h(
        'label',
        { class: 'sweep-row', title: cleanLine(i.reason, 300) },
        box,
        h('span', { class: 'badge sweep-kind', text: SWEEP_WORDS[i.kind] }),
        h('code', { class: 'sweep-path', text: cleanLine(i.path, 300) }),
        h('span', { class: 'sweep-size', text: sizeText(i.bytes) }),
        h('span', { class: 'sweep-age', text: relTime(i.modified, now), title: 'Last change' }),
      ),
    );
  }

  /** Errors and notes, and Save or Revert once something changed. */
  private drawFoot(): void {
    const dirty = this.dirty();
    const off = this.busy !== null || this.saved === null;
    fill(
      this.foot,
      this.loadError ? h('p', { class: 'tp-error', text: this.loadError }) : null,
      this.error ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.error }) : null,
      this.note ? h('p', { class: 'set-note', text: this.note }) : null,
      dirty
        ? h(
            'div',
            { class: 'tp-buttons' },
            btn('Revert', 'Put back the saved settings', () => this.revert(), off, 'btn btn-ghost'),
            btn(this.busy === 'save' ? 'Saving…' : 'Save', 'Save; open terminals close and the link starts again', () => void this.save(), off, 'btn btn-primary'),
          )
        : null,
    );
  }
}

function sameForm(a: HostForm, b: HostForm | null): boolean {
  return b !== null && a.host === b.host && a.ssh_config === b.ssh_config && a.deck === b.deck;
}

/** " (exit 2)", or nothing when the code is unknown. */
function exitWords(code: number | null): string {
  return code === null ? '' : ` (exit ${code})`;
}

function field(label: string, control: HTMLElement, wide = false): HTMLElement {
  return h('label', { class: wide ? 'field set-wide' : 'field' }, h('span', { class: 'micro', text: label }), control);
}

function fact(k: string, v: string): Child[] {
  return [h('dt', { class: 'micro', text: k }), h('dd', { text: v })];
}

function btn(text: string, title: string, click: () => void, disabled: boolean, cls = 'btn btn-small'): HTMLButtonElement {
  return h('button', { class: cls, text, title, attrs: { type: 'button', disabled }, on: { click } });
}
