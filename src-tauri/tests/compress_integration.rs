mod support;

use snippit_lib::export::{
    build_compress_pass_args, compute_target_bitrates, export_passes, ExportDevice, TrackConfig,
};

#[test]
fn two_pass_compress_lands_at_or_under_the_target_size() {
    let dir = std::env::temp_dir().join(format!("snippit-compress-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let src = dir.join("snippit_compress_src.mp4");
    let dst = dir.join("snippit_compress_dst.mp4");
    let passlog = dir.join("snippit_compress_passlog");
    let src_s = src.to_str().unwrap();
    let dst_s = dst.to_str().unwrap();
    let passlog_s = passlog.to_str().unwrap();

    // 10s test clip with one audio track.
    let gen = support::sidecar("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=10:size=640x360:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=10",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            src_s,
        ])
        .status()
        .expect("ffmpeg generate runs");
    assert!(gen.success(), "clip generation failed");

    let target_mb = 1.0;
    let (video_kbps, audio_kbps) = compute_target_bitrates(target_mb, 8.0).unwrap();
    let tracks = vec![TrackConfig {
        stream_index: 1,
        enabled: true,
        volume: 1.0,
    }];

    for pass in export_passes(ExportDevice::Cpu, true) {
        let args = build_compress_pass_args(
            src_s,
            1.0,
            9.0,
            dst_s,
            &tracks,
            video_kbps,
            audio_kbps,
            pass.number,
            passlog_s,
            &ExportDevice::Cpu,
        );
        let status = support::sidecar("ffmpeg")
            .args(&args)
            .status()
            .expect("ffmpeg pass runs");
        assert!(status.success(), "pass {} failed", pass.number);
    }

    let size = std::fs::metadata(&dst).expect("output exists").len() as f64;
    let target_bytes = target_mb * 1024.0 * 1024.0;
    // ABR rate control isn't exact; the 0.97 safety factor plus a 10% tolerance
    // is the "within tolerance of the requested target" bar from the design spec.
    assert!(
        size <= target_bytes * 1.10,
        "output {size} bytes exceeds {target_bytes} target by more than 10%"
    );
    assert!(size > 0.0, "output is empty");

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn size_reencode_keeps_an_mkv_container_and_two_audio_streams() {
    use snippit_lib::{
        export::ExportDevice,
        media::{build_size_reencode_args, reencode_container, StorageStreams},
    };
    use std::path::Path;
    let dir = std::env::temp_dir().join(format!("snippit-mkv-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let input = dir.join("input.mkv");
    let output = dir.join("output.mkv");
    let src = input.to_str().unwrap();
    let dst = output.to_str().unwrap();
    assert!(support::sidecar("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=128x96:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=2",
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
            src,
        ])
        .output()
        .unwrap()
        .status
        .success());
    let probe = |path| {
        let output = support::sidecar("ffprobe")
            .args([
                "-v",
                "error",
                "-of",
                "json",
                "-show_format",
                "-show_streams",
                path,
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        output.stdout
    };
    let input_streams = StorageStreams::from_probe(&probe(src)).unwrap();
    let args = build_size_reencode_args(src, dst, &input_streams, 180, 32, &ExportDevice::Cpu);
    assert!(!args.iter().any(|arg| arg == "-movflags"));
    assert!(support::sidecar("ffmpeg")
        .args(args)
        .output()
        .unwrap()
        .status
        .success());
    let encoded = probe(dst);
    let output_streams = StorageStreams::from_probe(&encoded).unwrap();
    input_streams.validate_output(&output_streams).unwrap();
    let meta = snippit_lib::probe::parse_ffprobe_json(&String::from_utf8_lossy(&encoded)).unwrap();
    assert!(meta.container.split(',').any(|item| item == "matroska"));
    assert_eq!(meta.audio_tracks.len(), 2);
    assert!(reencode_container(Path::new("some.webm")).is_none());
    std::fs::remove_dir_all(dir).unwrap();
}
