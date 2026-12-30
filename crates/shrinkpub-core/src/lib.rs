//! Shrink EPUB files by recompressing the images inside them.
//!
//! An EPUB is a zip container whose weight is almost entirely JPEG/PNG
//! payload. [`shrink_epub`] streams the container entry-by-entry, re-encodes
//! the images at the requested [`Quality`] tier, and writes a new EPUB next
//! to the original. Guarantees, in order of importance:
//!
//! - **The source file is never touched** and nothing is written anywhere
//!   except the single output file — no extraction directory, no temp files.
//!   Everything happens in memory, one entry at a time.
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
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Images larger than this are passed through without a recompression
/// attempt, so a pathological entry cannot balloon memory.
const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

const EPUB_MIMETYPE: &str = "application/epub+zip";

/// Compressible text entries larger than this are left in their original
/// packing instead of being decompressed into memory for a deflate retry.
const MAX_TEXT_REWRITE_BYTES: u64 = 64 * 1024 * 1024;

/// Only larger text entries get the extra level-9 attempt; for small files the
/// default deflate level is usually as good or better and the retry is not
/// worth its time.
const MIN_LEVEL9_BYTES: usize = 64 * 1024;

/// How many large already-deflated text entries to probe with level 9 before
/// stopping when the smaller stream does not improve enough to pay for it.
const LEVEL9_PROBE_ENTRIES: usize = 4;

/// Entry extensions that are normally plain text and can benefit from a
/// higher deflate level. Images, fonts, audio and video are not listed.
const TEXT_EXTENSIONS: [&str; 11] = [
    "xhtml", "html", "htm", "xml", "opf", "ncx", "css", "svg", "txt", "js", "json",
];

fn is_text_entry(entry_name: &str) -> bool {
    let Some(ext) = entry_name.rsplit('.').next() else {
        return false;
    };
    TEXT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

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
/// once per container entry.
pub fn shrink_epub(
    input: &Path,
    quality: Quality,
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
    let result =
        write_shrunk(&mut archive, output.part_file, quality, &mut progress).map_err(|source| {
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

fn write_shrunk<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    out_file: File,
    quality: Quality,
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
    let mut level9_probe_seen = 0usize;
    let mut level9_probe_source = 0u64;
    let mut level9_probe_saved = 0u64;
    let mut level9_worth_retrying = true;
    for index in 0..total {
        let (
            name,
            is_image_file,
            is_text_file,
            source_method,
            source_compressed,
            source_date,
            source_mode,
        ) = {
            let raw = archive.by_index_raw(index)?;
            let name = raw.name()?.into_owned();
            let is_dir = raw.is_dir();
            let is_image_file = !is_dir && image_codec::image_kind(&name).is_some();
            let is_text_file = !is_dir && is_text_entry(&name);
            (
                name,
                is_image_file,
                is_text_file,
                raw.compression(),
                raw.compressed_size(),
                raw.last_modified(),
                raw.unix_mode(),
            )
        };
        progress(Progress {
            index,
            total,
            entry_name: &name,
        });

        if name == "mimetype" {
            continue; // already written, canonically
        }
        if !is_image_file {
            let already_deflated = source_method == CompressionMethod::Deflated;
            if is_text_file {
                if let Some(original) = read_entry_limited(archive, index, MAX_TEXT_REWRITE_BYTES) {
                    let mut chosen =
                        compress_text(&name, &original, None, source_date, source_mode);
                    let default_size = chosen.as_ref().map(|candidate| candidate.compressed_size);
                    let try_level9 = original.len() >= MIN_LEVEL9_BYTES
                        && (!already_deflated || level9_worth_retrying);
                    if try_level9 {
                        if let Some(alt) =
                            compress_text(&name, &original, Some(9), source_date, source_mode)
                        {
                            let best_before = default_size.unwrap_or(source_compressed);
                            let gain = best_before.saturating_sub(alt.compressed_size);
                            if already_deflated {
                                level9_probe_seen += 1;
                                level9_probe_source =
                                    level9_probe_source.saturating_add(source_compressed);
                                level9_probe_saved = level9_probe_saved.saturating_add(gain);
                                if level9_probe_seen >= LEVEL9_PROBE_ENTRIES
                                    && level9_probe_saved.saturating_mul(200) < level9_probe_source
                                {
                                    level9_worth_retrying = false;
                                }
                            }
                            if chosen.as_ref().is_none_or(|candidate| {
                                alt.compressed_size < candidate.compressed_size
                            }) {
                                chosen = Some(alt);
                            }
                        }
                    }
                    if let Some(best) =
                        chosen.filter(|candidate| candidate.compressed_size < source_compressed)
                    {
                        let mut small_archive =
                            ZipArchive::new(std::io::Cursor::new(best.archive.as_slice()))?;
                        let raw = small_archive.by_index_raw(0)?;
                        writer.raw_copy_file(raw)?;
                        continue;
                    }
                }
            }
            let raw = archive.by_index_raw(index)?;
            writer.raw_copy_file(raw)?;
            continue;
        }

        match read_entry(archive, index) {
            Some(original) => {
                let kind = image_codec::image_kind(&name).expect("checked above");
                let smaller = image_codec::recompress(kind, &original, quality)
                    .filter(|re| re.len() < original.len());
                match smaller {
                    Some(recompressed) => {
                        // Already-compressed payload: deflating again wastes
                        // CPU for ~0 gain, so store it.
                        writer.start_file(
                            &*name,
                            entry_options(
                                CompressionMethod::Stored,
                                None,
                                source_date,
                                source_mode,
                            ),
                        )?;
                        writer.write_all(&recompressed)?;
                        outcome.images_recompressed += 1;
                    }
                    None => {
                        let raw = archive.by_index_raw(index)?;
                        writer.raw_copy_file(raw)?;
                        outcome.images_kept += 1;
                    }
                }
            }
            // Unreadable (e.g. unsupported compression method) or oversized:
            // pass the raw bytes through untouched.
            None => {
                let raw = archive.by_index_raw(index)?;
                writer.raw_copy_file(raw)?;
                outcome.images_kept += 1;
            }
        }
    }

    writer.finish()?.flush()?;
    Ok(outcome)
}

fn read_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
) -> Option<Vec<u8>> {
    read_entry_limited(archive, index, MAX_IMAGE_BYTES)
}

fn read_entry_limited<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    limit: u64,
) -> Option<Vec<u8>> {
    let entry = archive.by_index(index).ok()?;
    if entry.size() > limit {
        return None;
    }
    let mut buf = Vec::new();
    entry
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > limit {
        return None;
    }
    Some(buf)
}

struct TextCandidate {
    archive: Vec<u8>,
    compressed_size: u64,
}

/// Compress one text payload into a tiny single-entry in-memory zip so its
/// finished compressed stream can later be handed to the real writer with
/// `raw_copy_file` instead of being compressed twice.
fn compress_text(
    name: &str,
    data: &[u8],
    level: Option<i64>,
    last_modified: Option<zip::DateTime>,
    unix_mode: Option<u32>,
) -> Option<TextCandidate> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let options = entry_options(CompressionMethod::Deflated, level, last_modified, unix_mode);
        zip.start_file(name, options).ok()?;
        zip.write_all(data).ok()?;
        zip.finish().ok()?;
    }
    let archive = cursor.into_inner();
    let mut reader = ZipArchive::new(std::io::Cursor::new(archive.as_slice())).ok()?;
    let compressed_size = reader.by_index_raw(0).ok()?.compressed_size();
    Some(TextCandidate {
        archive,
        compressed_size,
    })
}

fn entry_options(
    compression: CompressionMethod,
    level: Option<i64>,
    last_modified: Option<zip::DateTime>,
    unix_mode: Option<u32>,
) -> SimpleFileOptions {
    let mut options = SimpleFileOptions::default().compression_method(compression);
    if let Some(level) = level {
        options = options.compression_level(Some(level));
    }
    if let Some(last_modified) = last_modified {
        options = options.last_modified_time(last_modified);
    }
    if let Some(unix_mode) = unix_mode {
        options = options.unix_permissions(unix_mode);
    }
    options
}
