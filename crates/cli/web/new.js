'use strict';
// New work (specs/web-console.md R-011): what, where, who and when, and one sentence that says
// what will happen.

// What can start work instead of a time (specs/triggers.md).
const TRIGGERS = { 'When CI fails': 'ci_failed', 'When a pull request opens': 'pr_opened', 'When I commit': 'commit', 'When files change': 'files' };
// "every weekday at 8 ..." as the schedule it names, and the goal without those words.
const TIMED = /\b(?:on )?(every ?day|daily|every weekday|weekdays|every morning|every hour|hourly|(?:every )?(?:mon|tues|wednes|thurs|fri|satur|sun)days?)\b(?:\s+at\s+(\d{1,2})(?::(\d\d))?\s*(am|pm)?)?[,:]?\s*/i;
const HAPPENS = [[/\bwhen(?:ever)? (?:the )?(?:ci|build) fails\b[,:]?\s*/i, 'When CI fails'], [/\bwhen(?:ever)? (?:a|any) (?:new )?(?:pull request|pr) (?:opens|is opened)\b[,:]?\s*/i, 'When a pull request opens']];
/** `{ days, at, rest }` or `{ days, rest }` for words that name a time or an event. */
function heardWhen(text) {
  for (const [words, w] of HAPPENS) if (words.test(text)) return { days: w, rest: cap(text.replace(words, '').trim().replace(/[,\s]+$/, '')) };
  const m = text.match(TIMED);
  // "the Monday report" names no time: a single day needs "every", an s or a time.
  if (!m || (/^\w+day$/i.test(m[1]) && !/^(every)/i.test(m[1]) && !m[2])) return null;
  const word = m[1].toLowerCase(), rest = cap(text.replace(m[0], '').trim().replace(/[,\s]+$/, ''));
  if (/hour/.test(word)) return { days: 'Every hour', rest };
  let hour = m[2] ? Number(m[2]) : 9;
  if (/pm/i.test(m[4] || '') && hour < 12) hour += 12;
  if (/am/i.test(m[4] || '') && hour === 12) hour = 0;
  if (hour > 23) return null;
  const name = word.replace(/^every /, '').replace(/s$/, '');
  const days = /weekday/.test(word) ? 'Weekdays' : /every ?day|daily|morning/.test(word) ? 'Every day' : `${cap(name)}s`;
  return { days, at: `${pad(hour)}:${m[3] || '00'}`, rest };
}

function composer() {
  const FIRST = ['Now', 'Every day', 'Weekdays', 'When CI fails'];
  const LATER = [{ group: 'At a time' }, ...['Every hour', 'Mondays', 'Tuesdays', 'Wednesdays', 'Thursdays', 'Fridays', 'Saturdays', 'Sundays'].map((v) => ({ value: v, text: v })),
    { group: 'When something happens' }, ...Object.keys(TRIGGERS).filter((t) => !FIRST.includes(t)).map((v) => ({ value: v, text: v }))];
  const failed = h('p', { class: 'form-error', role: 'alert' });
  let days = 'Now', starting = false, several = false, picked = false, heard = false, own = false, aimed = null;

  const said = h('textarea', { class: 'ds-input what', 'aria-label': 'What to do', placeholder: 'Such as: fix the login test that fails sometimes', oninput: listen,
    onkeydown: (e) => { if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); form.requestSubmit(); } } });
  const where = placePicker({ changed: () => { aim(); picker.follow(); draw(); } });
  const picker = agentPicker({ computer: () => where.host(), changed: () => draw(), kept: true, tabs: false });
  const how = h('div', { class: 'opts', role: 'group', 'aria-label': 'How many' }), kinds = h('div', { class: 'opts', role: 'group', 'aria-label': 'Agent' });
  const whens = h('div', { class: 'opts', role: 'group', 'aria-label': 'When' });
  const later = dropdown({ 'aria-label': 'Another time or event', class: 'opt later' });
  const clock = h('input', { class: 'ds-input clock', type: 'time', value: '09:00', required: true, 'aria-label': 'At', onchange: () => { picked = true; draw(); } });
  const which = h('input', { class: 'ds-input which', 'aria-label': 'Which files', placeholder: 'All files, or such as *.md', autocomplete: 'off', spellcheck: 'false' });
  const timed = h('label', { class: 'beside' }, 'At', clock), files = h('label', { class: 'beside' }, 'Which files', which);
  const whenBox = h('div', {}, h('h3', {}, 'When'), whens, timed, files);
  const sum = h('p', { 'aria-live': 'polite' }), go = h('button', { type: 'submit', class: 'ds-btn ds-btn-lg ds-btn-primary' }, 'Start');
  const more = btn('All choices', () => {
    const { kind, ...rest } = picker.value();
    showForm(days === 'Now' ? 'spawn' : 'schedule', where.cwd(), where.host(), null, kind, { ...rest, repeat: days.toLowerCase().replace(/^(?!week)(\w+day)s$/, '$1'), at: clock.value });
  }, 'ds-btn-ghost');
  // Pictures and files go with work that starts now, options with an agent that is started now.
  const beside = filesBox(() => draw()), extra = argsField(), options = btn('Give it options of its own', () => { asksArgs = true; draw(); extra.el.querySelector('input').focus(); });
  let asksArgs = false;
  const form = h('form', { class: 'page compose', 'aria-label': 'New work' }, back(), h('h2', {}, 'What do you want done?'), said, h('div', { class: 'beside-work' }, beside),
    h('h3', {}, 'Where'), where.el, h('h3', {}, 'Who does it'), how, h('div', { class: 'opts agents' }, kinds, picker.button), h('div', { class: 'beside-work' }, options), extra.el, whenBox,
    failed, h('div', { class: 'go' }, sum, more, go));

  filesConnect(beside, form);

  const starts = () => !several && days === 'Now';
  const event = () => TRIGGERS[days], atTime = () => days !== 'Now' && days !== 'Every hour' && !event();
  function setDays(d) { days = d; picked = true; heard = false; draw(); }
  later.addEventListener('change', () => { if (later.value) setDays(later.value); });
  function listen() {
    if (picked || several) return;
    const w = heardWhen(said.value);
    if (!w && !heard) return;
    heard = Boolean(w);
    days = w?.days || 'Now';
    if (w?.at) clock.value = w.at;
    draw();
  }
  /** Start with the agent its computer's settings name, until the person chooses one here. */
  function aim() {
    const c = board?.computers.find((x) => x.id === (where.host() || board.host)), key = JSON.stringify([where.host(), c?.agent]);
    if (key === aimed) return;
    aimed = key;
    if (c?.agent && !own) picker.put(c.agent);
  }
  function fill(box, sig, make) {
    if (box.dataset.sig === sig) return;
    box.dataset.sig = sig;
    const focus = [...box.children].indexOf(document.activeElement);
    box.replaceChildren(...make());
    if (focus >= 0) box.children[focus]?.focus();
  }
  function draw() {
    const { kind } = picker.value();
    fill(how, String(several), () => [opt(!several, 'One agent', 'It does all of it itself', () => { several = false; draw(); }),
      opt(several, 'Several agents', 'One plans the steps, you agree, then they share the work', () => { several = true; draw(); })]);
    const can = offered(where.host() || '');
    fill(kinds, `${kind} ${can.map((k) => [agentName(k), picture(k, where.host() || '')])}`, () => can.map((k) => opt(k === kind, agentName(k), '', () => { own = true; picker.kind(k); }, null, k, where.host() || '')));
    whenBox.hidden = several;
    fill(whens, days, () => {
      later.choices = FIRST.includes(days) ? [{ value: '', text: 'Another time' }, ...LATER] : LATER;
      later.value = FIRST.includes(days) ? '' : days;
      later.setAttribute('aria-pressed', String(!FIRST.includes(days)));
      return [...FIRST.map((d) => opt(d === days, d, '', () => setDays(d))), later];
    });
    timed.hidden = !atTime();
    files.hidden = days !== 'When files change';
    // Chosen files stay in sight, so that what does not go along is seen and said.
    beside.hidden = !starts() && !filesCount(beside);
    options.parentNode.hidden = !starts() || asksArgs;
    extra.el.hidden = !starts() || !asksArgs;
    // The full form is for work that starts now or at a time.
    more.hidden = several || Boolean(event());
    if (!board) return;
    const place = where.cwd() ? `in ${where.name()}${board.computers.length > 1 ? ` on ${pc(where.host())}` : ''}` : '', who = picker.name();
    set(sum, !where.cwd() ? 'Choose a folder first.' : several ? `${who} plans the steps ${place}. Nothing starts before you agree.`
      : days === 'Now' ? `${who} starts ${place} now.` : `${who} works ${place}, ${days[0].toLowerCase()}${days.slice(1).replace(/^hen ci/i, 'hen CI')}${atTime() ? ` at ${clock.value}` : ''}.`);
    set(go, starting ? 'Starting' : several ? 'Make the plan' : days === 'Now' ? 'Start' : 'Turn it on');
  }
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const text = said.value.trim();
    if (!text) { said.focus(); toast('Say what you want done first', true); return; }
    if (!where.cwd()) { where.ask(); return; }
    if (picker.refuses()) return;
    const time = heard && !several && heardWhen(text), on = !several && event();
    if (!starts() && filesCount(beside)) { toast('Files go only with work that one agent starts now. Take them out first.', true); return; }
    let args = [];
    if (starts() && asksArgs) try { args = extra.value(); } catch { return; }
    set(failed, '');
    starting = true;
    draw();
    const got = await act(go, async () => post('/api/start', { goal: (time && time.rest) || text, cwd: where.cwd(), host: where.host() || null, ...picker.value(), plan: several,
      ...(filesCount(beside) ? { files: await filesOf(beside, '', where.host() || '') } : {}), ...(args.length ? { args } : {}),
      on: on ? { event: on, files: on === 'files' ? which.value.trim() || null : null } : null, when: several || on || days === 'Now' ? null : atTime() ? `${days} at ${clock.value}` : days }).catch((e) => { set(failed, e.message); throw e; }),
    several ? 'An agent makes the plan' : days === 'Now' ? 'It has started' : 'It is on');
    starting = false;
    draw();
    if (!got) return;
    said.value = '';
    which.value = '';
    filesClear(beside);
    extra.el.querySelector('input').value = '';
    asksArgs = false;
    days = 'Now';
    several = picked = heard = false;
    draw();
    // Go to what was started, once the board has it.
    await fresh(() => (got.plan ? planOf(got.plan) : got.schedule ? board.automations.some((a) => a.name === got.schedule) : by(got.agent)));
    if (got.plan) select(`plan:${got.plan}`); else if (got.schedule) show('week'); else if (by(got.agent)) select(got.agent);
  });
  draw();
  addEventListener('agents', draw);
  picker.button.addEventListener('click', () => { own = true; });
  return {
    el: form,
    focus: () => said.focus({ preventScroll: true }),
    text: () => said.value,
    /** The board changed. */
    follow() { where.follow(Boolean(said.value)); aim(); picker.follow(); draw(); },
    /** Start with a time, for a new automation. */
    timed() { if (days === 'Now') { days = 'Every day'; several = false; picked = true; draw(); } },
  };
}
/** Read the board until `is` holds; after a start it is there with the next answer or two. */
async function fresh(is) {
  for (let i = 0; i < 5; i++) {
    try { board = await api('/api/board'); } catch { return; }
    if (is()) return;
  }
}
