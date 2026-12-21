//! FilmCraft captions.
//!
//! - **Files:** SubRip, WebVTT, Scenarist SCC, MacCaption MCC, EBU STL and TTML / DFXP come from
//!   [`craft_captions`] in craft-libs, re-exported here (`filmcraft_captions::srt`, [`parse`],
//!   [`write`], [`Document`] and the rest). Format fixes go there.
//! - **Model:** [`track_from_document`] / [`document_from_track`] convert to and from the project's
//!   [`CaptionTrack`]; [`track_format`] names the track format a file maps to.
//! - **Writing:** [`write_options`] fills in FilmCraft's name as the creating program (MCC, EBU STL).
//! - **Burn-in:** [`burn`] lays a caption out with the track style and draws it with the
//!   `filmcraft-text` engine (Inter SemiBold, shaped and kerned).

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

pub mod burn;

pub use craft_captions::*;

use filmcraft_project::{Caption, CaptionFormat, CaptionTrack, ClipId, TrackId};

/// The creating program FilmCraft's MCC and EBU STL files name.
pub const PROGRAM: &str = "FilmCraft";

/// Write options with FilmCraft as the creating program.
pub fn write_options(drop_frame: bool, rate: Option<FrameRate>) -> WriteOptions {
    WriteOptions { drop_frame, rate, program: PROGRAM, ..WriteOptions::default() }
}

/// The caption track format a file of this kind maps to.
pub fn track_format(format: Format) -> CaptionFormat {
    match format {
        Format::Scc => CaptionFormat::Cea608,
        Format::Mcc => CaptionFormat::Cea708,
        Format::Stl => CaptionFormat::Teletext,
        _ => CaptionFormat::Subtitle,
    }
}

/// Build a caption track from a document, in the document's language when it has one (else
/// the default, `en`). Ids are allocated with `alloc`.
pub fn track_from_document(doc: &Document, id: TrackId, name: &str, format: CaptionFormat, alloc: &mut dyn FnMut() -> u64) -> CaptionTrack {
    let mut t = CaptionTrack::new(id, name.to_string(), format);
    if let Some(language) = &doc.language {
        t.language = language.clone();
    }
    t.vtt_blocks = doc.blocks.clone();
    t.captions = doc
        .cues
        .iter()
        .filter(|c| c.end > c.start)
        .map(|c| Caption {
            id: ClipId(alloc()),
            start: filmcraft_time::Tick(c.start.0),
            duration: filmcraft_time::Tick((c.end - c.start).0),
            text: c.text.clone(),
            speaker: c.speaker.clone(),
            cue_id: c.id.clone(),
            settings: c.settings.clone(),
            words: Vec::new(),
        })
        .collect();
    t.sort();
    t
}

/// The document for a caption track (for export). `offset` is subtracted from every time (export
/// of a range starting later than zero).
pub fn document_from_track(t: &CaptionTrack, offset: filmcraft_time::Tick) -> Document {
    Document {
        cues: t
            .captions
            .iter()
            .filter(|c| c.end() > offset)
            .map(|c| Cue {
                start: craft_captions::Tick((c.start - offset).max(filmcraft_time::Tick::ZERO).0),
                end: craft_captions::Tick((c.end() - offset).0),
                text: c.text.clone(),
                speaker: c.speaker.clone(),
                id: c.cue_id.clone(),
                settings: c.settings.clone(),
            })
            .collect(),
        blocks: t.vtt_blocks.clone(),
        language: Some(t.language.clone()).filter(|l| !l.is_empty()),
        ..Document::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filmcraft_names_itself_in_mcc_and_stl() {
        let doc = Document {
            cues: vec![Cue { start: Tick(0), end: Tick(filmcraft_time::TICKS_PER_SECOND), text: "Hi".into(), ..Default::default() }],
            ..Default::default()
        };
        let mcc = String::from_utf8(write(&doc, Format::Mcc, write_options(true, None))).unwrap();
        assert!(mcc.contains("Creation Program=FilmCraft"), "{mcc}");
        let stl = write(&doc, Format::Stl, write_options(false, None));
        assert!(stl.windows(PROGRAM.len()).any(|w| w == PROGRAM.as_bytes()));
    }

    #[test]
    fn track_formats() {
        assert_eq!(track_format(Format::Scc), CaptionFormat::Cea608);
        assert_eq!(track_format(Format::Mcc), CaptionFormat::Cea708);
        assert_eq!(track_format(Format::Stl), CaptionFormat::Teletext);
        assert_eq!(track_format(Format::Srt), CaptionFormat::Subtitle);
    }

    fn ms(v: i64) -> filmcraft_time::Tick {
        filmcraft_time::Tick(v * (filmcraft_time::TICKS_PER_SECOND / 1000))
    }

    /// Two captions as Create Captions makes them: word-timed, on a track with an animation.
    fn animated_track() -> CaptionTrack {
        use filmcraft_project::{CaptionAnimation, WordTiming};
        let mut t = CaptionTrack::new(TrackId(7), "Transcript".into(), CaptionFormat::Subtitle);
        t.style.animation = CaptionAnimation::KaraokeHighlight { highlight_color: [255, 255, 0, 255] };
        t.style.highlight = Some([255, 200, 0, 255]);
        for (i, (start, text, words)) in [
            (500, "Hello there,\nfriend.", vec![(500, "Hello"), (900, "there,"), (1400, "friend.")]),
            (2500, "Second <i>line</i>", vec![(2500, "Second"), (3000, "line")]),
        ]
        .into_iter()
        .enumerate()
        {
            t.captions.push(Caption {
                id: ClipId(10 + i as u64),
                start: ms(start),
                duration: ms(1500),
                text: text.into(),
                speaker: (i == 1).then(|| "Ann".to_string()),
                cue_id: None,
                settings: String::new(),
                words: words.into_iter().map(|(s, w)| WordTiming::new(ms(s), ms(400), w)).collect(),
            });
        }
        assert!(t.captions.iter().all(Caption::words_match_text));
        t
    }

    /// A caption split at a word boundary writes its markup into both halves' cues.
    #[test]
    fn a_word_split_keeps_entities_and_overrides_in_exported_files() {
        use filmcraft_project::WordTiming;
        let mut c = Caption {
            id: ClipId(1),
            start: ms(0),
            duration: ms(3000),
            text: "{\\an8}Fish &amp; <i>chips today</i>".into(),
            speaker: None,
            cue_id: None,
            settings: String::new(),
            words: [(0, "Fish"), (500, "&"), (1000, "chips"), (2000, "today")].iter().map(|(s, w)| WordTiming::new(ms(*s), ms(400), *w)).collect(),
        };
        let (text, words) = c.split_words_at(ms(1500)).unwrap();
        c.duration = ms(1500);
        let right = Caption { id: ClipId(2), start: ms(1500), duration: ms(1500), text, words, ..c.clone() };
        let mut t = CaptionTrack::new(TrackId(1), "S".into(), CaptionFormat::Subtitle);
        t.captions = vec![c, right];
        let doc = document_from_track(&t, filmcraft_time::Tick::ZERO);
        assert_eq!(
            vtt::write(&doc),
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.500\n{\\an8}Fish &amp; <i>chips</i>\n\n00:00:01.500 --> 00:00:03.000\n{\\an8}<i>today</i>\n\n"
        );
        assert!(srt::write(&doc).contains("{\\an8}<i>today</i>"));
    }

    /// Word timings, a highlight and an animation change no caption file, before or after a
    /// project save and reopen.
    #[test]
    fn word_timings_and_animations_do_not_change_caption_files() {
        let animated = animated_track();
        // the same track without word timing or animation
        let mut plain = animated.clone();
        plain.style = Default::default();
        for c in &mut plain.captions {
            c.words.clear();
        }
        let mut p = filmcraft_project::Project::new("t");
        let seq = p.new_sequence("s", Default::default(), 1, 1, None);
        p.sequence_mut(seq).unwrap().caption_tracks.push(animated.clone());
        let reopened = filmcraft_project::Project::from_json(&p.to_json()).unwrap();
        let reopened = reopened.sequence(seq).unwrap().caption_tracks[0].clone();
        assert_eq!(reopened, animated, "words, highlight and animation survive save and reopen");
        let opts = write_options(true, Some(FrameRate::FPS_29_97));
        for format in Format::ALL {
            let want = write(&document_from_track(&plain, filmcraft_time::Tick::ZERO), format, opts);
            assert_eq!(write(&document_from_track(&animated, filmcraft_time::Tick::ZERO), format, opts), want, "{format:?}");
            assert_eq!(write(&document_from_track(&reopened, filmcraft_time::Tick::ZERO), format, opts), want, "{format:?}");
        }
    }
}
