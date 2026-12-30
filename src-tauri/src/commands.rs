//! Thin async bridge between the webview and `shrinkpub-core`.
//!
//! Commands stay small: validate the request, hand the real work to the core
//! crate on a blocking thread, stream progress back as events, and stringify
//! errors at the boundary (`Result<T, String>`), matching the sibling apps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shrinkpub_core::{has_epub_extension, scan_folder_for_epubs, shrink_epub, Quality};
use tauri::Emitter;

use crate::models::{PathInfo, PathInspection, ShrinkOutcome, ShrinkProgress, SystemColors};

/// Event carrying [`ShrinkProgress`] payloads while a job runs. Mirrored as
/// the same constant in `src/lib/tauri.ts`.
pub const SHRINK_PROGRESS_EVENT: &str = "shrinkpub://shrink-progress";

/// Entry-level progress can fire thousands of times per second on image-heavy
/// books; the UI only needs a smooth bar, so emissions are rate-limited.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(60);

/// Describe a set of dropped/picked paths so the UI can build its file rows
/// in one round-trip. Folders expand to the EPUBs inside them; unrelated
/// folder contents are ignored. Empty or unreadable folders come back as one
/// explanatory row instead of disappearing silently.
#[tauri::command]
pub async fn inspect_paths(paths: Vec<String>) -> Result<PathInspection, String> {
    let inspection = tauri::async_runtime::spawn_blocking(move || inspect_input_paths(paths))
        .await
        .map_err(|error| error.to_string())?;
    Ok(inspection)
}

fn inspect_input_paths(paths: Vec<String>) -> PathInspection {
    let mut inspection = PathInspection {
        paths: Vec::new(),
        warnings: Vec::new(),
    };

    for raw in paths {
        let path = PathBuf::from(raw);
        let is_dir = std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir());
        if !is_dir {
            inspection.paths.push(path_info(&path, false, None));
            continue;
        }

        match scan_folder_for_epubs(&path) {
            Ok(scan) => {
                if scan.truncated {
                    inspection.warnings.push(format!(
                        "Scanning {} reached its safety limit; some books were skipped.",
                        path.display()
                    ));
                }
                if scan.epubs.is_empty() {
                    inspection.paths.push(path_info(
                        &path,
                        true,
                        Some("No EPUB files in this folder.".to_string()),
                    ));
                } else {
                    inspection
                        .paths
                        .extend(scan.epubs.iter().map(|book| path_info(book, false, None)));
                }
            }
            Err(error) => {
                inspection.paths.push(path_info(
                    &path,
                    true,
                    Some(format!("Could not scan this folder: {error}")),
                ));
            }
        }
    }

    inspection
}

fn path_info(path: &Path, is_dir: bool, error: Option<String>) -> PathInfo {
    let metadata = std::fs::metadata(path).ok();
    PathInfo {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned()),
        size_bytes: metadata.as_ref().map_or(0, |metadata| metadata.len()),
        is_dir,
        is_epub: !is_dir && has_epub_extension(path),
        error,
        path: path.to_string_lossy().into_owned(),
    }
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
