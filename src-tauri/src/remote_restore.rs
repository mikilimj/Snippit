//! One inventory and metadata snapshot per restore selection.

use super::{
    apply_index_clip, current_identity, download_remote_index, emit_status, file_mtime_unix,
    open_library, probe_path, rclone_config_path, refresh_connection, remember_index_baseline,
    resolve_root, run_rclone, verified_connection, IndexClip, SyncEngine, VerifiedConnection,
};
use crate::{
    bundle, library, remote,
    reversible_trim::{self, Publication, StagingDir},
    setup, sync,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
};
use tauri::{Emitter, Manager};

const CONNECTION_CHANGED: &str = "The connection changed. Scan again before retrying.";

trait RestoreStore {
    fn inventory(&self) -> impl Future<Output = Result<Vec<remote::LsJsonEntry>, String>> + Send;
    fn metadata(&self) -> impl Future<Output = Result<Vec<IndexClip>, String>> + Send;
    fn is_current(&self) -> bool;
    fn restore_file(
        &self,
        entry: &remote::LsJsonEntry,
        metadata: Option<&IndexClip>,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

async fn restore_selection(
    store: &impl RestoreStore,
    rel_names: Vec<String>,
    should_stop: impl Fn() -> bool,
    progress: impl Fn(sync::SelectionProgress),
) -> Result<sync::SelectionReport, String> {
    let mut report = sync::SelectionReport::default();
    if rel_names.is_empty() || should_stop() {
        return Ok(report);
    }
    if !store.is_current() {
        report.stopped = Some(CONNECTION_CHANGED.into());
        return Ok(report);
    }
    let mut files = HashMap::new();
    for entry in store.inventory().await? {
        // A provider can expose duplicate names. A listing cannot identify
        // which duplicate a path-based download would select.
        let name = entry.path.clone();
        files
            .entry(name)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(entry));
    }
    if should_stop() {
        return Ok(report);
    }
    if !store.is_current() {
        report.stopped = Some(CONNECTION_CHANGED.into());
        return Ok(report);
    }
    let metadata: HashMap<_, _> = match store.metadata().await {
        Ok(items) => items
            .into_iter()
            .map(|item| (item.rel_path.clone(), item))
            .collect(),
        Err(error) => {
            report
                .warnings
                .push(format!("Recording details could not be restored: {error}"));
            HashMap::new()
        }
    };
    let mut seen = HashSet::new();
    for name in rel_names {
        if should_stop() {
            break;
        }
        if !store.is_current() {
            report.stopped = Some(CONNECTION_CHANGED.into());
            break;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let result = if bundle::safe_relative(&name).ok().as_deref() != Some(&name)
            || !setup::is_video_extension(Path::new(&name))
        {
            Err("Invalid remote recording name.".into())
        } else {
            match files.get(&name) {
                Some(Some(entry)) => store.restore_file(entry, metadata.get(&name)).await,
                Some(None) => Err("Multiple recordings have this name on the server.".into()),
                None => Err("The recording is missing on the server.".into()),
            }
        };
        match result {
            Ok(()) => report.completed.push(name),
            Err(error) => report.failed.push((name, error)),
        }
        progress(report.progress());
    }
    Ok(report)
}

pub(crate) async fn run(
    app: &tauri::AppHandle,
    rel_names: Vec<String>,
    binding: &str,
    job: &sync::SelectionJob<'_>,
    progress: impl Fn(sync::SelectionProgress),
) -> Result<sync::SelectionReport, String> {
    if job.should_stop() || rel_names.is_empty() {
        return Ok(sync::SelectionReport::default());
    }
    check_restore_binding(verified_connection(app), binding)?;
    let engine = app.state::<SyncEngine>();
    let _gate = engine.remote_gate.lock().await;
    if job.should_stop() {
        return Ok(sync::SelectionReport::default());
    }
    // A reconnect may have won the gate. Check before refreshing since that
    // helper can reconcile the current store's inventory.
    check_restore_binding(verified_connection(app), binding)?;
    let verified = check_restore_binding(Some(refresh_connection(app).await?), binding)?;
    let cfg = rclone_config_path(app)?;
    let store = RcloneRestore { app, verified, cfg };
    let report = restore_selection(&store, rel_names, || job.should_stop(), progress).await?;
    if !report.completed.is_empty() {
        let _ = app.emit("library-changed", ());
    }
    emit_status(app);
    Ok(report)
}

fn check_restore_binding(
    connection: Option<VerifiedConnection>,
    binding: &str,
) -> Result<VerifiedConnection, String> {
    connection
        .filter(|connection| connection.restore_binding() == binding)
        .ok_or_else(|| CONNECTION_CHANGED.to_owned())
}

struct RcloneRestore<'a> {
    app: &'a tauri::AppHandle,
    verified: VerifiedConnection,
    cfg: PathBuf,
}

impl RestoreStore for RcloneRestore<'_> {
    async fn inventory(&self) -> Result<Vec<remote::LsJsonEntry>, String> {
        let directory = remote::remote_dir(self.verified.base.as_deref(), "Clips");
        // SFTP calculates hashes by reading whole recordings on the host. Ask
        // for hashes only for the selected files, not for the entire store.
        let args = if self.verified.provider == "sftp" {
            remote::lsjson_args(&self.cfg, &directory)
        } else {
            remote::reconciliation_listing_args(&self.cfg, &directory, &self.verified.provider)
        };
        let json = run_rclone(self.app, args).await?;
        remote::file_listing(&json)
    }

    async fn metadata(&self) -> Result<Vec<IndexClip>, String> {
        let index = download_remote_index(
            self.app,
            &self.verified.root,
            self.verified.base.as_deref(),
            &self.cfg,
        )
        .await?;
        Ok(index.map(|index| index.clips).unwrap_or_default())
    }

    fn is_current(&self) -> bool {
        let engine = self.app.state::<SyncEngine>();
        engine.generation.load(std::sync::atomic::Ordering::SeqCst) == self.verified.generation
            && current_identity(self.app).as_deref() == Some(&self.verified.identity)
    }

    async fn restore_file(
        &self,
        entry: &remote::LsJsonEntry,
        metadata: Option<&IndexClip>,
    ) -> Result<(), String> {
        let rel = &entry.path;
        let identity = &self.verified.identity;
        let expected =
            u64::try_from(entry.size).map_err(|_| "The server recording size is unknown.")?;
        let clips = self.verified.root.join("Clips");
        let local = clips.join(rel);
        ensure_restore_parent(&clips, &local)?;
        let target = Publication::new(&local, []).map_err(|error| error.to_string())?;
        match local.symlink_metadata() {
            Ok(_) => {
                library::record_sync_conflict(&open_library(self.app)?, identity, rel)?;
                return Err("A local file occupies this path. Move it before retrying.".into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        let mut stage = StagingDir::new(&local).map_err(|error| error.to_string())?;
        let staged = stage.output(&local);
        let staged_path = staged.to_string_lossy();
        let remote_file =
            remote::remote_dir(self.verified.base.as_deref(), &format!("Clips/{rel}"));
        run_rclone(
            self.app,
            remote::download_args(&self.cfg, &remote_file, &staged_path),
        )
        .await?;
        let size = staged.metadata().map_err(|error| error.to_string())?.len();
        if size == 0 || size != expected {
            return Err("Downloaded size does not match the server listing.".into());
        }
        let revision = if self.verified.provider == "sftp" {
            let json = run_rclone(
                self.app,
                remote::recording_stat_args(&self.cfg, &remote_file, "sftp"),
            )
            .await?;
            let current = remote::recording_stat(&json)?;
            if rel.rsplit('/').next() != Some(current.path.as_str()) || current.size != entry.size {
                return Err(
                    "The server recording changed during restore. Scan again before retrying."
                        .into(),
                );
            }
            current.revision("sftp")
        } else {
            entry.revision(&self.verified.provider)
        };
        if let Some(revision) = &revision {
            let checksum = run_rclone(
                self.app,
                remote::checksum_args(&self.cfg, &staged_path, revision.kind),
            )
            .await?;
            if !revision.matches_checksum(&checksum) {
                return Err(
                    "The server recording changed during restore. Scan again before retrying."
                        .into(),
                );
            }
        }
        let current = refresh_connection(self.app).await?;
        if current.identity != *identity || current.generation != self.verified.generation {
            return Err(CONNECTION_CHANGED.into());
        }
        let meta = probe_path(self.app, &staged_path).await?;
        if !meta.duration_secs.is_finite() || meta.duration_secs <= 0.0 {
            return Err("Downloaded recording has no playable duration.".into());
        }
        let _edit = reversible_trim::FILE_EDIT.lock().await;
        let engine = self.app.state::<SyncEngine>();
        // Invalidation takes this mutex before bumping the generation. Holding
        // it through publication prevents a disconnected job from committing.
        let live = engine.verified.lock().unwrap();
        if !live.as_ref().is_some_and(|connection| {
            connection.generation == self.verified.generation && connection.identity == *identity
        }) || resolve_root(self.app)? != self.verified.root
        {
            return Err(CONNECTION_CHANGED.into());
        }
        let conn = library::open_db(&self.verified.root.join("library.db"))?;
        let path = local.to_string_lossy();
        bundle::publish_recording(&conn, &mut stage, &target, &staged, |tx| {
            if library::exclusion(tx, identity, rel)? == Some(true) {
                return Err("Server deletion is pending for this recording.".into());
            }
            let row = library::upsert_clip(tx, &path, &meta, None)?;
            if let Some(entry) = metadata {
                apply_index_clip(tx, row.id, entry)?;
            }
            library::sync_state_upsert(tx, identity, &path, size, file_mtime_unix(&staged), rel)?;
            sync::record_revision(tx, identity, rel, revision.as_ref())?;
            remember_index_baseline(tx, identity, &[(path.to_string(), rel.clone())])?;
            library::clear_sync_conflict(tx, identity, rel)
        })
    }
}

fn ensure_restore_parent(clips: &Path, file: &Path) -> Result<(), String> {
    let parent = file.parent().ok_or("Download destination has no parent.")?;
    for ancestor in parent
        .ancestors()
        .take_while(|path| path.starts_with(clips))
    {
        match ancestor.symlink_metadata() {
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("Unsafe download folder: {}", ancestor.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct FixtureStore {
        server: String,
        cfg: PathBuf,
        local: PathBuf,
        listings: AtomicUsize,
        indexes: AtomicUsize,
        current: AtomicBool,
        switch_during_download: bool,
    }

    impl FixtureStore {
        fn rclone(&self, args: Vec<String>) -> Result<String, String> {
            let result = Command::new(sync::test_sidecar("snippit-rclone"))
                .args(args)
                .output()
                .map_err(|error| error.to_string())?;
            if result.status.success() {
                Ok(String::from_utf8_lossy(&result.stdout).into_owned())
            } else {
                Err(String::from_utf8_lossy(&result.stderr).into_owned())
            }
        }
    }

    impl RestoreStore for FixtureStore {
        async fn inventory(&self) -> Result<Vec<remote::LsJsonEntry>, String> {
            self.listings.fetch_add(1, Ordering::SeqCst);
            remote::file_listing(&self.rclone(remote::lsjson_args(
                &self.cfg,
                &format!("{}/Clips", self.server),
            ))?)
        }

        async fn metadata(&self) -> Result<Vec<IndexClip>, String> {
            self.indexes.fetch_add(1, Ordering::SeqCst);
            let index = self.local.join("index.json");
            self.rclone(remote::download_args(
                &self.cfg,
                &format!("{}/library-index.json", self.server),
                index.to_str().unwrap(),
            ))?;
            let data = std::fs::read(index).map_err(|e| e.to_string())?;
            serde_json::from_slice::<crate::LibraryIndex>(&data)
                .map(|index| index.clips)
                .map_err(|e| e.to_string())
        }

        fn is_current(&self) -> bool {
            self.current.load(Ordering::SeqCst)
        }

        async fn restore_file(
            &self,
            entry: &remote::LsJsonEntry,
            metadata: Option<&IndexClip>,
        ) -> Result<(), String> {
            let final_path = self.local.join(&entry.path);
            let staged = final_path.with_extension("part");
            self.rclone(remote::download_args(
                &self.cfg,
                &format!("{}/Clips/{}", self.server, entry.path),
                staged.to_str().unwrap(),
            ))?;
            if self.switch_during_download {
                self.current.store(false, Ordering::SeqCst);
            }
            if !self.is_current() {
                std::fs::remove_file(staged).unwrap();
                return Err(CONNECTION_CHANGED.into());
            }
            assert_eq!(staged.metadata().unwrap().len(), entry.size as u64);
            assert_eq!(
                metadata.map(|item| item.rel_path.as_str()),
                Some(entry.path.as_str())
            );
            std::fs::rename(staged, final_path).map_err(|error| error.to_string())
        }
    }

    #[test]
    fn queued_restore_rejects_reconnect_before_listing() {
        let selected = VerifiedConnection {
            root: PathBuf::from("fixture-library"),
            provider: "sftp".into(),
            base: None,
            identity: "selected-account".into(),
            generation: 1,
        };
        let binding = selected.restore_binding();
        assert!(check_restore_binding(Some(selected.clone()), &binding).is_ok());

        let mut reconnected = selected;
        reconnected.generation += 1;
        assert!(check_restore_binding(Some(reconnected.clone()), &binding).is_err());
        reconnected.generation -= 1;
        reconnected.identity = "other-account".into();
        assert!(check_restore_binding(Some(reconnected), &binding).is_err());
    }

    #[test]
    fn restore_uses_one_inventory_and_index_per_job_and_can_retry_unfinished_files() {
        let fixture = StagingDir::new(&std::env::temp_dir().join("remote-restore-test")).unwrap();
        let cfg = fixture.path().join("rclone.conf");
        let server = fixture.path().join("server");
        let local = fixture.path().join("local");
        std::fs::write(&cfg, "[snippit]\ntype = local\n").unwrap();
        std::fs::create_dir_all(server.join("Clips")).unwrap();
        std::fs::create_dir(&local).unwrap();
        let names = ["a.mp4", "b.mp4", "c.mp4"];
        let clips: Vec<_> = names.iter().map(|name| {
            std::fs::write(server.join("Clips").join(name), name).unwrap();
            serde_json::json!({"relPath": name, "displayName": name, "favorite": false, "folders": [], "addedAt": 0})
        }).collect();
        std::fs::write(
            server.join("library-index.json"),
            serde_json::json!({"clips": clips}).to_string(),
        )
        .unwrap();
        let mut store = FixtureStore {
            server: format!("snippit:{}", server.display()),
            cfg,
            local,
            listings: AtomicUsize::new(0),
            indexes: AtomicUsize::new(0),
            current: AtomicBool::new(true),
            switch_during_download: false,
        };
        store.current.store(false, Ordering::SeqCst);
        let stale = tauri::async_runtime::block_on(restore_selection(
            &store,
            names.map(str::to_owned).to_vec(),
            || false,
            |_| {},
        ))
        .unwrap();
        assert_eq!(stale.stopped.as_deref(), Some(CONNECTION_CHANGED));
        assert_eq!(store.listings.load(Ordering::SeqCst), 0);
        assert_eq!(store.indexes.load(Ordering::SeqCst), 0);
        store.current.store(true, Ordering::SeqCst);
        let cancelled = AtomicBool::new(false);
        let report = tauri::async_runtime::block_on(restore_selection(
            &store,
            names.map(str::to_owned).to_vec(),
            || cancelled.load(Ordering::SeqCst),
            |update| {
                if update.checked == 1 {
                    cancelled.store(true, Ordering::SeqCst);
                }
            },
        ))
        .unwrap();
        assert_eq!(report.completed, ["a.mp4"]);
        assert_eq!(store.listings.load(Ordering::SeqCst), 1);
        assert_eq!(store.indexes.load(Ordering::SeqCst), 1);
        assert!(!store.local.join("b.mp4").exists());

        let remaining = vec!["b.mp4".into(), "c.mp4".into()];
        store.switch_during_download = true;
        let report = tauri::async_runtime::block_on(restore_selection(
            &store,
            remaining.clone(),
            || false,
            |_| {},
        ))
        .unwrap();
        assert!(report.completed.is_empty());
        assert_eq!(report.stopped.as_deref(), Some(CONNECTION_CHANGED));
        assert!(!store.local.join("b.mp4").exists());
        assert!(!store.local.join("b.part").exists());

        store.switch_during_download = false;
        store.current.store(true, Ordering::SeqCst);
        let report =
            tauri::async_runtime::block_on(restore_selection(&store, remaining, || false, |_| {}))
                .unwrap();
        assert_eq!(report.completed, ["b.mp4", "c.mp4"]);
        assert_eq!(store.listings.load(Ordering::SeqCst), 3);
        assert_eq!(store.indexes.load(Ordering::SeqCst), 3);
        for name in names {
            assert_eq!(
                std::fs::read(store.local.join(name)).unwrap(),
                name.as_bytes()
            );
        }
    }
}
