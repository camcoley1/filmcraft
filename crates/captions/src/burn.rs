//! Caption layout and burn-in.
//!
//! [`overlay`] lays out the caption showing on a track at a time with the track's
//! [`CaptionStyle`] (font style, size relative to a 1080-line frame, colour, background box, outline,
//! alignment, anchor and margin; WebVTT `line:N%` and `align:` cue settings override the style)
//! and rasterises it into a small premultiplied linear-light RGBA [`Overlay`] positioned in the
//! frame. Renderers composite overlays over the finished picture.
//!
//! Captions animate at the timeline time being drawn ([`render_caption_at_time`]): a style
//! highlight colour marks the word being spoken (by its word timing when the caption has timings
//! that spell its text, else by its share of the caption's length), and a style
//! [`CaptionAnimation`] (karaoke, word pop, boxed word) animates captions with word timings.
//! Lines are laid out exactly as for a static caption and their glyphs are split per word, so
//! words never move between frames. The Program monitor and export both draw through
//! [`sequence_overlays`], so they agree.

use filmcraft_color::srgb_to_linear;
use filmcraft_project::{Caption, CaptionAlign, CaptionAnchor, CaptionAnimation, CaptionStyle, CaptionTrack, Sequence, WordTiming};
use filmcraft_time::Tick;

use filmcraft_text::{ParagraphStyle, TextStyle, layout, render};

/// Caption overlays are transient render resources, not source images. Keep one cue from
/// materialising an unbounded mask or RGBA buffer.
const MAX_OVERLAY_PIXELS: usize = 16 << 20;
const MAX_CAPTION_SIZE_1080: f32 = 256.0;
const MAX_OUTLINE_RADIUS: f32 = 64.0;

/// A rendered caption: premultiplied linear-light RGBA f32 pixels at `(x, y)` in the frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
    pub px: Vec<f32>,
}

impl Overlay {
    /// Composite over a premultiplied RGBA f32 canvas of `cw`×`ch` pixels.
    pub fn composite_onto(&self, canvas: &mut [f32], cw: usize, ch: usize) {
        for y in 0..self.h {
            let cy = self.y + y as i32;
            if cy < 0 || cy >= ch as i32 {
                continue;
            }
            for x in 0..self.w {
                let cx = self.x + x as i32;
                if cx < 0 || cx >= cw as i32 {
                    continue;
                }
                let s = &self.px[(y * self.w + x) * 4..(y * self.w + x) * 4 + 4];
                if s[3] <= 0.0 {
                    continue;
                }
                let i = (cy as usize * cw + cx as usize) * 4;
                let k = 1.0 - s[3];
                for c in 0..4 {
                    canvas[i + c] = s[c] + canvas[i + c] * k;
                }
            }
        }
    }
}

/// The caption face: the track's font family (Inter when empty or not installed) in the track's
/// font style (SemiBold when empty) at `px`.
fn caption_style(font: &str, font_style: &str, px: f32) -> TextStyle {
    let family = if font.trim().is_empty() { filmcraft_text::fonts::DEFAULT_FAMILY } else { font.trim() };
    let style = if font_style.trim().is_empty() { "SemiBold" } else { font_style.trim() };
    TextStyle { family: family.into(), style: style.into(), size: px, ..Default::default() }
}

fn lin(c: [u8; 4]) -> [f32; 4] {
    let a = c[3] as f32 / 255.0;
    [srgb_to_linear(c[0] as f32 / 255.0) * a, srgb_to_linear(c[1] as f32 / 255.0) * a, srgb_to_linear(c[2] as f32 / 255.0) * a, a]
}

/// Word-wrap one line to `max_w` pixels.
fn wrap(line: &str, ts: &TextStyle, max_w: f32) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in line.split(' ') {
        let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if !cur.is_empty() && filmcraft_text::measure(&cand, ts) > max_w {
            out.push(std::mem::take(&mut cur));
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    out.push(cur);
    out
}

/// Placement overrides from WebVTT cue settings.
fn vtt_overrides(settings: &str) -> (Option<f32>, Option<CaptionAlign>) {
    let mut line = None;
    let mut align = None;
    for kv in settings.split_whitespace() {
        let Some((k, v)) = kv.split_once(':') else { continue };
        match k {
            "line" => {
                let v = v.split(',').next().unwrap_or("");
                if let Some(p) = v.strip_suffix('%').and_then(|p| p.parse::<f32>().ok()) {
                    line = Some((p / 100.0).clamp(0.0, 1.0));
                }
            }
            "align" => {
                align = match v {
                    "start" | "left" => Some(CaptionAlign::Left),
                    "end" | "right" => Some(CaptionAlign::Right),
                    "center" | "middle" => Some(CaptionAlign::Center),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    (line, align)
}

/// Lay out and rasterise one caption for a `w`×`h` frame, statically.
pub fn render_caption(c: &Caption, style: &CaptionStyle, w: usize, h: usize) -> Option<Overlay> {
    draw(c, style, Words::Static, w, h)
}

/// Kana and CJK ideographs (the supplementary planes' too): scripts written without spaces
/// between words.
fn unspaced(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff66}'..='\u{ff9f}'
            | '\u{20000}'..='\u{2fa1f}'
            | '\u{30000}'..='\u{323af}'
    )
}

/// The words of `line` as (byte range, character count), a character being what is drawn as
/// one (a grapheme cluster: "か" with a combining dakuten is one). Any whitespace separates words
/// (a tab is laid out as a space). Japanese and Chinese have no spaces between words and nothing
/// finer is stored, so each kana or ideograph counts as one: the highlight then moves through
/// such text a character at a time.
fn word_ranges(line: &str) -> Vec<(std::ops::Range<usize>, usize)> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut out = Vec::new();
    let mut start: Option<(usize, usize)> = None; // (byte start, characters so far)
    for (b, g) in line.grapheme_indices(true) {
        let c = g.chars().next().unwrap_or(' ');
        if c.is_whitespace() || unspaced(c) {
            if let Some((s, n)) = start.take() {
                out.push((s..b, n));
            }
            if unspaced(c) {
                out.push((b..b + g.len(), 1));
            }
        } else {
            start = Some(start.map_or((b, 1), |(s, n)| (s, n + 1)));
        }
    }
    if let Some((s, n)) = start {
        out.push((s..line.len(), n));
    }
    out
}

/// The word being spoken `progress` (0 … 1) of the way through a caption of `lines`: words are
/// timed in proportion to their length (plus one for the space), as nothing finer is stored.
/// Returns (line, byte range of the word in that line).
fn spoken_word(lines: &[String], progress: f32) -> Option<(usize, std::ops::Range<usize>)> {
    let mut words: Vec<(usize, std::ops::Range<usize>, f32)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        for (r, chars) in word_ranges(l) {
            words.push((i, r, (chars + 1) as f32));
        }
    }
    let total: f32 = words.iter().map(|w| w.2).sum();
    if total <= 0.0 || !progress.is_finite() {
        return None;
    }
    let target = progress.clamp(0.0, 1.0) * total;
    let mut acc = 0.0;
    for (i, r, wt) in &words {
        acc += wt;
        if target < acc {
            return Some((*i, r.clone()));
        }
    }
    words.last().map(|(i, r, _)| (*i, r.clone()))
}

/// [`render_caption`] `progress` (0 … 1) of the way through the caption: with a highlight colour
/// in the style, the word being spoken is drawn in it (animated captions), each word timed in
/// proportion to its length. A style [`CaptionAnimation`] takes precedence: then no highlight is
/// drawn.
pub fn render_caption_at(c: &Caption, style: &CaptionStyle, w: usize, h: usize, progress: Option<f32>) -> Option<Overlay> {
    draw(c, style, progress.map_or(Words::Static, Words::Share), w, h)
}

/// [`render_caption`] at timeline time `t`, as the Program monitor and export draw it.
///
/// - A style [`CaptionAnimation`] (karaoke, word pop, boxed word) animates captions whose word
///   timings spell their text; other captions draw statically. Karaoke colours every word whose
///   start has passed, so in a pause the words already spoken stay lit and after the last word all
///   are; word pop and boxed word mark only the word being spoken (start ≤ `t` < end), so in a
///   pause none is. `highlight` is not drawn.
/// - Otherwise a highlight colour marks the word being spoken: by its word timing when the
///   caption has timings that spell its text (none in a pause, before the first word or after the
///   last, and of a word written twice only the occurrence being spoken), else by the length share
///   of [`render_caption_at`].
pub fn render_caption_at_time(c: &Caption, style: &CaptionStyle, t: Tick, w: usize, h: usize) -> Option<Overlay> {
    let words = if !style.animation.is_none() {
        if c.words_match_text() { Words::Animated(t) } else { Words::Static }
    } else if style.highlight.is_none() {
        Words::Static
    } else if c.words_match_text() {
        Words::Timed(t)
    } else if c.duration > Tick::ZERO {
        Words::Share(((t - c.start).0 as f64 / c.duration.0 as f64) as f32)
    } else {
        Words::Static
    };
    draw(c, style, words, w, h)
}

/// How a caption's words are drawn at the moment being rendered.
#[derive(Clone, Copy, Debug)]
enum Words {
    Static,
    /// The highlight on the word this share (0 … 1) of the way through the caption.
    Share(f32),
    /// The highlight on the word whose timing holds this time.
    Timed(Tick),
    /// The style's animation at this time (the caller has checked the word timings).
    Animated(Tick),
}

/// Byte ranges of the whitespace-separated words of `s` (the split of
/// [`filmcraft_project::caption_words`]).
fn word_spans(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, ch) in s.char_indices() {
        match (ch.is_whitespace(), start) {
            (true, Some(a)) => {
                out.push((a, i));
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    if let Some(a) = start {
        out.push((a, s.len()));
    }
    out
}

/// The word of `words` being spoken at `t` (start ≤ `t` < end) as (line, byte range in that line).
/// None in a pause, before the first word, after the last, or when the word is not shown.
fn timed_word(lines: &[String], words: &[WordTiming], t: Tick) -> Option<(usize, std::ops::Range<usize>)> {
    let k = words.iter().position(|w| w.start <= t && t < w.end())?;
    let mut n = 0usize;
    for (i, l) in lines.iter().enumerate() {
        let spans = word_spans(l);
        if let Some(&(a, b)) = k.checked_sub(n).and_then(|j| spans.get(j)) {
            return Some((i, a..b));
        }
        n += spans.len();
    }
    None
}

/// Left and right edge of the word at bytes `a..b` of `line`, as laid out in `l`, by advance
/// widths. Glyph origins will not do: a positioned mark or a shaped letter is drawn off its pen
/// position. Each part of the word in one direction starts at its caret (on the right in
/// right-to-left text) and ends at the next caret; where the direction may change after it, that
/// caret is somewhere else, so the part ends its own measured advance away.
fn word_extent(l: &filmcraft_text::Layout, line: &str, ts: &TextStyle, a: usize, b: usize) -> Option<(f32, f32)> {
    let row = l.lines.first()?;
    let caret = |pos: usize| row.carets.binary_search_by_key(&pos, |c| c.0).ok().and_then(|i| row.carets.get(i)).map(|c| c.1);
    let mut out: Option<(f32, f32)> = None;
    for (run, rtl) in &row.runs {
        let (s, e) = (a.max(run.start), b.min(run.end));
        if s >= e {
            continue;
        }
        let Some(from) = caret(s) else { continue };
        let to = match caret(e).filter(|_| e < run.end) {
            Some(x) => x,
            None => {
                let w = filmcraft_text::measure(line.get(s..e).unwrap_or(""), ts);
                if *rtl { from - w } else { from + w }
            }
        };
        let (x0, x1) = (from.min(to), from.max(to));
        out = Some(out.map_or((x0, x1), |(p, q)| (p.min(x0), q.max(x1))));
    }
    out
}

/// Pop scale and box pad (pixels at 1080 lines) of an animation, made safe for drawing.
fn anim_params(a: CaptionAnimation) -> (f32, f32) {
    match a {
        CaptionAnimation::WordPop { scale } if scale.is_finite() => (scale.clamp(0.5, 3.0), 0.0),
        CaptionAnimation::WordPop { .. } => (CaptionAnimation::DEFAULT_POP_SCALE, 0.0),
        CaptionAnimation::Boxed { pad, .. } if pad.is_finite() => (1.0, pad.clamp(0.0, 200.0)),
        CaptionAnimation::Boxed { .. } => (1.0, CaptionAnimation::DEFAULT_BOX_PAD),
        _ => (1.0, 0.0),
    }
}

/// The overlay's pixel grid: `w`x`h` at `(x, y)` in the frame.
#[derive(Clone, Copy)]
struct Grid {
    x: i32,
    y: i32,
    w: usize,
    h: usize,
}

/// Add the coverage of the rectangle `[x0, x1) x [y0, y1)` (anti-aliased edges) to `m`, a mask on
/// `g`.
fn fill_rect(m: &mut [f32], g: Grid, [x0, x1, y0, y1]: [f32; 4]) {
    for y in (y0.floor() as i32).max(g.y)..(y1.ceil() as i32).min(g.y + g.h as i32) {
        let fy = ((y as f32 + 1.0).min(y1) - (y as f32).max(y0)).clamp(0.0, 1.0);
        for x in (x0.floor() as i32).max(g.x)..(x1.ceil() as i32).min(g.x + g.w as i32) {
            let fx = ((x as f32 + 1.0).min(x1) - (x as f32).max(x0)).clamp(0.0, 1.0);
            let j = (y - g.y) as usize * g.w + (x - g.x) as usize;
            if let Some(v) = m.get_mut(j) {
                *v = (*v + fx * fy).min(1.0);
            }
        }
    }
}

/// The lines, of `n` laid out from `top` at `lh` each, that lie within `reach` of the overlay
/// `g`. Only these are shaped and drawn, however many lines a caption has.
fn reachable_lines(top: f32, lh: f32, n: usize, g: Grid, reach: f32) -> std::ops::Range<usize> {
    let line_at = |y: f32| (y - top) / lh;
    let end = (line_at(g.y as f32 + g.h as f32 + reach).floor().max(-1.0) + 1.0) as usize;
    let end = end.min(n);
    // a line above the overlay reaches down to its own bottom edge
    (line_at(g.y as f32 - reach - lh).ceil().max(0.0) as usize).min(end)..end
}

/// The coverage masks of one caption overlay, all the overlay's size (the optional ones empty
/// when unused).
struct Masks {
    cover: Vec<f32>,
    bg: Vec<f32>,
    hi: Vec<f32>,
    lit: Vec<f32>,
    boxm: Vec<f32>,
}

/// The caption text wrapped to `max_w`, without empty lines. (Speaker names are metadata; like
/// Premiere, they are not burned in.)
fn wrapped_lines(c: &Caption, ts: &TextStyle, max_w: f32) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for l in c.plain_lines() {
        lines.extend(wrap(l.trim(), ts, max_w));
    }
    lines.retain(|l| !l.is_empty());
    lines
}

/// The top edge of the text block: a WebVTT line override wins over the anchor.
fn block_top(line_override: Option<f32>, anchor: CaptionAnchor, margin: f32, h: f32, block_h: f32) -> f32 {
    match (line_override, anchor) {
        (Some(f), _) => (f * h).min(h - block_h),
        (None, CaptionAnchor::Top) => margin,
        (None, CaptionAnchor::Middle) => (h - block_h) / 2.0,
        (None, CaptionAnchor::Bottom) => h - margin - block_h,
    }
    .max(0.0)
    .round()
}

/// The left edge of every line for the alignment.
fn line_xs(widths: &[f32], align: CaptionAlign, w: f32, side: f32, pad_x: f32) -> Vec<f32> {
    widths
        .iter()
        .map(|&lw| match align {
            CaptionAlign::Left => side + pad_x,
            CaptionAlign::Right => w - side - pad_x - lw,
            CaptionAlign::Center => (w - lw) / 2.0,
        })
        .collect()
}

/// Composite the masks (background, box, outline, text, spoken word, karaoke) into premultiplied
/// RGBA pixels, bottom to top.
fn composite_masks(style: &CaptionStyle, outline: f32, grid: Grid, m: &Masks) -> Vec<f32> {
    let Masks { cover, bg, hi, lit, boxm } = m;
    let stroke = if outline <= 0.0 {
        Vec::new()
    } else if lit.is_empty() {
        dilate(cover, grid.w, grid.h, outline)
    } else {
        let all: Vec<f32> = cover.iter().zip(lit).map(|(a, b)| (a + b).min(1.0)).collect();
        dilate(&all, grid.w, grid.h, outline)
    };
    let (tc, bc, oc) = (lin(style.color), lin(style.background_color), lin(style.outline_color));
    let hc = style.highlight.map(lin);
    let (kc, xc) = match style.animation {
        CaptionAnimation::KaraokeHighlight { highlight_color } => (lin(highlight_color), [0.0; 4]),
        CaptionAnimation::Boxed { box_color, .. } => ([0.0; 4], lin(box_color)),
        _ => ([0.0; 4], [0.0; 4]),
    };
    let mut out = vec![0.0f32; grid.w * grid.h * 4];
    for j in 0..grid.w * grid.h {
        let mut p = [0.0f32; 4];
        let over = |p: &mut [f32; 4], c: [f32; 4], a: f32| {
            if a > 0.0 {
                for k in 0..4 {
                    p[k] = c[k] * a + p[k] * (1.0 - c[3] * a);
                }
            }
        };
        over(&mut p, bc, bg[j]);
        if let Some(&a) = boxm.get(j) {
            over(&mut p, xc, a);
        }
        if !stroke.is_empty() {
            over(&mut p, oc, stroke[j]);
        }
        // the spoken word's share of the text's coverage takes the highlight colour, in one
        // composite: antialiased edges keep the text's own coverage
        match (hc, hi.get(j).copied()) {
            (Some(hc), Some(a)) if a > 0.0 && cover[j] > 0.0 => {
                let w = (a / cover[j]).min(1.0);
                let mut c = [0.0f32; 4];
                for k in 0..4 {
                    c[k] = tc[k] * (1.0 - w) + hc[k] * w;
                }
                over(&mut p, c, cover[j]);
            }
            _ => over(&mut p, tc, cover[j]),
        }
        if let Some(&a) = lit.get(j) {
            over(&mut p, kc, a);
        }
        out[j * 4..j * 4 + 4].copy_from_slice(&p);
    }
    out
}

fn draw(c: &Caption, style: &CaptionStyle, words: Words, w: usize, h: usize) -> Option<Overlay> {
    if w == 0 || h == 0 {
        return None;
    }
    let scale = h as f32 / 1080.0;
    let px = (style.size.clamp(4.0, MAX_CAPTION_SIZE_1080) * scale).clamp(4.0f32.min(h as f32), h as f32);
    let max_w = w as f32 * 0.9;
    let ts = caption_style(&style.font, &style.font_style, px);
    let lines = wrapped_lines(c, &ts, max_w);
    if lines.is_empty() {
        return None;
    }
    let vm = filmcraft_text::fonts::face(filmcraft_text::resolve(&ts.family, &ts.style).face).metrics(px);
    let (asc, desc) = (vm.ascent, vm.descent);
    let lh = px * style.line_spacing.clamp(0.8, 4.0);
    let pad_x = (px * 0.3).round();
    let block_h = lh * lines.len() as f32;
    let (line_override, align_override) = vtt_overrides(&c.settings);
    let align = align_override.unwrap_or(style.align);
    let margin = style.margin.clamp(0.0, 0.45) * h as f32;
    let top = block_top(line_override, style.anchor, margin, h as f32, block_h);
    let side = w as f32 * 0.05;
    let widths: Vec<f32> = lines.iter().map(|l| filmcraft_text::measure(l, &ts)).collect();
    let xs = line_xs(&widths, align, w as f32, side, pad_x);
    let outline = (style.outline * scale).clamp(0.0, MAX_OUTLINE_RADIUS);
    let anim = match words {
        Words::Animated(t) => Some(t),
        _ => None,
    };
    let (pop, box_pad) = if anim.is_some() { anim_params(style.animation) } else { (1.0, 0.0) };
    let box_pad = (box_pad * scale).round();
    // room for a popped or boxed word, the same at every time so the overlay never moves: a popped
    // word grows by a share of its own width (never wider than its line) and of the font's
    // height, a boxed word by the pad
    let grow_pop = (pop - 1.0).max(0.0);
    let widest = widths.iter().copied().fold(0.0f32, f32::max);
    let extra_x = (widest * grow_pop / 2.0 + box_pad).ceil();
    let extra_y = ((asc + desc) * grow_pop + box_pad).ceil();
    let grow = outline.ceil() + 1.0;
    let bx0 = xs.iter().zip(&widths).map(|(x, _)| x - pad_x - grow - extra_x).fold(f32::MAX, f32::min).floor();
    let bx1 = xs.iter().zip(&widths).map(|(x, lw)| x + lw + pad_x + grow + extra_x).fold(f32::MIN, f32::max).ceil();
    let by0 = (top - grow - extra_y).floor();
    let by1 = (top + block_h + grow + extra_y).ceil();
    // Text can be wider than the frame (an unbroken imported WebVTT word, for example). Raster
    // only the visible intersection; `draw` receives the original coordinates and clips into it.
    // The overlay's edges keep their own names: they used to shadow `left`/`top` above, and the
    // lines were then laid out from `top - grow`, which raised the text and the box by the outline
    // grow and left the bottom margin short by that much (#3363).
    let ov_left = bx0.clamp(0.0, w as f32);
    let ov_top = by0.clamp(0.0, h as f32);
    let ov_right = bx1.clamp(0.0, w as f32);
    let ov_bottom = by1.clamp(0.0, h as f32);
    if ov_right <= ov_left || ov_bottom <= ov_top {
        return None;
    }
    let (ox, oy) = (ov_left as i32, ov_top as i32);
    let (ow, oh) = ((ov_right - ov_left) as usize, (ov_bottom - ov_top) as usize);
    if ow.checked_mul(oh).is_none_or(|pixels| pixels > MAX_OVERLAY_PIXELS) {
        // an animated caption retries statically (less room); a static one is not drawn
        return if anim.is_some() { draw(c, style, Words::Static, w, h) } else { None };
    }
    let grid = Grid { x: ox, y: oy, w: ow, h: oh };
    let mut cover = vec![0.0f32; ow * oh];
    let mut bg = vec![0.0f32; ow * oh];
    // the spoken word, drawn a second time into its own mask for the highlight colour
    let spoken = match (words, style.highlight.filter(|_| style.animation.is_none())) {
        (Words::Share(f), Some(_)) => spoken_word(&lines, f),
        (Words::Timed(t), Some(_)) => timed_word(&lines, &c.words, t),
        _ => None,
    };
    let mut hi = if spoken.is_some() { vec![0.0f32; ow * oh] } else { Vec::new() };
    // karaoke: the words already spoken; boxed: the box behind the word being spoken
    let karaoke = anim.is_some() && matches!(style.animation, CaptionAnimation::KaraokeHighlight { .. });
    let boxed = anim.is_some() && matches!(style.animation, CaptionAnimation::Boxed { .. });
    let mut lit = if karaoke { vec![0.0f32; ow * oh] } else { Vec::new() };
    let mut boxm = if boxed { vec![0.0f32; ow * oh] } else { Vec::new() };
    let draw_into = |mask: &mut Vec<f32>, l: &filmcraft_text::Layout, m: &filmcraft_text::Xform| {
        let mut mk = filmcraft_text::Mask { w: ow, h: oh, a: std::mem::take(mask) };
        render::draw(l, m, &mut mk, (ox, oy));
        *mask = mk.a;
    };
    // a line this far outside the overlay cannot reach it: it is not laid out (its words still
    // count)
    let visible = reachable_lines(top, lh, lines.len(), grid, lh + grow + extra_y);
    let mut word = if anim.is_some() { lines.iter().take(visible.start).map(|l| word_spans(l).len()).sum() } else { 0usize };
    for (i, line) in lines.iter().enumerate().take(visible.end).skip(visible.start) {
        let lt = top + lh * i as f32;
        let (Some(&lx), Some(&lw)) = (xs.get(i), widths.get(i)) else { break };
        if style.background && style.background_color[3] > 0 {
            fill_rect(&mut bg, grid, [lx - pad_x, lx + lw + pad_x, lt, lt + lh]);
        }
        let baseline = lt + (lh - (asc + desc)) / 2.0 + asc;
        let l = layout(line, &ts, &ParagraphStyle::default());
        let at = render::at(lx, baseline.round());
        let Some(now) = anim else {
            draw_into(&mut cover, &l, &at);
            if let Some((_, r)) = spoken.as_ref().filter(|(si, _)| *si == i) {
                // the word's own glyphs, where the line placed them: right-to-left lines put a
                // logically later word on the left, so its place is not a prefix width
                let wl = filmcraft_text::Layout { glyphs: l.glyphs.iter().filter(|g| r.contains(&g.cluster)).copied().collect(), ..Default::default() };
                draw_into(&mut hi, &wl, &at);
            }
            continue;
        };
        // one pass: glyphs in cluster order walked against the words (byte ranges, ascending)
        let mut by_cluster: Vec<&filmcraft_text::Glyph> = l.glyphs.iter().collect();
        by_cluster.sort_by_key(|g| g.cluster);
        let line_y = l.lines.first().map_or(0.0, |r| r.baseline);
        let mut next = 0usize;
        for (a, b) in word_spans(line) {
            while by_cluster.get(next).is_some_and(|g| g.cluster < a) {
                next += 1;
            }
            let from = next;
            while by_cluster.get(next).is_some_and(|g| g.cluster < b) {
                next += 1;
            }
            let glyphs: Vec<filmcraft_text::Glyph> = by_cluster.get(from..next).unwrap_or(&[]).iter().map(|g| **g).collect();
            if glyphs.is_empty() {
                // nothing to draw, but it is a word: the later ones keep their timings
                word += 1;
                continue;
            }
            let part = filmcraft_text::Layout { glyphs, vertical: l.vertical, ..Default::default() };
            let Some(wt) = c.words.get(word) else {
                // no timing for this word: draw it as a static caption would
                draw_into(&mut cover, &part, &at);
                continue;
            };
            word += 1;
            let spoken = wt.start <= now;
            let active = spoken && now < wt.end();
            // only the word being spoken needs its edges (word pop and boxed word)
            let edges = if active && !karaoke { word_extent(&l, line, &ts, a, b) } else { None };
            match (style.animation, edges) {
                (CaptionAnimation::KaraokeHighlight { .. }, _) if spoken => draw_into(&mut lit, &part, &at),
                (CaptionAnimation::WordPop { .. }, Some((left, right))) => {
                    // scale about the word's centre on its baseline
                    let cx = (left + right) / 2.0;
                    let m = [pop, 0.0, 0.0, pop, lx + cx * (1.0 - pop), baseline.round() + line_y * (1.0 - pop)];
                    draw_into(&mut cover, &part, &m);
                }
                (CaptionAnimation::Boxed { .. }, Some((left, right))) => {
                    fill_rect(&mut boxm, grid, [lx + left - box_pad, lx + right + box_pad, lt, lt + lh]);
                    draw_into(&mut cover, &part, &at);
                }
                _ => draw_into(&mut cover, &part, &at),
            }
        }
    }
    let masks = Masks { cover, bg, hi, lit, boxm };
    let px = composite_masks(style, outline, grid, &masks);
    Some(Overlay { x: ox, y: oy, w: ow, h: oh, px })
}

/// Upper bound on outline work for one caption: covered source pixels times disc offsets.
/// Typical captions stay far below it (1080p text with a 3 px outline is a few million); a
/// huge outline over a frame-sized block of text gets a thinner outline instead of stalling.
const MAX_OUTLINE_WORK: usize = 1 << 28;

/// The disc of radius `r`: `(dx, dy, weight)` with anti-aliased weights at the rim.
fn disc(r: f32) -> Vec<(i32, i32, f32)> {
    let ri = r.ceil() as i32;
    let mut offs = Vec::new();
    for dy in -ri..=ri {
        for dx in -ri..=ri {
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            if d <= r + 0.5 {
                offs.push((dx, dy, (r + 0.5 - d).clamp(0.0, 1.0)));
            }
        }
    }
    offs
}

/// Max-filter a coverage mask with a disc of radius `r`.
///
/// Only covered pixels contribute (the disc is symmetric, so spreading each covered pixel over
/// it gives the same maximum as gathering it at every output pixel), and the radius shrinks
/// until covered pixels times disc offsets fit [`MAX_OUTLINE_WORK`].
fn dilate(m: &[f32], w: usize, h: usize, r: f32) -> Vec<f32> {
    let covered = m.iter().filter(|&&v| v > 0.0).count();
    let mut r = r;
    let mut offs = disc(r);
    while r > 0.0 && covered.saturating_mul(offs.len()) > MAX_OUTLINE_WORK {
        r = (r - 1.0).max(0.0);
        offs = disc(r);
    }
    let mut out = vec![0.0f32; w * h];
    for sy in 0..h as i32 {
        for sx in 0..w as i32 {
            let v = m[sy as usize * w + sx as usize];
            if v <= 0.0 {
                continue;
            }
            for &(dx, dy, wgt) in &offs {
                let (x, y) = (sx + dx, sy + dy);
                if x >= 0 && y >= 0 && x < w as i32 && y < h as i32 {
                    let o = &mut out[y as usize * w + x as usize];
                    *o = o.max(v * wgt);
                }
            }
        }
    }
    out
}

/// The overlay for a caption track at timeline time `t` (None when nothing shows).
pub fn track_overlay(track: &CaptionTrack, t: Tick, w: usize, h: usize) -> Option<Overlay> {
    if !track.enabled {
        return None;
    }
    let c = track.caption_at(t)?;
    render_caption_at_time(c, &track.style, t, w, h)
}

/// Overlays of every visible caption track of a sequence at `t`, bottom track first.
pub fn sequence_overlays(seq: &Sequence, t: Tick, w: usize, h: usize) -> Vec<Overlay> {
    seq.caption_tracks.iter().rev().filter_map(|tr| track_overlay(tr, t, w, h)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use filmcraft_project::{CaptionFormat, ClipId, TrackId};

    fn cap(text: &str) -> Caption {
        Caption {
            id: ClipId(1),
            start: Tick(0),
            duration: Tick(100),
            text: text.into(),
            speaker: None,
            cue_id: None,
            settings: String::new(),
            words: Vec::new(),
        }
    }

    #[test]
    fn bottom_centre_with_box() {
        let st = CaptionStyle::default();
        let o = render_caption(&cap("Hello world"), &st, 1920, 1080).unwrap();
        // centred horizontally, in the lower part of the frame
        let cx = o.x as f32 + o.w as f32 / 2.0;
        assert!((cx - 960.0).abs() < 4.0, "centre {cx}");
        assert!(o.y > 800 && (o.y as usize + o.h) < 1080, "y {} h {}", o.y, o.h);
        // white text pixels exist and the box is dark translucent
        let mut white = 0;
        let mut boxy = 0;
        for p in o.px.chunks(4) {
            if p[3] > 0.99 && p[0] > 0.9 {
                white += 1;
            } else if p[3] > 0.7 && p[0] < 0.01 {
                boxy += 1;
            }
        }
        assert!(white > 500, "{white}");
        assert!(boxy > 1000, "{boxy}");
    }

    #[test]
    fn top_anchor_and_vtt_line() {
        let st = CaptionStyle { anchor: CaptionAnchor::Top, ..Default::default() };
        let o = render_caption(&cap("Top"), &st, 1280, 720).unwrap();
        assert!(o.y < 100);
        let mut c = cap("Line");
        c.settings = "line:50% align:start".into();
        let o = render_caption(&c, &CaptionStyle::default(), 1280, 720).unwrap();
        assert!((o.y - 360).abs() < 4, "{}", o.y);
        assert!(o.x < 120, "{}", o.x);
    }

    #[test]
    fn margin_is_a_fraction_of_frame_height() {
        // #1542: on a portrait sequence, a bottom-anchored caption with margin 0.31 sits with
        // its bottom edge 0.31 of the frame height above the bottom; the top anchor mirrors it.
        let st = CaptionStyle { anchor: CaptionAnchor::Bottom, margin: 0.31, size: 78.0, ..Default::default() };
        let o = render_caption(&cap("Hello world"), &st, 1080, 1920).unwrap();
        // the overlay pads the content by the outline grow (the default outline is 0, so by 1 px)
        let bottom = (o.y as usize + o.h) as f32;
        let expected = 1920.0 - 0.31 * 1920.0;
        assert!((bottom - expected).abs() <= 2.0, "bottom edge {bottom}, expected {expected}");
        let st = CaptionStyle { anchor: CaptionAnchor::Top, margin: 0.31, size: 78.0, ..Default::default() };
        let o = render_caption(&cap("Hello world"), &st, 1080, 1920).unwrap();
        assert!((o.y as f32 - 0.31 * 1920.0).abs() <= 2.0, "top edge {}, expected {}", o.y, 0.31 * 1920.0);
        // margin 0 and the 0.45 clamp stay inside the frame
        for margin in [0.0, 0.31, 0.45, 9.0] {
            let st = CaptionStyle { anchor: CaptionAnchor::Bottom, margin, size: 78.0, ..Default::default() };
            let o = render_caption(&cap("Hello world"), &st, 1080, 1920).unwrap();
            // the outline-grow padding plus ceil rounding may reach 2 px past the edge; the
            // composite clips it
            assert!(o.y >= 0 && o.y as usize + o.h <= 1922, "margin {margin}: y {} h {}", o.y, o.h);
        }
    }

    /// #3363: the box sits on the margin whatever the outline. The overlay's clipped edge used to
    /// shadow the computed `top`, so the lines were laid out from `top - grow` and both the text and
    /// the box rose by the outline grow. Both the text and the outline colour are transparent here,
    /// so the box is the only thing that paints and the lowest painted row is its bottom edge.
    #[test]
    fn the_box_sits_on_the_margin_whatever_the_outline() {
        for outline in [0.0f32, 2.0, 6.0] {
            let st = CaptionStyle {
                anchor: CaptionAnchor::Bottom,
                margin: 0.08,
                size: 54.0,
                outline,
                color: [255, 255, 255, 0],
                outline_color: [0, 0, 0, 0],
                background: true,
                background_color: [0, 0, 0, 255],
                ..Default::default()
            };
            let o = render_caption(&cap("Hello box"), &st, 960, 540).unwrap();
            let last = (0..o.h).rev().find(|&row| (0..o.w).any(|col| o.px[(row * o.w + col) * 4 + 3] > 0.0)).expect("the box is painted");
            let bottom = (o.y + last as i32) as f32 + 1.0;
            let want = 540.0 - 0.08 * 540.0;
            assert!((bottom - want).abs() <= 0.5, "outline {outline}: the box ends at {bottom}, the margin says {want}");
        }
    }

    #[test]
    fn a_frame_shorter_than_four_pixels_does_not_panic() {
        // The shared output-size contract allows heights from one pixel, but the font-size clamp
        // below used to take 4.0 and the frame height as its bounds and panic from one to three.
        for h in [1usize, 2, 3] {
            let o = render_caption(&cap("Short"), &CaptionStyle::default(), 1080, h);
            if let Some(o) = o {
                assert!(o.w <= 1080 && o.h <= h, "h {h}: {}x{}", o.w, o.h);
            }
        }
        // Four pixels is the shortest frame that keeps the four-pixel minimum, and it still renders.
        assert!(render_caption(&cap("Short"), &CaptionStyle::default(), 1080, 4).is_some());
    }

    #[test]
    fn wraps_and_composites() {
        let long = "word ".repeat(60);
        let o = render_caption(&cap(&long), &CaptionStyle::default(), 640, 360).unwrap();
        assert!(o.w <= 640 && o.h > 40, "{}x{}", o.w, o.h);
        let mut canvas = vec![0.0f32; 640 * 360 * 4];
        o.composite_onto(&mut canvas, 640, 360);
        assert!(canvas.chunks(4).any(|p| p[0] > 0.9));
    }

    #[test]
    fn overlay_is_clipped_to_the_frame_for_an_unbroken_word() {
        let o = render_caption(&cap(&"W".repeat(10_000)), &CaptionStyle::default(), 640, 360).unwrap();
        assert!(o.x >= 0 && o.y >= 0);
        assert!(o.w <= 640 && o.h <= 360, "{}x{}", o.w, o.h);
        assert!(o.w.checked_mul(o.h).unwrap() <= MAX_OVERLAY_PIXELS);
    }

    #[test]
    fn hostile_outline_is_bounded() {
        let st = CaptionStyle { outline: 1_000_000.0, ..Default::default() };
        let o = render_caption(&cap("Safe"), &st, 640, 360).unwrap();
        assert!(o.w <= 640 && o.h <= 360, "{}x{}", o.w, o.h);
    }

    /// The disc max-filter `dilate` used to be: every output pixel gathers every disc offset.
    fn reference_dilate(m: &[f32], w: usize, h: usize, r: f32) -> Vec<f32> {
        let offs = disc(r);
        let mut out = vec![0.0f32; w * h];
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                let mut v = 0.0f32;
                for &(dx, dy, wgt) in &offs {
                    let (sx, sy) = (x + dx, y + dy);
                    if sx >= 0 && sy >= 0 && sx < w as i32 && sy < h as i32 {
                        v = v.max(m[sy as usize * w + sx as usize] * wgt);
                    }
                }
                out[y as usize * w + x as usize] = v;
            }
        }
        out
    }

    #[test]
    fn dilate_matches_the_gathering_max_filter() {
        let (w, h) = (37, 23);
        let m: Vec<f32> = (0..w * h).map(|i| if (i * 7919) % 11 < 3 { ((i % 5) as f32 + 1.0) / 5.0 } else { 0.0 }).collect();
        for r in [0.5, 1.0, 2.3, 4.0, 9.7] {
            assert_eq!(dilate(&m, w, h, r), reference_dilate(&m, w, h, r), "radius {r}");
        }
    }

    #[test]
    fn outline_work_is_bounded() {
        // A fully covered 4K-sized mask with the largest radius would be ~10^11 disc visits.
        let (w, h) = (3840, 2160);
        let m = vec![1.0f32; w * h];
        let started = std::time::Instant::now();
        let out = dilate(&m, w, h, MAX_OUTLINE_RADIUS);
        assert!(out.iter().all(|&v| v == 1.0));
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    }

    #[test]
    fn outline_work_reduces_radius_for_a_mixed_mask() {
        // 55,536 covered pixels times the r=64 disc exceeds the work cap, so the radius shrinks
        // to roughly 39: the hole's center (50 px from its edge) stays clear, its rim does not.
        let (w, h) = (256, 256);
        let mut m = vec![1.0f32; w * h];
        for y in 78..178 {
            for x in 78..178 {
                m[y * w + x] = 0.0;
            }
        }
        let out = dilate(&m, w, h, MAX_OUTLINE_RADIUS);
        assert_eq!(out[128 * w + 128], 0.0);
        assert!(out[128 * w + 108] > 0.0);
    }

    #[test]
    fn outline_draws_around_text() {
        let st = CaptionStyle { background: false, outline: 4.0, outline_color: [255, 0, 0, 255], ..Default::default() };
        let o = render_caption(&cap("O"), &st, 1920, 1080).unwrap();
        assert!(o.px.chunks(4).any(|p| p[0] > 0.9 && p[1] < 0.05 && p[3] > 0.9), "red outline pixels");
    }

    #[test]
    fn track_font_is_used() {
        // the style's font used to be ignored (always Inter)
        let inter = render_caption(&cap("Hello world"), &CaptionStyle::default(), 1920, 1080).unwrap();
        let serif = CaptionStyle { font: "Noto Serif".into(), ..Default::default() };
        let serif = render_caption(&cap("Hello world"), &serif, 1920, 1080).unwrap();
        assert_ne!((inter.w, &inter.px), (serif.w, &serif.px), "Noto Serif renders like Inter");
        let mono = CaptionStyle { font: "jetbrains mono".into(), ..Default::default() };
        let mono = render_caption(&cap("Hello world"), &mono, 1920, 1080).unwrap();
        assert_ne!((inter.w, &inter.px), (mono.w, &mono.px), "JetBrains Mono renders like Inter");
    }

    #[test]
    fn unknown_or_empty_font_falls_back_to_inter() {
        let inter = render_caption(&cap("Hello"), &CaptionStyle::default(), 1280, 720).unwrap();
        for font in ["", "  ", "No Such Font 123"] {
            let st = CaptionStyle { font: font.into(), ..Default::default() };
            assert_eq!(render_caption(&cap("Hello"), &st, 1280, 720), Some(inter.clone()), "font {font:?}");
        }
    }

    /// A second copy of `render_caption` with the SemiBold face inlined, so an edit to the real one
    /// that nobody mirrors breaks the identity test and has to be explained. It is not a stored
    /// golden: both copies are code, so a defect they share is invisible here, which is how #3363
    /// survived 240 cases. Mirrored for the caption box settings (#3354-#3358) and for the margin fix
    /// (#3363), each time with a note saying that the difference is intended.
    #[allow(clippy::needless_range_loop)]
    fn reference_render_caption(c: &Caption, style: &CaptionStyle, w: usize, h: usize) -> Option<Overlay> {
        if w == 0 || h == 0 {
            return None;
        }
        let scale = h as f32 / 1080.0;
        let px = (style.size.clamp(4.0, MAX_CAPTION_SIZE_1080) * scale).clamp(4.0f32.min(h as f32), h as f32);
        let max_w = w as f32 * 0.9;
        let family = if style.font.trim().is_empty() { filmcraft_text::fonts::DEFAULT_FAMILY } else { style.font.trim() };
        let ts = TextStyle { family: family.into(), style: "SemiBold".into(), size: px, ..Default::default() };
        let mut lines: Vec<String> = Vec::new();
        // (speaker names are metadata; like Premiere, they are not burned in)
        for l in c.plain_lines() {
            lines.extend(wrap(l.trim(), &ts, max_w));
        }
        lines.retain(|l| !l.is_empty());
        if lines.is_empty() {
            return None;
        }
        let vm = filmcraft_text::fonts::face(filmcraft_text::resolve(&ts.family, &ts.style).face).metrics(px);
        let (asc, desc) = (vm.ascent, vm.descent);
        let lh = px * style.line_spacing.clamp(0.8, 4.0);
        let pad_x = (px * 0.3).round();
        let block_h = lh * lines.len() as f32;
        let (line_override, align_override) = vtt_overrides(&c.settings);
        let align = align_override.unwrap_or(style.align);
        let margin = style.margin.clamp(0.0, 0.45) * h as f32;
        let top = match (line_override, style.anchor) {
            (Some(f), _) => (f * h as f32).min(h as f32 - block_h),
            (None, CaptionAnchor::Top) => margin,
            (None, CaptionAnchor::Middle) => (h as f32 - block_h) / 2.0,
            (None, CaptionAnchor::Bottom) => h as f32 - margin - block_h,
        }
        .max(0.0)
        .round();
        let side = w as f32 * 0.05;
        let widths: Vec<f32> = lines.iter().map(|l| filmcraft_text::measure(l, &ts)).collect();
        let xs: Vec<f32> = widths
            .iter()
            .map(|&lw| match align {
                CaptionAlign::Left => side + pad_x,
                CaptionAlign::Right => w as f32 - side - pad_x - lw,
                CaptionAlign::Center => (w as f32 - lw) / 2.0,
            })
            .collect();
        let outline = (style.outline * scale).clamp(0.0, MAX_OUTLINE_RADIUS);
        let grow = outline.ceil() + 1.0;
        let bx0 = xs.iter().zip(&widths).map(|(x, _)| x - pad_x - grow).fold(f32::MAX, f32::min).floor();
        let bx1 = xs.iter().zip(&widths).map(|(x, lw)| x + lw + pad_x + grow).fold(f32::MIN, f32::max).ceil();
        let by0 = (top - grow).floor();
        let by1 = (top + block_h + grow).ceil();
        // Text can be wider than the frame (an unbroken imported WebVTT word, for example). Raster
        // only the visible intersection; `draw` receives the original coordinates and clips into it.
        // Mirrored at #3363: the lines used to be laid out from this shadowed `top`, which raised
        // the text and the box by the outline grow. That shift is the intended change of that fix,
        // and this copy is here so the next edit to `render_caption` has to say so out loud.
        let ov_left = bx0.clamp(0.0, w as f32);
        let ov_top = by0.clamp(0.0, h as f32);
        let ov_right = bx1.clamp(0.0, w as f32);
        let ov_bottom = by1.clamp(0.0, h as f32);
        if ov_right <= ov_left || ov_bottom <= ov_top {
            return None;
        }
        let (ox, oy) = (ov_left as i32, ov_top as i32);
        let (ow, oh) = ((ov_right - ov_left) as usize, (ov_bottom - ov_top) as usize);
        if ow.checked_mul(oh).is_none_or(|pixels| pixels > MAX_OVERLAY_PIXELS) {
            return None;
        }
        let mut cover = vec![0.0f32; ow * oh];
        let mut bg = vec![0.0f32; ow * oh];
        for (i, line) in lines.iter().enumerate() {
            let lt = top + lh * i as f32;
            if style.background && style.background_color[3] > 0 {
                let (x0, x1) = (xs[i] - pad_x, xs[i] + widths[i] + pad_x);
                let (y0, y1) = (lt, lt + lh);
                for y in (y0.floor() as i32).max(oy)..(y1.ceil() as i32).min(oy + oh as i32) {
                    let fy = ((y as f32 + 1.0).min(y1) - (y as f32).max(y0)).clamp(0.0, 1.0);
                    for x in (x0.floor() as i32).max(ox)..(x1.ceil() as i32).min(ox + ow as i32) {
                        let fx = ((x as f32 + 1.0).min(x1) - (x as f32).max(x0)).clamp(0.0, 1.0);
                        let j = (y - oy) as usize * ow + (x - ox) as usize;
                        bg[j] = (bg[j] + fx * fy).min(1.0);
                    }
                }
            }
            let baseline = lt + (lh - (asc + desc)) / 2.0 + asc;
            let l = layout(line, &ts, &ParagraphStyle::default());
            let mut m = filmcraft_text::Mask { w: ow, h: oh, a: std::mem::take(&mut cover) };
            render::draw(&l, &render::at(xs[i], baseline.round()), &mut m, (ox, oy));
            cover = m.a;
        }
        let stroke = if outline > 0.0 { dilate(&cover, ow, oh, outline) } else { Vec::new() };
        let (tc, bc, oc) = (lin(style.color), lin(style.background_color), lin(style.outline_color));
        let mut out = vec![0.0f32; ow * oh * 4];
        for j in 0..ow * oh {
            let mut p = [0.0f32; 4];
            let over = |p: &mut [f32; 4], c: [f32; 4], a: f32| {
                if a > 0.0 {
                    for k in 0..4 {
                        p[k] = c[k] * a + p[k] * (1.0 - c[3] * a);
                    }
                }
            };
            over(&mut p, bc, bg[j]);
            if !stroke.is_empty() {
                over(&mut p, oc, stroke[j]);
            }
            over(&mut p, tc, cover[j]);
            out[j * 4..j * 4 + 4].copy_from_slice(&p);
        }
        Some(Overlay { x: ox, y: oy, w: ow, h: oh, px: out })
    }

    /// Styles and captions existing projects use, at the frame sizes they are drawn at.
    fn reference_cases() -> Vec<(Caption, CaptionStyle, usize, usize)> {
        let (long, unbroken) = ("word ".repeat(40), "x".repeat(300));
        let texts = ["Hello world", "Two\nlines here", long.as_str(), unbroken.as_str(), "<i>Styled</i> &amp; done"];
        let styles = [
            CaptionStyle::default(),
            CaptionStyle { anchor: CaptionAnchor::Top, align: CaptionAlign::Left, size: 40.0, ..Default::default() },
            CaptionStyle { anchor: CaptionAnchor::Middle, align: CaptionAlign::Right, line_spacing: 1.6, ..Default::default() },
            CaptionStyle { outline: 3.0, background_color: [20, 40, 200, 128], margin: 0.31, ..Default::default() },
            CaptionStyle { background: false, font: "Noto Serif".into(), ..Default::default() },
            CaptionStyle { size: 200.0, margin: 0.0, anchor: CaptionAnchor::Top, ..Default::default() },
        ];
        let mut out = Vec::new();
        for (w, h) in [(1920, 1080), (1280, 720), (1080, 1920), (640, 360)] {
            for st in &styles {
                for t in texts {
                    let mut c = cap(t);
                    out.push((c.clone(), st.clone(), w, h));
                    c.settings = "line:30% align:end".into();
                    out.push((c, st.clone(), w, h));
                }
            }
        }
        out
    }

    #[test]
    fn default_style_renders_like_the_reference() {
        for (c, st, w, h) in reference_cases() {
            assert_eq!(render_caption(&c, &st, w, h), reference_render_caption(&c, &st, w, h), "{:?} {w}x{h} {st:?}", c.text);
        }
    }

    #[test]
    fn font_style_is_used() {
        // two styles of one family differ; an empty style is the default SemiBold
        let semi = render_caption(&cap("Hello world"), &CaptionStyle::default(), 1920, 1080).unwrap();
        for style in ["Regular", "Bold"] {
            let st = CaptionStyle { font_style: style.into(), ..Default::default() };
            let o = render_caption(&cap("Hello world"), &st, 1920, 1080).unwrap();
            assert_ne!((o.w, &o.px), (semi.w, &semi.px), "{style} renders like SemiBold");
        }
        let empty = CaptionStyle { font_style: " ".into(), ..Default::default() };
        assert_eq!(render_caption(&cap("Hello world"), &empty, 1920, 1080), Some(semi.clone()));
        // a style the family lacks falls back to the nearest weight, like graphic text
        let missing = CaptionStyle { font_style: "No Such Style".into(), ..Default::default() };
        assert!(render_caption(&cap("Hello world"), &missing, 1920, 1080).is_some());
    }

    /// Words are split on any whitespace (a tab too), and unspaced scripts a character at a time.
    #[test]
    fn words_split_on_whitespace_and_unspaced_scripts() {
        let lines = |s: &str| vec![s.to_string()];
        assert_eq!(spoken_word(&lines("one\ttwo"), 0.25), Some((0, 0..3)));
        assert_eq!(spoken_word(&lines("one\ttwo"), 0.75), Some((0, 4..7)));
        let ja = "\u{4eca}\u{65e5}\u{306f}";
        assert_eq!(spoken_word(&lines(ja), 0.1), Some((0, 0..3)));
        assert_eq!(spoken_word(&lines(ja), 0.9), Some((0, 6..9)));
        assert_eq!(word_ranges("a  b\u{3000}c"), vec![(0..1, 1), (3..4, 1), (7..8, 1)]);
        assert_eq!(word_ranges(""), vec![]);
        assert_eq!(word_ranges(" \t "), vec![]);
    }

    /// Ideographs outside the Basic Multilingual Plane are timed one at a time, like the others.
    #[test]
    fn supplementary_ideographs_are_timed_one_at_a_time() {
        let line = vec!["\u{20bb7}\u{20bb7}\u{91ce}".to_string()];
        assert_eq!(spoken_word(&line, 0.4), Some((0, 4..8)));
        assert_eq!(word_ranges("\u{20bb7}\u{20bb7}"), vec![(0..4, 1), (4..8, 1)]);
    }

    /// A combining mark stays with its base: "が" and "か" + U+3099 are one character each, so the
    /// same progress highlights the same "は" in both spellings.
    #[test]
    fn a_combining_mark_is_timed_with_its_base() {
        for text in ["\u{304c}\u{306f}", "\u{304b}\u{3099}\u{306f}"] {
            let line = vec![text.to_string()];
            let (_, r) = spoken_word(&line, 0.6).unwrap_or_default();
            assert_eq!(text.get(r), Some("\u{306f}"), "{text:?}");
        }
        // in spaced text too: an accent written as a combining mark counts once
        assert_eq!(word_ranges("cafe\u{301} au"), vec![(0..6, 4), (7..9, 2)]);
    }

    /// A highlight in the text's own colour draws exactly what plain captions draw: the word's
    /// edges are not composited twice.
    #[test]
    fn a_highlight_in_the_text_colour_changes_nothing() {
        let c = cap("one two three");
        let plain = CaptionStyle { background: false, outline: 0.0, ..Default::default() };
        let same = CaptionStyle { highlight: Some(plain.color), ..plain.clone() };
        assert_eq!(render_caption_at(&c, &same, 1280, 720, Some(0.5)), render_caption(&c, &plain, 1280, 720));
    }

    /// In a right-to-left line the logically last word is drawn on the left: the highlight
    /// follows the word as drawn, not its logical position.
    #[test]
    fn the_highlight_follows_right_to_left_text() {
        let c = cap("\u{5e9}\u{5dc}\u{5d5}\u{5dd} \u{5e2}\u{5d5}\u{5dc}\u{5dd}");
        let st = CaptionStyle { background: false, highlight: Some([255, 200, 0, 255]), ..Default::default() };
        let o = render_caption_at(&c, &st, 1280, 720, Some(0.9)).unwrap();
        let cols = |hl: bool| -> Vec<usize> {
            (0..o.w * o.h).filter(|j| o.px[j * 4 + 3] > 0.5 && (o.px[j * 4 + 2] < 0.5 * o.px[j * 4]) == hl).map(|j| j % o.w).collect()
        };
        let (hl, rest) = (cols(true), cols(false));
        assert!(!hl.is_empty() && !rest.is_empty());
        let mean = |v: &[usize]| v.iter().sum::<usize>() as f64 / v.len() as f64;
        assert!(mean(&hl) < mean(&rest), "the last word of a Hebrew line is on its left");
    }

    /// Animated captions: with a highlight colour the word being spoken
    /// is drawn in it, moving through the caption as it plays; without one nothing changes.
    #[test]
    fn the_spoken_word_is_highlighted_as_the_caption_plays() {
        let c = cap("one two three four");
        let plain = CaptionStyle { background: false, ..Default::default() };
        let animated = CaptionStyle { highlight: Some([255, 200, 0, 255]), ..plain.clone() };
        let (w, h) = (1280, 720);
        assert_eq!(render_caption_at(&c, &plain, w, h, Some(0.5)), render_caption(&c, &plain, w, h), "no colour: plain captions");
        let yellow =
            |o: &Overlay| -> Vec<usize> { (0..o.w * o.h).filter(|j| o.px[j * 4 + 3] > 0.5 && o.px[j * 4 + 2] < 0.5 * o.px[j * 4]).map(|j| j % o.w).collect() };
        let early = render_caption_at(&c, &animated, w, h, Some(0.05)).unwrap();
        let late = render_caption_at(&c, &animated, w, h, Some(0.95)).unwrap();
        let (e, l) = (yellow(&early), yellow(&late));
        assert!(!e.is_empty() && !l.is_empty(), "a word is highlighted");
        let mean = |v: &[usize]| v.iter().sum::<usize>() as f32 / v.len() as f32;
        assert!(mean(&e) + 40.0 < mean(&l), "the highlight moves right as the caption plays");
        // the coloured word covers the word itself: no white of it shows beside the highlight
        // (it was drawn a space to the left)
        let white_right_of =
            |o: &Overlay, x0: usize| (0..o.w * o.h).filter(|j| j % o.w > x0 && o.px[j * 4 + 3] > 0.5 && o.px[j * 4 + 2] > 0.8 * o.px[j * 4]).count();
        let last_x = *l.iter().max().unwrap();
        assert_eq!(white_right_of(&late, last_x + 2), 0, "the last word is entirely highlighted");
        assert_eq!(spoken_word(&["one two".into()], 0.0), Some((0, 0..3)));
        assert_eq!(spoken_word(&["one two".into()], 1.0), Some((0, 4..7)));
        assert_eq!(spoken_word(&["one".into(), "two".into()], 0.99), Some((1, 0..3)));
        for f in [f32::NAN, f32::INFINITY, -1.0, 2.0] {
            let _ = render_caption_at(&c, &animated, w, h, Some(f));
        }
        assert_eq!(spoken_word(&[], 0.5), None);
        assert_eq!(spoken_word(&["  ".into()], 0.5), None);
    }

    use filmcraft_project::{CaptionAnimation, WordTiming};

    /// "aaaa bbbb" with "aaaa" spoken over 0..10 and "bbbb" over 50..60.
    fn timed() -> Caption {
        let mut c = cap("aaaa bbbb");
        c.words = vec![WordTiming::new(Tick(0), Tick(10), "aaaa"), WordTiming::new(Tick(50), Tick(10), "bbbb")];
        c
    }

    fn style(animation: CaptionAnimation) -> CaptionStyle {
        CaptionStyle { background: false, animation, ..Default::default() }
    }

    const YELLOW: [u8; 4] = [255, 255, 0, 255];

    /// Mean x (in frame pixels) of the overlay pixels `pick` accepts, and how many there are.
    fn centroid(o: &Overlay, pick: impl Fn(&[f32]) -> bool) -> (f32, usize) {
        let (mut sx, mut n) = (0.0f32, 0usize);
        for (j, p) in o.px.chunks(4).enumerate() {
            if pick(p) {
                sx += (o.x + (j % o.w) as i32) as f32;
                n += 1;
            }
        }
        (if n > 0 { sx / n as f32 } else { f32::NAN }, n)
    }

    fn yellow(p: &[f32]) -> bool {
        p[3] > 0.9 && p[0] > 0.9 && p[1] > 0.9 && p[2] < 0.1
    }

    fn white(p: &[f32]) -> bool {
        p[3] > 0.9 && p[0] > 0.9 && p[1] > 0.9 && p[2] > 0.9
    }

    #[test]
    fn karaoke_colours_the_words_already_spoken() {
        let st = style(CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW });
        // before the first word: nothing highlighted
        let before = render_caption_at_time(&timed(), &st, Tick(-1), 1920, 1080).unwrap();
        assert_eq!(centroid(&before, yellow).1, 0);
        // during the first word: the left word is yellow, the right word white
        let first = render_caption_at_time(&timed(), &st, Tick(5), 1920, 1080).unwrap();
        let (yx, yn) = centroid(&first, yellow);
        let (wx, wn) = centroid(&first, white);
        assert!(yn > 200 && wn > 200, "yellow {yn} white {wn}");
        assert!(yx < 960.0 && wx > 960.0, "yellow at {yx}, white at {wx}");
        // in the pause between words the first stays lit
        let pause = render_caption_at_time(&timed(), &st, Tick(30), 1920, 1080).unwrap();
        assert_eq!(pause, first);
        // after the second word starts both are lit
        let both = render_caption_at_time(&timed(), &st, Tick(55), 1920, 1080).unwrap();
        assert_eq!(centroid(&both, white).1, 0);
        assert!(centroid(&both, yellow).1 > yn + 200);
        // the overlay never moves or resizes, and the static render has no highlight
        for o in [&before, &both] {
            assert_eq!((o.x, o.y, o.w, o.h), (first.x, first.y, first.w, first.h));
        }
        let stat = render_caption(&timed(), &st, 1920, 1080).unwrap();
        assert_eq!(centroid(&stat, yellow).1, 0);
    }

    #[test]
    fn per_word_glyphs_sit_exactly_where_the_static_line_puts_them() {
        // karaoke in the text colour must draw the same pixels as a static caption
        for t in [-1, 5, 30, 55] {
            let st =
                CaptionStyle { outline: 3.0, animation: CaptionAnimation::KaraokeHighlight { highlight_color: [255, 255, 255, 255] }, ..Default::default() };
            let animated = render_caption_at_time(&timed(), &st, Tick(t), 1280, 720).unwrap();
            let stat = render_caption(&timed(), &CaptionStyle { outline: 3.0, ..Default::default() }, 1280, 720).unwrap();
            assert_eq!((animated.x, animated.y, animated.w, animated.h), (stat.x, stat.y, stat.w, stat.h));
            let diff = animated.px.iter().zip(&stat.px).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(diff < 1e-5, "t {t}: max difference {diff}");
        }
    }

    #[test]
    fn word_pop_enlarges_only_the_word_being_spoken() {
        let st = style(CaptionAnimation::WordPop { scale: 1.5 });
        // the caption is centred in the 1920 wide frame
        let c = 960.0f32;
        // ink pixels, and the pixels of the region well clear of one word
        let ink = |o: &Overlay| o.px.chunks(4).filter(|p| p[3] > 0.5).count();
        let region = |o: &Overlay, left: bool| -> Vec<f32> {
            o.px.chunks(4)
                .enumerate()
                .filter(|(j, _)| {
                    let x = (o.x + (j % o.w) as i32) as f32;
                    if left { x < c - 70.0 } else { x > c + 70.0 }
                })
                .flat_map(|(_, p)| p.to_vec())
                .collect()
        };
        let pause = render_caption_at_time(&timed(), &st, Tick(30), 1920, 1080).unwrap();
        let first = render_caption_at_time(&timed(), &st, Tick(5), 1920, 1080).unwrap();
        let second = render_caption_at_time(&timed(), &st, Tick(55), 1920, 1080).unwrap();
        assert_eq!((first.x, first.y, first.w, first.h), (pause.x, pause.y, pause.w, pause.h), "same overlay box at every time");
        // a word drawn 1.5 times larger has about 2.25 times the ink: the total grows by more
        // than half of the pause total (two words of similar size)
        let p0 = ink(&pause) as f32;
        assert!(ink(&first) as f32 > p0 * 1.5, "{} vs {p0}", ink(&first));
        assert!(ink(&second) as f32 > p0 * 1.5, "{} vs {p0}", ink(&second));
        // the word not being spoken is untouched
        assert_eq!(region(&first, false), region(&pause, false));
        assert_eq!(region(&second, true), region(&pause, true));
        // the pop is centred on the word: its ink centroid stays put
        let (c0, _) = centroid(&pause, |p| p[3] > 0.5);
        let (c1, _) = centroid(&first, |p| p[3] > 0.5);
        assert!(c1 < c0, "the left word grew: {c1} < {c0}");
        // the popped word stays inside the overlay
        let mut canvas = vec![0.0f32; 1920 * 1080 * 4];
        first.composite_onto(&mut canvas, 1920, 1080);
        let edge = |o: &Overlay| (0..o.h).any(|y| o.px[(y * o.w) * 4 + 3] > 0.01 || o.px[(y * o.w + o.w - 1) * 4 + 3] > 0.01);
        assert!(!edge(&first), "ink touches the overlay edge");
    }

    #[test]
    fn boxed_draws_a_box_behind_the_word_being_spoken() {
        let red = [255, 0, 0, 255];
        let st = style(CaptionAnimation::Boxed { box_color: red, pad: 8.0 });
        let is_red = |p: &[f32]| p[3] > 0.9 && p[0] > 0.9 && p[1] < 0.05 && p[2] < 0.05;
        let pause = render_caption_at_time(&timed(), &st, Tick(30), 1920, 1080).unwrap();
        assert_eq!(centroid(&pause, is_red).1, 0, "no box between words");
        let first = render_caption_at_time(&timed(), &st, Tick(5), 1920, 1080).unwrap();
        let second = render_caption_at_time(&timed(), &st, Tick(55), 1920, 1080).unwrap();
        let (x1, n1) = centroid(&first, is_red);
        let (x2, n2) = centroid(&second, is_red);
        assert!(n1 > 1000 && n2 > 1000, "{n1} {n2}");
        assert!(x1 < 960.0 && x2 > 960.0, "{x1} {x2}");
        // the text stays white over the box
        assert!(centroid(&first, white).1 > 200);
        // after the last word nothing is boxed
        let after = render_caption_at_time(&timed(), &st, Tick(90), 1920, 1080).unwrap();
        assert_eq!(centroid(&after, is_red).1, 0);
    }

    #[test]
    fn captions_without_matching_words_draw_statically() {
        let st = style(CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW });
        let stat = render_caption(&cap("aaaa bbbb"), &st, 1920, 1080).unwrap();
        // no words
        assert_eq!(render_caption_at_time(&cap("aaaa bbbb"), &st, Tick(5), 1920, 1080).unwrap(), stat);
        // words that no longer spell the text (a corrupt or hand-edited project)
        let mut c = timed();
        c.text = "aaaa cccc".into();
        let stat = render_caption(&c, &st, 1920, 1080).unwrap();
        assert_eq!(render_caption_at_time(&c, &st, Tick(55), 1920, 1080).unwrap(), stat);
        // and no animation means static whatever the words
        let plain = CaptionStyle { background: false, ..Default::default() };
        assert_eq!(render_caption_at_time(&timed(), &plain, Tick(5), 1920, 1080), render_caption(&timed(), &plain, 1920, 1080));
    }

    #[test]
    fn multi_line_words_map_across_wrapped_lines() {
        // eight words wrapped on a narrow frame: the highlight walks down the lines in order
        let text = "one two three four five six seven eight";
        let mut c = cap(text);
        c.words = text.split(' ').enumerate().map(|(i, w)| WordTiming::new(Tick(i as i64 * 10), Tick(10), w)).collect();
        let st = CaptionStyle { size: 90.0, ..style(CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW }) };
        let mut last = 0;
        for i in 0..8 {
            let o = render_caption_at_time(&c, &st, Tick(i * 10 + 5), 480, 360).unwrap();
            let n = centroid(&o, yellow).1;
            assert!(n > last, "word {i}: {n} lit pixels after {last}");
            last = n;
        }
        assert!(centroid(&render_caption_at_time(&c, &st, Tick(75), 480, 360).unwrap(), white).1 == 0);
    }

    #[test]
    fn hostile_animation_values_do_not_panic() {
        let mut c = timed();
        c.words[0] = WordTiming::new(Tick(i64::MIN), Tick(i64::MIN), "aaaa");
        c.words[1] = WordTiming::new(Tick(i64::MAX), Tick(i64::MAX), "bbbb");
        for a in [
            CaptionAnimation::WordPop { scale: f32::NAN },
            CaptionAnimation::WordPop { scale: f32::INFINITY },
            CaptionAnimation::WordPop { scale: -4.0 },
            CaptionAnimation::Boxed { box_color: [1, 2, 3, 4], pad: f32::NAN },
            CaptionAnimation::Boxed { box_color: [1, 2, 3, 4], pad: 1e30 },
            CaptionAnimation::KaraokeHighlight { highlight_color: [0, 0, 0, 0] },
        ] {
            let st = CaptionStyle { animation: a, outline: 2.0, ..Default::default() };
            for t in [Tick::MIN, Tick(0), Tick(5), Tick::MAX] {
                let r = std::panic::catch_unwind(|| render_caption_at_time(&c, &st, t, 64, 36));
                assert!(r.is_ok(), "{a:?} at {t:?}");
            }
        }
    }

    #[test]
    fn sequence_overlays_animate_with_time() {
        // the one path the Program monitor and export share
        let mut tr = CaptionTrack::new(TrackId(1), "S".into(), CaptionFormat::Subtitle);
        tr.style = style(CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW });
        tr.captions.push(timed());
        let a = track_overlay(&tr, Tick(5), 1920, 1080).unwrap();
        let b = track_overlay(&tr, Tick(55), 1920, 1080).unwrap();
        assert_ne!(a, b);
        assert_eq!(a, render_caption_at_time(&timed(), &tr.style, Tick(5), 1920, 1080).unwrap());
    }

    /// `text` with one 10-tick word every 20 ticks, every word timed.
    fn spelled(text: &str) -> Caption {
        let mut c = cap(text);
        c.words = filmcraft_project::caption_words(text).into_iter().enumerate().map(|(i, w)| WordTiming::new(Tick(i as i64 * 20), Tick(10), w)).collect();
        c.duration = Tick(c.words.len() as i64 * 20 + 20);
        c
    }

    /// No ink within `n` pixels of the overlay's edges, except edges on the edge of the `fw`x`fh`
    /// frame (an overlay is clipped to the frame, and what lies outside it never shows).
    fn clear_edges(o: &Overlay, n: usize, fw: usize, fh: usize) -> bool {
        let (l, t) = (o.x <= 0, o.y <= 0);
        let (r, b) = (o.x + o.w as i32 >= fw as i32, o.y + o.h as i32 >= fh as i32);
        (0..o.h).all(|y| {
            (0..o.w).all(|x| {
                let edge = (x < n && !l) || (y < n && !t) || (x + n >= o.w && !r) || (y + n >= o.h && !b);
                !edge || o.px.get((y * o.w + x) * 4 + 3).is_none_or(|a| *a < 0.01)
            })
        })
    }

    #[test]
    fn huge_captions_render_in_bounded_memory_or_decline() {
        let (w, h) = (1080usize, 1920usize);
        let words20k = (0..20_000).map(|i| format!("w{i}")).collect::<Vec<_>>().join("\n");
        let one_line_words = "ab ".repeat(33_333);
        let one_word = "x".repeat(100_000);
        for text in [words20k.as_str(), one_line_words.as_str(), one_word.as_str()] {
            let c = spelled(text);
            for animation in [
                CaptionAnimation::None,
                CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW },
                CaptionAnimation::WordPop { scale: 3.0 },
                CaptionAnimation::Boxed { box_color: [255, 0, 0, 255], pad: 200.0 },
            ] {
                let st = CaptionStyle { animation, outline: 4.0, ..Default::default() };
                let r = std::panic::catch_unwind(|| render_caption_at_time(&c, &st, Tick(30), w, h));
                let o = r.unwrap_or_else(|_| panic!("{animation:?} panicked"));
                if let Some(o) = o {
                    // every mask is the overlay's size, and that never leaves the frame
                    assert!(o.px.len() == o.w * o.h * 4 && o.w * o.h <= MAX_OVERLAY_PIXELS);
                    assert!(o.x >= 0 && o.x as usize + o.w <= w, "{animation:?}: x {} w {}", o.x, o.w);
                    assert!(o.y >= 0 && o.y as usize + o.h <= h, "{animation:?}: y {} h {}", o.y, o.h);
                }
            }
        }
        // a static caption is clipped to the frame plus the outline room
        let st = CaptionStyle { outline: 4.0, ..Default::default() };
        let o = render_caption(&spelled(&words20k), &st, w, h).unwrap();
        // the outline is 4 px at 1080 lines, so 7.1 px at 1920: 8 px of room plus 1
        let grow = (4.0f32 * h as f32 / 1080.0).ceil() as i32 + 1;
        assert!(o.x >= -grow && o.y >= -grow && o.x + o.w as i32 <= w as i32 + grow && o.y + o.h as i32 <= h as i32 + grow, "{} {} {} {}", o.x, o.y, o.w, o.h);
    }

    /// The lines shaped and drawn depend on the overlay, not on how many lines the caption has,
    /// and they are all of those that touch it.
    #[test]
    fn only_lines_near_the_overlay_are_laid_out() {
        let g = Grid { x: 0, y: 0, w: 1080, h: 1920 };
        let (lh, reach) = (120.0f32, 130.0f32);
        for top in [0.0f32, 700.0, -90_000.0] {
            let some = reachable_lines(top, lh, 20_000, g, reach);
            assert_eq!(some, reachable_lines(top, lh, 2_000_000, g, reach), "top {top}");
            assert!(some.len() as f32 <= (g.h as f32 + 2.0 * reach + lh) / lh + 1.0, "top {top}: {some:?}");
            let touching: Vec<usize> = (0..20_000).filter(|&i| top + lh * i as f32 <= g.h as f32 && top + lh * (i + 1) as f32 >= 0.0).collect();
            assert!(!touching.is_empty() && touching.iter().all(|i| some.contains(i)), "top {top}: {some:?}");
        }
        // short captions and captions wholly off the overlay
        assert_eq!(reachable_lines(0.0, lh, 2, g, reach), 0..2);
        assert!(reachable_lines(50_000.0, lh, 5, g, reach).is_empty());
        assert!(reachable_lines(-50_000.0, lh, 5, g, reach).is_empty());
    }

    #[test]
    fn word_pop_never_clips_a_long_word() {
        // one long word per line, the usual 9:16 short-video layout
        let c = spelled("Unbelievable\nIncredible\nExtraordinary");
        for scale in [1.25, 3.0] {
            let st = style(CaptionAnimation::WordPop { scale });
            let still = render_caption_at_time(&c, &st, Tick(-1), 1080, 1920).unwrap();
            for t in [5, 25, 45] {
                let o = render_caption_at_time(&c, &st, Tick(t), 1080, 1920).unwrap();
                assert_eq!((o.x, o.y, o.w, o.h), (still.x, still.y, still.w, still.h), "the overlay never moves");
                assert!(clear_edges(&o, 1, 1080, 1920), "pop {scale} at {t}: ink on an overlay edge inside the frame");
                // the popped word really is larger
                let ink = |o: &Overlay| o.px.chunks(4).filter(|p| p[3] > 0.5).count();
                assert!(ink(&o) > ink(&still), "pop {scale} at {t}");
            }
        }
    }

    #[test]
    fn words_left_without_timings_draw_statically() {
        // bypass the word check: three words shown, two timed
        let mut c = timed();
        c.text = "aaaa bbbb cccc".into();
        let white = CaptionAnimation::KaraokeHighlight { highlight_color: [255, 255, 255, 255] };
        let st = CaptionStyle { animation: white, ..Default::default() };
        let stat = render_caption(&c, &CaptionStyle::default(), 1920, 1080).unwrap();
        for t in [-1, 5, 55] {
            let o = draw(&c, &st, Words::Animated(Tick(t)), 1920, 1080).unwrap();
            assert_eq!((o.x, o.y, o.w, o.h), (stat.x, stat.y, stat.w, stat.h));
            let diff = o.px.iter().zip(&stat.px).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(diff < 1e-5, "t {t}: the untimed word must still be drawn ({diff})");
        }
        // and a word list longer than the text never reaches past the words that are shown
        let mut c = timed();
        c.words.push(WordTiming::new(Tick(70), Tick(10), "extra"));
        assert!(std::panic::catch_unwind(|| draw(&c, &st, Words::Animated(Tick(75)), 1920, 1080)).is_ok());
    }

    #[test]
    fn word_extents_from_glyphs_match_measured_widths() {
        // the boxed word's box is the measured word plus the pad on each side, for an inner word
        // and for the last word of a line
        let c = spelled("alpha bravo charlie");
        let st = style(CaptionAnimation::Boxed { box_color: [255, 0, 0, 255], pad: 0.0 });
        let ts = caption_style("Inter", "SemiBold", 54.0);
        for (k, word) in ["bravo", "charlie"].iter().enumerate() {
            let o = render_caption_at_time(&c, &st, Tick((k as i64 + 1) * 20 + 5), 1920, 1080).unwrap();
            let red: Vec<usize> = o.px.chunks(4).enumerate().filter(|(_, p)| p[3] > 0.5 && p[0] > 0.5 && p[1] < 0.1).map(|(j, _)| j % o.w).collect();
            let (x0, x1) = (red.iter().min().copied().unwrap(), red.iter().max().copied().unwrap());
            let box_w = (x1 - x0 + 1) as f32;
            let want = filmcraft_text::measure(word, &ts);
            assert!((box_w - want).abs() <= 2.0, "{word}: box {box_w} vs measured {want}");
        }
    }

    /// Leftmost and rightmost frame columns of the pixels `pick` accepts (pixel index, pixel).
    fn columns(o: &Overlay, pick: impl Fn(usize, &[f32]) -> bool) -> (f32, f32) {
        let xs: Vec<usize> = o.px.chunks(4).enumerate().filter(|(j, p)| pick(*j, p)).map(|(j, _)| j % o.w).collect();
        let edge = |x: Option<&usize>| (o.x + *x.expect("pixels") as i32) as f32;
        (edge(xs.iter().min()), edge(xs.iter().max()) + 1.0)
    }

    /// Accents no single character carries, Hebrew points, Arabic marks and mixed directions:
    /// glyphs are drawn off their pen positions, or right to left.
    const POSITIONED: [&str; 5] = [
        "max\u{301} x\u{302}\u{323}ray q\u{308} end",
        "\u{5e9}\u{5c1}\u{5b8}\u{5dc}\u{5d5}\u{5b9}\u{5dd} \u{5e2}\u{5d5}\u{5b9}\u{5dc}\u{5b8}\u{5dd} \u{5d8}\u{5d5}\u{5b9}\u{5d1}",
        "\u{645}\u{64e}\u{631}\u{652}\u{62d}\u{64e}\u{628}\u{64b}\u{627} \u{64a}\u{64e}\u{627} \u{639}\u{64e}\u{627}\u{644}\u{64e}\u{645}",
        "one \u{5e9}\u{5dc}\u{5d5}\u{5dd} two",
        "abc (\u{5e9}\u{5dc}\u{5d5}\u{5dd}) 12",
    ];

    /// The box of each word is as wide as the word's advance, and the boxes of a line's words lie
    /// side by side, whatever the script.
    #[test]
    fn boxed_words_span_their_advance_in_every_script() {
        let ts = caption_style("Inter", "SemiBold", 54.0);
        let st = style(CaptionAnimation::Boxed { box_color: [255, 0, 0, 255], pad: 0.0 });
        for text in POSITIONED {
            let c = spelled(text);
            let mut boxes = Vec::new();
            for (k, w) in c.words.iter().enumerate() {
                let o = render_caption_at_time(&c, &st, w.start, 1920, 1080).unwrap();
                let (x0, x1) = columns(&o, |_, p| p[3] > 0.5 && p[0] > 0.5 && p[1] < 0.1);
                let want = filmcraft_text::measure(&w.text, &ts);
                assert!((x1 - x0 - want).abs() <= 2.0, "{text:?} word {k}: box {x0}..{x1}, advance {want}");
                boxes.push((x0, x1));
            }
            boxes.sort_by(|a, b| a.0.total_cmp(&b.0));
            assert!(boxes.windows(2).all(|b| b[0].1 < b[1].0), "{text:?}: a gap between words: {boxes:?}");
        }
    }

    /// A popped word grows about the middle of its advance: its ink lands where scaling the
    /// unpopped ink about that point puts it.
    #[test]
    fn popped_words_grow_about_their_centre_in_every_script() {
        let ts = caption_style("Inter", "SemiBold", 54.0);
        let pop = 1.2;
        let mark = CaptionStyle { background: false, highlight: Some(YELLOW), ..Default::default() };
        for text in POSITIONED {
            let c = spelled(text);
            let boxed = style(CaptionAnimation::Boxed { box_color: [255, 0, 0, 255], pad: 0.0 });
            let popped = style(CaptionAnimation::WordPop { scale: pop });
            let still = render_caption_at_time(&c, &popped, Tick(-1), 1920, 1080).unwrap();
            for (k, w) in c.words.iter().enumerate() {
                let at = |st: &CaptionStyle| render_caption_at_time(&c, st, w.start, 1920, 1080).unwrap();
                let (b0, b1) = columns(&at(&boxed), |_, p| p[3] > 0.5 && p[0] > 0.5 && p[1] < 0.1);
                assert!((b1 - b0 - filmcraft_text::measure(&w.text, &ts)).abs() <= 2.0);
                let cx = (b0 + b1) / 2.0;
                let (i0, i1) = columns(&at(&mark), |_, p| p[3] > 0.5 && p[2] < 0.5 * p[0]);
                let (g0, g1) = columns(&at(&popped), |j, p| (p[3] - still.px[j * 4 + 3]).abs() > 0.3);
                let scaled = |x: f32| cx + (x - cx) * pop;
                assert!(
                    (g0 - scaled(i0)).abs() <= 4.0 && (g1 - scaled(i1)).abs() <= 4.0,
                    "{text:?} word {k}: grew to {g0}..{g1}, not {}..{}",
                    scaled(i0),
                    scaled(i1)
                );
            }
        }
    }

    fn highlighted(o: &Overlay) -> (f32, usize) {
        centroid(o, yellow)
    }

    /// The highlight colour with word timings marks only the word being spoken: not the words
    /// already spoken (karaoke does that), and none in a pause.
    #[test]
    fn timed_highlight_marks_only_the_current_word() {
        let st = CaptionStyle { background: false, highlight: Some(YELLOW), ..Default::default() };
        let first = render_caption_at_time(&timed(), &st, Tick(5), 1920, 1080).unwrap();
        let (x, n) = highlighted(&first);
        assert!(n > 200 && x < 960.0, "{n} at {x}");
        assert!(centroid(&first, white).1 > 200, "the other word stays white");
        let second = render_caption_at_time(&timed(), &st, Tick(55), 1920, 1080).unwrap();
        let (x, n) = highlighted(&second);
        assert!(n > 200 && x > 960.0, "{n} at {x}");
        assert!(centroid(&second, white).1 > 200, "the first word is no longer marked");
        // before the first word, in the pause, after the last word: nothing is marked
        for t in [-1, 30, 80] {
            assert_eq!(highlighted(&render_caption_at_time(&timed(), &st, Tick(t), 1920, 1080).unwrap()).1, 0, "t {t}");
        }
        // karaoke at the same time keeps the spoken word lit
        let k = style(CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW });
        assert_eq!(centroid(&render_caption_at_time(&timed(), &k, Tick(55), 1920, 1080).unwrap(), white).1, 0);
        assert!(highlighted(&render_caption_at_time(&timed(), &k, Tick(30), 1920, 1080).unwrap()).1 > 200);
    }

    /// A word written twice: only the occurrence being spoken is marked.
    #[test]
    fn a_repeated_word_highlights_only_the_occurrence_being_spoken() {
        let mut c = cap("go now go");
        c.words = vec![WordTiming::new(Tick(0), Tick(10), "go"), WordTiming::new(Tick(20), Tick(10), "now"), WordTiming::new(Tick(50), Tick(10), "go")];
        let st = CaptionStyle { background: false, highlight: Some(YELLOW), ..Default::default() };
        let early = render_caption_at_time(&c, &st, Tick(5), 1920, 1080).unwrap();
        let late = render_caption_at_time(&c, &st, Tick(55), 1920, 1080).unwrap();
        let (ex, en) = highlighted(&early);
        let (lx, ln) = highlighted(&late);
        assert!(en > 100 && ln > 100, "{en} {ln}");
        assert!(ex + 100.0 < lx, "the first go, then the second: {ex} {lx}");
        // the two marks are the same size: one occurrence each time, never both
        assert!(en.abs_diff(ln) * 10 < en, "{en} {ln}");
        assert_eq!(highlighted(&render_caption_at_time(&c, &st, Tick(40), 1920, 1080).unwrap()).1, 0, "the pause marks neither");
    }

    /// Without word timings that spell the text, the highlight falls back to the length share.
    #[test]
    fn untimed_highlight_uses_the_length_share() {
        let st = CaptionStyle { background: false, highlight: Some(YELLOW), ..Default::default() };
        let c = cap("aaaa bbbb");
        for t in [5, 30, 95] {
            let share = Some(t as f32 / 100.0);
            assert_eq!(render_caption_at_time(&c, &st, Tick(t), 1920, 1080), render_caption_at(&c, &st, 1920, 1080, share));
        }
        let mut stale = timed();
        stale.text = "aaaa cccc".into();
        assert_eq!(render_caption_at_time(&stale, &st, Tick(55), 1920, 1080), render_caption_at(&stale, &st, 1920, 1080, Some(0.55)));
    }

    /// A style with both a preset animation and a highlight colour draws the animation only.
    #[test]
    fn an_animation_takes_precedence_over_the_highlight() {
        for a in [
            CaptionAnimation::KaraokeHighlight { highlight_color: [0, 255, 0, 255] },
            CaptionAnimation::WordPop { scale: 1.5 },
            CaptionAnimation::Boxed { box_color: [255, 0, 0, 255], pad: 8.0 },
        ] {
            let only = style(a);
            let both = CaptionStyle { highlight: Some(YELLOW), ..only.clone() };
            for t in [5, 30, 55] {
                assert_eq!(
                    render_caption_at_time(&timed(), &both, Tick(t), 1920, 1080),
                    render_caption_at_time(&timed(), &only, Tick(t), 1920, 1080),
                    "{a:?} {t}"
                );
            }
            // and through the length-share entry point too
            assert_eq!(render_caption_at(&timed(), &both, 1920, 1080, Some(0.5)), render_caption(&timed(), &both, 1920, 1080));
        }
    }

    /// FNV-1a over an overlay's position, size and 8 bit pixels.
    fn overlay_hash(o: &Option<Overlay>) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut eat = |b: u8| {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        let Some(o) = o else { return 0 };
        for v in [o.x as i64, o.y as i64, o.w as i64, o.h as i64] {
            v.to_le_bytes().into_iter().for_each(&mut eat);
        }
        for &p in &o.px {
            eat((p.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
        h
    }

    /// The burned pixels of a spread of styles, words and frame sizes, hashed. This pins the
    /// output of `draw` so that restructuring it cannot change a pixel. The hashes were taken
    /// before `draw` was split into helpers.
    #[test]
    fn burned_caption_pixels_are_unchanged() {
        let outlined = CaptionStyle { outline: 3.0, background: true, ..Default::default() };
        let corner = CaptionStyle { anchor: CaptionAnchor::Top, align: CaptionAlign::Left, margin: 0.1, size: 40.0, ..Default::default() };
        let right = CaptionStyle { align: CaptionAlign::Right, anchor: CaptionAnchor::Middle, line_spacing: 1.6, ..Default::default() };
        let lit = CaptionStyle { highlight: Some(YELLOW), ..Default::default() };
        let long = cap(&"many words in a long caption ".repeat(8));
        let karaoke = style(CaptionAnimation::KaraokeHighlight { highlight_color: YELLOW });
        let pop = style(CaptionAnimation::WordPop { scale: 1.5 });
        let boxed = CaptionStyle { outline: 2.0, ..style(CaptionAnimation::Boxed { box_color: [255, 0, 0, 255], pad: 8.0 }) };
        let at = |c: &Caption, st: &CaptionStyle, t: i64| overlay_hash(&render_caption_at_time(c, st, Tick(t), 1920, 1080));
        let got = [
            ("default", overlay_hash(&render_caption(&cap("Hello world"), &CaptionStyle::default(), 1920, 1080))),
            ("outlined box", overlay_hash(&render_caption(&cap("Hello world"), &outlined, 1920, 1080))),
            ("top left", overlay_hash(&render_caption(&cap("Top left\nsecond line"), &corner, 1280, 720))),
            ("right middle", overlay_hash(&render_caption(&cap("Right\nmiddle"), &right, 1080, 1920))),
            ("wrapped", overlay_hash(&render_caption(&long, &outlined, 640, 360))),
            ("share highlight", overlay_hash(&render_caption_at(&cap("one two three"), &lit, 1920, 1080, Some(0.5)))),
            ("timed highlight", at(&timed(), &lit, 55)),
            ("karaoke early", at(&timed(), &karaoke, 5)),
            ("karaoke late", at(&timed(), &karaoke, 55)),
            ("pop early", at(&timed(), &pop, 5)),
            ("pop late", at(&timed(), &pop, 55)),
            ("boxed early", at(&timed(), &boxed, 5)),
            ("boxed late", at(&timed(), &boxed, 55)),
            ("tiny frame", overlay_hash(&render_caption(&cap("Short"), &CaptionStyle::default(), 1080, 4))),
        ];
        let want: [(&str, u64); 14] = [
            ("default", 5520362568246255560),
            ("outlined box", 11284106230791030919),
            ("top left", 10406813962838808665),
            ("right middle", 10617208068565443588),
            ("wrapped", 796010845262244009),
            ("share highlight", 13636485122709269672),
            ("timed highlight", 12088678721557389278),
            ("karaoke early", 7493654544470951715),
            ("karaoke late", 13523338860026161423),
            ("pop early", 14302781557373103350),
            ("pop late", 2867511658224776650),
            ("boxed early", 10706598969857320295),
            ("boxed late", 9458445564372423231),
            ("tiny frame", 1750945977847749743),
        ];
        assert_eq!(got.to_vec(), want.to_vec());
    }

    #[test]
    fn hidden_track_draws_nothing() {
        let mut t = CaptionTrack::new(TrackId(1), "S".into(), CaptionFormat::Subtitle);
        t.captions.push(cap("x"));
        assert!(track_overlay(&t, Tick(5), 100, 100).is_some());
        t.enabled = false;
        assert!(track_overlay(&t, Tick(5), 100, 100).is_none());
    }
}
