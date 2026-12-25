<div align="center">

<img src="./assets/logo.png" alt="Pangolin" width="128" height="128">

# Pangolin: self-hosted reverse proxy with crawler logs

**Pangolin by KynoCDN**

</div>

[中文](./README.zh-CN.md)

Pangolin is an open-source reverse proxy for hosting multiple websites on your own infrastructure. Route domains to local or remote backends, issue TLS certificates automatically, and manage sites from a browser-based admin UI. Deploy it as your public reverse proxy or behind Cloudflare, another CDN, or a load balancer.

For technical SEO and site operations, Pangolin records requests from verified bots such as Googlebot and Baiduspider. See which URLs they requested and which HTTP status codes they received. Per-site rate limits exempt verified bots by default.

## What you can do with Pangolin

- **Serve multiple domains over HTTPS.** Route hostnames and wildcard domains to HTTP or HTTPS backends, or serve static files from a local directory. [Set up a production gateway](./docs/configuration.md#b-single-host-production-https--acme-http-01).
- **Audit search crawler traffic.** Watch verified crawler requests as they reach the gateway, inspect response codes, and query historical JSONL logs. The Bot logs view also includes other verified bots, such as monitoring bots. It complements [Google Search Console’s Crawl Stats report](https://support.google.com/webmasters/answer/9679690); it does not report indexing or ranking data.
- **Rate-limit by client IP behind a CDN.** Configure the provider to use the original client IP rather than a CDN edge address. Set separate per-site limits for request volume and distinct URLs; static assets count toward neither limit. Include individual verified bots in the limits when needed. [Rate limiting reference](./docs/design/rate-limit.md).
- **Restrict direct access to the gateway behind a CDN.** Origin protection checks the connecting IP against CDN and manually configured ranges. It lets requests through if the allowlist is empty. [Configure your provider and origin protection](./docs/design/provider.md).
- **Reach a private backend through a self-hosted tunnel.** Run `pangolin-tun` on the backend network. The client connects outbound to the gateway over QUIC, with an unencrypted WebSocket-over-TCP fallback. [Tunnel configuration and transport options](./docs/design/tunnel.md).
- **Inspect traffic and referral sources without a browser script.** View live access logs, request rates, latency percentiles, and referrals recorded from the HTTP `Referer` header. Pangolin can also cache static assets at the gateway. [Explore all features](./docs/features.en-US.md).

## Install Pangolin

### Quick install

On a Linux host running systemd, install the gateway with:

```bash
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx
```

The installer starts `pangolin-ngx` and writes the configuration to `/usr/local/pangolin/ngx.yml`. Open `http://<host>:9081/` and sign in as `admin` with password `pangolin`. Before exposing the gateway, change the public default password and restrict access to the admin listener, which binds to `0.0.0.0:9081` by default.

In the admin UI, add a site with a backend such as `http://127.0.0.1:8080`, associate a domain with the site, and point DNS to the gateway or the CDN in front of it. Follow the [getting started guide](./docs/getting-started.en-US.md) to configure HTTPS and prepare for production.

### Other installation options

- [APT and RPM packages](./docs/packaging.en-US.md) for Debian, Ubuntu, and RHEL-family distributions. Configure the gateway before starting the service.
- [Container images](./docs/getting-started.en-US.md#install-with-a-container-image) for `linux/amd64` and `linux/arm64`: `docker pull ghcr.io/kynocdn/pangolin-ngx` and `docker pull ghcr.io/kynocdn/pangolin-tun`.
- [Release archives](https://github.com/kynocdn/pangolin/releases) for Linux and macOS. The Windows archive contains the tunnel client only.
- [Build from source](./docs/getting-started.en-US.md#build-from-source) with Rust 1.96.

Install `pangolin-tun` only if a site needs a tunnel. Register a tunnel node on the gateway’s **Tunnels** page, configure the client in `tun.yml`, then start it. The [installation guide](./docs/getting-started.en-US.md) covers both components.

## Deployment and operations

The gateway can receive traffic directly or sit behind a CDN. Behind a CDN, Pangolin sees only requests forwarded to it, not cache hits served at the CDN edge. Use a provider configuration that supplies a trustworthy client IP before relying on IP-based limits or bot verification. The default `direct` provider uses the connecting IP.

| Default port | Purpose |
| --- | --- |
| `80/tcp`, `443/tcp` | Public HTTP and HTTPS in packaged deployments. The repository’s development configuration uses `8000` and `8443`. |
| `443/udp` | [HTTP/3](./docs/design/http3.md) for sites using the `direct` provider, on the same port number as the HTTPS listener. Set `tls.alt_svc_port` to the client-facing UDP port to advertise it. |
| `9081/tcp` | Per-gateway admin UI and admin API (`admin.addr`). |
| `9001/udp`, `9001/tcp` | Gateway tunnel listener (`tunnel.addr`): QUIC and WebSocket fallback, respectively. |

The admin UI is available in English and Simplified Chinese. Manage sites, domains, certificates, and tunnel nodes there, or inspect live traffic and access, bot, referral, and tunnel logs. Access, bot, and referral logs persist as daily JSONL files; live traffic counters and tunnel logs are held in memory.

Use the gateway on its own or connect it to the optional **dashboard** for fleet management. In cluster mode, the gateway initiates the dashboard connection and exchanges configuration and certificate state without opening a separate inbound management listener. See [dashboard connectivity](./docs/design/dashboard-channel.md) and [shared certificates](./docs/design/cert-central.md).

## Documentation

- [Getting started](./docs/getting-started.en-US.md): installation, production setup, and log locations.
- [Feature guide](./docs/features.en-US.md): routing, crawler verification, rate limiting, referral logs, and tunnels.
- [Pangolin, NGINX, and Cloudflare compared](./docs/comparison.en-US.md): when to run Pangolin on its own or alongside a CDN.
- [Configuration reference](./docs/configuration.md) and [graceful reload](./docs/design/graceful-reload.md).
- [Documentation index](./docs/README.md): all operator guides and engineering references.

## Development

See the [development guide](./docs/development.md) and [`AGENTS.md`](./AGENTS.md) before contributing. Run `make lint` before committing.

## License

Pangolin is released under the [Apache License 2.0](./LICENSE).
