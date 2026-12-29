import { test } from 'node:test';
import assert from 'node:assert/strict';
import { returnedAddress } from '../src/signin.ts';
import type { SignInLink } from '../src/types.ts';
import { parseEventFrame } from '../src/wire.ts';

function link(back: string, state = 's-1'): SignInLink {
  const query = new URLSearchParams({ redirect_uri: back, state }).toString();
  const f = parseEventFrame({ event: 'pane_sign_in', payload: { pane: 'p4', link: `https://claude.ai/oauth/authorize?${query}` }, seq: [7, 3] });
  if (f.event !== 'pane_sign_in') throw new Error('not a sign-in');
  return f.payload.link;
}

const claude = link('http://localhost:54545/callback');

test('the address of the last page is handed on, with or without http', () => {
  const address = 'http://localhost:54545/callback?code=abc-1&state=s-1';
  assert.deepEqual(returnedAddress(claude, ` ${address}\n`), { address });
  assert.deepEqual(returnedAddress(claude, 'localhost:54545/callback?code=abc-1&state=s-1'), { address });
});

test('only the code and the state reach the pane, and no shell sign stays plain', () => {
  const r = returnedAddress(claude, 'http://localhost:54545/callback?code=a;$(id)`x`%0Ab&state=s-1&more=1#frag');
  assert.deepEqual(r, { address: 'http://localhost:54545/callback?code=a%3B%24%28id%29%60x%60%0Ab&state=s-1' });
  assert.ok('error' in returnedAddress(link('http://localhost:54545/$(id)'), 'http://localhost:54545/$(id)?code=a&state=s-1'));
});

test('an address that is not from this sign-in is refused without being quoted', () => {
  for (const [bad, why] of [
    ['', /Paste/],
    ['abc-1', /not the last page/],
    [claude, /not the last page/],
    ['http://localhost:1455/callback?code=abc-1&state=s-1', /not the last page/],
    ['http://localhost.evil.example:54545/callback?code=abc-1&state=s-1', /not the last page/],
    ['http://localhost:54545/callback?error=access_denied&state=s-1', /no sign-in code/],
    ['http://localhost:54545/callback?code=abc-1&state=old', /another sign-in/],
    ['http://localhost:54545/callback?code=abc-1', /another sign-in/],
  ] as const) {
    const r = returnedAddress(claude, bad);
    assert.ok('error' in r, bad);
    assert.match(r.error, why);
    assert.ok(!r.error.includes('abc-1'));
  }
});
