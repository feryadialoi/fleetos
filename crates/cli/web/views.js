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
const sheets = () => [...windows.values()].filter((w) => w.sheet);
function closeWindow(key) {
  const w = windows.get(key);
  if (!w) return;
  if (!w.sheet) { go({ view: place.view }, { auto: true }); return; }
  w.closed?.();
  w.sheet.remove();
  windows.delete(key);
  if (w.from?.isConnected) w.from.focus({ preventScroll: true });
  // The sheet of an automation has an address of its own: closing it is going back from it.
  if (place.view === 'week' && place.id && key === `auto:${place.id}`) leave(); else draw();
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
const openRun = (a, r) => (r.task ? openAt({ task: r.task, host: a.host || '' }) : go({ view: 'week', id: a.name }));

const weekHead = h('div', { class: 'head' }, h('div', {}, h('h2', {}, 'Automations'), h('p', {}, 'Work that starts by itself, at a time or when something happens.')),
  h('button', { type: 'button', class: 'ds-btn ds-btn-primary', onclick: () => { select('new'); compose.timed(); } }, 'New automation'));
const weekBox = h('div', { class: 'scroll' });
$('week').append(h('div', { class: 'wrap' }, weekHead, weekBox));
const PAST = 2, AHEAD = 4, FEW_A_DAY = 3;
// So many coming times are sent at most: after the last of them there may be more.
const DUE_SENT = 24;

function drawWeek() {
  if (!board) return;
  const autos = board.automations, today = dayNo(now()), open = (a, change) => go({ view: 'week', id: a.name }, { at: { change } });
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
    cells.push(h('button', { type: 'button', class: 'nm', onclick: () => open(a) }, h('b', {}, short(a.name)), word && h('span', { class: `state ${a.failing ? 't-fail' : word === 'Paused' ? '' : 't-wait'}` }, word),
      h('small', { class: 'two-lines' }, gist(a.text)), h('small', {}, `${whenSaid(a)}${place ? `, ${place}` : ''}`)));
    const soon = a.due.find((t) => t > now()), last = a.due.length >= DUE_SENT ? dayNo(a.due.at(-1), a.zone) - dayNo(now(), a.zone) : Infinity;
    for (const d of days) {
      const on = (t) => dayNo(t, a.zone) - dayNo(now(), a.zone) === d;
      const runs = a.runs.filter((r) => on(r.at)).sort((x, y) => x.at - y.at), due = a.due.filter(on);
      const pills = [];
      if (runs.length > FEW_A_DAY) {
        const bad = runs.filter((r) => r.state === 'fail').length;
        pills.push(pill(bad ? 'fail' : '', `${runs.length} runs`, bad ? `${bad} failed` : 'Went well', () => open(a)));
      } else pills.push(...runs.map((r) => pill(r.state, hm(r.at, a.zone), RUN[r.state], () => openRun(a, r))));
      if (d > last) pills.push(pill('next', whenSaid(a), 'Goes on', () => open(a)));
      else if (due.length > FEW_A_DAY) pills.push(pill('next', `${due.length}${d === last ? ' or more' : ''}`, 'Coming', () => open(a)));
      else pills.push(...due.map((t) => pill('next', hm(t, a.zone), 'Coming', () => open(a, true))));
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

// --- A session that only its own window shows ----------------------------------------------------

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
  const names = ['Work', 'Plans', 'Scripts', 'Events'];
  tabs(w, names);
  const list = h('div');
  const eventRow = (pieces) => h('div', { class: 'event' }, pieces.map(([text, color]) => (color.startsWith('#') ? h('span', { style: `color:${color}` }, text) : h('span', { class: `e-${color}` }, text))));
  const pane = $('pane'), toEnd = () => { pane.scrollTop = pane.scrollHeight; };
  w.heard = ({ events }) => {
    if (w.tab !== 'Events' || !w.feed) return;
    const end = pane.scrollTop + pane.clientHeight > pane.scrollHeight - 30;
    for (const e of events || []) w.feed.append(eventRow(e));
    while (w.feed.children.length > EVENTS_KEPT) w.feed.firstChild.remove();
    if (end && !selected()) toEnd();
  };
  w.show = async (tab, still = false) => {
    const n = names.find((x) => slug(x) === slug(tab)) || names[0];
    w.mark(n);
    if (!still) tabChanged(n);
    w.sig = '';
    if (n !== 'Events') { w.body.replaceChildren(list); w.draw(); return; }
    w.feed = h('div', { class: 'feed' });
    w.body.replaceChildren(w.feed);
    try {
      const got = await api('/api/events');
      w.feed.replaceChildren(...got.events.slice(-EVENTS_KEPT).map(eventRow));
      if (!got.events.length) w.feed.append(h('p', { class: 'prose' }, 'Nothing happened since this page started.'));
      toEnd();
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
      : w.tab === 'Work' ? items.map((t) => row(marked(t.agent, full(t.agent)), `${END[t.state][0]}, ${at(t.at)}`, END[t.state][1], gist(t.goal), () => openAt({ worker: t.agent, task: t.task })))
        : w.tab === 'Plans' ? items.map((p) => row(p.name, at(p.ended), '', `${gist(p.goal)}${p.branch ? `. Branch ${p.branch}` : ''}`, p.branch && (() => openPlanChanges(p.id))))
          : items.map((s) => row(`Script of ${full(s.caller)}`, `${(END[s.state] || [cap(s.state)])[0]}, ${at(Date.parse(s.created_at))}`, (END[s.state] || [])[1] || '', s.error || s.result, () => openScript(s.id)))));
  };
  w.show(place.tab || names[0], true);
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
    const all = h('pre', { class: 'stats', hidden: true }, got.text), word = () => `${all.hidden ? 'Show' : 'Hide'} waiting times, approvals and more`;
    const more = btn(word(), () => { all.hidden = !all.hidden; set(more, word()); more.setAttribute('aria-expanded', String(!all.hidden)); });
    w.body.append(h('p', { class: 'big' }, `${amount(u.tokens)} tokens`), h('p', { class: 'sub' }, u.workers.length ? 'Read and written by your workers, cached ones included.' : 'No worker finished a turn in the last 24 hours.'),
      ...u.workers.slice(0, 12).map((x) => { const i = h('i', { style: `width:${(x.tokens / most) * 100}%` }); const r = row(marked(x.worker, full(x.worker)), amount(x.tokens), ''); r.append(h('div', { class: 'meter' }, i)); return r; }),
      h('div', { class: 'acts' }, more), all);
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
