import type { ExportResolution } from "./exportOptions";
import { Channel, invoke } from "@tauri-apps/api/core";

export interface AudioTrack {
  index: number;
  codec: string;
  channels: number;
  language: string | null;
}

export interface ClipMeta {
  durationSecs: number;
  width: number;
  height: number;
  container: string;
  videoCodec: string;
  audioTracks: AudioTrack[];
  /** Recording timestamp (Unix seconds) from container metadata, if present. */
  capturedAt: number | null;
  /** File mtime at probe time (Unix seconds) — the fallback sort key. */
  fileMtime: number | null;
}

export interface TrackConfig {
  streamIndex: number;
  enabled: boolean;
  volume: number; // 0.0–2.0; 1.0 = original level
}

export function probeClip(path: string): Promise<ClipMeta> {
  return invoke<ClipMeta>("probe_clip", { path });
}

export function pickVideoFile(): Promise<string | null> {
  return invoke<string | null>("pick_video_file");
}

export function getMediaEndpoint(): Promise<string> {
  return invoke<string>("get_media_endpoint");
}

export function mediaUrl(endpoint: string | null, path: string): string | undefined {
  return endpoint ? `${endpoint}&path=${encodeURIComponent(path)}` : undefined;
}

/**
 * Ensure a 720p H.264 preview proxy exists for a clip the WebView can't play
 * natively, returning its file path (spec §4.4). Cached by source + mtime; the
 * original is always used for export.
 */
export function ensureProxy(path: string, generation: number, rebuild = false): Promise<string> {
  return invoke<string>("ensure_proxy", { path, generation, rebuild });
}

export function advancePreviewSession(generation: number): Promise<void> {
  return invoke("advance_preview_session", { generation });
}

/** A persisted library row (SQLite index). Mirrors Rust `library::ClipRow`. */
export interface ClipRow {
  id: number;
  path: string;
  displayName: string;
  durationSecs: number;
  width: number;
  height: number;
  container: string;
  videoCodec: string;
  audioTrackCount: number;
  thumbnailPath: string | null;
  favorite: boolean;
  missing: boolean;
  addedAt: number;
  /** Recording timestamp (Unix seconds) from container metadata, if present. */
  capturedAt: number | null;
  /** What the library sorts on: `capturedAt`, else the file's mtime. */
  effectiveCapturedAt: number;
}

/** Insert (or refresh the metadata of) a clip in the persistent library index. */
export function addToLibrary(path: string, meta: ClipMeta): Promise<ClipRow> {
  return invoke<ClipRow>("add_to_library", { path, meta });
}

/** Load all persisted library clips, most recently captured first. */
export function listLibrary(): Promise<ClipRow[]> {
  return invoke<ClipRow[]>("list_library");
}

export function clipOriginalStatus(path: string): Promise<"restore" | "recover" | null> {
  return invoke("clip_original_status", { path });
}

export function recoverClipOriginal(path: string, destination: string): Promise<ClipRow> {
  return invoke("recover_clip_original", { path, destination });
}

export function editClipFile(path: string, range: [number, number] | null): Promise<string | null> {
  return invoke<string | null>("edit_clip_file", { path, range });
}

/** Remove a clip from the library index only (never deletes the source file). */
export function removeFromLibrary(id: number, missingPath?: string): Promise<void> {
  return invoke<void>("remove_from_library", { id, missingPath });
}

/**
 * Delete a clip's source file from disk and drop it from the library index.
 * The UI owns the confirmation; this is the destructive half of "delete clip".
 */
export type ClipDeleteCheck =
  | { state: "missing" }
  | { state: "present"; digest: string; original: string | null };

export function clipDeleteOriginal(path: string): Promise<ClipDeleteCheck> {
  return invoke("clip_delete_original", { path });
}

export function deleteClipFile(
  id: number,
  path: string,
  check: Extract<ClipDeleteCheck, { state: "present" }>,
): Promise<void> {
  return invoke<void>("delete_clip_file", { id, path, original: check.original, digest: check.digest });
}

/**
 * Re-scan the configured watched folders for clips added since launch. Newly
 * indexed clips are delivered asynchronously via `clip-added` events.
 */
export function rescanLibrary(): Promise<void> {
  return invoke<void>("rescan_library");
}

export function pickImportPaths(folders: boolean): Promise<string[]> {
  return invoke<string[]>("pick_import_paths", { folders });
}

/**
 * Native window drop forwarded by Rust (`import-drop` event). `paths` are
 * already canonicalized and authorized through the same picker boundary; the
 * frontend never supplies paths for authorization.
 */
export interface ImportDrop {
  id: number;
  paths: string[];
  rejected: string[];
}

/**
 * Authorize a native drop currently staged in Rust. The frontend passes only
 * the opaque drop id; the canonical paths stay on the Rust side.
 */
export function claimImportDrop(dropId: number): Promise<void> {
  return invoke<void>("claim_import_drop", { dropId });
}

/** What a one-shot bulk import will do: files to ingest and picks already indexed. */
export interface ImportBatch {
  total: number;
  skipped: number;
}

/** Progress for a running bulk import (`import-progress` event). */
export interface ImportProgress {
  importId: number;
  done: number;
  total: number;
  added: number;
}

/** Final totals for a bulk import (`import-done` event). */
export interface ImportResult extends ImportBatch {
  importId: number;
  added: number;
}

/**
 * Index the videos in the given files/folders once, without registering them as
 * watched folders. Progress arrives via `import-progress`, completion via
 * `import-done`; each indexed clip is delivered as a `clip-added` event.
 */
export function importPaths(paths: string[], importId: number): Promise<ImportBatch> {
  return invoke<ImportBatch>("import_paths", { paths, importId });
}

/** A virtual folder (user-named grouping of clips). Mirrors Rust `library::Folder`. */
export interface Folder {
  id: number;
  name: string;
}

/** Set (or clear) a clip's favorite flag. */
export function setClipFavorite(id: number, favorite: boolean): Promise<void> {
  return invoke<void>("set_clip_favorite", { id, favorite });
}

/** Rename a clip's library display name (the file on disk is never renamed). */
export function renameLibraryClip(id: number, name: string): Promise<void> {
  return invoke<void>("rename_library_clip", { id, name });
}

/** Create a new virtual folder. Rejects if the name is already taken. */
export function createFolder(name: string): Promise<Folder> {
  return invoke<Folder>("create_folder", { name });
}

/** List all virtual folders, ordered alphabetically. */
export function listFolders(): Promise<Folder[]> {
  return invoke<Folder[]>("list_folders");
}

/** Delete a virtual folder. Its clips survive and revert to Unsorted. */
export function deleteFolder(folderId: number): Promise<void> {
  return invoke<void>("delete_folder", { folderId });
}

/** Add a clip to a folder (idempotent; a clip may live in many folders). */
export function addClipToFolder(clipId: number, folderId: number): Promise<void> {
  return invoke<void>("add_clip_to_folder", { clipId, folderId });
}

/** Detach a clip from a single folder, leaving other memberships intact. */
export function removeClipFromFolder(clipId: number, folderId: number): Promise<void> {
  return invoke<void>("remove_clip_from_folder", { clipId, folderId });
}

/** List the clips that belong to a given folder, newest first. */
export function listClipsInFolder(folderId: number): Promise<ClipRow[]> {
  return invoke<ClipRow[]>("list_clips_in_folder", { folderId });
}

/** List clips that are not in any folder — the "Unsorted" view. */
export function listUnsortedLibrary(): Promise<ClipRow[]> {
  return invoke<ClipRow[]>("list_unsorted_library");
}

/** Extract each requested audio stream to a temp M4A file and return their paths. */
export interface PreviewAudioTrack {
  path: string;
  durationSecs: number;
}

export function prepareAudioTracks(path: string, streamIndices: number[]): Promise<PreviewAudioTrack[]> {
  return invoke("prepare_audio_tracks", { path, streamIndices });
}

export function evictAudioPreview(path: string, generation: number): Promise<void> {
  return invoke("evict_preview", { path, generation });
}

/**
 * Decode `dur` seconds of an extracted track starting at `start` to WAV bytes.
 * Feeds the chunked preview-audio engine (single OS audio stream — see
 * audioEngine.ts).
 */
export function audioChunk(path: string, start: number, dur: number): Promise<ArrayBuffer> {
  return invoke<ArrayBuffer>("audio_chunk", { path, start, dur });
}

/**
 * Remux the current preview source into a cached video-only copy. Loaded into
 * the <video> once Web Audio owns playback so the element's pipeline stops
 * registering its own (muted) audio stream with the OS mixer.
 */
export function prepareVideoOnly(path: string, generation: number, rebuild = false): Promise<string> {
  return invoke<string>("prepare_video_only", { path, generation, rebuild });
}

/** Fast = stream-copy (near-instant); Compatible = H.264/AAC re-encode (universal). */
export type ExportMode = "fast" | "compatible";

/** Progress streamed from the Rust export engine (spec §4.5). */
export interface ExportProgress {
  fraction: number; // 0.0–1.0 of the whole job
  phase: string; // "Exporting" | "Analyzing" | "Compressing"
}

export interface ExportResult {
  path: string;
  warning: string | null;
}

export function exportTrim(
  source: string,
  inSecs: number,
  outSecs: number,
  output: string,
  trackConfigs: TrackConfig[],
  mode: ExportMode,
): Promise<ExportResult> {
  return invoke<ExportResult>("export_trim", { source, inSecs, outSecs, output, trackConfigs, mode });
}

/** Cancel the in-flight export (kills ffmpeg); the export promise then rejects with a cancel message. */
export function cancelExport(): Promise<void> {
  return invoke<void>("cancel_export");
}

/** Two-pass H.264/AAC export compressed to a target file size in MB. */
export function exportCompressed(
  source: string,
  inSecs: number,
  outSecs: number,
  output: string,
  trackConfigs: TrackConfig[],
  targetMb: number,
  resolution: ExportResolution = "original",
): Promise<ExportResult> {
  return invoke<ExportResult>("export_compressed", {
    source,
    inSecs,
    outSecs,
    output,
    trackConfigs,
    targetMb,
    resolution,
  });
}

/** One trimmed clip in a stitched sequence. Mirrors Rust `export::Segment`. */
export interface Segment {
  input: string;
  inSecs: number;
  outSecs: number;
  /** Per-track audio config snapshotted when the clip was added to the sequence. */
  tracks: TrackConfig[];
}

/** A music bed mixed over a sequence. Mirrors Rust `export::MusicOverlay`. */
export interface MusicOverlay {
  path: string;
  volume: number; // 0.0–2.0
  loopToLength: boolean;
}

/**
 * Stitch trimmed segments (+ optional music) into one H.264/AAC MP4 (spec §4.3).
 * `targetMb` compresses the whole sequence to a file size, like single-clip export.
 */
export function exportSequence(
  segments: Segment[],
  music: MusicOverlay | null,
  output: string,
  targetMb: number | null,
  resolution: ExportResolution = "original",
): Promise<ExportResult> {
  return invoke<ExportResult>("export_sequence", { segments, music, output, targetMb, resolution });
}

/** One export encode device (CPU or a probed hardware encoder). */
export interface ExportDeviceInfo {
  id: string;
  label: string;
  available: boolean;
}

/** CPU plus every hardware encoder candidate on this OS, with probed availability. */
export function listExportDevices(): Promise<ExportDeviceInfo[]> {
  return invoke<ExportDeviceInfo[]>("list_export_devices");
}

/** The device id currently used for export re-encodes ("cpu" when unset). */
export function getExportDevice(): Promise<string> {
  return invoke<string>("get_export_device");
}

/** Persist the export device choice. */
export function setExportDevice(device: string): Promise<void> {
  return invoke<void>("set_export_device", { device });
}

/** The watched-mode source folder, or null when nothing is relocatable (§4.7). */
export function getWatchedFolder(): Promise<string | null> {
  return invoke<string | null>("get_watched_folder");
}

export interface FolderMove {
  completed: boolean;
  cancelled: boolean;
  oldRoot: string;
  newRoot: string;
  movedPaths: [string, string][];
  warning: string | null;
  watcherWarning: string | null;
}

/** Move the watched source folder to `dest`; progress arrives via `relocate-progress`. */
export function relocateWatchedFolder(dest: string): Promise<FolderMove> {
  return invoke<FolderMove>("relocate_watched_folder", { dest });
}

/** Extra folders watched on top of Clips/ and the watch-mode source folder. */
export function listWatchedFolders(): Promise<string[]> {
  return invoke<string[]>("list_watched_folders");
}

/** Registers another folder to index; returns the updated list. */
export function addWatchedFolder(): Promise<string[] | null> {
  return invoke<string[] | null>("add_watched_folder");
}

/** Stops watching an extra folder; returns the updated list. Indexed clips stay. */
export function removeWatchedFolder(path: string): Promise<string[]> {
  return invoke<string[]>("remove_watched_folder", { path });
}

/** Cancel the running folder relocation (safe at any point). */
export function cancelRelocate(): Promise<void> {
  return invoke<void>("cancel_relocate");
}

/** Summary of a library import. Mirrors Rust `library::ImportStats`. */
export interface ImportStats {
  added: number;
  missing: number;
  folders: number;
  renamed: number;
  skipped: number;
}

/** Export the library to a portable zip bundle; progress via `bundle-progress` (§4.6). */
export function exportLibrary(dest: string, includeFiles: boolean): Promise<ExportResult> {
  return invoke<ExportResult>("export_library", { dest, includeFiles });
}

/** Import a bundle, re-rooting clip paths under `newRoot`; merge or replace (§4.6). */
export function importLibrary(
  bundlePath: string,
  newRoot: string,
  replace: boolean,
): Promise<ImportStats> {
  return invoke<ImportStats>("import_library", { bundlePath, newRoot, replace });
}

/** Cancel the running library export/import. */
export function cancelBundle(): Promise<void> {
  return invoke<void>("cancel_bundle");
}

export interface SetupResult {
  rootPath: string;
  warnings: string[];
}

export function libraryRecoveryWarnings(): Promise<string[]> {
  return invoke("library_recovery_warnings");
}

export function getAppRoot(): Promise<string | null> {
  return invoke<string | null>("get_app_root");
}

export function checkRootDirStatus(path: string): Promise<boolean> {
  return invoke<boolean>("check_root_dir_status", { path });
}

export function checkPathWritable(path: string): Promise<boolean> {
  return invoke<boolean>("check_path_writable", { path });
}

export function completeSetup(
  rootPath: string,
  ingestionMode: "import" | "empty" | "watch",
  sourceFolder: string | null,
): Promise<SetupResult> {
  return invoke<SetupResult>("complete_setup", { rootPath, ingestionMode, sourceFolder });
}

export interface StorageStatus {
  provider: string | null;
  state: "idle" | "syncing" | "error" | "paused";
  ready: boolean;
  message: string | null;
  syncedCount: number;
  pendingCount: number;
}

export interface RemoteFile {
  path: string;
  size: number;
  modTime: number;
  recordingObject?: string | null;
}

export interface SyncDiffResult {
  restoreBinding: string;
  remoteOnly: RemoteFile[];
  localOnly: string[];
  conflicts: string[];
}

export interface SyncSettings {
  uploadSizePercent: number | null;
  localSizePercent: number | null;
  trayEnabled: boolean;
}

export function storageConnectSftp(opts: {
  host: string; port: number; user: string;
  password?: string; keyFile?: string; basePath?: string;
}): Promise<void> {
  return invoke<void>("storage_connect_sftp", opts);
}

export function storageConnectOauth(provider: "dropbox" | "drive", basePath?: string): Promise<void> {
  return invoke<void>("storage_connect_oauth", { provider, basePath });
}

export function storageDisconnect(): Promise<void> {
  return invoke<void>("storage_disconnect");
}

export function storageStatus(): Promise<StorageStatus> {
  return invoke<StorageStatus>("storage_status");
}

export function storageScanDiff(): Promise<SyncDiffResult> {
  return invoke<SyncDiffResult>("storage_scan_diff");
}

export interface StorageSelectionProgress {
  checked: number;
  completed: number;
}

export interface StorageSelectionReport {
  completed: string[];
  failed: [string, string][];
  warnings: string[];
  stopped: string | null;
}

function storageSelection(
  command: "storage_import_clips" | "storage_upload_selected",
  relNames: string[],
  jobId: string,
  onProgress: (progress: StorageSelectionProgress) => void,
  selection: { replaceNames?: string[]; restoreBinding?: string },
): Promise<StorageSelectionReport> {
  const progress = new Channel<StorageSelectionProgress>();
  progress.onmessage = onProgress;
  return invoke<StorageSelectionReport>(command, { relNames, jobId, progress, ...selection });
}

export function storageImportClips(
  relNames: string[],
  jobId: string,
  onProgress: (progress: StorageSelectionProgress) => void,
  restoreBinding: string,
): Promise<StorageSelectionReport> {
  return storageSelection("storage_import_clips", relNames, jobId, onProgress, { restoreBinding });
}

export function storageCancelSelection(jobId: string): Promise<void> {
  return invoke<void>("storage_cancel_selection", { jobId });
}

export function storageDeleteRemote(relName: string): Promise<void> {
  return invoke<void>("storage_delete_remote", { relName });
}

export function storageDownloadThumb(relName: string, recordingObject?: string | null): Promise<string> {
  return invoke<string>("storage_download_thumb", { relName, recordingObject });
}

export function storageSyncedRelNames(): Promise<string[]> {
  return invoke<string[]>("storage_synced_rel_names");
}

export function storageUploadSelected(
  relNames: string[],
  jobId: string,
  onProgress: (progress: StorageSelectionProgress) => void,
  replaceNames: string[],
): Promise<StorageSelectionReport> {
  return storageSelection("storage_upload_selected", relNames, jobId, onProgress, { replaceNames });
}

export function syncNow(): Promise<void> {
  return invoke<void>("sync_now");
}

export function getSyncSettings(): Promise<SyncSettings> {
  return invoke<SyncSettings>("get_sync_settings");
}

export function setSyncSettings(s: SyncSettings): Promise<void> {
  return invoke<void>("set_sync_settings", {
    uploadSizePercent: s.uploadSizePercent,
    localSizePercent: s.localSizePercent,
    trayEnabled: s.trayEnabled,
  });
}
