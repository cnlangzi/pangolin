-- V20: the node enrolls itself with the dashboard (issue #366)
--
-- The dashboard's protocol changed: the node holds **its own**
-- identity and enrolls itself with an organisation's access token.
-- Two columns are involved:
--
--   * `token` becomes `node_key`. What the column holds — the
--     credential the dashboard issued for this node — is exactly
--     what the new protocol calls the node key, so the change is a
--     **rename**: the value survives untouched, and an upgraded node
--     re-connects to the upgraded dashboard without a single manual
--     step.
--   * `access_token` is new. It is the organisation's **enrolment**
--     token: the node presents it on the connect request, the
--     dashboard registers the node key it finds in the `Authorization`
--     header, and from then on the node key is the credential.
--
-- The row keeps its `dash_api` and its `updated_at`: the address the
-- node dials and the timestamp of the last change are the channel's
-- own state.
--
-- There is **no downgrade path**: the previous release selects
-- `token`, which no longer exists. An operator who rolls back has to
-- restore the database from a backup.

ALTER TABLE api_config RENAME COLUMN token TO node_key;

ALTER TABLE api_config ADD COLUMN access_token TEXT NOT NULL DEFAULT '';
