//! Shrink EPUB files by recompressing the images inside them.
//!
//! An EPUB is a zip container whose weight is almost entirely JPEG/PNG
//! payload. [`shrink_epub`] streams the container entry-by-entry, re-encodes
//! the images at the requested [`Quality`] tier, and writes a new EPUB next
//! to the original. Guarantees, in order of importance:
//!
//! - **The source file is never touched** and nothing is written anywhere
//!   except the single output file — no extraction directory, no temp files.
//!   Everything happens in memory in bounded batches, never by loading the
//!   whole book at once.
//! - **A failed shrink leaves no trace**: the partial output is removed on
//!   error, and because bytes stream into a `<name>.epub.part` sibling that is
//!   only renamed into place on success, even a killed process can never leave
//!   a half-written file masquerading as a finished book.
//! - **Recompression can only help**: an image is replaced only when the
//!   re-encoded version is strictly smaller; otherwise the original bytes are
//!   copied through raw. Non-image entries are always copied bit-for-bit.
//! - **The output is spec-compliant**: the `mimetype` entry comes first and
//!   is stored uncompressed, as OCF requires — even when the source got that
//!   wrong.

mod image_codec;
mod quality;

pub use quality::Quality;

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use image::ImageReader;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Images larger than this are passed through without a recompression
/// attempt, so a pathological entry cannot balloon memory.
const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

/// Keep the worker pool bounded even on machines with many cores.
const MAX_WORKERS: usize = 8;

/// Upper bound on decoded picture pixels held for one parallel batch. It
/// limits memory without ever depending on how many cores are available; one
/// picture is always allowed even if it alone exceeds this.
const MAX_BATCH_PIXELS: u64 = 64_000_000;

/// Enough bytes from the start of an entry to read its image dimensions
/// without decoding the pixels.
const DIMENSION_PREFIX_BYTES: u64 = 64 * 1024;

const EPUB_MIMETYPE: &str = "application/epub+zip";

/// Emitted once per zip entry as it is about to be processed.
#[derive(Debug)]
pub struct Progress<'a> {
    pub index: usize,
    pub total: usize,
    pub entry_name: &'a str,
}

/// What a completed shrink did.
#[derive(Debug, Clone)]
pub struct ShrinkReport {
    pub output_path: PathBuf,
    pub input_bytes: u64,
    pub output_bytes: u64,
    /// Images replaced by a smaller re-encoded version.
    pub images_recompressed: usize,
    /// Images kept as-is (re-encoding failed or was not smaller).
    pub images_kept: usize,
    pub entries_total: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ShrinkError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{} is not an EPUB: {reason}", path.display())]
    NotAnEpub { path: PathBuf, reason: String },
    #[error("cannot create output file {}: {source}", path.display())]
    CreateOutput {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("error while writing {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: ZipError,
    },
}

/// True when `path` has the `.epub` extension (any case). Cheap pre-filter
/// for drag-and-drop; [`shrink_epub`] verifies the actual container anyway.
pub fn has_epub_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("epub"))
}

/// Shrink `input` at the given tier, writing `<name> (shrunk).epub` (or
/// `(shrunk 2)`, `(shrunk 3)`, … on collision) next to it. `progress` fires
/// once per container entry. Images are recompressed in parallel on a bounded
/// worker pool; the result is identical for any number of workers.
pub fn shrink_epub(
    input: &Path,
    quality: Quality,
    progress: impl FnMut(Progress<'_>),
) -> Result<ShrinkReport, ShrinkError> {
    shrink_epub_with_workers(input, quality, default_workers(), progress)
}

/// [`shrink_epub`] with an explicit upper bound on encoder threads. The
/// output bytes do not depend on `workers`; a book is processed in bounded
/// batches so memory stays proportional to the batch, not the whole book.
pub fn shrink_epub_with_workers(
    input: &Path,
    quality: Quality,
    workers: usize,
    mut progress: impl FnMut(Progress<'_>),
) -> Result<ShrinkReport, ShrinkError> {
    let read_err = |source| ShrinkError::Read {
        path: input.to_path_buf(),
        source,
    };

    let input_bytes = fs::metadata(input).map_err(read_err)?.len();
    let file = File::open(input).map_err(read_err)?;
    let mut archive =
        ZipArchive::new(BufReader::new(file)).map_err(|e| ShrinkError::NotAnEpub {
            path: input.to_path_buf(),
            reason: match e {
                ZipError::Io(io) => return read_err(io),
                other => format!("not a zip container ({other})"),
            },
        })?;
    validate_epub(&mut archive, input)?;

    let output = create_output(input)?;
    let result = write_shrunk(
        &mut archive,
        output.part_file,
        quality,
        workers.max(1),
        &mut progress,
    )
    .map_err(|source| {
        // Never leave a half-written book behind.
        let _ = fs::remove_file(&output.part_path);
        ShrinkError::Write {
            path: output.part_path.clone(),
            source,
        }
    })?;

    // Everything streamed into the `.part` sibling; the final name comes into
    // existence only now, complete.
    fs::rename(&output.part_path, &output.final_path).map_err(|source| {
        let _ = fs::remove_file(&output.part_path);
        ShrinkError::CreateOutput {
            path: output.final_path.clone(),
            source,
        }
    })?;

    let output_bytes = fs::metadata(&output.final_path)
        .map_err(|source| ShrinkError::CreateOutput {
            path: output.final_path.clone(),
            source,
        })?
        .len();

    Ok(ShrinkReport {
        output_path: output.final_path,
        input_bytes,
        output_bytes,
        images_recompressed: result.images_recompressed,
        images_kept: result.images_kept,
        entries_total: archive.len(),
    })
}

fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, MAX_WORKERS)
}

/// An EPUB must either declare the OCF mimetype or at least carry the OCF
/// container manifest. Anything else is rejected before any output exists.
fn validate_epub<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    input: &Path,
) -> Result<(), ShrinkError> {
    let mimetype_ok = archive.by_name("mimetype").is_ok_and(|mut entry| {
        let mut declared = String::new();
        entry.read_to_string(&mut declared).is_ok() && declared.trim() == EPUB_MIMETYPE
    });
    if mimetype_ok || archive.by_name("META-INF/container.xml").is_ok() {
        return Ok(());
    }
    Err(ShrinkError::NotAnEpub {
        path: input.to_path_buf(),
        reason: "no EPUB mimetype or META-INF/container.xml entry".into(),
    })
}

/// A claimed output slot: bytes stream into the already-created `part_file`
/// at `part_path`, which is renamed to `final_path` once the shrink succeeds.
struct OutputSlot {
    final_path: PathBuf,
    part_path: PathBuf,
    part_file: File,
}

/// Claim a collision-free output slot next to the input. The `.part` file is
/// claimed with `create_new`, which makes the probe atomic against concurrent
/// shrinks; the final name is only ever created by the end-of-shrink rename.
/// An existing `.part` (a concurrent run, or junk from a killed process) is
/// never touched — the next numbered name is used instead.
fn create_output(input: &Path) -> Result<OutputSlot, ShrinkError> {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("book");

    for attempt in 1..10_000u32 {
        let final_name = if attempt == 1 {
            format!("{stem} (shrunk).epub")
        } else {
            format!("{stem} (shrunk {attempt}).epub")
        };
        let final_path = dir.join(&final_name);
        if final_path.exists() {
            continue;
        }
        let part_path = dir.join(format!("{final_name}.part"));
        match File::create_new(&part_path) {
            Ok(part_file) => {
                return Ok(OutputSlot {
                    final_path,
                    part_path,
                    part_file,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(ShrinkError::CreateOutput {
                    path: part_path,
                    source,
                })
            }
        }
    }
    Err(ShrinkError::CreateOutput {
        path: dir.join(format!("{stem} (shrunk).epub")),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "10000 shrunk copies already exist",
        ),
    })
}

struct WriteOutcome {
    images_recompressed: usize,
    images_kept: usize,
}

enum PlannedEntry {
    Mimetype {
        name: String,
    },
    Plain {
        name: String,
    },
    UnreadableImage {
        name: String,
    },
    Image {
        name: String,
        kind: image_codec::ImageKind,
        original: Vec<u8>,
    },
}

impl PlannedEntry {
    fn name(&self) -> &str {
        match self {
            PlannedEntry::Mimetype { name }
            | PlannedEntry::Plain { name }
            | PlannedEntry::UnreadableImage { name }
            | PlannedEntry::Image { name, .. } => name,
        }
    }
}

/// Decoded pixel count from the entry's header only (no pixel decoding).
/// Unknown dimensions are treated as a full budget so such a picture gets a
/// batch of its own instead of being grouped with others.
fn image_pixels<R: Read + std::io::Seek>(archive: &mut ZipArchive<R>, index: usize) -> u64 {
    let Ok(mut entry) = archive.by_index(index) else {
        return MAX_BATCH_PIXELS;
    };
    let mut prefix = Vec::new();
    if (&mut entry)
        .take(DIMENSION_PREFIX_BYTES)
        .read_to_end(&mut prefix)
        .is_err()
    {
        return MAX_BATCH_PIXELS;
    }
    ImageReader::new(Cursor::new(prefix))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .map(|(width, height)| u64::from(width).saturating_mul(u64::from(height)))
        .unwrap_or(MAX_BATCH_PIXELS)
}

struct ImageJob<'a> {
    kind: image_codec::ImageKind,
    data: &'a [u8],
}

fn write_shrunk<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    out_file: File,
    quality: Quality,
    workers: usize,
    progress: &mut impl FnMut(Progress<'_>),
) -> Result<WriteOutcome, ZipError> {
    let mut writer = ZipWriter::new(BufWriter::new(out_file));
    let mut outcome = WriteOutcome {
        images_recompressed: 0,
        images_kept: 0,
    };

    // OCF 3.3 §3.3: first entry, named "mimetype", stored, no extra field.
    writer.start_file(
        "mimetype",
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
    )?;
    writer.write_all(EPUB_MIMETYPE.as_bytes())?;

    let total = archive.len();
    let max_pictures = workers.max(1);
    let mut index = 0;
    while index < total {
        let batch_start = index;
        let mut batch: Vec<PlannedEntry> = Vec::new();
        let mut picture_count = 0usize;
        let mut batch_pixels = 0u64;

        while index < total {
            let (name, is_image_file) = {
                let raw = archive.by_index_raw(index)?;
                let name = raw.name()?.into_owned();
                let is_image_file = !raw.is_dir() && image_codec::image_kind(&name).is_some();
                (name, is_image_file)
            };

            // Only pictures count toward the worker batch; text entries are
            // just names and can sit between pictures without idling a worker.
            if is_image_file && picture_count >= max_pictures {
                break;
            }

            if name == "mimetype" {
                batch.push(PlannedEntry::Mimetype { name });
            } else if is_image_file {
                let pixels = image_pixels(archive, index);
                if picture_count > 0 && batch_pixels.saturating_add(pixels) > MAX_BATCH_PIXELS {
                    break;
                }
                match read_entry(archive, index) {
                    Some(original) => {
                        batch_pixels = batch_pixels.saturating_add(pixels);
                        picture_count += 1;
                        let kind = image_codec::image_kind(&name).expect("checked above");
                        batch.push(PlannedEntry::Image {
                            name,
                            kind,
                            original,
                        });
                    }
                    // Unreadable or oversized images are copied raw on write.
                    None => {
                        picture_count += 1;
                        batch.push(PlannedEntry::UnreadableImage { name });
                    }
                }
            } else {
                batch.push(PlannedEntry::Plain { name });
            }
            index += 1;
        }

        // Recompress this batch's images in parallel, keeping results aligned
        // with the batch's file order. Non-image entries are copied on write.
        let jobs: Vec<ImageJob<'_>> = batch
            .iter()
            .filter_map(|entry| match entry {
                PlannedEntry::Image { kind, original, .. } => Some(ImageJob {
                    kind: *kind,
                    data: original,
                }),
                _ => None,
            })
            .collect();
        let mut recompressed = recompress_images(&jobs, quality, workers).into_iter();

        for (offset, entry) in batch.into_iter().enumerate() {
            let entry_index = batch_start + offset;
            let name = entry.name().to_owned();
            progress(Progress {
                index: entry_index,
                total,
                entry_name: &name,
            });

            match entry {
                PlannedEntry::Mimetype { .. } => continue, // already written, canonically
                PlannedEntry::Plain { .. } => {
                    let raw = archive.by_index_raw(entry_index)?;
                    writer.raw_copy_file(raw)?;
                }
                PlannedEntry::UnreadableImage { .. } => {
                    let raw = archive.by_index_raw(entry_index)?;
                    writer.raw_copy_file(raw)?;
                    outcome.images_kept += 1;
                }
                PlannedEntry::Image { original, .. } => {
                    let re = recompressed.next().expect("one result per image");
                    let smaller = re.filter(|bytes| bytes.len() < original.len());
                    match smaller {
                        Some(recompressed) => {
                            // Already-compressed payload: deflating again wastes
                            // CPU for ~0 gain, so store it.
                            writer.start_file(
                                &*name,
                                SimpleFileOptions::default()
                                    .compression_method(CompressionMethod::Stored),
                            )?;
                            writer.write_all(&recompressed)?;
                            outcome.images_recompressed += 1;
                        }
                        None => {
                            let raw = archive.by_index_raw(entry_index)?;
                            writer.raw_copy_file(raw)?;
                            outcome.images_kept += 1;
                        }
                    }
                }
            }
        }
    }

    writer.finish()?.flush()?;
    Ok(outcome)
}

fn recompress_images(
    jobs: &[ImageJob<'_>],
    quality: Quality,
    workers: usize,
) -> Vec<Option<Vec<u8>>> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let worker_count = workers.max(1).min(jobs.len());
    if worker_count == 1 {
        return jobs
            .iter()
            .map(|job| image_codec::recompress(job.kind, job.data, quality))
            .collect();
    }

    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(index) else {
                    break;
                };
                let result = image_codec::recompress(job.kind, job.data, quality);
                if sender.send((index, result)).is_err() {
                    break;
                }
            });
        }
        drop(sender);

        let mut results: Vec<Option<Option<Vec<u8>>>> = (0..jobs.len()).map(|_| None).collect();
        while let Ok((index, result)) = receiver.recv() {
            results[index] = Some(result);
        }
        results
            .into_iter()
            .map(|slot| slot.expect("every job sends one result"))
            .collect()
    })
}

fn read_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
) -> Option<Vec<u8>> {
    let mut entry = archive.by_index(index).ok()?;
    if entry.size() > MAX_IMAGE_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
}
