// The console's other views and its windows: last hour, automations, computers, one agent's
// work, history and usage. Loaded before app.js, which has the state and draws.
'use strict';

const DAY = 864e5;
let moving = false;

// --- Last hour --------------------------------------------------------------------------------

let hour = null, hourAgain = false, hourReading = false;
async function readHour() {
  if (hourReading) { hourAgain = true; return; }
  hourReading = true;
  try { hour = await api('/api/hour'); } catch (e) { toast(e.message, true); }
  hourReading = false;
  if (form === 'timeline') layout();
  if (hourAgain) { hourAgain = false; readHour(); }
}
const SPAN = { working: 'Working', checking: 'Checking', wait: 'Waiting for an answer', fail: 'Failed', ready: 'Finished', stopped: 'Stopped' };
function drawHour(left) {
  if (!hour) { canvas.style.height = ''; return empty('Reading the last hour', ''); }
  const names = Object.keys(hour.workers).filter((n) => hour.workers[n].length);
  if (!names.length) { canvas.style.height = ''; return empty('No agent worked in the last hour', 'What finished earlier is in History.'); }
  const x0 = left + 306, span = innerWidth - x0 - 30;
  let y = 74;
  canvas.append(h('div', { class: 'legend drawn', style: `left:${x0}px;top:12px` }, ['working', 'checking', 'wait', 'ready', 'fail'].map((k) => h('span', { class: `b-${k}` }, h('i'), SPAN[k]))));
  for (const m of [60, 45, 30, 15, 0]) canvas.append(h('span', { class: 'tick drawn', style: `left:${x0 + span * (1 - m / 60)}px;top:44px;${m === 0 ? 'transform:translateX(-100%)' : m === 60 ? 'transform:none' : ''}` }, m ? `${m} min ago` : 'Now'));
  const X = (t) => ((t - hour.from) / (hour.to - hour.from)) * span;
  // A second line says which computer, once there are several.
  const step = names.some((n) => at(n)[1]) ? 72 : 50;
  for (const name of names) {
    const a = by(name), open = () => (a ? openAgent(a) : null);
    canvas.append(h('article', { class: 'agent row-card drawn', 'data-state': a ? cls(a.state) : '', style: `transform:translate(${left}px,${y}px)`, ...(a ? pressable(open) : {}) },
      h('div', { class: 'agent-top' }, h('span', { class: 'agent-name' }, marked(name, short(name))), h('span', { class: `agent-state t-${a ? cls(a.state) : ''}` }, a ? a.word : 'Gone')), at(name)[1] ? h('p', { class: 'agent-who' }, `On ${at(name)[1]}`) : ''));
    const track = h('div', { class: 'track drawn', style: `left:${x0}px;top:${y}px;width:${span}px` });
    for (const s of hour.workers[name]) {
      const from = X(s.from), wide = X(s.to) - from, end = s.from === s.to;
      if (!SPAN[s.state] || (end && ['working', 'checking', 'wait'].includes(s.state))) continue;
      track.append(h('div', { class: `bar b-${s.state}`, title: end ? `${SPAN[s.state]} at ${hm(s.to)}` : `${SPAN[s.state]}, ${time(s.to - s.from)}, from ${hm(s.from)}`,
        style: end ? `left:${Math.min(from, span - 6)}px;width:6px` : `left:${from}px;width:${Math.max(3, wide - 1)}px` }));
    }
    canvas.append(track);
    y += step;
  }
  canvas.style.height = `${y}px`;
}

// --- Automations: a week, three days behind and four ahead -------------------------------------

const autoState = (a) => (a.state === 'proposed' ? 'Not on yet' : a.state !== 'on' ? 'Paused' : a.failing ? 'Failing' : '');
const RUN = { ready: 'Went well', fail: 'Failed', working: 'Running now', missed: 'Did not run' };
function autoCard(a, style) {
  return h('article', { class: 'agent row-card drawn', 'data-state': a.failing ? 'fail' : a.state === 'proposed' ? 'wait' : '', style, ...pressable(() => openAuto(a.name)) },
    h('div', { class: 'agent-top' }, h('span', { class: 'agent-name' }, short(a.name)), h('span', { class: `agent-state ${a.failing ? 't-fail' : a.state === 'proposed' ? 't-wait' : ''}` }, autoState(a))),
    h('p', { class: 'agent-doing' }, `${words(a)}${a.host ? `, on ${a.host}` : ''}`));
}
const NO_AUTOS = ['No automations yet', 'Say when in the box below, such as: every weekday at 8, check the failing tests.'];
function phoneAutos() {
  if (!board.automations.length) empty(...NO_AUTOS);
  for (const a of board.automations) canvas.append(autoCard(a));
}
function drawWeek(left) {
  const autos = board.automations;
  if (!autos.length) { canvas.style.height = ''; return empty(...NO_AUTOS); }
  const x0 = left + 306, span = innerWidth - x0 - 30, start = now() - 3 * DAY, len = 7 * DAY;
  const X = (t) => ((t - start) / len) * span;
  let y = 74;
  canvas.append(h('div', { class: 'legend drawn', style: `left:${x0}px;top:12px;max-width:${span}px` }, [['b-ready', 'Went well'], ['b-fail', 'Failed'], ['b-missed', 'Did not run'], ['next', 'Next, drag to move']].map(([k, t]) => h('span', { class: k }, h('i'), t))));
  const zone = (board.zone || 0) * 60000;
  const rules = [];
  for (let n = dayNo(start) + 1; n * DAY - zone < start + len; n++) {
    const t = n * DAY - zone, x = X(t), d = local(t);
    if (x + 60 < span) canvas.append(h('span', { class: 'tick drawn', style: `left:${x0 + x + 6}px;top:44px;transform:none` }, n === dayNo(now()) ? 'Today' : `${DAYS[d.getUTCDay()].slice(0, 3)} ${d.getUTCDate()}`));
    rules.push(h('i', { class: 'rule drawn', style: `left:${x0 + x}px;top:46px` }));
    canvas.append(rules.at(-1));
  }
  for (const a of autos) {
    const card = autoCard(a, `width:290px;transform:translate(${left}px,${y}px)`);
    canvas.append(card);
    // A time that wraps makes the card higher, and its track with it.
    const high = Math.max(60, card.offsetHeight);
    const track = h('div', { class: 'track tall drawn', style: `left:${x0}px;top:${y}px;width:${span}px;height:${high}px` });
    // Too many to stand side by side: one band says how often.
    const often = a.due.length > 14;
    if (often) track.append(h('div', { class: 'listening', style: `left:${X(now()) + 4}px;right:8px` }, words(a)));
    for (const r of a.runs) dot(track, X(r.at), span, `b-${r.state}`, `${RUN[r.state]}, ${day(r.at)} at ${hm(r.at)}`, a, () => openAuto(a.name));
    if (!often) for (const t of a.due) {
      const el = dot(track, X(t), span, 'next', `Coming up, ${day(t)} at ${hm(t)}`, a, a.at === null ? () => openAuto(a.name) : null);
      if (el && a.at !== null) drag(el, a, t, span / len);
    }
    canvas.append(track);
    y += high + 10;
  }
  for (const r of rules) r.style.height = `${y - 46}px`;
  canvas.append(h('i', { class: 'rule now drawn', style: `left:${x0 + X(now())}px;top:66px;height:${y - 70}px` }), h('span', { class: 'tick now-tick drawn', style: `left:${x0 + X(now())}px;top:${y}px` }, `Now, ${hm(now())}`));
  canvas.style.height = `${y + 30}px`;
}
function dot(track, x, span, look, title, a, onclick) {
  if (x < 12 || x > span - 12) return null;
  const el = h('button', { type: 'button', class: `run ${look}`, style: `left:${x}px`, title, 'aria-label': `${a.name}: ${title}`, onclick });
  track.append(el);
  return el;
}
// A schedule runs in the time of its own computer, which may not be this browser's.
const apart = (a) => (board.zone || 0) - a.zone;
const minutes = (a, t) => { const d = new Date(t + a.zone * 60000); return d.getUTCHours() * 60 + d.getUTCMinutes(); };
const shown = (a, at) => { const m = (((at + apart(a)) % 1440) + 1440) % 1440; return `${pad((m / 60) | 0)}:${pad(m % 60)}`; };
const utc = (m) => `UTC${m < 0 ? '-' : '+'}${(Math.abs(m) / 60) | 0}${m % 60 ? `:${pad(Math.abs(m) % 60)}` : ''}`;
const words = (a) => (apart(a) ? `${cap(a.words)}, ${utc(a.zone)}` : cap(a.words));
async function retime(a, at) {
  await act(null, () => call('schedule', { op: 'cron', name: a.name, cron: `${at % 60} ${(at / 60) | 0} ${a.days}` }), `${short(a.name)} now runs at ${shown(a, at)}`);
}
function drag(el, a, t, scale) {
  el.addEventListener('keydown', (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openAuto(a.name); } });
  el.addEventListener('pointerdown', (d) => {
    if (d.button) return;
    d.preventDefault();
    moving = true;
    el.setPointerCapture(d.pointerId);
    const x = el.offsetLeft + 10, was = minutes(a, t);
    let to = was, moved = false;
    const tip = h('span', { class: 'tip' }, hm(t));
    el.append(tip);
    const move = (e) => {
      if (Math.abs(e.clientX - d.clientX) < 3 && !moved) return;
      moved = true;
      to = Math.max(0, Math.min(1425, Math.round((was + (e.clientX - d.clientX) / scale / 60000) / 15) * 15));
      el.style.left = `${x + (to - was) * 60000 * scale}px`;
      set(tip, shown(a, to));
    };
    el.addEventListener('pointermove', move);
    el.addEventListener('lostpointercapture', async () => {
      el.removeEventListener('pointermove', move);
      if (!moved || to === was) { moving = false; tip.remove(); layout(); if (!moved) openAuto(a.name); return; }
      await retime(a, to);
      moving = false;
      layout();
    }, { once: true });
  });
}

// --- Computers: the same cards, on the machine they run on --------------------------------------

function drawHosts(left, list) {
  const hosts = board.computers, gap = 22;
  const w = Math.max(300, Math.min(420, (innerWidth - left - 24 - gap * (hosts.length - 1)) / hosts.length));
  let high = 0;
  canvas.style.setProperty('--card-w', `${w - 28}px`);
  const at = new Map();
  hosts.forEach((host, i) => {
    const x = left + i * (w + gap), mine = list.filter((a) => a.host === host.id);
    let y = 84;
    const box = h('section', { class: `host drawn ${host.state}`, 'data-host': host.id, 'aria-label': host.id, style: `left:${x}px;width:${w}px` }, h('h2', {}, host.id), h('p', {}, host.state === 'offline' && host.seen ? `Last seen ${day(host.seen)} at ${hm(host.seen)}` : host.note));
    if (host.joined) box.append(sure('Remove', 'Press again to remove it', (b) => act(b, () => call('unpair', { label: host.id }), `${host.id} is removed. It can join again with fleetos login.`), 'ds-btn-ghost'));
    canvas.prepend(box);
    for (const a of mine) { at.set(a.id, { x: x + 14, y }); y += cards.get(a.id).el.offsetHeight + 8; }
    if (!mine.length) { box.append(h('p', { class: 'none' }, host.state === 'offline' ? 'Its agents show up when it connects.' : 'No agents to show.')); y += 40; }
    high = Math.max(high, y);
  });
  canvas.querySelectorAll('.host').forEach((b) => { b.style.height = `${high + 6}px`; });
  canvas.style.height = `${high + 14}px`;
  place(at);
}
function hostLines(hub) {
  const boxes = [...canvas.querySelectorAll('.host')].reverse().map((b) => [b.getBoundingClientRect(), !b.classList.contains('offline'), b.dataset.host]);
  let from = hub.right;
  for (const [b, up, id] of boxes) {
    line(id, from, b.top + 36, b.left, b.top + 36, up ? 'work' : 'planned');
    if (up) line(`${id}~`, from, b.top + 36, b.left, b.top + 36, 'flow');
    from = b.right;
  }
}

// --- Windows: moved, resized, compared ----------------------------------------------------------

const windows = new Map();
let layer = 20;
const topmost = (dir) => [...windows.values()].sort((a, b) => dir * (a.el.style.zIndex - b.el.style.zIndex))[0];
function closeWindow(key) {
  const w = windows.get(key);
  if (!w) return;
  w.closed?.();
  w.el.remove();
  windows.delete(key);
  draw();
}
// Beside the open windows while there is room right of "needs you", then a little lower each time.
function spot(width, n) {
  let left = innerWidth - width - 24;
  for (const w of windows.values()) { const b = w.el.getBoundingClientRect(); if (left < b.right) left = Math.min(left, b.left - width - 12); }
  return left > 376 ? [left, 76] : [Math.max(12, innerWidth - width - 24 - (n % 4) * 44), 76 + (n % 4) * 30];
}
function openWindow(key, title, note, width, height) {
  const old = windows.get(key);
  if (old) { old.el.style.zIndex = ++layer; old.el.focus(); return null; }
  if (windows.size >= 6) closeWindow(topmost(1).key);
  const w = { key, note: h('p', {}, note), body: h('div', { class: 'window-body' }) };
  const head = h('header', { class: 'window-head' }, h('div', {}, h('h2', {}, marked(title, short(title))), w.note), btn('Close', () => closeWindow(key), 'ds-btn-ghost'));
  w.el = h('section', { class: 'window', role: 'dialog', 'aria-label': title, tabindex: '-1' }, head, w.body);
  const [left, top] = spot(width, windows.size);
  w.el.style.cssText = `width:${width}px;height:${Math.min(height, innerHeight - 230)}px;left:${left}px;top:${top}px;z-index:${++layer}`;
  w.el.addEventListener('pointerdown', () => { if (w.el.style.zIndex !== String(layer)) w.el.style.zIndex = ++layer; });
  head.addEventListener('pointerdown', (d) => {
    if (d.target.closest('button') || phone()) return;
    const b = w.el.getBoundingClientRect();
    head.setPointerCapture(d.pointerId);
    const move = (e) => {
      w.el.style.left = `${Math.max(60 - b.width, Math.min(innerWidth - 60, b.left + e.clientX - d.clientX))}px`;
      w.el.style.top = `${Math.max(4, Math.min(innerHeight - 50, b.top + e.clientY - d.clientY))}px`;
    };
    head.addEventListener('pointermove', move);
    head.addEventListener('lostpointercapture', () => head.removeEventListener('pointermove', move), { once: true });
  });
  windows.set(key, w);
  $('windows').append(w.el);
  w.el.focus({ preventScroll: true });
  return w;
}
addEventListener('keydown', (e) => {
  // Esc belongs to the agent while its terminal is in use.
  if (e.key === 'Escape' && windows.size && !$('form').open && !e.target.closest?.('.term')) closeWindow(topmost(-1).key);
});
function tabs(w, names) {
  const bar = h('div', { class: 'ds-tabs', role: 'tablist' }, names.map((n) => h('button', { type: 'button', role: 'tab', class: 'ds-tab', onclick: () => w.show(n) }, n)));
  w.mark = (n) => { w.tab = n; for (const b of bar.children) b.setAttribute('aria-selected', String(b.textContent === n)); };
  w.body.before(bar);
}

// --- One agent's work ---------------------------------------------------------------------------

const STEPS = 40;
const VERB = { ran: 'Ran', wrote: 'Wrote', edited: 'Edited', read: 'Read', searched: 'Searched', web: 'Looked up', agent: 'Gave work to', used: 'Used', said: 'Said', steered: 'Was told', stalled: 'Got stuck', 'check ok': 'Check passed', 'check failed': 'Check failed', done: 'Finished', cancelled: 'Was stopped', failed: 'Failed', exited: 'Ended', schedule: 'Started by' };
function openAgent(a) {
  if (!a) return;
  if (!a.session) { openWork(a.id, a.task, a); return; }
  const w = openWindow(`agent:${a.id}`, a.id, `${a.who}. ${a.doing}.`, 440, 300);
  if (!w) return;
  w.body.append(h('p', { class: 'prose' }, 'You opened this session yourself, so FleetOS cannot show its steps. You can still tell it something: it reads it at its next step.'));
  foot(w, a.id, []);
  layout();
}
function foot(w, id, acts) {
  const input = h('input', { class: 'ds-input', placeholder: 'Tell it something', 'aria-label': `Tell ${id}`, autocomplete: 'off' });
  w.acts = h('div', { class: 'foot-acts' }, acts);
  const go = h('button', { type: 'submit', class: 'ds-btn ds-btn-sm ds-btn-primary' }, 'Send');
  w.foot = h('form', { class: 'window-foot', onsubmit: async (e) => {
    e.preventDefault();
    const text = input.value.trim();
    if (text && await act(go, () => post('/api/tell', { agent: id, text }))) input.value = '';
  } }, input, go, w.acts);
  w.el.append(w.foot);
}
function openWork(name, task, a) {
  const key = a ? `agent:${name}` : `task:${task}`;
  const w = openWindow(key, name, '', 480, 580);
  if (!w) return;
  w.task = task;
  tabs(w, ['Work', 'Changes', ...(a?.terminal ? ['Terminal'] : [])]);
  if (a) foot(w, name, []);
  const goal = h('div', { class: 'prose clamp' }), all = btn('Show all of it', () => { goal.classList.remove('clamp'); all.hidden = true; }, 'ds-btn-ghost');
  const says = h('div', { class: 'prose' }), saysTitle = h('h3', {}, 'What it says'), steps = h('ul', { class: 'steps' });
  const older = btn('', () => { w.whole = true; w.drawSteps(); }, 'ds-btn-ghost');
  const nothing = h('p', { class: 'prose' }, 'Nothing yet.');
  const page = h('div', {}, h('h3', {}, 'Task'), goal, all, saysTitle, says, h('h3', {}, 'What it did, latest first'), nothing, steps, older);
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
    if (!w.task) { prose(goal, 'It has no work yet. Tell it what to do.'); all.hidden = older.hidden = true; saysTitle.hidden = true; return; }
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
      box.replaceChildren(...(got.files.length ? got.files.flatMap((f) => [h('h3', {}, f.path), h('div', { class: 'diff' }, f.lines.map((l) => h('div', { class: l[0] === '+' ? 'add' : l[0] === '-' ? 'del' : l[0] === '@' ? 'at' : '' }, l || ' '))), f.more ? h('p', { class: 'more' }, `${f.more} more lines are not shown.`) : ''])
        : [h('p', { class: 'prose' }, got.why || 'No changes.')]).filter(Boolean));
    } catch (e) { box.replaceChildren(h('p', { class: 'prose' }, e.message)); }
  };
  w.show = (n) => {
    if (w.tab === 'Terminal' && n !== 'Terminal') w.closed?.();
    w.mark(n);
    w.body.classList.toggle('screen', n === 'Terminal');
    if (n === 'Work') { w.body.replaceChildren(page); w.load(); } else if (n === 'Changes') w.changes(); else terminal(w, name);
  };
  w.tick = () => {
    const live = by(name);
    if (a && live) set(w.note, `${live.word}${live.since ? ` for ${time(now() - live.since)}` : ''}. ${live.who}, in ${live.project}${on(at(name)[1])}${live.branch ? `, branch ${live.branch}` : ''}.`);
    else if (w.work) set(w.note, `${{ done: 'Finished', failed: 'Failed', cancelled: 'Stopped' }[w.work.state] || cap(w.work.state)}${w.work.took ? ` after ${time(w.work.took * 1000)}` : ''}.`);
  };
  w.draw = () => {
    w.tick();
    if (!a) return;
    const live = by(name);
    if (live && live.task !== w.task) { w.task = live.task; w.whole = false; if (w.tab === 'Work') w.load(); }
    const key = live ? `${live.state}/${live.running}/${live.ask?.request}` : 'gone';
    if (w.key2 === key) return;
    w.key2 = key;
    w.foot.classList.toggle('gone', !live);
    const acts = [];
    if (live?.running) acts.push(sure('Stop', 'Press again to stop it', (b) => act(b, () => call('cancel', { task: live.running, ...(live.remote ? { host: live.host } : {}) }), `${short(name)} was stopped`)));
    else if (live) {
      const n = board.needs.find((x) => x.agent === name && x.type === 'review');
      if (n) acts.push(btn('Accept', (e) => act(e.currentTarget, async () => { for (const t of n.tasks) await call('handle', { task: t }); }, 'Moved to History')));
      acts.push(sure('End it', 'Press again to end it', (b) => act(b, () => call('kill', { worker: name, ...(live.remote ? { host: live.host } : {}) }), `${short(name)} has ended`)));
    }
    if (live?.ask) acts.unshift(btn('Allow', (e) => act(e.currentTarget, () => call('approve', { request_id: live.ask.request, allow: true }), `${short(name)} may go on`)));
    w.acts.replaceChildren(...acts);
  };
  w.show('Work');
  draw();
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
  const over = (text) => { if (ended) return; ended = true; w.closed(); if (w.tab === 'Terminal') w.body.replaceChildren(h('p', { class: 'prose ended' }, text)); };
  ws.onmessage = (m) => {
    if (typeof m.data === 'string') { const got = JSON.parse(m.data); over(got.error || `${short(worker)} ended.`); return; }
    const data = new Uint8Array(m.data);
    if (data[0] === 0) term.write(data.subarray(1));
    // Another viewer set the screen's size: show it at that size, not garbled.
    else if (data[0] === 1 && data.length === 5) {
      const rows = (data[1] << 8) | data[2], cols = (data[3] << 8) | data[4];
      if (rows !== term.rows || cols !== term.cols) term.resize(cols, rows);
    }
  };
  ws.onclose = () => over('The connection to its terminal closed. It keeps running.');
  term.onData((d) => put(0, encoder.encode(d)));
  term.onBinary((d) => put(0, Uint8Array.from(d, (c) => c.charCodeAt(0))));
  const watch = new ResizeObserver(() => { fit.fit(); put(1, new Uint8Array([term.rows >> 8, term.rows & 255, term.cols >> 8, term.cols & 255])); });
  watch.observe(el);
  w.closed = () => { ended = true; w.closed = null; watch.disconnect(); ws.close(); term.dispose(); };
  term.focus();
}

// --- One automation -----------------------------------------------------------------------------

function openAuto(name) {
  const w = openWindow(`auto:${name}`, name, '', 460, 560);
  if (!w) return;
  const find = () => board.automations.find((x) => x.name === name);
  const time0 = h('input', { class: 'ds-input', 'aria-label': 'When it runs', autocomplete: 'off', spellcheck: 'false' });
  const change = h('button', { type: 'submit', class: 'ds-btn ds-btn-sm' }, 'Change');
  const error = h('p', { class: 'form-error' });
  const whenForm = h('form', { class: 'inline', onsubmit: async (e) => {
    e.preventDefault();
    set(error, '');
    change.disabled = true;
    try {
      await call('schedule', { op: 'cron', name, cron: time0.value });
      delete w.typed;
      toast(`${short(name)} is changed`);
      read();
    } catch (x) { set(error, cap(x.message.replace(/^"[^"]*": /, ''))); }
    change.disabled = false;
  } }, time0, change);
  time0.addEventListener('input', () => { w.typed = true; change.hidden = false; });
  const facts = h('dl', { class: 'facts' }), acts = h('div', { class: 'acts' }), runs = h('div');
  const does = h('p', { class: 'prose' });
  w.body.append(h('h3', {}, 'When'), whenForm, error, h('h3', {}, 'What it does'), does, facts, acts, h('h3', {}, 'Past runs'), runs);
  w.draw = () => {
    const a = find();
    if (!a) { closeWindow(w.key); return; }
    const sig = JSON.stringify([a.state, a.runs, a.words, a.text, a.failing]);
    if (w.sig === sig) return;
    w.sig = sig;
    set(w.note, a.state === 'proposed' ? `Proposed by ${a.by}` : a.state === 'on' ? (a.due[0] ? `On. Next ${day(a.due[0])} at ${hm(a.due[0])}` : 'On') : 'Paused');
    if (!w.typed) { time0.value = cap(a.words); change.hidden = true; }
    set(does, a.text);
    const fact = (k, v) => (v ? [h('dt', {}, k), h('dd', {}, v)] : []);
    facts.replaceChildren(...fact('Runs', a.who || a.does), ...fact('In', a.host ? `${a.cwd} on ${a.host}` : a.cwd), ...fact('Time', apart(a) ? `${utc(a.zone)}, the time of ${a.host || board.host}` : ''), ...fact('Check', a.check), ...fact('Why', a.why), ...fact('May do', { worktree: 'Work inside its folder. Anything else is refused.', auto: 'Most things. Risky ones are refused.', bypass: 'Everything, without asking' }[a.permissions] || a.permissions));
    const op = (o, done) => (b) => act(b.currentTarget || b, () => call('schedule', { op: o, name }), done);
    acts.replaceChildren(...(a.state === 'proposed' ? [btn('Turn on', op('approve', `${short(name)} is on`), 'ds-btn-primary'), btn('No', op('remove', `${short(name)} was refused`))]
      : [btn('Run now', op('run', `${short(name)} is running`), 'ds-btn-primary'), a.state === 'on' ? btn('Pause', op('off', `${short(name)} is paused`)) : btn('Turn on', op('on', `${short(name)} is on`)), sure('Remove', 'Press again to remove it', op('remove', `${short(name)} is removed`))]));
    runs.replaceChildren(...(a.runs.length ? a.runs.map((r) => row(`${cap(day(r.at))} at ${hm(r.at)}`, r.took ? `${RUN[r.state]}, ${time(r.took * 1000)}` : RUN[r.state], `t-${r.state}`, r.text, r.task && (() => openWork(`${short(name)}, ${day(r.at)} at ${hm(r.at)}`, r.task))))
      : [h('p', { class: 'prose' }, 'It has not run yet. Run now tries it.')]));
  };
  draw();
}

// --- History and usage --------------------------------------------------------------------------

const row = (name, state, tone, text, open) => h('article', { class: `row${open ? ' opens' : ''}`, ...(open ? pressable(open) : {}) },
  h('div', { class: 'row-top' }, h('b', {}, name), h('span', { class: tone }, state)), text ? h('p', {}, text) : '');
const EVENTS_KEPT = 300;
function openHistory() {
  const w = openWindow('history', 'History', 'What is finished, and everything that happened', 500, 580);
  if (!w) return;
  tabs(w, ['Work', 'Scripts', 'Events']);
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
    const items = w.tab === 'Work' ? board.history : board.scripts, sig = w.tab + JSON.stringify(items);
    if (w.sig === sig) return;
    w.sig = sig;
    const at = (ms) => `${day(ms)}, ${hm(ms)}`;
    list.replaceChildren(...(!items.length ? [h('p', { class: 'prose' }, w.tab === 'Work' ? 'Nothing is finished yet.' : 'No script has run yet.')]
      : w.tab === 'Work' ? items.map((t) => row(marked(t.agent, full(t.agent)), `${END[t.state][0]}, ${at(t.at)}`, END[t.state][1], t.goal, () => openWork(t.agent, t.task)))
        : items.map((s) => row(`Script of ${full(s.caller)}`, `${(END[s.state] || [cap(s.state)])[0]}, ${at(Date.parse(s.created_at))}`, (END[s.state] || [])[1] || '', s.error || s.result, () => openScript(s.id)))));
  };
  w.show('Work');
}
async function openScript(id) {
  const w = openWindow(`script:${id}`, 'Script', '', 520, 560);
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
  const w = openWindow('account', 'Account', board.me, 400, 260);
  if (!w) return;
  const out = (all) => async (e) => { if (await act(e.currentTarget || e, () => post('/api/logout', { all }), 'Signed out')) location.reload(); };
  w.body.append(h('p', { class: 'prose' }, 'This browser stays signed in for 30 days. Signing out closes what it has open; your agents go on.'),
    h('div', { class: 'acts' }, btn('Sign out', out(false), 'ds-btn-primary'), sure('Sign out everywhere', 'Press again to sign out everywhere', out(true))));
}
const amount = (n) => (n < 1000 ? String(n) : n < 999950 ? `${(n / 1000).toFixed(1)}k` : `${(n / 1e6).toFixed(1)}M`);
async function openUsage() {
  const w = openWindow('usage', 'Usage', 'The last 24 hours', 520, 520);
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
  // AgentOS has no tiers unless its owner names models for them: then a tier chooses nothing.
  const model = got.fields.find((f) => f.label === 'model');
  const untiered = got.fields.some((f) => f.label === 'kind' && f.value === 'agentos') && model && own(model) === "The tier's own";
  const field = (f) => {
    const id = `field-${f.label}`;
    let input;
    if (f.free) {
      input = h('input', { id, name: f.label, class: 'ds-input', autocomplete: 'off', spellcheck: 'false', placeholder: untiered ? 'The one its settings name' : own(f) });
      suggest(input, f.choices.filter((c) => c !== TIERS_OWN));
      input.value = f.value === TIERS_OWN ? '' : f.value;
    } else if (f.choices.length) {
      input = dropdown({ id, name: f.label }, f.choices.map((c) => ({ value: c, text: c === TIERS_OWN ? own(f) : f.label === 'kind' ? AGENTS[c][0] : cap(c), kind: f.label === 'kind' ? c : null })), f.value);
      // The kind decides which models and efforts the form offers.
      if (f.label === 'kind') input.addEventListener('change', () => showForm(kind, folder, host, values(), input.value));
    } else {
      input = h(['prompt', 'why'].includes(f.label) ? 'textarea' : 'input', { id, name: f.label, class: 'ds-input', autocomplete: 'off', spellcheck: 'false' });
      input.value = f.label === 'cwd' && folder ? folder : f.label === 'prompt' ? said.value : f.value;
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
      show(kind === 'schedule' ? 'week' : 'map');
      read();
    } catch (x) { set(error, x.message); }
    go.disabled = false;
  };
  if (!$('form').open) $('form').showModal();
}
