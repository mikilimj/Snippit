use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use crate::{library, probe::ClipMeta};

pub const STAGE_PREFIX: &str = ".snippit-trim-";
pub static FILE_EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(not(windows))]
pub(crate) fn open_staged_for_sync(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(windows)]
pub(crate) fn open_staged_for_sync(path: &Path) -> io::Result<File> {
    // FlushFileBuffers requires a writable handle. Copies can inherit a
    // read-only attribute, so clear it on the staging file only while opening.
    let permissions = fs::metadata(path)?.permissions();
    if !permissions.readonly() {
        return File::options().write(true).open(path);
    }

    let mut writable = permissions.clone();
    writable.set_readonly(false);
    fs::set_permissions(path, writable)?;
    let handle = File::options().write(true).open(path);
    fs::set_permissions(path, permissions)?;
    handle
}

pub fn is_staged(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        name.starts_with(STAGE_PREFIX) || crate::cache::is_preview_stage(&name)
    })
}

pub(crate) fn is_original_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.ends_with(".snippit-original") || name.contains(".snippit-original-")
        })
}

pub(crate) fn relink_backup(conn: &Connection, old: &str, new: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE trim_originals SET original = json_set(original, '$.backup', ?2)
         WHERE json_extract(original, '$.backup') = ?1",
        params![old, new],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub fn original_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".snippit-original");
    name.into()
}

pub fn original_exists(path: &Path) -> io::Result<bool> {
    match original_path(path).symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("The original backup path is occupied.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn file_version(meta: &Metadata) -> (u64, Option<std::time::SystemTime>) {
    (meta.len(), meta.modified().ok())
}

pub struct StagingDir {
    path: PathBuf,
    retained: bool,
    preview_owner: Option<File>,
}

impl StagingDir {
    pub fn new(source: &Path) -> io::Result<Self> {
        Self::with_prefix(source, STAGE_PREFIX)
    }

    pub(crate) fn preview(source: &Path) -> io::Result<Self> {
        let mut stage = Self::with_prefix(source, crate::cache::PREVIEW_STAGE_PREFIX)?;
        let owner = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(stage.path().join(crate::cache::SCRATCH_MARKER))?;
        owner.try_lock()?;
        stage.preview_owner = Some(owner);
        Ok(stage)
    }

    fn with_prefix(source: &Path, prefix: &str) -> io::Result<Self> {
        let parent = source
            .parent()
            .ok_or_else(|| io::Error::other("Clip has no folder."))?;
        let path = parent.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path)?;
        Ok(Self {
            path,
            retained: false,
            preview_owner: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn retain(&mut self) {
        self.retained = true;
    }

    pub fn cleanup_on_drop(&mut self) {
        self.retained = false;
    }

    pub fn output(&self, source: &Path) -> PathBuf {
        self.path.join(source.file_name().expect("clip is a file"))
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        drop(self.preview_owner.take());
        if !self.retained {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Probe recovery's hard-link requirement using only private disposable names.
pub(crate) fn require_hard_links(staging: &Path, destination: &Path) -> Result<(), String> {
    let probe = || -> io::Result<()> {
        let source = StagingDir::new(&staging.join("probe"))?;
        let target = StagingDir::new(&destination.join("probe"))?;
        let input = source.path().join("source");
        File::create_new(&input)?;
        fs::hard_link(input, target.path().join("link"))
    };
    probe().map_err(|err| {
        format!(
            "Cannot publish files to {} with recoverable hard links: {err}. Choose another folder or drive.",
            destination.display()
        )
    })
}

pub(crate) fn check_free_bytes(
    directory: &Path,
    required: u64,
    available_bytes: impl FnOnce(&Path) -> io::Result<u64>,
) -> Result<(), String> {
    let available = available_bytes(directory)
        .map_err(|err| format!("Cannot check free space at {}: {err}.", directory.display()))?;
    if available < required {
        return Err(format!(
            "Not enough free space at {}: {required} bytes required, {available} available.",
            directory.display()
        ));
    }
    Ok(())
}

#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
pub(crate) fn available_bytes(directory: &Path) -> io::Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(directory.as_os_str().as_bytes())?;
    let mut usage = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the output structure on success.
    if unsafe { libc::statvfs(path.as_ptr(), usage.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let usage = unsafe { usage.assume_init() };
    Ok((usage.f_frsize as u64).saturating_mul(usage.f_bavail as u64))
}

#[cfg(windows)]
pub(crate) fn available_bytes(directory: &Path) -> io::Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let mut path: Vec<u16> = directory.as_os_str().encode_wide().collect();
    if path.last() != Some(&(b'\\' as u16)) {
        path.push(b'\\' as u16);
    }
    path.push(0);
    let mut available = 0;
    // The UTF-16 path and requested output stay live throughout the call.
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(any(
    all(target_os = "linux", target_env = "gnu"),
    target_os = "macos",
    windows
)))]
pub(crate) fn available_bytes(_directory: &Path) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Captures the destination selected by the user before expensive work starts.
pub struct Publication {
    path: PathBuf,
    before: Option<Metadata>,
}

impl Publication {
    pub fn new<'a>(path: &Path, inputs: impl IntoIterator<Item = &'a Path>) -> io::Result<Self> {
        let path = canonical_target(path)?;
        let before = regular_metadata(&path)?;
        let target = Self { path, before };
        target.check_inputs(inputs)?;
        Ok(target)
    }

    pub fn check_inputs<'a>(&self, inputs: impl IntoIterator<Item = &'a Path>) -> io::Result<()> {
        for input in inputs {
            let alias = match (self.before.is_some(), fs::metadata(input)) {
                (true, Ok(_)) => same_file::is_same_file(input, &self.path)?,
                (_, Ok(_)) => false,
                (_, Err(err)) if err.kind() == io::ErrorKind::NotFound => false,
                (_, Err(err)) => return Err(err),
            };
            if alias || canonical_target(input).is_ok_and(|input| input == self.path) {
                return Err(io::Error::other(
                    "Output path must differ from every input file.",
                ));
            }
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    // Journal recovery verifies ownership by comparing both names of the inode.
    pub fn publish_new(&self, staged: &Path) -> io::Result<()> {
        if self.before.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Destination is occupied.",
            ));
        }
        open_staged_for_sync(staged)?.sync_all()?;
        fs::hard_link(staged, &self.path)?;
        self.sync_parent()
    }

    pub fn publish(&self, staged: &Path) -> io::Result<()> {
        self.publish_if(staged, || true).map(|_| ())
    }

    pub fn publish_if(&self, staged: &Path, proceed: impl FnOnce() -> bool) -> io::Result<bool> {
        open_staged_for_sync(staged)?.sync_all()?;
        if !proceed() {
            return Ok(false);
        }
        match &self.before {
            None => publish_unoccupied(staged, &self.path)?,
            Some(before) => {
                check_unchanged(&self.path, before)?;
                fs::rename(staged, &self.path)?;
            }
        }
        self.sync_parent()?;
        Ok(true)
    }

    pub(crate) fn publish_export_if(
        &self,
        staged: &Path,
        journal_root: &Path,
        proceed: impl FnOnce() -> bool,
        warn: impl FnOnce(String),
    ) -> io::Result<bool> {
        open_staged_for_sync(staged)?.sync_all()?;
        if !proceed() {
            return Ok(false);
        }
        let Some(before) = &self.before else {
            self.publish_new_export(staged, || self.sync_export_parent(), warn)?;
            return Ok(true);
        };
        let expected = self.open_export_destination(before)?;
        self.replace_export_destination(
            staged,
            before,
            &expected,
            journal_root,
            || self.sync_export_parent(),
            warn,
        )?;
        Ok(true)
    }

    fn publish_new_export(
        &self,
        staged: &Path,
        sync: impl FnOnce() -> io::Result<()>,
        warn: impl FnOnce(String),
    ) -> io::Result<()> {
        publish_unoccupied(staged, &self.path)?;
        if let Err(err) = sync() {
            warn(format!(
                "Export published at {}, but directory sync failed: {err}.",
                self.path.display()
            ));
        }
        Ok(())
    }

    fn open_export_destination(&self, before: &Metadata) -> io::Result<same_file::Handle> {
        check_unchanged(&self.path, before)?;
        let file = File::open(&self.path)?;
        let opened = file.metadata()?;
        if !opened.is_file()
            || file_version(&opened) != file_version(before)
            || !same_revision(&opened, before)
        {
            return Err(export_destination_changed());
        }
        same_file::Handle::from_file(file)
    }

    fn replace_export_destination(
        &self,
        staged: &Path,
        before: &Metadata,
        expected: &same_file::Handle,
        journal_root: &Path,
        sync_published: impl FnOnce() -> io::Result<()>,
        warn: impl FnOnce(String),
    ) -> io::Result<()> {
        let digest = fingerprint(staged)?;
        let mut recovery = StagingDir::new(&self.path)?;
        let previous = recovery.path().join("previous");
        let mut journal = ExportJournal::begin(journal_root, &self.path, &previous)?;
        // Claim the name by moving whatever occupies it into a private
        // directory. Validation after the move closes the check/rename race.
        rename_no_replace(&self.path, &previous)?;
        recovery.retain();
        journal.stage.retain();
        let result = (|| {
            sync_directory(recovery.path())?;
            self.sync_export_parent()?;
            let metadata = previous.symlink_metadata()?;
            if !metadata.is_file()
                || file_version(&metadata) != file_version(before)
                || &same_file::Handle::from_path(&previous)? != expected
            {
                return Err(export_destination_changed());
            }
            journal.record_output(&digest)?;
            publish_unoccupied(staged, &self.path)
        })();
        if let Err(err) = result {
            if let Err(restore) = rename_no_replace(&previous, &self.path) {
                return Err(io::Error::other(format!(
                    "{err} The displaced destination is preserved at {} ({restore}).",
                    previous.display()
                )));
            }
            self.sync_export_parent()?;
            recovery.cleanup_on_drop();
            drop(recovery);
            journal.stage.cleanup_on_drop();
            return Err(err);
        }
        if let Err(err) = sync_published() {
            warn(format!(
                "Export published at {}, but directory sync failed: {err}. The previous file is preserved at {}.",
                self.path.display(),
                previous.display()
            ));
        } else {
            recovery.cleanup_on_drop();
            drop(recovery);
            journal.stage.cleanup_on_drop();
        }
        Ok(())
    }

    fn sync_parent(&self) -> io::Result<()> {
        #[cfg(unix)]
        self.sync_export_parent()?;
        Ok(())
    }

    fn sync_export_parent(&self) -> io::Result<()> {
        sync_directory(self.path.parent().expect("destination has a parent"))
    }
}

pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        File::options()
            .access_mode(GENERIC_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
            .sync_all()
    }
    #[cfg(not(windows))]
    File::open(path)?.sync_all()
}

#[derive(Serialize, Deserialize)]
struct ExportRecovery {
    target: PathBuf,
    previous: PathBuf,
}

struct ExportJournal {
    owner: Option<File>,
    stage: StagingDir,
}

impl ExportJournal {
    fn record_output(&self, digest: &str) -> io::Result<()> {
        let path = self.stage.path().join("output-digest");
        fs::write(&path, digest)?;
        open_staged_for_sync(&path)?.sync_all()?;
        sync_directory(self.stage.path())
    }

    fn begin(root: &Path, target: &Path, previous: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        sync_directory(root.parent().expect("journal root has a parent"))?;
        let stage = StagingDir::new(&root.join("export.json"))?;
        let owner = open_export_owner(stage.path())?;
        owner.try_lock()?;
        let manifest = File::create(stage.path().join("export.json"))?;
        serde_json::to_writer(
            &manifest,
            &ExportRecovery {
                target: target.to_owned(),
                previous: previous.to_owned(),
            },
        )?;
        manifest.sync_all()?;
        sync_directory(stage.path())?;
        sync_directory(root)?;
        Ok(Self {
            owner: Some(owner),
            stage,
        })
    }
}

impl Drop for ExportJournal {
    fn drop(&mut self) {
        drop(self.owner.take());
    }
}

fn open_export_owner(stage: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(stage.join("owner"))
}

pub(crate) fn recover_exports(root: &Path) -> Vec<String> {
    recover_exports_with_sync(root, sync_directory)
}

fn recover_exports_with_sync(root: &Path, sync: impl Fn(&Path) -> io::Result<()>) -> Vec<String> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => return vec![format!("Could not read export recovery records: {err}")],
    };
    let mut warnings = Vec::new();
    for entry in entries.flatten() {
        let stage = entry.path();
        let result = (|| -> io::Result<()> {
            let owner = open_export_owner(&stage)?;
            if owner.try_lock().is_err() {
                return Ok(());
            }
            let manifest = match File::open(stage.join("export.json")) {
                Ok(manifest) => manifest,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err),
            };
            let ExportRecovery { target, previous } = serde_json::from_reader(manifest)?;
            let parent = target.parent().expect("destination has a parent");
            let previous_dir = previous.parent().expect("previous has a parent");
            match previous.symlink_metadata() {
                Ok(_) => {
                    let occupied = match target.symlink_metadata() {
                        Ok(_) => true,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                        Err(err) => return Err(err),
                    };
                    let published = if occupied {
                        sync(parent)?;
                        target.symlink_metadata().is_ok_and(|meta| meta.is_file())
                            && fs::read_to_string(stage.join("output-digest")).is_ok_and(|digest| {
                                fingerprint(&target).is_ok_and(|actual| actual == digest)
                            })
                    } else {
                        false
                    };
                    if published {
                        fs::remove_file(&previous)?;
                    } else {
                        rename_no_replace(&previous, &target).map_err(|err| {
                            io::Error::other(format!(
                                "Could not restore {}: {err}. The displaced file is preserved at {}.",
                                target.display(),
                                previous.display()
                            ))
                        })?;
                        sync(parent)?;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    target.symlink_metadata()?;
                    sync(parent)?;
                }
                Err(err) => return Err(err),
            }
            match sync(previous_dir) {
                Ok(()) => {
                    let _ = fs::remove_dir(previous_dir);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            drop(owner);
            fs::remove_dir_all(stage)
        })();
        if let Err(err) = result {
            warnings.push(format!("Export recovery: {err}"));
        }
    }
    warnings
}

fn export_destination_changed() -> io::Error {
    io::Error::other("The export destination changed while Snippit was working.")
}

pub(crate) fn publish_unoccupied(staged: &Path, target: &Path) -> io::Result<()> {
    match fs::hard_link(staged, target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(_) => rename_no_replace(staged, target),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn rename_no_replace(source: &Path, dest: &Path) -> io::Result<()> {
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

#[cfg(target_os = "macos")]
pub(crate) fn rename_no_replace(source: &Path, dest: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(dest.as_os_str().as_bytes())?;
    // Both paths are live, nul-terminated strings for the duration of the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub(crate) fn rename_no_replace(source: &Path, dest: &Path) -> io::Result<()> {
    windows_rename(source, dest, false)
}

#[cfg(windows)]
fn windows_rename(source: &Path, dest: &Path, replace: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let parent = fs::canonicalize(path.parent().expect("path has a parent"))?;
        let path = parent.join(path.file_name().expect("path has a name"));
        Ok(path.as_os_str().encode_wide().chain([0]).collect())
    };
    let from = wide(source)?;
    let to = wide(dest)?;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // These are canonical absolute paths with live UTF-16 buffers. Request
    // persistence without allowing cross-volume copying.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(
    all(target_os = "linux", target_env = "gnu"),
    target_os = "macos",
    windows
)))]
pub(crate) fn rename_no_replace(_source: &Path, _dest: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Publish a synced settings snapshot before a recovery journal is retired.
pub(crate) fn replace_settings_file(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_rename(source, target, true)
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, target)?;
        sync_directory(target.parent().expect("settings has a parent"))
    }
}

fn canonical_target(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Expected a filename."))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(dunce::canonicalize(parent)?.join(name))
}

fn regular_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Some(meta)),
        Ok(_) => Err(io::Error::other("Destination must be a regular file.")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn same_revision(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino(), a.ctime(), a.ctime_nsec()) == (b.dev(), b.ino(), b.ctime(), b.ctime_nsec())
}

#[cfg(not(unix))]
fn same_revision(a: &Metadata, b: &Metadata) -> bool {
    a.created().ok() == b.created().ok()
}

pub fn check_unchanged(path: &Path, before: &Metadata) -> io::Result<()> {
    let current = path.symlink_metadata()?;
    if !current.is_file()
        || file_version(&current) != file_version(before)
        || !same_revision(&current, before)
    {
        return Err(io::Error::other(
            "The clip changed while Snippit was working.",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Original {
    pub backup: PathBuf,
    pub original_digest: String,
    pub trimmed_digest: String,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    id: i64,
    source: PathBuf,
    before: String,
    after: String,
    original: Option<Original>,
    restored_from: Option<Original>,
    meta: ClipMeta,
}

pub(crate) fn fingerprint(path: &Path) -> io::Result<String> {
    let before = path.symlink_metadata()?;
    if !before.is_file() {
        return Err(io::Error::other("Expected a regular clip file."));
    }
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    check_unchanged(path, &before)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn registered_original(conn: &Connection, path: &str) -> Result<Option<Original>, String> {
    let payload: Option<String> = conn
        .query_row(
            "SELECT original FROM trim_originals
         WHERE path = ?1 AND (clip_id IS NULL OR clip_id = (SELECT id FROM clips WHERE path = ?1))",
            [path],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    payload
        .map(|value| serde_json::from_str(&value).map_err(|e| e.to_string()))
        .transpose()
}

pub(crate) fn recovery_candidate(
    conn: &Connection,
    path: &str,
    source: &Path,
) -> Result<Option<PathBuf>, String> {
    if let Some(original) = registered_original(conn, path)? {
        if fingerprint(&original.backup).is_ok_and(|hash| hash == original.original_digest) {
            return Ok(Some(original.backup));
        }
    }
    if original_exists(source).unwrap_or(false) {
        return Ok(Some(original_path(source)));
    }
    Ok(None)
}

pub(crate) fn verified_original(
    conn: &Connection,
    path: &str,
    source_digest: &str,
) -> Result<Option<Original>, String> {
    Ok(registered_original(conn, path)?.filter(|original| {
        original.trimmed_digest == source_digest
            && fingerprint(&original.backup).is_ok_and(|digest| digest == original.original_digest)
    }))
}

pub(crate) struct ClipRevision<'a> {
    pub id: i64,
    pub path: &'a str,
    pub source: &'a Path,
    pub before: &'a str,
}

impl ClipRevision<'_> {
    pub fn trim(
        &self,
        conn: &Connection,
        stage: &StagingDir,
        meta: ClipMeta,
    ) -> Result<Option<String>, String> {
        let verified = verified_original(conn, self.path, self.before)?;
        let output = stage.output(self.source);
        let after = fingerprint(&output).map_err(|e| e.to_string())?;
        let (original, warning) = match verified {
            Some(original) => (
                Original {
                    trimmed_digest: after.clone(),
                    ..original
                },
                None,
            ),
            None => {
                let previous = registered_original(conn, self.path)?
                    .map(|original| original.backup)
                    .or_else(|| {
                        original_exists(self.source)
                            .ok()
                            .filter(|present| *present)
                            .map(|_| original_path(self.source))
                    });
                let warning = previous
                    .map(|path| format!("An earlier backup was kept at {}.", path.display()));
                let mut name = original_path(self.source).into_os_string();
                name.push(format!("-{}", uuid::Uuid::new_v4()));
                let backup = PathBuf::from(name);
                let target = Publication::new(&backup, [self.source]).map_err(|e| e.to_string())?;
                let staged_original = stage.path().join("original.snippit-backup");
                fs::copy(self.source, &staged_original).map_err(|e| e.to_string())?;
                if fingerprint(&staged_original).map_err(|e| e.to_string())? != self.before {
                    return Err("The clip changed while saving its original.".into());
                }
                target
                    .publish(&staged_original)
                    .map_err(|e| e.to_string())?;
                (
                    Original {
                        backup,
                        original_digest: self.before.to_owned(),
                        trimmed_digest: after.clone(),
                    },
                    warning,
                )
            }
        };
        let change = Pending {
            id: self.id,
            source: self.source.to_owned(),
            before: self.before.to_owned(),
            after,
            original: Some(original),
            restored_from: None,
            meta,
        };
        publish_edit(conn, self.path, &output, &change)?;
        Ok(warning)
    }

    pub fn restore(
        &self,
        conn: &Connection,
        original: Original,
        meta: ClipMeta,
    ) -> Result<(), String> {
        let stage = StagingDir::new(self.source).map_err(|e| e.to_string())?;
        let output = stage.output(self.source);
        fs::copy(&original.backup, &output).map_err(|e| e.to_string())?;
        if original.trimmed_digest != self.before
            || fingerprint(&output).map_err(|e| e.to_string())? != original.original_digest
        {
            return Err("The clip or original changed before restore.".into());
        }
        let change = Pending {
            id: self.id,
            source: self.source.to_owned(),
            before: self.before.to_owned(),
            after: original.original_digest.clone(),
            original: None,
            restored_from: Some(original),
            meta,
        };
        publish_edit(conn, self.path, &output, &change)
    }
}

fn publish_edit(
    conn: &Connection,
    path: &str,
    output: &Path,
    change: &Pending,
) -> Result<(), String> {
    let target = Publication::new(&change.source, [output]).map_err(|e| e.to_string())?;
    if library::clip_id_by_path(conn, path)? != Some(change.id)
        || fingerprint(&change.source).map_err(|e| e.to_string())? != change.before
    {
        return Err("The clip changed while Snippit was working.".into());
    }
    if let Some(original) = change.original.as_ref().or(change.restored_from.as_ref()) {
        if fingerprint(&original.backup).map_err(|e| e.to_string())? != original.original_digest {
            return Err("The original backup changed while Snippit was working.".into());
        }
    }
    let intent = serde_json::to_string(change).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO pending_trims (path, operation) VALUES (?1, ?2)",
        params![path, intent],
    )
    .map_err(|e| e.to_string())?;
    target.publish(output).map_err(|e| {
        format!("Could not publish {path}. The operation was saved for recovery: {e}")
    })?;
    complete_edit(conn, path, change)
}

pub(crate) fn register_original(
    conn: &Connection,
    path: &str,
    id: i64,
    original: &Original,
) -> Result<(), String> {
    let payload = serde_json::to_string(original).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO trim_originals (path, clip_id, original) VALUES (?1, ?2, ?3)
         ON CONFLICT(path) DO UPDATE SET clip_id = excluded.clip_id, original = excluded.original",
        params![path, id, payload],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn complete_edit(conn: &Connection, path: &str, change: &Pending) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    if library::clip_id_by_path(&tx, path)? != Some(change.id) {
        return Err(format!(
            "The edited file at {path} needs manual recovery. Its library entry changed."
        ));
    }
    library::upsert_clip(&tx, path, &change.meta, None)?;
    library::preserve_local_clip(&tx, path)?;
    library::sync_state_remove(&tx, path)?;
    tx.execute(
        "UPDATE clips SET thumbnail_path = NULL WHERE path = ?1",
        [path],
    )
    .map_err(|e| e.to_string())?;
    if let Some(original) = &change.original {
        register_original(&tx, path, change.id, original)?;
    } else {
        tx.execute("DELETE FROM trim_originals WHERE path = ?1", [path])
            .map_err(|e| e.to_string())?;
    }
    tx.execute("DELETE FROM pending_trims WHERE path = ?1", [path])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    if let Some(original) = &change.restored_from {
        if fingerprint(&original.backup).is_ok_and(|digest| digest == original.original_digest) {
            fs::remove_file(&original.backup).map_err(|e| {
                format!(
                    "Restored {path}. The backup remains at {}: {e}",
                    original.backup.display()
                )
            })?;
        }
    }
    Ok(())
}

pub(crate) fn recover_edits(conn: &Connection) -> Result<(), String> {
    let pending = {
        let mut stmt = conn
            .prepare("SELECT path, operation FROM pending_trims")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let mut warnings = Vec::new();
    for (path, json) in pending {
        let change: Pending = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        let result = match fingerprint(&change.source) {
            Ok(digest) if digest == change.after => complete_edit(conn, &path, &change),
            Ok(digest) if digest == change.before => conn
                .execute("DELETE FROM pending_trims WHERE path = ?1", [&path])
                .map(|_| ())
                .map_err(|e| e.to_string()),
            _ => Err(format!(
                "The edited file at {path} needs manual recovery. Its contents changed."
            )),
        };
        if let Err(err) = result {
            warnings.push(err);
        }
    }
    if warnings.is_empty() {
        Ok(())
    } else {
        Err(warnings.join("\n"))
    }
}

#[derive(Serialize, Deserialize)]
struct DeletionFile {
    source: PathBuf,
    staged: PathBuf,
    digest: String,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum DeleteCheck {
    Missing,
    Present {
        digest: String,
        original: Option<PathBuf>,
    },
}

pub(crate) fn check_delete_recording(conn: &Connection, path: &str) -> Result<DeleteCheck, String> {
    let source = Path::new(path);
    if !source.is_absolute()
        || !crate::setup::is_video_extension(source)
        || library::clip_id_by_path(conn, path)?.is_none()
    {
        return Err("The library entry changed. Select the recording again.".into());
    }
    let digest = match fingerprint(source) {
        Ok(digest) => digest,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(DeleteCheck::Missing),
        Err(err) => return Err(err.to_string()),
    };
    let original = verified_original(conn, path, &digest)?.map(|original| original.backup);
    Ok(DeleteCheck::Present { digest, original })
}

pub(crate) fn delete_recording(
    conn: &Connection,
    id: i64,
    path: &str,
    confirmed_digest: &str,
    confirmed_backup: Option<&Path>,
) -> Result<(), String> {
    let source = Path::new(path);
    if !source.is_absolute()
        || !crate::setup::is_video_extension(source)
        || library::clip_id_by_path(conn, path)? != Some(id)
    {
        return Err("The library entry changed. Select the recording again.".into());
    }
    let digest = fingerprint(source).map_err(|e| e.to_string())?;
    if digest != confirmed_digest {
        return Err("The recording changed. Review the delete confirmation again.".into());
    }
    let original = verified_original(conn, path, &digest)?;
    if original.as_ref().map(|original| original.backup.as_path()) != confirmed_backup {
        return Err(
            "The recording's original backup changed. Review the delete confirmation again.".into(),
        );
    }
    let mut stages = Vec::new();
    let mut files = Vec::new();
    for (source, digest) in std::iter::once((source.to_owned(), digest)).chain(
        original
            .into_iter()
            .map(|original| (original.backup, original.original_digest)),
    ) {
        let stage = StagingDir::new(&source).map_err(|e| e.to_string())?;
        let staged = stage.output(&source);
        files.push(DeletionFile {
            source,
            staged,
            digest,
        });
        stages.push(stage);
    }
    let journal = serde_json::to_string(&files).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO clip_deletions (path, files) VALUES (?1, ?2)",
        params![path, journal],
    )
    .map_err(|e| e.to_string())?;
    for stage in &mut stages {
        stage.retain();
    }
    let result = (|| {
        for file in &files {
            if fingerprint(&file.source).map_err(|e| e.to_string())? != file.digest {
                return Err("Recording changed before deletion.".into());
            }
            rename_no_replace(&file.source, &file.staged).map_err(|e| e.to_string())?;
            if fingerprint(&file.staged).map_err(|e| e.to_string())? != file.digest {
                return Err("Recording changed while it was staged for deletion.".into());
            }
            #[cfg(unix)]
            {
                File::open(file.source.parent().unwrap())
                    .and_then(|directory| directory.sync_all())
                    .map_err(|e| e.to_string())?;
                File::open(file.staged.parent().unwrap())
                    .and_then(|directory| directory.sync_all())
                    .map_err(|e| e.to_string())?;
            }
        }
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if library::clip_id_by_path(&tx, path)? != Some(id) {
            return Err("The library entry changed during deletion.".into());
        }
        library::drop_clip_rows(&tx, id, path)?;
        tx.execute("DELETE FROM trim_originals WHERE path = ?1", [path])
            .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE clip_deletions SET committed = 1 WHERE path = ?1",
            [path],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    })();
    settle_deletion(conn, path, &files, result.is_ok())?;
    result
}

fn settle_deletion(
    conn: &Connection,
    path: &str,
    files: &[DeletionFile],
    committed: bool,
) -> Result<(), String> {
    for file in files.iter().rev() {
        match fingerprint(&file.staged) {
            Ok(digest) if committed && digest == file.digest => {
                fs::remove_file(&file.staged).map_err(|e| {
                    format!(
                        "A recoverable copy remains at {}: {e}",
                        file.staged.display()
                    )
                })?;
            }
            Ok(_) if !committed => {
                // A recorder can replace the source just before the staging rename.
                // Restore even unexpected contents, without overwriting a new recording.
                rename_no_replace(&file.staged, &file.source).map_err(|e| {
                    format!(
                        "Could not restore {}. The recording remains at {}: {e}",
                        file.source.display(),
                        file.staged.display()
                    )
                })?;
                sync_directory(file.source.parent().unwrap()).map_err(|e| e.to_string())?;
                sync_directory(file.staged.parent().unwrap()).map_err(|e| e.to_string())?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "A file awaiting deletion changed. Review {}.",
                    file.staged.display()
                ))
            }
        }
        let _ = fs::remove_dir(file.staged.parent().unwrap());
    }
    conn.execute("DELETE FROM clip_deletions WHERE path = ?1", [path])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub(crate) fn recover_deletions(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT path, files, committed FROM clip_deletions")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for (path, json, committed) in rows {
        let files = serde_json::from_str::<Vec<DeletionFile>>(&json).map_err(|e| e.to_string())?;
        settle_deletion(conn, &path, &files, committed)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct LocalReplacement {
    old_copy: PathBuf,
    old_hash: String,
    new_hash: String,
}

pub(crate) fn replace_recording(
    conn: &Connection,
    stage: &mut StagingDir,
    target: &Publication,
    output: &Path,
    commit: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), String>,
    allowed: impl FnOnce() -> bool,
) -> Result<(), String> {
    let source = target.path();
    let before = source.symlink_metadata().map_err(|e| e.to_string())?;
    let old_copy = stage.path().join("before.snippit-backup");
    fs::copy(source, &old_copy).map_err(|e| e.to_string())?;
    let file = open_staged_for_sync(&old_copy).map_err(|e| e.to_string())?;
    if let Ok(modified) = before.modified() {
        file.set_modified(modified).map_err(|e| e.to_string())?;
    }
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    #[cfg(unix)]
    File::open(stage.path())
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())?;
    let old_hash = fingerprint(&old_copy).map_err(|e| e.to_string())?;
    if fingerprint(source).map_err(|e| e.to_string())? != old_hash {
        return Err("The recording changed while preparing compression.".into());
    }
    let intent = LocalReplacement {
        old_copy,
        old_hash,
        new_hash: fingerprint(output).map_err(|e| e.to_string())?,
    };
    let operation = serde_json::to_string(&intent).map_err(|e| e.to_string())?;
    let key = source.to_str().ok_or("Unsupported recording path.")?;
    conn.execute(
        "INSERT INTO local_replacements VALUES (?1, ?2)",
        params![key, operation],
    )
    .map_err(|e| e.to_string())?;
    stage.retain();
    let result = (|| {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        commit(&tx)?;
        if !target
            .publish_if(output, allowed)
            .map_err(|e| e.to_string())?
        {
            return Err("Storage settings changed before local compression committed.".into());
        }
        tx.execute("DELETE FROM local_replacements WHERE source = ?1", [key])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    })();
    if result.is_err() {
        rollback_replacement(conn, source, &intent)?;
    }
    stage.cleanup_on_drop();
    result
}

fn rollback_replacement(
    conn: &Connection,
    source: &Path,
    intent: &LocalReplacement,
) -> Result<(), String> {
    let hash = fingerprint(source).ok();
    if hash.as_deref() == Some(&intent.new_hash)
        && fingerprint(&intent.old_copy).is_ok_and(|hash| hash == intent.old_hash)
    {
        let target =
            Publication::new(source, [intent.old_copy.as_path()]).map_err(|e| e.to_string())?;
        if fingerprint(source).map_err(|e| e.to_string())? != intent.new_hash {
            return Err(format!(
                "The original remains at {}. The recording changed.",
                intent.old_copy.display()
            ));
        }
        target
            .publish(&intent.old_copy)
            .map_err(|e| e.to_string())?;
    } else if hash.as_deref() != Some(&intent.old_hash) {
        return Err(format!(
            "The original remains at {}. Check the recording before moving either file.",
            intent.old_copy.display()
        ));
    }
    conn.execute(
        "DELETE FROM local_replacements WHERE source = ?1",
        [source.to_string_lossy().as_ref()],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(crate) fn recover_replacements(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT source, operation FROM local_replacements")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for (source, operation) in rows {
        let intent: LocalReplacement =
            serde_json::from_str(&operation).map_err(|e| e.to_string())?;
        rollback_replacement(conn, Path::new(&source), &intent)?;
        let _ = fs::remove_dir_all(intent.old_copy.parent().unwrap());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_cannot_overwrite_an_input_alias_or_late_arrival() {
        let root = std::env::temp_dir().join(format!("publication-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let input = root.join("input.mp4");
        let alias = root.join("alias.mp4");
        let target = root.join("export.mp4");
        fs::write(&input, b"recording").unwrap();
        fs::hard_link(&input, &alias).unwrap();
        assert!(Publication::new(&alias, [input.as_path()]).is_err());
        let publication = Publication::new(&target, [input.as_path()]).unwrap();
        let stage = StagingDir::new(&target).unwrap();
        let out = stage.output(&target);
        fs::write(&out, b"export").unwrap();
        fs::write(&target, b"late file").unwrap();
        assert!(publication.publish_new(&out).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"late file");
        let replace = Publication::new(&target, []).unwrap();
        assert!(!replace.publish_if(&out, || false).unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"late file");
        drop(stage);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(any(
        all(target_os = "linux", target_env = "gnu"),
        target_os = "macos",
        windows
    ))]
    #[test]
    fn exclusive_rename_preserves_a_late_destination() {
        let target =
            std::env::temp_dir().join(format!("publication-test-{}", uuid::Uuid::new_v4()));
        let target = canonical_target(&target).unwrap();
        let stage = StagingDir::new(&target).unwrap();
        let output = stage.output(&target);
        fs::write(&output, b"export").unwrap();
        fs::write(&target, b"late file").unwrap();
        assert_eq!(
            rename_no_replace(&output, &target).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&target).unwrap(), b"late file");
        assert_eq!(fs::read(&output).unwrap(), b"export");
        fs::remove_file(&target).unwrap();
        rename_no_replace(&output, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"export");
        assert!(!output.exists());
        fs::remove_file(&target).unwrap();
    }

    #[test]
    fn replacement_restores_file_swapped_in_after_validation() {
        let target = std::env::temp_dir().join(format!("replace-export-{}", uuid::Uuid::new_v4()));
        fs::write(&target, b"old export").unwrap();
        let publication = Publication::new(&target, []).unwrap();
        let stage = StagingDir::new(publication.path()).unwrap();
        let output = stage.output(publication.path());
        fs::write(&output, b"new export").unwrap();

        let before = publication.before.as_ref().unwrap();
        let expected = publication.open_export_destination(before).unwrap();
        let moved = stage.path().join("moved");
        fs::rename(&target, &moved).unwrap();
        fs::write(&target, b"unrelated file").unwrap();
        let journals = stage.path().join("recovery");
        assert!(publication
            .replace_export_destination(&output, before, &expected, &journals, || Ok(()), |_| {})
            .is_err());
        assert_eq!(fs::read(&target).unwrap(), b"unrelated file");
        assert_eq!(fs::read(&moved).unwrap(), b"old export");
        assert_eq!(fs::read(&output).unwrap(), b"new export");

        let replace = Publication::new(&target, []).unwrap();
        assert!(replace
            .publish_export_if(&output, &journals, || true, |_| {})
            .unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"new export");
        fs::remove_file(&target).unwrap();
    }

    #[test]
    fn published_overwrite_reports_a_directory_sync_warning() {
        let root = StagingDir::new(&std::env::temp_dir().join("export-sync-test")).unwrap();
        let target = root.path().join("video.mp4");
        let output = root.path().join("staged.mp4");
        let journals = root.path().join("journals");
        fs::write(&target, b"old video").unwrap();
        fs::write(&output, b"new video").unwrap();
        let publication = Publication::new(&target, []).unwrap();
        let before = publication.before.as_ref().unwrap();
        let expected = publication.open_export_destination(before).unwrap();
        let mut warning = None;
        publication
            .replace_export_destination(
                &output,
                before,
                &expected,
                &journals,
                || Err(io::Error::other("injected sync failure")),
                |message| warning = Some(message),
            )
            .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new video");
        let journal = fs::read_dir(&journals)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let record: ExportRecovery =
            serde_json::from_reader(File::open(journal.join("export.json")).unwrap()).unwrap();
        assert!(warning
            .unwrap()
            .contains(&record.previous.display().to_string()));
        assert_eq!(fs::read(&record.previous).unwrap(), b"old video");
        assert!(recover_exports(&journals).is_empty());
        assert_eq!(fs::read(&target).unwrap(), b"new video");
        assert!(!record.previous.exists());
        assert_eq!(fs::read_dir(journals).unwrap().count(), 0);
    }

    #[test]
    fn published_new_export_reports_a_directory_sync_warning() {
        let root = StagingDir::new(&std::env::temp_dir().join("export-new-sync-test")).unwrap();
        let target = root.path().join("video.mp4");
        let output = root.path().join("staged.mp4");
        fs::write(&output, b"new video").unwrap();
        let publication = Publication::new(&target, []).unwrap();
        let mut warning = None;
        publication
            .publish_new_export(
                &output,
                || Err(io::Error::other("injected sync failure")),
                |message| warning = Some(message),
            )
            .unwrap();
        assert_eq!(fs::read(target).unwrap(), b"new video");
        assert!(warning.unwrap().contains("directory sync failed"));
    }

    #[test]
    fn restart_preserves_the_previous_export_if_the_output_changes_during_sync() {
        let root = StagingDir::new(&std::env::temp_dir().join("export-recovery-race")).unwrap();
        let target = root.path().join("video.mp4");
        let previous = root.path().join("previous");
        let journals = root.path().join("journals");
        fs::write(&target, b"new video").unwrap();
        fs::write(&previous, b"old video").unwrap();
        let mut journal = ExportJournal::begin(&journals, &target, &previous).unwrap();
        journal
            .record_output(&fingerprint(&target).unwrap())
            .unwrap();
        journal.stage.retain();
        drop(journal);

        let warnings = recover_exports_with_sync(&journals, |_| fs::write(&target, b"user edit"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("displaced file is preserved"));
        assert_eq!(fs::read(&target).unwrap(), b"user edit");
        assert_eq!(fs::read(&previous).unwrap(), b"old video");
        assert_eq!(fs::read_dir(journals).unwrap().count(), 1);
    }

    #[test]
    fn restart_restores_an_export_interrupted_after_displacement() {
        let root = StagingDir::new(&std::env::temp_dir().join("export-recovery-test")).unwrap();
        let target = root.path().join("video.mp4");
        let previous = root.path().join("previous");
        let journals = root.path().join("journals");
        fs::write(&target, b"old video").unwrap();
        let mut journal = ExportJournal::begin(&journals, &target, &previous).unwrap();
        journal.stage.retain();
        rename_no_replace(&target, &previous).unwrap();
        assert!(recover_exports(&journals).is_empty());
        assert!(!target.exists());
        drop(journal);

        let sync_error = || io::Error::other("injected restart sync failure");
        let warnings = recover_exports_with_sync(&journals, |_| Err(sync_error()));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("injected restart sync failure"));
        assert_eq!(fs::read(&target).unwrap(), b"old video");
        assert_eq!(fs::read_dir(&journals).unwrap().count(), 1);

        assert!(recover_exports(&journals).is_empty());
        assert_eq!(fs::read(&target).unwrap(), b"old video");
        assert_eq!(fs::read_dir(journals).unwrap().count(), 0);
    }

    #[test]
    fn delete_requires_disclosed_original_and_keeps_unowned_legacy_backup() {
        let root = std::env::temp_dir().join(format!("delete-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source = root.join("clip.mp4");
        let legacy = original_path(&source);
        fs::write(&source, b"trimmed").unwrap();
        fs::write(&legacy, b"unknown original").unwrap();
        let owned = root.join("owned.snippit-backup");
        fs::write(&owned, b"verified original").unwrap();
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
        let conn = library::open_db(&root.join("library.db")).unwrap();
        let path = source.to_str().unwrap();
        let row = library::upsert_clip(&conn, path, &meta, None).unwrap();
        let original = Original {
            backup: owned.clone(),
            original_digest: fingerprint(&owned).unwrap(),
            trimmed_digest: fingerprint(&source).unwrap(),
        };
        register_original(&conn, path, row.id, &original).unwrap();
        assert!(delete_recording(&conn, row.id, path, &original.trimmed_digest, None).is_err());
        assert!(source.exists() && owned.exists());
        delete_recording(&conn, row.id, path, &original.trimmed_digest, Some(&owned)).unwrap();
        assert!(!source.exists() && !owned.exists());
        assert_eq!(fs::read(legacy).unwrap(), b"unknown original");
        assert!(library::list_clips(&conn).unwrap().is_empty());
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_deletion_restores_a_replacement_caught_in_staging() {
        let root = StagingDir::new(&std::env::temp_dir().join("delete-race")).unwrap();
        let source = root.path().join("clip.mp4");
        fs::write(&source, b"recording reviewed").unwrap();
        let digest = fingerprint(&source).unwrap();
        let mut stage = StagingDir::new(&source).unwrap();
        let staged = stage.output(&source);
        fs::write(&source, b"late replacement").unwrap();
        rename_no_replace(&source, &staged).unwrap();
        let db_path = root.path().join("library.db");
        let conn = library::open_db(&db_path).unwrap();
        let files = [DeletionFile {
            source: source.clone(),
            staged: staged.clone(),
            digest,
        }];
        conn.execute(
            "INSERT INTO clip_deletions (path, files) VALUES (?1, ?2)",
            params![
                source.to_str().unwrap(),
                serde_json::to_string(&files).unwrap()
            ],
        )
        .unwrap();
        stage.retain();
        drop(conn);

        let conn = library::open_db(&db_path).unwrap();
        fs::write(&source, b"another new recording").unwrap();
        assert!(recover_deletions(&conn).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"another new recording");
        assert_eq!(fs::read(&staged).unwrap(), b"late replacement");
        fs::rename(&source, root.path().join("keep.mp4")).unwrap();
        recover_deletions(&conn).unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"late replacement");
        assert!(!staged.exists());
    }

    #[test]
    fn replacement_recording_gets_its_own_original() {
        exercise_edits(true, b"recording B");
    }

    #[test]
    fn successive_edits_keep_the_first_original() {
        exercise_edits(false, b"recording A");
    }

    fn exercise_edits(replace_recording: bool, expected: &[u8]) {
        let root = std::env::temp_dir().join(format!("snippit-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let db = root.join("library.db");
        let conn = library::open_db(&db).unwrap();
        let source = root.join("clip.mp4");
        let path = source.to_str().unwrap();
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
        fs::write(&source, b"recording A").unwrap();
        let row = library::upsert_clip(&conn, path, &meta, None).unwrap();
        for (i, trimmed) in [b"trim A", b"trim B"].into_iter().enumerate() {
            if i == 1 && replace_recording {
                let timestamp = source.metadata().unwrap().modified().unwrap();
                fs::write(&source, b"recording B").unwrap();
                File::open(&source)
                    .unwrap()
                    .set_modified(timestamp)
                    .unwrap();
            }
            let before = fingerprint(&source).unwrap();
            let revision = ClipRevision {
                id: row.id,
                path,
                source: &source,
                before: &before,
            };
            let stage = StagingDir::new(&source).unwrap();
            fs::write(stage.output(&source), trimmed).unwrap();
            revision.trim(&conn, &stage, meta.clone()).unwrap();
        }
        drop(conn);
        let conn = library::open_db(&db).unwrap();
        let before = fingerprint(&source).unwrap();
        let original = verified_original(&conn, path, &before).unwrap().unwrap();
        let revision = ClipRevision {
            id: row.id,
            path,
            source: &source,
            before: &before,
        };
        revision.restore(&conn, original, meta).unwrap();
        assert_eq!(fs::read(&source).unwrap(), expected);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }
}
