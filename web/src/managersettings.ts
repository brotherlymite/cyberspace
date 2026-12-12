// Settings → Manager and Settings → Telegram (SPEC 16, 17, 18; 19 steps 6
// and 7). deckd signs the manager in to ChatGPT itself: the window shows
// the link and the device code deckd gives, passes back the address you
// paste, and never sees a token. The
// bot token is write-only: the window can store, replace or remove it on the
// host, and only ever learns whether one is stored. A typed secret leaves its
// box as soon as it is sent.

import { deckCall, errorText, invoke } from './bridge.ts';
import { ask } from './confirm.ts';
import type { Activity } from './dock.ts';
import { byId, fill, h, type Child } from './dom.ts';
import { CHATGPT, CHATGPT_BROWSER, countdown, isHttpsUrl, loginCode, loginInputProblem, loginRunning, secretProblem, settingsProblem } from './managerdata.ts';
import type { Store } from './store.ts';
import { cleanLine } from './text.ts';
import { dot, fold, moreButton, tip, type DotState } from './ui.ts';
import type { LoginPhase, LoginProvider, LoginState, ManagerSettings, PairCode, ProviderId, SecretName, TelegramState, TelegramStatus } from './types.ts';
import { opt, parseLoginProviders, parseManagerSettings, parseNull, parsePairCode, parseProviderId, parseTelegramStatus } from './wire.ts';

export interface PanelHost {
  readonly store: Store;
  readonly linked: boolean;
  log(entry: Activity): void;
}

/** The voices of live calls; deckd takes no other name. */
const VOICES = [
  'sol', 'arbor', 'aube', 'breeze', 'bubbie', 'cove', 'ember', 'haetsal', 'hanul', 'himari', 'juniper', 'leher', 'maple',
  'marin', 'miko', 'neer', 'porto', 'rindo', 'rio', 'rivage', 'selva', 'sonna', 'spruce', 'tinta', 'vale', 'viola',
] as const;
/** The sign-in ids, checked once. */
const SIGN_IN = parseProviderId(CHATGPT);
const SIGN_IN_BROWSER = parseProviderId(CHATGPT_BROWSER);
/** While a pairing code waits, the Telegram tab asks for the status every this many seconds. */
const POLL_EVERY_S = 2;
const BOTFATHER = 'https://t.me/BotFather';

interface ButtonSpec {
  text: string;
  title: string;
  click: () => void;
  disabled: boolean;
  /** Classes beyond `btn btn-small`. */
  kind?: 'primary' | 'ghost' | 'danger';
}

function button(b: ButtonSpec): HTMLButtonElement {
  return h('button', {
    class: `btn btn-small${b.kind ? ` btn-${b.kind}` : ''}`,
    text: b.text,
    title: b.title,
    attrs: { type: 'button', disabled: b.disabled },
    on: { click: b.click },
  });
}

function field(label: string, control: HTMLElement, wide = false, help = ''): HTMLElement {
  return h('label', { class: wide ? 'field set-wide' : 'field' }, h('span', { class: 'micro field-head' }, label, help ? tip(help) : null), control);
}

function textInput(label: string, placeholder: string, max: number): HTMLInputElement {
  return h('input', { class: 'input', attrs: { maxlength: max, spellcheck: 'false', autocomplete: 'off', placeholder, 'aria-label': label } });
}

/** "15:30" today, "Dec 11, 15:30" on another day. */
function when(unix: number): string {
  const d = new Date(unix * 1000);
  const time = d.toLocaleTimeString('en-GB', { hour: '2-digit', minute: '2-digit' });
  return d.toDateString() === new Date().toDateString() ? time : `${d.toLocaleDateString('en-US', { month: 'short', day: 'numeric' })}, ${time}`;
}

async function copy(text: string, b: HTMLButtonElement, label = 'Copy'): Promise<void> {
  try {
    await navigator.clipboard.writeText(text);
    b.textContent = 'Copied';
  } catch {
    b.textContent = 'Select and copy';
  }
  window.setTimeout(() => {
    b.textContent = label;
  }, 1500);
}

function copyButton(text: string): HTMLButtonElement {
  const b = h('button', { class: 'btn btn-small', text: 'Copy', title: 'Copy to the clipboard', attrs: { type: 'button' } });
  b.addEventListener('click', () => void copy(text, b));
  return b;
}

/** A line of text to copy, with its Copy button. */
function copyLine(text: string): HTMLElement {
  return h('div', { class: 'set-code' }, h('code', { text }), copyButton(text));
}

/** A line with the turning Working ring: something runs elsewhere. */
function waitLine(text: string): HTMLElement {
  return h('p', { class: 'tg-wait' }, h('span', { class: 'tg-spin', attrs: { 'aria-hidden': 'true' } }), h('span', { text }));
}

// ---- a write-only secret ----

interface SecretSpec {
  name: SecretName;
  /** What it is, like "bot token". */
  what: string;
  placeholder: string;
  host: PanelHost;
  /** The secret was stored or removed: read the state again. Never throws; the panel shows its own errors. */
  done(): Promise<unknown>;
}

/**
 * A secret on the host, shown only as stored or not: Replace and Remove, or
 * a password box to add one. Its element is drawn only when its own state
 * changes, so typing is never cut by a redraw of the page.
 */
class SecretBox {
  readonly el = h('div', { class: 'secret' });
  private readonly spec: SecretSpec;
  private readonly input: HTMLInputElement;
  private stored: boolean | null = null;
  private editing = false;
  private busy: 'save' | 'remove' | null = null;
  private error = '';
  private sig = '';

  constructor(spec: SecretSpec) {
    this.spec = spec;
    this.input = h('input', {
      class: 'input secret-input',
      attrs: { type: 'password', autocomplete: 'off', spellcheck: 'false', maxlength: 4096, placeholder: spec.placeholder, 'aria-label': spec.what },
    });
    this.input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        void this.save();
      } else if (e.key === 'Escape' && this.stored) {
        e.preventDefault();
        this.cancel();
      }
    });
  }

  /** What deckd says: stored or not, or null when it is not known. */
  draw(stored: boolean | null): void {
    this.stored = stored;
    const linked = this.spec.host.linked;
    const sig = `${stored}|${this.editing}|${this.busy}|${this.error}|${linked}`;
    if (sig === this.sig) return;
    this.sig = sig;
    const what = this.spec.what;
    const open = this.editing || stored === false;
    fill(
      this.el,
      h(
        'div',
        { class: 'secret-row' },
        dot(stored === null ? 'off' : stored ? 'ok' : 'todo'),
        h('span', { class: 'secret-state', text: stored === null ? `${what}: not known yet` : stored ? `${what[0]?.toUpperCase() ?? ''}${what.slice(1)} stored` : `No ${what}` }),
        stored && !this.editing
          ? moreButton(`${what} actions`, () => [
              { text: 'Replace…', title: `Type a new ${what}`, click: () => this.edit(), disabled: !linked || this.busy !== null },
              { text: this.busy === 'remove' ? 'Removing…' : 'Remove…', title: `Delete the ${what} on the host`, click: () => void this.remove(), disabled: !linked || this.busy !== null, danger: true },
            ])
          : null,
      ),
      open
        ? h(
            'div',
            { class: 'secret-edit' },
            this.input,
            button({ text: this.busy === 'save' ? 'Saving…' : 'Save', title: `Store the ${what} on the host; it is never shown again`, click: () => void this.save(), disabled: !linked || this.busy !== null || stored === null, kind: 'primary' }),
            stored ? button({ text: 'Cancel', title: `Keep the stored ${what}`, click: () => this.cancel(), disabled: this.busy !== null, kind: 'ghost' }) : null,
          )
        : null,
      this.error ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.error }) : null,
    );
  }

  private redraw(): void {
    this.sig = '';
    this.draw(this.stored);
  }

  private edit(): void {
    this.editing = true;
    this.error = '';
    this.redraw();
    this.input.focus();
  }

  private cancel(): void {
    this.input.value = '';
    this.editing = false;
    this.error = '';
    this.redraw();
  }

  private async save(): Promise<void> {
    if (this.busy || !this.spec.host.linked) return;
    const value = this.input.value.trim();
    const problem = secretProblem(value);
    if (problem) {
      this.error = problem;
      this.redraw();
      return;
    }
    this.busy = 'save';
    this.error = '';
    this.redraw();
    try {
      parseNull(await deckCall({ cmd: 'secret_set', args: { name: this.spec.name, value } }), 'secret set');
      this.input.value = '';
      this.editing = false;
      this.spec.host.log({ text: `Stored the ${this.spec.what} on the host.` });
      await this.spec.done();
    } catch (e) {
      // deckd's errors never hold the value.
      this.error = `Could not store the ${this.spec.what}: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = null;
      this.redraw();
    }
  }

  private async remove(): Promise<void> {
    if (this.busy) return;
    if (!(await ask(`Remove the ${this.spec.what} from the host? What needs it stops working until you store a new one.`, 'Remove', true))) return;
    this.busy = 'remove';
    this.error = '';
    this.redraw();
    try {
      parseNull(await deckCall({ cmd: 'secret_clear', args: { name: this.spec.name } }), 'secret clear');
      this.spec.host.log({ text: `Removed the ${this.spec.what} from the host.` });
      await this.spec.done();
    } catch (e) {
      this.error = `Could not remove the ${this.spec.what}: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = null;
      this.redraw();
    }
  }
}

// ---- Settings → Manager ----

type ManagerBusy = 'load' | 'save' | null;
/** What the Sign in section waits for. Cancel has its own flag, so it works while a call is out. */
type SignBusy = 'providers' | 'start' | 'input' | 'logout' | 'open' | null;

const LOGIN_WORDS: Record<LoginPhase, string> = {
  starting: 'Starting',
  open: 'In your browser',
  input: 'Needs your answer',
  done: 'Signed in',
  failed: 'Failed',
};

export class ManagerPanel {
  private readonly el = byId('settings-manager');
  private readonly host: PanelHost;
  private readonly modelIn = textInput('Model', 'gpt-5.5', 80);
  private readonly voiceIn = textInput('Voice', 'sol', 80);
  private readonly tokensIn = h('input', { class: 'input', attrs: { type: 'number', min: 0, step: 1000, 'aria-label': 'Tokens a day' } });
  private readonly minutesIn = h('input', { class: 'input', attrs: { type: 'number', min: 0, max: 1440, step: 1, 'aria-label': 'Voice minutes a day' } });
  private readonly quietFromIn = h('input', { class: 'input', attrs: { type: 'time', 'aria-label': 'Quiet from' } });
  private readonly quietToIn = h('input', { class: 'input', attrs: { type: 'time', 'aria-label': 'Quiet until' } });
  private readonly zoneIn = h('input', { class: 'input', attrs: { list: 'mgr-zones', spellcheck: 'false', autocomplete: 'off', placeholder: "the host's", 'aria-label': 'Time zone' } });
  private readonly zones = h('datalist', { attrs: { id: 'mgr-zones' } });
  private readonly loginBox = h('div', { class: 'mgr-login-box' });
  private readonly providersBox = h('div', { class: 'mgr-providers' });
  /** The address you paste. Kept across redraws, so typing is never cut. */
  private readonly answerIn = h('input', {
    class: 'input',
    attrs: { maxlength: 4096, spellcheck: 'false', autocomplete: 'off', placeholder: 'http://localhost:1455/auth/callback?code=…', 'aria-label': 'The address the browser ended on' },
  });
  private readonly foot = h('div', { class: 'set-foot' });

  private visible = false;
  /** Settings shows, on any section. */
  private screen = false;
  private saved: ManagerSettings | null = null;
  /** The deckd boot the settings were read from. */
  private loadedBoot: number | null = null;
  private busy: ManagerBusy = null;
  private error = '';
  private note = '';
  private sig = '';

  private providers: LoginProvider[] | null = null;
  /** The deckd boot the providers were read from. */
  private providersBoot: number | null = null;
  /** The finished sign-in the providers were read after; a newer one reads them again. */
  private settled: LoginState | null = null;
  /** A finished sign-in you closed. */
  private closed: LoginState | null = null;
  /** The prompt you answered; deckd's next step replaces it. */
  private answered: LoginState | null = null;
  /** You cancelled: close the box once the sign-in ends. */
  private cancelling = false;
  private signBusy: SignBusy = null;
  private signError = '';
  private signSig = '';

  constructor(host: PanelHost) {
    this.host = host;
    const inputs = [this.modelIn, this.voiceIn, this.tokensIn, this.minutesIn, this.quietFromIn, this.quietToIn, this.zoneIn];
    for (const input of inputs) {
      input.addEventListener('input', () => this.redraw());
      input.addEventListener('change', () => this.redraw());
    }
    this.answerIn.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        void this.answer();
      }
    });
    const voices = h('datalist', { attrs: { id: 'mgr-voices' } }, VOICES.map((v) => h('option', { attrs: { value: v } })));
    this.voiceIn.setAttribute('list', 'mgr-voices');
    fill(
      this.el,
      h(
        'div',
        { class: 'set-page' },
        h(
          'section',
          { class: 'set-sec' },
          h(
            'div',
            { class: 'set-row' },
            h('h2', { class: 'set-title', text: 'ChatGPT' }),
            tip("The manager signs in to ChatGPT (Plus or Pro) on its own and uses your plan, no API key. You finish the sign-in in your laptop's browser; the tokens stay on the host in the deck's secret store. Text and voice both use this sign-in."),
          ),
          this.loginBox,
          this.providersBox,
        ),
        h(
          'section',
          { class: 'set-sec' },
          fold('mgr-advanced', 'Advanced: model, voice, budgets, quiet hours', [
            h('div', { class: 'set-grid' }, field('Model', this.modelIn), field('Voice', this.voiceIn)),
            voices,
            h('div', { class: 'set-grid' }, field('Tokens a day', this.tokensIn, false, '0 means no limit.'), field('Voice minutes a day', this.minutesIn, false, '0 turns voice off.')),
            h(
              'div',
              { class: 'set-grid set-grid-3' },
              field('Quiet from', this.quietFromIn, false, 'In quiet hours only errors reach Telegram; the rest comes as one digest after. Leave both empty for none.'),
              field('Until', this.quietToIn),
              field('Time zone', this.zoneIn),
            ),
            this.zones,
          ]),
          this.foot,
        ),
      ),
    );
  }

  /** `visible`: this section is open. `screen`: Settings shows, so the sign-ins load for the dot in the list. */
  setVisible(visible: boolean, screen: boolean): void {
    const wasScreen = this.screen;
    this.screen = screen;
    // The sign-in may have expired or been renewed meanwhile.
    if (screen && !wasScreen) this.providersBoot = null;
    if (visible === this.visible) return;
    this.visible = visible;
    this.el.hidden = !visible;
    if (!visible) return;
    if (this.zones.childElementCount === 0) this.zones.replaceChildren(...Intl.supportedValuesOf('timeZone').map((z) => h('option', { attrs: { value: z } })));
    this.sig = '';
    this.signSig = '';
    if (!this.dirty()) this.loadedBoot = null;
    this.render();
  }

  /** The dot and words of this section in the list. */
  status(): { dot: DotState; text: string } {
    const list = this.host.linked ? this.providers : null;
    if (!list) return { dot: 'off', text: '' };
    const signed = list.find((p) => p.authenticated);
    if (!signed) return { dot: 'todo', text: 'Sign in' };
    return { dot: 'ok', text: cleanLine(signed.account ?? 'ChatGPT', 24) };
  }

  render(): void {
    if (!this.screen) return;
    const boot = this.host.linked ? this.host.store.boot : null;
    const login = this.login();
    const ended = login !== null && !loginRunning(login);
    if (boot !== null && this.signBusy === null && (boot !== this.providersBoot || (ended && login !== this.settled))) {
      this.providersBoot = boot;
      void this.loadProviders();
    }
    if (!this.visible) return;
    if (boot !== null && boot !== this.loadedBoot && this.busy === null) {
      this.loadedBoot = boot;
      void this.load();
    }
    if (this.cancelling && ended) {
      this.cancelling = false;
      this.closed = login;
    }
    this.drawSignIn();
    const sig = JSON.stringify([this.saved, this.busy, this.error, this.note, this.host.linked, this.dirty(), this.formProblem()]);
    if (sig === this.sig) return;
    this.sig = sig;
    this.drawFoot();
  }

  private redraw(): void {
    this.note = '';
    this.render();
  }

  /** The sign-in deckd runs or last ran, when linked. */
  private login(): LoginState | null {
    return this.host.linked ? this.host.store.managerLogin : null;
  }

  private async load(): Promise<void> {
    if (!this.host.linked) return;
    this.busy = 'load';
    this.render();
    try {
      this.fill(parseManagerSettings(await deckCall({ cmd: 'manager_settings_get' })));
      this.error = '';
    } catch (e) {
      this.error = `Could not read the manager settings: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = null;
      this.render();
    }
  }

  private fill(s: ManagerSettings): void {
    this.saved = s;
    this.modelIn.value = s.model ?? '';
    this.voiceIn.value = s.voice ?? '';
    this.tokensIn.value = String(s.daily_tokens);
    this.minutesIn.value = String(s.daily_voice_minutes);
    this.quietFromIn.value = s.quiet_from ?? '';
    this.quietToIn.value = s.quiet_to ?? '';
    this.zoneIn.value = s.time_zone ?? '';
  }

  /** The settings as typed, or why they cannot be. Keys in the order parseManagerSettings makes them, so `dirty` can compare. */
  private form(): { settings: ManagerSettings } | { problem: string } {
    const whole = (input: HTMLInputElement, what: string, max: number): number | string => {
      const n = Number(input.value.trim());
      return input.value.trim() !== '' && Number.isSafeInteger(n) && n >= 0 && n <= max ? n : `${what} must be a whole number from 0 to ${max}.`;
    };
    const tokens = whole(this.tokensIn, 'Tokens a day', Number.MAX_SAFE_INTEGER);
    if (typeof tokens === 'string') return { problem: tokens };
    const minutes = whole(this.minutesIn, 'Voice minutes a day', 1440);
    if (typeof minutes === 'string') return { problem: minutes };
    const text = (input: HTMLInputElement): string | undefined => input.value.trim() || undefined;
    const settings: ManagerSettings = {
      ...opt('model', text(this.modelIn)),
      ...opt('voice', text(this.voiceIn)),
      daily_tokens: tokens,
      daily_voice_minutes: minutes,
      ...opt('quiet_from', text(this.quietFromIn)),
      ...opt('quiet_to', text(this.quietToIn)),
      ...opt('time_zone', text(this.zoneIn)),
    };
    const problem = settingsProblem(settings);
    return problem ? { problem } : { settings };
  }

  private formProblem(): string | null {
    const f = this.form();
    return 'problem' in f ? f.problem : null;
  }

  private dirty(): boolean {
    const s = this.saved;
    if (!s) return false;
    const f = this.form();
    return !('settings' in f) || JSON.stringify(f.settings) !== JSON.stringify(s);
  }

  private async save(): Promise<void> {
    const f = this.form();
    if (this.busy || !('settings' in f)) return;
    this.busy = 'save';
    this.error = '';
    this.note = '';
    this.render();
    try {
      this.fill(parseManagerSettings(await deckCall({ cmd: 'manager_settings_set', args: f.settings })));
      this.note = 'Saved. The next turn uses these settings.';
      this.host.log({ text: 'Saved the manager settings.' });
    } catch (e) {
      this.error = `Could not save the manager settings: ${cleanLine(errorText(e), 300)}`;
    } finally {
      this.busy = null;
      this.render();
    }
  }

  // ---- sign in ----

  /** Run one sign-in call; its error shows in the Sign in section. */
  private async signAct(busy: Exclude<SignBusy, null>, what: string, work: () => Promise<void>): Promise<boolean> {
    if (this.signBusy) return false;
    this.signBusy = busy;
    this.signError = '';
    this.render();
    try {
      await work();
      return true;
    } catch (e) {
      this.signError = `Could not ${what}: ${cleanLine(errorText(e), 300)}`;
      return false;
    } finally {
      this.signBusy = null;
      this.render();
    }
  }

  /** Read whether the manager is signed in, and as whom. */
  private async loadProviders(): Promise<void> {
    if (!this.host.linked) return;
    this.settled = this.login();
    await this.signAct('providers', 'ask deckd for the sign-in', async () => {
      this.providers = parseLoginProviders(await deckCall({ cmd: 'manager_login_providers' }));
    });
  }

  private retryProviders(): void {
    this.providersBoot = null;
    this.render();
  }

  /**
   * Start the ChatGPT sign-in: `chatgpt` begins with a device code,
   * `chatgpt-browser` with the browser link (and replaces a device code
   * that waits). Every event names `chatgpt`.
   */
  private async signIn(provider: ProviderId): Promise<void> {
    const running = loginRunning(this.login());
    if (this.signBusy || (running && provider !== SIGN_IN_BROWSER)) return;
    const store = this.host.store;
    this.answerIn.value = '';
    this.cancelling = false;
    // Shown until deckd's own `starting` event comes.
    store.managerLogin = { provider: SIGN_IN, phase: 'starting' };
    const ok = await this.signAct('start', 'start the ChatGPT sign-in', async () => {
      parseNull(await deckCall({ cmd: 'manager_login', args: { provider } }), 'manager login');
    });
    const now = store.managerLogin;
    if (!ok && now?.phase === 'starting') {
      // deckd refused before it began: no event comes, so the box shows why.
      const failed: LoginState = { provider: SIGN_IN, phase: 'failed', error: this.signError };
      store.managerLogin = failed;
      this.settled = failed;
      this.signError = '';
      this.render();
    }
  }

  private async answer(): Promise<void> {
    const login = this.login();
    if (!login || login.phase !== 'input' || login === this.answered || this.signBusy) return;
    const problem = loginInputProblem(this.answerIn.value);
    if (problem) {
      this.signError = problem;
      this.signSig = '';
      this.render();
      return;
    }
    const value = this.answerIn.value.trim();
    const ok = await this.signAct('input', 'send the address to deckd', async () => {
      parseNull(await deckCall({ cmd: 'manager_login_input', args: { provider: login.provider, value } }), 'manager login input');
    });
    if (!ok) return;
    this.answerIn.value = '';
    if (this.login() === login) this.answered = login;
    this.render();
  }

  /** Stop the sign-in. It works while another call is out: the sign-in may still be starting. */
  private async cancel(): Promise<void> {
    if (this.cancelling) return;
    this.cancelling = true;
    this.signError = '';
    this.render();
    try {
      parseNull(await deckCall({ cmd: 'manager_login_cancel' }), 'manager login cancel');
    } catch (e) {
      this.cancelling = false;
      this.signError = `Could not cancel the sign-in: ${cleanLine(errorText(e), 300)}`;
    }
    this.render();
  }

  private close(login: LoginState): void {
    this.closed = login;
    this.signError = '';
    this.render();
  }

  private async signOut(p: LoginProvider): Promise<void> {
    if (!(await ask("Sign the manager out of ChatGPT? The deck forgets its own ChatGPT tokens; nothing else is signed out.", 'Sign out', true))) return;
    const ok = await this.signAct('logout', 'sign out of ChatGPT', async () => {
      parseNull(await deckCall({ cmd: 'manager_logout', args: { provider: p.id } }), 'manager logout');
      this.host.log({ text: 'Signed the manager out of ChatGPT.' });
    });
    if (ok) await this.loadProviders();
  }

  /** Open the sign-in page with the laptop's browser; the app core takes https links only. */
  private async openLink(url: string): Promise<void> {
    await this.signAct('open', 'open the link', async () => {
      parseNull(await invoke('open_url', { url }), 'open url');
    });
  }

  /** Drawn only when its own state changes, so the answer box keeps its focus and text. */
  private drawSignIn(): void {
    const all = this.login();
    const login = all === this.closed ? null : all;
    const sig = JSON.stringify([this.providers, this.signBusy, this.signError, login, login !== null && login === this.answered, this.cancelling, this.host.linked, loginRunning(all)]);
    if (sig === this.signSig) return;
    this.signSig = sig;
    // The error goes next to what it is about: the running sign-in, or the list.
    const error = this.signError ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.signError }) : null;
    const inBox = login !== null && loginRunning(login);
    this.drawLogin(login, inBox ? error : null);
    this.drawProviders(loginRunning(all), inBox ? null : error);
  }

  private drawLogin(login: LoginState | null, error: Child): void {
    this.loginBox.hidden = login === null;
    if (!login) {
      fill(this.loginBox);
      return;
    }
    const linked = this.host.linked;
    const body: Child[] = [];
    // A running sign-in has Cancel; a finished one says what to do next.
    let acts: Child[] = [];
    switch (login.phase) {
      case 'starting':
        body.push(waitLine('Starting the sign-in on the host…'));
        break;
      case 'open':
      case 'input':
        body.push(this.loginSteps(login));
        break;
      case 'done':
        body.push(h('p', { class: 'set-hint', text: login.instructions ? `${cleanLine(login.instructions, 200)}. Ready from the next message.` : 'Ready from the next message.' }));
        acts = [button({ text: 'Done', title: 'Close this box', click: () => this.close(login), disabled: false, kind: 'primary' })];
        break;
      case 'failed':
        body.push(h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: login.error ? cleanLine(login.error, 300) : 'The sign-in stopped.' }));
        acts = [
          button({ text: 'Try again', title: 'Start the ChatGPT sign-in again', click: () => void this.signIn(SIGN_IN), disabled: !linked || this.signBusy !== null, kind: 'primary' }),
          button({ text: 'Close', title: 'Close this box', click: () => this.close(login), disabled: false, kind: 'ghost' }),
        ];
        break;
      default: {
        const _exhaustive: never = login.phase;
        return _exhaustive;
      }
    }
    fill(
      this.loginBox,
      h(
        'div',
        { class: 'mgr-login', data: { phase: login.phase } },
        h(
          'div',
          { class: 'mgr-login-head' },
          h('span', { class: 'mgr-login-title', text: login.phase === 'done' ? 'Signed in to ChatGPT' : 'Sign in with ChatGPT' }),
          h('span', { class: 'micro mgr-login-word', data: { phase: login.phase }, text: LOGIN_WORDS[login.phase] }),
        ),
        body,
        error,
        h(
          'div',
          { class: 'tp-row' },
          loginRunning(login)
            ? button({ text: this.cancelling ? 'Cancelling…' : 'Cancel', title: 'Stop this sign-in', click: () => void this.cancel(), disabled: !linked || this.cancelling, kind: 'ghost' })
            : acts,
        ),
      ),
    );
  }

  /** The link to open, the code to enter there, and the paste box when the sign-in asks. All of it is untrusted text. */
  private loginSteps(login: LoginState): Child[] {
    const out: Child[] = [];
    const url = login.url ? cleanLine(login.url, 8192) : '';
    const instructions = login.instructions ? cleanLine(login.instructions, 300) : '';
    const code = instructions ? loginCode(instructions) : null;
    if (code) {
      out.push(h('div', { class: 'mgr-code-row' }, h('div', { class: 'mgr-code', text: code, attrs: { 'aria-label': `Code ${code.split('').join(' ')}` } }), copyButton(code)));
    } else if (instructions) {
      out.push(h('p', { class: 'mgr-instr', text: instructions }));
    }
    if (url) {
      const open = h('button', {
        class: 'btn btn-small btn-primary',
        text: this.signBusy === 'open' ? 'Opening…' : 'Open sign-in page',
        title: "Open the page in this laptop's browser",
        attrs: { type: 'button', disabled: this.signBusy !== null || !isHttpsUrl(url) },
        on: { click: () => void this.openLink(url) },
      });
      const copyLink = h('button', { class: 'btn btn-small btn-ghost', text: 'Copy link', title: 'To open it on another machine', attrs: { type: 'button' } });
      copyLink.addEventListener('click', () => void copy(url, copyLink, 'Copy link'));
      out.push(h('div', { class: 'tp-row' }, open, copyLink), fold('mgr-url', 'Details', [h('code', { class: 'set-inline', text: url })]));
    }
    if (login.phase !== 'input') {
      out.push(
        waitLine('Waiting for you in the browser…'),
        h(
          'div',
          { class: 'tp-row' },
          button({
            text: 'Use a browser link instead',
            title: 'For an account without device codes: sign in with a link, then paste the address the browser ends on',
            click: () => void this.signIn(SIGN_IN_BROWSER),
            disabled: !this.host.linked || this.signBusy !== null,
            kind: 'ghost',
          }),
        ),
      );
    } else if (login === this.answered) {
      out.push(waitLine('Sent. Checking it on the host…'));
    } else {
      out.push(
        h(
          'div',
          { class: 'set-row' },
          h('p', { class: 'mgr-prompt', text: login.prompt ? cleanLine(login.prompt, 300) : 'Paste the address the browser ended on.' }),
          tip('After you sign in, the browser goes to a localhost:1455 page that does not load. That is expected: copy the whole address from the address bar and paste it here.'),
        ),
        h(
          'div',
          { class: 'secret-edit' },
          this.answerIn,
          button({ text: this.signBusy === 'input' ? 'Sending…' : 'Send', title: 'Send the address to deckd on the host', click: () => void this.answer(), disabled: !this.host.linked || this.signBusy !== null, kind: 'primary' }),
        ),
      );
    }
    return out;
  }

  private drawProviders(running: boolean, error: Child): void {
    if (!this.host.linked) {
      fill(this.providersBox, h('p', { class: 'set-hint', text: 'Shows once the app reaches deckd.' }));
      return;
    }
    const list = this.providers;
    if (!list) {
      fill(
        this.providersBox,
        this.signBusy === 'providers' ? waitLine('Asking deckd…') : null,
        error,
        this.signBusy === null ? h('div', { class: 'tp-row' }, button({ text: 'Try again', title: 'Ask deckd again', click: () => this.retryProviders(), disabled: false, kind: 'ghost' })) : null,
      );
      return;
    }
    const locked = this.signBusy !== null || running;
    fill(this.providersBox, h('div', { class: 'mgr-list' }, list.map((p) => this.providerRow(p, locked))), error);
  }

  /** The sign-in: who is signed in with Sign out, or the button that starts it. */
  private providerRow(p: LoginProvider, locked: boolean): HTMLElement {
    const who = p.account ? cleanLine(p.account, 120) : cleanLine(p.name, 80);
    return h(
      'div',
      { class: 'mgr-prov', data: { signed: String(p.authenticated) } },
      dot(p.authenticated ? 'ok' : 'off'),
      h('span', { class: 'mgr-prov-name' }, h('span', { text: p.authenticated ? `Signed in as ${who}` : 'Not signed in' })),
      h(
        'span',
        { class: 'setup-acts' },
        p.authenticated
          ? moreButton('ChatGPT sign-in actions', () => [
              { text: this.signBusy === 'logout' ? 'Signing out…' : 'Sign out…', click: () => void this.signOut(p), disabled: locked, danger: true },
            ])
          : button({ text: 'Sign in with ChatGPT', title: 'Sign the manager in with your ChatGPT Plus or Pro account', click: () => void this.signIn(SIGN_IN), disabled: locked || !p.available, kind: 'primary' }),
      ),
    );
  }

  /** Errors, notes, and Save or Revert once a field changed. */
  private drawFoot(): void {
    const linked = this.host.linked;
    const dirty = this.dirty();
    const problem = dirty ? this.formProblem() : null;
    const off = !linked || this.busy !== null || this.saved === null;
    fill(
      this.foot,
      !linked ? h('p', { class: 'set-hint', text: 'Shows once the app reaches deckd.' }) : null,
      problem ? h('p', { class: 'tp-error', text: problem }) : null,
      this.error ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.error }) : null,
      this.note ? h('p', { class: 'set-note', attrs: { role: 'status' }, text: this.note }) : null,
      dirty
        ? h(
            'div',
            { class: 'tp-buttons' },
            h('button', {
              class: 'btn btn-ghost',
              text: 'Revert',
              title: 'Put back the saved settings',
              attrs: { type: 'button', disabled: off },
              on: {
                click: () => {
                  if (this.saved) this.fill(this.saved);
                  this.error = '';
                  this.redraw();
                },
              },
            }),
            h('button', {
              class: 'btn btn-primary',
              text: this.busy === 'save' ? 'Saving…' : 'Save',
              title: 'Save the manager settings in deckd',
              attrs: { type: 'button', disabled: off || problem !== null },
              on: { click: () => void this.save() },
            }),
          )
        : null,
    );
  }
}

// ---- Settings → Telegram ----

type TelegramBusy = 'load' | 'pair' | 'unpair' | 'test' | null;

export class TelegramPanel {
  private readonly el = byId('settings-telegram');
  private readonly host: PanelHost;
  private readonly token: SecretBox;
  private readonly statusBox = h('div', { class: 'tg-status' });
  private readonly pairBox = h('div', { class: 'tg-pair' });
  private readonly muteBox = h('div', { class: 'set-live' });
  private readonly foot = h('div', { class: 'set-foot' });
  /** The countdown of the pairing code, updated each second. */
  private readonly codeLeft = h('span', { class: 'tg-left' });
  /** How to make a bot: open until a token is stored. */
  private readonly howto = fold(
    'tg-howto',
    'How to get a token',
    [
      h(
        'p',
        { class: 'set-hint' },
        'In Telegram, open ',
        h('code', { class: 'set-inline', text: '@BotFather' }),
        ', send ',
        h('code', { class: 'set-inline', text: '/newbot' }),
        ' and paste the token it gives you. A reference like ',
        h('code', { class: 'set-inline', text: 'env:TELEGRAM_BOT_TOKEN' }),
        ' works too.',
      ),
      copyLine(BOTFATHER),
    ],
    true,
  );

  private visible = false;
  /** Settings shows, on any section. */
  private screen = false;
  private loadedBoot: number | null = null;
  private busy: TelegramBusy = null;
  private error = '';
  private note = '';
  private code: PairCode | null = null;
  private poll: number | undefined;
  private sig = '';

  constructor(host: PanelHost) {
    this.host = host;
    this.token = new SecretBox({
      name: 'telegram_token',
      what: 'bot token',
      placeholder: 'Paste the bot token',
      host,
      done: () => this.refresh(),
    });
    fill(
      this.el,
      h(
        'div',
        { class: 'set-page' },
        h(
          'section',
          { class: 'set-sec' },
          h('div', { class: 'set-row' }, h('h2', { class: 'set-title', text: 'Telegram bot' }), tip('deckd keeps the token on the host and polls Telegram, so nothing listens on a port. Voice notes are transcribed on the VPS.')),
          this.statusBox,
          this.token.el,
          this.pairBox,
          this.muteBox,
          this.howto,
          this.foot,
        ),
      ),
    );
  }

  /** `visible`: this section is open. `screen`: Settings shows, so the status loads for the dot in the list. */
  setVisible(visible: boolean, screen: boolean): void {
    if (screen && !this.screen) this.loadedBoot = null;
    this.screen = screen;
    if (visible === this.visible) return;
    this.visible = visible;
    this.el.hidden = !visible;
    if (!visible) {
      this.stopPoll();
      return;
    }
    this.sig = '';
    this.render();
  }

  /** The dot and words of this section in the list. */
  status(): { dot: DotState; text: string } {
    const status = this.host.linked ? this.host.store.telegram : null;
    if (!status) return { dot: 'off', text: '' };
    const words: Record<TelegramState, { dot: DotState; text: string }> = {
      off: { dot: 'todo', text: 'No bot' },
      unpaired: { dot: 'todo', text: 'Not paired' },
      paired: { dot: 'ok', text: 'Paired' },
      error: { dot: 'warn', text: 'Error' },
    };
    return words[status.state];
  }

  render(): void {
    if (!this.screen) return;
    const boot = this.host.linked ? this.host.store.boot : null;
    if (boot !== null && boot !== this.loadedBoot && this.busy === null) {
      this.loadedBoot = boot;
      void this.refresh();
    }
    if (!this.visible) return;
    const status = this.host.linked ? this.host.store.telegram : null;
    if (status?.state === 'paired' && this.code) {
      this.code = null;
      this.note = `Paired with ${cleanLine(status.paired_name ?? 'you', 80)}.`;
      this.host.log({ text: `Telegram is paired with ${cleanLine(status.paired_name ?? 'you', 80)}.` });
    }
    if (this.code && this.code.expires <= Date.now() / 1000) this.code = null;
    this.syncPoll();
    this.token.draw(status ? status.state !== 'off' : null);
    const sig = JSON.stringify([status, this.busy, this.error, this.note, this.code, this.host.linked]);
    if (sig === this.sig) return;
    this.sig = sig;
    this.drawStatus(status);
    this.drawPair(status);
    this.drawMute(status);
    fill(
      this.foot,
            this.error ? h('p', { class: 'tp-error', attrs: { role: 'alert' }, text: this.error }) : null,
      this.note ? h('p', { class: 'set-note', attrs: { role: 'status' }, text: this.note }) : null,
    );
  }

  /** Read the status from deckd; events keep it fresh after that. */
  private async refresh(): Promise<void> {
    if (!this.host.linked) return;
    await this.act('load', 'read the Telegram status', async () => {
      this.host.store.telegram = parseTelegramStatus(await deckCall({ cmd: 'telegram_status' }));
    });
  }

  private async act(busy: Exclude<TelegramBusy, null>, what: string, work: () => Promise<void>): Promise<boolean> {
    if (this.busy) return false;
    this.busy = busy;
    this.error = '';
    if (busy !== 'load') this.note = '';
    this.render();
    try {
      await work();
      return true;
    } catch (e) {
      this.error = `Could not ${what}: ${cleanLine(errorText(e), 300)}`;
      return false;
    } finally {
      this.busy = null;
      this.render();
    }
  }

  private async pair(): Promise<void> {
    await this.act('pair', 'make a pairing code', async () => {
      this.code = parsePairCode(await deckCall({ cmd: 'telegram_pair_code' }));
    });
  }

  private async unpair(): Promise<void> {
    const name = cleanLine(this.host.store.telegram?.paired_name ?? 'the paired account', 80);
    if (!(await ask(`Unpair ${name}? The bot stops answering it and sends no more notices until you pair again.`, 'Unpair', true))) return;
    const ok = await this.act('unpair', 'unpair', async () => {
      parseNull(await deckCall({ cmd: 'telegram_unpair' }), 'telegram unpair');
      this.host.log({ text: `Unpaired ${name} from the Telegram bot.` });
    });
    if (ok) await this.refresh();
  }

  private async test(): Promise<void> {
    await this.act('test', 'send a test message', async () => {
      parseNull(await deckCall({ cmd: 'telegram_test' }), 'telegram test');
      this.note = 'Sent a test message. It should be in your Telegram chat with the bot now.';
    });
  }

  /** Ask for the status every 2 s while a pairing code waits, and tick its countdown. */
  private syncPoll(): void {
    const want = this.visible && this.host.linked && this.code !== null;
    if (!want) {
      this.stopPoll();
      return;
    }
    if (this.poll !== undefined) return;
    let ticks = 0;
    this.poll = window.setInterval(() => {
      const code = this.code;
      if (!code) return;
      this.codeLeft.textContent = `Expires in ${countdown(code.expires - Date.now() / 1000)}.`;
      ticks += 1;
      if (code.expires <= Date.now() / 1000) {
        this.render();
      } else if (ticks % POLL_EVERY_S === 0 && this.busy === null) {
        deckCall({ cmd: 'telegram_status' })
          .then((v) => {
            this.host.store.telegram = parseTelegramStatus(v);
          })
          .catch((e: unknown) => {
            this.error = `Could not read the Telegram status: ${cleanLine(errorText(e), 300)}`;
          })
          .finally(() => this.render());
      }
    }, 1000);
  }

  private stopPoll(): void {
    window.clearInterval(this.poll);
    this.poll = undefined;
  }

  private bot(status: TelegramStatus | null): string {
    const name = status?.bot?.replace(/^@/, '');
    return name ? `@${cleanLine(name, 64)}` : 'your bot';
  }

  private drawStatus(status: TelegramStatus | null): void {
    if (!status || status.state === 'off') {
      fill(this.statusBox, !status ? h('p', { class: 'set-hint', text: this.host.linked ? 'Reading…' : 'Shows once the app reaches deckd.' }) : null);
      return;
    }
    const bot = this.bot(status);
    const words: Record<Exclude<TelegramState, 'off'>, string> = {
      unpaired: `${bot} · not paired`,
      paired: `${bot} · paired with ${cleanLine(status.paired_name ?? 'you', 80)}`,
      error: `${bot} cannot reach Telegram${status.detail ? `: ${cleanLine(status.detail, 300)}` : ''}`,
    };
    fill(
      this.statusBox,
      h(
        'div',
        { class: 'tg-state', data: { state: status.state } },
        dot(status.state === 'paired' ? 'ok' : status.state === 'error' ? 'warn' : 'todo'),
        h('span', { class: 'tg-text', text: words[status.state] }),
        status.state === 'paired'
          ? moreButton('Telegram actions', () => [
              { text: this.busy === 'test' ? 'Sending…' : 'Send test message', click: () => void this.test(), disabled: !this.host.linked || this.busy !== null },
              { text: this.busy === 'unpair' ? 'Unpairing…' : 'Unpair…', click: () => void this.unpair(), disabled: !this.host.linked || this.busy !== null, danger: true },
            ])
          : null,
      ),
    );
  }

  private drawPair(status: TelegramStatus | null): void {
    const linked = this.host.linked;
    const busy = this.busy !== null;
    this.howto.hidden = status !== null && status.state !== 'off';
    if (!status || status.state === 'off' || status.state === 'paired') {
      fill(this.pairBox);
      return;
    }
    const code = this.code;
    if (!code) {
      fill(
        this.pairBox,
        h(
          'div',
          { class: 'tp-row' },
          button({ text: this.busy === 'pair' ? 'Making a code…' : 'Pair my account', title: 'Make a one-time code, valid for 10 minutes', click: () => void this.pair(), disabled: !linked || busy, kind: 'primary' }),
          tip('You send a one-time code to the bot from your own account; then it answers only you.'),
        ),
      );
      return;
    }
    const line = `/pair ${code.code}`;
    this.codeLeft.textContent = `Expires in ${countdown(code.expires - Date.now() / 1000)}.`;
    fill(
      this.pairBox,
      h('p', { class: 'set-hint' }, 'Send this to ', h('strong', { class: 'tg-bot', text: this.bot(status) }), ' in a private chat:'),
      copyLine(line),
      h('p', { class: 'tg-wait' }, h('span', { class: 'tg-spin', attrs: { 'aria-hidden': 'true' } }), h('span', { text: 'Waiting for your message. ' }), this.codeLeft),
      h('div', { class: 'tp-row' }, button({ text: 'New code', title: 'Make another code; the old one stops working', click: () => void this.pair(), disabled: !linked || busy, kind: 'ghost' })),
    );
  }

  private drawMute(status: TelegramStatus | null): void {
    const muted = status?.muted_until !== undefined && status.muted_until > Date.now() / 1000 ? status.muted_until : null;
    fill(
      this.muteBox,
      status?.state === 'paired'
        ? h(
            'div',
            { class: 'set-row' },
            h('span', { class: muted ? 'tg-muted' : 'set-hint', text: muted ? `Muted until ${when(muted)}` : 'Notices on while you are away' }),
            tip(
              `${muted ? 'Only errors come through. Send /mute off to the bot to hear from it again.' : 'Send /mute 1h to the bot for a quiet spell.'} Notices come only while this window has no focus or sat unused for 5 minutes. Quiet hours are under Manager.`,
            ),
          )
        : null,
    );
  }
}
