//! `ai.stems` (M6b): split a clip's audio into vocals, drums, bass and other.
//!
//! `ai.stems {clips?, place=false, bandwidth="16k", wait=false}` starts one helper job per
//! selected clip with audio (a linked video and audio pair counts once; clips playing other
//! channels or streams of the same range each get their own). Every clip is checked before any
//! job starts ([`super::audio::audio_target`]): a clip that has audio but cannot be split (remixed,
//! a source position out of range, more than [`MAX_SECONDS`] of source) fails the command with
//! the reason and nothing starts. The job's thread decodes the part of the source the clip plays,
//! plus [`PAD_S`] on each side (the clip's audio stream and channels), to a 44.1 kHz float WAV in
//! the job folder with FilmCraft's own decoders ([`super::audio::decode_to_wav`]), and the helper
//! splits that. The decoded range starts on a 44.1 kHz sample, so a stem's media time is the
//! source's media time minus an exact offset: sample-accurate alignment whatever the source's
//! rate.
//!
//! The stems become project media ([`super::JobSpec::media`]): the job's thread publishes the
//! four WAV files out of the AI cache into the project's AI media folder ([`super::media_dir`]:
//! `<project> AI Media/stems/<job>/` next to the saved project, or the Captured scratch disk, or
//! the data folder for an unsaved project), so pruning the cache never takes them. A job that
//! fails or is cancelled while it runs leaves no files ([`super::start_job`]).
//!
//! Where they go in the project, as in fork main: the result is applied in one undo step
//! ("Extract Stems"), imported into a new bin "Stems: <clip>" at the project's root and, with
//! `place`, put on four new audio tracks (vocals, drums, bass, other, added after the last audio
//! track) with the clip's start, duration, speed and direction and its source In shifted by the
//! offset; the clip itself is not changed. A stem whose length differs from the decoded range's
//! fails the apply and nothing is added. When the clip's sequence is not the open one, the stems
//! are imported and not placed (a toast says so).

use std::time::Duration;

use filmcraft_project::{BinId, ClipId, ItemId, TrackId, TrackKind};
use filmcraft_time::{TICKS_PER_SECOND, Tick, TimeRange};
use serde_json::{Value, json};

use super::audio::{AudioTarget, Refused, audio_target, decode_to_wav};
use crate::commands::{bool_p, clips_p, has_seq};
use crate::{EngineError, Result, Session};

pub(crate) const PARAMS: &str = r#"{"clips":[id]?,"place":bool=false (also put the stems on new audio tracks under the clip),"bandwidth":"16k"|"11k"="16k" (how high the model separates; above it the stems are silent),"wait":bool=false}"#;

/// The stems, in track order.
pub const STEMS: [&str; 4] = ["vocals", "drums", "bass", "other"];
/// Longest range separated (20 minutes): the clip's used source range with its padding.
pub const MAX_SECONDS: f64 = 1200.0;
/// Source decoded on each side of what the clip plays (context for the separation, and room to
/// trim the placed stems a little).
pub const PAD_S: f64 = 2.0;
/// The model's sample rate.
pub const RATE: u32 = 44_100;
/// Largest stem file read (20 minutes of 44.1 kHz stereo float is about 430 MB).
const MAX_STEM_BYTES: u64 = 2 << 30;
/// A stem may differ from the decoded length by this much.
const LENGTH_SLACK_S: f64 = 0.05;
/// What the command says when no selected clip has audio.
const NO_AUDIO: &str = "select a clip with audio in the timeline";

/// A clip's decode target and the link group it is in.
struct Target {
    t: AudioTarget,
    link: Option<u64>,
}

impl Target {
    /// Another clip that this one's stems would duplicate: the same media, stream, channels and
    /// range, or (a video clip) its linked audio clip playing the same range.
    fn covered_by(&self, o: &Target) -> bool {
        let range = (&self.t.path, self.t.offset, self.t.samples) == (&o.t.path, o.t.offset, o.t.samples);
        self.t.same_input(&o.t) || (range && !self.t.audio_track && o.t.audio_track && self.link.is_some() && self.link == o.link)
    }
}

fn target(s: &Session, c: ClipId) -> std::result::Result<Target, Refused> {
    let t = audio_target(s, c, RATE, PAD_S, MAX_SECONDS, false)?;
    let link = s.active_sequence().and_then(|q| q.find_item(c)).and_then(|(_, it)| it.link);
    Ok(Target { t, link })
}

pub(crate) fn enabled(s: &Session) -> std::result::Result<(), String> {
    super::helper_ready(s, "stems")?;
    has_seq(s)?;
    // a clip with audio that cannot be split still enables the command, which then says why
    if s.state.selection.iter().any(|c| !matches!(target(s, *c), Err(Refused::Skip))) { Ok(()) } else { Err(NO_AUDIO.into()) }
}

/// The selected clips' targets, every clip checked before any job starts: a linked video and
/// audio pair is split once, from its audio clip (audio clips come first); a clip listed twice
/// counts once.
fn targets(s: &Session, clips: Vec<ClipId>) -> Result<Vec<Target>> {
    let mut picked: Vec<ClipId> = Vec::with_capacity(clips.len());
    for c in clips {
        if !picked.contains(&c) {
            picked.push(c);
        }
    }
    picked.sort_by_key(|c| target(s, *c).map_or(1, |t| u8::from(!t.t.audio_track)));
    let mut out: Vec<Target> = Vec::new();
    for c in picked {
        match target(s, c) {
            Ok(t) => {
                if !out.iter().any(|o| t.covered_by(o)) {
                    out.push(t);
                }
            }
            // a clip that has audio but cannot be split stops the command; others are skipped
            Err(Refused::Hard(e)) => return Err(EngineError::Other(e)),
            Err(Refused::Skip) => {}
        }
    }
    Ok(out)
}

pub(crate) fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let place = bool_p(p, "place").unwrap_or(false);
    let bandwidth = match p.get("bandwidth").filter(|v| !v.is_null()) {
        None => "16k",
        Some(b) => match b.as_str() {
            Some(b @ ("16k" | "11k")) => b,
            _ => return Err(crate::commands::bad("ai.stems", format!("`bandwidth` is \"16k\" or \"11k\", not {b}"))),
        },
    };
    let wait = bool_p(p, "wait").unwrap_or(false);
    let targets = targets(s, clips_p(s, p))?;
    if targets.is_empty() {
        return Err(EngineError::Other(NO_AUDIO.into()));
    }
    // every source is opened before any job starts, so a clip that cannot be read starts nothing
    let mut inputs = Vec::with_capacity(targets.len());
    for Target { t, .. } in targets {
        // FilmCraft's own decode at full resolution, never a proxy's sound
        let src =
            s.media.full_res_source(&s.project, t.item, &*s.services).ok_or_else(|| EngineError::Other(format!("{}: the media cannot be read", t.name)))?;
        inputs.push((t, src));
    }
    let mut jobs = Vec::with_capacity(inputs.len());
    for (t, src) in inputs {
        // CPU separation runs at a few times real time: allow 6x the range plus 10 minutes
        let timeout = Duration::from_secs_f64(t.seconds() * 6.0 + 600.0);
        let wav = t.wav(false);
        let clips = [t.clip];
        let spec = super::JobSpec {
            kind: "stems",
            label: "Extract Stems",
            clips: &clips,
            params: json!({"stems": STEMS, "maxSeconds": MAX_SECONDS, "bandwidth": bandwidth}),
            context: json!({"name": t.name, "place": place, "offset": t.offset_ticks().0, "samples": t.samples}),
            timeout: Some(timeout),
            prepare: Some(Box::new(move |dir: &std::path::Path, stop: &dyn Fn() -> bool, progress: &mut dyn FnMut(f64)| {
                let path = dir.join("source.wav");
                decode_to_wav(&*src, &wav, &path, stop, progress)?;
                Ok(vec![path.to_string_lossy().to_string()])
            })),
            // not placed, the stems depend only on the media the clip plays, not on where it sits
            loose: !place,
            media: true,
            ..Default::default()
        };
        jobs.push(super::start_job(s, spec, wait)?);
    }
    Ok(if jobs.len() == 1 { jobs.remove(0) } else { json!({"jobs": jobs}) })
}

pub(crate) fn apply(s: &mut Session, pj: &super::PendingAi, files: &[std::path::PathBuf]) -> Result<()> {
    let dir = pj.result_dir();
    let mut stems = Vec::with_capacity(STEMS.len());
    for stem in STEMS {
        let name = format!("{stem}.wav");
        let f = files
            .iter()
            .find(|f| f.file_name().is_some_and(|n| n.to_string_lossy() == name))
            .ok_or_else(|| EngineError::Other(format!("the helper wrote no {name}")))?;
        // checked again on open (a file swapped after the job's check is refused)
        filmcraft_sidecar::open_result(f, &dir, MAX_STEM_BYTES).map_err(|e| EngineError::Other(e.to_string()))?;
        stems.push(f.clone());
    }
    let name = pj.context.get("name").and_then(Value::as_str).unwrap_or("Clip").to_string();
    let seq = pj.fingerprint.seq;
    let want_place = pj.context.get("place").and_then(Value::as_bool).unwrap_or(false);
    let place = want_place && s.state.active_sequence == Some(seq);
    let offset = Tick(pj.context.get("offset").and_then(Value::as_i64).unwrap_or(0));
    let seconds = pj.context.get("samples").and_then(Value::as_i64).unwrap_or(0) as f64 / f64::from(RATE);
    let clip = pj.fingerprint.clips.first().map(|c| c.clip).ok_or_else(|| EngineError::Other("no target clip".into()))?;
    let bin_name = format!("Stems: {name}");
    let r = super::apply_with_media(s, pj, "Extract Stems", &stems, move |moved| {
        let paths: Vec<String> = moved.iter().map(|p| p.to_string_lossy().to_string()).collect();
        let import: super::Step = Box::new(move |s: &mut Session| {
            let bin: BinId = s.edit("Extract Stems", |pr, _| Ok(pr.add_bin(&bin_name, None)))?;
            // each stem imported as a media file, not through File ▸ Import: Project Settings ▸
            // Ingest would copy the stems out of their folder (left behind when this apply fails)
            // and Automatically transcribe clips would fail the apply without speech to text
            let mut items: Vec<ItemId> = Vec::with_capacity(paths.len());
            for path in &paths {
                let id =
                    crate::commands::import_streamed(s, path, Some(bin)).map_err(|e| EngineError::Other(format!("importing the stems failed: {path}: {e}")))?;
                items.push(id);
            }
            if items.len() != STEMS.len() {
                return Err(EngineError::Other("importing the stems failed: not four stems".into()));
            }
            for (stem, item) in STEMS.iter().zip(&items) {
                let d = s.project.item(*item).and_then(|i| i.as_media()).map(|m| m.info.duration.0 as f64 / TICKS_PER_SECOND as f64);
                if d.is_none_or(|d| (d - seconds).abs() > LENGTH_SLACK_S) {
                    return Err(EngineError::Other(format!("the {stem} stem is not as long as the decoded source")));
                }
            }
            if !place {
                return Ok(());
            }
            let added = s.execute("sequence.addTracks", json!({"video": 0, "audio": STEMS.len()}))?;
            let tracks: Vec<TrackId> = added["audio"].as_array().into_iter().flatten().filter_map(Value::as_u64).map(TrackId).collect();
            if tracks.len() != STEMS.len() {
                return Err(EngineError::Other("could not add the stem tracks".into()));
            }
            s.edit("Extract Stems", move |pr, _| {
                let rate = pr.sequence(seq).map(|q| q.settings.frame_rate).ok_or(EngineError::NoSequence)?;
                let it =
                    pr.sequence(seq).and_then(|q| q.find_item(clip)).map(|(_, it)| it.clone()).ok_or_else(|| EngineError::Other("the clip is gone".into()))?;
                // a stem's media time is the source's minus the offset of the decoded range
                let source_in =
                    Tick(it.source_in.0.checked_sub(offset.0).ok_or_else(|| EngineError::Other("the clip's source position is out of range".into()))?);
                for ((stem, item), track) in STEMS.iter().zip(&items).zip(&tracks) {
                    let range = TimeRange::new(source_in.max(Tick::ZERO), it.duration.max(Tick(1)));
                    let mut ti = pr
                        .make_track_item(*item, TrackKind::Audio, it.start, range, rate)
                        .ok_or_else(|| EngineError::Other(format!("cannot place the {stem} stem")))?;
                    (ti.start, ti.duration, ti.source_in, ti.speed, ti.reverse) = (it.start, it.duration, source_in, it.speed, it.reverse);
                    ti.name = format!("{name} ({stem})");
                    let q = pr.sequence_mut(seq).ok_or(EngineError::NoSequence)?;
                    q.audio_tracks.iter_mut().find(|t| t.id == *track).ok_or_else(|| EngineError::Other("a stem track is gone".into()))?.items.push(ti);
                }
                Ok(())
            })
        });
        vec![import]
    });
    if r.is_ok() && want_place && !place {
        s.toast("Stems imported; open the clip's sequence to place them");
    }
    r
}

#[cfg(test)]
#[path = "ai_stems_tests.rs"]
mod tests;
