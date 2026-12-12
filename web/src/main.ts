// The window's entry point. When the window cannot start, a banner at the
// top says why: there is no console to read in the app.

import { App } from './app.ts';
import { errorText } from './bridge.ts';
import { h } from './dom.ts';
import { cleanLine } from './text.ts';

function showStartError(e: unknown): void {
  const banner = h(
    'div',
    { class: 'banner', data: { link: 'down' }, attrs: { role: 'alert' } },
    h('span', { class: 'banner-mark', attrs: { 'aria-hidden': 'true' } }),
    h('span', { class: 'banner-title', text: 'Cyberspace could not start' }),
    h('span', { class: 'banner-text', text: cleanLine(errorText(e), 300) }),
  );
  (document.getElementById('main') ?? document.body).prepend(banner);
}

try {
  await new App().start();
} catch (e) {
  showStartError(e);
}
