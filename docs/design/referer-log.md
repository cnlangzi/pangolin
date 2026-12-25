# Referer Log Side-Channel

JSONL persistence + dedicated SSE stream + per-(referrer, host) counters for
every **inbound external referral** — a top-level page load that arrived from a
site other than the one serving it.

The gateway already records every proxied request in an in-memory access log
(`/logs`) and recognised bots in a separate JSONL side-channel
(`/logs/bots`). There was no record of *where a visitor came from*, so an
operator could not answer the question an SEO audit asks: **which external
sites link to this site, and how much traffic do those links deliver?**

This feature adds a third side-channel, modelled directly on the bot log. The
general `AccessLogEntry` pipeline keeps doing what it does; the referer channel
is independent of it and of the bot channel.

For the corresponding config keys, see
[`configuration.md`](../configuration.md#log).

## Goals

| Goal | Notes |
| ---- | ----- |
| Give SEO teams a queryable record of "which external sites link here, and how much traffic did they deliver" | JSONL is the wire format; `jq` and DuckDB pick it up natively |
| Answer the question per **site**, not per hostname | A site may own several domains; a link between two of them is internal |
| Persist across process restarts | In-memory ring buffers do not — the JSONL file does |
| Stay cheap on the hot path | The header is read once, next to the other request-header reads; the classification is three pure function calls |
| Not regress the existing access log or bot log | The access log and the bot log carry the raw `Referer` header (issue #228); the bot channel is otherwise untouched |

## Non-goals

- **Changing what the origin receives.** This feature only observes. There is
  no referrer-policy rewriting, no per-page rule, no header injection.
- **Recording the referer on non-document requests.** Assets, `fetch`/XHR and
  API calls are not eligible (see [Eligibility](#eligibility)).
- **Labelling our own sites.** A referral from one site of ours to another is
  recorded as an ordinary external referral. The operator explicitly does not
  want it flagged.
- **Back-filling history.** There is no persisted access log to back-fill
  from; the JSONL starts when the feature starts.

## Glossary

| Term | Meaning |
| ---- | ------- |
| **Site** | A row in the `sites` table, identified by its `name`. A site owns one or more domains. |
| **Current site** | The site that owns the `Host` of the request being served. |
| **Owning site** | The site whose configured domain set contains a host, resolved with the router's own exact-plus-wildcard semantics (`pangolin_core::index::site_of_host`). |
| **Referer host** | The hostname extracted from the referer URL — lowercased, port stripped, userinfo removed. |
| **External referral** | A referer whose owning site differs from the current site (including a referer that belongs to no site of ours at all). |
| **Internal referral** | A referer whose owning site equals the current site. |
| **Document navigation** | A request that represents a top-level page load. |
| **Referer row** | One JSON object on one line of a `referer-YYYY-MM-DD.jsonl` file. |

## Flow

```
                     proxy.rs (ngx)
  request_filter
    ├─ capture Referer                              (one place, hot path)
    ├─ site lookup (published routing revision)  ──► site: Arc<Site>
    ├─ classify_referer(ctx, &site.name, &indexes.domain, sec_fetch_dest, accept)
    │        └─ core::referer::parse_referer
    │        └─ core::referer::is_document_request
    │        └─ core::referer::is_external_referer ──► core::index::site_of_host
    └─ ctx.referer_hit: Option<RefererHit>   (None ⇒ not an external referral)
                       │
  record_access_log(app, ctx, status, user_agent)
    ├─ app.push_referer_log(&entry, hit)     ──► referer channel
    │        ├─ referer_log_recent.push       (ring buffer)
    │        ├─ referer_stats.record          (per-pair counters)
    │        ├─ referer_writer.enqueue        ──► referer-YYYY-MM-DD.jsonl
    │        └─ referer_log_tx.send           ──► /api/logs/referers/stream
    └─ app.push_access_log(entry)             (general access log + bot channel)
```

## Why the classification lives in the proxy

The referer verdict needs the *current site* (the one serving the request)
and the *owning site of the referer host* — both live in the routing
revision. `App::push_access_log` is synchronous and is handed only the
values the proxy already resolved, so the classification is computed in
the proxy and travels on the context as a value.

Computing it in the side channel instead would mean a second lookup
against the index, and that lookup could resolve against a *newer*
revision than the one that served the request — the log would then
attribute a referral to a different site than the one that handled it.

The bot channel does not need this: bot detection needs only the UA and
the client IP, both already carried on the access-log entry.

So the proxy resolves the verdict while it already holds the routing
revision, and hands the finished result to the core side-channel. Two
consequences:

- The detection path never takes the index lock a second time.
- The **classification** does not travel through `AccessLogEntry` — only
  the raw header value does (issue #228). The access log and the bot log
  store the raw `Referer` header; the referer log stores the sanitised
  URL and its `referer_host`. Two forms of one header value, each for its
  own use: the raw one for forensics, the sanitised one for grouping.

The referer fan-out is also a **separate** `App::push_referer_log` call rather
than a branch inside `App::push_access_log`: the bot branch of
`push_access_log` returns early in three places, so a referer branch placed
after it would never fire.

## Eligibility

Two independent rules, both applied before a row is written.

### 1. The request must be a document navigation

`Sec-Fetch-Dest: document` is eligible. `Sec-Fetch-Dest` values other than
`document` (`script`, `style`, `image`, `empty`, `iframe`, …) are not.

When `Sec-Fetch-Dest` is **absent**, the request is eligible only if its
`Accept` header contains `text/html`. Older browsers, `curl` and some
crawlers omit `Sec-Fetch-Dest` entirely.

`Sec-Fetch-Dest` takes precedence whenever it is present — it distinguishes a
top-level navigation from a `fetch`/XHR issued against the very same path,
which `Accept` cannot.

**Why this matters.** A single page view pulls roughly twenty subresources,
each of which carries the same `Referer` header. Counting requests instead of
navigations would inflate the traffic figure about twentyfold.

Eligibility is decided from the **request**, not from the response's
`Content-Type`. The request-side signal is available uniformly on every path
that reaches the access log (including the `file://` and tunnel
short-circuits), and it needs no upstream round trip.

A consequence worth stating plainly: a top-level navigation to a non-HTML
resource (a PDF, say) **is** recorded. The rule is about the kind of
navigation, not about the content that came back.

### 2. The referrer must belong to a different site

```
external  ⇔  owning_site(referer_host) ≠ current_site
```

A referer that belongs to no site of ours is external. A referer that belongs
to the current site is internal and is not recorded.

The owning site is resolved with the router's own exact-plus-wildcard
semantics, through `pangolin_core::index::site_of_host` — the same function
`lookup_site` delegates to. One resolution rule for the request-time decision
*and* for the query-time grouping, so the two cannot drift. A hand-rolled
suffix comparison would classify `notexample.com` as internal for
`example.com`.

**Why the site and not the hostname.** The boundary the operator cares about
is the site. A link from `shop.example.com` to `www.example.com` is internal
to the site `web` and must not show up in that site's inbound analysis.
Conversely, a link from one of our sites to *another* of our sites is
recorded as an ordinary external referral — cross-site links are exactly the
kind of signal the analysis is meant to surface.

### The row carries no site

A referer row stores the **host** it landed on, never a site name and never an
"is this ours" flag. Site attribution is resolved at query time from the live
index, so re-pointing a domain at another site re-groups its history instead
of freezing the old grouping into the file.

## Wire format

One flat JSON object per line in `<log.referer.dir>/referer-YYYY-MM-DD.jsonl`,
rotation at UTC midnight, append mode.

```json
{"timestamp":"2026-11-12T09:14:07.412Z","host":"example.com","method":"GET","path":"/pricing","status":200,"duration_ms":37,"backend":"direct:127.0.0.1:8080","client_ip":"203.0.113.7","ua":"Mozilla/5.0 ...","referer":"https://news.example.org/article","referer_host":"news.example.org"}
```

| Key | Type | Notes |
| --- | ---- | ----- |
| `timestamp` | RFC-3339 UTC | When the response completed. |
| `host` | string | The `Host` we served — the site is resolved from this at query time. |
| `method` | string | HTTP method. |
| `path` | string | Request path (no query string). |
| `status` | number | HTTP status code. |
| `duration_ms` | number | Wall-clock duration in milliseconds. |
| `backend` | string | `direct:<authority>` / `tun:<name>` / `file://…`. |
| `client_ip` | string | The authoritative client IP (or `unknown`). |
| `ua` | string \| null | The raw `User-Agent`. **Always present as a key** — `null` when the client sent none. A stable key set is worth more to an analyst than a couple of saved bytes. |
| `referer` | string | The referring URL with the query string, fragment and userinfo removed. The scheme, the original host text and the path are kept verbatim. |
| `referer_host` | string | The lowercased referrer host, port stripped. The grouping key. |

The key set is fixed and flat, so `jq`, `awk`, DuckDB's `read_json_auto` and
ClickHouse local ingest it without a custom schema declaration.

### Why the query string is dropped

`Referer: https://User:pw@News.Example.ORG:8443/a/b?q=1#frag` stores

- `referer` = `https://News.Example.ORG:8443/a/b`
- `referer_host` = `news.example.org`

Query strings carry tracking parameters and sometimes tokens from the
referring site; the linking page's *path* is what the SEO analysis needs. The
userinfo must not be stored at all — it is a credential.

This sanitising applies to **this** log only. The access log and the bot log
keep the raw `Referer` header verbatim (issue #228) — they are the forensic
record, and the analyst there decides what to keep.

**The two `referer` values are different strings.** This log's `referer` has
its query string, fragment and userinfo removed; the access log's and the
bot log's `referer` is the header as it arrived. A join on the `referer`
key therefore matches nothing, and the access entry carries no
`referer_host` to join on either. Correlate on `timestamp` + `method` +
`path` + `host` — and remember that this log records only *external
document navigations*, so the correlation is over a small subset of the
access log's rows.

## In-memory state

| Piece | What it holds | Bound |
| ---- | ------------- | ----- |
| `referer_log_recent` | Ring buffer of recent rows for late-join replay | `log.referer.recent` (default 200; `0` disables) |
| `referer_log_tx` | Broadcast channel for live subscribers | `log.referer.capacity` (default 1000) |
| `referer_stats` | Per-`(referer_host, host)` hit counters + last-seen | 50 000 distinct pairs; further pairs are dropped and counted in the saturation counter |
| `referer_writer` | Background JSONL writer | 10 000 queued rows; the oldest is dropped on overflow |
| `referer_writer_state` | The supervisor's state for that writer | 5 restarts per rolling window |

The four sinks share **one** row: the fan-out builds the
`RefererLogEntry`, wraps it in an `Arc`, and hands that one allocation to
the ring buffer, the counters, the writer queue and the live channel
(issue #335). Before, the row's strings were copied into the ring
buffer and again into the writer queue — two deep copies per referral,
on the request path. The writer serialises the value inside the `Arc`,
so the JSONL row format is unchanged.

`referer_log_tx` is a `LogBroadcast`: the request path does not take the
channel's lock while no page is subscribed — see
[`access-log.md`](./access-log.md) for what that saves and what it
costs.

The pair cap matters here in a way it does not for bots: a referral stream is
attacker-shaped — anyone can send a `Referer` header naming a host of their
choosing. Past the cap the new pairs are not stored: they are counted in the
saturation counter, and the saturation is visible to the operator.

`referer_stats` is read through one query,
`RefererStats::top_n(n, in_scope)`: a single pass over the pair map that
materialises at most `n` rows and hands back a summary of the rows **in
scope**. The scope is the caller's — the admin layer decides which hosts
belong to the selected site and passes the predicate down — so `unique_pairs`
and `total_hits` count the scoped rows, while `dropped_unique_pairs` stays
process-wide: the records the cap dropped are not attributed to any host, so
the counter says "the table is saturated", not "this scope is missing rows".
The sort key is `hits` descending → `referer_host` ascending → `host`
ascending; the last two keys make the order total, so two rows with the same
hits never swap places between two renders.

The counters live behind one lock that `record()` takes for writing and
the top-N query takes for reading. The query holds that read lock for
one pass and materialises at most `n` rows, so it stays short however
saturated the table is — the admin polls it every 30 seconds, and a
query that cloned and sorted the whole table under the guard would
stall `record()` — the referral path — for the duration. The side
channel must never hold up the forwarding path (invariant #5 of
`AGENTS.md`).

The row table is two levels deep — `host` → `referer_host` → the row —
so `record()` finds a row with two **borrowed** lookups and a hit copies
neither string (issue #335). The flat composite key it replaces had to
clone both to be looked up at all. The scope predicate of the top-N
query is a property of the host, so an out-of-scope host is now skipped
as a whole bucket instead of row by row — the result set is the same.

The writer task runs under a supervisor (`pangolin_core::supervisor`), the
same one the bot log uses: a panic in the task restarts it instead of
silently stopping the day's file. The supervisor's handle is the one
`App::shutdown_referer_writer` awaits; the writer's own handle stays inside
the supervisor. The shutdown signal has exactly one consumer — the writer
itself — because `Notify::notify_one` stores a single permit and a second
consumer would race for it.

## How the writer writes

The mechanism is the shared `JsonlWriter<T>`
(`crates/pangolin-core/src/jsonl.rs`), which the bot log and the access
log (issue #385) write their rows through as well. This section
describes what is specific to the referer channel.

The writer buffers the rows and lets the clock decide how big a batch is
(issue #336):

- **Coalescing window.** A wake-up waits 20 ms before it drains the
  queue, so the rows that arrive inside the window are written
  together. The batch count is decided by the clock, not by the
  arrival rate: a burst of a thousand rows is one batch, and a steady
  trickle is one batch per window. The file lags by at most the window
  (20 ms).
- **Buffering.** The rows go through a 64 KiB `BufWriter`, so a batch
  costs one write syscall instead of one per row. Each row is
  serialised into a reused scratch buffer first: a row that fails to
  serialise must not leave half a line in the file, and "one line per
  request" is a published contract.
- **Flushing.** Every batch is flushed when it is written.
- **fdatasync.** The open file is fdatasync'd every 5 s by a
  `tokio::time::interval` branch of the writer's `select!`, and on
  rotation and on shutdown. A crash therefore loses at most **five
  seconds** of the day's rows. There is no companion task for it: the
  file handle has one owner, and the shutdown signal has exactly one
  consumer.

## The retention (issue #406)

The gateway deletes the referer log's per-day files itself:
`log_referer_retention_days` on the `system_config` row says how many
days are kept (30 by default, `0` = forever). The rule, the worker and
the two surfaces that carry the value are described in
[the access log's retention section](access-log.md#the-retention-issue-406)
— the three streams share one worker and one set of settings.

## Admin surface

| Page | What it shows |
| ---- | ------------- |
| `/logs/referers` | Live view: top-N `(referrer, host)` summary + the JSONL writer's status + the SSE tail. |
| `/logs/referers/history` | The day's JSONL, filtered and paginated. |
| `/logs/referers/stats` | The day's rollup: per referrer host — hits, distinct visitor IPs, landing paths, last seen. |
| `/api/logs/referers/summary` | The polled summary region: the three counters, the saturation banner + the top-N table, scoped to `?site=`. Admin-only. |
| `/api/logs/referers/stream` | SSE: the ring-buffer replay first, then live rows. Admin-only (401 otherwise). |

### The summary region refreshes itself

The three summary cards and the top-N table on `/logs/referers` are **not**
a load-time snapshot. The counters behind them move while the page is open —
`RefererStats::record` runs on every recorded referral — so on a busy
gateway the numbers the operator reads drift away from the truth within
minutes. The page therefore polls `GET /api/logs/referers/summary` every 30
seconds and swaps the region's `innerHTML`.

The region is everything the counters live in: the three cards, the
**saturation banner** and the top-N table. The banner belongs to it —
it reports the records the capped pair table dropped, and that counter
moves too — so the fragment carries it and the page and the fragment
keep showing the same thing.

Five rules make that safe:

- **The region is one partial.** The page and the endpoint render the same
  `views/referers/_summary.html`, so the polled fragment is byte-identical to
  what the page painted. The swap cannot change the markup under the
  operator's eyes, and the layout does not jump.
- **The container survives the swap.** The polling attributes live on the
  container (`hx-get` / `hx-trigger` / `hx-swap="innerHTML"`), not on the
  content it holds: `innerHTML` replaces the children and keeps the
  container, so the next poll still fires. `outerHTML` would replace the
  container with content that carries no polling attributes, and the region
  would freeze after the first refresh.
- **The response is not cacheable.** The fragment is served
  `Cache-Control: no-store` — a reused aggregate is a stale aggregate, and
  at a 30-second cadence a cache hit would be visibly wrong.
- **Only the fragment is swapped in.** The fragment marks its own response
  with `X-Pangolin-Fragment`, and the page's `htmx:beforeSwap` guard skips
  the swap when the marker is missing. Without the guard an expired session
  would be worse than a stale counter: the admin redirects an
  unauthenticated request to `/login`, the browser's XHR follows that
  redirect, and htmx would swap the **login page** into the counters
  region. htmx also executes the script tags it swaps in, so the login
  page's own `htmx.min.js` would be re-evaluated inside the live page.
- **A failed poll leaves the region alone.** A render that fails answers
  `500`, not an empty `200`: htmx swaps a 2xx body unconditionally, so an
  empty one would blank the region the operator is reading. htmx leaves the
  DOM alone on a 5xx, so the last good markup survives until the next poll.

The fragment is rendered in the operator's language, exactly like the page
it replaces.

**The poll carries the site scope.** htmx does not inherit the page's query
string, and the site selector is a sibling form rather than an ancestor of
the polled region, so the scope travels with the poll (`?site=`, percent-
encoded — a site name carrying a `&` would otherwise split the query
string). The page and the endpoint resolve the scope through the same
helper, so the two can never describe different slices — and a `?site=`
naming no site stays scoped (and therefore empty), never "all sites".

The **JSONL writer** panel on `/logs/referers` is what tells "no referral
traffic today" apart from "the writer died": the ring buffer, the SSE tail
and the counters all keep working when the writer task is dead, and the day's
file simply stops growing. The referer log is always on, so the writer always
exists — the panel reports its state rather than saying the status is
unavailable.

The panel is the shared `components/_writer_status.html` fragment, rendered
from the same catalog keys as the bot log's — the two pages cannot drift
apart. It is a load-time snapshot, and it reports the writer *task*, not the
disk: a writer whose writes keep failing is alive as far as the panel is
concerned. See [`bot-log.md`](./bot-log.md#what-the-panel-shows-and-what-it-does-not)
for the three limits of the panel.

The panel is the one part of the live page that does **not** refresh: the
summary region above it is polled every 30 seconds, the writer badge stays
at the value the page was loaded with. A writer that died after the load
therefore stays invisible until the page is reloaded — the badge is a
load-time snapshot, and the live numbers next to it are not.

All three pages carry a **site selector**. Selecting a site scopes the view to
that site's configured domains; rows belonging to different domains of the
same site are aggregated together rather than split per host.

When the in-memory pair table is saturated, `/logs/referers` shows a
**saturation banner** under the summary cards: how many records were dropped,
the cap they were dropped at, and where the per-day JSONL stream is
(`log.referer.dir/referer-YYYY-MM-DD.jsonl`) — the stream has its own drop
counter, reported by the writer panel. The dropped count is process-wide, so
the banner shows it whatever the site scope is; the counts it sits between are
scoped, and they do not include the dropped records. The banner quotes the cap
from the code constant, so a bump of `referer_stats::MAX_UNIQUE_PAIRS` shows up
on the page without a translation change.

The history page and the stats page apply the same filters (`referer_host`,
`host`, `path`, `status`, `method`, `client_ip`) to the same day's file, and
the links between them — plus the date sidebar's links — carry every current
filter over, site scope included. A page number past the last page is
clamped to the last page, so the "Page X of Y" header always sits above the
rows it describes.

## The referer log is always on

The `log.referer.enabled` configuration key has been retired (issue #227). The
referer side-channel is always enabled, because `false` was never "a slower
version of the same thing": turning the capture off does not degrade the
record, it removes the "where did this visitor come from" dimension
altogether — no header is read, no row is recorded, no JSONL is written, and
the three admin pages say the feature is disabled. A knob that can only be
changed by editing `ngx.yml` and restarting the gateway, and whose `false`
value deletes an analysis dimension rather than trimming it, does not earn its
place. The bot log — the sibling side-channel — has been always-on since
issue #117, and the two are shaped the same way.

A configuration file that still contains `log.referer.enabled` parses
successfully and logs a warning naming the retired key. The environment form,
`NGX_LOG__REFERER__ENABLED`, is ignored **without** a warning: the loader
layers the `NGX_*` environment on top of the file, and the retired key is no
longer a field, so there is nothing for the loader to complain about. The
other three keys in the block — `recent`, `capacity` and `dir` — are growth
and placement knobs, not switches, and they are unchanged.

## Failure modes

| Scenario | Behaviour |
| -------- | --------- |
| No `Referer` header | No row. |
| `Referer:` present but empty or whitespace-only | No row. |
| `Referer: about:blank`, `data:…`, `javascript:…` | No row — no host to attribute. |
| `Referer: /relative/path` (not absolute) | No row. |
| Referer host is the requested host itself | No row — internal referral. |
| Referer host is another domain of the **current** site | No row — internal referral. |
| Referer host matches the current site's **wildcard** domain (`*.example.com`) | No row — internal referral. |
| Referer host belongs to a **different** site of ours | Row recorded as an ordinary external referral. Not labelled as ours. |
| Referer host belongs to no site of ours | Row recorded — external referral. |
| Request host matches no configured site | No row. The request is answered 404 before a site exists. |
| Asset / `fetch` / XHR request (`Sec-Fetch-Dest` other than `document`) | No row. |
| `Sec-Fetch-Dest` absent and `Accept` does not contain `text/html` | No row. |
| The `Referer` header is longer than 4 KiB | Treated as "no referer". The HTTP header parser already bounds the total header size; this is a second, tighter guard against a client making the gateway copy a multi-kilobyte string on every request. |
| Writer queue full | The oldest queued row is dropped and a rate-limited warning is logged. The request path is never blocked on a slow disk. |
| The writer task panics | The supervisor restarts it after a 100 ms backoff — the same `Arc`, so the queue the writer had not drained yet is still there, and the day's file is appended to as before. (A batch that was already being written when the panic hit is lost: it had left the queue and had not reached the disk.) The panic and the restart counter are logged; the `/logs/referers` panel shows "Restarted N time(s)". |
| The writer task panics again after 5 restarts | The supervisor gives up: the JSONL side channel is dead until the gateway restarts. One `error!` line says so, and the `/logs/referers` panel shows "Stopped: automatic repair failed after 5 restart(s)" — the count is the repair attempts that failed, not every restart since the process started. The request path is untouched — a side-channel failure never reaches the forwarding decision. |
| The JSONL file cannot be created (bad `dir`) | The batch is dropped with a warning; the gateway keeps serving traffic. The directory is created lazily on first write. |
| The process crashes mid-write | At most 5 s of rows lost — the fdatasync interval. The rows that were written are complete lines: a row is serialised into a scratch buffer before it reaches the file, so a half-written line never reaches the disk. |
| A site's domains are later re-pointed to a different site | Historical rows are re-grouped under the current mapping when queried. The rows carry the host, not the site. |
| The configuration still carries the retired `log.referer.enabled: false` | The key is ignored: the capture runs, the rows are recorded, the JSONL is written. The loader logs a warning naming the key. |

## Test coverage

| Tier | Where | What it pins |
| ---- | ----- | ------------ |
| Unit (core) | `crates/pangolin-core/src/referer.rs` | Referer parsing (userinfo / port / case / non-absolute / `about:blank`), the document-navigation rule, the site-boundary rule |
| Unit (core) | `crates/pangolin-core/src/referer_log.rs` | The JSONL wire format and its exact key set, the ring buffer's eviction, the writer's append + daily rotation, a burst of rows becoming **one** batch (the coalescing window) and a batch costing no disk barrier while the shutdown fdatasyncs once (issue #336), the history reader's filters and pagination, the statistics rollup |
| Unit (core) | `crates/pangolin-core/src/referer_stats.rs` | Per-pair keying, hit aggregation, last-seen updates, the distinct-pair cap; the top-N query's sort order (`hits` desc → `referer_host` asc → `host` asc) and its tie-break, the scope predicate keeping a row out of the result *and* out of the summary, and the summary describing the scoped rows rather than the returned ones (issue #221) |
| Unit (core) | `crates/pangolin-core/src/config.rs` | The `log.referer` keys, their defaults, the `NGX_LOG__REFERER__DIR` override, that the shipped `ngx.yml` parses, and that the retired `log.referer.enabled` key still parses (issue #227) |
| Unit (core) | `crates/pangolin-core/src/app.rs` | The fan-out to all four referer sinks, the writer lifecycle, and that the retired `log.referer.enabled` key does not silence the side-channel (issue #227); the fan-out shares one allocation — the ring buffer, the writer queue and the live channel carry the same `Arc<RefererLogEntry>` (issue #335) |
| Unit (core) | `crates/pangolin-core/src/supervisor.rs` | The restart loop a panicked writer goes through: the panic surfaces as a `JoinError`, the supervisor restarts the task, the rolling budget is spent after five restarts, a stable run resets it, and a shutdown stops the restarts (issue #219) |
| Unit (admin) | `crates/admin/src/routes/logs.rs` | The three pages, the site selector, the site scoping, the date-sidebar links, the JSONL writer's status panel (issue #219); the saturation banner under the summary cards — with the dropped count and the cap — and no banner when nothing was dropped (issue #221); the polled summary fragment (issue #226): the counters it carries, the site scope it keeps, the markup it shares with the page; that the pages carry no "disabled" notice (issue #227) |
| End-to-end | `tests/src/referer_log_e2e.rs` | A real `pangolin-ngx`: an external document navigation writes a row; an internal referral, a subresource request and a request without a referer write none; a configuration that still carries the retired `log.referer.enabled: false` records the row anyway, and the gateway's log names the retired key (issue #227) |
| End-to-end | `tests/src/admin_ui_e2e.rs` | The polled summary endpoint answers a signed-in operator with the scoped fragment, and an anonymous one with the login redirect (issue #226) |
