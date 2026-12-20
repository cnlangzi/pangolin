-- V20: the node enrolls itself with the dashboard (issue #366)
--
-- The dashboard's protocol changed: the node holds **its own**
-- identity and enrolls itself with an organisation's access token.
-- The old shared token is **gone** — the dashboard does not know it
-- any more — so its value is not carried over:
--
--   * `token` is dropped. It held the secret both sides shared under
--     the v3 channel, and that secret is dead. Carrying the value
--     over would be worse than useless: the node would present a
--     credential the dashboard refuses, and the node key cannot be
--     cleared through the settings page — the node would be stuck.
--   * `node_key` is new, and empty. The node generates one the first
--     time the channel needs it, and enrolls itself with it.
--   * `access_token` is new. It is the organisation's **enrolment**
--     token: the node presents it on the connect request, the
--     dashboard registers the node key it finds in the `Authorization`
--     header, and from then on the node key is the credential.
--
-- The row keeps its `dash_api` and its `updated_at`: the address the
-- node dials and the timestamp of the last change are the channel's
-- own state.
--
-- An upgraded node therefore needs the **access token** pasted into
-- the "Dashboard" card once — the same single value a new node needs
-- — and enrols itself from there.
--
-- There is **no downgrade path**: the previous release selects
-- `token`, which no longer exists. An operator who rolls back has to
-- restore the database from a backup.

ALTER TABLE api_config DROP COLUMN token;

ALTER TABLE api_config ADD COLUMN node_key TEXT NOT NULL DEFAULT '';

ALTER TABLE api_config ADD COLUMN access_token TEXT NOT NULL DEFAULT '';
