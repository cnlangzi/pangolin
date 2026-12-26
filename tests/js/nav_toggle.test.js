// tests/js/nav_toggle.test.js — behavioural tests for the overlay
// drawer.
//
// The admin UI has no JavaScript test runner, so this file drives
// `assets/app.js` itself: the script is evaluated in a `vm` context
// with a minimal DOM stub, and the handlers it registers are driven
// the way a browser would drive them. That keeps the test honest — it
// exercises the file that is served to the operator, not a copy of
// its logic.
//
// The sidebar is the persistent navigation at 1024 pixels and wider;
// below that the same panel is an overlay drawer that the menu button
// opens. The drawer is found by its hook (`data-nav-panel`), not by
// its id, and the button says what it controls.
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
function loadApp({ innerWidth = 800, store = {}, extras = {} } = {}) {
  const handlers = {};

  // The drawer, as the layout renders it: hidden, and found by its
  // hook.
  const panel = makeEl({ classes: ['hidden', 'w-64', 'lg:w-16'], matches: ['data-nav-panel'] });
  panel.querySelectorAll = (sel) => {
    if (sel === '[data-nav-label], [data-nav-group]') {
      return [extras.label, extras.group].filter(Boolean);
    }
    if (sel === '[data-nav-item]') {
      return extras.item ? [extras.item] : [];
    }
    if (sel === '[data-nav-section]') {
      return extras.sections || [];
    }
    return [];
  };
  panel.querySelector = () => extras.current || null;
  const backdrop = makeEl({ classes: ['hidden'], matches: ['data-nav-backdrop'] });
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
    matches: innerWidth >= 1024,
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
      if (name === 'data-nav-backdrop') return backdrop;
      if (name === 'data-nav-collapse') return extras.collapse || null;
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
        getItem: (key) => (key in store ? store[key] : null),
        setItem: (key, value) => {
          store[key] = String(value);
        },
      },
      matchMedia(query) {
        return query.includes('1024') ? media : { matches: false, addEventListener() {} };
      },
    },
  };
  sandbox.window.document = document;
  vm.createContext(sandbox);
  vm.runInContext(fs.readFileSync(APP_JS, 'utf8'), sandbox);

  return {
    handlers,
    panel,
    backdrop,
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
  assert.equal(app.backdrop.classList.contains('hidden'), false);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'true');
});

test('the toggle closes the drawer again', () => {
  const app = loadApp();

  click(app, app.toggle);
  click(app, app.toggle);

  assert.equal(app.panel.classList.contains('hidden'), true);
  assert.equal(app.backdrop.classList.contains('hidden'), true);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'false');
});

test('a click of the backdrop closes the drawer', () => {
  const app = loadApp();

  click(app, app.toggle);
  assert.equal(app.panel.classList.contains('hidden'), false);

  click(app, app.backdrop);

  assert.equal(app.panel.classList.contains('hidden'), true);
  assert.equal(app.backdrop.classList.contains('hidden'), true);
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

  // The window crosses 1024 pixels: the persistent sidebar takes
  // over, and the overlay must not sit on top of it.
  app.media.matches = true;
  for (const fn of app.media.listeners) fn({ matches: true });

  assert.equal(app.panel.classList.contains('hidden'), true);
  assert.equal(app.backdrop.classList.contains('hidden'), true);
  assert.equal(app.toggle.getAttribute('aria-expanded'), 'false');
});

test('the desktop rail opens collapsed when the browser has no stored choice', () => {
  const label = makeEl({ classes: ['lg:hidden'], matches: ['data-nav-label'] });
  const collapse = makeEl({
    attrs: {
      'aria-expanded': 'false',
      'aria-label': 'Expand',
      'data-label-collapse': 'Collapse',
      'data-label-expand': 'Expand',
    },
    matches: ['data-nav-collapse'],
  });

  const app = loadApp({
    innerWidth: 1280,
    extras: { label, collapse },
  });

  assert.equal(app.panel.classList.contains('lg:w-16'), true);
  assert.equal(app.panel.classList.contains('lg:w-64'), false);
  assert.equal(label.classList.contains('lg:hidden'), true);
  assert.equal(collapse.getAttribute('aria-expanded'), 'false');
});

test('the collapse control expands the rail and remembers it', () => {
  const store = {};
  const label = makeEl({ classes: ['lg:hidden'], matches: ['data-nav-label'] });
  const group = makeEl({ classes: ['lg:hidden'], matches: ['data-nav-group'] });
  const item = makeEl({ classes: ['lg:justify-center'], matches: ['data-nav-item'] });
  const icon = makeEl({ matches: ['data-nav-collapse-icon'] });
  const collapse = makeEl({
    attrs: {
      'aria-expanded': 'false',
      'aria-label': 'Expand',
      'data-label-collapse': 'Collapse',
      'data-label-expand': 'Expand',
    },
    classes: ['left-16'],
    matches: ['data-nav-collapse'],
  });
  collapse.querySelector = (sel) => (sel === '[data-nav-collapse-icon]' ? icon : null);

  const app = loadApp({
    innerWidth: 1280,
    store,
    extras: { label, group, item, collapse },
  });

  click(app, collapse);

  assert.equal(app.panel.classList.contains('lg:w-64'), true);
  assert.equal(app.panel.classList.contains('lg:w-16'), false);
  assert.equal(label.classList.contains('lg:hidden'), false);
  assert.equal(group.classList.contains('lg:hidden'), false);
  assert.equal(item.classList.contains('lg:justify-center'), false);
  assert.equal(collapse.getAttribute('aria-expanded'), 'true');
  assert.equal(collapse.getAttribute('aria-label'), 'Collapse');
  assert.equal(collapse.classList.contains('left-64'), true);
  assert.equal(collapse.classList.contains('left-16'), false);
  assert.equal(icon.classList.contains('rotate-180'), true);
  assert.equal(store['pangolin.nav.collapsed'], '0');

  click(app, collapse);

  assert.equal(app.panel.classList.contains('lg:w-16'), true);
  assert.equal(app.panel.classList.contains('lg:w-64'), false);
  assert.equal(label.classList.contains('lg:hidden'), true);
  assert.equal(collapse.getAttribute('aria-expanded'), 'false');
  assert.equal(collapse.classList.contains('left-16'), true);
  assert.equal(collapse.classList.contains('left-64'), false);
  assert.equal(icon.classList.contains('rotate-180'), false);
  assert.equal(store['pangolin.nav.collapsed'], '1');
});

test('a stored expanded choice opens the rail expanded', () => {
  const store = { 'pangolin.nav.collapsed': '0' };
  const label = makeEl({ classes: ['lg:hidden'], matches: ['data-nav-label'] });
  const app = loadApp({
    innerWidth: 1280,
    store,
    extras: { label },
  });

  assert.equal(app.panel.classList.contains('lg:w-64'), true);
  assert.equal(label.classList.contains('lg:hidden'), false);
});

test('a narrow window keeps the drawer expanded even if collapse was stored', () => {
  const store = { 'pangolin.nav.collapsed': '1' };
  const label = makeEl({ classes: ['lg:hidden'], matches: ['data-nav-label'] });
  const app = loadApp({
    innerWidth: 800,
    store,
    extras: { label },
  });

  assert.equal(app.panel.classList.contains('lg:w-64'), true);
  assert.equal(label.classList.contains('lg:hidden'), false);
});

test('opening one nav section closes the others', () => {
  const resources = makeEl({
    attrs: { 'data-nav-section': '' },
    matches: ['data-nav-section'],
  });
  const observability = makeEl({
    attrs: { 'data-nav-section': '' },
    matches: ['data-nav-section'],
  });
  resources.open = true;
  observability.open = false;
  resources.contains = () => false;
  observability.contains = () => false;

  const app = loadApp({
    innerWidth: 1280,
    store: { 'pangolin.nav.collapsed': '0' },
    extras: { sections: [resources, observability] },
  });

  observability.open = true;
  for (const handler of app.handlers.toggle || []) {
    handler({ target: observability });
  }

  assert.equal(observability.open, true);
  assert.equal(resources.open, false);
});

test('a collapsed rail opens every nav section', () => {
  const resources = makeEl({
    attrs: { 'data-nav-section': '' },
    matches: ['data-nav-section'],
  });
  const observability = makeEl({
    attrs: { 'data-nav-section': '' },
    matches: ['data-nav-section'],
  });
  resources.open = false;
  observability.open = false;

  loadApp({
    innerWidth: 1280,
    extras: { sections: [resources, observability] },
  });

  assert.equal(resources.open, true);
  assert.equal(observability.open, true);
});

test('the drawer is found by its hook and not by its id', () => {
  const source = fs.readFileSync(APP_JS, 'utf8');
  assert.ok(!source.includes('#menu-toggle'), 'the toggle must not be found by its id');
  assert.ok(!source.includes('#mobile-nav'), 'the drawer must not be found by its id');
  assert.ok(!source.includes('#nav-drawer'), 'the drawer must not be found by its id');
  assert.ok(
    source.includes('data-nav-toggle') && source.includes('data-nav-panel'),
    'the drawer must be found by its hooks'
  );
  assert.ok(
    source.includes('data-nav-backdrop'),
    'the backdrop must be found by its hook'
  );
  assert.ok(
    source.includes('1024'),
    'the drawer must close at the lg breakpoint'
  );
});
