'use strict';
// The work as a graph (specs/web-console.md R-038 to R-042): a line from who gave work to who does it,
// beginning at the person. The nodes are kept and moved, never rebuilt, and stand in the order the work was
// given, so nothing else comes under the pointer when one is answered.

const NODE = 256, YOU = 96, NODE_GAP = 18, NODE_COL = 84;
const SVG = 'http://www.w3.org/2000/svg';

/** Places for a tree of nodes `{w, h, kids}`: `x` and `y` of each, and the size of all.
 * `way` is 'across', 'down' (a column for each that stands first) or 'stack' (one column). */
function placeNodes(root, way) {
  const all = [];
  const each = (n, depth) => { n.depth = depth; all.push(n); n.kids.forEach((k) => each(k, depth + 1)); };
  each(root, 0);
  if (way === 'stack') {
    let y = 0;
    for (const n of all) { n.x = Math.min(n.depth, 4) * 26; n.y = y; y += n.h + 12; }
  } else if (way === 'down') {
    let x = 0;
    for (const c of root.kids) {
      let y = root.h + 62, wide = 0;
      const put = (n, i) => { n.x = x + i * 26; n.y = y; y += n.h + 14; wide = Math.max(wide, i * 26 + n.w); n.kids.forEach((k) => put(k, i + 1)); };
      put(c, 0);
      x += wide + 40;
    }
    root.x = Math.max(0, (x - 40 - root.w) / 2);
    root.y = 0;
  } else {
    const left = (d) => (d ? YOU + NODE_COL + (d - 1) * (NODE + NODE_COL) : 0);
    const under = (n) => n.kids.reduce((s, c) => s + tall(c) + NODE_GAP, -NODE_GAP);
    const tall = (n) => (n.tall = Math.max(n.h, n.kids.length ? under(n) : 0));
    const put = (n, y) => {
      n.x = left(n.depth);
      n.y = y + (n.tall - n.h) / 2;
      let at = y + (n.tall - n.kids.reduce((s, c) => s + c.tall + NODE_GAP, -NODE_GAP)) / 2;
      for (const c of n.kids) { put(c, at); at += c.tall + NODE_GAP; }
    };
    tall(root);
    put(root, 0);
  }
  return { all, w: Math.max(...all.map((n) => n.x + n.w)), h: Math.max(...all.map((n) => n.y + n.h)) };
}

const graphEl = $('graph'), world = h('div', { class: 'g-world' }), canvas = h('div', { class: 'g-canvas', role: 'group', 'aria-label': 'Graph of the work' }, world);
const gLines = document.createElementNS(SVG, 'svg');
gLines.setAttribute('aria-hidden', 'true');
world.append(gLines);
const ways = h('div', { class: 'ds-tabs', role: 'radiogroup', 'aria-label': 'Direction' }, [['across', 'Left to right'], ['down', 'Top to bottom']].map(([k, t]) => h('button', { type: 'button', class: 'ds-tab', role: 'radio', 'data-way': k, onclick: () => { localStorage.setItem('fleetos-way', k); held = false; drawGraph(); } }, t)));
graphEl.append(h('div', { class: 'g-bar' }, ways, h('div', { class: 'g-tools' }, btn('Smaller', () => { zoom(0.8); paint(true); }), btn('Larger', () => { zoom(1.25); paint(true); }), btn('Show all', () => { held = true; fit(true); }))),
  canvas, h('p', { class: 'g-says' }, 'A line goes from who gave the work to who does it. A dashed line is a question between agents.'));

const gNodes = new Map(), gPaths = new Map(), unfolded = new Set();
// `held`: the person moved it or made it larger, so it is not fitted again by itself.
let held = false, eye = { x: 0, y: 0, s: 1 }, drawn = null;

function node(key, make) {
  let n = gNodes.get(key);
  if (!n) { n = make(); n.el.style.transition = 'none'; gNodes.set(key, n); world.append(n.el); }
  n.seen = true;
  return n;
}
function agentNode(a, near) {
  const n = node(a.id, () => {
    const c = { mark: h('span', { class: 'row-mark' }), title: h('b'), word: h('span'), says: h('p'), asked: h('p'), acts: h('div') };
    c.el = h('div', { class: 'g-node', ...pressable(() => select(c.id)) }, h('header', {}, c.mark, c.title), c.word, c.says, c.asked, c.acts);
    c.el.addEventListener('focus', () => { if (c.el.matches(':focus-visible')) reveal(c.id); });
    return c;
  });
  n.id = a.id;
  const kind = a.plan ? 'plan' : a.kind || kindOf(a.id), need = needing().find((x) => x.agent === a.id && x.type === 'approval'), talk = board.talks.find((t) => t.from === a.id);
  if (n.kind !== kind) { n.kind = kind; n.mark.replaceChildren(a.plan ? h('i', { class: 'sign plan', 'aria-hidden': 'true' }) : mark(kind, at(a.id)[1])); }
  const tone = toneOf(a);
  set(n.title, nameOf(a));
  set(n.word, stateOf(a));
  n.word.className = `state t-${tone}`;
  set(n.says, need ? askWords(need) : workingOn(a));
  const other = talk && by(talk.to);
  set(n.asked, other ? `Asked ${nameOf(other)}: ${gist(talk.text)}` : '');
  n.asked.hidden = !other;
  fillQuick(n, need);
  n.el.className = `g-node s-${tone}${near && !near.has(a.id) ? ' far' : ''}`;
  n.el.setAttribute('aria-current', String(chosen === a.id));
  n.el.setAttribute('aria-label', `${nameOf(a)}, ${stateOf(a)}`);
  return n;
}
/** A node that stands for several, with a button to show or hide them. */
function foldedNode(key, words, open, far) {
  const n = node(`fold:${key}`, () => {
    const c = { words: h('span'), b: btn('', () => { if (!unfolded.delete(key)) unfolded.add(key); drawGraph(); }) };
    c.el = h('div', { class: 'g-node folded' }, c.words, c.b);
    return c;
  });
  set(n.words, words);
  set(n.b, open ? 'Hide' : 'Show');
  n.el.classList.toggle('far', far);
  return n;
}
/** `id` with everybody above and under it. */
function familyOf_(id) {
  const f = new Set([id]);
  for (let a = by(id); a?.under; a = by(a.under)) f.add(a.under);
  const down = (x) => kidsOf(x).forEach((k) => { if (!f.has(k.id)) { f.add(k.id); down(k.id); } });
  down(id);
  return f;
}

function drawGraph() {
  if (!board || graphEl.offsetParent === null) return;
  for (const n of gNodes.values()) n.seen = false;
  const narrow = canvas.clientWidth < 620, kept = localStorage.getItem('fleetos-way');
  const down = (kept || (narrow ? 'down' : 'across')) === 'down', way = down ? (narrow ? 'stack' : 'down') : 'across';
  const near = chosen && by(chosen) ? familyOf_(chosen) : null, born = (a, b) => (a.born || a.opened || 0) - (b.born || b.opened || 0) || (a.id < b.id ? -1 : 1);
  const tree_ = [];
  const fold_ = (key, list, one, far) => ({ key: `fold:${key}`, n: foldedNode(key, `${list.length} ${one}${list.length === 1 ? '' : 's'}`, unfolded.has(key), far), tone: '', kids: [] });
  /** The nodes of `list`, with those that are `over` in one, unless they are asked for. */
  const nodesOf = (list, over, key, one, far) => {
    const quiet = list.filter((a) => over(a) && !near?.has(a.id)), open = unfolded.has(key);
    const out = list.filter((a) => open || !quiet.includes(a)).map(build);
    return quiet.length ? [...out, fold_(key, quiet, one, far)] : out;
  };
  function build(a) {
    const kids = kidsOf(a.id).sort(born);
    return { key: a.id, n: agentNode(a, near), tone: toneOf(a), kids: nodesOf(kids, (k) => !busy(k), a.id, kids.every((k) => k.word === 'Finished' || busy(k)) ? 'finished worker' : 'worker with nothing to do', Boolean(near) && !near.has(a.id)) };
  }
  const waits = new Set(needing().map((x) => x.agent)), fresh_ = (a) => a.state === 'turn' && now() - a.since < TURN_FOR;
  const you = node('you', () => ({ el: h('div', { class: 'g-node you' }, 'You') }));
  const root = { key: 'you', n: you, tone: '', kids: nodesOf(kidsOf(null).sort(born), (a) => !busy(a) && !waits.has(a.id) && !fresh_(a), '', 'quiet agent', Boolean(near)) };
  for (const [k, n] of gNodes) if (!n.seen) { n.el.remove(); gNodes.delete(k); }
  const measure = (x) => { x.w = x.n.el.offsetWidth; x.h = x.n.el.offsetHeight; tree_.push(x); x.kids.forEach(measure); };
  measure(root);
  const size = placeNodes(root, way), was = drawn;
  drawn = { ...size, way, narrow, root };
  for (const x of tree_) x.n.el.style.transform = `translate(${x.x}px,${x.y}px)`;

  const seen = new Set(), dim = (...ids) => (near && !ids.every((i) => i === 'you' || near.has(i)) ? 0.25 : 1);
  const line = (key, d, cls, opacity) => {
    let p = gPaths.get(key);
    if (!p) { p = document.createElementNS(SVG, 'path'); gPaths.set(key, p); gLines.append(p); }
    if (p.getAttribute('d') !== d) p.setAttribute('d', d);
    p.setAttribute('class', cls);
    p.style.opacity = opacity;
    seen.add(key);
  };
  for (const n of tree_) {
    for (const c of n.kids) {
      const x1 = n.x + n.w, y1 = n.y + n.h / 2, y2 = c.y + c.h / 2, m = (x1 + c.x) / 2, v = n.x + 12, mid = (n.y + n.h + c.y) / 2, top = c.x + c.w / 2, from = n.x + n.w / 2;
      const d = way === 'down' && n === root ? `M${from},${n.y + n.h}C${from},${mid + 14} ${top},${mid - 14} ${top},${c.y}` : down ? `M${v},${n.y + n.h}V${y2 - 9}Q${v},${y2} ${v + 9},${y2}H${c.x}` : `M${x1},${y1}C${m},${y1} ${m},${y2} ${c.x},${y2}`;
      const o = dim(n.key, c.key);
      line(`${n.key}>${c.key}`, d, `e-${c.tone}`, o);
      if (c.tone === 'working') line(`${n.key}>${c.key}>run`, d, 'run', o);
    }
  }
  for (const t of way === 'stack' ? [] : board.talks) {
    const a = tree_.find((n) => n.key === t.from), b = tree_.find((n) => n.key === t.to);
    if (!a || !b) continue;
    const y1 = a.y + a.h / 2, y2 = b.y + b.h / 2 + (down ? 0 : 12), left = b.x < a.x, x1 = down && left ? a.x : a.x + a.w, x2 = down && !left ? b.x : b.x + b.w, o = down ? (x2 - x1) / 2 : 46;
    line(`${t.from}>${t.to}>ask`, `M${x1},${y1}C${x1 + o},${y1} ${down ? x2 - o : x2 + o},${y2} ${x2},${y2}`, 'e-ask', dim(t.from, t.to));
  }
  for (const [k, p] of gPaths) if (!seen.has(k)) { p.remove(); gPaths.delete(k); }
  for (const b of ways.children) b.setAttribute('aria-checked', String((b.dataset.way === 'down') === down));
  const grew = !was || was.w !== size.w || was.h !== size.h || was.way !== way;
  if (!held && grew) fit(); else if (grew) paint();
  requestAnimationFrame(() => { for (const n of gNodes.values()) n.el.style.transition = ''; });
}

// --- Moving it ----------------------------------------------------------------------------------

function paint(ease) {
  const cw = canvas.clientWidth, ch = canvas.clientHeight, edge = 120;
  // Some of it always stays in sight.
  eye.x = Math.max(edge - drawn.w * eye.s, Math.min(cw - edge, eye.x));
  eye.y = Math.max(Math.min(edge, ch / 2) - drawn.h * eye.s, Math.min(ch - edge, eye.y));
  world.classList.toggle('ease', Boolean(ease));
  world.style.transform = `translate(${eye.x}px,${eye.y}px) scale(${eye.s})`;
  canvas.style.backgroundPosition = `${eye.x}px ${eye.y}px`;
}
/** All of it, or when that would be too small to read, from what needs the person on. */
function fit(whole) {
  const cw = canvas.clientWidth, ch = canvas.clientHeight, side = drawn.narrow ? 12 : 28, top = 24, low = drawn.narrow ? 16 : 44;
  if (!cw) return;
  const s = Math.min(1, (cw - side * 2) / drawn.w, (ch - top - low) / drawn.h), rest = (size, room) => Math.max(0, (room - size) / 2);
  if (whole || s >= 0.62) {
    eye = { s: Math.max(s, 0.2), x: rest(drawn.w * s, cw), y: drawn.way === 'across' ? top + rest(drawn.h * s, ch - top - low) : top };
    paint(true);
    return;
  }
  const first = drawn.all.find((n) => n.key === chosen) || drawn.all.find((n) => needing().some((x) => x.agent === n.key)) || drawn.root;
  eye.s = drawn.way === 'stack' ? Math.min(1, (cw - side * 2) / drawn.w) : 0.8;
  const w = drawn.w * eye.s, t = drawn.h * eye.s;
  eye.x = w < cw - side * 2 ? (cw - w) / 2 : Math.min(side, Math.max(cw - side - w, cw / 2 - (first.x + first.w / 2) * eye.s));
  eye.y = t < ch - top - low ? (drawn.way === 'across' ? top + (ch - top - low - t) / 2 : top) : Math.min(top, Math.max(ch - low - t, ch / 2 - (first.y + first.h / 2) * eye.s));
  paint(true);
}
/** Move it only as far as needed to show the node `id`. */
function reveal(id) {
  const n = drawn?.all.find((x) => x.key === id);
  if (!n) return;
  // The browser scrolls to what has the focus; here the world moves and not the canvas.
  canvas.scrollLeft = canvas.scrollTop = 0;
  const x = eye.x + n.x * eye.s, y = eye.y + n.y * eye.s, w = n.w * eye.s, t = n.h * eye.s, cw = canvas.clientWidth, ch = canvas.clientHeight;
  if (x < 24) eye.x += 24 - x; else if (x + w > cw - 24) eye.x -= x + w - cw + 24;
  if (y < 20) eye.y += 20 - y; else if (y + t > ch - 44) eye.y -= y + t - ch + 44;
  paint(true);
}
function zoom(f, cx = canvas.clientWidth / 2, cy = canvas.clientHeight / 2) {
  const s = Math.min(1.6, Math.max(0.2, eye.s * f));
  eye = { s, x: cx - ((cx - eye.x) * s) / eye.s, y: cy - ((cy - eye.y) * s) / eye.s };
  held = true;
}
{
  const fingers = new Map();
  let gap = 0, moved = false;
  canvas.addEventListener('pointerdown', (e) => {
    if (e.button) return;
    if (!fingers.size) moved = false;
    fingers.set(e.pointerId, { x: e.clientX, y: e.clientY, x0: e.clientX, y0: e.clientY });
    gap = 0;
  });
  addEventListener('pointermove', (e) => {
    const p = fingers.get(e.pointerId);
    if (!p || !drawn) return;
    const dx = e.clientX - p.x, dy = e.clientY - p.y;
    if (fingers.size === 2) {
      p.x = e.clientX; p.y = e.clientY;
      const [a, b] = [...fingers.values()], d = Math.hypot(a.x - b.x, a.y - b.y), r = canvas.getBoundingClientRect();
      if (gap) zoom(d / gap, (a.x + b.x) / 2 - r.left, (a.y + b.y) / 2 - r.top);
      gap = d;
      moved = true;
      paint();
      return;
    }
    // A hand that shakes while it presses is no drag.
    if (!moved && Math.hypot(e.clientX - p.x0, e.clientY - p.y0) < 6) return;
    moved = held = true;
    canvas.classList.add('drag');
    eye.x += dx; eye.y += dy;
    p.x = e.clientX; p.y = e.clientY;
    paint();
  });
  const up = (e) => { fingers.delete(e.pointerId); gap = 0; if (!fingers.size) canvas.classList.remove('drag'); };
  addEventListener('pointerup', up);
  addEventListener('pointercancel', up);
  // The end of a drag is no press of what is under the pointer.
  canvas.addEventListener('click', (e) => { if (moved) { e.stopPropagation(); e.preventDefault(); moved = false; } }, true);
  canvas.addEventListener('wheel', (e) => {
    e.preventDefault();
    if (!drawn) return;
    const r = canvas.getBoundingClientRect();
    if (e.ctrlKey || e.metaKey) zoom(Math.exp(-e.deltaY / 200), e.clientX - r.left, e.clientY - r.top);
    else { eye.x -= e.deltaX; eye.y -= e.deltaY; held = true; }
    paint();
  }, { passive: false });
  new ResizeObserver(() => { if (!canvas.clientWidth || !board) return; drawGraph(); if (drawn && !held) fit(); else if (drawn) paint(); if (chosen) reveal(chosen); }).observe(canvas);
}
