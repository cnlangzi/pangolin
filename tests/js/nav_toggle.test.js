// tests/js/nav_toggle.test.js — behavioural tests for the application
// bar's drawer (issue #413).
//
// The admin UI has no JavaScript test runner, so this file drives
// `assets/app.js` itself: the script is evaluated in a `vm` context
// with a minimal DOM stub, and the handlers it registers are driven
// the way a browser would drive them. That keeps the test honest — it
// exercises the file that is served to the operator, not a copy of
// its logic.
//
// The bar shows the whole navigation row at 1280 pixels and wider;
// below that it shows a drawer that the menu button opens. The drawer
// is found by its hook (`data-nav-panel`), not by its id, and the
// button says what it controls.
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

/// A minimal element: attributes, a class list and a tree of children.
///
/// `matches` holds the attribute names the element answers to — the
/// stub's stand-in for a CSS selector.
function makeEl({ attrs = {}, classes = [], matches = [] } = {}) {
  const el = {
    attrs: Object.assign({}, attrs),
    classList: classList(classes),
    matches: new Set(matches),
    children: [],
    parent: null,
    getAttribute(name) {
      return name in this.attrs ? this.attrs[name] : null;
    },
    setAttribute(name, value) {
      this.attrs[name] = String(value);
    },
    removeAttribute(name) {
      delete this.attrs[name];
    },
    querySelectorAll() {
      return [];
    },
    querySelector() {
      return null;
    },
    closest(sel) {
      const name = sel.replace(/[[\]]/g, '');
      let node = this;
      while (node) {
        if (node.matches.has(name)) return node;
        node = node.parent;
      }
      return null;
    },
  };
  return el;
}

/// Load `assets/app.js` with a stubbed DOM.
function loadApp({ innerWidth = 1024 } = {}) {
  const handlers = {};

  // The drawer, as the layout renders it: hidden, and found by its
  // hook.
  const panel = makeEl({ classes: ['hidden'], matches: ['data-nav-panel'] });
  // The menu button, as the layout renders it: closed, and naming the
  // drawer it controls.
  const toggle = makeEl({
    attrs: { 'aria-expanded': 'false', 'aria-controls': 'nav-drawer' },
    matches: ['data-nav-toggle'],
  });
  let focused = null;
  toggle.focus = () => {
    focused = toggle;
  };

  // The media query that closes the drawer when the window grows past
  // the breakpoint.
  const media = {
    matches: innerWidth >= 1280,
    listeners: [],
    addEventListener(type, fn) {
      if (type === 'change') this.listeners.push(fn);
    },
  };

  const document = {
    readyState: 'complete',
    addEventListener(type, fn) {
      (handlers[type] = handlers[type] || []).push(fn);
    },
    querySelector(sel) {
      const name = sel.replace(/[[\]]/g, '');
      if (name === 'data-nav-panel') return panel;
      if (name === 'data-nav-toggle') return toggle;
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
    setTimeout,
    clearTimeout,
    AbortController,
    fetch() {
      return Promise.reject(new Error('network error'));
    },
    window: {
      setTimeout,
      clearTimeout,
      scrollX: 0,
      scrollY: 0,
      innerWidth,
      location: { pathname: '/', search: '' },
      localStorage: {
        getItem: () => null,
        setItem: () => {},
      },
      matchMedia(query) {
        return query.includes('1280') ? media : { matches: false, addEventListener() {} };
      },
    },
  };
  sandbox.window.document = document;
  vm.createContext(sandbox);
  vm.runInContext(fs.readFileSync(APP_JS, 'utf8'), sandbox);

  return {
    handlers,
    panel,
    toggle,
    media,
    focused: () => focused,
  };
}

/// Click something.
function click(app, target) {
  const evt = { target, preventDefault() {} };
  for (const h of app.handlers.click || []) h(evt);
}

/// Press a key.
function press(app, key) {
  const evt = { key };
  for (const h of app.handlers.keydown || []) h(evt);
}

test('the toggle opens the drawer', () => {
  const app = loadApp();

  click(app, app.toggle);

  assert.equal(app.panel.classList.contains('hidden'), false);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'true');
});

test('the toggle closes the drawer again', () => {
  const app = loadApp();

  click(app, app.toggle);
  click(app, app.toggle);

  assert.equal(app.panel.classList.contains('hidden'), true);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'false');
});

test('Escape closes the drawer and the focus goes back to the toggle', () => {
  const app = loadApp();

  click(app, app.toggle);
  assert.equal(app.panel.classList.contains('hidden'), false);

  press(app, 'Escape');

  assert.equal(app.panel.classList.contains('hidden'), true);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'false');
  assert.equal(app.focused(), app.toggle);
});

test('the drawer closes when the window grows past the breakpoint', () => {
  const app = loadApp();

  click(app, app.toggle);
  assert.equal(app.panel.classList.contains('hidden'), false);

  // The window crosses 1280 pixels: the full row takes over, and the
  // drawer must not hang below it.
  app.media.matches = true;
  for (const fn of app.media.listeners) fn({ matches: true });

  assert.equal(app.panel.classList.contains('hidden'), true);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'false');
});

test('the drawer is found by its hook and not by its id', () => {
  // The drawer used to be found by its element id — the one script in
  // the bundle that still did (issue #413).
  const source = fs.readFileSync(APP_JS, 'utf8');
  assert.ok(!source.includes('#menu-toggle'), 'the toggle must not be found by its id');
  assert.ok(!source.includes('#mobile-nav'), 'the drawer must not be found by its id');
  assert.ok(
    source.includes('data-nav-toggle') && source.includes('data-nav-panel'),
    'the drawer must be found by its hooks'
  );
});
