// Pictures and files in a message (specs/message-files.md): chosen, pasted or dropped, named
// before they are sent, and drawn in the conversation. Loaded after lists.js.
'use strict';

const FILES_MAX = 10, FILE_BYTES = 10 * 1048576;
const filesSize = (n) => (n < 1024 ? `${n} B` : n < 1048576 ? `${Math.round(n / 1024)} KB` : `${(n / 1048576).toFixed(1)} MB`);

/**
 * The strip of the files chosen for one message, with "Add a file" at its end. Put it under the
 * box the message is written in. `changed()` is told when files are added or taken out.
 */
function filesBox(changed = () => {}) {
  const list = h('ul', { class: 'files-list' }), why = h('p', { class: 'ds-error files-why', role: 'alert', hidden: true });
  const pick = h('input', { type: 'file', multiple: true, class: 'files-pick', tabindex: '-1', 'aria-hidden': 'true' });
  const add = h('button', { type: 'button', class: 'ds-btn ds-btn-sm files-add', onclick: () => pick.click() }, 'Add a file');
  const box = h('div', { class: 'files-box' }, list, add, pick, why);
  box.files = { chosen: [], list, why, changed };
  pick.addEventListener('change', () => { filesAdd(box, pick.files); pick.value = ''; });
  return box;
}

function filesSay(box, text) {
  set(box.files.why, text);
  box.files.why.hidden = !text;
}

/** Add what was chosen, pasted or dropped. */
function filesAdd(box, files) {
  const refused = [];
  for (const file of [...files]) {
    const name = file.name || 'picture.png';
    if (box.files.chosen.length >= FILES_MAX) { refused.push(`A message takes at most ${FILES_MAX} files.`); break; }
    if (file.size > FILE_BYTES) { refused.push(`${name} is ${filesSize(file.size)}. A file is at most 10 MB.`); continue; }
    if (box.files.chosen.some((o) => o.file.name === file.name && o.file.size === file.size && o.file.lastModified === file.lastModified)) {
      refused.push(`${name} is there already.`);
      continue;
    }
    const one = { file, name, sent: new Map() };
    const note = h('small', {}, filesSize(file.size));
    const small = h('span', { class: 'files-small', 'aria-hidden': 'true' });
    if (/^image\/(png|jpeg|gif|webp)$/.test(file.type)) {
      const reader = new FileReader();
      reader.onload = () => small.replaceWith(h('img', { class: 'files-small', src: reader.result, alt: '' }));
      reader.readAsDataURL(file);
    }
    one.row = h('li', {}, small, h('span', { class: 'files-name' }, h('b', {}, name), note),
      h('button', { type: 'button', class: 'ds-btn ds-btn-sm files-remove', 'aria-label': `Remove ${name}`, onclick: () => filesRemove(box, one) }, 'Remove'));
    one.note = note;
    box.files.chosen.push(one);
    box.files.list.append(one.row);
  }
  filesSay(box, refused.join(' '));
  box.files.changed();
}

function filesRemove(box, one) {
  box.files.chosen.splice(box.files.chosen.indexOf(one), 1);
  one.row.remove();
  filesSay(box, '');
  box.files.changed();
}

const filesCount = (box) => box.files.chosen.length;

/** Take every file out, once the message is sent. */
function filesClear(box) {
  box.files.chosen = [];
  box.files.list.replaceChildren();
  filesSay(box, '');
  box.files.changed();
}

/** Take a paste or a drop on `area`, the box of the message or what is around it, into `box`. */
function filesConnect(box, area) {
  area.addEventListener('paste', (e) => {
    const got = [...(e.clipboardData?.files || [])];
    // What is copied out of a document comes as words and as a picture of them: the words count.
    if (!got.length || e.clipboardData.getData('text/plain')) return;
    e.preventDefault();
    filesAdd(box, got);
  });
  const carries = (e) => [...(e.dataTransfer?.types || [])].includes('Files');
  area.addEventListener('dragover', (e) => {
    if (!carries(e)) return;
    e.preventDefault();
    area.classList.add('files-over');
  });
  area.addEventListener('dragleave', (e) => { if (!area.contains(e.relatedTarget)) area.classList.remove('files-over'); });
  area.addEventListener('drop', (e) => {
    area.classList.remove('files-over');
    if (!carries(e)) return;
    e.preventDefault();
    filesAdd(box, e.dataTransfer.files);
  });
}

/**
 * Put the files on the computer of `agent`, or of `host` for work not started yet, and give their
 * ids for `/api/tell` or `/api/start`. When one cannot be put, the strip says why and this throws.
 */
async function filesOf(box, agent = '', host = '') {
  const where = new URLSearchParams(agent ? { agent } : host ? { host } : {}).toString();
  const ids = [];
  for (const one of [...box.files.chosen]) {
    if (!one.sent.has(where)) {
      set(one.note, `${filesSize(one.file.size)}, sending`);
      const q = new URLSearchParams(where);
      q.set('name', one.name);
      try {
        const res = await fetch(`/api/file?${q}`, { method: 'POST', headers: { ...headers(), 'content-type': 'application/octet-stream' }, body: one.file })
          .catch(() => { throw new Error('FleetOS does not answer.'); });
        const got = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(got.error || `${res.status} ${res.statusText}`);
        one.sent.set(where, got.id);
      } catch (e) {
        filesSay(box, `${one.name} was not sent. ${e.message} Send again, or remove it.`);
        throw e;
      } finally {
        set(one.note, filesSize(one.file.size));
      }
    }
    ids.push(one.sent.get(where));
  }
  return ids;
}

/** The files of a message as the conversation shows them. `agent` is whose conversation it is. */
function fileCards(files, agent = '') {
  if (!files?.length) return null;
  return h('div', { class: 'files-cards' }, files.map((f) => {
    const q = new URLSearchParams({ id: f.id, agent });
    if (typeof TOKEN === 'string' && TOKEN) q.set('t', TOKEN);
    const src = `/api/file?${q}`;
    const words = h('span', { class: 'files-name' }, h('b', {}, f.name), h('small', {}, filesSize(f.size)));
    if (!/^image\/(png|jpeg|gif|webp)$/.test(f.type)) {
      return h('a', { class: 'files-card', href: src, download: f.name }, words, h('span', { class: 'files-get' }, 'Download'));
    }
    const img = h('img', { src, alt: f.name, loading: 'lazy' });
    img.addEventListener('error', () => img.replaceWith(h('span', { class: 'ds-error' }, 'This picture is no longer kept.')));
    return h('a', { class: 'files-card files-picture', href: src, target: '_blank', rel: 'noopener' }, img, words);
  }));
}
