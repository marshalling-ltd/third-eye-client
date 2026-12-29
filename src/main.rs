#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::module_name_repetitions,
    clippy::doc_markdown,
    clippy::needless_pass_by_value,
    clippy::similar_names,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    clippy::items_after_statements,
    clippy::unreadable_literal
)]

mod aoi_draw;
mod aoi_list;
mod aoi_panel;
mod fire_groups;
mod map;
mod scroll_zoom;

use std::cell::RefCell;
use std::fmt::Write;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::fire_groups::{PlacedFire, group_fires, short_count};
use anyhow::{Context, Result};
use map::{
    DEFAULT_OSM_TILE_USER_AGENT, DEFAULT_ZOOM, MAX_ZOOM, MIN_ZOOM, MapState, MapTilesState,
    RgbaFrame, TileStyle, ViewportAnimation, ZoomAnimation, compute_scale_bar, ease_out_cubic,
    haversine_m, rgba_frame_to_slint_image,
};
#[cfg(target_os = "macos")]
use map::{
    check_corelocation_warmup_fix, corelocation_debug_status, prime_corelocation_at_startup,
};
use reqwest::Url;
use serde::Deserialize;
use slint::{ComponentHandle, ModelRc, VecModel};
use third_eye_client::camera::{
    CameraApiClient, CameraTimeouts, MediaInfo, MediaScene, PhotoFormat,
};
use third_eye_client::formatting::format_ms_minutes_in;
use third_eye_client::formatting::{
    build_media_download_url, format_bytes, format_epoch_ms_datetime, format_lat_lon_hemisphere,
    format_relative_age, is_image_name, is_video_name, parse_stale_timeout_ms,
};
use third_eye_client::network::{
    AddressSetup, HostOs, LinkWatcher, RovLink, address_setup, address_setup_hint,
    describe_rov_link, format_local_ipv4_summary, local_ipv4_addresses, network_signature,
    parse_host_from_http_base, plan_link_binding, rtsp_url_is_independent_of_rov_link,
    select_rov_link, snapshot_has_rov_subnet_address, snapshot_interfaces, suggest_client_ip,
};
use third_eye_client::nmea::{
    GpsProtocol, NmeaGpsState, canonical_serial_port_name, find_nmea_serial_port_index,
    new_serial_ports, pick_default_nmea_serial_port,
};
use third_eye_client::rov_status::{
    ROV_STATUS_PACKET_ID, ROV_STATUS_PACKET_TYPE, ROV_STATUS_UDP_PORT, Status as RovUdpStatus,
    UdpStatusState,
};
use third_eye_client::rtsp_forwarder::{RtspForwarder, http_host_header, start_url_forwarder};
use third_eye_client::storage::AppStore;
use third_eye_client::storage::aoi_list::AoiListItem;
use third_eye_client::storage::api::ApiError;
use third_eye_client::storage::config::{ClientConfig, ClientConfigDefaults, keys as config_keys};
use third_eye_client::storage::devices::DeviceSummary;
use third_eye_client::storage::media::{
    CaptureMetadata as StoredCaptureMetadata, LocalMediaRecord, MediaStore, build_capture_text,
    build_details_text, build_info_subtitle, download_to_local, origin_label, state_label,
};
use third_eye_client::storage::nearby_cache::{
    CachedNearby, expire_fires, fire_cutoff_ms, merge_nearby,
};
use third_eye_client::storage::search::{
    FIRE_LOOKBACK_HOURS, FireCount, MAX_FIRES_PER_SEARCH, MAX_SEARCH_RADIUS_M, MIN_SEARCH_RADIUS_M,
    NearbyKind, NearbyResource,
};
use third_eye_client::update_check::{
    GithubReleaseAsset, normalize_release_tag, parse_version_triplet,
    pick_download_url_for_platform,
};
use third_eye_openapi::models::{
    CaptureDefaults, ChasingM2SConfiguration, HttpConfig, NetworkConfig, PacketFilter, RtspConfig,
    RtspCredentials, UdpStatusConfig,
};

const DEFAULT_TEST_RTSP: &str = "rtsp://admin:admin@127.0.0.1:8554/stream";
const DEFAULT_ROV_RTSP: &str = "rtsp://admin:admin@192.168.1.88:8554/stream/0/0";
const DEFAULT_ROV_HTTP_BASE: &str = "http://192.168.1.88";
const DEFAULT_SERVER_BASE_URL: &str = "https://third-eye.marshalling.eu";
const DEFAULT_ROV_CLIENT_IP: &str = "192.168.1.103";
const DEFAULT_ROV_CLIENT_NETMASK: &str = "255.255.255.0";
const DEFAULT_ROV_UDP_BIND_HOST: &str = "0.0.0.0";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_LICENSE: &str = env!("CARGO_PKG_LICENSE");
const GITHUB_RELEASES_API_URL: &str =
    "https://api.github.com/repos/marshalling-ltd/third-eye-client/releases?per_page=30";
const UPDATE_CHECK_USER_AGENT: &str = "third-eye-client-update-check";
const AUTO_UPDATE_CHECK_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;
// How often the Map screen re-fetches nearby AOI/POI/Intermagnet
// resources from the server while it stays open (see `maybe_start_nearby_fetch`).
const NEARBY_REFRESH_INTERVAL_MS: i64 = 60_000;
// The map view must stay put this long before an out-of-coverage pan/zoom
// triggers a new nearby fetch, so a drag doesn't fire a request per frame.
const NEARBY_VIEW_SETTLE_MS: i64 = 400;
// Fetches cover this much more than the visible circle, so small pans and
// zoom-outs stay inside the already-fetched area.
const NEARBY_FETCH_MARGIN: f64 = 1.25;
// Longest edge, in pixels, an AOI image is downscaled to before display.
const AOI_IMAGE_MAX_EDGE_PX: u32 = 1024;
// How often a signed-in but idle app exercises its refresh cookie to keep the
// session alive (see `maybe_keep_session_alive`). Well under any plausible
// refresh-token lifetime, and cheap: it only performs a network round-trip when
// the access token is actually due for renewal.
const SESSION_KEEPALIVE_INTERVAL_MS: i64 = 15 * 60 * 1000;

slint::include_modules!();

fn detect_running_build_info() -> String {
    let exe = std::env::current_exe().map_or_else(
        |_| "<unknown executable>".to_string(),
        |path| path.display().to_string(),
    );
    format!("v{APP_VERSION} • {exe}")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Map,
    Stream,
    Media,
    Nmea,
    /// Account + Devices + Settings (see `ui/pages/profile/profile_page.slint`).
    /// RTSP/ROV/app configuration (formerly its own top-level screen) now
    /// lives inside Profile's Settings tab, since it's no longer reachable
    /// via a native menu bar.
    Profile,
}

impl Screen {
    const fn index(self) -> i32 {
        match self {
            Self::Map => 0,
            Self::Stream => 1,
            Self::Media => 2,
            Self::Nmea => 3,
            Self::Profile => 4,
        }
    }
}

#[derive(Clone)]
struct AppConfig {
    rtsp_url: String,
    rov_http_base: String,
    rov_status_udp_bind_host: String,
    rov_status_udp_port: String,
    osm_tile_user_agent: String,
    server_base_url: String,
    rov_network_interface: String,
    nmea_gps_port: String,
    nmea_gps_mode: String,
    nmea_serial_port: String,
    nmea_server_host: String,
    nmea_server_port: String,
    nmea_stale_timeout: String,
    nmea_gps_protocol: String,
    use_saved_map_tiles: String,
    max_tile_storage_mb: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            rtsp_url: DEFAULT_TEST_RTSP.to_owned(),
            rov_http_base: DEFAULT_ROV_HTTP_BASE.to_owned(),
            rov_status_udp_bind_host: default_rov_udp_bind_host(),
            rov_status_udp_port: ROV_STATUS_UDP_PORT.to_string(),
            osm_tile_user_agent: DEFAULT_OSM_TILE_USER_AGENT.to_owned(),
            server_base_url: DEFAULT_SERVER_BASE_URL.to_owned(),
            rov_network_interface: String::new(),
            nmea_gps_port: "11123".to_string(),
            nmea_gps_mode: "0".to_string(),
            nmea_serial_port: String::new(),
            nmea_server_host: String::new(),
            nmea_server_port: "11123".to_string(),
            nmea_stale_timeout: "10".to_string(),
            nmea_gps_protocol: "0".to_string(),
            use_saved_map_tiles: "false".to_string(),
            max_tile_storage_mb: "1024".to_string(),
        }
    }
}

impl AppConfig {
    fn parse_rov_status_udp_port(&self) -> Result<u16> {
        let port_text = self.rov_status_udp_port.trim();
        let port = port_text
            .parse::<u16>()
            .context("ROV telemetry UDP port must be a number between 1 and 65535")?;
        if port == 0 {
            anyhow::bail!("ROV telemetry UDP port must be between 1 and 65535");
        }
        Ok(port)
    }

    fn to_client_config(&self) -> ClientConfig {
        ClientConfig {
            rtsp_url: self.rtsp_url.clone(),
            rov_http_base: self.rov_http_base.clone(),
            rov_udp_bind_host: self.rov_status_udp_bind_host.clone(),
            rov_udp_port: self.rov_status_udp_port.clone(),
            osm_tile_user_agent: self.osm_tile_user_agent.clone(),
            server_base_url: self.server_base_url.clone(),
            rov_network_interface: self.rov_network_interface.clone(),
            nmea_gps_port: self.nmea_gps_port.clone(),
            nmea_gps_mode: self.nmea_gps_mode.clone(),
            nmea_serial_port: self.nmea_serial_port.clone(),
            nmea_server_host: self.nmea_server_host.clone(),
            nmea_server_port: self.nmea_server_port.clone(),
            nmea_stale_timeout: self.nmea_stale_timeout.clone(),
            nmea_gps_protocol: self.nmea_gps_protocol.clone(),
            use_saved_map_tiles: self.use_saved_map_tiles.clone(),
            max_tile_storage_mb: self.max_tile_storage_mb.clone(),
        }
    }

    fn from_client_config(config: ClientConfig) -> Self {
        Self {
            rtsp_url: config.rtsp_url,
            rov_http_base: config.rov_http_base,
            rov_status_udp_bind_host: config.rov_udp_bind_host,
            rov_status_udp_port: config.rov_udp_port,
            osm_tile_user_agent: config.osm_tile_user_agent,
            server_base_url: config.server_base_url,
            rov_network_interface: config.rov_network_interface,
            nmea_gps_port: config.nmea_gps_port,
            nmea_gps_mode: config.nmea_gps_mode,
            nmea_serial_port: config.nmea_serial_port,
            nmea_server_host: config.nmea_server_host,
            nmea_server_port: config.nmea_server_port,
            nmea_stale_timeout: config.nmea_stale_timeout,
            nmea_gps_protocol: config.nmea_gps_protocol,
            use_saved_map_tiles: config.use_saved_map_tiles,
            max_tile_storage_mb: config.max_tile_storage_mb,
        }
    }

    fn use_saved_map_tiles(&self) -> bool {
        self.use_saved_map_tiles.trim().eq_ignore_ascii_case("true")
    }

    fn max_tile_storage_bytes(&self) -> u64 {
        self.max_tile_storage_mb
            .trim()
            .parse::<u64>()
            .unwrap_or(1024)
            .saturating_mul(1024 * 1024)
    }

    fn parse_nmea_gps_port(&self) -> Result<u16> {
        let port_text = self.nmea_gps_port.trim();
        let port = port_text
            .parse::<u16>()
            .context("GPS port must be a number between 1 and 65535")?;
        if port == 0 {
            anyhow::bail!("GPS port must be between 1 and 65535");
        }
        Ok(port)
    }

    /// Returns the configured interface name if non-empty, or `None` to let
    /// the OS decide routing.
    fn rov_interface(&self) -> Option<&str> {
        let trimmed = self.rov_network_interface.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }
}

fn client_config_defaults() -> (String, ClientConfigDefaults<'static>) {
    let udp_bind_host = default_rov_udp_bind_host();
    // Leak the default bind host so we can hand out a `&'static str` into
    // `ClientConfigDefaults`. This is called once at startup.
    let udp_bind_static: &'static str = Box::leak(udp_bind_host.into_boxed_str());
    let defaults = ClientConfigDefaults {
        rtsp_url: DEFAULT_TEST_RTSP,
        rov_http_base: DEFAULT_ROV_HTTP_BASE,
        rov_udp_bind_host: udp_bind_static,
        rov_udp_port: UDP_PORT_DEFAULT_STR,
        osm_tile_user_agent: DEFAULT_OSM_TILE_USER_AGENT,
        server_base_url: DEFAULT_SERVER_BASE_URL,
        rov_network_interface: "",
        nmea_gps_port: "11123",
        nmea_gps_mode: "0",
        nmea_serial_port: "",
        nmea_server_host: "",
        nmea_server_port: "11123",
        nmea_stale_timeout: "10",
        nmea_gps_protocol: "0",
        use_saved_map_tiles: "false",
        max_tile_storage_mb: "1024",
    };
    (udp_bind_static.to_owned(), defaults)
}

// String form of `ROV_STATUS_UDP_PORT` known at compile time for use with
// `ClientConfigDefaults` (which stores `&'static str`).
const UDP_PORT_DEFAULT_STR: &str = "8500";
const _: () = {
    // Compile-time check that the string matches the real constant. If the
    // constant ever changes, this will prevent a silent drift.
    assert!(ROV_STATUS_UDP_PORT == 8500);
};

fn default_rov_udp_bind_host() -> String {
    DEFAULT_ROV_UDP_BIND_HOST.to_owned()
}

#[derive(Default)]
struct AuthUiState {
    email: String,
    password: String,
    status_text: String,
    signed_in_as: String,
    is_signed_in: bool,
    /// Admins can draw AOIs. Only meaningful while signed in.
    is_admin: bool,
}

/// View-model backing the Media screen. Lives in `ThirdEyeState`.
struct MediaUiState {
    rows: Vec<LocalMediaRecord>,
    status_text: String,
    /// `(media_id, name)` of the currently-selected row, if any.
    selected: Option<(String, String)>,
    /// Pre-rendered detail strings for the right-hand panel.
    details_text: String,
    capture_text: String,
    has_capture_meta: bool,
    local_path: String,
    /// True while a background download is in flight.
    download_in_progress: bool,
    /// True while a ROV refresh HTTP request is in flight.
    refresh_in_progress: bool,
    /// True while a capture + metadata-attach is in flight.
    capture_in_progress: bool,
    /// Sender half of the persistent media-event channel.  Cloned into
    /// background threads so they can post results back to the UI loop.
    event_tx: mpsc::Sender<MediaEvent>,
    /// Receiver polled every frame by the timer callback.
    event_rx: mpsc::Receiver<MediaEvent>,
    /// Loaded preview image for the selected media (images only).
    preview_image: Option<slint::Image>,
    /// Cache of thumbnail images keyed by media name.
    thumbnail_cache: std::collections::HashMap<String, slint::Image>,
    /// True when the selected media row has `deleted_on_rov` set, meaning
    /// the file no longer exists on the ROV camera.
    selected_deleted_on_rov: bool,
    /// Active media playback stream (ffmpeg decoding an MP4 from the ROV).
    media_stream_controller: Option<StreamController>,
    media_stream_event_rx: Option<Receiver<StreamEvent>>,
    media_stream_active: bool,
    media_stream_frames: u64,
    /// Structured capture-overlay short strings.
    capture_depth: String,
    capture_temp: String,
    capture_heading: String,
    capture_attitude: String,
    capture_coords: String,
    capture_battery: String,
    /// Compact subtitle: "793 KB \u{2022} image/jpeg \u{2022} 1920\u{00d7}1080"
    info_subtitle: String,
    /// Formatted capture date/time for the selected media.
    capture_datetime: String,
}

impl MediaUiState {
    fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            rows: Vec::new(),
            status_text: String::new(),
            selected: None,
            details_text: String::new(),
            capture_text: String::new(),
            has_capture_meta: false,
            local_path: String::new(),
            download_in_progress: false,
            refresh_in_progress: false,
            capture_in_progress: false,
            selected_deleted_on_rov: false,
            event_tx,
            event_rx,
            preview_image: None,
            thumbnail_cache: std::collections::HashMap::new(),
            media_stream_controller: None,
            media_stream_event_rx: None,
            media_stream_active: false,
            media_stream_frames: 0,
            capture_depth: String::new(),
            capture_temp: String::new(),
            capture_heading: String::new(),
            capture_attitude: String::new(),
            capture_coords: String::new(),
            capture_battery: String::new(),
            info_subtitle: String::new(),
            capture_datetime: String::new(),
        }
    }

    fn poll_media_stream(&mut self) -> Option<RgbaFrame> {
        let mut disconnected = false;
        let mut latest_frame = None;
        if let Some(rx) = &self.media_stream_event_rx {
            loop {
                match rx.try_recv() {
                    Ok(StreamEvent::Frame(frame)) => {
                        latest_frame = Some(frame);
                        self.media_stream_frames = self.media_stream_frames.saturating_add(1);
                    }
                    Ok(StreamEvent::Status(_) | StreamEvent::Error(_)) => {}
                    Ok(StreamEvent::Ended) | Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
        }
        if disconnected {
            if let Some(mut controller) = self.media_stream_controller.take() {
                controller.stop();
            }
            self.media_stream_event_rx = None;
            self.media_stream_active = false;
        }
        latest_frame
    }

    fn stop_media_stream(&mut self) {
        if let Some(mut controller) = self.media_stream_controller.take() {
            controller.stop();
        }
        self.media_stream_event_rx = None;
        self.media_stream_active = false;
        self.media_stream_frames = 0;
    }
}

/// View-model backing the Devices screen (Phase 3 List+Detail page). Lives
/// in `ThirdEyeState`.
///
/// Unlike `MediaUiState`/`UpdateUiState`, devices calls run synchronously on
/// the UI thread inside their callback handlers (matching the existing
/// `sign_in`/`sign_out` precedent in this file, which also block on the
/// generated API's own internal Tokio runtime) rather than via a background
/// thread + event channel, since they are short REST round-trips.
struct DevicesUiState {
    rows: Vec<DeviceSummary>,
    status_text: String,
    /// Which row is focused/shown in the detail pane (a UI-only concept).
    selected_id: Option<String>,
    /// Which device the user has picked as their *active* device: this is
    /// what Map / Live Stream use, persisted in `devices_cache` (see
    /// `storage::devices::DeviceCacheStore`) so it and the ROV connection
    /// itself keep working offshore even with no internet access to the
    /// third-eye server.
    active_device_id: Option<String>,
}

impl DevicesUiState {
    /// Hydrates from the local cache (not the network) so the Profile >
    /// Devices screen and the active-device choice are available
    /// immediately at startup, before (or without) any server refresh.
    fn new(store: &AppStore) -> Self {
        let rows = store.device_cache().list_cached().unwrap_or_else(|err| {
            eprintln!("failed to load cached devices, starting empty: {err:#}");
            Vec::new()
        });
        let active_device_id = store
            .device_cache()
            .selected()
            .ok()
            .flatten()
            .map(|device| device.id);
        let status_text = if rows.is_empty() {
            "No devices loaded yet. Sign in and click \"Refresh\".".to_string()
        } else {
            format!("{} device(s) (cached locally).", rows.len())
        };
        Self {
            rows,
            status_text,
            selected_id: None,
            active_device_id,
        }
    }

    fn selected(&self) -> Option<&DeviceSummary> {
        let id = self.selected_id.as_deref()?;
        self.rows.iter().find(|row| row.id == id)
    }

    /// The device currently marked active (used to label the Live Stream /
    /// Map connection).
    fn active(&self) -> Option<&DeviceSummary> {
        let id = self.active_device_id.as_deref()?;
        self.rows.iter().find(|row| row.id == id)
    }
}

/// Messages sent from background worker threads back to the UI loop.
enum MediaEvent {
    Download {
        name: String,
        result: Result<std::path::PathBuf, String>,
    },
    Refresh {
        status_text: String,
    },
    Capture {
        capture_msg: String,
        attached_text: String,
    },
    Delete {
        status_text: String,
    },
    ListMedias {
        rov_info: String,
    },
}

struct UpdateUiState {
    status_text: String,
    current_version: String,
    latest_version: String,
    download_url: String,
    update_available: bool,
    check_in_progress: bool,
    next_auto_check_at_ms: i64,
    event_tx: mpsc::Sender<UpdateEvent>,
    event_rx: mpsc::Receiver<UpdateEvent>,
}

impl UpdateUiState {
    fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let current_version = APP_VERSION.to_owned();
        Self {
            status_text: format!("Installed version {current_version}."),
            current_version: current_version.clone(),
            latest_version: current_version,
            download_url: String::new(),
            update_available: false,
            check_in_progress: false,
            next_auto_check_at_ms: 0,
            event_tx,
            event_rx,
        }
    }
}

enum UpdateEvent {
    CheckFinished {
        result: Result<UpdateCheckResult, String>,
    },
}

struct UpdateCheckResult {
    latest_version: String,
    update_available: bool,
    download_url: String,
}

/// View-model backing the Map screen's "nearby resources" overlay
/// (AOI/POI/Intermagnet analysis pins pulled live from `/api/v1/search`).
/// Session-only: never persisted to `AppStore`/SQLite, so it naturally
/// resets whenever the app restarts.
/// `(items_version, zoom, view origin)`: what the map's pins depend on.
type PinsKey = (u64, u32, (f64, f64));

struct NearbyResourcesState {
    /// Bump `items_version` on every change, so the map rebuilds its pins.
    items: Vec<NearbyResource>,
    items_version: u64,
    /// `(items_version, zoom, view origin)` the map's pins were last built
    /// for: rebuilding thousands of fire pins on every tile load or pan is
    /// what made the map slow, see `apply_map_runtime_to_ui`.
    pins_built_for: std::cell::Cell<Option<PinsKey>>,
    /// True while a background fetch is in flight (avoids piling up
    /// overlapping requests if the server is slow to respond).
    fetch_in_progress: bool,
    /// Unix-ms deadline before which another fetch won't be started, even if
    /// the user re-enters the Map screen (see `NEARBY_REFRESH_INTERVAL_MS`).
    next_fetch_at_ms: i64,
    /// Circle `(lat, lon, radius_m)` covered by the last successful fetch.
    /// Results are merged into `items` and a new fetch only happens when the
    /// visible map area leaves this circle (or the periodic refresh is due).
    covered: Option<(f64, f64, f64)>,
    /// Whether that fetch was for a view too wide for single fires, which
    /// were then not fetched.
    covered_wide: bool,
    /// Fires counted worldwide, shown while the view is that wide.
    world_fires: Vec<FireCount>,
    /// When they were fetched (Unix ms).
    world_fires_at_ms: i64,
    /// No fetch is started before this time after a failed one, so a
    /// persistent error isn't retried on every settled pan.
    backoff_until_ms: i64,
    /// Last observed out-of-coverage view and when it was first seen
    /// (settle debounce, see `NEARBY_VIEW_SETTLE_MS`).
    settling_view: Option<((f64, f64, f64), i64)>,
    /// Decoded RGB overlay per AOI id, tagged with the analysis id it was
    /// decoded from so an unchanged image is not decoded again.
    aoi_images: std::collections::HashMap<String, (String, slint::Image)>,
    /// Human-readable status shown in a small Map badge, so it's
    /// visible from the running app (not just stderr) whether/why the
    /// `/api/v1/search` call did or didn't fire (e.g. not signed in yet, in
    /// flight, last result, or last error).
    status_text: String,
    /// One-time "show my resources" positioning, see `maybe_start_home_view`.
    home_view: HomeView,
    /// When the shown items were fetched, while they come from the offline
    /// cache (`start_nearby_cache_load`); `None` once a search succeeded.
    saved_at_ms: Option<i64>,
    /// Next time `expire_old_fires` checks for fires no longer active.
    next_fire_expiry_ms: i64,
    event_tx: mpsc::Sender<NearbyEvent>,
    event_rx: mpsc::Receiver<NearbyEvent>,
}

/// Progress of pointing the map at the user's own resources when it opens
/// without a GPS fix. Runs once per app run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HomeView {
    NotStarted,
    InFlight,
    Done,
}

/// Closest zoom used when fitting the map to the user's resources, so a
/// single POI is shown with its surroundings rather than at street level.
const HOME_VIEW_MAX_ZOOM: u32 = 12;

impl NearbyResourcesState {
    fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            items: Vec::new(),
            items_version: 0,
            pins_built_for: std::cell::Cell::new(None),
            fetch_in_progress: false,
            next_fetch_at_ms: 0,
            covered: None,
            covered_wide: false,
            world_fires: Vec::new(),
            world_fires_at_ms: 0,
            backoff_until_ms: 0,
            aoi_images: std::collections::HashMap::new(),
            settling_view: None,
            status_text: "Nearby: sign in to see AOI/POI/Magnetograph/fire resources.".to_string(),
            home_view: HomeView::NotStarted,
            saved_at_ms: None,
            next_fire_expiry_ms: 0,
            event_tx,
            event_rx,
        }
    }
}

enum NearbyEvent {
    /// The offline cache, loaded once at startup.
    Cached {
        cached: CachedNearby,
        aoi_frames: std::collections::HashMap<String, RgbaFrame>,
    },
    /// Every resource of the user (no location), for `maybe_start_home_view`.
    Home {
        result: Result<Vec<NearbyResource>, ApiError>,
        /// Map offset and zoom when the lookup started: the result is only
        /// applied if the user hasn't moved the map since.
        view_at_start: ((f64, f64), u32),
    },
    Fetched {
        /// The circle `(lat, lon, radius_m)` this fetch searched.
        area: (f64, f64, f64),
        /// Carries the real `ApiError` (rather than a pre-formatted string) so
        /// the UI thread can tell a session-ending failure apart from a
        /// transient/offline one - see `note_api_error`.
        result: Result<Vec<NearbyResource>, ApiError>,
        /// Newly decoded RGB images, by AOI id (images the client already
        /// holds are not decoded again).
        aoi_frames: std::collections::HashMap<String, RgbaFrame>,
        /// `Some` when the (best-effort) fire lookup failed.
        fire_error: Option<String>,
        /// Fires the platform has in `area`; more than were fetched when the
        /// search hit `MAX_FIRES_PER_SEARCH`.
        fires_total: usize,
        /// Whether the view was too wide for single fires.
        wide: bool,
        /// The worldwide counts, if they were due.
        world_fires: Option<Vec<FireCount>>,
    },
}

/// Keeps a signed-in session usable indefinitely while the app is simply left
/// running. `ApiSession` already refreshes lazily on every server call, which
/// covers an active user; this covers the idle case, where a server that rotates
/// its refresh cookie would otherwise let the (un-exercised) cookie lapse and
/// silently sign the user out. Session-only, like `NearbyResourcesState`.
struct SessionKeepaliveState {
    /// True while a background refresh is in flight.
    in_progress: bool,
    /// Unix-ms deadline before which no further keepalive runs.
    next_check_at_ms: i64,
    event_tx: mpsc::Sender<SessionEvent>,
    event_rx: mpsc::Receiver<SessionEvent>,
}

impl SessionKeepaliveState {
    fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            in_progress: false,
            // Staggered rather than 0 so it doesn't pile onto the startup
            // device refresh, which already exercises the session.
            next_check_at_ms: 0,
            event_tx,
            event_rx,
        }
    }
}

enum SessionEvent {
    /// `Ok` carries no payload: the refreshed token is persisted by
    /// `AuthClient`, so only a failure is interesting to the UI.
    Refreshed { result: Result<(), ApiError> },
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GithubReleaseAsset>,
}

struct ThirdEyeState {
    active_screen: Screen,
    last_screen: Screen,
    // Guards the one-time startup tile load kicked off from the timer loop
    // in `fn main()`: true once we've invoked `navigate_map()` with
    // `content_panel`'s real, laid-out size (needed because Map is
    // the default screen and no explicit navigation click supplies that
    // size at cold start).
    map_initial_load_done: bool,
    suppress_next_map_flick: bool,
    /// Deadline (unix-ms) until which scroll/gesture (mouse-wheel, trackpad,
    /// touchscreen) zoom is "settling": further scroll/gesture zoom events are
    /// ignored until this passes or the new zoom's tiles have been applied.
    /// `0` means not engaged. See `scroll_zoom_allowed`.
    zoom_settle_until_ms: i64,
    scroll_zoom: scroll_zoom::ScrollZoom,
    /// Zoom level captured when the current pinch gesture starts.
    pinch_start_zoom: Option<u32>,
    /// Last discrete step applied during an active pinch gesture.
    /// Values are clamped to [-2, 2].
    pinch_last_step: i32,
    config: AppConfig,
    map: MapState,
    map_tiles: MapTilesState,
    rov_info: String,
    stream: StreamState,
    rov_status: UdpStatusState,
    nmea_gps: NmeaGpsState,
    nmea_serial_port_options: Vec<String>,
    nmea_serial_port_index: i32,
    /// What the OS knows about each listed serial port (device name, kind),
    /// keyed by canonical port name; shown next to the port in the dropdown.
    nmea_serial_descriptions: std::collections::HashMap<String, String>,
    /// When the poll timer last rescanned for serial ports / Bluetooth GPS devices.
    nmea_serial_last_poll: Option<Instant>,
    viewport_anim: Option<ViewportAnimation>,
    zoom_anim: Option<ZoomAnimation>,
    auth: AuthUiState,
    attached_metadata_text: String,
    /// Human-readable runtime identifier: version + executable path.
    running_build_info: String,
    /// Human-readable current tile cache size (e.g. "42.3 MB").
    tile_cache_size_text: String,
    /// When the tile cache size was last re-read while tiles were loading.
    tile_cache_size_refreshed: Option<Instant>,
    /// Tiles arrived since the cache size was last re-read.
    tile_cache_size_dirty: bool,
    media: MediaUiState,
    devices: DevicesUiState,
    /// Unix-ms timestamp of the last successful location fix.
    location_detected_at_ms: i64,
    /// Unix-ms timestamp when the user left the stream screen.
    /// `0` means we are on the stream screen (or never were).
    stream_left_at_ms: i64,
    /// Interface chosen for the ROV, even if it has no IPv4 address on the
    /// ROV's network yet (`rov_network_interface` is only set once it has).
    rov_detected_interface: String,
    /// How this computer currently reaches the ROV (`None` = not found).
    rov_link: Option<RovLink>,
    /// Status line describing `rov_link`, shown on the stream screen.
    rov_link_text: String,
    /// ROV host `rov_link` was detected for. It comes from the active
    /// device's configuration, so switching device changes it.
    rov_link_host: String,
    /// Video was stopped after a link change and still has to be restarted
    /// (waiting for the ROV, or for the route to be prepared).
    video_restart_pending: bool,
    /// Help for giving the USB adapter an address by hand, with the adapter
    /// it is for. Set while a cable has no address on the ROV's network and
    /// the app cannot assign one itself.
    address_setup: Option<(String, AddressSetup)>,
    /// The user closed the help for the current adapter.
    address_setup_dismissed: bool,
    /// Notices cables and Wi-Fi coming and going and says when to re-detect.
    link_watcher: LinkWatcher,
    /// In-app updater state (GitHub release checks and download CTA).
    update: UpdateUiState,
    /// Live "what's around you" overlay for Map (AOI/POI/Intermagnet
    /// analysis pins pulled from `/api/v1/search`). Session-only.
    nearby: NearbyResourcesState,
    /// The AOI opened on the Map (side panel), if any.
    aoi: Option<aoi_panel::OpenAoi>,
    /// The Map's list of AOIs.
    aoi_list: aoi_list::AoiListState,
    /// A new AOI being drawn on the Map.
    aoi_draw: aoi_draw::AoiDraw,
    /// Background refresh-cookie keepalive, so an idle-but-signed-in app keeps
    /// a usable session indefinitely.
    session_keepalive: SessionKeepaliveState,
    /// Background startup location warmup (Windows: OS GPS API; Linux/others:
    /// IP geolocation). A background thread sends the result here; the timer
    /// loop picks it up and applies it without blocking the UI.
    #[cfg(not(target_os = "macos"))]
    startup_location_rx: Option<mpsc::Receiver<Result<(f64, f64), String>>>,
    /// HTTP timeouts from the active device's configuration. Persisted next
    /// to the client config so they apply before a device is re-selected.
    camera_timeouts: CameraTimeouts,
}

impl ThirdEyeState {
    /// Camera HTTP client for the configured ROV address, pinned to the ROV
    /// interface and using the device's timeouts.
    fn camera_client(&self) -> CameraApiClient {
        CameraApiClient::new_bound_with(
            self.config.rov_http_base.clone(),
            self.config.rov_interface(),
            self.camera_timeouts,
        )
    }

    fn new(store: &AppStore) -> Self {
        let (_bind_owned, defaults) = client_config_defaults();
        let client_config = store.config().load_client(&defaults).unwrap_or_else(|err| {
            eprintln!("failed to load persisted config, falling back to defaults: {err:#}");
            ClientConfig {
                rtsp_url: defaults.rtsp_url.to_owned(),
                rov_http_base: defaults.rov_http_base.to_owned(),
                rov_udp_bind_host: defaults.rov_udp_bind_host.to_owned(),
                rov_udp_port: defaults.rov_udp_port.to_owned(),
                osm_tile_user_agent: defaults.osm_tile_user_agent.to_owned(),
                server_base_url: defaults.server_base_url.to_owned(),
                rov_network_interface: defaults.rov_network_interface.to_owned(),
                nmea_gps_port: defaults.nmea_gps_port.to_owned(),
                nmea_gps_mode: defaults.nmea_gps_mode.to_owned(),
                nmea_serial_port: defaults.nmea_serial_port.to_owned(),
                nmea_server_host: defaults.nmea_server_host.to_owned(),
                nmea_server_port: defaults.nmea_server_port.to_owned(),
                nmea_stale_timeout: defaults.nmea_stale_timeout.to_owned(),
                nmea_gps_protocol: defaults.nmea_gps_protocol.to_owned(),
                use_saved_map_tiles: defaults.use_saved_map_tiles.to_owned(),
                max_tile_storage_mb: defaults.max_tile_storage_mb.to_owned(),
            }
        });

        let mut auth = AuthUiState::default();
        match store.auth().current_session() {
            Ok(Some(session)) => {
                auth.is_signed_in = true;
                auth.is_admin = store.api().is_admin();
                auth.signed_in_as = session.email.unwrap_or_default();
                auth.email.clone_from(&auth.signed_in_as);
                auth.status_text = "Signed in. Session restored from storage.".to_string();
            }
            Ok(None) => {
                auth.status_text = "Not signed in. Enter credentials to authenticate.".to_string();
            }
            Err(err) => {
                auth.status_text = format!("Failed to read auth session: {err:#}");
            }
        }

        let mut media = MediaUiState::new();
        // Hydrate the Media screen with whatever we already know about ROV
        // media (previous sessions may have populated the table already).
        match store.media().list_all() {
            Ok(rows) => {
                media.rows = rows;
                if media.rows.is_empty() {
                    media.status_text =
                        "No media recorded yet. Click \"Refresh from ROV\" to populate."
                            .to_string();
                } else {
                    media.status_text =
                        format!("{} media record(s) in local library.", media.rows.len());
                }
            }
            Err(err) => {
                media.status_text = format!("Failed to load local media registry: {err:#}");
            }
        }

        let config = AppConfig::from_client_config(client_config);
        let mut map_tiles = MapTilesState::new();
        if config.use_saved_map_tiles() {
            map_tiles.set_disk_cache(
                Some(store.tile_cache().clone()),
                config.max_tile_storage_bytes(),
            );
        }

        let mut state = Self {
            // Map is the most useful "what's going on right now" view
            // for an ROV operator, so it's the default screen on launch
            // rather than Settings (now a tab inside Profile).
            active_screen: Screen::Map,
            last_screen: Screen::Map,
            map_initial_load_done: false,
            suppress_next_map_flick: false,
            zoom_settle_until_ms: 0,
            scroll_zoom: scroll_zoom::ScrollZoom::default(),
            pinch_start_zoom: None,
            pinch_last_step: 0,
            config,
            map: MapState {
                zoom: DEFAULT_ZOOM,
                ..MapState::default()
            },
            map_tiles,
            rov_info: String::new(),
            stream: StreamState::default(),
            rov_status: UdpStatusState::default(),
            nmea_gps: NmeaGpsState::default(),
            nmea_serial_port_options: Vec::new(),
            nmea_serial_port_index: -1,
            nmea_serial_descriptions: std::collections::HashMap::new(),
            nmea_serial_last_poll: None,
            viewport_anim: None,
            zoom_anim: None,
            auth,
            attached_metadata_text: String::new(),
            running_build_info: detect_running_build_info(),
            tile_cache_size_text: String::new(),
            tile_cache_size_refreshed: None,
            tile_cache_size_dirty: false,
            media,
            devices: DevicesUiState::new(store),
            location_detected_at_ms: 0,
            stream_left_at_ms: 0,
            rov_detected_interface: String::new(),
            rov_link: None,
            rov_link_text: String::new(),
            rov_link_host: String::new(),
            video_restart_pending: false,
            address_setup: None,
            address_setup_dismissed: false,
            link_watcher: LinkWatcher::default(),
            update: UpdateUiState::new(),
            nearby: NearbyResourcesState::new(),
            aoi: None,
            aoi_list: aoi_list::AoiListState::new(),
            aoi_draw: aoi_draw::AoiDraw::new(store),
            session_keepalive: SessionKeepaliveState::new(),
            #[cfg(not(target_os = "macos"))]
            startup_location_rx: None,
            camera_timeouts: load_camera_timeouts(store),
        };
        let _ = refresh_nmea_serial_candidates(&mut state);
        state
    }

    fn start_update_check(&mut self, manual: bool) {
        if self.update.check_in_progress {
            return;
        }
        let now_ms = current_unix_ms();
        self.update.check_in_progress = true;
        self.update.next_auto_check_at_ms = now_ms.saturating_add(AUTO_UPDATE_CHECK_INTERVAL_MS);
        self.update.status_text = if manual {
            "Checking for updates...".to_string()
        } else {
            "Checking for updates in background...".to_string()
        };
        let tx = self.update.event_tx.clone();
        let current_version = self.update.current_version.clone();
        thread::spawn(move || {
            let result =
                check_for_updates_blocking(&current_version).map_err(|err| format!("{err:#}"));
            let _ = tx.send(UpdateEvent::CheckFinished { result });
        });
    }

    fn poll_auto_update_check(&mut self) -> bool {
        if self.update.check_in_progress {
            return false;
        }
        let now_ms = current_unix_ms();
        if now_ms < self.update.next_auto_check_at_ms {
            return false;
        }
        self.start_update_check(false);
        true
    }

    fn load_map_tile_for_current_location(&mut self, success_status: String) {
        match (self.map.lat, self.map.lon) {
            (Some(lat), Some(lon)) => {
                self.map_tiles.center_on_location(lat, lon, self.map.zoom);
                self.request_visible_map_tiles();
                self.map.status = success_status;
            }
            _ => {
                self.map.status = "No location set. Use Detect location first.".to_string();
            }
        }
    }

    fn auto_refresh_map_on_tab_enter(&mut self) {
        // Always show the map immediately without blocking. If we have a
        // recent location, center on it. If not, leave the map at its
        // current position and show a hint. The user can press
        // "Detect Location" to get a fresh fix — that call is explicit
        // and the user expects it to take a moment.
        if self.map.lat.is_some() && self.map.lon.is_some() {
            self.load_map_tile_for_current_location("Centered on last known location.".to_string());
        } else {
            // No location yet — load tiles at the current viewport
            // so at least the map renders, and prompt the user.
            self.request_visible_map_tiles();
            self.map.status =
                "No location set. Use Detect location button to find your position.".to_string();
        }
    }

    fn request_visible_map_tiles(&mut self) {
        self.map_tiles
            .request_visible_tiles(self.map.zoom, &self.config.osm_tile_user_agent);
    }

    /// Follows the Appearance setting: navy tiles in dark, plain OSM in light.
    fn set_map_tile_style(&mut self, light: bool) {
        let style = if light {
            TileStyle::Light
        } else {
            TileStyle::Dark
        };
        self.map_tiles.set_style(style);
        self.request_visible_map_tiles();
    }

    /// Returns `true` if the visible size actually changed (and tiles were
    /// re-requested / re-centered as a result); `false` if this was a no-op
    /// (e.g. called repeatedly with the same size).
    fn set_map_visible_size(&mut self, width: f64, height: f64) -> bool {
        let center_before_resize = self
            .map_tiles
            .center_lat_lon(self.map.zoom)
            .or(self.map.lat.zip(self.map.lon));
        let changed = self
            .map_tiles
            .update_visible_size(width, height, self.map.zoom);
        if changed {
            if let Some((lat, lon)) = center_before_resize {
                self.map_tiles.center_on_location(lat, lon, self.map.zoom);
            }
            self.request_visible_map_tiles();
        }
        changed
    }

    fn set_map_viewport(&mut self, viewport_x: f64, viewport_y: f64) {
        self.map_tiles
            .set_offset_from_viewport(viewport_x, viewport_y, self.map.zoom);
        self.request_visible_map_tiles();
    }

    /// The scale the map is drawn at while it glides into a new zoom level.
    fn map_zoom_scale(&self, now: Instant) -> Option<f32> {
        self.zoom_anim.as_ref()?.scale(self.map.zoom, now)
    }

    fn set_map_zoom(&mut self, next_zoom: u32, focus_x: f64, focus_y: f64) {
        if next_zoom == self.map.zoom {
            return;
        }
        let bounded_zoom = next_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let current_zoom = self.map.zoom;
        let now = Instant::now();
        self.zoom_anim = Some(ZoomAnimation::new(
            self.map_zoom_scale(now).unwrap_or(1.0),
            current_zoom,
            bounded_zoom,
            (focus_x as f32, focus_y as f32),
            now,
        ));
        self.map_tiles
            .set_zoom_level(current_zoom, bounded_zoom, focus_x, focus_y);
        self.map.zoom = bounded_zoom;
        self.request_visible_map_tiles();
    }
}

#[derive(Default)]
struct StreamState {
    event_rx: Option<Receiver<StreamEvent>>,
    controller: Option<StreamController>,
    status: String,
    frames_received: u64,
}

impl StreamState {
    /// Start the RTSP stream for `rtsp_url`.
    ///
    /// ffmpeg cannot bind to a network interface, so when `rov_interface` is
    /// set it connects to an in-process forwarder instead, which opens the
    /// real connection to the ROV pinned to that interface. This targets
    /// `rtsp_url`'s own host deliberately, not `rov_http_base`: the RTSP
    /// source and the ROV's HTTP camera API are independent endpoints (e.g. a
    /// bare test RTSP server has no HTTP API at all).
    fn start(&mut self, rtsp_url: String, rov_interface: Option<&str>) -> Result<String> {
        let ffmpeg_bin = locate_ffmpeg_binary().context(
            "ffmpeg binary not found. Bundle it as ./bin/ffmpeg beside the app executable.",
        )?;
        let ffmpeg_label = ffmpeg_bin.display().to_string();

        let (rtsp_url, proxy_guard) = match start_url_forwarder(&rtsp_url, rov_interface, 554)? {
            Some((local_url, guard)) => (local_url, Some(guard)),
            None => (rtsp_url, None),
        };

        let (controller, rx) = spawn_stream_pipeline(ffmpeg_bin, rtsp_url, proxy_guard)?;
        self.event_rx = Some(rx);
        self.controller = Some(controller);
        self.frames_received = 0;
        Ok(format!(
            "Embedded stream started via ffmpeg at {ffmpeg_label}."
        ))
    }

    /// Why the video could not connect to the ROV, if the forwarder's last
    /// attempt failed.
    fn forwarder_error(&self) -> Option<String> {
        self.controller
            .as_ref()
            .and_then(StreamController::forwarder_error)
    }

    fn stop(&mut self) {
        if let Some(mut controller) = self.controller.take() {
            controller.stop();
            self.status = "Stream stopped.".to_string();
        }
        self.event_rx = None;
    }

    fn poll_events(&mut self) -> Option<RgbaFrame> {
        let mut disconnected = false;
        let mut latest_frame = None;

        if let Some(rx) = &self.event_rx {
            loop {
                match rx.try_recv() {
                    Ok(StreamEvent::Frame(frame)) => {
                        latest_frame = Some(frame);
                        self.frames_received = self.frames_received.saturating_add(1);
                    }
                    Ok(StreamEvent::Status(text) | StreamEvent::Error(text)) => {
                        self.status = text;
                    }
                    Ok(StreamEvent::Ended) => {
                        if self.status.trim().is_empty()
                            || self.status == "Streaming started. Waiting for frames..."
                        {
                            self.status = "Stream ended.".to_string();
                        }
                        disconnected = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        // The reader thread's sender was dropped without ever
                        // sending Ended/Error — it died some other way (e.g.
                        // it panicked before the catch_unwind guard above
                        // existed, or a future change reintroduces an
                        // unguarded panic path). Surface *something* rather
                        // than silently leaving the last frame on screen
                        // forever with no indication anything went wrong.
                        if self.status.trim().is_empty()
                            || self.status == "Streaming started. Waiting for frames..."
                        {
                            self.status =
                                "Stream stopped unexpectedly (reader thread ended without a reason)."
                                    .to_string();
                        }
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        if disconnected {
            self.controller = None;
            self.event_rx = None;
        }

        latest_frame
    }
}

struct StreamController {
    stop_flag: Arc<AtomicBool>,
    ffmpeg_child: Child,
    workers: Vec<JoinHandle<()>>,
    /// Keeps the RTSP TCP proxy alive for the lifetime of the stream.
    proxy_guard: Option<TcpProxyGuard>,
}

impl StreamController {
    /// Why the forwarder could not reach the ROV, if its last attempt failed.
    fn forwarder_error(&self) -> Option<String> {
        self.proxy_guard
            .as_ref()
            .and_then(RtspForwarder::last_connect_error)
    }

    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.ffmpeg_child.kill();
        let _ = self.ffmpeg_child.wait();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for StreamController {
    fn drop(&mut self) {
        self.stop();
    }
}

enum StreamEvent {
    Frame(RgbaFrame),
    Status(String),
    Error(String),
    Ended,
}

fn apply_state_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_active_screen(state.active_screen.index());

    ui.set_rtsp_url(state.config.rtsp_url.clone().into());
    ui.set_rov_http_base(state.config.rov_http_base.clone().into());
    ui.set_rov_status_udp_port(state.config.rov_status_udp_port.clone().into());
    ui.set_osm_tile_user_agent(state.config.osm_tile_user_agent.clone().into());
    ui.set_server_base_url(state.config.server_base_url.clone().into());
    ui.set_rov_info(state.rov_info.clone().into());
    // Cheap to recompute every apply; interfaces rarely change mid-session
    // and this is only user-visible diagnostic text, not something typed in.
    ui.set_local_network_info(format_local_ipv4_summary(&local_ipv4_addresses()).into());
    ui.set_nmea_gps_port(state.config.nmea_gps_port.clone().into());
    ui.set_nmea_gps_mode(state.config.nmea_gps_mode.trim().parse().unwrap_or(0));
    ui.set_nmea_gps_protocol(state.config.nmea_gps_protocol.trim().parse().unwrap_or(0));
    let serial_port_labels: Vec<String> = state
        .nmea_serial_port_options
        .iter()
        .map(|port| {
            third_eye_client::nmea::serial_port_label(port, &state.nmea_serial_descriptions)
        })
        .collect();
    let serial_port_model = VecModel::from(
        serial_port_labels
            .iter()
            .map(|label| slint::SharedString::from(label.as_str()))
            .collect::<Vec<_>>(),
    );
    ui.set_nmea_serial_port_options(ModelRc::new(serial_port_model));
    ui.set_nmea_serial_port_index(state.nmea_serial_port_index);
    ui.set_nmea_serial_ports(serial_port_labels.join(", ").into());
    ui.set_nmea_serial_port(state.config.nmea_serial_port.clone().into());
    ui.set_nmea_server_host(state.config.nmea_server_host.clone().into());
    ui.set_nmea_server_port(state.config.nmea_server_port.clone().into());
    ui.set_nmea_stale_timeout(state.config.nmea_stale_timeout.clone().into());
    apply_nmea_status_to_ui(ui, state);
    // Only populate the IP field if the user hasn't typed anything yet.
    if ui.get_nmea_local_ip().is_empty() {
        ui.set_nmea_local_ip(detect_local_ip().unwrap_or_default().into());
    }
    ui.set_auth_email(state.auth.email.clone().into());
    ui.set_auth_password(state.auth.password.clone().into());
    ui.set_auth_status_text(state.auth.status_text.clone().into());
    ui.set_auth_signed_in_as(state.auth.signed_in_as.clone().into());
    ui.set_auth_is_signed_in(state.auth.is_signed_in);
    ui.set_aoi_can_draw(state.auth.is_signed_in && state.auth.is_admin);
    ui.set_auth_avatar_text(auth_avatar_text(&state.auth).into());
    ui.set_attached_metadata_text(state.attached_metadata_text.clone().into());
    ui.set_running_build_info(state.running_build_info.clone().into());
    ui.set_use_saved_map_tiles(state.config.use_saved_map_tiles());
    ui.set_max_tile_storage_mb(state.config.max_tile_storage_mb.clone().into());
    ui.set_tile_cache_size_text(state.tile_cache_size_text.clone().into());
    ui.set_app_version(state.update.current_version.clone().into());
    ui.set_app_license(APP_LICENSE.into());
    ui.set_update_status_text(state.update.status_text.clone().into());
    ui.set_update_latest_version(state.update.latest_version.clone().into());
    ui.set_update_available(state.update.update_available);
    ui.set_update_check_in_progress(state.update.check_in_progress);
    apply_map_runtime_to_ui(ui, state);
    apply_stream_and_rov_runtime_to_ui(ui, state);
    apply_media_runtime_to_ui(ui, state);
    apply_devices_to_ui(ui, state);
}

/// Builds the `[DeviceRow]` model consumed by `ui/pages/devices/device_list.slint`.
fn devices_row_model(state: &ThirdEyeState) -> ModelRc<DeviceRow> {
    let selected_id = state.devices.selected_id.as_deref();
    let rows: Vec<DeviceRow> = state
        .devices
        .rows
        .iter()
        .map(|device| DeviceRow {
            id: device.id.clone().into(),
            name: device.name.clone().into(),
            category_text: device.category.clone().into(),
            type_text: device.device_type.clone().into(),
            created_at_text: device.created_at.clone().into(),
            selected: selected_id == Some(device.id.as_str()),
            local_only: device.pending_sync || device.pending_update,
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// Projects an AOI outline into the map's local view pixels and builds the
/// Slint path for it (relative to the polygon's bounding box).
fn aoi_shape(
    outline: &[(f64, f64)],
    tiles: &MapTilesState,
    zoom: u32,
    image: Option<slint::Image>,
    index: usize,
) -> AoiShape {
    let points: Vec<(f32, f32)> = outline
        .iter()
        .map(|&(lat, lon)| tiles.lat_lon_to_view_px(lat, lon, zoom))
        .collect();
    let min_x = points.iter().map(|p| p.0).fold(f32::MAX, f32::min);
    let min_y = points.iter().map(|p| p.1).fold(f32::MAX, f32::min);
    let max_x = points.iter().map(|p| p.0).fold(f32::MIN, f32::max);
    let max_y = points.iter().map(|p| p.1).fold(f32::MIN, f32::max);
    let mut commands = String::new();
    for (i, (x, y)) in points.iter().enumerate() {
        let _ = write!(
            commands,
            "{} {:.1} {:.1} ",
            if i == 0 { "M" } else { "L" },
            x - min_x,
            y - min_y
        );
    }
    commands.push('Z');
    AoiShape {
        x: min_x,
        y: min_y,
        width: (max_x - min_x).max(1.0),
        height: (max_y - min_y).max(1.0),
        commands: commands.into(),
        has_image: image.is_some(),
        image: image.unwrap_or_default(),
        index: i32::try_from(index).unwrap_or(-1),
    }
}

fn apply_devices_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_device_rows(devices_row_model(state));
    ui.set_devices_status(state.devices.status_text.clone().into());
    ui.set_device_active_id(
        state
            .devices
            .active_device_id
            .clone()
            .unwrap_or_default()
            .into(),
    );
    // Surfaced on the Live Stream page so the user can see (and, if unset,
    // jump to Profile > Devices to pick) which device's configuration is
    // driving the current connection.
    ui.set_active_device_name(
        state
            .devices
            .active()
            .map_or_default(|device| device.name.clone())
            .into(),
    );
    if let Some(device) = state.devices.selected() {
        let previously_selected_id = ui.get_device_selected_id().to_string();
        ui.set_device_selected_id(device.id.clone().into());
        ui.set_device_selected_category(device.category.clone().into());
        ui.set_device_selected_type(device.device_type.clone().into());
        ui.set_device_selected_created_text(device.created_at.clone().into());
        ui.set_device_selected_updated_text(device.updated_at.clone().into());
        // Only reset the editable name/configuration drafts when the
        // selection actually changed, so an in-flight refresh doesn't
        // clobber unsaved typing.
        if previously_selected_id != device.id {
            ui.set_device_name_draft(device.name.clone().into());
            apply_device_config_draft_to_ui(
                ui,
                &DeviceConfigDraft::from_json(device.configuration.as_deref()),
            );
        }
    } else {
        ui.set_device_selected_id("".into());
        ui.set_device_selected_category("".into());
        ui.set_device_selected_type("".into());
        ui.set_device_selected_created_text("".into());
        ui.set_device_selected_updated_text("".into());
        ui.set_device_name_draft("".into());
        apply_device_config_draft_to_ui(ui, &DeviceConfigDraft::default());
    }
}

/// Human-readable size of the on-disk map tile cache ("" if unreadable).
fn tile_cache_size_text(store: &AppStore) -> String {
    store
        .tile_cache()
        .total_size()
        .ok()
        .map_or_default(|bytes| {
            let mb = bytes as f64 / (1024.0 * 1024.0);
            if mb < 0.1 {
                format!("{} KB", bytes / 1024)
            } else {
                format!("{mb:.1} MB")
            }
        })
}

/// Reflects an [`ApiError`] from any server call back into the auth UI state.
/// Returns `true` if the session is genuinely over, so the caller can tailor
/// its own status message.
///
/// Token acquisition and refresh now live entirely in `storage::api`
/// ([`third_eye_client::storage::api::ApiSession`]), which every server call
/// goes through: it proactively refreshes an access token at/near expiry and
/// transparently refreshes + retries once when the server rejects one. So the
/// only thing left for the UI to do is react to the two outcomes that mean the
/// user is no longer signed in.
///
/// Crucially, a network/transport error (offline/offshore, or the server briefly
/// unreachable) is *not* one of them: it leaves the session intact so the user's
/// cached devices and active-device selection keep working with no internet.
/// Only a rejected *refresh cookie* ends the session.
fn note_api_error(state: &mut ThirdEyeState, error: &ApiError) -> bool {
    if !error.ends_session() {
        return false;
    }
    state.auth.is_signed_in = false;
    state.auth.signed_in_as.clear();
    state.auth.password.clear();
    state.auth.status_text = match error {
        ApiError::SessionExpired => "Your session has expired. Please sign in again.".to_string(),
        _ => "Not signed in. Enter credentials to authenticate.".to_string(),
    };
    true
}

/// First letter of the signed-in email, uppercased, for the Profile avatar
/// (Slint string expressions don't support case conversion/slicing, so this
/// is precomputed here). Falls back to "?" when signed out or the email is
/// empty.
fn auth_avatar_text(auth: &AuthUiState) -> String {
    auth.signed_in_as
        .trim()
        .chars()
        .next()
        .map_or_else(|| "?".to_string(), |c| c.to_uppercase().to_string())
}

/// `GET /api/v1/devices`, run synchronously (see `DevicesUiState` doc comment).
/// Refreshes the local `devices_cache` on success so the device list and the
/// active-device choice remain available offline/offshore afterwards.
fn refresh_devices_blocking(state: &mut ThirdEyeState, store: &AppStore) {
    if !store.api().has_session() {
        state.devices.status_text = "Sign in first to load devices.".to_string();
        return;
    }
    let server_base = state.config.server_base_url.trim().to_owned();
    state.devices.status_text = "Checking connection...".to_string();
    // Verify the server is actually reachable and the session still works
    // *before* calling the devices endpoint, so a connectivity/auth problem
    // reads as exactly that instead of surfacing as a confusing
    // devices-specific failure (e.g. a stale/wrong server URL 404ing the
    // devices route would otherwise look like a devices-list bug rather
    // than "can't reach this server at all").
    if let Err(err) = store.devices().me_id(&server_base) {
        state.devices.status_text = if note_api_error(state, &err) {
            "Your session has expired. Sign in again to reload devices. Showing the last \
             cached list in the meantime."
                .to_string()
        } else {
            format!(
                "Could not connect to the server: {err}. Showing the last cached list \
                 (offshore/offline-safe) instead."
            )
        };
        return;
    }
    // Push devices created while offline/signed out before reading the
    // server's list, so they show up as ordinary synced devices below.
    let (synced, sync_error) = store
        .device_cache()
        .sync_pending(store.devices(), &server_base);
    if let Some(error) = &sync_error {
        eprintln!("failed to sync local devices: {error}");
    }
    state.devices.status_text = "Loading devices...".to_string();
    match store.devices().list(&server_base) {
        Ok(rows) => {
            if let Err(err) = store.device_cache().replace_all(&rows) {
                eprintln!("failed to update local devices cache: {err:#}");
            }
            state.devices.status_text = format!("{} device(s) loaded.", rows.len());
            if synced > 0 {
                let _ = write!(
                    state.devices.status_text,
                    " Synced {synced} local change(s) to the server."
                );
            }
            if let Some(error) = sync_error {
                let _ = write!(
                    state.devices.status_text,
                    " Some local devices could not be synced yet: {error}"
                );
            }
            // Re-read from the cache rather than trusting `rows` directly, so
            // the locally-tracked active-device flag (preserved by
            // `replace_all`) is reflected in `state.devices.rows`.
            state.devices.rows = store.device_cache().list_cached().unwrap_or(rows);
            state.devices.active_device_id = store
                .device_cache()
                .selected()
                .ok()
                .flatten()
                .map(|device| device.id);
            if let Some(selected) = state.devices.selected_id.clone()
                && !state
                    .devices
                    .rows
                    .iter()
                    .any(|device| device.id == selected)
            {
                state.devices.selected_id = None;
            }
        }
        Err(err) => {
            state.devices.status_text = if note_api_error(state, &err) {
                "Your session has expired. Sign in again to reload devices. Showing the last \
                 cached list in the meantime."
                    .to_string()
            } else {
                format!(
                    "Failed to load devices from the server: {err}. Showing the last cached list \
                     (offshore/offline-safe) instead."
                )
            };
        }
    }
}

/// Loads the offline copy of the Map's resources (and decodes cached AOI
/// images) in the background, so the map is populated before the first search
/// answers, or without a connection at all.
fn start_nearby_cache_load(state: &ThirdEyeState, store: &AppStore) {
    let cache = store.nearby_cache().clone();
    let tx = state.nearby.event_tx.clone();
    thread::spawn(move || {
        let mut cached = match cache.load(current_unix_ms()) {
            Ok(cached) => cached,
            Err(err) => {
                eprintln!("failed to load the nearby cache: {err:#}");
                return;
            }
        };
        let aoi_frames = decode_aoi_images(&mut cached.items, &std::collections::HashMap::new());
        let _ = tx.send(NearbyEvent::Cached { cached, aoi_frames });
    });
}

/// Decodes the RGB image of every AOI in `items` whose analysis isn't already
/// decoded (`known`: AOI id -> analysis id), dropping the encoded bytes.
fn decode_aoi_images(
    items: &mut [NearbyResource],
    known: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, RgbaFrame> {
    let mut frames = std::collections::HashMap::new();
    for item in items.iter_mut().filter(|item| item.kind == NearbyKind::Aoi) {
        let Some(rgb) = item.rgb_image.as_mut() else {
            continue;
        };
        let bytes = std::mem::take(&mut rgb.bytes);
        if known.get(&item.id) == Some(&rgb.analysis_id) || bytes.is_empty() {
            continue;
        }
        if let Some(frame) = decode_aoi_image(&bytes) {
            frames.insert(item.id.clone(), frame);
        }
    }
    frames
}

/// "Nearby" status while the map shows cached results.
fn saved_results_status(prefix: &str, count: usize, saved_at_ms: i64) -> String {
    format!(
        "{prefix}showing {count} saved resource(s) from {}.",
        format_relative_age(current_unix_ms(), saved_at_ms)
    )
}

/// When the Map opens without a GPS fix, asks the server once for all of the
/// user's AOIs/POIs/Magnetograph analyses so the map can be fitted to them
/// (see `apply_home_view`). A GPS fix wins: with one, the map stays centred
/// on it and this never runs.
fn maybe_start_home_view(state: &mut ThirdEyeState, store: &AppStore) {
    if state.nearby.home_view != HomeView::NotStarted {
        return;
    }
    if state.map.lat.is_some() && state.map.lon.is_some() {
        state.nearby.home_view = HomeView::Done;
        return;
    }
    // In-memory mirror, not `has_session` (this runs every timer tick).
    if !state.auth.is_signed_in {
        return;
    }
    state.nearby.home_view = HomeView::InFlight;
    let view_at_start = (state.map_tiles.offset(), state.map.zoom);
    let server_base = state.config.server_base_url.trim().to_owned();
    let search_client = store.search().clone();
    let tx = state.nearby.event_tx.clone();
    thread::spawn(move || {
        let result = search_client.my_resources(&server_base);
        let _ = tx.send(NearbyEvent::Home {
            result,
            view_at_start,
        });
    });
}

/// Fits the map to the user's resources from `maybe_start_home_view`, unless
/// a GPS fix arrived or the user moved the map in the meantime. Returns
/// whether the map moved.
fn apply_home_view(
    state: &mut ThirdEyeState,
    result: Result<Vec<NearbyResource>, ApiError>,
    view_at_start: ((f64, f64), u32),
) -> bool {
    state.nearby.home_view = HomeView::Done;
    let items = match result {
        Ok(items) => items,
        Err(err) => {
            // Offline: fit to the cached resources instead, if any.
            eprintln!("failed to look up the user's resources: {err}");
            state
                .nearby
                .items
                .iter()
                .filter(|item| item.kind != NearbyKind::Fire)
                .cloned()
                .collect()
        }
    };
    let has_fix = state.map.lat.is_some() && state.map.lon.is_some();
    if has_fix || (state.map_tiles.offset(), state.map.zoom) != view_at_start {
        return false;
    }
    let points: Vec<(f64, f64)> = items
        .iter()
        .flat_map(|item| {
            if item.outline.is_empty() {
                vec![(item.lat, item.lon)]
            } else {
                item.outline.clone()
            }
        })
        .collect();
    let (width, height) = state.map_tiles.visible_size();
    let Some((lat, lon, zoom)) = map::fit_view(&points, width, height, HOME_VIEW_MAX_ZOOM) else {
        return false;
    };
    state.map.zoom = zoom;
    state.map_tiles.center_on_location(lat, lon, zoom);
    state.request_visible_map_tiles();
    state.map.status = format!(
        "No location yet: showing your {} resource(s). Use Detect location to find your position.",
        items.len()
    );
    true
}

/// Kicks off a background fetch of AOI/POI/Intermagnet-analysis resources and
/// fires in the area the map is showing (for the Map screen's "what's around
/// you" overlay) if none is already in flight and the user is signed in. A
/// no-op otherwise. No location fix is needed: the view itself is searched,
/// wherever the user has panned. Called
/// once when entering Map and then polled every timer tick
/// thereafter, so it naturally re-fires every `NEARBY_REFRESH_INTERVAL_MS`
/// while the screen stays open (see `poll_nearby_events`).
fn maybe_start_nearby_fetch(state: &mut ThirdEyeState, store: &AppStore) {
    if state.nearby.fetch_in_progress {
        return;
    }
    // No location fix needed: the search covers whatever area the map shows.
    // Deliberately the in-memory mirror rather than `store.api().has_session()`:
    // this runs on every 16 ms timer tick, and `has_session` queries SQLite.
    if !state.auth.is_signed_in {
        state.nearby.status_text =
            "Nearby: sign in to see AOI/POI/Magnetograph/fire resources.".to_string();
        return;
    }
    let Some((lat, lon, view_radius_m)) = state.map_tiles.view_circle(state.map.zoom) else {
        return;
    };
    let now_ms = current_unix_ms();
    if now_ms < state.nearby.backoff_until_ms {
        return;
    }
    let view = (lat, lon, view_radius_m.min(MAX_SEARCH_RADIUS_M));
    let wide = view_radius_m > MAX_SEARCH_RADIUS_M;
    let refresh_due = now_ms >= state.nearby.next_fetch_at_ms;
    let covered = state
        .nearby
        .covered
        .is_some_and(|area| circle_contains(area, view))
        && state.nearby.covered_wide == wide;
    if covered && !refresh_due {
        state.nearby.settling_view = None;
        return;
    }
    // The view left the fetched area (user panned or zoomed out): wait until
    // it stops moving before asking the platform again. A due refresh and the
    // very first fetch go out immediately.
    if !covered && !refresh_due && state.nearby.covered.is_some() {
        let moved = state
            .nearby
            .settling_view
            .is_none_or(|(seen, _)| seen != view);
        if moved {
            state.nearby.settling_view = Some((view, now_ms));
            return;
        }
        if let Some((_, since)) = state.nearby.settling_view
            && now_ms - since < NEARBY_VIEW_SETTLE_MS
        {
            return;
        }
    }
    state.nearby.settling_view = None;
    let radius_m =
        (view_radius_m * NEARBY_FETCH_MARGIN).clamp(MIN_SEARCH_RADIUS_M, MAX_SEARCH_RADIUS_M);
    let area = (lat, lon, radius_m);
    state.nearby.fetch_in_progress = true;
    state.nearby.next_fetch_at_ms = now_ms.saturating_add(NEARBY_REFRESH_INTERVAL_MS);
    state.nearby.status_text = "Nearby: searching...".to_string();
    let server_base = state.config.server_base_url.trim().to_owned();
    // The cloned `SearchClient` carries the shared `ApiSession`, so the
    // background thread authenticates (and refreshes) itself - no token needs
    // to be captured here.
    let search_client = store.search().clone();
    let tx = state.nearby.event_tx.clone();
    // AOI id -> analysis id of the images already decoded, so unchanged ones
    // are not decoded again.
    let known_images: std::collections::HashMap<String, String> = state
        .nearby
        .aoi_images
        .iter()
        .map(|(id, (analysis_id, _))| (id.clone(), analysis_id.clone()))
        .collect();
    let cache = store.nearby_cache().clone();
    // Panning a wide view searches again; the world is the same.
    let world_due = wide && now_ms >= state.nearby.world_fires_at_ms + NEARBY_REFRESH_INTERVAL_MS;
    thread::spawn(move || {
        let mut result = search_client.nearby(&server_base, lat, lon, radius_m);
        // Fires are best-effort: a FIRMS failure must not hide AOIs/POIs.
        let mut fire_error = None;
        let mut fires_total = 0;
        let mut world_fires = None;
        if wide {
            if world_due && result.is_ok() {
                match search_client.world_fires(&server_base) {
                    Ok(found) => world_fires = Some(found),
                    Err(err) => {
                        eprintln!("failed to fetch the world's fires: {err}");
                        fire_error = Some(err.to_string());
                    }
                }
            }
        } else if let Ok(items) = &mut result {
            match search_client.fires(&server_base, lat, lon, radius_m) {
                Ok(found) => {
                    fires_total = found.total;
                    items.extend(found.fires);
                }
                Err(err) => {
                    eprintln!("failed to fetch nearby fires: {err}");
                    fire_error = Some(err.to_string());
                }
            }
        }
        let mut aoi_frames = std::collections::HashMap::new();
        if let Ok(items) = &mut result {
            // Saved before decoding, which drops the encoded image bytes.
            let fires_refreshed = !wide && fire_error.is_none();
            let saved = cache.save_area(area, items, fires_refreshed, current_unix_ms());
            if let Err(err) = saved {
                eprintln!("failed to save the nearby cache: {err:#}");
            }
            aoi_frames = decode_aoi_images(items, &known_images);
        }
        let _ = tx.send(NearbyEvent::Fetched {
            area,
            result,
            aoi_frames,
            fire_error,
            fires_total,
            wide,
            world_fires,
        });
    });
}

/// Brings the per-AOI RGB overlays in line with `nearby.items`: newly decoded
/// frames are installed, an image is kept while its analysis id is unchanged,
/// and AOIs without a processed RGB image (or no longer present) lose theirs
/// so they fall back to the outline.
fn sync_aoi_images(
    nearby: &mut NearbyResourcesState,
    mut frames: std::collections::HashMap<String, RgbaFrame>,
) {
    let mut synced = std::collections::HashMap::new();
    for item in nearby.items.iter().filter(|i| i.kind == NearbyKind::Aoi) {
        let Some(rgb) = &item.rgb_image else {
            continue;
        };
        if let Some(frame) = frames.remove(&item.id) {
            synced.insert(
                item.id.clone(),
                (rgb.analysis_id.clone(), rgba_frame_to_slint_image(&frame)),
            );
        } else if let Some(existing) = nearby.aoi_images.remove(&item.id)
            && existing.0 == rgb.analysis_id
        {
            synced.insert(item.id.clone(), existing);
        }
    }
    nearby.aoi_images = synced;
}

/// Decodes an encoded AOI image into RGBA, downscaled to
/// `AOI_IMAGE_MAX_EDGE_PX` so large rasters stay cheap to draw.
fn decode_aoi_image(bytes: &[u8]) -> Option<RgbaFrame> {
    let mut image = image::load_from_memory(bytes).ok()?;
    if image.width().max(image.height()) > AOI_IMAGE_MAX_EDGE_PX {
        image = image.resize(
            AOI_IMAGE_MAX_EDGE_PX,
            AOI_IMAGE_MAX_EDGE_PX,
            image::imageops::FilterType::Triangle,
        );
    }
    let rgba = image.to_rgba8();
    Some(RgbaFrame {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

/// True if circle `inner` lies entirely within circle `outer`
/// (both `(lat, lon, radius_m)`).
fn circle_contains(outer: (f64, f64, f64), inner: (f64, f64, f64)) -> bool {
    haversine_m(outer.0, outer.1, inner.0, inner.1) + inner.2 <= outer.2
}

/// Polls background nearby-resources fetch results and updates `state.nearby`
/// accordingly. Returns `true` if the UI needs a refresh.
fn poll_nearby_events(state: &mut ThirdEyeState) -> bool {
    let mut changed = false;
    while let Ok(event) = state.nearby.event_rx.try_recv() {
        let (area, result, aoi_frames, fire_error, fires_total, wide, world_fires) = match event {
            NearbyEvent::Cached { cached, aoi_frames } => {
                // A search that already answered is newer than the cache.
                if state.nearby.covered.is_none() && !cached.items.is_empty() {
                    state.nearby.items = cached.items;
                    state.nearby.items_version += 1;
                    sync_aoi_images(&mut state.nearby, aoi_frames);
                    state.nearby.saved_at_ms = cached.saved_at_ms;
                    if let Some(saved_at_ms) = cached.saved_at_ms {
                        state.nearby.status_text =
                            saved_results_status("Nearby: ", state.nearby.items.len(), saved_at_ms);
                    }
                    changed = true;
                }
                continue;
            }
            NearbyEvent::Home {
                result,
                view_at_start,
            } => {
                changed |= apply_home_view(state, result, view_at_start);
                continue;
            }
            NearbyEvent::Fetched {
                area,
                result,
                aoi_frames,
                fire_error,
                fires_total,
                wide,
                world_fires,
            } => (
                area,
                result,
                aoi_frames,
                fire_error,
                fires_total,
                wide,
                world_fires,
            ),
        };
        state.nearby.fetch_in_progress = false;
        if !state.auth.is_signed_in {
            continue; // Started before a sign-out: not this user's to show.
        }
        changed = true;
        match result {
            Ok(fresh) => {
                let fires_refreshed = !wide && fire_error.is_none();
                merge_nearby(&mut state.nearby.items, area, fresh, fires_refreshed);
                if let Some(world_fires) = world_fires {
                    state.nearby.world_fires = world_fires;
                    state.nearby.world_fires_at_ms = current_unix_ms();
                }
                state.nearby.items_version += 1;
                sync_aoi_images(&mut state.nearby, aoi_frames);
                state.nearby.covered = Some(area);
                state.nearby.covered_wide = wide;
                state.nearby.saved_at_ms = None;
                let items = &state.nearby.items;
                let fires = items.iter().filter(|i| i.kind == NearbyKind::Fire).count();
                state.nearby.status_text = match fire_error {
                    Some(err) => format!(
                        "Nearby: {} resource(s); fire lookup failed ({err}).",
                        items.len()
                    ),
                    None if wide => format!(
                        "Nearby: {} resource(s), {} fire(s) worldwide (last {FIRE_LOOKBACK_HOURS} h).",
                        items.len() - fires,
                        state
                            .nearby
                            .world_fires
                            .iter()
                            .map(|f| u64::from(f.count))
                            .sum::<u64>()
                    ),
                    None if fires_total > MAX_FIRES_PER_SEARCH => format!(
                        "Nearby: {} resource(s), {fires} fire(s); this view has {fires_total} \
                         fires, showing the newest {MAX_FIRES_PER_SEARCH} - zoom in for all \
                         (fires: last {} h, searched {} km).",
                        items.len(),
                        FIRE_LOOKBACK_HOURS,
                        (area.2 / 1000.0).round() as u32
                    ),
                    None => format!(
                        "Nearby: {} resource(s), {fires} fire(s) (fires: last {} h, searched {} km).",
                        items.len(),
                        FIRE_LOOKBACK_HOURS,
                        (area.2 / 1000.0).round() as u32
                    ),
                };
            }
            Err(err) => {
                eprintln!("failed to fetch nearby resources: {err}");
                // Leave `covered` as-is and retry after the refresh interval.
                state.nearby.backoff_until_ms =
                    current_unix_ms().saturating_add(NEARBY_REFRESH_INTERVAL_MS);
                state.nearby.status_text = if note_api_error(state, &err) {
                    "Nearby: session expired, sign in again.".to_string()
                } else if let Some(saved_at_ms) = state.nearby.saved_at_ms {
                    let reason = match &err {
                        ApiError::Transport(_) => "server unreachable".to_string(),
                        _ => format!("search failed ({err})"),
                    };
                    saved_results_status(
                        &format!("Nearby: {reason}, "),
                        state.nearby.items.len(),
                        saved_at_ms,
                    )
                } else {
                    format!("Nearby: search failed ({err}).")
                };
            }
        }
    }
    changed
}

/// Kicks off a background refresh-cookie exercise if the user is signed in and
/// the interval has elapsed. Runs on a worker thread (the refresh is a blocking
/// HTTP round-trip) with only the `ApiSession` moved across, since `AppStore`
/// itself is `Rc` and can't cross threads.
///
/// `ApiSession::access_token` is deliberately reused rather than forcing a
/// refresh: it is already a no-op when the current token is comfortably fresh,
/// so this costs nothing until a refresh is actually due.
fn maybe_keep_session_alive(state: &mut ThirdEyeState, store: &AppStore) {
    if state.session_keepalive.in_progress || !state.auth.is_signed_in {
        return;
    }
    let now_ms = current_unix_ms();
    if now_ms < state.session_keepalive.next_check_at_ms {
        return;
    }
    state.session_keepalive.in_progress = true;
    state.session_keepalive.next_check_at_ms = now_ms.saturating_add(SESSION_KEEPALIVE_INTERVAL_MS);
    let server_base = state.config.server_base_url.trim().to_owned();
    let api = store.api().clone();
    let tx = state.session_keepalive.event_tx.clone();
    thread::spawn(move || {
        let result = api.access_token(&server_base).map(|_| ());
        let _ = tx.send(SessionEvent::Refreshed { result });
    });
}

/// Drains background keepalive results. Returns `true` if the UI needs a
/// refresh, which only happens when the session actually ended - a failed
/// keepalive due to being offline is expected and silently ignored, so the app
/// keeps working offshore.
fn poll_session_events(state: &mut ThirdEyeState) -> bool {
    let mut changed = false;
    while let Ok(SessionEvent::Refreshed { result }) = state.session_keepalive.event_rx.try_recv() {
        state.session_keepalive.in_progress = false;
        if let Err(err) = result
            && note_api_error(state, &err)
        {
            changed = true;
        }
    }
    changed
}

/// Editable draft of a `ChasingM2SConfiguration` (the one device type this
/// client creates), backing the Device Detail page's `device_cfg_*`
/// properties. Kept as plain `String`s, matching every other LineEdit-backed
/// field in this file; numeric fields are parsed on save/create (blank or
/// invalid values are simply omitted, matching the server schema's
/// all-optional fields).
#[derive(Clone, Default)]
struct DeviceConfigDraft {
    host: String,
    rtsp_username: String,
    rtsp_password: String,
    rtsp_transport: String,
    rtsp_reconnect_backoff_ms: String,
    // RTSP server port, e.g. 8554.
    rtsp_port: String,
    // Camera channel index (e.g. 0 = front camera).
    rtsp_channel: String,
    // Stream quality profile index (e.g. 0 = main, 1 = sub).
    rtsp_profile: String,
    udp_port: String,
    udp_expected_id: String,
    udp_expected_type: String,
    http_connect_timeout_ms: String,
    http_request_timeout_ms: String,
    // Optional override for the ROV's HTTP camera API port. Blank means
    // "use the default" (server-side `http.port: None`).
    http_port: String,
    capture_burst: String,
    capture_format: String,
}

impl DeviceConfigDraft {
    /// Seeds a new device's configuration draft from whatever is currently
    /// set on the Configuration page, so it starts out pointing at the same
    /// ROV the user is already talking to.
    fn default_from_config(config: &AppConfig) -> Self {
        let rtsp_url = Url::parse(config.rtsp_url.trim()).ok();
        let (username, password) = rtsp_url.as_ref().map_or_default(|url| {
            let username = (!url.username().is_empty()).then(|| url.username().to_owned());
            let password = url.password().map(str::to_owned);
            (username, password)
        });
        let rtsp_port = rtsp_url
            .as_ref()
            .and_then(reqwest::Url::port)
            .map_or_else(|| "8554".to_string(), |port| port.to_string());
        // Both are optional. Only populated when the current URL's path
        // actually follows "/stream/{channel}/{profile}"; otherwise left blank
        // so they're omitted from the payload rather than fabricated, since a
        // stream need not have a channel/profile concept at all.
        let (rtsp_channel, rtsp_profile) = rtsp_url
            .as_ref()
            .and_then(|url| {
                let mut segments = url.path_segments()?;
                if segments.next()? != "stream" {
                    return None;
                }
                Some((segments.next()?.to_string(), segments.next()?.to_string()))
            })
            .unwrap_or_default();
        let http_port = Url::parse(config.rov_http_base.trim())
            .ok()
            .and_then(|url| url.port())
            .map_or_else(String::new, |port| port.to_string());
        Self {
            host: parse_host_from_http_base(&config.rov_http_base).unwrap_or_default(),
            rtsp_username: username.unwrap_or_default(),
            rtsp_password: password.unwrap_or_default(),
            rtsp_transport: "tcp".to_string(),
            rtsp_reconnect_backoff_ms: "1000".to_string(),
            rtsp_port,
            rtsp_channel,
            rtsp_profile,
            udp_port: config.rov_status_udp_port.trim().to_string(),
            udp_expected_id: i32::from(ROV_STATUS_PACKET_ID).to_string(),
            udp_expected_type: i32::from(ROV_STATUS_PACKET_TYPE).to_string(),
            http_connect_timeout_ms: "5000".to_string(),
            http_request_timeout_ms: "15000".to_string(),
            http_port,
            capture_burst: "1".to_string(),
            capture_format: "JPEG".to_string(),
        }
    }

    /// Parses an existing device's `configuration` JSON into an editable
    /// draft. Falls back to blank/default fields for anything missing or
    /// unparsable, so a partially-populated (or legacy) device is still
    /// editable.
    fn from_json(json: Option<&str>) -> Self {
        let Some(configuration) =
            json.and_then(|text| serde_json::from_str::<ChasingM2SConfiguration>(text).ok())
        else {
            return Self::default();
        };
        let host = configuration
            .network
            .as_deref()
            .and_then(|n| n.host.clone())
            .unwrap_or_default();
        let (rtsp_username, rtsp_password) = configuration
            .rtsp
            .as_deref()
            .and_then(|r| r.credentials.as_deref())
            .map_or_default(|c| {
                (
                    c.username.clone().unwrap_or_default(),
                    c.password.clone().unwrap_or_default(),
                )
            });
        let rtsp_transport = configuration
            .rtsp
            .as_deref()
            .and_then(|r| r.transport.clone())
            .unwrap_or_default();
        let rtsp_reconnect_backoff_ms = configuration
            .rtsp
            .as_deref()
            .and_then(|r| r.reconnect_backoff_ms)
            .map_or_else(String::new, |v| v.to_string());
        let rtsp_port = configuration
            .rtsp
            .as_deref()
            .and_then(|r| r.port)
            .map_or_else(String::new, |v| v.to_string());
        let rtsp_channel = configuration
            .rtsp
            .as_deref()
            .and_then(|r| r.channel)
            .map_or_else(String::new, |v| v.to_string());
        let rtsp_profile = configuration
            .rtsp
            .as_deref()
            .and_then(|r| r.profile)
            .map_or_else(String::new, |v| v.to_string());
        let udp_port = configuration
            .udp_status
            .as_deref()
            .and_then(|u| u.port)
            .map_or_else(String::new, |v| v.to_string());
        let packet_filter = configuration
            .udp_status
            .as_deref()
            .and_then(|u| u.packet_filter.as_deref());
        let udp_expected_id = packet_filter
            .and_then(|p| p.expected_id)
            .map_or_else(String::new, |v| v.to_string());
        let udp_expected_type = packet_filter
            .and_then(|p| p.expected_type)
            .map_or_else(String::new, |v| v.to_string());
        let http_connect_timeout_ms = configuration
            .http
            .as_deref()
            .and_then(|h| h.connect_timeout_ms)
            .map_or_else(String::new, |v| v.to_string());
        let http_request_timeout_ms = configuration
            .http
            .as_deref()
            .and_then(|h| h.request_timeout_ms)
            .map_or_else(String::new, |v| v.to_string());
        let http_port = configuration
            .http
            .as_deref()
            .and_then(|h| h.port)
            .flatten()
            .map_or_else(String::new, |v| v.to_string());
        let capture_defaults = configuration
            .http
            .as_deref()
            .and_then(|h| h.capture_defaults.as_deref());
        let capture_burst = capture_defaults
            .and_then(|c| c.burst)
            .map_or_else(String::new, |v| v.to_string());
        let capture_format = capture_defaults
            .and_then(|c| c.format.clone())
            .unwrap_or_default();
        Self {
            host,
            rtsp_username,
            rtsp_password,
            rtsp_transport,
            rtsp_reconnect_backoff_ms,
            rtsp_port,
            rtsp_channel,
            rtsp_profile,
            udp_port,
            udp_expected_id,
            udp_expected_type,
            http_connect_timeout_ms,
            http_request_timeout_ms,
            http_port,
            capture_burst,
            capture_format,
        }
    }

    /// Builds a `ChasingM2SConfiguration` JSON value from the draft's
    /// string fields for sending to the server (device create/save).
    fn to_value(&self) -> Option<serde_json::Value> {
        let configuration = ChasingM2SConfiguration {
            http: Some(Box::new(HttpConfig {
                capture_defaults: Some(Box::new(CaptureDefaults {
                    burst: self.capture_burst.trim().parse().ok(),
                    format: (!self.capture_format.trim().is_empty())
                        .then(|| self.capture_format.trim().to_string()),
                })),
                connect_timeout_ms: self.http_connect_timeout_ms.trim().parse().ok(),
                request_timeout_ms: self.http_request_timeout_ms.trim().parse().ok(),
                port: Some(self.http_port.trim().parse().ok()),
            })),
            network: Some(Box::new(NetworkConfig {
                host: (!self.host.trim().is_empty()).then(|| self.host.trim().to_string()),
            })),
            rtsp: Some(Box::new(RtspConfig {
                credentials: Some(Box::new(RtspCredentials {
                    username: (!self.rtsp_username.trim().is_empty())
                        .then(|| self.rtsp_username.trim().to_string()),
                    password: (!self.rtsp_password.is_empty()).then(|| self.rtsp_password.clone()),
                })),
                reconnect_backoff_ms: self.rtsp_reconnect_backoff_ms.trim().parse().ok(),
                transport: (!self.rtsp_transport.trim().is_empty())
                    .then(|| self.rtsp_transport.trim().to_string()),
                port: self.rtsp_port.trim().parse().ok(),
                channel: self.rtsp_channel.trim().parse().ok(),
                profile: self.rtsp_profile.trim().parse().ok(),
            })),
            schema_version: Some(1),
            udp_status: Some(Box::new(UdpStatusConfig {
                packet_filter: Some(Box::new(PacketFilter {
                    expected_id: self.udp_expected_id.trim().parse().ok(),
                    expected_type: self.udp_expected_type.trim().parse().ok(),
                })),
                port: self.udp_port.trim().parse().ok(),
            })),
        };
        serde_json::to_value(configuration).ok()
    }
}

/// Pushes a `DeviceConfigDraft`'s fields into the corresponding
/// `device_cfg_*` properties on `AppWindow`.
fn apply_device_config_draft_to_ui(ui: &AppWindow, draft: &DeviceConfigDraft) {
    ui.set_device_cfg_host(draft.host.clone().into());
    ui.set_device_cfg_rtsp_username(draft.rtsp_username.clone().into());
    ui.set_device_cfg_rtsp_password(draft.rtsp_password.clone().into());
    ui.set_device_cfg_rtsp_transport(draft.rtsp_transport.clone().into());
    ui.set_device_cfg_rtsp_reconnect_backoff_ms(draft.rtsp_reconnect_backoff_ms.clone().into());
    ui.set_device_cfg_rtsp_port(draft.rtsp_port.clone().into());
    ui.set_device_cfg_rtsp_channel(draft.rtsp_channel.clone().into());
    ui.set_device_cfg_rtsp_profile(draft.rtsp_profile.clone().into());
    ui.set_device_cfg_udp_port(draft.udp_port.clone().into());
    ui.set_device_cfg_udp_expected_id(draft.udp_expected_id.clone().into());
    ui.set_device_cfg_udp_expected_type(draft.udp_expected_type.clone().into());
    ui.set_device_cfg_http_connect_timeout_ms(draft.http_connect_timeout_ms.clone().into());
    ui.set_device_cfg_http_request_timeout_ms(draft.http_request_timeout_ms.clone().into());
    ui.set_device_cfg_http_port(draft.http_port.clone().into());
    ui.set_device_cfg_capture_burst(draft.capture_burst.clone().into());
    ui.set_device_cfg_capture_format(draft.capture_format.clone().into());
}

/// Reads the `device_cfg_*` properties back off `AppWindow` into a
/// `DeviceConfigDraft`, for sending to the server on create/save.
fn read_device_config_draft_from_ui(ui: &AppWindow) -> DeviceConfigDraft {
    DeviceConfigDraft {
        host: ui.get_device_cfg_host().to_string(),
        rtsp_username: ui.get_device_cfg_rtsp_username().to_string(),
        rtsp_password: ui.get_device_cfg_rtsp_password().to_string(),
        rtsp_transport: ui.get_device_cfg_rtsp_transport().to_string(),
        rtsp_reconnect_backoff_ms: ui.get_device_cfg_rtsp_reconnect_backoff_ms().to_string(),
        rtsp_port: ui.get_device_cfg_rtsp_port().to_string(),
        rtsp_channel: ui.get_device_cfg_rtsp_channel().to_string(),
        rtsp_profile: ui.get_device_cfg_rtsp_profile().to_string(),
        udp_port: ui.get_device_cfg_udp_port().to_string(),
        udp_expected_id: ui.get_device_cfg_udp_expected_id().to_string(),
        udp_expected_type: ui.get_device_cfg_udp_expected_type().to_string(),
        http_connect_timeout_ms: ui.get_device_cfg_http_connect_timeout_ms().to_string(),
        http_request_timeout_ms: ui.get_device_cfg_http_request_timeout_ms().to_string(),
        http_port: ui.get_device_cfg_http_port().to_string(),
        capture_burst: ui.get_device_cfg_capture_burst().to_string(),
        capture_format: ui.get_device_cfg_capture_format().to_string(),
    }
}

/// Best-effort: parses the active device's `configuration` JSON (a
/// `ChasingM2SConfiguration`) and applies its `network.host`,
/// `rtsp.credentials`/`port`/`channel`/`profile`, `http.port`, and
/// `udp_status.port` to the client configuration (persisting the change),
/// so Map / Live Stream connect using that device's own settings.
/// Missing/malformed configuration is not an error — most devices won't
/// have this populated yet.
fn apply_device_configuration_to_client_config(
    state: &mut ThirdEyeState,
    store: &AppStore,
    configuration_json: Option<&str>,
) {
    let Some(json) = configuration_json else {
        return;
    };
    let Ok(configuration) = serde_json::from_str::<ChasingM2SConfiguration>(json) else {
        return;
    };
    let mut changed = false;

    let host = configuration
        .network
        .as_deref()
        .and_then(|n| n.host.clone());
    let (username, password) = configuration
        .rtsp
        .as_deref()
        .and_then(|r| r.credentials.as_deref())
        .map_or_default(|c| (c.username.clone(), c.password.clone()));
    let rtsp_port = configuration.rtsp.as_deref().and_then(|r| r.port);
    let rtsp_channel = configuration.rtsp.as_deref().and_then(|r| r.channel);
    let rtsp_profile = configuration.rtsp.as_deref().and_then(|r| r.profile);
    let http_port = configuration.http.as_deref().and_then(|h| h.port).flatten();

    if let Some(host) = host.as_deref() {
        state.config.rov_http_base = match http_port {
            Some(port) => format!("http://{host}:{port}"),
            None => format!("http://{host}"),
        };
        changed = true;
    } else if let Some(port) = http_port
        && let Ok(mut url) = Url::parse(state.config.rov_http_base.trim())
        && url.set_port(Some(port as u16)).is_ok()
    {
        state.config.rov_http_base = url.to_string();
        changed = true;
    }
    if (host.is_some()
        || username.is_some()
        || password.is_some()
        || rtsp_port.is_some()
        || rtsp_channel.is_some()
        || rtsp_profile.is_some())
        && let Ok(mut url) = Url::parse(state.config.rtsp_url.trim())
    {
        let mut url_changed = false;
        if let Some(host) = host.as_deref() {
            url_changed |= url.set_host(Some(host)).is_ok();
        }
        if let Some(username) = username.as_deref() {
            url_changed |= url.set_username(username).is_ok();
        }
        if password.is_some() {
            url_changed |= url.set_password(password.as_deref()).is_ok();
        }
        if let Some(port) = rtsp_port {
            url_changed |= url.set_port(Some(port as u16)).is_ok();
        }
        // Both optional: the path is only rebuilt when at least one is set.
        // When neither is, the RTSP URL's own path is left untouched.
        if rtsp_channel.is_some() || rtsp_profile.is_some() {
            // Keep whichever of channel/profile isn't overridden at its
            // current value (defaulting to 0 if the path didn't already
            // follow this convention).
            let mut segments = url.path_segments().into_iter().flatten();
            let existing_channel = {
                let _ = segments.next(); // "stream"
                segments.next().and_then(|s| s.parse::<i32>().ok())
            };
            let existing_profile = segments.next().and_then(|s| s.parse::<i32>().ok());
            let channel = rtsp_channel.or(existing_channel).unwrap_or(0);
            let profile = rtsp_profile.or(existing_profile).unwrap_or(0);
            url.set_path(&format!("/stream/{channel}/{profile}"));
            url_changed = true;
        }
        if url_changed {
            state.config.rtsp_url = url.to_string();
            changed = true;
        }
    }

    if let Some(port) = configuration.udp_status.as_deref().and_then(|u| u.port) {
        state.config.rov_status_udp_port = port.to_string();
        changed = true;
    }

    if let Some(http) = configuration.http.as_deref() {
        let connect_ms = http.connect_timeout_ms.and_then(|v| u64::try_from(v).ok());
        let request_ms = http.request_timeout_ms.and_then(|v| u64::try_from(v).ok());
        state.camera_timeouts = CameraTimeouts::from_millis(connect_ms, request_ms);
        for (key, ms) in [
            (config_keys::ROV_HTTP_CONNECT_TIMEOUT_MS, connect_ms),
            (config_keys::ROV_HTTP_REQUEST_TIMEOUT_MS, request_ms),
        ] {
            if let Err(err) = store
                .config()
                .set(key, &ms.map_or_else(String::new, |v| v.to_string()))
            {
                eprintln!("failed to persist {key}: {err:#}");
            }
        }
    }

    if changed {
        persist_config(state, store);
    }
}

/// Reads the HTTP timeouts saved by `apply_device_configuration_to_client_config`.
fn load_camera_timeouts(store: &AppStore) -> CameraTimeouts {
    let read = |key| {
        store
            .config()
            .get(key)
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    CameraTimeouts::from_millis(
        read(config_keys::ROV_HTTP_CONNECT_TIMEOUT_MS),
        read(config_keys::ROV_HTTP_REQUEST_TIMEOUT_MS),
    )
}

/// Width the AOI panel covers on the right of the map, gap included
/// (`AoiPanelMetrics.width + gap` in `aoi_panel.slint`).
const AOI_PANEL_INSET_PX: f64 = 390.0;

/// Closest zoom when fitting the map to a clicked AOI.
const AOI_FOCUS_MAX_ZOOM: u32 = 16;

/// Fits the map to `points` (a clicked AOI) in the part the AOI panel
/// leaves visible. A pan at the same zoom glides there, like centring on
/// the own position; a zoom change jumps.
fn focus_map_beside_panel(state: &mut ThirdEyeState, points: &[(f64, f64)]) {
    let (width, height) = state.map_tiles.visible_size();
    let Some((lat, lon, zoom)) = map::fit_view_beside(
        points,
        width,
        height,
        AOI_PANEL_INSET_PX,
        AOI_FOCUS_MAX_ZOOM,
    ) else {
        return;
    };
    state.map_tiles.fallback_zoom = None;
    let old_offset = state.map_tiles.offset();
    let same_zoom = zoom == state.map.zoom;
    state.map.zoom = zoom;
    state.map_tiles.center_on_location(lat, lon, zoom);
    state.request_visible_map_tiles();
    state.viewport_anim = None;
    if same_zoom {
        let (old_vp_x, old_vp_y) = state.map_tiles.viewport_for_offset(old_offset);
        let (target_vp_x, target_vp_y, _, _) = state.map_tiles.viewport_for_slint(zoom);
        if (old_vp_x - target_vp_x).abs() > 1.0 || (old_vp_y - target_vp_y).abs() > 1.0 {
            state.viewport_anim = Some(ViewportAnimation {
                start_vp_x: old_vp_x,
                start_vp_y: old_vp_y,
                target_vp_x,
                target_vp_y,
                elapsed_ms: 0.0,
                duration_ms: 300.0,
            });
        }
    }
    // Moving the viewport from code must not read back as a user flick.
    state.suppress_next_map_flick = true;
}

/// Shows an AOI on the map with its panel beside it.
fn open_aoi(
    state: &mut ThirdEyeState,
    store: &AppStore,
    id: &str,
    name: &str,
    points: &[(f64, f64)],
) {
    focus_map_beside_panel(state, points);
    if state.aoi.as_ref().is_none_or(|aoi| aoi.aoi_id != id) {
        state.aoi = Some(aoi_panel::OpenAoi::open(
            id,
            name,
            state.config.server_base_url.trim().to_owned(),
            store.aoi_analysis().clone(),
            store.aoi_cache().clone(),
        ));
    }
}

/// Adds an AOI picked from the list to the map if no search has found it yet,
/// so its outline shows at once and offline. The next search there replaces it.
fn ensure_aoi_on_map(nearby: &mut NearbyResourcesState, aoi: &AoiListItem) {
    let known = nearby
        .items
        .iter()
        .any(|item| item.kind == NearbyKind::Aoi && item.id == aoi.id);
    if known || aoi.outline.is_empty() {
        return;
    }
    let count = aoi.outline.len() as f64;
    let (lat, lon) = aoi
        .outline
        .iter()
        .fold((0.0, 0.0), |sum, p| (sum.0 + p.0, sum.1 + p.1));
    nearby.items.push(NearbyResource {
        id: aoi.id.clone(),
        kind: NearbyKind::Aoi,
        name: aoi.name.clone(),
        lat: lat / count,
        lon: lon / count,
        outline: aoi.outline.clone(),
        rgb_image: None,
        observed_at_ms: None,
    });
    nearby.items_version += 1;
}

/// Wires the Map's AOI list: opening and closing it, the name filter, and
/// picking an AOI.
fn register_aoi_list_callbacks(
    ui: &AppWindow,
    state: &Rc<RefCell<ThirdEyeState>>,
    store: &Rc<AppStore>,
) {
    let (ui_weak, state_rc, store_rc) = (ui.as_weak(), Rc::clone(state), Rc::clone(store));
    ui.on_aoi_list_toggle(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        if state.aoi_list.is_open() {
            state.aoi_list.close();
        } else {
            let server_base = state.config.server_base_url.trim().to_owned();
            state.aoi_list.open(&store_rc, server_base);
        }
        apply_aoi_list_to_ui(&ui, &state);
    });

    let (ui_weak, state_rc) = (ui.as_weak(), Rc::clone(state));
    ui.on_aoi_list_filter(move |query| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        state.aoi_list.set_query(query.into());
        apply_aoi_list_to_ui(&ui, &state);
    });

    let (ui_weak, state_rc, store_rc) = (ui.as_weak(), Rc::clone(state), Rc::clone(store));
    ui.on_aoi_list_select(move |id| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        let Some(aoi) = state.aoi_list.find(&id, &state.nearby.items) else {
            return;
        };
        ensure_aoi_on_map(&mut state.nearby, &aoi);
        open_aoi(&mut state, &store_rc, &aoi.id, &aoi.name, &aoi.outline);
        // Out of the way: the map is fitted to the space beside the panel.
        state.aoi_list.close();
        apply_aoi_list_to_ui(&ui, &state);
        apply_aoi_panel_to_ui(&ui, &state);
        apply_map_runtime_to_ui(&ui, &state);
    });
}

/// Pushes the AOI list to the UI.
fn apply_aoi_list_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_aoi_list(state.aoi_list.data(
        &state.nearby.items,
        state.auth.is_signed_in,
        current_unix_ms(),
    ));
}

/// Wires drawing a new AOI: the tools, the corners on the map, and the form.
fn register_aoi_draw_callbacks(
    ui: &AppWindow,
    state: &Rc<RefCell<ThirdEyeState>>,
    store: &Rc<AppStore>,
) {
    type Change = Box<dyn FnOnce(&mut ThirdEyeState, &AppStore, &str)>;
    let (ui_weak, state_rc, store_rc) = (ui.as_weak(), Rc::clone(state), Rc::clone(store));
    // Runs a change with the store and server address, then refreshes the UI.
    let apply = Rc::new(move |change: Change| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        let server_base = state.config.server_base_url.trim().to_owned();
        let form_was_open = state.aoi_draw.form_open();
        change(&mut state, &store_rc, &server_base);
        apply_aoi_form_to_ui(&ui, &state);
        if state.aoi_draw.form_open() && !form_was_open {
            // The form just opened: move the outline out from under it.
            let corners = state.aoi_draw.corners().to_vec();
            focus_map_beside_panel(&mut state, &corners);
            apply_map_runtime_to_ui(&ui, &state);
        } else {
            apply_aoi_draw_to_ui(&ui, &state);
        }
    });

    let (ui_weak, state_rc, store_rc) = (ui.as_weak(), Rc::clone(state), Rc::clone(store));
    ui.on_aoi_draw_start(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        // The form takes the place of the AOI panel.
        state.aoi = None;
        let server_base = state.config.server_base_url.trim().to_owned();
        state.aoi_draw.start(&store_rc, &server_base);
        // An outline from an earlier time may be anywhere.
        let corners = state.aoi_draw.corners().to_vec();
        focus_map_beside_panel(&mut state, &corners);
        apply_aoi_form_to_ui(&ui, &state);
        apply_aoi_panel_to_ui(&ui, &state);
        apply_map_runtime_to_ui(&ui, &state);
    });

    let run = Rc::clone(&apply);
    ui.on_aoi_draw_leave(move || run(Box::new(|state, _, _| state.aoi_draw.leave())));
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_discard(move || run(Box::new(|state, store, _| state.aoi_draw.discard(store))));
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_set_rectangle(move |on| {
        run(Box::new(move |state, store, _| {
            state.aoi_draw.set_rectangle(on, store);
        }));
    });
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_undo(move || run(Box::new(|state, store, _| state.aoi_draw.undo(store))));
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_finish(move || {
        run(Box::new(|state, store, server| {
            state.aoi_draw.finish(store, server);
        }));
    });
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_click(move |x, y| {
        run(Box::new(move |state, store, server| {
            let corner = state.map_tiles.view_px_to_lat_lon(x, y, state.map.zoom);
            state.aoi_draw.add(corner, store, server);
        }));
    });
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_drag(move |index, x, y| {
        run(Box::new(move |state, _, _| {
            let to = state.map_tiles.view_px_to_lat_lon(x, y, state.map.zoom);
            if let Ok(index) = usize::try_from(index) {
                state.aoi_draw.drag(index, to);
            }
        }));
    });
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_drag_end(move || {
        run(Box::new(|state, store, _| state.aoi_draw.drag_end(store)));
    });
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_select_source(move |index| {
        run(Box::new(move |state, _, _| {
            if let Ok(index) = usize::try_from(index) {
                state.aoi_draw.select_source(index);
            }
        }));
    });
    let run = Rc::clone(&apply);
    ui.on_aoi_draw_toggle_target(move |index| {
        run(Box::new(move |state, _, _| {
            if let Ok(index) = usize::try_from(index) {
                state.aoi_draw.toggle_target(index);
            }
        }));
    });
    let run = apply;
    ui.on_aoi_draw_save(move |input| {
        run(Box::new(move |state, store, server| {
            state.aoi_draw.save(&input, store, server);
        }));
    });
}

/// Pushes the outline being drawn, placed for the current view, to the UI.
fn apply_aoi_draw_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_aoi_draw(
        state
            .aoi_draw
            .draw_data(|lat, lon| state.map_tiles.lat_lon_to_view_px(lat, lon, state.map.zoom)),
    );
}

/// Pushes the new AOI's form to the UI.
fn apply_aoi_form_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_aoi_form(state.aoi_draw.form_data());
}

/// Applies the answers drawing an AOI waits for, and opens the AOI once it is
/// created. Returns whether anything changed.
fn poll_aoi_draw_events(state: &mut ThirdEyeState, store: &AppStore) -> bool {
    let outcome = state.aoi_draw.poll(store);
    if let Some(error) = outcome.error {
        note_api_error(state, &error);
    }
    if let Some(aoi) = outcome.created {
        ensure_aoi_on_map(&mut state.nearby, &aoi);
        open_aoi(state, store, &aoi.id, &aoi.name, &aoi.outline);
    }
    outcome.changed
}

/// Applies a finished AOI listing. Returns whether anything changed.
fn poll_aoi_list_events(state: &mut ThirdEyeState, store: &AppStore) -> bool {
    let (changed, error) = state.aoi_list.poll(store, current_unix_ms());
    if let Some(error) = error {
        note_api_error(state, &error);
    }
    changed
}

/// Wires the Map's AOI panel: opening an AOI by clicking it, and the panel's
/// tabs, snapshot list/arrows and chart clicks.
fn register_aoi_panel_callbacks(
    ui: &AppWindow,
    state: &Rc<RefCell<ThirdEyeState>>,
    store: &Rc<AppStore>,
) {
    // Runs `change` on the open AOI, then refreshes the panel and the map
    // overlay.
    fn with_aoi(
        ui: &slint::Weak<AppWindow>,
        state: &Rc<RefCell<ThirdEyeState>>,
        change: impl FnOnce(&mut aoi_panel::OpenAoi),
    ) {
        let Some(ui) = ui.upgrade() else {
            return;
        };
        let Ok(mut state) = state.try_borrow_mut() else {
            return;
        };
        if let Some(aoi) = state.aoi.as_mut() {
            change(aoi);
        }
        apply_aoi_panel_to_ui(&ui, &state);
        apply_map_runtime_to_ui(&ui, &state);
    }

    let (ui_weak, state_rc, store_rc) = (ui.as_weak(), Rc::clone(state), Rc::clone(store));
    ui.on_open_aoi(move |index| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        let Some(item) = usize::try_from(index)
            .ok()
            .and_then(|i| state.nearby.items.get(i))
            .filter(|item| item.kind == NearbyKind::Aoi)
        else {
            return;
        };
        let (id, name) = (item.id.clone(), item.name.clone());
        let points = if item.outline.is_empty() {
            vec![(item.lat, item.lon)]
        } else {
            item.outline.clone()
        };
        open_aoi(&mut state, &store_rc, &id, &name, &points);
        apply_aoi_panel_to_ui(&ui, &state);
        apply_map_runtime_to_ui(&ui, &state);
    });

    let (ui_weak, state_rc) = (ui.as_weak(), Rc::clone(state));
    ui.on_aoi_close(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_rc.try_borrow_mut() else {
            return;
        };
        // Dropping it ends the worker.
        state.aoi = None;
        apply_aoi_panel_to_ui(&ui, &state);
        apply_map_runtime_to_ui(&ui, &state);
    });

    let (ui_weak, state_rc) = (ui.as_weak(), Rc::clone(state));
    ui.on_aoi_select_target(move |index| {
        with_aoi(&ui_weak, &state_rc, |aoi| {
            if let Ok(index) = usize::try_from(index) {
                aoi.select_target(index);
            }
        });
    });

    let (ui_weak, state_rc) = (ui.as_weak(), Rc::clone(state));
    ui.on_aoi_select_snapshot(move |row| {
        with_aoi(&ui_weak, &state_rc, |aoi| {
            if let Ok(row) = usize::try_from(row) {
                aoi.select_row(row);
            }
        });
    });

    let (ui_weak, state_rc) = (ui.as_weak(), Rc::clone(state));
    ui.on_aoi_step(move |direction| {
        with_aoi(&ui_weak, &state_rc, |aoi| aoi.step(direction));
    });

    let (ui_weak, state_rc) = (ui.as_weak(), Rc::clone(state));
    ui.on_aoi_chart_clicked(move |fraction| {
        with_aoi(&ui_weak, &state_rc, |aoi| aoi.select_at(fraction));
    });
}

/// Pushes the AOI panel (closed when no AOI is open) to the UI.
fn apply_aoi_panel_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_aoi_panel(
        state
            .aoi
            .as_ref()
            .map_or_else(AoiPanelData::default, aoi_panel::OpenAoi::panel_data),
    );
}

/// How often the map drops fires that are no longer active.
const FIRE_EXPIRY_INTERVAL_MS: i64 = 60_000;

/// Once a minute, drops fires detected more than `FIRE_LOOKBACK_HOURS` ago
/// from the map, including ones outside the area being searched and while
/// offline (the cache drops them too, see `NearbyCacheStore`). Returns
/// whether any were dropped.
fn expire_old_fires(state: &mut ThirdEyeState) -> bool {
    let now_ms = current_unix_ms();
    if now_ms < state.nearby.next_fire_expiry_ms {
        return false;
    }
    state.nearby.next_fire_expiry_ms = now_ms.saturating_add(FIRE_EXPIRY_INTERVAL_MS);
    let world_before = state.nearby.world_fires.len();
    let cutoff = fire_cutoff_ms(now_ms);
    state
        .nearby
        .world_fires
        .retain(|fires| fires.newest_ms.is_none_or(|at| at >= cutoff));
    let expired = expire_fires(&mut state.nearby.items, now_ms)
        || state.nearby.world_fires.len() != world_before;
    if expired {
        state.nearby.items_version += 1;
    }
    expired
}

/// Applies the open AOI's worker events. Returns whether anything changed.
fn poll_aoi_events(state: &mut ThirdEyeState) -> bool {
    let Some(aoi) = state.aoi.as_mut() else {
        return false;
    };
    let (changed, error) = aoi.poll();
    if let Some(error) = error {
        note_api_error(state, &error);
    }
    changed
}

/// Largest on-screen size, in pixels, at which an AOI still gets its badge;
/// bigger, its outline and image are marker enough.
const AOI_BADGE_MAX_SHAPE_PX: f32 = 64.0;

/// Whether an AOI with `outline` is drawn small enough at `zoom` to need its
/// badge to stay as visible as the fire and Magnetograph icons.
fn aoi_badge_needed(outline: &[(f64, f64)], tiles: &MapTilesState, zoom: u32) -> bool {
    let points: Vec<(f32, f32)> = outline
        .iter()
        .map(|&(lat, lon)| tiles.lat_lon_to_view_px(lat, lon, zoom))
        .collect();
    let span = |coord: fn(&(f32, f32)) -> f32| {
        let (lo, hi) = points
            .iter()
            .map(coord)
            .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
        hi - lo
    };
    points.is_empty() || span(|p| p.0).max(span(|p| p.1)) < AOI_BADGE_MAX_SHAPE_PX
}

/// The map's pins for `nearby.items`: one per resource, except that fires
/// too close to tell apart at this zoom share one. In a view too wide for
/// single fires, the worldwide counts take their place.
fn nearby_pins(state: &ThirdEyeState, tz: &jiff::tz::TimeZone) -> Vec<NearbyPin> {
    let (tiles, zoom) = (&state.map_tiles, state.map.zoom);
    let pin = |index: usize, item: &NearbyResource| {
        let (x, y) = tiles.lat_lon_to_view_px(item.lat, item.lon, zoom);
        NearbyPin {
            x,
            y,
            label: item.name.clone().into(),
            kind: match item.kind {
                NearbyKind::Poi => 0,
                NearbyKind::Aoi => 1,
                NearbyKind::IntermagnetAnalysis => 2,
                NearbyKind::Fire => 3,
            },
            show_icon: item.kind != NearbyKind::Aoi || aoi_badge_needed(&item.outline, tiles, zoom),
            index: i32::try_from(index).unwrap_or(-1),
            count: slint::SharedString::default(),
        }
    };
    let items = &state.nearby.items;
    let (origin_x, origin_y) = tiles.origin();
    let place = |fires: FireCount, index: Option<usize>| {
        let (x, y) = tiles.lat_lon_to_view_px(fires.lat, fires.lon, zoom);
        PlacedFire {
            x: f64::from(x) + origin_x,
            y: f64::from(y) + origin_y,
            count: fires.count,
            seen_ms: fires.newest_ms,
            index,
        }
    };
    let wide = tiles
        .view_circle(zoom)
        .is_some_and(|(_, _, radius_m)| radius_m > MAX_SEARCH_RADIUS_M);
    let fires: Vec<PlacedFire> = if wide && !state.nearby.world_fires.is_empty() {
        let world = state.nearby.world_fires.iter();
        world.map(|&fires| place(fires, None)).collect()
    } else {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.kind == NearbyKind::Fire)
            .map(|(index, item)| {
                let fire = FireCount {
                    lat: item.lat,
                    lon: item.lon,
                    count: 1,
                    newest_ms: item.observed_at_ms,
                };
                place(fire, Some(index))
            })
            .collect()
    };
    let fire_pins = group_fires(fires).into_iter().map(|group| {
        if let (1, Some(index)) = (group.count, group.index) {
            return pin(index, &items[index]);
        }
        let (x, y) = tiles.world_to_view(group.x, group.y);
        let newest = group.newest_ms.map_or_else(String::new, |ms| {
            format!(", newest {}", format_ms_minutes_in(ms, tz))
        });
        NearbyPin {
            x,
            y,
            label: format!(
                "{} fire{}{newest}",
                group.count,
                if group.count == 1 { "" } else { "s" }
            )
            .into(),
            kind: 3,
            show_icon: true,
            // Only an AOI's pin opens something.
            index: -1,
            count: short_count(group.count).into(),
        }
    });
    // Fires first, so the other pins are drawn on top of them.
    let others = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.kind != NearbyKind::Fire)
        .map(|(index, item)| pin(index, item));
    fire_pins.chain(others).collect()
}

/// Rebuilds the map's pins. Slint recreates every pin when the model is
/// replaced, so this only runs when the pins actually moved (see
/// `pins_built_for`).
fn set_nearby_pins(ui: &AppWindow, state: &ThirdEyeState) {
    let pins = nearby_pins(state, &jiff::tz::TimeZone::system());
    ui.set_nearby_pins(ModelRc::new(VecModel::from(pins)));
}

fn apply_zoom_glide_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    if let Some(anim) = &state.zoom_anim {
        ui.set_map_zoom_focus_x(anim.focus.0);
        ui.set_map_zoom_focus_y(anim.focus.1);
    }
    ui.set_map_zoom_scale(state.map_zoom_scale(Instant::now()).unwrap_or(1.0));
}

fn apply_map_runtime_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_map_status(state.map.status.clone().into());
    ui.set_nearby_status(state.nearby.status_text.clone().into());
    ui.set_zoom_text(state.map.zoom.to_string().into());
    let lat_lon = match (state.map.lat, state.map.lon) {
        (Some(lat), Some(lon)) => format!("{lat:.6}, {lon:.6}"),
        _ => "n/a".to_string(),
    };
    ui.set_lat_lon_text(lat_lon.into());
    let pin_short = match (state.map.lat, state.map.lon) {
        (Some(lat), Some(lon)) => format!("{lat:.4}, {lon:.4}"),
        _ => String::new(),
    };
    ui.set_pin_lat_lon_short(pin_short.into());
    match (state.map.lat, state.map.lon) {
        (Some(lat), Some(lon)) => {
            let (pin_x, pin_y) = state.map_tiles.lat_lon_to_view_px(lat, lon, state.map.zoom);
            ui.set_map_pin_world_x(pin_x);
            ui.set_map_pin_world_y(pin_y);
            ui.set_map_has_pin(true);
        }
        _ => {
            ui.set_map_has_pin(false);
        }
    }
    #[cfg(target_os = "macos")]
    ui.set_corelocation_debug(corelocation_debug_status(&state.map).into());
    #[cfg(not(target_os = "macos"))]
    ui.set_corelocation_debug("CoreLocation debug: not available on this platform.".into());
    let (target_vp_x, target_vp_y, viewport_width, viewport_height) =
        state.map_tiles.viewport_for_slint(state.map.zoom);
    let (display_vp_x, display_vp_y) = if let Some(anim) = &state.viewport_anim {
        let t = ease_out_cubic((anim.elapsed_ms / anim.duration_ms).clamp(0.0, 1.0)) as f32;
        (
            anim.start_vp_x + (anim.target_vp_x - anim.start_vp_x) * t,
            anim.start_vp_y + (anim.target_vp_y - anim.start_vp_y) * t,
        )
    } else {
        (target_vp_x, target_vp_y)
    };
    apply_zoom_glide_to_ui(ui, state);
    ui.invoke_set_map_viewport(display_vp_x, display_vp_y, viewport_width, viewport_height);
    let tiles = state.map_tiles.visible_tiles(state.map.zoom);
    let tile_model = VecModel::from(
        tiles
            .into_iter()
            .map(|t| MapTile {
                x: t.x,
                y: t.y,
                size: t.size,
                tile: t.image,
            })
            .collect::<Vec<_>>(),
    );
    ui.set_map_tiles(ModelRc::new(tile_model));
    // Pins sit in the map's local coordinates, so they only move when the
    // items, the zoom or the view origin change; not on a pan or tile load.
    let pins_key = (
        state.nearby.items_version,
        state.map.zoom,
        state.map_tiles.origin(),
    );
    if state.nearby.pins_built_for.replace(Some(pins_key)) != Some(pins_key) {
        set_nearby_pins(ui, state);
    }
    let aoi_shapes: Vec<AoiShape> = state
        .nearby
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.kind == NearbyKind::Aoi && item.outline.len() >= 3)
        .map(|(index, item)| {
            // The opened AOI shows the layer chosen in its panel.
            let opened = state
                .aoi
                .as_ref()
                .filter(|aoi| aoi.aoi_id == item.id)
                .and_then(aoi_panel::OpenAoi::map_layer);
            let image = opened.or_else(|| {
                state
                    .nearby
                    .aoi_images
                    .get(&item.id)
                    .map(|(_, image)| image.clone())
            });
            aoi_shape(
                &item.outline,
                &state.map_tiles,
                state.map.zoom,
                image,
                index,
            )
        })
        .collect();
    ui.set_aoi_shapes(ModelRc::new(VecModel::from(aoi_shapes)));
    apply_aoi_draw_to_ui(ui, state);
    let scale_lat = state.map.lat.unwrap_or(45.0);
    let (bar_px, bar_text) = compute_scale_bar(state.map.zoom, scale_lat);
    ui.set_scale_bar_width(bar_px);
    ui.set_scale_bar_text(bar_text.into());
    apply_stream_and_rov_runtime_to_ui(ui, state);
}

/// Plain text shown over the video while the stream starts up.
const STREAM_WAITING_TEXT: &str = "Waiting for video from the ROV...";

/// The stream status to show. While no frame has arrived, a forwarder that
/// could not reach the ROV is the most useful thing to say: otherwise the
/// user only sees ffmpeg's generic "Stream ended". The ffmpeg side (start-up
/// notes, its stderr lines, decode hiccups) is hidden behind a plain
/// "waiting" message, so the user only sees what the app is waiting for.
fn stream_status_for_display(
    status: &str,
    frames_received: u64,
    forwarder_error: Option<&str>,
) -> String {
    match forwarder_error {
        Some(error) if frames_received == 0 => format!("Could not reach the ROV: {error}"),
        _ if status.starts_with("Failed to start stream") => {
            "Could not start the video. Press Recalibrate ROV Network to try again.".to_owned()
        }
        _ => match status {
            "" | "Stream stopped." | "Stream ended." | "Waiting for the ROV connection..." => {
                status.to_owned()
            }
            _ => STREAM_WAITING_TEXT.to_owned(),
        },
    }
}

fn apply_stream_and_rov_runtime_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    ui.set_stream_status(
        stream_status_for_display(
            &state.stream.status,
            state.stream.frames_received,
            state.stream.forwarder_error().as_deref(),
        )
        .into(),
    );
    ui.set_rov_link_text(state.rov_link_text.clone().into());
    let setup = state.address_setup.as_ref().map(|(_, setup)| setup);
    ui.set_address_setup_visible(setup.is_some() && !state.address_setup_dismissed);
    ui.set_address_setup_steps(setup.map_or_default(|s| s.gui_steps.clone()).into());
    ui.set_address_setup_command(setup.map_or_default(|s| s.command.clone()).into());
    ui.set_frames_received_text(state.stream.frames_received.to_string().into());
    ui.set_stream_is_active(state.stream.controller.is_some());

    ui.set_rov_status_text(state.rov_status.status_text().to_owned().into());
    ui.set_rov_packets_received_text(state.rov_status.packets_received().to_string().into());
    ui.set_rov_listener_running(state.rov_status.is_running());

    if let Some(status) = state.rov_status.latest_status() {
        ui.set_has_rov_status(true);
        ui.set_rov_attitude_text(
            format!(
                "Attitude [rad]: pitch={:.3}, roll={:.3}, yaw={:.3}",
                status.pitch, status.roll, status.yaw
            )
            .into(),
        );
        ui.set_rov_depth_temp_text(
            format!(
                "Depth: {:.2} m | Temperature: {:.1} °C",
                status.depth, status.temperature
            )
            .into(),
        );
        ui.set_rov_coordinates_text(
            format!(
                "Coordinates: lat_degE7={}, lon_degE7={}",
                status.lat, status.lon
            )
            .into(),
        );
        ui.set_rov_imu_text(
            format!(
                "IMU gyro [0.1°/s]: x={}, y={}, z={}",
                status.imu.gyro_x, status.imu.gyro_y, status.imu.gyro_z
            )
            .into(),
        );
        let batteries_text = if status.batteries.is_empty() {
            "Batteries: no battery data in payload.".to_string()
        } else {
            let mut lines = vec!["Batteries:".to_string()];
            for battery in &status.batteries {
                lines.push(format!(
                    "ID {}: {} mV, {} (10mA), {}%",
                    battery.id, battery.voltage, battery.current, battery.remaining
                ));
            }
            lines.join("\n")
        };
        ui.set_rov_batteries_text(batteries_text.into());

        // Compact overlay values for the full-bleed stream screen.
        ui.set_rov_depth_short(format!("{:.1} m", status.depth).into());
        ui.set_rov_temp_short(format!("{:.1} \u{00b0}C", status.temperature).into());
        let heading_deg = status.yaw.to_degrees().rem_euclid(360.0);
        ui.set_rov_heading_short(format!("{heading_deg:.0}\u{00b0}").into());
        ui.set_rov_attitude_short(
            format!(
                "P {:.1}\u{00b0}  R {:.1}\u{00b0}",
                status.pitch.to_degrees(),
                status.roll.to_degrees()
            )
            .into(),
        );
        // POS: use device CoreLocation, not ROV UDP (which sends 0,0).
        let location_age_ms = current_unix_ms() - state.location_detected_at_ms;
        let pos_text = if let (Some(lat), Some(lon)) = (state.map.lat, state.map.lon) {
            if state.location_detected_at_ms > 0 && location_age_ms < 600_000 {
                format!("{lat:.4}, {lon:.4}")
            } else {
                "stale".to_string()
            }
        } else {
            "\u{2014}".to_string()
        };
        ui.set_rov_coords_short(pos_text.into());
        let battery_short = if status.batteries.is_empty() {
            "\u{2014}".to_string()
        } else {
            status
                .batteries
                .iter()
                .map(|b| format!("{}%", b.remaining))
                .collect::<Vec<_>>()
                .join(" / ")
        };
        ui.set_rov_battery_short(battery_short.into());
    } else {
        ui.set_has_rov_status(false);
        ui.set_rov_attitude_text("".into());
        ui.set_rov_depth_temp_text("".into());
        ui.set_rov_coordinates_text("".into());
        ui.set_rov_imu_text("".into());
        ui.set_rov_batteries_text("".into());
        ui.set_rov_depth_short("".into());
        ui.set_rov_temp_short("".into());
        ui.set_rov_heading_short("".into());
        ui.set_rov_attitude_short("".into());
        ui.set_rov_coords_short("".into());
        ui.set_rov_battery_short("".into());
    }
}

fn pull_configuration_from_ui(ui: &AppWindow, state: &mut ThirdEyeState, store: &AppStore) {
    state.config.rtsp_url = ui.get_rtsp_url().to_string();
    state.config.rov_http_base = ui.get_rov_http_base().to_string();
    state.config.rov_status_udp_port = ui.get_rov_status_udp_port().to_string();
    state.config.osm_tile_user_agent = ui.get_osm_tile_user_agent().to_string();
    state.config.server_base_url = ui.get_server_base_url().to_string();
    state.config.nmea_gps_port = ui.get_nmea_gps_port().to_string();
    state.config.nmea_gps_mode = ui.get_nmea_gps_mode().to_string();
    state.config.nmea_gps_protocol = ui.get_nmea_gps_protocol().to_string();
    state.config.nmea_serial_port = ui.get_nmea_serial_port().to_string();
    state.config.nmea_server_host = ui.get_nmea_server_host().to_string();
    state.config.nmea_server_port = ui.get_nmea_server_port().to_string();
    state.config.nmea_stale_timeout = ui.get_nmea_stale_timeout().to_string();
    state.config.use_saved_map_tiles = if ui.get_use_saved_map_tiles() {
        "true".to_string()
    } else {
        "false".to_string()
    };
    state.config.max_tile_storage_mb = ui.get_max_tile_storage_mb().to_string();
    // Update the disk cache on the fly so changes take effect immediately.
    if state.config.use_saved_map_tiles() {
        state.map_tiles.set_disk_cache(
            Some(store.tile_cache().clone()),
            state.config.max_tile_storage_bytes(),
        );
    } else {
        state.map_tiles.set_disk_cache(None, 0);
    }
    // Refresh the human-readable cache size for the config UI.
    state.tile_cache_size_text = tile_cache_size_text(store);
    state.auth.email = ui.get_auth_email().to_string();
    state.auth.password = ui.get_auth_password().to_string();
    if let Err(err) = store.config().save_client(&state.config.to_client_config()) {
        eprintln!("failed to persist configuration: {err:#}");
    }
}

fn persist_config(state: &ThirdEyeState, store: &AppStore) {
    if let Err(err) = store.config().save_client(&state.config.to_client_config()) {
        eprintln!("failed to persist configuration: {err:#}");
    }
}

/// Returns the local IPv4 address on the interface that has the default gateway.
///
/// Uses the UDP-connect trick: connecting a UDP socket (without sending any
/// data) to an external address forces the OS to select the outgoing interface
/// via the routing table — the same interface that a DHCP-assigned default
/// gateway uses.  Falls back to the first non-loopback IPv4 address if the
/// routing query fails.
fn detect_local_ip() -> Option<String> {
    use std::net::UdpSocket;
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0")
        && socket.connect("8.8.8.8:80").is_ok()
        && let Ok(addr) = socket.local_addr()
        && let std::net::IpAddr::V4(v4) = addr.ip()
        && !v4.is_loopback()
        && !v4.is_unspecified()
    {
        return Some(v4.to_string());
    }
    // Fallback: first non-loopback IPv4 (no internet access / VPN edge cases).
    if_addrs::get_if_addrs().ok()?.iter().find_map(|iface| {
        if iface.is_loopback() {
            return None;
        }
        if let if_addrs::IfAddr::V4(v4) = &iface.addr {
            Some(v4.ip.to_string())
        } else {
            None
        }
    })
}

/// How often the open Bluetooth GPS screen rescans for newly paired devices.
const NMEA_PORT_RESCAN_INTERVAL: Duration = Duration::from_secs(3);
/// How often the map re-reads the tile cache size while tiles keep arriving.
const TILE_CACHE_SIZE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

fn collect_nmea_serial_candidates() -> Vec<String> {
    let mut ordered = Vec::<String>::new();
    let mut seen = std::collections::HashSet::<String>::new();
    let mut add = |port: String| {
        let canonical = canonical_serial_port_name(&port);
        if seen.insert(canonical) {
            ordered.push(port);
        }
    };

    for port in third_eye_client::nmea::list_bluetooth_ports() {
        add(port);
    }
    for port in third_eye_client::nmea::list_serial_ports() {
        add(port);
    }

    ordered
}

fn refresh_nmea_serial_candidates(state: &mut ThirdEyeState) -> bool {
    third_eye_client::nmea::set_bluetooth_scan_enabled(state.config.nmea_gps_mode.trim() == "2");
    let candidates = collect_nmea_serial_candidates();
    state.nmea_serial_descriptions = third_eye_client::nmea::serial_port_descriptions();
    let mut selected = state.config.nmea_serial_port.trim().to_owned();
    if let Some(migrated) =
        third_eye_client::nmea::migrate_raw_bluetooth_port(&selected, &candidates)
    {
        selected = migrated;
    }
    if selected.is_empty() {
        let selectable = third_eye_client::nmea::auto_selectable_ports(
            &candidates,
            &state.nmea_serial_descriptions,
        );
        selected = pick_default_nmea_serial_port(&selectable).unwrap_or_default();
    }
    let selected_index = find_nmea_serial_port_index(&candidates, &selected);
    if let Some(index) = selected_index {
        selected.clone_from(&candidates[index]);
    }
    let changed = state.config.nmea_serial_port != selected;
    state.config.nmea_serial_port = selected;
    state.nmea_serial_port_index = selected_index.map_or(-1, |index| index as i32);
    state.nmea_serial_port_options = candidates;
    changed
}

/// Starts the video stream and the telemetry listener on the currently
/// detected ROV interface.
fn start_stream_and_telemetry(state: &mut ThirdEyeState, ui: &AppWindow) {
    state.stream.stop();
    let rtsp_url = state.config.rtsp_url.clone();
    let rov_interface = state.config.rov_interface().map(str::to_owned);
    state.stream.status = match state.stream.start(rtsp_url, rov_interface.as_deref()) {
        Ok(msg) => msg,
        Err(err) => format!("Failed to start stream: {err:#}"),
    };
    ui.set_has_stream_image(false);
    state.video_restart_pending = false;

    // Auto-start telemetry listener on 0.0.0.0.
    start_telemetry(state);
}

/// Starts the telemetry listener on the currently configured ROV interface,
/// unless it is already running.
fn start_telemetry(state: &mut ThirdEyeState) {
    if !state.rov_status.is_running() {
        let port = state.config.parse_rov_status_udp_port();
        match port {
            Ok(port) => {
                let bind_host = DEFAULT_ROV_UDP_BIND_HOST.to_owned();
                let iface = state.config.rov_interface().map(str::to_owned);
                if let Err(err) = state.rov_status.start(&bind_host, port, iface.as_deref()) {
                    state
                        .rov_status
                        .set_status_text(format!("Failed to start UDP listener: {err:#}"));
                }
            }
            Err(err) => {
                state
                    .rov_status
                    .set_status_text(format!("Invalid telemetry UDP port: {err:#}"));
            }
        }
    }
}

/// Starts (or restarts) the RTSP stream + telemetry listener using whatever
/// is currently in `state.config`, and switches to the Live Stream screen.
/// Shared by `navigate_stream` (Ctrl+2 / sidebar) and `go_live_with_device`
/// (Profile > Devices "Go Live" action), which first points `state.config`
/// at a specific device before calling this.
fn navigate_to_stream(state: &mut ThirdEyeState, ui: &AppWindow, store: &AppStore) {
    // Note: location is NOT refreshed here via detect_location() because
    // that call blocks the main thread (CoreLocation polling on macOS,
    // Windows GPS warmup) from inside an ObjC/winit event handler, which
    // causes panic_cannot_unwind. Location is kept up-to-date by:
    //   • the background warmup timer (macOS CoreLocation / Windows GPS)
    //   • NMEA GPS polling
    //   • explicit "Detect Location" button clicks
    // Use whatever location is already in state; the POS overlay will
    // show "stale" or "—" if the fix is missing or outdated.

    // Auto-detect ROV interface before starting stream.
    refresh_rov_network(state);
    persist_config(state, store);

    // Always restart stream+telemetry: the underlying network may have
    // changed (WiFi ↔ hotspot ↔ cable) even if the interface name didn't.
    state.stream_left_at_ms = 0;
    state.stream.stop();
    state.rov_status.stop();
    start_stream_and_telemetry(state, ui);

    state.media.stop_media_stream();
    state.active_screen = Screen::Stream;
    state.last_screen = Screen::Stream;
}

/// The address this computer should use on the ROV's network and its subnet
/// mask, or `None` when the ROV is not given as an IPv4 address.
fn suggested_client_address(rov_host: &str) -> Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
    let rov_ip = rov_host.parse::<std::net::Ipv4Addr>().ok()?;
    let mask = DEFAULT_ROV_CLIENT_NETMASK
        .parse()
        .unwrap_or(std::net::Ipv4Addr::new(255, 255, 255, 0));
    let preferred = DEFAULT_ROV_CLIENT_IP
        .parse()
        .unwrap_or(std::net::Ipv4Addr::new(192, 168, 1, 103));
    Some((suggest_client_ip(rov_ip, preferred, mask), mask))
}

/// What to do next when `link` is a cable with no address on the ROV's network.
/// Setting an address needs administrator rights, which the app never asks
/// for, so the user does it once by hand.
fn awaiting_address_hint(link: &RovLink, rov_host: &str) -> String {
    suggested_client_address(rov_host).map_or_else(String::new, |(ip, mask)| {
        address_setup_hint(HostOs::current(), &link.interface, ip, mask)
    })
}

/// Setup help for a cable with no address, when the user has to set it by hand.
fn awaiting_address_setup(link: &RovLink, rov_host: &str) -> Option<(String, AddressSetup)> {
    if link.local_ip.is_some() {
        return None;
    }
    let (ip, mask) = suggested_client_address(rov_host)?;
    Some((
        link.interface.clone(),
        address_setup(HostOs::current(), &link.interface, ip, mask),
    ))
}

/// Detects how this computer reaches the ROV and records it in `state`
/// (link, interface binding, status text). Changes no routes and never asks
/// for admin rights, so it is safe to run from a timer.
fn update_rov_link(state: &mut ThirdEyeState) -> Option<RovLink> {
    let Some(rov_host) = parse_host_from_http_base(&state.config.rov_http_base) else {
        state.rov_info = "Could not extract host from ROV HTTP API URL.".to_string();
        state.rov_link_text.clone_from(&state.rov_info);
        state.rov_link = None;
        return None;
    };
    // Sampled before the snapshot: a change that lands while detecting then
    // still differs from this signature and triggers another check.
    let signature = network_signature();
    let snapshot = snapshot_interfaces();
    state.rov_link_host.clone_from(&rov_host);
    state.link_watcher.reset(signature);
    let rov_ip = rov_host.parse::<std::net::Ipv4Addr>().ok();
    let link = rov_ip.and_then(|ip| select_rov_link(&snapshot, ip));
    let binding = plan_link_binding(
        link.as_ref(),
        &state.config.rov_network_interface,
        &|interface| {
            rov_ip.is_some_and(|ip| snapshot_has_rov_subnet_address(&snapshot, interface, ip))
        },
    );
    // The detected interface is kept even without an address yet, so stream
    // start can still set one up; only an addressed interface is bound.
    state.rov_detected_interface = binding.detected_interface;
    state.config.rov_network_interface = binding.bound_interface;
    state.rov_link_text = describe_rov_link(link.as_ref(), &rov_host, &snapshot);
    if let Some(waiting) = link.as_ref().filter(|l| l.local_ip.is_none()) {
        state.rov_link_text.push(' ');
        state
            .rov_link_text
            .push_str(&awaiting_address_hint(waiting, &rov_host));
    }
    state.rov_info.clone_from(&state.rov_link_text);
    // Show the help again for a new adapter, or after the address was
    // fixed and the cable is replugged without one.
    let setup = link
        .as_ref()
        .and_then(|l| awaiting_address_setup(l, &rov_host));
    if setup.as_ref().map(|(name, _)| name) != state.address_setup.as_ref().map(|(name, _)| name) {
        state.address_setup_dismissed = false;
    }
    state.address_setup = setup;
    state.rov_link.clone_from(&link);
    link
}

fn refresh_rov_network(state: &mut ThirdEyeState) {
    state.config.rov_status_udp_bind_host = default_rov_udp_bind_host();
    update_rov_link(state);
}

/// Runs when the machine's network changed (cable plugged or pulled, Wi-Fi
/// joined or lost): re-detects the ROV link and, if it moved, moves video and
/// telemetry onto it. Changes no system settings and asks for no admin rights.
fn handle_network_change(state: &mut ThirdEyeState, ui: &AppWindow, store: &AppStore) {
    let before = state.rov_link.clone();
    let before_host = state.rov_link_host.clone();
    let after = update_rov_link(state);
    persist_config(state, store);
    ui.set_rov_info(state.rov_info.clone().into());
    // Two devices on the same subnet give the same link, so a new target
    // host counts as a change too.
    if before == after && before_host == state.rov_link_host {
        return;
    }
    // A running telemetry listener follows the link even when no video is
    // wanted, otherwise it stays bound to the adapter that went away.
    if state.rov_status.is_running() {
        state.rov_status.stop();
        start_telemetry(state);
    }
    // Only touch a stream the user is looking at, has running, or is waiting for.
    let video_wanted = state.stream.controller.is_some()
        || state.active_screen == Screen::Stream
        || (state.video_restart_pending && state.stream_left_at_ms == 0);
    // A stream from this machine (the bundled test server) does not depend
    // on which link reaches the ROV, so leave it running.
    if !video_wanted || rtsp_url_is_independent_of_rov_link(&state.config.rtsp_url) {
        return;
    }
    state.stream.stop();
    ui.set_has_stream_image(false);
    state.video_restart_pending = true;
    if after.is_none() {
        state.stream.status = "Waiting for the ROV connection...".to_string();
        return;
    }
    start_stream_and_telemetry(state, ui);
}

// -------------------------------------------------------------------------
// Media screen helpers
// -------------------------------------------------------------------------

fn app_data_root_dir(store: &AppStore) -> PathBuf {
    match store.data_path().and_then(|p| p.parent()) {
        Some(dir) => dir.to_path_buf(),
        None => std::env::temp_dir().join("third-eye-client"),
    }
}

fn local_media_root_dir(store: &AppStore) -> PathBuf {
    app_data_root_dir(store).join("media")
}

fn remove_local_media_file(local_path: &str, media_root: &Path) {
    let path = Path::new(local_path);
    if !path.exists() {
        return;
    }
    let _ = std::fs::remove_file(path);
    // Legacy builds stored files in `<media_root>/<media_id>/<name>`. Prune
    // empty legacy folders so Finder/Explorer no longer shows stale dirs.
    if let Some(parent) = path.parent() {
        prune_empty_media_dirs(parent, media_root);
    }
}

fn prune_empty_media_dirs(start: &Path, media_root: &Path) {
    let mut current = start.to_path_buf();
    while current.starts_with(media_root) && current != media_root {
        if std::fs::remove_dir(&current).is_err() {
            break;
        }
        let Some(next) = current.parent() else {
            break;
        };
        current = next.to_path_buf();
    }
}
#[cfg(target_os = "macos")]
fn open_in_file_manager(path: &std::path::Path) -> Result<()> {
    let status = Command::new("open")
        .arg(path)
        .status()
        .with_context(|| format!("launching Finder for {}", path.display()))?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("`open` exited with status {status}")
    }
}

#[cfg(target_os = "windows")]
fn open_in_file_manager(path: &std::path::Path) -> Result<()> {
    let status = Command::new("explorer")
        .arg(path)
        .status()
        .with_context(|| format!("launching Explorer for {}", path.display()))?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("`explorer` exited with status {status}")
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_in_file_manager(path: &std::path::Path) -> Result<()> {
    let status = Command::new("xdg-open")
        .arg(path)
        .status()
        .with_context(|| format!("launching file manager for {}", path.display()))?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("`xdg-open` exited with status {status}")
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", unix)))]
fn open_in_file_manager(_path: &std::path::Path) -> Result<()> {
    anyhow::bail!("opening folders is not supported on this platform")
}

/// Spawns a background download for the given media item.
///
/// Shared by the auto-download on selection and the explicit Download button.
fn start_media_download(
    state: &mut ThirdEyeState,
    store: &AppStore,
    media_id: &str,
    name: &str,
    status_text: String,
) {
    let data_root = app_data_root_dir(store);
    let camera = state.camera_client();
    let tx = state.media.event_tx.clone();
    state.media.download_in_progress = true;
    state.media.status_text = status_text;
    let media_store = store.media().clone();
    let mid = media_id.to_owned();
    let nm = name.to_owned();
    thread::spawn(move || {
        let result = download_to_local(&media_store, &camera, &data_root, &mid, &nm)
            .map_err(|err| format!("{err:#}"));
        let _ = tx.send(MediaEvent::Download { name: nm, result });
    });
}

fn refresh_media_rows(state: &mut ThirdEyeState, store: &AppStore) {
    match store.media().list_all() {
        Ok(mut rows) => {
            for row in &mut rows {
                if let Some(path) = row.local_path.as_deref()
                    && !Path::new(path).is_file()
                {
                    let _ = store.media().forget_local(&row.media_id, &row.name);
                    row.local_path = None;
                    row.local_sha256 = None;
                }
            }
            state.media.rows = rows;
        }
        Err(err) => {
            state.media.status_text = format!("Failed to list local media: {err:#}");
        }
    }
    // Build thumbnails for newly-downloaded images.
    for row in &state.media.rows {
        if state.media.thumbnail_cache.contains_key(&row.name) {
            continue;
        }
        if is_image_name(&row.name)
            && let Some(path) = &row.local_path
            && let Some(img) = load_image_preview(path, 192)
        {
            state.media.thumbnail_cache.insert(row.name.clone(), img);
        }
    }
    // Refresh the detail panel too, so any background update is reflected.
    recompute_media_selection_details(state, store);
}

fn load_image_preview(path: &str, max_dim: u32) -> Option<slint::Image> {
    let img = image::open(path).ok()?;
    let img = img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let frame = RgbaFrame {
        width: w,
        height: h,
        rgba: rgba.into_raw(),
    };
    Some(rgba_frame_to_slint_image(&frame))
}

fn populate_capture_overlay(state: &mut ThirdEyeState, meta: &StoredCaptureMetadata) {
    state.media.capture_datetime = format_epoch_ms_datetime(meta.captured_at_ms);
    state.media.capture_depth = meta.depth_m.map_or_default(|d| format!("{d:.1} m"));
    state.media.capture_temp = meta
        .temperature_c
        .map_or_default(|t| format!("{t:.1} \u{00b0}C"));
    state.media.capture_heading = meta
        .yaw
        .map_or_default(|y| format!("{:.0}\u{00b0}", y.to_degrees().rem_euclid(360.0)));
    state.media.capture_attitude = match (meta.pitch, meta.roll) {
        (Some(p), Some(r)) => format!(
            "P {:.1}\u{00b0}  R {:.1}\u{00b0}",
            p.to_degrees(),
            r.to_degrees()
        ),
        _ => String::new(),
    };
    state.media.capture_coords = match (meta.lat_e7, meta.lon_e7) {
        (Some(lat), Some(lon)) => {
            let lat_deg = lat as f64 / 1e7;
            let lon_deg = lon as f64 / 1e7;
            format!("{lat_deg:.4}, {lon_deg:.4}")
        }
        _ => String::new(),
    };
    state.media.capture_battery = meta
        .batteries_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<Vec<serde_json::Value>>(json).ok())
        .map_or_default(|batts| {
            batts
                .iter()
                .filter_map(|b| b.get("remain").and_then(serde_json::Value::as_i64))
                .map(|r| format!("{r}%"))
                .collect::<Vec<_>>()
                .join(" / ")
        });
}

fn clear_capture_overlay(state: &mut ThirdEyeState) {
    state.media.capture_depth.clear();
    state.media.capture_temp.clear();
    state.media.capture_heading.clear();
    state.media.capture_attitude.clear();
    state.media.capture_coords.clear();
    state.media.capture_battery.clear();
    state.media.capture_datetime.clear();
}

fn recompute_media_selection_details(state: &mut ThirdEyeState, store: &AppStore) {
    let Some((media_id, name)) = state.media.selected.clone() else {
        state.media.details_text.clear();
        state.media.capture_text.clear();
        state.media.has_capture_meta = false;
        state.media.local_path.clear();
        state.media.preview_image = None;
        state.media.info_subtitle.clear();
        state.media.selected_deleted_on_rov = false;
        clear_capture_overlay(state);
        return;
    };
    let record = state
        .media
        .rows
        .iter()
        .find(|r| r.media_id == media_id && r.name == name);
    if let Some(record) = record {
        state.media.details_text = build_details_text(current_unix_ms(), record);
        state.media.info_subtitle = build_info_subtitle(record);
        state.media.local_path = record.local_path.clone().unwrap_or_default();
        state.media.selected_deleted_on_rov = record.deleted_on_rov;
        // Load preview from local file if it's an image.
        if is_image_name(&name) && !state.media.local_path.is_empty() {
            state.media.preview_image = load_image_preview(&state.media.local_path, 800);
        } else if !state.media.media_stream_active {
            state.media.preview_image = None;
        }
    } else {
        // Row was pruned (e.g. DB reset); clear selection.
        state.media.selected = None;
        state.media.details_text.clear();
        state.media.info_subtitle.clear();
        state.media.local_path.clear();
        state.media.preview_image = None;
        state.media.selected_deleted_on_rov = false;
    }
    match store.media().get_capture_metadata(&media_id, &name) {
        Ok(Some(meta)) => {
            state.media.capture_text = build_capture_text(current_unix_ms(), &meta);
            state.media.has_capture_meta = true;
            populate_capture_overlay(state, &meta);
        }
        Ok(None) => {
            state.media.capture_text.clear();
            state.media.has_capture_meta = false;
            clear_capture_overlay(state);
        }
        Err(err) => {
            state.media.capture_text = format!("Failed to load capture metadata: {err:#}");
            state.media.has_capture_meta = true;
            clear_capture_overlay(state);
        }
    }
}

fn apply_media_runtime_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    let selected = state.media.selected.clone();
    let empty_img = slint::Image::default();
    let now_ms = current_unix_ms();
    let rows: Vec<MediaRow> = state
        .media
        .rows
        .iter()
        .map(|r| {
            let thumb = state.media.thumbnail_cache.get(&r.name);
            MediaRow {
                media_id: r.media_id.clone().into(),
                name: r.name.clone().into(),
                size_text: format_bytes(r.size_bytes).into(),
                seen_text: format!("seen {}", format_relative_age(now_ms, r.last_seen_ms)).into(),
                state_text: state_label(r).into(),
                origin_text: origin_label(r).into(),
                has_local: r.local_path.is_some(),
                deleted_on_rov: r.deleted_on_rov,
                selected: matches!(
                    &selected,
                    Some((id, name)) if id == &r.media_id && name == &r.name
                ),
                thumbnail: thumb.cloned().unwrap_or_else(|| empty_img.clone()),
                has_thumbnail: thumb.is_some(),
                captured_at_text: r
                    .captured_at_ms
                    .map_or_default(format_epoch_ms_datetime)
                    .into(),
            }
        })
        .collect();
    ui.set_media_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_media_status(state.media.status_text.clone().into());
    let (sel_id, sel_name) = selected.clone().unwrap_or_default();
    ui.set_media_selected_id(sel_id.into());
    ui.set_media_selected_name(sel_name.into());
    ui.set_media_selected_details(state.media.details_text.clone().into());
    ui.set_media_selected_capture_text(state.media.capture_text.clone().into());
    ui.set_media_selected_local_path(state.media.local_path.clone().into());
    ui.set_media_selected_has_capture_meta(state.media.has_capture_meta);
    ui.set_media_download_in_progress(state.media.download_in_progress);
    ui.set_media_selected_deleted_on_rov(state.media.selected_deleted_on_rov);
    let selected_is_video = state
        .media
        .selected
        .as_ref()
        .is_some_and(|(_, name)| is_video_name(name));
    ui.set_media_selected_is_video(selected_is_video);
    ui.set_media_stream_active(state.media.media_stream_active);
    ui.set_media_info_subtitle(state.media.info_subtitle.clone().into());
    ui.set_media_capture_datetime(state.media.capture_datetime.clone().into());
    let selected_is_image = state
        .media
        .selected
        .as_ref()
        .is_some_and(|(_, name)| is_image_name(name));
    ui.set_media_selected_is_image(selected_is_image);
    ui.set_media_capture_depth(state.media.capture_depth.clone().into());
    ui.set_media_capture_temp(state.media.capture_temp.clone().into());
    ui.set_media_capture_heading(state.media.capture_heading.clone().into());
    ui.set_media_capture_attitude(state.media.capture_attitude.clone().into());
    ui.set_media_capture_coords(state.media.capture_coords.clone().into());
    ui.set_media_capture_battery(state.media.capture_battery.clone().into());
    if let Some(img) = &state.media.preview_image {
        ui.set_media_preview_image(img.clone());
        ui.set_has_media_preview(true);
    } else {
        ui.set_has_media_preview(false);
    }
}

/// Pushes the GPS receiver's live status (running, fix freshness, last
/// position and fix age) to the GPS page and the map's GPS badge.
fn apply_nmea_status_to_ui(ui: &AppWindow, state: &ThirdEyeState) {
    let gps = &state.nmea_gps;
    ui.set_nmea_gps_status(gps.status_text().to_owned().into());
    ui.set_nmea_gps_running(gps.is_running());
    let stale_ms = parse_stale_timeout_ms(&state.config.nmea_stale_timeout);
    ui.set_nmea_has_fix(gps.has_recent_fix(stale_ms));
    let position = gps
        .latest_location()
        .map_or_default(|(lat, lon)| format_lat_lon_hemisphere(lat, lon));
    ui.set_nmea_position_text(position.into());
    let last_fix = gps
        .last_fix_at_ms()
        .map_or_default(|ts| format_relative_age(current_unix_ms(), ts));
    ui.set_nmea_last_fix_text(last_fix.into());
}

fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Maximum time (ms) a scroll/gesture zoom step stays "settling" before another
/// step is allowed, even if the new zoom's tiles never finish loading (e.g.
/// offline or tile-server errors). This bounds the gate so scroll zoom can't
/// get stuck, while still rate-limiting fast scroll/gesture bursts.
const ZOOM_SETTLE_TIMEOUT_MS: i64 = 700;
const PINCH_STEP_ONE_IN_SCALE: f32 = 1.12;
const PINCH_STEP_TWO_IN_SCALE: f32 = 1.30;
const PINCH_STEP_ONE_OUT_SCALE: f32 = 0.90;
const PINCH_STEP_TWO_OUT_SCALE: f32 = 0.77;

/// Returns `true` when a scroll/gesture (mouse-wheel, trackpad, touchscreen)
/// zoom step is currently allowed.
///
/// After a step, zoom is marked "settling" by storing a deadline in
/// `settle_until_ms`. Further scroll/gesture events are ignored until the new
/// zoom level's tiles have been applied (`fallback_zoom` cleared back to
/// `None`) or the safety deadline passes. How far to scroll for a level is up to
/// `scroll_zoom`.
fn scroll_zoom_allowed(now_ms: i64, settle_until_ms: i64, fallback_zoom: Option<u32>) -> bool {
    settle_until_ms == 0 || fallback_zoom.is_none() || now_ms >= settle_until_ms
}

/// Converts cumulative pinch scale into a discrete zoom-step offset relative
/// to gesture start, capped to [-2, 2].
fn pinch_zoom_step_from_scale(scale: f32) -> i32 {
    if scale >= PINCH_STEP_TWO_IN_SCALE {
        2
    } else if scale >= PINCH_STEP_ONE_IN_SCALE {
        1
    } else if scale <= PINCH_STEP_TWO_OUT_SCALE {
        -2
    } else if scale <= PINCH_STEP_ONE_OUT_SCALE {
        -1
    } else {
        0
    }
}

/// Reconciles the ROV media list and writes a `capture_metadata` row for the
/// file that was most recently seen. Returns `(summary_text, media_id, name)`
/// so the caller can also download the file immediately.
fn attach_capture_metadata_to_latest(
    client: &CameraApiClient,
    media_store: &MediaStore,
    status: Option<&RovUdpStatus>,
    captured_at_ms: i64,
) -> Result<Option<(String, String, String)>> {
    // Snapshot existing media names so we can detect the newly captured file
    // after the ROV listing is applied (apply_rov_listing sets all rows'
    // last_seen_ms to the same value, breaking list_recent ordering).
    let known_names: std::collections::HashSet<String> = media_store
        .list_all()?
        .into_iter()
        .map(|r| r.name)
        .collect();

    let items = client.list_medias(None::<MediaScene>)?;
    media_store.apply_rov_listing(&items, None)?;

    // Identify the new item(s) that appeared on the ROV since our last sync.
    let mut new_items: Vec<&MediaInfo> = items
        .iter()
        .filter(|item| !known_names.contains(&item.name))
        .collect();
    // Sort by name descending: timestamp-based names sort newest-first.
    new_items.sort_by(|a, b| b.name.cmp(&a.name));

    let target = if let Some(newest) = new_items.first() {
        Some((newest.origin.id.clone(), newest.name.clone()))
    } else {
        // No new items — fall back to the item with the newest name
        // (timestamp-based names, so alphabetically last = most recent).
        items
            .iter()
            .max_by(|a, b| a.name.cmp(&b.name))
            .map(|item| (item.origin.id.clone(), item.name.clone()))
    };

    let Some((media_id, name)) = target else {
        return Ok(None);
    };

    media_store.attach_capture_metadata(&media_id, &name, captured_at_ms, status, None)?;
    let mut line = format!("Attached capture metadata to {name}.");
    if let Some(status) = status {
        let _ = write!(
            line,
            " depth {:.2} m, yaw {:.2} rad, lat_e7={}, lon_e7={}",
            status.depth, status.yaw, status.lat, status.lon
        );
    } else {
        line.push_str(" (no ROV telemetry snapshot was available - start the UDP listener to capture depth/yaw/coords)");
    }
    Ok(Some((line, media_id, name)))
}

fn register_callbacks(ui: &AppWindow, state: Rc<RefCell<ThirdEyeState>>, store: Rc<AppStore>) {
    let ui_weak = ui.as_weak();
    let state_for_navigate_profile = Rc::clone(&state);
    let store_for_navigate_profile = Rc::clone(&store);
    ui.on_navigate_profile(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_navigate_profile.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_navigate_profile);
        if state.last_screen == Screen::Stream {
            state.stream_left_at_ms = current_unix_ms();
        }
        state.media.stop_media_stream();
        state.active_screen = Screen::Profile;
        state.last_screen = Screen::Profile;
        // Best-effort background-less refresh on first visit only; avoids a
        // surprise network call (and error toast when offline/offshore)
        // every time the user just wants to see the cached list.
        if state.devices.rows.is_empty() {
            refresh_devices_blocking(&mut state, &store_for_navigate_profile);
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_refresh_devices = Rc::clone(&state);
    let store_for_refresh_devices = Rc::clone(&store);
    ui.on_refresh_devices(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_refresh_devices.try_borrow_mut() else {
            return;
        };
        refresh_devices_blocking(&mut state, &store_for_refresh_devices);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_select_device = Rc::clone(&state);
    ui.on_select_device(move |id| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_select_device.try_borrow_mut() else {
            return;
        };
        let id = id.to_string();
        let entering_new_device = id.is_empty();
        state.devices.selected_id = Some(id);
        apply_state_to_ui(&ui, &state);
        if entering_new_device {
            // Freshly entering "create new device" mode: seed the
            // configuration fields from whatever's currently set on the
            // Configuration page (apply_devices_to_ui above just blanked
            // them via the "no selection" branch).
            apply_device_config_draft_to_ui(
                &ui,
                &DeviceConfigDraft::default_from_config(&state.config),
            );
        }
    });

    let ui_weak = ui.as_weak();
    let state_for_create_device = Rc::clone(&state);
    let store_for_create_device = Rc::clone(&store);
    ui.on_create_device(move |name| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_create_device.try_borrow_mut() else {
            return;
        };
        let name = name.to_string();
        if name.trim().is_empty() {
            apply_state_to_ui(&ui, &state);
            return;
        }
        pull_configuration_from_ui(&ui, &mut state, &store_for_create_device);
        let server_base = state.config.server_base_url.trim().to_owned();
        // Uses whatever the user has (possibly edited) in the Configuration
        // section of the New Device form.
        let device_configuration = read_device_config_draft_from_ui(&ui).to_value();
        // Signed out or unreachable server (e.g. offshore): keep the device
        // locally; it is created server-side on the next successful refresh.
        let create_locally = |state: &mut ThirdEyeState, reason: &str| match store_for_create_device
            .device_cache()
            .create_local(&name, device_configuration.as_ref())
        {
            Ok(created) => {
                state.devices.status_text = format!(
                    "Created device \"{}\" locally ({reason}). It will sync to the server \
                         once you are signed in and online.",
                    created.name
                );
                state.devices.selected_id = Some(created.id.clone());
                state.devices.rows.push(created);
            }
            Err(err) => {
                state.devices.status_text = format!("Failed to create device: {err:#}");
            }
        };
        if !store_for_create_device.api().has_session() {
            create_locally(&mut state, "not signed in");
            apply_state_to_ui(&ui, &state);
            return;
        }
        match store_for_create_device.devices().create(
            &server_base,
            name.clone(),
            device_configuration.clone(),
        ) {
            Ok(created) => {
                state.devices.status_text = format!("Created device \"{}\".", created.name);
                if let Err(err) = store_for_create_device.device_cache().upsert(&created) {
                    eprintln!("failed to cache newly created device: {err:#}");
                }
                state.devices.selected_id = Some(created.id.clone());
                state.devices.rows.push(created);
            }
            Err(ApiError::Transport(_)) => create_locally(&mut state, "server unreachable"),
            Err(err) => {
                let expired = note_api_error(&mut state, &err);
                state.devices.status_text = if expired {
                    "Your session has expired. Sign in again to create a device.".to_string()
                } else {
                    format!("Failed to create device: {err}")
                };
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_save_device_name = Rc::clone(&state);
    let store_for_save_device_name = Rc::clone(&store);
    ui.on_save_device_name(move |id, name| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_save_device_name.try_borrow_mut() else {
            return;
        };
        let id = id.to_string();
        let name = name.to_string();
        let Some(concurrency) = state
            .devices
            .rows
            .iter()
            .find(|device| device.id == id)
            .map(|device| device.concurrency)
        else {
            apply_state_to_ui(&ui, &state);
            return;
        };
        let device_configuration = read_device_config_draft_from_ui(&ui).to_value();
        // Local-only device, signed out, or server unreachable (e.g.
        // offshore): save to the cache; the next successful refresh sends it.
        let save_locally =
            |state: &mut ThirdEyeState, reason: &str| match store_for_save_device_name
                .device_cache()
                .update_local(&id, &name, device_configuration.as_ref())
            {
                Ok(updated) => {
                    state.devices.status_text = format!(
                        "Saved device \"{}\" locally ({reason}). It will sync to the server \
                         once you are signed in and online.",
                        updated.name
                    );
                    if let Some(row) = state.devices.rows.iter_mut().find(|d| d.id == id) {
                        *row = updated;
                    }
                }
                Err(err) => {
                    state.devices.status_text = format!("Failed to save device: {err:#}");
                }
            };
        if store_for_save_device_name
            .device_cache()
            .is_pending(&id)
            .unwrap_or(false)
        {
            save_locally(&mut state, "not synced yet");
            apply_state_to_ui(&ui, &state);
            return;
        }
        if !store_for_save_device_name.api().has_session() {
            save_locally(&mut state, "not signed in");
            apply_state_to_ui(&ui, &state);
            return;
        }
        let server_base = state.config.server_base_url.trim().to_owned();
        match store_for_save_device_name.devices().update(
            &server_base,
            &id,
            concurrency,
            name.clone(),
            device_configuration.clone(),
        ) {
            Ok(updated) => {
                state.devices.status_text = format!("Saved device \"{}\".", updated.name);
                if let Err(err) = store_for_save_device_name.device_cache().upsert(&updated) {
                    eprintln!("failed to cache updated device: {err:#}");
                }
                if let Some(row) = state.devices.rows.iter_mut().find(|device| device.id == id) {
                    *row = updated;
                }
            }
            Err(ApiError::Transport(_)) => save_locally(&mut state, "server unreachable"),
            Err(err) => {
                if note_api_error(&mut state, &err) {
                    save_locally(&mut state, "your session has expired");
                } else {
                    state.devices.status_text = format!("Failed to save device: {err}");
                }
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_delete_device = Rc::clone(&state);
    let store_for_delete_device = Rc::clone(&store);
    ui.on_delete_device(move |id| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_delete_device.try_borrow_mut() else {
            return;
        };
        let id = id.to_string();
        let local_only = store_for_delete_device
            .device_cache()
            .is_pending(&id)
            .unwrap_or(false);
        if !local_only && !store_for_delete_device.api().has_session() {
            state.devices.status_text =
                "Sign in first to delete a device (requires internet access).".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        }
        let server_base = state.config.server_base_url.trim().to_owned();
        let result = if local_only {
            Ok(())
        } else {
            store_for_delete_device.devices().delete(&server_base, &id)
        };
        match result {
            Ok(()) => {
                state.devices.rows.retain(|device| device.id != id);
                if let Err(err) = store_for_delete_device.device_cache().remove(&id) {
                    eprintln!("failed to remove device from local cache: {err:#}");
                }
                if state.devices.selected_id.as_deref() == Some(id.as_str()) {
                    state.devices.selected_id = None;
                }
                if state.devices.active_device_id.as_deref() == Some(id.as_str()) {
                    state.devices.active_device_id = None;
                }
                state.devices.status_text = "Device deleted.".to_string();
            }
            Err(err) => {
                let expired = note_api_error(&mut state, &err);
                state.devices.status_text = if expired {
                    "Your session has expired. Sign in again to delete this device.".to_string()
                } else {
                    format!("Failed to delete device: {err}")
                };
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_set_active_device = Rc::clone(&state);
    let store_for_set_active_device = Rc::clone(&store);
    ui.on_set_active_device(move |id| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_set_active_device.try_borrow_mut() else {
            return;
        };
        let id = id.to_string();
        // Purely local: works offshore with no internet access to the
        // third-eye server. Only the (already offline-capable) ROV
        // connection itself needs the local network.
        match store_for_set_active_device.device_cache().set_selected(&id) {
            Ok(()) => {
                state.devices.active_device_id = Some(id.clone());
                let configuration_json = state
                    .devices
                    .rows
                    .iter()
                    .find(|device| device.id == id)
                    .and_then(|device| device.configuration.clone());
                apply_device_configuration_to_client_config(
                    &mut state,
                    &store_for_set_active_device,
                    configuration_json.as_deref(),
                );
                let device_name = state
                    .devices
                    .rows
                    .iter()
                    .find(|device| device.id == id)
                    .map_or_default(|device| device.name.clone());
                state.devices.status_text =
                    format!("\"{device_name}\" is now your active device for Map / Live Stream.");
            }
            Err(err) => {
                state.devices.status_text = format!("Failed to set active device: {err:#}");
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_open_media_folder = Rc::clone(&state);
    let store_for_open_media_folder = Rc::clone(&store);
    ui.on_open_local_media_folder(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_open_media_folder.try_borrow_mut() else {
            return;
        };
        let media_dir = local_media_root_dir(&store_for_open_media_folder);
        if let Err(err) = std::fs::create_dir_all(&media_dir) {
            state.media.status_text = format!(
                "Failed to prepare local media folder {}: {err:#}",
                media_dir.display()
            );
            apply_state_to_ui(&ui, &state);
            return;
        }
        match open_in_file_manager(&media_dir) {
            Ok(()) => {
                state.media.status_text =
                    format!("Opened local media folder: {}", media_dir.display());
            }
            Err(err) => {
                state.media.status_text = format!(
                    "Failed to open local media folder {}: {err:#}",
                    media_dir.display()
                );
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_nmea_nav = Rc::clone(&state);
    let store_for_nmea_nav = Rc::clone(&store);
    ui.on_navigate_nmea(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_nmea_nav.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_nmea_nav);
        if state.last_screen == Screen::Stream {
            state.stream_left_at_ms = current_unix_ms();
        }
        state.media.stop_media_stream();
        if refresh_nmea_serial_candidates(&mut state) {
            persist_config(&state, &store_for_nmea_nav);
        }
        state.active_screen = Screen::Nmea;
        state.last_screen = Screen::Nmea;
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_map_flicked = Rc::clone(&state);
    ui.on_map_flicked(
        move |viewport_x, viewport_y, viewport_width, viewport_height| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = state_for_map_flicked.try_borrow_mut() else {
                return;
            };
            if state.suppress_next_map_flick {
                state.suppress_next_map_flick = false;
                return;
            }
            state.viewport_anim = None;
            state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
            state.set_map_viewport(f64::from(viewport_x), f64::from(viewport_y));
            apply_map_runtime_to_ui(&ui, &state);
        },
    );

    let ui_weak = ui.as_weak();
    let state_for_map_zoom_in = Rc::clone(&state);
    ui.on_map_zoom_in(
        move |viewport_x, viewport_y, viewport_width, viewport_height| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = state_for_map_zoom_in.try_borrow_mut() else {
                return;
            };
            state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
            state.set_map_viewport(f64::from(viewport_x), f64::from(viewport_y));
            state.viewport_anim = None;
            let next_zoom = state.map.zoom.saturating_add(1).min(MAX_ZOOM);
            let (focus_x, focus_y) = state.map_tiles.zoom_focus_center();
            state.set_map_zoom(next_zoom, focus_x, focus_y);
            state.suppress_next_map_flick = true;
            state.map.status = format!("Zoomed in to {}.", state.map.zoom);
            apply_map_runtime_to_ui(&ui, &state);
        },
    );

    let ui_weak = ui.as_weak();
    let state_for_map_zoom_out = Rc::clone(&state);
    ui.on_map_zoom_out(
        move |viewport_x, viewport_y, viewport_width, viewport_height| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = state_for_map_zoom_out.try_borrow_mut() else {
                return;
            };
            state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
            state.set_map_viewport(f64::from(viewport_x), f64::from(viewport_y));
            state.viewport_anim = None;
            let next_zoom = state.map.zoom.saturating_sub(1).max(MIN_ZOOM);
            let (focus_x, focus_y) = state.map_tiles.zoom_focus_center();
            state.set_map_zoom(next_zoom, focus_x, focus_y);
            state.suppress_next_map_flick = true;
            state.map.status = format!("Zoomed out to {}.", state.map.zoom);
            apply_map_runtime_to_ui(&ui, &state);
        },
    );

    let ui_weak = ui.as_weak();
    let state_for_map_scroll_zoom = Rc::clone(&state);
    ui.on_map_scroll_zoom(
        move |delta_y, viewport_x, viewport_y, viewport_width, viewport_height| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = state_for_map_scroll_zoom.try_borrow_mut() else {
                return;
            };
            // No step while the previous one still glides in or loads.
            let now_ms = current_unix_ms();
            let ready = scroll_zoom_allowed(
                now_ms,
                state.zoom_settle_until_ms,
                state.map_tiles.fallback_zoom,
            );
            // Scroll up / away from the user zooms in, down / toward them out.
            let zoom_in = match state.scroll_zoom.step(delta_y, now_ms, ready) {
                0 => return,
                step => step > 0,
            };
            state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
            state.set_map_viewport(f64::from(viewport_x), f64::from(viewport_y));
            state.viewport_anim = None;
            let current_zoom = state.map.zoom;
            let next_zoom = if zoom_in {
                current_zoom.saturating_add(1).min(MAX_ZOOM)
            } else {
                current_zoom.saturating_sub(1).max(MIN_ZOOM)
            };
            if next_zoom == current_zoom {
                // Already at the zoom limit; nothing to do.
                return;
            }
            let (focus_x, focus_y) = state.map_tiles.zoom_focus_center();
            state.set_map_zoom(next_zoom, focus_x, focus_y);
            state.suppress_next_map_flick = true;
            let direction = if zoom_in { "in" } else { "out" };
            state.map.status = format!("Zoomed {direction} to {}.", state.map.zoom);
            // Engage the settle gate: the next scroll/gesture is ignored until
            // the new zoom's tiles are applied or this deadline passes.
            state.zoom_settle_until_ms = current_unix_ms() + ZOOM_SETTLE_TIMEOUT_MS;
            apply_map_runtime_to_ui(&ui, &state);
        },
    );

    let state_for_map_pinch_zoom_start = Rc::clone(&state);
    ui.on_map_pinch_zoom_start(move || {
        let Ok(mut state) = state_for_map_pinch_zoom_start.try_borrow_mut() else {
            return;
        };
        state.pinch_start_zoom = Some(state.map.zoom);
        state.pinch_last_step = 0;
    });

    let ui_weak = ui.as_weak();
    let state_for_map_pinch_zoom_update = Rc::clone(&state);
    ui.on_map_pinch_zoom_update(
        move |scale, focus_x, focus_y, viewport_x, viewport_y, viewport_width, viewport_height| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = state_for_map_pinch_zoom_update.try_borrow_mut() else {
                return;
            };
            state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
            state.set_map_viewport(f64::from(viewport_x), f64::from(viewport_y));
            state.viewport_anim = None;

            let current_zoom = state.map.zoom;
            let start_zoom = *state.pinch_start_zoom.get_or_insert(current_zoom);
            let desired_step = pinch_zoom_step_from_scale(scale);
            if desired_step == state.pinch_last_step {
                return;
            }

            // Reuse the same settle gate as wheel/scroll zoom:
            // fast tile availability allows the next step quickly, while slow
            // or missing tiles naturally slow further zoom progression.
            if !scroll_zoom_allowed(
                current_unix_ms(),
                state.zoom_settle_until_ms,
                state.map_tiles.fallback_zoom,
            ) {
                return;
            }

            let target_zoom =
                (start_zoom as i32 + desired_step).clamp(MIN_ZOOM as i32, MAX_ZOOM as i32) as u32;
            state.pinch_last_step = desired_step;
            if target_zoom == state.map.zoom {
                return;
            }
            state.set_map_zoom(target_zoom, f64::from(focus_x), f64::from(focus_y));
            state.suppress_next_map_flick = true;
            state.zoom_settle_until_ms = current_unix_ms() + ZOOM_SETTLE_TIMEOUT_MS;
            state.map.status = format!("Pinch zoomed to {}.", state.map.zoom);
            apply_map_runtime_to_ui(&ui, &state);
        },
    );

    let state_for_map_pinch_zoom_end = Rc::clone(&state);
    ui.on_map_pinch_zoom_end(move || {
        let Ok(mut state) = state_for_map_pinch_zoom_end.try_borrow_mut() else {
            return;
        };
        state.pinch_start_zoom = None;
        state.pinch_last_step = 0;
    });

    register_aoi_panel_callbacks(ui, &state, &store);
    register_aoi_list_callbacks(ui, &state, &store);
    register_aoi_draw_callbacks(ui, &state, &store);

    let ui_weak = ui.as_weak();
    let state_for_map_center_on_pin = Rc::clone(&state);
    ui.on_center_map_on_pin(
        move |_viewport_x, _viewport_y, viewport_width, viewport_height| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = state_for_map_center_on_pin.try_borrow_mut() else {
                return;
            };
            state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
            state.map_tiles.fallback_zoom = None;
            let old_offset = state.map_tiles.offset();
            // Non-blocking: try NMEA GPS, then CoreLocation cached fix.
            // Never call the blocking detect_location() from an event handler.
            let fresh = if let Some((lat, lon)) = state.nmea_gps.latest_location() {
                Some((lat, lon, "GPS (NMEA/TCP)".to_string()))
            } else {
                #[cfg(target_os = "macos")]
                {
                    check_corelocation_warmup_fix(&state.map)
                        .map(|(lat, lon)| (lat, lon, "macOS CoreLocation (native)".to_string()))
                }
                #[cfg(not(target_os = "macos"))]
                {
                    None
                }
            };
            if let Some((lat, lon, source)) = fresh {
                state.map.lat = Some(lat);
                state.map.lon = Some(lon);
                state.location_detected_at_ms = current_unix_ms();
                state.load_map_tile_for_current_location(format!(
                    "Centered on device location via {source}: lat={lat:.6}, lon={lon:.6}."
                ));
            } else if state.map.lat.is_some() && state.map.lon.is_some() {
                state.load_map_tile_for_current_location(
                    "Centered on last known location.".to_string(),
                );
            } else {
                state.map.status =
                    "No location available. Use Detect Location button first.".to_string();
            }
            // Re-express the old offset in the (possibly rebased) local space.
            let (old_vp_x, old_vp_y) = state.map_tiles.viewport_for_offset(old_offset);
            let (target_vp_x, target_vp_y, _, _) =
                state.map_tiles.viewport_for_slint(state.map.zoom);
            if (old_vp_x - target_vp_x).abs() > 1.0 || (old_vp_y - target_vp_y).abs() > 1.0 {
                state.viewport_anim = Some(ViewportAnimation {
                    start_vp_x: old_vp_x,
                    start_vp_y: old_vp_y,
                    target_vp_x,
                    target_vp_y,
                    elapsed_ms: 0.0,
                    duration_ms: 300.0,
                });
            }
            state.suppress_next_map_flick = true;
            apply_map_runtime_to_ui(&ui, &state);
        },
    );

    let ui_weak = ui.as_weak();
    let state_for_map_navigation = Rc::clone(&state);
    let store_for_map_navigation = Rc::clone(&store);
    ui.on_navigate_map(move |content_width, content_height| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_map_navigation.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_map_navigation);
        if state.last_screen == Screen::Stream {
            state.stream_left_at_ms = current_unix_ms();
        }
        state.media.stop_media_stream();
        state.active_screen = Screen::Map;
        // Map fills the entire content panel
        let est_width = f64::from(content_width).max(320.0);
        let est_height = f64::from(content_height).max(320.0);
        state.set_map_visible_size(est_width, est_height);
        state.map_tiles.fallback_zoom = None;
        state.auto_refresh_map_on_tab_enter();
        state.last_screen = Screen::Map;
        maybe_start_nearby_fetch(&mut state, &store_for_map_navigation);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_stream_navigation = Rc::clone(&state);
    let store_for_stream_navigation = Rc::clone(&store);
    ui.on_navigate_stream(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_stream_navigation.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_stream_navigation);
        navigate_to_stream(&mut state, &ui, &store_for_stream_navigation);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_go_live = Rc::clone(&state);
    let store_for_go_live = Rc::clone(&store);
    ui.on_go_live_with_device(move |id| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_go_live.try_borrow_mut() else {
            return;
        };
        let id = id.to_string();
        pull_configuration_from_ui(&ui, &mut state, &store_for_go_live);
        // Mark the picked device active (local-only, offshore-safe) and
        // apply whatever RTSP/ROV HTTP settings its `configuration` blob
        // carries, so "go live" connects with *this* device's own settings.
        match store_for_go_live.device_cache().set_selected(&id) {
            Ok(()) => {
                state.devices.active_device_id = Some(id.clone());
                let configuration_json = state
                    .devices
                    .rows
                    .iter()
                    .find(|device| device.id == id)
                    .and_then(|device| device.configuration.clone());
                apply_device_configuration_to_client_config(
                    &mut state,
                    &store_for_go_live,
                    configuration_json.as_deref(),
                );
            }
            Err(err) => {
                eprintln!("failed to set active device before going live: {err:#}");
            }
        }
        navigate_to_stream(&mut state, &ui, &store_for_go_live);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_default_test_rtsp = Rc::clone(&state);
    let store_for_default_test_rtsp = Rc::clone(&store);
    ui.on_use_default_test_rtsp(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_default_test_rtsp.try_borrow_mut() else {
            return;
        };
        DEFAULT_TEST_RTSP.clone_into(&mut state.config.rtsp_url);
        persist_config(&state, &store_for_default_test_rtsp);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_default_rov_rtsp = Rc::clone(&state);
    let store_for_default_rov_rtsp = Rc::clone(&store);
    ui.on_use_default_rov_rtsp(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_default_rov_rtsp.try_borrow_mut() else {
            return;
        };
        DEFAULT_ROV_RTSP.clone_into(&mut state.config.rtsp_url);
        persist_config(&state, &store_for_default_rov_rtsp);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_default_rov_http = Rc::clone(&state);
    let store_for_default_rov_http = Rc::clone(&store);
    ui.on_use_default_rov_http_base(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_default_rov_http.try_borrow_mut() else {
            return;
        };
        DEFAULT_ROV_HTTP_BASE.clone_into(&mut state.config.rov_http_base);
        state.config.rov_status_udp_bind_host = default_rov_udp_bind_host();
        persist_config(&state, &store_for_default_rov_http);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_use_host_from_base = Rc::clone(&state);
    let store_for_use_host_from_base = Rc::clone(&store);
    ui.on_use_host_from_rov_http_base(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_use_host_from_base.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_use_host_from_base);
        state.config.rov_status_udp_bind_host = default_rov_udp_bind_host();
        persist_config(&state, &store_for_use_host_from_base);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_default_rov_udp_port = Rc::clone(&state);
    let store_for_default_rov_udp_port = Rc::clone(&store);
    ui.on_use_default_rov_status_udp_port(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_default_rov_udp_port.try_borrow_mut() else {
            return;
        };
        state.config.rov_status_udp_port = ROV_STATUS_UDP_PORT.to_string();
        persist_config(&state, &store_for_default_rov_udp_port);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_default_osm_ua = Rc::clone(&state);
    let store_for_default_osm_ua = Rc::clone(&store);
    ui.on_use_default_osm_tile_user_agent(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_default_osm_ua.try_borrow_mut() else {
            return;
        };
        DEFAULT_OSM_TILE_USER_AGENT.clone_into(&mut state.config.osm_tile_user_agent);
        persist_config(&state, &store_for_default_osm_ua);
        apply_state_to_ui(&ui, &state);
    });

    let state_for_dismiss_address_setup = Rc::clone(&state);
    ui.on_dismiss_address_setup(move || {
        if let Ok(mut state) = state_for_dismiss_address_setup.try_borrow_mut() {
            state.address_setup_dismissed = true;
        }
    });

    let ui_weak = ui.as_weak();
    let state_for_recalibrate = Rc::clone(&state);
    let store_for_recalibrate = Rc::clone(&store);
    ui.on_recalibrate_rov_network(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_recalibrate.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_recalibrate);

        // Re-detect how the ROV is reached (nothing is changed on the system,
        // no admin rights are involved), then move telemetry and video onto
        // it. A running stream also gets a fresh ffmpeg process, RTSP session
        // and keyframe: the only thing that reliably clears on-screen decode
        // corruption (garbled/blocky video). Clicking Recalibrate from
        // Settings with no stream running stays a pure detection.
        refresh_rov_network(&mut state);
        persist_config(&state, &store_for_recalibrate);
        if state.rov_status.is_running() {
            state.rov_status.stop();
            start_telemetry(&mut state);
        }
        if state.stream.controller.is_some()
            || (state.video_restart_pending && state.rov_link.is_some())
        {
            start_stream_and_telemetry(&mut state, &ui);
        }
        apply_state_to_ui(&ui, &state);
    });

    // Profile action bar: Save writes the settings fields to disk; Discard
    // puts the last saved values back into them.
    let ui_weak = ui.as_weak();
    let state_for_save_settings = Rc::clone(&state);
    let store_for_save_settings = Rc::clone(&store);
    ui.on_save_settings(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_save_settings.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_save_settings);
        apply_state_to_ui(&ui, &state);
    });
    let ui_weak = ui.as_weak();
    let state_for_discard_settings = Rc::clone(&state);
    ui.on_discard_settings(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(state) = state_for_discard_settings.try_borrow() else {
            return;
        };
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_default_server_url = Rc::clone(&state);
    let store_for_default_server_url = Rc::clone(&store);
    ui.on_use_default_server_base_url(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_default_server_url.try_borrow_mut() else {
            return;
        };
        DEFAULT_SERVER_BASE_URL.clone_into(&mut state.config.server_base_url);
        persist_config(&state, &store_for_default_server_url);
        apply_state_to_ui(&ui, &state);
    });
    let ui_weak = ui.as_weak();
    let state_for_check_updates = Rc::clone(&state);
    ui.on_check_for_updates(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_check_updates.try_borrow_mut() else {
            return;
        };
        state.start_update_check(true);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_download_update = Rc::clone(&state);
    ui.on_download_update(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_download_update.try_borrow_mut() else {
            return;
        };
        if !state.update.update_available || state.update.download_url.trim().is_empty() {
            state.update.status_text =
                "No update download is available yet. Check for updates first.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        }
        match webbrowser::open(&state.update.download_url) {
            Ok(()) => {
                state.update.status_text = format!(
                    "Opened download link for v{} in your browser.",
                    state.update.latest_version
                );
            }
            Err(err) => {
                state.update.status_text = format!("Failed to open update download link: {err:#}");
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_list_medias = Rc::clone(&state);
    let store_for_list_medias = Rc::clone(&store);
    ui.on_list_medias(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_list_medias.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_list_medias);
        let client = state.camera_client();
        let media_store = store_for_list_medias.media().clone();
        let tx = state.media.event_tx.clone();
        state.rov_info = "Listing media on ROV...".to_string();
        thread::spawn(move || {
            let rov_info = match client.list_medias(None::<MediaScene>) {
                Ok(items) => {
                    let rendered = if items.is_empty() {
                        "No media files on camera.".to_string()
                    } else {
                        let mut lines = vec![format!("Media files ({}):", items.len())];
                        for item in &items {
                            lines.push(format!(
                                "- {} ({} bytes){}",
                                item.name,
                                item.size,
                                if item.canplayback { " [video]" } else { "" }
                            ));
                        }
                        lines.join("\n")
                    };
                    match media_store.apply_rov_listing(&items, None) {
                        Ok(report) => format!(
                            "{rendered}\n[sync] new={}, updated={}, disappeared_now={}",
                            report.new_media, report.updated_media, report.disappeared_media
                        ),
                        Err(err) => {
                            format!("{rendered}\n[sync] failed to update local registry: {err:#}")
                        }
                    }
                }
                Err(err) => format!("List medias failed: {err:#}"),
            };
            let _ = tx.send(MediaEvent::ListMedias { rov_info });
        });
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_capture = Rc::clone(&state);
    let store_for_capture = Rc::clone(&store);
    ui.on_capture_photo(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_capture.try_borrow_mut() else {
            return;
        };
        if state.media.capture_in_progress {
            return;
        }
        pull_configuration_from_ui(&ui, &mut state, &store_for_capture);

        // Refresh location from the best non-blocking source before capture so
        // the freshest possible coordinates are attached to the photo metadata.
        {
            let fresh_fix: Option<(f64, f64)> = state.nmea_gps.latest_location().or({
                #[cfg(target_os = "macos")]
                {
                    check_corelocation_warmup_fix(&state.map)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    None
                }
            });
            if let Some((lat, lon)) = fresh_fix {
                state.map.lat = Some(lat);
                state.map.lon = Some(lon);
                state.location_detected_at_ms = current_unix_ms();
            }
        }
        // Snapshot the latest ROV telemetry *before* the capture call so we
        // attribute the correct depth/attitude/coords to the image.
        let mut status_snapshot: Option<RovUdpStatus> = state.rov_status.latest_status().cloned();
        // The ROV UDP always sends 0,0 for lat/lon — override with the
        // device's native GPS position (same source as the POS overlay).
        if let Some(ref mut status) = status_snapshot {
            let location_age_ms = current_unix_ms() - state.location_detected_at_ms;
            if let (Some(lat), Some(lon)) = (state.map.lat, state.map.lon)
                && state.location_detected_at_ms > 0
                && location_age_ms < 600_000
            {
                status.lat = (lat * 1e7) as i32;
                status.lon = (lon * 1e7) as i32;
            }
        }
        let captured_at_ms = current_unix_ms();

        let client = state.camera_client();
        let media_store = store_for_capture.media().clone();
        let tx = state.media.event_tx.clone();
        let data_root = app_data_root_dir(&store_for_capture);
        state.media.capture_in_progress = true;
        state.rov_info = "Capturing photo...".to_string();
        if state.active_screen == Screen::Stream {
            state.stream.status = "Capturing photo...".to_string();
        }
        thread::spawn(move || {
            match client.capture(PhotoFormat::Jpeg, 1) {
                Ok(resp) => {
                    let msg = resp.msg.as_deref().unwrap_or("success");
                    let capture_msg = format!("Capture OK: {msg}");
                    // Give the camera a brief moment to materialise the file.
                    std::thread::sleep(Duration::from_millis(400));
                    let attached_text = match attach_capture_metadata_to_latest(
                        &client,
                        &media_store,
                        status_snapshot.as_ref(),
                        captured_at_ms,
                    ) {
                        Ok(Some((line, media_id, name))) => {
                            // Auto-download the freshly captured image so it's
                            // available locally right away (optimised JPEG).
                            if let Err(err) = download_to_local(
                                &media_store,
                                &client,
                                &data_root,
                                &media_id,
                                &name,
                            ) {
                                eprintln!("auto-download of {name} after capture failed: {err:#}");
                            }
                            line
                        }
                        Ok(None) => String::new(),
                        Err(err) => format!("Capture metadata attach failed: {err:#}"),
                    };
                    let _ = tx.send(MediaEvent::Capture {
                        capture_msg,
                        attached_text,
                    });
                }
                Err(err) => {
                    let _ = tx.send(MediaEvent::Capture {
                        capture_msg: format!("Capture failed: {err:#}"),
                        attached_text: String::new(),
                    });
                }
            }
        });
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_sign_in = Rc::clone(&state);
    let store_for_sign_in = Rc::clone(&store);
    ui.on_sign_in(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_sign_in.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_sign_in);
        let email = state.auth.email.trim().to_owned();
        let password = state.auth.password.clone();
        let server_base = state.config.server_base_url.trim().to_owned();
        if email.is_empty() || password.is_empty() {
            state.auth.status_text = "Email and password are required to sign in.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        }
        match store_for_sign_in
            .auth()
            .login(&server_base, &email, &password)
        {
            Ok(outcome) => {
                // Drops anything a search still running at sign-out wrote
                // back; the next search refills it for this account.
                if let Err(err) = store_for_sign_in.nearby_cache().clear() {
                    eprintln!("failed to clear the nearby cache: {err:#}");
                }
                if let Err(err) = store_for_sign_in.aoi_cache().clear() {
                    eprintln!("failed to clear the AOI cache: {err:#}");
                }
                if let Err(err) = store_for_sign_in.aoi_list_cache().clear() {
                    eprintln!("{err:#}");
                }
                state.aoi_list = aoi_list::AoiListState::new();
                apply_aoi_list_to_ui(&ui, &state);
                state.auth.is_signed_in = true;
                state.auth.is_admin = store_for_sign_in.api().is_admin();
                state.auth.signed_in_as.clone_from(&outcome.email);
                // The "Signed in as <email>" line is rendered from
                // `auth_signed_in_as`; keep the status line complementary so
                // the UI doesn't print the email twice.
                state.auth.status_text = "Signed in successfully.".to_string();
                // Do NOT keep the plaintext password in the state or UI.
                state.auth.password.clear();
                // Immediately sync the device list from the server now that
                // we have a valid session, and reset the nearby-search timer
                // so the Map fetches fresh pins on the next tick.
                refresh_devices_blocking(&mut state, &store_for_sign_in);
                state.nearby.next_fetch_at_ms = 0;
                state.nearby.backoff_until_ms = 0;
            }
            Err(err) => {
                state.auth.is_signed_in = false;
                state.auth.status_text = format!("Sign in failed: {err}");
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_sign_out = Rc::clone(&state);
    let store_for_sign_out = Rc::clone(&store);
    ui.on_sign_out(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_sign_out.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_sign_out);
        let server_base = state.config.server_base_url.trim().to_owned();
        // The map's resources are account data: forget them, on disk too.
        if let Err(err) = store_for_sign_out.nearby_cache().clear() {
            eprintln!("failed to clear the nearby cache: {err:#}");
        }
        let nearby = &mut state.nearby;
        nearby.items.clear();
        nearby.items_version += 1;
        nearby.aoi_images.clear();
        nearby.covered = None;
        nearby.world_fires.clear();
        nearby.world_fires_at_ms = 0;
        nearby.saved_at_ms = None;
        nearby.home_view = HomeView::NotStarted;
        state.aoi = None;
        if let Err(err) = store_for_sign_out.aoi_cache().clear() {
            eprintln!("failed to clear the AOI cache: {err:#}");
        }
        state.aoi_list = aoi_list::AoiListState::new();
        if let Err(err) = store_for_sign_out.aoi_list_cache().clear() {
            eprintln!("{err:#}");
        }
        // Before the new one below, which picks up a saved outline.
        if let Err(err) = store_for_sign_out.config().clear(config_keys::AOI_DRAFT) {
            eprintln!("{err:#}");
        }
        state.aoi_draw = aoi_draw::AoiDraw::new(&store_for_sign_out);
        apply_aoi_list_to_ui(&ui, &state);
        apply_aoi_draw_to_ui(&ui, &state);
        apply_aoi_panel_to_ui(&ui, &state);
        match store_for_sign_out.auth().logout(&server_base) {
            Ok(()) => {
                state.auth.is_signed_in = false;
                state.auth.signed_in_as.clear();
                state.auth.status_text = "Signed out.".to_string();
            }
            Err(err) => {
                // Local session is cleared inside `logout` even on error.
                state.auth.is_signed_in = false;
                state.auth.signed_in_as.clear();
                state.auth.status_text = format!("Signed out locally (server: {err}).");
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_detect_location = Rc::clone(&state);
    let store_for_detect_location = Rc::clone(&store);
    ui.on_detect_location(move |viewport_width, viewport_height| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_detect_location.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_detect_location);
        state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
        // Non-blocking: try NMEA GPS then CoreLocation cached fix.
        // Restart CoreLocation updates so the background timer delivers a
        // fresh fix within the next polling cycle.
        #[cfg(target_os = "macos")]
        prime_corelocation_at_startup(&mut state.map);
        let fresh = if let Some((lat, lon)) = state.nmea_gps.latest_location() {
            Some((lat, lon, "GPS (NMEA/TCP)".to_string()))
        } else {
            #[cfg(target_os = "macos")]
            {
                check_corelocation_warmup_fix(&state.map)
                    .map(|(lat, lon)| (lat, lon, "macOS CoreLocation (native)".to_string()))
            }
            #[cfg(not(target_os = "macos"))]
            {
                None
            }
        };
        // Linux / others: retry the approximate IP lookup in the background.
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        if fresh.is_none() && state.startup_location_rx.is_none() {
            state.startup_location_rx = Some(spawn_ip_location_lookup());
        }
        if let Some((lat, lon, source)) = fresh {
            state.map.lat = Some(lat);
            state.map.lon = Some(lon);
            state.location_detected_at_ms = current_unix_ms();
            state.load_map_tile_for_current_location(format!(
                "Detected location via {source}: lat={lat:.6}, lon={lon:.6}. Map auto-refreshed."
            ));
        } else {
            // No cached fix yet — reset the warmup flag so the 16 ms timer
            // resumes polling and will apply the fix as soon as it arrives.
            state.location_detected_at_ms = 0;
            state.map.status =
                "Detecting location in background. The map will update automatically.".to_string();
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_load_map_tile = Rc::clone(&state);
    let store_for_load_map_tile = Rc::clone(&store);
    ui.on_load_map_tile(move |viewport_width, viewport_height| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_load_map_tile.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_load_map_tile);
        state.set_map_visible_size(f64::from(viewport_width), f64::from(viewport_height));
        state.load_map_tile_for_current_location(
            "Loaded OpenStreetMap tile for detected location.".to_string(),
        );
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_open_map = Rc::clone(&state);
    ui.on_open_interactive_map(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_open_map.try_borrow_mut() else {
            return;
        };
        state.map.status = match (state.map.lat, state.map.lon) {
            (Some(lat), Some(lon)) => {
                let url = format!(
                    "https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map={}/{lat}/{lon}",
                    state.map.zoom
                );
                match webbrowser::open(&url) {
                    Ok(()) => "Opened map in browser.".to_string(),
                    Err(err) => format!("Failed to open browser map: {err:#}"),
                }
            }
            _ => "No location set. Use Detect location first.".to_string(),
        };
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_start_stream = Rc::clone(&state);
    let store_for_start_stream = Rc::clone(&store);
    ui.on_start_stream(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_start_stream.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_start_stream);
        state.stream.stop();
        let rtsp_url = state.config.rtsp_url.clone();
        let rov_interface = state.config.rov_interface().map(str::to_owned);
        state.stream.status = match state.stream.start(rtsp_url, rov_interface.as_deref()) {
            Ok(msg) => msg,
            Err(err) => format!("Failed to start stream: {err:#}"),
        };
        ui.set_has_stream_image(false);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_stop_stream = Rc::clone(&state);
    ui.on_stop_stream(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_stop_stream.try_borrow_mut() else {
            return;
        };
        state.stream.stop();
        state.video_restart_pending = false;
        ui.set_has_stream_image(false);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_start_rov_listener = Rc::clone(&state);
    let store_for_start_rov_listener = Rc::clone(&store);
    ui.on_start_rov_status_listener(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_start_rov_listener.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_start_rov_listener);
        state.rov_status.stop();
        let port = match state.config.parse_rov_status_udp_port() {
            Ok(port) => port,
            Err(err) => {
                state
                    .rov_status
                    .set_status_text(format!("Invalid telemetry UDP port: {err:#}"));
                apply_state_to_ui(&ui, &state);
                return;
            }
        };
        let bind_host = state.config.rov_status_udp_bind_host.clone();
        let iface = state.config.rov_interface().map(str::to_owned);
        if let Err(err) = state.rov_status.start(&bind_host, port, iface.as_deref()) {
            state
                .rov_status
                .set_status_text(format!("Failed to start UDP listener: {err:#}"));
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_stop_rov_listener = Rc::clone(&state);
    ui.on_stop_rov_status_listener(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_stop_rov_listener.try_borrow_mut() else {
            return;
        };
        state.rov_status.stop();
        apply_state_to_ui(&ui, &state);
    });

    // --- NMEA GPS callbacks ---

    let ui_weak = ui.as_weak();
    let state_for_set_nmea_mode = Rc::clone(&state);
    let store_for_set_nmea_mode = Rc::clone(&store);
    ui.on_set_nmea_gps_mode(move |mode| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_set_nmea_mode.try_borrow_mut() else {
            return;
        };
        state.config.nmea_gps_mode = mode.to_string();
        if mode == 2 {
            let _ = refresh_nmea_serial_candidates(&mut state);
        }
        persist_config(&state, &store_for_set_nmea_mode);
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_set_nmea_protocol = Rc::clone(&state);
    let store_for_set_nmea_protocol = Rc::clone(&store);
    ui.on_set_nmea_gps_protocol(move |protocol| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_set_nmea_protocol.try_borrow_mut() else {
            return;
        };
        state.config.nmea_gps_protocol = protocol.to_string();
        persist_config(&state, &store_for_set_nmea_protocol);
        ui.set_nmea_gps_protocol(protocol);
    });

    // Appearance lives under its own key and is saved the moment it changes,
    // outside the ROV/GPS config save flow.
    let saved_theme = store.config().get(config_keys::THEME).ok().flatten();
    let saved_light = saved_theme.as_deref() == Some("light");
    ui.set_light_theme(saved_light);
    if let Ok(mut state) = state.try_borrow_mut() {
        state.set_map_tile_style(saved_light);
    }
    let store_for_theme = Rc::clone(&store);
    let state_for_theme = Rc::clone(&state);
    ui.on_set_light_theme(move |light| {
        if let Ok(mut state) = state_for_theme.try_borrow_mut() {
            state.set_map_tile_style(light);
        }
        let value = if light { "light" } else { "dark" };
        if let Err(err) = store_for_theme.config().set(config_keys::THEME, value) {
            eprintln!("failed to persist theme: {err:#}");
        }
    });

    let ui_weak = ui.as_weak();
    let state_for_select_nmea_serial_port = Rc::clone(&state);
    let store_for_select_nmea_serial_port = Rc::clone(&store);
    ui.on_select_nmea_serial_port(move |port| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_select_nmea_serial_port.try_borrow_mut() else {
            return;
        };
        // The dropdown shows labels ("COM7 — Printer (USB)"); keep the plain port.
        state.config.nmea_serial_port = third_eye_client::nmea::resolve_serial_port_label(
            port.as_str(),
            &state.nmea_serial_port_options,
            &state.nmea_serial_descriptions,
        );
        state.nmea_serial_port_index = find_nmea_serial_port_index(
            &state.nmea_serial_port_options,
            &state.config.nmea_serial_port,
        )
        .map_or(-1, |index| index as i32);
        persist_config(&state, &store_for_select_nmea_serial_port);
        ui.set_nmea_serial_port_index(state.nmea_serial_port_index);
        ui.set_nmea_serial_port(state.config.nmea_serial_port.clone().into());
    });

    let ui_weak = ui.as_weak();
    let state_for_start_nmea = Rc::clone(&state);
    let store_for_start_nmea = Rc::clone(&store);
    ui.on_start_nmea_gps(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_start_nmea.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_start_nmea);
        state.nmea_gps.stop();

        let mode: i32 = state.config.nmea_gps_mode.trim().parse().unwrap_or(0);
        let protocol = GpsProtocol::from_config(&state.config.nmea_gps_protocol);

        if mode == 1 {
            // --- Connect to Server mode (TCP client) ---
            let host = state.config.nmea_server_host.clone();
            let port_text = state.config.nmea_server_port.trim().to_owned();
            let port: u16 = match port_text.parse() {
                Ok(p) if p > 0 => p,
                _ => {
                    ui.set_nmea_gps_status("Invalid server port.".into());
                    apply_state_to_ui(&ui, &state);
                    return;
                }
            };
            match state.nmea_gps.start_client(&host, port, protocol) {
                Ok(_msg) => {}
                Err(err) => {
                    ui.set_nmea_gps_status(
                        format!("Failed to connect to GPS server: {err:#}").into(),
                    );
                }
            }
            apply_state_to_ui(&ui, &state);
            return;
        }

        if mode == 2 {
            // --- Bluetooth mode ---
            if refresh_nmea_serial_candidates(&mut state) {
                persist_config(&state, &store_for_start_nmea);
            }
            let serial_ports = state.nmea_serial_port_options.clone();
            let port_path = state.config.nmea_serial_port.trim().to_owned();
            if port_path.is_empty() {
                ui.set_nmea_gps_status(
                    "No serial ports detected. Pair the Bluetooth GPS or connect it via USB first."
                        .into(),
                );
                apply_state_to_ui(&ui, &state);
                return;
            }
            let canonical_selected = canonical_serial_port_name(&port_path);
            let detected_selected = serial_ports
                .iter()
                .any(|p| canonical_serial_port_name(p) == canonical_selected);
            if !serial_ports.is_empty() {
                state.nmea_gps.set_status(format!(
                    "Detected serial ports: {}. Using {}{}.",
                    serial_ports.join(", "),
                    port_path,
                    if detected_selected {
                        ""
                    } else {
                        " (manual selection)"
                    }
                ));
            }
            persist_config(&state, &store_for_start_nmea);
            match state.nmea_gps.start_bluetooth(&port_path, protocol) {
                Ok(_msg) => {}
                Err(err) => {
                    ui.set_nmea_gps_status(
                        format!("Failed to start GPS on serial port {port_path}: {err:#}").into(),
                    );
                }
            }
            apply_state_to_ui(&ui, &state);
            return;
        }

        // --- TCP Listen mode (mode == 0) ---
        let port = match state.config.parse_nmea_gps_port() {
            Ok(port) => port,
            Err(err) => {
                state.nmea_gps = NmeaGpsState::default();
                apply_state_to_ui(&ui, &state);
                ui.set_nmea_gps_status(format!("Invalid GPS port: {err:#}").into());
                return;
            }
        };
        let host = ui.get_nmea_local_ip().to_string();
        let host = if host.trim().is_empty() {
            detect_local_ip().unwrap_or_default()
        } else {
            host
        };
        match state.nmea_gps.start(&host, port, protocol) {
            Ok(_msg) => {}
            Err(err) => {
                ui.set_nmea_gps_status(format!("Failed to start GPS: {err:#}").into());
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_stop_nmea = Rc::clone(&state);
    ui.on_stop_nmea_gps(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_stop_nmea.try_borrow_mut() else {
            return;
        };
        state.nmea_gps.stop();
        apply_state_to_ui(&ui, &state);
    });

    // --- Media screen callbacks ---

    let ui_weak = ui.as_weak();
    let state_for_nav_media = Rc::clone(&state);
    let store_for_nav_media = Rc::clone(&store);
    ui.on_navigate_media(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_nav_media.try_borrow_mut() else {
            return;
        };
        pull_configuration_from_ui(&ui, &mut state, &store_for_nav_media);
        if state.last_screen == Screen::Stream {
            state.stream_left_at_ms = current_unix_ms();
        }
        refresh_media_rows(&mut state, &store_for_nav_media);
        if state.media.status_text.is_empty() {
            state.media.status_text = if state.media.rows.is_empty() {
                "No media recorded yet. Click \"Refresh from ROV\" to populate.".to_string()
            } else {
                format!(
                    "{} media record(s) in local library.",
                    state.media.rows.len()
                )
            };
        }
        state.active_screen = Screen::Media;
        state.last_screen = Screen::Media;
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_refresh_media = Rc::clone(&state);
    let store_for_refresh_media = Rc::clone(&store);
    ui.on_refresh_media(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_refresh_media.try_borrow_mut() else {
            return;
        };
        if state.media.refresh_in_progress {
            return;
        }
        pull_configuration_from_ui(&ui, &mut state, &store_for_refresh_media);
        let client = state.camera_client();
        let media_store = store_for_refresh_media.media().clone();
        let tx = state.media.event_tx.clone();
        state.media.refresh_in_progress = true;
        state.media.status_text = "Refreshing media from ROV...".to_string();
        thread::spawn(move || {
            let status_text = match client.list_medias(None::<MediaScene>) {
                Ok(items) => match media_store.apply_rov_listing(&items, None) {
                    Ok(report) => format!(
                        "Refreshed. {} on ROV (new {}, updated {}, newly vanished {}).",
                        report.total_on_rov,
                        report.new_media,
                        report.updated_media,
                        report.disappeared_media
                    ),
                    Err(err) => format!("Refresh succeeded but local update failed: {err:#}"),
                },
                Err(err) => format!("Refresh failed: {err:#}"),
            };
            let _ = tx.send(MediaEvent::Refresh { status_text });
        });
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_select_media = Rc::clone(&state);
    let store_for_select_media = Rc::clone(&store);
    ui.on_select_media(move |media_id, name| {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_select_media.try_borrow_mut() else {
            return;
        };
        let media_id_str = media_id.to_string();
        let name_str = name.to_string();
        state.media.stop_media_stream();
        state.media.selected = Some((media_id_str.clone(), name_str.clone()));
        recompute_media_selection_details(&mut state, &store_for_select_media);

        // Auto-download images that don't have a local copy yet and
        // are still present on the ROV.
        if is_image_name(&name_str)
            && state.media.local_path.is_empty()
            && !state.media.download_in_progress
            && !state.media.selected_deleted_on_rov
        {
            start_media_download(
                &mut state,
                &store_for_select_media,
                &media_id_str,
                &name_str,
                format!("Fetching preview for {name_str}..."),
            );
        }

        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_download_media = Rc::clone(&state);
    let store_for_download_media = Rc::clone(&store);
    ui.on_download_selected_media(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_download_media.try_borrow_mut() else {
            return;
        };
        if state.media.download_in_progress {
            return;
        }
        let Some((media_id, name)) = state.media.selected.clone() else {
            state.media.status_text = "Select a media entry first.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        };
        if state.media.selected_deleted_on_rov {
            state.media.status_text =
                "Cannot download: file has been deleted from the ROV.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        }
        start_media_download(
            &mut state,
            &store_for_download_media,
            &media_id,
            &name,
            format!("Downloading {name} from ROV..."),
        );
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_open_media = Rc::clone(&state);
    ui.on_open_selected_local_media(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_open_media.try_borrow_mut() else {
            return;
        };
        if state.media.local_path.is_empty() {
            state.media.status_text = "No local copy for this media yet.".to_string();
        } else {
            match webbrowser::open(&state.media.local_path) {
                Ok(()) => {
                    state.media.status_text = format!("Opened {}", state.media.local_path);
                }
                Err(err) => {
                    state.media.status_text = format!("Failed to open local file: {err:#}");
                }
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_open_with_telemetry = Rc::clone(&state);
    let store_for_open_with_telemetry = Rc::clone(&store);
    ui.on_open_with_telemetry(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_open_with_telemetry.try_borrow_mut() else {
            return;
        };
        if state.media.local_path.is_empty() {
            state.media.status_text = "No local copy for this media yet.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        }
        let Some((media_id, name)) = state.media.selected.clone() else {
            state.media.status_text = "Select a media entry first.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        };
        let meta = match store_for_open_with_telemetry
            .media()
            .get_capture_metadata(&media_id, &name)
        {
            Ok(Some(m)) => m,
            Ok(None) => {
                state.media.status_text =
                    "No capture telemetry available for this media.".to_string();
                apply_state_to_ui(&ui, &state);
                return;
            }
            Err(err) => {
                state.media.status_text = format!("Failed to read capture metadata: {err:#}");
                apply_state_to_ui(&ui, &state);
                return;
            }
        };
        let local_path = state.media.local_path.clone();
        match render_image_with_telemetry(&local_path, &meta) {
            Ok(output_path) => {
                let display = output_path.display().to_string();
                match webbrowser::open(&display) {
                    Ok(()) => {
                        state.media.status_text =
                            format!("Opened {display} with telemetry overlay.");
                    }
                    Err(err) => {
                        state.media.status_text =
                            format!("Saved {display} but failed to open: {err:#}");
                    }
                }
            }
            Err(err) => {
                state.media.status_text = format!("Failed to render telemetry overlay: {err:#}");
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_delete_media = Rc::clone(&state);
    let store_for_delete_media = Rc::clone(&store);
    ui.on_delete_selected_media_from_rov(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_delete_media.try_borrow_mut() else {
            return;
        };
        let Some((_, name)) = state.media.selected.clone() else {
            state.media.status_text = "Select a media entry first.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        };
        // Immediate local cleanup (fast).
        if !state.media.local_path.is_empty() {
            let media_root = local_media_root_dir(&store_for_delete_media);
            remove_local_media_file(&state.media.local_path, &media_root);
        }
        let _ = store_for_delete_media.media().remove_by_name(&name);
        state.media.thumbnail_cache.remove(&name);
        state.media.selected = None;
        state.media.preview_image = None;
        state.media.status_text = format!("Deleting {name} from ROV...");
        refresh_media_rows(&mut state, &store_for_delete_media);
        // ROV HTTP delete in background.
        let client = state.camera_client();
        let tx = state.media.event_tx.clone();
        let name_thread = name.clone();
        thread::spawn(move || {
            let status_text = match client.delete_media(&name_thread) {
                Ok(()) => format!("Deleted {name_thread}."),
                Err(err) => {
                    format!("Deleted {name_thread} locally (ROV delete failed: {err:#}).")
                }
            };
            let _ = tx.send(MediaEvent::Delete { status_text });
        });
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_stream_media = Rc::clone(&state);
    ui.on_stream_selected_media(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_stream_media.try_borrow_mut() else {
            return;
        };
        let Some((_, name)) = state.media.selected.clone() else {
            state.media.status_text = "Select a media entry first.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        };
        if state.media.media_stream_active {
            return;
        }
        let download_url = match build_media_download_url(&state.config.rov_http_base, &name) {
            Ok(url) => url,
            Err(err) => {
                state.media.status_text = format!("Cannot build stream URL: {err:#}");
                apply_state_to_ui(&ui, &state);
                return;
            }
        };
        let Some(ffmpeg_bin) = locate_ffmpeg_binary() else {
            state.media.status_text = "ffmpeg not found. Bundle it as ./bin/ffmpeg.".to_string();
            apply_state_to_ui(&ui, &state);
            return;
        };
        // Recorded-video playback goes through the same interface-bound
        // forwarder as live video.
        let rov_interface = state.config.rov_interface().map(str::to_owned);
        let real_host = http_host_header(&download_url);
        let (download_url, proxy_guard) =
            match start_url_forwarder(&download_url, rov_interface.as_deref(), 80) {
                Ok(Some((local_url, guard))) => (local_url, Some(guard)),
                Ok(None) => (download_url, None),
                Err(err) => {
                    state.media.status_text = format!("Failed to start media stream: {err:#}");
                    apply_state_to_ui(&ui, &state);
                    return;
                }
            };
        // Behind the forwarder ffmpeg would announce the forwarder's address
        // as the host; send the ROV's own.
        let host_header = proxy_guard.as_ref().and(real_host);
        match spawn_media_stream_pipeline(ffmpeg_bin, download_url, host_header, proxy_guard) {
            Ok((controller, rx)) => {
                state.media.media_stream_controller = Some(controller);
                state.media.media_stream_event_rx = Some(rx);
                state.media.media_stream_active = true;
                state.media.media_stream_frames = 0;
                state.media.status_text = format!("Streaming {name} from ROV...");
            }
            Err(err) => {
                state.media.status_text = format!("Failed to start media stream: {err:#}");
            }
        }
        apply_state_to_ui(&ui, &state);
    });

    let ui_weak = ui.as_weak();
    let state_for_stop_media_stream = Rc::clone(&state);
    ui.on_stop_media_stream(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let Ok(mut state) = state_for_stop_media_stream.try_borrow_mut() else {
            return;
        };
        state.media.stop_media_stream();
        state.media.preview_image = None;
        state.media.status_text = "Playback stopped.".to_string();
        apply_state_to_ui(&ui, &state);
    });
}

/// Polls background media events and updates state accordingly.
/// Returns `true` if the UI needs a refresh.
fn poll_media_events(state: &mut ThirdEyeState, store: &AppStore) -> bool {
    let mut changed = false;
    while let Ok(event) = state.media.event_rx.try_recv() {
        changed = true;
        match event {
            MediaEvent::Download { name, result } => {
                state.media.download_in_progress = false;
                match result {
                    Ok(path) => {
                        state.media.status_text =
                            format!("Downloaded {name} to {}.", path.display());
                    }
                    Err(err) => {
                        state.media.status_text = format!("Download of {name} failed: {err}");
                    }
                }
                refresh_media_rows(state, store);
            }
            MediaEvent::Refresh { status_text } => {
                state.media.refresh_in_progress = false;
                state.media.status_text = status_text;
                refresh_media_rows(state, store);
            }
            MediaEvent::Capture {
                capture_msg,
                attached_text,
            } => {
                state.media.capture_in_progress = false;
                state.rov_info = capture_msg.clone();
                if state.active_screen == Screen::Stream {
                    state.stream.status = capture_msg;
                }
                state.attached_metadata_text = attached_text;
                refresh_media_rows(state, store);
            }
            MediaEvent::Delete { status_text } => {
                state.media.status_text = status_text;
            }
            MediaEvent::ListMedias { rov_info } => {
                state.rov_info = rov_info;
                refresh_media_rows(state, store);
            }
        }
    }
    changed
}

/// Polls background update-check events and updates updater UI state.
/// Returns `true` when updater bindings changed.
fn poll_update_events(state: &mut ThirdEyeState) -> bool {
    let mut changed = false;
    while let Ok(event) = state.update.event_rx.try_recv() {
        changed = true;
        match event {
            UpdateEvent::CheckFinished { result } => {
                state.update.check_in_progress = false;
                match result {
                    Ok(update_result) => {
                        state
                            .update
                            .latest_version
                            .clone_from(&update_result.latest_version);
                        state.update.update_available = update_result.update_available;
                        state.update.download_url = update_result.download_url;
                        if update_result.update_available {
                            let text = format!(
                                "Update available: v{} (installed v{}, latest stable).",
                                update_result.latest_version, state.update.current_version
                            );
                            state.update.status_text = text;
                        } else {
                            state.update.status_text = format!(
                                "You're up to date on v{} (latest stable: v{}).",
                                state.update.current_version, update_result.latest_version
                            );
                        }
                    }
                    Err(err) => {
                        state.update.status_text = format!("Update check failed: {err}");
                    }
                }
            }
        }
    }
    changed
}

fn check_for_updates_blocking(current_version: &str) -> Result<UpdateCheckResult> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build HTTP client for update checks")?;
    let releases = client
        .get(GITHUB_RELEASES_API_URL)
        .header(reqwest::header::USER_AGENT, UPDATE_CHECK_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .context("failed to query GitHub releases")?
        .error_for_status()
        .context("GitHub releases API returned an error")?
        .json::<Vec<GithubRelease>>()
        .context("failed to parse GitHub release metadata")?;
    let current = parse_version_triplet(current_version).ok_or_else(|| {
        anyhow::anyhow!("invalid current app version '{current_version}' in Cargo metadata")
    })?;
    let latest_stable = releases
        .iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter_map(|release| {
            let normalized = normalize_release_tag(&release.tag_name)?;
            let version = parse_version_triplet(&normalized)?;
            Some((version, normalized))
        })
        .max_by(|left, right| left.0.cmp(&right.0));
    let Some((latest, latest_version)) = latest_stable else {
        anyhow::bail!("No stable semantic release was found");
    };
    let update_available = latest > current;
    let download_url = if update_available {
        // Prefer installer assets attached directly to the latest stable tag.
        releases
            .iter()
            .filter(|release| !release.draft)
            .find_map(|release| {
                let normalized = normalize_release_tag(&release.tag_name)?;
                let version = parse_version_triplet(&normalized)?;
                if version != latest {
                    return None;
                }
                pick_download_url_for_platform(&release.assets)
            })
            // even when a tagged stable release was accidentally published
            // without assets.
            .or_else(|| {
                releases
                    .iter()
                    .filter(|release| !release.draft)
                    .filter(|release| release.tag_name.trim().eq_ignore_ascii_case("latest"))
                    .find_map(|release| pick_download_url_for_platform(&release.assets))
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Latest stable v{latest_version} was found, but no installer is available for this platform"
                )
            })?
    } else {
        String::new()
    };

    Ok(UpdateCheckResult {
        latest_version,
        update_available,
        download_url,
    })
}

fn stream_stderr_loop(
    mut stderr: ChildStderr,
    stop_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<StreamEvent>,
) {
    let mut read_buffer = [0_u8; 8 * 1024];
    let mut line_buffer = Vec::new();
    while !stop_flag.load(Ordering::Relaxed) {
        match stderr.read(&mut read_buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                line_buffer.extend_from_slice(&read_buffer[..n]);
                while let Some(pos) = line_buffer.iter().position(|&b| b == b'\n') {
                    let line_bytes = line_buffer.drain(..=pos).collect::<Vec<_>>();
                    if let Ok(line) = String::from_utf8(line_bytes) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            let _ = tx.send(StreamEvent::Error(format!("ffmpeg: {trimmed}")));
                        }
                    }
                }
            }
        }
    }
    if !line_buffer.is_empty()
        && let Ok(line) = String::from_utf8(line_buffer)
    {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let _ = tx.send(StreamEvent::Error(format!("ffmpeg: {trimmed}")));
        }
    }
}

/// ffmpeg arguments that make an HTTP request carry `host` as its `Host`
/// header instead of the address ffmpeg connected to. Empty without a host.
fn host_header_args(host: Option<&str>) -> Vec<String> {
    host.map_or_else(Vec::new, |host| {
        vec!["-headers".to_owned(), format!("Host: {host}\r\n")]
    })
}

fn spawn_media_stream_pipeline(
    ffmpeg_bin: PathBuf,
    http_url: String,
    host_header: Option<String>,
    proxy_guard: Option<TcpProxyGuard>,
) -> Result<(StreamController, Receiver<StreamEvent>)> {
    let mut cmd = Command::new(&ffmpeg_bin);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .args(host_header_args(host_header.as_deref()))
        .arg("-i")
        .arg(&http_url)
        .arg("-vf")
        .arg("fps=15,scale=960:-1")
        .arg("-f")
        .arg("mjpeg")
        .arg("-q:v")
        .arg("6")
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut ffmpeg_child = cmd
        .spawn()
        .context("failed to spawn ffmpeg for media streaming")?;

    let stdout = ffmpeg_child
        .stdout
        .take()
        .context("failed to capture ffmpeg stdout")?;
    let stderr = ffmpeg_child
        .stderr
        .take()
        .context("failed to capture ffmpeg stderr")?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stdout_stop_flag = Arc::clone(&stop_flag);
    let stderr_stop_flag = Arc::clone(&stop_flag);
    let (tx, rx) = mpsc::channel();
    let stdout_tx = tx.clone();
    let stdout_worker = thread::spawn(move || {
        let _ = tx.send(StreamEvent::Status(
            "Media stream started. Waiting for frames...".to_string(),
        ));
        stream_worker_loop(stdout, stdout_stop_flag, tx);
    });
    let stderr_worker = thread::spawn(move || {
        stream_stderr_loop(stderr, stderr_stop_flag, stdout_tx);
    });

    Ok((
        StreamController {
            stop_flag,
            ffmpeg_child,
            workers: vec![stdout_worker, stderr_worker],
            proxy_guard,
        },
        rx,
    ))
}

fn spawn_stream_pipeline(
    ffmpeg_bin: PathBuf,
    rtsp_url: String,
    proxy_guard: Option<TcpProxyGuard>,
) -> Result<(StreamController, Receiver<StreamEvent>)> {
    let mut command = Command::new(ffmpeg_bin);
    command
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .args(third_eye_client::rtsp_forwarder::RTSP_INPUT_ARGS);
    // Note: -localaddr is NOT a valid option for the RTSP demuxer (only for
    // SDP/RTP), so interface binding is done by the in-process forwarder that
    // `rtsp_url` points at (see `start_url_forwarder`).
    command
        .arg("-i")
        .arg(&rtsp_url)
        .arg("-vf")
        .arg("fps=15,scale=960:-1")
        .arg("-f")
        .arg("mjpeg")
        .arg("-q:v")
        .arg("6")
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut ffmpeg_child = command
        .spawn()
        .context("failed to spawn ffmpeg for embedded stream")?;

    let stdout = ffmpeg_child
        .stdout
        .take()
        .context("failed to capture ffmpeg stdout")?;
    let stderr = ffmpeg_child
        .stderr
        .take()
        .context("failed to capture ffmpeg stderr")?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stdout_stop_flag = Arc::clone(&stop_flag);
    let stderr_stop_flag = Arc::clone(&stop_flag);
    let (tx, rx) = mpsc::channel();
    let stdout_tx = tx.clone();
    let stdout_worker = thread::spawn(move || {
        let _ = tx.send(StreamEvent::Status(
            "Streaming started. Waiting for frames...".to_string(),
        ));
        stream_worker_loop(stdout, stdout_stop_flag, tx);
    });
    let stderr_worker = thread::spawn(move || {
        stream_stderr_loop(stderr, stderr_stop_flag, stdout_tx);
    });

    Ok((
        StreamController {
            stop_flag,
            ffmpeg_child,
            workers: vec![stdout_worker, stderr_worker],
            proxy_guard,
        },
        rx,
    ))
}

fn stream_worker_loop(
    mut stdout: ChildStdout,
    stop_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<StreamEvent>,
) {
    let mut read_buffer = [0_u8; 16 * 1024];
    let mut packet_buffer = Vec::new();
    while !stop_flag.load(Ordering::Relaxed) {
        match stdout.read(&mut read_buffer) {
            Ok(0) => {
                let _ = tx.send(StreamEvent::Ended);
                break;
            }
            Ok(n) => {
                packet_buffer.extend_from_slice(&read_buffer[..n]);
                while let Some(jpeg) = extract_jpeg_frame(&mut packet_buffer) {
                    // A single malformed/truncated frame must not take down
                    // this whole thread: without `catch_unwind`, a panic deep
                    // in the JPEG decoder here would silently kill the reader
                    // (the rest of the app stays alive and responsive, so
                    // there's nothing to signal the freeze), leaving the
                    // video stuck on its last frame forever with no error.
                    match std::panic::catch_unwind(|| decode_jpeg_to_frame(&jpeg)) {
                        Ok(Ok(frame)) => {
                            if tx.send(StreamEvent::Frame(frame)).is_err() {
                                return;
                            }
                        }
                        Ok(Err(err)) => {
                            let _ =
                                tx.send(StreamEvent::Error(format!("JPEG decode failed: {err:#}")));
                        }
                        Err(_) => {
                            let _ = tx.send(StreamEvent::Error(
                                "JPEG decode panicked on a malformed frame; skipping it."
                                    .to_string(),
                            ));
                        }
                    }
                }
            }
            Err(err) => {
                let _ = tx.send(StreamEvent::Error(format!(
                    "Failed while reading ffmpeg output: {err}"
                )));
                break;
            }
        }
    }
}

fn extract_jpeg_frame(buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
    let start = buffer.windows(2).position(|pair| pair == [0xFF, 0xD8])?;
    if start > 0 {
        buffer.drain(..start);
    }
    let end_rel = buffer[2..]
        .windows(2)
        .position(|pair| pair == [0xFF, 0xD9])?;
    let end = end_rel + 3;
    let frame = buffer[..=end].to_vec();
    buffer.drain(..=end);
    Some(frame)
}

/// Renders a copy of the source image with a semi-transparent telemetry bar
/// burned into the bottom. Returns the path to the saved `_telemetry.jpg` file.
fn render_image_with_telemetry(source_path: &str, meta: &StoredCaptureMetadata) -> Result<PathBuf> {
    use ab_glyph::FontRef;
    use image::{Rgba, RgbaImage};
    use imageproc::drawing::draw_text_mut;

    let mut img: RgbaImage = image::open(source_path)
        .with_context(|| format!("opening {source_path}"))?
        .to_rgba8();
    let (w, h) = img.dimensions();

    // Try to load a system monospace font; if none found, fall back to the
    // first available system font. The font search order covers macOS,
    // Windows, and common Linux distributions.
    let font_candidates: &[&str] = &[
        // macOS
        "/System/Library/Fonts/Menlo.ttc",
        "/System/Library/Fonts/SFMono-Regular.otf",
        "/System/Library/Fonts/Helvetica.ttc",
        // Windows
        "C:\\Windows\\Fonts\\consola.ttf",
        "C:\\Windows\\Fonts\\arial.ttf",
        // Linux
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
    ];
    let font_bytes = font_candidates
        .iter()
        .find_map(|path| std::fs::read(path).ok())
        .context("no suitable system font found for telemetry overlay")?;
    let font = FontRef::try_from_slice(&font_bytes).context("failed to parse system font")?;

    // Build the telemetry text lines.
    let datetime = format_epoch_ms_datetime(meta.captured_at_ms);
    let mut parts: Vec<String> = Vec::new();
    parts.push(datetime);
    if let Some(depth) = meta.depth_m {
        parts.push(format!("Depth: {depth:.1}m"));
    }
    if let Some(temp) = meta.temperature_c {
        parts.push(format!("Temp: {temp:.1}\u{00b0}C"));
    }
    if let Some(yaw) = meta.yaw {
        parts.push(format!(
            "Hdg: {:.0}\u{00b0}",
            yaw.to_degrees().rem_euclid(360.0)
        ));
    }
    if let (Some(lat), Some(lon)) = (meta.lat_e7, meta.lon_e7) {
        let lat_deg = lat as f64 / 1e7;
        let lon_deg = lon as f64 / 1e7;
        parts.push(format!("Pos: {lat_deg:.5},{lon_deg:.5}"));
    }
    let telemetry_line = parts.join("  |  ");

    // Scale font to ~2% of image height, clamped to a readable range.
    let font_height = (h as f32 * 0.02).clamp(16.0, 48.0);
    let bar_height = (font_height * 1.8) as u32;
    let bar_y = h.saturating_sub(bar_height);

    // Draw the semi-transparent dark bar.
    let bar_color = Rgba([13u8, 26, 42, 200]);
    for y in bar_y..h {
        for x in 0..w {
            let pixel = img.get_pixel_mut(x, y);
            // Alpha-blend the bar over the image.
            let alpha = u16::from(bar_color[3]);
            let inv = 255 - alpha;
            for c in 0..3 {
                pixel[c] =
                    ((u16::from(pixel[c]) * inv + u16::from(bar_color[c]) * alpha) / 255) as u8;
            }
        }
    }

    // Draw the text.
    let text_y = bar_y as i32 + ((bar_height as f32 - font_height) / 2.0) as i32;
    let text_x = (w as f32 * 0.02) as i32;
    let text_color = Rgba([255u8, 255, 255, 255]);
    let scale = ab_glyph::PxScale::from(font_height);
    draw_text_mut(
        &mut img,
        text_color,
        text_x,
        text_y,
        scale,
        &font,
        &telemetry_line,
    );

    // Convert RGBA to RGB — JPEG does not support an alpha channel.
    let rgb_img = image::DynamicImage::ImageRgba8(img).to_rgb8();

    // Save next to the original as `<stem>_telemetry.jpg`.
    let source = std::path::Path::new(source_path);
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let output_name = format!("{stem}_telemetry.jpg");
    let output_path = source.with_file_name(&output_name);
    rgb_img
        .save(&output_path)
        .with_context(|| format!("saving {}", output_path.display()))?;
    Ok(output_path)
}

fn decode_jpeg_to_frame(jpeg: &[u8]) -> Result<RgbaFrame> {
    let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .context("invalid jpeg frame")?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(RgbaFrame {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// Keeps the in-process RTSP forwarder alive for as long as its stream runs.
type TcpProxyGuard = RtspForwarder;

fn locate_ffmpeg_binary() -> Option<PathBuf> {
    let exe_name = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    // The macOS release build ships a self-contained ffmpeg (binary + its
    // dylibs) per architecture under bin/<arch>/, since arm64 and x86_64
    // builds pull in different Homebrew shared libraries; each universal
    // binary slice compiles this constant separately, so it matches the
    // arch actually running (never Rosetta-translated).
    let arch_dir = if cfg!(target_arch = "aarch64") {
        Some("arm64")
    } else if cfg!(target_arch = "x86_64") {
        Some("x86_64")
    } else {
        None
    };
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        if let Some(arch_dir) = arch_dir {
            candidates.push(dir.join("bin").join(arch_dir).join(exe_name));
        }
        candidates.push(dir.join("bin").join(exe_name));
        candidates.push(dir.join(exe_name));
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(arch_dir) = arch_dir {
            candidates.push(cwd.join("bin").join(arch_dir).join(exe_name));
        }
        candidates.push(cwd.join("bin").join(exe_name));
        candidates.push(cwd.join(exe_name));
    }

    candidates
        .into_iter()
        .find(|path| path.exists())
        .or_else(|| Some(PathBuf::from(exe_name)))
}

fn main() -> Result<()> {
    // The macOS Bluetooth link runs in a child process of this executable;
    // handle that before any UI setup.
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(third_eye_client::iobt::HELPER_FLAG) {
            let code = third_eye_client::iobt::run_helper(&args.next().unwrap_or_default());
            std::process::exit(code);
        }
    }

    let ui = AppWindow::new().context("failed to initialize Slint window")?;
    // Linux taskbars take the icon from the .desktop file matching the app
    // id, not from the window, so set the id and install a matching entry.
    // The window is only shown by `ui.run()`, so this is early enough.
    #[cfg(target_os = "linux")]
    {
        if let Err(err) = slint::set_xdg_app_id(third_eye_client::desktop_entry::APP_ID) {
            eprintln!("third-eye-client: failed to set app id ({err})");
        }
        if let Err(err) = third_eye_client::desktop_entry::install() {
            eprintln!("third-eye-client: failed to install desktop entry ({err})");
        }
    }
    ui.window().set_maximized(true);
    let store = Rc::new(match AppStore::open() {
        Ok(store) => store,
        Err(err) => {
            eprintln!(
                "third-eye-client: failed to open persistent storage ({err:#}); falling back to in-memory store"
            );
            AppStore::open_in_memory().context("opening in-memory fallback AppStore")?
        }
    });
    let state = Rc::new(RefCell::new(ThirdEyeState::new(&store)));
    start_nearby_cache_load(&state.borrow(), &store);
    // Warm up location services in the background so the map can auto-centre
    // without blocking the UI or requiring an explicit user action.
    //
    // macOS  – CoreLocation must be initialised on the main thread (framework
    //           requirement). Permission is requested here (non-blocking native
    //           dialog); the fix is delivered via the run loop and picked up by
    //           the 16 ms poll timer once ui.run() starts.
    //
    // Windows – the blocking GPS call runs in a background thread; the result
    //            is forwarded to the UI timer via an mpsc channel.
    //
    // Linux / others – no native location service; fall back to approximate
    //            IP-based geolocation in a background thread.
    #[cfg(target_os = "macos")]
    {
        let mut s = state.borrow_mut();
        prime_corelocation_at_startup(&mut s.map);
    }
    #[cfg(target_os = "windows")]
    {
        let (loc_tx, loc_rx) = mpsc::channel::<Result<(f64, f64), String>>();
        thread::spawn(move || {
            // Two-thread wrapper so we can cap the total wait and avoid an
            // ever-running thread if the GPS hardware never delivers a fix.
            let (inner_tx, inner_rx) = mpsc::channel();
            thread::spawn(move || {
                let r = map::detect_location_from_windows_location_blocking()
                    .map_err(|e| format!("{e:#}"));
                let _ = inner_tx.send(r);
            });
            let result = inner_rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| Err("GPS warmup timed out after 30 s".to_string()));
            let _ = loc_tx.send(result);
        });
        state.borrow_mut().startup_location_rx = Some(loc_rx);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        state.borrow_mut().startup_location_rx = Some(spawn_ip_location_lookup());
    }
    // Auto-detect ROV network interface at startup (passive ifconfig scan).
    {
        let mut s = state.borrow_mut();
        refresh_rov_network(&mut s);
        persist_config(&s, &store);
        s.start_update_check(false);
    }
    // If a session was restored from a previous launch, proactively sync
    // the device list from the server now (rather than only from the local
    // cache) - this both keeps Profile > Devices current without the user
    // having to click "Refresh" and, since `devices_access_token` refreshes
    // an expired token first, confirms the restored session is actually
    // still valid (surfacing an error via `devices.status_text` if not).
    {
        let mut s = state.borrow_mut();
        if s.auth.is_signed_in {
            refresh_devices_blocking(&mut s, &store);
        }
    }

    {
        let state = state.borrow();
        apply_state_to_ui(&ui, &state);
    }

    register_callbacks(&ui, Rc::clone(&state), Rc::clone(&store));

    // Watch for the ROV link changing (cable plugged or pulled, Wi-Fi joined
    // or lost) and move video and telemetry onto the new link by themselves.
    let link_ui_weak = ui.as_weak();
    let link_state = Rc::clone(&state);
    let link_store = Rc::clone(&store);
    let link_timer = slint::Timer::default();
    link_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(2),
        move || {
            let Some(ui) = link_ui_weak.upgrade() else {
                return;
            };
            let Ok(mut state) = link_state.try_borrow_mut() else {
                return;
            };
            let ready = state
                .rov_link
                .as_ref()
                .is_some_and(|l| l.local_ip.is_some());
            let network_changed = state.link_watcher.tick(network_signature(), ready);
            // Switching the active device changes the ROV address.
            let device_changed = parse_host_from_http_base(&state.config.rov_http_base)
                .is_some_and(|host| host != state.rov_link_host);
            if network_changed || device_changed {
                handle_network_change(&mut state, &ui, &link_store);
            }
        },
    );

    let ui_weak = ui.as_weak();
    let poll_state = Rc::clone(&state);
    let poll_store = Rc::clone(&store);
    let stream_poll_timer = slint::Timer::default();
    stream_poll_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(16),
        move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            // Keep the map's tile-loading viewport size in sync with
            // content_panel's actual, live-laid-out size whenever Device
            // Map is showing. This runs on *every* tick rather than as a
            // one-time kickoff: after `ui.window().set_maximized(true)`,
            // the window's real size can settle asynchronously (e.g. a
            // transient pre-maximize frame), so a one-shot snapshot can
            // catch the wrong size and then never self-correct once the
            // window reaches its final size (until the user manually
            // resizes/flicks). `set_map_visible_size` is a cheap no-op
            // once the size stabilizes (only re-centers/re-fetches tiles
            // when the size actually changed), so polling it every 16 ms
            // is safe. The very first time it runs, it also does the same
            // "center on tab enter" work `on_navigate_map` normally does
            // from an explicit sidebar/menu click.
            if let Ok(mut state) = poll_state.try_borrow_mut()
                && state.active_screen == Screen::Map
            {
                let width = f64::from(ui.get_content_panel_width());
                let height = f64::from(ui.get_content_panel_height());
                if width > 0.0 && height > 0.0 {
                    let is_first_load = !state.map_initial_load_done;
                    let size_changed = state.set_map_visible_size(width, height);
                    if is_first_load {
                        state.map_initial_load_done = true;
                        state.map_tiles.fallback_zoom = None;
                        state.auto_refresh_map_on_tab_enter();
                    }
                    if is_first_load || size_changed {
                        apply_map_runtime_to_ui(&ui, &state);
                    }
                }
                // Periodically re-fetch nearby AOI/POI/Intermagnet resources
                // while Map stays open (no-op if signed out or a fetch is
                // already in flight - see the doc comment
                // on `maybe_start_nearby_fetch`).
                maybe_start_home_view(&mut state, &poll_store);
                maybe_start_nearby_fetch(&mut state, &poll_store);
                // Its status ("searching...", "sign in ...") changes without a
                // full map refresh; push it only when it differs (cheap per tick).
                if ui.get_nearby_status().as_str() != state.nearby.status_text {
                    ui.set_nearby_status(state.nearby.status_text.clone().into());
                }
            }
            let Ok(mut state) = poll_state.try_borrow_mut() else {
                return;
            };
            // Tear down stream + telemetry after 10 min away from the stream screen.
            if state.stream_left_at_ms > 0 && current_unix_ms() - state.stream_left_at_ms > 600_000
            {
                state.stream.stop();
                state.rov_status.stop();
                state.stream_left_at_ms = 0;
                state.video_restart_pending = false;
            }
            if let Some(frame) = state.stream.poll_events() {
                ui.set_stream_image(rgba_frame_to_slint_image(&frame));
                ui.set_has_stream_image(true);
            }
            // Poll media playback stream (MP4 streaming from ROV).
            if let Some(frame) = state.media.poll_media_stream() {
                let img = rgba_frame_to_slint_image(&frame);
                state.media.preview_image = Some(img.clone());
                ui.set_media_preview_image(img);
                ui.set_has_media_preview(true);
            }
            ui.set_media_stream_active(state.media.media_stream_active);
            let current_zoom = state.map.zoom;
            if state.zoom_anim.is_some() {
                apply_zoom_glide_to_ui(&ui, &state);
                if state.map_zoom_scale(Instant::now()).is_none() {
                    ui.set_map_zoom_scale(1.0);
                    state.zoom_anim = None;
                }
            }
            let gliding = state.zoom_anim.is_some();
            let (map_changed, map_error) = state.map_tiles.poll_loaded_tiles(current_zoom, gliding);
            let has_map_error = map_error.is_some();
            if let Some(error) = map_error {
                state.map.status = error;
                state.request_visible_map_tiles();
            }
            let anim_active = state.viewport_anim.is_some();
            if let Some(anim) = &mut state.viewport_anim {
                anim.elapsed_ms += 16.0;
                if anim.elapsed_ms >= anim.duration_ms {
                    state.viewport_anim = None;
                }
            }
            if map_changed || has_map_error || anim_active {
                apply_map_runtime_to_ui(&ui, &state);
            }
            // New tiles may have been written to the disk cache; keep the
            // map's "offline tiles" size in step (throttled, it's a SUM query).
            if map_changed {
                state.tile_cache_size_dirty = true;
            }
            if state.tile_cache_size_dirty
                && state.config.use_saved_map_tiles()
                && state
                    .tile_cache_size_refreshed
                    .is_none_or(|t| t.elapsed() >= TILE_CACHE_SIZE_REFRESH_INTERVAL)
            {
                state.tile_cache_size_refreshed = Some(Instant::now());
                state.tile_cache_size_dirty = false;
                let text = tile_cache_size_text(&poll_store);
                if text != state.tile_cache_size_text {
                    ui.set_tile_cache_size_text(text.clone().into());
                    state.tile_cache_size_text = text;
                }
            }
            state.rov_status.poll_events();
            // While the Bluetooth GPS mode is open, notice devices that get
            // paired or plugged in and select the new one, so the user never
            // has to hunt for the port.
            if state.active_screen == Screen::Nmea
                && state.config.nmea_gps_mode.trim() == "2"
                && !state.nmea_gps.is_running()
                && state
                    .nmea_serial_last_poll
                    .is_none_or(|t| t.elapsed() >= NMEA_PORT_RESCAN_INTERVAL)
            {
                state.nmea_serial_last_poll = Some(Instant::now());
                let current = collect_nmea_serial_candidates();
                let descriptions = third_eye_client::nmea::serial_port_descriptions();
                // A device name can turn up after its port did. The dropdown
                // labels and the map that resolves them back to a port name
                // must change together, so a new description refreshes the
                // dropdown too.
                let descriptions_changed = descriptions != state.nmea_serial_descriptions;
                state.nmea_serial_descriptions = descriptions;
                if current != state.nmea_serial_port_options || descriptions_changed {
                    let added = new_serial_ports(&state.nmea_serial_port_options, &current);
                    let selectable = third_eye_client::nmea::auto_selectable_ports(
                        &added,
                        &state.nmea_serial_descriptions,
                    );
                    if let Some(port) = pick_default_nmea_serial_port(&selectable) {
                        state.config.nmea_serial_port.clone_from(&port);
                        ui.set_nmea_gps_status(format!("Detected {port}. Click Start GPS.").into());
                    }
                    state.nmea_serial_port_index =
                        find_nmea_serial_port_index(&current, &state.config.nmea_serial_port)
                            .map_or(-1, |i| i as i32);
                    state.nmea_serial_port_options = current;
                    if !selectable.is_empty() {
                        persist_config(&state, &poll_store);
                    }
                    apply_state_to_ui(&ui, &state);
                }
            }
            // Poll NMEA GPS: update map location when a fix arrives.
            if state.nmea_gps.poll_events()
                && let Some((lat, lon)) = state.nmea_gps.latest_location()
            {
                state.map.lat = Some(lat);
                state.map.lon = Some(lon);
                state.location_detected_at_ms = current_unix_ms();
                // Update pin position without re-centering the viewport;
                // the user can press the center-on-pin button manually.
                if state.active_screen == Screen::Map {
                    state.map.status = format!("GPS fix: {lat:.6}, {lon:.6}");
                    apply_map_runtime_to_ui(&ui, &state);
                }
            }
            // Apply background location warmup result.
            // Only applied if no location has been set yet (user may have
            // already detected one manually or via NMEA GPS).
            //
            // macOS: poll CoreLocation's cached property which is updated by
            //        the run loop after startUpdatingLocation() was called at
            //        startup.
            // Windows: drain the background-thread channel.
            #[cfg(target_os = "macos")]
            if state.location_detected_at_ms == 0 {
                let fix = check_corelocation_warmup_fix(&state.map);
                if let Some((lat, lon)) = fix {
                    state.map.lat = Some(lat);
                    state.map.lon = Some(lon);
                    state.location_detected_at_ms = current_unix_ms();
                    if state.active_screen == Screen::Map {
                        state.load_map_tile_for_current_location(
                            "Location detected (CoreLocation).".to_string(),
                        );
                        apply_map_runtime_to_ui(&ui, &state);
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let warmup_fix = if let Some(rx) = &state.startup_location_rx {
                    rx.try_recv().ok()
                } else {
                    None
                };
                if let Some(result) = warmup_fix {
                    state.startup_location_rx = None;
                    if let Ok((lat, lon)) = result {
                        // Windows reports a real device position. The Linux IP
                        // lookup is only an approximate centering hint: it never
                        // overrides an NMEA fix, and it leaves
                        // `location_detected_at_ms` unset so the guess is not
                        // attached to captured photos / ROV telemetry.
                        let is_ip_hint = cfg!(not(target_os = "windows"));
                        let allowed = if is_ip_hint {
                            state.nmea_gps.latest_location().is_none()
                                && state.location_detected_at_ms == 0
                        } else {
                            state.location_detected_at_ms == 0
                        };
                        if allowed {
                            state.map.lat = Some(lat);
                            state.map.lon = Some(lon);
                            if !is_ip_hint {
                                state.location_detected_at_ms = current_unix_ms();
                            }
                            if state.active_screen == Screen::Map {
                                state.load_map_tile_for_current_location(
                                    LOCATION_WARMUP_STATUS.to_string(),
                                );
                                apply_map_runtime_to_ui(&ui, &state);
                            }
                        }
                    }
                }
            }
            apply_nmea_status_to_ui(&ui, &state);
            apply_stream_and_rov_runtime_to_ui(&ui, &state);
            let auto_update_started = state.poll_auto_update_check();
            let media_changed = poll_media_events(&mut state, &poll_store);
            let update_changed = poll_update_events(&mut state);
            let nearby_changed = poll_nearby_events(&mut state) | expire_old_fires(&mut state);
            let aoi_changed = poll_aoi_events(&mut state);
            if aoi_changed {
                apply_aoi_panel_to_ui(&ui, &state);
            }
            let draw_changed = poll_aoi_draw_events(&mut state, &poll_store);
            if draw_changed {
                apply_aoi_form_to_ui(&ui, &state);
                apply_aoi_panel_to_ui(&ui, &state);
                apply_map_runtime_to_ui(&ui, &state);
            }
            let aoi_list_changed = poll_aoi_list_events(&mut state, &poll_store);
            if aoi_list_changed || (nearby_changed && state.aoi_list.is_open()) {
                apply_aoi_list_to_ui(&ui, &state);
            }
            // Keeps a signed-in session usable indefinitely even when the app
            // sits idle; `session_changed` only flips when the session actually
            // ended and the UI has to fall back to the sign-in form.
            maybe_keep_session_alive(&mut state, &poll_store);
            let session_changed = poll_session_events(&mut state);
            if (nearby_changed || aoi_changed) && state.active_screen == Screen::Map {
                apply_map_runtime_to_ui(&ui, &state);
            }
            if media_changed || update_changed || auto_update_started || session_changed {
                apply_state_to_ui(&ui, &state);
            }
        },
    );

    ui.run()
        .map_err(|err| anyhow::anyhow!("failed to run GUI app: {err}"))?;

    if let Ok(mut state) = state.try_borrow_mut() {
        state.stream.stop();
        state.media.stop_media_stream();
        state.rov_status.stop();
        state.nmea_gps.stop();
    }
    store.shutdown();

    Ok(())
}

#[cfg(target_os = "windows")]
const LOCATION_WARMUP_STATUS: &str = "Location detected (Windows GPS).";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const LOCATION_WARMUP_STATUS: &str = "Approximate location detected from IP address.";

/// Starts a background IP-geolocation lookup and returns the result channel.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn spawn_ip_location_lookup() -> mpsc::Receiver<Result<(f64, f64), String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let url = third_eye_client::ip_location::ip_geolocation_url();
        let result = third_eye_client::ip_location::detect_location_from_ip_blocking(&url)
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(result);
    });
    rx
}

#[cfg(test)]
mod tests {
    #[test]
    fn nearby_merge_replaces_inside_area_and_keeps_outside() {
        let item = |id: &str, lat: f64| NearbyResource {
            id: id.to_owned(),
            kind: NearbyKind::Poi,
            name: id.to_owned(),
            lat,
            lon: 0.0,
            outline: Vec::new(),
            rgb_image: None,
            observed_at_ms: None,
        };
        // ~111 km per degree: area covers lat in [-0.5, 0.5].
        let area = (0.0, 0.0, 55_000.0);
        let mut items = vec![item("gone", 0.1), item("far", 3.0), item("kept", 0.2)];
        merge_nearby(
            &mut items,
            area,
            vec![item("kept", 0.2), item("new", 0.3)],
            true,
        );
        let mut ids: Vec<_> = items.iter().map(|i| i.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["far", "kept", "new"]);
    }

    #[test]
    fn failed_fire_lookup_keeps_fires_but_still_drops_gone_pois() {
        let item = |id: &str, kind: NearbyKind| NearbyResource {
            id: id.to_owned(),
            kind,
            name: id.to_owned(),
            lat: 0.1,
            lon: 0.0,
            outline: Vec::new(),
            rgb_image: None,
            observed_at_ms: None,
        };
        let area = (0.0, 0.0, 55_000.0);
        let start = || vec![item("fire", NearbyKind::Fire), item("poi", NearbyKind::Poi)];
        let mut items = start();
        merge_nearby(&mut items, area, Vec::new(), false);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, NearbyKind::Fire);
        // With a successful fire lookup, a fire no longer reported is gone.
        let mut items = start();
        merge_nearby(&mut items, area, Vec::new(), true);
        assert!(items.is_empty());
    }

    #[test]
    fn aoi_reaching_into_area_is_dropped_when_not_returned() {
        let aoi = NearbyResource {
            id: "aoi".to_owned(),
            kind: NearbyKind::Aoi,
            name: "aoi".to_owned(),
            lat: 2.0,
            lon: 0.0,
            // Centre is ~222 km away, but one vertex reaches into the area.
            outline: vec![(0.2, 0.0), (3.0, 0.0), (3.0, 1.0)],
            rgb_image: None,
            observed_at_ms: None,
        };
        let mut items = vec![aoi];
        merge_nearby(&mut items, (0.0, 0.0, 55_000.0), Vec::new(), true);
        assert!(items.is_empty());
    }

    #[test]
    fn circle_containment() {
        let outer = (0.0, 0.0, 10_000.0);
        assert!(circle_contains(outer, (0.0, 0.0, 10_000.0)));
        assert!(circle_contains(outer, (0.0, 0.05, 4_000.0)));
        assert!(!circle_contains(outer, (0.0, 0.05, 6_000.0)));
        assert!(!circle_contains(outer, (1.0, 0.0, 100.0)));
    }

    use super::{
        HOME_VIEW_MAX_ZOOM, HomeView, NearbyEvent, NearbyKind, NearbyResource, RovLink,
        ThirdEyeState, ZOOM_SETTLE_TIMEOUT_MS, apply_home_view, awaiting_address_hint,
        awaiting_address_setup, circle_contains, expire_old_fires, host_header_args, merge_nearby,
        pinch_zoom_step_from_scale, poll_nearby_events, scroll_zoom_allowed,
        stream_status_for_display, suggested_client_address,
    };
    use third_eye_client::network::LinkKind;

    fn poi(lat: f64, lon: f64) -> NearbyResource {
        NearbyResource {
            id: format!("{lat},{lon}"),
            kind: NearbyKind::Poi,
            name: "POI".to_owned(),
            lat,
            lon,
            outline: Vec::new(),
            rgb_image: None,
            observed_at_ms: None,
        }
    }

    fn home_state() -> ThirdEyeState {
        let store = third_eye_client::storage::AppStore::open_in_memory().unwrap();
        let mut state = ThirdEyeState::new(&store);
        state.map.lat = None;
        state.map.lon = None;
        state
            .map_tiles
            .update_visible_size(800.0, 600.0, state.map.zoom);
        state
    }

    #[test]
    fn home_view_fits_the_users_resources_without_a_fix() {
        let mut state = home_state();
        let start = (state.map_tiles.offset(), state.map.zoom);
        let moved = apply_home_view(&mut state, Ok(vec![poi(42.93, 17.17)]), start);
        assert!(moved);
        assert_eq!(state.nearby.home_view, HomeView::Done);
        assert_eq!(state.map.zoom, HOME_VIEW_MAX_ZOOM);
        let (lat, lon) = state.map_tiles.center_lat_lon(state.map.zoom).unwrap();
        assert!((lat - 42.93).abs() < 0.01 && (lon - 17.17).abs() < 0.01);
    }

    #[test]
    fn home_view_leaves_a_moved_map_or_a_gps_fix_alone() {
        let mut state = home_state();
        let start = (state.map_tiles.offset(), state.map.zoom);
        let moved_by_user = ((start.0.0 + 10.0, start.0.1), start.1);
        assert!(!apply_home_view(
            &mut state,
            Ok(vec![poi(42.93, 17.17)]),
            moved_by_user
        ));
        assert_eq!(state.nearby.home_view, HomeView::Done);

        let mut state = home_state();
        state.map.lat = Some(45.8);
        state.map.lon = Some(15.98);
        let start = (state.map_tiles.offset(), state.map.zoom);
        assert!(!apply_home_view(
            &mut state,
            Ok(vec![poi(42.93, 17.17)]),
            start
        ));
    }

    #[test]
    fn cached_resources_show_until_the_server_answers() {
        let mut state = home_state();
        state.auth.is_signed_in = true;
        let tx = state.nearby.event_tx.clone();
        let cached = third_eye_client::storage::nearby_cache::CachedNearby {
            items: vec![poi(42.93, 17.17)],
            saved_at_ms: Some(super::current_unix_ms() - 3 * 3600 * 1000),
        };
        tx.send(NearbyEvent::Cached {
            cached,
            aoi_frames: std::collections::HashMap::new(),
        })
        .unwrap();
        assert!(poll_nearby_events(&mut state));
        assert_eq!(state.nearby.items.len(), 1);
        assert!(
            state
                .nearby
                .status_text
                .contains("1 saved resource(s) from 3h ago")
        );

        // Offline: the cached items stay and the status says so.
        state.nearby.fetch_in_progress = true;
        tx.send(NearbyEvent::Fetched {
            area: (42.93, 17.17, 10_000.0),
            result: Err(third_eye_client::storage::api::ApiError::Transport(
                anyhow::anyhow!("connection refused"),
            )),
            aoi_frames: std::collections::HashMap::new(),
            fire_error: None,
            fires_total: 0,
            wide: false,
            world_fires: None,
        })
        .unwrap();
        poll_nearby_events(&mut state);
        assert_eq!(state.nearby.items.len(), 1);
        assert!(
            state
                .nearby
                .status_text
                .starts_with("Nearby: server unreachable, showing 1 saved")
        );

        // The server answered with an error: don't call that unreachable.
        state.nearby.fetch_in_progress = true;
        tx.send(NearbyEvent::Fetched {
            area: (42.93, 17.17, 10_000.0),
            result: Err(third_eye_client::storage::api::ApiError::Server {
                status: reqwest::StatusCode::FORBIDDEN,
                message: String::new(),
            }),
            aoi_frames: std::collections::HashMap::new(),
            fire_error: None,
            fires_total: 0,
            wide: false,
            world_fires: None,
        })
        .unwrap();
        poll_nearby_events(&mut state);
        assert!(state.auth.is_signed_in);
        assert!(state.nearby.status_text.starts_with(
            "Nearby: search failed (you are signed in, but the server refused this request"
        ));
    }

    #[test]
    fn an_aoi_picked_from_the_list_is_put_on_the_map_once() {
        let mut state = home_state();
        let aoi = third_eye_client::storage::aoi_list::AoiListItem {
            id: "a".into(),
            name: "Bay".into(),
            collection: String::new(),
            outline: vec![(42.0, 18.0), (42.0, 18.4), (42.2, 18.4), (42.2, 18.0)],
        };
        let before = state.nearby.items.len();
        super::ensure_aoi_on_map(&mut state.nearby, &aoi);
        super::ensure_aoi_on_map(&mut state.nearby, &aoi);
        assert_eq!(state.nearby.items.len(), before + 1);
        let added = state.nearby.items.last().unwrap();
        assert!((added.lat - 42.1).abs() < 1e-9 && (added.lon - 18.2).abs() < 1e-9);
        assert_eq!(added.outline, aoi.outline);
    }

    #[test]
    fn clicking_an_aoi_fits_it_beside_the_panel() {
        let mut state = home_state();
        state
            .map_tiles
            .update_visible_size(1200.0, 800.0, state.map.zoom);
        state.map.zoom = 8;
        let outline = [
            (42.93, 17.16),
            (42.93, 17.18),
            (42.92, 17.18),
            (42.92, 17.16),
        ];
        super::focus_map_beside_panel(&mut state, &outline);
        // Zoomed in to the ~1.5 km bay, and centred left of the panel.
        assert!(state.map.zoom > 12, "zoom {}", state.map.zoom);
        let (lat, lon) = state.map_tiles.center_lat_lon(state.map.zoom).unwrap();
        assert!((lat - 42.925).abs() < 0.01);
        assert!(
            lon > 17.17,
            "centre shifted east of the AOI, under the panel: {lon}"
        );
        assert!(state.suppress_next_map_flick);
        // Clicking again at the same zoom glides rather than jumps.
        state
            .map_tiles
            .center_on_location(42.0, 16.0, state.map.zoom);
        super::focus_map_beside_panel(&mut state, &outline);
        assert!(state.viewport_anim.is_some());
    }

    #[test]
    fn aoi_badge_shows_only_while_the_area_is_small_on_screen() {
        let state = home_state();
        // Lumbarda's bay is ~1.5 km across.
        let outline = [
            (42.93, 17.16),
            (42.93, 17.18),
            (42.92, 17.18),
            (42.92, 17.16),
        ];
        assert!(super::aoi_badge_needed(&outline, &state.map_tiles, 10));
        assert!(!super::aoi_badge_needed(&outline, &state.map_tiles, 16));
        assert!(super::aoi_badge_needed(&[], &state.map_tiles, 16));
    }

    #[test]
    fn fires_share_a_pin_until_zoomed_in_and_other_pins_keep_their_item() {
        let mut state = home_state();
        let fire = |id: &str, lon: f64| NearbyResource {
            kind: NearbyKind::Fire,
            observed_at_ms: Some(0),
            id: id.to_owned(),
            ..poi(42.9, lon)
        };
        state.nearby.items = vec![fire("a", 17.1), poi(42.9, 17.1), fire("b", 17.101)];
        let utc = jiff::tz::TimeZone::UTC;
        state.map.zoom = 3;
        let pins = super::nearby_pins(&state, &utc);
        assert_eq!(pins.len(), 2);
        assert_eq!((pins[0].kind, pins[0].count.as_str()), (3, "2"));
        assert_eq!(pins[0].label, "2 fires, newest 1970-01-01 00:00 UTC");
        // Tapping a pin uses its item, not its place among the pins.
        assert_eq!((pins[1].kind, pins[1].index), (0, 1));
        state.map.zoom = 19;
        let pins = super::nearby_pins(&state, &utc);
        assert_eq!(pins.len(), 3);
        assert!(pins.iter().all(|pin| pin.count.is_empty()));
    }

    #[test]
    fn a_world_wide_view_shows_the_fires_of_the_world() {
        let mut state = home_state();
        state.nearby.items = vec![
            NearbyResource {
                kind: NearbyKind::Fire,
                ..poi(42.9, 17.1)
            },
            poi(42.9, 17.1),
        ];
        let tx = state.nearby.event_tx.clone();
        let world = |lat: f64, lon: f64| super::FireCount {
            lat,
            lon,
            count: 1_250,
            newest_ms: Some(super::current_unix_ms()),
        };
        state.auth.is_signed_in = true;
        tx.send(NearbyEvent::Fetched {
            area: (0.0, 0.0, super::MAX_SEARCH_RADIUS_M),
            result: Ok(Vec::new()),
            aoi_frames: std::collections::HashMap::new(),
            fire_error: None,
            fires_total: 0,
            wide: true,
            world_fires: Some(vec![world(-8.5, 20.0), world(-15.0, -55.0)]),
        })
        .unwrap();
        assert!(poll_nearby_events(&mut state));
        assert!(state.nearby.status_text.contains("2500 fire(s) worldwide"));
        // Fires fetched one by one stay for when the map is zoomed in.
        assert_eq!(state.nearby.items.len(), 2);

        let utc = jiff::tz::TimeZone::UTC;
        let counts = |state: &ThirdEyeState| -> Vec<String> {
            super::nearby_pins(state, &utc)
                .iter()
                .filter(|pin| pin.kind == 3)
                .map(|pin| pin.count.to_string())
                .collect()
        };
        state.map.zoom = 2;
        assert_eq!(counts(&state), ["1.2k", "1.2k"]);
        state.map.zoom = 12;
        assert_eq!(counts(&state), [""]);
    }

    #[test]
    fn map_drops_fires_no_longer_reported_once_a_minute() {
        let mut state = home_state();
        let now = super::current_unix_ms();
        let fire = |id: &str, hours_ago: i64| NearbyResource {
            kind: NearbyKind::Fire,
            observed_at_ms: Some(now - hours_ago * 3_600_000),
            id: id.to_owned(),
            ..poi(42.9, 17.1)
        };
        state.nearby.items = vec![fire("old", 25), fire("recent", 1), poi(42.9, 17.1)];
        assert!(expire_old_fires(&mut state));
        assert_eq!(state.nearby.items.len(), 2);
        assert!(state.nearby.items.iter().all(|i| i.id != "old"));
        // Not again before the next minute.
        state.nearby.items.push(fire("older", 30));
        assert!(!expire_old_fires(&mut state));
    }

    #[test]
    fn home_view_without_resources_keeps_the_map() {
        let mut state = home_state();
        let start = (state.map_tiles.offset(), state.map.zoom);
        assert!(!apply_home_view(&mut state, Ok(Vec::new()), start));
        assert_eq!((state.map_tiles.offset(), state.map.zoom), start);
    }

    #[test]
    fn forwarder_errors_replace_the_status_only_until_video_arrives() {
        let error = Some("failed to connect to ROV at 192.168.1.88:8554");
        assert_eq!(
            stream_status_for_display("Stream ended.", 0, error),
            "Could not reach the ROV: failed to connect to ROV at 192.168.1.88:8554"
        );
        // Once frames arrived, or with no error, the normal status stands.
        assert_eq!(
            stream_status_for_display("Stream ended.", 5, error),
            "Stream ended."
        );
        assert_eq!(
            stream_status_for_display("Stream ended.", 0, None),
            "Stream ended."
        );
    }

    #[test]
    fn ffmpeg_details_are_hidden_behind_a_waiting_message() {
        for status in [
            "Embedded stream started via ffmpeg at /usr/bin/ffmpeg.",
            "Streaming started. Waiting for frames...",
            "ffmpeg: [rtsp @ 0x55] method DESCRIBE failed: 404 Not Found",
            "JPEG decode failed: bad marker",
        ] {
            assert_eq!(
                stream_status_for_display(status, 0, None),
                super::STREAM_WAITING_TEXT
            );
        }
        assert_eq!(
            stream_status_for_display("Failed to start stream: ffmpeg not found", 0, None),
            "Could not start the video. Press Recalibrate ROV Network to try again."
        );
    }

    #[test]
    fn host_header_args_pass_the_real_host_to_ffmpeg() {
        assert_eq!(
            host_header_args(Some("192.168.1.88:8080")),
            ["-headers", "Host: 192.168.1.88:8080\r\n"]
        );
        assert_eq!(host_header_args(None), [] as [std::string::String; 0]);
    }

    fn waiting_link() -> RovLink {
        RovLink {
            interface: "if0".to_owned(),
            kind: LinkKind::Wired,
            local_ip: None,
        }
    }

    #[test]
    fn awaiting_address_hint_gives_steps_for_the_suggested_address() {
        let link = waiting_link();
        let hint = awaiting_address_hint(&link, "192.168.1.88");
        assert!(hint.contains("192.168.1.103") && hint.contains("if0"));
        // A ROV on another subnet gets a matching suggestion.
        assert!(awaiting_address_hint(&link, "10.4.5.88").contains("10.4.5.103"));
        // Without an IP address for the ROV there is nothing to suggest.
        assert_eq!(awaiting_address_hint(&link, "rov.local"), "");
    }

    #[test]
    fn suggested_client_address_needs_an_ipv4_rov_and_follows_its_subnet() {
        let (ip, mask) = suggested_client_address("192.168.1.88").unwrap();
        assert_eq!(
            (ip.to_string(), mask.to_string()),
            ("192.168.1.103".into(), "255.255.255.0".into())
        );
        assert_eq!(
            suggested_client_address("10.4.5.88").unwrap().0.to_string(),
            "10.4.5.103"
        );
        assert!(suggested_client_address("rov.local").is_none());
    }

    #[test]
    fn setup_help_is_offered_only_for_a_cable_without_an_address() {
        let waiting = waiting_link();
        let ready = RovLink {
            local_ip: Some(std::net::Ipv4Addr::new(192, 168, 1, 103)),
            ..waiting.clone()
        };
        let (interface, setup) = awaiting_address_setup(&waiting, "192.168.1.88").unwrap();
        assert_eq!(interface, "if0");
        assert!(setup.command.contains("192.168.1.103"));
        assert!(awaiting_address_setup(&ready, "192.168.1.88").is_none());
        assert!(awaiting_address_setup(&waiting, "rov.local").is_none());
    }

    #[test]
    fn scroll_zoom_allowed_when_gate_not_engaged() {
        // settle_until_ms == 0 => no scroll zoom has been gated yet.
        assert!(scroll_zoom_allowed(1_000, 0, Some(14)));
        assert!(scroll_zoom_allowed(1_000, 0, None));
    }

    #[test]
    fn scroll_zoom_blocked_while_unsettled_before_deadline() {
        // Tiles for the new zoom are still loading (fallback_zoom is Some) and
        // we are before the safety deadline => the next step is blocked.
        let now = 1_000;
        let settle_until = now + ZOOM_SETTLE_TIMEOUT_MS;
        assert!(!scroll_zoom_allowed(now, settle_until, Some(13)));
    }

    #[test]
    fn scroll_zoom_allowed_once_tiles_settled() {
        // fallback_zoom cleared => new zoom tiles applied => allowed even before
        // the deadline.
        let now = 1_000;
        let settle_until = now + ZOOM_SETTLE_TIMEOUT_MS;
        assert!(scroll_zoom_allowed(now, settle_until, None));
    }

    #[test]
    fn scroll_zoom_allowed_after_deadline_even_if_unsettled() {
        // Tiles never settled (e.g. offline), but the safety deadline passed =>
        // allowed, so scroll zoom can't get permanently stuck.
        let settle_until = 1_000;
        assert!(scroll_zoom_allowed(settle_until, settle_until, Some(13)));
        assert!(scroll_zoom_allowed(
            settle_until + 1,
            settle_until,
            Some(13)
        ));
    }

    #[test]
    fn pinch_zoom_step_mapping_is_discrete_and_capped() {
        assert_eq!(pinch_zoom_step_from_scale(1.00), 0);
        assert_eq!(pinch_zoom_step_from_scale(1.15), 1);
        assert_eq!(pinch_zoom_step_from_scale(1.35), 2);
        assert_eq!(pinch_zoom_step_from_scale(0.88), -1);
        assert_eq!(pinch_zoom_step_from_scale(0.70), -2);
        assert_eq!(pinch_zoom_step_from_scale(4.0), 2);
        assert_eq!(pinch_zoom_step_from_scale(0.05), -2);
    }
}
