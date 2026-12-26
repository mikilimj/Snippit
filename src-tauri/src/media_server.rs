use crate::library::MediaPath;
use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tower_http::cors::CorsLayer;

/// Chunk size for streamed file reads. Small enough that a client abort stops
/// disk I/O almost immediately, large enough to keep syscall overhead low.
const STREAM_CHUNK: usize = 64 * 1024;

#[derive(Deserialize)]
struct FileQuery {
    path: String,
    token: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GeneratedKind {
    Video,
    Audio,
    Thumbnail,
}

#[derive(Clone)]
struct GeneratedFile {
    target: PathBuf,
    source: Option<String>,
    kind: GeneratedKind,
    version: i64,
}

pub struct MediaAccess {
    config_dir: PathBuf,
    token: String,
    selected: Mutex<HashMap<String, PathBuf>>,
    generated: Mutex<HashMap<String, GeneratedFile>>,
}

impl MediaAccess {
    fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            token: uuid::Uuid::new_v4().simple().to_string(),
            selected: Mutex::default(),
            generated: Mutex::default(),
        }
    }

    pub fn select_video(&self, path: &str) -> Result<(), String> {
        let target = regular_file(path).ok_or("The selected video is unavailable.")?;
        self.selected
            .lock()
            .unwrap()
            .insert(path.to_owned(), target);
        Ok(())
    }

    /// Once the native selection is indexed, the index controls access, including
    /// revocation on removal and replacement during a bundle import.
    pub fn finish_selection(&self, path: &str) {
        self.selected.lock().unwrap().remove(path);
    }

    pub fn source(&self, path: &str) -> Result<PathBuf, String> {
        let selected = self.selected.lock().unwrap().get(path).cloned();
        if let Some(target) = selected {
            return regular_file(path)
                .filter(|actual| *actual == target)
                .ok_or_else(|| "The selected video moved or is unavailable.".into());
        }
        let root = self.library_root().ok_or(crate::MEDIA_ACCESS_DENIED)?;
        if !crate::library::contains_media_path(&root.join("library.db"), path, MediaPath::Clip)? {
            return Err(crate::MEDIA_ACCESS_DENIED.into());
        }
        regular_non_link(path).ok_or_else(|| format!("Clip is missing or unavailable: {path}"))
    }

    pub fn video(&self, path: &str) -> Option<(String, PathBuf)> {
        if let Some(file) = self.generated(path, GeneratedKind::Video) {
            return Some((file.source?, file.target));
        }
        self.source(path)
            .ok()
            .map(|target| (path.to_owned(), target))
    }

    pub fn audio(&self, path: &str) -> Option<PathBuf> {
        self.generated(path, GeneratedKind::Audio)
            .map(|file| file.target)
    }

    pub fn register_generated(
        &self,
        path: &str,
        source: Option<&str>,
        kind: GeneratedKind,
    ) -> Result<(), String> {
        let target = regular_non_link(path).ok_or("The preview cache file is unavailable.")?;
        self.generated.lock().unwrap().insert(
            path.to_owned(),
            GeneratedFile {
                version: crate::preview_file_version(&target),
                target,
                source: source.map(str::to_owned),
                kind,
            },
        );
        Ok(())
    }

    pub fn evict_audio_preview(&self, path: &str) -> Result<(), String> {
        let mut files = self.generated.lock().unwrap();
        let Some(file) = files.get(path) else {
            return Ok(());
        };
        if file.kind != GeneratedKind::Audio {
            return Err("Only generated audio previews can be discarded.".into());
        }
        let source = file.source.as_deref().ok_or("Preview has no source.")?;
        self.source(source)?;
        if regular_non_link(path).as_ref() == Some(&file.target)
            && crate::preview_file_version(&file.target) == file.version
        {
            std::fs::remove_file(&file.target).map_err(|e| e.to_string())?;
        }
        files.remove(path);
        Ok(())
    }

    fn generated(&self, path: &str, kind: GeneratedKind) -> Option<GeneratedFile> {
        let file = self.generated.lock().unwrap().get(path).cloned()?;
        if file.kind != kind || regular_non_link(path)? != file.target {
            return None;
        }
        if let Some(source) = &file.source {
            self.source(source).ok()?;
        }
        Some(file)
    }

    fn library_root(&self) -> Option<PathBuf> {
        crate::setup::read_pointer_file(&self.config_dir).map(PathBuf::from)
    }

    fn http_file(&self, path: &str) -> Option<PathBuf> {
        if let Some((_, target)) = self.video(path) {
            return Some(target);
        }
        if let Some(file) = self.generated(path, GeneratedKind::Thumbnail) {
            return Some(file.target);
        }
        let root = self.library_root()?;
        if !crate::library::contains_media_path(
            &root.join("library.db"),
            path,
            MediaPath::Thumbnail,
        )
        .ok()?
        {
            return None;
        }
        let cache_dir = dunce::canonicalize(root.join("Cache").join("thumbnails")).ok()?;
        regular_non_link(path).filter(|target| target.parent() == Some(cache_dir.as_path()))
    }
}

fn regular_file(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let target = dunce::canonicalize(path).ok()?;
    target.is_file().then_some(target)
}

// An indexed or cached file must not be a link to a different file.
fn regular_non_link(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let parent = dunce::canonicalize(path.parent()?).ok()?;
    let target = parent.join(path.file_name()?);
    std::fs::symlink_metadata(&target)
        .ok()?
        .is_file()
        .then_some(target)
}

/// Serves a local file with HTTP range support, streaming the body in chunks.
/// Media elements request open-ended ranges (`bytes=N-`) and abort once their
/// buffer is full, so the response must be backpressure-driven: buffering the
/// whole range up front would read entire multi-GB videos into memory on every
/// buffer top-up, starving concurrent audio-track streams.
async fn serve_file(
    State(access): State<Arc<MediaAccess>>,
    headers: HeaderMap,
    Query(q): Query<FileQuery>,
) -> impl IntoResponse {
    if q.token.as_deref() != Some(access.token.as_str()) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let path = q.path;
    let ext = Path::new(&path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = mime_for_ext(&ext);
    let Ok(Some(target)) = tokio::task::spawn_blocking(move || access.http_file(&path)).await
    else {
        return StatusCode::FORBIDDEN.into_response();
    };

    let mut file = match tokio::fs::File::open(target).await {
        Ok(f) => f,
        Err(e) => {
            let status = if e.kind() == std::io::ErrorKind::NotFound {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::FORBIDDEN
            };
            return (status, Body::empty()).into_response();
        }
    };

    let len = match file.metadata().await {
        Ok(m) if m.is_file() => m.len(),
        _ => return StatusCode::FORBIDDEN.into_response(),
    };

    if let Some(range_str) = headers.get("range").and_then(|v| v.to_str().ok()) {
        if let Some((start, end)) = parse_byte_range(range_str, len) {
            let count = end - start + 1;
            if file.seek(SeekFrom::Start(start)).await.is_ok() {
                let stream = ReaderStream::with_capacity(file.take(count), STREAM_CHUNK);
                return (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        (header::CONTENT_TYPE, mime.to_string()),
                        (header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}")),
                        (header::CONTENT_LENGTH, count.to_string()),
                        (header::ACCEPT_RANGES, "bytes".to_string()),
                        (header::CACHE_CONTROL, "no-store".to_string()),
                        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                    ],
                    Body::from_stream(stream),
                )
                    .into_response();
            }
        }
        return (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
        )
            .into_response();
    }

    let stream = ReaderStream::with_capacity(file, STREAM_CHUNK);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime.to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::ACCEPT_RANGES, "bytes".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn request(
        access: &Arc<MediaAccess>,
        path: &str,
        token: Option<&str>,
        range: Option<&str>,
    ) -> axum::response::Response {
        let mut headers = HeaderMap::new();
        if let Some(range) = range {
            headers.insert(header::RANGE, range.parse().unwrap());
        }
        serve_file(
            State(access.clone()),
            headers,
            Query(FileQuery {
                path: path.to_owned(),
                token: token.map(str::to_owned),
            }),
        )
        .await
        .into_response()
    }

    #[test]
    fn audio_invalidation_cannot_remove_a_leased_video() {
        let fixture = crate::reversible_trim::StagingDir::new(
            &std::env::temp_dir().join("preview-retry-lease"),
        )
        .unwrap();
        let original = fixture.path().join("input.mp4");
        let preview = fixture.path().join("12.mp4");
        std::fs::write(&original, b"source").unwrap();
        std::fs::write(&preview, b"preview").unwrap();
        let access = MediaAccess::new(fixture.path().to_owned());
        access.select_video(original.to_str().unwrap()).unwrap();
        access
            .register_generated(
                preview.to_str().unwrap(),
                original.to_str(),
                GeneratedKind::Video,
            )
            .unwrap();
        let _lease = crate::cache::CompletedPreviews::prepare(&preview).unwrap();

        let _ = access.evict_audio_preview(preview.to_str().unwrap());
        assert_eq!(std::fs::read(&preview).unwrap(), b"preview");
        assert!(access.video(preview.to_str().unwrap()).is_some());
    }

    #[test]
    fn reads_require_a_session_token_and_an_approved_file() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root = std::env::temp_dir().join(format!("snippit-test-{}", uuid::Uuid::new_v4()));
            let config = root.join("config");
            let thumbs = root.join("Cache").join("thumbnails");
            std::fs::create_dir_all(&thumbs).unwrap();
            crate::setup::write_pointer_file(&config, root.to_str().unwrap()).unwrap();

            let fixture = |path: PathBuf| {
                std::fs::write(&path, b"0123456789").unwrap();
                path.into_os_string().into_string().unwrap()
            };
            let selected = fixture(root.join("selected.mp4"));
            let indexed = fixture(root.join("indexed.mp4"));
            let unrelated = fixture(root.join("unrelated.mp4"));
            let thumbnail = fixture(thumbs.join("indexed.jpg"));
            let cached_video = fixture(root.join("preview.mp4"));
            let cached_audio = fixture(root.join("preview.m4a"));
            let remote_thumb = fixture(root.join("remote.jpg"));
            let conn = crate::library::open_db(&root.join("library.db")).unwrap();
            let clip = crate::library::upsert_clip(
                &conn,
                &indexed,
                &crate::probe::ClipMeta {
                    duration_secs: 1.0,
                    width: 1,
                    height: 1,
                    container: "mp4".into(),
                    video_codec: "h264".into(),
                    audio_tracks: vec![],
                    captured_at: None,
                    file_mtime: None,
                },
                Some(&thumbnail),
            )
            .unwrap();

            let access = Arc::new(MediaAccess::new(config));
            let token = Some(access.token.as_str());
            access.select_video(&selected).unwrap();
            let alias = root.join(".").join("selected.mp4");
            assert_ne!(alias.to_str().unwrap(), selected);
            assert_eq!(
                request(&access, alias.to_str().unwrap(), token, None)
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
            for bad_token in [None, Some("invalid")] {
                assert_eq!(
                    request(&access, &selected, bad_token, None).await.status(),
                    StatusCode::FORBIDDEN
                );
            }
            for path in [&unrelated, &cached_video, &cached_audio, &remote_thumb] {
                assert_eq!(
                    request(&access, path, token, Some("bytes=1-3"))
                        .await
                        .status(),
                    StatusCode::FORBIDDEN
                );
            }
            access
                .register_generated(&cached_video, Some(&indexed), GeneratedKind::Video)
                .unwrap();
            access
                .register_generated(&cached_audio, Some(&indexed), GeneratedKind::Audio)
                .unwrap();
            access
                .register_generated(&remote_thumb, None, GeneratedKind::Thumbnail)
                .unwrap();
            assert!(access.audio(&cached_audio).is_some());
            assert!(access.audio(&unrelated).is_none());
            for path in [
                &selected,
                &indexed,
                &cached_video,
                &thumbnail,
                &remote_thumb,
            ] {
                let response = request(&access, path, token, Some("bytes=1-3")).await;
                assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 1-3/10");
                assert_eq!(
                    axum::body::to_bytes(response.into_body(), 10)
                        .await
                        .unwrap()
                        .as_ref(),
                    b"123"
                );
            }
            access.select_video(&indexed).unwrap();
            access.finish_selection(&indexed);
            assert!(access.source(&indexed).is_ok());
            std::fs::remove_file(&indexed).unwrap();
            assert!(access.source(&indexed).unwrap_err().contains("missing"));
            std::fs::write(&indexed, b"restored").unwrap();
            crate::library::remove_clip(&conn, clip.id).unwrap();
            for path in [&indexed, &cached_video, &thumbnail] {
                assert_eq!(
                    request(&access, path, token, None).await.status(),
                    StatusCode::FORBIDDEN
                );
            }
            assert!(access.audio(&cached_audio).is_none());
            drop(conn);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_selected_symlink_cannot_grant_access_to_a_new_target() {
        let root = std::env::temp_dir().join(format!("snippit-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let selected = root.join("selected.mp4");
        let unrelated = root.join("unrelated.mp4");
        let link = root.join("link.mp4");
        for path in [&selected, &unrelated] {
            std::fs::write(path, b"fixture").unwrap();
        }
        std::os::unix::fs::symlink(&selected, &link).unwrap();
        let access = MediaAccess::new(root.join("config"));
        let link_str = link.to_str().unwrap();
        access.select_video(link_str).unwrap();
        assert!(access.source(link_str).is_ok());

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&unrelated, &link).unwrap();
        assert!(access.source(link_str).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mime_for_ext_covers_video_audio_and_thumbnail_images() {
        assert_eq!(mime_for_ext("mp4"), "video/mp4");
        assert_eq!(mime_for_ext("mov"), "video/mp4");
        assert_eq!(mime_for_ext("m4a"), "audio/mp4");
        assert_eq!(mime_for_ext("mkv"), "video/x-matroska");
        // thumbnails must be served as real images so <img> renders them
        assert_eq!(mime_for_ext("jpg"), "image/jpeg");
        assert_eq!(mime_for_ext("jpeg"), "image/jpeg");
        assert_eq!(mime_for_ext("png"), "image/png");
        assert_eq!(mime_for_ext("unknown"), "application/octet-stream");
    }

    #[test]
    fn range_explicit_bounds() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-1999", 1000), Some((500, 999)));
    }

    #[test]
    fn range_open_ended_covers_rest_of_file() {
        assert_eq!(parse_byte_range("bytes=0-", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=990-", 1000), Some((990, 999)));
    }

    #[test]
    fn range_suffix_returns_last_n_bytes() {
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        // suffix longer than the file clamps to the whole file
        assert_eq!(parse_byte_range("bytes=-5000", 1000), Some((0, 999)));
    }

    #[test]
    fn range_invalid_is_rejected() {
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None); // start past EOF
        assert_eq!(parse_byte_range("bytes=50-10", 1000), None); // inverted
        assert_eq!(parse_byte_range("bytes=-0", 1000), None); // empty suffix
        assert_eq!(parse_byte_range("bytes=-", 1000), None);
        assert_eq!(parse_byte_range("items=0-10", 1000), None); // wrong unit
    }
}

/// Maps a lowercased file extension to a Content-Type. `.mov` is advertised as
/// `video/mp4` (ISOBMFF-compatible) so every WebView accepts it; `.m4a`/`.aac`
/// as `audio/mp4` for extracted audio tracks; image types cover thumbnails.
fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "mp4" | "m4v" | "mov" => "video/mp4",
        "m4a" | "aac" => "audio/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

fn parse_byte_range(range_str: &str, len: u64) -> Option<(u64, u64)> {
    let s = range_str.strip_prefix("bytes=")?;
    let dash = s.find('-')?;
    let start_str = s[..dash].trim();
    // Suffix form `bytes=-N`: the last N bytes (GStreamer probes trailing
    // metadata like the mp4 moov atom this way).
    if start_str.is_empty() {
        let suffix: u64 = s[dash + 1..].trim().parse().ok()?;
        if suffix == 0 || len == 0 {
            return None;
        }
        return Some((len.saturating_sub(suffix), len - 1));
    }
    let start: u64 = start_str.parse().ok()?;
    let end: u64 = s[dash + 1..]
        .trim()
        .parse()
        .unwrap_or(len.saturating_sub(1));
    if start >= len || end < start {
        return None;
    }
    Some((start, end.min(len - 1)))
}

/// Starts the local media HTTP server and returns its authenticated endpoint.
/// This is the delivery mechanism for <video> playback: real HTTP works
/// uniformly on Linux (WebKitGTK), Windows (WebView2), and macOS (WKWebView),
/// whereas custom URI scheme protocols are unreliable for media in WebKitGTK 2.52+.
pub fn start(config_dir: PathBuf) -> (String, Arc<MediaAccess>) {
    let std_listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("failed to bind media HTTP server");
    std_listener.set_nonblocking(true).unwrap();
    let port = std_listener.local_addr().unwrap().port();

    let access = Arc::new(MediaAccess::new(config_dir));
    let endpoint = format!("http://127.0.0.1:{port}/file?token={}", access.token);
    let router = Router::new()
        .route("/file", get(serve_file))
        .with_state(access.clone())
        .layer(CorsLayer::permissive());

    tauri::async_runtime::spawn(async move {
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        axum::serve(listener, router).await.unwrap();
    });

    (endpoint, access)
}
