-- V22: the provider registry's thirteen values (issue #378)
--
-- The registry grew from three providers to thirteen: the visitor IP
-- of every mainstream CDN is now known to the gateway, and a site can
-- select its CDN from the settings page instead of falling back to
-- `custom_lb`.
--
-- The `provider` column of `system_config` (the global default) and
-- of `site_providers` (the per-site override) carries a CHECK
-- constraint, and SQLite cannot alter a CHECK constraint in place —
-- the only way to widen the set is to rebuild the table:
--
--   1. create the new table with the widened constraint,
--   2. copy the rows over,
--   3. drop the old table,
--   4. rename the new one into its place.
--
-- Neither table has an index or a trigger, and neither is the target
-- of a foreign key (the node turns `foreign_keys` **on**, and the
-- rebuild would fail on a referenced table), so nothing else has to
-- be recreated. The column order, the defaults and the `updated_at`
-- default are the ones the table already had, and the rows keep their
-- values: the upgrade changes no node's behaviour.
--
-- The CHECK constraint stays on purpose. An unknown provider value
-- fails **loudly**, at the write, rather than at the read or at the
-- start-up — the same choice V10 made.

CREATE TABLE system_config_new (
    id                   INTEGER PRIMARY KEY CHECK (id = 1),
    provider             TEXT    NOT NULL DEFAULT 'direct'
        CHECK (provider IN ('direct', 'cloudflare', 'fastly', 'cloudfront',
                            'bunny', 'akamai', 'azure_front_door', 'cdn77',
                            'aliyun', 'aliyun_esa', 'tencent_cdn', 'edgeone',
                            'custom_lb')),
    updated_at           TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    pgl_headers_enabled  INTEGER NOT NULL DEFAULT 1,
    client_ip_header     TEXT,
    client_country_header TEXT,
    client_region_header TEXT,
    origin_guard_enabled INTEGER NOT NULL DEFAULT 0,
    revision             INTEGER NOT NULL DEFAULT 1,
    synced_revision      INTEGER NOT NULL DEFAULT 0
);

INSERT INTO system_config_new (
    id, provider, updated_at, pgl_headers_enabled, client_ip_header,
    client_country_header, client_region_header, origin_guard_enabled,
    revision, synced_revision
)
    SELECT id, provider, updated_at, pgl_headers_enabled, client_ip_header,
           client_country_header, client_region_header, origin_guard_enabled,
           revision, synced_revision
      FROM system_config;

DROP TABLE system_config;

ALTER TABLE system_config_new RENAME TO system_config;

CREATE TABLE site_providers_new (
    site_name            TEXT    PRIMARY KEY,
    provider             TEXT,
    client_ip_header     TEXT,
    country_header       TEXT,
    region_header        TEXT,
    origin_guard_enabled INTEGER,
    updated_at           TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK (provider IS NULL OR provider IN ('direct', 'cloudflare', 'fastly', 'cloudfront',
                                            'bunny', 'akamai', 'azure_front_door', 'cdn77',
                                            'aliyun', 'aliyun_esa', 'tencent_cdn', 'edgeone',
                                            'custom_lb')),
    CHECK (origin_guard_enabled IS NULL OR origin_guard_enabled IN (0, 1))
);

INSERT INTO site_providers_new (
    site_name, provider, client_ip_header, country_header, region_header,
    origin_guard_enabled, updated_at
)
    SELECT site_name, provider, client_ip_header, country_header, region_header,
           origin_guard_enabled, updated_at
      FROM site_providers;

DROP TABLE site_providers;

ALTER TABLE site_providers_new RENAME TO site_providers;
