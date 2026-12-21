//! The fork's project id (`Project::id`, docs/project-files.md "Fork fields") in every build, with
//! or without the `sidecar` feature: an id read from a file is kept through edits, undo, save and
//! reopen, and never marks the project changed; a project made from a template starts without one.

use serde_json::json;

use crate::Session;

const ID: &str = "0b8e7d2c-5f1a-4c3e-9d6b-2a7f8e1c4b90";

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("filmcraft-project-id-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_project_id_from_the_file_is_kept_through_edits_undo_and_save() {
    let d = dir("keep");
    let path = d.join("with-id.fcproj");
    let mut p = filmcraft_project::Project::new("With id");
    p.id = ID.into();
    std::fs::write(&path, filmcraft_format::encode(&p, true)).unwrap();
    let mut s = Session::default();
    s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_eq!(s.project.id, ID);
    assert!(!s.is_dirty(), "reading the id changes nothing");
    s.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.project.id, ID);
    s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(s.project.id, ID);
    s.execute("file.save", json!({})).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["project"]["id"], ID, "saved under the same key");
    s.execute("file.newProject", json!({"name": "Other", "force": true})).unwrap();
    s.execute("file.open", json!({"path": path.to_string_lossy(), "force": true})).unwrap();
    assert_eq!(s.project.id, ID);
    let _ = std::fs::remove_dir_all(&d);
}

/// A project made from a template is a new project: it does not share the template's AI cache.
#[test]
fn a_project_from_a_template_starts_without_an_id() {
    let d = dir("template");
    let template = d.join("Look.fcproj");
    let mut p = filmcraft_project::Project::new("Look");
    p.id = ID.into();
    std::fs::write(&template, filmcraft_format::encode(&p, true)).unwrap();
    let mut s = Session::default();
    s.execute("file.newProjectFromTemplate", json!({"template": template.to_string_lossy(), "name": "New", "force": true})).unwrap();
    assert!(s.project.id.is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

/// Every way of installing another project moves the project generation (background results of
/// the old project are not applied to the new one), the same file opened again included.
#[test]
fn installing_a_project_moves_the_generation() {
    let d = dir("generation");
    let path = d.join("p.fcproj");
    std::fs::write(&path, filmcraft_format::encode(&filmcraft_project::Project::new("P"), true)).unwrap();
    let mut s = Session::default();
    for (cmd, params) in [
        ("file.newProject", json!({"name": "A", "force": true})),
        ("file.open", json!({"path": path.to_string_lossy(), "force": true})),
        ("file.open", json!({"path": path.to_string_lossy(), "force": true})),
        ("file.openDemoProject", json!({"force": true})),
        ("file.closeProject", json!({"force": true})),
        ("file.newProjectFromTemplate", json!({"template": path.to_string_lossy(), "force": true})),
    ] {
        let before = s.project_generation;
        s.execute(cmd, params).unwrap();
        assert_ne!(s.project_generation, before, "{cmd}");
    }
    // an edit or an undo is the same project
    let before = s.project_generation;
    s.execute("file.newSequence", json!({"name": "Seq"})).unwrap();
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.project_generation, before);
    let _ = std::fs::remove_dir_all(&d);
}

/// Without the `sidecar` feature there are no `ai.*` commands (ADR 0003).
#[cfg(not(feature = "sidecar"))]
#[test]
fn no_ai_commands_without_the_sidecar_feature() {
    assert!(crate::command_specs().iter().all(|c| !c.id.starts_with("ai.")));
}
