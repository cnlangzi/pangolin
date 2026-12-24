# Providers and the origin guard

> Status: implemented (issue #122); the registry was generalised to
> thirteen providers in issue #378.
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
| `key`        | the registry key (`direct`, `cloudflare`, `fastly`, …) |
| `label`      | the display label shown in the admin UI |
| `description`| the explanation shown under the label |
| `headers`    | the first-level headers the provider sets (visitor IP, visitor IPv6, country, region) and the **shape** of the visitor-IP value |
| `ranges`     | the source of the provider's published source-IP ranges (a list of URLs + a parser kind), or `None` |

`spec(key) -> &'static ProviderSpec` is the only lookup. Nothing
else in the code base may hard-code a provider's header names or its
range URLs.

Keeping both halves — the headers *and* the range source — in one
registry is the point: a site's header source and its range source
can never disagree, and adding the next front CDN is one-place work
rather than an edit spread over the header resolver, the settings
page and a per-provider fetch loop.

### The two capabilities a provider buys

A registry entry gives an operator two **independent** capabilities:

| Capability | What it needs | Which providers have it |
| ---------- | ------------- | ----------------------- |
| **the real visitor IP** | the header the CDN sets | **every** provider — this half is mandatory |
| **the origin protection** | the CDN's published source-IP ranges | only the providers that publish a list |

The halves are independent on purpose. A provider that publishes no
range list still yields the real visitor IP — and that is what the
access log, the `P-Client-Ip` header, the bot verification and the
per-IP rate limits need. The origin protection is the half that
needs a range list, and a provider without one is usable with
**manual** ranges (`site_origin_allow`): the guard is then exactly as
good as the list the operator pasted.

### The registry entries

| Key                | Visitor-IP header | Shape | Country | Region | Published ranges |
| ------------------ | ----------------- | ----- | ------- | ------ | ---------------- |
| `direct`           | — (the TCP peer **is** the visitor) | — | — | — | none |
| `cloudflare`       | `CF-Connecting-IP` (+ `CF-Connecting-IPv6`) | Single + pseudo-IPv4 | `CF-IPCountry` | `CF-Region-Code` (fallback `CF-Region`) | `https://www.cloudflare.com/ips-v4`, `…/ips-v6` |
| `fastly`           | `Fastly-Client-IP` | Single | `Fastly-Geo-Country` | `Fastly-Geo-Region` | `https://api.fastly.com/public-ip-list` |
| `cloudfront`       | `X-Forwarded-For` | **ChainLast** | `CloudFront-Viewer-Country` | `CloudFront-Viewer-Country-Region` | `https://ip-ranges.amazonaws.com/ip-ranges.json` |
| `bunny`            | `X-Real-IP` | Single | `CDN-RequestCountryCode` | `CDN-RequestStateCode` | `https://api.bunny.net/system/edgeserverlist/plain`, `…/ipv6/plain` |
| `akamai`           | `True-Client-IP` | Single | — | — | `https://techdocs.akamai.com/property-manager/pdfs/akamai_ipv4_CIDRs.txt`, `…/akamai_ipv6_CIDRs.txt` |
| `azure_front_door` | `X-Azure-SocketIP` | Single | — | — | `https://azservicetags.azurewebsites.net/api/servicetag/AzureFrontDoor.Backend?cloudId=Public`, `…?cloudId=China` |
| `cdn77`            | `X-Real-IP` | Single | `X-Client-Geo-Country` | — | `https://prefixlists.tools.cdn77.com/public_lmax_prefixes.json` |
| `aliyun`           | `Ali-Cdn-Real-Ip` | Single | — | — | none (manual) |
| `aliyun_esa`       | `ali-real-client-ip` | Single | `ali-ip-country` | — | none (manual) |
| `tencent_cdn`      | `X-Forwarded-For` | **ChainLast** | — | — | none (manual) |
| `edgeone`          | `EO-Connecting-IP` | Single | — | — | none (manual) |
| `custom_lb`        | operator-configured | Single | operator-configured | operator-configured | none (manual) |

The wire values — the database, `/api/v1` and the i18n keys use the
same spelling — are `direct`, `cloudflare`, `fastly`, `cloudfront`,
`bunny`, `akamai`, `azure_front_door`, `cdn77`, `aliyun`,
`aliyun_esa`, `tencent_cdn`, `edgeone` and `custom_lb`.

Four of the entries need a **switch on the CDN's side** before the
header exists, and the provider's description in the admin UI says
which one:

* **Fastly** — the geo headers come from the service's `geo_headers`
  request setting, which injects `Fastly-Geo-Country`,
  `Fastly-Geo-City` and `Fastly-Geo-Region`;
* **CloudFront** — the geo headers come from an *AllViewer* origin
  request policy;
* **Akamai** — `True-Client-IP` needs "Send True Client IP Header"
  in the Origin Server behavior. Without it the header does not
  exist, the authoritative visitor IP is unknown and the access log
  falls back to the TCP peer;
* **Aliyun ESA** — `ali-real-client-ip` and `ali-ip-country` are
  added by ESA's *Managed Transform* feature. Without it the headers
  do not exist, and the visitor IP is unknown.

Four entries carry a caveat the operator has to know:

* **Fastly does not protect `Fastly-Client-IP` from modification at
  the edge.** Fastly's own documentation says so: a client that sets
  the header is believed. Unless the service overwrites it in VCL
  (`set req.http.Fastly-Client-IP = client.ip;`), a visitor can send
  any address they like — the access log, the `P-Client-Ip` header,
  the bot verification and the per-IP rate limits all follow it.
* **CDN77 anonymises the visitor IP.** The address CDN77 reports has
  its last octet zeroed (`192.1.1.1` → `192.1.1.0`); it is not a
  switch that can be turned off. It is the best value CDN77 gives,
  but the per-IP rate limits and the bot verification degrade to a
  /24 granularity.
* **Akamai's range list has a scope.** The published list applies to
  the Origin IP ACL feature and to the products that support it. On
  a product outside that scope the operator has to confirm the list
  or paste the ranges by hand.
* **A proxy hop between the CDN and the origin breaks the "last
  entry" rule.** `ChainLast` reads the rightmost entry of the chain,
  which is the visitor's address because CloudFront and the Tencent
  CDN *append* it. A proxy in front of the origin — CloudFront's
  **Origin Shield**, the Tencent **中间源** — appends *its* address to
  the end of the chain too, and the rightmost entry is then that
  hop's. The visitor's address is one entry further left, and every
  per-IP decision collapses onto the hop's address.

### Where the two descriptions come from

A provider has **two** descriptions, and they are deliberately not
copies of each other:

| Where | What it carries |
| ----- | --------------- |
| `ProviderSpec::description` (the registry) | the short summary the dashboard reads (`GET /api/v1/providers`) |
| `common.provider.<key>.description` (the i18n catalogue) | the operator-facing text, with the CDN-side switches and the caveats above |

The registry speaks for the gateway, the catalogue for the operator.
When a caveat is added, it goes into the catalogue — and into the
registry description too when it is short enough to fit the summary.

### The shape of the visitor-IP value

`ProviderHeaders::client_ip_shape` says how the header's value is to
be read:

| Shape | Meaning |
| ----- | ------- |
| `Single` | the value **is** one address — the whole string has to parse as one |
| `ChainLast` | the value is a comma-separated chain; the **rightmost** entry that parses as an address is the visitor's |

`ChainLast` is the shape of a CDN that **appends** the address it
saw on the connection to the chain the visitor sent. CloudFront puts
the visitor's address at the end of `X-Forwarded-For` and does not
add its own edge address, so the rightmost entry is the one the
visitor cannot forge: a visitor who sends `X-Forwarded-For:
198.51.100.1` is seen by CloudFront as `X-Forwarded-For:
198.51.100.1, 203.0.113.7`, and the visitor's own entry is ignored.

`Single` is the shape of a CDN that publishes one address in a
header of its own. A `Single` provider whose value happens to be a
chain parses **nothing**: the whole value has to be one address.

### Cloudflare's Pseudo IPv4

`cloudflare` keeps the Pseudo-IPv4 rule: when `CF-Connecting-IP`
holds a synthetic address in `240.0.0.0/4` and `CF-Connecting-IPv6`
carries a parseable IPv6, the IPv6 wins.

The rule is a **registry field** (`ProviderHeaders::pseudo_ipv4`),
not a Cloudflare branch inside the resolver: the next provider that
needs it declares it, and the resolver stays generic.

### The shape of a published range list

A provider's range list is fetched by the gateway and parsed by
`pangolin-core` — the crate that parses has no HTTP client, so the
fetching stays in `ngx`.

Two encodings are supported:

| Parser | Shape |
| ------ | ----- |
| `TextLines` | plain text, one address or CIDR per line |
| `Json` | a JSON document; a **path table** says where the prefixes are |

The JSON shapes differ only in three questions — *where is the
array*, *where in an element is the prefix* and *which elements
count* — so one declarative path table covers all of them:

| Field | Meaning |
| ----- | ------- |
| `array` | the name of the field that holds the elements; the empty string means "the document itself is the array" |
| `value_path` | the dot-separated path from an element to the prefix; the empty string means "the element is the prefix" |
| `filter_field` | a sibling field of the element that decides whether the element counts; the empty string means "every element counts" |
| `filter_value` | the value the `filter_field` has to have |

The path's end is either one string or an array of strings; both are
accepted.

| Provider | The paths |
| -------- | --------- |
| `fastly` | `addresses` and `ipv6_addresses` — the elements are the prefixes |
| `cloudfront` | `prefixes[].ip_prefix` and `ipv6_prefixes[].ipv6_prefix`, filtered on `service = CLOUDFRONT_ORIGIN_FACING` |
| `azure_front_door` | the document's own array, `serviceTag.properties.addressPrefixes` |
| `cdn77` | `prefixes[].prefix` |

Azure Front Door lists two endpoints — the public cloud and the
China cloud — and the guard needs the **union** of the two: a
21Vianet customer is behind the China ranges only.

Azure's ranges come from Microsoft's own service-tag endpoint
(`azservicetags.azurewebsites.net`, an App Service on Microsoft's
own domain — the certificate says so). It is the one **unauthenticated**
source that can be refreshed without credentials: Microsoft's other two
are the ARM Service Tag Discovery API (which needs a subscription) and
the weekly `download.microsoft.com` JSON file (whose URL carries a
per-publication version id, so it cannot be fetched on a timer).

### The default route is never a range

`0.0.0.0/0` and `::/0` are **default routes**: they match every
address. A range list that holds one is not a range list, it is
"allow everything".

That is not hypothetical: a provider's range endpoint that goes
offline answers with a notice and the two default routes. The parser
therefore **rejects** them, and the rejection fails the **whole**
parse — the stored ranges stay in force and the fetch is recorded as
an error. The same rule applies to the manual ranges an operator
pastes into the site form: the admin refuses them with a message
that names the value.

The check lives on the **origin-guard** path only. The rate
limiter's own IP rules are a different thing: a `0.0.0.0/0`
blacklist entry there means "block everything", and it stays legal.
`CidrSet` itself is therefore unchanged — the predicate is a
separate function next to it.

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
* **every provider of the registry**, whether a site uses it or not.
  The loop walks [`ProviderKey::all`], so a node that serves a
  single `direct` site still fetches every provider's list — the
  settings page shows the state of each one, and a provider that is
  not in use today may be tomorrow. The cost is one request per URL
  per interval (`provider.ip_refresh_interval_secs`, 3600 s by
  default); the lists are small, and the conditional requests make
  an unchanged list a `304`.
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
  * a body that holds a **default route** (`0.0.0.0/0`, `::/0`) fails
    the whole fetch for the same reason: the endpoint is offline and
    answers with a placeholder, and the placeholder would turn the
    guard into "allow the whole internet". See [The default route is
    never a range](#the-default-route-is-never-a-range).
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

Which fields each page carries is a contract and is listed below. How
the pages lay them out is not — the page skeleton, the widget forms and
the class recipes live in [docs/admin/ui-ux.md](../admin/ui-ux.md).

**Site form** (`/sites/new`, `/sites/edit`):

* the provider, generated from the registry, with "inherit the
  global default" as the first option;
* the three custom header names (empty ⇒ inherit the global names);
* the guard mode (inherit / off / on);
* the manual ranges (one CIDR per line);
* the effective provider, the number of ranges in its range set and
  the last successful fetch — read-only;
* the custom `403` page, next to the custom `429` page.

**Settings page** (`/settings`):

* the provider, as a choice between the registry's providers;
* the global custom header names;
* the global guard default;
* the providers' range sets: range count, last fetch time, status and
  last error;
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
* **Range sources that need credentials.** The Aliyun and Tencent
  range lists live behind signed APIs (`DescribeL2VipsByDomain`,
  `GetOriginProtection`, `GetCdnMiddleSourceList`), and a signed API
  needs a credential store. Those providers ship with manual ranges
  only.
* **A provider whose range endpoint the operator supplies.** It would
  need a new configuration field and a per-site fetch schedule.
* **Secret-header checks** (`X-Azure-FDID`, a Fastly VCL snippet, the
  Akamai "Allow Clients To Set True Client IP Header" switch). They
  are a different origin-protection mechanism.
* **Gcore.** Its range list is public, but its documentation names no
  *default* origin request header, so the visitor-IP header cannot be
  confirmed and the provider is not registered.
* **Per-domain granularity** — one provider and one guard per site,
  covering all of the site's domains.
* **Changing the semantics of `X-Forwarded-For` or of the four `P-*`
  gateway headers.**
