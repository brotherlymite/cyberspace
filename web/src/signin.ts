// Finishing a sign-in on the VPS (SPEC 11.6). The browser ends on a
// `localhost` page that does not load, and you paste its address. It must
// belong to the sign-in you started before it is typed into the pane.

import type { SignInLink } from './types.ts';

export type Returned = { address: string } | { error: string };

function parseUrl(text: string): URL | null {
  try {
    return new URL(text);
  } catch {
    return null;
  }
}

/** The address to hand to the program in the pane, or what is wrong with the pasted one. The error never holds it. */
export function returnedAddress(link: SignInLink, typed: string): Returned {
  const text = typed.trim();
  if (text === '') return { error: 'Paste the address of the last page first.' };
  const want = parseUrl(link)?.searchParams;
  const back = parseUrl(want?.get('redirect_uri') ?? '');
  // An address bar may leave `http://` out.
  const got = parseUrl(/^(?:localhost|127\.0\.0\.1):/.test(text) ? `http://${text}` : text);
  if (!want || !back || !got || got.origin !== back.origin || got.pathname !== back.pathname) {
    return { error: 'That is not the last page. Its address starts with http://localhost.' };
  }
  const code = got.searchParams.get('code');
  if (!code) return { error: 'That address has no sign-in code. Did you approve the sign-in?' };
  const state = got.searchParams.get('state') ?? '';
  if (state !== (want.get('state') ?? '')) return { error: 'That address is from another sign-in. Copy the newest page.' };
  // The page came from the pane, and a shell may read this line: plain path parts only.
  if (!/^[\w./-]*$/.test(back.pathname)) return { error: 'The deck cannot finish this sign-in. Paste the address into the terminal yourself.' };
  // Written anew, so nothing else you pasted reaches the pane.
  return { address: `${back.origin}${back.pathname}?${new URLSearchParams({ code, state }).toString()}` };
}
