use std::{env, fs, path::PathBuf};

fn main() {
    tauri_build::build();

    // Cargo's per-package layout adds a directory, so tauri-build stages
    // sidecars in <profile>/build instead of beside the executable.
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let package = out.ancestors().nth(2).unwrap();
    if package.ends_with("build/snippit") {
        let staged = package.parent().unwrap();
        let profile = staged.parent().unwrap();
        let suffix = if env::var("CARGO_CFG_TARGET_OS").unwrap() == "windows" {
            ".exe"
        } else {
            ""
        };
        for name in ["ffmpeg", "ffprobe", "snippit-rclone"] {
            let file = format!("{name}{suffix}");
            fs::rename(staged.join(&file), profile.join(&file))
                .unwrap_or_else(|e| panic!("Failed to stage {file}: {e}"));
        }
    }
}
