-- Offline edits to devices the server already knows about (v5).
--
-- A row with pending_update = 1 is a synced device (pending_sync = 0) whose
-- name/configuration was saved locally while signed out or offline. On the
-- next successful devices refresh the client PATCHes it using the stored
-- `concurrency` token. Server refreshes don't overwrite such rows until the
-- edit is sent; if the server rejects it (e.g. edited elsewhere), the flag is
-- cleared and the server's copy wins.

ALTER TABLE devices_cache ADD COLUMN pending_update INTEGER NOT NULL DEFAULT 0;
