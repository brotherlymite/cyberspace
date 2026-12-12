// Small shared pieces of the calm interface: a fold that keeps its open
// state across redraws, a `⋯` menu, a `?` tip and a status dot.

import { h, type Child } from './dom.ts';

/** The open state you picked for each fold, by key. Folds you never touched follow their default. */
const picked = new Map<string, boolean>();

/**
 * A disclosure: a one-line summary that opens to `children`. Its open state
 * survives redraws, since the page draws many parts again on each change.
 */
export function fold(key: string, summary: Child, children: Child[], open = false, cls = ''): HTMLDetailsElement {
  const el = h('details', { class: `fold${cls ? ` ${cls}` : ''}` }, h('summary', { class: 'fold-head' }, summary), h('div', { class: 'fold-body' }, children));
  el.open = picked.get(key) ?? open;
  // Setting `open` fires `toggle` too, so only a state that differs from the default counts as yours.
  el.addEventListener('toggle', () => {
    if (el.open === open) picked.delete(key);
    else picked.set(key, el.open);
  });
  return el;
}

export interface MenuItem {
  text: string;
  title?: string;
  click: () => void;
  disabled?: boolean;
  danger?: boolean;
  /** A key hint shown on the right, like "⌃Space ↵". */
  hint?: string;
}

/** The menu open now; one at a time. */
let openMenu: { pop: HTMLElement; button: HTMLButtonElement } | null = null;
let listening = false;

function closeMenu(): void {
  if (!openMenu) return;
  openMenu.pop.remove();
  openMenu.button.setAttribute('aria-expanded', 'false');
  openMenu = null;
}

function listen(): void {
  if (listening) return;
  listening = true;
  document.addEventListener(
    'pointerdown',
    (e) => {
      if (openMenu && !(e.target instanceof Node && (openMenu.pop.contains(e.target) || openMenu.button.contains(e.target)))) closeMenu();
    },
    true,
  );
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && openMenu) {
      e.preventDefault();
      e.stopPropagation();
      const b = openMenu.button;
      closeMenu();
      b.focus();
    }
  });
  window.addEventListener('resize', closeMenu);
  window.addEventListener('blur', closeMenu);
}

/**
 * Open a menu under `button`. The menu lives on the body, so a clipped or
 * scrolled panel never cuts it, and it closes on a pick, a click outside or Esc.
 */
export function showMenu(button: HTMLButtonElement, items: readonly MenuItem[], align: 'left' | 'right' = 'right'): void {
  listen();
  if (openMenu?.button === button) {
    closeMenu();
    return;
  }
  closeMenu();
  const pop = h(
    'div',
    { class: 'popover menu-pop', attrs: { role: 'menu' } },
    items.map((it) =>
      h(
        'button',
        {
          class: `menu-item${it.danger ? ' is-danger' : ''}`,
          title: it.title ?? '',
          attrs: { type: 'button', role: 'menuitem', disabled: it.disabled === true },
          on: {
            click: () => {
              closeMenu();
              it.click();
            },
          },
        },
        h('span', { text: it.text }),
        it.hint ? h('kbd', { text: it.hint }) : null,
      ),
    ),
  );
  document.body.append(pop);
  const r = button.getBoundingClientRect();
  const w = pop.offsetWidth;
  const left = align === 'right' ? Math.max(4, r.right - w) : Math.min(r.left, window.innerWidth - w - 4);
  const below = r.bottom + 4 + pop.offsetHeight <= window.innerHeight;
  pop.style.left = `${left}px`;
  pop.style.top = `${below ? r.bottom + 4 : Math.max(4, r.top - 4 - pop.offsetHeight)}px`;
  button.setAttribute('aria-expanded', 'true');
  openMenu = { pop, button };
  pop.querySelector<HTMLButtonElement>('.menu-item:not(:disabled)')?.focus();
}

/** A `⋯` button that opens a menu of the less common actions. `items` is read on each open. */
export function moreButton(label: string, items: () => readonly MenuItem[], cls = 'icon-btn more-btn'): HTMLButtonElement {
  const b = h('button', { class: cls, text: '⋯', title: label, attrs: { type: 'button', 'aria-label': label, 'aria-haspopup': 'menu', 'aria-expanded': 'false' } });
  b.addEventListener('click', () => showMenu(b, items()));
  return b;
}

/** A small `?` whose tooltip holds the longer explanation. */
export function tip(text: string): HTMLElement {
  return h('span', { class: 'tip', title: text, text: '?', attrs: { tabindex: 0, role: 'note', 'aria-label': text } });
}

export type DotState = 'ok' | 'todo' | 'warn' | 'off';

/** A status dot: done, to do, needs a look, or not known. */
export function dot(state: DotState, title = ''): HTMLElement {
  return h('span', { class: 'dot', data: { state }, title, attrs: { 'aria-hidden': 'true' } });
}
