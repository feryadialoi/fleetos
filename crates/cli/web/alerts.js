'use strict';
// Alerts to this phone or computer (specs/alerts.md). `alertsView(box)` fills `box` with the
// button, the devices, "Send a try" and what to do where the browser cannot. Calling it again
// with the same box only brings what is shown up to date.

const ALERTS_DEVICE = 'fleetos-alert-device';
const ALERTS_ADDRESS = 'fleetos-alert-address';
// A page in front says so again before the server forgets it (90 s): no event says that a tab was killed.
const ALERTS_FRONT_EVERY = 45000;

const alertsCan = () => window.isSecureContext && 'serviceWorker' in navigator && 'PushManager' in window && 'Notification' in window;
const alertsApple = () => /iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
const alertsInstalled = () => matchMedia('(display-mode: standalone)').matches || navigator.standalone === true;
const alertsId = () => localStorage.getItem(ALERTS_DEVICE) || '';

/** What this device is called in the list, from its browser. */
function alertsName() {
  const ua = navigator.userAgent;
  const os = /iPhone/.test(ua) ? 'iPhone' : /iPad/.test(ua) ? 'iPad' : /Android/.test(ua) ? 'Android' : /Mac OS X/.test(ua) ? 'Mac' : /Windows/.test(ua) ? 'Windows' : /Linux/.test(ua) ? 'Linux' : 'Device';
  const browser = /Edg\//.test(ua) ? 'Edge' : /Firefox\//.test(ua) ? 'Firefox' : /Chrome\//.test(ua) ? 'Chrome' : /Safari\//.test(ua) ? 'Safari' : '';
  return browser && !/iPhone|iPad/.test(ua) ? `${os}, ${browser}` : os;
}

const alertsBytes = (text) => {
  const raw = atob((text + '='.repeat((4 - (text.length % 4)) % 4)).replace(/-/g, '+').replace(/_/g, '/'));
  return Uint8Array.from(raw, (c) => c.charCodeAt(0));
};
const alertsSame = (a, b) => a && a.byteLength === b.byteLength && new Uint8Array(a).every((x, i) => x === b[i]);

let alertsReady = null;
/** The service worker of this page, registered once. */
const alertsWorker = () => (alertsReady ??= navigator.serviceWorker.register('/sw.js').then(() => navigator.serviceWorker.ready));

/** Have alerts come to this browser, which allows them already. */
async function alertsSignUp() {
  const reg = await alertsWorker();
  const { key } = await call('alerts', { op: 'key' });
  const want = alertsBytes(key);
  let sub = await reg.pushManager.getSubscription();
  // Made for another key of the server: it cannot be used any more.
  if (sub && !alertsSame(sub.options.applicationServerKey, want)) { await sub.unsubscribe(); sub = null; }
  sub ??= await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: want });
  const j = sub.toJSON();
  const { id } = await call('alerts', { op: 'add', name: alertsName(), endpoint: j.endpoint, p256dh: j.keys.p256dh, auth: j.keys.auth });
  localStorage.setItem(ALERTS_DEVICE, id);
  localStorage.setItem(ALERTS_ADDRESS, j.endpoint);
}
/** A browser can give its push address up for another, and then alerts would stop without a word. */
async function alertsMend() {
  const old = alertsId();
  if (!old || !alertsCan() || Notification.permission !== 'granted') return;
  const sub = await (await alertsWorker()).pushManager.getSubscription();
  if (sub?.endpoint === localStorage.getItem(ALERTS_ADDRESS)) return;
  await alertsSignUp();
  if (alertsId() !== old) await call('alerts', { op: 'remove', id: old });
}

/** Words for what went wrong, and what to do. */
function alertsWhy(e) {
  if (e?.name === 'NotAllowedError') return 'Your browser blocks alerts from this page, so this device gets none. Allow them in its site settings, then press the button.';
  if (e?.name === 'AbortError') return 'The push service of your browser did not answer. Check the internet connection and press the button again.';
  return e?.message || 'Something went wrong. Press the button again.';
}

// --- This page in front: no alert goes to a device that has it -------------------------------

function alertsFront(front) {
  const id = alertsId();
  if (!id) return;
  // keepalive: the last word of a page that is closing is still sent.
  fetch('/api/call', { method: 'POST', keepalive: true, headers: headers(), body: JSON.stringify({ method: 'alerts', params: { op: 'front', id, front } }) }).catch(() => {});
}
let alertsBeat = 0;
function alertsKeep() {
  clearInterval(alertsBeat);
  alertsFront(!document.hidden);
  if (!document.hidden) alertsBeat = setInterval(() => alertsFront(true), ALERTS_FRONT_EVERY);
}
// After app.js, which has `headers`.
addEventListener('load', () => {
  alertsKeep();
  // Without a connection it is tried again when the page is opened next.
  alertsMend().catch(() => {});
  document.addEventListener('visibilitychange', alertsKeep);
  addEventListener('pagehide', () => alertsFront(false));
});

// --- The box ---------------------------------------------------------------------------------

const alertsBoxes = new WeakMap();

function alertsView(box) {
  if (alertsBoxes.has(box)) return alertsBoxes.get(box)();
  const state = h('p', { class: 'alerts-state' });
  const toggle = h('button', { type: 'button', class: 'ds-btn ds-btn-primary', onclick: () => flip() });
  const note = h('p', { class: 'alerts-note', role: 'status' });
  const help = h('p', { class: 'alerts-help' });
  const list = h('ul', { class: 'alerts-devices', 'aria-label': 'Devices that get alerts' });
  const empty = h('p', { class: 'alerts-help' }, 'No device gets alerts yet.');
  box.replaceChildren(h('div', { class: 'alerts' }, state, h('div', { class: 'alerts-row' }, toggle), note, help, empty, list));
  const rows = new Map();
  let on = false, busy = false;

  const say = (text, bad = false) => { set(note, text); note.classList.toggle('bad', bad); };

  /** What the browser cannot do here, and what to do about it. */
  function blocked() {
    if (alertsCan()) return '';
    if (!window.isSecureContext) return 'Alerts need a secure address. Open this page over https.';
    if (alertsApple() && !alertsInstalled()) return 'On an iPhone or iPad, alerts work from the Home Screen only. In Safari tap Share, choose Add to Home Screen, then open FleetOS from its icon and come back here.';
    return 'This browser cannot show alerts. Use a current Chrome, Edge, Firefox or Safari.';
  }

  function row(d) {
    let r = rows.get(d.id);
    if (!r) {
      r = { name: h('span', { class: 'alerts-name' }), last: h('span', { class: 'alerts-last' }), note: h('span', { class: 'alerts-note', role: 'status' }) };
      r.tryBtn = btn('Send a try', () => trying(d.id, r));
      r.removeBtn = btn('Remove', () => removing(d.id, r));
      r.li = h('li', { class: 'alerts-device' }, r.name, r.last, h('span', { class: 'alerts-actions' }, r.tryBtn, r.removeBtn), r.note);
      rows.set(d.id, r);
    }
    set(r.name, d.id === alertsId() ? `${d.name} (this device)` : d.name);
    set(r.last, d.last_at ? `Last alert ${day(d.last_at)} at ${hm(d.last_at)}` : 'No alert yet');
    return r;
  }

  async function refresh() {
    const why = blocked();
    let devices = [];
    try {
      devices = await call('alerts', { op: 'list' });
    } catch (e) {
      say(`The devices could not be read. ${alertsWhy(e)}`, true);
    }
    let sub = null;
    if (alertsCan()) sub = await (await alertsWorker().catch(() => null))?.pushManager.getSubscription().catch(() => null);
    on = Boolean(sub) && devices.some((d) => d.id === alertsId());
    set(state, on ? 'Alerts are on for this device.' : 'Alerts are off for this device.');
    set(toggle, on ? 'Turn off alerts on this device' : 'Turn on alerts on this device');
    toggle.disabled = busy || Boolean(why);
    // Taken back in the browser: this device gets nothing until it is allowed again.
    const denied = alertsCan() && Notification.permission === 'denied';
    const iphone = alertsApple() ? '' : 'For an iPhone: open this page in Safari, tap Share, choose Add to Home Screen, and turn alerts on from its icon.';
    set(help, why || (denied ? 'Your browser blocks alerts from this page, so this device gets none. Allow them in its site settings, then press the button.' : iphone));
    help.hidden = !help.textContent;
    empty.hidden = devices.length > 0;
    const kept = new Set(devices.map((d) => d.id));
    for (const [id, r] of rows) if (!kept.has(id)) { r.li.remove(); rows.delete(id); }
    // In order, and only moved when it is not in its place.
    devices.forEach((d, i) => { const r = row(d); if (list.children[i] !== r.li) list.insertBefore(r.li, list.children[i] || null); });
  }

  async function turnOn() {
    const permission = await Notification.requestPermission();
    if (permission !== 'granted') throw Object.assign(new Error('not allowed'), { name: 'NotAllowedError' });
    await alertsSignUp();
    alertsKeep();
  }

  /** This browser stops getting pushes, and forgets which device it is. */
  async function leave() {
    const sub = await (await alertsWorker()).pushManager.getSubscription();
    await sub?.unsubscribe();
    localStorage.removeItem(ALERTS_DEVICE);
    localStorage.removeItem(ALERTS_ADDRESS);
  }

  async function turnOff() {
    // The server first: when it fails, the browser still has its subscription and the button can be pressed again.
    const id = alertsId();
    if (id) await call('alerts', { op: 'remove', id });
    await leave();
  }

  async function flip() {
    busy = true;
    toggle.disabled = true;
    say('');
    try {
      if (on) await turnOff();
      else { await turnOn(); say('Press "Send a try" to see one.'); }
    } catch (e) {
      // A refusal in the browser is already said under the button.
      say(alertsCan() && Notification.permission === 'denied' && e?.name === 'NotAllowedError' ? '' : alertsWhy(e), true);
    } finally {
      busy = false;
      await refresh();
    }
  }

  async function trying(id, r) {
    r.tryBtn.disabled = true;
    set(r.note, 'Sending...');
    r.note.classList.remove('bad');
    try {
      await call('alerts', { op: 'try', id });
      set(r.note, 'Sent. It should show in a moment.');
    } catch (e) {
      set(r.note, e.message);
      r.note.classList.add('bad');
    } finally {
      r.tryBtn.disabled = false;
      refresh();
    }
  }

  async function removing(id, r) {
    r.removeBtn.disabled = true;
    try {
      await call('alerts', { op: 'remove', id });
      // Its own browser stops too, when this is it.
      if (id === alertsId()) { await leave(); say(''); }
    } catch (e) {
      set(r.note, e.message);
      r.note.classList.add('bad');
    } finally {
      r.removeBtn.disabled = false;
      refresh();
    }
  }

  alertsBoxes.set(box, refresh);
  // Allowed or taken back in the browser's own settings: the box says so when it happens.
  navigator.permissions?.query({ name: 'notifications' }).then((p) => p.addEventListener('change', () => refresh())).catch(() => {});
  refresh();
}
