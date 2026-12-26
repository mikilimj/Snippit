use std::path::PathBuf;
use std::process::Command;

pub fn sidecar_path(name: &str) -> PathBuf {
    let path = std::path::Path::new(env!("CARGO_BIN_EXE_snippit"))
        .with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.is_file(),
        "Missing staged sidecar at {}. See Building from source in README.md.",
        path.display()
    );
    path
}

pub fn sidecar(name: &str) -> Command {
    Command::new(sidecar_path(name))
}
