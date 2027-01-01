'use strict';
// The agent's own terminal on its page (specs/conversation.md R-007). Leaving it leaves the agent
// running. The screen has the size of the viewer used last, which may be another one than this.

// After a change of size the old screen comes first and then the agent's own drawing of the new one.
// Both are shown as one, once nothing came for SETTLED, and after LATEST in any case.
const SETTLED = 50, LATEST = 300;
// A window that is being dragged larger is measured once it stops: each size is drawn anew.
const STOPPED = 120;

/** Show the terminal of `worker` in `box`. Gives `close()`. */
function terminalView(box, worker) {
  const screen = h('div', { class: 'term-screen' }), note = h('p', { class: 'term-note joining', role: 'status' }, 'Joining its terminal');
  const el = h('div', { class: 'term' }, screen, note);
  box.replaceChildren(el);
  const term = new window.Terminal({ cursorBlink: true, fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace', fontSize: 12.5, theme: { background: '#0a0b10', foreground: '#d9dcec' } });
  const fit = new window.FitAddon.FitAddon(), base = term.options.fontSize;
  term.loadAddon(fit);
  term.open(screen);
  fit.fit();

  // What fits here, and what the screen has.
  let own = { rows: term.rows, cols: term.cols }, has = own;
  const same = (a, b) => a.rows === b.rows && a.cols === b.cols;
  let joined = false, ended = false, stop = 0;

  /** The screen as it is, smaller when it would not fit. It never changes what is around it. */
  function lay() {
    const font = Math.max(5, base * Math.min(1, own.cols / has.cols, own.rows / has.rows));
    if (term.options.fontSize !== font) term.options.fontSize = font;
    if (!same(has, { rows: term.rows, cols: term.cols })) term.resize(has.cols, has.rows);
    note.classList.remove('joining');
    set(note, 'It has the size of another window now. Type here to fit it to this one.');
    note.hidden = same(has, own) || !joined;
  }

  // --- What it shows

  let parts = [], settling = 0, began = 0;
  function showAll() {
    clearTimeout(settling);
    settling = 0;
    joined = true;
    lay();
    const all = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let to = 0;
    for (const p of parts) { all.set(p, to); to += p.length; }
    parts = [];
    term.write(all);
  }
  function settle() {
    if (!settling) began = performance.now();
    clearTimeout(settling);
    settling = setTimeout(showAll, Math.max(0, Math.min(SETTLED, began + LATEST - performance.now())));
  }
  function got(kind, data) {
    if (kind === 1 && data.length === 4) {
      has = { rows: (data[0] << 8) | data[1], cols: (data[2] << 8) | data[3] };
      settle();
    } else if (kind === 0) {
      if (!settling) { term.write(data); return; }
      parts.push(data);
      settle();
    }
  }

  // --- The connection

  const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/attach?${new URLSearchParams({ t: TOKEN, worker, rows: own.rows, cols: own.cols })}`);
  ws.binaryType = 'arraybuffer';
  const encoder = new TextEncoder();
  function put(kind, bytes) {
    if (ws.readyState !== WebSocket.OPEN) return;
    const msg = new Uint8Array(bytes.length + 1);
    msg[0] = kind;
    msg.set(bytes, 1);
    ws.send(msg);
  }
  function close() {
    if (ended) return;
    ended = true;
    clearTimeout(settling);
    clearTimeout(stop);
    watch.disconnect();
    ws.close();
    term.dispose();
  }
  function over(text, again) {
    if (ended) return;
    close();
    box.replaceChildren(h('div', { class: 'term-over' }, h('p', { class: 'prose' }, text), again && h('div', { class: 'acts' }, btn('Join again', () => { view.close = terminalView(box, worker).close; }, 'ds-btn-primary'))));
  }
  ws.onmessage = (m) => {
    if (typeof m.data === 'string') { over(JSON.parse(m.data).error || 'It ended.'); return; }
    const data = new Uint8Array(m.data);
    got(data[0], data.subarray(1));
  };
  ws.onclose = () => over('The connection to its terminal closed. It keeps running.', true);
  // The window here changed while it was joining.
  ws.onopen = () => measure();
  term.onData((d) => put(0, encoder.encode(d)));
  term.onBinary((d) => put(0, Uint8Array.from(d, (c) => c.charCodeAt(0))));

  // --- The size of this window

  let told = own;
  function measure() {
    if (ended || !screen.clientWidth || !screen.clientHeight) return;
    const font = term.options.fontSize;
    if (font !== base) term.options.fontSize = base;
    own = fit.proposeDimensions() || own;
    if (font !== base) term.options.fontSize = font;
    // Only a size that is new here is asked for: another window keeps the one it has.
    if (!same(own, told) && ws.readyState === WebSocket.OPEN) {
      told = own;
      put(1, new Uint8Array([own.rows >> 8, own.rows & 255, own.cols >> 8, own.cols & 255]));
    }
    if (joined) lay();
  }
  const watch = new ResizeObserver(() => { clearTimeout(stop); stop = setTimeout(measure, STOPPED); });
  watch.observe(screen);
  term.focus();
  const view = { close };
  return { close: () => view.close() };
}
