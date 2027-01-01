'use strict';

// Options of the agent's own program (specs/agent-args.md): the field among the choices of new
// work, and its words split as a shell splits them. Nothing is expanded.

// The words of `text`. Spaces part them; '...' takes everything as it is; in "..." a backslash
// keeps a following " or \; outside quotes it keeps any following character.
function splitArgs(text) {
  const words = [];
  let word = null; // null between words, so that "" is a word of its own
  let quote = '';
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (quote === "'") {
      if (c === "'") quote = ''; else word += c;
    } else if (c === '\\') {
      const next = text[i + 1];
      if (next === undefined) throw new Error('It ends with a \\ that has nothing after it. Remove it, or write it twice.');
      if (quote && next !== '"' && next !== '\\') word += c;
      else { word = (word || '') + next; i++; }
    } else if (quote) {
      if (c === '"') quote = ''; else word += c;
    } else if (c === '"' || c === "'") {
      quote = c;
      word = word || '';
    } else if (/\s/.test(c)) {
      if (word !== null) words.push(word);
      word = null;
    } else {
      word = (word || '') + c;
    }
  }
  if (quote) throw new Error(`A ${quote === '"' ? 'double' : 'single'} quote is not closed. Add the second ${quote}.`);
  if (word !== null) words.push(word);
  if (words.length > 40) throw new Error(`These are ${words.length} options, and at most 40 can be given.`);
  return words;
}

// The field: `el` to place, and `value()`, which gives the words or says what is wrong beside the
// field and throws it.
function argsField() {
  const error = h('p', { class: 'ds-error', id: 'args-error', role: 'alert' });
  error.hidden = true;
  const say = (why) => {
    error.textContent = why;
    error.hidden = !why;
    input.setAttribute('aria-invalid', why ? 'true' : 'false');
  };
  const input = h('input', {
    class: 'ds-input ds-mono', id: 'args-input', type: 'text', autocomplete: 'off', autocapitalize: 'off',
    spellcheck: 'false', 'aria-describedby': 'args-hint args-error', oninput: () => say(''),
  });
  const el = h('div', { class: 'ds-field' },
    h('label', { class: 'ds-label', for: 'args-input' }, 'Options for the agent\'s own program'),
    input,
    h('p', { class: 'ds-hint', id: 'args-hint' }, 'Such as: --mascot red --nickname "Long Wei"'),
    error);
  return {
    el,
    value() {
      try {
        const words = splitArgs(input.value);
        say('');
        return words;
      } catch (e) {
        say(e.message);
        input.focus();
        throw e;
      }
    },
  };
}
