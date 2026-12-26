# The admin API (`/api/*`)

> **Conventions**
>
> 1. These endpoints are available only on the **admin listener** (`admin.addr`), not on the dashboard channel or the public proxy listener.
> 2. Requests that change state require the session's `_csrf` token: in the **request body** for `POST`, `PUT`, and `PATCH`, and in the **query string** for `DELETE`.
> 3. The authentication and the login flow are the admin UI's own and are **out of scope** for this document.

The local admin UI uses these internal `/api/*` endpoints. They change
with the UI and are **not** a published contract. The dashboard uses the
[management API](dash.md).

The tables list each endpoint's method, path, response type, and purpose.
Response fields are defined by the rendering template or handler and can
change with the UI.

## HTMX fragments

The admin UI swaps these into the page in place; they are HTML
fragments, not JSON.

| Method | Path | Response | Purpose |
| --- | --- | --- | --- |
| `GET` | `/api/site/{name}/domains` | `text/html` fragment | the domain table of one site, for the site's sub-page |
| `GET` | `/api/site/{name}/domains/new` | `text/html` fragment | the new-domain form, with the site preselected |
| `GET` | `/api/traffic/kpis` | `text/html` fragment | the KPI strip of the traffic panel |
| `GET` | `/api/traffic/tables` | `text/html` fragment | the per-site traffic tables |
| `GET` | `/api/ratelimit/kpis` | `text/html` fragment | the KPI strip of the rate-limit panel |
| `GET` | `/api/ratelimit/sites` | `text/html` fragment | the per-site rate-limit table and the top over-limit clients |
| `GET` | `/api/ratelimit/rules` | `text/html` fragment | the IP-rule table; it carries the substituted `_csrf` the delete buttons need |
| `GET` | `/api/ratelimit/blocked` | `text/html` fragment | the live list of blocked clients |
| `GET` | `/api/cache/card` | `text/html` fragment | the edge cache card that the admin UI polls |
| `GET` | `/api/cache/entries` | `text/html` fragment | the edge cache's catalog table — the `/cache` page's rows, its totals and its pagination (issue #418). It carries the `_csrf` the delete buttons need |
| `GET` | `/api/logs/bots/summary` | `text/html` fragment | the summary that the bot logs page polls |
| `GET` | `/api/logs/referers/summary` | `text/html` fragment | the summary that the referral logs page polls |
| `GET` | `/api/tun/sessions` | `text/html` fragment | the live tunnel sessions of every node, grouped by node; the `/tun` page polls it |
| `GET` | `/api/settings/dashboard/status` | `text/html` fragment | the connection state of the outbound dashboard channel; the `/settings` page polls it (issue #368) |

## Mutations

All these endpoints require the session's `_csrf` token. `DELETE`
requests return `200` with an **empty** `text/html` body. `POST`
responses depend on the endpoint, as listed below.

| Method | Path | Response | Purpose |
| --- | --- | --- | --- |
| `DELETE` | `/api/domains/{domain}` | `200`, `text/html`, empty body | delete the domain and its certificate row |
| `DELETE` | `/api/sites/{name}` | `200`, `text/html`, empty body | delete the site |
| `DELETE` | `/api/certs/{domain}` | `200`, `text/html`, empty body | delete the certificate of a domain and relink the rest |
| `DELETE` | `/api/tun/{name}` | `200`, `text/html`, empty body | delete the tunnel node |
| `DELETE` | `/api/dns/{name}` | `200`, `text/html`, empty body | delete the DNS provider and clear the domains that referenced it |
| `DELETE` | `/api/ratelimit/rules` | `200`, `text/html`, empty body | delete one IP rule; `scope`, `kind` and `cidr` are in the query string |
| `POST` | `/api/domains/{domain}/edit` | `302` to `/domains` | update a domain — the edit form posts here |
| `POST` | `/api/tun/{name}/sessions/{id}/activate` | `200`, `text/html` fragment | make the session the tunnel node's **Active** session; the answer is the refreshed sessions fragment |
| `POST` | `/api/tun/{name}/sessions/{id}/disconnect` | `200`, `text/html` fragment | close the session; the answer is the refreshed sessions fragment |
| `POST` | `/cache/purge` | `200`, `text/html` fragment | delete the cached objects the scope names; the answer is the refreshed catalog table (issue #418). The scope and its target ride in the query string — `scope=entry` and `digest`, `scope=path` and `host` + `path`, or `scope=site` and `site` — and the `_csrf` token in the body |

## The edge cache's catalog

`GET /api/cache/entries` answers the **table** of the `/cache` page:
the cached objects, their totals and their pagination. The query
string carries the filters:

| Parameter | Meaning |
| --- | --- |
| `host` | keep the objects whose host contains this text — the case is ignored |
| `path` | keep the objects whose path contains this text — the case is ignored |
| `tier` | `memory`, `disk`, or empty for both |
| `sort` | `size` or `last_used` (both descending) |
| `page` | the page to answer — the first one is page 0 |

The answer is a snapshot of the cache's contents, so it carries
`Cache-Control: no-store`, and the `_csrf` the delete buttons need.

The endpoint has two callers: the `/cache` page's **clear the cache**
button fetches the table again through it once the cache is emptied,
and the deletion's own answer is the refreshed table.

`POST /cache/purge` deletes the objects the scope names and answers
with the **refreshed** table, so the row that was deleted disappears
without a full page reload. The scope and its target ride in the
query string; the `_csrf` token rides in the body. The three scopes
are:

| Scope | The query string carries | What it removes |
| --- | --- | --- |
| `entry` | `digest` | that one cached object |
| `path` | `host`, `path` | the path's primary slot **and** every one of its variants |
| `site` | `site` | every cached object whose host belongs to one of the site's domains |

The endpoints need a session, and the POST needs the session's
`_csrf` token — like every other write the admin UI makes. The
behaviour is described in [the cache design](../design/cache.md).

## JSON

| Method | Path | Response | Purpose |
| --- | --- | --- | --- |
| `GET` | `/api/certs/summary` | `application/json` | the certificate counters in the admin UI |
| `POST` | `/api/reload` | `application/json` | reload the in-memory indexes from the database — see [Reload API](../admin/reload-api.md) for the use and the caveats |
| `GET` | `/api/system/config` | `application/json` | the system configuration singleton — the provider, the gateway headers, the origin guard and the four log-retention values (issue #406) |
| `POST` | `/api/system/config` | `302` to `/` | update the system configuration singleton; the body is form-encoded. The four log-retention fields (`log_access_retention_days`, `log_bot_retention_days`, `log_referer_retention_days`, `log_cleanup_interval_secs`) are a **merge** here: a field the body does not carry keeps its stored value |
| `GET` | `/api/badbots/config` | `application/json` | the bot-detection settings |

## Server-Sent Events

The four log page feeds use chunked `text/event-stream` responses.
Each replays the ring buffer, then streams new entries.

| Method | Path | Response | Purpose |
| --- | --- | --- | --- |
| `GET` | `/api/logs/stream` | `text/event-stream` | the access log |
| `GET` | `/api/logs/bots/stream` | `text/event-stream` | bot logs |
| `GET` | `/api/logs/referers/stream` | `text/event-stream` | referral logs |
| `GET` | `/api/logs/tun/stream` | `text/event-stream` | tunnel logs (issue #293) |

## The tunnel sessions

A tunnel **node** (`tun.name`) can hold several live **sessions** at
once; exactly one of them is the **Active** session and carries the
traffic, the others are Standby. The two `POST` endpoints above act
on one session of one node.

The gateway validates the node and session in the request and checks that
the session is usable. If the session has already ended, the gateway
returns `400` with a short message and leaves the Active session unchanged.

Disconnecting the Active session goes through the same failover a
natural disconnect does: a Standby takes the traffic over. The tunnel
client reconnects on its own and comes back as a Standby.

See [the tunnel design](../design/tunnel.md) for the registry and the
failover rules.

## What is not here

- The admin UI's **HTML pages** (`/dashboard`, `/sites`, `/settings`, …)
  and the **static assets** (`/assets/*`).
- The **login flow** and the session cookie.
- The **health checks** (`/health`, `/ping`, `/healthz`).
- The **management API** (`/api/v1/`) used by the dashboard,
  documented in [dash.md](dash.md).
