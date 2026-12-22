//! `ai.reframe` (M6a): keep the main person in frame for another aspect (9:16 from 16:9...).
//!
//! `ai.reframe {clips?, aspect?, smoothing=0.5, followSpeed=0.5, subjectIndex=0, sampleFps=6,
//! detector?, wait=false}` starts one helper job per selected video clip. The helper samples the
//! clip's source range at `sampleFps`, tracks people (YOLOX-s), picks the main subject (largest and
//! most present; `subjectIndex` picks another) and returns a smoothed crop centre per sample for
//! the target aspect (default: the sequence's). The result is applied in one undo step ("Auto
//! Reframe") to the clip's Auto Reframe effect (added at the end of the stack when the clip has
//! none): Target Aspect Sequence, Framing Follow Path, Framing Path keyframed on the helper's crop
//! centres (in source pixels, at the sampled media times, thinned where they add nothing) and
//! Reframe Zoom set so the window is the helper's crop. Follow Path skips the effect's own
//! tracking and its Reframe Offset (`filmcraft_render` `auto_reframe`), so the window lands where
//! the helper measured it. Motion is left as it is.
//!
//! A clip that is rotated, scaled non-uniformly, whose pixels have another aspect than the
//! sequence's, that has more than one Auto Reframe, or whose Auto Reframe has an active mask is refused before the helper is asked, since
//! the crop would not land where it was measured.
//!
//! Fork `main` wrote the path as Motion Position keyframes with a fixed Motion Scale; here the
//! effect's explicit path mode carries it, so Motion stays the user's.

use filmcraft_geom::Vec2;
use filmcraft_project::{ClipId, Keyframe, MaskMode, MediaRef, Param, ParamValue, TrackKind, find_effect};
use filmcraft_time::{TICKS_PER_SECOND, Tick};
use serde_json::{Value, json};

use crate::commands::{bad, bool_p, clips_p, f64_p, has_seq, u64_p};
use crate::{EngineError, Result, Session};

pub(crate) const PARAMS: &str = r#"{"clips":[id]?,"aspect":"9:16"|[w,h]? (default: the sequence's),"smoothing":0..1=0.5,"followSpeed":0..1=0.5,"subjectIndex":n=0,"sampleFps":1..30=6,"wait":bool=false}"#;

/// Samples per job at most (the helper's limit too).
const MAX_SAMPLES: usize = 20_000;
/// Largest `reframe.json` read.
const MAX_RESULT: u64 = 64 << 20;
/// A path keyframe is dropped when the line through its neighbours passes within this many
/// sequence pixels of it.
const THIN_PX: f64 = 0.25;
/// Auto Reframe's Framing choice that follows Framing Path (`filmcraft_render` `FRAMING_PATH`).
const FOLLOW_PATH: u32 = 1;
/// Reframe Zoom's largest value (the effect definition's range).
const MAX_ZOOM: f64 = 400.0;

pub(crate) fn enabled(s: &Session) -> std::result::Result<(), String> {
    super::helper_ready(s, "reframe")?;
    has_seq(s)?;
    let q = s.active_sequence().ok_or("no sequence is open")?;
    let video = s.state.selection.iter().any(|c| q.find_item(*c).is_some_and(|(t, _)| q.track(t).is_some_and(|t| t.kind == TrackKind::Video)));
    if video { Ok(()) } else { Err("select a video clip in the timeline".into()) }
}

/// `"9:16"`, `[9, 16]` or nothing (the sequence's own aspect).
fn aspect_p(s: &Session, p: &Value) -> Result<(f64, f64)> {
    let cmd = "ai.reframe";
    let (w, h) = match p.get("aspect") {
        None | Some(Value::Null) => {
            let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
            (q.settings.width as f64, q.settings.height as f64)
        }
        Some(Value::String(a)) => {
            let (w, h) = a.split_once(':').ok_or_else(|| bad(cmd, "`aspect` is \"w:h\" or [w, h]"))?;
            (w.trim().parse().map_err(|_| bad(cmd, "`aspect` width"))?, h.trim().parse().map_err(|_| bad(cmd, "`aspect` height"))?)
        }
        Some(Value::Array(a)) if a.len() == 2 => (a.first().and_then(Value::as_f64).unwrap_or(0.0), a.get(1).and_then(Value::as_f64).unwrap_or(0.0)),
        Some(_) => return Err(bad(cmd, "`aspect` is \"w:h\" or [w, h]")),
    };
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 && w < 1e5 && h < 1e5) {
        return Err(bad(cmd, "`aspect` must be two positive numbers"));
    }
    Ok((w, h))
}

/// Why `clip` cannot be reframed, if it cannot.
fn check_clip(s: &Session, c: ClipId) -> std::result::Result<(String, (u32, u32)), String> {
    let q = s.active_sequence().ok_or("no sequence is open")?;
    let (t, it) = q.find_item(c).ok_or("the clip is not in the open sequence")?;
    if q.track(t).is_none_or(|t| t.kind != TrackKind::Video) {
        return Err(format!("{}: not a video clip", it.name));
    }
    let (_, m, _) = s.project.resolve_media(it.item).ok_or_else(|| format!("{}: no media", it.name))?;
    let MediaRef::File { path } = &m.media else { return Err(format!("{}: generated media has nothing to track", it.name)) };
    let v = m.info.video.as_ref().ok_or_else(|| format!("{}: the media has no video", it.name))?;
    if v.width == 0 || v.height == 0 {
        return Err(format!("{}: the media has no picture size", it.name));
    }
    let src_par = filmcraft_project::sane_par(m.interpret.par.unwrap_or(v.par));
    let seq_par = filmcraft_project::sane_par(q.settings.par);
    if (filmcraft_project::par_ratio(src_par) - filmcraft_project::par_ratio(seq_par)).abs() > 1e-6 {
        return Err(format!("{}: its pixel aspect differs from the sequence's", it.name));
    }
    // checked whether Motion is on or off: switching it on later would move the crop
    if let Some(mo) = it.effect("motion") {
        let rotated = mo.param("rotation").is_some_and(|p| p.is_animated() || p.value.as_f64().is_some_and(|r| r != 0.0));
        let uniform = mo.param("uniform_scale").and_then(|p| p.value.as_bool()).unwrap_or(true);
        if rotated || !uniform {
            return Err(format!("{}: reset its Rotation and Uniform Scale first", it.name));
        }
    }
    if it.effects.iter().filter(|e| e.effect == "auto_reframe").count() > 1 {
        return Err(format!("{}: it has more than one Auto Reframe; remove all but one first", it.name));
    }
    // a masked Auto Reframe works inside the layer, without the cover that makes the window the
    // frame: the helper's crop would not be what is shown
    if it.effects.iter().any(|e| e.effect == "auto_reframe" && e.masks.iter().any(|m| m.mode != MaskMode::None)) {
        return Err(format!("{}: its Auto Reframe has a mask; remove the mask or set its mode to None first", it.name));
    }
    Ok((path.clone(), (v.width, v.height)))
}

pub(crate) fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let cmd = "ai.reframe";
    let aspect = aspect_p(s, p)?;
    let unit = |k: &str, d: f64| f64_p(p, k).unwrap_or(d).clamp(0.0, 1.0);
    let (smoothing, follow) = (unit("smoothing", 0.5), unit("followSpeed", 0.5));
    let subject = u64_p(p, "subjectIndex").unwrap_or(0).min(1000);
    let fps = f64_p(p, "sampleFps").unwrap_or(6.0);
    let fps = if fps.is_finite() { fps.clamp(1.0, 30.0) } else { 6.0 };
    let detector = match p.get("detector").and_then(Value::as_str) {
        None | Some("yolox") => "yolox",
        Some("brightest") => "brightest",
        Some(d) => return Err(bad(cmd, format!("unknown detector `{d}`"))),
    };
    let wait = bool_p(p, "wait").unwrap_or(false);
    // the crop fills the sequence frame, so it must have the sequence's aspect
    let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
    let seq_aspect = q.settings.width as f64 / q.settings.height.max(1) as f64;
    if ((aspect.0 / aspect.1) / seq_aspect - 1.0).abs() > 0.005 {
        return Err(bad(
            cmd,
            format!(
                "`aspect` {}:{} differs from the sequence's {}x{}: set the sequence to that aspect, or leave `aspect` out",
                aspect.0, aspect.1, q.settings.width, q.settings.height
            ),
        ));
    }
    // every clip is checked before any job starts
    let mut targets = Vec::new();
    for c in clips_p(s, p) {
        let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
        if q.find_item(c).and_then(|(t, _)| q.track(t)).is_none_or(|t| t.kind != TrackKind::Video) {
            continue;
        }
        let (_, size) = check_clip(s, c).map_err(EngineError::Other)?;
        targets.push((c, size));
    }
    if targets.is_empty() {
        return Err(EngineError::Other("select a video clip in the timeline".into()));
    }
    let mut jobs = Vec::new();
    for (c, size) in targets {
        let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
        let (_, it) = q.find_item(c).ok_or(EngineError::NoSequence)?;
        // sample times along the clip, in media time; spread out further for very long clips
        let dur = it.duration.0.max(1) as f64;
        let n = ((dur / TICKS_PER_SECOND as f64) * fps).ceil().clamp(1.0, MAX_SAMPLES as f64) as i64;
        let step = (it.duration.0 / n.max(1)).max(1);
        let mts: Vec<i64> = (0..n).map(|k| it.source_time_at(it.start.saturating_add(Tick(step.saturating_mul(k)))).0.max(0)).collect();
        let times: Vec<f64> = mts.iter().map(|t| *t as f64 / TICKS_PER_SECOND as f64).collect();
        let params = json!({"times": times, "aspect": [aspect.0, aspect.1], "smoothing": smoothing, "followSpeed": follow, "subjectIndex": subject, "detector": detector});
        let context = json!({"mt": mts, "source": [size.0, size.1], "aspect": [aspect.0, aspect.1]});
        let spec = super::JobSpec { kind: "reframe", label: "Auto Reframe", clips: &[c], params, context, ..Default::default() };
        jobs.push(super::start_job(s, spec, wait)?);
    }
    Ok(if jobs.len() == 1 { jobs.remove(0) } else { json!({"jobs": jobs}) })
}

/// The fewest keyframes from `keys` (sorted by time) whose straight lines pass within `tol` of
/// every key dropped between them (Ramer-Douglas-Peucker on time; iterative, so no recursion
/// depth to bound). The first and last stay.
fn thin(keys: &[(Tick, Vec2)], tol: f64) -> Vec<(Tick, Vec2)> {
    let n = keys.len();
    if n <= 2 {
        return keys.to_vec();
    }
    let mut keep = vec![false; n];
    if let Some(k) = keep.first_mut() {
        *k = true;
    }
    if let Some(k) = keep.last_mut() {
        *k = true;
    }
    let mut stack = vec![(0usize, n - 1)];
    while let Some((a, b)) = stack.pop() {
        let (Some(ka), Some(kb)) = (keys.get(a).copied(), keys.get(b).copied()) else { continue };
        let span = (kb.0.0 - ka.0.0) as f64;
        let mut worst = (0.0f64, a);
        for (i, k) in keys.iter().enumerate().take(b).skip(a + 1) {
            let f = if span > 0.0 { (k.0.0 - ka.0.0) as f64 / span } else { 0.0 };
            let err = (ka.1.x + (kb.1.x - ka.1.x) * f - k.1.x).abs().max((ka.1.y + (kb.1.y - ka.1.y) * f - k.1.y).abs());
            if err > worst.0 {
                worst = (err, i);
            }
        }
        if worst.0 > tol {
            if let Some(k) = keep.get_mut(worst.1) {
                *k = true;
            }
            stack.push((a, worst.1));
            stack.push((worst.1, b));
        }
    }
    keys.iter().zip(keep).filter(|(_, k)| *k).map(|(k, _)| *k).collect()
}

/// What the helper's `reframe.json` says, checked against what the job asked for.
struct Crop {
    source: (f64, f64),
    crop: (f64, f64),
    centers: Vec<Vec2>,
}

/// Read and check `reframe.json` against what the job asked for.
fn read_result(pj: &super::PendingAi, files: &[std::path::PathBuf]) -> Result<Crop> {
    let file = files
        .iter()
        .find(|f| f.file_name().is_some_and(|n| n == "reframe.json"))
        .ok_or_else(|| EngineError::Other("the helper wrote no reframe.json".into()))?;
    let mut f = filmcraft_sidecar::open_result(file, &pj.result_dir(), MAX_RESULT).map_err(|e| EngineError::Other(e.to_string()))?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut f, &mut text).map_err(|e| EngineError::Other(format!("reframe.json: {e}")))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| EngineError::Other(format!("reframe.json: {e}")))?;
    let pair = |k: &str| -> Option<(f64, f64)> {
        let a = v.get(k)?.as_array()?;
        Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?))
    };
    let bad = |m: &str| EngineError::Other(format!("reframe.json: {m}"));
    let (sw, sh) = pair("source").ok_or_else(|| bad("no source size"))?;
    let (cw, ch) = pair("crop").ok_or_else(|| bad("no crop size"))?;
    let want = pj.context.get("source").and_then(Value::as_array);
    let want = want.and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
    if want != Some((sw, sh)) {
        return Err(bad("the helper read another frame size than the media's"));
    }
    if !(cw.is_finite() && ch.is_finite() && cw > 0.0 && ch > 0.0 && cw <= sw + 0.5 && ch <= sh + 0.5) {
        return Err(bad("the crop does not fit the frame"));
    }
    let asked = pj.context.get("aspect").and_then(Value::as_array).and_then(|a| Some(a.first()?.as_f64()? / a.get(1)?.as_f64()?));
    if asked.is_none_or(|a| ((cw / ch) / a - 1.0).abs() > 0.005) {
        return Err(bad("the crop does not have the aspect that was asked for"));
    }
    let n = pj.context.get("mt").and_then(Value::as_array).map_or(0, Vec::len);
    let centers = v.get("centers").and_then(Value::as_array).ok_or_else(|| bad("no centres"))?;
    if centers.len() != n || n == 0 {
        return Err(bad("one centre per sample is expected"));
    }
    let mut out = Vec::with_capacity(n);
    for c in centers {
        let a = c.as_array().ok_or_else(|| bad("a centre is not [x, y]"))?;
        let (x, y) = (a.first().and_then(Value::as_f64).unwrap_or(f64::NAN), a.get(1).and_then(Value::as_f64).unwrap_or(f64::NAN));
        if !(x.is_finite() && y.is_finite() && (-1.0..=sw + 1.0).contains(&x) && (-1.0..=sh + 1.0).contains(&y)) {
            return Err(bad("a centre is outside the frame"));
        }
        out.push(Vec2::new(x, y));
    }
    Ok(Crop { source: (sw, sh), crop: (cw, ch), centers: out })
}

pub(crate) fn apply(s: &mut Session, pj: &super::PendingAi, files: &[std::path::PathBuf]) -> Result<()> {
    let Crop { source: (sw, sh), crop: (cw, ch), centers } = read_result(pj, files)?;
    let mts: Vec<Tick> = pj.context.get("mt").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).map(Tick).collect();
    if mts.len() != centers.len() {
        return Err(EngineError::Other("reframe.json: one centre per sample is expected".into()));
    }
    let clip = pj.fingerprint.clips.first().map(|c| c.clip).ok_or_else(|| EngineError::Other("no target clip".into()))?;
    let seq = pj.fingerprint.seq;
    let (qw, qh) = s.project.sequence(seq).map(|q| (q.settings.width as f64, q.settings.height as f64)).ok_or(EngineError::NoSequence)?;
    // Auto Reframe on the sequence's aspect: at Reframe Zoom 100 % its window is the largest
    // one of the sequence's aspect inside the source; the helper's crop is that window divided by
    // the zoom
    let r = qw / qh.max(1.0);
    let window = if sw / sh > r { sh * r } else { sw };
    let zoom = 100.0 * (window / cw).max(1.0);
    if !(zoom.is_finite() && zoom <= MAX_ZOOM) {
        return Err(EngineError::Other("reframe.json: the crop is smaller than Reframe Zoom can show".into()));
    }
    // sequence pixels per source pixel once the crop fills the frame: the thinning tolerance
    let k = (qw / cw).max(qh / ch);
    let tol = if k.is_finite() && k > 0.0 { THIN_PX / k } else { THIN_PX };
    let mut keys: Vec<(Tick, Vec2)> = mts.iter().copied().zip(centers.iter().copied()).collect();
    // media time runs backwards in a reversed clip: sort before thinning
    keys.sort_by_key(|k| k.0);
    keys.dedup_by_key(|k| k.0);
    let keys = thin(&keys, tol);
    let def = find_effect("auto_reframe").ok_or_else(|| EngineError::Other("this build has no Auto Reframe effect".into()))?;
    let step: super::Step = Box::new(move |s: &mut Session| {
        s.edit("Auto Reframe", move |pr, _| {
            let q = pr.sequence_mut(seq).ok_or(EngineError::NoSequence)?;
            let (_, it) = q.find_item_mut(clip).ok_or_else(|| EngineError::Other("the clip is gone".into()))?;
            if !it.effects.iter().any(|e| e.effect == "auto_reframe") {
                // at the end of the stack, as Apply Effect puts it
                it.effects.push(def.instance());
            }
            let e = it.effects.iter_mut().find(|e| e.effect == "auto_reframe").ok_or_else(|| EngineError::Other("the clip has no Auto Reframe".into()))?;
            e.enabled = true;
            let first = keys.first().map_or(Vec2::new(sw / 2.0, sh / 2.0), |k| k.1);
            let mut path = Param::new(ParamValue::Vec2(first));
            path.keyframes = keys.iter().map(|(t, v)| Keyframe::new(*t, ParamValue::Vec2(*v))).collect();
            e.params.insert("path".into(), path);
            e.params.insert("framing".into(), Param::new(ParamValue::Choice(FOLLOW_PATH)));
            e.params.insert("aspect".into(), Param::new(ParamValue::Choice(0)));
            e.params.insert("zoom".into(), Param::new(ParamValue::Float(zoom)));
            Ok(())
        })
    });
    super::apply_atomic(s, "Auto Reframe", vec![step])
}

#[cfg(test)]
#[path = "ai_reframe_tests.rs"]
mod tests;
