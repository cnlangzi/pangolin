# Pangolin documentation

Install, configure, and operate Pangolin, a self-hosted reverse proxy with
verified bot logs, per-site rate limits, and tunnels to private backends.

## Install and deploy

- [Getting started](getting-started.en-US.md) ([中文](getting-started.md)): installation options, production checklist, and configuration and log locations.
- [Install with APT or DNF](packaging.en-US.md) ([中文](packaging.md)): signed repositories, supported distributions, upgrades, and migration from `/usr/local/pangolin`.
- [Run Pangolin locally](configuration.md#a-local-development-no-tls-no-acme-no-dns): start the gateway and tunnel client for development.
- [Deploy one gateway with HTTPS](configuration.md#b-single-host-production-https--acme-http-01): a production configuration example using ACME HTTP-01.
- [Feature guide](features.en-US.md) ([中文](features.md)): hostname routing, the backend URL format, bot logs, rate limiting, and tunnels.
- [Pangolin, NGINX, and Cloudflare compared](comparison.en-US.md) ([中文](comparison.md)): compare deployment models and decide what belongs at the CDN and at the gateway.

## Configure and operate

- [Configuration](configuration.md): `ngx.yml` and `tun.yml` settings, environment variable overrides, and file discovery.
- [Database schema](schema.md): table and column reference.
- [Database migrations](migrations.md): SQLite schema versions and when migrations run.
- [Graceful reload](design/graceful-reload.md): validate configuration and replace a gateway process without interrupting its listeners.
- [Reload API](admin/reload-api.md): refresh the in-memory configuration after an out-of-band database update.

## Development

- [Development](development.md): build, run, and test the gateway, tunnel client, and admin UI.
- [Release procedure](release.md): publish binaries, container images, and signed package repositories from a version tag.
- [Admin UI specification](admin/ui-ux.md): page layouts, forms, feedback, and styling conventions.
- [Admin UI templates](admin/template-guide.md): write and organize Askama templates.
- [Admin UI localization](admin/i18n.md): catalog keys, terminology, and translation checks.

## APIs

- [Dashboard management API](apis/dash.md): outbound command channel, authentication, and `/api/v1/` resources.
- [Admin API](apis/admin.md): HTML fragments, JSON endpoints, and server-sent events on the local admin listener.

## Design

- [Routing and in-memory indexes](design/routing-and-index.md): exact and wildcard hostname matching, index refreshes, and tunnel registration.
- [Reverse proxy](design/reverse-proxy.md): request forwarding, static files, and WebSocket upgrades.
- [Tunnels](design/tunnel.md): QUIC transport, WebSocket fallback, the `CONNECT` exchange, and the trust model.
- [Access logs](design/access-log.md), [bot logs](design/bot-log.md), [referral logs](design/referer-log.md), and [tunnel logs](design/tun-log.md): what each log records and how it is stored and served.
- [Bot verification](design/knownbots.md): User-Agent matching, address validation, and registry configuration.
- [Traffic statistics](design/traffic.md): the in-memory counters behind the Traffic page.
- [Edge cache](design/cache.md): which static responses are cached, when they expire, and how storage is capped.
- [Rate limiting](design/rate-limit.md): per-site limits, rule precedence, and rejection behavior.
- [Gateway request headers](design/gateway-headers.md): the `P-*` headers available to backends.
- [CDN providers and origin protection](design/provider.md): client IP headers, provider inheritance, and connecting IP allowlists.
- [HTTP/3](design/http3.md): UDP listener, eligible sites, certificate handling, and `Alt-Svc`.
- [Pingora dependency](design/pingora-dependency.md): version selection, upgrades, and known issues.
- [Certificate selection](design/cert-link.md): map domain names to TLS certificates for SNI.
- [Shared certificates](design/cert-central.md): issuance permits and certificate distribution in cluster mode.
- [SSE reconnection](design/sse-reconnect.md): behavior when a server-sent event stream disconnects.
- [Dashboard connection](design/dashboard-channel.md): outbound connection, node key rotation, and reconnect behavior.
