//! Thin async bridge between the webview and `shrinkpub-core`.
//!
//! Commands stay small: validate the request, hand the real work to the core
//! crate on a blocking thread, stream progress back as events, and stringify
//! errors at the boundary (`Result<T, String>`), matching the sibling apps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shrinkpub_core::{has_epub_extension, shrink_epub, Quality};
use tauri::Emitter;

use crate::models::{FolderNotice, PathInfo, ShrinkOutcome, ShrinkProgress, SystemColors};

/// Event carrying [`ShrinkProgress`] payloads while a job runs. Mirrored as
/// the same constant in `src/lib/tauri.ts`.
pub const SHRINK_PROGRESS_EVENT: &str = "shrinkpub://shrink-progress";

/// Entry-level progress can fire thousands of times per second on image-heavy
/// books; the UI only needs a smooth bar, so emissions are rate-limited.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(60);

/// Bounds for walking a dropped folder. A 50,000-file tree walks in roughly
/// 0.03 s on a warm SSD, so a million entries leaves room for a real Documents
/// folder while keeping an untrusted tree bounded; the UI is told when a limit
/// cuts the walk short. The walk itself runs on a blocking thread.
const MAX_FOLDER_DEPTH: usize = 32;
const MAX_FOLDER_ENTRIES: usize = 1_000_000;
const MAX_FOUND_EPUBS: usize = 50_000;

/// Describe a set of dropped/picked paths so the UI can build its file rows
/// (name, size, and whether it even looks like an EPUB) in one round-trip.
/// A dropped folder expands to the EPUB files inside it (recursively, skipping
/// hidden entries and symlinks); a folder with no usable books stays as a
/// folder row with a notice so the UI can explain what happened.
#[tauri::command]
pub async fn inspect_paths(paths: Vec<String>) -> Vec<PathInfo> {
    tauri::async_runtime::spawn_blocking(move || inspect_paths_sync(paths))
        .await
        .unwrap_or_default()
}

fn inspect_paths_sync(paths: Vec<String>) -> Vec<PathInfo> {
    let mut infos = Vec::new();
    for raw in paths {
        let path = Path::new(&raw);
        let is_dir = std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir());
        if !is_dir {
            infos.push(describe_path(raw));
            continue;
        }

        // Apple Books keeps unpacked books as folders named like the book.
        if has_epub_extension(path) {
            infos.push(describe_folder(raw, Some(FolderNotice::UnpackedEpub)));
            continue;
        }

        let scan = scan_folder(path);
        for book in &scan.books {
            infos.push(describe_path(book.to_string_lossy().into_owned()));
        }
        if scan.truncated {
            infos.push(describe_folder(raw, Some(FolderNotice::Truncated)));
        } else if scan.books.is_empty() {
            let notice = (scan.skipped_shrunk > 0).then_some(FolderNotice::OnlyShrunk);
            infos.push(describe_folder(raw, notice));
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
        notice: None,
    }
}

fn describe_folder(raw: String, notice: Option<FolderNotice>) -> PathInfo {
    let mut info = describe_path(raw);
    info.is_dir = true;
    info.is_epub = false;
    info.notice = notice;
    info
}

#[derive(Default)]
struct FolderScan {
    books: Vec<PathBuf>,
    skipped_shrunk: usize,
    truncated: bool,
}

/// True for the names `create_output` writes: `Stem (shrunk).epub` and
/// `Stem (shrunk N).epub` with a number `N`. A title such as
/// `Honey (shrunk edition).epub` is a real book and stays.
fn is_shrunk_output(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if stem.ends_with(" (shrunk)") {
        return true;
    }
    let Some(rest) = stem.strip_suffix(')') else {
        return false;
    };
    let Some((_, number)) = rest.rsplit_once(" (shrunk ") else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

fn scan_folder(root: &Path) -> FolderScan {
    scan_folder_with_limits(root, MAX_FOLDER_ENTRIES, MAX_FOUND_EPUBS)
}

/// Collect EPUB paths under `root` without following symlinks or walking past
/// the entry/depth limits. Hidden entries, `__MACOSX` resource folders and
/// ShrinkPub's own earlier outputs are skipped; the result says whether a
/// limit cut the walk short.
fn scan_folder_with_limits(root: &Path, max_entries: usize, max_books: usize) -> FolderScan {
    let mut scan = FolderScan::default();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;

    'walk: while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > max_entries {
                scan.truncated = true;
                break 'walk;
            }
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            if name_text.starts_with('.') || name_text.eq_ignore_ascii_case("__MACOSX") {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if depth < MAX_FOLDER_DEPTH {
                    stack.push((path, depth + 1));
                } else {
                    scan.truncated = true;
                }
            } else if file_type.is_file() && has_epub_extension(&path) {
                if is_shrunk_output(&path) {
                    scan.skipped_shrunk += 1;
                    continue;
                }
                if scan.books.len() >= max_books {
                    scan.truncated = true;
                    break 'walk;
                }
                scan.books.push(path);
            }
        }
    }

    scan.books.sort();
    scan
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

        let infos = inspect_paths_sync(vec![raw(root)]);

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

        let infos = inspect_paths_sync(vec![raw(dir.path())]);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_dir);
        assert!(!infos[0].is_epub);
        assert_eq!(infos[0].notice, None);
    }

    #[cfg(unix)]
    #[test]
    fn folder_walk_does_not_follow_symlinked_directories() {
        let root = TempDir::new();
        let outside = TempDir::new();
        std::fs::write(outside.path().join("Outside.epub"), b"book").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();

        let infos = inspect_paths_sync(vec![raw(root.path())]);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_dir, "the empty root folder is reported");
    }

    #[test]
    fn direct_non_epub_files_keep_their_row() {
        let dir = TempDir::new();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, b"notes").unwrap();

        let infos = inspect_paths_sync(vec![raw(&notes)]);

        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "notes.txt");
        assert!(!infos[0].is_dir);
        assert!(!infos[0].is_epub);
        assert_eq!(infos[0].size_bytes, 5);
    }

    #[test]
    fn folder_skips_previous_shrunk_outputs_but_keeps_similar_titles() {
        let dir = TempDir::new();
        let root = dir.path();
        std::fs::write(root.join("Book.epub"), b"book").unwrap();
        std::fs::write(root.join("Book (shrunk).epub"), b"finished").unwrap();
        std::fs::write(root.join("Book (shrunk 2).epub"), b"finished").unwrap();
        std::fs::write(root.join("Book (shrunk x).epub"), b"book").unwrap();
        std::fs::write(root.join("Honey (shrunk edition).epub"), b"book").unwrap();

        let infos = inspect_paths_sync(vec![raw(root)]);

        let mut names: Vec<&str> = infos.iter().map(|info| info.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "Book (shrunk x).epub",
                "Book.epub",
                "Honey (shrunk edition).epub"
            ]
        );

        // A finished copy dropped by itself is still taken as a file.
        let finished = root.join("Book (shrunk).epub");
        let direct = inspect_paths_sync(vec![raw(&finished)]);
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].name, "Book (shrunk).epub");
        assert!(direct[0].is_epub);
    }

    #[test]
    fn folder_with_only_shrunk_outputs_says_so() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("Book (shrunk).epub"), b"finished").unwrap();
        std::fs::write(dir.path().join("Book (shrunk 3).epub"), b"finished").unwrap();

        let infos = inspect_paths_sync(vec![raw(dir.path())]);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_dir);
        assert_eq!(infos[0].notice, Some(FolderNotice::OnlyShrunk));
    }

    #[test]
    fn unpacked_epub_folder_gets_its_own_notice() {
        let dir = TempDir::new();
        let unpacked = dir.path().join("My Book.epub");
        std::fs::create_dir_all(unpacked.join("OEBPS")).unwrap();
        std::fs::write(unpacked.join("mimetype"), b"application/epub+zip").unwrap();

        let infos = inspect_paths_sync(vec![raw(&unpacked)]);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_dir);
        assert_eq!(infos[0].notice, Some(FolderNotice::UnpackedEpub));
    }

    #[test]
    fn folder_walk_skips_macos_resource_folders() {
        let dir = TempDir::new();
        let root = dir.path();
        std::fs::write(root.join("Book.epub"), b"book").unwrap();
        std::fs::create_dir_all(root.join("__MACOSX")).unwrap();
        std::fs::write(root.join("__MACOSX").join("Book.epub"), b"resource").unwrap();

        let infos = inspect_paths_sync(vec![raw(root)]);

        let names: Vec<&str> = infos.iter().map(|info| info.name.as_str()).collect();
        assert_eq!(names, vec!["Book.epub"]);
    }

    #[test]
    fn folder_truncation_is_reported_with_partial_books() {
        let dir = TempDir::new();
        let root = dir.path();
        for index in 0..3 {
            std::fs::write(root.join(format!("Book {index}.epub")), b"book").unwrap();
        }

        let scan = scan_folder_with_limits(root, 100, 2);
        assert!(scan.truncated);
        assert_eq!(scan.books.len(), 2);

        let scan = scan_folder_with_limits(root, 2, 100);
        assert!(scan.truncated);
    }
}
