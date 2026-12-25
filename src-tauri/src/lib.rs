pub mod bundle;
mod cache;
pub mod export;
pub mod library;
pub mod media;
mod media_server;
pub mod probe;
pub mod relocate;
pub mod remote;
mod reversible_trim;
pub mod setup;
pub mod sync;
pub mod watcher;

use export::{
    build_compress_pass_args, build_sequence_args, build_trim_args, build_trim_compatible_args,
    compute_target_bitrates, parse_progress_line, validate_trim, ExportDevice, MusicOverlay,
    Segment, SequenceTarget, TrackConfig,
};
use media::PreviewKind;
use media_server::{GeneratedKind, MediaAccess};
use probe::{parse_ffprobe_json, ClipMeta};
use reversible_trim::{Publication, StagingDir};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;

struct MediaEndpoint(String);

#[tauri::command]
fn get_media_endpoint(state: tauri::State<MediaEndpoint>) -> String {
    state.0.clone()
}

#[tauri::command]
fn set_window_fullscreen(window: tauri::WebviewWindow, fullscreen: bool) -> Result<(), String> {
    window.set_fullscreen(fullscreen).map_err(|e| e.to_string())
}

#[tauri::command]
fn is_window_fullscreen(window: tauri::WebviewWindow) -> Result<bool, String> {
    window.is_fullscreen().map_err(|e| e.to_string())
}

const MEDIA_ACCESS_DENIED: &str = "Open this clip or add it to the library first.";

#[tauri::command]
async fn pick_video_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let dialog_app = app.clone();
    let selected = tauri::async_runtime::spawn_blocking(move || {
        dialog_app
            .dialog()
            .file()
            .add_filter("Video", setup::VIDEO_EXTENSIONS)
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(selected) = selected else {
        return Ok(None);
    };
    let path = selected.into_path().map_err(|e| e.to_string())?;
    let path = dunce::canonicalize(path).map_err(|e| e.to_string())?;
    if !setup::is_video_extension(&path) {
        return Err("Select a supported video file.".into());
    }
    let path = path
        .into_os_string()
        .into_string()
        .map_err(|_| "The selected video path contains unsupported characters.".to_string())?;
    app.state::<Arc<MediaAccess>>().select_video(&path)?;
    Ok(Some(path))
}

// ── Export encode device (GPU acceleration, 2026-07-05 design) ─────────────────

/// Cached hardware-encoder probe results — probing costs one tiny ffmpeg run per
/// candidate, and availability can't change without a driver swap, so once per
/// app launch is plenty.
#[derive(Default)]
struct DeviceProbe(tokio::sync::Mutex<Option<Vec<ExportDeviceInfo>>>);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportDeviceInfo {
    id: String,
    label: String,
    available: bool,
}

/// Hardware encoder candidates worth probing on this OS.
fn device_candidates() -> Vec<ExportDevice> {
    if cfg!(target_os = "macos") {
        vec![ExportDevice::VideoToolbox]
    } else if cfg!(windows) {
        vec![ExportDevice::Nvenc, ExportDevice::Amf, ExportDevice::Qsv]
    } else {
        vec![ExportDevice::Vaapi, ExportDevice::Nvenc, ExportDevice::Qsv]
    }
}

/// True if `device` can actually encode on this machine. Every hardware encoder
/// is compiled into the sidecar regardless of the hardware present, so the only
/// reliable signal is a functional probe: encode a frame of black into the null
/// muxer and see whether ffmpeg exits cleanly.
async fn probe_device(app: &tauri::AppHandle, device: ExportDevice) -> bool {
    let mut args: Vec<String> = vec!["-v".into(), "error".into()];
    args.extend(device.global_args());
    args.extend([
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        "color=black:s=128x128:d=0.1".to_string(),
    ]);
    if let Some(suffix) = device.filter_suffix() {
        args.extend(["-vf".to_string(), suffix.to_string()]);
    }
    args.extend([
        "-c:v".to_string(),
        device.encoder().to_string(),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ]);
    let Ok(cmd) = app.shell().sidecar("ffmpeg") else {
        return false;
    };
    match cmd.args(args).output().await {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

/// Lists CPU + every probed hardware device, with availability. Probes once per
/// launch and serves the cached result afterwards.
#[tauri::command]
async fn list_export_devices(app: tauri::AppHandle) -> Result<Vec<ExportDeviceInfo>, String> {
    let state = app.state::<DeviceProbe>();
    let mut cache = state.0.lock().await;
    if let Some(cached) = cache.as_ref() {
        return Ok(cached.clone());
    }
    let mut devices = vec![ExportDeviceInfo {
        id: ExportDevice::Cpu.id().to_string(),
        label: ExportDevice::Cpu.label().to_string(),
        available: true,
    }];
    for candidate in device_candidates() {
        devices.push(ExportDeviceInfo {
            id: candidate.id().to_string(),
            label: candidate.label().to_string(),
            available: probe_device(&app, candidate).await,
        });
    }
    *cache = Some(devices.clone());
    Ok(devices)
}

/// The device id configured for exports ("cpu" when unset or before setup).
#[tauri::command]
fn get_export_device(app: tauri::AppHandle) -> String {
    current_export_device(&app).id().to_string()
}

/// Persists the export device choice into `<root>/settings.json`. Uses the
/// repairing reader, so choosing a GPU before (or without) a valid settings file
/// saves the file instead of failing with "No settings found.".
#[tauri::command]
fn set_export_device(app: tauri::AppHandle, device: String) -> Result<(), String> {
    let root = resolve_root(&app)?;
    let id = ExportDevice::from_id(&device).id().to_string();
    setup::update_settings(&root, |s| {
        s.export_device = Some(id);
        Ok(())
    })?;
    Ok(())
}

/// Resolves the configured export device, defaulting to CPU when setup hasn't
/// run, the field is unset, or the id is unknown.
fn current_export_device(app: &tauri::AppHandle) -> ExportDevice {
    let device = resolve_settings(app).and_then(|s| s.export_device);
    match device {
        Some(id) => ExportDevice::from_id(&id),
        None => ExportDevice::Cpu,
    }
}

/// Runs ffprobe on a path and parses its metadata. Shared by the `probe_clip`
/// command and the background auto-import path.
async fn probe_path(app: &tauri::AppHandle, path: &str) -> Result<ClipMeta, String> {
    let output = app
        .shell()
        .sidecar("ffprobe")
        .map_err(|e| e.to_string())?
        .args([
            "-v", "error",
            "-print_format", "json",
            "-show_format",
            "-show_streams",
            path,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }
    let mut meta = parse_ffprobe_json(&String::from_utf8_lossy(&output.stdout))?;
    // Cheap, and the library needs it to order clips whose container carries no
    // capture time. `file_mtime_unix` yields 0 when the stat fails; store `None`
    // instead so an unreadable file sorts last rather than pretending to be 1970.
    meta.file_mtime = Some(file_mtime_unix(Path::new(path))).filter(|t| *t > 0);
    Ok(meta)
}

#[tauri::command]
async fn probe_clip(app: tauri::AppHandle, path: String) -> Result<ClipMeta, String> {
    let target = app.state::<Arc<MediaAccess>>().source(&path)?;
    probe_path(&app, &target.to_string_lossy()).await
}

#[derive(Default)]
struct PreviewProducers(Mutex<HashMap<PathBuf, std::sync::Weak<tokio::sync::Mutex<()>>>>);

impl PreviewProducers {
    fn slot(&self, key: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut slots = self.0.lock().unwrap();
        slots.retain(|_, slot| slot.strong_count() > 0);
        if let Some(slot) = slots.get(key).and_then(|slot| slot.upgrade()) {
            return slot;
        }
        let slot = Arc::new(tokio::sync::Mutex::new(()));
        slots.insert(key.to_owned(), Arc::downgrade(&slot));
        slot
    }
}

async fn validate_preview(
    app: &tauri::AppHandle,
    file: &Path,
    kind: PreviewKind,
) -> Result<f64, String> {
    if !file
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        return Err("Preview file is empty or missing.".into());
    }
    let file = file.to_str().ok_or("Unsupported preview path.")?;
    let probe = app
        .shell()
        .sidecar("ffprobe")
        .map_err(|e| e.to_string())?
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-show_entries",
            "format=duration:stream=codec_type,codec_name,duration",
            file,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !probe.status.success() || !probe.stderr.is_empty() {
        return Err("Preview could not be decoded.".into());
    }
    let duration = media::preview_duration(&probe.stdout, kind)?;
    run_ffmpeg_plain(app, media::preview_tail_args(file, duration, kind)).await?;
    Ok(duration)
}

async fn prepare_preview(
    app: &tauri::AppHandle,
    source: &Path,
    key: &Path,
    version: i64,
    kind: PreviewKind,
    args: impl FnOnce(&str) -> Vec<String>,
) -> Result<(f64, bool), String> {
    let slot = app.state::<PreviewProducers>().slot(key);
    let _build = slot.lock().await;
    if preview_file_version(source) != version {
        return Err("Recording changed before preview preparation.".into());
    }
    if let Ok(duration) = validate_preview(app, key, kind).await {
        if preview_file_version(source) == version {
            return Ok((duration, false));
        }
        return Err("Recording changed while checking the preview.".into());
    }
    let target = Publication::new(key, [source]).map_err(|e| e.to_string())?;
    let stage = StagingDir::preview(target.path()).map_err(|e| e.to_string())?;
    let output = stage.output(target.path());
    run_ffmpeg_plain(
        app,
        args(output.to_str().ok_or("Unsupported preview path.")?),
    )
    .await?;
    let duration = validate_preview(app, &output, kind).await?;
    if preview_file_version(source) != version {
        return Err("Recording changed while building the preview.".into());
    }
    target.publish(&output).map_err(|e| e.to_string())?;
    Ok((duration, true))
}

#[tauri::command]
async fn evict_preview(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let slot = app.state::<PreviewProducers>().slot(Path::new(&path));
    let _build = slot.lock().await;
    app.state::<Arc<MediaAccess>>().evict_preview(&path)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewAudioTrack {
    path: String,
    duration_secs: f64,
}

#[tauri::command]
async fn prepare_audio_tracks(
    app: tauri::AppHandle,
    path: String,
    stream_indices: Vec<u32>,
) -> Result<Vec<PreviewAudioTrack>, String> {
    let access = app.state::<Arc<MediaAccess>>();
    let source = access.source(&path)?;
    let input = source.to_string_lossy();
    let version = preview_file_version(&source);
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    version.hash(&mut hasher);
    let path_hash = hasher.finish();
    let mut results = Vec::new();
    for idx in stream_indices {
        let target = std::env::temp_dir().join(format!("snippit-a{idx}-{path_hash:x}-fs.m4a"));
        let (duration_secs, built) = prepare_preview(
            &app,
            &source,
            &target,
            version,
            PreviewKind::Audio,
            |output| media::build_audio_track_args(&input, idx, output),
        )
        .await?;
        if built {
            app.state::<TempArtifacts>()
                .0
                .lock()
                .unwrap()
                .insert(target.clone());
        }
        let target = target.to_string_lossy().into_owned();
        access.register_generated(&target, Some(&path), GeneratedKind::Audio)?;
        results.push(PreviewAudioTrack {
            path: target,
            duration_secs,
        });
    }
    Ok(results)
}

/// Decode one time window of an extracted preview audio track to 16-bit PCM WAV
/// bytes (raw ArrayBuffer on the JS side). The frontend schedules these chunks
/// on its single shared AudioContext instead of per-track <audio> elements —
/// each element registers its own audio stream with the OS mixer (WebKitGTK
/// keeps a muted system sink per element even when captured into Web Audio),
/// so chunked decode is what keeps the app down to one stream.
#[tauri::command]
async fn audio_chunk(
    app: tauri::AppHandle,
    path: String,
    start: f64,
    dur: f64,
) -> Result<tauri::ipc::Response, String> {
    if !(start.is_finite() && dur.is_finite() && dur > 0.0) {
        return Err(format!("invalid chunk window: start={start} dur={dur}"));
    }
    let input = app
        .state::<Arc<MediaAccess>>()
        .audio(&path)
        .ok_or(MEDIA_ACCESS_DENIED)?;
    // ffmpeg writes the WAV to a unique temp file which is read back and
    // deleted. NEVER capture it from stdout: the shell plugin collects stdout
    // line by line and re-joins with '\n', which corrupts binary PCM into
    // deafening static (every 0x0A byte is treated as a line break).
    static CHUNK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = CHUNK_SEQ.fetch_add(1, Ordering::Relaxed);
    let out = std::env::temp_dir().join(format!(
        "snippit-chunk-{}-{seq}.wav",
        std::process::id()
    ));
    let out_str = out.to_string_lossy().to_string();

    let result = app
        .shell()
        .sidecar("ffmpeg")
        .map_err(|e| e.to_string())?
        .args(media::build_audio_chunk_args(
            &input.to_string_lossy(),
            start.max(0.0),
            dur,
            &out_str,
        ))
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !result.status.success() {
        let _ = std::fs::remove_file(&out);
        return Err(String::from_utf8_lossy(&result.stderr).to_string());
    }
    let mut bytes = std::fs::read(&out).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&out);
    if !media::patch_wav_sizes(&mut bytes) {
        return Err("ffmpeg produced no decodable audio for this chunk".to_string());
    }
    Ok(tauri::ipc::Response::new(bytes))
}

/// Remux the current preview source into a cached video-only copy (stream copy,
/// no re-encode). Once Web Audio owns playback the <video> element is switched
/// to this file: with no audio track present, the WebView never builds an audio
/// pipeline for it, so the element stops registering a (muted) stream with the
/// OS mixer and the app is left with exactly one — the AudioContext's.
#[tauri::command]
async fn prepare_video_only(app: tauri::AppHandle, path: String) -> Result<String, String> {
    let access = app.state::<Arc<MediaAccess>>();
    let (source, input) = access.video(&path).ok_or(MEDIA_ACCESS_DENIED)?;
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    // Cached beside the proxies when the library exists; temp dir otherwise.
    let cache = match setup::read_pointer_file(&config_dir) {
        Some(root) => std::path::Path::new(&root).join("Cache").join("proxies"),
        None => std::env::temp_dir(),
    };
    let _ = std::fs::create_dir_all(&cache);
    let version = preview_file_version(&input);
    let out = media::video_only_path(&cache, &path, version);
    prepare_preview(
        &app,
        &input,
        &out,
        version,
        PreviewKind::VideoOnly,
        |output| media::build_video_only_args(&input.to_string_lossy(), output),
    )
    .await?;
    let out = out.to_string_lossy().into_owned();
    access.register_generated(&out, Some(&source), GeneratedKind::Video)?;
    Ok(out)
}

/// The single in-flight export job: the spawned ffmpeg child (so it can be
/// killed) and a flag distinguishing a user cancel from a genuine failure. Only
/// one export runs at a time.
#[derive(Default)]
struct ExportJob {
    child: Mutex<Option<CommandChild>>,
    slot: JobSlot,
}

/// Progress event streamed to the UI while an export runs (spec §4.5). Reused by
/// the folder relocation job (spec §4.7) via the `relocate-progress` event.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportProgress {
    fraction: f64,
    phase: String,
}

/// Cancel flag for the single in-flight folder relocation (spec §4.7).
#[derive(Default)]
struct RelocateJob(JobSlot);

/// Cancel flag for the single in-flight library export/import bundle (spec §4.6).
#[derive(Default)]
struct BundleJob(JobSlot);

#[derive(Default)]
struct JobSlot(Arc<AtomicU8>);

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;

impl JobSlot {
    fn start(&self) -> Result<JobLease, String> {
        self.0
            .compare_exchange(IDLE, RUNNING, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "Another job is already running.".to_string())?;
        Ok(JobLease(self.0.clone()))
    }

    fn cancel(&self) {
        let _ = self
            .0
            .compare_exchange(RUNNING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst);
    }

    fn cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == CANCELLED
    }
}

struct JobLease(Arc<AtomicU8>);

impl Drop for JobLease {
    fn drop(&mut self) {
        self.0.store(IDLE, Ordering::SeqCst);
    }
}

#[derive(Serialize)]
struct ExportResult {
    path: String,
    warning: Option<String>,
}

struct VideoPublication {
    target: Publication,
    stage: StagingDir,
    output: String,
}

impl VideoPublication {
    fn new<'a>(output: &str, inputs: impl IntoIterator<Item = &'a Path>) -> Result<Self, String> {
        let target = Publication::new(Path::new(output), inputs).map_err(|e| e.to_string())?;
        let stage = StagingDir::new(target.path()).map_err(|e| e.to_string())?;
        let output = stage
            .output(target.path())
            .into_os_string()
            .into_string()
            .map_err(|_| "Unsupported characters in the output path.".to_string())?;
        Ok(Self {
            target,
            stage,
            output,
        })
    }

    fn passlog(&self) -> Result<String, String> {
        // Keep the log in the owned job directory, distinct from any output filename.
        let dir = self.stage.path().join("analysis");
        std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
        dir.join("ffmpeg")
            .into_os_string()
            .into_string()
            .map_err(|_| "Unsupported characters in the output path.".to_string())
    }

    async fn publish(
        &self,
        app: &tauri::AppHandle,
        outcome: RunOutcome,
    ) -> Result<Option<String>, String> {
        let job = app.state::<ExportJob>();
        if matches!(outcome, RunOutcome::Cancelled) || job.slot.cancelled() {
            return Err("Export cancelled.".to_string());
        }
        let meta = probe_path(app, &self.output).await?;
        if !meta.duration_secs.is_finite() || meta.duration_secs <= 0.0 {
            return Err("The finished video has no playable duration.".to_string());
        }
        if job.slot.cancelled() {
            return Err("Export cancelled.".to_string());
        }
        let mut warning = None;
        if !self
            .target
            .publish_export_if(
                Path::new(&self.output),
                &app.path()
                    .app_config_dir()
                    .map_err(|e| e.to_string())?
                    .join("export-recovery"),
                || !job.slot.cancelled(),
                |message| warning = Some(message),
            )
            .map_err(|e| e.to_string())?
        {
            return Err("Export cancelled.".to_string());
        }
        Ok(warning)
    }
}

/// Outcome of one ffmpeg run under progress/cancel supervision.
enum RunOutcome {
    Done,
    Cancelled,
}

/// Runs one ffmpeg invocation via the sidecar, parsing its `-progress` stream and
/// emitting `export-progress` events scaled into `[base, base + span]` of the
/// overall job. The spawned child is registered in `ExportJob` so `cancel_export`
/// can kill it. Returns `Cancelled` if the user cancelled, `Err` on ffmpeg
/// failure (with the tail of stderr).
async fn run_ffmpeg_with_progress(
    app: &tauri::AppHandle,
    args: Vec<String>,
    duration: f64,
    phase: &str,
    base: f64,
    span: f64,
) -> Result<RunOutcome, String> {
    // `-progress pipe:1` streams key=value status to stdout; `-nostats` silences
    // the noisy default stderr meter.
    let mut full = vec![
        "-progress".to_string(),
        "pipe:1".to_string(),
        "-nostats".to_string(),
    ];
    full.extend(args);

    let job = app.state::<ExportJob>();
    let mut rx = {
        let mut running = job.child.lock().unwrap();
        if job.slot.cancelled() {
            return Ok(RunOutcome::Cancelled);
        }
        let (rx, child) = app
            .shell()
            .sidecar("ffmpeg")
            .map_err(|e| e.to_string())?
            .args(full)
            .spawn()
            .map_err(|e| e.to_string())?;
        *running = Some(child);
        rx
    };

    let mut success = false;
    let mut stderr_tail = String::new();
    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stdout(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                if let Some(frac) = parse_progress_line(&line, duration) {
                    let _ = app.emit(
                        "export-progress",
                        ExportProgress {
                            fraction: (base + span * frac).clamp(0.0, 1.0),
                            phase: phase.to_string(),
                        },
                    );
                }
            }
            CommandEvent::Stderr(bytes) => {
                stderr_tail.push_str(&String::from_utf8_lossy(&bytes));
                stderr_tail.push('\n');
                // Keep only the tail — ffmpeg errors are at the end.
                if stderr_tail.len() > 4000 {
                    let mut start = stderr_tail.len() - 4000;
                    while !stderr_tail.is_char_boundary(start) {
                        start += 1;
                    }
                    stderr_tail.drain(0..start);
                }
            }
            CommandEvent::Terminated(payload) => success = payload.code == Some(0),
            _ => {}
        }
    }

    *app.state::<ExportJob>().child.lock().unwrap() = None;

    if job.slot.cancelled() {
        return Ok(RunOutcome::Cancelled);
    }
    if success {
        Ok(RunOutcome::Done)
    } else if stderr_tail.trim().is_empty() {
        Err("ffmpeg exited with an error".to_string())
    } else {
        Err(stderr_tail.trim().to_string())
    }
}

/// Cancels the running export (if any) by killing its ffmpeg child. The export
/// command then resolves with a neutral "cancelled" result rather than an error.
#[tauri::command]
fn cancel_export(app: tauri::AppHandle) {
    let job = app.state::<ExportJob>();
    let mut running = job.child.lock().unwrap();
    job.slot.cancel();
    let child = running.take();
    if let Some(child) = child {
        let _ = child.kill();
    }
}

/// Trim export. `mode` selects **Fast** (stream-copy, near-instant, keyframe cut
/// points) or **Compatible** (H.264/AAC re-encode for universal playback) per
/// spec §4.5. Progress is streamed and the job is cancellable.
#[tauri::command]
async fn export_trim(
    app: tauri::AppHandle,
    source: String,
    in_secs: f64,
    out_secs: f64,
    output: String,
    track_configs: Vec<TrackConfig>,
    mode: String,
) -> Result<ExportResult, String> {
    validate_trim(&source, &output, in_secs, out_secs)?;
    let _job = app.state::<ExportJob>().slot.start()?;
    let staged = VideoPublication::new(&output, [Path::new(&source)])?;

    let duration = out_secs - in_secs;
    let args = if mode == "compatible" {
        let device = current_export_device(&app);
        build_trim_compatible_args(
            &source,
            in_secs,
            out_secs,
            &staged.output,
            &track_configs,
            &device,
        )
    } else {
        // Fast mode stream-copies — no encode, so the device setting is irrelevant.
        build_trim_args(&source, in_secs, out_secs, &staged.output, &track_configs)
    };

    let outcome = run_ffmpeg_with_progress(&app, args, duration, "Exporting", 0.0, 1.0).await?;
    let warning = staged.publish(&app, outcome).await?;
    Ok(ExportResult { path: output, warning })
}

/// Two-pass H.264/AAC export that compresses the trimmed span to a target file
/// size (Discord presets). Pass 1 analyzes, pass 2 writes the real output; the
/// x264 pass log lives in the temp dir and is cleaned up on both success and
/// failure.
#[tauri::command]
async fn export_compressed(
    app: tauri::AppHandle,
    source: String,
    in_secs: f64,
    out_secs: f64,
    output: String,
    track_configs: Vec<TrackConfig>,
    target_mb: f64,
) -> Result<ExportResult, String> {
    validate_trim(&source, &output, in_secs, out_secs)?;
    let (video_kbps, audio_kbps) = compute_target_bitrates(target_mb, out_secs - in_secs)?;

    let _job = app.state::<ExportJob>().slot.start()?;
    let staged = VideoPublication::new(&output, [Path::new(&source)])?;
    let passlog_str = staged.passlog()?;
    let duration = out_secs - in_secs;
    let device = current_export_device(&app);

    // On CPU, two passes map onto the overall bar as [0, 0.5] (analyze) and
    // [0.5, 1.0] (encode); hardware encoders can't two-pass, so they run a single
    // full-bar VBV-capped pass. Cancel/failure short-circuits, then the pass logs
    // are cleaned up.
    let passes: &[u8] = if device.supports_two_pass() { &[1, 2] } else { &[2] };
    let span = 1.0 / passes.len() as f64;
    let mut outcome: Result<RunOutcome, String> = Ok(RunOutcome::Done);
    for (idx, &pass) in passes.iter().enumerate() {
        let args = build_compress_pass_args(
            &source,
            in_secs,
            out_secs,
            &staged.output,
            &track_configs,
            video_kbps,
            audio_kbps,
            pass,
            &passlog_str,
            &device,
        );
        let phase = if pass == 1 { "Analyzing" } else { "Compressing" };
        outcome =
            run_ffmpeg_with_progress(&app, args, duration, phase, idx as f64 * span, span).await;
        match &outcome {
            Ok(RunOutcome::Done) => {}
            _ => break, // cancelled or errored
        }
    }

    let warning = staged.publish(&app, outcome?).await?;
    Ok(ExportResult { path: output, warning })
}

/// Stitches an ordered list of trimmed segments into one clip, optionally mixing
/// in a music overlay (spec §4.3). The output resolution is taken from the first
/// segment; the whole job re-encodes to H.264/AAC. With `target_mb` the sequence
/// is compressed to that size like a single-clip export (two-pass on CPU,
/// single-pass VBV on GPU). Progress/cancel as per §4.5.
#[tauri::command]
async fn export_sequence(
    app: tauri::AppHandle,
    segments: Vec<Segment>,
    music: Option<MusicOverlay>,
    output: String,
    target_mb: Option<f64>,
) -> Result<ExportResult, String> {
    if segments.is_empty() {
        return Err("Add at least one clip to the sequence first.".to_string());
    }
    let mut total = 0.0;
    for s in &segments {
        if s.in_secs >= s.out_secs {
            return Err(format!("Segment '{}' has an invalid in/out range.", s.input));
        }
        if output == s.input {
            return Err("Output path must differ from every source clip.".to_string());
        }
        total += s.out_secs - s.in_secs;
    }
    if let Some(m) = &music {
        if output == m.path {
            return Err("Output path must differ from the music file.".to_string());
        }
    }

    let _job = app.state::<ExportJob>().slot.start()?;
    let inputs = segments
        .iter()
        .map(|s| Path::new(&s.input))
        .chain(music.iter().map(|m| Path::new(&m.path)));
    let staged = VideoPublication::new(&output, inputs)?;
    // The first segment sets the target frame; the rest are letterboxed to it.
    let first = probe_path(&app, &segments[0].input).await?;
    let device = current_export_device(&app);
    let bitrates = target_mb
        .map(|mb| compute_target_bitrates(mb, total))
        .transpose()?;
    let passlog_str = staged.passlog()?;

    // Quality mode is one pass; a size target adds a CPU analysis pass first.
    let passes: &[u8] = match &bitrates {
        Some(_) if device.supports_two_pass() => &[1, 2],
        _ => &[2],
    };
    let span = 1.0 / passes.len() as f64;
    let mut outcome: Result<RunOutcome, String> = Ok(RunOutcome::Done);
    for (idx, &pass) in passes.iter().enumerate() {
        let target = bitrates.map(|(video_kbps, audio_kbps)| SequenceTarget {
            video_kbps,
            audio_kbps,
            pass,
            passlog: passlog_str.clone(),
        });
        let args = build_sequence_args(
            &segments,
            first.width,
            first.height,
            music.as_ref(),
            &staged.output,
            &device,
            target.as_ref(),
        );
        let phase = if pass == 1 { "Analyzing" } else { "Stitching" };
        outcome =
            run_ffmpeg_with_progress(&app, args, total, phase, idx as f64 * span, span).await;
        match &outcome {
            Ok(RunOutcome::Done) => {}
            _ => break, // cancelled or errored
        }
    }

    let warning = staged.publish(&app, outcome?).await?;
    Ok(ExportResult { path: output, warning })
}

/// The watched-mode source folder (spec §4.7), or None when there's nothing
/// relocatable (empty/import mode, or setup incomplete).
#[tauri::command]
fn get_watched_folder(app: tauri::AppHandle) -> Option<String> {
    let config_dir = app.path().app_config_dir().ok()?;
    let root = setup::read_pointer_file(&config_dir)?;
    let settings = setup::read_settings_or_default(std::path::Path::new(&root));
    if settings.ingestion_mode == "watch" {
        settings.source_folder
    } else {
        None
    }
}

/// Folders watched in addition to `Clips/` and the watch-mode source folder.
#[tauri::command]
fn list_watched_folders(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let root = resolve_root(&app)?;
    Ok(setup::read_settings_or_default(&root).extra_folders)
}

/// Registers an extra folder to index. Clips already inside are ingested straight
/// away; the live `notify` watcher re-targets on next launch, the same contract as
/// relocating the source folder.
#[tauri::command]
async fn add_watched_folder(app: tauri::AppHandle) -> Result<Option<Vec<String>>, String> {
    let root = resolve_root(&app)?;
    let root_path = Path::new(&root);
    let picker = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        picker
            .dialog()
            .file()
            .set_title("Folder to watch")
            .blocking_pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(picked) = picked else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(|e| e.to_string())?;
    let canonical = dunce::canonicalize(&path).map_err(|e| e.to_string())?;
    if !canonical.is_dir() {
        return Err(format!("{} is not a folder.", canonical.display()));
    }
    let canonical = canonical.to_str().ok_or("Unsupported folder name.")?;
    let settings = setup::update_settings(root_path, |s| {
        setup::add_extra_folder(s, root_path, canonical)
    })?;
    scan_folders_now(&app);
    Ok(Some(settings.extra_folders))
}

/// Stops watching an extra folder. Clips already indexed stay in the library, and
/// the files are never touched: this only stops watching for new ones.
#[tauri::command]
fn remove_watched_folder(app: tauri::AppHandle, path: String) -> Result<Vec<String>, String> {
    let root = resolve_root(&app)?;
    app.state::<watcher::LiveWatchers>()
        .remove_extra_folder(&root, &path)
}

/// Fraction complete for a `(done, total)` progress pair; `total == 0` reads as done.
fn progress_fraction(done: usize, total: usize) -> f64 {
    if total == 0 {
        1.0
    } else {
        done as f64 / total as f64
    }
}

/// Requests cancellation of the running folder relocation. Safe at any point —
/// every file is either fully moved or untouched (spec §4.7).
#[tauri::command]
fn cancel_relocate(app: tauri::AppHandle) {
    app.state::<RelocateJob>().0.cancel();
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderMove {
    completed: bool,
    cancelled: bool,
    old_root: String,
    new_root: String,
    moved_paths: Vec<(String, String)>,
    warning: Option<String>,
    watcher_warning: Option<String>,
}

/// Moves the watched source folder and notifies the main library of files
/// already committed, even when the remaining move stops.
#[tauri::command]
async fn relocate_watched_folder(
    app: tauri::AppHandle,
    dest: String,
) -> Result<FolderMove, String> {
    let _job = app.state::<RelocateJob>().0.start()?;
    let root = resolve_root(&app)?;
    let settings = setup::read_settings_or_default(&root);
    if settings.ingestion_mode != "watch" {
        return Err("Only a watch-mode source folder can be relocated.".into());
    }
    let source = settings
        .source_folder
        .ok_or("There is no watched folder to move.")?;
    let _edit = reversible_trim::FILE_EDIT.lock().await;
    let app2 = app.clone();
    let mut result = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library(&app2)?;
        let from = Path::new(&source);
        let to = Path::new(&dest);
        let mut moved_paths = Vec::new();
        let fanout = if relocate::same_volume(from, to) {
            relocate::Fanout::Rename
        } else {
            relocate::Fanout::CopyPerFile
        };
        let outcome = relocate::relocate_folder(
            &conn,
            from,
            to,
            fanout,
            &|| app2.state::<RelocateJob>().0.cancelled(),
            &mut |done, total, current| {
                if let Ok(relative) = current.strip_prefix(to) {
                    moved_paths.push((from.join(relative).to_string_lossy().into_owned(), current.to_string_lossy().into_owned()));
                }
                let _ = app2.emit("relocate-progress", ExportProgress {
                    fraction: progress_fraction(done, total),
                    phase: format!("Moving {}", current.file_name().and_then(|n| n.to_str()).unwrap_or("…")),
                });
            },
        );
        // A failed cleanup may follow a committed index update.
        let pending = conn.prepare(
            "SELECT source FROM move_files WHERE source_root = ?1 AND target_root = ?2 AND indexed = 1"
        ).and_then(|mut stmt| {
            let rows = stmt.query_map(rusqlite::params![source, dest], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()
        }).map_err(|e| e.to_string())?;
        for old in pending {
            let new = relocate::dest_for(Path::new(&old), from, to).to_string_lossy().into_owned();
            moved_paths.push((old, new));
        }
        moved_paths.sort();
        moved_paths.dedup();
        let mut result = FolderMove {
            completed: matches!(&outcome, Ok(relocate::Outcome::Completed)),
            cancelled: matches!(&outcome, Ok(relocate::Outcome::Cancelled)),
            old_root: source,
            new_root: dest,
            moved_paths,
            warning: outcome.err(),
            watcher_warning: None,
        };
        if result.completed {
            match setup::update_settings(&root, |settings| {
                if settings.source_folder.as_deref() != Some(&result.old_root) {
                    return Err("The watched folder setting changed during the move.".into());
                }
                settings.source_folder = Some(result.new_root.clone());
                Ok(())
            }) {
                Ok(_) => {
                    let _ = conn.execute("DELETE FROM folder_moves WHERE source_root = ?1", [&result.old_root]);
                }
                Err(err) => {
                    result.completed = false;
                    result.warning = Some(format!("Files moved, but the folder setting could not be saved: {err}"));
                }
            }
        }
        Ok::<FolderMove, String>(result)
    }).await.map_err(|e| e.to_string())??;
    if result.completed {
        app.state::<watcher::LiveWatchers>().clear();
        app.state::<WatchStarted>().0.store(false, Ordering::SeqCst);
        let errors = start_watching(&app);
        if !errors.is_empty() {
            result.watcher_warning = Some(errors.join("\n"));
        }
    }
    let _ = app.emit("folder-moved", &result);
    Ok(result)
}

/// Requests cancellation of the running library export/import (spec §4.6).
#[tauri::command]
fn cancel_bundle(app: tauri::AppHandle) {
    app.state::<BundleJob>().0.cancel();
}

/// Exports the library index + settings to a portable zip bundle at `dest` (spec
/// §4.6). With `include_files`, every referenced clip is copied into the bundle.
/// Clip paths are stored relative to the watched folder (or app root). Emits
/// `bundle-progress`; cancellable.
#[tauri::command]
async fn export_library(
    app: tauri::AppHandle,
    dest: String,
    include_files: bool,
) -> Result<ExportResult, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let root = setup::read_pointer_file(&config_dir)
        .ok_or_else(|| "Library is not set up yet".to_string())?;
    let root_path = PathBuf::from(&root);
    let mut settings = setup::read_settings_or_default(&root_path);
    let relativize_root = if settings.ingestion_mode == "watch" {
        settings
            .source_folder
            .clone()
            .unwrap_or_else(|| root.clone())
    } else {
        root.clone()
    };
    settings.remote_provider = None;
    settings.remote_base_path = None;
    settings.remote_identity = None;
    let settings_json = serde_json::to_string(&settings).map_err(|e| e.to_string())?;

    let job = app.state::<BundleJob>().0.start()?;
    let app2 = app.clone();
    let dest_path = PathBuf::from(&dest);
    let (done, warning) = tauri::async_runtime::spawn_blocking(move || {
        let _job = job;
        let src_conn = open_library(&app2)?;
        let live_db = root_path.join("library.db");
        let live_settings = root_path.join("settings.json");
        let target = Publication::new(&dest_path, [live_db.as_path(), live_settings.as_path()])
            .map_err(|e| e.to_string())?;
        let scratch = StagingDir::new(target.path()).map_err(|e| e.to_string())?;
        let bundle_db = scratch.path().join("library.db");
        let files =
            library::export_bundle_index(&src_conn, &bundle_db, &relativize_root, include_files)?;
        let clip_files: Vec<_> = files
            .into_iter()
            .map(|(rel, abs)| (rel, PathBuf::from(abs)))
            .collect();
        target
            .check_inputs(clip_files.iter().map(|(_, p)| p.as_path()))
            .map_err(|e| e.to_string())?;
        let done = bundle::write_bundle(
            &scratch.path().join("bundle.zip"),
            &bundle_db,
            &settings_json,
            if include_files { &clip_files } else { &[] },
            &|| app2.state::<BundleJob>().0.cancelled(),
            &mut |d, t| {
                let fraction = progress_fraction(d, t);
                let _ = app2.emit(
                    "bundle-progress",
                    ExportProgress { fraction, phase: format!("Bundling {d}/{t} files") },
                );
            },
        )?;
        let cancelled = || app2.state::<BundleJob>().0.cancelled();
        if !done || cancelled() {
            return Ok::<_, String>((false, None));
        }
        if include_files && !bundle::verify_export_snapshot(&bundle_db, &clip_files, &cancelled)? {
            return Ok((false, None));
        }
        let mut warning = None;
        let done = target
            .publish_export_if(
                &scratch.path().join("bundle.zip"),
                &config_dir.join("export-recovery"),
                || !app2.state::<BundleJob>().0.cancelled(),
                |message| warning = Some(message),
            )
            .map_err(|e| e.to_string())?;
        Ok((done, warning))
    })
    .await
    .map_err(|e| e.to_string())??;

    if done {
        Ok(ExportResult { path: dest, warning })
    } else {
        Err("Export cancelled.".to_string())
    }
}

/// Imports a bundle into the current library (spec §4.6): re-roots clip paths under
/// `new_root`, lays down any bundled clip files there, and merges (or replaces).
/// Emits `bundle-progress` and, on success, `library-changed`.
#[tauri::command]
async fn import_library(
    app: tauri::AppHandle,
    bundle_path: String,
    new_root: String,
    replace: bool,
) -> Result<library::ImportStats, String> {
    let job = app.state::<BundleJob>().0.start()?;
    let _edit = reversible_trim::FILE_EDIT.lock().await;
    let app2 = app.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let _job = job;
        let dest = open_library(&app2)?;
        bundle::import_library(
            &dest,
            Path::new(&bundle_path),
            Path::new(&new_root),
            replace,
            &|| app2.state::<BundleJob>().0.cancelled(),
            &mut |done, total| {
                let _ = app2.emit(
                    "bundle-progress",
                    ExportProgress {
                        fraction: progress_fraction(done, total),
                        phase: format!("Importing {done}/{total} files"),
                    },
                );
            },
        )
    })
    .await
    .map_err(|e| e.to_string())??;

    match outcome {
        Some(stats) => {
            let _ = app.emit("library-changed", ());
            Ok(stats)
        }
        None => Err("Import cancelled.".to_string()),
    }
}

/// Opens the library database that lives inside the configured app root
/// (`<root>/library.db`). Errors if setup hasn't run yet.
fn open_library(app: &tauri::AppHandle) -> Result<rusqlite::Connection, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let root = setup::read_pointer_file(&config_dir)
        .ok_or_else(|| "Library is not set up yet".to_string())?;
    library::open_db(&std::path::Path::new(&root).join("library.db"))
}

#[tauri::command]
fn add_to_library(
    app: tauri::AppHandle,
    path: String,
    meta: ClipMeta,
) -> Result<library::ClipRow, String> {
    let _edit = reversible_trim::FILE_EDIT.try_lock().map_err(|_| "A clip file is being updated.")?;
    app.state::<Arc<MediaAccess>>().source(&path)?;
    let conn = open_library(&app)?;
    let row = library::upsert_clip(&conn, &path, &meta, None)?;
    app.state::<Arc<MediaAccess>>().finish_selection(&path);
    Ok(row)
}

#[tauri::command]
fn list_library(app: tauri::AppHandle) -> Result<Vec<library::ClipRow>, String> {
    let conn = open_library(&app)?;
    library::list_clips(&conn)
}

#[tauri::command]
fn remove_from_library(app: tauri::AppHandle, id: i64) -> Result<(), String> {
    let _edit = reversible_trim::FILE_EDIT
        .try_lock()
        .map_err(|_| "A clip file is being updated.")?;
    let conn = open_library(&app)?;
    library::remove_clip(&conn, id)?;
    emit_status(&app);
    Ok(())
}

#[tauri::command]
async fn clip_delete_original(
    app: tauri::AppHandle,
    path: String,
) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let source = editable_clip_path(&app, &path)?;
        let digest = reversible_trim::fingerprint(&source).map_err(|e| e.to_string())?;
        let original = reversible_trim::verified_original(&open_library(&app)?, &path, &digest)?;
        Ok(original.map(|original| original.backup.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn delete_clip_file(
    app: tauri::AppHandle,
    id: i64,
    path: String,
    original: Option<String>,
) -> Result<(), String> {
    let _edit = reversible_trim::FILE_EDIT.lock().await;
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library(&handle)?;
        reversible_trim::delete_recording(&conn, id, &path, original.as_deref().map(Path::new))
    })
    .await
    .map_err(|e| e.to_string())??;
    enqueue_index_sync(&app);
    emit_status(&app);
    Ok(())
}

fn editable_clip_path(app: &tauri::AppHandle, path: &str) -> Result<PathBuf, String> {
    if library::clip_id_by_path(&open_library(app)?, path)?.is_none()
        || !setup::is_video_extension(Path::new(path))
        || !Path::new(path)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
    {
        return Err("Only regular video files in the library can be edited.".into());
    }
    app.state::<Arc<MediaAccess>>().source(path)
}

#[tauri::command]
async fn clip_original_status(
    app: tauri::AppHandle,
    path: String,
) -> Result<Option<&'static str>, String> {
    let source = editable_clip_path(&app, &path)?;
    let handle = app.clone();
    let candidate = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library(&handle)?;
        let digest = reversible_trim::fingerprint(&source).ok();
        if let Some(original) = digest
            .as_deref()
            .map(|hash| reversible_trim::verified_original(&conn, &path, hash))
            .transpose()?
            .flatten()
        {
            return Ok::<_, String>(Some((original.backup, "restore")));
        }
        Ok(reversible_trim::recovery_candidate(&conn, &path, &source)?
            .map(|path| (path, "recover")))
    })
    .await
    .map_err(|e| e.to_string())??;
    let Some((original, mode)) = candidate else {
        return Ok(None);
    };
    Ok(probe_path(&app, &original.to_string_lossy())
        .await
        .ok()
        .filter(|meta| meta.duration_secs.is_finite() && meta.duration_secs > 0.0)
        .map(|_| mode))
}

#[tauri::command]
async fn recover_clip_original(
    app: tauri::AppHandle,
    path: String,
    destination: String,
) -> Result<library::ClipRow, String> {
    let _edit = reversible_trim::FILE_EDIT.lock().await;
    let source = editable_clip_path(&app, &path)?;
    let candidate = reversible_trim::recovery_candidate(&open_library(&app)?, &path, &source)?
        .ok_or("No usable original backup was found.")?;
    let dest = Path::new(&destination);
    if dest.extension() != source.extension() {
        return Err("Use the original recording's file extension for the recovered copy.".into());
    }
    let target = Publication::new(dest, [source.as_path(), candidate.as_path()])
        .map_err(|e| e.to_string())?;
    let mut stage = StagingDir::new(target.path()).map_err(|e| e.to_string())?;
    let output = stage.output(target.path());
    let from = candidate.clone();
    let to = output.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let digest = reversible_trim::fingerprint(&from).map_err(|e| e.to_string())?;
        std::fs::copy(&from, &to).map_err(|e| e.to_string())?;
        if reversible_trim::fingerprint(&to).map_err(|e| e.to_string())? != digest
            || reversible_trim::fingerprint(&from).map_err(|e| e.to_string())? != digest
        {
            return Err("Original backup changed while recovering the copy.".into());
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| e.to_string())??;
    let meta = probe_path(&app, &output.to_string_lossy()).await?;
    if !meta.duration_secs.is_finite() || meta.duration_secs <= 0.0 {
        return Err("The original backup has no playable duration.".into());
    }
    let conn = open_library(&app)?;
    let path = target
        .path()
        .to_str()
        .ok_or("Unsupported destination filename.")?;
    let mut row = None;
    bundle::publish_recording(&conn, &mut stage, &target, &output, |tx| {
        if library::clip_id_by_path(tx, path)?.is_some() {
            return Err("The recovery destination already has a library entry.".into());
        }
        row = Some(library::upsert_clip(tx, path, &meta, None)?);
        library::preserve_local_clip(tx, path)
    })?;
    let row = row.ok_or("Recovery did not create an index row.")?;
    let _ = app.emit("library-changed", ());
    Ok(row)
}

#[tauri::command]
async fn edit_clip_file(
    app: tauri::AppHandle,
    path: String,
    range: Option<[f64; 2]>,
) -> Result<Option<String>, String> {
    let _edit = reversible_trim::FILE_EDIT.lock().await;
    let source = editable_clip_path(&app, &path)?;
    let before = source.symlink_metadata().map_err(|e| e.to_string())?;
    let id = library::clip_id_by_path(&open_library(&app)?, &path)?
        .ok_or("The library entry changed. Select the clip again.")?;
    let fingerprint_source = source.clone();
    let digest = tauri::async_runtime::spawn_blocking(move || {
        reversible_trim::fingerprint(&fingerprint_source)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    let input = source.to_string_lossy();
    let (meta, edit_warning) = if let Some([start, end]) = range {
        let current = probe_path(&app, &input).await?;
        if !start.is_finite()
            || !end.is_finite()
            || start < 0.0
            || end <= start
            || end > current.duration_secs
        {
            return Err("Select a valid trim range.".into());
        }
        let stage = reversible_trim::StagingDir::new(&source).map_err(|e| e.to_string())?;
        let output = stage.output(&source);
        let output_str = output.to_string_lossy();
        run_ffmpeg_plain(
            &app,
            export::build_in_place_trim_args(&input, start, end, &output_str),
        )
        .await?;
        let trimmed = probe_path(&app, &output_str).await?;
        if !trimmed.duration_secs.is_finite()
            || trimmed.duration_secs <= 0.0
            || trimmed.duration_secs >= current.duration_secs
            || trimmed.audio_tracks != current.audio_tracks
            || trimmed.video_codec != current.video_codec
            || (trimmed.width, trimmed.height) != (current.width, current.height)
        {
            return Err("This range could not produce a shorter clip with the same tracks. Try a wider trim.".into());
        }
        std::fs::set_permissions(&output, before.permissions()).map_err(|e| e.to_string())?;
        let edit_app = app.clone();
        let edit_source = source.clone();
        let edit_path = path.clone();
        let trimmed_meta = trimmed.clone();
        let warning = tauri::async_runtime::spawn_blocking(move || {
            let conn = open_library(&edit_app)?;
            let revision = reversible_trim::ClipRevision {
                id,
                path: &edit_path,
                source: &edit_source,
                before: &digest,
            };
            revision.trim(&conn, &stage, trimmed_meta)
        })
        .await
        .map_err(|e| e.to_string())??;
        (trimmed, warning)
    } else {
        let edit_app = app.clone();
        let edit_path = path.clone();
        let digest_snapshot = digest.clone();
        let original = tauri::async_runtime::spawn_blocking(move || {
            reversible_trim::verified_original(
                &open_library(&edit_app)?,
                &edit_path,
                &digest_snapshot,
            )
        })
        .await
        .map_err(|e| e.to_string())??
        .ok_or("No verified original belongs to this version of the recording.")?;
        let restored = probe_path(&app, &original.backup.to_string_lossy()).await?;
        let edit_app = app.clone();
        let edit_source = source.clone();
        let edit_path = path.clone();
        let restored_meta = restored.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let conn = open_library(&edit_app)?;
            let revision = reversible_trim::ClipRevision {
                id,
                path: &edit_path,
                source: &edit_source,
                before: &digest,
            };
            revision.restore(&conn, original, restored_meta)
        })
        .await
        .map_err(|e| e.to_string())??;
        (restored, None)
    };

    let updated = async {
        let root = resolve_root(&app)?;
        let thumb = ensure_thumbnail(&app, &root, &path, meta.duration_secs).await;
        library::upsert_clip(&open_library(&app)?, &path, &meta, thumb.as_deref())?;
        Ok::<(), String>(())
    }
    .await;
    let _ = app.emit("library-changed", ());
    enqueue_sync_scan(&app);
    let warning = match updated {
        Ok(()) => edit_warning,
        Err(err) => Some(append_note(
            edit_warning,
            format!("The file changed on disk but the library could not refresh. {err}"),
        )),
    };
    Ok(warning)
}

#[tauri::command]
fn set_clip_favorite(app: tauri::AppHandle, id: i64, favorite: bool) -> Result<(), String> {
    let conn = open_library(&app)?;
    library::set_favorite(&conn, id, favorite)?;
    enqueue_index_sync(&app);
    Ok(())
}

#[tauri::command]
fn rename_library_clip(app: tauri::AppHandle, id: i64, name: String) -> Result<(), String> {
    let conn = open_library(&app)?;
    library::rename_clip(&conn, id, &name)?;
    enqueue_index_sync(&app);
    Ok(())
}

#[tauri::command]
fn create_folder(app: tauri::AppHandle, name: String) -> Result<library::Folder, String> {
    let conn = open_library(&app)?;
    library::create_folder(&conn, &name)
}

#[tauri::command]
fn list_folders(app: tauri::AppHandle) -> Result<Vec<library::Folder>, String> {
    let conn = open_library(&app)?;
    library::list_folders(&conn)
}

#[tauri::command]
fn delete_folder(app: tauri::AppHandle, folder_id: i64) -> Result<(), String> {
    let conn = open_library(&app)?;
    library::delete_folder(&conn, folder_id)?;
    enqueue_index_sync(&app);
    Ok(())
}

#[tauri::command]
fn add_clip_to_folder(app: tauri::AppHandle, clip_id: i64, folder_id: i64) -> Result<(), String> {
    let conn = open_library(&app)?;
    library::add_clip_to_folder(&conn, clip_id, folder_id)?;
    enqueue_index_sync(&app);
    Ok(())
}

#[tauri::command]
fn remove_clip_from_folder(
    app: tauri::AppHandle,
    clip_id: i64,
    folder_id: i64,
) -> Result<(), String> {
    let conn = open_library(&app)?;
    library::remove_clip_from_folder(&conn, clip_id, folder_id)?;
    enqueue_index_sync(&app);
    Ok(())
}

#[tauri::command]
fn list_clips_in_folder(
    app: tauri::AppHandle,
    folder_id: i64,
) -> Result<Vec<library::ClipRow>, String> {
    let conn = open_library(&app)?;
    library::list_clips_in_folder(&conn, folder_id)
}

#[tauri::command]
fn list_unsorted_library(app: tauri::AppHandle) -> Result<Vec<library::ClipRow>, String> {
    let conn = open_library(&app)?;
    library::list_unsorted_clips(&conn)
}

/// Returns a preview proxy for `path`, generating a cached 720p H.264 MP4 if one
/// doesn't already exist (spec §4.4). Called by the UI only when the WebView
/// can't play the original natively; the original is still used for export.
#[tauri::command]
async fn ensure_proxy(app: tauri::AppHandle, path: String) -> Result<String, String> {
    let access = app.state::<Arc<MediaAccess>>();
    let input = access.source(&path)?;
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let root = setup::read_pointer_file(&config_dir)
        .ok_or_else(|| "Library is not set up yet".to_string())?;
    let cache = std::path::Path::new(&root).join("Cache").join("proxies");
    let _ = std::fs::create_dir_all(&cache);
    let version = preview_file_version(&input);
    let proxy = media::proxy_path(&cache, &path, version);
    prepare_preview(
        &app,
        &input,
        &proxy,
        version,
        PreviewKind::Proxy,
        |output| media::build_proxy_args(&input.to_string_lossy(), output),
    )
    .await?;
    let proxy_str = proxy.to_string_lossy().into_owned();
    access.register_generated(&proxy_str, Some(&path), GeneratedKind::Video)?;
    Ok(proxy_str)
}

struct StartupRecovery(Vec<String>);

#[tauri::command]
fn library_recovery_warnings(state: tauri::State<StartupRecovery>) -> Vec<String> {
    state.0.clone()
}

fn recover_library(app: &tauri::AppHandle) -> Vec<String> {
    let Ok(root) = resolve_root(app) else {
        return Vec::new();
    };
    let conn = match open_library(app) {
        Ok(conn) => conn,
        Err(err) => return vec![format!("Could not open the library for recovery: {err}")],
    };
    let mut warnings = Vec::new();
    for result in [
        bundle::recover_imports(&conn),
        reversible_trim::recover_deletions(&conn),
        reversible_trim::recover_edits(&conn),
        reversible_trim::recover_replacements(&conn),
        relocate::recover_moves(&conn),
    ] {
        if let Err(err) = result {
            warnings.push(err);
        }
    }
    let settings = setup::read_settings_or_default(&root);
    if let Some(source) = settings
        .source_folder
        .filter(|_| settings.ingestion_mode == "watch")
    {
        match relocate::completed_destination(&conn, &source) {
            Ok(Some(destination)) => {
                match setup::update_settings(&root, |settings| {
                    settings.source_folder = Some(destination);
                    Ok(())
                }) {
                    Ok(_) => {
                        let _ = conn
                            .execute("DELETE FROM folder_moves WHERE source_root = ?1", [&source]);
                    }
                    Err(err) => {
                        warnings.push(format!("Could not save the moved watch folder: {err}"))
                    }
                }
            }
            Err(err) => warnings.push(err),
            Ok(None) => {}
        }
    }
    warnings
}

#[tauri::command]
fn get_app_root(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(setup::read_pointer_file(&config_dir))
}

#[tauri::command]
fn check_root_dir_status(path: String) -> Result<bool, String> {
    setup::is_dir_empty_or_absent(std::path::Path::new(&path))
}

#[tauri::command]
fn check_path_writable(path: String) -> bool {
    setup::is_writable(std::path::Path::new(&path))
}

#[tauri::command]
fn complete_setup(
    app: tauri::AppHandle,
    root_path: String,
    ingestion_mode: String,
    source_folder: Option<String>,
) -> Result<setup::SetupResult, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let root = std::path::Path::new(&root_path);
    let source = source_folder.as_deref().map(std::path::Path::new);
    let result = setup::complete_setup_at(root, &config_dir, &ingestion_mode, source)?;
    // First-run: setup() couldn't start the watcher (no root yet), so start now.
    start_watching(&app);
    Ok(result)
}

// ── Auto-import: startup scan + live folder watcher (spec §4.2) ────────────────

/// Ensures the scan/watcher starts at most once (from `setup()` on a configured
/// launch, or from `complete_setup` on first run).
#[derive(Default)]
struct WatchStarted(AtomicBool, std::sync::atomic::AtomicU64);
/// Paths currently being ingested, so duplicate filesystem events are dropped.
struct InFlight(Arc<Mutex<HashSet<PathBuf>>>);
/// Temp artifacts this session created (extracted preview-audio tracks), deleted
/// on a clean exit. Leftovers from a crash are swept at startup — see cache.rs.
struct TempArtifacts(Arc<Mutex<HashSet<PathBuf>>>);

/// Timestamp (seconds) to grab the thumbnail frame from — a little into the clip,
/// but never past the end of very short clips.
fn thumb_timestamp(duration_secs: f64) -> f64 {
    (duration_secs * 0.1).clamp(0.0, 2.0)
}

async fn generate_thumbnail(
    app: &tauri::AppHandle,
    source: &str,
    out: &str,
    at_secs: f64,
) -> Result<(), String> {
    let args = media::build_thumbnail_args(source, out, at_secs, 320);
    let result = app
        .shell()
        .sidecar("ffmpeg")
        .map_err(|e| e.to_string())?
        .args(args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).to_string());
    }
    Ok(())
}

/// Transcodes `source` into a 720p H.264 preview proxy at `out` (spec §4.4).


/// Polls a file's size until it settles (recorders write progressively). Returns
/// false if it never stabilizes within the timeout.
async fn wait_for_stable_size(path: &Path) -> bool {
    let mut samples: Vec<u64> = Vec::new();
    for _ in 0..40 {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        samples.push(size);
        if watcher::is_write_complete(&samples) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    false
}

fn file_mtime_unix(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn preview_file_version(path: &Path) -> i64 {
    let mut hasher = DefaultHasher::new();
    if let Ok(meta) = path.symlink_metadata() {
        reversible_trim::file_version(&meta).hash(&mut hasher);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()).hash(&mut hasher);
        }
    }
    hasher.finish() as i64
}

/// Probes, thumbnails, and indexes one file. Returns the row, or None if the file
/// never stabilized or isn't probeable.
async fn ingest_file_inner(
    app: &tauri::AppHandle,
    path: &Path,
    automatic: bool,
) -> Result<Option<library::ClipRow>, String> {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    if automatic && library::was_removed(&open_library(app)?, &path.to_string_lossy())? {
        return Ok(None);
    }
    if !wait_for_stable_size(path).await {
        return Ok(None);
    }
    let path_str = path.to_string_lossy().to_string();
    let version = preview_file_version(path);
    let meta = match probe_path(app, &path_str).await {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };

    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let root = match setup::read_pointer_file(&config_dir) {
        Some(r) => r,
        None => return Ok(None),
    };

    let thumb_opt =
        ensure_thumbnail(app, Path::new(&root), &path_str, meta.duration_secs).await;

    let _edit = reversible_trim::FILE_EDIT.lock().await;
    let mut conn = library::open_db(&Path::new(&root).join("library.db"))?;
    // A user may have removed the clip while the probe/thumbnail was running.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if !path.is_file()
        || library::publication_pending(&tx, &path_str)?
        || preview_file_version(path) != version
        || (automatic
            && (library::was_removed(&tx, &path_str)?
                || !resolve_watched_folders(app).is_some_and(|(_, folders)| {
                    folders.iter().any(|folder| path.starts_with(folder))
                })))
    {
        return Ok(None);
    }
    let row = library::upsert_clip(&tx, &path_str, &meta, thumb_opt.as_deref())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(row))
}

/// Ingests a file (de-duped against concurrent events) and emits `clip-added`.
/// Returns whether a row was produced.
async fn ingest_and_emit(
    app: tauri::AppHandle,
    path: PathBuf,
    in_flight: Arc<Mutex<HashSet<PathBuf>>>,
    automatic: bool,
) -> bool {
    if !in_flight.lock().unwrap().insert(path.clone()) {
        return false; // already being ingested from another event
    }
    // Bound sidecar concurrency even when a new watched folder has hundreds of files.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _slot = SLOTS.acquire().await.expect("ingest semaphore stays open");
    let result = ingest_file_inner(&app, &path, automatic).await;
    in_flight.lock().unwrap().remove(&path);
    if let Ok(Some(row)) = result {
        let _ = app.emit("clip-added", row);
        // A fresh (or grown) clip may need uploading — plan it so new recordings
        // sync within seconds. No-ops when sync is off (no remote provider set).
        enqueue_sync_scan(&app);
        true
    } else {
        false
    }
}

/// Resolves the configured watched folders, or None if setup hasn't run.
fn resolve_watched_folders(app: &tauri::AppHandle) -> Option<(String, Vec<PathBuf>)> {
    let config_dir = app.path().app_config_dir().ok()?;
    let root = setup::read_pointer_file(&config_dir)?;
    let settings = setup::read_settings_or_default(Path::new(&root));
    let folders = watcher::watched_folders(
        Path::new(&root),
        &settings.ingestion_mode,
        settings.source_folder.as_deref(),
        &settings.extra_folders,
    );
    Some((root, folders))
}

/// Paths already in the library index, for skipping re-ingests.
fn indexed_clip_paths(root: &str) -> HashSet<String> {
    library::open_db(&Path::new(root).join("library.db"))
        .and_then(|c| library::list_clips(&c))
        .map(|rows| rows.into_iter().map(|r| r.path).collect())
        .unwrap_or_default()
}

/// Scans every watched folder and ingests clips not already indexed.
fn scan_folders_now(app: &tauri::AppHandle) {
    let Some((root, folders)) = resolve_watched_folders(app) else {
        return;
    };
    let in_flight = app.state::<InFlight>().0.clone();
    let existing = indexed_clip_paths(&root);

    for folder in &folders {
        for file in watcher::scan_video_files(folder) {
            if existing.contains(&file.to_string_lossy().to_string()) {
                continue;
            }
            tauri::async_runtime::spawn(ingest_and_emit(
                app.clone(),
                file,
                in_flight.clone(),
                true,
            ));
        }
    }
}

/// Runs the initial scan and starts the live `notify` watcher. Idempotent.
fn start_watching(app: &tauri::AppHandle) -> Vec<String> {
    let started = app.state::<WatchStarted>();
    if started.0.swap(true, Ordering::SeqCst) {
        return Vec::new(); // already running
    }
    let Some((_root, folders)) = resolve_watched_folders(app) else {
        // Not configured yet; allow a later call after first-run setup.
        started.0.store(false, Ordering::SeqCst);
        return Vec::new();
    };

    let generation = started.1.fetch_add(1, Ordering::SeqCst) + 1;
    scan_folders_now(app);

    let in_flight = app.state::<InFlight>().0.clone();
    let app_for_thread = app.clone();
    let watchers = app.state::<watcher::LiveWatchers>();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut errors = Vec::new();
    for folder in &folders {
        let _ = std::fs::create_dir_all(folder);
        if let Err(err) = watchers.watch(folder, &tx) {
            errors.push(format!("Could not watch {}: {err}", folder.display()));
        }
    }

    std::thread::spawn(move || {
        for (folder, path) in rx {
            let app = app_for_thread.clone();
            let in_flight = in_flight.clone();
            tauri::async_runtime::spawn(async move {
                // Discard events that were queued before the folder was removed.
                if app.state::<WatchStarted>().1.load(Ordering::SeqCst) == generation
                    && app.state::<watcher::LiveWatchers>().is_watching(&folder)
                {
                    ingest_and_emit(app, path, in_flight, true).await;
                }
            });
        }
    });
    errors
}

/// Manually re-scans watched folders for clips added while the app was closed or
/// that a watcher event missed. New clips arrive via `clip-added` events.
#[tauri::command]
fn rescan_library(app: tauri::AppHandle) {
    scan_folders_now(&app);
}

/// Bulk import can grant player access by adding new rows. Accept only paths
/// returned by the native picker or a native window drop the frontend claimed,
/// even when the dialog makes several picks. Native drops stay staged until a
/// claim arrives, so drops the UI ignores never grant access.
#[derive(Default)]
struct ImportPickState {
    authorized: HashSet<PathBuf>,
    pending_drop: Option<PendingImportDrop>,
    next_drop_id: u64,
}

struct PendingImportDrop {
    id: u64,
    paths: Vec<String>,
}

impl ImportPickState {
    fn authorize(&mut self, paths: &[String]) {
        self.authorized.extend(paths.iter().map(PathBuf::from));
    }

    fn stage_drop(&mut self, paths: Vec<String>) -> u64 {
        self.next_drop_id = self.next_drop_id.wrapping_add(1).max(1);
        let id = self.next_drop_id;
        self.pending_drop = Some(PendingImportDrop { id, paths });
        id
    }

    fn claim_drop(&mut self, id: u64) -> bool {
        match self.pending_drop.take() {
            Some(pending) if pending.id == id => {
                self.authorize(&pending.paths);
                true
            }
            other => {
                self.pending_drop = other;
                false
            }
        }
    }
}

#[derive(Default)]
struct ImportPicks(Mutex<ImportPickState>);

/// One native picker / drag-drop path through the Add dialog's authorization
/// boundary: canonicalize it, then keep only a folder or a regular video file
/// as allowed by the pick mode. `Ok(None)` means the path is well-formed but
/// unsupported (the picker filters those silently; drag-drop reports them).
fn validate_import_pick(
    path: &Path,
    allow_folders: bool,
    allow_files: bool,
) -> Result<Option<String>, String> {
    let canonical = dunce::canonicalize(path).map_err(|e| e.to_string())?;
    let accepted = (allow_folders && canonical.is_dir())
        || (allow_files && setup::is_video_extension(&canonical) && canonical.is_file());
    if !accepted {
        return Ok(None);
    }
    canonical
        .to_str()
        .map(|p| Some(p.to_owned()))
        .ok_or_else(|| "Unsupported file name.".to_string())
}

fn authorize_import_picks(app: &tauri::AppHandle, paths: &[String]) {
    app.state::<ImportPicks>()
        .0
        .lock()
        .unwrap()
        .authorize(paths);
}

/// What a native window drop handed to the Add dialog: an opaque id for the
/// staged picks, the canonical candidate paths plus the raw paths that were
/// skipped as unsupported.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportDrop {
    id: u64,
    paths: Vec<String>,
    rejected: Vec<String>,
}

fn resolve_import_drop(raw_paths: Vec<PathBuf>) -> ImportDrop {
    let mut paths = Vec::new();
    let mut rejected = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_paths {
        match validate_import_pick(&raw, true, true) {
            Ok(Some(path)) if seen.insert(path.clone()) => paths.push(path),
            // Repeated drop path: the same one-shot pick, already listed.
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => rejected.push(raw.to_string_lossy().into_owned()),
        }
    }
    ImportDrop {
        id: 0,
        paths,
        rejected,
    }
}

/// Native OS drag-and-drop feeds the Add dialog through the same boundary as
/// the native picker: validate + canonicalize and stage the picks, then emit
/// them to the frontend. `ImportPicks` is only granted once the frontend claims
/// the opaque drop id, so drops ignored by the UI grant nothing. The frontend
/// never supplies paths here.
fn handle_import_drop(app: &tauri::AppHandle, raw_paths: Vec<PathBuf>) {
    let mut drop = resolve_import_drop(raw_paths);
    if drop.paths.is_empty() && drop.rejected.is_empty() {
        return;
    }
    if !drop.paths.is_empty() {
        drop.id = app
            .state::<ImportPicks>()
            .0
            .lock()
            .unwrap()
            .stage_drop(drop.paths.clone());
    }
    let _ = app.emit("import-drop", drop);
}

/// The Add dialog accepts a native drop by claiming its staged id; authorization
/// then happens in Rust with the native paths, never with frontend-supplied ones.
#[tauri::command]
fn claim_import_drop(app: tauri::AppHandle, drop_id: u64) -> Result<(), String> {
    if app
        .state::<ImportPicks>()
        .0
        .lock()
        .unwrap()
        .claim_drop(drop_id)
    {
        Ok(())
    } else {
        Err("Drop is no longer available.".to_string())
    }
}

#[tauri::command]
async fn pick_import_paths(app: tauri::AppHandle, folders: bool) -> Result<Vec<String>, String> {
    let picker = app.clone();
    let selected = tauri::async_runtime::spawn_blocking(move || {
        let dialog = picker.dialog().file();
        if folders {
            dialog
                .set_title("Add folders of clips")
                .blocking_pick_folders()
        } else {
            dialog
                .set_title("Add video files")
                .add_filter("Video", setup::VIDEO_EXTENSIONS)
                .blocking_pick_files()
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    let mut paths = Vec::new();
    for picked in selected.unwrap_or_default() {
        let path = picked.into_path().map_err(|e| e.to_string())?;
        if let Some(path) = validate_import_pick(&path, folders, !folders)? {
            paths.push(path);
        }
    }
    authorize_import_picks(&app, &paths);
    Ok(paths)
}

/// One bulk import at a time: a second dialog (or a reopened one) would otherwise
/// interleave its progress with the running job's events.
static IMPORT_RUNNING: AtomicBool = AtomicBool::new(false);

/// Clears the running flag even if the ingest task panics.
struct ImportGuard;

impl Drop for ImportGuard {
    fn drop(&mut self) {
        IMPORT_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// What a one-shot bulk import will do, returned before the walk starts.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportBatch {
    total: usize,
    skipped: usize,
}

/// Per-file progress for a running bulk import.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportProgress {
    import_id: u32,
    done: usize,
    total: usize,
    added: usize,
}

/// Final totals for a bulk import.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportResult {
    import_id: u32,
    total: usize,
    skipped: usize,
    added: usize,
}

/// The Add dialog's one-shot import: expands the picked files/folders into new
/// video files and ingests them in the background. Unlike the watched folders
/// this changes no setting — it is a manual pull of what is already on disk.
/// Skips files the library already has; reports progress via `import-progress`
/// and completion via `import-done`.
#[tauri::command]
async fn import_paths(
    app: tauri::AppHandle,
    paths: Vec<String>,
    import_id: u32,
) -> Result<ImportBatch, String> {
    let root = resolve_root(&app)?;
    if IMPORT_RUNNING.swap(true, Ordering::SeqCst) {
        return Err("An import is already running.".to_string());
    }
    let guard = ImportGuard;
    let picks: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    {
        let allowed = app.state::<ImportPicks>();
        let allowed = allowed.0.lock().unwrap();
        if picks.iter().any(|p| {
            !allowed.authorized.contains(p) || dunce::canonicalize(p).ok().as_ref() != Some(p)
        }) {
            return Err("Select the files or folders again.".into());
        }
    }
    let (candidates, skipped) = tauri::async_runtime::spawn_blocking(move || {
        let existing = indexed_clip_paths(&root.to_string_lossy());
        watcher::collect_import_files(&picks, &existing)
    })
    .await
    .map_err(|e| e.to_string())?;
    let total = candidates.len();
    let in_flight = app.state::<InFlight>().0.clone();
    let app_for_task = app.clone();

    tauri::async_runtime::spawn(async move {
        let _guard = guard;
        let mut added = 0;
        // One file at a time: each ingest probes + thumbnails, and a folder of
        // hundreds must not launch hundreds of ffmpeg processes at once.
        for (i, file) in candidates.into_iter().enumerate() {
            if ingest_and_emit(app_for_task.clone(), file, in_flight.clone(), false).await {
                added += 1;
            }
            let _ = app_for_task.emit(
                "import-progress",
                ImportProgress {
                    import_id,
                    done: i + 1,
                    total,
                    added,
                },
            );
        }
        let _ = app_for_task.emit(
            "import-done",
            ImportResult {
                import_id,
                total,
                skipped,
                added,
            },
        );
    });

    Ok(ImportBatch { total, skipped })
}

/// Ensures a clip's thumbnail exists in the library thumbnail cache, returning its
/// path (or None if generation failed). Same flow used by ingest and by the sync
/// upload worker.
async fn ensure_thumbnail(
    app: &tauri::AppHandle,
    root: &Path,
    path_str: &str,
    duration_secs: f64,
) -> Option<String> {
    let cache = root.join("Cache").join("thumbnails");
    let _ = std::fs::create_dir_all(&cache);
    let thumb = media::thumbnail_path(&cache, path_str, preview_file_version(Path::new(path_str)));
    let thumb_str = thumb.to_string_lossy().to_string();
    if thumb.exists() {
        return Some(thumb_str);
    }
    if generate_thumbnail(app, path_str, &thumb_str, thumb_timestamp(duration_secs))
        .await
        .is_ok()
        && thumb.exists()
    {
        Some(thumb_str)
    } else {
        None
    }
}

// ── Remote storage sync (spec 2026-07-06) ─────────────────────────────────────
//
// One rclone remote (`snippit`) backs the whole feature; every upload path is
// derived, never persisted as a queue. Sync only ever *uploads* — it never
// deletes or downloads on its own. A single worker drains the derived queue one
// file at a time; a 300 s timer re-plans. See task-6 brief for the full design.

/// Transient sync state exposed to the UI. `provider` / counts are recomputed from
/// settings + DB on read; `state`/`message` live in the engine.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageStatus {
    provider: Option<String>,
    state: String, // "idle" | "syncing" | "error"
    message: Option<String>,
    ready: bool,
    synced_count: u32,
    pending_count: u32,
}

struct StorageStatusInner {
    state: String,
    message: Option<String>,
}

impl Default for StorageStatusInner {
    fn default() -> Self {
        StorageStatusInner {
            state: "idle".to_string(),
            message: None,
        }
    }
}

/// Managed sync state. The queue is *derived* (rebuilt by `enqueue_sync_scan`),
/// never persisted; `worker_running` guarantees a single in-flight uploader.
#[derive(Clone)]
struct UploadWork {
    path: PathBuf,
    rel: String,
    identity: String,
    generation: u64,
    source_version: i64,
    explicit: bool,
    attempts: u8,
}

#[derive(Clone)]
struct VerifiedConnection {
    root: PathBuf,
    provider: String,
    base: Option<String>,
    identity: String,
    generation: u64,
}

#[derive(Default)]
struct SyncEngine {
    queue: Mutex<VecDeque<UploadWork>>,
    active: Mutex<Option<UploadWork>>,
    worker_running: AtomicBool,
    index_pending: AtomicBool,
    generation: std::sync::atomic::AtomicU64,
    transition: std::sync::atomic::AtomicU64,
    remote_gate: tokio::sync::Mutex<()>,
    verified: Mutex<Option<VerifiedConnection>>,
    status: Mutex<StorageStatusInner>,
}

/// The sync settings surfaced to the UI.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncSettings {
    upload_size_percent: Option<u8>,
    local_size_percent: Option<u8>,
    tray_enabled: bool,
}

/// One clip entry in the remote `library-index.json` (the portable, JSON-per-spec
/// mirror of the library metadata).
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexClip {
    rel_path: String,
    display_name: String,
    favorite: bool,
    folders: Vec<String>,
    added_at: i64,
}

#[derive(Serialize, Deserialize)]
struct LibraryIndex {
    clips: Vec<IndexClip>,
}

/// Runs an rclone sidecar invocation, returning stdout on success and mapping a
/// non-zero exit to `Err(stderr)`. The single choke-point every remote op flows
/// through (Task 11 relies on it).
async fn run_rclone(app: &tauri::AppHandle, args: Vec<String>) -> Result<String, String> {
    let output = app
        .shell()
        .sidecar("snippit-rclone")
        .map_err(|e| e.to_string())?
        .args(args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Runs a plain (no-progress) ffmpeg invocation for the sync re-encode paths.
async fn run_ffmpeg_plain(app: &tauri::AppHandle, args: Vec<String>) -> Result<(), String> {
    let result = app
        .shell()
        .sidecar("ffmpeg")
        .map_err(|e| e.to_string())?
        .args(args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if result.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&result.stderr).to_string())
    }
}

/// Path of Snippit's private rclone config (never the user's own rclone setup).
fn rclone_config_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let _ = std::fs::create_dir_all(&config_dir);
    Ok(remote::config_path(&config_dir))
}

/// The configured library root, or an error if setup hasn't run.
fn resolve_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let root =
        setup::read_pointer_file(&config_dir).ok_or_else(|| "Library is not set up yet".to_string())?;
    Ok(PathBuf::from(root))
}

/// The persisted settings, or None before the library is set up.
fn resolve_settings(app: &tauri::AppHandle) -> Option<setup::SetupSettings> {
    let root = resolve_root(app).ok()?;
    Some(setup::read_settings_or_default(&root))
}

/// The remote path of the base directory itself (parent of `Snippit/`), used to
/// probe reachability with `lsd` before the Snippit tree is created.
fn remote_base_target(base: Option<&str>) -> String {
    let b = base.unwrap_or("").trim_matches('/');
    if b.is_empty() {
        format!("{}:", remote::REMOTE_NAME)
    } else {
        format!("{}:{}", remote::REMOTE_NAME, b)
    }
}

/// Joins a `/`-separated remote-relative name onto a local base, one path
/// component at a time (so it's a real nested path on every OS).
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        out.push(part);
    }
    out
}

/// The thumbnail stem for a clip's rel-name: its filename without extension.
/// Used identically on upload, download, and delete so the three agree.
fn thumb_stem(rel_name: &str) -> String {
    let file = rel_name.rsplit('/').next().unwrap_or(rel_name);
    match file.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => file.to_string(),
    }
}

/// Every video under `clips_dir`, paired with its size and mtime.
fn scan_local_files(clips_dir: &Path) -> Vec<(PathBuf, u64, i64)> {
    watcher::scan_video_files(clips_dir)
        .into_iter()
        .map(|p| {
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            let mtime = file_mtime_unix(&p);
            (p, size, mtime)
        })
        .collect()
}

/// Builds the current status snapshot (provider + counts recomputed from disk).
fn current_status(app: &tauri::AppHandle) -> StorageStatus {
    let engine = app.state::<SyncEngine>();
    let (state, message) = {
        let inner = engine.status.lock().unwrap();
        (inner.state.clone(), inner.message.clone())
    };
    let identity = current_identity(app);
    let pending_count = identity.as_ref().map_or(0, |identity|
        engine.queue.lock().unwrap().iter().filter(|work| &work.identity == identity).count() as u32);
    let provider = resolve_settings(app).and_then(|s| s.remote_provider);
    let synced_count = identity.as_deref()
        .and_then(|identity| library::sync_state_list(&open_library(app).ok()?, identity).ok())
        .map(|v| v.len() as u32)
        .unwrap_or(0);
    StorageStatus {
        provider,
        state,
        message,
        ready: identity.is_some(),
        synced_count,
        pending_count,
    }
}

/// Emits the current status snapshot on the `sync-status` channel.
fn emit_status(app: &tauri::AppHandle) {
    let status = current_status(app);
    let _ = app.emit("sync-status", status);
}

/// Updates the engine's transient state/message and emits `sync-status`.
fn set_status(app: &tauri::AppHandle, state: &str, message: Option<String>) {
    {
        let engine = app.state::<SyncEngine>();
        let mut inner = engine.status.lock().unwrap();
        inner.state = state.to_string();
        inner.message = message;
    }
    emit_status(app);
}

fn index_json(conn: &rusqlite::Connection, identity: &str) -> Result<String, String> {
    let uploaded: HashMap<_, _> = library::sync_state_list(conn, identity)?
        .into_iter()
        .map(|row| (row.path, row.remote_name))
        .collect();
    let mut folder_map: HashMap<i64, Vec<String>> = HashMap::new();
    for folder in library::list_folders(conn)? {
        for clip in library::list_clips_in_folder(conn, folder.id)? {
            folder_map
                .entry(clip.id)
                .or_default()
                .push(folder.name.clone());
        }
    }
    let mut clips = Vec::new();
    for clip in library::list_clips(conn)? {
        let Some(rel) = uploaded.get(&clip.path) else {
            continue;
        };
        if library::exclusion(conn, identity, rel)?.is_some() {
            continue;
        }
        clips.push(IndexClip {
            rel_path: rel.clone(),
            display_name: clip.display_name,
            favorite: clip.favorite,
            folders: folder_map.remove(&clip.id).unwrap_or_default(),
            added_at: clip.added_at,
        });
    }
    serde_json::to_string_pretty(&LibraryIndex { clips }).map_err(|e| e.to_string())
}

// Record local metadata when we start tracking existing remote media. This is
// a comparison baseline only, including when the remote index cannot be read.
fn remember_index_baseline(
    conn: &rusqlite::Connection,
    identity: &str,
    paths: &[(String, String)],
) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut entries = HashMap::new();
    for (path, name) in paths {
        let (display_name, favorite, folders, added_at) =
            match library::clip_index_fields(conn, path)? {
                Some((id, title, favorite, added_at)) => (
                    title,
                    favorite,
                    library::clip_folder_names(conn, id)?,
                    added_at,
                ),
                // Verification can find a file before the watcher indexes it.
                // Its initial editable fields are the same defaults as ingest.
                None => (library::filename_of(path), false, Vec::new(), 0),
            };
        let entry = IndexClip {
            rel_path: name.clone(),
            display_name,
            favorite,
            folders,
            added_at,
        };
        entries.insert(name.clone(), entry);
    }

    let mut baseline: LibraryIndex = library::last_index_snapshot(conn, identity)?
        .map(|json| serde_json::from_str(&json).map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or(LibraryIndex { clips: Vec::new() });
    baseline
        .clips
        .retain(|entry| !entries.contains_key(&entry.rel_path));
    baseline.clips.extend(entries.into_values());
    let json = serde_json::to_string(&baseline).map_err(|e| e.to_string())?;
    library::store_index_snapshot(conn, identity, &json)
}

fn merge_index_snapshots(
    conn: &rusqlite::Connection,
    identity: &str,
    remote: Option<LibraryIndex>,
    previous: Option<LibraryIndex>,
    local: LibraryIndex,
) -> Result<Option<LibraryIndex>, String> {
    let had_remote = remote.is_some();
    let mut clips = std::collections::BTreeMap::new();
    if let Some(remote) = remote {
        for entry in remote.clips {
            if bundle::safe_relative(&entry.rel_path)? != entry.rel_path
                || clips.insert(entry.rel_path.clone(), entry).is_some()
            {
                return Err(
                    "The remote library index contains an invalid or duplicate recording.".into(),
                );
            }
        }
    }
    let previous: HashMap<_, _> = previous
        .into_iter()
        .flat_map(|index| index.clips)
        .map(|entry| (entry.rel_path.clone(), entry))
        .collect();
    for entry in local.clips {
        match (
            previous.get(&entry.rel_path),
            clips.get_mut(&entry.rel_path),
        ) {
            (Some(old), _) if *old == entry && had_remote => {}
            // Until there is a local baseline, overlapping fields have no
            // proven local edit. Preserve the remote entry as it was read.
            (None, Some(_)) => {}
            (Some(old), Some(remote)) => {
                if old.display_name != entry.display_name {
                    remote.display_name = entry.display_name;
                }
                if old.favorite != entry.favorite {
                    remote.favorite = entry.favorite;
                }
                if old.folders != entry.folders {
                    remote.folders = entry.folders;
                }
                // The remote timestamp belongs to the existing index entry.
                // Indexing or restoring the same recording can assign a new
                // local date without a user edit.
            }
            _ => {
                clips.insert(entry.rel_path.clone(), entry);
            }
        }
    }
    let mut merged = Vec::new();
    for (name, entry) in clips {
        if library::exclusion(conn, identity, &name)? != Some(false) {
            merged.push(entry);
        }
    }
    if merged.is_empty() && !had_remote {
        return Ok(None);
    }
    Ok(Some(LibraryIndex { clips: merged }))
}

async fn upload_dirty_index(app: &tauri::AppHandle) -> Result<(), String> {
    let verified = verified_connection(app).ok_or("The storage connection is paused.")?;
    let identity = verified.identity.as_str();
    let cfg = rclone_config_path(app)?;
    let base = verified.base.as_deref();
    if library::dirty_revision(&open_library(app)?, identity)?.is_none() {
        return Ok(());
    }
    let original = download_remote_index(app, &verified.root, base, &cfg).await?;
    let (revision, local_snapshot, json) = {
        let conn = open_library(app)?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let Some(revision) = library::dirty_revision(&tx, identity)? else {
            return Ok(());
        };
        let local_snapshot = index_json(&tx, identity)?;
        let local = serde_json::from_str(&local_snapshot).map_err(|e| e.to_string())?;
        let previous = library::last_index_snapshot(&tx, identity)?
            .map(|json| serde_json::from_str(&json).map_err(|e| e.to_string())).transpose()?;
        let Some(merged) = merge_index_snapshots(&tx, identity, original, previous, local)? else {
            return Ok(());
        };
        let json = serde_json::to_string_pretty(&merged).map_err(|e| e.to_string())?;
        (revision, local_snapshot, json)
    };
    let target = verified.root.join("Cache").join("library-index.json");
    std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
    let stage = StagingDir::new(&target).map_err(|e| e.to_string())?;
    let local = stage.output(&target);
    std::fs::write(&local, json).map_err(|e| e.to_string())?;
    let current = refresh_connection(app).await?;
    if current.identity != identity || current.generation != verified.generation {
        return Err("The storage connection changed before the library index upload.".into());
    }
    let remote = remote::remote_dir(base, "library-index.json");
    run_rclone(
        app,
        remote::copyto_args(&cfg, &local.to_string_lossy(), &remote),
    )
    .await?;
    let current = refresh_connection(app).await?;
    if current.identity == identity && current.generation == verified.generation {
        let conn = open_library(app)?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        library::acknowledge_index(&tx, identity, revision)?;
        library::store_index_snapshot(&tx, identity, &local_snapshot)?;
        tx.commit().map_err(|e| e.to_string())?;
        if library::dirty_revision(&conn, identity)?.is_some() {
            enqueue_index_sync(app);
        }
    }
    Ok(())
}

async fn download_remote_index(
    app: &tauri::AppHandle,
    root: &Path,
    base: Option<&str>,
    cfg: &Path,
) -> Result<Option<LibraryIndex>, String> {
    read_remote_index(root, base, cfg, |args| run_rclone(app, args)).await
}

async fn read_remote_index<F>(
    root: &Path,
    base: Option<&str>,
    cfg: &Path,
    run: impl Fn(Vec<String>) -> F,
) -> Result<Option<LibraryIndex>, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let dir = remote::remote_dir(base, "");
    let names = run(vec![
        "lsjson".into(),
        dir,
        "--files-only".into(),
        "--config".into(),
        cfg.to_string_lossy().into_owned(),
    ])
    .await?;
    match remote::parse_lsjson(&names)?
        .iter()
        .filter(|file| file.path == "library-index.json")
        .count()
    {
        0 => return Ok(None),
        1 => {}
        _ => return Err("The remote contains more than one library index.".into()),
    }
    let path = root.join("remote-library-index.json");
    let stage = StagingDir::new(&path).map_err(|e| e.to_string())?;
    let path = stage.output(&path);
    let remote = remote::remote_dir(base, "library-index.json");
    run(remote::download_args(cfg, &remote, &path.to_string_lossy())).await?;
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn apply_index_clip(conn: &rusqlite::Connection, id: i64, entry: &IndexClip) -> Result<(), String> {
    library::rename_clip(conn, id, &entry.display_name)?;
    library::set_favorite(conn, id, entry.favorite)?;
    for name in &entry.folders {
        let folder = match library::folder_id_by_name(conn, name)? {
            Some(id) => id,
            None => library::create_folder(conn, name)?.id,
        };
        library::add_clip_to_folder(conn, id, folder)?;
    }
    conn.execute(
        "UPDATE clips SET added_at = ?1 WHERE id = ?2",
        rusqlite::params![entry.added_at, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn verified_connection(app: &tauri::AppHandle) -> Option<VerifiedConnection> {
    let engine = app.state::<SyncEngine>();
    let verified = engine.verified.lock().unwrap().clone()?;
    let root = resolve_root(app).ok()?;
    let settings = setup::read_settings_or_default(&root);
    (verified.generation == engine.generation.load(Ordering::SeqCst)
        && verified.root == root
        && settings.remote_provider.as_deref() == Some(&verified.provider)
        && settings.remote_base_path == verified.base
        && settings.remote_identity.as_deref() == Some(&verified.identity))
        .then_some(verified)
}

fn current_identity(app: &tauri::AppHandle) -> Option<String> {
    verified_connection(app).map(|verified| verified.identity)
}

fn enqueue_sync_scan(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let engine = app.state::<SyncEngine>();
        let _gate = engine.remote_gate.lock().await;
        if resolve_settings(&app).is_some_and(|settings| settings.remote_provider.is_some())
            && refresh_connection(&app).await.is_ok()
        {
            enqueue_verified_scan(&app);
        }
    });
}

fn enqueue_verified_scan(app: &tauri::AppHandle) {
    let Some(verified) = verified_connection(app) else {
        return;
    };
    let root = verified.root;
    let identity = verified.identity.as_str();
    let clips_dir = root.join("Clips");
    let local = scan_local_files(&clips_dir)
        .into_iter()
        .map(|(p, size, mtime)| (p.to_string_lossy().into_owned(), size, mtime))
        .collect::<Vec<_>>();
    let Ok(conn) = open_library(app) else {
        return;
    };
    let Ok(state) = library::sync_state_list(&conn, identity) else {
        return;
    };
    let planned = sync::plan_uploads(&local, &state)
        .into_iter()
        .filter_map(|path| {
            let path = PathBuf::from(path);
            let rel = sync::rel_name(&clips_dir, &path)?;
            if bundle::safe_relative(&rel).ok().as_deref() != Some(&rel) {
                return None;
            }
            match library::exclusion(&conn, identity, &rel) {
                Ok(None) if !library::has_sync_conflict(&conn, identity, &rel).unwrap_or(true) => {
                    Some((rel, path))
                }
                _ => None,
            }
        });
    enqueue_uploads(app, identity, planned, false);
    enqueue_index_sync(app);
}

fn enqueue_uploads(
    app: &tauri::AppHandle,
    identity: &str,
    files: impl IntoIterator<Item = (String, PathBuf)>,
    explicit: bool,
) -> UploadSelection {
    let engine = app.state::<SyncEngine>();
    let generation = engine.generation.load(Ordering::SeqCst);
    let mut report = UploadSelection {
        queued: 0,
        already_active: 0,
    };
    {
        let mut queue = engine.queue.lock().unwrap();
        let active = engine.active.lock().unwrap();
        for (rel, path) in files {
            if let Some(queued) = queue.iter_mut().find(|work| {
                work.path == path && work.identity == identity && work.generation == generation
            }) {
                queued.explicit |= explicit;
                report.already_active += 1;
                continue;
            }
            if active.as_ref().is_some_and(|work| {
                work.path == path && work.identity == identity && work.generation == generation
            }) {
                report.already_active += 1;
                continue;
            }
            let source_version = preview_file_version(&path);
            queue.push_back(UploadWork {
                path,
                rel,
                identity: identity.to_owned(),
                generation,
                source_version,
                explicit,
                attempts: 0,
            });
            report.queued += 1;
        }
    }
    emit_status(app);
    if report.queued > 0 {
        start_sync_worker(app);
    }
    report
}

fn enqueue_index_sync(app: &tauri::AppHandle) {
    if current_identity(app).is_none() {
        return;
    }
    let engine = app.state::<SyncEngine>();
    {
        let _queue = engine.queue.lock().unwrap();
        engine.index_pending.store(true, Ordering::SeqCst);
    }
    start_sync_worker(app);
}

fn start_sync_worker(app: &tauri::AppHandle) {
    if app
        .state::<SyncEngine>()
        .worker_running
        .swap(true, Ordering::SeqCst)
    {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        sync_worker(&app).await;
    });
}

fn upload_allowed(app: &tauri::AppHandle, work: &UploadWork) -> Result<bool, String> {
    if app.state::<SyncEngine>().generation.load(Ordering::SeqCst) != work.generation
        || current_identity(app).as_deref() != Some(&work.identity)
        || preview_file_version(&work.path) != work.source_version
    {
        return Ok(false);
    }
    let conn = open_library(app)?;
    if library::publication_pending(&conn, &work.path.to_string_lossy())? {
        return Ok(false);
    }
    Ok(sync::may_upload(
        library::exclusion(&conn, &work.identity, &work.rel)?,
        work.explicit,
    ) && (work.explicit || !library::has_sync_conflict(&conn, &work.identity, &work.rel)?))
}

async fn sync_worker(app: &tauri::AppHandle) {
    loop {
        let engine = app.state::<SyncEngine>();
        let work = {
            let mut queue = engine.queue.lock().unwrap();
            let work = queue.pop_front();
            if work.is_none() && !engine.index_pending.swap(false, Ordering::SeqCst) {
                engine.worker_running.store(false, Ordering::SeqCst);
                break;
            }
            *engine.active.lock().unwrap() = work.clone();
            work
        };
        let Some(mut work) = work else {
            let _gate = engine.remote_gate.lock().await;
            if refresh_connection(app).await.is_err() {
                continue;
            }
            if let Err(err) = resume_remote_deletions(app).await {
                set_status(
                    app,
                    "error",
                    Some(format!("Pending deletion could not finish: {err}")),
                );
            }
            if let Err(err) = upload_dirty_index(app).await {
                set_status(app, "error", Some(format!("Index sync failed: {err}")));
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    enqueue_index_sync(&app);
                });
            }
            continue;
        };
        let result = {
            let _gate = engine.remote_gate.lock().await;
            if refresh_connection(app).await.is_err() {
                let mut queue = engine.queue.lock().unwrap();
                *engine.active.lock().unwrap() = None;
                if engine.generation.load(Ordering::SeqCst) == work.generation {
                    queue.push_front(work);
                }
                engine.worker_running.store(false, Ordering::SeqCst);
                break;
            }
            match upload_allowed(app, &work) {
                Ok(true) => {
                    set_status(app, "syncing", None);
                    upload_one(app, &work).await
                }
                Ok(false) => Ok(None),
                Err(e) => Err(e),
            }
        };
        {
            let mut queue = engine.queue.lock().unwrap();
            *engine.active.lock().unwrap() = None;
            if result.is_err() && work.attempts < 4 && upload_allowed(app, &work).unwrap_or(false) {
                work.attempts += 1;
                queue.push_back(work.clone());
            }
        }
        match result {
            Ok(note) => set_status(app, "idle", note),
            Err(err) => {
                set_status(
                    app,
                    "error",
                    Some(format!("Upload failed for {}: {err}", work.rel)),
                );
                if work.attempts > 0 && work.attempts < 5 {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                }
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UploadSelection {
    queued: usize,
    already_active: usize,
}

#[tauri::command]
fn storage_upload_selected(
    app: tauri::AppHandle,
    rel_names: Vec<String>,
) -> Result<UploadSelection, String> {
    if rel_names.is_empty() {
        return Ok(UploadSelection {
            queued: 0,
            already_active: 0,
        });
    }
    let identity = current_identity(&app).ok_or("Reconnect the storage account first.")?;
    let clips = resolve_root(&app)?.join("Clips");
    let files = sync::selected_files(&clips, &rel_names)?;
    let conn = open_library(&app)?;
    for (name, _) in &files {
        if library::exclusion(&conn, &identity, name)? == Some(true) {
            return Err(format!("Server deletion is pending for {name}."));
        }
    }
    Ok(enqueue_uploads(&app, &identity, files, true))
}

/// Uploads one clip: stabilize → probe → thumbnail → (optional) size re-encode →
/// upload video → upload thumbnail → refresh remote index → record `sync_state`
/// (with the ORIGINAL size/mtime) → (optional) local shrink. `sync_state` is only
/// written after the video upload's rclone exit 0. Returns an optional status note
/// (e.g. a full-size fallback) on success.
async fn upload_one(app: &tauri::AppHandle, work: &UploadWork) -> Result<Option<String>, String> {
    // A watcher scan can see a newly linked file before its transaction settles.
    // Wait for that commit without keeping the local guard during remote I/O.
    {
        let _edit = reversible_trim::FILE_EDIT.lock().await;
        if !upload_allowed(app, work)? { return Ok(None); }
    }
    let path = work.path.as_path();
    let root = resolve_root(app)?;
    let settings = setup::read_settings_or_default(&root);
    let base = settings.remote_base_path.as_deref();
    let cfg = rclone_config_path(app)?;
    let clips_dir = root.join("Clips");
    let rel = &work.rel;
    if !sync::regular_clip_path(&clips_dir, path) {
        return Err("File is outside Clips/ or no longer a regular recording.".into());
    }
    let device = current_export_device(app);

    // 1. Wait for the recorder to finish writing.
    if !wait_for_stable_size(path).await {
        return Err("File never stabilized.".to_string());
    }
    // 2. Probe (duration drives bitrate math + thumbnail).
    let path_str = path.to_string_lossy().to_string();
    let meta = probe_path(app, &path_str).await?;
    // Original identity, captured before any local shrink, for sync_state.
    let orig_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let orig_mtime = file_mtime_unix(path);
    let uploaded_version = preview_file_version(path);

    if !work.explicit
        && library::sync_version_matches(&open_library(app)?, &work.identity, &path_str, orig_size, orig_mtime)?
    {
        return Ok(None);
    }

    // 3. Thumbnail.
    let thumb_path = ensure_thumbnail(app, &root, &path_str, meta.duration_secs).await;

    let mut note = None;
    let mut upload_stage = None;
    let mut upload_path = path_str.clone();
    if let Some(percent) = settings.upload_size_percent {
        let encode = async {
            media::reencode_container(path).ok_or("unsupported recording container")?;
            let (video, audio) = compute_target_bitrates(
                media::percent_target_mb(orig_size, percent),
                meta.duration_secs,
            )?;
            let stage = StagingDir::new(path).map_err(|e| e.to_string())?;
            let out = stage.output(path).to_string_lossy().into_owned();
            run_ffmpeg_plain(
                app,
                media::build_size_reencode_args(&path_str, &out, video, audio, &device),
            )
            .await?;
            validate_reencode(app, path, &out, &meta).await?;
            Ok::<_, String>((stage, out))
        }
        .await;
        match encode {
            Ok((stage, out)) => {
                upload_path = out;
                upload_stage = Some(stage);
            }
            Err(err) => note = Some(format!("Uploaded {rel} at full size ({err})")),
        }
    }

    // 5. Upload the video. sync_state is only recorded after this succeeds.
    if !upload_allowed(app, work)? || preview_file_version(path) != uploaded_version {
        return Ok(None);
    }
    refresh_connection(app).await?;
    if !upload_allowed(app, work)? {
        return Ok(None);
    }
    if !work.explicit && !library::has_recorded_remote_name(&open_library(app)?, &work.identity, rel)? {
        let listing = remote::remote_dir(base, "Clips");
        let files = run_rclone(app, remote::lsjson_args(&cfg, &listing)).await?;
        if !upload_allowed(app, work)? {
            return Ok(None);
        }
        let provider = settings.remote_provider.as_deref().unwrap_or_default();
        if remote::contains_recording(&files, provider, rel)? {
            library::record_sync_conflict(&open_library(app)?, &work.identity, rel)?;
            return Ok(Some(format!("Review the recording on both sides before uploading {rel}.")));
        }
    }
    let remote_video = remote::remote_dir(base, &format!("Clips/{rel}"));
    let upload_result = run_rclone(app, remote::copyto_args(&cfg, &upload_path, &remote_video)).await;
    drop(upload_stage);
    upload_result?;
    refresh_connection(app).await?;
    if !upload_allowed(app, work)? || preview_file_version(path) != uploaded_version {
        return Ok(None);
    }

    // 6. Upload the thumbnail (best-effort).
    if let Some(tp) = &thumb_path {
        let remote_thumb = remote::remote_dir(base, &format!("Thumbnails/{}.jpg", thumb_stem(&rel)));
        if let Err(e) = run_rclone(app, remote::copyto_args(&cfg, tp, &remote_thumb)).await {
            note = Some(append_note(note, format!("thumbnail upload failed: {e}")));
        }
    }

    refresh_connection(app).await?;
    if !upload_allowed(app, work)? || preview_file_version(path) != uploaded_version {
        return Ok(note);
    }
    {
        let conn = open_library(app)?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if !sync::may_upload(library::exclusion(&tx, &work.identity, rel)?, work.explicit) {
            return Ok(note);
        }
        library::sync_state_upsert(&tx, &work.identity, &path_str, orig_size, orig_mtime, rel)?;
        if work.explicit {
            library::clear_exclusion(&tx, &work.identity, rel)?;
            library::clear_sync_conflict(&tx, &work.identity, rel)?;
        }
        library::mark_index_dirty(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    enqueue_index_sync(app);

    // 9. Optional local shrink (keeps the original untouched on any failure).
    if let Some(percent) = settings.local_size_percent {
        let _edit = reversible_trim::FILE_EDIT.lock().await;
        if !upload_allowed(app, work)?
            || reversible_trim::original_exists(path).unwrap_or(true)
            || preview_file_version(path) != uploaded_version
            || library::should_preserve_local(&open_library(app)?, &path_str)?
        {
            return Ok(note);
        }
        if let Err(e) = shrink_local(
            app,
            work,
            orig_size,
            uploaded_version,
            &meta,
            percent,
            &device,
        )
        .await
        {
            note = Some(append_note(note, format!("local shrink skipped: {e}")));
        }
    }

    Ok(note)
}

/// Joins a secondary note onto an optional primary one.
fn append_note(existing: Option<String>, extra: String) -> String {
    match existing {
        Some(n) => format!("{n}; {extra}"),
        None => extra,
    }
}

async fn validate_reencode(
    app: &tauri::AppHandle,
    path: &Path,
    staged: &str,
    before: &ClipMeta,
) -> Result<ClipMeta, String> {
    let container = media::reencode_container(path).ok_or("unsupported recording container")?;
    let encoded = probe_path(app, staged).await?;
    if !encoded.duration_secs.is_finite()
        || encoded.duration_secs <= 0.0
        || (encoded.duration_secs - before.duration_secs).abs() > 0.25
        || !encoded.container.split(',').any(|name| name == container)
        || encoded.video_codec != "h264"
        || (encoded.width, encoded.height) != (before.width, before.height)
        || encoded.audio_tracks.len() != before.audio_tracks.len()
        || !encoded
            .audio_tracks
            .iter()
            .zip(&before.audio_tracks)
            .all(|(a, b)| a.channels == b.channels)
    {
        return Err(
            "The re-encoded recording changed duration, container, video or audio tracks.".into(),
        );
    }
    Ok(encoded)
}

async fn shrink_local(
    app: &tauri::AppHandle,
    work: &UploadWork,
    orig_size: u64,
    uploaded_version: i64,
    before: &ClipMeta,
    percent: u8,
    device: &ExportDevice,
) -> Result<(), String> {
    let path = &work.path;
    let source = path.to_string_lossy();
    media::reencode_container(path).ok_or("unsupported recording container")?;
    let target = Publication::new(path, []).map_err(|e| e.to_string())?;
    let (video, audio) = compute_target_bitrates(
        media::percent_target_mb(orig_size, percent),
        before.duration_secs,
    )?;
    let mut stage = StagingDir::new(path).map_err(|e| e.to_string())?;
    let file = stage.output(path);
    let output = file.to_string_lossy();
    run_ffmpeg_plain(
        app,
        media::build_size_reencode_args(&source, &output, video, audio, device),
    )
    .await?;
    let mut encoded = validate_reencode(app, path, &output, before).await?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size >= orig_size {
        return Err("The new recording would not be smaller.".into());
    }
    let conn = open_library(app)?;
    if preview_file_version(path) != uploaded_version
        || !upload_allowed(app, work)?
        || resolve_settings(app).and_then(|settings| settings.local_size_percent) != Some(percent)
        || reversible_trim::original_exists(path).unwrap_or(true)
        || library::should_preserve_local(&conn, &source)?
    {
        return Err("The recording or sync settings changed during encoding.".into());
    }
    std::fs::set_permissions(
        &file,
        path.metadata().map_err(|e| e.to_string())?.permissions(),
    )
    .map_err(|e| e.to_string())?;
    let mtime = file_mtime_unix(&file);
    encoded.file_mtime = Some(mtime);
    reversible_trim::replace_recording(
        &conn,
        &mut stage,
        &target,
        &file,
        |tx| {
            if library::should_preserve_local(tx, &source)?
                || !sync::may_upload(
                    library::exclusion(tx, &work.identity, &work.rel)?,
                    work.explicit,
                )
            {
                return Err("This recording is protected from local compression.".into());
            }
            library::upsert_clip(tx, &source, &encoded, None)?;
            tx.execute(
                "UPDATE clips SET thumbnail_path = NULL WHERE path = ?1",
                [source.as_ref()],
            )
            .map_err(|e| e.to_string())?;
            library::sync_state_upsert(tx, &work.identity, &source, size, mtime, &work.rel)
        },
        || {
            resolve_settings(app).and_then(|settings| settings.local_size_percent) == Some(percent)
                && current_identity(app).as_deref() == Some(&work.identity)
                && app.state::<SyncEngine>().generation.load(Ordering::SeqCst) == work.generation
        },
    )?;
    let _ = app.emit("library-changed", ());
    Ok(())
}

async fn read_identity_response(
    mut events: tauri::async_runtime::Receiver<tauri_plugin_shell::process::CommandEvent>,
    deadline: std::time::Duration,
) -> Result<Result<String, &'static str>, tokio::time::error::Elapsed> {
    use tauri_plugin_shell::process::CommandEvent;
    tokio::time::timeout(deadline, async {
        let mut output = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                CommandEvent::Stdout(line) => {
                    output.extend(line);
                    output.push(b'\n');
                }
                CommandEvent::Terminated(status) if status.code == Some(0) => {
                    return String::from_utf8(output).map_err(|_| "Invalid sync tool output.");
                }
                CommandEvent::Terminated(_) | CommandEvent::Error(_) => break,
                _ => {}
            }
        }
        Err("The remote account or folder could not be verified.")
    }).await
}

async fn identity_probe(app: &tauri::AppHandle, args: Vec<String>) -> Result<String, String> {
    let (events, child) = app.shell().sidecar("snippit-rclone")
        .and_then(|command| command.args(args).spawn())
        .map_err(|_| "The private sync tool could not start.".to_owned())?;
    match read_identity_response(events, std::time::Duration::from_secs(15)).await {
        Ok(result) => result.map_err(str::to_owned),
        Err(_) => {
            let _ = child.kill();
            Err("Checking the storage connection timed out. Retry when it is reachable.".into())
        }
    }
}

async fn probe_directory(
    app: &tauri::AppHandle,
    cfg: &Path,
    parent: &str,
    name: &str,
) -> Result<Option<String>, String> {
    let json = identity_probe(app, remote::folder_identity_args(cfg, parent)).await?;
    remote::folder_id(&json, name)
}

async fn probe_oauth(
    app: &tauri::AppHandle,
    provider: &str,
    base: Option<&str>,
) -> Result<remote::OAuthIdentity, String> {
    let cfg = rclone_config_path(app)?;
    let account = identity_probe(app, remote::account_args(&cfg)).await?;
    let principal = remote::account_id(provider, &account)?;
    let snippit = probe_directory(app, &cfg, &remote_base_target(base), "Snippit")
        .await?.ok_or("The remote Snippit folder is missing. Reconnect to set up storage again.")?;
    let clips = probe_directory(app, &cfg, &remote::remote_dir(base, ""), "Clips")
        .await?.ok_or("The remote Clips folder is missing. Reconnect to set up storage again.")?;
    if clips == snippit {
        return Err("The remote folders returned the same ID.".into());
    }
    Ok(remote::OAuthIdentity::new(provider, base, principal, snippit, clips))
}

fn reject_shared_target(app: &tauri::AppHandle, observed: &remote::OAuthIdentity) -> Result<(), String> {
    for old in library::verified_oauth_targets(&open_library(app)?)? {
        if remote::OAuthIdentity::from_key(&old)
            .is_some_and(|known| observed.same_target_other_principal(&known))
        {
            return Err("This shared folder was previously connected with a different account. Reconnect with that account or select a different folder.".into());
        }
    }
    Ok(())
}

async fn verify_reconciliation_file<F>(
    cfg: &Path,
    path: &Path,
    size: u64,
    mtime: i64,
    (kind, expected): (&str, &str),
    run: impl FnOnce(Vec<String>) -> F,
) -> Option<i64>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let before = preview_file_version(path);
    let mut args = remote::base_args(cfg);
    args.extend([
        "hashsum".into(),
        kind.into(),
        path.to_string_lossy().into_owned(),
    ]);
    let local = run(args).await.ok()?;
    let checksum = local.split_whitespace().next()?;
    (checksum.eq_ignore_ascii_case(expected)
        && preview_file_version(path) == before
        && path.metadata().is_ok_and(|meta| meta.len() == size)
        && file_mtime_unix(path) == mtime)
        .then_some(before)
}

async fn reconcile_remote(
    app: &tauri::AppHandle,
    verified: &VerifiedConnection,
) -> Result<(), String> {
    let cfg = rclone_config_path(app)?;
    let clips = verified.root.join("Clips");
    let dir = remote::remote_dir(verified.base.as_deref(), "Clips");
    let args = remote::reconciliation_listing_args(&cfg, &dir, &verified.provider);
    let output = run_rclone(app, args).await?;
    let local = scan_local_files(&clips);
    let lookup_name = |name: &str| {
        if verified.provider == "dropbox" {
            name.to_lowercase()
        } else {
            name.to_owned()
        }
    };
    let mut remote_by_name: HashMap<_, Vec<_>> = HashMap::new();
    for entry in remote::file_listing(&output)? {
        remote_by_name
            .entry(lookup_name(&entry.path))
            .or_default()
            .push(entry);
    }
    let (tracked, held) = {
        let conn = open_library(app)?;
        let tracked = library::sync_state_list(&conn, &verified.identity)?
            .into_iter()
            .map(|row| row.remote_name)
            .collect::<HashSet<_>>();
        let mut held = HashSet::new();
        if verified.provider != "sftp" {
            for (path, _, _) in &local {
                if let Some(rel) = sync::rel_name(&clips, path) {
                    if library::quarantined_sync_name(&conn, &rel)? {
                        held.insert(rel);
                    }
                }
            }
        }
        (tracked, held)
    };
    let mut matches = Vec::new();
    let mut conflicts = Vec::new();
    for (path, size, mtime) in local {
        let Some(rel) = sync::rel_name(&clips, &path) else {
            continue;
        };
        if bundle::safe_relative(&rel).ok().as_deref() != Some(&rel) || tracked.contains(&rel) {
            continue;
        }
        if held.contains(&rel) {
            conflicts.push(rel);
            continue;
        }
        let Some(entries) = remote_by_name.get(&lookup_name(&rel)) else {
            continue;
        };
        if let Some(checksum) =
            remote::reconciliation_checksum(&verified.provider, &rel, size, entries)
        {
            if let Some(before) =
                verify_reconciliation_file(&cfg, &path, size, mtime, checksum, |args| {
                    run_rclone(app, args)
                })
                .await
            {
                matches.push((path, rel, size, mtime, before));
                continue;
            }
        }
        conflicts.push(rel);
    }
    if app.state::<SyncEngine>().generation.load(Ordering::SeqCst) != verified.generation {
        return Err("The storage connection changed during verification.".into());
    }
    let conn = open_library(app)?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut adopted = Vec::new();
    for (path, name, size, mtime, before) in matches {
        if preview_file_version(&path) == before
            && library::exclusion(&tx, &verified.identity, &name)?.is_none()
        {
            let path = path.to_string_lossy().into_owned();
            library::sync_state_upsert(&tx, &verified.identity, &path, size, mtime, &name)?;
            library::clear_sync_conflict(&tx, &verified.identity, &name)?;
            adopted.push((path, name));
        }
    }
    remember_index_baseline(&tx, &verified.identity, &adopted)?;
    for name in conflicts {
        library::record_sync_conflict(&tx, &verified.identity, &name)?;
    }
    tx.commit().map_err(|e| e.to_string())
}

// Called with remote_gate held. A stored identity is a comparison key until
// the current account and folders have been verified.
async fn refresh_connection(app: &tauri::AppHandle) -> Result<VerifiedConnection, String> {
    let engine = app.state::<SyncEngine>();
    match check_connection(app).await {
        Ok(verified) => {
            let was_ready = engine.verified.lock().unwrap().is_some();
            *engine.verified.lock().unwrap() = Some(verified.clone());
            if !was_ready {
                set_status(app, "idle", None);
            }
            Ok(verified)
        }
        Err(error) => {
            *engine.verified.lock().unwrap() = None;
            set_status(app, "paused", Some(error.clone()));
            Err(error)
        }
    }
}

async fn check_connection(app: &tauri::AppHandle) -> Result<VerifiedConnection, String> {
    let engine = app.state::<SyncEngine>();
    let generation = engine.generation.load(Ordering::SeqCst);
    if engine.transition.load(Ordering::SeqCst) != 0 {
        return Err("The storage connection is being changed.".into());
    }
    let root = resolve_root(app)?;
    let settings = setup::read_settings_or_default(&root);
    let provider = settings.remote_provider.ok_or("No remote storage is connected.")?;
    let base = settings.remote_base_path;
    let expected = settings.remote_identity;
    let identity = if provider == "sftp" {
        expected.clone().filter(|key| key.starts_with("sftp:"))
            .ok_or("Reconnect the SFTP storage first.")?
    } else {
        let observed = probe_oauth(app, &provider, base.as_deref()).await?;
        reject_shared_target(app, &observed)?;
        observed.confirm_saved_key(expected.as_deref())?
    };
    let verified = VerifiedConnection { root, provider, base, identity, generation };
    let already_verified = verified_connection(app)
        .is_some_and(|current| current.identity == verified.identity);
    if !already_verified {
        reconcile_remote(app, &verified).await?;
    }
    if engine.generation.load(Ordering::SeqCst) != generation {
        return Err("The storage connection changed during verification.".into());
    }
    if !already_verified && verified.provider != "sftp" {
        library::record_verified_oauth_target(&open_library(app)?, &verified.identity)?;
    }
    if expected.as_deref() != Some(&verified.identity) {
        setup::update_settings(&verified.root, |settings| {
            if settings.remote_provider.as_deref() != Some(&verified.provider)
                || settings.remote_base_path != verified.base || settings.remote_identity != expected
            {
                return Err("The storage connection changed during verification.".into());
            }
            settings.remote_identity = Some(verified.identity.clone());
            Ok(())
        })?;
    }
    Ok(verified)
}

async fn finalize_connect(
    app: &tauri::AppHandle,
    provider: &str,
    identity_host: Option<&str>,
    user: Option<&str>,
    base_path: Option<String>,
    transition: &SyncTransition<'_>,
) -> Result<(), String> {
    let cfg = rclone_config_path(app)?;
    let base = base_path.as_deref();
    transition.check()?;
    if provider == "sftp" {
        run_rclone(app, remote::lsd_check_args(&cfg, &remote_base_target(base))).await?;
        transition.check()?;
        run_rclone(app, remote::mkdir_args(&cfg, &remote::remote_dir(base, "Clips"))).await?;
        transition.check()?;
        run_rclone(app, remote::mkdir_args(&cfg, &remote::remote_dir(base, "Thumbnails"))).await?;
    } else {
        let account = identity_probe(app, remote::account_args(&cfg)).await?;
        let principal = remote::account_id(provider, &account)?;
        let parent = probe_directory(app, &cfg, &remote_base_target(base), "Snippit").await?;
        let clips = if let Some(snippit) = parent {
            let clips = probe_directory(app, &cfg, &remote::remote_dir(base, ""), "Clips").await?;
            let observed = remote::OAuthIdentity::new(
                provider, base, principal, snippit, clips.clone().unwrap_or_default(),
            );
            reject_shared_target(app, &observed)?;
            clips
        } else {
            None
        };
        transition.check()?;
        if clips.is_none() {
            run_rclone(app, remote::mkdir_args(&cfg, &remote::remote_dir(base, "Clips"))).await?;
        }
    }

    let identity = match provider {
        "sftp" => remote::identity(provider, identity_host, user, base),
        _ => {
            let observed = probe_oauth(app, provider, base).await?;
            reject_shared_target(app, &observed)?;
            observed.key()?
        }
    };
    transition.check()?;
    let root = resolve_root(app)?;
    setup::update_settings(&root, |settings| {
        settings.remote_provider = Some(provider.to_owned());
        settings.remote_base_path = base_path;
        settings.remote_identity = Some(identity);
        Ok(())
    })?;
    transition.finish()?;
    refresh_connection(app).await?;
    enqueue_verified_scan(app);
    Ok(())
}

struct SyncTransition<'a> {
    engine: &'a SyncEngine,
    generation: u64,
}

impl SyncTransition<'_> {
    fn check(&self) -> Result<(), String> {
        (self.engine.generation.load(Ordering::SeqCst) == self.generation)
            .then_some(()).ok_or("A newer storage connection change was requested.".into())
    }

    fn finish(&self) -> Result<(), String> {
        self.engine.transition.compare_exchange(
            self.generation, 0, Ordering::SeqCst, Ordering::SeqCst,
        ).map_err(|_| "A newer storage connection change was requested.".to_owned())?;
        self.check()
    }
}

impl Drop for SyncTransition<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn invalidate_sync(engine: &SyncEngine) -> SyncTransition<'_> {
    let generation = {
        let mut verified = engine.verified.lock().unwrap();
        let generation = engine.generation.fetch_add(1, Ordering::SeqCst) + 1;
        engine.transition.store(generation, Ordering::SeqCst);
        *verified = None;
        generation
    };
    let mut queue = engine.queue.lock().unwrap();
    queue.clear();
    engine.index_pending.store(false, Ordering::SeqCst);
    SyncTransition { engine, generation }
}

fn pause_connection(app: &tauri::AppHandle) -> Result<(), String> {
    setup::update_settings(&resolve_root(app)?, |settings| {
        settings.remote_provider = None;
        settings.remote_base_path = None;
        Ok(())
    })
    .map(|_| ())
}

/// Connects an SFTP remote (password or key-file auth), validates it, and starts
/// syncing.
#[tauri::command]
async fn storage_connect_sftp(
    app: tauri::AppHandle,
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    key_file: Option<String>,
    base_path: Option<String>,
) -> Result<(), String> {
    let cfg = rclone_config_path(&app)?;
    let auth = match (password, key_file) {
        (Some(p), _) if !p.is_empty() => remote::SftpAuth::Password(p),
        (_, Some(k)) if !k.is_empty() => remote::SftpAuth::KeyFile(k),
        _ => return Err("SFTP requires a password or a key file.".to_string()),
    };
    let engine = app.state::<SyncEngine>();
    let transition = invalidate_sync(&engine);
    let _gate = engine.remote_gate.lock().await;
    transition.check()?;
    pause_connection(&app)?;
    set_status(&app, "syncing", Some("Connecting to storage…".into()));
    run_rclone(&app, remote::create_sftp_args(&cfg, &host, port, &user, &auth)).await?;
    let identity_host = format!("{host}:{port}");
    finalize_connect(&app, "sftp", Some(&identity_host), Some(&user), base_path, &transition).await
}

/// Connects an OAuth remote (Dropbox / Google Drive). rclone opens the system
/// browser and blocks until the user approves — this can take minutes.
#[tauri::command]
async fn storage_connect_oauth(
    app: tauri::AppHandle,
    provider: String,
    base_path: Option<String>,
) -> Result<(), String> {
    if !matches!(provider.as_str(), "drive" | "dropbox") {
        return Err("Unsupported cloud storage provider.".into());
    }
    let engine = app.state::<SyncEngine>();
    let transition = invalidate_sync(&engine);
    let _gate = engine.remote_gate.lock().await;
    transition.check()?;
    pause_connection(&app)?;
    let cfg = rclone_config_path(&app)?;
    set_status(&app, "syncing", Some("Waiting for browser authorization…".to_string()));
    let result = run_rclone(&app, remote::create_oauth_args(&cfg, &provider)).await;
    if let Err(e) = result {
        set_status(&app, "error", Some(format!("Authorization failed: {e}")));
        return Err(e);
    }
    finalize_connect(&app, &provider, None, None, base_path, &transition).await
}

/// Disconnects the remote: deletes the rclone remote config, clears
/// provider/base and the queue, but KEEPS `remote_identity` and `sync_state` so
/// reconnecting the same remote resumes rather than re-uploading.
#[tauri::command]
async fn storage_disconnect(app: tauri::AppHandle) -> Result<(), String> {
    let engine = app.state::<SyncEngine>();
    let transition = invalidate_sync(&engine);
    let _gate = engine.remote_gate.lock().await;
    transition.check()?;
    pause_connection(&app)?;
    let cfg = rclone_config_path(&app)?;
    let _ = run_rclone(&app, remote::delete_remote_args(&cfg)).await; // best-effort
    set_status(&app, "idle", None);
    Ok(())
}

/// Current sync status snapshot.
#[tauri::command]
fn storage_status(app: tauri::AppHandle) -> Result<StorageStatus, String> {
    Ok(current_status(&app))
}

/// Lists the remote/local diff for the "what's on each side" view. Fails fast on
/// any rclone error (no partial diff).
#[tauri::command]
async fn storage_scan_diff(app: tauri::AppHandle) -> Result<sync::SyncDiff, String> {
    let engine = app.state::<SyncEngine>();
    let _gate = engine.remote_gate.lock().await;
    let verified = refresh_connection(&app).await?;
    let (root, base) = (verified.root, verified.base);
    let cfg = rclone_config_path(&app)?;
    let json = run_rclone(
        &app,
        remote::lsjson_args(&cfg, &remote::remote_dir(base.as_deref(), "Clips")),
    )
    .await?;
    if current_identity(&app).as_deref() != Some(&verified.identity)
        || engine.generation.load(Ordering::SeqCst) != verified.generation
    {
        return Err("The connection changed. Scan again before retrying.".into());
    }
    let remote_files = remote::parse_lsjson(&json)?;
    let clips_dir = root.join("Clips");
    let local: Vec<(String, u64, i64)> = scan_local_files(&clips_dir)
        .into_iter()
        .filter_map(|(p, s, m)| sync::rel_name(&clips_dir, &p).map(|rel| (rel, s, m)))
        .collect();
    let mut diff = sync::diff(&local, &remote_files);
    let conn = open_library(&app)?;
    let ledger: HashMap<_, _> = library::sync_state_list(&conn, &verified.identity)?
        .into_iter()
        .map(|row| (row.remote_name.clone(), row))
        .collect();
    let local_by_name: HashMap<_, _> = local
        .iter()
        .map(|(name, size, mtime)| (name.as_str(), (*size, *mtime)))
        .collect();
    let identity = current_identity(&app);
    for file in remote_files {
        if let Some(&(size, mtime)) = local_by_name.get(file.path.as_str()) {
            let path = join_rel(&clips_dir, &file.path);
            let indexed = library::clip_id_by_path(&conn, &path.to_string_lossy())?.is_some();
            if !indexed
                || !ledger
                    .get(&file.path)
                    .is_some_and(|row| row.size_bytes == size && row.mtime == mtime)
            {
                if let Some(identity) = &identity {
                    library::record_sync_conflict(&conn, identity, &file.path)?;
                }
                diff.conflicts.push(file.path.clone());
                diff.remote_only.push(file);
            }
        }
    }
    Ok(diff)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteImportReport {
    imported: usize,
    failed: Vec<(String, String)>,
    metadata_warning: Option<String>,
}

#[tauri::command]
async fn storage_import_clips(
    app: tauri::AppHandle,
    rel_names: Vec<String>,
) -> Result<RemoteImportReport, String> {
    let engine = app.state::<SyncEngine>();
    let _gate = engine.remote_gate.lock().await;
    let verified = refresh_connection(&app).await?;
    let generation = verified.generation;
    let (identity, root, base) = (verified.identity, verified.root, verified.base);
    let cfg = rclone_config_path(&app)?;
    let clips = root.join("Clips");
    let listing = remote::remote_dir(base.as_deref(), "Clips");
    let json = run_rclone(&app, remote::lsjson_args(&cfg, &listing)).await?;
    let remote_files: HashMap<_, _> = remote::parse_lsjson(&json)?
        .into_iter()
        .map(|f| (f.path, f.size))
        .collect();
    let (index, metadata_warning) =
        match download_remote_index(&app, &root, base.as_deref(), &cfg).await {
            Ok(index) => (index, None),
            Err(e) => (
                None,
                Some(format!("Recording details could not be restored: {e}")),
            ),
        };
    let mut report = RemoteImportReport {
        imported: 0,
        failed: Vec::new(),
        metadata_warning,
    };
    let mut seen = HashSet::new();
    for rel in rel_names {
        if !seen.insert(rel.clone()) {
            continue;
        }
        let result = async {
            if engine.generation.load(Ordering::SeqCst) != generation
                || current_identity(&app).as_deref() != Some(&identity)
            {
                return Err("The connection changed. Scan again before retrying.".into());
            }
            if bundle::safe_relative(&rel)? != rel || !setup::is_video_extension(Path::new(&rel)) {
                return Err("Invalid remote recording name.".into());
            }
            let expected = *remote_files
                .get(&rel)
                .ok_or("The recording is missing on the server.")?;
            let local = join_rel(&clips, &rel);
            ensure_restore_parent(&clips, &local)?;
            let target = Publication::new(&local, []).map_err(|e| e.to_string())?;
            if local.symlink_metadata().is_ok() {
                library::record_sync_conflict(&open_library(&app)?, &identity, &rel)?;
                return Err("A local file occupies this path. Move it before retrying.".into());
            }
            let mut stage = StagingDir::new(&local).map_err(|e| e.to_string())?;
            let staged = stage.output(&local);
            let remote = remote::remote_dir(base.as_deref(), &format!("Clips/{rel}"));
            run_rclone(
                &app,
                remote::download_args(&cfg, &remote, &staged.to_string_lossy()),
            )
            .await?;
            let size = staged.metadata().map_err(|e| e.to_string())?.len();
            if size == 0 || size != expected {
                return Err("Downloaded size does not match the server listing.".into());
            }
            let current = refresh_connection(&app).await?;
            if current.identity != identity || current.generation != generation {
                return Err("The connection changed. Scan again before retrying.".into());
            }
            let meta = probe_path(&app, &staged.to_string_lossy()).await?;
            if !meta.duration_secs.is_finite() || meta.duration_secs <= 0.0 {
                return Err("Downloaded recording has no playable duration.".into());
            }
            let _edit = reversible_trim::FILE_EDIT.lock().await;
            if engine.generation.load(Ordering::SeqCst) != generation {
                return Err("The connection changed. Scan again before retrying.".into());
            }
            let conn = open_library(&app)?;
            let path = local.to_string_lossy();
            bundle::publish_recording(&conn, &mut stage, &target, &staged, |tx| {
                if engine.generation.load(Ordering::SeqCst) != generation {
                    return Err("The connection changed. Scan again before retrying.".into());
                }
                if library::exclusion(tx, &identity, &rel)? == Some(true) {
                    return Err("Server deletion is pending for this recording.".into());
                }
                let row = library::upsert_clip(tx, &path, &meta, None)?;
                if let Some(entry) = index
                    .as_ref()
                    .and_then(|index| index.clips.iter().find(|e| e.rel_path == rel))
                {
                    apply_index_clip(tx, row.id, entry)?;
                }
                library::sync_state_upsert(tx, &identity, &path, size, file_mtime_unix(&staged), &rel)?;
                remember_index_baseline(tx, &identity, &[(path.to_string(), rel.clone())])?;
                library::clear_sync_conflict(tx, &identity, &rel)
            })?;
            Ok::<(), String>(())
        }
        .await;
        match result {
            Ok(()) => report.imported += 1,
            Err(error) => report.failed.push((rel, error)),
        }
    }
    if report.imported > 0 {
        let _ = app.emit("library-changed", ());
    }
    emit_status(&app);
    Ok(report)
}

fn ensure_restore_parent(clips: &Path, file: &Path) -> Result<(), String> {
    let parent = file.parent().ok_or("Download destination has no parent.")?;
    for ancestor in parent
        .ancestors()
        .take_while(|path| path.starts_with(clips))
    {
        match ancestor.symlink_metadata() {
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("Unsafe download folder: {}", ancestor.display()))
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())
}

/// Deletes a clip from the remote: the video, its thumbnail (best-effort), the
/// `sync_state` row, and refreshes the remote index.
#[tauri::command]
async fn storage_delete_remote(app: tauri::AppHandle, rel_name: String) -> Result<(), String> {
    if bundle::safe_relative(&rel_name)? != rel_name {
        return Err("Invalid remote clip name.".into());
    }
    let identity = current_identity(&app).ok_or("Reconnect the storage account first.")?;
    let engine = app.state::<SyncEngine>();
    let generation = engine.generation.load(Ordering::SeqCst);
    library::set_exclusion(&open_library(&app)?, &identity, &rel_name, true)?;
    engine
        .queue
        .lock()
        .unwrap()
        .retain(|work| work.identity != identity || work.rel != rel_name);
    let _gate = engine.remote_gate.lock().await;
    if current_identity(&app).as_deref() != Some(&identity)
        || engine.generation.load(Ordering::SeqCst) != generation
    {
        return Err("Storage connection changed. Reconnect and retry the pending deletion.".into());
    }
    finish_remote_deletion(&app, &identity, &rel_name).await?;
    enqueue_index_sync(&app);
    emit_status(&app);
    Ok(())
}

async fn resume_remote_deletions(app: &tauri::AppHandle) -> Result<(), String> {
    let Some(identity) = current_identity(app) else {
        return Ok(());
    };
    let pending = library::pending_deletions(&open_library(app)?, &identity)?;
    for name in pending {
        finish_remote_deletion(app, &identity, &name).await?;
    }
    Ok(())
}

async fn finish_remote_deletion(
    app: &tauri::AppHandle,
    identity: &str,
    rel_name: &str,
) -> Result<(), String> {
    if library::exclusion(&open_library(app)?, identity, rel_name)? != Some(true) {
        return Ok(());
    }
    let verified = refresh_connection(app).await?;
    if verified.identity != identity {
        return Err("The connection changed before the pending deletion.".into());
    }
    let base = verified.base;
    let cfg = rclone_config_path(app)?;
    let remote_file = remote::remote_dir(base.as_deref(), &format!("Clips/{rel_name}"));
    if let Err(failure) = run_rclone(app, remote::deletefile_args(&cfg, &remote_file)).await {
        let listing = remote::remote_dir(base.as_deref(), "Clips");
        let absent = match run_rclone(app, remote::lsjson_args(&cfg, &listing)).await {
            Ok(json) => !remote::parse_lsjson(&json)?
                .iter()
                .any(|file| file.path == rel_name),
            Err(_) => false,
        };
        if !absent {
            return Err(failure);
        }
    }
    refresh_connection(app).await?;
    if current_identity(app).as_deref() != Some(identity)
        || app.state::<SyncEngine>().generation.load(Ordering::SeqCst) != verified.generation
    {
        return Err("The connection changed during the pending deletion.".into());
    }
    let _ = run_rclone(
        app,
        remote::deletefile_args(
            &cfg,
            &remote::remote_dir(
                base.as_deref(),
                &format!("Thumbnails/{}.jpg", thumb_stem(&rel_name)),
            ),
        ),
    )
    .await;
    if current_identity(app).as_deref() != Some(identity)
        || app.state::<SyncEngine>().generation.load(Ordering::SeqCst) != verified.generation
    {
        return Err("The connection changed during the pending deletion.".into());
    }
    {
        let conn = open_library(app)?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        library::set_exclusion(&tx, identity, rel_name, false)?;
        library::sync_state_remove_by_remote_name(&tx, identity, rel_name)?;
        library::mark_index_dirty(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Fetches a remote clip's thumbnail into `Cache/remote-thumbs/` and returns the
/// local path (served lazily in the diff window via the media server).
#[tauri::command]
async fn storage_download_thumb(app: tauri::AppHandle, rel_name: String) -> Result<String, String> {
    let engine = app.state::<SyncEngine>();
    let _gate = engine.remote_gate.lock().await;
    let verified = refresh_connection(&app).await?;
    let (root, base) = (verified.root, verified.base);
    let cfg = rclone_config_path(&app)?;
    let filename = format!("{}.jpg", thumb_stem(&rel_name));
    if Path::new(&filename).file_name() != Some(std::ffi::OsStr::new(&filename))
        || (cfg!(windows) && filename.contains(':'))
    {
        return Err("Invalid thumbnail filename.".to_string());
    }
    let dir = root.join("Cache").join("remote-thumbs");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let local = dir.join(&filename);
    let local_str = local.to_string_lossy().to_string();
    let remote = remote::remote_dir(base.as_deref(), &format!("Thumbnails/{filename}"));
    run_rclone(&app, remote::download_args(&cfg, &remote, &local_str)).await?;
    app.state::<Arc<MediaAccess>>().register_generated(
        &local_str,
        None,
        GeneratedKind::Thumbnail,
    )?;
    Ok(local_str)
}

/// Fire-and-forget: re-plan the upload queue now (e.g. from a "Sync now" button).
#[tauri::command]
async fn sync_now(app: tauri::AppHandle) -> Result<(), String> {
    let engine = app.state::<SyncEngine>();
    let _gate = engine.remote_gate.lock().await;
    let verified = refresh_connection(&app).await?;
    if let Err(error) = reconcile_remote(&app, &verified).await {
        *engine.verified.lock().unwrap() = None;
        set_status(&app, "paused", Some(error.clone()));
        return Err(error);
    }
    enqueue_verified_scan(&app);
    Ok(())
}

/// Rel-names (paths relative to `Clips/`) of every clip recorded as uploaded.
/// Drives the library panel's "Delete from server" enablement.
#[tauri::command]
fn storage_synced_rel_names(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let Some(identity) = current_identity(&app) else {
        return Ok(Vec::new());
    };
    let conn = open_library(&app)?;
    Ok(library::sync_state_list(&conn, &identity)?
        .into_iter()
        .map(|r| r.remote_name)
        .collect())
}

/// Reads the sync-related settings (size targets + tray toggle).
#[tauri::command]
fn get_sync_settings(app: tauri::AppHandle) -> Result<SyncSettings, String> {
    let root = resolve_root(&app)?;
    let s = setup::read_settings_or_default(&root);
    Ok(SyncSettings {
        upload_size_percent: s.upload_size_percent,
        local_size_percent: s.local_size_percent,
        tray_enabled: s.tray_enabled.unwrap_or(true),
    })
}

/// Persists the sync-related settings. Percents, when set, must be integers in
/// 1–99 (IPC input is not trusted even though the UI validates too).
#[tauri::command]
fn set_sync_settings(
    app: tauri::AppHandle,
    upload_size_percent: Option<u8>,
    local_size_percent: Option<u8>,
    tray_enabled: bool,
) -> Result<(), String> {
    for p in [upload_size_percent, local_size_percent].into_iter().flatten() {
        if !(1..=99).contains(&p) {
            return Err(format!("Size percent must be between 1 and 99 (got {p})."));
        }
    }
    let root = resolve_root(&app)?;
    setup::update_settings(&root, |s| {
        s.upload_size_percent = upload_size_percent;
        s.local_size_percent = local_size_percent;
        s.tray_enabled = Some(tray_enabled);
        Ok(())
    })?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // WebKitGTK's EGL platform-display init aborts with "Could not create
    // default EGL display: EGL_BAD_PARAMETER" inside our AppImage, leaving a
    // blank gray window. Root cause: linuxdeploy bundles our own
    // libwayland-client.so (from the ubuntu-22.04 CI runner), which is older
    // than the host's Wayland/Mesa stack; WebKit's GPU/Web process (which
    // re-execs, so it picks up env vars set here) loads the mismatched
    // bundled copy instead of the host's and fails to create the display.
    // Disabling the DMABUF/compositing renderers alone does not avoid this -
    // preloading the host's libwayland-client.so does. Only applied for
    // AppImage runs (APPIMAGE env var, set by the AppImage runtime) so
    // native/deb builds keep GPU-accelerated rendering with the correctly
    // matched system libs.
    #[cfg(target_os = "linux")]
    if std::env::var_os("APPIMAGE").is_some() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");

        if std::env::var_os("LD_PRELOAD").is_none() {
            let candidates = [
                "/usr/lib/x86_64-linux-gnu/libwayland-client.so.0",
                "/usr/lib64/libwayland-client.so.0",
                "/usr/lib/libwayland-client.so.0",
            ];
            if let Some(host_lib) = candidates
                .iter()
                .find(|path| std::path::Path::new(path).exists())
            {
                std::env::set_var("LD_PRELOAD", host_lib);
            }
        }
    }

    let context = tauri::generate_context!();
    #[cfg(target_os = "linux")]
    let context = {
        // GTK uses the program name as the Wayland app ID. Match the desktop
        // entry basename so the compositor can resolve the native window icon.
        gtk::glib::set_prgname(context.config().product_name.as_deref());
        let mut context = context;
        if let Some(window) = context
            .config_mut()
            .app
            .windows
            .iter_mut()
            .find(|window| window.label == "main")
        {
            window.visible = false;
        }
        context
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            #[cfg(target_os = "linux")]
            if let Some(window) = app.get_webview_window("main") {
                use gtk::prelude::GtkWindowExt;

                // Tao installs a GTK header bar on Wayland. Remove it before the
                // first show so GTK can negotiate the desktop's default frame.
                window.gtk_window()?.set_titlebar(None::<&gtk::Widget>);
                window.show()?;
            }

            let (endpoint, access) = media_server::start(app.path().app_config_dir()?);
            app.manage(MediaEndpoint(endpoint));
            app.manage(access);
            app.manage(ImportPicks::default());
            app.manage(WatchStarted::default());
            app.manage(watcher::LiveWatchers::default());
            app.manage(InFlight(Arc::new(Mutex::new(HashSet::new()))));
            app.manage(TempArtifacts(Arc::new(Mutex::new(HashSet::new()))));
            // Sweep leftovers from earlier runs off the UI thread. Close-to-tray
            // means most sessions never reach a clean exit, so without this /tmp
            // would keep a copy of every previewed clip's audio tracks forever.
            let config_dir = app.path().app_config_dir()?;
            std::thread::spawn(move || {
                cache::sweep_temp_dir();
                if let Some(root) = setup::read_pointer_file(&config_dir) {
                    cache::sweep_dir(
                        &Path::new(&root).join("Cache").join("proxies"),
                        std::time::SystemTime::now(),
                        cache::MAX_AGE,
                    );
                }
            });
            app.manage(ExportJob::default());
            app.manage(RelocateJob::default());
            app.manage(BundleJob::default());
            app.manage(DeviceProbe::default());
            app.manage(PreviewProducers::default());
            app.manage(SyncEngine::default());
            // Start auto-import if already configured; a first-run launch starts
            // it from complete_setup instead.
            let mut recovery = reversible_trim::recover_exports(
                &app.path().app_config_dir()?.join("export-recovery"),
            );
            recovery.extend(recover_library(app.handle()));
            recovery.extend(start_watching(app.handle()));
            app.manage(StartupRecovery(recovery));
            // Resume any pending uploads planned before the last shutdown.
            enqueue_sync_scan(app.handle());
            // Periodic re-plan: pick up library additions and sync uploads the
            // live watcher may have missed. 300 s per spec.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                    scan_folders_now(&handle);
                    enqueue_sync_scan(&handle);
                }
            });
            // Tray icon: lets the app keep syncing with the window closed. Built
            // unconditionally — the close-to-tray behavior itself is gated on the
            // tray_enabled setting in on_window_event below.
            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::TrayIconBuilder;

                let open_item = MenuItem::with_id(app, "open", "Open Snippit", true, None::<&str>)?;
                let sync_item = MenuItem::with_id(app, "sync", "Sync now", true, None::<&str>)?;
                let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&open_item, &sync_item, &quit_item])?;
                TrayIconBuilder::with_id("main")
                    .icon(app.default_window_icon().unwrap().clone())
                    .menu(&menu)
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        "open" => {
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                        "sync" => enqueue_sync_scan(app),
                        "quit" => app.exit(0),
                        _ => {}
                    })
                    .build(app)?;
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Native OS drop over the window: validate in Rust before the Add
            // dialog can preselect anything (the frontend never supplies paths).
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                if window.label() == "main" {
                    handle_import_drop(window.app_handle(), paths.clone());
                }
            }
            // Close-to-tray (default on): hide instead of exiting so background
            // sync keeps running; the tray menu restores or quits.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let tray_on = resolve_settings(window.app_handle())
                    .map(|s| s.tray_enabled.unwrap_or(true))
                    .unwrap_or(true);
                if tray_on {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            probe_clip,
            export_trim,
            clip_original_status,
            recover_clip_original,
            edit_clip_file,
            export_compressed,
            export_sequence,
            cancel_export,
            get_media_endpoint,
            set_window_fullscreen,
            is_window_fullscreen,
            pick_video_file,
            claim_import_drop,
            prepare_audio_tracks,
            evict_preview,
            audio_chunk,
            prepare_video_only,
            get_app_root,
            library_recovery_warnings,
            check_root_dir_status,
            check_path_writable,
            complete_setup,
            add_to_library,
            list_library,
            remove_from_library,
            delete_clip_file,
            clip_delete_original,
            rescan_library,
            pick_import_paths,
            import_paths,
            set_clip_favorite,
            rename_library_clip,
            create_folder,
            list_folders,
            delete_folder,
            add_clip_to_folder,
            remove_clip_from_folder,
            list_clips_in_folder,
            list_unsorted_library,
            ensure_proxy,
            get_watched_folder,
            list_watched_folders,
            add_watched_folder,
            remove_watched_folder,
            relocate_watched_folder,
            cancel_relocate,
            export_library,
            import_library,
            cancel_bundle,
            list_export_devices,
            get_export_device,
            set_export_device,
            storage_connect_sftp,
            storage_connect_oauth,
            storage_disconnect,
            storage_status,
            storage_scan_diff,
            storage_import_clips,
            storage_delete_remote,
            storage_download_thumb,
            storage_synced_rel_names,
            sync_now,
            storage_upload_selected,
            get_sync_settings,
            set_sync_settings
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|handle, event| {
            // Clean quit: drop the preview-audio tracks this session extracted so
            // /tmp doesn't keep them. Crash leftovers are swept on the next launch
            // (cache.rs), and the sweep here also mops up chunk WAVs.
            if let tauri::RunEvent::Exit = event {
                handle.state::<watcher::LiveWatchers>().clear();
                if let Some(artifacts) = handle.try_state::<TempArtifacts>() {
                    let paths: Vec<PathBuf> = artifacts
                        .0
                        .lock()
                        .map(|set| set.iter().cloned().collect())
                        .unwrap_or_default();
                    cache::remove_paths(&paths);
                }
                cache::sweep_temp_dir();
            }
        });
}

#[cfg(test)]
mod job_tests {
    use super::*;

    fn test_rclone_binary() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "binaries/snippit-rclone-{}{}",
            env!("TAURI_ENV_TARGET_TRIPLE"),
            std::env::consts::EXE_SUFFIX,
        ))
    }

    fn test_rclone(args: Vec<String>) -> std::process::Output {
        std::process::Command::new(test_rclone_binary())
            .args(args)
            .output()
            .unwrap()
    }

    async fn test_rclone_stdout(args: Vec<String>) -> Result<String, String> {
        let output = test_rclone(args);
        if output.status.success() {
            Ok(String::from_utf8(output.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    #[test]
    fn identity_probe_does_not_accept_partial_output_on_timeout() {
        use tauri_plugin_shell::process::CommandEvent;
        tauri::async_runtime::block_on(async {
            let (events, receiver) = tauri::async_runtime::channel(2);
            events.send(CommandEvent::Stdout(br#"{"provider":"drive","account_id":"fixture"}"#.to_vec()))
                .await.unwrap();
            let result = read_identity_response(receiver, std::time::Duration::from_millis(10)).await;
            assert!(result.is_err());
            drop(events);
        });
    }

    #[test]
    fn a_newer_connection_intent_invalidates_the_in_flight_generation() {
        let engine = SyncEngine::default();
        let connecting = invalidate_sync(&engine);
        let disconnecting = invalidate_sync(&engine);
        assert!(connecting.check().is_err());
        drop(connecting);
        assert_eq!(engine.transition.load(Ordering::SeqCst), disconnecting.generation);
        assert!(disconnecting.finish().is_ok());
        assert_eq!(engine.transition.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn switching_between_verified_identities_keeps_files_and_deletions_in_their_store() {
        let stage = StagingDir::new(&std::env::temp_dir().join("account-stores")).unwrap();
        let root = stage.path();
        let db = root.join("library.db");
        let cfg = root.join("rclone.conf");
        std::fs::write(&cfg, "[snippit]\ntype = local\n").unwrap();
        let library_file = root.join("recording.mp4");
        std::fs::write(&library_file, b"recording").unwrap();
        let path = library_file.to_string_lossy().into_owned();
        let files = [(path.clone(), 9, 20)];
        let identity = |principal: &str| {
            let account = format!(r#"{{"provider":"drive","account_id":"{principal}"}}"#);
            let user = remote::account_id("drive", &account).unwrap();
            let snippit = format!(r#"[{{"Path":"Snippit","IsDir":true,"ID":"{principal}-parent"}}]"#);
            let clips = format!(r#"[{{"Path":"Clips","IsDir":true,"ID":"{principal}-clips"}}]"#);
            remote::OAuthIdentity::new(
                "drive", None, user,
                remote::folder_id(&snippit, "Snippit").unwrap().unwrap(),
                remote::folder_id(&clips, "Clips").unwrap().unwrap(),
            ).key().unwrap()
        };
        let run = |args| {
            let output = test_rclone(args);
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        let a = identity("account-a");
        let b = identity("account-b");
        let conn = library::open_db(&db).unwrap();
        for (key, folder) in [(&a, "a"), (&b, "b")] {
            let store = root.join(folder);
            let remote = format!("snippit:{}/recording.mp4", store.display());
            assert_eq!(sync::plan_uploads(&files, &library::sync_state_list(&conn, key).unwrap()), [path.clone()]);
            run(remote::copyto_args(&cfg, &path, &remote));
            library::sync_state_upsert(&conn, key, &path, 9, 20, "recording.mp4").unwrap();
            if key == &a {
                library::set_exclusion(&conn, &a, "recording.mp4", true).unwrap();
            } else {
                assert!(library::pending_deletions(&conn, &b).unwrap().is_empty());
            }
        }
        drop(conn);

        let reopened = library::open_db(&db).unwrap();
        let again = identity("account-a");
        assert_eq!(again, a);
        assert!(sync::plan_uploads(&files, &library::sync_state_list(&reopened, &again).unwrap()).is_empty());
        for pending in library::pending_deletions(&reopened, &again).unwrap() {
            let relative = format!("snippit:{}/{pending}", root.join("a").display());
            run(remote::deletefile_args(&cfg, &relative));
            library::set_exclusion(&reopened, &again, &pending, false).unwrap();
            library::sync_state_remove_by_remote_name(&reopened, &again, &pending).unwrap();
        }
        assert!(!root.join("a/recording.mp4").exists());
        assert_eq!(std::fs::read(root.join("b/recording.mp4")).unwrap(), b"recording");
        let excluded = library::exclusion(&reopened, &again, "recording.mp4").unwrap();
        assert!(!sync::may_upload(excluded, false));
        assert!(sync::may_upload(excluded, true));
    }

    #[test]
    fn sftp_reconciliation_requires_a_matching_checksum_from_the_server() {
        struct Server(std::process::Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let root = std::env::temp_dir().join(format!("sftp-reconcile-{}", uuid::Uuid::new_v4()));
        let store = root.join("remote");
        let clips = store.join("Snippit/Clips");
        std::fs::create_dir_all(&clips).unwrap();
        let name = "clip.mp4";
        std::fs::write(clips.join(name), b"clip bytes").unwrap();
        let local = root.join(name);
        std::fs::write(&local, b"clip bytes").unwrap();
        let cfg = root.join("rclone.conf");
        let log = root.join("server.log");
        let keys = root.join("authorized_keys");
        std::fs::write(&keys, "").unwrap();
        let password = "disposable-fixture";
        let obscured = test_rclone(vec!["obscure".into(), password.into()]);
        assert!(obscured.status.success());
        let obscured = String::from_utf8(obscured.stdout).unwrap();
        let mut server = Server(
            std::process::Command::new(test_rclone_binary())
                .args(["serve", "sftp"])
                .arg(&store)
                .args([
                    "--addr",
                    "127.0.0.1:0",
                    "--user",
                    "fixture",
                    "--pass",
                    password,
                ])
                .arg("--authorized-keys")
                .arg(&keys)
                .arg("--config")
                .arg(&cfg)
                .arg("--cache-dir")
                .arg(root.join("cache"))
                .arg("--log-file")
                .arg(&log)
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let port = loop {
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            if let Some(port) = log
                .lines()
                .find_map(|line| line.split_once("SFTP server listening on 127.0.0.1:"))
                .and_then(|(_, port)| port.trim().parse::<u16>().ok())
            {
                break port;
            }
            assert!(
                server.0.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline,
                "SFTP fixture did not start: {log}"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        let config = format!(
            "[snippit]\ntype = sftp\nhost = 127.0.0.1\nport = {port}\nuser = fixture\npass = {}\n",
            obscured.trim()
        );
        let listing = |overrides: &[&str]| {
            // rclone persists discoveries about the SFTP server in its config.
            std::fs::write(&cfg, &config).unwrap();
            let mut args =
                remote::reconciliation_listing_args(&cfg, "snippit:Snippit/Clips", "sftp");
            args.extend(overrides.iter().map(|arg| (*arg).to_owned()));
            let output = test_rclone(args);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            remote::file_listing(&String::from_utf8(output.stdout).unwrap()).unwrap()
        };
        let check_file = |checksum: (&str, &str)| {
            tauri::async_runtime::block_on(verify_reconciliation_file(
                &cfg,
                &local,
                10,
                file_mtime_unix(&local),
                checksum,
                test_rclone_stdout,
            ))
        };

        for (kind, flag) in [
            ("sha1", "--sftp-md5sum-command=none"),
            ("md5", "--sftp-sha1sum-command=none"),
        ] {
            let entries = listing(&[flag]);
            let (selected, expected) = remote::reconciliation_checksum("sftp", name, 10, &entries)
                .unwrap_or_else(|| panic!("missing {kind} in {entries:?}"));
            assert_eq!(selected, kind);
            assert!(check_file((kind, expected)).is_some());
        }
        let entries = listing(&[]);
        let (kind, expected) = remote::reconciliation_checksum("sftp", name, 10, &entries).unwrap();
        std::fs::write(&local, b"other data").unwrap();
        assert!(check_file((kind, expected)).is_none());
        let unavailable = listing(&["--sftp-disable-hashcheck"]);
        assert!(remote::reconciliation_checksum("sftp", name, 10, &unavailable).is_none());
        drop(server);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn first_index_sync_preserves_existing_metadata_without_a_local_baseline() {
        let conn = library::open_db(Path::new(":memory:")).unwrap();
        let remote: LibraryIndex = serde_json::from_str(
            r#"{"clips":[{
            "relPath":"recording.mp4","displayName":"Saved highlight","favorite":true,
            "folders":["Highlights"],"addedAt":23
        }]}"#,
        )
        .unwrap();
        let local: LibraryIndex = serde_json::from_str(
            r#"{"clips":[{
            "relPath":"recording.mp4","displayName":"recording","favorite":false,
            "folders":[],"addedAt":97
        }]}"#,
        )
        .unwrap();
        let merged = merge_index_snapshots(&conn, "local-test", Some(remote), None, local)
            .unwrap()
            .unwrap();
        let entry = &merged.clips[0];
        assert_eq!(entry.display_name, "Saved highlight");
        assert!(entry.favorite);
        assert_eq!(entry.folders, ["Highlights"]);
        assert_eq!(entry.added_at, 23);
    }

    #[test]
    fn adoption_keeps_later_local_edits_when_the_first_index_read_fails() {
        tauri::async_runtime::block_on(async {
            let root =
                std::env::temp_dir().join(format!("index-adoption-{}", uuid::Uuid::new_v4()));
            let store = root.join("store");
            std::fs::create_dir_all(store.join("Snippit")).unwrap();
            let cfg = root.join("rclone.conf");
            std::fs::write(
                &cfg,
                format!("[snippit]\ntype = alias\nremote = {}\n", store.display()),
            )
            .unwrap();
            let index_path = store.join("Snippit/library-index.json");
            let conn = library::open_db(&root.join("library.db")).unwrap();
            let identity = "local-test";
            let media = ClipMeta {
                duration_secs: 1.0,
                width: 10,
                height: 10,
                container: "mp4".into(),
                video_codec: "h264".into(),
                audio_tracks: vec![],
                captured_at: None,
                file_mtime: None,
            };
            let row = library::upsert_clip(&conn, "/source/Clips/a.mp4", &media, None).unwrap();
            let name = "a.mp4";
            let late_path = "/source/Clips/late.mp4";
            library::sync_state_upsert(&conn, identity, &row.path, 10, 20, name).unwrap();
            library::sync_state_upsert(&conn, identity, late_path, 10, 20, "late.mp4").unwrap();
            remember_index_baseline(
                &conn,
                identity,
                &[
                    (row.path.clone(), name.into()),
                    (late_path.into(), "late.mp4".into()),
                ],
            )
            .unwrap();
            let baseline = library::last_index_snapshot(&conn, identity)
                .unwrap()
                .unwrap();
            let dirty = library::dirty_revision(&conn, identity).unwrap();
            std::fs::write(&index_path, b"{").unwrap();
            assert!(read_remote_index(&root, None, &cfg, test_rclone_stdout)
                .await
                .is_err());
            assert_eq!(library::dirty_revision(&conn, identity).unwrap(), dirty);
            assert_eq!(
                library::last_index_snapshot(&conn, identity)
                    .unwrap()
                    .as_deref(),
                Some(baseline.as_str())
            );

            library::rename_clip(&conn, row.id, "Renamed locally").unwrap();
            library::set_favorite(&conn, row.id, true).unwrap();
            let late = library::upsert_clip(&conn, late_path, &media, None).unwrap();
            library::rename_clip(&conn, late.id, "Named after indexing").unwrap();
            library::set_exclusion(&conn, identity, "deleted.mp4", false).unwrap();
            std::fs::write(
                &index_path,
                r#"{"clips":[
                {"relPath":"a.mp4","displayName":"Saved highlight","favorite":false,
                 "folders":["Highlights"],"addedAt":23},
                {"relPath":"late.mp4","displayName":"Saved for later","favorite":true,
                 "folders":[],"addedAt":24},
                {"relPath":"remote-only.mp4","displayName":"Remote only","favorite":true,
                 "folders":[],"addedAt":25},
                {"relPath":"deleted.mp4","displayName":"Deleted","favorite":false,
                 "folders":[],"addedAt":26}
            ]}"#,
            )
            .unwrap();
            let remote = read_remote_index(&root, None, &cfg, test_rclone_stdout)
                .await
                .unwrap();
            let local = serde_json::from_str(&index_json(&conn, identity).unwrap()).unwrap();
            let baseline = serde_json::from_str(&baseline).unwrap();
            let merged = merge_index_snapshots(&conn, identity, remote, Some(baseline), local)
                .unwrap()
                .unwrap();
            assert_eq!(merged.clips[0].display_name, "Renamed locally");
            assert!(merged.clips[0].favorite);
            assert_eq!(merged.clips[0].folders, ["Highlights"]);
            assert_eq!(merged.clips[0].added_at, 23);
            assert_eq!(merged.clips[1].display_name, "Named after indexing");
            assert!(merged.clips[1].favorite);
            assert_eq!(merged.clips[1].added_at, 24);
            assert_eq!(merged.clips[2].display_name, "Remote only");
            assert_eq!(merged.clips.len(), 3);
            drop(conn);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[test]
    fn metadata_only_sync_round_trips_via_a_disposable_rclone_store() {
        let root = std::env::temp_dir().join(format!("index-sync-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let conn = library::open_db(&root.join("library.db")).unwrap();
        let audio_free = ClipMeta {
            duration_secs: 1.0,
            width: 10,
            height: 10,
            container: "mp4".into(),
            video_codec: "h264".into(),
            audio_tracks: vec![],
            captured_at: None,
            file_mtime: None,
        };
        let row = library::upsert_clip(&conn, "/source/Clips/a.mp4", &audio_free, None).unwrap();
        let revision = library::dirty_revision(&conn, "local-test")
            .unwrap()
            .unwrap();
        library::sync_state_upsert(&conn, "local-test", &row.path, 10, 20, "a.mp4").unwrap();
        library::acknowledge_index(&conn, "local-test", revision).unwrap();
        library::rename_clip(&conn, row.id, "From metadata sync").unwrap();
        library::set_favorite(&conn, row.id, true).unwrap();
        let folder = library::create_folder(&conn, "Highlights").unwrap();
        library::add_clip_to_folder(&conn, row.id, folder.id).unwrap();
        let revision = library::dirty_revision(&conn, "local-test")
            .unwrap()
            .unwrap();

        let local = root.join("library-index.json");
        let downloaded = root.join("restored.json");
        let cfg = root.join("rclone.conf");
        std::fs::write(&cfg, "[snippit]\ntype = local\n").unwrap();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        let remote = format!("snippit:{}/library-index.json", store.display());
        let run = test_rclone;
        let original = r#"{"clips":[{"relPath":"remote-only.mp4","displayName":"Remote only",
            "favorite":false,"folders":[],"addedAt":23}]}"#;
        std::fs::write(&local, original).unwrap();
        let upload = || run(remote::copyto_args(&cfg, &local.to_string_lossy(), &remote));
        let download = || run(remote::download_args(&cfg, &remote, &downloaded.to_string_lossy()));
        assert!(upload().status.success());
        assert!(download().status.success());
        let original = serde_json::from_slice(&std::fs::read(&downloaded).unwrap()).unwrap();
        let changes = serde_json::from_str(&index_json(&conn, "local-test").unwrap()).unwrap();
        let merged = merge_index_snapshots(&conn, "local-test", Some(original), None, changes)
            .unwrap().unwrap();
        std::fs::write(&local, serde_json::to_vec(&merged).unwrap()).unwrap();

        // No acknowledgment is permitted after a failed transfer.
        let invalid = root.join("missing.json");
        assert!(!run(remote::copyto_args(&cfg, &invalid.to_string_lossy(), &remote)).status.success());
        assert_eq!(library::dirty_revision(&conn, "local-test").unwrap(), Some(revision));
        assert!(upload().status.success());
        library::acknowledge_index(&conn, "local-test", revision).unwrap();
        assert_eq!(library::dirty_revision(&conn, "local-test").unwrap(), None);
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
        assert!(download().status.success());
        let index: LibraryIndex =
            serde_json::from_slice(&std::fs::read(&downloaded).unwrap()).unwrap();
        assert_eq!(index.clips[1].display_name, "Remote only");
        let dest = library::open_db(&root.join("restored.db")).unwrap();
        let restored =
            library::upsert_clip(&dest, "/restore/Clips/a.mp4", &audio_free, None).unwrap();
        apply_index_clip(&dest, restored.id, &index.clips[0]).unwrap();
        let restored = library::list_clips(&dest).unwrap().pop().unwrap();
        assert_eq!(restored.display_name, "From metadata sync");
        assert!(restored.favorite);
        let last_local = index_json(&conn, "local-test").unwrap();
        library::store_index_snapshot(&conn, "local-test", &last_local).unwrap();
        let mut edited_remote = index;
        edited_remote.clips[0].display_name = "Renamed on the other device".into();
        std::fs::write(store.join("library-index.json"), serde_json::to_vec(&edited_remote).unwrap())
            .unwrap();
        library::set_favorite(&conn, row.id, false).unwrap();
        assert!(download().status.success());
        let remote_snapshot = serde_json::from_slice(&std::fs::read(&downloaded).unwrap()).unwrap();
        let previous = library::last_index_snapshot(&conn, "local-test").unwrap()
            .map(|json| serde_json::from_str(&json).unwrap());
        let local = serde_json::from_str(&index_json(&conn, "local-test").unwrap()).unwrap();
        let merged = merge_index_snapshots(&conn, "local-test", Some(remote_snapshot), previous, local)
            .unwrap().unwrap();
        assert_eq!(merged.clips[0].display_name, "Renamed on the other device");
        assert!(!merged.clips[0].favorite);
        assert_eq!(merged.clips[1].display_name, "Remote only");
        let folder = library::folder_id_by_name(&dest, "Highlights")
            .unwrap()
            .unwrap();
        assert_eq!(
            library::list_clips_in_folder(&dest, folder).unwrap(),
            [restored]
        );
        drop(conn);
        drop(dest);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_concurrent_start_cannot_reset_an_existing_jobs_cancellation() {
        let slot = JobSlot::default();
        let job = slot.start().unwrap();
        slot.cancel();
        assert!(slot.cancelled());
        assert!(slot.start().is_err());
        assert!(slot.cancelled());
        drop(job);
        let _next = slot.start().unwrap();
        assert!(!slot.cancelled());
    }
}

#[cfg(test)]
mod import_pick_tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "snippit_import_pick_{name}_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn picker_validation_accepts_folders_and_videos_only_in_their_mode() {
        let root = temp_dir("modes");
        let folder = root.join("recordings");
        fs::create_dir(&folder).unwrap();
        let video = root.join("clip.MP4");
        fs::write(&video, b"v").unwrap();
        let notes = root.join("notes.txt");
        fs::write(&notes, b"t").unwrap();

        let video_canonical = dunce::canonicalize(&video).unwrap().to_string_lossy().into_owned();
        let folder_canonical = dunce::canonicalize(&folder).unwrap().to_string_lossy().into_owned();

        assert_eq!(
            validate_import_pick(&video, false, true).unwrap(),
            Some(video_canonical)
        );
        assert_eq!(validate_import_pick(&folder, true, false).unwrap(), Some(folder_canonical));
        assert_eq!(validate_import_pick(&folder, false, true).unwrap(), None);
        assert_eq!(validate_import_pick(&video, true, false).unwrap(), None);
        assert_eq!(validate_import_pick(&notes, true, true).unwrap(), None);
        assert!(validate_import_pick(&root.join("missing.mp4"), true, true).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unclaimed_drops_never_grant_import_picks() {
        let mut state = ImportPickState::default();
        let id = state.stage_drop(vec!["/clips/a.mp4".to_string()]);
        assert!(state.authorized.is_empty());
        assert!(!state.claim_drop(id + 1));
        assert!(state.authorized.is_empty());

        let newer = state.stage_drop(vec!["/clips/b.mp4".to_string()]);
        assert!(!state.claim_drop(id));
        assert!(state.authorized.is_empty());
        assert!(state.claim_drop(newer));
        assert!(state.authorized.contains(Path::new("/clips/b.mp4")));
        assert!(!state.authorized.contains(Path::new("/clips/a.mp4")));
    }

    #[test]
    fn picker_authorization_still_grants_picks_directly() {
        let mut state = ImportPickState::default();
        state.authorize(&["/clips/picked.mp4".to_string()]);
        assert!(state.authorized.contains(Path::new("/clips/picked.mp4")));
    }

    #[test]
    fn dropped_paths_keep_valid_picks_and_report_unsupported_ones() {
        let root = temp_dir("mixed");
        let folder = root.join("recording-folder");
        fs::create_dir(&folder).unwrap();
        let video = root.join("clip.mov");
        fs::write(&video, b"v").unwrap();
        let notes = root.join("notes.txt");
        fs::write(&notes, b"t").unwrap();
        let missing = root.join("gone.mp4");

        let drop = resolve_import_drop(vec![
            video.clone(),
            notes.clone(),
            video.clone(),
            folder.clone(),
            missing.clone(),
        ]);
        let canonical = |p: &PathBuf| dunce::canonicalize(p).unwrap().to_string_lossy().into_owned();
        assert_eq!(drop.paths, vec![canonical(&video), canonical(&folder)]);
        assert_eq!(
            drop.rejected,
            vec![
                notes.to_string_lossy().into_owned(),
                missing.to_string_lossy().into_owned()
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }
}
