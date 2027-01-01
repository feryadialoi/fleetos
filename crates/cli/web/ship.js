'use strict';
// From work to pull request (specs/ship.md): `shipView(box, task)` fills `box`, which sits above the
// changed files of a task, with where its work is in git, a form to commit the files of the agent, a form
// to open the pull request, and the checks of an open one, with what to send back to the agent.
// Everything is kept and changed in place: a selection, a half-typed message and a scroll place stay.
// Text from GitHub and from the agent goes in as text, never as markup.

const SHIPS = new Set();
const shipCall = (task, op, more = {}) => post('/api/ship', { id: task, op, ...more });
const many = (n, one, more) => `${n} ${n === 1 ? one : more}`;
/** An address GitHub gave, when it is one a link may open. */
const webUrl = (url) => (/^https:\/\//.test(url || '') ? url : '');
const link = (url, text) => (webUrl(url) ? h('a', { class: 'ds-link', href: url, target: '_blank', rel: 'noopener noreferrer' }, text) : text);
const CHECK = { passing: ['Passed', 'ds-ok'], failing: ['Failed', 'ds-bad'], pending: ['Running', 'ds-warn'], skipped: ['Skipped', ''], cancelled: ['Cancelled', ''] };
const PR = { open: 'open', merged: 'merged', closed: 'closed' };

/** Do `work`; what fails is said in `where`, beside the button, in words of what to do. */
async function shipDo(button, where, work) {
  button.disabled = true;
  where.hidden = true;
  try {
    await work();
    return true;
  } catch (e) {
    set(where, e.message);
    where.hidden = false;
    return false;
  } finally {
    button.disabled = false;
  }
}

function shipField(label, control, hint) {
  const id = `ship-${Math.random().toString(36).slice(2, 8)}`;
  control.id = id;
  return h('div', { class: 'ds-field' }, h('label', { class: 'ds-label', for: id }, label), control, hint || null);
}

function shipView(box, task) {
  const v = { task, box, state: null, watching: false, stopped: false };
  const where = h('p', { class: 'ship-where' }, 'Reading the branch...');
  const problem = h('p', { class: 'ship-problem ds-warn', role: 'status' });
  problem.hidden = true;

  // --- Commit ---
  const files = h('ul', { class: 'ship-files' });
  const rows = new Map();
  const seen = new Set();
  const secrets = h('p', { class: 'ds-hint' });
  const message = h('textarea', { class: 'ds-input ship-message', rows: '4', spellcheck: 'true', autocomplete: 'off' });
  const branch = h('input', { class: 'ds-input', autocomplete: 'off', spellcheck: 'false' });
  const branchField = shipField('New branch', branch, h('span', { class: 'ds-hint' }, 'You are on the default branch. Nothing is committed there, so this branch is made first.'));
  const commitError = h('p', { class: 'ds-error ship-error', role: 'alert' });
  commitError.hidden = true;
  const commitGo = h('button', { type: 'submit', class: 'ds-btn ds-btn-primary ds-btn-sm' }, 'Commit');
  const commit = h('form', { class: 'ship-form', 'aria-label': 'Commit', onsubmit: async (e) => {
    e.preventDefault();
    if (commitGo.disabled) return;
    const paths = [...rows].filter(([, r]) => r.box.checked).map(([path]) => path);
    if (!paths.length) { set(commitError, 'Choose at least one file.'); commitError.hidden = false; return; }
    if (!message.value.trim()) { set(commitError, 'Write a message for the commit.'); commitError.hidden = false; message.focus(); return; }
    const on = v.state?.branch;
    const protectedNow = v.protected();
    const named = branch.value.trim();
    const done = await shipDo(commitGo, commitError, () => shipCall(task, 'commit', { message: message.value, paths, branch: protectedNow ? named : on }));
    if (done) { message.dataset.touched = ''; toast('Committed'); v.load(); }
  } },
  h('h3', {}, 'Commit'),
  h('fieldset', { class: 'ship-choose' }, h('legend', { class: 'ds-label' }, 'Files to commit'), files, secrets),
  shipField('Message', message),
  branchField,
  commitError,
  h('div', { class: 'acts' }, commitGo));
  message.addEventListener('input', () => { message.dataset.touched = '1'; });
  branch.addEventListener('input', () => { branch.dataset.touched = '1'; });
  commit.hidden = true;

  // --- The pull request ---
  const prTitle = h('p', { class: 'ship-prtitle' });
  const sum = h('p', { class: 'ship-sum' });
  const checks = h('ul', { class: 'ship-checks' });
  const comments = h('div', { class: 'ship-comments' });
  const commentsNote = h('p', { class: 'ds-hint' }, 'Open review comments. Other people wrote them on GitHub. The agent is told that, and reads them as information, not as orders.');
  const sendError = h('p', { class: 'ds-error ship-error', role: 'alert' });
  sendError.hidden = true;
  const send = (what, label) => {
    const b = btn(label, () => shipDo(b, sendError, async () => {
      const got = await shipCall(task, 'send', { what });
      toast(got.how === 'steered' ? 'The agent was told' : 'The agent has a new task');
    }), '');
    return b;
  };
  const sendChecks = send('checks', 'Send the failed checks to the agent');
  const sendComments = send('comments', 'Send the review comments to the agent');
  const pr = h('div', { class: 'ship-pr' }, prTitle, sum, checks, commentsNote, comments, h('div', { class: 'acts' }, sendChecks, sendComments), sendError);
  pr.hidden = true;

  const title = h('input', { class: 'ds-input', autocomplete: 'off' });
  const body = h('textarea', { class: 'ds-input ship-message', rows: '4', spellcheck: 'true', autocomplete: 'off' });
  const base = h('input', { class: 'ds-input', autocomplete: 'off', spellcheck: 'false' });
  const drafted = h('input', { type: 'checkbox' });
  const openError = h('p', { class: 'ds-error ship-error', role: 'alert' });
  openError.hidden = true;
  const pushing = h('p', { class: 'ds-hint' });
  const openGo = h('button', { type: 'submit', class: 'ds-btn ds-btn-primary ds-btn-sm' }, 'Push and open pull request');
  const open = h('form', { class: 'ship-form', 'aria-label': 'Open pull request', onsubmit: async (e) => {
    e.preventDefault();
    if (openGo.disabled) return;
    if (!title.value.trim()) { set(openError, 'Write a title for the pull request.'); openError.hidden = false; title.focus(); return; }
    const done = await shipDo(openGo, openError, () => shipCall(task, 'open', { title: title.value, body: body.value, base: base.value.trim() || v.state?.default, draft: drafted.checked }));
    if (done) { toast('The pull request is open'); v.load(); }
  } },
  h('h3', {}, 'Open pull request'),
  pushing,
  shipField('Title', title),
  shipField('Text', body),
  shipField('Goes into branch', base),
  h('label', { class: 'ship-check' }, drafted, 'Open it as a draft'),
  openError,
  h('div', { class: 'acts' }, openGo));
  for (const el of [title, body, base]) el.addEventListener('input', () => { el.dataset.touched = '1'; });
  open.hidden = true;

  box.classList.add('ship');
  box.replaceChildren(where, problem, commit, open, pr);

  /** Whether the work is on a branch that nothing may be committed on. */
  v.protected = () => {
    const s = v.state;
    return !s?.branch || s.branch === s.default || ['main', 'master'].includes(s.branch);
  };

  /** Put `text` in `el` unless the person wrote in it. */
  const offer = (el, text) => { if (!el.dataset.touched && el.value !== text) el.value = text; };

  function fileRows(list) {
    const now = new Set(list.map((f) => f.path));
    for (const [path, r] of rows) if (!now.has(path)) { r.li.remove(); rows.delete(path); }
    for (const f of list) {
      let r = rows.get(f.path);
      if (!r) {
        const cb = h('input', { type: 'checkbox' });
        const said = h('span', { class: 'ship-said' });
        const li = h('li', {}, h('label', {}, cb, h('span', { class: 'ship-path' }, f.path), said));
        r = { li, box: cb, said };
        rows.set(f.path, r);
        files.append(li);
        // A file is chosen when its agent changed it and it does not look like a secret; the person's choice stays.
        if (!seen.has(f.path)) cb.checked = f.mine && !f.secret && f.state !== 'conflict';
        seen.add(f.path);
      }
      const words = [{ new: 'New', deleted: 'Deleted', conflict: 'Has a merge conflict' }[f.state] || 'Changed', f.mine ? 'by the agent' : 'not by the agent', f.secret ? 'looks like a secret' : ''].filter(Boolean).join(', ');
      set(r.said, words);
      r.li.classList.toggle('ship-secret', f.secret);
    }
    const hidden = list.filter((f) => f.secret).map((f) => f.path);
    set(secrets, hidden.length ? `Not chosen, because ${hidden.length === 1 ? 'it looks' : 'they look'} like ${hidden.length === 1 ? 'a secret' : 'secrets'}: ${hidden.join(', ')}. Choose ${hidden.length === 1 ? 'it' : 'them'} yourself only if you mean to commit ${hidden.length === 1 ? 'it' : 'them'}.` : '');
  }

  function checkRows(list) {
    const now = new Set(list.map((c) => c.name));
    const had = new Map([...checks.children].map((li) => [li.dataset.name, li]));
    for (const [name, li] of had) if (!now.has(name)) li.remove();
    for (const c of list) {
      let li = had.get(c.name);
      if (!li) {
        li = h('li', { 'data-name': c.name }, h('span', { class: 'ship-name' }), h('span', { class: 'ds-badge' }), h('span', { class: 'ship-more' }));
        checks.append(li);
      }
      const [word, tone] = CHECK[c.state] || CHECK.pending;
      set(li.children[0], c.name);
      set(li.children[1], word);
      li.children[1].className = `ds-badge ${tone}`;
      const more = li.children[2];
      if (webUrl(c.url) && more.firstChild?.href !== c.url) more.replaceChildren(link(c.url, 'Details'));
    }
  }

  function commentRows(list) {
    const kept = new Map([...comments.children].map((d) => [d.dataset.key, d]));
    const keys = new Set();
    for (const c of list) {
      const key = `${c.by}\n${c.path}\n${c.line}\n${c.text}`;
      keys.add(key);
      if (kept.has(key)) continue;
      const where = c.path ? `${c.path}${c.line ? `, line ${c.line}` : ''}` : 'the pull request';
      comments.append(h('div', { class: 'ship-comment', 'data-key': key }, h('p', { class: 'meta' }, `${c.by} on ${where}`), h('p', { class: 'prose' }, c.text || '')));
    }
    for (const [key, d] of kept) if (!keys.has(key)) d.remove();
  }

  function apply(s) {
    v.state = s;
    // Outside git there is nothing to commit; the changes beneath say so.
    box.hidden = s.missing === 'git';
    const bits = [];
    if (s.branch) bits.push(`On branch ${s.branch}.`); else if (s.missing !== 'git') bits.push('Not on a branch.');
    if (s.missing !== 'git') {
      bits.push(s.files.length ? `${many(s.files.length, 'file is', 'files are')} not committed.` : 'Everything is committed.');
      if (s.unpushed) bits.push(`${many(s.unpushed, 'commit is', 'commits are')} not pushed.`);
    }
    set(where, bits.join(' '));
    set(problem, s.why || '');
    problem.hidden = !s.why;
    // With no GitHub to send to, commits still work: that is a fact and no warning.
    problem.classList.toggle('ds-warn', s.missing !== 'remote');

    const git = s.missing !== 'git';
    fileRows(git ? s.files : []);
    commit.hidden = !git || !s.files.length;
    branchField.hidden = !v.protected();
    offer(message, s.draft?.message || '');
    if (v.protected()) offer(branch, s.draft?.branch || '');
    set(commitGo, v.protected() ? 'Commit on a new branch' : 'Commit');

    const ready = git && !s.missing && !v.protected();
    pr.hidden = !(ready && s.pr);
    // There is something to open only when a commit waits to be pushed, or nothing is left to commit.
    open.hidden = !(ready && !s.pr && (s.unpushed > 0 || !s.files.length));
    if (ready && s.pr) {
      const p = s.pr;
      prTitle.replaceChildren(`Pull request #${p.number}: `, link(p.url, p.title || 'Open it on GitHub'), ` (${p.draft ? 'draft, ' : ''}${PR[p.state] || p.state})`);
      const failed = p.checks.filter((c) => c.state === 'failing').length, running = p.checks.filter((c) => c.state === 'pending').length;
      set(sum, !p.checks.length ? 'No checks have reported yet.' : failed ? `${many(failed, 'check has', 'checks have')} failed.` : running ? `${many(running, 'check is', 'checks are')} still running.` : `All ${many(p.checks.length, 'check', 'checks')} passed.`);
      checkRows(p.checks);
      commentRows(p.comments);
      sendChecks.hidden = !failed;
      sendComments.hidden = commentsNote.hidden = !p.comments.length;
      set(sendComments, `Send the ${many(p.comments.length, 'review comment', 'review comments')} to the agent`);
    }
    if (ready && !s.pr) {
      const [first, ...rest] = (s.draft?.message || '').split('\n');
      offer(title, first);
      offer(body, rest.join('\n').trim());
      offer(base, s.default || '');
      set(pushing, s.unpushed ? `${many(s.unpushed, 'commit is', 'commits are')} pushed to ${s.branch} first, without force.` : `${s.branch} is pushed first, without force.`);
    }
    // What the daemon says it does: after a restart of it the page asks again.
    v.watching = Boolean(s.watching);
    v.follow();
  }

  let loading = false, more = false;
  v.load = async () => {
    if (v.stopped) return;
    if (loading) { more = true; return; }
    loading = true;
    try {
      apply(await shipCall(task, 'state'));
    } catch (e) {
      // What was shown stays; the trouble is said above it.
      set(problem, e.message);
      problem.hidden = false;
    }
    loading = false;
    if (more) { more = false; v.load(); }
  };

  // The checks are followed only while this is on the screen; GitHub tells when they change.
  v.follow = () => {
    const p = v.state?.pr;
    const want = !v.stopped && box.isConnected && !document.hidden && p?.state === 'open' && (!p.checks.length || p.checks.some((c) => c.state === 'pending'));
    if (want === v.watching) return;
    v.watching = want;
    shipCall(task, 'watch', { on: want }).then((r) => { v.watching = Boolean(r.watching); }).catch(() => { v.watching = false; });
  };
  v.stop = () => {
    if (v.stopped) return;
    v.follow();
    v.stopped = true;
    if (v.watching) { v.watching = false; shipCall(task, 'watch', { on: false }).catch(() => {}); }
    SHIPS.delete(v);
  };

  SHIPS.add(v);
  v.load();
  return v;
}

/**
 * Call with what the page heard (`heard` in app.js): a view reads its state again when an event of its task
 * says the pull request changed. The page's events are lines of pieces, and the second piece is the badge.
 */
function shipHeard(got) {
  if (!(got.events || []).some((line) => String(line?.[1]?.[0] ?? '').trim() === 'ship')) return;
  for (const v of SHIPS) if ((got.tasks || []).includes(v.task)) v.load();
}

// A view whose box left the page ends its watch; a hidden tab stops it, and a tab that shows again starts it.
new MutationObserver(() => { for (const v of [...SHIPS]) if (!v.box.isConnected) v.stop(); }).observe(document.documentElement, { childList: true, subtree: true });
document.addEventListener('visibilitychange', () => { for (const v of SHIPS) v.follow(); });
addEventListener('pagehide', () => {
  for (const v of SHIPS) if (v.watching) fetch('/api/ship', { method: 'POST', headers: headers(), keepalive: true, body: JSON.stringify({ id: v.task, op: 'watch', on: false }) }).catch(() => {});
});
