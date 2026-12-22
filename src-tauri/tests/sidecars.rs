#[test]
fn sidecars_are_beside_the_app() {
    let app = std::path::Path::new(env!("CARGO_BIN_EXE_snippit"));
    for name in ["ffmpeg", "ffprobe", "snippit-rclone"] {
        let path = app.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        assert!(path.is_file(), "Missing sidecar: {}", path.display());
    }
}
