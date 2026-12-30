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
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Images larger than this are passed through without a recompression
/// attempt, so a pathological entry cannot balloon memory.
const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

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

/// Optional behavior for [`shrink_epub_with_options`].
#[derive(Debug, Clone, Default)]
pub struct ShrinkOptions {
    /// Put outputs in this folder instead of next to each input. The folder
    /// must already exist (or be created by the caller).
    pub output_dir: Option<PathBuf>,
    /// Measure the output and report it without creating any file.
    pub dry_run: bool,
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
    progress: impl FnMut(Progress<'_>),
) -> Result<ShrinkReport, ShrinkError> {
    shrink_epub_with_options(input, quality, &ShrinkOptions::default(), progress)
}

/// Like [`shrink_epub`], with optional destination folder or dry-run mode.
/// `progress` fires once per container entry.
pub fn shrink_epub_with_options(
    input: &Path,
    quality: Quality,
    options: &ShrinkOptions,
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

    if options.dry_run {
        let planned = planned_output(input, options.output_dir.as_deref())?;
        let (result, sink) =
            write_shrunk(&mut archive, CountingSink::new(), quality, &mut progress).map_err(
                |source| ShrinkError::Write {
                    path: planned.clone(),
                    source,
                },
            )?;
        return Ok(ShrinkReport {
            output_path: planned,
            input_bytes,
            output_bytes: sink.len(),
            images_recompressed: result.images_recompressed,
            images_kept: result.images_kept,
            entries_total: archive.len(),
        });
    }

    let output = create_output(input, options.output_dir.as_deref())?;
    let (result, writer) = write_shrunk(
        &mut archive,
        BufWriter::new(output.part_file),
        quality,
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
    drop(writer);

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
fn create_output(input: &Path, output_dir: Option<&Path>) -> Result<OutputSlot, ShrinkError> {
    let dir = output_dir.unwrap_or_else(|| input.parent().unwrap_or_else(|| Path::new(".")));
    let stem = output_stem(input);

    for attempt in 1..10_000u32 {
        let (_, final_path, part_path) = output_candidate(dir, stem, attempt);
        if final_path.exists() {
            continue;
        }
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
        path: output_candidate(dir, stem, 1).1,
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "10000 shrunk copies already exist",
        ),
    })
}

/// The collision-free path a normal shrink would use without reserving it.
fn planned_output(input: &Path, output_dir: Option<&Path>) -> Result<PathBuf, ShrinkError> {
    let dir = output_dir.unwrap_or_else(|| input.parent().unwrap_or_else(|| Path::new(".")));
    let stem = output_stem(input);
    for attempt in 1..10_000u32 {
        let (_, final_path, part_path) = output_candidate(dir, stem, attempt);
        if !final_path.exists() && !part_path.exists() {
            return Ok(final_path);
        }
    }
    Err(ShrinkError::CreateOutput {
        path: output_candidate(dir, stem, 1).1,
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "10000 shrunk copies already exist",
        ),
    })
}

fn output_stem(input: &Path) -> &str {
    input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("book")
}

fn output_candidate(dir: &Path, stem: &str, attempt: u32) -> (String, PathBuf, PathBuf) {
    let final_name = if attempt == 1 {
        format!("{stem} (shrunk).epub")
    } else {
        format!("{stem} (shrunk {attempt}).epub")
    };
    let final_path = dir.join(&final_name);
    let part_path = dir.join(format!("{final_name}.part"));
    (final_name, final_path, part_path)
}

struct WriteOutcome {
    images_recompressed: usize,
    images_kept: usize,
}

fn write_shrunk<R: Read + Seek, W: Write + Seek>(
    archive: &mut ZipArchive<R>,
    out: W,
    quality: Quality,
    progress: &mut impl FnMut(Progress<'_>),
) -> Result<(WriteOutcome, W), ZipError> {
    let mut writer = ZipWriter::new(out);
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
    for index in 0..total {
        let (name, is_image_file) = {
            let raw = archive.by_index_raw(index)?;
            let name = raw.name()?.into_owned();
            let is_image_file = !raw.is_dir() && image_codec::image_kind(&name).is_some();
            (name, is_image_file)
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
                            SimpleFileOptions::default()
                                .compression_method(CompressionMethod::Stored),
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

    let mut out = writer.finish()?;
    out.flush()?;
    Ok((outcome, out))
}

/// A `Write + Seek` sink that only counts bytes, used by dry runs so no file
/// or temporary file is created.
struct CountingSink {
    position: u64,
    length: u64,
}

impl CountingSink {
    fn new() -> Self {
        Self {
            position: 0,
            length: 0,
        }
    }

    fn len(&self) -> u64 {
        self.length
    }
}

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = self
            .position
            .checked_add(buf.len() as u64)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "overflow"))?;
        self.position = end;
        if end > self.length {
            self.length = end;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Seek for CountingSink {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(offset) => self.position as i128 + offset as i128,
            SeekFrom::End(offset) => self.length as i128 + offset as i128,
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "negative seek",
            ));
        }
        self.position = next as u64;
        if self.position > self.length {
            self.length = self.position;
        }
        Ok(self.position)
    }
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
