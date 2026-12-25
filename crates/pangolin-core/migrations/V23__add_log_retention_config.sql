-- V23: the log-retention settings (issue #406)
--
-- The gateway writes three per-day JSONL side channels to disk: the
-- access log, the bot log and the referer log. Until now the
-- retention was handed to logrotate / systemd-tmpfiles outside the
-- gateway, so the three directories grew without bound on a busy
-- node and the product had no knob for it.
--
-- The four columns live on the `system_config` singleton because
-- that is the row the dashboard already pushes: a fleet-wide
-- retention is a fleet-wide setting, and one push carries it.
--
--   log_access_retention_days   how many days of access files are
--                                kept (0 = keep them forever)
--   log_bot_retention_days      the same for the bot log
--   log_referer_retention_days  the same for the referer log
--   log_cleanup_interval_secs   how often the cleanup worker sweeps
--                                the three directories (0 = only on a
--                                write of the values)
--
-- The defaults are the ones the operator asked for: the access log
-- keeps a week, the bot and the referer log a month. The columns
-- carry their defaults, so an upgraded row reads them without a
-- backfill and a fresh database seeds the same values.
--
-- The retention of 0 means "keep forever" — the same contract the
-- retired `log.bot.max_age_days` had.

ALTER TABLE system_config ADD COLUMN log_access_retention_days  INTEGER NOT NULL DEFAULT 7;
ALTER TABLE system_config ADD COLUMN log_bot_retention_days     INTEGER NOT NULL DEFAULT 30;
ALTER TABLE system_config ADD COLUMN log_referer_retention_days INTEGER NOT NULL DEFAULT 30;
ALTER TABLE system_config ADD COLUMN log_cleanup_interval_secs INTEGER NOT NULL DEFAULT 3600;
