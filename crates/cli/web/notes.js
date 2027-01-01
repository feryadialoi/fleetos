'use strict';
// The changed lines of an agent's work, and notes on them (specs/conversation.md R-015). Notes stay in
// this browser until they are sent together, as one message with the place and text of each.

/** The lines of a change with their numbers in the file as it is now: `[{text, n}]`. One that was
 * taken out has the number of the line that is there now. A line that names a place has none. */
function numbered(lines) {
  let n = 0;
  return lines.map((text) => {
    const at = text.match(/^@@ -\d+(?:,\d+)? \+(\d+)/);
    if (at) { n = Number(at[1]); return { text, n: null }; }
    if (text[0] === '@' || text[0] === '\\' || !n) return { text, n: null };
    return { text, n: text[0] === '-' ? n : n++ };
  });
}

/** Where the lines of `note` are in `list` now: the place of the first, or -1 when they changed. */
function placeNote(note, list) {
  let best = -1;
  for (let i = 0; i + note.lines.length <= list.length; i++) {
    if (!note.lines.every((t, k) => list[i + k].text === t)) continue;
    // The same lines can be there twice: the nearest is meant.
    if (best < 0 || Math.abs((list[i].n || 0) - note.from) < Math.abs((list[best].n || 0) - note.from)) best = i;
  }
  return best;
}

/** All notes as one message. */
function notesMessage(notes) {
  const where = (n) => (n.from === n.to ? `line ${n.from}` : `lines ${n.from} to ${n.to}`);
  return [`${notes.length === 1 ? 'A note' : `${notes.length} notes`} on your changes.`,
    ...notes.map((n) => `${n.path}, ${where(n)}${n.gone ? ' (these lines changed since)' : ''}:\n${n.lines.map((l) => `> ${l}`).join('\n')}\n${n.text}`)].join('\n\n');
}

const notesKey = (id) => `fleetos-notes:${id}`;
function notesOf(id) {
  try { const got = JSON.parse(localStorage.getItem(notesKey(id))); return Array.isArray(got) ? got.filter((n) => n && typeof n.path === 'string' && typeof n.text === 'string' && Array.isArray(n.lines)) : []; } catch { return []; }
}
function keepNotes(id, notes) {
  if (notes.length) localStorage.setItem(notesKey(id), JSON.stringify(notes)); else localStorage.removeItem(notesKey(id));
}

/** The tab "Changes" of the agent `id`. */
function changesView(box, id) {
  const git = h('div'), why = h('p', { class: 'form-error', role: 'alert' }), none = h('p', { class: 'prose' }, 'Reading the changes.'), list = h('div', { class: 'note-files' });
  const said = h('span'), failed = h('p', { class: 'form-error', role: 'alert' });
  const send = btn('Send them', () => sendAll(), 'ds-btn-primary'), drop = sure('Throw them away', 'Press again to throw them away', () => { notes = []; save(); }, '');
  const bar = h('div', { class: 'note-bar' }, said, send, drop, failed);
  box.replaceChildren(git, why, none, list, bar);
  let notes = notesOf(id), task = null, closed = false, busy = false, again = false, writing = null;
  const files = new Map();

  function save() {
    try { keepNotes(id, notes); } catch { set(failed, 'This browser has no room to keep them. Send them before you leave.'); }
    draw();
  }
  async function sendAll() {
    send.disabled = true;
    set(failed, '');
    const now_ = notes;
    try {
      const got = await post('/api/tell', { agent: id, text: notesMessage(now_) });
      notes = notes.filter((n) => !now_.includes(n));
      save();
      toast(got.message || 'Sent');
      read();
    } catch (e) { set(failed, `They were not sent. ${e.message}`); }
    send.disabled = false;
  }

  /** The form for a note on the lines `a` to `b` of `f`; another number pressed meanwhile stretches it. */
  function write(f, i) {
    if (writing && writing.f === f) {
      writing.a = Math.min(writing.a, i);
      writing.b = Math.max(writing.b, i);
      // A note is on one piece of the file: it ends where the next place begins.
      for (let k = writing.a; k <= writing.b; k++) if (f.lines[k].n === null) { if (k < i) writing.a = k + 1; else { writing.b = k - 1; break; } }
      if (writing.a > writing.b) writing.a = writing.b = i;
      place();
      return;
    }
    if (writing?.text.value.trim()) { toast('Save or cancel the note you are writing first.', true); writing.text.focus(); return; }
    writing?.el.remove();
    const where = h('p', { class: 'hint' }), text = h('textarea', { class: 'ds-input', rows: '2', 'aria-label': 'Your note' });
    const el = h('form', { class: 'note-form', onsubmit: (e) => { e.preventDefault(); done(); } }, where, text, h('div', { class: 'acts' }, h('button', { type: 'submit', class: 'ds-btn ds-btn-sm ds-btn-primary' }, 'Save note'), btn('Cancel', () => over())));
    text.addEventListener('keydown', (e) => { if (e.key === 'Escape') { e.preventDefault(); over(); } else if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); done(); } });
    writing = { f, a: i, b: i, el, text, where };
    place();
    text.focus();
  }
  function place() {
    const { f, a, b, el, where, text } = writing, from = f.lines[a].n, to = f.lines[b].n;
    set(where, `${from === to ? `On line ${from}` : `On lines ${from} to ${to}`}. Press another number to take more lines.`);
    f.rows.forEach((r, k) => r.classList.toggle('on', k >= a && k <= b));
    if (f.rows[b].nextSibling !== el) f.rows[b].after(el);
    text.focus({ preventScroll: true });
  }
  function over() {
    const { f, el } = writing;
    f.rows.forEach((r) => r.classList.remove('on'));
    el.remove();
    writing = null;
    if (again) load();
  }
  function done() {
    const { f, a, b, text } = writing, t = text.value.trim();
    if (!t) { text.focus(); return; }
    notes.push({ path: f.path, from: f.lines[a].n, to: f.lines[b].n, lines: f.lines.slice(a, b + 1).map((l) => l.text), text: t });
    over();
    save();
  }

  function fileBox(got) {
    const f = { path: got.path, lines: numbered(got.lines), rows: [], shown: LONG };
    const body = h('div', { class: 'diff noted' }), lost = h('div'), rest = btn('', () => { f.shown = Infinity; fill(); drawNotes(f); }), tone = { '+': 'add', '-': 'del', '@': 'at' };
    f.lost = lost;
    f.el = h('section', {}, h('h3', {}, got.path), lost, body, h('div', { class: 'call-rest' }, rest), got.more ? h('p', { class: 'more' }, `${count(got.more, 'more line')} changed here. They are too many to show.`) : null);
    function fill() {
      for (let i = f.rows.length; i < Math.min(f.lines.length, f.shown); i++) {
        const l = f.lines[i];
        const num = l.n === null ? h('span') : h('button', { type: 'button', class: 'note-num', 'aria-label': `Note on line ${l.n}`, title: 'Write a note on this line', onclick: () => write(f, i) }, String(l.n));
        const row = h('div', { class: `note-line ${tone[l.text[0]] || ''}` }, num, h('span', {}, l.text || ' '));
        f.rows.push(row);
        body.append(row);
      }
      rest.hidden = f.rows.length >= f.lines.length;
      set(rest, `Show ${count(f.lines.length - f.rows.length, 'more line')}`);
    }
    fill();
    f.all = () => { f.shown = Infinity; fill(); };
    return f;
  }
  function card(n) {
    return h('div', { class: 'note-card' }, h('small', {}, `Your note on ${n.from === n.to ? `line ${n.from}` : `lines ${n.from} to ${n.to}`}${n.gone ? ', which changed since' : ''}, not sent yet`), h('p', {}, n.text), btn('Remove', () => { notes = notes.filter((x) => x !== n); save(); }));
  }
  function drawNotes(f) {
    for (const el of f.el.querySelectorAll('.note-card')) el.remove();
    for (const n of notes.filter((x) => x.path === f.path)) {
      const at = placeNote(n, f.lines);
      n.gone = at < 0;
      if (at < 0) { f.lost.append(card(n)); continue; }
      const end = at + n.lines.length - 1;
      if (f.lines[at].n !== null) { n.from = f.lines[at].n; n.to = f.lines[end].n ?? n.from; }
      if (end >= f.rows.length) f.all();
      f.rows[end].after(card(n));
    }
  }
  function draw() {
    for (const f of files.values()) drawNotes(f);
    for (const n of notes) if (!files.has(n.path)) n.gone = true;
    bar.hidden = !notes.length;
    const away = notes.filter((n) => !files.has(n.path)).length;
    set(said, `${count(notes.length, 'note')} not sent yet${away ? `, ${away} on files with no change any more` : ''}.`);
    send.hidden = !by(id);
  }

  async function load() {
    // Under a note being written, or under selected text, nothing moves.
    if (writing || selected()) {
      again = true;
      if (!writing) document.addEventListener('selectionchange', () => { if (again && !closed) load(); }, { once: true });
      return;
    }
    if (busy) { again = true; return; }
    busy = true;
    again = false;
    const want = by(id)?.task || talkOf(id).list.findLast((i) => i.task)?.task;
    try {
      const got = want ? await api(`/api/changes?id=${encodeURIComponent(want)}`) : { files: [], why: 'It has no work yet.' };
      if (closed) return;
      if (task !== want) { task = want; git.replaceChildren(); if (want && typeof shipView === 'function') shipView(git, want); }
      set(why, '');
      const have = new Set();
      got.files.forEach((g, i) => {
        const sig = JSON.stringify(g);
        let f = files.get(g.path);
        if (!f || f.sig !== sig) { const old = f; f = fileBox(g); f.sig = sig; files.set(g.path, f); old?.el.remove(); }
        have.add(g.path);
        if (list.children[i] !== f.el) list.insertBefore(f.el, list.children[i] || null);
      });
      for (const [p, f] of files) if (!have.has(p)) { f.el.remove(); files.delete(p); }
      none.hidden = got.files.length > 0;
      set(none, got.why || 'It changed no file yet.');
      draw();
    } catch (e) { if (!closed) { set(why, `Could not read the changes. ${e.message}`); none.hidden = true; } }
    busy = false;
    if (again && !closed) load();
  }
  // Read again after each change it made, told by the conversation.
  const d = talkOf(id);
  const made = () => d.list.filter((i) => (i.call && ['edit', 'run', 'code'].includes(i.call.kind) && i.call.state !== 'running') || i.end).length;
  let had = made();
  const stop = d.watch(() => { const n = made(); if (n !== had) { had = n; load(); } });
  d.load();
  draw();
  load();
  return { close() { closed = true; stop(); } };
}
