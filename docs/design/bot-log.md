# Bot Log Side-Channel

JSONL persistence + dedicated SSE stream + per-(bot, host) counters for every
crawler, AI scraper, social link-unfurler, and monitoring probe that hits the
gateway. The general `AccessLogEntry` pipeline keeps doing what it does (in-memory
ring buffer + SSE fan-out for `/logs`); this feature adds a **side-channel** that
fires only for recognised bots.

For the corresponding config keys, see
[`configuration.md`](../configuration.md#bot-log-side-channel).

## Goals

| Goal | Notes |
| ---- | ----- |
| Give SEO / DevRel teams a queryable record of "who hit what, when, with which UA" | JSONL is the wire format; `jq` and DuckDB pick it up natively |
| Persist across process restarts | In-memory ring buffers do not — the JSONL file does |
| Stay zero-cost for non-bot traffic | The detector short-circuits on every `None` UA / `None` bot identity result |
| Not regress the existing access log | `AccessLogEntry` is unchanged except for the optional `user_agent` and `referer` fields (back-compat via `#[serde(default, skip_serializing_if = "Option::is_none")]`) |

## Non-goals

- **Logging unverified claims.** Forged UAs, cold RDNS, and unknown
  agents never enter the bot log (fail closed). Pending async RDNS
  only warms the cache for a later request.
- **Per-domain rate limiting / robots.txt enforcement**. The gateway observes
  crawlers; it does not police them.
- **Replacing the Google Search Console crawler stats**. That data is the
  authoritative view of how Google actually indexes a site.

## Architecture

```
                ┌────────────────────────────────────────────────┐
                │            proxy.rs (request_filter)          │
                │                                                │
                │  verify_bot(ua, client_ip) — ONCE per request  │
                │  (the verdict travels with the request)        │
                └───────────────────┬────────────────────────────┘
                                    │  App::push_access_log_verified(entry, bot)
                                    ▼
                ┌────────────────────────────────────────────────┐
                │   App::push_access_log_verified(entry, bot)    │
                │   ├── Arc::new(entry) — one allocation, shared │
                │   ├── access_log_recent.push(arc)              │
                │   ├── access_log_tx.send(arc)      ──► /api/logs/stream
                │   └── bot side-channel (fail closed):          │
                │         only if the verdict says Verified:     │
                │             BotLogEntry::from_access_log       │
                │             ├── Arc::new(entry) — one allocation│
                │             ├── bot_log_recent.push(arc)        │
                │             ├── bot_stats.record               │
                │             ├── writer.enqueue(arc) ──► bot-YYYY-MM-DD.jsonl
                │             └── bot_log_tx.send(arc) ──► /api/logs/bots/stream
                └────────────────────────────────────────────────┘
```

`verify_bot` is synchronous on the hot path (UA word-boundary match +
CIDR / RDNS-cache lookup). Cold RDNS and official IP-list downloads run
in background tasks started by `App::start_bot_writer`. Disk I/O for
JSONL happens in `BotLogWriter::run`.

The crawler is verified **once** per request (issue #253): the verdict
is computed in `request_filter` — where the `P-Known-Bot` header and
the rate limiter's bot exemption need it — and travels with the
request to the bot side-channel. `App::push_access_log_verified` takes
the verdict; `App::push_access_log` is the variant for a caller that
has none, and it verifies the crawler itself.

## Components

### `knownbots` (external crate)

The published `knownbots` crate (crates.io 0.4.0, developed in
[`github.com/cnlangzi/knownbots-rust`](https://github.com/cnlangzi/knownbots-rust)) —
a Rust port of the knownbots verification model. The model itself — what
"verified" means, what is *not* logged, the bot configuration contract, and
the difference to the upstream Go library — is documented in
[`knownbots.md`](./knownbots.md).

- Embedded YAML under `conf.d/` (search / AI / social / monitoring).
- Case-sensitive word-boundary UA match; longest marker wins.
  Mixed-case UAs are rejected on purpose: official crawlers publish
  a fixed token, and folding case would accept trivial forgeries.
- IP ownership via official CIDR lists and/or RDNS (+ FCrDNS).
- Immediate IP-list refresh on startup; retry with backoff on failure.
  Until that first refresh lands, URL-backed bots with an empty
  prefix cache fail closed. Startup logs how many are in that window.
- JSONL `bot_name` is the YAML `name` (the id chosen when the UA
  matched). `ua` is the raw User-Agent header. Readers filter on
  `bot_name` and do not scan `ua` again.
- `vendor` in the YAML is the JSONL `bot_vendor`.
- RDNS success updates an in-memory dirty cache; the scheduler flushes
  `rdns.txt` periodically. The dirty flag is cleared before the
  snapshot so a concurrent insert is not lost.
- Health accessors for the admin UI: `refresh_status()` (one entry per
  registry bot — state, prefix count, last failure), `config_errors()`
  (operator files that were skipped) and `rdns_overflow()` (reverse-DNS
  lookups dropped because the queue was full).

### `crates/pangolin-core/src/bot.rs`

Thin adapter: `verify_bot` → `Option<BotIdentity>` only when verified.
`BotCategory` is **the crate's** type: the crate owns the vocabulary of the
coarse buckets and the mapping of a crawler into one, so the wire labels
(`search_engine`, `ai_bot`, …) are the crate's and unchanged — this
repository keeps no second copy of them (issue #230).
What stays here is the **badge**: `BotCategoryStyle` is an extension trait
(the category type belongs to the crate, so it cannot carry an inherent
method) that maps a category to its Tailwind classes, with a neutral
fallback for a bucket the crate gains later.
`verification_health()` maps the validator's state onto plain data
(`BotVerificationHealth`) for the admin crate, which does not depend on
`knownbots`. `BotVerificationHealth::not_ready_count()` is the count the
admin panel's badge shows — every bot that is not `Ready`, i.e. whose
address list is missing or stale (issue #158).

### `crates/pangolin-core/src/bot_log.rs`

JSONL writer + ring buffer + (stage-3) history reader.

The writer *mechanism* — the queue, the coalescing window, the daily
rotation, the fdatasync timer, the overflow policy — lives in
`crates/pangolin-core/src/jsonl.rs` (`JsonlWriter<T>`), which the
referer log and the access log (issue #385) share. This section
describes what is specific to the bot channel.

- `BotLogEntry` — flat JSONL row, `Clone + Serialize + Deserialize`.
  Field set: timestamp / host / method / path / status / duration_ms /
  backend / client_ip / bot_name / bot_vendor / bot_category / ua /
  referer (the `Referer` header the crawler sent, **verbatim** — the
  access log's entry carries the same string, so the two logs agree on
  one request; the key is absent when the request carried no `Referer`).
  `bot_name` / `bot_vendor` are `Cow<'static, str>` so the history reader
  and the verifier share one field. Both paths own the string: knownbots
  display names come from YAML, and JSONL lines are parsed text. There is
  no `Cow::Borrowed` hot path after the `'static` rule table was
  removed.
- `BotLogBuffer` — bounded ring buffer mirroring `AccessLogBuffer`.
  Capacity 0 → no-op (the JSONL stream + stats counters still work).
  It holds `Arc<BotLogEntry>`: the entry is **shared** with the
  statistics, the writer queue and the live channel, so the fan-out
  allocates the row's strings once per request instead of once per
  sink (issue #335). The evicted row is released **outside** the
  buffer's lock, so a deallocation never holds up the next push.
- `BotLogWriter` — `Arc<Self>` shared between the request hot path
  (`enqueue`) and the spawned background task (`run`). Three locks:
  - `queue: parking_lot::Mutex<VecDeque<Arc<BotLogEntry>>>` — hot-path
    push. The queue holds the same shared entry the ring buffer and
    the channel got; the writer serialises the value inside it, so the
    JSONL row format is the one it has always been (issue #335).
  - `current_date` / `current_size` — `parking_lot`, short critical sections.
  - `file: tokio::sync::Mutex<Option<JsonlFile>>` — async-aware
    because the write is awaited on; `parking_lot` here
    would make the `run` future `!Send` (rejected by `tokio::spawn`).
- **Batching** — `run()` waits a 20 ms window after a wake-up before
  it drains the queue, so the entries that arrive inside the window
  become **one** batch. The batch count is decided by the clock, not
  by the arrival rate: a burst of a thousand rows is one batch, and a
  steady trickle is one batch per window. The file lags by at most
  the window (20 ms).
- **Buffering** — the rows go through a 64 KiB `BufWriter`, so a
  batch costs one write syscall instead of one per row. Each row is
  serialised into a reused scratch buffer first: a row that fails to
  serialise must not leave half a line in the file, and "one line per
  request" is a published contract.
- **Flushing** — every batch is flushed when it is written.
- **fdatasync** — the open file is fdatasync'd every 5 s by a
  `tokio::time::interval` branch of `run()`'s `select!`, and on
  rotation and on shutdown. A crash therefore loses at most **five
  seconds** of the day's rows. There is no companion task for it:
  the file handle has one owner, and the shutdown signal has exactly
  one consumer.
- **stage-3** history reader — read-only path that powers
  `/logs/bots/history`. No new dependencies.
  - `list_dates(dir)` — `read_dir` + parse `bot-YYYY-MM-DD.jsonl`
    filenames, newest-first. Returns empty `Vec` for missing /
    empty dir.
  - `file_size_for(dir, date)` — `stat` for the date sidebar.
  - `query_history(dir, &BotHistoryQuery)` — `read_to_string` +
    per-line `serde_json::from_str` + filter + sort newest-first
    + paginate. Skips corrupt lines silently. `BotHistoryQuery`
    owns its filter fields (`Option<String>`) so the typical
    caller — `tokio::task::spawn_blocking` on the admin route —
    crosses the `'static` bound cleanly.
  - `BotHistoryPage { entries, total_after_filter, file_bytes }`
    — the admin route maps this into the
    `BotLogsHistoryTemplate` / `BotHistoryResultView` askama
    structs.
  - `BotLogEntry::timestamp_local` / `status_class` /
    `category_class` / `duration_ms_human` — presentation
    helpers, pin the same wire format the live-tail page renders
    so the two views look identical.

### `crates/pangolin-core/src/supervisor.rs`

The writer task is supervised: a panic in it must not stop the JSONL file
from growing for the rest of the process lifetime. Without a supervisor the
panic reaches stderr as one anonymous `tokio-runtime-worker panicked` line
that does not name the side channel, while the ring buffer, the SSE fan-out
and the counters all keep looking healthy — so "the file stopped growing" and
"there was no traffic today" are indistinguishable on the panel.

- `SupervisedTask` — the observable state of a supervised task (`alive`,
  `restarts`, `gave_up`, `shutting_down`). The admin panel reads it.
- `SupervisorConfig` — the tunables: `max_restarts` (5), `stable_run`
  (60 s), `backoff` (100 ms), `max_backoff` (2 s).
- `supervise(state, name, config, make)` — runs `make()`'s future in a task
  of its own, so a panic surfaces as a `JoinError` instead of unwinding
  through the supervisor. On a panic it restarts the task — the same `Arc`,
  so the queue and the open file survive — after a backoff; on a clean exit
  it returns.
- `WriterHealth` — the plain-data view the admin panel renders.

The **rolling budget**: a run that lasted at least `stable_run` resets the
window, so an old failure does not spend the budget of a healthy writer.
After `max_restarts` restarts inside one window the supervisor gives up, logs
one `error!` line and leaves the side channel dead until the gateway
restarts — a deterministic panic must not fill the journal.

The **shutdown signal has exactly one consumer**. The writer selects on its
own `Notify` to learn that it must flush and exit; `Notify::notify_one`
stores a single permit, so a second consumer would race for it and the writer
would only stop when the shutdown timeout fired. The supervisor therefore uses
an explicit `begin_shutdown()` flag and never touches the writer's
notification. `App::shutdown_bot_writer` sets the flag *before* it signals the
writer, so a panic that lands in between cannot resurrect the writer after
the shutdown began.

The `alive` flag follows the writer task: the supervisor owns the task's
handle, so a supervisor that goes away — aborted, or unwound on a bug of its
own — takes the writer with it and clears the flag. The panel therefore never
claims a dead writer is alive, and a writer never outlives the supervisor that
could have restarted it.

## What the panel shows, and what it does not

The **JSONL writer** widget on `/logs/bots` renders the supervisor's
state — its shape is described in
[docs/admin/ui-ux.md](../admin/ui-ux.md): "Running" while the writer
task is up, "Not running" when it was never started, "Stopped: automatic
repair failed after N restart(s)" once the budget is spent, plus a line
for the restart count and one for the entries the hot path had to drop.

Three limits are worth stating, because the panel is the operator's only
view of the write path:

- **It is a load-time snapshot.** The card is server-rendered with the page;
  a writer that dies while the page is open is only visible after a reload.
  (The knownbots verification panel next to it has the same property.)
- **It reports the task, not the disk.** A writer whose `open` / `write_all`
  calls keep failing is alive, so the card stays green while the file stops
  growing. Those failures are logged as warnings — see the failure-mode
  table — and they are self-healing (the next batch retries).
- **It does not cover a wedged disk.** A writer stuck in a write that never
  returns is alive by every measure the panel has; the queue-full warning is
  the signal there.

### `crates/pangolin-core/src/bot_stats.rs`

`BotStats` — `Arc<BotStats>` shared with admin handlers.

- `record(&self, &BotLogEntry)` — increments `(bot_name, host) → hits` row.
  Single `RwLock::write` per call. The row table is two levels deep —
  `host` → `bot_name` → the row — so the hot path finds a row with two
  **borrowed** lookups: a hit copies neither the host nor the bot name
  (issue #335). The flat composite key it replaces had to clone both
  strings to be looked up at all.
- `snapshot(&self) -> (Vec<BotStatsRow>, BotStatsSummary)` — admin UI feed.
- `top_n(&self, n) -> Vec<BotStatsRow>` — dashboard "top bots" card.
- `snapshot_top_n(&self, n) -> (Vec<BotStatsRow>, BotStatsSummary)` — the
  polled summary's feed: the same rows as `snapshot().take(n)`, but selected
  **inside** the lock instead of after it.

The two reads differ in cost, and the difference matters because `record`
runs on the request path. `snapshot` clones and sorts every row, and the row
map holds up to `MAX_UNIQUE_PAIRS = 50 000` of them: measured, that is
~0.6 ms at 500 rows, ~19 ms at 10 000 and ~120 ms at the cap — all of it
under the stats lock, which is the lock every verified crawler request
waits for. `snapshot_top_n` walks the map by reference and clones only the
`n` rows that survive: ~3 ms at 10 000 and ~25 ms at the cap. A UI that
shows ten rows must not make the crawlers wait for the other 49 990.

The row order is **total**: hits descending, then host, then bot name. The
table is keyed by `host` and then by `bot_name`, so no two rows compare
equal. Without the
last key, two crawlers with the same hit count on the same host were
ordered by the hash map's iteration order — which flips whenever the map
changes — and a UI that re-reads the table (the polled summary card does,
every 30 s) reshuffled those rows for no reason the operator can see.
- `top_n(&self, n) -> (Vec<BotStatsRow>, BotStatsSummary)` — the admin UI's
  feed: the `n` best rows plus a summary of the whole table.

The query is a **single pass** over the pair map. It materialises at
most `n` rows — the walk borrows the map's rows and only the rows
that make the result are cloned — and it holds the read lock for the
walk, not for an allocation of the whole table followed by a sort. The
write lock on the same map belongs to `record()`, which runs on the
request hot path, so the shorter the read side holds it, the less the
side channel can delay a request (invariant #5).

The sort key is `hits` descending → `host` ascending → `bot_name`
ascending. The last key makes the order total: two rows with the same
hits and the same host would otherwise be ordered by the map's
iteration order, and the page would shuffle between two renders.

The summary describes the **whole** table, not the `n` rows that came
back: `unique_pairs` is the number of rows the table holds,
`total_records` counts every recorded request — including the ones the
cap dropped — `total_hits` is the sum of the rows' hits, and
`dropped_unique_pairs` is the process-wide count of the records the
cap dropped.

When `dropped_unique_pairs` is not zero, `/logs/bots` shows a
saturation banner under the summary cards: how many records were
dropped, the cap they were dropped at, and where the per-day JSONL
stream is (`log.bot.dir/bot-YYYY-MM-DD.jsonl`) — the stream has its
own drop counter, reported by the writer panel. The banner quotes the
cap from the code constant, so a bump of `MAX_UNIQUE_PAIRS` shows up
on the page without a translation change.

### `crates/pangolin-core/src/app.rs`

Wires everything together. New `App` fields:

- `bot_log_tx: LogBroadcast<Arc<BotLogEntry>>` — the live channel. It
  is a `LogBroadcast`, so the request path does not take the channel's
  lock while no page is subscribed (issue #335, see
  [`access-log.md`](./access-log.md)).
- `bot_log_recent: Arc<BotLogBuffer>`
- `bot_stats: Arc<BotStats>`
- `bot_writer: Option<Arc<BotLogWriter>>` — always populated (the bot log is
  always on, see issue #117); the `Option` stays so a caller can build an
  `App` without the side-channel.
- `bot_writer_state: Arc<SupervisedTask>` — the supervisor's state. The
  admin panel reads it through `App::bot_writer_health()`.

`App::new` spawns the writer task on the current tokio runtime (no-op in
test contexts without a runtime). `App::push_access_log` runs the fan-out.
`App::shutdown_bot_writer` is called from `ngx::main` after the pingora
drain to flush the JSONL queue before the process exits.

The writer task runs under a supervisor (`supervisor::supervise`), so a panic
in it restarts the task instead of killing the side channel. The supervisor's
handle is the one `App::shutdown_bot_writer` awaits; the writer's own handle
stays inside the supervisor.

### `crates/ngx/src/proxy.rs`

- `request_user_agent(&RequestHeader) -> Option<&str>` — reads the
  `User-Agent` **in place** out of the request headers (issue #224). The
  per-request context cannot hold the borrow (pingora requires it to be
  `Send + Sync + 'static`), so the four request-time consumers — the
  gateway-header bot name, the rate limiter's bot-name fallback, the
  recorded user agent of a rejected client and the reputation check — read
  it from the session where they need it.
- `record_access_log` copies it **once**, into `AccessLogEntry.user_agent`.
  A value that is not visible ASCII reads as "no user agent" — exactly as
  the owned copy did, and for the same reason: the bot rules are ASCII.
- `record_access_log` also copies the captured `Referer` header into
  `AccessLogEntry.referer`, verbatim (issue #228). The bot row inherits
  that string through the entry, so the access log and the bot log carry
  the same referer for the same request — the analyst joins the two
  tables on it.

### `crates/ngx/src/main.rs`

Calls `app.shutdown_bot_writer()` after `drain_services` returns so the
most-recent bot entries are flushed before the runtime drops.

## Knownbots verification health

Bot traffic only reaches `/logs/bots` when the request is **verified**:
the User-Agent marker matches a known bot *and* the client IP belongs to
that bot's published address space. A bot whose address space never
loaded fails closed — silently, which leaves the operator staring at an
empty page with no way to tell "no crawlers came" from "our IP list never
downloaded".

The **Verification status** panel on `/logs/bots` closes that gap. It is
server-rendered from the validator's in-memory state (no DNS or HTTP
request on the page path) and reports every registry bot in one of three
states (the panel's shape is described in
[docs/admin/ui-ux.md](../admin/ui-ux.md)):

| State | Meaning | Operator response |
| ----- | ------- | ----------------- |
| `Ready` | The bot can be verified against a loaded address space. | Nothing — the bot's traffic reaches the log. |
| `Cold` | A URL-backed bot whose IP list has never been downloaded successfully. Its prefix set is empty, so every claim against it fails closed. | Check the host's route to the vendor endpoint; the scheduler retries with a 5 s → 5 min backoff. |
| `Failed` | The last refresh failed. The panel shows the failure **kind** and the message. | `unreachable` = the vendor refused us or the network is down (environment). `broken` = the list arrived but did not parse, or our own client failed (a regression — file a bug). |

A failed refresh does **not** wipe the prefix set that is already
loaded, so a `Failed` bot with a non-empty prefix set keeps verifying
from that cache — it is not fail-closed. The panel says so: the row
carries the number of prefixes still in use next to the failure
message. A `Failed` bot with **no** prefixes loaded is the fail-closed
case, and its traffic stops reaching the log.

Only `Cold` and `Failed` bots are listed in the panel's table; the rest
are covered by the `ready` / `cold` / `failed` counts (the registry holds
dozens of bots, and listing them all would bury the ones that matter). When
nothing needs attention the panel says `All IP lists loaded`. The
`RDNS lookups dropped` line appears only when the reverse-DNS work queue
overflowed; the count is a since-startup total, and only the lookups
that were dropped failed closed — once the queue drains, later requests
are verified normally.

The panel's header carries an **amber badge** reading `N bot lists not
ready` whenever at least one bot's address list is missing or its last
refresh failed (issue #158). The count is every bot that is not
`Ready` — the `Cold` and the `Failed` ones — the same set the table
lists as needing attention, so the badge and the table can never
disagree. A `Ready` bot has a loaded list and a broken operator config
file is not an address list, so neither is counted. The badge is
absent when every list is loaded and when no verifier is attached (the
panel then says `Verification status unavailable`); it is
server-rendered like the rest of the panel and is never pushed over the
SSE feed.

The badge carries the count because the degraded state is otherwise easy
to miss: the `ready` / `cold` / `failed` counts read as part of a
sentence, the table sits below the fold on a small screen, and the panel
is only reached by opening the bots page at all. Its tooltip states the
consequence — a bot whose list is missing may fail closed, so its
traffic stays out of the log and it gets no rate-limit exemption. The
wording is "may fail closed" because a `Failed` bot whose prefix set is
still loaded keeps verifying from that cache — such a bot is still
counted (a failed refresh has to stay visible), and the table row below
the badge says how many prefixes are still in use.

A bot config file under `<log.bot.cache_dir>/conf.d/` that cannot be
turned into a bot — a YAML syntax error, or a document without the
required `name` / `ua` / `category` — is **skipped and reported** rather
than fatal: a typo in an override file must not take the gateway down.
The panel lists the file path and the reason, and the gateway logs each
skipped file at startup. A malformed **or incomplete**
**embedded** config stays fatal — that is a regression in this
repository, not an operator error, and must never reach production
silently.

The health crosses the crate boundary as plain data
(`pangolin_core::bot::BotVerificationHealth`), because `crates/admin`
depends on `pangolin-core` and not on `knownbots`.

## JSONL wire format

One JSON object per line, no nested `bot:` wrapper, ISO-8601 timestamps,
snake_case category enum:

```json
{"ts":"2026-09-19T08:23:11.452Z","host":"blog.example.com","method":"GET","path":"/sitemap.xml","status":200,"duration_ms":12,"backend":"direct:127.0.0.1:8080","client_ip":"66.249.66.1","bot_name":"googlebot","bot_vendor":"Google","bot_category":"search_engine","ua":"Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)"}
```

Filename: `bot-YYYY-MM-DD.jsonl`. UTC day boundary. The gateway
deletes the files itself: `log_bot_retention_days` on the
`system_config` row says how many days are kept (30 by default, `0` =
forever) — see [the retention](access-log.md#the-retention-issue-406).

A row carries one more **optional** key: `referer`, the `Referer` header
the crawler sent, verbatim. The key is absent from a row whose request
carried no `Referer` header (issue #228).

**The row is forensic, not sanitised.** A crawler can put anything into
`Referer` — userinfo (`https://user:secret@…`), tokens in the query
string, whatever it likes. The raw value is kept on purpose (the analyst
decides what to keep), so **`log.bot.dir` holds secret-bearing material**
and wants restricted permissions and the same retention care as a
credential store. The referer log's own rows are the sanitised
counterpart — see [`referer-log.md`](./referer-log.md).

## Admin surface

| Page | What it shows |
| ---- | ------------- |
| `/logs/bots` | Live view: the summary cards + the top-N `(bot, host)` table + the SSE tail + the verification and JSONL-writer panels. |
| `/logs/bots/history` | The day's JSONL, filtered and paginated. |
| `/logs/bots/stats` | The day's rollup: per bot and per URL — hits, unique URLs, last status. |
| `/api/logs/bots/stream` | SSE: the ring-buffer replay first, then live rows. Admin-only (401 otherwise). |
| `/api/logs/bots/summary` | HTML fragment: the summary region — the cards, the saturation banner and the top-N table — re-rendered from the current snapshot. Admin-only (no session ⇒ redirected to `/login`). |

### The summary region refreshes itself

The three summary cards and the top-N table on `/logs/bots` are **not** a
load-time snapshot. The counters behind them move while the page is open —
`BotStats::record` runs on every verified crawler request — so on a busy
gateway the numbers the operator reads drift away from the truth within
minutes. The page therefore polls `GET /api/logs/bots/summary` every 30
seconds and swaps the region's `innerHTML`.

The region is everything the counters live in: the three cards, the
**saturation banner** and the top-N table. The banner belongs to it —
it reports the records the capped pair table dropped, and that counter
moves too — so the fragment carries it and the page and the fragment
keep showing the same thing.

Five rules make that safe:

- **The region is one partial.** The page and the endpoint render the same
  `views/bots/_summary.html`, so the polled fragment is byte-identical to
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
it replaces, and the counters keep their meaning: `total_records` is still
the process-lifetime total.

The "Last seen" column is filled in by the browser — the timestamp is
rendered in the operator's local time — so the page re-paints it after
every swap; the server-rendered cell keeps the raw timestamp in
`data-last-seen`. The table's horizontal scroll lives *inside* the swapped
region, so the page restores the scroll offset after the swap too: without
it, an operator reading the "Host" column on a narrow screen would be
thrown back to the left edge every 30 seconds.

The **verification panel** and the **JSONL-writer panel** next to it are
**not** polled: they follow the knownbots address-list refresh cycle and
the writer task, not the traffic. They stay server-rendered.

## Failure modes

| Failure | Behaviour |
| ------- | --------- |
| The knownbots verifier cannot be built | `App::new` fails with a configuration error — the verifier is mandatory (issue #117). Only a malformed or incomplete **embedded** config gets here; a malformed operator override is skipped and reported (see [Knownbots verification health](#knownbots-verification-health)). |
| `verify_bot` returns `None` (unknown / forged / pending RDNS) | Skip the bot fan-out. The generic access log still fires. |
| `BotLogWriter::enqueue` queue full (10 000 entries backlogged) | Drop oldest entry, `log::warn!` once. The ring buffer + stats still receive the current entry; only the JSONL write is best-effort. |
| The writer task panics | The supervisor restarts it after a 100 ms backoff — the same `Arc`, so the queue the writer had not drained yet is still there, and the day's file is appended to as before. (A batch that was already being written when the panic hit is lost: it had left the queue and had not reached the disk.) The panic and the restart counter are logged; the `/logs/bots` panel shows "Restarted N time(s)". |
| The writer task panics again after 5 restarts | The supervisor gives up: the JSONL side channel is dead until the gateway restarts. One `error!` line says so, and the `/logs/bots` panel shows "Stopped: automatic repair failed after 5 restart(s)" — the count is the repair attempts that failed, not every restart since the process started. The request path is untouched — a side-channel failure never reaches the forwarding decision. |
| `tokio::fs::OpenOptions::open` fails on first write | `log::warn!` and drop the batch. The generic access log keeps working. Retry on the next batch. |
| Disk fills mid-day | `write_all` returns `Err`; `log::warn!`; current batch is dropped. Next `drain_and_write` retries. |
| Process crash mid-write | At most 5 s of rows lost — the fdatasync interval. JSONL's "one line per request" format means a partial line at EOF is silently skipped by `jq` / DuckDB on recovery. |
| Official IP list refresh fails on a cold install | URL-based bots stay unverified until retry backoff succeeds (5s → 5min). Prior non-empty `ips.txt` is never wiped by an empty/failed refresh. |

## Operator workflow

```bash
# How many Googlebot hits today?
grep '"bot_name":"googlebot"' logs/bots/bot-$(date -u +%Y-%m-%d).jsonl | wc -l

# What did Baiduspider crawl most on our blog?
grep '"bot_name":"baiduspider"' logs/bots/bot-*.jsonl \
  | jq -r '.host + .path' \
  | sort | uniq -c | sort -rn | head 20

# Which 5xx responses are bots hitting?
jq -c 'select(.status >= 500)' logs/bots/bot-*.jsonl \
  | jq -r '"\(.bot_name)\t\(.host)\(.path)\t\(.status)"' \
  | sort | uniq -c

# Hourly breakdown by category (DuckDB):
duckdb -c "
  SELECT date_trunc('hour', ts::timestamp) AS hr,
         bot_category,
         COUNT(*) AS hits,
         AVG(duration_ms) AS avg_ms
  FROM read_json_auto('logs/bots/bot-*.jsonl')
  WHERE ts > now() - interval '7 days'
  GROUP BY ALL ORDER BY hr DESC, hits DESC
"
```

## Stage plan

- **stage-1 (this commit)** — core engine, unit-tested. Files: `bot.rs`,
  `bot_log.rs`, `bot_stats.rs`, `events.rs` (add `user_agent`), `config.rs`
  (add `BotLogConfig`), `app.rs` (5 new fields + side-channel),
  `proxy.rs` (the `User-Agent` capture — since issue #224 read in place
  instead of copied into the per-request context), `main.rs` (shutdown
  hook), `ngx.yml` (`log.bot` block), `docs/configuration.md` + this file.
- **stage-2** — UI: SSE handler for `/api/logs/bots/stream` +
  `/logs/bots` admin page + nav link.
- **stage-3** — Historical view. Read-only side of the JSONL
  archive:
  - `pangolin-core::bot_log` — `BotHistoryQuery` / `BotHistoryPage`
    / `list_dates` / `file_size_for` / `query_history` (read-only,
    zero new deps). `BotLogEntry.bot_name` / `bot_vendor` are
    `Cow<'static, str>` so JSONL round-trips through `Deserialize`.
    The hot path owns the strings (`Cow::Owned`) because display
    names come from the knownbots YAML, not a `'static` table.
  - `admin/templates/pages/logs_bots_history.html` — full page
    with sub-nav (Live / History / Stats), date sidebar, filter
    form, result region.
  - `admin/templates/views/bots/_history_result.html` —
    detail table included by the history page. Filters, the date
    sidebar, and pagination are full-page GETs to
    `/logs/bots/history`, so the sidebar highlight and the
    selected host stay in the same response.
  - `admin/src/templates/logs.rs` — `BotLogsHistoryTemplate`,
    `BotLogsStatsTemplate`, `BotHistoryFilter`, and
    `BotHistorySummary` (carries pre-computed `prev_url` /
    `next_url` so the template doesn't need to construct query
    strings — askama method calls can't take additional args).
    Date sidebar hrefs are `BotHistoryDateLink`s built in the
    route for the same reason.
  - `admin/src/routes/logs.rs` — `render_bots_history` renders
    the detail list. `render_bots_stats` renders the separate
    `/logs/bots/stats` page: the sidebar picks one UTC file, and
    that file starts at a host picker. A host opens one day's
    crawl summary for that host: Googlebot (or the busiest bot),
    404/301/5xx path counts, `/robots.txt` and `/sitemap.xml`,
    then bots and paths. Non-200 paths and those two crawl files
    stay above the healthy path list. Opening a bot lists that
    bot's paths, non-200 first. Opening a path lists the bots
    that hit it, with hits counted on that path only. Other
    files are not scanned. `?view=stats` on the history URL
    redirects there. Both hop to `tokio::task::spawn_blocking`
    for the JSONL read so the runtime stays responsive on busy
    days.
  - `admin/src/lib.rs` — register `GET /logs/bots/history` and
    `GET /logs/bots/stats`.
- **later, separate PRs** — reverse-DNS validation, optional
  `extra_user_agent_patterns` config knob.

## Test coverage

| Layer | Where | What's pinned |
| ----- | ----- | ------------- |
| Unit | `bot::tests::*` | All 5 categories detected, case-insensitive, more-specific patterns shadow generic ones, no duplicate needles, every category has at least one rule |
| Unit | `bot_log::tests::*` | Ring-buffer eviction, `from_access_log` field copy, JSONL wire format (flat, snake_case, `referer` present only when the request carried one and omitted otherwise), `from_access_log` inheriting the access entry's `referer` verbatim (issue #228), `drain_and_write` appends the full batch, daily rotation closes yesterday and opens today, a burst of rows becoming **one** batch (the coalescing window) and a batch costing no disk barrier while the shutdown fdatasyncs once (issue #336). **Stage-3** additions: `list_dates` filters non-matching files + sorts newest-first, `file_size_for` missing → 0, `query_history` paginates newest-first + applies every filter dimension + skips corrupt lines + reports file bytes, display helpers (`timestamp_local` / `status_class` / `category_class` / `duration_ms_human`) match the live-tail page's JS formatters |
| Unit | `bot_stats::tests::*` | Per-(bot, host) keying, hit count aggregation, top-N sort order (`hits` desc → `host` asc → `bot_name` asc) and its tie-break, the summary describing the whole table rather than the returned rows, the cap dropping rows and counting the drops, `last_seen` updates |
| Unit | `app::tests::*` (new stage-1 block) | Googlebot entry reaches all four sinks; non-bot UA touches none of them; missing UA short-circuits; the side-channel is always on (issue #117); multi-bot stats aggregation |
| Unit | `admin::routes::logs::tests::*` (stage-3) | `parse_history_params` round-trips every filter, drops invalid status, decodes URL escapes, ignores unknown keys; `build_history_url` preserves all filters + omits empty ones; `render_bots_history` renders filter values back into the form + only matched rows in the table; date sidebar and pagination are full-page `/logs/bots/history` links (no HTMX fragment); `BotHistorySummary` row range + `file_size_human` bucketing |
| Unit | `knownbots::model::registry::tests::*` (in the crate's own repository, issue #136) | A malformed operator override is skipped + reported (path + reason) and the rest of the registry still loads; a malformed **or incomplete** **embedded** config stays fatal, and every shipped embedded config is complete; `refresh_status()` derives `Ready` / `Cold` / `Failed`; `rdns_overflow()` counts the dropped reverse-DNS lookups |
| Unit | `knownbots::model::registry::tests::embedded_bot_configs_satisfy_the_contract` (in the crate's own repository, issue #137) | The embedded bot configs satisfy the seven-rule contract — unique + non-empty `name`, non-empty `ua`, a known parser for every URL-backed bot, a usable domain list for every RDNS bot, valid `custom:` CIDRs, every `conf.d/` file compiled into `EMBEDDED_CONFIGS`, and a `category` every definition states and its `kind` allows. Offline; reports every violation in one message. `domain_usability_mirrors_the_ptr_comparison` pins the domain check against the PTR comparison it stands in for. See [`knownbots.md`](./knownbots.md) |
| Unit | `pangolin_core::bot::tests::*` (issue #136) | `verification_health()` maps a seeded `RefreshFailure::Unreachable` to `Failed` + `Unreachable`, counts cold / ready bots, carries the config errors, and returns an empty (unavailable) health for `None`; a failed bot with a loaded prefix set still verifies and the panel row says how many prefixes are still in use; the five wire labels of the crate's vocabulary are unchanged and every one of them serializes to its snake_case label, the badge class of every bucket is pinned exactly, and a bucket the crate gains later falls into the neutral style (issue #230); an operator definition that names no `category` never reaches the registry and is reported (issue #230); `not_ready_count()` counts the cold and the failed bots, ignores the ready ones and the config errors, equals `problem_bots().len()`, and still counts a failed bot that holds its cached prefix set (issue #158) |
| Unit | `pangolin_integration_tests::bot_category` (issue #230) | The bucket of every crawler of the registry is the one the JSONL rows carry — including the ad-quality crawlers in `ads_bot`, the one bucket the crate's own contract test cannot pin (`Monitor` allows two); the badge class of a category is the same in the Rust table and in the live-tail page's JavaScript, and the two neutral fallbacks agree |
| Unit | `pangolin_integration_tests::knownbots_dependency` (issue #146) | The in-tree copy of the crate is gone and is not a workspace member; `pangolin-core` depends on the published crate from the registry (not a path), with the `full` feature enabled; the lockfile resolves `knownbots 0.4.0` from crates.io |
| Unit | `admin::routes::logs::tests::*` (issue #136) | The `/logs/bots` page renders the verification panel with its three counts; a failed bot shows its kind + message; a config error shows its path + reason; a healthy bot is not listed; `All IP lists loaded` when nothing needs attention; the `RDNS lookups dropped` line only when the count is non-zero |
| Unit | `admin::routes::logs::tests::*` (issue #158) | The panel header badges the bot address lists that are not ready — `data-not-ready="<count>"`, the count itself and the "may fail closed" tooltip; a failed bot that still holds its cached prefix set is counted too, and the row still reports the cached prefixes; the badge is absent when every list is loaded, when no verifier is attached, and when only an operator config file is broken |
| Unit | `supervisor::tests::*` (issue #219) | A panicked task is restarted — the panic surfaces as a `JoinError` and the supervisor survives it; a task that always panics spends the budget after five restarts and leaves the side channel dead (`gave_up`), with the window's restart count published for the panel; a stable run resets the rolling window; a shutdown stops the supervisor from restarting; a clean exit is not restarted; an aborted supervisor takes the writer task with it |
| Unit | `app::tests::*` (issue #219) | The writer health reports a running writer, and an unavailable one when the referer log is disabled; the graceful shutdown stops the supervisor; a writer that panicked keeps writing the day's file after the restart, and the panel sees the restart |
| Unit | `admin::routes::logs::tests::*` (issue #219) | The `/logs/bots` and `/logs/referers` pages show the writer's state — "Running" while it is alive, "Stopped: automatic repair failed after N restart(s)" once the budget is spent, and the "Queue was full; dropped N entry(s)" line when the hot path had to drop rows |
| Unit | `admin::routes::logs::tests::*` (issue #225) | The polled summary fragment reflects the hits recorded **after** the page was rendered — the page and the fragment cannot show two different truths; the page embeds the fragment verbatim (byte-identical markup) and carries the polling attributes (`hx-get` / `hx-trigger="every 30s"` / `hx-swap="innerHTML"`); the fragment is served `Cache-Control: no-store` and marks its own response, so the page can refuse to swap anything else in; the page repaints the "Last seen" column and restores the table's horizontal scroll after every swap |
| Unit | `bot_stats::tests::*` (issue #225) | `snapshot_top_n` returns the head of the full snapshot — the same rows in the same order — with the summary of the whole table; the row order is total, so a re-read after the table changed does not reshuffle the rows the hit count and the host cannot separate |
| e2e | `admin_ui_bots_summary_endpoint_serves_the_polled_fragment` (issue #225) | A signed-in operator gets the three summary cards from `GET /api/logs/bots/summary`; an unauthenticated request is redirected to `/login` and never sees the fragment |
| Unit | `topn::tests::*` (issue #221) | The bounded collector keeps the best `limit` items of a stream, keeps nothing when the limit is zero, and hands them back best first |
| Unit | `log_broadcast::tests::*` (issue #335) | A send without a subscriber never reaches the channel — the request path does not take the channel's lock while nobody listens; a subscriber receives the entry; the subscriber count follows the live subscriptions, and the send is skipped again once the last one is dropped |
| Unit | `app::tests::*` (issue #335) | The bot fan-out shares one allocation: the ring buffer, the writer queue and the live channel carry the same `Arc<BotLogEntry>` |
| Unit | `admin::routes::logs::tests::*` (issue #221) | The `/logs/bots` and `/logs/referers` pages show the saturation banner when the pair table dropped records — with the dropped count and the cap — and no banner when it did not; the bot page shows it for a table that really hit its cap |
