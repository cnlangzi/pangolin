# Admin UI template guide

Conventions for `crates/admin/templates/`. Read this before adding a new
table row, button, or form — most patterns are already in place and
copying them keeps the UI consistent.

## Layout

Templates live under `crates/admin/templates/` and use [askama 0.16](https://docs.rs/askama/0.16):

- `layouts/base.html` — outer chrome (nav, footer, htmx script). All
  full pages extend this.
- `pages/<resource>/...html` — top-level pages (list, new, edit).
- `views/<resource>/_table.html` — partial included by the list page
  (desktop `<table>` + mobile `<div>` cards).
- `components/_*.html` — stateless fragments included from one or more
  pages.

Templates render to a single HTML string and are served by
`admin::handle`. The response is post-processed by
`render_with_assets_and_csrf` (`lib.rs`), which substitutes the
`__CSRF__`, `__CSS_HASH__`, `__JS_FILE__`, and `__JS_HASH__` placeholders.

### Askama

Two things about askama 0.16 that the templates rely on:

- **A `{% call %}` is a block.** `{% call name(args) %}` has to
  be closed with `{% endcall %}` — the body between the two is the
  `caller` block the macro may invoke. The tree uses the block form
  with an empty body: none of the macros calls `caller()`, so the
  macro renders exactly its own markup.

  ```html
  {% call lookup::ip_cell(ip=row.ip.as_str()) %}{% endcall %}
  ```

  A macro that takes no body can also be called in expression
  position — `{{ lookup::ip_cell(ip=row.ip.as_str()) }}` — which
  askama renders unescaped too; the block form is what this tree
  uses.

- **`{{ }}` escapes with decimal character references.** A quote in a
  value becomes `&#34;`, not `&quot;`; both spell the same character,
  but a test that looks for the escaped form has to look for the one
  askama writes.

## Wide form pages

**Every** form page in the admin is a **wide, tabbed page** (issue
#386): the same `max-w-7xl` the list pages use, a tab strip, one panel
per group of fields, and an action bar that lives outside every panel.

```html
<main class="px-4 py-6 md:px-6 lg:px-8 max-w-7xl mx-auto">
  <div class="mb-6">…the back link, the title, the subtitle…</div>

  <form method="POST" action="…&amp;tab={{ active_tab }}" class="card p-6">
    {% include "components/_csrf.html" %}
    {% include "views/<resource>/_form_fields.html" %}
  </form>
</main>
```

The shared fragment carries, from top to bottom:

```html
{# the tab strip — only when the form has more than one panel #}
<div data-tab-strip class="mb-6 border-b border-slate-200 dark:border-slate-700">
  <nav role="tablist" aria-labelledby="…-form-title" class="flex gap-6 -mb-px">
    <a href="?tab=basic" data-tab-link="basic" role="tab"
       aria-controls="…-panel-basic"
       aria-selected="{% if active_tab == "basic" %}true{% else %}false{% endif %}"
       tabindex="{% if active_tab == "basic" %}0{% else %}-1{% endif %}"
       class="…border-b-2…">{{ lang.t("….tabs.basic") }}</a>
    …
  </nav>
</div>

{# one panel per group of fields #}
<section id="…-panel-basic" data-tab-panel="basic" role="tabpanel"
         {% if active_tab != "basic" %}hidden{% endif %} class="space-y-6">
  …
</section>

{# the error summary — outside every panel #}
{% if let Some(e) = error %}
<div data-tab-error role="alert" class="…">…</div>
{% endif %}

{# the action bar — outside every panel #}
<div data-tab-action-bar class="sticky bottom-0 z-10 -mx-6 mt-6 px-6 py-3
     flex gap-2 bg-white dark:bg-gray-800 border-t border-slate-200 dark:border-slate-700">
  <button type="submit" class="…">…</button>
  <a href="/<resource>" class="…">{{ lang.t("common.cancel") }}</a>
</div>
```

- **`max-w-7xl`, not `max-w-2xl`.** A narrow column turns a short
  field into a 1200-pixel input box and leaves the rest of the screen
  empty.
- **The action bar is outside every panel.** The operator sees the
  button on every tab, and the bar is `sticky bottom-0` with an
  opaque background, so the content that scrolls behind it does not
  show through. The DNS form has no card around it and therefore uses
  the page's own background (`bg-white dark:bg-slate-900`); the forms
  that live in a card use the card's.
- **The error summary is outside every panel too.** The error may
  belong to a field of another tab, so the summary has to be readable
  no matter which tab is open. A field-level error is rendered next to
  the field as well.
- **Every panel stays in the DOM.** A panel is hidden with the
  `hidden` attribute, never with `disabled` on its inputs: a hidden
  panel's fields still take part in the submission, so the site form
  saves its policy and its bot list even when those panels are closed.
- **A tabbed form carries `novalidate`.** The browser refuses to
  submit a form whose `required` control it cannot show — and a control
  in a hidden panel is one it cannot show. The browser would block the
  submission with a message the operator never sees, so the tabbed
  forms turn its validation off and the server validates every field.
- **The tab travels with the submission in a hidden field.** The
  `<input type="hidden" name="tab">` carries the open tab; the script
  keeps it in sync when the operator switches panels, so a failed
  submission comes back to the panel they were on. The field rides in
  the body, which the server reads before the query string, so it wins
  over the tab the form's action was rendered with.
- **The grid is how a panel groups its fields**, not how the panels
  are laid out. A panel that has two groups of fields uses a
  `lg:grid-cols-12` container with a `lg:col-span-5` and a
  `lg:col-span-7` child, and the container carries `items-start`.
- **The layout goes in the shared fragment**, not in the page
  templates. A form that both a "new" and an "edit" page include has
  one fragment; a layout written in the pages would have to be copied
  into each of them.

### The tab

The tab is a **query parameter**: `?tab=<id>`. The server reads it and
picks the panel; an unknown or missing value falls back to the page's
first tab. The tab strip's links are real links to the same page with
a different `?tab=`, so a deep link, a refresh and the back button all
work without any client-side JavaScript.

`assets/app.js` takes over the *switch* only: it intercepts the click,
flips the panels' `hidden` attribute, moves the tab's accent classes
onto the tab that is now open, updates `aria-selected` and the roving
`tabindex`, writes the new URL with `history.pushState` and keeps the
hidden `tab` field in sync. The page never reloads, so what the
operator typed stays where it is. The left and right arrow keys move
between the tabs, `Home` and `End` jump to the first and the last one;
an arrow-key move replaces the history entry instead of adding one.
A `popstate` listener follows the back button, so the URL and the open
panel never disagree.

Without JavaScript the page falls back to the scrolling form it used
to be. The rules live in a `<noscript>` block in `layouts/base.html`:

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

### The forms that use the model

| Form page | Tabs | Panels |
| --- | --- | --- |
| `/sites/new`, `/sites/edit` | basic / limiter / cdn / bots / pages | five |
| `/domains/new`, `/domains/{domain}/edit` | basic / cert | two |
| `/dns/new`, `/dns/{name}/edit` | basic / credentials | two |
| `/tun/new`, `/tun/edit` | — | one |
| `/certs/new` | — | one |

A form with a single panel draws **no** tab strip: the strip would be
decoration.

### One set of fields, two shells

The domain form is rendered in two places: the wide page and the modal
of the site's domain page (`GET /api/site/{site}/domains/new`). The
**fields** live in `views/domains/_fields.html` and
`views/domains/_cert_fields.html`; the two shells include them:

- `views/domains/_form_fields.html` — the wide shell: the tab strip,
  the two panels, the error summary and the action bar.
- `views/domains/_form_fields_narrow.html` — the narrow shell: one
  column of the same fields, the error summary and its own buttons.
  It carries the `<form>` itself — the modal has no page around it.

The modal's shell therefore has no tab strip and no page navigation,
and the fields it renders are the very same ones the page renders:
the field names and the DOM ids cannot drift apart.

## Mutations

Every mutating action (create / update / delete / retry / reload) MUST
go through one of two mechanisms. Pick one and stick with it.

### 1. Form-POST (full page navigation)

Use only for **non-row-level** flows where the user expects a fresh
page after submit: `New`, `Edit`, login/logout, "Reload configuration".

```html
<form method="POST" action="/sites/new" class="card p-6">
  {% include "components/_csrf.html" %}
  {# the form body — see "Wide form pages" #}
  {% include "views/sites/_form_fields.html" %}
</form>
```

- `components/_csrf.html` emits `<input type="hidden" name="_csrf" value="__CSRF__">`.
- The server CSRF check (`lib.rs:99`) requires the token in the form
  body or query string and rejects with 403 otherwise.

### 2. HTMX `hx-delete` / `hx-post` (row-level swap)

Use for **row-level** mutations where the user expects the affected row
to disappear or change without a page reload. Delete is the canonical
example; "Retry" / "Toggle enabled" / etc. should follow the same
pattern.

```html
<button hx-delete="/api/sites/foo"
  hx-vals='{"_csrf": "__CSRF__"}'
  hx-confirm="Delete site foo?"
  hx-swap="delete"
  hx-target="closest tr">
  Delete
</button>
```

- The `__CSRF__` placeholder in `hx-vals` is replaced at render time
  with the session's CSRF token (`render_with_assets_and_csrf`).
- `hx-swap="delete"` removes the target element from the DOM.
- `hx-target="closest tr"` for table rows; `hx-target="closest .p-4"`
  for mobile card rows (the row wrapper has class `p-4`).
- `hx-confirm` shows a native confirm() dialog before firing the
  request — do NOT add an `onsubmit` handler, this is the equivalent.

#### Use the shared macro

For consistency, prefer the macro in
`components/_hx_delete_button.html`:

```html
{% import "components/_hx_delete_button.html" as hx %}
…
{{ hx::btn(
     url="/api/sites/foo",
     confirm="Delete site foo?",
     variant="icon",          {# or "text" for mobile full-width #}
     target="closest tr",
) }}
```

- `variant="icon"` → p-1.5 trash-icon button (desktop table row).
- `variant="text"` → full-width red "Delete" button (mobile card row).
- `target` is required — pass `closest tr` for desktop, `closest .p-4`
  for mobile, or a specific id when the button lives outside a row
  wrapper.

The macro is the source of truth for delete-button styling. If you need
to tweak the trash icon, hover color, or CSRF payload format, edit the
macro and every consumer picks up the change.

## Endpoints

The HTMX delete routes all live under `/api/<resource>/<id>` and return
an empty 200 body so `hx-swap="delete"` can drop the row:

| Resource | Route                              | Handler                  |
| -------- | ---------------------------------- | ------------------------ |
| site     | `DELETE /api/sites/{name}`         | `sites::api_handle_delete` |
| domain   | `DELETE /api/domains/{domain}`     | `domains::api_handle_delete` |
| tun      | `DELETE /api/tun/{name}`           | `tun::api_handle_delete` |
| cert     | `DELETE /api/certs/{domain}`       | `certs::api_handle_delete` |
| dns      | `DELETE /api/dns/{name}`           | `dns::api_handle_delete` |

The legacy form-POST endpoints (`POST /sites/delete`, etc.) are kept as
fallbacks during the migration window and marked with a
`// NOTE: legacy form-POST …` comment. They will be removed once every
UI migrates (tracked by issue #48).

## CSRF

CSRF is enforced for every `POST | PUT | PATCH | DELETE` request,
including the body-carrying DELETE variant used by HTMX
(`lib.rs:99-117`). The token can ride in:

- a form-encoded body field (`_csrf=...`), or
- the URL query string (`?_csrf=...`).

Either works because `lib.rs` merges body and query before checking.
HTMX `hx-vals` sends the token in the body, which is why the
server's `read_body_or_idle` path must NOT drop the DELETE body
(`serve.rs:96-98`).

## Tables (desktop + mobile)

Every list page renders twice:

1. A `<table class="hidden md:table">` block — visible at md+ breakpoints.
2. A `<div class="block md:hidden divide-y ...">` block — visible below md.

The two blocks MUST stay in sync. Same data, same row identity. Use:

- Desktop row: `<tr id="<resource>-<id>">` (id lets `hx-target` address it).
- Mobile row: `<div class="p-4">` plus `hx-target="closest .p-4"` on the button.

Empty state: render an `{% else %}` branch after the `{% for %}` loop in
each block. The mobile empty state should include a CTA that matches the
desktop's "Add one" link.

## Server data → template

`crates/admin/src/routes/<resource>/pages.rs` builds the askama struct
that the template renders against. Keep template fields minimal — the
template should format dates, status badges, and counts itself rather
than asking the route handler to pre-format strings.

## Adding a new resource

1. Add a route module under `crates/admin/src/routes/<resource>/`
   (`mod.rs`, `pages.rs`, `mutate.rs`, `views.rs`).
2. Wire `GET` / `POST` / `DELETE` (form-POST) routes in
   `crates/admin/src/lib.rs`.
3. Add the HTMX `DELETE /api/<resource>/{id}` route in `lib.rs` (same
   place as the other API routes) and a matching `api_handle_delete`
   in `mutate.rs` that returns an empty 200 body.
4. Add `<resource>/_table.html` partial + a `pages/<resource>/list.html`
   page extending `layouts/base.html`.
5. Use `{% import "components/_hx_delete_button.html" as hx %}` and the
   `hx::btn` macro for delete buttons.
6. Add e2e tests in `tests/src/admin_ui_e2e.rs`:
   - `<resource>_hx_delete_with_body_csrf_works` — happy path.
   - `<resource>_hx_delete_no_csrf_forbidden` — missing CSRF → 403.
7. Keep the legacy form-POST endpoint as a fallback and add a
   `// NOTE: legacy form-POST …` comment on its handler.

## Interface text comes from the i18n catalog

Every operator-facing string — visible text, `title`, `placeholder`,
`aria-label`, `hx-confirm` — comes from the language catalog, not
from the template:

```html
<a href="/sites">{{ lang.t("nav.sites") }}</a>
<button hx-confirm="{{ lang.tf("sites.delete.confirm", [("name", site.name.as_str())]) }}">
  Delete
</button>
```

Adding a string takes three steps:

1. **add the key** to `crates/admin/i18n/en.json`,
2. **write the English text** for that key — it is what every other
   language is translated from,
3. **write the translation** — the same key in every catalog that is
   not empty.

A new template struct needs a `pub lang: Lang` field, and the route
handler that builds it needs a `lang: Lang` parameter that it passes
on.

Technical identifiers stay in the template — `DNS`, `ACME`, `HTTP-01`,
status codes, provider keys, file paths, host names. They are the
literals the residual-English gate whitelists, so a new one has to be
registered there too.

The catalog gate tests (`cargo test -p admin --lib i18n`) fail when a
key is referenced but missing, when a key is present but never
referenced, when the two catalogs disagree about the key set, and
when a template carries English prose that did not come from the
catalog.

See [the i18n guide](./i18n.md) for the key shape, the area list, the
fallback rules, the glossary, and the language switcher.
