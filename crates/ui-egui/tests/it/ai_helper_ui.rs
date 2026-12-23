//! The AI helper connection in the window (feature `sidecar`, ADR 0003): the AI menu entries are
//! Connect AI Helper and the features ported so far, each where fork main had it (Clip ▸ AI,
//! Sequence ▸ AI) and disabled while no helper offers it, and with the desktop app's background
//! mode a silent helper never holds the UI thread.

use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use crate::support::{Drive, build, builder, demo_session, driver, start};
use filmcraft_sidecar::fake::{FakeHelper, Malformed, Script};
use filmcraft_ui_egui::FilmcraftApp;
use serde_json::{Value, json};

driver! {
    Driver;
    const CLICK_SETTLE: usize = 3;
}

impl Driver {
    /// The window over the demo project, set up as the desktop app sets it up: background mode on
    /// before the first handshake, with a helper on `port`.
    fn new(port: u16) -> Self {
        let mut s = demo_session();
        s.ai.port = port;
        s.ai.token = Some("test".into());
        s.ai.limits.io_timeout = Duration::from_secs(2);
        filmcraft_engine::ai::start_in_background(&mut s).unwrap();
        let (tx, rx) = channel();
        let app = FilmcraftApp::new(s, &egui::Context::default()).with_control(rx);
        let harness = build(builder(), app);
        start(Driver { harness, tx })
    }
}

#[test]
fn the_ai_menu_entries_are_the_ported_ones_and_connect_never_blocks() {
    let silent = FakeHelper::start(Script { malformed: Malformed::Silent, ..Default::default() }).unwrap();
    let mut d = Driver::new(silent.port());
    let menus = d.ok("ui.menu.list", json!({}));
    let ai: Vec<&Value> = menus.as_array().unwrap().iter().filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with("ai."))).collect();
    let rows: Vec<(&str, Value, &str)> = ai.iter().map(|m| (m["id"].as_str().unwrap_or(""), m["path"].clone(), m["label"].as_str().unwrap_or(""))).collect();
    assert_eq!(
        rows,
        [
            ("ai.connect", json!(["Clip", "AI"]), "Connect AI Helper"),
            ("ai.enhanceSpeech", json!(["Clip", "AI"]), "Enhance Speech…"),
            ("ai.stems", json!(["Clip", "AI"]), "Extract Stems…"),
            ("ai.upscale", json!(["Clip", "AI"]), "High-Quality Upscale (not AI-enhanced)…"),
            ("ai.interpolate", json!(["Clip", "AI"]), "Interpolate Frames…"),
            ("ai.reframe", json!(["Clip", "AI"]), "Auto Reframe (Tracked)…"),
            ("ai.generativeExtend", json!(["Clip", "AI"]), "Generative Extend…"),
            ("ai.beatGrid", json!(["Sequence", "AI"]), "Add Beat Markers"),
            ("ai.musicFit", json!(["Sequence", "AI"]), "Fit Music to Length…"),
        ],
        "{ai:?}"
    );
    // the helper never answered: the features are there, disabled
    for m in ai.iter().filter(|m| m["id"] != "ai.connect") {
        assert_eq!(m["enabled"], false, "{m}");
    }
    assert_eq!(ai[0]["enabled"], true);
    // a helper that never answers: the menu command returns at once and the handshake runs on
    // a worker, so the window keeps drawing
    let t0 = Instant::now();
    let r = d.ok("ui.menu.invoke", json!({"id": "ai.connect", "params": {"port": silent.port()}}));
    d.frames(3);
    assert!(t0.elapsed() < Duration::from_secs(1), "Connect AI Helper held the UI for {:?}: {r}", t0.elapsed());
    assert!(d.app().session.ai.probe.is_some() || d.app().session.ai.hello.is_some());
}
