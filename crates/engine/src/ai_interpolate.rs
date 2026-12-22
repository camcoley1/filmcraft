//! `ai.interpolate` (M6f): a clip's frames at 2x or 4x the frame rate, from the helper's
//! `interpolate` job (Practical-RIFE 4.25 through ONNX Runtime, a model the user converts
//! locally; until then the helper reports "needs model" and the command says how to make it).
//!
//! `ai.interpolate {clip?, factor=2|4 | targetFps, place=false, wait=false}` takes one video clip
//! (`clip`, else the first selected video clip); `targetFps` must be 2 or 4 times the clip's frame
//! rate. The job's thread decodes the frames the clip plays plus the next one (the last one again at
//! the end of the media) as PNG files; the helper returns `factor` frames per source frame, never
//! blending across a scene cut (it repeats the frames on either side instead). The original clip
//! and its media are never changed. The result is published out of the cache into the project's
//! AI media folder and checked and opened on the job's thread ([`finish`]), so applying it only
//! edits the project. Applied in one undo step ("Interpolate Frames"): a NEW item, the frames as
//! an image sequence at `factor` x the source rate (same pixel aspect), in a bin
//! "Interpolated: <clip>"; frame `k * factor` of it is source frame `first + k`, so its media time
//! is the source's minus the exact time of the first frame. With `place`, a copy of the clip on a
//! new video track inserted directly above the clip's own track (so titles and adjustment layers
//! above it stay above it) plays it over the same timeline range (same start, duration, speed and
//! direction; source In, effect and mask keyframes and markers moved by that time), so sequence
//! time is unchanged, and the original is turned off in the same step (otherwise the two would be
//! composited together wherever the copy is not opaque); undo turns it back on. A clip in a
//! transition is not placed (the transition belongs to the original's track and would no longer
//! show): `place` is refused for it before anything runs.
//!
//! Refused before anything runs: what [`super::video::video_target`] refuses, frames larger than
//! [`MAX_SIZE`], more than [`MAX_FRAMES`] frames, and a job whose frames would take more than
//! [`super::upscale::MAX_JOB_BYTES`] of disk or more time than a job may run
//! ([`SECONDS_PER_MEGAPIXEL`] per in-between frame). The result must be exactly `factor` frames of
//! the source's size per source frame.

use std::path::{Path, PathBuf};

use filmcraft_project::{ClipId, TrackId, TrackItem};
use filmcraft_time::FrameRate;
use serde_json::{Value, json};

use super::upscale::{INPUT_PREFIX, context, cost, job_timeout, pick};
use super::video::{Frames, Refused, SequenceSpec, VideoTarget, decode_frames, import_prepared, prepare_sequence, prepared, shift_media_time, video_target};
use crate::commands::{bad, bool_p};
use crate::{EngineError, Result, Session};

pub(crate) const PARAMS: &str = r#"{"clip":id?,"factor":2|4=2,"targetFps":f64? (2 or 4 times the clip's rate, in place of factor),"place":bool=false (a copy of the clip playing it on a new track above),"wait":bool=false}"#;

/// Most source frames interpolated in one job.
pub const MAX_FRAMES: i64 = 3_000;
/// Largest frames interpolated (4K UHD).
pub const MAX_SIZE: (u32, u32) = (3_840, 2_160);
/// Largest result frame file.
const MAX_FRAME_BYTES: u64 = 256 << 20;
/// Measured on the reference machine (Intel i7, CPU, ONNX Runtime): about 3.5 s per megapixel
/// for each in-between frame.
pub const SECONDS_PER_MEGAPIXEL: f64 = 3.5;
/// Prefix of the helper's result files.
const PREFIX: &str = "mid-";

fn target(s: &Session, c: ClipId) -> std::result::Result<VideoTarget, Refused> {
    video_target(s, c, MAX_FRAMES)
}

pub(crate) fn enabled(s: &Session) -> std::result::Result<(), String> {
    super::upscale::enabled_for(s, "interpolate")
}

/// `factor` (2 or 4), or `targetFps` 2 or 4 times `rate`.
fn factor_p(p: &Value, rate: FrameRate, cmd: &str) -> Result<u32> {
    if let Some(fps) = p.get("targetFps").filter(|v| !v.is_null()) {
        let fps = fps.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| bad(cmd, "`targetFps` is a frame rate"))?;
        let r = rate.num as f64 / rate.den.max(1) as f64;
        return [2u32, 4]
            .into_iter()
            .find(|f| r > 0.0 && (fps / (r * f64::from(*f)) - 1.0).abs() < 1e-4)
            .ok_or_else(|| bad(cmd, format!("`targetFps` {fps} is not 2 or 4 times the clip's {r:.3} fps")));
    }
    super::upscale::factor_p(p, cmd)
}

pub(crate) fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let cmd = "ai.interpolate";
    let wait = bool_p(p, "wait").unwrap_or(false);
    let place = bool_p(p, "place").unwrap_or(false);
    let t = pick(s, p, target)?;
    let factor = factor_p(p, t.rate, cmd)?;
    if place && in_transition(s, t.clip) {
        return Err(EngineError::Other(format!(
            "{}: the clip is in a transition, which a copy on another track would lose; remove the transition, or interpolate without `place`",
            t.name
        )));
    }
    if t.size.0 > MAX_SIZE.0 || t.size.1 > MAX_SIZE.1 {
        return Err(EngineError::Other(format!("{}: frames up to {}x{} are interpolated, not {}x{}", t.name, MAX_SIZE.0, MAX_SIZE.1, t.size.0, t.size.1)));
    }
    let outputs = t.frames.checked_mul(i64::from(factor)).ok_or_else(|| EngineError::Other(format!("{}: too many frames", t.name)))?;
    output_rate(t.rate, factor)?;
    let mid = t.frames as f64 * f64::from(factor - 1);
    let seconds = f64::from(t.size.0) * f64::from(t.size.1) / 1e6 * SECONDS_PER_MEGAPIXEL * mid;
    // the frames played and the next one (repeated past the media's end): N + 1 inputs, N x factor out
    let c = cost(s, &t.name, t.frames.saturating_add(1), t.size, outputs, t.size, seconds)?;
    // the frames themselves, never a proxy
    let src = s.media.full_res_source(&s.project, t.item, &*s.services).ok_or_else(|| EngineError::Other(format!("{}: the media cannot be read", t.name)))?;
    let frames = Frames { count: t.frames.saturating_add(1), ..t.frames() };
    let clips = [t.clip];
    let spec = super::JobSpec {
        kind: "interpolate",
        label: "Interpolate Frames",
        clips: &clips,
        params: json!({"factor": factor, "needBytes": c.out_bytes}),
        context: json!({
            "name": t.name, "offset": t.offset().0, "frames": t.frames, "rate": [t.rate.num, t.rate.den],
            "factor": factor, "size": [t.size.0, t.size.1], "par": [t.par.0, t.par.1], "alpha": [t.alpha.0, t.alpha.1], "place": place,
        }),
        timeout: Some(job_timeout(c.seconds, s.ai.limits.timeout)),
        prepare: Some(Box::new(move |dir: &Path, stop: &dyn Fn() -> bool, progress: &mut dyn FnMut(f64)| {
            decode_frames(&*src, &frames, dir, INPUT_PREFIX, stop, progress)
        })),
        finish: Some(finish),
        media: true,
        max_files: Some(c.out_files),
        max_result_bytes: Some(c.out_bytes),
        ..Default::default()
    };
    super::start_job(s, spec, wait)
}

/// Whether clip `c` of the active sequence starts or ends a transition on its track.
fn in_transition(s: &Session, c: ClipId) -> bool {
    s.active_sequence()
        .and_then(|q| q.find_item(c).and_then(|(t, _)| q.track(t)))
        .is_some_and(|t| t.transitions.iter().any(|tr| tr.from == Some(c) || tr.to == Some(c)))
}

/// The result's rate: `factor` x the source's.
fn output_rate(rate: FrameRate, factor: u32) -> Result<FrameRate> {
    rate.num.checked_mul(i64::from(factor)).map(|n| FrameRate::new(n, rate.den)).ok_or_else(|| EngineError::Other("the frame rate is out of range".into()))
}

/// The result's frame count and rate: `factor` frames per source frame.
fn output(cx: &super::upscale::Context) -> Result<(i64, FrameRate)> {
    let count = cx.frames.checked_mul(i64::from(cx.factor)).ok_or_else(|| EngineError::Other("too many frames".into()))?;
    Ok((count, output_rate(cx.rate, cx.factor)?))
}

/// On the job's thread: the result files checked and opened as a sequence: exactly `factor`
/// frames per source frame, each of the source's size.
pub(crate) fn finish(
    files: &[PathBuf],
    ctx: &Value,
    services: &dyn crate::Services,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<Box<dyn std::any::Any + Send>, String> {
    let cx = context(ctx).map_err(|e| e.to_string())?;
    let (count, rate) = output(&cx).map_err(|e| e.to_string())?;
    let dir = files.first().and_then(|f| f.parent()).ok_or("the helper wrote no frames")?;
    let spec = SequenceSpec { prefix: PREFIX, count, rate, size: cx.size, max_bytes: MAX_FRAME_BYTES };
    Ok(Box::new(prepare_sequence(files, dir, &spec, services, stop)?))
}

pub(crate) fn apply(s: &mut Session, pj: &super::PendingAi, files: &[PathBuf]) -> Result<()> {
    let cx = context(&pj.context)?;
    let place = pj.context.get("place").and_then(Value::as_bool).unwrap_or(false);
    // opened on the job's thread: applying reads no files
    let prep = prepared(pj)?.clone();
    let seq = pj.fingerprint.seq;
    let clip = pj.fingerprint.clips.first().map(|c| c.clip).ok_or_else(|| EngineError::Other("no target clip".into()))?;
    let placed = place && s.state.active_sequence == Some(seq);
    let r = super::apply_with_media(s, pj, "Interpolate Frames", files, move |_| {
        let step: super::Step = Box::new(move |s: &mut Session| {
            let item = import_prepared(s, &prep, &format!("Interpolated: {}", cx.name), cx.par, cx.alpha)?;
            if !placed {
                return Ok(());
            }
            if in_transition(s, clip) {
                return Err(EngineError::Other("the clip is now in a transition, which a copy on another track would lose".into()));
            }
            // directly above the clip's own track: what was above it stays above the copy
            let above = s
                .project
                .sequence(seq)
                .and_then(|q| q.find_item(clip).and_then(|(t, _)| q.video_tracks.iter().position(|v| v.id == t)))
                .ok_or_else(|| EngineError::Other("the clip is gone".into()))?;
            let added = s.execute("sequence.addTracks", json!({"video": 1, "audio": 0, "videoAfter": above.saturating_add(1)}))?;
            let track = added["video"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_u64)
                .map(TrackId)
                .ok_or_else(|| EngineError::Other("could not add a track".into()))?;
            let offset = cx.offset;
            s.edit("Interpolate Frames", move |pr, _| {
                let id = ClipId(pr.alloc_id());
                let q = pr.sequence_mut(seq).ok_or(EngineError::NoSequence)?;
                let (_, original) = q.find_item_mut(clip).ok_or_else(|| EngineError::Other("the clip is gone".into()))?;
                let mut copy: TrackItem = original.clone();
                // the copy replaces it in the picture (not composited over it)
                original.enabled = false;
                copy.id = id;
                copy.link = None;
                copy.group = None;
                copy.name = format!("{} ({}x)", copy.name, cx.factor);
                shift_media_time(&mut copy, item, offset);
                q.video_tracks.iter_mut().find(|t| t.id == track).ok_or_else(|| EngineError::Other("the new track is gone".into()))?.items.push(copy);
                Ok(())
            })
        });
        vec![step]
    });
    if r.is_ok() && placed {
        s.toast("Interpolated clip placed above; the original is turned off (undo brings it back)");
    }
    if r.is_ok() && place && !placed {
        s.toast("Interpolated frames imported; open the clip's sequence to place them");
    }
    r
}

#[cfg(test)]
#[path = "ai_interpolate_tests.rs"]
mod tests;
