# Cert Link: Pre-Computed Domain → Cert, In-Memory Cache

> **Status**: this document describes the cert-resolution path used by
> the SNI callback in `pangolin-ngx`. Branch `fix/cert_www` ships it.
> It replaces the v1 "exact filename match on the filesystem" lookup
> with a derived-view cache that supports single-level wildcard
> fallback.

The v1 SNI callback looked up `cert_dir/{sni}` and `cert_dir/{sni}+rsa`
on the filesystem — exact match only. A user with a wildcard cert for
`*.example.com` could not serve `api.example.com` (or `www.example.com`,
or anything else not in the exact cert filename) because the lookup
returned no file and the handshake died with an `unrecognized_name`
alert. Certbot / Caddy do this fallback for free, so users reasonably
expected pangolin to do the same.

This doc explains how the new `CertLinkCache` resolves the link at
write time, exposes it at read time, and stays in sync with the
underlying `domains` and `certs` tables without a DB schema change.

For the broader TLS listener / SNI callback design, see
[`reverse-proxy.md`](reverse-proxy.md). For the autocert blob layout
on disk, see [`tunnel.md`](tunnel.md) § cert storage and
`acme.rs::blob_filename`.

---

## 1. Mental model

A `CertLinkCache` is a process-local map:

```
key   = the value in the `domains` row (e.g. "api.example.com" or "*.example.com")
value = the `certs.domain` of the cert that should serve it
```

The TLS handshake is reduced to:

```
sni  →  cache.lookup(sni)  →  cert_dir/{value}  →  load + install cert
```

One read lock, a single DashMap lookup and one filesystem `stat()`.
The SNI callback no longer makes a policy decision — the decision was made when the
domain or cert was last touched, and is now just a map entry.

Since issue #328 the last two steps happen **once per certificate**,
not once per handshake: the parsed certificate is cached by its cert
primary domain (§8), so a handshake that hits that cache does no file
system call at all.

The cache is a **derived view** of the (already-existing) `domains`
and `certs` tables. There is no new column, no migration, no
`linked_cert_domain` field. The cache can be dropped and rebuilt from
the DB at any time with no information loss.

```
   ┌──────────────────────┐
   │ domains table        │
   │   (api.example.com)  │            ┌────────────────────┐
   │   (www.example.com)  │  ──load──▶ │  CertLinkCache     │
   │   (*.example.com)    │            │   DashMap<…,…>     │
   └──────────────────────┘            │   api.example.com  │
                                       │     → example.com  │
   ┌──────────────────────┐            │   *.example.com    │
   │ certs table          │            │     → example.com  │
   │   (example.com)      │            └────────┬───────────┘
   │   sans = [example.com,│                     │
   │          *.example.com]                    │ 1× lookup per
   └──────────────────────┘                     │ TLS handshake
                                                ▼
                                       ┌────────────────────┐
                                       │ SniCertCallback    │
                                       │ certificate_callback│
                                       └────────────────────┘
```

---

## 2. Goals

| Goal | Notes |
| ---- | ----- |
| Wildcard certs (`*.example.com`) cover subdomains at handshake time | The user-expected behavior, matches certbot/Caddy. |
| Hot path is O(1) | One read lock plus a single DashMap lookup per SNI. The policy decision ("which cert covers this domain") is pre-computed. |
| The handshake reads no file | The parsed certificate is cached per cert primary domain (§8), so a handshake that hits the cache does no file system call at all. |
| DB schema is unchanged | Link is derived data, not a primary fact. No migration, no `linked_cert_domain` column. |
| Survives restart | `load_from_db` rebuilds the cache from `domains` × `certs` at startup. |
| Stays in sync under CRUD | Domain/cert changes call `relink_for_*` to maintain the cache. |
| No `www.` or bare-domain surprises | Only single-level wildcard is honored — `api.v2.example.com` is NOT covered by `*.example.com`. |
| Stale cache ≠ serving the wrong cert | The parsed certificate is invalidated when the blob changes: the ACME client drops the entry right after it writes a new blob, and a background round re-checks the file fingerprints once a minute (§8). |

---

## 3. Non-goals

- **Multi-level wildcard coverage.** A cert for `*.example.com` does
  not cover `api.v2.example.com`. The user must add a `*.v2.example.com`
  cert (or specific certs) to cover deeper subdomains. This matches
  Let's Encrypt's issuance rules and RFC 6125.
- **Multi-process cache sharing.** The cache is per-process. Pangolin
  runs as a single daemon, so this is fine. If we ever shard across
  processes, the cache needs a notification channel (e.g., file
  watch on the DB).
- **Persisting the link to disk or DB.** The link is recomputed on
  demand. There is no audit trail of "which cert covered this domain
  on date X" — for that, use the existing `certs.history` or
  application-level logging.
- **Changing the ACME SAN list.** The cert issuance path
  (`acme.rs:3211-3217`) is untouched. This PR only changes how the
  SNI callback *finds* a cert, not which certs get *issued*.
- **TLS-level SNI rewriting.** This is purely a server-side lookup.
  No `Host:` header rewriting, no SNI spoofing handling beyond
  lowercase + trim-trailing-dot.

---

## 4. How a domain is linked to a cert

`find_best_cert_for(conn, domain)` is the single source of truth.
For each `certs` row whose `status` is `issued` or `valid`, it asks
`cert_covers_domain(cert_domain, sans, domain) → Option<Priority>`:

| Condition | Priority |
| --- | --- |
| `cert.domain == domain` **or** `domain ∈ cert.sans` | `Exact` |
| `cert.domain == "*.X"` **or** `*.X ∈ cert.sans`, **and** `domain == "Y.X"` where `Y` is a single non-empty label | `Wildcard` |
| Otherwise | `None` (cert does not cover this domain) |

The best cert is the one with the lowest `Priority` value. Within
the same priority, the first row scanned wins (deterministic if
`certs.domain` is the primary key).

Wildcard is **single-level only** — `Y` must be a single DNS label,
no dots. This is the constraint in
`cert_covers_domain`:

```rust
let dot = domain.find('.')?;
let y = &domain[..dot];
let x = &domain[dot + 1..];
if y.is_empty() || y.contains('.') { return None; }
let wc = format!("*.{}", x);
```

So:

| `domain` | `cert.sans` | Cover? |
| --- | --- | --- |
| `api.example.com` | `["example.com", "*.example.com"]` | Wildcard |
| `example.com` | `["example.com", "*.example.com"]` | Exact (via `sans`) |
| `api.v2.example.com` | `["example.com", "*.example.com"]` | No (multi-level) |
| `com` | `["*.com"]` | No (`Y` is empty) |

---

## 5. The cache

```rust
pub struct CertLinkCache {
    // The live table, behind a swap pointer. A rebuild builds a new
    // `DashMap` and replaces the inner `Arc` under one write lock.
    map: Arc<parking_lot::RwLock<Arc<DashMap<String, String>>>>,
}
```

The cache holds **one live table** — a `DashMap<domain, cert primary>` —
behind a swap pointer. The `RwLock` guards the *replacement* of that
table, not the entries inside it. Two kinds of write reach the cache:

| Write | Mechanism | What a concurrent reader sees |
| --- | --- | --- |
| `relink_for_domain` / `relink_for_cert` / `remove_domain` (one entry) | The entry is mutated in place through the DashMap's own interior mutability, while the read lock is held. | That one entry changes; every other entry is untouched. |
| `reload_from_db` (full rebuild) | A **new** `DashMap` is built off to the side and published by replacing the inner `Arc` under one write lock. | Either the whole old table or the whole new one — never an empty or half-filled table. |

The second row is why the table sits behind a swap pointer. A rebuild
is O(domains × certs) and takes a while, and the SNI callback must not
observe the cache mid-rebuild: a half-filled cache is "handshake fails
for every domain that has not been re-derived yet", which is worse than
a stale link. Before the swap a reader sees the old table, after it the
new one; the `Arc` keeps the old table alive until its last reader is
done with it.

A rebuild that fails (a DB read error) returns **before** the swap, so
the live table keeps every link it already had. `App::reload_indexes`
logs the error and carries on — handshakes are unaffected.

### The caller has to serialize entry writes against a rebuild

The cache does **not** order an entry-level write against a rebuild.
A rebuild derives its table from a DB snapshot taken *before* it takes
the write lock, so an entry written into the live table while a
rebuild is in flight is discarded when the new table is published. The
caller must serialize the two.

In production that serialization is `App::db` — the mutex over the
SQLite connection:

- every relink site holds it across its DB write **and** its relink
  (`admin/src/routes/domains/mutate.rs`, `admin/src/routes/certs/mutate.rs`,
  `ngx/src/acme.rs`), and
- `App::reload_indexes` holds the same mutex across the snapshot and
  the swap.

A call site that relinks without holding `App::db` loses its update
until the next rebuild re-derives it from the DB.

- `lookup(sni)` — exact match, then walk up the labels looking for
  `*.X` keys. Stops when the suffix is a single label (e.g. `*.com`
  is never consulted because wildcard certs cannot cover TLDs). The
  whole walk holds one read lock, so the exact match and the wildcard
  candidates are resolved against the same table.
- `relink_for_domain(domain)` — recompute one entry. Used after a
  domain row is inserted/updated.
- `relink_for_cert(cert_domain)` — recompute all entries that could
  be affected by this cert. Implementation: scan every `domains` row
  and call `relink_for_domain` for each. O(domains); cert CRUD
  frequency is low so this is cheap.
- `remove_domain(domain)` — drop the entry. Used after a domain
  delete.
- `load_from_db(conn)` — full rebuild: `SELECT domain FROM domains`
  then `relink_for_domain` for each. Called once at startup.

`load_from_db` is also the **recovery path** if the cache gets out
of sync (e.g., a future code path forgets to call `relink_for_*`):
rebuild from the DB and the cache is correct again. No special
"invalidate" command is needed.

---

## 6. Sync flow

| Event | Caller | Cache action |
| --- | --- | --- |
| Process starts | `main.rs` / `lib.rs` | `load_from_db` |
| `domains` row inserted | `crates/admin/src/routes/domains/mutate.rs` `insert_domain` | `relink_for_domain` |
| `domains` row updated | `mutate.rs` `update_domain` | `relink_for_domain` |
| `domains` row deleted | `mutate.rs` `delete_domain` | `remove_domain` |
| `certs` row upserted (with `status = Issued`) | `crates/ngx/src/acme.rs` `ensure_one` + `scan_and_reconcile_blobs` | `relink_for_cert` |
| `certs` row upserted (manual upload) | `crates/admin/src/routes/certs/mutate.rs` | `relink_for_cert` |
| `certs` row deleted | `admin/certs/mutate.rs` + `acme.rs` (cleanup paths) | `relink_for_cert` |
| `certs.status` changed via `set_cert_status_atomic` | `acme.rs` | (no cache action — see note below) |

### Status-transition hook chain

`set_cert_status_atomic` does **not** trigger a relink by itself.
The cert status flows through three states: `Pending → Issuing → Issued`.
The cache only needs to update when the cert becomes `Issued` —
the only state we treat as "linkable." The `Issuing` transition
(at `acme.rs:3319` in `ensure_one`) does not call `relink_for_cert`;
the `Issued` transition happens via `upsert_cert` (at `acme.rs:3463`),
which is where the hook fires.

> If a future code path transitions a cert to `Issued` via
> `set_cert_status_atomic` *without* a follow-up `upsert_cert`, the
> cache will not see the change. Either call `relink_for_cert` from
> the new path, or change `set_cert_status_atomic` to call it.

The cache write is the **only** side effect — no DB column to
maintain. If the cache write fails (it can't really fail — DashMap
ops are infallible), the next `relink_for_*` from another event
will fix the entry. And the next restart will rebuild from the DB.

There is no "DB first, cache second" ordering because there's no DB
write. There is also no stale-cache window for a *deleted* cert
that the user is no longer using: when the cert row is deleted, the
`relink_for_cert` immediately recomputes — if no other cert covers
the domain, the entry is dropped. Subsequent SNI for that domain
fails to find a key and the handshake fails cleanly.

### `relink_for_cert` performance characteristic

`relink_for_cert` is O(domains): for every row in `domains`, it
calls `find_best_cert_for` (which scans all `certs` rows once).
Total work is O(domains × certs). For typical scale (≤ 1k domains,
≤ 100 certs) this is sub-millisecond. At higher scale, a future
optimization could materialize the cert→domains reverse index and
process the affected set directly; the `_cert_domain` parameter on
`relink_for_cert` is reserved for that.

---

## 7. The SNI callback (hot path)

The callback in `crates/ngx/src/tls.rs` resolves the SNI to a
**parsed** certificate (§8). The two steps are:

```rust
async fn certificate_callback(&self, ssl: &mut TlsRef) {
    let sni = match ssl.servername(NameType::HOST_NAME) {
        Some(s) => normalize_sni(s).into_owned(),
        None => return,
    };

    // The cache: link lookup, then the parsed certificate.
    let cert = match self.resolve(&sni).await {
        Some(c) => c,
        None => return,
    };

    // install the leaf, the key and the chain on the handshake
}
```

and `resolve()` is the part that used to do the file system work:

```rust
async fn resolve(&self, sni: &str) -> Option<Arc<ParsedCert>> {
    let cert_domain = self.cert_links.lookup(sni)?;   // one read lock + one DashMap walk

    // The hit path: one DashMap lookup, **no file system call**.
    if let Some(cert) = self.parsed_certs.get(&cert_domain) {
        return Some(cert);
    }

    // The miss path. File-level +rsa fallback preserved (ECDSA vs RSA
    // is a property of the cert, not the link). The link tells us
    // WHICH cert to use; +rsa is the same cert under a different
    // filename.
    let (blob_path, stamp) = self.blob_path(&cert_domain)?;   // one stat per candidate

    let epoch = self.parsed_certs.epoch();   // read BEFORE the blob (§8)
    let blob = tokio::fs::read_to_string(&blob_path).await.ok()?;
    // ... parse the PEM ...
    // The publish is refused when the epoch moved while we parsed.
    self.parsed_certs.publish(&cert_domain, epoch, cert.clone());
    Some(cert)
}
```

The `is_file()` check on the linked cert used to be the **defense
against a stale cache entry pointing at a cert that was deleted from
disk by an out-of-band tool**. On the hit path there is no file system
call left, so that defense became the fallback round of §8: the
certificate stays in the cache for up to a minute after the file is
gone, and the handshake keeps succeeding with it. The worst case is
still "handshake succeeds with a certificate the user removed less
than a minute ago", never "handshake succeeds with the wrong
certificate".

---

## 8. The parsed-certificate cache

The link cache answers *which* certificate serves an SNI. It does not
answer *what is in it*: before issue #328 the SNI callback read the
blob from disk and parsed the PEM on **every** handshake — blocking
I/O plus CPU-bound parsing on a pingora worker thread. A gateway with
many short-lived connections was bounded by the disk, not by the
network.

The parsed-certificate cache (`crates/ngx/src/cert_cache.rs`) holds
the parsed result:

```
key   = the cert primary domain (the `certs.domain` the link points at)
value = Arc<ParsedCert { leaf: X509, chain: Vec<X509>, key: PKey<Private>,
                          source: PathBuf, stamp: FileStamp }>
```

The key is the **cert primary domain**, not the SNI and not the file
path. One wildcard certificate covers many SNIs and therefore occupies
exactly one entry — the hit rate is the number of certificates, not
the number of handshakes.

### The two paths

| | Hit | Miss |
| --- | --- | --- |
| Link lookup | `cert_links.lookup(sni)` — one read lock, one DashMap walk | the same |
| Certificate | one DashMap lookup | `tokio::fs::read_to_string`, then `split_blob`, `PKey::private_key_from_pem` and one `X509::from_pem` per block |
| File system calls | **none** | one `stat` per candidate blob, one read |
| Worker thread | never blocked | the read is async; the parse is CPU-bound and only happens on a miss |

The hit path ends in `ssl_use_certificate` / `ssl_use_private_key` /
`ssl_add_chain_cert`. Each of those takes its own reference on the
openssl object, so one parsed certificate serves any number of
concurrent handshakes.

### Reconciliation with the disk (invariant 3)

The cache is **derived data**: the disk holds the certificate, the
cache holds a parse of it. It is reconciled on two levels.

1. **The explicit level.** The ACME client is the only writer of the
   certificate blobs, so it invalidates the entry itself: right after
   `write_file_0600`, before the database write. The blob on disk is
   the thing the SNI callback serves, and it changed.
2. **The fallback level.** A background service (`CertCacheService`)
   re-checks every entry against the `(mtime, len)` fingerprint of the
   file it was parsed from, once a minute. An entry whose file is gone
   or whose fingerprint moved is dropped, and the next handshake parses
   the file again.

The fallback bounds the visibility window of a write nobody announced
— an operator replacing a blob by hand. The explicit level is what
makes a renewal visible at once.

The fallback period is a constant, not a configuration key: the
configuration keys are a published contract (invariant 7) and this
knob is not worth one.

**Known blind spots.** A rewrite that keeps both the modification time
and the length of the file is invisible to the fallback. The ACME path
is not affected — it invalidates explicitly.

The fallback also re-checks only the file an entry was parsed from,
so it cannot see a **sibling** blob appearing: an entry parsed from
`example.com+rsa` (because the ECDSA blob was absent at the time)
keeps being served after an ECDSA `example.com` appears out of band,
even though a callback that re-resolved the candidates would prefer
it. The ACME path is not affected — it invalidates explicitly.

### The epoch guard

A handshake reads the cache's **write epoch** before it reads the
blob and hands it back when it publishes the parse. An invalidation
that lands in between moves the epoch, and the parse is refused.

Without the guard, a renewal that collides with a concurrent
handshake would leave the *old* certificate in the cache until the
next fallback round: the handshake that read the file before the write
would publish its stale parse over the fresh one.

The epoch is global: one invalidation cancels the pending publishes of
every other domain as well. The price is one extra parse; the
alternative is a per-domain epoch and a second map.

### What is not cached

A failed read or a failed parse is **not** cached, and there is no
negative cache. A transient I/O error would otherwise turn into a
minute of failed handshakes (invariant 6 — failures stay local).

### The behaviour change

The `is_file()` check on the linked blob was the defense against a
stale link pointing at a certificate that was deleted from disk by an
out-of-band tool. On the hit path there is no file system call left,
so that defense became the fallback round:

| Situation | Before | Now |
| --- | --- | --- |
| The blob is deleted by hand | the next handshake fails cleanly with `unrecognized_name` | up to a minute of handshakes still succeed with the cached certificate; after the fallback round the handshake fails cleanly |
| The blob is replaced by hand | the next handshake serves the new certificate | the fallback round notices the changed fingerprint and the next handshake serves the new certificate (up to a minute) |

This is the price of "no file system call on the hit path", and it is
accepted deliberately.

### Where to look

| What | Where |
| --- | --- |
| The cache itself | `crates/ngx/src/cert_cache.rs` |
| The SNI callback | `crates/ngx/src/tls.rs` (`resolve`, `normalize_sni`) |
| The invalidation on renewal | `crates/ngx/src/acme.rs` (the blob writes) and `crates/ngx/src/cert_cache.rs` (`ParsedCertCache::invalidate_blob`) |
| The fallback round | `crates/ngx/src/cert_cache.rs` (`CertCacheService`) |

---

## 9. Why a derived view, not a new column

Storing the link in `domains` (a `linked_cert_domain` column) is the
alternative design. It was considered and rejected:

| Aspect | New column | In-memory cache (chosen) |
| --- | --- | --- |
| DB writes on every CRUD | one extra `UPDATE` per domain/cert event | none |
| Schema migration | yes | no |
| Queryable from admin UI | `SELECT linked_cert_domain FROM domains` | requires subquery or `relink_for_domain` re-run |
| Recover from corruption | `UPDATE domains SET linked_cert_domain = NULL` then backfill | drop the cache, `load_from_db` |
| Single source of truth | DB (column is denormalized — link is derivable from `certs.sans`) | DB (column-free) |
| Crash safety | survives process death (it's in the DB) | survives process death (rebuilt at startup, ~milliseconds) |

The cache is the cleanest expression of "this is derived data" — we
treat it as derived, instead of pretending it's a primary fact by
storing it. The startup rebuild is O(domains × certs); for a thousand
domains and a hundred certs that's well under a second.

---

## 10. Edge cases & failure modes

| Situation | Behavior |
| --- | --- |
| SNI is `None` (no SNI in handshake) | `return` — handshake fails, same as v1. |
| SNI has trailing dot (`example.com.`) | `lookup` trims `.` before matching. |
| Domain row exists, no cert covers it | `load_from_db` / `relink_for_domain` skips it — no cache entry. SNI fails. |
| Cert row exists, no domain is linked to it | Cache does not gain a key from cert insertion. The cert is on disk but not served until some domain in `domains` claims it. (This is the right behavior — the user must register the subdomain.) |
| User adds both `*.example.com` AND specific `api.example.com` rows | Both get cache entries. `api.example.com` exact-matches its own cert; `*.example.com` (and any other subdomain) maps to the wildcard cert. |
| Cert row's `sans` JSON is malformed | `serde_json::from_str` fails → we log a warning naming the cert's primary and treat the SAN list as empty. The cert "covers nothing" beyond an exact `cert.domain` match, so it rarely wins a relink. The warning is per cert per `relink_for_*` call — not "once" — because a transient DB edit could re-introduce a malformed row, and we want the warning to be re-emitted each time we see it. |
| Two wildcard certs both cover the same domain (e.g. `*.example.com` and `*.foo.example.com` for `api.foo.example.com`) | `cert_covers_domain` returns `Wildcard` for both, `find_best_cert_for` returns the first scanned. Deterministic by `certs.domain` order. |
| Process restart in middle of an issuance | Startup `load_from_db` reads `certs`; the in-flight issuance either committed (so the cert is visible) or didn't (so it's not). No half-state. |
| The rebuild fails part-way (transient DB error) | The new table is discarded before it is published, so the live table keeps every link it already had. `App::reload_indexes` logs a warning and continues — handshakes are unaffected. |
| A rebuild overlaps a TLS handshake | The handshake holds the read lock for its whole lookup, so it resolves against one complete table — the old one before the swap, the new one after. It never sees an empty or half-filled table. |
| The cert-link table is published independently of the routing revision | `App::reload_indexes` publishes the routing revision first and the cert-link table second. For a domain added by that same reload there is a window where the domain is routable but has no cert link, so its TLS handshake fails until the swap lands. The two are separate derived views; the routing table and the tunnel classification are published atomically with each other (issue #212), the cert-link table is not. |
| Cert on disk deleted out-of-band (no `certs` row change) | The parsed certificate stays in the cache for up to a minute (§8), so the handshake keeps succeeding with it; the fallback round then drops the entry and the handshake fails cleanly with `unrecognized_name`. This is the behavior change the cache buys. |
| Cert on disk replaced out-of-band (no `certs` row change) | The fallback round notices the changed `(mtime, len)` fingerprint and drops the entry; the next handshake parses the new blob. Up to a minute of delay. |
| The blob is rewritten with the same mtime **and** the same length | The fallback does not notice it. A known blind spot of the fingerprint; the ACME path is not affected because it invalidates explicitly. |
| The blob of the *other* key type appears next to an existing one (`example.com` next to `example.com+rsa`) | The cached entry keeps being served: the fallback re-checks the file the entry was parsed from, not the candidate that would be preferred now. The ACME path is not affected because it invalidates explicitly. |
| A cert is deleted in the admin (the `certs` row goes; the blob stays on disk) | The link cache drops the link, so the SNI no longer resolves to that cert. The parsed entry stays in memory until the process restarts — the blob is still on disk, so the fallback has no reason to drop it. The retention mirrors the blob's own retention on disk and is bounded by the number of certificates the gateway ever served. |
| The blob cannot be read or parsed | The handshake fails with the same log lines as before ("failed to read cert blob" / "failed to parse cert blob"). Nothing is cached — a transient error must not become a minute of failed handshakes. |
| `App::new` cannot build the cache at startup (DB unreachable, cert table corrupt) | `App::new` fails and the process refuses to start. This is intentional: a process that booted with a broken cache would silently serve the wrong certs (or no certs) on the TLS hot path, which is harder to debug than a loud startup failure. Operator must fix the DB and restart. |
| Out-of-band DB edit (e.g., manual SQL adds a cert row, bypassing the admin API) | The cache is not rebuilt until the next CRUD event for that cert, or until the next process restart. If the operator wants the change live immediately, they can call `POST /api/reload` (when that endpoint is extended to refresh `cert_links`) or restart. |

---

## 11. What this doc does *not* cover

- The autocert blob layout on disk — see `tunnel.md` and
  `acme.rs::blob_filename`. The cache returns a `cert.domain`; the
  callback looks for `cert_dir/{cert.domain}` (and `+rsa`). That's
  the only filesystem contract the cache depends on.
- The admin UI changes, if any. This PR doesn't change any UI; the
  admin pages that show "domain → cert" will continue to query
  `certs` directly. If we want to show the *link* in the admin
  (e.g., "this domain is being served by cert X"), that's a follow-up
  that can read from the cache via an API endpoint or compute it on
  page load via a SQL join.
- The TLS handshake itself — see `reverse-proxy.md` for the
  pingora-based flow and the SNI callback's role in it.
