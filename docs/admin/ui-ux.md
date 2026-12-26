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
<main class="min-w-0 w-full px-4 py-6 md:px-6 lg:px-8">
  <div class="mb-6">
    <a href="/<list>">…back…</a>
    <h1 id="<page>-title">…title…</h1>
    <p>…subtitle…</p>
  </div>
  …the page's own body…
</main>
```

- The `<main>` fills the content column: `min-w-0 w-full`, with the
  same padding on every page. A `max-w-*` cap left unused canvas
  beside the sidebar, and pages looked wide or narrow depending on
  the viewport. `min-w-0` keeps a long URL in a table or an activity
  row from stretching the page past a phone viewport: the `<main>` is
  a flex item of the content column, and without those two classes
  the item sizes to its content instead of to the column.
- The back link, the title and the subtitle live in a block of their
  own above the body, so every page opens the same way. A form
  page's action buttons sit below that block and above the tabs,
  on their own row.
- Below 1024 pixels a **60-pixel top bar** (`h-[60px]`) holds the
  menu button. Two sticky offsets depend on that number on a narrow
  viewport: the form header's `top-[60px]` and the bot filter row's
  `top-[151px]`. At `lg` and wider there is no top bar, so the same
  headers stick at `lg:top-0` and `lg:top-[91px]`, and the settings
  side panels at `lg:top-[107px]`.
- The page canvas is `bg-slate-50 dark:bg-slate-950`. Cards, tables
  and form panels sit on that canvas as white (or `dark:bg-slate-800`)
  surfaces, so a list and a dashboard read as one product. The
  `slate-*` scale is the warm neutral derived from the mark (§8),
  not Tailwind's cool grey.

### The shell

Every full page is a dashboard shell: a **sidebar** of destinations
and the `<main>` of §2. Below 1024 pixels a 60-pixel top bar opens
the overlay drawer. The sidebar is the only navigation between the
pages, so its shape is a contract.

**Composition.**

| Part | Markup | What it holds |
| --- | --- | --- |
| The sidebar | `<aside id="nav-drawer" data-nav-panel>` | the brand, the destinations, the collapse control and the account menu |
| The destinations | `<nav>` inside the sidebar | the grouped list, written once |
| The account menu | `<details>` at the bottom of the sidebar | the language list and the sign-out form |
| The collapse control | `<button data-nav-collapse>` | a button on the vertical divider that expands the desktop icon rail, or collapses it again |
| The top bar | `<header class="h-[60px] lg:hidden">` | the menu button on a narrow viewport |
| The menu button | `<button data-nav-toggle>` | opens the overlay drawer |
| The backdrop | `[data-nav-backdrop]` | closes the drawer on a click |
| The brand mark | `/assets/logo.png` | the KynoCDN mark at 24×24 pixels; `/favicon.ico` is the same mark |

The destinations are written **once**, in
`components/_nav_items.html`, and included by the sidebar. The
desktop sidebar and the mobile drawer are the same panel: a
destination that lived in two lists drifted apart, and a page the
operator cannot reach is a page that does not exist. The account
menu is the last item of that panel.

**Groups.** The destinations fall into four groups, and each group
carries a catalog label:

| Group | Key | Destinations |
| --- | --- | --- |
| Overview | `nav.dashboard` | `/` |
| Resources | `nav.group.resources` | `/sites`, `/domains`, `/tun`, `/certs`, `/dns` |
| Observability | `nav.group.observability` | `/traffic`, `/ratelimit`, and the four log pages |
| System | `nav.group.system` | `/settings` |

The four log pages — access, bot, referral and tunnel — are one
family. They sit under the Observability group as ordinary entries,
named by the title keys their own pages use (`logs.title`,
`bots.title`, `referers.title`, `logs_tun.title`), so the navigation
and the page heading say the same thing in one place.

**Section fold.** Resources, Observability and System are
disclosures. Overview stays outside them. At most one section is
open: opening another closes the one that was open, so the list is
less likely to need a scroll. The section that holds the current
page opens with the page; on Overview every section starts closed.
A collapsed icon rail shows every destination icon, because the
section titles are hidden and a closed section would hide the
icons the rail exists to show. Expanding the rail restores the
single open section.

**Breakpoints.** The sidebar is shown at **1024 pixels** (`lg`) and
wider, fixed to the left of the canvas. Below that the top bar shows
the menu button, and the same sidebar opens as an overlay drawer.
The old 1280-pixel (`xl`) breakpoint existed because a horizontal
row of destinations ran out of width; a vertical list does not.

**Collapse.** At `lg` and wider the sidebar opens as an icon rail
(`lg:w-16`). Labels, group titles and the brand lockup hide; the
icons, the brand mark and the account icon stay. The collapse
control is a small button that sits on the vertical divider between
the sidebar and the canvas, centered in the viewport. A click
expands the rail to 256 pixels, and a second click collapses it
again; the chevron points toward the action. The choice is stored
in `localStorage` under `pangolin.nav.collapsed` (`1` collapsed,
`0` expanded) and applied again on the next page — a blocking
script right after the sidebar applies a stored expanded choice
before the deferred bundle runs, so a reload of an expanded rail
does not flash as icons. With no stored choice the rail stays
collapsed. Below 1024 pixels the overlay drawer is always the full
256-pixel panel: a collapsed drawer would hide the labels the
operator opened the menu to read. Without JavaScript the desktop
sidebar stays expanded, because the control that would open it
cannot run.

**The brand lockup.** The sidebar brand is the mark at 24×24
pixels, the word `Pangolin`, and beside it the smaller line
`by KynoCDN` (`nav.brand_by`). The mobile top bar uses the same
lockup. When the sidebar collapses to icons, the words hide and
the mark stays. At 24 pixels the mark sits inside the 60-pixel
brand row and the 64-pixel icon rail with a margin on each side.
The image keeps that size (`max-w-none`): the stylesheet otherwise
caps an image at the parent width.

**The 60-pixel contract.** Below 1024 pixels the top bar is 60
pixels tall (`h-[60px]`). At `lg` and wider the top bar is hidden
(`lg:hidden`) and the content starts at the top of the canvas.

**The active treatment.** The current page carries a 2-pixel
`border-l-2 border-accent-500` bar, a `bg-slate-800` fill, white
text, and `aria-current="page"`. The other entries are
`text-slate-300` and light up on hover. Each entry carries an icon
and its label; the icon is decorative (`aria-hidden`).

**The drawer.** Below 1024 pixels the sidebar is an overlay: `fixed`,
`z-50`, and `hidden` until the menu button opens it. A
`[data-nav-backdrop]` covers the page behind it. The script closes
the drawer on `Escape`, on a click of the backdrop, and when the
window grows past 1024 pixels — the persistent sidebar takes over,
and a drawer left open would sit on top of it. The rows are
`py-3 text-sm` — 44 pixels, a touch target. At `lg` and wider the
same rows tighten to `lg:py-2`, because a pointer does not need a
thumb target and the shorter rows keep the list inside the window.

**The pinned shell.** Admin consoles keep the navigation in the
viewport while the page scrolls. The sidebar is `lg:sticky
lg:top-0 lg:h-screen`: the brand stays at the top, the account
menu stays at the bottom, and only the destination list scrolls
when it is taller than the space between them. The sidebar itself
does not scroll away with the page — that left a gap under
Account and hid the brand. A list that fits shows no scrollbar.
The rail does not clip its overflow: the account panel is wider
than the collapsed icon rail, and a clipped panel hides the
language list and the sign-out.

Without JavaScript the overlay cannot be opened, so below 1024
pixels the `<noscript>` rules in `layouts/base.html` put the sidebar
**in the document flow** and hide the menu button: a phone without a
script would otherwise have no navigation at all.

The account menu is a native `<details>` element, and that is what
keeps it usable without JavaScript. It opens and closes on its own;
it does **not** close on `Escape` or on a click outside — the only
thing the script closes is the drawer, because the drawer is the
only one of the two that the script opened. The panel opens upward:
the menu sits at the bottom of the sidebar.

**The ARIA contract.**

| Element | Attribute | Value |
| --- | --- | --- |
| The destinations | `aria-label` | `nav.label_main` — "Main navigation" |
| The sidebar | `aria-label` | `nav.label_menu` — "Navigation menu" |
| The menu button | `aria-label` | `nav.menu` — "Menu" |
| The menu button | `aria-expanded` | `false` while the drawer is closed |
| The menu button | `aria-controls` | the drawer's `id` |
| The collapse button | `aria-label` | `nav.collapse` while expanded, `nav.expand` while collapsed |
| The collapse button | `aria-expanded` | `true` while the sidebar shows its labels |
| The current entry | `aria-current` | `page` |
| The account button | `aria-label` | `nav.account` — the same string as its visible label |

## 3. The page types

| Type | Examples | Shape |
| --- | --- | --- |
| **List** | `/sites`, `/domains`, `/dns`, `/tun`, `/certs` | a table (desktop) and a card list (mobile), a header with the "add" action |
| **Form** | `/sites/new`, `/domains/new`, `/dns/new`, `/tun/new`, `/certs/new` | the form header, the error summary, the form body (§4) |
| **Summary** | `/` (Overview), `/traffic` (Traffic), `/ratelimit` (Rate limiting) | a grid of widgets, each polled or static |
| **Log** | `/logs`, `/logs/access/history`, `/logs/access/stats`, `/logs/bots`, `/logs/referers`, `/logs/tun` | live counters plus a table or a stream |
| **Catalog** | `/cache` (Edge cache) | a filter row, a table of the cached objects, the pagination and the per-row delete actions |
| **Login** | `/login` | a centred brand stack and the sign-in card |

This document describes the **form** pages in full. The other types
follow the same skeleton; their widgets are described where the
behaviour they show is described (`docs/design/*`).

### The login page

The login page is a centred column: the mark, the brand lockup, the
sign-in card, and the tagline. It carries **no language switcher**:
the switcher's endpoint writes the language cookie and needs a
session, and the login page is where nobody has one yet. The page's
language comes from the language cookie, then the browser's
`Accept-Language`, then the default. An `Accept-Language` tag the
catalogs do not carry — `zh-TW`, `ja` — falls back to the default, so
such an operator signs in in the default language and switches from
the account menu of the sidebar afterwards. The language cookie
outlives the sign-out, so the choice sticks on the login page.

### The Overview

The Overview stacks, from top to bottom: the title and the quick
actions, the five KPI cards, the traffic counters, the edge-cache
card, the live **Blocked clients** list, and **Recent ACME
activity**. The blocked list sits above the activity feed so an
attack is the first live panel the operator reads; the ACME feed
is the longer log and stays at the bottom of the page.

The edge-cache card links to the `/cache` page: the card answers
"how much", the page answers "what" (issue #418).

### The cache page

The `/cache` page is a **catalog** (issue #418). It opens with the
page toolbar: the title, the subtitle, and the **clear the cache**
button — the same action the overview's card carries. A gateway that
runs without a cache shows the disabled banner under the toolbar, the
way the traffic page shows its disabled banner, and the table is
empty.

The **clear the cache** button empties the whole cache. The endpoint
answers with JSON, so the table is fetched again through
`GET /api/cache/entries` once the request is done — with the filters
the operator is looking at. The table below the toolbar is therefore
never stale: a cleared cache shows an empty table at once.

Under the toolbar sits the **filter row**: the host filter, the path
filter, the tier filter, the sort order and the "apply" button. The
filters are a plain GET form, so they survive a reload and a shared
link. The tier filter offers "all tiers", "memory" and "disk"; the
sort order offers "largest first" and "recently used".

Under the filter row sit the **totals** and the **table**, and under the
table the **pagination**. The totals carry the number of matching
objects and their total size, formatted the way the rest of the admin
formats a size. The region is `aria-live="polite"`: the numbers
change in place after every deletion, and the operator reads them.

The table's columns are:

| Column | What it carries |
| --- | --- |
| URL | the host and the path; the primary slot wears a badge |
| Encoding | the `Accept-Encoding` the object was stored for |
| Tier | one badge per tier that holds the object |
| Size | the object's size |
| Age | how long ago the object was stored |
| Fresh until | when the object stops being fresh |
| Hits | how often the object was served |
| Actions | delete this entry, delete this path, delete this site |

The three delete actions sit in the row's last cell, right-aligned,
and each one posts to `/cache/purge` with its scope. The answer is
the refreshed table, so the row disappears without a full page
reload. The "delete this site" action only appears when the row's
host belongs to a site: there is no site to delete otherwise.

Each delete action asks for a confirmation that **names its target**:
the object's address for the entry and the path, the site's name for
the site. A table of a hundred rows must not offer a hundred
identical "are you sure?" questions.

The pagination shows the pages around the current one — five of them
— plus the **first** and the **last** page and the two that turn the
page. A page the operator cannot reach is a page that does not exist.

A filter that matches nothing renders the **no match** state, not an
empty table with no explanation. An unfiltered catalog that holds
nothing renders the **empty** state, and a gateway that runs without
a cache renders neither: the disabled banner above already says it
all.

## 4. Form pages

### The form header

Every form page opens with one **page-level form header**. The
buttons use the same primary and secondary recipes as the list
pages, and they sit one row above the tabs so the two controls
do not share a baseline:

```html
{# The page-level form header: the form's action buttons on the
   first row, the page's own navigation on the second. The buttons
   are the list-page recipes; the tabs keep the underline row. #}
<div data-form-header
     class="sticky top-[60px] lg:top-0 z-40 mb-4
            bg-slate-50 dark:bg-slate-950">
  <div class="flex flex-wrap items-center justify-end gap-2 pb-3">
    <div data-form-header-actions class="flex flex-wrap items-center justify-end gap-2">
      <a class="…the secondary button…">…cancel…</a>
      <button type="submit" class="…the primary button…">…</button>
    </div>
  </div>
  <div data-form-header-nav
       class="min-w-0 border-b border-slate-200 dark:border-slate-700">
    …the tab strip (sites) / the subnav (settings)…
  </div>
</div>
```

A short form drops the sticky classes, the canvas fill, the
action-row padding and the bottom rule: with no tabs, a rule
under two buttons is a second divider above the form card. The
tab strip carries no rule of its own — the navigation slot's
bottom border is the rule the active tab sits on.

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
- The header **sticks below the mobile top bar** (`top-[60px]`) and
  at the top of the canvas on a wide viewport (`lg:top-0`) on the
  site form and on the settings page: those two pages are long
  enough for the operator to lose the button. The other four forms
  are short, so their header is a static row at the top of the form
  — a sticky bar over three fields is decoration.
- The header is a **toolbar on the canvas**, not a card. The
  buttons are the page-level primary and secondary buttons — the
  same recipes the list pages use for New site — so the action
  reads as the page's own control. The tabs stay an underline
  row on the next line. A button that sat on the tab rule, even
  a compact one, shared a baseline with the tabs and lost that
  distinction.
- The primary action is the rightmost control, as it is on a list
  page. Cancel and the other secondary actions sit to its left.
- A sticky header has an **opaque canvas background**
  (`bg-slate-50 dark:bg-slate-950`), because the content that
  scrolls behind it must not show through. A static header leaves
  the canvas showing and needs no fill of its own.
- The stacked header is taller than the old single row. The bot
  filter row and the settings side panels stick below that
  measured height; the offset is named in those sections and
  moves when the header's height moves.
- On a narrow viewport the tab strip wraps and the header grows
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
<div data-tab-strip>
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
  <div class="sticky top-[151px] lg:top-[91px] z-30 -mx-6 px-6 mb-3 flex flex-wrap items-center gap-3
              bg-white dark:bg-slate-800 py-2">
    …the filter box, the counter, the two bulk buttons…
  </div>
  <div class="border border-slate-200 dark:border-slate-700 rounded-lg">
    <table class="min-w-full text-sm">…</table>
  </div>
</div>
```

The filter row sticks at **151 pixels** below 1024 pixels — the
60-pixel top bar plus the 91-pixel stacked form header — and at
**91 pixels** (`lg:top-[91px]`) on a wide viewport, where there is
no top bar. The 91-pixel header is the 40-pixel action row, the
12-pixel gap under it, the 38-pixel tab row and the rule the tabs
sit on.
The offset is a hardcoded constant, and it assumes that height:
on a narrow viewport the tab strip wraps, the header grows with
it, and the header (opaque, `z-40`) paints over the **top** of
the filter row (`z-30`). The row's controls are then half covered
until the operator scrolls the page past the header.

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
| The menu button | the overlay drawer opens; `Escape`, a click of the backdrop, and widening the window past 1024 pixels close it |
| The collapse button | the button on the divider expands the desktop icon rail, or collapses it again; the choice survives a reload |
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
    @media not all and (min-width:1024px){
      [data-nav-panel]{display:flex !important;position:relative !important;width:100% !important;height:auto !important}
      [data-nav-toggle]{display:none !important}
      [data-nav-backdrop]{display:none !important}
    }
    [data-nav-collapse]{display:none !important}
    @media (min-width:1024px){
      [data-nav-panel]{width:16rem !important}
      [data-nav-label],[data-nav-group]{display:revert !important}
    }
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

### Form header action

The buttons in `data-form-header-actions` are the primary and
secondary buttons above. A list page's New key and a form's
Create key are the same control; the form adds Cancel as the
secondary button beside it.

### Card (the form body's panel)

```html
<section class="rounded-xl border border-slate-200 dark:border-slate-700
                bg-white dark:bg-slate-800 p-6 space-y-5">
  …
</section>
```

### KPI card

```html
<a href="/sites" class="rounded-xl border border-slate-200 dark:border-slate-700
                       bg-white dark:bg-slate-800 shadow-sm p-4 md:p-5 h-full
                       hover:border-accent-500 transition-colors">
  <div class="flex items-start justify-between gap-3">
    <div>
      <div class="text-xs uppercase tracking-wider text-slate-500 dark:text-slate-400">Sites</div>
      <div class="mt-1 text-2xl md:text-3xl font-bold tabular-nums text-slate-900 dark:text-white">12</div>
    </div>
    <span class="inline-flex h-9 w-9 items-center justify-center rounded-lg
                 bg-accent-50 dark:bg-accent-500/10 text-accent-600 dark:text-accent-400">
      <svg class="w-5 h-5" aria-hidden="true" …></svg>
    </span>
  </div>
</a>
```

### Sidebar entry

```html
<a href="/sites"
   class="flex items-center gap-2.5 whitespace-nowrap rounded-lg px-3 py-3
          text-sm font-medium border-l-2 transition-colors
          border-transparent text-slate-300 hover:text-white hover:bg-slate-800">
  <svg class="w-4 h-4 shrink-0" aria-hidden="true" …></svg>
  <span>Sites</span>
</a>
```

The current entry swaps the border and the fill:
`border-accent-500 bg-slate-800 text-white`, and carries
`aria-current="page"`.

### Page toolbar

```html
<div class="mb-6 flex flex-col sm:flex-row sm:items-center sm:justify-between gap-4">
  <div>
    <h1 class="text-2xl md:text-3xl font-bold text-slate-900 dark:text-white">…title…</h1>
    <p class="text-slate-600 dark:text-slate-300 text-sm md:text-base mt-1">…subtitle…</p>
  </div>
  <a href="/sites/new" class="…the primary button…">…add…</a>
</div>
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

The source of the tokens is `tailwind.config.js`. The palette is
derived from the KynoCDN mark (`assets/logo.png`): a red-orange
hexagon, a white `K`, and a transparent ground.

### How the mark sets the rules

The opaque pixels of the mark average `#CA3B29`. That red-orange is
the identity. The `K` is near-white (`#F8F8F8`). A filled control
that carries white text uses a stop at least as dark as `#CA3B29`,
because that pair is 5.04:1; the brighter rim of the hexagon
(`#E04020`) is 4.27:1 and fails AA for a 14-pixel label.

Three families, one meaning each:

1. **`accent-*` is the identity.** Primary buttons, links, the focus
   ring, the current nav bar, the selected tab. It is never a
   warning, a success, or a danger.
2. **`slate-*` is the warm neutral.** The mark sits on a warm
   red-orange; a cool grey canvas makes the brand look pasted on.
   The class names stay `slate-*` so the templates do not change,
   and `tailwind.config.js` remaps the scale to the warm values.
3. **State colours keep the state they name.** `amber-*` is a
   warning, `red-*` is an error or a deletion, `emerald-*` is a
   success or an online state. A colour that carries a state is
   never used for the identity.

### Colour tokens

| Token | Value | Use |
| --- | --- | --- |
| `accent-500` | `#CA3B29` | the primary button, the links, the selected state |
| `accent-600` / `accent-700` | `#B02F20` / `#8F261A` | hover / active |
| `accent-50` … `accent-900` | the red-orange scale of the mark | accents |
| `slate-50` / `slate-100` | `#FBF9F7` / `#F6F2EE` | the page canvas and the card background (light) |
| `slate-200` / `slate-300` | `#EAE4DE` / `#D9D2CC` | the borders and the rules |
| `slate-500` / `slate-600` / `slate-700` | `#746C66` / `#5A504B` / `#453C38` | the secondary text, the placeholders |
| `slate-800` / `slate-900` / `slate-950` | `#2A2320` / `#1A1512` / `#0F0B09` | the sidebar, the dark canvas, the headings |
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

The dark mode follows the system (`darkMode: 'media'`). The canvas
is `bg-slate-50 dark:bg-slate-950`. Every surface that the light mode
paints white is painted `dark:bg-slate-800` in the dark one, and
every border `dark:border-slate-700`.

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
      `min-w-0 w-full`, the back link / title / subtitle
      block is above the body.
- [ ] The mobile top bar keeps its 60-pixel height (`h-[60px]`),
      and it is hidden at `lg`, so the sticky offsets keep their
      values.
- [ ] A destination is added to `components/_nav_items.html` — once,
      in the sidebar that the desktop and the drawer share.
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

The six form pages carry none of the legacy classes. A list, summary
or log page that still uses one is migrated in the change that
touches it; a new page writes the utility.

Three conventions keep the legacy classes out, and each of them was a
deviation once:

- **No scroll container inside a form** — the page scrolls (§4).
- **`amber-*`, never `orange-*`** — amber is a warning, not the
  identity (§8).
- **One load of `app.js`** — `layouts/base.html` loads it; a page
  never loads it again.
