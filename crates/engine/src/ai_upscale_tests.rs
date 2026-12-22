//! `ai.upscale` against the fake helper (a nearest-neighbour "upscale" of the decoded frames):
//! only the frames the clip plays are decoded, the clip is relinked to the image sequence with its
//! timing and picture unchanged, in one undo step; bad, stale and cancelled results change nothing
//! and leave no files; the output is bounded before the job starts; the command is disabled with
//! a reason.

use std::path::{Path, PathBuf};
use std::time::Duration;

use filmcraft_project::{ClipId, ItemId, TrackKind};
use filmcraft_sidecar::JobRequest;
use filmcraft_sidecar::fake::{ResultMode, Script};
use filmcraft_time::{FrameRate, Tick, TimeRange};
use serde_json::{Value, json};

use super::super::tests::{Fixture, finish, fixture, job_error, reason, snapshot};

/// `frames` frames of 64x36 4:2:0 video at 24 fps: grey, with a bright 8x8 square at x = 4 * k
/// in frame k (so each frame says which it is; past x = 64 the square is gone).
pub(in crate::ai) fn y4m(path: &Path, frames: usize) {
    let (w, h) = (64usize, 36usize);
    let mut b = format!("YUV4MPEG2 W{w} H{h} F24:1 Ip A1:1 C420jpeg\n").into_bytes();
    for k in 0..frames {
        b.extend_from_slice(b"FRAME\n");
        for y in 0..h {
            for x in 0..w {
                let on = (4 * k..4 * k + 8).contains(&x) && (14..22).contains(&y);
                b.push(if on { 235 } else { 60 });
            }
        }
        b.extend(std::iter::repeat_n(128u8, (w / 2) * (h / 2) * 2));
    }
    std::fs::write(path, b).unwrap();
}

/// The x of the bright square in an RGBA PNG (its left edge), and the PNG's size.
pub(in crate::ai) fn square_x(png: &[u8]) -> (u32, (u32, u32)) {
    let img = image::load_from_memory(png).unwrap().to_rgba8();
    let y = img.height() / 2;
    let x = (0..img.width()).find(|x| img.get_pixel(*x, y)[1] > 150).unwrap_or(u32::MAX);
    (x, img.dimensions())
}

fn png(img: &image::RgbaImage) -> Vec<u8> {
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    out
}

/// Each input frame enlarged by `factor` (nearest neighbour), named `up-<input>`, as the helper
/// names them.
fn nearest(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let f = req.params["factor"].as_u64().unwrap_or(2) as u32;
    req.inputs
        .iter()
        .map(|p| {
            let img = image::open(p).unwrap().to_rgba8();
            let up = image::imageops::resize(&img, img.width() * f, img.height() * f, image::imageops::FilterType::Nearest);
            let name = Path::new(p).file_name().unwrap().to_string_lossy();
            (format!("up-{name}"), png(&up))
        })
        .collect()
}

/// One frame short.
fn short(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut v = nearest(req);
    v.pop();
    v
}

/// One frame too many (a well-formed next frame).
fn extra(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut v = nearest(req);
    if let Some(last) = v.last().cloned() {
        v.push((format!("up-src-{:06}.png", v.len()), last.1));
    }
    v
}

/// The input frames back at their own size (not enlarged).
fn same_size(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    req.inputs.iter().map(|p| (format!("up-{}", Path::new(p).file_name().unwrap().to_string_lossy()), std::fs::read(p).unwrap())).collect()
}

/// The last frame is no picture.
fn junk(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut v = nearest(req);
    if let Some(f) = v.last_mut() {
        f.1 = b"not a png".to_vec();
    }
    v
}

/// The first frame named so it would leave the job folder.
fn escaping(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut v = nearest(req);
    if let Some(f) = v.first_mut() {
        f.0 = format!("../{}", f.0);
    }
    v
}

/// The fixture plus a video clip of a `frames`-frame clip `walk.y4m` at timeline 3 s playing
/// source frames 2 .. 2 + `play`, selected. The unsaved project's AI media go to
/// `<cache>/media`.
pub(in crate::ai) fn with_video_of(name: &str, script: Script, frames: usize, play: i64) -> (Fixture, ClipId, ItemId) {
    let mut f = fixture(name, script);
    f.s.ai.media_root = Some(f.cache.join("media"));
    std::fs::create_dir_all(&f.cache).unwrap();
    let path = f.cache.join("walk.y4m");
    y4m(&path, frames);
    let item = ItemId(f.s.execute("file.import", json!({"paths": [path.to_string_lossy()]})).unwrap()["items"][0].as_u64().unwrap());
    let seq = f.s.state.active_sequence.unwrap();
    let r = FrameRate::FPS_24;
    let clip =
        f.s.edit("Place", |pr, _| {
            let it = pr
                .make_track_item(item, TrackKind::Video, Tick(3 * filmcraft_time::TICKS_PER_SECOND), TimeRange::new(r.tick_of(2), r.tick_of(play)), r)
                .unwrap();
            let id = it.id;
            pr.sequence_mut(seq).unwrap().video_tracks[0].items.push(it);
            Ok(id)
        })
        .unwrap();
    f.s.state.selection = vec![clip];
    (f, clip, item)
}

/// [`with_video_of`] a 10-frame clip playing source frames 2..8 (6 frames).
pub(in crate::ai) fn with_video(name: &str, script: Script) -> (Fixture, ClipId, ItemId) {
    with_video_of(name, script, 10, 6)
}

pub(in crate::ai) fn clip_of(f: &Fixture, c: ClipId) -> filmcraft_project::TrackItem {
    f.s.active_sequence().unwrap().find_item(c).unwrap().1.clone()
}

/// A clip as JSON (its "auto" points are NaN, which is never equal to itself).
pub(in crate::ai) fn same(a: &filmcraft_project::TrackItem, b: &filmcraft_project::TrackItem) -> bool {
    serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap()
}

/// Every file under `dir` (links not followed).
pub(in crate::ai) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if std::fs::symlink_metadata(&p).unwrap().is_dir() {
            out.extend(files_under(&p));
        } else {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// The files in the AI cache's job folders (`<cache>/AI/<project>/<job>/…`).
pub(in crate::ai) fn cache_files(f: &Fixture) -> Vec<PathBuf> {
    let ai = f.cache.join("AI");
    files_under(&ai).into_iter().filter(|p| p.strip_prefix(&ai).is_ok_and(|r| r.components().count() >= 3)).collect()
}

/// The files in the unsaved project's AI media folder.
pub(in crate::ai) fn media_files(f: &Fixture) -> Vec<PathBuf> {
    files_under(&f.cache.join("media"))
}

/// Wait (bounded) until job `id` has its result, not applied yet.
pub(in crate::ai) fn ready(f: &Fixture, id: u64) {
    let t0 = std::time::Instant::now();
    while !f.s.ai.jobs.iter().any(|j| j.job == id && j.outcome.lock().unwrap().is_some()) {
        assert!(t0.elapsed() < Duration::from_secs(30), "job {id} never got its result");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Wait (bounded) until the helper was asked.
pub(in crate::ai) fn helper_started(f: &Fixture) {
    let t0 = std::time::Instant::now();
    while f.helper.started().is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(30), "the helper was never asked");
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(in crate::ai) fn job_of(r: &Value) -> u64 {
    r["job"].as_u64().unwrap()
}

fn helper(name: &str, write: filmcraft_sidecar::fake::Writer) -> (Fixture, ClipId, ItemId) {
    with_video(name, Script { features: vec!["upscale".into()], result: ResultMode::Custom(write), ..Default::default() })
}

fn slow(name: &str, steps: u32) -> (Fixture, ClipId, ItemId) {
    with_video(name, Script { features: vec!["upscale".into()], steps, result: ResultMode::Custom(nearest), ..Default::default() })
}

fn edit_clip(f: &mut Fixture, clip: ClipId, edit: impl FnOnce(&mut filmcraft_project::TrackItem)) {
    let seq = f.s.state.active_sequence.unwrap();
    f.s.edit("Edit", |pr, _| {
        edit(pr.sequence_mut(seq).unwrap().video_tracks[0].items.iter_mut().find(|i| i.id == clip).unwrap());
        Ok(())
    })
    .unwrap();
}

pub(in crate::ai) fn edit_media(f: &mut Fixture, item: ItemId, edit: impl FnOnce(&mut filmcraft_project::MediaClip)) {
    f.s.edit("Edit", |pr, _| {
        if let Some(filmcraft_project::ItemKind::Media(m)) = pr.item_mut(item).map(|i| &mut i.kind) {
            edit(m);
        }
        Ok(())
    })
    .unwrap();
}

fn media_path(f: &Fixture, item: ItemId) -> String {
    match &f.s.project.item(item).and_then(|i| i.as_media()).unwrap().media {
        filmcraft_project::MediaRef::File { path } => path.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_clip_is_relinked_to_its_upscaled_frames_in_one_undo_step() {
    let (mut f, clip, item) = helper("up-relink", nearest);
    let seq = f.s.state.active_sequence.unwrap();
    f.s.edit("Motion", |pr, _| {
        let it = pr.sequence_mut(seq).unwrap().video_tracks[0].items.iter_mut().find(|i| i.id == clip).unwrap();
        let m = it.effect_mut("motion").unwrap();
        m.param_mut("scale").unwrap().value = filmcraft_project::ParamValue::Float(150.0);
        Ok(())
    })
    .unwrap();
    let before = clip_of(&f, clip);
    let undo = f.s.history.undo.len();
    let r = f.s.execute("ai.upscale", json!({"factor": 4, "wait": true})).unwrap();
    assert_eq!(r["applied"], true, "{r}");
    let req = f.helper.started()[0].clone();
    // only the 6 frames the clip plays, decoded by FilmCraft (frame 2 first)
    assert_eq!((req.kind.as_str(), req.inputs.len(), req.params["factor"].as_u64(), req.params["backend"].as_str()), ("upscale", 6, Some(4), Some("lanczos")));
    assert!(req.params["needBytes"].as_u64().is_some_and(|n| n > 0), "the helper is told how much disk the result needs");
    let after = clip_of(&f, clip);
    assert_ne!(after.item, item);
    assert_eq!((after.start, after.duration, after.speed, after.reverse), (before.start, before.duration, before.speed, before.reverse));
    let r24 = FrameRate::FPS_24;
    assert_eq!(after.source_in, before.source_in - r24.tick_of(2), "media time 0 is source frame 2");
    // the picture keeps its size: Scale divided by the factor
    assert_eq!(after.effect("motion").unwrap().f64_at("scale", Tick::ZERO), 37.5);
    let m = f.s.project.item(after.item).and_then(|i| i.as_media()).unwrap();
    let v = m.info.video.as_ref().unwrap();
    assert_eq!((v.width, v.height, v.frame_rate.sane()), (256, 144, r24));
    assert_eq!(m.info.duration, r24.tick_of(6));
    let path = media_path(&f, after.item);
    assert!(path.contains("AI Media") && !Path::new(&path).starts_with(f.cache.join("AI")), "published out of the cache: {path}");
    // frame k of the result is source frame 2 + k: its square sits at 4 * (2 + k) * 4
    let dir = Path::new(&path).parent().unwrap().to_path_buf();
    for k in 0..6u32 {
        let (x, size) = square_x(&std::fs::read(dir.join(format!("up-src-{k:06}.png"))).unwrap());
        assert_eq!((x, size), (16 * (2 + k), (256, 144)), "frame {k}");
    }
    assert!(cache_files(&f).is_empty(), "nothing left in the cache: {:?}", cache_files(&f));
    assert_eq!(f.s.history.undo.len(), undo + 1);
    assert_eq!(f.s.history.undo.last().unwrap().0, "Upscale");
    let applied = clip_of(&f, clip);
    f.s.execute("edit.undo", json!({})).unwrap();
    assert!(same(&clip_of(&f, clip), &before));
    assert!(f.s.project.item(applied.item).is_none(), "undo removes the import");
    assert_eq!(files_under(&dir).len(), 6, "the frames stay for redo");
    f.s.execute("edit.redo", json!({})).unwrap();
    assert!(same(&clip_of(&f, clip), &applied), "redo relinks it again");
    assert!(f.s.project.item(applied.item).is_some());
}

/// Undo and redo, a prune of the whole cache, save and reopen: the upscaled clip keeps its media,
/// next to the saved project and outside the cache.
#[test]
fn upscaled_media_outlive_the_cache_through_save_and_reopen() {
    let (mut f, clip, item) = helper("up-reopen", nearest);
    let path = f.cache.join("project").join("p.fcproj");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
    f.s.execute("ai.upscale", json!({"wait": true})).unwrap();
    let up = clip_of(&f, clip).item;
    assert_ne!(up, item);
    let first = media_path(&f, up);
    assert!(Path::new(&first).starts_with(path.parent().unwrap()), "next to the saved project: {first}");
    super::super::prune_cache(&f.cache.join("AI"), 0, &[], Duration::ZERO);
    f.s.execute("edit.undo", json!({})).unwrap();
    f.s.execute("edit.redo", json!({})).unwrap();
    f.s.execute("file.save", json!({})).unwrap();
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    let after = clip_of(&f, clip);
    assert_eq!(after.item, up, "the saved project shows the result");
    let m = f.s.project.item(up).and_then(|i| i.as_media()).unwrap();
    assert!(!m.offline, "and its media are there");
    assert_eq!(m.info.video.as_ref().map(|v| (v.width, v.height)), Some((128, 72)));
    let dir = Path::new(&first).parent().unwrap();
    assert_eq!(files_under(dir).len(), 6);
    // it renders: the frame under the playhead decodes from the published files
    f.s.set_playhead(after.start);
    assert!(f.s.render_program(1.0).is_some());
}

#[test]
fn bad_stale_and_cancelled_results_change_nothing() {
    let (mut f, _, _) = helper("up-short", short);
    super::super::ensure_project_id(&mut f.s);
    let before = snapshot(&f.s);
    let e = f.s.execute("ai.upscale", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("wrote no up-src-000005.png"), "{e}");
    assert_eq!(snapshot(&f.s), before);
    for p in [json!({"factor": 3}), json!({"factor": "x"}), json!({"factor": 8}), json!({"clip": "x"})] {
        assert!(f.s.execute("ai.upscale", p.clone()).is_err(), "{p}");
    }
    assert_eq!(f.helper.started().len(), 1, "bad parameters never reach the helper");

    let (mut g, clip, item) = slow("up-stale", 3);
    let id = job_of(&g.s.execute("ai.upscale", json!({})).unwrap());
    let seq = g.s.state.active_sequence.unwrap();
    g.s.edit("Move", |pr, _| {
        pr.sequence_mut(seq).unwrap().video_tracks[0].items.iter_mut().find(|i| i.id == clip).unwrap().start = Tick(9 * filmcraft_time::TICKS_PER_SECOND);
        Ok(())
    })
    .unwrap();
    finish(&mut g.s, id);
    assert!(job_error(&g.s, id).is_some_and(|e| e.contains("changed")), "{:?}", job_error(&g.s, id));
    assert_eq!(clip_of(&g, clip).item, item);
    assert!(media_files(&g).is_empty(), "a stale result leaves the media folder: {:?}", media_files(&g));

    // an effect in source pixels added while the job runs: the result is stale too
    let (mut g, clip, item) = slow("up-stale-fx", 3);
    let id = job_of(&g.s.execute("ai.upscale", json!({})).unwrap());
    let blur = filmcraft_project::find_effect("gaussian_blur").unwrap().instance();
    edit_clip(&mut g, clip, |it| it.effects.push(blur));
    finish(&mut g.s, id);
    assert!(job_error(&g.s, id).is_some_and(|e| e.contains("changed")), "{:?}", job_error(&g.s, id));
    assert_eq!(clip_of(&g, clip).item, item);

    let (mut h, clip, item) = slow("up-cancel", 100_000);
    let id = job_of(&h.s.execute("ai.upscale", json!({})).unwrap());
    helper_started(&h);
    h.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    finish(&mut h.s, id);
    assert_eq!(job_error(&h.s, id).as_deref(), Some("stopped"));
    assert_eq!(clip_of(&h, clip).item, item);
    assert!(cache_files(&h).is_empty() && media_files(&h).is_empty(), "a cancelled job leaves no frames: {:?} {:?}", cache_files(&h), media_files(&h));
}

/// A cancel, or a replaced project, wins at every stage: while the frames are decoded, while the
/// helper works, and with the result ready (already published): nothing is applied, a job without
/// a result leaves no files, and a ready result goes back to the cache, its media folder removed.
#[test]
fn a_cancel_or_a_replaced_project_wins_and_leaves_no_frames() {
    for replace in [false, true] {
        let stop = |f: &mut Fixture, id: u64| {
            if replace {
                f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
            } else {
                f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
            }
        };
        // while the helper works (the decoded frames are in the job folder)
        let (mut f, clip, item) = slow("up-stop-helper", 100_000);
        let id = job_of(&f.s.execute("ai.upscale", json!({})).unwrap());
        helper_started(&f);
        stop(&mut f, id);
        finish(&mut f.s, id);
        assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"), "replace {replace}");
        assert!(cache_files(&f).is_empty(), "replace {replace}: the decoded frames went: {:?}", cache_files(&f));
        assert!(media_files(&f).is_empty(), "replace {replace}");
        if !replace {
            assert_eq!(clip_of(&f, clip).item, item);
        }

        // with the result ready and published
        let (mut f, clip, item) = helper("up-stop-ready", nearest);
        super::super::ensure_project_id(&mut f.s);
        let before = snapshot(&f.s);
        let id = job_of(&f.s.execute("ai.upscale", json!({})).unwrap());
        ready(&f, id);
        assert_eq!(media_files(&f).len(), 6, "published off the UI thread");
        stop(&mut f, id);
        finish(&mut f.s, id);
        let e = job_error(&f.s, id).unwrap_or_default();
        assert!(e.contains("not applied"), "replace {replace}: {e}");
        assert!(media_files(&f).is_empty(), "replace {replace}: the media folder went: {:?}", media_files(&f));
        assert_eq!(cache_files(&f).iter().filter(|p| p.to_string_lossy().contains("up-src-")).count(), 6, "kept in the cache");
        if replace {
            assert!(f.s.project.items.values().all(|i| !i.name.starts_with("up-src-")), "nothing reached the new project");
        } else {
            assert_eq!(snapshot(&f.s), before);
            assert_eq!(clip_of(&f, clip).item, item);
        }
    }
    // while the frames are decoded: a cancel before the helper is asked (a long clip, cancelled
    // straight away) never reaches the helper
    let (mut f, _, _) = with_video_of("up-stop-prepare", Script { features: vec!["upscale".into()], ..Default::default() }, 2_000, 1_990);
    let id = job_of(&f.s.execute("ai.upscale", json!({})).unwrap());
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    finish(&mut f.s, id);
    assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"));
    assert!(f.helper.started().is_empty(), "the helper was never asked");
    assert!(cache_files(&f).is_empty() && media_files(&f).is_empty(), "{:?} {:?}", cache_files(&f), media_files(&f));
}

/// Results the job's thread rejects: a frame short or too many, frames of the wrong size, a frame
/// that is no picture, a file over the job's bound, a name outside the job folder. Each fails with
/// its reason; the project, its undo history and the disk are as before.
#[test]
fn wrong_count_size_or_oversized_results_change_nothing_and_leave_no_frames() {
    let cases: [(&str, ResultMode, &str); 6] = [
        ("short", ResultMode::Custom(short), "wrote no up-src-000005.png"),
        ("extra", ResultMode::Custom(extra), "7 files (at most 6)"),
        ("size", ResultMode::Custom(same_size), "is 64x36, not 128x72"),
        ("junk", ResultMode::Custom(junk), "does not decode"),
        ("oversized", ResultMode::Oversize(64 << 20), "larger than"),
        ("escaping", ResultMode::Custom(escaping), "outside"),
    ];
    for (name, result, want) in cases {
        let (mut f, clip, item) = with_video(&format!("up-bad-{name}"), Script { features: vec!["upscale".into()], result, ..Default::default() });
        super::super::ensure_project_id(&mut f.s);
        let (before, undo) = (snapshot(&f.s), f.s.history.undo.len());
        let e = f.s.execute("ai.upscale", json!({"wait": true})).unwrap_err().to_string();
        assert!(e.contains(want), "{name}: {e}");
        assert_eq!(snapshot(&f.s), before, "{name}");
        assert_eq!(f.s.history.undo.len(), undo, "{name}");
        assert_eq!(clip_of(&f, clip).item, item, "{name}");
        assert!(cache_files(&f).is_empty(), "{name}: no frames left in the cache: {:?}", cache_files(&f));
        assert!(media_files(&f).is_empty(), "{name}: no frames left in the AI media folder: {:?}", media_files(&f));
    }
}

#[test]
fn upscale_refuses_masks_and_says_why_it_is_disabled() {
    let (mut f, clip, _) = helper("up-mask", nearest);
    let seq = f.s.state.active_sequence.unwrap();
    f.s.edit("Mask", |pr, _| {
        let it = pr.sequence_mut(seq).unwrap().video_tracks[0].items.iter_mut().find(|i| i.id == clip).unwrap();
        let m = filmcraft_project::mask::Mask::new(
            "Mask (1)",
            filmcraft_project::mask::MaskPath::ellipse(filmcraft_geom::Vec2::new(32.0, 18.0), filmcraft_geom::Vec2::new(8.0, 8.0)),
        );
        it.effect_mut("opacity").unwrap().masks.push(m);
        Ok(())
    })
    .unwrap();
    let e = f.s.execute("ai.upscale", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("masks"), "{e}");
    assert!(f.helper.started().is_empty());
    // gating: a helper without the feature, and the fixture's generated clip only
    let (g, _, _) = with_video("up-gate", Script::default());
    assert!(reason(&g.s, "ai.upscale").contains("does not provide `upscale`"));
    let mut h = fixture("up-gate2", Script { features: vec!["upscale".into()], ..Default::default() });
    h.s.state.selection = vec![];
    assert_eq!(reason(&h.s, "ai.upscale"), "select a video clip in the timeline");
}

#[test]
fn the_anchor_follows_with_scale_to_frame_size_a_missing_motion_is_added_and_a_turned_off_one_refused() {
    use filmcraft_project::ParamValue;
    // Scale to Frame Size: the fit follows the new size, so Scale stays; the anchor (source
    // pixels) is multiplied, its keyframes too; the alpha interpretation is carried over
    let (mut f, clip, item) = helper("up-fit", nearest);
    edit_media(&mut f, item, |m| m.interpret.ignore_alpha = true);
    edit_clip(&mut f, clip, |it| {
        it.scale_to_frame = true;
        let m = it.effect_mut("motion").unwrap();
        m.param_mut("scale").unwrap().value = ParamValue::Float(80.0);
        let a = m.param_mut("anchor").unwrap();
        a.value = ParamValue::Vec2(filmcraft_geom::Vec2::new(10.0, 5.0));
        a.keyframes.push(filmcraft_project::keyframe::Keyframe::new(FrameRate::FPS_24.tick_of(3), ParamValue::Vec2(filmcraft_geom::Vec2::new(12.0, 6.0))));
    });
    f.s.execute("ai.upscale", json!({"factor": 4, "wait": true})).unwrap();
    let after = clip_of(&f, clip);
    assert!(after.scale_to_frame);
    assert_eq!(after.effect("motion").unwrap().f64_at("scale", Tick::ZERO), 80.0, "Scale untouched under the fit");
    let a = after.effect("motion").unwrap().param("anchor").unwrap();
    assert_eq!(a.value, ParamValue::Vec2(filmcraft_geom::Vec2::new(40.0, 20.0)));
    let k = &a.keyframes[0];
    assert_eq!(k.value, ParamValue::Vec2(filmcraft_geom::Vec2::new(48.0, 24.0)));
    let m = f.s.project.item(after.item).and_then(|i| i.as_media()).unwrap();
    assert!(m.interpret.ignore_alpha && !m.interpret.invert_alpha, "Ignore Alpha carried to the result");

    // a clip without a Motion effect gets one at 100 / factor %
    let (mut g, clip, _) = helper("up-nomotion", nearest);
    edit_clip(&mut g, clip, |it| it.effects.retain(|e| e.effect != "motion"));
    g.s.execute("ai.upscale", json!({"factor": 2, "wait": true})).unwrap();
    let after = clip_of(&g, clip);
    let m = after.effect("motion").expect("Motion added");
    assert!(m.enabled && m.f64_at("scale", Tick::ZERO) == 50.0);

    // Motion turned off: its 100 % would show the result larger; refused before anything runs
    let (mut h, clip, item) = helper("up-motionoff", nearest);
    edit_clip(&mut h, clip, |it| it.effect_mut("motion").unwrap().enabled = false);
    let e = h.s.execute("ai.upscale", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("Motion is turned off"), "{e}");
    assert!(h.helper.started().is_empty() && clip_of(&h, clip).item == item);
}

#[test]
fn effects_in_source_pixels_and_unsafe_sources_are_refused_before_anything_runs() {
    let (mut f, clip, item) = helper("up-fx", nearest);
    let refused = |f: &mut Fixture, want: &str| {
        let e = f.s.execute("ai.upscale", json!({"wait": true})).unwrap_err().to_string();
        assert!(e.contains(want), "{want}: {e}");
        assert!(f.helper.started().is_empty());
    };
    let add = |f: &mut Fixture, id: &str, set: &[(&str, f64)]| {
        let mut e = filmcraft_project::find_effect(id).unwrap().instance();
        for (k, v) in set {
            e.param_mut(k).unwrap().value = filmcraft_project::ParamValue::Float(*v);
        }
        edit_clip(f, clip, |it| it.effects.push(e));
    };
    add(&mut f, "gaussian_blur", &[("blurriness", 8.0)]);
    refused(&mut f, "Gaussian Blur");
    // turned off, it is ignored; Lumetri with Sharpen is pixel-space
    edit_clip(&mut f, clip, |it| it.effects.iter_mut().filter(|e| e.effect == "gaussian_blur").for_each(|e| e.enabled = false));
    add(&mut f, "lumetri", &[("sharpen", 20.0)]);
    refused(&mut f, "Sharpen");
    // colour work only (Lumetri without Sharpen, Brightness & Contrast): accepted
    edit_clip(&mut f, clip, |it| {
        for e in it.effects.iter_mut().filter(|e| e.effect == "lumetri") {
            e.param_mut("sharpen").unwrap().value = filmcraft_project::ParamValue::Float(0.0);
        }
    });
    add(&mut f, "brightness_contrast", &[("brightness", 10.0)]);
    // a colour space set in Interpret Footage, an image-sequence source: refused
    edit_media(&mut f, item, |m| m.interpret.color_space = Some(filmcraft_color::ColorSpace::Rec2020));
    refused(&mut f, "Interpret Footage sets a colour space");
    edit_media(&mut f, item, |m| {
        m.interpret.color_space = None;
        m.info.kind = filmcraft_media::MediaKind::ImageSequence;
    });
    refused(&mut f, "image-sequence sources");
    edit_media(&mut f, item, |m| m.info.kind = filmcraft_media::MediaKind::Movie);
    // with proxies on, the full-resolution frames are decoded, not the (smaller) proxy's
    let proxy = f.cache.join("proxy.y4m");
    std::fs::write(&proxy, b"YUV4MPEG2 W32 H18 F24:1 Ip A1:1 C420jpeg\n").unwrap();
    edit_media(&mut f, item, |m| m.proxy = Some(filmcraft_project::MediaRef::File { path: proxy.to_string_lossy().to_string() }));
    f.s.media.set_use_proxies(true);
    let r = f.s.execute("ai.upscale", json!({"wait": true})).unwrap();
    assert_eq!(r["applied"], true, "{r}");
    let png = std::fs::read(&f.helper.started()[0].inputs[0]).ok();
    assert!(png.is_none(), "inputs are removed once the helper is done");
    assert_eq!(clip_of(&f, clip).effects.iter().filter(|e| e.effect == "brightness_contrast").count(), 1);
}

#[test]
fn too_long_a_job_is_refused_and_a_failed_job_leaves_no_frames() {
    let (mut f, _, _) = helper("up-cost", nearest);
    f.s.ai.limits.timeout = Duration::from_millis(100);
    let e = f.s.execute("ai.upscale", json!({"factor": 4})).unwrap_err().to_string();
    assert!(e.contains("more than a job may run"), "{e}");
    assert!(f.helper.started().is_empty());
    let e = super::check_cost("Clip", super::MAX_JOB_BYTES + 1, 1.0, Duration::from_secs(10)).unwrap_err().to_string();
    assert!(e.contains("GB of disk"), "{e}");
    assert_eq!(super::duration_text(3.0 * 3600.0 + 1200.0), "about 3 h 20 min");

    // a result the job's thread rejects (one frame short): no frame stays in the cache or in the
    // project's AI media folder
    let (mut g, clip, item) = helper("up-leftovers", short);
    let r = g.s.execute("ai.upscale", json!({})).unwrap();
    let (id, dir) = (job_of(&r), PathBuf::from(r["outDir"].as_str().unwrap()));
    finish(&mut g.s, id);
    assert!(job_error(&g.s, id).is_some_and(|e| e.contains("up-src-000005.png")), "{:?}", job_error(&g.s, id));
    assert!(files_under(&dir).is_empty(), "no frames left in {}", dir.display());
    assert!(media_files(&g).is_empty(), "no frames left in the AI media folder: {:?}", media_files(&g));
    assert_eq!(clip_of(&g, clip).item, item);
}

/// Frame count, result size and disk use are checked before anything runs: the helper is never
/// asked and no folder is made.
#[test]
fn the_output_is_bounded_before_the_job_starts() {
    let r24 = FrameRate::FPS_24;
    let cases: [(&str, i64, (u32, u32), u32, &str); 4] = [
        ("frames", super::MAX_FRAMES + 1, (64, 36), 2, "at most 3000 are processed"),
        ("size", 10, (3_841, 2_160), 2, "at most 7680x4320"),
        ("size4", 10, (1_921, 1_080), 4, "at most 7680x4320"),
        ("disk", super::MAX_FRAMES, (3_840, 2_160), 2, "GB of disk"),
    ];
    for (name, frames, size, factor, want) in cases {
        let (mut f, clip, item) = helper(&format!("up-bound-{name}"), nearest);
        super::super::ensure_project_id(&mut f.s);
        // the media claims to be that long and large; nothing is decoded before the refusal
        edit_media(&mut f, item, |m| {
            m.info.duration = r24.tick_of(frames + 2);
            if let Some(v) = m.info.video.as_mut() {
                (v.width, v.height) = size;
            }
        });
        edit_clip(&mut f, clip, |it| it.duration = r24.tick_of(frames));
        let before = snapshot(&f.s);
        let e = f.s.execute("ai.upscale", json!({"factor": factor, "wait": true})).unwrap_err().to_string();
        assert!(e.contains(want), "{name}: {e}");
        assert!(f.helper.started().is_empty(), "{name}: the helper was never asked");
        assert_eq!(snapshot(&f.s), before, "{name}");
        assert!(!f.cache.join("AI").exists() && !f.cache.join("media").exists(), "{name}: no folder made");
    }
}

#[test]
fn applying_reads_no_files() {
    // the job's thread opens the result; once it is ready the frames can vanish from disk and the
    // apply (on the UI thread) still works, because it only edits the project
    let (mut f, clip, item) = helper("up-noio", nearest);
    let id = job_of(&f.s.execute("ai.upscale", json!({})).unwrap());
    ready(&f, id);
    let dir = f.s.ai.jobs[0].media.as_ref().unwrap().path();
    let moved = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect::<Vec<_>>();
    assert_eq!(moved.len(), 6);
    let parked = f.cache.join("parked");
    std::fs::create_dir_all(&parked).unwrap();
    for p in &moved {
        std::fs::rename(p, parked.join(p.file_name().unwrap())).unwrap();
    }
    finish(&mut f.s, id);
    assert_eq!(job_error(&f.s, id), None);
    assert_ne!(clip_of(&f, clip).item, item);
}
