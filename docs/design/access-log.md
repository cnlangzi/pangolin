# Access Log: SSE Real-Time Push + Per-Day JSONL

Live, in-process, admin-only access log viewer for `pangolin-ngx`, plus the
per-day JSONL file every proxied request leaves behind. The viewer replaces
the "grep the proxy log" workflow for ad-hoc operational triage with a tab in
the admin UI that streams every proxied request as it completes; the file
answers the question the live view cannot — "who was hitting the gateway
yesterday?".

For the corresponding config keys, see
[`configuration.md`](../configuration.md#access-log).

## Goals

| Goal | Notes |
| ---- | ----- |
| Operator can see "what's hitting the proxy right now" without leaving the browser | Drives the design toward a dashboard tab rather than a CLI |
| The record survives a restart | Since issue #385 every proxied request also leaves one line in `access-YYYY-MM-DD.jsonl`. The in-memory views stay volatile — the file is the record. |
| Survives an admin opening the page a few minutes after the events | Bounded ring buffer replay on connect |
| Auth is mandatory | Anonymous browsers must not be able to subscribe (or to enumerate traffic). Same admin-cookie check as the rest of the dashboard. |
| Bounded memory | Two configurable caps — ring buffer (per-entry cost) and broadcast channel (per-subscriber cost) |

## Non-goals

- **Shipping the rows somewhere else.** The daily files are the storage, and
  the gateway keeps a bounded window of them — see
  [the retention](#the-retention-issue-406). Shipping the rows to
  Loki / OpenSearch is a follow-up.
- **Request/response bodies.** The entry is a request *line* + a few
  counters. Bodies are deliberately not captured (privacy + size).

## Architecture

```
   ┌─────────────────┐
   │ proxy.rs        │
   │ response_filter │   ← 1. called by pingora after every
   │   ↓ push(…)     │        successful (and failed) request
   └────────┬────────┘
            │
            ▼
   ┌─────────────────┐
   │ App             │   ← 2. the entry is built once, wrapped in an Arc:
   │ push_access_log │        (1) the ring buffer, (2) the broadcast and
   │   ↓             │        (3) the writer queue share it
   └────────┬────────┘        (ring: VecDeque, capped by access_log_recent;
            │                 channel: LogBroadcast over tokio::sync::broadcast,
            ▼                   capped by access_log_capacity)
   ┌─────────────────┐
   │ broadcaster     │   ← 3. one slot per SSE subscriber
   │ .subscribe()    │
   └────────┬────────┘
            │
            ▼
   ┌─────────────────┐
   │ /api/logs/      │   ← 4. (1) drain ring buffer (replay)
   │ stream (SSE)    │        (2) tail broadcaster (live)
   └────────┬────────┘
            │
            ▼
   ┌─────────────────┐
   │ /logs (admin)   │   ← 5. EventSource consumer in the browser
   │ <table>         │        renders one row per `data:` frame
   └─────────────────┘

   … and, in parallel, the same entry goes to the JSONL writer:

   ┌─────────────────┐
   │ App             │
   │ push_access_log │   ← 6. one mutex push + one Notify poke
   │   ↓ enqueue(…)  │        (never awaits, never touches the disk)
   └────────┬────────┘
            │
            ▼
   ┌─────────────────┐
   │ AccessLogWriter │   ← 7. a background task drains the queue in
   │ .run()          │        batches and appends one JSON line per row
   └────────┬────────┘
            │
            ▼
   ┌─────────────────┐
   │ logs/access/    │   ← 8. access-YYYY-MM-DD.jsonl, rotated at
   │ access-*.jsonl  │        UTC midnight
   └─────────────────┘
```

### Why the SSE writer lives in `ngx`, not `admin`

The streaming endpoint owns the response **body** and pushes frames into
it as they arrive. `admin::handle()` returns a complete `http::Response`
— it cannot express a stream that never ends. The `/api/logs/stream`
endpoint therefore lives in the `ngx` crate
(`crates/ngx/src/sse.rs`), which hands the listener a streaming body.
`admin::handle()` still owns the page handler (no streaming involved).

Since issue #261 the admin UI is served by a listener of the gateway's
own (`crates/ngx/src/serve.rs`) and not by pingora: the admin UI is
control plane — it renders pages and streams log feeds, it forwards
nothing — and it does not belong in the data plane's server.

## Wire format

Each `data:` frame is one `AccessLogEntry` serialised as JSON:

```json
{
  "timestamp":   "2026-06-16T12:34:56.789Z",
  "method":      "GET",
  "path":        "/api/widgets",
  "host":        "widgets.example.com",
  "status":      200,
  "duration_ms": 12,
  "backend":     "http://10.0.0.7:8080",
  "client_ip":   "203.0.113.42",
  "user_agent":  "curl/8.0",
  "referer":     "https://news.example.org/a/b?q=1",
  "cache_hit":   true
}
```

`user_agent` is optional: it is present only when the client sent a
`User-Agent` header, and it carries the value the request arrived with
(issue #224 reads it in place out of the request headers and copies it
once, into the entry).

`cache_hit` is optional in the same way (issue #259): it is present
only when the edge cache was involved with the request — `true` when
the body came from the cache, `false` when the cache was asked and the
origin answered. A request the cache does not serve (a page, a
request with a cookie) carries no `cache_hit` at all, so the rows of a
gateway that runs without the cache keep the wire format they had. A
`PURGE` carries none either (issue #260): it neither serves nor
stores a body, so it has nothing to report about the answer.

`referer` is optional in the same way (issue #228): it is present only
when the client sent a `Referer` header, and it carries that header
**verbatim** — the query string, the fragment and the userinfo are
whatever the client sent. The proxy does not parse the value: the
analysis happens off the proxy path, and it is the analyst's job to
decide what to keep.

**The entry is forensic, not sanitised.** A client can put anything into
`Referer` — userinfo (`https://user:secret@…`), tokens in the query
string. The raw value is kept on purpose, so the ring buffer, the SSE
stream and `GET /api/v1/logs/access` carry secret-bearing material and
want the same access care as a credential store. The referer log's own
rows are the sanitised counterpart — see
[`referer-log.md`](./referer-log.md).

**Do not join this log against the referer log on `referer`.** The two
logs store different strings under that name, and this entry carries no
`referer_host` to join on either — see
[`referer-log.md`](./referer-log.md) for the correlation key.

Field set is locked by `tests/src/access_log_e2e.rs::access_log_sse_replays_then_streams_live`:
a future change that renames or removes a field fails the test loudly
instead of breaking the admin UI silently.

The SSE stream also emits comment frames for diagnostics:

- `: replay: empty` — the ring buffer held no entry, so there is nothing
  to replay; the stream is live from the first frame.
- `: replay: done` — after the last replay frame from the ring buffer; the
  stream is now live.
- `: lagged N events` — the subscriber fell behind the broadcast channel
  by N entries; in-memory replay is no longer possible for that gap.
- `: closed` — the server is shutting the connection down (admin logout,
  service stop).

Browsers' `EventSource` does not surface comments, so the JS consumer
treats any frame whose `data:` is not valid JSON as a no-op.

## The per-day JSONL file (issue #385)

The live view answers "what is happening now". The file answers "what
happened yesterday" — and it is the same data: the line on disk is
the serialisation of the very same `AccessLogEntry` the SSE frame
carries. One wire format, two sinks.

| Property | Value |
| -------- | ----- |
| Directory | `log.access_log_dir` (default `./logs/access`) |
| File name | `access-YYYY-MM-DD.jsonl`, one file per **UTC** day |
| Rotation | At UTC midnight; the finished day's file is flushed and fdatasync'd before it is closed |
| Mode | Append — a gateway that restarts on the same day continues the file instead of truncating it |
| Row | One `AccessLogEntry` per line, exactly as the SSE frame |
| Retention | The gateway deletes the files itself: `log_access_retention_days` on the `system_config` row says how many days are kept (7 by default, `0` = forever). See [the retention](#the-retention-issue-406) |
| Enabled | Always on. There is no switch: the access log is the record of the traffic the gateway served |

### The request path never waits for the disk

`App::push_access_log_verified` hands the entry to the writer with
one `parking_lot::Mutex` push and one `Notify` poke. There is no
`await`, no file handle and no syscall on the request path — a slow
disk, a full disk or a dead writer costs the log a few rows and never
a request its latency (AGENTS.md invariant #5).

The enqueue sits **before** the bot branch of the fan-out, which
returns early for every request that is not a verified crawler. Most
traffic is not a crawler, so an enqueue placed after that branch would
leave the file empty for everything but the bots.

### The writer

The access log's writer is the same program as the bot log's and the
referer log's, with a different row type: the mechanism lives in
`crates/pangolin-core/src/jsonl.rs` (`JsonlWriter<T>`) and the three
channels share it.

- **Queue** — `parking_lot::Mutex<VecDeque<Arc<T>>>`, capped at
  `MAX_ACCESS_LOG_QUEUE` (50 000). The queue holds the **same**
  `Arc<AccessLogEntry>` the ring buffer and the channel got, so the
  hot path copies a reference count and not the entry.
- **Overflow** — a full queue drops the **oldest** row and counts the
  drop (`dropped_total()`, shown on the `/logs` panel). Blocking the
  request path on a slow disk is far worse than losing the oldest
  rows.
- **Batching** — the writer waits a 20 ms window after a wake-up
  before it drains, so the rows that arrive inside it become **one**
  batch. The batch count is decided by the clock, not by the arrival
  rate.
- **Buffering** — 64 KiB `BufWriter`, so a batch costs one write
  syscall. Every row is serialised into a reused scratch buffer
  first: a row that fails to serialise must not leave half a line in
  the file, and "one line per request" is a published contract.
- **fdatasync** — the open file is fdatasync'd every 5 s, on rotation
  and on shutdown. A crash therefore loses at most **five seconds**
  of the day's rows.
- **Supervision** — the writer task runs under
  `supervisor::supervise`: a panic restarts it (five restarts inside
  one rolling window), and after that the channel stays dead until the
  gateway restarts. The `/logs` panel says which of the two happened.

### The panel

`/logs` carries the shared writer-status widget
(`components/_writer_status.html`), the same one `/logs/bots` and
`/logs/referers` use and the same `common.writer_*` catalog keys; its
shape is described in [docs/admin/ui-ux.md](../admin/ui-ux.md). It
is the only place that can tell "no traffic today" apart from "the
writer is dead": the ring buffer, the SSE tail and the counters all
keep working when the writer task is dead, and the JSONL file simply
stops growing.

The widget reports the writer **task**, not the disk — the same
contract the bot and referer panels have. A writer whose `open` or
`write_all` keeps failing is "Running" on it, and the failure
is in the gateway's log (`access_log: ensure_open failed`, …). A
counter for the rows lost that way would be a panel change, not a
writer change, and it belongs with the history reader.

## The retention (issue #406)

The gateway keeps its own log history bounded. Before issue #406 the
retention was handed to logrotate / systemd-tmpfiles outside the
gateway, so the three log directories grew without bound on a busy
node and the product had no knob for it.

The retention lives on the `system_config` singleton row — the row the
dashboard already pushes, so one fleet-wide push carries it:

| column | meaning | default |
| --- | --- | --- |
| `log_access_retention_days` | how many days of access-log files are kept | 7 |
| `log_bot_retention_days` | how many days of bot-log files are kept | 30 |
| `log_referer_retention_days` | how many days of referer-log files are kept | 30 |
| `log_cleanup_interval_secs` | how often the cleanup worker sweeps, in seconds | 3600 |

A retention of `0` means **keep the files forever** — the same contract
the retired `log.bot.max_age_days` had. A cleanup interval of `0`
turns the periodic sweep off: the files are then only cleaned when the
retention values are written.

The values are bounded before they are written: a retention is `0` …
`3650` days and the cleanup interval is `0` or `60` … `31536000`
seconds. A value outside the range is refused, and so is an **empty**
one — the operator who cleared a box gets an error instead of a save
that silently keeps the old value. The bounds also keep the values
inside the `INTEGER` the row stores them in, so a write can never
produce a row the gateway cannot read back.

The operator edits the four values on the `/settings` page (the "log
retention" card of the gateway panel) and the dashboard pushes them
through `PUT /api/v1/system_config`. Both writes republish the row into
the in-memory configuration, and both wake the worker — so a saved
retention applies at once instead of after up to one interval.

### The cleanup worker

The worker is a task of the gateway process (`pangolin-ngx`); the tun
never runs it. It runs a pass at start-up, a pass every
`log_cleanup_interval_secs` and a pass right after a write of the
retention values. A pass sweeps the three directories and deletes the
per-day files that fell out of the window.

The start-up pass is what bounds the directories of a gateway that was
off for a week: the files that fell out of the window while it was
down are gone when it comes back, not an hour later.

Two rules decide what a pass deletes:

- **the age comes from the file name**, not from the mtime: the file
  *is* that UTC day, while the mtime moves whenever a file is appended
  to or copied;
- **only `<prefix>-YYYY-MM-DD.jsonl` is a candidate**: every other file
  and every subdirectory of the log directories is left alone — the
  knownbots cache (`log.bot.cache_dir`) included, even though it sits
  inside the bot log's directory.

A file is expired when `today_utc - file_date >= retention_days`, so a
retention of 7 days keeps today's file and the previous six.

### The pass never touches a request

The worker is its own task and never takes part in a request's
decision (AGENTS.md invariant #5). A file that cannot be deleted is
logged and retried on the next pass; the failure stays local and never
takes the gateway down (invariant #6).

The implementation lives in `crates/pangolin-core/src/log_retention.rs`
(`expired_files`, `cleanup_pass`, `run`).

## Reading the files back (issue #403)

The live view answers "what is happening now". The per-day file answers
"what happened yesterday" — and since issue #403 the operator reads that
answer **in the browser** instead of leaving it for `jq`, `grep` and
DuckDB.

Two server-rendered pages read the file back:

| Page | What it shows |
| ---- | ------------- |
| `/logs/access/history` | the raw rows of one UTC day, filtered and paginated |
| `/logs/access/stats` | the same day rolled up per host and per path |

Both sit behind the same admin-session check as the rest of the
dashboard: an anonymous request is redirected to `/login`. The live
page stays at `/logs`; the two new pages hang off it through a
`Live | History | Stats` sub-nav, exactly like the bot log's and the
referer log's.

The readers live in `crates/pangolin-core/src/access_log.rs` — the
writer's module, so the row type and the file-name convention have one
home. They are **read-only**: they never write, rename or delete a
JSONL file, and they never touch the writer.

### The reader is a two-pass streaming read

The access log records **every** request, so one day of a busy gateway
is orders of magnitude larger than one day of crawler traffic. Reading
the whole file into memory would be a memory hazard on exactly the
day the operator most wants to look at, so the detail reader streams
the file twice and never holds more than one page of entries:

1. **Count** — stream the file line by line, parse each line as an
   `AccessLogEntry`, apply the filter, count the matches. Memory: O(1)
   plus one line.
2. `total_pages = total.div_ceil(page_size)`; `page = clamp(page, 1,
   total_pages)` (1 when there are no pages); `skip = total - page *
   page_size` — the matching rows before the page, counted from the
   oldest end of the file.
3. **Take** — stream the file again, skip the first `skip` matching
   rows, take the next `min(page_size, total - (page - 1) *
   page_size)` matching rows. The file is chronological and the page
   shows the *newest* rows, so page 1 is the last `page_size` rows of
   the day; the clamp is what makes the last page hold the remainder
   (a day of 120 rows on 50-row pages shows 50, 50 and 20).
4. Sort the page by `timestamp` descending and return it.

`std::fs::read_to_string` of the day file is **not** an option here:
the whole point of the two passes is that the reader's memory is
proportional to the page size, not to the file.

The file is append-only, so rows appended between the two passes land
*after* the rows counted in pass 1: the `skip` offset still addresses
the same rows and the page shows what a single-pass snapshot would have
shown. The count may lag the file by the rows that arrived in between.

### Ordering

The file is written in append order, which is chronological to within
the concurrency of in-flight requests, so pagination treats file order
as chronological and the page is sorted by timestamp descending. A row
whose timestamp is out of file order — two requests finishing
concurrently — can therefore land one row off a page boundary. This is
the price of not sorting the whole file, and it is documented as such.

### The filters

One private predicate is shared by the detail reader, the stats reader
and both passes, so the two pages can never count different rows:

| Dimension | Field | Match |
| --------- | ----- | ----- |
| `site` | `host` | `SiteScope::matches(host)` — the site's own domains, exact + wildcard |
| `host` | `host` | case-sensitive `contains`, equality when `exact` |
| `path` | `path` | case-sensitive `contains`, equality when `exact` |
| `status` | `status` | exact |
| `method` | `method` | `eq_ignore_ascii_case` |
| `client_ip` | `client_ip` | case-sensitive `contains` |
| `user_agent` | `user_agent` | case-insensitive `contains`, **without allocating** |

The user-agent match scans bytes instead of lower-casing the haystack: a
`to_ascii_lowercase()` per row would allocate once per row, which on a
million-row day file is a million allocations.

The query string is decoded as `application/x-www-form-urlencoded`: a
`+` is a space. A browser's GET form encodes the space of a typed user
agent as `+`, so a percent-decoder that left the `+` alone would search
for `Mozilla/5.0+(X11;+Linux+x86_64)` and match nothing. The value
the operator typed is the value the reader filters on.

A `site=` naming a site that does not exist resolves to an empty
domain list: the scope stays *on* and the page shows no rows. That is
the same rule the referer live scope uses — "this site owns no
domains, so it received no traffic". The selector still shows that
site as the selection, so the operator can see which scope they asked
for instead of the browser falling back to "All sites".

### The site scope

`SiteScope` (`crates/pangolin-core/src/site_scope.rs`) carries a
*restricted* copy of the router's domain index — only the selected
site's own domain literals (exact FQDNs and wildcard literals) — and
resolves a host through `pangolin_core::index::site_of_host`, the very
rule the router uses. The query-time decision and the request-time
routing decision therefore cannot drift. The referer log's
`RefererSiteFilter` is a type alias of the same type, so there is one
scope implementation, not two.

A `site=` naming a site that does not exist resolves to an empty
domain list: the scope stays *on* and the page shows no rows. That is
the same rule the referer live scope uses — "this site owns no
domains, so it received no traffic".

### The stats rollup

`query_history_stats` streams the day file once and accumulates:

- one accumulator per host: hits, distinct client IPs, status-class
  counts, last seen, last status, and a per-path accumulator;
- one accumulator per path across all hosts;
- one global set of distinct client IPs.

The caps are in `crates/pangolin-core/src/access_log.rs` and exported
from the crate root:

| Constant | Value | What it caps |
| -------- | ----- | ------------ |
| `MAX_STATS_HOSTS` | 1 000 | host rows kept in the summary table |
| `MAX_STATS_DISTINCT_HOSTS` | 10 000 | distinct host names the summary counts |
| `MAX_STATS_PATHS_PER_HOST` | 5 000 | path rows kept per host |
| `MAX_STATS_PATHS_TOTAL` | 50 000 | path rows kept in the day-wide table |
| `MAX_STATS_CLIENT_IPS_PER_HOST` | 20 000 | distinct client IPs counted per host |
| `MAX_STATS_CLIENT_IPS_PER_PATH` | 2 000 | distinct client IPs counted per path |
| `MAX_STATS_CLIENT_IPS` | 100 000 | distinct client IPs counted across the day |

Every path table is capped **while** the day is read. A row's path is
client-controlled — a scanner that sprays random URLs creates a new
distinct path per request — so an uncapped table would grow with the
file instead of with the caps, and one admin page view would allocate
an accumulator per sprayed path inside the gateway process.

The "distinct hosts" card counts the distinct host names separately
from the host table, so it stays exact past `MAX_STATS_HOSTS` (up to
`MAX_STATS_DISTINCT_HOSTS`). Past that the count stops and
`hosts_capped` says so.

Hit counts stay exact past every cap; what a cap drops is reported
through `paths_capped`, `clients_capped` and `hosts_capped`, and the
page says so. A cap that truncates silently is the failure mode the
repo's own saturation banners were built to avoid.

Host rows sort by hits descending then host ascending; path rows by hits
descending then path ascending — the same total order the bot and
referer stats pages use, so two renders of the same day cannot
reshuffle.

### The pages

The two pages share one filter form
(`crates/admin/templates/views/logs/_access_filter_form.html`), so a
filter that works on one of them cannot be missing on the other. The
form round-trips the `exact` flag as a hidden field: a drill-down
from the stats page matched by equality, and editing one of the other
fields must not silently widen the match. The rollup honours the same
`exact` flag as the detail reader, so the cross-link between the two
pages cannot widen the view either.

A host row's path opens the detail page for that day, scoped to that
host and path. The link carries **every** filter that was active on
the stats page — the row the operator clicked was counted under those
filters, so the detail page must apply the same ones for the rows to
add up to the number that was clicked.

The stats page lists at most `ACCESS_STATS_HOST_PATHS_LIMIT` (10)
paths under each host and the day-wide path table at most
`ACCESS_STATS_PATH_LIMIT` (50) paths. The core keeps far more (see
the caps above); the page only shows a bounded number, and it says
how many it left out. A day with a URL scanner would otherwise make
the response megabytes large — on the page an operator opens *because*
something is scanning.

### The failure modes

| Scenario | Behaviour |
| -------- | --------- |
| The day file does not exist | Empty page, `total_after_filter == 0`, "no entries match" — never an error |
| The day file is empty | Same as above |
| The file cannot be read (permissions, I/O error) | The page renders its shell with the red "Query failed:" banner; the gateway logs `access_history: query failed: ...`; the live view is unaffected. The summary line and the empty state stay quiet — a failed read never reads as "this day had no traffic" |
| The blocking task panics | Same red banner, generic message; the gateway logs the panic |
| A line is corrupt, or the last line is a half-written row | The line is skipped silently; it is neither counted nor an error |
| The file is being written while it is read | The pages show the rows flushed so far; no file lock is taken, because the writer is append-only and a lock would reach the request path |
| `page=0` | Clamped to page 1 |
| `page_size=0` | Clamped to 1 |
| `page` past the last page | Clamped to the last page, so the "Page X of Y" label and the table agree |
| A filter matches nothing | Empty table, "no entries match", zero counts on the stats page |
| `status=` is not a number | The filter matches no row: the page shows "no results" rather than a 400. Dropping the filter would silently widen the view to the whole day |
| An unknown query parameter | Ignored |
| The writer task is dead | The history and stats pages still work — they read the file, not the writer; the writer-status panel on `/logs` remains the place that reports a dead writer |
| A day with more distinct paths than `MAX_STATS_PATHS_TOTAL` | The day-wide path table stops at the cap; `paths_capped` is set and the page says so; the hit counts stay exact |
| A host with more paths than the page lists | The host's list shows the top paths and says how many it left out; the host's own hit count stays exact |

The blocking file read runs on `tokio::task::spawn_blocking`, the same
reason as the bot log's history reader: the runtime is never stalled by
a 100 MB day file.

## Auth

The page and the SSE endpoint are both gated by the same admin-session
check used by the rest of the dashboard (`crates/admin/src/lib.rs`). The
SSE path explicitly returns `401 Unauthorized` (not a redirect to
`/login`) on a missing/invalid session cookie — see
`sse.rs::write_sse_unauth`. A redirect would make the browser's
`EventSource` retry loop forever, so the endpoint short-circuits to a
plain-JSON 401 body.

The two history pages (`/logs/access/history`,
`/logs/access/stats`) sit behind the same check: an anonymous request
is redirected to `/login`, exactly like every other admin page.

## Capacity & memory

| Component | Default | Config key | What it caps |
| --------- | ------- | ---------- | ------------ |
| Ring buffer | 100 | `log.access_log_recent` | Late-join replay depth |
| Broadcast channel | 1000 | `log.access_log_capacity` | Live fan-out to slow subscribers |
| Browser DOM rows | 500 | (client-side, hard-coded in `pages/logs.html`) | `tbody.children.length` after insert |

The entry is built **once** per request and wrapped in an `Arc`
(issue #224). The ring buffer, the broadcast channel and every subscriber
hold a reference to that one allocation, so the fan-out copies a reference
count instead of the entry. The **access log's own** per-request
allocations drop from 24 (one subscriber) to 8 — the `Arc` plus the
entry's seven allocating fields (`referer` is the seventh: the header is
copied once into the entry, and the shared entry copies it no further).
The request context is a separate budget: it still allocates its own
strings, but it no longer copies the `User-Agent` at all (issue #224
reads it in place, and the access log copies it once, when it builds the
entry).

The entry takes **ownership** of the request's strings (issue #253):
the method, the path, the host, the backend and the client IP are
**moved** out of the per-request state into the entry, not copied into
it. The traffic side-channel — which needs the same host and path —
reads them from the entry afterwards, so a request that was logged
copies neither.

### The live stream costs nothing while nobody watches

The channel is a `LogBroadcast`
(`crates/pangolin-core/src/log_broadcast.rs`): it keeps a count of its
own subscribers, and `send` skips the channel entirely while that count
is zero. `tokio::sync::broadcast::Sender::send` takes the channel's tail
lock *before* it looks at the receiver count — and `receiver_count()`
takes the same lock — so without the wrapper a gateway with no admin
page open still paid for a cross-core lock acquisition on **every**
request. The side channel did not take part in the forwarding decision,
but it cost the forwarding path (invariant #5).

The count is a hint, not a lock: it is read and written with `Relaxed`
ordering, because it only decides whether a send is worth attempting.
An entry pushed in the narrow window between "the subscriber counted
itself in" and "the receiver was registered with the channel" is
dropped for that subscriber — the same thing that happened before, when
the channel had no receiver for it yet. The ring buffer still holds the
entry, so the late-join replay is unaffected by that window.

With `log.access_log_recent: 0` the ring buffer is empty, so the live
stream is the only way an entry reaches the operator, and that window
is the only way to lose one: a subscriber that connects while requests
are in flight sees the entries from the moment its receiver is
registered, and the ones pushed before that are gone. They were gone
before this change too — there was no receiver for them either — so
the behaviour is unchanged, not new.

Each subscriber serialises its own frames: the JSON is built once per
subscriber, not once per entry. The admin UI opens one stream per page,
so the subscriber count is normally 1 and there is nothing to save; a
gateway with several dashboards open pays one serialisation each.

`AccessLogEntry` is ~200 bytes serialised in the typical case and
~4.2 KB in the worst one — a client that sends a `Referer` of nearly
4 KiB, which the capture accepts up to the header limit. The defaults
therefore cost ≈ 20 KB (ring) + ≈ 200 KB (channel). A noisy proxy with
10k req/s sees each subscriber behind by < 100 ms in steady state, well
inside the channel cap.

Set `access_log_recent: 0` to disable replay (the live stream still
works). `access_log_capacity: 0` is taken as `max(1)` —
`tokio::sync::broadcast` requires a capacity of at least 1, and a
misconfigured key must not take the gateway down.

## Failure modes

| Symptom | Cause | Operator action |
| ------- | ----- | --------------- |
| Page shows "disconnected" red pill | `EventSource` `onerror` fired (401, network, or service restart) | Reload the page after fixing the cause |
| Page shows "replaying…" indefinitely | Replay frames stalled mid-stream | Server bug — check `pangolin-ngx` log for `SSE: ...` warnings |
| Rows are dropped silently (no `: lagged N events` comment) | Subscriber slower than 1000 entries between polls | Raise `log.access_log_capacity`, or fix the slow consumer (the admin UI's `MAX_ROWS = 500` cap in `pages/logs.html` evicts oldest rows once exceeded — server-side replay/live stream still works) |
| No entries at all | `log.access_log_recent: 0` *and* a request was just sent | Expected. Set the key > 0. |
| The JSONL file does not grow | The writer task died (the panel says "Stopped: automatic repair failed after 5 restart(s)"), or the writer was never spawned | Check the panel on `/logs` and the `pangolin-ngx` log for `access_log:` lines |
| The JSONL file has gaps | The writer's queue was full — the oldest rows were dropped | The panel's "dropped" counter says how many. The disk is too slow for the traffic |
| The JSONL file has no rows for today | `log.access_log_dir` points at a directory the service user cannot write | The gateway logs `access_log: ensure_open failed`; the live view is unaffected |

## Test coverage

| Behaviour | Test |
| --------- | ---- |
| The SSE stream requires a session | `tests/src/access_log_e2e.rs::access_log_sse_requires_auth` |
| Replay then live frames, and the JSON shape | `tests/src/access_log_e2e.rs::access_log_sse_replays_then_streams_live` |
| The `Referer` header is carried verbatim | `tests/src/access_log_e2e.rs::access_log_sse_carries_the_referer_verbatim` |
| Every backend type emits an entry | `tests/src/access_log_e2e.rs::access_log_all_backend_types_emit_entries` |
| The file backend's status is the one the client got | `tests/src/access_log_e2e.rs::access_log_file_backend_reports_the_status_the_client_got` |
| Every request leaves one line in the day's file | `tests/src/access_log_e2e.rs::access_log_jsonl_records_the_request` |
| A request that is not a crawler leaves a line too | `tests/src/access_log_e2e.rs::access_log_jsonl_records_a_plain_request` |
| A restart on the same day appends to the file | `tests/src/access_log_e2e.rs::access_log_jsonl_appends_to_an_existing_file` |
| The file name is `access-<UTC date>.jsonl` | `crates/pangolin-core/src/access_log/tests.rs::access_log_file_path_is_prefixed_with_access_and_the_utc_date` |
| The line parses back into an `AccessLogEntry` | `crates/pangolin-core/src/access_log/tests.rs::every_request_leaves_one_line_that_parses_back_into_the_entry` |
| A full queue drops the oldest row | `crates/pangolin-core/src/access_log/tests.rs::a_full_queue_drops_the_oldest_row_and_counts_the_drop` |
| The fan-out reaches the writer before the bot branch | `crates/pangolin-core/src/app/tests.rs::a_plain_request_reaches_the_access_writer_queue` |
| The request path never touches the disk | `crates/pangolin-core/src/app/tests.rs::push_access_log_does_not_touch_the_disk` |
| The panel can tell a dead writer from a quiet day | `crates/pangolin-core/src/app/tests.rs::the_access_writer_health_is_reported`, `crates/admin/src/routes/logs/tests.rs::logs_page_shows_a_stopped_jsonl_writer` |
| The writer mechanism (rotation, append, batching, fdatasync, lazy directory) | `crates/pangolin-core/src/jsonl/tests.rs` |
| The history page lists the rows of one day, newest first | `crates/pangolin-core/src/access_log/tests.rs::query_history_lists_the_rows_of_one_day_newest_first` |
| Every filter dimension narrows the rows | `crates/pangolin-core/src/access_log/tests.rs::query_history_filters_on_every_dimension` |
| The site scope keeps the rows of another site out | `crates/pangolin-core/src/access_log/tests.rs::query_history_scopes_the_rows_to_one_site` |
| The page clamps an out-of-range page number | `crates/pangolin-core/src/access_log/tests.rs::query_history_clamps_a_page_past_the_last_one` |
| A missing day file is an empty page, not an error | `crates/pangolin-core/src/access_log/tests.rs::query_history_on_a_missing_file_is_empty_not_an_error` |
| A corrupt or truncated line is skipped | `crates/pangolin-core/src/access_log/tests.rs::query_history_skips_a_corrupt_or_truncated_line` |
| The stats rollup groups by host and by path | `crates/pangolin-core/src/access_log/tests.rs::query_history_stats_groups_by_host_and_by_path` |
| The stats rollup caps the per-host path list and says so | `crates/pangolin-core/src/access_log/tests.rs::query_history_stats_caps_the_paths_per_host` |
| The stats rollup honours the filters and the site scope | `crates/pangolin-core/src/access_log/tests.rs::query_history_stats_honours_the_filters_and_the_site_scope` |
| The stats rollup caps the day-wide path table | `crates/pangolin-core/src/access_log/tests.rs::query_history_stats_caps_the_day_wide_path_table` |
| The distinct-host count survives the host table's cap | `crates/pangolin-core/src/access_log/tests.rs::query_history_stats_counts_the_distinct_hosts_past_the_table_cap` |
| The site scope resolves an exact and a wildcard host | `crates/pangolin-core/src/site_scope/tests.rs::site_scope_matches_an_exact_and_a_wildcard_domain` |
| A form's `+` is decoded as a space | `crates/admin/src/routes/logs/tests.rs::access_filters_decode_a_plus_as_a_space` |
| The stats drill-down keeps the active filters | `crates/admin/src/routes/logs/tests.rs::access_stats_drill_down_keeps_the_active_filters` |
| The filter form round-trips the exact match | `crates/admin/src/routes/logs/tests.rs::access_history_page_round_trips_the_exact_match` |
| The stats page bounds the paths it lists under a host | `crates/admin/src/routes/logs/tests.rs::access_stats_page_caps_the_paths_it_lists_under_a_host` |
| An unknown site stays the visible selection | `crates/admin/src/routes/logs/tests.rs::access_pages_keep_an_unknown_site_selected` |
| The two new pages are admin-only | `tests/src/access_log_e2e.rs::access_admin_pages_require_auth` |
| The two new pages render the rows of the day | `tests/src/access_log_e2e.rs::access_admin_pages_render_the_rows_of_the_day` |
| The retention keeps today and the previous six days | `crates/pangolin-core/src/log_retention/tests.rs::a_retention_of_seven_days_keeps_today_and_the_previous_six` |
| A retention of zero keeps the files forever | `crates/pangolin-core/src/log_retention/tests.rs::a_retention_of_zero_keeps_every_file` |
| Only the per-day files are candidates | `crates/pangolin-core/src/log_retention/tests.rs::only_the_per_day_files_are_candidates` |
| The age comes from the file name | `crates/pangolin-core/src/log_retention/tests.rs::the_age_comes_from_the_file_name_and_not_from_the_mtime` |
| The gateway deletes an expired file after the operator saves a retention | `tests/src/log_retention_e2e.rs::the_gateway_deletes_an_expired_file_after_the_operator_saves_a_retention` |
| The card shows the stored values | `crates/admin/src/routes/settings/tests.rs::the_settings_page_shows_the_log_retention_values` |
| A rejected retention leaves the row alone | `crates/admin/src/routes/settings/tests.rs::an_invalid_log_retention_re_renders_the_panel_and_leaves_the_row_alone` |
| The dashboard pushes the retention | `tests/src/management_api.rs::the_dashboard_push_stores_the_log_retention` |
| A value that does not fit the row is refused | `crates/pangolin-core/src/db/tests.rs::a_cleanup_interval_that_does_not_fit_the_row_is_refused` |
| An empty field is refused instead of silently kept | `crates/admin/src/routes/system/tests.rs::an_empty_retention_is_refused` |
| The migration's defaults are the code's defaults | `crates/pangolin-core/src/db/tests.rs::the_migration_defaults_are_the_ones_the_code_carries` |

## References

- `crates/pangolin-core/src/events.rs` — `AccessLogBuffer` and the
  ring buffer.
- `crates/pangolin-core/src/access_log.rs` — `AccessLogWriter`, the
  access log's side of the shared JSONL writer (issue #385), and the
  read-only history / stats readers of the day files (issue #403).
- `crates/pangolin-core/src/jsonl.rs` — `JsonlWriter<T>`, the writer
  mechanism the bot log, the referer log and the access log share.
- `crates/pangolin-core/src/log_broadcast.rs` — `LogBroadcast`, the
  channel wrapper that keeps the request path off the channel's lock
  while nobody is subscribed.
- `crates/pangolin-core/src/app.rs::push_access_log_verified` — the
  single write point, called from the proxy `response_filter` with the
  bot verdict the request already carries (issue #253).
  `push_access_log` is the variant for a caller that has no verdict;
  it verifies the crawler itself.
- `crates/ngx/src/proxy.rs` — proxy hook (one line).
- `crates/ngx/src/serve.rs` — the admin listener: it owns the
  `/api/logs/stream` route and hands the three streams their bodies.
- `crates/ngx/src/sse.rs` — `handle_stream`, the shared implementation
  behind the three admin log streams (`/api/logs/stream`,
  `/api/logs/bots/stream`, `/api/logs/referers/stream`); each public
  handler (`handle_access_log_stream` and its two siblings) is a thin
  wrapper over it. `unauthorized` writes the 401.
- `crates/pangolin-core/src/site_scope.rs` — `SiteScope`, the shared
  "one site's own domains" scope the access and the referer readers
  resolve a host through (issue #403).
- `crates/admin/src/routes/logs.rs` — the `/logs` page handler and the
  `/logs/access/history` + `/logs/access/stats` handlers (issue #403).
- `crates/admin/templates/pages/logs.html` — browser-side EventSource
  consumer, and the writer-status card.
- `crates/admin/templates/pages/logs_access_history.html` and
  `crates/admin/templates/pages/logs_access_stats.html` — the two
  server-rendered history pages (issue #403).
- `tests/src/access_log_e2e.rs` — end-to-end coverage of replay, live
  stream, auth, JSON shape, page rendering, and the per-day JSONL file.
