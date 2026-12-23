//! `ai.*` against the scripted fake helper (`filmcraft_sidecar::fake`): handshake, the echo job
//! end to end, cancel, timeout, malformed replies, version mismatch, bad result files, a helper
//! that dies, stale results, project replacement, the atomic apply and the cache's isolation.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use filmcraft_media::generators::GeneratorSource;
use filmcraft_media::{DemoScene, Generator, MediaSource};
use filmcraft_project::{ClipId, ItemId, ItemKind, Label, MediaClip, MediaRef, SequenceSettings, TrackKind};
use filmcraft_sidecar::Limits;
use filmcraft_sidecar::fake::{FakeHelper, Malformed, ResultMode, Script};
use filmcraft_time::{FrameRate, Tick, TimeRange};
use serde_json::{Value, json};

use super::NOT_CONNECTED;
use crate::{Event, Session};

pub(super) struct Fixture {
    pub(super) s: Session,
    pub(super) helper: FakeHelper,
    pub(super) clip: ClipId,
    pub(super) item: ItemId,
    pub(super) cache: PathBuf,
}

fn cache_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("filmcraft-ai-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A session with one 2 s clip of `/media/interview.mov` on V1 (selected), connected to a fake
/// helper running `script`.
pub(super) fn fixture(name: &str, script: Script) -> Fixture {
    let mut s = Session::default();
    let rate = FrameRate::FPS_24;
    let dur = rate.tick_of(48);
    let info = GeneratorSource::new(Generator::Demo(DemoScene::Plasma), 64, 36, rate, dur).info().clone();
    let media = MediaClip {
        media: MediaRef::File { path: "/media/interview.mov".into() },
        info,
        interpret: Default::default(),
        mark_in: None,
        mark_out: None,
        markers: vec![],
        offline: false,
        proxy: None,
        proxy_made_from: None,
        identity: None,
        last_read: None,
    };
    let mut p = (*s.project).clone();
    let item = p.add_item("interview", Label::Iris, ItemKind::Media(Box::new(media)), None);
    let seq = p.new_sequence("Seq", SequenceSettings { width: 64, height: 36, frame_rate: rate, ..Default::default() }, 1, 1, None);
    let v = p.make_track_item(item, TrackKind::Video, Tick::ZERO, TimeRange::new(Tick::ZERO, dur), rate).unwrap();
    let clip = v.id;
    p.sequence_mut(seq).unwrap().video_tracks[0].items.push(v);
    s.project = std::sync::Arc::new(p);
    s.state.active_sequence = Some(seq);
    s.state.open_sequences = vec![seq];
    s.state.selection = vec![clip];
    let cache = cache_dir(name);
    s.ai.cache_root = Some(cache.clone());
    // tests never read the real helper's token file
    s.ai.token = Some("test".into());
    s.ai.limits = Limits { poll_interval: Duration::from_millis(5), max_poll_failures: 3, io_timeout: Duration::from_secs(2), ..Default::default() };
    let helper = FakeHelper::start(script).unwrap();
    let _ = s.execute("ai.connect", json!({"port": helper.port()}));
    Fixture { s, helper, clip, item, cache }
}

/// Poll (apply results) until job `id` is finished.
pub(super) fn finish(s: &mut Session, id: u64) {
    let t0 = std::time::Instant::now();
    loop {
        super::poll(s);
        let done = s.jobs.iter().find(|j| j.id == id).is_none_or(|j| j.progress.finished.load(Ordering::Acquire));
        if done {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "job {id} never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(super) fn job_error(s: &Session, id: u64) -> Option<String> {
    let j = s.jobs.iter().find(|j| j.id == id)?;
    j.result.lock().unwrap().clone()?.err()
}

/// The project as JSON (motion's automatic position is NaN, so `Project` never equals itself).
pub(super) fn snapshot(s: &Session) -> serde_json::Value {
    serde_json::to_value(&*s.project).unwrap()
}

fn markers(s: &Session) -> usize {
    s.active_sequence().unwrap().markers.len()
}

fn toasts(s: &mut Session) -> Vec<String> {
    s.drain_events()
        .into_iter()
        .filter_map(|e| match e {
            Event::Toast { message, .. } => Some(message),
            _ => None,
        })
        .collect()
}

pub(super) fn reason(s: &Session, id: &str) -> String {
    (crate::find_command(id).unwrap().enabled)(s).unwrap_err()
}

fn job_of(r: &Value) -> u64 {
    r["job"].as_u64().unwrap()
}

#[test]
fn no_helper_disables_the_echo_job_with_a_reason() {
    let mut s = Session::default();
    s.ai.port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let st = s.execute("ai.status", json!({})).unwrap();
    assert_eq!(st["connected"], false);
    assert_eq!(st["reason"], NOT_CONNECTED);
    assert_eq!(reason(&s, "ai.echo"), NOT_CONNECTED);
    let e = s.execute("ai.echo", json!({})).unwrap_err().to_string();
    assert!(e.contains("AI helper not running"), "{e}");
    assert!(s.execute("ai.connect", json!({"port": 0})).is_err());
}

/// The AI commands are the connection and the features ported so far, each in the menu fork
/// main had it in (Clip ▸ AI, Sequence ▸ AI); no other feature command exists until its own port
/// step lands.
#[test]
fn the_ai_menu_entries_are_the_ported_ones() {
    let ai: Vec<_> = crate::command_specs().iter().filter(|c| c.id.starts_with("ai.")).collect();
    let mut ids: Vec<&str> = ai.iter().map(|c| c.id).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "ai.beatGrid",
            "ai.connect",
            "ai.echo",
            "ai.enhanceSpeech",
            "ai.generativeExtend",
            "ai.indexProject",
            "ai.interpolate",
            "ai.musicFit",
            "ai.openSearchResult",
            "ai.reframe",
            "ai.search",
            "ai.searchResults",
            "ai.status",
            "ai.stems",
            "ai.upscale",
        ]
    );
    let in_menus: Vec<_> = ai.iter().filter(|c| !c.menu.is_empty()).map(|c| (c.id, c.menu)).collect();
    assert_eq!(
        in_menus,
        [
            ("ai.connect", &["Clip", "AI"][..]),
            ("ai.enhanceSpeech", &["Clip", "AI"][..]),
            ("ai.beatGrid", &["Sequence", "AI"][..]),
            ("ai.musicFit", &["Sequence", "AI"][..]),
            ("ai.stems", &["Clip", "AI"][..]),
            ("ai.upscale", &["Clip", "AI"][..]),
            ("ai.interpolate", &["Clip", "AI"][..]),
            ("ai.reframe", &["Clip", "AI"][..]),
            ("ai.generativeExtend", &["Clip", "AI"][..]),
        ]
    );
    // the helper's own limit stays in the label: the upscale is a classical scaler
    let label = |id: &str| ai.iter().find(|c| c.id == id).map(|c| c.label).unwrap_or_default();
    assert!(label("ai.upscale").contains("not AI-enhanced"), "{}", label("ai.upscale"));
}

#[test]
fn handshake_reports_the_helper_and_gates_by_its_features() {
    let mut f = fixture("hello", Script { features: vec!["echo".into(), "reframe".into()], ..Default::default() });
    let st = f.s.execute("ai.status", json!({})).unwrap();
    assert_eq!(st["connected"], true, "{st}");
    assert_eq!(st["features"], json!(["echo", "reframe"]));
    assert!(f.s.is_enabled("ai.echo"));
    f.s.state.selection.clear();
    assert_eq!(reason(&f.s, "ai.echo"), "select a clip in the timeline");
    // a helper without echo: the echo job says so
    let g = fixture("hello-noecho", Script { features: vec!["reframe".into()], ..Default::default() });
    assert!(reason(&g.s, "ai.echo").contains("does not provide `echo`"), "{}", reason(&g.s, "ai.echo"));
}

#[test]
fn version_mismatch_disables_with_both_versions() {
    let mut f = fixture("version", Script { protocol: 99, version: "9.9.0".into(), ..Default::default() });
    let e = f.s.execute("ai.connect", json!({"port": f.helper.port()})).unwrap_err().to_string();
    assert!(e.contains("version 9.9.0 (protocol 99)") && e.contains("needs protocol 1"), "{e}");
    assert!(reason(&f.s, "ai.echo").contains("protocol 99"));
    assert_eq!(f.s.execute("ai.status", json!({})).unwrap()["connected"], false);
}

#[test]
fn malformed_hello_disables() {
    let f = fixture("badhello", Script { malformed: Malformed::Hello, ..Default::default() });
    assert!(reason(&f.s, "ai.echo").contains("malformed"), "{}", reason(&f.s, "ai.echo"));
}

#[test]
fn echo_job_applies_in_one_undo_step() {
    let mut f = fixture("ok", Script::default());
    let undo = f.s.history.undo.len();
    let r = f.s.execute("ai.echo", json!({"wait": true, "steps": 3})).unwrap();
    let id = job_of(&r);
    assert_eq!(r["applied"], true, "{r}");
    assert_eq!(job_error(&f.s, id), None);
    assert!(f.s.jobs.iter().find(|j| j.id == id).unwrap().progress.finished.load(Ordering::Acquire));
    // the request the helper saw: the clip's media, the params, a folder of the project's cache
    let req = &f.helper.started()[0];
    assert_eq!(req.inputs, ["/media/interview.mov"]);
    assert_eq!(req.params, json!({"steps": 3}));
    let pid = f.s.project.id.clone();
    assert!(super::is_uuid(&pid), "{pid}");
    let root = f.cache.join("AI").join(&pid).canonicalize().unwrap();
    assert!(PathBuf::from(&req.out_dir).starts_with(&root), "{}", req.out_dir);
    // applied: one marker, the item's metadata, one undo step
    assert_eq!(markers(&f.s), 1);
    assert_eq!(f.s.project.item(f.item).unwrap().metadata.get("AI Echo").map(String::as_str), Some("echo.json"));
    assert_eq!(f.s.history.undo.len(), undo + 1);
    assert_eq!(f.s.history.undo.last().unwrap().0, "AI Echo");
    f.s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(markers(&f.s), 0);
    assert!(!f.s.project.item(f.item).unwrap().metadata.contains_key("AI Echo"));
    // the id given at the job's start survives undo, and the next job uses the same folder
    assert_eq!(f.s.project.id, pid);
}

#[test]
fn cancel_mid_job_changes_nothing() {
    let mut f = fixture("cancel", Script { steps: 100_000, ..Default::default() });
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    std::thread::sleep(Duration::from_millis(30));
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    finish(&mut f.s, id);
    assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"));
    assert_eq!(f.helper.cancelled().len(), 1, "the helper was told to stop");
    assert_eq!(markers(&f.s), 0);
    assert!(f.s.ai.jobs.is_empty());
}

/// A job that outlives its time limit is stopped on the helper and fails with the reason.
#[test]
fn a_job_past_its_time_limit_is_stopped() {
    let mut f = fixture("timeout", Script { steps: 100_000, ..Default::default() });
    f.s.ai.limits.timeout = Duration::from_millis(100);
    super::ensure_project_id(&mut f.s);
    let before = snapshot(&f.s);
    let e = f.s.execute("ai.echo", json!({"wait": true})).unwrap_err().to_string();
    assert!(e.contains("took longer than"), "{e}");
    assert_eq!(f.helper.cancelled().len(), 1, "the helper was told to stop");
    assert_eq!(snapshot(&f.s), before);
}

#[test]
fn helper_failures_fail_the_job_and_change_nothing() {
    let cases: Vec<(&str, Script, &str)> = vec![
        ("malformed", Script { malformed: Malformed::Status, ..Default::default() }, "stopped answering"),
        ("missing", Script { result: ResultMode::Missing, ..Default::default() }, "missing"),
        ("oversize", Script { result: ResultMode::Oversize(4096), ..Default::default() }, "larger than 1000 bytes"),
        ("outside", Script { result: ResultMode::Outside, ..Default::default() }, "outside"),
        ("killed", Script { steps: 100_000, die_at_poll: Some(3), ..Default::default() }, "stopped answering"),
        ("helperror", Script { result: ResultMode::Fail("model missing".into()), ..Default::default() }, "model missing"),
    ];
    for (name, script, want) in cases {
        let mut f = fixture(name, script);
        f.s.ai.limits.max_result_bytes = 1000;
        super::ensure_project_id(&mut f.s);
        let before = snapshot(&f.s);
        let e = f.s.execute("ai.echo", json!({"wait": true})).unwrap_err().to_string();
        assert!(e.contains(want), "{name}: {e}");
        assert_eq!(snapshot(&f.s), before, "{name}");
        assert!(f.s.ai.jobs.is_empty(), "{name}");
    }
}

/// A kind this build cannot apply (a feature not ported yet) is refused before the helper is
/// asked, even when the helper offers it: no request, no cache folder, no project id.
#[test]
fn unsupported_kinds_are_refused_before_the_helper_is_asked() {
    // every kind the helper offers here but `notPortedYet` is ported in the combined build
    let features = vec!["echo".into(), "reframe".into(), "stems".into(), "notPortedYet".into()];
    let mut f = fixture("unsupported", Script { features, ..Default::default() });
    let before = snapshot(&f.s);
    let clips = [f.clip];
    for kind in ["notPortedYet", "search"] {
        let spec = super::JobSpec { kind, label: "x", clips: &clips, params: json!({}), context: Value::Null, timeout: None, ..Default::default() };
        let e = super::start_job(&mut f.s, spec, true).unwrap_err().to_string();
        assert!(e.contains("not supported"), "{kind}: {e}");
    }
    assert!(f.helper.started().is_empty());
    assert_eq!(snapshot(&f.s), before);
    assert!(!f.cache.join("AI").exists());
    // a result of another kind that reaches the apply step (a job a later build started) is refused
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    let t0 = std::time::Instant::now();
    while !f.s.ai.jobs.iter().any(|j| j.job == id && j.outcome.lock().unwrap().is_some()) {
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    f.s.ai.jobs.iter_mut().for_each(|j| j.kind = "notPortedYet");
    let before = snapshot(&f.s);
    finish(&mut f.s, id);
    assert!(
        job_error(&f.s, id).is_some_and(|e| e.contains("cannot be applied by this build") && e.contains("nothing was changed")),
        "{:?}",
        job_error(&f.s, id)
    );
    assert_eq!(snapshot(&f.s), before);
}

/// Start an echo job, change the project with `change`, then let the job finish: nothing is
/// applied and an event says why.
fn stale(name: &str, change: impl FnOnce(&mut Fixture), why: &str) {
    let mut f = fixture(name, Script { steps: 3, ..Default::default() });
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    change(&mut f);
    let before = snapshot(&f.s);
    let _ = toasts(&mut f.s);
    finish(&mut f.s, id);
    let e = job_error(&f.s, id).unwrap_or_default();
    assert!(e.contains(why) && e.contains("kept in"), "{name}: the job fails with the reason: {e}");
    assert_eq!(snapshot(&f.s), before, "{name}: nothing applied");
    let t = toasts(&mut f.s);
    assert!(t.iter().any(|m| m.contains(why) && m.contains("not applied")), "{name}: {t:?}");
    assert!(f.s.log.entries.iter().any(|e| e.source == "ai" && e.message.contains("kept in")), "{name}");
}

#[test]
fn stale_results_are_dropped() {
    stale(
        "moved",
        |f| {
            f.s.edit_sequence("Move", |q, _, _| {
                q.video_tracks[0].items[0].start = Tick(254_016_000_000);
                Ok(())
            })
            .unwrap();
        },
        "a target clip changed",
    );
    stale(
        "deleted",
        |f| {
            let c = f.clip;
            f.s.edit_sequence("Delete", |q, _, _| {
                q.video_tracks[0].items.retain(|it| it.id != c);
                Ok(())
            })
            .unwrap();
        },
        "a target clip was deleted",
    );
    stale(
        "locked",
        |f| {
            f.s.edit_sequence("Lock", |q, _, _| {
                q.video_tracks[0].locked = true;
                Ok(())
            })
            .unwrap();
        },
        "a target track is locked",
    );
    stale(
        "settings",
        |f| {
            f.s.edit_sequence("Settings", |q, _, _| {
                q.settings.width = 36;
                q.settings.height = 64;
                Ok(())
            })
            .unwrap();
        },
        "the sequence settings changed",
    );
    stale(
        "interpret",
        |f| {
            let item = f.item;
            f.s.edit("Interpret", |pr, _| {
                if let Some(ItemKind::Media(m)) = pr.item_mut(item).map(|i| &mut i.kind) {
                    m.interpret.frame_rate = Some(FrameRate::FPS_25);
                }
                Ok(())
            })
            .unwrap();
        },
        "a target clip changed",
    );
}

#[test]
fn undo_during_the_job_drops_the_result() {
    let mut f = fixture("undo", Script { steps: 3, ..Default::default() });
    f.s.edit_sequence("Move", |q, _, _| {
        q.video_tracks[0].items[0].start = Tick(254_016_000_000);
        Ok(())
    })
    .unwrap();
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    f.s.execute("edit.undo", json!({})).unwrap();
    finish(&mut f.s, id);
    assert_eq!(markers(&f.s), 0);
    assert!(toasts(&mut f.s).iter().any(|m| m.contains("a target clip changed")));
    // an undo that does not touch the clip keeps the result
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    finish(&mut f.s, id);
    assert_eq!(markers(&f.s), 1);
}

#[test]
fn a_failing_step_reverts_the_whole_apply() {
    let mut f = fixture("atomic", Script::default());
    // the project id is given when the job starts; compare from there
    super::ensure_project_id(&mut f.s);
    let before = snapshot(&f.s);
    let (undo, redo) = (f.s.history.undo.len(), f.s.history.redo.len());
    let _ = toasts(&mut f.s);
    let e = f.s.execute("ai.echo", json!({"wait": true, "failStep": 2})).unwrap_err().to_string();
    assert!(e.contains("injected failure in step 2") && e.contains("nothing was changed"), "the caller learns it: {e}");
    assert_eq!(snapshot(&f.s), before, "step 1's marker was rolled back");
    assert_eq!((f.s.history.undo.len(), f.s.history.redo.len()), (undo, redo));
    let t = toasts(&mut f.s);
    assert!(t.iter().any(|m| m.contains("injected failure in step 2") && m.contains("nothing was changed")), "{t:?}");
}

#[test]
fn the_helper_is_disconnected_mid_session() {
    let mut f = fixture("gone", Script::default());
    assert!(f.s.is_enabled("ai.echo"));
    f.helper.kill();
    let st = f.s.execute("ai.status", json!({})).unwrap();
    assert_eq!(st["connected"], false);
    assert_eq!(reason(&f.s, "ai.echo"), NOT_CONNECTED);
}

/// An older project (no id) opens with none, gets one on its first AI job (which marks it
/// modified), keeps it through save and reopen; the same file opened again while a job runs is
/// another project generation, so that job's result is never applied.
#[test]
fn project_id_through_save_reopen_and_reopen_during_a_job() {
    let mut f = fixture("file", Script { steps: 3, ..Default::default() });
    let dir = cache_dir("file-proj");
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("old.fcproj");
    let bytes = filmcraft_format::encode(&f.s.project, false);
    assert!(serde_json::from_slice::<Value>(&bytes).unwrap()["project"].get("id").is_none());
    std::fs::write(&old, bytes).unwrap();
    f.s.execute("file.open", json!({"path": old.to_string_lossy(), "force": true})).unwrap();
    assert!(f.s.project.id.is_empty());
    assert!(!f.s.is_dirty());
    let seq = f.s.state.active_sequence.unwrap();
    f.s.state.selection = vec![f.s.project.sequence(seq).unwrap().video_tracks[0].items[0].id];
    f.s.execute("ai.echo", json!({"wait": true})).unwrap();
    let id = f.s.project.id.clone();
    assert!(super::is_uuid(&id));
    assert!(f.s.is_dirty(), "the new id is saved");
    let path = dir.join("new.fcproj");
    f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
    f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    assert!(f.s.project.id.is_empty());
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_eq!(f.s.project.id, id);
    assert!(!f.s.is_dirty(), "an id read from the file changes nothing");
    // a job started here, then the same file opened again: another project generation
    f.s.state.selection = vec![f.s.project.sequence(seq).unwrap().video_tracks[0].items[0].id];
    let generation = f.s.project_generation;
    let job = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_ne!(f.s.project_generation, generation);
    assert_eq!(f.s.project.id, id, "the same project id");
    let before = snapshot(&f.s);
    finish(&mut f.s, job);
    assert_eq!(snapshot(&f.s), before);
    // the job of the replaced project was stopped (or its result dropped), never applied
    assert!(job_error(&f.s, job).is_some_and(|e| e.starts_with("stopped") || e.contains("another project")), "{:?}", job_error(&f.s, job));
}

/// Every way of replacing the project while a job runs stops the job, and nothing of its result
/// lands in the new project.
#[test]
fn replacing_the_project_cancels_running_jobs() {
    for (name, cmd, params) in [
        ("new", "file.newProject", json!({"name": "Other", "force": true})),
        ("demo", "file.openDemoProject", json!({"force": true})),
        ("close", "file.closeProject", json!({"force": true})),
    ] {
        let mut f = fixture(&format!("replace-{name}"), Script { steps: 100_000, ..Default::default() });
        let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
        let generation = f.s.project_generation;
        f.s.execute(cmd, params).unwrap();
        assert_ne!(f.s.project_generation, generation, "{name}");
        let before = snapshot(&f.s);
        super::poll(&mut f.s);
        finish(&mut f.s, id);
        assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"), "{name}");
        assert_eq!(f.helper.cancelled().len(), 1, "{name}: the helper was told to stop");
        assert_eq!(snapshot(&f.s), before, "{name}");
    }
}

/// A result that arrives after its project was replaced (the cancel came too late for the helper)
/// is not applied to the new project.
#[test]
fn a_result_for_a_replaced_project_is_dropped() {
    let mut f = fixture("late-replace", Script::default());
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    ready(&f.s, id);
    f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    let before = snapshot(&f.s);
    finish(&mut f.s, id);
    assert!(job_error(&f.s, id).is_some_and(|e| e.starts_with("stopped; the result was not applied")), "{:?}", job_error(&f.s, id));
    assert_eq!(snapshot(&f.s), before);
}

/// Wait until job `id`'s result is ready to apply (not applied: nobody polls).
fn ready(s: &Session, id: u64) {
    let t0 = std::time::Instant::now();
    while !s.ai.jobs.iter().any(|j| j.job == id && j.outcome.lock().unwrap().is_some()) {
        assert!(t0.elapsed() < Duration::from_secs(10), "job {id} never got its result");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The desktop app: handshakes run on a worker and `wait` is ignored, so a silent helper never
/// holds the caller.
#[test]
fn a_background_host_never_waits_on_the_helper() {
    let mut f = fixture("background", Script::default());
    f.s.ai.background = true;
    f.s.ai.hello = None;
    let st = f.s.execute("ai.status", json!({})).unwrap();
    assert_eq!(st["probing"], true, "{st}");
    let t0 = std::time::Instant::now();
    while f.s.ai.hello.is_none() {
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
        super::poll(&mut f.s);
    }
    assert!(f.s.is_enabled("ai.echo"));
    let r = f.s.execute("ai.echo", json!({"wait": true})).unwrap();
    assert_eq!(r["background"], true, "wait is ignored: {r}");
    let id = job_of(&r);
    finish(&mut f.s, id);
    assert_eq!(markers(&f.s), 1);

    let silent = FakeHelper::start(Script { malformed: Malformed::Silent, ..Default::default() }).unwrap();
    let t0 = std::time::Instant::now();
    let st = f.s.execute("ai.connect", json!({"port": silent.port()})).unwrap();
    assert!(t0.elapsed() < Duration::from_millis(500), "ai.connect held the caller for {:?}", t0.elapsed());
    assert_eq!(st["probing"], true);
    while f.s.ai.probe.is_some() {
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
        super::poll(&mut f.s);
    }
    assert!(reason(&f.s, "ai.echo").contains("no reply within"), "{}", reason(&f.s, "ai.echo"));
    assert!(toasts(&mut f.s).iter().any(|m| m.contains("no reply within")));
}

/// The desktop app's startup ([`super::start_in_background`]): background mode is on before the
/// first handshake, so even a silent helper on the port never holds the UI thread, from the very
/// first `ai.status`.
#[test]
fn desktop_startup_sets_background_before_the_first_handshake() {
    let silent = FakeHelper::start(Script { malformed: Malformed::Silent, ..Default::default() }).unwrap();
    let mut s = Session::default();
    assert!(!s.ai.background, "a plain session (CLI, headless) may wait");
    s.ai.port = silent.port();
    s.ai.token = Some("test".into());
    s.ai.limits.io_timeout = Duration::from_secs(2);
    let t0 = std::time::Instant::now();
    let st = super::start_in_background(&mut s).unwrap();
    assert!(t0.elapsed() < Duration::from_millis(500), "the first status held the caller for {:?}", t0.elapsed());
    assert!(s.ai.background);
    assert_eq!(st["probing"], true, "{st}");
    let t0 = std::time::Instant::now();
    s.execute("ai.connect", json!({"port": silent.port()})).unwrap();
    assert!(t0.elapsed() < Duration::from_millis(500), "ai.connect held the caller for {:?}", t0.elapsed());
    assert_eq!(silent.hellos(), 0, "nothing was asked on this thread");
}

/// A result waits while a gesture (or dynamic trim) is in progress, then lands as one step.
#[test]
fn results_wait_for_gestures() {
    let mut f = fixture("gesture", Script::default());
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    ready(&f.s, id);
    f.s.gesture_in_progress = true;
    super::poll(&mut f.s);
    assert_eq!(markers(&f.s), 0);
    // a caller that waited is told the result is still pending
    let r = f.s.execute("ai.echo", json!({"wait": true})).unwrap();
    assert_eq!((&r["applied"], &r["pending"]), (&json!(false), &json!(true)), "{r}");
    assert!(job_error(&f.s, id).is_none() && !f.s.jobs.iter().find(|j| j.id == id).unwrap().progress.finished.load(Ordering::Acquire));
    f.s.gesture_in_progress = false;
    super::poll(&mut f.s);
    assert_eq!(markers(&f.s), 2, "both results land once the gesture ends");
}

/// A cancel that arrives after the result is in says so, and nothing is applied.
#[test]
fn a_late_cancel_reports_the_kept_result() {
    let mut f = fixture("latecancel", Script::default());
    let id = job_of(&f.s.execute("ai.echo", json!({})).unwrap());
    ready(&f.s, id);
    f.s.execute("jobs.cancel", json!({"job": id})).unwrap();
    super::poll(&mut f.s);
    let e = job_error(&f.s, id).unwrap();
    assert!(e.starts_with("stopped; the result was not applied (kept in"), "{e}");
    assert_eq!(markers(&f.s), 0);
}

/// Project ids come from project files: anything but a UUID is replaced before it names a folder.
#[test]
fn hostile_project_ids_never_leave_the_cache() {
    let mut f = fixture("hostile", Script::default());
    let root = f.cache.join("AI");
    for bad in ["", "/etc", "../../escape", "..", "a/b", "0b8e7d2c-5f1a-4c3e-9d6b-2a7f8e1c4b9/", "C:\\x", &"f".repeat(5000)] {
        assert!(super::project_cache_dir(&f.s, bad).is_err(), "{bad:?}");
        std::sync::Arc::make_mut(&mut f.s.project).id = bad.to_string();
        let id = super::ensure_project_id(&mut f.s);
        assert!(super::is_uuid(&id) && id != bad, "{bad:?} -> {id}");
        let dir = super::project_cache_dir(&f.s, &id).unwrap();
        assert_eq!(dir.parent(), Some(root.as_path()));
    }
    let r = f.s.execute("ai.echo", json!({"wait": true})).unwrap();
    assert!(PathBuf::from(r["outDir"].as_str().unwrap()).starts_with(root.canonicalize().unwrap()), "{r}");
}

/// Giving the project its id neither rewrites the undo history nor breaks a held undo mark; it
/// marks the project modified; undo and redo across the first assignment keep the id.
#[test]
fn the_project_id_leaves_history_alone() {
    let mut f = fixture("history", Script::default());
    f.s.execute("sequence.addEdit", json!({"seconds": 1.0})).unwrap();
    let mark = f.s.undo_mark();
    let snap = f.s.history.undo.last().unwrap().1.clone();
    let revision = f.s.revision;
    let id = super::ensure_project_id(&mut f.s);
    assert!(f.s.revision > revision, "the project counts as changed");
    assert_eq!(f.s.undo_mark(), mark);
    assert!(std::sync::Arc::ptr_eq(&snap, &f.s.history.undo.last().unwrap().1));
    assert!(snap.id.is_empty(), "the snapshot is untouched");
    f.s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(f.s.project.id, id);
    f.s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(f.s.project.id, id);
    // an edit after the id, undone and redone, keeps it too
    f.s.execute("sequence.addEdit", json!({"seconds": 0.5})).unwrap();
    f.s.execute("edit.undo", json!({})).unwrap();
    f.s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(f.s.project.id, id);
    f.s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(f.s.project.id, id);
    // another project: the stamp no longer applies there
    f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    assert!(f.s.project.id.is_empty());
}

/// The cache stays under its cap: oldest finished job folders go first; running ones and young
/// ones stay.
#[test]
fn the_cache_is_bounded() {
    let root = cache_dir("prune").join("AI");
    let proj = root.join("0b8e7d2c-5f1a-4c3e-9d6b-2a7f8e1c4b90");
    let mut dirs = Vec::new();
    for k in 0..4 {
        let d = proj.join(format!("echo-{k}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("r.bin"), vec![0u8; 1000]).unwrap();
        dirs.push(d);
        std::thread::sleep(Duration::from_millis(20));
    }
    // under the cap: nothing goes
    assert_eq!(super::prune_cache(&root, 4000, &[], Duration::ZERO), 0);
    // over it: the oldest finished folder goes, the running oldest-but-one is kept
    let n = super::prune_cache(&root, 2500, &[dirs[1].clone()], Duration::ZERO);
    assert_eq!(n, 2);
    assert!(!dirs[0].exists() && dirs[1].exists() && !dirs[2].exists() && dirs[3].exists());
    // young folders are never pruned
    assert_eq!(super::prune_cache(&root, 0, &[], Duration::from_secs(600)), 0);
    // a running job of another instance keeps its folder through its heartbeat, even when the
    // folder itself has not changed for a while
    let other = proj.join("echo-other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join(super::HEARTBEAT), b"running").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(other.join(super::HEARTBEAT), b"running").unwrap();
    assert_eq!(super::prune_cache(&root, 0, &[], Duration::from_millis(200)), 2, "the two stale folders go");
    assert!(other.exists() && !dirs[1].exists() && !dirs[3].exists());
}

/// A finished job leaves no heartbeat behind; an applied job's folder goes, one whose result was
/// not applied stays (in the prunable cache).
#[test]
fn the_heartbeat_ends_with_the_job() {
    let mut f = fixture("beat", Script::default());
    let r = f.s.execute("ai.echo", json!({"wait": true})).unwrap();
    assert!(!PathBuf::from(r["outDir"].as_str().unwrap()).exists(), "applied: the job folder is removed");
    let _ = f.s.execute("ai.echo", json!({"wait": true, "failStep": 2}));
    let dir = PathBuf::from(&f.helper.started()[1].out_dir);
    assert!(dir.join("echo.json").exists() && !dir.join(super::HEARTBEAT).exists());
}

/// Job folders are made exclusively: a name that exists already (another job's folder, a file, a
/// link) is never reused, and every job gets its own folder.
#[test]
fn job_folders_are_unique_and_never_shared() {
    let d = cache_dir("unique");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::create_dir(d.join("taken")).unwrap();
    std::fs::write(d.join("taken").join("theirs.bin"), b"other job").unwrap();
    let mut names = ["taken", "mine"].into_iter();
    let dir = super::create_job_dir(&d, || names.next().unwrap_or("x").to_string()).unwrap();
    assert_eq!(dir, d.join("mine"));
    assert_eq!(std::fs::read(d.join("taken").join("theirs.bin")).unwrap(), b"other job");
    // a name that always collides gives up instead of sharing
    assert!(super::create_job_dir(&d, || "taken".into()).is_err());
    // names that would leave the folder are refused
    assert!(super::create_job_dir(&d, || "../escape".into()).is_err());
    // the real names: two jobs started in the same millisecond still get two folders
    let a = super::create_job_dir(&d, || super::job_dir_name("echo")).unwrap();
    let b = super::create_job_dir(&d, || super::job_dir_name("echo")).unwrap();
    assert_ne!(a, b);
    let mut f = fixture("unique-jobs", Script { steps: 3, ..Default::default() });
    let one = PathBuf::from(f.s.execute("ai.echo", json!({})).unwrap()["outDir"].as_str().unwrap());
    let two = PathBuf::from(f.s.execute("ai.echo", json!({})).unwrap()["outDir"].as_str().unwrap());
    assert_ne!(one, two);
    let _ = std::fs::remove_dir_all(&d);
}

/// A link planted in the cache (the `AI` folder or the project's folder) cannot send the helper's
/// writes elsewhere: the job is refused and the link's target is untouched.
#[cfg(unix)]
#[test]
fn a_linked_cache_folder_is_refused() {
    for which in ["ai", "project"] {
        let mut f = fixture(&format!("link-{which}"), Script::default());
        let id = super::ensure_project_id(&mut f.s);
        let elsewhere = cache_dir(&format!("link-target-{which}"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&f.cache).unwrap();
        let ai = f.cache.join("AI");
        if which == "ai" {
            std::os::unix::fs::symlink(&elsewhere, &ai).unwrap();
        } else {
            std::fs::create_dir_all(&ai).unwrap();
            std::os::unix::fs::symlink(&elsewhere, ai.join(&id)).unwrap();
        }
        let e = f.s.execute("ai.echo", json!({"wait": true})).unwrap_err().to_string();
        assert!(e.contains("not a plain folder"), "{which}: {e}");
        assert!(f.helper.started().is_empty(), "{which}: the helper was never asked");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "{which}: nothing written through the link");
        let _ = std::fs::remove_dir_all(&elsewhere);
    }
}

/// Reconnecting while a probe is in flight: one probe at a time, the old client's answer is
/// dropped, and no old capabilities show for the new connection.
#[test]
fn repeated_connects_keep_one_probe_and_no_stale_capabilities() {
    let mut f = fixture("reconnect", Script::default());
    f.s.ai.background = true;
    let slow =
        FakeHelper::start(Script { features: vec!["echo".into(), "reframe".into()], hello_delay: Duration::from_millis(400), ..Default::default() }).unwrap();
    let fast = FakeHelper::start(Script { features: vec!["echo".into()], ..Default::default() }).unwrap();
    f.s.execute("ai.connect", json!({"port": slow.port()})).unwrap();
    assert!(f.s.ai.hello.is_none(), "the old capabilities are dropped at once");
    assert_eq!(reason(&f.s, "ai.echo"), "contacting the AI helper…");
    for _ in 0..3 {
        f.s.execute("ai.connect", json!({"port": fast.port()})).unwrap();
        assert!(f.s.ai.hello.is_none());
    }
    let t0 = std::time::Instant::now();
    while f.s.ai.probe.is_some() || f.s.ai.hello.is_none() {
        assert!(t0.elapsed() < Duration::from_secs(10), "the probes never settled");
        std::thread::sleep(Duration::from_millis(10));
        super::poll(&mut f.s);
    }
    let st = f.s.execute("ai.status", json!({})).unwrap();
    // `ai.status` in background mode probes again; settle that one too
    while f.s.ai.probe.is_some() {
        std::thread::sleep(Duration::from_millis(10));
        super::poll(&mut f.s);
    }
    assert_eq!(f.s.ai.port, fast.port());
    assert_eq!(f.s.ai.hello.as_ref().unwrap().as_ref().unwrap().features, ["echo"], "{st}");
    assert!(super::helper_ready(&f.s, "reframe").unwrap_err().contains("does not provide `reframe`"), "the slow helper's reframe never shows");
    assert_eq!(slow.hellos(), 1);
    assert_eq!(fast.hellos(), 2, "one probe after the slow one, one for ai.status: never one per connect");
}

/// A background host asks the helper again after a while: features that became ready later (a
/// model downloaded or converted) show up without a click.
#[test]
fn a_background_host_reprobes() {
    let mut f = fixture("reprobe", Script::default());
    f.s.ai.background = true;
    f.s.ai.last_probe = Some(web_time::Instant::now() - super::REPROBE - Duration::from_secs(1));
    let before = f.helper.hellos();
    super::poll(&mut f.s);
    assert!(f.s.ai.probe.is_some(), "a probe started");
    let t0 = std::time::Instant::now();
    while f.s.ai.probe.is_some() {
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
        super::poll(&mut f.s);
    }
    assert_eq!(f.helper.hellos(), before + 1);
    super::poll(&mut f.s);
    assert!(f.s.ai.probe.is_none(), "not again until REPROBE has passed");
}

/// The helper's feature states reach `ai.status`, and a feature it reports unavailable is refused
/// with the helper's reason.
#[test]
fn feature_states_reach_status_and_reasons() {
    let states = json!({
        "stems": {"state": "unavailable", "reason": "spleeter_4stems.onnx is not installed; run tools/convert_spleeter.sh"},
        "reframe": {"state": "needs download"},
        "echo": {"state": "ready"},
    });
    let f = fixture("states", Script { features: vec!["echo".into(), "reframe".into()], states, ..Default::default() });
    let st = super::status_json(&f.s);
    assert_eq!(st["featureStates"]["reframe"]["state"], "needs download", "{st}");
    assert_eq!(st["featureStates"]["stems"]["state"], "unavailable");
    let why = super::helper_ready(&f.s, "stems").unwrap_err();
    assert!(why.contains("stems is unavailable in the AI helper") && why.contains("convert_spleeter"), "{why}");
    assert!(super::helper_ready(&f.s, "reframe").is_ok(), "offered: the job downloads the model");
}

/// A host without a frame loop (the command line tool, a script) finishes a background job through
/// ordinary commands: `jobs.list` sees it finish once its result is in, and `file.save` saves the
/// result. A held gesture still holds the result back. Nothing here calls `ai::poll`.
#[test]
fn a_background_job_finishes_through_ordinary_commands() {
    let mut f = fixture("commands", Script { steps: 3, ..Default::default() });
    let before = markers(&f.s);
    let id = job_of(&f.s.execute("ai.echo", json!({"wait": false})).unwrap());
    ready(&f.s, id);
    f.s.gesture_in_progress = true;
    f.s.execute("jobs.list", json!({})).unwrap();
    assert_eq!(markers(&f.s), before, "a held gesture holds the result back");
    f.s.gesture_in_progress = false;
    let t0 = std::time::Instant::now();
    loop {
        let jobs = f.s.execute("jobs.list", json!({})).unwrap();
        let job = jobs.as_array().unwrap().iter().find(|j| j["id"] == json!(id)).cloned().unwrap_or_default();
        if job["finished"] == json!(true) {
            assert!(job["result"].get("error").is_none(), "{job}");
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "job {id} never finished: {job}");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(markers(&f.s), before + 1, "the result is in once the job is finished");
    let dir = cache_dir("commands-proj");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("saved.fcproj");
    f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
    f.s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_eq!(markers(&f.s), before + 1, "the saved file has the result");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same through `file.save` right after the result came in: the save itself applies it first.
#[test]
fn a_save_right_after_a_result_arrives_saves_it() {
    let mut f = fixture("save", Script::default());
    let dir = cache_dir("save-proj");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("saved.fcproj");
    f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
    let before = markers(&f.s);
    let id = job_of(&f.s.execute("ai.echo", json!({"wait": false})).unwrap());
    ready(&f.s, id);
    f.s.execute("file.save", json!({})).unwrap();
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_eq!(markers(&f.s), before + 1, "the saved file has the result");
    let _ = std::fs::remove_dir_all(&dir);
}
