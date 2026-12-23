// tests/js/tabs.test.js — behavioural tests for the admin form tabs
// (issue #386).
//
// The admin UI has no JavaScript test runner, so this file drives
// `assets/app.js` itself: the script is evaluated in a `vm` context
// with a minimal DOM stub, and the handlers it registers are driven
// the way a browser would drive them. That keeps the test honest — it
// exercises the file that is served to the operator, not a copy of
// its logic.
//
// The DOM stub models the shape that matters for this feature: the tab
// strip, the tab links, the panels and the inputs inside them.
//
// Run with: node --test tests/js/

'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const APP_JS = path.join(__dirname, '..', '..', 'assets', 'app.js');

/// Whether `el` answers to `selector`.
///
/// The stub understands the shapes the feature uses: `[attribute]` and
/// `tag[attribute=value]`.
function matchesSelector(el, selector) {
  const m = /^(?:([a-z]+))?(?:\[([^\]=]+)(?:=([^\]]*))?\])?$/.exec(selector);
  if (!m) return false;
  const [, tag, attr, value] = m;
  if (tag && el.tagName !== tag) return false;
  if (attr) {
    const v = el.getAttribute(attr);
    if (v === null) return false;
    if (value !== undefined && v !== value) return false;
  }
  return true;
}

/// A minimal element: attributes, a tree of children and its listeners.
function makeEl({ tag = 'div', attrs = {}, value = '', text = '' } = {}) {
  const el = {
    tagName: tag,
    attrs: Object.assign({}, attrs),
    children: [],
    parent: null,
    value,
    textContent: text,
    focused: false,
    handlers: {},
    getAttribute(name) {
      return name in this.attrs ? this.attrs[name] : null;
    },
    setAttribute(name, value) {
      this.attrs[name] = String(value);
    },
    removeAttribute(name) {
      delete this.attrs[name];
    },
    hasAttribute(name) {
      return name in this.attrs;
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
    focus() {
      this.focused = true;
    },
  };
  return el;
}

/// The markup the template renders: a strip of tab links and one panel
/// per tab, the last one carrying an input.
function page(ids) {
  const strip = makeEl({ attrs: { 'data-tab-strip': '' } });
  const nav = makeEl({ tag: 'nav' });
  nav.parent = strip;
  strip.children.push(nav);

  const links = ids.map((id) => {
    const link = makeEl({
      tag: 'a',
      attrs: {
        'data-tab-link': id,
        href: `/form?tab=${id}`,
        'aria-selected': 'false',
        tabindex: '-1',
      },
    });
    link.parent = nav;
    nav.children.push(link);
    return link;
  });

  const panels = ids.map((id) => {
    const panel = makeEl({
      tag: 'section',
      attrs: { 'data-tab-panel': id },
    });
    if (id !== ids[0]) panel.setAttribute('hidden', '');
    return panel;
  });

  // An input inside the first panel: the operator's typing has to
  // survive a tab switch.
  const input = makeEl({ tag: 'input', attrs: { name: 'name' } });
  input.parent = panels[0];
  panels[0].children.push(input);

  return { strip, nav, links, panels, input };
}

/// Load `assets/app.js` with a stubbed DOM.
function loadApp(ids, { withStrip = true } = {}) {
  const ui = page(ids);
  const history = { calls: [] };

  const document = {
    readyState: 'complete',
    addEventListener() {},
    querySelector(sel) {
      if (sel === '[data-tab-strip]') return withStrip ? ui.strip : null;
      return null;
    },
    querySelectorAll(sel) {
      if (sel === '[data-tab-strip]') return withStrip ? [ui.strip] : [];
      if (sel === '[data-tab-panel]') return ui.panels;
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
      history: {
        pushState(state, title, url) {
          history.calls.push({ state, title, url });
        },
      },
      localStorage: {
        getItem: () => null,
        setItem: () => {},
      },
    },
  };
  sandbox.window.document = document;
  vm.createContext(sandbox);
  vm.runInContext(fs.readFileSync(APP_JS, 'utf8'), sandbox);

  return { ...ui, history };
}

/// Click a tab link.
function click(app, link) {
  let prevented = false;
  const evt = {
    target: link,
    preventDefault() {
      prevented = true;
    },
  };
  for (const h of link.handlers.click || []) h(evt);
  return prevented;
}

/// Press a key on a tab link.
function press(app, link, key) {
  let prevented = false;
  const evt = {
    key,
    target: link,
    preventDefault() {
      prevented = true;
    },
  };
  for (const h of link.handlers.keydown || []) h(evt);
  return prevented;
}

/// Whether the panel is on the page.
function visible(panel) {
  return !panel.hasAttribute('hidden');
}

const IDS = ['basic', 'limiter', 'cdn'];

test('a click opens the tab it names', () => {
  const app = loadApp(IDS);

  click(app, app.links[1]);

  assert.equal(visible(app.panels[1]), true, 'the clicked panel is shown');
  assert.equal(visible(app.panels[0]), false, 'the other panels are hidden');
  assert.equal(visible(app.panels[2]), false, 'the other panels are hidden');
  assert.equal(
    app.links[1].getAttribute('aria-selected'),
    'true',
    'the clicked tab is selected'
  );
  assert.equal(
    app.links[0].getAttribute('aria-selected'),
    'false',
    'the other tabs are not'
  );
});

test('a click does not navigate — the page stays put', () => {
  const app = loadApp(IDS);

  const prevented = click(app, app.links[1]);

  assert.equal(prevented, true, 'the click must not reach the browser');
  assert.equal(app.history.calls.length, 1, 'the URL is rewritten once');
  assert.equal(
    app.history.calls[0].url,
    '/form?tab=limiter',
    'the URL carries the tab'
  );
});

test('the address bar follows the tab', () => {
  const app = loadApp(IDS);

  click(app, app.links[2]);
  assert.equal(app.history.calls[0].url, '/form?tab=cdn');

  click(app, app.links[0]);
  assert.equal(app.history.calls[1].url, '/form?tab=basic');
});

test('the tab order follows the arrow keys', () => {
  const app = loadApp(IDS);

  press(app, app.links[0], 'ArrowRight');
  assert.equal(visible(app.panels[1]), true, 'the next tab is opened');

  press(app, app.links[1], 'ArrowLeft');
  assert.equal(visible(app.panels[0]), true, 'the previous tab is opened');

  // The arrow key wraps around.
  press(app, app.links[0], 'ArrowLeft');
  assert.equal(visible(app.panels[2]), true, 'the last tab is opened');
});

test('Home and End jump to the first and the last tab', () => {
  const app = loadApp(IDS);

  press(app, app.links[1], 'End');
  assert.equal(visible(app.panels[2]), true, 'End opens the last tab');

  press(app, app.links[2], 'Home');
  assert.equal(visible(app.panels[0]), true, 'Home opens the first tab');
});

test('an arrow key never reaches the page', () => {
  const app = loadApp(IDS);

  assert.equal(press(app, app.links[0], 'ArrowRight'), true);
  assert.equal(press(app, app.links[0], 'Tab'), false);
});

test('switching tabs keeps what the operator typed', () => {
  const app = loadApp(IDS);

  app.input.value = 'my-site';
  click(app, app.links[1]);
  assert.equal(app.input.value, 'my-site', 'the value survives the switch');

  click(app, app.links[0]);
  assert.equal(app.input.value, 'my-site', 'the value survives the switch back');
});

test('only the open tab is in the tab order', () => {
  const app = loadApp(IDS);

  click(app, app.links[1]);

  assert.equal(app.links[1].getAttribute('tabindex'), '0');
  assert.equal(app.links[0].getAttribute('tabindex'), '-1');
  assert.equal(app.links[2].getAttribute('tabindex'), '-1');
});

test('a page without a tab strip breaks nothing', () => {
  const app = loadApp(IDS, { withStrip: false });

  assert.equal(app.history.calls.length, 0, 'nothing was rewritten');
  assert.equal(visible(app.panels[0]), true, 'the panels are untouched');
});
