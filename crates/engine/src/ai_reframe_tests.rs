//! `ai.reframe` against the fake helper: the clip's Auto Reframe follows the helper's crop path
//! (Framing Follow Path), one undo step, a still subject, hostile results, refused clips, a stale
//! result, cancel, a replaced project, save and reopen, and the rendered picture.

use filmcraft_geom::Vec2;
use filmcraft_media::generators::GeneratorSource;
use filmcraft_media::{DemoScene, Generator};
use filmcraft_project::{EffectInstance, Keyframe, Mask, MaskMode, MaskPath, Param, ParamValue};
use filmcraft_render::{RenderOptions, SourceMap};
use filmcraft_sidecar::JobRequest;
use filmcraft_sidecar::fake::{ResultMode, Script};
use filmcraft_time::{FrameRate, TICKS_PER_SECOND, Tick};
use serde_json::json;

use super::super::NOT_CONNECTED;
use super::super::tests::{Fixture, finish, fixture, job_error, reason, snapshot};

/// The fixture's media is 64 x 36; a 9:16 crop of it is 20.25 x 36.
const CW: f64 = 36.0 * 9.0 / 16.0;
/// The thinning tolerance in source pixels: 0.25 sequence pixels at 36 / 20.25 sequence pixels
/// per source pixel.
const TOL: f64 = 0.25 * CW / 36.0;

fn times(req: &JobRequest) -> Vec<f64> {
    req.params["times"].as_array().unwrap().iter().map(|t| t.as_f64().unwrap()).collect()
}

fn result(centers: Vec<[f64; 2]>) -> Vec<(String, Vec<u8>)> {
    let v = json!({"source": [64, 36], "crop": [CW, 36.0], "centers": centers, "subject": {"index": 0, "tracks": 1, "coverage": 1.0}});
    vec![("reframe.json".into(), serde_json::to_vec(&v).unwrap())]
}

fn moving_x(t: f64) -> f64 {
    (12.0 + 10.0 * t).clamp(CW / 2.0, 64.0 - CW / 2.0)
}

/// The subject moves right at 10 px/s from x = 12.
fn moving(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    result(times(req).iter().map(|t| [moving_x(*t), 18.0]).collect())
}

fn still(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    result(times(req).iter().map(|_| [30.0, 18.0]).collect())
}

fn short(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    result(times(req).iter().skip(1).map(|_| [30.0, 18.0]).collect())
}

/// A 9:16 sequence (36 x 64) over the fixture's 64 x 36 clip, with a helper that offers reframe.
fn vertical(name: &str, write: filmcraft_sidecar::fake::Writer) -> Fixture {
    vertical_with(name, Script { features: vec!["echo".into(), "reframe".into()], result: ResultMode::Custom(write), ..Default::default() })
}

fn vertical_with(name: &str, script: Script) -> Fixture {
    let mut f = fixture(name, script);
    let seq = f.s.state.active_sequence.unwrap();
    let q = std::sync::Arc::make_mut(&mut f.s.project).sequence_mut(seq).unwrap();
    q.settings.width = 36;
    q.settings.height = 64;
    f
}

fn motion(f: &Fixture) -> EffectInstance {
    let q = f.s.active_sequence().unwrap();
    q.find_item(f.clip).unwrap().1.effect("motion").unwrap().clone()
}

fn reframes(f: &Fixture) -> Vec<EffectInstance> {
    let q = f.s.active_sequence().unwrap();
    q.find_item(f.clip).unwrap().1.effects.iter().filter(|e| e.effect == "auto_reframe").cloned().collect()
}

fn reframe(f: &Fixture) -> EffectInstance {
    let r = reframes(f);
    assert_eq!(r.len(), 1, "one Auto Reframe on the clip");
    r.into_iter().next().unwrap()
}

fn choice(e: &EffectInstance, id: &str) -> Option<u32> {
    match e.param(id).map(|p| &p.value) {
        Some(ParamValue::Choice(c)) => Some(*c),
        _ => None,
    }
}

fn media_time(t: f64) -> Tick {
    Tick((t * TICKS_PER_SECOND as f64).round() as i64)
}

#[test]
fn the_crop_follows_the_subject_in_one_undo_step() {
    let mut f = vertical("rf-move", moving);
    let undo = f.s.history.undo.len();
    let motion_before = serde_json::to_value(motion(&f)).unwrap();
    let r = f.s.execute("ai.reframe", json!({"wait": true, "detector": "brightest"})).unwrap();
    assert_eq!(r["applied"], true, "{r}");
    let req = f.helper.started()[0].clone();
    assert_eq!(req.kind, "reframe");
    assert_eq!(req.inputs, ["/media/interview.mov"]);
    // 2 s at 6 samples a second, the sequence's aspect, the parameters
    assert_eq!(times(&req).len(), 12);
    assert_eq!(req.params["aspect"], json!([36.0, 64.0]));
    assert_eq!(req.params["detector"], "brightest");
    let e = reframe(&f);
    assert!(e.enabled);
    assert_eq!(choice(&e, "framing"), Some(1), "Follow Path");
    assert_eq!(choice(&e, "aspect"), Some(0), "Target Aspect Sequence");
    // the helper's crop is the full-height window of the sequence's aspect: Reframe Zoom 100 %
    assert!((e.f64_at("zoom", Tick::ZERO) - 100.0).abs() < 1e-9);
    // every sample lands within the thinning tolerance of the crop path, in source pixels
    for t in times(&req) {
        let got = e.vec2_at("path", media_time(t));
        assert!((got.x - moving_x(t)).abs() <= TOL + 1e-9 && (got.y - 18.0).abs() < 1e-9, "{t}: {got:?}");
    }
    let keys = e.param("path").unwrap().keyframes.len();
    assert!((2..12).contains(&keys), "straight runs are thinned: {keys} keyframes");
    // Motion stays the user's
    assert_eq!(serde_json::to_value(motion(&f)).unwrap(), motion_before);
    assert_eq!(f.s.history.undo.len(), undo + 1);
    assert_eq!(f.s.history.undo.last().unwrap().0, "Auto Reframe");
    let applied = snapshot(&f.s);
    f.s.execute("edit.undo", json!({})).unwrap();
    assert!(reframes(&f).is_empty(), "undo takes the added Auto Reframe away");
    f.s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(snapshot(&f.s), applied, "redo brings the same result back");
}

#[test]
fn a_still_subject_gives_a_still_frame() {
    let mut f = vertical("rf-still", still);
    f.s.execute("ai.reframe", json!({"wait": true})).unwrap();
    let p: Param = reframe(&f).param("path").unwrap().clone();
    assert!(p.keyframes.len() <= 2, "{} keyframes", p.keyframes.len());
    let first = p.keyframes[0].value.clone();
    assert!(p.keyframes.iter().all(|k| k.value == first));
    let ParamValue::Vec2(v) = first else { panic!("not a point") };
    assert!((v.x - 30.0).abs() < 1e-9 && (v.y - 18.0).abs() < 1e-9);
}

#[test]
fn a_bad_result_changes_nothing() {
    let mut f = vertical("rf-bad", short);
    super::super::ensure_project_id(&mut f.s);
    let before = snapshot(&f.s);
    let undo = f.s.history.undo.len();
    let e = f.s.execute("ai.reframe", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("one centre per sample"), "{e}");
    assert_eq!(snapshot(&f.s), before);
    assert_eq!(f.s.history.undo.len(), undo);
}

fn not_json(_: &JobRequest) -> Vec<(String, Vec<u8>)> {
    vec![("reframe.json".into(), b"{\"source\": [64, 36], \"crop\": ".to_vec())]
}
fn other_source(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let v = json!({"source": [128, 72], "crop": [40.5, 72.0], "centers": times(req).iter().map(|_| [64.0, 36.0]).collect::<Vec<_>>()});
    vec![("reframe.json".into(), serde_json::to_vec(&v).unwrap())]
}
fn outside(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    result(times(req).iter().map(|_| [500.0, 18.0]).collect())
}
fn not_a_number(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let v = json!({"source": [64, 36], "crop": [CW, 36.0], "centers": times(req).iter().map(|_| json!(["x", 18.0])).collect::<Vec<_>>()});
    vec![("reframe.json".into(), serde_json::to_vec(&v).unwrap())]
}
fn too_many(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    result(times(req).iter().chain(times(req).iter()).map(|_| [30.0, 18.0]).collect())
}
fn crop_too_big(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let v = json!({"source": [64, 36], "crop": [40.5, 72.0], "centers": times(req).iter().map(|_| [32.0, 18.0]).collect::<Vec<_>>()});
    vec![("reframe.json".into(), serde_json::to_vec(&v).unwrap())]
}
fn crop_too_small(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    // a 9:16 crop a fifth of the window: more zoom than Reframe Zoom has
    let v = json!({"source": [64, 36], "crop": [CW / 5.0, 36.0 / 5.0], "centers": times(req).iter().map(|_| [32.0, 18.0]).collect::<Vec<_>>()});
    vec![("reframe.json".into(), serde_json::to_vec(&v).unwrap())]
}
fn oversized(_: &JobRequest) -> Vec<(String, Vec<u8>)> {
    vec![("reframe.json".into(), vec![b' '; (64 << 20) + 1])]
}
fn other_name(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut r = still(req);
    r[0].0 = "crop.json".into();
    r
}

/// Every malformed or hostile result is refused with the reason, and the project and its history
/// stay as they were.
#[test]
fn hostile_results_change_nothing() {
    let rows: [(&str, ResultMode, &str); 12] = [
        ("not json", ResultMode::Custom(not_json), "reframe.json"),
        ("another frame size", ResultMode::Custom(other_source), "another frame size"),
        ("a centre outside", ResultMode::Custom(outside), "outside the frame"),
        ("a centre that is not a number", ResultMode::Custom(not_a_number), "outside the frame"),
        ("more centres than samples", ResultMode::Custom(too_many), "one centre per sample"),
        ("a crop larger than the frame", ResultMode::Custom(crop_too_big), "does not fit"),
        ("a crop smaller than the zoom can show", ResultMode::Custom(crop_too_small), "Reframe Zoom"),
        ("an oversized file", ResultMode::Custom(oversized), "reframe.json"),
        ("another file name", ResultMode::Custom(other_name), "no reframe.json"),
        ("a file that is not there", ResultMode::Missing, ""),
        ("a file outside the job folder", ResultMode::Outside, ""),
        ("a helper error", ResultMode::Fail("no person found".into()), "no person found"),
    ];
    for (name, mode, why) in rows {
        let mut f =
            vertical_with(&format!("rf-hostile-{}", name.replace(' ', "-")), Script { features: vec!["reframe".into()], result: mode, ..Default::default() });
        super::super::ensure_project_id(&mut f.s);
        let before = snapshot(&f.s);
        let undo = f.s.history.undo.len();
        let e = f.s.execute("ai.reframe", json!({"wait": true})).unwrap_err().to_string();
        assert!(e.contains(why), "{name}: {e}");
        assert_eq!(snapshot(&f.s), before, "{name}: nothing applied");
        assert_eq!(f.s.history.undo.len(), undo, "{name}: no undo step");
    }
}

#[test]
fn clips_it_cannot_reframe_are_refused() {
    let mut f = vertical("rf-refuse", still);
    let c = f.clip;
    f.s.execute("effects.setParam", json!({"clip": c.0, "effect": "motion", "param": "rotation", "value": 15.0})).unwrap();
    let e = f.s.execute("ai.reframe", json!({})).unwrap_err().to_string();
    assert!(e.contains("Rotation"), "{e}");
    assert!(f.helper.started().is_empty(), "refused before the helper is asked");
    // the crop fills the sequence frame: only the sequence's aspect makes sense
    for (aspect, ok) in [
        (json!("9:16"), true),
        (json!([36, 64]), true),
        (json!([4, 5]), false),
        (json!("16:9"), false),
        (json!("nine"), false),
        (json!([0, 1]), false),
        (json!(3), false),
    ] {
        let mut g = vertical("rf-aspect", still);
        let r = g.s.execute("ai.reframe", json!({"aspect": aspect, "wait": true}));
        assert_eq!(r.is_ok(), ok, "{aspect}: {r:?}");
    }
    // a rotation is refused even with Motion switched off
    let mut h = vertical("rf-off", still);
    let c = h.clip;
    h.s.execute("effects.setParam", json!({"clip": c.0, "effect": "motion", "param": "rotation", "value": 15.0})).unwrap();
    let seq = h.s.state.active_sequence.unwrap();
    h.s.edit("Motion off", |pr, _| {
        let q = pr.sequence_mut(seq).unwrap();
        q.video_tracks[0].items[0].effect_mut("motion").unwrap().enabled = false;
        Ok(())
    })
    .unwrap();
    let e = h.s.execute("ai.reframe", json!({})).unwrap_err().to_string();
    assert!(e.contains("Rotation"), "{e}");
    // two Auto Reframes: which one would carry the path is not clear
    let mut g = vertical("rf-two", still);
    for _ in 0..2 {
        g.s.execute("effects.apply", json!({"effect": "auto_reframe"})).unwrap();
    }
    let before = snapshot(&g.s);
    let e = g.s.execute("ai.reframe", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("more than one Auto Reframe"), "{e}");
    assert!(g.helper.started().is_empty());
    assert_eq!(snapshot(&g.s), before);
}

#[test]
fn reframe_needs_the_helper_the_feature_and_a_video_clip() {
    let mut s = crate::Session::default();
    s.ai.port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    s.execute("ai.status", json!({})).unwrap();
    assert_eq!(reason(&s, "ai.reframe"), NOT_CONNECTED);
    let e = s.execute("ai.reframe", json!({})).unwrap_err().to_string();
    assert!(e.contains("AI helper not running"), "{e}");
    let f = fixture("rf-gate", Script::default());
    assert!(reason(&f.s, "ai.reframe").contains("does not provide `reframe`"));
    let mut g = vertical("rf-gate2", still);
    assert!(g.s.is_enabled("ai.reframe"));
    g.s.state.selection.clear();
    assert_eq!(reason(&g.s, "ai.reframe"), "select a video clip in the timeline");
}

#[test]
fn a_motion_edit_during_the_job_drops_the_result() {
    let mut f = vertical("rf-stale", moving);
    let id = f.s.execute("ai.reframe", json!({})).unwrap()["job"].as_u64().unwrap();
    let c = f.clip;
    f.s.execute("effects.setParam", json!({"clip": c.0, "effect": "motion", "param": "scale", "value": 120.0})).unwrap();
    let before = snapshot(&f.s);
    finish(&mut f.s, id);
    assert!(job_error(&f.s, id).is_some_and(|e| e.contains("a target clip changed")), "{:?}", job_error(&f.s, id));
    assert!(reframes(&f).is_empty());
    assert_eq!(snapshot(&f.s), before);
}

#[test]
fn cancel_mid_reframe_changes_nothing() {
    let mut f =
        vertical_with("rf-cancel", Script { features: vec!["reframe".into()], steps: 100_000, result: ResultMode::Custom(still), ..Default::default() });
    let id = f.s.execute("ai.reframe", json!({})).unwrap()["job"].as_u64().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let before = snapshot(&f.s);
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    finish(&mut f.s, id);
    assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"));
    assert!(reframes(&f).is_empty());
    assert_eq!(snapshot(&f.s), before);
}

/// A cancel that arrives with the result already in (the helper finished, nothing applied yet)
/// still wins.
#[test]
fn a_cancel_after_the_helper_finished_still_wins() {
    let mut f = vertical("rf-late-cancel", still);
    let id = f.s.execute("ai.reframe", json!({})).unwrap()["job"].as_u64().unwrap();
    let t0 = std::time::Instant::now();
    while !f.s.ai.jobs.iter().any(|j| j.job == id && super::super::lock(&j.outcome).is_some()) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let before = snapshot(&f.s);
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    finish(&mut f.s, id);
    assert!(job_error(&f.s, id).is_some(), "the job does not report success");
    assert!(reframes(&f).is_empty());
    assert_eq!(snapshot(&f.s), before);
}

#[test]
fn a_replaced_project_gets_nothing() {
    let mut f = vertical_with("rf-replaced", Script { features: vec!["reframe".into()], steps: 20, result: ResultMode::Custom(moving), ..Default::default() });
    let id = f.s.execute("ai.reframe", json!({})).unwrap()["job"].as_u64().unwrap();
    f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    let before = snapshot(&f.s);
    finish(&mut f.s, id);
    assert!(job_error(&f.s, id).is_some(), "the job does not report success");
    assert_eq!(snapshot(&f.s), before, "nothing reaches the new project");
    assert!(f.s.history.undo.is_empty());
}

/// A path that curves: the thinned keyframes stay within the tolerance of every sample.
fn parabola_x(t: f64) -> f64 {
    (10.125 + 6.0 * t * t).clamp(CW / 2.0, 64.0 - CW / 2.0)
}
fn parabola(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    result(times(req).iter().map(|t| [parabola_x(*t), 18.0]).collect())
}

fn wrong_aspect(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let v = json!({"source": [64, 36], "crop": [30.0, 36.0], "centers": times(req).iter().map(|_| [32.0, 18.0]).collect::<Vec<_>>()});
    vec![("reframe.json".into(), serde_json::to_vec(&v).unwrap())]
}

/// Set the clip's timing on the fixture's 2 s of media.
fn timing(f: &mut Fixture, source_in: f64, speed: f64, reverse: bool) {
    let seq = f.s.state.active_sequence.unwrap();
    let tps = TICKS_PER_SECOND as f64;
    f.s.edit("Timing", |pr, _| {
        let it = &mut pr.sequence_mut(seq).unwrap().video_tracks[0].items[0];
        it.source_in = Tick((source_in * tps) as i64);
        it.speed = speed;
        it.reverse = reverse;
        it.duration = Tick(((2.0 - source_in) / speed * tps) as i64);
        Ok(())
    })
    .unwrap();
}

/// Forward, reversed, sped-up and trimmed clips: at every sample the path the effect evaluates
/// at the sample's media time (the time effects are evaluated at) is the crop centre the helper
/// reported, within the thinning tolerance.
#[test]
fn the_path_holds_the_crop_centre_for_any_clip_timing() {
    for (name, write, source_in, speed, reverse, fps) in [
        ("fwd", moving as filmcraft_sidecar::fake::Writer, 0.0, 1.0, false, 6.0),
        ("rev", moving, 0.0, 1.0, true, 6.0),
        ("fast", moving, 0.0, 2.0, false, 6.0),
        ("trim", moving, 0.5, 1.0, false, 6.0),
        ("curve", parabola, 0.0, 1.0, false, 30.0),
    ] {
        let mut f = vertical(&format!("rf-time-{name}"), write);
        timing(&mut f, source_in, speed, reverse);
        f.s.execute("ai.reframe", json!({"wait": true, "sampleFps": fps})).unwrap();
        let req = f.helper.started()[0].clone();
        let centre = |t: f64| if name == "curve" { parabola_x(t) } else { moving_x(t) };
        let ts = times(&req);
        if reverse {
            assert!(ts.windows(2).all(|w| w[0] > w[1]), "{name}: a reversed clip samples media time backwards");
        }
        let e = reframe(&f);
        let q = f.s.active_sequence().unwrap();
        let (_, it) = q.find_item(f.clip).unwrap();
        for t in &ts {
            let got = e.vec2_at("path", media_time(*t));
            assert!((got.x - centre(*t)).abs() <= TOL + 1e-6 && (got.y - 18.0).abs() < 1e-9, "{name} at {t}: {got:?}");
        }
        // and the media time each sample was taken at is the one the clip shows then
        let first = it.effect_time_at(it.start);
        assert!(ts.iter().any(|t| (media_time(*t).0 - first.0).abs() <= 1), "{name}: the clip's first frame is sampled");
    }
}

#[test]
fn a_crop_of_another_aspect_is_refused() {
    let mut f = vertical("rf-crop-aspect", wrong_aspect);
    super::super::ensure_project_id(&mut f.s);
    let before = snapshot(&f.s);
    let e = f.s.execute("ai.reframe", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("aspect"), "{e}");
    assert_eq!(snapshot(&f.s), before);
}

/// A clip that already has an Auto Reframe keeps it (its mask, its Motion Preset) and only the
/// framing changes; no second one is added.
#[test]
fn an_existing_auto_reframe_takes_the_path() {
    let mut f = vertical("rf-existing", moving);
    f.s.execute("effects.apply", json!({"effect": "auto_reframe"})).unwrap();
    let seq = f.s.state.active_sequence.unwrap();
    f.s.edit("Mask", |pr, _| {
        let it = &mut pr.sequence_mut(seq).unwrap().video_tracks[0].items[0];
        let e = it.effects.iter_mut().find(|e| e.effect == "auto_reframe").unwrap();
        // an inactive mask (mode None): an active one is refused (`a_masked_auto_reframe_is_refused`)
        let mut m = Mask::new("m", MaskPath::rect(0.0, 0.0, 64.0, 36.0));
        m.mode = MaskMode::None;
        e.masks.push(m);
        e.params.insert("preset".into(), Param::new(ParamValue::Choice(2)));
        e.enabled = false;
        Ok(())
    })
    .unwrap();
    let undo = f.s.history.undo.len();
    f.s.execute("ai.reframe", json!({"wait": true})).unwrap();
    let e = reframe(&f);
    assert!(e.enabled, "switched on");
    assert_eq!(choice(&e, "framing"), Some(1));
    assert_eq!(choice(&e, "preset"), Some(2), "the Motion Preset stays");
    assert_eq!(e.masks.len(), 1, "the mask stays");
    assert!(e.param("path").is_some_and(|p| p.keyframes.len() >= 2));
    assert_eq!(f.s.history.undo.len(), undo + 1);
    f.s.execute("edit.undo", json!({})).unwrap();
    let back = reframe(&f);
    assert!(!back.enabled && choice(&back, "framing").unwrap_or(0) == 0, "undo restores the effect as it was");
}

/// R3: a masked Auto Reframe zooms inside the layer without the cover, so the helper's crop is
/// not what would be shown (the frame was left uncovered): refused before the helper is asked,
/// nothing changed.
#[test]
fn a_masked_auto_reframe_is_refused() {
    let mut f = vertical("rf-masked", moving);
    f.s.execute("effects.apply", json!({"effect": "auto_reframe"})).unwrap();
    let seq = f.s.state.active_sequence.unwrap();
    f.s.edit("Mask", |pr, _| {
        let it = &mut pr.sequence_mut(seq).unwrap().video_tracks[0].items[0];
        let e = it.effects.iter_mut().find(|e| e.effect == "auto_reframe").unwrap();
        e.masks.push(Mask::new("m", MaskPath::rect(0.0, 0.0, 64.0, 36.0)));
        Ok(())
    })
    .unwrap();
    let before = snapshot(&f.s);
    let e = f.s.execute("ai.reframe", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("mask"), "{e}");
    assert!(f.helper.started().is_empty(), "refused before the helper is asked");
    assert_eq!(snapshot(&f.s), before, "nothing changed");
}

#[test]
fn the_path_survives_save_and_reopen() {
    let mut f = vertical("rf-save", moving);
    f.s.execute("ai.reframe", json!({"wait": true})).unwrap();
    let applied = serde_json::to_value(reframe(&f)).unwrap();
    let dir = f.cache.join("saved");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("reframe.fcproj");
    f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
    f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    let q = f.s.active_sequence().unwrap();
    let it = q.video_tracks[0].items.first().unwrap();
    let e = it.effects.iter().find(|e| e.effect == "auto_reframe").unwrap();
    assert_eq!(serde_json::to_value(e).unwrap(), applied, "the reopened project has the same framing");
}

// ---------- the rendered picture ----------

/// The fixture's media as a picture: the Plasma demo the fixture's media info comes from.
fn sources(f: &Fixture) -> SourceMap {
    let rate = FrameRate::FPS_24;
    let g = GeneratorSource::new(Generator::Demo(DemoScene::Plasma), 64, 36, rate, rate.tick_of(48));
    let mut map = SourceMap::default();
    map.0.insert(f.item, filmcraft_render::arc_source(g));
    map
}

fn mean_diff(a: &filmcraft_render::Image, b: &filmcraft_render::Image) -> f64 {
    assert_eq!((a.w, a.h), (b.w, b.h));
    let n = a.px.len().max(1) as f64;
    a.px.iter().zip(&b.px).map(|(x, y)| (x - y).abs() as f64).sum::<f64>() / n
}

/// Fork main's framing for the same path: Motion Position keyframes at the sampled media times
/// and Motion Scale filling the frame with the crop. The picture the path mode must match.
fn motion_framed(f: &Fixture, req: &JobRequest, centre: fn(f64) -> f64, shift: f64) -> filmcraft_project::Project {
    let mut p = (*f.s.project).clone();
    let seq = f.s.state.active_sequence.unwrap();
    let it = p.sequence_mut(seq).unwrap().video_tracks[0].items.first_mut().unwrap();
    it.effects.retain(|e| e.effect != "auto_reframe");
    it.scale_to_frame = false;
    let k = 36.0 / CW;
    let m = it.effect_mut("motion").unwrap();
    let keys: Vec<Keyframe> =
        times(req).iter().map(|t| Keyframe::new(media_time(*t), ParamValue::Vec2(Vec2::new(18.0 + (32.0 - centre(*t) - shift) * k, 32.0)))).collect();
    let mut position = Param::new(keys[0].value.clone());
    position.keyframes = keys;
    position.keyframes.sort_by_key(|k| k.time);
    m.params.insert("position".into(), position);
    m.params.insert("scale".into(), Param::new(ParamValue::Float(k * 100.0)));
    p
}

/// The applied path moves the window where the helper put the crop, frame by frame: each frame
/// of the sequence matches fork main's Motion framing of the same path far better than the same
/// framing two source pixels off.
#[test]
fn the_rendered_crop_follows_the_path_frame_by_frame() {
    for (name, write, centre) in [("line", moving as filmcraft_sidecar::fake::Writer, moving_x as fn(f64) -> f64), ("curve", parabola, parabola_x)] {
        let mut f = vertical(&format!("rf-render-{name}"), write);
        f.s.execute("ai.reframe", json!({"wait": true, "sampleFps": 24})).unwrap();
        let req = f.helper.started()[0].clone();
        let map = sources(&f);
        let seq = f.s.state.active_sequence.unwrap();
        let reference = motion_framed(&f, &req, centre, 0.0);
        let off = motion_framed(&f, &req, centre, 2.0);
        let rate = FrameRate::FPS_24;
        for frame in [0, 6, 12, 18, 24, 30, 36, 42, 47] {
            let t = rate.tick_of(frame);
            let got = filmcraft_render::render_sequence(&f.s.project, seq, t, RenderOptions::default(), &map);
            let want = filmcraft_render::render_sequence(&reference, seq, t, RenderOptions::default(), &map);
            let wrong = filmcraft_render::render_sequence(&off, seq, t, RenderOptions::default(), &map);
            // the edge pixels are antialiased, in fork main's framing too
            let inside = (1..got.h - 1).all(|y| (1..got.w - 1).all(|x| got.get(x, y)[3] > 0.99));
            assert!(inside, "{name} frame {frame}: the frame is covered");
            let (d, w) = (mean_diff(&got, &want), mean_diff(&got, &wrong));
            assert!(d * 4.0 < w, "{name} frame {frame}: {d} from the crop path, {w} from two pixels off");
        }
    }
}
