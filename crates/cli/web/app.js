// The FleetOS console in a browser (specs/web-console.md): what needs you, the agents at work,
// and one box to say something. Every text from fleetosd goes in as text, never as markup, and
// an update changes only what changed.
'use strict';

// A report as its agent wrote it: lists, code and bold drawn, still only as text.
function prose(el, text) {
  if (el.dataset.text === text) return;
  el.dataset.text = text;
  const inline = (line) => line.split(/(`[^`]+`|\*\*[^*]+\*\*)/).filter(Boolean).map((p) => (p.length > 2 && p[0] === '`' && p.at(-1) === '`' ? h('code', {}, p.slice(1, -1)) : /^\*\*[^*]+\*\*$/.test(p) ? h('b', {}, p.slice(2, -2)) : p));
  const out = [];
  let code = null;
  for (const line of text.split('\n')) {
    const item = line.match(/^(\s*)[-*]\s+(.*)$/), head = line.match(/^#{1,6}\s+(.*)$/);
    if (/^\s*```/.test(line)) { code = code ? null : h('pre'); if (code) out.push(code); }
    else if (code) code.append(`${line}\n`);
    else if (item) out.push(h('div', { class: 'item', style: `margin-left:${Math.min(item[1].length, 8) * 6}px` }, h('span', {}, inline(item[2]))));
    else if (line.trim()) out.push(h('div', { class: head ? 'head' : '' }, inline(head ? head[1] : line)));
    else out.push(h('div', { class: 'gap' }));
  }
  el.replaceChildren(...out);
}
const btn = (label, onclick, look = '') => h('button', { type: 'button', class: `ds-btn ds-btn-sm ${look}`, onclick }, label);
const phone = () => innerWidth <= 900;

// --- Talking to the server -------------------------------------------------------------------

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
addEventListener('hashchange', () => { TOKEN = takeToken(); location.reload(); });

const headers = () => ({ 'x-fleetos-ui': 'page', 'x-fleetos-token': TOKEN, 'x-fleetos-zone': String(-new Date().getTimezoneOffset()), 'content-type': 'application/json' });
async function api(path, options = {}) {
  const res = await fetch(path, { ...options, headers: headers() }).catch(() => {
    throw new Error('FleetOS does not answer. It may be restarting, or this page was turned off.');
  });
  const body = await res.json().catch(() => ({}));
  if (!res.ok) {
    // The session ended: the address itself shows the sign-in.
    if (res.status === 401 && board?.me) location.reload();
    if (res.status === 401) throw new Error('This page has no valid key. Open the address that fleetos console --web printed.');
    throw new Error(body.error || `${res.status} ${res.statusText}`);
  }
  return body;
}
const post = (path, body) => api(path, { method: 'POST', body: JSON.stringify(body) });

function toast(text, bad = false) {
  const el = $('toast');
  set(el, text);
  el.classList.toggle('bad', bad);
  el.classList.add('on');
  clearTimeout(toast.t);
  toast.t = setTimeout(() => el.classList.remove('on'), bad ? 8000 : 3200);
}

// Do something and say how it went; the button cannot be pressed twice meanwhile.
async function act(button, work, done) {
  if (button) button.disabled = true;
  try {
    const got = await work();
    toast(done || got?.message || 'Done');
    read();
    return got;
  } catch (e) {
    toast(e.message, true);
    return null;
  } finally {
    if (button) button.disabled = false;
  }
}
const call = (method, params) => post('/api/call', { method, params });

// A button that acts on the second press: the first one asks.
function sure(label, question, doIt, look = 'ds-btn-danger') {
  const b = btn(label, () => {
    if (b.dataset.sure) { doIt(b); return; }
    b.dataset.sure = '1';
    set(b, question);
    setTimeout(() => { delete b.dataset.sure; set(b, label); }, 4000);
  }, look);
  return b;
}

// --- State -----------------------------------------------------------------------------------

let board = null, ahead = 0, trouble = '', live = false, form = 'map';
const now = () => Date.now() + ahead;
const by = (id) => board?.agents.find((a) => a.id === id);
// 'claude.site@laptop' is claude.site, on laptop: said once, not in every name.
const at = (id) => { const i = id.lastIndexOf('@'), host = id.slice(i + 1); return i > 0 && board?.computers.some((c) => c.id === host) ? [id.slice(0, i), host] : [id, '']; };
const short = (id) => at(id)[0];
const on = (host) => (host ? ` on ${host}` : '');
const full = (id) => `${short(id)}${on(at(id)[1])}`;
const time = (ms) => {
  const s = Math.max(0, ms / 1000);
  if (s < 60) return `${s | 0}s`;
  if (s < 3600) return `${(s / 60) | 0}m`;
  if (s < 172800) return `${(s / 3600) | 0}h ${((s % 3600) / 60) | 0}m`;
  return `${(s / 86400) | 0} days`;
};
const pad = (n) => String(n).padStart(2, '0');
// Times are in the zone of this browser; a schedule's own zone comes with it.
const local = (ms) => new Date(ms + (board?.zone || 0) * 60000);
const hm = (ms) => `${pad(local(ms).getUTCHours())}:${pad(local(ms).getUTCMinutes())}`;
const dayNo = (ms) => Math.floor((ms + (board?.zone || 0) * 60000) / 864e5);
const DAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
function day(ms) {
  const d = dayNo(ms) - dayNo(now()), t = local(ms);
  if (d === 0) return 'today';
  if (d === 1) return 'tomorrow';
  if (d === -1) return 'yesterday';
  return Math.abs(d) < 7 ? DAYS[t.getUTCDay()] : `${t.getUTCDate()} ${MONTHS[t.getUTCMonth()]}`;
}
const cap = (s) => (s ? s[0].toUpperCase() + s.slice(1) : s);
const cls = (state) => ({ starting: 'working', stuck: 'fail', asks: 'checking' }[state] || state);

let reading = false, again = false;
// Read the board; changes that come in while a read runs are read once more after it.
async function read() {
  if (reading) { again = true; return; }
  reading = true;
  try {
    const got = await api('/api/board');
    ahead = got.now - Date.now();
    board = got;
    trouble = '';
  } catch (e) {
    trouble = e.message;
  }
  reading = false;
  draw();
  if (again) { again = false; read(); }
}

// The daemon's events, as they happen. A lost connection is opened again, a little later each time.
async function follow() {
  for (let wait = 500; ; wait = Math.min(wait * 2, 15000)) {
    try {
      const res = await fetch('/api/stream', { headers: headers() });
      // An old key stays wrong: the page says so and waits to be opened anew.
      if (res.status === 401) { read(); return; }
      if (!res.ok) throw new Error(String(res.status));
      live = true; wait = 500;
      read();
      const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
      for (let rest = ''; ;) {
        const { value, done } = await reader.read();
        if (done) break;
        rest += value;
        const parts = rest.split('\n\n');
        rest = parts.pop();
        for (const p of parts) if (p.startsWith('data:')) heard(JSON.parse(p.slice(5)));
      }
    } catch { /* said in the header while it lasts */ }
    live = false;
    // Says so in the panel too when FleetOS is gone, not only the stream.
    read();
    await new Promise((r) => setTimeout(r, wait));
  }
}
function heard(got) {
  for (const w of windows.values()) if (w.task && (got.tasks || []).includes(w.task)) w.load();
  windows.get('history')?.heard?.(got.events);
  if (form === 'timeline') readHour();
  read();
}

// --- Top -------------------------------------------------------------------------------------

const VIEWS = [['map', 'Now'], ['timeline', 'Last hour'], ['week', 'Automations'], ['hosts', 'Computers']];
const counts = h('span'), nextUp = h('button', { type: 'button', class: 'ds-link next-up', onclick: () => show('week') });
const forms = h('div', { class: 'ds-tabs forms', role: 'radiogroup', 'aria-label': 'View' },
  VIEWS.map(([k, t]) => h('button', { type: 'button', class: 'ds-tab', role: 'radio', 'data-view': k, onclick: () => show(k) }, t)));
const theme = btn('', () => dress(document.documentElement.classList.contains('dark') ? 'light' : 'dark', true));
function dress(to, keep) {
  document.documentElement.className = to;
  set(theme, to === 'dark' ? 'Light' : 'Dark');
  if (keep) localStorage.setItem('fleetos-theme', to);
}
dress(localStorage.getItem('fleetos-theme') || (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark'));
// Only on a page with a sign-in.
const account = btn('Account', () => openAccount());
account.hidden = true;
$('top').append(h('div', {}, h('h1', {}, h('img', { src: '/logo/fleetos.svg', alt: '' }), 'FleetOS'), h('p', {}, counts, nextUp)), forms,
  h('nav', { 'aria-label': 'More' }, btn('History', () => openHistory()), btn('Usage', () => openUsage()), theme, account));

function drawTop() {
  const n = (...s) => board?.agents.filter((a) => s.includes(a.state)).length || 0;
  const idle = n('idle');
  set(counts, trouble ? 'Not connected' : !live && board ? 'Connecting again...' : !board ? 'Reading...'
    : `${n('working', 'checking', 'starting', 'stuck', 'asks')} working${idle ? `, ${idle} idle` : ''}`);
  account.hidden = !board?.me;
  let best = null;
  for (const a of board?.automations || []) if (a.due[0] && (!best || a.due[0] < best.at)) best = { at: a.due[0], name: a.name };
  set(nextUp, best && !trouble ? `Next run ${day(best.at)} at ${hm(best.at)}` : '');
  nextUp.title = best ? best.name : '';
  for (const b of forms.children) b.setAttribute('aria-checked', String(b.dataset.view === form));
}

// --- What needs you --------------------------------------------------------------------------

// Joined computers whose work the page cannot show now, in a sentence; '' when there are none.
function away() {
  const names = board.computers.filter((c) => c.away).map((c) => c.id);
  if (!names.length) return '';
  const one = names.length === 1;
  return `${names.join(' and ')} ${one ? 'is' : 'are'} not reachable now, so ${one ? 'its' : 'their'} work is not shown.`;
}
const noAgents = () => empty(away() ? 'No agents to show' : 'No agents yet', away() || 'Say what you want done in the box below. An agent starts on it and shows up here.');

const hubTitle = h('h2'), hubSub = h('p', { class: 'sub' }), hubList = h('div');
$('hub').append(hubTitle, hubSub, hubList);
const needs = new Map();
// One its lead can answer is held back for a minute: the lead mostly does, within seconds.
const LEAD_FIRST = 60000;
function needing() {
  const order = ordered().map((a) => a.id);
  const place = (n) => { const i = order.indexOf(n.agent); return i < 0 ? 1e6 : i; };
  return (board?.needs || []).filter((n) => n.type !== 'approval' || n.mine || now() - n.asked > LEAD_FIRST)
    .sort((a, b) => place(a) - place(b));
}
function drawHub() {
  const list = needing();
  set(hubTitle, trouble ? 'No connection' : !board ? 'FleetOS' : list.length ? `${list.length} need${list.length > 1 ? '' : 's'} you` : 'Nothing needs you');
  set(hubSub, trouble || (!board ? 'Reading what your agents do.' : [list.length ? 'It waits here until you decide.' : away() ? '' : 'What needs a decision shows up here.', away()].filter(Boolean).join(' ')));
  const seen = new Set();
  let last = null;
  for (const n of list) {
    seen.add(n.id);
    let item = needs.get(n.id);
    const sig = JSON.stringify(n);
    if (!item) {
      item = { el: h('article', { class: 'need' }) };
      needs.set(n.id, item);
    }
    // One being answered in words is left alone.
    if (item.sig !== sig && !item.writing) {
      item.sig = sig;
      item.el.dataset.agent = n.agent;
      fillNeed(item, n);
    }
    const want = last ? last.nextSibling : hubList.firstChild;
    if (want !== item.el) hubList.insertBefore(item.el, want);
    last = item.el;
  }
  for (const [id, item] of needs) if (!seen.has(id)) { item.el.remove(); needs.delete(id); }
}
const NEED = {
  approval: ['Wants to run', 'wait'], proposed: ['New automation', 'wait'], failing: ['Failed', 'fail'],
  failed: ['Failed', 'fail'], review: ['To review', 'ready'],
};
function fillNeed(item, n) {
  const [word, tone] = NEED[n.type];
  const a = by(n.agent);
  const open = () => (n.schedule ? openAuto(n.schedule) : a ? openAgent(a) : openWork(n.agent, n.task));
  const said = [];
  let acts = [];
  if (n.type === 'approval') {
    const answer = (allow, more = {}) => (e) => act(e.currentTarget, () => call('approve', { request_id: n.request, allow, ...more }), allow ? `${short(n.agent)} may go on` : `${short(n.agent)} was told no`);
    said.push(n.question ? h('p', { class: 'asks' }, n.full) : h('code', {}, n.text));
    if (!n.mine) said.push(h('p', {}, `${short(n.lead)} can answer this too. It has waited ${time(now() - n.asked)}.`));
    const no = () => {
      item.writing = true;
      const why = h('textarea', { class: 'ds-input', 'aria-label': 'Why not', placeholder: 'Tell it why, or what to do instead' });
      const row = item.el.querySelector('.acts');
      row.before(why);
      row.replaceChildren(btn('Deny', (e) => { item.writing = false; act(e.currentTarget, () => call('approve', { request_id: n.request, allow: false, note: why.value.trim() || null }), `${short(n.agent)} was told no`); }, 'ds-btn-primary'),
        btn('Back', () => { item.writing = false; fillNeed(item, n); }, 'ds-btn-ghost'));
      why.focus();
    };
    acts = [btn(n.question ? 'Yes' : 'Allow', answer(true), 'ds-btn-primary'), btn(n.question ? 'No' : 'Deny', no),
      !n.question && btn(`Allow every ${n.tool} call in this task`, answer(true, { for_task: true }), 'ds-btn-ghost')];
  } else if (n.type === 'proposed') {
    const op = (o, done) => (e) => act(e.currentTarget, () => call('schedule', { op: o, name: n.schedule }), done);
    said.push(h('p', {}, `${cap(n.text)}. Proposed by ${n.by}: ${n.why}`));
    acts = [btn('Turn on', op('approve', `${short(n.schedule)} is on`), 'ds-btn-primary'), btn('No', op('remove', `${short(n.schedule)} was refused`)), btn('Look at it', open, 'ds-btn-ghost')];
  } else if (n.type === 'failing') {
    said.push(h('p', {}, `${n.count > 1 ? `The last ${n.count} runs failed` : `The run ${day(n.since)} at ${hm(n.since)} failed`}: ${n.text}`));
    if (/\/login|not logged in/i.test(n.text)) said.push(h('p', {}, 'Log in to that agent in a terminal first, then run it again.'));
    acts = [btn('Run it again', (e) => act(e.currentTarget, () => call('schedule', { op: 'run', name: n.schedule }), `${short(n.schedule)} is running`), 'ds-btn-primary'),
      btn('Look at it', open), btn('Dismiss', (e) => act(e.currentTarget, () => call('handle', { schedule: n.schedule }), 'Dismissed'), 'ds-btn-ghost')];
  } else {
    said.push(h('p', { class: 'goal' }, n.goal));
    if (n.text) said.push(h('p', { class: 'three' }, n.text));
    const done = async () => { for (const task of n.tasks) await call('handle', { task }); };
    const failed = n.type === 'failed';
    acts = [btn('Look at it', open, 'ds-btn-primary'), btn(failed ? 'Dismiss' : 'Accept', (e) => act(e.currentTarget, done, 'Moved to History'))];
  }
  item.el.replaceChildren(h('div', { class: 'need-head' }, h('button', { type: 'button', onclick: open }, marked(n.agent, short(n.agent))), h('span', { class: `t-${tone}` }, n.question ? 'Asks you' : word)),
    at(n.agent)[1] ? h('p', { class: 'on' }, `On ${at(n.agent)[1]}`) : '', ...said, h('div', { class: 'acts' }, acts.filter(Boolean)));
}

// --- Agents: one card each, kept and moved, never rebuilt -------------------------------------

const cards = new Map(), canvas = h('div', { class: 'canvas' });
$('world').append(canvas);
const kidsOf = (id) => board.agents.filter((a) => (a.under || null) === id);
function ordered(under = null, out = []) {
  if (!board) return out;
  for (const a of kidsOf(under)) { out.push(a); ordered(a.id, out); }
  return out;
}
const depth = (a) => (a.under && by(a.under) ? 1 + depth(by(a.under)) : 0);
const selected = () => String(getSelection()).trim() !== '';
function pressable(open) {
  return { role: 'button', tabindex: '0', onclick: () => { if (!selected()) open(); },
    onkeydown: (e) => { if ((e.key === 'Enter' || e.key === ' ') && e.target === e.currentTarget) { e.preventDefault(); open(); } } };
}
function card(a) {
  let c = cards.get(a.id);
  if (!c) {
    c = { name: h('span', { class: 'agent-name' }, marked(a.id, short(a.id))), state: h('span'), doing: h('p', { class: 'agent-doing' }), who: h('p', { class: 'agent-who' }) };
    c.el = h('article', { class: 'agent fresh', ...pressable(() => openAgent(by(a.id))) }, h('div', { class: 'agent-top' }, c.name, c.state), c.doing, c.who);
    canvas.append(c.el);
    cards.set(a.id, c);
    requestAnimationFrame(() => c.el.classList.remove('fresh'));
  }
  c.el.dataset.state = cls(a.state);
  c.el.style.setProperty('--depth', depth(a));
  c.el.classList.toggle('open', windows.has(`agent:${a.id}`));
  c.state.className = `agent-state t-${cls(a.state)}`;
  set(c.state, a.word);
  set(c.doing, a.doing);
  set(c.who, `${a.who}${a.project && !a.session ? `, in ${a.project}` : ''}${a.remote ? ` on ${a.host}` : ''}${a.since ? `, ${time(now() - a.since)}` : ''}`);
  return c;
}
const LEFT = 420;
function layout() {
  if (!board) return;
  const list = ordered(), ids = new Set(list.map((a) => a.id));
  for (const [id, c] of cards) if (!ids.has(id)) { c.el.remove(); cards.delete(id); }
  for (const f of VIEWS) document.body.classList.toggle(`view-${f[0]}`, form === f[0]);
  canvas.querySelectorAll('.drawn').forEach((x) => x.remove());
  list.forEach((a, i) => { const el = card(a).el; if (canvas.children[i] !== el) canvas.insertBefore(el, canvas.children[i] || null); });
  if (phone()) {
    canvas.style.height = '';
    if (form === 'week') phoneAutos();
    else if (!list.length) noAgents();
    return;
  }
  if (form === 'week') drawWeek(LEFT);
  else if (form === 'hosts') drawHosts(LEFT, list);
  else if (form === 'timeline') drawHour(LEFT);
  else drawMap(list);
  trace();
}
function empty(title, text) {
  canvas.append(h('div', { class: 'empty drawn', style: phone() ? '' : `left:${LEFT}px;top:14px` }, h('h2', {}, title), h('p', {}, text)));
}
function place(at) {
  for (const [id, p] of at) cards.get(id).el.style.transform = `translate(${p.x}px,${p.y}px)`;
}
function drawMap(list) {
  if (!list.length) { canvas.style.height = ''; noAgents(); return; }
  const wide = innerWidth - LEFT - 24;
  const levels = Math.max(...list.map(depth)) + 1;
  const w = Math.max(218, Math.min(300, (wide - (levels - 1) * 64) / levels));
  const gap = Math.max(48, Math.min(150, levels > 1 ? (wide - w * levels) / (levels - 1) : 0));
  canvas.style.setProperty('--card-w', `${w}px`);
  // Agents alone, with nobody under them, fill the columns side by side after the trees.
  const at = new Map(), tall = (a) => cards.get(a.id).el.offsetHeight;
  let y = 6;
  const put = (a) => {
    const kids = kidsOf(a.id), start = y;
    kids.forEach(put);
    const own = tall(a);
    let top = start;
    if (kids.length) { const f = at.get(kids[0].id), l = at.get(kids.at(-1).id); top = Math.max(start, (f.y + l.y + l.h) / 2 - own / 2); }
    at.set(a.id, { x: LEFT + depth(a) * (w + gap), y: top, h: own });
    y = Math.max(y, top + own + 9);
  };
  const roots = kidsOf(null), trees = roots.filter((a) => kidsOf(a.id).length || !['idle', 'open'].includes(a.state));
  trees.forEach(put);
  const alone = roots.filter((a) => !trees.includes(a));
  const cols = Math.max(1, Math.min(3, Math.floor((wide + 14) / (w + 14)))), step = cols > 1 ? Math.min(w + gap, (wide - w) / (cols - 1)) : 0;
  if (alone.length && trees.length) y += 14;
  for (let i = 0; i < alone.length; i += cols) {
    const row = alone.slice(i, i + cols);
    row.forEach((a, j) => at.set(a.id, { x: LEFT + j * step, y, h: tall(a), alone: true }));
    y += Math.max(...row.map(tall)) + 9;
  }
  canvas.style.height = `${y}px`;
  drawMap.at = at;
  place(at);
}

// --- Lines: who runs whom, and what waits for you ---------------------------------------------

const NS = 'http://www.w3.org/2000/svg', paths = new Map();
function line(key, x1, y1, x2, y2, look) {
  let p = paths.get(key);
  if (!p) { p = document.createElementNS(NS, 'path'); $('lines').append(p); paths.set(key, p); }
  const mid = (x1 + x2) / 2, d = `M${x1} ${y1} C${mid} ${y1} ${mid} ${y2} ${x2} ${y2}`;
  if (p.getAttribute('d') !== d) p.setAttribute('d', d);
  if (p.getAttribute('class') !== look) p.setAttribute('class', look);
  p.seen = true;
}
function drawLines() {
  for (const p of paths.values()) p.seen = false;
  if (board && !phone()) {
    const hub = $('hub').getBoundingClientRect();
    if (form === 'hosts') hostLines(hub);
    if (form === 'map') {
      for (const a of board.agents) {
        const spot = drawMap.at?.get(a.id);
        if (!spot || spot.alone) continue;
        const b = cards.get(a.id).el.getBoundingClientRect(), y = b.top + b.height / 2;
        const look = { working: 'work', checking: 'work', wait: 'wait', fail: 'fail', ready: 'ready' }[cls(a.state)] || 'dim';
        let x1 = hub.right, y1;
        if (a.under) { const u = cards.get(a.under).el.getBoundingClientRect(); x1 = u.right; y1 = u.top + u.height / 2; }
        else {
          const need = hubList.querySelector(`[data-agent="${CSS.escape(a.id)}"]`)?.getBoundingClientRect();
          y1 = Math.max(hub.top + 22, Math.min(hub.bottom - 22, need ? need.top + 24 : y));
        }
        line(a.id, x1, y1, b.left, y, look);
        if (look === 'work') line(`${a.id}~`, x1, y1, b.left, y, 'flow');
      }
    }
  }
  for (const [k, p] of paths) if (!p.seen) { p.remove(); paths.delete(k); }
}
let until = 0, tracing = false;
function trace() {
  until = performance.now() + 650;
  if (tracing) return;
  tracing = true;
  (function step() { drawLines(); if (performance.now() < until) requestAnimationFrame(step); else tracing = false; })();
}
$('world').addEventListener('scroll', drawLines);
$('hub').addEventListener('scroll', drawLines);
addEventListener('resize', () => { layout(); aim(); });

// --- The box: new work, or a word to an agent -------------------------------------------------

const WHEN = ['Now', 'Weekdays at 09:00', 'Every day at 09:00', 'Mondays at 09:00', 'Every hour'];
const said = h('input', { 'aria-label': 'What to do', autocomplete: 'off' });
const target = dropdown({ 'aria-label': 'Who gets it' });
const folder = h('input', { class: 'pick folder', 'aria-label': 'Folder', placeholder: '/path/to/project', spellcheck: 'false', autocomplete: 'off' });
const picker = agentPicker({ computer: () => onHost(), changed: () => {} });
const agent = picker.button;
const when = dropdown({ 'aria-label': 'When' }, WHEN.map((w) => ({ value: w, text: w })));
const more = btn('More choices', () => {
  const { kind, ...picked } = picker.value();
  // "Mondays at 09:00" fills the form's Repeat and At.
  const [repeat, at] = when.value.toLowerCase().replace(/^(?!week)(\w+day)s/, '$1').split(' at ');
  showForm(when.value === 'Now' ? 'spawn' : 'schedule', cwd(), onHost(), null, kind, { ...picked, repeat, at });
}, 'ds-btn-ghost');
const send = h('button', { class: 'ds-btn ds-btn-primary', type: 'submit' }, 'Start');
$('dock').append(h('div', { class: 'say' }, said, send), h('div', { class: 'opts' }, target, folder, agent, when, more));
// New work is 'new:<computer>|<folder>', with no computer for this one and no folder for another.
const fresh = () => target.value.startsWith('new:');
const onHost = () => (fresh() ? target.value.slice(4).split('|')[0] : '');
const elsewhere = () => fresh() && target.value.endsWith('|');
const cwd = () => (elsewhere() ? folder.value.trim() : target.value.slice(target.value.indexOf('|') + 1));
// "every weekday at 8 ..." as the schedule it names, and the goal without those words.
const TIMED = /\b(?:on )?(every ?day|daily|every weekday|weekdays|every morning|every hour|hourly|(?:every )?(?:mon|tues|wednes|thurs|fri|satur|sun)days?)\b(?:\s+at\s+(\d{1,2})(?::(\d\d))?\s*(am|pm)?)?[,:]?\s*/i;
function heardWhen(text) {
  const m = text.match(TIMED);
  // "the Monday report" names no time: a single day needs "every", an s or a time.
  if (!m || (/^\w+day$/i.test(m[1]) && !/^(every)/i.test(m[1]) && !m[2])) return null;
  const word = m[1].toLowerCase(), rest = cap(text.replace(m[0], '').trim().replace(/[,\s]+$/, ''));
  if (/hour/.test(word)) return { when: 'Every hour', rest };
  let hour = m[2] ? Number(m[2]) : 9;
  if (/pm/i.test(m[4] || '') && hour < 12) hour += 12;
  if (/am/i.test(m[4] || '') && hour === 12) hour = 0;
  if (hour > 23) return null;
  const name = word.replace(/^every /, '').replace(/s$/, '');
  const days = /weekday/.test(word) ? 'Weekdays' : /every ?day|daily|morning/.test(word) ? 'Every day' : `${cap(name)}s`;
  return { when: `${days} at ${pad(hour)}:${m[3] || '00'}`, rest };
}
let picked = false;
said.addEventListener('input', () => {
  if (!fresh() || picked) return;
  const w = heardWhen(said.value)?.when;
  const was = when.classList.contains('heard');
  if (!w && !was) return;
  setWhen(w || 'Now');
  when.classList.toggle('heard', Boolean(w));
  aim();
});
function setWhen(w) {
  if (!when.choices.some((c) => c.value === w)) when.choices = [...when.choices, { value: w, text: w }];
  when.value = w;
}
when.addEventListener('change', () => { picked = true; when.classList.remove('heard'); aim(); });
// What the person chose. It stays theirs while its computer is away, asleep for example.
let wanted = localStorage.getItem('fleetos-target');
target.addEventListener('change', () => { wanted = target.value; localStorage.setItem('fleetos-target', wanted); aim(); (elsewhere() ? folder : said).focus(); });
function drawTargets() {
  if (!board) return;
  const key = JSON.stringify([board.projects, board.agents.map((a) => a.id), board.computers.map((c) => [c.id, c.joined])]);
  if (drawTargets.key === key) return;
  drawTargets.key = key;
  // Two folders of one name are told apart by the folder above.
  const twice = (p) => board.projects.filter((q) => q.name === p.name && q.host === p.host).length > 1;
  const name = (p) => (twice(p) ? p.cwd.split('/').slice(-2).join('/') : p.name);
  const places = [null, ...board.computers.filter((c) => c.joined).map((c) => c.id)];
  // An empty "another folder" that nobody chose gives way to a project.
  const now = elsewhere() && !folder.value ? '' : target.value;
  target.choices = [
    ...places.flatMap((host) => [
      { group: places.length > 1 ? `New work on ${host || board.host}` : 'New work' },
      ...board.projects.filter((p) => p.host === host).map((p) => ({ value: `new:${host || ''}|${p.cwd}`, label: name(p), text: `New work in ${name(p)}${on(host)}` })),
      { value: `new:${host || ''}|`, label: 'Another folder', text: `New work in another folder${on(host)}` },
    ]),
    ...(board.agents.length ? [{ group: 'Tell an agent' }] : []),
    ...board.agents.map((a) => ({ value: `to:${a.id}`, label: full(a.id), kind: kindOf(a.id), text: `Tell ${full(a.id)}` })),
  ];
  const first = board.projects[0];
  const there = [wanted, now].find((v) => target.choices.some((c) => c.value === v));
  if (there) target.value = there;
  else if (first) target.value = `new:${first.host || ''}|${first.cwd}`;
  aim();
}
function aim() {
  const isNew = fresh();
  said.placeholder = !isNew ? 'Tell it something' : phone() ? 'Say what you want done' : 'Say what you want done, such as: fix the login test that fails sometimes';
  set(send, isNew ? (when.value === 'Now' ? 'Start' : 'Turn on') : 'Send');
  for (const el of [agent, when, more]) el.hidden = !isNew;
  folder.hidden = !elsewhere();
  if (isNew && board) picker.follow();
}
$('dock').addEventListener('submit', async (e) => {
  e.preventDefault();
  const text = said.value.trim();
  if (!text) { said.focus(); return; }
  if (!fresh()) {
    if (await act(send, () => post('/api/tell', { agent: target.value.slice(3), text }))) said.value = '';
    return;
  }
  if (!cwd()) { toast('Say which folder first', true); folder.focus(); return; }
  const timed = when.classList.contains('heard') && heardWhen(text);
  const got = await act(send, () => post('/api/start', { goal: (timed && timed.rest) || text, cwd: cwd(), host: onHost() || null, ...picker.value(), when: when.value === 'Now' ? null : when.value }));
  if (!got) return;
  said.value = '';
  picked = false;
  setWhen('Now');
  when.classList.remove('heard');
  aim();
  if (got.schedule) show('week');
  else if (form !== 'map') show('map');
});

// --- Drawing ----------------------------------------------------------------------------------

function draw() {
  drawTop();
  drawHub();
  if (!moving) layout();
  drawTargets();
  for (const w of windows.values()) w.draw?.();
}
function show(view) {
  form = view;
  if (view === 'timeline') readHour();
  $('world').scrollTop = 0;
  draw();
}
draw();
aim();
follow();
document.fonts?.ready.then(() => layout());
// Only the clock on the cards and on held back requests: nothing is asked of the server.
setInterval(() => {
  if (!board || document.hidden) return;
  for (const a of board.agents) card(a);
  if (needing().length !== needs.size) { drawHub(); trace(); }
  for (const w of windows.values()) w.tick?.();
}, 1000);
