//! The signed-in user's AOIs, for the Map's AOI list.
//!
//! The server only lets admins list AOIs (see `ApiSession::is_admin`). The
//! last listing is kept in `SQLite` so the list also works offline.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::params;
use third_eye_openapi::apis::aoi_handler_api;
use third_eye_openapi::models::PagedResponseAoiModelExtendedItemsInner;

use super::aoi_create::collection_label;
use super::api::{ApiError, ApiSession, BACKEND_HTTP_TIMEOUT};
use super::db::SharedDb;
use super::search::first_ring;

const PAGE_SIZE: i32 = 100;

/// One AOI in the list.
#[derive(Clone, Debug, PartialEq)]
pub struct AoiListItem {
    pub id: String,
    pub name: String,
    /// Satellite imagery it uses, e.g. "Sentinel-2"; empty when unknown.
    pub collection: String,
    /// Boundary as `(lat, lon)` vertices (first ring).
    pub outline: Vec<(f64, f64)>,
}

impl From<PagedResponseAoiModelExtendedItemsInner> for AoiListItem {
    fn from(aoi: PagedResponseAoiModelExtendedItemsInner) -> Self {
        Self {
            id: aoi.id.to_string(),
            name: aoi.name,
            collection: collection_label(aoi.image_collection).to_owned(),
            outline: aoi.area.as_ref().and_then(first_ring).unwrap_or_default(),
        }
    }
}

/// Whether `name` contains `query`, ignoring case and surrounding spaces.
#[must_use]
pub fn name_matches(name: &str, query: &str) -> bool {
    name.to_lowercase().contains(&query.trim().to_lowercase())
}

fn sort_by_name(items: &mut [AoiListItem]) {
    items.sort_by_cached_key(|item| (item.name.to_lowercase(), item.id.clone()));
}

/// Client for listing AOIs. Cheap to clone.
#[derive(Clone)]
pub struct AoiListClient {
    api: ApiSession,
    async_http: reqwest::Client,
}

impl AoiListClient {
    pub(crate) fn new(api: ApiSession) -> Self {
        Self {
            async_http: reqwest::Client::builder()
                .timeout(BACKEND_HTTP_TIMEOUT)
                .build()
                .unwrap_or_default(),
            api,
        }
    }

    /// Every AOI of the signed-in user (as on the web), sorted by name.
    pub fn list(&self, server_base: &str) -> Result<Vec<AoiListItem>, ApiError> {
        let user_id = self.api.user_id();
        let mut items: Vec<AoiListItem> = Vec::new();
        let mut received = 0;
        for page in 1.. {
            let response = self
                .api
                .call(server_base, &self.async_http, |configuration| {
                    let user_id = user_id.clone();
                    async move {
                        aoi_handler_api::aoi_list_handler(
                            &configuration,
                            Some(page),
                            Some(PAGE_SIZE),
                            None,
                            None,
                            None,
                            user_id.as_deref(),
                        )
                        .await
                    }
                })?;
            let count = response.items.len();
            received += count;
            items.extend(response.items.into_iter().map(AoiListItem::from));
            if count == 0 || i64::try_from(received).unwrap_or(i64::MAX) >= response.total {
                break;
            }
        }
        // An AOI created or deleted while paging can shift one onto two pages.
        let mut seen = HashSet::new();
        items.retain(|item| seen.insert(item.id.clone()));
        sort_by_name(&mut items);
        Ok(items)
    }
}

/// `SQLite`-backed store for the `aoi_list_cache` table.
#[derive(Clone)]
pub struct AoiListCache {
    db: SharedDb,
}

impl AoiListCache {
    pub(crate) fn new(db: SharedDb) -> Self {
        Self { db }
    }

    /// The saved list and when it was fetched (Unix ms); `None` when empty.
    pub fn load(&self) -> Result<Option<(Vec<AoiListItem>, i64)>> {
        let conn = self.db.lock().expect("aoi list cache mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, collection, outline_json, fetched_at_ms FROM aoi_list_cache",
        )?;
        let rows = stmt.query_map([], |row| {
            let outline_json: String = row.get(3)?;
            Ok((
                AoiListItem {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    collection: row.get(2)?,
                    outline: serde_json::from_str(&outline_json).unwrap_or_default(),
                },
                row.get::<_, i64>(4)?,
            ))
        })?;
        let mut items = Vec::new();
        let mut saved_at_ms = None;
        for row in rows {
            let (item, fetched_at_ms) = row.context("read cached AOI")?;
            items.push(item);
            saved_at_ms = Some(fetched_at_ms);
        }
        sort_by_name(&mut items);
        Ok(saved_at_ms.map(|at| (items, at)))
    }

    /// Replaces the saved list with `items`.
    pub fn replace_all(&self, items: &[AoiListItem], now_ms: i64) -> Result<()> {
        let mut conn = self.db.lock().expect("aoi list cache mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM aoi_list_cache", [])?;
        for item in items {
            tx.execute(
                "INSERT INTO aoi_list_cache (id, name, collection, outline_json, fetched_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    item.id,
                    item.name,
                    item.collection,
                    serde_json::to_string(&item.outline)?,
                    now_ms
                ],
            )?;
        }
        tx.commit().context("save the AOI list")
    }

    /// Forgets the list, e.g. on sign-out.
    pub fn clear(&self) -> Result<()> {
        let conn = self.db.lock().expect("aoi list cache mutex poisoned");
        conn.execute("DELETE FROM aoi_list_cache", [])
            .context("clear the AOI list")?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::storage::AppStore;
    use base64::Engine;
    use mockito::Matcher;
    use serde_json::json;

    fn item(id: &str, name: &str) -> AoiListItem {
        AoiListItem {
            id: id.into(),
            name: name.into(),
            collection: "Sentinel-2".into(),
            outline: vec![(42.0, 18.0), (42.0, 18.2), (42.1, 18.2)],
        }
    }

    /// A store signed in as a user with `role`.
    pub(crate) fn signed_in(server: &mut mockito::Server, user_id: &str, role: &str) -> AppStore {
        let claims = json!({"exp": 2_000_000_000, "sub": user_id, "role": role}).to_string();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        server
            .mock("POST", "/api/v1/account/login")
            .with_header("content-type", "application/json")
            .with_body(
                json!({"access_token": format!("e30.{claims}."), "refresh_token": "r", "status": "success"})
                    .to_string(),
            )
            .create();
        let store = AppStore::open_in_memory().unwrap();
        store
            .auth()
            .login(&server.url(), "me@example.test", "pw")
            .unwrap();
        store
    }

    pub(crate) fn aoi_json(id: uuid::Uuid, name: &str) -> serde_json::Value {
        let other = uuid::Uuid::new_v4();
        json!({
            "id": id, "name": name, "name_url": name, "concurrency": other,
            "area": {"type": "Polygon", "coordinates": [[[18.0, 42.0], [18.2, 42.0], [18.2, 42.1], [18.0, 42.0]]]},
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "last_image_download_at": "2026-01-01T00:00:00Z",
            "image_collection": "Sentinel2L1c", "options": [], "show_all_images": false,
            "source_secret_id": other, "storage_secret_id": other, "user_id": other, "tags": []
        })
    }

    #[test]
    fn role_and_user_come_from_the_access_token() {
        let mut server = mockito::Server::new();
        let admin = signed_in(&mut server, "u1", "Admin");
        assert!(admin.api().is_admin());
        assert_eq!(admin.api().user_id().as_deref(), Some("u1"));
        let mut server = mockito::Server::new();
        assert!(!signed_in(&mut server, "u2", "Editor").api().is_admin());
        assert!(!AppStore::open_in_memory().unwrap().api().is_admin());
    }

    #[test]
    fn lists_every_page_of_the_users_aois_by_name() {
        let mut server = mockito::Server::new();
        let store = signed_in(&mut server, "u1", "Admin");
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let mut page = |page: &str, items: Vec<serde_json::Value>| {
            server
                .mock("GET", "/api/v1/aois")
                .match_query(Matcher::AllOf(vec![
                    Matcher::UrlEncoded("page".into(), page.into()),
                    Matcher::UrlEncoded("user_id".into(), "u1".into()),
                ]))
                .with_header("content-type", "application/json")
                .with_body(json!({"items": items, "limit": 100, "page": 1, "total": 3}).to_string())
                .create()
        };
        let mut split = aoi_json(b, "split");
        split["source_secret_type"] = json!("Copernicus");
        let first = page("1", vec![split, aoi_json(a, "Bay")]);
        // `a` again: the pages shifted between the two requests.
        let second = page("2", vec![aoi_json(a, "Bay")]);
        let items = store.aoi_list().list(&server.url()).unwrap();
        first.assert();
        second.assert();
        let names: Vec<_> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["Bay", "split"]);
        assert_eq!(items[0].id, a.to_string());
        assert_eq!(items[0].collection, "Sentinel-2");
        assert_eq!(items[0].outline[1], (42.0, 18.2));
    }

    #[test]
    fn lists_aois_of_sources_and_satellites_it_does_not_know() {
        let mut server = mockito::Server::new();
        let store = signed_in(&mut server, "u1", "Admin");
        let mut newer = aoi_json(uuid::Uuid::new_v4(), "newer");
        newer["source_secret_type"] = json!("NotKnownYet");
        newer["image_collection"] = json!("NotKnownYet");
        let known = aoi_json(uuid::Uuid::new_v4(), "Split");
        server
            .mock("GET", "/api/v1/aois")
            .match_query(Matcher::Any)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"items": [newer, known], "limit": 100, "page": 1, "total": 2}).to_string(),
            )
            .create();
        let items = store.aoi_list().list(&server.url()).unwrap();
        let shown: Vec<_> = items
            .iter()
            .map(|i| (i.name.as_str(), i.collection.as_str(), i.outline.len()))
            .collect();
        assert_eq!(shown, [("newer", "", 4), ("Split", "Sentinel-2", 4)]);
    }

    #[test]
    fn cache_is_replaced_and_cleared() {
        let store = AppStore::open_in_memory().unwrap();
        let cache = store.aoi_list_cache();
        assert_eq!(cache.load().unwrap(), None);
        cache
            .replace_all(&[item("1", "old"), item("2", "Zadar")], 1)
            .unwrap();
        cache
            .replace_all(&[item("2", "Zadar"), item("3", "bay")], 2)
            .unwrap();
        assert_eq!(
            cache.load().unwrap(),
            Some((vec![item("3", "bay"), item("2", "Zadar")], 2))
        );
        cache.clear().unwrap();
        assert_eq!(cache.load().unwrap(), None);
    }

    #[test]
    fn name_filter_ignores_case_and_spaces() {
        assert!(name_matches("Šibenik Bay", " šiB "));
        assert!(name_matches("anything", ""));
        assert!(!name_matches("Split", "bay"));
    }
}
