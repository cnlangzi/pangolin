# Providers and the origin guard

> Status: implemented (issue #122).
> Code: `crates/pangolin-core/src/provider.rs` (the registry),
> `crates/pangolin-core/src/cidr.rs` (the range set),
> `crates/ngx/src/provider_ip.rs` (the background fetch),
> `crates/ngx/src/proxy.rs` (the request path).

## The problem

Pangolin sits in front of customer origin servers. A deployment may
put a CDN or a load balancer in front of *pangolin itself*:

```
visitor ──▶ Cloudflare ──▶ pangolin ──▶ customer origin
```

In that topology the origin's real address is reachable directly, so
anybody who learns it can bypass the front CDN entirely: no WAF
rules, no rate limiting, no bot verification, no CDN logs.

The origin guard closes that hole: the reverse proxy refuses any
connection that did **not** come through the front CDN.

The check is against the **TCP peer** — the address the connection
actually came from — and never against the resolved visitor IP. In
`cloudflare` / `custom_lb` mode the visitor IP comes from a header
(`CF-Connecting-IP`, …) that a bypassing client can forge at will;
comparing it would not stop a bypass.

## The provider registry

A **provider** is a front-end CDN or load balancer that forwards the
visitor's request to pangolin.

The registry (`pangolin_core::provider`) is the single place that
knows about providers. For each one it holds:

| Field        | What it is |
| ------------ | ---------- |
| `key`        | the registry key (`direct`, `cloudflare`, `custom_lb`) |
| `label`      | the display label shown in the admin UI |
| `description`| the explanation shown under the label |
| `headers`    | the first-level headers the provider sets (visitor IP, visitor IPv6, country, region) |
| `ranges`     | the source of the provider's published source-IP ranges (a list of URLs + a parser kind), or `None` |

`spec(key) -> &'static ProviderSpec` is the only lookup. Nothing
else in the code base may hard-code a provider's header names or its
range URLs.

Keeping both halves — the headers *and* the range source — in one
registry is the point: a site's header source and its range source
can never disagree, and adding the next front CDN is one-place work
rather than an edit spread over the header resolver, the settings
page and a per-provider fetch loop.

The three registry entries today:

| Key         | Headers                                                        | Published ranges |
| ----------- | -------------------------------------------------------------- | ---------------- |
| `direct`    | none — the TCP peer is the visitor                               | none |
| `cloudflare`| `CF-Connecting-IP`, `CF-Connecting-IPv6`, `CF-IPCountry`, `CF-Region-Code` (fallback `CF-Region`) | `https://www.cloudflare.com/ips-v4`, `…/ips-v6` |
| `custom_lb` | none — the operator supplies the names                           | none |

`cloudflare` keeps the Pseudo-IPv4 rule: when `CF-Connecting-IP`
holds a synthetic address in `240.0.0.0/4` and `CF-Connecting-IPv6`
carries a parseable IPv6, the IPv6 wins.

## Inheritance

Every setting exists twice: once globally, once per site. The site's
own value wins; an unset site value inherits the global one.

| Setting                     | Global (`system_config`) | Per site (`site_providers`) |
| ---------------------------- | ------------------------ | --------------------------- |
| Provider                     | `provider`                | `provider` — `NULL` ⇒ inherit |
| Custom visitor-IP header     | `client_ip_header`        | `client_ip_header` — `NULL` ⇒ inherit |
| Custom country header        | `client_country_header`   | `country_header` — `NULL` ⇒ inherit |
| Custom region header         | `client_region_header`    | `region_header` — `NULL` ⇒ inherit |
| Origin guard                  | `origin_guard_enabled`    | `origin_guard_enabled` — `NULL` ⇒ inherit, `0` ⇒ off, `1` ⇒ on |
| Manual allow ranges          | —                         | `site_origin_allow` rows |

The guard switch is a **tri-state** on the site side: inherit the
global default, explicitly off, explicitly on.

`GlobalProviderConfig::resolve(&SiteProviderOverride)` performs the
inheritance; `Indexes::build_with_providers` applies it to every
site while the routing table and the rate limits are built, so a
reload swaps all three together.

## The origin guard

When the guard is on for a site, a request whose **peer** is not
inside the site's effective allowlist is answered `403` and is never
forwarded to the backend.

The **effective allowlist** is the union of:

* the provider's published ranges (fetched in the background, held in
  memory), and
* the site's manual ranges (`site_origin_allow`).

The comparison happens against `session.client_addr()`, normalized
with `pangolin_core::client_ip::normalize_addr` (an IPv4-mapped IPv6
address is unwrapped to its IPv4 form).

The allowlist is a `CidrSet` (`crates/pangolin-core/src/cidr.rs`), and
its ranges are matched through a **prefix tree** (issue #253): the
lookup walks the address bit by bit, so the cost of the comparison
does not depend on how many ranges the provider publishes. The guard
runs on the request path, and a provider's list is hundreds of
entries — scanning it per request was work the tree does not do.

### The published range table

`App::provider_ranges` is an `arc_swap::ArcSwap` over the whole
provider → range set table (issue #331). Two consequences on the
request path:

* the guard reads the table **once**, through a short-lived `load()`
  guard, and both questions it asks — "is the allowlist empty?" and
  "is the peer inside it?" — are answered from that one read;
* a provider without published ranges (`direct`, `custom_lb`, or a
  `cloudflare` deployment whose list was never fetched) is answered
  with **one process-wide empty set**,
  `pangolin_core::provider::EMPTY_RANGES`, through
  `provider::ranges_for(map, provider)`. The guard used to allocate
  a fresh empty `CidrSet` per request for that case, which is the
  common case on a `direct` deployment.

The fetch service publishes the **whole table** in one step: it used
to insert each provider's set in place, so a reader could see one
provider refreshed and another still on its previous set. A reader
now sees either every provider's previous set or every provider's new
one.

### The rejection counter

A rejected request never reaches the access log, so the counter is
the only place the operator sees a bypass attempt. It counts one
rejection per provider and doubles as the log rate-limit: the first
rejection of a provider is logged, then every thousandth.

The counters are **atomics**, one slot per provider (issue #338): they
used to be a `Mutex<HashMap>`, and a lock on the request path for a
counter that only ever grows. The snapshot still lists only the
providers that saw a rejection — a zero is not an attempt.

### Failure modes

| Situation | Behaviour |
| --------- | --------- |
| The effective allowlist is empty (the provider publishes none and the site has no manual ranges) | The guard does **not** reject — it fails open. An empty list would otherwise reject every request, including the first one after a fresh install. A warning is logged — **one per routing revision**, not one per request — and the site form says so. |
| The peer address is unknown | The guard does not reject. |
| The provider's list is stale | The stale list stays in force. The guard never fails open on staleness — a false `403` window (the provider adds a range) is worse than a stale list. The admin UI marks the list as stale. |
| The admin UI turns the guard on for a provider that publishes no ranges and a site with no manual ranges | The submission is rejected with a message. The same rule applies to the global switch: the global guard can only be switched on for a provider that publishes ranges — a site that protects itself with manual ranges turns the guard on at the site level instead. |

### Exemptions

Two paths are exempt from the guard:

* the **ACME HTTP-01 challenge** — it is answered before the site
  lookup, so it never reaches the guard;
* the **tunnel control channel** (`config.tunnel.ws_path`, default
  `/tunnel`) — the WebSocket **upgrade** on that path is answered
  before the guard runs.

A WebSocket upgrade to a tun-backed site on an *ordinary* path is
ordinary site traffic: it **is** subject to the guard.

The tunnel-path exemption is tied to the **upgrade**, not to the
path: the control channel is a WebSocket endpoint (the `ws_path`
branch answers it and returns), so a plain `GET /tunnel` on a
guarded site is ordinary site traffic and stays guarded. Exempting
the whole path would leave a bypass — a client reaching the origin
through the tunnel path with no peer check.

The admin UI is served on its own listener (`config.admin.addr`), so
the guard never locks the operator out.

## The request path

```
1. peer / host / user-agent
2. ACME HTTP-01 short-circuit            (before the site lookup)
3. site lookup — one routing revision yields {site, limit config, site provider config}
4. effective provider  →  snapshot its headers  →  resolve visitor IP + bot verdict
                        →  write the P-* headers
5. streaming detection
6. WS / tunnel branch                      (reuses the site from step 3)
7. origin guard                            → 403
8. rate limiter                            → 403 / 429
9. forward
```

The site lookup moved ahead of the visitor-IP resolution because the
visitor IP has to be resolved with the **site's own provider**. The
number of site lookups and of revision reads per request does not
increase: the site, its rate-limit configuration and its provider
configuration come from one published routing revision, and the
tunnel branch reuses the site that was looked up.

Two consequences of step 3 moving earlier, both benign:

* the ACME challenge response no longer carries the `P-*` headers
  and no longer resolves a visitor IP. ACME responses are answered
  inside `request_filter` and are not written to the access log (the
  access log is written by `response_filter` and by the two
  short-circuit paths in `crates/ngx/src/proxy.rs`), so no log field
  changes;
* the tunnel HTTP path keeps its visitor IP, because it now runs
  after the visitor IP has been resolved.

## The provider and HTTP/3

The gateway's HTTP/3 endpoint serves **only** the sites whose
effective provider is `direct` (issue #377).

A site behind a front CDN or a load balancer never sees HTTP/3: the
front end terminates the client's connection itself and talks h1/h2
to the origin. Offering h3 to such a site would be a **false offer**
— the client would try, fail and fall back, on every connection.

So the QUIC handshake resolves the SNI to the site's effective
provider — the same inheritance chain as everywhere else, read with
`App::provider_for_host` — and refuses the handshake unless the
provider is `direct`. The refusal names the provider in the log, so
an operator can see why a client cannot use h3.

The same rule governs the `Alt-Svc` header: it is advertised only for
a site the client talks to directly. See
[http3.md](http3.md).

## The background fetch

`crates/ngx/src/provider_ip.rs` implements `ngx::runtime::Service`
and is registered in `crates/ngx/src/main.rs` next to
`acme::AcmeService` and `tunnel::TunnelService`. `reqwest` is a
dependency of the `ngx` crate, not of `pangolin-core` — the gateway
process is the only one that fetches.

The loop:

* **on start**: load the persisted ranges into memory, then fetch
  immediately (no startup delay). The guard has to work before the
  first fetch completes.
* **every interval**: for each URL of every provider's range source,
  issue a `GET` carrying `If-None-Match` / `If-Modified-Since` when a
  validator is stored.
  * `304 Not Modified` — the stored ranges stay, the timestamp moves.
  * `200` — the row's ranges, validators and timestamp are replaced.
    An **empty** body counts as a failure: a truncated response must
    not empty the allowlist, because that would silently switch the
    guard off.
  * a transport or status error — the stored ranges stay, the status
    becomes `error` and the error text is recorded.
  * a malformed line fails the **whole** fetch: a truncated or
    substituted body must not silently shrink the allowlist.
* **backoff**: 60 s → 1800 s, doubled per consecutive failure, reset
  after a success. The first failure is logged at `error`, the
  following ones at `warn`.

The interval is configurable — `provider.ip_refresh_interval_secs`
in `ngx.yml`, default 3600 s.

The ranges are keyed by `(provider, url)`, so each URL keeps its own
`ETag` / `Last-Modified` and one URL changing does not re-download
the others.

## Observability

Guard rejections are answered inside `request_filter` and therefore
never reach the access log. They are counted **per provider** and
logged at a bounded rate: the first rejection, then every 1000th
(`provider::GUARD_LOG_EVERY`). The counters are shown on the
settings page.

### The cadences of the request path's warnings

A warning on the request path costs a `write(2)` and a global lock on
**every** request it is written for, so the gateway uses several
cadences, and which one a warning gets depends on what it describes:

| Cadence | Used for | Why |
| ------- | -------- | --- |
| the first, then every Nth | the rate limiter's rejection log, the origin guard's rejection log | The condition is still happening. The count grows with the traffic, so the operator keeps seeing a problem that has not been fixed. |
| the first at `error`, the following at `warn` | a failed provider-range refresh | The first failure is the one the operator has to act on; the ones after it are the same condition, repeated. |
| once per routing revision | the empty-allowlist warning, and the refusals (a `file://` backend behind a tunnel, a WebSocket upgrade to a `file://` backend, a backend that refuses the connection) | The condition is a **static configuration error**: one line describes it, and the line re-arms when the operator changes the configuration. "The first, then every 1000th" would still write a line every ten seconds on a 100 rps site — 8.6k lines a day for a condition one line already said. |
| debug level | the per-request trace of a tun request | The tun log and the access log carry it, so the line costs nothing at the default level. |

Throttling a warning is only allowed when the information has a
**side-channel equivalent** — the access log, the tun log or the
admin UI. A warning without one keeps its level; only its repetition
is throttled. The streaming refusal on a `file://` backend is the
example: it writes neither an access-log row nor a tun-log row, so
the log line is its only trace (see
[`sse-reconnect.md`](sse-reconnect.md)).

The registry of the warnings already written lives on `App` and is
cleared when `App::reload_indexes` publishes a new revision — so a
warning re-arms exactly when the configuration it describes changed.
A reload that fails keeps the old revision in force, and the old
warnings with it.

## The 403 page

Every `403` the gateway itself produces — the origin guard and the
IP-blacklist rule — carries the site's own page. A `403` produced by
the upstream backend is passed through unchanged.

The model mirrors the custom `429` page:

* a built-in default page (`pangolin_core::ratelimit::default_403_page`),
  a self-contained HTML document with no external references;
* a per-site raw-HTML override (`site_rate_limits.custom_403_body`),
  served **verbatim**;
* a blank or whitespace-only override falls back to the default page;
* the maximum size is 64 KiB — the same limit the custom `429` page
  has.

The page is **pre-built** with the site's configuration and served as
bytes (issue #338): a rejected request used to copy the page twice —
once out of the policy's `String`, once into the response. See
[`rate-limit.md` → The 429 page](rate-limit.md#the-429-page).

The wording of the default page is deliberately generic: it must not
tell the client that the site sits behind a CDN or that its address
was rejected, because that leaks the deployment's topology to a
scanner.

## The admin UI

**Site form** (`/sites/new`, `/sites/edit`):

* a provider dropdown generated from the registry, with "inherit the
  global default" as the first option;
* the three custom header name inputs (empty ⇒ inherit the global
  names);
* the guard tri-state (inherit / off / on);
* a textarea for the manual ranges (one CIDR per line);
* a read-only line showing the effective provider, the number of
  ranges in its range set and the last successful fetch;
* a "custom 403 page" textarea next to the existing custom `429`
  textarea.

**Settings page** (`/settings`):

* the provider radio group, generated from the registry;
* the global custom header name inputs;
* a checkbox for the global guard default;
* a table of the providers' range sets: range count, last fetch time,
  status and last error;
* the guard rejection counter;
* the two version counters of the global configuration, so an operator
  can see whether the dashboard's next sync will overwrite a local
  change (issue #273 — see [the API
  specification](../apis/dash.md)).

## Not in scope

* **Cloudflare Authenticated Origin Pulls, mTLS, a shared secret
  header or a secret path.** The IP allowlist cannot stop a
  *different* Cloudflare tenant from pointing their zone at the
  origin; those mechanisms are the real fix.
* **Providers other than the three that exist today.** The registry
  shape makes them trivial to add, but no Fastly / CloudFront /
  Akamai spec, parser or fetch rule ships here.
* **Per-domain granularity** — one provider and one guard per site,
  covering all of the site's domains.
* **Changing the semantics of `X-Forwarded-For` or of the four `P-*`
  gateway headers.**
