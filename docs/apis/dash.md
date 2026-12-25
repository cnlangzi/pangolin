# The management API (`/api/v1/`)

The management API is the **second** interface of a gateway, next to
the admin UI. It exists so a central dashboard can manage a fleet of
nodes without anybody logging into the node's browser interface.

- **direction** — the node dials **out**. Since issue #262 the gateway
  exposes **no** management port: it opens a subscription to the
  dashboard and executes the commands that arrive on it. A gateway
  behind a NAT — or on a private network — is reachable, because it is
  the one that opens the connection.
- **namespace** — `/api/v1/`. A command outside the namespace is a
  `404`; the admin UI's routes are not reachable through the channel.
- **authentication** — its own, and in **both** directions: the node
  presents its **node key** as the bearer credential, and the
  dashboard signs every response with its Ed25519 key.
- **transport** — the node verifies the dashboard's certificate
  against the system's own certificate store; there is no "skip
  verification" path. The **address** may be plain `http` — see
  [the channel](#the-channel).

This document is the **specification**: it is what the dashboard side
implements against. The reference implementation lives in
`crates/api/` — `crates/api/src/client.rs` is the client the
dashboard side mirrors — and the end-to-end suite
(`tests/src/api_e2e.rs`) pins the behaviour described here against a
mock dashboard.

**The protocol version is v4.** The v4 protocol is a **breaking
change**: the endpoints were renamed, the node's requests carry no
signature any more, and the node enrols itself with an access token.
A v3 dashboard and a v4 node do not interoperate — see
[the versions](#the-versions).

[The onboarding guide](#the-onboarding-guide) at the end is the
companion: how to bring a node onto the channel, how to sign what you
send it and what to do when it refuses. The guide explains how to use
the specification above — it does not restate it.

The admin listener's own `/api/*` surface is a different thing and
lives in its own document: [admin.md](admin.md).

## Contents

- [The channel](#the-channel)
- [The canonical string](#the-canonical-string)
- [The credentials](#the-credentials)
- [The handshake](#the-handshake)
- [The commands and the results](#the-commands-and-the-results)
- [The error envelope](#the-error-envelope)
- [The endpoints](#the-endpoints)
- [The resources](#the-resources)
- [The certificate extension](#the-certificate-extension)
- [The write semantics](#the-write-semantics)
- [The logs](#the-logs)
- [The limits](#the-limits)
- [Paging](#paging)
- [The runtime state](#the-runtime-state)
- [The versions](#the-versions)
- [The onboarding guide](#the-onboarding-guide)

## The channel

Two endpoints, both relative to the **dash API** — the dashboard's API
base address, `https://dash.kynocdn.com/api/v1/` by default:

| endpoint | direction | what |
| --- | --- | --- |
| `GET {dash_api}connect` | node → dashboard | the **subscription**: an SSE stream of commands |
| `POST {dash_api}result` | node → dashboard | the **result** of one command |

The base address ends with a slash; a base without one is normalised
(`{base}/connect`, not `{base}connect` replacing the last segment).

The address must be an absolute `http` or `https` URL. The protocol
does **not** insist on TLS: the address is the operator's to fill in,
and a self-hosted deployment — or a test environment — often has no
certificate at all. A scheme that is neither is a typo, and a typo is
refused at the door.

**The cost of a plain-HTTP address**: the node key and the access
token travel in clear text on such a link, so a third party on the
path can read them and impersonate the node. **The command stream is
in clear text too**: the frames the dashboard pushes down the
subscription carry no signature of their own — the handshake
authenticates the *answer's headers*, not the frames that follow — so
an on-path attacker can also inject commands and read every result
the node posts back. Production deployments should use HTTPS, or
terminate TLS in a reverse proxy in front of the dashboard.

The node's settings page says so where the operator fills the address
in: a plain-HTTP address that leaves the machine carries a warning.

There is **nothing else**: the gateway binds no port for the dashboard,
and the command channel shares nothing with the admin UI — no cookie,
no session, no CSRF.

### The connect request

```http
GET /api/v1/connect HTTP/1.1
Authorization: Bearer <node key>
X-Pangolin-Node-Ts: <unix seconds>
X-Pangolin-Node-Nonce: <32 hex characters>
X-Pangolin-Access-Token: <the organisation's access token>
X-Pangolin-Node-Hostname: <the node's hostname>
Accept: text/event-stream
```

| header | value |
| --- | --- |
| `Authorization` | `Bearer` followed by the node's **node key**. The scheme is case-insensitive; the key must not be empty and must be visible ASCII — it travels in this header. |
| `X-Pangolin-Node-Ts` | The request's Unix timestamp in seconds, decimal. |
| `X-Pangolin-Node-Nonce` | 32 hex characters (16 random bytes). A nonce is used **once**. |
| `X-Pangolin-Access-Token` | The organisation's **access token** — the enrolment token. **Optional**: the header is present only when the node has an access token configured, and it rides on **every** connect request for as long as it is configured. The dashboard consults it only for a node key it does not know yet. |
| `X-Pangolin-Node-Hostname` | The node's hostname — readable information only. It takes part in no check. |
| `Accept` | `text/event-stream`. |

The node signs **nothing**: there is no signature header any more. The
node key travels in clear inside the bearer credential, so a signature
under the same key would say nothing the bearer does not.

### The result request

```http
POST /api/v1/result HTTP/1.1
Authorization: Bearer <node key>
X-Pangolin-Node-Ts: <unix seconds>
X-Pangolin-Node-Nonce: <32 hex characters>
Content-Type: application/json

{"id":"c-42","status":200,"headers":{"content-type":"application/json"},"body":"eyJ…"}
```

The three credentials are the same. The access token and the hostname
are **not** on the result request: the access token belongs to the
connect request, and the hostname is not a credential at all.

The dashboard answers `200` when it has taken the result, and a
non-`2xx` status when it has not. A result the dashboard refused stays
in the node's queue and is reported again after a backoff.

## The canonical string

The canonical string is the byte-level contract of the **dashboard's**
signature. Every line is terminated by a `\n` — **the last one
included** — so no field can contain a newline and no two different
requests share a canonical string.

```text
PANGOLIN-API-V4\n
{METHOD}\n
{PATH}\n
{TS}\n
{NONCE}\n
{sha256_hex(bearer)}\n
{sha256_hex(body)}\n
```

| field | definition |
| --- | --- |
| `METHOD` | The HTTP method, upper-cased. |
| `PATH` | The request target as sent — path **and** query string. Not percent-decoded. |
| `TS` | The timestamp, decimal Unix seconds. |
| `NONCE` | The nonce, verbatim. |
| `sha256_hex(bearer)` | The SHA-256 hex digest of the bearer credential — the node key — lower-case. |
| `sha256_hex(body)` | The SHA-256 hex digest of the raw request body, lower-case. |

A worked example — `GET /api/v1/connect` with the node key `secret`
and an empty body:

```text
PANGOLIN-API-V4\n
GET\n
/api/v1/connect\n
1700000000\n
0123456789abcdef0123456789abcdef\n
2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b\n
e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n
```

(The seven lines above are one line each; the example is wrapped for
readability.)

**The dashboard signs its answers over the same string** — the method
and path of the request it is answering, its own timestamp, and the
node's nonce echoed back. The node verifies it.

## The credentials

There are **two** credentials on the node's side, and they have
different jobs:

| credential | who makes it | what it is |
| --- | --- | --- |
| **node key** | the **node** | the node's identity on the channel and its credential: 32 bytes of cryptographic randomness, base64url without padding (43 characters). It travels in the `Authorization` header of every request. The dashboard only **records** it — it never generates it and never hands it down. |
| **access token** | the **dashboard** | the organisation's enrolment token. The node presents it on the connect request; the dashboard registers the node key it finds in the `Authorization` header. |

The **enrolment** works like this:

```
the node's connect request
├─ Bearer is a node key the dashboard knows ──► an existing node: let it through
└─ Bearer is unknown
   ├─ X-Pangolin-Access-Token present and equal to the organisation's token
   │  ──► register the Bearer as a new node key, let it through
   ├─ X-Pangolin-Access-Token present but not equal ──► 401 invalid_access_token
   └─ no X-Pangolin-Access-Token ──► 401 invalid_token
```

The node sends **both** on every connect request and keeps **no state**
about whether it is enrolled: the dashboard decides. An already-enrolled
node does not depend on the access token any more — the organisation's
token may be rotated or revoked without affecting the nodes that are
already known.

The dashboard's key is **compiled into the binary**
(`crates/api/src/dashboard.pub`). There is no runtime path that reads
a key file and no configuration knob that replaces it — changing the
dashboard's key means a new release. The node publishes the key's
fingerprint (the SHA-256 hex digest of the raw public key) in
`GET /api/v1/instance`, so an operator can see which key the node
trusts.

The dashboard checks the node's request with four checks, cheapest
first:

| # | check | failure |
| --- | --- | --- |
| 1 | the three headers are present and well-formed | `400 malformed_request` |
| 2 | `\|now - ts\| ≤ 300` | `401 timestamp_out_of_window` |
| 3 | the node key is known — or the access token enrols it | `401 invalid_token` / `401 invalid_access_token` |
| 4 | the nonce was not used inside the window | `401 replayed_nonce` |

The node's own view of a refusal is written down in the node's log and
on the settings page in the **node's own words** — the dashboard's
`message` is never echoed back, because it is third-party text and a
credential must not reach the log:

| `error.code` | what the node writes down |
| --- | --- |
| `invalid_access_token` | the dashboard refused the access token — it was rotated, revoked or never valid; update it on the settings page |
| `invalid_token` | the dashboard does not know this node key — the node was never enrolled, or its record was deleted |
| `timestamp_out_of_window` | the dashboard refused the request: this machine's clock is more than five minutes off |
| anything else | the dashboard refused the connect request: `{status} ({code})` |

## The handshake

The dashboard answers the `connect` request with the three headers that
prove it holds the dashboard's private key:

```http
HTTP/1.1 200 OK
Content-Type: text/event-stream
X-Pangolin-Dashboard-Ts: <unix seconds>
X-Pangolin-Dashboard-Nonce: <the node's nonce, echoed>
X-Pangolin-Dashboard-Sig: <base64url(ed25519 signature)>
```

The node refuses the subscription unless **all** of the following
hold:

1. the echoed nonce is **the nonce the node just sent**;
2. the timestamp is inside the ±300 s window;
3. the signature verifies against the compiled-in key.

The signature covers the canonical string of the **connect request**,
with the dashboard's own timestamp and the echoed nonce:

```text
PANGOLIN-API-V4\n
GET\n
/api/v1/connect\n
{dashboard's ts}\n
{node's nonce}\n
{sha256_hex(node key)}\n
{sha256_hex("")}\n
```

The nonce is the replay protection: the node generates a **fresh** one
for every request, and the answer has to echo exactly that one — so a
captured answer from an earlier attempt cannot pass. The dashboard
mirrors the rule on its side: it remembers the nonces it has already
answered and refuses a request that reuses one.

A refused handshake is not fatal: the node backs off and tries again.

## The commands and the results

The subscription is a plain [Server-Sent Events](https://html.spec.whatwg.org/multipage/server-sent-events.html)
stream. The dashboard sends one `data:` frame per command:

```json
{ "id": "c-42", "method": "GET", "path": "/api/v1/sites", "body": null }
```

| field | meaning |
| --- | --- |
| `id` | The dashboard's id for this command. The node carries it back verbatim. |
| `method` | The HTTP method, upper-case. |
| `path` | The request target — path **and** query string, as in today's REST API (`/api/v1/logs/bot/raw?date=2026-01-02`). |
| `body` | The request body as a JSON value. `null` or absent means "no body". The node serialises it compactly. |

The node executes the command with the very same router the REST API
used — the resource shapes, the error envelope, the write semantics
and the validators are **the ones this document describes**. A command
whose path is not inside `/api/v1/` is answered with the namespace's
`404`, and a command that fails is answered with its error envelope.
Neither ends the subscription.

The node reports the result with `POST {dash_api}result`:

```json
{ "id": "c-42", "status": 200, "headers": { "content-type": "application/json" }, "body": "eyJ…" }
```

| field | meaning |
| --- | --- |
| `id` | The id of the command this result belongs to. |
| `status` | The HTTP status the command's request answered with. |
| `headers` | The response headers, as a map of lower-case names to values. |
| `body` | The response body, **base64**-encoded. Base64 and not text: the body of a raw-log command is arbitrary bytes, and the encoding has to survive the round trip unchanged. |

The dashboard correlates the result with the command by `id`. A command
the dashboard retried — because its answer did not arrive — is
executed **again**: the second answer is the resource's own conflict
(`409 site_exists`), and the first write is not undone. The dashboard
treats the conflict as "the write happened".

## The error envelope

Every failure answers with the same shape:

```json
{ "error": { "code": "site_not_found", "message": "no site named 'x'", "field": null } }
```

- `code` is **stable** and machine-readable — a dashboard branches on
  it, never on the message.
- `message` is for the operator's log.
- `field` names the offending input when there is one, `null`
  otherwise.

| code | HTTP | meaning |
| --- | --- | --- |
| `malformed_request` | 400 | a header is missing or malformed, or the body is not valid JSON |
| `unauthorized` | 401 | the catch-all for an authentication failure |
| `timestamp_out_of_window` | 401 | the timestamp is outside the ±300 s window |
| `invalid_token` | 401 | the node key is not known |
| `invalid_access_token` | 401 | the access token is not known, or was rotated or revoked |
| `replayed_nonce` | 401 | the nonce was already used inside the window |
| `not_found` | 404 | no such endpoint |
| `<resource>_not_found` | 404 | no such resource (e.g. `site_not_found`) |
| `<resource>_exists` | 409 | the resource already exists (e.g. `site_exists`) |
| `<field>_invalid` | 422 | a field failed validation (e.g. `backend_invalid`) |
| `cidr_default_route` | 422 | a source range is a default route (`0.0.0.0/0`, `::/0`) — it matches every address, so it is refused |
| `internal_error` | 500 | something the API did not expect |

A successful response is the **resource itself** — a list is a JSON
array, a single resource is the object. There is no envelope around
it.

## The endpoints

### Reads

| method | path | answers | paging |
| --- | --- | --- | --- |
| `GET` | `/api/v1/instance` | what this node tells about itself | — |
| `GET` | `/api/v1/sites` | `Site[]` | yes |
| `GET` | `/api/v1/sites/{name}` | `Site` | — |
| `GET` | `/api/v1/domains` | `Domain[]` | yes |
| `GET` | `/api/v1/domains/{domain}` | `Domain` | — |
| `GET` | `/api/v1/dns_providers` | `DnsProviderView[]` | yes |
| `GET` | `/api/v1/dns_providers/{name}` | `DnsProviderView` | — |
| `GET` | `/api/v1/tun` | `TunView[]` | yes |
| `GET` | `/api/v1/tun/{name}` | `TunView` | — |
| `GET` | `/api/v1/ip_rules` | `IpRule[]` | yes |
| `GET` | `/api/v1/site_rate_limits` | `SiteRateLimitView[]` | yes |
| `GET` | `/api/v1/site_rate_limits/{site}` | `SiteRateLimitView` | — |
| `GET` | `/api/v1/site_rate_limit_bots` | `SiteRateLimitBotsView[]` | yes |
| `GET` | `/api/v1/site_rate_limit_bots/{site}` | `SiteRateLimitBotsView` | — |
| `GET` | `/api/v1/site_providers` | `SiteProviderView[]` | yes |
| `GET` | `/api/v1/site_providers/{site}` | `SiteProviderView` | — |
| `GET` | `/api/v1/site_origin_allow` | `SiteOriginAllowView[]` | yes |
| `GET` | `/api/v1/site_origin_allow/{site}` | `SiteOriginAllowView` | — |
| `GET` | `/api/v1/system_config` | `SystemConfig` | — |
| `GET` | `/api/v1/badbots_config` | `BadbotsSettingsView` | — |
| `GET` | `/api/v1/providers` | `ProvidersView` | — |
| `GET` | `/api/v1/certs` | `CertView[]` | yes |
| `GET` | `/api/v1/certs/{domain}` | `CertView` | — |
| `GET` | `/api/v1/certs/{domain}/blob` | the blob, `text/plain` | — |

### Writes

| method | path | semantics |
| --- | --- | --- |
| `POST` | `/api/v1/sites` | full replace |
| `PUT` | `/api/v1/sites/{name}` | full replace |
| `DELETE` | `/api/v1/sites/{name}` | idempotent |
| `POST` | `/api/v1/domains` | full replace |
| `PUT` | `/api/v1/domains/{domain}` | full replace |
| `DELETE` | `/api/v1/domains/{domain}` | idempotent |
| `POST` | `/api/v1/dns_providers` | full replace |
| `PUT` | `/api/v1/dns_providers/{name}` | full replace |
| `DELETE` | `/api/v1/dns_providers/{name}` | idempotent |
| `POST` | `/api/v1/tun` | full replace |
| `PUT` | `/api/v1/tun/{name}` | full replace |
| `DELETE` | `/api/v1/tun/{name}` | idempotent |
| `POST` | `/api/v1/ip_rules` | full replace |
| `DELETE` | `/api/v1/ip_rules/{id}` | idempotent |
| `PUT` | `/api/v1/site_rate_limits/{site}` | full replace |
| `DELETE` | `/api/v1/site_rate_limits/{site}` | idempotent |
| `PUT` | `/api/v1/site_rate_limit_bots/{site}` | **replace** |
| `PUT` | `/api/v1/site_providers/{site}` | full replace |
| `DELETE` | `/api/v1/site_providers/{site}` | idempotent |
| `PUT` | `/api/v1/site_origin_allow/{site}` | **replace** |
| `PUT` | `/api/v1/system_config` | full replace (issue #273) |
| `PUT` | `/api/v1/badbots_config` | full replace (issue #273) |
| `PUT` | `/api/v1/certs/{domain}` | install (overwrite) a certificate |
| `DELETE` | `/api/v1/certs/{domain}` | idempotent |
| `POST` | `/api/v1/reload` | — |

Every write reloads the in-memory indexes, so the next proxied
request sees the change — exactly like the admin UI's form
submissions.

## The resources

### `Site`

```json
{
  "name": "example",
  "backend": "http://127.0.0.1:8080",
  "enabled": true,
  "created_at": "2026-01-01T00:00:00Z",
  "updated_at": "2026-01-01T00:00:00Z",
  "host_mode": "passthrough",
  "host_custom": null,
  "domain_count": 0
}
```

| field | type | meaning |
| --- | --- | --- |
| `name` | string | the site's name; its primary key |
| `backend` | string | `<url>` or `<tun>:<url>` |
| `enabled` | boolean | whether the site is served |
| `created_at` / `updated_at` | RFC-3339 string | |
| `host_mode` | `backend` \| `passthrough` \| `custom` | how the `Host` header is set |
| `host_custom` | string \| null | the custom `Host` value |
| `domain_count` | integer | the number of domains of the site |

**Write body** — every field is optional:

```json
{
  "name": "example",
  "backend": "http://127.0.0.1:8080",
  "enabled": true,
  "host_mode": "passthrough",
  "host_custom": null,
  "rate_limit": { "…": "…" },
  "rate_limit_bots": ["gptbot"],
  "provider": { "…": "…" }
}
```

The structured backend fields of the admin's form (`route_mode`,
`direct_protocol`, `direct_host`, `tun_name`, `tunnel_protocol`,
`tunnel_host`) are accepted too, and are consulted when `backend` is
empty.

`enabled` is the one flag that keeps the stored value when the body
omits it: a body that only changes the backend must not switch a
paused site back on. On create, an omitted `enabled` means `true`.

### `Domain`

```json
{
  "domain": "example.com",
  "site_name": "example",
  "enabled": true,
  "auto_issue": false,
  "dns_provider": null,
  "challenge_kind": null,
  "created_at": "2026-01-01T00:00:00Z"
}
```

`challenge_kind` is `null` (the planner picks) or one of `http-01`,
`dns-01`, `dns-persist-01`.

### `DnsProviderView`

```json
{
  "name": "cf",
  "kind": "cloudflare",
  "enabled": true,
  "created_at": "2026-01-01T00:00:00Z",
  "updated_at": "2026-01-01T00:00:00Z",
  "has_api_token": true
}
```

`has_api_token` reports whether the provider's **secret** is
configured — the Cloudflare API token, the Aliyun access key secret
or the Tencent secret key, depending on the kind. The secret itself
is never part of any answer.

**Write body**:

```json
{
  "name": "cf",
  "kind": "cloudflare",
  "enabled": true,
  "api_token": "…"
}
```

The credential fields depend on the kind: `api_token` (Cloudflare),
`access_key_id` / `access_key_secret` / `region` (Aliyun),
`secret_id` / `secret_key` (Tencent). A credential the body omits
keeps the stored one.

### `TunView`

```json
{
  "name": "office",
  "enabled": true,
  "online": false,
  "registered_at": null,
  "last_seen_at": null,
  "expires_at": null,
  "has_token": true,
  "last_error": "the tunnel node presented a token that does not match the stored one",
  "last_error_kind": "token_mismatch",
  "last_error_at": "2026-12-08T01:45:11Z",
  "last_error_transport": "quic"
}
```

The token is **never** part of a read answer. It is returned exactly
once — in the answer of the `POST` that created the tunnel, and in the
answer of the `PUT` that rotated it.

The four `last_error*` keys are **always present** and `null` for a tun
the gateway has never refused (issue #285). `last_error` is the
gateway's own technical wording and is not translated — `last_error_kind`
is the closed set to localise and aggregate on:

| `last_error_kind` | the gateway refused the connection because |
| --- | --- |
| `token_mismatch` | the presented token's sha256 is not the stored one |
| `expired` | the token's `expires_at` is in the past |
| `disabled` | the row is `enabled = 0` |
| `protocol_version` | the tun speaks a protocol version the gateway does not |

The `duplicate_name` kind is gone (issue #291): a tunnel node can hold
several sessions at once, so a second connection under the same name
is not a failure any more. A row that still carries the old value
shows it verbatim — it is an identifier outside the closed set — and
the gateway never writes it again.

`last_error_transport` is `quic` or `tcp`. The text never carries the
token or its sha256, and a successful connection clears all four — the
keys are an **additive** change: no existing key changed type or
meaning, so the API version does not move. See
[tunnel design](../design/tunnel.md) for when the gateway records an
error and when it does not.

**Write body**:

```json
{
  "name": "office",
  "token": "…",
  "enabled": true,
  "expires_at": "2026-06-01T00:00:00Z"
}
```

`expires_at` accepts RFC-3339 and the admin form's
`YYYY-MM-DDTHH:MM` (UTC). A token the body omits keeps the stored
one; on create, one is generated.

### `IpRule`

```json
{
  "id": "global|whitelist|1.2.3.0/24",
  "scope": "global",
  "kind": "whitelist",
  "cidr": "1.2.3.0/24",
  "note": null,
  "created_at": "2026-01-01T00:00:00Z"
}
```

`scope` is `global` or the name of a site. `kind` is `whitelist` or
`blacklist`. The `id` is the rule's natural key
(`<scope>|<kind>|<cidr>`) and is what `DELETE
/api/v1/ip_rules/{id}` takes.

The id carries characters a request target may not (`|` and `/`), so
it is **percent-encoded** in the path — `global%7Cblacklist%7C10.0.0.0%2F8`
— and the router decodes the segments before it matches them.

**Write body**:

```json
{ "scope": "global", "kind": "whitelist", "cidr": "1.2.3.0/24", "note": null }
```

### `SiteRateLimitView`

```json
{ "site_name": "example", "policy": { "…": "…" } }
```

The `policy` is the rate-limit policy:

```json
{
  "enabled": true,
  "req_limit": 100,
  "req_window_secs": 60,
  "page_limit": 0,
  "page_window_secs": 3600,
  "ip_capacity": 16384,
  "throttle_capacity": 65536,
  "throttle_secs": 600,
  "custom_429_body": null,
  "custom_403_body": null
}
```

**Write body** — the same fields, all optional. The object replaces the
stored policy as a whole, so an omitted field falls back to its
default (not to the stored value).

### `SiteRateLimitBotsView`

```json
{ "site_name": "example", "bots": ["ccbot", "gptbot"] }
```

The bots are the known-bot ids that are **not** exempt from the
site's rate limits. The write body is `{ "bots": ["…"] }` — the list
is the site's list, so an entry the body omits is **removed**.

### `SiteProviderView`

```json
{
  "site_name": "example",
  "provider": "cloudflare",
  "client_ip_header": "CF-Connecting-IP",
  "country_header": "CF-IPCountry",
  "region_header": null,
  "origin_guard_enabled": true
}
```

Every field but `site_name` is nullable: `null` means "inherit the
global default".

**Write body**:

```json
{
  "provider": "cloudflare",
  "client_ip_header": "CF-Connecting-IP",
  "country_header": "CF-IPCountry",
  "region_header": null,
  "origin_guard": "on",
  "origin_allow": ["1.2.3.0/24"]
}
```

`provider` is one of `direct`, `cloudflare`, `fastly`, `cloudfront`,
`bunny`, `akamai`, `azure_front_door`, `cdn77`, `aliyun`,
`aliyun_esa`, `tencent_cdn`, `edgeone`, `custom_lb`.
`origin_guard` is `inherit`, `off` or `on`. `origin_allow` is the
list of manual source ranges.

A **default route** in `origin_allow` — `0.0.0.0/0` or `::/0` — is
refused with `422 cidr_default_route` and the field `origin_allow`:
it matches every address, so it is not a range but "allow the whole
internet", and the origin guard's allowlist must never hold one.
`PUT /api/v1/site_origin_allow/{site}` refuses the same value with
the **same code** and the field `cidrs` — the code is the branch key
a dashboard acts on, the field names the input of the request that
carried it.

A range that is not a CIDR at all is refused too — `422
provider_invalid` here, `422 cidr_invalid` on the
`site_origin_allow` endpoint. That difference predates the default
route rule and is kept as it is: both are a `422` on the same
field's worth of input, and the message says which.

### `SiteOriginAllowView`

```json
{ "site_name": "example", "cidrs": ["1.2.3.0/24"] }
```

The write body is `{ "cidrs": ["…"] }` — the list is the site's list,
so an entry the body omits is **removed**.

A **default route** — `0.0.0.0/0` or `::/0` — is refused with `422
cidr_default_route` and the field `cidrs`: it matches every address,
so it is not a range but "allow the whole internet", and the origin
guard's allowlist must never hold one. `PUT
/api/v1/site_providers/{site}` refuses the same value with the same
code and the field `origin_allow`.

### `SystemConfig`

```json
{
  "provider": "cloudflare",
  "pgl_headers_enabled": true,
  "client_ip_header": "CF-Connecting-IP",
  "client_country_header": null,
  "client_region_header": null,
  "origin_guard_enabled": false,
  "log_access_retention_days": 7,
  "log_bot_retention_days": 30,
  "log_referer_retention_days": 30,
  "log_cleanup_interval_secs": 3600,
  "updated_at": "2026-01-01T00:00:00Z",
  "revision": 7,
  "synced_revision": 7
}
```

**Write body** — the write **replaces** the stored configuration: the
body is the desired state, and a field the body omits is cleared or
falls back to its default. `provider` is the one field with no
default: the enum has no "unset" member, so a body without one is
refused with `422 system_config_invalid`.

The four `log_*_retention*` fields carry the log retention (issue
#406): how many days each of the three per-day JSONL streams keeps
(`0` = forever) and how often the cleanup worker sweeps them, in
seconds (`0` = the periodic sweep is off). They are ordinary content
of the row: a changed retention moves `revision` like any other
change.

The node checks the ranges before it writes: a retention is `0` …
`3650` days and the cleanup interval is `0` or `60` …
`31536000` seconds. A value outside them is refused with
`422 system_config_invalid` — the row keeps its old value. The bounds
also keep the values inside the `INTEGER` the row stores them in, so
a body can never write a row the node cannot read back.

**A dashboard that does not send the four fields resets them.** The
replace semantics apply to them like every other field of the row, so
a dashboard that predates issue #406 — one that never learned the
fields — puts the node back to `7` / `30` / `30` / `3600` with every
push. A dashboard that manages the retention sends all four fields on
every push.

**The dashboard pushes the four fields only to a node that knows them.**
The `GET` answer is how it finds out: a node whose
`GET /api/v1/system_config` does not carry `log_access_retention_days`
is a node that predates issue #406, and pushing the field to it is
refused — the body carries a field the node does not know, and the
node answers `400 malformed_request`. The dashboard reads the node's
capabilities from the answer and leaves the field out of the push for
a node that does not carry it.

`revision` and `synced_revision` are the two version counters — see
[the versions](#v3--the-dashboard-owns-the-global-configuration-issue-273).

### `BadbotsSettingsView`

```json
{
  "enabled": true,
  "evidence_policy": "lenient",
  "has_abuseipdb_api_key": true,
  "has_crowdsec_api_key": false,
  "updated_at": "2026-01-01T00:00:00Z",
  "revision": 3,
  "synced_revision": 3
}
```

**Write body** — the write **replaces** the stored configuration:

```json
{
  "enabled": true,
  "evidence_policy": "strict",
  "abuseipdb_api_key": "…",
  "crowdsec_api_key": null
}
```

A credential is `null` to **clear** it and a non-empty string to
replace it; an omitted credential — or an empty one — **keeps the stored
one**. The credential is the one exception to the replace semantics,
because the dashboard cannot read a key back and could never restore
one it never saw: "omitted" must not wipe a credential the dashboard
does not even know about.

### `InstanceView`

```json
{
  "node_id": "gateway-01",
  "version": "0.1.0",
  "uptime_seconds": 3600,
  "dashboard_key_fingerprint": "…",
  "dash_api": "https://dash.kynocdn.com/api/v1/",
  "is_cluster": true,
  "tunnel_nodes": [
    { "name": "office", "online": true, "last_seen_at": "2026-01-01T00:00:00Z" }
  ],
  "capabilities": ["instance", "sites", "…"]
}
```

`node_id` is the machine's **hostname**, read at runtime (issue #364).
It replaced the `instance_id` field, which held a random value
generated on the first boot and stored in the database. The hostname
is cleaned with the tunnel's own rule — only `[A-Za-z0-9._-]`
survives, cut at 64 characters — so a node and its tun spell a host
the same way. A host that cannot name itself reports `unknown`.

The hostname **follows the machine**: a renamed host reports its new
name, and a container that is not given one reports its container id,
which changes on every restart. The dashboard identifies a node by the
**bearer token**, not by this id — the id is what an operator reads
to tell two nodes apart, so a fleet that wants a stable name has to
set the hostname (a container's `--hostname`, a Kubernetes
`spec.hostname`).

`dashboard_key_fingerprint` is the SHA-256 hex digest of the public
key the node trusts — the dashboard shows it so an operator can tell
at a glance which key the node has.

`dash_api` is the dashboard's API base address the node dials out to.
It replaced the old `dashboard` object: the node no longer learns the
dashboard's address from an inbound call, and the dashboard does not
need one — the node comes to it.

`is_cluster` is the node's **runtime mode** (issue #371). `false` is
the standalone mode: the node issues its certificates itself and never
dials the dashboard. `true` is the cluster mode: the node dials the
dashboard, asks it for a permit before every issuance and shares the
result with the fleet. The mode is not a configuration key — the
operator changes it on the node's settings page.

### `ProvidersView`

```json
{
  "providers": [
    {
      "key": "cloudflare",
      "label": "Cloudflare",
      "description": "…",
      "range_count": 15,
      "fetched_at": "2026-01-01T00:00:00Z",
      "status": "ok",
      "last_error": null,
      "stale": false,
      "rejections": 0
    }
  ],
  "total_guard_rejections": 0
}
```

## The certificate extension

A node in the **cluster mode** shares its certificates with the fleet:
it asks the dashboard for a **permit** before it issues, publishes the
result to the dashboard's central store, and installs the certificates
the dashboard hands down (issue #371). The node's side of it is in
[`../design/cert-central.md`](../design/cert-central.md).

The extension is **part of the protocol**: a dashboard that serves a
cluster node implements it. The node does not negotiate it — there is
no capability handshake and no new header — so a dashboard that does
not implement it simply refuses the endpoints below.

### The direction of the traffic

The node has **no inbound management port**. Everything the dashboard
wants of the node travels down the existing subscription as a command
frame, and the node executes it with its own `/api/v1/` routes. The
node never serves an HTTP request from the dashboard.

| direction | shape |
| --- | --- |
| dashboard → node | a command frame: `PUT /api/v1/certs/{domain}` |
| node → dashboard | an HTTP request the node makes: `POST {dash_api}certs/permits` |

### The node's endpoints (the command frames' targets)

| method | path | semantics |
| --- | --- | --- |
| `GET` | `/api/v1/certs` | the certificates this node holds, paged |
| `GET` | `/api/v1/certs/{domain}` | one certificate's view |
| `GET` | `/api/v1/certs/{domain}/blob` | the blob, `text/plain` |
| `PUT` | `/api/v1/certs/{domain}` | install (overwrite) a certificate |
| `DELETE` | `/api/v1/certs/{domain}` | withdraw a certificate, idempotent |

A wildcard in the path is percent-encoded (`%2A.example.com`); the
node decodes it before it looks the certificate up.

`GET /api/v1/instance` reports the capability `"certs"` and the
node's `is_cluster` mode.

### `CertView`

```json
{
  "domain": "*.example.com",
  "sans": ["*.example.com", "example.com"],
  "status": "issued",
  "source": "central",
  "expires_at": "2026-12-20T12:00:00Z",
  "issued_at": 1795000000,
  "sha256": "…",
  "size": 3456
}
```

`sha256` is the digest of the blob the node holds and `size` its size
in bytes — the dashboard compares them to tell whether the copy in its
central store is behind the one on the node. `sans`, `expires_at` and
`issued_at` are parsed by the node **out of the leaf certificate**: the
node does not take an external claim about them on trust.

`source` says where the blob came from: `acme` (the node signed it),
`manual` (the operator's own file) or `central` (the dashboard handed
it down). It does **not** decide the renewal.

### Installing a certificate

The body of `PUT /api/v1/certs/{domain}` carries the **blob** and
nothing else:

```json
{ "blob": "-----BEGIN PRIVATE KEY-----\n…\n-----END CERTIFICATE-----" }
```

Everything else — the SAN list, the expiry, the issuance time — is
parsed out of the leaf certificate by the node.

The node validates the material before it stores anything:

| what | the answer |
| --- | --- |
| the blob does not parse | `422 cert_invalid` |
| the private key does not belong to the leaf | `422 cert_invalid` |
| the leaf's SANs do not cover the name | `422 cert_invalid` |
| the certificate is expired | `422 cert_invalid` |
| the node is in the standalone mode | `409 cert_mode_local` |

A refused material changes **nothing** on the node: no blob, no row,
no cache invalidation. An accepted one overwrites the certificate the
node held — one fleet, one certificate — and the answer is the
certificate's view.

### The dashboard's endpoints (the node calls them)

The node's requests carry the **same credentials** as every other
request on the channel: the node key as the bearer credential, the
timestamp and the nonce. There is no new authentication scheme.

| method | path | semantics |
| --- | --- | --- |
| `POST` | `{dash_api}certs/permits` | ask for a permit to issue |
| `POST` | `{dash_api}certs` | publish a signed certificate |
| `POST` | `{dash_api}certs/challenges` | publish an http-01 challenge |
| `GET` | `{dash_api}certs/challenges/{token}` | pull a challenge's key authorization |

#### The permit

```http
POST {dash_api}certs/permits
{"domain": "*.example.com"}

→ 200 {"granted": true, "permit_id": "p-42", "expires_at": "2026-12-20T12:30:00Z"}
→ 200 {"granted": false, "reason": "held_by_other", "holder": "gw-02", "retry_after_secs": 60}
```

| reason | what it means |
| --- | --- |
| `held_by_other` | another node holds the permit for this identifier |
| `covered` | the central store already has a certificate that covers the name |
| `not_issuer` | the node has no `domains` row for the name — it cannot sign it |

The identifier is the certificate's **primary domain** — the
certificate that covers the name, not the name itself. Two nodes that
serve the same name therefore ask for the same identifier, and the
dashboard hands out one permit. A node that does not hold the
certificate's own `domains` row cannot sign it: its request is
refused with `not_issuer`, and the node that does hold the row renews
the certificate.

The permit's TTL is the dashboard's decision (an hour is a sensible
default). It exists so that an issuer that dies mid-flight does not
lock the identifier for ever — when it expires, the next applicant
takes over.

A refused permit is **not** an error: the node records it, shows it in
its activity feed and waits for its next renewal tick.

#### The published certificate

```http
POST {dash_api}certs
{"domain": "*.example.com", "blob": "<the private key PEM followed by the chain>"}
```

The dashboard stores the blob, compares its digest with the copies the
nodes hold and hands it down to the nodes that serve the name.

#### The challenges

```http
POST {dash_api}certs/challenges
{"domain": "example.com", "token": "…", "key_authorization": "…"}

GET {dash_api}certs/challenges/{token}
→ 200 {"token": "…", "key_authorization": "…"}
```

An http-01 challenge has to be answered by whichever node the ACME
validator reaches. The issuer writes the challenge file **and**
publishes the challenge; a peer that has no copy of the file pulls the
answer from the dashboard. The node looks at its **own** file first —
a hit costs no round trip and has no race.

### The new error codes

| code | HTTP | what it means |
| --- | --- | --- |
| `cert_not_found` | 404 | the node does not hold this certificate |
| `cert_invalid` | 422 | the material is not usable |
| `cert_mode_local` | 409 | the node is in the standalone mode and refuses a pushed certificate |
| `cert_mode_cluster` | 409 | the node is in the cluster mode and refuses a hand-uploaded certificate — the refusal is the admin UI's own upload form (`POST /certs/new`), not an `/api/v1/` endpoint |

## The write semantics

Two rules, and the resource decides which one applies:

- **replace** — the body is the final set. An entry the body omits is
  **removed**. `site_rate_limit_bots` and `site_origin_allow`.
- **full replace** — the body replaces the resource as a whole; an
  optional field the body omits is cleared or falls back to its
  default. Everything else, including the two global singletons
  `system_config` and `badbots_config` (issue #273).

There is **no merge** any more. Until v3 the two global singletons were
merged — a field the body omitted kept the stored value — and the two
writers of those rows each changed half of them. The dashboard is now
the single source of truth: what it pushes is what the node gets.

The API validates through the **admin UI's own parsers**, so a body
the HTML form would reject is rejected here too — with the same
message. What differs is only what an omitted field means.

### The exceptions

Three places keep the stored value instead of clearing it, because
clearing it would be a trap:

- **`enabled`** (a site and a domain) — an omitted `enabled` keeps the
  stored value. A body that only changes the backend must not switch
  a paused site back on. On create, an omitted `enabled` means `true`.
- **The site's sub-objects** — `rate_limit`, `rate_limit_bots` and
  `provider` are writes to the **sub-resources**
  (`site_rate_limits`, `site_rate_limit_bots`, `site_providers`),
  each of which has its own endpoint and its own semantics. An
  omitted sub-object leaves that sub-resource alone; a present one
  replaces it as the sub-resource's own rule says. The site's own
  fields — `backend`, `host_mode`, `host_custom` — are replaced.
- **The credentials** (`badbots_config`) — an omitted (or empty)
  `abuseipdb_api_key` or `crowdsec_api_key` keeps the stored key. A
  credential is write-only: the dashboard only ever sees *whether* a
  key is configured, so it could never restore a key it has not read.

A `PUT` of a per-site sub-resource for a site that does not exist is
a `404 site_not_found`: the sub-resource tables carry no foreign key,
so an orphan row would attach itself to a site of that name created
later.

## The logs

The API serves the logs **raw**: the analysis belongs to the
dashboard.

| method | path | answers |
| --- | --- | --- |
| `GET` | `/api/v1/logs/bot/dates` | `["2026-01-02", "2026-01-01"]` — the dates a file exists for, newest first |
| `GET` | `/api/v1/logs/bot/raw?date=YYYY-MM-DD` | the raw `bot-YYYY-MM-DD.jsonl`, byte for byte, as `text/plain` |
| `GET` | `/api/v1/logs/referer/dates` | the same, for the referer log |
| `GET` | `/api/v1/logs/referer/raw?date=YYYY-MM-DD` | the raw `referer-YYYY-MM-DD.jsonl` |
| `GET` | `/api/v1/logs/access` | the in-memory access log, one JSON object per entry |
| `GET` | `/api/v1/logs/tun` | the in-memory tun log, one JSON object per row, oldest first |

Each object of `/api/v1/logs/access` carries an optional `referer` key — the
`Referer` header the client sent, verbatim. The key is absent for a request
that carried no `Referer` header (issue #228). The value is the raw header,
so it may carry userinfo or query tokens: the payload is secret-bearing
material, like the rest of the access log.

Each object of `/api/v1/logs/tun` is one row of the tun log (issue #293): a
request that went through a tunnel, a tunnel-layer failure, or a tunnel node
coming or going. `kind` is `request`, `error` or `event`; `error_kind` is the
machine-readable classification of a failure, and `error` is its reason. The
optional keys are **absent** when they do not apply — a lifecycle event
carries no request fields. The rows are volatile: a restart of the gateway
clears them. See [design/tun-log.md](../design/tun-log.md).

A `date` that is not `YYYY-MM-DD` is a `422 date_invalid`; a file
that does not exist is a `404 bot_log_not_found` (or
`referer_log_not_found`).

The raw log is **binary** as far as the channel is concerned: it travels
base64-encoded in the result's `body`, so a byte-for-byte read is
guaranteed.

## The limits

The **report** — the POST the node sends — is capped at **1 MiB**, the
same limit the inbound API put on a request body. The dashboard
refuses a bigger one with a `413`.

A command whose **answer** is bigger than the limit — the raw log of a
busy day, say — is answered with an **error**: the node reports
`413 result_too_large` instead of the body. The dashboard learns that
the command failed; it does not wait for an answer that never comes.
A resource that does not fit has to be fetched in pieces.

## Paging

A list that does not fit into one report has to be fetched in pieces
(see [The limits](#the-limits)). Every **list** endpoint therefore
takes two **optional** query parameters:

| parameter | meaning | accepted |
| --- | --- | --- |
| `limit` | the most entries this answer carries | a positive decimal integer |
| `offset` | the entries this answer skips | a non-negative decimal integer |

The two are independent:

```text
GET /api/v1/domains?limit=500&offset=0     → [ … 500 entries … ]
GET /api/v1/domains?limit=500&offset=500   → [ … 500 entries … ]
GET /api/v1/domains?limit=500&offset=1000  → [ … the rest … ]
GET /api/v1/domains                        → [ … all of them … ]
```

`limit` alone takes the first `limit` entries; `offset` alone skips
`offset` entries and takes the rest; together they take the entries
`offset + 1 … offset + limit`. Without either parameter the answer is
the whole list — the shape and the contents are exactly what they
were before the parameters existed.

The answer is still a **bare JSON array**: no envelope, no total, no
`Link` header. A client has read to the end when an answer carries
**fewer entries than the `limit` it asked for** — that is the only
end-of-list signal there is.

An `offset` past the end of the list is an **empty array** (`200`),
not an error: reading to the end is a normal path. A parameter that
is not a valid integer is a `422`:

| request | answer |
| --- | --- |
| `?limit=abc` | `422 limit_invalid` — `error.field` is `limit` |
| `?limit=0` | `422 limit_invalid` |
| `?limit=1.5` | `422 limit_invalid` |
| `?offset=-1` | `422 offset_invalid` — `error.field` is `offset` |

The endpoints that take the parameters are the nine list endpoints:
`/api/v1/sites`, `/api/v1/domains`, `/api/v1/dns_providers`,
`/api/v1/tun`, `/api/v1/ip_rules`, `/api/v1/site_rate_limits`,
`/api/v1/site_rate_limit_bots`, `/api/v1/site_providers` and
`/api/v1/site_origin_allow`. Every other endpoint ignores them — a
single resource is not paged, and a write does not read them.

**The order is stable.** The pages of a list follow one order, and it
is the order an unpaged read answers in:

| list | order |
| --- | --- |
| `/api/v1/sites` | `name` |
| `/api/v1/domains` | `domain` |
| `/api/v1/dns_providers` | `name` |
| `/api/v1/tun` | `name` |
| `/api/v1/ip_rules` | `scope`, `kind`, `cidr` |
| `/api/v1/site_rate_limits` | `site_name` |
| `/api/v1/site_rate_limit_bots` | `site_name`, `bot_name` |
| `/api/v1/site_providers` | `site_name` |
| `/api/v1/site_origin_allow` | `site_name` |

The orders of the first five come with the node's own query. The
per-site lists are read out of a map, so the API settles their order
by the site name before it cuts a page; the bots of a site keep the
order the node stores them in.

The order is a property of the node's **live** data: a list that
changes while it is being read is read as it is. A mirror of the node
is the state the dashboard saw, not a snapshot.

## The runtime state

The channel's settings live in the `api_config` table, not in
`ngx.yml`:

| column | meaning |
| --- | --- |
| `id` | Always 1 — the table is a singleton. |
| `node_key` | The node's own key, **in cleartext**. Empty means "the node has no key yet". |
| `access_token` | The organisation's enrolment token, **in cleartext**. Empty means "not configured". |
| `dash_api` | The dashboard's API base address. Empty means "the built-in default". |
| `is_cluster` | The node's runtime mode: `0` is standalone, `1` is a cluster node (issue #371). |
| `updated_at` | RFC-3339 timestamp of the last change. |

The id this node is known by is **not** a column: since issue #364 it
is the machine's hostname, read at runtime.

The operator sets the runtime mode, the access token and the dash API
on the node's `/settings` page (the "Dashboard" tab). The page also
shows the node id and the two credentials — **masked**: the operator
has to be able to read the node's identity and the token the
dashboard handed them, but they must not sit on the screen for
anybody else. The mask is a display concern: the field carries the
true value and submits the true value. The page is served with
`Cache-Control: no-store`. The card also shows the state of the
connection (`Connecting`, `Online` or `Offline`, the last handshake
and the last error), and it refreshes that state on its own.

Both credential fields behave like this (issue #371):

| field | empty field | absent field |
| --- | --- | --- |
| the node key | **clears** the stored key | keeps it |
| the access token | **clears** the stored token | keeps it |

A field that carries a value replaces what is stored. The rule is the
same for both credentials: what the form says is what is stored.

**The node key's entropy is the node's own business.** The gateway
generates the key the first time the channel needs it — 32 bytes of
cryptographic randomness, base64url without padding — and keeps it.
The operator may **replace** it in the settings page, and the panel
carries a **rotate** button for the common case. A rotation needs an
access token: the dashboard enrols the new key with it, and without
one the node would be locked out of its own channel with no way back.

A node key that is **cleared** is not filled in again behind the
operator's back: the channel generates the next one when it dials, and
it enrols itself with the access token under the same hostname — so
the dashboard sees a new node identity.

**The runtime mode decides whether the node dials at all.** A
standalone node (`is_cluster = 0`) never dials the dashboard, not even
with credentials in its row: it issues its certificates itself and has
no fleet to share them with. A cluster node (`is_cluster = 1`) dials
and needs an access token — it is the enrolment credential, and a node
without one cannot register itself.

The lifecycle of the key — and of the channel itself — is in
[`../design/dashboard-channel.md`](../design/dashboard-channel.md).

**The access token's entropy is the dashboard's responsibility.** It
must be at least 128 bits of random data, generated by the dashboard
for the organisation and handed to the operator.

Both are stored in cleartext because the node has to present them, and
they travel in request headers — so a database dump carries live
credentials.

There is **no switch**: the API is always on. The channel dials when
the node is a **cluster** node and there is an access token **or** a
node key; a node with neither simply does not dial the dashboard, and
the gateway serves the traffic as usual. A **standalone** node never
dials, whatever its row carries.

## The versions

### v1 — the inbound listener (issue #185, superseded)

The first version of the API was an **inbound** HTTP listener
(`api.listen` in `ngx.yml`, default `0.0.0.0:9443`) that the dashboard
called with `GET /api/v1/…`. Every request carried a bearer token, a
timestamp, a nonce and an **Ed25519** signature over the canonical
string, and the node verified it against the compiled-in key.

That model does not work for the fleet this project serves: a gateway
behind a NAT — or on a private network — is not reachable on a
management port, and exposing the admin port to the internet is not an
acceptable default. Hence v2.

### v2 — the outbound channel (issue #262)

What changed:

| | v1 | v2 |
| --- | --- | --- |
| direction | the dashboard calls the node | the node calls the dashboard |
| listener | `api.listen` in `ngx.yml` | none |
| node's signature | — | HMAC-SHA256 under the token |
| dashboard's signature | Ed25519 | Ed25519 |
| canonical prefix | `PANGOLIN-API-V1` | `PANGOLIN-API-V2` |
| the token | stored as a digest | stored in cleartext (the node signs with it) |
| the switch | `api_config.enabled` | none |
| `GET /api/v1/instance` | reported the dashboard's address | reports the dash API |

The **resource shapes, the error envelope, the write semantics and the
validators did not change** — a dashboard that knows the v1 resources
knows the v2 ones. What changed is the transport, and the two
signatures that go with it.

### v3 — the dashboard owns the global configuration (issue #273)

The two global singletons — `system_config` and `badbots_config` —
have **two** writers: the node's own admin UI and the dashboard. Both
wrote the same row, and both **merged**: a field the body did not
mention kept the stored value. So each of the two writers changed half
of the row, neither knew what the final state was, and the dashboard
could not tell a clean node from a drifted one — there was no version
number on the row to compare.

v3 makes the dashboard the **single source of truth** for the two
singletons:

| | v2 | v3 |
| --- | --- | --- |
| canonical prefix | `PANGOLIN-API-V2` | `PANGOLIN-API-V3` |
| `PUT /api/v1/system_config` | merge | **full replace** |
| `PUT /api/v1/badbots_config` | merge | **full replace** |
| the version counters | — | `revision`, `synced_revision` on both singletons |

Everything else is unchanged: the error envelope, the validators and
the exceptions (a site's `enabled`, the site's sub-objects) are the
same as in v2, and the only shape change is the two counters the two
singletons now carry.

#### The write semantics changed

A `PUT` of a global singleton is now a **replace**: the body is the
desired state, and a field the body does not mention is cleared or
falls back to its default.

| resource | field | the body omits it → |
| --- | --- | --- |
| `system_config` | `provider` | **refused** — `422 system_config_invalid`; the enum has no "unset" member |
| | `pgl_headers_enabled` | `true` |
| | `origin_guard_enabled` | `false` |
| | `client_ip_header`, `client_country_header`, `client_region_header` | cleared |
| | `log_access_retention_days` | `7` (issue #406) |
| | `log_bot_retention_days` | `30` (issue #406) |
| | `log_referer_retention_days` | `30` (issue #406) |
| | `log_cleanup_interval_secs` | `3600` (issue #406) |
| `badbots_config` | `enabled` | `true` |
| | `evidence_policy` | `lenient` |
| | `abuseipdb_api_key`, `crowdsec_api_key` | **the stored key is kept** |

The credentials are the exception. A credential is write-only: the
dashboard only ever sees *whether* a key is configured, so it could
never restore a key it has not read. "Omitted" therefore keeps the
stored key, `null` clears it and a non-empty string replaces it —
exactly as in v2.

**A dashboard written against v2 must not be used against a v3 node.**
Under v2 a body that changed one field left the others alone; under v3
the same body clears them. The prefix is what makes the mismatch
visible instead of silent: both sides build the canonical string with
the version line, so a v2 dashboard's signature does not verify against
a v3 node — the channel fails at the signature instead of quietly
overwriting a configuration the dashboard never asked for.

#### The two version counters

Every answer about a global singleton carries two numbers:

| number | who moves it | what it means |
| --- | --- | --- |
| `revision` | the node, **only when the content really changes** | the version of the row the node holds |
| `synced_revision` | the dashboard's writes | the value `revision` had when the dashboard's last write landed |

`revision == synced_revision` means the row still holds what the
dashboard pushed — **for the fields the dashboard manages**. The
credentials are the exception: the dashboard cannot read a key back,
so a key the operator rotated locally survives every sync. The two
numbers differ once something changed the row locally — a **drift**.
`synced_revision = 0` means "never synchronised".

The dashboard's rule is one line: **read the two numbers; if they
differ, push the whole desired configuration again.** The node answers
the push with `synced_revision` aligned to `revision`, so the row is
clean afterwards. No field-level diff is needed — under the replace
semantics "what I push is what you get" for every field the dashboard
manages.

The node does **not** push a drift notification of its own: the
dashboard reads the two numbers in the `GET` answer, and one more
upstream channel would buy nothing.

A **local** write — the operator saving the settings form — moves
`revision` and leaves `synced_revision` alone. The settings page shows
both numbers and says that the dashboard's next sync will overwrite the
local change, so the operator is not surprised by it.

### v4 — the node enrols itself (issue #366)

The dashboard changed its protocol: the node now holds **its own**
identity on the channel and enrols itself with an organisation's
access token. The node's requests are no longer signed, and the
endpoints were renamed.

| | v3 | v4 |
| --- | --- | --- |
| endpoints | `GET {dash_api}join`, `POST {dash_api}report` | `GET {dash_api}connect`, `POST {dash_api}result` |
| canonical prefix | `PANGOLIN-API-V3` | `PANGOLIN-API-V4` |
| the node's credential | a shared token, signed with HMAC-SHA256 | the **node key**, presented as the bearer credential |
| the node's signature | `X-Pangolin-Node-Sig` | — gone |
| enrolment | the operator pasted the dashboard's token into the card | the node presents the organisation's **access token** and the dashboard registers the node key |
| the old shared token | the node's credential | dropped — the dashboard does not know it any more |
| the dashboard's signature | Ed25519 | Ed25519 |
| the dial address | `https`, or `http` on the loopback | `http` or `https`, any host |

What did **not** change: the resource shapes, the error envelope, the
write semantics, the validators, the command frames and the result
frames. A dashboard that knows the v3 resources knows the v4 ones.

**A dashboard written against v3 must not be used against a v4 node.**
The prefix is what makes the mismatch visible instead of silent: the
dashboard signs its answers with the v3 prefix and the node verifies
them against the v4 one, so the handshake fails at the signature
instead of the two sides talking past each other. The endpoints were
renamed as well, so a v3 dashboard does not even find the v4 ones.

The node's **enrolment** is a state the dashboard owns and the node
does not: the node sends its node key and its access token on every
connect request, and the dashboard decides whether the key is known.
The node keeps no state of its own about it — see
[the credentials](#the-credentials).

### The upgrades

#### A breaking shape change that did not move the version (issue #364)

`GET /api/v1/instance` reports the node's id under **`node_id`** now;
the `instance_id` field is **gone**. The value is the machine's
hostname instead of a random id generated on the first boot, so a
renamed host reports its new name.

This is a **breaking change** to the resource shape: a dashboard that
reads `instance_id` has to read `node_id` instead. There is no
transition alias — the old field is not published any more, and the
dashboard has to be released alongside the node.

The **protocol version does not move**: the canonical string covers
the *request*, and this change touches the *answer*. The signatures
still verify, so a node and a dashboard that have not been upgraded
together still talk to each other — the dashboard simply reads a
field that is no longer there.

The `V19` migration drops the `api_config.instance_id` column. The
row's `token`, `dash_api` and `updated_at` are untouched. There is no
downgrade path: the column is gone, and the previous release selects
it — a rollback has to restore the database from a backup.

#### Additive changes that did not move the version

The certificate extension (issue #371) is additive: five endpoints
(`/api/v1/certs…`), one capability (`"certs"`) and one field
(`InstanceView.is_cluster`) on the node's side; four endpoints on the
dashboard's side. The canonical string, the signature and the
handshake did not move — the new endpoints are ordinary requests on
the ordinary channel.

**`TunView` gained four keys (issue #285).** `last_error`,
`last_error_kind`, `last_error_at` and `last_error_transport` are
always present and `null` when the gateway has never refused the tun.
No existing key changed type or meaning and nothing in the signing
protocol changed, so the version stays at **v3**: a dashboard that
ignores the four keys keeps working, and one that reads them needs no
new signature. The `V18` migration adds the columns behind them.

#### To v4 (issue #366)

The `V20` migration **drops** `api_config.token` and adds
`api_config.node_key` and `api_config.access_token`.

The old shared token is **not** carried over. The dashboard does not
know it any more — it was the secret of the v3 channel — and a node
that presented it would be refused with `invalid_token`. That would
be worse than useless: the node key cannot be cleared through the
settings page, so the node would be stuck with a credential nobody
accepts.

An upgraded node therefore needs the **access token** pasted into the
"Dashboard" card once — the same single value a new node needs. The
node then makes its own key and enrols itself with it.

Nothing else has to be done on the node.

**There is no downgrade path**: the previous release selects `token`,
which no longer exists. A rollback has to restore the database from a
backup.

#### To v3 (issue #273)

The `V17` migration adds `revision` and `synced_revision` to the two
global singletons. The seeded rows read `revision = 1` and
`synced_revision = 0`, so the two differ: an upgraded node tells the
dashboard that it has to push its desired state once — which it needs
anyway, because the write semantics changed with it.

Nothing else has to be done on the node. On the dashboard side the
canonical prefix becomes `PANGOLIN-API-V3` and the two `PUT`s become
replaces.

#### To v2 (issue #262)

The `V16` migration rewrites the `api_config` table. The old
`token_hash` was a one-way hash of the token, so the token **cannot**
be recovered from it: after the upgrade the node has no token and does
not dial the dashboard until the dashboard hands the operator a fresh
one and the operator pastes it into the "Dashboard" card.

The `api.listen` configuration key is **gone** — a configuration that
still carries an `api:` section is ignored, and the gateway binds no
port for the dashboard.

The error code `api_disabled` is gone with the switch.

## The onboarding guide

This section is for the dashboard side: how to bring a node onto the
channel, how to check what it sends, how to sign what you send back
and what to do when something is refused. The sections above are the
specification; the guide only says how to *use* it. When the two
disagree, the specification wins.

### Onboarding a node

Two sides meet here: the **node** (the gateway) and the **dashboard**
(the central product). The node dials **out**, so there is nothing to
open on the node — no management port, and no `api.listen` key: that
key is gone since the outbound channel (issue #262).

**On the node**, the operator opens the node's `/settings` page and
fills in the "Dashboard" tab:

| field | editable | what it is |
| --- | --- | --- |
| the dashboard's API base address | yes | where the node dials. `http` or `https`, any host. An empty value means the built-in default is in force. |
| the **access token** | yes | the organisation's enrolment token. Shown in cleartext: an empty field **clears** the stored token, a form that does not carry the field keeps it. |
| the **node key** | yes | the node's own identity on the channel. Shown in cleartext: an empty field **keeps** the stored key, a form that does not carry the field keeps it. Fill in a different one to change the node's identity. |
| the node id | no | the id the node is known by in the dashboard: the machine's hostname, read at runtime. |

The card also shows whether the channel is up (the last handshake, the
last error). The state behind it is the `api_config` table — a
singleton row — so everything is changed from that one tab and nothing
has to be restarted.

One exception: the row itself is seeded on the **first boot** of the
gateway. A node whose database predates the channel has no row yet,
and its card says so instead of accepting the credentials; the operator
has to restart the gateway once, and the row appears.

**On the dashboard**, three things have to exist before a node can
connect:

| thing | who makes it |
| --- | --- |
| the **access token** | the dashboard generates it for the organisation — at least 128 bits of random data — and hands it to the operator, who pastes it into the card. It must be visible ASCII without spaces: it travels in a header. |
| the **node key** | the **node** makes it: 32 bytes of cryptographic randomness, base64url without padding. The dashboard only records it. The operator does not type one — the node key is the node's identity, and the operator may only rotate it (issue #368). |
| the **Ed25519 seed** | the dashboard's own private key — 32 bytes. The node never has it: the node trusts the **public** key compiled into the binary (`crates/api/src/dashboard.pub`). |

The last one is the trap worth knowing before the first handshake: the
node's trust anchor is **compiled in**. A dashboard whose key does not
match the shipped `crates/api/src/dashboard.pub` cannot talk to the
node at all — every handshake fails. Changing that key means a new
release of the node.

**What the operator has to fill in is one value**: the access token.
Everything else the node does by itself — it makes its node key the
first time the channel needs it, and it presents both on every connect
request. A node that is already known to the dashboard (it carries a
node key the dashboard has seen) is let through without the access
token being looked at.

The operator may **rotate** the node key — that is the one thing they
may do with it. A rotation needs an access token: the dashboard
enrols the new key with it, and a node without one could not be
enrolled again.

The access token's entropy is the dashboard's responsibility. The node
stores it as it is — it has to present it — and it travels in a request
header, inside the TLS session. A database dump of a node therefore
carries a live credential.

### Signing a request

**Only the dashboard signs.** The node's requests carry no signature:
the node key travels in clear in the `Authorization` header, so a
signature under the same key would say nothing the bearer does not.

The dashboard signs its answers over the canonical string of the
request it is answering:

```text
canonical(method, path, ts, nonce, bearer, body) =
    "PANGOLIN-API-V4\n"
  + upper(method) + "\n"
  + path + "\n"
  + ts + "\n"
  + nonce + "\n"
  + lower_hex(sha256(bearer)) + "\n"
  + lower_hex(sha256(body)) + "\n"
```

Every line ends with `\n` — **the last one included**. `path` is the
request target as it goes on the wire: query string included, not
percent-decoded. `bearer` is the node key the request presented.

The **dashboard** signs its answers with its own key:

```text
signature = base64url_no_pad(ed25519_sign(key = key_from_seed(seed), message = canonical))
```

#### Three notes for a Go implementation

1. **`base64.RawURLEncoding`** — not `base64.URLEncoding` and not
   `base64.StdEncoding`. The protocol uses base64url **without
   padding**: `URLEncoding` appends `=`, and `StdEncoding` produces
   `+` and `/`. Neither is accepted — the signature does not verify.

2. **`ed25519.NewKeyFromSeed(seed)`** — the dashboard's key comes from
   a **32-byte seed**, not from a private-key file. The seed is the
   32 bytes `ed25519.NewKeyFromSeed` takes; `ed25519.PrivateKey` is
   the 64-byte `seed || public` form, and handing that to
   `NewKeyFromSeed` panics. The argument order of `ed25519.Sign` is
   the other way round from most libraries:
   `ed25519.Sign(privateKey, message)`.

3. **Sign the bytes that go on the wire.** The request target is
   signed as it is sent. In Go, `url.URL.String()` is the *absolute*
   URL — it adds the scheme and the host and re-escapes the path — so
   it is **not** the request target; the target that goes into the
   request line is `url.URL.RequestURI()`. Build the target **once**,
   sign that exact string and send the same string: never sign one
   form and send another.

### The reference client

`crates/api/src/client.rs` is the reference implementation of the
node's side — the dashboard side mirrors it, and the end-to-end suite
drives it, so the two cannot drift apart silently.

| symbol | what it is |
| --- | --- |
| `NodeClient::new(node_key)` | the node's client. It refuses a node key an `Authorization` header could not carry, so a bad key fails at construction instead of on the first request. |
| `NodeClient::node_key()` | the key the client authenticates with. |
| `NodeClient::nonce()` | a fresh nonce: 16 random bytes as 32 lower-case hex characters. |
| `NodeClient::get(path)` | a `GET` — a `NodeRequest`. |
| `NodeClient::post(path, body)` | a `POST` — a `NodeRequest`. |
| `NodeClient::request(method, path, body, ts, nonce)` | a request with **any** method and a pinned timestamp and nonce. |

The request carries exactly three headers: `Authorization`, the
timestamp and the nonce. The two enrolment headers — the access token
and the hostname — are added by the caller, because they belong to the
**connect** request alone.

The client does not open a socket: it hands the caller a
`NodeRequest` — the method, the target, the headers and the body —
and the transport is the caller's business. That is why the crate
carries no HTTP client dependency.

**The dashboard's side is no longer in this repository.** The checks
the dashboard runs — the headers, the timestamp window, the identity
and the replay check — belong to the dashboard product, and a second
copy of them here would be a second source of truth that drifts from
the real one. The end-to-end suite's mock dashboard
(`tests/src/mock_dashboard.rs`) is the executable copy the node is
tested against.

The Ed25519 half lives in `crates/api/src/protocol/signature.rs`:
`sign_with_seed(&[u8; 32], message)` and `public_key_from_seed(&[u8; 32])`.
The public key the node trusts is the compiled-in
`crates/api/src/dashboard.pub`.

There is **no** sample key pair in the repository — the dashboard's
key pair is not in the repository at all, and the end-to-end suite
verifies the dashboard's signature with a **mock** verifier (issue
#262): a build with the `test-dashboard-key` feature accepts one
sentinel signature and refuses every other one. So there is nothing to
copy for a local run; the seed is the dashboard's to keep.

### A walkthrough

The whole loop, from the dashboard's side.

**1 — the node dials out.** It opens the subscription:

```http
GET /api/v1/connect HTTP/1.1
Host: dash.example.com
Authorization: Bearer <node key>
X-Pangolin-Node-Ts: 1700000000
X-Pangolin-Node-Nonce: 0123456789abcdef0123456789abcdef
X-Pangolin-Access-Token: <the organisation's access token>
X-Pangolin-Node-Hostname: gateway-01
Accept: text/event-stream
```

**2 — the dashboard verifies it,** cheapest check first:

| # | check | failure |
| --- | --- | --- |
| 1 | the three headers are present and well-formed | `400 malformed_request` |
| 2 | `\|now - ts\| ≤ 300` | `401 timestamp_out_of_window` |
| 3 | the node key is known — or the access token enrols it | `401 invalid_token` / `401 invalid_access_token` |
| 4 | the nonce was not used inside the window | `401 replayed_nonce` |

**3 — the dashboard answers with the handshake,** three headers that
prove it holds the private key:

```http
HTTP/1.1 200 OK
Content-Type: text/event-stream
X-Pangolin-Dashboard-Ts: 1700000001
X-Pangolin-Dashboard-Nonce: 0123456789abcdef0123456789abcdef
X-Pangolin-Dashboard-Sig: <base64url(ed25519 signature)>
```

The signature covers the canonical string of the **connect** request,
with the dashboard's own timestamp and the node's nonce echoed back:

```text
PANGOLIN-API-V4\n
GET\n
/api/v1/connect\n
{dashboard's ts}\n
{node's nonce}\n
{sha256_hex(node key)}\n
{sha256_hex("")}\n
```

The node refuses the subscription unless the echoed nonce is the nonce
it just sent, the timestamp is inside ±300 s and the signature
verifies against the compiled-in key.

**4 — the dashboard sends a command** down the subscription, one
`data:` frame per command:

```text
data: {"id":"c-42","method":"GET","path":"/api/v1/sites","body":null}
```

The node runs it through the very same router the REST API used — the
resource shapes, the error envelope, the write semantics and the
validators are unchanged — and answers a command that is not inside
`/api/v1/` with the namespace's `404`.

**5 — the node reports the result:**

```json
{ "id": "c-42", "status": 200, "headers": { "content-type": "application/json" }, "body": "eyJ…" }
```

The dashboard correlates the result with the command by `id`. A command
the dashboard retried — because its answer did not arrive — is
executed **again**: the second answer is the resource's own conflict
(`409 site_exists`), and the first write is not undone. Treat the
conflict as "the write happened".

### Troubleshooting

Every code of [the error envelope](#the-error-envelope), with what it
looks like, what causes it and what to do about it.

| code | symptom | cause | what to do |
| --- | --- | --- | --- |
| `malformed_request` | the request is refused before it is authenticated | a header is missing or malformed — the timestamp is not a number, the nonce is not 32 hex characters, the `Authorization` header is not a bearer token — or the body is not valid JSON | check the three headers against the table in "The connect request"; the body has to be JSON the dashboard can parse |
| `unauthorized` | the request is refused and no other code explains why | the catch-all for an authentication failure | check the node key; one of the codes below says more |
| `timestamp_out_of_window` | every request is refused, a fresh one too | the node's clock is more than 300 s away from the dashboard's | sync the node's clock (NTP); the window is ±300 s |
| `invalid_token` | the request is refused although the timestamp is fine | the node key is not known to the dashboard, and no access token came with the request | the node was never enrolled, or its record was deleted: hand the operator the organisation's access token and paste it into the "Dashboard" card, or paste a node key the dashboard knows |
| `invalid_access_token` | the request is refused although the timestamp is fine | the access token is not the organisation's — it was rotated, revoked, or never valid | hand the operator a fresh access token and paste it into the "Dashboard" card |
| `replayed_nonce` | a retry is refused while a fresh request passes | the nonce was already used inside the window | a fresh nonce per request — 16 random bytes as 32 hex characters — and never reuse one |
| `not_found` | the command is answered with a `404` | no such endpoint; a target outside `/api/v1/` is refused here too | check the namespace — the admin UI's own routes are not reachable through the channel |
| `<resource>_not_found` | the command is answered with a `404` and a specific code | the resource does not exist — e.g. `site_not_found` | read the node's state first; a `PUT` of a per-site sub-resource for a site that does not exist is this error too |
| `<resource>_exists` | a `POST` is answered with a `409` | the resource already exists — e.g. `site_exists` | a retried command lands here: treat the conflict as "the write happened" |
| `<field>_invalid` | the write is refused and the error names a field | a field failed validation — e.g. `backend_invalid` | the envelope's `field` key names it; the API validates through the admin UI's own parsers, so the message is the form's own message |
| `internal_error` | the write is refused with a `500` | something the API did not expect | the node's log has the details; the write did **not** happen — retry later |

### Integration notes

Nine things that are easy to get wrong when a dashboard drives a
node for the first time.

1. **`DELETE` is idempotent.** `DELETE /api/v1/sites/{name}` on a site
   that does not exist is a success, not a `404`. The dashboard can
   delete without reading first.

2. **`PUT` is a full replace.** The body replaces the resource as a
   whole: a field the body omits is cleared or falls back to its
   default. Send the whole resource, or read it first and merge on the
   dashboard side. The two exceptions — the `enabled` flag and the
   site's sub-objects — keep the stored value; see
   [The write semantics](#the-write-semantics).

3. **The result is capped at 1 MiB.** The result the node sends back
   may not be bigger than that. A command whose *answer* does not fit
   — the raw log of a busy day, say — comes back as an **error**:
   `413 result_too_large`. The dashboard learns that the command
   failed instead of waiting for an answer that never comes, so a
   resource that does not fit has to be fetched in pieces.

4. **Every write reloads the indexes.** Each write calls
   `reload_indexes()`, so the next proxied request sees the change. A
   dashboard that writes in a loop pays the reload on every write.

5. **The log endpoints serve raw content.** The analysis belongs to
   the dashboard: `/api/v1/logs/bot/raw` is the
   `bot-YYYY-MM-DD.jsonl` byte for byte, and `/api/v1/logs/access` is
   the in-memory ring buffer. The node neither aggregates nor counts
   nor classifies.

6. **Credentials are never echoed.** A read answers `has_api_token`,
   `has_token`, `has_abuseipdb_api_key` — booleans, not the secret.
   The tunnel token comes back **exactly once**: in the answer of the
   `POST` that created the tunnel and of the `PUT` that rotated it.
   Keep it — the dashboard cannot read it back.

7. **Clock skew is the only symptom.** A node whose clock drifted out
   of the ±300 s window is refused with `timestamp_out_of_window` and
   nothing else: no retry hint, no different code. Sync the clock
   before looking anywhere else.

8. **A nonce is used once.** 32 hex characters — 16 random bytes —
   and a fresh one per request. The dashboard remembers the nonces it
   has answered for **twice** the window (600 s), so a reused nonce is
   refused for longer than the window it was sent in.

9. **The node key is the identity; the access token is the door.**
   A node the dashboard already knows is let through on its node key
   alone — the access token is not even looked at. A node it does not
   know is enrolled by the access token, and the key it presented
   becomes its identity from then on. Deleting a node's record in the
   dashboard is what makes it a new node again: the next connect
   enrols it afresh, under a new key, and the old record stays in the
   dashboard's list until an operator removes it.

### Versioning

`/api/v1/` is a **published contract**. The dashboard is a separate
product; it may run a different version than the node, and the two
have to keep talking. So:

- changing the **signing protocol**, the **error codes** or the
  **resource shapes** is a **breaking change**: it needs a version
  bump and a migration note, and the node and the dashboard have to be
  shipped together;
- changing a **message**, the **order of the fields** or a field that
  is not part of a resource's shape is not;
- the **canonical prefix** names the protocol version, so an old
  client cannot produce a new string by accident;
- the **dashboard's public key** is compiled into the binary
  (`crates/api/src/dashboard.pub`): changing it means a new release of
  the node.

[The versions](#the-versions) says which versions have shipped and
what changed between them; the rules above decide whether the next
change needs one.
