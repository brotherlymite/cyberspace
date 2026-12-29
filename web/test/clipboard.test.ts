import { test } from 'node:test';
import assert from 'node:assert/strict';
import { copiedWords, inputKind, osc52Text } from '../src/clipboard.ts';

const b64 = (text: string): string => Buffer.from(text, 'utf8').toString('base64');

test('a copy from tmux or a program gives its text', () => {
  assert.equal(osc52Text(`c;${b64('héllo\nworld')}`), 'héllo\nworld');
  // tmux names no clipboard.
  assert.equal(osc52Text(`;${b64('x')}`), 'x');
});

test('a question about the clipboard and anything malformed give nothing', () => {
  for (const bad of ['c;?', 'c;', '', 'c', 'c;***', `c;${Buffer.from([0xff, 0xfe]).toString('base64')}`]) assert.equal(osc52Text(bad), null, bad);
  assert.equal(osc52Text(`c;${b64('x'.repeat((1 << 20) + 3))}`), null);
});

test('typed text, pastes, other keys and reports are told apart', () => {
  for (const text of ['n', 'é', '日本', '\x1b[200~pasted\x1b[201~']) assert.equal(inputKind(text), 'text', JSON.stringify(text));
  // Escape, Enter, Ctrl+B, an arrow, Page Up, Alt+x.
  for (const key of ['\x1b', '\r', '\x02', '\x1b[A', '\x1b[5~', '\x1bx']) assert.equal(inputKind(key), 'key', JSON.stringify(key));
  // Mouse, focus, device attributes, cursor place, a color.
  for (const report of ['\x1b[<0;5;5M', '\x1b[M !!', '\x1b[I', '\x1b[O', '\x1b[?1;2c', '\x1b[>0;276;0c', '\x1b[24;80R', '\x1b]11;rgb:1111/1313/1515\x1b\\']) {
    assert.equal(inputKind(report), 'report', JSON.stringify(report));
  }
});

test('the note after a copy counts lines, or characters on one line', () => {
  assert.equal(copiedWords('a\nb\nc\n'), 'Copied 3 lines');
  assert.equal(copiedWords('ab👍'), 'Copied 3 characters');
  assert.equal(copiedWords('a\n'), 'Copied 1 character');
});
