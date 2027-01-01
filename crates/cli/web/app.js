// The FleetOS console in a browser (specs/web-console.md): a list of the work, and beside it the
// page of what is chosen in it. Every text from fleetosd goes in as text, never as markup, and
// an update changes only what changed. Loaded last: it has the state and starts the page.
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

// --- Talking to the server -------------------------------------------------------------------

// The token arrives in the URL's fragment; it is kept for this tab only and taken out of the
// address bar. A new URL pasted into this tab changes only the fragment, so read it again then.
function takeToken() {
  const m = location.hash.match(/t=([0-9a-f]{64})/);
  if (m) {
    sessionStorage.setItem('fleetos-token', m[1]);
    history.replaceState(history.state, '', location.pathname);
  }
  return sessionStorage.getItem('fleetos-token') || '';
}
let TOKEN = takeToken();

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
    return got ?? true;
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

let board = null, ahead = 0, trouble = '', live = false;
// The view that is shown and what is chosen in it: of `place`, set by `arrive`.
let view = 'work', chosen = null;
const now = () => Date.now() + ahead;
const by = (id) => board?.agents.find((a) => a.id === id);
// A held session has another id once its agent registered with FleetOS, and again when that ends.
// What is open stays with the session: its holder's name for it is kept here by every id it had.
const heldAs = new Map();
/** The id of today of what was `id`. */
const nowOf = (id) => (!id || by(id) ? id : board?.agents.find((a) => a.held && a.held === (id.startsWith('held:') ? id : heldAs.get(id)))?.id ?? id);
// 'claude.site@laptop' is claude.site, on laptop: said once, not in every name.
const at = (id) => { const i = id.lastIndexOf('@'), host = id.slice(i + 1); return i > 0 && board?.computers.some((c) => c.id === host) ? [id.slice(0, i), host] : [id, '']; };
/** What the person calls the computer `id`; '' is the one this page is of. */
const pc = (id) => { const c = board?.computers.find((x) => x.id === (id || board.host)); return c?.name || (c?.state === 'here' && board.me ? 'This server' : c?.id || id); };
/** An agent, a session or an automation in words (R-024). */
function short(id) {
  // A session by the title its agent gave it (R-029).
  const s = by(id);
  if (s?.program) return s.title || `${cap(s.who)} in ${s.project}`;
  if (id.startsWith('held:')) return 'A session that ended';
  if (s?.session) return s.title || (s.project ? `Session in ${s.project}` : 'Session');
  const [own] = at(id), kind = kindOf(own), rest = kind ? own.slice(kind.length + 1) : own;
  const made = rest.match(/^(.+)\.w(\d+)$/), session = rest.match(/^(.+)\.(\d+)$/);
  if (made) return `${made[1]} worker ${made[2]}`;
  if (session) return session[2] === '1' ? session[1] : `${session[1]} ${session[2]}`;
  return cap(rest.replace(/[-_]+/g, ' ').trim());
}
const on = (host) => (host ? ` on ${pc(host)}` : '');
const full = (id) => `${short(id)}${on(at(id)[1])}`;
const time = (ms) => {
  const s = Math.max(0, ms / 1000);
  if (s < 60) return `${s | 0}s`;
  if (s < 3600) return `${(s / 60) | 0}m`;
  if (s < 172800) return `${(s / 3600) | 0}h ${((s % 3600) / 60) | 0}m`;
  return `${(s / 86400) | 0} days`;
};
const pad = (n) => String(n).padStart(2, '0');
// Times are in the zone of this browser; an automation's are in its computer's, given as `zone`.
const local = (ms, zone = board?.zone || 0) => new Date(ms + zone * 60000);
const hm = (ms, zone) => `${pad(local(ms, zone).getUTCHours())}:${pad(local(ms, zone).getUTCMinutes())}`;
const dayNo = (ms, zone = board?.zone || 0) => Math.floor((ms + zone * 60000) / 864e5);
const DAYS = DAY_WORDS;
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
function day(ms, zone) {
  const d = dayNo(ms, zone) - dayNo(now(), zone), t = local(ms, zone);
  if (d === 0) return 'today';
  if (d === 1) return 'tomorrow';
  if (d === -1) return 'yesterday';
  return Math.abs(d) < 7 ? DAYS[t.getUTCDay()] : `${t.getUTCDate()} ${MONTHS[t.getUTCMonth()]}`;
}
const cap = (s) => (s ? s[0].toUpperCase() + s.slice(1) : s);
const cls = (state) => ({ starting: 'working', stuck: 'fail', asks: 'checking' }[state] || state);
const selected = () => String(getSelection()).trim() !== '';
function pressable(open) {
  return { role: 'button', tabindex: '0', onclick: () => { if (!selected()) open(); },
    onkeydown: (e) => { if ((e.key === 'Enter' || e.key === ' ') && e.target === e.currentTarget) { e.preventDefault(); open(); } } };
}

let reading = false, again = false;
// Read the board; changes that come in while a read runs are read once more after it.
async function read() {
  if (reading) { again = true; return; }
  reading = true;
  try {
    const got = await api('/api/board');
    ahead = got.now - Date.now();
    const first = !board;
    board = got;
    for (const a of board.agents) if (a.held) heldAs.set(a.id, a.held);
    chosen = nowOf(chosen);
    if (chosen !== place.id) { place = { ...place, id: chosen }; history.replaceState(history.state, '', addressOf(place)); }
    trouble = '';
    learnAll();
    if (first) { arrive(place, { inside: document.body.classList.contains('inside') }); takeSeat(); }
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
      // What changed while it was not connected is not told.
      here.clear();
      talksHeard();
      pagesHeard();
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
    // Says so in the list too when FleetOS is gone, not only the stream.
    read();
    await new Promise((r) => setTimeout(r, wait));
  }
}
function heard(got) {
  if (typeof got.agents === 'string') here.delete(got.agents);
  talksHeard(got.talks || []);
  for (const w of windows.values()) {
    if (w.task && (got.tasks || []).includes(w.task)) w.load();
    w.heard?.(got);
  }
  if (got.pages) pagesHeard();
  shipHeard(got);
  read();
}

// --- Top -------------------------------------------------------------------------------------

const VIEWS = [['work', 'Work'], ['pages', 'Pages'], ['week', 'Automations'], ['hosts', 'Computers']];
const status = h('span', { class: 'status', role: 'status' });
const tabsTop = h('div', { class: 'ds-tabs views', role: 'radiogroup', 'aria-label': 'View' },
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
const wholes = { search: btn('Search', () => show('search')), history: btn('History', () => show('history')) };
// What is used now and then.
const more = h('div', { class: 'pop more-menu', id: 'more-menu', popover: 'auto', onclick: (e) => { if (e.target.closest('button') && e.target !== theme) more.hidePopover(); } },
  btn('Usage', () => openUsage()), btn('Alerts', () => openAlerts()), theme, account);
const moreBtn = btn('More', () => {});
moreBtn.setAttribute('popovertarget', 'more-menu');
more.addEventListener('toggle', (e) => { moreBtn.setAttribute('aria-pressed', String(e.newState === 'open')); });
more.addEventListener('beforetoggle', () => { const r = moreBtn.getBoundingClientRect(); more.style.top = `${r.bottom + 6}px`; more.style.right = `${Math.max(8, innerWidth - r.right)}px`; });
$('top').append(h('h1', {}, h('img', { src: '/logo/fleetos.svg', alt: '' }), 'FleetOS'), tabsTop, status, h('nav', { 'aria-label': 'More' }, wholes.search, wholes.history, moreBtn, more));

function drawTop() {
  set(status, trouble && board ? 'Not connected' : !live && board ? 'Connecting again' : '');
  account.hidden = !board?.me;
  const n = needing().length, here_ = board && place.id ? placeName(place) : VIEWS.find(([k]) => k === view)?.[1] || cap(view);
  document.title = `${n ? `${n} need${n > 1 ? '' : 's'} you. ` : ''}${here_}, FleetOS`;
  for (const b of tabsTop.children) b.setAttribute('aria-checked', String(b.dataset.view === view));
  for (const [k, b] of Object.entries(wholes)) b.setAttribute('aria-pressed', String(k === view));
}

// --- What needs you --------------------------------------------------------------------------

// One its lead can answer is held back for a minute: the lead mostly does, within seconds.
const LEAD_FIRST = 60000;
const needing = () => (board?.needs || []).filter((n) => n.type !== 'approval' || n.mine || now() - n.asked > LEAD_FIRST);
const NEED = {
  approval: ['Wants to run', 'wait'], proposed: ['New automation', 'wait'], failing: ['Failed', 'fail'],
  failed: ['Failed', 'fail'], review: ['To review', 'ready'], connect: ['Not connected', 'wait'], says: ['Asks you', 'wait'],
  plan_ready: ['Plan to look at', 'wait'], plan_failed: ['No plan', 'fail'], plan_stuck: ['Step failed', 'fail'], plan_done: ['Plan done', 'ready'],
};
const placeOf = (n) => (n.plan ? `plan:${n.plan}` : n.schedule ? `auto:${n.schedule}` : n.agent);

/** The question of `n` with its buttons, at the top of the page of what asks it. */
function fillNeed(item, n) {
  const said = [];
  let acts = [];
  if (n.type === 'approval') {
    const answer = (allow, more = {}) => (e) => act(e.currentTarget, () => call('approve', { request_id: n.request, allow, ...more }), allow ? `${short(n.agent)} may go on` : `${short(n.agent)} was told no`);
    said.push(n.question ? h('p', { class: 'asks' }, n.full) : h('code', {}, n.text), ...(n.change ? diffLines(n.change) : []));
    if (n.words) said.push(h('p', {}, `These are ${agentName(kindOf(n.agent))}'s own words. It did not send the command or file itself, so FleetOS cannot check them.`));
    if (!n.mine) said.push(h('p', {}, `${short(n.lead)}, its lead, can answer this too.`));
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
      !n.question && !n.unnamed && btn(`Allow every ${['execute', 'Bash'].includes(n.tool) ? 'command' : `${n.tool} call`} in this task`, answer(true, { for_task: true }), 'ds-btn-ghost')];
  } else if (n.type === 'failing') {
    said.push(h('p', {}, `${n.count > 1 ? `The last ${n.count} runs failed` : 'The last run failed'}: ${n.text}`));
    if (/\/login|not logged in/i.test(n.text)) said.push(h('p', {}, 'Log in to that agent in a terminal first, then run it again.'));
    acts = [btn('Run it again', (e) => act(e.currentTarget, () => call('schedule', { op: 'run', name: n.schedule }), `${short(n.schedule)} is running`), 'ds-btn-primary'),
      btn('Dismiss', (e) => act(e.currentTarget, () => call('handle', { schedule: n.schedule }), 'Dismissed'))];
  } else if (n.type === 'says') {
    // Answered where it asks: in its terminal, by a key.
    said.push(h('p', { class: 'asks' }, n.text || 'It waits for you.'));
    acts = [btn('Answer in its terminal', () => [...windows.values()].find((w) => w.el.contains(item.el))?.show('Terminal'), 'ds-btn-primary')];
  } else {
    const failed = n.type === 'failed';
    const done = async () => { for (const task of n.tasks) await call('handle', { task }); };
    said.push(h('p', {}, failed ? `It could not do it: ${n.text}` : 'It is finished. Look at what it reported and changed, then accept it or tell it what to do differently.'));
    acts = [btn(failed ? 'Dismiss' : 'Accept', (e) => act(e.currentTarget, done, 'Moved to History'), 'ds-btn-primary')];
  }
  const title = n.type === 'says' ? 'It asks you' : n.type === 'approval' ? (n.question ? 'It asks you' : n.words ? 'It asks to do this' : { edit: 'It wants to change this file', read: 'It wants to read this' }[n.kind] || 'It wants to run this') : n.type === 'review' ? 'Waits for you to look' : 'This needs you';
  item.el.dataset.tone = NEED[n.type][1];
  item.el.replaceChildren(h('h3', {}, title), ...said, h('div', { class: 'acts' }, acts.filter(Boolean)));
}
/** A box for what the open page is asked about; `find` gives it, or nothing. */
function needBox(find) {
  const item = { el: h('section', { class: 'need' }) };
  item.el.hidden = true;
  item.draw = () => {
    const n = find(), sig = n ? JSON.stringify(n) : '';
    if (item.sig === sig || (item.writing && n)) return;
    item.sig = sig;
    item.writing = false;
    item.el.hidden = !n;
    if (n) fillNeed(item, n);
  };
  return item;
}

// --- Drawing and moving about -----------------------------------------------------------------

function draw() {
  document.body.dataset.view = view;
  document.body.classList.toggle('as-graph', view === 'work' && look === 'graph');
  drawTop();
  if (view === 'week') drawWeek();
  else if (view === 'hosts') drawComputers();
  else if (view === 'pages') drawPages();
  else if (view === 'work') drawList();
  if (board && !chosen) {
    // Beside a list there is always a page. On a phone the list is a page itself, and a graph needs the room.
    const first = phone() ? null : view === 'work' ? (look === 'list' ? firstPlace() : null) : view === 'hosts' ? firstComputer() : view === 'pages' ? firstPage() : null;
    if (first) { go({ view, id: first }, { auto: true }); return; }
  } else if (board && !known(chosen)) {
    toast(view === 'hosts' ? 'That computer is not in the list any more.' : 'That is done, or it was removed.');
    go({ view }, { auto: true });
    return;
  }
  if (view === 'work' && look === 'graph') drawGraph();
  if (board) compose.follow();
  for (const w of [...windows.values()]) w.draw?.();
}
/** Whether what is chosen still is. An agent's page stays when it is closed: it says so itself. */
const known = (id) => (view === 'hosts' ? id === 'add' || board.computers.some((c) => c.id === id) : id.startsWith('plan:') ? Boolean(planOf(id.slice(5)))
  : id.startsWith('auto:') || view === 'week' ? board.automations.some((a) => a.name === id.replace(/^auto:/, '')) : true);

/** Open the page of `id` beside the list: an agent, 'plan:', 'auto:', 'ended:' or 'new'. */
const select = (id) => go({ view: 'work', id });
const show = (to) => go({ view: to });
/** Open a place in the conversation of a worker: what a search found, a past run or a finished task. */
async function openAt({ worker, task, seq, host }) {
  const from = onPage;
  try {
    if (!worker && task) { const got = await api(`/api/task?${new URLSearchParams({ id: host && !task.includes('@') ? `${task}@${host}` : task })}`); worker = got.worker; host ||= at(task)[1]; }
  } catch (e) { toast(e.message, true); return; }
  onPage = from;
  go({ view: 'work', id: host && !worker.endsWith(`@${host}`) ? `${worker}@${host}` : worker, tab: 'conversation' }, { at: { task, seq } });
}
/** Show a place: what `go` and the browser's Back and Forward end in. `inside`: on a phone its page, not the list. */
function arrive(to, { at: where = {}, inside = false } = {}) {
  // The alert of work whose agent is gone names its task (`place_of` in alerts.rs).
  if (to.view === 'work' && to.id?.startsWith('task:')) { go({ view: 'work' }, { auto: true }); openAt({ task: to.id.slice(5) }); return; }
  place = to;
  view = to.view;
  chosen = nowOf(to.id);
  document.body.classList.toggle('inside', inside || WHOLE.includes(view));
  closeSheets();
  fillPane(where || {});
  draw();
}
function fillPane(where = {}) {
  emptyPane();
  if (chosen === 'new' && view === 'work') { $('pane').append(compose.el); if (!phone()) compose.focus(); return; }
  if (!board) return;
  if (WHOLE.includes(view)) { inPane(view === 'history' ? openHistory : openSearch); return; }
  if (!chosen || !known(chosen)) return;
  if (view === 'week') { openAuto(chosen, where.change); return; }
  const [kind, id] = chosen.split(/:(.*)/s);
  inPane(() => {
    if (view === 'hosts') { if (chosen === 'add') openAddComputer(); else openComputer(chosen, place.tab); } else if (view === 'pages') openPage(chosen);
    else if (kind === 'plan') openPlan(id);
    else if (kind === 'auto') openAuto(id);
    else if (kind === 'ended') openEnded(chosen);
    else openAgent(chosen, { ...where, tab: place.tab });
  });
}

// --- Pages, search and alerts, each in its own file -------------------------------------------

/** The pages agents made, in the place of the list of work. */
function drawPages() {
  sideWork.hidden = sideHosts.hidden = true;
  sidePages.hidden = false;
  if (!sidePages.firstChild) pagesView(sidePages, goPage, () => { pagesRead = true; if (view === 'pages' && !chosen) draw(); });
  pagesChosen(chosen);
  if (!pagesRead || chosen || phone() || firstPage()) noPages.remove();
  else if (!noPages.isConnected) $('pane').append(noPages);
}
let pagesRead = false;
const noPages = h('div', { class: 'page sheetpage' }, h('h2', {}, 'Your agents can show you things as a web page'),
  h('p', { class: 'prose' }, 'A report, a chart, a mockup or a plan: ask any agent to "show it to me as a page". It opens here, and only you can see it until you share its link.'),
  h('div', { class: 'acts' }, btn('New work', () => select('new'), 'ds-btn-primary')));
function openPage(id) { pageView($('pane').appendChild(h('div')), id, { back, gone: () => go({ view: 'pages' }, { auto: true }) }); }
/** What is searched for is in the address, so coming back shows it again. */
function openSearch() {
  searchView(openWindow('search', 'Search', 'What your agents were asked, said and changed').body, place.id || '', (q) => { place = { ...place, id: q || null }; chosen = place.id; history.replaceState(history.state, '', addressOf(place)); });
}
function openAlerts() { const w = openWindow('alerts', 'Alerts', ''); if (w) alertsView(w.body); }

const compose = composer();
arrive(placeAt(location.hash) || place, { inside: Boolean(placeAt(location.hash)?.id) && !history.state?.auto });
// The window is made wide enough for a page beside the list, or a phone is turned.
matchMedia('(max-width: 900px)').addEventListener('change', () => draw());
follow();
// Only the clock on the rows and on held back requests: nothing is asked of the server.
setInterval(() => {
  if (!board || document.hidden) return;
  if (view === 'work') drawList();
  drawTop();
  for (const w of windows.values()) w.tick?.();
}, 1000);
