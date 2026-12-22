//! Clip ▸ AI ▸ Generative Extend from the menu asks first (a paid online service; here only the
//! scripted fake helper, through the fake-only switch): the dialog says what is sent, to whom and
//! the estimated cost, and its accessibility tree names every control; Cancel and Escape send
//! nothing; Generate (also by keyboard) runs the command with `confirm: true`; "Don't ask again
//! for this project" is kept in this computer's preferences, never in the project, so a project
//! file that carries the old project setting still asks.

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::Duration;

use crate::support::{Drive, build, builder, driver, start};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use filmcraft_engine::Session;
use filmcraft_sidecar::fake::{FakeHelper, ResultMode, Script};
use filmcraft_ui_egui::FilmcraftApp;
use serde_json::{Value, json};

driver! {
    Driver;
    const CLICK_SETTLE: usize = 3;
}

impl Driver {
    fn with(s: Session) -> Self {
        let (tx, rx) = channel();
        let app = FilmcraftApp::new(s, &egui::Context::default()).with_control(rx);
        let harness = build(builder(), app);
        start(Driver { harness, tx })
    }

    fn dialog_open(&mut self) -> bool {
        self.ok("ui.inspect", json!({}))["dialogs"].as_array().is_some_and(|d| d.iter().any(|d| d["key"] == "generativeExtend"))
    }

    fn fields(&mut self) -> Value {
        let dialogs = self.ok("ui.inspect", json!({}));
        dialogs["dialogs"].as_array().unwrap().iter().find(|d| d["key"] == "generativeExtend").expect("the dialog is open")["fields"].clone()
    }

    fn press(&mut self, key: egui::Key) {
        for pressed in [true, false] {
            self.harness.event(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE });
            self.harness.step();
        }
        self.frames(2);
    }

    /// Every node's label and value in the accessibility tree.
    fn texts(&mut self) -> Vec<String> {
        let nodes = self.harness.query_all(egui_kittest::kittest::By::new());
        nodes.flat_map(|n| [n.accesskit_node().label(), n.accesskit_node().value()]).flatten().collect()
    }

    /// The label of the node with keyboard focus.
    fn focused(&mut self) -> Option<String> {
        self.harness.query_all(egui_kittest::kittest::By::new().predicate(|n| n.is_focused())).find_map(|n| n.accesskit_node().label())
    }
}

/// A sequence of colour bars with its video clip selected, connected to a scripted helper whose
/// jobs fail at once (nothing is generated; the tests are about what is asked for); the
/// preferences of this test only.
fn session(tag: &str) -> (Session, FakeHelper, PathBuf) {
    let dir = std::env::temp_dir().join(format!("fc-extend-ui-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::default();
    s.prefs_path = Some(dir.join("preferences.json"));
    let id = s.execute("file.newBarsAndTone", json!({"seconds": 2})).unwrap()["item"].as_u64().unwrap();
    s.execute("file.newSequenceFromClip", json!({"items": [id]})).unwrap();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.state.selection = vec![clip];
    s.ai.cache_root = Some(dir.join("cache"));
    s.ai.media_root = Some(dir.join("media"));
    let helper = FakeHelper::start(Script {
        features: vec!["generativeExtend".into()],
        result: ResultMode::Fail("the scripted helper makes no video".into()),
        ..Default::default()
    })
    .unwrap();
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    filmcraft_engine::ai::extend::use_fake_service(&mut s, helper.port()).unwrap();
    (s, helper, dir)
}

fn wait_started(d: &mut Driver, helper: &FakeHelper, n: usize) {
    let t0 = std::time::Instant::now();
    while helper.started().len() < n {
        assert!(t0.elapsed() < Duration::from_secs(20), "the helper got {} jobs, not {n}", helper.started().len());
        d.frames(1);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Let the job the helper failed finish, so the next request starts cleanly.
fn settle(d: &mut Driver) {
    for _ in 0..100 {
        d.frames(1);
        if d.app().session.ai.jobs.is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_menu_asks_first_with_the_cost_and_generate_confirms() {
    let (s, helper, _dir) = session("confirm");
    let mut d = Driver::with(s);
    let menus = d.ok("ui.menu.list", json!({}));
    let entry = menus.as_array().unwrap().iter().find(|m| m["id"] == "ai.generativeExtend").cloned().expect("in the menus");
    assert_eq!((entry["path"].clone(), entry["label"].clone()), (json!(["Clip", "AI"]), json!("Generative Extend…")));
    // the menu opens the dialog; nothing is sent yet
    d.menu("ai.generativeExtend");
    assert!(d.dialog_open());
    let fields = d.fields();
    assert_eq!((fields["seconds"].as_f64(), fields["side"].as_str(), fields["dontAskAgain"].as_bool()), (Some(3.0), Some("end"), Some(false)), "{fields}");
    // the accessibility tree: what is sent and to whom, the cost, and every control by its label
    let texts = d.texts();
    assert!(texts.iter().any(|t| t.contains("one frame of the clip") && t.contains("online video service")), "{texts:?}");
    assert!(texts.iter().any(|t| t.starts_with("Estimated cost: about") && t.contains("USD") && t.contains("billed")), "{texts:?}");
    d.harness.get_by_role_and_label(Role::Button, "Generate");
    d.harness.get_by_role_and_label(Role::Button, "Cancel");
    d.harness.get_by_role_and_label(Role::CheckBox, "Don't ask again for this project");
    d.harness.get_by_role_and_label(Role::RadioButton, "After the clip");
    d.harness.get_by_role_and_label(Role::RadioButton, "Before the clip");
    // the cost follows the length
    let cost = |d: &mut Driver| d.texts().into_iter().find(|t| t.starts_with("Estimated cost"));
    let three = cost(&mut d);
    d.ok("ui.dialog.set", json!({"dialog": "top", "field": "seconds", "value": 10.0}));
    d.frames(3);
    assert_ne!(cost(&mut d), three, "ten seconds cost more than three");
    assert!(helper.started().is_empty());
    // Cancel: closed, nothing sent
    d.ok("ui.dialog.cancel", json!({"dialog": "top"}));
    d.frames(3);
    assert!(!d.dialog_open());
    assert!(helper.started().is_empty());
    // again, start side, then Generate: the command runs with confirm: true
    d.menu("ai.generativeExtend");
    d.ok("ui.dialog.set", json!({"dialog": "top", "field": "side", "value": "start"}));
    d.frames(2);
    d.harness.get_by_role_and_label(Role::Button, "Generate").click();
    d.frames(3);
    wait_started(&mut d, &helper, 1);
    let req = &helper.started()[0];
    assert_eq!(req.kind, "generativeExtend");
    assert_eq!((req.params["side"].as_str(), req.params["seconds"].as_f64()), (Some("start"), Some(3.0)));
    assert!(req.inputs.len() == 1 && req.inputs[0].ends_with("frame.png"), "the frame was made: {:?}", req.inputs);
    assert!(!d.dialog_open(), "the dialog closed");
    assert!(!filmcraft_engine::ai::extend::no_confirm(&d.app().session));
}

#[test]
fn the_dialog_works_by_keyboard() {
    let (s, helper, _dir) = session("keys");
    let mut d = Driver::with(s);
    // Escape closes it and sends nothing
    d.menu("ai.generativeExtend");
    assert!(d.dialog_open());
    d.press(egui::Key::Escape);
    assert!(!d.dialog_open(), "Escape cancels");
    assert!(helper.started().is_empty());
    // Tab moves egui's focus through the controls and reaches Generate; Enter presses it
    d.menu("ai.generativeExtend");
    let mut seen = Vec::new();
    for _ in 0..20 {
        d.press(egui::Key::Tab);
        let f = d.focused();
        if f.as_deref() == Some("Generate") {
            break;
        }
        seen.push(f);
    }
    assert_eq!(d.focused().as_deref(), Some("Generate"), "Tab reached Generate through {seen:?}");
    assert!(seen.iter().flatten().any(|l| l.starts_with("Seconds")), "the length is reached by keyboard: {seen:?}");
    assert!(seen.iter().flatten().any(|l| l.starts_with("Don't ask again")), "the choice is reached by keyboard: {seen:?}");
    assert!(helper.started().is_empty(), "moving the focus sends nothing");
    d.press(egui::Key::Enter);
    wait_started(&mut d, &helper, 1);
    assert!(!d.dialog_open());
}

#[test]
fn dont_ask_again_is_kept_on_this_computer_not_in_the_project() {
    let (s, helper, dir) = session("dont-ask");
    let mut d = Driver::with(s);
    d.menu("ai.generativeExtend");
    d.ok("ui.dialog.set", json!({"dialog": "top", "field": "dontAskAgain", "value": true}));
    d.frames(2);
    d.ok("ui.dialog.confirm", json!({"dialog": "top"}));
    d.frames(3);
    wait_started(&mut d, &helper, 1);
    assert!(filmcraft_engine::ai::extend::no_confirm(&d.app().session));
    let prefs = std::fs::read_to_string(dir.join("preferences.json")).unwrap();
    assert!(prefs.contains("generativeExtendNoConfirm"), "kept in this computer's preferences: {prefs}");
    let project = serde_json::to_string(&*d.app().session.project).unwrap();
    assert!(!project.contains("NoConfirm") && !project.contains("no_confirm"), "not in the project");
    // the job failed in the helper; the next menu click runs at once, without the dialog
    settle(&mut d);
    d.menu("ai.generativeExtend");
    assert!(!d.dialog_open());
    wait_started(&mut d, &helper, 2);
    settle(&mut d);
    // a project file that carries the old project setting asks again
    let path = dir.join("theirs.fcproj");
    d.exec("file.saveAs", json!({"path": path.to_string_lossy()}));
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["project"]["settings"]["generative_extend_no_confirm"] = json!(true);
    file["project"]["id"] = json!("00000000-0000-4000-8000-000000000001");
    std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
    d.exec("file.open", json!({"path": path.to_string_lossy(), "force": true}));
    let clip = d.app().session.active_sequence().map(|q| q.video_tracks[0].items[0].id);
    d.app().session.state.selection = clip.into_iter().collect();
    d.menu("ai.generativeExtend");
    assert!(d.dialog_open(), "the project file cannot skip the dialog");
    assert_eq!(helper.started().len(), 2);
}
