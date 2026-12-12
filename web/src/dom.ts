// Build elements without innerHTML, so untrusted text always lands in the page
// only through textContent or attributes.

type Attr = string | number | boolean | null | undefined;
export type Child = Node | string | null | undefined | false | Child[];

export interface Props {
  class?: string;
  text?: string;
  title?: string;
  attrs?: Record<string, Attr>;
  data?: Record<string, string>;
  on?: {
    click?: (e: MouseEvent) => void;
    input?: (e: Event) => void;
    change?: (e: Event) => void;
    keydown?: (e: KeyboardEvent) => void;
  };
}

export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: Props = {},
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  if (props.class) el.className = props.class;
  if (props.title) el.title = props.title;
  if (props.text !== undefined) el.textContent = props.text;
  for (const [k, v] of Object.entries(props.attrs ?? {})) {
    if (v === null || v === undefined || v === false) continue;
    el.setAttribute(k, v === true ? '' : String(v));
  }
  Object.assign(el.dataset, props.data ?? {});
  // Seen through its HTMLElement type, the listeners get their event types.
  const target: HTMLElement = el;
  if (props.on?.click) target.addEventListener('click', props.on.click);
  if (props.on?.input) target.addEventListener('input', props.on.input);
  if (props.on?.change) target.addEventListener('change', props.on.change);
  if (props.on?.keydown) target.addEventListener('keydown', props.on.keydown);
  append(el, children);
  return el;
}

/** Replace the children of `el`, skipping empty ones. */
export function fill(el: Element, ...children: Child[]): void {
  el.replaceChildren();
  append(el, children);
}

function append(el: Element, children: Child[]): void {
  for (const c of children) {
    if (c === null || c === undefined || c === false) continue;
    if (Array.isArray(c)) append(el, c);
    else el.append(c);
  }
}

/**
 * The element with this id, checked to be of `type` when one is given.
 * The page markup is fixed, so a missing id or another kind of element is a bug.
 */
export function byId(id: string): HTMLElement;
export function byId<T extends HTMLElement>(id: string, type: new () => T): T;
export function byId<T extends HTMLElement>(id: string, type?: new () => T): T | HTMLElement {
  const el = document.getElementById(id);
  if (type) {
    if (el instanceof type) return el;
  } else if (el) {
    return el;
  }
  throw new Error(`missing element #${id}${type ? ` of type ${type.name}` : ''}`);
}

/** A lamp shape (SPEC 11.3). The shape and color come from CSS. */
export function lampEl(lamp: string): HTMLSpanElement {
  return h('span', { class: 'lamp', data: { lamp }, attrs: { 'aria-hidden': 'true' } });
}

/** True when keys typed now go to a text field or a terminal. */
export function typingTarget(el: Element | null): boolean {
  if (!el) return false;
  return el.closest('input, textarea, select, [contenteditable], .xterm') !== null;
}
