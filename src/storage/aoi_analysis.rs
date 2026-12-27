//! AOI analysis for the Map's AOI panel: the time series of mean values per
//! target (POLLUTION, CHL, TSM, CDOM), and each snapshot's per-target image
//! layers, the same data the web UI's interactive AOI page shows.
//!
//! The AOI's `name_url` (unique) comes from the signed-in
//! `GET /api/v1/aois/{id}`; the series and snapshots from the public
//! `/api/v1/aoi-interactive-maps/{name_url}/...` endpoints. Everything is
//! cached in `SQLite` so an opened AOI keeps working offline.

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use third_eye_openapi::apis::{aoi_handler_api, aoi_interactive_map_handler_api};
use third_eye_openapi::models::{ImageCollection, TargetName};

use super::api::{ApiError, ApiSession, BACKEND_HTTP_TIMEOUT};
use super::db::SharedDb;
use super::search::decode_base64_image;

/// Targets offered as map layers, in the order of the panel's view tabs.
pub const VIEW_TARGETS: [TargetName; 7] = [
    TargetName::Rgb,
    TargetName::Pollution,
    TargetName::Chl,
    TargetName::Tsm,
    TargetName::Cdom,
    TargetName::Vegetation,
    TargetName::Object,
];

/// Targets charted over time (RGB has no value).
pub const CHART_TARGETS: [TargetName; 5] = [
    TargetName::Pollution,
    TargetName::Chl,
    TargetName::Tsm,
    TargetName::Cdom,
    TargetName::Vegetation,
];

/// What a target is called, as on the web. `collection` is the satellite the
/// images are from: a radar's picture is no photo.
#[must_use]
pub fn target_label(target: TargetName, collection: Option<ImageCollection>) -> &'static str {
    match target {
        TargetName::Rgb if collection == Some(ImageCollection::Sentinel1Grd) => "Radar",
        TargetName::Rgb => "Photo",
        TargetName::Pollution => "Water pollution",
        TargetName::Chl => "Algae",
        TargetName::Tsm => "Cloudy water",
        TargetName::Cdom => "Organic matter",
        TargetName::Object => "Objects on water",
        TargetName::Burned => "Burned land",
        TargetName::Vegetation => "Vegetation",
    }
}

/// Colour-scale maximum when the AOI's options don't name one (the
/// platform's default for CHL/TSM/CDOM).
const DEFAULT_VMAX: f64 = 12.0;
/// Parts a chart's axis is divided into when only its two ends are known.
const PLAIN_SCALE_PARTS: u32 = 4;

/// POLLUTION is classified into P1..P5, values 1..5 (the model's
/// `PollutionAnalysisResult`), whatever its `vmax`.
const POLLUTION_CLASSES: u32 = 5;

/// One AOI's analysis summary: what the panel needs before any image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AoiOverview {
    pub aoi_id: String,
    pub name: String,
    pub name_url: String,
    /// The satellite. Absent from overviews cached before it was added.
    #[serde(default)]
    pub collection: Option<ImageCollection>,
    /// Colour-scale maximum per target, from the AOI's options.
    pub vmax: Vec<(TargetName, f64)>,
    /// Colour-bar ticks per target (the options' `scale`), before scaling to
    /// `vmax`. Absent from overviews cached before it was added.
    #[serde(default)]
    pub scale: Vec<(TargetName, Vec<f64>)>,
    /// Oldest first.
    pub snapshots: Vec<Snapshot>,
}

/// One analysed satellite image of the AOI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub image_id: String,
    /// As the server sent it (RFC 3339, UTC).
    pub taken_at: String,
    pub taken_at_ms: i64,
    /// Mean value per target; a target without a value is left out.
    pub means: Vec<(TargetName, f64)>,
}

impl Snapshot {
    #[must_use]
    pub fn mean(&self, target: TargetName) -> Option<f64> {
        self.means
            .iter()
            .find(|(name, _)| *name == target)
            .map(|&(_, value)| value)
    }
}

/// A chart's y-axis; heights are in 0..1.
#[derive(Clone, Debug, PartialEq)]
pub struct ChartAxis {
    /// Classes (bands) rather than a continuous scale.
    pub categorical: bool,
    /// Labels: band centres when categorical, else the colour-bar ticks.
    pub ticks: Vec<AxisTick>,
    /// Lines across the chart: band edges, or the inner ticks.
    pub gridlines: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AxisTick {
    pub y: f64,
    pub label: String,
}

/// "12", "0.5", "1.25".
fn tick_label(value: f64) -> String {
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A snapshot's map layers.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotDetail {
    pub image_id: String,
    /// Percent of the image not covered by cloud, when the source reports it.
    pub visibility: Option<f64>,
    pub layers: Vec<SnapshotLayer>,
}

/// One target's image of a snapshot. Covers the bounding box of the AOI's
/// outline, like the search's RGB image.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotLayer {
    pub target: TargetName,
    pub image_png: Vec<u8>,
    /// Legend for the layer; RGB has none.
    pub colorbar_png: Option<Vec<u8>>,
}

impl AoiOverview {
    /// The y-axis of `target`'s chart, laid out like the layer's colour bar
    /// so a height means the same as a colour on the map:
    ///
    /// - POLLUTION is categorical: one equal band per class P1..P5.
    /// - The others put the colour-bar ticks (`scale`, scaled so the last is
    ///   `vmax`) at equal heights and interpolate between them, as the model's
    ///   `MyBoundsNormalize` does; without a usable scale, 0..vmax
    ///   in even steps.
    #[must_use]
    pub fn axis(&self, target: TargetName) -> ChartAxis {
        if target == TargetName::Pollution {
            let n = f64::from(POLLUTION_CLASSES);
            return ChartAxis {
                categorical: true,
                ticks: (1..=POLLUTION_CLASSES)
                    .map(|class| AxisTick {
                        y: (f64::from(class) - 0.5) / n,
                        label: format!("P{class}"),
                    })
                    .collect(),
                gridlines: (1..POLLUTION_CLASSES).map(|k| f64::from(k) / n).collect(),
            };
        }
        let mut bounds = self.bounds(target);
        // Two ticks alone are hard to read a value from. Even steps leave the
        // heights in `normalize` as they are.
        if let [low, high] = bounds[..] {
            let step = (high - low) / f64::from(PLAIN_SCALE_PARTS);
            bounds = (0..=PLAIN_SCALE_PARTS)
                .map(|i| low + step * f64::from(i))
                .collect();
        }
        let last = (bounds.len() - 1) as f64;
        let ticks: Vec<AxisTick> = bounds
            .iter()
            .enumerate()
            .map(|(i, &bound)| AxisTick {
                y: i as f64 / last,
                label: tick_label(bound),
            })
            .collect();
        let gridlines = ticks[1..ticks.len() - 1].iter().map(|t| t.y).collect();
        ChartAxis {
            categorical: false,
            ticks,
            gridlines,
        }
    }

    /// `value` as a height in 0..1 on [`Self::axis`].
    #[must_use]
    pub fn normalize(&self, target: TargetName, value: f64) -> f64 {
        if target == TargetName::Pollution {
            return ((value - 0.5) / f64::from(POLLUTION_CLASSES)).clamp(0.0, 1.0);
        }
        let bounds = self.bounds(target);
        let last = (bounds.len() - 1) as f64;
        if value <= bounds[0] {
            return 0.0;
        }
        for (i, pair) in bounds.windows(2).enumerate() {
            if value <= pair[1] {
                let within = (value - pair[0]) / (pair[1] - pair[0]);
                return (i as f64 + within) / last;
            }
        }
        1.0
    }

    /// Colour-bar ticks of a continuous target in its units: `scale` scaled
    /// so the last tick is `vmax`; `[0, vmax]` without a usable scale.
    fn bounds(&self, target: TargetName) -> Vec<f64> {
        let vmax = self
            .vmax
            .iter()
            .find(|(name, _)| *name == target)
            .map(|&(_, vmax)| vmax)
            .filter(|vmax| *vmax > 0.0);
        let scale = self
            .scale
            .iter()
            .find(|(name, _)| *name == target)
            .map(|(_, scale)| scale.as_slice())
            .filter(|scale| {
                scale.len() >= 2
                    && scale.windows(2).all(|pair| pair[0] < pair[1])
                    && scale[scale.len() - 1] > 0.0
            });
        match (scale, vmax) {
            (Some(scale), vmax) => {
                let top = scale[scale.len() - 1];
                let vmax = vmax.unwrap_or(top);
                scale.iter().map(|tick| vmax * tick / top).collect()
            }
            (None, vmax) => vec![0.0, vmax.unwrap_or(DEFAULT_VMAX)],
        }
    }

    /// Whether any snapshot has a value for `target`.
    #[must_use]
    pub fn has_series(&self, target: TargetName) -> bool {
        self.snapshots.iter().any(|s| s.mean(target).is_some())
    }

    /// `target`'s chart as points in 0..1 (x by date between the first and
    /// last snapshot, y on [`Self::axis`]), one per snapshot; `None` where a
    /// snapshot has no value.
    #[must_use]
    pub fn chart_points(&self, target: TargetName) -> Vec<Option<(f64, f64)>> {
        let (Some(first), Some(last)) = (self.snapshots.first(), self.snapshots.last()) else {
            return Vec::new();
        };
        let span = (last.taken_at_ms - first.taken_at_ms) as f64;
        self.snapshots
            .iter()
            .map(|snapshot| {
                let value = snapshot.mean(target)?;
                let x = if span > 0.0 {
                    (snapshot.taken_at_ms - first.taken_at_ms) as f64 / span
                } else {
                    0.5
                };
                Some((x, self.normalize(target, value)))
            })
            .collect()
    }

    /// Index of the snapshot nearest to `fraction` (0..1) along the time axis.
    #[must_use]
    pub fn snapshot_at(&self, fraction: f64) -> Option<usize> {
        let first = self.snapshots.first()?.taken_at_ms;
        let last = self.snapshots.last()?.taken_at_ms;
        let at = first as f64 + fraction.clamp(0.0, 1.0) * (last - first) as f64;
        self.snapshots
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                (a.taken_at_ms as f64 - at)
                    .abs()
                    .total_cmp(&(b.taken_at_ms as f64 - at).abs())
            })
            .map(|(index, _)| index)
    }
}

pub use crate::formatting::parse_rfc3339_ms;

/// Client for the AOI analysis endpoints. Cheap to clone.
#[derive(Clone)]
pub struct AoiAnalysisClient {
    api: ApiSession,
    async_http: reqwest::Client,
}

impl AoiAnalysisClient {
    pub(crate) fn new(api: ApiSession) -> Self {
        Self {
            async_http: reqwest::Client::builder()
                .timeout(BACKEND_HTTP_TIMEOUT)
                .build()
                .unwrap_or_default(),
            api,
        }
    }

    /// The AOI's name, `name_url`, colour scales and time series.
    pub fn overview(&self, server_base: &str, aoi_id: &str) -> Result<AoiOverview, ApiError> {
        let aoi = self
            .api
            .call(server_base, &self.async_http, |configuration| {
                let aoi_id = aoi_id.to_owned();
                async move { aoi_handler_api::get_aoi_handler(&configuration, &aoi_id).await }
            })?;
        let series = self
            .api
            .call(server_base, &self.async_http, |configuration| {
                let name_url = aoi.name_url.clone();
                async move {
                    aoi_interactive_map_handler_api::get_aoi_interactive_map_aggregated_results_handler(
                        &configuration,
                        &name_url,
                        None,
                        None,
                    )
                    .await
                }
            })?;
        let mut snapshots: Vec<Snapshot> = series
            .items
            .into_iter()
            .filter_map(|item| {
                Some(Snapshot {
                    image_id: item.aoi_image_id.to_string(),
                    taken_at_ms: parse_rfc3339_ms(&item.aoi_image_datetime)?,
                    taken_at: item.aoi_image_datetime,
                    means: item
                        .results
                        .iter()
                        .filter_map(|r| Some((r.target_name, r.mean_value.flatten()?)))
                        .collect(),
                })
            })
            .collect();
        snapshots.sort_by_key(|s| s.taken_at_ms);
        Ok(AoiOverview {
            aoi_id: aoi_id.to_owned(),
            name: aoi.name,
            name_url: aoi.name_url,
            collection: Some(aoi.image_collection),
            vmax: target_vmax(aoi.options.as_ref()),
            scale: target_scale(aoi.options.as_ref()),
            snapshots,
        })
    }

    /// One snapshot's per-target layers and visibility.
    pub fn snapshot(
        &self,
        server_base: &str,
        name_url: &str,
        image_id: &str,
    ) -> Result<SnapshotDetail, ApiError> {
        let image = self
            .api
            .call(server_base, &self.async_http, |configuration| {
                let (name_url, image_id) = (name_url.to_owned(), image_id.to_owned());
                async move {
                    aoi_interactive_map_handler_api::get_aoi_interactive_map_image_handler(
                        &configuration,
                        &name_url,
                        &image_id,
                    )
                    .await
                }
            })?;
        let layers = image
            .analysis
            .into_iter()
            .filter(|analysis| analysis.success && VIEW_TARGETS.contains(&analysis.target_name))
            .filter_map(|analysis| {
                Some(SnapshotLayer {
                    target: analysis.target_name,
                    image_png: decode_base64_image(analysis.file_base64.flatten()?)?,
                    colorbar_png: analysis
                        .colorbar_base64
                        .flatten()
                        .and_then(decode_base64_image),
                })
            })
            .collect();
        Ok(SnapshotDetail {
            image_id: image_id.to_owned(),
            visibility: visibility(image.metadata.as_ref()),
            layers,
        })
    }
}

/// `vmax` per target from an AOI's `options` (a list of targets).
fn target_vmax(options: Option<&serde_json::Value>) -> Vec<(TargetName, f64)> {
    options
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let name = serde_json::from_value(option.get("name")?.clone()).ok()?;
            Some((name, option.get("vmax")?.as_f64()?))
        })
        .collect()
}

/// Colour-bar ticks per target from an AOI's `options`.
fn target_scale(options: Option<&serde_json::Value>) -> Vec<(TargetName, Vec<f64>)> {
    options
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let name = serde_json::from_value(option.get("name")?.clone()).ok()?;
            let scale = option
                .get("scale")?
                .as_array()?
                .iter()
                .map(serde_json::Value::as_f64)
                .collect::<Option<Vec<f64>>>()?;
            Some((name, scale))
        })
        .collect()
}

/// Clear-sky percent from image metadata, as the web UI computes it:
/// Sentinel `100 - eo:cloud_cover`, Planet `clear_percent`.
fn visibility(metadata: Option<&serde_json::Value>) -> Option<f64> {
    let properties = metadata?.get("properties")?;
    if let Some(cloud) = properties
        .get("eo:cloud_cover")
        .and_then(serde_json::Value::as_f64)
    {
        return Some((100.0 - cloud).clamp(0.0, 100.0));
    }
    properties
        .get("clear_percent")
        .and_then(serde_json::Value::as_f64)
}

/// `SQLite` cache for opened AOIs.
#[derive(Clone)]
pub struct AoiAnalysisCache {
    db: SharedDb,
}

impl AoiAnalysisCache {
    pub(crate) fn new(db: SharedDb) -> Self {
        Self { db }
    }

    pub fn load_overview(&self, aoi_id: &str) -> Result<Option<AoiOverview>> {
        let conn = self.db.lock().expect("aoi cache mutex poisoned");
        let json: Option<String> = conn
            .query_row(
                "SELECT overview_json FROM aoi_overview_cache WHERE aoi_id = ?1",
                params![aoi_id],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|json| serde_json::from_str(&json).context("decode cached AOI overview"))
            .transpose()
    }

    pub fn save_overview(&self, overview: &AoiOverview, now_ms: i64) -> Result<()> {
        let conn = self.db.lock().expect("aoi cache mutex poisoned");
        conn.execute(
            "INSERT INTO aoi_overview_cache (aoi_id, overview_json, fetched_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (aoi_id) DO UPDATE SET
                 overview_json = excluded.overview_json,
                 fetched_at_ms = excluded.fetched_at_ms",
            params![overview.aoi_id, serde_json::to_string(overview)?, now_ms],
        )
        .context("save AOI overview")?;
        Ok(())
    }

    /// Visibility of every cached snapshot of `aoi_id`, by image id.
    pub fn cached_visibility(&self, aoi_id: &str) -> Result<HashMap<String, Option<f64>>> {
        let conn = self.db.lock().expect("aoi cache mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT image_id, visibility FROM aoi_snapshot_cache WHERE aoi_id = ?1")?;
        let rows = stmt.query_map(params![aoi_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn load_snapshot(&self, image_id: &str) -> Result<Option<SnapshotDetail>> {
        let conn = self.db.lock().expect("aoi cache mutex poisoned");
        let Some(visibility) = conn
            .query_row(
                "SELECT visibility FROM aoi_snapshot_cache WHERE image_id = ?1",
                params![image_id],
                |row| row.get::<_, Option<f64>>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(
            "SELECT target, image_png, colorbar_png FROM aoi_snapshot_layer_cache
             WHERE image_id = ?1",
        )?;
        let rows = stmt.query_map(params![image_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })?;
        let mut layers = Vec::new();
        for row in rows {
            let (target, image_png, colorbar_png) = row?;
            let Ok(target) = serde_json::from_value(serde_json::Value::String(target)) else {
                continue;
            };
            layers.push(SnapshotLayer {
                target,
                image_png,
                colorbar_png,
            });
        }
        Ok(Some(SnapshotDetail {
            image_id: image_id.to_owned(),
            visibility,
            layers,
        }))
    }

    pub fn save_snapshot(&self, aoi_id: &str, detail: &SnapshotDetail, now_ms: i64) -> Result<()> {
        let mut conn = self.db.lock().expect("aoi cache mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM aoi_snapshot_cache WHERE image_id = ?1",
            params![detail.image_id],
        )?;
        tx.execute(
            "INSERT INTO aoi_snapshot_cache (image_id, aoi_id, visibility, fetched_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![detail.image_id, aoi_id, detail.visibility, now_ms],
        )?;
        for layer in &detail.layers {
            tx.execute(
                "INSERT INTO aoi_snapshot_layer_cache (image_id, target, image_png, colorbar_png)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    detail.image_id,
                    layer.target.to_string(),
                    layer.image_png,
                    layer.colorbar_png
                ],
            )?;
        }
        tx.commit().context("save AOI snapshot")?;
        Ok(())
    }

    /// Forgets every AOI, e.g. on sign-out.
    pub fn clear(&self) -> Result<()> {
        let conn = self.db.lock().expect("aoi cache mutex poisoned");
        conn.execute_batch(
            "DELETE FROM aoi_snapshot_layer_cache;
             DELETE FROM aoi_snapshot_cache;
             DELETE FROM aoi_overview_cache;",
        )
        .context("clear AOI cache")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AoiAnalysisCache, AoiOverview, Snapshot, SnapshotDetail, SnapshotLayer, parse_rfc3339_ms,
        target_scale, target_vmax, visibility,
    };
    use crate::storage::db;
    use serde_json::json;
    use third_eye_openapi::models::TargetName;

    const DAY_MS: i64 = 86_400_000;

    fn overview(points: &[(i64, f64)]) -> AoiOverview {
        AoiOverview {
            aoi_id: "a1".into(),
            name: "Lumbarda".into(),
            name_url: "lumbarda".into(),
            collection: None,
            vmax: vec![(TargetName::Chl, 12.0), (TargetName::Pollution, 10.0)],
            scale: Vec::new(),
            snapshots: points
                .iter()
                .enumerate()
                .map(|(i, &(day, chl))| Snapshot {
                    image_id: format!("img{i}"),
                    taken_at: String::new(),
                    taken_at_ms: day * DAY_MS,
                    means: vec![(TargetName::Chl, chl), (TargetName::Pollution, 3.0)],
                })
                .collect(),
        }
    }

    #[test]
    fn parses_rfc3339_dates() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2026-07-07T09:48:49Z"),
            Some(1_783_417_729_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-07-07T11:48:49.250+02:00"),
            Some(1_783_417_729_250)
        );
        assert_eq!(parse_rfc3339_ms("07.07.2026"), None);
    }

    #[test]
    fn chart_spaces_snapshots_by_date_on_the_legend_scale() {
        // Days 0, 1 and 10: the third point sits at the far right, not a third
        // of the way along as an evenly spaced chart would put it.
        let points = overview(&[(0, 0.0), (1, 6.0), (10, 24.0)]).chart_points(TargetName::Chl);
        assert_eq!(
            points,
            vec![Some((0.0, 0.0)), Some((0.1, 0.5)), Some((1.0, 1.0))]
        );
        // POLLUTION is on its classes P1..P5 regardless of vmax 10: P3 is the middle band.
        let pollution = overview(&[(0, 0.0)]).chart_points(TargetName::Pollution);
        assert_eq!(pollution, vec![Some((0.5, 0.5))]);
    }

    #[test]
    fn pollution_axis_has_a_band_per_class() {
        let axis = overview(&[(0, 0.0)]).axis(TargetName::Pollution);
        assert!(axis.categorical);
        let labels: Vec<_> = axis.ticks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["P1", "P2", "P3", "P4", "P5"]);
        assert_eq!(axis.ticks[0].y, 0.1);
        assert_eq!(axis.gridlines, vec![0.2, 0.4, 0.6, 0.8]);
    }

    #[test]
    fn continuous_axis_follows_the_colour_bar_ticks() {
        let mut aoi = overview(&[(0, 0.0)]);
        aoi.scale = vec![(TargetName::Chl, vec![0.0, 2.0, 4.0, 6.0, 8.0, 12.0])];
        let axis = aoi.axis(TargetName::Chl);
        let labels: Vec<_> = axis.ticks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["0", "2", "4", "6", "8", "12"]);
        // Ticks are evenly spaced, so 10 sits halfway between 8 and 12.
        let normalize = |v| aoi.normalize(TargetName::Chl, v);
        assert!((normalize(1.0) - 0.1).abs() < 1e-9);
        assert!((normalize(10.0) - 0.9).abs() < 1e-9);
        assert_eq!((normalize(-1.0), normalize(30.0)), (0.0, 1.0));
        // A scale is rescaled to vmax, as the model does.
        aoi.vmax = vec![(TargetName::Chl, 24.0)];
        assert_eq!(aoi.axis(TargetName::Chl).ticks[5].label, "24");
        // An unusable scale falls back to 0..vmax in even steps, each at the
        // height of its value.
        aoi.scale = vec![(TargetName::Chl, vec![0.75, 1.2, 0.5, 1.0])];
        let axis = aoi.axis(TargetName::Chl);
        let labels: Vec<_> = axis.ticks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["0", "6", "12", "18", "24"]);
        assert_eq!(axis.gridlines, vec![0.25, 0.5, 0.75]);
        for tick in &axis.ticks {
            let height = aoi.normalize(TargetName::Chl, tick.label.parse().unwrap());
            assert!((height - tick.y).abs() < 1e-9);
        }
    }

    #[test]
    fn missing_values_leave_gaps_and_default_scale_applies() {
        let mut aoi = overview(&[(0, 1.0), (2, 1.0)]);
        aoi.snapshots[1].means.clear();
        assert_eq!(aoi.chart_points(TargetName::Chl)[1], None);
        let tsm = aoi.axis(TargetName::Tsm);
        let labels: Vec<_> = tsm.ticks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["0", "3", "6", "9", "12"]);
        assert!(!aoi.has_series(TargetName::Tsm));
    }

    #[test]
    fn snapshot_at_finds_the_nearest_date() {
        let aoi = overview(&[(0, 1.0), (1, 1.0), (10, 1.0)]);
        assert_eq!(aoi.snapshot_at(0.0), Some(0));
        assert_eq!(aoi.snapshot_at(0.12), Some(1));
        assert_eq!(aoi.snapshot_at(0.9), Some(2));
    }

    #[test]
    fn reads_vmax_and_visibility_like_the_web() {
        let options = json!([
            {"name": "POLLUTION", "vmax": 10.0, "scale": [0.75, 1.2, 0.5, 1.0]},
            {"name": "CHL", "vmax": 12.0},
            {"name": "BOGUS", "vmax": 1.0}
        ]);
        assert_eq!(
            target_vmax(Some(&options)),
            vec![(TargetName::Pollution, 10.0), (TargetName::Chl, 12.0)]
        );
        assert_eq!(
            target_scale(Some(&options)),
            vec![(TargetName::Pollution, vec![0.75, 1.2, 0.5, 1.0])]
        );
        let sentinel = json!({"properties": {"eo:cloud_cover": 55.0}});
        assert_eq!(visibility(Some(&sentinel)), Some(45.0));
        let planet = json!({"properties": {"clear_percent": 97.0}});
        assert_eq!(visibility(Some(&planet)), Some(97.0));
        assert_eq!(visibility(None), None);
    }

    #[test]
    fn fetches_overview_and_snapshot_from_the_server() {
        use base64::Engine;
        let mut server = mockito::Server::new();
        let store = crate::storage::search::tests::signed_in_store(&mut server);
        let uuid = "00000000-0000-0000-0000-000000000000";
        server
            .mock("GET", "/api/v1/aois/a1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "area": null, "concurrency": uuid, "created_at": "", "id": uuid,
                    "image_collection": "Sentinel2L1c", "last_image_download_at": "",
                    "name": "lumbarda", "name_url": "lumbarda",
                    "options": [{"name": "CHL", "vmax": 12.0}],
                    "show_all_images": false, "source_secret_id": uuid,
                    "storage_secret_id": uuid, "tags": [], "updated_at": "", "user_id": uuid
                })
                .to_string(),
            )
            .create();
        let image_id = "5ec36e37-4421-4ef4-83ae-506aae4257c4";
        server
            .mock(
                "GET",
                "/api/v1/aoi-interactive-maps/lumbarda/aggregated-results",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"search_start": "", "search_end": "", "items": [
                    {"aoi_image_id": image_id, "aoi_image_datetime": "2026-07-07T09:48:49Z",
                     "results": [{"target_name": "CHL", "mean_value": 1.08},
                                 {"target_name": "TSM", "mean_value": null}]}
                ]})
                .to_string(),
            )
            .create();
        let png = base64::engine::general_purpose::STANDARD.encode([7_u8, 8]);
        server
            .mock(
                "GET",
                format!("/api/v1/aoi-interactive-maps/lumbarda/images/{image_id}").as_str(),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": image_id, "image_collection": "Sentinel2L1c",
                    "image_datetime": "2026-07-07T09:48:49Z",
                    "metadata": {"properties": {"eo:cloud_cover": 1.0}},
                    "analysis": [
                        {"id": uuid, "success": true, "target_name": "CHL",
                         "file_base64": png, "colorbar_base64": png},
                        {"id": uuid, "success": false, "target_name": "TSM"},
                        {"id": uuid, "success": true, "target_name": "BURNED", "file_base64": png}
                    ]
                })
                .to_string(),
            )
            .create();

        let aoi = store
            .aoi_analysis()
            .overview(&server.url(), "a1")
            .expect("overview");
        assert_eq!(aoi.name_url, "lumbarda");
        assert_eq!(aoi.vmax, vec![(TargetName::Chl, 12.0)]);
        assert_eq!(aoi.snapshots.len(), 1);
        assert_eq!(aoi.snapshots[0].means, vec![(TargetName::Chl, 1.08)]);

        let detail = store
            .aoi_analysis()
            .snapshot(&server.url(), "lumbarda", image_id)
            .expect("snapshot");
        assert_eq!(detail.visibility, Some(99.0));
        assert_eq!(detail.layers.len(), 1);
        assert_eq!(detail.layers[0].target, TargetName::Chl);
        assert_eq!(detail.layers[0].image_png, vec![7, 8]);
    }

    #[test]
    fn cache_round_trips_overview_and_snapshots() {
        let cache = AoiAnalysisCache::new(db::open_in_memory().unwrap());
        let aoi = overview(&[(0, 1.0), (1, 2.0)]);
        assert_eq!(cache.load_overview("a1").unwrap(), None);
        cache.save_overview(&aoi, 1).unwrap();
        assert_eq!(cache.load_overview("a1").unwrap(), Some(aoi));

        let detail = SnapshotDetail {
            image_id: "img0".into(),
            visibility: Some(99.0),
            layers: vec![
                SnapshotLayer {
                    target: TargetName::Pollution,
                    image_png: vec![1, 2],
                    colorbar_png: Some(vec![3]),
                },
                SnapshotLayer {
                    target: TargetName::Rgb,
                    image_png: vec![4],
                    colorbar_png: None,
                },
            ],
        };
        cache.save_snapshot("a1", &detail, 2).unwrap();
        // Saving again replaces, not duplicates.
        cache.save_snapshot("a1", &detail, 3).unwrap();
        let mut loaded = cache.load_snapshot("img0").unwrap().unwrap();
        loaded.layers.sort_by_key(|l| l.target);
        let mut expected = detail.clone();
        expected.layers.sort_by_key(|l| l.target);
        assert_eq!(loaded, expected);
        assert_eq!(
            cache.cached_visibility("a1").unwrap().get("img0"),
            Some(&Some(99.0))
        );

        cache.clear().unwrap();
        assert_eq!(cache.load_snapshot("img0").unwrap(), None);
        assert_eq!(cache.load_overview("a1").unwrap(), None);
    }
}
