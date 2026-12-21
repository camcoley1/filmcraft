//! `file.import` and the Media Browser on Final Cut folder documents: `.fcpxmld` bundles and
//! `.fcpbundle` libraries. The documents are written here, after Apple's published FCPXML and
//! bundle layout (a bundle folder holding `Info.fcpxml`); no third-party file is used.

use filmcraft_project::{BinId, ItemId, ItemKind, MediaRef};
use serde_json::{Value, json};

use crate::Session;
use crate::media_test_util::{make_movie, tmp_dir};

/// A one-clip FCPXML document whose clip uses `src` (relative to the document unless absolute).
fn fcpxml(src: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE fcpxml>
<fcpxml version="1.10">
  <resources>
    <format id="r1" frameDuration="1/24s" width="160" height="90"/>
    <asset id="r2" name="Boats" start="0s" duration="1s" hasVideo="1" format="r1">
      <media-rep kind="original-media" src="{src}"/>
    </asset>
  </resources>
  <library>
    <event name="Day 1">
      <project name="Harbour">
        <sequence format="r1" tcStart="0s" tcFormat="NDF" audioRate="48k">
          <spine>
            <asset-clip ref="r2" name="Boats" offset="0s" start="0s" duration="12/24s"/>
          </spine>
        </sequence>
      </project>
    </event>
  </library>
</fcpxml>
"#
    )
}

/// A bundle `name` in `dir` whose `Info.fcpxml` uses `src`. Returns its path.
fn bundle(dir: &std::path::Path, name: &str, src: &str) -> std::path::PathBuf {
    let b = dir.join(name);
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(b.join("Info.fcpxml"), fcpxml(src)).unwrap();
    b
}

fn text(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

fn new_bin(s: &mut Session, name: &str) -> BinId {
    BinId(s.execute("file.newBin", json!({"name": name})).unwrap()["bin"].as_u64().unwrap())
}

/// Whether `id` is in `bin` or one of its sub-bins.
fn within(s: &Session, bin: BinId, id: ItemId) -> bool {
    let mut all = Vec::new();
    if let Some(b) = s.project.root.find_bin(bin) {
        b.all_items(&mut all);
    }
    all.contains(&id)
}

fn added(s: &Session, before: &[ItemId]) -> Vec<ItemId> {
    s.project.items.keys().copied().filter(|i| !before.contains(i)).collect()
}

fn media_paths(s: &Session) -> Vec<String> {
    s.project
        .items
        .values()
        .filter_map(|i| match &i.kind {
            ItemKind::Media(m) => match &m.media {
                MediaRef::File { path } => Some(path.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn reports(r: &Value) -> Vec<String> {
    r["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|d| d["report"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn linked(r: &Value) -> u64 {
    r["documents"].as_array().into_iter().flatten().filter_map(|d| d["linkedMedia"].as_u64()).sum()
}

#[test]
fn a_bundle_imports_into_the_bin_with_media_resolved_against_it_as_one_undo_step() {
    let d = tmp_dir("fcpxmld-bin");
    let b = bundle(&d, "Cut.fcpxmld", "media/boats.mov");
    std::fs::create_dir_all(b.join("media")).unwrap();
    make_movie(&b.join("media/boats.mov"), filmcraft_media::DemoScene::Aurora, 160, 90, 24);
    let mut s = Session::default();
    let bin = new_bin(&mut s, "Cuts");
    let (before_items, before, undo) = (s.project.items.keys().copied().collect::<Vec<_>>(), s.project.clone(), s.history.undo.len());
    let r = s.execute("file.import", json!({"paths": [text(&b)], "bin": bin.0})).unwrap();
    assert_eq!(r["sequences"].as_array().map(Vec::len), Some(1), "{r}");
    assert_eq!(linked(&r), 1, "{r}");
    assert!(media_paths(&s).iter().any(|p| std::path::Path::new(p).starts_with(&b)), "media resolve inside the bundle: {:?}", media_paths(&s));
    let new = added(&s, &before_items);
    assert!(new.len() >= 2, "{new:?}");
    assert!(new.iter().all(|id| within(&s, bin, *id)), "every imported item is in the chosen bin");
    assert_eq!(s.history.undo.len(), undo + 1);
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(*s.project, *before);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn info_fcpxml_chosen_inside_a_bundle_imports_the_bundle() {
    // file pickers that cannot choose a folder reach the document inside it
    let d = tmp_dir("fcpxmld-info");
    let b = bundle(&d, "Cut.fcpxmld", "media/boats.mov");
    let mut s = Session::default();
    let r = s.execute("file.import", json!({"paths": [text(&b.join("Info.fcpxml"))]})).unwrap();
    assert_eq!(r["sequences"].as_array().map(Vec::len), Some(1), "{r}");
    assert_eq!(r["documents"][0]["bundle"], json!(true), "{r}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_bundle_without_info_fcpxml_is_an_error() {
    let d = tmp_dir("fcpxmld-empty");
    let b = d.join("Empty.fcpxmld");
    std::fs::create_dir_all(&b).unwrap();
    let mut s = Session::default();
    let e = s.execute("file.import", json!({"paths": [text(&b)]})).unwrap_err().to_string();
    assert!(e.contains("Info.fcpxml"), "{e}");
    let _ = std::fs::remove_dir_all(&d);
}

/// The filesystem, recording every whole-file read.
struct Recording(std::sync::Mutex<Vec<String>>);
impl crate::Services for Recording {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        self.0.lock().unwrap().push(path.to_string());
        crate::FsServices.read_file(path)
    }
    fn read_file_bounded(&self, path: &str, max: u64) -> std::io::Result<Vec<u8>> {
        crate::FsServices.read_file_bounded(path, max)
    }
    fn write_file(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file(path, data)
    }
    fn list_entries(&self, dir: &str) -> Option<std::io::Result<Vec<crate::media_browser::DirEntry>>> {
        crate::FsServices.list_entries(dir)
    }
    fn list_entries_capped(&self, dir: &str, max: usize) -> std::io::Result<(Vec<crate::media_browser::DirEntry>, bool)> {
        crate::FsServices.list_entries_capped(dir, max)
    }
    fn canonical_path(&self, path: &str) -> std::io::Result<String> {
        crate::FsServices.canonical_path(path)
    }
}

#[test]
fn an_oversized_info_fcpxml_is_refused_without_being_read_whole() {
    let d = tmp_dir("fcpxmld-big");
    let b = d.join("Big.fcpxmld");
    std::fs::create_dir_all(&b).unwrap();
    std::fs::File::create(b.join("Info.fcpxml")).unwrap().set_len(300 * 1024 * 1024).unwrap();
    let rec = std::sync::Arc::new(Recording(Default::default()));
    let mut s = Session::new(rec.clone());
    let e = s.execute("file.import", json!({"paths": [text(&b)]})).unwrap_err().to_string();
    assert!(e.contains("limit"), "{e}");
    assert!(rec.0.lock().unwrap().is_empty(), "read whole: {:?}", rec.0.lock().unwrap());
    let _ = std::fs::remove_dir_all(&d);
}

/// A host that can list folders but cannot resolve links.
struct NoLinks;
impl crate::Services for NoLinks {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        crate::FsServices.read_file(path)
    }
    fn write_file(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file(path, data)
    }
    fn list_entries(&self, dir: &str) -> Option<std::io::Result<Vec<crate::media_browser::DirEntry>>> {
        crate::FsServices.list_entries(dir)
    }
}

#[test]
fn a_host_that_cannot_resolve_links_refuses_bundles_with_a_reason() {
    let d = tmp_dir("fcpxmld-nolinks");
    let b = bundle(&d, "Cut.fcpxmld", "media/boats.mov");
    let mut s = Session::new(std::sync::Arc::new(NoLinks));
    let e = s.execute("file.import", json!({"paths": [text(&b)]})).unwrap_err().to_string();
    assert!(e.contains("cannot"), "{e}");
    assert!(s.project.items.values().all(|i| i.as_sequence().is_none()));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_library_without_exported_documents_says_how_to_export() {
    let d = tmp_dir("fcpbundle-empty");
    let lib = d.join("Lib.fcpbundle");
    std::fs::create_dir_all(lib.join("Event/Original Media")).unwrap();
    std::fs::write(lib.join("Event/CurrentVersion.fcpevent"), b"SQLite format 3\0").unwrap();
    let mut s = Session::default();
    let e = s.execute("file.import", json!({"paths": [text(&lib)]})).unwrap_err().to_string();
    assert!(e.contains("Export XML"), "{e}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_library_with_good_and_bad_documents_imports_the_good_ones_into_the_bin_as_one_step() {
    let d = tmp_dir("fcpbundle-mixed");
    let lib = d.join("Lib.fcpbundle");
    let exports = lib.join("Exports");
    std::fs::create_dir_all(&exports).unwrap();
    bundle(&exports, "A.fcpxmld", "media/a.mov");
    bundle(&exports, "B.fcpxmld", "media/b.mov");
    std::fs::create_dir_all(exports.join("Empty.fcpxmld")).unwrap();
    std::fs::write(exports.join("broken.fcpxml"), b"<fcpxml version=").unwrap();
    let mut s = Session::default();
    let bin = new_bin(&mut s, "Library");
    let (before_items, before, undo) = (s.project.items.keys().copied().collect::<Vec<_>>(), s.project.clone(), s.history.undo.len());
    let r = s.execute("file.import", json!({"paths": [text(&lib)], "bin": bin.0})).unwrap();
    assert_eq!(r["sequences"].as_array().map(Vec::len), Some(2), "{r}");
    let notes = reports(&r);
    assert!(notes.iter().any(|n| n.contains("Empty.fcpxmld")), "{notes:?}");
    assert!(notes.iter().any(|n| n.contains("broken.fcpxml")), "{notes:?}");
    let new = added(&s, &before_items);
    assert!(new.iter().all(|id| within(&s, bin, *id)), "every imported item is in the chosen bin");
    assert_eq!(s.history.undo.len(), undo + 1, "the whole library is one undo step");
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(*s.project, *before);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_library_whose_documents_hold_only_media_still_imports_them() {
    let d = tmp_dir("fcpbundle-assets");
    let lib = d.join("Lib.fcpbundle");
    std::fs::create_dir_all(&lib).unwrap();
    // an event's clips, no project: media come in without a sequence
    let doc = fcpxml("clip.mov");
    let start = doc.find("<project").unwrap();
    let end = doc.find("</project>").unwrap() + "</project>".len();
    let clips = format!("{}<asset-clip ref=\"r2\" name=\"Boats\" offset=\"0s\" start=\"0s\" duration=\"12/24s\"/>{}", &doc[..start], &doc[end..]);
    std::fs::write(lib.join("clips.fcpxml"), clips).unwrap();
    let mut s = Session::default();
    let before: Vec<ItemId> = s.project.items.keys().copied().collect();
    let r = s.execute("file.import", json!({"paths": [text(&lib)]})).unwrap();
    assert!(!added(&s, &before).is_empty(), "{r}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn library_walk_limits_are_reported() {
    let d = tmp_dir("fcpbundle-many");
    let lib = d.join("Lib.fcpbundle");
    for i in 0..20 {
        bundle(&lib.join("Exports"), &format!("Cut{i:02}.fcpxmld"), "media/a.mov");
    }
    let mut s = Session::default();
    let r = s.execute("file.import", json!({"paths": [text(&lib)]})).unwrap();
    let n = r["sequences"].as_array().map_or(0, Vec::len);
    assert!(n > 0 && n < 20, "{r}");
    assert!(reports(&r).iter().any(|n| n.contains("partly searched")), "{r}");
    let _ = std::fs::remove_dir_all(&d);
}

/// The filesystem, recording every path whose content is opened or read, and every uncapped
/// folder listing.
#[derive(Default)]
struct Opens {
    read: std::sync::Mutex<Vec<String>>,
    listed: std::sync::Mutex<Vec<String>>,
}
impl Opens {
    fn note(&self, path: &str) {
        self.read.lock().unwrap().push(path.to_string());
    }
}
impl crate::Services for Opens {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        self.note(path);
        crate::FsServices.read_file(path)
    }
    fn read_file_bounded(&self, path: &str, max: u64) -> std::io::Result<Vec<u8>> {
        self.note(path);
        crate::FsServices.read_file_bounded(path, max)
    }
    fn read_range(&self, path: &str, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        self.note(path);
        crate::FsServices.read_range(path, offset, len)
    }
    fn reader(&self, path: &str) -> Option<std::io::Result<filmcraft_media::SharedReader>> {
        self.note(path);
        crate::FsServices.reader(path)
    }
    fn write_file(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file(path, data)
    }
    fn write_file_new(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file_new(path, data)
    }
    fn file_size(&self, path: &str) -> std::io::Result<u64> {
        crate::FsServices.file_size(path)
    }
    fn list_dir(&self, dir: &str) -> Option<std::io::Result<Vec<String>>> {
        self.listed.lock().unwrap().push(dir.to_string());
        crate::FsServices.list_dir(dir)
    }
    fn list_entries(&self, dir: &str) -> Option<std::io::Result<Vec<crate::media_browser::DirEntry>>> {
        self.listed.lock().unwrap().push(dir.to_string());
        crate::FsServices.list_entries(dir)
    }
    fn list_entries_capped(&self, dir: &str, max: usize) -> std::io::Result<(Vec<crate::media_browser::DirEntry>, bool)> {
        crate::FsServices.list_entries_capped(dir, max)
    }
    fn canonical_path(&self, path: &str) -> std::io::Result<String> {
        crate::FsServices.canonical_path(path)
    }
}

#[test]
fn a_bundle_dropped_on_the_media_browser_is_never_listed_whole() {
    let d = tmp_dir("fcpxmld-drop-listing");
    let b = bundle(&d, "Cut.fcpxmld", "media/a.mov");
    let opens = std::sync::Arc::new(Opens::default());
    let mut s = Session::new(opens.clone());
    let r = s.execute("mediaBrowser.import", json!({"paths": [text(&b)]})).unwrap();
    assert_eq!(r["sequences"].as_array().map(Vec::len), Some(1), "{r}");
    let listed = opens.listed.lock().unwrap();
    assert!(!listed.iter().any(|p| std::path::Path::new(p).starts_with(&b)), "listed uncapped: {listed:?}");
    let _ = std::fs::remove_dir_all(&d);
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn info_fcpxml_linked_out_of_the_bundle_is_refused() {
        let d = tmp_dir("fcpxmld-link-info");
        let outside = d.join("outside.fcpxml");
        std::fs::write(&outside, fcpxml("media/boats.mov")).unwrap();
        let b = d.join("Cut.fcpxmld");
        std::fs::create_dir_all(&b).unwrap();
        symlink(&outside, b.join("Info.fcpxml")).unwrap();
        let mut s = Session::default();
        let e = s.execute("file.import", json!({"paths": [text(&b)]})).unwrap_err().to_string();
        assert!(e.contains("outside"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bundle_media_may_not_climb_or_link_out_but_absolute_media_is_the_files_own() {
        let d = tmp_dir("fcpxmld-link-media");
        let movie = d.join("secret.mov");
        make_movie(&movie, filmcraft_media::DemoScene::Aurora, 160, 90, 12);
        let b = d.join("Cut.fcpxmld");
        std::fs::create_dir_all(b.join("media")).unwrap();
        symlink(&movie, b.join("media/linked.mov")).unwrap();
        let run = |src: &str| {
            std::fs::write(b.join("Info.fcpxml"), fcpxml(src)).unwrap();
            let mut s = Session::default();
            s.execute("file.import", json!({"paths": [text(&b)]})).unwrap()
        };
        for src in ["../secret.mov", "media/linked.mov"] {
            let r = run(src);
            assert_eq!(linked(&r), 0, "{src}: {r}");
            assert!(reports(&r).iter().any(|n| n.contains("resolve outside")), "{src}: {r}");
        }
        assert_eq!(linked(&run(&text(&movie))), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn media_refused_by_the_bundle_stay_offline_through_playback_and_a_reopen() {
        let d = tmp_dir("fcpxmld-escape-open");
        let movie = d.join("secret.mov");
        make_movie(&movie, filmcraft_media::DemoScene::Aurora, 160, 90, 12);
        let b = d.join("Cut.fcpxmld");
        std::fs::create_dir_all(b.join("media")).unwrap();
        symlink(&movie, b.join("media/linked.mov")).unwrap();
        let project = text(&d.join("saved.fcproj"));
        for src in ["../secret.mov", "media/linked.mov"] {
            std::fs::write(b.join("Info.fcpxml"), fcpxml(src)).unwrap();
            let opens = std::sync::Arc::new(Opens::default());
            let mut s = Session::new(opens.clone());
            s.execute("file.import", json!({"paths": [text(&b)]})).unwrap();
            // ask for every media item's picture, as playback does, then save and reopen and ask again
            let open_all = |s: &Session| {
                let ids: Vec<ItemId> = s.project.items.values().filter(|i| i.as_media().is_some()).map(|i| i.id).collect();
                assert!(!ids.is_empty());
                for id in ids {
                    assert!(s.project.item(id).and_then(|i| i.as_media()).is_some_and(|m| m.offline), "{src}: item {id:?} is offline");
                    let _ = s.media.source_for(&s.project, id, &*s.services);
                }
            };
            open_all(&s);
            s.execute("file.saveAs", json!({"path": project})).unwrap();
            s.execute("file.open", json!({"path": project, "force": true})).unwrap();
            open_all(&s);
            let read = opens.read.lock().unwrap();
            assert!(!read.iter().any(|p| p.ends_with("secret.mov") || p.ends_with("linked.mov")), "{src}: opened {read:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn library_walk_does_not_follow_links_out_or_loop() {
        let d = tmp_dir("fcpbundle-links");
        let outside = d.join("elsewhere");
        bundle(&outside, "Out.fcpxmld", "media/a.mov");
        let lib = d.join("Lib.fcpbundle");
        std::fs::create_dir_all(lib.join("Event")).unwrap();
        symlink(&outside, lib.join("Event/escape")).unwrap();
        symlink(&lib, lib.join("Event/loop")).unwrap();
        let mut s = Session::default();
        let e = s.execute("file.import", json!({"paths": [text(&lib)]})).unwrap_err().to_string();
        assert!(e.contains("Export XML"), "{e}");
        bundle(&lib.join("Event/Exports"), "Cut.fcpxmld", "media/a.mov");
        let r = s.execute("file.import", json!({"paths": [text(&lib)]})).unwrap();
        assert_eq!(r["sequences"].as_array().map(Vec::len), Some(1), "{r}");
        assert!(reports(&r).iter().any(|n| n.contains("outside the library")), "{r}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn the_media_browser_lists_bundles_as_project_files() {
    let d = tmp_dir("fcpxmld-list");
    bundle(&d, "Cut.fcpxmld", "media/a.mov");
    std::fs::create_dir_all(d.join("Lib.fcpbundle")).unwrap();
    std::fs::create_dir_all(d.join("Footage")).unwrap();
    let entries = crate::media_browser::list(&crate::FsServices, &text(&d), "all").unwrap();
    let kind = |name: &str| entries.iter().find(|e| e.name == name).map(|e| (e.kind, e.is_dir));
    assert_eq!(kind("Cut.fcpxmld"), Some(("project", false)));
    assert_eq!(kind("Lib.fcpbundle"), Some(("project", false)));
    assert_eq!(kind("Footage"), Some(("folder", true)));
    let projects = crate::media_browser::list(&crate::FsServices, &text(&d), "project").unwrap();
    assert!(projects.iter().any(|e| e.name == "Cut.fcpxmld"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_bundle_dropped_on_the_media_browser_imports_also_with_image_sequences_on() {
    // drag and drop goes through `mediaBrowser.import`
    let d = tmp_dir("fcpxmld-drop");
    let b = bundle(&d, "Cut.fcpxmld", "media/a.mov");
    for image_sequence in [false, true] {
        let mut s = Session::default();
        let bin = new_bin(&mut s, "Drop");
        let before: Vec<ItemId> = s.project.items.keys().copied().collect();
        let r =
            s.execute("mediaBrowser.import", json!({"paths": [text(&b)], "bin": bin.0, "imageSequence": image_sequence, "includeProjects": false})).unwrap();
        assert_eq!(r["sequences"].as_array().map(Vec::len), Some(1), "{image_sequence}: {r}");
        assert!(added(&s, &before).iter().all(|id| within(&s, bin, *id)), "{image_sequence}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_bundle_inside_a_dropped_folder_imports_as_a_document_not_a_sub_folder() {
    let d = tmp_dir("fcpxmld-folder");
    let folder = d.join("Shoot");
    let b = bundle(&folder, "Cut.fcpxmld", "media/boats.mov");
    std::fs::create_dir_all(b.join("media")).unwrap();
    make_movie(&b.join("media/boats.mov"), filmcraft_media::DemoScene::Aurora, 160, 90, 24);
    let mut s = Session::default();
    let undo = s.history.undo.len();
    let r = s.execute("mediaBrowser.import", json!({"paths": [text(&folder)]})).unwrap();
    assert_eq!(r["sequences"].as_array().map(Vec::len), Some(1), "{r}");
    assert_eq!(linked(&r), 1, "{r}");
    // the bundle's folders are not walked: no bin named after it or its media folder
    let bins: Vec<String> = {
        let mut names = Vec::new();
        fn walk(b: &filmcraft_project::Bin, names: &mut Vec<String>) {
            for c in &b.children {
                if let filmcraft_project::BinEntry::Bin(sub) = c {
                    names.push(sub.name.clone());
                    walk(sub, names);
                }
            }
        }
        walk(&s.project.root, &mut names);
        names
    };
    assert!(bins.first().is_some_and(|b| b == "Shoot"), "{bins:?}");
    assert!(!bins.iter().any(|b| b == "Cut.fcpxmld" || b == "media"), "the bundle was walked as a folder: {bins:?}");
    assert_eq!(s.history.undo.len(), undo + 1);
    let _ = std::fs::remove_dir_all(&d);
}
