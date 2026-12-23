//! The connection to the optional local AI helper (feature `sidecar`, ADR 0003).
//!
//! | command | menu | state |
//! |---|---|---|
//! | `ai.status` | (none) | probes the helper; `{connected, probing, port, version, protocol, features, reason}` |
//! | `ai.connect {port=9877}` | Clip ▸ AI | connects to the helper on another port |
//! | `ai.enhanceSpeech` | Clip ▸ AI | M6c: [`enhance`] |
//! | `ai.beatGrid` `ai.musicFit` | Sequence ▸ AI | M6d: [`beats`] |
//! | `ai.stems` | Clip ▸ AI | M6b: [`stems`] |
//! | `ai.upscale` | Clip ▸ AI | M6f: [`upscale`] (not AI-enhanced: a classical scaler) |
//! | `ai.interpolate` | Clip ▸ AI | M6f: [`interpolate`] |
//! | `ai.reframe` | Clip ▸ AI | M6a: [`reframe`] |
//! | `ai.echo` | (none) | the protocol test kind |
//! | `ai.indexProject` `ai.search` `ai.searchResults` `ai.openSearchResult` | (none) | M6e visual search, project-wide, nothing applied to the project: [`search`] |
//! | `ai.generativeExtend` | Clip ▸ AI | Generative Extend ([`extend`]) |
//!
//! A job kind the engine cannot apply is refused before the helper is asked ([`APPLIED_KINDS`],
//! [`apply`]).
//!
//! Every `ai.*` job command is disabled with a reason while no compatible helper is connected
//! ([`NOT_CONNECTED`], a protocol mismatch, a helper without the feature). `enabled()` only reads
//! the cached handshake; in a host that must not block ([`AiState::background`], the desktop app,
//! set up by [`start_in_background`]) the handshake itself runs on a worker thread and `wait` is
//! ignored, so no socket I/O ever happens on the UI thread.
//!
//! A job ([`start_job`]) records a [`Fingerprint`] of its targets, asks the helper to write its
//! result files into a new folder `<media cache>/AI/<project id>/<job>/` and runs as an engine
//! [`crate::Job`] (progress, `jobs.cancel`). The job stays unfinished until [`poll`] has applied the
//! result: only if the fingerprint still holds, never during a gesture or dynamic trim, in one undo
//! step that is rolled back whole if any step fails ([`apply_atomic`]). A stale or failed apply
//! fails the job with the reason and leaves the files in the cache, which is kept under
//! [`AiState::cache_cap`].
//!
//! # How a feature hooks in
//!
//! The shared pieces every AI feature builds on (see also ADR 0003, "Adding a feature"):
//!
//! - [`JobSpec::prepare`] runs on the job's thread before the helper is asked, inside the job's
//!   time limit, and writes the helper's input into the job folder: decoded audio
//!   ([`audio::decode_to_wav`]) or frames ([`video::decode_frames`]). Those inputs are deleted once
//!   the helper is done.
//! - [`JobSpec::finish`] runs on the job's thread once the result files are in place, and checks
//!   and opens them ([`video::prepare_sequence`]); what it returns reaches the apply step as
//!   [`PendingAi::prepared`], so applying reads no files on the UI thread.
//! - [`JobSpec::loose`] makes the [`Fingerprint`] depend only on the media the clips play (a
//!   result that does not depend on where a clip is placed).
//! - [`JobSpec::media`]: the result files become project media. The job's thread publishes them
//!   out of the cache into a new folder of their own ([`media_dir`]), never replacing a file, so a
//!   cache prune never takes media the project uses; [`apply_with_media`] imports them.
//!
//! Cancel order, cache isolation and job folders stay as above: a cancel (or a replaced project)
//! that arrives before the result is applied wins, also for a ready result; a job that ends
//! without a result (failed, stopped, out of time) removes its job folder and any media folder it
//! made, so nothing is left behind; a ready result that is not applied goes back to its job folder
//! in the cache, its media folder removed.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use filmcraft_project::{ClipId, ItemId, Label, Marker, MarkerId, MarkerKind, TrackId};
use filmcraft_sidecar::{DEFAULT_PORT, Hello, JobRequest, JobResult, Limits, SidecarClient, SidecarError};
use filmcraft_time::Tick;
use serde_json::{Value, json};

use crate::commands::{CommandSpec, NamedKeys, always, bad, bool_p, clips_p, has_seq, u64_p};
use crate::{EngineError, Result, Session};

/// Why the AI commands are disabled when no helper answers.
pub(crate) const NOT_CONNECTED: &str = "AI helper not running (start craft-ai: craft-suite/sidecar/run.sh, then Clip ▸ AI ▸ Connect AI Helper)";

/// The job kinds whose results this build can apply. A helper may offer more; they are refused
/// here before the helper is asked.
#[cfg(not(test))]
pub const APPLIED_KINDS: &[&str] = &["echo", "enhance", "beats", "stems", "upscale", "interpolate", "reframe", extend::KIND];
/// The test build also applies `testFrames`, the shared code's test kind (`ai_media_tests.rs`).
#[cfg(test)]
pub const APPLIED_KINDS: &[&str] = &["echo", "testFrames", "enhance", "beats", "stems", "upscale", "interpolate", "reframe", extend::KIND];

/// Job folders changed (or heartbeat-touched) within this are never pruned: a job of another
/// window or another FilmCraft.
pub(crate) const PRUNE_MIN_AGE: Duration = Duration::from_secs(600);

/// A file in a running job's folder, rewritten every [`HEARTBEAT_EVERY`] while the job runs and
/// removed when it ends, so another instance's [`prune_cache`] leaves the folder alone.
pub(crate) const HEARTBEAT: &str = ".running";
pub(crate) const HEARTBEAT_EVERY: Duration = Duration::from_secs(60);

/// How many names [`create_job_dir`] tries before it gives up.
const JOB_DIR_TRIES: u32 = 16;

/// The helper connection's state, kept by the session.
pub struct AiState {
    /// The last handshake: `Ok` = a compatible helper, `Err` = why AI commands are disabled.
    /// `None` = never asked.
    pub hello: Option<std::result::Result<Hello, String>>,
    pub port: u16,
    pub limits: Limits,
    /// Where the `AI` cache folder goes; `None` = the media cache.
    pub cache_root: Option<PathBuf>,
    /// Where results that become project media go for an unsaved project ([`media_dir`]);
    /// `None` = the data folder.
    pub media_root: Option<PathBuf>,
    /// Size the AI cache may take; beyond it the oldest finished job folders are deleted when a
    /// job starts.
    pub cache_cap: u64,
    /// The host must never wait on the helper (the desktop app, whose session lives on the UI
    /// thread): handshakes run on a worker thread and `wait` is ignored. Set it before the first
    /// `ai.status` or `ai.connect` ([`start_in_background`]).
    pub background: bool,
    /// A handshake running on a worker thread.
    pub probe: Option<Probe>,
    /// The id this session gave (or checked on) the project, with its project generation: an undo
    /// to a state from before it puts it back.
    pub stamp: Option<(u64, String)>,
    /// Jobs whose results are applied when they finish.
    pub jobs: Vec<PendingAi>,
    /// The token sent to the helper; `None` = read the helper's token file at each request (a
    /// restarted helper writes a new one). Tests set one so they never read the real file.
    pub token: Option<String>,
    /// When the helper was last asked (background hosts ask again every [`REPROBE`], so a helper
    /// started later, or one whose models became ready, is seen without a click).
    pub last_probe: Option<web_time::Instant>,
    /// Visual search jobs and answers ([`search`]).
    pub search: search::State,
    /// Test builds only: the port of the scripted fake helper that paid-service requests may go to
    /// (`extend::use_fake_service`); never in the project or the preferences.
    pub(crate) fake_service: Option<u16>,
}

/// How often a background host asks the helper again.
pub const REPROBE: Duration = Duration::from_secs(30);

impl Default for AiState {
    fn default() -> Self {
        Self {
            hello: None,
            port: DEFAULT_PORT,
            limits: Limits::default(),
            cache_root: None,
            media_root: None,
            cache_cap: 32 << 30,
            background: false,
            probe: None,
            stamp: None,
            jobs: Vec::new(),
            token: None,
            last_probe: None,
            search: search::State::default(),
            fake_service: None,
        }
    }
}

/// A background handshake; `announce` = say how it went (it came from `ai.connect`).
pub struct Probe {
    result: Arc<Mutex<Option<std::result::Result<Hello, String>>>>,
    announce: bool,
    /// The client being asked: when `ai.connect` has installed another one meanwhile, the answer
    /// is stale and the new client is asked next (one probe in flight at a time).
    client: Arc<dyn SidecarClient>,
}

fn same_client(a: &Arc<dyn SidecarClient>, b: &Arc<dyn SidecarClient>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// What a target clip was when its job started.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipPrint {
    pub clip: ClipId,
    pub track: TrackId,
    pub item: ItemId,
    pub media: Option<String>,
    /// Hash of the whole clip (placement, source range, speed, effects, enabled…) and of the media
    /// it shows (file, subclip range, interpretation).
    pub state: u64,
}

/// What a job's result depends on; [`Fingerprint::check`] tells whether it still holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Fingerprint {
    /// Only the media the clips play counts ([`JobSpec::loose`]): the clips' placement, effects
    /// and the sequence settings do not, nor whether their tracks are locked.
    pub loose: bool,
    /// [`Session::project_generation`] when the job started: another project (or the same file
    /// opened again) since then means the result is not applied.
    pub generation: u64,
    pub project: String,
    pub seq: ItemId,
    /// Hash of the sequence settings (frame size, rate…).
    pub settings: u64,
    pub clips: Vec<ClipPrint>,
}

fn hash_json<T: serde::Serialize + ?Sized>(v: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(v).unwrap_or_default().hash(&mut h);
    h.finish()
}

impl Fingerprint {
    fn capture(s: &Session, seq: ItemId, clips: &[ClipId], loose: bool) -> Vec<ClipPrint> {
        let Some(q) = s.project.sequence(seq) else { return Vec::new() };
        clips
            .iter()
            .filter_map(|c| {
                let (track, it) = q.find_item(*c)?;
                let media = s.project.resolve_media(it.item).map(|(_, m, range)| (&m.media, &m.interpret, range));
                let path = media.and_then(|(m, _, _)| match m {
                    filmcraft_project::MediaRef::File { path } => Some(path.clone()),
                    filmcraft_project::MediaRef::Generator(_) => None,
                });
                let state = if loose { hash_json(&(media, it.audio_stream, &it.source_channels)) } else { hash_json(&(it, media)) };
                Some(ClipPrint { clip: *c, track, item: it.item, media: path, state })
            })
            .collect()
    }

    /// `Err(why)` when the project, the sequence or a target clip changed since the job started,
    /// or a target track is locked now.
    pub fn check(&self, s: &Session) -> std::result::Result<(), String> {
        if s.project_generation != self.generation || s.project.id != self.project {
            return Err("another project was opened".into());
        }
        let Some(q) = s.project.sequence(self.seq) else { return Err("the sequence was deleted".into()) };
        if !self.loose && hash_json(&q.settings) != self.settings {
            return Err("the sequence settings changed".into());
        }
        let ids: Vec<ClipId> = self.clips.iter().map(|c| c.clip).collect();
        let now = Self::capture(s, self.seq, &ids, self.loose);
        for c in &self.clips {
            match now.iter().find(|n| n.clip == c.clip) {
                None => return Err("a target clip was deleted".into()),
                Some(n) if n != c => return Err("a target clip changed".into()),
                Some(_) => {}
            }
            if !self.loose && q.track(c.track).is_some_and(|t| t.locked) {
                return Err("a target track is locked".into());
            }
        }
        Ok(())
    }
}

/// A job's checked result, waiting to be applied.
pub struct Ready {
    pub result: JobResult,
    /// The result files: in the job folder, or (a [`JobSpec::media`] job) in its media folder.
    pub files: Vec<PathBuf>,
    pub report: filmcraft_export::Report,
    /// What [`JobSpec::finish`] made of the result on the job's thread.
    pub prepared: Option<Box<dyn std::any::Any + Send>>,
}

/// A running AI job.
pub struct PendingAi {
    pub job: u64,
    pub kind: &'static str,
    pub label: String,
    pub fingerprint: Fingerprint,
    pub out_dir: PathBuf,
    pub outcome: Arc<Mutex<Option<Ready>>>,
    /// What the feature's apply step needs besides the result.
    pub context: Value,
    /// Where the result files go when they become project media ([`JobSpec::media`]): decided
    /// when the job starts, made by the job's thread when the result is in.
    pub media: Option<MediaDir>,
    /// [`Ready::prepared`], handed over when the result is applied.
    pub prepared: Option<Box<dyn std::any::Any + Send>>,
}

impl PendingAi {
    /// The folder the result files are in when the job is ready: its media folder, or the job
    /// folder in the cache.
    pub fn result_dir(&self) -> PathBuf {
        self.media.as_ref().map_or_else(|| self.out_dir.clone(), MediaDir::path)
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The helper is connected, speaks our protocol and offers `feature`.
pub(crate) fn helper_ready(s: &Session, feature: &str) -> std::result::Result<(), String> {
    if s.sidecar.is_none() {
        return Err(NOT_CONNECTED.into());
    }
    match &s.ai.hello {
        None if s.ai.probe.is_some() => Err("contacting the AI helper…".into()),
        None => Err(NOT_CONNECTED.into()),
        Some(Err(why)) => Err(why.clone()),
        Some(Ok(h)) if !h.has(feature) => Err(match h.states.get(feature) {
            Some(st) if st.state == "checking" => format!("the AI helper is checking the {feature} model…"),
            // a locally made model: the reason says how to make it
            Some(st) if st.state == "needs model" => format!("{feature} needs its model: {}", st.reason.as_deref().unwrap_or("see the helper's log")),
            Some(st) => format!("{feature} is unavailable in the AI helper: {}", st.reason.as_deref().unwrap_or(&st.state)),
            None => format!("the AI helper (version {}) does not provide `{feature}` yet", h.version),
        }),
        Some(Ok(_)) => Ok(()),
    }
}

pub(crate) fn commands() -> Vec<CommandSpec> {
    let mut v = vec![
        CommandSpec {
            id: "ai.status",
            label: "AI Helper Status",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            run: status,
            journal: false,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.connect",
            label: "Connect AI Helper",
            menu: &["Clip", "AI"],
            shortcut: None,
            params: r#"{"port":1..65535=9877}"#,
            enabled: always,
            run: connect,
            journal: false,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.enhanceSpeech",
            label: "Enhance Speech…",
            menu: &["Clip", "AI"],
            shortcut: None,
            params: enhance::PARAMS,
            enabled: enhance::enabled,
            run: enhance::run,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.beatGrid",
            label: "Add Beat Markers",
            menu: &["Sequence", "AI"],
            shortcut: None,
            params: beats::GRID_PARAMS,
            enabled: beats::grid_enabled,
            run: beats::run_grid,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.musicFit",
            label: "Fit Music to Length…",
            menu: &["Sequence", "AI"],
            shortcut: None,
            params: beats::FIT_PARAMS,
            enabled: beats::fit_enabled,
            run: beats::run_fit,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.stems",
            label: "Extract Stems…",
            menu: &["Clip", "AI"],
            shortcut: None,
            params: stems::PARAMS,
            enabled: stems::enabled,
            run: stems::run,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.upscale",
            label: "High-Quality Upscale (not AI-enhanced)…",
            menu: &["Clip", "AI"],
            shortcut: None,
            params: upscale::PARAMS,
            enabled: upscale::enabled,
            run: upscale::run,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.interpolate",
            label: "Interpolate Frames…",
            menu: &["Clip", "AI"],
            shortcut: None,
            params: interpolate::PARAMS,
            enabled: interpolate::enabled,
            run: interpolate::run,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.reframe",
            label: "Auto Reframe (Tracked)…",
            menu: &["Clip", "AI"],
            shortcut: None,
            params: reframe::PARAMS,
            enabled: reframe::enabled,
            run: reframe::run,
            journal: true,
            named: NamedKeys::NONE,
        },
        CommandSpec {
            id: "ai.echo",
            label: "AI Helper Echo Test",
            menu: &[],
            shortcut: None,
            params: r#"{"clips":[id]?,"steps":n?,"failStep":n?,"wait":bool=false}"#,
            enabled: |s| {
                helper_ready(s, "echo")?;
                has_seq(s)?;
                if s.state.selection.is_empty() { Err("select a clip in the timeline".into()) } else { Ok(()) }
            },
            run: echo,
            journal: true,
            named: NamedKeys::NONE,
        },
    ];
    v.extend(extend::commands());
    v
}

// ---------- connection ----------

/// Set up a host whose session lives on the UI thread (the desktop app): every handshake from now
/// on runs on a worker thread and `wait` is ignored; then ask a helper that may already be
/// running. Call it before any other `ai.*` command.
pub fn start_in_background(s: &mut Session) -> Result<Value> {
    s.ai.background = true;
    s.execute("ai.status", json!({}))
}

/// Handshake again with the installed client, or (none installed) with a helper on the
/// configured port, and cache the outcome for the commands' `enabled`. With
/// [`AiState::background`] it runs on a worker thread and [`poll`] picks it up.
pub fn refresh(s: &mut Session, announce: bool) {
    s.ai.last_probe = Some(web_time::Instant::now());
    if s.sidecar.is_none() {
        s.sidecar = tcp_client(s.ai.port, s.ai.limits, s.ai.token.clone());
    }
    let Some(client) = s.sidecar.clone() else {
        s.ai.hello = Some(Err(NOT_CONNECTED.into()));
        return;
    };
    if !s.ai.background {
        s.ai.hello = Some(handshake(&*client));
        return;
    }
    // one probe at a time: a probe of an older client is left to finish, its answer is dropped
    // and this client is asked then ([`poll_probe`])
    if let Some(p) = s.ai.probe.as_mut() {
        p.announce |= announce;
        return;
    }
    let result: Arc<Mutex<Option<std::result::Result<Hello, String>>>> = Arc::default();
    let out = result.clone();
    let probed = client.clone();
    let run = move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handshake(&*client)));
        *lock(&out) = Some(r.unwrap_or_else(|_| Err("internal error while contacting the AI helper (see the crash log)".into())));
    };
    match std::thread::Builder::new().name("filmcraft-ai-probe".into()).spawn(run) {
        Ok(_) => s.ai.probe = Some(Probe { result, announce, client: probed }),
        Err(e) => s.ai.hello = Some(Err(format!("cannot contact the AI helper: {e}"))),
    }
}

fn handshake(c: &dyn SidecarClient) -> std::result::Result<Hello, String> {
    match c.hello() {
        Ok(h) => h.check().map(|_| h).map_err(|e| e.to_string()),
        Err(SidecarError::NotRunning { .. }) => Err(NOT_CONNECTED.into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Take a finished background handshake.
fn poll_probe(s: &mut Session) {
    let Some(p) = &s.ai.probe else { return };
    let Some(r) = lock(&p.result).take() else { return };
    let announce = p.announce;
    let current = s.sidecar.as_ref().is_some_and(|c| same_client(c, &p.client));
    s.ai.probe = None;
    if !current {
        // answered for a client `ai.connect` has replaced: ask the current one instead
        refresh(s, announce);
        return;
    }
    if announce {
        match &r {
            Ok(h) => s.toast(format!("AI helper connected (version {})", h.version)),
            Err(e) => s.error_toast("ai.connect", e.clone()),
        }
    }
    s.ai.hello = Some(r);
}

#[cfg(not(target_arch = "wasm32"))]
fn tcp_client(port: u16, limits: Limits, token: Option<String>) -> Option<Arc<dyn SidecarClient>> {
    let client = filmcraft_sidecar::TcpClient::new(port, limits);
    Some(Arc::new(match token {
        Some(t) => client.with_token(t),
        None => client,
    }))
}

#[cfg(target_arch = "wasm32")]
fn tcp_client(_: u16, _: Limits, _: Option<String>) -> Option<Arc<dyn SidecarClient>> {
    None
}

fn status_json(s: &Session) -> Value {
    let (h, reason) = match &s.ai.hello {
        Some(Ok(h)) => (Some(h), None),
        Some(Err(e)) => (None, Some(e.clone())),
        None => (None, Some(NOT_CONNECTED.to_string())),
    };
    json!({
        "connected": h.is_some(),
        "probing": s.ai.probe.is_some(),
        "port": s.ai.port,
        "version": h.map(|h| h.version.clone()),
        "protocol": h.map(|h| h.protocol),
        "needProtocol": filmcraft_sidecar::PROTOCOL_VERSION,
        "features": h.map(|h| h.features.clone()).unwrap_or_default(),
        // ready / needs download (offered: the first job downloads the model) / checking /
        // unavailable, with the reason
        "featureStates": h.map(|h| json!(h.states)).unwrap_or_else(|| json!({})),
        // what this build can apply; a helper feature outside this list is not offered here
        "appliedKinds": APPLIED_KINDS,
        "reason": reason,
        "jobs": s.ai.jobs.len(),
    })
}

fn status(s: &mut Session, _: &Value) -> Result<Value> {
    refresh(s, false);
    Ok(status_json(s))
}

fn connect(s: &mut Session, p: &Value) -> Result<Value> {
    if let Some(port) = p.get("port").filter(|v| !v.is_null()) {
        let port = port.as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| *n > 0);
        s.ai.port = port.ok_or_else(|| bad("ai.connect", "`port` must be 1..65535"))?;
    }
    // a new client and no capabilities until it answers; a probe still in flight is for the old
    // client, so its answer will be dropped ([`poll_probe`])
    s.sidecar = None;
    s.ai.hello = None;
    refresh(s, true);
    match &s.ai.hello {
        Some(Err(e)) if s.ai.probe.is_none() => Err(EngineError::Other(e.clone())),
        _ => Ok(status_json(s)),
    }
}

// ---------- project id and cache ----------

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` in hex digits: the only project id used as a folder name.
pub fn is_uuid(id: &str) -> bool {
    id.len() == 36 && id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// 128 random bits from the standard library's randomly seeded hasher, the time and a counter; no
/// dependency, good enough to name a folder.
fn random_words() -> (u64, u64) {
    use std::hash::BuildHasher;
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let t = web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let word = |k: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(t);
        h.write_u64(n);
        h.write_u64(k);
        h.finish()
    };
    (word(0), word(1))
}

/// A random (version 4) UUID.
fn new_uuid() -> String {
    let (a, b) = random_words();
    let a = (a & !0xf000) | 0x4000; // version 4
    let b = (b & !(0xc << 60)) | (0x8 << 60); // RFC 4122 variant
    format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xffff, a & 0xffff, b >> 48, b & 0xffff_ffff_ffff)
}

/// The project's id. A project without one, or with anything but a UUID (a hand-edited or
/// hostile file), gets a new one now, and the project becomes modified so it is saved. The
/// session remembers it, so undoing to a state from before keeps it ([`restamp`]); the undo
/// snapshots are not rewritten.
pub fn ensure_project_id(s: &mut Session) -> String {
    let id = if is_uuid(&s.project.id) {
        s.project.id.clone()
    } else {
        let id = new_uuid();
        Arc::make_mut(&mut s.project).id = id.clone();
        s.bump();
        id
    };
    s.ai.stamp = Some((s.project_generation, id.clone()));
    id
}

/// Put the session's project id back after undo / redo restored a snapshot from before it.
pub(crate) fn restamp(s: &mut Session) {
    if let Some((g, id)) = &s.ai.stamp
        && *g == s.project_generation
        && s.project.id != *id
    {
        let id = id.clone();
        Arc::make_mut(&mut s.project).id = id;
    }
}

pub(crate) fn cache_root(s: &Session) -> PathBuf {
    let root = s.ai.cache_root.clone().or_else(|| s.media_cache_dir()).or_else(|| crate::autosave::default_data_dir().map(|d| d.join("Media Cache")));
    root.unwrap_or_else(|| crate::temp_dir().join("FilmCraft Media Cache"))
}

/// `<media cache>/AI/<project id>`; refused unless `project_id` is a UUID (it comes from the project
/// file) and the folder lies directly inside `<media cache>/AI`. Only names the folder:
/// [`open_project_cache`] makes it, safely.
pub fn project_cache_dir(s: &Session, project_id: &str) -> Result<PathBuf> {
    if !is_uuid(project_id) {
        return Err(EngineError::Other(format!("project id `{}` is not a UUID", project_id.chars().take(40).collect::<String>())));
    }
    let ai = cache_root(s).join("AI");
    let dir = ai.join(project_id);
    if dir.parent() != Some(ai.as_path()) {
        return Err(EngineError::Other("the project's AI cache folder is outside the cache".into()));
    }
    Ok(dir)
}

/// `dir` as a real folder (made when missing): never a symbolic link (or a Windows junction), so a
/// link planted in the cache cannot send the helper's writes elsewhere.
pub(crate) fn real_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let m = std::fs::symlink_metadata(dir)?;
    if m.file_type().is_symlink() || !m.is_dir() {
        return Err(std::io::Error::other(format!("{} is not a plain folder (a link?)", dir.display())));
    }
    Ok(())
}

/// Make (or check) `<cache root>/AI/<project id>/`: the cache root itself is the user's setting and
/// may be anywhere (made with its parents); the `AI` folder and the project's folder below it must
/// be plain folders, not links, and the project's folder must resolve to a folder directly inside
/// the resolved `AI` folder. Returns the resolved project folder.
pub(crate) fn open_project_cache(s: &Session, project_id: &str) -> Result<PathBuf> {
    let dir = project_cache_dir(s, project_id)?;
    let fail = |e: std::io::Error| EngineError::Other(format!("AI cache {}: {e}", dir.display()));
    let ai = dir.parent().map(Path::to_path_buf).ok_or_else(|| EngineError::Other("the AI cache has no parent folder".into()))?;
    if let Some(root) = ai.parent() {
        std::fs::create_dir_all(root).map_err(fail)?;
    }
    real_dir(&ai).map_err(fail)?;
    real_dir(&dir).map_err(fail)?;
    let (ai_real, dir_real) = (ai.canonicalize().map_err(fail)?, dir.canonicalize().map_err(fail)?);
    if dir_real.parent() != Some(ai_real.as_path()) {
        return Err(EngineError::Other(format!("the AI cache folder {} leads outside the cache", dir.display())));
    }
    Ok(dir_real)
}

/// Make a new, empty job folder inside `project_dir` named by `name()` (tried again with the next
/// name when one exists already, as a file, folder or link): `create_dir` makes it or fails, so a
/// folder is never shared with another job, another window or another FilmCraft, and never
/// follows a link.
pub(crate) fn create_job_dir(project_dir: &Path, mut name: impl FnMut() -> String) -> std::io::Result<PathBuf> {
    let mut last = None;
    for _ in 0..JOB_DIR_TRIES {
        let dir = project_dir.join(name());
        if dir.parent() != Some(project_dir) {
            return Err(std::io::Error::other("a job folder name must be one plain name"));
        }
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free job folder name")))
}

/// `<kind>-<milliseconds>-<process id>-<random>`: unique across instances (the folder itself is
/// made exclusively, [`create_job_dir`]).
pub(crate) fn job_dir_name(kind: &str) -> String {
    let ms = web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let (r, _) = random_words();
    // no process ids in a browser (std's call would panic there)
    let pid = if cfg!(target_arch = "wasm32") { 0 } else { std::process::id() };
    format!("{kind}-{ms}-{pid}-{r:016x}")
}

/// Bytes in the files under `dir` (symbolic links not followed), bounded in depth and entries.
fn dir_size(dir: &Path, depth: u32, budget: &mut u32) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0u64;
    for e in rd.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
        if m.is_file() {
            n = n.saturating_add(m.len());
        } else if m.is_dir() && depth > 0 {
            n = n.saturating_add(dir_size(&e.path(), depth - 1, budget));
        }
    }
    n
}

/// Keep the AI cache under `cap` bytes: delete the oldest job folders (`<ai root>/<project>/<job>/`)
/// first, never one in `keep` (jobs still running or waiting to be applied) nor one changed, or
/// whose [`HEARTBEAT`] was touched, within `min_age`. Links are never followed. Returns how many
/// were deleted.
pub fn prune_cache(ai_root: &Path, cap: u64, keep: &[PathBuf], min_age: Duration) -> usize {
    let dirs = |p: &Path| -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(p) else { return Vec::new() };
        rd.flatten().take(10_000).map(|e| e.path()).filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())).collect()
    };
    let mut jobs = Vec::new();
    let mut total = 0u64;
    let mut budget = 200_000u32;
    for project in dirs(ai_root) {
        for job in dirs(&project) {
            let size = dir_size(&job, 4, &mut budget);
            let changed = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
            let modified = changed(&job).max(changed(&job.join(HEARTBEAT)));
            total = total.saturating_add(size);
            jobs.push((modified, size, job));
        }
    }
    if total <= cap {
        return 0;
    }
    jobs.sort_by_key(|j| j.0);
    let now = std::time::SystemTime::now();
    let mut deleted = 0;
    for (modified, size, job) in jobs {
        if total <= cap {
            break;
        }
        let young = modified.is_none_or(|t| now.duration_since(t).unwrap_or_default() < min_age);
        if young || keep.contains(&job) {
            continue;
        }
        if std::fs::remove_dir_all(&job).is_ok() {
            total = total.saturating_sub(size);
            deleted += 1;
        }
    }
    deleted
}

// ---------- jobs ----------

/// One AI job to start ([`start_job`]).
pub struct JobSpec<'a> {
    pub kind: &'static str,
    pub label: &'a str,
    pub clips: &'a [ClipId],
    /// Sent to the helper.
    pub params: Value,
    /// Kept for the apply step (and given to [`JobSpec::finish`]).
    pub context: Value,
    /// Wall-clock limit for this job (default: [`Limits::timeout`]).
    pub timeout: Option<Duration>,
    /// Runs on the job's thread before the helper is asked, inside the job's time limit: writes
    /// the helper's input files into the job folder (decoded audio, frames) and returns them in
    /// place of the media paths; they are deleted once the helper is done. Gets the folder,
    /// whether to stop (cancelled or out of time) and a progress callback (0..1).
    pub prepare: Option<Prepare>,
    /// Runs on the job's thread once the result files are in place (in the media folder for
    /// [`JobSpec::media`]): checks and opens them, so applying reads no files on the UI thread.
    /// What it returns becomes [`PendingAi::prepared`]; an error fails the job.
    pub finish: Option<Finisher>,
    /// See [`Fingerprint::loose`].
    pub loose: bool,
    /// The result files become project media: the job's thread publishes them out of the cache
    /// into a new folder ([`media_dir`]; a copy, with progress, when that is on another volume)
    /// before the result is applied, so a cache prune never removes media the project uses.
    pub media: bool,
    /// Most result files this job may return (default: [`Limits::max_files`]). A job that knows
    /// how many files it expects (one per frame) sets that number, so a frame job is not refused
    /// by the general limit and a helper that writes more is.
    pub max_files: Option<usize>,
    /// Most bytes the result files of this job may take together (default:
    /// [`Limits::max_result_bytes`]); a frame job sets its own bound, checked before it starts.
    pub max_result_bytes: Option<u64>,
}

impl Default for JobSpec<'_> {
    fn default() -> Self {
        Self {
            kind: "",
            label: "",
            clips: &[],
            params: Value::Null,
            context: Value::Null,
            timeout: None,
            prepare: None,
            finish: None,
            loose: false,
            media: false,
            max_files: None,
            max_result_bytes: None,
        }
    }
}

/// See [`JobSpec::prepare`].
pub type Prepare = Box<dyn FnOnce(&Path, &dyn Fn() -> bool, &mut dyn FnMut(f64)) -> std::result::Result<Vec<String>, String> + Send>;

/// See [`JobSpec::finish`]: gets the result files, the job's context, the host's services and
/// whether to stop.
pub type Finisher = fn(&[PathBuf], &Value, &dyn crate::Services, &dyn Fn() -> bool) -> std::result::Result<Box<dyn std::any::Any + Send>, String>;

/// Start a `kind` job on `clips` of the active sequence (see the module docs). `wait` runs it to
/// the end, result applied, before returning (not in a [`AiState::background`] host).
pub fn start_job(s: &mut Session, spec: JobSpec, wait: bool) -> Result<Value> {
    let JobSpec { kind, label, clips, params, context, timeout, prepare, finish, loose, media, max_files, max_result_bytes } = spec;
    if !APPLIED_KINDS.contains(&kind) {
        return Err(EngineError::Other(format!("`{kind}` jobs are not supported by this build")));
    }
    let client = s.sidecar.clone().ok_or_else(|| EngineError::Other(NOT_CONNECTED.into()))?;
    helper_ready(s, kind).map_err(EngineError::Other)?;
    let wait = wait && !s.ai.background;
    let seq = s.state.active_sequence.ok_or(EngineError::NoSequence)?;
    let prints = Fingerprint::capture(s, seq, clips, loose);
    if prints.is_empty() {
        return Err(EngineError::Other("none of the clips is in the open sequence".into()));
    }
    let project = ensure_project_id(s);
    let mut inputs: Vec<String> = Vec::new();
    for m in prints.iter().filter_map(|c| c.media.clone()) {
        if !inputs.contains(&m) {
            inputs.push(m);
        }
    }
    let project_dir = open_project_cache(s, &project)?;
    let out_dir = create_job_dir(&project_dir, || job_dir_name(kind)).map_err(|e| EngineError::Other(format!("AI cache {}: {e}", project_dir.display())))?;
    let job_name = out_dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let media = media.then(|| media_dir(s, kind, &job_name, &project));
    let id = s.next_job_id();
    let req = JobRequest { kind: kind.into(), inputs, params, out_dir: out_dir.to_string_lossy().into() };
    let settings = s.project.sequence(seq).map(|q| hash_json(&q.settings)).unwrap_or_default();
    let fingerprint = Fingerprint { loose, generation: s.project_generation, project, seq, settings, clips: prints };
    let keep: Vec<PathBuf> = s.ai.jobs.iter().map(|j| j.out_dir.clone()).chain([out_dir.clone()]).collect();
    let (ai_root, cap) = (project_dir.parent().map(Path::to_path_buf).unwrap_or_else(|| project_dir.clone()), s.ai.cache_cap);

    let job = crate::Job::new(id, label.to_string(), crate::JobKind::Other);
    job.progress.total.store(1000, Ordering::Relaxed);
    if matches!(&s.ai.hello, Some(Ok(h)) if h.states.get(kind).is_some_and(|st| st.state == "needs download")) {
        let m = format!("{label}: the AI helper downloads the {kind} model first (once)");
        *lock(&job.progress.status) = m.clone();
        s.log.push(crate::panels::Level::Info, "ai", m);
    }
    let outcome: Arc<Mutex<Option<Ready>>> = Arc::default();
    let limits = Limits {
        timeout: timeout.unwrap_or(s.ai.limits.timeout).min(s.ai.limits.timeout),
        max_files: max_files.unwrap_or(s.ai.limits.max_files),
        max_result_bytes: max_result_bytes.unwrap_or(s.ai.limits.max_result_bytes),
        ..s.ai.limits
    };
    let (prog, res, out, to) = (job.progress.clone(), job.result.clone(), outcome.clone(), media.clone());
    let (finish_context, services) = (context.clone(), s.services.clone());
    let run = move || {
        let dir = PathBuf::from(&req.out_dir);
        let beat = dir.join(HEARTBEAT);
        let _ = std::fs::write(&beat, b"running\n");
        prune_cache(&ai_root, cap, &keep, PRUNE_MIN_AGE);
        let t0 = web_time::Instant::now();
        let mut last_beat = t0;
        let cancelled = || prog.cancel.load(Ordering::Relaxed);
        let mut on_progress = |f: f64, st: &str| {
            prog.done.store((f.clamp(0.0, 1.0) * 1000.0) as u64, Ordering::Relaxed);
            *lock(&prog.status) = st.to_string();
            if last_beat.elapsed() >= HEARTBEAT_EVERY {
                last_beat = web_time::Instant::now();
                let _ = std::fs::write(&beat, b"running\n");
            }
        };
        let mut req = req;
        // the preparation counts against the job's time limit too
        let late = || t0.elapsed() > limits.timeout;
        let stop = || cancelled() || late();
        let mut scratch = Vec::new();
        let prepared = match prepare {
            Some(prepare) => {
                *lock(&prog.status) = "Preparing the input".into();
                let mut step = |f: f64| prog.done.store((f.clamp(0.0, 1.0) * 50.0) as u64, Ordering::Relaxed);
                prepare(&dir, &stop, &mut step).map(|inputs| {
                    scratch = inputs.clone();
                    req.inputs = inputs;
                })
            }
            None => Ok(()),
        };
        let r = match prepared {
            // a cancel that came while the input was prepared stops the job before the helper is asked
            Ok(()) if cancelled() => Err(SidecarError::Cancelled),
            Ok(()) if late() => Err(SidecarError::Timeout(limits.timeout.as_secs())),
            Ok(()) => {
                let left = Limits { timeout: limits.timeout.saturating_sub(t0.elapsed()), ..limits };
                filmcraft_sidecar::drive(&*client, &req, &left, &cancelled, &mut on_progress)
            }
            Err(_) if cancelled() => Err(SidecarError::Cancelled),
            Err(_) if late() => Err(SidecarError::Timeout(limits.timeout.as_secs())),
            Err(e) => Err(SidecarError::Local(format!("preparing the input: {e}"))),
        };
        // inputs made for the helper are not needed once it is done (only files in the job folder)
        for f in scratch.iter().map(PathBuf::from).filter(|f| f.parent() == Some(dir.as_path())) {
            let _ = std::fs::remove_file(f);
        }
        let _ = std::fs::remove_file(&beat);
        // results that become media leave the cache here, off the UI thread
        let r = match (r, &to) {
            (Ok((result, files)), Some(m)) => {
                let total: u64 = files.iter().filter_map(|f| std::fs::symlink_metadata(f).ok()).map(|m| m.len()).sum();
                let target = m.path();
                let mut copied = |n: u64| {
                    *lock(&prog.status) = format!("Copying the result to {}: {} %", target.display(), n.saturating_mul(100) / total.max(1));
                };
                match stage(&files, &dir, m, limits.max_result_bytes, &cancelled, &mut copied) {
                    Ok(files) => Ok((result, files)),
                    Err(_) if cancelled() => Err(SidecarError::Cancelled),
                    Err(e) => Err(SidecarError::Local(format!("moving the result to {}: {e}", target.display()))),
                }
            }
            (r, _) => r,
        };
        // the feature's own check of the result, still off the UI thread
        let mut prepared = None;
        let r = match (r, finish) {
            (Ok((result, files)), Some(f)) => {
                *lock(&prog.status) = "Checking the result".into();
                match f(&files, &finish_context, &*services, &cancelled) {
                    Ok(p) => {
                        prepared = Some(p);
                        Ok((result, files))
                    }
                    Err(e) => {
                        // the staged media go: the job ends without a result
                        if let Some(m) = &to {
                            remove_media(&files, m);
                        }
                        Err(if cancelled() { SidecarError::Cancelled } else { SidecarError::Local(format!("checking the result: {e}")) })
                    }
                }
            }
            (r, _) => r,
        };
        match r {
            // finished by `poll` once the result is applied (or dropped)
            Ok((result, files)) => {
                *lock(&prog.status) = format!("{} result file(s) ready; applying", files.len());
                let bytes = files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
                let report = filmcraft_export::Report { seconds: t0.elapsed().as_secs_f64(), bytes, ..Default::default() };
                *lock(&out) = Some(Ready { result, files, report, prepared });
            }
            Err(e) => {
                // a job that ends without a result leaves nothing behind: its folder goes with the
                // inputs, partial frames and whatever the helper wrote (a plain folder this job
                // made, inside the checked cache; links in it are removed, never followed)
                let _ = std::fs::remove_dir_all(&dir);
                let m = if matches!(e, SidecarError::Cancelled) { "stopped".to_string() } else { e.to_string() };
                *lock(&prog.status) = if m == "stopped" { "Stopped: nothing was changed".into() } else { m.clone() };
                crate::export_tools::fail_job(&prog, &res, m);
            }
        }
    };
    let run = crate::export_tools::guard_job(job.progress.clone(), job.result.clone(), run);
    let res = job.result.clone();
    s.jobs.push(job);
    s.ai.jobs.push(PendingAi { job: id, kind, label: label.to_string(), fingerprint, out_dir: out_dir.clone(), outcome, context, media, prepared: None });
    if wait || cfg!(target_arch = "wasm32") {
        run();
        poll(s);
    } else if let Err(e) = crate::export_tools::spawn_job(s, id, &format!("filmcraft-ai-{kind}"), run) {
        // no worker: the job was failed with the reason and must not wait to be applied; its
        // folder, made for it, goes
        s.ai.jobs.retain(|j| j.job != id);
        let _ = std::fs::remove_dir_all(&out_dir);
        return Err(e);
    }
    let dir = out_dir.to_string_lossy();
    match lock(&res).clone() {
        Some(Err(e)) => Err(EngineError::Other(e)),
        Some(Ok(_)) => Ok(json!({"job": id, "outDir": dir, "applied": true})),
        // waited, but the result waits for a gesture to end: applied by a later poll
        None if wait => Ok(json!({"job": id, "outDir": dir, "applied": false, "pending": true})),
        None => Ok(json!({"job": id, "outDir": dir, "background": true})),
    }
}

/// `jobs.cancel` for an AI job, run by [`Session::execute`] before it applies ready results: a
/// cancel that reaches the session before the result is applied wins, and the result is kept in
/// its job folder instead. Any other job id is left alone.
pub(crate) fn cancel_job(s: &Session, id: u64) {
    if (s.ai.jobs.iter().any(|pj| pj.job == id) || s.ai.search.has_job(id))
        && let Some(j) = s.jobs.iter().find(|j| j.id == id)
    {
        j.progress.cancel.store(true, Ordering::Relaxed);
    }
}

/// Apply results that are ready, one undo step each, and finish their jobs; a result whose
/// fingerprint no longer holds fails its job with the reason. Results wait while a gesture or a
/// dynamic trim is in progress. Jobs of a project that was replaced are cancelled. Called once
/// per UI frame from [`Session::poll_persistence`], before each outermost command in
/// [`Session::execute`] (so headless hosts, the CLI and MCP finish background jobs), and after
/// `wait` runs.
pub fn poll(s: &mut Session) {
    poll_probe(s);
    if s.ai.background && s.ai.probe.is_none() && s.ai.last_probe.is_some_and(|t| t.elapsed() >= REPROBE) {
        refresh(s, false);
    }
    for pj in &s.ai.jobs {
        if pj.fingerprint.generation != s.project_generation
            && let Some(j) = s.jobs.iter().find(|j| j.id == pj.job)
        {
            j.progress.cancel.store(true, Ordering::Relaxed);
        }
    }
    let busy = s.gesture_in_progress || s.trim_play.dynamic.is_some();
    let mut i = 0;
    while let Some(pj) = s.ai.jobs.get(i) {
        let Some(job) = s.jobs.iter().find(|j| j.id == pj.job).cloned() else {
            s.ai.jobs.remove(i);
            continue;
        };
        // failed or stopped in the worker: nothing to apply
        if lock(&job.result).is_some() {
            s.ai.jobs.remove(i);
            continue;
        }
        let cancelled = job.progress.cancel.load(Ordering::Relaxed);
        if lock(&pj.outcome).is_none() || (busy && !cancelled) {
            i += 1;
            continue;
        }
        let mut pj = s.ai.jobs.remove(i);
        let Some(mut ready) = lock(&pj.outcome).take() else { continue };
        let kept = format!("the result was not applied (kept in {})", pj.out_dir.display());
        let r = if cancelled {
            let m = format!("stopped; {kept}");
            s.log.push(crate::panels::Level::Warning, "ai", format!("{}: {m}", pj.label));
            Err(m)
        } else if let Err(why) = pj.fingerprint.check(s) {
            let m = format!("{why} while the AI job ran; {kept}");
            let message = format!("{}: {m}", pj.label);
            s.log.push(crate::panels::Level::Warning, "ai", message.clone());
            s.events.push(crate::Event::Toast { message, error: false });
            Err(m)
        } else {
            // what a finisher prepared from the files names them where they are: those stay
            if ready.prepared.is_none() {
                relocate(s, &mut pj, &mut ready.files);
            } else if let Some(m) = &pj.media
                && media_dir(s, pj.kind, &m.parts.last().cloned().unwrap_or_default(), &pj.fingerprint.project).path() != m.path()
            {
                s.log.push(crate::panels::Level::Info, "ai", format!("{}: the result stays in {}", pj.label, m.path().display()));
            }
            pj.prepared = ready.prepared.take();
            // The apply step runs inside a poll, which is outside any command (a UI frame, or
            // before the outermost command). Commands it runs (`file.import`, transitions...) are
            // nested: as outermost ones they would poll again and apply another job's result
            // inside this one's undo step, rolled back with it when this one fails although that
            // job says it was applied. A panic here must not leave the depth raised.
            s.exec_depth = s.exec_depth.saturating_add(1);
            let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(s, &pj, &ready.result, &ready.files)));
            s.exec_depth = s.exec_depth.saturating_sub(1);
            let applied = applied.unwrap_or_else(|_| Err(EngineError::Other("internal error while applying the result (see the crash log)".into())));
            match applied {
                Ok(()) => {
                    // applied: the project's media were published out of it ([`JobSpec::media`]);
                    // the job folder is no longer needed
                    let _ = std::fs::remove_dir_all(&pj.out_dir);
                    if let Some(m) = &pj.media {
                        ready.report.path = m.path().to_string_lossy().to_string();
                        ready.report.extra_files = ready.files.iter().map(|f| f.to_string_lossy().to_string()).collect();
                    }
                    Ok(ready.report)
                }
                Err(e) => {
                    let m = format!("{e}; nothing was changed");
                    s.error_toast("ai", format!("{}: {m}", pj.label));
                    Err(m)
                }
            }
        };
        // not applied: media files go back to the job folder in the cache, their folder removed
        if r.is_err() {
            unstage(s, &pj, std::mem::take(&mut ready.files));
        }
        match r {
            Ok(report) => {
                *lock(&job.progress.status) = "Applied".into();
                *lock(&job.result) = Some(Ok(report));
                job.progress.finished.store(true, Ordering::Release);
            }
            Err(e) => {
                *lock(&job.progress.status) = e.clone();
                crate::export_tools::fail_job(&job.progress, &job.result, e);
            }
        }
    }
    // visual search jobs apply nothing to the project: they are only finished here
    search::poll(s);
}

// ---------- results that become project media ----------

/// Where the results of one [`JobSpec::media`] job live: `root` (next to the saved project, a
/// scratch disk or the data folder; the user's place, which may be anywhere) and the folders
/// below it that FilmCraft makes, the last one the job's own.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaDir {
    pub root: PathBuf,
    pub parts: Vec<String>,
}

impl MediaDir {
    /// The job's media folder.
    pub fn path(&self) -> PathBuf {
        self.parts.iter().fold(self.root.clone(), |p, part| p.join(part))
    }
}

/// Where results that become project media live (never pruned), for job folder `job` of a `kind`
/// job: in Project Settings ▸ Scratch Disks ▸ Captured when that is set (and trusted), else next to
/// the saved project, as `<project name> AI Media/<kind>/<job>/`; for an unsaved project
/// `<scratch disk, or AiState::media_root, or the data folder>/AI Media/<project id>/<kind>/<job>/`.
/// (Saving an unsaved project before the result is applied moves them next to it when that is a
/// link on the same volume and no [`JobSpec::finish`] prepared them; otherwise they stay where
/// they are and the project points there.) Only names the folder: the job's thread makes it
/// ([`stage`]).
pub fn media_dir(s: &Session, kind: &str, job: &str, project: &str) -> MediaDir {
    let path = s.path.as_deref().filter(|_| !cfg!(target_arch = "wasm32"));
    let saved = path.map(Path::new).and_then(Path::parent).filter(|d| !d.as_os_str().is_empty());
    let scratch = crate::project_tools::trusted_scratch(s.project.settings.scratch.captured.as_deref(), path, &s.prefs.auto_save.scratch_folders);
    let plain = |name: &str| -> String {
        let n: String = name.chars().map(|c| if matches!(c, '/' | '\\' | ':' | '\0') || c.is_control() { '_' } else { c }).collect();
        let n = n.trim().trim_matches('.').to_string();
        if n.is_empty() { "_".into() } else { n }
    };
    let (root, mut parts) = match (scratch, saved) {
        (scratch, Some(dir)) => {
            let name: String = s.project.name.chars().take(100).collect();
            (scratch.unwrap_or_else(|| dir.to_path_buf()), vec![format!("{} AI Media", plain(&name))])
        }
        (scratch, None) => {
            let root = scratch.or_else(|| s.ai.media_root.clone()).or_else(crate::autosave::default_data_dir).unwrap_or_else(crate::temp_dir);
            (root, vec!["AI Media".to_string(), plain(project)])
        }
    };
    parts.push(plain(kind));
    parts.push(plain(job));
    MediaDir { root, parts }
}

/// Make the job's media folder `m`, new and empty: the root is made with its parents when missing
/// (it is the user's place), every folder below it must be a plain folder, never a link, and the
/// job's own folder is made exclusively (it must not exist yet).
fn open_media_dir(m: &MediaDir) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(&m.root)?;
    let mut dir = m.root.clone();
    let n = m.parts.len();
    for (k, part) in m.parts.iter().enumerate() {
        let next = dir.join(part);
        if next.parent() != Some(dir.as_path()) {
            return Err(std::io::Error::other(format!("{part}: not one plain folder name")));
        }
        if k + 1 == n {
            std::fs::create_dir(&next)?;
            let meta = std::fs::symlink_metadata(&next)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::other(format!("{} is not a plain folder (a link?)", next.display())));
            }
        } else {
            real_dir(&next)?;
        }
        dir = next;
    }
    Ok(dir)
}

/// Remove the job's media folder and the folders above it that FilmCraft made, each only when it
/// is empty (another job's media stay).
fn remove_media_dir(m: &MediaDir) {
    for d in m.path().ancestors().take(m.parts.len()) {
        match std::fs::remove_dir(d) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => break,
            _ => {}
        }
    }
}

/// Remove staged media `files` (only those in `m`'s folder) and the folder.
fn remove_media(files: &[PathBuf], m: &MediaDir) {
    let dir = m.path();
    for f in files.iter().filter(|f| f.parent() == Some(dir.as_path())) {
        let _ = std::fs::remove_file(f);
    }
    remove_media_dir(m);
}

/// Whether `path` is still the file `file` was opened from (not a link or another file put in its
/// place).
fn is_same_file(file: &std::fs::File, path: &Path) -> bool {
    let (Ok(a), Ok(b)) = (file.metadata(), std::fs::symlink_metadata(path)) else { return false };
    if !b.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len()
    }
}

/// Publish the result file `from` (a regular file inside `root`, at most `max_bytes`: checked again
/// on the open file) as the new file `to`, never replacing anything there: a hard link (same
/// volume) or a copy made with `create_new`, then `from` is removed. A copy that fails or stops
/// removes what it wrote.
fn publish(from: &Path, to: &Path, root: &Path, max_bytes: u64, stop: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64)) -> std::io::Result<()> {
    let mut src = filmcraft_sidecar::open_result(from, root, max_bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    match std::fs::hard_link(from, to) {
        Ok(()) => {
            if !is_same_file(&src, to) {
                let _ = std::fs::remove_file(to);
                return Err(std::io::Error::other(format!("{} changed while it was published", from.display())));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e),
        // another volume (or no links there): a copy into a file made new here (a file that is
        // there already makes this fail, and is left alone)
        Err(_) => {
            let dst = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
            if let Err(e) = copy_new(&mut src, dst, max_bytes, stop, progress) {
                let _ = std::fs::remove_file(to);
                return Err(e);
            }
        }
    }
    // a source that cannot be removed stays in the cache, which is pruned
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// Copy the open file `src` (at most `max_bytes`) into `dst`, a file just made, in 8 MB pieces,
/// telling `progress` the bytes copied so far; stops (an error) when `stop` says so.
fn copy_new(src: &mut std::fs::File, mut dst: std::fs::File, max_bytes: u64, stop: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64)) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let mut src = src.take(max_bytes);
    let mut buf = vec![0u8; 8 << 20];
    let mut done = 0u64;
    loop {
        if stop() {
            return Err(std::io::Error::other("stopped"));
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(buf.get(..n).unwrap_or_default())?;
        done = done.saturating_add(n as u64);
        progress(done);
    }
    dst.sync_all()
}

/// On the job's thread: publish the result `files` (in job folder `root`) into the new media
/// folder `m` ([`publish`]), keeping their names. On failure everything published goes back
/// (or, failing that, is removed) and the media folder is removed.
fn stage(
    files: &[PathBuf],
    root: &Path,
    m: &MediaDir,
    max_bytes: u64,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<Vec<PathBuf>> {
    let dir = open_media_dir(m)?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut before = 0u64;
    let mut r = Ok(());
    for f in files {
        let Some(name) = f.file_name() else {
            r = Err(std::io::Error::other(format!("{}: no file name", f.display())));
            break;
        };
        let to = dir.join(name);
        let size = std::fs::symlink_metadata(f).map(|m| m.len()).unwrap_or(0);
        if let Err(e) = publish(f, &to, root, max_bytes, stop, &mut |n| progress(before.saturating_add(n))) {
            r = Err(e);
            break;
        }
        before = before.saturating_add(size);
        moved.push((f.clone(), to));
    }
    match r {
        Ok(()) => Ok(moved.into_iter().map(|(_, to)| to).collect()),
        Err(e) => {
            for (from, to) in moved.iter().rev() {
                if publish(to, from, &dir, u64::MAX, &|| false, &mut |_| {}).is_err() {
                    let _ = std::fs::remove_file(to);
                }
            }
            remove_media_dir(m);
            Err(e)
        }
    }
}

/// The project was saved elsewhere since the job started: move its media folder next to it,
/// file by file as links (same volume only, never replacing anything); otherwise they stay where
/// they are, which is logged. Runs on the UI thread: links only, no copies. Not for a result a
/// [`JobSpec::finish`] prepared: what it opened names the files where they are, so they stay.
fn relocate(s: &mut Session, pj: &mut PendingAi, files: &mut [PathBuf]) {
    let Some(old) = pj.media.clone() else { return };
    let job = pj.out_dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let now = media_dir(s, pj.kind, &job, &pj.fingerprint.project);
    if now.path() == old.path() {
        return;
    }
    let (from_dir, to_dir) = (old.path(), now.path());
    let moved = open_media_dir(&now).is_ok_and(|_| {
        let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
        for f in files.iter() {
            let Some(to) = f.file_name().map(|n| to_dir.join(n)) else { break };
            // only a link this made is ever removed again: never a file that was there
            if f.parent() != Some(from_dir.as_path()) || std::fs::hard_link(f, &to).is_err() {
                break;
            }
            if !std::fs::File::open(f).is_ok_and(|h| is_same_file(&h, &to)) {
                let _ = std::fs::remove_file(&to);
                break;
            }
            done.push((f.clone(), to));
        }
        if done.len() == files.len() {
            for (from, _) in &done {
                let _ = std::fs::remove_file(from);
            }
            true
        } else {
            for (_, to) in &done {
                let _ = std::fs::remove_file(to);
            }
            remove_media_dir(&now);
            false
        }
    });
    if !moved {
        s.log.push(crate::panels::Level::Info, "ai", format!("{}: the result stays in {}", pj.label, from_dir.display()));
        return;
    }
    remove_media_dir(&old);
    for f in files.iter_mut() {
        if let Some(name) = f.file_name() {
            *f = to_dir.join(name);
        }
    }
    pj.media = Some(now);
}

/// A media result that is not applied goes back to the job folder in the cache (pruned like any
/// other result; a file that cannot go back is removed) and its media folder is removed: on a
/// worker thread in a host that must not block.
fn unstage(s: &mut Session, pj: &PendingAi, files: Vec<PathBuf>) {
    let Some(m) = pj.media.clone() else { return };
    let cache = pj.out_dir.clone();
    let back = move || {
        let dir = m.path();
        for f in files.iter().filter(|f| f.parent() == Some(dir.as_path())) {
            let back = f.file_name().is_some_and(|name| publish(f, &cache.join(name), &dir, u64::MAX, &|| false, &mut |_| {}).is_ok());
            if !back {
                let _ = std::fs::remove_file(f);
            }
        }
        remove_media_dir(&m);
    };
    if s.ai.background && !cfg!(target_arch = "wasm32") {
        if let Err(e) = std::thread::Builder::new().name("filmcraft-ai-unstage".into()).spawn(back) {
            // no worker: the files stay in the media folder, which is said
            s.log.push(crate::panels::Level::Warning, "ai", format!("{}: the result stays in {} ({e})", pj.label, pj.result_dir().display()));
        }
    } else {
        back();
    }
}

/// Apply a result whose `files` become project media. The job's thread has published them into
/// [`PendingAi::media`] ([`JobSpec::media`]); `steps(paths)` run as one undo step
/// ([`apply_atomic`]). If that fails, [`poll`] moves the files back to the cache.
pub fn apply_with_media(s: &mut Session, pj: &PendingAi, label: &str, files: &[PathBuf], steps: impl FnOnce(Vec<PathBuf>) -> Vec<Step>) -> Result<()> {
    let dir = pj
        .media
        .as_ref()
        .map(MediaDir::path)
        .ok_or_else(|| EngineError::Other(format!("{label}: the result was not moved to the project's AI media folder")))?;
    if let Some(f) = files.iter().find(|f| f.parent() != Some(dir.as_path())) {
        return Err(EngineError::Other(format!("{} is not in {}", f.display(), dir.display())));
    }
    apply_atomic(s, label, steps(files.to_vec()))
}

/// One step of applying a result.
pub type Step = Box<dyn FnOnce(&mut Session) -> Result<()>>;

/// Run `steps` as one undo step named `label`: if any step fails, the project and its history
/// return to how they were before the first one.
pub fn apply_atomic(s: &mut Session, label: &str, steps: Vec<Step>) -> Result<()> {
    s.edit_group(label, |s| {
        for step in steps {
            step(s)?;
        }
        Ok(())
    })
}

/// Apply a result of a kind this build knows ([`APPLIED_KINDS`]); anything else (a job a later
/// build started, or a kind this build refused to start) is refused, with nothing changed.
fn apply(s: &mut Session, pj: &PendingAi, result: &JobResult, files: &[PathBuf]) -> Result<()> {
    match pj.kind {
        "echo" => apply_echo(s, &pj.fingerprint, result, files),
        "enhance" => enhance::apply(s, pj, files),
        "beats" => beats::apply(s, pj, files),
        "stems" => stems::apply(s, pj, files),
        "upscale" => upscale::apply(s, pj, files),
        "interpolate" => interpolate::apply(s, pj, files),
        "reframe" => reframe::apply(s, pj, files),
        extend::KIND => extend::apply(s, pj, result, files),
        #[cfg(test)]
        "testFrames" => media_tests::apply_test_frames(s, pj, files),
        k => Err(EngineError::Other(format!("results of `{k}` jobs cannot be applied by this build"))),
    }
}

// ---------- echo (the protocol test kind) ----------

fn echo(s: &mut Session, p: &Value) -> Result<Value> {
    let clips = clips_p(s, p);
    let mut params = json!({});
    for k in ["steps", "failStep"] {
        if let Some(n) = u64_p(p, k) {
            params[k] = json!(n);
        }
    }
    let spec = JobSpec { kind: "echo", label: "AI Echo", clips: &clips, params, ..Default::default() };
    start_job(s, spec, bool_p(p, "wait").unwrap_or(false))
}

/// Echo results: (1) a sequence marker at each target clip, (2) the result file's name in each
/// target item's metadata. `failStep: 2` in the helper's meta fails step 2 (tests of
/// [`apply_atomic`]).
fn apply_echo(s: &mut Session, fp: &Fingerprint, result: &JobResult, files: &[PathBuf]) -> Result<()> {
    let seq = fp.seq;
    let q = s.project.sequence(seq).ok_or(EngineError::NoSequence)?;
    let starts: Vec<Tick> = fp.clips.iter().filter_map(|c| q.find_item(c.clip).map(|(_, it)| it.start)).collect();
    let items: Vec<ItemId> = fp.clips.iter().map(|c| c.item).collect();
    let name = files.first().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let fail = result.meta.get("failStep").and_then(Value::as_u64) == Some(2);
    let mark: Step = Box::new(move |s: &mut Session| {
        s.edit("AI Echo", move |pr, _| {
            let ids: Vec<u64> = starts.iter().map(|_| pr.alloc_id()).collect();
            let q = pr.sequence_mut(seq).ok_or(EngineError::NoSequence)?;
            for (t, id) in starts.iter().zip(ids) {
                q.markers.push(Marker {
                    url: String::new(),
                    author: String::new(),
                    custom_color: None,
                    id: MarkerId(id),
                    start: *t,
                    duration: Tick::ZERO,
                    name: "AI Echo".into(),
                    comment: String::new(),
                    kind: MarkerKind::Comment,
                    color: Label::Green,
                });
            }
            q.markers.sort_by_key(|m| m.start);
            Ok(())
        })
    });
    let note: Step = Box::new(move |s: &mut Session| {
        if fail {
            return Err(EngineError::Other("injected failure in step 2".into()));
        }
        s.edit("AI Echo", move |pr, _| {
            for i in &items {
                if let Some(it) = pr.item_mut(*i) {
                    it.metadata.insert("AI Echo".into(), name.clone());
                }
            }
            Ok(())
        })
    });
    apply_atomic(s, "AI Echo", vec![mark, note])
}

#[path = "ai_audio.rs"]
pub mod audio;
#[path = "ai_beats.rs"]
pub mod beats;
#[path = "ai_enhance.rs"]
pub mod enhance;
#[path = "ai_extend.rs"]
pub mod extend;
#[path = "ai_interpolate.rs"]
pub mod interpolate;
#[path = "ai_reframe.rs"]
pub mod reframe;
#[path = "ai_search.rs"]
pub mod search;
#[path = "ai_stems.rs"]
pub mod stems;
#[path = "ai_upscale.rs"]
pub mod upscale;
#[path = "ai_video.rs"]
pub mod video;

#[cfg(test)]
#[path = "ai_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ai_media_tests.rs"]
mod media_tests;
