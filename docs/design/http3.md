# HTTP/3 on the public edge

> Status: implemented (issue #377).
> Code: `crates/ngx/src/http3/` (the module),
> `crates/ngx/src/tls.rs` (the shared certificate parse),
> `crates/pangolin-core/src/app.rs` (the provider lookup).

## The problem

The gateway's public listeners are TCP only: `addr.http` is plain
HTTP/1.1, `addr.https` is OpenSSL's TLS with an SNI callback and a
dynamic ALPN that picks `h2` or `http/1.1`. A client that speaks
HTTP/3 — `curl --http3`, a QUIC-native client, a mobile SDK — cannot
use the gateway at all.

pingora 0.9.1, the published release the tree depends on, has **no
HTTP/3**: `pingora-proxy` ships `proxy_h1.rs` and `proxy_h2.rs` and
nothing else. The tree does not fork pingora (AGENTS.md rule 7), and
pingora upstream is dormant, so a patch is not an option either.

What pingora *does* offer is a public seam for a downstream that is
neither h1 nor h2:

| API | Where |
| --- | ----- |
| `ServerSession::new_custom(Box<dyn SessionCustom>)` | `pingora-core/src/protocols/http/server.rs` |
| `HttpServerApp::process_new_http(&Arc<Self>, ServerSession, &ShutdownWatch)` | `pingora-core/src/apps/mod.rs` |
| `custom::server::Session` | `pingora-core/src/protocols/http/custom/server.rs` |

`process_new_http` is the executor's own entry point for a request:
the same `AppProxy`, the same upstream client, the same forwarding
decision as an h1 or an h2 request. The h3 module is a **transport**,
not a second proxy (invariant 1 and invariant 2).

## The shape

```
client ──QUIC/h3──▶ quinn Endpoint (UDP, SO_REUSEPORT, the https port)
   │  rustls handshake: SNI → provider gate → certificate
   ▼
h3::server → RequestStream → RequestHeader
   ▼
ServerSession::new_custom(Box::new(H3Session { … }))
   ▼
proxy.process_new_http(session, &shutdown)      ← pingora's public API
   ▼
the same AppProxy: request_filter → cache → upstream_peer →
upstream_request_filter → (HttpPeer's h1 client | the tunnel's
custom_l4) → response_filter → body
```

## The request

An HTTP/3 request carries no `Host` header: RFC 9114 §4.3 puts the
host in the `:authority` pseudo-header. The session therefore puts
the authority in the request's **URI** and leaves the header map
alone. The gateway's `effective_host` falls back to the URI's
authority when there is no `Host` header — exactly what it does for
an HTTP/2 request.

The request's version is `HTTP_3`. That is not a decoration:
pingora's executor reads it to know that this is not an HTTP/1.1
request — so it does not look for a `Host` header, and the gateway's
`upstream_request_filter` is the one that fills the header in.

The upstream request is HTTP/1.1. pingora's client speaks h1 and h2,
and almost no origin speaks h3, so the tunnel carries HTTP/1.1 bytes
and the origin sees an HTTP/1.1 request. The one thing the h3 path
adds is the `Host` header: the gateway's `upstream_request_filter`
fills it in when the upstream request has none, which only happens
for HTTP/3 (an h1 request always carries one, and pingora
synthesizes one for an h2 request).

### The request body

RFC 9114 §4.1 makes the `Content-Length` header **optional**: the
body is delimited by the DATA frames and ends with the stream's FIN.
A client that streams an upload (a file, a JSON patch) sends no
length at all.

So "no `Content-Length`" does not mean "no body". The session asks
two questions, in this order:

1. a `Content-Length` decides it — zero is no body, anything above
   zero is a body;
2. without one, the **method** decides it. `POST`, `PUT`, `PATCH` and
   `DELETE` may carry a body; `GET`, `HEAD`, `OPTIONS`, `TRACE` and
   `CONNECT` do not (RFC 9110 §9.3).

The second question is what keeps the framing the same as on the h1
path: a `GET` without a length has no body on h1 either, so the
upstream request is framed the same way on both paths. A `POST`
without a length may have one, and the upstream request is then
chunked-framed — the HTTP/1.1 way of saying "a body of unknown
length".

The body itself is read under a **60-second read timeout** — the
same default pingora's own HTTP/1.1 session carries. A client that
opens a stream and then stalls must not pin a request task, its
connection and a worker for ever: the transport's keep-alive keeps
the connection open, so the QUIC idle timeout never fires.

## The provider gate

A site behind a front CDN or a load balancer never sees HTTP/3: the
front end terminates the client's connection itself and talks h1/h2
to the origin. Offering h3 to such a site would be a **false offer**
— the client would try, fail and fall back, on every connection.

So the QUIC handshake resolves the SNI to the site's **effective**
provider (`App::provider_for_host`, the same inheritance chain the
request path uses) and refuses the handshake unless the provider is
`direct`. The gate runs **before** the certificate lookup, so a
refused handshake does not even touch the key material, and it logs
the provider it refused for.

A host no site owns is refused too: there is nothing to serve.

## The certificate: one parse, two representations

The TCP handshake installs the certificate through OpenSSL; the QUIC
handshake presents it through rustls. Two parsers, one blob — and
two caches would be two truths about the same key material, which
could drift (a renewal that reaches one and not the other).

So the parsed-certificate cache (issue #328) holds **one** entry per
cert primary domain, and the entry carries **both** representations:

| Field | What it is |
| ----- | ---------- |
| `leaf`, `chain`, `key` | the OpenSSL objects the TCP handshake installs |
| `rustls` | the rustls `CertifiedKey` the QUIC handshake presents |

Both come from **one** parse: `crate::tls::parse_blob` is a pure
function over the blob's text, and both callers use it.

`rustls` is an `Option`. A key rustls' provider cannot use (a DSA
key, say) must not cost the OpenSSL path its certificate: the parse
logs the reason, the TCP handshake keeps working, and only the QUIC
handshake is refused.

The QUIC resolver is **synchronous** — rustls' `ResolvesServerCert`
runs inside the handshake and cannot await. A cache hit is two map
lookups and no file system call, exactly like the TCP path. A miss
costs one **blocking** read of the blob: the price of a cold
certificate on the QUIC path, paid once per certificate.

The read runs on the endpoint's driver task, so a **slow** `cert_dir`
(one on a network filesystem, or a cold page cache) holds the
endpoint's packet processing for the length of the read. That is the
price of the synchronous resolver, and it is paid once per
certificate — the endpoint is warm from the second handshake on. If
it ever shows up in a load test, the remedy is to publish the parsed
certificate when the ACME client writes the blob and to warm the
cache at startup, so that the handshake never reads the disk at all.

## The port

The endpoint binds the **same port number** as `addr.https`, over
UDP. TCP and UDP are separate port spaces, so the two coexist and no
new configuration key is needed.

The socket asks for `SO_REUSEPORT` **before** the bind (the gateway
binds it itself — `crate::reuseport::bind_udp` — because quinn's own
`Endpoint::server` binds the socket itself and cannot be told to ask
for the option). Two generations of the gateway can therefore hold
the port at the same time during a handover (issue #233).

The UDP port does **not** go into `reload::listener_ports`: that
table reads the TCP listening sockets out of `/proc`, and a UDP
socket is not in it. The handover relies on the **strict bind**
instead — see below.

## The handover

The incoming generation of a handover may **not** come up without its
HTTP/3 endpoint: a silent downgrade would push every h3 client onto
TCP for good, and the handover would look like it worked. So the
handover generation's bind failure is fatal — the process refuses to
take over and exits with a non-zero code. This is the same posture
the tunnel's QUIC endpoint takes (`QuicService::new_strict`).

The **first** generation of a fresh start only warns: a network that
blocks UDP must not stop the gateway. h1/h2 keep serving.

At the end of the drain the endpoint is closed **explicitly**: the
UDP socket leaves the `SO_REUSEPORT` group, so no QUIC handshake is
left pointing at a socket nobody answers.

The order is:

1. the accept loop stops, and the endpoint **drops its server
   configuration**. The socket is still in the `SO_REUSEPORT` group,
   so the kernel keeps hashing new connections to it; quinn would
   answer their handshakes and queue them for an accept that never
   comes, and the client would hang until its own timeout. Without
   the server configuration quinn answers with a stateless reset
   instead: the client fails at once and retries against the
   incoming generation.
2. the connections stop accepting new requests — the generation is
   draining — and the in-flight ones are awaited (bounded by the
   drain's own deadline).
3. the endpoint closes.

## The runtime

The endpoint runs on the gateway's **data-plane runtime** — the
second tokio runtime the tunnel's services run on
(`runtime::build_tunnel_runtime`). No new thread is created for it:
the thread count of the process does not change (issue #377, R12).

### The known risk: one pool, two runtimes

The TCP path and the h3 path share **one** `HttpProxy` — one
`AppProxy`, one upstream client, one keepalive pool (issue #377,
R8). A second proxy would double the pool and break the global cap
of `min(workers × 256, 4096)` (I-33 in
[reverse-proxy.md](reverse-proxy.md)).

The consequence is that the upstream keepalive pool is used from two
runtimes: pingora's own runtime and the data-plane runtime. A socket
that one runtime created may be reused by the other. Tokio supports
this ("the socket is bound to the runtime that created it", but the
registration lives in that runtime's I/O driver, which stays alive
for the life of the process), but it is not a documented guarantee.

**The fallback**: if the e2e suite or a production load shows a
problem, give the h3 path its own `HttpProxy` and split the
keepalive budget in half — the global cap still holds, at the price
of one `AppProxy` and one upstream client.

## The configuration

| Key | Type | Default | What it does |
| --- | ---- | ------- | ------------ |
| `tls.enable_h3` | `bool` | `true` | Bind the HTTP/3 endpoint and serve HTTP/3 on it. |
| `tls.alt_svc_port` | `u16` | unset | The UDP port the **client** reaches; advertised in the `Alt-Svc` response header. |

`addr.https` decides whether there is an endpoint at all: `":0"` or
an empty address means no port to mirror, so the endpoint does not
start (issue #377, R5).

`alt_svc_port` is unset by default, and an unset value means the
gateway advertises **no** `Alt-Svc` header at all. The gateway cannot
know which port the client sees — a front load balancer may have
rewritten it — and advertising a wrong port would make every client
try a dead endpoint before it falls back to TCP. The operator says
which port it is.

The `Alt-Svc` header is written only for a site the client talks to
**directly** (the same provider gate as the handshake): a site behind
a front CDN never sees the client, so an `Alt-Svc` would send it to a
port the front end does not serve.

It is written only when the endpoint is **actually bound**, too: the
operator's port and the configuration's switch say nothing about
whether the socket could be taken. A gateway that advertises an
endpoint it does not have sends every client to a dead UDP port
before it falls back to TCP — for the whole `ma` window.

```
Alt-Svc: h3=":443"; ma=300
```

`ma` is 300 seconds: the window in which a client remembers the
advertisement. It is bounded, so a UDP port that later becomes
unreachable stops being tried after five minutes.

## What is deliberately not here

- **No HTTP/3 upstream.** pingora's client speaks h1 and h2, and
  almost no origin speaks h3.
- **No WebSocket over HTTP/3** (RFC 9220). The `h3` crate does not
  implement it. An upgrade request on h3 is refused with a `400` and
  a body that says why; the same site still upgrades over HTTP/1.1
  (issue #377, R9).
- **No 0-RTT.** A proxy's `POST` is not safe to replay, and the
  early data is granted per stream, not per method. rustls'
  `max_early_data_size` defaults to 0, so the early data is refused
  (issue #377, R11).
- **No DNS records.** The gateway publishes no HTTPS/SVCB record; the
  operator's DNS says where the gateway is.

## What an upgrade changes

`tls.enable_h3` is **on** by default, so an existing deployment that
upgrades starts a UDP listener on the port number of `addr.https` —
a port it never asked for. Two consequences:

* the firewall has to let the UDP port through, or the clients fall
  back to TCP (silently, and correctly);
* the **handover** refuses to happen when the UDP port cannot be
  bound. A generation that comes up without its HTTP/3 endpoint
  would push every h3 client onto TCP for good, and the handover
  would look like it worked. An operator whose environment cannot
  bind the port therefore sets `tls.enable_h3: false`.

## What the operator has to do

The gateway speaks HTTP/3 over **UDP** on the HTTPS port number. A
firewall that opens the TCP port and blocks the UDP port leaves the
gateway on HTTP/1.1 and HTTP/2 — silently, but correctly.

So: **open the UDP port of the HTTPS listener** next to its TCP
port. The same is true of the tunnel's QUIC endpoint, which is why
the two share the advice.
