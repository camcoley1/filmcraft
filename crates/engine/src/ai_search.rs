//! `ai.indexProject`, `ai.search`, `ai.searchResults` and `ai.openSearchResult` (M6e): find media by what it shows.
//!
//! Visual search only: spoken words are found by upstream's `transcript.search` (Text ▸ Search).
//! Search runs project-wide, never edits the project and makes no undo step, so the job
//! fingerprint and the one-undo-step apply of [`super::start_job`] do not apply to it; its jobs are
//! engine jobs all the same (progress in `jobs.list`, `jobs.cancel`), started by [`start`] with the
//! base's cache folder, job folder, heartbeat, prune and panic guard.
//!
//! **Index.** `ai.indexProject {items?, intervalSeconds=2, maxFrames=1800, wait}` asks the helper
//! (`searchIndex`) to sample frames of the project's video and still files (one per interval, a
//! short clip gets one in the middle) and embed them with OpenAI CLIP ViT-B/32. The index lives in
//! `<media cache>/AI Index/<project id>/`, beside the AI job cache (so pruning the job cache never
//! takes it) and keyed by the project id alone: saving an untitled project or Save As keeps the
//! index, and copies of a project share it, which is harmless because entries are keyed by the
//! media's fingerprint. It holds `index.json` (per item: its fingerprint, the sampling it was made
//! with, the file names) and per item a pair `i_<item>_<n>.f16` (frames x 512 half floats) and
//! `.json` (the frames' times). A new pair is written under a new `n` and `index.json` is switched
//! to it with one rename, so a search never sees half of a replacement; the pair before it stays
//! for one more publish (a search that read the older manifest can still open it); older files
//! and files no entry names are deleted. Incremental: an item is embedded only when it has no
//! entry or its fingerprint (path, size, modification time in nanoseconds, duration) or the
//! sampling (interval, frames per file, model) differs; an item that could not be read is recorded
//! as failed under its fingerprint and not tried again until it changes; an item the helper only
//! put off (its file missing for the moment, the job's frame budget) is not recorded and counts in
//! `remaining`; entries of items that left the project are deleted. One job takes at most
//! [`ITEMS_PER_JOB`] items and [`JOB_FRAMES`] frames (`remaining` says how many are left: run it
//! again), and the index at most [`MAX_ENTRIES`] items and [`MAX_INDEX_FRAMES`] frames (what does
//! not fit is reported in `skipped`). Only one indexing job runs at a time.
//!
//! **Never trusted blindly.** An `index.json` over [`MAX_INDEX_JSON`] bytes, of another version
//! or not JSON is no index (the next indexing rebuilds it); an entry with impossible numbers, or
//! whose files are missing, are links, or do not have the size its frame count says, is damaged:
//! a search refuses to run on an index with damaged entries (and says so), the next indexing drops
//! and rebuilds them. A helper result is landed only when its frame count is possible, its
//! embeddings file has exactly that many frames and its times file lists that many finite times;
//! anything else is counted in `rejected` and asked for again. The index folder and the folder
//! above it must be plain folders, never links; files are written as new files (never through an
//! existing file or link) and moved in by rename.
//!
//! **Search.** `ai.search {query, limit=20, wait}` asks the helper (`search`) to embed the query
//! with CLIP's text encoder and rank the indexed frames. Hits are media items with a media time
//! (`{item, name, time, seconds, score, stale}`, best first); pictures below [`MIN_SCORE`] are left
//! out, and so are hits of items not in the project or not in the index, and times outside the
//! item. A hit of an item whose file changed since it was indexed (or is missing now) is marked
//! `stale`. A newer search replaces an older one: the older job is stopped and its answer, or
//! failure, is ignored. In a host that must not block (the app) the answer arrives later
//! (`pending`); `ai.searchResults` returns the last answer for the open project.
//!
//! **Open.** `ai.openSearchResult {item, time}` opens a hit's item in the Source monitor at its
//! time (Text ▸ Search does this for a picture hit), after checking that the item is still a media
//! file of the project and the time inside it. It sets no marks and changes nothing in the project.
//!
//! **Threads.** Everything that touches the index or the media files (reading and parsing the
//! index, fingerprinting files, moving result files, writing the manifest) runs on the job's
//! thread; the session thread only starts jobs and swaps finished answers in.
//!
//! The index is read-only for the project: nothing here changes the project or its history (an
//! index of a project without an id first gives it one, as every AI job does; a search never does).

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use filmcraft_project::{ItemId, ItemKind, MediaRef};
use filmcraft_sidecar::{JobRequest, JobResult, Limits, SidecarClient, SidecarError};
use filmcraft_time::Tick;
use serde_json::{Value, json};

use super::{
    HEARTBEAT, HEARTBEAT_EVERY, NOT_CONNECTED, PRUNE_MIN_AGE, cache_root, create_job_dir, ensure_project_id, helper_ready, is_uuid, job_dir_name, lock,
    open_project_cache, prune_cache, real_dir,
};
use crate::commands::{CommandSpec, NamedKeys, always, bad, bool_p, f64_p, str_p, u64_p};
use crate::{EngineError, Result, Session};

/// Items one indexing job takes.
pub const ITEMS_PER_JOB: usize = 60;
/// Frames one indexing job takes (the helper's own limit).
pub const JOB_FRAMES: u64 = 50_000;
/// Largest `index.json` read (the helper's limit).
pub const MAX_INDEX_JSON: u64 = 32 << 20;
/// Largest times file read (the helper's limit).
pub const MAX_TIMES_JSON: u64 = 4 << 20;
/// Most items an index holds (the helper reads no more).
pub const MAX_ENTRIES: usize = 4000;
/// Bytes of one frame's embedding: 512 half floats.
pub const FRAME_BYTES: u64 = 512 * 2;
/// Most frames an index holds (the helper reads at most 2 GiB of half floats: 1 KiB a frame).
pub const MAX_INDEX_FRAMES: u64 = (2 << 30) / FRAME_BYTES;
/// Most frames one item has (the helper's cap per file); more is a damaged entry.
pub const MAX_ITEM_FRAMES: u64 = 5000;
/// Highest file-pair version taken from an index (a damaged entry otherwise).
const MAX_VER: u64 = 1 << 32;
/// Longest query, in characters.
const MAX_QUERY: usize = 200;
/// Most item ids `ai.indexProject {items}` takes.
const MAX_ITEMS_PARAM: usize = 100_000;
/// Pictures scoring below this are noise (matches score about 0.28 and up).
pub const MIN_SCORE: f32 = 0.22;
/// The model the index is made with (part of the sampling key).
const MODEL: &str = "ViT-B-32-openai";
/// How long a search may take.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(120);
/// A hit's time may lie this far past the end of its item (the helper's frame times come from
/// its own decoder) and is then put at the end; further is not a time of the item.
const END_SLACK_SECONDS: f64 = 0.5;

pub(crate) fn commands() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: "ai.indexProject",
            label: "Index Project for Search",
            // no menu entry in this build (visual search has no window yet)
            menu: &[],
            shortcut: None,
            params: r#"{"items":[id]?,"intervalSeconds":0.25..60=2,"maxFrames":1..5000=1800,"wait":bool=false}"#,
            enabled: |s| {
                helper_ready(s, "searchIndex")?;
                if s.ai.search.indexing() {
                    return Err("the project is being indexed".into());
                }
                if candidates(s, None).is_empty() { Err("the project has no video or image files to index".into()) } else { Ok(()) }
            },
            run: index_project,
            journal: false,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.search",
            label: "Search Media by Content",
            menu: &[],
            shortcut: None,
            params: r#"{"query":str,"limit":1..100=20,"wait":bool=false}"#,
            enabled: |s| helper_ready(s, "search"),
            run: search,
            journal: false,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.openSearchResult",
            label: "Open Visual Search Result",
            menu: &[],
            shortcut: None,
            params: r#"{"item":id,"time":tick}"#,
            enabled: always,
            run: open_result,
            journal: false,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.searchResults",
            label: "Visual Search Results",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            run: |s, _| Ok(state_json(s)),
            journal: false,
            named: NamedKeys::NONE,
        },
    ]
}

/// One place a query was found: a frame of a media item.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub item: ItemId,
    /// The item's name when the answer arrived.
    pub name: String,
    /// Media time of the frame (from the start of the item's media).
    pub time: Tick,
    /// Cosine similarity of the query and the frame (about 0.2 to 0.35 for a match).
    pub score: f32,
    /// The media changed since it was indexed, or is missing now (the time may be wrong): index it
    /// again.
    pub stale: bool,
}

/// The last query and what it found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResults {
    pub query: String,
    pub hits: Vec<SearchHit>,
    /// The search is still running.
    pub pending: bool,
    /// Why the search failed, found nothing to search, or was left out.
    pub note: Option<String>,
    /// Media items in the index, and how many of them changed since.
    pub indexed: usize,
    pub stale_items: usize,
    /// Hits the helper gave that were left out: items not in the project or not in the index,
    /// times outside their item, numbers that are not numbers.
    pub dropped: usize,
}

/// AI search jobs in flight and the last answers, kept by [`super::AiState`].
#[derive(Default)]
pub struct State {
    pending: Vec<Pending>,
    /// The search job whose answer counts; answers of others are dropped.
    current_search: u64,
    /// The last search's answer, with the project generation it belongs to.
    results: Option<(u64, SearchResults)>,
    /// What the last finished indexing job did, with its project generation.
    last_index: Option<(u64, Value)>,
}

impl State {
    /// No search or index job is waiting to be finished.
    pub fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }

    /// An indexing job runs.
    pub fn indexing(&self) -> bool {
        self.pending.iter().any(|p| matches!(p.ctx, Ctx::Index))
    }

    /// `job` is one of these jobs.
    pub(crate) fn has_job(&self, job: u64) -> bool {
        self.pending.iter().any(|p| p.job == job)
    }
}

/// The last search's answer, when it belongs to the open project.
pub fn results(s: &Session) -> Option<&SearchResults> {
    s.ai.search.results.as_ref().filter(|(g, _)| *g == s.project_generation).map(|(_, r)| r)
}

/// The last finished indexing job's summary, when it belongs to the open project.
pub fn last_index(s: &Session) -> Option<&Value> {
    s.ai.search.last_index.as_ref().filter(|(g, _)| *g == s.project_generation).map(|(_, v)| v)
}

enum Ctx {
    Index,
    Search { query: String, limit: usize },
}

/// What a job's thread hands back.
enum Done {
    Index { summary: Value, report: filmcraft_export::Report },
    Search(SearchDone),
}

struct SearchDone {
    visual: Vec<SearchHit>,
    indexed: usize,
    stale_items: usize,
    note: Option<String>,
    dropped: usize,
}

/// Why a job's thread stopped.
enum Stop {
    Cancelled,
    Msg(String),
}

impl From<SidecarError> for Stop {
    fn from(e: SidecarError) -> Self {
        match e {
            SidecarError::Cancelled => Stop::Cancelled,
            e => Stop::Msg(e.to_string()),
        }
    }
}

struct Pending {
    job: u64,
    generation: u64,
    project: String,
    ctx: Ctx,
    outcome: Arc<Mutex<Option<Done>>>,
}

/// What a job's thread drives the helper with.
struct Runner {
    client: Arc<dyn SidecarClient>,
    limits: Limits,
    cancelled: Box<dyn Fn() -> bool + Send>,
    progress: Box<dyn FnMut(f64, &str) + Send>,
}

impl Runner {
    fn drive(&mut self, req: &JobRequest, timeout: Duration) -> std::result::Result<(JobResult, Vec<PathBuf>), Stop> {
        let limits = Limits { timeout: timeout.min(self.limits.timeout), ..self.limits };
        Ok(filmcraft_sidecar::drive(&*self.client, req, &limits, &*self.cancelled, &mut *self.progress)?)
    }

    fn report(&mut self, f: f64, status: &str) {
        (self.progress)(f, status);
    }

    fn stopped(&self) -> bool {
        (self.cancelled)()
    }
}

/// A media item that can be indexed (what the project says; nothing is read from disk to make it).
#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    item: u64,
    path: String,
    duration: Tick,
}

/// A candidate with what its file looked like when the job started.
#[derive(Clone, Debug, PartialEq)]
struct Target {
    item: u64,
    path: String,
    duration: Tick,
    fingerprint: String,
}

/// The files of a project that can be indexed (and, with `only`, just those items). No disk access.
fn candidates(s: &Session, only: Option<&[ItemId]>) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (id, it) in &s.project.items {
        if only.is_some_and(|o| !o.contains(id)) {
            continue;
        }
        let ItemKind::Media(m) = &it.kind else { continue };
        let MediaRef::File { path } = &m.media else { continue };
        if m.offline || !m.info.has_video() || m.info.kind == filmcraft_media::MediaKind::ImageSequence {
            continue;
        }
        out.push(Candidate { item: id.0, path: path.clone(), duration: m.info.duration });
    }
    out
}

/// What identifies a file's content for the index: its path, size, modification time (nanoseconds)
/// and the duration the project knows. `None`: the file is not there. Reads the disk.
fn fingerprint(path: &str, duration: Tick) -> Option<String> {
    let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let nanos = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    Some(format!("{path}\u{1f}{}:{nanos}:{}", m.len(), duration.0))
}

fn targets_of(cands: &[Candidate]) -> Vec<Target> {
    cands
        .iter()
        .filter_map(|c| fingerprint(&c.path, c.duration).map(|fingerprint| Target { item: c.item, path: c.path.clone(), duration: c.duration, fingerprint }))
        .collect()
}

/// What the index was made with, besides the file.
fn sampling_key(interval: f64, max_frames: u64) -> String {
    format!("{interval}:{max_frames}:{MODEL}")
}

/// Frames the helper will take from a file of `duration` (its own rule, rounded up).
fn estimate_frames(duration: Tick, interval: f64, max_frames: u64) -> u64 {
    let secs = duration.seconds();
    if !secs.is_finite() || secs <= 0.0 || !interval.is_finite() || interval <= 0.0 {
        return 1;
    }
    let iv = interval.max(secs / max_frames.max(1) as f64);
    if secs <= iv {
        1
    } else {
        let n = ((secs - 0.001 - iv / 2.0) / iv).ceil();
        // finite and at least 1 here; the cast saturates
        (n.max(1.0) as u64).min(max_frames.max(1))
    }
}

// ---------- the index on disk ----------

#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    item: u64,
    /// The file as it was indexed.
    fingerprint: String,
    /// The interval, frames per file and model it was indexed with.
    sampling: String,
    frames: u64,
    /// Which pair of files holds the frames.
    ver: u64,
    error: Option<String>,
}

/// What [`read_index`] found.
#[derive(Debug, Default)]
struct Index {
    entries: BTreeMap<u64, Entry>,
    /// Entries left out as damaged (impossible numbers, missing or wrong-sized files, over the caps).
    damaged: usize,
    /// There was an `index.json`, but it is not one this build reads (too large, not JSON, another
    /// version): no entry of it is taken.
    unreadable: bool,
}

/// `<cache root>/AI Index/<project id>` (named only; the job's thread opens it). Refused unless the
/// project id is a UUID.
fn index_dir_of(s: &Session, project: &str) -> Result<PathBuf> {
    if !is_uuid(project) {
        return Err(EngineError::Other(format!("project id `{}` is not a UUID", project.chars().take(40).collect::<String>())));
    }
    Ok(cache_root(s).join("AI Index").join(project))
}

/// Make (or check) the index folder: the cache root is the user's setting (made with its parents);
/// `AI Index` and the project's folder below it must be plain folders, not links, and the
/// project's folder must resolve to a folder directly inside the resolved `AI Index`. On the job's
/// thread.
fn open_index_dir(dir: &Path) -> std::io::Result<()> {
    let parent = dir.parent().ok_or_else(|| std::io::Error::other("the index folder has no parent"))?;
    if let Some(root) = parent.parent() {
        std::fs::create_dir_all(root)?;
    }
    real_dir(parent)?;
    real_dir(dir)?;
    if dir.canonicalize()?.parent() != Some(parent.canonicalize()?.as_path()) {
        return Err(std::io::Error::other(format!("the index folder {} leads outside the cache", dir.display())));
    }
    Ok(())
}

/// Whether the index folder exists, without making it: `Ok(false)` when it (or `AI Index`) is not
/// there; an error when either is a link or not a folder. On the job's thread.
fn index_dir_exists(dir: &Path) -> std::io::Result<bool> {
    for d in [dir.parent(), Some(dir)].into_iter().flatten() {
        match std::fs::symlink_metadata(d) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                return Err(std::io::Error::other(format!("{} is not a plain folder (a link?)", d.display())));
            }
            Ok(_) => {}
        }
    }
    Ok(true)
}

/// A plain folder (no link).
fn plain_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// A plain file (no link): its size.
fn plain_file_len(p: &Path) -> Option<u64> {
    std::fs::symlink_metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len())
}

/// An index folder an earlier fork build named `<project id>-<16 hex>` (it keyed indexes by the
/// project file's path) becomes `<project id>` when there is none yet. Only plain folders are
/// taken (a link is never followed or renamed). On the job's thread.
fn adopt_legacy_index(dir: &Path) {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name().map(|n| n.to_string_lossy().to_string())) else { return };
    if std::fs::symlink_metadata(dir).is_ok() || !plain_dir(parent) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(parent) else { return };
    let prefix = format!("{name}-");
    let legacy = rd
        .flatten()
        .take(10_000)
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.strip_prefix(&prefix).is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .filter(|e| plain_dir(&e.path()) && plain_file_len(&e.path().join("index.json")).is_some())
        .max_by_key(|e| std::fs::symlink_metadata(e.path()).and_then(|m| m.modified()).ok());
    if let Some(e) = legacy {
        let _ = std::fs::rename(e.path(), dir);
    }
}

/// `i_<item>_<n>` for item ids and versions (digits only: no path can come out of a name).
fn stem(item: u64, ver: u64) -> String {
    format!("i_{item}_{ver}")
}

/// A plain JSON file of at most `cap` bytes (checked before and while reading).
fn read_json(path: &Path, cap: u64) -> Option<Value> {
    plain_file_len(path).filter(|n| *n <= cap)?;
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(cap.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > cap { None } else { serde_json::from_slice(&buf).ok() }
}

/// The times of a times file: exactly `frames` finite, non-negative seconds, or `None`.
fn read_times(path: &Path, frames: u64) -> Option<Vec<f64>> {
    let doc = read_json(path, MAX_TIMES_JSON)?;
    let times = doc.get("times")?.as_array()?;
    if times.len() as u64 != frames {
        return None;
    }
    times.iter().map(|t| t.as_f64().filter(|t| t.is_finite() && *t >= 0.0)).collect()
}

/// Every entry of `index.json` (items and failed ones), read once and checked: an item entry
/// counts only when its numbers are possible and its two files are plain files in the folder,
/// the embeddings exactly `frames` x [`FRAME_BYTES`] long and the times file within its cap; the
/// whole stays within [`MAX_ENTRIES`] and [`MAX_INDEX_FRAMES`]. What does not is counted as
/// damaged and left out (rebuilt by the next indexing). Reads the disk.
fn read_index(dir: &Path) -> Index {
    let path = dir.join("index.json");
    if std::fs::symlink_metadata(&path).is_err() {
        return Index::default();
    }
    let Some(doc) = read_json(&path, MAX_INDEX_JSON).filter(|d| d["version"] == 1) else {
        return Index { unreadable: true, ..Index::default() };
    };
    let mut out = Index::default();
    let mut frames_total = 0u64;
    for (key, listed) in [("items", true), ("failed", false)] {
        let Some(list) = doc.get(key) else { continue };
        let Some(list) = list.as_array() else {
            out.damaged = out.damaged.saturating_add(1);
            continue;
        };
        if list.len() > MAX_ENTRIES {
            out.damaged = out.damaged.saturating_add(list.len() - MAX_ENTRIES);
        }
        for e in list.iter().take(MAX_ENTRIES) {
            let (Some(item), Some(fingerprint)) = (e["id"].as_u64(), e["fingerprint"].as_str()) else {
                out.damaged = out.damaged.saturating_add(1);
                continue;
            };
            let frames = if listed { e["frames"].as_u64().unwrap_or(0) } else { 0 };
            let ver = e["ver"].as_u64().unwrap_or(0);
            // damaged numbers: the entry is dropped and the item is indexed again
            let numbers_ok = ver <= MAX_VER && (!listed || ((1..=MAX_ITEM_FRAMES).contains(&frames) && ver >= 1));
            let files_ok = !listed || {
                let st = stem(item, ver);
                let named = e["f16"].as_str() == Some(&format!("{st}.f16")) && e["times"].as_str() == Some(&format!("{st}.json"));
                named
                    && plain_file_len(&dir.join(format!("{st}.f16"))) == Some(frames.saturating_mul(FRAME_BYTES))
                    && plain_file_len(&dir.join(format!("{st}.json"))).is_some_and(|n| n <= MAX_TIMES_JSON)
            };
            let fits = !listed || (out.entries.len() < MAX_ENTRIES && frames_total.saturating_add(frames) <= MAX_INDEX_FRAMES);
            if !numbers_ok || !files_ok || !fits || out.entries.contains_key(&item) {
                out.damaged = out.damaged.saturating_add(1);
                continue;
            }
            frames_total = frames_total.saturating_add(frames);
            out.entries.insert(
                item,
                Entry {
                    item,
                    fingerprint: fingerprint.to_string(),
                    sampling: e["sampling"].as_str().unwrap_or_default().to_string(),
                    frames,
                    ver,
                    error: e["error"].as_str().map(|e| e.chars().take(200).collect()),
                },
            );
        }
    }
    out
}

/// A new file at `path` with `bytes`: a stale file (or link) of that name is removed first and the
/// file is made with `create_new`, so nothing is ever written through an existing file or link.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir()) {
        std::fs::remove_file(path)?;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Write `index.json` (the helper reads `id`, `f16` and `times`; entries without frames are kept
/// under `failed`) by writing a new temporary file and renaming it over the old one.
fn write_index(dir: &Path, entries: &BTreeMap<u64, Entry>) -> std::io::Result<()> {
    let items: Vec<Value> = entries
        .values()
        .filter(|e| e.frames > 0)
        .map(|e| {
            json!({"id": e.item, "fingerprint": e.fingerprint, "sampling": e.sampling, "ver": e.ver, "frames": e.frames,
                "f16": format!("{}.f16", stem(e.item, e.ver)), "times": format!("{}.json", stem(e.item, e.ver))})
        })
        .collect();
    let failed: Vec<Value> = entries
        .values()
        .filter(|e| e.frames == 0)
        .map(|e| json!({"id": e.item, "fingerprint": e.fingerprint, "sampling": e.sampling, "error": e.error}))
        .collect();
    let text = serde_json::to_vec(&json!({"version": 1, "items": items, "failed": failed}))?;
    let tmp = dir.join("index.json.part");
    write_new(&tmp, &text)?;
    std::fs::rename(&tmp, dir.join("index.json")).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Delete the `i_*` files the manifest does not need: it names each item's current pair, and the pair
/// before it is kept one more publish for a search that read the older manifest. The pairs of items
/// that left the index (removed or failed) go at once: a search that still has them in its manifest
/// is safe, because the helper re-reads the manifest when a file is gone, follows an item to its new
/// pair and leaves out one that is no longer there. Only files and links are removed (a link is
/// removed, never followed); folders are left alone.
fn sweep(dir: &Path, entries: &BTreeMap<u64, Entry>) {
    let keep: HashSet<String> = entries
        .values()
        .filter(|e| e.frames > 0)
        .flat_map(|e| {
            let previous = e.ver.checked_sub(1).filter(|v| *v > 0);
            [Some(e.ver), previous].into_iter().flatten().flat_map(move |v| [format!("{}.f16", stem(e.item, v)), format!("{}.json", stem(e.item, v))])
        })
        .collect();
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for f in rd.flatten().take(100_000) {
        let name = f.file_name().to_string_lossy().to_string();
        let ours = (name.starts_with("i_") && (name.ends_with(".f16") || name.ends_with(".json"))) || name == "index.json.part";
        if ours && !keep.contains(&name) && std::fs::symlink_metadata(f.path()).is_ok_and(|m| !m.is_dir()) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// Move the helper's result file `from` (in the job folder, checked by the client) to `to`, a name
/// no entry uses: by rename on the same volume, else as a copy of at most `max` bytes into a new
/// file. A stale file or link of that name is removed first; a folder in the way is an error.
fn move_into(from: &Path, to: &Path, max: u64) -> std::io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok_and(|m| !m.is_dir()) {
        std::fs::remove_file(to)?;
    }
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(std::io::Error::other(format!("{} is in the way", to.display())));
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let mut src = std::fs::File::open(from)?;
    let mut dst = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = std::io::copy(&mut (&mut src).take(max.saturating_add(1)), &mut dst)
        .and_then(|n| if n > max { Err(std::io::Error::other("the result file is larger than expected")) } else { Ok(()) })
        .and_then(|()| dst.sync_all());
    if let Err(e) = copied {
        drop(dst);
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    let _ = std::fs::remove_file(from);
    Ok(())
}

// ---------- jobs ----------

/// A newer search replaces every older one, also when it never starts a job of its own (no index):
/// the older jobs are stopped and no answer of theirs counts any more.
fn supersede_searches(s: &mut Session) {
    for p in s.ai.search.pending.iter().filter(|p| matches!(p.ctx, Ctx::Search { .. })) {
        if let Some(j) = s.jobs.iter().find(|j| j.id == p.job) {
            j.progress.cancel.store(true, Ordering::Relaxed);
        }
    }
    s.ai.search.current_search = 0;
}

/// Start a project-level helper job (no clips, no sequence, nothing applied to the project): the
/// job record, its folder in the AI cache (made exclusively, as every AI job's), its thread and the
/// pending entry that [`poll`] finishes. `work` runs on the job's thread with the job's folder,
/// which is removed when it ends (these jobs keep nothing in the cache: the index has its own
/// folder). The project must have an id.
fn start<F>(s: &mut Session, kind: &'static str, label: &str, ctx: Ctx, wait: bool, timeout: Duration, work: F) -> Result<Value>
where
    F: FnOnce(&mut Runner, &Path) -> std::result::Result<Done, Stop> + Send + 'static,
{
    let client = s.sidecar.clone().ok_or_else(|| EngineError::Other(NOT_CONNECTED.into()))?;
    helper_ready(s, kind).map_err(EngineError::Other)?;
    let wait = wait && !s.ai.background;
    let project = s.project.id.clone();
    let project_dir = open_project_cache(s, &project)?;
    let out_dir = create_job_dir(&project_dir, || job_dir_name(kind)).map_err(|e| EngineError::Other(format!("AI cache {}: {e}", project_dir.display())))?;
    let id = s.next_job_id();
    if matches!(ctx, Ctx::Search { .. }) {
        // only this search's answer counts
        supersede_searches(s);
        s.ai.search.current_search = id;
    }
    let keep: Vec<PathBuf> = s.ai.jobs.iter().map(|j| j.out_dir.clone()).chain([out_dir.clone()]).collect();
    let (ai_root, cap) = (project_dir.parent().map(Path::to_path_buf).unwrap_or_else(|| project_dir.clone()), s.ai.cache_cap);
    let limits = Limits { timeout: timeout.min(s.ai.limits.timeout), ..s.ai.limits };
    let job = crate::Job::new(id, label.to_string(), crate::JobKind::Other);
    job.progress.total.store(1000, Ordering::Relaxed);
    let outcome: Arc<Mutex<Option<Done>>> = Arc::default();
    let (prog, res, out, dir) = (job.progress.clone(), job.result.clone(), outcome.clone(), out_dir.clone());
    let run = move || {
        let beat = dir.join(HEARTBEAT);
        let _ = std::fs::write(&beat, b"running\n");
        prune_cache(&ai_root, cap, &keep, PRUNE_MIN_AGE);
        let mut last_beat = web_time::Instant::now();
        let (p1, p2, beat2) = (prog.clone(), prog.clone(), beat.clone());
        let mut runner = Runner {
            client,
            limits,
            cancelled: Box::new(move || p1.cancel.load(Ordering::Relaxed)),
            progress: Box::new(move |f, st| {
                p2.done.store((f.clamp(0.0, 1.0) * 1000.0) as u64, Ordering::Relaxed);
                *lock(&p2.status) = st.to_string();
                if last_beat.elapsed() >= HEARTBEAT_EVERY {
                    last_beat = web_time::Instant::now();
                    let _ = std::fs::write(&beat2, b"running\n");
                }
            }),
        };
        let r = work(&mut runner, &dir);
        drop(runner);
        // a plain folder this job made inside the checked cache (links in it are removed, never followed)
        let _ = std::fs::remove_dir_all(&dir);
        match r {
            // finished by `poll`
            Ok(done) => {
                *lock(&prog.status) = "Finishing".into();
                *lock(&out) = Some(done);
            }
            Err(Stop::Cancelled) => {
                *lock(&prog.status) = "Stopped: nothing was changed".into();
                crate::export_tools::fail_job(&prog, &res, "stopped".into());
            }
            Err(Stop::Msg(e)) => {
                *lock(&prog.status) = e.clone();
                crate::export_tools::fail_job(&prog, &res, e);
            }
        }
    };
    let run = crate::export_tools::guard_job(job.progress.clone(), job.result.clone(), run);
    let res = job.result.clone();
    s.jobs.push(job);
    s.ai.search.pending.push(Pending { job: id, generation: s.project_generation, project, ctx, outcome });
    if wait || cfg!(target_arch = "wasm32") {
        run();
        poll(s);
    } else if let Err(e) = crate::export_tools::spawn_job(s, id, &format!("filmcraft-ai-{kind}"), run) {
        // no worker: the job was failed with the reason; its folder, made for it, goes
        s.ai.search.pending.retain(|p| p.job != id);
        let _ = std::fs::remove_dir_all(&out_dir);
        return Err(e);
    }
    match lock(&res).clone() {
        Some(Err(e)) => Err(EngineError::Other(e)),
        Some(Ok(_)) => Ok(json!({"job": id, "finished": true})),
        None => Ok(json!({"job": id, "background": true})),
    }
}

fn index_project(s: &mut Session, p: &Value) -> Result<Value> {
    let cmd = "ai.indexProject";
    let only: Option<Vec<ItemId>> = match p.get("items") {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) if a.len() <= MAX_ITEMS_PARAM => {
            Some(a.iter().map(|v| v.as_u64().map(ItemId)).collect::<Option<Vec<_>>>().ok_or_else(|| bad(cmd, "`items` must list item ids"))?)
        }
        Some(_) => return Err(bad(cmd, format!("`items` must list at most {MAX_ITEMS_PARAM} item ids"))),
    };
    let interval = match p.get("intervalSeconds") {
        None => 2.0,
        Some(_) => f64_p(p, "intervalSeconds")
            .filter(|v| v.is_finite() && (0.25..=60.0).contains(v))
            .ok_or_else(|| bad(cmd, "`intervalSeconds` must be between 0.25 and 60"))?,
    };
    let max_frames = match p.get("maxFrames") {
        None => 1800,
        Some(_) => u64_p(p, "maxFrames").filter(|v| (1..=MAX_ITEM_FRAMES).contains(v)).ok_or_else(|| bad(cmd, "`maxFrames` must be between 1 and 5000"))?,
    };
    if s.ai.search.indexing() {
        return Err(bad(cmd, "the project is already being indexed"));
    }
    let cands = candidates(s, only.as_deref());
    if cands.is_empty() {
        return Err(bad(
            cmd,
            if only.is_some() { "none of the items is a video or image file of the project" } else { "the project has no video or image files to index" },
        ));
    }
    // refused before the project gets an id
    helper_ready(s, "searchIndex").map_err(EngineError::Other)?;
    let project = ensure_project_id(s);
    let dir = index_dir_of(s, &project)?;
    let args = IndexArgs { dir, cands, project_items: s.project.items.keys().map(|k| k.0).collect(), interval, max_frames };
    let wait = bool_p(p, "wait").unwrap_or(false);
    // the helper takes up to about four frames a second; ten minutes on top for loading the model
    let frames: u64 = args.cands.iter().take(ITEMS_PER_JOB).map(|c| estimate_frames(c.duration, interval, max_frames)).fold(0u64, u64::saturating_add);
    let timeout = Duration::from_secs(600u64.saturating_add(frames.min(JOB_FRAMES) / 4));
    let mut out = start(s, "searchIndex", "Index Project for Search", Ctx::Index, wait, timeout, move |run, out_dir| index_work(run, out_dir, args))?;
    if out["finished"] == true
        && let (Some(summary), Some(o)) = (last_index(s).cloned(), out.as_object_mut())
    {
        o.extend(summary.as_object().cloned().unwrap_or_default());
    }
    Ok(out)
}

struct IndexArgs {
    dir: PathBuf,
    cands: Vec<Candidate>,
    project_items: HashSet<u64>,
    interval: f64,
    max_frames: u64,
}

/// What an indexing job did, for its caller and its job report.
#[derive(Default)]
struct Summary {
    new: usize,
    remaining: usize,
    deferred: usize,
    failed: usize,
    rejected: usize,
    skipped: usize,
    damaged: usize,
    full: bool,
    up_to_date: bool,
}

impl Summary {
    fn finish(&self, dir: &Path, entries: &BTreeMap<u64, Entry>, seconds: f64) -> Done {
        let frames: u64 = entries.values().fold(0u64, |t, e| t.saturating_add(e.frames));
        let indexed = entries.values().filter(|e| e.frames > 0).count();
        let summary = json!({"indexed": indexed, "new": self.new, "remaining": self.remaining, "deferred": self.deferred, "failed": self.failed,
            "rejected": self.rejected, "skipped": self.skipped, "damaged": self.damaged, "full": self.full, "frames": frames,
            "bytes": frames.saturating_mul(FRAME_BYTES), "upToDate": self.up_to_date, "index": dir.to_string_lossy()});
        // what is not done is said, also in the job's report (`jobs.list`)
        let mut warnings = Vec::new();
        if self.remaining > 0 {
            warnings.push(format!("{} item(s) are not indexed yet: run Index Project for Search again", self.remaining));
        }
        if self.failed > 0 {
            warnings.push(format!("{} item(s) could not be read by the AI helper", self.failed));
        }
        if self.rejected > 0 {
            warnings.push(format!("{} result(s) of the AI helper were damaged and not used", self.rejected));
        }
        if self.skipped > 0 {
            warnings.push(format!("the index is full: {} item(s) were left out", self.skipped));
        }
        if self.damaged > 0 {
            warnings.push(format!("{} damaged index entr(ies) were dropped and are indexed again", self.damaged));
        }
        let report = filmcraft_export::Report {
            path: dir.to_string_lossy().to_string(),
            frames,
            seconds,
            bytes: frames.saturating_mul(FRAME_BYTES),
            warnings,
            ..Default::default()
        };
        Done::Index { summary, report }
    }
}

/// The indexing job's work, on its thread: decide what is stale, have the helper embed it, check
/// the results and put them in the index.
fn index_work(run: &mut Runner, out_dir: &Path, a: IndexArgs) -> std::result::Result<Done, Stop> {
    let t0 = web_time::Instant::now();
    let io = |e: std::io::Error| Stop::Msg(format!("search index {}: {e}", a.dir.display()));
    run.report(0.0, "Reading the index");
    if let Some(parent) = a.dir.parent()
        && plain_dir(parent)
    {
        adopt_legacy_index(&a.dir);
    }
    open_index_dir(&a.dir).map_err(io)?;
    let old = read_index(&a.dir);
    let mut sum = Summary { damaged: old.damaged.saturating_add(usize::from(old.unreadable)), ..Summary::default() };
    let mut entries = old.entries;
    let sampling = sampling_key(a.interval, a.max_frames);
    let targets = targets_of(&a.cands);
    // entries of items that left the project are dropped when this job lands
    entries.retain(|k, _| a.project_items.contains(k));
    let stale: Vec<&Target> =
        targets.iter().filter(|t| entries.get(&t.item).is_none_or(|e| e.fingerprint != t.fingerprint || e.sampling != sampling)).collect();
    // what fits in one job and in the index
    let (mut take, mut job_frames) = (Vec::<&Target>::new(), 0u64);
    let mut indexed = entries.values().filter(|e| e.frames > 0).count();
    let mut index_frames: u64 = entries.values().fold(0u64, |t, e| t.saturating_add(e.frames));
    for t in &stale {
        let est = estimate_frames(t.duration, a.interval, a.max_frames);
        let old = entries.get(&t.item).map_or(0, |e| e.frames);
        let grows = old == 0;
        if (grows && indexed >= MAX_ENTRIES) || index_frames.saturating_sub(old).saturating_add(est) > MAX_INDEX_FRAMES {
            sum.skipped += 1;
            sum.full = true;
            continue;
        }
        if take.len() >= ITEMS_PER_JOB || (!take.is_empty() && job_frames.saturating_add(est) > JOB_FRAMES) {
            sum.remaining += 1;
            continue;
        }
        job_frames = job_frames.saturating_add(est);
        index_frames = index_frames.saturating_sub(old).saturating_add(est);
        if grows {
            indexed += 1;
        }
        take.push(t);
    }
    if take.is_empty() {
        write_index(&a.dir, &entries).map_err(io)?;
        sweep(&a.dir, &entries);
        sum.up_to_date = sum.skipped == 0 && sum.damaged == 0;
        return Ok(sum.finish(&a.dir, &entries, t0.elapsed().as_secs_f64()));
    }
    let req = JobRequest {
        kind: "searchIndex".into(),
        inputs: take.iter().map(|t| t.path.clone()).collect(),
        params: json!({"ids": take.iter().map(|t| t.item).collect::<Vec<_>>(), "intervalSeconds": a.interval, "maxFrames": a.max_frames}),
        out_dir: out_dir.to_string_lossy().into(),
    };
    let timeout = Duration::from_secs(600u64.saturating_add(job_frames / 4));
    let (result, files) = run.drive(&req, timeout)?;
    // a cancel that came while the helper worked wins: the index is left as it was
    if run.stopped() {
        return Err(Stop::Cancelled);
    }
    run.report(1.0, "Writing the index");
    let find = |name: &str| files.iter().find(|f| f.file_name().is_some_and(|n| n == name));
    // new pairs written by this run: removed again when the run fails (nothing names them yet)
    let mut written: Vec<PathBuf> = Vec::new();
    let undo = |written: &[PathBuf]| {
        for w in written {
            let _ = std::fs::remove_file(w);
        }
    };
    let mut total: u64 = entries.values().fold(0u64, |t, e| t.saturating_add(e.frames));
    // each index of the request is taken once, landed or failed
    let mut seen: HashSet<usize> = HashSet::new();
    let listed = |key: &str| {
        result.meta.get(key).and_then(Value::as_array).map(|a| a.iter().take(ITEMS_PER_JOB.saturating_mul(4)).collect::<Vec<_>>()).unwrap_or_default()
    };
    let mut answered = 0usize;
    for it in listed("items") {
        let Some(k) = it["index"].as_u64().and_then(|k| usize::try_from(k).ok()) else { continue };
        let Some(t) = take.get(k) else { continue };
        if !seen.insert(k) {
            continue;
        }
        answered += 1;
        let frames = it["frames"].as_u64().unwrap_or(0);
        let (f16, js) = (find(&format!("idx_{k}.f16")), find(&format!("idx_{k}.json")));
        // a result the helper cannot have made is not taken: a possible frame count, exactly that
        // many embeddings and that many finite times
        let sound = (1..=MAX_ITEM_FRAMES).contains(&frames)
            && f16.and_then(|f| plain_file_len(f)) == Some(frames.saturating_mul(FRAME_BYTES))
            && js.and_then(|j| read_times(j, frames)).is_some();
        let (Some(f16), Some(js)) = (f16.filter(|_| sound), js.filter(|_| sound)) else {
            sum.rejected += 1;
            continue;
        };
        // the file changed while it was indexed: leave it for the next run
        if fingerprint(&t.path, t.duration).as_ref() != Some(&t.fingerprint) {
            sum.remaining += 1;
            continue;
        }
        // the index cap is kept with the frames the helper really made
        let old = entries.get(&t.item).map_or(0, |e| e.frames);
        if total.saturating_sub(old).saturating_add(frames) > MAX_INDEX_FRAMES {
            sum.skipped += 1;
            sum.full = true;
            continue;
        }
        // a new pair under a new version; the manifest switches to it below
        let ver = entries.get(&t.item).map_or(1, |e| e.ver.saturating_add(1)).clamp(1, MAX_VER);
        let st = stem(t.item, ver);
        let (to16, tojs) = (a.dir.join(format!("{st}.f16")), a.dir.join(format!("{st}.json")));
        written.extend([to16.clone(), tojs.clone()]);
        if let Err(e) = move_into(f16, &to16, frames.saturating_mul(FRAME_BYTES)).and_then(|()| move_into(js, &tojs, MAX_TIMES_JSON)) {
            // a folder in the way is left alone: only the files this run made go
            undo(&written.iter().filter(|w| plain_file_len(w).is_some()).cloned().collect::<Vec<_>>());
            return Err(io(e));
        }
        total = total.saturating_sub(old).saturating_add(frames);
        if entries.get(&t.item).is_none_or(|e| e.frames == 0) {
            sum.new += 1;
        }
        entries.insert(t.item, Entry { item: t.item, fingerprint: t.fingerprint.clone(), sampling: sampling.clone(), frames, ver, error: None });
    }
    for f in listed("failed") {
        let Some(k) = f["index"].as_u64().and_then(|k| usize::try_from(k).ok()) else { continue };
        let Some(t) = take.get(k) else { continue };
        if !seen.insert(k) {
            continue;
        }
        answered += 1;
        sum.failed += 1;
        let ver = entries.get(&t.item).map_or(0, |e| e.ver);
        entries.insert(
            t.item,
            Entry {
                item: t.item,
                fingerprint: t.fingerprint.clone(),
                sampling: sampling.clone(),
                frames: 0,
                ver,
                error: f["error"].as_str().map(|e| e.chars().take(200).collect()),
            },
        );
    }
    // items the helper put off (file missing for the moment, the job's budget) or did not answer
    // for are asked for again
    sum.deferred = listed("deferred").len().min(take.len());
    sum.remaining = sum.remaining.saturating_add(take.len().saturating_sub(answered));
    // failed entries do not outgrow the index
    let mut failed_kept = 0;
    entries.retain(|_, e| {
        if e.frames > 0 {
            return true;
        }
        failed_kept += 1;
        failed_kept <= MAX_ENTRIES
    });
    if let Err(e) = write_index(&a.dir, &entries) {
        undo(&written);
        return Err(io(e));
    }
    sweep(&a.dir, &entries);
    Ok(sum.finish(&a.dir, &entries, t0.elapsed().as_secs_f64()))
}

// ---------- finishing jobs ----------

/// Finish jobs whose work is done (cheap: no disk access): an index job's summary is kept, a
/// search's answer replaces the last one when it is still the current search of the same
/// project. Jobs of a replaced project are stopped. Called from [`super::poll`].
pub fn poll(s: &mut Session) {
    let mut i = 0;
    while let Some(pj) = s.ai.search.pending.get(i) {
        let Some(job) = s.jobs.iter().find(|j| j.id == pj.job).cloned() else {
            s.ai.search.pending.remove(i);
            continue;
        };
        if pj.generation != s.project_generation {
            job.progress.cancel.store(true, Ordering::Relaxed);
        }
        let current = |s: &Session, pj: &Pending| pj.job == s.ai.search.current_search && pj.generation == s.project_generation && s.project.id == pj.project;
        if lock(&job.result).is_some() {
            // failed or stopped on the job's thread
            let pj = s.ai.search.pending.remove(i);
            let why = lock(&job.result).clone().and_then(|r| r.err()).unwrap_or_default();
            if why != "stopped" {
                s.log.push(crate::panels::Level::Warning, "ai", format!("{}: {why}", job.label));
                if matches!(pj.ctx, Ctx::Index) {
                    s.error_toast("ai", format!("{}: {why}", job.label));
                }
            }
            if matches!(pj.ctx, Ctx::Search { .. })
                && current(s, &pj)
                && let Some((_, r)) = s.ai.search.results.as_mut()
            {
                r.pending = false;
                r.note = Some(if why == "stopped" { "the search was stopped".into() } else { why });
            }
            continue;
        }
        if lock(&pj.outcome).is_none() {
            i += 1;
            continue;
        }
        let pj = s.ai.search.pending.remove(i);
        let Some(done) = lock(&pj.outcome).take() else { continue };
        let cancelled = job.progress.cancel.load(Ordering::Relaxed);
        let r: std::result::Result<filmcraft_export::Report, String> = match (done, &pj.ctx) {
            // the index is written already (for the project the job started with)
            (Done::Index { summary, report }, Ctx::Index) => {
                s.ai.search.last_index = Some((pj.generation, summary));
                Ok(report)
            }
            (Done::Search(sd), Ctx::Search { query, limit }) => {
                if cancelled || !current(s, &pj) {
                    // a cancelled current search says so; an older one leaves the newer one's state alone
                    if current(s, &pj)
                        && let Some((_, r)) = s.ai.search.results.as_mut()
                    {
                        r.pending = false;
                        r.note = Some("the search was stopped".into());
                    }
                    Err("replaced by a newer search or another project (its answer was not used)".to_string())
                } else {
                    apply_search(s, query, *limit, sd);
                    Ok(filmcraft_export::Report::default())
                }
            }
            _ => Err("unexpected job result".to_string()),
        };
        match r {
            Ok(report) => {
                *lock(&job.progress.status) = "Done".into();
                *lock(&job.result) = Some(Ok(report));
                job.progress.finished.store(true, Ordering::Release);
            }
            Err(e) => {
                *lock(&job.progress.status) = e.clone();
                crate::export_tools::fail_job(&job.progress, &job.result, e);
            }
        }
    }
    // an answer of a replaced project is never shown for the new one
    if s.ai.search.results.as_ref().is_some_and(|(g, _)| *g != s.project_generation) {
        s.ai.search.results = None;
    }
}

// ---------- search ----------

fn search(s: &mut Session, p: &Value) -> Result<Value> {
    let cmd = "ai.search";
    let query = str_p(p, "query").map(str::trim).filter(|q| !q.is_empty()).ok_or_else(|| bad(cmd, "`query` is required"))?;
    if query.chars().count() > MAX_QUERY {
        return Err(bad(cmd, format!("`query` is longer than {MAX_QUERY} characters")));
    }
    let limit = match p.get("limit") {
        None => 20,
        Some(_) => u64_p(p, "limit").filter(|l| (1..=100).contains(l)).ok_or_else(|| bad(cmd, "`limit` must be between 1 and 100"))?,
    };
    let limit = usize::try_from(limit).unwrap_or(20);
    helper_ready(s, "search").map_err(EngineError::Other)?;
    supersede_searches(s);
    let mut results = SearchResults { query: query.to_string(), ..SearchResults::default() };
    // a project without an id has no index (reading must not give it one)
    if !is_uuid(&s.project.id) {
        results.note = Some(NO_INDEX.into());
        s.ai.search.results = Some((s.project_generation, results));
        return Ok(results_json(s));
    }
    let dir = index_dir_of(s, &s.project.id.clone())?;
    let snapshot = candidates(s, None);
    results.pending = true;
    s.ai.search.results = Some((s.project_generation, results));
    let ctx = Ctx::Search { query: query.to_string(), limit };
    let (q, wait) = (query.to_string(), bool_p(p, "wait").unwrap_or(false));
    match start(s, "search", "Search Media by Content", ctx, wait, SEARCH_TIMEOUT, move |run, out_dir| search_work(run, out_dir, &dir, &q, limit, &snapshot)) {
        Ok(started) => {
            let mut out = results_json(s);
            out["job"] = started["job"].clone();
            Ok(out)
        }
        Err(e) => {
            if let Some((_, r)) = s.ai.search.results.as_mut() {
                r.pending = false;
                r.note = Some(e.to_string());
            }
            Err(e)
        }
    }
}

/// `ai.openSearchResult`: open a visual hit's item in the Source monitor at the hit's time, as
/// `transcript.openSearchResult` opens a spoken one. The item must still be a source of the project
/// and the time inside it (the project may have changed since the answer). No marks are set and the
/// project is not changed.
fn open_result(s: &mut Session, p: &Value) -> Result<Value> {
    let cmd = "ai.openSearchResult";
    let item = u64_p(p, "item").map(ItemId).ok_or_else(|| bad(cmd, "`item` is required"))?;
    let time = p.get("time").and_then(Value::as_i64).map(Tick).ok_or_else(|| bad(cmd, "`time` must be a time in ticks"))?;
    let view = crate::clip_ops::source_view(s, item).ok_or_else(|| bad(cmd, "source is gone"))?;
    if !matches!(s.project.item(item).map(|i| &i.kind), Some(ItemKind::Media(_))) {
        return Err(bad(cmd, "the search result is not a media file"));
    }
    if time < view.start || time > view.end {
        return Err(bad(cmd, "search result is outside the source"));
    }
    s.execute("source.open", json!({"item":item.0}))?;
    s.execute("source.setPlayhead", json!({"time":time.0}))?;
    Ok(json!({"item":item.0,"time":time.0}))
}

const NO_INDEX: &str = "the project has no search index yet (run ai.indexProject)";

/// The search job's work, on its thread: read and check the index, have the helper rank it, mark
/// the hits whose files changed.
fn search_work(run: &mut Runner, out_dir: &Path, dir: &Path, query: &str, limit: usize, snapshot: &[Candidate]) -> std::result::Result<Done, Stop> {
    run.report(0.0, "Reading the index");
    let nothing =
        |note: String, indexed: usize, stale_items: usize| Done::Search(SearchDone { visual: Vec::new(), indexed, stale_items, note: Some(note), dropped: 0 });
    if let Some(parent) = dir.parent()
        && plain_dir(parent)
    {
        adopt_legacy_index(dir);
    }
    match index_dir_exists(dir) {
        Ok(true) => {}
        Ok(false) => return Ok(nothing(NO_INDEX.into(), 0, 0)),
        Err(e) => return Err(Stop::Msg(format!("search index {}: {e}", dir.display()))),
    }
    let index = read_index(dir);
    let entries = index.entries;
    let indexed = entries.values().filter(|e| e.frames > 0).count();
    let by_item: BTreeMap<u64, &Candidate> = snapshot.iter().map(|c| (c.item, c)).collect();
    // an item is stale when its file is not what was indexed (one stat each, here, off the UI thread)
    let stale_of = |e: &Entry| by_item.get(&e.item).and_then(|c| fingerprint(&c.path, c.duration)).is_none_or(|fp| fp != e.fingerprint);
    let stale_items = entries.values().filter(|e| e.frames > 0).filter(|e| stale_of(e)).count();
    // the helper would stop at the first damaged entry: refuse, and say how to rebuild
    if index.unreadable || index.damaged > 0 {
        let n = index.damaged.saturating_add(usize::from(index.unreadable));
        return Ok(nothing(format!("the search index is damaged ({n} damaged entr(ies)): run ai.indexProject to rebuild it"), indexed, stale_items));
    }
    if indexed == 0 {
        return Ok(nothing(NO_INDEX.into(), 0, 0));
    }
    let interval = entries.values().find_map(|e| e.sampling.split(':').next().and_then(|v| v.parse::<f64>().ok())).filter(|v| v.is_finite()).unwrap_or(2.0);
    let dedupe = interval.clamp(0.25, 60.0);
    let req = JobRequest {
        kind: "search".into(),
        inputs: Vec::new(),
        params: json!({"query": query, "limit": limit, "index": dir.to_string_lossy(), "dedupe": dedupe}),
        out_dir: out_dir.to_string_lossy().into(),
    };
    let (result, _) = run.drive(&req, SEARCH_TIMEOUT)?;
    let mut visual: Vec<SearchHit> = Vec::new();
    let mut dropped = 0usize;
    for h in result.meta.get("hits").and_then(Value::as_array).into_iter().flatten().take(limit.saturating_mul(4)) {
        let (Some(item), Some(t), Some(score)) = (h["id"].as_u64(), h["time"].as_f64(), h["score"].as_f64()) else {
            dropped += 1;
            continue;
        };
        if !t.is_finite() || t < 0.0 || !score.is_finite() || !(-1.0..=1.0).contains(&score) {
            dropped += 1;
            continue;
        }
        if (score as f32) < MIN_SCORE {
            continue;
        }
        // only items this index holds, and only while the item still plays the file that was
        // indexed (item ids come back after an undo: another file under the same id is another clip)
        let Some(e) = entries.get(&item).filter(|e| e.frames > 0) else {
            dropped += 1;
            continue;
        };
        if by_item.get(&item).is_some_and(|c| e.fingerprint.split('\u{1f}').next() != Some(c.path.as_str())) {
            dropped += 1;
            continue;
        }
        visual.push(SearchHit { item: ItemId(item), name: String::new(), time: Tick::from_seconds_f64(t), score: score as f32, stale: stale_of(e) });
    }
    visual.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(Done::Search(SearchDone { visual, indexed, stale_items, note: None, dropped }))
}

/// The answer for the session: hits of items still in the project, at times inside the item, with
/// their names, at most `limit`.
fn apply_search(s: &mut Session, query: &str, limit: usize, sd: SearchDone) {
    let mut dropped = sd.dropped;
    let mut hits = Vec::new();
    for mut h in sd.visual {
        let Some(it) = s.project.items.get(&h.item) else {
            dropped += 1;
            continue;
        };
        let ItemKind::Media(m) = &it.kind else {
            dropped += 1;
            continue;
        };
        let end = m.info.duration.max(Tick::ZERO);
        if h.time.seconds() > end.seconds() + END_SLACK_SECONDS {
            dropped += 1;
            continue;
        }
        h.time = h.time.min(end);
        h.name = it.name.chars().take(256).collect();
        if hits.len() < limit {
            hits.push(h);
        }
    }
    let r = SearchResults { query: query.to_string(), hits, pending: false, note: sd.note, indexed: sd.indexed, stale_items: sd.stale_items, dropped };
    s.ai.search.results = Some((s.project_generation, r));
}

fn hit_json(h: &SearchHit) -> Value {
    json!({"item": h.item.0, "name": h.name, "time": h.time.0, "seconds": h.time.seconds(), "score": h.score, "kind": "visual", "stale": h.stale})
}

/// The last search's answer for the open project (empty when there is none).
fn results_json(s: &Session) -> Value {
    let empty = SearchResults::default();
    let r = results(s).unwrap_or(&empty);
    json!({
        "query": r.query,
        "hits": r.hits.iter().map(hit_json).collect::<Vec<_>>(),
        "pending": r.pending,
        "note": r.note,
        "indexed": r.indexed,
        "staleItems": r.stale_items,
        "dropped": r.dropped,
    })
}

/// `ai.searchResults`: the last search's answer, the last indexing summary and whether an
/// indexing job runs, all for the open project. No disk access.
fn state_json(s: &Session) -> Value {
    let mut v = results_json(s);
    v["lastIndex"] = last_index(s).cloned().unwrap_or(Value::Null);
    v["indexing"] = json!(s.ai.search.pending.iter().any(|p| matches!(p.ctx, Ctx::Index) && p.generation == s.project_generation));
    v
}

#[cfg(test)]
#[path = "ai_search_tests.rs"]
mod tests;
