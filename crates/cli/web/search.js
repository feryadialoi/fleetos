// Search (specs/search.md): a field, and under it the work that has the words, each a button
// that opens the work at that line. Loaded after lists.js and app.js's helpers.
'use strict';

const SEARCH_WAIT = 250;

function searchDay(at) {
  const t = new Date(at), today = new Date();
  const days = Math.round((new Date(today.toDateString()) - new Date(t.toDateString())) / 864e5);
  if (days === 0) return 'today';
  if (days === 1) return 'yesterday';
  return t.toLocaleDateString('en-GB', { day: 'numeric', month: 'short', year: t.getFullYear() === today.getFullYear() ? undefined : 'numeric' });
}

// The agent and the computer in the words of the page, where it has them.
const searchAgent = (f) => (typeof short === 'function' ? short(f.host ? `${f.worker}@${f.host}` : f.worker) : f.worker);
const searchComputer = (host) => (host && typeof pc === 'function' ? pc(host) : host);

function searchHit(f) {
  const where = [searchAgent(f), f.project, searchComputer(f.host), searchDay(f.at)].filter(Boolean).join(', ');
  return h('li', {}, h('button', { type: 'button', class: 'search-hit', onclick: () => openAt({ worker: f.worker, task: f.task, seq: f.seq, host: f.host }) },
    h('span', { class: 'search-title' }, f.title.replace(/`/g, '')),
    h('span', { class: 'search-line' }, f.line.map(([text, hit]) => [text.replace(/`/g, ''), hit]).map(([text, hit]) => (hit ? h('mark', {}, text) : text))),
    h('span', { class: 'search-where' }, where)));
}

/**
 * Fill `box` with the search field and what is found. Filling it again keeps what is there, so a
 * caller may do so each time the view is shown. It begins with `first`, and tells `changed(words)`.Choosing one calls `openAt({worker, task, seq, host})`.
 */
function searchView(box, first = '', changed = () => {}) {
  if (box.querySelector(':scope > .search-box')) return;
  const field = h('input', { type: 'search', class: 'ds-input search-field', 'aria-label': 'Search', placeholder: 'Search what was asked, said and changed', autocomplete: 'off', spellcheck: 'false' });
  const state = h('p', { class: 'search-state', role: 'status' }), away = h('p', { class: 'search-away', hidden: true });
  const why = h('p', { class: 'ds-error search-why', role: 'alert', hidden: true }), list = h('ul', { class: 'search-list' });
  box.append(h('div', { class: 'search-box' }, field, why, state, away, list));
  let turn = 0, timer = 0, shown = '', asked = '';
  const clear = () => { list.replaceChildren(); shown = ''; set(state, ''); away.hidden = true; why.hidden = true; };
  async function look() {
    clearTimeout(timer);
    const q = field.value.trim();
    if (q === asked) return;
    asked = q;
    const mine = ++turn;
    changed(q);
    if (!q) return clear();
    if (!list.children.length) set(state, 'Searching');
    try {
      const got = await api(`/api/search?q=${encodeURIComponent(q)}`);
      if (mine !== turn) return;
      why.hidden = true;
      const next = JSON.stringify(got.found);
      if (next !== shown) { shown = next; list.replaceChildren(...got.found.map(searchHit)); }
      const n = got.found.length;
      set(state, n === 0 ? `Nothing has "${q}".` : n === 50 ? 'The 50 that fit best' : `${n} found`);
      set(away, got.missing.length ? `Not searched, because not connected: ${got.missing.map(searchComputer).join(', ')}` : '');
      away.hidden = !got.missing.length;
    } catch (e) {
      if (mine !== turn) return;
      asked = '';
      set(state, '');
      set(why, `${e.message} Press Enter to search again.`);
      why.hidden = false;
    }
  }
  field.addEventListener('input', () => { clearTimeout(timer); timer = setTimeout(look, SEARCH_WAIT); });
  field.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); look(); } });
  field.value = first;
  field.focus();
  if (first) look();
}
