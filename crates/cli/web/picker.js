'use strict';
// Which agent, model and effort new work gets: a button that opens a list over the box. The
// models are what the computer the work goes to offers (specs/web-console.md R-018).

const TIERS = [['standard', 'Standard', 'Everyday work'], ['deep', 'Deep', 'Hard problems'], ['fast', 'Fast', 'Small, quick jobs']];
const EFFORTS = { none: 'None', low: 'Low', medium: 'Medium', high: 'High', xhigh: 'Extra high', max: 'Max' };
// A list this long gets a search field.
const MANY = 10;
const WIDE = 590;

// Antigravity lists each effort of a model as a model of its own: `gemini-4-neon-high`, "Gemini
// Neon (High)". Here they are one model, with its efforts to choose from.
function families(models) {
  const out = [];
  for (const m of models) {
    const effort = Object.keys(EFFORTS).find((e) => m.id.endsWith(`-${e}`));
    const name = m.name.replace(/ \((\w+)\)$/, '');
    const one = effort && name !== m.name;
    const base = one ? m.id.slice(0, -effort.length - 1) : m.id;
    let f = out.find((x) => x.base === base);
    if (!f) out.push(f = { base, name: one ? name : m.name, efforts: m.efforts, ids: {} });
    if (one) f.ids[effort] = m.id; else f.id = m.id;
  }
  for (const f of out) {
    f.each = Object.keys(EFFORTS).filter((e) => f.ids[e]);
    // The one a click on the model means.
    f.id ??= f.ids.medium || f.ids[f.each[0]];
  }
  return out;
}

const SIGNED_OUT = /sign in|log ?in|not logged in|auth/i, NO_MODELS = /listed no models/;
/** Why an agent cannot work on a computer: what its CLI said, without the command and the exit status. */
function whyNot(why, kindName) {
  const how = why.match(/may need its sign-in: (.+?)\.?$/s);
  if (how) return `It may need its sign-in: on that computer, ${how[1].replaceAll('`', '')}.`;
  if (SIGNED_OUT.test(why)) return `Sign in to ${kindName} in a terminal on that computer first.`;
  if (NO_MODELS.test(why)) return `It has no model to run there. Give it one in ${kindName}'s own settings on that computer.`;
  return cap(why.replace(/^.*? failed \(exit status: \d+\):\s*/s, '').replace(/^Error:\s*/, '')).replace(/([^.!?])$/, '$1.');
}

/** `computer()` is where the work goes ('' for this one); `changed()` is called after a choice.
 * `kept`: this browser remembers the choice. No `tabs`: the kind is chosen elsewhere, with `kind()`. */
function agentPicker({ computer, changed, kept: keeps = true, tabs: kindTabs = true }) {
  // What the person chose: a tier or a model of a kind, and an effort of their own or none.
  let chosen = { kind: 'claude', tier: 'standard', model: null, effort: null };
  if (keeps) try {
    const kept = JSON.parse(localStorage.getItem('fleetos-agent'));
    if (typeof kept?.kind === 'string' && (kept.model || TIERS.some(([t]) => t === kept.tier))) chosen = { ...chosen, ...kept };
  } catch { /* nothing kept that can be read */ }
  const lists = new Map();
  let shown = chosen.kind, wasOpen = false;

  const logo = h('span', { class: 'who' }), name = h('span', { class: 'picked' });
  const button = h('button', { type: 'button', class: 'pick drop agent-pick', 'aria-haspopup': 'dialog', 'aria-expanded': 'false', onpointerdown: () => { wasOpen = panel.matches(':popover-open'); }, onclick: () => { if (!wasOpen) open(); wasOpen = false; } }, logo, name);
  const kinds = h('div', { class: 'kinds', role: 'tablist', 'aria-label': 'Agent' });
  const search = h('input', { class: 'ds-input', type: 'search', placeholder: 'Search models', 'aria-label': 'Search models', autocomplete: 'off', spellcheck: 'false', oninput: () => draw() });
  const list = h('div', { class: 'models', role: 'listbox', 'aria-label': 'Model' }), effort = h('div', { class: 'efforts', role: 'group', 'aria-label': 'Effort' });
  const panel = h('div', { class: 'pop split', popover: 'auto', role: 'dialog', 'aria-label': 'Which agent and model' }, kinds, h('div', { class: 'offer' }, search, list, effort));
  kinds.hidden = !kindTabs;
  document.body.append(panel);

  const listOf = (kind) => lists.get(`${computer()}|${kind}`);
  const familyOf = (got, id) => got?.families.find((f) => f.id === id || Object.values(f.ids).includes(id));
  // The effort that is part of the id `id`, when it has one.
  const within = (f, id) => f?.each.find((e) => f.ids[e] === id);
  const nameOf = (got, id) => {
    const f = familyOf(got, id), e = within(f, id);
    return f ? f.name + (e ? `, ${EFFORTS[e].toLowerCase()}` : '') : id;
  };
  // A model the computer does not offer gives way to the standard tier, and stays chosen.
  function current() {
    const got = listOf(chosen.kind)?.got;
    // So does an agent it does not have.
    const can = offered(computer());
    if (!can.includes(chosen.kind)) return { kind: can[0], tier: 'standard', model: null, effort: null };
    const gone = chosen.model && got && !got.models.some((m) => m.id === chosen.model);
    return gone ? { kind: chosen.kind, tier: 'standard', model: null, effort: null } : chosen;
  }
  const effortsOf = (got, c) => {
    const f = familyOf(got, c.model || got?.tiers?.[c.tier]?.model);
    return f?.each.length ? f.each : f?.efforts ?? got?.efforts ?? [];
  };

  async function load(kind) {
    const host = computer(), key = `${host}|${kind}`;
    const had = lists.get(key);
    if (had?.busy) return;
    lists.set(key, { ...had, busy: true });
    draw();
    try {
      const got = await api(`/api/models?${new URLSearchParams({ kind, host })}`);
      lists.set(key, { got: { ...got, families: families(got.models) } });
    } catch (e) {
      lists.set(key, { error: e.message });
    }
    draw();
  }

  function choose(c) {
    const got = listOf(c.kind)?.got;
    // An effort chosen before stays when the new model takes it.
    const own = familyOf(got, c.model || got?.tiers?.[c.tier]?.model)?.each.length;
    chosen = { ...c, effort: !own && chosen.kind === c.kind && effortsOf(got, c).includes(chosen.effort) ? chosen.effort : null };
    keep();
    panel.hidePopover();
    button.focus();
  }
  function keep() {
    if (keeps) localStorage.setItem('fleetos-agent', JSON.stringify(chosen));
    draw();
    changed();
    if (panel.matches(':popover-open')) placeBy(panel, button, WIDE);
  }

  function row(c, title, sub, f) {
    const now = current();
    const on = now.kind === c.kind && (f ? Boolean(now.model) && (f.id === now.model || Object.values(f.ids).includes(now.model)) : !now.model && now.tier === c.tier);
    return choiceRow(title, sub, on, () => choose(c));
  }

  function draw() {
    const c = current(), its = listOf(c.kind)?.got;
    const label = agentName(c.kind), sig = `${c.kind} ${picture(c.kind, computer())}`;
    if (logo.dataset.sig !== sig) { logo.dataset.sig = sig; logo.replaceChildren(mark(c.kind, computer())); }
    const model = c.model || its?.tiers?.[c.tier]?.model;
    const text = listOf(c.kind)?.error ? `${label} is not ready` : (model ? nameOf(its, model) : its ? 'Its own model' : `${label}, ${c.tier}`) + (c.effort ? `, ${(EFFORTS[c.effort] || c.effort).toLowerCase()}` : '');
    set(name, text);
    button.setAttribute('aria-label', `Agent: ${label}, ${text}`);
    button.title = text;
    if (!panel.matches(':popover-open')) return;

    const can = offered(computer()), names = can.map((k) => [agentName(k), picture(k, computer())]).join();
    if (kinds.dataset.sig !== names) {
      const on = kinds.contains(document.activeElement);
      kinds.dataset.sig = names;
      kinds.replaceChildren(...can.map((k) => h('button', { type: 'button', role: 'tab', 'data-kind': k, onclick: () => { shown = k; search.value = ''; draw(); load(k); } }, mark(k, computer()), agentName(k))));
      if (on) kinds.querySelector(`[data-kind="${shown}"]`)?.focus();
    }
    for (const b of kinds.children) b.setAttribute('aria-selected', String(b.dataset.kind === shown));
    const at = listOf(shown) || {}, got = at.got;
    search.hidden = !(got?.families.length > MANY);
    const focus = list.contains(document.activeElement) ? [...list.querySelectorAll('button')].indexOf(document.activeElement) : -1;
    const kindName = agentName(shown);
    if (at.error) {
      list.replaceChildren(h('p', { class: 'said' }, h('b', {}, `${kindName} is not ready on ${pc(computer())}`), whyNot(at.error, kindName), board?.computers.some((x) => x.joined) ? ' Or do the work on another computer.' : null), btn('Try again', () => load(shown)));
    } else if (!got) {
      list.replaceChildren(h('p', { class: 'said' }, 'Reading its models.'));
    } else {
      const find = search.hidden ? '' : search.value.trim().toLowerCase();
      const models = got.families.filter((m) => `${m.name} ${m.id}`.toLowerCase().includes(find));
      const tiers = find ? [] : TIERS.filter(([t]) => got.tiers[t]?.model);
      list.replaceChildren(
        // An agent without models for the tiers runs the one its own settings name.
        ...(tiers.length || find ? [] : [row({ kind: shown, tier: 'standard', model: null }, 'Its own model', `What ${kindName}'s settings name.`)]),
        ...tiers.map(([t, title, use]) => row({ kind: shown, tier: t, model: null }, title, `${nameOf(got, got.tiers[t].model)}. ${use}.`)),
        models.length ? h('h3', {}, find ? 'Models' : 'Or one model') : h('p', { class: 'said' }, 'No model has that name.'),
        ...models.map((m) => row({ kind: shown, tier: null, model: m.id }, m.name, '', m)));
    }
    if (focus >= 0) list.querySelectorAll('button')[focus]?.focus();
    // Only for the agent that is chosen: another one's comes with choosing it.
    const levels = shown === c.kind ? effortsOf(got, c) : [];
    effort.hidden = !levels.length;
    const usual = c.tier && got?.tiers?.[c.tier]?.effort;
    // Where the effort is part of the model, choosing one chooses that model.
    const id = c.model || got?.tiers?.[c.tier]?.model, f = familyOf(got, id), own = Boolean(f?.each.length);
    const has = own ? within(f, id) : c.effort || null;
    effort.replaceChildren(h('span', {}, 'Effort'), ...(own ? levels : [null, ...levels]).map((e) =>
      h('button', { type: 'button', 'aria-pressed': String(has === e), onclick: (ev) => { const i = [...effort.children].indexOf(ev.currentTarget); chosen = own ? { kind: c.kind, tier: null, model: f.ids[e], effort: null } : { ...c, effort: e }; keep(); effort.children[i].focus(); } },
        e ? EFFORTS[e] || e : usual ? `Usual, ${(EFFORTS[usual] || usual).toLowerCase()}` : 'Usual')));
  }

  function open() {
    shown = current().kind;
    search.value = '';
    panel.showPopover();
    draw();
    placeBy(panel, button, WIDE);
    load(shown);
    (list.querySelector('[aria-selected=true]') || kinds.querySelector('[aria-selected=true]')).focus();
  }
  panel.addEventListener('toggle', (e) => button.setAttribute('aria-expanded', String(e.newState === 'open')));
  panel.addEventListener('keydown', (e) => {
    const side = { ArrowRight: 1, ArrowLeft: -1 }[e.key];
    if (!effort.contains(e.target) && (e.target !== search || e.key === 'ArrowDown') && rowKeys(e, [...list.querySelectorAll('.choice')])) return;
    if (side && e.target !== search) {
      const group = effort.contains(e.target) ? effort : kinds;
      const all = [...group.querySelectorAll('button')], i = all.indexOf(document.activeElement);
      if (i < 0) return;
      e.preventDefault();
      all[Math.max(0, Math.min(all.length - 1, i + side))].focus();
    } else if (e.key === 'Enter' && e.target === search) {
      list.querySelector('button')?.click();
    }
  });
  const fit = () => { if (panel.matches(':popover-open')) placeBy(panel, button, WIDE); };
  addEventListener('resize', fit);

  let at = null;
  function follow() {
    const { kind } = current(), key = `${computer()}|${kind}`;
    if (key === at) return;
    at = key;
    if (!lists.has(key)) load(kind); else draw();
  }
  // A computer told which agents it has: what was read of one that changed is old.
  const told = () => { for (const [key, l] of lists) if (l.error) lists.delete(key); at = null; follow(); draw(); };
  addEventListener('agents', told);
  return {
    button,
    /** The work goes to another computer, or the page just opened: read what is offered there. */
    follow,
    /** True, and the reason shown, when the chosen agent surely cannot work there. */
    refuses() {
      const { kind } = current(), why = listOf(kind)?.error;
      if (!why || !(SIGNED_OUT.test(why) || NO_MODELS.test(why))) return false;
      open();
      return true;
    },
    /** Choose the agent `k`, with its standard model. */
    kind(k) {
      if (chosen.kind !== k) chosen = { kind: k, tier: 'standard', model: null, effort: null };
      keep();
      if (!listOf(k)) load(k);
    },
    /** Take `agent` as it was kept somewhere else; no choice of the person here. */
    put(agent) {
      chosen = { kind: agent.kind, tier: agent.tier || (agent.model ? null : 'standard'), model: agent.model || null, effort: agent.effort || null };
      follow();
      draw();
    },
    name: () => agentName(current().kind),
    /** Its page is closed. */
    gone() { panel.remove(); removeEventListener('resize', fit); removeEventListener('agents', told); },
    /** The model itself, also when a tier is chosen; none when the agent runs the one of its own settings. */
    model() {
      const c = current(), t = listOf(c.kind)?.got?.tiers?.[c.tier];
      return { model: c.model || t?.model || null, effort: c.effort || (c.model ? null : t?.effort) || null };
    },
    /** What to start: its kind, and a tier or a model, and an effort. */
    value: () => { const { kind, tier, model, effort: e } = current(); return { kind, tier, model, effort: e }; },
  };
}
