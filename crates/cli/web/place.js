'use strict';
// Where new work goes (specs/web-console.md R-021): the folders used last, one press each, and
// for another one the computers first and then the folders of the one that is chosen. The value
// is 'new:<computer>|<folder>', with no computer for this one.

/** `changed(chosen)` is called after a choice, and with nothing when the board moved the value. */
function placePicker({ changed }) {
  // So many folders at once, here and in the list of a computer; the rest on request.
  const LAST = 4, FEW = 8;
  let value = '', shown = null, key = null, every = false, open = false;
  let used = JSON.parse(localStorage.getItem('fleetos-folders') || '[]').filter((u) => typeof u === 'string' && u.startsWith('new:'));
  // What the person chose. It stays theirs while its computer is away, asleep for example.
  let wanted = localStorage.getItem('fleetos-target');
  if (!wanted?.startsWith('new:')) wanted = null;

  const chips = h('div', { class: 'opts', role: 'group', 'aria-label': 'Folder' });
  const tabs = h('div', { class: 'ds-tabs', role: 'tablist', 'aria-label': 'Computer' });
  const search = h('input', { class: 'ds-input', type: 'search', 'aria-label': 'Search, or type a folder path', autocomplete: 'off', spellcheck: 'false', oninput: () => draw() });
  const list = h('div', { class: 'folders' });
  const finder = h('div', { class: 'finder' }, tabs, search, list);
  const el = h('div', {}, chips, finder);

  const split = (v) => { const i = v.indexOf('|'); return [v.slice(4, i), v.slice(i + 1)]; };
  // Before a folder is chosen: the computer one is looked for on.
  const host = () => (value ? split(value)[0] : board ? shown ?? places()[0].id : ''), cwd = () => (value ? split(value)[1] : '');
  // A server's page is for the laptops that joined it, so they come first there.
  function places() {
    const joined = board.computers.filter((c) => c.joined), here = { id: '' };
    return board.me ? [...joined, here] : [here, ...joined];
  }
  const holds = (v) => Boolean(v) && Boolean(split(v)[1]) && places().some((p) => p.id === split(v)[0]);
  const base = (path) => path.split('/').filter(Boolean).at(-1) || '/';
  /** The folder's name; two of one name on a computer are told apart by the folder above. */
  function named(v) {
    const [on, path] = split(v), twins = board.projects.filter((p) => (p.host || '') === on && base(p.cwd) === base(path));
    return twins.length > 1 ? path.split('/').filter(Boolean).slice(-2).join('/') : base(path);
  }

  function choose(v) {
    value = wanted = v;
    localStorage.setItem('fleetos-target', v);
    localStorage.setItem('fleetos-folders', JSON.stringify(used = [v, ...used.filter((u) => u !== v)].slice(0, 30)));
    open = false;
    draw();
    changed(true);
  }

  function draw() {
    if (!board) return;
    const all = places(), several = all.length > 1;
    const known = [...board.projects].sort((a, b) => b.used - a.used).map((p) => `new:${p.host || ''}|${p.cwd}`);
    const last = [...new Set([...used.filter(holds), ...known.filter(holds)])].slice(0, LAST);
    // The order of the chips stays while one goes from one to the other.
    if (value && holds(value) && !last.includes(value)) last[last.length < LAST ? last.length : LAST - 1] = value;
    last.sort((a, b) => named(a).localeCompare(named(b)));
    const away = (id) => board.computers.some((c) => c.id === id && c.away);
    const sig = JSON.stringify([last, value, open, several, last.map((v) => away(split(v)[0])), board.computers.map((c) => c.name)]);
    if (chips.dataset.sig !== sig) {
      chips.dataset.sig = sig;
      const focus = [...chips.children].indexOf(document.activeElement);
      chips.replaceChildren(...last.map((v) => opt(v === value && !open, named(v), several && `on ${pc(split(v)[0])}${away(split(v)[0]) ? ', not reachable now' : ''}`, () => choose(v), split(v)[1])),
        opt(open, 'Another folder', '', () => { open = !open; shown = host(); every = false; search.value = ''; draw(); if (open && !phone()) search.focus(); }));
      if (focus >= 0) chips.children[Math.min(focus, chips.children.length - 1)]?.focus();
    }
    // With no folder to press, the search is there at once.
    const find = open || !last.length;
    finder.hidden = !find;
    if (find) drawFinder(all);
  }
  function drawFinder(all) {
    if (!all.some((p) => p.id === shown)) shown = all[0].id;
    tabs.hidden = all.length < 2;
    const tab = [...tabs.children].indexOf(document.activeElement), row = [...list.children].indexOf(document.activeElement);
    tabs.replaceChildren(...all.map((p) => h('button', { type: 'button', role: 'tab', class: 'ds-tab', 'aria-selected': String(p.id === shown), onclick: () => { shown = p.id; search.value = ''; every = false; draw(); if (!value) changed(); } }, pc(p.id))));
    search.placeholder = phone() ? 'Search, or type a path' : `Search the folders on ${pc(shown)}, or type a whole path`;
    const typed = search.value.trim(), find = typed.toLowerCase();
    const folders = board.projects.filter((p) => (p.host || '') === shown && `${p.name} ${p.cwd}`.toLowerCase().includes(find));
    const last = (p) => { const i = [value, ...used].indexOf(`new:${shown}|${p.cwd}`); return i < 0 ? 1e6 : i; };
    folders.sort((a, b) => last(a) - last(b));
    const cut = !every && !find && folders.length > FEW + 1 ? FEW : folders.length;
    // A path that is typed goes first; it may be one no work was done in yet.
    const path = typed.startsWith('/') && typed.length > 1 ? typed.replace(/\/+$/, '') : '';
    const line = (title, sub, v) => h('button', { type: 'button', class: 'folder-row', 'aria-current': String(v === value), onclick: () => choose(v) }, h('b', {}, title), h('span', {}, sub));
    const rows = [
      ...(path && !folders.some((p) => p.cwd === path) ? [line('Use this folder', path, `new:${shown}|${path}`)] : []),
      ...folders.slice(0, cut).map((p) => line(p.name, p.cwd, `new:${shown}|${p.cwd}`)),
      ...(cut < folders.length ? [h('button', { type: 'button', class: 'folder-row more', onclick: () => { every = true; draw(); list.children[cut]?.focus(); } }, `Show ${folders.length - cut} more folders`)] : []),
    ];
    list.replaceChildren(...(rows.length ? rows : [h('p', { class: 'hint' }, find ? 'Nothing has that name. To use another folder, type its whole path, starting with /.' : 'No work was done there yet. Type the path of a folder above, starting with /.')]));
    if (tab >= 0) tabs.children[tab]?.focus();
    if (row >= 0) list.children[row]?.focus();
  }
  search.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') { e.preventDefault(); if (search.value.trim()) list.querySelector('.folder-row')?.click(); }
    if (e.key === 'ArrowDown') { e.preventDefault(); list.querySelector('.folder-row')?.focus(); }
  });
  list.addEventListener('keydown', (e) => rowKeys(e, [...list.querySelectorAll('.folder-row')]));

  return {
    el, host, cwd,
    name: () => (cwd() ? named(value) : ''),
    ask() { open = true; draw(); search.focus(); },
    /** The board changed. Until the person chooses, work goes to a folder of the first computer that has one. */
    follow(busy) {
      const now = JSON.stringify([board.projects, board.computers.map((c) => [c.id, c.name, c.joined, c.away])]);
      if (now === key) return;
      key = now;
      // The folder used last; on a server's page that of a laptop, when one joined.
      const offered = [...board.projects].filter((p) => holds(`new:${p.host || ''}|${p.cwd}`)).sort((a, b) => b.used - a.used);
      const first = (board.me && offered.find((p) => p.host)) || offered[0];
      if (holds(wanted)) value = wanted;
      // Also when the first laptop joins while work still aims at the server.
      else if (!holds(value) || (!busy && board.me && !host() && first?.host)) value = first ? `new:${first.host || ''}|${first.cwd}` : '';
      draw();
      changed();
    },
  };
}
/** One of several choices, with a second line. */
const opt = (is, title, sub, onclick, tip, kind, host) => h('button', { type: 'button', class: 'opt', 'aria-pressed': String(is), title: tip, onclick }, kind && mark(kind, host), h('span', {}, title, sub ? h('small', {}, sub) : ''));
