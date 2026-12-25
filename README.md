# 🦔 Pangolin — an SEO-oriented, self-hosted reverse-proxy gateway

[中文](./README.zh-CN.md)

Pangolin is an SEO-oriented, self-hosted reverse-proxy gateway: a reverse proxy that runs on your own machine, terminates HTTP/HTTPS and distributes the requests by hostname to your sites. Over TCP it speaks HTTP/1.1 and HTTP/2, and the public edge also serves HTTP/3 — over UDP, on the same port number as the HTTPS listener; browsers only discover that endpoint when `tls.alt_svc_port` is set, because the gateway advertises no `Alt-Svc` by default; a site behind a CDN has its HTTP/3 terminated by the CDN, and the gateway itself sees TCP only. The sites do not have to live on the same machine as the gateway — a backend can be reached through a tunnel node on another network. It can also stand in front of a CDN all by itself and act as one more layer of CDN.

Both placements work: with no CDN in front, the gateway stands at the front on its own as a **first-level gateway**; behind Cloudflare or another CDN it is a **second-level gateway** — the CDN absorbs the DDoS, Pangolin stops the CC. Before it forwards anything, the gateway answers the three questions only an operator really has: is this visitor a genuine search-engine crawler, has this source IP already saturated the site, and which external site did this visit come from? With the default configuration every decision, every limit and every record happens on that machine — **your data never leaves your infrastructure**. The one exception is the optional central dashboard: once you connect it, the configuration and the certificate state are synchronised to the dashboard, and the node still dials out — it opens no management port.

## Are you running into these too?

- **"Did Googlebot or Baiduspider crawl the site last night, and which pages did they get?"** Google Search Console and Baidu's Search Resource Platform each lag by a day or two, and each only sees its own engine; Cloudflare gives you no per-request crawler log. The only way to get today's crawler log is to grep your own access.log by hand, or to pay for a tool that parses nginx logs after the fact.
- **"I want rate limiting against CC attacks — how do I do that without blocking Googlebot and losing my rankings?"** A WAF or a JS challenge that stops Baiduspider and costs you indexed pages is a well-known accident in the SEO world: the harder the defence, the faster the rankings fall. Behind a CDN it is worse — every request comes from a CDN node, so a limit on the peer address amounts to blocking Cloudflare itself.
- **"I run multiple sites on one server, but the CDN can only point every domain at one IP — how do I do multi-site?"** The internal routing and the certificates are yours to maintain, in a pile of hand-written nginx server blocks.
- **"Once the origin IP leaks, anybody can bypass the CDN and hit my origin directly."** Machine rooms and scanners collect origin addresses all day; once one leaks, the CDN layer in front of you is worth nothing.

## What this is

Pangolin is a reverse-proxy gateway: it terminates HTTP/HTTPS and distributes the requests by hostname to your sites. Both placements share the same crawler identification, the same rate limiting and the same records.

```
First-level gateway:  visitor → Pangolin (stops CC) → site A / site B / site C
Second-level gateway: visitor → Cloudflare / any CDN (absorbs DDoS) → Pangolin (stops CC) → site A / site B / site C
```

It is not another proxy that only forwards requests: before forwarding, it recognises the crawler, does the rate-limit arithmetic and notes where the referral came from. It has four record channels, each answering a different question, so each is stored and read on its own:

| Channel | What it answers | Where it lands | Admin UI |
| --- | --- | --- | --- |
| Access log | What is hitting the gateway right now; who was hitting it yesterday | `access-YYYY-MM-DD.jsonl`, rotated per UTC day | `/logs` |
| Crawler log | Which crawlers fetched what, and with which User-Agent | `bot-YYYY-MM-DD.jsonl`, rotated per UTC day | `/logs/bots` |
| Referral log | Which external sites sent the traffic, and how much | `referer-YYYY-MM-DD.jsonl`, rotated per UTC day | `/logs/referers` |
| Tunnel log | What happened on the tunnel side: what was relayed, and where it failed | In-memory ring buffer, lost on restart | `/logs/tun` |

## The model in one minute

Four words carry the whole model:

| Word | What it is |
| --- | --- |
| **site** | One row of the `sites` table, identified by `name`: one backend, one or more domains |
| **domain** | A hostname bound to a site — an exact name, or a wildcard with **one** leading `*` label |
| **backend** | The site's upstream, written `[tun_name:]url` |
| **tun_name** | The name of a tunnel node; it is the `backend` prefix that routes the traffic through that node |

A **domain** is an exact hostname or a wildcard with a single leading `*` label: `*.example.com` is accepted, `*.*.example.com` and `foo.*.com` are not.

A **backend** is written `[tun_name:]url`: a string that starts with a scheme (`http://`, `https://`, `file:///`) carries no prefix, and anything else is split at the **first** colon — `home:https://10.0.0.5:443` means the tunnel node `home` and the url `https://10.0.0.5:443`. The schemes are `http://` and `https://` (reverse-proxied to that address) and `file:///`, a local directory the gateway reads itself and serves as static files — direct path only. A `file://` backend behind a tunnel is refused with `501`: the tunnel relays bytes to a host and a port, and a local file has neither.

A request is resolved by normalising the `Host` header (strip the port, lower-case it), looking the name up **exactly**, and — on a miss — walking the **wildcard** one label at a time from the left: `foo.bar.example.com` tries `*.bar.example.com`, then `*.example.com`, then `*.com`. The first hit wins, so the longest suffix is preferred. The certificate side is stricter: a wildcard over a bare TLD (`*.com`) is never certificate-linked, so such a domain routes but never serves TLS.

- Design document: [docs/design/routing-and-index.md](./docs/design/routing-and-index.md); the `backend` field format is in [docs/features.en-US.md](./docs/features.en-US.md)

## What the gateway does for you

Below are ten things a plain reverse proxy does not do and an operator actually needs. Each one states **what it does**, **where you see it in the admin UI** and **which design document carries the detail**.

### Knowing who is coming

#### 1. Crawler double verification and per-site exemption

The crawler marker in the User-Agent has to match byte for byte (case-sensitive, on word boundaries) **and** the client IP has to belong to that crawler's address space — the vendor's published ranges, or a reverse-DNS name that matches the crawler's domain list; only when both hold is the crawler verified. A request that satisfies the User-Agent alone is forged and is treated as an ordinary visitor — it still counts against the rate limit and still lands in the access log. Verified crawlers are exempt from a site's rate limit by default, and the "crawlers to count against the limit" list on the site edit page can name a registry id to put one back under the limit.

- Admin UI: the crawler list on the site edit page; the verification panel on `/logs/bots`
- Design document: [docs/design/knownbots.md](./docs/design/knownbots.md)

#### 2. The crawler log

Only verified crawlers are logged — the gateway does its own **crawler log analysis**. Every line lands in a `bot-YYYY-MM-DD.jsonl` file under `log.bot.dir`, rotated per UTC day, and carries `timestamp` / `host` / `method` / `path` / `status` / `duration_ms` / `backend` / `client_ip` / `bot_name` / `bot_vendor` / `bot_category` / `ua`; a request that carried a `Referer` header adds a `referer` field.

- Admin UI: `/logs/bots` (live SSE push + summary + crawler ranking + verification panel), `/logs/bots/history`, `/logs/bots/stats`
- Design document: [docs/design/bot-log.md](./docs/design/bot-log.md)

![The admin UI's /logs/bots page: hits, URLs and the last status code per crawler](./docs/images/bots-log-admin.png)

#### 3. The gateway headers

The gateway adds four headers of its own to the backend request: `P-Known-Bot` (the registry id of the verified crawler, an empty string when the visitor is not a crawler), `P-Client-Ip`, `P-Client-Country` and `P-Client-Region`. The values are always there (possibly empty), a client-supplied header of the same name is stripped unconditionally, so the backend always sees the value the gateway wrote. Turn the master switch off on `/settings` and the four headers are no longer sent — their names are still stripped.

- Admin UI: the master switch on `/settings`
- Design document: [docs/design/gateway-headers.md](./docs/design/gateway-headers.md)

### Keeping the floods out

#### 4. Per-site rate limiting

Two dimensions that are independent of each other: the number of requests per window (`req_limit` / `req_window_secs`) and the number of distinct pages per window (`page_limit` / `page_window_secs`, where a "page" is the path plus the query string) — exceeding either one is over the limit. Counting is by client IP, and static assets count in neither dimension. The IP allow and block rules match a single address or a CIDR, can be global or scoped to one site, longest prefix first, and on equal length an allow rule beats a block rule. Over the limit is `429` with a `Retry-After`; a blacklist hit is `403`; each site can carry its own HTML body; and the IP reputation judgement can escalate a `429` into a `403` — verified crawlers are never escalated.

**Whether the limit counts the real visitor or the peer is a matter of the provider.** Set the site's provider (or the global default) to one of the front CDNs / load balancers in the registry (`cloudflare`, `custom_lb` and the rest — the values are in [docs/design/provider.md](./docs/design/provider.md)) and the gateway reads the **real visitor IP** that CDN sends, so the CDN nodes never enter the rate-limit list. The default, `direct`, counts the TCP peer address instead — sit behind a CDN without changing the provider and you are rate-limiting the CDN's nodes.

That assumes the header can be trusted: some providers need a switch on the CDN side (Fastly's geo headers, CloudFront's AllViewer, Akamai's "Send True Client IP Header", Aliyun ESA's Managed Transform), some do not overwrite a client-supplied header at all (Fastly), and some degrade the visitor address to /24 granularity (CDN77) — the caveats and the fixes are in [docs/design/provider.md](./docs/design/provider.md).

- Admin UI: `/ratelimit` (the table of the most-rejected clients: country, region, status, count and first rejection time); the home page's live "Blocked clients" card
- Design document: [docs/design/rate-limit.md](./docs/design/rate-limit.md)

#### 5. The origin guard

Every site has an allowlist: the ranges you entered by hand, unioned with the ranges the site's front CDN publishes. The check runs against the **TCP peer** address, never against the visitor IP — that one comes from a header a client can forge, the peer address cannot. An empty allowlist lets everything through (fail-open) and logs a warning; a request that is not on the list gets a `403`, never reaches the backend and never enters the access log.

- Admin UI: `/settings` (the master switch and the running count of rejections), the tri-state selector on the site edit page (inherit / off / on) and the field for the manual ranges
- Design document: [docs/design/provider.md](./docs/design/provider.md)

### Seeing who hit what, and where it came from

#### 6. The live access log, the traffic panel and the tunnel log

`/logs` is an in-memory ring buffer pushed over SSE, and every proxied request also leaves one JSONL line in `access-YYYY-MM-DD.jsonl`; `/traffic` gives the RPS, the request count since startup, the outbound and inbound bytes, the error rate, the p50 / p95 / p99 latency and the number of requests in flight, the request and byte counts of the direct, tunnel, static-file and edge-cache paths, the TLS / streaming / WebSocket / unknown-host counters, the 2xx–5xx spread, and the tables by Host and by Path; `/logs/tun` records what the tunnels relayed and at which step they failed. The traffic panel and the tunnel log live in memory only and are lost on restart; the access log also survives it on disk.

- Admin UI: `/logs`, `/traffic`, `/logs/tun`
- Design document: [docs/design/access-log.md](./docs/design/access-log.md), [docs/design/traffic.md](./docs/design/traffic.md), [docs/design/tun-log.md](./docs/design/tun-log.md)

#### 7. Referral attribution

Only top-level document navigations are counted: the request has to carry `Sec-Fetch-Dest: document`, and without that header the gateway looks at whether `Accept` contains `text/html`. A navigation inside the same site is internal traffic and is not recorded. The log lands under `log.referer.dir` in files named `referer-YYYY-MM-DD.jsonl`, rotated per UTC day, and each line records the source URL with the query string, the fragment and the userinfo stripped. Crawlers and plain API clients count too — no JS beacon involved.

- Admin UI: `/logs/referers` (live + summary + top 10 sources), `/logs/referers/history`, `/logs/referers/stats`
- Design document: [docs/design/referer-log.md](./docs/design/referer-log.md)

### Getting it delivered

#### 8. Automatic certificate issuance

Every domain has its own `auto_issue` switch, and every domain picks its own challenge method: automatic (`dns-01` when a DNS provider is configured, `http-01` otherwise), `http-01`, `dns-01` or `dns-persist-01`; a wildcard domain cannot use `http-01`. The certificate files land under `acme.cert_dir` — the ECDSA one is named `{domain}`, the RSA one `{domain}+rsa`, both mode 0600 — and issuance happens on the gateway only: a **standalone** node signs its own certificates, while in **cluster mode** the **dashboard decides** whether an issuance happens (it grants the permit), the node runs its own ACME engine and installs what the dashboard hands down.

- Admin UI: `/certs` (the state and the failure reason, manual upload, retry)
- Design document: [docs/design/cert-link.md](./docs/design/cert-link.md) (the domain → cert link); the switches and the challenge kinds are in [docs/schema.md](./docs/schema.md)

#### 9. The self-hosted tunnel

Bytes are spliced: the gateway writes `CONNECT <host>:<port>`, the tun answers `OK` or `ERR <reason>`, and from then on the bytes go through unchanged. Two transports: QUIC is the primary one, WebSocket / TCP is the fallback. With `transport: auto` the tun tries QUIC first, falls back to WebSocket / TCP when the handshake times out after 5 seconds, and does not probe QUIC again for 10 minutes. QUIC uses the gateway's self-signed certificate and a trust-on-first-use handshake, and the fingerprint is kept in a pin file on the tun side, named after the gateway — one file per gateway. Authentication is `(name, token)`: the handshake compares a SHA-256 digest of the token, a row that does not match gets `401` and a disabled one gets `403`. One tun process can hold several gateways at once (the `gateways` list in `tun.yml`), and a node's identity is the pair `(server, name)`.

- Admin UI: `/tun` (the tunnel nodes and their `(name, token)` rows)
- Design document: [docs/design/tunnel.md](./docs/design/tunnel.md)

#### 10. The edge cache

On by default: a 64 MB memory tier in front of a 1 GB disk tier; only static-asset extensions are stored; the hotness threshold is the second request, so that is when an object is stored (`min_uses` = 2, with a hotness half-life of one hour); the default TTL is one hour; the limit per object is 10 MB, and the memory tier accepts at most 1 MB per object.

- Admin UI: the cache card on the home page + `/cache/clear` to empty it (POST)
- Design document: [docs/design/cache.md](./docs/design/cache.md)

## HTTP/3 on the public edge

The gateway terminates HTTP/3 itself, over **UDP on the same port number as `addr.https`** — the port number is not a setting of its own. Only the sites whose provider is `direct` are served: a site behind a front CDN never sees the client, so the handshake for it is refused. The switch is `tls.enable_h3` (default `true`), and the endpoint does not start at all when `addr.https` carries no port.

`tls.alt_svc_port` is **unset by default**, which means the gateway advertises **no `Alt-Svc` header at all**. The gateway cannot know which port the client reaches — a front load balancer may have rewritten it — and a wrong port would send every client to a dead endpoint before it falls back to TCP. Set it to the UDP port the client reaches, and the whole advertisement is one header:

```
Alt-Svc: h3=":443"; ma=300
```

- Design document: [docs/design/http3.md](./docs/design/http3.md)

## Reloading without a gap

`systemctl reload pangolin-ngx` (or `pangolin-ngx --reload`) sends `SIGUSR2` to the supervisor. The supervisor starts a **second generation**, waits for it to bind every listener, and only then lets the running one drain away — the port is never without an owner. The default budgets are 30 s for the incoming generation to become ready and 20 s for the outgoing one to drain. A handover that fails leaves the running gateway exactly as it was. One cause of a handover that never succeeds: with the default `tls.enable_h3: true` the incoming generation must also bind the HTTP/3 endpoint, and a UDP port it cannot take is fatal for it (a fresh start only warns). A host that cannot bind that UDP port needs `tls.enable_h3: false`.

`pangolin-ngx --check` validates a configuration offline: it binds no port, starts no service and writes no PID file, and **a successful check prints nothing — the exit code is the answer**. It is **not** a read-only operation, though: it follows the real startup, so it opens the database — which applies the pending migrations — and reconciles the certificates on disk. Run it while the gateway is stopped, and from the service's working directory, where the database lives.

The PID file defaults to a path derived from the configuration file's own path: `ngx.yml` becomes `ngx.pid`. A packaged deployment names it explicitly (`/var/lib/pangolin/pangolin-ngx.pid`), because its configuration lives in a directory the service user cannot write to.

- Design document: [docs/design/graceful-reload.md](./docs/design/graceful-reload.md)

## Connecting to the dashboard (optional)

The dashboard is the central product that manages a fleet of gateways, and it is **optional**. The node dials out and subscribes to it — the Dashboard card on `/settings` takes the dashboard address and the access token the dashboard issued, and the node has to be in **cluster mode**: a standalone node never dials at all. The **node key** is the gateway's own: the gateway generates it, shows it masked on the page and puts a **rotate** button next to it, so there is nothing to paste in from the dashboard. The node **opens no management port**; in cluster mode the dashboard decides the certificate issuance for the fleet and shares the certificates between the nodes. Once a dashboard is connected, the configuration and the certificate state are synchronised to it — the one exception to "your data never leaves your infrastructure".

- Design document: [docs/design/dashboard-channel.md](./docs/design/dashboard-channel.md), [docs/design/cert-central.md](./docs/design/cert-central.md)

## The admin UI, page by page

The admin UI is the node's own browser interface, served on `admin.addr` (`0.0.0.0:9081` by default). The navigation has thirteen entries; the log pages carry history and stats views of their own:

| Page | What it is for |
| --- | --- |
| `/` | The home dashboard: the stat cards, the quick actions, the traffic and edge-cache cards, the recent-activity list |
| `/sites` | The sites, and their limits, provider, origin guard and crawler list — the per-site settings live on the site's edit page |
| `/domains` | The domains bound to a site |
| `/tun` | The tunnel nodes and their `(name, token)` rows |
| `/certs` | The certificate state, the failure reason, the manual upload and the retry |
| `/dns` | The DNS provider credentials a `dns-01` challenge needs |
| `/logs` | The live access log, plus its history (`/logs/access/history`) and stats (`/logs/access/stats`) views |
| `/logs/bots` | The crawler log, plus `/logs/bots/history` and `/logs/bots/stats` |
| `/logs/referers` | The referral log, plus `/logs/referers/history` and `/logs/referers/stats` |
| `/logs/tun` | The tunnel log |
| `/traffic` | The traffic panel |
| `/ratelimit` | The most-rejected clients and the allow / block rules |
| `/settings` | Three tabs: the gateway switches (the `P-*` header master switch, the origin-guard master switch and the running rejection count), the IP reputation settings and the dashboard channel |

The interface is available in **English and Simplified Chinese**. The choice is remembered in the cookie `pangolin_lang`, with the browser's `Accept-Language` header as the fallback, and `GET /lang/{code}` switches it.

## Ports at a glance

| Port | What it is |
| --- | --- |
| `80` / `443` | The proxy's HTTP and HTTPS listeners — the values the one-line installer and the packaged configuration use. The repository's development `ngx.yml` uses `8000` / `8443`, so `make start-ngx` runs without sudo |
| `9081` | The admin UI and the admin API (`admin.addr`) |
| `9001` | The tunnel endpoint (`tunnel.addr`) — it needs **both TCP** (the WebSocket fallback) **and UDP** (QUIC) on that port number |

Open the UDP port of the HTTPS listener next to its TCP port, or the clients fall back to HTTP/1.1 and HTTP/2 — silently, and correctly. The tunnel's port is the same story.

## Running in 30 seconds

### The one-line installer

Each run installs exactly one component: `ngx` is the gateway and `tun` is the tunnel node. They normally run on separate servers.

```bash
# on the gateway server
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx

# on the tunnel-node server
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- tun
```

The installer detects the platform and the component, downloads the archive, verifies it against `SHA256SUMS.txt`, creates the `pangolin` system user and installs the selected component. For `ngx` it also rewrites `addr.http` / `addr.https` to `0.0.0.0:80` / `0.0.0.0:443`, writes the published default admin password `pangolin`, the ACME contact e-mail and the log level, and starts the systemd service `pangolin-ngx`; for `tun` it leaves the service stopped until you finish `tun.yml`. **A failed checksum writes nothing**, so you can safely retry the command.

After installing `ngx`: the program lives in `/usr/local/pangolin`, `ngx.yml` is mode `0600`, and the admin UI is at `http://<host>:9081/` with the default user `admin` and the default password `pangolin`. After installing `tun`: the install directory holds `pangolin-tun` and `tun.yml` and nothing else — create the `(name, token)` row on the gateway's Tunnels page, replace the `token` of that entry in the `gateways` list in `tun.yml` with a real one, then run `sudo systemctl enable --now pangolin-tun`.

**Change these after installing the gateway:** the default password `pangolin` is public, and the admin UI listens on `0.0.0.0:9081`, reachable from every interface. See the full checklist in [getting started](./docs/getting-started.en-US.md).

### The RPM repository (RHEL / Rocky / Alma)

The project hosts and signs its own repository, so future upgrades follow `dnf upgrade`. Add the repository first:

```bash
sudo tee /etc/yum.repos.d/pangolin.repo > /dev/null <<'EOF'
[pangolin]
name=Pangolin
baseurl=https://kynocdn.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://kynocdn.github.io/pangolin/pangolin-archive-keyring.asc
EOF
```

Install the gateway (it does not start automatically; edit the configuration, then run `sudo systemctl start pangolin-ngx`):

```bash
sudo dnf install pangolin-ngx
```

The tunnel node is a separate package, usually installed on the front CDN or another server:

```bash
sudo dnf install pangolin-tun
```

**Debian / Ubuntu (APT)** can use the same signed repository:

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://kynocdn.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
sudo apt update
sudo apt install pangolin-ngx
sudo apt install pangolin-tun
```

The tunnel-node package is likewise neither enabled nor started automatically. Create the `(name, token)` row on the gateway's Tunnels page, then edit the `gateways` list in `/etc/pangolin/tun.yml` (one entry per gateway): point `server` at the gateway's `tunnel.addr` (port `9001` by default), and put the same `token` and the node `name` in. Then run:

```bash
sudo systemctl enable --now pangolin-tun
```

Also open both TCP (the WebSocket fallback) and UDP (QUIC) on that port at the gateway's firewall.

**The packaged admin UI's default user and password are both `admin`, and it listens on `0.0.0.0:9081`** — change both before you go live. See the full procedure in [installing with the package manager](./docs/packaging.en-US.md).

### The container images

For when you would rather not install packages on the host. The images support multiple architectures (`linux/amd64` / `linux/arm64`) and contain the same binaries and configuration as the deb package:

```bash
# gateway
docker pull ghcr.io/kynocdn/pangolin-ngx:latest

# tunnel node
docker pull ghcr.io/kynocdn/pangolin-tun:latest
```

The gateway image ships the **packaged** configuration template at `/etc/pangolin/ngx.yml` (mode `0640`), so its default admin credentials are the user `admin` and the password `admin` — the same as the deb / rpm package. The one-line installer is the one exception: it writes the password `pangolin`.

To pin a version, replace `latest` with the matching release tag (for example `v0.4.0`). The volumes, the port mappings and the `tun.yml` setup are documented in [getting started](./docs/getting-started.en-US.md).

### The manual archive

For pinned versions, offline hosts or Windows `.zip`. The Linux and macOS tarball holds four files — `pangolin-ngx`, `pangolin-tun`, `ngx.yml` and `tun.yml`. The Windows `.zip` holds **the tunnel node only** (`pangolin-tun.exe` and `tun.yml`): there is no Windows build of the gateway, because pingora 0.9 needs Unix-only APIs. The example below uses `v0.4.0`; substitute the version you want:

```bash
VERSION=v0.4.0
curl -fsSLO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/pangolin_${VERSION}_linux_amd64.tar.gz"
curl -fsSLO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/SHA256SUMS.txt"
sha256sum --ignore-missing -c SHA256SUMS.txt
sudo mkdir -p /usr/local/pangolin && sudo tar -xzf "pangolin_${VERSION}_linux_amd64.tar.gz" -C /usr/local/pangolin
```

To start the gateway:

```bash
cd /usr/local/pangolin && ./pangolin-ngx
```

The admin UI is at `http://<host>:9081/` (the default user and password are both `admin`). The archive also contains `pangolin-tun` and `tun.yml`; after creating the `(name, token)` row and editing the configuration, start the tunnel node with `./pangolin-tun --config ./tun.yml`.

The `ngx.yml` in the archive holds **development defaults**, so the ports, the admin password and the paths must be changed before production; replace the token in `tun.yml` with a real one as well. See [getting started](./docs/getting-started.en-US.md) for the full procedure and the go-live checklist.

## How it differs from nginx and Cloudflare

| Capability | nginx | Cloudflare | Pangolin |
| --- | --- | --- | --- |
| **Crawler log detail** | None (you parse the logs yourself) | The free tier only gives you aggregates | Written per request, visible in the admin UI in real-time |
| **Rate limiting that never misfires on a verified bot** | No crawler identification | "Verified Bot" is only a rule field; WAFs blocking crawlers is a common accident | With the provider set to a front CDN (`cloudflare`, `custom_lb` and the rest) it counts by the real visitor IP (the default `direct` counts the TCP peer), so the CDN nodes never take the blame — provided the CDN overwrites a client-supplied header; User-Agent plus the vendor's published ranges, and a crawler that passes does not count against the limit |
| **Server-side referral attribution** | None (the `Referer` header is only passed through) | It has one (the `Referer` dimension of Web Analytics), but it rides on a JS beacon | Collected at the gateway — crawlers and API clients count the same |
| **Self-hosted tunnel** | No built-in tunnel (ngx stream and third-party modules aside) | There is one, and it is free — Cloudflare Tunnel has been free for everyone since 2021 | Ships its own tunnel: QUIC as the primary channel with a WebSocket / TCP fallback, a byte splice, and QUIC pinned by a trust-on-first-use fingerprint |

The full citation matrix (every row points at the competitor's own documentation and carries the date it was last checked) is in [comparison.en-US.md](./docs/comparison.en-US.md).

## Documentation

Every document is listed in [`docs/README.md`](./docs/README.md). The fourteen tables of the database are described field by field in [the schema](./docs/schema.md), and the migration mechanism and version history are in [database migrations](./docs/migrations.md).

## Development

Requires **Rust 1.96**. Run `make lint` before committing; read [`AGENTS.md`](./AGENTS.md) before contributing — it holds the rules, and every rule points at the document that carries its detail (the index is [`docs/`](./docs/README.md)).

## License

Pangolin is released under the [Apache License 2.0](./LICENSE).
