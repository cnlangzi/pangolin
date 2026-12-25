# Pangolin vs. nginx and Cloudflare

[中文](./comparison.md)

Compare the [Pangolin reverse proxy](https://github.com/kynocdn/pangolin)
with open-source nginx and Cloudflare's managed services for verifying
Googlebot, rate limiting by client IP, analyzing traffic, and reaching
private backends. Check Cloudflare's documentation for current plan
availability.

## The capability matrix

| Capability | nginx | Cloudflare | Pangolin |
| --- | --- | --- | --- |
| **Verified crawler identification** | nginx exposes the reported `User-Agent`. Its standard modules don't provide a verified crawler list; verification can be added separately using a method the crawler vendor documents. [Module index](https://nginx.org/en/docs/), [`$http_user_agent`](https://nginx.org/en/docs/http/ngx_http_core_module.html#variables) | Cloudflare exposes its known-bot classification as [`cf.client.bot`](https://developers.cloudflare.com/ruleset-engine/rules-language/fields/reference/cf.client.bot/). Bot controls vary by plan. [Free](https://developers.cloudflare.com/bots/plans/free/), [Pro](https://developers.cloudflare.com/bots/plans/pro/) | Matches the User-Agent and verifies the client IP against the bot's address ranges or configured reverse DNS domains. Only verified bots appear in Bot logs. |
| **Per-site rate limiting by client IP** | `limit_req` applies a leaky-bucket limit per configured key. You can apply it by virtual server or location and recover the client IP from trusted proxies with the real IP module. `limit_conn` controls concurrency, not the request rate. [`limit_req`](https://nginx.org/en/docs/http/ngx_http_limit_req_module.html), [`limit_conn`](https://nginx.org/en/docs/http/ngx_http_limit_conn_module.html), [real IP module](https://nginx.org/en/docs/http/ngx_http_realip_module.html) | Rate limiting rules support IP-based counting and the Verified Bot field. You can exclude verified bots in the rule expression; the separate WAF Skip action has its own options. [Rate limiting rules](https://developers.cloudflare.com/waf/rate-limiting-rules/), [WAF Skip options](https://developers.cloudflare.com/waf/custom-rules/skip/options/), [crawler troubleshooting](https://developers.cloudflare.com/fundamentals/performance/improve-seo/) | Set policy per site and count by client IP. Behind a CDN or load balancer, configure the provider and trust only your upstream proxies. Verified bots are exempt unless selected for counting on that site. |
| **Distinct-page limiting** | `limit_req` counts requests for each configured key, not the number of different URLs a client requested. [`limit_req`](https://nginx.org/en/docs/http/ngx_http_limit_req_module.html) | Path can be a counting characteristic on eligible plans. The documented parameters do not list a distinct-URL counter per client. [Rate limiting parameters](https://developers.cloudflare.com/waf/rate-limiting-rules/parameters/) | Limit distinct pages independently of total requests. A page is the path plus query string, counted per client IP and time window. |
| **Custom error pages** | Configure `error_page` at the HTTP, virtual server, or location level. [`error_page`](https://nginx.org/en/docs/http/ngx_http_core_module.html#error_page) | Custom Errors is available on paid plans; the available page types and rules depend on the plan. [Custom Errors](https://developers.cloudflare.com/rules/custom-errors/) | Set a `429` and a `403` HTML page per site. The `403` page also applies to IP blocks and origin protection. |
| **Referral attribution** | Record the `Referer` header (`$http_referer`) in access logs and aggregate the data separately. [Log module](https://nginx.org/en/docs/http/ngx_http_log_module.html), [request header variables](https://nginx.org/en/docs/http/ngx_http_core_module.html#variables) | Web Analytics reports referrers from a browser beacon. Paid HTTP Traffic Analytics also offers a referrer-host filter based on Cloudflare edge logs. [Web Analytics dimensions](https://developers.cloudflare.com/web-analytics/data-metrics/dimensions/), [Web Analytics setup](https://developers.cloudflare.com/web-analytics/get-started/), [Zone Analytics](https://developers.cloudflare.com/analytics/account-and-zone-analytics/zone-analytics/) | Records qualifying external document navigations at the gateway, by site, in local `referer-YYYY-MM-DD.jsonl` files. It does not need a browser script. |
| **Traffic statistics** | `stub_status` exposes basic connection and request counters if built with `--with-http_stub_status_module`. For metrics such as latency or status breakdowns, collect and analyze access logs. [`stub_status`](https://nginx.org/en/docs/http/ngx_http_stub_status_module.html), [log module](https://nginx.org/en/docs/http/ngx_http_log_module.html) | [Web Analytics](https://developers.cloudflare.com/web-analytics/) uses a browser beacon. Separately, [Zone Analytics](https://developers.cloudflare.com/analytics/account-and-zone-analytics/zone-analytics/) reports HTTP traffic including crawlers. | `/traffic` shows requests per second, byte counts, errors, p50/p95/p99 latency, and breakdowns by host and path. |
| **Restricting direct origin access** | Apply address-based `allow` and `deny` rules, or restrict access at the network layer. [Access module](https://nginx.org/en/docs/http/ngx_http_access_module.html) | Cloudflare publishes its proxy ranges. For public HTTPS origins, it recommends authenticating the origin connection with a client certificate dedicated to your zone or hostname; shared IP ranges alone don't authenticate the zone. [Cloudflare IP addresses](https://developers.cloudflare.com/fundamentals/concepts/cloudflare-ip-addresses/), [visitor IP header trust](https://developers.cloudflare.com/fundamentals/reference/http-headers/#trust-visitor-ip-headers) | Origin protection checks the connecting peer against the site's allowlist, which can include published CDN ranges and manually entered ranges. An empty allowlist does not block requests. |
| **Tunnel to private backends** | nginx can proxy to backends it can reach. Its standard modules do not include an outbound tunnel client for publishing private services. [Module index](https://nginx.org/en/docs/) | The `cloudflared` client makes outbound connections to Cloudflare's network. Cloudflare announced free Tunnel availability in 2021. [Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/), [2021 announcement](https://blog.cloudflare.com/tunnel-for-everyone/) | `pangolin-tun` connects to your gateway, with QUIC preferred and a WebSocket/TCP fallback. The client does not require an inbound port. |

## What to choose

- Choose **nginx** if you want to assemble the routing, rate-limiting, and
  logging configuration yourself or already have a separate analytics stack.
- Choose **Cloudflare** if you want a managed edge and services such as WAF,
  traffic analytics, and a tunnel that connects your private service to its
  network. You can also use Cloudflare in front of Pangolin.
- Choose **Pangolin** if you want to operate the gateway yourself and need
  local records for requests it handles. For an SEO audit, use Bot logs to
  see what verified Googlebot requested and which responses it received.
  Pangolin also manages HTTPS per domain and can reach private backends
  through a tunnel you operate.

See the [feature guide](./features.en-US.md) for deployment details and admin
UI pages, or [get started](./getting-started.en-US.md).
