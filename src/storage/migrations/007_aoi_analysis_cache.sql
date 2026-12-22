-- Offline copy of AOI analyses opened from the Map (v7).
--
-- aoi_overview_cache holds one AOI's name, name_url, colour-scale maxima and
-- its time series of mean values per target (JSON, see
-- storage::aoi_analysis::AoiOverview). aoi_snapshot_cache and
-- aoi_snapshot_layer_cache hold each snapshot's visibility and its per-target
-- PNG layer and colour bar, fetched in the background once the AOI is
-- opened. All of it is account data: cleared on sign-out.

CREATE TABLE aoi_overview_cache (
    aoi_id TEXT PRIMARY KEY,
    overview_json TEXT NOT NULL,
    fetched_at_ms INTEGER NOT NULL
);

CREATE TABLE aoi_snapshot_cache (
    image_id TEXT PRIMARY KEY,
    aoi_id TEXT NOT NULL,
    visibility REAL,                -- percent clear sky, NULL when unknown
    fetched_at_ms INTEGER NOT NULL
);

CREATE INDEX aoi_snapshot_cache_aoi ON aoi_snapshot_cache (aoi_id);

CREATE TABLE aoi_snapshot_layer_cache (
    image_id TEXT NOT NULL REFERENCES aoi_snapshot_cache (image_id) ON DELETE CASCADE,
    target TEXT NOT NULL,           -- 'RGB' | 'POLLUTION' | 'CHL' | 'TSM' | 'CDOM'
    image_png BLOB NOT NULL,
    colorbar_png BLOB,
    PRIMARY KEY (image_id, target)
);
