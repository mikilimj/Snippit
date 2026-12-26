//! SQLite-backed library index. Clips are referenced in place (spec §4.2): the
//! index stores metadata + user organization (display name, favorite, folders),
//! never the media bytes. All functions take a `&Connection` so they can be unit
//! tested against an in-memory database; the file-backed connection is opened by
//! `open_db` from `<root>/library.db`.

use crate::probe::ClipMeta;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipRow {
    pub id: i64,
    pub path: String,
    pub display_name: String,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub container: String,
    pub video_codec: String,
    pub audio_track_count: u32,
    pub thumbnail_path: Option<String>,
    pub favorite: bool,
    pub missing: bool,
    pub added_at: i64,
    /// Recording timestamp from the container's metadata, in Unix seconds. `None`
    /// for files that carry none (many screen recorders and hand-rolled MP4s).
    pub captured_at: Option<i64>,
    /// The value the library actually sorts on: `captured_at` when known, else the
    /// file's mtime at ingest time. Always present, so ordering never lumps every
    /// metadata-less clip together at the bottom.
    pub effective_captured_at: i64,
}

/// A virtual folder: a user-named grouping of clips (spec §4.2). Folders never
/// move files on disk — membership is a pure many-to-many index relation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRow {
    pub path: String,
    pub size_bytes: u64,
    pub mtime: i64,
    pub remote_name: String,
    pub uploaded_at: i64,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn filename_of(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// Opens (creating if absent) the file-backed library database and ensures its
/// schema exists.
pub fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    init_db(&conn)?;
    crate::sync::init_storage_schema(&conn)?;
    Ok(conn)
}

pub(crate) fn open_portable_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    init_schema(&conn, false)?;
    Ok(conn)
}

/// Creates the schema if it does not already exist. Idempotent — safe to call on
/// every open.
pub fn init_db(conn: &Connection) -> Result<(), String> {
    init_schema(conn, true)
}

fn init_schema(conn: &Connection, read_local_mtime: bool) -> Result<(), String> {
    let schema = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    schema.execute_batch(
        "CREATE TABLE IF NOT EXISTS clips (
            id                INTEGER PRIMARY KEY,
            path              TEXT NOT NULL UNIQUE,
            display_name      TEXT NOT NULL,
            duration_secs     REAL NOT NULL,
            width             INTEGER NOT NULL,
            height            INTEGER NOT NULL,
            container         TEXT NOT NULL,
            video_codec       TEXT NOT NULL,
            audio_track_count INTEGER NOT NULL,
            thumbnail_path    TEXT,
            favorite          INTEGER NOT NULL DEFAULT 0,
            missing           INTEGER NOT NULL DEFAULT 0,
            added_at          INTEGER NOT NULL,
            captured_at       INTEGER,
            file_mtime        INTEGER,
            preserve_local    INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS clips_thumbnail_path ON clips(thumbnail_path);
        CREATE TABLE IF NOT EXISTS removed_clips (path TEXT PRIMARY KEY);
        CREATE TRIGGER IF NOT EXISTS restore_removed_clip AFTER INSERT ON clips
        BEGIN
            DELETE FROM removed_clips WHERE path = NEW.path;
        END;
        CREATE TABLE IF NOT EXISTS folders (
            id         INTEGER PRIMARY KEY,
            name       TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS clip_folders (
            clip_id   INTEGER NOT NULL,
            folder_id INTEGER NOT NULL,
            PRIMARY KEY (clip_id, folder_id)
        );
        CREATE TABLE IF NOT EXISTS trim_originals (
            path TEXT PRIMARY KEY,
            clip_id INTEGER,
            original TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS bundle_imports (
            staging TEXT PRIMARY KEY,
            publications TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS folder_moves (
            source_root TEXT PRIMARY KEY,
            target_root TEXT NOT NULL,
            complete INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS move_directories (
            source_root TEXT PRIMARY KEY, target_root TEXT NOT NULL, marker TEXT NOT NULL, files TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS move_markers (
            source_root TEXT PRIMARY KEY, target_root TEXT NOT NULL,
            marker TEXT NOT NULL, phase TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS move_files (
            source_root TEXT NOT NULL,
            target_root TEXT NOT NULL,
            source TEXT PRIMARY KEY,
            stage TEXT NOT NULL,
            digest TEXT NOT NULL,
            indexed INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS clip_ingest_versions (
            clip_id INTEGER PRIMARY KEY,
            version INTEGER NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS drop_clip_ingest_version AFTER DELETE ON clips
        BEGIN
            DELETE FROM clip_ingest_versions WHERE clip_id = OLD.id;
        END;
        CREATE TABLE IF NOT EXISTS move_claims (
            source TEXT PRIMARY KEY, claim TEXT NOT NULL, verified INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS move_relinks (
            source_root TEXT NOT NULL, target_root TEXT NOT NULL,
            source TEXT NOT NULL, target TEXT NOT NULL,
            PRIMARY KEY (source_root, target_root, source)
        );
        CREATE TABLE IF NOT EXISTS clip_deletions (
            path TEXT PRIMARY KEY, files TEXT NOT NULL, committed INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS local_replacements (
            source TEXT PRIMARY KEY, operation TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS pending_trims (
            path TEXT PRIMARY KEY,
            operation TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_conflicts (
            identity TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (identity, name)
        );
        CREATE TABLE IF NOT EXISTS sync_exclusions (
            identity TEXT NOT NULL,
            name TEXT NOT NULL,
            pending INTEGER NOT NULL,
            PRIMARY KEY (identity, name)
        );
        CREATE TABLE IF NOT EXISTS index_revision (id INTEGER PRIMARY KEY CHECK(id = 1), value INTEGER NOT NULL);
        INSERT OR IGNORE INTO index_revision VALUES (1, 1);
        CREATE TABLE IF NOT EXISTS index_uploaded (identity TEXT PRIMARY KEY, revision INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS index_local_snapshot (identity TEXT PRIMARY KEY, snapshot TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS index_clip_update AFTER UPDATE OF display_name, favorite, path ON clips
        WHEN NEW.display_name IS NOT OLD.display_name OR NEW.favorite IS NOT OLD.favorite OR NEW.path IS NOT OLD.path
        BEGIN UPDATE index_revision SET value = value + 1; END;
        CREATE TRIGGER IF NOT EXISTS index_clip_insert AFTER INSERT ON clips
        BEGIN UPDATE index_revision SET value = value + 1; END;
        CREATE TRIGGER IF NOT EXISTS index_clip_delete AFTER DELETE ON clips
        BEGIN UPDATE index_revision SET value = value + 1; END;
        CREATE TRIGGER IF NOT EXISTS index_membership_insert AFTER INSERT ON clip_folders
        BEGIN UPDATE index_revision SET value = value + 1; END;
        CREATE TRIGGER IF NOT EXISTS index_membership_delete AFTER DELETE ON clip_folders
        BEGIN UPDATE index_revision SET value = value + 1; END;
        CREATE TRIGGER IF NOT EXISTS index_folder_delete AFTER DELETE ON folders
        BEGIN UPDATE index_revision SET value = value + 1; END;
        CREATE TABLE IF NOT EXISTS sync_state (
            path TEXT PRIMARY KEY,
            size_bytes INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            remote_name TEXT NOT NULL,
            uploaded_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_versions (
            identity TEXT NOT NULL, path TEXT NOT NULL, size_bytes INTEGER NOT NULL,
            mtime INTEGER NOT NULL, remote_name TEXT NOT NULL, uploaded_at INTEGER NOT NULL,
            PRIMARY KEY (identity, path)
        );
        CREATE TABLE IF NOT EXISTS quarantined_sync_exclusions (
            identity TEXT NOT NULL, name TEXT NOT NULL, pending INTEGER NOT NULL,
            PRIMARY KEY (identity, name)
        );
        CREATE TABLE IF NOT EXISTS quarantined_sync_conflicts (
            identity TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (identity, name)
        );
        CREATE TABLE IF NOT EXISTS quarantined_index_uploaded (
            identity TEXT PRIMARY KEY, revision INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS verified_sync_targets (identity TEXT PRIMARY KEY);
        INSERT OR IGNORE INTO quarantined_sync_exclusions
            SELECT * FROM sync_exclusions WHERE identity NOT GLOB 'sftp:*' AND identity NOT GLOB 'oauth:v1:*';
        DELETE FROM sync_exclusions WHERE identity NOT GLOB 'sftp:*' AND identity NOT GLOB 'oauth:v1:*';
        INSERT OR IGNORE INTO quarantined_sync_conflicts
            SELECT * FROM sync_conflicts WHERE identity NOT GLOB 'sftp:*' AND identity NOT GLOB 'oauth:v1:*';
        DELETE FROM sync_conflicts WHERE identity NOT GLOB 'sftp:*' AND identity NOT GLOB 'oauth:v1:*';
        INSERT OR IGNORE INTO quarantined_index_uploaded
            SELECT * FROM index_uploaded WHERE identity NOT GLOB 'sftp:*' AND identity NOT GLOB 'oauth:v1:*';
        DELETE FROM index_uploaded WHERE identity NOT GLOB 'sftp:*' AND identity NOT GLOB 'oauth:v1:*';",
    )
    .map_err(|e| e.to_string())?;
    schema.commit().map_err(|e| e.to_string())?;
    migrate_clip_columns(conn, read_local_mtime)
}

/// Adds columns introduced after a database was first created. `CREATE TABLE IF
/// NOT EXISTS` above is a no-op on an existing file, so new columns need an
/// explicit `ALTER TABLE`.
///
/// The column adds and the `file_mtime` backfill happen in ONE transaction. A
/// half-applied migration would otherwise look finished — the columns exist, so
/// every later `init_db` skips the guarded block and the backfill is never
/// retried — leaving those clips ordered by `added_at` with nothing to show for
/// it. Inside a transaction a crash rolls the schema back and the next open
/// simply retries.
fn migrate_clip_columns(conn: &Connection, read_local_mtime: bool) -> Result<(), String> {
    let existing = |name: &str| -> Result<bool, String> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('clips')")
            .map_err(|e| e.to_string())?;
        let names = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        Ok(names.iter().any(|n| n == name))
    };

    let add_captured_at = !existing("captured_at")?;
    let add_file_mtime = !existing("file_mtime")?;
    let add_preserve_local = !existing("preserve_local")?;
    if !add_captured_at && !add_file_mtime && !add_preserve_local {
        return ensure_capture_index(conn);
    }

    // Best-effort backfill from the files themselves: pre-migration rows have no
    // stored mtime, and re-probing every clip on startup would be slow and would
    // fail for missing files. A stat is cheap and good enough to order
    // metadata-less clips; files that vanish keep NULL and sort last. Collected
    // before the transaction so no filesystem walk happens while holding a write
    // lock, and read before the ALTER because the column does not exist yet.
    let backfill: Vec<(i64, i64)> = if add_file_mtime && read_local_mtime {
        let paths: Vec<(i64, String)> = {
            let mut stmt = conn
                .prepare("SELECT id, path FROM clips")
                .map_err(|e| e.to_string())?;
            let collected = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| e.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?;
            collected
        };
        paths
            .into_iter()
            .filter_map(|(id, path)| Some((id, file_mtime_unix(&path)?)))
            .collect()
    } else {
        Vec::new()
    };

    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    if add_preserve_local {
        tx.execute(
            "ALTER TABLE clips ADD COLUMN preserve_local INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| e.to_string())?;
    }
    if add_captured_at {
        tx.execute("ALTER TABLE clips ADD COLUMN captured_at INTEGER", [])
            .map_err(|e| e.to_string())?;
    }
    if add_file_mtime {
        tx.execute("ALTER TABLE clips ADD COLUMN file_mtime INTEGER", [])
            .map_err(|e| e.to_string())?;
        let mut update = tx
            .prepare("UPDATE clips SET file_mtime = ?1 WHERE id = ?2")
            .map_err(|e| e.to_string())?;
        for (id, mtime) in &backfill {
            update
                .execute(params![mtime, id])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    ensure_capture_index(conn)
}

/// The index behind the capture-order queries. Created after the migration adds
/// the columns it references.
fn ensure_capture_index(conn: &Connection) -> Result<(), String> {
    conn.execute(
        &format!(
            "CREATE INDEX IF NOT EXISTS clips_captured_at
             ON clips ({EFFECTIVE_CAPTURED_AT})"
        ),
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// A file's mtime in Unix seconds, or `None` when it cannot be stat'd.
fn file_mtime_unix(path: &str) -> Option<i64> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

/// The columns every list query selects, in the order `row_from` reads them.
/// Deliberately stops at `captured_at`: `select_cols()` appends the sort key so
/// the expression lives in exactly one place.
const SELECT_COLS: &str = "id, path, display_name, duration_secs, width, height, \
    container, video_codec, audio_track_count, thumbnail_path, favorite, missing, added_at, \
    captured_at";

/// The sort key, shared by every list query and the supporting index. Capture
/// time wins; a file with no capture tag falls back to its mtime, and as a last
/// resort to when it entered the index — so the column is never NULL and the
/// order is total.
const EFFECTIVE_CAPTURED_AT: &str = "COALESCE(captured_at, file_mtime, added_at)";

/// `SELECT_COLS` plus the sort key, which `row_from` reads as column 14.
fn select_cols() -> String {
    format!("{SELECT_COLS}, {EFFECTIVE_CAPTURED_AT} AS effective_captured_at")
}

/// Newest-captured first. Clips with no capture metadata fall back to `file_mtime`
/// (the mtime the file had when it was ingested), so they still sort meaningfully
/// against clips that do carry `creation_time`. `id DESC` breaks ties — two clips
/// captured in the same second keep a stable, newest-index-first order.
fn order_newest_captured() -> String {
    format!("ORDER BY ({EFFECTIVE_CAPTURED_AT}) DESC, id DESC")
}

fn row_from(row: &rusqlite::Row) -> rusqlite::Result<ClipRow> {
    Ok(ClipRow {
        id: row.get(0)?,
        path: row.get(1)?,
        display_name: row.get(2)?,
        duration_secs: row.get(3)?,
        width: row.get::<_, i64>(4)? as u32,
        height: row.get::<_, i64>(5)? as u32,
        container: row.get(6)?,
        video_codec: row.get(7)?,
        audio_track_count: row.get::<_, i64>(8)? as u32,
        thumbnail_path: row.get(9)?,
        favorite: row.get::<_, i64>(10)? != 0,
        missing: row.get::<_, i64>(11)? != 0,
        added_at: row.get(12)?,
        captured_at: row.get(13)?,
        effective_captured_at: row.get(14)?,
    })
}

/// Inserts a clip, or updates the probed metadata of an existing one keyed by
/// `path`. User-owned fields (`display_name`, `favorite`) are preserved across
/// re-ingestion; an existing thumbnail is kept when `thumbnail_path` is `None`.
/// Any prior `missing` flag is cleared, since a successful probe proves the file
/// is readable again. Returns the resulting row.
pub fn upsert_clip(
    conn: &Connection,
    path: &str,
    meta: &ClipMeta,
    thumbnail_path: Option<&str>,
) -> Result<ClipRow, String> {
    conn.execute(
        "INSERT INTO clips
            (path, display_name, duration_secs, width, height, container,
             video_codec, audio_track_count, thumbnail_path, favorite, missing, added_at,
             captured_at, file_mtime)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10, ?11, ?12)
         ON CONFLICT(path) DO UPDATE SET
           duration_secs     = excluded.duration_secs,
           width             = excluded.width,
           height            = excluded.height,
           container         = excluded.container,
           video_codec       = excluded.video_codec,
           audio_track_count = excluded.audio_track_count,
           thumbnail_path    = COALESCE(excluded.thumbnail_path, clips.thumbnail_path),
           -- A re-probe that finds no capture tag must not erase one we already
           -- read; only a real value ever replaces a stored value.
           captured_at       = COALESCE(excluded.captured_at, clips.captured_at),
           file_mtime        = COALESCE(clips.file_mtime, excluded.file_mtime),
           missing           = 0",
        params![
            path,
            filename_of(path),
            meta.duration_secs,
            meta.width as i64,
            meta.height as i64,
            meta.container,
            meta.video_codec,
            meta.audio_tracks.len() as i64,
            thumbnail_path,
            now_unix(),
            meta.captured_at,
            meta.file_mtime,
        ],
    )
    .map_err(|e| e.to_string())?;

    conn.query_row(
        &format!("SELECT {} FROM clips WHERE path = ?1", select_cols()),
        params![path],
        row_from,
    )
    .map_err(|e| e.to_string())
}

/// Lists all indexed clips, most recently captured first.
pub fn list_clips(conn: &Connection) -> Result<Vec<ClipRow>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM clips {}",
            select_cols(),
            order_newest_captured()
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], row_from)
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Check current library membership without creating or migrating a database.
pub(crate) enum MediaPath {
    Clip,
    Thumbnail,
}

pub(crate) fn contains_media_path(db: &Path, path: &str, kind: MediaPath) -> Result<bool, String> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let sql = match kind {
        MediaPath::Clip => "SELECT EXISTS(SELECT 1 FROM clips WHERE path = ?1)",
        MediaPath::Thumbnail => "SELECT EXISTS(SELECT 1 FROM clips WHERE thumbnail_path = ?1)",
    };
    conn.query_row(sql, params![path], |row| row.get(0))
        .map_err(|e| e.to_string())
}

/// Auto-import must respect index-only removal, including after a restart.
/// An explicit Open or Add inserts the clip again and clears the exclusion.
pub fn was_removed(conn: &Connection, path: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM removed_clips WHERE path = ?1)",
        params![path],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn drop_clip_rows(conn: &Connection, id: i64, path: &str) -> Result<(), String> {
    sync_state_remove(conn, path)?;
    conn.execute("DELETE FROM clip_folders WHERE clip_id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM clips WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove only from the index. The file stays in place.
pub fn remove_clip(conn: &Connection, id: i64) -> Result<(), String> {
    remove_clip_checked(conn, id, None)
}

/// Remove a stale managed clip only if the confirmed path is still absent.
pub(crate) fn remove_missing_clip(conn: &Connection, id: i64, path: &str) -> Result<(), String> {
    remove_clip_checked(conn, id, Some(path))
}

fn remove_clip_checked(
    conn: &Connection,
    id: i64,
    expected_missing: Option<&str>,
) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let path: String = tx
        .query_row("SELECT path FROM clips WHERE id = ?1", [id], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if let Some(expected) = expected_missing {
        if path != expected {
            return Err("The library entry changed. Select the recording again.".into());
        }
        match Path::new(&path).symlink_metadata() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
            Ok(_) => {
                return Err(
                    "The file is available again. Review the recording before removing it.".into(),
                )
            }
        }
    }
    tx.execute("INSERT OR IGNORE INTO removed_clips VALUES (?1)", [&path])
        .map_err(|e| e.to_string())?;
    drop_clip_rows(&tx, id, &path)?;
    tx.execute(
        "UPDATE trim_originals SET clip_id = NULL WHERE path = ?1",
        [&path],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

pub fn delete_clip_file(
    conn: &Connection,
    id: i64,
    path: &str,
    digest: &str,
) -> Result<(), String> {
    crate::reversible_trim::delete_recording(conn, id, path, digest, None)
}

/// Toggles a clip's favorite flag.
pub fn set_favorite(conn: &Connection, id: i64, favorite: bool) -> Result<(), String> {
    conn.execute(
        "UPDATE clips SET favorite = ?1 WHERE id = ?2",
        params![favorite as i64, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Sets a clip's library display name. The source file on disk is never renamed
/// (spec §4.2: only the index's display name changes).
pub fn rename_clip(conn: &Connection, id: i64, display_name: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE clips SET display_name = ?1 WHERE id = ?2",
        params![display_name, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Updates a single clip's stored path after its file was moved on disk (spec
/// §4.7 cross-volume move). No-op if no clip currently has `old_path`.
pub fn relink_clip_path(conn: &Connection, old_path: &str, new_path: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE clips SET path = ?1 WHERE path = ?2",
        params![new_path, old_path],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE trim_originals SET path = ?1 WHERE path = ?2",
        params![new_path, old_path],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE OR IGNORE removed_clips SET path = ?1 WHERE path = ?2",
        params![new_path, old_path],
    )
    .map_err(|e| e.to_string())?;
    // The old relative name may address a different remote object after the move.
    sync_state_remove(conn, old_path)?;
    Ok(())
}

/// Re-homes every clip whose path lies under `old_prefix` to the same relative
/// location under `new_prefix` (spec §4.7 same-volume folder rename). Returns how
/// many rows were rewritten. Matching is by path prefix, done in Rust to avoid
/// SQL `LIKE` metacharacter pitfalls in real filesystem paths.
pub fn relink_clip_prefix(
    conn: &Connection,
    old_prefix: &str,
    new_prefix: &str,
) -> Result<usize, String> {
    let mut stmt = conn
        .prepare("SELECT id, path FROM clips")
        .map_err(|e| e.to_string())?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;

    let mut changed = 0;
    for (_, path) in rows {
        if let Ok(rest) = Path::new(&path).strip_prefix(old_prefix) {
            let new_path = Path::new(new_prefix).join(rest);
            relink_clip_path(conn, &path, &new_path.to_string_lossy())?;
            changed += 1;
        }
    }
    Ok(changed)
}

pub(crate) fn remember_ingest_version(
    conn: &Connection,
    id: i64,
    version: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO clip_ingest_versions VALUES (?1, ?2)
         ON CONFLICT(clip_id) DO UPDATE SET version = excluded.version",
        params![id, version],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn indexed_ingest_versions(
    conn: &Connection,
) -> Result<std::collections::HashMap<String, i64>, String> {
    let mut statement = conn.prepare(
        "SELECT path, version FROM clips JOIN clip_ingest_versions ON clips.id = clip_id WHERE missing = 0",
    ).map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

/// Finds a clip's id by exact path, if indexed.
pub fn clip_id_by_path(conn: &Connection, path: &str) -> Result<Option<i64>, String> {
    conn.query_row("SELECT id FROM clips WHERE path = ?1", params![path], |r| {
        r.get(0)
    })
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn clip_index_fields(
    conn: &Connection,
    path: &str,
) -> Result<Option<(i64, String, bool, i64)>, String> {
    conn.query_row(
        "SELECT id, display_name, favorite, added_at FROM clips WHERE path = ?1",
        [path],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn clip_folder_names(conn: &Connection, clip_id: i64) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM folders JOIN clip_folders ON folder_id = folders.id
                  WHERE clip_id = ?1 ORDER BY name COLLATE NOCASE",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([clip_id], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn preserve_local_clip(conn: &Connection, path: &str) -> Result<(), String> {
    let updated = conn
        .execute(
            "UPDATE clips SET preserve_local = 1 WHERE path = ?1",
            [path],
        )
        .map_err(|e| e.to_string())?;
    if updated != 1 {
        return Err("The library entry changed. Select the clip again.".into());
    }
    Ok(())
}

pub(crate) fn record_sync_conflict(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT OR IGNORE INTO sync_conflicts VALUES (?1, ?2)",
        params![identity, name],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn has_sync_conflict(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_conflicts WHERE identity = ?1 AND name = ?2)",
        params![identity, name],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn clear_sync_conflict(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_conflicts WHERE identity = ?1 AND name = ?2",
        params![identity, name],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn exclusion(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<Option<bool>, String> {
    conn.query_row(
        "SELECT pending FROM sync_exclusions WHERE identity = ?1 AND name = ?2",
        params![identity, name],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn publication_pending(conn: &Connection, path: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM bundle_imports, json_each(publications)
            WHERE json_extract(json_each.value, '$.target') = ?1)
         OR EXISTS(SELECT 1 FROM pending_trims WHERE path = ?1)
         OR EXISTS(SELECT 1 FROM clip_deletions WHERE path = ?1)
         OR EXISTS(SELECT 1 FROM local_replacements WHERE source = ?1)",
        [path],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn sync_version_matches(
    conn: &Connection,
    identity: &str,
    path: &str,
    size: u64,
    mtime: i64,
) -> Result<bool, String> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sync_versions WHERE identity = ?1 AND path = ?2 AND size_bytes = ?3 AND mtime = ?4)",
        params![identity, path, size, mtime], |row| row.get(0)).map_err(|e| e.to_string())
}

pub(crate) fn has_recorded_remote_name(
    conn: &Connection,
    identity: &str,
    name: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_versions WHERE identity = ?1 AND remote_name = ?2)",
        params![identity, name],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn record_verified_oauth_target(
    conn: &Connection,
    identity: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT OR IGNORE INTO verified_sync_targets VALUES (?1)",
        [identity],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn verified_oauth_targets(conn: &Connection) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare("SELECT identity FROM verified_sync_targets")
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn quarantined_sync_name(conn: &Connection, name: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM quarantined_sync_exclusions WHERE name = ?1)
             OR EXISTS(SELECT 1 FROM quarantined_sync_conflicts WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn pending_deletions(conn: &Connection, identity: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sync_exclusions WHERE identity = ?1 AND pending = 1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([identity], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn set_exclusion(
    conn: &Connection,
    identity: &str,
    name: &str,
    pending: bool,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO sync_exclusions VALUES (?1, ?2, ?3)
         ON CONFLICT(identity, name) DO UPDATE SET pending = excluded.pending",
        params![identity, name, pending],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn clear_exclusion(conn: &Connection, identity: &str, name: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_exclusions WHERE identity = ?1 AND name = ?2 AND pending = 0",
        params![identity, name],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn mark_index_dirty(conn: &Connection) -> Result<(), String> {
    conn.execute("UPDATE index_revision SET value = value + 1", [])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub(crate) fn dirty_revision(conn: &Connection, identity: &str) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT value FROM index_revision WHERE value > COALESCE(
            (SELECT revision FROM index_uploaded WHERE identity = ?1), 0
        )",
        [identity],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn last_index_snapshot(
    conn: &Connection,
    identity: &str,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT snapshot FROM index_local_snapshot WHERE identity = ?1",
        [identity],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn store_index_snapshot(
    conn: &Connection,
    identity: &str,
    snapshot: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO index_local_snapshot VALUES (?1, ?2)
         ON CONFLICT(identity) DO UPDATE SET snapshot = excluded.snapshot",
        params![identity, snapshot],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn acknowledge_index(
    conn: &Connection,
    identity: &str,
    revision: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO index_uploaded VALUES (?1, ?2)
         ON CONFLICT(identity) DO UPDATE SET revision = MAX(revision, excluded.revision)",
        params![identity, revision],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn should_preserve_local(conn: &Connection, path: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM clips WHERE path = ?1 AND preserve_local = 1)
         OR EXISTS(SELECT 1 FROM trim_originals WHERE path = ?1)
         OR EXISTS(SELECT 1 FROM pending_trims WHERE path = ?1)",
        [path],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// Finds a folder's id by exact name, if it exists.
pub fn folder_id_by_name(conn: &Connection, name: &str) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT id FROM folders WHERE name = ?1",
        params![name],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

/// Summary of a library import (spec §4.6).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportStats {
    pub added: usize,
    pub missing: usize,
    pub folders: usize,
    pub renamed: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct BundleEntry {
    pub clip_path: String,
    pub digest: Option<String>,
    pub original_path: Option<String>,
    pub original_digest: Option<String>,
}

pub fn export_index(
    src: &Connection,
    dest_path: &Path,
    root: &str,
) -> Result<Vec<(String, String)>, String> {
    export_bundle_index(src, dest_path, root, false)
}

/// The portable map lives in the same SQLite snapshot as the rows and folder links.
pub(crate) fn export_bundle_index(
    src: &Connection,
    dest_path: &Path,
    root: &str,
    include_files: bool,
) -> Result<Vec<(String, String)>, String> {
    let source = src.unchecked_transaction().map_err(|e| e.to_string())?;
    let clips = list_clips(&source)?;
    let memberships = read_memberships(&source)?;
    let folders = {
        let mut stmt = source
            .prepare("SELECT id, name, created_at FROM folders")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let clip_fields = {
        let mut stmt = source
            .prepare("SELECT id, file_mtime, preserve_local FROM clips")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    (r.get::<_, Option<i64>>(1)?, r.get::<_, bool>(2)?),
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<HashMap<_, _>, _>>()
            .map_err(|e| e.to_string())?
    };
    source.commit().map_err(|e| e.to_string())?;

    let dest = open_portable_db(dest_path)?;
    dest.execute_batch(
        "CREATE TABLE bundle_format (version INTEGER NOT NULL);
         INSERT INTO bundle_format VALUES (1);
         CREATE TABLE bundle_media (
            clip_id INTEGER PRIMARY KEY,
            clip_path TEXT NOT NULL UNIQUE,
            digest TEXT,
            original_path TEXT UNIQUE,
            original_digest TEXT
         );",
    )
    .map_err(|e| e.to_string())?;
    let tx = dest.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut occupied = HashSet::new();
    let mut directories = HashMap::new();
    for c in clips {
        let rel = crate::bundle::relativize_path(&c.path, root);
        let rel = crate::bundle::safe_relative(&rel)
            .ok()
            .filter(|rel| {
                let top = rel.split('/').next().unwrap_or("").to_ascii_lowercase();
                !matches!(top.as_str(), "_external" | "_originals")
                    && !occupied.contains(&rel.to_lowercase())
                    && !directories.contains_key(&rel.to_lowercase())
                    && Path::new(rel).ancestors().skip(1).all(|p| {
                        let exact = p.to_string_lossy().replace('\\', "/");
                        let key = exact.to_lowercase();
                        !occupied.contains(&key)
                            && directories.get(&key).is_none_or(|value| value == &exact)
                    })
            })
            .unwrap_or_else(|| crate::bundle::portable_name(c.id, &c.path));
        occupied.insert(rel.to_lowercase());
        for dir in Path::new(&rel).ancestors().skip(1) {
            let exact = dir.to_string_lossy().replace('\\', "/");
            directories.insert(exact.to_lowercase(), exact);
        }

        let (file_mtime, preserve_local) = clip_fields[&c.id];
        let digest = if include_files {
            Some(
                crate::reversible_trim::fingerprint(Path::new(&c.path))
                    .map_err(|e| format!("{}: {e}", c.path))?,
            )
        } else {
            None
        };
        let original = match &digest {
            Some(digest) => crate::reversible_trim::verified_original(src, &c.path, digest)?,
            None => None,
        };
        let original_path = original
            .as_ref()
            .map(|_| format!("_originals/{}/original.snippit-backup", c.id));
        tx.execute(
            "INSERT INTO clips
                (id, path, display_name, duration_secs, width, height, container,
                 video_codec, audio_track_count, thumbnail_path, favorite, missing, added_at,
                 captured_at, file_mtime, preserve_local)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, 0, ?11, ?12, ?13, ?14)",
            params![
                c.id,
                rel,
                c.display_name,
                c.duration_secs,
                c.width,
                c.height,
                c.container,
                c.video_codec,
                c.audio_track_count,
                c.favorite,
                c.added_at,
                c.captured_at,
                file_mtime,
                preserve_local
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO bundle_media VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                c.id,
                rel,
                digest,
                original_path,
                original.as_ref().map(|o| &o.original_digest)
            ],
        )
        .map_err(|e| e.to_string())?;
        files.push((rel, c.path));
        if let (Some(path), Some(original)) = (original_path, original) {
            files.push((path, original.backup.to_string_lossy().into_owned()));
        }
    }
    for (id, name, created_at) in folders {
        tx.execute(
            "INSERT INTO folders (id, name, created_at) VALUES (?1, ?2, ?3)",
            params![id, name, created_at],
        )
        .map_err(|e| e.to_string())?;
    }
    for (clip_id, folder_id) in memberships {
        tx.execute(
            "INSERT INTO clip_folders VALUES (?1, ?2)",
            params![clip_id, folder_id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(files)
}

pub(crate) fn bundle_manifest(
    conn: &Connection,
) -> Result<Option<HashMap<i64, BundleEntry>>, String> {
    let versioned: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'bundle_format' AND type = 'table')",
        [], |r| r.get(0),
    ).map_err(|e| e.to_string())?;
    if !versioned {
        return Ok(None);
    }
    let version: i64 = conn
        .query_row("SELECT version FROM bundle_format", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if version != 1 {
        return Err(format!("Unsupported library bundle version {version}."));
    }
    let mut stmt = conn
        .prepare(
            "SELECT clip_id, clip_path, digest, original_path, original_digest FROM bundle_media",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                BundleEntry {
                    clip_path: row.get(1)?,
                    digest: row.get(2)?,
                    original_path: row.get(3)?,
                    original_digest: row.get(4)?,
                },
            ))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Imports a bundle's index into this library (spec §4.6). Clip paths are
/// re-rooted under `new_root`; a clip whose file isn't found there is flagged
/// `missing` (reusing the missing-clip system). Folders are merged by name and
/// memberships carried over. With `replace`, the existing library is cleared
/// first; otherwise clips already present (by path) are left untouched.
pub fn import_index(
    dest: &Connection,
    bundle: &Connection,
    new_root: &str,
    replace: bool,
) -> Result<ImportStats, String> {
    let mut mapped = HashMap::new();
    for clip in list_clips(bundle)? {
        let relative = crate::bundle::safe_relative(&clip.path)
            .unwrap_or_else(|_| crate::bundle::portable_name(clip.id, &clip.path));
        let path = Path::new(new_root).join(relative);
        mapped.insert(
            clip.id,
            ImportedClip {
                missing: !path.is_file(),
                path: path.to_string_lossy().into_owned(),
                original: None,
            },
        );
    }
    let tx = dest.unchecked_transaction().map_err(|e| e.to_string())?;
    let result = import_mapped_index(&tx, bundle, replace, &mapped)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(result)
}

pub(crate) struct ImportedClip {
    pub path: String,
    pub missing: bool,
    pub original: Option<crate::reversible_trim::Original>,
}

pub(crate) fn import_mapped_index(
    dest: &Connection,
    bundle: &Connection,
    replace: bool,
    mapped: &HashMap<i64, ImportedClip>,
) -> Result<ImportStats, String> {
    if replace {
        dest.execute_batch(
            "DELETE FROM clip_folders; DELETE FROM folders; DELETE FROM clips; UPDATE trim_originals SET clip_id = NULL;",
        )
        .map_err(|e| e.to_string())?;
    }

    let mut folder_map: HashMap<i64, i64> = HashMap::new();
    let mut folders_added = 0;
    for f in list_folders(bundle)? {
        let dest_id = match folder_id_by_name(dest, &f.name)? {
            Some(id) => id,
            None => {
                folders_added += 1;
                create_folder(dest, &f.name)?.id
            }
        };
        folder_map.insert(f.id, dest_id);
    }

    // Snapshot existing clips by path once, instead of a SELECT per bundle clip,
    // and keep it updated as we insert so intra-bundle duplicate paths still merge.
    let mut existing_by_path: HashMap<String, i64> = list_clips(dest)?
        .into_iter()
        .map(|c| (c.path, c.id))
        .collect();
    let mut clip_map: HashMap<i64, i64> = HashMap::new();
    let mut added = 0;
    let mut missing = 0;
    for c in list_clips(bundle)? {
        let target = mapped
            .get(&c.id)
            .ok_or("Bundle clip is missing its path mapping.")?;
        let abs = &target.path;
        let dest_id = match existing_by_path.get(abs) {
            Some(&id) => id, // merge: keep the existing clip
            None => {
                let is_missing = target.missing;
                let (file_mtime, preserve_local): (Option<i64>, bool) = bundle
                    .query_row(
                        "SELECT file_mtime, preserve_local FROM clips WHERE id = ?1",
                        [c.id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| e.to_string())?;
                dest.execute(
                    "INSERT INTO clips
                        (path, display_name, duration_secs, width, height, container,
                         video_codec, audio_track_count, thumbnail_path, favorite, missing, added_at,
                         captured_at, file_mtime, preserve_local)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        abs, c.display_name, c.duration_secs, c.width as i64, c.height as i64,
                        c.container, c.video_codec, c.audio_track_count as i64, c.favorite as i64,
                        is_missing, c.added_at, c.captured_at, file_mtime, preserve_local || target.original.is_some()
                    ],
                )
                .map_err(|e| e.to_string())?;
                added += 1;
                if is_missing {
                    missing += 1;
                }
                let id = dest.last_insert_rowid();
                existing_by_path.insert(abs.clone(), id);
                id
            }
        };
        if let Some(original) = &target.original {
            crate::reversible_trim::register_original(dest, abs, dest_id, original)?;
        }
        clip_map.insert(c.id, dest_id);
    }

    for (clip_id, folder_id) in read_memberships(bundle)? {
        if let (Some(&dc), Some(&df)) = (clip_map.get(&clip_id), folder_map.get(&folder_id)) {
            add_clip_to_folder(dest, dc, df)?;
        }
    }

    Ok(ImportStats {
        added,
        missing,
        folders: folders_added,
        renamed: 0,
        skipped: mapped.len() - added,
    })
}

fn read_memberships(conn: &Connection) -> Result<Vec<(i64, i64)>, String> {
    let mut stmt = conn
        .prepare("SELECT clip_id, folder_id FROM clip_folders")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Creates a new virtual folder and returns it. Fails if the name is already
/// taken (folder names are unique).
pub fn create_folder(conn: &Connection, name: &str) -> Result<Folder, String> {
    conn.execute(
        "INSERT INTO folders (name, created_at) VALUES (?1, ?2)",
        params![name, now_unix()],
    )
    .map_err(|e| e.to_string())?;
    Ok(Folder {
        id: conn.last_insert_rowid(),
        name: name.to_string(),
    })
}

/// Lists all virtual folders, ordered alphabetically by name.
pub fn list_folders(conn: &Connection) -> Result<Vec<Folder>, String> {
    let mut stmt = conn
        .prepare("SELECT id, name FROM folders ORDER BY name COLLATE NOCASE")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok(Folder {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Deletes a virtual folder and all of its clip memberships. The clips
/// themselves are untouched (they simply revert to unsorted).
pub fn delete_folder(conn: &Connection, folder_id: i64) -> Result<(), String> {
    conn.execute(
        "DELETE FROM clip_folders WHERE folder_id = ?1",
        params![folder_id],
    )
    .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM folders WHERE id = ?1", params![folder_id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Adds a clip to a folder. Idempotent — re-adding an existing membership is a
/// no-op (a clip may belong to many folders at once).
pub fn add_clip_to_folder(conn: &Connection, clip_id: i64, folder_id: i64) -> Result<(), String> {
    conn.execute(
        "INSERT OR IGNORE INTO clip_folders (clip_id, folder_id) VALUES (?1, ?2)",
        params![clip_id, folder_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Detaches a clip from a single folder, leaving its other memberships intact.
pub fn remove_clip_from_folder(
    conn: &Connection,
    clip_id: i64,
    folder_id: i64,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM clip_folders WHERE clip_id = ?1 AND folder_id = ?2",
        params![clip_id, folder_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Lists the clips that belong to a given folder, most recently captured first.
pub fn list_clips_in_folder(conn: &Connection, folder_id: i64) -> Result<Vec<ClipRow>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM clips
             JOIN clip_folders ON clip_folders.clip_id = clips.id
             WHERE clip_folders.folder_id = ?1
             {}",
            select_cols(),
            order_newest_captured()
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![folder_id], row_from)
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Lists clips that are not in any folder — the "Unsorted" view (spec §4.2),
/// most recently captured first.
pub fn list_unsorted_clips(conn: &Connection) -> Result<Vec<ClipRow>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM clips
             WHERE id NOT IN (SELECT clip_id FROM clip_folders)
             {}",
            select_cols(),
            order_newest_captured()
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], row_from)
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub fn sync_state_upsert(
    conn: &Connection,
    identity: &str,
    path: &str,
    size_bytes: u64,
    mtime: i64,
    remote_name: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO sync_versions (identity, path, size_bytes, mtime, remote_name, uploaded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(identity, path) DO UPDATE SET
           size_bytes = ?3, mtime = ?4, remote_name = ?5, uploaded_at = ?6",
        params![
            identity,
            path,
            size_bytes as i64,
            mtime,
            remote_name,
            now_unix()
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn sync_state_list(conn: &Connection, identity: &str) -> Result<Vec<SyncRow>, String> {
    let mut stmt = conn
        .prepare("SELECT path, size_bytes, mtime, remote_name, uploaded_at FROM sync_versions WHERE identity = ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([identity], |r| {
            Ok(SyncRow {
                path: r.get(0)?,
                size_bytes: r.get::<_, i64>(1)?.max(0) as u64,
                mtime: r.get(2)?,
                remote_name: r.get(3)?,
                uploaded_at: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub fn sync_state_remove(conn: &Connection, path: &str) -> Result<(), String> {
    conn.execute("DELETE FROM sync_versions WHERE path = ?1", params![path])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn sync_state_remove_by_remote_name(
    conn: &Connection,
    identity: &str,
    remote_name: &str,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_versions WHERE identity = ?1 AND remote_name = ?2",
        params![identity, remote_name],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{AudioTrack, ClipMeta};
    use rusqlite::Connection;

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn
    }

    fn sample_meta() -> ClipMeta {
        ClipMeta {
            duration_secs: 12.5,
            width: 1920,
            height: 1080,
            container: "mov,mp4".into(),
            video_codec: "h264".into(),
            audio_tracks: vec![
                AudioTrack {
                    index: 1,
                    codec: "aac".into(),
                    channels: 2,
                    language: Some("eng".into()),
                },
                AudioTrack {
                    index: 2,
                    codec: "aac".into(),
                    channels: 2,
                    language: None,
                },
            ],
            captured_at: None,
            file_mtime: None,
        }
    }

    #[test]
    fn server_deletion_exclusions_survive_reopen_and_are_scoped_by_remote() {
        let path = std::env::temp_dir().join(format!("sync-test-{}.db", uuid::Uuid::new_v4()));
        let conn = open_db(&path).unwrap();
        set_exclusion(&conn, "sftp:fixture-a", "clip.mp4", true).unwrap();
        assert_eq!(
            pending_deletions(&conn, "sftp:fixture-a").unwrap(),
            ["clip.mp4"]
        );
        clear_exclusion(&conn, "sftp:fixture-a", "clip.mp4").unwrap();
        assert!(exclusion(&conn, "sftp:fixture-a", "clip.mp4")
            .unwrap()
            .unwrap());
        set_exclusion(&conn, "sftp:fixture-a", "clip.mp4", false).unwrap();
        drop(conn);
        let conn = open_db(&path).unwrap();
        assert_eq!(
            exclusion(&conn, "sftp:fixture-b", "clip.mp4").unwrap(),
            None
        );
        let state = exclusion(&conn, "sftp:fixture-a", "clip.mp4").unwrap();
        assert!(!crate::sync::may_upload(state, false));
        assert!(crate::sync::may_upload(state, true));
        clear_exclusion(&conn, "sftp:fixture-a", "clip.mp4").unwrap();
        assert!(crate::sync::may_upload(
            exclusion(&conn, "sftp:fixture-a", "clip.mp4").unwrap(),
            false
        ));
        drop(conn);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn metadata_revision_acknowledges_only_the_snapshot_sent() {
        let conn = mem_db();
        let row = upsert_clip(&conn, "/clips/a.mp4", &sample_meta(), None).unwrap();
        let first = dirty_revision(&conn, "remote-a").unwrap().unwrap();
        acknowledge_index(&conn, "remote-a", first).unwrap();
        assert_eq!(dirty_revision(&conn, "remote-a").unwrap(), None);
        rename_clip(&conn, row.id, "Game").unwrap();
        let second = dirty_revision(&conn, "remote-a").unwrap().unwrap();
        set_favorite(&conn, row.id, true).unwrap();
        let folder = create_folder(&conn, "Group").unwrap();
        add_clip_to_folder(&conn, row.id, folder.id).unwrap();
        acknowledge_index(&conn, "remote-a", second).unwrap();
        assert!(dirty_revision(&conn, "remote-a").unwrap().unwrap() > second);
        assert!(dirty_revision(&conn, "remote-b").unwrap().is_some());
        assert!(sync_state_list(&conn, "sftp:fixture").unwrap().is_empty());
    }

    #[test]
    fn init_db_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        init_db(&conn).unwrap(); // second call must not error
        assert_eq!(list_clips(&conn).unwrap().len(), 0);
    }

    #[test]
    fn upsert_inserts_a_clip_with_defaults() {
        let conn = mem_db();
        let row = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        assert_eq!(row.path, "/vids/a.mp4");
        assert_eq!(row.display_name, "a.mp4"); // defaults to filename
        assert!((row.duration_secs - 12.5).abs() < 1e-9);
        assert_eq!(row.width, 1920);
        assert_eq!(row.height, 1080);
        assert_eq!(row.audio_track_count, 2);
        assert!(!row.favorite);
        assert!(!row.missing);
        assert_eq!(row.thumbnail_path, None);
        assert!(row.id > 0);
    }

    #[test]
    fn upsert_is_unique_by_path_and_updates_metadata() {
        let conn = mem_db();
        let first = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        let mut m2 = sample_meta();
        m2.width = 1280;
        m2.height = 720;
        let second = upsert_clip(&conn, "/vids/a.mp4", &m2, Some("/cache/a.jpg")).unwrap();
        assert_eq!(list_clips(&conn).unwrap().len(), 1); // no duplicate row
        assert_eq!(second.id, first.id); // same row id preserved
        assert_eq!(second.width, 1280);
        assert_eq!(second.thumbnail_path.as_deref(), Some("/cache/a.jpg"));
    }

    #[test]
    fn upsert_preserves_user_fields_favorite_and_display_name() {
        let conn = mem_db();
        let row = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        set_favorite(&conn, row.id, true).unwrap();
        rename_clip(&conn, row.id, "My Best Frag").unwrap();
        // Re-ingest (e.g. a watcher re-probe) must NOT clobber user-set fields.
        let reingested = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        assert!(reingested.favorite);
        assert_eq!(reingested.display_name, "My Best Frag");
    }

    #[test]
    fn upsert_preserves_existing_thumbnail_when_reingested_without_one() {
        let conn = mem_db();
        upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), Some("/cache/a.jpg")).unwrap();
        let reingested = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        assert_eq!(reingested.thumbnail_path.as_deref(), Some("/cache/a.jpg"));
    }

    #[test]
    fn list_clips_returns_newest_first() {
        let conn = mem_db();
        upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/vids/b.mp4", &sample_meta(), None).unwrap();
        let clips = list_clips(&conn).unwrap();
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].path, "/vids/b.mp4"); // equal capture keys → id DESC tie-break
        assert_eq!(clips[1].path, "/vids/a.mp4");
    }

    /// Metadata with an explicit capture time (and mtime), for ordering tests.
    fn meta_captured_at(captured_at: Option<i64>, file_mtime: Option<i64>) -> ClipMeta {
        ClipMeta {
            captured_at,
            file_mtime,
            ..sample_meta()
        }
    }

    /// Reads a raw column the public `ClipRow` doesn't expose.
    fn raw_file_mtime(conn: &Connection, path: &str) -> Option<i64> {
        conn.query_row(
            "SELECT file_mtime FROM clips WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn list_clips_orders_by_capture_time_not_insertion_order() {
        let conn = mem_db();
        // Ingested in this order: newest capture first, then the oldest. Under the
        // old `ORDER BY id DESC` the last-inserted clip led; capture order must win.
        upsert_clip(
            &conn,
            "/vids/recent.mp4",
            &meta_captured_at(Some(1_700), None),
            None,
        )
        .unwrap();
        upsert_clip(
            &conn,
            "/vids/old.mp4",
            &meta_captured_at(Some(100), None),
            None,
        )
        .unwrap();
        upsert_clip(
            &conn,
            "/vids/mid.mp4",
            &meta_captured_at(Some(900), None),
            None,
        )
        .unwrap();

        let paths: Vec<String> = list_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(
            paths,
            ["/vids/recent.mp4", "/vids/mid.mp4", "/vids/old.mp4"]
        );
    }

    #[test]
    fn clips_without_capture_metadata_fall_back_to_file_mtime() {
        let conn = mem_db();
        // A screen recorder that writes no `creation_time`: mtime breaks the tie
        // against clips that do carry one, instead of sinking to the bottom.
        upsert_clip(
            &conn,
            "/vids/tagged.mp4",
            &meta_captured_at(Some(500), Some(500)),
            None,
        )
        .unwrap();
        upsert_clip(
            &conn,
            "/vids/untagged.mp4",
            &meta_captured_at(None, Some(800)),
            None,
        )
        .unwrap();
        upsert_clip(
            &conn,
            "/vids/old_untagged.mp4",
            &meta_captured_at(None, Some(200)),
            None,
        )
        .unwrap();

        let rows = list_clips(&conn).unwrap();
        let paths: Vec<&str> = rows.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/vids/untagged.mp4",
                "/vids/tagged.mp4",
                "/vids/old_untagged.mp4"
            ]
        );
        // The reported sort key is always present, whatever the sources were.
        assert_eq!(rows[0].effective_captured_at, 800);
        assert_eq!(rows[0].captured_at, None);
        assert_eq!(rows[1].effective_captured_at, 500);
        assert_eq!(rows[1].captured_at, Some(500));
    }

    #[test]
    fn clips_with_neither_capture_time_nor_mtime_still_order_deterministically() {
        let conn = mem_db();
        // Both fallbacks unavailable (e.g. the file vanished before the stat):
        // `added_at` keeps the sort total rather than emitting NULLs.
        upsert_clip(&conn, "/vids/a.mp4", &meta_captured_at(None, None), None).unwrap();
        upsert_clip(&conn, "/vids/b.mp4", &meta_captured_at(None, None), None).unwrap();

        let rows = list_clips(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.effective_captured_at > 0));
        assert_eq!(rows[0].path, "/vids/b.mp4"); // ties fall back to id DESC
    }

    #[test]
    fn reingesting_without_a_capture_tag_keeps_the_stored_one() {
        let conn = mem_db();
        upsert_clip(
            &conn,
            "/vids/a.mp4",
            &meta_captured_at(Some(1_234), Some(9_000)),
            None,
        )
        .unwrap();
        // A later re-probe that can't read the tags must not erase what we knew —
        // otherwise the clip would silently jump to the top of the library.
        let again = upsert_clip(
            &conn,
            "/vids/a.mp4",
            &meta_captured_at(None, Some(9_500)),
            None,
        )
        .unwrap();
        assert_eq!(again.captured_at, Some(1_234));
        assert_eq!(raw_file_mtime(&conn, "/vids/a.mp4"), Some(9_000));
    }

    #[test]
    fn a_newer_capture_replaces_the_stored_one() {
        let conn = mem_db();
        upsert_clip(
            &conn,
            "/vids/a.mp4",
            &meta_captured_at(Some(1_234), None),
            None,
        )
        .unwrap();
        let again = upsert_clip(
            &conn,
            "/vids/a.mp4",
            &meta_captured_at(Some(5_678), None),
            None,
        )
        .unwrap();
        assert_eq!(again.captured_at, Some(5_678));
    }

    #[test]
    fn folder_and_unsorted_views_share_the_capture_order() {
        let conn = mem_db();
        let folder = create_folder(&conn, "Game").unwrap();
        upsert_clip(
            &conn,
            "/vids/recent.mp4",
            &meta_captured_at(Some(1_700), None),
            None,
        )
        .unwrap();
        upsert_clip(
            &conn,
            "/vids/old.mp4",
            &meta_captured_at(Some(100), None),
            None,
        )
        .unwrap();
        upsert_clip(
            &conn,
            "/vids/mid.mp4",
            &meta_captured_at(Some(900), None),
            None,
        )
        .unwrap();
        let old = list_clips(&conn)
            .unwrap()
            .into_iter()
            .find(|c| c.path == "/vids/old.mp4")
            .unwrap();
        add_clip_to_folder(&conn, old.id, folder.id).unwrap();

        let unsorted: Vec<String> = list_unsorted_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(unsorted, ["/vids/recent.mp4", "/vids/mid.mp4"]);

        let in_folder: Vec<String> = list_clips_in_folder(&conn, folder.id)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(in_folder, ["/vids/old.mp4"]);
    }

    #[test]
    fn init_db_migrates_a_pre_capture_time_database() {
        // A database created before this feature has no captured_at/file_mtime
        // columns; init_db must add them and keep the existing rows usable.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE clips (
                id                INTEGER PRIMARY KEY,
                path              TEXT NOT NULL UNIQUE,
                display_name      TEXT NOT NULL,
                duration_secs     REAL NOT NULL,
                width             INTEGER NOT NULL,
                height            INTEGER NOT NULL,
                container         TEXT NOT NULL,
                video_codec       TEXT NOT NULL,
                audio_track_count INTEGER NOT NULL,
                thumbnail_path    TEXT,
                favorite          INTEGER NOT NULL DEFAULT 0,
                missing           INTEGER NOT NULL DEFAULT 0,
                added_at          INTEGER NOT NULL
            );
            INSERT INTO clips
                (path, display_name, duration_secs, width, height, container,
                 video_codec, audio_track_count, thumbnail_path, favorite, missing, added_at)
            VALUES ('/vids/legacy.mp4', 'legacy.mp4', 5.0, 640, 480, 'mp4', 'h264', 0, NULL, 1, 0, 42);",
        )
        .unwrap();

        init_db(&conn).unwrap(); // must migrate, not error
        init_db(&conn).unwrap(); // and stay idempotent

        let rows = list_clips(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/vids/legacy.mp4");
        assert!(
            rows[0].favorite,
            "existing user data survives the migration"
        );
        assert_eq!(rows[0].captured_at, None);
        // The file does not exist on disk, so the backfill leaves file_mtime NULL
        // and added_at keeps the ordering total.
        assert_eq!(raw_file_mtime(&conn, "/vids/legacy.mp4"), None);
        assert_eq!(rows[0].effective_captured_at, 42);
    }

    /// A database with the current schema but the capture-time columns removed —
    /// i.e. what an upgrade from the previous release actually opens.
    fn legacy_db_with_one_clip(dir: &std::path::Path, clip: &str) -> std::path::PathBuf {
        let db = dir.join("library.db");
        std::fs::remove_file(&db).ok();
        {
            let conn = open_db(&db).unwrap();
            conn.execute_batch(
                "DROP INDEX clips_captured_at;
                 ALTER TABLE clips DROP COLUMN captured_at;
                 ALTER TABLE clips DROP COLUMN file_mtime;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO clips
                    (path, display_name, duration_secs, width, height, container,
                     video_codec, audio_track_count, thumbnail_path, favorite, missing, added_at)
                 VALUES (?1, 'clip.mp4', 1.0, 8, 8, 'mp4', 'h264', 0, NULL, 0, 0, 42)",
                params![clip],
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn migration_backfills_file_mtime_from_the_file_on_disk() {
        // The fallback sort key for a metadata-less clip has to survive the
        // upgrade, otherwise that clip silently sorts by `added_at`.
        let dir = std::env::temp_dir().join(format!("snippit_mig_mtime_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"x").unwrap();
        let clip_str = clip.to_string_lossy().to_string();
        let db = legacy_db_with_one_clip(&dir, &clip_str);

        let conn = Connection::open(&db).unwrap();
        init_db(&conn).unwrap();

        let expected = file_mtime_unix(&clip_str).expect("the file exists");
        assert_eq!(raw_file_mtime(&conn, &clip_str), Some(expected));
        let rows = list_clips(&conn).unwrap();
        assert_eq!(rows[0].captured_at, None);
        assert_eq!(
            rows[0].effective_captured_at, expected,
            "ordering uses the backfilled mtime, not added_at"
        );
        init_db(&conn).unwrap(); // idempotent

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_migration_leaves_no_half_applied_schema_and_can_be_retried() {
        // Regression: the column adds and the backfill must commit together. If a
        // crash could leave the columns behind without the backfill, every later
        // init_db would skip the guarded block and those clips would keep sorting
        // by `added_at` forever. A trigger aborts the backfill's UPDATE after both
        // ALTERs have run, which is the worst possible moment.
        let dir = std::env::temp_dir().join(format!("snippit_mig_atomic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"x").unwrap();
        let clip_str = clip.to_string_lossy().to_string();
        let db = legacy_db_with_one_clip(&dir, &clip_str);

        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER block_updates BEFORE UPDATE ON clips
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
        let err = init_db(&conn).expect_err("the aborted backfill fails the migration");
        assert!(
            err.contains("blocked"),
            "expected the trigger's error, got: {err}"
        );

        let columns: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT name FROM pragma_table_info('clips')")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert!(
            !columns
                .iter()
                .any(|c| c == "captured_at" || c == "file_mtime"),
            "a failed migration must not commit the ALTERs alone: {columns:?}"
        );

        conn.execute_batch("DROP TRIGGER block_updates").unwrap();
        init_db(&conn).unwrap(); // the retry does the whole job
        assert_eq!(raw_file_mtime(&conn, &clip_str), file_mtime_unix(&clip_str));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_clip_deletes_only_the_index_row() {
        let conn = mem_db();
        let row = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/vids/b.mp4", &sample_meta(), None).unwrap();
        remove_clip(&conn, row.id).unwrap();
        let clips = list_clips(&conn).unwrap();
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].path, "/vids/b.mp4");
    }

    #[test]
    fn deletion_requires_the_confirmed_library_entry_and_clears_related_rows() {
        let conn = mem_db();
        let file = std::env::temp_dir().join(format!("{}.mp4", uuid::Uuid::new_v4()));
        let path = file.to_str().unwrap();
        std::fs::write(&file, b"video").unwrap();
        assert!(delete_clip_file(&conn, 1, path, "").is_err());
        let row = upsert_clip(&conn, path, &sample_meta(), None).unwrap();
        let folder = create_folder(&conn, "Games").unwrap();
        add_clip_to_folder(&conn, row.id, folder.id).unwrap();
        sync_state_upsert(&conn, "sftp:fixture", path, 5, 1, "clip.mp4").unwrap();
        assert!(delete_clip_file(&conn, row.id + 1, path, "").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"video");
        let digest = crate::reversible_trim::fingerprint(Path::new(path)).unwrap();
        delete_clip_file(&conn, row.id, path, &digest).unwrap();
        assert!(!file.exists());
        assert!(list_clips(&conn).unwrap().is_empty());
        assert!(list_clips_in_folder(&conn, folder.id).unwrap().is_empty());
        assert!(sync_state_list(&conn, "sftp:fixture").unwrap().is_empty());
        assert!(!was_removed(&conn, path).unwrap());
    }

    #[test]
    fn confirmed_delete_leaves_a_replacement_at_the_same_path() {
        use crate::reversible_trim::{check_delete_recording, DeleteCheck};
        let conn = mem_db();
        let file = std::env::temp_dir().join(format!("{}.mp4", uuid::Uuid::new_v4()));
        let path = file.to_str().unwrap();
        std::fs::write(&file, b"recording reviewed in dialog").unwrap();
        let row = upsert_clip(&conn, path, &sample_meta(), None).unwrap();
        let DeleteCheck::Present {
            digest,
            original: None,
        } = check_delete_recording(&conn, path).unwrap()
        else {
            panic!("recording should be ready for confirmation");
        };
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, b"replacement recording").unwrap();
        assert!(delete_clip_file(&conn, row.id, path, &digest).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"replacement recording");
        assert_eq!(clip_id_by_path(&conn, path).unwrap(), Some(row.id));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_missing_managed_row_can_be_removed_only_while_absent() {
        use crate::reversible_trim::{check_delete_recording, DeleteCheck};
        let conn = mem_db();
        let root = std::env::temp_dir().join(format!("snippit-missing-{}", uuid::Uuid::new_v4()));
        let folder = root.join("Clips");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("missing.mp4");
        let path = file.to_str().unwrap();
        let row = upsert_clip(&conn, path, &sample_meta(), None).unwrap();
        assert!(matches!(
            check_delete_recording(&conn, path).unwrap(),
            DeleteCheck::Missing
        ));

        std::fs::write(&file, b"new recording").unwrap();
        assert!(remove_missing_clip(&conn, row.id, path).is_err());
        assert_eq!(clip_id_by_path(&conn, path).unwrap(), Some(row.id));
        std::fs::remove_file(&file).unwrap();
        remove_missing_clip(&conn, row.id, path).unwrap();
        assert!(was_removed(&conn, path).unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn metadata_errors_do_not_count_as_missing_clips() {
        let conn = mem_db();
        let parent = std::env::temp_dir().join(format!("snippit-blocked-{}", uuid::Uuid::new_v4()));
        std::fs::write(&parent, b"regular file in place of a directory").unwrap();
        let file = parent.join("recording.mp4");
        let path = file.to_str().unwrap();
        let row = upsert_clip(&conn, path, &sample_meta(), None).unwrap();
        assert!(crate::reversible_trim::check_delete_recording(&conn, path).is_err());
        assert!(remove_missing_clip(&conn, row.id, path).is_err());
        assert_eq!(clip_id_by_path(&conn, path).unwrap(), Some(row.id));
        std::fs::remove_file(&parent).unwrap();
    }

    #[test]
    fn indexed_versions_follow_current_rows_and_drop_on_removal() {
        let conn = mem_db();
        let row = upsert_clip(&conn, "/watched/clip.mp4", &sample_meta(), None).unwrap();
        assert!(indexed_ingest_versions(&conn).unwrap().is_empty());
        remember_ingest_version(&conn, row.id, 12).unwrap();
        let new_path = "/moved/clip.mp4";
        relink_clip_path(&conn, &row.path, new_path).unwrap();
        assert_eq!(
            indexed_ingest_versions(&conn).unwrap().get(new_path),
            Some(&12)
        );
        remove_clip(&conn, row.id).unwrap();
        upsert_clip(&conn, "/watched/new.mp4", &sample_meta(), None).unwrap();
        assert!(indexed_ingest_versions(&conn).unwrap().is_empty());
    }

    #[test]
    fn index_only_removal_suppresses_auto_import_until_added_again() {
        let conn = mem_db();
        let path = "/watched/clip.mp4";
        let row = upsert_clip(&conn, path, &sample_meta(), None).unwrap();
        remove_clip(&conn, row.id).unwrap();
        assert!(was_removed(&conn, path).unwrap());
        upsert_clip(&conn, path, &sample_meta(), None).unwrap();
        assert!(!was_removed(&conn, path).unwrap());
    }

    #[test]
    fn set_favorite_and_rename_persist() {
        let conn = mem_db();
        let row = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        set_favorite(&conn, row.id, true).unwrap();
        rename_clip(&conn, row.id, "Clutch").unwrap();
        let clips = list_clips(&conn).unwrap();
        assert!(clips[0].favorite);
        assert_eq!(clips[0].display_name, "Clutch");
    }

    #[test]
    fn create_folder_returns_row_and_lists_alphabetically() {
        let conn = mem_db();
        let games = create_folder(&conn, "Games").unwrap();
        let apex = create_folder(&conn, "Apex").unwrap();
        assert!(games.id > 0);
        assert_eq!(games.name, "Games");
        let folders = list_folders(&conn).unwrap();
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].name, "Apex"); // sorted by name, not insertion order
        assert_eq!(folders[0].id, apex.id);
        assert_eq!(folders[1].name, "Games");
        assert_eq!(folders[1].id, games.id);
    }

    #[test]
    fn folder_names_are_unique() {
        let conn = mem_db();
        create_folder(&conn, "Dupe").unwrap();
        assert!(create_folder(&conn, "Dupe").is_err());
    }

    #[test]
    fn add_clip_to_folder_is_idempotent_and_filters_listing() {
        let conn = mem_db();
        let a = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        let b = upsert_clip(&conn, "/vids/b.mp4", &sample_meta(), None).unwrap();
        let folder = create_folder(&conn, "Faves").unwrap();
        add_clip_to_folder(&conn, a.id, folder.id).unwrap();
        add_clip_to_folder(&conn, a.id, folder.id).unwrap(); // duplicate is a no-op
        let in_folder = list_clips_in_folder(&conn, folder.id).unwrap();
        assert_eq!(in_folder.len(), 1);
        assert_eq!(in_folder[0].id, a.id);
        // b was never added.
        assert!(!in_folder.iter().any(|c| c.id == b.id));
    }

    #[test]
    fn remove_clip_from_folder_detaches_only_that_membership() {
        let conn = mem_db();
        let a = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        let f1 = create_folder(&conn, "One").unwrap();
        let f2 = create_folder(&conn, "Two").unwrap();
        add_clip_to_folder(&conn, a.id, f1.id).unwrap();
        add_clip_to_folder(&conn, a.id, f2.id).unwrap();
        remove_clip_from_folder(&conn, a.id, f1.id).unwrap();
        assert_eq!(list_clips_in_folder(&conn, f1.id).unwrap().len(), 0);
        assert_eq!(list_clips_in_folder(&conn, f2.id).unwrap().len(), 1);
    }

    #[test]
    fn list_unsorted_returns_clips_in_no_folder() {
        let conn = mem_db();
        let a = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        let b = upsert_clip(&conn, "/vids/b.mp4", &sample_meta(), None).unwrap();
        let folder = create_folder(&conn, "Sorted").unwrap();
        add_clip_to_folder(&conn, a.id, folder.id).unwrap();
        let unsorted = list_unsorted_clips(&conn).unwrap();
        assert_eq!(unsorted.len(), 1);
        assert_eq!(unsorted[0].id, b.id); // only the un-foldered clip
    }

    #[test]
    fn delete_folder_removes_folder_and_memberships_but_keeps_clips() {
        let conn = mem_db();
        let a = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        let folder = create_folder(&conn, "Temp").unwrap();
        add_clip_to_folder(&conn, a.id, folder.id).unwrap();
        delete_folder(&conn, folder.id).unwrap();
        assert_eq!(list_folders(&conn).unwrap().len(), 0);
        // The clip itself survives and becomes unsorted again.
        assert_eq!(list_clips(&conn).unwrap().len(), 1);
        assert_eq!(list_unsorted_clips(&conn).unwrap().len(), 1);
    }

    #[test]
    fn removing_a_clip_also_clears_its_folder_memberships() {
        let conn = mem_db();
        let a = upsert_clip(&conn, "/vids/a.mp4", &sample_meta(), None).unwrap();
        let folder = create_folder(&conn, "Keep").unwrap();
        add_clip_to_folder(&conn, a.id, folder.id).unwrap();
        remove_clip(&conn, a.id).unwrap();
        // No orphaned membership rows left pointing at the deleted clip.
        assert_eq!(list_clips_in_folder(&conn, folder.id).unwrap().len(), 0);
    }

    #[test]
    fn relink_clip_path_updates_a_single_clips_location() {
        let conn = mem_db();
        upsert_clip(&conn, "/old/a.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/old/b.mp4", &sample_meta(), None).unwrap();
        relink_clip_path(&conn, "/old/a.mp4", "/new/a.mp4").unwrap();
        let paths: Vec<String> = list_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert!(paths.contains(&"/new/a.mp4".to_string()));
        assert!(paths.contains(&"/old/b.mp4".to_string())); // untouched
        assert!(!paths.contains(&"/old/a.mp4".to_string()));
    }

    #[test]
    fn relink_clip_prefix_rehomes_every_clip_under_a_moved_root() {
        let conn = mem_db();
        upsert_clip(&conn, "/old/root/a.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/old/root/sub/b.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/elsewhere/c.mp4", &sample_meta(), None).unwrap();
        let n = relink_clip_prefix(&conn, "/old/root", "/new/place").unwrap();
        assert_eq!(n, 2); // only the two under the old root
        let paths: Vec<String> = list_clips(&conn)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert!(paths.contains(&"/new/place/a.mp4".to_string()));
        assert!(paths.contains(&"/new/place/sub/b.mp4".to_string()));
        assert!(paths.contains(&"/elsewhere/c.mp4".to_string())); // outside the root, untouched
    }

    #[test]
    fn bundle_index_gives_extra_folders_distinct_portable_paths() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        upsert_clip(&conn, "/Games/clip.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/Games2/clip.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&conn, "/external/clip.mp4", &sample_meta(), None).unwrap();
        let db = std::env::temp_dir().join(format!("bundle-test-{}.db", uuid::Uuid::new_v4()));
        let files = export_index(&conn, &db, "/Games").unwrap();
        std::fs::remove_file(db).unwrap();
        assert_eq!(files.len(), 3);
        assert!(files
            .iter()
            .any(|(path, source)| path == "clip.mp4" && source == "/Games/clip.mp4"));
        let external: Vec<_> = files
            .iter()
            .filter(|(_, source)| source != "/Games/clip.mp4")
            .collect();
        assert!(external
            .iter()
            .all(|(path, _)| path.starts_with("_external/") && path.ends_with("/clip.mp4")));
        assert_ne!(external[0].0, external[1].0);
    }

    #[test]
    fn lookup_helpers_find_by_path_and_name() {
        let conn = mem_db();
        let a = upsert_clip(&conn, "/v/a.mp4", &sample_meta(), None).unwrap();
        let f = create_folder(&conn, "Faves").unwrap();
        assert_eq!(clip_id_by_path(&conn, "/v/a.mp4").unwrap(), Some(a.id));
        assert_eq!(clip_id_by_path(&conn, "/v/missing.mp4").unwrap(), None);
        assert_eq!(folder_id_by_name(&conn, "Faves").unwrap(), Some(f.id));
        assert_eq!(folder_id_by_name(&conn, "Nope").unwrap(), None);
    }

    #[test]
    fn export_index_relativizes_paths_and_preserves_folders() {
        let src = mem_db();
        let a = upsert_clip(&src, "/root/a.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&src, "/root/sub/b.mp4", &sample_meta(), None).unwrap();
        set_favorite(&src, a.id, true).unwrap();
        let folder = create_folder(&src, "Best").unwrap();
        add_clip_to_folder(&src, a.id, folder.id).unwrap();

        let dir = std::env::temp_dir().join(format!("snippit_expidx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest_db = dir.join("bundle.db");
        let files = export_index(&src, &dest_db, "/root").unwrap();

        // File list pairs relative archive names with the real source paths.
        assert!(files.contains(&("a.mp4".to_string(), "/root/a.mp4".to_string())));
        assert!(files.contains(&("sub/b.mp4".to_string(), "/root/sub/b.mp4".to_string())));

        // The exported DB stores relative paths, favorites, and folder membership.
        let bundle = open_db(&dest_db).unwrap();
        let paths: Vec<String> = list_clips(&bundle)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert!(paths.contains(&"a.mp4".to_string()));
        assert!(paths.contains(&"sub/b.mp4".to_string()));
        assert_eq!(list_folders(&bundle).unwrap().len(), 1);
        let best = folder_id_by_name(&bundle, "Best").unwrap().unwrap();
        assert_eq!(list_clips_in_folder(&bundle, best).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_index_merges_reroots_and_flags_missing() {
        let dir = std::env::temp_dir().join(format!("snippit_impidx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // One real file (found) and one that won't exist (missing) under the new root.
        std::fs::write(dir.join("a.mp4"), b"v").unwrap();

        let bundle = mem_db();
        let ba = upsert_clip(&bundle, "a.mp4", &sample_meta(), None).unwrap();
        upsert_clip(&bundle, "gone.mp4", &sample_meta(), None).unwrap();
        let bf = create_folder(&bundle, "Keep").unwrap();
        add_clip_to_folder(&bundle, ba.id, bf.id).unwrap();

        let dest = mem_db();
        let stats = import_index(&dest, &bundle, dir.to_str().unwrap(), false).unwrap();
        assert_eq!(stats.added, 2);
        assert_eq!(stats.missing, 1); // gone.mp4 not on disk
        assert_eq!(stats.folders, 1);

        let clips = list_clips(&dest).unwrap();
        let found = clips.iter().find(|c| c.path.ends_with("a.mp4")).unwrap();
        assert!(!found.missing);
        let gone = clips.iter().find(|c| c.path.ends_with("gone.mp4")).unwrap();
        assert!(gone.missing);
        // Folder membership carried over onto the re-rooted clip.
        let keep = folder_id_by_name(&dest, "Keep").unwrap().unwrap();
        assert_eq!(list_clips_in_folder(&dest, keep).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bundle_round_trip_preserves_capture_time() {
        // Export/import must not lose capture dates: with them gone, an imported
        // library would reorder itself around file mtimes instead.
        let dir = std::env::temp_dir().join(format!("snippit_bundlecap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bundle_path = dir.join("bundle.db");

        let src = mem_db();
        upsert_clip(
            &src,
            "/root/a.mp4",
            &meta_captured_at(Some(1_234), Some(9_999)),
            None,
        )
        .unwrap();
        upsert_clip(
            &src,
            "/root/b.mp4",
            &meta_captured_at(None, Some(500)),
            None,
        )
        .unwrap();
        export_index(&src, &bundle_path, "/root").unwrap();

        let bundle = open_db(&bundle_path).unwrap();
        let dest = mem_db();
        import_index(&dest, &bundle, dir.to_str().unwrap(), false).unwrap();

        let clips = list_clips(&dest).unwrap();
        let a = clips.iter().find(|c| c.path.ends_with("a.mp4")).unwrap();
        let b = clips.iter().find(|c| c.path.ends_with("b.mp4")).unwrap();
        assert_eq!(a.captured_at, Some(1_234), "a capture time survived export");
        assert_eq!(b.captured_at, None);
        assert_eq!(b.effective_captured_at, 500);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_index_replace_wipes_existing_first() {
        let dest = mem_db();
        upsert_clip(&dest, "/old/x.mp4", &sample_meta(), None).unwrap();
        let bundle = mem_db();
        upsert_clip(&bundle, "y.mp4", &sample_meta(), None).unwrap();

        import_index(&dest, &bundle, "/new", true).unwrap();
        let paths: Vec<String> = list_clips(&dest)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("y.mp4"));
        assert!(!paths.iter().any(|p| p.contains("x.mp4"))); // old library gone
    }

    #[test]
    fn legacy_state_is_quarantined_and_verified_ledgers_survive_switching_accounts() {
        let conn = mem_db();
        let old = "drive:690b4df5-f1c7-4f4f-91af-3699988289fc";
        set_exclusion(&conn, old, "held.mp4", true).unwrap();
        acknowledge_index(&conn, old, 100).unwrap();
        conn.execute(
            "INSERT INTO sync_state VALUES ('old-path', 10, 20, 'held.mp4', 100)",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER interrupt_migration BEFORE DELETE ON sync_exclusions
             BEGIN SELECT RAISE(ABORT, 'fixture interrupted migration'); END;",
        )
        .unwrap();
        assert!(init_db(&conn).is_err());
        assert_eq!(pending_deletions(&conn, old).unwrap(), ["held.mp4"]);
        assert!(!quarantined_sync_name(&conn, "held.mp4").unwrap());
        conn.execute_batch("DROP TRIGGER interrupt_migration")
            .unwrap();
        init_db(&conn).unwrap();
        assert!(quarantined_sync_name(&conn, "held.mp4").unwrap());
        assert!(pending_deletions(&conn, old).unwrap().is_empty());
        assert!(dirty_revision(&conn, old).unwrap().is_some());

        let key = |principal: &str| {
            crate::remote::OAuthIdentity::new(
                "drive",
                None,
                principal.into(),
                format!("{principal}-parent"),
                format!("{principal}-clips"),
            )
            .key()
            .unwrap()
        };
        let a = key("account-a");
        let b = key("account-b");
        let path = "/library/Clips/same.mp4";
        assert!(sync_state_list(&conn, &a).unwrap().is_empty());
        sync_state_upsert(&conn, &a, path, 10, 20, "same.mp4").unwrap();
        set_exclusion(&conn, &a, "to-delete.mp4", true).unwrap();
        sync_state_upsert(&conn, &b, path, 50, 60, "same.mp4").unwrap();
        record_verified_oauth_target(&conn, &a).unwrap();
        record_verified_oauth_target(&conn, &b).unwrap();
        init_db(&conn).unwrap();
        assert!(sync_version_matches(&conn, &a, path, 10, 20).unwrap());
        assert!(sync_version_matches(&conn, &b, path, 50, 60).unwrap());
        assert_eq!(pending_deletions(&conn, &a).unwrap(), ["to-delete.mp4"]);
        assert!(pending_deletions(&conn, &b).unwrap().is_empty());
        assert_eq!(verified_oauth_targets(&conn).unwrap().len(), 2);
        sync_state_remove_by_remote_name(&conn, &b, "same.mp4").unwrap();
        assert!(sync_version_matches(&conn, &a, path, 10, 20).unwrap());
    }

    #[test]
    fn sync_state_upsert_list_roundtrip_and_update() {
        let conn = mem_db();
        sync_state_upsert(&conn, "sftp:fixture", "/root/Clips/a.mp4", 100, 10, "a.mp4").unwrap();
        sync_state_upsert(&conn, "sftp:fixture", "/root/Clips/a.mp4", 200, 20, "a.mp4").unwrap();
        let rows = sync_state_list(&conn, "sftp:fixture").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].size_bytes, 200);
        assert_eq!(rows[0].mtime, 20);
        assert_eq!(rows[0].remote_name, "a.mp4");
        assert!(rows[0].uploaded_at > 0);
    }

    #[test]
    fn sync_state_remove_variants_and_clear() {
        let conn = mem_db();
        sync_state_upsert(&conn, "sftp:fixture", "/r/Clips/a.mp4", 1, 1, "a.mp4").unwrap();
        sync_state_upsert(&conn, "sftp:fixture", "/r/Clips/s/b.mp4", 1, 1, "s/b.mp4").unwrap();
        sync_state_remove(&conn, "/r/Clips/a.mp4").unwrap();
        assert_eq!(sync_state_list(&conn, "sftp:fixture").unwrap().len(), 1);
        sync_state_remove_by_remote_name(&conn, "sftp:fixture", "s/b.mp4").unwrap();
        assert_eq!(sync_state_list(&conn, "sftp:fixture").unwrap().len(), 0);
        sync_state_upsert(&conn, "sftp:fixture", "/r/Clips/c.mp4", 1, 1, "c.mp4").unwrap();
        sync_state_remove(&conn, "/r/Clips/c.mp4").unwrap();
        assert!(sync_state_list(&conn, "sftp:fixture").unwrap().is_empty());
    }
}
