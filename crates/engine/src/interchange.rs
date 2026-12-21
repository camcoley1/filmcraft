//! Interchange documents (CMX 3600 EDL, FCP7 XML, FCPXML, OTIO, AAF, OMF; Final Cut bundles and
//! libraries, import only) ↔ the session's project.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use filmcraft_interchange::{ExportOptions, Format, ImportOptions};
use filmcraft_project::{BinId, ItemId, ItemKind, MediaRef};

use crate::{EngineError, Result, Session};

/// File extensions of the interchange documents `file.import` reads (lower case). The Media
/// Browser lists the same set.
pub const EXTENSIONS: [&str; 8] = ["edl", "xml", "fcpxml", "otio", "aaf", "omf", "omfi", "prproj"];

/// The interchange format of a file, if it is one (by content, with the extension as a hint).
pub fn detect(path: &str, bytes: &[u8]) -> Option<Format> {
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    if !ext.as_deref().is_some_and(|e| EXTENSIONS.contains(&e)) {
        return None;
    }
    filmcraft_interchange::detect(bytes, ext.as_deref())
}

fn report_json(r: &filmcraft_interchange::Report) -> Vec<String> {
    r.entries.iter().map(|e| if e.count > 1 { format!("{} (×{})", e.message, e.count) } else { e.message.clone() }).collect()
}

fn is_file_media(item: &filmcraft_project::ProjectItem) -> bool {
    matches!(&item.kind, ItemKind::Media(m) if matches!(m.media, MediaRef::File { .. }))
}

/// Write embedded audio without replacing an occupied path; return the path used. A numbered
/// name changes only the file name: the folder keeps its separators as written (`/` or `\`).
fn write_embedded_audio(s: &Session, path: &str, wav: &[u8]) -> Result<String> {
    let (folder, name) = path.split_at(path.rfind(['/', '\\']).map_or(0, |i| i + 1));
    if matches!(name, "" | "." | "..") {
        return Err(EngineError::Other(format!("{path}: missing audio file name")));
    }
    let (stem, extension) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    for number in 1..=1_000 {
        let candidate = if number == 1 { path.to_owned() } else { format!("{folder}{stem} ({number}){extension}") };
        match s.services.write_file_new(&candidate, wav) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(EngineError::Other(format!("{candidate}: {e}"))),
        }
    }
    Err(EngineError::Other(format!("{path}: no unused embedded-audio filename after 1000 attempts")))
}

/// Import a document: merge its bins, media and sequences into the project and link each media file
/// that exists on disk, as one undo step. Returns the new sequences. The document's items go
/// into `bin` (the Project panel's current bin, as for media files); the root when it is `None`
/// or no longer exists.
pub fn import(s: &mut Session, path: &str, bytes: &[u8], format: Format, bin: Option<BinId>) -> Result<Value> {
    import_in(s, path, bytes, format, bin, None, None)
}

/// [`import`] of a document that is part of a folder document. `name`: the document's name when
/// it is not the file's (a bundle's `Info.fcpxml` is named after the bundle). `contain`: the
/// folder whose own media references (paths under it) must resolve inside it; one that leads out
/// (`../`, a link) is left offline and reported.
fn import_in(s: &mut Session, path: &str, bytes: &[u8], format: Format, bin: Option<BinId>, name: Option<String>, contain: Option<&str>) -> Result<Value> {
    let p = std::path::Path::new(path);
    // A relative document is taken from the working directory, as `doc_path::resolve` takes it.
    // Its media paths then come out absolute, and following them as paths stored in the document
    // doesn't join its folder a second time (#4001).
    let document = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    // Inside a folder document the references are kept as written, so a relative one that climbs
    // out (`../x`) can be told from the file's own absolute location; `absolutize` then resolves
    // them against the document as it would have.
    let opts = ImportOptions {
        base_dir: if contain.is_some() { None } else { document.parent().map(|d| d.to_string_lossy().to_string()) },
        name: name.or_else(|| p.file_stem().map(|n| n.to_string_lossy().to_string())),
        ..Default::default()
    };
    let (mut fragment, report) = match format {
        // AAF / OMF may embed audio: write it next to the document (the media items point there)
        Format::Aaf | Format::Omf => {
            let r = if format == Format::Aaf { filmcraft_interchange::aaf::import(bytes, &opts) } else { filmcraft_interchange::omf::import(bytes, &opts) };
            let (mut fragment, extracted, report) = r.map_err(|e| EngineError::Other(format!("{path}: {e}")))?;
            crate::doc_path::absolutize(&mut fragment.project, Some(path), crate::doc_path::FindMedia::of(s));
            for m in extracted {
                let media = fragment
                    .project
                    .item_mut(m.item)
                    .and_then(|item| item.as_media_mut())
                    .ok_or_else(|| EngineError::Other(format!("{}: embedded audio has no media item", m.path)))?;
                let written_path = write_embedded_audio(s, &m.path, &m.wav)?;
                if written_path != m.path {
                    media.media = MediaRef::File { path: written_path };
                }
            }
            (fragment, report)
        }
        _ => filmcraft_interchange::import_with(bytes, format, &opts).map_err(|e| EngineError::Other(format!("{path}: {e}")))?,
    };
    for item in fragment.project.items.values() {
        if let ItemKind::Sequence(sequence) = &item.kind {
            sequence.settings.validate().map_err(|e| EngineError::Other(format!("{path}: invalid imported sequence settings: {e}")))?;
        }
    }
    // The folder's own media (a relative reference, or an absolute one under the folder) must
    // resolve inside it, links included; any other absolute path is the file's own location.
    let doc_dir = document.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let escaping: Vec<ItemId> = match contain {
        Some(root) => fragment
            .project
            .items
            .values()
            .filter(|i| match &i.kind {
                ItemKind::Media(m) => match &m.media {
                    MediaRef::File { path } => {
                        let p = std::path::Path::new(path);
                        if p.is_absolute() {
                            p.starts_with(root) && !contained(&*s.services, root, path)
                        } else {
                            !contained(&*s.services, root, &doc_dir.join(p).to_string_lossy())
                        }
                    }
                    _ => false,
                },
                _ => false,
            })
            .map(|i| i.id)
            .collect(),
        None => Vec::new(),
    };
    // Rejected media are offline in the project itself, so no later open (playback, a reopened
    // project) reads the file the containment refused.
    for id in &escaping {
        if let Some(m) = fragment.project.item_mut(*id).and_then(|i| i.as_media_mut()) {
            m.offline = true;
        }
    }
    crate::doc_path::absolutize(&mut fragment.project, Some(path), crate::doc_path::FindMedia::of(s));
    let escaped: std::collections::HashSet<String> = escaping
        .iter()
        .filter_map(|id| match &fragment.project.item(*id)?.kind {
            ItemKind::Media(m) => match &m.media {
                MediaRef::File { path } => Some(path.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let before: std::collections::HashSet<ItemId> = s.project.items.keys().copied().collect();
    let name = opts.name.clone().unwrap_or_else(|| format.name().to_string());
    let (media, services) = (s.media.clone(), s.services.clone());
    // The media is linked inside the edit, not in one of its own per file: undo takes the whole
    // import back in one step, and a document with many files leaves the user's history alone.
    let (seqs, linked, mut offline) = s.edit(&format!("Import {name}"), |proj, _| {
        let seqs = filmcraft_interchange::merge_into(proj, fragment, bin);
        let new_media: Vec<(ItemId, String)> = proj
            .items
            .values()
            .filter(|i| !before.contains(&i.id))
            .filter_map(|i| match &i.kind {
                ItemKind::Media(m) => match &m.media {
                    MediaRef::File { path } => Some((i.id, path.clone())),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        // The document's media paths are opened as stored paths of the document.
        media.add_stored_paths(new_media.iter().map(|(_, p)| p.clone()), Some(path));
        let mut linked = BTreeMap::new();
        let mut offline = Vec::new();
        // Link media: probe each new file-backed item that exists, through the host's reader as a
        // direct import does (only the container index is read now, not the whole file: #461).
        for (id, mpath) in new_media {
            if escaped.contains(&mpath) {
                offline.push(mpath);
                continue;
            }
            let file = match media.follow(&mpath) {
                Ok(file) => file,
                Err(why) => {
                    log::warn!("{mpath} is not opened: {why}");
                    offline.push(mpath);
                    continue;
                }
            };
            // Only a file that won't open is offline: one whose identity is still loading (the
            // browser) is linked all the same, its identity unknown until the file is next read.
            let Ok((src, record)) = media.open_file_recorded(&file, &*services, crate::media_pool::Identify::IfReadable) else {
                offline.push(mpath);
                continue;
            };
            let info = src.info().clone();
            let rebase = (format == Format::Edl).then_some(info.start_timecode).flatten();
            let rate = info.video.as_ref().map(|v| v.frame_rate);
            if let Some(m) = proj.item_mut(id).and_then(|i| i.as_media_mut()) {
                m.info = info;
                m.offline = false;
                m.identity = record.identity;
                m.last_read = Some(record);
            }
            if let (Some(tc), Some(rate)) = (rebase, rate) {
                filmcraft_interchange::rebase_source_timecode(proj, id, tc, rate);
            }
            linked.insert(id, (mpath, src));
        }
        // A document that sets only some Motion parameters leaves the others at their "auto"
        // (NaN) defaults. Resolve them as placing a clip does, for every format. The picture size
        // of a media file that wasn't linked is only what the document says (an EDL says nothing:
        // the importer assumes the sequence size), so its clips' anchors stay "auto" until it is.
        proj.resolve_placed_auto_points(|seq| !before.contains(&seq), |source| !is_file_media(source) || linked.contains_key(&source.id));
        Ok((seqs, linked, offline))
    })?;
    s.note_reads(&linked.keys().copied().collect::<Vec<_>>());
    let mut linked_count = 0;
    for (id, (mpath, src)) in linked {
        s.media.insert_file(id, &mpath, src);
        // A file whose picture FilmCraft can't show stays linked, so its sound plays, but its clips
        // show the slate: it is reported with the files that do.
        match s.media.offline_status(id) {
            Some(why) => {
                log::warn!("{mpath} shows no picture: {}", why.error);
                offline.push(mpath);
            }
            None => linked_count += 1,
        }
    }
    if let Some(&first) = seqs.first() {
        s.state.active_sequence = Some(first);
        if !s.state.open_sequences.contains(&first) {
            s.state.open_sequences.push(first);
        }
    }
    let mut notes = report_json(&report);
    if let (Some(root), false) = (contain, escaping.is_empty()) {
        notes.push(format!("{} media paths inside {root} resolve outside it and were left offline", escaping.len()));
    }
    Ok(json!({
        "format": format.name(),
        "sequences": seqs.iter().map(|i| i.0).collect::<Vec<_>>(),
        "linkedMedia": linked_count,
        "offlineMedia": offline,
        "report": notes,
    }))
}

/// Folder extensions that are one document: Final Cut `.fcpxmld` bundles and `.fcpbundle`
/// libraries (lower case).
pub const BUNDLE_EXTENSIONS: [&str; 2] = ["fcpxmld", "fcpbundle"];

fn extension_of(path: &str) -> Option<String> {
    std::path::Path::new(path).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase)
}

/// Whether a name is a folder document's ([`BUNDLE_EXTENSIONS`]).
pub fn is_bundle(name: &str) -> bool {
    extension_of(name).is_some_and(|e| BUNDLE_EXTENSIONS.contains(&e.as_str()))
}

/// Most entries read from one folder of a folder document.
const DIR_MAX_ENTRIES: usize = 20_000;
/// Largest document read out of a bundle or library.
const DOC_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// How deep, and through how many folders, a library is searched, and the most documents taken.
const LIBRARY_MAX_DEPTH: usize = 4;
const LIBRARY_MAX_DIRS: usize = 500;
const LIBRARY_MAX_DOCS: usize = 16;

/// Whether `path` is `root` or lies under it once links are resolved. A path that does not exist
/// is judged by its nearest part that does: a missing file behind a link out is outside.
fn contained(services: &dyn crate::Services, root: &str, path: &str) -> bool {
    let Ok(r) = services.canonical_path(root) else { return false };
    match services.canonical_path(path) {
        Ok(p) => std::path::Path::new(&p).starts_with(&r),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::path::Path::new(path)
            .ancestors()
            .skip(1)
            .find_map(|a| services.canonical_path(&a.to_string_lossy()).ok())
            .is_some_and(|a| std::path::Path::new(&a).starts_with(&r)),
        Err(_) => false,
    }
}

/// Read a document that is part of `root`: it must resolve inside it, and is read with the size
/// limit enforced as it is read.
fn read_owned(s: &Session, root: &str, file: &str) -> Result<Vec<u8>> {
    if !contained(&*s.services, root, file) {
        return Err(EngineError::Other(format!("{file}: resolves outside {root}")));
    }
    s.services.read_file_bounded(file, DOC_MAX_BYTES).map_err(|e| EngineError::Other(format!("{file}: {e}")))
}

/// The folder document `path` names, if any: the folder itself, or the bundle whose
/// `Info.fcpxml` it is (file pickers that cannot choose a folder reach that file).
fn bundle_path(path: &str) -> Option<String> {
    let trimmed = Some(path.trim_end_matches(['/', '\\'])).filter(|t| !t.is_empty()).unwrap_or(path);
    if is_bundle(trimmed) {
        return Some(trimmed.to_string());
    }
    let p = std::path::Path::new(trimmed);
    let parent = p.parent()?.to_string_lossy().into_owned();
    (p.file_name()?.eq_ignore_ascii_case("Info.fcpxml") && extension_of(&parent).as_deref() == Some("fcpxmld")).then_some(parent)
}

/// Import a folder document: a Final Cut `.fcpxmld` bundle or `.fcpbundle` library (or a bundle's
/// `Info.fcpxml`), its items into `bin`, as one undo step. `None`: `path` is not one.
pub fn import_directory(s: &mut Session, path: &str, bin: Option<BinId>) -> Option<Result<Value>> {
    let dir = bundle_path(path)?;
    let dir = std::path::absolute(&dir).map(|d| d.to_string_lossy().into_owned()).unwrap_or(dir);
    // the host must be able to keep the folder's files inside it
    if let Err(e) = s.services.canonical_path(&dir) {
        return Some(Err(EngineError::Other(format!("{dir}: {e}"))));
    }
    Some(if extension_of(&dir).as_deref() == Some("fcpbundle") { import_library(s, &dir, bin) } else { import_fcpxmld(s, &dir, bin) })
}

fn stem(path: &str) -> Option<String> {
    std::path::Path::new(path).file_stem().map(|n| n.to_string_lossy().into_owned())
}

/// A `.fcpxmld` bundle: `Info.fcpxml` is the document; relative media paths resolve against the
/// bundle, and the bundle's own references stay inside it.
fn import_fcpxmld(s: &mut Session, dir: &str, bin: Option<BinId>) -> Result<Value> {
    let (names, more) = s.services.list_entries_capped(dir, DIR_MAX_ENTRIES).map_err(|e| EngineError::Other(format!("{dir}: {e}")))?;
    let Some(doc) = names.iter().find(|e| !e.is_dir && e.name.eq_ignore_ascii_case("Info.fcpxml")) else {
        let searched = if more { format!(" (only the first {DIR_MAX_ENTRIES} entries were searched)") } else { String::new() };
        return Err(EngineError::Other(format!("{dir}: the bundle has no Info.fcpxml{searched}")));
    };
    let file = crate::media_browser::join(dir, &doc.name);
    let bytes = read_owned(s, dir, &file)?;
    let mut r = import_in(s, &file, &bytes, Format::Fcpxml, bin, stem(dir), Some(dir))?;
    r["bundle"] = json!(true);
    Ok(r)
}

/// A `.fcpbundle` library keeps its events in a Core Data store, not FCPXML, which is not read.
/// Any `.fcpxml` / `.fcpxmld` exported into the library folder is: the walk stays inside the
/// library (links resolved, each real folder once) and stops at fixed limits, which it reports.
fn import_library(s: &mut Session, dir: &str, bin: Option<BinId>) -> Result<Value> {
    let mut docs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(dir.to_string(), 0usize)];
    let mut truncated = false;
    let mut skipped_links = 0u32;
    let mut report = Vec::new();
    while let Some((d, depth)) = stack.pop() {
        if seen.len() >= LIBRARY_MAX_DIRS || docs.len() >= LIBRARY_MAX_DOCS {
            truncated = true;
            break;
        }
        if !contained(&*s.services, dir, &d) {
            skipped_links += 1;
            continue;
        }
        // each real folder once: a link back up the tree is not followed again
        if !seen.insert(s.services.canonical_path(&d).unwrap_or_else(|_| d.clone())) {
            continue;
        }
        let (mut entries, more) = match s.services.list_entries_capped(&d, DIR_MAX_ENTRIES) {
            Ok(v) => v,
            Err(e) => {
                report.push(json!(format!("{d}: {e}")));
                continue;
            }
        };
        truncated |= more;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let mut sub = Vec::new();
        for e in entries {
            let path = crate::media_browser::join(&d, &e.name);
            let ext = extension_of(&e.name);
            if (ext.as_deref() == Some("fcpxmld") && e.is_dir) || (ext.as_deref() == Some("fcpxml") && !e.is_dir) {
                if docs.len() < LIBRARY_MAX_DOCS {
                    docs.push(path);
                } else {
                    truncated = true;
                }
            } else if e.is_dir && !e.name.starts_with('.') {
                // pending folders are bounded as well as visited ones
                if depth < LIBRARY_MAX_DEPTH && seen.len() + stack.len() + sub.len() < LIBRARY_MAX_DIRS {
                    sub.push((path, depth + 1));
                } else {
                    truncated = true;
                }
            }
        }
        // sorted order out of a stack
        stack.extend(sub.into_iter().rev());
    }
    docs.sort();
    docs.dedup();
    if docs.is_empty() {
        return Err(EngineError::Other(format!(
            "{dir}: Final Cut libraries are not readable directly: in Final Cut choose File > Export XML, then import the .fcpxmld"
        )));
    }
    let items_before = s.project.items.len();
    let label = format!("Import {}", stem(dir).unwrap_or_else(|| "Final Cut Library".into()));
    let (sequences, linked, offline) = s.one_undo_step(&label, |s| {
        let (mut sequences, mut linked, mut offline) = (Vec::new(), 0, Vec::new());
        for d in &docs {
            let r = if extension_of(d).as_deref() == Some("fcpxmld") {
                if contained(&*s.services, dir, d) { import_fcpxmld(s, d, bin) } else { Err(EngineError::Other(format!("{d}: resolves outside the library"))) }
            } else {
                read_owned(s, dir, d).and_then(|b| import_in(s, d, &b, Format::Fcpxml, bin, None, Some(dir)))
            };
            match r {
                Ok(v) => {
                    sequences.extend(v["sequences"].as_array().cloned().unwrap_or_default());
                    linked += v["linkedMedia"].as_u64().unwrap_or(0);
                    offline.extend(v["offlineMedia"].as_array().cloned().unwrap_or_default());
                    report.extend(v["report"].as_array().cloned().unwrap_or_default());
                }
                Err(e) => report.push(json!(e.to_string())),
            }
        }
        (sequences, linked, offline)
    });
    // success is something imported, sequences or media
    if s.project.items.len() == items_before {
        let why: Vec<&str> = report.iter().filter_map(Value::as_str).collect();
        return Err(EngineError::Other(format!("{dir}: no document in the library could be imported: {}", why.join("; "))));
    }
    report.insert(0, json!("Final Cut libraries are not readable directly; only the FCPXML documents found inside were imported"));
    if truncated {
        report.push(json!(format!(
            "the library was only partly searched (at most {LIBRARY_MAX_DOCS} documents, {LIBRARY_MAX_DIRS} folders, {LIBRARY_MAX_DEPTH} levels, {DIR_MAX_ENTRIES} entries per folder)"
        )));
    }
    if skipped_links > 0 {
        report.push(json!(format!("{skipped_links} folders that resolve outside the library were not searched")));
    }
    Ok(json!({"format": "Final Cut Library", "bundle": true, "sequences": sequences, "linkedMedia": linked, "offlineMedia": offline, "report": report}))
}

/// `file.exportInterchange {format: "edl"|"xml"|"fcpxml"|"otio"|"aaf"|"omf" = "xml", path, sequence?}`
pub fn export(s: &mut Session, p: &Value) -> Result<Value> {
    // FCP7 XML only when no format is asked for: a format we don't know is an error, not XML.
    // The names are the documented ones (each format's extension, in either case) and nothing
    // else, so the error can list exactly what is accepted.
    let format = match p.get("format") {
        None | Some(Value::Null) => Format::Fcp7Xml,
        Some(v) => v.as_str().and_then(|name| Format::ALL.into_iter().find(|f| f.extension().eq_ignore_ascii_case(name))).ok_or_else(|| {
            let names: Vec<&str> = Format::ALL.iter().map(|f| f.extension()).collect();
            crate::commands::bad("file.exportInterchange", format!("unknown format {v}: use one of {}", names.join(", ")))
        })?,
    };
    let path = p.get("path").and_then(Value::as_str).ok_or_else(|| EngineError::Other("need `path`".into()))?.to_string();
    let seq = p.get("sequence").and_then(Value::as_u64).map(ItemId).or(s.state.active_sequence).ok_or(EngineError::NoSequence)?;
    let opts = ExportOptions {
        relative_to: std::path::Path::new(&path).parent().map(|d| d.to_string_lossy().to_string()),
        name: s.project.item(seq).map(|i| i.name.clone()),
        ..Default::default()
    };
    // Other apps open the paths the document writes: resolved files, not stored paths.
    let resolved = crate::doc_path::resolved_project(&s.project, |p| s.media.follow(p));
    let (bytes, report) = filmcraft_interchange::export(&resolved, seq, format, &opts).map_err(|e| EngineError::Other(e.to_string()))?;
    s.services.write_file(&path, &bytes).map_err(|e| EngineError::Other(e.to_string()))?;
    Ok(json!({"path": path, "bytes": bytes.len(), "report": report_json(&report)}))
}

#[cfg(test)]
mod embedded_audio_tests {
    use std::collections::HashMap;
    use std::io;
    use std::sync::{Arc, Mutex};

    use crate::{Services, Session};

    use super::write_embedded_audio;

    #[derive(Default)]
    struct VirtualFiles(Mutex<HashMap<String, Vec<u8>>>);

    impl Services for VirtualFiles {
        fn read_file(&self, path: &str) -> io::Result<Vec<u8>> {
            self.0.lock().unwrap().get(path).cloned().ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn write_file(&self, path: &str, data: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().insert(path.to_owned(), data.to_vec());
            Ok(())
        }

        fn write_file_new(&self, path: &str, data: &[u8]) -> io::Result<()> {
            let mut files = self.0.lock().unwrap();
            if files.contains_key(path) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            files.insert(path.to_owned(), data.to_vec());
            Ok(())
        }
    }

    #[test]
    fn virtual_extraction_keeps_existing_media() {
        let files = Arc::new(VirtualFiles::default());
        files.0.lock().unwrap().insert("/files/cut Audio.wav".into(), b"first".to_vec());
        files.0.lock().unwrap().insert("/files/cut Audio (2).wav".into(), b"second".to_vec());
        let session = Session::new(files.clone());
        let path = write_embedded_audio(&session, "/files/cut Audio.wav", b"new audio").unwrap();
        assert_eq!(path, "/files/cut Audio (3).wav");
        let stored = files.0.lock().unwrap();
        assert_eq!(stored["/files/cut Audio.wav"], b"first");
        assert_eq!(stored["/files/cut Audio (2).wav"], b"second");
        assert_eq!(stored["/files/cut Audio (3).wav"], b"new audio");
    }

    #[test]
    fn numbered_names_keep_the_path_separators() {
        for path in ["C:/files/cut Audio.wav", "C:\\files\\cut Audio.wav"] {
            let files = Arc::new(VirtualFiles::default());
            files.0.lock().unwrap().insert(path.into(), b"first".to_vec());
            let session = Session::new(files.clone());
            let numbered = write_embedded_audio(&session, path, b"new audio").unwrap();
            assert_eq!(numbered, path.replace("cut Audio.wav", "cut Audio (2).wav"));
            assert_eq!(files.0.lock().unwrap()[path], b"first");
        }
    }
}
