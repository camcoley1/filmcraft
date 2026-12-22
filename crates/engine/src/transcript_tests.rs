use std::sync::Arc;

use filmcraft_media::{FrameRequest, MediaSource, SharedSource};
use serde_json::json;

use crate::Session;
use craft_asr::transcribe::FixedTranscriber;
use filmcraft_project::{ItemId, MediaRef, Transcript, Word};
use filmcraft_time::Tick;

struct CountingTranscriber {
    calls: std::sync::atomic::AtomicUsize,
    fail_at: Option<usize>,
}

impl craft_asr::transcribe::Transcriber for CountingTranscriber {
    fn id(&self) -> String {
        "counting".into()
    }

    fn transcribe(
        &self,
        audio: &[f32],
        _: &craft_asr::transcribe::Options,
        progress: craft_asr::transcribe::ProgressFn<'_>,
    ) -> Result<craft_asr::transcribe::Transcript, craft_asr::transcribe::SpeechError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if self.fail_at == Some(call) {
            return Err(craft_asr::transcribe::SpeechError::Io("intentional second-part failure".into()));
        }
        progress(0.5, "test");
        let end = craft_asr::transcribe::sample_tick(audio.len().min(8_000) as i64);
        Ok(craft_asr::transcribe::Transcript {
            language: "en".into(),
            words: vec![craft_asr::transcribe::Word::new("part", Tick::ZERO, end)],
            speakers: Vec::new(),
            source: self.id(),
        })
    }
}

/// The demo project with a fake transcriber whose transcript fits the first A1 clip's media:
/// "Hello um world." (Speaker 1), a 1.2 s pause, "Second speaker here." (Speaker 2).
fn session() -> (Session, ItemId, Tick) {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    let q = s.active_sequence().unwrap();
    let a = &q.audio_tracks[0].items[0];
    let (item, sin) = (a.item, a.source_in);
    let sec = |x: f64| sin + Tick::from_seconds_f64(x);
    let mut t = Transcript { language: "en".into(), ..Default::default() };
    for (text, a, b, sp) in
        [("Hello", 0.2, 0.5, 0), ("um", 0.6, 0.9, 0), ("world.", 1.0, 1.4, 0), ("Second", 2.6, 3.0, 1), ("speaker", 3.0, 3.5, 1), ("here.", 3.5, 4.0, 1)]
    {
        let mut w = Word::new(text, sec(a), sec(b));
        w.speaker = Some(sp);
        t.words.push(w);
    }
    t.normalize();
    s.transcriber = Some(Arc::new(FixedTranscriber { transcript: crate::transcript::to_asr(t), id: "fixed".into() }));
    let start = a_start(&s);
    (s, item, start)
}

fn a_start(s: &Session) -> Tick {
    s.active_sequence().unwrap().audio_tracks[0].items[0].start
}

fn words(s: &mut Session) -> Vec<String> {
    let r = s.execute("transcript.inspect", json!({})).unwrap();
    r["words"].as_array().unwrap().iter().map(|w| w["text"].as_str().unwrap().to_string()).collect()
}

#[test]
fn generate_inspect_search_and_rename() {
    let (mut s, item, start) = session();
    assert!(s.execute("transcript.select", json!({"from": 0})).is_err(), "disabled before transcribing");
    let r = s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    assert_eq!(r["items"][0]["words"], 6, "{r}");
    assert_eq!(r["items"][0]["source"], "fixed");
    assert_eq!(s.project.transcripts[&item].words.len(), 6);

    let r = s.execute("transcript.inspect", json!({})).unwrap();
    assert_eq!(words(&mut s), ["Hello", "um", "world.", "Second", "speaker", "here."]);
    assert_eq!(r["words"][0]["start"].as_i64().unwrap(), (start + Tick::from_seconds_f64(0.2)).0, "mapped to sequence time");
    assert_eq!(r["paragraphs"].as_array().unwrap().len(), 2, "speaker change splits paragraphs: {}", r["paragraphs"]);
    assert_eq!(r["speakers"], json!(["Speaker 1", "Speaker 2"]));

    let r = s.execute("transcript.search", json!({"query": "second spea"})).unwrap();
    assert_eq!(r["matches"], json!([{"from": 3, "to": 4, "start": r["matches"][0]["start"], "end": r["matches"][0]["end"]}]));

    s.execute("transcript.renameSpeaker", json!({"speaker": "Speaker 2", "name": "Ann"})).unwrap();
    let r = s.execute("transcript.inspect", json!({})).unwrap();
    assert_eq!(r["words"][3]["speaker"], "Ann");
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.project.transcripts[&item].speakers[1].name, "Speaker 2");
    s.execute("transcript.renameSpeaker", json!({"speaker": 0, "item": item.0, "name": "Bo"})).unwrap();
    assert_eq!(s.project.transcripts[&item].speakers[0].name, "Bo");
    assert!(s.execute("transcript.renameSpeaker", json!({"speaker": "Nobody", "name": "X"})).is_err());

    // transcribing is one undo step
    s.execute("edit.undo", json!({})).unwrap();
    s.execute("edit.undo", json!({})).unwrap();
    assert!(s.project.transcripts.is_empty());
}

#[test]
fn select_extract_and_lift_by_words() {
    let (mut s, item, _) = session();
    s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    let rate = s.sequence_rate();
    let before = s.active_sequence().unwrap().duration();

    let r = s.execute("transcript.select", json!({"from": 3, "to": 5})).unwrap();
    let (a, b) = (Tick(r["start"].as_i64().unwrap()), Tick(r["end"].as_i64().unwrap()));
    let q = s.active_sequence().unwrap();
    assert_eq!(q.mark_in, Some(a));
    assert_eq!(q.mark_out, Some(b - rate.frame_duration()), "Out is the last frame inside");
    assert_eq!(rate.snap(a), a, "frame aligned");
    assert_eq!(s.playhead(), a);

    // Extract "um": the sequence gets shorter by the word's frames and the word is gone
    let r = s.execute("transcript.extract", json!({"from": 1})).unwrap();
    let cut = Tick(r["end"].as_i64().unwrap()) - Tick(r["start"].as_i64().unwrap());
    assert!(cut > Tick::ZERO);
    assert_eq!(s.active_sequence().unwrap().duration(), before - cut);
    assert!(!words(&mut s).contains(&"um".to_string()), "{:?}", words(&mut s));
    s.active_sequence().unwrap().check().unwrap();
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.active_sequence().unwrap().duration(), before);

    // Lift leaves a gap: same duration, word gone
    s.execute("transcript.lift", json!({"from": 1, "to": 1})).unwrap();
    assert_eq!(s.active_sequence().unwrap().duration(), before);
    assert_eq!(words(&mut s), ["Hello", "world.", "Second", "speaker", "here."]);
    assert!(s.execute("transcript.extract", json!({"from": 99})).is_err());
}

#[test]
fn remove_fillers_pauses_and_create_captions() {
    let (mut s, item, _) = session();
    s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    silent_music(&mut s);
    let before = s.active_sequence().unwrap().duration();
    let r = s.execute("transcript.removeFillers", json!({})).unwrap();
    assert_eq!(r["removed"], 1, "{r}");
    assert!(!words(&mut s).contains(&"um".to_string()));
    let r = s.execute("transcript.removePauses", json!({"minSeconds": 1.0, "keepSeconds": 0.1})).unwrap();
    assert_eq!(r["removed"], 1, "{r}");
    let after = s.active_sequence().unwrap().duration();
    assert!(after < before - Tick::from_seconds_f64(1.0), "the pause and the filler are gone");
    assert_eq!(words(&mut s).len(), 5);
    s.active_sequence().unwrap().check().unwrap();

    let r = s.execute("transcript.createCaptions", json!({"maxChars": 32})).unwrap();
    assert_eq!(r["captions"], 2, "one caption per speaker: {r}");
    let q = s.active_sequence().unwrap();
    let tr = &q.caption_tracks[0];
    assert_eq!(tr.captions[0].text, "Hello world.");
    assert_eq!(tr.captions[1].speaker.as_deref(), Some("Speaker 2"));
    q.check().unwrap();
    // the captions carry per-word timings for animated captions, and they survive save and reopen
    let tr = tr.clone();
    let seq_words = crate::transcript::sequence_words(&s);
    let timed: Vec<(String, Tick)> = tr.captions.iter().flat_map(|c| c.words.iter().map(|w| (w.text.clone(), w.start))).collect();
    assert_eq!(timed.len(), 5, "{timed:?}");
    assert!(tr.captions.iter().all(|c| c.words_match_text()));
    for ((text, start), w) in timed.iter().zip(&seq_words) {
        assert_eq!((text, *start), (&w.text, w.start.max(Tick::ZERO)));
    }
    let bytes = filmcraft_format::encode(&s.project, true);
    let back = filmcraft_format::decode(&bytes).unwrap();
    let saved: Vec<_> = back.project.sequences().filter_map(|i| i.as_sequence()).flat_map(|q| q.caption_tracks.iter()).collect();
    assert_eq!(saved, [&tr]);
}

#[test]
fn set_delete_and_models() {
    let (mut s, item, _) = session();
    let t = json!({"language": "en", "words": [
        {"text": "b", "start": 2000, "end": 3000, "speaker": 1},
        {"text": "a", "start": 0, "end": 1000},
    ]});
    let r = s.execute("transcript.set", json!({"item": item.0, "transcript": t})).unwrap();
    assert_eq!(r["words"], 2);
    let tr = &s.project.transcripts[&item];
    assert_eq!(tr.words[0].text, "a", "normalized: sorted");
    assert_eq!(tr.speakers.len(), 2, "missing speaker labels added");
    assert_eq!(tr.source, "imported");
    assert!(s.execute("transcript.set", json!({"item": 999_999, "transcript": {}})).is_err());
    assert!(s.execute("transcript.set", json!({"item": item.0, "transcript": {"words": 3}})).is_err());

    // survives save/load
    let bytes = filmcraft_format::encode(&s.project, true);
    let back = filmcraft_format::decode(&bytes).unwrap();
    assert_eq!(back.project.transcripts[&item].words.len(), 2);

    s.execute("transcript.delete", json!({"items": [item.0]})).unwrap();
    assert!(s.project.transcripts.is_empty());
    assert!(s.execute("transcript.delete", json!({})).is_err());

    let m = s.execute("transcript.models", json!({})).unwrap();
    assert_eq!(m["available"], craft_asr::transcribe::available());
    assert!(m["models"].as_array().unwrap().iter().any(|x| x["id"] == "whisper-base"));
}

#[test]
fn generate_without_a_transcriber() {
    let (mut s, item, _) = session();
    s.transcriber = None;
    let e = s.execute("transcript.generate", json!({"items": [item.0], "model": "nope"})).unwrap_err().to_string();
    // a build without speech-to-text says that first: the command is disabled (#97)
    let why = if craft_asr::transcribe::available() { "unknown speech model" } else { "not available in this build" };
    assert!(e.contains(why), "{e}");
    if !craft_asr::transcribe::available() {
        assert!(!s.is_enabled("sequence.transcribe"), "Transcribe Sequence follows transcript.generate");
        let e = s.execute("transcript.generate", json!({"items": [item.0]})).unwrap_err().to_string();
        assert!(e.contains("whisper") && e.contains("not available"), "{e}");
        #[cfg(not(feature = "speech-download"))]
        assert!(s.execute("transcript.downloadModel", json!({})).unwrap_err().to_string().contains("not available"));
    }
    // defaults to the media of the open sequence's audio clips
    s.transcriber = Some(Arc::new(FixedTranscriber { transcript: crate::transcript::to_asr(Transcript::default()), id: "empty".into() }));
    assert!(s.is_enabled("sequence.transcribe"), "an installed recogniser enables Transcribe Sequence");
    let r = s.execute("transcript.generate", json!({})).unwrap();
    assert!(r["items"].as_array().unwrap().len() >= 2, "{r}");
}

/// G19: the model Transcribe needs (Settings ▸ Speech model), disclosed with every licence its
/// publishers state, and none once a host installed its own recogniser. Unknown models are
/// refused, and so is a download of a model that isn't on disk in a build without downloads.
#[test]
fn the_selected_speech_model_and_download_refusals() {
    let mut s = Session::default();
    let (m, installed) = crate::transcript::selected_model(&s).expect("the default model is in the catalogue");
    assert_eq!(m.id, craft_asr::transcribe::models::DEFAULT_MODEL);
    assert!(m.size() > 0);
    assert!(
        !crate::speech_models::licences(m).is_empty() && crate::speech_models::licences(m).iter().all(|l| !l.name.is_empty() && l.url.starts_with("https://")),
        "every licence links its terms"
    );
    assert!(s.execute("transcript.downloadModel", json!({"model": "no-such-model"})).is_err());
    assert!(s.execute("transcript.removeModel", json!({"model": "no-such-model"})).is_err());
    // (a computer that already has it gets `installed` instead, by design)
    if !cfg!(feature = "speech-download") && !installed {
        assert!(s.execute("transcript.downloadModel", json!({"wait": false})).is_err());
        assert!(s.jobs.is_empty(), "no job without downloads");
    }
    s.transcriber = Some(Arc::new(FixedTranscriber { transcript: crate::transcript::to_asr(Transcript::default()), id: "fixed".into() }));
    assert!(crate::transcript::selected_model(&s).is_none(), "an installed recogniser needs no model");
}

/// G19 (#5555 review): a model whose files all have the right size but fail their checksums is
/// damaged. Loading it says so and marks it, the size check before Transcribe then counts it as
/// missing (so the download dialog comes up to replace the file), and clearing the mark (a
/// download or a removal does) counts it again. A removal that fails before deleting anything
/// keeps the mark. A model that is simply missing is not marked.
#[test]
fn a_damaged_model_is_offered_for_download_again() {
    let m = crate::transcript::find_model("whisper-tiny").unwrap();
    let root = std::env::temp_dir().join(format!("filmcraft-damaged-model-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let not_installed = || craft_asr::transcribe::SpeechError::NotInstalled(m.id.into());
    std::fs::create_dir_all(&root).unwrap();
    let missing = crate::transcript::load_error(&root, not_installed()).to_string();
    assert!(missing.contains("not downloaded"), "{missing}");
    assert!(!crate::transcript::damaged(m.id));
    // every file at its size, but zeros: no checksum matches
    let dir = craft_asr::transcribe::models::model_dir(&root, m);
    std::fs::create_dir_all(&dir).unwrap();
    for f in m.files {
        std::fs::File::create(dir.join(f.name)).unwrap().set_len(f.size).unwrap();
    }
    assert!(crate::transcript::present_in(&root, m).1, "complete by size");
    assert!(!craft_asr::transcribe::models::installed(&root, m), "but not by checksum");
    let damaged = crate::transcript::load_error(&root, not_installed()).to_string();
    assert!(damaged.contains("damaged") && damaged.contains("Transcribe again"), "{damaged}");
    assert!(crate::transcript::damaged(m.id));
    assert!(!crate::transcript::present_in(&root, m).1, "Transcribe offers the download");
    // a removal that failed before deleting anything (#5555 review) leaves every file at its
    // size: the mark stays, so the next Transcribe still offers the repair download
    let before = crate::transcript::models_generation();
    crate::transcript::removal_done(&root, m, false);
    assert!(crate::transcript::damaged(m.id), "nothing was deleted: still damaged");
    assert!(!crate::transcript::present_in(&root, m).1, "Transcribe still offers the download");
    assert!(crate::transcript::models_generation() > before, "Settings looks again");
    crate::transcript::set_damaged(m.id, false);
    assert!(crate::transcript::present_in(&root, m).1, "unmarked: complete by size again");
    crate::transcript::set_damaged(m.id, true);
    // a partial failure: a file went, so the size check offers the download without the mark
    std::fs::remove_file(dir.join(m.files[0].name)).unwrap();
    crate::transcript::removal_done(&root, m, false);
    assert!(!crate::transcript::damaged(m.id), "a file went: the mark goes");
    // a removal that worked clears it too
    crate::transcript::set_damaged(m.id, true);
    assert!(crate::speech_models::remove(&root, m).unwrap() > 0);
    crate::transcript::removal_done(&root, m, true);
    assert!(!crate::transcript::damaged(m.id), "removed: the mark goes");
    let _ = std::fs::remove_dir_all(&root);
}

/// G19 (#5573 review): model files that are symbolic links to files of the right size are ready
/// for Transcribe, so it doesn't ask to download a model the engine loads (loading follows links).
/// Settings still counts them as not downloaded, as Remove sees them. A linked file that fails its
/// checksum is damaged, as a regular one is, so Transcribe offers the download.
#[cfg(unix)]
#[test]
fn linked_model_files_are_ready_without_a_download() {
    // not whisper-tiny: another test marks that one damaged meanwhile, and the mark is global
    let m = crate::transcript::find_model("whisper-base").unwrap();
    let root = std::env::temp_dir().join(format!("filmcraft-linked-model-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let elsewhere = root.join("elsewhere");
    let dir = craft_asr::transcribe::models::model_dir(&root, m);
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!crate::transcript::ready_in(&root, m), "nothing there yet");
    for f in m.files {
        let target = elsewhere.join(f.name);
        std::fs::File::create(&target).unwrap().set_len(f.size).unwrap();
        std::os::unix::fs::symlink(&target, dir.join(f.name)).unwrap();
    }
    assert!(crate::transcript::ready_in(&root, m), "linked files of the right size are ready");
    assert!(!crate::transcript::present_in(&root, m).1, "Settings doesn't count links as downloaded");
    // the linked files fail their checksums (zeros): loading says the model is damaged and marks it,
    // so Transcribe offers the download instead of counting it ready again (#5573 review)
    let not_installed = craft_asr::transcribe::SpeechError::NotInstalled(m.id.into());
    let e = crate::transcript::load_error(&root, not_installed).to_string();
    assert!(e.contains("damaged"), "{e}");
    assert!(!crate::transcript::ready_in(&root, m), "marked damaged: Transcribe offers the download");
    crate::transcript::set_damaged(m.id, false);
    assert!(crate::transcript::ready_in(&root, m));
    // a link to a file of the wrong size is not
    std::fs::File::create(elsewhere.join(m.files[0].name)).unwrap().set_len(m.files[0].size - 1).unwrap();
    assert!(!crate::transcript::ready_in(&root, m));
    let _ = std::fs::remove_dir_all(&root);
}

/// G19 (#5555 review): marking a model damaged, or clearing the mark, bumps the models
/// generation, so an open Settings page looks at the model again instead of still saying it is
/// downloaded.
#[test]
fn marking_a_model_damaged_refreshes_settings() {
    let id = crate::transcript::find_model("whisper-small").unwrap().id;
    let before = crate::transcript::models_generation();
    crate::transcript::set_damaged(id, true);
    let marked = crate::transcript::models_generation();
    assert!(marked > before, "marked: Settings looks again");
    crate::transcript::set_damaged(id, false);
    assert!(crate::transcript::models_generation() > marked, "cleared: Settings looks again");
}

/// G19 (#2507 review): while a download of a model is running, or still stopping after Cancel, a
/// second download of it is refused (it would write the same `.part` files), and so is removing
/// it. Checked before the disk is looked at, so the result never depends on this computer.
#[test]
fn a_model_still_downloading_is_neither_fetched_again_nor_removed() {
    let mut s = Session::default();
    let id = "whisper-small";
    let guard = crate::transcript::InFlight::start(id).expect("nothing else downloads in tests");
    assert!(crate::transcript::InFlight::start(id).is_none());
    assert!(crate::transcript::downloading(id));
    if cfg!(feature = "speech-download") {
        let e = s.execute("transcript.downloadModel", json!({"model": id, "wait": false})).unwrap_err();
        assert!(e.to_string().contains("still stopping"), "{e}");
        assert!(s.jobs.is_empty(), "no second job");
    }
    let e = s.execute("transcript.removeModel", json!({"model": id})).unwrap_err();
    assert!(e.to_string().contains("still downloading"), "{e}");
    drop(guard);
    assert!(!crate::transcript::downloading(id), "the mark goes with the job");
}

/// Transcribe after a download runs on the clips that were asked for: the targets are named when
/// the request is made, so a selection or sequence change during the download changes nothing.
#[test]
fn a_transcription_waiting_for_a_download_keeps_its_clips() {
    let (mut s, item, _) = session();
    let other = s
        .project
        .items
        .keys()
        .copied()
        .find(|i| *i != item && crate::transcript::pinned_transcription(&s, "transcript.generate", &json!({"item": i.0})).is_some());
    s.state.project_selection = vec![item];
    let (cmd, p) = crate::transcript::pinned_transcription(&s, "transcript.generate", &json!({"language": "en"})).unwrap();
    assert_eq!(cmd, "transcript.generate");
    assert_eq!(p["items"], json!([item.0]), "the selection at the time is named");
    assert_eq!(p["language"], json!("en"), "the other parameters are kept");
    if let Some(o) = other {
        // run the saved command after the selection moved: only the clip named then is transcribed
        s.state.project_selection = vec![o];
        s.execute(&cmd, p.clone()).unwrap();
        assert!(s.project.transcripts.contains_key(&item), "the clip named then is transcribed");
        assert!(!s.project.transcripts.contains_key(&o), "a later selection does not move it");
    }
    // Transcribe Sequence… names the active sequence's audio clips, as running it now would
    let (cmd, q) = crate::transcript::pinned_transcription(&s, "sequence.transcribe", &json!({})).unwrap();
    assert_eq!(cmd, "transcript.generate");
    let seq = s.active_sequence().unwrap();
    for id in q["items"].as_array().unwrap() {
        assert!(seq.audio_tracks.iter().flat_map(|t| &t.items).any(|c| json!(c.item.0) == *id), "{id} is a clip of the sequence");
    }
    assert!(crate::transcript::pinned_transcription(&s, "edit.undo", &json!({})).is_none(), "only transcriptions are pinned");
}

/// A download ending (however it ends) tells the UI to look at the disk again.
#[test]
fn a_download_ending_changes_the_models_generation() {
    let before = crate::transcript::models_generation();
    let guard = crate::transcript::InFlight::start("whisper-base").expect("nothing else downloads whisper-base in these tests");
    drop(guard);
    assert!(crate::transcript::models_generation() > before);
}

/// A recogniser that holds each run until the test opens it (or the job is cancelled), so a
/// background job is still running while the test changes things.
struct Gate {
    open: Arc<std::sync::atomic::AtomicBool>,
    inner: Arc<dyn craft_asr::transcribe::Transcriber>,
}

impl craft_asr::transcribe::Transcriber for Gate {
    fn id(&self) -> String {
        self.inner.id()
    }
    fn transcribe(
        &self,
        audio: &[f32],
        opts: &craft_asr::transcribe::Options,
        progress: craft_asr::transcribe::ProgressFn,
    ) -> Result<craft_asr::transcribe::Transcript, craft_asr::transcribe::SpeechError> {
        while !self.open.load(std::sync::atomic::Ordering::Acquire) {
            if !progress(0.0, "Waiting") {
                return Err(craft_asr::transcribe::SpeechError::Cancelled);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        self.inner.transcribe(audio, opts, progress)
    }
}

/// [`session`] with its recogniser held shut; the flag opens it.
fn gated_session() -> (Session, ItemId, Arc<std::sync::atomic::AtomicBool>) {
    let (mut s, item, _) = session();
    let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    s.transcriber = Some(Arc::new(Gate { open: open.clone(), inner: s.transcriber.clone().unwrap() }));
    (s, item, open)
}

/// Wait (bounded) until the job behind `prog` has finished; fails the test if it doesn't.
fn wait_finished(prog: &filmcraft_export::Progress) {
    wait_finished_with_limit(prog, 1000);
}

fn wait_finished_with_limit(prog: &filmcraft_export::Progress, polls: usize) {
    for _ in 0..polls {
        if prog.finished.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the background job did not finish");
}

fn progress_of(s: &Session, id: u64) -> Arc<filmcraft_export::Progress> {
    s.jobs.iter().find(|j| j.id == id).expect("the job").progress.clone()
}

/// Wait until the background job `id` has finished, then apply it as a UI frame would.
fn finish_job(s: &mut Session, id: u64) {
    wait_finished(&progress_of(s, id));
    s.poll_persistence();
}

/// `"wait": false` transcribes in a background job (the app): it returns at once with the job,
/// and the transcript is stored, as one undo step, once the job has finished.
#[test]
fn a_background_transcription_stores_its_transcript_when_it_finishes() {
    let (mut s, item, open) = gated_session();
    let undo = s.history.undo.len();
    let r = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap();
    let id = r["job"].as_u64().expect("a job");
    assert_eq!(crate::transcript::running_job(&s), Some(id));
    assert!(!s.project.transcripts.contains_key(&item), "nothing stored while it runs");
    open.store(true, std::sync::atomic::Ordering::Release);
    finish_job(&mut s, id);
    assert!(s.project.transcripts.contains_key(&item));
    assert_eq!(s.history.undo.len(), undo + 1, "one undo step");
    assert!(crate::transcript::running_job(&s).is_none());
    let job = s.jobs.iter().find(|j| j.id == id).unwrap();
    assert_eq!(job.progress.done.load(std::sync::atomic::Ordering::Relaxed), job.progress.total.load(std::sync::atomic::Ordering::Relaxed));
}

/// Headless sessions (CLI, MCP, control channel) have no UI frame: the next command stores a
/// finished background transcription.
#[test]
fn a_headless_session_stores_a_background_transcription_on_its_next_command() {
    let (mut s, item, _) = session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    wait_finished(&progress_of(&s, id));
    s.execute("transcript.inspect", json!({})).unwrap();
    assert!(s.project.transcripts.contains_key(&item));
    assert!(crate::transcript::running_job(&s).is_none());
}

/// A cancelled background transcription, or one whose project was replaced meanwhile, stores
/// nothing.
#[test]
fn a_cancelled_or_outdated_background_transcription_stores_nothing() {
    let (mut s, item, _open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    s.execute("jobs.cancel", json!({"job": id})).unwrap();
    finish_job(&mut s, id);
    assert!(s.project.transcripts.is_empty(), "cancelled: nothing stored");
    assert!(crate::transcript::running_job(&s).is_none());

    let (mut s, item, open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    let prog = progress_of(&s, id);
    let transcriber = s.transcriber.clone();
    s.execute("file.openDemoProject", json!({})).unwrap();
    s.transcriber = transcriber;
    open.store(true, std::sync::atomic::Ordering::Release);
    // the old job really produced its transcript: only the project check keeps it out
    wait_finished(&prog);
    assert!(prog.error.lock().unwrap().is_none(), "the job succeeded");
    s.poll_persistence();
    assert!(s.project.transcripts.is_empty(), "another project: nothing stored in it");
}

/// A clip whose transcript was set while its transcription ran keeps that transcript, and when
/// nothing is left to store there is no undo step.
#[test]
fn a_transcript_set_meanwhile_is_kept() {
    let (mut s, item, open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    let mine = Transcript { language: "en".into(), words: vec![Word::new("Mine", Tick::ZERO, Tick::from_seconds_f64(0.5))], ..Default::default() };
    let mine = serde_json::to_value(mine).unwrap();
    s.execute("transcript.set", json!({"item": item.0, "transcript": mine})).unwrap();
    let undo = s.history.undo.len();
    open.store(true, std::sync::atomic::Ordering::Release);
    finish_job(&mut s, id);
    let t = &s.project.transcripts[&item];
    assert_eq!(t.words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["Mine"], "the set transcript is kept");
    assert_eq!(s.history.undo.len(), undo, "no empty undo step");
    // the job's outcome says so too, not only a toast
    let jobs = s.execute("jobs.list", json!({})).unwrap().to_string();
    assert!(jobs.contains("left as they are"), "{jobs}");
}

/// A transcript set and deleted again while its transcription runs ends as it began, but the user
/// touched it: the deletion stands. An item nobody touched still gets its transcript.
#[test]
fn a_transcript_set_and_deleted_meanwhile_stays_deleted() {
    let (mut s, touched, open) = gated_session();
    let untouched = s
        .active_sequence()
        .unwrap()
        .audio_tracks
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(|c| s.project.resolve_media(c.item).map(|(root, _, _)| root))
        .find(|&m| m != touched)
        .expect("a second media item with audio");
    let id = s.execute("transcript.generate", json!({"items": [touched.0, untouched.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    let mine = Transcript { language: "en".into(), words: vec![Word::new("Mine", Tick::ZERO, Tick::from_seconds_f64(0.5))], ..Default::default() };
    s.execute("transcript.set", json!({"item": touched.0, "transcript": serde_json::to_value(mine).unwrap()})).unwrap();
    s.execute("transcript.delete", json!({"items": [touched.0]})).unwrap();
    assert!(!s.project.transcripts.contains_key(&touched), "back to no transcript, as when it started");
    open.store(true, std::sync::atomic::Ordering::Release);
    finish_job(&mut s, id);
    assert!(!s.project.transcripts.contains_key(&touched), "the deleted transcript is not brought back");
    assert!(s.project.transcripts.contains_key(&untouched), "the untouched item gets its transcript");
}

/// A file replaced at the same path and reread (`media.refreshChanged`) while its transcription
/// runs keeps the old recording's words off the new one: its media reference didn't change.
#[test]
fn a_file_reread_meanwhile_keeps_the_old_words_off_it() {
    let dir = crate::media_test_util::tmp_dir("transcribe-reread");
    let wav = dir.join("voice.wav");
    let write = |seconds: f32| std::fs::write(&wav, crate::voiceover::write_wav_f32(&vec![0.0; (48_000.0 * seconds) as usize], 48_000)).unwrap();
    write(2.0);
    let mut s = Session::default();
    let r = s.execute("file.import", json!({"paths": [wav.to_string_lossy()]})).unwrap();
    let item = ItemId(r["items"][0].as_u64().unwrap());
    let said = Transcript { language: "en".into(), words: vec![Word::new("Old", Tick::ZERO, Tick::from_seconds_f64(0.5))], ..Default::default() };
    let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    s.transcriber =
        Some(Arc::new(Gate { open: open.clone(), inner: Arc::new(FixedTranscriber { transcript: crate::transcript::to_asr(said), id: "fixed".into() }) }));
    // the first look only remembers the files
    s.execute("media.refreshChanged", json!({})).unwrap();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    write(3.0);
    assert_eq!(s.execute("media.refreshChanged", json!({})).unwrap()["refreshed"], json!([item.0]), "the new file is read");
    open.store(true, std::sync::atomic::Ordering::Release);
    finish_job(&mut s, id);
    assert!(!s.project.transcripts.contains_key(&item), "the old recording's words are not stored on the new one");
    let jobs = s.execute("jobs.list", json!({})).unwrap().to_string();
    assert!(jobs.contains("left as they are"), "{jobs}");
}

/// A speaker renamed in another clip while this one is transcribed again doesn't count as this
/// clip changing.
#[test]
fn a_speaker_renamed_elsewhere_keeps_the_result() {
    let (mut s, item, open) = gated_session();
    let other = s.project.items.values().find(|i| i.id != item && i.as_media().is_some_and(|m| m.info.has_audio())).expect("another audio item").id;
    let with =
        |name: &str| json!({"language": "en", "speakers": [{"name": name}], "words": [{"text": "Hi", "start": 0, "end": 254016000000_i64, "speaker": 0}]});
    s.execute("transcript.set", json!({"item": item.0, "transcript": with("Ann")})).unwrap();
    s.execute("transcript.set", json!({"item": other.0, "transcript": with("Bob")})).unwrap();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    s.execute("transcript.renameSpeaker", json!({"speaker": "Bob", "name": "Rob"})).unwrap();
    open.store(true, std::sync::atomic::Ordering::Release);
    finish_job(&mut s, id);
    assert!(s.project.transcripts[&item].words.iter().any(|w| w.text == "Hello"), "this clip's new transcript is stored");
    assert_eq!(s.project.transcripts[&other].speakers[0].name, "Rob", "the rename stays");
}

/// A Cancel that lands after the recogniser finished stores nothing, and the job says so instead
/// of its "Transcribed" status.
#[test]
fn a_cancel_after_recognition_says_nothing_was_stored() {
    let (mut s, item, open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    open.store(true, std::sync::atomic::Ordering::Release);
    let prog = progress_of(&s, id);
    wait_finished(&prog);
    prog.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    s.poll_persistence();
    assert!(!s.project.transcripts.contains_key(&item), "nothing stored");
    let jobs = s.execute("jobs.list", json!({})).unwrap().to_string();
    assert!(jobs.contains("nothing was stored"), "{jobs}");
}

/// The same through `jobs.cancel` in a headless session (CLI, MCP, control channel), which stores
/// finished background transcriptions before each command: a Cancel that reaches the session before
/// the transcript is stored still wins (#5573 review).
#[test]
fn jobs_cancel_after_recognition_stores_nothing() {
    let (mut s, item, open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    open.store(true, std::sync::atomic::Ordering::Release);
    wait_finished(&progress_of(&s, id));
    s.execute("jobs.cancel", json!({"job": id})).unwrap();
    assert!(!s.project.transcripts.contains_key(&item), "the cancel came first");
    let jobs = s.execute("jobs.list", json!({})).unwrap().to_string();
    assert!(!s.project.transcripts.contains_key(&item), "and the next command stores nothing");
    assert!(jobs.contains("nothing was stored"), "{jobs}");
}

/// A transcription that finishes during a dynamic trim is stored once the trim is committed: the
/// trim's live updates re-apply the project from before it and would drop it.
#[test]
fn a_transcription_finishing_during_a_dynamic_trim_is_kept() {
    let (mut s, item, open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.execute("trim.selectEditPoint", json!({"clip": clip.0, "edge": "out", "kind": "roll"})).unwrap();
    s.execute("trim.shuttle", json!({"direction": "forward", "clock": 10.0})).unwrap();
    open.store(true, std::sync::atomic::Ordering::Release);
    wait_finished(&progress_of(&s, id));
    s.poll_persistence();
    s.execute("trim.tick", json!({"clock": 10.5})).unwrap();
    s.execute("trim.shuttleStop", json!({"clock": 11.0})).unwrap();
    s.poll_persistence();
    assert!(s.project.transcripts.contains_key(&item), "stored after the trim");
    assert!(crate::transcript::running_job(&s).is_none());
}

/// A second transcription, in the background or not, is refused while one runs in the background
/// (it would load a second model).
#[test]
fn one_background_transcription_at_a_time() {
    let (mut s, item, open) = gated_session();
    let id = s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).unwrap()["job"].as_u64().unwrap();
    let again = s.execute("transcript.generate", json!({"items": [item.0], "wait": false}));
    assert!(again.unwrap_err().to_string().contains("already running"));
    // a transcription here and now (agents, the CLI, automatic transcription) waits its turn too
    let inline = s.execute("transcript.generate", json!({"items": [item.0]}));
    assert!(inline.unwrap_err().to_string().contains("already running"));
    open.store(true, std::sync::atomic::Ordering::Release);
    finish_job(&mut s, id);
    assert!(s.execute("transcript.generate", json!({"items": [item.0], "wait": false})).is_ok(), "allowed again once it is done");
}

/// A recording longer than one audio read allows (the media layer caps a buffer at 512 MB; 75
/// minutes of stereo at 16 kHz is 576 MB) is read in pieces: it used to fail as "none of the
/// clips has audio to transcribe".
#[test]
fn generate_reads_a_long_recording_in_pieces() {
    let (mut s, _, _) = session();
    let r = s.execute("file.newBarsAndTone", json!({"seconds": 75.0 * 60.0})).unwrap();
    let item = r["item"].as_u64().unwrap();
    let r = s.execute("transcript.generate", json!({"items": [item]})).unwrap();
    assert_eq!(r["items"][0]["item"], item, "{r}");
    assert_eq!(r["skipped"], json!([]), "{r}");
}

/// The same long recording transcribed in the background (`"wait": false`, the app): the job reads
/// it in pieces too, and its transcript is stored when the job finishes.
#[test]
fn a_background_transcription_reads_a_long_recording_in_pieces() {
    let (mut s, _, _) = session();
    let item = s.execute("file.newBarsAndTone", json!({"seconds": 75.0 * 60.0})).unwrap()["item"].as_u64().unwrap();
    let r = s.execute("transcript.generate", json!({"items": [item], "wait": false})).unwrap();
    assert_eq!(r["errors"], json!([]), "{r}");
    // Generating 75 minutes of stereo audio can outlast the short jobs under coverage.
    // Keep a bounded hang guard and wait for the real completion signal before polling.
    let id = r["job"].as_u64().expect("a job");
    wait_finished_with_limit(&progress_of(&s, id), 12_000);
    s.poll_persistence();
    assert!(s.project.transcripts.contains_key(&ItemId(item)), "stored once the job finished");
}

#[test]
fn generate_refuses_offline_audio_without_replacing_its_transcript() {
    let (mut s, _, _) = session();
    let item =
        s.execute("file.newOfflineFile", json!({"name": "Offline Take", "seconds": 4, "video": false, "audio": true})).unwrap()["item"].as_u64().unwrap();
    let old = Transcript { language: "en".into(), words: vec![Word::new("keep", Tick::ZERO, Tick::from_seconds_f64(0.5))], ..Default::default() };
    s.execute("transcript.set", json!({"item": item, "transcript": old})).unwrap();

    let error = s.execute("transcript.generate", json!({"items": [item]})).unwrap_err().to_string();

    assert!(error.contains("Offline Take") && error.contains("offline"), "{error}");
    assert_eq!(s.project.transcripts[&ItemId(item)].words[0].text, "keep");
}

/// In the background (`"wait": false`) offline audio is refused before a job starts, with the same
/// reason, and the transcript stays.
#[test]
fn a_background_transcription_refuses_offline_audio_before_starting() {
    let (mut s, _, _) = session();
    let item =
        s.execute("file.newOfflineFile", json!({"name": "Offline Take", "seconds": 4, "video": false, "audio": true})).unwrap()["item"].as_u64().unwrap();
    let old = Transcript { language: "en".into(), words: vec![Word::new("keep", Tick::ZERO, Tick::from_seconds_f64(0.5))], ..Default::default() };
    s.execute("transcript.set", json!({"item": item, "transcript": old})).unwrap();

    let error = s.execute("transcript.generate", json!({"items": [item], "wait": false})).unwrap_err().to_string();

    assert!(error.contains("Offline Take") && error.contains("offline"), "{error}");
    assert!(crate::transcript::running_job(&s).is_none(), "no job");
    assert_eq!(s.project.transcripts[&ItemId(item)].words[0].text, "keep");
}

#[test]
fn generate_uses_an_online_proxy_after_the_original_was_missing() {
    let (mut s, _, _) = session();
    let item = ItemId(
        s.execute("file.newOfflineFile", json!({"name": "Missing Original", "seconds": 4, "video": true, "audio": true})).unwrap()["item"].as_u64().unwrap(),
    );
    {
        let media = Arc::make_mut(&mut s.project).item_mut(item).unwrap().as_media_mut().unwrap();
        media.media = MediaRef::File { path: "missing-original.testav".into() };
        media.offline = false;
    }
    s.services = Arc::new(MissingOriginalWithProxy);
    s.media.register_opener(online_proxy_opener);

    let slate = s.source(item).unwrap();
    assert!(slate.is_offline_slate());
    assert_eq!(s.media.offline_status(item).unwrap().reason, filmcraft_render::offline::OfflineReason::Missing);

    Arc::make_mut(&mut s.project).item_mut(item).unwrap().as_media_mut().unwrap().proxy = Some(MediaRef::File { path: "online-proxy.testproxy".into() });
    s.media.set_use_proxies(true);
    let proxy = s.source(item).unwrap();
    assert!(!proxy.is_offline_slate());
    assert!(s.media.offline_status(item).is_some(), "the original's previous missing status remains cached");

    let proxy_identity = crate::transcript::test_audio_source_identity(&s, item).unwrap().unwrap();
    assert!(proxy_identity.starts_with("online-proxy.testproxy|"), "resume identity must use the audio actually read: {proxy_identity}");
    Arc::make_mut(&mut s.project).item_mut(item).unwrap().as_media_mut().unwrap().proxy = Some(MediaRef::File { path: "replacement-proxy.testproxy".into() });
    let replacement_identity = crate::transcript::test_audio_source_identity(&s, item).unwrap().unwrap();
    assert!(replacement_identity.starts_with("replacement-proxy.testproxy|"), "a changed proxy must not reuse old parts: {replacement_identity}");
    assert_ne!(proxy_identity, replacement_identity);

    let result = s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    assert_eq!(result["items"][0]["item"], item.0, "{result}");
    assert_eq!(s.project.transcripts[&item].words[0].text, "Hello");
}

#[test]
fn segmented_generate_resumes_saved_boundaries_and_commits_once() {
    let dir = tempfile::tempdir().unwrap();
    crate::transcript_long::TEST_ROOT.with(|root| *root.borrow_mut() = Some(dir.path().to_path_buf()));
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    let item = s.execute("file.newBarsAndTone", json!({"seconds": 25.0 * 60.0})).unwrap()["item"].as_u64().unwrap();
    let store = std::sync::Arc::new(CountingTranscriber { calls: std::sync::atomic::AtomicUsize::new(0), fail_at: Some(2) });
    s.transcriber = Some(store.clone());

    let failed = s.execute("transcript.generate", json!({"items": [item], "mode": "segmented", "partSeconds": 600}));
    assert!(failed.is_err(), "the second part deliberately fails");
    assert!(!s.project.transcripts.contains_key(&ItemId(item)), "a partial transcript must not replace project data");
    assert_eq!(store.calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    let plan = s.execute("transcript.plan", json!({"items": [item], "partSeconds": 600})).unwrap();
    assert_eq!(plan["reasonCode"], "resume", "{plan}");
    assert!(plan["resume"]["doneSeconds"].as_f64().unwrap_or(0.0) > 0.0, "{plan}");

    let retry = std::sync::Arc::new(CountingTranscriber { calls: std::sync::atomic::AtomicUsize::new(0), fail_at: None });
    s.transcriber = Some(retry.clone());
    let result = s.execute("transcript.generate", json!({"items": [item], "mode": "segmented", "partSeconds": 600})).unwrap();
    assert_eq!(result["skipped"], json!([]), "{result}");
    assert_eq!(retry.calls.load(std::sync::atomic::Ordering::SeqCst), 2, "retry starts at the saved boundary");
    let transcript = &s.project.transcripts[&ItemId(item)];
    assert_eq!(transcript.words.len(), 3, "one result per part: {transcript:?}");
    assert!(transcript.words[1].start > Tick::from_seconds_f64(500.0));
    assert!(transcript.words[2].start > Tick::from_seconds_f64(1_000.0));
    let plan_after = s.execute("transcript.plan", json!({"items": [item], "partSeconds": 600})).unwrap();
    assert!(plan_after["resume"].is_null(), "completed store is removed after commit: {plan_after}");
    crate::transcript_long::TEST_ROOT.with(|root| *root.borrow_mut() = None);
}

/// The same in the background: a run that stops keeps its finished parts, whether it failed or was cancelled once the last part
/// was done, the next one continues from them, and they are removed only when their transcript is stored.
#[test]
fn a_background_segmented_run_keeps_its_parts_until_they_are_stored() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    crate::transcript_long::TEST_ROOT.with(|root| *root.borrow_mut() = Some(dir.path().to_path_buf()));
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    let item = s.execute("file.newBarsAndTone", json!({"seconds": 25.0 * 60.0})).unwrap()["item"].as_u64().unwrap();
    let run = |s: &mut Session, fail_at: Option<usize>| {
        let t = Arc::new(CountingTranscriber { calls: AtomicUsize::new(0), fail_at });
        s.transcriber = Some(t.clone());
        let r = s.execute("transcript.generate", json!({"items": [item], "mode": "segmented", "partSeconds": 600, "wait": false})).unwrap();
        let id = r["job"].as_u64().expect("a job");
        wait_finished(&progress_of(s, id));
        (id, t.calls.load(Ordering::SeqCst))
    };
    let resume = |s: &mut Session| s.execute("transcript.plan", json!({"items": [item], "partSeconds": 600})).unwrap()["resume"].clone();

    let (_, calls) = run(&mut s, Some(2));
    s.poll_persistence();
    assert_eq!(calls, 2, "the second part deliberately fails");
    assert!(!s.project.transcripts.contains_key(&ItemId(item)), "a partial transcript is not stored");
    let saved = resume(&mut s);
    assert!(saved["doneSeconds"].as_f64().unwrap_or(0.0) > 0.0, "the first part is kept: {saved}");

    let (id, calls) = run(&mut s, None);
    assert_eq!(calls, 2, "continues after the saved part");
    s.execute("jobs.cancel", json!({"job": id})).unwrap();
    s.poll_persistence();
    assert!(!s.project.transcripts.contains_key(&ItemId(item)), "cancelled: nothing is stored");
    assert!(!resume(&mut s).is_null(), "and the finished parts are kept");

    let (_, calls) = run(&mut s, None);
    s.poll_persistence();
    assert_eq!(calls, 0, "every part was already recognised");
    assert_eq!(s.project.transcripts[&ItemId(item)].words.len(), 3, "one word per part");
    assert!(resume(&mut s).is_null(), "the parts are removed once stored");
    crate::transcript_long::TEST_ROOT.with(|root| *root.borrow_mut() = None);
}

struct MissingOriginalWithProxy;

impl crate::Services for MissingOriginalWithProxy {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        if path.ends_with("missing-original.testav") { Err(std::io::Error::new(std::io::ErrorKind::NotFound, path.to_string())) } else { Ok(vec![0]) }
    }

    fn write_file(&self, _: &str, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
}

fn online_proxy_opener(name: &str, _: Arc<[u8]>) -> Option<filmcraft_media::Result<SharedSource>> {
    if !name.ends_with(".testproxy") {
        return None;
    }
    let src = filmcraft_media::generators::GeneratorSource::new(
        filmcraft_media::Generator::Demo(filmcraft_media::DemoScene::Aurora),
        64,
        32,
        filmcraft_time::FrameRate::FPS_24,
        Tick::from_seconds_f64(4.0),
    );
    Some(Ok(Arc::new(src)))
}

#[test]
fn generate_keeps_audio_when_only_video_decode_is_unreadable() {
    let (mut s, _, _) = session();
    s.transcriber = Some(Arc::new(FixedTranscriber {
        transcript: crate::transcript::to_asr(Transcript {
            language: "en".into(),
            words: vec![Word::new("speech", Tick::ZERO, Tick::from_seconds_f64(0.5))],
            ..Default::default()
        }),
        id: "fixed".into(),
    }));
    let item = ItemId(
        s.execute("file.newOfflineFile", json!({"name": "Readable Audio", "seconds": 4, "video": true, "audio": true})).unwrap()["item"].as_u64().unwrap(),
    );
    let path = "unsupported-video-with-readable-audio.testav";
    let info = {
        let media = Arc::make_mut(&mut s.project).item_mut(item).unwrap().as_media_mut().unwrap();
        media.media = MediaRef::File { path: path.into() };
        media.offline = false;
        media.info.clone()
    };
    s.services = Arc::new(TestMediaServices);
    s.media.register_opener(unsupported_video_opener);
    assert!(info.has_audio());
    let src = s.source(item).unwrap();

    assert!(src.video_frame(FrameRequest { time: Tick::ZERO, scale: 1.0 }).is_ok());
    assert_eq!(s.media.offline_status(item).unwrap().reason, filmcraft_render::offline::OfflineReason::Unreadable);
    let audio = src.audio(0, 4_000, 16_000).unwrap();
    assert!(audio.channels.iter().flatten().any(|sample| *sample != 0.0), "source audio is readable, not the silent slate fallback");

    let r = s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    assert_eq!(r["items"][0]["item"], item.0, "{r}");
    assert_eq!(s.project.transcripts[&item].words[0].text, "speech");
}

struct UnsupportedVideoWithAudio {
    inner: SharedSource,
}

fn unsupported_video_opener(name: &str, _: Arc<[u8]>) -> Option<filmcraft_media::Result<SharedSource>> {
    if !name.ends_with(".testav") {
        return None;
    }
    let inner: SharedSource = Arc::new(filmcraft_media::generators::GeneratorSource::new(
        filmcraft_media::Generator::Demo(filmcraft_media::DemoScene::Aurora),
        64,
        32,
        filmcraft_time::FrameRate::FPS_24,
        Tick::from_seconds_f64(4.0),
    ));
    Some(Ok(Arc::new(UnsupportedVideoWithAudio { inner }) as SharedSource))
}

struct TestMediaServices;

impl crate::Services for TestMediaServices {
    fn read_file(&self, _: &str) -> std::io::Result<Vec<u8>> {
        Ok(vec![0])
    }

    fn write_file(&self, _: &str, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
}

impl MediaSource for UnsupportedVideoWithAudio {
    fn info(&self) -> &filmcraft_media::MediaInfo {
        self.inner.info()
    }

    fn video_frame(&self, _: FrameRequest) -> filmcraft_media::Result<Arc<filmcraft_frame::VideoFrame>> {
        Err(filmcraft_media::MediaError::Unsupported("test video codec".into()))
    }

    fn audio(&self, start: i64, frames: usize, sample_rate: u32) -> filmcraft_media::Result<filmcraft_frame::AudioBuffer> {
        self.inner.audio(start, frames, sample_rate)
    }
}

/// The demo's music on A2 transcribed with no words: known to hold no speech, so the cuts may take
/// it. Without a transcript nothing says it is silent, and Remove Pauses and Remove Filler Words keep
/// its time (see `audio_without_a_transcript_is_never_taken_for_silence`).
fn silent_music(s: &mut Session) {
    let music = s.active_sequence().unwrap().audio_tracks[1].items[0].item;
    s.execute("transcript.set", json!({"item": music.0, "transcript": {"language": "en", "words": []}})).unwrap();
}

/// [`session_with_untranscribed_music`] with [`silent_music`].
fn session_with(list: &[(&str, f64, f64)]) -> Session {
    let mut s = session_with_untranscribed_music(list);
    silent_music(&mut s);
    s
}

/// The demo project transcribed as single-speaker words `(text, start, end)` in seconds of the
/// first A1 clip's media. The music on A2 has no transcript.
fn session_with_untranscribed_music(list: &[(&str, f64, f64)]) -> Session {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    let a = &s.active_sequence().unwrap().audio_tracks[0].items[0];
    let (item, sin) = (a.item, a.source_in);
    let mut t = Transcript { language: "en".into(), ..Default::default() };
    for (text, a, b) in list {
        t.words.push(Word::new(*text, sin + Tick::from_seconds_f64(*a), sin + Tick::from_seconds_f64(*b)));
    }
    t.normalize();
    s.transcriber = Some(Arc::new(FixedTranscriber { transcript: crate::transcript::to_asr(t), id: "fixed".into() }));
    s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    s
}

/// Pauses of 1.8 s, 1.1 s, 0.6 s and 0.3 s.
const PAUSY: &[(&str, f64, f64)] = &[("one", 0.0, 0.3), ("two", 2.1, 2.4), ("three", 3.5, 3.8), ("four", 4.4, 4.7), ("five", 5.0, 5.3)];

fn removed_ticks(r: &serde_json::Value) -> i64 {
    r["ticks"].as_i64().unwrap()
}

#[test]
fn each_pause_preset_removes_something_and_they_are_ordered() {
    let mut s = session_with(PAUSY);
    let before = s.active_sequence().unwrap().duration();
    let mut got = Vec::new();
    for preset in ["gentle", "balanced", "aggressive"] {
        let r = s.execute("transcript.removePauses", json!({"preset": preset})).unwrap();
        assert!(r["removed"].as_u64().unwrap() > 0, "{preset} removes a pause: {r}");
        got.push((r["removed"].as_u64().unwrap(), removed_ticks(&r)));
        s.execute("edit.undo", json!({})).unwrap();
        assert_eq!(s.active_sequence().unwrap().duration(), before, "undo restores the sequence");
    }
    assert!(got[0].0 < got[1].0 && got[1].0 < got[2].0, "more pauses cut: {got:?}");
    assert!(got[0].1 < got[1].1 && got[1].1 < got[2].1, "more time cut: {got:?}");
}

#[test]
fn default_pause_parameters_are_the_balanced_preset_without_a_guard() {
    let mut s = session_with(PAUSY);
    let mut run = |p: serde_json::Value| {
        let r = s.execute("transcript.removePauses", p).unwrap();
        s.execute("edit.undo", json!({})).unwrap();
        r
    };
    let default = run(json!({}));
    assert_eq!(default, run(json!({"preset": "balanced"})));
    assert_eq!(default, run(json!({"minSeconds": 1.0, "keepSeconds": 0.15, "onsetGuardMs": 0})));
    assert_eq!(default, run(json!({"preset": null})));
}

#[test]
fn explicit_seconds_override_the_preset() {
    let mut s = session_with(PAUSY);
    let mut run = |p: serde_json::Value| {
        let r = s.execute("transcript.removePauses", p).unwrap();
        s.execute("edit.undo", json!({})).unwrap();
        r
    };
    let gentle = run(json!({"preset": "gentle"}));
    // gentle's 1.5 s threshold leaves the 1.1 s pause; an explicit minSeconds of 1.0 cuts it
    let lower = run(json!({"preset": "gentle", "minSeconds": 1.0}));
    assert!(lower["removed"].as_u64() > gentle["removed"].as_u64(), "{lower} vs {gentle}");
    // gentle keeps 0.3 s each side; an explicit keepSeconds of 0 cuts more of the same pause
    let tight = run(json!({"preset": "gentle", "keepSeconds": 0.0}));
    assert_eq!(tight["removed"], gentle["removed"]);
    assert!(removed_ticks(&tight) > removed_ticks(&gentle), "{tight} vs {gentle}");
    // and an explicit guard wins over the preference
    let guarded = run(json!({"preset": "gentle", "keepSeconds": 0.0, "onsetGuardMs": 200}));
    assert!(removed_ticks(&guarded) < removed_ticks(&tight), "{guarded} vs {tight}");
}

#[test]
fn malformed_removal_params_fail_before_any_change() {
    let mut s = session_with(PAUSY);
    let before = s.active_sequence().unwrap().clone();
    let words_before = words(&mut s);
    for bad in [
        json!({"preset": "extreme"}),
        json!({"preset": 3}),
        json!({"preset": null, "minSeconds": -1}),
        json!({"minSeconds": -1}),
        json!({"keepSeconds": "x"}),
        json!({"minSeconds": 1e30}),
        json!({"onsetGuardMs": "40"}),
        json!({"preset": "aggressive", "onsetGuardMs": [40]}),
    ] {
        assert!(s.execute("transcript.removePauses", bad.clone()).is_err(), "{bad}");
        assert_eq!(*s.active_sequence().unwrap(), before, "{bad} changed the sequence");
    }
    let many: Vec<String> = (0..201).map(|i| format!("w{i}")).collect();
    for bad in [json!("um"), json!(5), json!({}), json!(["um", 5]), json!([["um"]]), json!([null]), json!(["x".repeat(101)]), json!(many)] {
        let e = s.execute("transcript.removeFillers", json!({"fillers": bad})).unwrap_err().to_string();
        assert!(e.contains("fillers"), "{bad}: {e}");
        assert_eq!(*s.active_sequence().unwrap(), before);
    }
    assert!(s.execute("transcript.removeFillers", json!({"fillers": ["two"], "onsetGuardMs": "x"})).is_err());
    assert_eq!(*s.active_sequence().unwrap(), before);
    assert_eq!(words(&mut s), words_before);
    // a full-size list is accepted
    let ok: Vec<String> = (0..200).map(|i| format!("w{i}")).collect();
    assert_eq!(s.execute("transcript.removeFillers", json!({"fillers": ok})).unwrap()["removed"], 0);
}

#[test]
fn undoing_a_filler_removal_restores_the_words_and_the_sequence() {
    let (mut s, item, _) = session();
    s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    silent_music(&mut s);
    let before = s.active_sequence().unwrap().clone();
    let words_before = words(&mut s);
    let r = s.execute("transcript.removeFillers", json!({"onsetGuardMs": 40})).unwrap();
    assert_eq!(r["removed"], 1, "{r}");
    assert!(!words(&mut s).contains(&"um".to_string()));
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(*s.active_sequence().unwrap(), before);
    assert_eq!(words(&mut s), words_before);
}

#[test]
fn a_phrase_filler_from_the_preference_goes_through_remove_fillers() {
    let (mut s, item, _) = session();
    s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    silent_music(&mut s);
    // "Hello um" is contiguous (0.1 s apart); "world. Second" is a 1.2 s pause apart
    s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": "world second, hello um"})).unwrap();
    assert_eq!(s.execute("transcript.removeFillers", json!({})).unwrap()["removed"], 1);
    assert_eq!(words(&mut s), ["world.", "Second", "speaker", "here."]);
}

#[test]
fn filler_list_and_onset_guard_come_from_preferences() {
    let (mut s, item, _) = session();
    s.execute("transcript.generate", json!({"items": [item.0]})).unwrap();
    silent_music(&mut s);
    let get = |s: &mut Session, k: &str| s.execute("prefs.get", json!({"key": k})).unwrap();
    assert_eq!(get(&mut s, "mediaAnalysis.onsetGuardMs"), json!(0), "no guard out of the box");
    assert!(get(&mut s, "mediaAnalysis.fillerWords").as_str().unwrap().contains("um"));
    // hostile values are refused
    assert!(s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": 5})).is_err());
    assert!(s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": "x".repeat(5000)})).is_err());
    // a list without "um" removes nothing; a list with "hello" removes that word
    s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": "like, you know"})).unwrap();
    assert_eq!(s.execute("transcript.removeFillers", json!({})).unwrap()["removed"], 0);
    s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": " Hello , "})).unwrap();
    assert_eq!(s.execute("transcript.removeFillers", json!({})).unwrap()["removed"], 1);
    assert!(!words(&mut s).contains(&"Hello".to_string()));
    s.execute("edit.undo", json!({})).unwrap();
    // a blank list falls back to the built-in one; an explicit `fillers` param still wins
    s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": ""})).unwrap();
    assert_eq!(s.execute("transcript.removeFillers", json!({"fillers": ["world"]})).unwrap()["removed"], 1);
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.execute("transcript.removeFillers", json!({})).unwrap()["removed"], 1, "built-in um");
    s.execute("edit.undo", json!({})).unwrap();
    // the guard preference feeds the commands and an explicit param overrides it
    s.execute("prefs.set", json!({"key": "mediaAnalysis.onsetGuardMs", "value": 500})).unwrap();
    let ticks = |s: &mut Session, p: serde_json::Value| removed_ticks(&s.execute("transcript.removePauses", p).unwrap());
    let from_pref = ticks(&mut s, json!({"minSeconds": 1.0, "keepSeconds": 0.0}));
    s.execute("edit.undo", json!({})).unwrap();
    let explicit = ticks(&mut s, json!({"minSeconds": 1.0, "keepSeconds": 0.0, "onsetGuardMs": 0}));
    s.execute("edit.undo", json!({})).unwrap();
    assert!(explicit > from_pref, "the 500 ms preference keeps more air: {explicit} vs {from_pref}");
}

/// The demo project with a different recording on A1 and A2 at the same time, as two microphones
/// give, each transcribed as `(text, start, end)` in seconds from where both are heard.
fn two_mics(a1: &[(&str, f64, f64)], a2: &[(&str, f64, f64)]) -> Session {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    let q = s.active_sequence().unwrap();
    let (one, two) = (&q.audio_tracks[0].items[0], &q.audio_tracks[1].items[0]);
    let from = one.start.max(two.start);
    let until = one.end().min(two.end());
    assert_ne!(one.item, two.item, "two recordings");
    let clips = [(one.item, from - one.start + one.source_in, a1), (two.item, from - two.start + two.source_in, a2)];
    for (item, at, words) in clips {
        let tick = |x: f64| at + Tick::from_seconds_f64(x);
        assert!(words.iter().all(|w| from + Tick::from_seconds_f64(w.2) < until), "both clips are heard throughout");
        let words: Vec<_> = words.iter().map(|w| json!({"text": w.0, "start": tick(w.1).0, "end": tick(w.2).0})).collect();
        s.execute("transcript.set", json!({"item": item.0, "transcript": {"language": "en", "words": words}})).unwrap();
    }
    s
}

/// How much of each of A2's words is heard, over all its clips, in the recording's own time.
fn said_on_a2(s: &Session) -> Vec<(String, Tick)> {
    let clips = &s.active_sequence().unwrap().audio_tracks[1].items;
    let words = &s.project.transcripts[&clips[0].item].words;
    let heard = |w: &Word| {
        clips
            .iter()
            .map(|c| (w.end.min(c.source_in + Tick((c.duration.0 as f64 * c.speed).round() as i64)) - w.start.max(c.source_in)).max(Tick::ZERO))
            .fold(Tick::ZERO, |a, b| a + b)
    };
    words.iter().map(|w| (w.text.clone(), heard(w))).collect()
}

/// The sequence transcript shows one track's words at a time, but a cut takes every track: speech
/// it does not show is never cut into.
#[test]
fn removing_pauses_keeps_what_the_other_microphone_says() {
    let mut s = two_mics(&[("one", 0.0, 0.3), ("two", 4.0, 4.3)], &[("meanwhile", 1.7, 2.3)]);
    assert_eq!(words(&mut s), ["one", "two"], "the premise: the transcript shows only A1");
    let before = said_on_a2(&s);
    assert_eq!(before.len(), 1);
    let r = s.execute("transcript.removePauses", json!({})).unwrap();
    assert_eq!(said_on_a2(&s), before);
    assert_eq!(r["removed"], 2, "the silence on each side of it still goes: {r}");
}

#[test]
fn removing_fillers_keeps_what_the_other_microphone_says() {
    let a1 = [("so", 0.0, 0.3), ("um", 1.0, 1.6), ("then", 2.5, 2.8)];
    for (a2, removed) in [
        // over the end of the filler: only the part before it goes
        (("yes", 1.4, 2.0), 1),
        // over all of it: nothing can go
        (("exactly", 0.8, 2.0), 0),
    ] {
        let mut s = two_mics(&a1, &[a2]);
        let before = said_on_a2(&s);
        let r = s.execute("transcript.removeFillers", json!({})).unwrap();
        assert_eq!(said_on_a2(&s), before, "{a2:?}");
        assert_eq!(r["removed"], removed, "{a2:?}: {r}");
    }
    // the other microphone picking up the same filler is no reason to keep it
    let mut s = two_mics(&a1, &[("um", 1.02, 1.62)]);
    assert_eq!(s.execute("transcript.removeFillers", json!({})).unwrap()["removed"], 1);
    assert!(!words(&mut s).contains(&"um".to_string()));
}

#[test]
fn fillers_far_apart_are_separate_cuts() {
    let mut s = two_mics(&[("um", 0.5, 0.8), ("uh", 4.0, 4.3)], &[]);
    let r = s.execute("transcript.removeFillers", json!({})).unwrap();
    assert!(removed_ticks(&r) < Tick::from_seconds_f64(1.0).0, "only the two fillers go, not the time between them: {r}");
}

/// A clip can start or end inside a word. The transcript leaves the word out when less than half of
/// it is left, but that part is still heard.
#[test]
fn removing_pauses_keeps_the_parts_of_words_at_clip_edges() {
    let mut s = two_mics(&[("one", 0.0, 0.3), ("two", 4.0, 4.3)], &[("tail", 0.4, 1.2), ("onset", 2.9, 3.7)]);
    let sec = Tick::from_seconds_f64;
    s.edit_sequence("Trim", |q, _, _| {
        let c = &mut q.audio_tracks[1].items[0];
        (c.start, c.source_in, c.duration) = (c.start + sec(1.0), c.source_in + sec(1.0), sec(2.1));
        Ok(())
    })
    .unwrap();
    let before = said_on_a2(&s);
    assert!(before.iter().all(|w| w.1 > Tick::ZERO && w.1 < sec(0.4)), "the premise: less than half of each is left: {before:?}");
    let r = s.execute("transcript.removePauses", json!({})).unwrap();
    assert_eq!(said_on_a2(&s), before);
    assert_eq!(r["removed"], 1, "the silence between them still goes: {r}");
}

/// A filler cut on frame boundaries leaves a sliver of the filler, which is not speech to keep: the
/// pause around it still goes whole.
#[test]
fn a_sliver_of_a_removed_filler_does_not_split_its_pause() {
    let mut s = two_mics(&[("one", 0.0, 0.3), ("um", 1.03, 1.55), ("two", 2.6, 2.9)], &[]);
    assert_eq!(s.execute("transcript.removeFillers", json!({})).unwrap()["removed"], 1);
    assert_eq!(s.execute("transcript.removePauses", json!({})).unwrap()["removed"], 1);
    let w = crate::transcript::sequence_words(&s);
    assert_eq!(w.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["one", "two"]);
    assert!(w[1].start - w[0].end < Tick::from_seconds_f64(0.5), "{w:?}");
}

/// A phrase filler on a track the transcript hides is speech to keep, all of it or whatever part is
/// heard: only a filler that is a word of its own may go with the one shown.
#[test]
fn a_hidden_phrase_filler_is_never_cut_into() {
    let sec = Tick::from_seconds_f64;
    let you_know = [("you", 1.2, 1.5), ("know", 1.6, 1.9)];
    for (what, a2, length, speed) in [
        ("whole", you_know, None, 1.0),
        ("without its second word", you_know, Some(1.55), 1.0),
        ("only the start of its first word", you_know, Some(1.3), 1.0),
        ("slowed, so its words are far apart", [("you", 0.55, 0.75), ("know", 1.05, 1.3)], None, 0.5),
    ] {
        let mut s = two_mics(&[("so", 0.0, 0.3), ("um", 1.0, 1.6), ("then", 4.0, 4.3)], &a2);
        s.edit_sequence("Trim", |q, _, _| {
            let c = &mut q.audio_tracks[1].items[0];
            c.duration = length.map_or(c.duration, sec);
            c.speed = speed;
            Ok(())
        })
        .unwrap();
        s.execute("prefs.set", json!({"key": "mediaAnalysis.fillerWords", "value": "um, you know"})).unwrap();
        let before = said_on_a2(&s);
        assert!(before[0].1 > Tick::ZERO, "{what}: the premise");
        for command in ["transcript.removeFillers", "transcript.removePauses"] {
            let r = s.execute(command, json!({})).unwrap();
            assert_eq!(r["removed"].as_u64().map(|n| n > 0), Some(true), "{what}: {command} still cuts around it: {r}");
            assert_eq!(said_on_a2(&s), before, "{what}: {command}");
        }
    }
}

/// "you" and "know" are both under A1, but the word said between them is not: they are no "you know".
#[test]
fn a_phrase_filler_does_not_skip_a_word_the_other_track_shows() {
    let mut s = two_mics(&[("so", 0.0, 0.3), ("um", 0.6, 0.9), ("then", 2.5, 2.8)], &[("you", 0.7, 1.0), ("really", 1.05, 1.35), ("know", 1.4, 1.7)]);
    let sec = Tick::from_seconds_f64;
    s.edit_sequence("Leave a gap on A1", |q, ctx, _| {
        let items = &mut q.audio_tracks[0].items;
        let mut rest = items[0].clone();
        (rest.start, rest.source_in, rest.duration) = (rest.start + sec(1.4), rest.source_in + sec(1.4), rest.duration - sec(1.4));
        rest.link = None;
        rest.id = filmcraft_project::ClipId(*ctx.next_id);
        *ctx.next_id += 1;
        items[0].duration = sec(1.0);
        items.insert(1, rest);
        Ok(())
    })
    .unwrap();
    assert_eq!(words(&mut s), ["so", "um", "really", "then"], "the premise");
    let before = said_on_a2(&s);
    let r = s.execute("transcript.removeFillers", json!({"fillers": ["um", "you know"]})).unwrap();
    assert_eq!(said_on_a2(&s), before);
    assert_eq!(r["removed"], 1, "the part of the filler before it still goes: {r}");
}

/// Two speakers of one recording can share a name, as a renamed or imported transcript gives:
/// "you" from one and "know" from the other are not a "you know" to cut.
#[test]
fn a_phrase_filler_needs_one_speaker_not_one_name() {
    let mut s = two_mics(&[], &[]);
    let q = s.active_sequence().unwrap();
    let a1 = &q.audio_tracks[0].items[0];
    let (item, at) = (a1.item, a1.source_in);
    let tick = |x: f64| (at + Tick::from_seconds_f64(x)).0;
    for (speakers, removed) in [([0, 0], 1), ([0, 1], 0)] {
        let said = [("so", 0.0, 0.3, 0), ("you", 1.0, 1.3, speakers[0]), ("know", 1.4, 1.7, speakers[1]), ("then", 3.0, 3.3, 0)];
        let list: Vec<_> = said.iter().map(|w| json!({"text": w.0, "start": tick(w.1), "end": tick(w.2), "speaker": w.3})).collect();
        let transcript = json!({"language": "en", "speakers": [{"name": "Guest"}, {"name": "Guest"}], "words": list});
        s.execute("transcript.set", json!({"item": item.0, "transcript": transcript})).unwrap();
        let r = s.execute("transcript.removeFillers", json!({"fillers": ["you know"]})).unwrap();
        assert_eq!(r["removed"], removed, "speakers {speakers:?}: {r}");
        if removed == 0 {
            assert_eq!(words(&mut s), ["so", "you", "know", "then"]);
        } else {
            s.execute("edit.undo", json!({})).unwrap();
        }
    }
}

/// The other microphone says a word in the middle of a long filler: the filler goes on both sides of
/// it, and none of the word does.
#[test]
fn a_filler_goes_on_both_sides_of_a_word_the_other_microphone_says_inside_it() {
    for guard in [0, 40] {
        let mut s = two_mics(&[("so", 0.0, 0.3), ("um", 1.0, 2.6), ("then", 4.0, 4.3)], &[("yes", 1.7, 1.9)]);
        let before = said_on_a2(&s);
        let r = s.execute("transcript.removeFillers", json!({"onsetGuardMs": guard})).unwrap();
        assert_eq!(said_on_a2(&s), before, "guard {guard}");
        assert_eq!(r["removed"], 2, "guard {guard}: {r}");
        assert!(removed_ticks(&r) > Tick::from_seconds_f64(1.1).0, "guard {guard}: all of the filler but the word goes: {r}");
    }
}

/// How much of each word of A1's first clip is heard, over all A1 clips, in the recording's own time.
fn said_on_a1(s: &Session) -> Vec<(String, Tick)> {
    let clips = &s.active_sequence().unwrap().audio_tracks[0].items;
    let item = clips[0].item;
    let words = &s.project.transcripts[&item].words;
    let heard = |w: &Word| {
        clips
            .iter()
            .filter(|c| c.item == item)
            .map(|c| (w.end.min(c.source_in + Tick((c.duration.0 as f64 * c.speed).round() as i64)) - w.start.max(c.source_in)).max(Tick::ZERO))
            .fold(Tick::ZERO, |a, b| a + b)
    };
    words.iter().map(|w| (w.text.clone(), heard(w))).collect()
}

/// A2 holds the demo's music and has no transcript: nothing says it is silent, so neither command
/// cuts into it unless asked to, and both say so.
#[test]
fn audio_without_a_transcript_is_never_taken_for_silence() {
    let mut s = session_with_untranscribed_music(&[("one", 0.0, 0.3), ("um", 1.0, 1.4), ("two", 2.5, 2.8), ("three", 5.0, 5.3)]);
    let music = s.active_sequence().unwrap().audio_tracks[1].items[0].clone();
    assert!(!s.project.transcripts.contains_key(&music.item), "the premise: the music has no transcript");
    let before = s.active_sequence().unwrap().clone();
    for command in ["transcript.removePauses", "transcript.removeFillers"] {
        let r = s.execute(command, json!({})).unwrap();
        assert_eq!(r["removed"], 0, "{command}: {r}");
        assert_eq!(r["untranscribed"], json!({"clips": 1, "tracks": ["A2"], "kept": true}), "{command}");
        assert!(r["warnings"][0].as_str().is_some_and(|w| w.contains("A2")), "{command}: {r}");
        assert_eq!(s.active_sequence().unwrap(), &before, "{command}");
        // hostile values are refused before any change
        for bad in [json!(5), json!("silent"), json!(["cut"])] {
            assert!(s.execute(command, json!({"untranscribed": bad})).is_err(), "{command}: {bad}");
            assert_eq!(s.active_sequence().unwrap(), &before, "{command}");
        }
    }
    assert!(s.log.entries.iter().any(|e| e.level == crate::panels::Level::Warning && e.message.contains("A2")), "the Events panel tells it too");
    let words_before = said_on_a1(&s);
    // asked to cut through it, a lock on its track, or a transcript of it with no words: the cuts happen
    let lock = |s: &mut Session| {
        s.edit_sequence("Lock A2", |q, _, _| {
            q.audio_tracks[1].locked = true;
            Ok(())
        })
        .unwrap();
    };
    let ways: [(&str, fn(&mut Session), serde_json::Value); 3] =
        [("cut", |_| {}, json!({"untranscribed": "cut"})), ("locked", lock, json!({})), ("silent", silent_music, json!({}))];
    for (how, prepare, p) in ways {
        let mut s = session_with_untranscribed_music(&[("one", 0.0, 0.3), ("um", 1.0, 1.4), ("two", 2.5, 2.8), ("three", 5.0, 5.3)]);
        prepare(&mut s);
        for command in ["transcript.removePauses", "transcript.removeFillers"] {
            let r = s.execute(command, p.clone()).unwrap();
            assert!(r["removed"].as_u64().is_some_and(|n| n > 0), "{how}: {command}: {r}");
            assert_eq!(r["untranscribed"]["kept"], if how == "cut" { json!(false) } else { serde_json::Value::Null }, "{how}: {command}: {r}");
        }
        let kept: Vec<_> = said_on_a1(&s).into_iter().filter(|w| w.0 != "um").collect();
        assert_eq!(kept, words_before.iter().filter(|w| w.0 != "um").cloned().collect::<Vec<_>>(), "{how}: every word but the filler is heard whole");
    }
}
