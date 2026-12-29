//! The Map's AOI panel: opened by clicking an AOI, it shows the AOI's
//! snapshots (RGB/POLLUTION/CHL/TSM/CDOM layers on the map) and its time
//! series, like the web UI's interactive AOI page.
//!
//! A worker thread per opened AOI fetches the overview, then every snapshot
//! (newest first) into the `SQLite` cache, and serves the selected snapshot's
//! layers (from the cache when it has them, so the panel works offline).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use jiff::tz::TimeZone;
use slint::{Color, ModelRc, VecModel};
use third_eye_client::formatting::{format_ms_date_in, format_ms_minutes_in};
use third_eye_client::storage::aoi_analysis::{
    AoiAnalysisCache, AoiAnalysisClient, AoiOverview, CHART_TARGETS, SnapshotDetail, VIEW_TARGETS,
    target_label,
};
use third_eye_client::storage::api::ApiError;
use third_eye_openapi::models::{ImageCollection, TargetName};

use crate::map::{RgbaFrame, rgba_frame_to_slint_image};
use crate::{AoiChart, AoiPanelData, AoiSnapshotRow, AoiTick, current_unix_ms, decode_aoi_image};

enum AoiCommand {
    /// Load (cache, else server) and decode the layers of this image.
    Show(String),
}

pub(crate) enum AoiEvent {
    Overview {
        overview: AoiOverview,
        /// From the offline cache; a server answer may follow.
        cached: bool,
    },
    OverviewFailed(ApiError),
    /// Visibility of snapshots now cached, by image id.
    Visibility(HashMap<String, Option<f64>>),
    Layers {
        image_id: String,
        visibility: Option<f64>,
        layers: Vec<(TargetName, RgbaFrame, Option<RgbaFrame>)>,
    },
    SnapshotFailed {
        image_id: String,
        error: String,
    },
}

/// The selected snapshot's layers, decoded.
struct ShownSnapshot {
    image_id: String,
    layers: Vec<(TargetName, slint::Image, Option<slint::Image>)>,
}

/// One opened AOI.
pub(crate) struct OpenAoi {
    pub(crate) aoi_id: String,
    name: String,
    overview: Option<AoiOverview>,
    /// Index into `overview.snapshots`.
    selected: Option<usize>,
    target: TargetName,
    /// Visibility of fetched snapshots; absent while not fetched yet.
    visibility: HashMap<String, Option<f64>>,
    shown: Option<ShownSnapshot>,
    status: String,
    commands: Sender<AoiCommand>,
    events: Receiver<AoiEvent>,
}

impl OpenAoi {
    /// Opens `aoi_id` and starts its worker.
    pub(crate) fn open(
        aoi_id: &str,
        name: &str,
        server_base: String,
        client: AoiAnalysisClient,
        cache: AoiAnalysisCache,
    ) -> Self {
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let id = aoi_id.to_owned();
        thread::spawn(move || {
            run_worker(&id, &server_base, &client, &cache, &command_rx, &event_tx);
        });
        Self {
            aoi_id: aoi_id.to_owned(),
            name: name.to_owned(),
            overview: None,
            selected: None,
            target: TargetName::Rgb,
            visibility: HashMap::new(),
            shown: None,
            status: "Loading analysis...".to_owned(),
            commands,
            events,
        }
    }

    /// Applies worker events. Returns whether the panel changed, and an
    /// error the caller should check for an ended session.
    pub(crate) fn poll(&mut self) -> (bool, Option<ApiError>) {
        let mut changed = false;
        let mut api_error = None;
        while let Ok(event) = self.events.try_recv() {
            changed = true;
            match event {
                AoiEvent::Overview { overview, cached } => self.set_overview(overview, cached),
                AoiEvent::OverviewFailed(err) => {
                    self.status = if self.overview.is_some() {
                        "Server unreachable: showing the saved analysis.".to_owned()
                    } else {
                        format!("Could not load the analysis ({err}).")
                    };
                    api_error = Some(err);
                }
                AoiEvent::Visibility(fetched) => self.visibility.extend(fetched),
                AoiEvent::Layers {
                    image_id,
                    visibility,
                    layers,
                } => {
                    self.visibility.insert(image_id.clone(), visibility);
                    if self.selected_image_id() == Some(image_id.as_str()) {
                        self.shown = Some(ShownSnapshot {
                            image_id,
                            layers: layers
                                .iter()
                                .map(|(target, image, colorbar)| {
                                    (
                                        *target,
                                        rgba_frame_to_slint_image(image),
                                        colorbar.as_ref().map(rgba_frame_to_slint_image),
                                    )
                                })
                                .collect(),
                        });
                        if !self.status.starts_with("Server unreachable") {
                            self.status.clear();
                        }
                    }
                }
                AoiEvent::SnapshotFailed { image_id, error } => {
                    if self.selected_image_id() == Some(image_id.as_str()) {
                        self.status = format!("This snapshot is not available ({error}).");
                    }
                }
            }
        }
        (changed, api_error)
    }

    fn set_overview(&mut self, overview: AoiOverview, cached: bool) {
        // Keep the selected snapshot across a refreshed overview.
        let keep = self.selected_image_id().map(str::to_owned);
        self.name.clone_from(&overview.name);
        self.selected = keep
            .and_then(|id| overview.snapshots.iter().position(|s| s.image_id == id))
            .or_else(|| overview.snapshots.len().checked_sub(1));
        self.status = if overview.snapshots.is_empty() {
            "No analysed images yet.".to_owned()
        } else if cached {
            "Showing the saved analysis, updating...".to_owned()
        } else {
            String::new()
        };
        self.overview = Some(overview);
        self.request_selected();
    }

    fn selected_image_id(&self) -> Option<&str> {
        let overview = self.overview.as_ref()?;
        Some(overview.snapshots.get(self.selected?)?.image_id.as_str())
    }

    fn request_selected(&self) {
        if let Some(id) = self.selected_image_id()
            && self.shown.as_ref().is_none_or(|shown| shown.image_id != id)
        {
            let _ = self.commands.send(AoiCommand::Show(id.to_owned()));
        }
    }

    /// Selects snapshot `index` (into the overview, oldest first).
    pub(crate) fn select(&mut self, index: usize) {
        let count = self.overview.as_ref().map_or(0, |o| o.snapshots.len());
        if index < count {
            self.selected = Some(index);
            self.request_selected();
        }
    }

    /// Selects a row of the snapshot list (newest first).
    pub(crate) fn select_row(&mut self, row: usize) {
        let count = self.overview.as_ref().map_or(0, |o| o.snapshots.len());
        if row < count {
            self.select(count - 1 - row);
        }
    }

    /// One snapshot older (-1) or newer (+1).
    pub(crate) fn step(&mut self, direction: i32) {
        if let Some(selected) = self.selected
            && let Some(index) = selected.checked_add_signed(direction as isize)
        {
            self.select(index);
        }
    }

    /// The snapshot nearest to `fraction` along the charts' time axis.
    pub(crate) fn select_at(&mut self, fraction: f32) {
        if let Some(index) = self
            .overview
            .as_ref()
            .and_then(|o| o.snapshot_at(f64::from(fraction)))
        {
            self.select(index);
        }
    }

    /// Selects view tab `index` of [`Self::view_targets`].
    pub(crate) fn select_target(&mut self, index: usize) {
        if let Some(&target) = self.view_targets().get(index) {
            self.target = target;
        }
    }

    /// Tabs: the shown snapshot's layers, or before it loads, RGB and every
    /// charted target.
    fn view_targets(&self) -> Vec<TargetName> {
        VIEW_TARGETS
            .iter()
            .copied()
            .filter(|target| match &self.shown {
                Some(shown) => shown.layers.iter().any(|(t, _, _)| t == target),
                None => {
                    *target == TargetName::Rgb
                        || self
                            .overview
                            .as_ref()
                            .is_some_and(|o| o.has_series(*target))
                }
            })
            .collect()
    }

    /// The target shown: the chosen one if this snapshot has it, else the
    /// first available.
    fn effective_target(&self) -> Option<TargetName> {
        let targets = self.view_targets();
        targets
            .contains(&self.target)
            .then_some(self.target)
            .or_else(|| targets.first().copied())
    }

    /// The image to draw over the AOI on the map.
    pub(crate) fn map_layer(&self) -> Option<slint::Image> {
        let target = self.effective_target()?;
        let shown = self.shown.as_ref()?;
        shown
            .layers
            .iter()
            .find(|(t, _, _)| *t == target)
            .map(|(_, image, _)| image.clone())
    }

    /// Everything the Slint panel shows.
    pub(crate) fn panel_data(&self) -> AoiPanelData {
        let targets = self.view_targets();
        let target = self.effective_target();
        let target_index = target
            .and_then(|t| targets.iter().position(|x| *x == t))
            .map_or(-1, |i| i as i32);
        let legend = target.zip(self.shown.as_ref()).and_then(|(target, shown)| {
            shown
                .layers
                .iter()
                .find(|(t, _, _)| *t == target)
                .and_then(|(_, _, colorbar)| colorbar.clone())
        });
        let collection = self.overview.as_ref().and_then(|o| o.collection);
        let mut data = AoiPanelData {
            open: true,
            title: self.name.clone().into(),
            status: self.status.clone().into(),
            targets: ModelRc::new(VecModel::from(
                targets
                    .iter()
                    .map(|t| target_label(*t, collection).into())
                    .collect::<Vec<slint::SharedString>>(),
            )),
            target_index,
            has_legend: legend.is_some(),
            legend: legend.unwrap_or_default(),
            ..AoiPanelData::default()
        };
        let Some(overview) = &self.overview else {
            return data;
        };
        let count = overview.snapshots.len();
        // This computer's zone, as the web app shows the viewer's; UTC if
        // the system's zone can't be found.
        let tz = TimeZone::system();
        if let Some(selected) = self.selected {
            let snapshot = &overview.snapshots[selected];
            data.snapshot_label = format!(
                "{}{}",
                snapshot_time(snapshot.taken_at_ms, &tz),
                self.visibility_text(&snapshot.image_id)
                    .map_or_else(String::new, |v| format!(" - {v}"))
            )
            .into();
            data.has_prev = selected > 0;
            data.has_next = selected + 1 < count;
        }
        let rows: Vec<AoiSnapshotRow> = overview
            .snapshots
            .iter()
            .enumerate()
            .rev()
            .map(|(index, snapshot)| AoiSnapshotRow {
                label: snapshot_time(snapshot.taken_at_ms, &tz).into(),
                visibility: self
                    .visibility_text(&snapshot.image_id)
                    .unwrap_or_else(|| "\u{2026}".to_owned())
                    .into(),
                active: Some(index) == self.selected,
            })
            .collect();
        data.snapshots = ModelRc::new(VecModel::from(rows));
        let charts: Vec<AoiChart> = CHART_TARGETS
            .iter()
            .filter(|t| overview.has_series(**t))
            .map(|&t| chart(overview, t, self.selected))
            .collect();
        data.charts = ModelRc::new(VecModel::from(charts));
        if let (Some(first), Some(last)) = (overview.snapshots.first(), overview.snapshots.last()) {
            data.first_date = format_ms_date_in(first.taken_at_ms, &tz).into();
            data.last_date = format_ms_date_in(last.taken_at_ms, &tz).into();
        }
        data.source_note = source_note(overview, self.selected, &tz).into();
        data
    }

    /// "97%" once fetched ("-" when the source reports none); `None` before.
    fn visibility_text(&self, image_id: &str) -> Option<String> {
        self.visibility.get(image_id).map(|visibility| {
            visibility.map_or_else(|| "\u{2013}".to_owned(), |v| format!("{v:.0}%"))
        })
    }
}

/// The chart path's viewbox; its 10:3 ratio must match the plot's size in
/// `aoi_panel.slint` (`AoiPanelMetrics.chart-*`).
const CHART_VIEWBOX: (f64, f64) = (1000.0, 300.0);

/// What the values and pictures are from, below the charts.
fn source_note(overview: &AoiOverview, selected: Option<usize>, tz: &TimeZone) -> String {
    let mut notes = Vec::new();
    if CHART_TARGETS.iter().any(|t| overview.has_series(*t)) {
        notes.push("Estimated from satellite images, not a laboratory measurement.".to_owned());
    }
    let copernicus = matches!(
        overview.collection,
        Some(ImageCollection::Sentinel2L1c | ImageCollection::Sentinel1Grd)
    );
    if copernicus && let Some(snapshot) = selected.and_then(|i| overview.snapshots.get(i)) {
        let taken = format_ms_date_in(snapshot.taken_at_ms, tz);
        let year = taken.split('-').next().unwrap_or_default();
        notes.push(format!(
            "Contains modified Copernicus Sentinel data {year}."
        ));
    }
    notes.join(" ")
}

/// Radius of a measurement's dot, in the chart's viewbox.
const CHART_DOT: f64 = 7.0;

fn chart(overview: &AoiOverview, target: TargetName, selected: Option<usize>) -> AoiChart {
    let points = overview.chart_points(target);
    let mut commands = String::new();
    let mut dots = String::new();
    // The line goes on over snapshots without a value; the dots show which
    // have one.
    for (x, y) in points.iter().flatten() {
        let (x, y) = (x * CHART_VIEWBOX.0, (1.0 - y) * CHART_VIEWBOX.1);
        let pen = if commands.is_empty() { "M" } else { "L" };
        let _ = write!(commands, "{pen}{x:.1} {y:.1} ");
        let (left, across) = (x - CHART_DOT, 2.0 * CHART_DOT);
        let _ = write!(
            dots,
            "M{left:.1} {y:.1} a{CHART_DOT} {CHART_DOT} 0 1 0 {across} 0 \
             a{CHART_DOT} {CHART_DOT} 0 1 0 -{across} 0 Z "
        );
    }
    let axis = overview.axis(target);
    let marker = selected.and_then(|i| points.get(i).copied().flatten());
    let value = selected
        .and_then(|i| overview.snapshots.get(i))
        .and_then(|s| s.mean(target));
    AoiChart {
        title: target_label(target, overview.collection).into(),
        code: target.to_string().into(),
        color: chart_color(target),
        commands: commands.trim_end().to_owned().into(),
        dots: dots.trim_end().to_owned().into(),
        has_marker: marker.is_some(),
        marker_x: marker.map_or(0.0, |(x, _)| x as f32),
        marker_y: marker.map_or(0.0, |(_, y)| y as f32),
        ticks: ModelRc::new(VecModel::from(
            axis.ticks
                .iter()
                .map(|tick| AoiTick {
                    y: tick.y as f32,
                    label: tick.label.clone().into(),
                })
                .collect::<Vec<_>>(),
        )),
        gridlines: ModelRc::new(VecModel::from(
            axis.gridlines.iter().map(|&y| y as f32).collect::<Vec<_>>(),
        )),
        categorical: axis.categorical,
        value_label: value.map_or_else(String::new, |v| format!("{v:.2}")).into(),
    }
}

/// The web UI's series colours.
fn chart_color(target: TargetName) -> Color {
    match target {
        TargetName::Pollution => Color::from_rgb_u8(0xD4, 0x7F, 0xF4),
        TargetName::Chl => Color::from_rgb_u8(0x78, 0xC2, 0xFD),
        TargetName::Tsm => Color::from_rgb_u8(0xFD, 0x4E, 0x78),
        TargetName::Vegetation => Color::from_rgb_u8(0x4C, 0xAF, 0x50),
        _ => Color::from_rgb_u8(0xF5, 0xB8, 0x41),
    }
}

/// "2026-07-07 11:48 CEST" in `tz`.
fn snapshot_time(ms: i64, tz: &TimeZone) -> String {
    format_ms_minutes_in(ms, tz)
}

fn run_worker(
    aoi_id: &str,
    server_base: &str,
    client: &AoiAnalysisClient,
    cache: &AoiAnalysisCache,
    commands: &Receiver<AoiCommand>,
    events: &Sender<AoiEvent>,
) {
    let mut overview = cache.load_overview(aoi_id).ok().flatten();
    if let Some(cached) = &overview {
        let _ = events.send(AoiEvent::Overview {
            overview: cached.clone(),
            cached: true,
        });
    }
    match client.overview(server_base, aoi_id) {
        Ok(fresh) => {
            if let Err(err) = cache.save_overview(&fresh, current_unix_ms()) {
                eprintln!("failed to save the AOI overview: {err:#}");
            }
            overview = Some(fresh.clone());
            let _ = events.send(AoiEvent::Overview {
                overview: fresh,
                cached: false,
            });
        }
        Err(err) => {
            eprintln!("failed to load AOI {aoi_id}: {err}");
            let _ = events.send(AoiEvent::OverviewFailed(err));
        }
    }
    let Some(overview) = overview else {
        return;
    };
    let fetched = cache.cached_visibility(aoi_id).unwrap_or_default();
    // Oldest first, so `pop` prefetches the newest first.
    let mut todo: Vec<String> = overview
        .snapshots
        .iter()
        .map(|s| s.image_id.clone())
        .filter(|id| !fetched.contains_key(id))
        .collect();
    let _ = events.send(AoiEvent::Visibility(fetched));
    let mut prefetching = true;
    loop {
        let command = if todo.is_empty() || !prefetching {
            match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => return, // Panel closed.
            }
        } else {
            match commands.try_recv() {
                Ok(command) => Some(command),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        };
        if let Some(AoiCommand::Show(mut image_id)) = command {
            // Only the latest selection matters.
            while let Ok(AoiCommand::Show(next)) = commands.try_recv() {
                image_id = next;
            }
            let detail = match cache.load_snapshot(&image_id) {
                Ok(Some(detail)) => Ok(detail),
                _ => fetch_snapshot(client, cache, server_base, &overview, &image_id),
            };
            match detail {
                Ok(detail) => {
                    todo.retain(|id| *id != image_id);
                    let _ = events.send(decoded(detail));
                }
                Err(err) => {
                    prefetching = false;
                    let _ = events.send(AoiEvent::SnapshotFailed {
                        image_id,
                        error: err.to_string(),
                    });
                }
            }
            continue;
        }
        if let Some(image_id) = todo.pop() {
            match fetch_snapshot(client, cache, server_base, &overview, &image_id) {
                Ok(detail) => {
                    let _ = events.send(AoiEvent::Visibility(HashMap::from([(
                        image_id,
                        detail.visibility,
                    )])));
                }
                Err(err) => {
                    // Offline or failing: stop until the panel is reopened.
                    eprintln!("failed to fetch AOI snapshot {image_id}: {err}");
                    prefetching = false;
                }
            }
        }
    }
}

fn fetch_snapshot(
    client: &AoiAnalysisClient,
    cache: &AoiAnalysisCache,
    server_base: &str,
    overview: &AoiOverview,
    image_id: &str,
) -> Result<SnapshotDetail, ApiError> {
    let detail = client.snapshot(server_base, &overview.name_url, image_id)?;
    if let Err(err) = cache.save_snapshot(&overview.aoi_id, &detail, current_unix_ms()) {
        eprintln!("failed to save the AOI snapshot: {err:#}");
    }
    Ok(detail)
}

fn decoded(detail: SnapshotDetail) -> AoiEvent {
    AoiEvent::Layers {
        layers: detail
            .layers
            .iter()
            .filter_map(|layer| {
                Some((
                    layer.target,
                    decode_aoi_image(&layer.image_png)?,
                    layer.colorbar_png.as_deref().and_then(decode_aoi_image),
                ))
            })
            .collect(),
        image_id: detail.image_id,
        visibility: detail.visibility,
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiError, ImageCollection, OpenAoi, chart, snapshot_time, source_note};
    use slint::Model;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use third_eye_client::storage::AppStore;
    use third_eye_client::storage::aoi_analysis::{
        AoiOverview, Snapshot, SnapshotDetail, SnapshotLayer,
    };
    use third_eye_openapi::models::TargetName;

    fn open_with(overview: AoiOverview) -> (OpenAoi, mpsc::Receiver<super::AoiCommand>) {
        let (commands, command_rx) = mpsc::channel();
        let (_tx, events) = mpsc::channel();
        let mut aoi = OpenAoi {
            aoi_id: "a1".into(),
            name: String::new(),
            overview: None,
            selected: None,
            target: TargetName::Rgb,
            visibility: std::collections::HashMap::new(),
            shown: None,
            status: String::new(),
            commands,
            events,
        };
        aoi.set_overview(overview, false);
        (aoi, command_rx)
    }

    fn overview(days: &[i64]) -> AoiOverview {
        AoiOverview {
            aoi_id: "a1".into(),
            name: "lumbarda".into(),
            name_url: "lumbarda".into(),
            collection: Some(ImageCollection::Sentinel2L1c),
            vmax: vec![(TargetName::Chl, 12.0)],
            scale: Vec::new(),
            snapshots: days
                .iter()
                .map(|&day| Snapshot {
                    image_id: format!("d{day}"),
                    taken_at: String::new(),
                    taken_at_ms: day * 86_400_000,
                    means: vec![(TargetName::Chl, 6.0)],
                })
                .collect(),
        }
    }

    #[test]
    fn opens_on_the_newest_snapshot_and_steps_through_them() {
        let (mut aoi, commands) = open_with(overview(&[0, 1, 5]));
        assert_eq!(aoi.selected, Some(2));
        assert!(matches!(commands.try_recv(), Ok(super::AoiCommand::Show(id)) if id == "d5"));
        aoi.step(1);
        assert_eq!(aoi.selected, Some(2), "no newer snapshot");
        aoi.step(-1);
        assert_eq!(aoi.selected, Some(1));
        // Row 0 of the list is the newest.
        aoi.select_row(0);
        assert_eq!(aoi.selected, Some(2));
        aoi.select_at(0.0);
        assert_eq!(aoi.selected, Some(0));
    }

    #[test]
    fn a_refreshed_overview_keeps_the_selection() {
        let (mut aoi, _commands) = open_with(overview(&[0, 1, 5]));
        aoi.select(0);
        aoi.set_overview(overview(&[0, 1, 5, 9]), false);
        assert_eq!(aoi.selected, Some(0));
    }

    #[test]
    fn chart_path_goes_on_over_gaps_and_marks_the_selection() {
        let mut data = overview(&[0, 5, 10]);
        data.snapshots[1].means.clear();
        let chart = chart(&data, TargetName::Chl, Some(2));
        assert_eq!(chart.commands.as_str(), "M0.0 150.0 L1000.0 150.0");
        assert_eq!(chart.dots.matches('M').count(), 2, "one per measurement");
        assert_eq!(
            (chart.title.as_str(), chart.code.as_str()),
            ("Algae", "CHL")
        );
        assert!(chart.has_marker);
        assert!((chart.marker_x - 1.0).abs() < 1e-6 && (chart.marker_y - 0.5).abs() < 1e-6);
        assert_eq!(chart.value_label.as_str(), "6.00");
        let labels: Vec<String> = slint::Model::iter(&chart.ticks)
            .map(|t| t.label.to_string())
            .collect();
        assert_eq!(labels, ["0", "3", "6", "9", "12"]);
        assert!(!chart.categorical);
    }

    #[test]
    fn the_note_names_copernicus_for_its_satellites_only() {
        let utc = jiff::tz::TimeZone::UTC;
        let mut data = overview(&[0]);
        let note = source_note(&data, Some(0), &utc);
        assert!(note.starts_with("Estimated") && note.ends_with("Sentinel data 1970."));
        data.collection = Some(ImageCollection::PlanetAnalytic8bSrUdm2);
        assert!(!source_note(&data, Some(0), &utc).contains("Copernicus"));
    }

    #[test]
    fn a_radar_picture_is_not_called_a_photo() {
        let mut data = overview(&[0]);
        data.collection = Some(ImageCollection::Sentinel1Grd);
        let (aoi, _commands) = open_with(data);
        let first = slint::Model::row_data(&aoi.panel_data().targets, 0);
        assert_eq!(first.as_deref(), Some("Radar"));
    }

    fn detail(image_id: &str, visibility: Option<f64>) -> SnapshotDetail {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(2, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let layer = |target, legend| SnapshotLayer {
            target,
            image_png: png.get_ref().clone(),
            colorbar_png: legend,
        };
        SnapshotDetail {
            image_id: image_id.into(),
            visibility,
            layers: vec![
                layer(TargetName::Rgb, None),
                layer(TargetName::Chl, Some(png.get_ref().clone())),
                SnapshotLayer {
                    image_png: b"damaged".to_vec(),
                    ..layer(TargetName::Tsm, None)
                },
            ],
        }
    }

    /// Polls until `done`, and returns the errors reported meanwhile.
    fn poll_until(aoi: &mut OpenAoi, done: impl Fn(&OpenAoi) -> bool) -> Vec<ApiError> {
        let start = Instant::now();
        let mut errors = Vec::new();
        while !done(aoi) {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", aoi.status);
            errors.extend(aoi.poll().1);
            std::thread::sleep(Duration::from_millis(5));
        }
        errors
    }

    fn open_from(store: &AppStore, server: &str) -> OpenAoi {
        OpenAoi::open(
            "a1",
            "Bay",
            server.into(),
            store.aoi_analysis().clone(),
            store.aoi_cache().clone(),
        )
    }

    #[test]
    fn saved_snapshots_are_shown_without_the_server() {
        let store = AppStore::open_in_memory().unwrap();
        let cache = store.aoi_cache();
        cache.save_overview(&overview(&[0, 1, 5]), 1).unwrap();
        cache
            .save_snapshot("a1", &detail("d5", Some(97.4)), 1)
            .unwrap();
        cache.save_snapshot("a1", &detail("d1", None), 1).unwrap();

        let mut aoi = open_from(&store, "http://127.0.0.1:1");
        assert_eq!(aoi.panel_data().title, "Bay");
        let mut errors = poll_until(&mut aoi, |aoi| aoi.shown.is_some());
        errors.extend(poll_until(&mut aoi, |aoi| {
            aoi.status.starts_with("Server unreachable")
        }));
        assert_eq!(errors.len(), 1);

        // The newest, with the two layers that can be read
        let panel = aoi.panel_data();
        assert_eq!(panel.title, "lumbarda");
        assert!(panel.snapshot_label.ends_with("- 97%"));
        assert!(panel.has_prev && !panel.has_next && !panel.has_legend);
        assert_eq!(panel.targets.iter().collect::<Vec<_>>(), ["Photo", "Algae"]);
        assert_eq!(aoi.map_layer().unwrap().size().width, 2);
        let shown: Vec<_> = panel.snapshots.iter().map(|row| row.visibility).collect();
        assert_eq!(shown, ["97%", "\u{2013}", "\u{2026}"]);
        aoi.select_target(1);
        assert!(aoi.panel_data().has_legend);

        aoi.step(-1);
        poll_until(&mut aoi, |aoi| {
            aoi.shown
                .as_ref()
                .is_some_and(|shown| shown.image_id == "d1")
        });
        // Nothing saved of the oldest
        aoi.step(-1);
        poll_until(&mut aoi, |aoi| aoi.status.contains("not available"));
    }

    #[test]
    fn says_when_nothing_is_saved_and_the_server_does_not_answer() {
        let store = AppStore::open_in_memory().unwrap();
        let mut aoi = open_from(&store, "http://127.0.0.1:1");
        let errors = poll_until(&mut aoi, |aoi| aoi.status.starts_with("Could not load"));
        assert_eq!(errors.len(), 1);
        let panel = aoi.panel_data();
        assert!(panel.open && panel.snapshots.row_count() == 0);
        assert!(aoi.map_layer().is_none());
    }

    #[test]
    fn an_aoi_without_images_says_so() {
        let (aoi, commands) = open_with(overview(&[]));
        assert_eq!(aoi.status, "No analysed images yet.");
        assert!(commands.try_recv().is_err());
        assert_eq!(aoi.panel_data().charts.row_count(), 0);
    }

    #[test]
    fn formats_snapshot_times_in_utc() {
        assert_eq!(
            snapshot_time(1_783_417_729_000, &jiff::tz::TimeZone::UTC),
            "2026-07-07 09:48 UTC"
        );
    }
}
