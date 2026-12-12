import { test } from 'node:test';
import assert from 'node:assert/strict';
import { fuzzyScore, fuzzyFilter } from '../src/fuzzy.ts';
import { cleanLine, tildify } from '../src/text.ts';

const repos = [
  { name: 'website', path: '/u/code/website' },
  { name: 'cyberspace', path: '/u/projects/cyberspace' },
  { name: 'notes', path: '/u/cyber/notes' },
  { name: 'deck-tools', path: '/u/code/deck-tools' },
];

test('fuzzyScore needs the letters in order', () => {
  assert.notEqual(fuzzyScore('cbs', 'cyberspace'), null);
  assert.equal(fuzzyScore('sbc', 'cyberspace'), null);
  assert.equal(fuzzyScore('', 'anything'), 0);
});

test('fuzzyScore prefers runs and word starts', () => {
  assert.ok(fuzzyScore('cyber', 'cyberspace') > fuzzyScore('cyber', 'cxyxbxexr'));
  assert.ok(fuzzyScore('dt', 'deck-tools') > fuzzyScore('dt', 'adapter'));
});

test('fuzzyFilter keeps the input order for an empty query', () => {
  assert.deepEqual(fuzzyFilter(repos, '  ').map((r) => r.name), repos.map((r) => r.name));
});

test('fuzzyFilter drops misses and ranks name matches over path matches', () => {
  assert.deepEqual(fuzzyFilter(repos, 'cyber').map((r) => r.name), ['cyberspace', 'notes']);
  assert.deepEqual(fuzzyFilter(repos, 'dktl').map((r) => r.name), ['deck-tools']);
  assert.deepEqual(fuzzyFilter(repos, 'zzz'), []);
});

test('fuzzyFilter is case blind', () => {
  assert.deepEqual(fuzzyFilter(repos, 'WEB').map((r) => r.name), ['website']);
});

test('cleanLine strips escapes and controls and caps the length', () => {
  assert.equal(cleanLine('\u001b[31mred\u001b[0m text\u0007'), 'red text');
  assert.equal(cleanLine('a\u202eb\tc'), 'ab  c');
  assert.equal(cleanLine('\u001b]0;title\u0007ok'), 'ok');
  assert.equal(cleanLine('abcdef', 4), 'abc…');
});

test('tildify shortens paths under home only', () => {
  assert.equal(tildify('/Users/me/code/x', '/Users/me'), '~/code/x');
  assert.equal(tildify('/Users/meow/x', '/Users/me'), '/Users/meow/x');
  assert.equal(tildify('/Users/me', '/Users/me/'), '~');
});
