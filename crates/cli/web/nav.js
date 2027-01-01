'use strict';
// Where one is, and going back (specs/web-console.md R-043 to R-045). Each place has an address:
// `#/work/claude.shop.w1/changes`. The browser's own history has the order, so its Back, a swipe and the
// buttons of the page are the same thing.

const PLACES = ['work', 'pages', 'week', 'hosts', 'history', 'search'];
// Those without a list beside them.
const WHOLE = ['history', 'search'];
const slug = (tab) => tab.toLowerCase().replace(/[^a-z0-9]+/g, '-');

/** The address of a place: its view, what is chosen in it, and its tab. */
const addressOf = ({ view: v, id, tab }) => `#/${[v, id, id && tab && slug(tab)].filter(Boolean).map(encodeURIComponent).join('/')}`;
/** The place of an address; none when it is not one of this page. */
function placeAt(hash) {
  if (!hash.startsWith('#/')) return null;
  let parts;
  try { parts = hash.slice(2).split('/').map(decodeURIComponent); } catch { return null; }
  const [v, id, tab] = parts;
  return PLACES.includes(v) ? { view: v, id: id || null, tab: tab || null } : null;
}

let place = { view: 'work', id: null, tab: null };
// The step of the browser's history that is shown, and where each was scrolled to.
let step = history.state?.n || 0;
const seats = new Map();
try { for (const [k, v] of JSON.parse(sessionStorage.getItem('fleetos-seats')) || []) seats.set(k, v); } catch { /* none kept */ }
let top_ = Math.max(step, ...seats.keys());
if (!history.state?.n) { step = ++top_; history.replaceState({ n: step }, '', location.href); }
addEventListener('pagehide', () => { keepSeat(); try { sessionStorage.setItem('fleetos-seats', JSON.stringify([...seats].slice(-60))); } catch { /* no room */ } });

const SCROLLED = ['side', 'main', 'pane', 'week'];
/** Remember where everything is scrolled to. At the end of a conversation it stays at its end. */
function keepSeat() {
  const seat = {};
  for (const k of SCROLLED) { const el = $(k); if (el.scrollTop > 0) seat[k] = el.scrollTop; }
  const p = $('pane');
  seat.end = p.scrollHeight - p.scrollTop - p.clientHeight < 60;
  seats.set(step, seat);
}
/** Scroll back to where the step was. What is still being read grows into it. */
function takeSeat() {
  const seat = seats.get(step);
  for (const k of ['side', 'main', 'week']) $(k).scrollTop = seat?.[k] || 0;
  const w = windows.get('pane'), want = seat?.pane || 0;
  if (!seat || (seat.end && w?.view?.hold)) return;
  w?.view?.hold?.();
  const p = $('pane'), to = () => { p.scrollTop = want; return p.scrollTop >= want - 1; };
  if (to() || !p.firstElementChild) return;
  const grows = new ResizeObserver(() => { if (to()) grows.disconnect(); });
  grows.observe(p.firstElementChild);
  // The person scrolls: then it is theirs.
  p.addEventListener('wheel', () => grows.disconnect(), { once: true, passive: true });
  p.addEventListener('touchmove', () => grows.disconnect(), { once: true, passive: true });
}

// Whether what is pressed is on a page, and not in the list beside it: then its page has a way back.
let onPage = false;
addEventListener('click', (e) => { onPage = Boolean(e.target.closest?.('#pane, #week, #sheets')); }, true);

/** Go to a place. `auto`: the page chose it, not the person, so it is no step. `at`: what to show in it. */
function go(to, { auto = false, at = null } = {}) {
  to = { view: to.view, id: to.id || null, tab: to.tab || null };
  // The settings of a computer are a page of their own; the tabs of an agent are not.
  if (to.view === place.view && to.id === place.id && (to.view !== 'hosts' || to.tab === place.tab) && !auto) {
    closeSheets();
    document.body.classList.toggle('inside', Boolean(to.id));
    if (at || (to.tab && to.tab !== place.tab)) windows.get('pane')?.show?.(to.tab || 'Conversation', at || {});
    return;
  }
  keepSeat();
  const from = onPage && !auto && place.view ? { ...place } : null;
  onPage = false;
  if (auto) history.replaceState({ n: step, auto: true }, '', addressOf(to));
  else {
    // The list, or the graph, is the step before what was chosen in it.
    const list = Boolean(to.id) && !place.id && to.view === place.view;
    step = ++top_;
    history.pushState({ n: step, from, list }, '', addressOf(to));
  }
  arrive(to, { at, inside: !auto && Boolean(to.id) });
}
/** The tab of the page changed: the address says so, and it is no step. */
function tabChanged(tab) {
  place = { ...place, tab };
  history.replaceState(history.state, '', addressOf(place));
}
addEventListener('popstate', () => {
  // A new address of the console was opened in this tab.
  if (/t=[0-9a-f]{64}/.test(location.hash)) { TOKEN = takeToken(); location.reload(); return; }
  keepSeat();
  if (!history.state?.n) { step = ++top_; history.replaceState({ n: step }, '', location.href); } else step = history.state.n;
  const to = placeAt(location.hash) || { view: 'work', id: null, tab: null };
  arrive(to, { inside: Boolean(to.id) && !history.state.auto });
  takeSeat();
});

/** A place in words, for the button that goes back to it. */
function placeName({ view: v, id, tab }) {
  if (v === 'week') return id ? short(id) : 'Automations';
  if (v === 'history') return 'History';
  if (v === 'search') return 'Search';
  if (v === 'pages') return id ? 'the page' : 'Pages';
  if (v === 'hosts') return !id ? 'Computers' : id === 'add' ? 'Add a computer' : tab === 'settings' ? `Settings of ${pc(id)}` : pc(id);
  if (!id) return 'the list';
  if (id === 'new') return 'New work';
  if (id.startsWith('plan:')) return planOf(id.slice(5))?.name || 'the plan';
  if (id.startsWith('auto:')) return short(id.slice(5));
  return by(id) ? nameOf(by(id)) : short(id);
}
/** To the list this was chosen in: a step back when that is where it is. */
const leave = () => { if (history.state?.list) history.back(); else go({ view: place.view }); };
/** The top of a page: the way back to the page it was opened from, by name, or on a phone to the list; over a graph, a way to close it. */
function back() {
  const from = history.state?.from;
  const words = from ? `Back to ${placeName(from)}` : place.view === 'hosts' ? 'Back to Computers' : place.view === 'pages' ? 'Back to Pages' : WHOLE.includes(place.view) ? 'Back to Work' : 'Back to the list';
  const press = () => { if (from) history.back(); else if (WHOLE.includes(place.view)) go({ view: 'work' }); else leave(); };
  return h('div', { class: `nav${from ? ' named' : ''}` }, btn(words, press, 'back'), btn('Close', leave, 'shut'));
}
