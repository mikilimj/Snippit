//! Temp-directory hygiene.
//!
//! The app drops work files in the OS temp dir: extracted preview-audio tracks
//! (`snippit-a<idx>-<hash>-fs.m4a`), per-chunk WAVs (`snippit-chunk-<pid>-<seq>.wav`),
//! two-pass encode logs and the scratch dirs of export/import/bundle runs. They
//! are keyed by content so re-opening a clip can reuse them, which means nothing
//! removes them while the app runs — and close-to-tray means most sessions never
//! reach a clean exit either. Left alone, /tmp accumulates a copy of every audio
//! track of every clip ever previewed.
//!
//! Two halves, because either one alone leaks: a startup sweep deletes stale
//! leftovers (the crash/kill case), and a clean exit deletes the artifacts the
//! running session created. The sweep only ever touches names this app makes, so
//! a user's own files in the temp dir are never at risk.

use std::path::{Path, PathBuf};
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
    use std::fs;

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
