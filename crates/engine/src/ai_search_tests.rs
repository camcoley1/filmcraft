//! `ai.indexProject`, `ai.search`, `ai.searchResults` and `ai.openSearchResult` against the scripted fake helper: the
//! index on disk, incremental indexing, stale entries, visual hits, cancel, a replaced project,
//! damaged indexes and helper results, and the disabled states. Ported from fork main's
//! `ai_search_tests.rs` (visual search only: spoken words are `transcript.search`'s).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use filmcraft_media::DemoScene;
use filmcraft_project::{ItemId, ItemKind, MediaRef, Transcript, Word};
use filmcraft_sidecar::Limits;
use filmcraft_sidecar::fake::{FakeHelper, ResultMode, Script};
use filmcraft_time::{TICKS_PER_SECOND, Tick};
use serde_json::{Value, json};

use crate::Session;
use crate::media_test_util::{make_movie, tmp_dir};

struct Fx {
    s: Session,
    helper: FakeHelper,
    a: ItemId,
    b: ItemId,
    files: [PathBuf; 2],
    dir: PathBuf,
}

fn word(t: &str, start: f64) -> Word {
    Word::new(t, Tick((start * TICKS_PER_SECOND as f64) as i64), Tick(((start + 0.4) * TICKS_PER_SECOND as f64) as i64))
}

/// The two files the fake writes per indexed input: `frames` embeddings and their times.
fn pair(k: usize, frames: usize) -> [(String, Vec<u8>); 2] {
    let times: Vec<f64> = (0..frames).map(|i| 0.25 + 0.5 * i as f64).collect();
    [(format!("idx_{k}.f16"), vec![0u8; frames * 1024]), (format!("idx_{k}.json"), serde_json::to_vec(&json!({"times": times})).unwrap())]
}

/// A canned helper: it answers an index job with two indexed items and a search with `hits`.
fn script(hits: Value, steps: u32) -> Script {
    let meta = json!({
        "items": [
            {"index": 0, "id": 0, "frames": 2, "duration": 1.0, "f16": "idx_0.f16", "times": "idx_0.json"},
            {"index": 1, "id": 0, "frames": 2, "duration": 1.0, "f16": "idx_1.f16", "times": "idx_1.json"},
        ],
        "failed": [],
        "hits": hits,
    });
    let files = (0..2).flat_map(|k| pair(k, 2)).collect();
    Script { features: vec!["searchIndex".into(), "search".into()], steps, result: ResultMode::Files { files, meta }, ..Default::default() }
}

/// Two small movies (items a and b, one second each), a transcript on b, a connected fake helper.
fn fixture(name: &str, hits_for: impl Fn(ItemId, ItemId) -> Value, steps: u32) -> Fx {
    fixture_with(name, hits_for, steps, &|_, _| {})
}

/// [`fixture`] whose canned result is changed by `tweak` (its meta and files) once the item ids are known.
fn fixture_with(name: &str, hits_for: impl Fn(ItemId, ItemId) -> Value, steps: u32, tweak: &dyn Fn(&mut Value, &mut Vec<(String, Vec<u8>)>)) -> Fx {
    let dir = tmp_dir(name);
    let files = [dir.join("a.mp4"), dir.join("b.mp4")];
    make_movie(&files[0], DemoScene::Aurora, 160, 90, 24);
    make_movie(&files[1], DemoScene::CityNight, 160, 90, 24);
    let mut s = Session::default();
    let r = s.execute("file.import", json!({"paths": [files[0].to_string_lossy(), files[1].to_string_lossy()]})).unwrap();
    let items: Vec<ItemId> = r["items"].as_array().unwrap().iter().map(|v| ItemId(v.as_u64().unwrap())).collect();
    let (a, b) = (items[0], items[1]);
    let mut p = (*s.project).clone();
    let t = Transcript { words: vec![word("Hello,", 0.1), word("Ocean", 0.3), word("waves.", 0.55)], ..Default::default() };
    p.transcripts.insert(b, std::sync::Arc::new(t));
    s.project = std::sync::Arc::new(p);
    s.ai.cache_root = Some(dir.join("cache"));
    s.ai.media_root = Some(dir.join("media"));
    s.ai.token = Some("test".into());
    s.ai.limits = Limits { poll_interval: Duration::from_millis(5), max_poll_failures: 3, io_timeout: Duration::from_secs(2), ..Default::default() };
    // the canned index meta names item ids; the ids are known only now: rewrite the script's ids
    let mut sc = script(hits_for(a, b), steps);
    if let ResultMode::Files { meta, files } = &mut sc.result {
        meta["items"][0]["id"] = json!(a.0);
        meta["items"][1]["id"] = json!(b.0);
        tweak(meta, files);
    }
    let helper = FakeHelper::start(sc).unwrap();
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    Fx { s, helper, a, b, files, dir }
}

/// b's best frame at 0.75 s, a's at 0.25 s, and a hit of an item that is not in the project.
fn visual(a: ItemId, b: ItemId) -> Value {
    json!([{"id": b.0, "time": 0.75, "score": 0.31}, {"id": a.0, "time": 0.25, "score": 0.27}, {"id": 999_999, "time": 0.5, "score": 0.3}])
}

fn index_dir(f: &Fx) -> PathBuf {
    let pid = f.s.project.id.clone();
    f.dir.join("cache").join("AI Index").join(pid)
}

fn index_json(f: &Fx) -> Value {
    serde_json::from_slice(&std::fs::read(index_dir(f).join("index.json")).unwrap()).unwrap()
}

fn name_of(s: &Session, item: ItemId) -> String {
    s.project.item(item).unwrap().name.clone()
}

fn hits(r: &Value) -> Vec<Value> {
    r["hits"].as_array().unwrap().clone()
}

fn wait_idle(f: &mut Fx) {
    let t0 = std::time::Instant::now();
    while !f.s.ai.search.is_idle() {
        crate::ai::poll(&mut f.s);
        assert!(t0.elapsed() < Duration::from_secs(20), "jobs did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Wait (bounded) until the helper has been asked for a job.
fn wait_started(helper: &FakeHelper) {
    let t0 = std::time::Instant::now();
    while helper.started().is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(10), "the job never reached the helper");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_job(f: &mut Fx, id: u64) -> Result<filmcraft_export::Report, String> {
    let t0 = std::time::Instant::now();
    loop {
        // a headless host finishes it through the next command
        f.s.execute("jobs.list", json!({})).unwrap();
        if let Some(r) = f.s.jobs.iter().find(|j| j.id == id).and_then(|j| j.result.lock().unwrap().clone()) {
            return r;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "job {id} did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn set_duration(f: &mut Fx, item: ItemId, d: Tick) {
    let mut p = (*f.s.project).clone();
    if let Some(ItemKind::Media(m)) = p.item_mut(item).map(|i| &mut i.kind) {
        m.info.duration = d;
    }
    f.s.project = std::sync::Arc::new(p);
}

fn duration_of(f: &Fx, item: ItemId) -> Tick {
    f.s.project.item(item).and_then(|i| if let ItemKind::Media(m) = &i.kind { Some(m.info.duration) } else { None }).unwrap()
}

fn snapshot(s: &Session) -> (String, u64, usize) {
    (serde_json::to_string(&*s.project).unwrap(), s.revision, s.history.undo.len() + s.history.redo.len())
}

#[test]
fn indexing_writes_the_index_beside_the_cache_and_is_incremental() {
    let mut f = fixture("idx", visual, 1);
    let r = f.s.execute("ai.indexProject", json!({"wait": true, "intervalSeconds": 1.5})).unwrap();
    assert_eq!(r["finished"], true, "{r}");
    assert_eq!((r["remaining"].as_u64(), r["indexed"].as_u64(), r["new"].as_u64()), (Some(0), Some(2), Some(2)), "{r}");
    let req = &f.helper.started()[0];
    assert_eq!(req.kind, "searchIndex");
    assert_eq!(req.inputs.len(), 2);
    assert_eq!(req.params["intervalSeconds"], 1.5);
    assert_eq!(req.params["ids"].as_array().unwrap().len(), 2);
    // outside the pruned AI job folders, per project
    let dir = index_dir(&f);
    assert!(dir.starts_with(f.dir.join("cache").join("AI Index")));
    let doc = index_json(&f);
    assert_eq!(doc["version"], 1);
    let ids: Vec<u64> = doc["items"].as_array().unwrap().iter().map(|e| e["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [f.a.0, f.b.0]);
    for it in [f.a, f.b] {
        assert_eq!(std::fs::metadata(dir.join(format!("i_{}_1.f16", it.0))).unwrap().len(), 2048);
        assert!(dir.join(format!("i_{}_1.json", it.0)).is_file());
    }
    // the job folder in the AI cache is gone; the job's report names the index
    let ai = f.dir.join("cache").join("AI").join(&f.s.project.id);
    assert_eq!(std::fs::read_dir(&ai).unwrap().count(), 0, "nothing is kept in the job cache");
    let job = f.s.jobs.iter().find(|j| j.id == r["job"].as_u64().unwrap()).unwrap().to_json();
    assert_eq!(job["result"]["path"], dir.to_string_lossy().as_ref(), "{job}");
    // nothing changed: no job
    let again = f.s.execute("ai.indexProject", json!({"wait": true, "intervalSeconds": 1.5})).unwrap();
    assert_eq!(again["upToDate"], true, "{again}");
    assert_eq!(f.helper.started().len(), 1);
    // one file changes: only it is embedded again
    std::fs::write(&f.files[1], b"x").unwrap();
    // the file is no longer a movie, but its fingerprint changed: the item is sent again
    let d = duration_of(&f, f.b);
    {
        let it = f.b;
        set_duration(&mut f, it, Tick(d.0 + 1));
    }
    f.s.execute("ai.indexProject", json!({"wait": true, "intervalSeconds": 1.5})).unwrap();
    let started = f.helper.started();
    assert_eq!(started.len(), 2);
    assert_eq!(started[1].inputs, [f.files[1].to_string_lossy().to_string()]);
}

#[test]
fn indexing_and_searching_leave_the_project_and_its_history_alone() {
    let mut f = fixture("readonly", visual, 1);
    // the first index gives the project its id (no undo step); after that nothing changes it
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let before = snapshot(&f.s);
    f.s.execute("ai.indexProject", json!({"wait": true, "intervalSeconds": 3})).unwrap();
    f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    f.s.execute("ai.searchResults", json!({})).unwrap();
    assert_eq!(snapshot(&f.s), before);
}

#[test]
fn at_most_sixty_items_go_in_one_job() {
    let mut f = fixture("idx-many", visual, 1);
    // 62 more items on the same file
    let mut p = (*f.s.project).clone();
    let Some(ItemKind::Media(m)) = p.item(f.a).map(|i| i.kind.clone()) else { panic!() };
    for k in 0..62 {
        p.add_item(&format!("copy {k}"), filmcraft_project::Label::Iris, ItemKind::Media(m.clone()), None);
    }
    f.s.project = std::sync::Arc::new(p);
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    // 60 sent: the fake answers for two, the other 58 and the 4 not sent are left for the next run
    assert_eq!(r["remaining"], 62, "{r}");
    assert_eq!(f.helper.started()[0].inputs.len(), 60);
    let job = f.s.jobs.iter().find(|j| j.id == r["job"].as_u64().unwrap()).unwrap().to_json();
    let warnings = job["result"]["warnings"].to_string();
    assert!(warnings.contains("not indexed yet"), "a partial index says so: {job}");
}

#[test]
fn search_finds_the_right_item_and_time_best_first_and_marks_stale_media() {
    let mut f = fixture("search", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "  OCEAN  ", "wait": true})).unwrap();
    assert_eq!(r["pending"], false, "{r}");
    let h = hits(&r);
    // the visual hits of items that exist (999999 is not in the project), best first
    assert_eq!(h.len(), 2, "{r}");
    assert_eq!((h[0]["kind"].as_str(), h[0]["item"].as_u64()), (Some("visual"), Some(f.b.0)));
    assert_eq!(h[0]["name"], name_of(&f.s, f.b));
    assert!((h[0]["seconds"].as_f64().unwrap() - 0.75).abs() < 1e-6);
    assert_eq!(h[0]["time"].as_i64(), Some(Tick::from_seconds_f64(0.75).0), "media time in ticks");
    assert_eq!(h[1]["item"].as_u64(), Some(f.a.0));
    assert!((h[1]["seconds"].as_f64().unwrap() - 0.25).abs() < 1e-6);
    assert!(h[0]["score"].as_f64() > h[1]["score"].as_f64());
    assert!(h.iter().all(|h| h["stale"] == false));
    assert_eq!((r["indexed"].as_u64(), r["dropped"].as_u64()), (Some(2), Some(1)), "{r}");
    let req = &f.helper.started()[1];
    assert_eq!(req.kind, "search");
    assert_eq!(req.params["query"], "OCEAN");
    assert_eq!(req.params["index"], index_dir(&f).to_string_lossy().as_ref());
    // the same answer is kept for the open project
    let kept = f.s.execute("ai.searchResults", json!({})).unwrap();
    assert_eq!(hits(&kept), h);
    assert_eq!(kept["lastIndex"]["indexed"], 2, "{kept}");
    // a hit's media changes after it was indexed: the hit is marked stale
    let d = duration_of(&f, f.a);
    {
        let it = f.a;
        set_duration(&mut f, it, Tick(d.0 + 7));
    }
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(r["staleItems"], 1, "{r}");
    let stale: Vec<bool> = hits(&r).iter().map(|h| h["stale"].as_bool().unwrap()).collect();
    assert_eq!(stale, [false, true]);
    // indexing again embeds only the changed item, and its hits are no longer stale
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!(f.helper.started().last().unwrap().inputs, [f.files[0].to_string_lossy().to_string()]);
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(r["staleItems"], 0, "{r}");
    // limit
    let r = f.s.execute("ai.search", json!({"query": "ocean", "limit": 1, "wait": true})).unwrap();
    assert_eq!(hits(&r).len(), 1);
}

#[test]
fn a_hit_whose_item_now_plays_another_file_is_left_out() {
    // R4: item ids come back after an undo (undo an import, import another file: same id), so an
    // index entry can name an item that now plays a different file. Its hits are about the old
    // file: they would open the wrong clip, so they are left out, not shown as merely stale.
    let mut f = fixture("other-file", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let other = f.dir.join("c.mp4");
    make_movie(&other, DemoScene::Aurora, 160, 90, 24);
    let mut p = (*f.s.project).clone();
    if let Some(ItemKind::Media(m)) = p.item_mut(f.a).map(|i| &mut i.kind) {
        m.media = MediaRef::File { path: other.to_string_lossy().to_string() };
    }
    f.s.project = std::sync::Arc::new(p);
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    let h = hits(&r);
    assert!(h.iter().all(|h| h["item"] != f.a.0), "no hit names the item that plays another file now: {r}");
    assert!(h.iter().any(|h| h["item"] == f.b.0 && h["stale"] == false), "{r}");
    // the file the item plays changed: indexing again embeds it, and its hits come back
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!(f.helper.started().last().unwrap().inputs, [other.to_string_lossy().to_string()]);
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(hits(&r).iter().any(|h| h["item"] == f.a.0 && h["stale"] == false), "{r}");
}

#[test]
fn deleted_media_files_mark_their_hits_stale_and_are_not_sent_again() {
    let mut f = fixture("deleted-file", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    std::fs::remove_file(&f.files[0]).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    let a_hit = hits(&r).into_iter().find(|h| h["item"] == f.a.0).unwrap();
    assert_eq!(a_hit["stale"], true, "{r}");
    assert_eq!(r["staleItems"], 1);
    // indexing again has nothing to send (the file is not there) and keeps the entry for when it is back
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!(f.helper.started().iter().filter(|q| q.kind == "searchIndex").count(), 1, "{r}");
    let ids: Vec<u64> = index_json(&f)["items"].as_array().unwrap().iter().map(|e| e["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [f.a.0, f.b.0]);
}

#[test]
fn spoken_words_are_left_to_transcript_search() {
    // the fork's search also matched transcript words; upstream's transcript.search does that now
    let mut f = fixture("spoken", |_, _| json!([]), 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "Ocean WAVES!", "wait": true})).unwrap();
    assert!(hits(&r).is_empty(), "no transcript hits from the visual search: {r}");
    let t = f.s.execute("transcript.search", json!({"scope": "project", "query": "ocean waves"})).unwrap();
    assert_eq!(t["matches"].as_array().unwrap().len(), 1, "{t}");
    assert_eq!(t["matches"][0]["item"], f.b.0);
}

#[test]
fn a_project_without_an_index_says_so() {
    let mut f = fixture("noindex", visual, 1);
    // an id but no index folder
    crate::ai::ensure_project_id(&mut f.s);
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(hits(&r).is_empty());
    assert!(r["note"].as_str().unwrap().contains("ai.indexProject"), "{r}");
    assert!(f.helper.started().is_empty(), "no search job without an index");
    assert!(!index_dir(&f).exists(), "a search makes no index folder");
}

#[test]
fn cancelling_an_index_keeps_the_old_index_and_leaves_nothing_pending() {
    let mut f = fixture("cancel", visual, 100_000);
    let r = f.s.execute("ai.indexProject", json!({})).unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_started(&f.helper);
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    let t0 = std::time::Instant::now();
    loop {
        crate::ai::poll(&mut f.s);
        if f.s.jobs.iter().find(|j| j.id == id).is_none_or(|j| j.progress.finished.load(Ordering::Relaxed)) {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    let err = f.s.jobs.iter().find(|j| j.id == id).unwrap().result.lock().unwrap().clone().unwrap().unwrap_err();
    assert_eq!(err, "stopped");
    assert_eq!(f.helper.cancelled().len(), 1);
    assert!(!index_dir(&f).join("index.json").exists(), "nothing was written");
    assert!(f.s.ai.search.is_idle());
    let ai = f.dir.join("cache").join("AI").join(&f.s.project.id);
    assert_eq!(std::fs::read_dir(&ai).unwrap().count(), 0, "the job folder went");
}

#[test]
fn a_cancel_that_reaches_a_finished_search_first_wins() {
    let mut f = fixture("cancel-ready", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    f.s.ai.background = true;
    let r = f.s.execute("ai.search", json!({"query": "ocean"})).unwrap();
    let id = r["job"].as_u64().unwrap();
    // the answer is ready on the job's thread, not yet taken in
    let t0 = std::time::Instant::now();
    while f.s.ai.search.pending.iter().all(|p| p.outcome.lock().unwrap().is_none()) {
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    let err = wait_job(&mut f, id).unwrap_err();
    assert!(err.contains("not used"), "{err}");
    let r = f.s.execute("ai.searchResults", json!({})).unwrap();
    assert!(hits(&r).is_empty() && r["pending"] == false, "{r}");
}

#[test]
fn replacing_the_project_during_indexing_stops_the_job_and_writes_nothing() {
    let mut f = fixture("replaced", visual, 100_000);
    let r = f.s.execute("ai.indexProject", json!({})).unwrap();
    let id = r["job"].as_u64().unwrap();
    let dir = index_dir(&f);
    wait_started(&f.helper);
    f.s.execute("file.newProject", json!({"force": true})).unwrap();
    let err = wait_job(&mut f, id).unwrap_err();
    assert_eq!(err, "stopped");
    assert_eq!(f.helper.cancelled().len(), 1, "the helper was told to stop");
    assert!(!dir.join("index.json").exists(), "nothing was written for the old project");
    assert!(f.s.ai.search.is_idle());
    let st = f.s.execute("ai.searchResults", json!({})).unwrap();
    assert_eq!((st["indexing"].as_bool(), st["lastIndex"].is_null()), (Some(false), true), "{st}");
}

#[test]
fn deleted_items_are_removed_from_the_index() {
    let mut f = fixture("gone", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let dir = index_dir(&f);
    assert!(dir.join(format!("i_{}_1.f16", f.a.0)).exists());
    let mut p = (*f.s.project).clone();
    p.items.remove(&f.a);
    f.s.project = std::sync::Arc::new(p);
    // a search before indexing again leaves the deleted item out
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(hits(&r).iter().all(|h| h["item"] != f.a.0), "{r}");
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!(r["upToDate"], true, "{r}");
    let ids: Vec<u64> = index_json(&f)["items"].as_array().unwrap().iter().map(|e| e["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [f.b.0]);
    // and so are their files, in the same run
    assert!(!dir.join(format!("i_{}_1.f16", f.a.0)).exists() && !dir.join(format!("i_{}_1.json", f.a.0)).exists());
    assert!(dir.join(format!("i_{}_1.f16", f.b.0)).exists());
}

#[test]
fn disabled_states_and_parameters() {
    let reason = |s: &Session, id: &str| (crate::find_command(id).unwrap().enabled)(s).unwrap_err();
    let mut s = Session::default();
    s.ai.port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let _ = s.execute("ai.status", json!({}));
    assert_eq!(reason(&s, "ai.indexProject"), crate::ai::NOT_CONNECTED);
    assert_eq!(reason(&s, "ai.search"), crate::ai::NOT_CONNECTED);
    // the last answer can always be read
    assert!(s.is_enabled("ai.searchResults"));
    // a helper without the models
    let mut f = fixture("states", visual, 1);
    let other = FakeHelper::start(Script { features: vec!["echo".into()], ..Default::default() }).unwrap();
    f.s.execute("ai.connect", json!({"port": other.port()})).unwrap();
    assert!(reason(&f.s, "ai.indexProject").contains("does not provide `searchIndex`"));
    assert!(reason(&f.s, "ai.search").contains("does not provide `search`"));
    f.s.execute("ai.connect", json!({"port": f.helper.port()})).unwrap();
    assert!(f.s.is_enabled("ai.search") && f.s.is_enabled("ai.indexProject"));
    // an empty project has nothing to index
    let mut empty = Session::default();
    empty.execute("ai.connect", json!({"port": f.helper.port()})).unwrap();
    assert_eq!(reason(&empty, "ai.indexProject"), "the project has no video or image files to index");
    for bad in [
        json!({}),
        json!({"query": "   "}),
        json!({"query": 7}),
        json!({"query": "x".repeat(201)}),
        json!({"query": "a", "limit": 0}),
        json!({"query": "a", "limit": 101}),
        json!({"query": "a", "limit": -1}),
        json!({"query": "a", "limit": "ten"}),
    ] {
        assert!(f.s.execute("ai.search", bad.clone()).is_err(), "{bad}");
    }
    for bad in [
        json!({"intervalSeconds": 0.1}),
        json!({"intervalSeconds": 61}),
        json!({"intervalSeconds": "x"}),
        json!({"maxFrames": 0}),
        json!({"maxFrames": 5001}),
        json!({"maxFrames": -3}),
        json!({"items": "all"}),
        json!({"items": [-1]}),
        json!({"items": [999_999]}),
    ] {
        assert!(f.s.execute("ai.indexProject", bad.clone()).is_err(), "{bad}");
    }
    assert!(f.helper.started().is_empty());
    assert!(f.s.project.id.is_empty() || crate::ai::is_uuid(&f.s.project.id), "refused calls give no id");
    let _ = MediaRef::File { path: String::new() };
}

#[test]
fn a_feature_the_helper_turned_off_is_refused_with_its_reason() {
    let mut f = fixture("off", visual, 1);
    let states = json!({
        "searchIndex": {"state": "unavailable", "reason": "clip_vit_b32_visual.onnx is not installed; run tools/convert_clip.sh"},
        "search": {"state": "unavailable", "reason": "clip_vit_b32_text.onnx is not installed; run tools/convert_clip.sh"},
    });
    let off = FakeHelper::start(Script { features: vec!["echo".into()], states, ..script(visual(f.a, f.b), 1) }).unwrap();
    f.s.execute("ai.connect", json!({"port": off.port()})).unwrap();
    let before = snapshot(&f.s);
    for (id, params) in [("ai.indexProject", json!({"wait": true})), ("ai.search", json!({"query": "ocean", "wait": true}))] {
        let why = (crate::find_command(id).unwrap().enabled)(&f.s).unwrap_err();
        assert!(why.contains("is unavailable in the AI helper") && why.contains("convert_clip"), "{id}: {why}");
        let e = f.s.execute(id, params).unwrap_err().to_string();
        assert!(e.contains("convert_clip"), "{id}: {e}");
    }
    assert!(off.started().is_empty(), "the helper was never asked");
    assert_eq!(snapshot(&f.s), before, "and the project did not get an id");
    assert!(!f.dir.join("cache").join("AI Index").exists());
}

#[test]
fn in_the_app_the_visual_hits_arrive_later() {
    let mut f = fixture("background", visual, 2);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    f.s.ai.background = true;
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(r["pending"], true, "wait is ignored: {r}");
    assert!(hits(&r).is_empty());
    let t0 = std::time::Instant::now();
    while crate::ai::search::results(&f.s).unwrap().pending {
        crate::ai::poll(&mut f.s);
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(crate::ai::search::results(&f.s).unwrap().hits.len(), 2);
}

#[test]
fn a_headless_host_indexes_in_the_background_and_sees_it_finish() {
    let mut f = fixture("headless", visual, 3);
    let r = f.s.execute("ai.indexProject", json!({})).unwrap();
    assert_eq!(r["background"], true, "{r}");
    let id = r["job"].as_u64().unwrap();
    let st = f.s.execute("ai.searchResults", json!({})).unwrap();
    assert_eq!(st["indexing"], true, "{st}");
    let report = wait_job(&mut f, id).unwrap();
    assert!(report.frames >= 4 && report.warnings.is_empty(), "{report:?}");
    let st = f.s.execute("ai.searchResults", json!({})).unwrap();
    assert_eq!((st["indexing"].as_bool(), st["lastIndex"]["indexed"].as_u64()), (Some(false), Some(2)), "{st}");
    // a background search finishes the same way
    let r = f.s.execute("ai.search", json!({"query": "ocean"})).unwrap();
    wait_job(&mut f, r["job"].as_u64().unwrap()).unwrap();
    assert_eq!(hits(&f.s.execute("ai.searchResults", json!({})).unwrap()).len(), 2);
}

#[test]
fn a_changed_file_gets_a_new_file_pair_and_the_one_before_goes_a_publish_later() {
    let mut f = fixture("pair", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let dir = index_dir(&f);
    let d = duration_of(&f, f.b);
    let b = f.b;
    let pair = |ver: u64| (dir.join(format!("i_{}_{ver}.f16", b.0)), dir.join(format!("i_{}_{ver}.json", b.0)));
    set_duration(&mut f, b, Tick(d.0 + 1));
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let doc = index_json(&f);
    let entry = doc["items"].as_array().unwrap().iter().find(|e| e["id"] == f.b.0).unwrap();
    assert_eq!(entry["f16"], format!("i_{}_2.f16", f.b.0), "{doc}");
    assert!(pair(2).0.is_file() && pair(2).1.is_file());
    // a search that read the manifest before the switch can still open the pair it names
    assert!(pair(1).0.is_file() && pair(1).1.is_file(), "the pair before stays for one more publish");
    assert!(dir.join(format!("i_{}_1.f16", f.a.0)).is_file(), "the untouched item keeps its pair");
    // the next replacement removes the oldest
    set_duration(&mut f, b, Tick(d.0 + 2));
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert!(pair(3).0.is_file() && pair(2).0.is_file());
    assert!(!pair(1).0.exists() && !pair(1).1.exists(), "two generations back is gone");
    // stray files the manifest does not name go too
    std::fs::write(dir.join("i_999_7.f16"), b"x").unwrap();
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert!(!dir.join("i_999_7.f16").exists());
}

#[test]
fn a_failed_publish_leaves_the_index_as_it_was() {
    let mut f = fixture("failpub", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let dir = index_dir(&f);
    let before = std::fs::read(dir.join("index.json")).unwrap();
    let d = duration_of(&f, f.b);
    let (a, b) = (f.a, f.b);
    set_duration(&mut f, a, Tick(d.0 + 5));
    set_duration(&mut f, b, Tick(d.0 + 6));
    // the second item's new pair cannot be written: a folder sits where its file should go
    std::fs::create_dir(dir.join(format!("i_{}_2.f16", b.0))).unwrap();
    let e = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap_err().to_string();
    assert!(!e.is_empty());
    assert_eq!(std::fs::read(dir.join("index.json")).unwrap(), before, "the manifest still names the old pairs");
    for it in [a, b] {
        assert!(dir.join(format!("i_{}_1.f16", it.0)).is_file() && dir.join(format!("i_{}_1.json", it.0)).is_file());
    }
    assert!(!dir.join(format!("i_{}_2.f16", a.0)).exists(), "the first item's new pair was taken back");
    assert!(dir.join(format!("i_{}_2.f16", b.0)).is_dir(), "the folder in the way is left alone");
    // searches keep working on the old index
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(hits(&r).len(), 2, "{r}");
}

#[test]
fn the_fingerprint_sees_subsecond_changes_and_a_new_sampling_rebuilds() {
    let mut f = fixture("fp", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    // a rewrite 300 ms later with the same size: a whole-second mtime would not see it
    let file = std::fs::OpenOptions::new().write(true).open(&f.files[0]).unwrap();
    let m = std::fs::metadata(&f.files[0]).unwrap().modified().unwrap();
    file.set_modified(m + Duration::from_millis(300)).unwrap();
    drop(file);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let started = f.helper.started();
    assert_eq!(started.len(), 2);
    assert_eq!(started[1].inputs, [f.files[0].to_string_lossy().to_string()]);
    // the same sampling: nothing to do; another interval or frame cap: everything again
    assert_eq!(f.s.execute("ai.indexProject", json!({"wait": true})).unwrap()["upToDate"], true);
    f.s.execute("ai.indexProject", json!({"wait": true, "intervalSeconds": 3})).unwrap();
    assert_eq!(f.helper.started().len(), 3);
    assert_eq!(f.helper.started()[2].inputs.len(), 2);
    f.s.execute("ai.indexProject", json!({"wait": true, "intervalSeconds": 3, "maxFrames": 100})).unwrap();
    assert_eq!(f.helper.started().len(), 4);
}

#[test]
fn items_the_helper_puts_off_are_not_recorded_and_are_asked_for_again() {
    let tweak = |m: &mut Value, _: &mut Vec<(String, Vec<u8>)>| {
        let first = m["items"][0].clone();
        m["items"] = json!([first]);
        m["deferred"] = json!([{"index": 1, "id": 0, "error": "the job's limit of 50000 frames would be passed"}]);
    };
    let mut f = fixture_with("deferred", visual, 1, &tweak);
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!((r["remaining"].as_u64(), r["deferred"].as_u64(), r["failed"].as_u64()), (Some(1), Some(1), Some(0)), "{r}");
    let doc = index_json(&f);
    assert_eq!(doc["items"].as_array().unwrap().len(), 1);
    assert!(doc["failed"].as_array().unwrap().is_empty(), "put off is not failed: {doc}");
    // the next run sends only the item that is missing
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let started = f.helper.started();
    assert_eq!(started.len(), 2);
    assert_eq!(started[1].inputs, [f.files[1].to_string_lossy().to_string()]);
}

#[test]
fn items_the_helper_could_not_read_are_recorded_and_not_sent_again_until_they_change() {
    let tweak = |m: &mut Value, _: &mut Vec<(String, Vec<u8>)>| {
        let first = m["items"][0].clone();
        m["items"] = json!([first]);
        m["failed"] = json!([{"index": 1, "id": 0, "error": "ValueError: cannot open the video"}]);
    };
    let mut f = fixture_with("failed", visual, 1, &tweak);
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!((r["failed"].as_u64(), r["remaining"].as_u64()), (Some(1), Some(0)), "{r}");
    let doc = index_json(&f);
    assert_eq!(doc["failed"][0]["id"], f.b.0, "{doc}");
    assert!(doc["failed"][0]["error"].as_str().unwrap().contains("cannot open"));
    assert_eq!(f.s.execute("ai.indexProject", json!({"wait": true})).unwrap()["upToDate"], true);
    assert_eq!(f.helper.started().len(), 1);
}

#[test]
fn a_job_stays_within_the_frame_budget() {
    let mut f = fixture("budget", visual, 1);
    let mut p = (*f.s.project).clone();
    let Some(ItemKind::Media(m)) = p.item(f.a).map(|i| i.kind.clone()) else { panic!() };
    let mut long = m.clone();
    long.info.duration = Tick(36_000 * TICKS_PER_SECOND);
    for k in 0..40 {
        p.add_item(&format!("long {k}"), filmcraft_project::Label::Iris, ItemKind::Media(long.clone()), None);
    }
    f.s.project = std::sync::Arc::new(p);
    // each long item is 1800 frames at the defaults: 27 of them fit in 50 000 beside the two short ones
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let sent = f.helper.started()[0].inputs.len();
    assert_eq!(sent, 2 + 27, "{r}");
    // the 13 not sent, and the 27 sent the fake did not answer for
    assert_eq!(r["remaining"], 40, "{r}");
}

#[test]
fn only_one_indexing_job_runs_at_a_time() {
    let mut f = fixture("one", visual, 100_000);
    let r = f.s.execute("ai.indexProject", json!({})).unwrap();
    assert_eq!(r["background"], true);
    assert!(!f.s.is_enabled("ai.indexProject"));
    let e = f.s.execute("ai.indexProject", json!({})).unwrap_err().to_string();
    assert!(e.contains("being indexed"), "{e}");
    f.s.execute("jobs.cancel", json!({"job": r["job"]})).unwrap();
    wait_idle(&mut f);
}

#[test]
fn enabling_the_index_command_does_not_touch_the_media_files() {
    let f = fixture("noio", visual, 1);
    for file in &f.files {
        std::fs::remove_file(file).unwrap();
    }
    // the menu asks every frame: it must not stat the files
    assert!(f.s.is_enabled("ai.indexProject"));
}

#[test]
fn a_newer_search_replaces_an_older_one_whichever_answers_first() {
    let mut f = fixture("race", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    f.s.ai.background = true;
    let a = f.s.execute("ai.search", json!({"query": "dog"})).unwrap();
    let b = f.s.execute("ai.search", json!({"query": "ocean"})).unwrap();
    assert_ne!(a["job"], b["job"]);
    wait_idle(&mut f);
    // the answer of the first search (finished or not) is not shown; the second one is
    let r = crate::ai::search::results(&f.s).unwrap().clone();
    assert_eq!(r.query, "ocean");
    assert!(!r.pending && r.note.is_none(), "{r:?}");
    assert_eq!(r.hits.len(), 2);
    // a failing search that is no longer current does not clear the current one's state
    let mut f = fixture("race-fail", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    f.s.ai.background = true;
    f.s.execute("ai.search", json!({"query": "dog"})).unwrap();
    f.helper.cancelled();
    f.s.execute("ai.search", json!({"query": "ocean"})).unwrap();
    wait_idle(&mut f);
    let r = crate::ai::search::results(&f.s).unwrap();
    assert_eq!(r.query, "ocean");
    assert!(r.note.is_none());
}

#[test]
fn search_results_do_not_outlive_the_project_they_belong_to() {
    let mut f = fixture("switch", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(!hits(&f.s.execute("ai.searchResults", json!({})).unwrap()).is_empty());
    f.s.execute("file.newProject", json!({"force": true})).unwrap();
    assert!(crate::ai::search::results(&f.s).is_none());
    let r = f.s.execute("ai.searchResults", json!({})).unwrap();
    assert!(hits(&r).is_empty() && r["query"] == "" && r["lastIndex"].is_null(), "{r}");
}

#[test]
fn without_the_search_feature_visual_search_is_refused_and_transcript_search_still_works() {
    let mut f = fixture("nohelper", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let other = FakeHelper::start(Script { features: vec!["echo".into()], ..Default::default() }).unwrap();
    f.s.execute("ai.connect", json!({"port": other.port()})).unwrap();
    let e = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap_err().to_string();
    assert!(e.contains("does not provide `search`"), "{e}");
    assert!(other.started().is_empty());
    let t = f.s.execute("transcript.search", json!({"scope": "project", "query": "ocean"})).unwrap();
    assert_eq!(t["matches"].as_array().unwrap().len(), 1, "{t}");
}

#[test]
fn a_search_does_not_give_a_project_an_id() {
    let mut f = fixture("noid", visual, 1);
    let mut p = (*f.s.project).clone();
    p.id = String::new();
    f.s.project = std::sync::Arc::new(p);
    let before = snapshot(&f.s);
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(hits(&r).is_empty());
    assert!(r["note"].as_str().unwrap().contains("ai.indexProject"), "{r}");
    assert!(f.s.project.id.is_empty(), "reading minted an id");
    assert_eq!(snapshot(&f.s), before);
}

#[test]
fn the_index_follows_the_project_id_not_the_file_path() {
    let mut f = fixture("untitled", visual, 1);
    assert!(f.s.path.is_none());
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    // the untitled project is saved: the index is still found
    f.s.path = Some(f.dir.join("one.fcraft").to_string_lossy().to_string());
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!((hits(&r).len(), r["indexed"].as_u64()), (2, Some(2)), "{r}");
    // Save As: same id, another path, same index; nothing is embedded again
    f.s.path = Some(f.dir.join("two.fcraft").to_string_lossy().to_string());
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(r["indexed"], 2, "{r}");
    assert_eq!(f.s.execute("ai.indexProject", json!({"wait": true})).unwrap()["upToDate"], true);
    assert_eq!(f.helper.started().iter().filter(|r| r.kind == "searchIndex").count(), 1);
    let id = f.s.project.id.clone();
    assert_eq!(super::index_dir_of(&f.s, &id).unwrap(), index_dir(&f));
    // a project id that is not a UUID never names a folder
    for bad in ["../x", "", "not-a-uuid"] {
        assert!(super::index_dir_of(&f.s, bad).is_err(), "{bad}");
    }
}

#[test]
fn an_index_folder_named_after_the_path_hash_is_adopted() {
    let mut f = fixture("legacy", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let dir = index_dir(&f);
    let legacy = dir.with_file_name(format!("{}-0123456789abcdef", f.s.project.id));
    std::fs::rename(&dir, &legacy).unwrap();
    assert!(!dir.exists());
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(r["indexed"], 2, "{r}");
    assert!(dir.join("index.json").is_file() && !legacy.exists(), "renamed to the id's folder");
}

#[cfg(unix)]
#[test]
fn a_linked_index_folder_is_refused_and_nothing_is_written_through_it() {
    let mut f = fixture("link", visual, 1);
    crate::ai::ensure_project_id(&mut f.s);
    let elsewhere = f.dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::create_dir_all(f.dir.join("cache").join("AI Index")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, index_dir(&f)).unwrap();
    let e = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("link"), "{e}");
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true}));
    assert!(r.is_err(), "{r:?}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing written through the link");
    // a link planted where the manifest's temporary file goes is replaced, never written through
    std::fs::remove_file(index_dir(&f)).unwrap();
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let target = f.dir.join("target.txt");
    std::fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, index_dir(&f).join("index.json.part")).unwrap();
    let d = duration_of(&f, f.a);
    {
        let it = f.a;
        set_duration(&mut f, it, Tick(d.0 + 1));
    }
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    assert_eq!(index_json(&f)["version"], 1);
}

#[test]
fn damaged_numbers_in_an_index_cannot_overflow_anything() {
    let mut f = fixture("overflow", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let dir = index_dir(&f);
    let mut doc = index_json(&f);
    for (k, e) in doc["items"].as_array_mut().unwrap().iter_mut().enumerate() {
        e["frames"] = json!(u64::MAX);
        if k == 1 {
            e["frames"] = json!(2);
            e["ver"] = json!(u64::MAX);
        }
    }
    doc["failed"] = json!([{"id": 4_000_000, "fingerprint": "x", "ver": u64::MAX}]);
    std::fs::write(dir.join("index.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
    let index = super::read_index(&dir);
    assert!(index.entries.values().all(|e| e.frames <= super::MAX_ITEM_FRAMES && e.ver <= super::MAX_VER), "{index:?}");
    assert!(!index.entries.contains_key(&f.a.0) && !index.entries.contains_key(&f.b.0), "both damaged entries are dropped");
    assert_eq!(index.damaged, 3);
    // a search over it is refused with the reason; indexing again rebuilds both items
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(hits(&r).is_empty() && r["note"].as_str().unwrap().contains("damaged"), "{r}");
    assert_eq!(f.helper.started().iter().filter(|q| q.kind == "search").count(), 0, "the helper is not given a damaged index");
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!((r["indexed"].as_u64(), r["damaged"].as_u64()), (Some(2), Some(3)), "{r}");
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(hits(&r).len(), 2, "{r}");
    // the totals do not overflow either
    let e = |item, frames, ver| super::Entry { item, fingerprint: "x".into(), sampling: String::new(), frames, ver, error: None };
    let big = std::collections::BTreeMap::from([(1, e(1, u64::MAX, 0)), (2, e(2, u64::MAX, 0))]);
    assert_eq!(big.values().fold(0u64, |t, e| t.saturating_add(e.frames)), u64::MAX);
}

#[test]
fn an_index_whose_files_do_not_match_it_is_refused_and_rebuilt() {
    let mut f = fixture("mismatch", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let dir = index_dir(&f);
    // a's embeddings cut short, b's times file gone
    std::fs::write(dir.join(format!("i_{}_1.f16", f.a.0)), vec![0u8; 1000]).unwrap();
    std::fs::remove_file(dir.join(format!("i_{}_1.json", f.b.0))).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert!(r["note"].as_str().unwrap().contains("damaged"), "{r}");
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!((r["new"].as_u64(), r["damaged"].as_u64()), (Some(2), Some(2)), "{r}");
    assert_eq!(f.helper.started().last().unwrap().inputs.len(), 2, "both are embedded again");
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(hits(&r).len(), 2, "{r}");
}

#[test]
fn an_oversized_or_unreadable_index_is_refused_and_replaced() {
    for (name, write) in [
        (
            "oversized",
            Box::new(|p: &std::path::Path| std::fs::File::create(p).unwrap().set_len(super::MAX_INDEX_JSON + 1).unwrap()) as Box<dyn Fn(&std::path::Path)>,
        ),
        ("garbage", Box::new(|p: &std::path::Path| std::fs::write(p, b"\xff not json").unwrap())),
        ("version", Box::new(|p: &std::path::Path| std::fs::write(p, br#"{"version":2,"items":[]}"#).unwrap())),
    ] {
        let mut f = fixture(name, visual, 1);
        f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
        write(&index_dir(&f).join("index.json"));
        let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
        assert!(hits(&r).is_empty() && r["note"].as_str().unwrap().contains("damaged"), "{name}: {r}");
        let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
        assert_eq!(r["indexed"], 2, "{name}: {r}");
        assert!(std::fs::metadata(index_dir(&f).join("index.json")).unwrap().len() < 1 << 20, "{name}");
        let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
        assert_eq!(hits(&r).len(), 2, "{name}: {r}");
    }
}

#[test]
fn damaged_helper_results_are_not_landed() {
    // item 0: two frames claimed, the embeddings hold one; item 1: its times do not match
    let tweak = |m: &mut Value, files: &mut Vec<(String, Vec<u8>)>| {
        files.retain(|(n, _)| n != "idx_0.f16" && n != "idx_1.json");
        files.push(("idx_0.f16".into(), vec![0u8; 1024]));
        files.push(("idx_1.json".into(), br#"{"times": [0.1, "x"]}"#.to_vec()));
        // and hostile entries: an index out of range, a duplicate, an impossible count
        let items = m["items"].as_array_mut().unwrap();
        items.push(json!({"index": 99, "id": 1, "frames": 2}));
        items.push(json!({"index": 1, "id": 1, "frames": 2}));
        items.push(json!({"index": u64::MAX, "id": 1, "frames": u64::MAX}));
    };
    let mut f = fixture_with("badresult", visual, 1, &tweak);
    let r = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!((r["indexed"].as_u64(), r["rejected"].as_u64(), r["remaining"].as_u64()), (Some(0), Some(2), Some(0)), "{r}");
    assert!(index_json(&f)["items"].as_array().unwrap().is_empty());
    let job = f.s.jobs.iter().find(|j| j.id == r["job"].as_u64().unwrap()).unwrap().to_json();
    assert!(job["result"]["warnings"].to_string().contains("damaged"), "{job}");
    // both are asked for again next time
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    assert_eq!(f.helper.started()[1].inputs.len(), 2);
}

#[test]
fn an_oversized_helper_result_is_refused() {
    let mut f = fixture("bigresult", visual, 1);
    let big = FakeHelper::start(Script { result: ResultMode::Oversize(64 << 10), ..script(visual(f.a, f.b), 1) }).unwrap();
    f.s.execute("ai.connect", json!({"port": big.port()})).unwrap();
    f.s.ai.limits.max_result_bytes = 32 << 10;
    let e = f.s.execute("ai.indexProject", json!({"wait": true})).unwrap_err().to_string();
    assert!(!e.is_empty());
    assert!(!index_dir(&f).join("index.json").exists(), "{e}");
    assert!(f.s.ai.search.is_idle());
}

#[test]
fn hostile_search_hits_are_left_out() {
    let mut f = fixture(
        "hostile-hits",
        |a, b| {
            json!([
                {"id": a.0, "time": 0.5, "score": 0.3},
                {"id": a.0, "time": -1.0, "score": 0.3},
                {"id": a.0, "time": 1e300, "score": 0.3},
                {"id": a.0, "time": 9.0, "score": 0.3},
                {"id": b.0, "time": 0.5, "score": 7.0},
                {"id": b.0, "time": "0.5", "score": 0.3},
                {"id": -4, "time": 0.5, "score": 0.3},
                {"id": u64::MAX, "time": 0.5, "score": 0.3},
                7,
            ])
        },
        1,
    );
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    let h = hits(&r);
    assert_eq!(h.len(), 1, "{r}");
    assert_eq!(h[0]["item"], f.a.0);
    assert_eq!(r["dropped"], 8, "{r}");
    // a time just past the end (the helper's decoder) is put at the end of the item
    let mut f = fixture("end", |a, _| json!([{"id": a.0, "time": 1.2, "score": 0.3}]), 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    assert_eq!(hits(&r)[0]["time"].as_i64(), Some(duration_of(&f, f.a).0), "{r}");
}

#[test]
fn a_search_that_finds_no_index_still_replaces_the_one_in_flight() {
    let mut f = fixture("early", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    // from now on the helper answers slowly
    let slow = FakeHelper::start(script(visual(f.a, f.b), 100_000)).unwrap();
    f.s.execute("ai.connect", json!({"port": slow.port()})).unwrap();
    f.s.ai.background = true;
    // "dog" is running (the helper answers slowly)
    let dog = f.s.execute("ai.search", json!({"query": "dog"})).unwrap();
    assert_eq!(dog["pending"], true);
    let t0 = std::time::Instant::now();
    while slow.started().is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(10), "dog never reached the helper");
        std::thread::sleep(Duration::from_millis(5));
    }
    // the index goes away; "ocean" finds nothing to search
    std::fs::remove_dir_all(index_dir(&f)).unwrap();
    f.s.execute("ai.search", json!({"query": "ocean"})).unwrap();
    wait_idle(&mut f);
    // dog's job was stopped and its end did not touch ocean's results or note
    let r = crate::ai::search::results(&f.s).unwrap();
    assert_eq!(r.query, "ocean");
    assert!(!r.pending);
    let note = r.note.clone().unwrap_or_default();
    assert!(note.contains("ai.indexProject") && !note.contains("stopped"), "{note}");
    assert!(r.hits.is_empty());
    let dog_job = f.s.jobs.iter().find(|j| j.id == dog["job"].as_u64().unwrap()).unwrap();
    assert_eq!(dog_job.result.lock().unwrap().clone().unwrap().unwrap_err(), "stopped");
    // a refused search (no helper) changes nothing
    let other = FakeHelper::start(Script { features: vec!["echo".into()], ..Default::default() }).unwrap();
    f.s.execute("ai.connect", json!({"port": other.port()})).unwrap();
    assert!(f.s.execute("ai.search", json!({"query": "cat"})).is_err());
    assert_eq!(crate::ai::search::results(&f.s).unwrap().query, "ocean");
}

#[test]
fn an_answer_ready_before_a_newer_search_is_dropped() {
    let mut f = fixture("early2", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    f.s.ai.background = true;
    f.s.execute("ai.search", json!({"query": "dog"})).unwrap();
    // let dog's job finish its work without applying it
    std::thread::sleep(Duration::from_millis(300));
    std::fs::remove_dir_all(index_dir(&f)).unwrap();
    f.s.execute("ai.search", json!({"query": "ocean"})).unwrap();
    wait_idle(&mut f);
    let r = crate::ai::search::results(&f.s).unwrap();
    assert_eq!(r.query, "ocean", "dog's finished answer did not replace it");
    assert!(r.hits.is_empty());
}

#[test]
fn a_hostile_index_is_read_within_its_bounds() {
    let f = fixture("hostile", visual, 1);
    let dir = f.dir.join("hostile-index");
    std::fs::create_dir_all(&dir).unwrap();
    // too large: ignored without being read
    let file = std::fs::File::create(dir.join("index.json")).unwrap();
    file.set_len(super::MAX_INDEX_JSON + 1).unwrap();
    let index = super::read_index(&dir);
    assert!(index.entries.is_empty() && index.unreadable);
    // more entries than the helper reads: the extra ones are not taken
    let n = super::MAX_ENTRIES as u64 + 500;
    for i in 0..n {
        std::fs::write(dir.join(format!("i_{i}_1.f16")), vec![0u8; 1024]).unwrap();
        std::fs::write(dir.join(format!("i_{i}_1.json")), br#"{"times":[0]}"#).unwrap();
    }
    let items: Vec<Value> =
        (0..n).map(|i| json!({"id": i, "fingerprint": "x", "frames": 1, "ver": 1, "f16": format!("i_{i}_1.f16"), "times": format!("i_{i}_1.json")})).collect();
    std::fs::write(dir.join("index.json"), serde_json::to_vec(&json!({"version": 1, "items": items, "failed": []})).unwrap()).unwrap();
    let index = super::read_index(&dir);
    assert_eq!((index.entries.len(), index.damaged), (super::MAX_ENTRIES, 500));
    // a file name in an entry that is not the one the entry's id and version give is damaged
    let items = json!([{"id": 1, "fingerprint": "x", "frames": 1, "ver": 1, "f16": "../i_1_1.f16", "times": "i_1_1.json"}]);
    std::fs::write(dir.join("index.json"), serde_json::to_vec(&json!({"version": 1, "items": items})).unwrap()).unwrap();
    assert_eq!(super::read_index(&dir).damaged, 1);
    // nonsense
    std::fs::write(dir.join("index.json"), br#"{"version":1,"items":[7,{"id":"x"},{"id":1}],"failed":"no"}"#).unwrap();
    let index = super::read_index(&dir);
    assert!(index.entries.is_empty() && index.damaged >= 3, "{index:?}");
}

#[test]
fn the_helper_and_the_engine_agree_on_the_limits() {
    assert_eq!(super::MAX_ENTRIES, 4000);
    assert_eq!(super::MAX_INDEX_FRAMES * super::FRAME_BYTES, 2 << 30);
    assert_eq!(super::JOB_FRAMES, 50_000);
    assert_eq!(super::MAX_INDEX_JSON, 32 << 20);
    assert_eq!(super::MAX_TIMES_JSON, 4 << 20);
    assert_eq!(super::MAX_ITEM_FRAMES, 5000);
}

#[test]
fn the_frame_estimate_follows_the_helpers_sampling_rule() {
    let est = |secs: f64, interval: f64, max: u64| super::estimate_frames(Tick::from_seconds_f64(secs), interval, max);
    assert_eq!(est(0.0, 2.0, 100), 1);
    assert_eq!(est(1.0, 2.0, 100), 1);
    assert_eq!(est(7.0, 2.0, 100), 3); // 1, 3, 5
    assert_eq!(est(3600.0, 2.0, 1800), 1800);
    assert_eq!(est(3600.0, 2.0, 100), 100); // the interval grows to fit the cap
    // hostile durations never panic or overflow
    assert_eq!(super::estimate_frames(Tick(i64::MAX), 0.25, 5000), 5000);
    assert_eq!(super::estimate_frames(Tick(i64::MIN), 0.25, 5000), 1);
}

#[test]
fn weak_pictures_are_left_out_and_the_rest_come_best_first() {
    let mut f = fixture(
        "floor",
        |a, b| json!([{"id": a.0, "time": 0.1, "score": 0.25}, {"id": b.0, "time": 0.3, "score": 0.4}, {"id": a.0, "time": 0.9, "score": 0.15}]),
        1,
    );
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "nothing in the transcript", "wait": true})).unwrap();
    let scores: Vec<f64> = hits(&r).iter().map(|h| h["score"].as_f64().unwrap()).collect();
    assert_eq!(scores.len(), 2, "{r}");
    assert!((scores[0] - 0.4).abs() < 1e-6 && (scores[1] - 0.25).abs() < 1e-6, "{scores:?}");
}

#[test]
fn a_visual_hit_opens_its_source_at_its_time_and_a_hit_that_no_longer_fits_is_refused() {
    let mut f = fixture("open-hit", visual, 1);
    f.s.execute("ai.indexProject", json!({"wait": true})).unwrap();
    let r = f.s.execute("ai.search", json!({"query": "ocean", "wait": true})).unwrap();
    let best = hits(&r)[0].clone();
    let before = snapshot(&f.s);
    let opened = f.s.execute("ai.openSearchResult", json!({"item": best["item"], "time": best["time"]})).unwrap();
    assert_eq!(f.s.state.source_item, Some(f.b), "{opened}");
    let rate = crate::clip_ops::source_view(&f.s, f.b).unwrap().rate;
    assert_eq!(f.s.state.source_playhead, rate.snap(Tick(best["time"].as_i64().unwrap())), "at the hit's frame");
    assert_eq!(snapshot(&f.s), before, "opening a hit changes nothing in the project or its history");
    // the item's end is a time of the item; past it, before it, or a hostile value is refused
    let end = duration_of(&f, f.a);
    f.s.execute("ai.openSearchResult", json!({"item": f.a.0, "time": end.0})).unwrap();
    assert_eq!(f.s.state.source_item, Some(f.a));
    for p in [
        json!({"item": f.a.0, "time": end.0 + 1}),
        json!({"item": f.a.0, "time": -1}),
        json!({"item": f.a.0, "time": 0.5}),
        json!({"item": f.a.0, "time": "0"}),
        json!({"item": f.a.0}),
        json!({"item": -3, "time": 0}),
        json!({"item": u64::MAX, "time": i64::MAX}),
        json!({"time": 0}),
    ] {
        assert!(f.s.execute("ai.openSearchResult", p.clone()).is_err(), "{p}");
        assert_eq!(f.s.state.source_item, Some(f.a), "a refused hit leaves the Source monitor alone: {p}");
    }
    // the item left the project after the answer arrived: the hit is refused, not opened
    f.s.execute("project.delete", json!({"items": [f.b.0]})).unwrap();
    let e = f.s.execute("ai.openSearchResult", json!({"item": best["item"], "time": best["time"]})).unwrap_err().to_string();
    assert!(e.contains("gone"), "{e}");
    assert_eq!(f.s.state.source_item, Some(f.a));
}
