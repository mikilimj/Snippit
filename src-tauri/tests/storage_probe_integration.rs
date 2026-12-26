mod support;

use snippit_lib::{export::ExportDevice, media, probe::parse_ffprobe_json};
use std::path::PathBuf;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("snippit-storage-streams-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn storage_compression_keeps_two_audio_tracks_and_rejects_subtitles() {
    let stage = Fixture::new();
    let subtitle = stage.0.join("caption.srt");
    std::fs::write(&subtitle, "1\n00:00:00,000 --> 00:00:00,500\nFixture\n").unwrap();
    let cases = [
        ("ordinary.mp4", vec!["-map", "1:a", "-map", "1:a"], true),
        (
            "subtitles.mp4",
            vec!["-map", "2:s", "-c:s", "mov_text"],
            false,
        ),
    ];
    for (name, extra_map, supported) in cases {
        let path = stage.0.join(name);
        let output = support::sidecar("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=64x64:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-i",
            ])
            .arg(&subtitle)
            .args(["-map", "0:v"])
            .args(extra_map)
            .args(["-c:v", "libx264", "-c:a", "aac", "-threads", "1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = support::sidecar("ffprobe")
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let layout = media::StorageStreams::from_probe(&output.stdout);
        assert_eq!(layout.is_ok(), supported, "{name}");
        if supported {
            let meta = parse_ffprobe_json(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
            assert_eq!(meta.audio_tracks.len(), 2);
            let layout = layout.unwrap();
            let encoded = stage.0.join("encoded.mp4");
            let args = media::build_size_reencode_args(
                path.to_str().unwrap(),
                encoded.to_str().unwrap(),
                &layout,
                160,
                48,
                &ExportDevice::Cpu,
            );
            let output = support::sidecar("ffmpeg").args(args).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let output = support::sidecar("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-print_format",
                    "json",
                    "-show_format",
                    "-show_streams",
                ])
                .arg(&encoded)
                .output()
                .unwrap();
            assert!(output.status.success());
            let encoded = media::StorageStreams::from_probe(&output.stdout).unwrap();
            layout.validate_output(&encoded).unwrap();
        }
    }
}
