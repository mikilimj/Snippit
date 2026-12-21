//! Journaled folder moves. A retained staging file proves ownership of any
//! newly published destination across process restarts.

use crate::library;
use crate::reversible_trim::{self, fingerprint, StagingDir};
use rusqlite::{params, Connection, OptionalExtension};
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
pub fn largest_file_size(files: &[PathBuf]) -> u64 {
    files
        .iter()
        .filter_map(|f| fs::metadata(f).ok())
        .map(|m| m.len())
        .max()
        .unwrap_or(0)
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

#[cfg(not(unix))]
pub fn same_volume(_a: &Path, _b: &Path) -> bool {
    false // conservative: fall back to the always-safe per-file copy path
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
    let source_root = src_root.to_str().ok_or("Unsupported source path.")?;
    let target_root = dest_root.to_str().ok_or("Unsupported destination path.")?;
    let canonical_source = prospective_path(src_root)?;
    let canonical_dest = prospective_path(dest_root)?;
    if canonical_dest.starts_with(&canonical_source)
        || canonical_source.starts_with(&canonical_dest)
    {
        return Err("The move folders overlap.".into());
    }
    let existing: Option<(String, bool)> = conn
        .query_row(
            "SELECT target_root, complete FROM folder_moves WHERE source_root = ?1",
            [source_root],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some((target, complete)) = existing {
        if target != target_root {
            return Err(format!("Resume the current move to {target} first."));
        }
        if complete {
            return Ok(Outcome::Completed);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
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
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let _ = fanout;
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
    } else if pending.is_empty() {
        return Err(format!("Source folder {} is missing.", src_root.display()));
    }
    files.sort_by_key(|file| (!reversible_trim::is_original_file(file), file.clone()));
    for file in &files {
        let to = dest_for(file, src_root, dest_root);
        prospective_path(&to)?;
        if let Some((_, stage, _, _)) = pending
            .iter()
            .find(|(path, _, _, _)| Path::new(path) == file)
        {
            if metadata(&to)?.is_some() && !same_file::is_same_file(&to, stage).unwrap_or(false) {
                return Err(format!("Move destination {} is occupied.", to.display()));
            }
        } else if metadata(&to)?.is_some() {
            return Err(format!("Move destination {} is occupied.", to.display()));
        }
    }
    if should_cancel() {
        return Ok(Outcome::Cancelled);
    }
    conn.execute(
        "INSERT OR IGNORE INTO folder_moves (source_root, target_root) VALUES (?1, ?2)",
        params![source_root, target_root],
    )
    .map_err(|e| e.to_string())?;
    files.retain(|file| {
        !pending
            .iter()
            .any(|(path, _, _, _)| Path::new(path) == file)
    });
    let total = pending.len() + files.len();
    let mut done = 0;
    for (from, stage, digest, indexed) in pending {
        if should_cancel() {
            return Ok(Outcome::Cancelled);
        }
        let source = Path::new(&from);
        let to = dest_for(source, src_root, dest_root);
        finish_move(conn, source, &to, Path::new(&stage), &digest, indexed)?;
        done += 1;
        on_progress(done, total, &to);
    }
    for from in files {
        if should_cancel() {
            return Ok(Outcome::Cancelled);
        }
        let to = dest_for(&from, src_root, dest_root);
        let parent = to.parent().ok_or("Destination has no folder.")?;
        prospective_path(parent)?;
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
        finish_move(conn, &from, &to, &staged_file, &digest, false)?;
        done += 1;
        on_progress(done, total, &to);
    }
    fs::create_dir_all(dest_root).map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE folder_moves SET complete = 1 WHERE source_root = ?1",
        [source_root],
    )
    .map_err(|e| e.to_string())?;
    remove_empty_dirs(src_root);
    Ok(Outcome::Completed)
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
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
    let (marker, files): (String, Vec<PathBuf>) = match pending {
        Some((target, marker, files)) if target == target_key => (
            marker,
            serde_json::from_str(&files).map_err(|e| e.to_string())?,
        ),
        Some((target, _, _)) => {
            return Err(format!("Resume the active directory move to {target}."))
        }
        None if matches!(fanout, Fanout::Rename)
            && metadata(dest)?.is_none()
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
            let marker = format!("{}{}", reversible_trim::STAGE_PREFIX, uuid::Uuid::new_v4());
            let mut file = fs::File::create_new(source.join(&marker)).map_err(|e| e.to_string())?;
            file.write_all(marker.as_bytes())
                .and_then(|_| file.sync_all())
                .map_err(|e| e.to_string())?;
            fs::File::open(source)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.to_string())?;
            let journal = serde_json::to_string(&files).map_err(|e| e.to_string())?;
            if let Err(err) = conn.execute(
                "INSERT INTO move_directories VALUES (?1, ?2, ?3, ?4)",
                params![source_key, target_key, marker, journal],
            ) {
                let _ = fs::remove_file(source.join(&marker));
                return Err(err.to_string());
            }
            (marker, files)
        }
        None => return Ok(None),
    };
    let owns = |dir: &Path| {
        let path = dir.join(&marker);
        path.symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == marker.len() as u64)
            && fs::read(&path).is_ok_and(|bytes| bytes == marker.as_bytes())
    };
    if owns(source) {
        if cancelled() {
            return Ok(Some(Outcome::Cancelled));
        }
        let parent = dest.parent().ok_or("Destination has no folder.")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        if let Err(err) = rename_folder_no_replace(source, dest) {
            if matches!(
                err.raw_os_error(),
                Some(libc::EXDEV | libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL | libc::EEXIST)
            ) {
                conn.execute(
                    "DELETE FROM move_directories WHERE source_root = ?1",
                    [source_key],
                )
                .map_err(|e| e.to_string())?;
                fs::remove_file(source.join(&marker)).map_err(|e| e.to_string())?;
                return Ok(None);
            }
            return Err(format!("Could not rename the folder: {err}"));
        }
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
        if let Some(parent) = source.parent() {
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.to_string())?;
        }
    }
    if !owns(dest) {
        return Err(format!(
            "Cannot establish ownership of the move to {}.",
            dest.display()
        ));
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    for old in &files {
        let new = dest_for(old, source, dest);
        let old = old.to_string_lossy();
        let new = new.to_string_lossy();
        library::relink_clip_path(&tx, &old, &new)?;
        reversible_trim::relink_backup(&tx, &old, &new)?;
    }
    tx.execute(
        "INSERT INTO folder_moves VALUES (?1, ?2, 1)
        ON CONFLICT(source_root) DO UPDATE SET complete = 1",
        params![source_key, target_key],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM move_directories WHERE source_root = ?1",
        [source_key],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    let _ = fs::remove_file(dest.join(&marker));
    let total = files.len();
    for (i, path) in files.into_iter().enumerate() {
        progress(i + 1, total, &dest_for(&path, source, dest));
    }
    Ok(Some(Outcome::Completed))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn rename_folder_no_replace(source: &Path, dest: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(dest.as_os_str().as_bytes())?;
    // Both C strings remain live through renameat2, which leaves an occupied
    // destination untouched even if it appeared after preflight.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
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
fn prospective_path(path: &Path) -> Result<PathBuf, String> {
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
        Ok(path.to_owned())
    } else {
        Err("Move paths must be absolute.".into())
    }
}

fn strict_collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<bool, String> {
    let mut no_staging = true;
    for entry in fs::read_dir(dir).map_err(|e| format!("Cannot read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if reversible_trim::is_staged(&path) {
            no_staging = false;
            continue;
        }
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            no_staging &= strict_collect(&path, files)?;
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

fn finish_move(
    conn: &Connection,
    source: &Path,
    dest: &Path,
    stage: &Path,
    digest: &str,
    indexed: bool,
) -> Result<(), String> {
    prospective_path(dest)?;
    prospective_path(source)?;
    prospective_path(stage)?;
    let source_key = source.to_str().ok_or("Unsupported source path.")?;
    if fingerprint(stage).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && indexed
        && metadata(source)?.is_none()
        && fingerprint(dest).is_ok_and(|hash| hash == digest)
    {
        return clear_move(conn, source_key);
    }
    if fingerprint(stage).map_err(|e| e.to_string())? != digest {
        return Err(format!("The staged copy changed: {}.", stage.display()));
    }
    if !indexed && metadata(source)?.is_none() {
        return Err(format!(
            "Source {} disappeared before its move committed.",
            source.display()
        ));
    }
    if metadata(source)?.is_some() && fingerprint(source).map_err(|e| e.to_string())? != digest {
        return Err(format!(
            "The source changed. Kept both files for {}.",
            source.display()
        ));
    }
    if metadata(dest)?.is_none() && !indexed {
        fs::hard_link(stage, dest)
            .map_err(|e| format!("Could not publish {}: {e}", dest.display()))?;
        #[cfg(unix)]
        fs::File::open(dest.parent().unwrap())
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
    }
    if !same_file::is_same_file(stage, dest).unwrap_or(false) {
        return Err(format!(
            "Move destination {} does not belong to this operation.",
            dest.display()
        ));
    }
    if !indexed {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let target = dest.to_str().ok_or("Unsupported destination path.")?;
        if library::clip_id_by_path(&tx, target)?.is_some() {
            return Err(format!("The library already indexes {target}."));
        }
        library::relink_clip_path(&tx, source_key, target)?;
        reversible_trim::relink_backup(&tx, source_key, target)?;
        tx.execute(
            "UPDATE move_files SET indexed = 1 WHERE source = ?1",
            [source_key],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    if metadata(source)?.is_some() {
        if fingerprint(source).map_err(|e| e.to_string())? != digest {
            return Err(format!(
                "The source changed. Kept both files for {}.",
                source.display()
            ));
        }
        fs::remove_file(source).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        fs::File::open(source.parent().unwrap())
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
    }
    fs::remove_file(stage).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir(stage.parent().unwrap());
    clear_move(conn, source_key)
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
        let source = Path::new(&source);
        let target = dest_for(source, Path::new(&from), Path::new(&to));
        if let Err(err) = finish_move(conn, source, &target, Path::new(&stage), &digest, indexed) {
            warnings.push(err);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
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
            if Path::new(&to).join(marker).is_file() {
                if let Err(err) = relocate_directory(
                    conn,
                    Path::new(&from),
                    Path::new(&to),
                    &Fanout::Rename,
                    &|| false,
                    &mut |_, _, _| {},
                ) {
                    warnings.push(err);
                }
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

fn clear_move(conn: &Connection, source: &str) -> Result<(), String> {
    conn.execute("DELETE FROM move_files WHERE source = ?1", [source])
        .map_err(|e| e.to_string())?;
    Ok(())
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
        dir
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
        assert_eq!(largest_file_size(&[a, b]), 5);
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
        let paths: Vec<String> =
            library::list_clips(&conn).unwrap().into_iter().map(|c| c.path).collect();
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
        let paths: Vec<String> =
            library::list_clips(&conn).unwrap().into_iter().map(|c| c.path).collect();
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
    fn same_volume_move_rehomes_index() {
        let base = temp_subdir("rename_base");
        let src_root = base.join("src");
        let dest_root = base.join("dst");
        fs::create_dir_all(&src_root).unwrap();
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
        let paths: Vec<String> =
            library::list_clips(&conn).unwrap().into_iter().map(|c| c.path).collect();
        assert_eq!(paths, vec![dest_root.join("a.mp4").to_string_lossy().to_string()]);
    }
}
