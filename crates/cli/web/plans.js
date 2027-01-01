'use strict';
// Plans (specs/plans.md): each open plan drawn as its steps, the ones that need others right of
// them (or under them, where there is no room), with a line from each. Panels and step cards are
// kept and changed in place, never rebuilt as a whole.

const NS = 'http://www.w3.org/2000/svg';
const planOf = (id) => board?.plans.find((p) => p.id === id);
const PLAN = {
  planning: ['Planning', 'working'], failed: ['No plan yet', 'fail'], ready: ['Ready to start', 'wait'], running: ['Working', 'working'],
  stuck: ['Stuck', 'fail'], stopped: ['Stopped', ''], done: ['Done', 'ready'],
};
const STEP = {
  waiting: ['Waiting', ''], working: ['Working', 'working'], merging: ['Bringing it in', 'working'], done: ['Done', 'ready'],
  failed: ['Failed', 'fail'], stopped: ['Stopped', ''], skipped: ['Skipped', ''],
};
const isOver = (s) => s.state === 'done' || s.state === 'skipped';
const planCall = (p, op, more = {}) => call('plan', { op, plan: p.id, ...more });

/** How far each step is from the start: the longest way to it. */
function levels(steps) {
  const by = new Map(steps.map((s) => [s.id, s])), at = new Map();
  const of = (s) => {
    if (!at.has(s.id)) { at.set(s.id, 0); at.set(s.id, Math.max(-1, ...s.after.map((a) => (by.has(a) ? of(by.get(a)) : -1))) + 1); }
    return at.get(s.id);
  };
  const out = [];
  for (const s of steps) (out[of(s)] ||= []).push(s);
  return out;
}

/** The page of a plan. */
function openPlan(id) {
  const w = openWindow(`plan:${id}`, null, '');
  if (!w) return;
  w.el.classList.add('wide');
  const x = newPanel();
  w.body.append(x.el);
  w.draw = w.tick = () => { const p = planOf(id); if (p) drawPlan(x, p); else closeWindow(w.key); };
  w.draw();
}
addEventListener('resize', () => { if (board) windows.get('pane')?.draw?.(); });

function newPanel() {
  const x = { head: h('div', { class: 'plan-head' }), talk: h('div'), graph: h('div', { class: 'graph' }), end: h('div'), steps: new Map(), sig: '' };
  x.lines = document.createElementNS(NS, 'svg');
  x.lines.setAttribute('class', 'graph-lines');
  x.lines.setAttribute('aria-hidden', 'true');
  x.graph.append(x.lines);
  x.el = h('section', { class: 'plan', tabindex: '-1' }, x.head, x.talk, x.graph, x.end);
  return x;
}

function drawPlan(x, p) {
  const sig = JSON.stringify([p.name, p.goal, p.state, p.note, p.branch, p.left_out, p.steps.map((s) => s.state)]);
  if (x.sig !== sig) {
    x.sig = sig;
    x.el.dataset.state = p.state;
    x.el.setAttribute('aria-label', `Plan ${p.name}`);
    planHead(x, p);
    planEnd(x, p);
  }
  if (x.talking && !['ready', 'failed'].includes(p.state)) { x.talking = false; x.talk.replaceChildren(); }
  drawSteps(x, p);
}

function planHead(x, p) {
  const [word, tone] = PLAN[p.state], done = p.steps.filter(isOver).length;
  const place = `${p.who}, in ${p.project}${p.host || board.computers.length > 1 ? ` on ${pc(p.host)}` : ''}`;
  const how = p.steps.length && !['ready', 'planning'].includes(p.state) ? `${done} of ${count(p.steps.length, 'step')} done. ` : p.state === 'ready' ? `${count(p.steps.length, 'step')}. ` : '';
  const go = (op, label, done0, look = '') => btn(label, (e) => act(e.currentTarget, () => planCall(p, op), done0), look);
  const remove = sure('Remove', 'Press again to remove it', (b) => act(b, () => planCall(p, 'remove'), `${p.name} is removed`), 'ds-btn-ghost');
  const words = btn('Change in words', () => talk(x, p));
  const acts = {
    planning: p.planner ? [sure('Stop planning', 'Press again to stop it', (b) => act(b, () => call('kill', { worker: p.planner }), 'Planning was stopped'))] : [],
    failed: [go('revise', 'Try again', 'An agent plans it again', 'ds-btn-primary'), words, remove],
    ready: [go('start', 'Start', `${p.name} has started`, 'ds-btn-primary'), words, btn('Add a step', () => openStep(p.id, null)), remove],
    running: [sure('Stop', 'Press again to stop it', (b) => act(b, () => planCall(p, 'stop'), `${p.name} is stopped`))],
    stuck: [go('go_on', 'Try the failed steps again', `${p.name} goes on`, 'ds-btn-primary'), remove],
    stopped: [go('go_on', 'Go on', `${p.name} goes on`, 'ds-btn-primary'), remove],
    done: [btn('Accept', (e) => act(e.currentTarget, () => call('handle', { plan: p.id }), p.branch ? `Accepted. Its branch stays: ${p.branch}` : 'Accepted'), 'ds-btn-primary')],
  }[p.state];
  if (p.state === 'done' && p.branch) acts.unshift(btn('Show the changes', () => openPlanChanges(p.id)));
  const said = [];
  if (p.state === 'planning') said.push('An agent reads the project and proposes the steps. Nothing starts before you say so.');
  if (p.note) said.push(cap(p.note));
  if (p.left_out && ['ready', 'running'].includes(p.state)) said.push(`${count(p.left_out, 'file')} in ${p.project} ${p.left_out === 1 ? 'is' : 'are'} not committed, so the agents do not see ${p.left_out === 1 ? 'that change' : 'those changes'}.`);
  x.head.replaceChildren(h('div', { class: 'plan-top' }, h('h2', {}, p.name), h('span', { class: `agent-state t-${tone}` }, word)),
    h('p', { class: 'plan-goal' }, p.goal), h('p', { class: 'plan-who' }, `${how}${cap(place)}.`), ...said.map((t) => h('p', { class: p.note === t || cap(p.note || '') === t ? 'plan-said t-fail' : 'plan-said' }, t)),
    h('div', { class: 'acts' }, acts));
}

/** Where a done plan's work is, and how to take it. */
function planEnd(x, p) {
  if (p.state !== 'done') { x.end.replaceChildren(); return; }
  if (!p.branch) { x.end.replaceChildren(h('p', { class: 'plan-said' }, `This folder has no git, so the work is in ${p.cwd} itself.`)); return; }
  const line = `git merge ${p.branch}`;
  x.end.replaceChildren(h('div', { class: 'take' }, h('p', {}, `The work is on its own branch. To take it, run this in ${p.cwd}${on(p.host)}:`),
    h('div', { class: 'take-line' }, h('code', {}, line), btn('Copy', async (e) => { const b = e.currentTarget; try { await navigator.clipboard.writeText(line); set(b, 'Copied'); setTimeout(() => set(b, 'Copy'), 2000); } catch { toast('The browser did not allow copying. Select the line instead.', true); } }))));
}

function talk(x, p) {
  if (x.talking) { x.talk.querySelector('textarea').focus(); return; }
  x.talking = true;
  const close = () => { x.talking = false; x.talk.replaceChildren(); };
  const text = h('textarea', { class: 'ds-input', rows: '3', 'aria-label': 'What to change', placeholder: 'Such as: do the tests first, and leave the login page alone' });
  const go = btn('Plan it again', async () => {
    if (!text.value.trim()) { text.focus(); return; }
    if (await act(go, () => planCall(p, 'revise', { text: text.value.trim() }), 'An agent changes the plan')) close();
  }, 'ds-btn-primary');
  x.talk.replaceChildren(h('div', { class: 'plan-talk' }, text, h('div', { class: 'acts' }, go, btn('Back', close, 'ds-btn-ghost'))));
  text.focus();
}

// --- The steps of a plan ------------------------------------------------------------------------

const STEP_W = 224, STEP_GAP = 52;
function drawSteps(x, p) {
  const cols = levels(p.steps), room = x.el.clientWidth;
  x.graph.hidden = !p.steps.length;
  // Side by side where they fit, else from top to bottom.
  const across = !phone() && cols.length * (STEP_W + STEP_GAP) - STEP_GAP <= room;
  x.graph.classList.toggle('across', across);
  x.graph.classList.toggle('to-read', p.state === 'ready');
  const ids = new Set(p.steps.map((s) => s.id));
  for (const [id, c] of x.steps) if (!ids.has(id)) { c.el.remove(); x.steps.delete(id); }
  const want = cols.map((steps, i) => {
    const col = x.graph.querySelectorAll('.graph-col')[i] || x.graph.appendChild(h('div', { class: 'graph-col' }));
    steps.forEach((s, j) => { const el = stepCard(x, p, s); if (col.children[j] !== el) col.insertBefore(el, col.children[j] || null); });
    return col;
  });
  x.graph.querySelectorAll('.graph-col').forEach((c) => { if (!want.includes(c)) c.remove(); });
  drawStepLines(x, p, across);
}
function stepCard(x, p, s) {
  let c = x.steps.get(s.id);
  if (!c) {
    c = { title: h('b'), state: h('span'), doing: h('p', { class: 'agent-doing' }), who: h('p', { class: 'agent-who' }), acts: h('div', { class: 'acts' }) };
    c.el = h('article', { class: 'step', ...pressable(() => openStep(p.id, s.id)) }, h('div', { class: 'agent-top' }, c.title, c.state), c.doing, c.who, c.acts);
    x.steps.set(s.id, c);
  }
  const before = p.state === 'ready', [word, tone] = STEP[s.state], live = s.state === 'working' && by(s.worker);
  const asks = live && live.state === 'wait';
  c.el.dataset.state = asks ? 'wait' : tone;
  set(c.title, s.title);
  c.state.className = `agent-state t-${asks ? 'wait' : tone}`;
  set(c.state, before ? '' : asks ? 'Needs you' : word);
  set(c.doing, live ? live.doing : s.state === 'failed' || s.state === 'stopped' ? s.note || '' : before ? s.prompt : s.state === 'done' ? gist(s.report) : '');
  const names = s.after.map((a) => p.steps.find((o) => o.id === a)?.title).filter(Boolean);
  const from = s.started && (s.ended || (s.state === 'working' && now()));
  set(c.who, [phone() && names.length && s.state === 'waiting' ? `After ${names.join(' and ')}` : '', s.who === p.who && !live ? '' : s.who, from && s.state !== 'waiting' ? time(from - s.started) : '', before && s.check ? 'With a check' : ''].filter(Boolean).join(', '));
  c.el.setAttribute('aria-label', `${s.title}. ${before ? '' : `${word}. `}${names.length ? `After ${names.join(' and ')}.` : ''}`);
  const can = ['failed', 'stopped'].includes(s.state) && ['running', 'stuck', 'stopped'].includes(p.state);
  if (c.can !== can) {
    c.can = can;
    const op = (o, done) => (e) => { e.stopPropagation(); act(e.currentTarget, () => planCall(p, o, { step: s.id }), done); };
    c.acts.replaceChildren(...(can ? [btn('Try again', op('retry', `${s.title}: tried again`)), btn('Skip', op('skip', `${s.title}: skipped`), 'ds-btn-ghost')] : []));
  }
  return c.el;
}
function drawStepLines(x, p, across) {
  if (phone()) { x.lines.replaceChildren(); return; }
  const box = x.graph.getBoundingClientRect(), at = (id) => { const b = x.steps.get(id).el.getBoundingClientRect(); return { l: b.left - box.left, t: b.top - box.top, r: b.right - box.left, b: b.bottom - box.top }; };
  const out = [];
  // One that also waits through another step needs no line of its own.
  const through = (id, a, seen = new Set()) => !seen.has(id) && (seen.add(id), (p.steps.find((o) => o.id === id)?.after || []).some((b) => b === a || through(b, a, seen)));
  for (const s of p.steps) for (const a of s.after.filter((x) => !s.after.some((o) => o !== x && through(o, x)))) {
    const from = p.steps.find((o) => o.id === a);
    if (!from) continue;
    const f = at(a), t = at(s.id);
    const fx = (f.l + f.r) / 2, fy = (f.t + f.b) / 2, tx = (t.l + t.r) / 2, ty = (t.t + t.b) / 2;
    const d = across ? `M${f.r} ${fy} C${(f.r + t.l) / 2} ${fy} ${(f.r + t.l) / 2} ${ty} ${t.l} ${ty}` : `M${fx} ${f.b} C${fx} ${(f.b + t.t) / 2} ${tx} ${(f.b + t.t) / 2} ${tx} ${t.t}`;
    const look = s.state === 'working' ? 'work' : isOver(from) && isOver(s) ? 'ready' : '';
    out.push([d, look]);
    if (look === 'work') out.push([d, 'flow']);
  }
  const sig = JSON.stringify(out);
  if (x.drawn === sig) return;
  x.drawn = sig;
  x.lines.replaceChildren(...out.map(([d, look]) => { const e = document.createElementNS(NS, 'path'); e.setAttribute('d', d); if (look) e.setAttribute('class', look); return e; }));
}

// --- One step: changed before the start, looked at after it ---------------------------------------

/** The step `id` of a plan, or a new one with no `id`. */
function openStep(plan, id) {
  const p = planOf(plan), s = p?.steps.find((x) => x.id === id);
  if (!p || (id && !s)) return;
  if (p.state === 'ready') editStep(p, s);
  else readStep(p, s);
}
function readStep(p, s) {
  const w = openWindow(`step:${p.id}/${s.id}`, s.title, '');
  if (!w) return;
  const box = h('div');
  w.body.append(box);
  w.draw = () => {
    const now0 = planOf(p.id), st = now0?.steps.find((x) => x.id === s.id);
    if (!st) { closeWindow(w.key); return; }
    set(w.note, `${STEP[st.state][0]}. ${st.who}, in the plan ${now0.name}.`);
    const sig = JSON.stringify(st);
    if (w.sig === sig || w.writing) return;
    w.sig = sig;
    const again = ['failed', 'stopped'].includes(st.state) && ['running', 'stuck', 'stopped'].includes(now0.state);
    const word = h('textarea', { class: 'ds-input', rows: '2', 'aria-label': 'What to do differently', placeholder: 'What to do differently, if anything', oninput: () => { w.writing = word.value !== ''; } });
    const retry = (e) => act(e.currentTarget, () => planCall(p, 'retry', { step: s.id, text: word.value.trim() || null }), `${s.title}: tried again`).then((ok) => { if (ok) { w.writing = false; w.sig = ''; draw(); } });
    box.replaceChildren(...[
      st.note && [h('h3', {}, st.state === 'failed' ? 'Why it failed' : 'How it ended'), h('div', { class: 'prose' }, st.note)],
      again && [word, h('div', { class: 'acts' }, btn('Try again', retry, 'ds-btn-primary'), btn('Skip it', (e) => act(e.currentTarget, () => planCall(p, 'skip', { step: s.id }), `${s.title}: skipped`)))],
      st.report && [h('h3', {}, 'What it reported'), reported(st.report)],
      [h('div', { class: 'acts' }, st.task && btn('Show its work', () => openAt({ worker: st.worker, task: st.task })), st.commit && btn('Show its changes', () => openPlanChanges(p.id, s.id)))],
      [h('h3', {}, 'What it was asked'), h('div', { class: 'prose' }, st.prompt)],
      st.check && [h('h3', {}, 'What must pass'), h('div', { class: 'diff' }, h('div', {}, st.check))],
    ].filter(Boolean).flat().filter(Boolean));
  };
  w.draw();
}
function reported(text) { const el = h('div', { class: 'prose' }); prose(el, text); return el; }

function editStep(p, s) {
  const w = openWindow(`step:${p.id}/${s ? s.id : 'new'}`, s ? s.title : 'New step', `Of the plan ${p.name}. Nothing has started yet.`);
  if (!w) return;
  const others = p.steps.filter((o) => o !== s);
  // One that waits for this step already cannot be waited for.
  const needsThis = (o, seen = new Set()) => Boolean(s) && !seen.has(o.id) && (seen.add(o.id), o.after.some((a) => a === s.id || needsThis(p.steps.find((q) => q.id === a) || { after: [] }, seen)));
  const title = h('input', { id: 'step-title', class: 'ds-input', autocomplete: 'off' }), work = h('textarea', { id: 'step-work', class: 'ds-input', rows: '7' }), check = h('input', { id: 'step-check', class: 'ds-input', autocomplete: 'off', spellcheck: 'false', placeholder: 'Such as: npm test' });
  title.value = s?.title || ''; work.value = s?.prompt || ''; check.value = s?.check || '';
  const kinds = [...new Set([...offered(at(p.id)[1]), p.kind, s?.kind].filter(Boolean))];
  const kind = dropdown({ 'aria-label': 'Agent' }, [{ value: '', text: `${agentName(p.kind)}, as the plan`, kind: p.kind, host: at(p.id)[1] }, ...kinds.filter((k) => k !== p.kind || s?.kind === k).map((k) => ({ value: k, text: agentName(k), kind: k, host: at(p.id)[1] }))], s?.kind || '');
  const tier = dropdown({ 'aria-label': 'Strength' }, [{ value: '', text: p.model ? `${p.model}, as the plan` : 'As the plan' }, ...TIERS.map(([v, t, d]) => ({ value: v, text: t, sub: d }))], s?.tier || '');
  const waits = others.map((o) => { const c = h('input', { type: 'checkbox', disabled: needsThis(o) }); c.checked = s?.after.includes(o.id) || false; return [o, c]; });
  const error = h('p', { class: 'form-error' });
  const save = async (steps, done, b) => {
    set(error, '');
    b.disabled = true;
    try { await planCall(p, 'change', { steps }); toast(done); closeWindow(w.key); read(); } catch (e) { set(error, cap(e.message)); b.disabled = false; }
  };
  const go = h('button', { type: 'submit', class: 'ds-btn ds-btn-primary' }, s ? 'Save' : 'Add it');
  const field = (label, id, el, note) => h('div', { class: 'field' }, h('label', { for: id }, label), el, note && h('p', {}, note));
  w.body.append(h('form', { class: 'step-form', onsubmit: (e) => {
    e.preventDefault();
    const now0 = planOf(p.id);
    if (!now0) return;
    const free = () => { let n = now0.steps.length + 1; while (now0.steps.some((x) => x.id === String(n))) n++; return String(n); };
    const next = { ...(s || {}), id: s?.id || free(), title: title.value, prompt: work.value, check: check.value || null, kind: kind.value || null, tier: tier.value || null, after: waits.filter(([, c]) => c.checked).map(([o]) => o.id) };
    if (next.kind !== (s?.kind || null) || next.tier !== (s?.tier || null)) { next.model = null; next.effort = null; }
    save(s ? now0.steps.map((x) => (x.id === s.id ? next : x)) : [...now0.steps, next], s ? 'Saved' : 'Added', go);
  } }, field('Title', 'step-title', title), field('What to do', 'step-work', work),
  h('div', { class: 'two' }, h('div', { class: 'field' }, h('label', {}, 'Agent'), kind), h('div', { class: 'field' }, h('label', {}, 'Strength'), tier)),
  waits.length ? h('fieldset', { class: 'field waits' }, h('legend', {}, 'Starts after'), ...waits.map(([o, c]) => h('label', { class: c.disabled ? 'off' : '' }, c, h('span', {}, o.title, c.disabled ? ' (it waits for this one)' : '')))) : '',
  field('Command that must pass, optional', 'step-check', check), error,
  h('div', { class: 'acts' }, go, s && p.steps.length > 1 && sure('Remove this step', 'Press again to remove it', (b) => save(planOf(p.id).steps.filter((x) => x.id !== s.id).map((x) => ({ ...x, after: x.after.filter((a) => a !== s.id) })), 'Removed', b)))));
  w.draw = () => { if (planOf(p.id)?.state !== 'ready') closeWindow(w.key); };
  if (!s) title.focus();
}

async function openPlanChanges(plan, step) {
  const p = planOf(plan), s = p?.steps.find((x) => x.id === step);
  if (!p) return;
  const w = openWindow(`changes:${plan}/${step || ''}`, s ? s.title : p.name, s ? 'What this step changed' : `Everything on the branch ${p.branch}`);
  if (!w) return;
  w.body.append(h('p', { class: 'prose' }, 'Reading the changes...'));
  try { w.body.replaceChildren(...diffOf(await planCall(p, 'changes', step ? { step } : {}))); } catch (e) { w.body.replaceChildren(h('p', { class: 'prose' }, e.message)); }
}
