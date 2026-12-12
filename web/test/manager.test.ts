import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  ReplyClock,
  ManagerData,
  chatEntries,
  coreState,
  countdown,
  isHttpsUrl,
  loginCode,
  loginInputProblem,
  loginRunning,
  messageProblem,
  prettyArgs,
  secretProblem,
  settingsProblem,
  shownPhase,
  shownState,
  voiceLine,
  voiceSignedIn,
  waitingCount,
} from '../src/managerdata.ts';
import { Store } from '../src/store.ts';
import type { ManagerMessage, ManagerSettings, ManagerStatus, PendingAction, PendingState } from '../src/types.ts';
import {
  WireError,
  parseEventFrame,
  parseLoginProviders,
  parseLoginState,
  parseManagerHistory,
  parseManagerSettings,
  parsePairCode,
  parsePendingAction,
  parsePendingId,
  parsePendingList,
  parseProviderId,
  parseRealtimeType,
  parseTelegramStatus,
  parseVoiceCall,
} from '../src/wire.ts';

function refused(fn: () => unknown, where: RegExp): void {
  assert.throws(fn, (e: unknown) => e instanceof WireError && where.test(e.message));
}

const ID = '0123456789abcdef';

function rawAction(over: Record<string, unknown> = {}): Record<string, unknown> {
  return { id: ID, channel: 'dock', summary: 'Mark T-42 Done', tool: 'complete_task', args: '{"task":"T-42"}', created: 1000, expires: 1300, state: 'waiting', ...over };
}

function action(state: PendingState, over: Partial<PendingAction> = {}): PendingAction {
  return { ...parsePendingAction(rawAction({ state })), ...over };
}

function message(id: number, at: number, over: Partial<ManagerMessage> = {}): ManagerMessage {
  return { id, channel: 'dock', role: 'manager', text: `m${id}`, at, ...over };
}

// ---- wire ----

test('manager messages parse, with the tool and the pending action when present', () => {
  const [plain, card] = parseManagerHistory([
    { id: 1, channel: 'dock', role: 'you', text: 'what waits?', at: 100, tool: null },
    { id: 2, channel: 'voice', role: 'manager', text: 'Shall I?', at: 101, pending: ID, extra: true },
  ]);
  assert.deepEqual(plain, { id: 1, channel: 'dock', role: 'you', text: 'what waits?', at: 100 });
  assert.deepEqual(card, { id: 2, channel: 'voice', role: 'manager', text: 'Shall I?', at: 101, pending: ID });
});

test('a manager message with a bad role, channel or pending id is refused', () => {
  refused(() => parseManagerHistory([{ id: 1, channel: 'dock', role: 'system', text: '', at: 1 }]), /^manager history\[0\]\.role/);
  refused(() => parseManagerHistory([{ id: 1, channel: 'sms', role: 'you', text: '', at: 1 }]), /\.channel/);
  refused(() => parseManagerHistory([{ id: -1, channel: 'dock', role: 'you', text: '', at: 1 }]), /\.id/);
  refused(() => parseManagerHistory([{ id: 1, channel: 'dock', role: 'you', text: '', at: 1, pending: 'ABCDEF0123456789' }]), /\.pending/);
});

test('pending action ids are 16 lowercase hex characters', () => {
  assert.equal(parsePendingId(ID), ID);
  for (const bad of ['0123456789abcde', '0123456789abcdef0', '0123456789ABCDEF', '0123456789abcdeg', 42, null]) {
    refused(() => parsePendingId(bad), /^pending action id/);
  }
});

test('pending actions parse with their outcome, and a bad state is refused', () => {
  assert.deepEqual(parsePendingAction(rawAction({ state: 'failed', outcome: 'no such task' })), {
    id: ID,
    channel: 'dock',
    summary: 'Mark T-42 Done',
    tool: 'complete_task',
    args: '{"task":"T-42"}',
    created: 1000,
    expires: 1300,
    state: 'failed',
    outcome: 'no such task',
  });
  refused(() => parsePendingList([rawAction({ state: 'maybe' })]), /^pending actions\[0\]\.state/);
  refused(() => parsePendingList([rawAction({ args: { task: 'T-42' } })]), /\.args: want a string/);
});

test('the manager event frames parse into their payloads', () => {
  const seq = [3, 9];
  assert.deepEqual(parseEventFrame({ event: 'manager_message', payload: { id: 4, channel: 'dock', role: 'deck', text: 'budget used up', at: 5 }, seq }), {
    event: 'manager_message',
    payload: { id: 4, channel: 'dock', role: 'deck', text: 'budget used up', at: 5 },
    seq,
  });
  assert.equal(parseEventFrame({ event: 'pending_updated', payload: rawAction(), seq }).event, 'pending_updated');
  assert.deepEqual(parseEventFrame({ event: 'manager_status', payload: { phase: 'working', channel: 'voice', detail: 'status_digest' }, seq }).payload, {
    phase: 'working',
    channel: 'voice',
    detail: 'status_digest',
  });
  assert.deepEqual(parseEventFrame({ event: 'telegram_status', payload: { state: 'paired', bot: 'deck_bot', paired_name: 'Ana', muted_until: null }, seq }).payload, {
    state: 'paired',
    bot: 'deck_bot',
    paired_name: 'Ana',
  });
  refused(() => parseEventFrame({ event: 'manager_status', payload: { phase: 'dreaming', channel: 'dock' }, seq }), /^event\.payload\.phase/);
});

test('manager settings parse: no key, an optional model and voice, budgets whole and in range', () => {
  const raw = { daily_tokens: 0, daily_voice_minutes: 20, quiet_from: '22:00', quiet_to: '07:00', model: null };
  const s = parseManagerSettings(raw);
  assert.deepEqual(s, { daily_tokens: 0, daily_voice_minutes: 20, quiet_from: '22:00', quiet_to: '07:00' });
  assert.equal(parseManagerSettings({ ...raw, model: 'gpt-5.5', voice: 'marin' }).model, 'gpt-5.5');
  refused(() => parseManagerSettings({ ...raw, model: 5 }), /^manager settings\.model/);
  refused(() => parseManagerSettings({ ...raw, daily_voice_minutes: 2 ** 32 }), /daily_voice_minutes/);
  refused(() => parseManagerSettings({ ...raw, daily_tokens: 1.5 }), /daily_tokens/);
});

test('login providers and sign-in progress parse, with provider ids checked', () => {
  const [out] = parseLoginProviders([{ id: 'chatgpt', name: 'ChatGPT Plus/Pro', available: true, authenticated: false, extra: 1 }]);
  assert.deepEqual(out, { id: 'chatgpt', name: 'ChatGPT Plus/Pro', available: true, authenticated: false });
  const [signed] = parseLoginProviders([{ id: 'chatgpt', name: 'ChatGPT Plus/Pro', available: true, authenticated: true, account: 'me@example.com' }]);
  assert.equal(signed?.account, 'me@example.com');
  refused(() => parseLoginProviders([{ id: 'chatgpt', name: 'x', available: true, authenticated: true, account: 7 }]), /\.account/);
  refused(() => parseLoginProviders([{ id: '../x', name: 'x', available: true, authenticated: false }]), /^login providers\[0\]\.id/);
  refused(() => parseLoginProviders([{ id: 'chatgpt', name: 'x', available: 'yes', authenticated: false }]), /\.available/);
  for (const bad of ['', '-x', 'OpenAI', 'a b', 'x'.repeat(65), 7]) refused(() => parseProviderId(bad), /^provider id/);

  const open = { provider: 'chatgpt', phase: 'open', url: 'https://auth.openai.com/codex/device', instructions: 'Enter code: ABCD-12345', prompt: null };
  assert.deepEqual(parseLoginState(open), { provider: 'chatgpt', phase: 'open', url: 'https://auth.openai.com/codex/device', instructions: 'Enter code: ABCD-12345' });
  refused(() => parseLoginState({ ...open, phase: 'waiting' }), /^login\.phase/);
  const frame = parseEventFrame({ event: 'manager_login', payload: { provider: 'chatgpt', phase: 'failed', error: 'Sign-in cancelled.' }, seq: [3, 9] });
  assert.deepEqual(frame, { event: 'manager_login', payload: { provider: 'chatgpt', phase: 'failed', error: 'Sign-in cancelled.' }, seq: [3, 9] });
});

test('telegram status, pair codes and voice calls parse strictly', () => {
  refused(() => parseTelegramStatus({ state: 'on' }), /^telegram status\.state/);
  assert.deepEqual(parsePairCode({ code: '042917', expires: 99 }), { code: '042917', expires: 99 });
  refused(() => parsePairCode({ code: '42917', expires: 99 }), /^pair code\.code: want six digits/);
  assert.deepEqual(parseVoiceCall({ call_id: 'rtc_u1_9c65', sdp: 'v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n' }).call_id, 'rtc_u1_9c65');
  refused(() => parseVoiceCall({ call_id: 'rtc 1', sdp: 'v=0' }), /^voice call\.call_id/);
  refused(() => parseVoiceCall({ call_id: 'x'.repeat(201), sdp: 'v=0' }), /^voice call\.call_id/);
  refused(() => parseVoiceCall({ call_id: 'rtc_1', sdp: '<html>' }), /^voice call\.sdp/);
});

test('a voice data channel message gives its type, or is refused', () => {
  assert.equal(parseRealtimeType('{"type":"output_audio_buffer.started","response_id":"r1"}'), 'output_audio_buffer.started');
  refused(() => parseRealtimeType('not json'), /^voice event: want JSON/);
  refused(() => parseRealtimeType('[1]'), /^voice event: want an object/);
  refused(() => parseRealtimeType(new ArrayBuffer(4)), /^voice event: want text/);
});

// ---- the conversation the window keeps ----

test('messages of the dock and voice merge in time order; Telegram ones stay out', () => {
  const d = new ManagerData();
  d.setHistory([message(2, 20), message(1, 10), message(1, 15, { channel: 'voice' }), message(9, 12, { channel: 'telegram' })], []);
  assert.deepEqual(
    d.messages.map((m) => `${m.channel}${m.id}`),
    ['dock1', 'voice1', 'dock2'],
  );
  assert.equal(d.addMessage(message(10, 30, { channel: 'telegram' })), false);
  // A late message lands at its time; a repeated one replaces the old copy.
  d.addMessage(message(2, 16, { channel: 'voice' }));
  d.addMessage(message(2, 20, { text: 'edited' }));
  assert.deepEqual(
    d.messages.map((m) => `${m.channel}${m.id}:${m.text}`),
    ['dock1:m1', 'voice1:m1', 'voice2:m2', 'dock2:edited'],
  );
});

test('a reload keeps finished cards but takes waiting ones only from deckd', () => {
  const d = new ManagerData();
  const done = action('done', { id: parsePendingId('aaaaaaaaaaaaaaaa') });
  const stale = action('waiting', { id: parsePendingId('bbbbbbbbbbbbbbbb') });
  d.upsertPending(done);
  d.upsertPending(stale);
  d.setStatus({ phase: 'thinking', channel: 'dock' });
  const fresh = action('waiting');
  d.setHistory([], [fresh]);
  assert.deepEqual([...d.pending.keys()].sort(), [ID, 'aaaaaaaaaaaaaaaa']);
  assert.equal(d.status.size, 0, 'phases start over with a new deckd');
});

test('a pending action never goes back to an earlier state', () => {
  const d = new ManagerData();
  d.upsertPending(action('waiting'));
  d.upsertPending(action('done', { outcome: 'T-42 is Done' }));
  // The Approved event came behind the command's answer.
  const old = d.upsertPending(action('approved'));
  assert.equal(old?.state, 'done');
  assert.equal(d.pending.get(parsePendingId(ID))?.state, 'done');
});

test('the store applies manager events and reports what changed', () => {
  const store = new Store();
  store.applySnapshot({ boot: 3, seq: [3, 1], panes: [] });
  const r = store.applyFrame({ event: 'pending_updated', payload: action('waiting'), seq: [3, 2] });
  assert.equal(r.status, 'applied');
  if (r.status === 'applied') assert.deepEqual(r.change, { type: 'pending', action: action('waiting'), old: null });
  store.applyFrame({ event: 'manager_message', payload: message(1, 5, { pending: parsePendingId(ID) }), seq: [3, 3] });
  store.applyFrame({ event: 'telegram_status', payload: { state: 'unpaired', bot: 'deck_bot' }, seq: [3, 4] });
  const login = parseLoginState({ provider: 'anthropic', phase: 'input', prompt: 'Paste the code' });
  const r2 = store.applyFrame({ event: 'manager_login', payload: login, seq: [3, 5] });
  assert.equal(store.manager.messages.length, 1);
  assert.equal(store.telegram?.state, 'unpaired');
  assert.deepEqual(r2, { status: 'applied', change: { type: 'manager_login', login } });
  // The same deckd keeps the sign-in across a reload; a new one has none.
  store.applySnapshot({ boot: 3, seq: [3, 6], panes: [] });
  assert.equal(store.managerLogin, login);
  store.applySnapshot({ boot: 4, seq: [4, 1], panes: [] });
  assert.equal(store.managerLogin, null);
});

test('chat rows put each card with its message and show loose actions at their time', () => {
  const held = action('waiting');
  const loose = action('waiting', { id: parsePendingId('cccccccccccccccc'), channel: 'telegram', created: 15 });
  const rows = chatEntries([message(1, 10, { pending: held.id }), message(2, 20)], new Map([[held.id, held], [loose.id, loose]]));
  assert.deepEqual(
    rows.map((r) => (r.kind === 'message' ? `m${r.message.id}:${r.action?.id ?? '-'}` : `a:${r.action.channel}`)),
    [`m1:${ID}`, 'a:telegram', 'm2:-'],
  );
  // A message whose action deckd no longer lists gets no card.
  const gone = chatEntries([message(1, 10, { pending: held.id })], new Map());
  assert.deepEqual(gone[0], { kind: 'message', message: message(1, 10, { pending: held.id }), action: null });
});

test('a waiting action past its expiry shows expired and no longer counts', () => {
  const p = action('waiting', { expires: 1300 });
  assert.equal(shownState(p, 1299), 'waiting');
  assert.equal(shownState(p, 1300), 'expired');
  assert.equal(waitingCount([p, action('done'), action('waiting', { expires: 2000 })], 1300), 1);
});

test('countdowns, arguments and phases read plainly', () => {
  assert.equal(countdown(299.6), '4:59');
  assert.equal(countdown(5), '0:05');
  assert.equal(countdown(-3), '0:00');
  assert.equal(prettyArgs('{"task":"T-42","status":"done"}'), '{\n  "task": "T-42",\n  "status": "done"\n}');
  assert.equal(prettyArgs('not json {'), 'not json {');
  const status = (phase: ManagerStatus['phase'], channel: ManagerStatus['channel']): [ManagerStatus['channel'], ManagerStatus] => [channel, { phase, channel }];
  assert.deepEqual(shownPhase(new Map([status('thinking', 'dock'), status('speaking', 'voice')])), { phase: 'speaking', channel: 'voice' });
  assert.deepEqual(shownPhase(new Map([status('idle', 'voice'), status('working', 'telegram')])), { phase: 'working', channel: 'telegram' });
  assert.deepEqual(shownPhase(new Map()), { phase: 'idle', channel: 'dock' });
  assert.equal(coreState('connecting'), 'working');
  assert.equal(coreState('listening'), 'listening');
  assert.equal(coreState('error'), 'error');
});

test('messages must have words and fit in 8 KiB of UTF-8', () => {
  assert.equal(messageProblem('  \n '), 'Type a message first.');
  assert.equal(messageProblem('status?'), null);
  assert.equal(messageProblem('x'.repeat(8192)), null);
  assert.match(messageProblem('é'.repeat(4097)) ?? '', /8194 bytes/);
});

function settings(over: Partial<ManagerSettings> = {}): ManagerSettings {
  return { daily_tokens: 200000, daily_voice_minutes: 20, ...over };
}

test('manager settings follow the rules deckd checks', () => {
  assert.equal(settingsProblem(settings()), null);
  assert.equal(settingsProblem(settings({ model: 'anthropic/claude-sonnet-4-5', voice: 'marin', quiet_from: '22:00', quiet_to: '07:30', time_zone: 'Europe/Berlin' })), null);
  assert.match(settingsProblem(settings({ model: 'gpt 5' })) ?? '', /The model/);
  assert.match(settingsProblem(settings({ model: '--yolo' })) ?? '', /not start with -/);
  assert.match(settingsProblem(settings({ voice: 'x'.repeat(81) })) ?? '', /The voice/);
  assert.match(settingsProblem(settings({ quiet_from: '22:00' })) ?? '', /start and an end/);
  assert.match(settingsProblem(settings({ quiet_from: '24:00', quiet_to: '07:00' })) ?? '', /HH:MM/);
  assert.match(settingsProblem(settings({ time_zone: 'Mars/Olympus' })) ?? '', /time zone/);
});

test('secrets follow the rules deckd checks, and the problem never repeats the value', () => {
  assert.equal(secretProblem('123456789:AAE-token'), null);
  assert.equal(secretProblem('env:TELEGRAM_BOT_TOKEN'), null);
  assert.equal(secretProblem('!op read op://vault/telegram/token'), null);
  for (const bad of ['', '123:\nabc', 'x'.repeat(4097), 'env:telegram_token', 'env:DECK_KEY', 'env:']) {
    const problem = secretProblem(bad);
    assert.ok(problem, JSON.stringify(bad));
    if (bad.length > 4) assert.ok(!problem.includes(bad), 'the value stays out of the text');
  }
});

// ---- signing the manager in ----

test('a sign-in runs until it is done or failed', () => {
  const state = (phase: string) => parseLoginState({ provider: 'chatgpt', phase });
  assert.equal(loginRunning(null), false);
  assert.deepEqual(['starting', 'open', 'input', 'done', 'failed'].map((ph) => loginRunning(state(ph))), [true, true, true, false, false]);
});

test('the device code is picked out of the instructions', () => {
  assert.equal(loginCode('Enter code: ABCD-12345'), 'ABCD-12345');
  assert.equal(loginCode('Confirm code WDJB-MJHT in the browser'), 'WDJB-MJHT');
  assert.equal(loginCode('Enter the code from your authenticator app'), null);
  assert.equal(loginCode('Sign in, then come back here.'), null);
});

test('answers to a sign-in prompt are one line of at most 4096 bytes, and the problem never repeats them', () => {
  assert.equal(loginInputProblem('  http://localhost:1455/auth/callback?code=abc&state=xyz\n'), null);
  assert.match(loginInputProblem(' \n ') ?? '', /first/);
  for (const bad of ['code\u0007abc-secret', 'é'.repeat(2049)]) {
    const problem = loginInputProblem(bad);
    assert.ok(problem, JSON.stringify(bad.slice(0, 20)));
    assert.ok(!problem.includes(bad.slice(0, 8)), 'the value stays out of the text');
  }
});

test('only https links on the ChatGPT sign-in hosts go to the system opener', () => {
  assert.ok(isHttpsUrl('https://auth.openai.com/codex/device'));
  assert.ok(isHttpsUrl('https://auth.openai.com/oauth/authorize?code=true&client_id=9d1c&redirect_uri=https%3A%2F%2Fchatgpt.com'));
  assert.ok(isHttpsUrl('https://chatgpt.com'));
  for (const bad of ['http://auth.openai.com/', 'https://', 'https://claude.ai/oauth/authorize', 'https://localhost:8443', 'https://auth.openai.com.evil.example/', 'https://evil.chatgpt.com/', 'https://auth.openai.com:8443/', 'https://user@evil.example/', 'javascript:alert(1)', 'file:///etc/passwd', 'https://chatgpt.com/\n', ` https://chatgpt.com/`, `https://chatgpt.com/${'a'.repeat(8192)}`]) {
    assert.equal(isHttpsUrl(bad), false, JSON.stringify(bad.slice(0, 40)));
  }
});

// ---- a voice call's reply ----

test('the time to the first reply sound is measured once per stop, from loudness or the data channel', () => {
  const r = new ReplyClock();
  assert.equal(r.level(0.5, 100), null, 'sound before you stop measures nothing');
  r.stop(1000);
  assert.equal(r.phase(1200), 'answering');
  assert.equal(r.level(0.01, 1500), null, 'line noise is not the reply');
  assert.equal(r.level(0.3, 1840), 840);
  assert.equal(r.phase(1900), 'speaking');
  assert.equal(r.level(0.3, 2000), null, 'only the first sound counts');
  assert.equal(r.phase(2300), 'speaking', 'a gap between words');
  assert.equal(r.phase(2600), 'ready');

  r.stop(5000);
  assert.equal(r.event('output_audio_buffer.started', 5600), 600);
  assert.equal(r.phase(9000), 'speaking', 'the data channel says it still plays');
  r.event('output_audio_buffer.stopped', 9100);
  assert.equal(r.phase(9200), 'ready');
});

test('a stop with no reply waits a while, and talking again awaits nothing', () => {
  const r = new ReplyClock();
  r.stop(0);
  assert.equal(r.phase(19_000), 'answering');
  assert.equal(r.phase(21_000), 'ready');
  r.stop(30_000);
  r.talk();
  assert.equal(r.phase(30_100), 'ready');
  assert.equal(r.level(0.4, 30_200), null);
});

test('voice is ready only with a ChatGPT sign-in', () => {
  const p = (id: string, authenticated: boolean) => ({ id: parseProviderId(id), name: id, available: true, authenticated });
  assert.equal(voiceSignedIn([p('chatgpt', false)]), false);
  assert.equal(voiceSignedIn([p('chatgpt', true)]), true);
  assert.equal(voiceSignedIn([]), false);
});

test('a voice caption event parses, and a bad one is refused', () => {
  const frame = parseEventFrame({ event: 'voice_caption', payload: { role: 'you', text: 'What waits', final: false }, seq: [1, 2] });
  assert.deepEqual(frame, { event: 'voice_caption', payload: { role: 'you', text: 'What waits', final: false }, seq: [1, 2] });
  assert.throws(() => parseEventFrame({ event: 'voice_caption', payload: { role: 'robot', text: 'x', final: true }, seq: [1, 3] }), WireError);
});

test('the voice line says when the deck listens, works, speaks or waits for you', () => {
  assert.equal(voiceLine('talking', undefined).word, 'Listening');
  assert.equal(voiceLine('answering', undefined).word, 'Thinking…');
  assert.equal(voiceLine('speaking', undefined).tone, 'speak');
  assert.equal(voiceLine('ready', undefined).word, 'Press the mic to talk');
  // While deckd runs a request for the call, that shows, with the tool in words.
  const working: ManagerStatus = { phase: 'working', channel: 'voice', detail: 'create_task\u001b[31m' };
  const line = voiceLine('ready', working);
  assert.equal(line.tone, 'think');
  assert.equal(line.word, 'Working: create task', 'control codes are stripped');
  assert.equal(voiceLine('talking', working).word, 'Listening', 'your own talking comes first');
});
