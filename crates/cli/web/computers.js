'use strict';
// Computers (specs/web-console.md R-046 to R-048): what is wrong on each and the command that helps, what
// works there, the agents that can be used there, and its settings on a page of their own.

const hostSub = (c) => (c.state === 'offline' ? (c.seen ? `Last seen ${day(c.seen)} at ${hm(c.seen)}` : 'Offline') : c.note || (c.state === 'here' ? 'This computer' : 'Connected'));
const reached = (c) => c.state === 'here' || (c.joined && !c.away && c.state !== 'offline');
const hostKey = (c) => (c.state === 'here' ? '' : c.id);
const INSTALL = 'curl -fsSL https://raw.githubusercontent.com/feryadialoi/fleetos/main/install.sh | sh';
// How each signs in; any other one is opened, and asks by itself.
const SIGN_IN = { claude: 'claude auth login', codex: 'codex login', opencode: 'opencode auth login' };
// What a check found missing (`fleetos agent check`), as a person says it.
const LACKS = { starts: 'does not start', works: 'could not do a task', asks: 'does not ask before it runs a command', stops: 'cannot be stopped', resumes: 'forgets what was said when it is started again', tools: 'does not take the FleetOS tools' };
const MAY = [['ask', 'Ask me first', 'Anything that is not plainly safe waits for you.'], ['worktree', 'Work inside their folder', 'Anything else is refused.'], ['auto', 'Most things without asking', 'Risky ones still ask.']];
const IDLE = [[0, 'Never'], [3600, 'After an hour'], [14400, 'After 4 hours'], [86400, 'After a day'], [604800, 'After a week']];

/** A command to run somewhere, with a button that copies it. */
function runThis(command) {
  const code = h('code', {}, command), b = btn('Copy', async () => {
    try { await navigator.clipboard.writeText(command); set(b, 'Copied'); } catch {
      // Without the right to the clipboard, as on a page without TLS: it is selected, to be copied by hand.
      getSelection().selectAllChildren(code);
      set(b, 'Selected');
    }
    setTimeout(() => set(b, 'Copy'), 2000);
  });
  return h('div', { class: 'run-this' }, code, b);
}

// --- What a check of each agent said --------------------------------------------------------------

// By `<computer>|<agent>`: `{state: 'looking' | 'ready' | 'out' | 'wrong', why}`. Signing in changes it when it
// is checked again, and it stays while the console is open.
const checks = new Map(), checkWatch = new Set();
const checkOf = (host, id) => checks.get(`${host}|${id}`);
// Each check starts a program there, and a browser has few connections to one server: two at a time.
const checkQueue = [];
let checksNow = 0;
function checkNext() {
  while (checksNow < 2 && checkQueue.length) {
    checksNow++;
    checkQueue.shift()().finally(() => { checksNow--; checkNext(); });
  }
}
/** Ask the computer whether its agent can work. It uses no model. */
function checkAgent(host, a) {
  const key = `${host}|${a.id}`, had = checks.get(key), tell = (c) => { checks.set(key, c); for (const f of [...checkWatch]) f(); };
  if (had?.state === 'looking') return;
  tell({ state: 'looking', was: had?.state });
  checkQueue.push(async () => {
    try {
      await api(`/api/models?${new URLSearchParams({ kind: a.id, host })}`);
      tell({ state: 'ready', why: '' });
    } catch (e) { tell({ state: SIGNED_OUT.test(e.message) ? 'out' : 'wrong', why: whyNot(e.message, a.name) }); }
  });
  checkNext();
}
/** The agents of the computer `host` worth a line: installed, or turned on by the person. */
function agentsAt(host) {
  const got = here.get(host);
  const all = got?.agents || (got ? DAILY.map((id) => ({ id, name: agentName(id), found: true, on: true, works: true })) : []);
  return all.filter((a) => (a.found && (a.on_page !== false || !a.built_in)) || (a.on && !a.built_in));
}
const signedOut = (host) => agentsAt(host).filter((a) => a.on && a.found && a.works && (checkOf(host, a.id)?.state === 'out' || checkOf(host, a.id)?.was === 'out'));

// --- The list -------------------------------------------------------------------------------------

const workAt = (id) => board.agents.filter((a) => a.host === id && !a.plan && busy(a));
function workWords(id) {
  const n = workAt(id).length;
  return n ? `${count(n, 'agent')} at work` : 'No agents at work';
}
/** What is wrong on `c`, in a few words; none when all is well. */
function wrongAt(c) {
  if (c.state === 'offline') return [hostSub(c), c.waiting ? `${count(c.waiting, 'message')} ${c.waiting === 1 ? 'waits' : 'wait'} for it` : ''].filter(Boolean).join('. ');
  if (c.old) return 'Its FleetOS is older than this page';
  if (c.away) return hostSub(c);
  const out = signedOut(hostKey(c));
  return out.length ? `${out.map((a) => a.name).join(' and ')} ${out.length > 1 ? 'are' : 'is'} signed out` : '';
}
const addPc = h('button', { type: 'button', class: 'ds-btn ds-btn-primary new-work', onclick: () => go({ view: 'hosts', id: 'add' }) }, 'Add a computer'), pcRows = h('div');
sideHosts.append(addPc, pcRows);
function drawComputers() {
  sideWork.hidden = sidePages.hidden = true;
  sideHosts.hidden = false;
  if (!board) return;
  addPc.setAttribute('aria-current', String(chosen === 'add'));
  const seen = new Set();
  sync(pcRows, [heading('Your computers'), ...board.computers.map((c) => {
    const wrong = wrongAt(c);
    return item(`pc:${c.id}`, { kind: 'pc', title: pc(c.id), word: c.state === 'offline' ? 'Offline' : c.away ? 'Not reachable' : 'Connected', tone: c.state === 'offline' || c.away ? 'wait' : 'over',
      sub: wrong || workWords(c.id), chosen: chosen === c.id, open: () => go({ view: 'hosts', id: c.id }) });
  })], seen);
}

/** What the view opens on: one where something is wrong, else the first that is not this page's own. */
const firstComputer = () => (board.computers.find(wrongAt) || board.computers[board.me ? 1 : 0] || board.computers[0])?.id;

// --- The page of one ------------------------------------------------------------------------------

function openAddComputer() {
  const w = openWindow('add', 'Add a computer', 'Its agents then show up here, and you can give them work from this page.');
  const address = board.me ? location.origin : board.server ? null : '<the address of your FleetOS server>';
  w.body.append(h('ol', { class: 'how' },
    h('li', {}, h('b', {}, 'Install FleetOS on it'), h('p', { class: 'hint' }, 'In a terminal there, on a Mac or on Linux:'), runThis(INSTALL)),
    h('li', {}, h('b', {}, 'Join this page'), address ? runThis(`fleetos login ${address}`) : h('p', { class: 'hint' }, `This computer joined ${board.server}. Add the new one on the page of ${board.server}.`),
      address && !board.me ? h('p', { class: 'hint' }, 'This page is only on this computer. Others join a FleetOS that runs on a server.') : null),
    h('li', {}, h('b', {}, 'Allow it'), h('p', { class: 'hint' }, 'A page opens where you allow that computer. After that it is in the list here by itself.'))));
}

function openComputer(id, tab) {
  const find = () => board.computers.find((c) => c.id === id), c0 = find();
  if (!c0) return;
  if (tab === 'settings' && reached(c0)) { openSettings(id); return; }
  const w = openWindow('pc', pc(id), ''), host = hostKey(c0), title = w.el.querySelector('h2');
  const wrong = h('div'), worksTitle = h('h3', {}, 'Working there'), works = h('div', { class: 'hands' }), idle_ = h('p', { class: 'hint' }, 'Nothing now. New work can start there.');
  const agentsTitle = h('h3', {}, 'Agents you can use there'), kit = h('div', { class: 'kit' }), bring = h('p', { class: 'hint' }, 'To bring another one, run ', h('code', {}, 'fleetos agent add'), ' on that computer.');
  const setsTitle = h('h3', {}, 'Settings'), sets = h('dl', { class: 'sets' }), setsWhy = h('p', { class: 'hint' });
  const change = btn('Change settings', () => go({ view: 'hosts', id, tab: 'settings' }));
  const remove = c0.joined ? sure('Remove this computer', 'Press again to remove it', async (b) => { if (await act(b, () => call('unpair', { label: id }), `${pc(id)} is removed. It can join again with fleetos login.`)) go({ view: 'hosts' }, { auto: true }); }) : null;
  w.body.append(wrong, worksTitle, works, idle_, agentsTitle, kit, bring, setsTitle, sets, setsWhy, h('div', { class: 'acts' }, change, remove));

  const kept = new Map(), lines = new Map(), boxes = new Map();
  let settings = null, asked = false;
  async function load() {
    asked = true;
    try { settings = await call('settings', { op: 'get', ...(host ? { host } : {}) }); set(setsWhy, ''); } catch (e) {
      settings = null;
      set(setsWhy, /unknown method|not (?:allowed|open)|may not/i.test(e.message) ? '' : `Its settings could not be read. ${e.message}`);
    }
    draw();
  }
  /** One box for each thing that is wrong, kept while it is. */
  function drawWrong(c) {
    const list = [];
    if (c.state === 'offline') {
      list.push(['off', 'It cannot be reached', () => [h('p', {}, 'Turn it on, or connect it to the internet. If it is on, start FleetOS there:'), runThis('fleetos restart')], c.waiting ? `${count(c.waiting, 'message')} ${c.waiting === 1 ? 'waits for it and arrives' : 'wait for it and arrive'} when it is back.` : '']);
    } else if (c.away) list.push(['away', 'Its work cannot be shown now', () => [h('p', {}, `${hostSub(c)}.`)], '']);
    if (c.old && c.state !== 'offline') list.push(['old', 'Its FleetOS is older than this page', () => [h('p', {}, 'Some of what is here does not work there yet. Run this on it:'), runThis('fleetos update')], '']);
    if (reached(c)) for (const a of signedOut(host)) list.push([`out:${a.id}`, `${a.name} is signed out`, () => [h('p', {}, `It gets no work until you sign in. Run this on ${pc(id)}:`), runThis(SIGN_IN[a.id] || a.run || a.id), h('div', { class: 'acts' }, btn('Check again', () => checkAgent(host, a), 'ds-btn-primary'))], checkOf(host, a.id)?.state === 'looking' ? 'Looking.' : '']);
    for (const [k, b] of boxes) if (!list.some(([key]) => key === k)) { b.el.remove(); boxes.delete(k); }
    list.forEach(([key, head, make, more], i) => {
      let b = boxes.get(key);
      if (!b) { const said = h('p', { role: 'status' }); b = { said, el: h('section', { class: 'need' }, h('h3', {}, head), ...make(), said) }; boxes.set(key, b); }
      set(b.said, more);
      if (wrong.children[i] !== b.el) wrong.insertBefore(b.el, wrong.children[i] || null);
    });
  }
  function agentLine(a) {
    const said = h('small', { role: 'status' }), acts = h('span');
    const c = { el: h('div', {}, mark(a.id, host), h('b', {}, a.name), said, acts) };
    const turn = (on_) => async (b) => {
      b.disabled = true;
      try { await call('settings', { op: 'agent', id: a.id, on: on_, ...(host ? { host } : {}) }); toast(on_ ? `${a.name} can be chosen now` : `${a.name} is off`); checks.delete(`${host}|${a.id}`); learn(host); } catch (e) { toast(e.message, true); b.disabled = false; }
    };
    if (!a.on) acts.append(btn('Turn on', (e) => turn(true)(e.currentTarget)));
    else if (a.plain) acts.append(sure('Turn off', 'Press again', turn(false), ''));
    c.draw = () => {
      const is = checkOf(host, a.id), lacks = Object.keys(LACKS).filter((k) => a.checked?.[k] === false).map((k) => LACKS[k]);
      const [text, tone] = !a.found ? [`Not installed: no ${a.run} on that computer`, ''] : !a.works ? ['Only opens in a terminal: its file names no way to give it work', '']
        : !a.on ? ['Installed, turned off', ''] : !is || is.state === 'looking' ? ['Looking', ''] : is.state === 'out' ? ['Signed out', 't-wait'] : is.state === 'wrong' ? [is.why, 't-wait']
          : lacks.length ? [`Ready, but it ${lacks.join(', and ')}`, 't-wait'] : ['Ready', 't-ready'];
      set(said, text);
      said.className = tone;
    };
    return c;
  }
  function drawKit() {
    const all = agentsAt(host), problems = here.get(host)?.problems || [], models = [...all.map((a) => [a.id, JSON.stringify(a), () => agentLine(a)]), ...problems.map((p) => [`!${p.id}`, JSON.stringify(p), () => ({ draw() {}, el: h('div', {}, h('i', { class: 'mark letter', 'data-letter': '!', 'aria-hidden': 'true' }), h('b', {}, agentName(p.id)), h('small', { class: 't-fail' }, `This file cannot be used. ${cap(p.why)} `, h('code', {}, p.file)), h('span')) })])];
    for (const k of lines.keys()) if (!models.some(([id_]) => id_ === k)) { lines.get(k).el.remove(); lines.delete(k); }
    models.forEach(([k, sig, make], i) => {
      let l = lines.get(k);
      if (!l || l.sig !== sig) { l?.el.remove(); l = make(); l.sig = sig; lines.set(k, l); }
      l.draw();
      if (kit.children[i] !== l.el) kit.insertBefore(l.el, kit.children[i] || null);
    });
    for (const a of all) if (a.on && a.found && a.works && !checkOf(host, a.id)) checkAgent(host, a);
  }
  function draw() {
    const c = find();
    if (!c) return;
    const can = reached(c);
    set(title, pc(id));
    set(w.note, `${hostSub(c)}${c.name ? `. Its own name is ${id}` : ''}.`);
    drawWrong(c);
    const list = can ? workAt(id) : [];
    worksTitle.hidden = agentsTitle.hidden = kit.hidden = bring.hidden = !can;
    idle_.hidden = !can || list.length > 0;
    list.forEach((a, i) => {
      let r = kept.get(a.id);
      if (!r) { r = handRow(a); kept.set(a.id, r); }
      r.draw(a);
      if (works.children[i] !== r.el) works.insertBefore(r.el, works.children[i] || null);
    });
    for (const [k, r] of kept) if (!list.some((a) => a.id === k)) { r.el.remove(); kept.delete(k); }
    if (can) { drawKit(); if (!asked) load(); } else asked = false;
    change.hidden = !can || !settings;
    setsTitle.hidden = !can && !c.joined;
    sets.hidden = !can || !settings;
    if (!can) set(setsWhy, c.joined ? 'They can be changed when it is connected.' : 'It is only paired, so it is set up on its own page.');
    if (settings) {
      const first = c.agent ? `${agentName(c.agent.kind)}${c.agent.model ? `, ${c.agent.model}` : ''}` : 'What was used last';
      const facts = [['New work starts with', first], ['Agents may', settings.may === 'bypass' ? 'Everything, without asking' : MAY.find(([v]) => v === settings.may)?.[1] || settings.may], ['Agents at once', `${settings.agents}, and ${settings.per_lead} for one lead`], ['Close idle agents', IDLE.find(([v]) => v === settings.close_idle_s)?.[1] || `After ${time(settings.close_idle_s * 1000)}`]];
      const sig = JSON.stringify(facts);
      if (sets.dataset.sig !== sig) { sets.dataset.sig = sig; sets.replaceChildren(...facts.flatMap(([k, v]) => [h('dt', {}, k), h('dd', {}, v)])); }
    }
  }
  w.draw = draw;
  addEventListener('agents', draw);
  checkWatch.add(draw);
  w.closed = () => { removeEventListener('agents', draw); checkWatch.delete(draw); };
  draw();
}
/** A row that opens the page of an agent, on a page. */
function handRow(a) {
  const title = h('b'), word = h('span'), does = h('small');
  const el = h('button', { type: 'button', class: 'hand', onclick: () => select(a.id) }, h('span', { class: 'row-mark' }, mark(a.kind || kindOf(a.id), at(a.id)[1])), title, word, does);
  return { el, draw(x) { set(title, nameOf(x)); word.className = `state t-${toneOf(x)}`; set(word, stateOf(x)); set(does, workingOn(x)); } };
}

// --- Its settings (R-047) --------------------------------------------------------------------------

function openSettings(id) {
  const find = () => board.computers.find((c) => c.id === id), c0 = find(), host = hostKey(c0), label = host;
  const w = openWindow('pc', `Settings of ${pc(id)}`, 'Each change is saved at once.'), title = w.el.querySelector('h2');
  const save = async (said, params) => {
    set(said, 'Saving');
    said.className = 'said-by';
    try { const got = await call('settings', params); set(said, 'Saved'); read(); return got; } catch (e) { set(said, `Not saved. ${cap(e.message)}`); said.className = 'said-by t-fail'; return null; }
  };
  const line = (name, sub, control, tall) => { const said = h('small', { class: 'said-by', role: 'status' }); return { said, el: h('div', { class: `set${tall ? ' tall' : ''}` }, h('div', {}, h('b', {}, name), h('small', {}, sub)), h('div', {}, control, said)) }; };
  const name = h('input', { class: 'ds-input', 'aria-label': 'Name', maxlength: '40', placeholder: id, autocomplete: 'off', spellcheck: 'false', onkeydown: (e) => { if (e.key === 'Enter') name.blur(); } });
  name.value = c0.name || '';
  const named_ = line('Name', `What this page calls it. Leave it empty for its own, ${id}.`, name);
  name.addEventListener('change', () => save(named_.said, { op: 'computer', label, name: name.value }));
  const agent = agentPicker({ computer: () => host, changed: () => save(starts.said, { op: 'computer', label, agent: Object.fromEntries(Object.entries(agent.value()).filter(([, v]) => v)) }), kept: false });
  const starts = line('New work starts with', 'You can choose another one each time.', agent.button);
  if (c0.agent) agent.put(c0.agent); else agent.follow();

  /** A number with a button for fewer and one for more. */
  const number = (key, words, sub) => {
    const shown = h('output', {}), less = btn('Fewer', () => step_(-1)), more = btn('More', () => step_(1));
    less.setAttribute('aria-label', `${words}: fewer`);
    more.setAttribute('aria-label', `${words}: more`);
    const l = line(words, sub, h('div', { class: 'count' }, less, shown, more));
    let value = 0;
    l.put = (v) => { value = v; set(shown, String(v)); less.disabled = v <= 1; more.disabled = v >= 100; };
    const step_ = (d) => { const to = Math.min(100, Math.max(1, value + d)); l.put(to); change(key, to); };
    return l;
  };
  /** One of a few, all in sight. */
  const choices = (key, words, sub, list) => {
    const box = h('div', { class: 'choices', role: 'radiogroup', 'aria-label': words }), l = line(words, sub, box, true);
    l.put = (v) => {
      // What was set by hand in the file is said as it is.
      const all = list.some(([x]) => x === v) ? list : [...list, [v, key === 'may' ? 'Everything, without asking' : `After ${time(v * 1000)}`]];
      if (box.children.length !== all.length) box.replaceChildren(...all.map(([x, t, s]) => h('button', { type: 'button', class: 'pick-one', role: 'radio', 'data-v': String(x), onclick: () => { if (box.querySelector('[aria-checked=true]')?.dataset.v !== String(x)) { l.put(x); change(key, x); } } }, h('b', {}, t), s && h('small', {}, s))));
      for (const b of box.children) b.setAttribute('aria-checked', String(b.dataset.v === String(v)));
    };
    return l;
  };
  const lines = { may: choices('may', 'Agents may', 'For agents that start from now on.', MAY), agents: number('agents', 'Agents at once', 'More than this cannot start.'),
    per_lead: number('per_lead', 'Agents for one lead', 'Counted for you and for each agent.'), close_idle_s: choices('close_idle_s', 'Close idle agents', 'Never one whose work you have not looked at, or whose terminal is open.', IDLE) };
  const limits = h('div', {}, Object.values(lines).map((l) => l.el)), why = h('p', { class: 'hint' }, 'Reading its settings.');
  limits.hidden = true;
  const fill = (got) => { for (const k of Object.keys(lines)) lines[k].put(got[k]); };
  // Presses that come fast are saved one after another, and only the last of each is shown.
  let order = Promise.resolve(), newest = 0;
  const change = (key, value) => { const mine = ++newest; order = order.then(async () => { const got = await save(lines[key].said, { op: 'set', [key]: value, ...(host ? { host } : {}) }); if (mine === newest) { if (got) fill(got); else load(); } }); };
  const load = async () => {
    try { fill(await call('settings', { op: 'get', ...(host ? { host } : {}) })); limits.hidden = false; set(why, ''); } catch (e) {
      limits.hidden = true;
      set(why, /unknown method|not (?:allowed|open)|may not/i.test(e.message) ? `FleetOS on ${pc(id)} is older than this page. Run fleetos update there, then its limits show up here.` : `Its limits could not be read. ${e.message}`);
    }
  };
  w.body.append(named_.el, starts.el, limits, why);
  w.closed = () => agent.gone();
  w.draw = () => { const c = find(); if (!c) return; set(title, `Settings of ${pc(id)}`); if (document.activeElement !== name && !named_.said.textContent.startsWith('Saving')) name.value = c.name || ''; };
  load();
}
