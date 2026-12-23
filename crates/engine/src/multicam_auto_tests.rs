//! Auto-Switch by Speaker (`multicam.autoSwitch`).

use filmcraft_project::{ClipId, ItemId, TrackItem};
use filmcraft_time::{FrameRate, TICKS_PER_SECOND, Tick};
use serde_json::{Value, json};

use crate::Session;
use crate::multicam_tests::{a1, mc_session, v1};

fn tk(sec: f64) -> i64 {
    (sec * TICKS_PER_SECOND as f64).round() as i64
}

/// `(start, end, speaker)` words as a `transcript.set` transcript.
fn transcript(words: &[(f64, f64, u32)]) -> Value {
    json!({
        "language": "en",
        "speakers": [{"name": "Speaker 1"}, {"name": "Speaker 2"}, {"name": "Speaker 3"}],
        "words": words.iter().enumerate().map(|(i, (a, b, sp))| json!({"text": format!("w{i}"), "start": tk(*a), "end": tk(*b), "speaker": sp})).collect::<Vec<_>>(),
    })
}

fn set_transcript(s: &mut Session, item: ItemId, words: &[(f64, f64, u32)]) {
    s.execute("transcript.set", json!({"item": item.0, "transcript": transcript(words)})).unwrap();
}

/// A transcript that says nobody speaks.
fn set_silent_transcript(s: &mut Session, item: ItemId) {
    s.execute("transcript.set", json!({"item": item.0, "transcript": {"language": "en", "speakers": [], "words": []}})).unwrap();
}

/// Frame and angle of each cut of a result.
fn frames(r: &Value) -> Vec<(i64, u64)> {
    r["cuts"].as_array().unwrap().iter().map(|c| (FrameRate::FPS_24.frame_at(Tick(c["time"].as_i64().unwrap())), c["angle"].as_u64().unwrap())).collect()
}

fn angles(r: &Value) -> Vec<u64> {
    frames(r).into_iter().map(|(_, a)| a).collect()
}

const LEAD: f64 = 0.125;

/// Why a command is disabled ("" when it is enabled).
fn why(s: &Session, id: &str) -> String {
    crate::commands::find(id).and_then(|c| (c.enabled)(s).err()).unwrap_or_default()
}

/// The multi-camera source sequence of the session's clip, to change in place.
fn edit_source(s: &mut Session, src: ItemId, f: impl FnOnce(&mut filmcraft_project::Sequence)) {
    let mut p = (*s.project).clone();
    if let Some(q) = p.sequence_mut(src) {
        f(q);
    }
    s.project = std::sync::Arc::new(p);
}

/// The audio track of camera `n` (0-based) in the source.
fn camera_audio(s: &Session, src: ItemId, n: usize) -> filmcraft_project::TrackId {
    s.project.sequence(src).unwrap().multicam.as_ref().unwrap().cameras[n].audio_tracks[0]
}

#[test]
fn two_speakers_alternate_cameras_with_a_lead_and_one_undo_step() {
    let (mut s, items, _, _) = mc_session("camera1");
    // 4 s clip: speaker 1, speaker 2, speaker 1
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0), (0.6, 1.0, 0), (1.5, 2.0, 1), (2.1, 2.5, 1), (3.0, 3.5, 0)]);
    let before = s.project.clone();
    let undo = s.history.undo.len();
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    // cuts: start, 1.5 - 0.125 = 1.375 s (frame 33), 3.0 - 0.125 = 2.875 s (frame 69)
    assert_eq!(frames(&r), [(0, 0), (33, 1), (69, 0)], "{r}");
    assert_eq!(v1(&s), [(0, 0), (33, 1), (69, 0)]);
    assert_eq!(s.history.undo.len(), undo + 1, "one undo step");
    let after = s.project.clone();
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(*s.project, *before);
    assert_eq!(v1(&s), [(0, 0)]);
    s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(*s.project, *after, "redo brings the whole switch back");
    s.execute("edit.undo", json!({})).unwrap();
    // deterministic: the same run gives the same cuts
    let again = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    assert_eq!(frames(&again), frames(&r));
}

#[test]
fn explicit_speaker_cameras_and_audio_follows_video() {
    let (mut s, items, _, _) = mc_session("switch");
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (1.5, 2.5, 1), (3.0, 3.8, 0)]);
    s.execute("multicam.audioFollowsVideo", json!({"enabled": true})).unwrap();
    let r = s.execute("multicam.autoSwitch", json!({"speakers": {"Speaker 1": 3, "Speaker 2": 2}, "minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    assert_eq!(frames(&r), [(0, 2), (33, 1), (69, 2)], "{r}");
    assert_eq!(v1(&s), [(0, 2), (33, 1), (69, 2)]);
    assert_eq!(a1(&s), v1(&s), "the linked audio followed");
    // video only leaves the audio alone
    s.execute("edit.undo", json!({})).unwrap();
    s.execute("multicam.autoSwitch", json!({"speakers": {"Speaker 1": 3, "Speaker 2": 2}, "minShotSeconds": 0.5, "leadSeconds": LEAD, "videoOnly": true}))
        .unwrap();
    assert_ne!(a1(&s), v1(&s));
}

#[test]
fn short_turns_are_merged_and_cuts_never_land_inside_a_word() {
    let (mut s, items, _, _) = mc_session("camera1");
    // speaker 2 interjects 0.3 s inside speaker 1's talk, which has a long word at 2.0 to 3.2
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (1.2, 1.5, 1), (1.7, 2.0, 0), (2.0, 3.2, 0)]);
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 1.0, "leadSeconds": LEAD})).unwrap();
    assert_eq!(frames(&r), [(0, 0)], "the interjection is merged away: {r}");
    s.execute("edit.undo", json!({})).unwrap();
    // with a lead that would land inside the previous long word, the cut waits for the word to end
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (1.2, 2.45, 0), (2.5, 3.9, 1)]);
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": 0.2})).unwrap();
    let words = [(0.0, 1.0), (1.2, 2.45), (2.5, 3.9)];
    for c in r["cuts"].as_array().unwrap().iter().skip(1) {
        let t = c["time"].as_i64().unwrap();
        assert!(!words.iter().any(|(a, b)| tk(*a) < t && t < tk(*b)), "cut {t} inside a word");
    }
    assert!(r["cuts"].as_array().unwrap().len() >= 2);
}

#[test]
fn wide_camera_covers_a_long_silence() {
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 0.8, 0), (3.0, 3.8, 1)]);
    let r = s.execute("multicam.autoSwitch", json!({"wideCamera": 3, "wideAfterSeconds": 1.5, "minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    // speaker 1, wide from 0.8, speaker 2 from 2.875
    assert_eq!(frames(&r), [(0, 0), (19, 2), (69, 1)], "{r}");
    assert_eq!(r["untranscribed"], json!([]), "camera 1's audio is all the clip plays, and it is transcribed: {r}");
}

#[test]
fn lead_time_and_range_are_respected() {
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (1.5, 2.5, 1), (3.0, 3.8, 0)]);
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.2, "leadSeconds": 0.0, "inSeconds": 1.0, "outSeconds": 3.5})).unwrap();
    // range 1.0 to 3.5: the range's first speech is speaker 2's (at 1.5), so the first shot is
    // speaker 2's camera from 1.0; the cut back to speaker 1 is exactly at the word start (lead 0)
    assert_eq!(frames(&r), [(24, 1), (72, 0)], "{r}");
    assert_eq!(v1(&s)[0], (0, 0), "before the range nothing changed");
}

#[test]
fn disabled_reasons_and_errors() {
    let (mut s, items, _, _) = mc_session("camera1");
    assert!(!s.is_enabled("multicam.autoSwitch"));
    assert!(why(&s, "multicam.autoSwitch").contains("transcript"));
    let e = s.execute("multicam.autoSwitch", json!({})).unwrap_err().to_string();
    assert!(e.contains("transcript"), "{e}");
    // words without speakers
    s.execute(
        "transcript.set",
        json!({"item": items[0].0, "transcript": {"language": "en", "speakers": [], "words": [{"text": "hi", "start": tk(0.5), "end": tk(1.0)}]}}),
    )
    .unwrap();
    assert!(s.is_enabled("multicam.autoSwitch"));
    let before = s.project.clone();
    let e = s.execute("multicam.autoSwitch", json!({})).unwrap_err().to_string();
    assert!(e.contains("speaker labels") && e.contains("diarize"), "{e}");
    assert_eq!(*s.project, *before, "a refusal changes nothing");
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0)]);
    for bad in [
        json!({"wideCamera": 9}),
        json!({"wideAfterSeconds": 1.0}),
        json!({"speakers": {"Speaker 1": 0}}),
        json!({"speakers": "x"}),
        json!({"minShotSeconds": -1.0}),
        json!({"leadSeconds": 1e9}),
        json!({"leadSeconds": "soon"}),
        json!({"inSeconds": 3.0, "outSeconds": 2.0}),
    ] {
        assert!(s.execute("multicam.autoSwitch", bad.clone()).is_err(), "{bad}");
    }
    // a speaker with no camera falls back and is reported
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 2)]);
    let r = s.execute("multicam.autoSwitch", json!({"speakers": {"Speaker 1": 1}, "minShotSeconds": 0.1})).unwrap();
    assert_eq!(r["unmappedSpeakers"], json!([]), "speaker 3 maps to camera 3 by index: {r}");
    // no multi-camera clip
    let mut empty = Session::default();
    assert!(!empty.is_enabled("multicam.autoSwitch"));
    assert!(empty.execute("multicam.autoSwitch", json!({})).is_err());
}

fn set_clip(s: &mut Session, f: impl FnOnce(&mut TrackItem)) {
    let seq = s.state.active_sequence.unwrap();
    let mut p = (*s.project).clone();
    if let Some(it) = p.sequence_mut(seq).and_then(|q| q.video_tracks[0].items.first_mut()) {
        f(it);
    }
    s.project = std::sync::Arc::new(p);
}

#[test]
fn a_rerun_covers_every_piece_and_matches_a_fresh_run() {
    let words = [(0.0, 0.8, 0), (1.0, 1.4, 1), (1.6, 3.9, 0)];
    let (mut fresh, items, _, _) = mc_session("camera1");
    set_transcript(&mut fresh, items[0], &words);
    fresh.execute("multicam.autoSwitch", json!({"minShotSeconds": 2.0, "leadSeconds": LEAD})).unwrap();
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &words);
    let first = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.3, "leadSeconds": LEAD})).unwrap();
    assert!(first["cuts"].as_array().unwrap().len() >= 3, "{first}");
    assert!(v1(&s).len() >= 3);
    // the playhead is on the first piece only; the re-run still takes the whole run
    s.set_playhead(Tick::ZERO);
    let again = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 2.0, "leadSeconds": LEAD})).unwrap();
    assert!(again["pieces"].as_u64().unwrap() >= 3, "{again}");
    assert_eq!(v1(&s), v1(&fresh));
}

/// R3: a re-run that shows one angle on both sides of a cut with a transition on it keeps the
/// transition (and the cut), as a recorded pass does: healing lone pieces must not delete it.
#[test]
fn a_rerun_keeps_a_transition_on_a_cut_it_heals() {
    let words = [(0.0, 0.8, 0), (1.0, 1.4, 1), (1.6, 3.9, 0)];
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &words);
    s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.3, "leadSeconds": LEAD})).unwrap();
    let seq = s.state.active_sequence.unwrap();
    let (from, to, at) = {
        let q = s.active_sequence().unwrap();
        let its = &q.video_tracks[0].items;
        assert!(its.len() >= 3, "{:?}", v1(&s));
        (its[0].id, its[1].id, its[1].start)
    };
    {
        let q = std::sync::Arc::make_mut(&mut s.project).sequence_mut(seq).unwrap();
        q.video_tracks[0].transitions.push(filmcraft_project::Transition {
            id: filmcraft_project::TransitionId(9999),
            effect: filmcraft_project::find_effect("cross_dissolve").unwrap().instance(),
            start: at - Tick(TICKS_PER_SECOND / 24),
            duration: Tick(TICKS_PER_SECOND / 12),
            from: Some(from),
            to: Some(to),
            align: Default::default(),
            reverse: false,
        });
    }
    s.set_playhead(Tick::ZERO);
    s.execute("multicam.autoSwitch", json!({"minShotSeconds": 2.0, "leadSeconds": LEAD})).unwrap();
    let q = s.active_sequence().unwrap();
    assert!(q.video_tracks[0].transitions.iter().any(|t| t.id == filmcraft_project::TransitionId(9999)), "the transition on the cut was deleted: {:?}", v1(&s));
    assert!(q.video_tracks[0].items.iter().any(|i| i.start == at), "the cut under the transition stays");
}

#[test]
fn explicit_targets_are_never_replaced_by_another_clip() {
    let (mut s, items, _, _) = mc_session("switch");
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (1.5, 2.5, 1)]);
    let before = s.project.clone();
    // a bogus id, and the linked audio clip
    let audio = s.active_sequence().unwrap().audio_tracks[0].items[0].id.0;
    for clip in [999_999, audio] {
        let e = s.execute("multicam.autoSwitch", json!({"clip": clip, "minShotSeconds": 0.2})).unwrap_err().to_string();
        assert!(e.contains("is not an enabled multi-camera video clip"), "{e}");
        let e = s.execute("multicam.autoSwitch", json!({"clips": [clip], "minShotSeconds": 0.2})).unwrap_err().to_string();
        assert!(e.contains("is not an enabled multi-camera video clip"), "{e}");
    }
    assert_eq!(*s.project, *before, "nothing was switched");
    // the video clip by id works
    let video = s.active_sequence().unwrap().video_tracks[0].items[0].id.0;
    s.execute("multicam.autoSwitch", json!({"clip": video, "minShotSeconds": 0.2, "leadSeconds": LEAD})).unwrap();
}

#[test]
fn speed_reverse_hold_and_locked_tracks_are_refused() {
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (1.5, 2.5, 1)]);
    let before = s.project.clone();
    for f in [(|c: &mut TrackItem| c.speed = 2.0) as fn(&mut TrackItem), |c| c.reverse = true, |c| c.frame_hold = Some(Tick::ZERO)] {
        set_clip(&mut s, f);
        let e = s.execute("multicam.autoSwitch", json!({})).unwrap_err().to_string();
        assert!(e.contains("speed change, reverse or frame hold"), "{e}");
        s.project = before.clone();
    }
    let seq = s.state.active_sequence.unwrap();
    let mut p = (*s.project).clone();
    p.sequence_mut(seq).unwrap().video_tracks[0].locked = true;
    s.project = std::sync::Arc::new(p);
    let e = s.execute("multicam.autoSwitch", json!({})).unwrap_err().to_string();
    assert!(e.contains("locked"), "{e}");
}

#[test]
fn speakers_without_a_camera_fall_back_and_are_listed() {
    let (mut s, items, _, _) = mc_session("camera1");
    // the fourth speaker (index 3) has no camera 4 of three
    let tr = json!({
        "language": "en",
        "speakers": [{"name": "A"}, {"name": "B"}, {"name": "C"}, {"name": "D"}],
        "words": [
            {"text": "a", "start": tk(0.0), "end": tk(1.0), "speaker": 0},
            {"text": "d", "start": tk(1.5), "end": tk(2.5), "speaker": 3},
        ],
    });
    s.execute("transcript.set", json!({"item": items[0].0, "transcript": tr})).unwrap();
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.2, "leadSeconds": LEAD})).unwrap();
    assert_eq!(r["unmappedSpeakers"], json!(["D"]), "{r}");
    assert_eq!(frames(&r), [(0, 0)], "camera 1 for both: {r}");
    s.execute("edit.undo", json!({})).unwrap();
    let r = s.execute("multicam.autoSwitch", json!({"wideCamera": 3, "minShotSeconds": 0.2, "leadSeconds": LEAD})).unwrap();
    assert_eq!(frames(&r), [(0, 0), (33, 2)], "the unmapped speaker is shown on the wide camera: {r}");
}

#[test]
fn one_speaker_after_a_long_gap_and_trailing_silence_go_wide() {
    let (mut s, items, _, _) = mc_session("camera1");
    // 4 s clip: speaker 1 at 0 to 0.5 and again 2.5 to 3.0, then 1 s of nothing
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0), (2.5, 3.0, 0)]);
    let r = s.execute("multicam.autoSwitch", json!({"wideCamera": 3, "wideAfterSeconds": 0.9, "minShotSeconds": 0.2, "leadSeconds": LEAD})).unwrap();
    // wide from 0.5, back to speaker 1 at 2.375 (frame 57), wide again from 3.0 (frame 72)
    assert_eq!(frames(&r), [(0, 0), (12, 2), (57, 0), (72, 2)], "{r}");
}

/// A session whose clip has been cut into three pieces by a first run, then `mutate` applied to
/// the pieces; returns how many pieces a run anchored at piece `anchor` takes (or the error).
fn pieces_after(mutate: impl FnOnce(&mut Vec<TrackItem>), anchor: usize) -> std::result::Result<u64, String> {
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0), (0.6, 1.0, 0), (1.5, 2.0, 1), (2.1, 2.5, 1), (3.0, 3.5, 0)]);
    s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    let seq = s.state.active_sequence.unwrap();
    let mut p = (*s.project).clone();
    mutate(&mut p.sequence_mut(seq).unwrap().video_tracks[0].items);
    let id = p.sequence(seq).unwrap().video_tracks[0].items[anchor].id.0;
    s.project = std::sync::Arc::new(p);
    s.execute("multicam.autoSwitch", json!({"clip": id, "minShotSeconds": 0.5, "leadSeconds": LEAD}))
        .map(|r| r["pieces"].as_u64().unwrap())
        .map_err(|e| e.to_string())
}

#[test]
fn a_run_stops_at_gaps_source_jumps_disabled_and_changed_pieces() {
    let frame = FrameRate::FPS_24.frame_duration();
    // untouched: all three pieces
    assert_eq!(pieces_after(|_| {}, 0), Ok(3));
    // a gap after piece 0: it is a run of one, and the rest another of two
    assert_eq!(pieces_after(|v| v[0].duration -= frame, 0), Ok(1));
    assert_eq!(pieces_after(|v| v[0].duration -= frame, 1), Ok(2));
    // a jump in the source after piece 1
    assert_eq!(pieces_after(|v| v[2].source_in += frame, 1), Ok(2));
    assert_eq!(pieces_after(|v| v[2].source_in += frame, 2), Ok(1));
    // a disabled piece and a piece with a speed change end the run instead of refusing it
    assert_eq!(pieces_after(|v| v[2].enabled = false, 0), Ok(2));
    assert_eq!(pieces_after(|v| v[2].speed = 2.0, 1), Ok(2));
    // but the targeted piece itself must be plain
    let e = pieces_after(|v| v[1].speed = 2.0, 1).unwrap_err();
    assert!(e.contains("speed change"), "{e}");
}

/// Pieces the run refuses to take stay exactly as they were, before the anchor as well as after it.
fn run_leaves_alone(mutate: impl FnOnce(&mut Vec<TrackItem>), anchor: usize, excluded: &[usize], pieces: u64) {
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0), (0.6, 1.0, 0), (1.5, 2.0, 1), (2.1, 2.5, 1), (3.0, 3.5, 0)]);
    s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    let seq = s.state.active_sequence.unwrap();
    let mut p = (*s.project).clone();
    mutate(&mut p.sequence_mut(seq).unwrap().video_tracks[0].items);
    let before = p.sequence(seq).unwrap().video_tracks[0].items.clone();
    let id = before[anchor].id.0;
    s.project = std::sync::Arc::new(p);
    // a different transcript, so the run would change every piece it takes
    set_transcript(&mut s, items[0], &[(0.0, 0.9, 1), (1.5, 2.0, 0), (2.1, 3.9, 1)]);
    let r = s.execute("multicam.autoSwitch", json!({"clip": id, "minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    assert_eq!(r["pieces"].as_u64(), Some(pieces), "{r}");
    let after = &s.active_sequence().unwrap().video_tracks[0].items;
    for &k in excluded {
        let b = &before[k];
        let a = after.iter().find(|c| c.id == b.id).expect("the piece is still there");
        assert_eq!((a.start, a.duration, a.multicam, a.enabled, a.speed), (b.start, b.duration, b.multicam, b.enabled, b.speed), "piece {k} was changed");
    }
}

#[test]
fn pieces_before_the_anchor_are_checked_like_the_ones_after_it() {
    let frame = FrameRate::FPS_24.frame_duration();
    // a disabled predecessor is not taken into the run (the anchor is piece 1: the run is 1..=2)
    run_leaves_alone(|v| v[0].enabled = false, 1, &[0], 2);
    // a predecessor with a speed change, and one that does not continue the source
    run_leaves_alone(|v| v[0].speed = 2.0, 1, &[0], 2);
    run_leaves_alone(|v| v[1].source_in += frame, 2, &[0, 1], 1);
    // a disabled piece two back stops the run there; the one next to the anchor is taken
    run_leaves_alone(|v| v[0].enabled = false, 2, &[0], 2);
    // the other way round still works: a disabled successor is left alone
    run_leaves_alone(|v| v[2].enabled = false, 0, &[2], 2);
}

// ------------------------------------------------------------ transcript coverage (new on 0.21)

#[test]
fn an_angle_without_a_transcript_is_never_silent() {
    // every camera's audio plays; only camera 1's has a transcript
    let (mut s, items, _, _) = mc_session("all");
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0), (3.0, 3.5, 1)]);
    let params = json!({"wideCamera": 3, "wideAfterSeconds": 0.9, "minShotSeconds": 0.2, "leadSeconds": LEAD});
    let r = s.execute("multicam.autoSwitch", params.clone()).unwrap();
    assert!(!angles(&r).contains(&2), "cameras 2 and 3 may be talking: no wide shot: {r}");
    assert_eq!(frames(&r), [(0, 0), (69, 1)], "the turns still cut: {r}");
    assert!(r["untranscribedSeconds"].as_f64().unwrap() > 3.9, "{r}");
    assert!(r["note"].as_str().unwrap_or_default().contains("no transcript"), "the result says what was not judged: {r}");
    s.execute("edit.undo", json!({})).unwrap();
    // transcripts that find nobody talking on cameras 2 and 3 make the gap a real silence
    set_silent_transcript(&mut s, items[1]);
    set_silent_transcript(&mut s, items[2]);
    let r = s.execute("multicam.autoSwitch", params).unwrap();
    assert_eq!(frames(&r), [(0, 0), (12, 2), (69, 1)], "{r}");
    assert_eq!(r["untranscribed"], json!([]), "{r}");
    assert!(r.get("note").is_none(), "{r}");
}

#[test]
fn an_angle_whose_transcript_covers_only_part_of_it() {
    let (mut s, items, src, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0)]);
    let params = json!({"wideCamera": 3, "wideAfterSeconds": 0.9, "minShotSeconds": 0.2, "leadSeconds": LEAD});
    // the whole of camera 1's audio is transcribed: the silence after the word runs to the end
    let whole = s.execute("multicam.autoSwitch", params.clone()).unwrap();
    assert_eq!(frames(&whole), [(0, 0), (12, 2)], "{whole}");
    s.execute("edit.undo", json!({})).unwrap();
    // from 2 s on camera 1's audio track plays other, untranscribed media
    let track = camera_audio(&s, src, 0);
    let half = FrameRate::FPS_24.tick_of(48);
    edit_source(&mut s, src, |q| {
        let tr = q.audio_tracks.iter_mut().find(|t| t.id == track).unwrap();
        let mut second = tr.items[0].clone();
        tr.items[0].duration = half;
        second.id = ClipId(9_000_001);
        second.item = items[1];
        second.start = half;
        second.source_in = half;
        second.duration -= half;
        second.link = None;
        tr.items.push(second);
    });
    let r = s.execute("multicam.autoSwitch", params).unwrap();
    // wide only up to where the transcript stops, then back to the speaker's shot
    assert_eq!(frames(&r), [(0, 0), (12, 2), (48, 0)], "{r}");
    let gaps = r["untranscribed"].as_array().unwrap();
    assert_eq!(gaps.len(), 1, "{r}");
    assert!(gaps[0]["start"].as_i64().unwrap() >= half.0, "{r}");
}

#[test]
fn no_transcript_on_any_angle_is_refused() {
    let (mut s, items, src, _) = mc_session("all");
    assert!(!s.is_enabled("multicam.autoSwitch"));
    let e = s.execute("multicam.autoSwitch", json!({})).unwrap_err().to_string();
    assert!(e.contains("transcri"), "{e}");
    // a transcript the source's audio does not play does not count
    edit_source(&mut s, src, |q| {
        for t in &mut q.audio_tracks {
            t.items.clear();
        }
    });
    set_transcript(&mut s, items[0], &[(0.0, 1.0, 0), (2.0, 3.0, 1)]);
    let before = s.project.clone();
    assert!(!s.is_enabled("multicam.autoSwitch"), "{}", why(&s, "multicam.autoSwitch"));
    let e = s.execute("multicam.autoSwitch", json!({})).unwrap_err().to_string();
    assert!(e.contains("transcript"), "{e}");
    assert_eq!(*s.project, *before);
}

#[test]
fn two_speakers_talking_over_each_other() {
    // camera 1's microphone: speaker 1, then speaker 2; camera 2's microphone picks up speaker 2
    // starting while speaker 1 still talks (that recording is left out of the sequence transcript,
    // which reads camera 1's track first, but it is speech all the same)
    let (mut s, items, _, _) = mc_session("all");
    set_transcript(&mut s, items[0], &[(0.0, 2.2, 0), (2.2, 2.8, 1), (2.9, 3.9, 1)]);
    let tr = json!({"language": "en", "speakers": [{"name": "Speaker 1"}, {"name": "Speaker 2"}], "words": [
        {"text": "but", "start": tk(1.8), "end": tk(2.6), "speaker": 1},
    ]});
    s.execute("transcript.set", json!({"item": items[1].0, "transcript": tr})).unwrap();
    set_silent_transcript(&mut s, items[2]);
    let r = s.execute("multicam.autoSwitch", json!({"wideCamera": 3, "wideAfterSeconds": 0.2, "minShotSeconds": 0.2, "leadSeconds": LEAD})).unwrap();
    assert_eq!(angles(&r), [0, 1], "talking over each other is no silence: {r}");
    let cut = r["cuts"][1]["time"].as_i64().unwrap();
    assert!(cut >= tk(2.6), "the cut waits for the overlapping words to end: {r}");
}

#[test]
fn clips_of_subclips_read_their_media_transcript() {
    let (mut plain, items, _, _) = mc_session("camera1");
    let words = [(0.0, 0.5, 0), (0.6, 1.0, 0), (1.5, 2.0, 1), (2.1, 2.5, 1), (3.0, 3.5, 0)];
    set_transcript(&mut plain, items[0], &words);
    let expected = plain.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();

    let (mut s, items, src, _) = mc_session("camera1");
    let r = s.execute("clip.makeSubclip", json!({"item": items[0].0, "start": 0, "end": tk(4.0), "restrictTrims": false})).unwrap();
    let sub = ItemId(r["item"].as_u64().unwrap());
    let track = camera_audio(&s, src, 0);
    edit_source(&mut s, src, |q| {
        for it in &mut q.audio_tracks.iter_mut().find(|t| t.id == track).unwrap().items {
            it.item = sub;
        }
    });
    // stored on the media the subclip comes from, and read through the subclip's clip
    set_transcript(&mut s, sub, &words);
    assert!(s.project.transcripts.contains_key(&items[0]) && !s.project.transcripts.contains_key(&sub));
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    assert_eq!(frames(&r), frames(&expected), "{r}");
    assert_eq!(r["untranscribed"], json!([]), "{r}");
    s.execute("edit.undo", json!({})).unwrap();
    // a clip showing a later part of the subclip's media hears the later words, at its own time
    edit_source(&mut s, src, |q| {
        for it in &mut q.audio_tracks.iter_mut().find(|t| t.id == track).unwrap().items {
            it.source_in = FrameRate::FPS_24.tick_of(36);
            it.duration = FrameRate::FPS_24.tick_of(60);
        }
    });
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    // from 1.5 s of media on: speaker 2 is first, and speaker 1 comes 1.5 s into the clip
    assert_eq!(angles(&r), [1, 0], "{r}");
    assert_eq!(frames(&r)[1].0, 33, "{r}");
}

#[test]
fn the_switch_survives_save_and_reopen() {
    let (mut s, items, _, _) = mc_session("camera1");
    set_transcript(&mut s, items[0], &[(0.0, 0.5, 0), (0.6, 1.0, 0), (1.5, 2.0, 1), (2.1, 2.5, 1), (3.0, 3.5, 0)]);
    let r = s.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    let dir = crate::media_test_util::tmp_dir("mc-auto-save");
    let path = dir.join("auto.fcproj").to_string_lossy().into_owned();
    s.execute("file.save", json!({"path": path})).unwrap();
    let mut t = Session::default();
    t.execute("file.open", json!({"path": path})).unwrap();
    assert_eq!(*t.project, *s.project, "the cuts and the transcript are saved");
    t.state.active_sequence = s.state.active_sequence;
    assert_eq!(v1(&t), [(0, 0), (33, 1), (69, 0)]);
    // the reopened project switches again the same way
    t.set_playhead(Tick::ZERO);
    let again = t.execute("multicam.autoSwitch", json!({"minShotSeconds": 0.5, "leadSeconds": LEAD})).unwrap();
    assert_eq!(frames(&again), frames(&r));
    let _ = std::fs::remove_dir_all(&dir);
}
