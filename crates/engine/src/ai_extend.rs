//! Clip ▸ AI ▸ Generative Extend (`ai.generativeExtend`): continue a clip by a few seconds with
//! frames made by a paid online image-to-video service, which the AI helper calls (it holds the
//! account; FilmCraft never sees it).
//!
//! `ai.generativeExtend {clip?, seconds=3 (1 to 10), side="end"|"start", prompt?, model?,
//! resolution?, confirm=false, resume?, wait=false}`.
//!
//! # Consent and cost
//!
//! The service is paid and the frame leaves this computer, so a new request is sent only with an
//! explicit yes: `confirm: true` (the desktop app's dialog sends it when Generate is pressed), or a
//! "Don't ask again for this project" chosen in that dialog **on this computer**. That choice is a
//! preference ([`crate::autosave::Preferences::ai`], [`remember_no_confirm`]), keyed by the
//! project's id and the file it was saved as, never a project setting: a project file cannot
//! carry it, so opening someone else's project can never spend money. (Fork projects saved a
//! `generative_extend_no_confirm` project setting; such files load as before and the setting is
//! ignored.) No command, `prefs.set` included, sets that preference. Without a yes the command
//! fails with what is sent, to whom, the model and the estimated cost ([`quote`]); the dialog
//! shows the same before anything is sent.
//!
//! # The job
//!
//! On the job's thread FilmCraft takes the clip's last source frame (first with `side:
//! "start"`; the raw source frame, before the clip's Motion and effects), scales it to cover the
//! sequence's frame size (long side at most 1280 pixels) and writes it as a PNG; the helper sends
//! it with the prompt and downloads the video it gets back. The helper submits once per job; a
//! failure after the service accepted the request names its id, and `resume: "<id>"` fetches that
//! request's result for the same clip without a new charge (no frame is made, no `confirm`
//! needed). The result is checked on the job's thread (it must open as a video with a picture
//! and a length and its first frame must decode) and published out of the cache as project media
//! ([`crate::ai::JobSpec::media`]); a failed, stopped or refused job leaves nothing behind.
//!
//! # Placement
//!
//! When the result is applied (the clip must not have changed) the video is imported into a bin
//! named "Generated" and placed as an insert edit in the job's sequence (whichever sequence is
//! open), in one undo step that is rolled back whole on any failure: the new clip goes straight
//! after the clip (straight before it, playing backwards, with `side: "start"`) and everything
//! behind it on the track and on sync-locked tracks moves later. On a sync-locked track an item
//! crossing that point (a music bed, an L-cut) is split there and a gap of the new clip's length
//! opens in it, as for any insert; the clip's own linked audio is not extended. A transition on
//! the extended edge moves to the new clip's outer edge; one on another moving track that sat on a
//! cut at the insert point (a crossfade of the linked audio) becomes a fade of the item on the far
//! side of the new gap (`end`: a fade in of the later item; `start`: a fade out of the earlier
//! one). The new clip is named "<clip> (extended)", fills the frame (Fill Frame), keeps the clip's
//! effects except Motion and animated ones, and plays at 100 % at the video's own frame rate
//! whatever the clip's speed. Its length is the seconds asked for, snapped down to whole sequence
//! frames, or the video's own if that is shorter.
//!
//! Refused before anything is sent: a locked clip track, media that is offline (a stand-in slate is
//! never sent to a paid service), a clip without a picture, bad parameters.
//!
//! # Tests and the fake-only switch
//!
//! Builds with tests (`cfg(test)`, or the `fake-service` feature that the UI and automation tests
//! turn on) send a request only after [`use_fake_service`] named the scripted fake helper's port,
//! and only to that helper: no test can reach a real service, even by connecting to a real helper
//! by mistake. The switch is not part of the project or the preferences and does nothing in a
//! release build.

use std::path::{Path, PathBuf};

use filmcraft_edit as edit;
use filmcraft_media::FrameRequest;
use filmcraft_project::{BinEntry, BinId, ClipId, ItemId, TrackId, TrackItem, TrackKind, TransitionId};
use filmcraft_sidecar::JobResult;
use filmcraft_time::{TICKS_PER_SECOND, Tick, TimeRange};
use serde_json::{Value, json};

use crate::ai::{JobSpec, PendingAi, Step, helper_ready, start_job};
use crate::commands::{CommandSpec, NamedKeys, bad, bool_p, clip_p, has_seq, str_p};
use crate::{EngineError, Result, Session};

pub(crate) const KIND: &str = "generativeExtend";
const CMD: &str = "ai.generativeExtend";
/// Longest side of the frame sent to the model.
const MAX_FRAME_SIDE: u32 = 1280;
/// Longest prompt.
const MAX_PROMPT: usize = 1000;
/// The bin the results go in.
const BIN: &str = "Generated";
/// Largest generated video accepted (the helper's own cap).
const MAX_VIDEO_BYTES: u64 = 300 << 20;
/// How many projects the "Don't ask again" preference remembers (the oldest is forgotten first).
const MAX_REMEMBERED: usize = 200;
/// When the rates in [`MODELS`] were read from the service's model pages.
pub const RATES_READ: &str = "2026-10-29";
/// The helper's default model (used when no `model` is passed) and the other one it allows, by
/// the last part of the helper's model id: name, listed USD per generated second (None: not known
/// here), and whether the length is a frame count (`8k + 1` frames at 24 fps) or whole seconds.
const MODELS: &[(&str, &str, Option<f64>, bool)] =
    &[("ltx-video-13b-distilled/image-to-video", "LTX-Video 13B distilled", Some(0.04), true), ("wan-3.0-prime/image-to-video", "Wan 3.0 Prime", None, false)];

/// Preferences of the AI features that only the person at this computer sets (never a project
/// file, never a command): saved with the other preferences as `ai`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiPrefs {
    /// Projects whose Generative Extend runs without the dialog: "Don't ask again for this
    /// project", ticked in the dialog on this computer. Each entry is [`project_key`].
    pub generative_extend_no_confirm: Vec<String>,
}

/// What a new request would cost, as far as FilmCraft knows ([`quote`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Quote {
    /// The model asked for (`None`: the helper's default).
    pub model: Option<String>,
    /// The model's name, or its id when it is not one FilmCraft knows.
    pub name: String,
    /// Listed USD per generated second, when known.
    pub rate: Option<f64>,
    /// Seconds of video the model makes for the request (it rounds the length up).
    pub billed_seconds: f64,
    /// `rate x billed_seconds`.
    pub usd: Option<f64>,
}

/// The cost of extending by `seconds` with `model` (default: the helper's default model) at the
/// rate listed on [`RATES_READ`]: an estimate for the confirmation, not what the service bills.
pub fn quote(model: Option<&str>, seconds: f64) -> Quote {
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    let seconds = if seconds.is_finite() { seconds.clamp(1.0, 10.0) } else { 3.0 };
    let known = match model {
        None => MODELS.first(),
        Some(m) => MODELS.iter().find(|k| m == k.0 || m.strip_suffix(k.0).is_some_and(|head| head.ends_with('/'))),
    };
    let billed_seconds = match known {
        Some((_, _, _, true)) => (8.0 * (seconds * 24.0 / 8.0).ceil() + 1.0) / 24.0,
        _ => seconds.ceil(),
    };
    let rate = known.and_then(|m| m.2);
    Quote {
        model: model.map(str::to_string),
        name: known.map_or_else(|| model.unwrap_or_default().to_string(), |m| m.1.to_string()),
        rate,
        billed_seconds,
        usd: rate.map(|r| r * billed_seconds),
    }
}

/// The estimated cost as one sentence part (shown in the refusal and the dialog).
pub fn cost_text(q: &Quote) -> String {
    match (q.usd, q.rate) {
        (Some(usd), Some(rate)) => {
            format!("about {usd:.2} USD ({:.2} s of video at {rate:.2} USD per second, as listed on {RATES_READ})", q.billed_seconds)
        }
        _ => "at the model's own price, which FilmCraft does not know".into(),
    }
}

/// Why a new request needs `confirm: true`.
fn disclosure(q: &Quote) -> String {
    format!(
        "Generative Extend sends the clip's frame (and the prompt) through the AI helper to its online video service, made with {}, and is billed to your account with that service, {}; \
run it again with `confirm: true` to go ahead (`resume: <request id>` fetches an earlier request's result without a new charge)",
        q.name,
        cost_text(q)
    )
}

pub(crate) fn commands() -> Vec<CommandSpec> {
    vec![CommandSpec {
        id: CMD,
        label: "Generative Extend…",
        menu: &["Clip", "AI"],
        shortcut: None,
        params: r#"{"clip":id?,"seconds":1..10=3,"side":"end"|"start"="end","prompt":str?,"model":str?,"resolution":"480p"|"720p"?,"confirm":bool=false (true: send the frame to the paid online service),"resume":str? (a request id: its result without a new charge),"wait":bool=false}"#,
        enabled,
        run,
        journal: true,
        named: NamedKeys::NONE,
    }]
}

/// The video clip to extend: `clip`, else the first selected video clip.
fn target(s: &Session, p: &Value) -> Option<ClipId> {
    let q = s.active_sequence()?;
    let video = |c: ClipId| q.find_item(c).filter(|(t, _)| q.track(*t).is_some_and(|t| t.kind == TrackKind::Video)).map(|_| c);
    match clip_p(p, "clip") {
        Some(c) => video(c),
        None => s.state.selection.iter().find_map(|c| video(*c)),
    }
}

/// The video clip the dialog names: the first selected video clip's name.
pub fn target_name(s: &Session) -> Option<String> {
    let c = target(s, &Value::Null)?;
    s.active_sequence()?.find_item(c).map(|(_, it)| it.name.clone())
}

fn enabled(s: &Session) -> std::result::Result<(), String> {
    helper_ready(s, KIND)?;
    has_seq(s)?;
    if target(s, &Value::Null).is_none() {
        return Err("select a video clip in the timeline".into());
    }
    Ok(())
}

// ---------- the choice made on this computer ----------

/// What the "Don't ask again" preference remembers for the open project: its id and the file it
/// is saved as (empty while unsaved). A copy of the project saved elsewhere, or another file
/// claiming the same id, asks again.
fn project_key(s: &Session) -> Option<String> {
    let id = Some(s.project.id.as_str()).filter(|id| crate::ai::is_uuid(id))?;
    Some(format!("{id} {}", s.path.as_deref().unwrap_or_default()))
}

/// Whether the person chose, on this computer, to run Generative Extend in this project without
/// being asked (never read from the project file).
pub fn no_confirm(s: &Session) -> bool {
    project_key(s).is_some_and(|k| s.prefs.ai.generative_extend_no_confirm.contains(&k))
}

/// "Don't ask again for this project", ticked in the dialog on this computer: remembered in the
/// preferences (saved with them), never in the project. Not a command, so neither a project file
/// nor an agent sets it.
pub fn remember_no_confirm(s: &mut Session) -> std::io::Result<()> {
    crate::ai::ensure_project_id(s);
    let Some(key) = project_key(s) else { return Err(std::io::Error::other("the project has no id")) };
    if s.prefs.ai.generative_extend_no_confirm.contains(&key) {
        return Ok(());
    }
    let mut next = s.prefs.clone();
    let list = &mut next.ai.generative_extend_no_confirm;
    list.push(key);
    let extra = list.len().saturating_sub(MAX_REMEMBERED);
    list.drain(..extra);
    s.set_prefs(next)
}

// ---------- the fake-only switch ----------

/// Test builds only: send Generative Extend requests to the scripted fake helper listening on
/// `port` (and to nothing else). Without it a test build refuses to send any request. Refused in a
/// release build.
#[cfg(any(test, feature = "fake-service"))]
pub fn use_fake_service(s: &mut Session, port: u16) -> std::result::Result<(), String> {
    if !cfg!(debug_assertions) && !cfg!(test) {
        return Err("the fake-only switch does nothing in a release build".into());
    }
    s.ai.fake_service = Some(port);
    Ok(())
}

/// In a test build, the request may go only to the scripted fake named by [`use_fake_service`].
fn fake_only(s: &Session) -> std::result::Result<(), String> {
    if !cfg!(any(test, feature = "fake-service")) {
        return Ok(());
    }
    let fake = matches!(&s.ai.hello, Some(Ok(h)) if h.version.ends_with("-fake"));
    match s.ai.fake_service {
        Some(port) if port == s.ai.port && fake => Ok(()),
        _ => Err("this is a test build: Generative Extend requests go only to the scripted fake helper named by `use_fake_service`".into()),
    }
}

// ---------- the frame ----------

/// The frame size sent to the model: the sequence's, scaled so the long side is at most
/// [`MAX_FRAME_SIDE`], both sides even and at least 16.
fn frame_size(w: u32, h: u32) -> (u32, u32) {
    let k = (f64::from(MAX_FRAME_SIDE) / f64::from(w.max(h).max(1))).min(1.0);
    let even = |v: u32| ((((f64::from(v) * k).round() as u32).clamp(16, MAX_FRAME_SIDE)) + 1) & !1;
    (even(w), even(h))
}

/// `rgba` (straight RGBA8, `w`x`h`) scaled to cover `tw`x`th` and cropped to it by the middle
/// (bilinear), opaque.
fn cover(rgba: &[u8], w: u32, h: u32, tw: u32, th: u32) -> Option<Vec<u8>> {
    let need = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if w == 0 || h == 0 || tw == 0 || th == 0 || rgba.len() < need {
        return None;
    }
    // source pixels per output pixel, and the crop offset in source pixels
    let k = (f64::from(w) / f64::from(tw)).min(f64::from(h) / f64::from(th));
    let (ox, oy) = ((f64::from(w) - k * f64::from(tw)) / 2.0, (f64::from(h) - k * f64::from(th)) / 2.0);
    let at = |x: u32, y: u32, c: usize| {
        let i = ((y.min(h - 1) as usize) * w as usize + x.min(w - 1) as usize) * 4 + c;
        f64::from(rgba.get(i).copied().unwrap_or(0))
    };
    let mut out = Vec::with_capacity((tw as usize).saturating_mul(th as usize).saturating_mul(4));
    for y in 0..th {
        let sy = (oy + (f64::from(y) + 0.5) * k - 0.5).max(0.0);
        let (y0, fy) = (sy.floor() as u32, sy.fract());
        for x in 0..tw {
            let sx = (ox + (f64::from(x) + 0.5) * k - 0.5).max(0.0);
            let (x0, fx) = (sx.floor() as u32, sx.fract());
            for c in 0..3 {
                let top = at(x0, y0, c) * (1.0 - fx) + at(x0.saturating_add(1), y0, c) * fx;
                let bottom = at(x0, y0.saturating_add(1), c) * (1.0 - fx) + at(x0.saturating_add(1), y0.saturating_add(1), c) * fx;
                out.push((top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8);
            }
            out.push(255);
        }
    }
    Some(out)
}

/// Write the frame covering `size` as a new PNG (never over an existing file).
fn write_png(path: &Path, rgba: &[u8], w: u32, h: u32, size: (u32, u32)) -> std::result::Result<(), String> {
    use std::io::Write;
    let pixels = cover(rgba, w, h, size.0, size.1).ok_or("the frame has an unexpected size")?;
    let png = filmcraft_export::encode_png(pixels, size.0, size.1).map_err(|e| format!("can't encode the frame: {e}"))?;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| format!("can't write the frame: {e}"))?;
    f.write_all(&png).map_err(|e| format!("can't write the frame: {e}"))
}

/// The timeline time whose frame is sent: the clip's last frame (`end`) or its first.
fn frame_time(it: &TrackItem, fd: Tick, at_end: bool) -> Tick {
    if at_end { it.end().saturating_sub(fd).max(it.start) } else { it.start }
}

/// A request id as the helper accepts it.
fn request_id(v: &str) -> bool {
    (1..=80).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn ticks(seconds: f64) -> Tick {
    // seconds are checked (1 to 10, or a probed length) before they get here; saturating anyway
    Tick((seconds * TICKS_PER_SECOND as f64).round().clamp(0.0, i64::MAX as f64) as i64)
}

fn run(s: &mut Session, p: &Value) -> Result<Value> {
    if p.get("dontAskAgain").is_some_and(|v| !v.is_null()) {
        return Err(bad(CMD, "\"Don't ask again for this project\" is chosen only in the Generative Extend dialog, by the person at this computer"));
    }
    let clip = target(s, p).ok_or_else(|| bad(CMD, "select a video clip in the timeline (or pass `clip`)"))?;
    let seconds = match p.get("seconds").filter(|v| !v.is_null()) {
        None => 3.0,
        Some(v) => v.as_f64().ok_or_else(|| bad(CMD, "`seconds` must be a number between 1 and 10"))?,
    };
    if !seconds.is_finite() || !(1.0..=10.0).contains(&seconds) {
        return Err(bad(CMD, "`seconds` must be between 1 and 10"));
    }
    let side = match str_p(p, "side") {
        None | Some("end") => "end",
        Some("start") => "start",
        Some(_) => return Err(bad(CMD, "`side` must be \"end\" or \"start\"")),
    };
    let resume = match p.get("resume").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(v.as_str().filter(|r| request_id(r)).ok_or_else(|| bad(CMD, "`resume` must be a request id (letters, digits, - and _)"))?),
    };
    let mut params = json!({"seconds": seconds, "side": side});
    if let Some(prompt) = str_p(p, "prompt").map(str::trim).filter(|t| !t.is_empty()) {
        if prompt.chars().count() > MAX_PROMPT {
            return Err(bad(CMD, format!("`prompt` is longer than {MAX_PROMPT} characters")));
        }
        params["prompt"] = json!(prompt);
    }
    for key in ["model", "resolution"] {
        if let Some(v) = str_p(p, key).filter(|v| !v.is_empty()) {
            if v.len() > 120 || v.chars().any(char::is_control) {
                return Err(bad(CMD, format!("`{key}` is not a name the AI helper accepts")));
            }
            params[key] = json!(v);
        }
    }
    // a new request is paid and sends the frame away: never without an explicit yes, given now
    // or for this project on this computer (never by the project file)
    let confirmed = bool_p(p, "confirm") == Some(true);
    if resume.is_none() && !confirmed && !no_confirm(s) {
        return Err(bad(CMD, disclosure(&quote(str_p(p, "model"), seconds))));
    }
    if let Some(r) = resume {
        params["resume"] = json!(r);
    }
    // a second request for a clip whose request still runs would be paid for and then dropped
    // (the first result changes the clip): one at a time per clip
    if s.ai.jobs.iter().any(|pj| pj.kind == KIND && pj.fingerprint.generation == s.project_generation && pj.fingerprint.clips.iter().any(|c| c.clip == clip)) {
        return Err(bad(CMD, "a Generative Extend request for this clip is still running; wait for it or cancel it in the Jobs list"));
    }
    let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
    let (track, it) = q.find_item(clip).ok_or_else(|| bad(CMD, "no such clip"))?;
    // the result could not be placed: refuse before paying
    if q.track(track).is_some_and(|t| t.locked) {
        return Err(bad(CMD, "the clip's track is locked; unlock it first"));
    }
    let at_end = side == "end";
    let media_time = it.source_time_at(frame_time(it, q.settings.frame_rate.frame_duration(), at_end));
    let size = frame_size(q.settings.width, q.settings.height);
    let (name, item) = (it.name.clone(), it.item);
    let prepare = match resume {
        // the request exists already: no frame is made or sent
        Some(_) => None,
        None => {
            // a stand-in picture for missing media must never be sent to a paid model
            let resolved = s.project.resolve_media(item).map(|(root, m, _)| (root, m.offline));
            if resolved.is_some_and(|(_, made_offline)| made_offline) {
                return Err(bad(CMD, "the clip's media is offline; relink it first"));
            }
            let src = s.media.full_res_source(&s.project, item, &*s.services).filter(|src| src.info().has_video());
            let offline = [Some(item), resolved.map(|r| r.0)].into_iter().flatten().find_map(|i| s.media.offline_status(i));
            if let Some(why) = offline {
                return Err(bad(CMD, format!("the clip's media is offline ({}); relink it first", why.error)));
            }
            let src = src.ok_or_else(|| bad(CMD, "the clip has no picture to take a frame from"))?;
            #[cfg(test)]
            let hold = tests::hold_for(s);
            let prepare: crate::ai::Prepare = Box::new(move |dir: &Path, stop: &dyn Fn() -> bool, step: &mut dyn FnMut(f64)| {
                #[cfg(test)]
                tests::wait_while_held(hold, stop);
                if stop() {
                    return Err("stopped".into());
                }
                let info = src.info().video.clone().ok_or("the clip has no picture")?;
                let scale = (f64::from(size.0) / f64::from(info.width.max(1))).max(f64::from(size.1) / f64::from(info.height.max(1))).min(1.0) as f32;
                let frame = src.video_frame(FrameRequest { time: media_time, scale }).map_err(|e| format!("can't read the clip's frame: {e}"))?;
                step(0.5);
                let path = dir.join("frame.png");
                write_png(&path, &frame.to_rgba8(), frame.width, frame.height, size)?;
                step(1.0);
                Ok(vec![path.to_string_lossy().to_string()])
            });
            Some(prepare)
        }
    };
    fake_only(s).map_err(|e| bad(CMD, e))?;
    let label = format!("Generative Extend: {name}");
    let spec = JobSpec {
        kind: KIND,
        label: &label,
        clips: &[clip],
        params,
        // what the apply step uses: what was asked, never the helper's echo
        context: json!({"seconds": seconds, "atEnd": at_end, "name": name}),
        prepare,
        finish: Some(check_video),
        media: true,
        ..Default::default()
    };
    start_job(s, spec, bool_p(p, "wait").unwrap_or(false))
}

// ---------- the result ----------

/// The generated video among the result files.
fn video_file(files: &[PathBuf]) -> Option<&PathBuf> {
    files.iter().find(|f| f.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "mp4" | "mov" | "m4v")))
}

/// What [`check_video`] found on the job's thread.
struct Checked {
    duration: Tick,
}

/// The finisher, on the job's thread: the result must be a video FilmCraft opens, with a picture,
/// a length and a first frame that decodes. Anything else fails the job (nothing is imported and
/// the published files go).
fn check_video(
    files: &[PathBuf],
    _: &Value,
    services: &dyn crate::Services,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<Box<dyn std::any::Any + Send>, String> {
    let video = video_file(files).ok_or("the helper's result has no video")?;
    let dir = video.parent().ok_or("the helper's result has no folder")?;
    // regular, inside the result folder, within the size limit
    filmcraft_sidecar::open_result(video, dir, MAX_VIDEO_BYTES).map_err(|e| e.to_string())?;
    let path = video.to_string_lossy().to_string();
    let name = video.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let src = match services.reader(&path) {
        Some(r) => {
            let r = r.map_err(|e| format!("can't read the generated video: {e}"))?;
            filmcraft_media::reader::open_reader(&name, r, &filmcraft_codecs::reader_openers(), &[])
        }
        None => {
            let bytes = services.read_file_bounded(&path, MAX_VIDEO_BYTES).map_err(|e| format!("can't read the generated video: {e}"))?;
            filmcraft_media::open_bytes(&name, bytes.into(), &[])
        }
    }
    .map_err(|e| format!("the generated video cannot be opened: {e}"))?;
    let info = src.info();
    if !info.has_video() {
        return Err("the generated file has no picture".into());
    }
    if info.duration <= Tick::ZERO {
        return Err("the generated video has no length".into());
    }
    if stop() {
        return Err("stopped".into());
    }
    src.video_frame(FrameRequest::full(Tick::ZERO)).map_err(|e| format!("the generated video's first frame cannot be decoded: {e}"))?;
    Ok(Box::new(Checked { duration: info.duration }))
}

/// The "Generated" bin, made if it is not there.
fn generated_bin(s: &mut Session) -> Result<BinId> {
    let existing = s.project.root.children.iter().find_map(|e| match e {
        BinEntry::Bin(b) if b.name == BIN => Some(b.id),
        _ => None,
    });
    if let Some(id) = existing {
        return Ok(id);
    }
    s.edit("Generative Extend", |pr, _| Ok(pr.add_bin(BIN, None)))
}

/// What [`place`] needs.
struct Placement {
    seq: ItemId,
    clip: ClipId,
    path: PathBuf,
    seconds: f64,
    at_end: bool,
    name: String,
    /// The video's length as the job's thread found it (used when the import reports none).
    checked: Tick,
}

/// Import the generated video (published by the job's thread out of the cache into the project's
/// AI media folder) and place it next to the clip (see the module docs), one undo step.
pub(crate) fn apply(s: &mut Session, pj: &PendingAi, _result: &JobResult, files: &[PathBuf]) -> Result<()> {
    let video = video_file(files).ok_or_else(|| EngineError::Other("the helper's result has no video".into()))?.clone();
    // checked again (a file swapped after the job's check is refused)
    filmcraft_sidecar::open_result(&video, &pj.result_dir(), MAX_VIDEO_BYTES).map_err(|e| EngineError::Other(e.to_string()))?;
    let checked = pj
        .prepared
        .as_ref()
        .and_then(|p| p.downcast_ref::<Checked>())
        .map(|c| c.duration)
        .ok_or_else(|| EngineError::Other("the result was not checked on the job's thread".into()))?;
    let clip = pj.fingerprint.clips.first().map(|c| c.clip).ok_or_else(|| EngineError::Other("no target clip".into()))?;
    let ctx = &pj.context;
    let seconds = ctx.get("seconds").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(3.0).clamp(1.0, 10.0);
    let at_end = ctx.get("atEnd").and_then(Value::as_bool).unwrap_or(true);
    let name = ctx.get("name").and_then(Value::as_str).unwrap_or("Clip").to_string();
    let (seq, video_name) = (pj.fingerprint.seq, video.file_name().map(|n| n.to_owned()));
    crate::ai::apply_with_media(s, pj, "Generative Extend", files, move |moved| {
        let path = moved.into_iter().find(|f| f.file_name().map(|n| n.to_owned()) == video_name).unwrap_or(video);
        let step: Step = Box::new(move |s: &mut Session| place(s, Placement { seq, clip, path, seconds, at_end, name, checked }));
        vec![step]
    })
}

fn place(s: &mut Session, pl: Placement) -> Result<()> {
    // the job's sequence, whichever is open now
    let active = s.state.active_sequence.replace(pl.seq);
    let r = place_in(s, &pl);
    s.state.active_sequence = active;
    r
}

fn place_in(s: &mut Session, pl: &Placement) -> Result<()> {
    let bin = generated_bin(s)?;
    let item = crate::commands::import_streamed(s, &pl.path.to_string_lossy(), Some(bin))?;
    let q = s.project.sequence(pl.seq).ok_or(EngineError::NoSequence)?;
    let (track, it) = q.find_item(pl.clip).ok_or_else(|| EngineError::Other("the clip was deleted".into()))?;
    let it = it.clone();
    let rate = q.settings.frame_rate;
    let fd = rate.frame_duration();
    let probed = s.project.item(item).and_then(|i| i.as_media()).map(|m| m.info.duration).filter(|d| *d > Tick::ZERO);
    let media = probed.unwrap_or(pl.checked);
    let want = ticks(pl.seconds).min(media);
    let dur = Tick(want.0 / fd.0.max(1) * fd.0.max(1));
    if dur < fd {
        return Err(EngineError::Other("the generated video is shorter than one frame".into()));
    }
    let at = if pl.at_end { it.end() } else { it.start };
    let mut made = None;
    let (clip_name, item_name) = (format!("{} (extended)", pl.name), format!("{} (extended)", pl.name));
    s.edit("Generative Extend", |pr, _| {
        if let Some(i) = pr.item_mut(item) {
            i.name = item_name;
        }
        made = pr.make_track_item(item, TrackKind::Video, at, TimeRange::new(Tick::ZERO, dur), rate);
        Ok(())
    })?;
    let mut ti = made.ok_or_else(|| EngineError::Other("the generated video cannot be placed".into()))?;
    ti.reverse = !pl.at_end;
    ti.name = clip_name;
    // the clip's look carries over (colour, Lumetri, opacity...); its Motion does not (the
    // video is framed by Fill Frame below), nor effects animated over the clip's own time
    let fresh = std::mem::take(&mut ti.effects);
    ti.effects = it
        .effects
        .iter()
        .filter_map(|e| if e.effect == "motion" || e.is_animated() { fresh.iter().find(|f| f.effect == e.effect).cloned() } else { Some(e.clone()) })
        .collect();
    for f in fresh {
        if !ti.effects.iter().any(|e| e.effect == f.effect) {
            ti.effects.push(f);
        }
    }
    let new_id = ti.id;
    let (clip, at_end) = (pl.clip, pl.at_end);
    s.edit_sequence("Generative Extend", move |seq, ctx, _| {
        // Transitions on the extended edge move to the new clip's outer edge. A transition on
        // another track that will move (sync-locked, like insert) and sits on a cut at the insert
        // point loses its partner: there the new clip leaves a gap. With `end` it becomes a fade
        // in of the item that moves later, with `start` a fade out of the item that stays.
        let mut moved: Vec<(TrackId, TransitionId, Tick, Option<ClipId>, Option<ClipId>)> = Vec::new();
        for t in seq.all_tracks() {
            let gap = !t.locked && (t.id == track || t.sync_lock);
            for tr in &t.transitions {
                if t.id == track {
                    if at_end && tr.from == Some(clip) {
                        moved.push((t.id, tr.id, tr.start.saturating_add(dur), Some(new_id), tr.to));
                    } else if !at_end && tr.to == Some(clip) {
                        moved.push((t.id, tr.id, tr.start, tr.from, Some(new_id)));
                    }
                    continue;
                }
                let (Some(from), Some(to)) = (tr.from, tr.to) else { continue };
                let on_cut = t.item(from).is_some_and(|i| i.end() == at) && t.item(to).is_some_and(|i| i.start == at);
                if gap && on_cut {
                    if at_end {
                        moved.push((t.id, tr.id, at.saturating_add(dur), None, Some(to)));
                    } else {
                        moved.push((t.id, tr.id, at.saturating_sub(tr.duration), Some(from), None));
                    }
                }
            }
        }
        edit::insert(seq, vec![(track, ti)], ctx)?;
        for t in seq.all_tracks_mut() {
            for tr in t.transitions.iter_mut() {
                if let Some((_, _, start, from, to)) = moved.iter().find(|m| m.0 == t.id && m.1 == tr.id) {
                    (tr.start, tr.from, tr.to) = (*start, *from, *to);
                }
            }
        }
        Ok(())
    })?;
    // covers the frame like the source did (the model's aspect is close to, not exactly, the
    // sequence's): the Fill Frame command's own step
    let fill = crate::find_command("clip.fillFrame").map(|c| c.run);
    if fill.is_none_or(|run| run(s, &json!({"clips": [new_id.0]})).is_err()) {
        // no frame size to fill from: fitted instead
        s.edit_sequence("Generative Extend", move |seq, _, _| {
            if let Some((_, it)) = seq.find_item_mut(new_id) {
                it.scale_to_frame = true;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "ai_extend_tests.rs"]
mod tests;
