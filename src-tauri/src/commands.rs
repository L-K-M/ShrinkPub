//! Thin async bridge between the webview and `shrinkpub-core`.
//!
//! Commands stay small: validate the request, hand the real work to the core
//! crate on a blocking thread, stream progress back as events, and stringify
//! errors at the boundary (`Result<T, String>`), matching the sibling apps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shrinkpub_core::{has_epub_extension, shrink_epub, Quality, ShrinkError};
use tauri::Emitter;

use crate::models::{PathInfo, ShrinkOutcome, ShrinkProgress, SystemColors};

/// Event carrying [`ShrinkProgress`] payloads while a job runs. Mirrored as
/// the same constant in `src/lib/tauri.ts`.
pub const SHRINK_PROGRESS_EVENT: &str = "shrinkpub://shrink-progress";

/// Entry-level progress can fire thousands of times per second on image-heavy
/// books; the UI only needs a smooth bar, so emissions are rate-limited.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(60);

/// Describe a set of dropped/picked paths so the UI can build its file rows
/// (name, size, and whether it even looks like an EPUB) in one round-trip.
#[tauri::command]
pub fn inspect_paths(paths: Vec<String>) -> Vec<PathInfo> {
    paths
        .into_iter()
        .map(|raw| {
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
        })
        .collect()
}

/// Turn an engine error into a short message for the window. The core errors
/// carry full paths and zip details so the CLI can explain itself; the window
/// shows the problem and its likely fix, including the helpful reasons the
/// engine gives for empty files, folders and copy-protected books.
fn user_error(error: &ShrinkError) -> String {
    match error {
        ShrinkError::Read { source, .. } => match source.kind() {
            std::io::ErrorKind::NotFound => "The file could not be found.".into(),
            std::io::ErrorKind::PermissionDenied => {
                "You do not have permission to read this book.".into()
            }
            _ => "Could not read this book.".into(),
        },
        ShrinkError::NotAnEpub { reason, .. } => not_epub_message(reason),
        ShrinkError::CreateOutput { source, .. } => match source.kind() {
            std::io::ErrorKind::PermissionDenied => {
                "Could not create the shrunk copy: permission denied.".into()
            }
            std::io::ErrorKind::AlreadyExists => {
                "Could not create the shrunk copy: the name is already taken.".into()
            }
            _ => "Could not create the shrunk copy.".into(),
        },
        // Write and the newer Protected/Damaged/WriteIo variants keep their
        // reason through the Display text, with the local path left out.
        other => other_user_error(other),
    }
}

fn not_epub_message(reason: &str) -> String {
    if reason.starts_with("no EPUB mimetype") {
        "This file is not an EPUB.".into()
    } else if reason.starts_with("the file is empty") {
        "This file is empty.".into()
    } else if reason.starts_with("it is a folder") {
        "This is a folder, not an EPUB file.".into()
    } else if reason.contains("folder with an .epub name") {
        "This is an unpacked EPUB folder. Export the book as an .epub file first.".into()
    } else if reason.contains("not a supported ZIP") {
        "This is not an EPUB ShrinkPub can read: its ZIP format is not supported.".into()
    } else {
        "This is not an EPUB, or the file is damaged.".into()
    }
}

fn other_user_error(error: &ShrinkError) -> String {
    let raw = error.to_string();
    if raw.contains("copy-protected") {
        return "This book is copy-protected and cannot be shrunk.".into();
    }
    if let Some((_, reason)) = raw.split_once("is damaged and cannot be read: ") {
        return format!(
            "This book is damaged and cannot be read: {}.",
            reason.trim_end_matches('.')
        );
    }
    if raw.contains("writing") || raw.starts_with("cannot write") {
        return "Could not finish writing the shrunk copy.".into();
    }
    "This book could not be shrunk.".into()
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
        .map_err(|error| user_error(&error))?;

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
    use std::io::ErrorKind;

    #[test]
    fn errors_shown_in_the_window_are_short_and_do_not_leak_paths() {
        let path = PathBuf::from("/Users/someone/Private/Book.epub");

        let not_epub = ShrinkError::NotAnEpub {
            path: path.clone(),
            reason: "not a zip container (invalid Zip archive: Could not find EOCD)".into(),
        };
        let message = user_error(&not_epub);
        assert_eq!(message, "This is not an EPUB, or the file is damaged.");
        assert!(!message.contains("Private") && !message.contains("Zip"));

        let no_container = ShrinkError::NotAnEpub {
            path: path.clone(),
            reason: "no EPUB mimetype or META-INF/container.xml entry".into(),
        };
        assert_eq!(user_error(&no_container), "This file is not an EPUB.");

        let empty = ShrinkError::NotAnEpub {
            path: path.clone(),
            reason: "the file is empty".into(),
        };
        assert_eq!(user_error(&empty), "This file is empty.");

        let folder = ShrinkError::NotAnEpub {
            path: path.clone(),
            reason: "it is a folder".into(),
        };
        assert_eq!(user_error(&folder), "This is a folder, not an EPUB file.");

        let unpacked = ShrinkError::NotAnEpub {
            path: path.clone(),
            reason: "this is a folder with an .epub name, such as Apple Books' unpacked books; export the book as an .epub file first".into(),
        };
        assert_eq!(
            user_error(&unpacked),
            "This is an unpacked EPUB folder. Export the book as an .epub file first."
        );

        let missing = ShrinkError::Read {
            path: path.clone(),
            source: std::io::Error::new(ErrorKind::NotFound, "no such file"),
        };
        assert_eq!(user_error(&missing), "The file could not be found.");

        let denied = ShrinkError::CreateOutput {
            path: path.clone(),
            source: std::io::Error::new(ErrorKind::PermissionDenied, "denied"),
        };
        assert_eq!(
            user_error(&denied),
            "Could not create the shrunk copy: permission denied."
        );
        for error in [
            &not_epub,
            &no_container,
            &empty,
            &folder,
            &unpacked,
            &missing,
            &denied,
        ] {
            assert!(!user_error(error).contains("/Users/"));
        }
    }
}
