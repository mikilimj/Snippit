use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};

pub const STAGE_PREFIX: &str = ".snippit-trim-";
pub static FILE_EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn original_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".snippit-original");
    name.into()
}

pub fn original_exists(path: &Path) -> io::Result<bool> {
    match original_path(path).symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("The original backup path is occupied.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn file_version(meta: &Metadata) -> (u64, Option<std::time::SystemTime>) {
    (meta.len(), meta.modified().ok())
}

pub struct StagingDir(PathBuf);

impl StagingDir {
    pub fn new(source: &Path) -> io::Result<Self> {
        let parent = source
            .parent()
            .ok_or_else(|| io::Error::other("Clip has no folder."))?;
        let path = parent.join(format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    pub fn output(&self, source: &Path) -> PathBuf {
        self.0.join(source.file_name().expect("clip is a file"))
    }

    pub fn replace(&self, source: &Path, before: &Metadata) -> io::Result<()> {
        let output = self.output(source);
        File::open(&output)?.sync_all()?;
        let backup = original_path(source);
        let save_original = !original_exists(source)?;
        let staged_original = self.0.join("original.snippit-backup");
        if save_original {
            fs::copy(source, &staged_original)?;
            File::open(&staged_original)?.sync_all()?;
        }
        check_unchanged(source, before)?;
        if save_original {
            fs::rename(staged_original, &backup)?;
            #[cfg(unix)]
            File::open(source.parent().expect("clip has a folder"))?.sync_all()?;
        }
        fs::rename(output, source)
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn check_unchanged(path: &Path, before: &Metadata) -> io::Result<()> {
    let current = path.symlink_metadata()?;
    if !current.is_file() || file_version(&current) != file_version(before) {
        return Err(io::Error::other(
            "The clip changed while Snippit was working.",
        ));
    }
    Ok(())
}

pub fn restore(source: &Path, before: &Metadata) -> io::Result<()> {
    if !original_exists(source)? {
        return Err(io::Error::other("The original backup is missing."));
    }
    check_unchanged(source, before)?;
    fs::rename(original_path(source), source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_original_is_kept_and_restore_returns_its_bytes() {
        let root = std::env::temp_dir().join(format!("snippit-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source = root.join("clip.mp4");
        fs::write(&source, b"original").unwrap();
        let stage = StagingDir::new(&source).unwrap();
        for bytes in [b"first".as_slice(), b"second"] {
            let before = fs::metadata(&source).unwrap();
            fs::write(stage.output(&source), bytes).unwrap();
            stage.replace(&source, &before).unwrap();
            assert_eq!(fs::read(&source).unwrap(), bytes);
            assert_eq!(fs::read(original_path(&source)).unwrap(), b"original");
        }
        let before = fs::metadata(&source).unwrap();
        fs::write(&source, b"external change").unwrap();
        assert!(restore(&source, &before).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"external change");
        restore(&source, &fs::metadata(&source).unwrap()).unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"original");
        assert!(!original_exists(&source).unwrap());
        drop(stage);
        fs::remove_dir_all(root).unwrap();
    }
}
