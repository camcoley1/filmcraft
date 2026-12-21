//! Projects written by the fork's earlier animated-captions build keep their word timings and
//! animation presets: they load, save and reload unchanged, and draw as that build drew them.
//!
//! `fixtures/captions/legacy-karaoke.fcproj` is our own file: the 9:16 karaoke demo project our
//! build at e43ad14a wrote (schema 16) after Create Captions on our own speech recording, with
//! its one media path replaced by a placeholder (the media is offline; captions draw without it).
//! The word pop and boxed word variants are the same file with the `animation` value our build
//! wrote for those presets.

use filmcraft_captions::burn::{Overlay, render_caption, sequence_overlays};
use filmcraft_project::{Caption, CaptionAnimation, CaptionStyle, CaptionTrack, Project};
use filmcraft_time::Tick;
use serde_json::{Value, json};

const W: usize = 1080;
const H: usize = 1920;

fn legacy_bytes() -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/captions/legacy-karaoke.fcproj")).unwrap()
}

/// The first `caption_tracks` array in a project file's JSON.
fn caption_tracks(v: &mut Value) -> Option<&mut Value> {
    match v {
        Value::Object(m) => {
            if m.contains_key("caption_tracks") {
                return m.get_mut("caption_tracks");
            }
            m.values_mut().find_map(caption_tracks)
        }
        Value::Array(a) => a.iter_mut().find_map(caption_tracks),
        _ => None,
    }
}

/// The legacy file with its track animation replaced by `animation` (as our build serialised it).
fn legacy_with(animation: &Value) -> (Vec<u8>, Value) {
    let mut v: Value = serde_json::from_slice(&legacy_bytes()).unwrap();
    caption_tracks(&mut v).unwrap()[0]["style"]["animation"] = animation.clone();
    (serde_json::to_vec(&v).unwrap(), v)
}

fn track(p: &Project) -> (&filmcraft_project::Sequence, &CaptionTrack) {
    let q = p.sequences().find_map(|i| i.as_sequence().filter(|q| !q.caption_tracks.is_empty())).unwrap();
    (q, &q.caption_tracks[0])
}

/// Times to look at: the middle of every word, and the middle of every pause between two words of
/// a caption, in order, each with the caption and whether it is a pause.
fn sample_times(t: &CaptionTrack) -> Vec<(Tick, &Caption, bool)> {
    let mut out = Vec::new();
    for c in &t.captions {
        for (i, w) in c.words.iter().enumerate() {
            out.push((Tick(w.start.0 + w.duration.0 / 2), c, false));
            if let Some(n) = c.words.get(i + 1)
                && n.start > w.end()
            {
                out.push((Tick(w.end().0 + (n.start - w.end()).0 / 2), c, true));
            }
        }
    }
    out
}

/// Pixels in the karaoke colour (sRGB 255, 212, 0, premultiplied linear light).
fn lit(o: &[Overlay]) -> usize {
    o.iter().flat_map(|o| o.px.chunks(4)).filter(|p| p[3] > 0.9 && p[0] > 0.9 && p[1] > 0.5 && p[2] < 0.1).count()
}

/// Load, save, reload: the track style's animation and every caption's words come back as they
/// were, the saved file keeps them under the keys our build wrote, and every frame draws the same.
fn round_trip(bytes: &[u8], original: &Value, want: CaptionAnimation) -> Project {
    let loaded = filmcraft_format::decode(bytes).unwrap().project;
    let (q, t) = track(&loaded);
    assert_eq!(t.style.animation, want);
    assert_eq!(t.style.highlight, None);
    let mut orig = original.clone();
    let orig_track = &caption_tracks(&mut orig).unwrap()[0];
    for (c, oc) in t.captions.iter().zip(orig_track["captions"].as_array().unwrap()) {
        assert_eq!(serde_json::to_value(&c.words).unwrap(), oc["words"], "caption {}", c.text);
        assert!(c.words_match_text(), "{}", c.text);
    }
    let saved = filmcraft_format::encode(&loaded, true);
    let mut saved_json: Value = serde_json::from_slice(&saved).unwrap();
    let saved_track = &caption_tracks(&mut saved_json).unwrap()[0];
    assert_eq!(saved_track["style"]["animation"], orig_track["style"]["animation"], "the legacy animation form is written back");
    for (s, o) in saved_track["captions"].as_array().unwrap().iter().zip(orig_track["captions"].as_array().unwrap()) {
        assert_eq!(s["words"], o["words"]);
    }
    let reloaded = filmcraft_format::decode(&saved).unwrap().project;
    let (rq, rt) = track(&reloaded);
    assert_eq!(rt, t);
    for (time, _, _) in sample_times(t) {
        assert_eq!(sequence_overlays(rq, time, W, H), sequence_overlays(q, time, W, H), "frame at {time:?}");
    }
    loaded
}

/// Karaoke (our build's cumulative highlight): every word whose start has passed is lit, so the
/// lit area only grows through a caption, a pause looks exactly like the word before it, and the
/// time before a caption's first word shows nothing lit.
#[test]
fn legacy_karaoke_loads_saves_and_draws_cumulatively() {
    let original: Value = serde_json::from_slice(&legacy_bytes()).unwrap();
    let mut o = original.clone();
    let anim = caption_tracks(&mut o).unwrap()[0]["style"]["animation"].clone();
    assert_eq!(anim, json!({"KaraokeHighlight": {"highlight_color": [255, 212, 0, 255]}}), "the fixture is the karaoke file");
    let p = round_trip(&legacy_bytes(), &original, CaptionAnimation::KaraokeHighlight { highlight_color: [255, 212, 0, 255] });
    let (q, t) = track(&p);
    let mut pauses = 0;
    let mut last: Option<(&Caption, usize, Vec<Overlay>)> = None;
    for (time, c, pause) in sample_times(t) {
        let frame = sequence_overlays(q, time, W, H);
        let n = lit(&frame);
        assert!(n > 0, "a spoken word is lit at {time:?}");
        if let Some((pc, pn, pf)) = &last
            && std::ptr::eq(*pc, c)
        {
            assert!(n >= *pn, "the lit area never shrinks within a caption: {pn} then {n} at {time:?}");
            if pause {
                pauses += 1;
                assert_eq!(&frame, pf, "a pause looks like the word before it");
            }
        }
        last = Some((c, n, frame));
    }
    assert!(pauses > 0, "the fixture has pauses between words");
    // before a caption's first word starts, nothing is lit
    let c = t.captions.iter().find(|c| c.words[0].start > c.start).unwrap();
    assert_eq!(lit(&sequence_overlays(q, c.start, W, H)), 0);
}

/// Word pop and boxed word, in the form our build saved them: load, save and reload keep their
/// parameters, the word being spoken is drawn differently from a static caption, and in a pause
/// the caption draws as a static one does.
#[test]
fn legacy_word_pop_and_boxed_load_save_and_draw_the_spoken_word_only() {
    for (value, want) in [
        (json!({"WordPop": {"scale": 1.4}}), CaptionAnimation::WordPop { scale: 1.4 }),
        (json!({"Boxed": {"box_color": [229, 57, 53, 255], "pad": 12.0}}), CaptionAnimation::Boxed { box_color: [229, 57, 53, 255], pad: 12.0 }),
    ] {
        let (bytes, original) = legacy_with(&value);
        let p = round_trip(&bytes, &original, want);
        let (q, t) = track(&p);
        let plain = CaptionStyle { animation: CaptionAnimation::None, ..t.style.clone() };
        let mut pauses = 0;
        for (time, c, pause) in sample_times(t) {
            let frame = sequence_overlays(q, time, W, H);
            let [o] = frame.as_slice() else { panic!("one overlay at {time:?}") };
            let still = render_caption(c, &plain, W, H).unwrap();
            // the overlay leaves room for the animation, so compare the static caption inside it
            let mut canvas = vec![0.0f32; W * H * 4];
            let mut still_canvas = vec![0.0f32; W * H * 4];
            o.composite_onto(&mut canvas, W, H);
            still.composite_onto(&mut still_canvas, W, H);
            let d = canvas.iter().zip(&still_canvas).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            if pause {
                pauses += 1;
                assert!(d < 1e-4, "{want:?}: a pause draws statically at {time:?} ({d})");
            } else {
                assert!(d > 0.1, "{want:?}: the word being spoken is animated at {time:?} ({d})");
            }
        }
        assert!(pauses > 0);
    }
}
