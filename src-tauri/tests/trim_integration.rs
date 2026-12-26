mod support;

use snippit_lib::export::{
    build_compress_pass_args, build_in_place_trim_args, build_trim_args,
    build_trim_compatible_args, build_trim_copy_args, ExportDevice, TrackConfig,
};

fn probe_duration(path: &str) -> f64 {
    let out = support::sidecar("ffprobe")
        .args([
            "-v",
            "quiet",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path,
        ])
        .output()
        .expect("ffprobe runs");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("duration parses")
}

#[test]
fn trims_a_generated_clip_to_requested_span() {
    let dir = std::env::temp_dir();
    let src = dir.join("snippit_src.mp4");
    let dst = dir.join("snippit_dst.mp4");
    let src_s = src.to_str().unwrap();
    let dst_s = dst.to_str().unwrap();

    // Generate a 6s 320x240 clip with a small GOP so keyframe-snapped trim is near-exact.
    let gen = support::sidecar("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=6:size=320x240:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:duration=6",
            "-c:v",
            "libx264",
            "-g",
            "15",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            src_s,
        ])
        .status()
        .expect("ffmpeg generate runs");
    assert!(gen.success(), "clip generation failed");

    // Trim 1.0 .. 3.0 -> expect ~2.0s.
    let trim = support::sidecar("ffmpeg")
        .args(build_trim_copy_args(src_s, 1.0, 3.0, dst_s))
        .status()
        .expect("ffmpeg trim runs");
    assert!(trim.success(), "trim failed");

    let d = probe_duration(dst_s);
    assert!((d - 2.0).abs() < 0.5, "expected ~2.0s, got {d}");

    // The fast path must respect an explicitly silent mix as well.
    let muted = [TrackConfig {
        stream_index: 1,
        enabled: false,
        volume: 1.0,
    }];
    let trim = support::sidecar("ffmpeg")
        .args(build_trim_args(src_s, 1.0, 3.0, dst_s, &muted))
        .status()
        .unwrap();
    assert!(trim.success());
    let streams = support::sidecar("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
            dst_s,
        ])
        .output()
        .unwrap();
    assert!(streams.status.success());
    assert_eq!(String::from_utf8_lossy(&streams.stdout).trim(), "video");

    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
}

#[test]
fn in_place_trim_copies_video_and_both_audio_streams() {
    let dir = std::env::temp_dir();
    let src = dir.join(format!("snippit-multitrack-{}.mkv", uuid::Uuid::new_v4()));
    let dst = src.with_extension("trim.mkv");
    let src = src.to_str().unwrap();
    let dst = dst.to_str().unwrap();

    let generated = support::sidecar("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=4:size=128x96:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:duration=4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:v",
            "libx264",
            "-g",
            "12",
            "-c:a:0",
            "aac",
            "-c:a:1",
            "flac",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=pol",
            src,
        ])
        .status()
        .unwrap();
    assert!(generated.success());
    let cut = support::sidecar("ffmpeg")
        .args(build_in_place_trim_args(src, 1.15, 2.75, dst))
        .output()
        .unwrap();
    assert!(
        cut.status.success(),
        "{}",
        String::from_utf8_lossy(&cut.stderr)
    );
    let duration = probe_duration(dst);
    assert!(
        (1.3..2.2).contains(&duration),
        "unexpected duration {duration}"
    );

    let probe = |path| {
        let out = support::sidecar("ffprobe")
            .args([
                "-v",
                "error",
                "-show_format",
                "-show_streams",
                "-show_packets",
                "-show_data_hash",
                "crc32",
                "-of",
                "json",
                path,
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let original = probe(src);
    let trimmed = probe(dst);
    for (index, codec) in ["h264", "aac", "flac"].into_iter().enumerate() {
        assert_eq!(trimmed["streams"][index]["codec_name"], codec);
        assert_eq!(
            trimmed["streams"][index]["tags"]["language"],
            original["streams"][index]["tags"]["language"]
        );
        let hashes = |json: &serde_json::Value| {
            json["packets"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|packet| packet["stream_index"].as_u64() == Some(index as u64))
                .map(|packet| packet["data_hash"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let before = hashes(&original);
        let after = hashes(&trimmed);
        assert!(!after.is_empty() && after.len() < before.len());
        assert!(before.windows(after.len()).any(|part| part == after));
    }

    std::fs::remove_file(src).unwrap();
    std::fs::remove_file(dst).unwrap();
}

#[test]
fn mixed_trim_keeps_audio_after_the_first_track_ends() {
    let dir = std::env::temp_dir().join(format!("snippit-unequal-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let source = dir.join("source.mkv");
    let output = dir.join("mix.mp4");
    let source = source.to_str().unwrap();
    let output = output.to_str().unwrap();
    let status = support::sidecar("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=4:size=128x96:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=4",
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
            source,
        ])
        .status()
        .unwrap();
    assert!(status.success());
    for streams in [[1, 2], [2, 1]] {
        let tracks = streams.map(|stream_index| TrackConfig {
            stream_index,
            enabled: true,
            volume: 1.0,
        });
        let passlog = dir.join("compress");
        let passlog = passlog.to_str().unwrap();
        for args in [
            vec![build_trim_args(source, 0.0, 3.0, output, &tracks)],
            vec![build_trim_compatible_args(
                source,
                0.0,
                3.0,
                output,
                &tracks,
                &ExportDevice::Cpu,
            )],
            vec![1, 2]
                .into_iter()
                .map(|pass| {
                    build_compress_pass_args(
                        source,
                        0.0,
                        3.0,
                        output,
                        &tracks,
                        350,
                        96,
                        pass,
                        passlog,
                        &ExportDevice::Cpu,
                    )
                })
                .collect(),
        ] {
            for pass in args {
                let encode = support::sidecar("ffmpeg").args(pass).output().unwrap();
                assert!(
                    encode.status.success(),
                    "{}",
                    String::from_utf8_lossy(&encode.stderr)
                );
            }
            let decoded = support::sidecar("ffmpeg")
                .args([
                    "-v", "error", "-ss", "2", "-i", output, "-map", "0:a:0", "-f", "s16le", "-",
                ])
                .output()
                .unwrap();
            assert!(decoded.status.success());
            assert!(decoded
                .stdout
                .chunks_exact(2)
                .any(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() > 100));
            assert!((probe_duration(output) - 3.0).abs() < 0.25);
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
