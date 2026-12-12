// A small modal question with Cancel and one action button, and at most one checkbox.

import { byId } from './dom.ts';

/** Ask before a step that cannot be undone. Resolves true when you pick the action. */
export async function ask(text: string, action: string, danger = false): Promise<boolean> {
  return (await show({ text, action, danger, option: null })).ok;
}

/** A question with one checkbox under it, off at first. */
export interface Question {
  text: string;
  action: string;
  /** The checkbox label. */
  option: string;
  danger: boolean;
}

/** Like `ask`, and says whether you ticked the checkbox. */
export function askWith(q: Question): Promise<{ ok: boolean; option: boolean }> {
  return show(q);
}

function show(q: { text: string; action: string; danger: boolean; option: string | null }): Promise<{ ok: boolean; option: boolean }> {
  const dialog = byId('confirm', HTMLDialogElement);
  const ok = byId('confirm-ok', HTMLButtonElement);
  const row = byId('confirm-option');
  const box = byId('confirm-option-box', HTMLInputElement);
  byId('confirm-text').textContent = q.text;
  byId('confirm-option-text').textContent = q.option ?? '';
  row.hidden = q.option === null;
  box.checked = false;
  ok.textContent = q.action;
  ok.classList.toggle('btn-danger', q.danger);
  dialog.returnValue = '';
  return new Promise((resolve) => {
    dialog.addEventListener('close', () => resolve({ ok: dialog.returnValue === 'ok', option: q.option !== null && box.checked }), { once: true });
    dialog.showModal();
    // Start on Cancel, so Enter never confirms by accident.
    const cancel = dialog.querySelector('button[value="cancel"]');
    if (cancel instanceof HTMLButtonElement) cancel.focus();
  });
}
