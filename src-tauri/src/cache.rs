//! Cleanup for temporary artifacts and completed video previews.
//!
//! The app drops work files in the OS temp dir: extracted preview-audio tracks
//! (`snippit-a<idx>-<hash>-fs.m4a`), per-chunk WAVs (`snippit-chunk-<pid>-<seq>.wav`),
//! two-pass encode logs and the scratch dirs of export/import/bundle runs. They
//! are keyed by content so re-opening a clip can reuse them, which means nothing
//! removes them while the app runs — and close-to-tray means most sessions never
//! reach a clean exit either. Left alone, /tmp accumulates a copy of every audio
//! track of every clip ever previewed.
//!
//! A startup sweep deletes stale leftovers, and a clean exit deletes the
//! temporary artifacts the running session created. Completed video previews
//! live in the app cache and are pruned to a separate byte budget.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// How old a leftover must be before the startup sweep may delete it. A day is
/// long enough that a clip opened yesterday still reuses its extracted audio and
/// short enough that interrupted runs don't pile up.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) const PREVIEW_STAGE_PREFIX: &str = ".snippit-preview-";
pub(crate) const SCRATCH_MARKER: &str = ".snippit-scratch";

fn decimal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn hash(s: &str) -> bool {
    (1..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn is_preview_stage(name: &str) -> bool {
    name.strip_prefix(PREVIEW_STAGE_PREFIX)
        .and_then(|id| uuid::Uuid::parse_str(id).ok().map(|uuid| (id, uuid)))
        .is_some_and(|(id, uuid)| uuid.hyphenated().to_string() == id)
}

fn is_scratch_dir(name: &str) -> bool {
    name.strip_prefix("snippit_export_")
        .or_else(|| name.strip_prefix("snippit_import_"))
        .and_then(|s| s.split_once('_'))
        .is_some_and(|(pid, nonce)| decimal(pid) && decimal(nonce))
}

/// Only match actual output names. A shared prefix is insufficient in the OS temp dir.
fn is_temp_artifact(name: &str) -> bool {
    if let Some(track) = name
        .strip_prefix("snippit-a")
        .and_then(|s| s.strip_suffix("-fs.m4a"))
    {
        return track
            .split_once('-')
            .is_some_and(|(id, key)| decimal(id) && hash(key));
    }
    if let Some(chunk) = name
        .strip_prefix("snippit-chunk-")
        .and_then(|s| s.strip_suffix(".wav"))
    {
        return chunk
            .split_once('-')
            .is_some_and(|(pid, seq)| decimal(pid) && decimal(seq));
    }
    name.strip_prefix("snippit-2pass-")
        .or_else(|| name.strip_prefix("snippit-seq2pass-"))
        .and_then(|s| {
            s.strip_suffix("-0.log")
                .or_else(|| s.strip_suffix("-0.log.mbtree"))
        })
        .is_some_and(hash)
}

/// Deletes `is_temp_artifact` entries in `dir` whose mtime is older than
/// `max_age`, returning how many were removed. Per-entry errors are ignored: a
/// leftover that can't be read or was deleted mid-scan must never stop the app
/// from starting.
pub fn sweep_dir(dir: &Path, now: SystemTime, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let preview = is_preview_stage(name);
        let scratch = preview || is_scratch_dir(name);
        if !is_temp_artifact(name) && !scratch {
            continue;
        }
        // No mtime (vanished, or a future timestamp from a clock jump) => leave it.
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < max_age {
            continue;
        }
        let path = entry.path();
        if meta.is_file() && is_temp_artifact(name) {
            removed += usize::from(std::fs::remove_file(path).is_ok());
        } else if meta.is_dir() && scratch {
            let marker = path.join(SCRATCH_MARKER);
            if !marker.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            if preview {
                let Ok(owner) = std::fs::File::options().read(true).write(true).open(marker) else {
                    continue;
                };
                if owner.try_lock().is_err() {
                    continue;
                }
                // Producers create a new UUID for every run. Only another
                // sweeper could open this marker after we release the lock.
                drop(owner);
            }
            removed += usize::from(std::fs::remove_dir_all(path).is_ok());
        }
    }
    removed
}

/// Sweeps the OS temp dir with the default `MAX_AGE`.
pub fn sweep_temp_dir() -> usize {
    sweep_dir(&std::env::temp_dir(), SystemTime::now(), MAX_AGE)
}

pub const VIDEO_PREVIEW_BUDGET: u64 = 2 * 1024 * 1024 * 1024;
const PREVIEW_LOCK_BUCKETS: u64 = 64;

/// Keep generated video playable until the editor moves to another clip.
/// A pending build also holds a lease, even if its editor generation has ended.
#[derive(Default)]
pub struct CompletedPreviews(Mutex<ActivePreviews>);

#[derive(Default)]
struct ActivePreviews {
    generation: u64,
    leases: HashMap<PathBuf, File>,
}

impl CompletedPreviews {
    pub fn is_current(&self, generation: u64) -> bool {
        self.0.lock().unwrap().generation == generation
    }

    pub fn advance(&self, generation: u64) -> HashSet<PathBuf> {
        let mut active = self.0.lock().unwrap();
        if generation <= active.generation {
            return HashSet::new();
        }
        active.generation = generation;
        std::mem::take(&mut active.leases)
            .into_keys()
            .filter_map(|path| path.parent().map(Path::to_path_buf))
            .collect()
    }

    pub fn prepare(path: &Path) -> io::Result<File> {
        let lease = preview_lock(path)?;
        lease.lock_shared()?;
        Ok(lease)
    }

    pub fn retain(&self, generation: u64, path: &Path, lease: File) -> bool {
        let mut active = self.0.lock().unwrap();
        if generation != active.generation {
            return false;
        }
        active.leases.insert(path.to_owned(), lease);
        true
    }
}

/// A failed video can still be leased by a player. Build a fresh cache entry
/// and leave the old file for lease-aware pruning.
pub(crate) fn video_cache_version(source_version: i64, rebuild: bool) -> i64 {
    if !rebuild {
        return source_version;
    }
    let retry = uuid::Uuid::new_v4().as_u128() as i64 | 1;
    source_version ^ retry
}

fn completed_preview_key(path: &Path) -> Option<u64> {
    // Older versions used bare hex names. Recognize them only inside the
    // app-owned proxies directory, never in the OS temp directory itself.
    let extension = path.extension()?.to_str()?;
    let stem = path.file_stem()?.to_str()?;
    let key = match stem.strip_suffix("-vo") {
        Some(key) if crate::setup::VIDEO_EXTENSIONS.contains(&extension) => key,
        None if extension == "mp4" => stem,
        _ => return None,
    };
    if key.len() > 16 || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    key.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        .then(|| u64::from_str_radix(key, 16).ok())
        .flatten()
}

fn preview_lock(path: &Path) -> io::Result<File> {
    let key = completed_preview_key(path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid preview cache name"))?;
    let lock = path.with_file_name(format!(
        ".snippit-preview-{}.lock",
        key % PREVIEW_LOCK_BUCKETS
    ));
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)
}

/// Prune the oldest completed files first. The fixed number of lock buckets
/// protects builds and active editors across app processes. A busy bucket can
/// temporarily put the cache over budget.
pub fn prune_video_previews(dir: &Path, budget: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if completed_preview_key(&path).is_none() {
            continue;
        }
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        total = total.saturating_add(meta.len());
        let age = preview_last_used(&meta);
        candidates.push((age, path, meta.len()));
    }
    candidates.sort_unstable();
    let mut removed = 0;
    for (age, path, size) in candidates {
        if total <= budget {
            break;
        }
        let Ok(lease) = preview_lock(&path) else {
            continue;
        };
        if lease.try_lock().is_err() {
            continue;
        }
        // A producer could have used or replaced the file since we listed it.
        if path.symlink_metadata().is_ok_and(|meta| {
            meta.is_file() && preview_last_used(&meta) == age && meta.len() == size
        }) && std::fs::remove_file(&path).is_ok()
        {
            total = total.saturating_sub(size);
            removed += 1;
        }
    }
    removed
}

fn preview_last_used(meta: &std::fs::Metadata) -> SystemTime {
    meta.accessed()
        .into_iter()
        .chain(meta.modified())
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Session paths are audio files. Never recursively delete a replacement directory.
pub fn remove_paths(paths: &[PathBuf]) -> usize {
    paths
        .iter()
        .filter(|p| std::fs::remove_file(p).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};

    #[test]
    fn video_rebuild_uses_a_distinct_budgeted_cache_key() {
        let version = 42;
        assert_eq!(video_cache_version(version, false), version);
        let rebuilt = video_cache_version(version, true);
        let dir = Path::new("proxies");
        for key in [crate::media::proxy_path, crate::media::video_only_path] {
            let original = key(dir, "clip.mp4", version);
            let retry = key(dir, "clip.mp4", rebuilt);
            assert_ne!(original, retry);
            assert!(completed_preview_key(&retry).is_some());
        }
    }

    #[test]
    fn preview_budget_prunes_inactive_files_without_touching_leases_or_unrelated_files() {
        let dir = test_dir("completed");
        let oldest = dir.join("a1.mp4");
        let next = dir.join("a2-vo.mov");
        let active = dir.join("a3-vo.mp4");
        let building = dir.join("a4.mp4");
        let unrelated = dir.join("family.mp4");
        for (i, path) in [&oldest, &next, &active, &building, &unrelated]
            .into_iter()
            .enumerate()
        {
            fs::write(path, b"xyz").unwrap();
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(100 + i as u64);
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_accessed(time).set_modified(time))
                .unwrap();
        }
        fs::create_dir(dir.join("a5.mp4")).unwrap();
        let cache = CompletedPreviews::default();
        assert!(cache.advance(2).is_empty());
        assert!(cache.retain(2, &active, CompletedPreviews::prepare(&active).unwrap()));
        let pending = CompletedPreviews::prepare(&building).unwrap();
        assert_eq!(prune_video_previews(&dir, 9), 1);
        assert!(!oldest.exists());
        assert!(next.exists());
        assert!(active.exists());
        assert!(building.exists());
        assert!(unrelated.exists());
        assert_eq!(prune_video_previews(&dir, 0), 1);
        assert!(active.exists());
        assert!(building.exists());
        assert_eq!(cache.advance(3), HashSet::from([dir.clone()]));
        assert!(!cache.retain(2, &building, pending));
        assert_eq!(prune_video_previews(&dir, 0), 2);
        assert!(unrelated.exists());
        assert!(dir.join("a5.mp4").is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("snippit_cache_test_{}_{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("test dir");
        dir
    }

    #[test]
    fn reclaims_only_stale_marked_preview_stages() {
        use crate::reversible_trim::StagingDir;

        let dir = test_dir("preview-stages");
        let target = dir.join("snippit-a0-deadbeef-fs.m4a");
        let mut abandoned = StagingDir::preview(&target).unwrap();
        let mut active = StagingDir::preview(&target).unwrap();
        let mut trim = StagingDir::new(&target).unwrap();
        let unmarked = dir.join(format!("{PREVIEW_STAGE_PREFIX}{}", uuid::Uuid::new_v4()));
        fs::create_dir(&unmarked).unwrap();
        for stage in [&mut abandoned, &mut active, &mut trim] {
            fs::write(stage.output(&target), b"partial preview").unwrap();
            stage.retain();
        }

        let abandoned_path = abandoned.path().to_owned();
        drop(abandoned);
        let now = SystemTime::now();
        assert_eq!(sweep_dir(&dir, now, MAX_AGE), 0);
        assert_eq!(sweep_dir(&dir, now + 2 * MAX_AGE, MAX_AGE), 1);
        assert!(!abandoned_path.exists());
        assert!(active.path().exists());
        drop(active);
        assert!(trim.path().exists());
        assert!(unmarked.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recognizes_only_its_own_artifacts() {
        for name in [
            "snippit-a1-1b9d927bff749269-fs.m4a",
            "snippit-a0-ff-fs.m4a",
            "snippit-chunk-4242-7.wav",
            "snippit-2pass-9a1f-0.log",
            "snippit-seq2pass-1f2e-0.log.mbtree",
        ] {
            assert!(is_temp_artifact(name), "{name} should be swept");
        }
        for name in [
            "clip.mp4",
            "notes.txt",
            "snippit_src.mp4",
            "snippit_mig_mtime_123",
            "snippit-a1.m4a",
            "snippit-chunk-1.txt",
            "snippit-chunk-my-recording.wav",
            "snippit-archive-fs.m4a",
            "snippit-2pass-notes",
            "snippit_export_backup",
        ] {
            assert!(!is_temp_artifact(name), "{name} must be left alone");
        }
    }

    #[test]
    fn sweeps_stale_artifacts_and_keeps_everything_else() {
        let dir = test_dir("stale");
        let stale_track = dir.join("snippit-a1-deadbeef-fs.m4a");
        let stale_chunk = dir.join("snippit-chunk-1-1.wav");
        let stale_dir = dir.join("snippit_export_1_42");
        let keep = dir.join("keep.txt");
        fs::write(&stale_track, b"x").expect("write track");
        fs::write(&stale_chunk, b"x").expect("write chunk");
        fs::create_dir(&stale_dir).expect("scratch dir");
        fs::write(stale_dir.join(SCRATCH_MARKER), []).unwrap();
        let other_dirs = [
            "snippit_export_backup",
            "snippit_import_1_42",
            "snippit-chunk-3-7.wav",
        ];
        for other in other_dirs {
            fs::create_dir(dir.join(other)).unwrap();
            fs::write(dir.join(other).join("keep"), b"mine").unwrap();
        }
        fs::write(&keep, b"x").expect("write keep");

        // A max_age of zero makes everything that matches stale.
        assert_eq!(sweep_dir(&dir, SystemTime::now(), Duration::ZERO), 3);
        assert!(!stale_track.exists());
        assert!(!stale_chunk.exists());
        assert!(!stale_dir.exists());
        for other in other_dirs {
            assert!(dir.join(other).join("keep").exists());
        }
        assert!(keep.exists(), "non-artifacts must survive the sweep");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_fresh_artifacts_for_the_cache_to_reuse() {
        let dir = test_dir("fresh");
        let fresh = dir.join("snippit-a0-deadbeef-fs.m4a");
        fs::write(&fresh, b"x").expect("write");

        assert_eq!(
            sweep_dir(&dir, SystemTime::now(), Duration::from_secs(3600)),
            0
        );
        assert!(fresh.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn removes_the_paths_one_session_created() {
        let dir = test_dir("session");
        let track = dir.join("snippit-a0-1234-fs.m4a");
        fs::write(&track, b"x").expect("write");

        let gone = dir.join("snippit-a0-gone-fs.m4a");
        assert_eq!(remove_paths(&[track.clone(), gone]), 1);
        assert!(!track.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_dir_is_not_an_error() {
        let missing = std::env::temp_dir().join("snippit_cache_test_never_created");
        assert_eq!(sweep_dir(&missing, SystemTime::now(), Duration::ZERO), 0);
    }
}
