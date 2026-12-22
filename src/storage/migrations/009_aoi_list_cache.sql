-- Offline copy of the Map's AOI list (v9).
--
-- Every AOI of the signed-in admin, as last listed by the server; each
-- successful listing replaces the whole table. Account data: cleared on
-- sign-out.

CREATE TABLE aoi_list_cache (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    collection TEXT NOT NULL,       -- satellite imagery, e.g. 'Sentinel-2'
    outline_json TEXT NOT NULL,     -- JSON [[lat, lon], ...]
    fetched_at_ms INTEGER NOT NULL
);
