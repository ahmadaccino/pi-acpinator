//! Private temp files (`0600`, never pre-existing) that clean themselves up.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub struct TempFile(PathBuf);

impl TempFile {
    /// Write `contents` to a fresh `pi-acpinator-<uuid><suffix>` in the temp dir.
    pub fn write(suffix: &str, contents: &str) -> Result<Self> {
        let path =
            std::env::temp_dir().join(format!("pi-acpinator-{}{suffix}", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = options
            .open(&path)
            .with_context(|| format!("failed to create {}", path.display()))?;
        let file = Self(path);
        let written = handle.write_all(contents.as_bytes());
        // close before Drop can unlink it: removing an open file fails on Windows
        drop(handle);
        written.with_context(|| format!("failed to write {}", file.0.display()))?;
        Ok(file)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_then_removes_on_drop() {
        let file = TempFile::write("-test.json", "{}").unwrap();
        let path = file.path().to_path_buf();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(file);
        assert!(!path.exists());
    }
}
