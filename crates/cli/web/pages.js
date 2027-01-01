'use strict';
// Pages made by agents (specs/pages.md). Two globals: pagesView(box) fills an element with the
// list of pages, pageView(box, id) shows one. The page itself is code of an agent and is not
// trusted: it is only ever shown in a frame with the sandbox, from /page/<id>, which the server
// answers with a policy that gives it no origin, no network and no cookies. Every text here goes
// in as text, and an update changes only what changed.

const pagesMounted = new Set();

/** The pages views that are open read again: a page came, or changed. Called when FleetOS says so. */
function pagesHeard() {
  for (const m of [...pagesMounted]) {
    if (!m.box.isConnected) pagesMounted.delete(m);
    else m.refresh();
  }
}

/** When, in the zone of this browser: the hour today, else the day and the hour. */
function pagesWhen(ms) {
  const d = new Date(ms), t = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
  if (d.toDateString() === new Date().toDateString()) return `today ${t}`;
  return `${d.getDate()} ${['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'][d.getMonth()]} ${t}`;
}

/** Who made a page, in words. */
function pagesMaker(p) {
  if (p.by === 'human') return 'You';
  return typeof full === 'function' ? full(p.by) : p.by;
}

/** Where it was made, when that is not the computer that keeps it. */
const pagesPlace = (p) => (p.host && typeof pc === 'function' ? pc(p.host) : '');

function pagesDetails(p) {
  return [pagesMaker(p), p.project && `in ${p.project}`, pagesPlace(p) && `on ${pagesPlace(p)}`, `version ${p.version}`]
    .filter(Boolean).join(', ');
}

const pagesAbsolute = (link) => (link.startsWith('/') ? location.origin + link : link);

// --- The list --------------------------------------------------------------------------------

/**
 * Fill `box` with the pages, the newest first. `open(id)` is called when one is chosen; without
 * it the page opens in the same box, with a way back.
 */
function pagesView(box, open) {
  const list = h('div', { class: 'pages-list', role: 'list' });
  const words = h('p', { class: 'meta pages-words' });
  const rows = new Map();
  let shown = null;
  box.replaceChildren(words, list);

  const choose = open || ((id) => {
    const back = h('div');
    box.replaceChildren(back);
    pageView(back, id, { back: () => pagesView(box, open) });
  });

  function row(p) {
    let r = rows.get(p.id);
    if (!r) {
      const title = h('b'), when = h('span', { class: 'state' }), sub = h('small');
      const el = h('button', { type: 'button', class: 'item-row pages-row', role: 'listitem', onclick: () => choose(p.id) },
        h('span', { class: 'row-mark' }, h('i', { class: 'pages-doc', 'aria-hidden': 'true' })), title, when, sub);
      r = { el, title, when, sub };
      rows.set(p.id, r);
    }
    set(r.title, p.title);
    set(r.when, pagesWhen(p.at));
    set(r.sub, `${pagesDetails(p)}. ${p.shared ? 'Anyone with the link can open it' : 'Only you can open it'}`);
    return r.el;
  }

  async function refresh() {
    let got;
    try {
      got = await call('pages', { op: 'list' });
    } catch (e) {
      // Said beside the list, which stays as it was.
      set(words, `The pages could not be read: ${e.message}. They are read again when FleetOS changes.`);
      return;
    }
    const key = got.map((p) => `${p.id}:${p.version}:${p.shared}:${p.title}`).join('\n');
    set(words, got.length ? 'Pages your agents made. Only you can open them, unless you share one.' : 'No pages yet. Ask an agent to show you something as a page.');
    if (key === shown) return;
    shown = key;
    const ids = new Set(got.map((p) => p.id));
    for (const id of rows.keys()) if (!ids.has(id)) { rows.get(id).el.remove(); rows.delete(id); }
    got.forEach((p, i) => {
      const el = row(p);
      if (list.children[i] !== el) list.insertBefore(el, list.children[i] || null);
    });
  }

  pagesMounted.add({ box, refresh });
  refresh();
}

// --- One page --------------------------------------------------------------------------------

/**
 * Show the page `id` in `box`: its title, who made it, its versions, Share and Delete, the page in
 * a frame, and a box that asks its agent for a change. `opts.back` adds a way back to the list.
 */
function pageView(box, id, opts = {}) {
  const title = h('h2'), meta = h('p', { class: 'meta' });
  const acts = h('div', { class: 'acts' }), versions = h('div', { class: 'pages-versions', role: 'radiogroup', 'aria-label': 'Version' });
  const link = h('div', { class: 'pages-link' });
  const frame = h('iframe', { class: 'pages-frame', sandbox: 'allow-scripts', referrerpolicy: 'no-referrer', allow: '', title: 'The page' });
  const tell = h('div');
  const back = opts.back ? h('div', { class: 'nav' }, btn('Back to pages', opts.back)) : null;
  box.replaceChildren(h('div', { class: 'page sheetpage pages-page' }, back, title, meta, acts, link, versions, frame, tell));
  box.classList.add('pages-box');

  let page = null, viewing = null, following = true, framed = '', gone = false;
  const open = h('a', { class: 'ds-btn ds-btn-sm', target: '_blank', rel: 'noopener noreferrer' }, 'Open on its own');
  const shareBtn = btn('', () => act(shareBtn, async () => {
    await call('pages', { op: 'share', id, on: !page.shared });
    await refresh();
  }, ''));
  const copy = btn('Copy link', () => {
    const text = link.querySelector('input')?.value || '';
    navigator.clipboard?.writeText(text).then(() => toast('The link is copied'), () => toast('Select the link and copy it', true));
  });
  const remove = sure('Delete', 'Delete it for good?', (b) => act(b, async () => {
    await call('pages', { op: 'remove', id });
    opts.back ? opts.back() : await refresh();
    return { message: 'The page is deleted' };
  }));
  acts.append(open, shareBtn, copy, remove);

  const input = h('input', { class: 'ds-input', 'aria-label': 'Ask for a change', placeholder: 'Ask its agent for a change' });
  const send = h('button', { class: 'ds-btn ds-btn-primary', type: 'submit' }, 'Send');
  const form = h('form', { class: 'tell pages-tell', onsubmit: (e) => {
    e.preventDefault();
    const text = input.value.trim();
    if (!text) { toast('Say what to change first', true); return; }
    act(send, async () => {
      // The page's name goes with it, so the agent knows which one is meant.
      const got = await post('/api/tell', { agent: page.by, text: `About the page "${page.name}" (${page.title}): ${text}` });
      input.value = '';
      return got;
    });
  } }, h('div', {}, input, send));

  async function src(version) {
    const q = `v=${version}`;
    // A console opened with a key asks for a ticket: a page is never given the key itself.
    if (typeof TOKEN === 'string' && TOKEN) {
      const { k } = await post('/api/page/ticket', { id });
      return `/page/${id}?${q}&k=${k}`;
    }
    return `/page/${id}?${q}`;
  }

  async function show(version) {
    viewing = version;
    for (const b of versions.children) b.setAttribute('aria-checked', String(Number(b.dataset.version) === version));
    const at = await src(version);
    if (viewing !== version || framed === at.split('&k=')[0]) return;
    framed = at.split('&k=')[0];
    frame.src = at;
    open.href = at;
  }

  function draw() {
    set(title, page.title);
    set(meta, `${pagesDetails(page)}. Made ${pagesWhen(page.at)}. ${page.shared ? 'Anyone with the link can open it.' : 'Only you can open it.'}`);
    set(shareBtn, page.shared ? 'Make it private' : 'Share with a link');
    copy.hidden = !page.shared;
    if (page.link) {
      const abs = pagesAbsolute(page.link);
      let field = link.querySelector('input');
      if (!field) { field = h('input', { class: 'ds-input', readonly: true, 'aria-label': 'Link to share' }); link.replaceChildren(field); }
      if (field.value !== abs) field.value = abs;
    } else link.replaceChildren();
    // The versions, the newest first. One button each, kept while it stays.
    const have = new Map([...versions.children].map((b) => [Number(b.dataset.version), b]));
    page.versions.forEach((v, i) => {
      let b = have.get(v.version);
      if (!b) {
        b = h('button', { type: 'button', class: 'ds-btn ds-btn-sm', role: 'radio', 'data-version': v.version, onclick: () => { following = v.version === page.version; show(v.version); } });
        versions.insertBefore(b, versions.children[i] || null);
      }
      set(b, `Version ${v.version}, ${pagesWhen(v.at)}${i === 0 ? ', newest' : ''}`);
      have.delete(v.version);
    });
    for (const b of have.values()) b.remove();
    versions.hidden = page.versions.length < 2;
    // The agent's box is there while the agent is.
    const agent = typeof by === 'function' && page.by !== 'human' && by(page.by);
    tell.replaceChildren(...(agent ? [form] : []));
    for (const b of versions.children) b.setAttribute('aria-checked', String(Number(b.dataset.version) === viewing));
  }

  async function refresh() {
    try {
      page = await call('pages', { op: 'get', id, html: false });
    } catch (e) {
      // Gone, or FleetOS does not answer: say which, and keep what is there.
      gone = /unknown_page|no page/.test(e.message);
      set(meta, gone ? 'That page is gone.' : `The page could not be read: ${e.message}.`);
      if (gone) { acts.hidden = true; versions.hidden = true; frame.hidden = true; tell.replaceChildren(); }
      return;
    }
    // A new version shows by itself unless an older one was chosen.
    if (viewing === null || (following && viewing !== page.version) || !page.versions.some((v) => v.version === viewing)) {
      viewing = page.version; following = true;
    }
    draw();
    await show(viewing);
  }

  pagesMounted.add({ box, refresh });
  refresh();
}
