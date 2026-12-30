//! Thin async bridge between the webview and `shrinkpub-core`.
//!
//! Commands stay small: validate the request, hand the real work to the core
//! crate on a blocking thread, stream progress back as events, and stringify
//! errors at the boundary (`Result<T, String>`), matching the sibling apps.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use shrinkpub_core::{has_epub_extension, shrink_epub_cancellable, Quality};
use tauri::{Emitter, State};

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

/// Cancellation flags for runs currently in the engine, keyed by the run id
/// the frontend gives each start (a row can stop and start again while its
/// previous run is still unwinding). Removing a row or pressing Stop sets a
/// flag so the blocking worker stops between entries and cleans up its `.part`
/// file.
#[derive(Default)]
pub struct JobRegistry {
    jobs: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl JobRegistry {
    fn register(&self, run_id: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.jobs
            .lock()
            .unwrap()
            .insert(run_id.to_string(), flag.clone());
        flag
    }

    /// Only remove the entry if it still belongs to this run's flag, so an
    /// older run finishing can never unregister a newer run.
    fn unregister(&self, run_id: &str, flag: &Arc<AtomicBool>) {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs
            .get(run_id)
            .is_some_and(|current| Arc::ptr_eq(current, flag))
        {
            jobs.remove(run_id);
        }
    }

    fn cancel(&self, run_id: &str) -> bool {
        match self.jobs.lock().unwrap().get(run_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }
}

/// Ask a running shrink job to stop. Returns true when a job with that id was
/// still active.
#[tauri::command]
pub fn cancel_shrink(state: State<'_, JobRegistry>, job_id: String) -> bool {
    state.cancel(&job_id)
}

/// Shrink one EPUB at the given quality tier. Runs on a blocking thread so
/// several files can crunch in parallel while the UI stays live; per-entry
/// progress is emitted as [`SHRINK_PROGRESS_EVENT`] tagged with `job_id`.
#[tauri::command]
pub async fn shrink_epub_file(
    app: tauri::AppHandle,
    state: State<'_, JobRegistry>,
    job_id: String,
    path: String,
    quality: String,
) -> Result<ShrinkOutcome, String> {
    let tier =
        Quality::from_id(&quality).ok_or_else(|| format!("Unknown quality tier \"{quality}\""))?;
    let input = PathBuf::from(&path);
    let cancel = state.register(&job_id);
    let worker_job_id = job_id.clone();
    let worker_cancel = cancel.clone();

    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit: Option<Instant> = None;
        let report = shrink_epub_cancellable(
            &input,
            tier,
            |progress| {
                let is_edge = progress.index == 0 || progress.index + 1 == progress.total;
                if is_edge || last_emit.is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL) {
                    last_emit = Some(Instant::now());
                    let _ = app.emit_to(
                        "main",
                        SHRINK_PROGRESS_EVENT,
                        ShrinkProgress {
                            job_id: worker_job_id.clone(),
                            index: progress.index,
                            total: progress.total,
                            entry_name: progress.entry_name.to_string(),
                        },
                    );
                }
            },
            &worker_cancel,
        )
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
    .await;

    state.unregister(&job_id, &cancel);
    joined.map_err(|error| error.to_string())?
}

/// OS accent/highlight colors for system7-ui window theming.
#[tauri::command]
pub fn get_system_colors() -> SystemColors {
    crate::system_colors::get_system_colors()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_run_cannot_unregister_a_newer_flag_for_the_same_id() {
        let registry = JobRegistry::default();
        let first = registry.register("run-1");
        let second = registry.register("run-1");

        registry.unregister("run-1", &first);
        assert!(
            registry.cancel("run-1"),
            "the newer flag must still be cancellable"
        );

        registry.unregister("run-1", &second);
        assert!(!registry.cancel("run-1"));
    }
}
