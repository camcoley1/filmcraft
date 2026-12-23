//! Picture hits in Text ▸ Search (feature `sidecar`): with an AI helper that searches media by
//! what it shows, the tab lists the frames it finds after the spoken-word results, each named
//! "Picture match" with a thumbnail, the source and the time, and opens one in the Source monitor as
//! it opens a spoken-word result, by pointer or by keyboard. Without such a helper the tab is the
//! spoken-word search alone (the upstream tests in `media_search_ui` cover it, with the feature on
//! and off).
//!
//! Set `FILMCRAFT_UI_SNAPSHOT_DIR=<dir>` to also write `visual-search*.png`.

use std::path::PathBuf;
use std::time::Duration;

use crate::support::{Drive, Launch, builder, driver, save_snapshot, with_snapshots};
use egui_kittest::kittest::{By, NodeT, Queryable};
use filmcraft_engine::Session;
use filmcraft_project::ItemId;
use filmcraft_sidecar::Limits;
use filmcraft_sidecar::fake::{FakeHelper, ResultMode, Script};
use filmcraft_time::{TICKS_PER_SECOND, Tick, TimeDisplay, format_time};
use serde_json::{Value, json};

driver!(Driver);

/// A session with two one-second movies (a, b), a transcript on b that says "ocean", and a fake
/// helper with `features`: it answers an index job with both items and a search with a frame of b
/// at 0.75 s, then one of a at 0.25 s.
struct Fx {
    s: Session,
    helper: FakeHelper,
    a: ItemId,
    b: ItemId,
    _dir: PathBuf,
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("filmcraft-visual-search-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(name: &str, features: &[&str]) -> Fx {
    let dir = temp_dir(name);
    let files = [dir.join("a.mov"), dir.join("b.mov")];
    super::media_ui::make_movie(&files[0], filmcraft_media::DemoScene::Aurora, 160, 90, 24);
    super::media_ui::make_movie(&files[1], filmcraft_media::DemoScene::OceanSunset, 160, 90, 24);
    let mut s = Session::default();
    let r = s.execute("file.import", json!({"paths": [files[0].to_string_lossy(), files[1].to_string_lossy()]})).unwrap();
    let items: Vec<ItemId> = r["items"].as_array().unwrap().iter().map(|v| ItemId(v.as_u64().unwrap())).collect();
    let (a, b) = (items[0], items[1]);
    let words = json!([{"text":"Calm","start":0,"end":TICKS_PER_SECOND / 4},{"text":"ocean.","start":TICKS_PER_SECOND / 4,"end":TICKS_PER_SECOND / 2}]);
    s.execute("transcript.set", json!({"item": b.0, "transcript": {"words": words}})).unwrap();
    s.ai.cache_root = Some(dir.join("cache"));
    s.ai.media_root = Some(dir.join("media"));
    s.ai.token = Some("test".into());
    s.ai.limits = Limits { poll_interval: Duration::from_millis(5), max_poll_failures: 3, io_timeout: Duration::from_secs(2), ..Default::default() };
    let times = serde_json::to_vec(&json!({"times": [0.25, 0.75]})).unwrap();
    let files = (0..2).flat_map(|k| [(format!("idx_{k}.f16"), vec![0u8; 2 * 1024]), (format!("idx_{k}.json"), times.clone())]).collect();
    let meta = json!({
        "items": [
            {"index": 0, "id": a.0, "frames": 2, "duration": 1.0, "f16": "idx_0.f16", "times": "idx_0.json"},
            {"index": 1, "id": b.0, "frames": 2, "duration": 1.0, "f16": "idx_1.f16", "times": "idx_1.json"},
        ],
        "failed": [],
        "hits": [{"id": b.0, "time": 0.75, "score": 0.31}, {"id": a.0, "time": 0.25, "score": 0.27}],
    });
    let script =
        Script { features: features.iter().map(|f| f.to_string()).collect(), steps: 1, result: ResultMode::Files { files, meta }, ..Default::default() };
    let helper = FakeHelper::start(script).unwrap();
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    Fx { s, helper, a, b, _dir: dir }
}

impl Driver {
    /// The window on `s` with the Text panel's Search tab shown.
    fn search_tab(s: Session) -> Self {
        let mut d = Self::open(s, with_snapshots(builder()));
        d.ok("ui.set", json!({"workspace":"Captions and Graphics"}));
        d.app().ui.text_tab = "Search".into();
        d.frames(3);
        d
    }

    fn query(&mut self, text: &str) {
        self.ok("ui.click", json!({"id":"text.search.query"}));
        self.ok("ui.type", json!({"text": text}));
    }

    /// Whether a polite live region holds a node whose name contains `text`.
    fn announced(&self, text: &str) -> bool {
        let live = By::new().predicate(|n| n.live() == egui::accesskit::Live::Polite);
        self.harness.query_all(live).any(|region| {
            let mut stack = vec![region];
            while let Some(node) = stack.pop() {
                if node.accesskit_node().label().is_some_and(|label| label.contains(text)) {
                    return true;
                }
                stack.extend(node.children());
            }
            false
        })
    }

    /// The names of the accessibility nodes whose name contains `text`.
    fn names_with(&self, text: &str) -> Vec<String> {
        self.harness.query_all(By::new().label_contains(text)).filter_map(|n| n.accesskit_node().label()).collect()
    }
}

fn timecode(s: &Session, item: ItemId, seconds: f64) -> String {
    let rate = filmcraft_engine::clip_ops::source_view(s, item).unwrap().rate;
    format_time(Tick::from_seconds_f64(seconds), rate, false, TimeDisplay::Timecode, 48_000)
}

fn press(d: &mut Driver, key: egui::Key) {
    for pressed in [true, false] {
        d.harness.event(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE });
        d.harness.step();
    }
    d.frames(2);
}

/// Whether the painted frame holds a picture drawn from `texture`.
fn paints_texture(d: &Driver, texture: egui::TextureId) -> bool {
    fn walk(shape: &egui::Shape, texture: egui::TextureId) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, texture)),
            egui::Shape::Mesh(mesh) => mesh.texture_id == texture,
            egui::Shape::Rect(rect) => rect.fill_texture_id() == texture,
            _ => false,
        }
    }
    d.harness.output().shapes.iter().any(|clipped| walk(&clipped.shape, texture))
}

#[test]
fn picture_hits_follow_the_spoken_ones_labelled_with_a_thumbnail_and_open_in_the_source_monitor() {
    let mut f = fixture("open", &["searchIndex", "search"]);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let (a, b) = (f.a, f.b);
    let mut d = Driver::search_tab(f.s);
    d.query("ocean");
    d.wait_until("the spoken and the picture results", |d| d.ids("text.search.result.").len() == 1 && d.ids("text.search.visual.").len() == 2);
    // the picture search got the query once the typing settled, not once per key
    let searches: Vec<_> = f.helper.started().into_iter().filter(|j| j.kind == "search").collect();
    assert_eq!(searches.len(), 1, "one search for the settled query");
    assert_eq!(searches[0].params["query"], "ocean");
    // spoken-word results first, the picture hits after them, best first
    let spoken = d.expect_rect("text.search.result.0");
    let (first, second) = (d.expect_rect("text.search.visual.0"), d.expect_rect("text.search.visual.1"));
    assert!(spoken[1] < first[1] && first[1] < second[1], "spoken {spoken:?}, then pictures {first:?} {second:?}");
    // each picture row is named by its label, then its source and the frame's time
    let session = &d.app().session;
    let (b_name, b_time) = (session.project.item(b).unwrap().name.clone(), timecode(session, b, 0.75));
    let a_name = session.project.item(a).unwrap().name.clone();
    let names = d.names_with("Picture match");
    assert!(names.iter().any(|n| n.starts_with("Picture match") && n.contains(&b_name) && n.contains(&b_time)), "{names:?}");
    assert!(names.iter().any(|n| n.contains(&a_name)), "{names:?}");
    assert!(!d.names_with(&b_time).is_empty(), "the frame's time is shown");
    // the counts are announced beside the spoken-word count, though focus stays in the field
    assert!(d.announced("1 result ·"), "the spoken-word count is still there");
    assert!(d.announced("2 picture matches"), "the picture count is in the live region");
    // the rows show their frames once they are decoded
    d.wait_until("the thumbnails", |d| {
        let ctx = d.harness.ctx.clone();
        let texture = d.app().thumbnail(&ctx, b, Tick::from_seconds_f64(0.75), 128).map(|(t, _)| t);
        texture.is_some_and(|t| paints_texture(d, t))
    });
    save_snapshot(&mut d, 2, "visual-search.png");
    // a click on a picture hit opens its source at that frame and leaves the document alone
    let project = d.app().session.project.clone();
    d.ok("ui.click", json!({"id":"text.search.visual.0"}));
    let s = &d.app().session;
    assert_eq!(s.state.source_item, Some(b));
    let rate = filmcraft_engine::clip_ops::source_view(s, b).unwrap().rate;
    assert_eq!(s.state.source_playhead, rate.snap(Tick::from_seconds_f64(0.75)));
    assert!(std::sync::Arc::ptr_eq(&project, &s.project), "opening a picture hit leaves the project as it was");
    save_snapshot(&mut d, 2, "visual-search-source.png");
}

#[test]
fn the_keyboard_reaches_a_picture_hit_after_the_spoken_ones_and_enter_opens_it() {
    let mut f = fixture("keys", &["searchIndex", "search"]);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let a = f.a;
    let mut d = Driver::search_tab(f.s);
    d.query("ocean");
    d.wait_until("the picture results", |d| d.ids("text.search.visual.").len() == 2);
    // Tab from the query field enters the results; arrows move through them without opening any
    press(&mut d, egui::Key::Tab);
    for _ in 0..4 {
        press(&mut d, egui::Key::ArrowDown);
    }
    assert_eq!(d.app().session.state.source_item, None, "moving through the results opens none of them");
    let last = d.expect_rect("text.search.visual.1");
    let focused = d.harness.query_all(By::new().predicate(|n| n.is_focused())).filter_map(|n| n.accesskit_node().bounding_box()).collect::<Vec<_>>();
    assert!(focused.iter().any(|b| b.y0 < last[1] + last[3] && b.y1 > last[1]), "keyboard focus is on the last picture hit: {focused:?} vs {last:?}");
    press(&mut d, egui::Key::Enter);
    let s = &d.app().session;
    assert_eq!(s.state.source_item, Some(a), "Enter opens the focused picture hit");
    let rate = filmcraft_engine::clip_ops::source_view(s, a).unwrap().rate;
    assert_eq!(s.state.source_playhead, rate.snap(Tick::from_seconds_f64(0.25)));
}

#[test]
fn a_project_without_an_index_says_why_pictures_were_not_searched() {
    let f = fixture("no-index", &["searchIndex", "search"]);
    let mut d = Driver::search_tab(f.s);
    d.query("ocean");
    d.wait_until("the spoken result and the picture note", |d| d.ids("text.search.result.").len() == 1 && d.announced("Pictures were not searched"));
    assert!(d.ids("text.search.visual.").is_empty());
    assert!(f.helper.started().iter().all(|j| j.kind != "search"), "nothing to search: the helper is not asked");
}

#[test]
fn an_index_made_after_the_query_is_searched_without_typing_it_again() {
    // R4: the query was sent once per project, so after "no search index yet" the tab kept saying
    // so when the index was then made, until the query was typed again
    let f = fixture("index-later", &["searchIndex", "search"]);
    let mut d = Driver::search_tab(f.s);
    d.query("ocean");
    d.wait_until("the note that there is no index", |d| d.announced("Pictures were not searched"));
    assert!(d.ids("text.search.visual.").is_empty());
    d.app().session.execute("ai.indexProject", json!({"wait": true})).unwrap();
    d.wait_until("the picture results of the new index", |d| d.ids("text.search.visual.").len() == 2);
    assert!(!d.announced("Pictures were not searched"), "the old note is gone");
    let searches = f.helper.started().into_iter().filter(|j| j.kind == "search").count();
    assert_eq!(searches, 1, "asked once more, after the index was made");
    d.frames(10);
    assert_eq!(f.helper.started().into_iter().filter(|j| j.kind == "search").count(), 1, "and not again on every frame");
}

#[test]
fn a_query_the_spoken_word_search_refuses_lists_no_pictures_either() {
    let mut f = fixture("refused", &["searchIndex", "search"]);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let mut d = Driver::search_tab(f.s);
    // one word over the spoken-word search's limit, and short enough for the picture search
    d.query(&vec!["ocean"; filmcraft_engine::transcript_search::MAX_QUERY_WORDS + 1].join(" "));
    d.wait_until("the refusal", |d| d.announced("Use at most"));
    d.frames(10);
    assert!(d.ids("text.search.visual.").is_empty(), "no picture rows under a refused query");
    assert!(!d.announced("icture"), "no picture count under a refused query");
}

#[test]
fn without_a_helper_that_searches_pictures_the_tab_is_the_spoken_word_search_alone() {
    // a helper without `search`, then no helper at all: no picture line, row or request
    let f = fixture("no-search", &["searchIndex"]);
    let mut d = Driver::search_tab(f.s);
    d.query("ocean");
    d.wait_until("the spoken result", |d| d.ids("text.search.result.").len() == 1);
    d.frames(10);
    assert!(d.ids("text.search.visual.").is_empty());
    assert!(!d.announced("icture"), "no word about pictures");
    assert!(d.announced("1 result ·"));
    assert!(f.helper.started().is_empty(), "the helper is never asked");
    let words: Value = json!([{"text":"ocean","start":0,"end":TICKS_PER_SECOND / 2}]);
    let mut s = crate::support::demo_session();
    let item = s.active_sequence().unwrap().audio_tracks[0].items[0].item;
    s.execute("transcript.set", json!({"item": item.0, "transcript": {"words": words}})).unwrap();
    let mut d = Driver::search_tab(s);
    d.query("ocean");
    d.wait_until("the spoken result", |d| d.ids("text.search.result.").len() == 1);
    d.frames(10);
    assert!(d.ids("text.search.visual.").is_empty());
    assert!(!d.announced("icture"), "no word about pictures");
}
