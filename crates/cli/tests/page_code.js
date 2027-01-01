// Checks functions of the web console that need no page: node page_code.js <web folder> <name of the check>
'use strict';
const assert = require('assert');
const fs = require('fs');
const vm = require('vm');
const [, , web, check] = process.argv;

/** The functions and constants `names` of `file`, each from its own text, without the rest of the file. An object at the end stands in for the rest. */
function take(file, ...names) {
  const rest = typeof names.at(-1) === 'object' ? names.pop() : {};
  const text = fs.readFileSync(`${web}/${file}`, 'utf8');
  const parts = names.map((n) => {
    const found = text.match(new RegExp(`^(?:(?:async )?function ${n}\\([\\s\\S]*?\\n}\\n|const ${n} = .*\\n)`, 'm'));
    assert(found, `${file} has no ${n} at its top level`);
    return found[0];
  });
  return vm.runInNewContext(`${parts.join('\n')}\n({ ${names.join(', ')} })`, rest);
}
// Values of another context have other prototypes.
const same = (got, want, why) => assert.deepStrictEqual(JSON.parse(JSON.stringify(got)), want, why);

const checks = {
  time() {
    const { timeOf, covered } = take('tools.js', 'covered', 'timeOf');
    same(covered([[0, 10], [5, 12], [20, 30], [21, 22]]), 22);
    same(covered([]), 0);
    const call = (at, kind, took_ms, state = 'ok') => ({ at, call: { kind, took_ms, state } });
    const t = timeOf([call(0, 'run', 1000), call(500, 'read', 1000), call(4000, 'run', 0, 'running')], 0, 5000);
    same(t, { whole: 5000, tools: 2500, kinds: [{ kind: 'run', n: 2, ms: 2000 }, { kind: 'read', n: 1, ms: 1000 }] });
  },
  notes() {
    const { numbered, placeNote, notesMessage } = take('notes.js', 'numbered', 'placeNote', 'notesMessage');
    const before = numbered(['@@ -1,3 +1,4 @@', ' a', '+b', '-c', ' d']);
    same(before.map((l) => l.n), [null, 1, 2, 3, 3], 'a removed line has the number of the line that follows');
    const note = { path: 'src/a.rs', from: 2, to: 2, lines: ['+b'], text: 'Say why.' };
    assert.strictEqual(placeNote(note, before), 2);
    // The agent put a line above it: the note moves with its line.
    const after = numbered(['@@ -1,3 +1,5 @@', '+new', ' a', '+b', ' d']);
    assert.strictEqual(after[placeNote(note, after)].n, 3);
    assert.strictEqual(placeNote(note, numbered(['@@ -1 +1 @@', '+other'])), -1);
    // The same line twice: the nearest is meant.
    assert.strictEqual(placeNote({ ...note, from: 9 }, numbered(['@@ -1 +1 @@', '+b', '@@ -9 +9 @@', '+b'])), 3);
    const text = notesMessage([note, { path: 'web/b.js', from: 7, to: 9, lines: ['+x', '+y'], text: 'Shorter.', gone: true }]);
    assert(text.startsWith('2 notes on your changes.'), text);
    assert(text.includes('src/a.rs, line 2:\n> +b\nSay why.'), text);
    assert(text.includes('web/b.js, lines 7 to 9 (these lines changed since):\n> +x\n> +y\nShorter.'), text);
  },
  order() {
    const { inOrder, goneFrom } = take('talk.js', 'inOrder', 'goneFrom');
    const ids = (list) => inOrder(list).map((i) => i.id);
    const call = (id, c) => ({ id, call: { call: c } });
    same(ids([call(1, 'a'), { id: 2, said: { text: 'I will look.', before: 'a' } }, call(3, 'b')]), [2, 1, 3], 'told late, it stands before its call');
    same(ids([{ id: 1, said: { before: 'a' } }, call(2, 'a'), { id: 3, said: { before: null } }]), [1, 2, 3], 'told in time, it stays');
    same(ids([{ id: 5, said: { before: 'not read yet' } }, { id: 4 }]), [4, 5], 'its call is not read: it stays');
    same(goneFrom([{ id: 1 }, { id: 9, note: { gone: 3 } }]), [[3, 9]]);
    same(goneFrom([{ id: 9, note: { gone: 3 } }, { id: 12, note: { gone: 5 } }, { id: 13, note: { undid: [5] } }]), [[3, 9]]);
    same(goneFrom([{ id: 9, note: { gone: 3 } }, { id: 13, note: { undid: 3 } }]), []);
  },
  places() {
    const { addressOf, placeAt } = take('nav.js', 'PLACES', 'slug', 'addressOf', 'placeAt');
    for (const [place, address] of [
      [{ view: 'work', id: 'claude.shop.w1', tab: 'Tool calls' }, '#/work/claude.shop.w1/tool-calls'],
      [{ view: 'work', id: 'plan:12@my laptop', tab: null }, '#/work/plan%3A12%40my%20laptop'],
      [{ view: 'search', id: 'a/b 50%', tab: null }, '#/search/a%2Fb%2050%25'],
      [{ view: 'hosts', id: null, tab: null }, '#/hosts'],
    ]) {
      assert.strictEqual(addressOf(place), address);
      same(placeAt(address), { ...place, tab: place.tab && place.tab.toLowerCase().replace(' ', '-') });
    }
    for (const wrong of ['', '#t=00', '#/', '#/nowhere/x', '#/work/%E0%A4%A']) assert.strictEqual(placeAt(wrong), null, wrong);
  },
  graph() {
    const { placeNodes } = take('graph.js', 'NODE', 'placeNodes');
    const node = (key, h, ...kids) => ({ key, w: 256, h, kids });
    for (const way of ['across', 'down', 'stack']) {
      const root = node('you', 40, node('a', 90, node('a1', 60), node('a2', 200)), node('b', 90), node('c', 60));
      const { all, w, h } = placeNodes(root, way);
      assert.strictEqual(all.length, 6);
      for (const n of all) {
        assert(n.x >= 0 && n.y >= 0 && n.x + n.w <= w && n.y + n.h <= h, `${way}: ${n.key} is outside`);
        for (const o of all) assert(n === o || n.x + n.w <= o.x || o.x + o.w <= n.x || n.y + n.h <= o.y || o.y + o.h <= n.y, `${way}: ${n.key} lies on ${o.key}`);
      }
    }
  },
  options() {
    const { splitArgs } = take('args.js', 'splitArgs');
    same(splitArgs('--mascot red --nickname "Long name"'), ['--mascot', 'red', '--nickname', 'Long name']);
    same(splitArgs('   '), []);
  },
  async alerts() {
    const kept = new Map([['fleetos-alert-device', 'd1'], ['fleetos-alert-address', 'https://push/old']]), calls = [];
    const sub = { endpoint: 'https://push/old' };
    const { alertsMend } = take('alerts.js', 'ALERTS_DEVICE', 'ALERTS_ADDRESS', 'alertsId', 'alertsMend', {
      localStorage: { getItem: (k) => kept.get(k) ?? null }, Notification: { permission: 'granted' }, alertsCan: () => true,
      alertsWorker: async () => ({ pushManager: { getSubscription: async () => sub } }),
      alertsSignUp: async () => { calls.push('add'); kept.set('fleetos-alert-device', 'd2').set('fleetos-alert-address', sub.endpoint); },
      call: async (method, { op, id }) => calls.push(`${op} ${id}`),
    });
    await alertsMend();
    same(calls, [], 'the same address: nothing to do');
    sub.endpoint = 'https://push/new';
    await alertsMend();
    same(calls, ['add', 'remove d1']);
    kept.clear();
    await alertsMend();
    same(calls.length, 2, 'alerts are off here: they stay off');
  },
};
Promise.resolve(checks[check]()).catch((e) => { console.error(e); process.exit(1); });
