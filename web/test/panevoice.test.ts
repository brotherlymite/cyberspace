import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  QUIET_AFTER_END_MS,
  READY_OFFER_MS,
  applyUpdate,
  askWords,
  callWord,
  decideAsk,
  micOn,
  moveCall,
  readyOfferFits,
  readyOfferPane,
  type PaneCallFacts,
  type Presence,
} from '../src/panevoicedata.ts';
import { Store } from '../src/store.ts';
import type { PaneInfo } from '../src/types.ts';
import { WireError, parseEventFrame, parsePaneId, parsePaneVoiceCall, parsePaneVoiceUpdate } from '../src/wire.ts';

const CALL = 'c0123456789abcdef';
const P3 = parsePaneId('p3');
const P4 = parsePaneId('p4');

function refused(fn: () => unknown, where: RegExp): void {
  assert.throws(fn, (e: unknown) => e instanceof WireError && where.test(e.message));
}

function facts(over: Partial<PaneCallFacts> = {}): PaneCallFacts {
  const id = parsePaneVoiceCall({ call: CALL, sdp_answer: 'v=0\r\n' }).call;
  return { pane: P3, id, connected: true, phase: 'listening', blocked: false, caption: null, ...over };
}

test('a pane voice answer must be a call id and a printable SDP answer', () => {
  assert.deepEqual(parsePaneVoiceCall({ call: CALL, sdp_answer: 'v=0\r\ns=-\r\n' }), { call: CALL, sdp_answer: 'v=0\r\ns=-\r\n' });
  refused(() => parsePaneVoiceCall({ call: 'v1', sdp_answer: 'v=0\r\n' }), /^pane voice call\.call/);
  refused(() => parsePaneVoiceCall({ call: CALL, sdp_answer: 'hello' }), /^pane voice call\.sdp_answer/);
  refused(() => parsePaneVoiceCall({ call: CALL, sdp_answer: 'v=0\r\n\u001b[2J' }), /^pane voice call\.sdp_answer/);
  refused(() => parsePaneVoiceCall({ call: CALL, sdp_answer: `v=0\r\n${'a'.repeat(32 * 1024)}` }), /^pane voice call\.sdp_answer/);
});

test('pane voice events parse, and a bad phase or role is refused', () => {
  const f = parseEventFrame({ event: 'pane_voice', payload: { pane: 'p3', call: CALL, phase: 'speaking' }, seq: [1, 2] });
  assert.deepEqual(f, { event: 'pane_voice', payload: { pane: 'p3', call: CALL, phase: 'speaking', ended: false }, seq: [1, 2] });
  const said = parsePaneVoiceUpdate({ pane: 'p3', call: CALL, transcript: { role: 'agent', text: 'hi', final: true } });
  assert.deepEqual(said.transcript, { role: 'agent', text: 'hi', final: true });
  const ended = parsePaneVoiceUpdate({ pane: 'p3', call: CALL, ended: true, error: 'gone' });
  assert.equal(ended.ended, true);
  assert.equal(ended.error, 'gone');
  refused(() => parsePaneVoiceUpdate({ pane: 'p3', call: CALL, phase: 'singing' }), /^pane voice\.phase/);
  refused(() => parsePaneVoiceUpdate({ pane: 'p3', call: CALL, transcript: { role: 'manager', text: 'x', final: true } }), /role/);
  const req = parseEventFrame({ event: 'pane_voice_request', payload: { pane: 'p4', asking: false }, seq: [1, 3] });
  assert.deepEqual(req, { event: 'pane_voice_request', payload: { pane: 'p4', asking: false, click: false }, seq: [1, 3] });
  refused(() => parseEventFrame({ event: 'pane_voice_request', payload: { pane: 'p4;x', asking: true }, seq: [1, 3] }), /pane/);
  refused(() => parseEventFrame({ event: 'pane_voice_request', payload: { pane: 'p4' }, seq: [1, 3] }), /asking/);
});

const HERE: Presence = { windowFocused: true, focused: P3, onScreen: true, endedAt: null, now: 100_000 };

test('an ask starts the call at once only when you look at its tile in the focused window', () => {
  assert.deepEqual(decideAsk(P3, false, HERE), { kind: 'start' });
  assert.deepEqual(decideAsk(P3, false, { ...HERE, windowFocused: false }), { kind: 'ask', where: 'tile' }, 'another app has the focus');
  assert.deepEqual(decideAsk(P3, false, { ...HERE, focused: P4 }), { kind: 'ask', where: 'tile' }, 'another tile has the focus');
  assert.deepEqual(decideAsk(P3, false, { ...HERE, focused: null }), { kind: 'ask', where: 'tile' });
  assert.deepEqual(decideAsk(P3, false, { ...HERE, onScreen: false }), { kind: 'ask', where: 'dock' }, 'its tile is on another wall or hidden');
  assert.deepEqual(decideAsk(P4, false, { ...HERE, focused: P4, onScreen: false, windowFocused: false }), { kind: 'ask', where: 'dock' });
});

test('an ask deckd marks for a click (a shell pane, a fresh pane or link) never starts by itself', () => {
  assert.deepEqual(decideAsk(P3, true, HERE), { kind: 'ask', where: 'tile' });
  assert.deepEqual(decideAsk(P3, true, { ...HERE, onScreen: false }), { kind: 'ask', where: 'dock' });
});

test('right after any call ends, an ask waits for a click even when you look at the tile', () => {
  const ended = HERE.now - 1000;
  assert.deepEqual(decideAsk(P3, false, { ...HERE, endedAt: ended }), { kind: 'ask', where: 'tile' });
  assert.deepEqual(decideAsk(P3, false, { ...HERE, endedAt: HERE.now - QUIET_AFTER_END_MS }), { kind: 'start' });
});

test('one call at a time: a call with another pane moves, and the manager stops', () => {
  assert.deepEqual(moveCall(null, P3, false), { endPane: null, endManager: false });
  assert.deepEqual(moveCall(P3, P4, false), { endPane: P3, endManager: false });
  assert.deepEqual(moveCall(P3, P3, false), { endPane: null, endManager: false }, 'the same pane keeps its call');
  assert.deepEqual(moveCall(null, P3, true), { endPane: null, endManager: true });
});

function info(id: string, more: Partial<PaneInfo> = {}): PaneInfo {
  return { id: parsePaneId(id), kind: 'agent', title: id, cwd: '/r', lamp: 'idle', unseen: false, created: 1, voice: true, ...more };
}

test('an offer is kept ready only for the focused tile that can talk, and only for a while', () => {
  assert.equal(readyOfferPane(info('p3'), false), P3);
  assert.equal(readyOfferPane(info('p3'), true), null, 'not while a call runs');
  assert.equal(readyOfferPane(info('p3', { voice: false }), false), null, 'no linked program');
  assert.equal(readyOfferPane(info('p3', { lamp: 'ended' }), false), null);
  assert.equal(readyOfferPane(null, false), null);
  assert.equal(readyOfferFits({ pane: P3, at: 0 }, P3, READY_OFFER_MS - 1), true);
  assert.equal(readyOfferFits({ pane: P3, at: 0 }, P3, READY_OFFER_MS), false, 'too old');
  assert.equal(readyOfferFits({ pane: P3, at: 0 }, P4, 1), false, 'made for another pane');
  assert.equal(readyOfferFits(null, P3, 1), false);
});

test('the mic sends unless the program asked for silence or you cannot hear the reply', () => {
  assert.equal(micOn(facts()), true);
  assert.equal(micOn(facts({ phase: 'muted' })), false);
  assert.equal(micOn(facts({ blocked: true })), false);
});

test('updates of other calls are dropped and early ones wait for the call id', () => {
  const u = parsePaneVoiceUpdate({ pane: 'p3', call: CALL, phase: 'working' });
  assert.deepEqual(applyUpdate(null, u), { kind: 'ignore' });
  assert.deepEqual(applyUpdate(facts({ pane: P4 }), u), { kind: 'ignore' });
  assert.deepEqual(applyUpdate(facts({ id: null }), u), { kind: 'wait' });
  const other = parsePaneVoiceUpdate({ pane: 'p3', call: 'cffffffffffffffff', ended: true });
  assert.deepEqual(applyUpdate(facts(), other), { kind: 'ignore' });
  const next = applyUpdate(facts(), u);
  assert.equal(next.kind, 'apply');
  if (next.kind === 'apply') assert.equal(next.call.phase, 'working');
  const end = parsePaneVoiceUpdate({ pane: 'p3', call: CALL, ended: true, error: 'voice moved to p4' });
  assert.deepEqual(applyUpdate(facts(), end), { kind: 'end', error: 'voice moved to p4' });
});

test('the tile says the call state and the ask in simple words', () => {
  assert.equal(callWord(facts({ connected: false })), 'Connecting…');
  assert.equal(callWord(facts()), 'Listening');
  assert.equal(callWord(facts({ phase: 'speaking' })), 'Speaking');
  assert.equal(callWord(facts({ blocked: true })), 'Click to hear');
  assert.equal(askWords(P4, null), 'p4 wants to talk — click to allow');
  assert.equal(askWords(P4, '/root/.bun/bin/bun'), '/root/.bun/bin/bun in p4 wants to talk — Allow');
  assert.equal(askWords(P4, '/tmp/x\u001b[2J\nfake'), '/tmp/xfake in p4 wants to talk — Allow', 'escape codes and line ends go');
});

test('an ask for a call applies outside the event order and never moves it on', () => {
  const s = new Store();
  s.applySnapshot({ boot: 7, seq: [7, 9], panes: [] });
  const ask = parseEventFrame({ event: 'pane_voice_request', payload: { pane: 'p4', asking: true, click: true, program: '/bin/sh' }, seq: [7, 9] });
  assert.deepEqual(s.applyFrame(ask), {
    status: 'applied',
    change: { type: 'pane_voice_request', ask: { pane: P4, asking: true, click: true, program: '/bin/sh' } },
  });
  assert.deepEqual(s.seq, [7, 9]);
});

test('a pane call update applies outside the event order and never moves it on', () => {
  const s = new Store();
  s.applySnapshot({ boot: 7, seq: [7, 9], panes: [] });
  const u = s.applyFrame({ event: 'pane_voice', payload: parsePaneVoiceUpdate({ pane: 'p3', call: CALL, phase: 'working' }), seq: [7, 9] });
  assert.equal(u.status, 'applied');
  assert.deepEqual(s.seq, [7, 9]);
  const old = s.applyFrame({ event: 'pane_voice', payload: parsePaneVoiceUpdate({ pane: 'p3', call: CALL, ended: true }), seq: [7, 3] });
  assert.equal(old.status, 'applied');
  assert.deepEqual(s.seq, [7, 9]);
  assert.equal(s.applyFrame({ event: 'pane_voice', payload: parsePaneVoiceUpdate({ pane: 'p3', call: CALL }), seq: [8, 1] }).status, 'reload');
});
