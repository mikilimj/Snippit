//! Portable library bundle (spec §4.6): pack the SQLite index + settings into a
//! single zip whose clip paths are stored **relative** to a chosen root, so they
//! can be re-rooted on another device. This module holds the pure path-rewriting
//! rules and the zip pack/unpack; the row copying lives in `library`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use crate::reversible_trim::{
    self, available_bytes, check_free_bytes, fingerprint, require_hard_links, Publication,
    StagingDir,
};

/// Whether `p` is an absolute path (unix `/…`, or Windows `C:\…` / `C:/…`).
/// Absolute paths are left untouched by re-rooting.
pub fn is_absolute_path(p: &str) -> bool {
    if p.starts_with('/') {
        return true;
    }
    let bytes = p.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Compare full path components, including when opening a Windows bundle on Linux.
pub fn relativize_path(abs: &str, root: &str) -> String {
    let path = abs.replace('\\', "/");
    let root = root.replace('\\', "/");
    let prefix = format!("{}/", root.trim_end_matches('/'));
    match path.strip_prefix(&prefix) {
        Some(rel) if !rel.is_empty() => rel.to_owned(),
        _ => abs.to_owned(),
    }
}

pub(crate) fn safe_relative(path: &str) -> Result<String, String> {
    let normalized = path.replace('\\', "/");
    if normalized.split('/').any(|part| {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with(['.', ' '])
            || part
                .chars()
                .any(|c| c.is_control() || "<>:\"|?*".contains(c))
            || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit()
    }) {
        return Err(format!("Unsafe bundle path: {path}"));
    }
    Ok(normalized)
}

pub(crate) fn portable_name(id: i64, stored: &str) -> String {
    let name = stored.rsplit(['/', '\\']).next().unwrap_or("");
    format!(
        "_external/{id}/{}",
        safe_relative(name).unwrap_or_else(|_| "recording.mp4".into())
    )
}

/// Write a bundle zip containing the index DB, settings JSON, and (optionally) the
/// referenced clip files. `clip_files` are (archive_name, source_path) pairs added
/// under `clips/` — supply an empty slice for the settings-only bundle. `cancelled`
/// is polled during copying; on cancel the staged zip is removed and `Ok(false)` is
/// returned. `on_file` reports (done, total) as clip files are added.
pub fn write_bundle(
    dest_zip: &Path,
    db_path: &Path,
    settings_json: &str,
    clip_files: &[(String, PathBuf)],
    cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(usize, usize),
) -> Result<bool, String> {
    write_bundle_with_fingerprints(
        dest_zip,
        db_path,
        settings_json,
        clip_files,
        None,
        cancelled,
        on_file,
    )
}

fn write_bundle_with_fingerprints(
    dest_zip: &Path,
    db_path: &Path,
    settings_json: &str,
    clip_files: &[(String, PathBuf)],
    fingerprints: Option<&HashMap<String, String>>,
    cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(usize, usize),
) -> Result<bool, String> {
    let target = Publication::new(
        dest_zip,
        std::iter::once(db_path).chain(clip_files.iter().map(|(_, path)| path.as_path())),
    )
    .map_err(|e| e.to_string())?;
    if cancelled() {
        return Ok(false);
    }
    let stage = StagingDir::new(target.path()).map_err(|e| e.to_string())?;
    let output = stage.output(target.path());
    let file = fs::File::create(&output).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let opts: zip::write::FileOptions<()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    zip.start_file("library.db", opts)
        .map_err(|e| e.to_string())?;
    io::copy(
        &mut fs::File::open(db_path).map_err(|e| e.to_string())?,
        &mut zip,
    )
    .map_err(|e| e.to_string())?;

    zip.start_file("settings.json", opts)
        .map_err(|e| e.to_string())?;
    io::copy(&mut settings_json.as_bytes(), &mut zip).map_err(|e| e.to_string())?;

    let mut names = std::collections::HashSet::new();
    let total = clip_files.len();
    let mut buffer = vec![0; 128 * 1024];
    for (i, (name, src)) in clip_files.iter().enumerate() {
        if cancelled() {
            return Ok(false);
        }
        let name = safe_relative(name)?;
        if !names.insert(name.to_lowercase()) {
            return Err(format!("Duplicate bundle file: {name}."));
        }
        let before = src.symlink_metadata().map_err(|e| e.to_string())?;
        if !before.is_file() {
            return Err(format!("Not a regular recording: {}", src.display()));
        }
        zip.start_file(format!("clips/{name}"), opts.large_file(true))
            .map_err(|e| e.to_string())?;
        let mut src_file =
            fs::File::open(src).map_err(|e| format!("read {}: {e}", src.display()))?;
        let mut digest = fingerprints.map(|_| Sha256::new());
        loop {
            if cancelled() {
                return Ok(false);
            }
            let count = src_file
                .read(&mut buffer)
                .map_err(|e| format!("read {}: {e}", src.display()))?;
            if count == 0 {
                break;
            }
            zip.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
            if let Some(digest) = &mut digest {
                digest.update(&buffer[..count]);
            }
        }
        if let Some(digest) = digest {
            let hash = format!("{:x}", digest.finalize());
            if fingerprints.and_then(|expected| expected.get(&name)) != Some(&hash) {
                return Err(format!("The bundle checkpoint changed for {name}."));
            }
        }
        crate::reversible_trim::check_unchanged(src, &before).map_err(|e| e.to_string())?;
        on_file(i + 1, total);
    }

    drop(zip.finish().map_err(|e| e.to_string())?);
    let file = fs::File::open(&output).map_err(|e| e.to_string())?;
    let archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    if archive.len() != total + 2 {
        return Err("The finished bundle is missing entries.".into());
    }
    drop(archive);
    if cancelled() {
        return Ok(false);
    }
    let recovery = target
        .path()
        .parent()
        .unwrap()
        .join(".snippit-export-recovery");
    target
        .publish_export_if(
            &output,
            &recovery,
            || !cancelled(),
            |warning| eprintln!("{warning}"),
        )
        .map_err(|e| e.to_string())
}

/// Export through a private, resumable media snapshot. The final ZIP remains
/// a regular portable bundle, and the selected output changes only on publish.
pub(crate) fn export_library(
    conn: &rusqlite::Connection,
    target: &Publication,
    relativize_root: &str,
    include_files: bool,
    settings_json: &str,
    journal_root: &Path,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(bool, Option<String>), String> {
    let scratch = StagingDir::new(target.path()).map_err(|e| e.to_string())?;
    let bundle_db = scratch.path().join("library.db");
    let files =
        crate::library::export_bundle_index(conn, &bundle_db, relativize_root, include_files)?;
    let clips: Vec<_> = files
        .into_iter()
        .map(|(name, path)| (name, PathBuf::from(path)))
        .collect();
    target
        .check_inputs(clips.iter().map(|(_, path)| path.as_path()))
        .map_err(|e| e.to_string())?;
    if cancelled() {
        return Ok((false, None));
    }
    let directory = target
        .path()
        .parent()
        .ok_or("The bundle path has no folder.")?;
    let media = if include_files { clips.as_slice() } else { &[] };
    let checkpoint = if media.is_empty() {
        None
    } else {
        Some(BundleCheckpoint::open(target.path())?)
    };
    let Some(copies) = prepare_export_copies(
        checkpoint.as_ref(),
        directory,
        &bundle_db,
        settings_json,
        media,
        cancelled,
        progress,
        &available_bytes,
    )?
    else {
        return Ok((false, None));
    };
    let archive = scratch.path().join("bundle.zip");
    let fingerprints = export_manifest(&bundle_db)?;
    if !write_bundle_with_fingerprints(
        &archive,
        &bundle_db,
        settings_json,
        &copies,
        Some(&fingerprints),
        cancelled,
        &mut |done, total| progress(total + done, total * 2),
    )? || (include_files && !verify_export_snapshot(&bundle_db, &clips, cancelled)?)
    {
        return Ok((false, None));
    }
    let mut warning = None;
    let published = target
        .publish_export_if(
            &archive,
            journal_root,
            || !cancelled(),
            |message| {
                warning = Some(message);
            },
        )
        .map_err(|e| e.to_string())?;
    if published {
        if let Some(checkpoint) = checkpoint {
            checkpoint.cleanup();
        }
    }
    Ok((published, warning))
}

struct BundleCheckpoint {
    dir: PathBuf,
    _owner: fs::File,
}

impl BundleCheckpoint {
    fn open(target: &Path) -> Result<Self, String> {
        let key = format!(
            "{:x}",
            Sha256::digest(target.as_os_str().as_encoded_bytes())
        );
        let legacy =
            target.with_file_name(format!("{}bundle-{key}", reversible_trim::STAGE_PREFIX));
        let current =
            target.with_file_name(format!("{}bundle-v2-{key}", reversible_trim::STAGE_PREFIX));
        let (dir, owner) = match Self::read_owner(&legacy, &key)? {
            Some(owner) => (legacy, owner),
            None => {
                if Self::read_owner(&current, &key)?.is_none() {
                    Self::create_checkpoint(&current, &key, |file| file.sync_all())?;
                }
                let owner = Self::read_owner(&current, &key)?.ok_or_else(|| {
                    format!(
                        "The bundle working folder is occupied: {}",
                        current.display()
                    )
                })?;
                (current, owner)
            }
        };
        owner
            .try_lock()
            .map_err(|err| format!("A bundle export is using {}: {err}", dir.display()))?;
        Ok(Self { dir, _owner: owner })
    }

    const OWNER: &str = ".snippit-bundle-owner";

    fn read_owner(dir: &Path, key: &str) -> Result<Option<fs::File>, String> {
        if !dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            return Ok(None);
        }
        let path = dir.join(Self::OWNER);
        if !path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == key.len() as u64)
        {
            return Ok(None);
        }
        let mut file = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|err| err.to_string())?;
        let mut content = Vec::new();
        (&mut file)
            .take(key.len() as u64 + 1)
            .read_to_end(&mut content)
            .map_err(|err| err.to_string())?;
        Ok((content == key.as_bytes()).then_some(file))
    }

    fn create_checkpoint(
        dir: &Path,
        key: &str,
        sync_owner: impl FnOnce(&fs::File) -> io::Result<()>,
    ) -> Result<(), String> {
        let scratch = StagingDir::new(dir).map_err(|err| err.to_string())?;
        let private = scratch.path().join("checkpoint");
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = fs::DirBuilder::new();
        builder.create(&private).map_err(|err| err.to_string())?;
        let mut file =
            fs::File::create_new(private.join(Self::OWNER)).map_err(|err| err.to_string())?;
        file.write_all(key.as_bytes())
            .and_then(|_| sync_owner(&file))
            .map_err(|err| err.to_string())?;
        drop(file);
        reversible_trim::sync_directory(&private).map_err(|err| err.to_string())?;
        match reversible_trim::rename_no_replace(&private, dir) {
            Ok(()) => reversible_trim::sync_directory(dir.parent().unwrap())
                .map_err(|err| err.to_string()),
            // A concurrent export can win publication. The caller validates and
            // locks its owner file. An unrelated occupant stays untouched.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn cleanup(self) {
        let _ = self.prune(&HashSet::new());
        // Keep the lock inode stable across processes retrying the same target.
    }

    fn prune(&self, retained: &HashSet<PathBuf>) -> Result<(), String> {
        for entry in fs::read_dir(&self.dir).map_err(|err| err.to_string())? {
            let entry = entry.map_err(|err| err.to_string())?;
            let name = entry.file_name();
            let is_copy = name
                .to_str()
                .and_then(|name| name.strip_suffix(".copy"))
                .is_some_and(|id| {
                    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
            if is_copy
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && !retained.contains(&entry.path())
            {
                fs::remove_file(entry.path()).map_err(|err| err.to_string())?;
            }
        }
        Ok(())
    }
}

fn prepare_export_copies(
    checkpoint: Option<&BundleCheckpoint>,
    directory: &Path,
    bundle_db: &Path,
    settings_json: &str,
    clips: &[(String, PathBuf)],
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize),
    free_bytes: &dyn Fn(&Path) -> io::Result<u64>,
) -> Result<Option<Vec<(String, PathBuf)>>, String> {
    // Deflate can expand already-compressed data. Allow 1% plus a per-entry
    // header allowance and fixed headroom for ZIP64 index and settings.
    let zip_bound = |size: u64| size.saturating_add(size / 100).saturating_add(4096);
    let mut needed = zip_bound(fs::metadata(bundle_db).map_err(|e| e.to_string())?.len())
        .saturating_add(zip_bound(settings_json.len() as u64));
    let Some(checkpoint) = checkpoint else {
        check_free_bytes(directory, needed, free_bytes)?;
        return Ok(Some(Vec::new()));
    };
    let expected = export_manifest(bundle_db)?;
    let mut copies = Vec::new();
    let mut retained = HashSet::new();
    for (name, source) in clips {
        if cancelled() {
            return Ok(None);
        }
        let digest = expected
            .get(name)
            .ok_or("A bundle recording has no fingerprint.")?;
        let key = format!(
            "{:x}",
            Sha256::digest(format!("{name}\0{digest}").as_bytes())
        );
        let path = checkpoint.dir.join(format!("{key}.copy"));
        let size = source.symlink_metadata().map_err(|e| e.to_string())?.len();
        let reusable = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                if fingerprint(&path).is_ok_and(|actual| actual == *digest) {
                    true
                } else {
                    fs::remove_file(&path).map_err(|err| err.to_string())?;
                    false
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.to_string()),
            Ok(_) => {
                return Err(format!(
                    "The bundle checkpoint is occupied: {}",
                    path.display()
                ))
            }
        };
        needed = needed
            .saturating_add(zip_bound(size))
            .saturating_add(2 * name.len() as u64);
        if !reusable {
            needed = needed.saturating_add(size);
        }
        retained.insert(path.clone());
        copies.push((name, source, digest, path, reusable));
    }
    checkpoint.prune(&retained)?;
    check_free_bytes(directory, needed, free_bytes)?;

    let mut prepared = Vec::new();
    for (name, source, digest, path, reusable) in copies {
        if cancelled() {
            return Ok(None);
        }
        if !reusable && !copy_export_recording(source, &path, digest, cancelled)? {
            return Ok(None);
        }
        prepared.push((name.clone(), path));
        progress(prepared.len(), clips.len() * 2);
    }
    Ok(Some(prepared))
}

fn copy_export_recording(
    source: &Path,
    target: &Path,
    digest: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let result = (|| -> io::Result<bool> {
        let before = source.symlink_metadata()?;
        if !before.is_file() {
            return Err(io::Error::other("Expected a regular recording."));
        }
        let mut input = fs::File::open(source)?;
        let mut output = fs::File::create_new(target)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        loop {
            if cancelled() {
                return Ok(false);
            }
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count])?;
            hasher.update(&buffer[..count]);
        }
        reversible_trim::check_unchanged(source, &before)?;
        if format!("{:x}", hasher.finalize()) != digest {
            return Err(io::Error::other(
                "The recording changed during bundle export.",
            ));
        }
        output.sync_all()?;
        reversible_trim::sync_directory(target.parent().unwrap())?;
        Ok(true)
    })();
    // Incomplete copies are rejected by digest and replaced on the next run.
    result.map_err(|err| format!("Could not checkpoint {}: {err}", source.display()))
}

/// Extract a validated bundle into a private directory.
pub fn read_bundle(zip_path: &Path, out_dir: &Path) -> Result<PathBuf, String> {
    extract_bundle(zip_path, out_dir, None, &|| false)?
        .map(|bundle| bundle.db)
        .ok_or_else(|| "Import cancelled.".into())
}

// zip 2.4.2 indexes entries by name and can collapse identical names.
fn validate_central_directory(
    archive: &mut zip::ZipArchive<fs::File>,
    path: &Path,
) -> Result<(), String> {
    use std::io::{Seek, SeekFrom};
    let mut raw = fs::File::open(path).map_err(|e| e.to_string())?;
    raw.seek(SeekFrom::Start(archive.central_directory_start()))
        .map_err(|e| e.to_string())?;
    for index in 0..archive.len() {
        let start = raw.stream_position().map_err(|e| e.to_string())?;
        let entry = archive.by_index_raw(index).map_err(|e| e.to_string())?;
        if entry.central_header_start() != start {
            return Err("The bundle contains duplicate ZIP entries.".into());
        }
        let mut header = [0; 46];
        raw.read_exact(&mut header).map_err(|e| e.to_string())?;
        let variable: i64 = [28, 30, 32]
            .into_iter()
            .map(|offset| i64::from(u16::from_le_bytes([header[offset], header[offset + 1]])))
            .sum();
        raw.seek(SeekFrom::Current(variable))
            .map_err(|e| e.to_string())?;
    }
    let mut end = [0; 4];
    raw.read_exact(&mut end).map_err(|e| e.to_string())?;
    if !matches!(&end, b"PK\x05\x06" | b"PK\x06\x06") {
        return Err("Unexpected additional entries in the bundle directory.".into());
    }
    Ok(())
}

struct UnpackedBundle {
    db: PathBuf,
    legacy_media: HashMap<String, PathBuf>,
}

fn extract_bundle(
    zip_path: &Path,
    out_dir: &Path,
    legacy_dir: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<UnpackedBundle>, String> {
    let file = fs::File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    validate_central_directory(&mut archive, zip_path)?;
    let mut files = HashSet::new();
    let mut entries = HashSet::new();
    let mut directories = HashSet::new();
    let mut spelling = HashMap::new();
    let mut paths = Vec::new();
    let mut legacy_names = HashSet::new();
    let mut legacy_media = HashMap::new();
    for i in 0..archive.len() {
        if cancelled() {
            return Ok(None);
        }
        let entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name();
        let file_type = entry.unix_mode().unwrap_or(0) & 0o170000;
        if !matches!(
            (entry.is_dir(), file_type),
            (_, 0) | (true, 0o040000) | (false, 0o100000)
        ) {
            return Err(format!("Unsupported bundle entry: {name}"));
        }
        // Old writers appended external database paths verbatim to "clips/".
        // Keep the original spelling as a lookup key and use only a ZIP index
        // for its staged filename, outside the unpacked archive tree.
        if let Some((dir, absolute)) = legacy_dir.zip(name.strip_prefix("clips/")) {
            if !entry.is_dir() && is_absolute_path(absolute) {
                let drive = if absolute.starts_with('/') {
                    ""
                } else {
                    &absolute[..2]
                };
                let tail = safe_relative(&absolute[drive.len() + 1..])?;
                let key = format!("{drive}/{tail}");
                if !legacy_names.insert(key.to_lowercase()) {
                    return Err(format!("Duplicate legacy bundle entry: {name}"));
                }
                let staged = dir.join(i.to_string());
                legacy_media.insert(absolute.to_owned(), staged.clone());
                paths.push(staged);
                continue;
            }
        }
        let path = safe_relative(if entry.is_dir() {
            name.trim_end_matches('/')
        } else {
            name
        })?;
        if !entries.insert(path.to_lowercase()) {
            return Err(format!("Duplicate bundle entry: {path}"));
        }
        let mut current = Path::new(&path);
        loop {
            let exact = current.to_string_lossy().replace('\\', "/");
            let key = exact.to_lowercase();
            if spelling
                .insert(key.clone(), exact.clone())
                .is_some_and(|previous| previous != exact)
            {
                return Err(format!("Conflicting bundle entries: {path}"));
            }
            if current == Path::new(&path) && !entry.is_dir() {
                if directories.contains(&key) || !files.insert(key) {
                    return Err(format!("Duplicate or conflicting bundle entry: {path}"));
                }
            } else {
                if files.contains(&key) {
                    return Err(format!("Expected a bundle directory at {exact}."));
                }
                directories.insert(key);
            }
            match current.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => current = parent,
                _ => break,
            }
        }
        paths.push(out_dir.join(path));
    }
    let db = out_dir.join("library.db");
    if !paths.contains(&db) || !files.contains("library.db") {
        return Err("Bundle is missing its library.db.".into());
    }
    fs::create_dir(out_dir).map_err(|e| e.to_string())?;
    let mut buffer = vec![0; 128 * 1024];
    for (i, out_path) in paths.into_iter().enumerate() {
        if cancelled() {
            return Ok(None);
        }
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
            continue;
        }
        fs::create_dir_all(out_path.parent().unwrap()).map_err(|e| e.to_string())?;
        let mut out = fs::File::create_new(out_path).map_err(|e| e.to_string())?;
        loop {
            if cancelled() {
                return Ok(None);
            }
            let count = entry.read(&mut buffer).map_err(|e| e.to_string())?;
            if count == 0 {
                break;
            }
            out.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
        }
    }
    Ok(Some(UnpackedBundle { db, legacy_media }))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ImportFile {
    staged: PathBuf,
    target: PathBuf,
    digest: String,
}

struct ImportPlan {
    rows: std::collections::HashMap<i64, crate::library::ImportedClip>,
    files: Vec<ImportFile>,
    renamed: usize,
}

fn validated_index(path: &Path) -> Result<rusqlite::Connection, String> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let integrity: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if integrity != "ok" {
        return Err(format!("The bundle index is damaged: {integrity}"));
    }
    for table in ["clips", "folders", "clip_folders"] {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1 AND type = 'table')",
                [table],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !exists {
            return Err(format!("The bundle index is missing its {table} table."));
        }
    }
    crate::library::list_folders(&conn)?;
    let bad_links: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM clip_folders
         WHERE clip_id NOT IN (SELECT id FROM clips) OR folder_id NOT IN (SELECT id FROM folders))",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if bad_links {
        return Err("The bundle index has invalid folder links.".into());
    }
    drop(conn);
    crate::library::open_portable_db(path)
}

fn inspect_target(root: &Path, target: &Path) -> Result<Option<fs::Metadata>, String> {
    if !target.starts_with(root) {
        return Err("Import target is outside the chosen folder.".into());
    }
    for parent in target
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(root))
    {
        match parent.symlink_metadata() {
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("Unsafe import folder: {}.", parent.display()))
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    match target.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

fn plan_import(
    dest: &rusqlite::Connection,
    index: &rusqlite::Connection,
    unpacked: &Path,
    legacy_media: &HashMap<String, PathBuf>,
    root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<ImportPlan>, String> {
    use crate::{library, reversible_trim};
    let manifest = library::bundle_manifest(index)?;
    let clips = library::list_clips(index)?;
    if manifest.is_some() && !legacy_media.is_empty() {
        return Err("A versioned bundle contains legacy absolute recording names.".into());
    }
    if manifest
        .as_ref()
        .is_some_and(|entries| entries.len() != clips.len())
    {
        return Err("The bundle map does not match the library index.".into());
    }
    let mut plan = ImportPlan {
        rows: HashMap::new(),
        files: Vec::new(),
        renamed: 0,
    };
    let indexed_paths: HashSet<_> = library::list_clips(dest)?
        .into_iter()
        .map(|clip| clip.path.to_lowercase())
        .collect();
    let mut reserved = HashSet::new();
    let mut referenced = HashSet::new();
    for clip in clips {
        if cancelled() {
            return Ok(None);
        }
        let entry = manifest
            .as_ref()
            .map(|entries| entries.get(&clip.id).ok_or("Missing clip in bundle map."))
            .transpose()?;
        let relative = match entry {
            Some(info) if info.clip_path == clip.path => safe_relative(&clip.path)?,
            Some(_) => return Err("The bundle clip path does not match its map.".into()),
            None => {
                safe_relative(&clip.path).unwrap_or_else(|_| portable_name(clip.id, &clip.path))
            }
        };
        if !crate::setup::is_video_extension(Path::new(&relative)) {
            return Err(format!(
                "Bundle entry is not a supported recording: {relative}."
            ));
        }
        let legacy_unportable = entry.is_none() && safe_relative(&clip.path).is_err();
        let media_path = if legacy_unportable {
            legacy_media.get(&clip.path).cloned()
        } else {
            Some(unpacked.join("clips").join(&relative))
        };
        let incoming = match (entry.and_then(|info| info.digest.as_deref()), &media_path) {
            (Some(digest), Some(media_path)) => {
                if !referenced.insert(relative.to_lowercase())
                    || reversible_trim::fingerprint(media_path).map_err(|e| e.to_string())?
                        != digest
                {
                    return Err(format!("Media does not match the bundle map: {relative}."));
                }
                Some(digest.to_owned())
            }
            (None, Some(media_path)) if manifest.is_none() && media_path.is_file() => {
                if !referenced.insert(media_path.to_string_lossy().to_lowercase()) {
                    return Err(format!(
                        "More than one library row references {}.",
                        media_path.display()
                    ));
                }
                Some(reversible_trim::fingerprint(media_path).map_err(|e| e.to_string())?)
            }
            _ => None,
        };
        let original = match entry.map(|e| (&e.original_path, &e.original_digest)) {
            Some((Some(path), Some(digest))) if incoming.is_some() => {
                let relative = safe_relative(path)?;
                let from = unpacked.join("clips").join(&relative);
                if !referenced.insert(relative.to_lowercase())
                    || reversible_trim::fingerprint(&from).map_err(|e| e.to_string())? != *digest
                {
                    return Err(format!(
                        "Original does not match the bundle map: {relative}."
                    ));
                }
                Some((from, digest.clone()))
            }
            Some((None, None)) | None => None,
            _ => return Err(format!("Incomplete original reference for {relative}.")),
        };
        let requested = root.join(&relative);
        let mut target = requested.clone();
        let mut suffix = 2;
        let (missing, existing_digest) = loop {
            let path_key = target.to_string_lossy().to_lowercase();
            if !reserved.contains(&path_key) {
                match (inspect_target(root, &target)?, incoming.as_deref()) {
                    (None, None) => break (true, None),
                    (None, Some(_)) if !indexed_paths.contains(&path_key) => break (false, None),
                    (Some(meta), None) if meta.is_file() && !legacy_unportable => {
                        break (false, None)
                    }
                    (Some(meta), Some(hash))
                        if meta.is_file()
                            && reversible_trim::fingerprint(&target)
                                .is_ok_and(|digest| digest == hash) =>
                    {
                        break (false, Some(hash.to_owned()));
                    }
                    _ => {}
                }
            }
            target.set_file_name(crate::setup::suffixed_name(&requested, suffix));
            suffix += 1;
        };
        let path = target
            .to_str()
            .ok_or("Unsupported import filename.")?
            .to_owned();
        if target != requested {
            plan.renamed += 1;
        }
        reserved.insert(path.to_lowercase());
        let attached = match existing_digest.as_deref() {
            Some(digest) => reversible_trim::verified_original(dest, &path, digest)?,
            None => None,
        };
        if let (Some(staged), Some(digest)) = (media_path, &incoming) {
            if existing_digest.is_none() {
                plan.files.push(ImportFile {
                    staged,
                    target: target.clone(),
                    digest: digest.clone(),
                });
            }
        }
        let attached = match (attached, original, incoming) {
            (Some(original), _, _) => Some(original),
            (None, Some((source, original_digest)), Some(trimmed_digest)) => {
                let mut name = reversible_trim::original_path(&target).into_os_string();
                name.push(format!("-{}", uuid::Uuid::new_v4()));
                let backup = PathBuf::from(name);
                plan.files.push(ImportFile {
                    staged: source,
                    target: backup.clone(),
                    digest: original_digest.clone(),
                });
                Some(reversible_trim::Original {
                    backup,
                    original_digest,
                    trimmed_digest,
                })
            }
            _ => None,
        };
        plan.rows.insert(
            clip.id,
            library::ImportedClip {
                path,
                missing,
                original: attached,
            },
        );
    }
    Ok(Some(plan))
}

fn export_manifest(db: &Path) -> Result<HashMap<String, String>, String> {
    let conn = crate::library::open_portable_db(db)?;
    let manifest = crate::library::bundle_manifest(&conn)?.ok_or("Missing bundle manifest.")?;
    let mut expected = HashMap::new();
    for entry in manifest.into_values() {
        if let Some(digest) = entry.digest {
            expected.insert(entry.clip_path, digest);
        }
        if let (Some(path), Some(digest)) = (entry.original_path, entry.original_digest) {
            expected.insert(path, digest);
        }
    }
    Ok(expected)
}

pub(crate) fn verify_export_snapshot(
    db: &Path,
    files: &[(String, PathBuf)],
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let mut expected = export_manifest(db)?;
    for (name, path) in files {
        if cancelled() {
            return Ok(false);
        }
        let digest = crate::reversible_trim::fingerprint(path).map_err(|e| e.to_string())?;
        if expected.remove(name).as_deref() != Some(&digest) {
            return Err(format!(
                "A recording changed during export: {}.",
                path.display()
            ));
        }
    }
    if !expected.is_empty() {
        return Err("The bundle snapshot is missing a recording.".into());
    }
    Ok(true)
}

fn open_import_owner(stage: &Path) -> io::Result<fs::File> {
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(stage.join(".snippit-import-owner"))
}

pub(crate) fn import_library(
    conn: &rusqlite::Connection,
    archive: &Path,
    root: &Path,
    replace: bool,
    cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(usize, usize),
) -> Result<Option<crate::library::ImportStats>, String> {
    import_with_links(
        conn,
        archive,
        root,
        replace,
        cancelled,
        on_file,
        &require_hard_links,
    )
}

fn import_with_links(
    conn: &rusqlite::Connection,
    archive: &Path,
    root: &Path,
    replace: bool,
    cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(usize, usize),
    check_links: &dyn Fn(&Path, &Path) -> Result<(), String>,
) -> Result<Option<crate::library::ImportStats>, String> {
    let root = dunce::canonicalize(root).map_err(|e| e.to_string())?;
    if cancelled() {
        return Ok(None);
    }
    let input = fs::File::open(archive).map_err(|err| err.to_string())?;
    let listing = zip::ZipArchive::new(input).map_err(|err| err.to_string())?;
    if listing
        .file_names()
        .any(|name| name.starts_with("clips/") && !name.ends_with('/'))
    {
        check_links(&root, &root)?;
    }
    drop(listing);
    let mut stage = StagingDir::new(&root.join("library.zip")).map_err(|e| e.to_string())?;
    let unpacked = stage.path().join("unpacked");
    let legacy_dir = stage.path().join("legacy-media");
    let Some(bundle) = extract_bundle(archive, &unpacked, Some(&legacy_dir), cancelled)? else {
        return Ok(None);
    };
    let index = validated_index(&bundle.db)?;
    let Some(plan) = plan_import(
        conn,
        &index,
        &unpacked,
        &bundle.legacy_media,
        &root,
        cancelled,
    )?
    else {
        return Ok(None);
    };
    if cancelled() {
        return Ok(None);
    }

    let mut probed = HashSet::new();
    for file in &plan.files {
        let parent = file
            .target
            .parent()
            .ok_or("Invalid bundle publication path.")?;
        let ancestor = parent
            .ancestors()
            .find(|ancestor| ancestor.is_dir())
            .ok_or("No destination folder exists.")?;
        if ancestor != root && probed.insert(ancestor) {
            check_links(stage.path(), ancestor)?;
        }
    }

    let stage_key = stage
        .path()
        .to_str()
        .ok_or("Unsupported import directory name.")?;
    let owner = open_import_owner(stage.path()).map_err(|e| e.to_string())?;
    owner.try_lock().map_err(|e| e.to_string())?;
    let journal = serde_json::to_string(&plan.files).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO bundle_imports VALUES (?1, ?2)",
        rusqlite::params![stage_key, journal],
    )
    .map_err(|e| e.to_string())?;
    stage.retain();
    let result = publish_import(
        conn,
        &index,
        &root,
        stage.path(),
        &plan,
        replace,
        cancelled,
        on_file,
    );
    if !matches!(&result, Ok(Some(_))) {
        rollback_import(conn, stage.path(), &plan.files).map_err(|e| {
            format!(
                "The import needs recovery at {}: {e}",
                stage.path().display()
            )
        })?;
    }
    drop(index);
    drop(owner);
    let _ = fs::remove_dir_all(stage.path());
    result
}

fn publish_import(
    conn: &rusqlite::Connection,
    index: &rusqlite::Connection,
    root: &Path,
    stage: &Path,
    plan: &ImportPlan,
    replace: bool,
    cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(usize, usize),
) -> Result<Option<crate::library::ImportStats>, String> {
    for (i, file) in plan.files.iter().enumerate() {
        if cancelled() {
            return Ok(None);
        }
        if inspect_target(root, &file.target)?.is_some() {
            return Err(format!(
                "An import destination became occupied: {}.",
                file.target.display()
            ));
        }
        fs::create_dir_all(file.target.parent().unwrap()).map_err(|e| e.to_string())?;
        let target =
            Publication::new(&file.target, [file.staged.as_path()]).map_err(|e| e.to_string())?;
        target
            .publish_new(&file.staged)
            .map_err(|e| e.to_string())?;
        on_file(i + 1, plan.files.len());
    }
    if cancelled() {
        return Ok(None);
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut stats = crate::library::import_mapped_index(&tx, index, replace, &plan.rows)?;
    for publication in &plan.files {
        crate::library::sync_state_remove(&tx, &publication.target.to_string_lossy())?;
    }
    stats.renamed = plan.renamed;
    tx.execute(
        "DELETE FROM bundle_imports WHERE staging = ?1",
        [stage.to_string_lossy().as_ref()],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(stats))
}

fn rollback_import(
    conn: &rusqlite::Connection,
    stage: &Path,
    files: &[ImportFile],
) -> Result<(), String> {
    let claims = stage.join(".snippit-rollback");
    let mut changed = None;
    for (index, file) in files.iter().enumerate().rev() {
        let claim = claims.join(index.to_string());
        match claim.symlink_metadata() {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !same_file::is_same_file(&file.staged, &file.target).unwrap_or(false) {
                    continue;
                }
                fs::create_dir_all(&claims).map_err(|e| e.to_string())?;
                match crate::reversible_trim::rename_no_replace(&file.target, &claim) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err.to_string()),
                }
            }
            Err(err) => return Err(err.to_string()),
        }
        let same_recording = claim.symlink_metadata().is_ok_and(|meta| meta.is_file())
            && same_file::is_same_file(&file.staged, &claim).unwrap_or(false);
        if same_recording
            && crate::reversible_trim::fingerprint(&claim).is_ok_and(|digest| digest == file.digest)
        {
            fs::remove_file(&claim).map_err(|e| e.to_string())?;
            continue;
        }
        crate::reversible_trim::rename_no_replace(&claim, &file.target).map_err(|err| {
            format!(
                "Could not restore {}: {err}. The displaced file is preserved at {}.",
                file.target.display(),
                claim.display()
            )
        })?;
        if same_recording {
            changed = Some(&file.target);
            break;
        }
    }
    for dir in files
        .iter()
        .filter_map(|file| file.target.parent())
        .chain([claims.as_path()])
    {
        match crate::reversible_trim::sync_directory(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "Could not sync {} after import rollback: {err}",
                    dir.display()
                ));
            }
        }
    }
    if let Some(path) = changed {
        return Err(format!("An imported file changed at {}.", path.display()));
    }
    conn.execute(
        "DELETE FROM bundle_imports WHERE staging = ?1",
        [stage.to_string_lossy().as_ref()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn publish_recording(
    conn: &rusqlite::Connection,
    stage: &mut StagingDir,
    target: &Publication,
    staged: &Path,
    commit: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let path = stage.path().to_str().ok_or("Unsupported staging path.")?;
    let file = ImportFile {
        staged: staged.to_owned(),
        target: target.path().to_owned(),
        digest: crate::reversible_trim::fingerprint(staged).map_err(|e| e.to_string())?,
    };
    let files = [file];
    let owner = open_import_owner(stage.path()).map_err(|e| e.to_string())?;
    owner.try_lock().map_err(|e| e.to_string())?;
    let json = serde_json::to_string(&files).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO bundle_imports VALUES (?1, ?2)",
        rusqlite::params![path, json],
    )
    .map_err(|e| e.to_string())?;
    stage.retain();
    let result = (|| {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        commit(&tx)?;
        target.publish_new(staged).map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM bundle_imports WHERE staging = ?1",
            [stage.path().to_string_lossy().as_ref()],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    })();
    if result.is_err() {
        rollback_import(conn, stage.path(), &files)?;
    }
    stage.cleanup_on_drop();
    result
}

pub(crate) fn recover_imports(conn: &rusqlite::Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT staging FROM bundle_imports")
        .map_err(|e| e.to_string())?;
    let stages = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for stage in stages {
        let path = Path::new(&stage);
        let owner = match open_import_owner(path) {
            Ok(owner) => match owner.try_lock() {
                Ok(()) => Some(owner),
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(err) => return Err(format!("Could not lock import at {stage}: {err}")),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(format!("Could not open import at {stage}: {err}")),
        };
        // The live writer may have committed between listing and locking.
        let files = conn
            .query_row(
                "SELECT publications FROM bundle_imports WHERE staging = ?1",
                [&stage],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(files) = files else { continue };
        let files: Vec<ImportFile> = serde_json::from_str(&files).map_err(|e| e.to_string())?;
        rollback_import(conn, path, &files)?;
        drop(owner);
        let _ = fs::remove_dir_all(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export_fixture(root: &Path) -> (rusqlite::Connection, PathBuf) {
        use crate::{library, probe::ClipMeta};
        let clips = root.join("Clips");
        fs::create_dir(&clips).unwrap();
        let db = library::open_db(&root.join("library.db")).unwrap();
        let meta = ClipMeta {
            duration_secs: 1.0,
            width: 10,
            height: 10,
            container: "mp4".into(),
            video_codec: "h264".into(),
            audio_tracks: vec![],
            captured_at: None,
            file_mtime: None,
        };
        for (name, bytes) in [
            ("a.mp4", b"first clip".as_slice()),
            ("b.mp4", b"second clip".as_slice()),
            ("c.mp4", b"third clip".as_slice()),
        ] {
            let path = clips.join(name);
            fs::write(&path, bytes).unwrap();
            library::upsert_clip(&db, path.to_str().unwrap(), &meta, None).unwrap();
        }
        (db, clips)
    }

    #[test]
    fn checkpoint_bootstrap_can_retry_without_claiming_unrelated_folders() {
        let fixture = StagingDir::new(&std::env::temp_dir().join("snippit-checkpoint")).unwrap();
        let target = fixture.path().join("backup.zip");
        let key = format!(
            "{:x}",
            Sha256::digest(target.as_os_str().as_encoded_bytes())
        );
        let legacy =
            target.with_file_name(format!("{}bundle-{key}", reversible_trim::STAGE_PREFIX));
        let current =
            target.with_file_name(format!("{}bundle-v2-{key}", reversible_trim::STAGE_PREFIX));

        // The old publisher could leave this directory without an owner file.
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("keep.txt"), b"unrelated bytes").unwrap();
        assert!(BundleCheckpoint::create_checkpoint(&current, &key, |_| {
            Err(io::Error::other("interrupted during owner publication"))
        })
        .is_err());
        assert!(!current.exists());
        let checkpoint = BundleCheckpoint::open(&target).unwrap();
        assert_eq!(checkpoint.dir, current);
        assert!(BundleCheckpoint::open(&target).is_err());
        assert_eq!(
            fs::read(legacy.join("keep.txt")).unwrap(),
            b"unrelated bytes"
        );
        drop(checkpoint);
        assert_eq!(BundleCheckpoint::open(&target).unwrap().dir, current);
    }

    #[test]
    fn cancelled_bundle_reuses_verified_media_and_publishes_only_a_complete_zip() {
        use std::cell::Cell;
        let fixture = StagingDir::new(&std::env::temp_dir().join("snippit-export")).unwrap();
        let root = fixture.path();
        let (db, clips) = export_fixture(root);
        let path = root.join("movie-library.zip");
        let target = Publication::new(&path, []).unwrap();
        let target_root = root.join("restored");
        fs::create_dir(&target_root).unwrap();
        let recovery = root.join("recovery");
        let cancelled = Cell::new(false);
        let done = export_library(
            &db,
            &target,
            clips.to_str().unwrap(),
            true,
            "{}",
            &recovery,
            &|| cancelled.get(),
            &mut |done, total| {
                assert_eq!(total, 6);
                if done == 2 {
                    cancelled.set(true);
                }
            },
        )
        .unwrap()
        .0;
        assert!(!done);
        assert!(!path.exists());

        let checkpoint = BundleCheckpoint::open(target.path()).unwrap();
        let mut copies: Vec<_> = fs::read_dir(&checkpoint.dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "copy"))
            .collect();
        assert_eq!(copies.len(), 2);
        let copy = copies.pop().unwrap();
        let stale_copy = copies.pop().unwrap();
        let copied_before = copy.metadata().unwrap().modified().unwrap();
        drop(checkpoint);
        // Keep one verified checkpoint, and change another whose old digest was saved.
        let changed = match fs::read(&stale_copy).unwrap().as_slice() {
            b"first clip" => "a.mp4",
            b"second clip" => "b.mp4",
            b"third clip" => "c.mp4",
            _ => panic!("unexpected checkpoint"),
        };
        fs::write(clips.join(changed), b"revised clip").unwrap();

        let mut observed = false;
        assert!(
            export_library(
                &db,
                &target,
                clips.to_str().unwrap(),
                true,
                "{}",
                &recovery,
                &|| false,
                &mut |done, _| {
                    if done == 3 {
                        assert!(!stale_copy.exists());
                        assert_eq!(copy.metadata().unwrap().modified().unwrap(), copied_before);
                        observed = true;
                        assert!(!path.exists());
                    }
                },
            )
            .unwrap()
            .0
        );
        assert!(observed);
        assert!(!copy.exists());
        let installed = crate::library::open_db(&root.join("restored.db")).unwrap();
        let result = import_library(
            &installed,
            &path,
            &target_root,
            false,
            &|| false,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(result.unwrap().added, 3);
        assert_eq!(
            fs::read(target_root.join(changed)).unwrap(),
            b"revised clip"
        );
    }

    #[test]
    fn bundle_preflight_rejects_low_space_and_unsupported_import_links() {
        let fixture = StagingDir::new(&std::env::temp_dir().join("snippit-export")).unwrap();
        let root = fixture.path();
        let (db, clips) = export_fixture(root);
        let path = root.join("export.zip");
        let target = Publication::new(&path, []).unwrap();
        let snapshot = root.join("portable.db");
        let files =
            crate::library::export_bundle_index(&db, &snapshot, clips.to_str().unwrap(), true)
                .unwrap()
                .into_iter()
                .map(|(name, path)| (name, PathBuf::from(path)))
                .collect::<Vec<_>>();
        let checkpoint = BundleCheckpoint::open(target.path()).unwrap();
        let err = prepare_export_copies(
            Some(&checkpoint),
            root,
            &snapshot,
            "{}",
            &files,
            &|| false,
            &mut |_, _| panic!("copy started despite low space"),
            &|_| Ok(0),
        )
        .unwrap_err();
        assert!(err.contains("Not enough free space"));
        assert!(!path.exists());
        drop(checkpoint);

        assert!(
            export_library(
                &db,
                &target,
                clips.to_str().unwrap(),
                true,
                "{}",
                &root.join("recovery"),
                &|| false,
                &mut |_, _| {},
            )
            .unwrap()
            .0
        );
        let target_root = root.join("restored");
        fs::create_dir(&target_root).unwrap();
        let installed = crate::library::open_db(&root.join("restored.db")).unwrap();
        let err = import_with_links(
            &installed,
            &path,
            &target_root,
            false,
            &|| false,
            &mut |_, _| panic!("published before checking recovery support"),
            &|_, _| Err("fixture: hard links unsupported".into()),
        )
        .unwrap_err();
        assert!(err.contains("hard links unsupported"));
        assert!(fs::read_dir(&target_root).unwrap().next().is_none());
        let pending: u32 = installed
            .query_row("SELECT COUNT(*) FROM bundle_imports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pending, 0);
    }

    #[test]
    fn settings_only_bundle_has_no_media_checkpoints_or_link_requirement() {
        let fixture = StagingDir::new(&std::env::temp_dir().join("snippit-export")).unwrap();
        let root = fixture.path();
        let (db, clips) = export_fixture(root);
        fs::remove_dir_all(&clips).unwrap();
        let path = root.join("settings-only.zip");
        let target = Publication::new(&path, []).unwrap();
        assert!(
            export_library(
                &db,
                &target,
                clips.to_str().unwrap(),
                false,
                "{}",
                &root.join("recovery"),
                &|| false,
                &mut |_, _| {},
            )
            .unwrap()
            .0
        );
        let installed = crate::library::open_db(&root.join("restored.db")).unwrap();
        let target_root = root.join("restored");
        fs::create_dir(&target_root).unwrap();
        assert!(import_with_links(
            &installed,
            &path,
            &target_root,
            false,
            &|| false,
            &mut |_, _| {},
            &|_, _| panic!("settings-only archive has no hard-link publications"),
        )
        .unwrap()
        .is_some());
        assert!(crate::library::list_clips(&installed)
            .unwrap()
            .iter()
            .all(|clip| clip.missing));
    }

    #[test]
    fn recovery_rolls_back_an_abandoned_import() {
        let root_target = std::env::temp_dir().join("snippit-recovery");
        let root = StagingDir::new(&root_target).unwrap();
        let db_path = root.path().join("library.db");
        let conn = crate::library::open_db(&db_path).unwrap();
        let target = root.path().join("clip.mp4");
        let mut stage = StagingDir::new(&target).unwrap();
        let staged = stage.output(&target);
        fs::write(&staged, b"recording").unwrap();
        let owner = open_import_owner(stage.path()).unwrap();
        owner.try_lock().unwrap();
        let file = ImportFile {
            digest: crate::reversible_trim::fingerprint(&staged).unwrap(),
            staged: staged.clone(),
            target: target.clone(),
        };
        let stage_path = stage.path().to_owned();
        conn.execute(
            "INSERT INTO bundle_imports VALUES (?1, ?2)",
            rusqlite::params![
                stage_path.to_str().unwrap(),
                serde_json::to_string(&[file]).unwrap()
            ],
        )
        .unwrap();
        Publication::new(&target, [])
            .unwrap()
            .publish_new(&staged)
            .unwrap();
        stage.retain();
        drop(stage);
        drop(owner);
        drop(conn);

        let startup = crate::library::open_db(&db_path).unwrap();
        recover_imports(&startup).unwrap();
        assert!(!target.exists());
        assert!(!stage_path.exists());
        let remaining: u32 = startup
            .query_row("SELECT COUNT(*) FROM bundle_imports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn import_rollback_restores_an_unrelated_file_claimed_during_a_swap() {
        let root = StagingDir::new(&std::env::temp_dir().join("snippit-rollback-swap")).unwrap();
        let target = root.path().join("clip.mp4");
        let staged = root.path().join("staged.mp4");
        let claims = root.path().join(".snippit-rollback");
        fs::create_dir(&claims).unwrap();
        fs::write(&staged, b"recording").unwrap();
        // Simulate recovery after the competing file was claimed under the
        // journal's private name, before its identity could be checked.
        fs::write(claims.join("0"), b"unrelated file").unwrap();
        let conn = crate::library::open_db(&root.path().join("library.db")).unwrap();
        let file = ImportFile {
            digest: crate::reversible_trim::fingerprint(&staged).unwrap(),
            staged,
            target: target.clone(),
        };
        rollback_import(&conn, root.path(), &[file]).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"unrelated file");
        assert!(!claims.join("0").exists());
    }

    #[test]
    fn is_absolute_path_detects_unix_and_windows_roots() {
        assert!(is_absolute_path("/home/a.mp4"));
        assert!(is_absolute_path("C:\\clips\\a.mp4"));
        assert!(is_absolute_path("D:/clips/a.mp4"));
        assert!(!is_absolute_path("sub/a.mp4"));
        assert!(!is_absolute_path("a.mp4"));
    }

    #[test]
    fn relativize_strips_root_and_normalizes_separators() {
        assert_eq!(relativize_path("/root/sub/a.mp4", "/root"), "sub/a.mp4");
        assert_eq!(relativize_path("/root/a.mp4", "/root/"), "a.mp4");
        assert_eq!(
            relativize_path("C:\\root\\sub\\a.mp4", "C:\\root"),
            "sub/a.mp4"
        );
    }

    #[test]
    fn relativize_leaves_paths_outside_the_root_untouched() {
        assert_eq!(
            relativize_path("/elsewhere/a.mp4", "/root"),
            "/elsewhere/a.mp4"
        );
    }

    #[test]
    fn rejects_nonportable_paths() {
        for path in [
            "../folder/a.mp4",
            "/absolute.mp4",
            "D:\\recording.mp4",
            "NUL.mp4",
            "a//b",
        ] {
            assert!(safe_relative(path).is_err(), "{path}");
        }
        assert_eq!(safe_relative("games\\clip.mp4").unwrap(), "games/clip.mp4");
    }

    #[test]
    fn write_then_read_bundle_round_trips_files() {
        let dir = std::env::temp_dir().join(format!("snippit_bundle_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        fs::write(&db, b"SQLITE-BYTES").unwrap();
        let clip = dir.join("a.mp4");
        fs::write(&clip, b"VIDEO").unwrap();
        let zip_path = dir.join("bundle.zip");

        let ok = write_bundle(
            &zip_path,
            &db,
            "{\"ingestionMode\":\"watch\"}",
            &[("games/a.mp4".to_string(), clip.clone())],
            &|| false,
            &mut |_d, _t| {},
        )
        .unwrap();
        assert!(ok);

        let out = dir.join("unpacked");
        let extracted_db = read_bundle(&zip_path, &out).unwrap();
        assert_eq!(fs::read(&extracted_db).unwrap(), b"SQLITE-BYTES");
        assert_eq!(
            fs::read(out.join("settings.json")).unwrap(),
            b"{\"ingestionMode\":\"watch\"}"
        );
        assert_eq!(fs::read(out.join("clips/games/a.mp4")).unwrap(), b"VIDEO");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "streams a sparse file larger than 4 GiB"]
    fn bundle_zip64_round_trip() {
        use std::io::{Seek, SeekFrom};
        const LEN: u64 = (1 << 32) + 1;
        let dir = std::env::temp_dir().join(format!("bundle-zip64-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let db = dir.join("library.db");
        let clip = dir.join("large.mp4");
        let dest = dir.join("bundle.zip");
        fs::write(&db, b"index").unwrap();
        let mut sparse = fs::File::create_new(&clip).unwrap();
        sparse.set_len(LEN).unwrap();
        sparse.write_all(b"A").unwrap();
        sparse.seek(SeekFrom::Start(LEN - 1)).unwrap();
        sparse.write_all(b"Z").unwrap();
        drop(sparse);

        assert!(write_bundle(
            &dest,
            &db,
            "{}",
            &[("large.mp4".into(), clip)],
            &|| false,
            &mut |_, _| {}
        )
        .unwrap());
        let mut archive = zip::ZipArchive::new(fs::File::open(dest).unwrap()).unwrap();
        let mut entry = archive.by_name("clips/large.mp4").unwrap();
        assert_eq!(entry.size(), LEN);
        let mut boundary = [0];
        entry.read_exact(&mut boundary).unwrap();
        assert_eq!(&boundary, b"A");
        assert_eq!(
            io::copy(&mut entry.by_ref().take(LEN - 2), &mut io::sink()).unwrap(),
            LEN - 2
        );
        entry.read_exact(&mut boundary).unwrap();
        assert_eq!(&boundary, b"Z");
        assert_eq!(entry.read(&mut boundary).unwrap(), 0);
        drop(entry);
        drop(archive);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_bundle_restores_relative_and_external_media_under_new_root() {
        use crate::{library, probe::ClipMeta};

        let stage = StagingDir::new(&std::env::temp_dir().join("legacy-bundle.zip")).unwrap();
        let root = stage.path();
        let source_db = root.join("source.db");
        let target_root = root.join("restored");
        fs::create_dir(&target_root).unwrap();
        let src = library::open_db(&source_db).unwrap();
        let meta = ClipMeta {
            duration_secs: 1.0,
            width: 10,
            height: 10,
            container: "mp4".into(),
            video_codec: "h264".into(),
            audio_tracks: vec![],
            captured_at: Some(23),
            file_mtime: None,
        };
        let recordings: [(&str, &str, Option<&[u8]>); 5] = [
            ("games/clip.mp4", "Primary", Some(b"primary")),
            ("/recordings/extra/clip.mp4", "Linux", Some(b"linux")),
            (r"C:\recordings\extra\clip.mp4", "Windows", Some(b"windows")),
            ("/unmatched/clip.mp4", "Ambiguous basename", None),
            (r"D:\unmatched\absent.mp4", "Missing", None),
        ];
        let folder = library::create_folder(&src, "Old recordings").unwrap();
        for (path, title, _) in recordings {
            let clip = library::upsert_clip(&src, path, &meta, None).unwrap();
            library::rename_clip(&src, clip.id, title).unwrap();
            library::add_clip_to_folder(&src, clip.id, folder.id).unwrap();
        }
        drop(src);

        let archive = root.join("legacy.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("library.db", options).unwrap();
        io::copy(&mut fs::File::open(source_db).unwrap(), &mut zip).unwrap();
        zip.start_file("settings.json", options).unwrap();
        zip.write_all(b"{}").unwrap();
        // The old writer used the stored database path verbatim after "clips/".
        for (path, _, bytes) in recordings {
            if let Some(bytes) = bytes {
                zip.start_file(format!("clips/{path}"), options).unwrap();
                zip.write_all(bytes).unwrap();
            }
        }
        zip.start_file("clips//unrelated/absent.mp4", options)
            .unwrap();
        zip.write_all(b"orphaned media").unwrap();
        zip.finish().unwrap();

        let dest_db = root.join("destination.db");
        let dest = library::open_db(&dest_db).unwrap();
        let stats = import_library(
            &dest,
            &archive,
            &target_root,
            false,
            &|| false,
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!((stats.added, stats.missing), (5, 2));
        drop(dest);
        let dest = library::open_db(&dest_db).unwrap();
        let folder = library::folder_id_by_name(&dest, "Old recordings")
            .unwrap()
            .unwrap();
        let restored = library::list_clips_in_folder(&dest, folder).unwrap();
        assert_eq!(restored.len(), recordings.len());
        let target_root = dunce::canonicalize(target_root).unwrap();
        for (_, title, bytes) in recordings {
            let row = restored
                .iter()
                .find(|row| row.display_name == title)
                .unwrap();
            let path = Path::new(&row.path);
            assert!(path.starts_with(&target_root), "{path:?}");
            assert_eq!(row.missing, bytes.is_none());
            assert_eq!(row.captured_at, Some(23));
            if let Some(bytes) = bytes {
                assert_eq!(fs::read(path).unwrap(), bytes);
            } else {
                assert!(!path.exists());
            }
        }
        assert_eq!(
            fs::read(target_root.join("games/clip.mp4")).unwrap(),
            b"primary"
        );
        assert_eq!(fs::read_dir(&target_root).unwrap().count(), 2);
        assert_eq!(
            fs::read_dir(target_root.join("_external")).unwrap().count(),
            2
        );
    }

    #[test]
    fn legacy_bundle_import_rejects_unsafe_entries_before_publication() {
        let stage = StagingDir::new(&std::env::temp_dir().join("legacy-unsafe.zip")).unwrap();
        let target = stage.path().join("restored");
        fs::create_dir(&target).unwrap();
        let source_db = stage.path().join("source.db");
        drop(crate::library::open_db(&source_db).unwrap());
        let dest = crate::library::open_db(&stage.path().join("destination.db")).unwrap();

        for (names, symlink, expected_error) in [
            (&["/absolute.mp4"][..], false, "Unsafe bundle path"),
            (&[r"C:\absolute.mp4"][..], false, "Unsafe bundle path"),
            (
                &["clips//recordings/../traversal.mp4"][..],
                false,
                "Unsafe bundle path",
            ),
            (
                &[r"clips/C:\recordings\..\traversal.mp4"][..],
                false,
                "Unsafe bundle path",
            ),
            (
                &[r"clips/C:\extra\clip.mp4", "clips/c:/extra/CLIP.mp4"][..],
                false,
                "Duplicate legacy bundle entry",
            ),
            (
                &["clips//recordings/link.mp4"][..],
                true,
                "Unsupported bundle entry",
            ),
        ] {
            let archive = stage.path().join("unsafe.zip");
            let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("library.db", options).unwrap();
            io::copy(&mut fs::File::open(&source_db).unwrap(), &mut zip).unwrap();
            for name in names {
                if symlink {
                    zip.add_symlink(name, "outside.mp4", options).unwrap();
                } else {
                    zip.start_file(name, options).unwrap();
                }
            }
            zip.finish().unwrap();

            let error = import_library(&dest, &archive, &target, false, &|| false, &mut |_, _| {})
                .unwrap_err();
            assert!(error.contains(expected_error), "{names:?}: {error}");
            assert!(crate::library::list_clips(&dest).unwrap().is_empty());
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        }
    }

    #[test]
    fn bundle_merge_preserves_conflicting_recording_and_imports_its_verified_undo() {
        use crate::{library, probe::ClipMeta, reversible_trim};
        let root = std::env::temp_dir().join(format!("bundle-merge-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source_root = root.join("original-root");
        let target_root = root.join("new-root");
        fs::create_dir(&source_root).unwrap();
        fs::create_dir(&target_root).unwrap();
        let source = source_root.join("clip.mp4");
        fs::write(&source, b"source recording").unwrap();
        let meta = ClipMeta {
            duration_secs: 1.0,
            width: 10,
            height: 10,
            container: "mp4".into(),
            video_codec: "h264".into(),
            audio_tracks: vec![],
            captured_at: Some(23),
            file_mtime: None,
        };
        let src = library::open_db(&root.join("source.db")).unwrap();
        let path = source.to_str().unwrap();
        let row = library::upsert_clip(&src, path, &meta, None).unwrap();
        library::set_favorite(&src, row.id, true).unwrap();
        let folder = library::create_folder(&src, "Favorites").unwrap();
        library::add_clip_to_folder(&src, row.id, folder.id).unwrap();
        let before = reversible_trim::fingerprint(&source).unwrap();
        let stage = StagingDir::new(&source).unwrap();
        fs::write(stage.output(&source), b"trimmed recording").unwrap();
        reversible_trim::ClipRevision {
            id: row.id,
            path,
            source: &source,
            before: &before,
        }
        .trim(&src, &stage, meta.clone())
        .unwrap();
        drop(stage);

        let moved_root = root.join("moved-root");
        crate::relocate::relocate_folder(
            &src,
            &source_root,
            &moved_root,
            crate::relocate::Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert!(!source.exists());
        let index = root.join("index.db");
        let files =
            library::export_bundle_index(&src, &index, moved_root.to_str().unwrap(), true).unwrap();
        let archive = root.join("bundle.zip");
        let files = files
            .into_iter()
            .map(|(name, path)| (name, PathBuf::from(path)))
            .collect::<Vec<_>>();
        assert!(write_bundle(&archive, &index, "{}", &files, &|| false, &mut |_, _| {}).unwrap());
        drop(src);
        fs::remove_dir_all(moved_root).unwrap();

        let existing = target_root.join("clip.mp4");
        fs::write(&existing, b"existing recording").unwrap();
        let dest = library::open_db(&root.join("destination.db")).unwrap();
        let existing_row =
            library::upsert_clip(&dest, existing.to_str().unwrap(), &meta, None).unwrap();
        let cancel = std::cell::Cell::new(false);
        assert!(import_library(
            &dest,
            &archive,
            &target_root,
            false,
            &|| cancel.get(),
            &mut |_, _| cancel.set(true)
        )
        .unwrap()
        .is_none());
        assert_eq!(
            library::list_clips(&dest).unwrap(),
            vec![existing_row.clone()]
        );
        assert_eq!(fs::read_dir(&target_root).unwrap().count(), 1);
        dest.execute_batch(
            "CREATE TRIGGER reject_import BEFORE INSERT ON clips WHEN NEW.path LIKE '%(2).mp4'
            BEGIN SELECT RAISE(ABORT, 'fixture rejects import'); END;",
        )
        .unwrap();
        assert!(import_library(
            &dest,
            &archive,
            &target_root,
            false,
            &|| false,
            &mut |_, _| {}
        )
        .is_err());
        assert_eq!(library::list_clips(&dest).unwrap(), [existing_row]);
        assert_eq!(fs::read_dir(&target_root).unwrap().count(), 1);
        dest.execute_batch("DROP TRIGGER reject_import").unwrap();
        let startup = library::open_db(&root.join("destination.db")).unwrap();
        let mut recovery_runs = 0;
        let result = import_library(
            &dest,
            &archive,
            &target_root,
            false,
            &|| false,
            &mut |_, _| {
                recover_imports(&startup).unwrap();
                recovery_runs += 1;
                let active: u32 = startup
                    .query_row("SELECT COUNT(*) FROM bundle_imports", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(active, 1);
            },
        )
        .unwrap()
        .unwrap();
        assert!(recovery_runs > 0);
        drop(startup);
        assert_eq!(result.renamed, 1);
        assert_eq!(fs::read(&existing).unwrap(), b"existing recording");
        let imported = target_root.join("clip (2).mp4");
        let path = imported.to_str().unwrap();
        let row = library::list_clips(&dest)
            .unwrap()
            .into_iter()
            .find(|row| row.path == path)
            .unwrap();
        assert!(row.favorite);
        assert_eq!(row.captured_at, Some(23));
        let folder = library::folder_id_by_name(&dest, "Favorites")
            .unwrap()
            .unwrap();
        assert_eq!(
            library::list_clips_in_folder(&dest, folder).unwrap(),
            [row.clone()]
        );
        let digest = reversible_trim::fingerprint(&imported).unwrap();
        let original = reversible_trim::verified_original(&dest, path, &digest)
            .unwrap()
            .unwrap();
        reversible_trim::ClipRevision {
            id: row.id,
            path,
            source: &imported,
            before: &digest,
        }
        .restore(&dest, original, meta)
        .unwrap();
        assert_eq!(fs::read(&imported).unwrap(), b"source recording");

        // A missing recording still owns its path in the destination index.
        fs::remove_file(&existing).unwrap();
        dest.execute(
            "UPDATE clips SET missing = 1 WHERE path = ?1",
            [existing.to_str().unwrap()],
        )
        .unwrap();
        let stats = import_library(
            &dest,
            &archive,
            &target_root,
            false,
            &|| false,
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(stats.renamed, 1);
        assert!(!existing.exists());
        assert_eq!(
            fs::read(target_root.join("clip (3).mp4")).unwrap(),
            b"trimmed recording"
        );
        drop(dest);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_replacement_preserves_previous_bundle() {
        let dir =
            std::env::temp_dir().join(format!("snippit-bundle-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let db = dir.join("library.db");
        let clip = dir.join("clip.mp4");
        let dest = dir.join("backup.zip");
        fs::write(&db, b"index").unwrap();
        fs::write(&clip, b"new clip").unwrap();
        fs::write(&dest, b"previous backup").unwrap();
        let cancelled = std::cell::Cell::new(false);
        let result = write_bundle(
            &dest,
            &db,
            "{}",
            &[("clip.mp4".into(), clip)],
            &|| cancelled.get(),
            &mut |_, _| cancelled.set(true),
        );
        let bytes = fs::read(&dest);
        let entries = fs::read_dir(&dir).unwrap().count();
        fs::remove_dir_all(&dir).unwrap();
        assert!(!result.unwrap());
        assert_eq!(bytes.unwrap(), b"previous backup");
        assert_eq!(entries, 3);
    }

    #[test]
    fn write_bundle_cancel_removes_partial_zip() {
        let dir =
            std::env::temp_dir().join(format!("snippit_bundle_cancel_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        fs::write(&db, b"DB").unwrap();
        let clip = dir.join("a.mp4");
        fs::write(&clip, b"V").unwrap();
        let zip_path = dir.join("bundle.zip");

        let ok = write_bundle(
            &zip_path,
            &db,
            "{}",
            &[("a.mp4".to_string(), clip)],
            &|| true, // cancel immediately
            &mut |_d, _t| {},
        )
        .unwrap();
        assert!(!ok);
        assert!(!zip_path.exists(), "partial bundle should be cleaned up");

        let _ = fs::remove_dir_all(&dir);
    }
}
