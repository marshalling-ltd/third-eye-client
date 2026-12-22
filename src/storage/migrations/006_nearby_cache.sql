-- Offline copy of what the Map found around the areas it showed (v6).
--
-- One row per AOI, POI, Magnetograph analysis or fire detection the server
-- returned. Each successful search replaces the rows inside the area it
-- covered (the same rule as the in-memory merge), so the table always holds
-- the newest result for every place the user has looked at. Loaded at
-- startup so the map is populated before (or without) a connection. Cleared
-- on sign-out: it is account data.

CREATE TABLE nearby_cache (
    kind TEXT NOT NULL,             -- 'aoi' | 'poi' | 'intermagnet_analysis' | 'fire'
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    lat REAL NOT NULL,
    lon REAL NOT NULL,
    outline_json TEXT NOT NULL,     -- JSON [[lat, lon], ...]; [] when not an AOI
    rgb_analysis_id TEXT,           -- AOI RGB image, NULL when there is none
    rgb_bytes BLOB,
    fetched_at_ms INTEGER NOT NULL,
    PRIMARY KEY (kind, id)
);
