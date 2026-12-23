// tests/js/bot_filter.test.js — behavioural tests for the site's
// bot-limited list (issue #383).
//
// The admin UI has no JavaScript test runner, so this file drives
// `assets/app.js` itself: the script is evaluated in a `vm` context
// with a minimal DOM stub, and the handlers it registers are driven
// the way a browser would drive them. That keeps the test honest — it
// exercises the file that is served to the operator, not a copy of
// its logic.
//
// The DOM stub models the shape that matters for this feature: the
// table of the known bots, the filter box above it, the counter, the
// two bulk buttons and the empty state.
//
// Run with: node --test tests/js/

'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const APP_JS = path.join(__dirname, '..', '..', 'assets', 'app.js');

/// A minimal class list.
function classList(classes) {
  const set = new Set(classes);
  return {
    add: (c) => set.add(c),
    remove: (c) => set.delete(c),
    contains: (c) => set.has(c),
    toggle: (c, force) => {
      const on = force === undefined ? !set.has(c) : !!force;
      if (on) set.add(c);
      else set.delete(c);
      return on;
    },
  };
}

/// Whether `el` answers to `selector`.
///
/// The stub understands the three shapes the feature uses:
/// `[attribute]`, `tag[attribute=value]` and `tag[attribute=value]:pseudo`.
function matchesSelector(el, selector) {
  const m = /^(?:([a-z]+))?(?:\[([^\]=]+)(?:=([^\]]*))?\])?(?::([a-z-]+))?$/.exec(
    selector
  );
  if (!m) return false;
  const [, tag, attr, value, pseudo] = m;
  if (tag && el.tagName !== tag) return false;
  if (attr) {
    const v = el.getAttribute(attr);
    if (v === null) return false;
    if (value !== undefined && v !== value) return false;
  }
  if (pseudo) {
    if (pseudo === 'checked') return el.checked === true;
    return false;
  }
  return true;
}

/// A minimal element: attributes, a class list and a tree of children.
function makeEl({
  tag = 'div',
  attrs = {},
  classes = [],
  value = '',
  checked = false,
  text = '',
} = {}) {
  const el = {
    tagName: tag,
    attrs: Object.assign({}, attrs),
    classList: classList(classes),
    children: [],
    parent: null,
    value,
    checked,
    textContent: text,
    getAttribute(name) {
      return name in this.attrs ? this.attrs[name] : null;
    },
    setAttribute(name, value) {
      this.attrs[name] = String(value);
    },
    removeAttribute(name) {
      delete this.attrs[name];
    },
    matches(selector) {
      return matchesSelector(this, selector);
    },
    closest(selector) {
      const names = selector.split(',').map((s) => s.trim());
      let node = this;
      while (node) {
        if (names.some((n) => matchesSelector(node, n))) return node;
        node = node.parent;
      }
      return null;
    },
    querySelectorAll(selector) {
      const out = [];
      const walk = (node) => {
        for (const child of node.children) {
          if (matchesSelector(child, selector)) out.push(child);
          walk(child);
        }
      };
      walk(this);
      return out;
    },
    querySelector(selector) {
      return this.querySelectorAll(selector)[0] || null;
    },
    addEventListener(type, fn) {
      (this.handlers[type] = this.handlers[type] || []).push(fn);
    },
    handlers: {},
  };
  return el;
}

/// One row of the table: a checkbox and the id, the vendor and the
/// category the filter matches against — the template renders the
/// three of them into the row's `data-bot-search`.
function botRow(id, vendor, category, checked) {
  const row = makeEl({
    tag: 'tr',
    attrs: { 'data-bot-row': '', 'data-bot-search': `${id} ${vendor} ${category}` },
  });
  const box = makeEl({
    tag: 'input',
    attrs: { type: 'checkbox', name: `rate_limit_bot_${id}` },
    checked: !!checked,
  });
  box.parent = row;
  row.children.push(box);
  return row;
}

/// The markup the template renders.
function page(bots) {
  const list = makeEl({ attrs: { 'data-bot-list': '' } });
  const filter = makeEl({
    tag: 'input',
    attrs: { type: 'search', 'data-bot-filter': '' },
  });
  const counter = makeEl({
    tag: 'span',
    attrs: {
      'data-bot-counter': '',
      'data-count-format': '{n} of {total} selected',
    },
    text: '0 of 0 selected',
  });
  const select = makeEl({ tag: 'button', attrs: { 'data-bot-select': '' } });
  const clear = makeEl({ tag: 'button', attrs: { 'data-bot-clear': '' } });
  const empty = makeEl({
    tag: 'p',
    attrs: { 'data-bot-empty': '' },
    classes: ['hidden'],
    text: 'No bot matches the filter',
  });
  const rows = bots.map((b) => botRow(b.id, b.vendor, b.category, b.checked));

  for (const child of [filter, counter, select, clear, empty, ...rows]) {
    child.parent = list;
    list.children.push(child);
  }
  return { list, filter, counter, select, clear, empty, rows };
}

/// Load `assets/app.js` with a stubbed DOM.
function loadApp(bots, { withList = true } = {}) {
  const handlers = {};
  const ui = page(bots);

  const document = {
    readyState: 'complete',
    addEventListener(type, fn) {
      (handlers[type] = handlers[type] || []).push(fn);
    },
    querySelector(sel) {
      if (sel === '[data-bot-list]') return withList ? ui.list : null;
      return null;
    },
    querySelectorAll() {
      return [];
    },
    getElementById() {
      return null;
    },
  };

  const sandbox = {
    document,
    console,
    Promise,
    JSON,
    Date,
    Error,
    String,
    Array,
    setTimeout,
    clearTimeout,
    AbortController,
    fetch() {
      return Promise.reject(new Error('network error'));
    },
    window: {
      setTimeout,
      clearTimeout,
      innerWidth: 1024,
      localStorage: {
        getItem: () => null,
        setItem: () => {},
      },
    },
  };
  sandbox.window.document = document;
  vm.createContext(sandbox);
  vm.runInContext(fs.readFileSync(APP_JS, 'utf8'), sandbox);

  return { handlers, ...ui };
}

/// Type into the filter box.
function type(app, term) {
  app.filter.value = term;
  const evt = { target: app.filter };
  for (const h of app.list.handlers.input || []) h(evt);
}

/// Click the select button.
function selectMatching(app) {
  const evt = { target: app.select };
  for (const h of app.list.handlers.click || []) h(evt);
}

/// Click something **inside** the select button — an icon the template
/// may grow one day.
function selectMatchingByItsIcon(app) {
  const icon = makeEl({ tag: 'svg' });
  icon.parent = app.select;
  app.select.children.push(icon);
  const evt = { target: icon };
  for (const h of app.list.handlers.click || []) h(evt);
}

/// Click the clear button.
function clearMatching(app) {
  const evt = { target: app.clear };
  for (const h of app.list.handlers.click || []) h(evt);
}

/// Tick or untick a checkbox of the page.
function tick(app, row, checked) {
  row.children[0].checked = checked;
  const evt = { target: row.children[0] };
  for (const h of app.list.handlers.change || []) h(evt);
}

/// Whether the row is on the page (the filter did not hide it).
function visible(row) {
  return !row.classList.contains('hidden');
}

const BOTS = [
  { id: 'googlebot', vendor: 'Google', category: 'search_engine' },
  { id: 'gptbot', vendor: 'OpenAI', category: 'ai_bot' },
  { id: 'bingbot', vendor: 'Microsoft', category: 'search_engine' },
];

test('the filter hides the rows that do not match', () => {
  const app = loadApp(BOTS);

  type(app, 'google');

  assert.equal(visible(app.rows[0]), true, 'the matching row stays');
  assert.equal(visible(app.rows[1]), false, 'the other rows are hidden');
  assert.equal(visible(app.rows[2]), false, 'the other rows are hidden');
});

test('the filter matches the vendor and the category too', () => {
  const app = loadApp(BOTS);

  type(app, 'openai');
  assert.equal(visible(app.rows[1]), true);
  assert.equal(visible(app.rows[0]), false);

  type(app, 'ai_bot');
  assert.equal(visible(app.rows[1]), true);
  assert.equal(visible(app.rows[0]), false);
});

test('the filter ignores the case', () => {
  const app = loadApp(BOTS);

  type(app, 'GOOGLEBOT');

  assert.equal(visible(app.rows[0]), true);
  assert.equal(visible(app.rows[1]), false);
});

test('filter_shows_the_empty_state_when_nothing_matches', () => {
  const app = loadApp(BOTS);

  // Nothing matches — the list says so.
  type(app, 'no-such-bot');
  assert.equal(app.empty.classList.contains('hidden'), false);

  // The filter is cleared again — the empty state goes away.
  type(app, '');
  assert.equal(app.empty.classList.contains('hidden'), true);
  assert.equal(visible(app.rows[0]), true);
  assert.equal(visible(app.rows[1]), true);
  assert.equal(visible(app.rows[2]), true);
});

test('select_matching_ticks_only_the_visible_rows', () => {
  const app = loadApp(BOTS);

  // One box is ticked before the filter is applied.
  tick(app, app.rows[2], true);

  type(app, 'google');
  selectMatching(app);

  assert.equal(app.rows[0].children[0].checked, true, 'the visible row is ticked');
  assert.equal(
    app.rows[1].children[0].checked,
    false,
    'a hidden row keeps its state'
  );
  assert.equal(
    app.rows[2].children[0].checked,
    true,
    'a hidden row keeps its state'
  );
});

test('clear_matching_unticks_only_the_visible_rows', () => {
  const app = loadApp(BOTS);

  tick(app, app.rows[0], true);
  tick(app, app.rows[2], true);

  type(app, 'google');
  clearMatching(app);

  assert.equal(app.rows[0].children[0].checked, false, 'the visible row is cleared');
  assert.equal(
    app.rows[1].children[0].checked,
    false,
    'a hidden row was not ticked anyway'
  );
  assert.equal(
    app.rows[2].children[0].checked,
    true,
    'a hidden row keeps its state'
  );
});

test('the counter counts the ticked boxes of the whole table', () => {
  const app = loadApp(BOTS);

  // The filter shows one row; the counter is about all three.
  type(app, 'google');
  assert.equal(app.counter.textContent, '0 of 3 selected');

  tick(app, app.rows[0], true);
  assert.equal(app.counter.textContent, '1 of 3 selected');

  // A hidden row counts too — it is still part of the site's list.
  tick(app, app.rows[2], true);
  assert.equal(app.counter.textContent, '2 of 3 selected');
});

test('the counter follows the bulk buttons', () => {
  const app = loadApp(BOTS);

  type(app, 'google');
  selectMatching(app);
  assert.equal(app.counter.textContent, '1 of 3 selected');

  clearMatching(app);
  assert.equal(app.counter.textContent, '0 of 3 selected');
});

test('a click on an icon inside the button still reaches the button', () => {
  // The click lands on the innermost element — an icon the template
  // may grow inside the button — not on the button itself.
  const app = loadApp(BOTS);
  type(app, 'google');
  selectMatchingByItsIcon(app);
  assert.equal(app.rows[0].children[0].checked, true, 'the visible row is ticked');
});

test('a page without the list breaks nothing', () => {
  // The list is gone — the page did not render it.
  const app = loadApp(BOTS, { withList: false });
  assert.equal(app.rows.length, 3);
  assert.equal(app.counter.textContent, '0 of 0 selected');
});

test('Enter in the filter does not submit the form', () => {
  const app = loadApp(BOTS);
  let prevented = false;
  const evt = {
    key: 'Enter',
    target: app.filter,
    preventDefault() {
      prevented = true;
    },
  };
  for (const h of app.list.handlers.keydown || []) h(evt);
  assert.equal(prevented, true, 'the key press must not reach the form');
});
