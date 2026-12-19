# Tunnel Design

Pangolin's tunnel lets a `pangolin-tun` client expose a private
HTTP/HTTPS/WebSocket backend through a public `pangolin-ngx` gateway.

Since issue #153 the tunnel is a **splice**: the gateway's pingora
speaks HTTP to the tun as if the tun were a socket, and the tun is a
byte relay that connects to the backend and copies bytes. There is
exactly **one** HTTP path for every backend — direct or tunnelled —
and the tun client no longer speaks HTTP at all.

For configuration of the tunnel listener and client, see
[`configuration.md`](../configuration.md).
For out-of-band DB edit reload, see [`admin/reload-api.md`](../admin/reload-api.md).

## Where the protocol lives

The tunnel's **wire protocol** and the **tunnel client** are the
published crate [`pangolin-tun`](https://crates.io/crates/pangolin-tun),
developed in `github.com/cnlangzi/pangolin-tun`. This repository
consumes it from crates.io — the same way it consumes `knownbots` and
`badbots` — so the two ends of the protocol are versioned together
with the crate and a second implementation of the protocol has
something published to build against.

What stays in this repository is the **gateway's** side of the tunnel
(`crates/ngx/src/tunnel/`) and the **tun's configuration and binary**
(`crates/tun/`): the accept loops, the token validation, the session
registry and the pingora L4 connector are the gateway's own code, and
`tun.yml` is the operator's file. The crate carries the codecs, the
two transports, the trust-on-first-use pin store and the client
itself; the `tun` binary hands it typed values and runs it.

A contract test (`tests/src/pangolin_tun_dependency.rs`) pins the
dependency: it fails the build if a second copy of the protocol ever
appears in this repository.

---

## The shape

```
client ──HTTP/TLS──▶ gateway (pingora)                 ← all HTTP lives here
                         │  L4Connect::connect()
                         │  opens a tunnel byte stream, writes the CONNECT
                         │  instruction, returns the stream as "the socket"
                         ▼
                       QUIC  (primary)   │   WebSocket/TCP (fallback)
                         │  one connection per tun, one stream per request
                         ▼
                       tun ── dial the target ──▶ backend
```

pingora's HTTP stack only ever sees a byte stream. Whether that
stream is a QUIC bidirectional stream or a yamux stream over a
WebSocket is invisible to it, which is what makes the transport
swappable.

## The wire protocol

Both transports use the same two-line handshake at the start of a
stream:

```
gateway → tun:  CONNECT <host>:<port>\r\n
tun → gateway:  OK\r\n          (or)   ERR <reason>\r\n
```

After `OK`, the stream carries bytes in both directions and nothing
else. The gateway writes the client's request bytes; the tun writes
the backend's bytes back. `ERR` becomes a 502 to the client.

The host is sent as a name so the tun resolves it where the backend
lives — a backend that is only reachable from the tun's network is
reachable through the tunnel. The instruction is one line, so the tun
can read it before it has connected to anything.

### The relay's half-close

When the gateway's direction reaches end-of-file the tun shuts the
backend socket's **write** side down and keeps reading, and the other
way round. A response that only arrives after the request is complete
still reaches the client. The relay in
`pangolin_tun::relay_bidirectional` implements this
explicitly; the regression test
`relay_keeps_the_response_direction_open_after_the_request_ends`
pins it.

## The transports

One trait in the published `pangolin-tun` crate opens a tunnel's byte
streams:

```rust
#[async_trait]
pub trait TunnelTransport: Send + Sync {
    async fn open_stream(&self) -> pangolin_tun::Result<TunnelStream>;
    async fn accept_stream(&self) -> Option<pangolin_tun::Result<TunnelStream>>;
    fn kind(&self) -> TransportKind;
}
```

The gateway uses `open_stream` to start a request stream towards a
tun; the tun uses `accept_stream` to pick up the streams the gateway
opened. The CONNECT instruction and the relay loop are shared by both
transports.

### QUIC (primary)

One QUIC connection per tun; one bidirectional stream per request.
The implementation uses [`quinn`](https://crates.io/crates/quinn). The
ALPN is `pangolin-tunnel/1`, so a tun cannot be talked into a
different QUIC service on the same host.

The listener binds the **same port number** as `tunnel.addr` — over
UDP, which is a separate port space, so no new configuration key is
needed. A failure to bind the UDP port is **not** fatal: the gateway
logs a warning and keeps serving the WebSocket/TCP fallback, because
refusing to start would turn a degraded mode into an outage.

The UDP socket asks for **4 MiB** of receive and of send buffer
(`SO_RCVBUF` / `SO_SNDBUF`). The system default is a few hundred
kilobytes, and a QUIC connection in flight drops packets on a buffer
that small: the tunnel is the path a request's bytes take, and a
dropped packet is a retransmission the client waits for. A kernel that
**refuses** the size, or caps it — Linux truncates the request at
`net.core.rmem_max`, which is a few hundred kilobytes on a default
host — is not a failure: the gateway logs a warning and takes what the
system grants.

### WebSocket over TCP (fallback)

The transport that existed before issue #153: a WebSocket upgrade on
the tunnel port carrying a yamux session, with the streams carrying
bytes instead of frames. The token stays in the WebSocket upgrade
request, and the gateway's existing token validation is unchanged.

The listener asks for a **backlog of 1024** (the default is 128). A
fleet whose gateway restarted reconnects all at once — every tun in
the fleet opens its connection in the same second — and the ones that
do not fit in the accept queue are dropped and retried. The backlog
belongs to the **TCP** listener only: a UDP socket has no backlog.

### How many streams a session carries

Both transports carry one stream per request, and a request may be a
long-lived one — an event subscription or a WebSocket. How many such
streams a session may hold at the same time, and how many bytes may
be in flight over it, are **the crate's** parameters: the gateway
sets neither and exposes neither. They belong to the crate because
the crate owns the transport that enforces them, and this document
deliberately does **not** copy the numbers — a copy would go stale at
the next release, and the crate's own documentation is where they
live.

`pangolin-tun` 0.4.1 (issue #339) is the release that raised them.
Before it, the QUIC transport carried the QUIC library's default of a
hundred concurrent bidirectional streams, and a hundred long-lived
requests were enough to exhaust them.

**What the operator sees when the limit is reached** depends on the
transport, because the two refuse differently:

- **QUIC** waits for a free stream instead of refusing one, so the
  gateway's own budget is what fires: the connector's `CONNECT_TIMEOUT`
  (`crates/ngx/src/tunnel/connector.rs`) bounds the wait, the request
  fails with the **`connect_timeout`** classification, and the client
  gets the **502** every other tunnel failure produces. The tun log
  carries the same row (`error_kind=connect_timeout`), so the operator
  reads a classification and not just a status code.
- **WebSocket/TCP** resets the stream it cannot accept, so the
  gateway's bridge sees the stream break under the request and writes
  the **`stream_broken`** row — the same row a session that dies
  mid-request writes (see
  [A session that dies mid-request](#a-session-that-dies-mid-request)).

Neither is a configuration knob: the limits are the crate's, and the
configuration keys are a published contract.

### The tunnel protocol version

The tunnel's wire format changed in issue #153, so the tun and the
gateway must be upgraded together, and it changed again in issue #291
(the diagnostics below), so the version is now **3**. Each transport
carries the version in its own handshake:

- the WebSocket/TCP transport sends it as an extra header of the
  upgrade request (`X-Pangolin-Tunnel-Version`);
- the QUIC transport sends it in the `AUTH` control line.

A mismatch is refused during the handshake with a message naming
**both** versions, rather than failing later inside the protocol. The
gateway accepts **only** version 3 — there is no transition period
that speaks two versions at once.

The **protocol** version is the compatibility contract, not the crate
version: the gateway's dependency is a caret on the crate's `0.4`
line, so a later `0.4.x` is admitted — and such a release must not
change the wire format. A release that did would ship as `0.5.0`.

### The diagnostics the tun reports

Version 3 adds two optional fields to the handshake: the tun's
process id and the host it runs on.

- the QUIC transport sends them as `pid=` and `hostname=` key-value
  pairs at the end of the `AUTH` control line;
- the WebSocket/TCP transport sends them as the
  `X-Pangolin-Tunnel-Pid` and `X-Pangolin-Tunnel-Hostname` headers of
  the upgrade request.

Both are **optional**: a host that cannot name itself still makes a
tunnel. The gateway cleans the host name again on its own side — only
`[A-Za-z0-9._-]` survives and the result is cut at 64 characters —
because the gateway does not trust what a client says about itself
and the value ends up in the operator's page.

The two fields are **diagnostics**, never an identity: the tun's
process id says nothing about *which* session it is, and the host
name says nothing about *who* owns it. The gateway's own session id
is the only identity (see [the session registry](#the-session-registry)).

The remote address is **not** reported by the tun: the gateway
records the address it saw the connection come from.

## The tunnel's runtime

The tunnel's two services — the WebSocket/TCP accept loop and the QUIC
endpoint — run on a **runtime of their own**, which the gateway builds
for them (issue #347).

They used to share the **host runtime** with the ACME service, the
admin UI, the outbound dashboard channel and the signal handlers — a
runtime with **two** worker threads, because that work is dominated by
network I/O and a herd of idle OS threads would be worse than two
live ones. The tunnel did not fit that budget: a yamux session pumps
its own streams, every accepted connection is a task of its own, and
the QUIC endpoint drives its connections from a task of its own. Two
threads had to carry the tunnel's traffic **and** the admin UI's, and
the tunnel's traffic is the one a request is waiting for.

The tunnel runtime's thread count follows pingora's: the `workers`
configuration key when it is set, the CPUs the process may use
otherwise (`available_parallelism`, which honours a cgroup quota) — the
same number the worker plan derives, so the operator sizes the thread
budget **once**. No new configuration key: `workers` already means "how
many threads the gateway may use to carry traffic", and the tunnel's
threads are traffic threads.

The runtime is the gateway's **own**, not a second pingora service.
pingora builds one runtime per service, so a tunnel service would be a
second runtime anyway — and it would cost the three things the
generation switch depends on (see
[`graceful-reload.md`](graceful-reload.md)): a bind that fails has to
fail the **process**, the readiness handshake has to see every
listener bound, and the drain has to run in a defined order.

The shutdown token is the one the host runtime observes, and the
services' join handles are awaited by the host runtime's drain across
the runtime boundary. The order the drain relies on therefore holds:
the tunnel's accept loops have stopped **before** the sessions are
closed, and the QUIC endpoint goes down with them.

## Authentication

The WebSocket/TCP transport keeps the token in the upgrade request.
QUIC has no upgrade request to carry it in, so the tun opens a
control stream right after the handshake and writes:

```
tun → gateway:  AUTH <token> <name> <protocol-version>\r\n
gateway → tun:  OK <protocol-version>\r\n      (or)   ERR <reason>\r\n
```

The gateway validates the token against the `tun` table **before** it
opens any request stream on that connection. An invalid token closes
the connection and is logged the same way an invalid WebSocket token
is.

### When the gateway answers

The gateway answers the tun **after** it has accepted the session:

- QUIC: the session joins the registry, and only then does the
  gateway write `OK`;
- WebSocket/TCP: the session joins the registry, and only then does
  the gateway write `101 Switching Protocols`.

The order matters because the answer is the tun's signal that the
tunnel is up. A gateway that answered first and refused the session
afterwards would leave a tun that believes it is connected while the
gateway has dropped it — and that was exactly what happened before
issue #291, when a second connection under the same name was refused
*after* the first one had already been told `101`.

A connection the gateway refuses — a wrong token, an expired one, a
disabled node, a protocol version it does not speak — never carries a
success answer: the tun gets `ERR` or an HTTP error instead.

## The session registry

A **node** is the logical tunnel — the row in the `tun` table. A
**session** is one live connection to that node. Since issue #291 a
node can hold **several** sessions at once.

The reason is that the old "one session per name" rule refused the
wrong connection: a tun that restarts, whose network blips or whose
cleanup is slow produced a window in which the *working* connection
was the one that got refused, with `duplicate name: another session
for this tunnel node is already registered` on the row. A client
that reconnects while the old connection is still being cleaned up is
a perfectly normal thing.

So a node holds several sessions, and exactly one of them is the
**Active** session:

| | |
| --- | --- |
| **Active** | the session that carries the traffic. The forwarding path opens its streams on it, and the TLS ALPN callback reads its transport |
| **Standby** | every other session of the node. It is connected and ready, and it takes over when the Active session dies |

The rules:

- **The first session of a node becomes the Active one.** A session
  that arrives later never takes the traffic away from the session
  that already carries it — a reconnect must not interrupt the
  requests that are already running.
- **The Active session's death hands the traffic to a Standby.** The
  most recently established session wins; a tie — two sessions
  registered within the same clock tick — is broken by the highest
  session id, which is the later registration. The choice is
  deterministic, so two readers of the same state pick the same
  session.
- **A session that is closing is never picked.** A session the
  operator disconnected, or one the drain took the closer from, is on
  its way out and cannot carry a stream.
- **The removal is by session id.** A session that ends late — its
  cleanup runs after the tun already reconnected — removes only
  itself. It does not take the new session with it, and it does not
  undo the takeover that already happened.
- **The switch only affects the streams opened after it.** A stream
  that is already open — or that pingora has pooled — keeps the
  session it was opened on; only a new stream follows the new Active
  session.

### Where the registry lives

The registry is on the `App` (`pangolin_core::SessionRegistry`), not
in the gateway crate: the admin UI and the gateway are the same
process and share one `Arc<App>`, and the `/tun` page has to show the
sessions and let the operator act on them.

The state is in memory only. A session is a runtime fact, not a
configuration, so nothing here is a database migration.

The lock is a **sync** `parking_lot::RwLock`: the TLS ALPN callback
reads the Active session's transport inside the OpenSSL handshake, in
a sync C context, and cannot await. Every accessor copies what it
needs out and drops the guard before it returns.

### The closers

The transport trait has no `close`, and the two transports close
differently: a QUIC session needs a CONNECTION_CLOSE frame, a
WebSocket session needs its bridge task aborted. The gateway
therefore registers a **closer** per session and calls it when the
session is disconnected or the generation drains.

The closer is taken out of the registry **before** it is called:
closing a transport waits for the peer, and a lock held across that
wait would park every other session of the node.

The WebSocket closer has to **wake the waiter** as well. Aborting the
bridge task skips the end-of-session notification that task would
have fired itself — it is the last statement of the task — so the
closer notifies the waiter's channel itself. The notification stores a
permit, so it cannot be lost when it arrives before the waiter waits;
the waiter is enabled before the gateway's first await for the same
reason. Without both, a disconnected session would stay registered
forever: the node would have no Active session, every request through
it would fail, and no Standby would ever be promoted.

### What the operator sees

The `/tun` page lists the live sessions grouped by node: the session
id, the address the gateway saw it come from, the process id and the
host name the tun reported, the transport, the moment it registered
and whether it is the Active session or a Standby. Two endpoints let
the operator act on it:

- `POST /api/tun/{name}/sessions/{id}/activate` — make a session the
  Active one;
- `POST /api/tun/{name}/sessions/{id}/disconnect` — close a session.

The server decides, not the page: the request carries the node and the
session, and the registry checks that both exist and that the session
is usable. A session that has ended in the meantime is an error, not
a panic — and the error is **visible**: htmx swaps only a successful
response, so a refused action answers `200` with the message in the
fragment instead of a `4xx` that the browser would drop.

Disconnecting the **Active** session goes through the very same
failover a natural disconnect does. The client reconnects on its own
and comes back as a **Standby** — it does not take the traffic back
without being told to.

See [`docs/apis/admin.md`](../apis/admin.md) for the endpoints.

## The tun row's last connection error

A refused connection used to leave no trace outside the gateway's log:
the admin's `/tun` page said "offline", the sites behind the tun
answered 502, and the operator had to SSH to the gateway to learn why.
Since issue #285 the reason lives on the `tun` row itself, in four
columns added by the V18 migration:

| column | holds |
| --- | --- |
| `last_error` | the gateway's own technical wording. It may name the tun; it never carries the token or the token's sha256 |
| `last_error_kind` | one of the four kinds below |
| `last_error_at` | RFC-3339, when the gateway recorded it |
| `last_error_transport` | `quic` or `tcp` — the transport the attempt came in on |

`last_error_kind` is a **closed set**, so the dashboard can localise
and aggregate on it while the free text keeps the detail:

| kind | the gateway refused the connection because |
| --- | --- |
| `token_mismatch` | the name exists, but the presented token's sha256 is not the stored `token_hash` |
| `expired` | the token matched, but `expires_at` is in the past |
| `disabled` | the token matched, but the row is `enabled = 0` |
| `protocol_version` | the tun speaks a protocol version the gateway does not |

The `duplicate_name` kind is gone: since issue #291 a node holds
several sessions at once, so a second connection under the same name
is not a failure any more. A database that still carries the old
value shows it as it is — an identifier outside the closed set — and
the gateway never writes it again.

The rules around the four columns:

- **Only a failure the gateway can attribute to a row is recorded.** An
  unknown name, a malformed `AUTH` line, an upgrade request without
  `?name=`, a handshake that never completes and a database read that
  fails have no row to show it on — they stay in the log. A name the
  `tun` table does not hold never costs a write, because the tunnel
  port is usually public and anyone can send it names.
- **One write per name per ten seconds.** The throttle is process-local
  and keyed by the tun's name; a name that is already failing keeps the
  error it has, so a client retrying with a wrong token cannot turn the
  database into the bottleneck. The throttle map only ever holds names
  that have a row.
- **A successful connection clears all four columns** and sets
  `online`. The error describes the current failure, so there is no
  history and no "clear" button.
- **The tunnel path owns the columns.** `db::upsert_tun` does not write
  them, so an admin or dashboard write — which reads the whole row,
  changes a field and writes it back — cannot blank a recorded error.
  Rotating the token, toggling `enabled` or moving `expires_at` leaves
  it alone; the next connection attempt overwrites or clears it.
- **Recording is a side channel.** A throttled write, a missing row or a
  database that refuses the write only produces a log line; the
  handshake and the request path never see it. The writes run on the
  blocking pool, like every other database access.
- **The answer the tun receives does not change.** The gateway tells a
  wrong token and an expired one apart *internally*; both are still a
  401, a disabled tun is still a 403, and a database failure is still a
  500. The wire protocol is a published contract, and a finer answer
  would also tell a caller whether a name exists.

## What `tun.online` means

`online` says "this gateway has at least one live session for the
tun" — nothing more. Since issue #291 a node can hold several
sessions, so the flag follows the **node**: the first session that
registers sets it, a Standby that ends leaves it alone, and the last
session that ends clears it.

Two things used to break the flag:

- it was only written when a session registered or ended, so a gateway
  that was killed left every tun "online" for good;
- during a graceful reload the outgoing generation closed its sessions
  and wrote "offline" **after** the incoming generation had already
  registered the reconnecting tun.

So a generation marks every tun offline when it starts — before any
tunnel listener accepts — and a generation that is draining does not
write "offline" when a session ends. The cost is that a tun shows
"offline" for the moment between the handover and its reconnect.

Both `/tun` (the list page and the edit page) and the dashboard's
`TunView` show the recorded error next to the status: an offline tun
with an error gets a red badge and a disabled one keeps its amber
badge. See [`docs/apis/dash.md`](../apis/dash.md) for the view.

## The QUIC certificate and the tun's trust in it

The tunnel has no public hostname of its own, so the gateway generates
a **self-signed** certificate for its QUIC endpoint if it does not
have one, and stores it with the rest of its key material
(`{acme.cert_dir}/tunnel/`) so a restart does not change it. The
certificate's SHA-256 fingerprint is logged at startup:

```
tunnel: QUIC certificate fingerprint 3f2a… (…/certs/tunnel)
```

The tun has no certificate to install, so it trusts the gateway **on
first use**: the first successful QUIC connection accepts the
presented certificate and appends its fingerprint to a local pin
file. Later connections must present a certificate whose fingerprint
is in the list; otherwise the tun refuses the connection, naming the
pinned and the presented fingerprints and telling the operator how to
re-pin.

The pin file holds a **list**, so a deployment with several gateway
nodes — each with its own generated certificate — needs no manual
certificate copying. It lives next to the tun's configuration file
(`tun.yml` → `tun.<name>.<address>-<hash>.pins`), one fingerprint per
line, and an operator can edit it by hand.

The name carries the gateway's address and a short hash of it because
a tun may serve **several gateways at once** (see "One process, many
gateways" below). Each gateway gets its own pin file: the pin file is
a trust boundary, and a shared one would let a certificate that one
gateway presented be accepted for the other.

The first contact is the weak point of any trust-on-first-use scheme:
a middleman present at that moment would be pinned instead of the
gateway. Both sides log the fingerprint when the pin is created, so an
operator can compare the tun's log with the gateway's log afterwards.

The pinned certificate is **public** — it travels in the handshake —
so the pin alone would not be enough: the TLS handshake signature is
verified as well, which proves the peer holds the certificate's
private key. The fingerprint identifies the certificate; the signature
proves the key.

**A trust failure never falls back.** The tun falls back to the
WebSocket/TCP transport when the gateway cannot be *reached* (the
network blocks UDP), but not when it cannot be *trusted*: the fallback
is unencrypted, so falling back would hand the bearer token to
whoever is presenting the wrong certificate. The tun refuses, says so
in the log, and tells the operator to fix the pin — or to choose
`transport: tcp` deliberately if they want the downgrade.

## The fallback policy

At the start of a session the tun attempts QUIC. The attempt is
bounded by a five-second handshake timeout, so a network that silently
drops UDP costs five seconds rather than the connection hanging. On
failure the tun falls back to the WebSocket/TCP transport and stays on
it for the rest of the session — the transport is chosen **once per
session**, because switching transports with requests in flight would
need a rule for those requests.

The tun records the time of the failure and does not attempt QUIC
again for ten minutes, so a network that blocks UDP does not pay the
timeout on every reconnect; after ten minutes the tun probes again and
can return to QUIC by itself. The record lives next to the tun's
configuration file (`tun.yml` → `tun.<name>.<address>-<hash>.quic-fail`)
so it survives a restart. It is per gateway: one gateway's blocked
UDP must not keep another gateway's tunnel from probing QUIC.

The `transport` setting on the tun pins the choice (`auto`, `quic`,
`tcp`). `auto` is the default. The end-to-end tests pin it, because a
test that cannot pin the transport cannot tell a QUIC session from a
fallback session that silently happened.

## The client is single-instance per node

A **node** is the pair `(server, name)`: the name is the primary key of
one gateway's `tun` table, so the same name on two gateways is two
different nodes. The address is compared canonically — a host name is
case-insensitive and a trailing dot names the same host — so one node
cannot be listed twice under two spellings, and two spellings cannot
end up with two locks for it. Two `pangolin-tun` processes for the same node on
one machine fight over the same tunnel. The gateway refuses the second
one — it keeps the first session and records a `duplicate_name` error
against the tun row — but that is a *remote* symptom: the operator sees
a tun that connects and is dropped, over and over, and the gateway's
log is where they have to look to find out why. The client therefore
takes an **operating-system lock** on a per-node lock file before it
connects and holds it until the process exits; a second process for
the same node refuses to start and names the process it is fighting
with.

The lock file is named after the node —
`pangolin-tun-<name>-<address>-<hash>.lock` — so the lock of one
gateway's node and the lock of another's never meet.

The lock is a *file lock*, not a *lock file*: the kernel decides who
holds it. That has three consequences the operator cares about:

- a process that crashes, or is killed with `SIGKILL`, releases the
  lock immediately — the next start is not blocked by the corpse;
- the lock file may stay on disk forever; it is the *lock*, not the
  file, that decides who runs;
- the file's content — the pid the holder recorded — is a diagnostic
  only. It never takes part in the decision, so a stale pid in it
  cannot stop a start.

The lock is taken with `std::fs::File::try_lock` — `flock(LOCK_EX |
LOCK_NB)` on Unix, `LockFileEx(LOCKFILE_EXCLUSIVE_LOCK |
LOCKFILE_FAIL_IMMEDIATELY)` on Windows — which reports "somebody else
holds it" apart from "the system said no". The tun treats the two
differently: **a held lock takes that one entry out of the run** (that
is a local duplicate start), while a **system failure only warns**
and the tunnel keeps running without the single-instance guarantee.
An environment problem should not take a tunnel down.

The pid is a diagnostic, and it is not always there: on Windows a
byte-range lock denies every *other* process access to the locked
range, so the refused process cannot read the record at all. The
refusal says so instead of guessing — and the pid it does report is
the one the holder wrote, which can be out of date if the holder died
without rewriting it.

**The boundary.** The lock is per **node** and per **lock directory**
— two tuns whose configurations name different directories never
contend. The default lock directory is the platform's runtime
directory (`$XDG_RUNTIME_DIR` on Unix, `%LOCALAPPDATA%\Pangolin\lock`
on Windows). The runtime directory belongs to the user session, so two
users on one machine may each run a tun for the same node; the
`/tmp` fallback the Unix default uses is shared by everybody, and
there the second user's tun cannot even open the first user's lock
file — it runs without the lock, and the "one tun per node" guarantee
is gone. That is why the packaged service names its own `lock_dir`
(`/var/lib/pangolin-tun/lock`). The lock says nothing about *other*
machines — the same node on two hosts is the gateway's business, not
the client's.

See [`configuration.md`](../configuration.md#the-single-instance-lock-file)
for the `lock_dir` key.

## One process, many gateways

A tun may serve **several gateways at once**: `tun.yml` carries a list
of gateways, and the tun opens one tunnel session per entry. The
sessions share nothing but the process — the client is a plain value
around its settings, and the only process-wide state it has is the
idempotent installation of the rustls crypto provider, so several
clients run side by side in one runtime.

The sessions are independent:

- a gateway that is down takes only **its own** session down; the
  client reconnects it with the crate's own backoff and the other
  sessions do not notice;
- an entry whose instance lock is already held is skipped, and the
  other entries keep running — a duplicate start is a local fact about
  one node, not about the whole process. When every entry is held, the
  process has nothing left to do and exits non-zero;
- each entry carries its own transport, its own pin file and its own
  QUIC-failure record, because a gateway's UDP reachability and its
  certificate are facts about that gateway alone. Two entries must
  not name the same pin file — the loader refuses a configuration
  that does: the pin file is a trust boundary, and a shared one would
  accept a certificate one gateway presented for the other.

The wire protocol does not change: the gateway already serves any
number of tun clients, and one client connecting twice is two
sessions of the same node, exactly as before.

## The gateway's delivery path

`crates/ngx/src/proxy.rs` keeps its dispatch, but the tunnel arm
changed:

- The site lookup and `parse_backend_to_target` stay as they are, so a
  backend written `office:http://10.0.0.1:9000` still yields the tun
  name `office` and the target `10.0.0.1:9000`.
- For a tun backend, `upstream_peer()` returns an `HttpPeer` whose
  `PeerOptions.custom_l4` is a connector that opens a tunnel stream and
  writes the CONNECT instruction.
- The peer must be constructed with a **numeric** address, because
  `HttpPeer::new` resolves its argument eagerly and the target host is
  resolved by the tun, not by the gateway. The address carries the
  target's port; the host lives in the CONNECT instruction.
- `HttpPeer::group_key` is derived from the tun name, the target host,
  the target port and the scheme. `HttpPeer::hash` includes
  `group_key`, so two backends that differ only by host never share a
  pooled connection — otherwise a pooled stream opened for one backend
  would be handed to a request for another.
- The proxy policy runs in the gateway's `upstream_request_filter`,
  which pingora calls for every upstream request, tunnelled or not.
  The `Host` header and the `X-Forwarded-*` set a tunneled request
  carries are the same ones a direct request carries, and the tun
  applies nothing to the bytes it forwards.

### The connector is cached per backend

The peer of a tun backend carries a `custom_l4` connector, and the
connector is the thing that opens the tunnel stream. Building one per
request allocated two strings and an `Arc` on every request — for a
connector that never changes.

The gateway therefore keeps one connector per
`(tun, host, port, scheme)` in a cache that belongs to the proxy
(`AppProxy`) and dies with the generation. The cache needs **no
invalidation logic**, and that is a property of what a connector
holds: a connector holds the tun's **name**, not a session. The
active session is looked up when the connector **connects**, so a
cached connector is exactly as fresh as a new one — a tun that goes
offline and comes back is picked up by the next connect.

That is also why the cache cannot be keyed by the session: an active
session can be replaced by something outside the gateway's tunnel
code — an operator sets a node to *Active* in the admin UI — and a
cache that invalidated on a session change would have to reconcile
with the registry on **every** request to notice it, and would still
have a window in which the reconciliation is late. The cache holds the
backend's identity and an immutable connector: nothing the database
owns, and no session handle.

The lookup allocates nothing: the bucket is found with the peer group
key the peer computes anyway, and the bucket is compared entry by
entry against the four-tuple, so a hash collision cannot hand a
request another backend's connector.

The cache's **size** is bounded by the operator's configuration, not
by the traffic: the four fields come from the site's backend in the
routing index, never from the request's `Host`. A client cannot make
it grow, and it dies with the generation. Within a generation an
entry is never evicted, so re-pointing a site leaves the old entry
behind — a handful of strings each, which is why no invalidation
logic earns its keep.

### Why the tunnel stream is bridged onto a socket pair

pingora identifies a connection by its **file descriptor**
(`Stream::id()` → `getpeername`). A tunnel stream has none — it is a
yamux stream inside a WebSocket, or a QUIC bidirectional stream. The
connector therefore bridges the tunnel stream onto a **socket pair**
and hands pingora the socket end. That buys the whole socket
machinery: the fd check, the keep-alive handling and the connection
pool behave exactly as they do for a TCP backend.

The pair is a `socketpair(AF_UNIX)` (issue #348). It used to be a
loopback TCP pair — a fresh listener, a `connect`, an `accept` — and
that cost a **temporary port** on 127.0.0.1 per tunnel connection and
left the socket in `TIME_WAIT` for a minute after it closed. The
gateway keeps up to `min(workers × 256, 4096)` idle upstream
connections, and a backend that answers with `Connection: close` — or
a client that reconnects in a tight loop — therefore burned one
ephemeral port per request until 127.0.0.1 ran out of them. After
that every new tunnel connection failed with `Cannot assign
requested address` and the tunnel was unusable, with a single line in
the log to say so. An `AF_UNIX` pair has no port, no TCP state
machine and no `TIME_WAIT`, so the exhaustion cannot happen.

The pair is still **one pair per connection**, and it has to be: the
two ends belong to each other and to nothing else, so a request's
bytes cannot travel into another request's tunnel stream. A single
shared listener with a `connect` and an `accept` would be a
cross-request data leak — the accept order need not match the connect
order, because `connect` parks the task while it waits.

#### What the socket pair has to satisfy

- **The fd check has to hit.** pingora reuses a pooled connection
  only when the pooled socket's fd still belongs to the peer:
  `Peer::matches_fd` → `InetSocketAddr::check_fd_match` →
  `getpeername` on the fd. The tunnel peer's address is `0.0.0.0` — a
  source address, never a destination — and `check_fd_match` returns
  `true` for it as soon as `getpeername` succeeds; the address
  comparison is skipped. For an **unnamed** `AF_UNIX` socket
  `getpeername` does succeed: the kernel answers with a `sockaddr_un`
  whose path is empty, and nix decodes that into a `SockaddrStorage`
  without an error. The pool therefore hits, exactly as it did with
  the TCP pair.
  (`the_connection_pool_reuses_the_socket_pair` in
  `crates/ngx/src/tunnel/connector/tests.rs` pins it, and
  `real_e2e_tunnel_reuses_the_pooled_connection` in
  `tests/src/real_e2e.rs` shows it end to end — two requests, one
  backend connection.)
- **The half-close has to survive.** A close-delimited response
  carries no length, so the end of the socket is the end of the
  body — the bridge half-closes the socket when the tunnel stream
  ends. `shutdown(SHUT_WR)` on an `AF_UNIX` socket produces the
  end-of-file the peer reads, on Linux as it does on a TCP socket.
  (`the_bridge_half_closes_the_socket_when_the_tunnel_ends` pins
  it.)
- **TLS over the pair has to work.** The handshake runs on pingora's
  `Stream`, and the `SSL` layer reads and writes that stream without
  asking what it is underneath. pingora's `Stream` has a Unix variant
  (`RawStream::Unix`), so an `AF_UNIX` pair takes the same code path
  a TCP backend takes, with the socket underneath swapped.
- **The upstream address the operator sees does not change.** The
  tunnel peer's address was already the placeholder `0.0.0.0` — the
  backend's host is resolved by the tun, not by the gateway — and
  pingora never takes an address off the socket itself. What names
  the backend is the gateway's own records: the access log's
  `backend=tun:<name>` and the tun log's `target=<host>:<port>` rows
  (see [`tun-log.md`](tun-log.md)).

  One address the socket no longer has is its own **local** one: an
  unnamed `AF_UNIX` socket has nothing to report, where the loopback
  pair reported `127.0.0.1:<port>`. Nothing reads it today — the
  gateway records the tun and the target, and pingora's TCP-only
  probes (`tcp_info`, the socket buffer sizes) are not on this path —
  but a future field that wants the upstream socket's own address
  would find it empty.
- **The gateway is Unix-only, so the pair is `AF_UNIX` everywhere it
  runs.** tokio's `UnixStream` is Unix-only, and so is pingora's
  `RawStream::Unix` — but the question does not arise: `crates/ngx`
  does not build for a non-Unix target at all (`docs/release.md`:
  "There is no Windows `ngx` … a Windows ngx is a porting project, not
  a build target"), and `crates/ngx/src/reload.rs` uses the Unix
  process API unguarded. A port would carry the pair with it.
- **pingora's upstream machinery has no TCP-only assumption on this
  path.** The connector returns the socket through
  `PeerOptions::custom_l4`, so pingora's own dialer — the one that
  sets `SO_KEEPALIVE`, `TCP_NODELAY` and the keep-alive pool — never
  runs for a tunnel connection. The socket options that matter for a
  tunnel connection are the ones issue #337 set on the **tunnel's**
  transport. The two places that look at the socket itself —
  `check_fd_match` and the socket-status probe in `Stream`'s drop —
  both have a Unix branch.

### Nagle on the tunnel's own connection

The bridge's socket has no Nagle to disable: an `AF_UNIX` socket has
neither the algorithm nor the delayed acknowledgement, so the
gateway's two writes — a request's header and its body — go out as
they are made. The loopback pair needed `TCP_NODELAY` on both ends
for exactly that reason (issue #347), and the option went with the
TCP pair.

The tunnel's **own** connection still has Nagle disabled on the
gateway's end: the tun writes the upgrade request and the tunnel's
bytes after it, and the second write would otherwise wait for the
first one's acknowledgement.

The tun's **own** end of that connection still has Nagle on: the
`tun` crate turns the option off on the tun's connection to the
**backend** (0.4.1), not on the tunnel connection to the gateway. So
the tun→gateway direction of the fallback transport can still wait
for a delayed acknowledgement. Turning it off there is a change in
the published `pangolin-tun` crate, not in the gateway.

### The bridge is a userspace copy

The bridge copies the tunnel's bytes: it reads them out of the tunnel
stream and writes them into the socket pingora talks to. That is a
**copy in userspace**, and it is the price of the fd-based connection
machinery above — the bytes travel through the gateway's memory
instead of straight from the tunnel to the socket.

The copy buffer is 64 KiB per direction (issue #253). The buffer is
how much of the copy is in flight, so a bigger buffer means fewer
read/write pairs per kilobyte; it is a constant rather than a
configuration key because the configuration keys are a published
contract and a buffer size is not an operator's decision. The cost is
memory: a tunnel connection holds two of them, so a thousand
concurrent tunnel connections hold about 128 MiB of buffer.

The buffer is **not zeroed** (issue #347): it is a `BytesMut` whose
length is zero and whose capacity is 64 KiB, so the bridge reads into
the spare capacity of an allocation nobody ever wrote. A zeroed
buffer costs 64 KiB of memory traffic per connection per direction,
before a single byte is copied.

### What the splice cannot carry

A `file://` backend over a tunnel. The file lives on the tun's
machine and the tunnel only dials a `host:port`, so there is nothing
to relay. The gateway refuses such a backend with a 501 and a log
line. The **direct** `file://` path is unchanged.

### The status codes a failed tunnel produces

The tunnel path goes through pingora's upstream machinery, so its
failures surface as pingora's standard upstream statuses: **502** for
a tun that is not connected, that refuses the connection, or whose
session drops mid-request. The pre-#153 code answered **503** for a
tun that was not online; the distinction is gone, because the tunnel
no longer has a hand-written path that could pick its own status.

### A session that dies mid-request

A tunnel session that dies while a request is in flight is an
**error** on that request, not the end of a response.

The tunnel's byte stream ends when its session dies, and an
end-of-stream says "the tun finished sending". The tun would then
shut the backend socket's write side down, the backend would read the
request as cut short, and the `400` it answers to a request that never
carried its `Host` header would travel back as if the backend had
rejected the request. The tunnel's byte stream therefore reports the
death of a session as an **error**, and the gateway logs it:

```
tunnel: the tunnel stream failed: the tunnel session ended
```

The line is written **once per routing revision** — a session that
keeps dying is a condition the operator has to fix, not one that
needs a line per request. The tun log's `error_kind=stream_broken`
row keeps the per-request trace, and it names the tun and the target
the stream was dialled for, which the log line does not. The same
cadence applies to the line for a backend that refuses the
connection, and that line names the tun and the target itself. The
cadences are described in [`provider.md`](provider.md).

A request whose response has not started yet fails with the gateway's
own error — the **502** above — and never with the backend's answer to
a request the backend never received whole.

What the client sees depends on how the backend frames its response.
A response that is framed by its length (`Content-Length` or chunked)
is cut short by the session's death, and pingora reports the short
read as a broken upstream — the client gets the **502**. A response
that is **close-delimited** — no `Content-Length`, the body ends when
the connection ends — is the one shape pingora cannot tell apart from
a whole one: it reads the end of the connection as the end of the
body, so the client receives the truncated body under the backend's
own status. The gateway's log is what tells the operator that the
session died.

### The backend's path prefix

A tunnelled backend's URL may carry a path prefix
(`office:http://10.0.0.1:8080/apis`). The prefix is part of the
backend's identity, so the gateway prepends it to the upstream
request path — the CONNECT instruction only carries a `host:port`,
and the path is the request's own.

## Design choices

| Aspect | Choice | Rationale |
| ------ | ------ | --------- |
| Shape | A splice: raw bytes, one `CONNECT` instruction per stream | The middle box stops re-implementing HTTP, so the gateway's own stack serves every backend and the tun client stops embedding an HTTP client. |
| Transport | QUIC primary, WebSocket/TCP fallback | QUIC removes the nested-TCP penalty and encrypts the tunnel by default; the fallback keeps the tunnel working where UDP is blocked. |
| Serialization | None — raw bytes | The tunnel is a byte pipe; the gateway's HTTP stack does the framing. |
| Certificate | Self-signed, generated by the gateway, persisted | The tunnel has no public hostname of its own, and an operator should not have to obtain a certificate to run a tunnel. |
| Trust | Trust on first use, a **list** of fingerprints | The operator has no certificate to install on the tun, and a list keeps a multi-node deployment working without copying certificates between nodes. |
| Auth | `token` matched against the `tun` table | DB-driven; rotate by editing one row + `/api/reload`. |
| Multi-tenant | `tun_name` is the primary key on the gateway | Sites route via `backend: <tun_name>:http://…` |
| Reconnect | Exponential backoff (1 → 30 s, ×2 per failure) + ≤ 500 ms jitter; **resets to 1 s after a successful session** | Survives gateway restarts and network blips. |
| Transport choice | Once per session | Switching transports with requests in flight needs a rule for those requests; the tunnel reconnects on its own, so the next session re-decides. |
| Single instance | One tun process per node — the `(server, name)` pair — per lock directory, enforced with an OS file lock | Two processes for one node fight over the same tunnel, and the gateway's refusal for the second one is a symptom the operator has to read off the gateway. A kernel-held lock releases itself when the holder dies, so a crashed tun cannot block the next start. |
| Sessions | One tunnel session per gateway entry, all of them in one process | One machine can serve several gateways without a second service unit, and the sessions stay independent — a gateway that is down costs only its own session. The gateway already serves any number of tun clients, so the wire protocol does not change. |
| The socket the tunnel stream is bridged onto | A `socketpair(AF_UNIX)`, one pair per connection | pingora identifies a connection by its file descriptor, so the tunnel stream needs a socket underneath it. The `AF_UNIX` pair takes no port and leaves no `TIME_WAIT` socket, so a tunnel connection cannot exhaust the loopback's ephemeral ports (issue #348). The gateway is Unix-only, so there is no second implementation to keep in step. |

## Testing both transports

The end-to-end suite covers, with the real `pangolin-ngx` and
`pangolin-tun` binaries:

- a normal request over a tun pinned to `quic`;
- an endless response (SSE) over a tun pinned to `quic`;
- a WebSocket upgrade over a tun pinned to `quic`;
- the same request over a tun pinned to `tcp`;
- a tun whose QUIC attempt fails, serving the request over the
  fallback;
- a tunnel session that dies mid-request, answered with the
  gateway's own error;
- more concurrent long-lived responses than the QUIC stream limit
  used to allow, all served (see
  [How many streams a session carries](#how-many-streams-a-session-carries));
- a burst of concurrent requests over the fallback transport, with no
  stream broken;
- two requests to the same tunnelled backend over **one** upstream
  connection — the pool hits, so the tun dials the backend once (see
  [What the socket pair has to
  satisfy](#what-the-socket-pair-has-to-satisfy)).

Each test asserts the transport that was actually used, so a tun that
silently fell back cannot make the QUIC tests pass.

## Known limitations

### The window between the handshake and the request

Two moments decide whether a request crosses the tunnel, and they are
not the same moment.

- **At the handshake**, the TLS listener picks the protocol. The
  per-SNI ALPN callback in `crates/ngx/src/tls.rs` reads the tunnel
  classification of the published routing revision, resolves the tun
  that serves the SNI, asks which transport its live session runs on,
  and offers `h2` or `http/1.1`. The choice is made **once per
  connection**; ALPN is settled in the handshake and is not
  renegotiable.
- **At the request**, the proxy resolves the host in the routing table
  and parses `site.backend`: a `tun_name:` prefix sends the request
  into the tunnel, anything else dials the backend directly
  (`crates/ngx/src/proxy.rs`, `upstream_peer`).

Nothing binds the two. A connection keeps the protocol it negotiated
while its requests are routed by whatever the routing table says when
they arrive.

**The scenario.** An operator re-points a site from a direct backend
to a tunnel backend — `site.backend` changes from
`http://10.0.0.1:8080` to `office:http://10.0.0.1:8080` — while
clients still hold connections to it. The connections established
before the change negotiated `h2`, because the site was a direct site
then and the listener followed `tls.enable_h2` (the default). They
keep `h2` for their whole life. The next request on such a connection
is routed into the tunnel, and it now travels over the tunnel — over
the tunnel's `tokio-yamux` session when the tun is on the
WebSocket/TCP fallback. That combination is the one that trips the
stream-state race of issue #66 and answers `400 Bad Request: missing
required Host header` instead of the backend's response.

The window lasts **as long as the connection lives**: the client has
to reconnect before the new classification is consulted again. A
browser that reconnects negotiates `http/1.1` for the same host — the
fallback's policy — and the site works again. A connection that stays
idle never notices, and a client that already speaks HTTP/1.1 never
notices at all.

**Which tunnels are affected.** The hazard needs the *yamux* path, so
the tun's live session has to run on the **WebSocket/TCP fallback**. A
tun on **QUIC** carries one bidirectional stream per request and no
multiplexer, so an `h2` client connection is safe there — the
listener offers `h2` for a QUIC tunnel in the first place. The same
window opens when a tun *changes* transport: a tun that fails over
from QUIC to the fallback changes the policy for the next handshake
only, and the connections that already negotiated `h2` keep it.

**What the atomic publication does not buy.** The routing table and
the tunnel classification are published as one revision (see
[`routing-and-index.md`](routing-and-index.md)), so the handshake
path and the request path never read two different revisions. That
removes the *tearing* window — the one in which the routing table
already knew a site was tunnel-backed while the handshake still
classified it as direct (issue #212). It cannot remove this one: the
mismatch is not between two views of the configuration but between a
decision taken at handshake time and a decision taken at request time,
separated by the lifetime of the connection.

**Turning a site back.** Re-pointing a tunnel site at a direct backend
opens the same window without the failure: the connections that
negotiated `http/1.1` (a tunnel on the fallback) keep `h1` and are
served directly, which is correct but leaves the client on `h1` until
it reconnects.

### Directions for a fix

Both directions below change the gateway's protocol behaviour, so each
needs its own change, its own regression test and its own release
note. Neither may turn `h2` off globally: a direct site and a QUIC
tunnel both benefit from it, and this window does not reach them.

1. **Refuse the request on a connection that no longer matches.** The
   gateway sees a request on an `h2` client connection whose routing
   says "tunnel", and closes the connection instead of forwarding the
   request. The client reconnects, the handshake re-reads the
   classification, and the new connection negotiates `http/1.1`. This
   works on the **client ↔ gateway leg**: it makes the two decisions
   meet again by throwing the stale one away. What it costs is one
   failed request and one reconnect per affected connection, and it
   needs a rule for the idle case — a connection that sends no further
   request stays stale until it times out.
2. **Make the tunnel leg independent of the client leg.** The peer for
   a tunnel backend is pinned to HTTP/1.1 explicitly, and nothing
   about the client connection's protocol is allowed to shape what is
   written into the tunnel's byte stream. This works on the **gateway
   ↔ tunnel leg**: it removes the coupling between the two legs
   instead of catching the connection that slipped through, and it
   holds for every connection, established or not. Pinning the
   protocol alone is not enough to conclude that: the tunnel already
   writes HTTP/1.1 on the wire (the peer options default to it), and
   the race is still reachable through the window above — so a fix on
   this leg has to show that the client's `h2` cannot reach the
   `tokio-yamux` stream at all, not merely that the request bytes
   look like HTTP/1.1.
