# Admin UI — the operator's view

This is the **single source of truth** for the shape of the Pangolin
admin UI: the page skeleton, the form pages, the feedback, the
navigation, the class recipes, the colours and the typography.

It answers the question *"what does the operator see, and what happens
when they click?"*. The other admin documents answer the other
questions:

| Document | Question it answers |
| --- | --- |
| [ui-ux.md](ui-ux.md) (this one) | What the page looks like and what a click does |
| [template-guide.md](template-guide.md) | How the Askama templates are written |
| [i18n.md](i18n.md) | How a string reaches the operator |

A rule that lives here and a rule that lives in `docs/design/*` are
different rules: the design documents describe **behaviour, algorithms,
endpoints and contracts**; they point here for the shape of the page
that shows them.

---

## 1. Scope and consolidation rules

**The admin UI is Askama (Rust SSR) + Tailwind 3.4 utility + htmx 2.0.9.**
Nothing else: no client-side framework, no build step for the
templates, no hand-written CSS outside `assets/tailwindcss.css`.

| Layer | Choice | Note |
| --- | --- | --- |
| Templates | Askama 0.16 (Rust SSR) | server-rendered, zero client build |
| Styling | Tailwind 3.4 utility | **new code writes no `@apply` class** (§12) |
| Interaction | htmx 2.0.9 (`cdn.jsdelivr.net`) | the only script the page loads besides `app.js` |
| Client glue | `assets/app.js` | every behaviour hangs off a `data-*` hook |

The templates live under `crates/admin/templates/`:

```
crates/admin/templates/
├── layouts/base.html      # the outer chrome every full page extends
├── pages/<resource>/      # the full pages (list, new, edit)
├── views/<resource>/      # the fragments a page includes
└── components/            # the fragments more than one page includes
```

Five rules hold everywhere:

1. **A Tailwind utility, never a legacy `@apply` class.** The classes
   in `assets/tailwindcss.css` are deprecated (§12).
2. **Every behaviour hangs off a `data-*` hook.** The script finds
   elements by hook, never by class name.
3. **No per-page `<script>`.** `layouts/base.html` loads `app.js` and
   htmx; a page that needs more adds a hook.
4. **Every colour is a token.** No raw hex, so the dark mode follows
   automatically.
5. **Every operator-facing string comes from the catalog.** Not from a
   template, not from Rust (§10).

## 2. The page skeleton

Every full page is:

```html
<main class="px-4 py-6 md:px-6 lg:px-8 max-w-7xl mx-auto">
  <div class="mb-6">
    <a href="/<list>">…back…</a>
    <h1 id="<page>-title">…title…</h1>
    <p>…subtitle…</p>
  </div>
  …the page's own body…
</main>
```

- The `<main>` is **wide**: `max-w-7xl`, the same width the list pages
  use. A narrow column turns a short field into a 1200-pixel input box
  and leaves the rest of the screen empty.
- The back link, the title and the subtitle live in a block of their
  own above the body, so every page opens the same way.
- The application bar above the `<main>` is **60 pixels tall** (a
  36-pixel logo plus `py-3`). Six sticky offsets depend on that
  number: the form header's `top-[60px]`, the bot filter row's
  `top-[104px]` and the settings page's three `lg:top-[120px]`
  panels. If the bar's height changes, all of them change with it.

### The application bar

The bar above the `<main>` is the application bar: the brand on the
left, the navigation in the middle, the account menu on the right. It
is the only navigation between the pages, so its shape is a contract.

**Composition.**

| Part | Markup | What it holds |
| --- | --- | --- |
| The brand | `<a href="/">` | the logo and the wordmark |
| The row | `<nav data-nav-desktop class="hidden xl:flex">` | the destinations |
| The account menu | `<details>` | the language list and the sign-out form |
| The menu button | `<button data-nav-toggle>` | opens the drawer |
| The drawer | `<nav id="nav-drawer" data-nav-panel>` | the same destinations, in flow |

The destinations are written **once**, in
`components/_nav_items.html`, and included by the row and by the
drawer. The two lists used to be written out twice, and they drifted
apart: a destination in one of them and not the other is a page the
operator cannot reach.

**Breakpoints.** The row is shown at **1280 pixels** (`xl`) and
wider; below that the bar shows the menu button and the drawer. The
1024–1279 pixel band uses the drawer as well: the row would need
about 1013 of the 1024 pixels it has, and a label that is one
character longer breaks the row.

**The 60-pixel contract.** The bar is 60 pixels tall: a 36-pixel logo
plus `py-3`. The row's entries carry `xl:py-0 xl:h-9` — 36 pixels,
the logo's height — so the bar does not grow and the sticky offsets
keep their values.

**The width budget.** The nine entries plus the Logs group need about
869 pixels at `text-sm`, the brand about 114 and the account button
about 40 — roughly 1055 of the 1248 pixels the `max-w-7xl` container
offers at 1280 pixels, so about 15 percent of headroom. The durable
guard is the **cap of ten top-level entries**: a new destination is a
decision, not a row that quietly grows past the bar's width.

**The active treatment.** The current page is white over a 2-pixel
`border-accent-500` underline and carries `aria-current="page"` —
the same treatment the page subnavs use, so the bar and the subnav
read as one system. The other entries are `text-slate-300` and light
up on hover.

**The disclosure.** The four log pages — access, bot, referral and
tunnel — are one family, and they hang under one `<details>` group
instead of taking four slots in the row. The group opens without
JavaScript, and its four children are named by the title keys their
own pages use (`logs.title`, `bots.title`, `referers.title`,
`logs_tun.title`), so the navigation and the page heading say the
same thing in one place.

The group and the account menu are native `<details>` elements, and
that is what keeps them usable without JavaScript. They open and close
on their own; they do **not** close on `Escape` or on a click
outside — the only thing the script closes is the drawer, because the
drawer is the only one of the three that the script opened.

**The drawer.** Below 1280 pixels the drawer carries the same
destinations in flow below the bar. Its rows are `py-3 text-sm` — 44
pixels, a touch target — and it scrolls (`max-h-… overflow-y-auto`)
when it does not fit. Without JavaScript it is shown unconditionally
(the `<noscript>` rules in `layouts/base.html`): a phone without a
script would otherwise have no navigation at all.

**The ARIA contract.**

| Element | Attribute | Value |
| --- | --- | --- |
| The row | `aria-label` | `nav.label_main` — "Main navigation" |
| The drawer | `aria-label` | `nav.label_menu` — "Navigation menu" |
| The menu button | `aria-label` | `nav.menu` — "Menu" |
| The menu button | `aria-expanded` | `false` while the drawer is closed |
| The menu button | `aria-controls` | the drawer's `id` |
| The current entry | `aria-current` | `page` |
| The account button | `aria-label` | `nav.account` — the same string as its visible label |

## 3. The page types

| Type | Examples | Shape |
| --- | --- | --- |
| **List** | `/sites`, `/domains`, `/dns`, `/tun`, `/certs` | a table (desktop) and a card list (mobile), a header with the "add" action |
| **Form** | `/sites/new`, `/domains/new`, `/dns/new`, `/tun/new`, `/certs/new` | the form header, the error summary, the form body (§4) |
| **Summary** | `/` (Overview), `/traffic` (Traffic), `/ratelimit` (Rate limiting) | a grid of widgets, each polled or static |
| **Log** | `/logs`, `/logs/access/history`, `/logs/access/stats`, `/logs/bots`, `/logs/referers`, `/logs/tun` | live counters plus a table or a stream |

This document describes the **form** pages in full. The other types
follow the same skeleton; their widgets are described where the
behaviour they show is described (`docs/design/*`).

## 4. Form pages

### The form header

Every form page opens with one **page-level form header**:

```html
{# The page-level form header: the page's own navigation on the left,
   the form's action buttons on the right. #}
<div data-form-header
     class="sticky top-[60px] z-40 min-h-11 mb-6 flex items-center justify-between gap-4
            px-3 rounded-lg border border-slate-200 dark:border-slate-700
            bg-white dark:bg-slate-800">
  <div data-form-header-nav class="min-w-0 flex-1">
    …the tab strip (sites) / the subnav (settings) / nothing…
  </div>
  <div data-form-header-actions class="flex items-center gap-2 shrink-0">
    …the submit button and the cancel link…
  </div>
</div>
```

The three hooks are the contract:

| Hook | What it holds |
| --- | --- |
| `data-form-header` | the bar itself |
| `data-form-header-nav` | the page's own navigation: the tab strip (site form), the panel subnav (settings), empty otherwise |
| `data-form-header-actions` | the form's buttons: submit, cancel, and whatever else the form offers |

- The header lives **inside the `<form>`**. The submit button has to
  belong to the form, and the site form's tab strip has to stay inside
  it too: `assets/app.js` finds the panels with
  `strip.closest('form')`, so a strip outside the form would break the
  switch.
- The header **sticks below the application bar** on the site form and
  on the settings page: those two pages are long enough for the
  operator to lose the button. The other four forms are short, so
  their header is a static row at the top of the form — a sticky bar
  over three fields is decoration.
- The header has an **opaque background** (`bg-white dark:bg-slate-800`),
  because the content that scrolls behind it must not show through.
- `min-h-11` (44 pixels) is a **minimum**, not a fixed height: the
  site form's tab strip wraps on a narrow viewport and the header grows
  with it.

### The error summary

The form-level error summary sits **right below the header**, outside
every panel and inside the `<form>`:

```html
<div data-tab-error role="alert"
     class="flex items-start gap-3 p-3.5 mb-6 bg-red-50 dark:bg-red-900/30
            border border-red-200 dark:border-red-500/30 rounded-lg">
  <svg class="w-5 h-5 flex-shrink-0 text-red-500 dark:text-red-400" …></svg>
  <div class="flex-1 min-w-0"><p class="text-sm font-medium text-red-800 dark:text-red-200">…</p></div>
</div>
```

A field-level error is rendered next to its field as well; the summary
stays for context. The summary is outside every panel so it is
readable whichever panel is open — the error may belong to a field of
another one.

### The form body

The body holds the fields, grouped into **panels**:

- A panel is a `[data-tab-panel]` element. A panel is hidden with the
  `hidden` attribute, never by disabling its inputs: **a hidden
  panel's fields still take part in the submission.** The site form
  saves its policy and its bot list even when those panels are closed.
- A panel that groups its fields into two halves uses a
  `lg:grid-cols-12` container with a `lg:col-span-5` and a
  `lg:col-span-7` child, and the container carries `items-start`.
- **No scroll container inside a form.** The page scrolls. A table
  inside a `max-h-* overflow-y-auto` box needs a second scroll of its
  own, and the mouse wheel traps the operator in it.

### The pages

| Page | Header navigation | Body |
| --- | --- | --- |
| `/sites/new`, `/sites/edit` | the five tabs (`basic` / `limiter` / `cdn` / `bots` / `pages`) | five panels; the bot panel's table spans the page; the filter row sticks below the header |
| `/domains/new`, `/domains/{domain}/edit` | none | the identity (5 columns) beside the certificate (7 columns) |
| `/dns/new`, `/dns/{name}/edit` | none | the provider's identity, then its credentials |
| `/tun/new`, `/tun/edit` | none | one panel: the identity (5 columns) beside the credentials (7 columns) |
| `/certs/new` | none | one panel: the domain (5 columns) beside the files (7 columns) |
| `/settings` | the three panel links (gateway / reputation / dashboard) | three panels, each with its own `<form>` |

**A form with a single panel draws no tab strip.** The strip would be
decoration. The domain and the DNS forms have no tabs at all: their
fields fit on one page, and a strip would only make the operator click
once more to reach the second group of fields.

### The site form's tab strip

```html
<div data-tab-strip class="border-b border-slate-200 dark:border-slate-700">
  <nav role="tablist" aria-labelledby="site-form-title" class="flex flex-wrap gap-6 -mb-px">
    <a href="{{ tab_url }}" data-tab-link="basic" role="tab" id="site-tab-basic"
       aria-controls="site-panel-basic"
       aria-selected="…" tabindex="…"
       class="px-1 py-2 text-sm font-medium whitespace-nowrap border-b-2 transition-colors …">…</a>
    …
  </nav>
</div>
```

- The strip **wraps** (`flex-wrap`) instead of scrolling sideways: a
  narrow viewport must not hide the tabs behind a horizontal
  scrollbar.
- Every tab is a **real link** to the same page with a different
  `?tab=`, so a deep link, a refresh and the back button all work
  without any client-side JavaScript. The script only takes over the
  *switch*.
- The script keeps the open tab in a hidden `<input type="hidden"
  name="tab">`, so a failed submission comes back to the panel the
  operator was on.

### The site form's bot list

```html
<div data-bot-list>
  <div class="sticky top-[104px] z-30 -mx-6 px-6 mb-3 flex flex-wrap items-center gap-3
              bg-white dark:bg-slate-800 py-2">
    …the filter box, the counter, the two bulk buttons…
  </div>
  <div class="border border-slate-200 dark:border-slate-700 rounded-lg">
    <table class="min-w-full text-sm">…</table>
  </div>
</div>
```

The filter row sticks at **104 pixels** — the 60-pixel application bar
plus the 44-pixel form header. The offset is a second hardcoded
constant, and it assumes the header is exactly 44 pixels tall: on a
narrow viewport the tab strip wraps, the header grows with it, and the
header (opaque, `z-40`) paints over the **top** of the filter row
(`z-30`). The row's controls are then half covered until the operator
scrolls the page past the header.

That is the trade-off the layout makes: the strip wraps (the tabs stay
reachable) and the header grows (the buttons stay reachable), and the
filter row is what pays. Deriving the offset from the header's
measured height instead of a second constant would remove it — the
header's height is known to the browser, and a small script could
publish it as a custom property. Until then the offset has to move
with the header.

### The site form's rate-limit groups

The seven numbers fall into three groups — the request limit, the page
limit and the tracking bookkeeping — because seven numbers in one row
tell the operator nothing about which numbers belong together:

```html
<div class="grid grid-cols-1 lg:grid-cols-3 gap-6 items-start">
  <fieldset class="min-w-0 border-t border-slate-200 dark:border-slate-700 pt-3">
    <legend class="text-sm font-semibold …">{{ lang.t("sites.form.rate_limit_group_request") }}</legend>
    …rate_limit_req_limit, rate_limit_req_window_secs…
  </fieldset>
  …the page group, the tracking group…
</div>
```

A group carries a **title and a rule above it**. A rule is lighter than
a filled box, and the title says which numbers belong together.

### The settings page's gateway panel

The gateway panel holds the `system_config` row: the provider, the
gateway headers, the origin guard and — since issue #406 — the **log
retention**. The retention is a group of four numbers in the same
shape as the rate-limit groups, because it is the same thing: numbers
that belong together, with a title that says so.

```html
<fieldset class="min-w-0 border-t border-slate-200 dark:border-slate-700 pt-3">
  <legend class="text-sm font-semibold …">{{ lang.t("settings.log_retention.title") }}</legend>
  …log_access_retention_days, log_bot_retention_days,
  log_referer_retention_days, log_cleanup_interval_secs…
</fieldset>
```

The card names the three directories it affects, read-only, and ends
with the warning of §5 — the dashboard owns the row, so its next sync
overwrites a value changed here. The bounds the form advertises come
from the parser: the maximum retention is `MAX_RETENTION_DAYS` and the
cleanup interval is either `0` or at least
`MIN_CLEANUP_INTERVAL_SECS` seconds.

## 5. Feedback

Every state the operator can be in has a shape of its own.

| State | Shape |
| --- | --- |
| **Error** (form-level) | the summary below the header (§4) |
| **Error** (field-level) | a red line under the field, with a warning icon |
| **Warning** (a secret in cleartext, a stale list) | an amber note with a `border-l-4 border-amber-500` |
| **Success** (a save, a rotation) | an emerald note with a `border-l-4 border-emerald-500` |
| **Notice** (a completed action) | the same emerald note, announced with `role="status"` |
| **Live state** (the writer's health, the Dashboard connection) | a polled widget; the polling interval belongs to the feature, not the page |

- A message that belongs to a **field** sits with the field. A message
  that belongs to the **page** sits in the summary. A message that
  belongs to a **panel** sits at the top of that panel's column.
- The error summary carries `role="alert"`; a notice carries
  `role="status"`. A message the operator did not ask for must not
  steal the focus.
- The messages of the three settings panels are **per panel**: a
  message about the bearer token belongs next to the token field, not
  in a panel the operator did not submit.

## 6. Navigation and how a change travels

### The page's own navigation

Two forms of it exist, and they behave differently:

| Navigation | Hook | How it switches |
| --- | --- | --- |
| **Tab strip** (site form) | `[data-tab-strip]` → `[data-tab-link]` → `[data-tab-panel]` | the script flips the panels' `hidden` attribute; the URL carries the tab |
| **Subnav** (settings) | `views/settings/_subnav.html` | a whole-page GET — `/settings?tab=…` |

The site form's tab is a **query parameter**: `?tab=<id>`. The server
reads it and picks the panel; an unknown or missing value falls back to
the page's first tab.

The settings page's panel is a whole-page navigation. The switch is a
GET, so the panels share one page but each one is a fresh render.

### What a click does

| Click | Result |
| --- | --- |
| A tab link | the panel swaps, the URL changes, **the page does not reload** — what the operator typed stays |
| A subnav link | the page reloads with the other panel open |
| The Logs disclosure | the group's four log pages open under the trigger; the page does not reload |
| The menu button | the drawer opens below the bar; `Escape` closes it, and so does widening the window past 1280 pixels |
| The save key in the form header | the form of the **open** panel is submitted |
| A bulk button in the bot list | the rows the filter shows are ticked or unticked |
| A delete button | an HTMX `DELETE`; the row disappears without a reload |

`assets/app.js` takes over the *switch* only. It intercepts the click,
flips the `hidden` attributes, moves the accent classes onto the tab
that is now open, updates `aria-selected` and the roving `tabindex`,
writes the new URL with `history.pushState` and keeps the hidden `tab`
field in sync. The arrow keys move between the tabs, `Home` and `End`
jump to the first and the last one, and a `popstate` listener follows
the back button, so the URL and the open panel never disagree.

Without JavaScript the site form falls back to the scrolling form it
used to be. The rules live in a `<noscript>` block in
`layouts/base.html`:

```html
<noscript>
  <style>
    [data-tab-panel]{display:block !important}
    [data-tab-strip]{display:none !important}
  </style>
</noscript>
```

A browser that runs scripts never parses the content of a `<noscript>`
element, so the rules apply to exactly the browsers that need them.

### Progressive disclosure

A form renders **all** its fields; the script hides what does not
apply. The server therefore never depends on what the browser
managed to show:

- The DNS form's credential panels are switched by the script; the
  hidden ones are disabled, so their `required` controls never block
  the submission.
- A **tabbed form carries `novalidate`**: the browser refuses to
  submit a form whose `required` control it cannot show, and it would
  block the submission with a message the operator never sees. The
  server validates every field anyway.

## 7. The component library — canonical utility skeletons

Copy these; they are the recipes the whole UI is built from. Every
colour in them comes from the tokens in §8, so a theme change touches
the tokens and nothing else.

### Primary button

```html
<button type="submit"
  class="inline-flex items-center justify-center gap-2 rounded-lg
         bg-accent-500 hover:bg-accent-600 active:bg-accent-700
         px-4 py-2.5 text-sm font-medium text-white
         shadow-sm hover:shadow-md hover:-translate-y-px active:translate-y-0
         focus-visible:outline-none focus-visible:ring-2
         focus-visible:ring-accent-500 focus-visible:ring-offset-2
         disabled:opacity-50 disabled:cursor-not-allowed transition">
  Action
</button>
```

### Secondary button (cancel, back)

```html
<a class="inline-flex items-center justify-center gap-2 rounded-lg
          border border-slate-300 dark:border-slate-600
          bg-white dark:bg-slate-800
          px-4 py-2.5 text-sm font-medium
          text-slate-700 dark:text-slate-200
          hover:bg-slate-50 dark:hover:bg-slate-700
          focus-visible:outline-none focus-visible:ring-2
          focus-visible:ring-accent-500 focus-visible:ring-offset-2
          transition-colors">
  Cancel
</a>
```

### Input

```html
<input class="w-full rounded-lg border border-slate-300 dark:border-slate-600
              bg-white dark:bg-slate-900 px-3 py-2.5
              text-sm text-slate-900 dark:text-slate-100
              placeholder:text-slate-400
              focus:border-accent-500 focus:outline-none focus:ring-4
              focus:ring-accent-500/10
              disabled:bg-slate-50 disabled:text-slate-500">
```

### Card (the form body's panel)

```html
<section class="rounded-xl border border-slate-200 dark:border-slate-700
                bg-white dark:bg-slate-800 p-6 space-y-5">
  …
</section>
```

### Notes (error / warning / success)

```html
<!-- error -->
<div role="alert" class="flex items-start gap-3 rounded-lg border-l-4
                         border-red-500 bg-red-50 dark:bg-red-900/20
                         px-4 py-3 text-sm text-red-900 dark:text-red-100">
  <svg class="w-5 h-5 flex-shrink-0" …/><span>…</span>
</div>

<!-- warning -->
<div role="note" class="flex items-start gap-3 rounded-lg border-l-4
                        border-amber-500 bg-amber-50 dark:bg-amber-900/20
                        px-4 py-3 text-sm text-amber-900 dark:text-amber-100">
  …
</div>

<!-- success -->
<div role="status" class="rounded-lg border-l-4 border-emerald-500 bg-emerald-50
                         dark:bg-emerald-900/20 px-4 py-2 text-sm
                         text-emerald-900 dark:text-emerald-100">
  ✓ …
</div>
```

### Table

```html
<div class="overflow-x-auto border border-slate-200 dark:border-slate-700 rounded-xl">
  <table class="w-full border-collapse">
    <thead class="bg-slate-50 dark:bg-slate-800 border-b-2 border-slate-200 dark:border-slate-700">
      <tr>
        <th class="px-4 py-3 text-left text-xs font-semibold
                   text-slate-600 dark:text-slate-400 uppercase tracking-wide">…</th>
      </tr>
    </thead>
    <tbody class="divide-y divide-slate-200 dark:divide-slate-700">
      <tr class="hover:bg-slate-50 dark:hover:bg-slate-800/30">
        <td class="px-4 py-3 text-sm">…</td>
      </tr>
    </tbody>
  </table>
</div>
```

### Status badge

```html
<span class="inline-flex items-center px-2 py-0.5 rounded-full text-xs font-medium
             bg-emerald-100 dark:bg-emerald-900/30
             text-emerald-700 dark:text-emerald-300">Enabled</span>
```

### Radio as a card (no JavaScript)

```html
<label class="cursor-pointer">
  <input type="radio" name="kind" value="x" class="sr-only peer">
  <div class="rounded-xl border-2 border-slate-200 dark:border-slate-700
              bg-white dark:bg-slate-900 p-4 transition-colors
              hover:border-slate-300 dark:hover:border-slate-600
              peer-checked:border-accent-500
              peer-checked:bg-accent-50 dark:peer-checked:bg-accent-500/10
              peer-focus-visible:ring-2 peer-focus-visible:ring-accent-500
              peer-focus-visible:ring-offset-2">
    …
  </div>
</label>
```

### Password field (show / hide)

```html
<div class="relative">
  <input id="api_token" type="password" class="w-full rounded-lg … pr-10">
  <button type="button" data-toggle-password="api_token" aria-label="…"
    class="absolute inset-y-0 right-0 flex items-center px-3
           text-slate-400 hover:text-slate-700 dark:hover:text-slate-200">
    <svg class="h-4 w-4" …/>
  </button>
</div>
```

The hook's behaviour is in `app.js`; a template never writes it again.

### Tailwind idioms

1. **Space, don't repeat.** `space-y-*` on the parent beats an `mb-*`
   on every child.
2. **`peer` for the linkage.** A radio-as-card or a linked checkbox
   needs no JavaScript.
3. **`data-*` for the hooks.** `data-test-connection` is more stable
   than a class name.
4. **`focus-visible:ring-2`.** The ring appears for the keyboard, not
   for the mouse.
5. **`dark:` everywhere.** `bg-white dark:bg-slate-800`.
6. **Progressive disclosure.** Render every field; the script hides
   what does not apply; the server never depends on it.
7. **`focus-visible:ring-offset-2`** on a light background, so the
   ring stays visible.

## 8. Colour, typography, dark mode

The source of the tokens is `tailwind.config.js`.

### Colour tokens

| Token | Value | Use |
| --- | --- | --- |
| `accent-500` | `#F59E0B` | the primary button, the links, the selected state |
| `accent-600` / `accent-700` | `#D97706` / `#B45309` | hover / active |
| `accent-50` … `accent-900` | the amber scale | accents |
| `slate-50` / `slate-100` | — | the page and card background (light) |
| `slate-200` / `slate-300` | — | the borders and the rules |
| `slate-500` / `slate-600` / `slate-700` | — | the secondary text, the placeholders |
| `slate-800` / `slate-900` | — | the background and the headings (dark) |
| `red-50 … red-900` | — | the errors, the deletions, the danger |
| `emerald-100 … emerald-900` | — | the successes, the online state, the enabled state |
| `amber-50 … amber-900` | — | the warnings (a secret in cleartext, a stale list) |

**Not used:** `rose-*` (folded into `red-*`), `orange-*` (folded into
`amber-*`), `gray-*` (everything goes through `slate-*`), and any raw
hex value.

### Typography

| Class | Size | Use |
| --- | --- | --- |
| `text-xs` | 12 | the captions, the labels, the table headers |
| `text-sm` | 14 | the body, the secondary text, the buttons |
| `text-base` | 16 | the long body text |
| `text-lg` | 18 | the card title |
| `text-xl` | 20 | the section title |
| `text-2xl` | 24 | the page title |
| `text-3xl` | 30 | the page title on a desktop |

| Weight | Use |
| --- | --- |
| `font-normal` (400) | the body |
| `font-medium` (500) | the buttons, the navigation, the emphasis |
| `font-semibold` (600) | the small headings, the table headers |
| `font-bold` (700) | the main title |

- A heading is `text-slate-900 dark:text-white` (or
  `dark:text-slate-100`); the secondary text is
  `text-slate-600 dark:text-slate-300`.
- The monospace font is `font-mono` with `text-xs` or `text-sm` — for
  the identifiers, the paths and the addresses.
- The line height is Tailwind's default (`leading-normal`, 1.5).
  `leading-tight` (1.25) for a large heading, `leading-snug` (1.375)
  for a medium one, `leading-relaxed` (1.625) for a code block.

The font stack is Tailwind's default; no font is bundled:
`system-ui, -apple-system, "Segoe UI", Roboto, …` for the sans and
`ui-monospace, SFMono-Regular, "SF Mono", …` for the mono.

### Dark mode

The dark mode follows the system (`darkMode: 'media'`). Every surface
that the light mode paints white is painted `dark:bg-slate-800` in the
dark one, and every border `dark:border-slate-700`.

## 9. Accessibility

- **Every control has a label.** A `<label for="…">` or an
  `aria-label`; a placeholder is not a label.
- **The tab strip is a tablist.** `role="tablist"` on the `<nav>`,
  `role="tab"` on the links, `role="tabpanel"` on the panels,
  `aria-controls` linking a tab to its panel, `aria-selected` naming
  the open one, and a **roving `tabindex`** — only the open tab is in
  the tab order, the arrow keys move between them.
- **A message is announced.** `role="alert"` for an error, `role="status"`
  for a notice, `aria-live="polite"` for the counters that change while
  the operator reads.
- **The focus ring is visible.** `focus-visible:ring-2` plus
  `focus-visible:ring-offset-2` on a light background.
- **An icon that carries meaning has a name.** The show/hide buttons
  carry an `aria-label`; the decorative icons carry `aria-hidden`.
- **The colour is never the only signal.** An error is a red line *and*
  a message *and* an icon.
- **A disabled control says why.** A button that cannot be pressed
  carries the reason next to it.
- **The form works without JavaScript.** The tabs degrade to a
  scrolling form; the rest of the form posts the same fields.

## 10. Strings

Every operator-facing string — visible text, `title`, `placeholder`,
`aria-label`, `hx-confirm` — comes from the language catalog
(`crates/admin/i18n/<code>.json`), never from the template and never
from Rust.

- A new template struct carries a `pub lang: Lang` field, and the
  route handler that builds it takes a `lang: Lang` and passes it on.
- The technical identifiers stay in the template: `DNS`, `ACME`,
  `HTTP-01`, the status codes, the provider keys, the file paths, the
  host names. They are the literals the residual-English gate
  whitelists.
- The gate (`cargo test -p admin --lib i18n`) fails when a key is
  referenced but missing, when a key is present but never referenced,
  when the two catalogs disagree about the key set, and when a
  template carries English prose that did not come from the catalog.

See [the i18n guide](i18n.md) for the glossary, writing rules, and how
the catalog works.

## 11. The change checklist

Before a change to the admin UI lands:

- [ ] The page follows the skeleton in §2: the `<main>` is
      `max-w-7xl`, the back link / title / subtitle block is above the
      body.
- [ ] The application bar keeps its contract: the row's `py-3` and
      the 36-pixel logo are unchanged, so the sticky offsets keep their
      values.
- [ ] A destination is added to `components/_nav_items.html` — once,
      not to the row and the drawer separately — and the row keeps at
      most ten top-level entries.
- [ ] A form page carries the form header (§4), the submit button is
      in `data-form-header-actions`, and the header is inside the
      `<form>`.
- [ ] No scroll container inside a form.
- [ ] A hidden panel's fields still submit; a panel is hidden with
      `hidden`, not by disabling its inputs.
- [ ] A tabbed form carries `novalidate`.
- [ ] The new code writes **no** `@apply` class and no raw hex value.
- [ ] Every new string is in **both** catalogs.
- [ ] Every new control has a label; the new message has the right
      `role`.
- [ ] The behaviour is unchanged for the operator who never saw the
      old page — a change of shape is not a change of contract.
- [ ] The regression test names the regression it pins.

## 12. Deviations and the legacy list

The rules above are the standard. What is left in the tree is the
exception, and an exception is only allowed to be *removed*, never
extended.

| Legacy | Where | What to do |
| --- | --- | --- |
| The `@apply` component classes (`.btn*`, `.card`, `.input`, `.alert*`, `.table*`, `.badge*`, `.nav-link*`, `.spinner`, `.status-*`, `.checkbox`, `.radio`, `.textarea`, `.select`) | `assets/tailwindcss.css` (marked `@deprecated`) | **only delete, never add.** A new component is a utility (§7) |

The list, summary, and log pages still use the legacy
classes. That is the **deviation**, not the rule: they are migrated
when they are touched, and the migration is a pull request of its own.
The six form pages carry none of them.

Three conventions keep the legacy classes out, and each of them was a
deviation once:

- **No scroll container inside a form** — the page scrolls (§4).
- **`amber-*`, never `orange-*`** — the functional colours are the
  amber scale (§8).
- **One load of `app.js`** — `layouts/base.html` loads it; a page
  never loads it again.
