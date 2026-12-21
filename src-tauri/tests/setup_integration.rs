use snippit_lib::setup::complete_setup_at;
use std::fs;
use std::path::PathBuf;

fn unique_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "snippit_setup_it_{name}_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn complete_setup_end_to_end_import_mode_populates_clips_and_settings() {
    let root = unique_dir("root");
    let config_dir = unique_dir("config");
    let source = unique_dir("source");
    fs::write(source.join("gameplay.mp4"), b"fake video bytes").unwrap();
    fs::write(source.join("readme.txt"), b"not a clip").unwrap();

    let result = complete_setup_at(&root, &config_dir, "import", Some(&source)).unwrap();

    assert!(result.warnings.is_empty());
    assert!(root.join("Clips").join("gameplay.mp4").exists());
    assert!(!root.join("Clips").join("readme.txt").exists());
    assert!(root.join("Exports").is_dir());
    assert!(root.join("Cache").is_dir());
    assert!(root.join("settings.json").exists());
    assert!(config_dir.join("root.json").exists());

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&config_dir);
    let _ = fs::remove_dir_all(&source);
}

#[test]
fn setup_keeps_occupied_clips_and_the_existing_writability_marker() {
    let dir = unique_dir("collisions");
    let root = dir.join("root");
    let clips = root.join("Clips");
    let source = dir.join("incoming");
    fs::create_dir_all(&clips).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(clips.join("clip.mp4"), b"keep").unwrap();
    fs::write(clips.join("clip (2).mp4"), b"also keep").unwrap();
    fs::write(clips.join("clip (3).mp4.snippit-original"), b"old backup").unwrap();
    fs::write(source.join("clip.mp4"), b"copy").unwrap();
    let marker = root.join(".snippit_write_test");
    fs::write(&marker, b"keep marker").unwrap();

    let result = complete_setup_at(&root, &dir.join("config"), "import", Some(&source)).unwrap();
    assert_eq!(fs::read(clips.join("clip.mp4")).unwrap(), b"keep");
    assert_eq!(fs::read(clips.join("clip (2).mp4")).unwrap(), b"also keep");
    assert_eq!(fs::read(clips.join("clip (4).mp4")).unwrap(), b"copy");
    assert!(result.warnings.iter().any(|w| w.contains("clip (4).mp4")));
    assert!(snippit_lib::setup::is_writable(&root));
    assert_eq!(fs::read(marker).unwrap(), b"keep marker");
    assert_eq!(fs::read_dir(clips).unwrap().count(), 4);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn setup_keeps_recordings_when_import_source_is_already_clips() {
    let dir = unique_dir("same-source");
    let clips = dir.join("Clips");
    fs::create_dir(&clips).unwrap();
    fs::write(clips.join("a.mp4"), b"original").unwrap();
    let result = complete_setup_at(&dir, &dir.join("config"), "import", Some(&clips)).unwrap();
    assert!(result
        .warnings
        .iter()
        .any(|message| message.contains("already in Clips")));
    assert_eq!(fs::read(clips.join("a.mp4")).unwrap(), b"original");
    assert_eq!(fs::read_dir(clips).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}
