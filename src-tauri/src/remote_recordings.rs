//! Storage IO for the logical recording namespace and immutable upload objects.

use crate::remote::{self, LsJsonEntry, RecordingObject, RecordingRevision};
use std::future::Future;
use std::path::Path;

pub(crate) struct RcloneFailure {
    pub(crate) code: Option<i32>,
    pub(crate) message: String,
}

impl RcloneFailure {
    pub(crate) fn is_missing(&self) -> bool {
        matches!(self.code, Some(3 | 4))
    }
}

pub(crate) async fn inventory<F>(
    cfg: &Path,
    base: Option<&str>,
    provider: &str,
    hashes: bool,
    run: impl Fn(Vec<String>) -> F,
) -> Result<Vec<LsJsonEntry>, String>
where
    F: Future<Output = Result<String, RcloneFailure>>,
{
    let list = |folder| {
        let directory = remote::remote_dir(base, folder);
        if hashes {
            remote::reconciliation_listing_args(cfg, &directory, provider)
        } else {
            remote::lsjson_args(cfg, &directory)
        }
    };
    let legacy = run(list("Clips")).await.map_err(|error| error.message)?;
    let objects = match run(list(remote::RECORDING_OBJECTS)).await {
        Ok(json) => json,
        Err(error) if error.is_missing() => "[]".into(),
        Err(error) => return Err(error.message),
    };
    remote::recording_inventory(&legacy, &objects)
}

pub(crate) async fn downloaded_revision<F>(
    cfg: &Path,
    physical: &str,
    kind: &str,
    run: impl FnOnce(Vec<String>) -> F,
) -> Result<RecordingRevision, String>
where
    F: Future<Output = Result<String, String>>,
{
    let mut args = remote::checksum_args(cfg, physical, kind);
    args.push("--download".into());
    let hash = run(args).await?;
    hash.split_whitespace()
        .next()
        .and_then(|value| RecordingRevision::parse(kind, value))
        .ok_or_else(|| "The server recording did not return a valid checksum.".into())
}

/// Compare the algorithm recorded when the bytes were sent. An unavailable
/// checksum is an IO error, so it cannot make an unchanged clip a conflict.
pub(crate) async fn observe_revision<F>(
    cfg: &Path,
    base: Option<&str>,
    provider: &str,
    entry: &remote::LsJsonEntry,
    saved: Option<&str>,
    run: impl Fn(Vec<String>) -> F,
) -> Result<Option<RecordingRevision>, String>
where
    F: Future<Output = Result<String, String>>,
{
    let native = entry.revision(provider);
    let kind = saved
        .and_then(|key| key.split_once(':'))
        .map(|(kind, _)| kind)
        .or_else(|| {
            entry
                .expected_revision
                .as_ref()
                .map(|revision| revision.kind)
        });
    let Some(kind) = kind else {
        return Ok(native);
    };
    if native
        .as_ref()
        .is_some_and(|revision| revision.kind == kind)
    {
        return Ok(native);
    }
    let target = remote::remote_dir(base, &entry.storage_path());
    if kind != "sha256" && native.is_none() {
        let json = run(remote::recording_stat_args(cfg, &target, provider)).await?;
        let current = remote::recording_stat(&json)?;
        if current.size != entry.size {
            return Ok(None);
        }
        if let Some(revision) = current
            .revision(provider)
            .filter(|revision| revision.kind == kind)
        {
            return Ok(Some(revision));
        }
    }
    downloaded_revision(cfg, &target, kind, &run)
        .await
        .map(Some)
}

pub(crate) struct StagedRecording {
    pub(crate) object: RecordingObject,
    pub(crate) revision: RecordingRevision,
    pub(crate) size: u64,
}

pub(crate) async fn stage<F>(
    cfg: &Path,
    base: Option<&str>,
    provider: &str,
    relative: &str,
    input: &str,
    run: impl Fn(Vec<String>) -> F,
) -> Result<StagedRecording, String>
where
    F: Future<Output = Result<String, String>>,
{
    let object = RecordingObject::new();
    let physical = remote::remote_dir(base, &object.payload(relative));
    let size = Path::new(input)
        .metadata()
        .map_err(|error| error.to_string())?
        .len();
    if size == 0 {
        return Err("The source recording is empty.".into());
    }
    let mut args = remote::new_recording_args(cfg, input, &physical);
    // The marker is the publication boundary, so this private object does not
    // need a visible sibling .partial that announces a future destination.
    // Retry a failed upload with a fresh object, never as an update to this one.
    args.extend(["--inplace".into(), "--retries=1".into()]);
    run(args).await?;

    let json = run(remote::recording_stat_args(cfg, &physical, provider)).await?;
    let entry = remote::recording_stat(&json)?;
    let revision = match entry.revision(provider) {
        Some(revision) => revision,
        None => downloaded_revision(cfg, &physical, "sha256", &run).await?,
    };
    let checksum = run(remote::checksum_args(cfg, input, revision.kind)).await?;
    if u64::try_from(entry.size).ok() != Some(size) || !revision.matches_checksum(&checksum) {
        return Err("The uploaded bytes could not be verified.".into());
    }
    Ok(StagedRecording {
        object,
        revision,
        size,
    })
}

impl StagedRecording {
    pub(crate) fn publish_args(&self, cfg: &Path, base: Option<&str>, empty: &str) -> Vec<String> {
        let target = remote::remote_dir(base, &self.object.marker(self.size, &self.revision));
        let mut args = remote::new_recording_args(cfg, empty, &target);
        args.push("--retries=1".into());
        args
    }
}

pub(crate) async fn restore<F>(
    cfg: &Path,
    base: Option<&str>,
    provider: &str,
    entry: &LsJsonEntry,
    staged: &str,
    run: impl Fn(Vec<String>) -> F,
) -> Result<RecordingRevision, String>
where
    F: Future<Output = Result<String, String>>,
{
    let physical = remote::remote_dir(base, &entry.storage_path());
    run(remote::download_args(cfg, &physical, staged)).await?;
    let size = Path::new(staged)
        .metadata()
        .map_err(|error| error.to_string())?
        .len();
    if size == 0 || u64::try_from(entry.size).ok() != Some(size) {
        return Err("Downloaded size does not match the server listing.".into());
    }
    let expected = if let Some(expected) = &entry.expected_revision {
        Some(expected.clone())
    } else if provider == "sftp" {
        let json = run(remote::recording_stat_args(cfg, &physical, provider)).await?;
        let current = remote::recording_stat(&json)?;
        if entry.path.rsplit('/').next() != Some(current.path.as_str())
            || current.size != entry.size
        {
            return Err(
                "The server recording changed during restore. Scan again before retrying.".into(),
            );
        }
        current.revision(provider)
    } else {
        entry.revision(provider)
    };
    let kind = expected.as_ref().map_or("sha256", |revision| revision.kind);
    let output = run(remote::checksum_args(cfg, staged, kind)).await?;
    let observed = output
        .split_whitespace()
        .next()
        .and_then(|value| RecordingRevision::parse(kind, value))
        .ok_or("Could not verify the restored recording.")?;
    if expected.is_some_and(|revision| revision != observed) {
        return Err(
            "The server recording changed during restore. Scan again before retrying.".into(),
        );
    }
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        process::Command,
        time::{Duration, Instant},
    };

    fn run(args: Vec<String>) -> Result<String, RcloneFailure> {
        let output = Command::new(crate::sync::test_sidecar("snippit-rclone"))
            .args(args)
            .output()
            .unwrap();
        if output.status.success() {
            Ok(String::from_utf8(output.stdout).unwrap())
        } else {
            Err(RcloneFailure {
                code: output.status.code(),
                message: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
    }

    fn result(result: Result<String, RcloneFailure>) -> Result<String, String> {
        result.map_err(|error| error.message)
    }

    fn make_recording(path: &Path, color: &str) {
        let output = Command::new(crate::sync::test_sidecar("ffmpeg"))
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color={color}:s=64x64:d=1"),
                "-c:v",
                "libx264",
                "-threads",
                "1",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn assert_playable(path: &Path) {
        let output = Command::new(crate::sync::test_sidecar("ffprobe"))
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let meta =
            crate::probe::parse_ffprobe_json(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
        assert_eq!((meta.width, meta.height), (64, 64));
        assert!(meta.duration_secs > 0.0);
    }

    #[test]
    fn in_flight_upload_preserves_a_competing_legacy_create_and_both_restore() {
        let fixture = crate::reversible_trim::StagingDir::new(
            &std::env::temp_dir().join("snippit-a5-create-race"),
        )
        .unwrap();
        let root = fixture.path();
        let clips = root.join("store/Snippit/Clips");
        fs::create_dir_all(&clips).unwrap();
        let physical_objects = root.join("store/Snippit").join(remote::RECORDING_OBJECTS);
        let cfg = root.join("rclone.conf");
        fs::write(
            &cfg,
            format!(
                "[snippit]\ntype = alias\nremote = {}\n",
                root.join("store").display()
            ),
        )
        .unwrap();
        let source = root.join("input.mp4");
        make_recording(&source, "blue");
        let mut uploaded = fs::read(&source).unwrap();
        // An MP4 free box makes the transfer long enough to reliably observe
        // rclone staging the recording while retaining real playable media.
        let padding = (4 << 20) - uploaded.len();
        uploaded.extend(u32::try_from(padding).unwrap().to_be_bytes());
        uploaded.extend(b"free");
        uploaded.resize(4 << 20, b'A');
        fs::write(&source, &uploaded).unwrap();
        let marker = root.join("empty");
        fs::write(&marker, []).unwrap();
        let canonical = clips.join("a.mp4");
        let competing_source = root.join("competing-input.mp4");
        make_recording(&competing_source, "red");
        let competing = fs::read(&competing_source).unwrap();

        let before = tauri::async_runtime::block_on(inventory(
            &cfg,
            None,
            "hashless-fixture",
            false,
            |args| std::future::ready(run(args)),
        ))
        .unwrap();
        assert!(
            before.is_empty(),
            "a legacy-only store remains discoverable"
        );

        let competitor = std::thread::spawn({
            let (store, canonical, bytes) = (
                physical_objects.clone(),
                canonical.clone(),
                competing.clone(),
            );
            move || {
                let deadline = Instant::now() + Duration::from_secs(8);
                loop {
                    let writing =
                        fs::read_dir(&store)
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|entry| {
                                fs::read_dir(entry.path().join("payload"))
                                    .into_iter()
                                    .flatten()
                                    .flatten()
                                    .any(|file| {
                                        file.metadata().is_ok_and(|meta| {
                                            meta.len() > 0 && meta.len() < 4 << 20
                                        })
                                    })
                            });
                    if writing {
                        use std::io::Write;
                        fs::File::create_new(&canonical)
                            .unwrap()
                            .write_all(&bytes)
                            .unwrap();
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "did not observe in-flight payload"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        tauri::async_runtime::block_on(async {
            let staged = stage(
                &cfg,
                None,
                "hashless-fixture",
                "a.mp4",
                source.to_str().unwrap(),
                |mut args| {
                    if args.iter().any(|arg| arg == "copyto") {
                        args.push("--bwlimit=1M".into());
                    }
                    std::future::ready(result(run(args)))
                },
            )
            .await
            .unwrap();
            competitor.join().unwrap();
            assert_eq!(fs::read(&canonical).unwrap(), competing);
            let list = || {
                inventory(&cfg, None, "hashless-fixture", false, |args| {
                    std::future::ready(run(args))
                })
            };
            assert_eq!(
                list().await.unwrap().len(),
                1,
                "interrupted stage must be invisible"
            );
            result(run(staged.publish_args(
                &cfg,
                None,
                marker.to_str().unwrap(),
            )))
            .unwrap();
            let raced = list().await.unwrap();
            assert_eq!(
                raced.iter().filter(|entry| entry.path == "a.mp4").count(),
                2
            );

            let diff = crate::sync::storage_diff(
                "hashless-fixture",
                &[],
                &raced,
                &[],
                &Default::default(),
                &Default::default(),
            );
            assert_eq!(diff.conflicts, ["a.mp4"]);

            // The UI holds the ambiguous logical path. Renaming the legacy
            // object resolves it, and both physical copies remain restorable.
            fs::rename(&canonical, clips.join("competing.mp4")).unwrap();
            let discovered = list().await.unwrap();
            let saved = discovered
                .iter()
                .find(|entry| entry.path == "a.mp4")
                .unwrap();
            let legacy = discovered
                .iter()
                .find(|entry| entry.path == "competing.mp4")
                .unwrap();
            let saved_key = staged.revision.key();
            assert!(saved_key.starts_with("sha256:"));
            let observed = observe_revision(
                &cfg,
                None,
                "hashless-fixture",
                saved,
                Some(&saved_key),
                |args| std::future::ready(result(run(args))),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(observed, staged.revision);

            for (recording, expected) in [(saved, &uploaded), (legacy, &competing)] {
                let restored = root.join(format!("restored-{}", recording.path));
                let revision = restore(
                    &cfg,
                    None,
                    "hashless-fixture",
                    recording,
                    restored.to_str().unwrap(),
                    |args| std::future::ready(result(run(args))),
                )
                .await
                .unwrap();
                assert_eq!(fs::read(&restored).unwrap(), *expected);
                assert_playable(&restored);
                if recording.object_id.is_some() {
                    assert_eq!(revision, staged.revision);
                }
            }

            // Simulate an interrupted upload and a new process retrying with
            // a new object for the same recording. Only the completed one is visible.
            let uncommitted = stage(
                &cfg,
                None,
                "hashless-fixture",
                "normal.mp4",
                competing_source.to_str().unwrap(),
                |args| std::future::ready(result(run(args))),
            )
            .await
            .unwrap();
            let retry = stage(
                &cfg,
                None,
                "hashless-fixture",
                "normal.mp4",
                competing_source.to_str().unwrap(),
                |args| std::future::ready(result(run(args))),
            )
            .await
            .unwrap();
            assert_ne!(uncommitted.object.id, retry.object.id);
            result(run(retry.publish_args(
                &cfg,
                None,
                marker.to_str().unwrap(),
            )))
            .unwrap();
            let normal = list()
                .await
                .unwrap()
                .into_iter()
                .filter(|entry| entry.path == "normal.mp4")
                .collect::<Vec<_>>();
            assert_eq!(normal.len(), 1);
            let restored = root.join("normal-restored.mp4");
            restore(
                &cfg,
                None,
                "hashless-fixture",
                &normal[0],
                restored.to_str().unwrap(),
                |args| std::future::ready(result(run(args))),
            )
            .await
            .unwrap();
            assert_eq!(fs::read(&restored).unwrap(), competing);
            assert_playable(&restored);

            // A hashless verification error yields no match decision. A
            // same-size different payload yields a real digest mismatch.
            let error = observe_revision(
                &cfg,
                None,
                "hashless-fixture",
                saved,
                Some(&saved_key),
                |_| std::future::ready(Err("offline".to_owned())),
            )
            .await
            .unwrap_err();
            assert_eq!(error, "offline");
            fs::write(
                root.join("store/Snippit").join(saved.storage_path()),
                vec![b'B'; uploaded.len()],
            )
            .unwrap();
            let changed = observe_revision(
                &cfg,
                None,
                "hashless-fixture",
                saved,
                Some(&saved_key),
                |args| std::future::ready(result(run(args))),
            )
            .await
            .unwrap()
            .unwrap();
            assert_ne!(changed, staged.revision);
            let failed_restore = restore(
                &cfg,
                None,
                "hashless-fixture",
                saved,
                root.join("bad.mp4").to_str().unwrap(),
                |args| std::future::ready(result(run(args))),
            )
            .await
            .unwrap_err();
            assert!(failed_restore.contains("changed"));
        });
    }
}
