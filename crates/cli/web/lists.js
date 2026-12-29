'use strict';
// Loaded first: what every part of the page is drawn with, then its lists.

const $ = (id) => document.getElementById(id);
function h(tag, attrs = {}, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v === true ? '' : v);
  }
  el.append(...kids.flat().filter((x) => x !== null && x !== undefined && x !== false && x !== ''));
  return el;
}
const set = (el, text) => { if (el.textContent !== text) el.textContent = text; };

// Each kind of agent: its name and its mark. One without a mark of its own shows its first letter.
const AGENTS = {
  claude: ['Claude', '/logo/claude.svg'], agy: ['Antigravity', '/logo/agy.png'], agentos: ['AgentOS', '/logo/agentos.svg'],
  opencode: ['OpenCode', '/logo/opencode.svg'], codex: ['Codex'], pi: ['Pi'],
};
function mark(kind) {
  const [name, src] = AGENTS[kind];
  return src ? h('img', { class: 'mark', src, alt: '' }) : h('i', { class: 'mark letter', 'data-letter': name[0], 'aria-hidden': 'true' });
}
/** The kind of the agent `id`, such as claude.fix-login; nothing for a name that is no agent's. */
const kindOf = (id) => { const [kind, rest] = id.split(/\.(.*)/s); return rest && Object.hasOwn(AGENTS, kind) ? kind : null; };
/** `text`, the name of the agent `id`, with its mark before it. */
const marked = (id, text) => { const kind = kindOf(id); return [kind && mark(kind), text]; };

// Every list the page opens (specs/web-console.md R-019): one look, one set of keys. `dropdown`
// is a button with the name, value and change event of a <select>; `suggest` offers words for
// a field that takes any; the agent picker (picker.js) uses the same panel and rows.

/** Put `panel` over or under `anchor`, where there is room. */
function placeBy(panel, anchor, width) {
  const b = anchor.getBoundingClientRect(), w = Math.min(width, innerWidth - 24);
  const above = b.top - 20, below = innerHeight - b.bottom - 20, up = below < Math.min(panel.scrollHeight, 360) && above > below;
  Object.assign(panel.style, {
    width: `${w}px`, left: `${Math.max(12, Math.min(b.left, innerWidth - w - 12))}px`,
    top: up ? 'auto' : `${b.bottom + 6}px`, bottom: up ? `${innerHeight - b.top + 6}px` : 'auto',
    maxHeight: `${Math.max(120, up ? above : below)}px`,
  });
}
const choiceRow = (title, sub, on, onclick, kind) =>
  h('button', { type: 'button', class: 'choice', role: 'option', 'aria-selected': String(on), onclick }, h('span', {}, kind && mark(kind), title), sub ? h('small', {}, sub) : '');
/** Up and Down go through `rows`; a letter goes to the next one that starts with it. */
function rowKeys(e, rows) {
  const at = rows.indexOf(document.activeElement);
  const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
  let to;
  if (step) to = at < 0 ? rows[step > 0 ? 0 : rows.length - 1] : rows[Math.max(0, Math.min(rows.length - 1, at + step))];
  else if (e.key === 'Home') to = rows[0];
  else if (e.key === 'End') to = rows.at(-1);
  else if (at >= 0 && e.key.length === 1 && /\S/.test(e.key) && !e.metaKey && !e.ctrlKey) {
    to = [...rows.slice(at + 1), ...rows.slice(0, at + 1)].find((r) => r.textContent.toLowerCase().startsWith(e.key.toLowerCase()));
  } else return false;
  e.preventDefault();
  to?.focus();
  return true;
}

// The one panel of all dropdowns and suggestions: only one is open at a time.
const listPanel = h('div', { id: 'list', class: 'pop', popover: 'auto', role: 'listbox' });
let listOf = null;
listPanel.addEventListener('toggle', (e) => { if (e.newState === 'closed') { listOf?.setAttribute('aria-expanded', 'false'); listOf = null; } });
listPanel.addEventListener('keydown', (e) => {
  if (e.key === 'Tab') { listPanel.hidePopover(); return; }
  rowKeys(e, [...listPanel.querySelectorAll('.choice')]);
});
addEventListener('resize', () => { if (listOf) placeBy(listPanel, listOf, listPanel.offsetWidth); });
const listOpen = (el) => listOf === el && listPanel.matches(':popover-open');
/** Open the panel for `anchor` with `choices`: `{ group }` or `{ value, text, label, sub, kind }`, with the
 * mark of `kind` before it. */
function openList(anchor, choices, value, pick) {
  // Inside a dialog only what is in the dialog can be used.
  const place = anchor.closest('dialog') || document.body;
  if (listPanel.parentNode !== place) { if (listPanel.matches(':popover-open')) listPanel.hidePopover(); place.append(listPanel); }
  listPanel.replaceChildren(...choices.map((c) => (c.group ? h('h3', {}, c.group) : choiceRow(c.label ?? c.text, c.sub, c.value === value, () => { listPanel.hidePopover(); pick(c.value); }, c.kind))));
  if (listPanel.matches(':popover-open') && listOf !== anchor) listPanel.hidePopover();
  listOf = anchor;
  listPanel.style.width = 'max-content';
  if (!listPanel.matches(':popover-open')) listPanel.showPopover();
  listOf = anchor;
  anchor.setAttribute('aria-expanded', 'true');
  placeBy(listPanel, anchor, Math.max(anchor.offsetWidth, Math.min(listPanel.scrollWidth + 4, 440)));
}

/** A button that opens a list. It has `value`, `choices` and a `change` event. */
function dropdown(attrs, choices = [], first) {
  const text = h('span', { class: 'picked' });
  const el = h('button', { type: 'button', ...attrs, class: `pick drop ${attrs.class || ''}`, 'aria-haspopup': 'listbox', 'aria-expanded': 'false' }, text);
  let value = '', all = [], kind = null;
  const named = () => all.find((c) => !c.group && c.value === value);
  const draw = () => {
    const now = named()?.text ?? value;
    set(text, now);
    if (kind !== (named()?.kind ?? null)) {
      kind = named()?.kind ?? null;
      el.querySelector('.mark')?.remove();
      if (kind) el.prepend(mark(kind));
    }
    el.title = now;
    if (attrs['aria-label']) el.setAttribute('aria-label', `${attrs['aria-label']}: ${now}`);
  };
  Object.defineProperties(el, {
    value: { get: () => value, set: (v) => { value = v; draw(); } },
    choices: { get: () => all, set: (list) => { all = list; if (!named()) value = all.find((c) => !c.group)?.value ?? ''; draw(); } },
  });
  let wasOpen = false;
  // Pressing it while its list is open closes the list, and must not open it anew.
  el.addEventListener('pointerdown', () => { wasOpen = listOpen(el); });
  const open = () => {
    openList(el, all, value, (v) => { el.focus(); if (v === value) return; el.value = v; el.dispatchEvent(new Event('change', { bubbles: true })); });
    (listPanel.querySelector('[aria-selected=true]') || listPanel.querySelector('.choice'))?.focus();
  };
  el.addEventListener('click', () => { if (!wasOpen) open(); wasOpen = false; });
  el.addEventListener('keydown', (e) => { if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); open(); } });
  el.choices = choices;
  if (first !== undefined) el.value = first;
  return el;
}

/** Offer `words` for the field `input`, which also takes anything else. */
function suggest(input, words) {
  const show = () => {
    const typed = input.value.trim().toLowerCase(), left = words.filter((w) => w.toLowerCase().includes(typed));
    if (!left.length || (left.length === 1 && left[0] === input.value)) { if (listOpen(input)) listPanel.hidePopover(); return; }
    openList(input, left.map((w) => ({ value: w, text: w })), input.value, (v) => { input.value = v; input.focus(); });
  };
  input.setAttribute('aria-haspopup', 'listbox');
  input.addEventListener('click', show);
  input.addEventListener('input', show);
  input.addEventListener('keydown', (e) => {
    if (e.key === 'Tab' && listOpen(input)) listPanel.hidePopover();
    if (e.key !== 'ArrowDown') return;
    e.preventDefault();
    if (!listOpen(input)) show();
    listPanel.querySelector('.choice')?.focus();
  });
}
