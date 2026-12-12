import { test } from 'node:test';
import assert from 'node:assert/strict';
import { basicsCommand, groupTools, installAllCovers, neededRuntimes, nextStep, stepStates, type SetupFacts } from '../src/hostsetup.ts';
import type { HostReport, ToolInfo } from '../src/types.ts';
import { WireError, parseBackupFile, parseBackupList, parseBytesFreed, parseHostInfo, parseHostReport, parseNull, parseRestored, parseSweepList, parseToolList } from '../src/wire.ts';

function refused(fn: () => unknown, where: RegExp): void {
  assert.throws(fn, (e: unknown) => e instanceof WireError && where.test(e.message));
}

function tool(over: Partial<ToolInfo> & Pick<ToolInfo, 'id' | 'kind'>): ToolInfo {
  return { name: over.id, found: false, required: false, needed_by: [], ...over };
}

const script = { kind: 'script', shown: 'curl -fsSL https://x/install.sh | sh' } as const;
const sudo = { kind: 'sudo', shown: 'sudo apt-get install -y build-essential' } as const;
const manual = { kind: 'manual', shown: 'Install it from your package manager' } as const;

/** A host with tmux and curl, omp found, agy and claude missing, node needed by a project, and no optional tools. */
function hostTools(): ToolInfo[] {
  return [
    tool({ id: 'tmux', kind: 'system', found: true, required: true, version: '3.4', path: '/usr/bin/tmux', needed_by: ['deck'] }),
    tool({ id: 'curl', kind: 'system', found: true, required: true, version: '8.5.0', path: '/usr/bin/curl', needed_by: ['deck'] }),
    tool({ id: 'gcc', kind: 'system', install: sudo }),
    tool({ id: 'omp', kind: 'harness', found: true, version: '19.4.9', path: '/home/me/.local/bin/omp', needed_by: ['harness'] }),
    tool({ id: 'agy', kind: 'harness', install: script, needed_by: ['harness'] }),
    tool({ id: 'claude', kind: 'harness', install: script, needed_by: ['harness'] }),
    tool({ id: 'node', kind: 'runtime', install: script, needed_by: ['shop'] }),
    tool({ id: 'go', kind: 'runtime', install: script }),
  ];
}

const goodReport: HostReport = {
  ok: true,
  os: 'Linux',
  arch: 'x86_64',
  tmux_version: '3.4',
  deck_version: '0.1.0',
  root_exists: true,
  root: '~/cyberspace',
  package_manager: 'apt',
  service: true,
};

function facts(over: Partial<SetupFacts> = {}): SetupFacts {
  return { remote: true, report: goodReport, appVersion: '0.1.0', service: true, linked: true, tools: hostTools(), ...over };
}

// ---- parsers ----

test('host tools parse, with needed_by missing read as empty and install optional', () => {
  const list = parseToolList([
    { id: 'tmux', name: 'tmux', kind: 'system', found: true, version: '3.4', path: '/usr/bin/tmux', required: true, needed_by: ['deck'] },
    { id: 'claude', name: 'Claude Code', kind: 'harness', found: false, required: false, install: { kind: 'script', shown: 'bash install.sh' } },
    { id: 'go', name: 'Go', kind: 'runtime', found: false, required: false, needed_by: [], install: null },
  ]);
  assert.deepEqual(list[0], { id: 'tmux', name: 'tmux', kind: 'system', found: true, version: '3.4', path: '/usr/bin/tmux', required: true, needed_by: ['deck'] });
  assert.deepEqual(list[1], { id: 'claude', name: 'Claude Code', kind: 'harness', found: false, required: false, needed_by: [], install: { kind: 'script', shown: 'bash install.sh' } });
  assert.equal('install' in (list[2] ?? {}), false);
  refused(() => parseToolList([{ ...list[0], kind: 'plugin' }]), /^tools\[0\]\.kind/);
  refused(() => parseToolList([{ ...list[1], install: { kind: 'brew', shown: 'x' } }]), /^tools\[0\]\.install\.kind/);
  refused(() => parseToolList([{ ...list[0], found: 'yes' }]), /^tools\[0\]\.found/);
});

test('sweep items parse and a bad kind, size or time is refused', () => {
  const item = { path: 'work/ws-7', kind: 'idle_workdir', bytes: 52_000_000, modified: 1765000000, reason: 'no pane for 9 days' };
  assert.deepEqual(parseSweepList([item]), [item]);
  assert.deepEqual(parseSweepList([]), []);
  refused(() => parseSweepList([{ ...item, kind: 'cache' }]), /^sweep\[0\]\.kind/);
  refused(() => parseSweepList([{ ...item, bytes: -1 }]), /^sweep\[0\]\.bytes/);
  refused(() => parseSweepList([{ ...item, modified: 1.5 }]), /^sweep\[0\]\.modified/);
  refused(() => parseSweepList({}), /^sweep: want a list/);
});

test('sweep_delete answers the bytes freed, a whole number from 0', () => {
  assert.equal(parseBytesFreed(0), 0);
  assert.equal(parseBytesFreed(1_250_000), 1_250_000);
  for (const bad of [-5, 2.5, '10', null]) refused(() => parseBytesFreed(bad), /^bytes freed/);
});

test('host tests carry the folder, the package manager and the service', () => {
  assert.deepEqual(
    parseHostReport({ ok: true, os: 'Linux', arch: 'aarch64', tmux_version: '3.4', root_exists: true, root: '~/cyberspace', package_manager: 'dnf', service: true }),
    { ok: true, os: 'Linux', arch: 'aarch64', tmux_version: '3.4', root_exists: true, root: '~/cyberspace', package_manager: 'dnf', service: true },
  );
  // A failed test sends an empty root: it is left out.
  assert.deepEqual(parseHostReport({ ok: false, reason: 'timed out', root_exists: false, root: '', package_manager: null, service: false }), {
    ok: false,
    reason: 'timed out',
    root_exists: false,
    package_manager: null,
    service: false,
  });
  refused(() => parseHostReport({ ok: true, package_manager: 'pacman' }), /^host test\.package_manager/);
  refused(() => parseHostReport({ ok: true, root_exists: 'no' }), /^host test\.root_exists/);
});

test('host info needs the root folder, and host_uninstall answers null', () => {
  assert.equal(parseHostInfo({ version: '0.1.0', os: 'Linux', arch: 'x86_64', remote: true, root: '/home/me/cyberspace', work_root: '/home/me/cyberspace' }).root, '/home/me/cyberspace');
  refused(() => parseHostInfo({ version: '0.1.0', os: 'Linux', arch: 'x86_64', remote: true, work_root: '/w' }), /^host info\.root/);
  // An older deckd sends no home; the terminal then falls back to the root.
  assert.equal(parseHostInfo({ version: '0.1.0', os: 'Linux', arch: 'x86_64', remote: true, root: '/r', work_root: '/r' }).home, '');
  assert.equal(parseHostInfo({ version: '0.1.0', os: 'Linux', arch: 'x86_64', remote: true, root: '/r', work_root: '/r', home: '/home/me' }).home, '/home/me');
  assert.equal(parseNull(null, 'uninstall'), null);
  refused(() => parseNull({}, 'uninstall'), /^uninstall/);
});

// ---- the checklist ----

test('Install all missing covers the missing harnesses the deck can install, in order', () => {
  const tools = hostTools();
  assert.deepEqual(installAllCovers(tools).map((t) => t.id), ['agy', 'claude']);
  // Found ones, manual ones and other kinds stay out.
  const mixed = [...tools.filter((t) => t.id !== 'claude'), tool({ id: 'claude', kind: 'harness', install: manual }), tool({ id: 'x', kind: 'harness' })];
  assert.deepEqual(installAllCovers(mixed).map((t) => t.id), ['agy']);
  assert.deepEqual(installAllCovers(tools.map((t) => ({ ...t, found: true }))), []);
});

test('tools group into basics, harnesses, runtimes and optional', () => {
  const g = groupTools(hostTools());
  assert.deepEqual(g.basics.map((t) => t.id), ['tmux', 'curl']);
  assert.deepEqual(g.harnesses.map((t) => t.id), ['omp', 'agy', 'claude']);
  assert.deepEqual(g.runtimes.map((t) => t.id), ['node', 'go']);
  assert.deepEqual(g.optional.map((t) => t.id), ['gcc']);
  // Only runtimes a project needs count as missing.
  assert.deepEqual(neededRuntimes(hostTools()).map((t) => t.id), ['node']);
});

test('the next step is the first one not done', () => {
  // Everything up to the harnesses is done; node is needed by a project.
  assert.equal(nextStep(stepStates(facts())), 'runtimes');
  const ready = hostTools().map((t) => (t.kind === 'runtime' && t.needed_by.length ? { ...t, found: true } : t));
  assert.equal(nextStep(stepStates(facts({ tools: ready }))), null, 'optional tools never hold the host back');
  assert.equal(nextStep(stepStates(facts({ service: false }))), 'service');
  const noHarness = hostTools().map((t) => (t.id === 'omp' ? { ...t, found: false } : t));
  assert.equal(nextStep(stepStates(facts({ tools: noHarness }))), 'harnesses');
});

test('before deck runs, the host test decides the basics and the deck step', () => {
  const noTmux: HostReport = { ok: true, os: 'Linux', arch: 'x86_64', root_exists: false, package_manager: 'apt', service: false, reason: 'tmux is not installed' };
  const fresh = facts({ report: noTmux, linked: false, tools: null, service: false });
  const states = stepStates(fresh);
  assert.equal(states.basics, 'todo');
  assert.equal(states.deck, 'todo');
  assert.equal(nextStep(states), 'basics');
  // tmux there, deck not yet.
  const withTmux = { ...noTmux, tmux_version: '3.4' };
  delete withTmux.reason;
  assert.equal(nextStep(stepStates(facts({ report: withTmux, linked: false, tools: null, service: false }))), 'deck');
  // An old deck needs a look.
  assert.equal(stepStates(facts({ report: { ...goodReport, deck_version: '0.0.9' } })).deck, 'warn');
  // A missing curl, once deck reports tools, sends you back to the basics.
  const noCurl = hostTools().map((t) => (t.id === 'curl' ? { ...t, found: false } : t));
  assert.equal(nextStep(stepStates(facts({ tools: noCurl }))), 'basics');
});

test('local mode and non-Linux hosts skip the deck and service steps', () => {
  const local = stepStates(facts({ remote: false, report: null }));
  assert.equal(local.deck, 'skip');
  assert.equal(local.service, 'skip');
  const mac = stepStates(facts({ report: { ...goodReport, os: 'Darwin', service: false }, service: false }));
  assert.equal(mac.service, 'skip');
});

test('the basics command follows the package manager', () => {
  assert.equal(basicsCommand('apt'), 'sudo apt-get update && sudo apt-get install -y tmux curl');
  assert.equal(basicsCommand('dnf'), 'sudo dnf install -y tmux curl');
  assert.equal(basicsCommand('apk'), 'sudo apk add tmux curl');
});

test('backups parse, and a name that could be a path is refused', () => {
  const entry = { name: 'vps-20251211-101500.tar.gz', bytes: 52_000, modified: 1765448100 };
  assert.deepEqual(parseBackupList([entry]), [entry]);
  assert.deepEqual(parseBackupList([]), []);
  for (const name of ['../x.tar.gz', 'a/b.tar.gz', '.hidden.tar.gz', 'x.tgz', '-x.tar.gz']) {
    refused(() => parseBackupList([{ ...entry, name }]), /^backups\[0\]\.name/);
  }
  refused(() => parseBackupList([{ ...entry, bytes: -1 }]), /^backups\[0\]\.bytes/);
  assert.deepEqual(parseBackupFile({ file: entry.name, bytes: 9 }), { file: entry.name, bytes: 9 });
  refused(() => parseBackupFile({ file: '/tmp/x.tar.gz', bytes: 9 }), /^backup\.file/);
  assert.equal(parseRestored('Restored deck.db.'), 'Restored deck.db.');
  refused(() => parseRestored(null), /^restore/);
});
