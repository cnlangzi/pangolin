-- V21: the node's runtime mode (issue #371)
--
-- The gateway has two runtime modes:
--
--   * **standalone** (`is_cluster = 0`) — the node does not dial the
--     dashboard at all and issues its certificates locally;
--   * **cluster** (`is_cluster = 1`) — the node dials the dashboard and
--     its certificates are issued under the dashboard's permit and
--     shared with the rest of the fleet.
--
-- The mode lives on the `api_config` singleton: it is a property of the
-- node, not a configuration key, and the settings page is where an
-- operator changes it.
--
-- The existing rows are **derived from the facts they already carry**:
-- a row that has a node key or an access token was dialling the
-- dashboard before this migration, so it is a cluster node. A row
-- without any credential never dialled, so it stays standalone. The
-- upgrade therefore changes no node's behaviour — the flag only
-- records what was already true.

ALTER TABLE api_config ADD COLUMN is_cluster INTEGER NOT NULL DEFAULT 0;

UPDATE api_config
   SET is_cluster = 1
 WHERE TRIM(COALESCE(node_key, '')) <> ''
    OR TRIM(COALESCE(access_token, '')) <> '';
