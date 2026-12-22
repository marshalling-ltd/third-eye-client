-- When each cached fire was detected by the satellite (v8).
--
-- A detection counts as active for FIRE_LOOKBACK_HOURS (24 h, the window the
-- client searches). Fires older than that are dropped from the cache and the
-- map whether or not a later search covered their area, so a fire nobody
-- reports any more is not shown as burning. NULL for other kinds, and for
-- fires cached before v8 (their fetched_at_ms is used instead).

ALTER TABLE nearby_cache ADD COLUMN observed_at_ms INTEGER;
