# Database Migrations

Pangolin uses [refinery](https://github.com/rust-db/refinery) to manage SQLite schema migrations. Migrations are embedded into the `pangolin-ngx` binary at compile time and run automatically on startup.

## How migrations work

- **Location**: `crates/pangolin-core/migrations/`
- **Naming**: `V{version}__{description}.sql` (e.g., `V1__initial_schema.sql`, `V2__merge_tokens_into_tun.sql`)
- **Tracking**: Applied migrations are recorded in the `refinery_schema_history` table with a checksum
- **Startup**: `pangolin-ngx` runs pending migrations on every start; already-applied migrations are skipped

## Migration files

Each `.sql` file in `migrations/` represents one schema change:

```
crates/pangolin-core/migrations/
├── V1__initial_schema.sql
└── V2__merge_tokens_into_tun.sql
```

Version numbers must be sequential integers. The description (after `__`) is human-readable and appears in the history table.

## Common scenarios

### Fresh database (development)

When you run `pangolin-ngx` for the first time:

1. It creates `pangolin.db` (in the current working directory)
2. Runs all migrations in order (V1, V2, ...)
3. Records each in `refinery_schema_history`

No manual intervention needed.

### Adding a new migration

1. Create `crates/pangolin-core/migrations/V{N+1}__your_description.sql`
2. Write the SQL statements (DDL only; data changes belong in application code)
3. Rebuild `pangolin-ngx` (migrations are embedded at compile time)
4. Restart the binary — refinery runs the new migration automatically

Example:

```sql
-- V3__add_tun_metadata.sql
ALTER TABLE tun ADD COLUMN region TEXT;
ALTER TABLE tun ADD COLUMN tags TEXT;
```

### Migration checksum mismatch error

If you see:

```
Error: migration: applied migration V2__merge_tokens_into_tun is different than filesystem one V2__merge_tokens_into_tun
```

This means the content of a migration file **changed after it was applied**. Refinery tracks each migration's checksum to prevent accidental schema drift.

**Why this happens:**
- You edited a migration file that was already applied to the database
- You switched git branches with different migration history
- The database was created from an older version of the code

**Solutions:**

#### Development environment (safe to lose data)

Delete the database and restart:

```bash
rm pangolin.db pangolin.db-shm pangolin.db-wal
make start-ngx
```

The binary will recreate the database with the current migrations.

#### Production environment (must preserve data)

**DO NOT delete the database.** Instead:

1. Identify which migration changed:
   ```bash
   sqlite3 pangolin.db "SELECT version, description, checksum FROM refinery_schema_history;"
   ```

2. If the change was intentional and backwards-compatible:
   - Create a **new** migration (V{N+1}) with the additional changes
   - Never modify an applied migration

3. If the change was accidental:
   - Revert the migration file to its original content
   - Rebuild and restart

4. If you need to forcibly update the checksum (dangerous):
   ```sql
   -- Recalculate checksum for the current file content
   -- This is a last resort; you are asserting the schema is correct
   UPDATE refinery_schema_history 
   SET checksum = <new_checksum>
   WHERE version = 2;
   ```

   Refinery checksums are `i64` hashes of file bytes. There is no
   CLI to compute them. If you must update a checksum, use `sqlite3`
   to inspect the current value, verify the schema matches your
   migration file exactly, then manually update the row. This is
   dangerous and should be a **last resort** — you are bypassing
   refinery's integrity check.

### Rolling back a migration

**Refinery does not support automatic rollback.** Once a migration runs, it is permanent.

If you need to undo a migration:

1. Write a **new** migration (V{N+1}) that reverses the change
2. Test it carefully — `DROP COLUMN` loses data irreversibly

Example:

```sql
-- V4__revert_tun_metadata.sql
-- Undo V3: remove the columns added in V3
ALTER TABLE tun DROP COLUMN region;
ALTER TABLE tun DROP COLUMN tags;
```

### Checking migration status

List applied migrations:

```bash
sqlite3 pangolin.db "SELECT version, description, applied_on FROM refinery_schema_history ORDER BY version;"
```

List migration files on disk:

```bash
ls -1 crates/pangolin-core/migrations/
```

If the database has fewer rows than files, those migrations are pending and will run on next startup.

## Best practices

1. **Never edit an applied migration** — refinery will reject it. Always create a new V{N+1} file.
2. **Test migrations on a copy** of production data before deploying.
3. **Idempotent DDL** when possible: `CREATE TABLE IF NOT EXISTS`, `ALTER TABLE … ADD COLUMN … DEFAULT …` (so existing rows pass the constraint).
4. **Separate data changes** from schema changes — migrations are DDL; use the admin API or a one-time script for bulk `UPDATE`s.
5. **Commit migrations with code** — PR #23 merged V2 with the code that expects the new schema, ensuring they stay in sync.
6. **Version numbers are global** — you cannot have two V3 migrations. Coordinate with your team if working on concurrent schema changes.

## Migration history

| Version | Description               | PR   | Notes |
| ------- | ------------------------- | ---- | ----- |
| V1      | `initial_schema`          | —    | Sites, domains, tun (v1: separate `tokens` table), certs, dns_providers |
| V2      | `merge_tokens_into_tun`   | #23  | Collapsed `tokens` into `tun` (1:1 relationship enforced in code anyway); `tun.token` + `tun.expires_at` added |
| V3      | `tun_token_sha256`        | —    | `tun.token_hash` (sha256) replaces the plaintext comparison |
| V4      | `cert_status`             | —    | ACME lifecycle columns on `certs` |
| V5      | `cert_error_class`        | —    | Per-row retry schedule (`next_retry_at`, `error_class`, `attempt_count`, `order_url`) |
| V6      | `add_domain_challenge_kind` | — | Per-domain ACME challenge kind |
| V7      | `add_system_config`       | —    | The `system_config` singleton (`frontend_mode`, `trusted_headers`) |
| V8      | `add_gateway_header_config` | #115 | The `P-*` gateway header configuration (`pgl_headers_enabled`, `client_ip_header`, `client_country_header`, `client_region_header`); drops `trusted_headers` after copying its first entry into `client_ip_header` |
| V9      | `add_site_rate_limits` | #117 | The per-site rate-limit policy (`site_rate_limits`) and the IP allow / block rules (`ip_rules`) |
| V10     | `add_provider_config` | #122 | Renames `system_config.frontend_mode` to `provider` and adds `system_config.origin_guard_enabled`; adds the per-site provider configuration (`site_providers`), the manual allow ranges (`site_origin_allow`), the provider range lists (`provider_ip_lists`) and `site_rate_limits.custom_403_body` |
| V11     | `add_site_rate_limit_bots` | #131 | The per-site list of known bots that are **not** exempt from that site's rate limits (`site_rate_limit_bots`); a site with no row exempts every verified bot |
| V12     | `add_badbots_config` | #141 | The IP-reputation configuration (`badbots_config`): the master switch, the evidence policy and the AbuseIPDB / CrowdSec keys; the keys live in the database rather than in `ngx.yml` |
| V13     | `drop_badbots_feed_refresh_interval` | #151 | Drops `badbots_config.feed_refresh_interval_secs` — the knob controlled when the gateway *asked* the library whether a list was due, not when a list was downloaded, so it controlled nothing the operator can act on |
| V14     | `rewrite_removed_bot_ids` | #151 | Rewrites the per-site bot lists for crawlers the knownbots registry no longer has: deletes `google-extended` and `cloudflare-alwaysonline` (no successor), and renames `applebot-extended` to `applebot` |
| V15     | `add_api_config` | #185 | The `api_config` singleton — the runtime state of the dashboard-facing management API: the instance id, the bearer token's SHA-256 hash, the dashboard's address and the enabled switch |
| V16     | `api_config_outbound_channel` | #262 | Rewrites `api_config` for the outbound dashboard channel: `token_hash` becomes the plaintext `token` (the node signs its requests with it), `dash_api` replaces the dashboard's learned address, and `enabled`, `dashboard_port` and `dashboard_ip` are dropped. **The old token cannot be recovered** — it was a one-way hash — so an upgraded node needs a new token before it dials the dashboard |
| V17     | `config_revisions` | #273 | Adds the two version counters (`revision`, `synced_revision`) to the two global singletons (`system_config`, `badbots_config`). The seeded rows read `revision = 1` and `synced_revision = 0` — "never synchronised" — so the dashboard pushes its desired state once after the upgrade |
| V18     | `tun_last_error` | #285 | Adds the four columns of a tunnel node's last refused connection to `tun`: `last_error`, `last_error_kind` (`token_mismatch` / `expired` / `disabled` / `protocol_version`), `last_error_at` (RFC-3339) and `last_error_transport` (`quic` / `tcp`). All four are nullable and read NULL on an upgraded database — "no error". The tunnel path owns them: `db::upsert_tun` does not write them, so an admin or dashboard write cannot blank a recorded error. See [tunnel design](design/tunnel.md) |
| V19     | `drop_api_config_instance_id` | #364 | Drops `api_config.instance_id`: the id this node is known by is the machine's hostname, read at runtime, so the column has nothing left to store. The row keeps its `token`, its `dash_api` and its `updated_at` — the channel's own state does not change with the id. **There is no downgrade path**: the previous release selects the column, so a rollback has to restore the database from a backup |
| V20     | `api_config_node_key` | #366 | Drops `api_config.token` and adds `api_config.node_key` (the node's own key, empty by default) and `api_config.access_token` (the organisation's enrolment token, empty by default). The old shared token is **not** carried over: the dashboard does not know it any more, and a node presenting it would be refused with `invalid_token` — a node key the settings page cannot clear. An upgraded node enrols itself once the operator pastes the access token into the "Dashboard" card. **There is no downgrade path**: the previous release selects `token`, so a rollback has to restore the database from a backup |
| V21     | `api_config_is_cluster` | #371 | Adds `api_config.is_cluster` — the node's runtime mode: `0` is standalone (the node issues its certificates itself and never dials the dashboard), `1` is a cluster node (it dials the dashboard, asks for a permit before every issuance and shares the result with the fleet). The existing rows are **derived** from the facts they already carried: a row with a node key or an access token was dialling the dashboard before the migration, so it becomes a cluster node; a row without any credential never dialled, so it stays standalone. The upgrade therefore changes no node's behaviour. The mode is not a configuration key — the operator changes it on the `/settings` page. **There is no downgrade path**: the previous release does not select the column, so a rollback loses the mode and the node falls back to the standalone behaviour |
| V22     | `extend_provider_values` | #378 | Extends the `provider` CHECK constraint of `system_config` and `site_providers` from three values to the thirteen of the provider registry (`direct`, `cloudflare`, `fastly`, `cloudfront`, `bunny`, `akamai`, `azure_front_door`, `cdn77`, `aliyun`, `aliyun_esa`, `tencent_cdn`, `edgeone`, `custom_lb`). SQLite cannot alter a CHECK constraint in place, so both tables are **rebuilt** — new table, data copied, old table dropped, new table renamed. Neither table has an index or a trigger, and neither is the target of a foreign key, so the rebuild loses nothing. The column order, the defaults and the `updated_at` default are unchanged, and the existing rows keep their values — the upgrade changes no node's behaviour. **There is no downgrade path**: the previous release's CHECK constraint rejects the ten new values |
| V23     | `add_log_retention_config` | #406 | Adds the four log-retention columns to `system_config`: `log_access_retention_days` (7), `log_bot_retention_days` (30), `log_referer_retention_days` (30) and `log_cleanup_interval_secs` (3600). The columns carry their defaults, so an upgraded row reads them without a backfill and a fresh database seeds the same values. The retention of `0` means "keep the files forever". The four columns are the content of the row, so a changed retention moves `revision` like any other change (issue #273) |

## Troubleshooting

### "no such table: refinery_schema_history"

The database exists but migrations never ran. Possible causes:

- You created `pangolin.db` manually (e.g., via `sqlite3 pangolin.db "VACUUM;"`)
- The `pangolin-ngx` binary panicked before `db::migrate()` completed

**Fix**: delete `pangolin.db` and let `pangolin-ngx` recreate it.

### "database is locked"

Another process (or a stale `-shm`/`-wal` file from a crash) holds the database lock.

**Fix**:
```bash
pkill -f pangolin-ngx
rm pangolin.db-shm pangolin.db-wal
# Then restart
```

### Migrations run on every startup (slow)

This is expected behavior — refinery checks `refinery_schema_history`
on every start. Skipping already-applied migrations is fast (a `SELECT`
per migration, typically <10 ms total for a few migrations). If you
see actual SQL execution on every start, the migrations are not being
recorded — check that `db::migrate()` completes without error.

## What is not in the database

The **tunnel sessions** are not in the database. A session is a live
connection, not a fact about the node: the gateway keeps the live
sessions of every node in memory (issue #291), and the `tun` row
carries only the node's own state — whether it is online, which
means "at least one session is live".

So there is no migration for them, and there is nothing to migrate
when the gateway restarts: the tun reconnects and its sessions come
back. See [the tunnel design](design/tunnel.md) for the registry and
its failover rules.

## Database location

`pangolin-ngx` opens `pangolin.db` in the current working directory
(see `crates/ngx/src/main.rs`, `let db_path = PathBuf::from("pangolin.db")`).
There is currently **no environment variable or CLI flag to override
the path** — run the binary from the directory that holds the database
you want to use, or symlink/`cd` into it from your service unit.

If you need per-environment databases (dev, staging, prod), run each
binary in a different working directory. Migrations apply to each
database independently — starting a new staging instance from a prod
snapshot will only run migrations newer than that snapshot's
`refinery_schema_history`.

## Further reading

- [Refinery docs](https://github.com/rust-db/refinery)
- [SQLite ALTER TABLE](https://www.sqlite.org/lang_altertable.html)
- `crates/pangolin-core/src/db.rs` — the `migrate()` function and schema docs
