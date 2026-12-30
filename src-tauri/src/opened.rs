//! EPUB files handed to the app from a file manager or the command line.
//!
//! Paths are queued until the window is ready, then the window is told that
//! something is waiting and drains the queue through `take_opened_paths`.
//! Keeping the payload in Rust avoids losing a path if the event arrives
//! before the frontend has registered its listener.

use std::path::PathBuf;
use std::sync::Mutex;

use shrinkpub_core::has_epub_extension;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
use tauri::{Emitter, Manager};

/// Event telling the window to call `take_opened_paths`. Mirrored in
/// `src/lib/tauri.ts`. Only these systems send files to a running app; the
/// others pass them as arguments when they start it.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub const OPEN_PATHS_EVENT: &str = "shrinkpub://open-paths";

#[derive(Default)]
pub struct PendingOpen {
    paths: Mutex<Vec<String>>,
}

impl PendingOpen {
    pub fn push(&self, paths: impl IntoIterator<Item = String>) {
        let mut pending = self
            .paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in paths {
            if !pending.contains(&path) {
                pending.push(path);
            }
        }
    }

    pub fn take(&self) -> Vec<String> {
        let mut pending = self
            .paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *pending)
    }
}

/// Keep existing `.epub` arguments (files, or unpacked `.epub` folders) and
/// ignore flags and unrelated arguments from the launcher.
pub fn paths_from_args(args: impl IntoIterator<Item = String>) -> Vec<String> {
    args.into_iter()
        .filter(|arg| !arg.starts_with('-'))
        .filter(|arg| {
            let path = PathBuf::from(arg);
            path.exists() && has_epub_extension(&path)
        })
        .collect()
}

/// Queue paths and wake the window. The queue is drained by the frontend.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn queue_open(app: &tauri::AppHandle, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    app.state::<PendingOpen>().push(paths);
    let _ = app.emit_to("main", OPEN_PATHS_EVENT, ());
}

/// Drain paths queued by the launcher or an "Open with" event.
#[tauri::command]
pub fn take_opened_paths(pending: tauri::State<'_, PendingOpen>) -> Vec<String> {
    pending.take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "shrinkpub-open-{}-{}",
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
    fn arguments_keep_only_existing_epubs() {
        let dir = TempDir::new();
        let book = dir.0.join("Book.epub");
        let upper = dir.0.join("OTHER.EPUB");
        let notes = dir.0.join("notes.txt");
        let unpacked = dir.0.join("Unpacked.epub");
        std::fs::write(&book, b"book").unwrap();
        std::fs::write(&upper, b"book").unwrap();
        std::fs::write(&notes, b"notes").unwrap();
        std::fs::create_dir(&unpacked).unwrap();

        let args = vec![
            "-psn_0_12345".to_string(),
            "--flag".to_string(),
            dir.0.join("Missing.epub").to_string_lossy().into_owned(),
            book.to_string_lossy().into_owned(),
            upper.to_string_lossy().into_owned(),
            notes.to_string_lossy().into_owned(),
            unpacked.to_string_lossy().into_owned(),
        ];
        let paths = paths_from_args(args);

        assert_eq!(
            paths,
            vec![
                book.to_string_lossy().into_owned(),
                upper.to_string_lossy().into_owned(),
                unpacked.to_string_lossy().into_owned(),
            ]
        );
    }

    #[test]
    fn file_association_is_alternate_on_macos_and_absent_on_windows() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (macos, _) =
            tauri::utils::config::parse::read_from(tauri::utils::platform::Target::MacOS, root)
                .unwrap();
        assert_eq!(macos["bundle"]["fileAssociations"][0]["rank"], "Alternate");
        assert_eq!(macos["bundle"]["fileAssociations"][0]["ext"][0], "epub");

        let (windows, _) =
            tauri::utils::config::parse::read_from(tauri::utils::platform::Target::Windows, root)
                .unwrap();
        assert_eq!(
            windows["bundle"]["fileAssociations"],
            serde_json::json!([]),
            "the Windows installer must not claim .epub as the default handler"
        );
    }

    #[test]
    fn pending_paths_are_deduplicated_and_drained_once() {
        let pending = PendingOpen::default();
        pending.push(["a.epub".to_string(), "b.epub".to_string()]);
        pending.push(["b.epub".to_string(), "c.epub".to_string()]);

        assert_eq!(pending.take(), vec!["a.epub", "b.epub", "c.epub"]);
        assert!(pending.take().is_empty());
    }
}
