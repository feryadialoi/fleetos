'use strict';
// What a tool call did, drawn by what it is (specs/conversation.md R-010 to R-013): changed lines, a
// command and its output, what was read or found; and all calls of a piece of work on one line of time.

const CALL_KINDS = { read: 'Read', edit: 'Changed', run: 'Ran', find: 'Searched', web: 'Looked up', code: 'Script', other: 'Used' };
// What is longer than this is shown from its start, with a button for the rest.
const LONG = 60;

/** How long something took: "under 1 s", "12 s", "2 min 5 s", "1 h 4 min". */
function took(ms) {
  const s = Math.round(ms / 1000);
  if (ms < 1000) return 'under 1 s';
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${(s / 60) | 0} min${s % 60 ? ` ${s % 60} s` : ''}`;
  return `${(s / 3600) | 0} h${((s % 3600) / 60) | 0 ? ` ${((s % 3600) / 60) | 0} min` : ''}`;
}
const bytes = (n) => (n < 1024 ? `${n} bytes` : n < 1048576 ? `${Math.round(n / 1024)} KB` : `${(n / 1048576).toFixed(1)} MB`);

/** The time covered by `spans` (`[from, to]`): what two of them share counts once. */
function covered(spans) {
  let sum = 0, to = -Infinity;
  for (const [a, b] of [...spans].sort((x, y) => x[0] - y[0])) {
    if (b <= to) continue;
    sum += b - Math.max(a, to);
    to = b;
  }
  return sum;
}

/** How many lines a call added and removed. */
function changed(call) {
  let add = 0, del = 0;
  for (const f of call.diff || []) for (const l of f.lines) { if (l[0] === '+') add++; else if (l[0] === '-') del++; }
  return { add, del };
}

/** `lines` of a change. `note`, when given, is called with the element and place of each line. */
function diffLines(lines, note) {
  const tone = { '+': 'add', '-': 'del', '@': 'at' };
  const line = (l, i) => { const el = h('div', { class: tone[l[0]] || '' }, l || ' '); note?.(el, i); return el; };
  const box = h('div', { class: 'diff' }, lines.slice(0, LONG).map(line)), left = lines.length - LONG;
  if (left <= 0) return [box];
  const rest = btn(`Show ${count(left, 'more line')}`, () => { box.append(...lines.slice(LONG).map((l, i) => line(l, i + LONG))); rest.remove(); });
  return [box, h('div', { class: 'call-rest' }, rest)];
}

/** Text of a tool, from its start when it is long. */
function output(text) {
  const lines = text.replace(/\n+$/, '').split('\n'), box = h('pre', {}, lines.slice(0, LONG).join('\n')), left = lines.length - LONG;
  if (left <= 0) return [box];
  const rest = btn(`Show ${count(left, 'more line')}`, () => { box.textContent = lines.join('\n'); rest.remove(); });
  return [box, h('div', { class: 'call-rest' }, rest)];
}

/** What came of a call, in one look. */
function glance(call) {
  const word = (text, tone = '') => h('span', { class: tone }, text);
  if (call.asks) return [word('Waits for an answer', 't-wait')];
  const out = [];
  if (call.tests) {
    const { passed, failed, of } = call.tests, n = passed + failed;
    const bar = h('span', { class: 'call-score', 'aria-hidden': 'true' }, h('i', { style: `width:${n ? (100 * passed) / n : 0}%` }));
    out.push(...(n ? [bar] : []), failed ? word(`${failed} of ${count(n, of)} failed`, 't-fail') : word(`${count(passed, of)} passed`, 't-ready'));
  }
  const { add, del } = changed(call);
  if (add) out.push(word(`${count(add, 'line')} added`, 't-ready'));
  if (del) out.push(word(`${count(del, 'line')} removed`, 't-fail'));
  if (call.found) out.push(word(`${count(call.found.places, 'place')} in ${count(call.found.files, 'file')}`));
  if (call.inner) out.push(word(`Made ${count(call.inner, 'call')}`));
  if (call.lines) out.push(word(`Lines ${call.lines[0]} to ${call.lines[1]}`));
  if (call.state === 'failed' && !call.tests?.failed) out.push(word('Failed', 't-fail'));
  return out;
}

/** Everything a call has to show. */
function callDetail(call) {
  const out = [], small = (t) => h('small', {}, t);
  if (call.command) out.push(h('code', {}, call.command));
  else if (call.input && call.input !== '{}') out.push(h('code', {}, call.input));
  for (const f of call.diff || []) {
    if (call.diff.length > 1) out.push(small(f.path));
    out.push(...diffLines(f.lines));
    if (f.more) out.push(small(`${count(f.more, 'more line')} changed. They are in Changes.`));
  }
  if (call.found) {
    out.push(h('div', { class: 'call-found' }, call.found.list.map((f) => h('div', {}, h('span', {}, f.path), h('b', {}, String(f.n))))));
    if (call.found.files > call.found.list.length) out.push(small(`And ${count(call.found.files - call.found.list.length, 'more file')}.`));
  } else if (call.text) {
    out.push(...output(call.text));
  }
  if (call.left_out) out.push(small(`${bytes(call.left_out)} from its middle were not kept, of ${bytes(call.size)}.`));
  if (!out.length && call.state === 'ok') out.push(small(call.text === null ? 'What it gave is not kept any more.' : 'It gave nothing back.'));
  if (!out.length && call.state === 'unknown') out.push(small('What came of it was not told.'));
  return out;
}

/** The card of a tool call. It stays while the call goes on: `draw(item)` changes what changed. */
function callCard(item) {
  const kind = h('span', { class: 'call-kind' }), title = h('b'), look = h('span', { class: 'call-look' }), file = h('small', { class: 'call-file' });
  const when = h('time'), long = h('span'), how = h('span', { class: 'call-how' }), detail = h('div', { class: 'call-detail' });
  const toggle = btn('Show', () => { c.choice = !open(); fill(); });
  const c = { el: h('div', { class: 'call' }, h('div', { class: 'call-top' }, kind, title, toggle), h('div', { class: 'call-glance' }, when, long, look, how), file, detail), item, choice: null };
  // Changes and failures are what one wants to see (R-011).
  const open = () => c.choice ?? Boolean(c.item.call.diff?.length || c.item.call.state === 'failed');
  const has = ({ call }) => call.state !== 'running' || call.command || (call.input && call.input !== '{}');
  let drawn = '';
  function fill() {
    const is = open() && has(c.item), sig = is ? JSON.stringify(c.item.call) : '';
    toggle.hidden = !has(c.item);
    set(toggle, is ? 'Hide' : 'Show');
    toggle.setAttribute('aria-expanded', String(is));
    toggle.setAttribute('aria-label', `${is ? 'Hide' : 'Show'} what came of: ${c.item.call.title}`);
    detail.hidden = !is;
    if (sig === drawn) return;
    drawn = sig;
    detail.replaceChildren(...(is ? callDetail(c.item.call) : []));
  }
  c.tick = () => {
    const { call, at: from } = c.item;
    set(long, call.state === 'running' && !call.asks ? `Runs for ${took(Math.max(1000, now() - from))}` : call.took_ms !== undefined && call.took_ms !== null ? took(call.took_ms) : '');
  };
  let sig = '';
  c.draw = (it) => {
    c.item = it;
    const { call } = it, s = JSON.stringify(it);
    c.tick();
    if (s === sig) return;
    sig = s;
    c.el.dataset.kind = call.kind;
    c.el.classList.toggle('bad', call.state === 'failed' || Boolean(call.tests?.failed));
    c.el.classList.toggle('now', call.state === 'running');
    set(kind, CALL_KINDS[call.kind] || CALL_KINDS.other);
    set(title, call.title || call.tool);
    set(when, hm(it.at));
    look.replaceChildren(...glance(call));
    set(how, call.how || '');
    const path = call.path && call.path !== call.title ? call.path : '';
    set(file, path);
    file.hidden = !path;
    fill();
  };
  c.draw(item);
  return c;
}

// --- All calls on one line of time (R-013) ------------------------------------------------------

/** What the calls of one task took, by kind: the numbers above the line of time. */
function timeOf(calls, from, to) {
  const spans = (list) => list.map((i) => [i.at, i.call.state === 'running' ? to : i.at + (i.call.took_ms || 0)]);
  const kinds = {};
  for (const i of calls) (kinds[i.call.kind] ||= []).push(i);
  return { whole: to - from, tools: covered(spans(calls)), kinds: Object.entries(kinds).map(([kind, list]) => ({ kind, n: list.length, ms: covered(spans(list)) })) };
}

/** The calls of the work in `items` (a conversation), each task on a line of its own, the latest first.
 * `draw(items, more)` keeps the cards that are there; `earlier` loads what came before. */
function timeline(box, earlier) {
  const tasks = h('div', { class: 'time-tasks' }), none = h('p', { class: 'prose' }, 'It used no tool yet.');
  const older = btn('Show earlier work', () => earlier(older));
  const root = h('div', {}, none, tasks, h('div', { class: 'acts' }, older));
  box.replaceChildren(root);
  const kept = new Map();

  function work(key) {
    const title = h('h3'), sum = h('p', { class: 'hint' }), split = h('div', { class: 'time-split', 'aria-hidden': 'true' }), legend = h('div', { class: 'time-legend' }), lanes = h('div', { class: 'time-lanes' });
    const w = { el: h('section', { class: 'time-work' }, title, sum, split, legend, lanes), lanes: new Map() };
    w.draw = (items) => {
      const calls = items.filter((i) => i.call), from = items[0].at;
      const open = calls.some((i) => i.call.state === 'running');
      const to = Math.max(from + 1, open ? now() : 0, ...items.map((i) => i.at + (i.call?.took_ms || 0)));
      const t = timeOf(calls, from, to), asked = items.find((i) => i.told);
      set(title, asked ? gist(asked.told.text) : 'Earlier part of this work');
      const rest = Math.round((100 * (t.whole - t.tools)) / t.whole);
      set(sum, `${count(calls.length, 'tool call')} in ${took(t.whole)}. Tools ran for ${took(t.tools)} of it; ${rest}% of the time no tool ran.`);
      const sig = JSON.stringify(t.kinds);
      if (w.sig !== sig) {
        w.sig = sig;
        split.replaceChildren(...t.kinds.map((k) => h('i', { 'data-kind': k.kind, style: `flex:${Math.max(1, k.ms)}` })));
        legend.replaceChildren(...t.kinds.map((k) => h('span', {}, h('i', { 'data-kind': k.kind }), `${CALL_KINDS[k.kind]} ${k.n === 1 ? 'once' : `${k.n} times`}, ${took(k.ms)}`)));
      }
      calls.forEach((i, n) => {
        let l = w.lanes.get(i.id);
        if (!l) {
          const bar = h('i'), card = callCard(i);
          card.choice = false;
          l = { bar, card, el: h('div', { class: 'time-lane' }, h('div', { class: 'time-track', 'aria-hidden': 'true' }, bar), card.el) };
          w.lanes.set(i.id, l);
        }
        l.card.draw(i);
        const end = i.call.state === 'running' ? to : i.at + (i.call.took_ms || 0);
        l.bar.dataset.kind = i.call.kind;
        l.bar.classList.toggle('bad', i.call.state === 'failed');
        l.bar.style.left = `min(${(100 * (i.at - from)) / (to - from)}%, 100% - 5px)`;
        l.bar.style.width = `max(5px, ${(100 * (end - i.at)) / (to - from)}%)`;
        if (lanes.children[n] !== l.el) lanes.insertBefore(l.el, lanes.children[n] || null);
      });
    };
    kept.set(key, w);
    return w;
  }

  let last = [], open = false;
  const api = {
    draw(items, more) {
      last = items;
      const by = new Map();
      for (const i of items) { const k = i.task || ''; if (!by.has(k)) by.set(k, []); by.get(k).push(i); }
      const list = [...by].filter(([, its]) => its.some((i) => i.call)).reverse();
      list.forEach(([key, its], n) => {
        const w = kept.get(key) || work(key);
        w.draw(its);
        if (tasks.children[n] !== w.el) tasks.insertBefore(w.el, tasks.children[n] || null);
      });
      none.hidden = list.length > 0;
      older.hidden = !more;
      open = items.some((i) => i.call?.state === 'running');
    },
    tick() { if (open) api.draw(last, !older.hidden); },
  };
  return api;
}
