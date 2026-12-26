use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "flv"];

pub fn is_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetupSettings {
    pub ingestion_mode: String,
    pub source_folder: Option<String>,
    pub created_at: u64,
    /// Export encode device id ("cpu", "vaapi", "nvenc", …). `#[serde(default)]`
    /// keeps settings.json files from before this field parseable; None = CPU.
    #[serde(default)]
    pub export_device: Option<String>,
    /// Upload size target as percent of original file size (1–100). None = disabled.
    #[serde(default)]
    pub upload_size_percent: Option<u8>,
    /// Local shrink target as percent of original file size (1–100). None = disabled.
    #[serde(default)]
    pub local_size_percent: Option<u8>,
    /// Remote sync provider: "sftp", "dropbox", "drive", etc. None = not configured.
    #[serde(default)]
    pub remote_provider: Option<String>,
    /// Remote base path for synced files. None = not configured.
    #[serde(default)]
    pub remote_base_path: Option<String>,
    /// Remote auth identity (token/credentials reference). None = not configured.
    #[serde(default)]
    pub remote_identity: Option<String>,
    /// Tray icon enabled. None = true (enabled by default).
    #[serde(default)]
    pub tray_enabled: Option<bool>,
    /// Extra folders to index besides `Clips/` and the watch-mode source folder.
    /// Absolute paths as the user picked them; removable from settings without
    /// touching the index, since the clips themselves stay on disk and in the library.
    #[serde(default)]
    pub extra_folders: Vec<String>,
}

impl SetupSettings {
    /// Baseline used when `<root>/settings.json` is missing or unreadable: watch
    /// nothing but `Clips/`, which is exactly what the app already does with no
    /// settings file. Written back on the next settings save, which repairs the file.
    pub fn defaults() -> Self {
        Self {
            ingestion_mode: "empty".to_string(),
            source_folder: None,
            created_at: now_unix(),
            export_device: None,
            upload_size_percent: None,
            local_size_percent: None,
            remote_provider: None,
            remote_base_path: None,
            remote_identity: None,
            tray_enabled: None,
            extra_folders: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupResult {
    pub root_path: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RootPointer {
    root_path: String,
}

/// Creates Clips/, Exports/, Cache/ under `root` (idempotent).
pub fn create_subfolders(root: &Path) -> Result<(), String> {
    for name in ["Clips", "Exports", "Cache"] {
        fs::create_dir_all(root.join(name))
            .map_err(|e| format!("Failed to create {name}/: {e}"))?;
    }
    Ok(())
}

/// True if `path` doesn't exist yet, or exists as an empty directory.
/// Err if it exists but isn't a directory, or can't be read.
pub fn is_dir_empty_or_absent(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(true);
    }
    if !path.is_dir() {
        return Err(format!("{} exists and is not a directory", path.display()));
    }
    let mut entries = fs::read_dir(path).map_err(|e| e.to_string())?;
    Ok(entries.next().is_none())
}

/// Copies top-level (non-recursive) files from `source` whose extension matches a
/// recognized video container into `clips_dir`. Non-matching files are silently
/// skipped. Per-file copy failures are collected into the warnings list rather than
/// aborting the whole operation; a failure to even read `source` itself is fatal.
pub fn copy_video_files(source: &Path, clips_dir: &Path) -> Result<(usize, Vec<String>), String> {
    copy_video_files_with_sync(source, clips_dir, |_dir| {
        #[cfg(unix)]
        fs::File::open(_dir)?.sync_all()?;
        Ok(())
    })
}

fn copy_video_files_with_sync(
    source: &Path,
    clips_dir: &Path,
    sync: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(usize, Vec<String>), String> {
    let entries =
        fs::read_dir(source).map_err(|e| format!("Cannot read {}: {e}", source.display()))?;
    let mut copied = 0usize;
    let mut warnings = Vec::new();
    let mut videos = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!("Failed to read a directory entry: {e}"));
                continue;
            }
        };
        let path = entry.path();
        if !is_video_extension(&path) {
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_file() => videos.push(path),
            Ok(kind) if kind.is_dir() => {}
            Ok(_) => warnings.push(format!(
                "Skipped {} because it is not a regular file.",
                path.display()
            )),
            Err(err) => warnings.push(format!("Cannot inspect {}: {err}", path.display())),
        }
    }

    videos.sort();
    let reserved: std::collections::HashSet<_> =
        videos.iter().map(|p| p.file_name().unwrap()).collect();
    for path in &videos {
        let name = path.file_name().unwrap();
        let dest = clips_dir.join(name);
        if same_file::is_same_file(path, &dest).unwrap_or(false) {
            warnings.push(format!(
                "Skipped {} because it is already in Clips.",
                path.display()
            ));
            continue;
        }
        match copy_into_free_name(path, clips_dir, &reserved) {
            Ok(saved) => {
                copied += 1;
                if let Err(err) = sync(clips_dir) {
                    warnings.push(format!(
                        "Copied {}, but could not sync the Clips directory: {err}",
                        saved.display()
                    ));
                }
                if saved.file_name() != Some(name) {
                    warnings.push(format!(
                        "Copied {} as {}.",
                        name.to_string_lossy(),
                        saved.file_name().unwrap().to_string_lossy()
                    ));
                }
            }
            Err(err) => warnings.push(format!("Failed to copy {}: {err}", name.to_string_lossy())),
        }
    }

    Ok((copied, warnings))
}

fn copy_into_free_name(
    source: &Path,
    clips_dir: &Path,
    reserved: &std::collections::HashSet<&std::ffi::OsStr>,
) -> std::io::Result<PathBuf> {
    use crate::reversible_trim::{self, StagingDir};
    let filename = source.file_name().unwrap();
    let dest = clips_dir.join(filename);
    let stage = StagingDir::new(&dest)?;
    let output = stage.output(&dest);
    let before = source.symlink_metadata()?;
    if !before.is_file() {
        return Err(std::io::Error::other("Source must be a regular file."));
    }
    fs::copy(source, &output)?;
    reversible_trim::open_staged_for_sync(&output)?.sync_all()?;
    reversible_trim::check_unchanged(source, &before)?;
    for suffix in 1.. {
        let name = if suffix == 1 {
            filename.to_owned()
        } else {
            suffixed_name(source, suffix)
        };
        let candidate = clips_dir.join(&name);
        if (suffix > 1 && reserved.contains(name.as_os_str()))
            || path_occupied(&reversible_trim::original_path(&candidate))?
            || path_occupied(&candidate)?
        {
            continue;
        }
        match reversible_trim::publish_unoccupied(&output, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

pub(crate) fn suffixed_name(path: &Path, suffix: u64) -> std::ffi::OsString {
    let mut name = path.file_stem().unwrap_or_default().to_owned();
    name.push(format!(" ({suffix})"));
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    name
}

fn path_occupied(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Best-effort writability probe using an exclusively created marker.
pub fn is_writable(path: &Path) -> bool {
    if fs::create_dir_all(path).is_err() {
        return false;
    }
    let probe = path.join(format!(".snippit-write-test-{}", uuid::Uuid::new_v4()));
    match fs::File::create_new(&probe) {
        Ok(file) => {
            drop(file);
            fs::remove_file(probe).is_ok()
        }
        Err(_) => false,
    }
}

pub fn write_settings(root: &Path, settings: &SetupSettings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    // Readers (including sync) should only see complete settings documents.
    let pending = root.join(format!(".settings-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = fs::File::create_new(&pending)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        crate::reversible_trim::replace_settings_file(&pending, &root.join("settings.json"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(pending);
    }
    result.map_err(|e| e.to_string())
}

pub fn write_pointer_file(config_dir: &Path, root_path: &str) -> Result<(), String> {
    fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let pointer = RootPointer {
        root_path: root_path.to_string(),
    };
    let json = serde_json::to_string_pretty(&pointer).map_err(|e| e.to_string())?;
    fs::write(config_dir.join("root.json"), json).map_err(|e| e.to_string())
}

/// Returns None if the pointer file is missing, unreadable, or malformed — all
/// treated identically as "never set up".
pub fn read_pointer_file(config_dir: &Path) -> Option<String> {
    let content = fs::read_to_string(config_dir.join("root.json")).ok()?;
    let pointer: RootPointer = serde_json::from_str(&content).ok()?;
    Some(pointer.root_path)
}

/// Reads `<root>/settings.json`. None if it's missing or unparseable.
pub fn read_settings(root: &Path) -> Option<SetupSettings> {
    let content = fs::read_to_string(root.join("settings.json")).ok()?;
    serde_json::from_str(&content).ok()
}

/// Reads `<root>/settings.json`, falling back to whatever can be salvaged from a
/// file whose shape drifted, then to defaults. Anything that writes settings back
/// must use this: a missing or stale file must not turn a save into a dead end
/// (`set_export_device` used to fail with "No settings found." exactly this way).
pub fn read_settings_or_default(root: &Path) -> SetupSettings {
    read_settings(root)
        .or_else(|| salvage_settings(root))
        .unwrap_or_else(SetupSettings::defaults)
}

/// Read-modify-write for settings, through the repairing reader above.
pub fn update_settings(
    root: &Path,
    edit: impl FnOnce(&mut SetupSettings) -> Result<(), String>,
) -> Result<SetupSettings, String> {
    // Folder management, export preferences and remote sync share this file.
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITER.lock().map_err(|e| e.to_string())?;
    let mut settings = read_settings_or_default(root);
    edit(&mut settings)?;
    write_settings(root, &settings)?;
    Ok(settings)
}

/// Best-effort parse of a settings.json that no longer matches the struct: every
/// known field is read on its own, so one missing or renamed key does not discard
/// the rest. The file is rewritten in the current shape on the next write.
fn salvage_settings(root: &Path) -> Option<SetupSettings> {
    let content = fs::read_to_string(root.join("settings.json")).ok()?;
    let value: Value = serde_json::from_str(&content).ok()?;
    let obj = value.as_object()?;

    let mut settings = SetupSettings::defaults();
    if let Some(mode) = obj.get("ingestion_mode").and_then(Value::as_str) {
        settings.ingestion_mode = mode.to_string();
    }
    if let Some(folder) = obj.get("source_folder").and_then(Value::as_str) {
        settings.source_folder = Some(folder.to_string());
    }
    if let Some(created) = obj.get("created_at").and_then(Value::as_u64) {
        settings.created_at = created;
    }
    if let Some(device) = obj.get("export_device").and_then(Value::as_str) {
        settings.export_device = Some(device.to_string());
    }
    if let Some(percent) = obj.get("upload_size_percent").and_then(Value::as_u64) {
        settings.upload_size_percent = u8::try_from(percent).ok();
    }
    if let Some(percent) = obj.get("local_size_percent").and_then(Value::as_u64) {
        settings.local_size_percent = u8::try_from(percent).ok();
    }
    if let Some(provider) = obj.get("remote_provider").and_then(Value::as_str) {
        settings.remote_provider = Some(provider.to_string());
    }
    if let Some(base) = obj.get("remote_base_path").and_then(Value::as_str) {
        settings.remote_base_path = Some(base.to_string());
    }
    if let Some(identity) = obj.get("remote_identity").and_then(Value::as_str) {
        settings.remote_identity = Some(identity.to_string());
    }
    if let Some(tray) = obj.get("tray_enabled").and_then(Value::as_bool) {
        settings.tray_enabled = Some(tray);
    }
    if let Some(list) = obj.get("extra_folders").and_then(Value::as_array) {
        settings.extra_folders = list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    Some(settings)
}

/// Adds `path` to the extra watched folders. `path` is expected to be absolute and
/// canonical (the command canonicalizes it); this rejects blanks, the library's own
/// `Clips/` folder, and anything already watched.
pub fn add_extra_folder(
    settings: &mut SetupSettings,
    root: &Path,
    path: &str,
) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Choose a folder first.".to_string());
    }
    let matches = |folder: &Path| {
        folder == Path::new(path) || dunce::canonicalize(folder).is_ok_and(|p| p == Path::new(path))
    };
    if matches(&root.join("Clips")) {
        return Err("Clips/ is always watched, so it cannot be added again.".to_string());
    }
    if (settings.ingestion_mode == "watch"
        && settings
            .source_folder
            .as_ref()
            .is_some_and(|p| matches(Path::new(p))))
        || settings.extra_folders.iter().any(|f| matches(Path::new(f)))
    {
        return Err("That folder is already watched.".to_string());
    }
    settings.extra_folders.push(path.to_string());
    Ok(())
}

/// Removes `path` from the extra watched folders. Clips already indexed stay in the
/// library; this only stops watching that folder for new files.
pub fn remove_extra_folder(settings: &mut SetupSettings, path: &str) -> Result<(), String> {
    let before = settings.extra_folders.len();
    settings.extra_folders.retain(|f| f != path);
    if settings.extra_folders.len() == before {
        return Err("That folder is not in the watched list.".to_string());
    }
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Orchestrates first-run setup: creates the root + subfolders, copies clips in
/// import mode, writes settings.json and the OS-level pointer file.
pub fn complete_setup_at(
    root: &Path,
    config_dir: &Path,
    ingestion_mode: &str,
    source_folder: Option<&Path>,
) -> Result<SetupResult, String> {
    fs::create_dir_all(root).map_err(|e| format!("Cannot create {}: {e}", root.display()))?;
    create_subfolders(root)?;

    let mut warnings = Vec::new();
    if ingestion_mode == "import" {
        let source =
            source_folder.ok_or_else(|| "Import mode requires a source folder".to_string())?;
        let (_copied, copy_warnings) = copy_video_files(source, &root.join("Clips"))?;
        warnings.extend(copy_warnings);
    }

    let settings = SetupSettings {
        ingestion_mode: ingestion_mode.to_string(),
        source_folder: source_folder.map(|p| p.to_string_lossy().to_string()),
        created_at: now_unix(),
        export_device: None,
        upload_size_percent: None,
        local_size_percent: None,
        remote_provider: None,
        remote_base_path: None,
        remote_identity: None,
        tray_enabled: None,
        extra_folders: Vec::new(),
    };
    write_settings(root, &settings)?;
    write_pointer_file(config_dir, &root.to_string_lossy())?;

    Ok(SetupResult {
        root_path: root.to_string_lossy().to_string(),
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_subdir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("snippit_setup_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn counts_a_published_copy_when_directory_sync_fails() {
        let source = temp_subdir("copy_sync_source");
        let dest = temp_subdir("copy_sync_destination");
        fs::write(source.join("clip.mp4"), b"complete recording").unwrap();
        let (copied, warnings) = copy_video_files_with_sync(&source, &dest, |_| {
            Err(std::io::Error::other("injected directory sync failure"))
        })
        .unwrap();
        assert_eq!(copied, 1);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("could not sync the Clips directory"));
        assert_eq!(
            fs::read(dest.join("clip.mp4")).unwrap(),
            b"complete recording"
        );
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
        fs::remove_dir_all(source).unwrap();
        fs::remove_dir_all(dest).unwrap();
    }

    #[test]
    fn is_video_extension_matches_known_containers_case_insensitively() {
        assert!(is_video_extension(Path::new("clip.MP4")));
        assert!(is_video_extension(Path::new("clip.mkv")));
        assert!(is_video_extension(Path::new("clip.WebM")));
    }

    #[test]
    fn is_video_extension_rejects_others() {
        assert!(!is_video_extension(Path::new("notes.txt")));
        assert!(!is_video_extension(Path::new("clip")));
    }

    #[test]
    fn create_subfolders_creates_clips_exports_cache() {
        let root = temp_subdir("subfolders");
        create_subfolders(&root).unwrap();
        assert!(root.join("Clips").is_dir());
        assert!(root.join("Exports").is_dir());
        assert!(root.join("Cache").is_dir());
    }

    #[test]
    fn is_dir_empty_or_absent_true_for_missing_path() {
        let root = temp_subdir("absent_parent");
        let missing = root.join("does-not-exist");
        assert!(is_dir_empty_or_absent(&missing).unwrap());
    }

    #[test]
    fn is_dir_empty_or_absent_true_for_empty_dir() {
        let dir = temp_subdir("empty_dir");
        assert!(is_dir_empty_or_absent(&dir).unwrap());
    }

    #[test]
    fn is_dir_empty_or_absent_false_when_populated() {
        let dir = temp_subdir("populated_dir");
        fs::write(dir.join("file.txt"), b"hi").unwrap();
        assert!(!is_dir_empty_or_absent(&dir).unwrap());
    }

    #[test]
    fn copy_video_files_copies_only_recognized_extensions() {
        let source = temp_subdir("copy_source");
        let dest = temp_subdir("copy_dest");
        fs::write(source.join("a.mp4"), b"video").unwrap();
        fs::write(source.join("notes.txt"), b"text").unwrap();
        let (copied, warnings) = copy_video_files(&source, &dest).unwrap();
        assert_eq!(copied, 1);
        assert!(warnings.is_empty());
        assert!(dest.join("a.mp4").exists());
        assert!(!dest.join("notes.txt").exists());
    }

    #[test]
    fn copy_video_files_renames_around_a_directory_collision() {
        let source = temp_subdir("copy_fail_source");
        let dest = temp_subdir("copy_fail_dest");
        fs::write(source.join("good.mp4"), b"video").unwrap();
        fs::write(source.join("bad.mkv"), b"video").unwrap();
        // A directory occupying the requested filename is also a collision.
        fs::create_dir(dest.join("bad.mkv")).unwrap();
        let (copied, warnings) = copy_video_files(&source, &dest).unwrap();
        assert_eq!(copied, 2);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("bad (2).mkv"));
        assert!(dest.join("bad.mkv").is_dir());
        assert_eq!(fs::read(dest.join("bad (2).mkv")).unwrap(), b"video");
    }

    #[test]
    fn is_writable_true_for_a_normal_creatable_dir() {
        let dir = temp_subdir("writable_probe");
        assert!(is_writable(&dir));
        // Note: a deliberately-unwritable-path case isn't asserted here — permission
        // semantics are environment-dependent (e.g. tests running as root bypass
        // Unix permission checks), which would make that assertion flaky in CI.
    }

    #[test]
    fn write_and_read_pointer_file_round_trips() {
        let config_dir = temp_subdir("pointer_config");
        write_pointer_file(&config_dir, "/some/root").unwrap();
        assert_eq!(
            read_pointer_file(&config_dir),
            Some("/some/root".to_string())
        );
    }

    #[test]
    fn read_pointer_file_returns_none_when_missing() {
        let config_dir = temp_subdir("pointer_missing");
        assert_eq!(read_pointer_file(&config_dir), None);
    }

    #[test]
    fn read_settings_round_trips_what_write_settings_wrote() {
        let root = temp_subdir("read_settings");
        let settings = SetupSettings {
            ingestion_mode: "watch".to_string(),
            source_folder: Some("/rec/out".to_string()),
            created_at: 42,
            export_device: Some("vaapi".to_string()),
            upload_size_percent: None,
            local_size_percent: None,
            remote_provider: None,
            remote_base_path: None,
            remote_identity: None,
            tray_enabled: None,
            extra_folders: Vec::new(),
        };
        write_settings(&root, &settings).unwrap();
        let read = read_settings(&root).unwrap();
        assert_eq!(read.ingestion_mode, "watch");
        assert_eq!(read.source_folder, Some("/rec/out".to_string()));
        assert_eq!(read.export_device, Some("vaapi".to_string()));
    }

    #[test]
    fn read_settings_parses_files_written_before_export_device_existed() {
        let root = temp_subdir("read_settings_legacy");
        fs::write(
            root.join("settings.json"),
            r#"{"ingestion_mode":"watch","source_folder":"/rec","created_at":1}"#,
        )
        .unwrap();
        let read = read_settings(&root).unwrap();
        assert_eq!(read.export_device, None);
    }

    #[test]
    fn read_settings_returns_none_when_missing() {
        let root = temp_subdir("read_settings_missing");
        assert!(read_settings(&root).is_none());
    }

    #[test]
    fn read_settings_or_default_falls_back_to_defaults_when_missing() {
        let root = temp_subdir("read_settings_defaults");
        let settings = read_settings_or_default(&root);
        assert_eq!(settings.ingestion_mode, "empty");
        assert_eq!(settings.source_folder, None);
        assert!(settings.extra_folders.is_empty());
        // created_at is a real timestamp, not 0: the file is written by a human clock.
        assert!(settings.created_at > 0);
    }

    #[test]
    fn read_settings_or_default_salvages_a_file_missing_required_fields() {
        let root = temp_subdir("read_settings_salvage");
        // No `created_at`, so the strict parse fails; the known keys must survive.
        fs::write(
            root.join("settings.json"),
            r#"{"ingestion_mode":"watch","source_folder":"/rec","export_device":"vaapi"}"#,
        )
        .unwrap();
        assert!(read_settings(&root).is_none());
        let settings = read_settings_or_default(&root);
        assert_eq!(settings.ingestion_mode, "watch");
        assert_eq!(settings.source_folder, Some("/rec".to_string()));
        assert_eq!(settings.export_device, Some("vaapi".to_string()));
    }

    #[test]
    fn repair_preserves_the_provider_and_preferences_or_leaves_the_file_alone() {
        let root = temp_subdir("repair_sync");
        let json = r#"{"remote_provider":"sftp","export_device":"vaapi","tray_enabled":false}"#;
        fs::write(root.join("settings.json"), json).unwrap();
        let recovered = read_settings_or_default(&root);
        assert_eq!(recovered.remote_provider.as_deref(), Some("sftp"));
        assert_eq!(recovered.export_device.as_deref(), Some("vaapi"));
        assert!(update_settings(&root, |s| remove_extra_folder(s, "/unknown")).is_err());
        assert_eq!(
            fs::read_to_string(root.join("settings.json")).unwrap(),
            json
        );
        update_settings(&root, |s| add_extra_folder(s, &root, "/games")).unwrap();
        let saved = read_settings(&root).unwrap();
        assert_eq!(saved.tray_enabled, Some(false));
        assert_eq!(saved.remote_provider, recovered.remote_provider);
        assert_eq!(saved.export_device, recovered.export_device);
    }

    #[test]
    fn update_settings_writes_a_file_that_was_missing() {
        let root = temp_subdir("update_settings_repairs");
        // The reported bug: choosing a GPU failed with "No settings found." because
        // the write path required an existing file. It must create one instead.
        update_settings(&root, |s| {
            s.export_device = Some("nvenc".to_string());
            Ok(())
        })
        .unwrap();
        let read = read_settings(&root).unwrap();
        assert_eq!(read.export_device, Some("nvenc".to_string()));
        assert_eq!(read.ingestion_mode, "empty");
    }

    #[test]
    fn add_extra_folder_rejects_blanks_duplicates_and_clips() {
        let root = Path::new("/root");
        let mut settings = SetupSettings::defaults();
        assert!(add_extra_folder(&mut settings, root, "  ").is_err());
        // Clips/ is always watched, so registering it would double-scan.
        assert!(add_extra_folder(&mut settings, root, "/root/Clips").is_err());

        add_extra_folder(&mut settings, root, "/capture").unwrap();
        assert_eq!(settings.extra_folders, vec!["/capture"]);
        assert!(add_extra_folder(&mut settings, root, "/capture").is_err());

        // The watch-mode source folder is already watched, so it cannot be added twice.
        settings.source_folder = Some("/rec".to_string());
        settings.ingestion_mode = "watch".into();
        assert!(add_extra_folder(&mut settings, root, "/rec").is_err());
        settings.ingestion_mode = "import".into();
        add_extra_folder(&mut settings, root, "/rec").unwrap();
    }

    #[test]
    fn remove_extra_folder_only_touches_the_extras_list() {
        let root = Path::new("/root");
        let mut settings = SetupSettings::defaults();
        add_extra_folder(&mut settings, root, "/capture").unwrap();
        add_extra_folder(&mut settings, root, "/games").unwrap();

        remove_extra_folder(&mut settings, "/capture").unwrap();
        assert_eq!(settings.extra_folders, vec!["/games"]);
        assert!(remove_extra_folder(&mut settings, "/capture").is_err());
    }

    #[test]
    fn complete_setup_at_empty_mode_writes_settings_and_pointer_without_copying() {
        let root = temp_subdir("complete_empty_root");
        let config_dir = temp_subdir("complete_empty_config");
        let result = complete_setup_at(&root, &config_dir, "empty", None).unwrap();
        assert_eq!(result.root_path, root.to_string_lossy());
        assert!(result.warnings.is_empty());
        assert!(root.join("Clips").is_dir());
        assert_eq!(
            read_pointer_file(&config_dir),
            Some(root.to_string_lossy().to_string())
        );
        let settings_json = fs::read_to_string(root.join("settings.json")).unwrap();
        let settings: SetupSettings = serde_json::from_str(&settings_json).unwrap();
        assert_eq!(settings.ingestion_mode, "empty");
        assert_eq!(settings.source_folder, None);
    }

    #[test]
    fn complete_setup_at_import_mode_copies_files_from_source() {
        let root = temp_subdir("complete_import_root");
        let config_dir = temp_subdir("complete_import_config");
        let source = temp_subdir("complete_import_source");
        fs::write(source.join("clip.mp4"), b"video").unwrap();
        let result = complete_setup_at(&root, &config_dir, "import", Some(&source)).unwrap();
        assert!(result.warnings.is_empty());
        assert!(root.join("Clips").join("clip.mp4").exists());
        let settings_json = fs::read_to_string(root.join("settings.json")).unwrap();
        let settings: SetupSettings = serde_json::from_str(&settings_json).unwrap();
        assert_eq!(
            settings.source_folder,
            Some(source.to_string_lossy().to_string())
        );
    }

    #[test]
    fn complete_setup_at_import_mode_without_source_folder_errors() {
        let root = temp_subdir("complete_import_missing_root");
        let config_dir = temp_subdir("complete_import_missing_config");
        assert!(complete_setup_at(&root, &config_dir, "import", None).is_err());
    }

    #[test]
    fn read_settings_parses_files_without_sync_fields() {
        let root = temp_subdir("read_settings_presync");
        fs::write(
            root.join("settings.json"),
            r#"{"ingestion_mode":"watch","source_folder":"/rec","created_at":1}"#,
        )
        .unwrap();
        let read = read_settings(&root).unwrap();
        assert_eq!(read.upload_size_percent, None);
        assert_eq!(read.local_size_percent, None);
        assert_eq!(read.remote_provider, None);
        assert_eq!(read.remote_identity, None);
        assert_eq!(read.tray_enabled, None);
    }
}
