//! Deterministic tests of the transcript → sequence mapping and the text-based edits, on the
//! hand-made interview transcript (`tests/fixtures/interview.transcript.json`, 10 s, two speakers,
//! a 2 s pause after "show.", fillers "Um," and "uh", phrase "you know.").

use super::*;
use filmcraft_project::{Label, Project, SequenceSettings, TrackItem};
use filmcraft_time::FrameRate;

const R: FrameRate = FrameRate { num: 25, den: 1 };
const MEDIA: ItemId = ItemId(1);

fn s(x: f64) -> Tick {
    Tick((x * TICKS_PER_SECOND as f64).round() as i64)
}

fn fixture() -> Transcript {
    let mut t: Transcript = serde_json::from_str(include_str!("../../tests/fixtures/interview.transcript.json")).unwrap();
    t.normalize();
    t.check().unwrap();
    t
}

fn transcripts() -> Transcripts {
    let mut m = Transcripts::new();
    m.insert(MEDIA, Arc::new(fixture()));
    m
}

fn seq() -> Sequence {
    let mut p = Project::new("t");
    let id = p.new_sequence("s", SequenceSettings { frame_rate: R, ..Default::default() }, 1, 2, None);
    p.sequence(id).unwrap().clone()
}

fn clip(id: u64, start: f64, dur: f64, src_in: f64) -> TrackItem {
    TrackItem {
        custom_label_color: None,
        id: ClipId(id),
        item: MEDIA,
        name: "interview".into(),
        label: Label::Iris,
        start: s(start),
        duration: s(dur),
        source_in: s(src_in),
        speed: 1.0,
        reverse: false,
        enabled: true,
        link: None,
        group: None,
        effects: vec![],
        markers: vec![],
        gain_db: 0.0,
        frame_hold: None,
        scale_to_frame: false,
        essential: None,
        multicam: None,
        time_interpolation: Default::default(),
        maintain_pitch: false,
        hold_filters: false,
        field_options: None,
        source_channels: Vec::new(),
        audio_stream: 0,
        graphic: None,
    }
}

fn texts(w: &[SeqWord]) -> Vec<&str> {
    w.iter().map(|w| w.text.as_str()).collect()
}

fn media_dur(_: ItemId) -> Option<Tick> {
    Some(s(10.0))
}

fn whole() -> Sequence {
    let mut q = seq();
    q.audio_tracks[0].items.push(clip(100, 0.0, 10.0, 0.0));
    q
}

#[test]
fn words_map_through_the_clip() {
    let mut q = seq();
    // media 3.5 s – 6.5 s at timeline 2 s
    q.audio_tracks[0].items.push(clip(100, 2.0, 3.0, 3.5));
    let w = sequence_words(&q, &transcripts(), Some);
    assert_eq!(texts(&w), ["Um,", "today", "we", "talk", "about", "rivers."]);
    assert_eq!(w[0].start, s(2.2));
    assert_eq!(w[0].end, s(2.5));
    assert_eq!(w[5].end, s(4.4));
    assert!(w.iter().all(|x| x.clip == ClipId(100) && x.item == MEDIA && x.track == 0));
    assert_eq!(w[0].index, 4);
    assert_eq!(w[0].speaker.as_deref(), Some("Speaker 1"));
}

#[test]
fn a_cut_word_is_kept_by_its_midpoint_and_clamped() {
    let mut q = seq();
    // cut inside "show." (1.20–1.70, midpoint 1.45): the clip starts at media 1.4
    q.audio_tracks[0].items.push(clip(100, 0.0, 1.0, 1.4));
    let w = sequence_words(&q, &transcripts(), Some);
    assert_eq!(texts(&w), ["show."]);
    assert_eq!(w[0].start, Tick::ZERO);
    assert_eq!(w[0].end, s(0.3));
}

#[test]
fn speed_scales_word_times() {
    let mut q = seq();
    let mut c = clip(100, 0.0, 5.0, 0.0);
    c.speed = 2.0;
    q.audio_tracks[0].items.push(c);
    let w = sequence_words(&q, &transcripts(), Some);
    assert_eq!(w.len(), 20);
    assert_eq!((w[3].start, w[3].end), (s(0.6), s(0.85)));
}

#[test]
fn duplicate_tracks_read_once_and_disabled_or_reversed_clips_are_silent() {
    let mut q = whole();
    q.audio_tracks[1].items.push(clip(101, 0.0, 10.0, 0.0));
    let w = sequence_words(&q, &transcripts(), Some);
    assert_eq!(w.len(), 20);
    assert!(w.iter().all(|x| x.track == 0));
    q.audio_tracks[0].items[0].enabled = false;
    let w = sequence_words(&q, &transcripts(), Some);
    assert_eq!(w.len(), 20);
    assert!(w.iter().all(|x| x.track == 1));
    q.audio_tracks[1].items[0].reverse = true;
    assert!(sequence_words(&q, &transcripts(), Some).is_empty());
}

#[test]
fn two_clips_of_the_same_media_repeat_words_in_edit_order() {
    let mut q = seq();
    // "rivers." twice: media 5.3–5.9 at 0 s and again at 1 s
    q.audio_tracks[0].items.push(clip(100, 0.0, 1.0, 5.2));
    q.audio_tracks[0].items.push(clip(101, 1.0, 1.0, 5.2));
    let w = sequence_words(&q, &transcripts(), Some);
    assert_eq!(texts(&w), ["rivers.", "rivers."]);
    assert_eq!(w[1].start, s(1.1));
    assert_eq!(w[1].clip, ClipId(101));
}

#[test]
fn search_word_at_and_paragraphs() {
    let w = sequence_words(&whole(), &transcripts(), Some);
    assert_eq!(search(&w, "rivers"), vec![9..10, 17..18]);
    assert_eq!(search(&w, "YOU kn"), vec![18..20]);
    assert_eq!(search(&w, "talk about"), vec![7..9]);
    assert!(search(&w, "  ").is_empty());
    assert_eq!(word_at(&w, s(4.2)), Some(5));
    assert_eq!(word_at(&w, s(2.5)), None); // in the pause
    assert_eq!(word_at(&w, s(0.1)), None);
    // pause ≥ 1.5 s after "show.", speaker change before "Thanks"
    assert_eq!(paragraphs(&w, s(1.5)), vec![0..4, 4..10, 10..20]);
}

#[test]
fn word_ranges_snap_outward() {
    let w = sequence_words(&whole(), &transcripts(), Some);
    // "Welcome to the show." 0.50–1.70 → frames 12..43 (0.48–1.72)
    let r = word_range(&w, 3, 0, R).unwrap();
    assert_eq!((r.start, r.end()), (s(0.48), s(1.72)));
    let m = media_word_range(&fixture(), 4, 9, R).unwrap();
    assert_eq!((m.start, m.end()), (s(3.68), s(5.92)));
    assert!(word_range(&w, 0, 99, R).is_none());
}

#[test]
fn extract_text_closes_the_gap() {
    let mut q = whole();
    let w = sequence_words(&q, &transcripts(), Some);
    let r = word_range(&w, 0, 3, R).unwrap();
    let mut next = 1000;
    let mut ctx = EditCtx { next_id: &mut next, media_duration: &media_dur, media_start: &|_| Tick::ZERO, min_duration: R.frame_duration() };
    let tracks: Vec<TrackId> = q.all_tracks().map(|t| t.id).collect();
    crate::extract(&mut q, &tracks, r, &mut ctx);
    q.check().unwrap();
    let w2 = sequence_words(&q, &transcripts(), Some);
    assert_eq!(w2.len(), 16);
    assert_eq!(w2[0].text, "Um,");
    assert_eq!(w2[0].start, s(3.70) - r.duration);
}

#[test]
fn pauses_are_found_and_removed_in_one_pass() {
    let mut q = whole();
    let w = sequence_words(&q, &transcripts(), Some);
    // only the 2 s pause after "show." is ≥ 1 s; 0.1 s is kept on each side
    let p = find_pauses(&w, &[], s(1.0), s(0.1), onset_guard(DEFAULT_ONSET_GUARD_MS), R);
    assert_eq!(p.len(), 1);
    assert_eq!((p[0].start, p[0].end()), (s(1.80), s(3.60)));
    // 0.4 s threshold also finds 5.90→6.40 and 7.60→8.00
    let p2 = find_pauses(&w, &[], s(0.4), s(0.1), onset_guard(DEFAULT_ONSET_GUARD_MS), R);
    assert_eq!(p2.len(), 3);
    let mut next = 1000;
    let mut ctx = EditCtx { next_id: &mut next, media_duration: &media_dur, media_start: &|_| Tick::ZERO, min_duration: R.frame_duration() };
    let removed = ripple_delete_ranges(&mut q, p2.clone(), &mut ctx);
    q.check().unwrap();
    assert_eq!(removed, p2.iter().map(|r| r.duration).fold(Tick::ZERO, |a, b| a + b));
    let w2 = sequence_words(&q, &transcripts(), Some);
    assert_eq!(texts(&w2), texts(&w));
    // the long pause is now 0.2 s
    assert_eq!(w2[4].start - w2[3].end, s(0.2));
    assert_eq!(w2.last().unwrap().end, s(10.0) - removed);
    assert!(find_pauses(&w2, &[], s(0.4), s(0.1), onset_guard(DEFAULT_ONSET_GUARD_MS), R).is_empty());
}

#[test]
fn fillers_are_found_with_phrases_and_removed() {
    let mut q = whole();
    let w = sequence_words(&q, &transcripts(), Some);
    let defaults: Vec<String> = DEFAULT_FILLERS.iter().map(|x| x.to_string()).collect();
    let hits = find_fillers(&w, &defaults);
    assert_eq!(hits, vec![4..5, 15..16]);
    let mut more = defaults.clone();
    more.push("You know".into());
    more.push("you".into());
    assert_eq!(find_fillers(&w, &more), vec![4..5, 15..16, 18..20]);
    let ranges = filler_ranges(&w, &hits, &[], onset_guard(DEFAULT_ONSET_GUARD_MS), R);
    // "Um," 3.70–4.00 → nearest frames 3.68–4.00; "uh" 8.20–8.50 → 8.20–8.48
    assert_eq!(ranges.iter().map(|r| (r.start, r.end())).collect::<Vec<_>>(), vec![(s(3.68), s(4.00)), (s(8.20), s(8.48))]);
    let mut next = 1000;
    let mut ctx = EditCtx { next_id: &mut next, media_duration: &media_dur, media_start: &|_| Tick::ZERO, min_duration: R.frame_duration() };
    ripple_delete_ranges(&mut q, ranges, &mut ctx);
    q.check().unwrap();
    let w2 = sequence_words(&q, &transcripts(), Some);
    assert_eq!(w2.len(), 18);
    assert!(find_fillers(&w2, &defaults).is_empty());
    assert_eq!(q.audio_tracks[0].items.len(), 3);
}

#[test]
fn merge_ranges_joins_overlaps() {
    let r = |a: f64, b: f64| TimeRange::from_bounds(s(a), s(b));
    let m = merge_ranges(vec![r(5.0, 6.0), r(1.0, 2.0), r(1.5, 3.0), r(3.0, 4.0)]);
    assert_eq!(m, vec![r(1.0, 4.0), r(5.0, 6.0)]);
}

fn check_blocks(b: &[CaptionBlock], rules: &CaptionRules) {
    for (i, x) in b.iter().enumerate() {
        assert!(x.end > x.start, "{x:?}");
        assert_eq!(R.snap(x.start), x.start);
        assert_eq!(R.snap(x.end), x.end);
        let lines: Vec<&str> = x.text.lines().collect();
        assert!(lines.len() <= rules.lines, "{x:?}");
        assert!(lines.iter().all(|l| l.chars().count() <= rules.max_chars), "{x:?}");
        if i > 0 {
            assert!(x.start >= b[i - 1].end + Tick(R.frame_duration().0 * rules.gap_frames), "{:?} overlaps {:?}", b[i - 1], x);
        }
    }
}

#[test]
fn captions_follow_line_length_speaker_and_pause_rules() {
    let w = sequence_words(&whole(), &transcripts(), Some);
    let rules = CaptionRules::default();
    let b = caption_blocks(&w, &rules, R);
    check_blocks(&b, &rules);
    assert_eq!(
        b.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
        ["Welcome to the show.", "Um, today we talk about rivers.", "Thanks for having me. I uh love rivers,\nyou know."]
    );
    assert_eq!((b[0].start, b[0].end), (s(0.48), s(1.72)));
    assert_eq!(b[2].speaker.as_deref(), Some("Speaker 2"));
    assert_eq!(b[2].words, 10..20);

    // single 20-character lines, two-frame gaps, 3 s minimum
    let tight = CaptionRules { max_chars: 20, lines: 1, gap_frames: 2, min_duration: s(3.0), ..Default::default() };
    let b = caption_blocks(&w, &tight, R);
    check_blocks(&b, &tight);
    assert!(b.len() >= 5);
    // the first block is extended to 3 s (room before "Um,")
    assert_eq!(b[0].end - b[0].start, s(3.0));
    // every word is shown exactly once, in order
    let all: Vec<usize> = b.iter().flat_map(|x| x.words.clone()).collect();
    assert_eq!(all, (0..20).collect::<Vec<_>>());
}

#[test]
fn captions_never_overlap_with_dense_words() {
    // 30 one-frame words back to back
    let words: Vec<SeqWord> = (0..30)
        .map(|i| SeqWord {
            text: format!("w{i}."),
            start: R.tick_of(i),
            end: R.tick_of(i + 1),
            clip: ClipId(1),
            item: MEDIA,
            index: i as usize,
            track: 0,
            speaker: if i % 3 == 0 { Some("A".into()) } else { Some("B".into()) },
            speaker_id: if i % 3 == 0 { Some(0) } else { Some(1) },
            confidence: 1.0,
        })
        .collect();
    let rules = CaptionRules { gap_frames: 1, ..Default::default() };
    let b = caption_blocks(&words, &rules, R);
    check_blocks(&b, &rules);
}

/// Higher-track coverage merges into sorted disjoint ranges and answers like the ranges it was
/// built from (a binary search, not a scan of every clip per word).
#[test]
fn coverage_merges_ranges_and_matches_a_linear_scan() {
    let r = |a: i64, b: i64| TimeRange::from_bounds(Tick(a), Tick(b));
    let ranges = [r(10, 20), r(15, 30), r(30, 35), r(50, 60), r(70, 70), r(90, 80), r(-5, 0)];
    let mut c = Coverage::default();
    c.add(ranges[..3].to_vec());
    c.add(ranges[3..].to_vec());
    assert_eq!(c.0, vec![(Tick(-5), Tick(0)), (Tick(10), Tick(35)), (Tick(50), Tick(60))]);
    for t in -10..100 {
        assert_eq!(c.contains(Tick(t)), ranges.iter().any(|x| x.contains(Tick(t))), "t = {t}");
    }
}

fn sw(text: &str, i: usize) -> SeqWord {
    SeqWord {
        text: text.into(),
        start: Tick(i as i64),
        end: Tick(i as i64 + 1),
        clip: ClipId(1),
        item: MEDIA,
        index: i,
        track: 0,
        speaker: None,
        speaker_id: None,
        confidence: 1.0,
    }
}

/// The straightforward search: restart the query at every position.
fn naive_search(words: &[SeqWord], query: &str) -> Vec<std::ops::Range<usize>> {
    let q: Vec<String> = query.split_whitespace().map(filmcraft_project::transcript::normalize_word).filter(|s| !s.is_empty()).collect();
    let norm: Vec<String> = words.iter().map(SeqWord::normalized).collect();
    let mut out = Vec::new();
    for i in 0..norm.len().saturating_sub(q.len().saturating_sub(1)) {
        if !q.is_empty() && q.iter().enumerate().all(|(k, qw)| if k + 1 == q.len() { norm[i + k].starts_with(qw.as_str()) } else { norm[i + k] == *qw }) {
            out.push(i..i + q.len());
        }
    }
    out
}

#[test]
fn phrase_search_matches_the_plain_search_on_repeated_words() {
    let mut x = 12345u32;
    let mut next = || {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (x >> 16) as usize
    };
    for _ in 0..300 {
        let words: Vec<SeqWord> = (0..(next() % 30)).map(|i| sw(["a", "ab", "b"][next() % 3], i)).collect();
        let query: Vec<&str> = (0..(1 + next() % 5)).map(|_| ["a", "ab", "b"][next() % 3]).collect();
        let query = query.join(" ");
        assert_eq!(search(&words, &query), naive_search(&words, &query), "{query:?}");
    }
}

#[test]
fn a_long_repeated_prefix_does_not_make_search_quadratic() {
    let words: Vec<SeqWord> = (0..20_000).map(|i| sw("a", i)).collect();
    let query = format!("{}b", "a ".repeat(5_000));
    // (a quadratic search would need ~10^8 comparisons here; the result is the check, not a clock)
    assert!(search(&words, &query).is_empty());
}

#[test]
fn word_at_returns_the_earlier_word_after_an_overlap_ends() {
    let mut t = fixture();
    t.words.truncate(3);
    for (word, (start, end)) in t.words.iter_mut().zip([(0.2, 0.4), (1.0, 1.6), (2.04, 2.12)]) {
        word.start = s(start);
        word.end = s(end);
    }
    let mut q = seq();
    q.audio_tracks[0].items.push(clip(100, 1.4, 0.4, 2.0));
    q.audio_tracks[1].items.push(clip(101, 0.0, 1.8, 0.0));
    // The long word's midpoint is before the A1 clip, so it survives track deduplication.
    let w = sequence_words(&q, &Transcripts::from([(MEDIA, Arc::new(t))]), Some);
    assert_eq!(w.iter().map(|word| word.track).collect::<Vec<_>>(), [1, 1, 0]);
    assert_eq!(word_at(&w, s(1.48)), Some(2));
    assert_eq!(word_at(&w, s(1.56)), Some(1));
    assert_eq!(word_at(&w, s(1.6)), None);
}

#[test]
fn indexed_word_lookup_matches_overlap_and_gap_boundaries() {
    let mut t = fixture();
    t.words.truncate(3);
    for (word, (start, end)) in t.words.iter_mut().zip([(0.2, 0.4), (1.0, 1.6), (2.04, 2.12)]) {
        word.start = s(start);
        word.end = s(end);
    }
    let mut q = seq();
    q.audio_tracks[0].items.push(clip(100, 1.4, 0.4, 2.0));
    q.audio_tracks[1].items.push(clip(101, 0.0, 1.8, 0.0));
    let words = sequence_words(&q, &Transcripts::from([(MEDIA, Arc::new(t))]), Some);
    let lookup = WordLookup::new(words);

    for i in 0..=175 {
        let time = s(f64::from(i) / 100.0);
        assert_eq!(lookup.word_at(time), word_at(lookup.words(), time), "t={time:?}");
    }
    assert_eq!(lookup.word_at(s(1.48)), Some(2));
    assert_eq!(lookup.word_at(s(1.56)), Some(1));
    assert_eq!(lookup.word_at(s(1.6)), None);
    assert_eq!(WordLookup::default().word_at(s(0.0)), None);
}

#[test]
fn indexed_word_lookup_bounds_work_after_a_long_transcript() {
    const WORDS: usize = 20_000;
    let mut words: Vec<_> = (0..=WORDS)
        .map(|index| {
            // Synthetic ticks: short words, then a longer gap before the last word.
            let start = if index == WORDS { 4 * index + 100 } else { 4 * index } as i64;
            SeqWord {
                text: "word".into(),
                start: Tick(start),
                end: Tick(start + 2),
                clip: ClipId(1),
                item: MEDIA,
                index,
                track: 0,
                speaker: None,
                speaker_id: None,
                confidence: 1.0,
            }
        })
        .collect();
    let gap = 4 * WORDS as i64;

    let check = |lookup: WordLookup, expected| {
        let height = WORDS.next_power_of_two().ilog2() as usize;
        for t in gap..gap + 64 {
            let mut probes = 0;
            assert_eq!(lookup.word_at_with_probe(Tick(t), || probes += 1), expected);
            assert!((1..=3 * height + 4).contains(&probes), "{probes} inspected boundaries at tick {t}");
        }
    };
    check(WordLookup::new(words.clone()), None);

    // Expired words cannot hide the only still active word, even if it started long ago.
    words[0].end = Tick(gap + 64);
    check(WordLookup::new(words), Some(0));
}

#[test]
fn created_captions_carry_the_transcript_word_timings() {
    let w = sequence_words(&whole(), &transcripts(), Some);
    let rules = CaptionRules::default();
    let b = caption_blocks(&w, &rules, R);
    let mut next = 1000;
    let mut ctx = EditCtx { next_id: &mut next, media_duration: &media_dur, media_start: &|_| Tick::ZERO, min_duration: R.frame_duration() };
    let caps = blocks_to_captions(&b, &w, &mut ctx);
    assert_eq!(caps.len(), b.len());
    // every caption is word-timed, its words spell its text and lie inside it
    for (c, blk) in caps.iter().zip(&b) {
        assert!(c.words_match_text(), "{c:?}");
        assert_eq!(c.words.len(), blk.words.len());
        assert!(c.words.iter().all(|x| x.start >= c.start && x.end() <= c.end()), "{c:?}");
        // words keep their transcript times except where frame snapping clipped the caption
        for (x, sw) in c.words.iter().zip(&w[blk.words.clone()]) {
            assert_eq!(x.text, sw.text);
            assert_eq!(x.start, sw.start.clamp(c.start, c.end()));
            assert_eq!(x.end(), sw.end.clamp(c.start, c.end()));
        }
    }
    let all: Vec<&str> = caps.iter().flat_map(|c| c.words.iter().map(|x| x.text.as_str())).collect();
    assert_eq!(all, w.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(), "every word once, in order");
    // a word range that does not fit the words (stale blocks) gives no timings, never a panic
    let mut stale = b.clone();
    stale[0].words = 5..999;
    let caps = blocks_to_captions(&stale, &w, &mut ctx);
    assert!(caps[0].words.is_empty());
    assert!(caps[1].words_match_text());
}

#[test]
fn transcript_words_with_spaces_or_no_text_keep_captions_animated() {
    // a recogniser token holding two words, and an empty token
    let word = |text: &str, a: f64, b: f64| SeqWord {
        text: text.into(),
        start: s(a),
        end: s(b),
        clip: ClipId(1),
        item: MEDIA,
        index: 0,
        track: 0,
        speaker: None,
        speaker_id: None,
        confidence: 1.0,
    };
    let w = vec![word("I", 0.0, 0.2), word("love", 0.2, 0.5), word("New York", 0.5, 1.1), word("", 1.1, 1.2), word("pizza.", 1.2, 1.7)];
    let b = caption_blocks(&w, &CaptionRules::default(), R);
    assert_eq!(b.len(), 1, "{b:?}");
    let mut next = 1000;
    let mut ctx = EditCtx { next_id: &mut next, media_duration: &media_dur, media_start: &|_| Tick::ZERO, min_duration: R.frame_duration() };
    let caps = blocks_to_captions(&b, &w, &mut ctx);
    let c = &caps[0];
    assert!(c.words_match_text(), "{c:?}");
    let got: Vec<(&str, Tick, Tick)> = c.words.iter().map(|x| (x.text.as_str(), x.start, x.end())).collect();
    assert_eq!(got, [("I", s(0.0), s(0.2)), ("love", s(0.2), s(0.5)), ("New", s(0.5), s(0.8)), ("York", s(0.8), s(1.1)), ("pizza.", s(1.2), s(1.7))]);
}

/// One hit.
fn one(words: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
    vec![words]
}

fn word(text: &str, start: f64, end: f64) -> SeqWord {
    SeqWord {
        text: text.into(),
        start: s(start),
        end: s(end),
        clip: ClipId(1),
        item: MEDIA,
        index: 0,
        track: 0,
        speaker: None,
        speaker_id: None,
        confidence: 1.0,
    }
}

#[test]
fn onset_guard_clamps_hostile_values() {
    assert_eq!(onset_guard(0), Tick::ZERO);
    assert!(onset_guard(40) > Tick::ZERO);
    assert_eq!(onset_guard(u32::MAX), onset_guard(MAX_ONSET_GUARD_MS));
}

#[test]
fn a_pause_cut_stays_the_guard_away_from_both_neighbours() {
    let w = [word("a", 0.0, 1.0), word("b", 3.0, 3.5)];
    // no guard and no keep: the cut is the whole gap, touching the onset of "b"
    let naive = find_pauses(&w, &[], s(1.0), Tick::ZERO, Tick::ZERO, R);
    assert_eq!((naive[0].start, naive[0].end()), (w[0].end, w[1].start));
    // a 50 ms guard keeps at least that much air on both sides, on frame boundaries
    let g = find_pauses(&w, &[], s(1.0), Tick::ZERO, s(0.05), R);
    assert!(g[0].start >= w[0].end + s(0.05) && g[0].end() <= w[1].start - s(0.05), "{g:?}");
    assert!(g[0].duration < naive[0].duration);
    // a larger keep wins over a smaller guard
    let k = find_pauses(&w, &[], s(1.0), s(0.2), s(0.05), R);
    assert!(k[0].start >= w[0].end + s(0.2) && k[0].duration < g[0].duration, "{k:?}");
    // a pause only as long as the two guards leaves nothing to cut
    assert!(find_pauses(&w, &[], s(1.0), Tick::ZERO, s(1.0), R).is_empty());
}

#[test]
fn a_filler_cut_never_clips_the_neighbouring_words() {
    // "um" touches both neighbours, as Whisper often times it
    let w = [word("so", 0.0, 0.5), word("um", 0.5, 0.8), word("then", 0.8, 1.2)];
    let g = filler_ranges(&w, &one(1..2), &[], s(0.1), R);
    assert_eq!(g.len(), 1);
    assert!(g[0].start >= w[0].end + s(0.1) && g[0].end() <= w[2].start - s(0.1), "{g:?}");
    // a filler shorter than the two guards is kept whole
    assert!(filler_ranges(&w, &one(1..2), &[], s(0.2), R).is_empty());
    // with air around it the guard changes nothing
    let air = [word("so", 0.0, 0.4), word("um", 1.0, 1.4), word("then", 2.0, 2.4)];
    assert_eq!(filler_ranges(&air, &one(1..2), &[], s(0.04), R), filler_ranges(&air, &one(1..2), &[], Tick::ZERO, R));
}

#[test]
fn overlapping_unsorted_or_out_of_range_words_do_not_panic() {
    let w = [word("a", 2.0, 1.0), word("b", 0.5, 3.0), word("um", 0.0, 0.0), word("c", 1.0, 1.0), word("d", -5.0, 9e3)];
    for ms in [0, 40, 500, u32::MAX] {
        let g = onset_guard(ms);
        for keep in [Tick::ZERO, s(0.1), Tick(i64::MAX), Tick(i64::MIN)] {
            for r in find_pauses(&w, &[], Tick::ZERO, keep, g, R) {
                assert!(r.duration > Tick::ZERO);
            }
        }
        for hits in [one(0..0), one(2..3), one(0..5), one(3..9), one(9..10), one(std::ops::Range { start: 4, end: 2 })] {
            for r in filler_ranges(&w, &hits, &[], g, R) {
                assert!(r.duration > Tick::ZERO);
            }
        }
    }
    assert!(filler_ranges(&[], &one(0..1), &[], s(0.04), R).is_empty());
    assert!(find_pauses(&[], &[], Tick::ZERO, Tick::ZERO, s(0.04), R).is_empty());
    // a negative guard is treated as none
    assert_eq!(find_pauses(&[word("a", 0.0, 1.0), word("b", 3.0, 4.0)], &[], s(1.0), Tick::ZERO, Tick(-5), R).len(), 1);
}

/// Safety fix (differs from a pairwise check): touching fillers cut through, so no sliver of either
/// survives between them; fillers apart in time, in one clip or two, never take what is between.
#[test]
fn only_fillers_that_touch_are_cut_through() {
    let fillers = ["um".to_string(), "uh".to_string()];
    let w = [word("so", 0.5, 1.0), word("um", 1.0, 1.3), word("uh", 1.3, 1.6), word("then", 1.6, 2.0)];
    let hits = find_fillers(&w, &fillers);
    assert_eq!(hits, [1..2, 2..3]);
    for g in [Tick::ZERO, s(0.04)] {
        let r = merge_ranges(filler_ranges(&w, &hits, &[], g, R));
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].start >= w[0].end + g && r[0].end() <= w[3].start - g, "{r:?}");
        assert!(r[0].start < w[1].end && r[0].end() > w[2].start, "{r:?}");
    }
    let apart = [word("um", 1.0, 2.0), word("uh", 30.0, 31.0)];
    let mut clips = apart.clone();
    clips[1].clip = ClipId(2);
    for w in [apart, clips] {
        let r = merge_ranges(filler_ranges(&w, &find_fillers(&w, &fillers), &[], Tick::ZERO, R));
        assert_eq!(r, [w[0].range(), w[1].range()]);
    }
}

/// Safety fix (the pairwise check only looks at adjacent words): a word on another track that
/// overlaps a pause or a filler is never cut into, with or without a guard.
#[test]
fn words_overlapping_a_cut_from_another_track_are_protected() {
    for g in [Tick::ZERO, s(0.04)] {
        // sorted by start: A [0,5] spans B [1,2] and C [4,6]
        let w = [word("a", 0.0, 5.0), word("b", 1.0, 2.0), word("c", 4.0, 6.0), word("d", 9.0, 10.0)];
        // the gap B..C lies inside A, so only the real silence 6..9 may be cut
        let p = find_pauses(&w, &[], s(0.5), Tick::ZERO, g, R);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].start >= s(6.0) + g && p[0].end() <= s(9.0) - g, "{p:?}");
        // a filler inside A never cuts into it
        let f = [word("a", 0.0, 5.0), word("um", 1.0, 2.0), word("c", 4.0, 6.0)];
        assert!(filler_ranges(&f, &one(1..2), &[], g, R).is_empty());
        // a filler sticking out past the long word keeps clear of it
        let f = [word("a", 0.0, 1.5), word("um", 1.0, 2.0), word("c", 3.0, 4.0)];
        let r = filler_ranges(&f, &one(1..2), &[], g, R);
        assert!(r[0].start >= s(1.5) + g && r[0].end() <= s(2.0), "{r:?}");
    }
}

/// Rounding fix: the start of a cut is snapped up through the frame index, so at 29.97 and other
/// fractional rates it is on a frame boundary and never a tick before the word end plus the air.
#[test]
fn an_upward_snap_never_lands_before_the_boundary_at_fractional_rates() {
    for rate in [FrameRate::new(30000, 1001), FrameRate::new(24000, 1001), FrameRate::new(60000, 1001), FrameRate::new(37516, 1000)] {
        let (a, b) = (s(1.0) + Tick(7), s(5.0) + Tick(11));
        let w = [SeqWord { end: a, ..word("a", 0.0, 0.0) }, SeqWord { start: b, end: b + s(1.0), ..word("b", 0.0, 0.0) }];
        for keep in [Tick::ZERO, Tick(12_345), s(0.1)] {
            let r = find_pauses(&w, &[], Tick::ZERO, keep, Tick::ZERO, rate);
            assert_eq!(r.len(), 1);
            assert!(r[0].start >= a + keep, "{:?} vs {:?}", r[0].start, a + keep);
            assert_eq!(rate.snap(r[0].start), r[0].start, "on a frame boundary");
            assert!(r[0].end() <= b - keep);
            // the filler lower bound too
            let f = [SeqWord { end: a, ..word("a", 0.0, 0.0) }, SeqWord { start: a, end: b, ..word("um", 0.0, 0.0) }];
            for fr in filler_ranges(&f, &one(1..2), &[], keep, rate) {
                assert!(fr.start >= a + keep && rate.snap(fr.start) == fr.start);
            }
        }
    }
}

/// Safety fix: the words of a phrase filler must be said together, so "you" ending one clip,
/// speaker or sentence and "know" starting the next are not cut as "you know".
#[test]
fn phrase_fillers_must_be_contiguous() {
    let you_know = ["you know".to_string()];
    let next = |w: SeqWord| SeqWord { index: 1, ..w };
    let ok = [word("you", 0.0, 0.3), next(word("know", 0.4, 0.7))];
    assert_eq!(find_fillers(&ok, &you_know), one(0..2));
    // a long gap between the words
    let gap = [word("you", 0.0, 0.3), next(word("know", 1.5, 1.8))];
    assert!(find_fillers(&gap, &you_know).is_empty());
    // different clips
    let mut cross = ok.clone();
    cross[1].clip = ClipId(2);
    assert!(find_fillers(&cross, &you_know).is_empty());
    // different speakers
    let mut spk = ok.clone();
    spk[0].speaker = Some("A".into());
    spk[1].speaker = Some("B".into());
    assert!(find_fillers(&spk, &you_know).is_empty());
    // a word between them that is not in the list
    let mut skipped = ok.clone();
    skipped[1].index = 2;
    assert!(find_fillers(&skipped, &you_know).is_empty());
    // a single word is unaffected by any of this
    assert_eq!(find_fillers(&cross, &["know".to_string()]), one(1..2));
}

/// Many fillers under one long word on another track, and speech inside a pause: the cuts agree
/// with checking every word against every filler.
#[test]
fn cuts_keep_clear_of_speech_the_transcript_hides() {
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % n) as f64 / 100.0
    };
    let mut cut = 0;
    for _ in 0..300 {
        let mut at = 0.0;
        let mut words = Vec::new();
        for i in 0..12 {
            let start = at + next(60);
            at = start + next(50);
            words.push(word(if i % 3 == 1 { "um" } else { "so" }, start, at));
        }
        let others: Vec<TimeRange> = (0..4)
            .map(|_| {
                let start = next(600);
                TimeRange::from_bounds(s(start), s(start + next(120)))
            })
            .collect();
        let hits = find_fillers(&words, &["um".to_string()]);
        for g in [Tick::ZERO, s(0.04)] {
            let fillers = filler_ranges(&words, &hits, &others, g, R);
            let pauses = find_pauses(&words, &others, s(0.2), Tick::ZERO, g, R);
            cut += fillers.len();
            let kept = words.iter().filter(|w| w.text == "so").map(SeqWord::range).chain(others.iter().copied());
            for r in kept.filter(|r| r.duration > Tick::ZERO) {
                for c in fillers.iter().chain(&pauses) {
                    assert!(c.end() + g <= r.start || c.start >= r.end() + g, "{c:?} cuts {r:?}");
                }
            }
        }
    }
    assert!(cut > 0, "some fillers are still cut");
}

/// Two speakers of one transcript may share a name: "you" from one and "know" from the other are no
/// "you know", however the names read.
#[test]
fn a_phrase_filler_is_said_by_one_speaker_id() {
    let you_know = ["you know".to_string()];
    let said_by = |w: SeqWord, id: u32| SeqWord { speaker: Some("Guest".into()), speaker_id: Some(id), ..w };
    let pair = |a: u32, b: u32| [said_by(word("you", 0.0, 0.3), a), SeqWord { index: 1, ..said_by(word("know", 0.4, 0.7), b) }];
    assert_eq!(find_fillers(&pair(0, 0), &you_know), one(0..2), "the premise: one speaker says it");
    assert!(find_fillers(&pair(0, 1), &you_know).is_empty());
    // a speaker of another media item is another speaker, even with the same index
    let mut other = pair(0, 0);
    other[1].item = ItemId(2);
    assert!(find_fillers(&other, &you_know).is_empty());
}

/// The protected speech a cut must stay clear of, as `[start, end)` widened by `guard`.
fn near_speech(words: &[SeqWord], hits: &[std::ops::Range<usize>], others: &[TimeRange], guard: Tick) -> Vec<(Tick, Tick)> {
    let in_hit = |i: usize| hits.iter().any(|h| h.contains(&i));
    let kept = words.iter().enumerate().filter(|(i, _)| !in_hit(*i)).map(|(_, w)| w.range()).chain(others.iter().copied());
    kept.map(|r| (r.start - guard, r.end() + guard)).collect()
}

/// Speech heard in the middle of a filler keeps only itself: the filler goes on both sides of it.
#[test]
fn a_filler_goes_on_both_sides_of_speech_heard_inside_it() {
    let w = [word("so", 0.0, 0.3), word("um", 1.0, 2.6), word("then", 4.0, 4.3)];
    let hits = find_fillers(&w, &["um".to_string()]);
    let others = [TimeRange::from_bounds(s(1.7), s(1.9))];
    for g in [Tick::ZERO, s(0.04)] {
        let cuts = filler_ranges(&w, &hits, &others, g, R);
        assert_eq!(cuts.len(), 2, "{cuts:?}");
        for c in &cuts {
            assert!(near_speech(&w, &hits, &others, g).iter().all(|(a, b)| c.end() <= *a || c.start >= *b), "{c:?} reaches speech");
        }
        assert!(cuts[0].start <= s(1.0) + R.frame_duration() && cuts[1].end() >= s(2.6) - R.frame_duration(), "{cuts:?}");
        let cut: Tick = cuts.iter().map(|c| c.duration).fold(Tick::ZERO, |a, b| a + b);
        // 1.6 s of filler, less 0.2 s of speech, its guards and a frame lost to snapping at each cut edge
        assert!(cut > s(1.1), "all but the speech and its guard goes: {cuts:?}");
    }
    // two pieces of speech inside one filler, one touching its end: three parts would be two cuts
    let others = [TimeRange::from_bounds(s(1.2), s(1.3)), TimeRange::from_bounds(s(2.0), s(2.7))];
    assert_eq!(filler_ranges(&w, &hits, &others, Tick::ZERO, R).len(), 2);
}

/// Random fillers, words and hidden speech: every whole frame of a filler that is clear of all
/// other speech by the guard is cut, and nothing outside the fillers is.
#[test]
fn every_frame_of_a_filler_clear_of_speech_goes() {
    let mut rng = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % n) as f64 / 100.0
    };
    let fd = R.frame_duration();
    let mut split = 0;
    for _ in 0..300 {
        let mut at = 0.0;
        let mut words = Vec::new();
        for i in 0..10 {
            let start = at + next(60);
            at = start + next(150);
            words.push(word(if i % 3 == 1 { "um" } else { "so" }, start, at));
        }
        let others: Vec<TimeRange> = (0..4)
            .map(|_| {
                let start = next(1000);
                TimeRange::from_bounds(s(start), s(start + next(40)))
            })
            .collect();
        let hits = find_fillers(&words, &["um".to_string()]);
        for g in [Tick::ZERO, s(0.04)] {
            let cuts = filler_ranges(&words, &hits, &others, g, R);
            let near = near_speech(&words, &hits, &others, g);
            let cut = |a: Tick, b: Tick| cuts.iter().any(|c| c.start <= a && b <= c.end());
            for h in &hits {
                let (a, b) = (R.snap_nearest(words[h.start].start), R.snap_nearest(words[h.end - 1].end));
                let mut pieces = 0;
                let mut was_cut = false;
                let mut f = a;
                while f + fd <= b {
                    let clear = near.iter().all(|(x, y)| f + fd <= *x || f >= *y);
                    assert!(!clear || cut(f, f + fd), "frame at {f:?} of {h:?} is clear of speech but kept: {cuts:?}");
                    let now = cut(f, f + fd);
                    pieces += usize::from(now && !was_cut);
                    was_cut = now;
                    f = R.tick_of(R.frame_at(f) + 1);
                }
                split += usize::from(pieces > 1);
            }
            for c in &cuts {
                let inside = hits.iter().any(|h| R.snap_nearest(words[h.start].start) <= c.start && c.end() <= R.snap_nearest(words[h.end - 1].end));
                assert!(inside, "{c:?} is outside every filler");
            }
        }
    }
    assert!(split > 0, "some fillers have speech inside them");
}

#[test]
fn audio_the_transcript_cannot_read_is_listed() {
    let mut q = seq();
    q.audio_tracks[0].items.push(clip(100, 0.0, 4.0, 0.0));
    // A2: a clip without a transcript, then a disabled, a reversed and a held one of the transcribed media
    let mut untranscribed = clip(101, 0.0, 1.0, 0.0);
    untranscribed.item = ItemId(9);
    let mut disabled = clip(102, 1.0, 1.0, 0.0);
    disabled.enabled = false;
    let mut reversed = clip(103, 2.0, 1.0, 0.0);
    reversed.reverse = true;
    let mut held = clip(104, 3.0, 1.0, 0.0);
    held.frame_hold = Some(Tick::ZERO);
    q.audio_tracks[1].items.extend([untranscribed, disabled, reversed, held]);
    let unread = unread_audio(&q, &transcripts(), |_| None);
    let got: Vec<(u64, usize, Unread)> = unread.iter().map(|c| (c.clip.0, c.track, c.why)).collect();
    assert_eq!(got, [(101, 1, Unread::NoTranscript), (102, 1, Unread::Disabled), (103, 1, Unread::Reversed), (104, 1, Unread::FrameHold)]);
    assert_eq!(unread[0].range, TimeRange::from_bounds(s(0.0), s(1.0)));
    // a subclip of the transcribed media reads its transcript
    assert!(unread_audio(&q, &transcripts(), |i| (i == ItemId(9)).then_some(MEDIA)).iter().all(|c| c.clip != ClipId(101)));
    // a cut never takes a locked track
    q.audio_tracks[1].locked = true;
    assert!(unread_audio(&q, &transcripts(), |_| None).is_empty());
}
