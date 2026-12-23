//! Headless UI test for copying caption track styles and saving reusable presets.

use std::sync::mpsc::channel;

use crate::support::{Drive, build, builder, demo_session, driver, start};
use egui::accesskit::Toggled;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use filmcraft_ui_egui::FilmcraftApp;
use serde_json::json;

driver!(Driver);

impl Driver {
    fn demo(data: &std::path::Path) -> Self {
        let mut session = demo_session();
        // presets are saved in the app data directory; the test's own, removed with it
        session.caption_style_presets.set_dir(data);
        let (tx, rx) = channel();
        let app = FilmcraftApp::new(session, &egui::Context::default()).with_control(rx);
        start(Driver { harness: build(builder(), app), tx })
    }

    fn ids(&mut self, prefix: &str) -> Vec<String> {
        let v = self.ok("ui.elements", json!({"prefix": prefix}));
        v.as_array().unwrap().iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect()
    }

    fn size(&mut self, track: u64) -> f64 {
        let r = self.ok("engine.execute", json!({"command": "captions.list", "params": {}}));
        r["tracks"].as_array().unwrap().iter().find(|t| t["id"] == json!(track)).expect("track")["style"]["size"].as_f64().unwrap()
    }
}

#[test]
fn caption_style_menu_copies_and_saves_reusable_styles() {
    let data = tempfile::tempdir().expect("temp data dir");
    let mut d = Driver::demo(data.path());
    d.ok("ui.set", json!({"workspace": "Captions and Graphics"}));
    let track = d.ok("engine.execute", json!({"command": "captions.newTrack", "params": {"format": "Subtitle"}}))["track"].as_u64().unwrap();
    d.ok("engine.execute", json!({"command": "captions.setStyle", "params": {"track": track, "size": 42.0}}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.tab.Captions"}));
    d.frames(3);

    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    assert!(d.ids("text.captions.style.copy").iter().any(|id| id == "text.captions.style.copy"), "copy action appears in the style menu");
    d.ok("ui.click", json!({"id": "text.captions.style.copy"}));
    d.frames(2);
    d.ok("engine.execute", json!({"command": "captions.setStyle", "params": {"track": track, "size": 18.0}}));
    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.paste"}));
    d.frames(3);
    assert_eq!(d.size(track), 42.0, "paste restores the copied style");

    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.preset.openSave"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.preset.name"}));
    d.ok("ui.type", json!({"text": "Broadcast Blue"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.preset.ok"}));
    d.frames(3);
    d.ok("engine.execute", json!({"command": "captions.setStyle", "params": {"track": track, "size": 22.0}}));
    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.preset.0.apply"}));
    d.frames(3);
    assert_eq!(d.size(track), 42.0, "saved style can be applied again");
}

/// The Save Caption Style Preset form belongs to its project: opening another project closes it unsaved.
#[test]
fn the_preset_form_closes_when_another_project_opens() {
    let data = tempfile::tempdir().expect("temp data dir");
    let mut d = Driver::demo(data.path());
    d.ok("ui.set", json!({"workspace": "Captions and Graphics"}));
    d.ok("engine.execute", json!({"command": "captions.newTrack", "params": {"format": "Subtitle"}}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.tab.Captions"}));
    d.frames(3);
    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.preset.openSave"}));
    d.frames(2);
    assert!(!d.ids("text.captions.style.preset.ok").is_empty(), "the form is open");
    d.app().session.execute("file.openDemoProject", json!({"force": true})).expect("another project");
    d.frames(3);
    assert!(d.ids("text.captions.style.preset.ok").is_empty(), "the form closed with its project");
    assert!(d.app().session.caption_style_presets.all().is_empty(), "nothing was saved");
}

/// The Style menu's Word Animation and 9:16 Safe Area submenus set the track style, and the Word by word check box
/// turns the highlight on, showing its colour button only while it is on.
#[test]
fn caption_style_menu_sets_word_animation_safe_area_and_word_by_word() {
    let data = tempfile::tempdir().expect("temp data dir");
    let mut d = Driver::demo(data.path());
    d.ok("ui.set", json!({"workspace": "Captions and Graphics"}));
    let track = d.ok("engine.execute", json!({"command": "captions.newTrack", "params": {"format": "Subtitle"}}))["track"].as_u64().unwrap();
    d.ok("engine.execute", json!({"command": "captions.add", "params": {"track": track, "text": "Hello", "seconds": 1.0}}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.tab.Captions"}));
    d.frames(3);
    let style = |d: &mut Driver| {
        let r = d.ok("engine.execute", json!({"command": "captions.list", "params": {}}));
        r["tracks"].as_array().unwrap().iter().find(|t| t["id"] == json!(track)).expect("track")["style"].clone()
    };
    assert!(d.ids("text.captions.style.highlightColor").is_empty(), "no highlight colour while Word by word is off");
    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.animation"}));
    d.frames(3);
    assert_eq!(d.ids("text.captions.style.animation.option.").len(), 4);
    d.ok("ui.click", json!({"id": "text.captions.style.animation.option.karaoke"}));
    d.frames(3);
    assert_eq!(style(&mut d)["animation"], json!("karaoke"));
    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.safeArea"}));
    d.frames(3);
    d.ok("ui.click", json!({"id": "text.captions.style.safeArea.bottom"}));
    d.frames(3);
    let st = style(&mut d);
    assert_eq!(st["anchor"], json!("bottom"));
    assert!((st["margin"].as_f64().unwrap() - 0.22).abs() < 1e-6, "{st}");
    // Word by word replaces the preset animation with the highlight
    d.ok("ui.click", json!({"id": "text.captions.style.highlight"}));
    d.frames(3);
    let st = style(&mut d);
    assert_eq!((st["highlight"].clone(), st["animation"].clone()), (json!("#ffc800ff"), json!("none")), "{st}");
    assert_eq!(d.ids("text.captions.style.highlightColor").first().map(String::as_str), Some("text.captions.style.highlightColor"));
    // Static is not checked while the highlight animates the words, and picking it stops the highlight
    let static_checked = |d: &mut Driver| {
        d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
        d.frames(2);
        d.ok("ui.click", json!({"id": "text.captions.style.animation"}));
        d.frames(3);
        d.harness.get_by_label("Static").accesskit_node().toggled().expect("a checkable row")
    };
    assert_eq!(static_checked(&mut d), Toggled::False, "Word by word is on");
    // the control channel reads the same state: the chosen Word Animation option is the one checked
    let checked = |d: &mut Driver| -> Vec<(String, serde_json::Value)> {
        let v = d.ok("ui.elements", json!({"prefix": "text.captions.style.animation.option."}));
        v.as_array().unwrap().iter().map(|e| (e["id"].as_str().unwrap_or_default().to_string(), e["checked"].clone())).collect()
    };
    let rows = checked(&mut d);
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|(_, c)| *c == json!(false)), "no option is chosen while Word by word is on: {rows:?}");
    d.ok("ui.click", json!({"id": "text.captions.style.animation.option.karaoke"}));
    d.frames(3);
    d.ok("ui.click", json!({"id": "text.captions.style.menu"}));
    d.frames(2);
    d.ok("ui.click", json!({"id": "text.captions.style.animation"}));
    d.frames(3);
    let rows = checked(&mut d);
    let on: Vec<&str> = rows.iter().filter(|(_, c)| *c == json!(true)).map(|(id, _)| id.as_str()).collect();
    assert_eq!(on, ["text.captions.style.animation.option.karaoke"], "{rows:?}");
    d.ok("ui.click", json!({"id": "text.captions.style.animation.option.none"}));
    d.frames(3);
    let st = style(&mut d);
    assert_eq!((st["highlight"].clone(), st["animation"].clone()), (json!(null), json!("none")), "{st}");
    assert!(d.ids("text.captions.style.highlightColor").is_empty(), "Word by word is off again");
    assert_eq!(static_checked(&mut d), Toggled::True);
}
