//! Auto-switching a multi-camera clip by speaker: the cuts that show whoever is talking.
//!
//! Input is the clip's speech as words on the outer timeline, each with the angle of its speaker
//! (`None` for a word without a speaker label: it only keeps cuts out of itself), and, separately,
//! the time no transcript covers ([`auto_switch`]'s `unknown`). Consecutive words of one angle form
//! a turn; a cut to a turn's angle is made `lead` before its first word, pulled later when that
//! would land inside another word. Optionally a wide angle covers long silences (at the start,
//! between words of any speaker, and at the end). Overlapping speech gets no wide shot of its own:
//! no cut may land inside a word, so a speaker who starts over another word is shown once that word
//! has ended. A long unlabelled word (music, noise) also blocks cuts. Shots shorter than `min_shot`
//! are then merged into the shot before them (the first into the one after), so a "yeah" does not
//! flash the other camera. The result is deterministic and feeds [`crate::multicam::record`].
//!
//! No words is not silence. Time without a transcript is never a silence (it gets no wide shot)
//! and never a speaker (it starts no turn): it shows the shot the turns give it, as if there were no
//! wide angle. Only time a transcript covers and finds no word in is silent.

use std::collections::HashMap;

use filmcraft_project::{ItemId, Sequence, TrackId};
use filmcraft_time::{Tick, TimeRange};

use crate::multicam::Cut;

/// One word of the clip's speech on the outer timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeechWord {
    pub start: Tick,
    pub end: Tick,
    /// The angle of the word's speaker; `None` when the word has no speaker.
    pub angle: Option<u32>,
}

/// Auto-switch settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoParams {
    /// The wide-shot angle, used for long silences (when `wide_after` is set).
    pub wide: Option<u32>,
    /// Shortest shot kept; shorter ones are merged into a neighbour.
    pub min_shot: Tick,
    /// A silence between turns at least this long cuts to `wide`.
    pub wide_after: Option<Tick>,
    /// Cut this long before a speaker's first word.
    pub lead: Tick,
}

/// Words sorted by start, with the running maximum of their ends (to find the word a time is in).
struct Words<'a> {
    w: &'a [SpeechWord],
    max_end: Vec<Tick>,
}

impl<'a> Words<'a> {
    fn new(w: &'a [SpeechWord]) -> Self {
        let mut m = Tick::MIN;
        let max_end = w
            .iter()
            .map(|x| {
                m = m.max(x.end);
                m
            })
            .collect();
        Words { w, max_end }
    }

    /// `t`, or, when it falls inside a word (after its start, before its end), the end of the
    /// words that hold it; repeated until it is in none.
    fn outside_words(&self, mut t: Tick) -> Tick {
        for _ in 0..=self.w.len() {
            let n = self.w.partition_point(|x| x.start < t);
            match n.checked_sub(1).and_then(|i| self.max_end.get(i)) {
                Some(&e) if e > t => t = e,
                _ => break,
            }
        }
        t
    }
}

/// A turn: consecutive labelled words of one angle.
struct Turn {
    start: Tick,
    angle: u32,
}

fn turns(words: &[SpeechWord]) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::new();
    for w in words {
        let Some(angle) = w.angle else { continue };
        match out.last() {
            Some(t) if t.angle == angle => {}
            _ => out.push(Turn { start: w.start, angle }),
        }
    }
    out
}

fn sub(a: Tick, b: Tick) -> Tick {
    Tick(a.0.saturating_sub(b.0))
}

/// What keeps a stretch of time from being silent: a word (its index) or time no transcript covers.
#[derive(Clone, Copy)]
enum Busy {
    Word(usize),
    Unknown,
}

/// The cuts for `words` inside `range`. `words` must be sorted by start. `unknown` is the time no
/// transcript covers (any order, may overlap): it is never silent and never speech. The first cut is
/// at the range start; no cut lies inside a word except that one. Empty when no word has a speaker.
///
/// Silence is judged on every word, labelled or not, whoever speaks: a gap of `wide_after` or more
/// between the range start, the words, the untranscribed time and the range end goes to the wide
/// angle. After it, the speaker who talks next is cut back to, even when it is the one who spoke
/// before; where the silence ends in untranscribed time, the shot the turns give that time comes
/// back at its start, so the wide shot never reaches into it.
pub fn auto_switch(words: &[SpeechWord], unknown: &[TimeRange], range: TimeRange, p: &AutoParams) -> Vec<Cut> {
    let (lo, hi) = (range.start, range.end());
    let all = Words::new(words);
    let turns = turns(words);
    let Some(first) = turns.first() else { return Vec::new() };
    let lead_cut = |t: Tick| all.outside_words(sub(t, p.lead).max(lo));
    // (wanted start, angle); sorted by time below, a later event at the same time wins
    let mut events: Vec<(Tick, u32)> = vec![(lo, first.angle)];
    for pair in turns.windows(2) {
        if let [a, b] = pair
            && a.angle != b.angle
        {
            events.push((lead_cut(b.start), b.angle));
        }
    }
    if let Some((wide, after)) = p.wide.zip(p.wide_after) {
        // the shot the turns alone give a time, for the end of a silence in untranscribed time
        let mut base = events.clone();
        base.sort_by_key(|e| e.0);
        let turn_shot = |t: Tick| base.iter().take_while(|e| e.0 <= t).last().map_or(first.angle, |e| e.1);
        let mut busy: Vec<(Tick, Tick, Busy)> = words.iter().enumerate().map(|(i, w)| (w.start, w.end.max(w.start), Busy::Word(i))).collect();
        busy.extend(unknown.iter().filter(|r| r.end() > r.start).map(|r| (r.start, r.end(), Busy::Unknown)));
        busy.sort_by_key(|b| b.0);
        let mut spoken_to = lo;
        for &(start, end, what) in &busy {
            if start > spoken_to && sub(start, spoken_to) >= after {
                events.push((spoken_to, wide));
                match what {
                    // the next labelled speaker takes over a lead before this word
                    Busy::Word(i) => {
                        if let Some(angle) = words.get(i..).and_then(|rest| rest.iter().find_map(|x| x.angle)) {
                            events.push((lead_cut(start).max(spoken_to), angle));
                        }
                    }
                    // untranscribed time: neither silent nor anyone's, so the wide shot stops here
                    Busy::Unknown => events.push((all.outside_words(start), turn_shot(start))),
                }
            }
            spoken_to = spoken_to.max(end);
        }
        if spoken_to < hi && sub(hi, spoken_to) >= after {
            events.push((all.outside_words(spoken_to), wide));
        }
    }
    // stable: events at the same time keep their order, so the later one wins below
    events.sort_by_key(|e| e.0);
    // monotonic starts inside the range: a later event at or before the previous start replaces it
    let mut segs: Vec<(Tick, u32)> = Vec::new();
    for (t, angle) in events {
        if t >= hi {
            continue;
        }
        match segs.last_mut() {
            Some(l) if t <= l.0 => l.1 = angle,
            _ => segs.push((t, angle)),
        }
    }
    coalesce(&mut segs);
    merge_short(&mut segs, hi, p.min_shot);
    segs.into_iter().map(|(time, angle)| Cut { time, angle, switch_audio: false }).collect()
}

/// Join the through edits [`crate::multicam::record`] leaves between pieces of `source` on
/// `tracks` with edit points in `range` (ends included) whose right piece nothing else is linked to,
/// and on which no transition sits (as `record`, which keeps those).
///
/// `record` joins a linked edit only when every linked partner joins too. A switch made without the
/// audio (Audio Follows Video off, or `videoOnly`) splits the picture alone, and its right piece
/// gets a link of its own; a later switch that shows one angle on both sides can then never join
/// them, so a re-run would not give what a fresh run gives. Such a piece carries no link to
/// anything else, so joining it into its left neighbour loses nothing. Returns the edits joined.
pub fn heal_lone_pieces(seq: &mut Sequence, tracks: &[TrackId], source: ItemId, range: TimeRange) -> usize {
    let mut group: HashMap<u64, usize> = HashMap::new();
    for l in seq.all_tracks().flat_map(|t| t.items.iter()).filter_map(|i| i.link) {
        *group.entry(l).or_default() += 1;
    }
    let pieces: std::collections::HashSet<_> = seq
        .all_tracks()
        .filter(|t| tracks.contains(&t.id) && !t.locked)
        .flat_map(|t| t.items.iter())
        .filter(|i| i.item == source && i.multicam.is_some() && !i.reverse && i.frame_hold.is_none() && i.end() >= range.start && i.start <= range.end())
        .map(|i| i.id)
        .collect();
    let lone: std::collections::HashSet<_> = seq
        .all_tracks()
        .flat_map(|t| t.items.iter())
        .filter(|i| pieces.contains(&i.id) && i.start >= range.start && i.start <= range.end())
        .filter(|i| i.link.is_none_or(|l| group.get(&l).copied().unwrap_or(0) <= 1))
        .map(|i| i.id)
        .collect();
    // a transition on the edit stays, with its cut, as `record` keeps it (joining would delete it)
    let transitioned: std::collections::HashSet<_> =
        seq.all_tracks().flat_map(|t| t.transitions.iter()).flat_map(|t| [t.from.map(|a| (a, true)), t.to.map(|b| (b, false))]).flatten().collect();
    crate::through::join_through_edits_where(seq, |a, b| {
        pieces.contains(&a) && lone.contains(&b) && !transitioned.contains(&(a, true)) && !transitioned.contains(&(b, false))
    })
}

/// Merge shots shorter than `min_shot` into the shot before (the first one into the next).
fn merge_short(segs: &mut Vec<(Tick, u32)>, hi: Tick, min_shot: Tick) {
    // each pass removes a shot, so this ends
    while segs.len() > 1 {
        let short = segs.iter().enumerate().position(|(i, s)| {
            let end = segs.get(i + 1).map_or(hi, |n| n.0);
            sub(end, s.0) < min_shot
        });
        let Some(i) = short else { break };
        if i == 0 {
            let start = segs.remove(0).0;
            if let Some(next) = segs.first_mut() {
                next.0 = start;
            }
        } else {
            segs.remove(i);
        }
        coalesce(segs);
    }
}

/// Neighbouring shots of one angle are one shot.
fn coalesce(segs: &mut Vec<(Tick, u32)>) {
    segs.dedup_by(|b, a| a.1 == b.1);
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = filmcraft_time::TICKS_PER_SECOND;
    fn t(sec: f64) -> Tick {
        Tick((sec * S as f64).round() as i64)
    }
    fn w(a: f64, b: f64, angle: u32) -> SpeechWord {
        SpeechWord { start: t(a), end: t(b), angle: Some(angle) }
    }
    fn params() -> AutoParams {
        AutoParams { wide: None, min_shot: t(2.0), wide_after: None, lead: t(0.1) }
    }
    fn range(a: f64, b: f64) -> TimeRange {
        TimeRange::from_bounds(t(a), t(b))
    }
    fn times(c: &[Cut]) -> Vec<(i64, u32)> {
        c.iter().map(|c| (c.time.0 * 1000 / S, c.angle)).collect()
    }
    fn switch(words: &[SpeechWord], r: TimeRange, p: &AutoParams) -> Vec<Cut> {
        auto_switch(words, &[], r, p)
    }

    #[test]
    fn two_speakers_alternating_cut_a_lead_before_each_turn() {
        let words = [w(0.0, 1.0, 0), w(1.2, 3.0, 0), w(4.0, 6.0, 1), w(7.0, 9.0, 0)];
        let cuts = switch(&words, range(0.0, 10.0), &params());
        assert_eq!(times(&cuts), vec![(0, 0), (3900, 1), (6900, 0)]);
    }

    #[test]
    fn short_turns_merge_into_the_shot_before() {
        // B says one short word inside A's talk: stays on A
        let words = [w(0.0, 3.0, 0), w(3.5, 3.9, 1), w(4.5, 8.0, 0)];
        let cuts = switch(&words, range(0.0, 9.0), &params());
        assert_eq!(times(&cuts), vec![(0, 0)]);
        // a short first shot merges forward
        let words = [w(0.0, 0.5, 1), w(0.7, 6.0, 0)];
        let cuts = switch(&words, range(0.0, 7.0), &params());
        assert_eq!(times(&cuts), vec![(0, 0)]);
        // a short last shot merges back
        let words = [w(0.0, 6.0, 0), w(6.5, 7.0, 1)];
        let cuts = switch(&words, range(0.0, 7.2), &params());
        assert_eq!(times(&cuts), vec![(0, 0)]);
    }

    #[test]
    fn lead_is_zero_or_clamped_and_never_inside_a_word() {
        // the lead would land inside A's last word (ends 4.05): the cut waits for it
        let words = [w(0.0, 2.0, 0), w(3.0, 4.05, 0), w(4.1, 7.0, 1)];
        let cuts = switch(&words, range(0.0, 8.0), &params());
        assert_eq!(times(&cuts), vec![(0, 0), (4050, 1)]);
        let p = AutoParams { lead: Tick::ZERO, ..params() };
        let cuts = switch(&words, range(0.0, 8.0), &p);
        assert_eq!(times(&cuts), vec![(0, 0), (4100, 1)]);
        // overlapping words: the cut moves past the word it would split
        let words = [w(0.0, 5.0, 0), w(3.0, 7.0, 1)];
        let cuts = switch(&words, range(0.0, 9.0), &params());
        for c in cuts.iter().skip(1) {
            assert!(!words.iter().any(|x| x.start < c.time && c.time < x.end), "{c:?}");
        }
    }

    #[test]
    fn wide_covers_long_silences() {
        let p = AutoParams { wide: Some(2), wide_after: Some(t(3.0)), ..params() };
        // A, a 4 s silence, B
        let words = [w(0.0, 3.0, 0), w(7.0, 10.0, 1)];
        let cuts = switch(&words, range(0.0, 11.0), &p);
        assert_eq!(times(&cuts), vec![(0, 0), (3000, 2), (6900, 1)]);
        // a short pause stays on the speaker
        let words = [w(0.0, 3.0, 0), w(4.0, 8.0, 0)];
        assert_eq!(times(&switch(&words, range(0.0, 9.0), &p)), vec![(0, 0)]);
        // a long silence before the first word starts on the wide shot
        let words = [w(5.0, 8.0, 0)];
        assert_eq!(times(&switch(&words, range(0.0, 9.0), &p)), vec![(0, 2), (4900, 0)]);
        let p = AutoParams { min_shot: t(0.5), ..p };
        // the same speaker after a long silence: wide in between, then back
        let words = [w(0.0, 1.0, 0), w(10.0, 11.0, 0)];
        assert_eq!(times(&switch(&words, range(0.0, 12.0), &p)), vec![(0, 0), (1000, 2), (9900, 0)]);
        // trailing silence goes wide
        let words = [w(0.0, 1.0, 0), w(1.5, 4.0, 0)];
        assert_eq!(times(&switch(&words, range(0.0, 10.0), &p)), vec![(0, 0), (4000, 2)]);
        // unlabelled speech is not silence
        let un = SpeechWord { start: t(2.0), end: t(8.0), angle: None };
        let words = [w(0.0, 1.0, 0), un, w(8.5, 9.0, 0)];
        assert_eq!(times(&switch(&words, range(0.0, 10.0), &p)), vec![(0, 0)]);
        // a silence shorter than the threshold stays, and the range end limits the trailing one
        let words = [w(0.0, 1.0, 0)];
        assert_eq!(times(&switch(&words, range(0.0, 4.5), &p)), vec![(0, 0), (1000, 2)]);
        assert_eq!(times(&switch(&words, range(0.0, 4.0), &p)), vec![(0, 0), (1000, 2)]);
        assert_eq!(times(&switch(&words, range(0.0, 3.5), &p)), vec![(0, 0)]);
    }

    #[test]
    fn untranscribed_time_is_neither_silence_nor_speech() {
        let p = AutoParams { wide: Some(2), wide_after: Some(t(3.0)), min_shot: t(0.5), ..params() };
        // A, then nothing transcribed for 6 s, then B: no wide shot, and A's shot runs to B's turn
        let words = [w(0.0, 1.0, 0), w(8.0, 9.0, 1)];
        let gap = [range(1.0, 8.0)];
        let known = switch(&words, range(0.0, 10.0), &p);
        assert!(known.iter().any(|c| c.angle == 2), "with a transcript the gap is a silence: {known:?}");
        let cuts = auto_switch(&words, &gap, range(0.0, 10.0), &p);
        assert_eq!(times(&cuts), vec![(0, 0), (7900, 1)], "no transcript, no silence");
        // a silence that ends where the transcript stops: wide only up to there, then the shot the
        // turns give (A's), never wide over the untranscribed part
        let words = [w(0.0, 1.0, 0), w(12.0, 13.0, 1)];
        let gap = [range(6.0, 12.0)];
        let cuts = auto_switch(&words, &gap, range(0.0, 14.0), &p);
        assert_eq!(times(&cuts), vec![(0, 0), (1000, 2), (6000, 0), (11900, 1)]);
        for c in &cuts {
            if c.angle == 2 {
                let end = cuts.iter().find(|n| n.time > c.time).map_or(t(14.0), |n| n.time);
                assert!(end <= t(6.0) || c.time >= t(12.0), "a wide shot reaches into untranscribed time: {cuts:?}");
            }
        }
        // untranscribed time at the end and at the start: no wide shot there
        let words = [w(4.0, 5.0, 0)];
        let cuts = auto_switch(&words, &[range(0.0, 4.0), range(5.0, 10.0)], range(0.0, 10.0), &p);
        assert_eq!(times(&cuts), vec![(0, 0)]);
        // speech inside untranscribed time on another track still counts as speech
        let words = [w(0.0, 1.0, 0), w(3.0, 4.0, 1), w(4.2, 6.0, 1)];
        let cuts = auto_switch(&words, &[range(2.0, 7.0)], range(0.0, 7.0), &p);
        assert_eq!(times(&cuts), vec![(0, 0), (2900, 1)]);
        // with no speaker in it, untranscribed time starts no turn
        assert!(auto_switch(&[], &[range(0.0, 5.0)], range(0.0, 5.0), &p).is_empty());
    }

    #[test]
    fn overlapping_speakers_never_cut_inside_a_word() {
        // B starts while A still talks, and A answers over B
        let words = [w(0.0, 2.0, 0), w(1.5, 4.0, 1), w(3.5, 6.0, 0), w(6.5, 9.0, 1)];
        let p = AutoParams { min_shot: t(0.5), wide: Some(2), wide_after: Some(t(1.0)), ..params() };
        let cuts = switch(&words, range(0.0, 9.5), &p);
        assert!(cuts.len() >= 2, "{cuts:?}");
        for c in cuts.iter().skip(1) {
            assert!(!words.iter().any(|x| x.start < c.time && c.time < x.end), "cut inside a word: {cuts:?}");
        }
        assert!(cuts.iter().all(|c| c.angle != 2), "talking over each other is no silence: {cuts:?}");
        // every speaker gets the picture at some point
        assert!(cuts.iter().any(|c| c.angle == 0) && cuts.iter().any(|c| c.angle == 1), "{cuts:?}");
    }

    #[test]
    fn unlabelled_words_and_empty_input() {
        let un = SpeechWord { start: t(1.0), end: t(2.0), angle: None };
        assert!(switch(&[un], range(0.0, 5.0), &params()).is_empty());
        assert!(switch(&[], range(0.0, 5.0), &params()).is_empty());
        // an unlabelled word protects itself from a cut
        let words = [w(0.0, 3.0, 0), SpeechWord { start: t(3.5), end: t(5.5), angle: None }, w(5.0, 9.0, 1)];
        let cuts = switch(&words, range(0.0, 10.0), &params());
        assert!(cuts.iter().skip(1).all(|c| !words.iter().any(|x| x.start < c.time && c.time < x.end)), "{cuts:?}");
    }

    #[test]
    fn extreme_ticks_never_panic() {
        let big = Tick::MAX;
        let low = Tick::MIN;
        let words = [
            SpeechWord { start: low, end: low + Tick(5), angle: Some(0) },
            SpeechWord { start: Tick(0), end: Tick(1), angle: Some(1) },
            SpeechWord { start: big - Tick(5), end: big, angle: Some(0) },
        ];
        let p = AutoParams { wide: Some(2), min_shot: Tick(0), wide_after: Some(Tick(1)), lead: Tick(i64::MAX / 8) };
        let cuts = switch(&words, TimeRange::from_bounds(low, big), &p);
        assert!(!cuts.is_empty());
        let unknown = [TimeRange::from_bounds(low, Tick(0)), TimeRange::from_bounds(Tick(2), big)];
        let _ = auto_switch(&words, &unknown, TimeRange::from_bounds(low, big), &p);
        let p = AutoParams { wide: None, min_shot: Tick(i64::MAX), wide_after: None, lead: Tick(i64::MAX) };
        let _ = switch(&words, TimeRange::from_bounds(low, big), &p);
        let _ = switch(&words, TimeRange::from_bounds(Tick(5), Tick(5)), &p);
    }

    #[test]
    fn the_range_bounds_the_cuts_and_the_result_is_deterministic() {
        let words = [w(0.0, 3.0, 0), w(4.0, 8.0, 1), w(9.0, 12.0, 0)];
        let a = switch(&words, range(2.0, 8.5), &params());
        assert_eq!(a.first().map(|c| c.time), Some(t(2.0)));
        assert!(a.iter().all(|c| c.time >= t(2.0) && c.time < t(8.5)));
        assert_eq!(a, switch(&words, range(2.0, 8.5), &params()));
    }
}
