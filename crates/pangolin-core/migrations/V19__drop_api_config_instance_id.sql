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
-- There is **no downgrade path**: the column is gone, and the previous
-- release selects it. An operator who rolls back has to restore the
-- database from a backup.

ALTER TABLE api_config DROP COLUMN instance_id;
