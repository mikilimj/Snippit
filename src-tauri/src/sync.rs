//! Pure sync planning logic: which files need uploading (disk vs sync_state)
//! and local-vs-remote diffing. The IO-driving engine lives in lib.rs.

use crate::library::SyncRow;
use crate::remote::{LsJsonEntry, RecordingRevision, RemoteFile};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDiff {
    pub remote_only: Vec<RemoteFile>,
    pub local_only: Vec<String>,
    pub conflicts: Vec<String>,
}

#[derive(Default)]
pub(crate) struct SelectionJobs(Mutex<HashMap<String, Arc<AtomicBool>>>);

impl SelectionJobs {
    pub(crate) fn start(&self, id: String) -> Result<SelectionJob<'_>, String> {
        let mut jobs = self.0.lock().unwrap();
        if uuid::Uuid::parse_str(&id).is_err() || jobs.contains_key(&id) {
            return Err("Invalid or duplicated storage job ID.".into());
        }
        let stopped = Arc::new(AtomicBool::new(false));
        jobs.insert(id.clone(), stopped.clone());
        Ok(SelectionJob {
            jobs: self,
            id,
            stopped,
        })
    }

    pub(crate) fn stop(&self, id: &str) {
        if let Some(stopped) = self.0.lock().unwrap().get(id) {
            stopped.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) struct SelectionJob<'a> {
    jobs: &'a SelectionJobs,
    id: String,
    stopped: Arc<AtomicBool>,
}

impl SelectionJob<'_> {
    pub(crate) fn should_stop(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

impl Drop for SelectionJob<'_> {
    fn drop(&mut self) {
        self.jobs.0.lock().unwrap().remove(&self.id);
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SelectionProgress {
    pub(crate) checked: usize,
    pub(crate) completed: usize,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SelectionReport {
    pub(crate) completed: Vec<String>,
    pub(crate) failed: Vec<(String, String)>,
    pub(crate) warnings: Vec<String>,
    pub(crate) stopped: Option<String>,
}

impl SelectionReport {
    pub(crate) fn progress(&self) -> SelectionProgress {
        SelectionProgress {
            checked: self.completed.len() + self.failed.len(),
            completed: self.completed.len(),
        }
    }
}

pub(crate) enum SelectionFile {
    Completed(String, Option<String>),
    Failed(String, String),
    Stop(Option<String>),
}

pub(crate) async fn upload_selection<T, F: std::future::Future<Output = SelectionFile>>(
    files: impl IntoIterator<Item = T>,
    job: &SelectionJob<'_>,
    upload: impl Fn(T) -> F,
    progress: impl Fn(SelectionProgress),
) -> SelectionReport {
    let mut report = SelectionReport::default();
    for file in files {
        if job.should_stop() {
            break;
        }
        match upload(file).await {
            SelectionFile::Completed(name, note) => {
                report.completed.push(name);
                report.warnings.extend(note);
            }
            SelectionFile::Failed(name, error) => report.failed.push((name, error)),
            SelectionFile::Stop(reason) => {
                report.stopped = reason;
                break;
            }
        }
        progress(report.progress());
    }
    report
}

/// Path of `file` relative to `clips_dir`, `/`-separated (remote naming is
/// uniform across platforms). None when the file is outside Clips/.
pub fn rel_name(clips_dir: &Path, file: &Path) -> Option<String> {
    let rel = file.strip_prefix(clips_dir).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    Some(parts.join("/"))
}

pub(crate) fn selected_files(
    clips_dir: &Path,
    names: &[String],
) -> Result<Vec<(String, std::path::PathBuf)>, String> {
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for name in names {
        let rel = crate::bundle::safe_relative(name)?;
        if rel != *name {
            return Err(format!("Use a normalized relative clip name: {name}."));
        }
        let path = clips_dir.join(&rel);
        if !crate::setup::is_video_extension(&path) || !regular_clip_path(clips_dir, &path) {
            return Err(format!("Selected recording is unavailable: {rel}."));
        }
        if seen.insert(rel.clone()) {
            selected.push((rel, path));
        }
    }
    Ok(selected)
}

pub(crate) fn regular_clip_path(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
        && path.symlink_metadata().is_ok_and(|meta| meta.is_file())
        && path
            .ancestors()
            .skip(1)
            .take_while(|p| p.starts_with(root))
            .all(|p| p.symlink_metadata().is_ok_and(|meta| meta.is_dir()))
        && !crate::reversible_trim::is_staged(path)
}

pub(crate) fn may_upload(exclusion: Option<bool>, explicit: bool) -> bool {
    match exclusion {
        None => true,
        Some(pending) => !pending && explicit,
    }
}

pub(crate) fn init_storage_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_recording_revisions (
            identity TEXT NOT NULL,
            name TEXT NOT NULL,
            revision TEXT NOT NULL,
            PRIMARY KEY (identity, name)
        );
        CREATE TABLE IF NOT EXISTS sync_delete_targets (
            identity TEXT NOT NULL,
            name TEXT NOT NULL,
            paths TEXT NOT NULL,
            PRIMARY KEY (identity, name)
        );
        CREATE TABLE IF NOT EXISTS local_shrink_policy (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            percent INTEGER NOT NULL,
            enabled_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS local_shrink_candidates (
            clip_id INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
            file_version INTEGER NOT NULL,
            enabled_at INTEGER NOT NULL
        );",
    )
    .map_err(|error| error.to_string())
}

pub(crate) fn record_delete_target(
    conn: &Connection,
    identity: &str,
    name: &str,
    paths: &[String],
) -> Result<(), String> {
    let json = serde_json::to_string(paths).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO sync_delete_targets VALUES (?1, ?2, ?3)
         ON CONFLICT(identity, name) DO UPDATE SET paths = excluded.paths",
        params![identity, name, json],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

pub(crate) fn delete_target(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<Option<Vec<String>>, String> {
    let json: Option<String> = conn
        .query_row(
            "SELECT paths FROM sync_delete_targets WHERE identity = ?1 AND name = ?2",
            params![identity, name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    json.map(|json| serde_json::from_str(&json).map_err(|error| error.to_string()))
        .transpose()
}

pub(crate) fn clear_delete_target(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_delete_targets WHERE identity = ?1 AND name = ?2",
        params![identity, name],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

pub(crate) fn record_revision(
    conn: &Connection,
    identity: &str,
    name: &str,
    revision: Option<&RecordingRevision>,
) -> Result<(), String> {
    match revision {
        Some(revision) => conn.execute(
            "INSERT INTO sync_recording_revisions VALUES (?1, ?2, ?3)
             ON CONFLICT (identity, name) DO UPDATE SET revision = excluded.revision",
            params![identity, name, revision.key()],
        ),
        None => conn.execute(
            "DELETE FROM sync_recording_revisions WHERE identity = ?1 AND name = ?2",
            params![identity, name],
        ),
    }
    .map(|_| ())
    .map_err(|error| error.to_string())
}

pub(crate) fn recorded_revisions(
    conn: &Connection,
    identity: &str,
) -> Result<HashMap<String, String>, String> {
    let mut statement = conn
        .prepare("SELECT name, revision FROM sync_recording_revisions WHERE identity = ?1")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([identity], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|error| error.to_string())?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(|error| error.to_string())
}

pub(crate) fn revision_matches(
    recorded: Option<&String>,
    observed: Option<&RecordingRevision>,
) -> bool {
    recorded
        .zip(observed)
        .is_some_and(|(stored, current)| *stored == current.key())
}

pub(crate) fn storage_diff(
    provider: &str,
    local: &[(String, u64, i64)],
    entries: &[LsJsonEntry],
    ledger: &[SyncRow],
    recorded: &HashMap<String, String>,
    indexed_names: &HashSet<String>,
) -> SyncDiff {
    fn lookup(provider: &str, name: &str) -> String {
        if provider == "dropbox" {
            name.to_lowercase()
        } else {
            name.to_owned()
        }
    }

    let mut by_remote_name: HashMap<_, Vec<_>> = HashMap::new();
    for entry in entries {
        by_remote_name
            .entry(lookup(provider, &entry.path))
            .or_default()
            .push(entry);
    }
    let local_by_name: HashMap<_, _> = ledger
        .iter()
        .map(|row| (row.remote_name.as_str(), row))
        .collect();
    let mut result = SyncDiff {
        conflicts: Vec::new(),
        local_only: Vec::new(),
        remote_only: Vec::new(),
    };
    let mut matched = HashSet::new();
    let mut shown = HashSet::new();
    let mut conflicts = HashSet::new();
    for (name, size, mtime) in local {
        let key = lookup(provider, name);
        let Some(remote) = by_remote_name.get(&key) else {
            result.local_only.push(name.clone());
            continue;
        };
        matched.insert(key);
        let current = match remote.as_slice() {
            [entry] if entry.path == *name => entry.revision(provider),
            _ => None,
        };
        if indexed_names.contains(name)
            && local_by_name
                .get(name.as_str())
                .is_some_and(|row| row.size_bytes == *size && row.mtime == *mtime)
            && revision_matches(recorded.get(name), current.as_ref())
        {
            continue;
        }
        result.local_only.push(name.clone());
        if conflicts.insert(name.as_str()) {
            result.conflicts.push(name.clone());
        }
        for entry in remote {
            if shown.insert(entry.path.as_str()) {
                result.remote_only.push(entry.as_remote_file());
            }
            if conflicts.insert(entry.path.as_str()) {
                result.conflicts.push(entry.path.clone());
            }
        }
    }
    for entry in entries {
        let key = lookup(provider, &entry.path);
        if !matched.contains(&key) && shown.insert(entry.path.as_str()) {
            result.remote_only.push(entry.as_remote_file());
            if by_remote_name
                .get(&key)
                .is_some_and(|group| group.len() > 1)
                && conflicts.insert(entry.path.as_str())
            {
                result.conflicts.push(entry.path.clone());
            }
        }
    }
    result
}

fn timestamp(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

pub(crate) fn configure_local_shrink(conn: &Connection, percent: Option<u8>) -> Result<(), String> {
    match percent {
        Some(percent) => {
            let now = timestamp(SystemTime::now()).ok_or("The current recording policy time is unavailable.")?;
            conn.execute(
                "INSERT INTO local_shrink_policy VALUES (1, ?1, ?2)
                 ON CONFLICT(singleton) DO UPDATE SET percent = excluded.percent, enabled_at = excluded.enabled_at
                 WHERE percent != excluded.percent",
                params![percent, now],
            )
        }
        None => conn.execute("DELETE FROM local_shrink_policy WHERE singleton = 1", []),
    }.map(|_| ()).map_err(|error| error.to_string())
}

pub(crate) fn record_shrink_eligibility(
    conn: &Connection,
    clip_id: i64,
    version: i64,
    percent: u8,
    created: SystemTime,
) -> Result<(), String> {
    if let Some(created) = timestamp(created) {
        conn.execute(
            "INSERT OR IGNORE INTO local_shrink_candidates
             SELECT ?1, ?2, enabled_at FROM local_shrink_policy
             WHERE singleton = 1 AND percent = ?3 AND enabled_at < ?4",
            params![clip_id, version, percent, created],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(crate) fn shrink_eligible(
    conn: &Connection,
    path: &str,
    version: i64,
    percent: u8,
) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT candidate.clip_id FROM local_shrink_candidates AS candidate
         JOIN clips ON clips.id = candidate.clip_id
         JOIN local_shrink_policy AS policy ON policy.enabled_at = candidate.enabled_at
         WHERE clips.path = ?1 AND candidate.file_version = ?2 AND policy.percent = ?3",
        params![path, version, percent],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| error.to_string())
}

pub(crate) fn consume_shrink_eligibility(conn: &Connection, clip_id: i64) -> Result<(), String> {
    conn.execute(
        "DELETE FROM local_shrink_candidates WHERE clip_id = ?1",
        [clip_id],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

#[cfg(test)]
pub(crate) fn test_sidecar(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "binaries/{name}-{}{}",
        env!("TAURI_ENV_TARGET_TRIPLE"),
        std::env::consts::EXE_SUFFIX,
    ))
}

/// Local files needing upload: not in sync_state, or size/mtime changed since
/// the recorded upload. Order follows `local` input order.
pub fn plan_uploads(local: &[(String, u64, i64)], state: &[SyncRow]) -> Vec<String> {
    let by_path: HashMap<&str, &SyncRow> = state.iter().map(|r| (r.path.as_str(), r)).collect();
    local
        .iter()
        .filter(|(path, size, mtime)| match by_path.get(path.as_str()) {
            Some(r) => r.size_bytes != *size || r.mtime != *mtime,
            None => true,
        })
        .map(|(path, _, _)| path.clone())
        .collect()
}

/// Groups by relative path: remote files with no local counterpart, and local
/// rel-names with no remote counterpart.
pub fn diff(local_rels: &[(String, u64, i64)], remote: &[RemoteFile]) -> SyncDiff {
    let local_set: HashSet<&str> = local_rels.iter().map(|(p, _, _)| p.as_str()).collect();
    let remote_set: HashSet<&str> = remote.iter().map(|r| r.path.as_str()).collect();
    SyncDiff {
        conflicts: Vec::new(),
        remote_only: remote
            .iter()
            .filter(|r| !local_set.contains(r.path.as_str()))
            .cloned()
            .collect(),
        local_only: local_rels
            .iter()
            .filter(|(p, _, _)| !remote_set.contains(p.as_str()))
            .map(|(p, _, _)| p.clone())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::SyncRow;
    use crate::remote::RemoteFile;
    use std::path::Path;

    fn row(path: &str, size: u64, mtime: i64) -> SyncRow {
        SyncRow {
            path: path.into(),
            size_bytes: size,
            mtime,
            remote_name: "x".into(),
            uploaded_at: 1,
        }
    }

    #[test]
    fn shrink_policy_grants_one_version_of_new_live_recordings() {
        use std::time::Duration;

        let stage = crate::reversible_trim::StagingDir::new(
            &std::env::temp_dir().join("shrink-eligibility-test"),
        )
        .unwrap();
        let database = stage.path().join("library.db");
        let conn = Connection::open(&database).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
            CREATE TABLE clips (id INTEGER PRIMARY KEY, path TEXT);
            INSERT INTO clips VALUES (1, 'old.mp4'), (2, 'new.mp4'), (3, 'protected.mp4');",
        )
        .unwrap();
        init_storage_schema(&conn).unwrap();
        let existing = SystemTime::now() - Duration::from_secs(60);
        configure_local_shrink(&conn, Some(50)).unwrap();
        let arrived = SystemTime::now() + Duration::from_secs(1);
        record_shrink_eligibility(&conn, 1, 100, 50, existing).unwrap();
        record_shrink_eligibility(&conn, 2, 200, 50, arrived).unwrap();
        assert_eq!(shrink_eligible(&conn, "old.mp4", 100, 50).unwrap(), None);
        assert_eq!(
            shrink_eligible(&conn, "protected.mp4", 300, 50).unwrap(),
            None
        );
        assert_eq!(shrink_eligible(&conn, "new.mp4", 201, 50).unwrap(), None);
        drop(conn);

        let conn = Connection::open(&database).unwrap();
        assert_eq!(shrink_eligible(&conn, "new.mp4", 200, 50).unwrap(), Some(2));
        configure_local_shrink(&conn, Some(50)).unwrap();
        assert_eq!(shrink_eligible(&conn, "new.mp4", 200, 50).unwrap(), Some(2));
        consume_shrink_eligibility(&conn, 2).unwrap();
        assert_eq!(shrink_eligible(&conn, "new.mp4", 200, 50).unwrap(), None);
        record_shrink_eligibility(&conn, 2, 200, 50, arrived).unwrap();
        configure_local_shrink(&conn, Some(25)).unwrap();
        assert_eq!(shrink_eligible(&conn, "new.mp4", 200, 25).unwrap(), None);
        configure_local_shrink(&conn, Some(50)).unwrap();
        assert_eq!(shrink_eligible(&conn, "new.mp4", 200, 50).unwrap(), None);
    }

    #[test]
    fn revision_is_for_remote_bytes_and_detects_a_second_writer() {
        use crate::remote;
        use std::process::Command;

        let fixture = crate::reversible_trim::StagingDir::new(
            &std::env::temp_dir().join("remote-revision-test"),
        )
        .unwrap();
        let cfg = fixture.path().join("rclone.conf");
        std::fs::write(&cfg, "[snippit]\ntype = local\n").unwrap();
        let server = fixture.path().join("server");
        std::fs::create_dir(&server).unwrap();
        let first = fixture.path().join("compressed.mp4");
        let second = fixture.path().join("other-take.mp4");
        std::fs::write(&first, b"small encoded recording").unwrap();
        std::fs::write(&second, b"other recorded clip here").unwrap();
        let folder = format!("snippit:{}", server.display());
        let target = format!("{folder}/a.mp4");
        let run = |args: Vec<String>| {
            let result = Command::new(test_sidecar("snippit-rclone"))
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap()
        };
        run(remote::new_recording_args(
            &cfg,
            first.to_str().unwrap(),
            &target,
        ));
        let list = || {
            remote::file_listing(&run(remote::reconciliation_listing_args(
                &cfg, &folder, "sftp",
            )))
            .unwrap()
        };
        let mut state = row("a.mp4", 9_000, 10);
        state.remote_name = "a.mp4".into();
        let local = [("a.mp4".into(), 9_000, 10)];
        let indexed = HashSet::from(["a.mp4".into()]);
        let conn = Connection::open_in_memory().unwrap();
        init_storage_schema(&conn).unwrap();
        let ledger = [state];
        let first_rev = list()[0].revision("sftp").unwrap();
        assert!(first_rev.matches_checksum(&run(remote::checksum_args(
            &cfg,
            first.to_str().unwrap(),
            first_rev.kind
        ))));
        assert_eq!(
            storage_diff("sftp", &local, &list(), &ledger, &HashMap::new(), &indexed).conflicts,
            ["a.mp4"]
        );
        record_revision(&conn, "fixture", "a.mp4", Some(&first_rev)).unwrap();
        let saved = recorded_revisions(&conn, "fixture").unwrap();
        assert!(
            storage_diff("sftp", &local, &list(), &ledger, &saved, &indexed)
                .conflicts
                .is_empty()
        );

        let mut explicit = remote::copyto_args(&cfg, second.to_str().unwrap(), &target);
        explicit.push("--ignore-times".into());
        run(explicit);
        // A concurrent destination found by rclone itself is carried forward.
        run(remote::new_recording_args(
            &cfg,
            first.to_str().unwrap(),
            &target,
        ));
        assert_eq!(
            std::fs::read(server.join("a.mp4")).unwrap(),
            std::fs::read(&second).unwrap()
        );
        let changed = list();
        let diff = storage_diff("sftp", &local, &changed, &ledger, &saved, &indexed);
        assert_eq!(diff.conflicts, ["a.mp4"]);
        assert_eq!(diff.local_only, ["a.mp4"]);
        assert_eq!(diff.remote_only[0].path, "a.mp4");
        record_revision(
            &conn,
            "fixture",
            "a.mp4",
            changed[0].revision("sftp").as_ref(),
        )
        .unwrap();
        let resolved = recorded_revisions(&conn, "fixture").unwrap();
        assert!(
            storage_diff("sftp", &local, &changed, &ledger, &resolved, &indexed)
                .conflicts
                .is_empty()
        );
        assert!(recorded_revisions(&conn, "another account")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn upload_selection_can_stop_at_one_file_and_retry_the_others() {
        use crate::remote;
        use std::process::Command;

        let fixture = crate::reversible_trim::StagingDir::new(
            &std::env::temp_dir().join("upload-selection-test"),
        )
        .unwrap();
        let cfg = fixture.path().join("rclone.conf");
        let server = fixture.path().join("server");
        std::fs::write(&cfg, "[snippit]\ntype = local\n").unwrap();
        let names = ["a.mp4", "b.mp4", "c.mp4"];
        for name in names {
            std::fs::write(fixture.path().join(name), name).unwrap();
        }
        let upload = |name: &'static str| {
            let from = fixture.path().join(name);
            let to = format!("snippit:{}/{name}", server.display());
            let result = Command::new(test_sidecar("snippit-rclone"))
                .args(remote::new_recording_args(
                    &cfg,
                    from.to_str().unwrap(),
                    &to,
                ))
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            std::future::ready(SelectionFile::Completed(name.into(), None))
        };
        let jobs = SelectionJobs::default();
        let id = uuid::Uuid::new_v4().to_string();
        let other_id = uuid::Uuid::new_v4().to_string();
        let job = jobs.start(id.clone()).unwrap();
        let independent = jobs.start(other_id).unwrap();
        let report =
            tauri::async_runtime::block_on(upload_selection(names, &job, upload, |update| {
                if update.checked == 1 {
                    jobs.stop(&id);
                }
            }));
        assert_eq!(report.completed, ["a.mp4"]);
        assert!(server.join("a.mp4").is_file());
        assert!(!server.join("b.mp4").exists());
        assert!(!independent.should_stop());
        let report = tauri::async_runtime::block_on(upload_selection(
            ["b.mp4", "c.mp4"],
            &independent,
            upload,
            |_| {},
        ));
        assert_eq!(report.completed, ["b.mp4", "c.mp4"]);
        assert_eq!(std::fs::read_dir(server).unwrap().count(), 3);
    }

    #[test]
    fn rel_name_strips_clips_dir_and_uses_forward_slashes() {
        let clips = Path::new("/root/Clips");
        assert_eq!(
            rel_name(clips, Path::new("/root/Clips/a.mp4")).unwrap(),
            "a.mp4"
        );
        assert_eq!(
            rel_name(clips, Path::new("/root/Clips/sub/b.mp4")).unwrap(),
            "sub/b.mp4"
        );
        assert_eq!(rel_name(clips, Path::new("/elsewhere/c.mp4")), None);
    }

    #[test]
    fn plan_uploads_picks_new_and_changed_files_only() {
        let local = vec![
            ("/r/Clips/same.mp4".to_string(), 100u64, 10i64),
            ("/r/Clips/grown.mp4".to_string(), 300, 10),
            ("/r/Clips/new.mp4".to_string(), 50, 5),
        ];
        let state = vec![
            row("/r/Clips/same.mp4", 100, 10),
            row("/r/Clips/grown.mp4", 100, 10),
        ];
        let planned = plan_uploads(&local, &state);
        assert_eq!(
            planned,
            vec![
                "/r/Clips/grown.mp4".to_string(),
                "/r/Clips/new.mp4".to_string()
            ]
        );
    }

    #[test]
    fn selected_upload_has_no_implicit_directory_scan() {
        let root = std::env::temp_dir().join(format!("selected-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("selected.mp4"), b"one").unwrap();
        std::fs::write(root.join("unselected.mp4"), b"two").unwrap();
        let chosen =
            selected_files(&root, &["selected.mp4".into(), "selected.mp4".into()]).unwrap();
        assert_eq!(chosen, [("selected.mp4".into(), root.join("selected.mp4"))]);
        assert!(selected_files(&root, &[]).unwrap().is_empty());
        assert!(selected_files(&root, &["selected.mp4".into(), "missing.mp4".into()]).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn diff_groups_by_relative_path() {
        let local = vec![
            ("both.mp4".to_string(), 1u64, 1i64),
            ("localonly.mp4".to_string(), 2, 2),
        ];
        let remote = vec![
            RemoteFile {
                path: "both.mp4".into(),
                size: 1,
                mod_time: 1,
                recording_object: None,
            },
            RemoteFile {
                path: "sub/remoteonly.mp4".into(),
                size: 3,
                mod_time: 3,
                recording_object: None,
            },
        ];
        let d = diff(&local, &remote);
        assert_eq!(d.remote_only.len(), 1);
        assert_eq!(d.remote_only[0].path, "sub/remoteonly.mp4");
        assert_eq!(d.local_only, vec!["localonly.mp4".to_string()]);
    }
}
