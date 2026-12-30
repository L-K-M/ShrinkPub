//! File metadata helpers shared by the window commands.

use std::path::Path;
use std::time::UNIX_EPOCH;

/// Modification time in milliseconds since the Unix epoch, when the filesystem
/// provides one after the epoch.
pub fn modified_ms(metadata: &std::fs::Metadata) -> Option<u64> {
    let elapsed = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// True when `path` names an existing regular file. Used by the window to
/// check that a finished row's output copy is still beside the original.
#[tauri::command]
pub fn output_exists(path: String) -> bool {
    Path::new(&path).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "shrinkpub-files-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn output_exists_accepts_only_regular_files() {
        let dir = TempDir::new();
        let file = dir.0.join("Book.epub");
        std::fs::write(&file, b"book").unwrap();

        assert!(output_exists(file.to_string_lossy().into_owned()));
        assert!(!output_exists(dir.0.to_string_lossy().into_owned()));
        assert!(!output_exists(
            dir.0.join("Missing.epub").to_string_lossy().into_owned()
        ));
    }

    #[test]
    fn modified_time_is_reported_for_a_written_file() {
        let dir = TempDir::new();
        let file = dir.0.join("Book.epub");
        std::fs::write(&file, b"book").unwrap();
        let metadata = std::fs::metadata(&file).unwrap();

        assert!(modified_ms(&metadata).is_some_and(|ms| ms > 0));
    }
}
