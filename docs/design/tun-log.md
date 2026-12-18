# Tun Log — What the Tunnels Carried

Live, in-process, admin-only log of the tunnel side of the gateway: the
requests that went through a tun, the tunnel-layer failures with their
machine-readable classification, and the tunnel nodes coming and going
(issue #293).

For the corresponding config keys, see
[`configuration.md`](../configuration.md#log).

## Goals

| Goal | Notes |
| ---- | ----- |
| Operator can answer "why is the site behind a tun answering 502?" without grepping the process log | The failure and its reason have to be in the browser, next to the request that failed |
| The reason is machine-readable | `error_kind` is a closed set, so the dashboard can aggregate and the page can colour by it |
| No disk I/O | Same bargain as the access log: the log is volatile, a restart clears it |
| Bounded memory | Two configurable caps — ring buffer (per-entry cost) and broadcast channel (per-subscriber cost) |
| The forwarding path is unaffected | A failure to record a row never fails a request |

## Non-goals

- **Access-log rows for tunnel failures.** The access log records the
  requests that *reached* a backend. A request that failed in the
  tunnel layer never reaches `response_filter`, so it has no access-log
  row — and that stays true. `AccessLogEntry` is a published resource
  shape (`GET /api/v1/logs/access`) and is not widened.
- **Direct-backend failures.** A direct backend that refuses the
  connection, a 403, a 429, an `invalid backend` 502 — these are the
  gateway's own answers, not the tunnel's, and they stay out.
- **Persistence.** No JSONL file, no daily rotation, no retention
  policy.
- **Filtering by tun name.** Neither the page nor the API takes a
  `?tun=` parameter.
- **The `pangolin-tun` process's own log.** This is the gateway's view
  of the tunnel, not the tunnel's view of itself.

## Architecture

```
   request_filter ──▶ upstream_peer (tunnel_peer + TunnelConnector)
                                   │
                    ┌──────────────┴───────────────────────────┐
                    │ connect() succeeds                       │ connect() fails
                    ▼                                          ▼
            pingora's own path                        ErrorType::CustomCode("<kind>")
                    │                                          │  e.as_up() → fail_to_proxy → 502
                    ▼                                          ▼
       response_filter → record_access_log          logging(e = Some(..))
                    │  ctx.tun_name non-empty                │  ctx.tun_name non-empty
                    ▼                                       ▼
             push_tun_log(kind=request)               push_tun_log(kind=error)
                    │                                       │
                    └────────────▶ ring buffer + broadcast ◀┘
                                        │
                                        ▼
                      /api/logs/tun/stream (replay → tail) ──▶ /logs/tun
                                        │
                                        ▼
                      GET /api/v1/logs/tun (dashboard)

   tunnel.rs / tunnel/quic.rs ──▶ push_tun_log(kind=event)      ── connect / disconnect
   tunnel.rs::record_tun_error ──▶ push_tun_log(kind=error)     ── handshake failure
   connector.rs::bridge ─────────▶ push_tun_log(kind=error)     ── stream broke
```

### Why the failure is recorded in `logging`

The connector holds `(app, tun_name, host, port)` — no session, no
request context. It cannot know the method, the path, the client
address or the status the client was answered with.

The `logging` hook has all three: it is pingora's end-of-request hook,
it receives the `Option<&pingora::Error>`, and it sees the session and
the request state. It is called on the three ways a request ends —
the `request_filter` short-circuit, the successful `finish`, and
`handle_error` — so a failure that ends a request always passes
through it.

### Why the classification travels in the error type

`ErrorType::new_code(name, code)` takes a `&'static str`: the
classification costs no allocation, it is typed, and the `logging`
hook reads it back with `e.etype().as_str()`. The alternative —
parsing the error message — is fragile, and a per-request failure slot
would cost an allocation per tun request and a handle to cross the
connector/context boundary.

The **client's status code does not change**: `CustomCode` is not
`HTTPStatus`, so pingora's `fail_to_proxy` falls through to the error's
source — and a connection failure is an upstream error, so the client
still sees the 502 it saw before the classification was introduced.

The reason text travels in the error's **context**, which
`pingora_error::Error` exposes as a public field. The operator's
reason is therefore the text the connector wrote, not a line parsed
back out of a rendered message.

### Why a broken stream carries no request fields

pingora pools the tunnel stream per `(tun, host, port, scheme)`: one
stream can serve request A and then request B. Attributing the break
to either of them would be a guess, so the row the bridge writes is a
**tun-level** row — `tun`, `target`, `transport`, `error_kind`,
`error` and nothing else.

## Wire format

Each `data:` frame is one `TunLogEntry` serialised as JSON. `timestamp`,
`kind` and `tun` are always present; every other key is **omitted**
when it does not apply, so a reader can tell "the request had no
status" from "the status was 0".

```json
{
  "timestamp":   "2026-06-16T12:34:56.789Z",
  "kind":        "request",
  "tun":         "office",
  "target":      "10.0.0.7:8080",
  "transport":   "quic",
  "method":      "GET",
  "path":        "/api/widgets",
  "host":        "widgets.example.com",
  "status":      200,
  "duration_ms": 12,
  "client_ip":   "203.0.113.42"
}
```

A failure:

```json
{
  "timestamp":   "2026-06-16T12:34:56.789Z",
  "kind":        "error",
  "tun":         "office",
  "target":      "10.0.0.7:8080",
  "method":      "GET",
  "path":        "/api/widgets",
  "host":        "widgets.example.com",
  "status":      502,
  "duration_ms": 3,
  "client_ip":   "203.0.113.42",
  "error_kind":  "not_online",
  "error":       "tun office is not online"
}
```

A lifecycle event:

```json
{
  "timestamp":   "2026-06-16T12:34:56.789Z",
  "kind":        "event",
  "tun":         "office",
  "transport":   "tcp",
  "event":       "connected"
}
```

| Key | Meaning |
| --- | ------- |
| `kind` | `request`, `error` or `event` — the closed set |
| `tun` | The tunnel node's name |
| `target` | The backend the tunnel was asked to reach, as `host:port`. Absent for a `file://` backend and for the events |
| `transport` | `quic` or `tcp`. Filled only where the write point knows it: the handshake mirror, the connect/disconnect events and the bridge. A request-level line does not know — the session it used may have been pooled from an earlier one |
| `method` / `path` / `host` | The request's own fields. Absent from a tun-level row |
| `status` | The status the **client** was answered with. `0` when nothing was written |
| `duration_ms` | How long the request took |
| `client_ip` | The client's address |
| `error_kind` | The machine-readable classification — see below |
| `error` | The human-readable reason |
| `event` | `connected` or `disconnected` |

### The `error_kind` set

The set is closed: the admin page and the dashboard colour and
aggregate by it.

| `error_kind` | Meaning |
| ------------ | ------- |
| `not_online` | The tunnel node is not registered — it is offline, or it never connected |
| `connect_timeout` | The `CONNECT` exchange did not finish within 30 s |
| `stream_open_failed` | The tunnel stream could not be opened (or the loopback socket pair could not be minted) |
| `backend_refused` | The tunnel node refused to dial the backend; `error` is the tun's own reason |
| `stream_broken` | The tunnel stream broke — the session died under the request, or the `CONNECT` exchange could not be carried out |
| `unsupported_backend` | The backend cannot be reached through a tunnel at all (a `file://` backend behind a tun) |
| `upstream_error` | The request failed for a reason the gateway could not classify any further |

The **handshake** failures keep the spellings of
`pangolin_core::types::TunErrorKind` — `token_mismatch`, `expired`,
`disabled`, `protocol_version`, `duplicate_name` — because the `tun`
table's `last_error_kind` column already stores them.

## The write points

| Write point | Kind | Where |
| ----------- | ---- | ----- |
| The request that went through a tun | `request` | `proxy.rs::record_access_log` — the fan-out sits between the referer fan-out and `push_access_log_verified` |
| The failure of a tun request | `error` | `proxy.rs::logging` — at most one per request |
| The gateway's own refusal of a tun request | `error` | `proxy.rs::request_filter` — the two tun-specific refusals (a `file://` backend, and a WebSocket upgrade over one) |
| The tunnel node connected / disconnected | `event` | `tunnel.rs` and `tunnel/quic.rs`, next to the existing `add_event` calls |
| The handshake was refused | `error` | `tunnel.rs::record_tun_error` — **after** the row was written |
| The tunnel stream broke | `error` | `tunnel/connector.rs::bridge_tunnel_to_socket` — tun-level, no request fields |

### The request row

The request row is fanned out of the **access-log entry** — the same
entry the access log consumes — so the two logs describe the same
request. A request the **edge cache** answered produces no tun row: it
never touched the tunnel. A cache that was asked and answered by the
origin (`cache_hit == Some(false)`) does produce one.

### The failure row

The request fields come from the access-log entry when `record_access_log`
already ran (the entry took ownership of the request's strings), and
from the request state otherwise — the same arrangement the traffic
sample uses. The `status` is the one the **client** was answered with,
not the upstream's.

**One failure can leave two error rows.** A tunnel stream that breaks
under a request is reported twice: once as a tun-level `stream_broken`
row (the bridge saw the stream die, and a pooled stream belongs to no
single request), and once as a request-level `upstream_error` row from
the `logging` hook — the error pingora raised when the socket died is
not one the gateway classified. The two answer different questions
("which stream died?" and "what did the client get?"), and both are on
one timeline.

### The handshake mirror

A refused handshake is written to the `tun` row first; only a
**successful** write is mirrored into the live stream. The mirror
therefore inherits the write's throttle — a name that is already
failing keeps the error it has — and an attempt against a name with no
row produces nothing at all. The tunnel port is public: an unconfigured
name must not be able to fill the ring buffer.

## Auth

The page and the SSE endpoint are gated by the same admin-session check
as the rest of the dashboard. The SSE path answers `401 Unauthorized`
with a **JSON** body (not a redirect, not an SSE frame) on a
missing/invalid session cookie, and the body names the stream:

```json
{"error": "unauthenticated", "message": "Admin login required to view tun logs."}
```

## Capacity & memory

| Component | Default | Config key | What it caps |
| --------- | ------- | ---------- | ------------ |
| Ring buffer | 200 | `log.tun.recent` | Late-join replay depth |
| Broadcast channel | 1000 | `log.tun.capacity` | Live fan-out to slow subscribers |
| Browser DOM rows | 500 | (client-side, hard-coded in `pages/logs_tun.html`) | `tbody.children.length` after insert |

The ring buffer is capped at `MAX_TUN_LOG_BUFFER` (10 000 entries), so
an accidental `recent: usize::MAX` cannot turn into a huge allocation.

The row is built once and **shared**: the ring buffer, the live channel
and every subscriber hold the same `Arc<TunLogEntry>` (issue #224), and
the ring buffer releases the evicted row outside its lock, so a
deallocation never holds up the next push (issue #335). The live channel
is a `LogBroadcast`, so the request path does not take the channel's
lock while no page is subscribed — see
[`access-log.md`](./access-log.md).

Set `log.tun.recent: 0` to disable the replay — the live stream still
works. `log.tun.capacity: 0` is taken as `max(1)`, because
`tokio::sync::broadcast` requires a capacity of at least 1.

## Failure modes

| Symptom | Cause | Operator action |
| ------- | ----- | --------------- |
| Page shows "disconnected" red pill | `EventSource` `onerror` fired (401, network, or service restart) | Reload the page after fixing the cause |
| Rows are dropped silently (no `: lagged N events` comment) | The subscriber fell behind the broadcast channel | Raise `log.tun.capacity`, or fix the slow consumer |
| No rows at all | `log.tun.recent: 0` | Expected — set the key above 0. The live stream still works |
| A request is missing from the tun log | The edge cache answered it — it never touched the tunnel | Look at the access log's `cache_hit` |
| A failure is missing from the tun log | The handshake was throttled, or the name has no `tun` row | Look at the `tun` row's `last_error` |

## References

- `crates/pangolin-core/src/tun_log.rs` — `TunLogEntry`,
  `TunLogKind`, `TunLogBuffer` and the `error_kind` set.
- `crates/pangolin-core/src/app.rs::push_tun_log` — the single write
  point; `recent_tun_log` is the snapshot.
- `crates/ngx/src/tunnel/connector.rs` — `tun_error` (the classified
  error), `tun_error_kind` (the mapping) and the bridge.
- `crates/ngx/src/proxy.rs` — the three proxy write points.
- `crates/ngx/src/tunnel.rs`, `crates/ngx/src/tunnel/quic.rs` — the
  lifecycle events and the handshake mirror.
- `crates/ngx/src/sse.rs` — `handle_tun_log_stream`, a thin wrapper
  over the shared `handle_stream`.
- `crates/admin/src/routes/logs.rs` — the `/logs/tun` page handler.
- `crates/admin/templates/pages/logs_tun.html` — the browser-side
  `EventSource` consumer.
- `crates/api/src/server/read.rs::tun_log` — the dashboard's snapshot.
- `tests/src/tun_log_e2e.rs` — the end-to-end coverage.
