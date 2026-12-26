//! Typed wrapper around the bundled rclone sidecar. Snippit owns a private
//! rclone config holding exactly one remote named `snippit`; every command
//! pins `--config` so the user's own rclone setup is never touched. Arg
//! builders are pure so they can be unit tested; the async runner lives in
//! lib.rs where the AppHandle is available.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path};

pub const REMOTE_NAME: &str = "snippit";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    pub mod_time: i64,
    pub recording_object: Option<String>,
}

pub fn config_path(config_dir: &Path) -> std::path::PathBuf {
    config_dir.join("rclone.conf")
}

pub fn base_args(config_path: &Path) -> Vec<String> {
    vec![
        "--config".into(),
        config_path.to_string_lossy().to_string(),
        "--auto-confirm".into(),
        "--log-level".into(),
        "ERROR".into(),
    ]
}

pub(crate) fn create_sftp_args(
    config_path: &Path,
    host: &str,
    port: u16,
    user: &str,
    key_file: Option<&str>,
) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend([
        "config".into(),
        "create".into(),
        "--no-output".into(),
        REMOTE_NAME.into(),
        "sftp".into(),
        format!("host={host}"),
        format!("port={port}"),
        format!("user={user}"),
    ]);
    if let Some(key_file) = key_file {
        args.push(format!("key_file={key_file}"));
    }
    args
}

pub(crate) fn obscure_password_args(config_path: &Path) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["obscure".into(), "-".into()]);
    args
}

pub(crate) fn sftp_password_input(password: &str) -> Result<Vec<u8>, String> {
    if password.is_empty() || password.contains(['\n', '\r', '\0']) {
        return Err("SFTP password must fit on one line.".into());
    }
    let mut input = password.as_bytes().to_vec();
    input.push(b'\n');
    Ok(input)
}

pub(crate) fn save_sftp_config(
    staged: &Path,
    target: &Path,
    obscured: Option<&str>,
) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(staged)
        .map_err(|_| "Could not open the staged storage configuration.")?;
    if let Some(value) = obscured {
        // The freshly generated config contains only the [snippit] section.
        if value.len() <= 22
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("Could not prepare the storage password.".into());
        }
        writeln!(file, "\npass = {value}")
            .map_err(|_| "Could not write the staged storage configuration.")?;
    }
    file.sync_all()
        .map_err(|_| "Could not save the staged storage configuration.")?;
    drop(file);
    std::fs::rename(staged, target)
        .map_err(|_| "Could not install the storage configuration.".into())
}

/// `provider` is an rclone backend name: "dropbox" or "drive". Running this
/// starts rclone's local OAuth flow: it opens the system browser and blocks
/// until the user approves (or fails). No client registration needed.
pub fn create_oauth_args(config_path: &Path, provider: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend([
        "config".into(),
        "create".into(),
        REMOTE_NAME.into(),
        provider.into(),
    ]);
    args
}

pub fn delete_remote_args(config_path: &Path) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["config".into(), "delete".into(), REMOTE_NAME.into()]);
    args
}

/// Builds `snippit:<base>/Snippit[/<sub>]`. Empty sub returns the Snippit
/// root itself. Trailing slashes on base are tolerated.
pub fn remote_dir(base_path: Option<&str>, sub: &str) -> String {
    let base = base_path.unwrap_or("").trim_matches('/');
    let mut out = format!("{REMOTE_NAME}:");
    if !base.is_empty() {
        out.push_str(base);
        out.push('/');
    }
    out.push_str("Snippit");
    if !sub.is_empty() {
        out.push('/');
        out.push_str(sub);
    }
    out
}

pub fn mkdir_args(config_path: &Path, dir: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["mkdir".into(), dir.into()]);
    args
}

pub fn lsd_check_args(config_path: &Path, dir: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["lsd".into(), dir.into()]);
    args
}

pub fn lsjson_args(config_path: &Path, dir: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend([
        "lsjson".into(),
        "-R".into(),
        "--files-only".into(),
        dir.into(),
    ]);
    args
}

fn reconciliation_hash_types(provider: &str) -> &'static [&'static str] {
    match provider {
        "drive" => &["md5"],
        "dropbox" => &["dropbox"],
        "sftp" => &["sha1", "md5"],
        _ => &[],
    }
}

pub(crate) fn reconciliation_listing_args(
    config_path: &Path,
    dir: &str,
    provider: &str,
) -> Vec<String> {
    let mut args = lsjson_args(config_path, dir);
    for &kind in reconciliation_hash_types(provider) {
        args.extend(["--hash-type".into(), kind.into()]);
    }
    args
}

pub(crate) fn recording_stat_args(config_path: &Path, file: &str, provider: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["lsjson".into(), "--stat".into(), file.into()]);
    for &kind in reconciliation_hash_types(provider) {
        args.extend(["--hash-type".into(), kind.into()]);
    }
    args
}

pub(crate) fn checksum_args(config_path: &Path, file: &str, kind: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["hashsum".into(), kind.into(), file.into()]);
    args
}

fn probe_args(config_path: &Path) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend([
        "--contimeout=8s".into(),
        "--timeout=8s".into(),
        "--retries=1".into(),
        "--low-level-retries=1".into(),
    ]);
    args
}

pub(crate) fn account_args(config_path: &Path) -> Vec<String> {
    let mut args = probe_args(config_path);
    args.extend([
        "config".into(),
        "userinfo".into(),
        format!("{REMOTE_NAME}:"),
        "--json".into(),
    ]);
    args
}

pub(crate) fn folder_identity_args(config_path: &Path, dir: &str) -> Vec<String> {
    let mut args = probe_args(config_path);
    args.extend([
        "lsjson".into(),
        "--drive-skip-shortcuts=false".into(),
        dir.into(),
    ]);
    args
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountInfo {
    provider: String,
    account_id: String,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub(crate) fn account_id(provider: &str, json: &str) -> Result<String, String> {
    let info: AccountInfo = serde_json::from_str(json)
        .map_err(|_| "The connected account could not be verified.".to_owned())?;
    if info.provider != provider || !valid_id(&info.account_id) {
        return Err("The connected account could not be verified.".into());
    }
    Ok(info.account_id)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct FolderListingItem {
    path: String,
    is_dir: bool,
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(default)]
    mime_type: String,
}

pub(crate) fn folder_id(json: &str, name: &str) -> Result<Option<String>, String> {
    let items: Vec<FolderListingItem> = serde_json::from_str(json)
        .map_err(|_| "The remote folder listing could not be verified.".to_owned())?;
    let mut matches = items.into_iter().filter(|item| item.path == name);
    let Some(item) = matches.next() else {
        return Ok(None);
    };
    // Drive represents resolved shortcuts as a composite ID separated by a tab.
    if matches.next().is_some()
        || !item.is_dir
        || !valid_id(&item.id)
        || item.mime_type == "application/vnd.google-apps.shortcut"
    {
        return Err(format!(
            "The remote {name} must be a unique folder with a verifiable ID."
        ));
    }
    Ok(Some(item.id))
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OAuthIdentity {
    provider: String,
    base: String,
    principal: String,
    snippit: String,
    clips: String,
}

impl OAuthIdentity {
    const PREFIX: &'static str = "oauth:v1:";

    pub(crate) fn new(
        provider: &str,
        base: Option<&str>,
        principal: String,
        snippit: String,
        clips: String,
    ) -> Self {
        let base = base.unwrap_or("").trim_matches('/');
        Self {
            provider: provider.to_owned(),
            base: if provider == "dropbox" {
                base.to_lowercase()
            } else {
                base.to_owned()
            },
            principal,
            snippit,
            clips,
        }
    }

    pub(crate) fn key(&self) -> Result<String, String> {
        serde_json::to_string(self)
            .map(|json| format!("{}{json}", Self::PREFIX))
            .map_err(|_| "Could not encode the verified storage identity.".into())
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        serde_json::from_str(key.strip_prefix(Self::PREFIX)?).ok()
    }

    pub(crate) fn confirm_saved_key(&self, saved: Option<&str>) -> Result<String, String> {
        let current = self.key()?;
        if saved.and_then(Self::from_key).is_some() && saved != Some(&current) {
            return Err(
                "The storage account or backup folder changed. Reconnect to confirm the new target."
                    .into(),
            );
        }
        Ok(current)
    }

    pub(crate) fn same_target_other_principal(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.snippit == other.snippit
            && self.principal != other.principal
    }
}

pub fn copyto_args(config_path: &Path, local: &str, remote: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["copyto".into(), local.into(), remote.into()]);
    args
}

pub(crate) const RECORDING_OBJECTS: &str = "RecordingObjects/v1";

/// One write attempt owns one random object directory. The logical name is
/// metadata carried in the payload path, never a copy destination.
pub(crate) struct RecordingObject {
    pub(crate) id: uuid::Uuid,
}

impl RecordingObject {
    pub(crate) fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
        }
    }

    pub(crate) fn payload(&self, name: &str) -> String {
        format!("{RECORDING_OBJECTS}/{}/payload/{name}", self.id)
    }

    pub(crate) fn thumbnail(&self) -> String {
        format!("{RECORDING_OBJECTS}/{}/thumbnail.jpg", self.id)
    }

    pub(crate) fn marker(&self, size: u64, revision: &RecordingRevision) -> String {
        format!(
            "{RECORDING_OBJECTS}/{}/complete.{size}.{}.{}",
            self.id, revision.kind, revision.digest
        )
    }
}

/// Existing backups in Clips and published immutable recordings share the same
/// logical name space. Incomplete transfers have no completion marker.
pub(crate) fn recording_inventory(legacy: &str, objects: &str) -> Result<Vec<LsJsonEntry>, String> {
    let mut entries = file_listing(legacy)?;
    entries.retain(|entry| {
        crate::bundle::safe_relative(&entry.path).ok().as_deref() == Some(&entry.path)
            && crate::setup::is_video_extension(Path::new(&entry.path))
    });
    let mut directories = std::collections::HashMap::<_, (Vec<_>, Vec<_>)>::new();
    for entry in file_listing(objects)? {
        let Some((id, child)) = entry.path.split_once('/') else {
            continue;
        };
        let Ok(id) = uuid::Uuid::parse_str(id) else {
            continue;
        };
        if !entry.path.starts_with(&format!("{id}/")) {
            continue;
        }
        let (payloads, markers) = directories.entry(id).or_default();
        if let Some(name) = child.strip_prefix("payload/") {
            if crate::bundle::safe_relative(name).ok().as_deref() == Some(name)
                && crate::setup::is_video_extension(Path::new(name))
            {
                let name = name.to_owned();
                payloads.push((name, entry));
            }
        } else if let Some(signature) = child.strip_prefix("complete.") {
            if entry.size == 0 {
                let mut fields = signature.split('.');
                if let (Some(size), Some(kind), Some(digest), None) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                {
                    if let (Ok(size), Some(revision)) =
                        (size.parse::<i64>(), RecordingRevision::parse(kind, digest))
                    {
                        if size > 0 {
                            markers.push((size, revision));
                        }
                    }
                }
            }
        }
    }
    for (id, (mut payloads, mut markers)) in directories {
        if payloads.len() != 1 || markers.len() != 1 {
            continue;
        }
        let (name, mut entry) = payloads.pop().unwrap();
        let (size, revision) = markers.pop().unwrap();
        if entry.size != size {
            continue;
        }
        entry.path = name;
        entry.object_id = Some(id);
        entry.expected_revision = Some(revision);
        entries.push(entry);
    }
    Ok(entries)
}

pub(crate) fn new_recording_args(config_path: &Path, local: &str, remote: &str) -> Vec<String> {
    let mut args = copyto_args(config_path, local, remote);
    args.push("--ignore-existing".into());
    args
}

/// A separate namespace keeps old flat names available only as a read fallback.
pub(crate) fn thumbnail_path(relative: &str) -> String {
    format!(
        "Thumbnails/by-path-v1/{:x}.jpg",
        Sha256::digest(relative.as_bytes())
    )
}

pub(crate) fn legacy_thumbnail_path(relative: &str) -> String {
    let file = relative.rsplit('/').next().unwrap_or(relative);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    format!("Thumbnails/{stem}.jpg")
}

pub(crate) fn thumbnail_cache_name(identity: &str, relative: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((identity.len() as u64).to_le_bytes());
    hash.update(identity.as_bytes());
    hash.update(relative.as_bytes());
    format!("{:x}.jpg", hash.finalize())
}

pub fn download_args(config_path: &Path, remote: &str, local: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["copyto".into(), remote.into(), local.into()]);
    args
}

pub fn deletefile_args(config_path: &Path, remote: &str) -> Vec<String> {
    let mut args = base_args(config_path);
    args.extend(["deletefile".into(), remote.into()]);
    args
}

#[derive(Debug, Deserialize)]
pub(crate) struct LsJsonEntry {
    #[serde(rename = "Path")]
    pub(crate) path: String,
    #[serde(rename = "Size")]
    pub(crate) size: i64,
    #[serde(rename = "ModTime")]
    mod_time: String,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
    #[serde(rename = "Hashes", default)]
    pub(crate) hashes: std::collections::HashMap<String, String>,
    #[serde(skip)]
    pub(crate) object_id: Option<uuid::Uuid>,
    #[serde(skip)]
    pub(crate) expected_revision: Option<RecordingRevision>,
    #[serde(skip)]
    pub(crate) verified_revision: Option<RecordingRevision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingRevision {
    pub(crate) kind: &'static str,
    pub(crate) digest: String,
}

impl RecordingRevision {
    pub(crate) fn parse(kind: &str, digest: &str) -> Option<Self> {
        let (kind, length) = match kind {
            "sha1" => ("sha1", 40),
            "md5" => ("md5", 32),
            "dropbox" => ("dropbox", 64),
            "sha256" => ("sha256", 64),
            _ => return None,
        };
        (digest.len() == length && digest.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| {
            Self {
                kind,
                digest: digest.to_ascii_lowercase(),
            }
        })
    }

    pub(crate) fn key(&self) -> String {
        format!("{}:{}", self.kind, self.digest)
    }

    pub(crate) fn matches_checksum(&self, output: &str) -> bool {
        output
            .split_whitespace()
            .next()
            .is_some_and(|checksum| self.digest.eq_ignore_ascii_case(checksum))
    }
}

impl LsJsonEntry {
    pub(crate) fn storage_path(&self) -> String {
        match self.object_id {
            Some(id) => RecordingObject { id }.payload(&self.path),
            None => format!("Clips/{}", self.path),
        }
    }

    pub(crate) fn deletion_paths(&self) -> Vec<String> {
        let file = self.storage_path();
        if let (Some(id), Some(revision), Ok(size)) = (
            self.object_id,
            &self.expected_revision,
            u64::try_from(self.size),
        ) {
            let object = RecordingObject { id };
            vec![file, object.marker(size, revision), object.thumbnail()]
        } else {
            vec![file, thumbnail_path(&self.path)]
        }
    }

    pub(crate) fn revision(&self, provider: &str) -> Option<RecordingRevision> {
        if let Some(revision) = &self.verified_revision {
            return Some(revision.clone());
        }
        let (kind, digest) = self.checksum(provider)?;
        Some(RecordingRevision {
            kind,
            digest: digest.to_ascii_lowercase(),
        })
    }

    pub(crate) fn as_remote_file(&self) -> RemoteFile {
        RemoteFile {
            path: self.path.clone(),
            size: self.size.max(0) as u64,
            mod_time: rfc3339_to_unix(&self.mod_time),
            recording_object: self.object_id.map(|id| id.to_string()),
        }
    }

    fn checksum(&self, provider: &str) -> Option<(&'static str, &str)> {
        if self.is_dir || self.size < 0 {
            return None;
        }
        for &hash_type in reconciliation_hash_types(provider) {
            let (name, len) = match hash_type {
                "sha1" => ("SHA-1", 40),
                "md5" => ("MD5", 32),
                "dropbox" => ("DropboxHash", 64),
                _ => continue,
            };
            if let Some((_, value)) = self.hashes.iter().find(|(kind, value)| {
                (kind.eq_ignore_ascii_case(hash_type) || kind.eq_ignore_ascii_case(name))
                    && value.len() == len
                    && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                return Some((hash_type, value));
            }
        }
        None
    }
}

pub(crate) fn recording_stat(json: &str) -> Result<LsJsonEntry, String> {
    let entry: LsJsonEntry =
        serde_json::from_str(json).map_err(|_| "The server recording could not be verified.")?;
    if entry.is_dir || entry.size < 0 {
        return Err("The server path does not identify a regular recording.".into());
    }
    Ok(entry)
}

#[cfg(test)]
pub(crate) fn reconciliation_checksum<'a>(
    provider: &str,
    rel: &str,
    size: u64,
    entries: &'a [LsJsonEntry],
) -> Option<(&'static str, &'a str)> {
    let [entry] = entries else {
        return None;
    };
    if entry.path != rel || u64::try_from(entry.size).ok() != Some(size) {
        return None;
    }
    entry.checksum(provider)
}

pub(crate) fn file_listing(json: &str) -> Result<Vec<LsJsonEntry>, String> {
    let entries: Vec<LsJsonEntry> =
        serde_json::from_str(json).map_err(|e| format!("bad lsjson output: {e}"))?;
    Ok(entries.into_iter().filter(|entry| !entry.is_dir).collect())
}

/// Parses `rclone lsjson -R --files-only` output. ModTime is RFC3339; parse
/// the "YYYY-MM-DDTHH:MM:SS" prefix manually (UTC assumed, fractional seconds
/// and offsets after the seconds field are ignored) to avoid a chrono dep.
pub fn parse_lsjson(json: &str) -> Result<Vec<RemoteFile>, String> {
    Ok(file_listing(json)?
        .iter()
        .map(LsJsonEntry::as_remote_file)
        .collect())
}

pub fn contains_recording(json: &str, provider: &str, relative: &str) -> Result<bool, String> {
    let files = file_listing(json)?;
    if provider == "dropbox" {
        let relative = relative.to_lowercase();
        return Ok(files
            .into_iter()
            .any(|entry| entry.path.to_lowercase() == relative));
    }
    Ok(files.into_iter().any(|entry| entry.path == relative))
}

/// Minimal RFC3339 → unix seconds (UTC). Parses the date/time prefix
/// (YYYY-MM-DDTHH:MM:SS), skips optional fractional seconds (.digits),
/// then parses timezone: Z or end-of-string → UTC; +/-HH:MM, +/-HHMM, or +/-HH
/// → apply offset. Formula: unix = wall_clock_seconds − offset_seconds.
/// Returns 0 on unparseable date/time prefix; lenient about invalid suffix
/// (treats it as UTC). Mod-time is display-only (diff window date column),
/// never a sync decision.
fn rfc3339_to_unix(s: &str) -> i64 {
    fn num(s: &str, a: usize, b: usize) -> Option<i64> {
        s.get(a..b)?.parse().ok()
    }
    let (y, mo, d) = match (num(s, 0, 4), num(s, 5, 7), num(s, 8, 10)) {
        (Some(y), Some(mo), Some(d)) => (y, mo, d),
        _ => return 0,
    };
    let (h, mi, sec) = match (num(s, 11, 13), num(s, 14, 16), num(s, 17, 19)) {
        (Some(h), Some(mi), Some(sec)) => (h, mi, sec),
        _ => return 0,
    };
    // days since epoch via civil-days algorithm (Howard Hinnant's days_from_civil)
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let wall_clock_seconds = days * 86400 + h * 3600 + mi * 60 + sec;

    // Parse timezone offset after the seconds field (position 19)
    let offset_seconds = if let Some(suffix) = s.get(19..) {
        // Skip optional fractional seconds: "." followed by digits
        let mut pos = 0;
        if suffix.starts_with('.') {
            pos = 1;
            while pos < suffix.len() && suffix.as_bytes()[pos].is_ascii_digit() {
                pos += 1;
            }
        }
        let tz_part = &suffix[pos..];

        if tz_part.is_empty() {
            // No timezone specified; assume UTC
            0
        } else if tz_part.starts_with('Z') {
            // UTC
            0
        } else if tz_part.starts_with('+') || tz_part.starts_with('-') {
            let sign = if tz_part.starts_with('+') { 1 } else { -1 };
            let tz = &tz_part[1..];

            // Try parsing HH:MM, HHMM, or HH
            let (hours, mins) = if let Some(colon_pos) = tz.find(':') {
                // Format: HH:MM
                match (
                    tz.get(..colon_pos).and_then(|s| s.parse::<i64>().ok()),
                    tz.get(colon_pos + 1..).and_then(|s| s.parse::<i64>().ok()),
                ) {
                    (Some(h), Some(m)) => (h, m),
                    _ => (0, 0), // Invalid; treat as UTC
                }
            } else if tz.len() >= 4 {
                // Format: HHMM
                match (
                    tz.get(..2).and_then(|s| s.parse::<i64>().ok()),
                    tz.get(2..4).and_then(|s| s.parse::<i64>().ok()),
                ) {
                    (Some(h), Some(m)) => (h, m),
                    _ => (0, 0),
                }
            } else if tz.len() >= 2 {
                // Format: HH
                match tz.get(..2).and_then(|s| s.parse::<i64>().ok()) {
                    Some(h) => (h, 0),
                    _ => (0, 0),
                }
            } else {
                (0, 0) // Invalid; treat as UTC
            };

            sign * (hours * 3600 + mins * 60)
        } else {
            // Invalid suffix; treat as UTC
            0
        }
    } else {
        // No suffix at all; assume UTC
        0
    };

    wall_clock_seconds - offset_seconds
}

pub fn identity(
    provider: &str,
    host: Option<&str>,
    user: Option<&str>,
    base_path: Option<&str>,
) -> String {
    let base = base_path.unwrap_or("");
    match provider {
        "sftp" => format!("sftp:{}@{}/{base}", user.unwrap_or(""), host.unwrap_or("")),
        p => format!("{p}/{base}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn cfg() -> &'static Path {
        Path::new("/cfg/rclone.conf")
    }

    #[test]
    fn account_and_both_folders_bind_the_storage_identity() {
        let account = account_id("drive", r#"{"provider":"drive","account_id":"user-a"}"#).unwrap();
        let parent = folder_id(
            r#"[{"Path":"Snippit","IsDir":true,"ID":"parent"}]"#,
            "Snippit",
        )
        .unwrap()
        .unwrap();
        let clips = folder_id(r#"[{"Path":"Clips","IsDir":true,"ID":"clips"}]"#, "Clips")
            .unwrap()
            .unwrap();
        let identity = OAuthIdentity::new("drive", Some("/archive/"), account, parent, clips);
        let same = OAuthIdentity::new(
            "drive",
            Some("archive"),
            "user-a".into(),
            "parent".into(),
            "clips".into(),
        );
        let replaced = OAuthIdentity::new(
            "drive",
            Some("archive"),
            "user-a".into(),
            "parent".into(),
            "new-clips".into(),
        );
        let shared = OAuthIdentity::new(
            "drive",
            None,
            "user-b".into(),
            "parent".into(),
            "clips".into(),
        );
        let key = identity.key().unwrap();
        assert_eq!(key, same.key().unwrap());
        assert_ne!(key, replaced.key().unwrap());
        assert_eq!(same.confirm_saved_key(Some(&key)).unwrap(), key);
        assert!(replaced.confirm_saved_key(Some(&key)).is_err());
        assert!(shared.confirm_saved_key(Some(&key)).is_err());
        assert!(identity.same_target_other_principal(&shared));
        assert!(OAuthIdentity::from_key(&key).is_some());
        assert!(OAuthIdentity::from_key("drive:690b4df5-f1c7-4f4f-91af-3699988289fc").is_none());
    }

    #[test]
    fn incomplete_identity_probes_fail_closed() {
        for json in [
            r#"{"provider":"drive","account_id":""}"#,
            r#"{"provider":"dropbox","account_id":"other-provider"}"#,
            r#"{"provider":"drive","account_id":"user","email":"unused"}"#,
        ] {
            assert!(account_id("drive", json).is_err());
        }
        for json in [
            r#"[{"Path":"Clips","IsDir":true}]"#,
            r#"[{"Path":"Clips","IsDir":false,"ID":"file"}]"#,
            r#"[{"Path":"Clips","IsDir":true,"ID":"real\tshortcut"}]"#,
            r#"[{"Path":"Clips","IsDir":true,"ID":"one"},{"Path":"Clips","IsDir":true,"ID":"two"}]"#,
        ] {
            assert!(folder_id(json, "Clips").is_err(), "{json}");
        }
        assert_eq!(folder_id("[]", "Clips").unwrap(), None);
    }

    #[test]
    fn base_args_pin_config_and_noninteractive_flags() {
        let args = base_args(cfg());
        assert_eq!(
            args,
            vec![
                "--config",
                "/cfg/rclone.conf",
                "--auto-confirm",
                "--log-level",
                "ERROR"
            ]
        );
    }

    #[test]
    fn sftp_password_enters_rclone_over_stdin_and_only_obscured_config_is_saved() {
        use std::process::{Command, Stdio};

        let stage =
            crate::reversible_trim::StagingDir::new(&std::env::temp_dir().join("sftp-config-test"))
                .unwrap();
        let temporary = stage.path().join("staged.conf");
        let config = stage.path().join("rclone.conf");
        let exe = crate::sync::test_sidecar("snippit-rclone");
        let dummy = "dummy-sftp-password-marker";
        let create = create_sftp_args(&temporary, "127.0.0.1", 1, "fixture", None);
        let obscure = obscure_password_args(&temporary);
        assert!(create
            .iter()
            .chain(&obscure)
            .all(|arg| !arg.contains(dummy)));
        let result = Command::new(&exe).args(create).output().unwrap();
        assert!(result.status.success());
        assert!(result.stdout.is_empty());
        let mut child = Command::new(&exe)
            .args(obscure)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&sftp_password_input(dummy).unwrap())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        let output = std::str::from_utf8(&result.stdout).unwrap().trim();
        assert!(!output.contains(dummy));
        assert!(!String::from_utf8_lossy(&result.stderr).contains(dummy));
        save_sftp_config(&temporary, &config, Some(output)).unwrap();
        let result = Command::new(exe)
            .args(base_args(&config))
            .args(["config", "dump"])
            .output()
            .unwrap();
        assert!(result.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(parsed["snippit"]["pass"], output);
        assert_eq!(parsed["snippit"]["host"], "127.0.0.1");
        assert!(sftp_password_input("invalid\nsecond line").is_err());
    }

    #[test]
    fn create_sftp_args_with_key_file_has_no_pass() {
        let args = create_sftp_args(
            cfg(),
            "nas.local",
            2222,
            "fixture",
            Some("/home/example/.ssh/id_ed25519"),
        );
        let joined = args.join(" ");
        assert!(joined.contains("key_file=/home/example/.ssh/id_ed25519"));
        assert!(!joined.contains("pass="));
    }

    #[test]
    fn thumbnail_keys_include_folders_extensions_and_cache_accounts() {
        let rel = "Monday/001.mp4";
        assert_ne!(thumbnail_path(rel), thumbnail_path("Tuesday/001.mp4"));
        assert_ne!(thumbnail_path(rel), thumbnail_path("Monday/001.mkv"));
        assert_eq!(
            legacy_thumbnail_path(rel),
            legacy_thumbnail_path("Tuesday/001.mkv")
        );
        assert_ne!(
            thumbnail_cache_name("a", rel),
            thumbnail_cache_name("b", rel)
        );
        assert_ne!(
            thumbnail_cache_name("a", rel),
            thumbnail_cache_name("a", "Tuesday/001.mp4")
        );
    }

    #[test]
    fn thumbnail_deletion_keeps_other_folders_and_legacy_fallback_intact() {
        use std::{fs, process::Command};

        let stage = crate::reversible_trim::StagingDir::new(
            &std::env::temp_dir().join("remote-thumbnail-test"),
        )
        .unwrap();
        let config = stage.path().join("rclone.conf");
        let server = stage.path().join("server");
        let source = stage.path().join("thumbnail.jpg");
        fs::write(&config, "[snippit]\ntype = local\n").unwrap();
        fs::write(&source, b"fixture image").unwrap();
        let recording = "Monday/001.mp4";
        let other_recording = "Tuesday/001.mkv";
        let remote = |name| format!("snippit:{}/{name}", server.display());
        let path = thumbnail_path(recording);
        let other = thumbnail_path(other_recording);
        let legacy = legacy_thumbnail_path(recording);
        let run = |args: Vec<String>| {
            let result = Command::new(crate::sync::test_sidecar("snippit-rclone"))
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        for thumbnail in [&path, &other, &legacy] {
            run(copyto_args(
                &config,
                source.to_str().unwrap(),
                &remote(thumbnail),
            ));
        }
        run(deletefile_args(&config, &remote(&path)));
        assert!(!server.join(&path).exists());
        assert!(server.join(&other).is_file());
        let restored = stage.path().join("legacy.jpg");
        run(download_args(
            &config,
            &remote(&legacy),
            restored.to_str().unwrap(),
        ));
        assert_eq!(fs::read(restored).unwrap(), b"fixture image");
    }

    #[test]
    fn create_oauth_args_names_the_provider() {
        let joined = create_oauth_args(cfg(), "dropbox").join(" ");
        assert!(joined.contains("config create snippit dropbox"));
    }

    #[test]
    fn remote_dir_joins_base_path_and_defaults_to_root() {
        assert_eq!(
            remote_dir(Some("backups"), "Clips"),
            "snippit:backups/Snippit/Clips"
        );
        assert_eq!(remote_dir(None, "Clips"), "snippit:Snippit/Clips");
        assert_eq!(remote_dir(Some("a/"), ""), "snippit:a/Snippit");
    }

    #[test]
    fn copyto_lsjson_deletefile_args_shape() {
        assert_eq!(
            copyto_args(cfg(), "/tmp/a.mp4", "snippit:Snippit/Clips/a.mp4")[..3].to_vec(),
            vec!["--config", "/cfg/rclone.conf", "--auto-confirm"]
        );
        let ls = lsjson_args(cfg(), "snippit:Snippit/Clips");
        assert!(
            ls.contains(&"lsjson".to_string())
                && ls.contains(&"-R".to_string())
                && ls.contains(&"--files-only".to_string())
        );
        let del = deletefile_args(cfg(), "snippit:Snippit/Clips/a.mp4");
        assert!(del.contains(&"deletefile".to_string()));
    }

    #[test]
    fn parse_lsjson_maps_path_size_and_rfc3339_modtime() {
        let json = r#"[{"Path":"sub/a.mp4","Name":"a.mp4","Size":1048576,
            "ModTime":"2026-07-06T10:00:00Z","IsDir":false}]"#;
        let files = parse_lsjson(json).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "sub/a.mp4");
        assert_eq!(files[0].size, 1048576);
        assert_eq!(files[0].mod_time, 1783332000);
    }

    #[test]
    fn rfc3339_to_unix_handles_timezone_offsets_and_fractional_seconds() {
        // All represent 2026-07-06T10:00:00Z = 1783332000
        assert_eq!(rfc3339_to_unix("2026-07-06T10:00:00Z"), 1783332000);
        assert_eq!(rfc3339_to_unix("2026-07-06T12:00:00+02:00"), 1783332000);
        assert_eq!(rfc3339_to_unix("2026-07-06T05:00:00-05:00"), 1783332000);
        assert_eq!(
            rfc3339_to_unix("2026-07-06T10:00:00.123456789Z"),
            1783332000
        );
        assert_eq!(rfc3339_to_unix("2026-07-06T12:00:00+0200"), 1783332000);
        assert_eq!(rfc3339_to_unix("2026-07-06T12:00:00+02"), 1783332000);
        // Without offset suffix, assume UTC
        assert_eq!(rfc3339_to_unix("2026-07-06T10:00:00"), 1783332000);
    }

    #[test]
    fn rfc3339_to_unix_never_panics_on_malformed_tz_suffix() {
        // Non-ASCII bytes in suffix: should not panic, treat as UTC (offset 0)
        assert_eq!(rfc3339_to_unix("2026-07-06T10:00:00+1à"), 1783332000);
        // Garbage timezone: should not panic, treat as UTC
        assert_eq!(rfc3339_to_unix("2026-07-06T10:00:00+xx:zz"), 1783332000);
    }

    #[test]
    fn parse_lsjson_rejects_garbage() {
        assert!(parse_lsjson("not json").is_err());
    }

    #[test]
    fn identity_formats_per_provider() {
        assert_eq!(
            identity(
                "sftp",
                Some("nas.local:22"),
                Some("milosz"),
                Some("backups")
            ),
            "sftp:milosz@nas.local:22/backups"
        );
        assert_eq!(identity("dropbox", None, None, None), "dropbox/");
    }
}
