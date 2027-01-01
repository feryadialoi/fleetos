'use strict';
// The page of an agent (specs/conversation.md): its conversation, oldest first and at its end, the
// box that sends to it, and beside them what is known about it. The conversation is kept while
// the console is open, and grows in place: a selection, the scroll and half-typed text stay.

// --- What was said and done ---------------------------------------------------------------------

const talks = new Map(), TALKS = 12;

/** A conversation in its order. Words can be told of after the call that followed them: they stand before it. */
function inOrder(list) {
  const calls = new Map();
  for (const i of list) if (i.call?.call) calls.set(i.call.call, i.id);
  const at = (i) => { const c = i.said?.before && calls.get(i.said.before); return c && c < i.id ? c - 0.5 : i.id; };
  return list.sort((a, b) => at(a) - at(b) || a.id - b.id);
}

/** The conversation with `id` as far as it was read. `watch` is called after each change. */
function talkOf(id) {
  let d = talks.get(id);
  if (d) { talks.delete(id); talks.set(id, d); return d; }
  const items = new Map(), watchers = new Set();
  let from = null, busy = false, again = false;
  d = { id, list: [], more: false, loaded: false, error: '', watch(f) { watchers.add(f); return () => watchers.delete(f); } };
  const told = () => { for (const f of [...watchers]) f(); };
  const ask = (q) => api(`/api/talk?${new URLSearchParams({ agent: id, cwd: by(id)?.cwd || '', ...q })}`);
  function take(got) {
    for (const i of got.items) items.set(i.id, i);
    d.list = inOrder([...items.values()]);
    d.first = Math.min(...items.keys());
    d.newest = Math.max(0, ...items.keys());
  }
  /** Read what is new or changed; asked for meanwhile, it is read once more. */
  d.load = async () => {
    if (busy) { again = true; return; }
    busy = true;
    try {
      const got = await ask(from === null ? {} : { from });
      // More came than one answer holds, so what is between is not known here: begin again at the end.
      if (from === null || got.more) { items.clear(); d.more = got.more; }
      from = got.from ?? from;
      take(got);
      d.loaded = true;
      d.error = '';
    } catch (e) { d.error = e.message; }
    busy = false;
    told();
    if (again) { again = false; d.load(); }
  };
  /** Read what came before the first that is here. */
  d.earlier = async () => {
    const first = d.first;
    if (!d.list.length || !d.more) return;
    const got = await ask({ before: first });
    // It was begun again meanwhile.
    if (d.first !== first) return;
    d.more = got.more;
    take(got);
    told();
  };
  d.watched = () => watchers.size > 0;
  talks.set(id, d);
  for (const [k, old] of talks) if (talks.size > TALKS && !old.watched() && k !== id) talks.delete(k);
  return d;
}
/** What fleetosd told of: the conversations that are open are read on; the others when they are. */
function talksHeard(ids) {
  for (const d of talks.values()) if (d.watched() && (!ids || ids.includes(d.id))) d.load();
}

// --- The conversation ---------------------------------------------------------------------------

// Words longer than this are cut until the person asks for them.
const CLAMP = 700;
const whoSaid = (name) => (!name || name === 'human' ? 'You' : name.split(', ').map((n) => { const a = by(n); return a ? nameOf(a) : short(n); }).join(', '));

/** Words in a bubble, of the person or of an agent. */
function bubble(who, text, at, more) {
  const words = h('div', { class: 'prose' }), el = h('div', { class: `talk-say${who === 'You' ? ' mine' : ''}` }, h('small', {}, `${who}, ${hm(at)}`), words);
  const long = text.length > CLAMP && who === 'You';
  prose(words, long ? `${text.slice(0, CLAMP)}...` : text);
  if (long) { const all = btn('Show all of it', () => { prose(words, text); all.remove(); }); el.append(all); }
  if (more) el.append(more);
  return el;
}
/** The element of an item that never changes. */
function talkRow(i, agent, before, back_) {
  const line = (text, tone = '') => h('p', { class: `talk-note ${tone}` }, h('time', {}, hm(i.at)), h('span', {}, text));
  if (i.told) {
    const el = bubble(whoSaid(i.told.by), i.told.text, i.at, fileCards(i.told.files, agent));
    // Only a message of the person in a task has files that were kept (specs/rewind.md).
    return i.told.by === 'human' && i.task && back_ ? h('div', { class: 'talk-mine' }, el, back_(i)) : el;
  }
  if (i.said) return bubble(nameOf(by(agent) || { id: agent }), i.said.text, i.at);
  if (i.note) return line(i.note.text);
  if (i.check) {
    const out = i.check.text ? h('div', { class: 'call-detail' }, output(i.check.text)) : null;
    return h('div', { class: `call ${i.check.passed ? '' : 'bad'}` }, h('div', { class: 'call-top' }, h('span', { class: 'call-kind' }, 'Check'), h('b', {}, i.check.passed ? 'The check passed' : 'The check failed, so it goes on')), i.check.passed ? null : out);
  }
  if (i.page) {
    return h('button', { type: 'button', class: 'talk-page', onclick: () => goPage(i.page.id) }, h('i', { class: 'sign doc', 'aria-hidden': 'true' }), h('b', {}, i.page.title), h('small', {}, `A page it made, version ${i.page.version}. Open it to see it.`));
  }
  const { state, text } = i.end, said = text && text !== before;
  const word = { done: 'Finished', failed: 'It failed', cancelled: 'It was stopped' }[state] || cap(state);
  if (!said) return line(word, state === 'failed' ? 't-fail' : '');
  if (state === 'failed') return h('div', { class: 'talk-failed' }, h('b', {}, 'It failed'), h('div', { class: 'prose' }, text));
  return h('div', { class: 'talk-end' }, bubble(nameOf(by(agent) || { id: agent }), text, i.at), line(word));
}

/** What the agent knows nothing of any more, since the person went back: `[[from, to]]`, by ids. */
function goneFrom(list) {
  let gone = [];
  for (const { id, note } of list) {
    if (note?.gone) gone.push([note.gone, id]);
    else if (note?.undid) { const undid = [].concat(note.undid); gone = gone.filter(([from]) => !undid.includes(from)); }
  }
  return gone;
}

/** Draw the conversation `d` in `box`. `scroller()` is what scrolls around it, `back_` gives the way back to a message. */
function talkView(box, d, scroller, back_) {
  const earlier = btn('Show earlier', () => older()), list = h('div', { class: 'talk' }), none = h('p', { class: 'prose' });
  const dot = h('i', { 'aria-hidden': 'true' }), does = h('b'), since = h('span'), nowLine = h('div', { class: 'talk-now' }, dot, does, since);
  const why = h('p', { class: 'form-error', role: 'alert' });
  const below = h('button', { type: 'button', class: 'ds-btn ds-btn-sm talk-below', onclick: () => end(true) }, 'Show what is new');
  below.hidden = nowLine.hidden = true;
  box.replaceChildren(h('div', { class: 'talk-box' }, h('div', { class: 'talk-first' }, earlier), why, none, list, nowLine), h('div', { class: 'talk-over' }, below));
  const rows = new Map();
  let first = true, last = 0, atEnd = false;
  const near =() => { const s = scroller(); return s.scrollHeight - s.scrollTop - s.clientHeight < 60; };
  function end(press) {
    const s = scroller();
    s.scrollTop = s.scrollHeight;
    atEnd = true;
    below.hidden = true;
    if (press) s.focus?.({ preventScroll: true });
  }
  async function older() {
    earlier.disabled = true;
    set(why, '');
    const s = scroller(), from = s.scrollHeight - s.scrollTop;
    try {
      await d.earlier();
      // What was read stays where it is; the earlier part is above it.
      s.scrollTop = s.scrollHeight - from;
    } catch (e) { set(why, e.message); }
    earlier.disabled = false;
  }
  function draw() {
    const stay = first || near();
    const gone = goneFrom(d.list);
    let said = null, at = 0;
    for (const i of d.list) {
      let r = rows.get(i.id);
      if (!r) { r = i.call ? callCard(i) : { el: talkRow(i, d.id, said, back_) }; r.el.dataset.id = i.id; rows.set(i.id, r); }
      r.draw?.(i);
      r.el.classList.toggle('talk-gone', gone.some(([from, to]) => i.id >= from && i.id < to));
      r.el.classList.toggle('talk-gone-at', gone.some(([from]) => i.id === from));
      if (i.said) said = i.said.text; else if (i.end || i.told) said = null;
      if (list.children[at] !== r.el) list.insertBefore(r.el, list.children[at] || null);
      at++;
    }
    while (list.children.length > at) list.lastChild.remove();
    if (rows.size > at) { const have = new Set(d.list.map((i) => i.id)); for (const k of rows.keys()) if (!have.has(k)) rows.delete(k); }
    earlier.hidden = !d.more;
    set(why, d.error && `Could not read it. ${d.error}`);
    none.hidden = d.list.length > 0 || Boolean(d.error);
    set(none, !d.loaded ? 'Reading the conversation.' : by(d.id) ? 'Nothing was said yet. Tell it what to do.' : 'Nothing of it is kept here any more.');
    tick();
    const newest = d.newest || 0;
    if (stay) end(); else if (newest > last && !first) below.hidden = false;
    last = newest;
    if (d.loaded) first = false;
  }
  function tick() {
    // Also one its lead may answer: its request is shown here too.
    const a = by(d.id), asks = Boolean(a) && board.needs.some((n) => n.type === 'approval' && n.agent === a.id), works = a && (a.running || a.state === 'starting') && !asks;
    // A call that waits for the person stands in its request, and here once it is answered.
    for (const i of d.list) if (i.call) { const r = rows.get(i.id); if (r) r.el.hidden = asks && Boolean(i.call.asks); }
    nowLine.hidden = !works;
    if (works) { set(does, a.state === 'starting' ? 'Starting up' : doing(a) || 'Working'); set(since, a.since ? time(now() - a.since) : ''); }
    for (const i of d.list.slice(-40)) if (i.call?.state === 'running') rows.get(i.id)?.tick();
  }
  const scrolled = () => { atEnd = near(); if (atEnd) below.hidden = true; };
  const s = scroller();
  s.addEventListener('scroll', scrolled, { passive: true });
  // A phone that is turned, or its keyboard: who was at the end stays there.
  const resized = new ResizeObserver(() => { if (atEnd) end(); });
  resized.observe(s);
  const stop = d.watch(draw);
  draw();
  return {
    draw, tick, end,
    /** Show the item `seq`, or where `task` began, reading back as far as needed. */
    async find({ seq, task }) {
      const there = () => (seq ? d.first <= seq : d.list[0] && d.list.some((x) => x.task === task) && d.list[0].task !== task);
      first = false;
      while (d.more && !there()) await d.earlier();
      const i = seq ? d.list.find((x) => x.id === seq) || d.list.findLast((x) => x.id <= seq) || d.list[0] : d.list.find((x) => x.task === task), el = i && rows.get(i.id)?.el;
      if (!el) return;
      el.scrollIntoView({ block: 'center' });
      el.classList.add('talk-found');
      setTimeout(() => el.classList.remove('talk-found'), 2600);
    },
    /** It is scrolled to somewhere else than its end: stay there. */
    hold() { first = false; last = d.newest || 0; },
    close() { stop(); resized.disconnect(); s.removeEventListener('scroll', scrolled); },
  };
}

// --- The box that sends -------------------------------------------------------------------------

const draftKey = (id) => `fleetos-draft:${id}`;
/** What sending does to `a` now (R-002), said before it is sent. */
function sendingDoes(a) {
  const ask = board.needs.find((n) => n.agent === a.id && n.type === 'approval');
  if (ask) return ask.question ? 'It gets this as your answer, in place of yes or no.' : 'This denies the request, and tells it what to do instead.';
  if (a.session) return 'It reads this at its next step.';
  if (a.running) return 'It reads this at its next step.';
  if (a.state === 'starting') return 'It gets this as soon as it has started.';
  return 'It starts on this at once.';
}
/** The form that tells `id()` something. `sent()` is called once it was. */
function tellBox(id, sent) {
  const text = h('textarea', { class: 'ds-input', rows: '1', 'aria-label': 'Tell it something', placeholder: 'Tell it something' });
  const does = h('p', { class: 'hint' }), why = h('p', { class: 'form-error', role: 'alert' });
  const go = h('button', { type: 'submit', class: 'ds-btn ds-btn-primary ds-btn-sm send' }, 'Send');
  const stop = btn('Stop', () => halt());
  const model = h('span', { class: 'talk-model' });
  const files = filesBox();
  let busy = false, pick = null, had = '', stopping = null;

  async function send() {
    const to = id(), say = text.value.trim();
    if (busy) return;
    if (!say && !filesCount(files)) { text.focus(); return; }
    busy = go.disabled = true;
    set(why, '');
    try {
      const with_ = filesCount(files) ? { files: await filesOf(files, to) } : {};
      const got = await post('/api/tell', { agent: to, text: say, ...with_ });
      // What was typed while it was sent stays.
      if (text.value.trim() === say) text.value = '';
      filesClear(files);
      keep();
      if (by(to)?.session) toast(got.message || 'Sent');
      sent?.();
      read();
    } catch (e) { set(why, `It was not sent. ${e.message}`); }
    busy = go.disabled = false;
  }
  async function halt() {
    const a = by(id());
    if (!a?.running || stopping) return;
    stopping = a.running;
    draw();
    set(why, '');
    try { await call('cancel', { task: a.running, ...(a.remote ? { host: a.host } : {}) }); } catch (e) { stopping = null; set(why, `It was not stopped. ${e.message}`); }
    read();
  }
  const keep = () => { try { if (text.value) sessionStorage.setItem(draftKey(id()), text.value); else sessionStorage.removeItem(draftKey(id())); } catch { /* no room: it is still in the box */ } };
  text.value = sessionStorage.getItem(draftKey(id())) || '';
  text.addEventListener('input', keep);
  text.addEventListener('keydown', (e) => {
    // On a phone Enter makes a new line: there is the button.
    if (e.key !== 'Enter' || e.shiftKey || e.isComposing || matchMedia('(pointer: coarse)').matches) return;
    e.preventDefault();
    send();
  });
  const el = h('form', { class: 'tell talk-tell', onsubmit: (e) => { e.preventDefault(); send(); } }, does, text, why, h('div', { class: 'talk-acts' }, files, model, stop, go));
  filesConnect(files, el);

  async function change() {
    const a = by(id()), want = pick.model();
    if (!a || !want.model) { toast('Choose one model. This agent has no model for that choice.', true); put(a); return; }
    if (want.model === a.model && (want.effort || null) === (a.effort || null)) return;
    try {
      const got = await call('model', { worker: a.id, model: want.model, effort: want.effort });
      toast(got.now === false ? 'It changes after what it does now' : 'It uses that model from now on');
    } catch (e) { toast(e.message, true); put(a); }
    read();
  }
  const put = (a) => { if (a && pick) pick.put({ kind: kindOf(a.id), model: a.model, effort: a.effort }); };
  function draw() {
    const a = by(id());
    el.hidden = !a || Boolean(a.program);
    if (!a) return;
    set(does, sendingDoes(a));
    if (stopping && stopping !== a.running) stopping = null;
    stop.hidden = !a.running;
    stop.disabled = Boolean(stopping);
    set(stop, stopping ? 'Stopping' : 'Stop');
    if (a.session) return;
    const sig = JSON.stringify([a.model, a.effort]);
    if (!pick) {
      pick = agentPicker({ computer: () => (by(id())?.remote ? by(id()).host : ''), changed: change, kept: false, tabs: false });
      model.append(pick.button);
    }
    if (had !== sig) { had = sig; put(a); }
  }
  draw();
  return { el, draw, text, focus: () => text.focus(), say(t) { text.value = text.value ? `${text.value}\n${t}` : t; keep(); text.focus(); }, close: () => pick?.gone() };
}

// --- What is known about it ---------------------------------------------------------------------

/** The column beside the work (web-console R-036). */
function factsBox(id) {
  const list = h('dl'), acts = h('div', { class: 'acts' }), team = teamBox(id()), el = h('aside', { class: 'talk-facts', 'aria-label': 'About it' }, team.el, list, acts);
  let sig = '', key = '';
  function draw(d) {
    const a = by(id());
    team.draw();
    const over = a && by(a.under), changed_ = new Set((d?.list || []).flatMap((i) => (i.call?.kind === 'edit' ? [i.call.path || i.call.diff?.[0]?.path] : [])).filter(Boolean));
    const gave = over ? h('button', { type: 'button', class: 'ds-btn ds-btn-sm', onclick: () => select(over.id) }, nameOf(over)) : a && !a.session ? 'You' : null;
    const facts = [['Model', a && !a.session ? a.who : null], ['Agent', a?.session ? a.who : null], ['Folder', a?.cwd], ['Branch', a?.branch], ['Computer', a && board.computers.length > 1 ? pc(a.host) : null], ['Given by', gave],
      ['Changed', changed_.size ? `${d.more ? 'At least ' : ''}${count(changed_.size, 'file')}` : null], ['Name in FleetOS', id()]].filter(([, v]) => v);
    const now_ = JSON.stringify([facts.map(([k, v]) => [k, typeof v === 'string' ? v : over.id + nameOf(over)])]);
    if (now_ !== sig) { sig = now_; list.replaceChildren(...facts.flatMap(([k, v]) => [h('dt', {}, k), h('dd', {}, v)])); }
    const can = a && !a.session && !a.running, k = JSON.stringify([can, can && kidsOf(a.id).length > 0]);
    if (k === key) return;
    key = k;
    acts.replaceChildren(...(can ? [sure('Close this agent', kidsOf(a.id).length ? 'Press again: its workers close too' : 'Press again to close it', (b) => act(b, () => closeAgent(by(id())), 'It is closed. What it did is in History.'))] : []));
  }
  return { el, draw };
}

// --- The page -----------------------------------------------------------------------------------

/** What scrolls around the page of an agent. */
const scroller = () => $('pane');
const goPage = (id) => go({ view: 'pages', id });

/** The page of the agent `id`, also after it was closed. `at`: `{tab, seq}` to open it at. */
function openAgent(id, at = {}) {
  const a = by(id);
  if (a?.plan) { openPlan(a.plan); return; }
  const title = h('span', {}, a ? nameOf(a) : short(id)), w = openWindow(`agent:${id}`, marked(id, title), '');
  if (!w) return;
  w.el.classList.add('wide', 'talk-page-of');
  w.agent = id;
  const isSession = Boolean(a?.session), me = () => w.agent;
  const data = isSession ? null : talkOf(id);
  const need = needBox(() => board?.needs.find((n) => n.agent === w.agent && !n.plan && !n.schedule && n.type !== 'says') || board?.needs.find((n) => n.agent === w.agent && n.type === 'says'));
  const facts = factsBox(me), tell = tellBox(me, () => { if (w.tab === 'Conversation') w.view?.end?.(); else w.show('Conversation'); });
  const names = () => {
    const live = by(w.agent);
    const terminal = live?.terminal ? ['Terminal'] : [];
    return isSession ? ['About', ...terminal] : ['Conversation', 'Tool calls', 'Changes', ...agentTabs(w.agent), ...terminal, ...(slim() ? ['About'] : [])];
  };
  // With no room for a column beside the work, what is known about it is a tab.
  const slim = () => $('pane').clientWidth < 860;
  function placeFacts() {
    w.el.classList.toggle('slim', slim());
    const into = slim() && w.tab === 'About' ? w.body : cols;
    if (facts.el.parentNode !== into) into.append(facts.el);
  }
  const bar = h('div', { class: 'ds-tabs talk-tabs', role: 'tablist' }), top = h('div'), bottom = h('div');
  const main = h('div', { class: 'talk-main' }, bar, top, w.body, bottom, tell.el);
  const cols = h('div', { class: 'talk-cols' }, main, facts.el);
  w.el.append(cols);
  const room = new ResizeObserver(() => { if (slim() !== w.el.classList.contains('slim')) w.draw(); });
  room.observe($('pane'));
  let had = '';
  function tabsNow() {
    const list = names(), sig = list.join();
    if (sig !== had) {
      had = sig;
      const on = bar.contains(document.activeElement);
      bar.replaceChildren(...list.map((n) => h('button', { type: 'button', class: 'ds-tab', role: 'tab', 'data-tab': n, onclick: () => w.show(n) }, tabWord(n, w.agent))));
      if (on) bar.querySelector(`[data-tab="${w.tab}"]`)?.focus();
      if (w.tab && !list.includes(w.tab)) w.show(list[0]);
    }
    for (const b of bar.children) { b.setAttribute('aria-selected', String(b.dataset.tab === w.tab)); b.setAttribute('aria-checked', String(b.dataset.tab === w.tab)); b.tabIndex = b.dataset.tab === w.tab ? 0 : -1; set(b, tabWord(b.dataset.tab, w.agent)); }
  }
  bar.addEventListener('keydown', (e) => {
    const by_ = { ArrowRight: 1, ArrowLeft: -1 }[e.key], all = [...bar.children], i = all.indexOf(document.activeElement);
    if (!by_ || i < 0) return;
    e.preventDefault();
    const next = all[(i + by_ + all.length) % all.length];
    next.focus();
    next.click();
  });
  w.show = (n, from = {}) => {
    n = names().find((x) => slug(x) === slug(n)) || names()[0];
    w.view?.close?.();
    w.view = null;
    w.tab = n;
    tabsNow();
    const talk = n === 'Conversation';
    // What it asks is the last thing of the conversation, and the first of anything else.
    (talk ? bottom : top).append(need.el);
    w.body.classList.toggle('screen', n === 'Terminal');
    w.el.classList.toggle('with-terminal', n === 'Terminal');
    if (talk) {
      w.view = talkView(w.body, data, scroller, by(w.agent) ? (i) => rewindAt(i, { worker: w.agent, box: tell.text, done: () => { data.load(); read(); } }) : null);
      data.load().then(() => (from.seq || from.task) && w.view?.find?.(from)).catch((e) => toast(e.message, true));
    } else if (n === 'Tool calls') {
      const t = timeline(w.body, async (b) => { b.disabled = true; try { await data.earlier(); } catch (e) { toast(e.message, true); } b.disabled = false; });
      const draw_ = () => t.draw(data.list, data.more), stop = data.watch(draw_);
      w.view = { tick: t.tick, close: stop };
      draw_();
      data.load();
    } else if (n === 'Terminal') w.view = terminalView(w.body, w.agent);
    else if (n === 'About') { about(); } else w.view = agentTab(n, w.body, w.agent, tell) || null;
    if (!from.still) tabChanged(n);
    w.draw();
  };
  let said = '';
  function about() {
    const live = by(w.agent), sig = JSON.stringify([live?.terminal, live?.says, live?.resume, live?.state, w.agent]);
    if (w.tab !== 'About' || (said === sig && w.body.firstChild?.className === 'talk-about')) return;
    said = sig;
    w.body.replaceChildren(h('div', { class: 'talk-about' }, live && isSession ? aboutSession(live) : []));
  }
  w.tick = () => {
    const live = by(w.agent);
    if (live) {
      const state = live.state === 'turn' ? `Your turn. It stopped ${ago(now() - live.since)}` : stateOf(live);
      set(w.note, `${state}. In ${live.project}${board.computers.length > 1 ? ` on ${pc(live.host)}` : ''}.`);
    } else set(w.note, board ? 'It is closed. This is what was said and done.' : '');
    // A request comes at the end of the conversation: whoever is there sees all of it.
    const s = scroller(), end = w.tab === 'Conversation' && s.scrollHeight - s.scrollTop - s.clientHeight < 60;
    need.draw();
    if (end) s.scrollTop = s.scrollHeight;
    w.view?.tick?.();
  };
  w.draw = () => {
    // A held session has another name once it registered.
    const today = nowOf(w.agent);
    if (today !== w.agent) { w.agent = today; w.view?.close?.(); if (w.tab) w.show(w.tab, { still: true }); return; }
    const live = by(w.agent);
    if (live) set(title, nameOf(live));
    tabsNow();
    w.tick();
    facts.draw(data);
    tell.draw();
    about();
    placeFacts();
  };
  w.heard = (got) => { if (data && !data.watched() && got.talks?.includes(w.agent)) data.load(); w.view?.heard?.(got); };
  w.closed = () => { room.disconnect(); w.view?.close?.(); tell.close(); };
  w.show(at.tab || names()[0], { seq: at.seq, task: at.task, still: true });
}

/** More tabs of a worker, of the other parts of the console: `{ word, has(id), open(box, id, tell) }`. */
const AGENT_TABS = {
  // A website the agent works on, on its own computer, to point in (specs/browser.md).
  Browser: {
    has: (id) => Boolean(by(id)),
    open(box, id) {
      const el = h('div');
      box.replaceChildren(el);
      return browserView(el, id, { say: async (text, pictures) => {
        const files = filesBox();
        filesAdd(files, pictures.map((p) => new File([Uint8Array.from(atob(p.data), (c) => c.charCodeAt(0))], p.name, { type: p.type })));
        const got = await post('/api/tell', { agent: id, text, files: await filesOf(files, id) });
        toast(got.message || 'Sent');
        read();
      } });
    },
  },
};
const agentTabs = (id) => Object.keys(AGENT_TABS).filter((n) => AGENT_TABS[n].has?.(id) ?? true);
const tabWord = (n, id) => AGENT_TABS[n]?.word?.(id) || n;
const agentTab = (n, box, id, tell) => (n === 'Changes' ? changesView(box, id, tell) : AGENT_TABS[n].open(box, id, tell));

// --- A session that ended, which can go on here (R-006) ------------------------------------------

function openEnded(id) {
  const find = () => board?.ended?.find((s) => s.id === id), s = find();
  if (!s) return;
  const w = openWindow(id, [mark(s.kind, s.remote ? s.host : ''), s.title || `Session in ${s.project}`], '');
  if (!w) return;
  set(w.note, `It ended in its own terminal ${ago(now() - s.ended)}. ${s.who}, in ${s.cwd}${board.computers.length > 1 ? ` on ${pc(s.host)}` : ''}.`);
  const why = h('p', { class: 'form-error', role: 'alert' });
  const go = btn('Continue it here', async () => {
    go.disabled = true;
    set(why, '');
    try {
      const got = await call('resume', { kind: s.kind, cwd: s.cwd, session: s.session_id, ...(s.remote ? { host: s.host } : {}) });
      await read();
      const name = s.remote ? `${got.name}@${s.host}` : got.name;
      select(name);
    } catch (e) { set(why, e.message); go.disabled = false; }
  }, 'ds-btn-primary');
  w.body.append(h('p', { class: 'prose' }, 'FleetOS starts it again with everything it knows, and its conversation shows up here from then on. What was said before stays in the agent and is not shown.'), h('div', { class: 'acts' }, go), why);
  // It was opened again in its terminal, or goes on already.
  w.draw = () => { const is = find(); go.hidden = !is; if (!is && !go.disabled) set(w.note, 'It is open again, so it is in the list.'); };
}
