//! Offline copy of the Map's nearby resources (AOIs, POIs, Magnetograph
//! analyses and fires), so they show at startup and without a connection.
//!
//! The in-memory list in the binary and this table follow one rule, see
//! [`merge_nearby`]: a search replaces whatever lay inside the area it
//! covered and keeps everything outside it.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::params;

use super::db::SharedDb;
use super::search::{FIRE_LOOKBACK_HOURS, NearbyKind, NearbyResource, RgbImage};

/// How long a fire detection counts as active: the window the client
/// searches. Older fires are dropped from the cache and the map, see
/// [`expire_fires`].
pub const FIRE_ACTIVE_MS: i64 = FIRE_LOOKBACK_HOURS as i64 * 3600 * 1000;

/// Fires detected before this time are no longer active.
#[must_use]
pub fn fire_cutoff_ms(now_ms: i64) -> i64 {
    now_ms.saturating_sub(FIRE_ACTIVE_MS)
}

/// Drops fires detected more than [`FIRE_ACTIVE_MS`] ago, wherever they
/// are: a fire no search has reported again is not shown as burning. Fires
/// without a detection time are kept. Returns whether any were dropped.
pub fn expire_fires(items: &mut Vec<NearbyResource>, now_ms: i64) -> bool {
    let cutoff = fire_cutoff_ms(now_ms);
    let before = items.len();
    items.retain(|item| {
        item.kind != NearbyKind::Fire || item.observed_at_ms.is_none_or(|at| at >= cutoff)
    });
    items.len() != before
}

/// Deletes cached fires that are no longer active.
const DELETE_EXPIRED_FIRES: &str = "DELETE FROM nearby_cache
     WHERE kind = 'fire' AND COALESCE(observed_at_ms, fetched_at_ms) < ?1";

/// Mean Earth radius, meters.
const EARTH_RADIUS_M: f64 = 6_371_008.8;

/// Great-circle distance in meters between two `(lat, lon)` points.
#[must_use]
pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (phi1, phi2) = (lat1.to_radians(), lat2.to_radians());
    let dphi = phi2 - phi1;
    let dlambda = (lon2 - lon1).to_radians();
    let a = (dphi / 2.0).sin().powi(2) + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_M * a.sqrt().min(1.0).asin()
}

/// Whether `item` (its position, or any vertex of its outline) lies inside
/// the circle `area = (lat, lon, radius_m)`.
#[must_use]
pub fn item_in_area(item: &NearbyResource, area: (f64, f64, f64)) -> bool {
    in_area(item.lat, item.lon, &item.outline, area)
}

fn in_area(lat: f64, lon: f64, outline: &[(f64, f64)], area: (f64, f64, f64)) -> bool {
    let inside = |lat: f64, lon: f64| haversine_m(area.0, area.1, lat, lon) <= area.2;
    inside(lat, lon) || outline.iter().any(|&(lat, lon)| inside(lat, lon))
}

/// Folds the result of a search over `area` into `items`: everything the
/// search could have returned (inside `area`, or returned again elsewhere) is
/// replaced by `fresh`; what lies outside is kept. Fires are only replaced
/// when `fires_refreshed` (the fire lookup is best-effort and may fail on its
/// own).
pub fn merge_nearby(
    items: &mut Vec<NearbyResource>,
    area: (f64, f64, f64),
    fresh: Vec<NearbyResource>,
    fires_refreshed: bool,
) {
    let fresh_ids: HashSet<(NearbyKind, &str)> = fresh
        .iter()
        .map(|item| (item.kind, item.id.as_str()))
        .collect();
    items.retain(|item| {
        if item.kind == NearbyKind::Fire && !fires_refreshed {
            return true;
        }
        !item_in_area(item, area) && !fresh_ids.contains(&(item.kind, item.id.as_str()))
    });
    items.extend(fresh);
}

/// What [`NearbyCacheStore::load`] returns.
#[derive(Clone, Debug, Default)]
pub struct CachedNearby {
    /// Cached resources, AOIs with their RGB image bytes when cached.
    pub items: Vec<NearbyResource>,
    /// When the newest of them was fetched (Unix ms); `None` when empty.
    pub saved_at_ms: Option<i64>,
}

/// `SQLite`-backed store for the `nearby_cache` table.
#[derive(Clone)]
pub struct NearbyCacheStore {
    db: SharedDb,
}

impl NearbyCacheStore {
    pub(crate) fn new(db: SharedDb) -> Self {
        Self { db }
    }

    /// Everything cached, minus fires that are no longer active (which are
    /// deleted, see [`expire_fires`]).
    pub fn load(&self, now_ms: i64) -> Result<CachedNearby> {
        let conn = self.db.lock().expect("nearby_cache mutex poisoned");
        conn.execute(DELETE_EXPIRED_FIRES, params![fire_cutoff_ms(now_ms)])
            .context("prune old cached fires")?;
        let mut stmt = conn.prepare(
            "SELECT kind, id, name, lat, lon, outline_json, rgb_analysis_id, rgb_bytes,
                    fetched_at_ms, observed_at_ms
             FROM nearby_cache",
        )?;
        let mut cached = CachedNearby::default();
        let rows = stmt.query_map([], |row| {
            let kind: String = row.get(0)?;
            let outline_json: String = row.get(5)?;
            let analysis_id: Option<String> = row.get(6)?;
            let bytes: Option<Vec<u8>> = row.get(7)?;
            let fetched_at_ms: i64 = row.get(8)?;
            let observed_at_ms: Option<i64> = row.get(9)?;
            let Some(kind) = kind_from_str(&kind) else {
                return Ok(None);
            };
            // Fires cached before v8 have no detection time: use the fetch.
            let observed_at_ms = match kind {
                NearbyKind::Fire => observed_at_ms.or(Some(fetched_at_ms)),
                _ => observed_at_ms,
            };
            let item = NearbyResource {
                id: row.get(1)?,
                kind,
                name: row.get(2)?,
                lat: row.get(3)?,
                lon: row.get(4)?,
                outline: serde_json::from_str(&outline_json).unwrap_or_default(),
                rgb_image: analysis_id.map(|analysis_id| RgbImage {
                    analysis_id,
                    bytes: bytes.unwrap_or_default(),
                }),
                observed_at_ms,
            };
            Ok(Some((item, fetched_at_ms)))
        })?;
        for row in rows {
            let Some((item, fetched_at_ms)) = row? else {
                continue;
            };
            cached.saved_at_ms = cached.saved_at_ms.max(Some(fetched_at_ms));
            cached.items.push(item);
        }
        Ok(cached)
    }

    /// Stores the result of a search over `area`, by the [`merge_nearby`]
    /// rule. An AOI that comes back without image bytes (the server sent only
    /// metadata) keeps its cached image while the analysis id is unchanged.
    pub fn save_area(
        &self,
        area: (f64, f64, f64),
        fresh: &[NearbyResource],
        fires_refreshed: bool,
        now_ms: i64,
    ) -> Result<()> {
        let mut conn = self.db.lock().expect("nearby_cache mutex poisoned");
        let tx = conn.transaction()?;
        let fresh_ids: HashSet<(&str, &str)> = fresh
            .iter()
            .map(|item| (kind_str(item.kind), item.id.as_str()))
            .collect();
        let stale: Vec<(String, String)> = {
            let mut stmt =
                tx.prepare("SELECT kind, id, lat, lon, outline_json FROM nearby_cache")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut stale = Vec::new();
            for row in rows {
                let (kind, id, lat, lon, outline_json) = row?;
                if kind == kind_str(NearbyKind::Fire) && !fires_refreshed {
                    continue;
                }
                if fresh_ids.contains(&(kind.as_str(), id.as_str())) {
                    continue; // Upserted below.
                }
                let outline: Vec<(f64, f64)> =
                    serde_json::from_str(&outline_json).unwrap_or_default();
                if in_area(lat, lon, &outline, area) {
                    stale.push((kind, id));
                }
            }
            stale
        };
        {
            let mut delete = tx.prepare("DELETE FROM nearby_cache WHERE kind = ?1 AND id = ?2")?;
            for (kind, id) in &stale {
                delete.execute(params![kind, id])?;
            }
            let mut upsert = tx.prepare(
                "INSERT INTO nearby_cache
                     (kind, id, name, lat, lon, outline_json, rgb_analysis_id, rgb_bytes,
                      fetched_at_ms, observed_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (kind, id) DO UPDATE SET
                     name = excluded.name,
                     lat = excluded.lat,
                     lon = excluded.lon,
                     outline_json = excluded.outline_json,
                     rgb_bytes = CASE
                         WHEN length(excluded.rgb_bytes) > 0 THEN excluded.rgb_bytes
                         WHEN excluded.rgb_analysis_id IS nearby_cache.rgb_analysis_id
                             THEN nearby_cache.rgb_bytes
                         ELSE NULL END,
                     rgb_analysis_id = excluded.rgb_analysis_id,
                     fetched_at_ms = excluded.fetched_at_ms,
                     observed_at_ms = excluded.observed_at_ms",
            )?;
            for item in fresh {
                if item.kind == NearbyKind::Fire && !fires_refreshed {
                    continue;
                }
                let outline_json = serde_json::to_string(&item.outline)?;
                let (analysis_id, bytes) = match &item.rgb_image {
                    Some(rgb) => (Some(rgb.analysis_id.as_str()), Some(rgb.bytes.as_slice())),
                    None => (None, None),
                };
                upsert.execute(params![
                    kind_str(item.kind),
                    item.id,
                    item.name,
                    item.lat,
                    item.lon,
                    outline_json,
                    analysis_id,
                    bytes,
                    now_ms,
                    item.observed_at_ms,
                ])?;
            }
            // Fires nobody reports any more, wherever they are.
            tx.execute(DELETE_EXPIRED_FIRES, params![fire_cutoff_ms(now_ms)])?;
        }
        tx.commit().context("save nearby cache")?;
        Ok(())
    }

    /// Forgets everything, e.g. on sign-out.
    pub fn clear(&self) -> Result<()> {
        let conn = self.db.lock().expect("nearby_cache mutex poisoned");
        conn.execute("DELETE FROM nearby_cache", [])
            .context("clear nearby cache")?;
        Ok(())
    }
}

fn kind_str(kind: NearbyKind) -> &'static str {
    match kind {
        NearbyKind::Poi => "poi",
        NearbyKind::Aoi => "aoi",
        NearbyKind::IntermagnetAnalysis => "intermagnet_analysis",
        NearbyKind::Fire => "fire",
    }
}

fn kind_from_str(kind: &str) -> Option<NearbyKind> {
    match kind {
        "poi" => Some(NearbyKind::Poi),
        "aoi" => Some(NearbyKind::Aoi),
        "intermagnet_analysis" => Some(NearbyKind::IntermagnetAnalysis),
        "fire" => Some(NearbyKind::Fire),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{CachedNearby, FIRE_ACTIVE_MS, NearbyCacheStore, expire_fires};
    use crate::storage::db;
    use crate::storage::search::{NearbyKind, NearbyResource, RgbImage};

    fn store() -> NearbyCacheStore {
        NearbyCacheStore::new(db::open_in_memory().unwrap())
    }

    fn item(kind: NearbyKind, id: &str, lat: f64) -> NearbyResource {
        NearbyResource {
            id: id.to_owned(),
            kind,
            name: id.to_owned(),
            lat,
            lon: 0.0,
            outline: Vec::new(),
            rgb_image: None,
            observed_at_ms: None,
        }
    }

    fn ids(cached: &CachedNearby) -> Vec<&str> {
        let mut ids: Vec<_> = cached.items.iter().map(|i| i.id.as_str()).collect();
        ids.sort_unstable();
        ids
    }

    // ~111 km per degree: this area covers lat in [-0.5, 0.5].
    const AREA: (f64, f64, f64) = (0.0, 0.0, 55_000.0);

    #[test]
    fn round_trips_items_with_outline_and_image() {
        let store = store();
        let mut aoi = item(NearbyKind::Aoi, "a1", 0.1);
        aoi.outline = vec![(0.1, 0.0), (0.2, 0.1), (0.1, 0.1)];
        aoi.rgb_image = Some(RgbImage {
            analysis_id: "an1".into(),
            bytes: vec![1, 2, 3],
        });
        store.save_area(AREA, &[aoi], true, 1_000).unwrap();

        let cached = store.load(2_000).unwrap();
        assert_eq!(cached.saved_at_ms, Some(1_000));
        let loaded = &cached.items[0];
        assert_eq!(loaded.kind, NearbyKind::Aoi);
        assert_eq!(loaded.outline, vec![(0.1, 0.0), (0.2, 0.1), (0.1, 0.1)]);
        assert_eq!(loaded.rgb_image.as_ref().unwrap().bytes, vec![1, 2, 3]);
    }

    #[test]
    fn a_search_replaces_its_area_and_keeps_the_rest() {
        let store = store();
        let first = [
            item(NearbyKind::Poi, "gone", 0.1),
            item(NearbyKind::Poi, "far", 3.0),
            item(NearbyKind::Poi, "kept", 0.2),
        ];
        store
            .save_area((0.0, 0.0, 400_000.0), &first, true, 1)
            .unwrap();
        let fresh = [
            item(NearbyKind::Poi, "kept", 0.2),
            item(NearbyKind::Poi, "new", 0.3),
        ];
        store.save_area(AREA, &fresh, true, 2).unwrap();

        assert_eq!(ids(&store.load(3).unwrap()), ["far", "kept", "new"]);
    }

    #[test]
    fn failed_fire_lookup_keeps_cached_fires() {
        let store = store();
        store
            .save_area(AREA, &[item(NearbyKind::Fire, "f1", 0.1)], true, 1)
            .unwrap();
        store.save_area(AREA, &[], false, 2).unwrap();
        assert_eq!(ids(&store.load(3).unwrap()), ["f1"]);
        store.save_area(AREA, &[], true, 4).unwrap();
        assert!(store.load(5).unwrap().items.is_empty());
    }

    #[test]
    fn unchanged_analysis_keeps_its_cached_image_bytes() {
        let store = store();
        let with_image = |analysis: &str, bytes: Vec<u8>| {
            let mut aoi = item(NearbyKind::Aoi, "a1", 0.1);
            aoi.rgb_image = Some(RgbImage {
                analysis_id: analysis.into(),
                bytes,
            });
            aoi
        };
        store
            .save_area(AREA, &[with_image("an1", vec![9])], true, 1)
            .unwrap();
        store
            .save_area(AREA, &[with_image("an1", Vec::new())], true, 2)
            .unwrap();
        let bytes = |store: &NearbyCacheStore| {
            store.load(3).unwrap().items[0]
                .rgb_image
                .as_ref()
                .unwrap()
                .bytes
                .clone()
        };
        assert_eq!(bytes(&store), vec![9]);
        // A newer analysis without bytes must not show the old image.
        store
            .save_area(AREA, &[with_image("an2", Vec::new())], true, 4)
            .unwrap();
        assert_eq!(bytes(&store), Vec::<u8>::new());
    }

    fn fire(id: &str, lat: f64, observed_at_ms: i64) -> NearbyResource {
        NearbyResource {
            observed_at_ms: Some(observed_at_ms),
            ..item(NearbyKind::Fire, id, lat)
        }
    }

    const HOUR_MS: i64 = 3_600_000;

    #[test]
    fn inactive_fires_are_dropped_on_load_but_other_resources_stay() {
        let store = store();
        let now = 100 * HOUR_MS;
        let saved = [
            // Fetched just now, but detected 25 h ago: no longer active.
            fire("old", 0.1, now - 25 * HOUR_MS),
            fire("recent", 0.2, now - HOUR_MS),
            item(NearbyKind::Poi, "p1", 0.1),
        ];
        store.save_area(AREA, &saved, true, now - 1).unwrap();
        let cached = store.load(now).unwrap();
        assert_eq!(ids(&cached), ["p1", "recent"]);
        assert_eq!(
            cached
                .items
                .iter()
                .find(|i| i.id == "recent")
                .unwrap()
                .observed_at_ms,
            Some(now - HOUR_MS)
        );
        // A day later the remaining fire is gone too; the POI stays.
        assert_eq!(ids(&store.load(now + FIRE_ACTIVE_MS).unwrap()), ["p1"]);
    }

    #[test]
    fn saving_any_area_drops_inactive_fires_everywhere() {
        let store = store();
        let now = 100 * HOUR_MS;
        // A fire detected 2 h ago, far outside the next searches' area.
        store
            .save_area(
                (3.0, 0.0, 55_000.0),
                &[fire("far", 3.0, now - 2 * HOUR_MS)],
                true,
                now,
            )
            .unwrap();
        let count = |store: &NearbyCacheStore| -> i64 {
            let conn = store.db.lock().unwrap();
            conn.query_row("SELECT COUNT(*) FROM nearby_cache", [], |row| row.get(0))
                .unwrap()
        };
        // 23 h after detection it is still active.
        store
            .save_area(AREA, &[], true, now + 21 * HOUR_MS)
            .unwrap();
        assert_eq!(count(&store), 1);
        // Not reported again within 24 h: gone, though its area was never searched.
        store
            .save_area(AREA, &[], true, now + 23 * HOUR_MS)
            .unwrap();
        assert_eq!(count(&store), 0);
    }

    #[test]
    fn expire_fires_drops_only_inactive_fires() {
        let now = 100 * HOUR_MS;
        let mut items = vec![
            fire("old", 0.1, now - 25 * HOUR_MS),
            fire("recent", 0.1, now - HOUR_MS),
            item(NearbyKind::Fire, "undated", 0.1),
            item(NearbyKind::Poi, "p1", 0.1),
        ];
        assert!(expire_fires(&mut items, now));
        let mut left: Vec<_> = items.iter().map(|i| i.id.as_str()).collect();
        left.sort_unstable();
        assert_eq!(left, ["p1", "recent", "undated"]);
        assert!(!expire_fires(&mut items, now));
    }

    #[test]
    fn fires_cached_before_v8_expire_by_fetch_time() {
        let store = store();
        store
            .save_area(AREA, &[item(NearbyKind::Fire, "f1", 0.1)], true, 0)
            .unwrap();
        let cached = store.load(HOUR_MS).unwrap();
        assert_eq!(cached.items[0].observed_at_ms, Some(0));
        assert!(store.load(FIRE_ACTIVE_MS + 1).unwrap().items.is_empty());
    }

    #[test]
    fn clear_forgets_everything() {
        let store = store();
        store
            .save_area(AREA, &[item(NearbyKind::Poi, "p1", 0.1)], true, 1)
            .unwrap();
        store.clear().unwrap();
        let cached = store.load(2).unwrap();
        assert!(cached.items.is_empty());
        assert_eq!(cached.saved_at_ms, None);
    }
}
