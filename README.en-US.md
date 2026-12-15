# 🦔 Pangolin — an SEO-oriented, self-hosted CDN software

[中文](./README.md)

A self-hosted multi-site gateway for site operators and SEO people — a reverse proxy gateway that runs on your own machine, whose classic use is sitting behind a CDN such as Cloudflare and spreading the traffic across the several sites you host on that machine.

Pangolin terminates HTTP/HTTPS traffic and then distributes it by hostname across the sites on that machine; it can also stand on its own at the front, with no CDN in front of it at all. Before it forwards anything, it answers the three questions only an operator really has: whether this visitor is a genuine search-engine crawler, whether this source IP has already saturated the site, and which external site this visit came from. Every decision, every limit and every record stays on that machine — nothing leaves your infrastructure.

## Are you running into these too?

- **"Did Googlebot or Baiduspider crawl the site last night, and which pages did they get?"** Google Search Console and Baidu's Search Resource Platform each lag by a day or two, and each only sees its own engine; Cloudflare gives you no per-request crawler log. The only way to get today's crawler log is to grep your own access.log by hand, or to pay for a tool that parses nginx logs after the fact.
- **"I want rate limiting against CC attacks — how do I do that without blocking Googlebot and losing my rankings?"** A WAF or a JS challenge that stops Baiduspider and costs you indexed pages is a well-known accident in the SEO world: the harder the defence, the faster the rankings fall.
- **"I run multiple sites on one server, but the CDN can only point every domain at one IP — how do I do multi-site?"** The internal routing and the certificates are yours to maintain, in a pile of hand-written nginx server blocks.
- **"Once the origin IP leaks, anybody can bypass the CDN and hit my origin directly."** Machine rooms and scanners collect origin addresses all day; once one leaks, the CDN layer in front of you is worth nothing.

## What this is

Pangolin is a reverse proxy gateway: it terminates HTTP/HTTPS and distributes the requests across the sites on that machine by hostname. The classic deployment is a **second-level gateway** — the visitor hits Cloudflare or another CDN first, then the gateway, then the individual sites; with no CDN in front, it simply stands at the front on its own.

```
Visitor → Cloudflare / any CDN → Pangolin → site A / site B / site C
```

It is not another proxy that only forwards requests: before forwarding, it recognises the crawler, does the rate-limit arithmetic and notes where the referral came from. Of the three record channels, the crawler log and the referral log rotate daily at UTC into JSONL files that sit on your own disk.

## The four capabilities

### Crawler log: who came, and which page they read

**The pain:** Google Search Console and Baidu's Search Resource Platform each lag by a day or two, and each only sees its own engine; Cloudflare gives no per-request crawler log.

**The answer:** the gateway does its own **log file analysis** — every line lands in a `bot-YYYY-MM-DD.jsonl` file, the `/logs/bots` page of the admin UI pushes it in **real-time**, and each row carries the host, the path, the status code, the User-Agent and the name of the crawler that matched. Only crawlers that pass the identity check reach that log.

![The admin UI's /logs/bots page: hits, URLs and the last status code per crawler](./docs/images/bots-log-admin.png)

### Protection can be brutal, but it never misfires on a verified bot

**The pain:** you want a rate limit against CC attacks, but you are afraid of blocking the real spiders and losing your rankings.

**The answer:** a crawler has to pass a double check — the marker in the User-Agent matches a known crawler byte for byte **and** the client IP sits inside the address range the vendor publishes; both have to hold. A forged User-Agent alone is treated as an ordinary visitor and still counts against the limit. A **verified bot** does not count against the site's **rate limit** by default, and you can name a specific crawler to put it back under the limit without letting forged traffic through.

### Referral attribution: the traffic your external links bring, held by you

**The pain:** you want to know which external links send you traffic, but the backend only ever sees the `Referer` header — and crawlers and plain API clients never execute JavaScript.

**The answer:** the gateway collects **referral** attribution server-side, so crawlers and API clients count too, with no JS beacon involved; the result is grouped per site and written as `referer-YYYY-MM-DD.jsonl`, a file you own — `jq` and DuckDB read it directly.

### Several sites on one machine, certificates issued for you

**The pain:** one server runs several sites, the CDN can only point at one IP, and a leaked origin IP lets anybody bypass the CDN and hit the origin.

**The answer:** the traffic is distributed to the sites on that machine by hostname, and the **certificate** for each domain is issued and renewed by the gateway (one switch per domain); the **origin guard** keeps a per-site allowlist (the ranges you entered by hand, unioned with the ranges the site's front CDN publishes) and answers `403` to any request whose TCP peer address is not on it.

## Running in 30 seconds

**Preferred: the one-line installer**

Each run installs exactly one component: `ngx` is the gateway and `tun` is the tunnel node. They normally run on separate servers.

```bash
# on the gateway server
curl -fsSL https://github.com/cnlangzi/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx

# on the tunnel-node server
curl -fsSL https://github.com/cnlangzi/pangolin/releases/latest/download/install.sh | sudo sh -s -- tun
```

Installing `ngx` gives you:

- binaries and configuration in `/usr/local/pangolin` (`ngx.yml` is mode `0600`);
- on Linux, `pangolin-ngx` is registered and started as a systemd service on ports `80` / `443`;
- the admin UI at `http://<host>:9081/`, with the default user `admin` and the default password `pangolin`.

Installing `tun` only creates `pangolin-tun` and `tun.yml`, and does not start the service. Create a `(name, token)` row on the gateway's Tunnels page, edit `tun.yml`, then run `sudo systemctl enable --now pangolin-tun`.

The installer detects the platform and component, downloads the matching archive, verifies it against `SHA256SUMS.txt`, creates the `pangolin` system user and installs the selected component. For `ngx` it also rewrites the production settings (ports, admin password, ACME address and log level) and starts the service; for `tun` it leaves the service stopped until you finish configuring it. **A failed checksum writes nothing**, so you can safely retry the command.

**Change these after installing the gateway:** the default password `pangolin` is public, and the admin UI listens on `0.0.0.0:9081` (reachable from any interface). See the full checklist in [getting started](./docs/getting-started.en-US.md).

**Next: RPM repository install (RHEL / Rocky / Alma)**

The project hosts and signs its own repository, so future upgrades follow `dnf upgrade`. Add the repository first:

```bash
sudo tee /etc/yum.repos.d/pangolin.repo > /dev/null <<'EOF'
[pangolin]
name=Pangolin
baseurl=https://cnlangzi.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://cnlangzi.github.io/pangolin/pangolin-archive-keyring.asc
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
curl -fsSL https://cnlangzi.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://cnlangzi.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
sudo apt update
sudo apt install pangolin-ngx
sudo apt install pangolin-tun
```

`pangolin-tun` is likewise neither enabled nor started automatically. Create the `(name, token)` row on the gateway's Tunnels page, then edit `/etc/pangolin/tun.yml`: point `server` at the gateway's `tunnel.addr` (port `9001` by default) and use the same `token` and node `name`. Then run:

```bash
sudo systemctl enable --now pangolin-tun
```

Also open both TCP (WebSocket fallback) and UDP (QUIC) on that port at the gateway. See the full procedure in [installing with the package manager](./docs/packaging.en-US.md).

**Then: Docker images** (when you would rather not install packages on the host)

The images support multiple architectures (`linux/amd64` / `linux/arm64`) and contain the same binaries and configuration as the deb package:

```bash
# gateway
docker pull ghcr.io/cnlangzi/pangolin-ngx:latest

# tunnel node
docker pull ghcr.io/cnlangzi/pangolin-tun:latest
```

To pin a version, replace `latest` with the matching release tag (for example `v0.0.4`). The volumes, port mappings and `tun.yml` setup are documented in [getting started](./docs/getting-started.en-US.md).

**Fallback: manual archive install** (for pinned versions, offline hosts or Windows `.zip`)

The example below uses `v0.0.4`; substitute the version you want:

```bash
VERSION=v0.0.4
curl -fsSLO "https://github.com/cnlangzi/pangolin/releases/download/${VERSION}/pangolin_${VERSION}_linux_amd64.tar.gz"
curl -fsSLO "https://github.com/cnlangzi/pangolin/releases/download/${VERSION}/SHA256SUMS.txt"
sha256sum --ignore-missing -c SHA256SUMS.txt
sudo mkdir -p /usr/local/pangolin && sudo tar -xzf "pangolin_${VERSION}_linux_amd64.tar.gz" -C /usr/local/pangolin
```

To start the gateway:

```bash
cd /usr/local/pangolin && ./pangolin-ngx
```

The admin UI is at `http://127.0.0.1:9081/` (the default user and password are both `admin`). The archive also contains `pangolin-tun` and `tun.yml`; after creating the `(name, token)` row and editing the configuration, start the tunnel node with `./pangolin-tun --config ./tun.yml`.

The `ngx.yml` in the archive holds **development defaults**, so the ports, admin password and paths must be changed before production; replace the token in `tun.yml` with a real one as well. See [getting started](./docs/getting-started.en-US.md) for the full procedure and go-live checklist.

## How it differs from nginx and Cloudflare

| Capability | nginx | Cloudflare | Pangolin |
| --- | --- | --- | --- |
| **Crawler log detail** | None (you parse the logs yourself) | The free tier only gives you aggregates | Written per request, visible in the admin UI in real-time |
| **Rate limiting that never misfires on a verified bot** | No crawler identification | "Verified Bot" is only a rule field; WAFs blocking crawlers is a common accident | User-Agent plus the vendor's published ranges; a crawler that passes does not count against the limit |
| **Server-side referral attribution** | None (the `Referer` header is only passed through) | It has one (the `Referer` dimension of Web Analytics), but it rides on a JS beacon | Collected at the gateway — crawlers and API clients count the same |

The full citation matrix (every row points at the competitor's own documentation and carries the date it was last checked) is in [comparison.en-US.md](./docs/comparison.en-US.md).

## Current limitations

- The `cache` configuration section is parsed, but the gateway implements no response cache at all — do not expect anything from it.
- There is no Prometheus endpoint; the metrics are only visible in the admin UI.
- The SQLite database path is fixed to `pangolin.db` in the working directory and cannot be configured.
- The release pipeline builds `linux/amd64` only; the other architectures have to be compiled from source.
- The intranet tunnel (`pangolin-tun`) is a development aid, not the headline feature — its WebSocket/TCP fallback is unencrypted (the bearer token crosses the network in the clear), and a `file://` backend cannot be reached through it (`501`).

## Documentation

Every document is listed in [`docs/README.md`](./docs/README.md). The thirteen tables of the database are described field by field in [the schema](./docs/schema.md), and the migration mechanism and version history are in [database migrations](./docs/migrations.md).

## Development

Requires **Rust 1.96**. Run `make lint` before committing; read [`AGENTS.md`](./AGENTS.md) before contributing — it holds the rules, and every rule points at the document that carries its detail (the index is [`docs/`](./docs/README.md)).
