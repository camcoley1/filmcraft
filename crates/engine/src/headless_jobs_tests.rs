//! Background media copies (`media.createProxies`) and scene detection started with `wait: false`
//! in a host without a frame loop (the command line tool, MCP, a script): their results land
//! through ordinary commands, as AI, mask, stabilizer and transcription jobs already do. Nothing
//! here calls `proxies::poll`, `scene_detect::poll` or `poll_persistence`. A `jobs.cancel` that
//! arrives before a result is applied wins, also once the job has finished, and a command that
//! replaces the project applies nothing to the project it discards.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use filmcraft_media::DemoScene;
use filmcraft_project::{ItemId, MediaRef};
use serde_json::json;

use crate::Session;
use crate::media_test_util::{make_movie, session_with, tmp_dir};

/// Wait (bounded) for job `id`'s worker to finish, without running a command.
fn wait_for_worker(s: &Session, id: u64) {
    let t0 = Instant::now();
    while !s.jobs.iter().find(|j| j.id == id).is_some_and(|j| j.progress.finished.load(Ordering::Acquire)) {
        assert!(t0.elapsed() < Duration::from_secs(120), "job {id} never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn proxy_of(s: &Session, item: ItemId) -> Option<MediaRef> {
    s.project.item(item).and_then(|i| i.as_media()).and_then(|m| m.proxy.clone())
}

fn v1_clips(s: &Session) -> usize {
    s.active_sequence().map_or(0, |q| q.video_tracks[0].items.len())
}

/// A session with a 24-frame movie on V1/A1, saved as `<root>/p.fcproj`: (session, item, project path).
fn saved_session(root: &Path) -> (Session, ItemId, String) {
    let movie = root.join("a.mov");
    make_movie(&movie, DemoScene::OceanSunset, 160, 90, 24);
    let (mut s, items, _) = session_with(&[&movie]);
    let path = root.join("p.fcproj").to_string_lossy().into_owned();
    s.execute("file.saveAs", json!({"path": path})).unwrap();
    (s, items[0], path)
}

/// A movie made of two shots, for scene detection: (session, project path).
fn scene_session(root: &Path) -> (Session, String) {
    let (a, b) = (root.join("a.mov"), root.join("b.mov"));
    make_movie(&a, DemoScene::Dunes, 128, 72, 18);
    make_movie(&b, DemoScene::Plasma, 128, 72, 18);
    // one file with a hard cut: export the two clips one after the other
    let (mut s, _, _) = session_with(&[&a, &b]);
    let cut = root.join("cut.mov");
    s.execute("file.exportMedia", json!({"path": cut.to_string_lossy(), "format": "prores", "wait": true})).unwrap();
    let (mut s, _, _) = session_with(&[&cut]);
    let path = root.join("p.fcproj").to_string_lossy().into_owned();
    s.execute("file.saveAs", json!({"path": path})).unwrap();
    let c = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.execute("timeline.select", json!({"clips": [c.0]})).unwrap();
    (s, path)
}

fn start_proxies(s: &mut Session, item: ItemId) -> u64 {
    let r = s.execute("media.createProxies", json!({"items": [item.0], "preset": "prores_proxy_half", "wait": false})).unwrap();
    r["job"].as_u64().unwrap_or_else(|| panic!("no job: {r}"))
}

#[test]
fn finished_proxies_land_through_jobs_list_and_file_save() {
    let root = tmp_dir("headless-proxies");
    let (mut s, item, path) = saved_session(&root);
    let id = start_proxies(&mut s, item);
    wait_for_worker(&s, id);
    assert!(proxy_of(&s, item).is_none(), "made, not attached yet");
    s.execute("jobs.list", json!({})).unwrap();
    assert!(proxy_of(&s, item).is_some(), "jobs.list sees the copy attached");

    // and a save right after the worker finished saves it, with no command in between
    let (mut s, item, path2) = saved_session(&root.join("second").tap_dir());
    let id = start_proxies(&mut s, item);
    wait_for_worker(&s, id);
    s.execute("file.save", json!({})).unwrap();
    s.execute("file.open", json!({"path": path2, "force": true})).unwrap();
    assert!(proxy_of(&s, item).is_some(), "the saved file has the proxy");
    assert!(!path.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_cancel_wins_over_finished_proxies() {
    let root = tmp_dir("headless-proxies-cancel");
    let (mut s, item, path) = saved_session(&root);
    let id = start_proxies(&mut s, item);
    wait_for_worker(&s, id);
    s.execute("jobs.cancel", json!({"job": id})).unwrap();
    assert!(proxy_of(&s, item).is_none(), "the cancel came first");
    let jobs = s.execute("jobs.list", json!({})).unwrap().to_string();
    assert!(proxy_of(&s, item).is_none(), "and the next command applies nothing");
    assert!(jobs.contains("not applied"), "the job says so: {jobs}");
    assert!(s.media_jobs.is_empty());
    s.execute("file.save", json!({})).unwrap();
    s.execute("file.open", json!({"path": path, "force": true})).unwrap();
    assert!(proxy_of(&s, item).is_none(), "nor is it saved");
    let _ = std::fs::remove_dir_all(&root);
}

/// A finished job is not applied just before a command that replaces the project: a clean project
/// stays clean, so opening another file needs no `force`, and the copy lands nowhere.
#[test]
fn finished_proxies_are_not_applied_before_the_project_is_replaced() {
    let root = tmp_dir("headless-proxies-replace");
    let (mut s, item, path) = saved_session(&root);
    let id = start_proxies(&mut s, item);
    wait_for_worker(&s, id);
    assert!(!s.is_dirty());
    s.execute("file.open", json!({"path": path})).unwrap();
    s.execute("jobs.list", json!({})).unwrap();
    assert!(proxy_of(&s, item).is_none(), "the reopened project did not get the old project's copy");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn finished_scene_detection_lands_through_jobs_list_and_file_save() {
    let root = tmp_dir("headless-scenes");
    let (mut s, _) = scene_session(&root);
    let r = s.execute("clip.sceneEditDetection", json!({"wait": false})).unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_for_worker(&s, id);
    assert_eq!(v1_clips(&s), 1, "found, not applied yet");
    s.execute("jobs.list", json!({})).unwrap();
    assert!(v1_clips(&s) > 1, "jobs.list sees the cut applied");

    let (mut s, path) = scene_session(&root.join("second").tap_dir());
    let r = s.execute("clip.sceneEditDetection", json!({"wait": false})).unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_for_worker(&s, id);
    s.execute("file.save", json!({})).unwrap();
    s.execute("file.open", json!({"path": path, "force": true})).unwrap();
    assert!(v1_clips(&s) > 1, "the saved file has the cut");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_cancel_wins_over_finished_scene_detection() {
    let root = tmp_dir("headless-scenes-cancel");
    let (mut s, path) = scene_session(&root);
    let r = s.execute("clip.sceneEditDetection", json!({"wait": false})).unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_for_worker(&s, id);
    s.execute("jobs.cancel", json!({"job": id})).unwrap();
    assert_eq!(v1_clips(&s), 1, "the cancel came first");
    s.execute("jobs.list", json!({})).unwrap();
    assert_eq!(v1_clips(&s), 1, "and the next command applies nothing");
    assert!(s.scene_jobs.is_empty());
    s.execute("file.save", json!({})).unwrap();
    s.execute("file.open", json!({"path": path, "force": true})).unwrap();
    assert_eq!(v1_clips(&s), 1);
    let _ = std::fs::remove_dir_all(&root);
}

/// `Path::join` for a folder made on the spot.
trait TapDir {
    fn tap_dir(self) -> std::path::PathBuf;
}

impl TapDir for std::path::PathBuf {
    fn tap_dir(self) -> std::path::PathBuf {
        std::fs::create_dir_all(&self).unwrap();
        self
    }
}
