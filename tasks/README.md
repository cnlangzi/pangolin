# Pangolin Rust rewrite — task breakdown

## Branch
`fix/rust`

## Current status
- Phase 1: ngx (Gateway) — 🔄 in progress
- Phase 2: tun (tunnel client) — ❌ TODO
- Phase 3: admin backend SSR + htmx — ❌ TODO
- Phase 4: testing (Pebble ACME) — ❌ TODO

## Task files

| File | Subject |
|------|---------|
| `phase-1-ngx.md` | the ngx core (proxy/admin/serve/tunnel/main/ACME) |
| `phase-2-tun.md` | the tun client |
| `phase-3-admin.md` | the admin backend SSR + htmx |
| `phase-4-testing.md` | the Pebble ACME integration tests |

## Phase 1 tasks (the current phase)

### The ngx main assembly
- [ ] config loading (TOML → Config)
- [ ] SQLite init + migrate
- [ ] index building (sites/domains/tokens → Indexes)
- [ ] registering the three services (HTTP proxy / HTTP server / Tunnel WS)
- [ ] the TLS listener

### The tunnel WS endpoint
- [ ] a standalone TcpListener (not pingora's ServerSession)
- [ ] the WS handshake + subprotocol upgrade
- [ ] registering the frame handlers (tun authentication)
- [ ] the request/response frame routing
- [ ] managing several tunnels at once

### The ACME certificate manager
- [ ] stub → full implementation (instant-acme + rcgen)
- [ ] the first issuance + wildcard support
- [ ] the renewal check (at startup + on a timer in the background)
- [ ] the two modes: autorenew / manual

## Done
- [x] pangolin-core (1653 lines) — types/parse/index/db/config
- [x] proxy.rs — impl ProxyHttp
- [x] admin.rs — Admin API REST endpoints
- [x] serve.rs — impl ServeHttp
- [x] the pingora upgrade 0.4 → 0.8.0 (CI runs Rust 1.96)
- [x] the Makefile rework (lint/build/ui/test-e2e)
- [x] CI reuses the Makefile, two green lights (Rust build + UI build)

## Current blockers
None.

## Commits
```
2a2eb14 ci: remove integration job (no test code yet)
e0f277a chore: upgrade pingora from 0.4 to 0.8.0
c144fab ci: maximize Makefile reuse
aeefad0 fix(Makefile): use cargo from PATH instead of hardcoded path
fa69260 ci: reuse Makefile targets instead of inline cargo/npm commands
9ea94f5 chore: add Makefile for local development
```

## CI status
| Job | Status |
|-----|--------|
| Rust build + unit tests | ✅ |
| Admin UI build | ✅ |
| Integration tests | ⏭ skipped for now (no test code yet + the pebble image is unavailable) |
