# Edge cache

The `pangolin-ngx` edge cache stores frequently requested static assets
in memory or on disk. Pingora 0.9.1's cache engine (`pingora-cache`)
handles the state machine, `Cache-Control` parsing, request coalescing,
conditional requests, and stale windows. This document describes which
responses Pangolin caches and how it chooses a storage tier.

## Goals

- A static asset that is requested twice is served from the cache the
  second time — the origin does not see the second request.
- Cache only frequently requested files to avoid unnecessary writes and
  evictions.
- Prefer small files to make better use of cache capacity.
- A cache read or write failure does not fail the request; requests the
  cache cannot serve go to the upstream backend.
- The operator sees what the cache holds and can drop one entry, one
  path or one site of it — from the admin UI, with a session.

## Non-goals

- Exposing the catalog, the invalidation or the counters on
  `/api/v1/` — the dashboard-facing API is a published contract, and
  extending it is a change of its own.
- Per-site cache policies (a database table, an admin page, an
  `/api/v1/` endpoint).
- Varying on the origin's own `Vary` declaration.
- A shared cache backend (Redis, Memcached) across nodes.
- A third tier below the disk tier.

## The contract

> **The response of a static asset that the cache serves is the same
> for every visitor.**

The cache stores one response per path and encoding. That response
must not depend on the client:

- a request that carries a `Cookie` or an `Authorization` header
  **bypasses** the cache — it is not stored and not served from it;
- the cache does not vary on anything but the encoding;
- `cache.types` must list only extensions served without personalization.

If an allowed extension serves a personalized response, the cache can
serve that response to another client.

## What is cacheable

A response is stored when **all** of these hold:

| Condition | Why |
| --- | --- |
| the request is a `GET` | a `HEAD` has no body, and the other methods change the origin's state |
| the response is a `200` | a `206` is a slice of something else, a `101` is an upgrade, an error is not an asset |
| the response has no `Set-Cookie` | a response that sets a cookie is per-visitor by definition |
| the response is not an event stream | `text/event-stream` never ends; caching it would pin the connection open |
| the path's extension is on `cache.types` | the whitelist is the guard the contract rests on |
| the response is not `Cache-Control: no-store` or `private` | the origin says so itself |

The checks run in the *request* hook (the method, the extension, the
cookie and the authorization header) and in the *response* hook
(everything else). A request the cache will not serve never reaches
the cache at all: the engine's cache stays disabled and the request
path pays nothing for it.

`cache.types` defaults to the extension list the rate limiter already
uses (`pangolin_core::static_asset::STATIC_ASSET_EXTENSIONS`) — one
list, two readers, so the two classifications cannot drift apart.

## The cacheability predictor

A key whose response is **not** cacheable — a `Set-Cookie`, a
non-`200`, a `no-store` — is a key the cache will never hold. The
engine's own **predictor** remembers those keys, and the next
request for them **bypasses the cache**: it does not look the key
up, and — the point of it — it does not take the cache lock.

Without the predictor, every wave of requests for such a key takes
the lock: one request writes, the others wait for it, the writer
finds the response uncacheable, gives the lock up, and the waiters
fetch from the origin themselves. Their latency is the origin's
latency **twice** — once waiting, once fetching. With the predictor
the second wave skips the lock altogether, and every request pays the
origin's latency once.

The predictor is pingora's own
(`pingora::cache::predictor::Predictor`), 16 shards of 1024 keys —
16384 keys are remembered. It remembers a key by its **primary**
key, so one uncacheable encoding variant bypasses the other variants
of the same path as well.

**What it remembers.** The engine calls the predictor when a response
turns out to be uncacheable, and the reasons the gateway produces are
all remembered:

| The response | The reason |
| --- | --- |
| not a `200` | `OriginNotCache` |
| `no-store` or `private` | `OriginNotCache` |
| a `Set-Cookie` | `Custom("set-cookie")` |
| an event stream | `Custom("event-stream")` |

**What it does not remember.**

- *A key that is not hot enough.* The hotness threshold defers the
  storing of an entry; a deferred key is not an uncacheable key, and
  the predictor does not treat it as one.
- *A failing origin.* A `5xx` is served through the revalidation
  path, which does not go through the cacheability decision — so a
  stale entry is still served when the origin fails, exactly as
  [Freshness](#freshness) says.

**When it forgets.** A bypassed request that gets a cacheable
response removes the key from the predictor, and the key is cached
again from the next request on. The predictor is a hint, not a
verdict: it heals itself.

A bypassed request is a miss, not a hit — the `X-Cache` header says
`MISS`, as it always did.

## The cache key

The primary key of an entry is:

```
scheme + normalized host + path
```

- **scheme** — the request's scheme. The gateway terminates TLS
  itself, so the scheme of a downstream request is not in its URI:
  every request that arrives is keyed as `http`. That is what the
  rest of the gateway does too — an `https` request and an `http`
  request for the same path are forwarded to the origin the same way
  (`X-Forwarded-Proto: http`), so they are the same request as far
  as the origin is concerned, and one cache entry is the right
  answer.
- **normalized host** — the `Host` header, lower-cased and without
  its port (`pangolin_core::normalize::normalize_host`), so it lives
  in the same key space as the routing index.
- **path** — the path **without the query string**.

The components are length-prefixed before they are hashed, so
`ab` + `c` and `a` + `bc` cannot collide.

### The query string is not part of the key

`/app.css?v=1` and `/app.css?v=2` are the same asset, and the cache
stores one entry for the path.

**What that costs.** A version bump that only changes the query
string — `?v=2` — is invisible to the cache: the entry that holds
`?v=1`'s answer keeps being served until it goes stale. The
mitigations, in the order they are worth reaching for:

1. **Change the path.** `/app.v2.css` is a different key, and the
   old entry ages out on its own. This is what the whitelist makes
   safe: the two paths are two static assets, and the origin serves
   both.
2. **Let it expire.** The entry's freshness is the origin's
   `max-age` (capped by `cache.ttl`), so a stale answer is a
   `max-age` away.
3. **Invalidate the path.** The admin's cache page drops the
   entry of `/app.css`, and the next request goes to the origin —
   see [Invalidation](#invalidation).

**What it buys.** A file that is requested with a changing query
string — a signed URL, a cache-buster that changes every build —
occupies one entry instead of one per variant.

### The variance

The cache varies on the request's `Accept-Encoding` and on nothing
else. The origin's own `Vary` declaration takes no part in it: the
cache serves the static-asset whitelist, whose responses are the same
for every visitor, so the only difference a client can provoke is the
encoding.

A request without an `Accept-Encoding` header is its own variant, so
a client that sends no encoding never reads the entry of a client
that sends `gzip`.

## Hotness

A key is stored only once it has been asked for often enough —
nginx's `proxy_cache_min_uses`. `cache.min_uses` is that number; the
default is 2, so the **second** request for a key is the one that
stores it.

The count of observations **decays**: a file that was hot last week
and is asked for once today is not hot today. The decay is
exponential with a half-life of `cache.hot_half_life_secs` (an hour
by default) and is computed when the key is observed — there is no
background sweeper.

```
count ← round(count × 0.5^(idle / half_life)) + 1
```

The rounding is to the **nearest** count, and that is the whole
subtlety: rounding up would pin the count at one (the count of a key
that was once hot would never fall below the threshold again), and
rounding down would kill a count of one on any idle at all (the
second request for a key would never reach the threshold, and
nothing would ever be stored).

The counter table is sharded and bounded, so a crawler walking a
million distinct paths cannot make the gateway hold a million
counters.

## Freshness

| The origin says | The entry is fresh until |
| --- | --- |
| `Cache-Control: no-cache` | the moment it lands — it is stored, and every read revalidates it |
| `s-maxage` or `max-age` | now + that value, **capped** by `cache.ttl` |
| nothing | now + `cache.ttl` |

`stale-while-revalidate` and `stale-if-error` are carried into the
metadata as the origin wrote them: they say how long the origin is
willing to be wrong, which is not the gateway's call to shorten.

A read that finds a stale entry revalidates it with a conditional
request (`If-None-Match` / `If-Modified-Since`), so a `304` from the
origin costs the origin nothing but the headers. When the origin
**fails** and the entry is inside its `stale-if-error` window, the
cached body is served instead — the answer is stale, but it is an
answer.

## The two tiers

pingora's engine has **one** storage slot, so the two tiers live
inside one implementation.

### The memory tier

The tier is split into **size classes** — 16 KiB, 64 KiB, 256 KiB and
`cache.memory_max_object_size` (1 MiB by default). The tier as a
whole is capped at `cache.memory_size` (64 MiB by default).

**One map, one lock.** The tier holds a single map from a key's
digest to its entry, and the size classes live behind it as one
**CLOCK ring** each — a ring whose slots hold the entries of that
class. A hit is one hash lookup under a **read** lock: the readers of
a hot asset never wait for each other. An insert, an eviction, a purge
and a clear take the **write** lock, so a hit waits for the writer
that is running — and for nothing else. The disk write of an entry the
tier drops happens outside the lock: a slow disk must not stall the
requests being served from RAM.

The tier's counters are changed under the same write lock as the map
they describe, so the occupancy and the tier's content cannot drift
apart (issue #260).

**The body is not copied.** The tier keeps the body as one shared
buffer, and a hit hands out a **view** of it: the bytes the client
receives are the bytes the tier holds. The body is copied on its way
in — the origin's chunks are accumulated into one buffer — and never
on the way out.

**The eviction is approximate.** When the cap is reached, the
**largest** class is drained first: a small file earns its bytes back
far more often than a large one, so the large one is the first to go.
That rule is exact.

*Within* a class it is not. The class is a **CLOCK ring** — the
second-chance algorithm. A hit sets a reference bit on the entry it
**serves**; the eviction scans the ring, and an entry whose bit is set
is given a second chance (the bit is cleared and the scan moves on).
The first entry with a clear bit is the one that goes. A hot entry
therefore survives an eviction that a strict least-recently-used order
would have dropped it in. The price is an approximation: two entries
that were used at about the same time can be evicted in either order.

The approximation is what makes the hit cheap. A strict LRU rewrites
the entry's place in the order on every hit, and that rewrite needs
the **write** lock — the very thing the hit path is trying to avoid.
The reference bit is a flag on the entry itself, so a hit touches no
shared structure.

The **metadata** is deserialized on every hit, and it is not cached
alongside the body: pingora's `CacheMeta` cannot be cloned, so a
cached copy could not carry the provenance and the update time of the
entry it stands for — the two fields the engine reads to decide
whether a variant is still valid and how old the answer is.

An object bigger than `cache.memory_max_object_size` does not enter
the memory tier at all: it goes straight to the disk tier.

### The disk tier

The disk tier is the overflow: the objects that do not fit in memory
and the ones the memory tier drops. It lives under `cache.dir` and is
capped at `cache.disk_size` (1 GiB by default). When it is full, the
**biggest** files go first, and the oldest within the same size.

The tier **survives a restart**. An entry carries its freshness, so
a read after the restart finds a stale entry and revalidates it — a
disk hit is never served as fresh without the origin's word.

#### The layout of an entry

An entry is **two files**, both under
`<cache.dir>/<first two hex digits>/`:

| File | What it holds |
| --- | --- |
| `<digest>.body` | the body, written once and never changed |
| `<digest>.meta` | a 42-byte header, the label and the serialized metadata |

The digest is derived from the cache key alone: no user input
reaches a path, so there is no path-traversal surface.

The `.meta` header is the magic `PGLN` (4 bytes), the version (u8),
the flags (u8), the length of the label (u32), the length of the body
(u64), the creation time (u64), the fresh-until time (u64), the
length of the internal metadata (u32) and the length of the header
metadata (u32) — 42 bytes in all — followed by the label and the two
serialized metadata blocks.

The body length is in the header so that a reader knows the size of
the body **before** it opens the `.body` file: that is what makes a
range request answerable from the disk tier.

**The label is the first thing after the header.** The label is the
entry's own address — the host, the path and the encoding it was
stored for — and the three components are length-prefixed inside the
label block, so no separator can be ambiguous. The label is there
because an entry that does not carry its own address cannot be
listed, and the disk tier is the tier that survives a restart
(issue #418).

**The creation time and the fresh-until time sit next to it**, for the
same reason: they are the two fields the operator reads, and keeping
them in the header means the startup sweep reads a **bounded
prefix** — the fixed header and the label — and never parses
pingora's blocks.

**The body is written first, the metadata second, and the index
last.** A reader therefore never sees half an entry: the metadata
that names the body appears only after the body is complete. A
process that is killed in the middle leaves a `.tmp` file — or a
`.body` without a `.meta` — and the startup sweep removes both.

#### The sweep at startup

The sweep is what makes an interrupted write and a format change
harmless:

| What the sweep finds | What it does |
| --- | --- |
| a `.tmp` file | deletes it — the leftover of a write that was killed |
| a `.bin` file | deletes it — the **old** format (issue #334) |
| a `.meta` without a `.body` | deletes it — the body never landed |
| a `.body` without a `.meta` | deletes it — the metadata never landed |
| a `.meta` of a **previous format** | deletes it and its body — the entry has no address (issue #418) |
| a `.meta` **and** a `.body` | adopts the pair and indexes it |

The old format held the metadata and the body in one `<digest>.bin`
file. It is **discarded, not read**: the upgrade starts with a cold
disk cache, and no request is answered from a file the gateway does
not understand.

The format before the label carried the magic `PGLM` and no address.
Its entries are discarded the same way: the sweep reads the first
four bytes of every `.meta` file, and a magic other than `PGLN`
means the pair belongs to a format this gateway does not understand.
The disk cache starts cold on the upgrade — the same precedent as the
change from the `.bin` format.

#### The disk tier's I/O runs on the blocking pool

**Every** disk operation — the read, the write, the delete — runs on
the blocking pool. The cache is a data-plane component: it takes part
in the forwarding decision, so a slow disk must not stall the pingora
worker that is serving the other requests. The memory tier's write
takes the body as it is and stays on the request's thread.

A key the disk tier does not hold is answered from the index, so the
common case — a miss in both tiers — never leaves the request's
thread. A purge asks the index first (no I/O at all) and only then
deletes the files.

A key the disk tier does not hold is answered from the index, so the
common case — a miss in both tiers — never leaves the request's
thread. A purge asks the index first (no I/O at all) and only then
deletes the files.

#### A big body is read in pieces

An object bigger than `cache.memory_max_object_size` (1 MiB by
default) never enters the memory tier, so it is served straight from
the disk. The body is then read in **256 KiB chunks**: the request
that serves it does not hold the whole object in memory, and the
first chunk reaches the client while the rest is still being read.
The length is known (it is in the `.meta` header), so a range
request is answered from the disk tier as it is from memory.

#### A revalidation rewrites the metadata only

A revalidation (the `304` of a conditional request) changes the
metadata and nothing else, so it rewrites **the `.meta` file alone**
— the body is not read and not written. The write is still atomic
(a temporary file that is renamed into place), so a reader never sees
a half-written metadata.

#### The spill is a background write

The memory tier drops the objects it cannot hold, and those objects
go to the disk tier. That write is **not** on the request's path: the
hit that emptied the memory tier is answered immediately, and the
spill is written in the background.

Two gates bound the background writes:

- the **write gate** (4 permits) — how many disk writes may run at
  the same time. A spill waits for a permit **in the background**,
  never on the request's thread;
- the **slot gate** (16 permits) — how many spills may be waiting to
  be written. The request path takes a slot with a non-blocking
  acquire; when there is none, **the spill is dropped** and logged.

A dropped spill costs one more miss later — the object is fetched
from the origin again. It never fails a request, and it is not
counted: `CacheStats` is a published contract and does not grow a
counter for it.

A **removal** that lands while a spill waits wins: the spill skips
the object the operator removed, so it does not come back from the
background — and the spills of the **other** objects go through, so
one deletion does not cost the cache a thousand objects. A **clear**
drops every queued spill: every object is gone, so every spill is
stale.

#### The index is touched at most once a second

The disk tier's eviction order breaks a tie between two files of the
same size by when they were last used. A read updates that stamp —
but a hot key is read many times a second, and every one of them
would take the index's write lock. The stamp is therefore written at
most **once a second** per key: the reader checks the timestamp under
the read lock and only takes the write lock when the stamp is old
enough. The order of the evictions is unchanged; its precision is one
second.

### Atomicity and self-healing

- A write goes to a temporary file that is **renamed** into place. A
  reader never sees a half-written entry, and a process that is
  killed mid-write leaves a temporary file — never a broken entry.
  The leftovers are swept at startup.
- An entry whose metadata cannot be read is **deleted** and treated
  as a miss: a format change must not stop the gateway from starting.
- A disk write that fails (a full disk, a read-only directory) loses
  the entry and nothing else. The request is answered from the origin
  and the client sees no `5xx`.

## The catalog

The cache is a black box to the operator without a catalog: the
counters say *how much* is cached, not *what*.

A **cached object** is one stored response, identified by the
**label** it carries: the normalized host, the path without the query
string, and the encoding the response was stored for (the empty
string when the request carried no `Accept-Encoding`). The label is
the entry's own address.

The label travels with the entry. The proxy's `cache_key_callback`
already holds the host and the path, and it reads the request's
`Accept-Encoding` — the same header the variance is computed from —
so it puts the label into the cache key's **extensions**, and the
storage reads it back where the key is already at hand. The label is
**not** parsed back out of the key's framed bytes: that would copy
the key's encoding rule into a second place, and the two could drift.

Without the label a listing could not be built: the memory tier's
index was `HashMap<u128, Arc<MemoryEntry>>` and carried no address,
the disk tier's index rows carried only a size and a last-used
stamp, and the metadata file held pingora's own blocks — never the
request's host and path.

### The catalog is merged across the two tiers

Both tiers keep their own index, keyed by digest. The catalog
**merges** them: one row per cached object, with the tiers marked and
the two tiers' hit counts summed. The operator thinks in objects
("this URL"), not in tiers.

A row carries the digest, the label, whether the object is in the
memory tier, whether it is on the disk, whether it occupies its
path's **primary slot**, its size, when it was created, when it stays
fresh until, when it was last used, and its hit count.

**The size is the object's own size — the body.** The disk tier's
metadata file is the tier's overhead, not the object's, so a row
shows what the object weighs and not what the cache spends on it. An
object that sits in both tiers has **one** size, not two: the larger
of the two tiers' body sizes. The tiers' occupancy — what the budget
and the eviction order count — is a different number, and that is the
one the dashboard's card shows.

**The hit count never goes down.** A tier's counter is **added** to
the one the object already had, so an object that is served from
memory, spilled to the disk and served again keeps its count. The
count travels with the object: the disk tier's row is seeded with the
count the memory tier had when the object was spilled, and the two
tiers' counts are summed in the row.

**The creation time is the earliest, the freshness the latest.** The
object was created when its **first** copy was stored, and it stays
fresh until the **last** copy says: a revalidation moves the
freshness forward without moving the creation time.

The **primary slot** is the entry stored under the path's primary
digest — the first variant stored for that path. The other encodings
live under the combined digest `Blake2b(primary‖variance)`. The
engine tells the two apart by the variance the key carries, and the
storage remembers the answer in the entry and in the metadata file.

### The catalog is a snapshot

The catalog is read **without blocking the data path**: the scan
holds the tiers' read lock only, no disk I/O runs while a tier lock
is held, and no entry's string is copied while the lock is held. The
label is behind a shared pointer, so the snapshot clones the pointer
and the text is copied only when the page is built — long after the
lock is gone.

The hit counters are relaxed atomics inside the entries, so a hit
adds one increment and takes no lock. The memory tier's hit path is
therefore exactly as it was: one hash lookup under a read lock, one
atomic increment, and the reference bit.

Only the **page's** rows are built: the merge, the filter and the
sort run on the tiers' own entries, so a cache with a hundred
thousand objects does not cost a hundred thousand allocations to show
the first fifty rows. The admin runs the scan on the **blocking
pool**: the walk is short, but it is a walk over every object, and it
does not belong on an async worker.

### The catalog's filters

The operator filters by a host substring, by a path substring and by
the tier, sorts by the size or by the last use (both descending), and
pages 50 rows at a time. The answer carries the number of matching
objects and their total size — the totals describe the **whole**
filtered set, not the page.

The host and the path filters **ignore the case**: the host is
stored lower-cased, so a filter that did not would answer an empty
table to an object that is there.

## Invalidation

A cached asset that was published again has to take effect at once.
There are two ways to make that happen, and they answer two
different questions.

### The admin's cache page — one entry, one path or one site

The cache page lists the catalog and deletes from it. Three scopes
are available, and they are the three questions an operator asks:

| Scope | What it names | What it removes |
| --- | --- | --- |
| **entry** | the object's digest | that one object |
| **path** | a host and a path | the path's primary slot **and** every one of its variants |
| **site** | a site's name | every cached object whose host belongs to one of the site's domains |

The **path** scope is resolved by label: every object whose (host,
path) matches. That is what makes it reach the variants — a digest of
a single object cannot, because the variants live under the combined
digest.

The **site** scope is resolved with the router's own wildcard rule
(`pangolin_core::index::host_matches_domains`), so a wildcard domain
covers the hosts under it. The admin resolves the site's name to its
domain literals from the live routing index, the way the log pages'
site selector does.

All three go through **one removal path**: it takes the set of
digests, removes each of them from the memory tier and from the disk
tier, remembers the removed digests so a queued spill cannot bring a
removed object back, and republishes the tiers' occupancy. The
deletion is **blocking I/O**, so it runs on the blocking pool, the way
the admin's clear does.

**A scoped removal does not cost the other objects their spills.** The
removal remembers the digests it took out — a bounded set, a few
thousand, far more than the window a queued spill lives in — and a
spill that is waiting skips exactly those objects. The generation is
bumped by the **clear** alone, where every object is gone and every
queued spill is indeed stale. Dropping every queued spill for a
single deleted object would throw away objects that were already
evicted from memory: they would be gone from the cache until the
origin was asked for them again.

An object that is already gone is counted as **missing** and the rest
of the scope is still deleted: a deletion is a count, not an error.
An object that sits in both tiers is counted **once**, with the size
of its body — the tiers' overhead is not the object's size.

### The admin's "clear the cache" — everything

The dashboard carries a cache widget with the cache's counters and a
**clear cache** button; its shape is described in
[docs/admin/ui-ux.md](../admin/ui-ux.md). The button empties the cache:
the memory tier in one go, the disk tier's files one by one. A file that
cannot be deleted is skipped and logged — the rest of the cache is
still emptied, and the request path is not affected. A file that
survived is not served any more (the index no longer knows it), but
it comes back when the process restarts: the startup sweep adopts
every file it finds.

The action goes through the admin's own cookie session and CSRF
check, like every other write the admin UI makes. A request without
a valid token is refused with a `403`, and nothing is cleared.

The counters are **not** reset: they are the cache's history, not
its occupancy. The occupancy they publish *is* reset, because the
tiers are empty afterwards.

### The public listener refuses `PURGE`

**The public `PURGE` is gone.** The public listener answers `405`
to a `PURGE` request for **every** path, and the request never
reaches the origin. The answer carries an `Allow` header — the
methods the listener does serve — because RFC 9110 asks for one on a
`405`.

> **Breaking change (issue #418).** The unauthenticated
> `PURGE /path` on the public listener no longer exists. It is
> replaced by the admin's cache page, which deletes one entry, one
> path or one site.
>
> **What an operator's script has to change.** A script that purged
> a path with `curl -X PURGE https://example.com/app.css` now gets a
> `405` and an empty cache. It has to go through the admin UI
> instead: sign in at `admin.addr`, open `/cache`, and use the
> "delete path" action — or post to `POST /cache/purge` with the
> session's cookie and its `_csrf` token, and `scope=path`, the
> host and the path.
>
> **Why.** The cache has no clearing entry point that does not
> require an admin session any more. A session cookie is host-only
> and `SameSite=Strict`, so it cannot authenticate a request on the
> public listener in practice — which is why the replacement is the
> admin UI and not a cookie on the public listener.

The refusal comes **before** the site lookup: the answer does not
depend on the cache being enabled, does not consume a site's
rate-limit budget, and never reaches the origin. The site's traffic
counters do not move either, and the access-log row carries no site,
like a request for an unknown host.

### What is not here

- **Per-site cache policies.** The site scope removes the cached
  objects of a site; it does not configure how a site is cached. A
  policy is a database table, an admin page and an `/api/v1/`
  endpoint of its own.
- **A published API.** Neither the catalog nor the counters are on
  `/api/v1/`: that API is a contract with the dashboard, and
  extending it is a change of its own.

## Observability

A response the cache had a hand in carries:

- `X-Cache: HIT` — the body came from the cache and the origin was
  not contacted.
- `X-Cache: MISS` — the origin was asked.
- `Age` — how long ago the entry was stored (pingora's own header).

The `X-Cache` header is written **only** for the requests the cache
was wired up for, so the responses the cache never saw stay
untouched.

The **access log** carries the same fact as `cache_hit` — the
operator sees which requests the cache answered, not just the client
that asked. See [access-log.md](./access-log.md).

The **traffic stats** carry it as a route: a request the cache
answered never reached a backend, so it is counted under the cache
route and not under the direct or the tunnelled one. See
[traffic.md](./traffic.md).

### The counters

The cache keeps its own counters (hits, misses, stores, deferrals,
errors, evictions and the two tiers' occupancy). They are relaxed
atomics — no lock, no allocation, no error path — so they can never
slow a request down or fail one.

They are **process-local** and reset when the process restarts. A
gateway that runs without a cache answers with zeros, so the reader
does not have to know whether the cache exists.

The dashboard's cache widget reads them live: the counters are read as
they are, with no publishing thread and no snapshot to wait for. It
is polled every two seconds, like the other live panels of the
dashboard.

## Where the cache sits in the request

```
request_filter        a PURGE is refused here, before the site lookup
        │             site lookup, rate limit, origin protection
        ▼
proxy_cache
   request_cache_filter   the cache is enabled for the eligible requests
   cache_key_callback     scheme + host + path, and the label
   predictor              a key remembered as uncacheable bypasses the cache
   cache_lookup           memory tier, then disk tier
   admission              the hotness threshold
        │
        ▼
proxy_to_upstream       the origin, for a miss
```

Site lookup, rate limiting, and origin protection run **before**
the cache, so a cache hit goes through the same three gates as a miss
does. That is the same order the gateway has always had, and it is
what an operator expects: the cache does not become a way around the
rate limiter.

A `PURGE` does not reach any of them: it is refused in
`request_filter`, before the site lookup. The answer is a `405` and
a short plain text that names the admin endpoint that does the job —
the request never reaches the origin, and it never consumes a site's
rate-limit budget.

## Configuration

See [the configuration reference](../configuration.md#cache--the-edge-cache-for-static-assets)
for the keys and their defaults.

## The files

| File | What it holds |
| --- | --- |
| `crates/ngx/src/cache/mod.rs` | the runtime handle, the extension whitelist and the `CacheAdmin` bridge |
| `crates/ngx/src/cache/storage.rs` | the two tiers and the `Storage` implementation |
| `crates/ngx/src/cache/admission.rs` | the hotness threshold and its decay |
| `crates/ngx/src/cache/freshness.rs` | how a response's freshness is decided |
| `crates/ngx/src/cache/key.rs` | the cache key, its variance and the label |
| `crates/ngx/src/cache/catalog.rs` | the catalog: the merge, the filters, the sort and the page |
| `crates/ngx/src/cache/stats.rs` | the counters |
| `crates/pangolin-core/src/cache.rs` | the public counters, the catalog's types and the `CacheAdmin` trait |
| `crates/ngx/src/proxy.rs` | the `ProxyHttp` hooks that wire the cache up, and the `PURGE` refusal |
| `crates/admin/src/routes/cache.rs` | the admin's cache card, the catalog page and the deletion |
