// The console's other views and what opens: an agent's work, an automation, a computer, history
// and usage. Loaded before app.js, which has the state and draws.
'use strict';

const DAY = 864e5, DAY_WORDS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];

// --- Pages beside the list, and sheets over them -------------------------------------------------

const windows = new Map();
let intoPane = false;
/** What `open` opens is the page beside the list, and no sheet. */
function inPane(open) { intoPane = true; try { open(); } finally { intoPane = false; } }
function emptyPane() {
  windows.get('pane')?.closed?.();
  windows.delete('pane');
  $('pane').replaceChildren();
  $('pane').scrollTop = 0;
}
const back = () => btn('Back to the list', () => { document.body.classList.remove('inside'); draw(); }, 'back');
const sheets = () => [...windows.values()].filter((w) => w.sheet);
function closeWindow(key) {
  const w = windows.get(key);
  if (!w) return;
  if (!w.sheet) { if (view === 'work') select('new', false); return; }
  w.closed?.();
  w.sheet.remove();
  windows.delete(key);
  if (w.from?.isConnected) w.from.focus({ preventScroll: true });
  draw();
}
function closeSheets() { for (const w of sheets()) closeWindow(w.key); }
/** A page or a sheet with `title` (text, or nodes; none when the body has its own). Nothing when that sheet is open. */
function openWindow(key, title, note) {
  const w = { note: h('p', { class: 'meta' }, note), body: h('div', { class: 'window-body' }) };
  const head = title && h('h2', {}, title);
  if (intoPane) {
    w.key = 'pane';
    w.el = h('div', { class: 'page' }, back(), head, head && w.note, w.body);
    $('pane').append(w.el);
  } else {
    if (windows.has(key)) { windows.get(key).el.focus(); return null; }
    w.key = key;
    w.from = document.activeElement;
    w.el = h('section', { class: 'sheet', role: 'dialog', 'aria-modal': 'true', 'aria-label': head?.textContent || 'Plan', tabindex: '-1' }, h('header', {}, h('div', {}, head, w.note), btn('Close', () => closeWindow(key))), w.body);
    w.sheet = h('div', { class: 'sheet-back', onclick: (e) => { if (e.target === w.sheet && !selected()) closeWindow(key); } }, w.el);
    $('sheets').append(w.sheet);
  }
  windows.set(w.key, w);
  if (w.sheet) w.el.focus({ preventScroll: true });
  return w;
}
addEventListener('keydown', (e) => {
  // Esc belongs to the agent while its terminal is in use, and to an open list.
  if (e.key !== 'Escape' || $('form').open || e.defaultPrevented || e.target.closest?.('.term') || document.querySelector(':popover-open')) return;
  const top = sheets().at(-1);
  if (top) closeWindow(top.key);
});
// A sheet is over the page: Tab stays in it.
addEventListener('focusin', (e) => {
  const top = sheets().at(-1);
  if (top && !top.el.contains(e.target) && !e.target.closest('.pop, dialog')) top.el.focus({ preventScroll: true });
});
function tabs(w, names) {
  const bar = h('div', { class: 'ds-tabs t', role: 'tablist' }, names.map((n) => h('button', { type: 'button', role: 'tab', class: 'ds-tab', onclick: () => w.show(n) }, n)));
  w.mark = (n) => { w.tab = n; for (const b of bar.children) b.setAttribute('aria-selected', String(b.textContent === n)); };
  w.body.before(bar);
}

// --- Automations: seven days in words, two behind and four ahead -----------------------------------

const cutOff = (a) => a.state === 'on' && a.connected === false;
const autoState = (a) => (a.state === 'proposed' ? 'Not on yet' : a.state !== 'on' ? 'Paused' : a.failing ? 'Failing' : cutOff(a) ? 'Not connected' : '');
const RUN = { ready: 'Went well', fail: 'Failed', working: 'Running now', missed: 'Did not run', wait: 'Waiting for its turn' };
/** Have GitHub tell this server about what the automation `name` waits for. */
const connectBtn = (name) => btn('Connect', (e) => act(e.currentTarget, () => post('/api/connect', { name })), 'ds-btn-primary');
const openRun = (a, r) => (r.task ? openWork(`${short(a.name)}, ${day(r.at, a.zone)} at ${hm(r.at, a.zone)}`, r.task) : openAuto(a.name));

const weekHead = h('div', { class: 'head' }, h('div', {}, h('h2', {}, 'Automations'), h('p', {}, 'Work that starts by itself, at a time or when something happens.')),
  h('button', { type: 'button', class: 'ds-btn ds-btn-primary', onclick: () => { select('new'); compose.timed(); } }, 'New automation'));
const weekBox = h('div', { class: 'scroll' });
$('week').append(h('div', { class: 'wrap' }, weekHead, weekBox));
const PAST = 2, AHEAD = 4, FEW_A_DAY = 3;
// So many coming times are sent at most: after the last of them there may be more.
const DUE_SENT = 24;

function drawWeek() {
  if (!board) return;
  const autos = board.automations, today = dayNo(now());
  const sig = JSON.stringify([autos, today, board.computers.map((c) => c.name)]);
  if (weekBox.dataset.sig === sig) return;
  // A coming run has started, or text is being copied: the entry in use is found again by its place.
  const at = [...weekBox.querySelectorAll('button')].indexOf(document.activeElement);
  weekBox.dataset.sig = sig;
  if (!autos.length) {
    weekBox.replaceChildren(h('div', { class: 'none' }, h('h3', {}, 'No automations yet'), h('p', {}, 'Say what you want done and when, such as: every weekday at 8, check the failing tests. Or: when CI fails, find out why and fix it.')));
    return;
  }
  const days = Array.from({ length: PAST + 1 + AHEAD }, (_, i) => i - PAST);
  const label = (d) => { const t = new Date((today + d) * DAY); return d === 0 ? 'Today' : d === 1 ? 'Tomorrow' : d === -1 ? 'Yesterday' : `${DAYS[t.getUTCDay()].slice(0, 3)} ${t.getUTCDate()}`; };
  const cells = [h('div', { class: 'hd' }), ...days.map((d) => h('div', { class: `hd${d ? '' : ' today'}` }, label(d)))];
  for (const a of autos) {
    const place = board.computers.length > 1 ? `on ${pc(a.host)}` : '';
    const word = autoState(a);
    cells.push(h('button', { type: 'button', class: 'nm', onclick: () => openAuto(a.name) }, h('b', {}, short(a.name)), word && h('span', { class: `state ${a.failing ? 't-fail' : word === 'Paused' ? '' : 't-wait'}` }, word),
      h('small', { class: 'two-lines' }, gist(a.text)), h('small', {}, `${whenSaid(a)}${place ? `, ${place}` : ''}`)));
    const soon = a.due.find((t) => t > now()), last = a.due.length >= DUE_SENT ? dayNo(a.due.at(-1), a.zone) - dayNo(now(), a.zone) : Infinity;
    for (const d of days) {
      const on = (t) => dayNo(t, a.zone) - dayNo(now(), a.zone) === d;
      const runs = a.runs.filter((r) => on(r.at)).sort((x, y) => x.at - y.at), due = a.due.filter(on);
      const pills = [];
      if (runs.length > FEW_A_DAY) {
        const bad = runs.filter((r) => r.state === 'fail').length;
        pills.push(pill(bad ? 'fail' : '', `${runs.length} runs`, bad ? `${bad} failed` : 'Went well', () => openAuto(a.name)));
      } else pills.push(...runs.map((r) => pill(r.state, hm(r.at, a.zone), RUN[r.state], () => openRun(a, r))));
      if (d > last) pills.push(pill('next', whenSaid(a), 'Goes on', () => openAuto(a.name)));
      else if (due.length > FEW_A_DAY) pills.push(pill('next', `${due.length}${d === last ? ' or more' : ''}`, 'Coming', () => openAuto(a.name)));
      else pills.push(...due.map((t) => pill('next', hm(t, a.zone), 'Coming', () => openAuto(a.name, true))));
      if (d === 0 && a.on && a.state === 'on') pills.push(h('p', { class: `listens${cutOff(a) ? ' t-wait' : ''}` }, cutOff(a) ? 'GitHub does not tell it yet' : 'Waits for it to happen'));
      // On a phone: the last day with runs, today, and the next one.
      const near = d === 0 || (d < 0 && a.runs[0] && on(a.runs[0].at)) || (d > 0 && soon && on(soon));
      cells.push(h('div', { class: `c${d ? '' : ' today'}${pills.length && near ? '' : ' far'}`, 'data-day': label(d) }, pills));
    }
  }
  weekBox.replaceChildren(h('div', { class: 'week' }, cells));
  if (at >= 0) weekBox.querySelectorAll('button')[at]?.focus({ preventScroll: true });
}
/** When `a` runs, as a person says it; the field for the time takes these words back. */
const whenSaid = (a) => cap(a.words.replace(/^at (\d\d:\d\d) on (.+)$/i, (_, t, on) => `${{ 'Mon-Fri': 'Weekdays' }[on] || DAY_NAMES[on] || `On ${on}`} at ${t}`).replace(/^every hour at :00$/, 'every hour'));
const DAY_NAMES = Object.fromEntries(DAY_WORDS.map((d) => [d.slice(0, 3), `${d}s`]));
const pill = (state, when, word, onclick) => h('button', { type: 'button', class: `pill ${state}`, onclick }, h('b', {}, when), h('em', { class: `t-${state}` }, word));

// An automation runs in the time of its own computer, which may not be this browser's.
const apart = (a) => (board.zone || 0) - a.zone;
const utc = (m) => `UTC${m < 0 ? '-' : '+'}${(Math.abs(m) / 60) | 0}${m % 60 ? `:${pad(Math.abs(m) % 60)}` : ''}`;

// --- Computers --------------------------------------------------------------------------------------

const hostSub = (c) => (c.state === 'offline' ? (c.seen ? `Last seen ${day(c.seen)} at ${hm(c.seen)}` : 'Offline') : c.note || (c.state === 'here' ? 'This computer' : 'Connected'));
function drawComputers() {
  sideWork.hidden = true;
  sideHosts.hidden = false;
  if (!board) return;
  if (!board.computers.some((c) => c.id === computer)) { computer = board.host; fillPane(); }
  else if (!windows.has('pane')) fillPane();
  const seen = new Set();
  sync(sideHosts, [heading('Your computers'), ...board.computers.map((c) => {
    const mine = board.agents.filter((a) => a.host === c.id && !a.plan && !a.session), work = mine.filter((a) => ['starting', 'working', 'checking', 'stuck', 'asks', 'wait'].includes(a.state)).length;
    return item(`pc:${c.id}`, { kind: 'pc', title: pc(c.id), word: c.state === 'offline' ? 'Offline' : c.away ? 'Not reachable' : 'Connected', tone: c.state === 'offline' || c.away ? '' : 'over',
      sub: c.away || c.state === 'offline' ? hostSub(c) : mine.length ? `${count(mine.length, 'agent')}, ${work ? `${work} at work` : 'none at work'}` : 'No agents open', chosen: computer === c.id, open: () => { computer = c.id; document.body.classList.add('inside'); fillPane(); draw(); } });
  }), { key: 'add-pc', make: () => ({ el: h('p', { class: 'list-note' }, 'To add one, run this on it:', h('code', {}, `fleetos login ${board.me ? location.origin : '<your server>'}`)) }) }], seen);
}

// What a check found missing (`fleetos agent check`), as a person says it.
const LACKS = { starts: 'does not start', works: 'could not do a task', asks: 'does not ask before it runs a command', stops: 'cannot be stopped', resumes: 'forgets what was said when it is started again', tools: 'does not take the FleetOS tools' };
/** The agents of the computer `host`: which can work, which can be turned on, and what is wrong. */
function agentsThere(host) {
  const box = h('div', { class: 'can-work' }), lines = new Map();
  function line(a) {
    const said = h('small', { role: 'status' }), act = h('span'), el = h('div', {}, mark(a.id, host), h('b', {}, a.name), said, act);
    const c = { el, sig: JSON.stringify(a) };
    const say = (text, tone = '') => { set(said, text); said.className = tone; };
    const turn = (on) => async (b) => {
      b.disabled = true;
      try { await call('settings', { op: 'agent', id: a.id, on, ...(host ? { host } : {}) }); toast(on ? `${a.name} can be chosen now` : `${a.name} is off`); } catch (e) { say(cap(e.message), 't-fail'); b.disabled = false; }
    };
    const lacks = Object.keys(LACKS).filter((k) => a.checked?.[k] === false).map((k) => LACKS[k]);
    // It is there, so it can be tried; that uses no model.
    const look = async () => {
      say('Looking');
      try {
        if (a.on) await api(`/api/models?${new URLSearchParams({ kind: a.id, host })}`);
        else await call('settings', { op: 'try_agent', id: a.id, ...(host ? { host } : {}) });
        if (a.on && lacks.length) say(`Ready, but it ${lacks.join(', and ')}`, 't-wait'); else say(a.on ? 'Ready' : 'Installed, not used yet', a.on ? 't-ready' : '');
      } catch (e) { say(whyNot(e.message, a.name), 't-wait'); }
    };
    if (!a.found) say(`Not installed: no ${a.run} on that computer`);
    else if (!a.works) say('Only opens in a terminal: its file names no way to give it work');
    else look();
    if (!a.on) act.append(btn('Turn on', (e) => turn(true)(e.currentTarget)));
    else if (a.plain) act.append(sure('Turn off', 'Press again', turn(false), 'ds-btn-ghost'));
    return c;
  }
  const problem = (p) => ({ el: h('div', { class: 'wrong' }, h('i', { class: 'mark letter', 'data-letter': '!', 'aria-hidden': 'true' }), h('b', {}, agentName(p.id)), h('small', { class: 't-fail' }, `This file cannot be used. ${cap(p.why)}`, h('code', {}, p.file))), sig: JSON.stringify(p) });
  return {
    el: box,
    /** The computer told its agents: only a line that changed is made again. */
    draw() {
      const got = here.get(host);
      if (!got) return;
      const own = got.agents || DAILY.map((id) => ({ id, name: agentName(id), found: true, on: true, works: true }));
      // One that comes with FleetOS and is not installed is nothing to know about.
      const all = [...own.filter((a) => (a.found && (a.on_page !== false || !a.built_in)) || (a.on && !a.built_in)).map((a) => [a.id, a, line]), ...(got.problems || []).map((p) => [`!${p.id}`, p, problem])];
      for (const id of lines.keys()) if (!all.some(([k]) => k === id)) lines.delete(id);
      for (const [id, x, make] of all) if (lines.get(id)?.sig !== JSON.stringify(x)) lines.set(id, make(x));
      const els = all.map(([id]) => lines.get(id).el);
      if (els.length !== box.children.length || els.some((el, i) => box.children[i] !== el)) box.replaceChildren(...els);
    },
  };
}

const MAY = [['ask', 'Ask me first', 'Anything that is not plainly safe waits for you'], ['worktree', 'Work inside their folder', 'Anything else is refused'], ['auto', 'Most things without asking', 'Risky ones still ask']];
const IDLE = [[0, 'Never'], [3600, 'After an hour'], [14400, 'After 4 hours'], [86400, 'After a day'], [604800, 'After a week']];
function openComputer(id) {
  const w = openWindow('pc', pc(id), '');
  const find = () => board.computers.find((c) => c.id === id);
  const c0 = find(), own = c0.state === 'here', host = own ? '' : id, label = host;
  const title = w.el.querySelector('h2');
  const save = async (said, params) => {
    set(said, 'Saving');
    said.className = 'said-by';
    try { const got = await call('settings', params); set(said, 'Saved'); read(); return got; } catch (e) { set(said, cap(e.message)); said.className = 'said-by t-fail'; return null; }
  };
  const line = (name, sub, control) => { const said = h('small', { class: 'said-by', role: 'status' }); return { said, el: h('div', { class: 'set' }, h('div', {}, h('b', {}, name), h('small', {}, sub)), h('div', {}, control, said)) }; };

  const name = h('input', { class: 'ds-input', 'aria-label': 'Name', maxlength: '40', placeholder: id, autocomplete: 'off', spellcheck: 'false', onkeydown: (e) => { if (e.key === 'Enter') name.blur(); } });
  name.value = c0.name || '';
  const named = line('Name', 'What this page calls it. Leave it empty for its own.', name);
  name.addEventListener('change', () => save(named.said, { op: 'computer', label, name: name.value }));
  const agent = agentPicker({ computer: () => host, changed: () => save(starts.said, { op: 'computer', label, agent: Object.fromEntries(Object.entries(agent.value()).filter(([, v]) => v)) }), kept: false });
  const starts = line('Start new work with', 'You can choose another one each time.', agent.button);
  if (c0.agent) agent.put(c0.agent); else agent.follow();

  const number = (key, aria) => h('input', { class: 'ds-input few', type: 'number', min: '1', max: '100', 'aria-label': aria, onchange: (e) => { if (e.target.value) change(key, Number(e.target.value)); } });
  const agents = number('agents', 'Agents at once'), lead = number('per_lead', 'Agents for one lead');
  const may = dropdown({ 'aria-label': 'Agents may' }, MAY.map(([value, text, sub]) => ({ value, text, sub }))), idle = dropdown({ 'aria-label': 'Close idle agents' }, IDLE.map(([value, text]) => ({ value, text })));
  may.addEventListener('change', () => change('may', may.value));
  idle.addEventListener('change', () => change('close_idle_s', idle.value));
  const lines = { agents: line('Agents at once', 'More than this cannot start.', agents), per_lead: line('Agents for one lead', 'Counted for you and for each agent.', lead),
    may: line('Agents may', 'For agents that start from now on.', may), close_idle_s: line('Close idle agents', 'Never one whose work you have not looked at, or whose terminal is open.', idle) };
  const limits = h('div', {}, Object.values(lines).map((l) => l.el)), why = h('p', { class: 'hint' });
  limits.hidden = true;
  const fill = (got) => {
    agents.value = got.agents; lead.value = got.per_lead; may.value = got.may;
    if (!IDLE.some(([v]) => v === got.close_idle_s)) idle.choices = [...IDLE, [got.close_idle_s, `After ${time(got.close_idle_s * 1000)}`]].map(([value, text]) => ({ value, text }));
    idle.value = got.close_idle_s;
    // Set by hand in the file: said as it is, but not offered.
    if (got.may === 'bypass') { may.choices = [...may.choices, { value: 'bypass', text: 'Everything, without asking' }]; may.value = 'bypass'; }
  };
  const change = async (key, value) => { const got = await save(lines[key].said, { op: 'set', [key]: value, ...(host ? { host } : {}) }); if (got) fill(got); else load(); };
  let loaded = false;
  const load = async () => {
    try { fill(await call('settings', { op: 'get', ...(host ? { host } : {}) })); limits.hidden = false; set(why, ''); loaded = true; }
    catch (e) { limits.hidden = true; set(why, /unknown method|not (?:allowed|open)|may not/i.test(e.message) ? `FleetOS on ${pc(id)} is older than this page. Run fleetos update there, then its limits show up here.` : `Its limits could not be read: ${e.message}`); }
  };
  const there = agentsThere(host);
  const reach = () => { const c = find(); return own || (c?.joined && !c.away && c.state !== 'offline'); };
  const agentsReady = h('section', {}, h('h3', {}, 'Agents there'), there.el,
    h('p', { class: 'hint' }, 'To bring another one, run this on that computer: ', h('code', {}, 'fleetos agent add')));
  const limitBox = h('section', {}, h('h3', {}, 'Limits'), limits, why);
  // One that is only paired, and did not join this server, is not this page's to set.
  w.body.append(named.el, ...(own || c0.joined ? [starts.el, agentsReady, limitBox] : []),
    c0.joined ? h('div', { class: 'acts' }, sure('Remove this computer', 'Press again to remove it', (b) => act(b, () => call('unpair', { label: id }), `${pc(id)} is removed. It can join again with fleetos login.`))) : '');
  addEventListener('agents', there.draw);
  there.draw();
  w.closed = () => { agent.gone(); removeEventListener('agents', there.draw); };
  let was = null;
  w.draw = () => {
    const c = find();
    if (!c) return;
    set(title, pc(id));
    set(w.note, `${hostSub(c)}${c.name ? `. Its own name is ${id}` : ''}.`);
    if (document.activeElement !== name && !named.said.textContent.startsWith('Sav')) name.value = c.name || '';
    if (was === reach()) return;
    was = reach();
    agentsReady.hidden = !was;
    if (was) load(); else if (!loaded) { set(why, 'Its limits show up here when it is connected.'); } else limits.hidden = true;
  };
}

// --- One agent's work ---------------------------------------------------------------------------

const STEPS = 40;
const VERB = { ran: 'Ran', wrote: 'Wrote', edited: 'Edited', read: 'Read', searched: 'Searched', web: 'Looked up', agent: 'Gave work to', used: 'Used', said: 'Said', steered: 'Was told', stalled: 'Got stuck', 'check ok': 'Check passed', 'check failed': 'Check failed', done: 'Finished', cancelled: 'Was stopped', failed: 'Failed', exited: 'Ended', schedule: 'Started by' };
function openAgent(a) {
  if (!a) return;
  if (a.plan) { openPlan(a.plan); return; }
  if (!a.session) { openWork(a.id, a.task, a); return; }
  const title = h('span', {}, short(a.id)), w = openWindow(`agent:${a.id}`, marked(a.id, title), '');
  if (!w) return;
  let id = a.id, team = teamBox(id);
  const need = needBox(() => board?.needs.find((n) => n.agent === id));
  const acts = h('div', { class: 'acts' }), about = h('div'), leaves = h('p', { class: 'hint' }, 'Leaving the terminal does not stop it.');
  leaves.hidden = true;
  w.body.before(need.el, acts, leaves, team.el);
  w.body.append(about);
  // A program FleetOS cannot talk to is told something in its terminal only.
  if (!a.program) foot(w, a.id);
  w.show = (n) => {
    if (w.tab === 'Terminal' && n !== 'Terminal') w.closed?.();
    w.tab = n;
    const screen = n === 'Terminal';
    w.body.classList.toggle('screen', screen);
    leaves.hidden = !screen;
    if (screen) terminal(w, id); else w.body.replaceChildren(about);
    w.key2 = null;
    w.draw();
  };
  w.draw = () => {
    const live = by(nowOf(id));
    if (live && live.id !== id) {
      id = live.id;
      const other = teamBox(id);
      team.el.replaceWith(other.el);
      team = other;
      if (w.foot) w.tells = id;
      else if (!live.program) foot(w, id);
    }
    if (w.foot) w.foot.hidden = Boolean(live?.program);
    if (live) {
      set(title, short(id));
      const state = live.state === 'turn' ? `Your turn. It stopped ${ago(now() - live.since)}` : sessionState(live);
      set(w.note, `${state}. ${cap(live.who)}, in ${live.project}${board.computers.length > 1 ? ` on ${pc(live.host)}` : ''}.`);
    } else set(w.note, 'It is closed.');
    need.draw();
    team.draw();
    const key = JSON.stringify([id, w.tab, live?.terminal, live?.says, live?.resume, live?.state]);
    if (w.key2 === key) return;
    w.key2 = key;
    acts.hidden = !live?.terminal;
    if (live?.terminal) acts.replaceChildren(w.tab === 'Terminal' ? btn('Leave terminal', () => w.show('About')) : btn('Join terminal', () => w.show('Terminal'), 'ds-btn-primary'));
    if (live) about.replaceChildren(...aboutSession(live));
  };
  w.tick = w.draw;
  w.draw();
}
/** What the page of a session says when its terminal is not open. */
function aboutSession(a) {
  const hint = (...of) => h('p', { class: 'hint' }, ...of), code = (t) => h('code', {}, t), out = [];
  if (a.says && a.state !== 'wait') out.push(h('h3', {}, 'What it says'), h('div', { class: 'prose' }, a.says));
  const where = a.remote ? `${a.id.slice(0, a.id.lastIndexOf('@'))}` : a.id, own = where.replace(/^held:/, '');
  if (a.program) out.push(hint('You opened it in a terminal of your own. Join it to see it and to type to it. From another terminal: ', code(`fleetos attach ${a.remote ? `${own}@${a.host}` : own}`), '.'));
  else if (a.held) out.push(hint('You opened this session in a terminal of your own. Join it to see its steps and to type to it. What you tell it below, it reads at its next step.'));
  else {
    const at = board.computers.length > 1 ? ` on ${pc(a.host)}` : '';
    out.push(hint('This session was opened without FleetOS holding it, so only its own window shows its steps. What you tell it below, it reads at its next step.'));
    if (AGENTS[kindOf(a.id)]) out.push(hint('To join the next ones from here, run ', code(`fleetos shell install${kindOf(a.id) === 'claude' ? '' : ` ${kindOf(a.id)}`}`), ` once in a terminal${at}. Then open ${agentName(kindOf(a.id))} as always.`));
  }
  if (a.resume) out.push(hint('To open it again after it ended: ', code(a.resume)));
  if (!a.program) out.push(named(a.id));
  return out;
}
/** Its name for the terminal and for other agents. */
const named = (id) => h('p', { class: 'hint' }, 'Its name in FleetOS is ', h('code', {}, id), '.');
function foot(w, id) {
  w.tells = id;
  const input = h('input', { class: 'ds-input', placeholder: 'Tell it something', 'aria-label': `Tell ${short(id)} something`, autocomplete: 'off' });
  const go = h('button', { type: 'submit', class: 'ds-btn ds-btn-primary' }, 'Send');
  w.foot = h('form', { class: 'tell', onsubmit: async (e) => {
    e.preventDefault();
    const text = input.value.trim();
    if (!text) { input.focus(); return; }
    if (await act(go, () => post('/api/tell', { agent: w.tells, text }))) input.value = '';
  } }, h('div', {}, input, go));
  w.el.append(w.foot);
}
/** Changed files as fleetosd gives them: `{ files: [{ path, lines, more }], why }`. */
function diffOf(got) {
  if (!got.files.length) return [h('p', { class: 'prose' }, got.why || 'No changes.')];
  const tone = { '+': 'add', '-': 'del', '@': 'at' };
  return got.files.flatMap((f) => [h('h3', {}, f.path), h('div', { class: 'diff' }, f.lines.map((l) => h('div', { class: tone[l[0]] || '' }, l || ' '))), f.more ? h('p', { class: 'more' }, `${f.more} more lines are not shown.`) : '']).filter(Boolean);
}
/** The work `task` of `name`; with the agent `a`, when it is still there, also what to do with it. */
function openWork(name, task, a) {
  const w = openWindow(a ? `agent:${name}` : `task:${task}`, marked(name, a || kindOf(name) ? short(name) : name), '');
  if (!w) return;
  w.task = task;
  const need = needBox(() => (a ? board?.needs.find((n) => n.agent === name && !n.plan && !n.schedule) : board?.needs.find((n) => n.task === task && !n.plan && !n.schedule)));
  const under = h('p', { class: 'meta' }), acts = h('div', { class: 'acts' }), leaves = h('p', { class: 'hint' }, 'Leaving the terminal does not stop the agent.');
  leaves.hidden = true;
  const team = a && teamBox(name);
  w.body.before(under, need.el, acts, leaves, ...(team ? [team.el] : []));
  tabs(w, ['Work', 'Changes', ...(a?.terminal ? ['Terminal'] : [])]);
  if (a) foot(w, name);
  const goal = h('div', { class: 'prose clamp' }), all = btn('Show all of it', () => { goal.classList.remove('clamp'); all.hidden = true; }, 'ds-btn-ghost');
  const says = h('div', { class: 'prose' }), saysTitle = h('h3', {}, 'What it says'), steps = h('ul', { class: 'steps' });
  const older = btn('', () => { w.whole = true; w.drawSteps(); }, 'ds-btn-ghost');
  const nothing = h('p', { class: 'prose' }, 'Nothing yet.');
  const page = h('div', {}, h('h3', {}, 'What it was asked'), goal, all, saysTitle, says, h('h3', {}, 'What it did, latest first'), nothing, steps, older, a && named(name));
  w.drawSteps = () => {
    const list = w.work?.steps || [], from = w.whole ? 0 : Math.max(0, list.length - STEPS);
    older.hidden = !from;
    set(older, `Show ${from} earlier steps`);
    if (w.shown !== w.task) { w.shown = w.task; w.rows = new Map(); steps.replaceChildren(); }
    list.forEach((s, i) => {
      if (i < from) return;
      const text = `${VERB[s.verb] || cap(s.verb)}${s.text ? ` ${s.text}` : ''}${s.note ? ` (${s.note})` : ''}`;
      let li = w.rows.get(i);
      if (!li) {
        li = h('li', {}, h('span'), h('span'));
        w.rows.set(i, li);
        // The latest is on top; older ones asked for go under those shown.
        const below = w.rows.get(i - 1);
        if (below) below.before(li); else steps.append(li);
      }
      set(li.children[0], s.at.slice(0, 5));
      set(li.children[1], text);
      li.className = { red: 'bad', amber: 'warn' }[s.color] || '';
    });
    for (const [i, li] of w.rows) if (i < from || i >= list.length) { li.remove(); w.rows.delete(i); }
    nothing.hidden = list.length > 0;
  };
  let loading = false, more = false;
  w.load = async () => {
    if (!w.task) { prose(goal, 'It has no work yet. Tell it what to do.'); all.hidden = older.hidden = saysTitle.hidden = true; return; }
    saysTitle.hidden = false;
    if (loading) { more = true; return; }
    loading = true;
    const want = w.task;
    try {
      const got = await api(`/api/task?id=${encodeURIComponent(want)}`);
      if (w.task === want) {
        w.work = got;
        prose(goal, got.prompt || 'Not kept.');
        requestAnimationFrame(() => { if (goal.classList.contains('clamp')) all.hidden = goal.scrollHeight <= goal.clientHeight + 2; });
        const ended = ['done', 'failed', 'cancelled'].includes(got.state);
        set(saysTitle, ended ? 'What it reported' : 'What it says');
        prose(says, (ended ? got.result : got.said || got.doing) || 'Nothing yet.');
        says.classList.toggle('live', got.state === 'running');
        w.drawSteps();
        w.draw();
      }
    } catch (e) { prose(says, `Could not read it: ${e.message}`); }
    loading = false;
    if (more) { more = false; w.load(); }
  };
  w.changes = async () => {
    const box = h('div', {}, h('p', { class: 'prose' }, 'Reading the changes...'));
    w.body.replaceChildren(box);
    try {
      const got = w.task ? await api(`/api/changes?id=${encodeURIComponent(w.task)}`) : { files: [], why: 'It has no work yet.' };
      box.replaceChildren(...diffOf(got));
    } catch (e) { box.replaceChildren(h('p', { class: 'prose' }, e.message)); }
  };
  w.show = (n) => {
    if (w.tab === 'Terminal' && n !== 'Terminal') w.closed?.();
    w.mark(n);
    w.body.classList.toggle('screen', n === 'Terminal');
    leaves.hidden = n !== 'Terminal';
    if (n === 'Work') { w.body.replaceChildren(page); w.load(); } else if (n === 'Changes') w.changes(); else terminal(w, name);
    w.key2 = null;
    w.draw();
  };
  w.tick = () => {
    const live = by(name);
    if (a && live) set(w.note, `${stateOf(live)}. ${live.who}, in ${live.project}${board.computers.length > 1 ? ` on ${pc(live.host)}` : ''}${live.branch ? `, branch ${live.branch}` : ''}.`);
    else if (a) set(w.note, 'It is closed. What it did is in History.');
    else if (w.work) set(w.note, `${{ done: 'Finished', failed: 'Failed', cancelled: 'Stopped' }[w.work.state] || cap(w.work.state)}${w.work.took ? ` after ${time(w.work.took * 1000)}` : ''}.`);
    need.draw();
    team?.draw();
  };
  w.draw = () => {
    w.tick();
    if (!a) { under.hidden = acts.hidden = true; return; }
    const live = by(name), its = live?.under && by(live.under);
    if (live && live.task !== w.task) { w.task = live.task; w.whole = false; if (w.tab === 'Work') w.load(); }
    const key = live ? JSON.stringify([live.state, live.running, live.under, w.work?.state, w.tab === 'Terminal', live.terminal]) : 'gone';
    if (w.key2 === key) return;
    w.key2 = key;
    w.foot.hidden = !live;
    under.hidden = !its;
    if (its) under.replaceChildren('Works for ', h('button', { type: 'button', class: 'ds-link', onclick: () => { closeSheets(); select(its.id); } }, nameOf(its)));
    const theirs = live?.remote ? { host: live.host } : {}, buttons = [];
    if (live?.terminal) buttons.push(w.tab === 'Terminal' ? btn('Leave terminal', () => w.show('Work')) : btn('Join terminal', () => w.show('Terminal'), 'ds-btn-primary'));
    if (live?.running) buttons.push(sure('Stop this work', 'Press again to stop it', (b) => act(b, () => call('cancel', { task: live.running, ...theirs }), `${short(name)} was stopped`)));
    else if (live) {
      if (w.work?.state === 'failed') buttons.push(btn('Try again', (e) => act(e.currentTarget, () => post('/api/tell', { agent: name, text: w.work.prompt }), `${short(name)} tries again`)));
      buttons.push(sure('Close this agent', kidsOf(name).length ? 'Press again: its workers close too' : 'Press again to close it', (b) => act(b, () => call('kill', { worker: name, ...theirs }), `${short(name)} is closed. What it did is in History.`)));
    }
    acts.replaceChildren(...buttons);
    acts.hidden = !buttons.length;
  };
  w.show('Work');
}

// The agent's own terminal, in its window; leaving it leaves the agent running.
function terminal(w, worker) {
  const el = h('div', { class: 'term' });
  w.body.replaceChildren(el);
  const term = new window.Terminal({ cursorBlink: true, fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace', fontSize: 12.5, theme: { background: '#0a0b10', foreground: '#d9dcec' } });
  const fit = new window.FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(el);
  fit.fit();
  // The size that fits here, and the one the screen has, which is that of the viewer used last.
  const base = term.options.fontSize;
  let own = { rows: term.rows, cols: term.cols }, has = own;
  const other = h('p', { class: 'hint' }, 'It has the size of another window now. Type here to fit it to this one.');
  other.hidden = true;
  w.body.before(other);
  /** Show the screen as it is, smaller when it would not fit. */
  const lay = () => {
    const same = has.rows === own.rows && has.cols === own.cols;
    other.hidden = same;
    term.options.fontSize = Math.max(5, base * Math.min(1, own.cols / has.cols, own.rows / has.rows));
    if (has.rows !== term.rows || has.cols !== term.cols) term.resize(has.cols, has.rows);
  };
  const measure = () => {
    term.options.fontSize = base;
    own = fit.proposeDimensions() || own;
    lay();
  };
  const query = new URLSearchParams({ t: TOKEN, worker, rows: term.rows, cols: term.cols });
  const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/attach?${query}`);
  ws.binaryType = 'arraybuffer';
  const encoder = new TextEncoder();
  const put = (kind, bytes) => {
    if (ws.readyState !== WebSocket.OPEN) return;
    const msg = new Uint8Array(bytes.length + 1);
    msg[0] = kind;
    msg.set(bytes, 1);
    ws.send(msg);
  };
  let ended = false;
  const over = (text, again) => { if (ended) return; ended = true; w.closed(); if (w.tab === 'Terminal') w.body.replaceChildren(h('div', {}, h('p', { class: 'prose ended' }, text), again ? h('div', { class: 'acts' }, btn('Join again', () => w.show('Terminal'), 'ds-btn-primary')) : '')); };
  ws.onmessage = (m) => {
    if (typeof m.data === 'string') { const got = JSON.parse(m.data); over(got.error || 'It ended.'); return; }
    const data = new Uint8Array(m.data);
    if (data[0] === 0) term.write(data.subarray(1));
    else if (data[0] === 1 && data.length === 5) { has = { rows: (data[1] << 8) | data[2], cols: (data[3] << 8) | data[4] }; lay(); }
  };
  ws.onclose = () => over('The connection to its terminal closed. It keeps running.', true);
  term.onData((d) => put(0, encoder.encode(d)));
  term.onBinary((d) => put(0, Uint8Array.from(d, (c) => c.charCodeAt(0))));
  const watch = new ResizeObserver(() => { measure(); put(1, new Uint8Array([own.rows >> 8, own.rows & 255, own.cols >> 8, own.cols & 255])); });
  watch.observe(el);
  w.closed = () => { ended = true; w.closed = null; other.remove(); watch.disconnect(); ws.close(); term.dispose(); };
  term.focus();
}

// --- One automation -----------------------------------------------------------------------------

/** `change`: it was opened to change its time. */
function openAuto(name, change) {
  const w = openWindow(`auto:${name}`, short(name), '');
  if (!w) return;
  const find = () => board.automations.find((x) => x.name === name);
  const need = needBox(() => board?.needs.find((n) => n.schedule === name && n.type === 'failing'));
  const time0 = h('input', { class: 'ds-input', 'aria-label': 'When it runs', autocomplete: 'off', spellcheck: 'false' });
  const save = h('button', { type: 'submit', class: 'ds-btn' }, 'Change');
  const error = h('p', { class: 'form-error' });
  const whenForm = h('form', { class: 'inline', onsubmit: async (e) => {
    e.preventDefault();
    set(error, '');
    save.disabled = true;
    try {
      await call('schedule', { op: 'cron', name, cron: time0.value });
      delete w.typed;
      w.sig = '';
      toast(`${short(name)} is changed`);
      read();
    } catch (x) { set(error, cap(x.message.replace(/^"[^"]*": /, ''))); }
    save.disabled = false;
  } }, time0, save);
  time0.addEventListener('input', () => { w.typed = true; save.hidden = false; });
  const facts = h('dl', { class: 'facts' }), acts = h('div', { class: 'acts' }), runs = h('div');
  const does = h('p', { class: 'prose' }), waits = h('div'), timeHint = h('p', { class: 'hint' }, 'Such as: Weekdays at 09:00, Every hour, Mondays at 13:15.');
  w.body.append(need.el, acts, h('h3', {}, 'When'), whenForm, timeHint, waits, error, h('h3', {}, 'What it does'), does, facts, h('h3', {}, 'Past runs'), runs);
  w.draw = () => {
    const a = find();
    if (!a) { closeWindow(w.key); return; }
    need.draw();
    const sig = JSON.stringify([a.state, a.runs, a.words, a.text, a.failing, a.connected, a.due[0], a.zone, dayNo(now(), a.zone), need.el.hidden]);
    if (w.sig === sig) return;
    w.sig = sig;
    set(w.note, `${a.state === 'proposed' ? `Proposed by ${short(a.by)}` : a.state === 'on' ? (a.due[0] ? `On. Next ${day(a.due[0], a.zone)} at ${hm(a.due[0], a.zone)}` : 'On') : 'Paused'}.`);
    whenForm.hidden = timeHint.hidden = Boolean(a.on);
    waits.hidden = !a.on;
    if (a.on) waits.replaceChildren(h('p', { class: 'prose' }, `${cap(a.words)}${a.repo ? `, in ${a.repo} on GitHub` : ''}.`), ...(cutOff(a) ? [h('p', { class: 'prose' }, `GitHub does not tell FleetOS about it yet.${board.connects ? '' : board.server ? ` Connect it on the page of ${board.server}.` : ' It can only reach a server: join one with fleetos login, then connect it on its page.'}`), board.connects ? h('div', { class: 'acts' }, connectBtn(name)) : ''] : []));
    if (!w.typed) { time0.value = whenSaid(a); save.hidden = true; }
    set(does, a.text);
    const fact = (k, v) => (v ? [h('dt', {}, k), h('dd', {}, v)] : []);
    facts.replaceChildren(...fact('Runs', a.who || a.does), ...fact('In', a.host || board.computers.length > 1 ? `${a.cwd} on ${pc(a.host)}` : a.cwd), ...fact('Time', apart(a) ? `The time of ${pc(a.host)}, ${utc(a.zone)}` : ''), ...fact('Check', a.check), ...fact('Why', a.why), ...fact('May do', { worktree: 'Work inside its folder. Anything else is refused.', auto: 'Most things. Risky ones are refused.', bypass: 'Everything, without asking' }[a.permissions] || a.permissions), ...fact('Its name', name));
    const op = (o, done) => (b) => act(b.currentTarget || b, () => call('schedule', { op: o, name }), done);
    acts.replaceChildren(...(a.state === 'proposed' ? [btn('Turn on', op('approve', `${short(name)} is on`), 'ds-btn-primary'), btn('No', op('remove', `${short(name)} was refused`))]
      : [...(need.el.hidden ? [btn('Run now', op('run', `${short(name)} is running`), 'ds-btn-primary')] : []), a.state === 'on' ? btn('Pause', op('off', `${short(name)} is paused`)) : btn('Turn on', op('on', `${short(name)} is on`)), sure('Remove', 'Press again to remove it', op('remove', `${short(name)} is removed`))]));
    runs.replaceChildren(...(a.runs.length ? a.runs.map((r) => row(`${cap(day(r.at, a.zone))} at ${hm(r.at, a.zone)}`, r.took ? `${RUN[r.state]}, ${time(r.took * 1000)}` : RUN[r.state], `t-${r.state}`, [r.event, gist(r.text)].filter(Boolean).join('. '), r.task && (() => openRun(a, r))))
      : [h('p', { class: 'prose' }, 'It has not run yet. Run now tries it.')]));
  };
  w.draw();
  if (change && !whenForm.hidden) { time0.focus(); time0.select(); }
}

// --- History and usage --------------------------------------------------------------------------

const row = (name, state, tone, text, open) => h('article', { class: `row${open ? ' opens' : ''}`, ...(open ? pressable(open) : {}) },
  h('div', { class: 'row-top' }, h('b', {}, name), h('span', { class: tone }, state)), text ? h('p', {}, text) : '');
const EVENTS_KEPT = 300;
function openHistory() {
  const w = openWindow('history', 'History', 'What is finished, and everything that happened');
  if (!w) return;
  tabs(w, ['Work', 'Plans', 'Scripts', 'Events']);
  const list = h('div');
  const eventRow = (pieces) => h('div', { class: 'event' }, pieces.map(([text, color]) => (color.startsWith('#') ? h('span', { style: `color:${color}` }, text) : h('span', { class: `e-${color}` }, text))));
  w.heard = (events) => {
    if (w.tab !== 'Events' || !w.feed) return;
    const end = w.body.scrollTop + w.body.clientHeight > w.body.scrollHeight - 30;
    for (const e of events || []) w.feed.append(eventRow(e));
    while (w.feed.children.length > EVENTS_KEPT) w.feed.firstChild.remove();
    if (end && !selected()) w.body.scrollTop = w.body.scrollHeight;
  };
  w.show = async (n) => {
    w.mark(n);
    w.sig = '';
    if (n !== 'Events') { w.body.replaceChildren(list); w.draw(); return; }
    w.feed = h('div', { class: 'feed' });
    w.body.replaceChildren(w.feed);
    try {
      const got = await api('/api/events');
      w.feed.replaceChildren(...got.events.slice(-EVENTS_KEPT).map(eventRow));
      if (!got.events.length) w.feed.append(h('p', { class: 'prose' }, 'Nothing happened since this page started.'));
      w.body.scrollTop = w.body.scrollHeight;
    } catch (e) { w.feed.append(h('p', { class: 'prose' }, e.message)); }
  };
  const END = { done: ['Done', 't-ready'], failed: ['Failed', 't-fail'], cancelled: ['Stopped', ''], running: ['Running', 't-working'], interrupted: ['Cut off', 't-fail'] };
  w.draw = () => {
    if (w.tab === 'Events' || !board) return;
    const items = w.tab === 'Work' ? board.history : w.tab === 'Plans' ? board.plans.filter((p) => p.state === 'done' && p.accepted).reverse() : board.scripts, sig = w.tab + JSON.stringify(items);
    if (w.sig === sig) return;
    w.sig = sig;
    const at = (ms) => `${day(ms)}, ${hm(ms)}`;
    list.replaceChildren(...(!items.length ? [h('p', { class: 'prose' }, { Work: 'Nothing is finished yet.', Plans: 'No plan is finished yet.', Scripts: 'No script has run yet.' }[w.tab])]
      : w.tab === 'Work' ? items.map((t) => row(marked(t.agent, full(t.agent)), `${END[t.state][0]}, ${at(t.at)}`, END[t.state][1], gist(t.goal), () => openWork(t.agent, t.task)))
        : w.tab === 'Plans' ? items.map((p) => row(p.name, at(p.ended), '', `${gist(p.goal)}${p.branch ? `. Branch ${p.branch}` : ''}`, p.branch && (() => openPlanChanges(p.id))))
          : items.map((s) => row(`Script of ${full(s.caller)}`, `${(END[s.state] || [cap(s.state)])[0]}, ${at(Date.parse(s.created_at))}`, (END[s.state] || [])[1] || '', s.error || s.result, () => openScript(s.id)))));
  };
  w.show('Work');
}
async function openScript(id) {
  const w = openWindow(`script:${id}`, 'Script', '');
  if (!w) return;
  w.task = id;
  w.load = async () => {
    try {
      const s = await api(`/api/script?id=${encodeURIComponent(id)}`);
      set(w.note, `${cap(s.state)}. Run by ${full(s.caller)}.`);
      w.body.replaceChildren(h('h3', {}, 'Code'), h('div', { class: 'diff' }, String(s.code).split('\n').map((l) => h('div', {}, l || ' '))),
        ...(s.error || s.result ? [h('h3', {}, s.error ? 'Error' : 'Result'), h('p', { class: 'prose' }, s.error || s.result)] : []),
        h('h3', {}, 'What it did'), h('ul', { class: 'steps' }, (s.steps || []).map((x) => h('li', {}, h('span', {}, hm(Date.parse(x.at))), h('span', {}, x.text)))));
    } catch (e) { w.body.replaceChildren(h('p', { class: 'prose' }, e.message)); }
  };
  w.load();
}
function openAccount() {
  const w = openWindow('account', 'Account', board.me);
  if (!w) return;
  const out = (all) => async (e) => { if (await act(e.currentTarget || e, () => post('/api/logout', { all }), 'Signed out')) location.reload(); };
  w.body.append(h('p', { class: 'prose' }, 'This browser stays signed in for 30 days. Signing out closes what it has open; your agents go on.'),
    h('div', { class: 'acts' }, btn('Sign out', out(false), 'ds-btn-primary'), sure('Sign out everywhere', 'Press again to sign out everywhere', out(true))));
}
const amount = (n) => (n < 1000 ? String(n) : n < 999950 ? `${(n / 1000).toFixed(1)}k` : `${(n / 1e6).toFixed(1)}M`);
async function openUsage() {
  const w = openWindow('usage', 'Usage', 'The last 24 hours');
  if (!w) return;
  try {
    const got = await api('/api/stats'), u = got.usage, most = u.workers[0]?.tokens || 1;
    w.body.append(h('p', { class: 'big' }, `${amount(u.tokens)} tokens`), h('p', { class: 'sub' }, u.workers.length ? 'Read and written by your workers, cached ones included.' : 'No worker finished a turn in the last 24 hours.'),
      ...u.workers.slice(0, 12).map((x) => { const i = h('i', { style: `width:${(x.tokens / most) * 100}%` }); const r = row(marked(x.worker, full(x.worker)), amount(x.tokens), ''); r.append(h('div', { class: 'meter' }, i)); return r; }),
      h('details', {}, h('summary', {}, 'Waiting times, approvals and more'), h('pre', { class: 'stats' }, got.text)));
  } catch (e) { w.body.append(h('p', { class: 'prose' }, e.message)); }
}

// --- More choices: the full form of a new worker or a schedule ------------------------------------

const LABELS = { cwd: 'Folder', cron: 'Custom cron', at: 'At', does: 'Does', run: 'Command', on_fail: 'When it fails', kind: 'Agent', prompt: 'What to do' };
const TIERS_OWN = "tier's";
const own = (f) => { const v = (f.tiers || '').replace(/^tier's:\s*/, ''); return v && !/default$/.test(v) ? `${v}, the tier's` : "The tier's own"; };
/** `keep` is what was typed before the form changed; `picked` the agent chosen in the box. */
async function showForm(kind, folder = '', host = '', keep = null, agentKind = '', picked = {}) {
  let got;
  try { got = await api(`/api/form?${new URLSearchParams({ kind, host, agent: agentKind })}`); } catch (e) { toast(e.message, true); return; }
  const box = $('form-fields'), error = h('p', { class: 'form-error' }, got.error || '');
  const values = () => Object.fromEntries([...box.querySelectorAll('[name]')].map((i) => [i.name, i.value]));
  // An agent without models for the tiers runs the one its own settings name: then a tier chooses nothing.
  const model = got.fields.find((f) => f.label === 'model');
  const untiered = got.fields.some((f) => f.label === 'kind' && (agentOn(host, f.value)?.own_model ?? f.value === 'agentos')) && model && own(model) === "The tier's own";
  const field = (f) => {
    const id = `field-${f.label}`;
    let input;
    if (f.free) {
      input = h('input', { id, name: f.label, class: 'ds-input', autocomplete: 'off', spellcheck: 'false', placeholder: untiered ? 'The one its settings name' : own(f) });
      suggest(input, f.choices.filter((c) => c !== TIERS_OWN));
      input.value = f.value === TIERS_OWN ? '' : f.value;
    } else if (f.choices.length) {
      const those = f.label === 'kind' && here.get(host)?.agents ? here.get(host).agents.filter((a) => a.on && a.works && (a.found || a.id === f.value)).map((a) => a.id) : f.choices;
      input = dropdown({ id, name: f.label }, those.map((c) => ({ value: c, text: c === TIERS_OWN ? own(f) : f.label === 'kind' ? agentName(c) : cap(c), kind: f.label === 'kind' ? c : null, host })), f.value);
      // The kind decides which models and efforts the form offers.
      if (f.label === 'kind') input.addEventListener('change', () => showForm(kind, folder, host, values(), input.value));
    } else {
      input = h(['prompt', 'why'].includes(f.label) ? 'textarea' : 'input', { id, name: f.label, class: 'ds-input', autocomplete: 'off', spellcheck: 'false' });
      input.value = f.label === 'cwd' && folder ? folder : f.label === 'prompt' ? compose.text() : f.value;
    }
    if (keep && f.label in keep && !['kind', 'model', 'effort'].includes(f.label)) input.value = keep[f.label];
    if (picked[f.label] && (!f.choices.length || f.free || f.choices.includes(picked[f.label]))) input.value = picked[f.label];
    return h('div', { class: `field${f.label === 'cwd' ? ' whole' : ''}` }, h('label', { for: id }, (LABELS[f.label] || cap(f.label)) + (f.required ? '' : f.choices.length ? '' : ', optional')), input, f.choices.length || !f.hint ? '' : h('p', {}, cap(f.hint.replace(/\s*\(optional\)/, ''))));
  };
  const go = h('button', { type: 'submit', class: 'ds-btn ds-btn-primary' }, kind === 'spawn' ? 'Start it' : 'Turn on');
  box.replaceChildren(h('h2', {}, `${got.title}${on(host)}`), h('div', { class: 'fields' }, got.fields.filter((f) => !(untiered && f.label === 'tier')).map(field)), error, h('div', { class: 'acts' }, h('button', { type: 'button', class: 'ds-btn', onclick: () => $('form').close() }, 'Cancel'), go));
  box.onsubmit = async (e) => {
    e.preventDefault();
    go.disabled = true;
    try {
      const r = await post('/api/form', { kind, host, values: values() });
      $('form').close();
      toast(r.message);
      show(kind === 'schedule' ? 'week' : 'work');
      read();
    } catch (x) { set(error, x.message); }
    go.disabled = false;
  };
  if (!$('form').open) $('form').showModal();
}
