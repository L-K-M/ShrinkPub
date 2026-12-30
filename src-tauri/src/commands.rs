//! Thin async bridge between the webview and `shrinkpub-core`.
//!
//! Commands stay small: validate the request, hand the real work to the core
//! crate on a blocking thread, stream progress back as events, and stringify
//! errors at the boundary (`Result<T, String>`), matching the sibling apps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shrinkpub_core::{has_epub_extension, shrink_epub, Quality};
use tauri::Emitter;

use crate::models::{PathInfo, ShrinkOutcome, ShrinkProgress, SystemColors};

/// Event carrying [`ShrinkProgress`] payloads while a job runs. Mirrored as
/// the same constant in `src/lib/tauri.ts`.
pub const SHRINK_PROGRESS_EVENT: &str = "shrinkpub://shrink-progress";

/// Entry-level progress can fire thousands of times per second on image-heavy
/// books; the UI only needs a smooth bar, so emissions are rate-limited.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(60);

/// Bounds for walking a dropped folder: enough for a deep book shelf, small
/// enough that a pathological tree cannot stall the window or blow memory.
const MAX_FOLDER_DEPTH: usize = 16;
const MAX_FOLDER_ENTRIES: usize = 20_000;
const MAX_FOUND_EPUBS: usize = 5_000;

/// Describe a set of dropped/picked paths so the UI can build its file rows
/// (name, size, and whether it even looks like an EPUB) in one round-trip.
/// A dropped folder expands to the EPUB files inside it (recursively, skipping
/// hidden entries and symlinks); an empty folder stays as a folder row so the
/// UI can say that it holds no books.
#[tauri::command]
pub fn inspect_paths(paths: Vec<String>) -> Vec<PathInfo> {
    let mut infos = Vec::new();
    for raw in paths {
        let path = Path::new(&raw);
        let is_dir = std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir());
        if !is_dir {
            infos.push(describe_path(raw));
            continue;
        }

        let books = folder_epubs(path);
        if books.is_empty() {
            infos.push(describe_path(raw));
        } else {
            for book in books {
                infos.push(describe_path(book.to_string_lossy().into_owned()));
            }
        }
    }
    infos
}

fn describe_path(raw: String) -> PathInfo {
    let path = Path::new(&raw);
    let metadata = std::fs::metadata(path).ok();
    let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
    PathInfo {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw.clone()),
        size_bytes: metadata.as_ref().map_or(0, |m| m.len()),
        is_dir,
        is_epub: !is_dir && has_epub_extension(path),
        path: raw,
    }
}

/// Collect EPUB paths under `root` without following symlinks or walking past
/// the entry/depth limits. Hidden files and directories are skipped so macOS
/// resource forks and `.DS_Store` never become rows.
fn folder_epubs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;

    'walk: while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_FOLDER_ENTRIES || found.len() >= MAX_FOUND_EPUBS {
                break 'walk;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if depth < MAX_FOLDER_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if file_type.is_file() && has_epub_extension(&path) {
                found.push(path);
            }
        }
    }

    found.sort();
    found
}

/// Shrink one EPUB at the given quality tier. Runs on a blocking thread so
/// several files can crunch in parallel while the UI stays live; per-entry
/// progress is emitted as [`SHRINK_PROGRESS_EVENT`] tagged with `job_id`.
#[tauri::command]
pub async fn shrink_epub_file(
    app: tauri::AppHandle,
    job_id: String,
    path: String,
    quality: String,
) -> Result<ShrinkOutcome, String> {
    let tier =
        Quality::from_id(&quality).ok_or_else(|| format!("Unknown quality tier \"{quality}\""))?;
    let input = PathBuf::from(&path);

    tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit: Option<Instant> = None;
        let report = shrink_epub(&input, tier, |progress| {
            let is_edge = progress.index == 0 || progress.index + 1 == progress.total;
            if is_edge || last_emit.is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL) {
                last_emit = Some(Instant::now());
                let _ = app.emit_to(
                    "main",
                    SHRINK_PROGRESS_EVENT,
                    ShrinkProgress {
                        job_id: job_id.clone(),
                        index: progress.index,
                        total: progress.total,
                        entry_name: progress.entry_name.to_string(),
                    },
                );
            }
        })
        .map_err(|error| error.to_string())?;

        Ok(ShrinkOutcome {
            output_path: report.output_path.to_string_lossy().into_owned(),
            input_bytes: report.input_bytes,
            output_bytes: report.output_bytes,
            images_recompressed: report.images_recompressed,
            images_kept: report.images_kept,
            entries_total: report.entries_total,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

/// OS accent/highlight colors for system7-ui window theming.
#[tauri::command]
pub fn get_system_colors() -> SystemColors {
    crate::system_colors::get_system_colors()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "shrinkpub-inspect-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn raw(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn dropped_folder_expands_to_epubs_recursively() {
        let dir = TempDir::new();
        let root = dir.path();
        std::fs::write(root.join("Book One.epub"), b"book").unwrap();
        std::fs::write(root.join("notes.txt"), b"notes").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("Nested.EPUB"), b"nested").unwrap();
        std::fs::write(root.join("sub").join(".hidden.epub"), b"hidden").unwrap();
        std::fs::create_dir_all(root.join(".cache")).unwrap();
        std::fs::write(root.join(".cache").join("Secret.epub"), b"secret").unwrap();

        let infos = inspect_paths(vec![raw(root)]);

        let mut names: Vec<&str> = infos.iter().map(|info| info.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["Book One.epub", "Nested.EPUB"]);
        assert!(infos.iter().all(|info| info.is_epub && !info.is_dir));
        assert_eq!(infos[0].size_bytes, 4);
    }

    #[test]
    fn folder_without_books_stays_a_folder_row() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("notes.txt"), b"notes").unwrap();

        let infos = inspect_paths(vec![raw(dir.path())]);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_dir);
        assert!(!infos[0].is_epub);
    }

    #[cfg(unix)]
    #[test]
    fn folder_walk_does_not_follow_symlinked_directories() {
        let root = TempDir::new();
        let outside = TempDir::new();
        std::fs::write(outside.path().join("Outside.epub"), b"book").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();

        let infos = inspect_paths(vec![raw(root.path())]);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_dir, "the empty root folder is reported");
    }

    #[test]
    fn direct_non_epub_files_keep_their_row() {
        let dir = TempDir::new();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, b"notes").unwrap();

        let infos = inspect_paths(vec![raw(&notes)]);

        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "notes.txt");
        assert!(!infos[0].is_dir);
        assert!(!infos[0].is_epub);
        assert_eq!(infos[0].size_bytes, 5);
    }
}
