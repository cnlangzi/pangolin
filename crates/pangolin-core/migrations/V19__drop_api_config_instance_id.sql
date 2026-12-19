-- V19: the node id is the hostname (issue #364)
--
-- The `instance_id` column held a random value generated on the
-- first boot: 32 hex characters, written once, never changed. The
-- node id is now the **hostname** of the machine the gateway runs on,
-- read at runtime — so the column has nothing left to store and is
-- dropped.
--
-- The row keeps its `token`, its `dash_api` and its `updated_at`: the
-- dashboard channel's own state does not change with the id.
--
-- The table is rebuilt the way V16 rebuilt it (new table → copy the
-- row → drop the old one → rename), because SQLite's own `ALTER TABLE`
-- cannot drop a column before 3.35 and the gateway supports the
-- older runtimes.

CREATE TABLE api_config_v19 (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    token       TEXT    NOT NULL DEFAULT '',
    dash_api    TEXT    NOT NULL DEFAULT '',
    updated_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

INSERT INTO api_config_v19 (id, token, dash_api, updated_at)
    SELECT id, token, dash_api, updated_at FROM api_config WHERE id = 1;

DROP TABLE api_config;

ALTER TABLE api_config_v19 RENAME TO api_config;
