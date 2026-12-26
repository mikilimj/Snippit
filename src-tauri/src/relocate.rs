//! Journaled folder moves. A retained staging file proves ownership of any
//! newly published destination across process restarts.

use crate::library;
use crate::reversible_trim::{
    self, available_bytes, check_free_bytes, fingerprint, require_hard_links, sync_directory,
    StagingDir,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Which move strategy to use — decided by the caller from [`same_volume`].
pub enum Fanout {
    /// Same filesystem: a single atomic OS rename, zero extra space.
    Rename,
    /// Different disks: stream file-by-file (copy → verify → delete source).
    CopyPerFile,
}

/// How a relocation finished.
pub enum Outcome {
    Completed,
    Cancelled,
}

/// Map a source file to its destination, preserving the path relative to the root
/// (subfolder structure is mirrored).
pub fn dest_for(src_file: &Path, src_root: &Path, dest_root: &Path) -> PathBuf {
    match src_file.strip_prefix(src_root) {
        Ok(rel) => dest_root.join(rel),
        Err(_) => dest_root.join(src_file.file_name().unwrap_or_default()),
    }
}

/// Recursively collect every file (not directory) under `root`.
pub fn enumerate_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect(root, &mut out);
    out
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if crate::reversible_trim::is_staged(&p) {
            continue;
        }
        if p.is_dir() {
            collect(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Largest single-file size among `files` — the pre-flight free-space check only
/// needs room for the biggest file in flight, not the whole tree (spec §4.7).
pub fn largest_file_size(files: &[PathBuf]) -> io::Result<u64> {
    files.iter().try_fold(0, |largest, path| {
        Ok(largest.max(path.symlink_metadata()?.len()))
    })
}

/// Whether two paths live on the same filesystem volume (so a rename is atomic).
#[cfg(unix)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fn dev(p: &Path) -> Option<u64> {
        let mut cur = Some(p);
        while let Some(c) = cur {
            if let Ok(m) = fs::metadata(c) {
                return Some(m.dev());
            }
            cur = c.parent();
        }
        None
    }
    matches!((dev(a), dev(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(windows)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(path: *const u16, volume: *mut u16, size: u32) -> i32;
    }
    fn volume(path: &Path) -> Option<String> {
        let path = path.ancestors().find_map(|p| fs::canonicalize(p).ok())?;
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut output = vec![0; 32_768];
        // The input is a NUL-terminated Win32 path and the output is writable.
        if unsafe { GetVolumePathNameW(path.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
            == 0
        {
            return None;
        }
        let length = output.iter().position(|&unit| unit == 0)?;
        Some(String::from_utf16_lossy(&output[..length]).to_lowercase())
    }
    matches!((volume(a), volume(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(not(any(unix, windows)))]
pub fn same_volume(_a: &Path, _b: &Path) -> bool {
    false
}

/// Move files one at a time. A journal entry is durable before publication, and
/// a shared inode with the retained stage proves which job published the file.
pub fn relocate_folder(
    conn: &Connection,
    src_root: &Path,
    dest_root: &Path,
    fanout: Fanout,
    should_cancel: &dyn Fn() -> bool,
    on_progress: &mut dyn FnMut(usize, usize, &Path),
) -> Result<Outcome, String> {
    relocate_with_storage(
        conn,
        src_root,
        dest_root,
        fanout,
        should_cancel,
        on_progress,
        &available_bytes,
        &require_hard_links,
    )
}

fn relocate_with_storage(
    conn: &Connection,
    src_root: &Path,
    dest_root: &Path,
    fanout: Fanout,
    should_cancel: &dyn Fn() -> bool,
    on_progress: &mut dyn FnMut(usize, usize, &Path),
    free_bytes: &dyn Fn(&Path) -> io::Result<u64>,
    check_links: &dyn Fn(&Path, &Path) -> Result<(), String>,
) -> Result<Outcome, String> {
    let source_root = src_root.to_str().ok_or("Unsupported source path.")?;
    let target_root = dest_root.to_str().ok_or("Unsupported destination path.")?;
    validate_move_path(src_root)?;
    validate_move_path(dest_root)?;
    if paths_overlap(src_root, dest_root) {
        return Err("The move folders overlap.".into());
    }
    if let Some(marker) = move_marker(conn, source_root)? {
        if marker.phase == "destination_cleanup" {
            clean_destination_marker(conn, source_root, &marker)?;
        } else if marker.phase == "destination_ready" {
            require_destination(Path::new(&marker.target), &marker.name)?;
        }
    }
    let existing: Option<(String, bool)> = conn
        .query_row(
            "SELECT target_root, complete FROM folder_moves WHERE source_root = ?1",
            [source_root],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some((target, complete)) = &existing {
        if target != target_root {
            if *complete || !reset_unpublished(conn, src_root, Path::new(target))? {
                return Err(format!("Resume the current move to {target} first."));
            }
        } else if *complete {
            let marker = move_marker(conn, source_root)?
                .ok_or("The completed move has no recorded destination identity.")?;
            require_destination(dest_root, &marker.name)?;
            if ensure_source_empty(src_root).is_ok() {
                return Ok(Outcome::Completed);
            }
            conn.execute(
                "UPDATE folder_moves SET complete = 0 WHERE source_root = ?1",
                [source_root],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    if let Some(outcome) = relocate_directory(
        conn,
        src_root,
        dest_root,
        &fanout,
        should_cancel,
        on_progress,
    )? {
        return Ok(outcome);
    }
    for (from, stage, digest) in unpublished_entries(conn, source_root, dest_root)? {
        let target = dest_for(Path::new(&from), src_root, dest_root);
        retire_stale_stage(conn, &from, &target, Path::new(&stage), &digest)?;
    }
    let pending = {
        let mut stmt = conn.prepare(
            "SELECT source, stage, digest, indexed FROM move_files WHERE source_root = ?1 AND target_root = ?2"
        ).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![source_root, target_root], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };

    let mut files = Vec::new();
    if metadata(src_root)?.is_some() {
        strict_collect(src_root, &mut files)?;
    } else if pending.is_empty() && existing.is_none() {
        return Err(format!("Source folder {} is missing.", src_root.display()));
    }
    files.sort_by_key(|file| (!reversible_trim::is_original_file(file), file.clone()));
    let staged_by_path: std::collections::HashMap<&Path, &Path> = pending
        .iter()
        .map(|(from, stage, _, _)| (Path::new(from), Path::new(stage)))
        .collect();
    for file in &files {
        let to = dest_for(file, src_root, dest_root);
        validate_move_path(&to)?;
        if metadata(&to)?.is_some()
            && !staged_by_path
                .get(file.as_path())
                .is_some_and(|stage| same_file::is_same_file(&to, stage).unwrap_or(false))
        {
            return Err(format!("Move destination {} is occupied.", to.display()));
        }
    }
    if should_cancel() {
        return Ok(Outcome::Cancelled);
    }
    files.retain(|file| !staged_by_path.contains_key(file.as_path()));
    if !files.is_empty() {
        fs::create_dir_all(dest_root).map_err(|e| e.to_string())?;
        check_free_bytes(
            dest_root,
            largest_file_size(&files).map_err(|e| e.to_string())?,
            free_bytes,
        )?;
        // A pre-existing subfolder can be a different mount from the root.
        let mut probed = HashSet::new();
        for from in &files {
            let to = dest_for(from, src_root, dest_root);
            let parent = to.parent().ok_or("Destination has no folder.")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            if probed.insert(parent.to_owned()) {
                check_links(parent, parent)?;
            }
            check_free_bytes(
                parent,
                from.symlink_metadata().map_err(|e| e.to_string())?.len(),
                free_bytes,
            )?;
        }
    }
    let marker = prepare_copy_destination(conn, source_root, target_root, dest_root)?;
    let total = pending.len() + files.len();
    let mut done = 0;
    for (from, stage, digest, indexed) in pending {
        require_destination(dest_root, &marker)?;
        if should_cancel() {
            return Ok(Outcome::Cancelled);
        }
        let source = Path::new(&from);
        let to = dest_for(source, src_root, dest_root);
        finish_move(
            conn,
            src_root,
            dest_root,
            source,
            &to,
            Path::new(&stage),
            &digest,
            indexed,
        )?;
        done += 1;
        on_progress(done, total, &to);
    }
    for from in files {
        require_destination(dest_root, &marker)?;
        if should_cancel() {
            return Ok(Outcome::Cancelled);
        }
        let to = dest_for(&from, src_root, dest_root);
        let parent = to.parent().ok_or("Destination has no folder.")?;
        validate_move_path(parent)?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut stage = StagingDir::new(&to).map_err(|e| e.to_string())?;
        let staged_file = stage.output(&to);
        let Some(digest) = prepare_copy(&from, &staged_file, should_cancel)? else {
            return Ok(Outcome::Cancelled);
        };
        if should_cancel() {
            return Ok(Outcome::Cancelled);
        }
        conn.execute(
            "INSERT INTO move_files (source_root, target_root, source, stage, digest) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![source_root, target_root, from.to_str().ok_or("Unsupported source path.")?,
                staged_file.to_str().ok_or("Unsupported staging path.")?, digest],
        ).map_err(|e| e.to_string())?;
        stage.retain();
        require_destination(dest_root, &marker)?;
        finish_move(
            conn,
            src_root,
            dest_root,
            &from,
            &to,
            &staged_file,
            &digest,
            false,
        )?;
        done += 1;
        on_progress(done, total, &to);
    }
    require_destination(dest_root, &marker)?;
    remove_empty_dirs(src_root);
    ensure_source_empty(src_root)?;
    conn.execute(
        "UPDATE folder_moves SET complete = 1 WHERE source_root = ?1",
        [source_root],
    )
    .map_err(|e| e.to_string())?;
    Ok(Outcome::Completed)
}

fn ensure_source_empty(source: &Path) -> Result<(), String> {
    if metadata(source)?.is_some() {
        let mut files = Vec::new();
        let clear_of_stages = strict_collect(source, &mut files)?;
        if !files.is_empty() {
            return Err(
                "Files remain in the old watched folder. Pause the recorder and resume the move."
                    .into(),
            );
        }
        if !clear_of_stages {
            return Err("Files awaiting recovery remain in the old watched folder. Resolve recovery before resuming the move.".into());
        }
    }
    Ok(())
}

const MOVE_MARKER_PREFIX: &str = ".snippit-trim-move-";

struct MoveMarker {
    target: String,
    name: String,
    phase: String,
}

fn new_marker() -> String {
    format!("{MOVE_MARKER_PREFIX}{}", uuid::Uuid::new_v4())
}

fn move_marker(conn: &Connection, source: &str) -> Result<Option<MoveMarker>, String> {
    conn.query_row(
        "SELECT target_root, marker, phase FROM move_markers WHERE source_root = ?1",
        [source],
        |row| {
            Ok(MoveMarker {
                target: row.get(0)?,
                name: row.get(1)?,
                phase: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(|err| err.to_string())
}

fn set_marker_phase(conn: &Connection, source: &str, phase: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE move_markers SET phase = ?2 WHERE source_root = ?1",
        params![source, phase],
    )
    .map(|_| ())
    .map_err(|err| err.to_string())
}

fn owns_marker(root: &Path, marker: &str) -> Result<bool, String> {
    // Older journals used a marker whose contents matched its name.
    let prefix = if marker.starts_with(MOVE_MARKER_PREFIX) {
        MOVE_MARKER_PREFIX
    } else {
        reversible_trim::STAGE_PREFIX
    };
    if marker
        .strip_prefix(prefix)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .is_none()
    {
        return Err("Invalid folder move marker.".into());
    }
    let file = root.join(marker);
    Ok(match metadata(&file)? {
        Some(meta) if meta.is_file() && prefix == MOVE_MARKER_PREFIX => meta.len() == 0,
        Some(meta) if meta.is_file() && meta.len() == marker.len() as u64 => {
            fs::read(file).map_err(|err| err.to_string())? == marker.as_bytes()
        }
        _ => false,
    })
}

fn initialize_marker(root: &Path, marker: &str) -> Result<(), String> {
    if !owns_marker(root, marker)? {
        // The journaled UUID filename is the identity. An empty file needs no
        // subsequent content write to become valid.
        fs::File::create_new(root.join(marker))
            .and_then(|file| file.sync_all())
            .map_err(|err| err.to_string())?;
    }
    sync_directory(root).map_err(|err| err.to_string())
}

fn require_destination(dest: &Path, marker: &str) -> Result<(), String> {
    validate_move_path(dest)?;
    if owns_marker(dest, marker)? {
        Ok(())
    } else {
        Err(format!(
            "The move destination {} is unavailable or has changed. Reconnect it to resume.",
            dest.display()
        ))
    }
}

fn remove_marker(root: &Path, marker: &str) -> Result<(), String> {
    validate_move_path(root)?;
    if owns_marker(root, marker)? {
        fs::remove_file(root.join(marker)).map_err(|err| err.to_string())?;
    } else if metadata(&root.join(marker))?.is_some() {
        return Err(format!(
            "The folder move marker in {} was replaced.",
            root.display()
        ));
    }
    if root.is_dir() {
        sync_directory(root).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn clean_destination_marker(
    conn: &Connection,
    source: &str,
    marker: &MoveMarker,
) -> Result<(), String> {
    let target = Path::new(&marker.target);
    if metadata(target)?.is_none() {
        return Err(format!(
            "The move destination {} is unavailable for cleanup.",
            target.display()
        ));
    }
    remove_marker(target, &marker.name)?;
    conn.execute(
        "DELETE FROM move_markers WHERE source_root = ?1 AND phase = 'destination_cleanup'",
        [source],
    )
    .map(|_| ())
    .map_err(|err| err.to_string())
}

fn prepare_copy_destination(
    conn: &Connection,
    source: &str,
    target: &str,
    dest: &Path,
) -> Result<String, String> {
    let (marker, pending) = match move_marker(conn, source)? {
        Some(entry) if entry.target == target && entry.phase == "destination_ready" => {
            (entry.name, false)
        }
        Some(entry) if entry.target == target && entry.phase == "destination_pending" => {
            (entry.name, true)
        }
        Some(_) => return Err("The existing move must be recovered first.".into()),
        None => {
            let has_relinks: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM move_relinks WHERE source_root = ?1)",
                    [source],
                    |row| row.get(0),
                )
                .map_err(|err| err.to_string())?;
            if has_relinks {
                return Err("The interrupted move has no recorded destination identity.".into());
            }
            let marker = new_marker();
            let tx = conn
                .unchecked_transaction()
                .map_err(|err| err.to_string())?;
            tx.execute(
                "INSERT OR IGNORE INTO folder_moves (source_root, target_root) VALUES (?1, ?2)",
                params![source, target],
            )
            .map_err(|err| err.to_string())?;
            tx.execute(
                "INSERT INTO move_markers VALUES (?1, ?2, ?3, 'destination_pending')",
                params![source, target, marker],
            )
            .map_err(|err| err.to_string())?;
            tx.commit().map_err(|err| err.to_string())?;
            (marker, true)
        }
    };
    if pending {
        fs::create_dir_all(dest).map_err(|err| err.to_string())?;
        sync_directory(dest.parent().ok_or("Destination has no parent.")?)
            .map_err(|err| err.to_string())?;
        initialize_marker(dest, &marker)?;
        set_marker_phase(conn, source, "destination_ready")?;
    }
    require_destination(dest, &marker)?;
    Ok(marker)
}

fn relocate_directory(
    conn: &Connection,
    source: &Path,
    dest: &Path,
    fanout: &Fanout,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize, &Path),
) -> Result<Option<Outcome>, String> {
    let source_key = source.to_str().ok_or("Unsupported source path.")?;
    let target_key = dest.to_str().ok_or("Unsupported destination path.")?;
    let pending: Option<(String, String, String)> = conn
        .query_row(
            "SELECT target_root, marker, files FROM move_directories WHERE source_root = ?1",
            [source_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let (marker, mut files): (String, Vec<PathBuf>) = match pending {
        Some((target, marker, files)) if target == target_key => (
            marker,
            serde_json::from_str(&files).map_err(|e| e.to_string())?,
        ),
        Some((target, _, _)) => {
            return Err(format!("Resume the active directory move to {target}."))
        }
        None if matches!(fanout, Fanout::Rename)
            && directory_available(dest)?
            && !partial_copy_exists(conn, source_key)?
            && metadata(source)?.is_some() =>
        {
            if cancelled() {
                return Ok(Some(Outcome::Cancelled));
            }
            let mut files = Vec::new();
            if !strict_collect(source, &mut files)? {
                return Ok(None);
            }
            for file in &files {
                let to = dest_for(file, source, dest);
                if library::clip_id_by_path(conn, &to.to_string_lossy())?.is_some() {
                    return Err(format!("The library already indexes {}.", to.display()));
                }
            }
            let marker = new_marker();
            let journal = serde_json::to_string(&files).map_err(|e| e.to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO move_directories VALUES (?1, ?2, ?3, ?4)",
                params![source_key, target_key, marker, journal],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO move_markers VALUES (?1, ?2, ?3, 'source_pending')",
                params![source_key, target_key, marker],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            (marker, files)
        }
        None => return Ok(None),
    };
    let phase = move_marker(conn, source_key)?.map(|entry| entry.phase);
    if phase.as_deref() == Some("source_cleanup") {
        retire_directory_attempt(conn, source, &marker)?;
        return Ok(None);
    }
    if phase.as_deref() == Some("source_pending") && !owns_marker(dest, &marker)? {
        if cancelled() {
            return Ok(Some(Outcome::Cancelled));
        }
        initialize_marker(source, &marker)?;
        set_marker_phase(conn, source_key, "source_ready")?;
    }
    if !owns_marker(dest, &marker)? && owns_marker(source, &marker)? {
        if cancelled() {
            return Ok(Some(Outcome::Cancelled));
        }
        files.clear();
        if !strict_collect_except(source, &mut files, Some(&source.join(&marker)))? {
            return Err("Files awaiting recovery remain in the watched folder.".into());
        }
        for file in &files {
            let to = dest_for(file, source, dest);
            if library::clip_id_by_path(conn, &to.to_string_lossy())?.is_some() {
                return Err(format!("The library already indexes {}.", to.display()));
            }
        }
        let journal = serde_json::to_string(&files).map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE move_directories SET files = ?2 WHERE source_root = ?1",
            params![source_key, journal],
        )
        .map_err(|e| e.to_string())?;
        let parent = dest.parent().ok_or("Destination has no folder.")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        // The native folder picker returns an existing directory. Remove only
        // an empty placeholder; a recorder creating a file makes this fail safely.
        if metadata(dest)?.is_some() {
            match fs::remove_dir(dest) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
                    retire_directory_attempt(conn, source, &marker)?;
                    return Ok(None);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("Could not prepare the folder for rename: {err}")),
            }
        }
        if let Err(err) = reversible_trim::rename_no_replace(source, dest) {
            if can_fall_back_to_copy(&err) {
                retire_directory_attempt(conn, source, &marker)?;
                return Ok(None);
            }
            return Err(format!("Could not rename the folder: {err}"));
        }
    }
    require_destination(dest, &marker)?;
    sync_directory(dest.parent().ok_or("Destination has no parent.")?)
        .map_err(|err| err.to_string())?;
    if let Some(parent) = source.parent().filter(|parent| parent.is_dir()) {
        sync_directory(parent).map_err(|err| err.to_string())?;
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    for old in &files {
        let new = dest_for(old, source, dest);
        let old = old.to_string_lossy();
        let new = new.to_string_lossy();
        record_relink(&tx, source, dest, &old, &new)?;
    }
    let source_state = ensure_source_empty(source);
    tx.execute(
        "INSERT INTO folder_moves VALUES (?1, ?2, ?3)
        ON CONFLICT(source_root) DO UPDATE SET complete = excluded.complete",
        params![source_key, target_key, source_state.is_ok()],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO move_markers VALUES (?1, ?2, ?3, 'destination_ready')
         ON CONFLICT(source_root) DO UPDATE SET phase = 'destination_ready'",
        params![source_key, target_key, marker],
    )
    .map_err(|err| err.to_string())?;
    tx.execute(
        "DELETE FROM move_directories WHERE source_root = ?1",
        [source_key],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    let total = files.len();
    for (i, path) in files.into_iter().enumerate() {
        progress(i + 1, total, &dest_for(&path, source, dest));
    }
    source_state?;
    Ok(Some(Outcome::Completed))
}

fn directory_available(path: &Path) -> Result<bool, String> {
    match metadata(path)? {
        None => Ok(true),
        Some(meta) if meta.is_dir() => {
            let mut entries = fs::read_dir(path).map_err(|e| e.to_string())?;
            Ok(entries.next().is_none())
        }
        Some(_) => Ok(false),
    }
}

fn retire_directory_attempt(conn: &Connection, source: &Path, marker: &str) -> Result<(), String> {
    let source_key = source.to_str().ok_or("Unsupported source path.")?;
    // Record cleanup before removing the source marker, including old journals.
    conn.execute(
        "INSERT INTO move_markers
         SELECT source_root, target_root, marker, 'source_cleanup'
         FROM move_directories WHERE source_root = ?1
         ON CONFLICT(source_root) DO UPDATE SET phase = 'source_cleanup'",
        [source_key],
    )
    .map_err(|err| err.to_string())?;
    remove_marker(source, marker)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|err| err.to_string())?;
    tx.execute(
        "DELETE FROM move_directories WHERE source_root = ?1",
        [source_key],
    )
    .map_err(|err| err.to_string())?;
    tx.execute(
        "DELETE FROM move_markers WHERE source_root = ?1",
        [source_key],
    )
    .map_err(|err| err.to_string())?;
    tx.commit().map_err(|err| err.to_string())
}

fn can_fall_back_to_copy(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported | io::ErrorKind::AlreadyExists
    ) {
        return true;
    }
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    if matches!(
        err.raw_os_error(),
        Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL)
    ) {
        return true;
    }
    false
}

fn partial_copy_exists(conn: &Connection, source_root: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM move_files WHERE source_root = ?1
                       UNION ALL SELECT 1 FROM move_relinks WHERE source_root = ?1)",
        [source_root],
        |row| row.get(0),
    )
    .map_err(|err| err.to_string())
}

fn reset_unpublished(conn: &Connection, source: &Path, target: &Path) -> Result<bool, String> {
    let source_key = source.to_str().ok_or("Unsupported source path.")?;
    validate_move_path(target)?;
    let mut existing_targets = Vec::new();
    if metadata(target)?.is_some() {
        strict_collect(target, &mut existing_targets)?;
    }
    if !existing_targets.is_empty()
        || library::list_clips(conn)?
            .iter()
            .any(|clip| Path::new(&clip.path).starts_with(target))
        || conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM move_relinks WHERE source_root = ?1)",
                [source_key],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    let entries = unpublished_entries(conn, source_key, target)?;
    for (from, stage, digest) in &entries {
        let destination = dest_for(Path::new(from), source, target);
        if !isolated_move_stage(
            conn,
            Path::new(from),
            &destination,
            Path::new(stage),
            digest,
        )? {
            return Ok(false);
        }
    }
    let has_indexed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM move_files WHERE source_root = ?1 AND indexed = 1)",
            [source_key],
            |r| r.get(0),
        )
        .map_err(|err| err.to_string())?;
    if has_indexed {
        return Ok(false);
    }
    for (from, stage, _) in entries {
        discard_move_stage(conn, &from, Path::new(&stage))?;
    }
    let marker = move_marker(conn, source_key)?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM folder_moves WHERE source_root = ?1",
        [source_key],
    )
    .map_err(|e| e.to_string())?;
    if marker.is_some() {
        set_marker_phase(&tx, source_key, "destination_cleanup")?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if let Some(marker) = marker {
        clean_destination_marker(conn, source_key, &marker)?;
    }
    Ok(true)
}

type UnpublishedMove = (String, String, String);

fn unpublished_entries(
    conn: &Connection,
    root: &str,
    target: &Path,
) -> Result<Vec<UnpublishedMove>, String> {
    let mut statement = conn.prepare(
        "SELECT source, stage, digest FROM move_files WHERE source_root = ?1 AND target_root = ?2 AND indexed = 0",
    ).map_err(|err| err.to_string())?;
    let rows = statement
        .query_map(params![root, target.to_string_lossy()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|err| err.to_string())?;
    rows.collect::<Result<_, _>>()
        .map_err(|err| err.to_string())
}

fn isolated_move_stage(
    conn: &Connection,
    source: &Path,
    target: &Path,
    stage: &Path,
    digest: &str,
) -> Result<bool, String> {
    validate_move_path(source)?;
    validate_move_path(target)?;
    validate_move_path(stage)?;
    let staged_under_target = stage.parent().is_some_and(|parent| {
        parent.parent() == target.parent()
            && parent
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(reversible_trim::STAGE_PREFIX))
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            && stage.file_name() == target.file_name()
    });
    let has_claim: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM move_claims WHERE source = ?1)",
            [source.to_string_lossy().as_ref()],
            |r| r.get(0),
        )
        .map_err(|err| err.to_string())?;
    Ok(staged_under_target
        && !has_claim
        && metadata(source)?.is_some_and(|meta| meta.is_file())
        && metadata(target)?.is_none()
        && library::clip_id_by_path(conn, &target.to_string_lossy())?.is_none()
        && match fingerprint(stage) {
            Ok(hash) => hash == digest,
            // An interruption after removing a verified stage can leave only its journal.
            Err(err) => err.kind() == io::ErrorKind::NotFound,
        })
}

fn discard_move_stage(conn: &Connection, source: &str, stage: &Path) -> Result<(), String> {
    let parent = stage.parent().ok_or("The move stage has no parent.")?;
    match fs::remove_file(stage) {
        Ok(()) => sync_directory(parent).map_err(|err| err.to_string())?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.to_string()),
    }
    match fs::remove_dir(parent) {
        Ok(()) => sync_directory(parent.parent().unwrap()).map_err(|err| err.to_string())?,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(err) => return Err(err.to_string()),
    }
    clear_move(conn, source)
}

fn retire_stale_stage(
    conn: &Connection,
    source: &str,
    target: &Path,
    stage: &Path,
    digest: &str,
) -> Result<bool, String> {
    let source_path = Path::new(source);
    let stale =
        metadata(stage)?.is_none() || fingerprint(source_path).is_ok_and(|hash| hash != digest);
    if stale && isolated_move_stage(conn, source_path, target, stage, digest)? {
        discard_move_stage(conn, source, stage)?;
        return Ok(true);
    }
    Ok(false)
}

fn paths_overlap(source: &Path, target: &Path) -> bool {
    fn contains(root: &Path, child: &Path) -> bool {
        child.starts_with(root)
            || child
                .ancestors()
                .any(|ancestor| same_file::is_same_file(root, ancestor).unwrap_or(false))
    }
    contains(source, target) || contains(target, source)
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("Cannot move through a link: {}", path.display()))
        }
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("Cannot inspect {}: {err}", path.display())),
    }
}

/// Validate every component before creating a path, including vacant children.
fn validate_move_path(path: &Path) -> Result<(), String> {
    if path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(format!(
            "Use an absolute folder path without parent components: {}",
            path.display()
        ));
    }
    for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        if let Some(meta) = metadata(ancestor)? {
            if ancestor != path && !meta.is_dir() {
                return Err(format!("Expected a folder at {}.", ancestor.display()));
            }
        }
    }
    if path.is_absolute() {
        Ok(())
    } else {
        Err("Move paths must be absolute.".into())
    }
}

fn strict_collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<bool, String> {
    strict_collect_except(dir, files, None)
}

fn strict_collect_except(
    dir: &Path,
    files: &mut Vec<PathBuf>,
    ignored: Option<&Path>,
) -> Result<bool, String> {
    let mut no_staging = true;
    for entry in fs::read_dir(dir).map_err(|e| format!("Cannot read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if Some(path.as_path()) == ignored {
            continue;
        }
        if reversible_trim::is_staged(&path) {
            no_staging = false;
            continue;
        }
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            no_staging &= strict_collect_except(&path, files, ignored)?;
        } else if kind.is_file() {
            files.push(path);
        } else {
            return Err(format!(
                "Cannot move a link or special file: {}",
                path.display()
            ));
        }
    }
    Ok(no_staging)
}

fn prepare_copy(
    source: &Path,
    stage: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<String>, String> {
    let copy = || -> io::Result<Option<String>> {
        let before = source.symlink_metadata()?;
        if !before.is_file() {
            return Err(io::Error::other("Source is no longer a regular file."));
        }
        let mut src = fs::File::open(source)?;
        let mut staged = fs::File::create_new(stage)?;
        let mut buffer = vec![0; 128 * 1024];
        loop {
            if cancelled() {
                return Ok(None);
            }
            let count = src.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            staged.write_all(&buffer[..count])?;
        }
        staged.set_permissions(before.permissions())?;
        staged.sync_all()?;
        let digest = fingerprint(stage)?;
        if fingerprint(source)? != digest {
            return Err(io::Error::other("The source changed during the copy."));
        }
        reversible_trim::check_unchanged(source, &before)?;
        #[cfg(unix)]
        fs::File::open(stage.parent().unwrap())?.sync_all()?;
        Ok(Some(digest))
    };
    copy().map_err(|e| format!("Could not copy {}: {e}", source.display()))
}

fn record_relink(
    conn: &Connection,
    source_root: &Path,
    target_root: &Path,
    source: &str,
    target: &str,
) -> Result<(), String> {
    library::relink_clip_path(conn, source, target)?;
    reversible_trim::relink_backup(conn, source, target)?;
    remember_relink(conn, source_root, target_root, source, target)
}

fn remember_relink(
    conn: &Connection,
    source_root: &Path,
    target_root: &Path,
    source: &str,
    target: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT OR IGNORE INTO move_relinks VALUES (?1, ?2, ?3, ?4)",
        params![
            source_root.to_string_lossy(),
            target_root.to_string_lossy(),
            source,
            target
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn finish_move(
    conn: &Connection,
    source_root: &Path,
    target_root: &Path,
    source: &Path,
    dest: &Path,
    stage: &Path,
    digest: &str,
    indexed: bool,
) -> Result<(), String> {
    validate_move_path(dest)?;
    validate_move_path(source)?;
    validate_move_path(stage)?;
    let source_key = source.to_str().ok_or("Unsupported source path.")?;
    let target_key = dest.to_str().ok_or("Unsupported destination path.")?;
    let claim: Option<(String, bool)> = conn
        .query_row(
            "SELECT claim, verified FROM move_claims WHERE source = ?1",
            [source_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if fingerprint(stage).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && indexed
        && claim.as_ref().is_none_or(|(claim, verified)| {
            *verified && metadata(Path::new(claim)).is_ok_and(|m| m.is_none())
        })
        && fingerprint(dest).is_ok_and(|hash| hash == digest)
    {
        if claim.is_none() && metadata(source)?.is_some() {
            return Err(format!(
                "The legacy move of {} needs manual recovery.",
                source.display()
            ));
        }
        remember_relink(conn, source_root, target_root, source_key, target_key)?;
        return clear_move(conn, source_key);
    }
    if fingerprint(stage).map_err(|e| e.to_string())? != digest {
        return Err(format!("The staged copy changed: {}.", stage.display()));
    }
    if !indexed {
        if fingerprint(source).map_err(|e| e.to_string())? != digest {
            return Err(format!(
                "The source changed. Kept both files for {}.",
                source.display()
            ));
        }
        if metadata(dest)?.is_none() {
            fs::hard_link(stage, dest)
                .map_err(|e| format!("Could not publish {}: {e}", dest.display()))?;
            sync_directory(dest.parent().unwrap()).map_err(|e| e.to_string())?;
        }
    }
    if !same_file::is_same_file(stage, dest).unwrap_or(false) {
        return Err(format!(
            "Move destination {} does not belong to this operation.",
            dest.display()
        ));
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    if !indexed {
        if library::clip_id_by_path(&tx, target_key)?.is_some() {
            return Err(format!("The library already indexes {target_key}."));
        }
        tx.execute(
            "UPDATE move_files SET indexed = 1 WHERE source = ?1",
            [source_key],
        )
        .map_err(|e| e.to_string())?;
        record_relink(&tx, source_root, target_root, source_key, target_key)?;
    } else {
        remember_relink(&tx, source_root, target_root, source_key, target_key)?;
    }
    tx.commit().map_err(|e| e.to_string())?;

    settle_source(
        conn,
        source,
        source_key,
        dest,
        stage,
        digest,
        claim
            .as_ref()
            .map(|(claim, verified)| (Path::new(claim), *verified)),
    )?;
    if !same_file::is_same_file(stage, dest).unwrap_or(false) {
        return Err(format!(
            "The move destination changed. The verified recording remains at {}.",
            stage.display()
        ));
    }
    fs::remove_file(stage).map_err(|e| e.to_string())?;
    sync_directory(stage.parent().unwrap()).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir(stage.parent().unwrap());
    clear_move(conn, source_key)
}

/// Claim the source name atomically, then inspect the claimed file. A recorder
/// can replace the source between the last check and the rename.
fn settle_source(
    conn: &Connection,
    source: &Path,
    source_key: &str,
    dest: &Path,
    stage: &Path,
    digest: &str,
    existing_claim: Option<(&Path, bool)>,
) -> Result<(), String> {
    let owned_claim;
    let (claim, verified) = match existing_claim {
        Some(claim) => claim,
        None if metadata(source)?.is_none() => return Ok(()),
        None => {
            let mut dir = StagingDir::new(source).map_err(|e| e.to_string())?;
            owned_claim = dir.output(source);
            sync_directory(source.parent().unwrap()).map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO move_claims (source, claim) VALUES (?1, ?2)",
                params![source_key, owned_claim.to_string_lossy()],
            )
            .map_err(|e| e.to_string())?;
            // If interrupted before the rename, recovery checks the vacated name.
            dir.retain();
            (owned_claim.as_path(), false)
        }
    };
    if !verified && metadata(claim)?.is_none() && metadata(source)?.is_some() {
        if fingerprint(source).map_err(|e| e.to_string())? != digest {
            return Err(format!(
                "The source changed. Kept both files for {}.",
                source.display()
            ));
        }
        reversible_trim::rename_no_replace(source, claim).map_err(|e| e.to_string())?;
    }

    // A verified, empty claim means only cleanup remains. A new file at the
    // original name remains in the watched folder.
    if metadata(claim)?.is_some() {
        let parent = source.parent().unwrap();
        sync_directory(parent).map_err(|e| e.to_string())?;
        sync_directory(claim.parent().unwrap()).map_err(|e| e.to_string())?;
        if !fingerprint(claim).is_ok_and(|hash| hash == digest)
            || !same_file::is_same_file(dest, stage).unwrap_or(false)
            || !fingerprint(dest).is_ok_and(|hash| hash == digest)
        {
            reversible_trim::rename_no_replace(claim, source)
                .map_err(|e| format!("The file changed and remains at {}: {e}", claim.display()))?;
            sync_directory(parent).map_err(|e| e.to_string())?;
            sync_directory(claim.parent().unwrap()).map_err(|e| e.to_string())?;
            return Err(format!(
                "The move of {} changed during cleanup.",
                source.display()
            ));
        }
        conn.execute(
            "UPDATE move_claims SET verified = 1 WHERE source = ?1",
            [source_key],
        )
        .map_err(|e| e.to_string())?;
        fs::remove_file(claim).map_err(|e| e.to_string())?;
        sync_directory(claim.parent().unwrap()).map_err(|e| e.to_string())?;
    } else if !verified {
        conn.execute(
            "UPDATE move_claims SET verified = 1 WHERE source = ?1",
            [source_key],
        )
        .map_err(|e| e.to_string())?;
    }
    let _ = fs::remove_dir(claim.parent().unwrap());
    Ok(())
}

pub(crate) fn recover_moves(conn: &Connection) -> Result<(), String> {
    let moves =
        {
            let mut stmt = conn.prepare(
            "SELECT source_root, target_root, source, stage, digest, indexed FROM move_files"
        ).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, bool>(5)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
    let mut warnings = Vec::new();
    for (from, to, source, stage, digest, indexed) in moves {
        let result = (|| {
            let from_root = Path::new(&from);
            let to_root = Path::new(&to);
            if let Some(marker) = move_marker(conn, &from)? {
                require_destination(to_root, &marker.name)?;
            }
            let target = dest_for(Path::new(&source), from_root, to_root);
            let stage = Path::new(&stage);
            if !indexed && retire_stale_stage(conn, &source, &target, stage, &digest)? {
                return Ok(());
            }
            finish_move(
                conn,
                from_root,
                to_root,
                Path::new(&source),
                &target,
                stage,
                &digest,
                indexed,
            )
        })();
        if let Err(err) = result {
            warnings.push(err);
        }
    }
    {
        let mut stmt = conn
            .prepare("SELECT source_root, target_root, marker FROM move_directories")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        for (from, to, marker) in rows {
            let recovery = (|| {
                let phase = move_marker(conn, &from)?.map(|entry| entry.phase);
                if phase.as_deref() == Some("source_cleanup") {
                    return retire_directory_attempt(conn, Path::new(&from), &marker);
                }
                if owns_marker(Path::new(&to), &marker)? {
                    relocate_directory(
                        conn,
                        Path::new(&from),
                        Path::new(&to),
                        &Fanout::Rename,
                        &|| false,
                        &mut |_, _, _| {},
                    )?;
                } else if phase.as_deref() == Some("source_ready")
                    && !owns_marker(Path::new(&from), &marker)?
                {
                    return Err(format!(
                        "The directory move from {from} to {to} is unavailable."
                    ));
                }
                Ok(())
            })();
            if let Err(err) = recovery {
                warnings.push(err);
            }
        }
    }
    let cleanup = conn
        .prepare("SELECT source_root FROM move_markers WHERE phase = 'destination_cleanup'")
        .and_then(|mut statement| {
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()
        })
        .map_err(|err| err.to_string())?;
    for source in cleanup {
        if let Some(marker) = move_marker(conn, &source)? {
            if let Err(err) = clean_destination_marker(conn, &source, &marker) {
                warnings.push(err);
            }
        }
    }
    if warnings.is_empty() {
        Ok(())
    } else {
        Err(warnings.join("\n"))
    }
}

pub(crate) fn completed_destination(
    conn: &Connection,
    source: &str,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT target_root FROM folder_moves WHERE source_root = ?1 AND complete = 1",
        [source],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn moved_paths(
    conn: &Connection,
    source: &str,
    target: &str,
) -> Result<Vec<(String, String)>, String> {
    let mut statement = conn.prepare(
        "SELECT source, target FROM move_relinks WHERE source_root = ?1 AND target_root = ?2
         UNION SELECT source, NULL FROM move_files WHERE source_root = ?1 AND target_root = ?2 AND indexed = 1
         ORDER BY source",
    ).map_err(|err| err.to_string())?;
    let rows = statement
        .query_map(params![source, target], |row| {
            let old: String = row.get(0)?;
            let new = row.get::<_, Option<String>>(1)?.unwrap_or_else(|| {
                dest_for(Path::new(&old), Path::new(source), Path::new(target))
                    .to_string_lossy()
                    .into_owned()
            });
            Ok((old, new))
        })
        .map_err(|err| err.to_string())?;
    let mut paths = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    paths.dedup();
    Ok(paths)
}

/// Both live moves and restart recovery use the same guarded settings update.
pub(crate) fn finalize_move(conn: &Connection, root: &Path, source: &str) -> Result<bool, String> {
    let Some(target) = completed_destination(conn, source)? else {
        return Ok(false);
    };
    let marker = move_marker(conn, source)?
        .filter(|marker| marker.target == target && marker.phase == "destination_ready")
        .ok_or("The completed move has no recorded destination identity.")?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|err| err.to_string())?;
    crate::setup::update_settings(root, |settings| {
        if settings.ingestion_mode != "watch" {
            return Err("The watched folder setting changed during the move.".into());
        }
        require_destination(Path::new(&target), &marker.name)?;
        // A crash after saving settings may leave just the journal to retire.
        if settings.source_folder.as_deref() == Some(&target) {
            return Ok(());
        }
        if settings.source_folder.as_deref() != Some(source) {
            return Err("The watched folder setting changed during the move.".into());
        }
        remove_empty_dirs(Path::new(source));
        ensure_source_empty(Path::new(source))?;
        settings.source_folder = Some(target.clone());
        Ok(())
    })?;
    tx.execute("DELETE FROM move_relinks WHERE source_root = ?1", [source])
        .map_err(|err| err.to_string())?;
    tx.execute("DELETE FROM folder_moves WHERE source_root = ?1", [source])
        .map_err(|err| err.to_string())?;
    set_marker_phase(&tx, source, "destination_cleanup")?;
    tx.commit().map_err(|err| err.to_string())?;
    // The settings and move history are already committed. Startup can retry
    // removing the private marker if its destination was disconnected here.
    let _ = clean_destination_marker(conn, source, &marker);
    Ok(true)
}

pub(crate) fn recover_settings(conn: &Connection, root: &Path) -> Result<(), String> {
    let mut statement = conn
        .prepare("SELECT source_root FROM folder_moves WHERE complete = 1")
        .map_err(|err| err.to_string())?;
    let sources = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| err.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    let mut warnings = Vec::new();
    for source in sources {
        if let Err(err) = finalize_move(conn, root, &source) {
            warnings.push(format!(
                "Could not finish moving the watch from {source}: {err}"
            ));
        }
    }
    if warnings.is_empty() {
        Ok(())
    } else {
        Err(warnings.join("\n"))
    }
}

fn clear_move(conn: &Connection, source: &str) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM move_claims WHERE source = ?1", [source])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM move_files WHERE source = ?1", [source])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

/// Best-effort removal of the now-empty source tree after a per-file move.
fn remove_empty_dirs(root: &Path) {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && !reversible_trim::is_staged(&p)
            {
                remove_empty_dirs(&p);
            }
        }
    }
    let _ = fs::remove_dir(root);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library;
    use crate::probe::ClipMeta;

    fn temp_subdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "snippit_relocate_{name}_{}_{}",
            std::process::id(),
            name.len()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(dir).unwrap()
    }

    fn meta() -> ClipMeta {
        ClipMeta {
            duration_secs: 1.0,
            width: 2,
            height: 2,
            container: "mp4".into(),
            video_codec: "h264".into(),
            audio_tracks: vec![],
            captured_at: None,
            file_mtime: None,
        }
    }

    #[test]
    fn dest_for_mirrors_subfolder_structure() {
        let src_root = Path::new("/old/root");
        let dest_root = Path::new("/new/place");
        assert_eq!(
            dest_for(Path::new("/old/root/sub/a.mp4"), src_root, dest_root),
            PathBuf::from("/new/place/sub/a.mp4")
        );
    }

    #[test]
    fn recovery_finishes_an_owned_publication_after_reopening_the_index() {
        let base = temp_subdir("journal");
        let from = base.join("from");
        let to = base.join("to");
        fs::create_dir(&from).unwrap();
        fs::create_dir(&to).unwrap();
        let source = from.join("a.mp4");
        let target = to.join("a.mp4");
        fs::write(&source, b"owned").unwrap();
        let mut stage = StagingDir::new(&target).unwrap();
        let staged = stage.output(&target);
        let digest = prepare_copy(&source, &staged, &|| false).unwrap().unwrap();
        let db = base.join("library.db");
        let conn = library::open_db(&db).unwrap();
        let row = library::upsert_clip(&conn, source.to_str().unwrap(), &meta(), None).unwrap();
        conn.execute("INSERT INTO move_files (source_root, target_root, source, stage, digest) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![from.to_str().unwrap(), to.to_str().unwrap(), source.to_str().unwrap(), staged.to_str().unwrap(), digest],
        ).unwrap();
        stage.retain();
        fs::hard_link(&staged, &target).unwrap();
        drop(stage);
        drop(conn);

        let conn = library::open_db(&db).unwrap();
        recover_moves(&conn).unwrap();
        recover_moves(&conn).unwrap();
        assert!(!source.exists());
        assert!(!staged.exists());
        assert_eq!(fs::read(&target).unwrap(), b"owned");
        assert_eq!(
            library::clip_id_by_path(&conn, target.to_str().unwrap()).unwrap(),
            Some(row.id)
        );
        drop(conn);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn move_rejects_occupied_destinations_before_removing_any_file() {
        let base = temp_subdir("occupied");
        let source = base.join("source");
        let dest = base.join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("a.mp4"), b"keep A").unwrap();
        fs::write(source.join("b.mp4"), b"keep B").unwrap();
        fs::write(dest.join("b.mp4"), b"other!").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        library::init_db(&conn).unwrap();
        let result = relocate_folder(
            &conn,
            &source,
            &dest,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| {},
        );
        let a = fs::read(source.join("a.mp4"));
        let b = fs::read(source.join("b.mp4"));
        let foreign = fs::read(dest.join("b.mp4"));
        fs::remove_dir_all(&base).unwrap();
        assert!(result.is_err());
        assert_eq!(a.unwrap(), b"keep A");
        assert_eq!(b.unwrap(), b"keep B");
        assert_eq!(foreign.unwrap(), b"other!");
    }

    #[test]
    fn largest_file_size_picks_the_biggest() {
        let dir = temp_subdir("largest");
        let a = dir.join("a");
        let b = dir.join("b");
        fs::write(&a, b"12").unwrap();
        fs::write(&b, b"12345").unwrap();
        assert_eq!(largest_file_size(&[a, b]).unwrap(), 5);
    }

    #[test]
    fn cross_volume_move_relocates_files_and_updates_index() {
        let src_root = temp_subdir("xvol_src");
        let dest_root = temp_subdir("xvol_dest_parent").join("moved");
        fs::create_dir_all(src_root.join("sub")).unwrap();
        let a = src_root.join("a.mp4");
        let b = src_root.join("sub/b.mp4");
        fs::write(&a, b"aaa").unwrap();
        fs::write(&b, b"bbbb").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        library::init_db(&conn).unwrap();
        library::upsert_clip(&conn, a.to_str().unwrap(), &meta(), None).unwrap();
        library::upsert_clip(&conn, b.to_str().unwrap(), &meta(), None).unwrap();

        let mut seen: Vec<usize> = Vec::new();
        let outcome = relocate_folder(
            &conn,
            &src_root,
            &dest_root,
            Fanout::CopyPerFile,
            &|| false,
            &mut |done, _total, _cur| seen.push(done),
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Completed));

        // Files moved, sources gone, empty source tree cleaned up.
        assert!(dest_root.join("a.mp4").exists());
        assert!(dest_root.join("sub/b.mp4").exists());
        assert!(!a.exists());
        assert!(!src_root.exists());
        assert_eq!(seen, vec![1, 2]); // progress reported per file

        // Index now points at the new locations.
        let paths: Vec<String> = library::list_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert!(paths.contains(&dest_root.join("a.mp4").to_string_lossy().to_string()));
        assert!(paths.contains(&dest_root.join("sub/b.mp4").to_string_lossy().to_string()));
    }

    #[test]
    fn move_never_relinks_an_unjournaled_foreign_file() {
        let src_root = temp_subdir("resume_src");
        let dest_root = temp_subdir("resume_dest_parent").join("moved");
        let a = src_root.join("a.mp4");
        let b = src_root.join("b.mp4");
        fs::write(&a, b"aaa").unwrap();
        fs::write(&b, b"bbbb").unwrap();
        // Simulate a prior interrupted run: 'a' was already copied AND its source
        // removed, but the index wasn't updated yet.
        fs::create_dir_all(&dest_root).unwrap();
        fs::write(dest_root.join("a.mp4"), b"aaa").unwrap();
        fs::remove_file(&a).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        library::init_db(&conn).unwrap();
        library::upsert_clip(&conn, a.to_str().unwrap(), &meta(), None).unwrap();
        library::upsert_clip(&conn, b.to_str().unwrap(), &meta(), None).unwrap();

        relocate_folder(
            &conn,
            &src_root,
            &dest_root,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_d, _t, _c| {},
        )
        .unwrap();

        // Only b moves. Existing destination bytes are not proof that a moved.
        assert!(dest_root.join("b.mp4").exists());
        assert!(!b.exists());
        let paths: Vec<String> = library::list_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert!(paths.contains(&a.to_string_lossy().to_string()));
        assert!(paths.contains(&dest_root.join("b.mp4").to_string_lossy().to_string()));
    }

    #[test]
    fn cancel_stops_the_cross_volume_move_partway() {
        let src_root = temp_subdir("cancel_src");
        let dest_root = temp_subdir("cancel_dest_parent").join("moved");
        fs::write(src_root.join("a.mp4"), b"aaa").unwrap();
        fs::write(src_root.join("b.mp4"), b"bbb").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        library::init_db(&conn).unwrap();

        // Cancel before any file is processed.
        let outcome = relocate_folder(
            &conn,
            &src_root,
            &dest_root,
            Fanout::CopyPerFile,
            &|| true,
            &mut |_d, _t, _c| {},
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::Cancelled));
        // Nothing moved — sources untouched.
        assert!(src_root.join("a.mp4").exists());
    }

    #[test]
    fn late_files_keep_the_watch_at_the_source_until_resume() {
        let root = temp_subdir("late_files");
        let from = root.join("from");
        let to = root.join("to");
        fs::create_dir(&from).unwrap();
        let first = from.join("a.mp4");
        let late = from.join("late.mp4");
        fs::write(&first, b"recording a").unwrap();
        let db = root.join("library.db");
        let conn = library::open_db(&db).unwrap();
        let row = library::upsert_clip(&conn, first.to_str().unwrap(), &meta(), None).unwrap();
        let from_key = from.to_str().unwrap();
        let to_key = to.to_str().unwrap();
        let mut settings = crate::setup::SetupSettings::defaults();
        settings.ingestion_mode = "watch".into();
        settings.source_folder = Some(from_key.into());
        crate::setup::write_settings(&root, &settings).unwrap();

        let result = relocate_folder(
            &conn,
            &from,
            &to,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| fs::write(&late, b"late recording").unwrap(),
        );
        assert!(result.err().unwrap().contains("Pause the recorder"));
        assert!(!finalize_move(&conn, &root, from_key).unwrap());
        assert_eq!(
            crate::setup::read_settings_or_default(&root)
                .source_folder
                .as_deref(),
            Some(from_key)
        );
        let target = to.join("a.mp4");
        assert_eq!(
            library::clip_id_by_path(&conn, target.to_str().unwrap()).unwrap(),
            Some(row.id)
        );
        assert_eq!(moved_paths(&conn, from_key, to_key).unwrap().len(), 1);
        assert!(late.exists());
        drop(conn);

        let conn = library::open_db(&db).unwrap();
        assert!(matches!(
            relocate_folder(
                &conn,
                &from,
                &to,
                Fanout::CopyPerFile,
                &|| false,
                &mut |_, _, _| {},
            )
            .unwrap(),
            Outcome::Completed
        ));
        assert_eq!(moved_paths(&conn, from_key, to_key).unwrap().len(), 2);
        assert!(finalize_move(&conn, &root, from_key).unwrap());
        assert_eq!(
            crate::setup::read_settings_or_default(&root)
                .source_folder
                .as_deref(),
            Some(to_key)
        );
        assert_eq!(fs::read(to.join("late.mp4")).unwrap(), b"late recording");
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_preserves_a_replaced_watch_and_finishes_after_settings_are_saved() {
        let root = temp_subdir("settings_recovery");
        let from = root.join("from");
        let to = root.join("to");
        let unrelated = root.join("unrelated");
        fs::create_dir(&from).unwrap();
        let file = from.join("clip.mp4");
        fs::write(&file, b"recording").unwrap();
        let db = root.join("library.db");
        let conn = library::open_db(&db).unwrap();
        library::upsert_clip(&conn, file.to_str().unwrap(), &meta(), None).unwrap();
        let from_key = from.to_str().unwrap();
        let to_key = to.to_str().unwrap();
        let mut settings = crate::setup::SetupSettings::defaults();
        settings.ingestion_mode = "watch".into();
        settings.source_folder = Some(unrelated.to_string_lossy().into_owned());
        crate::setup::write_settings(&root, &settings).unwrap();
        relocate_folder(
            &conn,
            &from,
            &to,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert!(recover_settings(&conn, &root).is_err());
        assert_eq!(
            crate::setup::read_settings_or_default(&root).source_folder,
            settings.source_folder
        );
        assert_eq!(moved_paths(&conn, from_key, to_key).unwrap().len(), 1);

        settings.source_folder = Some(from_key.into());
        crate::setup::write_settings(&root, &settings).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER stop_retiring_move BEFORE DELETE ON folder_moves
            BEGIN SELECT RAISE(ABORT, 'fixture interruption after saving settings'); END",
        )
        .unwrap();
        assert!(recover_settings(&conn, &root).is_err());
        assert_eq!(
            crate::setup::read_settings_or_default(&root)
                .source_folder
                .as_deref(),
            Some(to_key)
        );
        assert_eq!(moved_paths(&conn, from_key, to_key).unwrap().len(), 1);
        conn.execute_batch("DROP TRIGGER stop_retiring_move")
            .unwrap();
        drop(conn);
        for _ in 0..2 {
            let reopened = library::open_db(&db).unwrap();
            recover_settings(&reopened, &root).unwrap();
            assert!(moved_paths(&reopened, from_key, to_key).unwrap().is_empty());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_preflight_rejects_low_space_and_unsupported_links_before_journaling() {
        let root = temp_subdir("move_preflight");
        let from = root.join("from");
        let to = root.join("to");
        fs::create_dir(&from).unwrap();
        let file = from.join("a.mp4");
        fs::write(&file, b"12345").unwrap();
        let conn = library::open_db(&root.join("library.db")).unwrap();

        for (space, links, expected_error) in [
            (4, true, "Not enough free space"),
            (5, false, "unsupported links"),
        ] {
            let err = relocate_with_storage(
                &conn,
                &from,
                &to,
                Fanout::CopyPerFile,
                &|| false,
                &mut |_, _, _| {},
                &|_| Ok(space),
                &|_, _| {
                    if links {
                        Ok(())
                    } else {
                        Err("unsupported links".into())
                    }
                },
            )
            .err()
            .unwrap();
            assert!(err.contains(expected_error));
            let count: u32 = conn
                .query_row("SELECT COUNT(*) FROM folder_moves", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 0);
            assert!(file.exists());
            assert!(fs::read_dir(&to).unwrap().next().is_none());
        }
        assert!(matches!(
            relocate_with_storage(
                &conn,
                &from,
                &to,
                Fanout::CopyPerFile,
                &|| false,
                &mut |_, _, _| {},
                &|_| Ok(5),
                &require_hard_links,
            )
            .unwrap(),
            Outcome::Completed
        ));
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_legacy_unpublished_copy_can_restart_at_another_destination() {
        let root = temp_subdir("reset_unpublished");
        let from = root.join("from");
        let bad = root.join("bad");
        let good = root.join("good");
        fs::create_dir(&from).unwrap();
        fs::create_dir(&bad).unwrap();
        let file = from.join("a.mp4");
        fs::write(&file, b"clip").unwrap();
        let mut stage = StagingDir::new(&bad.join("a.mp4")).unwrap();
        let staged = stage.output(&file);
        let digest = prepare_copy(&file, &staged, &|| false).unwrap().unwrap();
        let conn = library::open_db(&root.join("library.db")).unwrap();
        let root_params = params![from.to_str().unwrap(), bad.to_str().unwrap()];
        conn.execute(
            "INSERT INTO folder_moves (source_root, target_root) VALUES (?1, ?2)",
            root_params,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO move_files (source_root, target_root, source, stage, digest) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![from.to_str().unwrap(), bad.to_str().unwrap(), file.to_str().unwrap(),
                staged.to_str().unwrap(), digest],
        ).unwrap();
        stage.retain();
        let published = bad.join("a.mp4");
        fs::hard_link(&staged, &published).unwrap();
        assert!(relocate_folder(
            &conn,
            &from,
            &good,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| {},
        )
        .is_err());
        assert_eq!(fs::read(&file).unwrap(), b"clip");
        fs::remove_file(published).unwrap();
        assert!(relocate_folder(
            &conn,
            &from,
            &good,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| {},
        )
        .is_ok());
        assert!(!staged.exists());
        assert_eq!(fs::read(good.join("a.mp4")).unwrap(), b"clip");
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_restores_an_unexpected_move_claim_without_deleting_it() {
        let root = temp_subdir("move_claim");
        let source_root = root.join("from");
        let target_root = root.join("to");
        fs::create_dir(&source_root).unwrap();
        fs::create_dir(&target_root).unwrap();
        let source = source_root.join("a.mp4");
        let target = target_root.join("a.mp4");
        fs::write(&source, b"old clip").unwrap();
        let mut copy_stage = StagingDir::new(&target).unwrap();
        let copy = copy_stage.output(&target);
        let digest = prepare_copy(&source, &copy, &|| false).unwrap().unwrap();
        fs::hard_link(&copy, &target).unwrap();
        fs::write(&source, b"replacement clip").unwrap();
        let mut claim_stage = StagingDir::new(&source).unwrap();
        let claim = claim_stage.output(&source);
        reversible_trim::rename_no_replace(&source, &claim).unwrap();
        let db = root.join("library.db");
        let conn = library::open_db(&db).unwrap();
        conn.execute(
            "INSERT INTO move_files VALUES (?1, ?2, ?3, ?4, ?5, 1)",
            params![
                source_root.to_str().unwrap(),
                target_root.to_str().unwrap(),
                source.to_str().unwrap(),
                copy.to_str().unwrap(),
                digest
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO move_claims (source, claim) VALUES (?1, ?2)",
            params![source.to_str().unwrap(), claim.to_str().unwrap()],
        )
        .unwrap();
        copy_stage.retain();
        claim_stage.retain();
        drop(conn);
        let conn = library::open_db(&db).unwrap();
        assert!(recover_moves(&conn).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"replacement clip");
        assert_eq!(fs::read(&target).unwrap(), b"old clip");
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_preserves_completed_move_until_the_original_destination_returns() {
        for fanout in [Fanout::CopyPerFile, Fanout::Rename] {
            let name = if matches!(fanout, Fanout::Rename) {
                "native_lost_destination"
            } else {
                "copy_lost_destination"
            };
            let root = temp_subdir(name);
            let from = root.join("from");
            let to = root.join("to");
            let disconnected = root.join("disconnected");
            fs::create_dir(&from).unwrap();
            fs::write(from.join("clip.mp4"), b"original clip").unwrap();
            let from_key = from.to_str().unwrap();
            let to_key = to.to_str().unwrap();
            let mut settings = crate::setup::SetupSettings::defaults();
            settings.ingestion_mode = "watch".into();
            settings.source_folder = Some(from_key.into());
            crate::setup::write_settings(&root, &settings).unwrap();
            let db = root.join("library.db");
            let conn = library::open_db(&db).unwrap();
            assert!(matches!(
                relocate_folder(&conn, &from, &to, fanout, &|| false, &mut |_, _, _| {},).unwrap(),
                Outcome::Completed
            ));
            fs::rename(&to, &disconnected).unwrap();
            drop(conn);

            let conn = library::open_db(&db).unwrap();
            assert!(recover_settings(&conn, &root).is_err());
            assert!(!to.exists());
            fs::create_dir(&to).unwrap();
            fs::write(to.join("clip.mp4"), b"unrelated recording").unwrap();
            assert!(recover_settings(&conn, &root).is_err());
            assert_eq!(
                crate::setup::read_settings_or_default(&root)
                    .source_folder
                    .as_deref(),
                Some(from_key)
            );
            assert_eq!(
                completed_destination(&conn, from_key).unwrap().as_deref(),
                Some(to_key)
            );
            assert_eq!(
                fs::read(to.join("clip.mp4")).unwrap(),
                b"unrelated recording"
            );

            fs::rename(&to, root.join("other-files")).unwrap();
            fs::rename(disconnected, &to).unwrap();
            recover_settings(&conn, &root).unwrap();
            assert_eq!(
                crate::setup::read_settings_or_default(&root)
                    .source_folder
                    .as_deref(),
                Some(to_key)
            );
            assert!(completed_destination(&conn, from_key).unwrap().is_none());
            assert!(move_marker(&conn, from_key).unwrap().is_none());
            assert_eq!(fs::read(to.join("clip.mp4")).unwrap(), b"original clip");
            drop(conn);
            fs::remove_dir_all(root).unwrap();
        }
    }

    fn seed_rename_intent(conn: &Connection, from: &Path, to: &Path, phase: &str) -> String {
        let marker = new_marker();
        conn.execute(
            "INSERT INTO move_directories VALUES (?1, ?2, ?3, '[]')",
            params![from.to_str().unwrap(), to.to_str().unwrap(), marker],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO move_markers VALUES (?1, ?2, ?3, ?4)",
            params![from.to_str().unwrap(), to.to_str().unwrap(), marker, phase],
        )
        .unwrap();
        marker
    }

    #[test]
    fn interrupted_native_marker_bootstrap_and_removal_are_resumable() {
        for phase in ["source_pending", "source_cleanup"] {
            let root = temp_subdir(phase);
            let from = root.join("from");
            let to = root.join("to");
            fs::create_dir(&from).unwrap();
            fs::write(from.join("clip.mp4"), b"keep this clip").unwrap();
            let db = root.join("library.db");
            let conn = library::open_db(&db).unwrap();
            let marker = seed_rename_intent(&conn, &from, &to, phase);
            // Crash just before creating the marker or just after removing it.
            assert!(!from.join(&marker).exists());
            drop(conn);

            let conn = library::open_db(&db).unwrap();
            recover_moves(&conn).unwrap();
            assert_eq!(fs::read(from.join("clip.mp4")).unwrap(), b"keep this clip");
            assert!(matches!(
                relocate_folder(
                    &conn,
                    &from,
                    &to,
                    Fanout::Rename,
                    &|| false,
                    &mut |_, _, _| {},
                )
                .unwrap(),
                Outcome::Completed
            ));
            assert_eq!(fs::read(to.join("clip.mp4")).unwrap(), b"keep this clip");
            assert!(!from.join(marker).exists());
            drop(conn);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn paused_native_move_can_watch_the_recreated_source() {
        use std::{
            sync::mpsc::channel,
            time::{Duration, Instant},
        };
        let root = temp_subdir("rename_paused_watch");
        let from = root.join("from");
        let to = root.join("to");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a.mp4"), b"first clip").unwrap();
        let db = library::open_db(&root.join("library.db")).unwrap();
        let mut settings = crate::setup::SetupSettings::defaults();
        settings.ingestion_mode = "watch".into();
        settings.source_folder = Some(from.to_string_lossy().into_owned());
        crate::setup::write_settings(&root, &settings).unwrap();
        let watchers = crate::watcher::LiveWatchers::default();
        let (old_events, _receiver) = channel();
        assert!(watchers
            .replace_watches(std::slice::from_ref(&from), &old_events)
            .is_empty());
        relocate_folder(
            &db,
            &from,
            &to,
            Fanout::Rename,
            &|| false,
            &mut |_, _, _| {
                fs::create_dir(&from).unwrap();
                fs::write(from.join("late.mp4"), b"late clip").unwrap();
            },
        )
        .unwrap();
        assert!(finalize_move(&db, &root, from.to_str().unwrap()).is_err());
        let source = crate::setup::read_settings_or_default(&root)
            .source_folder
            .unwrap();
        assert_eq!(Path::new(&source), from);
        let (events, receiver) = channel();
        assert!(watchers
            .replace_watches(&[PathBuf::from(source)], &events)
            .is_empty());
        assert_eq!(
            crate::watcher::scan_video_files(&from),
            vec![from.join("late.mp4")]
        );
        let next = from.join("following.mp4");
        fs::write(&next, b"following clip").unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let (folder, path) = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if folder == from && path == next {
                break;
            }
        }
        assert_eq!(fs::read(to.join("a.mp4")).unwrap(), b"first clip");
        watchers.clear();
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_unpublished_stage_recopies_current_source_or_allows_retargeting() {
        for (retarget, published, stage_already_removed) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let root = temp_subdir(&format!(
                "stale_stage_{retarget}_{published}_{stage_already_removed}"
            ));
            let from = root.join("from");
            let to = root.join("to");
            let goal = if retarget {
                root.join("new-target")
            } else {
                to.clone()
            };
            fs::create_dir(&from).unwrap();
            let source = from.join("clip.mp4");
            let target = to.join("clip.mp4");
            fs::write(&source, b"old revision").unwrap();
            let db = root.join("library.db");
            let conn = library::open_db(&db).unwrap();
            prepare_copy_destination(&conn, from.to_str().unwrap(), to.to_str().unwrap(), &to)
                .unwrap();
            let mut stage = StagingDir::new(&target).unwrap();
            let staged = stage.output(&target);
            let digest = prepare_copy(&source, &staged, &|| false).unwrap().unwrap();
            conn.execute(
                "INSERT INTO move_files VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                params![
                    from.to_str().unwrap(),
                    to.to_str().unwrap(),
                    source.to_str().unwrap(),
                    staged.to_str().unwrap(),
                    digest
                ],
            )
            .unwrap();
            stage.retain();
            if published {
                fs::hard_link(&staged, &target).unwrap();
            }
            fs::write(&source, b"current revision").unwrap();
            if stage_already_removed {
                fs::remove_file(&staged).unwrap();
            }
            drop(conn);

            let conn = library::open_db(&db).unwrap();
            if stage_already_removed {
                recover_moves(&conn).unwrap();
                assert!(!target.exists());
            }
            let result = relocate_folder(
                &conn,
                &from,
                &goal,
                Fanout::CopyPerFile,
                &|| false,
                &mut |_, _, _| {},
            );
            if published {
                assert!(result.is_err());
                assert_eq!(fs::read(&source).unwrap(), b"current revision");
                assert_eq!(fs::read(&target).unwrap(), b"old revision");
                assert_eq!(fs::read(&staged).unwrap(), b"old revision");
            } else {
                assert!(matches!(result.unwrap(), Outcome::Completed));
                assert!(!staged.exists());
                assert_eq!(
                    fs::read(goal.join("clip.mp4")).unwrap(),
                    b"current revision"
                );
            }
            drop(conn);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn same_volume_move_rehomes_index() {
        let base = temp_subdir("rename_base");
        let src_root = base.join("src");
        let dest_root = base.join("dst");
        fs::create_dir_all(&src_root).unwrap();
        fs::create_dir(&dest_root).unwrap();
        #[cfg(unix)]
        let original_inode = {
            use std::os::unix::fs::MetadataExt;
            src_root.metadata().unwrap().ino()
        };
        let a = src_root.join("a.mp4");
        fs::write(&a, b"aaa").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        library::init_db(&conn).unwrap();
        library::upsert_clip(&conn, a.to_str().unwrap(), &meta(), None).unwrap();

        relocate_folder(
            &conn,
            &src_root,
            &dest_root,
            Fanout::Rename,
            &|| false,
            &mut |_d, _t, _c| {},
        )
        .unwrap();

        assert!(!src_root.exists());
        assert!(dest_root.join("a.mp4").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(dest_root.metadata().unwrap().ino(), original_inode);
        }
        let paths: Vec<String> = library::list_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(
            paths,
            vec![dest_root.join("a.mp4").to_string_lossy().to_string()]
        );
    }
}
