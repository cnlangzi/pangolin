-- V18: the last connection error of a tunnel node (issue #285)
--
-- Before this migration the `/tun` page could only say "offline": a
-- tun whose token did not match, whose token had expired or which the
-- admin had disabled was refused by the gateway, and the reason lived
-- in the gateway's log and nowhere else — the operator had to SSH to
-- the gateway to find out why a site's traffic was 502.
--
-- The four columns carry that reason on the row itself:
--
--   last_error            the gateway's own technical wording. It may
--                         name the tun; it never carries the token or
--                         the token's sha256.
--   last_error_kind       the closed set the dashboard localises and
--                         aggregates on: token_mismatch | expired |
--                         disabled | protocol_version | duplicate_name
--   last_error_at         RFC-3339, when the gateway recorded it
--   last_error_transport  quic | tcp — the transport the attempt came in on
--
-- All four are NULL for a tun that has never failed, and a successful
-- connection clears them. They are written by the tunnel path alone:
-- `db::upsert_tun` does not touch them, so an admin or dashboard write
-- (read the row, change a field, write it back) cannot blank a recorded
-- error.
--
-- An upgraded database reads NULL everywhere, which the page and the
-- API both render as "no error".

ALTER TABLE tun ADD COLUMN last_error TEXT;
ALTER TABLE tun ADD COLUMN last_error_kind TEXT;
ALTER TABLE tun ADD COLUMN last_error_at TEXT;
ALTER TABLE tun ADD COLUMN last_error_transport TEXT;
