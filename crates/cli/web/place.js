'use strict';
// Where new work goes, or which agent gets a word: a button that opens the computers on the left
// and the folders and agents of one of them on the right (specs/web-console.md R-021). The value
// is 'new:<computer>|<folder>', with no computer for this one, or 'to:<agent>'.

/** `changed(chosen)` is called after a choice, and with nothing when the board moved the value. */
function placePicker({ changed }) {
  // A computer with more folders than this shows the ones used last, and the rest on request.
  const FEW = 6;
  let value = '', shown = '', wasOpen = false, key = null, every = false;
  let used = JSON.parse(localStorage.getItem('fleetos-folders') || '[]');
  // What the person chose. It stays theirs while its computer is away, asleep for example.
  let wanted = localStorage.getItem('fleetos-target');

  const logo = h('span', { class: 'who' }), name = h('span', { class: 'picked' });
  const button = h('button', { type: 'button', class: 'pick drop place-pick', 'aria-haspopup': 'dialog', 'aria-expanded': 'false', onpointerdown: () => { wasOpen = panel.matches(':popover-open'); }, onclick: () => { if (!wasOpen) open(); wasOpen = false; } }, logo, name);
  const computers = h('div', { class: 'kinds places', role: 'tablist', 'aria-label': 'Computer' });
  const search = h('input', { class: 'ds-input', type: 'search', placeholder: 'Search, or type a folder path', 'aria-label': 'Search, or type a folder path', autocomplete: 'off', spellcheck: 'false', oninput: () => { draw(); list.scrollTop = 0; } });
  const list = h('div', { class: 'models', role: 'listbox', 'aria-label': 'Folder or agent' });
  const panel = h('div', { id: 'places', class: 'pop split', popover: 'auto', role: 'dialog', 'aria-label': 'Where the work goes' }, computers, h('div', { class: 'offer' }, search, list));
  document.body.append(panel);

  const fresh = () => value.startsWith('new:');
  const host = () => (fresh() ? value.slice(4).split('|')[0] : '');
  const cwd = () => (fresh() ? value.slice(value.indexOf('|') + 1) : '');
  const hostOf = (id) => id.split('@')[1] || '';
  // A server's page is for the laptops that joined it, so they come first there.
  function places() {
    const joined = board.computers.filter((c) => c.joined).map((c) => ({ id: c.id, name: c.id, note: c.away ? 'Not reachable now' : '' }));
    const here = { id: '', name: board.host, note: board.me ? 'The server itself' : 'This computer' };
    return board.me ? [...joined, here] : [here, ...joined];
  }
  const holds = (v) => Boolean(v) && (v.startsWith('to:')
    ? board.agents.some((a) => a.id === v.slice(3))
    : v.startsWith('new:') && !v.endsWith('|') && places().some((p) => p.id === v.slice(4).split('|')[0]));

  function choose(v) {
    value = wanted = v;
    localStorage.setItem('fleetos-target', v);
    if (fresh()) localStorage.setItem('fleetos-folders', JSON.stringify(used = [v, ...used.filter((u) => u !== v)].slice(0, 30)));
    panel.hidePopover();
    drawButton();
    changed(true);
  }

  function drawButton() {
    const several = places().length > 1;
    let text;
    if (value.startsWith('to:')) text = `Tell ${full(value.slice(3))}`;
    else if (!cwd()) text = 'Choose a folder';
    else {
      // Two folders of one name are told apart by the folder above.
      const parts = cwd().split('/').filter(Boolean), its = board.projects.filter((p) => (p.host || '') === host() && p.name === parts.at(-1));
      text = (its.length > 1 ? parts.slice(-2).join('/') : parts.at(-1) || '/') + (several ? ` on ${host() || board.host}` : '');
    }
    const kind = value.startsWith('to:') ? kindOf(value.slice(3)) : null;
    logo.replaceChildren(...(kind ? [mark(kind)] : []));
    logo.hidden = !kind;
    set(name, text);
    button.title = fresh() ? cwd() : text;
    button.setAttribute('aria-label', `Where the work goes: ${text}`);
  }

  function draw() {
    if (!panel.matches(':popover-open')) return;
    const all = places();
    if (!all.some((p) => p.id === shown)) shown = all[0].id;
    computers.hidden = all.length < 2;
    const tab = [...computers.children].indexOf(document.activeElement), row = [...list.querySelectorAll('.choice')].indexOf(document.activeElement);
    computers.replaceChildren(...all.map((p) => h('button', { type: 'button', role: 'tab', 'aria-selected': String(p.id === shown), onclick: () => { shown = p.id; search.value = ''; every = false; draw(); list.scrollTop = 0; } }, h('span', {}, p.name), p.note ? h('small', {}, p.note) : '')));
    const typed = search.value.trim(), find = typed.toLowerCase();
    const folders = board.projects.filter((p) => (p.host || '') === shown && `${p.name} ${p.cwd}`.toLowerCase().includes(find));
    const last = (p) => { const i = [value, ...used].indexOf(`new:${shown}|${p.cwd}`); return i < 0 ? 1e6 : i; };
    folders.sort((a, b) => last(a) - last(b));
    const cut = !every && !find && folders.length > FEW + 1 ? FEW : folders.length;
    const agents = board.agents.filter((a) => hostOf(a.id) === shown && a.id.toLowerCase().includes(find));
    // A path that is typed goes first; it may be one no work was done in yet.
    const path = typed.startsWith('/') && typed.length > 1 ? typed.replace(/\/+$/, '') : '';
    const own = path && !folders.some((p) => p.cwd === path);
    const rows = [
      ...(own ? [choiceRow('Start in this folder', path, false, () => choose(`new:${shown}|${path}`))] : []),
      ...(folders.length ? [h('h3', {}, 'Start new work in')] : []),
      ...folders.slice(0, cut).map((p) => { const v = `new:${shown}|${p.cwd}`; return choiceRow(p.name, p.cwd, v === value, () => choose(v)); }),
      ...(cut < folders.length ? [h('button', { type: 'button', class: 'choice more', onclick: () => { every = true; draw(); list.querySelectorAll('.choice')[cut]?.focus(); } }, `Show ${folders.length - cut} more folders`)] : []),
      ...(agents.length ? [h('h3', {}, 'Or tell an agent')] : []),
      ...agents.map((a) => choiceRow(a.id.split('@')[0], '', value === `to:${a.id}`, () => choose(`to:${a.id}`), kindOf(a.id))),
    ];
    list.replaceChildren(...(rows.length ? rows : [h('p', { class: 'said' }, find ? 'Nothing has that name. To use another folder, type its whole path, starting with /.' : 'No work was done there yet. Type the path of a folder above, starting with /.')]));
    if (tab >= 0) computers.children[tab]?.focus();
    if (row >= 0) list.querySelectorAll('.choice')[row]?.focus();
  }

  function open() {
    shown = fresh() ? host() : hostOf(value);
    search.value = '';
    every = false;
    panel.showPopover();
    draw();
    placeBy(panel, button, 590);
    list.querySelector('[aria-selected=true]')?.scrollIntoView({ block: 'nearest' });
    // On a phone a focused field opens the keyboard over the list.
    (phone() ? computers.querySelector('[aria-selected=true]') || button : search).focus();
  }
  panel.addEventListener('toggle', (e) => {
    button.setAttribute('aria-expanded', String(e.newState === 'open'));
  });
  panel.addEventListener('keydown', (e) => {
    const tabs = [...computers.children], at = tabs.indexOf(document.activeElement);
    if (at >= 0) {
      const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
      if (step) { e.preventDefault(); tabs[Math.max(0, Math.min(tabs.length - 1, at + step))].focus(); }
      if (e.key === 'ArrowRight') { e.preventDefault(); list.querySelector('.choice')?.focus(); }
    } else if (e.target === search) {
      if (e.key === 'Enter') { e.preventDefault(); if (search.value.trim()) list.querySelector('.choice')?.click(); }
      if (e.key === 'ArrowDown') { e.preventDefault(); list.querySelector('.choice')?.focus(); }
    } else if (e.key === 'ArrowLeft') {
      e.preventDefault();
      computers.querySelector('[aria-selected=true]')?.focus();
    } else rowKeys(e, [...list.querySelectorAll('.choice')]);
  });
  addEventListener('resize', () => { if (panel.matches(':popover-open')) placeBy(panel, button, 590); });

  return {
    button, fresh, host, cwd, open,
    agent: () => value.slice(3),
    /** The board changed. Until the person chooses, work goes to a folder of the first computer that has one. */
    follow(busy) {
      const now = JSON.stringify([board.projects, board.agents.map((a) => a.id), board.computers.map((c) => [c.id, c.joined, c.away])]);
      if (now === key) return;
      key = now;
      const first = places().map((p) => board.projects.find((q) => (q.host || '') === p.id)).find(Boolean);
      if (holds(wanted)) value = wanted;
      // Also when the first laptop joins while the box still aims at the server.
      else if (!holds(value) || (!busy && board.me && fresh() && !host() && first?.host)) {
        value = first ? `new:${first.host || ''}|${first.cwd}` : 'new:|';
      }
      drawButton();
      draw();
      changed();
    },
  };
}
