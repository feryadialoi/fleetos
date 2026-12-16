// The FleetOS console in a browser. The server sends the rows, header, schedule text, event
// lines and forms as the terminal console draws them; this file only lays them out and sends
// what is clicked. Every text from fleetosd goes in as text, never as markup.
'use strict';

// The token arrives in the URL's fragment; it is kept for this tab only and taken out of the
// address bar. A new URL pasted into this tab changes only the fragment, so read it again then.
function takeToken() {
  const m = location.hash.match(/t=([0-9a-f]{64})/);
  if (m) {
    sessionStorage.setItem('fleetos-token', m[1]);
    history.replaceState(null, '', location.pathname);
  }
  return sessionStorage.getItem('fleetos-token') || '';
}
let TOKEN = takeToken();
window.addEventListener('hashchange', () => {
  TOKEN = takeToken();
  location.reload();
});

const TABS = [
  { key: 'workers', title: 'Workers', icon: ['M4 6h16', 'M4 12h16', 'M4 18h10'] },
  { key: 'schedules', title: 'Schedules', icon: ['M12 7v5l3 2', 'M12 3a9 9 0 1 0 0 18a9 9 0 0 0 0-18z'] },
  { key: 'approvals', title: 'Approvals', icon: ['M9 12l2 2 4-4', 'M12 3l7 3v6c0 4.5-3 7.5-7 9-4-1.5-7-4.5-7-9V6z'] },
  { key: 'events', title: 'Events', icon: ['M3 12h4l3-8 4 16 3-8h4'] },
  { key: 'hosts', title: 'Hosts', icon: ['M4 5h16v6H4z', 'M4 13h16v6H4z', 'M8 8h.01', 'M8 16h.01'] },
  { key: 'stats', title: 'Stats', icon: ['M5 20V10', 'M12 20V4', 'M19 20v-7'] },
  { key: 'scripts', title: 'Scripts', icon: ['M8 7l-5 5 5 5', 'M16 7l5 5-5 5'] },
];
const ICONS = {
  close: ['M6 6l12 12', 'M18 6L6 18'],
  theme: ['M12 3a9 9 0 1 0 9 9 7 7 0 0 1-9-9z'],
  plus: ['M12 5v14', 'M5 12h14'],
  terminal: ['M4 17l6-5-6-5', 'M12 19h8'],
};
const EVENTS_KEPT = 500;

const S = {
  tab: 'workers',
  fleet: null,
  fetchedAt: 0,
  // The item the drawer shows: [tab, key].
  open: null,
  events: [],
  hosts: null,
  stats: null,
  live: false,
  // A destructive button pressed once: its id. Pressed again, it acts.
  armed: null,
};

const $ = (id) => document.getElementById(id);
const SVG_NS = 'http://www.w3.org/2000/svg';

// An element with attributes and children; strings become text nodes.
function h(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined || v === null || v === false) continue;
    if (k === 'class') e.className = v;
    else if (k.startsWith('on')) e[k] = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  for (const k of kids.flat()) {
    if (k === null || k === undefined || k === false) continue;
    e.append(typeof k === 'string' || typeof k === 'number' ? document.createTextNode(String(k)) : k);
  }
  return e;
}

// --- Patching ---------------------------------------------------------------------------------
// A redraw builds the new view, then patches the page to it: what did not change stays the same
// node, so a selection, a scroll position and focus survive the stream's updates.

const HANDLERS = ['onclick', 'ondblclick', 'onkeydown', 'oninput', 'onchange', 'onsubmit'];

function sameKind(a, b) {
  return a.nodeType === b.nodeType && (a.nodeType !== 1 || (a.namespaceURI === b.namespaceURI && a.tagName === b.tagName));
}

function patchNode(from, to) {
  if (from.nodeType !== 1) {
    if (from.data !== to.data) from.data = to.data;
    return;
  }
  for (const a of [...from.attributes]) if (!to.hasAttribute(a.name)) from.removeAttribute(a.name);
  for (const a of to.attributes) if (from.getAttribute(a.name) !== a.value) from.setAttribute(a.name, a.value);
  for (const k of HANDLERS) if (from[k] !== to[k]) from[k] = to[k];
  patchChildren(from, to);
}

// Make `from`'s children those of `to`, keeping every node that can stay.
function patchChildren(from, to) {
  const was = [...from.childNodes];
  const now = [...to.childNodes];
  now.forEach((node, i) => {
    const old = was[i];
    if (!old) from.append(node);
    else if (sameKind(old, node)) patchNode(old, node);
    else from.replaceChild(node, old);
  });
  for (const old of was.slice(now.length)) old.remove();
}

// Fill `el` the way `build(el)` would fill an empty one, by patching.
function patchInto(el, build) {
  const next = el.cloneNode(false);
  build(next);
  patchChildren(el, next);
}

// True while a person is selecting: a press not yet let go, or text selected on the page.
function selecting() {
  const sel = window.getSelection();
  return pressed || (sel && !sel.isCollapsed && sel.toString().trim() !== '');
}

let pressed = false;
let renderLater = false;
document.addEventListener('pointerdown', () => { pressed = true; });
document.addEventListener('pointerup', () => {
  pressed = false;
  // An update that came in during the drag is drawn now; the patch keeps the new selection.
  if (renderLater) {
    renderLater = false;
    render();
  }
});

// A click that ends a text selection is a selection, not a click on the row.
function clicked(fn) {
  return (ev) => {
    const sel = window.getSelection();
    if (sel && !sel.isCollapsed && sel.toString().trim() !== '') return;
    fn(ev);
  };
}

function icon(paths) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  for (const [k, v] of Object.entries({ viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', 'stroke-width': 2, 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'aria-hidden': 'true' })) {
    svg.setAttribute(k, v);
  }
  for (const d of paths) {
    const p = document.createElementNS(SVG_NS, 'path');
    p.setAttribute('d', d);
    svg.append(p);
  }
  return svg;
}

async function api(path, options = {}) {
  const res = await fetch(path, {
    ...options,
    headers: { 'x-fleetos-token': TOKEN, 'content-type': 'application/json' },
  });
  const body = await res.json().catch(() => ({}));
  if (!res.ok) {
    if (res.status === 401) throw new Error('This page has no valid token: open the URL that fleetos console --web printed.');
    throw new Error(body.error || `${res.status} ${res.statusText}`);
  }
  return body;
}

const post = (path, body) => api(path, { method: 'POST', body: JSON.stringify(body) });

function toast(text, bad = false) {
  if (!text) return;
  const t = h('div', { class: `toast${bad ? ' bad' : ''}` }, text);
  $('toasts').append(t);
  setTimeout(() => t.remove(), bad ? 7000 : 3500);
}

// `42s`, `5m07s`, `1h04m`, as the terminal console writes ages.
function age(ms) {
  const s = Math.max(0, Math.floor(ms / 1000));
  const pad = (n) => String(n).padStart(2, '0');
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m${pad(s % 60)}s`;
  return `${Math.floor(s / 3600)}h${pad(Math.floor((s % 3600) / 60))}m`;
}

// "in 16h", "3d ago".
function relative(iso) {
  const d = new Date(iso).getTime() - Date.now();
  const s = Math.abs(d) / 1000;
  const amount = s < 3600 ? `${Math.round(s / 60)}m` : s < 172800 ? `${Math.round(s / 3600)}h` : `${Math.round(s / 86400)}d`;
  return d < 0 ? `${amount} ago` : `in ${amount}`;
}

// A time as "Tue 8 Dec 14:49" in `zone` ("+07:00", the daemon's zone that a schedule names),
// not the browser's; without one, in the offset it was written with.
function when(iso, zone) {
  if (!iso) return '';
  const m = (zone || iso).match(/([+-])(\d\d):(\d\d)$/);
  const offset = m ? (m[1] === '-' ? -1 : 1) * (Number(m[2]) * 60 + Number(m[3])) : 0;
  const t = new Date(new Date(iso).getTime() + offset * 60000);
  const days = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
  const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const pad = (n) => String(n).padStart(2, '0');
  return `${days[t.getUTCDay()]} ${t.getUTCDate()} ${months[t.getUTCMonth()]} ${pad(t.getUTCHours())}:${pad(t.getUTCMinutes())}`;
}

// A standing as a pill: the words without the terminal's mark, colored by what it means.
const TONE = {
  working: 'current live', checking: 'info', done: 'current',
  needsyou: 'waiting', proposed: 'waiting',
  stalled: 'bad', failed: 'bad',
  scheduleon: 'current',
};
function pill(cls, label) {
  return h('span', { class: `pill ${TONE[cls] || 'past'}` }, label.replace(/^\S+\s/, ''));
}

// --- Reading ---------------------------------------------------------------------------------

let reading = false;
let readAgain = false;

// Read the fleet; changes that come in while a read runs are read once more after it.
async function readFleet() {
  if (reading) {
    readAgain = true;
    return;
  }
  reading = true;
  try {
    S.fleet = await api('/api/fleet');
    S.fetchedAt = Date.now();
    for (const [hostName, why] of S.fleet.unreachable) toast(`${hostName} unreachable: ${why}`, true);
  } catch (e) {
    S.fleet = null;
    toast(e.message, true);
  }
  reading = false;
  render();
  if (readAgain) {
    readAgain = false;
    readFleet();
  }
}

async function readTab() {
  try {
    if (S.tab === 'hosts') S.hosts = await api('/api/hosts');
    if (S.tab === 'stats') S.stats = await api('/api/stats');
  } catch (e) {
    toast(e.message, true);
  }
  render();
}

function follow() {
  const source = new EventSource(`/api/stream?t=${TOKEN}`);
  source.onopen = () => {
    S.live = true;
    renderRailFoot();
  };
  source.onerror = () => {
    S.live = false;
    renderRailFoot();
  };
  source.onmessage = (m) => {
    const got = JSON.parse(m.data);
    // An open work view follows its task as it goes.
    for (const task of got.tasks || []) if (WORK[task] && S.openWork === task) loadWork(task, true);
    // An open script follows its run: its events carry the run id as their task.
    for (const task of got.tasks || []) if (S.open?.[0] === 'scripts' && S.open[1] === task) loadScript(task, true);
    if (got.events.length) {
      S.events.push(...got.events);
      S.events.splice(0, Math.max(0, S.events.length - EVENTS_KEPT));
    }
    readFleet();
  };
}

// --- Acting ----------------------------------------------------------------------------------

async function call(method, params, done) {
  try {
    await post('/api/call', { method, params });
    toast(done);
  } catch (e) {
    toast(e.message, true);
  }
  readFleet();
}

function btn(label, onclick, cls = '', ico = null) {
  return h('button', { class: `btn ${cls}`, type: 'button', onclick }, ico ? icon(ico) : null, label);
}

// A button that acts on the second press: the first one asks.
function armedBtn(id, label, act) {
  const armed = S.armed === id;
  return h('button', {
    class: `btn ${armed ? 'armed' : 'danger'}`,
    type: 'button',
    onclick: () => {
      if (armed) {
        S.armed = null;
        act();
      } else {
        S.armed = id;
        render();
      }
    },
  }, armed ? `${label}: press again` : label);
}

// --- Forms -----------------------------------------------------------------------------------

let openForm = null;

// Field names as a person reads them, where the short name is not a word.
const LABELS = { cwd: 'Directory', cron: 'Custom cron', at: 'At', does: 'Does', run: 'Command', on_fail: 'When it fails' };

// A model or effort left to the tier: not sent, so the tier decides.
const TIERS_OWN = "tier's";

async function showForm(kind, args = {}, keep = null) {
  let form;
  try {
    form = await api(`/api/form?${new URLSearchParams({ kind, ...args })}`);
  } catch (e) {
    toast(e.message, true);
    return;
  }
  openForm = { kind, args };
  $('form-title').textContent = form.title;
  $('form-error').textContent = '';
  const fieldEl = (f) => {
    const id = `field-${f.label}`;
    let input;
    if (f.free) {
      // An id can be typed; the kind's list is offered as the browser narrows it.
      const list = `${id}-list`;
      input = h('span', {},
        h('input', { id, name: f.label, type: 'text', list, autocomplete: 'off', spellcheck: 'false', placeholder: f.tiers || TIERS_OWN }),
        h('datalist', { id: list }, f.choices.filter((c) => c !== TIERS_OWN).map((c) => h('option', { value: c }))));
      input.firstChild.value = f.value === TIERS_OWN ? '' : f.value;
    } else if (f.choices.length) {
      input = h('select', { id, name: f.label }, f.choices.map((c) => h('option', { value: c, selected: c === f.value }, c === TIERS_OWN && f.tiers ? f.tiers : c)));
      // A new worker's kind decides which models and efforts the form offers.
      if (kind === 'spawn' && f.label === 'kind') {
        input.onchange = () => showForm('spawn', { agent: input.value }, formValues());
      }
    } else if (['prompt', 'why', 'text', 'note'].includes(f.label)) {
      input = h('textarea', { id, name: f.label });
      input.value = f.value;
    } else {
      input = h('input', { id, name: f.label, type: 'text', autocomplete: 'off', spellcheck: 'false' });
      input.value = f.value;
    }
    // A dropdown needs no hint; the terminal's says which keys change it.
    return h('div', { class: 'field' },
      h('label', { for: id }, LABELS[f.label] || f.label[0].toUpperCase() + f.label.slice(1), f.required ? h('span', { class: 'req' }, ' *') : null),
      input,
      f.choices.length && !f.free ? null : h('div', { class: 'help' }, f.free ? 'type an id, or pick one from the list' : f.hint));
  };
  // Choices that follow each other share a line.
  const out = [];
  for (let i = 0; i < form.fields.length; i += 1) {
    const f = form.fields[i];
    const next = form.fields[i + 1];
    if (f.choices.length && next && next.choices.length) {
      out.push(h('div', { class: 'field-pair' }, fieldEl(f), fieldEl(next)));
      i += 1;
    } else {
      out.push(fieldEl(f));
    }
  }
  $('form-inputs').replaceChildren(...out);
  // Shown again for another kind: what was already filled in stays, but the model and effort,
  // which belong to the kind before.
  if (keep) {
    for (const input of $('form-inputs').querySelectorAll('[name]')) {
      if (!['kind', 'model', 'effort'].includes(input.name) && input.name in keep) input.value = keep[input.name];
    }
  }
  $('form-error').textContent = form.error || '';
  if (!$('form').open) $('form').showModal();
  if (keep) $('field-kind')?.focus();
  else $('form-inputs').querySelector('input, textarea')?.focus();
}

function formValues() {
  const values = {};
  for (const input of $('form-inputs').querySelectorAll('[name]')) values[input.name] = input.value;
  return values;
}

async function sendForm(event) {
  event.preventDefault();
  const values = formValues();
  $('form-send').disabled = true;
  try {
    const r = await post('/api/form', { kind: openForm.kind, ...openForm.args, values });
    $('form').close();
    toast(r.message);
    readFleet();
  } catch (e) {
    $('form-error').textContent = e.message;
  }
  $('form-send').disabled = false;
}

// --- Terminal --------------------------------------------------------------------------------

let terminal = null;

function openTerminal(worker) {
  $('terminal-panel').hidden = false;
  $('terminal-title').textContent = `${worker} · Detach leaves it running`;
  const term = new window.Terminal({
    cursorBlink: true,
    fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace',
    fontSize: 13,
    theme: { background: '#0a0d13', foreground: '#e6eaf2' },
  });
  const fit = new window.FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open($('terminal'));
  fit.fit();
  const query = new URLSearchParams({ t: TOKEN, worker, rows: term.rows, cols: term.cols });
  const ws = new WebSocket(`ws://${location.host}/api/attach?${query}`);
  ws.binaryType = 'arraybuffer';
  const encoder = new TextEncoder();
  const send = (kind, bytes) => {
    if (ws.readyState !== WebSocket.OPEN) return;
    const msg = new Uint8Array(bytes.length + 1);
    msg[0] = kind;
    msg.set(bytes, 1);
    ws.send(msg);
  };
  ws.onmessage = (m) => {
    if (typeof m.data === 'string') {
      const got = JSON.parse(m.data);
      closeTerminal(got.error ? `attach ${worker}: ${got.error}` : `${worker} ended`, Boolean(got.error));
      return;
    }
    const data = new Uint8Array(m.data);
    if (data[0] === 0) {
      term.write(data.subarray(1));
    } else if (data[0] === 1 && data.length === 5) {
      // Another viewer set the screen's size: show it at that size, not garbled.
      const rows = (data[1] << 8) | data[2];
      const cols = (data[3] << 8) | data[4];
      if (rows !== term.rows || cols !== term.cols) term.resize(cols, rows);
    }
  };
  ws.onclose = () => {
    if (terminal && terminal.ws === ws) closeTerminal(`Detached from ${worker}; it keeps running.`);
  };
  term.onData((d) => send(0, encoder.encode(d)));
  term.onBinary((d) => send(0, Uint8Array.from(d, (c) => c.charCodeAt(0))));
  const resized = () => {
    fit.fit();
    send(1, new Uint8Array([term.rows >> 8, term.rows & 255, term.cols >> 8, term.cols & 255]));
  };
  window.addEventListener('resize', resized);
  terminal = { term, ws, resized, worker };
  term.focus();
}

function closeTerminal(text, bad = false) {
  if (!terminal) return;
  const { term, ws, resized } = terminal;
  terminal = null;
  window.removeEventListener('resize', resized);
  ws.close();
  term.dispose();
  $('terminal').replaceChildren();
  $('terminal-panel').hidden = true;
  toast(text, bad);
  readFleet();
}

// --- Rendering -------------------------------------------------------------------------------

function counts() {
  const f = S.fleet;
  const workers = f ? f.rows.filter((r) => !r.root && !r.peer) : [];
  const n = (cls) => workers.filter((w) => w.class === cls).length;
  const tokens = f ? (f.header.match(/([\d.]+[kM]?) tokens/) || [])[1] : null;
  return {
    workers: workers.length,
    working: n('working'),
    needsYou: n('needsyou'),
    stalled: n('stalled'),
    proposed: f ? f.schedules.filter((s) => s.state === 'proposed').length : 0,
    schedules: f ? f.schedules.length : 0,
    approvals: f ? f.approvals.length : 0,
    scripts: f ? (f.scripts || []).filter((r) => r.state === 'running').length : 0,
    tokens: tokens || '0',
  };
}

function render() {
  if (pressed) {
    renderLater = true;
    return;
  }
  const c = counts();
  const badge = { schedules: c.proposed, approvals: c.approvals };
  const count = { workers: c.workers, schedules: c.schedules, scripts: c.scripts };
  patchInto($('nav'), (nav) => nav.append(...TABS.map((t) => h('button', {
    class: 'space', type: 'button', 'aria-current': String(S.tab === t.key), onclick: () => pick(t.key),
  }, icon(t.icon), h('span', { class: 'space-name' }, t.title),
  badge[t.key] ? h('span', { class: 'space-badge' }, badge[t.key])
    : count[t.key] !== undefined ? h('span', { class: 'space-count' }, count[t.key]) : null))));
  $('mobile-nav').replaceChildren(...TABS.map((t) => h('option', { value: t.key, selected: S.tab === t.key }, t.title)));
  const tab = TABS.find((t) => t.key === S.tab);
  $('title').textContent = tab.title;
  const waiting = c.approvals + c.proposed;
  document.title = waiting ? `(${waiting}) FleetOS` : 'FleetOS';
  $('host').textContent = S.fleet ? S.fleet.header.split(' · ')[1] : '';
  const stat = (value, label, cls, go) => h(go ? 'button' : 'div', { class: `stat${cls ? ` ${cls}` : ''}`, type: go ? 'button' : undefined, onclick: go }, h('div', { class: 'stat-value' }, value), h('div', { class: 'stat-label' }, label));
  patchInto($('stats'), (stats) => stats.append(
    stat(c.workers, 'workers'),
    stat(c.working, 'working'),
    stat(c.approvals, 'waiting on you', c.approvals ? 'attention' : '', c.approvals ? () => pick('approvals') : null),
    stat(c.stalled, 'stalled', c.stalled ? 'alarm' : ''),
    stat(c.tokens, 'tokens today'),
  ));
  renderRailFoot();
  const body = $('body');
  const atEnd = !body.dataset.scrolled;
  patchInto(body, (next) => {
    if (!S.fleet && ['workers', 'schedules', 'approvals', 'scripts'].includes(S.tab)) {
      next.append(empty('No answer from fleetosd', 'Start it with fleetos daemon, or open the URL fleetos console --web printed.'));
    } else {
      ({ workers: renderWorkers, schedules: renderSchedules, approvals: renderApprovals, events: renderEvents, hosts: renderHosts, stats: renderStats, scripts: renderScripts })[S.tab](next);
    }
  });
  // Events follow the newest lines unless scrolled back to read.
  if (S.tab === 'events' && atEnd) body.scrollTop = body.scrollHeight;
  renderDrawer();
}

function renderRailFoot() {
  $('status-dot').className = `status-dot ${S.live ? 'ok' : 'bad'}`;
  $('status-text').textContent = S.live ? 'live' : 'reconnecting';
}

function empty(title, text, action) {
  return h('div', { class: 'empty' }, h('h2', {}, title), h('p', {}, text), action || null);
}

function renderWorkers(body) {
  const f = S.fleet;
  body.append(h('div', { class: 'toolbar' },
    btn('New worker', () => showForm('spawn'), 'primary', ICONS.plus),
    h('span', { class: 'toolbar-note' }, 'Click a worker for its details. Terminal workers open in the browser.')));
  const rows = f.rows;
  if (!rows.some((r) => !r.root)) {
    body.append(empty('No workers yet', 'A worker is a coding agent FleetOS runs for you.'));
    return;
  }
  const lapsed = Date.now() - S.fetchedAt;
  let list = null;
  for (const r of rows) {
    if (r.root) {
      list = h('div', { class: 'list' });
      body.append(h('div', { class: 'group' },
        h('div', { class: 'group-title' }, r.root, r.model ? h('span', { class: 'kind-tag' }, r.model) : null),
        list));
      continue;
    }
    const depth = Math.max(0, Math.round([...r.prefix].length / 3) - 1);
    list.append(h('div', {
      class: 'row clickable', role: 'button', tabindex: '0', 'aria-current': String(S.open?.[0] === 'workers' && S.open[1] === r.name),
      onclick: clicked(() => openItem('workers', r.name)),
      onkeydown: (ev) => ev.key === 'Enter' && openItem('workers', r.name),
      ondblclick: () => r.terminal && !r.peer && !r.name.includes('@') && openTerminal(r.name),
    },
    depth ? h('span', { class: 'indent' }, `${'  '.repeat(depth - 1)}└`) : null,
    h('div', { class: 'row-main' },
      h('div', { class: 'row-top' },
        h('span', { class: 'row-name' }, r.name),
        h('span', { class: 'chip' }, r.what),
        r.terminal ? h('span', { class: 'term-mark' }, '▣ terminal') : null),
      r.title ? h('div', { class: 'row-title' }, r.title) : null,
      r.note ? h('div', { class: 'meta' }, h('span', { class: 'note' }, r.note)) : null),
    h('div', { class: 'row-side' },
      pill(r.class, r.standing),
      r.since === null ? null : h('span', { class: 'age', 'data-since': r.since }, age(r.since + lapsed)))));
  }
}

const SCHEDULE_STATE = { proposed: ['proposed', '⏸ proposed'], on: ['scheduleon', '⏱ on'], off: ['scheduleoff', '○ off'] };

function renderSchedules(body) {
  const f = S.fleet;
  body.append(h('div', { class: 'toolbar' },
    btn('New schedule', () => showForm('schedule'), 'primary', ICONS.plus),
    h('span', { class: 'toolbar-note' }, 'Each schedule says what it runs, how, when and why.')));
  if (!f.schedules.length) {
    body.append(empty('No schedules', 'A schedule starts a new worker on a timetable, with a reason you can read.'));
    return;
  }
  body.append(h('div', { class: 'list' }, f.schedules.map((s) => {
    const [cls, label] = SCHEDULE_STATE[s.state] || ['', s.state];
    const next = s.when.next && s.when.next[0];
    return h('div', {
      class: 'row clickable', role: 'button', tabindex: '0', 'aria-current': String(S.open?.[0] === 'schedules' && S.open[1] === s.name),
      onclick: clicked(() => openItem('schedules', s.name)),
      onkeydown: (ev) => ev.key === 'Enter' && openItem('schedules', s.name),
    },
    h('div', { class: 'row-main' },
      h('div', { class: 'row-top' },
        h('span', { class: 'row-name' }, s.name),
        h('span', { class: 'chip' }, `${s.what.kind} ${(s.what.model || s.what.tier || '').replace(/^.*\//, '').replace(/^claude-/, '')}`)),
      h('div', { class: 'row-title' }, s.when.words),
      h('div', { class: 'meta' }, h('span', { class: 'note' }, s.state === 'proposed' ? `Proposed by ${s.by}: ${s.why}` : s.why))),
    h('div', { class: 'row-side' },
      pill(cls, label),
      next ? h('span', { class: 'age' }, `next ${relative(next)}`) : null));
  })));
}

// --- Scripts (DESIGN.md 16.34) ----------------------------------------------------------------

const SCRIPT_STATE = { running: ['working', '● running'], done: ['done', '✓ done'], failed: ['failed', '✕ failed'], cancelled: ['scheduleoff', '○ cancelled'], interrupted: ['failed', '✕ interrupted'] };
const SCRIPTS = {};
const READING_SCRIPT = new Map();

function renderScripts(body) {
  const runs = S.fleet.scripts || [];
  body.append(h('div', { class: 'toolbar' },
    h('span', { class: 'toolbar-note' }, 'A script is a plan an agent sent as one program: it calls fleetos and returns only what it needs.')));
  if (!runs.length) {
    body.append(empty('No scripts yet', 'An agent runs one with fleetos_run; you, with fleetos run-script <file>.'));
    return;
  }
  body.append(h('div', { class: 'list' }, runs.map((r) => {
    const [cls, label] = SCRIPT_STATE[r.state] || ['', r.state];
    return h('div', {
      class: 'row clickable', role: 'button', tabindex: '0', 'aria-current': String(S.open?.[0] === 'scripts' && S.open[1] === r.run),
      onclick: clicked(() => { openItem('scripts', r.run); loadScript(r.run); }),
      onkeydown: (ev) => { if (ev.key === 'Enter') { openItem('scripts', r.run); loadScript(r.run); } },
    },
    h('div', { class: 'row-main' },
      h('div', { class: 'row-top' }, h('span', { class: 'row-name' }, r.caller), h('span', { class: 'chip' }, `${r.calls} calls`)),
      h('div', { class: 'row-title' }, h('code', {}, r.code_head || '')),
      h('div', { class: 'meta' }, h('span', { class: 'note' }, r.error || ''))),
    h('div', { class: 'row-side' }, pill(cls, label), h('span', { class: 'age' }, relative(r.created_at))));
  })));
}

// Read a run with its code and steps; `again` reads it anew. Reads of one run never overlap.
async function loadScript(run, again) {
  if (SCRIPTS[run] && !again) return;
  if (READING_SCRIPT.has(run)) {
    READING_SCRIPT.set(run, true);
    return;
  }
  READING_SCRIPT.set(run, false);
  if (!SCRIPTS[run]) SCRIPTS[run] = { loading: true };
  try {
    SCRIPTS[run] = await api(`/api/script?${new URLSearchParams({ id: run })}`);
  } catch (e) {
    if (!SCRIPTS[run] || SCRIPTS[run].loading) SCRIPTS[run] = { unread: e.message };
  }
  const more = READING_SCRIPT.get(run);
  READING_SCRIPT.delete(run);
  if (S.open?.[0] === 'scripts' && S.open[1] === run) renderDrawer();
  if (more) loadScript(run, true);
}

function scriptDrawer(r) {
  const [cls, label] = SCRIPT_STATE[r.state] || ['', r.state];
  const d = SCRIPTS[r.run] || { loading: true };
  const body = [h('div', { class: 'drawer-title' }, `Script by ${r.caller}`),
    h('div', { class: 'drawer-sub' }, h('span', { class: 'chip' }, `${r.calls} calls · ${r.cpu_ms} ms CPU`))];
  if (d.unread) body.push(h('p', { class: 'section-text' }, `Could not read it: ${d.unread}`));
  if (d.loading) body.push(h('p', { class: 'section-text dim' }, 'Reading...'));
  if (d.code !== undefined) {
    body.push(section('Code', h('pre', { class: 'run-text' }, d.code)));
    body.push(section('Steps', d.steps && d.steps.length
      ? h('div', { class: 'feed run-feed' }, d.steps.map((s) => feedLine([
        [`  ${s.kind.padEnd(5)} `, s.kind === 'end' ? (d.state === 'done' ? 'green' : 'red') : 'dim'], [s.text, '']])))
      : h('p', { class: 'section-text dim' }, 'Nothing yet.')));
    if (d.error) body.push(section('Error', h('pre', { class: 'run-text' }, d.error)));
    if (d.result !== undefined && d.result !== null) body.push(section('Returned', h('pre', { class: 'run-text' }, JSON.stringify(d.result, null, 2))));
  }
  if (r.state === 'running') {
    body.push(section('Actions', h('div', { class: 'actions' },
      armedBtn(`cancel:${r.run}`, 'Cancel', () => call('cancel', { task: r.run }, 'Cancelled the script; its workers keep running.')))));
  }
  body.push(h('div', { class: 'work-ref' }, h('code', {}, `fleetos scripts ${r.run}`)));
  return { status: pill(cls, label), body };
}

function renderApprovals(body) {
  const f = S.fleet;
  if (!f.approvals.length) {
    body.append(empty('Nothing waits on you', 'When a worker asks to run something its permissions do not allow, it shows here.'));
    return;
  }
  for (const a of f.approvals) {
    let full = a.full || a.detail || '';
    try {
      full = JSON.stringify(JSON.parse(full), null, 2);
    } catch {
      // Not JSON: shown as it is.
    }
    const what = `${a.worker} ${a.tool}`;
    body.append(h('div', { class: 'card' },
      h('div', { class: 'card-top' },
        h('span', { class: 'card-title' }, a.worker),
        h('span', { class: 'pill waiting' }, a.tool)),
      h('div', { class: 'quote' }, h('span', { class: 'quote-label' }, 'Wants to'), a.summary),
      h('div', { class: 'quote code' }, full),
      h('div', { class: 'actions' },
        btn('Allow', () => call('approve', { request_id: a.request_id, allow: true }, `Allowed ${what}.`), 'primary'),
        btn('Allow for this task', () => call('approve', { request_id: a.request_id, allow: true, for_task: true }, `Allowed ${what} for the rest of this task.`)),
        btn('Deny', () => call('approve', { request_id: a.request_id, allow: false }, `Denied ${what}.`)),
        btn('Deny with note', () => showForm('deny', { request: a.request_id, what })))));
  }
}

// One event line as the server drew it: pieces of text, each with a class or a color.
function feedLine(pieces) {
  return h('div', {}, pieces.map(([text, color]) => {
    if (!color.startsWith('#')) return h('span', { class: color }, text);
    const span = h('span', {}, text);
    span.style.color = color;
    return span;
  }));
}

function renderEvents(body) {
  if (!S.events.length) {
    body.append(empty('No events yet', 'Tasks given, tool calls, replies and approvals show here as they happen.'));
    return;
  }
  body.append(h('div', { class: 'feed' }, S.events.map(feedLine)));
}

function renderHosts(body) {
  const x = S.hosts;
  body.append(h('div', { class: 'toolbar' }, btn('Reload', readTab),
    x ? h('span', { class: 'toolbar-note' }, `This machine: ${x.fingerprint.slice(0, 16)}…`) : null));
  if (!x) return;
  if (!x.hosts.length) {
    body.append(empty('No paired hosts', 'fleetos pair <label> <fingerprint> --addr ip:port pairs another machine.'));
    return;
  }
  body.append(h('div', { class: 'list' }, x.hosts.map((o) => h('div', { class: 'row' },
    h('div', { class: 'row-main' },
      h('div', { class: 'row-top' }, h('span', { class: 'row-name' }, o.label), h('span', { class: 'chip' }, o.addr || 'dials in')),
      h('div', { class: 'meta' }, h('span', { class: 'note' }, o.control ? 'May control workers here' : 'May not control workers here'), h('span', {}, `fingerprint ${o.fingerprint.slice(0, 16)}…`))),
    h('div', { class: 'row-side' }, h('span', { class: `pill ${o.connected ? 'current' : 'past'}` }, o.connected ? 'connected' : 'offline'))))));
}

function renderStats(body) {
  body.append(h('div', { class: 'toolbar' }, btn('Reload', readTab), h('span', { class: 'toolbar-note' }, 'The last 24 hours, as fleetos stats reports them.')));
  if (S.stats) body.append(h('pre', { class: 'page-body' }, S.stats.text));
}

// --- Drawer ----------------------------------------------------------------------------------

function openItem(tab, key) {
  S.open = [tab, key];
  S.armed = null;
  render();
}

function closeDrawer() {
  S.open = null;
  S.armed = null;
  render();
}

function section(title, ...kids) {
  return h('div', { class: 'section' }, h('h3', {}, title), ...kids);
}

function fields(pairs) {
  return h('dl', { class: 'fields' }, pairs.filter(([, v]) => v !== null && v !== undefined && v !== '').flatMap(([k, v]) => [h('dt', {}, k), h('dd', {}, v)]));
}

function renderDrawer() {
  if (pressed) {
    renderLater = true;
    return;
  }
  const drawer = $('drawer');
  const f = S.fleet;
  const [tab, key] = S.open || [];
  const item = !f || tab !== S.tab ? null
    : tab === 'workers' ? f.rows.find((r) => !r.root && r.name === key)
      : tab === 'schedules' ? f.schedules.find((s) => s.name === key)
        : tab === 'scripts' ? (f.scripts || []).find((r) => r.run === key) : null;
  if (!item) {
    drawer.hidden = true;
    return;
  }
  const content = tab === 'workers' ? workerDrawer(item) : tab === 'scripts' ? scriptDrawer(item) : scheduleDrawer(item);
  // Another item starts at its top; the same one keeps where it was read to.
  const shown = `${tab}:${key}`;
  const again = drawer.dataset.shown === shown;
  drawer.dataset.shown = shown;
  patchInto(drawer, (next) => next.append(
    h('div', { class: 'drawer-head' }, content.status, h('span', { class: 'spacer' }),
      h('button', { class: 'icon-btn', type: 'button', title: 'Close (Esc)', onclick: closeDrawer }, icon(ICONS.close))),
    h('div', { class: 'drawer-body' }, content.body)));
  if (!again) drawer.querySelector('.drawer-body').scrollTop = 0;
  drawer.hidden = false;
}

function workerDrawer(w) {
  const lapsed = Date.now() - S.fetchedAt;
  if (w.peer) {
    return {
      status: pill(w.class, w.standing),
      body: [
        h('div', { class: 'drawer-title' }, w.name),
        h('div', { class: 'drawer-sub' }, h('span', { class: 'chip' }, w.what),
          w.since === null ? null : h('span', { class: 'age', 'data-since': w.since }, age(w.since + lapsed))),
        h('div', { class: 'notice' }, h('b', {}, 'Not a worker'),
          h('span', {}, 'An agent session FleetOS did not start. It supervises no worker, so there is nothing to act on here; an agent reaches it with fleetos_ask.')),
        section('Where', h('p', { class: 'section-text' }, w.note.replace(/ · not a worker.*$/, ''))),
      ],
    };
  }
  const body = [
    h('div', { class: 'drawer-title' }, w.name),
    h('div', { class: 'drawer-sub' }, h('span', { class: 'chip' }, w.what),
      w.terminal ? h('span', { class: 'term-mark' }, '▣ terminal') : null,
      w.since === null ? null : h('span', { class: 'age', 'data-since': w.since }, age(w.since + lapsed))),
  ];
  if (w.approval) {
    body.push(h('div', { class: 'notice' }, h('b', {}, 'Waits on you'), h('span', {}, w.note)),
      h('div', { class: 'actions' },
        btn('Allow', () => call('approve', { request_id: w.approval, allow: true }, `Allowed: ${w.note}`), 'primary'),
        btn('Allow for this task', () => call('approve', { request_id: w.approval, allow: true, for_task: true }, `Allowed for the rest of this task: ${w.note}`)),
        btn('Deny', () => call('approve', { request_id: w.approval, allow: false }, `Denied: ${w.note}`)),
        btn('Deny with note', () => showForm('deny', { request: w.approval, what: w.note }))));
  }
  if (w.work_task) {
    if (S.openWork !== w.work_task) {
      S.openWork = w.work_task;
      loadWork(w.work_task);
    }
    body.push(workView(w.work_task));
  } else {
    body.push(section('Work', h('p', { class: 'section-text dim' }, 'No task yet: Give task starts one.')));
  }
  const actions = [];
  if (w.terminal && !w.name.includes('@')) actions.push(btn('Attach', () => openTerminal(w.name), 'primary', ICONS.terminal));
  actions.push(btn('Give task', () => showForm('dispatch', { worker: w.name })));
  if (w.task) {
    actions.push(btn('Steer', () => showForm('steer', { worker: w.name, task: w.task })));
    actions.push(btn('Cancel task', () => call('cancel', { task: w.task }, `Cancelling "${w.title}".`)));
  }
  actions.push(armedBtn(`kill:${w.name}`, 'Kill', () => call('kill', { worker: w.name }, `Killed ${w.name}.`)));
  body.push(section('Actions', h('div', { class: 'actions' }, actions)));
  return { status: pill(w.class, w.standing), body };
}

// A run's numbers in a line: the check, how long, tool calls, tokens.
function runMeta(r) {
  const out = [];
  if (r.check && r.check.passed === true) out.push('check passed');
  if (r.check && r.check.passed === false) out.push(`check failed (exit ${r.check.code})`);
  if (typeof r.took_s === 'number') out.push(r.took_s < 60 ? `took ${r.took_s}s` : `took ${Math.floor(r.took_s / 60)}m${String(r.took_s % 60).padStart(2, '0')}s`);
  if (r.blocked && r.blocked.length) out.push(`${r.blocked.length} request${r.blocked.length === 1 ? '' : 's'} denied`);
  if (typeof r.tools === 'number') out.push(`${r.tools} tool call${r.tools === 1 ? '' : 's'}`);
  if (r.tokens) out.push(`${r.tokens.toLocaleString()} tokens`);
  return out.join(' · ');
}

// One run of a schedule: when and how it ended, the start of its result, and, opened, the
// whole report, the check's output and everything its worker did.
function runItem(r, s, tone) {
  const open = r.task && S.openWork === r.task;
  const first = (r.result || r.output || '').split('\n').find((l) => l.trim()) || '';
  const waiting = r.outcome === 'running' && r.task_state === 'awaiting_approval';
  const outcome = waiting ? 'waiting on you' : r.outcome;
  const item = h('div', {
    class: `chain-item ${tone[r.outcome] || ''}${r.task ? ' clickable' : ''}`,
    title: r.task ? (open ? 'Click to close' : 'Click for the whole report and what it did') : '',
    onclick: clicked((ev) => {
      if (!r.task || ev.target.closest('.run-detail')) return;
      S.openWork = open ? null : r.task;
      renderDrawer();
      if (!open) loadWork(r.task);
    }),
  },
  h('div', { class: 'chain-top' }, h('span', {}, when(r.due_at, s.when.zone)), h('span', { class: 'age' }, outcome)),
  first ? h('div', { class: 'run-result' }, first) : null,
  r.output && (!r.task || open) ? h('pre', { class: 'run-text' }, r.output.trim()) : null,
  r.worker || r.note || r.task ? h('div', { class: 'chain-note' }, [r.worker, r.note, runMeta(r)].filter(Boolean).join(' · ')) : null);
  if (open) item.append(workView(r.task));
  return item;
}

const WORK = {};

// Read a task's work; `again` reads it anew, as its events come in. Reads of one task never
// overlap: events that come in during a read make one more read after it.
const READING_WORK = new Map();
async function loadWork(task, again) {
  if (WORK[task] && !again) return;
  if (READING_WORK.has(task)) {
    READING_WORK.set(task, true);
    return;
  }
  READING_WORK.set(task, false);
  if (!WORK[task]) WORK[task] = { loading: true };
  try {
    WORK[task] = await api(`/api/task?${new URLSearchParams({ id: task })}`);
  } catch (e) {
    if (!WORK[task] || WORK[task].loading) WORK[task] = { error: e.message };
  }
  const more = READING_WORK.get(task);
  READING_WORK.delete(task);
  if (S.openWork === task) renderDrawer();
  if (more) loadWork(task, true);
}

// A task's work (DESIGN.md 16.31): what it was asked, is doing, produced, and its steps.
function workView(task) {
  const d = WORK[task];
  const box = h('div', { class: 'run-detail' });
  if (!d || d.loading) {
    box.append(h('p', { class: 'section-text dim' }, 'Reading…'));
    return box;
  }
  if (d.error) {
    box.append(h('p', { class: 'section-text bad' }, d.error));
    return box;
  }
  box.append(h('div', { class: 'work-head' }, d.headline));
  if (d.prompt) box.append(h('div', { class: 'run-label' }, 'Task'), h('pre', { class: 'run-text' }, d.prompt));
  if (d.doing) box.append(h('div', { class: 'run-label' }, 'Doing'), h('p', { class: 'section-text waiting' }, d.doing));
  if (d.result) box.append(h('div', { class: 'run-label' }, 'Result'), h('pre', { class: 'run-text' }, d.result));
  if (d.check && !d.check.passed) {
    box.append(h('div', { class: 'run-label' }, 'Check failed'), h('pre', { class: 'run-text' }, (d.check.output || '').trim() || 'No output.'));
  }
  if (d.files.length) box.append(h('div', { class: 'run-label' }, 'Files'), h('p', { class: 'section-text' }, d.files.map((f) => h('code', {}, f)).flatMap((c, i) => (i ? [', ', c] : [c]))));
  box.append(h('div', { class: 'run-label' }, 'Steps'),
    d.steps.length
      ? h('div', { class: 'feed run-feed' }, d.steps.map((s) => feedLine([
        [s.at, 'dim'], [`  ${s.verb.padEnd(12)} `, s.color], [s.text, s.color === 'dim' ? 'dim' : ''],
        [s.note ? `  (${s.note})` : '', 'dim']])))
      : h('p', { class: 'section-text dim' }, 'Nothing yet.'),
    h('div', { class: 'work-ref' }, h('code', {}, `fleetos result ${task}`)));
  return box;
}

function scheduleDrawer(s) {
  const [cls, label] = SCHEDULE_STATE[s.state] || ['', s.state];
  const op = (name, done) => call('schedule', { op: name, name: s.name }, done);
  const body = [h('div', { class: 'drawer-title' }, s.name)];
  if (s.state === 'proposed') {
    body.push(h('div', { class: 'notice' }, h('b', {}, `Proposed by ${s.by}`), h('span', {}, 'It runs only once you approve it.')),
      h('div', { class: 'actions' },
        btn('Approve', () => op('approve', `Approved ${s.name}: it runs on its timetable.`), 'primary'),
        btn('Reject', () => op('remove', `Rejected ${s.name}.`), 'danger')));
  }
  body.push(
    section('Why', h('p', { class: 'section-text' }, s.why)),
    s.what.script
      ? section('What', fields([
        ['Script', h('pre', { class: 'run-text' }, s.what.script)],
        ['Directory', h('code', {}, s.what.cwd)],
      ]))
      : s.what.run
      ? section('What', fields([
        ['Command', h('code', {}, s.what.run)],
        ['Directory', h('code', {}, s.what.cwd)],
        ['When it fails', s.what.on_fail
          ? `${s.what.kind} · ${s.what.model || s.what.tier || 'default model'} gets: ${s.what.on_fail}`
          : 'you are told'],
      ]))
      : section('What', fields([
        ['Agent', `${s.what.kind} · ${s.what.model || s.what.tier || 'default model'}`],
        ['Directory', h('code', {}, s.what.cwd)],
        ['Prompt', s.what.prompt],
      ])),
    section('How', fields([
      ['Each run', s.how.spawns],
      ['Permissions', s.what.run && !s.what.on_fail ? null : s.how.permissions],
      ['Check', s.what.run || s.what.script ? null : s.how.check ? h('code', {}, s.how.check) : 'none'],
      ['Approvals', 'never waits: a request its permissions do not allow is denied, and you are told'],
    ])),
    section('When', fields([
      ['Timetable', s.when.words],
      ['Cron', h('code', {}, s.when.cron)],
      ['Zone', `UTC${s.when.zone}`],
      ['Next', s.when.next && s.when.next.length ? s.when.next.map((t) => when(t, s.when.zone)).join(' · ') : s.state === 'on' ? 'never due again' : `not while ${s.state}`],
    ])),
    section('Who', fields([
      ['Added by', `${s.by}, ${when(s.created_at, s.when.zone)}`],
      ['Approved', s.approved_at ? when(s.approved_at, s.when.zone) : null],
    ])),
  );
  const runs = s.runs || [];
  const tone = { done: 'ok', running: 'ok', failed: 'bad', error: 'bad', lost: 'bad', killed: 'bad', missed: 'waiting', skipped: 'waiting' };
  body.push(section('Runs', runs.length
    ? h('div', { class: 'chain' }, runs.map((r) => runItem(r, s, tone)))
    : h('p', { class: 'section-text dim' }, 'None yet.')));
  if (s.state !== 'proposed') {
    body.push(section('Actions', h('div', { class: 'actions' },
      s.state === 'on' ? btn('Turn off', () => op('off', `${s.name} is off.`)) : btn('Turn on', () => op('on', `${s.name} is on.`)),
      btn('Run now', () => op('run', `Started a run of ${s.name}.`)),
      armedBtn(`remove:${s.name}`, 'Remove', () => op('remove', `Removed ${s.name}; its runs stay in the history.`)))));
  }
  return { status: pill(cls, label), body };
}

function pick(tab) {
  S.tab = tab;
  S.armed = null;
  render();
  readTab();
}

// --- Start -----------------------------------------------------------------------------------

$('brand-mark').src = document.querySelector('link[rel=icon]').href;
$('theme').append(icon(ICONS.theme));
const savedTheme = localStorage.getItem('fleetos-theme');
if (savedTheme) document.documentElement.dataset.theme = savedTheme;
$('theme').addEventListener('click', () => {
  const dark = getComputedStyle(document.documentElement).colorScheme === 'dark';
  document.documentElement.dataset.theme = dark ? 'light' : 'dark';
  localStorage.setItem('fleetos-theme', document.documentElement.dataset.theme);
});
$('mobile-nav').addEventListener('change', (e) => pick(e.target.value));
$('form-fields').addEventListener('submit', sendForm);
$('form-cancel').addEventListener('click', () => $('form').close());
$('terminal-close').addEventListener('click', () => terminal && closeTerminal(`Detached from ${terminal.worker}; it keeps running.`));
// On the Events tab, a reader who scrolled up keeps their place while new lines come in.
$('body').addEventListener('scroll', (e) => {
  const b = e.target;
  if (b.scrollTop + b.clientHeight >= b.scrollHeight - 8) delete b.dataset.scrolled;
  else b.dataset.scrolled = '1';
});
document.addEventListener('keydown', (e) => {
  if (terminal || $('form').open || e.metaKey || e.ctrlKey || e.altKey) return;
  if (['INPUT', 'TEXTAREA', 'SELECT'].includes(e.target.tagName)) return;
  if (e.key === 'Escape' && S.open) closeDrawer();
  const n = Number(e.key);
  if (n >= 1 && n <= TABS.length) pick(TABS[n - 1].key);
});
// Ages move on with the clock, without asking fleetosd anything; only their text changes.
setInterval(() => {
  const lapsed = Date.now() - S.fetchedAt;
  for (const el of document.querySelectorAll('[data-since]')) {
    const text = age(Number(el.dataset.since) + lapsed);
    if (el.textContent !== text) el.textContent = text;
  }
}, 1000);

render();
api('/api/events').then((r) => {
  S.events = r.events;
}).catch(() => {}).finally(() => {
  readFleet();
  follow();
});
