//! Video input and output shared by the AI jobs on frames (feature `sidecar`): which source frames
//! a clip plays, the decoder that writes them as PNG files on the job's thread, the check and
//! opening of the PNG sequence a helper returns, its import as project media, and the relink that
//! keeps media-time data with the picture. Feature-specific rules (which effects a feature
//! refuses, its limits and labels) stay with the feature.
//!
//! Only the frames the clip plays are decoded (its source range, on the media's frame grid), with
//! FilmCraft's own decoder at full resolution (never a proxy), so frame `k` of the result is source
//! frame `first + k` exactly. A frame that cannot be decoded fails the job. Image-sequence sources
//! are refused: their reader substitutes a neighbouring frame for one that fails to decode, which
//! would silently repeat frames. So are sources whose colour cannot go through 8-bit sRGB PNG
//! unchanged (PQ, HLG or linear transfer, or a colour space set in Interpret Footage).
//!
//! The result is checked and opened on the job's thread ([`prepare_sequence`]: every file decoded
//! strictly and its size checked, then the numbered sequence opened and its file recorded), so
//! applying it ([`import_prepared`]) only edits the project.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use filmcraft_project::{BinId, ClipId, FileRecord, ItemId, ItemKind, MediaClip, MediaRef, TrackItem, TrackKind};
use filmcraft_time::{FrameRate, Tick};

use crate::{EngineError, Session};

/// What a frame job reads for one clip.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoTarget {
    pub clip: ClipId,
    pub name: String,
    pub item: ItemId,
    /// The media's frame rate (its frame grid).
    pub rate: FrameRate,
    /// First source frame and how many.
    pub first: i64,
    pub frames: i64,
    /// Frames the media has.
    pub total: i64,
    /// Storage size and pixel aspect ratio of the source.
    pub size: (u32, u32),
    pub par: (u32, u32),
    /// Interpret Footage alpha of the source: (ignore, invert), carried to the result.
    pub alpha: (bool, bool),
}

impl VideoTarget {
    /// Media time of the first frame decoded: the result's media time is the source's minus this.
    pub fn offset(&self) -> Tick {
        self.rate.tick_of(self.first)
    }

    /// The frames [`decode_frames`] writes for this target.
    pub fn frames(&self) -> Frames {
        Frames { rate: self.rate, first: self.first, count: self.frames, total: self.total, size: self.size }
    }
}

/// Source frames to decode: `first .. first + count` on the grid of `rate`, of a media with
/// `total` frames, each `size`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frames {
    pub rate: FrameRate,
    pub first: i64,
    pub count: i64,
    pub total: i64,
    pub size: (u32, u32),
}

/// What a helper's result sequence must be ([`prepare_sequence`]): files
/// [`frame_name`]`(prefix, k)` for `k` in `0..count`, each at most `max_bytes` and decoding to
/// `size`, played at `rate`.
#[derive(Clone, Copy, Debug)]
pub struct SequenceSpec<'a> {
    pub prefix: &'a str,
    pub count: i64,
    pub rate: FrameRate,
    pub size: (u32, u32),
    pub max_bytes: u64,
}

/// Why a clip gets no job: `Skip` (no video here) or `Hard` (it has video but cannot be used).
#[derive(Debug)]
pub enum Refused {
    Skip,
    Hard(String),
}

/// The frames clip `c` of the active sequence plays (its source range on the media's frame grid),
/// at most `max_frames`.
pub fn video_target(s: &Session, c: ClipId, max_frames: i64) -> std::result::Result<VideoTarget, Refused> {
    let q = s.active_sequence().ok_or(Refused::Skip)?;
    let (t, it) = q.find_item(c).ok_or(Refused::Skip)?;
    if !q.track(t).is_some_and(|t| t.kind == TrackKind::Video) {
        return Err(Refused::Skip);
    }
    let (_, m, _) = s.project.resolve_media(it.item).ok_or(Refused::Skip)?;
    let MediaRef::File { .. } = &m.media else { return Err(Refused::Skip) };
    let Some(v) = m.info.video.as_ref() else { return Err(Refused::Skip) };
    let hard = |why: &str| Refused::Hard(format!("{}: {why}", it.name));
    if m.info.kind == filmcraft_media::MediaKind::Still {
        return Err(hard("a still has no frames to process"));
    }
    if m.interpret.frame_rate.is_some() {
        return Err(hard("the footage is interpreted at another frame rate; reset Interpret Footage first"));
    }
    if it.frame_hold.is_some() {
        return Err(hard("the clip has a frame hold"));
    }
    if m.info.kind == filmcraft_media::MediaKind::ImageSequence {
        return Err(hard(
            "image-sequence sources are not processed (a frame that fails to decode would be replaced by its neighbour); render the clip to a movie first",
        ));
    }
    if m.interpret.color_space.is_some() {
        return Err(hard("Interpret Footage sets a colour space for this media; frames are processed as 8-bit sRGB, so reset it first"));
    }
    if matches!(v.color.transfer, filmcraft_color::Transfer::Pq | filmcraft_color::Transfer::Hlg | filmcraft_color::Transfer::Linear) {
        return Err(hard("HDR or linear footage is not processed (frames are processed as 8-bit sRGB)"));
    }
    let rate = v.frame_rate.sane();
    let out_of_range = || hard("the clip's source position is out of range; reset its In and Out points");
    // positions come from the project file: checked arithmetic, never a wrap
    let (lo, hi) = (it.source_in.0.min(it.source_out().0), it.source_in.0.max(it.source_out().0));
    let total = rate.frame_at(Tick(m.info.duration.0.max(0)).0.checked_add(rate.frame_duration().0.saturating_sub(1)).map(Tick).ok_or_else(out_of_range)?);
    // a clip that plays none of its media (its range wholly before 0)
    if hi <= 0 {
        return Err(out_of_range());
    }
    let first = rate.frame_at(Tick(lo.max(0)));
    let last = rate.frame_at(Tick(hi.checked_sub(1).ok_or_else(out_of_range)?.max(0)));
    if total <= 0 {
        return Err(Refused::Skip);
    }
    if first > total.saturating_sub(1) {
        return Err(hard("the clip plays a part past the end of its media; trim it first"));
    }
    let first = first.max(0);
    let frames = last.min(total.saturating_sub(1)).saturating_sub(first).saturating_add(1);
    if frames <= 0 {
        return Err(out_of_range());
    }
    if frames > max_frames {
        return Err(hard(&format!("the clip plays {frames} frames; at most {max_frames} are processed")));
    }
    Ok(VideoTarget {
        clip: c,
        name: it.name.clone(),
        item: it.item,
        rate,
        first,
        frames,
        total,
        size: (v.width, v.height),
        par: m.pixel_aspect(),
        alpha: (m.interpret.ignore_alpha, m.interpret.invert_alpha),
    })
}

/// The name of frame `k` of a sequence with `prefix`: `<prefix><k:06>.png`.
pub fn frame_name(prefix: &str, k: i64) -> String {
    format!("{prefix}{k:06}.png")
}

/// Decode `frames` of `src` as 8-bit RGBA PNG files [`frame_name`]`(prefix, k)` in `dir` (each
/// made new: an existing file is never written over); a frame index past the media's `total`
/// repeats the last frame. Stops when `stop` says so; a frame that cannot be decoded, or of
/// another size, is an error. Returns the paths written.
pub fn decode_frames(
    src: &dyn filmcraft_media::MediaSource,
    frames: &Frames,
    dir: &Path,
    prefix: &str,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(f64),
) -> std::result::Result<Vec<String>, String> {
    use std::io::Write;
    let Frames { rate, first, count, total, size } = *frames;
    let mut paths = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(1 << 16));
    for k in 0..count.max(0) {
        if stop() {
            return Err("stopped".into());
        }
        let n = first.saturating_add(k).min(total.saturating_sub(1)).max(0);
        let t = rate.tick_of(n);
        let frame = src.video_frame(filmcraft_media::FrameRequest::full(t)).map_err(|e| {
            if matches!(e, filmcraft_media::MediaError::Cancelled) {
                "stopped".to_string()
            } else {
                format!("decoding frame {n} ({:.3} s): {e}", t.0 as f64 / filmcraft_time::TICKS_PER_SECOND as f64)
            }
        })?;
        if (frame.width, frame.height) != size {
            return Err(format!("frame {n} is {}x{}, not {}x{}", frame.width, frame.height, size.0, size.1));
        }
        let path = dir.join(frame_name(prefix, k));
        let png = filmcraft_export::encode_png(frame.to_rgba8(), frame.width, frame.height).map_err(|e| format!("encoding frame {n}: {e}"))?;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| format!("writing {}: {e}", path.display()))?;
        f.write_all(&png).map_err(|e| format!("writing {}: {e}", path.display()))?;
        paths.push(path.to_string_lossy().to_string());
        progress((k + 1) as f64 / count.max(1) as f64);
    }
    Ok(paths)
}

/// Relink clip `it` to `item`, whose media time 0 is the source's `offset`: the source In and
/// everything else stored in media time (effect keyframes, mask keyframes, clip markers) move by
/// `offset`.
pub fn shift_media_time(it: &mut TrackItem, item: ItemId, offset: Tick) {
    it.item = item;
    it.source_in = it.source_in.saturating_sub(offset);
    for e in &mut it.effects {
        for p in e.params.values_mut() {
            for k in &mut p.keyframes {
                k.time = k.time.saturating_sub(offset);
            }
        }
        // a mask's path, feather, opacity and expansion keyframes are in media time too
        for m in &mut e.masks {
            for p in m.params_mut() {
                for k in &mut p.keyframes {
                    k.time = k.time.saturating_sub(offset);
                }
            }
        }
    }
    for m in &mut it.markers {
        m.start = m.start.saturating_sub(offset);
    }
}

/// A result image sequence checked and opened on the job's thread ([`prepare_sequence`]).
#[derive(Clone)]
pub struct PreparedSequence {
    /// The first frame's path (the sequence's media path).
    pub path: String,
    pub name: String,
    pub src: filmcraft_media::SharedSource,
    /// The first frame's file as read, recorded as an import records it.
    pub record: FileRecord,
}

/// On the job's thread: the result `files` as `spec` says, each a regular file inside `dir`, opened
/// as a sequence. Everything that reads the disk is done here, so applying only edits the project.
pub fn prepare_sequence(
    files: &[PathBuf],
    dir: &Path,
    spec: &SequenceSpec,
    services: &dyn crate::Services,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<PreparedSequence, String> {
    let SequenceSpec { prefix, count, rate, size, max_bytes } = *spec;
    // one pass over the names (thousands of frames: no search per frame)
    let by_name: HashMap<String, &PathBuf> = files.iter().filter_map(|f| Some((f.file_name()?.to_string_lossy().to_string(), f))).collect();
    let mut first = None;
    for k in 0..count.max(0) {
        if stop() {
            return Err("stopped".into());
        }
        let name = frame_name(prefix, k);
        let f = by_name.get(&name).ok_or_else(|| format!("the helper wrote no {name}"))?;
        // every frame decoded here, strictly: the sequence reader would show a neighbour in the
        // place of one that does not decode
        let mut file = filmcraft_sidecar::open_result(f, dir, max_bytes).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut file, max_bytes), &mut bytes).map_err(|e| format!("{name}: {e}"))?;
        let frame = filmcraft_media::still::decode_raster(&name, &bytes).map_err(|e| format!("{name} does not decode: {e}"))?;
        if (frame.width, frame.height) != size {
            return Err(format!("{name} is {}x{}, not {}x{}", frame.width, frame.height, size.0, size.1));
        }
        first.get_or_insert_with(|| f.to_string_lossy().to_string());
    }
    let path = first.ok_or("the helper wrote no frames")?;
    let frames = crate::media_pool::image_sequence_frames(&path, services).map_err(|e| format!("{path}: {e}"))?;
    let missing = frames.iter().filter(|f| f.is_none()).count();
    if i64::try_from(frames.len()).ok() != Some(count) || missing > 0 {
        return Err(format!("the result has {} frames ({missing} missing), not {count}", frames.len()));
    }
    let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
    let src = crate::media_pool::open_image_sequence(&path, services, rate, &name).map_err(|e| format!("{path}: {e}"))?;
    let got = src.info().video.as_ref().map(|v| (v.width, v.height));
    if got != Some(size) {
        return Err(format!("the result is {got:?}, not {}x{}", size.0, size.1));
    }
    let record = crate::media_pool::read_record(&path, services, crate::media_pool::Identify::Required).map_err(|e| format!("{path}: {e}"))?;
    Ok(PreparedSequence { path, name, src, record })
}

/// Add a prepared result to the project in a new bin `bin_name`, with pixel aspect `par` and the
/// source's alpha interpretation; no disk access. Two undo entries; run it inside
/// [`super::apply_atomic`] so the whole apply is one.
pub fn import_prepared(s: &mut Session, prep: &PreparedSequence, bin_name: &str, par: (u32, u32), alpha: (bool, bool)) -> crate::Result<ItemId> {
    let bin: BinId = s.edit("Import", |pr, _| Ok(pr.add_bin(bin_name, None)))?;
    let info = prep.src.info().clone();
    let label = s.prefs.labels.for_media(info.kind, info.has_video(), info.has_audio());
    let (path, name, record) = (prep.path.clone(), prep.name.clone(), prep.record.clone());
    s.media.allow(&path);
    let id = s.edit(&format!("Import {name}"), |pr, _| {
        let mut interpret = filmcraft_project::Interpretation { par: Some(par), ..Default::default() };
        (interpret.ignore_alpha, interpret.invert_alpha) = alpha;
        Ok(pr.add_item(
            &name,
            label,
            ItemKind::Media(Box::new(MediaClip {
                media: MediaRef::File { path: path.clone() },
                info,
                interpret,
                mark_in: None,
                mark_out: None,
                markers: vec![],
                offline: false,
                proxy: None,
                proxy_made_from: None,
                identity: record.identity,
                last_read: Some(record),
            })),
            Some(bin),
        ))
    })?;
    s.note_reads(&[id]);
    s.media.insert_file(id, &prep.path, prep.src.clone());
    Ok(id)
}

/// The [`PreparedSequence`] a job's finisher made, or why there is none.
pub fn prepared(pj: &super::PendingAi) -> crate::Result<&PreparedSequence> {
    pj.prepared
        .as_ref()
        .and_then(|p| p.downcast_ref::<PreparedSequence>())
        .ok_or_else(|| EngineError::Other("the result was not prepared on the job's thread".into()))
}
