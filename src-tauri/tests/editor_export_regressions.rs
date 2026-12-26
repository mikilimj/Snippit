mod support;

use serde_json::Value;
use snippit_lib::{
    export::{
        build_compress_pass_args_at_resolution, compute_export_bitrates, export_passes,
        ExportDevice, ExportResolution,
    },
    media::StorageStreams,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

struct Fixtures(PathBuf);

impl Fixtures {
    fn new() -> Self {
        let parent = dunce::canonicalize(std::env::temp_dir()).unwrap();
        let dir = parent.join(format!("snippit-editor-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn assert_success(command: &mut Command) -> Vec<u8> {
    let output = command.output().expect("run staged media tool");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn probe(path: &Path) -> Vec<u8> {
    assert_success(
        support::sidecar("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(path),
    )
}

#[test]
fn two_pass_export_can_write_half_resolution_at_a_tight_target() {
    let dir = Fixtures::new();
    let source = dir.path("source.mp4");
    let output = dir.path("half.mp4");
    let passlog = dir.path("x264");
    assert_success(
        support::sidecar("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x240:r=24:d=2",
                "-c:v",
                "libx264",
            ])
            .arg(&source),
    );

    let duration = 2.0;
    let target_mb = 0.035;
    let resolution = ExportResolution::Half;
    assert!(compute_export_bitrates(target_mb, duration, ExportResolution::Original).is_err());
    let (video, audio) = compute_export_bitrates(target_mb, duration, resolution).unwrap();
    for pass in export_passes(ExportDevice::Cpu, true) {
        let args = build_compress_pass_args_at_resolution(
            source.to_str().unwrap(),
            0.0,
            duration,
            output.to_str().unwrap(),
            &[],
            video,
            audio,
            pass.number,
            passlog.to_str().unwrap(),
            &ExportDevice::Cpu,
            resolution,
        );
        assert_success(support::sidecar("ffmpeg").args(args));
    }

    let result: Value = serde_json::from_slice(&probe(&output)).unwrap();
    let streams = result["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0]["width"], 160);
    assert_eq!(streams[0]["height"], 120);
}

#[test]
fn storage_compression_refuses_a_real_subtitle_stream() {
    let dir = Fixtures::new();
    let captions = dir.path("captions.srt");
    let source = dir.path("captioned.mkv");
    std::fs::write(
        &captions,
        "1\n00:00:00,000 --> 00:00:00,750\nTest caption\n",
    )
    .unwrap();
    assert_success(
        support::sidecar("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=s=128x96:d=1",
                "-i",
            ])
            .arg(&captions)
            .args([
                "-map", "0:v", "-map", "1:s", "-c:v", "libx264", "-c:s", "srt",
            ])
            .arg(&source),
    );
    let json = probe(&source);
    let info: Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(info["streams"][1]["codec_type"], "subtitle");
    assert!(StorageStreams::from_probe(&json).is_err());
}
