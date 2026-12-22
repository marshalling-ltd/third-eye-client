//! The Map's AOI list: every AOI of an admin, from the server or the offline
//! copy. The server refuses the listing to everyone else, so they get the
//! AOIs the Map has already found.

use std::sync::mpsc;
use std::thread;

use slint::{ModelRc, VecModel};
use third_eye_client::formatting::format_relative_age;
use third_eye_client::storage::AppStore;
use third_eye_client::storage::aoi_list::{AoiListItem, name_matches};
use third_eye_client::storage::api::ApiError;
use third_eye_client::storage::search::{NearbyKind, NearbyResource};

use crate::{AoiListData, AoiListRow};

type Listing = Result<Vec<AoiListItem>, ApiError>;

pub(crate) struct AoiListState {
    open: bool,
    is_admin: bool,
    query: String,
    /// The admin's AOIs; empty for everyone else.
    items: Vec<AoiListItem>,
    /// When `items` came from the offline copy: when that was fetched.
    saved_at_ms: Option<i64>,
    loading: bool,
    /// Why the last listing failed.
    error: Option<String>,
    tx: mpsc::Sender<Listing>,
    rx: mpsc::Receiver<Listing>,
}

impl AoiListState {
    /// A closed, empty list. Also how it is reset on sign-in and sign-out: a
    /// listing still running then answers to the old, dropped channel.
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            open: false,
            is_admin: false,
            query: String::new(),
            items: Vec::new(),
            saved_at_ms: None,
            loading: false,
            error: None,
            tx,
            rx,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn set_query(&mut self, query: String) {
        self.query = query;
    }

    /// Opens the list with what is known and asks the server for the rest.
    pub(crate) fn open(&mut self, store: &AppStore, server_base: String) {
        self.open = true;
        self.query.clear();
        self.is_admin = store.api().is_admin();
        if !self.is_admin || self.loading {
            return;
        }
        if self.items.is_empty() {
            match store.aoi_list_cache().load() {
                Ok(Some((items, saved_at_ms))) => {
                    self.items = items;
                    self.saved_at_ms = Some(saved_at_ms);
                }
                Ok(None) => {}
                Err(err) => eprintln!("failed to load the saved AOI list: {err:#}"),
            }
        }
        self.loading = true;
        self.error = None;
        let (client, tx) = (store.aoi_list().clone(), self.tx.clone());
        thread::spawn(move || {
            let _ = tx.send(client.list(&server_base));
        });
    }

    /// Applies a finished listing. Returns whether anything changed, and the
    /// error the caller should check for an ended session.
    pub(crate) fn poll(&mut self, store: &AppStore, now_ms: i64) -> (bool, Option<ApiError>) {
        let Ok(result) = self.rx.try_recv() else {
            return (false, None);
        };
        self.loading = false;
        match result {
            Ok(items) => {
                if let Err(err) = store.aoi_list_cache().replace_all(&items, now_ms) {
                    eprintln!("failed to save the AOI list: {err:#}");
                }
                self.items = items;
                self.saved_at_ms = None;
                (true, None)
            }
            Err(err) => {
                eprintln!("failed to list AOIs: {err}");
                self.error = Some(match &err {
                    ApiError::Transport(_) => "Server unreachable".to_owned(),
                    _ => format!("Could not list AOIs ({err})"),
                });
                (true, Some(err))
            }
        }
    }

    /// Every AOI the list offers, before the name filter.
    fn available(&self, nearby: &[NearbyResource]) -> Vec<AoiListItem> {
        if self.is_admin {
            return self.items.clone();
        }
        let mut items: Vec<AoiListItem> = nearby
            .iter()
            .filter(|item| item.kind == NearbyKind::Aoi)
            .map(|item| AoiListItem {
                id: item.id.clone(),
                name: item.name.clone(),
                collection: String::new(),
                outline: if item.outline.is_empty() {
                    vec![(item.lat, item.lon)]
                } else {
                    item.outline.clone()
                },
            })
            .collect();
        items.sort_by_cached_key(|item| item.name.to_lowercase());
        items
    }

    pub(crate) fn find(&self, id: &str, nearby: &[NearbyResource]) -> Option<AoiListItem> {
        self.available(nearby)
            .into_iter()
            .find(|item| item.id == id)
    }

    pub(crate) fn data(
        &self,
        nearby: &[NearbyResource],
        signed_in: bool,
        now_ms: i64,
    ) -> AoiListData {
        if !self.open {
            return AoiListData::default();
        }
        let available = self.available(nearby);
        let rows: Vec<AoiListRow> = available
            .iter()
            .filter(|item| name_matches(&item.name, &self.query))
            .map(|item| AoiListRow {
                id: item.id.clone().into(),
                name: item.name.clone().into(),
                detail: item.collection.clone().into(),
            })
            .collect();
        let status = if !available.is_empty() && rows.is_empty() {
            "No AOI has that name.".to_owned()
        } else {
            self.status(available.len(), signed_in, now_ms)
        };
        AoiListData {
            open: true,
            status: status.into(),
            rows: ModelRc::new(VecModel::from(rows)),
        }
    }

    fn status(&self, count: usize, signed_in: bool, now_ms: i64) -> String {
        if !signed_in {
            return "Sign in to see your AOIs.".to_owned();
        }
        if !self.is_admin {
            return format!(
                "Showing the {count} AOI(s) the map has found so far. Only admins can list all of them."
            );
        }
        let saved = self.saved_at_ms.map(|at| {
            format!(
                "showing {count} saved AOI(s) from {}",
                format_relative_age(now_ms, at)
            )
        });
        match (&self.error, saved) {
            (Some(error), Some(saved)) => format!("{error}, {saved}."),
            (Some(error), None) => format!("{error}."),
            (None, _) if self.loading => "Loading...".to_owned(),
            (None, _) if count == 0 => "You have no AOIs yet.".to_owned(),
            (None, _) => format!("{count} AOI(s)."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    fn aoi(id: &str, name: &str) -> AoiListItem {
        AoiListItem {
            id: id.into(),
            name: name.into(),
            collection: "Sentinel-2".into(),
            outline: vec![(42.0, 18.0), (42.0, 18.2), (42.1, 18.2)],
        }
    }

    fn found_on_map(name: &str) -> NearbyResource {
        NearbyResource {
            id: name.into(),
            kind: NearbyKind::Aoi,
            name: name.into(),
            lat: 42.0,
            lon: 18.0,
            outline: Vec::new(),
            rgb_image: None,
            observed_at_ms: None,
        }
    }

    fn admin_list() -> AoiListState {
        let mut list = AoiListState::new();
        list.open = true;
        list.is_admin = true;
        list.loading = true;
        list
    }

    #[test]
    fn a_listing_is_shown_saved_and_filtered() {
        let store = AppStore::open_in_memory().unwrap();
        let mut list = admin_list();
        assert_eq!(list.data(&[], true, 0).status, "Loading...");
        list.tx
            .send(Ok(vec![aoi("1", "Bay"), aoi("2", "Split")]))
            .unwrap();
        assert!(list.poll(&store, 5).0);
        assert!(!list.poll(&store, 5).0);
        assert_eq!(store.aoi_list_cache().load().unwrap().unwrap().1, 5);
        assert_eq!(list.data(&[], true, 0).status, "2 AOI(s).");
        list.set_query("spl".into());
        let data = list.data(&[], true, 0);
        assert_eq!(data.rows.row_count(), 1);
        assert_eq!(data.rows.row_data(0).unwrap().id, "2");
        list.set_query("nope".into());
        assert_eq!(list.data(&[], true, 0).status, "No AOI has that name.");
        assert_eq!(list.find("1", &[]).unwrap().name, "Bay");
    }

    #[test]
    fn offline_the_saved_list_stays_and_says_so() {
        let store = AppStore::open_in_memory().unwrap();
        let mut list = admin_list();
        list.items = vec![aoi("1", "Bay")];
        list.saved_at_ms = Some(0);
        list.tx
            .send(Err(ApiError::Transport(anyhow::anyhow!("offline"))))
            .unwrap();
        let (changed, error) = list.poll(&store, 0);
        assert!(changed && error.is_some());
        let data = list.data(&[], true, 3 * 3600 * 1000);
        assert_eq!(data.rows.row_count(), 1);
        assert_eq!(
            data.status,
            "Server unreachable, showing 1 saved AOI(s) from 3h ago."
        );
    }

    /// A store signed in with `role`, against a server that isn't there.
    fn signed_in_offline(role: &str) -> AppStore {
        use base64::Engine;
        let claims = serde_json::json!({"exp": 2_000_000_000, "sub": "u1", "role": role});
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/api/v1/account/login")
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "access_token": format!("e30.{claims}."),
                    "refresh_token": "r",
                    "status": "success"
                })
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

    #[test]
    fn opening_shows_the_saved_list_while_asking_the_server() {
        let store = signed_in_offline("Admin");
        store
            .aoi_list_cache()
            .replace_all(&[aoi("1", "Bay")], 0)
            .unwrap();
        let mut list = AoiListState::new();
        list.set_query("left over".into());
        list.open(&store, "http://127.0.0.1:1".into());
        assert!(list.is_open() && list.loading);
        assert_eq!(list.data(&[], true, 0).rows.row_count(), 1);
        // Reopened while that listing still runs: no second one.
        list.close();
        assert!(!list.data(&[], true, 0).open);
        list.open(&store, "http://127.0.0.1:1".into());

        let result = list
            .rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();
        assert!(matches!(result, Err(ApiError::Transport(_))));
        list.tx.send(result).unwrap();
        assert!(list.poll(&store, 0).0);
        assert!(!list.loading);
        assert!(
            list.data(&[], true, 0)
                .status
                .starts_with("Server unreachable, showing 1 saved")
        );
    }

    #[test]
    fn only_admins_ask_the_server() {
        let store = signed_in_offline("Editor");
        let mut list = AoiListState::new();
        list.open(&store, "http://127.0.0.1:1".into());
        assert!(list.is_open() && !list.loading && !list.is_admin);
    }

    #[test]
    fn others_see_the_aois_found_on_the_map() {
        let mut list = AoiListState::new();
        list.open = true;
        let nearby = [found_on_map("Split"), found_on_map("bay")];
        let data = list.data(&nearby, true, 0);
        assert_eq!(data.rows.row_data(0).unwrap().name, "bay");
        assert!(data.status.contains("2 AOI(s) the map has found"));
        assert_eq!(list.find("bay", &nearby).unwrap().outline, [(42.0, 18.0)]);
        assert_eq!(list.data(&[], false, 0).status, "Sign in to see your AOIs.");
    }
}
