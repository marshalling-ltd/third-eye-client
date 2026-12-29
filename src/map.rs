use std::collections::{BTreeMap, BTreeSet};
use std::f64::consts::PI;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_core_location::{CLAuthorizationStatus, CLLocationManager, kCLLocationAccuracyBest};
use reqwest::blocking::Client;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use third_eye_client::storage::tile_cache::TileCacheStore;

pub const DEFAULT_ZOOM: u32 = 14;
pub const MIN_ZOOM: u32 = 3;
pub const MAX_ZOOM: u32 = 19;
pub const MAP_IMAGE_SIZE_PX: u32 = 768;
const MAP_TILE_SIZE_PX: isize = 256;
const MAP_TILE_CACHE_MARGIN: isize = 8;
/// Slint lengths are `f32`, which only has ~24 bits of precision. At zoom 19
/// the world is 2^27 px wide, so absolute world coordinates get rounded to
/// 8-16 px steps and tiles visibly misalign. Everything handed to Slint is
/// therefore expressed relative to a local origin that is re-chosen (rebased)
/// so the local viewport offset stays between these bounds, where `f32` is
/// accurate to well below a pixel.
const VIEW_ORIGIN_MARGIN_PX: f64 = 65_536.0;
const VIEW_ORIGIN_REBASE_LOW_PX: f64 = 16_384.0;
const VIEW_ORIGIN_REBASE_HIGH_PX: f64 = 262_144.0;
pub const DEFAULT_OSM_TILE_USER_AGENT: &str =
    "third-eye-client/0.1 (desktop map viewer; set contact URL/email for production use)";

// ---------------------------------------------------------------------------
// Shared frame type
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn rgba_frame_to_slint_image(frame: &RgbaFrame) -> Image {
    let shared_buffer =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&frame.rgba, frame.width, frame.height);
    Image::from_rgba8(shared_buffer)
}

// ---------------------------------------------------------------------------
// Map state
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct MapState {
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub zoom: u32,
    pub status: String,
    #[cfg(target_os = "macos")]
    pub(crate) corelocation_manager: Option<Retained<CLLocationManager>>,
    #[cfg(target_os = "macos")]
    pub(crate) corelocation_permission_requested: bool,
}

// ---------------------------------------------------------------------------
// Tile coordinates & loading
// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
struct TileCoordinate {
    z: u32,
    x: isize,
    y: isize,
}

struct TileLoadResult {
    coord: TileCoordinate,
    /// Style the frame was rendered in; results from before a theme switch
    /// are dropped.
    style: TileStyle,
    frame: Option<RgbaFrame>,
    error: Option<String>,
}

/// How OSM tiles are coloured, following the app's Appearance setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TileStyle {
    /// Navy brand restyle (see `recolor_tile_dark`).
    #[default]
    Dark,
    /// Standard OSM colours with slightly lighter water, for bright sunlight.
    Light,
}

impl TileStyle {
    fn apply(self, rgba: &mut [u8]) {
        match self {
            Self::Dark => recolor_tile_dark(rgba),
            Self::Light => lighten_tile_water(rgba),
        }
    }
}

/// Data for a single visible tile, ready for the UI layer to convert into a
/// Slint model element.
pub struct TileRenderData {
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub image: Image,
}

// ---------------------------------------------------------------------------
// MapTilesState
// ---------------------------------------------------------------------------

pub struct MapTilesState {
    client: Client,
    loaded_tiles: BTreeMap<TileCoordinate, Image>,
    loading_tiles: BTreeSet<TileCoordinate>,
    tile_cache: BTreeMap<TileCoordinate, Image>,
    pub fallback_zoom: Option<u32>,
    tile_result_tx: mpsc::Sender<TileLoadResult>,
    tile_result_rx: Receiver<TileLoadResult>,
    visible_width: f64,
    visible_height: f64,
    offset_x: f64,
    offset_y: f64,
    /// World-pixel origin of the coordinate space handed to Slint (see
    /// `VIEW_ORIGIN_MARGIN_PX`). Always a multiple of the tile size.
    origin_x: f64,
    origin_y: f64,
    /// Persistent disk tile cache (SQLite-backed). `None` when tile saving is
    /// disabled.
    disk_cache: Option<TileCacheStore>,
    /// Maximum bytes allowed for the disk tile cache.
    disk_cache_max_bytes: u64,
    style: TileStyle,
}

impl MapTilesState {
    pub fn new() -> Self {
        let (tile_result_tx, tile_result_rx) = mpsc::channel();
        Self {
            client: Client::new(),
            loaded_tiles: BTreeMap::new(),
            loading_tiles: BTreeSet::new(),
            tile_cache: BTreeMap::new(),
            fallback_zoom: None,
            tile_result_tx,
            tile_result_rx,
            visible_width: f64::from(MAP_IMAGE_SIZE_PX),
            visible_height: f64::from(MAP_IMAGE_SIZE_PX),
            offset_x: 0.0,
            offset_y: 0.0,
            origin_x: 0.0,
            origin_y: 0.0,
            disk_cache: None,
            disk_cache_max_bytes: 0,
            style: TileStyle::default(),
        }
    }

    /// Switches tile colouring. Decoded tiles are dropped so they reload in
    /// the new style (from the disk cache when enabled); the caller should
    /// request visible tiles again afterwards.
    pub fn set_style(&mut self, style: TileStyle) {
        if self.style == style {
            return;
        }
        self.style = style;
        self.loaded_tiles.clear();
        self.loading_tiles.clear();
        self.tile_cache.clear();
    }

    /// Configures the persistent disk tile cache. Pass `None` to disable.
    pub fn set_disk_cache(&mut self, store: Option<TileCacheStore>, max_bytes: u64) {
        self.disk_cache = store;
        self.disk_cache_max_bytes = max_bytes;
    }

    pub fn world_size_px(zoom_level: u32) -> f64 {
        (MAP_TILE_SIZE_PX as f64) * f64::exp2(f64::from(zoom_level))
    }

    fn clamp_offset_to_world(&mut self, zoom_level: u32) {
        let world_size = Self::world_size_px(zoom_level);
        let min_x = (world_size - self.visible_width).min(0.0);
        let max_x = (world_size - self.visible_width).max(0.0);
        let min_y = (world_size - self.visible_height).min(0.0);
        let max_y = (world_size - self.visible_height).max(0.0);
        self.offset_x = self.offset_x.clamp(min_x, max_x);
        self.offset_y = self.offset_y.clamp(min_y, max_y);
        self.rebase_view_origin(false);
    }

    /// Re-chooses the local origin when the viewport drifts outside the
    /// precise band (or always when `force`, e.g. after a zoom change). Only
    /// rebasing near the band edges keeps the origin stable during a drag, so
    /// the Flickable's in-progress gesture is not disturbed.
    fn rebase_view_origin(&mut self, force: bool) {
        fn pick(offset: f64, origin: f64, force: bool) -> f64 {
            let local = offset - origin;
            if !force && (VIEW_ORIGIN_REBASE_LOW_PX..=VIEW_ORIGIN_REBASE_HIGH_PX).contains(&local) {
                return origin;
            }
            let tile = MAP_TILE_SIZE_PX as f64;
            (((offset - VIEW_ORIGIN_MARGIN_PX) / tile).floor() * tile).max(0.0)
        }
        self.origin_x = pick(self.offset_x, self.origin_x, force);
        self.origin_y = pick(self.offset_y, self.origin_y, force);
    }

    /// World-pixel origin of the local (Slint) coordinate space. Anything
    /// placed with [`Self::world_to_view`] must be re-placed when it changes.
    pub fn origin(&self) -> (f64, f64) {
        (self.origin_x, self.origin_y)
    }

    /// Converts absolute world pixels into the local (Slint) coordinate space.
    pub fn world_to_view(&self, x: f64, y: f64) -> (f32, f32) {
        ((x - self.origin_x) as f32, (y - self.origin_y) as f32)
    }

    /// Projects a lat/lon into the local (Slint) coordinate space.
    pub fn lat_lon_to_view_px(&self, lat: f64, lon: f64, zoom_level: u32) -> (f32, f32) {
        let (x, y) = lat_lon_to_world_px_f64(lat, lon, zoom_level);
        self.world_to_view(x, y)
    }

    /// Inverse of [`Self::lat_lon_to_view_px`]; a point beyond the edge of the
    /// world lands on the edge.
    pub fn view_px_to_lat_lon(&self, x: f32, y: f32, zoom_level: u32) -> (f64, f64) {
        let world_size = Self::world_size_px(zoom_level);
        world_px_to_lat_lon(
            (f64::from(x) + self.origin_x).clamp(0.0, world_size),
            (f64::from(y) + self.origin_y).clamp(0.0, world_size),
            zoom_level,
        )
    }

    /// Size of the visible map area, in pixels.
    pub fn visible_size(&self) -> (f64, f64) {
        (self.visible_width, self.visible_height)
    }

    /// Absolute viewport offset in world pixels.
    pub fn offset(&self) -> (f64, f64) {
        (self.offset_x, self.offset_y)
    }

    /// Slint `content-x/y` for an absolute world offset, in the current local
    /// coordinate space.
    pub fn viewport_for_offset(&self, offset: (f64, f64)) -> (f32, f32) {
        let (x, y) = self.world_to_view(offset.0, offset.1);
        (-x, -y)
    }

    pub fn update_visible_size(&mut self, width: f64, height: f64, zoom_level: u32) -> bool {
        let width = width.clamp(32.0, 4096.0);
        let height = height.clamp(32.0, 4096.0);
        let changed = (self.visible_width - width).abs() > f64::EPSILON
            || (self.visible_height - height).abs() > f64::EPSILON;
        if changed {
            self.visible_width = width;
            self.visible_height = height;
            self.clamp_offset_to_world(zoom_level);
        }
        changed
    }

    pub fn center_on_location(&mut self, lat: f64, lon: f64, zoom_level: u32) {
        let world_size = Self::world_size_px(zoom_level);
        let x_world = ((lon + 180.0) / 360.0) * world_size;
        let lat_rad = lat.to_radians();
        let y_world =
            ((1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / PI) / 2.0) * world_size;
        self.offset_x = x_world - (self.visible_width / 2.0);
        self.offset_y = y_world - (self.visible_height / 2.0);
        self.clamp_offset_to_world(zoom_level);
    }

    pub fn set_offset_from_viewport(&mut self, viewport_x: f64, viewport_y: f64, zoom_level: u32) {
        self.offset_x = self.origin_x - viewport_x;
        self.offset_y = self.origin_y - viewport_y;
        self.clamp_offset_to_world(zoom_level);
    }

    pub fn set_zoom_level(&mut self, current_zoom: u32, new_zoom: u32, focus_x: f64, focus_y: f64) {
        if current_zoom == new_zoom {
            return;
        }
        let old_world_size = Self::world_size_px(current_zoom);
        let new_world_size = Self::world_size_px(new_zoom);
        let focus_x = focus_x.clamp(0.0, self.visible_width);
        let focus_y = focus_y.clamp(0.0, self.visible_height);
        let old_anchor_x = (self.offset_x + focus_x).clamp(0.0, old_world_size);
        let old_anchor_y = (self.offset_y + focus_y).clamp(0.0, old_world_size);
        let anchor_u = if old_world_size > 0.0 {
            old_anchor_x / old_world_size
        } else {
            0.5
        };
        let anchor_v = if old_world_size > 0.0 {
            old_anchor_y / old_world_size
        } else {
            0.5
        };
        self.offset_x = anchor_u * new_world_size - focus_x;
        self.offset_y = anchor_v * new_world_size - focus_y;
        self.loading_tiles.clear();
        self.fallback_zoom = Some(current_zoom);
        self.clamp_offset_to_world(new_zoom);
        self.rebase_view_origin(true);
    }

    pub fn zoom_focus_center(&self) -> (f64, f64) {
        (self.visible_width / 2.0, self.visible_height / 2.0)
    }

    pub fn center_lat_lon(&self, zoom_level: u32) -> Option<(f64, f64)> {
        let world_size = Self::world_size_px(zoom_level);
        if world_size <= 0.0 {
            return None;
        }
        let x_world = (self.offset_x + (self.visible_width / 2.0)).clamp(0.0, world_size);
        let y_world = (self.offset_y + (self.visible_height / 2.0)).clamp(0.0, world_size);
        let lon = (x_world / world_size) * 360.0 - 180.0;
        let n = PI - (2.0 * PI * y_world / world_size);
        let lat = n.sinh().atan().to_degrees();
        Some((lat, lon))
    }

    /// The visible map area as a circle `(center_lat, center_lon, radius_m)`
    /// that fully contains the viewport rectangle (radius is the distance from
    /// the center to a corner).
    pub fn view_circle(&self, zoom_level: u32) -> Option<(f64, f64, f64)> {
        let (lat, lon) = self.center_lat_lon(zoom_level)?;
        let half_diagonal_px = self.visible_width.hypot(self.visible_height) / 2.0;
        let radius_m = half_diagonal_px * meters_per_pixel(lat, Self::world_size_px(zoom_level));
        Some((lat, lon, radius_m))
    }

    pub fn viewport_for_slint(&self, zoom_level: u32) -> (f32, f32, f32, f32) {
        let world_size = Self::world_size_px(zoom_level);
        let (vp_x, vp_y) = self.viewport_for_offset((self.offset_x, self.offset_y));
        (
            vp_x,
            vp_y,
            (world_size - self.origin_x) as f32,
            (world_size - self.origin_y) as f32,
        )
    }

    fn visible_tile_bounds(
        &self,
        current_zoom: u32,
        target_zoom: u32,
    ) -> (isize, isize, isize, isize, isize) {
        let scale = f64::exp2(f64::from(target_zoom as i32 - current_zoom as i32));
        let world_tiles = 1_isize << target_zoom;
        let offset_x = self.offset_x * scale;
        let offset_y = self.offset_y * scale;
        let visible_width = self.visible_width * scale;
        let visible_height = self.visible_height * scale;
        let min_x = (offset_x / MAP_TILE_SIZE_PX as f64).floor() as isize;
        let min_y = (offset_y / MAP_TILE_SIZE_PX as f64).floor() as isize;
        let max_x = (((offset_x + visible_width) / MAP_TILE_SIZE_PX as f64).ceil() as isize + 1)
            .min(world_tiles);
        let max_y = (((offset_y + visible_height) / MAP_TILE_SIZE_PX as f64).ceil() as isize + 1)
            .min(world_tiles);
        (min_x, min_y, max_x, max_y, world_tiles)
    }

    fn coord_in_bounds(
        coord: &TileCoordinate,
        min_x: isize,
        min_y: isize,
        max_x: isize,
        max_y: isize,
        world_tiles: isize,
    ) -> bool {
        coord.x >= 0
            && coord.x < world_tiles
            && coord.y >= 0
            && coord.y < world_tiles
            && coord.x > min_x - MAP_TILE_CACHE_MARGIN
            && coord.x < max_x + MAP_TILE_CACHE_MARGIN
            && coord.y > min_y - MAP_TILE_CACHE_MARGIN
            && coord.y < max_y + MAP_TILE_CACHE_MARGIN
    }

    pub fn request_visible_tiles(&mut self, zoom_level: u32, user_agent: &str) {
        const MAX_TILE_CACHE: usize = 500;
        if self.tile_cache.len() > MAX_TILE_CACHE {
            self.tile_cache
                .retain(|c, _| (c.z as i32 - zoom_level as i32).unsigned_abs() <= 2);
        }
        let (min_x, min_y, max_x, max_y, world_tiles) =
            self.visible_tile_bounds(zoom_level, zoom_level);
        let fallback_bounds = self.fallback_zoom.map(|fallback_zoom| {
            let (fmin_x, fmin_y, fmax_x, fmax_y, fworld_tiles) =
                self.visible_tile_bounds(zoom_level, fallback_zoom);
            (fallback_zoom, fmin_x, fmin_y, fmax_x, fmax_y, fworld_tiles)
        });
        let keep = |coord: &TileCoordinate| {
            if coord.z == zoom_level {
                Self::coord_in_bounds(coord, min_x, min_y, max_x, max_y, world_tiles)
            } else if let Some((fallback_zoom, fmin_x, fmin_y, fmax_x, fmax_y, fworld_tiles)) =
                fallback_bounds
            {
                coord.z == fallback_zoom
                    && Self::coord_in_bounds(coord, fmin_x, fmin_y, fmax_x, fmax_y, fworld_tiles)
            } else {
                false
            }
        };
        self.loaded_tiles.retain(|coord, _| keep(coord));
        self.loading_tiles.retain(keep);

        let user_agent = if user_agent.trim().is_empty() {
            DEFAULT_OSM_TILE_USER_AGENT.to_owned()
        } else {
            user_agent.trim().to_owned()
        };
        for x in min_x..max_x {
            for y in min_y..max_y {
                if !(0..world_tiles).contains(&x) || !(0..world_tiles).contains(&y) {
                    continue;
                }
                let coord = TileCoordinate {
                    z: zoom_level,
                    x,
                    y,
                };
                if self.loaded_tiles.contains_key(&coord) || self.loading_tiles.contains(&coord) {
                    continue;
                }
                if let Some(cached) = self.tile_cache.get(&coord).cloned() {
                    self.loaded_tiles.insert(coord, cached);
                    continue;
                }
                self.loading_tiles.insert(coord);
                let client = self.client.clone();
                let tx = self.tile_result_tx.clone();
                let user_agent = user_agent.clone();
                let tx_for_thread = tx.clone();
                let disk_cache = self.disk_cache.clone();
                let disk_cache_max_bytes = self.disk_cache_max_bytes;
                let style = self.style;
                let spawn_result = thread::Builder::new()
                    .name(format!("osm-tile-{}-{}-{}", coord.z, coord.x, coord.y))
                    .spawn(move || {
                        let loaded = load_osm_tile_cached(
                            client,
                            coord,
                            &user_agent,
                            disk_cache.as_ref(),
                            disk_cache_max_bytes,
                        );
                        let _ = tx_for_thread.send(tile_load_outcome(coord, style, loaded));
                    });
                if let Err(err) = spawn_result {
                    self.loading_tiles.remove(&coord);
                    let _ = tx.send(TileLoadResult {
                        coord,
                        style,
                        frame: None,
                        error: Some(format!(
                            "Failed spawning tile loader z{} x{} y{}: {err}",
                            coord.z, coord.x, coord.y
                        )),
                    });
                }
            }
        }
    }

    /// While `gliding` into the level, the tiles of the one before are kept:
    /// they fill what the new ones don't cover yet.
    pub fn poll_loaded_tiles(&mut self, zoom_level: u32, gliding: bool) -> (bool, Option<String>) {
        let mut changed = false;
        let mut latest_error = None;
        while let Ok(result) = self.tile_result_rx.try_recv() {
            if result.style != self.style {
                // Loaded before a theme switch; a fresh request is (or will
                // be) in flight for the new style.
                continue;
            }
            self.loading_tiles.remove(&result.coord);
            if let Some(frame) = result.frame {
                let image = rgba_frame_to_slint_image(&frame);
                self.tile_cache.insert(result.coord, image.clone());
                if result.coord.z == zoom_level {
                    self.loaded_tiles.insert(result.coord, image);
                    changed = true;
                }
            } else if result.coord.z == zoom_level
                && let Some(error) = result.error
            {
                latest_error = Some(error);
            }
        }
        if let Some(fallback_zoom) = self.fallback_zoom {
            if fallback_zoom == zoom_level {
                self.fallback_zoom = None;
            } else {
                let current_loaded_count = self
                    .loaded_tiles
                    .keys()
                    .filter(|coord| coord.z == zoom_level)
                    .count();
                if current_loaded_count >= 8 && !gliding {
                    self.fallback_zoom = None;
                    changed = true;
                    self.loaded_tiles.retain(|coord, _| coord.z == zoom_level);
                    self.loading_tiles.retain(|coord| coord.z == zoom_level);
                }
            }
        }
        (changed, latest_error)
    }

    /// Returns visible tile data for UI rendering. The caller wraps this into
    /// the Slint `MapTile` model.
    pub fn visible_tiles(&self, render_zoom: u32) -> Vec<TileRenderData> {
        self.loaded_tiles
            .iter()
            .filter(|(coord, _)| {
                coord.z == render_zoom
                    || self
                        .fallback_zoom
                        .is_some_and(|fallback_zoom| coord.z == fallback_zoom)
            })
            .map(|(coord, image)| {
                let scale = f64::exp2(f64::from(render_zoom as i32 - coord.z as i32));
                let size = MAP_TILE_SIZE_PX as f64 * scale;
                let (x, y) = self.world_to_view(coord.x as f64 * size, coord.y as f64 * size);
                TileRenderData {
                    x,
                    y,
                    size: size as f32,
                    image: image.clone(),
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Viewport animation
// ---------------------------------------------------------------------------

pub struct ViewportAnimation {
    pub start_vp_x: f32,
    pub start_vp_y: f32,
    pub target_vp_x: f32,
    pub target_vp_y: f32,
    pub elapsed_ms: f64,
    pub duration_ms: f64,
}

/// How long a change of zoom level takes to glide in.
const ZOOM_GLIDE_MS: f32 = 180.0;

/// The glide into a new zoom level: the map is drawn at a scale that starts
/// where it looks as it did, and ends at 1.
pub struct ZoomAnimation {
    zoom: u32,
    start_scale: f32,
    /// The point of the view that stays in place.
    pub focus: (f32, f32),
    started: Instant,
}

impl ZoomAnimation {
    /// `scale` is the one the map is drawn at now.
    pub fn new(scale: f32, from: u32, to: u32, focus: (f32, f32), now: Instant) -> Self {
        Self {
            zoom: to,
            start_scale: scale * f32::exp2(from as f32 - to as f32),
            focus,
            started: now,
        }
    }

    /// The scale to draw `zoom` at. `None` when done, or when the map has
    /// since gone to another level.
    pub fn scale(&self, zoom: u32, now: Instant) -> Option<f32> {
        let elapsed = now.duration_since(self.started).as_secs_f32() * 1000.0 / ZOOM_GLIDE_MS;
        (zoom == self.zoom && elapsed < 1.0).then(|| {
            let t = ease_out_cubic(f64::from(elapsed)) as f32;
            // Even in levels, not in pixels
            self.start_scale.powf(1.0 - t)
        })
    }
}

/// Ground resolution (meters per screen pixel) at `lat` for a Web Mercator
/// world that is `world_size_px` pixels wide.
fn meters_per_pixel(lat: f64, world_size_px: f64) -> f64 {
    2.0 * PI * 6_378_137.0 * lat.to_radians().cos() / world_size_px
}

pub use third_eye_client::storage::nearby_cache::haversine_m;

pub fn ease_out_cubic(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

// ---------------------------------------------------------------------------
// Scale bar & coordinate helpers
// ---------------------------------------------------------------------------

pub fn compute_scale_bar(zoom: u32, lat: f64) -> (f32, String) {
    const BAR_PX: f32 = 100.0;
    let lat_rad = lat.to_radians();
    let meters_per_pixel = 156543.03392 * lat_rad.cos() / f64::exp2(f64::from(zoom));
    let exact_meters = f64::from(BAR_PX) * meters_per_pixel;

    const NICE_DISTANCES: &[f64] = &[
        1.0,
        2.0,
        5.0,
        10.0,
        20.0,
        50.0,
        100.0,
        200.0,
        500.0,
        1_000.0,
        2_000.0,
        5_000.0,
        10_000.0,
        20_000.0,
        50_000.0,
        100_000.0,
        200_000.0,
        500_000.0,
        1_000_000.0,
        2_000_000.0,
    ];

    let scale_meters = NICE_DISTANCES
        .iter()
        .copied()
        .min_by(|a, b| {
            (a - exact_meters)
                .abs()
                .partial_cmp(&(b - exact_meters).abs())
                .unwrap()
        })
        .unwrap_or(100.0);

    let label = if scale_meters >= 1000.0 {
        format!("{} km", (scale_meters / 1000.0) as u32)
    } else {
        format!("{} m", scale_meters as u32)
    };
    (BAR_PX, label)
}

#[cfg(test)]
pub fn lat_lon_to_world_px(lat: f64, lon: f64, zoom_level: u32) -> (f32, f32) {
    let (x, y) = lat_lon_to_world_px_f64(lat, lon, zoom_level);
    (x as f32, y as f32)
}

/// Free space, in pixels, kept around the fitted points on each side so pins
/// at the edge stay visible.
const FIT_PADDING_PX: f64 = 48.0;

/// Center and zoom that show every `(lat, lon)` in `points` within a
/// `width_px` x `height_px` view, zoomed in no further than `max_zoom` (so a
/// single point isn't shown at street level). `None` without points.
pub fn fit_view(
    points: &[(f64, f64)],
    width_px: f64,
    height_px: f64,
    max_zoom: u32,
) -> Option<(f64, f64, u32)> {
    let mut world = points
        .iter()
        .map(|&(lat, lon)| lat_lon_to_world_px_f64(lat, lon, 0));
    let first = world.next()?;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first.0, first.1, first.0, first.1);
    for (x, y) in world {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let usable_w = (width_px - 2.0 * FIT_PADDING_PX).max(1.0);
    let usable_h = (height_px - 2.0 * FIT_PADDING_PX).max(1.0);
    // At zoom z the world is 2^z times its zoom-0 size.
    let scale = (usable_w / (max_x - min_x).max(f64::EPSILON))
        .min(usable_h / (max_y - min_y).max(f64::EPSILON));
    let zoom = (scale.log2().floor().max(0.0) as u32).clamp(MIN_ZOOM, max_zoom.max(MIN_ZOOM));
    let (lat, lon) = world_px_to_lat_lon(min_x.midpoint(max_x), min_y.midpoint(max_y), 0);
    Some((lat, lon, zoom))
}

/// Like [`fit_view`], but for the part of the view left of a panel
/// `right_inset_px` wide: the points are fitted into what stays visible, and
/// the returned center is shifted so they sit in the middle of it.
pub fn fit_view_beside(
    points: &[(f64, f64)],
    width_px: f64,
    height_px: f64,
    right_inset_px: f64,
    max_zoom: u32,
) -> Option<(f64, f64, u32)> {
    let inset = right_inset_px.clamp(0.0, (width_px - 1.0).max(0.0));
    let (lat, lon, zoom) = fit_view(points, width_px - inset, height_px, max_zoom)?;
    let (x, y) = lat_lon_to_world_px_f64(lat, lon, zoom);
    let (lat, lon) = world_px_to_lat_lon(x + inset / 2.0, y, zoom);
    Some((lat, lon, zoom))
}

/// Inverse of [`lat_lon_to_world_px_f64`].
fn world_px_to_lat_lon(x: f64, y: f64, zoom_level: u32) -> (f64, f64) {
    let world_size = MapTilesState::world_size_px(zoom_level);
    let lon = (x / world_size) * 360.0 - 180.0;
    let n = PI - (2.0 * PI * y / world_size);
    (n.sinh().atan().to_degrees(), lon)
}

fn lat_lon_to_world_px_f64(lat: f64, lon: f64, zoom_level: u32) -> (f64, f64) {
    let world_size = MapTilesState::world_size_px(zoom_level);
    let lon = lon.clamp(-180.0, 180.0);
    let lat = lat.clamp(-85.051_128_78, 85.051_128_78);
    let x_world = (((lon + 180.0) / 360.0) * world_size).clamp(0.0, world_size);
    let lat_rad = lat.to_radians();
    let y_world = ((1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / PI) / 2.0) * world_size;
    let y_world = y_world.clamp(0.0, world_size);
    (x_world, y_world)
}

// ---------------------------------------------------------------------------
// Windows Location Services
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
pub(crate) fn detect_location_from_windows_location_blocking() -> Result<(f64, f64)> {
    use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator};

    let locator = Geolocator::new().context("failed to create Windows Geolocator")?;

    let access = Geolocator::RequestAccessAsync()
        .context("RequestAccessAsync failed")?
        .join()
        .context("waiting for location access")?;

    if access != GeolocationAccessStatus::Allowed {
        anyhow::bail!("Windows location access was not granted (status: {access:?})");
    }

    let position = locator
        .GetGeopositionAsync()
        .context("GetGeopositionAsync failed")?
        .join()
        .context("waiting for GPS position")?;

    let coordinate = position.Coordinate().context("no coordinate in position")?;
    let point = coordinate.Point().context("no point in coordinate")?;
    let pos = point.Position().context("no position in point")?;

    let lat = pos.Latitude;
    let lon = pos.Longitude;
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        anyhow::bail!("Windows Location returned an invalid coordinate ({lat}, {lon})");
    }

    Ok((lat, lon))
}

// ---------------------------------------------------------------------------
// CoreLocation (macOS)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn corelocation_status_label(status: CLAuthorizationStatus) -> &'static str {
    if status == CLAuthorizationStatus::NotDetermined {
        "NotDetermined"
    } else if status == CLAuthorizationStatus::Denied {
        "Denied"
    } else if status == CLAuthorizationStatus::Restricted {
        "Restricted"
    } else if status == CLAuthorizationStatus::AuthorizedWhenInUse {
        "AuthorizedWhenInUse"
    } else if status == CLAuthorizationStatus::AuthorizedAlways {
        "AuthorizedAlways"
    } else {
        "Unknown"
    }
}

#[cfg(target_os = "macos")]
pub fn corelocation_debug_status(map: &MapState) -> String {
    unsafe {
        let services_enabled = CLLocationManager::locationServicesEnabled_class();
        let (status_raw, status_label) = if let Some(manager) = map.corelocation_manager.as_ref() {
            let status = manager.authorizationStatus();
            (status.0, corelocation_status_label(status))
        } else {
            (-1, "ManagerNotInitialized")
        };
        format!(
            "CoreLocation debug: services_enabled={services_enabled}, manager_initialized={}, permission_requested={}, auth_status={status_label} ({status_raw})",
            map.corelocation_manager.is_some(),
            map.corelocation_permission_requested
        )
    }
}

/// Initialises the CoreLocation manager
/// blocking. Safe to call before the Slint run loop starts; actual fixes are
/// delivered once the event loop is running. Call this at app startup so that
/// `check_corelocation_warmup_fix` can return a result quickly afterwards.
#[cfg(target_os = "macos")]
pub fn prime_corelocation_at_startup(map: &mut MapState) {
    unsafe {
        if !CLLocationManager::locationServicesEnabled_class() {
            return;
        }
        if map.corelocation_manager.is_none() {
            map.corelocation_manager = Some(CLLocationManager::new());
        }
        let Some(manager) = map.corelocation_manager.as_ref() else {
            return;
        };
        manager.setDesiredAccuracy(kCLLocationAccuracyBest);
        let status = manager.authorizationStatus();
        // Request permission on first launch (non-blocking — shows native prompt).
        if status == CLAuthorizationStatus::NotDetermined && !map.corelocation_permission_requested
        {
            manager.requestWhenInUseAuthorization();
            map.corelocation_permission_requested = true;
        }
        // If already authorised, start the continuous location stream so that
        // manager.location() gets populated as soon as the run loop starts.
        if status == CLAuthorizationStatus::AuthorizedAlways
            || status == CLAuthorizationStatus::AuthorizedWhenInUse
        {
            manager.startUpdatingLocation();
        }
    }
}

/// Checks whether the CoreLocation manager already has a valid cached fix,
/// without blocking. Also ensures location updates are running whenever the
/// manager is authorised (idempotent). Returns `Some((lat, lon))` on success
/// and stops the continuous update stream to save power.
#[cfg(target_os = "macos")]
pub fn check_corelocation_warmup_fix(map: &MapState) -> Option<(f64, f64)> {
    unsafe {
        let manager = map.corelocation_manager.as_ref()?;
        let status = manager.authorizationStatus();
        if status == CLAuthorizationStatus::AuthorizedAlways
            || status == CLAuthorizationStatus::AuthorizedWhenInUse
        {
            // Keep updates running until we have a fix (idempotent call).
            manager.startUpdatingLocation();
            if let Some(location) = manager.location() {
                let coordinate = location.coordinate();
                let lat = coordinate.latitude;
                let lon = coordinate.longitude;
                if lat.is_finite()
                    && lon.is_finite()
                    && (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon)
                {
                    // We have what we need — stop draining power.
                    manager.stopUpdatingLocation();
                    return Some((lat, lon));
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// OSM tile loading
// ---------------------------------------------------------------------------

/// Turns a tile load into the message sent back to the UI thread, colouring
/// successful frames in `style`.
fn tile_load_outcome(
    coord: TileCoordinate,
    style: TileStyle,
    loaded: Result<RgbaFrame>,
) -> TileLoadResult {
    match loaded {
        Ok(mut frame) => {
            style.apply(&mut frame.rgba);
            TileLoadResult {
                coord,
                style,
                frame: Some(frame),
                error: None,
            }
        }
        Err(err) => TileLoadResult {
            coord,
            style,
            frame: None,
            error: Some(format!(
                "Failed loading tile z{} x{} y{}: {err:#}",
                coord.z, coord.x, coord.y
            )),
        },
    }
}

/// Loads a tile, checking the persistent disk cache first when available.
/// On a cache miss the tile is fetched from the network and saved to disk.
fn load_osm_tile_cached(
    client: Client,
    coord: TileCoordinate,
    user_agent: &str,
    disk_cache: Option<&TileCacheStore>,
    disk_cache_max_bytes: u64,
) -> Result<RgbaFrame> {
    // --- Disk cache hit path ---
    if let Some(cache) = disk_cache
        && let Ok(Some(png_data)) = cache.get_tile(coord.z, coord.x as i64, coord.y as i64)
    {
        return decode_png_to_frame(&png_data);
    }

    // --- Network fetch ---
    let tile_base_url =
        std::env::var("OSM_TILES_URL").unwrap_or_else(|_| "https://tile.openstreetmap.org".into());
    let url = format!("{tile_base_url}/{}/{}/{}.png", coord.z, coord.x, coord.y);
    let response = client
        .get(&url)
        .header("User-Agent", user_agent)
        .send()
        .with_context(|| format!("tile request failed for {url}"))?
        .error_for_status()
        .with_context(|| format!("tile request returned non-success for {url}"))?;
    let bytes = response.bytes().context("tile bytes missing")?;

    // --- Persist to disk cache ---
    if let Some(cache) = disk_cache {
        // Save raw PNG bytes; errors are non-fatal.
        let _ = cache.put_tile(coord.z, coord.x as i64, coord.y as i64, &bytes);
        // Run LRU eviction in the background (cheap if under budget).
        let _ = cache.evict_lru(disk_cache_max_bytes);
    }

    decode_png_to_frame(&bytes)
}

fn decode_png_to_frame(bytes: &[u8]) -> Result<RgbaFrame> {
    let image = image::load_from_memory(bytes)
        .context("tile decode failed")?
        .resize_exact(
            MAP_TILE_SIZE_PX as u32,
            MAP_TILE_SIZE_PX as u32,
            image::imageops::FilterType::Triangle,
        )
        .to_rgba8();
    let (width, height) = (image.width(), image.height());
    let rgba = image.into_raw();
    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

// ---------------------------------------------------------------------------
// Dark brand restyle
// ---------------------------------------------------------------------------

/// Navy that the light OSM land colour is mapped to (matches the map canvas).
const MAP_DARK_LAND_RGB: [i32; 3] = [0x0d, 0x1b, 0x2a];
/// Near-white that dark OSM ink (labels, outlines) is mapped to.
const MAP_DARK_INK_RGB: [i32; 3] = [0xe8, 0xea, 0xf0];
/// Target lightness of land and of ink on the 0..=255 scale.
const MAP_DARK_LAND_LIGHTNESS: i32 = 22;
const MAP_DARK_INK_LIGHTNESS: i32 = 232;
/// Source `max + min` channel sum at which the output is darkest. Sits just
/// below the OSM land colour so that white roads end up lighter than land.
const MAP_DARK_PIVOT_SUM: i32 = 472;

/// Minimum `max + min` channel sum for a pixel to count as a water fill in
/// `lighten_tile_water`; keeps darker blue water labels untouched.
const MAP_LIGHT_WATER_MIN_SUM: i32 = 300;
/// Share (in fifths) of the distance to white that water fills are moved.
const MAP_LIGHT_WATER_LIFT_FIFTHS: i32 = 2;

/// Lightens OSM water fills a little for the light theme, in place, so the
/// sea reads clearly in bright sunlight. OSM water is a pale cyan (#aad3df);
/// any light pixel where blue and green clearly exceed red is moved 40% of
/// the way to white. Everything else, and alpha, is untouched.
fn lighten_tile_water(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let [r, g, b] = [
            i32::from(pixel[0]),
            i32::from(pixel[1]),
            i32::from(pixel[2]),
        ];
        let sum = r.max(g).max(b) + r.min(g).min(b);
        if sum < MAP_LIGHT_WATER_MIN_SUM || b < r + 25 || g < r + 15 {
            continue;
        }
        for channel in &mut pixel[..3] {
            let value = i32::from(*channel);
            *channel = (value + (255 - value) * MAP_LIGHT_WATER_LIFT_FIFTHS / 5) as u8;
        }
    }
}

/// Restyles a standard light OSM tile into the dark navy brand look, in place.
///
/// Tiles stay cached on disk as the original PNG files; this runs after every
/// decode, so the palette or theme can change without invalidating the cache.
///
/// Lightness is remapped along a V-shaped curve (dark ink becomes bright,
/// land becomes navy, white roads become a lighter slate), the result is
/// tinted along a navy ramp, and half of the source chroma is added back so
/// water, parks and major roads keep a hint of their hue. Alpha is untouched.
fn recolor_tile_dark(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let channels = [
            i32::from(pixel[0]),
            i32::from(pixel[1]),
            i32::from(pixel[2]),
        ];
        let max = channels[0].max(channels[1]).max(channels[2]);
        let min = channels[0].min(channels[1]).min(channels[2]);
        // Twice the HSL lightness; kept doubled to stay in integer maths.
        let sum = max + min;

        let lightness = if sum <= MAP_DARK_PIVOT_SUM {
            MAP_DARK_INK_LIGHTNESS - sum * 212 / MAP_DARK_PIVOT_SUM
        } else {
            20 + (sum - MAP_DARK_PIVOT_SUM) * 42 / (510 - MAP_DARK_PIVOT_SUM)
        };

        for (index, channel) in channels.iter().enumerate() {
            let land = MAP_DARK_LAND_RGB[index];
            let ink = MAP_DARK_INK_RGB[index];
            let ramp = land
                + (lightness - MAP_DARK_LAND_LIGHTNESS) * (ink - land)
                    / (MAP_DARK_INK_LIGHTNESS - MAP_DARK_LAND_LIGHTNESS);
            // (2c - sum) / 4 is half of the channel's offset from lightness.
            let chroma = (2 * channel - sum) / 4;
            pixel[index] = (ramp + chroma).clamp(0, 255) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haversine_known_distances() {
        assert!(haversine_m(10.0, 20.0, 10.0, 20.0) < 1e-6);
        // One degree of latitude is ~111.2 km.
        let d = haversine_m(0.0, 0.0, 1.0, 0.0);
        assert!((d - 111_195.0).abs() < 200.0, "{d}");
    }

    #[test]
    fn fit_view_single_point_uses_the_max_zoom() {
        let (lat, lon, zoom) = fit_view(&[(42.927, 17.168)], 800.0, 600.0, 13).unwrap();
        assert!((lat - 42.927).abs() < 1e-6 && (lon - 17.168).abs() < 1e-6);
        assert_eq!(zoom, 13);
    }

    #[test]
    fn fit_view_shows_every_point() {
        // Lumbarda and Zagreb, ~400 km apart.
        let points = [(42.927, 17.168), (45.815, 15.982)];
        let (width, height) = (800.0, 600.0);
        let (lat, lon, zoom) = fit_view(&points, width, height, 13).unwrap();
        assert!(zoom < 13);
        // Where a point lands in the view after centering at `zoom`.
        let on_screen = |zoom: u32, plat: f64, plon: f64| {
            let mut tiles = MapTilesState::new();
            tiles.update_visible_size(width, height, zoom);
            tiles.center_on_location(lat, lon, zoom);
            let (wx, wy) = lat_lon_to_world_px_f64(plat, plon, zoom);
            let (ox, oy) = tiles.offset();
            (wx - ox, wy - oy)
        };
        let inside_padding = |(x, y): (f64, f64)| {
            (FIT_PADDING_PX..=width - FIT_PADDING_PX).contains(&x)
                && (FIT_PADDING_PX..=height - FIT_PADDING_PX).contains(&y)
        };
        assert!(
            points
                .iter()
                .all(|&(p, q)| inside_padding(on_screen(zoom, p, q)))
        );
        // One level closer would cut a point off.
        assert!(
            !points
                .iter()
                .all(|&(p, q)| inside_padding(on_screen(zoom + 1, p, q)))
        );
    }

    #[test]
    fn fit_view_beside_centres_in_the_space_left_of_a_panel() {
        let points = [(42.927, 17.168), (42.935, 17.19)];
        let (width, height, inset) = (1200.0, 800.0, 390.0);
        let (lat, lon, zoom) = fit_view_beside(&points, width, height, inset, 16).unwrap();
        let mut tiles = MapTilesState::new();
        tiles.update_visible_size(width, height, zoom);
        tiles.center_on_location(lat, lon, zoom);
        let (ox, _) = tiles.offset();
        let xs: Vec<f64> = points
            .iter()
            .map(|&(plat, plon)| lat_lon_to_world_px_f64(plat, plon, zoom).0 - ox)
            .collect();
        // Both points left of the panel, and centred in that space.
        assert!(xs.iter().all(|&x| (0.0..width - inset).contains(&x)));
        let middle = xs[0].midpoint(xs[1]);
        assert!(
            (middle - (width - inset) / 2.0).abs() < 1.0,
            "middle {middle}"
        );
    }

    #[test]
    fn fit_view_needs_points() {
        assert!(fit_view(&[], 800.0, 600.0, 13).is_none());
    }

    #[test]
    fn view_circle_radius_halves_per_zoom_level() {
        let mut tiles = MapTilesState::new();
        tiles.update_visible_size(800.0, 600.0, 10);
        tiles.center_on_location(45.0, 15.0, 10);
        let (_, _, r10) = tiles.view_circle(10).unwrap();
        tiles.center_on_location(45.0, 15.0, 11);
        let (_, _, r11) = tiles.view_circle(11).unwrap();
        assert!((r10 / r11 - 2.0).abs() < 0.01, "{r10} {r11}");
        // 1000 px diagonal / 2 * ~(40075 km * cos45 / (256*1024) px) ≈ 108 m/px -> ~54 km.
        assert!(r10 > 50_000.0 && r10 < 58_000.0, "{r10}");
    }

    #[test]
    fn world_size_zoom_0() {
        assert!((MapTilesState::world_size_px(0) - 256.0).abs() < f64::EPSILON);
    }

    #[test]
    fn world_size_zoom_1() {
        assert!((MapTilesState::world_size_px(1) - 512.0).abs() < f64::EPSILON);
    }

    #[test]
    fn world_size_zoom_14() {
        let expected = 256.0 * f64::exp2(14.0);
        assert!((MapTilesState::world_size_px(14) - expected).abs() < 1.0);
    }

    #[test]
    fn lat_lon_null_island() {
        let (x, y) = lat_lon_to_world_px(0.0, 0.0, 14);
        let world = MapTilesState::world_size_px(14) as f32;
        assert!((x - world / 2.0).abs() < 1.0);
        assert!((y - world / 2.0).abs() < 1.0);
    }

    #[test]
    fn lat_lon_london() {
        let (x, y) = lat_lon_to_world_px(51.5, -0.12, 14);
        let world = MapTilesState::world_size_px(14) as f32;
        assert!(x > 0.0 && x < world);
        assert!(y > 0.0 && y < world / 2.0);
    }

    #[test]
    fn lat_lon_sydney() {
        let (x, y) = lat_lon_to_world_px(-33.8, 151.2, 14);
        let world = MapTilesState::world_size_px(14) as f32;
        assert!(x > world / 2.0);
        assert!(y > world / 2.0);
    }

    #[test]
    fn lat_lon_clamping_at_poles() {
        let (_, y_north) = lat_lon_to_world_px(90.0, 0.0, 14);
        let (_, y_south) = lat_lon_to_world_px(-90.0, 0.0, 14);
        assert!(y_north >= 0.0);
        let world = MapTilesState::world_size_px(14) as f32;
        assert!(y_south <= world);
    }

    #[test]
    fn ease_out_cubic_boundaries() {
        assert!((ease_out_cubic(0.0) - 0.0).abs() < f64::EPSILON);
        assert!((ease_out_cubic(1.0) - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn ease_out_cubic_midpoint() {
        let mid = ease_out_cubic(0.5);
        assert!(mid > 0.5);
        assert!(mid < 1.0);
    }

    #[test]
    fn compute_scale_bar_returns_known_unit() {
        let (_, label) = compute_scale_bar(14, 45.0);
        assert!(label.ends_with(" m") || label.ends_with(" km"));
    }

    #[test]
    fn compute_scale_bar_high_zoom() {
        let (_, label) = compute_scale_bar(19, 45.0);
        assert!(label.ends_with(" m"));
    }

    #[test]
    fn compute_scale_bar_low_zoom() {
        let (_, label) = compute_scale_bar(3, 45.0);
        assert!(label.ends_with(" km"));
    }

    #[test]
    fn center_lat_lon_round_trip() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 14);
        state.center_on_location(51.5, -0.12, 14);
        let (lat, lon) = state.center_lat_lon(14).expect("should have center");
        assert!((lat - 51.5).abs() < 0.01);
        assert!((lon - (-0.12)).abs() < 0.01);
    }

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    /// Encodes a solid-colour RGBA image as PNG bytes for decode/network tests.
    fn solid_png(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(color));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode test png");
        bytes
    }

    /// Builds a zero-filled `RgbaFrame` of the requested size.
    fn solid_frame(width: u32, height: u32) -> RgbaFrame {
        RgbaFrame {
            width,
            height,
            rgba: vec![0u8; width as usize * height as usize * 4],
        }
    }

    /// A 1x1 Slint image, handy for populating tile maps in tests.
    fn blank_image() -> Image {
        rgba_frame_to_slint_image(&solid_frame(1, 1))
    }

    /// Serialises tests that mutate the `OSM_TILES_URL` env var. Holding the
    /// guard for the whole test prevents background loader threads in other
    /// tests from observing a stale override (and never the real OSM host).
    static OSM_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_osm_env() -> std::sync::MutexGuard<'static, ()> {
        OSM_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // -----------------------------------------------------------------------
    // PNG decode + Slint image conversion
    // -----------------------------------------------------------------------

    #[test]
    fn decode_png_to_frame_resizes_to_tile_size() {
        let png = solid_png(10, 10, [10, 20, 30, 255]);
        let frame = decode_png_to_frame(&png).expect("decode ok");
        assert_eq!(frame.width, MAP_TILE_SIZE_PX as u32);
        assert_eq!(frame.height, MAP_TILE_SIZE_PX as u32);
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4
        );
    }

    /// Recolours a single RGBA pixel and returns the result.
    fn recolored(pixel: [u8; 4]) -> [u8; 4] {
        let mut rgba = pixel;
        recolor_tile_dark(&mut rgba);
        rgba
    }

    fn lightness(pixel: [u8; 4]) -> u32 {
        let rgb = &pixel[..3];
        let max = u32::from(*rgb.iter().max().expect("rgb"));
        let min = u32::from(*rgb.iter().min().expect("rgb"));
        u32::midpoint(max, min)
    }

    #[test]
    fn recolor_tile_dark_maps_land_to_brand_navy() {
        let [r, g, b, a] = recolored([0xf2, 0xef, 0xe9, 255]);
        assert!(r.abs_diff(0x0d) <= 6, "r={r}");
        assert!(g.abs_diff(0x1b) <= 6, "g={g}");
        assert!(b.abs_diff(0x2a) <= 6, "b={b}");
        assert_eq!(a, 255);
    }

    #[test]
    fn recolor_tile_dark_orders_ink_roads_and_land() {
        let land = lightness(recolored([0xf2, 0xef, 0xe9, 255]));
        let road = lightness(recolored([255, 255, 255, 255]));
        let ink = lightness(recolored([0, 0, 0, 255]));
        assert!(road > land + 20, "road={road} land={land}");
        assert!(ink > 200, "ink={ink}");
    }

    #[test]
    fn recolor_tile_dark_keeps_water_blue_and_alpha() {
        let [r, g, b, a] = recolored([0xaa, 0xd3, 0xdf, 128]);
        assert!(b > g && g > r, "rgb=({r},{g},{b})");
        assert!(b < 128, "water should stay dark, b={b}");
        assert_eq!(a, 128);
    }

    #[test]
    fn decode_png_to_frame_keeps_source_colours() {
        let png = solid_png(8, 8, [0xf2, 0xef, 0xe9, 255]);
        let frame = decode_png_to_frame(&png).expect("decode ok");
        assert_eq!(&frame.rgba[..4], &[0xf2, 0xef, 0xe9, 255]);
    }

    fn styled(style: TileStyle, pixel: [u8; 4]) -> [u8; 4] {
        let mut rgba = pixel;
        style.apply(&mut rgba);
        rgba
    }

    #[test]
    fn tile_style_dark_uses_navy_restyle() {
        let pixel = [255, 255, 255, 255];
        assert_eq!(styled(TileStyle::Dark, pixel), recolored(pixel));
    }

    #[test]
    fn tile_style_light_keeps_land_roads_and_ink() {
        for pixel in [
            [0xf2, 0xef, 0xe9, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            [0xe8, 0x92, 0xa2, 255],
            [0x4d, 0x80, 0xb3, 255],
        ] {
            assert_eq!(styled(TileStyle::Light, pixel), pixel);
        }
    }

    #[test]
    fn tile_style_light_lightens_water_keeping_hue_and_alpha() {
        let [r, g, b, a] = styled(TileStyle::Light, [0xaa, 0xd3, 0xdf, 128]);
        assert_eq!([r, g, b], [0xcc, 0xe4, 0xeb]);
        assert!(b > g && g > r);
        assert_eq!(a, 128);
    }

    #[test]
    fn set_style_drops_decoded_tiles_and_stale_results() {
        let mut state = MapTilesState::new();
        let coord = TileCoordinate { z: 14, x: 1, y: 1 };
        state
            .tile_cache
            .insert(coord, rgba_frame_to_slint_image(&solid_frame(256, 256)));
        state
            .loaded_tiles
            .insert(coord, rgba_frame_to_slint_image(&solid_frame(256, 256)));
        state
            .tile_result_tx
            .send(TileLoadResult {
                coord,
                style: TileStyle::Dark,
                frame: Some(solid_frame(256, 256)),
                error: None,
            })
            .unwrap();
        state.set_style(TileStyle::Light);
        assert!(state.tile_cache.is_empty() && state.loaded_tiles.is_empty());
        let (changed, _) = state.poll_loaded_tiles(14, false);
        assert!(!changed);
        assert!(state.loaded_tiles.is_empty());
    }

    #[test]
    fn set_style_same_style_keeps_decoded_tiles() {
        let mut state = MapTilesState::new();
        let coord = TileCoordinate { z: 14, x: 1, y: 1 };
        state
            .loaded_tiles
            .insert(coord, rgba_frame_to_slint_image(&solid_frame(256, 256)));
        state.set_style(TileStyle::Dark);
        assert_eq!(state.loaded_tiles.len(), 1);
    }

    #[test]
    fn tile_load_outcome_styles_successful_frames() {
        let coord = TileCoordinate { z: 3, x: 2, y: 1 };
        let mut frame = solid_frame(1, 1);
        frame.rgba = vec![0xaa, 0xd3, 0xdf, 255];
        let result = tile_load_outcome(coord, TileStyle::Light, Ok(frame));
        assert_eq!(result.style, TileStyle::Light);
        assert!(result.error.is_none());
        let frame = result.frame.expect("frame");
        assert_eq!(&frame.rgba[..], &[0xcc, 0xe4, 0xeb, 255]);
    }

    #[test]
    fn tile_load_outcome_reports_errors_with_coordinates() {
        let coord = TileCoordinate { z: 3, x: 2, y: 1 };
        let result = tile_load_outcome(coord, TileStyle::Dark, Err(anyhow::anyhow!("offline")));
        assert!(result.frame.is_none());
        assert_eq!(
            result.error.as_deref(),
            Some("Failed loading tile z3 x2 y1: offline")
        );
    }

    #[test]
    fn decode_png_to_frame_rejects_garbage() {
        let err = decode_png_to_frame(&[0, 1, 2, 3, 4]).expect_err("should fail");
        assert!(format!("{err:#}").contains("decode"));
    }

    #[test]
    fn rgba_frame_to_slint_image_preserves_dimensions() {
        let frame = RgbaFrame {
            width: 4,
            height: 6,
            rgba: vec![0u8; 4 * 6 * 4],
        };
        let image = rgba_frame_to_slint_image(&frame);
        assert_eq!(image.size().width, 4);
        assert_eq!(image.size().height, 6);
    }

    // -----------------------------------------------------------------------
    // Visible size / offset / viewport geometry
    // -----------------------------------------------------------------------

    #[test]
    fn update_visible_size_detects_change_and_noop() {
        let mut state = MapTilesState::new();
        assert!(state.update_visible_size(800.0, 600.0, 14));
        assert!(!state.update_visible_size(800.0, 600.0, 14));
    }

    #[test]
    fn update_visible_size_clamps_extremes() {
        let mut state = MapTilesState::new();
        state.update_visible_size(1.0, 100_000.0, 14);
        assert!((state.visible_width - 32.0).abs() < f64::EPSILON);
        assert!((state.visible_height - 4096.0).abs() < f64::EPSILON);
    }

    #[test]
    fn zoom_focus_center_is_half_visible() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 14);
        let (cx, cy) = state.zoom_focus_center();
        assert!((cx - 400.0).abs() < f64::EPSILON);
        assert!((cy - 300.0).abs() < f64::EPSILON);
    }

    #[test]
    fn viewport_round_trips_offset() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 5);
        // Negative viewport => positive offset, which survives clamping.
        state.set_offset_from_viewport(-500.0, -300.0, 5);
        let (vx, vy, w, h) = state.viewport_for_slint(5);
        assert!((vx - (-500.0)).abs() < 1e-3);
        assert!((vy - (-300.0)).abs() < 1e-3);
        let world = MapTilesState::world_size_px(5) as f32;
        assert!((w - world).abs() < 1.0);
        assert!((h - world).abs() < 1.0);
    }

    #[test]
    fn max_zoom_view_coordinates_stay_small_and_precise() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, MAX_ZOOM);
        state.center_on_location(45.8, 15.97, MAX_ZOOM);
        let (vx, vy, _, _) = state.viewport_for_slint(MAX_ZOOM);
        // Local viewport stays in the precise band instead of ~-7e7.
        assert!(-vx <= VIEW_ORIGIN_REBASE_HIGH_PX as f32 && -vx >= 0.0);
        assert!(-vy <= VIEW_ORIGIN_REBASE_HIGH_PX as f32 && -vy >= 0.0);
        // A fractional pan survives the f32 round trip through Slint.
        let (ox, oy) = state.offset();
        let (vx, vy) = state.viewport_for_offset((ox + 0.25, oy + 0.5));
        state.set_offset_from_viewport(f64::from(vx), f64::from(vy), MAX_ZOOM);
        let (nx, ny) = state.offset();
        assert!((nx - (ox + 0.25)).abs() < 0.05);
        assert!((ny - (oy + 0.5)).abs() < 0.05);
        // Neighbouring tiles land exactly one tile apart.
        let tx = (ox / MAP_TILE_SIZE_PX as f64).floor();
        let (a, _) = state.world_to_view(tx * 256.0, 0.0);
        let (b, _) = state.world_to_view((tx + 1.0) * 256.0, 0.0);
        assert_eq!(b - a, 256.0);
    }

    // -----------------------------------------------------------------------
    // Zooming
    // -----------------------------------------------------------------------

    #[test]
    fn set_zoom_level_same_zoom_is_noop() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 14);
        state.center_on_location(40.0, -70.0, 14);
        let before_x = state.offset_x;
        let before_y = state.offset_y;
        state.set_zoom_level(14, 14, 400.0, 300.0);
        assert!((state.offset_x - before_x).abs() < f64::EPSILON);
        assert!((state.offset_y - before_y).abs() < f64::EPSILON);
        assert!(state.fallback_zoom.is_none());
    }

    #[test]
    fn set_zoom_level_sets_fallback_and_clears_loading() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 14);
        state.center_on_location(40.0, -70.0, 14);
        state
            .loading_tiles
            .insert(TileCoordinate { z: 14, x: 1, y: 1 });
        state.set_zoom_level(14, 15, 400.0, 300.0);
        assert_eq!(state.fallback_zoom, Some(14));
        assert!(state.loading_tiles.is_empty());
    }

    #[test]
    fn set_zoom_level_keeps_center_anchored() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 14);
        state.center_on_location(48.0, 2.0, 14);
        let (cx, cy) = state.zoom_focus_center();
        state.set_zoom_level(14, 16, cx, cy);
        let (lat, lon) = state.center_lat_lon(16).expect("center");
        assert!((lat - 48.0).abs() < 0.05);
        assert!((lon - 2.0).abs() < 0.05);
    }

    #[test]
    fn center_lat_lon_round_trip_multiple_points() {
        let points = [(0.0, 0.0), (51.5, -0.12), (-33.8, 151.2), (35.68, 139.69)];
        for (lat, lon) in points {
            let mut state = MapTilesState::new();
            state.update_visible_size(800.0, 600.0, 12);
            state.center_on_location(lat, lon, 12);
            let (got_lat, got_lon) = state.center_lat_lon(12).expect("center");
            assert!((got_lat - lat).abs() < 0.05, "lat {lat} got {got_lat}");
            assert!((got_lon - lon).abs() < 0.05, "lon {lon} got {got_lon}");
        }
    }

    // -----------------------------------------------------------------------
    // Tile bounds
    // -----------------------------------------------------------------------

    #[test]
    fn coord_in_bounds_accepts_inside_and_rejects_outside() {
        let inside = TileCoordinate { z: 10, x: 5, y: 5 };
        assert!(MapTilesState::coord_in_bounds(&inside, 0, 0, 10, 10, 1024));
        let negative = TileCoordinate { z: 10, x: -1, y: 5 };
        assert!(!MapTilesState::coord_in_bounds(
            &negative, -5, 0, 10, 10, 1024
        ));
        let beyond = TileCoordinate {
            z: 10,
            x: 1024,
            y: 5,
        };
        assert!(!MapTilesState::coord_in_bounds(
            &beyond, 0, 0, 2000, 10, 1024
        ));
    }

    #[test]
    fn coord_in_bounds_respects_margin() {
        // max_x = 10, margin = 8: x = 14 is within (< 18) but x = 18 is not.
        let within = TileCoordinate { z: 10, x: 14, y: 5 };
        assert!(MapTilesState::coord_in_bounds(&within, 0, 0, 10, 10, 1024));
        let edge = TileCoordinate { z: 10, x: 18, y: 5 };
        assert!(!MapTilesState::coord_in_bounds(&edge, 0, 0, 10, 10, 1024));
    }

    // -----------------------------------------------------------------------
    // poll_loaded_tiles
    // -----------------------------------------------------------------------

    #[test]
    fn poll_loaded_tiles_applies_current_zoom_frame() {
        let mut state = MapTilesState::new();
        let coord = TileCoordinate { z: 14, x: 3, y: 4 };
        state.loading_tiles.insert(coord);
        state
            .tile_result_tx
            .send(TileLoadResult {
                coord,
                style: TileStyle::Dark,
                frame: Some(solid_frame(256, 256)),
                error: None,
            })
            .unwrap();
        let (changed, err) = state.poll_loaded_tiles(14, false);
        assert!(changed);
        assert!(err.is_none());
        assert!(state.loaded_tiles.contains_key(&coord));
        assert!(state.tile_cache.contains_key(&coord));
        assert!(!state.loading_tiles.contains(&coord));
    }

    #[test]
    fn poll_loaded_tiles_reports_error_for_current_zoom() {
        let mut state = MapTilesState::new();
        let coord = TileCoordinate { z: 14, x: 1, y: 1 };
        state.loading_tiles.insert(coord);
        state
            .tile_result_tx
            .send(TileLoadResult {
                coord,
                style: TileStyle::Dark,
                frame: None,
                error: Some("boom".to_string()),
            })
            .unwrap();
        let (changed, err) = state.poll_loaded_tiles(14, false);
        assert!(!changed);
        assert_eq!(err.as_deref(), Some("boom"));
    }

    #[test]
    fn poll_loaded_tiles_caches_other_zoom_without_changing() {
        let mut state = MapTilesState::new();
        let coord = TileCoordinate { z: 10, x: 1, y: 1 };
        state
            .tile_result_tx
            .send(TileLoadResult {
                coord,
                style: TileStyle::Dark,
                frame: Some(solid_frame(256, 256)),
                error: None,
            })
            .unwrap();
        let (changed, _err) = state.poll_loaded_tiles(14, false);
        assert!(!changed);
        assert!(state.tile_cache.contains_key(&coord));
        assert!(!state.loaded_tiles.contains_key(&coord));
    }

    #[test]
    fn poll_loaded_tiles_clears_fallback_equal_to_zoom() {
        let mut state = MapTilesState::new();
        state.fallback_zoom = Some(14);
        let _ = state.poll_loaded_tiles(14, false);
        assert!(state.fallback_zoom.is_none());
    }

    #[test]
    fn poll_loaded_tiles_clears_fallback_after_enough_tiles() {
        let mut state = MapTilesState::new();
        state.fallback_zoom = Some(13);
        for i in 0_isize..8 {
            state
                .loaded_tiles
                .insert(TileCoordinate { z: 14, x: i, y: 0 }, blank_image());
        }
        state
            .loaded_tiles
            .insert(TileCoordinate { z: 13, x: 0, y: 0 }, blank_image());
        let _ = state.poll_loaded_tiles(14, false);
        assert!(state.fallback_zoom.is_none());
        assert!(state.loaded_tiles.keys().all(|c| c.z == 14));
        assert_eq!(state.loaded_tiles.len(), 8);
    }

    #[test]
    fn poll_loaded_tiles_keeps_fallback_when_insufficient_tiles() {
        let mut state = MapTilesState::new();
        state.fallback_zoom = Some(13);
        for i in 0_isize..3 {
            state
                .loaded_tiles
                .insert(TileCoordinate { z: 14, x: i, y: 0 }, blank_image());
        }
        let _ = state.poll_loaded_tiles(14, false);
        assert_eq!(state.fallback_zoom, Some(13));
    }

    #[test]
    fn poll_loaded_tiles_keeps_fallback_while_gliding() {
        let mut state = MapTilesState::new();
        state.fallback_zoom = Some(13);
        for i in 0_isize..8 {
            state
                .loaded_tiles
                .insert(TileCoordinate { z: 14, x: i, y: 0 }, blank_image());
        }
        assert!(!state.poll_loaded_tiles(14, true).0);
        assert_eq!(state.fallback_zoom, Some(13));
        // and drawn without them right after
        assert!(state.poll_loaded_tiles(14, false).0);
        assert!(state.fallback_zoom.is_none());
    }

    #[test]
    fn a_zoom_glides_from_how_the_map_looked() {
        let start = Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        let into = ZoomAnimation::new(1.0, 13, 14, (0.0, 0.0), start);
        assert_eq!(into.scale(14, start), Some(0.5));
        let halfway = into.scale(14, at(60)).unwrap();
        assert!(halfway > 0.5 && halfway < 1.0);
        assert_eq!(into.scale(14, at(200)), None);
        // the map was moved to another level meanwhile
        assert_eq!(into.scale(9, at(60)), None);
        // a second step goes on from there
        let next = ZoomAnimation::new(halfway, 14, 15, (0.0, 0.0), at(60));
        assert_eq!(next.scale(15, at(60)), Some(halfway / 2.0));
        let out = ZoomAnimation::new(1.0, 14, 13, (0.0, 0.0), start);
        assert_eq!(out.scale(13, start), Some(2.0));
    }

    // -----------------------------------------------------------------------
    // visible_tiles
    // -----------------------------------------------------------------------

    #[test]
    fn visible_tiles_includes_current_and_fallback() {
        let mut state = MapTilesState::new();
        state.fallback_zoom = Some(13);
        state
            .loaded_tiles
            .insert(TileCoordinate { z: 14, x: 2, y: 3 }, blank_image());
        state
            .loaded_tiles
            .insert(TileCoordinate { z: 13, x: 1, y: 1 }, blank_image());
        state
            .loaded_tiles
            .insert(TileCoordinate { z: 9, x: 0, y: 0 }, blank_image());
        let tiles = state.visible_tiles(14);
        assert_eq!(tiles.len(), 2);
    }

    #[test]
    fn visible_tiles_scales_fallback_geometry() {
        let mut state = MapTilesState::new();
        state.fallback_zoom = Some(13);
        state
            .loaded_tiles
            .insert(TileCoordinate { z: 13, x: 2, y: 3 }, blank_image());
        let tiles = state.visible_tiles(14);
        assert_eq!(tiles.len(), 1);
        let tile = &tiles[0];
        // render_zoom (14) is one above tile zoom (13): scale = 2.
        let unit = MAP_TILE_SIZE_PX as f32 * 2.0;
        assert!((tile.size - unit).abs() < f32::EPSILON);
        assert!((tile.x - 2.0 * unit).abs() < f32::EPSILON);
        assert!((tile.y - 3.0 * unit).abs() < f32::EPSILON);
    }

    // -----------------------------------------------------------------------
    // request_visible_tiles (offline paths)
    // -----------------------------------------------------------------------

    #[test]
    fn request_visible_tiles_promotes_cached_tiles_without_spawning() {
        let _guard = lock_osm_env();
        // Any accidental spawn fails fast instead of hitting the real OSM host.
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", "http://127.0.0.1:1") };
        let mut state = MapTilesState::new();
        state.update_visible_size(256.0, 256.0, 3);
        state.center_on_location(0.0, 0.0, 3);
        // Out-of-world coords are never requested, so caching them is harmless.
        let (min_x, min_y, max_x, max_y, _) = state.visible_tile_bounds(3, 3);
        for x in min_x..max_x {
            for y in min_y..max_y {
                state
                    .tile_cache
                    .insert(TileCoordinate { z: 3, x, y }, blank_image());
            }
        }
        // With no fallback zoom, a loaded tile from another zoom is dropped.
        state.fallback_zoom = None;
        state
            .loaded_tiles
            .insert(TileCoordinate { z: 2, x: 0, y: 0 }, blank_image());
        state.request_visible_tiles(3, "agent");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert!(state.loading_tiles.is_empty());
        assert!(!state.loaded_tiles.is_empty());
        assert!(state.loaded_tiles.keys().all(|c| c.z == 3));
    }

    #[test]
    fn request_visible_tiles_evicts_distant_zoom_when_cache_large() {
        let _guard = lock_osm_env();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", "http://127.0.0.1:1") };
        let mut state = MapTilesState::new();
        state.update_visible_size(256.0, 256.0, 14);
        state.center_on_location(0.0, 0.0, 14);
        // >500 cached tiles at a far-away zoom (|z - 14| > 2) trigger eviction.
        for i in 0..600_isize {
            state
                .tile_cache
                .insert(TileCoordinate { z: 3, x: i, y: 0 }, blank_image());
        }
        // Pre-fill the actual visible coords so the request needs no network.
        let (min_x, min_y, max_x, max_y, _) = state.visible_tile_bounds(14, 14);
        for x in min_x..max_x {
            for y in min_y..max_y {
                state
                    .tile_cache
                    .insert(TileCoordinate { z: 14, x, y }, blank_image());
            }
        }
        state.request_visible_tiles(14, "agent");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert!(state.tile_cache.keys().all(|c| c.z >= 12 && c.z <= 16));
        assert!(state.loading_tiles.is_empty());
    }

    #[test]
    fn request_visible_tiles_keeps_fallback_zoom_tiles_in_view() {
        let _guard = lock_osm_env();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", "http://127.0.0.1:1") };
        let mut state = MapTilesState::new();
        state.update_visible_size(256.0, 256.0, 4);
        state.center_on_location(0.0, 0.0, 4);
        state.fallback_zoom = Some(3);
        let (fmin_x, fmin_y, _, _, _) = state.visible_tile_bounds(4, 3);
        let in_view = TileCoordinate {
            z: 3,
            x: fmin_x.max(0),
            y: fmin_y.max(0),
        };
        // Zoom 3 is 8 tiles wide, so x = 8 is past the world edge.
        let off_view = TileCoordinate { z: 3, x: 8, y: 0 };
        let other_zoom = TileCoordinate { z: 9, x: 0, y: 0 };
        for coord in [in_view, off_view, other_zoom] {
            state.loaded_tiles.insert(coord, blank_image());
        }
        let (min_x, min_y, max_x, max_y, _) = state.visible_tile_bounds(4, 4);
        for x in min_x..max_x {
            for y in min_y..max_y {
                state
                    .tile_cache
                    .insert(TileCoordinate { z: 4, x, y }, blank_image());
            }
        }
        // A visible tile already in flight is skipped, not re-requested.
        let pending = TileCoordinate {
            z: 4,
            x: min_x,
            y: min_y,
        };
        state.loading_tiles.insert(pending);
        // Blank agent falls back to the default user agent.
        state.request_visible_tiles(4, "   ");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert!(state.loaded_tiles.contains_key(&in_view));
        assert!(!state.loaded_tiles.contains_key(&off_view));
        assert!(!state.loaded_tiles.contains_key(&other_zoom));
        assert!(!state.loaded_tiles.contains_key(&pending));
        assert_eq!(state.loading_tiles.len(), 1);
    }

    #[test]
    fn request_visible_tiles_skips_coords_outside_world() {
        let _guard = lock_osm_env();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", "http://127.0.0.1:1") };
        let mut state = MapTilesState::new();
        // Viewport wider than the zoom-0 world, so bounds start below zero.
        state.update_visible_size(512.0, 512.0, 0);
        state.center_on_location(0.0, 0.0, 0);
        let (min_x, _, _, _, _) = state.visible_tile_bounds(0, 0);
        assert!(min_x < 0);
        let only = TileCoordinate { z: 0, x: 0, y: 0 };
        state.tile_cache.insert(only, blank_image());
        state.request_visible_tiles(0, "agent");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert!(state.loading_tiles.is_empty());
        assert_eq!(state.loaded_tiles.len(), 1);
        assert!(state.loaded_tiles.contains_key(&only));
    }

    #[test]
    fn poll_loaded_tiles_ignores_errors_for_other_zoom() {
        let mut state = MapTilesState::new();
        let coord = TileCoordinate { z: 9, x: 1, y: 1 };
        state.loading_tiles.insert(coord);
        state
            .tile_result_tx
            .send(TileLoadResult {
                coord,
                style: TileStyle::Dark,
                frame: None,
                error: Some("stale".to_string()),
            })
            .unwrap();
        let (changed, err) = state.poll_loaded_tiles(14, false);
        assert!(!changed);
        assert!(err.is_none());
        assert!(!state.loading_tiles.contains(&coord));
    }

    #[test]
    fn set_disk_cache_none_disables_cache() {
        let mut state = MapTilesState::new();
        state.set_disk_cache(None, 1234);
        assert!(state.disk_cache.is_none());
        assert_eq!(state.disk_cache_max_bytes, 1234);
    }

    #[test]
    fn view_px_to_lat_lon_inverts_the_projection() {
        let mut tiles = MapTilesState::new();
        tiles.center_on_location(42.9, 17.1, 18);
        let (x, y) = tiles.lat_lon_to_view_px(42.901, 17.102, 18);
        let (lat, lon) = tiles.view_px_to_lat_lon(x, y, 18);
        assert!((lat - 42.901).abs() < 1e-6 && (lon - 17.102).abs() < 1e-6);
    }

    #[test]
    fn lat_lon_to_view_px_matches_world_projection() {
        let mut state = MapTilesState::new();
        state.update_visible_size(800.0, 600.0, 10);
        state.center_on_location(45.0, 15.0, 10);
        let (wx, wy) = lat_lon_to_world_px_f64(45.0, 15.0, 10);
        assert_eq!(
            state.lat_lon_to_view_px(45.0, 15.0, 10),
            state.world_to_view(wx, wy)
        );
    }

    #[test]
    fn load_osm_tile_cached_reports_connection_failure() {
        let _guard = lock_osm_env();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", "http://127.0.0.1:1") };
        let coord = TileCoordinate { z: 3, x: 1, y: 2 };
        let err = load_osm_tile_cached(Client::new(), coord, "agent", None, 0)
            .expect_err("nothing listens on port 1");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert!(format!("{err:#}").contains("tile request failed"));
    }

    // -----------------------------------------------------------------------
    // load_osm_tile_cached (network via mockito) + disk cache
    // -----------------------------------------------------------------------

    #[test]
    fn load_osm_tile_cached_fetches_from_network() {
        let _guard = lock_osm_env();
        let mut server = mockito::Server::new();
        let png = solid_png(8, 8, [1, 2, 3, 255]);
        let mock = server
            .mock("GET", "/3/1/2.png")
            .with_status(200)
            .with_header("content-type", "image/png")
            .with_body(png)
            .create();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", server.url()) };
        let coord = TileCoordinate { z: 3, x: 1, y: 2 };
        let frame =
            load_osm_tile_cached(Client::new(), coord, "agent", None, 0).expect("network ok");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        mock.assert();
        assert_eq!(frame.width, MAP_TILE_SIZE_PX as u32);
        assert_eq!(frame.height, MAP_TILE_SIZE_PX as u32);
    }

    #[test]
    fn load_osm_tile_cached_maps_http_error() {
        let _guard = lock_osm_env();
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/3/1/2.png")
            .with_status(500)
            .with_body("nope")
            .create();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", server.url()) };
        let coord = TileCoordinate { z: 3, x: 1, y: 2 };
        let err =
            load_osm_tile_cached(Client::new(), coord, "agent", None, 0).expect_err("should fail");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        mock.assert();
        assert!(format!("{err:#}").contains("non-success"));
    }

    #[test]
    fn load_osm_tile_cached_uses_disk_cache_hit() {
        let _guard = lock_osm_env();
        let app = third_eye_client::storage::AppStore::open_in_memory().unwrap();
        let store = app.tile_cache().clone();
        let png = solid_png(8, 8, [9, 9, 9, 255]);
        store.put_tile(3, 1, 2, &png).unwrap();
        // Unreachable URL proves the disk hit short-circuits the network.
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", "http://127.0.0.1:1") };
        let coord = TileCoordinate { z: 3, x: 1, y: 2 };
        let frame = load_osm_tile_cached(Client::new(), coord, "agent", Some(&store), 1_000_000)
            .expect("disk hit");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert_eq!(frame.width, MAP_TILE_SIZE_PX as u32);
    }

    #[test]
    fn load_osm_tile_cached_persists_to_disk() {
        let _guard = lock_osm_env();
        let app = third_eye_client::storage::AppStore::open_in_memory().unwrap();
        let store = app.tile_cache().clone();
        let mut server = mockito::Server::new();
        let png = solid_png(8, 8, [4, 5, 6, 255]);
        let mock = server
            .mock("GET", "/5/3/7.png")
            .with_status(200)
            .with_body(png)
            .create();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", server.url()) };
        let coord = TileCoordinate { z: 5, x: 3, y: 7 };
        assert!(store.get_tile(5, 3, 7).unwrap().is_none());
        let _frame = load_osm_tile_cached(Client::new(), coord, "agent", Some(&store), 10_000_000)
            .expect("network ok");
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        mock.assert();
        assert!(store.get_tile(5, 3, 7).unwrap().is_some());
    }

    #[test]
    fn request_visible_tiles_spawns_loaders_and_poll_applies() {
        let _guard = lock_osm_env();
        let mut server = mockito::Server::new();
        let png = solid_png(8, 8, [7, 7, 7, 255]);
        let _mock = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(200)
            .with_body(png)
            .create();
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::set_var("OSM_TILES_URL", server.url()) };
        let mut state = MapTilesState::new();
        state.update_visible_size(256.0, 256.0, 3);
        state.center_on_location(0.0, 0.0, 3);
        state.request_visible_tiles(3, "agent");
        let mut changed = false;
        for _ in 0..200 {
            let (c, _err) = state.poll_loaded_tiles(3, false);
            changed |= c;
            if state.loading_tiles.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let drained_empty = state.loading_tiles.is_empty();
        // Only clear the override once every loader thread has finished, so no
        // straggler can fall back to the real OSM host.
        // SAFETY: env access serialised by OSM_ENV_LOCK.
        unsafe { std::env::remove_var("OSM_TILES_URL") };
        assert!(drained_empty, "loaders did not finish in time");
        assert!(changed);
        assert!(!state.loaded_tiles.is_empty());
    }

    // -----------------------------------------------------------------------
    // CoreLocation (macOS)
    // -----------------------------------------------------------------------

    #[cfg(target_os = "macos")]
    #[test]
    fn corelocation_status_label_covers_all_branches() {
        assert_eq!(
            corelocation_status_label(CLAuthorizationStatus::NotDetermined),
            "NotDetermined"
        );
        assert_eq!(
            corelocation_status_label(CLAuthorizationStatus::Denied),
            "Denied"
        );
        assert_eq!(
            corelocation_status_label(CLAuthorizationStatus::Restricted),
            "Restricted"
        );
        assert_eq!(
            corelocation_status_label(CLAuthorizationStatus::AuthorizedWhenInUse),
            "AuthorizedWhenInUse"
        );
        assert_eq!(
            corelocation_status_label(CLAuthorizationStatus::AuthorizedAlways),
            "AuthorizedAlways"
        );
        assert_eq!(
            corelocation_status_label(CLAuthorizationStatus(99)),
            "Unknown"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn corelocation_debug_status_handles_uninitialized_manager() {
        let map = MapState::default();
        let text = corelocation_debug_status(&map);
        assert!(text.contains("manager_initialized=false"));
        assert!(text.contains("ManagerNotInitialized"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn check_corelocation_warmup_fix_returns_none_without_manager() {
        let map = MapState::default();
        assert!(check_corelocation_warmup_fix(&map).is_none());
    }
}
