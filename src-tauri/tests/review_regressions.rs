use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::{json, Value};
use snippit_lib::{
    export::{build_sequence_args, ExportDevice, Segment},
    library, media,
    relocate::{relocate_folder, Fanout, Outcome},
};

struct Fixtures(PathBuf);

impl Fixtures {
    fn new() -> Self {
        let parent = dunce::canonicalize(std::env::temp_dir()).expect("resolve temp directory");
        let path = parent.join(format!("snippit-review-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).expect("create isolated fixture directory");
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn media_tool(tool: &str, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    let exe = Path::new(env!("CARGO_BIN_EXE_snippit"))
        .with_file_name(format!("{tool}{}", std::env::consts::EXE_SUFFIX));
    let run = Command::new(&exe)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("run staged {}: {err}", exe.display()));
    assert!(
        run.status.success(),
        "{tool} exited with {}: {}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    run
}

fn probe_json(path: &Path) -> Vec<u8> {
    media_tool(
        "ffprobe",
        [
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
            path.to_str().unwrap(),
        ],
    )
    .stdout
}

fn probe(path: &Path) -> Value {
    serde_json::from_slice(&probe_json(path)).expect("ffprobe JSON")
}

fn stream_count(meta: &Value, stream_type: &str) -> usize {
    meta["streams"]
        .as_array()
        .expect("ffprobe streams")
        .iter()
        .filter(|stream| stream["codec_type"] == stream_type)
        .count()
}

fn rms_at(path: &Path, time: &str) -> f64 {
    let decoded = media_tool(
        "ffmpeg",
        [
            "-v",
            "error",
            "-ss",
            time,
            "-i",
            path.to_str().unwrap(),
            "-t",
            "0.5",
            "-map",
            "0:a:0",
            "-ac",
            "1",
            "-ar",
            "48000",
            "-f",
            "s16le",
            "pipe:1",
        ],
    );
    assert_eq!(
        decoded.stdout.len(),
        48_000,
        "expected half a second of PCM"
    );
    let power = decoded
        .stdout
        .chunks_exact(2)
        .map(|pair| f64::from(i16::from_le_bytes([pair[0], pair[1]])).powi(2))
        .sum::<f64>();
    (power / 24_000.0).sqrt()
}

#[test]
fn video_only_segment_contributes_silence_before_mixed_audio() {
    let dir = Fixtures::new();
    let silent = dir.path("video-only.mp4");
    let audible = dir.path("two-track.mkv");
    let output = dir.path("sequence.mp4");
    media_tool(
        "ffmpeg",
        [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x96:r=24:d=1",
            "-c:v",
            "libx264",
            "-an",
            silent.to_str().unwrap(),
        ],
    );
    media_tool(
        "ffmpeg",
        [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x96:r=24:d=1",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=mono:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=1",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            audible.to_str().unwrap(),
        ],
    );
    assert_eq!(stream_count(&probe(&silent), "audio"), 0);
    assert_eq!(stream_count(&probe(&audible), "audio"), 2);

    let segments: Vec<Segment> = serde_json::from_value(json!([
        { "input": silent, "inSecs": 0.0, "outSecs": 1.0, "tracks": [] },
        { "input": audible, "inSecs": 0.0, "outSecs": 1.0, "tracks": [
            { "streamIndex": 1, "enabled": true, "volume": 1.0 },
            { "streamIndex": 2, "enabled": true, "volume": 0.5 }
        ] }
    ]))
    .expect("decode the sequence request sent by the editor");
    media_tool(
        "ffmpeg",
        build_sequence_args(
            &segments,
            160,
            96,
            None,
            output.to_str().unwrap(),
            &ExportDevice::Cpu,
            None,
        ),
    );

    let meta = probe(&output);
    assert_eq!(stream_count(&meta, "video"), 1);
    assert_eq!(stream_count(&meta, "audio"), 1);
    let duration: f64 = meta["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (duration - 2.0).abs() < 0.1,
        "unexpected duration: {duration}"
    );
    let silent_rms = rms_at(&output, "0.2");
    let mixed_rms = rms_at(&output, "1.2");
    assert!(
        silent_rms < 8.0,
        "video-only interval was audible: RMS {silent_rms}"
    );
    assert!(
        mixed_rms > 100.0,
        "enabled second track was lost: RMS {mixed_rms}"
    );
}

#[test]
fn storage_compression_rejects_a_source_with_two_camera_streams() {
    let dir = Fixtures::new();
    let source = dir.path("two-cameras.mp4");
    media_tool(
        "ffmpeg",
        [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x240:r=24:d=2",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x96:r=24:d=2",
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-c:v",
            "libx264",
            "-crf",
            "10",
            source.to_str().unwrap(),
        ],
    );
    let json = probe_json(&source);
    let before = serde_json::from_slice(&json).expect("ffprobe JSON");
    assert_eq!(stream_count(&before, "video"), 2);
    assert!(
        media::StorageStreams::from_probe(&json).is_err(),
        "storage preflight accepted two camera streams"
    );
}

#[test]
fn recording_created_during_relocation_is_moved_before_completion() {
    let dir = Fixtures::new();
    let source = dir.path("watched");
    let dest = dir.path("destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("first.mp4"), b"first recording").unwrap();
    let late = source.join("late.mp4");
    let conn = library::open_db(&dir.path("library.db")).unwrap();
    let mut created = false;
    let first = relocate_folder(
        &conn,
        &source,
        &dest,
        Fanout::CopyPerFile,
        &|| false,
        &mut |_, _, _| {
            if !created {
                fs::write(&late, b"recorded during relocation").unwrap();
                created = true;
            }
        },
    );
    assert!(
        created,
        "the move never reported progress: {:?}",
        first.err()
    );
    assert_eq!(
        fs::read(dest.join("first.mp4")).unwrap(),
        b"first recording"
    );

    if matches!(first, Ok(Outcome::Completed)) {
        assert!(
            !late.exists(),
            "move reported completion with recording still at source"
        );
    } else {
        assert_eq!(fs::read(&late).unwrap(), b"recorded during relocation");
        let resumed = relocate_folder(
            &conn,
            &source,
            &dest,
            Fanout::CopyPerFile,
            &|| false,
            &mut |_, _, _| {},
        )
        .expect("incomplete move can be resumed");
        assert!(matches!(resumed, Outcome::Completed));
    }
    assert!(!late.exists(), "source recording was left behind");
    assert_eq!(
        fs::read(dest.join("late.mp4")).unwrap(),
        b"recorded during relocation"
    );
}
