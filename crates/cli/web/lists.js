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
const btn = (label, onclick, look = '') => h('button', { type: 'button', class: `ds-btn ds-btn-sm ${look}`, onclick }, label);
const phone = () => innerWidth <= 900;

// Each kind of agent: its name and its mark. One without a mark of its own shows its first letter.
// The agents a person brings are added to it as their computers tell of them (`learn`).
const AGENTS = {
  claude: ['Claude', '/logo/claude.svg'], agy: ['Antigravity', '/logo/agy.png'], agentos: ['AgentOS', '/logo/agentos.svg'],
  opencode: ['OpenCode', '/logo/opencode.svg'], codex: ['Codex', '/logo/codex.svg'], pi: ['Pi', '/logo/pi.svg'],
  gemini: ['Gemini CLI', '/logo/gemini.svg'], copilot: ['GitHub Copilot', '/logo/copilot.svg'], mimo: ['MiMo'],
  qwen: ['Qwen Code', '/logo/qwen.svg'], kimi: ['Kimi', '/logo/kimi.svg'], cursor: ['Cursor', '/logo/cursor.svg'], droid: ['Droid'],
};
const agentName = (kind) => (Object.hasOwn(AGENTS, kind) ? AGENTS[kind][0] : kind);
// The pictures each computer has of its own for its agents: a logo beside a definition, or AgentOS in
// the color chosen there. They stay while a computer is asked again or is away.
const pictures = new Map();
/** The picture of `kind` on the computer `host`. */
const picture = (kind, host = '') => pictures.get(host)?.get(kind) || (Object.hasOwn(AGENTS, kind) && AGENTS[kind][1]) || '';
function mark(kind, host = '') {
  const src = picture(kind, host);
  return src ? h('img', { class: 'mark', src, alt: '', 'data-of': kind, 'data-on': host }) : h('i', { class: 'mark letter', 'data-letter': cap(agentName(kind))[0], 'aria-hidden': 'true' });
}

// The agents of each computer ('' is this one), as it told: `{ agents, problems }`. One with an
// older FleetOS has an empty answer, and the agents in daily use.
const here = new Map(), DAILY = ['claude', 'agy', 'agentos'];
const agentOn = (host, kind) => here.get(host)?.agents?.find((a) => a.id === kind);
/** The agents to choose from for work on the computer `host`. */
function offered(host) {
  const can = here.get(host)?.agents?.filter((a) => a.on && a.found && a.works && a.on_page).map((a) => a.id);
  return can?.length ? can : DAILY;
}
async function learn(host) {
  const asked = {};
  here.set(host, asked);
  try {
    const got = await call('settings', { op: 'agents', ...(host ? { host } : {}) });
    // Another question was asked meanwhile, or the computer went away.
    if (here.get(host) !== asked) return;
    for (const a of got.agents) if (a.on) AGENTS[a.id] = [a.name, AGENTS[a.id]?.[1] || a.picture];
    here.set(host, got);
    pictures.set(host, new Map(got.agents.filter((a) => a.picture).map((a) => [a.id, a.picture])));
    // Marks that are on the page already get the new picture where they are.
    for (const el of document.querySelectorAll('img.mark')) {
      const src = picture(el.dataset.of, el.dataset.on);
      if (src && el.getAttribute('src') !== src) el.src = src;
    }
  } catch { return; }
  dispatchEvent(new Event('agents'));
}
/** Ask each computer that can be reached and was not asked yet; forget one that is away. */
function learnAll() {
  for (const c of board.computers) {
    const host = c.id === board.host ? '' : c.id;
    if (host && (!c.joined || c.away || c.state === 'offline')) here.delete(host);
    else if (!here.has(host)) learn(host);
  }
}
/** The kind of the agent `id`, such as claude.fix-login; nothing for a name that is no agent's. */
const kindOf = (id) => { if (id.startsWith('held:')) return by(id)?.kind || null; const [kind, rest] = id.split(/\.(.*)/s); return rest && Object.hasOwn(AGENTS, kind) ? kind : null; };
/** `text`, the name of the agent `id`, with its mark before it. */
const marked = (id, text) => { const kind = kindOf(id); return [kind && mark(kind, at(id)[1]), text]; };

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
const choiceRow = (title, sub, on, onclick, kind, host) =>
  h('button', { type: 'button', class: 'choice', role: 'option', 'aria-selected': String(on), onclick }, h('span', {}, kind && mark(kind, host), title), sub ? h('small', {}, sub) : '');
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
/** Open the panel for `anchor` with `choices`: `{ group }` or `{ value, text, label, sub, kind, host }`, with
 * the mark of `kind` on `host` before it. */
function openList(anchor, choices, value, pick) {
  // Inside a dialog only what is in the dialog can be used.
  const place = anchor.closest('dialog') || document.body;
  if (listPanel.parentNode !== place) { if (listPanel.matches(':popover-open')) listPanel.hidePopover(); place.append(listPanel); }
  listPanel.replaceChildren(...choices.map((c) => (c.group ? h('h3', {}, c.group) : choiceRow(c.label ?? c.text, c.sub, c.value === value, () => { listPanel.hidePopover(); pick(c.value); }, c.kind, c.host))));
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
      if (kind) el.prepend(mark(kind, named().host));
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
