# Pangolin features

[中文](./features.md)

Pangolin is a self-hosted reverse proxy with automatic HTTPS for multiple
domains and logs for verified crawlers such as Googlebot. Run it directly or
behind a CDN or load balancer. It can rate-limit HTTP requests by client IP,
restrict direct access to the origin, and reach private backends through its
own tunnel.

This guide explains what each feature does and where to find it in the local
admin UI. See the [installation and production checklist](./getting-started.en-US.md)
or [compare Pangolin with nginx and Cloudflare](./comparison.en-US.md).

## Four independent record channels

The gateway keeps four separate logs:

| Channel | What it answers | Where it lands | Admin UI |
| --- | --- | --- | --- |
| Access log | Which requests reached the gateway, live and historically | `access-YYYY-MM-DD.jsonl`, rotated daily at midnight UTC | `/logs` |
| Bot logs | Which verified bots requested which URLs, and what User-Agent they sent | `bot-YYYY-MM-DD.jsonl`, rotated daily at midnight UTC | `/logs/bots` |
| Referral log | Which external sites referred visits, and how many | `referer-YYYY-MM-DD.jsonl`, rotated daily at midnight UTC | `/logs/referers` |
| Tunnel log | Which requests the tunnel relayed and where it failed | In-memory ring buffer, **lost on restart** | `/logs/tun` |

The **Bot logs** page shows only verified bots, including search crawlers and
other recognized bots. See
[Crawler identification and per-site exemption](#crawler-identification-and-per-site-exemption).

## Core concepts

### Glossary

| Term | Meaning |
| --- | --- |
| **ngx** | The gateway process, `pangolin-ngx`. It listens for HTTP and HTTPS and proxies requests. |
| **tun** | The tunnel client, `pangolin-tun`. It runs on the private network and opens an outbound connection to the gateway. |
| **Tunnel node** | A tunnel client instance registered on a gateway. |
| **Direct path** | The gateway reaches the backend without a tunnel, even if a CDN is in front of the gateway. |
| **Tunnel path** | The gateway relays traffic through the tunnel client to reach a backend it cannot contact directly. |
| **site** | One backend and one or more domains. Each site has a `name` and a row in the `sites` table. |
| **domain** | A hostname bound to a site. It can be a single-level wildcard such as `*.example.com`. |
| **tun_name** | The tunnel node's name. A text name (for example `office`) that appears as the prefix of the `backend` field to select which tunnel node the traffic goes through. |
| **token** | The tunnel node's credential. The handshake compares its **SHA-256 digest** (the plaintext column is still kept in the database, so that downgrading to an older binary stays possible). |
| **backend** | The backend address, in the format `[tun_name:]url`. |

### The backend field format

Format: `[tun_name:]url`

**The split point is the first colon, not the last.** `home:https://10.0.0.5:443`
splits into `tun_name = home` and `url = https://10.0.0.5:443`.

No prefix → the direct path. A prefix → the tunnel path.

Supported URL schemes:

| Scheme | Behavior |
| --- | --- |
| `http://` / `https://` | Reverse-proxy to that address |
| `file:///` | The gateway reads a local directory itself and serves the files (**direct path only**) |

The `tun_name` rules:

- Use 1 to 32 characters from `[a-z0-9_-]`.
- Use at least one character other than a digit. Numeric-only names are
  reserved for legacy integer IDs.
- Pangolin stores and matches names in lowercase.
- An invalid backend address fails validation at startup, before the gateway
  handles requests.

Examples:

| Example | Meaning |
| --- | --- |
| `http://127.0.0.1:8080` | Direct |
| `https://x.example.com` | Direct, over HTTPS |
| `http://127.0.0.1:8080/admin` | Direct, with a path prefix |
| `office:http://192.168.1.100:8080` | Tunnel, relayed through the `office` node |
| `home:https://10.0.0.5:443` | Tunnel; the second colon is the port, not the separator |
| `file:///var/www/static` | Direct, serving a static directory |
| `office:file:///home/user/docs` | **Not supported**: the tunnel client opens network connections to a host and port. The gateway returns `501` for a file backend over a tunnel. |

The gateway's SQLite database holds fourteen tables. The field-by-field
description is in [the schema](./schema.md).

## Gateway capabilities

### Crawler identification and per-site exemption

A request counts as a verified bot only when **both** conditions hold:

1. the User-Agent marker matches byte for byte (case-sensitive, on a word
   boundary — a hyphen is a boundary, so `AdsBot-Google-Mobile` matches
   `AdsBot`, but `MyGooglebot` does not match `Googlebot`);
2. Pangolin verifies the client IP against the bot's address ranges (published
   or manually configured) or against its configured reverse DNS domains.

A matching User-Agent alone does not establish identity. If Pangolin cannot
verify the IP, the request is handled like ordinary traffic, without a bot
exemption. For Googlebot, checking published IP
ranges follows [Google's guidance for automated verification](https://developers.google.com/search/docs/crawling-indexing/verifying-googlebot).

**What you see in the admin UI:**

- On the site edit page, use **Bots subject to this site's limits** to opt
  selected bots into rate limiting. Verified bots are exempt by default.
- In **Bot logs**, the **Verification status** panel shows whether the
  verification sources are ready and flags any unavailable lists.

> Code: `crates/pangolin-core/src/bot.rs`, `crates/pangolin-core/src/ratelimit.rs` · Design: [knownbots.md](./design/knownbots.md)

### Bot logs and statistics

Use **Bot logs** to see which pages Googlebot crawled, which status codes it
received, and how long requests took. The same log includes other verified
bots and crawlers, including non-search bots.

**On disk:** under `log.bot.dir`, in a file named `bot-YYYY-MM-DD.jsonl`,
**rotated daily at midnight UTC** (not by size).
Each line is a flat JSON object:

```json
{"timestamp":"2026-11-18T09:14:22.180Z","host":"app.example.com","method":"GET","path":"/docs","status":200,"duration_ms":41,"backend":"direct:127.0.0.1:8080","client_ip":"66.249.66.1","bot_name":"googlebot","bot_vendor":"Google","bot_category":"search_engine","ua":"Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)"}
```

**What you see in the admin UI:**

- `/logs/bots` — a live stream via server-sent events (SSE), a summary, a
  ranking by bot, and the verification status panel;
- `/logs/bots/history` — browse the JSONL on disk, day by day;
- `/logs/bots/stats` — per-day statistics.

> Code: `crates/pangolin-core/src/bot_log.rs`, `crates/pangolin-core/src/bot_stats.rs` · Design: [bot-log.md](./design/bot-log.md)

### Per-site rate limiting and IP rules

Limits are configured **per site** and counted **per client IP**. They help
control HTTP request floods and other application-layer abuse at the gateway.
In a direct deployment, Pangolin uses the peer IP. Behind a CDN or load
balancer, select the matching provider so Pangolin can read the forwarded
client IP. Only rely on that header when your deployment restricts access to
trusted upstream proxies and those proxies set it correctly. See
[provider setup and header caveats](./design/provider.md).

- **Two independent dimensions**:
  - the **request count** per counting window (`req_limit` /
    `req_window_secs`);
  - the number of **distinct pages** per counting window (`page_limit` /
    `page_window_secs`). A "page" here is **path plus query string**:
    `/a?id=1` and `/a?id=2` are two different pages. Going over on either
    dimension is going over.
- **Both dimensions count content requests only**: a static asset (an
  image, a script, a stylesheet, a font, a media file or an archive) is
  counted by neither of them and occupies no slot — a client that only
  fetches images is not limited for fetching images.
- **IP allow / block rules** match a **single address** (`1.2.3.4`) or a
  **CIDR range** (`10.0.0.0/8`), and can apply **globally** or to **one site
  only**. The longest prefix wins, and at equal prefix length an allow rule
  beats a block rule.
- **Verified crawlers are exempt by default**, unless they are on that site's
  crawler-counting list.

**Rate limits and IP block rules return different responses:**

| Case | Status | Headers | Body |
| --- | --- | --- | --- |
| Over the limit | `429` | carries `Retry-After` (the seconds left in the window) | that site's own HTML page (the built-in default if none is configured) |
| Matches an IP block rule | `403` | no `Retry-After` | that site's own HTML page (the built-in default if none is configured) |

If the IP reputation check flags a rate-limited client's IP or User-Agent,
the gateway returns `403` instead of `429`. Verified bots are exempt from
this escalation.

**What you see in the admin UI:** the `/ratelimit` page has a table of the
**most-rejected clients**, each row carrying the **country, region, status,
count and the time it was first blocked**, plus a live list of blocked clients
across all sites. The counters themselves live in memory and reset on
restart; only the policy is persisted.

> Code: `crates/pangolin-core/src/ratelimit.rs`, `crates/pangolin-core/src/reputation.rs` · Design: [rate-limit.md](./design/rate-limit.md)

### Referral attribution

The referral log counts **top-level document navigations only**:

- the request must carry `Sec-Fetch-Dest: document`; when that header is
  absent, the `Accept` header is checked for `text/html`;
- counting subresources such as images and scripts would inflate referral
  totals because they can carry the same `Referer` as the page request;
- a navigation **inside the same site** is internal traffic and is not
  recorded. The test is "which site does the referring URL belong to", not
  "are the domain names equal".

Each row records the referring URL **with the query string stripped** (and the
fragment and any credentials as well). Files are written to `log.referer.dir`
as `referer-YYYY-MM-DD.jsonl` and rotate at midnight UTC.

**What you see in the admin UI:** `/logs/referers` (live, a summary and the
top 10 referrers), `/logs/referers/history` (browse the JSONL day by day) and
`/logs/referers/stats` (per-day statistics: hit count, distinct referrers,
distinct client IPs, and the distribution by referrer and by path).

> Code: `crates/pangolin-core/src/referer.rs`, `crates/pangolin-core/src/referer_log.rs`, `crates/pangolin-core/src/referer_stats.rs` · Design: [referer-log.md](./design/referer-log.md)

### Live traffic and the access log

The **access log** (`/logs`) shows recent gateway requests from an in-memory
ring buffer streamed to the browser over SSE. A background task writes
proxied requests to `log.access_log_dir` as `access-YYYY-MM-DD.jsonl` files
that rotate at midnight UTC. Forwarding does not wait for the disk write.

The **traffic panel** (`/traffic`) is a second set of in-memory counters, also
lost on restart:

- KPIs: RPS, requests since start, bytes out and in, error rate, p50 / p95 /
  p99 latency, in-flight requests;
- network: request count and bytes for the direct, tunnel, static-file and
  edge-cache paths, plus counts of TLS, streaming, WebSocket and unknown-host
  requests;
- status codes: 2xx / 3xx / 4xx / 5xx / other;
- two tables: by host (requests, bytes out, 4xx, 5xx, average duration) and by
  path (hits).

> Code: `crates/pangolin-core/src/events.rs`, `crates/pangolin-core/src/access_log.rs`, `crates/pangolin-core/src/jsonl.rs`, `crates/pangolin-core/src/traffic.rs` · Design: [access-log.md](./design/access-log.md), [traffic.md](./design/traffic.md)

### Gateway headers and origin protection

When gateway headers are enabled, Pangolin sends four headers to the backend:

| Header | Value |
| --- | --- |
| `P-Known-Bot` | The registry ID of a verified bot (for example `googlebot`); an **empty string** otherwise |
| `P-Client-Ip` | The normalized client IP |
| `P-Client-Country` | The client's country code; an empty string when unknown |
| `P-Client-Region` | The client's region code; an empty string when unknown |

When enabled, all four headers are present, although values may be empty.
`P-Known-Bot` carries a name, not `1` or `0`; the backend should check
whether the value is nonempty. Pangolin always strips incoming headers with
these names, even if the gateway headers are disabled in `/settings`.

**Origin protection** (`origin_guard`) helps prevent direct access to the
gateway behind a CDN or load balancer, even if the gateway's address is
known:

- the site allowlist combines manually entered ranges and any published ranges
  Pangolin obtains for the selected provider;
- the check uses the **TCP peer address**, not the client IP reported in a
  request header;
- an empty allowlist **allows** the request (fail-open) and logs a warning —
  **one per configuration revision**, not one per request;
- a request the guard rejects gets `403` (that site's own 403 page). It
  **never reaches the backend** and **never reaches the access log**.

**What you see in the admin UI:** `/settings` shows the global switch and
the total number of rejections. On the site edit page, use **Origin
protection** to inherit or override the global setting and add IP ranges.

> Code: `crates/pangolin-core/src/pgl.rs`, `crates/pangolin-core/src/provider.rs`, `crates/ngx/src/provider_ip.rs` · Design: [gateway-headers.md](./design/gateway-headers.md), [provider.md](./design/provider.md)

### Certificate issuance and the tunnel

The gateway handles automatic HTTPS **per domain**:

- every domain has its own `auto_issue` switch — on means the gateway issues
  and renews it automatically, off means the gateway never touches ACME for
  that domain and you upload the certificate by hand in the admin UI;
- every domain picks its own challenge kind: auto (DNS-01 when a DNS provider
  is linked, otherwise HTTP-01), `http-01`, `dns-01` or `dns-persist-01`. A
  wildcard domain cannot use `http-01` (RFC 8555 §8.3) — that is refused both
  at save time and at issuance time;
- the certificate files land under `acme.cert_dir`, named `{domain}` for ECDSA
  and `{domain}+rsa` for RSA, with mode 0600;
- public-site certificate issuance runs on the gateway, not the tunnel client.

Use the **self-hosted tunnel** to reach a private backend without opening an
inbound port on the tunnel client. Once a stream is established, the gateway
and the tunnel client relay bytes without interpreting the backend protocol:

- The gateway sends `CONNECT <host>:<port>` over the tunnel. The tunnel
  client replies `OK` or `ERR <reason>`; after `OK`, both sides relay bytes.
- there are two transports: **QUIC** (primary) and **WebSocket/TCP**
  (fallback). `transport: auto` (the default) tries QUIC first, falls back to
  WebSocket/TCP after a 5-second handshake timeout, and does not probe QUIC
  again for 10 minutes;
- QUIC uses a self-signed certificate the gateway generates itself and is
  trusted **on first use**: the fingerprint lives in the pin file next to
  `tun.yml` — `tun.<name>.<address>-<hash>.pins`, one per gateway — and both
  ends print the fingerprint in their logs so the two can be compared;
- the **WebSocket/TCP fallback is not encrypted** — the tun's bearer token
  crosses the network in the clear on that path. Set `transport` to `quic`
  if you need to prevent fallback to an unencrypted transport;
- authentication is `(name, token)`: the handshake hashes the token into a
  **SHA-256 digest** and compares it in a single SQL query (`SELECT enabled,
  expires_at FROM tun WHERE name = ? AND token_hash = ?`). No matching row is
  `401`; a disabled row is `403`;
- **one tunnel client can connect to several gateways at once**: the
  `gateways` list of `tun.yml` holds one entry per gateway, and each one
  gets its own session — a gateway that goes down takes only its own session
  down, and the others keep forwarding. A node's identity is the
  `(server, name)` pair, so the same `name` on two gateways does not
  collide.

**What you see in the admin UI:** the `/certs` page shows the certificate
status and the failure reason, and lets you upload a certificate by hand or
retry an issuance; the `/tun` page manages the tunnel nodes and their
`(name, token)` rows.

> Code: `crates/ngx/src/acme.rs`, `crates/ngx/src/tunnel.rs`, `crates/ngx/src/tunnel/quic.rs` · Design: [tunnel.md](./design/tunnel.md), [cert-link.md](./design/cert-link.md)

### The edge cache

The static asset cache is enabled by default, with a **64 MiB memory tier**
in front of a **1 GiB disk tier**. See [the configuration reference](./configuration.md).

- Only assets with extensions in `cache.types` are eligible.
- By default, an asset is cached on its **second** request (`min_uses` = 2,
  with a request-frequency half-life of one hour).
- The default TTL is one hour.
- The limit per object is **10 MB**, and the memory tier takes at most **1 MB**
  per object.
- Requests with a `Cookie` or `Authorization` header bypass the cache, so
  personalized responses are not shared across visitors.

**What you see in the admin UI:** the cache card on Overview, and
`POST /cache/clear` to empty it.

> Code: `crates/ngx/src/cache/` · Design: [cache.md](./design/cache.md)
