//! Picture hits in Text ▸ Search (feature `sidecar`, ADR 0003): when the AI helper can search
//! media by what it shows (`ai.search`), the tab asks it for the same query once typing settles and
//! lists the frames it finds after the spoken-word results, each row named "Picture match" with a
//! thumbnail of the frame, the source and the frame's time. A row opens like a spoken-word result:
//! a click, a double click or Enter (`ai.openSearchResult`, the Source monitor at that frame); the
//! document is not changed. Without a helper that can search, nothing here shows, and the tab is
//! the spoken-word search alone.
use craft::ui::contract::Props as _;
use craft::ui::list::{LeadColumn, ListRow, ThumbAspect, ThumbSize};
use egui::{Rect, pos2};
use filmcraft_engine::ai::search::{SearchResults, last_index, results};
use filmcraft_project::ItemId;
use filmcraft_time::{FrameRate, Tick, TimeDisplay, format_time};
use serde_json::{Value, json};

use crate::FilmcraftApp;

/// How many picture hits a query asks for.
const LIMIT: u64 = 20;
/// The longest query `ai.search` takes, in characters.
const MAX_QUERY_CHARS: usize = 200;
/// Thumbnail width asked of the frame server, in pixels.
const THUMB_WIDTH: u32 = 128;

/// What the tab last asked `ai.search`, so each query is sent once per project.
#[derive(Default)]
pub(super) struct Visual {
    /// The project generation, the trimmed query and the last finished indexing (its summary) of
    /// the last search sent: an index that finished since then is searched again.
    sent: Option<(u64, String, Option<String>)>,
    /// Why the last search could not start, for that generation and query.
    refused: Option<String>,
}

/// One picture hit as the list draws it.
pub(super) struct Row {
    item: ItemId,
    name: String,
    time: Tick,
    rate: FrameRate,
    stale: bool,
    texture: Option<egui::TextureId>,
}

/// Whether the helper can search pictures: otherwise the tab shows nothing of this.
fn available(app: &FilmcraftApp) -> bool {
    app.session.is_enabled("ai.search")
}

/// The engine's last answer when it is for `query` in the open project.
fn answer<'a>(app: &'a FilmcraftApp, query: &str) -> Option<&'a SearchResults> {
    let query = query.trim();
    results(&app.session).filter(|r| !query.is_empty() && r.query == query)
}

/// Ask for the picture hits of `query`, once per query, project and finished indexing, when the
/// helper can search.
/// Call it once the typed query has settled (the spoken-word search's own wait), so a search is not
/// sent for every key.
pub(super) fn send(app: &mut FilmcraftApp, query: &str) {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        return;
    }
    // an indexing job that finished since the last search changes the answer (a project that had no
    // index has one now): the same query is asked again
    let key = (app.session.project_generation, query.to_owned(), last_index(&app.session).map(Value::to_string));
    if app.media_search.visual.sent.as_ref() == Some(&key) || !available(app) {
        return;
    }
    app.media_search.visual.sent = Some(key);
    app.media_search.visual.refused = app.session.execute("ai.search", json!({"query": query, "limit": LIMIT})).err().map(|e| e.to_string());
}

/// Ask for another frame while a picture search runs: its answer lands in a later frame.
pub(super) fn repaint(app: &FilmcraftApp, ctx: &egui::Context, query: &str) {
    if answer(app, query).is_some_and(|r| r.pending) {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

/// The status lines for pictures, after the spoken-word ones: whether they are being searched,
/// how many were found, or why they were not searched. None without a helper that can search.
pub(super) fn status(app: &FilmcraftApp, query: &str) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || !available(app) {
        return Vec::new();
    }
    if trimmed.chars().count() > MAX_QUERY_CHARS {
        return vec![tlf!("Pictures are searched for queries of at most {count} characters.", count = MAX_QUERY_CHARS)];
    }
    let visual = &app.media_search.visual;
    let current = visual.sent.as_ref().is_some_and(|(g, q, _)| *g == app.session.project_generation && q == trimmed);
    if let Some(error) = visual.refused.as_ref().filter(|_| current) {
        return vec![tlf!("Pictures were not searched: {error}", error)];
    }
    let Some(r) = answer(app, query) else { return Vec::new() };
    if r.pending {
        return vec![tl!("Searching pictures…").to_string()];
    }
    if let Some(note) = &r.note {
        return vec![tlf!("Pictures were not searched: {note}", note)];
    }
    let count = shown(app, r).count();
    let mut lines = vec![if count == 1 {
        tlf!("1 picture match · {indexed} sources indexed", indexed = r.indexed)
    } else {
        tlf!("{count} picture matches · {indexed} sources indexed", count, indexed = r.indexed)
    }];
    if r.stale_items > 0 {
        lines.push(tlf!("{count} sources changed since they were indexed; their picture times may be off. Index the project again.", count = r.stale_items));
    }
    lines
}

/// The hits of `r` whose item is still in the project.
fn shown<'a>(app: &'a FilmcraftApp, r: &'a SearchResults) -> impl Iterator<Item = &'a filmcraft_engine::ai::search::SearchHit> + 'a {
    r.hits.iter().filter(|hit| app.session.project.item(hit.item).is_some())
}

/// The picture hits to list for `query`, with their thumbnails (asked for at low priority, so a row
/// shows its picture once it is decoded).
pub(super) fn rows(app: &mut FilmcraftApp, ctx: &egui::Context, query: &str) -> Vec<Row> {
    if !available(app) {
        return Vec::new();
    }
    let Some(r) = answer(app, query).filter(|r| !r.pending) else { return Vec::new() };
    let hits: Vec<_> = shown(app, r).map(|hit| (hit.item, hit.name.clone(), hit.time, hit.stale)).collect();
    hits.into_iter()
        .map(|(item, name, time, stale)| {
            let rate = app.session.project.item(item).map(|i| i.frame_rate()).unwrap_or_default();
            let texture = app.thumbnail(ctx, item, time, THUMB_WIDTH).map(|(texture, _)| texture);
            Row { item, name, time, rate, stale, texture }
        })
        .collect()
}

/// The list row of picture hit `index` (its automation key is `text.search.visual.<index>`).
pub(super) fn row(hit: &Row, index: usize, striped: bool) -> ListRow<'static> {
    let label = tl!("Picture match");
    let time = format_time(hit.time, hit.rate, false, TimeDisplay::Timecode, 48_000);
    let mut name = format!("{label} · {} · {time}", hit.name);
    let mut row = ListRow::new(label)
        .automation_key(format!("text.search.visual.{index}"))
        .striped(striped)
        // the frame's time, then the source it is in
        .lead_column(LeadColumn::new("00:00:00:00").time(time).text(hit.name.clone()));
    if let Some(texture) = hit.texture {
        row = row.thumb_aspect(ThumbSize::Small, ThumbAspect::new(16, 9), move |cx, rect| {
            cx.picture(texture, rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), 0.0)
        });
    } else {
        // the same slot while the frame decodes, so the row does not change height when it arrives
        row = row.thumb_aspect(ThumbSize::Small, ThumbAspect::new(16, 9), |_, _| {});
    }
    if hit.stale {
        let changed = tl!("Changed since indexed");
        name = format!("{name} · {changed}");
        row = row.trailing(changed);
    }
    row.accessible_name(name)
}

/// The command that opens picture hit `hit`.
pub(super) fn open(hit: &Row) -> (&'static str, Value) {
    ("ai.openSearchResult", json!({"item": hit.item.0, "time": hit.time.0}))
}
