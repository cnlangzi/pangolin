# The central certificate store (issue #371)

A gateway today issues its certificates **alone**: every node runs its
own ACME client, signs with its own DNS credentials, renews on its own
schedule, and the material never leaves the machine.

That is fine for one node. It is not fine for a **fleet**: when N
nodes serve the same name, they all notice the same renewal window and
all sign a certificate for the same set of names. Let's Encrypt allows
five duplicate certificates per week — the sixth is refused. The
sixth node's certificate simply does not happen, and the operator is
left with a fleet that half of it cannot serve.

This document describes the **cluster mode**: the node keeps its own
ACME engine and its own DNS credentials, but the **decision** to issue
is made once, by the dashboard, and the result is **shared** with
every node that serves the name.

The protocol the dashboard implements is in
[`../apis/dash.md`](../apis/dash.md) — this document is about the
node's side of it.

## The two modes

The node has a **runtime mode**, stored in the `api_config` table as
`is_cluster`:

| mode | `is_cluster` | what the node does |
| --- | --- | --- |
| **standalone** | `0` | issues its certificates itself, never dials the dashboard |
| **cluster** | `1` | dials the dashboard, asks for a permit before every issuance, publishes the result and installs what the dashboard hands down |

A standalone node does **not** dial the dashboard — not even when its
row carries credentials. The mode is the node's product shape: a
standalone node has no fleet, and "connected to the dashboard" is
what makes a node a cluster node.

The mode is **not** a configuration key. It lives in the database and
is changed on the `/settings` page, in its "Dashboard" panel.

### What the upgrade does

The V21 migration derives the mode from the facts the row already
carried: a row with a node key or an access token was dialling the
dashboard before the migration, so it becomes a **cluster** node; a row
without any credential never dialled, so it stays **standalone**. The
upgrade therefore changes no node's behaviour — the flag only records
what was already true.

## The rules

1. **One identifier, one issuer.** A certificate's identity is its
   primary domain. The dashboard grants at most one permit per
   identifier, and the permit's TTL releases it — so an issuer that
   dies mid-flight does not lock the identifier for ever.
2. **The trigger is the node, the permit is the dashboard's.** The
   node's own renewal loop decides *that* a certificate is needed — it
   knows its renewal window, and the dashboard must not guess it. The
   dashboard decides *whether* the issuance happens.
3. **A permit that is refused is not an error.** It is a decision:
   another node holds the identifier, the central store already
   covers the name, or this node may not sign it. The node logs it,
   shows it in the activity feed and waits for its next tick.
4. **A dashboard that is unreachable costs a round, not a
   certificate.** The node reports the failure, skips the round and
   tries again at the next tick. The certificate it already holds
   keeps serving until `expires_at`.
5. **The certificate is always served from the local disk.** The
   dashboard is a synchronisation layer, not a data plane: a node that
   cannot reach the dashboard keeps serving the certificate it has.
6. **The central certificate does not widen the node's coverage.** A
   certificate the dashboard installs is offered only for the names in
   this node's `domains` table — the same rule every other
   certificate follows.
7. **The new certificate replaces the old one.** One fleet, one
   certificate: the installation overwrites what the node holds.

## The flows

### ① The issuance (cluster mode)

```
the node's renewal loop        the dashboard
        │                             │
        │  the loop scans the        │
        │  `auto_issue` domains and   │
        │  finds one that needs a     │
        │  certificate                │
        │                             │
        │  POST {dash_api}certs/permits
        │  {"domain": "*.example.com"}│
        │ ───────────────────────────>│
        │                             │  one permit per identifier
        │  {"granted": true, ...}     │
        │ <───────────────────────────│
        │                             │
        │  the local ACME engine runs │
        │  (the DNS credentials never │
        │   leave the node)            │
        │                             │
        │  POST {dash_api}certs       │
        │  {"domain": ..., "blob": …} │
        │ ───────────────────────────>│  the central store
        │                             │
        │  POST {dash_api}certs/challenges
        │  {"token": …, "key_authorization": …}
        │ ───────────────────────────>│
```

The **identifier** of the permit is the certificate's primary domain —
the certificate that *covers* the name, not the name itself. Two nodes
that serve the same name therefore ask for the same identifier, and the
dashboard hands out one permit. A node that does not hold the
certificate's own `domains` row cannot sign it: the dashboard refuses
its request with `not_issuer`, and the node that does hold the row
renews the certificate.

### ② The distribution

The dashboard pushes the certificate down the **existing** subscription
as a command frame:

```
PUT /api/v1/certs/{domain}
{"blob": "<the private key PEM followed by the chain>"}
```

The node validates the material, writes it, and answers with the
certificate's view. The installation is **idempotent**, so the
dashboard's "poll → compare the digest → reinstall" loop fills in
what a node missed while it was offline.

### ③ The challenges

An http-01 challenge has to be answered by whichever node the ACME
validator reaches. The issuer writes the challenge file **and**
publishes the challenge to the dashboard; a peer that has no copy of
the file pulls the answer from there.

The answer is looked up **locally first**: a node that has the file
answers without a round trip, and there is no race.

### ④ The renewal and the failover

The permit's TTL releases the identifier when it expires — and the
issuance's result releases it too. An issuer that dies mid-flight
therefore does not lock the identifier: the next node that asks for a
permit gets it, signs, publishes and the distribution follows.

## The node's side

### The provider

The mode is a **trait seam** (`pangolin_core::cert_provider::CertProvider`),
not a branch scattered over the code:

| method | what it does |
| --- | --- |
| `ensure_cert(domain)` | make the name have a usable certificate |
| `challenge_response(token)` | answer an http-01 challenge |
| `install_cert(request)` | install a certificate the dashboard handed down |
| `remove_cert(domain)` | withdraw a certificate |

Two implementations live in `ngx`: the **local** one issues on its
own, the **dashboard** one asks for a permit first. A third one — the
**node** provider — dispatches on the mode, because the mode can be
changed on the settings page while the process runs.

### The installation

The material is validated **before** anything is written:

1. the blob parses — a private key and at least one certificate;
2. the private key belongs to the leaf certificate;
3. the leaf's SANs cover the name the certificate is filed under;
4. the certificate has not expired.

A material that fails the check changes nothing: no blob, no row, no
cache invalidation. A material that passes is written **atomically**
(the blob is written under a temporary name and renamed over the
target), the row is upserted with `source = 'central'`, the
parsed-certificate cache is invalidated and the link cache is
relinked — in that order, so a handshake never sees a half-installed
certificate.

### The state

| state | where | what it is |
| --- | --- | --- |
| the runtime mode | `api_config.is_cluster` | `INTEGER NOT NULL DEFAULT 0` |
| the certificates | the `certs` table and `acme.cert_dir` | unchanged from the standalone mode |
| `certs.source` | the row | `acme` (the node signed it), `manual` (the operator's own file) or `central` (the dashboard handed it down) |
| the in-flight issuance | the node's memory | one per identifier |

`source` describes **where the blob came from** — it is for the admin
UI. It does **not** decide the renewal: the renewal is the
`domains.auto_issue` flag and the node's loop.

## The settings page

The "Dashboard" panel carries two things: the **runtime mode** and the
two credentials that go with it. Its layout is described in
[docs/admin/ui-ux.md](../admin/ui-ux.md).

* the **runtime mode**. A standalone node issues its own certificates
  and never dials; a cluster node dials and shares its certificates
  with the fleet. A cluster mode needs an access token: it is the
  enrolment credential, and a node without one cannot register itself.
  A save that switches the node into the cluster mode without a token
  is refused, and the mode does not move.
* the **node key** and the **access token** — two credentials, masked.
  The mask is a **display** concern: the field carries the true value
  and submits the true value, and a button reveals it.

Both credential fields mean the same thing:

| field | has a value | left empty | absent from the form |
| --- | --- | --- | --- |
| `dashboard_node_key` | replaces the stored key | **clears** it | keeps it |
| `dashboard_access_token` | replaces the stored token | **clears** it | keeps it |

A cleared node key is not filled in again behind the operator's back:
the channel generates the next one when it dials, and it enrols itself
with the access token under the same hostname — so the dashboard sees
a new node identity.

To leave the cluster for good: switch the mode to standalone first
(the node stops dialling), then clear the credentials.

## The costs

* **The private key lives in three places**: the issuer node, the
  dashboard's central store and every peer that received the
  certificate. That is the price of sharing a certificate, and it is
  the price the operator chose by switching the node to the cluster
  mode. Nothing else is shared: there is no node-to-node trust and no
  shared marker beyond the organisation's access token.
* **A dashboard outage costs a renewal round.** The loop runs every
  six hours by default and the renewal window is fourteen days, so a
  dashboard that is down for a day costs the node about four attempts
  and nothing else.
* **The dashboard has to implement the certificate extension.** It is
  part of the protocol, not an optional feature: the node does not
  negotiate capabilities, and the handshake does not carry a new
  header. A cluster node needs a dashboard that implements it.

## What is not here

* **The dashboard's side** — the central store, the scheduling, the
  encryption at rest and the retention are implemented in the
  dashboard's own repository. This repository specifies the protocol.
* **Revocation.** Let's Encrypt does not revoke; the fleet renews
  early instead.
* **The dashboard running ACME.** The DNS credentials never leave the
  node.
* **A configuration key.** The mode is not in `ngx.yml` — it is on the
  settings page.
