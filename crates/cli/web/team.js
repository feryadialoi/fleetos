'use strict';
// The list of the work (specs/web-console.md R-006 and R-022): what needs you, teams with their
// workers under them, and the rest. Rows are kept and changed in place, never rebuilt as a whole.

const opened = new Set(), listRows = new Map();

/** Make the children of `parent` those of `models`: `{ key, make, draw, kids }`. Elements are kept by key. */
function sync(parent, models, seen) {
  models.forEach((m, i) => {
    let c = listRows.get(m.key);
    if (!c) listRows.set(m.key, c = m.make());
    seen.add(m.key);
    m.draw?.(c);
    if (parent.children[i] !== c.el) parent.insertBefore(c.el, parent.children[i] || null);
    if (m.kids) sync(c.box, m.kids, seen);
  });
  while (parent.children.length > models.length) parent.lastChild.remove();
}

const heading = (text) => ({ key: `h:${text}`, make: () => ({ el: h('h2', {}, text) }) });
/** One row: a mark, a name, its state, and a line of what is going on. */
function item(key, { kind, host, title, word = '', tone = '', sub = '', open, chosen: is }) {
  return {
    key,
    make: () => {
      const c = { mark: h('span', { class: 'row-mark' }), title: h('b'), word: h('span'), sub: h('small') };
      c.el = h('button', { type: 'button', class: 'item-row', onclick: () => c.open() }, c.mark, c.title, c.word, c.sub);
      return c;
    },
    draw: (c) => {
      c.open = open;
      if (c.kind !== kind) { c.kind = kind; c.mark.replaceChildren(...(kind && !['plan', 'auto', 'pc'].includes(kind) ? [mark(kind, host)] : [h('i', { class: `sign ${kind}`, 'aria-hidden': 'true' })])); }
      set(c.title, title);
      set(c.word, word);
      c.word.className = `state t-${tone}`;
      set(c.sub, sub);
      c.el.setAttribute('aria-current', String(Boolean(is)));
    },
  };
}
/** A line that opens and closes what is under it. */
const fold = (key, closed, open) => ({
  key: `f:${key}`,
  make: () => { const c = {}; c.el = h('button', { type: 'button', class: 'fold', onclick: () => { if (!opened.delete(key)) opened.add(key); drawList(); } }); return c; },
  draw: (c) => { set(c.el, opened.has(key) ? open : closed); c.el.setAttribute('aria-expanded', String(opened.has(key))); },
});
/** `row` with `kids` hanging under it. */
const tree = (key, row, kids) => ({
  key: `t:${key}`,
  make: () => { const c = { box: h('div', { class: 'branch' }) }; c.el = c.box; return c; },
  kids: [row, { key: `k:${key}`, make: () => { const c = { box: h('div', { class: 'kids' }) }; c.el = c.box; return c; },
    kids: kids.map((k) => ({ key: `kid:${k.key}`, make: () => { const c = { box: h('div', { class: 'kid' }) }; c.el = c.box; return c; }, kids: [k] })) }],
});

const kidsOf = (id) => board.agents.filter((a) => (a.under || null) === id);
const count = (n, one) => `${n} ${one}${n === 1 ? '' : 's'}`;
// The first line of a report, as plain words; the whole of it is on its page.
const gist = (text) => (text || '').split('\n').map((l) => l.replace(/^\s*(?:#+|[-*])\s+/, '').replace(/[`*]/g, '').trim()).find(Boolean) || '';
/** What `a` does now. A planner's own words are those of its long instructions. */
const doing = (a) => (planOf((a.under || '').slice(5))?.planner === a.id ? 'Reads the project and writes the steps' : gist(a.doing));
/** A plan by its name, who works on a step by the step, anybody else by their own. */
const nameOf = (a) => (a.plan ? a.title : planOf((a.under || '').slice(5))?.steps.find((s) => s.worker === a.id)?.title || short(a.id));
/** State and time in words: "Working, 4m". */
/** Its question is in the list of what needs you, so both places say the same. */
const asksYou = (a) => ['asks', 'wait'].includes(a.state) && needing().some((n) => n.type === 'approval' && n.agent === a.id);
const toneOf = (a) => (a.word === 'Finished' ? 'over' : asksYou(a) ? 'wait' : cls(a.state));
const ago = (ms) => (ms < 6e4 ? 'just now' : ms < 36e5 ? `${(ms / 6e4) | 0}m ago` : ms < 1728e5 ? `${(ms / 36e5) | 0}h ago` : `${(ms / 864e5) | 0} days ago`);
/** A session in words: how long it works, or when it last did (R-030). */
const sessionState = (a) => (a.program && a.state !== 'turn' ? `${a.word}, ${time(now() - a.since)}` : a.state === 'working' ? `Working, ${time(now() - a.since)}` : kidsOf(a.id).some(busy) ? 'Waits for its worker' : a.since ? ago(now() - a.since) : a.opened ? `Opened ${ago(now() - a.opened)}` : 'Open');
const stateOf = (a) => a.session ? (asksYou(a) ? 'Asks you' : sessionState(a)) : `${asksYou(a) ? 'Asks you' : a.word}${a.since && !a.plan && !['idle', 'open'].includes(a.state) ? `, ${time(now() - a.since)}` : ''}`;
const idle = (a) => a.state === 'idle';
// Failed work an agent gave is that agent's to look at; the person's own is in what needs them.
const busy = (a) => !['idle', 'open', 'turn', 'fail'].includes(a.state) || kidsOf(a.id).some(busy);
/** Where a session is: its folder says little when it is the home folder. */
const placed = (a) => [a.project && a.project !== 'home' && a.title && `in ${a.project}`, board.computers.length > 1 && `on ${pc(a.host)}`].filter(Boolean).join(', ');

function agentRow(a) {
  const kids = kidsOf(a.id), leads = kids.length ? `Leads ${count(kids.length, 'worker')}. ` : '';
  const sub = a.plan ? `Plan${on(a.remote && a.host)}. ${a.doing}` : a.session ? cap(placed(a))
    : idle(a) && a.back ? gist(a.back) : doing(a);
  return item(a.id, { kind: a.plan ? 'plan' : kindOf(a.id), host: at(a.id)[1], title: nameOf(a), word: stateOf(a), tone: toneOf(a), sub: leads && !a.session && !a.plan ? leads + sub : sub, chosen: chosen === a.id, open: () => select(a.id) });
}
function branch(a) {
  const kids = kidsOf(a.id);
  if (!kids.length) return agentRow(a);
  // Those that are over are closed, but never what is chosen.
  const over = kids.filter((k) => !busy(k)), hide = over.filter((k) => k.id !== chosen), key = `over:${a.id}`;
  const shown = opened.has(key) ? kids : kids.filter((k) => !hide.includes(k));
  const s = hide.length === 1 ? '' : 's', bad = hide.filter((k) => k.state === 'fail').length;
  const what = (hide.every((k) => k.word === 'Finished') ? `finished worker${s}` : `worker${s} with nothing to do`) + (bad ? `, ${bad} failed` : '');
  return tree(a.id, agentRow(a), [...shown.map((k) => branch(k)), ...(hide.length ? [fold(key, `Show ${hide.length} ${what}`, `Hide ${what}`)] : [])]);
}

// Joined computers whose work the page cannot show now, in a sentence; '' when there are none.
function away() {
  const names = board.computers.filter((c) => c.away).map((c) => pc(c.id));
  if (!names.length) return '';
  const one = names.length === 1;
  return `${names.join(' and ')} ${one ? 'is' : 'are'} not reachable now, so ${one ? 'its' : 'their'} work is not shown.`;
}
const note = (text) => ({ key: 'note', make: () => ({ el: h('p', { class: 'list-note' }) }), draw: (c) => set(c.el, text) });

function needRow(n) {
  const [word, tone] = NEED[n.type], [, host] = at(n.agent), to = placeOf(n);
  const sub = n.type === 'approval' ? (n.question ? n.full : `Wants to run ${n.text}`) : n.type === 'proposed' ? `${cap(n.text)}. ${n.why}` : n.type === 'connect' ? `Waits for ${n.repo} on GitHub` : gist(n.text) || n.goal;
  return item(`need:${n.id}`, { kind: n.plan ? 'plan' : n.schedule ? 'auto' : kindOf(n.agent) || 'plan', host, title: n.plan ? at(n.agent)[0] : short(n.agent), word: n.type === 'approval' ? 'Asks you' : word, tone, sub: `${sub}${host && !by(n.agent) ? `, on ${pc(host)}` : ''}`, chosen: chosen === to, open: () => select(to) });
}

/** Agents that can be closed with nothing lost: nothing to do, nobody under them, no work to look at. */
const spare = (list) => list.filter((a) => idle(a) && !a.session && !a.plan && !kidsOf(a.id).length && !board.needs.some((n) => n.agent === a.id));
const closeAgent = (a) => call('kill', { worker: a.id, ...(a.remote ? { host: a.host } : {}) });
const closeAll = (list) => async (b) => { await act(b, async () => { for (const a of list()) await closeAgent(a); }, 'They are closed. What they did is in History.'); };

const sideWork = h('div', { class: 'list' }), sideHosts = h('div', { class: 'list' });
const newWork = h('button', { type: 'button', class: 'ds-btn ds-btn-primary new-work', onclick: () => select('new') }, 'New work');
const listBox = h('div');
sideWork.append(newWork, listBox);
$('side').append(sideWork, sideHosts);

let closing = null;
function drawList() {
  sideWork.hidden = false;
  sideHosts.hidden = true;
  newWork.setAttribute('aria-current', String(chosen === 'new'));
  const seen = new Set();
  const models = trouble ? [heading('No connection'), note(trouble)] : !board ? [note('Reading what your agents do.')] : listModels();
  sync(listBox, models, seen);
  for (const key of listRows.keys()) if (!seen.has(key)) listRows.delete(key);
}
// A session that ended its turn longer ago than this is quiet: nobody is waiting for its answer.
const TURN_FOR = 12 * 36e5;
/** The agents with nobody above them, by what they mean to the person (R-006). */
function sorted() {
  const latest = (a) => Math.max(a.since || 0, ...kidsOf(a.id).filter(busy).map((k) => k.since || 0));
  const roots = kidsOf(null).sort((a, b) => latest(b) - latest(a) || (b.opened || 0) - (a.opened || 0));
  const working = roots.filter(busy), rest = roots.filter((a) => !busy(a));
  const turn = rest.filter((a) => a.state === 'turn' && now() - a.since < TURN_FOR);
  return { working, turn, sessions: rest.filter((a) => a.session && !turn.includes(a)), others: rest.filter((a) => !a.session) };
}
/** What the page opens on: what works now, else what waits for the person. */
function firstPlace() {
  const { working, turn } = sorted(), need = needing()[0];
  return working[0]?.id || (need && placeOf(need)) || turn[0]?.id || 'new';
}
function listModels() {
  const list = needing(), told = new Set(list.map(placeOf)), out = [];
  const { working, turn, sessions, others } = sorted();
  const plans = board.plans.filter((p) => p.state === 'stopped');
  const at = working.filter((a) => kidsOf(a.id).length || a.plan || !told.has(a.id));
  if (list.length) out.push(heading('Needs you'), ...list.map(needRow));
  if (at.length) out.push(heading('Working now'), ...at.map((a) => branch(a)));
  if (turn.length) out.push(heading('Your turn'), ...turn.map((a) => branch(a)));
  if (plans.length) out.push(heading('Stopped plans'), ...plans.map((p) => item(`plan:${p.id}`, { kind: 'plan', title: p.name, word: 'Stopped', sub: gist(p.goal), chosen: chosen === `plan:${p.id}`, open: () => select(`plan:${p.id}`) })));
  const group = (key, all, one, many) => {
    if (!all.length) return;
    // What is chosen stays in sight, also a worker of one that is folded away.
    const shown = opened.has(key) ? all : all.filter((a) => a.id === chosen || kidsOf(a.id).some((k) => k.id === chosen));
    out.push(...shown.map((a) => branch(a)), fold(key, `Show ${all.length === 1 ? one : `${all.length} ${many}`}`, `Hide ${all.length === 1 ? one : many}`));
  };
  const quiet = others.filter((a) => !told.has(a.id));
  if (sessions.length || quiet.length) out.push(heading('Quiet'));
  const old = opened.has('sessions') ? board.computers.filter((c) => c.nameless && sessions.some((a) => a.host === c.id)) : [];
  if (old.length) out.push(note(`The sessions on ${old.map((c) => pc(c.id)).join(' and ')} get their names once FleetOS is updated there: run fleetos update.`));
  group('sessions', sessions, 'one session', 'sessions');
  group('waiting', quiet, 'one idle agent', 'idle agents');
  if (opened.has('waiting') && spare(quiet).length > 1) out.push({ key: 'close-all', make: () => { closing = sure('', 'Press again to close them', closeAll(() => spare(kidsOf(null))), 'ds-btn-ghost close-all'); return { el: closing }; }, draw: () => { if (!closing.dataset.sure) set(closing, `Close all ${spare(quiet).length}`); } });
  if (!out.length) out.push(note(away() || 'No agents yet. Say what you want done, and an agent starts on it and shows up here.'));
  else if (away()) out.push(note(away()));
  return out;
}

// --- The page of a lead ---------------------------------------------------------------------------

/** Who works for `id`: what each was asked, and what came back (R-023). */
function teamBox(id) {
  const box = h('div', { class: 'hands' }), acts = h('div', { class: 'acts' }), title = h('h3', {}, 'Its workers');
  const el = h('section', { class: 'team-page' }, title, box, acts), kept = new Map();
  const close = sure('', 'Press again to close them', closeAll(() => spare(kidsOf(id))), '');
  acts.append(close);
  return { el, draw() {
    const kids = board ? kidsOf(id) : [];
    el.hidden = !kids.length;
    kids.forEach((a, i) => {
      let c = kept.get(a.id);
      if (!c) {
        c = { word: h('span'), asked: h('span'), back: h('span'), how: h('em'), backRow: null };
        c.backRow = h('small', {}, c.how, c.back);
        c.el = h('div', { class: 'kid' }, h('button', { type: 'button', class: 'hand', onclick: () => select(a.id) }, h('span', { class: 'row-mark' }, mark(kindOf(a.id), at(a.id)[1])), h('b', {}, nameOf(a)), c.word, h('small', {}, h('em', {}, 'Asked'), c.asked), c.backRow));
        kept.set(a.id, c);
      }
      c.word.className = `state t-${toneOf(a)}`;
      set(c.word, stateOf(a));
      set(c.asked, gist(a.title) || 'Nothing yet');
      set(c.how, a.back ? 'Came back' : 'Now');
      set(c.back, a.back ? gist(a.back) : gist(a.doing));
      c.backRow.hidden = !a.back && !a.title;
      if (box.children[i] !== c.el) box.insertBefore(c.el, box.children[i] || null);
    });
    for (const [k, c] of kept) if (!kids.some((a) => a.id === k)) { c.el.remove(); kept.delete(k); }
    const n = spare(kids).length;
    acts.hidden = !n;
    if (!close.dataset.sure) set(close, `Close ${n === 1 ? 'the finished worker' : `${n} finished workers`}`);
  } };
}
