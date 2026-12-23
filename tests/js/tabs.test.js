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
// The DOM stub models the shape that matters for this feature: the
// form, the tab strip, the tab links, the panels and the hidden field
// that carries the tab.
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
/// The stub understands the shapes the feature uses: `[attribute]`,
/// `tag[attribute=value]` and a tag on its own.
function matchesSelector(el, selector) {
  const m = /^(?:([a-z]+))?(?:\[([^\]=]+)(?:=([^\]]*))?\])?$/.exec(selector);
  if (!m) return false;
  const [, tag, attr, raw] = m;
  // The attribute value may be quoted — `input[name="tab"]`.
  const value = raw === undefined ? undefined : raw.replace(/^["']|["']$/g, '');
  if (tag && el.tagName !== tag) return false;
  if (attr) {
    const v = el.getAttribute(attr);
    if (v === null) return false;
    if (value !== undefined && v !== value) return false;
  }
  return true;
}

/// A minimal element: attributes, a class list, a tree of children and
/// its listeners.
function makeEl({ tag = 'div', attrs = {}, classes = [], value = '', text = '' } = {}) {
  const el = {
    tagName: tag,
    attrs: Object.assign({}, attrs),
    classList: classList(classes),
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

/// The classes a tab link wears — the same sets the templates render.
const ACTIVE_CLASSES = ['border-accent-500', 'text-accent-600', 'dark:text-accent-400'];
const INACTIVE_CLASSES = ['border-transparent', 'text-slate-500', 'dark:text-slate-400'];
const HOVER_CLASSES = ['hover:text-slate-700', 'dark:hover:text-slate-200'];

/// The markup the template renders: a form with the tab strip, the tab
/// links, one panel per tab and the hidden field that carries the tab.
function page(ids) {
  const form = makeEl({ tag: 'form' });

  const strip = makeEl({ attrs: { 'data-tab-strip': '' } });
  const nav = makeEl({ tag: 'nav' });
  nav.parent = strip;
  strip.children.push(nav);

  const links = ids.map((id, index) => {
    const active = index === 0;
    const link = makeEl({
      tag: 'a',
      attrs: {
        'data-tab-link': id,
        href: `/form?tab=${id}`,
        'aria-selected': active ? 'true' : 'false',
        tabindex: active ? '0' : '-1',
      },
      classes: active
        ? ACTIVE_CLASSES.slice()
        : INACTIVE_CLASSES.concat(HOVER_CLASSES),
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

  // The hidden field the form posts the tab in.
  const tabField = makeEl({
    tag: 'input',
    attrs: { name: 'tab', type: 'hidden' },
    value: ids[0],
  });

  for (const child of [strip, ...panels, tabField]) {
    child.parent = form;
    form.children.push(child);
  }

  return { form, strip, nav, links, panels, input, tabField };
}

/// Load `assets/app.js` with a stubbed DOM.
function loadApp(ids, { withStrip = true } = {}) {
  const ui = page(ids);
  const history = { calls: [], replaced: [] };
  const listeners = {};

  const document = {
    readyState: 'complete',
    addEventListener(type, fn) {
      (listeners[type] = listeners[type] || []).push(fn);
    },
    querySelector(sel) {
      if (sel === '[data-tab-strip]') return withStrip ? ui.strip : null;
      return null;
    },
    querySelectorAll(sel) {
      if (sel === '[data-tab-strip]') return withStrip ? [ui.strip] : [];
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
      location: { search: '?tab=' + ids[0], pathname: '/form' },
      history: {
        pushState(state, title, url) {
          history.calls.push({ state, title, url });
        },
        replaceState(state, title, url) {
          history.replaced.push({ state, title, url });
        },
      },
      addEventListener(type, fn) {
        (listeners[type] = listeners[type] || []).push(fn);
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

  return { ...ui, history, listeners, window: sandbox.window };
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

/// Whether the tab link wears the selected tab's classes.
function isHighlighted(link) {
  return ACTIVE_CLASSES.every((c) => link.classList.contains(c));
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

test('the selected tab keeps its accent underline', () => {
  const app = loadApp(IDS);

  assert.equal(isHighlighted(app.links[0]), true, 'the first tab is highlighted');

  click(app, app.links[1]);

  assert.equal(
    isHighlighted(app.links[1]),
    true,
    'the clicked tab takes the accent underline'
  );
  assert.equal(
    isHighlighted(app.links[0]),
    false,
    'the tab that lost its panel loses its underline'
  );
  // An unselected tab changes its colour on hover; the selected one
  // does not.
  assert.equal(app.links[1].classList.contains('hover:text-slate-700'), false);
  assert.equal(app.links[0].classList.contains('hover:text-slate-700'), true);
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

test('the form posts the tab it is on', () => {
  const app = loadApp(IDS);

  assert.equal(app.tabField.value, 'basic', 'the form starts on the first tab');

  click(app, app.links[1]);
  assert.equal(app.tabField.value, 'limiter', 'the hidden field follows the tab');
});

test('the tab order follows the arrow keys', () => {
  const app = loadApp(IDS);

  press(app, app.links[0], 'ArrowRight');
  assert.equal(visible(app.panels[1]), true, 'the next tab is opened');
  assert.equal(app.tabField.value, 'limiter', 'the hidden field follows the tab');

  press(app, app.links[1], 'ArrowLeft');
  assert.equal(visible(app.panels[0]), true, 'the previous tab is opened');

  // The arrow key wraps around.
  press(app, app.links[0], 'ArrowLeft');
  assert.equal(visible(app.panels[2]), true, 'the last tab is opened');
});

test('an arrow key refines the history entry instead of adding one', () => {
  const app = loadApp(IDS);

  press(app, app.links[0], 'ArrowRight');

  assert.equal(app.history.calls.length, 0, 'no new entry for a key press');
  assert.equal(app.history.replaced.length, 1, 'the entry is replaced');
  assert.equal(app.history.replaced[0].url, '/form?tab=limiter');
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

test('the back button follows the URL', () => {
  const app = loadApp(IDS);

  // The browser moved back to the first tab.
  app.window.location.search = '?tab=basic';
  const handlers = app.listeners.popstate || [];
  assert.ok(handlers.length > 0, 'the script listens for popstate');
  for (const h of handlers) h({});

  assert.equal(visible(app.panels[0]), true, 'the panel of the URL is open');
  assert.equal(isHighlighted(app.links[0]), true, 'and it is highlighted');
});

test('a page without a tab strip breaks nothing', () => {
  const app = loadApp(IDS, { withStrip: false });

  assert.equal(app.history.calls.length, 0, 'nothing was rewritten');
  assert.equal(visible(app.panels[0]), true, 'the panels are untouched');
});
