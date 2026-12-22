//! The shared pieces the AI features build on (`JobSpec::prepare`, `finish`, `loose`, `media`,
//! [`super::apply_with_media`], [`super::audio`], [`super::video`]), driven through `testFrames`,
//! a test-only kind: the job decodes the clip's frames ([`video::decode_frames`]) in its prepare
//! step, the scripted fake helper hands them back renamed (or bent into a hostile result), the
//! finisher opens them as a sequence on the job's thread ([`video::prepare_sequence`]), and the
//! apply step imports it and relinks the clip ([`video::import_prepared`],
//! [`video::shift_media_time`]) in one undo step. No command or menu entry exists for it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use filmcraft_media::DemoScene;
use filmcraft_project::{ClipId, ItemId, MediaRef};
use filmcraft_sidecar::fake::{FakeHelper, ResultMode, Script};
use filmcraft_sidecar::{JobRequest, Limits};
use filmcraft_time::{FrameRate, Tick};
use serde_json::{Value, json};

use super::tests::{finish, job_error, snapshot};
use super::{JobSpec, PendingAi, Step, audio, video};
use crate::media_test_util::{make_movie, session_with, tmp_dir};
use crate::{EngineError, Session};

const KIND: &str = "testFrames";
const SRC: &str = "src-";
const OUT: &str = "out-";

/// The test kind's apply step: import the prepared sequence and relink the target clip to it,
/// one undo step; `failStep: 2` in the context fails after the import (a rollback test).
pub(super) fn apply_test_frames(s: &mut Session, pj: &PendingAi, files: &[PathBuf]) -> crate::Result<()> {
    // a job without a finisher opens its result here (a test of relocation); features open it on
    // the job's thread
    let prep = match video::prepared(pj) {
        Ok(p) => p.clone(),
        Err(_) => finish_frames(files, &pj.context, &*s.services, &|| false)
            .map_err(EngineError::Other)?
            .downcast::<video::PreparedSequence>()
            .map(|b| *b)
            .map_err(|_| EngineError::Other("not a sequence".into()))?,
    };
    let fail = pj.context["failStep"].as_u64() == Some(2);
    let nested = pj.context["nestedCommand"].as_bool() == Some(true);
    let (clip, offset) = (ClipId(pj.context["clip"].as_u64().unwrap_or(0)), Tick(pj.context["offset"].as_i64().unwrap_or(0)));
    let seq = pj.fingerprint.seq;
    super::apply_with_media(s, pj, "Test Frames", files, move |_| {
        let step: Step = Box::new(move |s: &mut Session| {
            let item = video::import_prepared(s, &prep, "Test Frames", (1, 1), (false, false))?;
            // a command run by the apply step, as features run `file.import` there
            if nested {
                s.execute("jobs.list", json!({}))?;
            }
            if fail {
                return Err(EngineError::Other("injected failure in step 2".into()));
            }
            s.edit("Test Frames", move |pr, _| {
                let q = pr.sequence_mut(seq).ok_or(EngineError::NoSequence)?;
                let it = q
                    .all_tracks_mut()
                    .flat_map(|t| t.items.iter_mut())
                    .find(|it| it.id == clip)
                    .ok_or_else(|| EngineError::Other("the clip is gone".into()))?;
                video::shift_media_time(it, item, offset);
                Ok(())
            })
        });
        vec![step]
    })
}

/// The finisher: the helper's frames, opened as a sequence on the job's thread.
fn finish_frames(
    files: &[PathBuf],
    cx: &Value,
    services: &dyn crate::Services,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<Box<dyn std::any::Any + Send>, String> {
    let dir = files.first().and_then(|f| f.parent()).ok_or("the helper wrote no files")?;
    let rate = FrameRate::new(cx["rate"][0].as_i64().unwrap_or(24), cx["rate"][1].as_i64().unwrap_or(1));
    let size = (cx["size"][0].as_u64().unwrap_or(0) as u32, cx["size"][1].as_u64().unwrap_or(0) as u32);
    let spec = video::SequenceSpec { prefix: OUT, count: cx["frames"].as_i64().unwrap_or(0), rate, size, max_bytes: 1 << 20 };
    Ok(Box::new(video::prepare_sequence(files, dir, &spec, services, stop)?))
}

/// The helper hands every input frame back as `out-<k>.png`.
fn echo_frames(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    req.inputs.iter().enumerate().map(|(k, f)| (video::frame_name(OUT, k as i64), std::fs::read(f).unwrap_or_default())).collect()
}

/// Frames of another size.
fn small_frames(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let png = filmcraft_export::encode_png(vec![255; 2 * 2 * 4], 2, 2).unwrap();
    (0..req.inputs.len()).map(|k| (video::frame_name(OUT, k as i64), png.clone())).collect()
}

/// A frame that is no picture.
fn junk_frames(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut v = echo_frames(req);
    if let Some(f) = v.last_mut() {
        f.1 = b"not a png".to_vec();
    }
    v
}

/// The first frame named so it would leave the job folder.
fn escaping_frames(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let mut v = echo_frames(req);
    if let Some(f) = v.first_mut() {
        f.0 = format!("../{}", f.0);
    }
    v
}

/// The first frame is a symbolic link to a file outside the job folder.
#[cfg(unix)]
fn linked_frames(req: &JobRequest) -> Vec<(String, Vec<u8>)> {
    let v = echo_frames(req);
    let dir = Path::new(&req.out_dir);
    let outside = dir.parent().unwrap().join("outside.png");
    std::fs::write(&outside, &v[0].1).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join(&v[0].0)).unwrap();
    // written through the link by the fake helper: the link stays a link
    v
}

/// What a [`frames_job`] should do on the job's thread.
#[derive(Clone, Default)]
struct Opts {
    /// The prepare step fails after writing one frame.
    fail_prepare: bool,
    /// The prepare step waits until it is stopped, after saying it started.
    hold_prepare: Option<Arc<AtomicBool>>,
    /// `failStep: 2` in the apply step.
    fail_apply: bool,
    /// The apply step runs a command before it fails or finishes.
    nested_command: bool,
    loose: bool,
    media: bool,
    /// No finisher: the apply step opens the result.
    no_finish: bool,
}

/// The `testFrames` job of V1's first clip.
fn frames_job(s: &mut Session, opts: Opts, wait: bool) -> crate::Result<Value> {
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    let t = video::video_target(s, clip, 10_000).map_err(|e| EngineError::Other(format!("{e:?}")))?;
    let src = s.media.full_res_source(&s.project, t.item, &*s.services).unwrap();
    let frames = t.frames();
    let Opts { fail_prepare, hold_prepare, fail_apply, nested_command, loose, media, no_finish } = opts;
    let prepare: super::Prepare = Box::new(move |dir: &Path, stop: &dyn Fn() -> bool, progress: &mut dyn FnMut(f64)| {
        if let Some(started) = hold_prepare {
            started.store(true, Ordering::SeqCst);
            while !stop() {
                std::thread::sleep(Duration::from_millis(2));
            }
            return Err("stopped".into());
        }
        if fail_prepare {
            let one = video::Frames { count: 1, ..frames };
            video::decode_frames(&*src, &one, dir, SRC, stop, progress)?;
            return Err("injected failure while preparing".into());
        }
        video::decode_frames(&*src, &frames, dir, SRC, stop, progress)
    });
    let mut context = json!({
        "clip": clip.0, "offset": t.offset().0, "frames": t.frames,
        "rate": [t.rate.num, t.rate.den], "size": [t.size.0, t.size.1],
    });
    if fail_apply {
        context["failStep"] = json!(2);
    }
    if nested_command {
        context["nestedCommand"] = json!(true);
    }
    let clips = [clip];
    let spec = JobSpec {
        kind: KIND,
        label: "Test Frames",
        clips: &clips,
        params: json!({}),
        context,
        prepare: Some(prepare),
        finish: (!no_finish).then_some(finish_frames as super::Finisher),
        loose,
        media,
        ..Default::default()
    };
    super::start_job(s, spec, wait)
}

struct Fx {
    s: Session,
    helper: FakeHelper,
    root: PathBuf,
    cache: PathBuf,
    media_root: PathBuf,
    item: ItemId,
}

/// A session with a 12-frame movie on V1/A1, connected to a fake helper offering `testFrames`
/// whose result is `result`; the AI cache and the unsaved project's media folder are under `root`.
fn fx(name: &str, result: ResultMode) -> Fx {
    fx_with(name, Script { features: vec![KIND.into()], result, steps: 2, ..Default::default() })
}

fn fx_with(name: &str, script: Script) -> Fx {
    let root = tmp_dir(&format!("ai-media-{name}"));
    let movie = root.join("source.mov");
    make_movie(&movie, DemoScene::OceanSunset, 64, 36, 12);
    let (mut s, items, _) = session_with(&[&movie]);
    let (cache, media_root) = (root.join("cache"), root.join("data"));
    // the data folder exists, as it does for a real user
    std::fs::create_dir_all(&media_root).unwrap();
    s.ai.cache_root = Some(cache.clone());
    s.ai.media_root = Some(media_root.clone());
    s.ai.token = Some("test".into());
    s.ai.limits = Limits { poll_interval: Duration::from_millis(5), max_poll_failures: 3, io_timeout: Duration::from_secs(2), ..Default::default() };
    let helper = FakeHelper::start(script).unwrap();
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    Fx { s, helper, root, cache, media_root, item: items[0] }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Every file under `dir` (links not followed), relative, sorted: what is on the disk.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(d: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
            let m = std::fs::symlink_metadata(&p).unwrap();
            if m.is_dir() {
                out.push(format!("{rel}/"));
                walk(&p, base, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The files in job folders of the cache (`<cache>/AI/<project>/<job>/…`). A file a misbehaving
/// helper wrote outside its job folder is its own doing and not counted.
fn cache_files(fx: &Fx) -> Vec<String> {
    tree(&fx.cache.join("AI")).into_iter().filter(|p| !p.ends_with('/') && p.matches('/').count() >= 2).collect()
}

fn job_of(r: &Value) -> u64 {
    r["job"].as_u64().unwrap()
}

fn clip_item(s: &Session) -> ItemId {
    s.active_sequence().unwrap().video_tracks[0].items[0].item
}

fn media_path(s: &Session, item: ItemId) -> String {
    match &s.project.item(item).unwrap().as_media().unwrap().media {
        MediaRef::File { path } => path.clone(),
        other => panic!("{other:?}"),
    }
}

/// Wait (bounded) until job `id` has its result, not applied yet.
fn ready(s: &Session, id: u64) {
    let t0 = std::time::Instant::now();
    while !s.ai.jobs.iter().any(|j| j.job == id && j.outcome.lock().unwrap().is_some()) {
        assert!(t0.elapsed() < Duration::from_secs(30), "job {id} never got its result");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Wait (bounded) for `flag`.
fn until(flag: &AtomicBool, what: &str) {
    let t0 = std::time::Instant::now();
    while !flag.load(Ordering::SeqCst) {
        assert!(t0.elapsed() < Duration::from_secs(30), "{what} never happened");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A frame of the clip as it renders, to compare pictures.
fn picture(s: &mut Session) -> Vec<u8> {
    crate::media_test_util::frame_rgba(s, 3, 1.0).2
}

/// The whole chain: frames decoded on the job's thread, published out of the cache, imported and
/// relinked in one undo step. The media never live only in the cache: a prune of everything,
/// save, reopen, undo and redo all keep them.
#[test]
fn media_results_outlive_the_cache_through_save_reopen_undo_and_redo() {
    let mut f = fx("chain", ResultMode::Custom(echo_frames));
    let path = f.root.join("project").join("p.fcproj");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
    let before_pic = picture(&mut f.s);
    let (original, undo_depth) = (clip_item(&f.s), f.s.history.undo.len());
    let r = frames_job(&mut f.s, Opts { media: true, ..Default::default() }, true).unwrap();
    assert_eq!(r["applied"], true, "{r}");
    assert_eq!(f.s.history.undo.len(), undo_depth + 1, "one undo step");
    let item = clip_item(&f.s);
    assert_ne!(item, original, "the clip shows the result");
    let first = media_path(&f.s, item);
    let media_dir = Path::new(&first).parent().unwrap().to_path_buf();
    assert!(media_dir.starts_with(path.parent().unwrap()), "next to the saved project: {first}");
    assert!(!media_dir.starts_with(&f.cache), "the media are not in the cache: {first}");
    assert_eq!(std::fs::read_dir(&media_dir).unwrap().count(), 12, "every frame published");
    assert!(cache_files(&f).is_empty(), "the job folder went once applied: {:?}", cache_files(&f));
    assert_eq!(picture(&mut f.s), before_pic, "the frames came back unchanged, so the picture is the same");

    // a prune of everything leaves the media alone
    super::prune_cache(&f.cache.join("AI"), 0, &[], Duration::ZERO);
    assert_eq!(std::fs::read_dir(&media_dir).unwrap().count(), 12);
    f.s.execute("file.save", json!({})).unwrap();
    f.s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_eq!(clip_item(&f.s), item, "the saved project shows the result");
    assert_eq!(picture(&mut f.s), before_pic, "and its media open");
    // undo and redo in the session that applied it
    let mut f2 = fx("chain-undo", ResultMode::Custom(echo_frames));
    frames_job(&mut f2.s, Opts { media: true, ..Default::default() }, true).unwrap();
    let applied = clip_item(&f2.s);
    let dir2 = PathBuf::from(media_path(&f2.s, applied)).parent().unwrap().to_path_buf();
    assert!(dir2.starts_with(&f2.media_root), "an unsaved project's media go to the data folder: {}", dir2.display());
    super::prune_cache(&f2.cache.join("AI"), 0, &[], Duration::ZERO);
    f2.s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(clip_item(&f2.s), f2.item, "undo puts the clip back");
    assert!(f2.s.project.item(applied).is_none(), "and the import");
    assert_eq!(std::fs::read_dir(&dir2).unwrap().count(), 12, "the files stay for redo");
    f2.s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(clip_item(&f2.s), applied);
    assert_eq!(picture(&mut f2.s), picture(&mut f.s));
}

/// A command an apply step runs is nested in it: it does not apply another ready job's result
/// inside this job's undo step, where this job's failure would roll it back while that job says it
/// was applied (R1 review). Both results wait; the first one's apply fails after its command.
#[test]
fn a_command_run_while_applying_does_not_apply_another_job_inside_it() {
    let mut f = fx("nested", ResultMode::Custom(echo_frames));
    let first =
        frames_job(&mut f.s, Opts { media: true, fail_apply: true, nested_command: true, ..Default::default() }, false).unwrap()["job"].as_u64().unwrap();
    let second = frames_job(&mut f.s, Opts { media: true, ..Default::default() }, false).unwrap()["job"].as_u64().unwrap();
    ready(&f.s, first);
    ready(&f.s, second);
    super::poll(&mut f.s);
    finish(&mut f.s, second);
    assert!(job_error(&f.s, first).is_some_and(|e| e.contains("injected failure")), "{:?}", job_error(&f.s, first));
    assert_eq!(job_error(&f.s, second), None, "the second job applied");
    assert_ne!(clip_item(&f.s), f.item, "and what it applied is in the project, not rolled back with the first");
    assert_eq!(f.s.history.undo.last().map(|e| e.0.as_str()), Some("Test Frames"), "in an undo step of its own");
}

/// Each stage that can fail leaves the project as it was, outside the cache nothing, and in the
/// cache nothing (a job without a result) or only the kept result (a result that was not
/// applied, as step 7 keeps it).
#[test]
fn a_failure_at_every_stage_leaves_the_project_and_the_disk_as_they_were() {
    struct Case {
        name: &'static str,
        result: ResultMode,
        opts: Opts,
        block_media: bool,
        want: &'static str,
        kept: bool,
    }
    let o = Opts { media: true, ..Default::default() };
    let cases = [
        Case {
            name: "prepare",
            result: ResultMode::Custom(echo_frames),
            opts: Opts { fail_prepare: true, ..o.clone() },
            block_media: false,
            want: "preparing the input",
            kept: false,
        },
        Case { name: "helper", result: ResultMode::Fail("model missing".into()), opts: o.clone(), block_media: false, want: "model missing", kept: false },
        Case { name: "stage", result: ResultMode::Custom(echo_frames), opts: o.clone(), block_media: true, want: "moving the result", kept: false },
        Case { name: "finish", result: ResultMode::Custom(small_frames), opts: o.clone(), block_media: false, want: "not 64x36", kept: false },
        Case { name: "undecodable", result: ResultMode::Custom(junk_frames), opts: o.clone(), block_media: false, want: "does not decode", kept: false },
        Case {
            name: "apply",
            result: ResultMode::Custom(echo_frames),
            opts: Opts { fail_apply: true, ..o.clone() },
            block_media: false,
            want: "injected failure",
            kept: true,
        },
    ];
    for c in cases {
        let mut f = fx(c.name, c.result);
        super::ensure_project_id(&mut f.s);
        if c.block_media {
            // a file where the media folder must go
            std::fs::write(f.media_root.join("AI Media"), b"in the way").unwrap();
        }
        let (before, outside) = (snapshot(&f.s), tree(&f.root).into_iter().filter(|p| !p.starts_with("cache")).collect::<Vec<_>>());
        let undo = f.s.history.undo.len();
        let e = frames_job(&mut f.s, c.opts, true).unwrap_err().to_string();
        assert!(e.contains(c.want), "{}: {e}", c.name);
        assert_eq!(snapshot(&f.s), before, "{}: the project is unchanged", c.name);
        assert_eq!(f.s.history.undo.len(), undo, "{}: no undo step", c.name);
        let now: Vec<String> = tree(&f.root).into_iter().filter(|p| !p.starts_with("cache")).collect();
        assert_eq!(now, outside, "{}: nothing new outside the cache", c.name);
        let kept = cache_files(&f);
        if c.kept {
            assert_eq!(kept.iter().filter(|p| p.ends_with(".png")).count(), 12, "{}: the result went back to the cache: {kept:?}", c.name);
            assert!(kept.iter().all(|p| p.contains(&format!("/{KIND}-")) && p.contains(OUT)), "{}: only the result: {kept:?}", c.name);
        } else {
            assert!(kept.is_empty(), "{}: a job without a result leaves nothing behind: {kept:?}", c.name);
        }
        assert!(f.s.ai.jobs.is_empty(), "{}", c.name);
    }
}

/// Hostile results from the helper (a link, a name that leaves the job folder, frames of the
/// wrong size, too many bytes or files) fail the job cleanly, with nothing published.
#[test]
fn hostile_results_publish_nothing() {
    // a symbolic link as a result file (Unix: making one needs no rights there)
    #[cfg(unix)]
    let link = Some(("link", ResultMode::Custom(linked_frames), "symbolic link"));
    #[cfg(not(unix))]
    let link = None;
    let cases: Vec<(&str, ResultMode, &str)> = [
        ("escaping", ResultMode::Custom(escaping_frames), "outside"),
        ("wrongsize", ResultMode::Custom(small_frames), "not 64x36"),
        ("oversized", ResultMode::Oversize(64 << 20), "larger than"),
        ("missing", ResultMode::Missing, "missing"),
    ]
    .into_iter()
    .chain(link)
    .collect();
    for (name, result, want) in cases {
        let mut f = fx(name, result);
        f.s.ai.limits.max_result_bytes = 16 << 20;
        super::ensure_project_id(&mut f.s);
        let before = snapshot(&f.s);
        let e = frames_job(&mut f.s, Opts { media: true, ..Default::default() }, true).unwrap_err().to_string();
        assert!(e.contains(want), "{name}: {e}");
        assert_eq!(snapshot(&f.s), before, "{name}");
        assert!(!f.media_root.join("AI Media").exists(), "{name}: no media folder");
        assert!(cache_files(&f).is_empty(), "{name}: {:?}", cache_files(&f));
    }
    // too many files
    let mut f = fx("toomany", ResultMode::Custom(echo_frames));
    f.s.ai.limits.max_files = 4;
    let e = frames_job(&mut f.s, Opts { media: true, ..Default::default() }, true).unwrap_err().to_string();
    assert!(e.contains("at most 4"), "{e}");
    assert!(!f.media_root.join("AI Media").exists());
}

/// Publishing never replaces a file: an existing media folder for the job is refused, a file in
/// the way is left alone, and a link planted as one of the media folders is refused.
#[test]
fn publishing_never_replaces_or_follows() {
    let root = tmp_dir("ai-media-publish");
    let job = root.join("job");
    std::fs::create_dir_all(&job).unwrap();
    std::fs::write(job.join("a.png"), b"result").unwrap();
    let files = vec![job.canonicalize().unwrap().join("a.png")];
    let m = super::MediaDir { root: root.join("data"), parts: vec!["AI Media".into(), "p".into(), "k".into(), "j".into()] };
    // the job's folder exists already: refused, and left as it was
    std::fs::create_dir_all(m.path()).unwrap();
    std::fs::write(m.path().join("a.png"), b"someone else's").unwrap();
    assert!(super::stage(&files, &job, &m, 1 << 20, &|| false, &mut |_| {}).is_err());
    assert_eq!(std::fs::read(m.path().join("a.png")).unwrap(), b"someone else's");
    assert_eq!(std::fs::read(&files[0]).unwrap(), b"result", "the result stays in the cache");
    // a link as one of the folders above
    #[cfg(unix)]
    {
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let m2 = super::MediaDir { root: root.join("data2"), parts: vec!["AI Media".into(), "k".into(), "j".into()] };
        std::fs::create_dir_all(&m2.root).unwrap();
        std::os::unix::fs::symlink(&elsewhere, m2.root.join("AI Media")).unwrap();
        assert!(super::stage(&files, &job, &m2, 1 << 20, &|| false, &mut |_| {}).is_err());
        assert!(tree(&elsewhere).is_empty(), "nothing written through the link");
    }
    // a fresh folder: published, the cache copy gone, the folder holds exactly the result
    let m3 = super::MediaDir { root: root.join("data3"), parts: vec!["AI Media".into(), "k".into(), "j".into()] };
    let out = super::stage(&files, &job, &m3, 1 << 20, &|| false, &mut |_| {}).unwrap();
    assert_eq!(std::fs::read(&out[0]).unwrap(), b"result");
    assert!(!files[0].exists());
    // a file larger than the limit is refused and the folder removed again
    std::fs::write(job.join("b.png"), vec![0u8; 100]).unwrap();
    let big = vec![job.canonicalize().unwrap().join("b.png")];
    let m4 = super::MediaDir { root: root.join("data4"), parts: vec!["AI Media".into(), "k".into(), "j".into()] };
    assert!(super::stage(&big, &job, &m4, 10, &|| false, &mut |_| {}).is_err());
    assert!(tree(&root.join("data4")).is_empty(), "{:?}", tree(&root.join("data4")));
    let _ = std::fs::remove_dir_all(&root);
}

/// How a job is stopped: by `jobs.cancel`, or by replacing the project.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Cancel,
    Replace,
}

fn stop(f: &mut Fx, id: u64, how: Stop) {
    match how {
        Stop::Cancel => f.s.execute("jobs.cancel", json!({"job": id})).map(drop).unwrap(),
        Stop::Replace => f.s.execute("file.newProject", json!({"name": "Other", "force": true})).map(drop).unwrap(),
    }
}

/// Cancel (or replace the project) while the input is prepared, while the helper works, and with
/// a ready result: nothing is applied, nothing new is left outside the cache, and only a ready
/// result is kept (in the cache).
#[test]
fn a_cancel_or_a_replaced_project_wins_at_every_stage() {
    for how in [Stop::Cancel, Stop::Replace] {
        // while preparing
        let mut f = fx("stop-prepare", ResultMode::Custom(echo_frames));
        super::ensure_project_id(&mut f.s);
        let started = Arc::new(AtomicBool::new(false));
        let before = snapshot(&f.s);
        let id = job_of(&frames_job(&mut f.s, Opts { hold_prepare: Some(started.clone()), media: true, ..Default::default() }, false).unwrap());
        until(&started, "the prepare step");
        stop(&mut f, id, how);
        finish(&mut f.s, id);
        assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"), "{how:?}");
        assert!(f.helper.started().is_empty(), "{how:?}: the helper was never asked");
        assert!(cache_files(&f).is_empty(), "{how:?}: {:?}", cache_files(&f));
        assert!(!f.media_root.join("AI Media").exists(), "{how:?}");
        if matches!(how, Stop::Cancel) {
            assert_eq!(snapshot(&f.s), before);
        }

        // while the helper works
        let mut f =
            fx_with("stop-helper", Script { features: vec![KIND.into()], result: ResultMode::Custom(echo_frames), steps: 100_000, ..Default::default() });
        super::ensure_project_id(&mut f.s);
        let before = snapshot(&f.s);
        let id = job_of(&frames_job(&mut f.s, Opts { media: true, ..Default::default() }, false).unwrap());
        let t0 = std::time::Instant::now();
        while f.helper.started().is_empty() {
            assert!(t0.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(2));
        }
        stop(&mut f, id, how);
        finish(&mut f.s, id);
        assert_eq!(job_error(&f.s, id).as_deref(), Some("stopped"), "{how:?}");
        assert_eq!(f.helper.cancelled().len(), 1, "{how:?}: the helper was told to stop");
        assert!(cache_files(&f).is_empty(), "{how:?}: the decoded input went too: {:?}", cache_files(&f));
        assert!(!f.media_root.join("AI Media").exists(), "{how:?}");
        if matches!(how, Stop::Cancel) {
            assert_eq!(snapshot(&f.s), before);
        }

        // with a ready result, already in its media folder
        let mut f = fx("stop-ready", ResultMode::Custom(echo_frames));
        super::ensure_project_id(&mut f.s);
        let before = snapshot(&f.s);
        let id = job_of(&frames_job(&mut f.s, Opts { media: true, ..Default::default() }, false).unwrap());
        ready(&f.s, id);
        assert!(f.media_root.join("AI Media").exists(), "{how:?}: staged off the UI thread");
        stop(&mut f, id, how);
        finish(&mut f.s, id);
        let e = job_error(&f.s, id).unwrap();
        assert!(e.contains("the result was not applied (kept in"), "{how:?}: {e}");
        assert!(!f.media_root.join("AI Media").exists(), "{how:?}: the media folder went: {:?}", tree(&f.media_root));
        assert_eq!(cache_files(&f).iter().filter(|p| p.contains(OUT)).count(), 12, "{how:?}: kept in the cache");
        if matches!(how, Stop::Cancel) {
            assert_eq!(snapshot(&f.s), before);
        } else {
            assert!(f.s.project.items.values().all(|i| i.name != "Test Frames"), "{how:?}: nothing reached the new project");
        }
    }
}

/// A job of an unsaved project whose project is saved before the result is applied: its media move
/// next to the saved project (links on one volume) and the data folder keeps nothing; a result a
/// finisher already opened stays where it was published (outside the cache), which is logged.
#[test]
fn media_follow_a_project_saved_while_the_job_ran() {
    for no_finish in [true, false] {
        let mut f = fx(if no_finish { "relocate" } else { "relocate-prepared" }, ResultMode::Custom(echo_frames));
        let id = job_of(&frames_job(&mut f.s, Opts { media: true, no_finish, ..Default::default() }, false).unwrap());
        ready(&f.s, id);
        let path = f.root.join("saved").join("p.fcproj");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        f.s.gesture_in_progress = true; // hold the result back while saving
        f.s.execute("file.saveAs", json!({"path": path.to_string_lossy()})).unwrap();
        f.s.gesture_in_progress = false;
        finish(&mut f.s, id);
        assert!(job_error(&f.s, id).is_none(), "{:?}", job_error(&f.s, id));
        let now = PathBuf::from(media_path(&f.s, clip_item(&f.s)));
        assert!(now.exists(), "{}", now.display());
        assert!(!now.starts_with(&f.cache), "{}", now.display());
        if no_finish {
            assert!(now.starts_with(path.parent().unwrap()), "{}", now.display());
            assert!(tree(&f.media_root).is_empty(), "nothing left in the data folder: {:?}", tree(&f.media_root));
        } else {
            assert!(now.starts_with(&f.media_root), "{}", now.display());
            assert!(f.s.log.entries.iter().any(|e| format!("{e:?}").contains("the result stays in")), "said");
        }
    }
}

/// A loose job's result still applies when its clip moved (the result depends only on the media);
/// a strict one's does not.
#[test]
fn a_loose_fingerprint_ignores_placement() {
    for loose in [true, false] {
        let mut f = fx(if loose { "loose" } else { "strict" }, ResultMode::Custom(echo_frames));
        let id = job_of(&frames_job(&mut f.s, Opts { loose, media: true, ..Default::default() }, false).unwrap());
        ready(&f.s, id);
        // the clip moves later in the sequence
        let seq = f.s.state.active_sequence.unwrap();
        f.s.edit("Move", |pr, _| {
            let q = pr.sequence_mut(seq).unwrap();
            for t in q.all_tracks_mut() {
                for it in &mut t.items {
                    it.start += Tick::from_seconds_f64(1.0);
                }
            }
            Ok(())
        })
        .unwrap();
        finish(&mut f.s, id);
        assert_eq!(job_error(&f.s, id).is_none(), loose, "loose {loose}: {:?}", job_error(&f.s, id));
    }
}

// ---------- decoding against generated clips ----------

/// Read a 32-bit float WAV written by [`audio::decode_to_wav`]: (channels, rate, samples).
fn read_wav(path: &Path) -> (u16, u32, Vec<f32>) {
    let b = std::fs::read(path).unwrap();
    assert_eq!(&b[0..4], b"RIFF");
    assert_eq!(u16::from_le_bytes([b[20], b[21]]), 3, "float");
    let ch = u16::from_le_bytes([b[22], b[23]]);
    let rate = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
    let n = u32::from_le_bytes([b[40], b[41], b[42], b[43]]) as usize;
    assert_eq!(b.len(), 44 + n, "the header's size is the data's");
    (ch, rate, b[44..].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

/// The clip's audio decoded on its own: what plays is what the WAV holds, sample for sample, for
/// the channels picked and for their mono average.
#[test]
fn audio_decodes_the_range_the_clip_plays() {
    let root = tmp_dir("ai-audio");
    let movie = root.join("a.mov");
    make_movie(&movie, DemoScene::OceanSunset, 64, 36, 24);
    let (mut s, _, _) = session_with(&[&movie]);
    // play only the middle of the media
    let seq = s.state.active_sequence.unwrap();
    s.edit("trim", |pr, _| {
        let it = &mut pr.sequence_mut(seq).unwrap().audio_tracks[0].items[0];
        it.source_in = Tick::from_seconds_f64(0.25);
        it.duration = Tick::from_seconds_f64(0.5);
        Ok(())
    })
    .unwrap();
    let clip = s.active_sequence().unwrap().audio_tracks[0].items[0].id;
    let t = audio::audio_target(&s, clip, 48_000, 0.0, 600.0, false).map_err(|e| format!("{e:?}")).unwrap();
    assert_eq!(t.offset_ticks(), Tick::from_seconds_f64(0.25), "the offset is exact in ticks");
    assert_eq!(t.samples, 24_000);
    let src = s.media.full_res_source(&s.project, t.item, &*s.services).unwrap();
    let want = src.audio_stream(t.stream, t.offset, t.samples as usize, t.rate).unwrap();
    for mono in [false, true] {
        let out = root.join(format!("a-{mono}.wav"));
        audio::decode_to_wav(&*src, &t.wav(mono), &out, &|| false, &mut |_| {}).unwrap();
        let (ch, rate, data) = read_wav(&out);
        assert_eq!(rate, 48_000);
        assert_eq!(usize::from(ch), if mono { 1 } else { t.channels.len() });
        assert_eq!(data.len(), t.samples as usize * usize::from(ch));
        for i in (0..t.samples as usize).step_by(997) {
            if mono {
                let avg = t.channels.iter().map(|c| want.channels[*c][i]).sum::<f32>() / t.channels.len() as f32;
                assert!((data[i] - avg).abs() < 1e-6, "sample {i}");
            } else {
                for (k, c) in t.channels.iter().enumerate() {
                    assert_eq!(data[i * t.channels.len() + k], want.channels[*c][i], "sample {i} channel {c}");
                }
            }
        }
        // never written over
        assert!(audio::decode_to_wav(&*src, &t.wav(mono), &out, &|| false, &mut |_| {}).is_err());
    }
    // a stop request stops the decode
    let e = audio::decode_to_wav(&*src, &t.wav(true), &root.join("stopped.wav"), &|| true, &mut |_| {}).unwrap_err();
    assert_eq!(e, "stopped");
    let _ = std::fs::remove_dir_all(&root);
}

/// Mono sources (one channel) and a source that ends before the range: one channel decoded,
/// the missing end padded with silence. Generated with ffmpeg (skipped without it).
#[test]
fn mono_audio_and_a_short_stream_decode() {
    let Some(ffmpeg) = filmcraft_testkit::oracle::ffmpeg_or_skip("ai_audio mono") else { return };
    let root = tmp_dir("ai-audio-mono");
    let wav = root.join("mono.wav");
    let ok = std::process::Command::new(&ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=1", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(&wav)
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg failed");
    let mut s = Session::default();
    let r = s.execute("file.import", json!({"paths": [wav.to_string_lossy()]})).unwrap();
    let item = ItemId(r["items"][0].as_u64().unwrap());
    s.execute("file.newSequenceFromClip", json!({"items": [item.0]})).unwrap();
    let clip = s.active_sequence().unwrap().audio_tracks[0].items[0].id;
    let t = audio::audio_target(&s, clip, 48_000, 0.0, 600.0, false).map_err(|e| format!("{e:?}")).unwrap();
    assert_eq!(t.channels, vec![0], "one source channel");
    let src = s.media.full_res_source(&s.project, item, &*s.services).unwrap();
    let out = root.join("out.wav");
    // ask for a little more than the media has: the end is silence, not an error
    let spec = audio::WavSpec { samples: t.samples + 4800, ..t.wav(false) };
    audio::decode_to_wav(&*src, &spec, &out, &|| false, &mut |_| {}).unwrap();
    let (ch, rate, data) = read_wav(&out);
    assert_eq!((ch, rate), (1, 48_000));
    assert_eq!(data.len(), spec.samples as usize);
    let peak = data[..t.samples as usize].iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!(peak > 0.05, "the tone is there (resampled to 48 kHz): {peak}");
    assert!(data[data.len() - 100..].iter().all(|v| v.abs() < 1e-3), "padded with silence");
    let _ = std::fs::remove_dir_all(&root);
}

/// The clip's frames decoded on their own match the source frames, at the first frame the clip
/// plays, also for a variable-frame-rate file (generated with ffmpeg; skipped without it).
#[test]
fn frames_decode_the_range_the_clip_plays_also_at_a_variable_rate() {
    let root = tmp_dir("ai-frames");
    let movie = root.join("a.mov");
    make_movie(&movie, DemoScene::Aurora, 64, 36, 24);
    let mut movies = vec![movie];
    if let Some(ffmpeg) = filmcraft_testkit::oracle::ffmpeg_or_skip("ai_video vfr") {
        // frames at uneven times: a 25 fps test pattern with every third frame dropped
        let vfr = root.join("vfr.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x36:rate=25:duration=2",
                "-vf",
                "select='not(eq(mod(n\\,3)\\,2))'",
                "-fps_mode",
                "vfr",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&vfr)
            .status()
            .unwrap()
            .success();
        assert!(ok, "ffmpeg failed");
        movies.push(vfr);
    }
    for movie in movies {
        let (mut s, items, _) = session_with(&[&movie]);
        let seq = s.state.active_sequence.unwrap();
        let rate = s.project.item(items[0]).unwrap().as_media().unwrap().info.video.as_ref().unwrap().frame_rate;
        s.edit("trim", |pr, _| {
            let it = &mut pr.sequence_mut(seq).unwrap().video_tracks[0].items[0];
            it.source_in = rate.tick_of(5);
            it.duration = rate.tick_of(10);
            Ok(())
        })
        .unwrap();
        let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
        let t = video::video_target(&s, clip, 1000).map_err(|e| format!("{e:?}")).unwrap();
        assert_eq!((t.first, t.frames), (5, 10), "{}", movie.display());
        assert!(matches!(video::video_target(&s, clip, 9), Err(video::Refused::Hard(_))), "a limit below the clip refuses it");
        let src = s.media.full_res_source(&s.project, t.item, &*s.services).unwrap();
        let dir = root.join(format!("out-{}", movie.file_stem().unwrap().to_string_lossy()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = video::decode_frames(&*src, &t.frames(), &dir, SRC, &|| false, &mut |_| {}).unwrap();
        assert_eq!(paths.len(), 10);
        for (k, p) in paths.iter().enumerate() {
            let png = filmcraft_media::still::decode_raster(p, &std::fs::read(p).unwrap()).unwrap();
            let want = src.video_frame(filmcraft_media::FrameRequest::full(t.rate.tick_of(t.first + k as i64))).unwrap();
            assert_eq!((png.width, png.height), (want.width, want.height));
            assert_eq!(png.rgba, want.to_rgba8(), "{} frame {k}", movie.display());
        }
        // never written over
        assert!(video::decode_frames(&*src, &t.frames(), &dir, SRC, &|| false, &mut |_| {}).is_err());
        // the result's media time is the source's minus the offset, keyframes and markers too
        let mut it = s.active_sequence().unwrap().video_tracks[0].items[0].clone();
        let before = it.source_in;
        video::shift_media_time(&mut it, ItemId(999), t.offset());
        assert_eq!(it.source_in, before - t.offset());
        assert_eq!(it.source_in, Tick::ZERO);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The frame target refuses what it cannot decode exactly: a still, a source position out of
/// range from a hostile project file.
#[test]
fn hostile_clip_positions_are_refused() {
    let root = tmp_dir("ai-frames-hostile");
    let movie = root.join("a.mov");
    make_movie(&movie, DemoScene::Aurora, 64, 36, 12);
    let (mut s, _, _) = session_with(&[&movie]);
    let seq = s.state.active_sequence.unwrap();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    for (sin, dur) in [(i64::MIN, 10), (-Tick::from_seconds_f64(1.0).0, 10), (i64::MAX - 5, 10), (Tick::from_seconds_f64(30.0).0, 1000)] {
        s.edit("hostile", |pr, _| {
            let it = &mut pr.sequence_mut(seq).unwrap().video_tracks[0].items[0];
            it.source_in = Tick(sin);
            it.duration = Tick(dur);
            Ok(())
        })
        .unwrap();
        assert!(matches!(video::video_target(&s, clip, 1000), Err(video::Refused::Hard(_))), "{sin}: plays none of its media");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Publishing across volumes copies (with `create_new`) and removes the source; a file already at
/// the target is left alone. Runs where `/dev/shm` is another file system than the temporary
/// folder (Linux); elsewhere the same calls take the link path, which the tests above cover.
#[test]
fn publishing_across_volumes_copies_and_never_replaces() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let root = tmp_dir("ai-media-volumes");
        let other_volume = std::fs::metadata(shm).is_ok_and(|m| std::fs::metadata(&root).is_ok_and(|r| r.dev() != m.dev()));
        if !other_volume {
            eprintln!("skipped: /dev/shm is not another file system here");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let job = shm.join(format!("filmcraft-ai-volumes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&job);
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(job.join("a.png"), vec![7u8; 10_000]).unwrap();
        let files = vec![job.canonicalize().unwrap().join("a.png")];
        let m = super::MediaDir { root: root.join("data"), parts: vec!["AI Media".into(), "k".into(), "j".into()] };
        let mut seen = 0;
        let out = super::stage(&files, &job, &m, 1 << 20, &|| false, &mut |n| seen = n).unwrap();
        assert_eq!(std::fs::read(&out[0]).unwrap(), vec![7u8; 10_000]);
        assert_eq!(seen, 10_000, "the copy reported its progress");
        assert!(!files[0].exists(), "moved, not copied");
        // a file in the way of a copy is never replaced
        std::fs::write(job.join("a.png"), b"again").unwrap();
        let m2 = super::MediaDir { root: root.join("data"), parts: vec!["AI Media".into(), "k".into(), "j2".into()] };
        std::fs::create_dir_all(m2.path().parent().unwrap()).unwrap();
        assert!(super::publish(&files[0], &out[0], &job, 1 << 20, &|| false, &mut |_| {}).is_err());
        assert_eq!(std::fs::read(&out[0]).unwrap(), vec![7u8; 10_000], "left alone");
        // a stopped copy leaves nothing at the target
        let stopped = root.join("stopped.png");
        assert!(super::publish(&files[0], &stopped, &job, 1 << 20, &|| true, &mut |_| {}).is_err());
        assert!(!stopped.exists());
        assert!(files[0].exists(), "the source stays when the copy did not finish");
        let _ = std::fs::remove_dir_all(&job);
        let _ = std::fs::remove_dir_all(&root);
    }
}
