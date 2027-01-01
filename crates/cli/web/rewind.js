// Going back in a conversation (specs/rewind.md): a button beside a message of the person, which
// says first what will change, and then offers to undo it. Loaded after lists.js and app.js's
// helpers.
'use strict';

// What was made for each message, so that a view drawn again keeps the panel and its undo.
const rewinds = new Map();

const REWIND_STAYS = 'Commits, pushes and what was done outside the folder stay.';

function rewindFiles(title, rows) {
  if (!rows.length) return null;
  return h('div', {}, h('p', { class: 'rewind-title' }, title), h('ul', { class: 'rewind-files' }, rows.map((row) => h('li', {}, row))));
}

// Put the message in the box, before whatever is half typed there. Gives how to take it out.
function rewindFill(box, text) {
  if (!box) return () => {};
  const typed = box.value;
  const put = typed.trim() ? `${text}\n\n${typed}` : text;
  const set = (value) => { box.value = value; box.dispatchEvent(new Event('input', { bubbles: true })); };
  set(put);
  box.focus();
  // Only what was put there is taken out again, not what was changed since.
  return () => { if (box.value === put) set(typed); };
}

/**
 * The element to show beside `item`, a message of the person in the conversation
 * (`{seq, task, ...}` or `{id, task, ...}`). `worker` is the agent's id on the page, `box` the
 * field a message is typed in, and `done` is called after anything changed. The same message
 * gives the same element.
 */
function rewindAt(item, { worker, box, done } = {}) {
  const seq = Number(item.seq ?? item.id), key = `${worker}#${seq}`;
  const made = rewinds.get(key);
  if (made) { made.use(box, done); return made.el; }
  let into = box, told = done;
  const open = h('button', { type: 'button', class: 'ds-btn ds-btn-sm rewind-open', 'aria-expanded': 'false' }, 'Go back to here');
  const panel = h('div', { class: 'rewind-panel', role: 'group', 'aria-label': 'Go back to here', hidden: true });
  const el = h('div', { class: 'rewind-at' }, open, panel);
  const ask = (body) => post('/api/rewind', { agent: worker, ...body });
  let busy = false, takeOut = () => {};

  const close = () => { panel.hidden = true; open.setAttribute('aria-expanded', 'false'); };
  const button = (label, doIt, look = '') => h('button', { type: 'button', class: `ds-btn ds-btn-sm ${look}`, onclick: () => doIt() }, label);
  const show = (...parts) => {
    panel.replaceChildren(...parts.filter(Boolean));
    panel.hidden = false;
    open.setAttribute('aria-expanded', 'true');
  };
  const note = (text, kind = 'rewind-note') => (text ? h('p', { class: kind }, text) : null);
  const row = (...buttons) => h('div', { class: 'rewind-row' }, buttons);
  const left = (list) => rewindFiles('These stay as they are', (list || []).map((l) => `${l.path}: ${l.why}`));

  // One step at a time: a second press while it works does nothing.
  async function step(work, retry) {
    if (busy) return;
    busy = true;
    for (const b of panel.querySelectorAll('button')) b.disabled = true;
    try {
      await work();
    } catch (e) {
      // What is gone or over does not come back by asking again.
      const again = !/already went back|has ended|cannot be undone any more/.test(e.message);
      show(h('p', { class: 'ds-error rewind-why', role: 'alert' }, e.message), row(again && button('Try again', retry), button('Close', close)));
    } finally {
      busy = false;
    }
  }

  const undoable = (undo, ...parts) => show(
    note('You went back to here. The agent knows nothing of what came after.', 'rewind-done'),
    ...parts,
    row(button('Undo', () => back(undo), 'ds-btn-primary'), button('Close', close)));

  const back = (undo) => step(async () => {
    const got = await ask({ op: 'undo', undo });
    takeOut();
    show(note('Going back was undone.', 'rewind-done'), left(got.left), note(got.why), row(button('Close', close)));
    told?.();
  }, () => back(undo));

  const go = () => step(async () => {
    const got = await ask({ op: 'go', task: item.task, seq });
    takeOut = rewindFill(into, got.text);
    undoable(got.undo, rewindFiles('Put back', got.files || []), left(got.left), note(got.why));
    told?.();
  }, look);

  const look = () => step(async () => {
    show(note('Looking at what would change'));
    const got = await ask({ op: 'look', task: item.task, seq });
    if (got.undo) return undoable(got.undo);
    const files = got.files.length
      ? rewindFiles(got.files.length === 1 ? 'This file goes back' : `These ${got.files.length} files go back`, got.files)
      : note(got.kept ? 'No file has to change.' : '');
    show(files, left(got.left), note(got.why), note(REWIND_STAYS),
      row(button('Go back', go, 'ds-btn-primary'), button('Keep as it is', close)));
    panel.querySelector('.ds-btn-primary').focus();
  }, () => look());

  open.addEventListener('click', () => (panel.hidden ? look() : close()));
  el.addEventListener('keydown', (e) => { if (e.key === 'Escape' && !panel.hidden) { e.stopPropagation(); close(); open.focus(); } });
  rewinds.set(key, { el, use: (b, d) => { into = b; told = d; } });
  return el;
}
