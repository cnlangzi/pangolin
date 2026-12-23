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

A form with more than a handful of fields gets the **wide layout**:
the same `max-w-7xl` the list pages use, a 12-column grid inside it,
and the buttons in a sticky left column.

```html
<main class="px-4 py-6 md:px-6 lg:px-8 max-w-7xl mx-auto">
  <form method="POST" action="…" class="card p-6">
    {% include "components/_csrf.html" %}
    <div class="grid grid-cols-1 lg:grid-cols-12 gap-x-8 gap-y-0 items-start">
      <div class="lg:col-span-5 lg:row-span-4 lg:sticky lg:top-20 space-y-5">
        …the short fields and the buttons…
      </div>
      <div class="lg:col-span-7 space-y-6">…the long sections…</div>
    </div>

    <div class="grid grid-cols-1 lg:grid-cols-12 gap-x-8 gap-y-6 mt-6">
      <div class="lg:col-span-12">…a full-width section…</div>
    </div>
  </form>
</main>
```

- **`max-w-7xl`, not `max-w-2xl`.** A narrow column turns a short
  field into a 1200-pixel input box and leaves the rest of the screen
  empty.
- **`items-start` on the grid** — a grid item that stretched to the
  height of its row could not stick.
- **The left column spans every row of its grid** (`lg:row-span-4`). A
  grid item's `position: sticky` only reaches inside the area it
  occupies: a left column that stopped at the first row would take the
  buttons out of the viewport as soon as the operator scrolled down.
  The rows below the right column are empty, so the grid carries no
  row gap of its own (`gap-y-0`) — the gap would be dead space.
- **The buttons live in the left column.** A form is longer than the
  viewport, and a button at the bottom of it is a scroll away from
  the field the operator is editing.
- **The full-width sections live in a grid of their own.** A sticky
  grid item is constrained by its grid **container**, not by its own
  area: a full-width section inside the same grid would slide *under*
  the sticky column, covering the first rows of a table and swallowing
  their clicks. A second grid keeps the sticky column inside its own
  section.
- **The grid goes in the shared fragment**, not in the page templates.
  A form that both a "new" and an "edit" page include has one
  fragment; a layout written in the pages would have to be copied
  into each of them.

The precedent is `pages/settings/edit.html` (the wide layout and the
sticky column); the site form (`views/sites/_form_fields.html`) adds
the second grid, because it has full-width sections below the two
columns.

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
