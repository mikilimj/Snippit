//! Folder watching + auto-import (spec §4.2). This module owns the native
//! watches and file discovery; `lib.rs` turns their events into library imports.

use crate::reversible_trim::is_staged;
use crate::setup::{self, is_video_extension};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc::Sender, Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntakeKind {
    Scan,
    Manual,
    Live,
}

#[derive(Clone, Copy)]
pub(crate) struct IntakeRequest {
    pub(crate) kind: IntakeKind,
    pub(crate) version: i64,
}

struct Ingesting {
    observed: i64,
    pending: Option<IntakeRequest>,
}

/// One active worker per path, with an atomic handoff to the newest follow-up.
#[derive(Default)]
pub(crate) struct Intake(Mutex<HashMap<PathBuf, Ingesting>>);

impl Intake {
    pub(crate) fn begin(&self, path: &Path, request: IntakeRequest) -> bool {
        use std::collections::hash_map::Entry;
        match self.0.lock().unwrap().entry(path.to_owned()) {
            Entry::Vacant(slot) => {
                slot.insert(Ingesting {
                    observed: request.version,
                    pending: None,
                });
                true
            }
            Entry::Occupied(mut slot) => {
                let active = slot.get_mut();
                if request.version != active.observed {
                    active.pending = Some(request);
                }
                false
            }
        }
    }

    pub(crate) fn observe(&self, path: &Path, version: i64) {
        if let Some(active) = self.0.lock().unwrap().get_mut(path) {
            active.observed = version;
        }
    }

    pub(crate) fn finish(
        &self,
        path: &Path,
        kind: IntakeKind,
        current: impl FnOnce() -> Option<i64>,
    ) -> Option<IntakeRequest> {
        let mut files = self.0.lock().unwrap();
        let active = files.get_mut(path)?;
        if let Some(version) = current().filter(|version| *version != active.observed) {
            let kind = active
                .pending
                .take()
                .filter(|pending| pending.version == version)
                .map_or(kind, |pending| pending.kind);
            active.observed = version;
            return Some(IntakeRequest { kind, version });
        }
        files.remove(path);
        None
    }
}

/// Keep a single sync planning task and preserve one request during a scan.
#[derive(Default)]
pub(crate) struct ScanRequests(Mutex<Option<bool>>);

impl ScanRequests {
    pub(crate) fn request(&self) -> bool {
        let mut pending = self.0.lock().unwrap();
        let begin = pending.is_none();
        *pending = Some(true);
        begin
    }

    pub(crate) fn started(&self) {
        *self.0.lock().unwrap() = Some(false);
    }

    pub(crate) fn finish(&self) -> bool {
        let mut pending = self.0.lock().unwrap();
        if *pending == Some(true) {
            true
        } else {
            *pending = None;
            false
        }
    }
}

/// Separate native watches keep removing a folder from affecting any other
/// recursively watched folder that contains it or lives inside it.
#[derive(Default)]
pub(crate) struct LiveWatchers(Mutex<HashMap<PathBuf, RecommendedWatcher>>);

impl LiveWatchers {
    pub(crate) fn replace_watches(
        &self,
        folders: &[PathBuf],
        events: &Sender<(PathBuf, PathBuf)>,
    ) -> Vec<String> {
        self.clear();
        folders
            .iter()
            .filter_map(|folder| {
                self.watch(folder, events)
                    .err()
                    .map(|err| format!("Could not watch {}: {err}", folder.display()))
            })
            .collect()
    }

    pub(crate) fn watch(
        &self,
        folder: &Path,
        events: &Sender<(PathBuf, PathBuf)>,
    ) -> notify::Result<()> {
        let source = folder.to_owned();
        let events = events.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else { return };
            if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                for path in event.paths {
                    if is_video_extension(&path) && !is_staged(&path) {
                        let _ = events.send((source.clone(), path));
                    }
                }
            }
        })?;
        watcher.watch(folder, RecursiveMode::Recursive)?;
        self.0.lock().unwrap().insert(folder.to_owned(), watcher);
        Ok(())
    }

    pub(crate) fn is_watching(&self, folder: &Path) -> bool {
        self.0.lock().unwrap().contains_key(folder)
    }

    pub(crate) fn remove_extra_folder(
        &self,
        root: &Path,
        path: &str,
    ) -> Result<Vec<String>, String> {
        let settings = setup::update_settings(root, |s| setup::remove_extra_folder(s, path))?;
        let remaining = watched_folders(
            root,
            &settings.ingestion_mode,
            settings.source_folder.as_deref(),
            &settings.extra_folders,
        );
        let path = Path::new(path);
        if !remaining.iter().any(|folder| folder == path) {
            let removed = self.0.lock().unwrap().remove(path);
            drop(removed);
        }
        Ok(settings.extra_folders)
    }

    pub(crate) fn clear(&self) {
        let watchers = std::mem::take(&mut *self.0.lock().unwrap());
        drop(watchers);
    }
}

/// Recursively collects every recognized video file under `dir` (recorders often
/// use date-based subfolders). A missing/unreadable directory yields an empty
/// list rather than an error.
pub fn scan_video_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !is_staged(dir) {
        scan_into(dir, &mut out);
    }
    out
}

fn scan_into(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Do not follow links out of the selected directory or into cycles.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && !is_staged(&path) {
            scan_into(&path, out);
        } else if kind.is_file() && is_video_extension(&path) {
            out.push(path);
        }
    }
}

/// The set of folders to scan and watch, derived from setup settings. `Clips/`
/// under the root is always included (import mode copies here, and it's the
/// natural drop folder); a `watch`-mode source folder is watched in place too, and
/// `extra_folders` adds any further folders the user registered in settings.
/// Duplicates (e.g. a source folder equal to `Clips/`) are collapsed.
pub fn watched_folders(
    root: &Path,
    ingestion_mode: &str,
    source_folder: Option<&str>,
    extra_folders: &[String],
) -> Vec<PathBuf> {
    let mut folders = vec![root.join("Clips")];
    if ingestion_mode == "watch" {
        if let Some(src) = source_folder {
            let src = PathBuf::from(src);
            if !folders.contains(&src) {
                folders.push(src);
            }
        }
    }
    for extra in extra_folders {
        let extra = PathBuf::from(extra);
        if !folders.contains(&extra) {
            folders.push(extra);
        }
    }
    folders
}

/// Expands the Add dialog's picks (individual files and/or folders) into the
/// files to ingest: folders are scanned recursively, non-video files dropped,
/// and paths already in `existing` skipped (and counted, so the dialog can
/// report them). The same file picked twice is deduped silently — it was never
/// in the library.
pub fn collect_import_files(
    picks: &[PathBuf],
    existing: &HashSet<String>,
) -> (Vec<PathBuf>, usize) {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0;
    for pick in picks {
        let found = if pick.is_dir() {
            scan_video_files(pick)
        } else if pick.is_file() && is_video_extension(pick) {
            vec![pick.clone()]
        } else {
            Vec::new()
        };
        for file in found {
            let key = file.to_string_lossy().to_string();
            if !seen.insert(key.clone()) {
                continue;
            }
            if existing.contains(&key) {
                skipped += 1;
                continue;
            }
            files.push(file);
        }
    }
    (files, skipped)
}

/// A file is considered fully written once its size has settled: the two most
/// recent size samples are equal and non-zero. Recorders write progressively, so
/// polling until this holds avoids ingesting a half-written clip (spec §4.2).
pub fn is_write_complete(samples: &[u64]) -> bool {
    match samples {
        [.., a, b] => a == b && *b > 0,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_subdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "snippit_watcher_test_{name}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn final_append_hands_off_to_one_new_ingest_after_probe() {
        use std::io::Write;
        let dir = temp_subdir("intake_append");
        let file = dir.join("a.mp4");
        fs::write(&file, b"start").unwrap();
        let version = || file.metadata().ok().map(|meta| meta.len() as i64);
        let intake = Intake::default();
        let scan = IntakeRequest {
            kind: IntakeKind::Scan,
            version: version().unwrap(),
        };
        assert!(intake.begin(&file, scan));
        intake.observe(&file, scan.version);

        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b" end")
            .unwrap();
        let event = IntakeRequest {
            kind: IntakeKind::Live,
            version: version().unwrap(),
        };
        for _ in 0..500 {
            assert!(!intake.begin(&file, event));
        }
        let retry = intake.finish(&file, scan.kind, version).unwrap();
        assert_eq!(retry.version, scan.version + 4);
        assert!(retry.kind == IntakeKind::Live);
        assert!(!intake.begin(&file, event));
        intake.observe(&file, retry.version);
        assert!(intake.finish(&file, retry.kind, version).is_none());
        assert!(intake.begin(&file, event));
        assert!(intake.finish(&file, event.kind, version).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sync_scan_burst_performs_at_most_one_trailing_pass() {
        let requests = ScanRequests::default();
        assert!(requests.request());
        for _ in 0..500 {
            assert!(!requests.request());
        }
        requests.started();
        for _ in 0..500 {
            assert!(!requests.request());
        }
        assert!(requests.finish());
        requests.started();
        assert!(!requests.finish());
        assert!(requests.request());
    }

    #[test]
    fn removing_an_extra_folder_stops_its_live_watch_and_keeps_nested_watches() {
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};

        let root = temp_subdir("remove_live_watch");
        let folder = root.join("recordings");
        let kept = folder.join("kept");
        fs::create_dir_all(&kept).unwrap();
        let removed_path = folder.to_str().unwrap();
        let kept_path = kept.to_str().unwrap();
        let mut settings = setup::SetupSettings::defaults();
        settings.ingestion_mode = "watch".into();
        settings.source_folder = Some(kept_path.into());
        settings.extra_folders = vec![removed_path.into(), kept_path.into()];
        setup::write_settings(&root, &settings).unwrap();

        let watchers = LiveWatchers::default();
        let (tx, rx) = channel();
        watchers.watch(&folder, &tx).unwrap();
        watchers.watch(&kept, &tx).unwrap();

        let wait_for_video = |expected_folder: &Path, name: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let (source, path) = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("expected a live video event");
                if source == expected_folder && path.file_name().unwrap() == name {
                    break;
                }
            }
        };
        fs::write(folder.join("before.mp4"), b"v").unwrap();
        wait_for_video(&folder, "before.mp4");

        assert_eq!(
            watchers.remove_extra_folder(&root, removed_path).unwrap(),
            vec![kept_path]
        );
        assert_eq!(
            setup::read_settings(&root).unwrap().extra_folders,
            vec![kept_path]
        );
        assert!(
            !watchers.is_watching(&folder),
            "removed folder can still feed live imports"
        );

        assert!(watchers
            .remove_extra_folder(&root, kept_path)
            .unwrap()
            .is_empty());
        fs::write(kept.join("after.mp4"), b"v").unwrap();
        wait_for_video(&kept, "after.mp4");
        drop(watchers);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scan_video_files_finds_recursively_and_skips_non_video() {
        let root = temp_subdir("scan");
        fs::write(root.join("a.mp4"), b"v").unwrap();
        fs::write(root.join("notes.txt"), b"t").unwrap();
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::write(root.join("sub/b.mkv"), b"v").unwrap();
        fs::write(root.join("sub/deep/c.MOV"), b"v").unwrap();
        let stage = root.join(format!("{}test", crate::reversible_trim::STAGE_PREFIX));
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("uncommitted.mp4"), b"v").unwrap();
        fs::write(root.join("a.mp4.snippit-original"), b"v").unwrap();

        let mut found: Vec<String> = scan_video_files(&root)
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        found.sort();
        assert_eq!(found, vec!["a.mp4", "b.mkv", "c.MOV"]);
    }

    #[cfg(unix)]
    #[test]
    fn folder_scans_stay_inside_the_picked_tree() {
        let root = temp_subdir("links");
        let picked = root.join("picked");
        fs::create_dir(&picked).unwrap();
        fs::write(root.join("outside.mp4"), b"v").unwrap();
        std::os::unix::fs::symlink(root.join("outside.mp4"), picked.join("link.mp4")).unwrap();
        std::os::unix::fs::symlink(&root, picked.join("loop")).unwrap();
        assert!(scan_video_files(&picked).is_empty());
    }

    #[test]
    fn scan_video_files_on_missing_dir_is_empty() {
        let root = temp_subdir("scan_missing");
        assert!(scan_video_files(&root.join("nope")).is_empty());
    }

    #[test]
    fn collect_import_files_skips_indexed_and_repeated_picks() {
        let root = temp_subdir("collect");
        fs::write(root.join("a.mp4"), b"v").unwrap();
        fs::write(root.join("b.mov"), b"v").unwrap();
        fs::write(root.join("notes.txt"), b"t").unwrap();
        let a = root.join("a.mp4");
        let existing: HashSet<String> = [a.to_string_lossy().to_string()].into_iter().collect();

        // Count each file only once even when individual and folder picks overlap.
        let picks = vec![root.clone(), root.clone(), a];
        let (files, skipped) = collect_import_files(&picks, &existing);
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["b.mov"]);
        assert_eq!(skipped, 1);
    }

    #[test]
    fn collect_import_files_ignores_non_video_and_missing_picks() {
        let root = temp_subdir("collect_none");
        fs::write(root.join("notes.txt"), b"t").unwrap();
        let picks = vec![root.join("notes.txt"), root.join("nope.mp4")];
        let (files, skipped) = collect_import_files(&picks, &HashSet::new());
        assert!(files.is_empty());
        assert_eq!(skipped, 0);
    }

    #[test]
    fn watched_folders_always_includes_clips_plus_watch_source() {
        let root = Path::new("/root");
        // watch mode references the source folder in place, alongside Clips/
        let w = watched_folders(root, "watch", Some("/rec"), &[]);
        assert!(w.contains(&root.join("Clips")));
        assert!(w.contains(&PathBuf::from("/rec")));
        assert_eq!(w.len(), 2);
        // import mode already copied files into Clips/, so don't also watch source
        assert_eq!(
            watched_folders(root, "import", Some("/rec"), &[]),
            vec![root.join("Clips")]
        );
        // empty mode: just Clips/
        assert_eq!(
            watched_folders(root, "empty", None, &[]),
            vec![root.join("Clips")]
        );
    }

    #[test]
    fn watched_folders_appends_extra_folders_in_every_mode() {
        let root = Path::new("/root");
        let extras = vec!["/games/clips".to_string(), "/capture".to_string()];
        let w = watched_folders(root, "empty", None, &extras);
        assert_eq!(
            w,
            vec![
                root.join("Clips"),
                PathBuf::from("/games/clips"),
                PathBuf::from("/capture")
            ]
        );
        // An extra folder equal to the watch source is only listed once.
        let overlap = vec!["/rec".to_string()];
        let w = watched_folders(root, "watch", Some("/rec"), &overlap);
        assert_eq!(w, vec![root.join("Clips"), PathBuf::from("/rec")]);
    }

    #[test]
    fn watched_folders_dedups_source_equal_to_clips() {
        let root = Path::new("/root");
        let clips = root.join("Clips");
        let w = watched_folders(root, "watch", Some(clips.to_str().unwrap()), &[]);
        assert_eq!(w, vec![clips]);
    }

    #[test]
    fn write_complete_needs_two_equal_nonzero_samples() {
        assert!(!is_write_complete(&[]));
        assert!(!is_write_complete(&[100]));
        assert!(!is_write_complete(&[0, 0])); // zero-length file never "complete"
        assert!(!is_write_complete(&[100, 200])); // still growing
        assert!(is_write_complete(&[200, 200])); // size settled
        assert!(is_write_complete(&[100, 200, 200])); // settled after growth
    }
}
