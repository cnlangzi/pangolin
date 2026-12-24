# The dashboard channel — the node's outbound subscription

> **Status**: shipped. Defines how the node keeps its outbound
> channel to the dashboard up, and what the operator sees while it
> tries.
>
> The **protocol** — the endpoints, the headers, the signature, the
> error codes — is in [`../apis/dash.md`](../apis/dash.md). This
> document is about the *lifecycle*: how the channel comes up, what
> it does when the dashboard misbehaves, and how the operator learns
> about it.

The node dials **out**. It opens an SSE subscription, executes the
commands that arrive on it and reports every result back over a plain
HTTP POST. A gateway behind a NAT — or on a private network — is
reachable, because it is the one that opens the connection, and the
node exposes **no** management port of its own.

The channel is a background service: it never sits on the request
path, and **none** of its failures may take the gateway down
(invariant 6).

## The vocabulary

| Word | Meaning |
|---|---|
| **channel** | The node's outbound subscription, driven by `DashboardClient` in `crates/ngx/src/dashboard_client.rs`. |
| **effective settings** | The settings the channel dials with: `(node_key, access_token, dash_api, is_cluster)`. `dash_api` is empty → the built-in default (`pangolin_core::db::DEFAULT_DASH_API`). A **standalone** node (`is_cluster = 0`) does not dial at all — see [`cert-central.md`](cert-central.md). |
| **node key** | The node's own identity on the channel: the bearer credential of every request. 32 random bytes → base64url without padding (43 characters). |
| **access token** | The organisation's enrolment token, issued by the dashboard. It rides on the connect request only. |
| **handshake** | The dashboard's answer to the connect request: the signature over the canonical string, the echo of the node's nonce, and a timestamp. All three must pass. |
| **state** | Where the channel is: `Connecting`, `Online` or `Offline`. |

## The node key belongs to the gateway

The node key is the node's **identity** on the channel. The gateway
generates it, keeps it and shows it to the operator — **masked**, with
a button that reveals it (issue #371); the operator may **rotate** it,
and may replace it in the settings page.

There are exactly two ways the column changes:

| | when | how |
|---|---|---|
| **filled** | the column is empty | the gateway generates a key and writes it — **conditionally**, so a key that is already there is never overwritten |
| **replaced** | the operator types one (issue #371) | the settings page writes it; an empty field **clears** it and the channel generates the next one when it dials |
| **rotated** | the operator asks for it | a new key is generated and written over the old one |

The write that fills the column is conditional (`store_node_key_if_absent`)
because two writers may reach it at once — the admin UI and the
channel's own fallback — and neither may decide the node's identity
over the other.

The operator may **replace** the key in the settings page, but the
replacement has to be one the dashboard accepts: a key of their own is
an identity the dashboard has never seen, and a node that loses its key
without an access token cannot enrol itself again. A rotation has the
same constraint — **it needs a usable access token**, or the dashboard
would refuse the new key and the node would be locked out of its own
channel with no way back. "Usable" means the
token can travel in a request header: the channel refuses to dial
with one that cannot, and a row edited by hand may hold one. The
settings page refuses the rotation in that case and says why.

The channel keeps a fallback: a row with an access token but no key
gets one generated on the read path. It is not the only way a key
appears — it is the way a node that was configured by hand (a row
edited outside the admin UI) still ends up with an identity.

## The settings page is the operator's view of the channel

The panel lives at `/settings?tab=dashboard`; its layout is described
in [docs/admin/ui-ux.md](../admin/ui-ux.md). It carries:

- the **node id** — the machine's hostname, read at runtime. It is
  **not** a field: it never was, and an input that cannot be edited
  still looks like one that can. It is shown as text with a
  "read-only" badge.
- the **node key** — the gateway's own, in cleartext, as text. There
  is no field for it: a "rotate" button takes the field's place.
- the **access token** and the **dash API address** — the two
  credentials the operator owns.
- the **state** of the channel — see below.

The state block is polled by htmx (`GET /api/settings/dashboard/status`,
every three seconds, `Cache-Control: no-store`). The operator must
not have to reload the page to see the channel come up — and the
block must not be cached, because it is a snapshot of a moment.

Three things the polled block has to get right:

| rule | why |
|---|---|
| it is rendered **only on the dashboard tab** | the three panels share one page, and a live element on a hidden panel would poll for nothing |
| the **reconnect button is not inside it** | the block is destroyed and recreated every three seconds, and a button that vanishes under the pointer swallows the click |
| the fragment **marks its own answer** (`X-Pangolin-Fragment`) | an expired session makes the admin redirect to `/login`; the XHR follows it, and htmx would swap the login page into the status card — taking the element that carries the poll with it. The page's `htmx:beforeSwap` guard skips the swap when the marker is missing. |

A render that fails answers **5xx**, not an empty 200: htmx swaps a
200 body unconditionally, so an empty one would take the status block
— and the poll that re-arms it — out of the page.

The state has **three** values, not two:

| state | meaning |
|---|---|
| `Connecting` | the node is dialing, or the handshake is being verified |
| `Online` | the node holds a **verified** subscription |
| `Offline` | the node holds none |

A bool could not tell "dialing" from "down", and the operator who
just saved the settings needs to see that the channel picked them up.

## The reconnect contract

A save on the settings page must take effect **at once** — not after
the backoff, and not after a restart. Three mechanisms carry that:

1. **The in-process signal.** The admin UI writes the row and then
   calls `App::notify_dashboard_changed()`, which raises a
   `tokio::sync::Notify` the channel waits on. The channel re-reads
   the settings and compares them with the ones it is running on.
   The channel waits on the signal in every state — while it is
   dialling, while it is online and while it is idle (a gateway that
   was never configured), so the operator's **first** save reaches the
   channel at once too.
2. **The poll.** The channel re-reads the settings every
   [`OFFLINE_POLL_INTERVAL`](#the-timeouts) while it is offline, and
   every [`CONFIG_POLL_INTERVAL`](#the-timeouts) while it is online.
   This is the fallback for the case where the admin UI and the
   channel are **not** in the same process — during a handover the
   new generation has to learn that the operator changed something
   without the old one telling it.
3. **The comparison.** The signal carries no payload: the settings
   decide, not the signal. A signal that arrives when nothing changed
   does nothing, and the backoff stays a backoff — a wake must not
   turn it into a hot loop.

The operator's **"reconnect now"** button asks for a reconnect
*without* changing anything. That is a request the settings cannot
carry, so it travels as a flag (`App::request_dashboard_reconnect()`)
next to the signal.

A change of the effective settings **resets the backoff**: a changed
setting is a new intent, not another failure. The first attempt
under the new settings starts from one second again.

## The backoff

A connection that fails is retried with an exponential backoff: one
second, doubling, up to a minute. Every delay carries a jitter — a
fleet that lost the dashboard at the same moment must not come back at
the same moment.

The backoff applies to **"the settings did not change and the channel
cannot connect"** — nothing else. A changed setting resets it, and a
successful handshake resets it.

The wait is not a blind sleep: it ends early when the settings
change, and it is interrupted by the signal. The remaining backoff is
still honoured when a signal arrives and nothing changed — the wait
goes on, so a stale signal cannot turn the backoff into a hot loop.

## The timeouts

| stage | bound | why |
|---|---|---|
| the TCP connect | 10 s | `build_stream_client()`'s `connect_timeout` — the address is not there. |
| the response **headers** of the connect request | 15 s | a dashboard that accepts the connection and then says nothing must not park the channel for ever. |
| the body of a refused request | 5 s | the error envelope is small: it is either there or never coming. |
| the poll while **online** | 15 s | the operator may have rotated the access token, replaced the node key or moved the dash API. |
| the poll while **offline** | 5 s | the bound the operator can rely on when the admin UI is in another process. |
| the idle poll (nothing to dial with) | 5 s | the node has no credential: it does not dial at all, and it looks again now and then. |

The header bound is on the **headers**, not on the whole exchange: the
answer to a connect request is an event stream that stays open for as
long as the subscription lives, so a total timeout would cut it off.
The refusal bound is separate for the same reason: the refusal is
answered with a small envelope, and the read of it is bounded on its
own.

## The state machine

| from | event | to |
|---|---|---|
| — | the settings are read and there is a credential | `Connecting` |
| — | there is **no** credential at all | `Offline` — the node does not dial |
| `Connecting` | the handshake passes | `Online` |
| `Connecting` | the connect fails | `Offline`, with the error |
| `Online` | the stream ends | `Offline` |
| `Online` | the settings change | `Connecting`, with the new settings |
| `Offline` | the backoff is over | `Connecting` |
| `Offline` | the settings change | `Connecting` — at once, without waiting out the backoff |

`Offline` carries the **last error**, so a dashboard that is half
dead shows a red line on the panel instead of a silent "offline". A
`Connecting` channel keeps that error too: the operator sees why it
is trying again.

## What the operator sees when the dashboard misbehaves

| the dashboard | the node | the panel |
|---|---|---|
| is not there | the connect fails; the backoff grows | `Offline` + the error |
| refuses the connect (`401`) | the error code is read out of the envelope; the message names the credential to fix | `Offline` + the error |
| accepts the connection and says nothing | the header bound ends the attempt after 15 s; the backoff retries | `Offline` + "the dashboard accepted the connection but did not answer" |
| answers with a bad handshake | the handshake check refuses the answer | `Offline` + the error |
| closes the subscription | the node reconnects after a backoff | `Connecting`, then `Online` |

None of these may affect the forwarding: the channel is a background
service, and the gateway keeps serving while it fails.

## Where the pieces live

| piece | where |
|---|---|
| the channel | `crates/ngx/src/dashboard_client.rs` |
| the node key's generation | `crates/pangolin-core/src/credential.rs` |
| the state | `crates/pangolin-core/src/dashboard.rs` |
| the signal and the reconnect request | `crates/pangolin-core/src/app.rs` |
| the panel | `crates/admin/src/routes/settings.rs` |
| the protocol | [`../apis/dash.md`](../apis/dash.md) |
