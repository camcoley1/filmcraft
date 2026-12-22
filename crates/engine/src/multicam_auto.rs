//! Clip ▸ Multi-Camera ▸ Auto-Switch by Speaker (`multicam.autoSwitch`).
//!
//! `multicam.autoSwitch {clip?, speakers?, wideCamera?, wideAfterSeconds?, minShotSeconds=2,
//! leadSeconds=0.1, in?, out?, videoOnly?}` cuts a multi-camera clip to whoever is talking. The
//! words come from the transcripts of the audio in the clip's multi-camera source sequence
//! ([`filmcraft_edit::transcript::sequence_speech`]: a clip of a subclip reads the transcript of
//! the subclip's media, through its own source range), moved onto the outer timeline; each word's
//! speaker label picks a camera. The labels are the ones `transcript.generate {"diarize": true}`
//! stores (or a transcript brought with `transcript.set`):
//!
//! - `speakers` maps a speaker name to a camera (1-based, in shown order, as `multicam.cutToCamera`
//!   takes it); a speaker not listed gets camera `n + 1` for speaker index `n`;
//! - a speaker with no camera of that number gets `wideCamera`, else camera 1 (reported as
//!   `unmappedSpeakers`).
//!
//! Which time a transcript covers is carried apart from its words: no words is not silence. The
//! source's audio is covered where a clip plays media that has a transcript (an empty transcript
//! covers its clip too: it says nobody speaks there). Time where the multi-camera clip plays audio
//! without a transcript (an untranscribed camera, a clip played reversed or held), or no transcribed
//! audio at all, is never treated as silence (no wide shot) nor as anyone speaking (no turn); it is
//! reported as `untranscribed`. As with Remove Pauses, nothing is invented where the transcript is
//! missing.
//!
//! The clip is the one named by `clip`/`clips` (which must be an enabled multi-camera video clip:
//! nothing else is switched instead), else the selected multi-camera clip, else the one at the
//! playhead. A clip that was cut before (by an earlier run, `multicam.cutToCamera` or a recording)
//! is several pieces: the whole run of contiguous pieces of the same source is switched, so a
//! re-run is complete, and `in` / `out` (ticks, `inSeconds`, …) limit it.
//!
//! The cuts ([`filmcraft_edit::multicam_auto::auto_switch`]) are applied through the same path as a
//! recorded pass, as one undo step, to the clip's video and, with Audio Follows Video, its linked
//! multi-camera audio. Clips with a speed change, reverse or frame hold are refused, and so is a
//! clip whose source has no transcript or no speaker labels: nothing is changed then.

use std::collections::{BTreeMap, BTreeSet};

use filmcraft_edit as edit;
use filmcraft_edit::multicam::Cut;
use filmcraft_edit::multicam_auto::{AutoParams, SpeechWord, auto_switch};
use filmcraft_edit::transcript::{SeqWord, sequence_speech};
use filmcraft_project::{ItemId, MulticamAudio, Sequence, TrackId, TrackItem, TrackKind};
use filmcraft_time::{Tick, TimeRange};
use serde_json::{Value, json};

use crate::commands::{CommandSpec, NamedKeys, bad, bool_p, clip_p, clips_p, has_seq, time_p};
use crate::multicam::multicam_clip_at;
use crate::{EngineError, Result, Session};

const CMD: &str = "multicam.autoSwitch";

pub(crate) fn commands() -> Vec<CommandSpec> {
    vec![CommandSpec {
        id: CMD,
        label: "Auto-Switch by Speaker",
        menu: &["Clip", "Multi-Camera"],
        shortcut: None,
        params: r#"{"clip":id?,"speakers":{"Speaker 1":camera,..}?,"wideCamera":camera?,"wideAfterSeconds":f?,"minShotSeconds":f=2,"leadSeconds":f=0.1,"in":ticks?,"out":ticks?,"videoOnly":bool?}"#,
        enabled: can_auto_switch,
        run: auto_switch_cmd,
        journal: true,
        named: NamedKeys::NONE,
    }]
}

/// The multi-camera clip to switch and the contiguous pieces of its source around it.
struct Target {
    track: TrackId,
    clip: TrackItem,
    /// The pieces (in time order) of the same source that follow each other without a gap and show
    /// a continuous stretch of it, `clip` among them.
    run: Vec<TrackItem>,
}

/// `clip`/`clips` named in the parameters (even if empty): an explicit target.
fn explicit(p: &Value) -> bool {
    p.get("clips").is_some_and(|v| !v.is_null()) || p.get("clip").is_some_and(|v| !v.is_null())
}

/// A piece of a run plays its source forward at normal speed.
fn plain(i: &TrackItem) -> bool {
    (i.speed - 1.0).abs() <= 1e-9 && !i.reverse && i.frame_hold.is_none()
}

fn target(s: &Session, p: &Value) -> Result<Target> {
    let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
    let usable = |i: &TrackItem| i.enabled && i.multicam.is_some_and(|m| m.enabled) && s.project.sequence(i.item).is_some();
    let found = |c| q.find_item(c).and_then(|(tid, it)| (q.track(tid)?.kind == TrackKind::Video && usable(it)).then(|| (tid, it.clone())));
    let anchor = if explicit(p) {
        // what was named, or an error: never another clip
        let named: Vec<_> = match p.get("clips").and_then(Value::as_array) {
            Some(a) => a.iter().filter_map(Value::as_u64).map(filmcraft_project::ClipId).collect(),
            None => clip_p(p, "clip").into_iter().collect(),
        };
        let first = named.first().copied();
        named.into_iter().find_map(found).ok_or_else(|| match first {
            Some(c) => bad(CMD, format!("clip {} is not an enabled multi-camera video clip", c.0)),
            None => bad(CMD, "`clip` / `clips` name no clip"),
        })?
    } else {
        clips_p(s, p)
            .into_iter()
            .find_map(found)
            .or_else(|| multicam_clip_at(s, s.playhead()))
            .ok_or_else(|| EngineError::Other("no multi-camera clip selected or at the playhead".into()))?
    };
    let (track, clip) = anchor;
    let items = &q.track(track).ok_or(EngineError::NoSequence)?.items;
    let at = items.iter().position(|i| i.id == clip.id).ok_or(EngineError::NoSequence)?;
    // a piece of the run: enabled, plain speed, and it picks up exactly where the one before it
    // stopped (both ends are checked, so the run grows neither way into a disabled or changed piece)
    let follows = |a: &TrackItem, b: &TrackItem| {
        a.item == b.item && usable(a) && plain(a) && usable(b) && plain(b) && a.end() == b.start && a.source_out() == b.source_in
    };
    let pair = |i: usize, j: usize| items.get(i).zip(items.get(j)).is_some_and(|(a, b)| follows(a, b));
    if !plain(&clip) {
        return Err(bad(CMD, format!("clip {} has a speed change, reverse or frame hold: reset it first", clip.id.0)));
    }
    let (mut lo, mut hi) = (at, at);
    while lo > 0 && pair(lo - 1, lo) {
        lo -= 1;
    }
    while pair(hi, hi + 1) {
        hi += 1;
    }
    let run: Vec<TrackItem> = items.get(lo..=hi).map(<[TrackItem]>::to_vec).unwrap_or_else(|| vec![clip.clone()]);
    Ok(Target { track, clip, run })
}

fn media_of(s: &Session, item: ItemId) -> Option<ItemId> {
    s.project.resolve_media(item).map(|(root, _, _)| root)
}

/// The transcript of the media an audio clip plays, when it has one.
fn has_transcript(s: &Session, it: &TrackItem) -> bool {
    s.project.transcripts.contains_key(&media_of(s, it.item).unwrap_or(it.item))
}

fn can_auto_switch(s: &Session) -> std::result::Result<(), String> {
    has_seq(s)?;
    let t = target(s, &Value::Null).map_err(|e| e.to_string())?;
    let src = s.project.sequence(t.clip.item).ok_or("the clip has no multi-camera source")?;
    let any_words = src.audio_tracks.iter().flat_map(|tr| tr.items.iter()).filter(|i| i.enabled).any(|i| {
        let media = media_of(s, i.item).unwrap_or(i.item);
        s.project.transcripts.get(&media).is_some_and(|tr| !tr.words.is_empty())
    });
    if !any_words {
        return Err("the multi-camera source's audio has no transcript (Transcribe with speaker labels first)".into());
    }
    Ok(())
}

/// Audio tracks of the multi-camera source whose speech the switch has to know about: the ones the
/// clip can play. With Switch Audio any camera's audio may be heard, so every camera counts.
fn listened_tracks(src: &Sequence) -> Vec<TrackId> {
    let mut v: Vec<TrackId> = match &src.multicam {
        Some(mc) if mc.audio == MulticamAudio::SwitchAudio => (0..mc.cameras.len()).flat_map(|a| mc.audible_tracks(Some(a))).collect(),
        Some(mc) => mc.audible_tracks(None),
        None => src.audio_tracks.iter().filter(|t| !t.muted).map(|t| t.id).collect(),
    };
    v.sort_unstable_by_key(|t| t.0);
    v.dedup();
    v
}

/// Sorted, merged ranges.
fn merged(mut r: Vec<(Tick, Tick)>) -> Vec<(Tick, Tick)> {
    r.retain(|x| x.1 > x.0);
    r.sort_unstable();
    let mut out: Vec<(Tick, Tick)> = Vec::new();
    for (a, b) in r {
        match out.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The parts of `[lo, hi)` that `cover` (sorted, merged) leaves out.
fn gaps(cover: &[(Tick, Tick)], lo: Tick, hi: Tick) -> Vec<(Tick, Tick)> {
    let mut out = Vec::new();
    let mut at = lo;
    for &(a, b) in cover {
        if b <= at {
            continue;
        }
        if a >= hi {
            break;
        }
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
    }
    if at < hi {
        out.push((at, hi));
    }
    out
}

/// Source time in `[lo, hi)` no transcript speaks for: where no clip plays transcribed media, and
/// where a listened-to clip plays audio without a transcript (or plays it in a way the sequence
/// transcript reads no words from: reversed, held or at no speed). Also whether any transcribed
/// clip is there at all.
fn untranscribed(s: &Session, src: &Sequence, lo: Tick, hi: Tick) -> (Vec<(Tick, Tick)>, bool) {
    let listened = listened_tracks(src);
    let mut known = Vec::new();
    let mut unknown = Vec::new();
    for tr in &src.audio_tracks {
        for it in tr.items.iter().filter(|i| i.enabled) {
            let reads_words = has_transcript(s, it) && !it.reverse && it.frame_hold.is_none() && it.speed > 0.0;
            let r = (it.start, it.end());
            if reads_words {
                known.push(r);
            } else if listened.contains(&tr.id) {
                unknown.push(r);
            }
        }
    }
    let known = merged(known);
    let any = gaps(&known, lo, hi) != vec![(lo, hi)];
    unknown.extend(gaps(&known, lo, hi));
    let clipped = unknown.into_iter().map(|(a, b)| (a.max(lo), b.min(hi))).collect();
    (merged(clipped), any && lo < hi)
}

fn seconds_p(p: &Value, key: &str, default: f64) -> Result<Tick> {
    let v = match p.get(key).filter(|v| !v.is_null()) {
        None => default,
        Some(v) => v.as_f64().ok_or_else(|| bad(CMD, format!("`{key}` must be a number of seconds")))?,
    };
    if !v.is_finite() || !(0.0..=3600.0).contains(&v) {
        return Err(bad(CMD, format!("`{key}` must be between 0 and 3600 seconds")));
    }
    Ok(Tick::from_seconds_f64(v))
}

fn auto_switch_cmd(s: &mut Session, p: &Value) -> Result<Value> {
    if s.mcrec.active() {
        return Err(bad(CMD, "stop the multi-camera recording first"));
    }
    let Target { track, clip, run } = target(s, p)?;
    let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
    if q.track(track).is_none_or(|t| t.locked) {
        return Err(bad(CMD, "the clip's video track is locked"));
    }
    let src = s.project.sequence(clip.item).ok_or_else(|| bad(CMD, "the clip has no multi-camera source"))?;
    let shown = src.cameras().shown_angles();
    if shown.is_empty() {
        return Err(bad(CMD, "the multi-camera source has no camera shown"));
    }
    let angle_of = |i: usize| shown.get(i).and_then(|a| u32::try_from(*a).ok());
    let camera = |n: &Value, what: &str| -> Result<u32> {
        let n = n.as_u64().filter(|n| *n >= 1).ok_or_else(|| bad(CMD, format!("{what} must be a camera number (1 or more)")))?;
        usize::try_from(n - 1).ok().and_then(angle_of).ok_or_else(|| bad(CMD, format!("there is no camera {n} ({} shown)", shown.len())))
    };
    let wide = p.get("wideCamera").filter(|v| !v.is_null()).map(|v| camera(v, "`wideCamera`")).transpose()?;
    let wide_after = match p.get("wideAfterSeconds").filter(|v| !v.is_null()) {
        Some(_) if wide.is_none() => return Err(bad(CMD, "`wideAfterSeconds` needs `wideCamera`")),
        Some(_) => Some(seconds_p(p, "wideAfterSeconds", 0.0)?),
        None => None,
    };
    let params = AutoParams { wide, min_shot: seconds_p(p, "minShotSeconds", 2.0)?, wide_after, lead: seconds_p(p, "leadSeconds", 0.1)? };
    let mut by_name: BTreeMap<String, u32> = BTreeMap::new();
    match p.get("speakers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (name, n) in m {
                by_name.insert(name.clone(), camera(n, &format!("the camera of {name:?}"))?);
            }
        }
        Some(_) => return Err(bad(CMD, "`speakers` must map speaker names to camera numbers")),
    }
    // range on the outer timeline: the whole run, limited by in / out
    let (Some(first), Some(last)) = (run.first(), run.last()) else { return Err(bad(CMD, "no clip")) };
    let (mut lo, mut hi) = (first.start, last.end());
    if let Some(t) = time_p(s, p, "in") {
        lo = lo.max(t);
    }
    if let Some(t) = time_p(s, p, "out") {
        hi = hi.min(t);
    }
    if hi <= lo {
        return Err(bad(CMD, "the range is empty"));
    }
    // the run shows one continuous stretch of the source, at normal speed
    let (s_in, s_out) = (first.source_in, last.source_out());
    let to_outer = |t: Tick| first.start + (t.max(s_in).min(s_out) - s_in);
    let to_source = |t: Tick| s_in + (t - first.start);
    let (unknown_src, any_transcribed) = untranscribed(s, src, to_source(lo), to_source(hi));
    if !any_transcribed {
        return Err(EngineError::Other(
            "no audio of the multi-camera clip has a transcript in the range: transcribe it first (transcript.generate with `diarize` for speaker labels)"
                .into(),
        ));
    }
    let unknown: Vec<TimeRange> = unknown_src.iter().map(|&(a, b)| TimeRange::from_bounds(to_outer(a).max(lo), to_outer(b).min(hi))).collect();
    let speech = sequence_speech(src, &s.project.transcripts, |id| media_of(s, id));
    let labels_anywhere = speech.shown.iter().any(|w| w.speaker.is_some());
    let mut unmapped = BTreeSet::new();
    let mut words = Vec::new();
    let mut labelled = 0usize;
    // On the outer timeline inside the range, or None.
    let place = |w: &SeqWord| -> Option<(Tick, Tick)> {
        if w.end <= s_in || w.start >= s_out {
            return None;
        }
        let (a, b) = (to_outer(w.start).max(lo), to_outer(w.end).min(hi));
        (b > lo && a < hi).then_some((a, b.max(a)))
    };
    for w in &speech.shown {
        let Some((a, b)) = place(w) else { continue };
        let angle = w.speaker.as_ref().map(|name| {
            labelled += 1;
            let index = s.project.transcripts.get(&w.item).and_then(|t| t.words.get(w.index)).and_then(|x| x.speaker);
            by_name.get(name).copied().or_else(|| index.and_then(|i| usize::try_from(i).ok()).and_then(angle_of)).unwrap_or_else(|| {
                unmapped.insert(name.clone());
                wide.or_else(|| angle_of(0)).unwrap_or(0)
            })
        });
        words.push(SpeechWord { start: a, end: b, angle });
    }
    // speech the sequence transcript leaves out (a second microphone, word parts at clip edges) is
    // speech all the same: it keeps cuts out of itself and is no silence, but picks no camera
    for w in speech.hidden.iter().chain(&speech.trimmed) {
        if let Some((a, b)) = place(w) {
            words.push(SpeechWord { start: a, end: b, angle: None });
        }
    }
    if labelled == 0 {
        return Err(EngineError::Other(if words.is_empty() {
            "the transcript has no words in the range".into()
        } else if labels_anywhere {
            "the words in the range have no speaker label (other parts of the transcript do)".into()
        } else {
            "the transcript has no speaker labels: transcribe again with speaker labels (transcript.generate with `diarize`)".into()
        }));
    }
    words.sort_by_key(|w| (w.start, w.end));
    let follows = s.state.multicam_audio_follows_video && !bool_p(p, "videoOnly").unwrap_or(false);
    let cuts: Vec<Cut> =
        auto_switch(&words, &unknown, TimeRange::from_bounds(lo, hi), &params).into_iter().map(|c| Cut { switch_audio: follows, ..c }).collect();
    if cuts.is_empty() {
        return Err(EngineError::Other("no cuts: the range has no labelled speech".into()));
    }
    let q = s.active_sequence().ok_or(EngineError::NoSequence)?;
    let mut tracks = vec![track];
    if follows {
        let links: Vec<u64> = run.iter().filter_map(|i| i.link).collect();
        let partners = q.audio_tracks.iter().filter(|t| t.items.iter().any(|i| i.multicam.is_some() && i.link.is_some_and(|l| links.contains(&l))));
        tracks.extend(partners.map(|t| t.id));
    }
    let source = clip.item;
    let applied = cuts.clone();
    let range = TimeRange::from_bounds(lo, hi);
    s.edit_sequence("Auto-Switch by Speaker", move |seq, ctx, _| {
        edit::multicam::record(seq, &tracks, source, &applied, hi, ctx);
        Ok(edit::multicam_auto::heal_lone_pieces(seq, &tracks, source, range))
    })?;
    let camera_of = |angle: u32| shown.iter().position(|a| u32::try_from(*a).ok() == Some(angle)).map(|i| i + 1);
    let list: Vec<Value> =
        cuts.iter().map(|c| json!({"time": c.time.0, "seconds": c.time.seconds(), "angle": c.angle, "camera": camera_of(c.angle)})).collect();
    let gaps: Vec<Value> = unknown.iter().filter(|r| r.end() > r.start).map(|r| json!({"start": r.start.0, "end": r.end().0})).collect();
    let untranscribed_seconds: f64 = unknown.iter().map(|r| r.duration.seconds().max(0.0)).sum();
    let mut out = json!({
        "clip": clip.id.0,
        "pieces": run.len(),
        "cuts": list,
        "words": words.len(),
        "unmappedSpeakers": unmapped,
        "untranscribed": gaps,
        "untranscribedSeconds": untranscribed_seconds,
    });
    if !gaps.is_empty() {
        out["note"] =
            json!(format!("{untranscribed_seconds:.1} s of the range has no transcript: it was not treated as silence (no wide shot) nor as anyone speaking"));
    }
    Ok(out)
}
