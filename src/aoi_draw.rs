//! Drawing a new AOI on the Map: placing and moving its corners, then the
//! form with the rest. The unfinished outline is kept in the settings, so it
//! survives leaving the Map, a restart, and having no connection.

use std::rc::Rc;
use std::sync::mpsc;
use std::thread;

use serde::{Deserialize, Serialize};
use slint::{Model, ModelRc, SharedString, VecModel};
use third_eye_client::storage::AppStore;
use third_eye_client::storage::aoi_analysis::target_label;
use third_eye_client::storage::aoi_create::{
    AoiSecrets, NewAoi, WATER_TARGETS, analyses_of, collection_label, name_url, outline_area_km2,
    outline_problem,
};
use third_eye_client::storage::aoi_list::AoiListItem;
use third_eye_client::storage::api::ApiError;
use third_eye_client::storage::config::keys;
use third_eye_openapi::models::{ImageCollection, TargetName};

use crate::{AoiDrawData, AoiFormData, AoiFormInput, AoiTargetRow, DrawCorner};

/// How often new images are looked for: label, and cron with seconds (UTC).
const SCHEDULES: [(&str, Option<&str>); 3] = [
    ("Every day", Some("0 0 3 * * *")),
    ("Every week", Some("0 0 3 * * 1")),
    ("Never", None),
];

/// A new area starts with the images of this many days back, so that it shows
/// something before the satellite's next pass. Same as on the web.
const IMAGES_FROM_DAYS: i64 = 30;

/// The date the form suggests to take images from.
fn default_images_from(today: jiff::civil::Date) -> jiff::civil::Date {
    today.saturating_sub(jiff::Span::new().days(IMAGES_FROM_DAYS))
}

/// The outline as drawn so far.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Draft {
    /// Corners as `(lat, lon)`.
    corners: Vec<(f64, f64)>,
    rectangle: bool,
    /// Finished: the form is shown, corners can still be dragged.
    closed: bool,
}

pub(crate) enum DrawEvent {
    Secrets(Result<AoiSecrets, ApiError>),
    Created(Result<AoiListItem, ApiError>),
}

/// What applying the events led to.
#[derive(Default)]
pub(crate) struct DrawOutcome {
    pub(crate) changed: bool,
    /// To check for an ended session.
    pub(crate) error: Option<ApiError>,
    /// The new AOI, once the server has it.
    pub(crate) created: Option<AoiListItem>,
}

fn labels(items: impl Iterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(items.map(SharedString::from).collect::<VecModel<_>>())
}

/// The form's lists. Only replaced when their contents change: a new list
/// resets what the user picked from the old one.
#[derive(Default)]
struct Choices {
    sources: ModelRc<SharedString>,
    storages: ModelRc<SharedString>,
    collections: ModelRc<SharedString>,
    schedules: ModelRc<SharedString>,
    targets: Rc<VecModel<AoiTargetRow>>,
}

pub(crate) struct AoiDraw {
    active: bool,
    draft: Draft,
    /// The corners on screen. One model for good, so a corner's element
    /// survives being dragged.
    handles: Rc<VecModel<DrawCorner>>,
    secrets: Option<AoiSecrets>,
    source: usize,
    targets: Vec<TargetName>,
    choices: Choices,
    loading: bool,
    saving: bool,
    message: String,
    tx: mpsc::Sender<DrawEvent>,
    rx: mpsc::Receiver<DrawEvent>,
}

fn target_row(target: TargetName, chosen: &[TargetName]) -> AoiTargetRow {
    AoiTargetRow {
        name: target_label(target, None).into(),
        checked: chosen.contains(&target),
    }
}

impl AoiDraw {
    /// Not drawing, with the outline left unfinished last time, if any.
    pub(crate) fn new(store: &AppStore) -> Self {
        let draft = store
            .config()
            .get(keys::AOI_DRAFT)
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        let (tx, rx) = mpsc::channel();
        let targets = vec![TargetName::Pollution];
        let choices = Choices {
            schedules: labels(SCHEDULES.iter().map(|(label, _)| (*label).to_owned())),
            targets: Rc::new(
                WATER_TARGETS
                    .into_iter()
                    .map(|target| target_row(target, &targets))
                    .collect(),
            ),
            ..Choices::default()
        };
        Self {
            active: false,
            draft,
            handles: Rc::new(VecModel::default()),
            secrets: None,
            source: 0,
            targets,
            choices,
            loading: false,
            saving: false,
            message: String::new(),
            tx,
            rx,
        }
    }

    /// Whether the outline is finished and the form is showing.
    pub(crate) fn form_open(&self) -> bool {
        self.active && self.draft.closed
    }

    pub(crate) fn corners(&self) -> &[(f64, f64)] {
        &self.draft.corners
    }

    fn persist(&self, store: &AppStore) {
        let saved = if self.draft.corners.is_empty() {
            store.config().clear(keys::AOI_DRAFT)
        } else {
            serde_json::to_string(&self.draft)
                .map_err(Into::into)
                .and_then(|json| store.config().set(keys::AOI_DRAFT, &json))
        };
        if let Err(err) = saved {
            eprintln!("failed to save the AOI outline: {err:#}");
        }
    }

    /// Starts drawing, or goes on with the unfinished outline.
    pub(crate) fn start(&mut self, store: &AppStore, server_base: &str) {
        self.active = true;
        self.message.clear();
        if self.draft.closed {
            self.load_secrets(store, server_base);
        }
    }

    /// Leaves drawing; the outline is kept for the next time.
    pub(crate) fn leave(&mut self) {
        self.active = false;
    }

    pub(crate) fn discard(&mut self, store: &AppStore) {
        if self.saving {
            return;
        }
        self.active = false;
        self.draft = Draft::default();
        self.persist(store);
    }

    /// Switches between corner by corner and rectangle, starting over.
    pub(crate) fn set_rectangle(&mut self, rectangle: bool, store: &AppStore) {
        if self.draft.closed || self.draft.rectangle == rectangle {
            return;
        }
        self.draft = Draft {
            rectangle,
            ..Draft::default()
        };
        self.message.clear();
        self.persist(store);
    }

    /// A click on the map.
    pub(crate) fn add(&mut self, corner: (f64, f64), store: &AppStore, server_base: &str) {
        if !self.active || self.draft.closed || self.draft.corners.last() == Some(&corner) {
            return;
        }
        self.message.clear();
        match self.draft.corners.first() {
            Some(&(lat, lon)) if self.draft.rectangle => {
                self.draft.corners = vec![(lat, lon), (lat, corner.1), corner, (corner.0, lon)];
                self.finish(store, server_base);
            }
            _ => self.draft.corners.push(corner),
        }
        self.persist(store);
    }

    /// Moves a corner while it is dragged; [`Self::drag_end`] saves it.
    pub(crate) fn drag(&mut self, index: usize, to: (f64, f64)) {
        if self.saving {
            return;
        }
        if let Some(corner) = self.draft.corners.get_mut(index) {
            *corner = to;
        }
    }

    pub(crate) fn drag_end(&mut self, store: &AppStore) {
        self.message = if self.draft.closed {
            outline_problem(&self.draft.corners)
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        };
        self.persist(store);
    }

    /// Closes the outline and goes on to the form.
    pub(crate) fn finish(&mut self, store: &AppStore, server_base: &str) {
        if self.draft.closed {
            return;
        }
        if let Some(problem) = outline_problem(&self.draft.corners) {
            problem.clone_into(&mut self.message);
            // A rectangle without any size: keep only its first corner.
            if self.draft.rectangle {
                self.draft.corners.truncate(1);
            }
            return;
        }
        self.message.clear();
        self.draft.closed = true;
        self.persist(store);
        self.load_secrets(store, server_base);
    }

    /// Reopens a finished outline, or removes the last corner.
    pub(crate) fn undo(&mut self, store: &AppStore) {
        if self.saving {
            return;
        }
        self.message.clear();
        if !self.draft.closed {
            self.draft.corners.pop();
        } else if self.draft.rectangle {
            self.draft.corners.truncate(1);
        }
        self.draft.closed = false;
        self.persist(store);
    }

    fn load_secrets(&mut self, store: &AppStore, server_base: &str) {
        if self.loading || self.secrets.is_some() {
            return;
        }
        self.loading = true;
        let (client, tx) = (store.aoi_create().clone(), self.tx.clone());
        let server_base = server_base.to_owned();
        thread::spawn(move || {
            let _ = tx.send(DrawEvent::Secrets(client.secrets(&server_base)));
        });
    }

    pub(crate) fn select_source(&mut self, index: usize) {
        self.source = index;
        self.choices.collections = labels(
            self.collections()
                .iter()
                .map(|c| collection_label(*c).to_owned()),
        );
    }

    fn set_secrets(&mut self, secrets: AoiSecrets) {
        self.choices.sources = labels(secrets.sources.iter().map(|s| s.label.clone()));
        self.choices.storages = labels(secrets.storages.iter().map(|s| s.label.clone()));
        self.secrets = Some(secrets);
        self.select_source(0);
    }

    /// Ticks or unticks the water analysis at `index`; past them, vegetation.
    pub(crate) fn toggle_target(&mut self, index: usize) {
        let water = WATER_TARGETS.get(index).copied();
        let target = water.unwrap_or(TargetName::Vegetation);
        if self.targets.contains(&target) {
            self.targets.retain(|t| *t != target);
        } else {
            self.targets.push(target);
        }
        if water.is_some() {
            let row = target_row(target, &self.targets);
            self.choices.targets.set_row_data(index, row);
        }
    }

    fn collections(&self) -> &[ImageCollection] {
        self.secrets
            .as_ref()
            .and_then(|secrets| secrets.sources.get(self.source))
            .map_or(&[], |source| &source.collections)
    }

    /// The AOI the form describes, or what is missing.
    fn new_aoi(&self, input: &AoiFormInput) -> Result<NewAoi, String> {
        fn at<T>(items: &[T], index: i32) -> Option<&T> {
            items.get(usize::try_from(index).ok()?)
        }
        if let Some(problem) = outline_problem(&self.draft.corners) {
            return Err(problem.to_owned());
        }
        let name = input.name.trim();
        if name_url(name).is_empty() {
            return Err("Enter a name with at least one letter or digit.".to_owned());
        }
        let secrets = self.secrets.clone().unwrap_or_default();
        let source = secrets
            .sources
            .get(self.source)
            .ok_or("Choose a satellite source.")?;
        let storage = at(&secrets.storages, input.storage).ok_or("Choose a storage.")?;
        let collection = *at(&source.collections, input.collection).ok_or("Choose the imagery.")?;
        let mut targets = analyses_of(collection);
        // The only choice needs no ticking.
        if targets.len() > 1 {
            targets.retain(|target| self.targets.contains(target));
        }
        if targets.is_empty() {
            return Err("Choose at least one analysis.".to_owned());
        }
        let date: jiff::civil::Date = input
            .images_from
            .trim()
            .parse()
            .map_err(|_| "Enter the date as YYYY-MM-DD.")?;
        Ok(NewAoi {
            name: name.to_owned(),
            outline: self.draft.corners.clone(),
            source_id: source.id,
            storage_id: storage.id,
            collection,
            targets,
            schedule: at(&SCHEDULES, input.schedule).and_then(|(_, cron)| cron.map(str::to_owned)),
            images_from: format!("{date}T00:00:00Z"),
        })
    }

    /// Sends the AOI to the server, or says what is missing.
    pub(crate) fn save(&mut self, input: &AoiFormInput, store: &AppStore, server_base: &str) {
        if self.saving || !self.draft.closed {
            return;
        }
        self.message.clear();
        if self.secrets.is_none() {
            // Loading them failed earlier (e.g. offline): try again.
            self.load_secrets(store, server_base);
            return;
        }
        let aoi = match self.new_aoi(input) {
            Ok(aoi) => aoi,
            Err(problem) => {
                self.message = problem;
                return;
            }
        };
        self.saving = true;
        let (client, tx) = (store.aoi_create().clone(), self.tx.clone());
        let server_base = server_base.to_owned();
        thread::spawn(move || {
            let _ = tx.send(DrawEvent::Created(client.create(&server_base, &aoi)));
        });
    }

    pub(crate) fn poll(&mut self, store: &AppStore) -> DrawOutcome {
        let mut outcome = DrawOutcome::default();
        let Ok(event) = self.rx.try_recv() else {
            return outcome;
        };
        outcome.changed = true;
        let (error, what) = match event {
            DrawEvent::Secrets(result) => {
                self.loading = false;
                match result {
                    Ok(secrets) => {
                        if secrets.sources.is_empty() || secrets.storages.is_empty() {
                            "Set up a satellite source and a storage on the web first."
                                .clone_into(&mut self.message);
                        } else {
                            self.set_secrets(secrets);
                        }
                        return outcome;
                    }
                    Err(err) => (err, "load your satellite sources"),
                }
            }
            DrawEvent::Created(result) => {
                self.saving = false;
                match result {
                    Ok(aoi) => {
                        self.discard(store);
                        outcome.created = Some(aoi);
                        return outcome;
                    }
                    Err(err) => (err, "save the area"),
                }
            }
        };
        eprintln!("failed to {what}: {error}");
        self.message = match &error {
            ApiError::Transport(_) => {
                format!("Could not {what}: server unreachable. The outline is kept.")
            }
            _ => format!("Could not {what}: {error}"),
        };
        outcome.error = Some(error);
        outcome
    }

    /// The outline and drawing tools. `project` maps `(lat, lon)` to the
    /// map's local pixels.
    pub(crate) fn draw_data(&self, project: impl Fn(f64, f64) -> (f32, f32)) -> AoiDrawData {
        let corners: Vec<DrawCorner> = if self.active {
            self.draft
                .corners
                .iter()
                .map(|&(lat, lon)| {
                    let (x, y) = project(lat, lon);
                    DrawCorner { x, y }
                })
                .collect()
        } else {
            Vec::new()
        };
        if self.handles.row_count() == corners.len() {
            for (row, corner) in corners.into_iter().enumerate() {
                if self.handles.row_data(row).as_ref() != Some(&corner) {
                    self.handles.set_row_data(row, corner);
                }
            }
        } else {
            self.handles.set_vec(corners);
        }
        let hint = match (self.draft.rectangle, self.draft.corners.len()) {
            (true, 0) => "Click one corner of the rectangle.",
            (true, _) => "Click the opposite corner.",
            (false, 0) => "Click the map to place the first corner.",
            (false, 1 | 2) => "Click to add corners.",
            (false, _) => "Click the first corner or press Enter to finish.",
        };
        AoiDrawData {
            active: self.active,
            closed: self.draft.closed,
            rectangle: self.draft.rectangle,
            has_draft: !self.draft.corners.is_empty(),
            can_finish: self.draft.corners.len() >= 3,
            hint: if self.draft.corners.len() >= 3 {
                format!("{hint} {}", self.area_text()).into()
            } else {
                hint.into()
            },
            message: self.message.clone().into(),
            corners: ModelRc::from(Rc::clone(&self.handles)),
        }
    }

    fn area_text(&self) -> String {
        format!("{:.2} km²", outline_area_km2(&self.draft.corners))
    }

    pub(crate) fn form_data(&self) -> AoiFormData {
        AoiFormData {
            area: self.area_text().into(),
            loading: self.loading,
            ready: self.secrets.is_some(),
            saving: self.saving,
            sources: self.choices.sources.clone(),
            storages: self.choices.storages.clone(),
            collections: self.choices.collections.clone(),
            schedules: self.choices.schedules.clone(),
            targets: ModelRc::from(Rc::clone(&self.choices.targets)),
            vegetation: self.targets.contains(&TargetName::Vegetation),
            default_images_from: default_images_from(jiff::ZonedDateTime::now().date())
                .to_string()
                .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use third_eye_client::storage::aoi_create::AoiSecret;

    #[test]
    fn suggests_images_from_30_days_back() {
        let from = default_images_from(jiff::civil::date(2027, 1, 15));
        assert_eq!(from.to_string(), "2026-12-16");
    }

    const NOWHERE: &str = "http://127.0.0.1:1";

    fn drawing(store: &AppStore, corners: &[(f64, f64)]) -> AoiDraw {
        let mut draw = AoiDraw::new(store);
        draw.start(store, NOWHERE);
        for &corner in corners {
            draw.add(corner, store, NOWHERE);
        }
        draw
    }

    fn secrets() -> AoiSecrets {
        let secret = |label: &str, collections: &[ImageCollection]| AoiSecret {
            id: uuid::Uuid::new_v4(),
            label: label.into(),
            collections: collections.to_vec(),
        };
        AoiSecrets {
            sources: vec![
                secret(
                    "s",
                    &[ImageCollection::Sentinel2L1c, ImageCollection::Sentinel1Grd],
                ),
                secret("p", &[ImageCollection::PlanetAnalytic8bSrUdm2]),
            ],
            storages: vec![secret("disk", &[])],
        }
    }

    fn input() -> AoiFormInput {
        AoiFormInput {
            name: " Bay ".into(),
            images_from: "2026-12-01".into(),
            schedule: 0,
            storage: 0,
            collection: 0,
        }
    }

    const TRIANGLE: [(f64, f64); 3] = [(42.0, 18.0), (42.0, 18.1), (42.1, 18.1)];

    fn wait(draw: &mut AoiDraw, store: &AppStore) -> DrawOutcome {
        let event = draw
            .rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();
        draw.tx.send(event).unwrap();
        draw.poll(store)
    }

    #[test]
    fn corners_are_placed_undone_and_closed() {
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(&store, &TRIANGLE[..2]);
        draw.add(TRIANGLE[1], &store, NOWHERE); // double click
        assert_eq!(draw.corners().len(), 2);
        draw.finish(&store, NOWHERE);
        assert!(!draw.draft.closed && draw.message.contains("at least 3"));
        draw.add(TRIANGLE[2], &store, NOWHERE);
        draw.undo(&store);
        assert_eq!(draw.corners().len(), 2);
        draw.add(TRIANGLE[2], &store, NOWHERE);
        draw.finish(&store, NOWHERE);
        assert!(draw.draft.closed);
        draw.add((1.0, 1.0), &store, NOWHERE);
        assert_eq!(draw.corners(), TRIANGLE);
        draw.undo(&store);
        assert!(!draw.draft.closed);
        assert_eq!(draw.corners(), TRIANGLE);
    }

    #[test]
    fn two_clicks_make_a_rectangle() {
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(&store, &[(1.0, 1.0)]);
        draw.set_rectangle(true, &store);
        assert_eq!(draw.corners(), []);
        draw.add((42.0, 18.0), &store, NOWHERE);
        draw.add((42.0, 18.5), &store, NOWHERE); // flat
        assert!(!draw.draft.closed && draw.corners().len() == 1);
        draw.add((42.1, 18.1), &store, NOWHERE);
        assert!(draw.draft.closed);
        assert_eq!(
            draw.corners(),
            [(42.0, 18.0), (42.0, 18.1), (42.1, 18.1), (42.1, 18.0)]
        );
        draw.undo(&store);
        assert_eq!(draw.corners(), [(42.0, 18.0)]);
    }

    #[test]
    fn an_unfinished_outline_survives_a_restart_until_discarded() {
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(&store, &TRIANGLE[..2]);
        draw.leave();
        let mut draw = AoiDraw::new(&store);
        assert!(!draw.active);
        assert_eq!(draw.corners(), &TRIANGLE[..2]);
        draw.discard(&store);
        assert_eq!(AoiDraw::new(&store).corners(), []);
    }

    #[test]
    fn dragging_keeps_the_corner_elements_and_reports_a_crossing() {
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(
            &store,
            &[(42.0, 18.0), (42.0, 18.1), (42.1, 18.1), (42.1, 18.0)],
        );
        draw.finish(&store, NOWHERE);
        let project = |lat: f64, lon: f64| (lon as f32, lat as f32);
        let before = draw.draw_data(project);
        draw.drag(1, (42.2, 18.05));
        draw.drag(9, (0.0, 0.0));
        draw.drag_end(&store);
        assert!(draw.message.contains("crosses itself"));
        // The same model, updated in place.
        draw.draw_data(project);
        assert_eq!(before.corners.row_data(1).unwrap().y, 42.2);
        draw.leave();
        assert_eq!(draw.draw_data(project).corners.row_count(), 0);
    }

    #[test]
    fn the_form_says_what_is_missing() {
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(&store, &TRIANGLE);
        draw.finish(&store, NOWHERE);
        assert_eq!(
            draw.new_aoi(&input()).unwrap_err(),
            "Choose a satellite source."
        );
        draw.set_secrets(secrets());
        let aoi = draw.new_aoi(&input()).unwrap();
        assert_eq!(
            (aoi.name.as_str(), aoi.images_from.as_str()),
            ("Bay", "2026-12-01T00:00:00Z")
        );
        assert_eq!(aoi.schedule.as_deref(), Some("0 0 3 * * *"));
        assert_eq!(aoi.targets, [TargetName::Pollution]);

        let problem = |change: fn(&mut AoiFormInput)| {
            let mut input = input();
            change(&mut input);
            draw.new_aoi(&input).unwrap_err()
        };
        assert!(problem(|i| i.name = "?".into()).contains("name"));
        assert!(problem(|i| i.images_from = "1.12.2026".into()).contains("YYYY-MM-DD"));
        assert!(problem(|i| i.storage = -1).contains("storage"));
        assert!(problem(|i| i.collection = 7).contains("imagery"));

        // Dragging a corner or ticking an analysis leaves the lists alone, so
        // the choices made in the form stay.
        let before = draw.form_data();
        draw.drag(0, (41.9, 18.0));
        draw.toggle_target(0);
        let after = draw.form_data();
        assert!(before.sources == after.sources && before.storages == after.storages);
        assert!(before.collections == after.collections && before.schedules == after.schedules);
        assert!(draw.form_open());
        assert!(draw.new_aoi(&input()).unwrap_err().contains("analysis"));
        // Radar has one analysis, which needs no ticking.
        let radar = AoiFormInput {
            collection: 1,
            ..input()
        };
        assert_eq!(
            draw.new_aoi(&radar).unwrap().targets,
            [TargetName::Vegetation]
        );
        draw.toggle_target(WATER_TARGETS.len());
        assert!(draw.form_data().vegetation);
        assert_eq!(
            draw.new_aoi(&input()).unwrap().targets,
            [TargetName::Vegetation]
        );
        // Planet's images are analysed for water only.
        draw.select_source(1);
        assert_eq!(draw.form_data().collections.row_count(), 1);
        assert!(draw.new_aoi(&input()).unwrap_err().contains("analysis"));
        draw.toggle_target(1);
        assert_eq!(draw.new_aoi(&input()).unwrap().targets, [TargetName::Chl]);
        assert!(draw.form_data().targets.row_data(1).unwrap().checked);
    }

    #[test]
    fn offline_the_outline_is_kept_and_saving_can_be_retried() {
        // Signed out: every call fails before it reaches a server.
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(&store, &TRIANGLE);
        draw.finish(&store, NOWHERE);
        assert!(draw.form_data().loading);
        let outcome = wait(&mut draw, &store);
        assert!(outcome.changed && outcome.error.is_some());
        assert!(
            draw.message
                .starts_with("Could not load your satellite sources")
        );
        draw.save(&input(), &store, NOWHERE); // loads them again
        assert!(draw.loading && !draw.saving);
        wait(&mut draw, &store);

        draw.set_secrets(secrets());
        draw.save(&input(), &store, NOWHERE);
        assert!(draw.saving);
        draw.discard(&store); // too late to discard
        assert!(wait(&mut draw, &store).created.is_none());
        assert!(!draw.saving && draw.active);
        assert_eq!(AoiDraw::new(&store).corners(), TRIANGLE);

        draw.tx
            .send(DrawEvent::Created(Err(ApiError::Transport(
                anyhow::anyhow!("x"),
            ))))
            .unwrap();
        draw.poll(&store);
        assert!(draw.message.contains("The outline is kept"));
    }

    #[test]
    fn a_created_aoi_ends_the_drawing() {
        let store = AppStore::open_in_memory().unwrap();
        let mut draw = drawing(&store, &TRIANGLE);
        draw.tx
            .send(DrawEvent::Secrets(Ok(AoiSecrets::default())))
            .unwrap();
        draw.poll(&store);
        assert!(draw.message.contains("on the web first"));
        draw.tx.send(DrawEvent::Secrets(Ok(secrets()))).unwrap();
        draw.poll(&store);
        assert!(draw.form_data().ready);
        let aoi = AoiListItem {
            id: "1".into(),
            name: "Bay".into(),
            collection: String::new(),
            outline: TRIANGLE.to_vec(),
        };
        draw.tx.send(DrawEvent::Created(Ok(aoi.clone()))).unwrap();
        assert_eq!(draw.poll(&store).created, Some(aoi));
        assert!(!draw.active && AoiDraw::new(&store).corners().is_empty());
        assert!(!draw.poll(&store).changed);
    }
}
