//! Creating an AOI from an outline drawn on the Map. Admins only, like
//! listing them (see `storage::aoi_list`).

use third_eye_openapi::apis::{aoi_handler_api, user_secret_handler_api};
use third_eye_openapi::models::{
    ClientType, CreateAoiSchema, Geometry, GeometryOneOf, ImageCollection, Target, TargetName,
    TargetType, geometry_one_of,
};

use super::aoi_list::AoiListItem;
use super::api::{ApiError, ApiSession, BACKEND_HTTP_TIMEOUT};

/// More satellite sources and storages than anyone sets up.
const MAX_SECRETS: i32 = 200;

/// What images of water can be analysed for.
pub const WATER_TARGETS: [TargetName; 5] = [
    TargetName::Pollution,
    TargetName::Chl,
    TargetName::Tsm,
    TargetName::Cdom,
    TargetName::Object,
];

/// What images of a satellite can be analysed for, as on the web. Radar
/// (Sentinel-1) sees land only.
#[must_use]
pub fn analyses_of(collection: ImageCollection) -> Vec<TargetName> {
    match collection {
        ImageCollection::Sentinel2L1c => WATER_TARGETS
            .into_iter()
            .chain([TargetName::Vegetation])
            .collect(),
        ImageCollection::Sentinel1Grd => vec![TargetName::Vegetation],
        ImageCollection::PlanetAnalytic8bSrUdm2 => WATER_TARGETS.to_vec(),
        ImageCollection::Unknown => vec![],
    }
}

/// A satellite source or storage set up on the platform. The server sends the
/// credentials along with it; they are dropped on receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AoiSecret {
    pub id: uuid::Uuid,
    pub label: String,
    /// Imagery a source offers; empty for a storage.
    pub collections: Vec<ImageCollection>,
}

/// The satellite sources and storages an AOI can use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AoiSecrets {
    pub sources: Vec<AoiSecret>,
    pub storages: Vec<AoiSecret>,
}

/// An AOI to create.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAoi {
    pub name: String,
    /// Corners as `(lat, lon)`, without repeating the first.
    pub outline: Vec<(f64, f64)>,
    pub source_id: uuid::Uuid,
    pub storage_id: uuid::Uuid,
    pub collection: ImageCollection,
    /// Some of [`analyses_of`] the collection.
    pub targets: Vec<TargetName>,
    /// When images are looked for: cron with seconds. `None`: never.
    pub schedule: Option<String>,
    /// Images are downloaded from this time on (RFC 3339).
    pub images_from: String,
}

/// Empty for a satellite newer than this client.
#[must_use]
pub fn collection_label(collection: ImageCollection) -> &'static str {
    match collection {
        ImageCollection::Sentinel2L1c => "Sentinel-2",
        ImageCollection::Sentinel1Grd => "Sentinel-1",
        ImageCollection::PlanetAnalytic8bSrUdm2 => "Planet",
        ImageCollection::Unknown => "",
    }
}

/// The part of the AOI's web address made from its name: lower-case ASCII
/// letters, digits and single dashes, e.g. "Šibenik Bay 2" -> "sibenik-bay-2".
#[must_use]
pub fn name_url(name: &str) -> String {
    let mut url = String::new();
    for c in name.to_lowercase().chars() {
        let c = match c {
            'č' | 'ć' => 'c',
            'š' => 's',
            'ž' => 'z',
            'đ' => 'd',
            c => c,
        };
        if c.is_ascii_alphanumeric() {
            url.push(c);
        } else if !url.is_empty() && !url.ends_with('-') {
            url.push('-');
        }
    }
    url.trim_end_matches('-').to_owned()
}

/// Why `outline` can't be an AOI's boundary, if it can't. The server's
/// database rejects a boundary that crosses or touches itself.
#[must_use]
pub fn outline_problem(outline: &[(f64, f64)]) -> Option<&'static str> {
    let count = outline.len();
    if count < 3 {
        return Some("An area needs at least 3 corners.");
    }
    let edge = |i: usize| (outline[i], outline[(i + 1) % count]);
    for i in 0..count {
        for j in i + 1..count {
            let ((a, b), (c, d)) = (edge(i), edge(j));
            let crosses = if j == i + 1 {
                folds_back(a, b, d)
            } else if i == 0 && j == count - 1 {
                folds_back(c, a, b)
            } else {
                segments_meet(a, b, c, d)
            };
            if crosses {
                return Some("The outline crosses itself. Drag or remove a corner.");
            }
        }
    }
    None
}

/// Twice the signed area of the triangle `a b c`.
fn cross(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// Whether the edges `a b` and `b c` overlap instead of only sharing `b`.
fn folds_back(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> bool {
    let dot = (a.0 - b.0) * (c.0 - b.0) + (a.1 - b.1) * (c.1 - b.1);
    a == b || b == c || (cross(a, b, c) == 0.0 && dot > 0.0)
}

fn segments_meet(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
    let on = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        cross(p, q, r) == 0.0
            && r.0 >= p.0.min(q.0)
            && r.0 <= p.0.max(q.0)
            && r.1 >= p.1.min(q.1)
            && r.1 <= p.1.max(q.1)
    };
    let opposite = |x: f64, y: f64| (x > 0.0 && y < 0.0) || (x < 0.0 && y > 0.0);
    (opposite(cross(a, b, c), cross(a, b, d)) && opposite(cross(c, d, a), cross(c, d, b)))
        || on(a, b, c)
        || on(a, b, d)
        || on(c, d, a)
        || on(c, d, b)
}

/// Approximate area of `outline` in km².
#[must_use]
pub fn outline_area_km2(outline: &[(f64, f64)]) -> f64 {
    const KM_PER_DEGREE: f64 = 111.195;
    let Some(&origin) = outline.first() else {
        return 0.0;
    };
    let mid_lat = outline.iter().map(|p| p.0).sum::<f64>() / outline.len() as f64;
    let doubled: f64 = (1..outline.len().saturating_sub(1))
        .map(|i| cross(origin, outline[i], outline[i + 1]))
        .sum();
    (doubled / 2.0).abs() * KM_PER_DEGREE * KM_PER_DEGREE * mid_lat.to_radians().cos()
}

/// The analysis settings the web form starts from.
fn target(name: TargetName) -> Target {
    let (scale, vmax) = match name {
        TargetName::Pollution => (vec![0.75, 1.2, 0.5, 1.0], 10.0),
        TargetName::Object => (vec![0.0], 1.0),
        // A plant index, from 0 (bare) to 1 (dense and green).
        TargetName::Vegetation => (vec![0.0, 0.2, 0.4, 0.6, 0.8, 1.0], 1.0),
        _ => (vec![0.0, 2.0, 4.0, 6.0, 8.0, 10.0], 12.0),
    };
    Target::new(name, 0.05, scale, TargetType::Continuous, vmax)
}

impl From<&NewAoi> for CreateAoiSchema {
    fn from(aoi: &NewAoi) -> Self {
        // GeoJSON: [lon, lat], and the ring ends where it started.
        let ring = aoi
            .outline
            .iter()
            .chain(aoi.outline.first())
            .map(|&(lat, lon)| vec![lon, lat])
            .collect();
        let area = Geometry::GeometryOneOf(Box::new(GeometryOneOf::new(
            vec![ring],
            geometry_one_of::Type::Polygon,
        )));
        let options = aoi.targets.iter().copied().map(target).collect();
        let mut schema = CreateAoiSchema::new(
            area,
            aoi.collection,
            aoi.images_from.clone(),
            aoi.name.clone(),
            name_url(&aoi.name),
            options,
            false,
            aoi.source_id,
            aoi.storage_id,
        );
        schema.schedule = aoi.schedule.clone().map(Some);
        schema
    }
}

/// Client for creating AOIs. Cheap to clone.
#[derive(Clone)]
pub struct AoiCreateClient {
    api: ApiSession,
    async_http: reqwest::Client,
}

impl AoiCreateClient {
    pub(crate) fn new(api: ApiSession) -> Self {
        Self {
            async_http: reqwest::Client::builder()
                .timeout(BACKEND_HTTP_TIMEOUT)
                .build()
                .unwrap_or_default(),
            api,
        }
    }

    /// The user's satellite sources and storages.
    pub fn secrets(&self, server_base: &str) -> Result<AoiSecrets, ApiError> {
        let user_id = self.api.user_id();
        let response = self
            .api
            .call(server_base, &self.async_http, |configuration| {
                let user_id = user_id.clone();
                async move {
                    user_secret_handler_api::user_secret_list_handler(
                        &configuration,
                        Some(1),
                        Some(MAX_SECRETS),
                        None,
                        None,
                        None,
                        None,
                        None,
                        user_id.as_deref(),
                    )
                    .await
                }
            })?;
        let mut secrets = AoiSecrets::default();
        for secret in response.items {
            let list = match secret.client {
                ClientType::SentinelHub | ClientType::Copernicus | ClientType::Planet => {
                    &mut secrets.sources
                }
                ClientType::Aws | ClientType::Gcs | ClientType::LocalStorage0 => {
                    &mut secrets.storages
                }
                // Newer than this client, which would not know what to offer for it.
                ClientType::Unknown => continue,
            };
            list.push(AoiSecret {
                id: secret.id,
                label: format!("{} - {}", secret.name, secret.client),
                collections: secret
                    .image_collections
                    .into_iter()
                    .filter(|collection| *collection != ImageCollection::Unknown)
                    .collect(),
            });
        }
        Ok(secrets)
    }

    pub fn create(&self, server_base: &str, aoi: &NewAoi) -> Result<AoiListItem, ApiError> {
        let created = self
            .api
            .call(server_base, &self.async_http, |configuration| {
                let schema = CreateAoiSchema::from(aoi);
                async move { aoi_handler_api::create_aoi_handler(&configuration, schema).await }
            })?;
        Ok(AoiListItem {
            id: created.id.to_string(),
            name: created.name,
            collection: collection_label(created.image_collection).to_owned(),
            outline: aoi.outline.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::aoi_list::tests::{aoi_json, signed_in};
    use mockito::Matcher;
    use serde_json::json;

    const SQUARE: [(f64, f64); 4] = [(42.0, 18.0), (42.0, 18.1), (42.1, 18.1), (42.1, 18.0)];

    fn new_aoi() -> NewAoi {
        NewAoi {
            name: "Šibenik Bay".into(),
            outline: SQUARE.to_vec(),
            source_id: uuid::Uuid::new_v4(),
            storage_id: uuid::Uuid::new_v4(),
            collection: ImageCollection::Sentinel2L1c,
            targets: vec![TargetName::Pollution, TargetName::Chl, TargetName::Object],
            schedule: Some("0 0 3 * * *".into()),
            images_from: "2026-12-22T00:00:00Z".into(),
        }
    }

    #[test]
    fn web_addresses_are_made_from_names() {
        assert_eq!(name_url(" Šibenik  Bay, 2! "), "sibenik-bay-2");
        assert_eq!(name_url("Đakovo ČĆŽ"), "dakovo-ccz");
        assert_eq!(name_url("?!"), "");
    }

    #[test]
    fn outlines_that_cross_themselves_are_refused() {
        assert_eq!(outline_problem(&SQUARE), None);
        assert_eq!(outline_problem(&SQUARE[..3]), None);
        assert!(outline_problem(&SQUARE[..2]).is_some());
        // Bow tie.
        let [a, b, c, d] = SQUARE;
        assert!(outline_problem(&[a, c, b, d]).is_some());
        // Flat, a repeated corner, and a corner on another edge.
        assert!(outline_problem(&[(0.0, 0.0), (0.0, 1.0), (0.0, 2.0)]).is_some());
        assert!(outline_problem(&[a, b, b, c]).is_some());
        assert!(outline_problem(&[a, b, c, (42.0, 18.05), d]).is_some());
        // A straight corner is fine.
        assert_eq!(outline_problem(&[a, (42.0, 18.05), b, c, d]), None);
    }

    #[test]
    fn area_is_roughly_right() {
        // 0.1 x 0.1 degrees at 42 N: 11.12 km x 8.26 km.
        assert!((outline_area_km2(&SQUARE) - 91.8).abs() < 0.5);
        assert!(outline_area_km2(&SQUARE[..2]) == 0.0 && outline_area_km2(&[]) == 0.0);
    }

    #[test]
    fn each_satellite_gets_the_analyses_it_can_see() {
        use ImageCollection::{PlanetAnalytic8bSrUdm2, Sentinel1Grd, Sentinel2L1c, Unknown};
        assert_eq!(analyses_of(Sentinel1Grd), [TargetName::Vegetation]);
        assert_eq!(analyses_of(PlanetAnalytic8bSrUdm2), WATER_TARGETS);
        assert_eq!(analyses_of(Sentinel2L1c).len(), WATER_TARGETS.len() + 1);

        let mut aoi = new_aoi();
        aoi.collection = Sentinel1Grd;
        aoi.targets = analyses_of(Sentinel1Grd);
        let options = CreateAoiSchema::from(&aoi).options;
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].name, TargetName::Vegetation);
        assert!((options[0].vmax - 1.0).abs() < f64::EPSILON);
        assert_eq!(collection_label(Sentinel1Grd), "Sentinel-1");
        assert_eq!(collection_label(PlanetAnalytic8bSrUdm2), "Planet");
        assert_eq!(collection_label(Unknown), "");
        assert_eq!(
            analyses_of(Unknown),
            [] as [third_eye_openapi::models::TargetName; 0]
        );
    }

    #[test]
    fn secrets_are_split_and_lose_their_credentials() {
        let mut server = mockito::Server::new();
        let store = signed_in(&mut server, "u1", "Admin");
        let secret = |client: &str, collections: &[&str]| {
            json!({
                "id": uuid::Uuid::new_v4(), "name": "mine", "client": client,
                "secret_value": {"key": "hunter2"}, "image_collections": collections,
                "concurrency": uuid::Uuid::new_v4(), "user_id": uuid::Uuid::new_v4(),
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
            })
        };
        server
            .mock("GET", "/api/v1/user-secrets")
            .match_query(Matcher::UrlEncoded("user_id".into(), "u1".into()))
            .with_header("content-type", "application/json")
            .with_body(
                json!({"items": [
                           secret("Gcs", &[]),
                           secret("SentinelHub", &["Sentinel2L1c", "Sentinel1Grd"]),
                           secret("NotKnownYet", &["Sentinel2L1c"]),
                           secret("Copernicus", &["Sentinel2L1c", "NotKnownYet", "Sentinel1Grd"]),
                       ],
                       "limit": 200, "page": 1, "total": 4})
                .to_string(),
            )
            .create();
        let secrets = store.aoi_create().secrets(&server.url()).unwrap();
        assert_eq!(secrets.sources[0].label, "mine - SentinelHub");
        assert_eq!(secrets.sources[1].label, "mine - Copernicus");
        assert_eq!(secrets.sources[0].collections.len(), 2);
        assert_eq!(secrets.sources[1].collections.len(), 2);
        assert_eq!(secrets.storages[0].label, "mine - Gcs");
        assert_eq!((secrets.sources.len(), secrets.storages.len()), (2, 1));
        assert!(!format!("{secrets:?}").contains("hunter2"));
    }

    #[test]
    fn creates_the_aoi_as_the_web_does() {
        let mut server = mockito::Server::new();
        let store = signed_in(&mut server, "u1", "Admin");
        let (id, aoi) = (uuid::Uuid::new_v4(), new_aoi());
        let create = server
            .mock("POST", "/api/v1/aois")
            .match_body(Matcher::PartialJson(json!({
                "name": "Šibenik Bay",
                "name_url": "sibenik-bay",
                "area": {"type": "Polygon", "coordinates": [[
                    [18.0, 42.0], [18.1, 42.0], [18.1, 42.1], [18.0, 42.1], [18.0, 42.0]
                ]]},
                "image_collection": "Sentinel2L1c",
                "schedule": "0 0 3 * * *",
                "last_image_download_at": "2026-12-22T00:00:00Z",
                "source_secret_id": aoi.source_id,
                "storage_secret_id": aoi.storage_id,
            })))
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(aoi_json(id, "Šibenik Bay").to_string())
            .create();
        let created = store.aoi_create().create(&server.url(), &aoi).unwrap();
        create.assert();
        assert_eq!(created.id, id.to_string());
        assert_eq!(created.outline, aoi.outline);
    }
}
