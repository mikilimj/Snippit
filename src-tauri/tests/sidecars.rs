mod support;

#[test]
fn sidecars_are_beside_the_app() {
    for name in ["ffmpeg", "ffprobe", "snippit-rclone"] {
        let version = if name == "snippit-rclone" {
            "version"
        } else {
            "-version"
        };
        let output = support::sidecar(name).arg(version).output().unwrap();
        assert!(output.status.success(), "Could not run bundled {name}");
    }
}
