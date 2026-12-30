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

/// Bound on the declaration files we inspect while validating an archive.
const MAX_VALIDATION_ENTRY_BYTES: u64 = 1024 * 1024;

/// Obfuscation algorithms that are ordinary, identifier-keyed EPUB fonts, not
/// DRM. Anything else in `META-INF/encryption.xml` means the book is locked.
const FONT_OBFUSCATION_ALGORITHMS: [&str; 2] = [
    "http://www.idpf.org/2008/embedding",
    "http://ns.adobe.com/pdf/enc#RC",
];

/// Filesystem limit for one path component (bytes on Unix, UTF-16 units on
/// Windows; UTF-8 byte truncation stays under both).
const MAX_FILE_NAME_BYTES: usize = 255;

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
    #[error("{} is copy-protected and cannot be shrunk", path.display())]
    Protected { path: PathBuf },
    #[error("{} is damaged and cannot be read: {reason}", path.display())]
    Damaged { path: PathBuf, reason: String },
    #[error("cannot create output file {}: {source}", path.display())]
    CreateOutput {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot write {}: {source}", path.display())]
    WriteIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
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

    let metadata = fs::metadata(input).map_err(read_err)?;
    if metadata.is_dir() {
        let reason = if has_epub_extension(input) {
            "this is a folder with an .epub name, such as Apple Books' unpacked books; export the book as an .epub file first"
        } else {
            "it is a folder"
        };
        return Err(ShrinkError::NotAnEpub {
            path: input.to_path_buf(),
            reason: reason.into(),
        });
    }
    let input_bytes = metadata.len();
    if input_bytes == 0 {
        return Err(ShrinkError::NotAnEpub {
            path: input.to_path_buf(),
            reason: "the file is empty".into(),
        });
    }
    let file = File::open(input).map_err(read_err)?;
    let mut archive =
        ZipArchive::new(BufReader::new(file)).map_err(|e| ShrinkError::NotAnEpub {
            path: input.to_path_buf(),
            reason: match e {
                ZipError::Io(io) => return read_err(io),
                ZipError::UnsupportedArchive(_) => "it is not a supported ZIP archive".into(),
                ZipError::InvalidArchive(_) => "it is not a ZIP archive or is damaged".into(),
                _ => "it is not a ZIP archive or is damaged".into(),
            },
        })?;
    validate_epub(&mut archive, input)?;

    // Claim a slot and write the book into its `.part` sibling. Publishing
    // links that finished part to the first free final name without replacing
    // anything; if a name was taken while we wrote, the part is reused and
    // only the name advances, so the book is never compressed twice.
    let OutputSlot {
        final_path: initial_final_path,
        part_path,
        part_file,
    } = create_output(input)?;
    let result = match write_shrunk(&mut archive, part_file, quality, &mut progress) {
        Ok(result) => result,
        Err(source) => {
            // Never leave a half-written book behind.
            let _ = fs::remove_file(&part_path);
            return Err(map_write_error(input, &initial_final_path, source));
        }
    };
    let final_path = match publish_output(input, &part_path) {
        Ok(final_path) => final_path,
        Err(source) => {
            let _ = fs::remove_file(&part_path);
            return Err(ShrinkError::CreateOutput {
                path: initial_final_path,
                source,
            });
        }
    };

    let output_bytes = fs::metadata(&final_path)
        .map_err(|source| ShrinkError::CreateOutput {
            path: final_path.clone(),
            source,
        })?
        .len();

    Ok(ShrinkReport {
        output_path: final_path,
        input_bytes,
        output_bytes,
        images_recompressed: result.images_recompressed,
        images_kept: result.images_kept,
        entries_total: archive.len(),
    })
}

fn map_write_error(input: &Path, output: &Path, source: ZipError) -> ShrinkError {
    match source {
        ZipError::Io(source) => ShrinkError::WriteIo {
            path: output.to_path_buf(),
            source,
        },
        ZipError::InvalidArchive(_) => ShrinkError::Damaged {
            path: input.to_path_buf(),
            reason: "the archive is damaged or incomplete".into(),
        },
        ZipError::UnsupportedArchive(_) | ZipError::CompressionMethodNotSupported(_) => {
            ShrinkError::Damaged {
                path: input.to_path_buf(),
                reason: "it uses a ZIP feature ShrinkPub does not support".into(),
            }
        }
        ZipError::InvalidPassword => ShrinkError::Protected {
            path: input.to_path_buf(),
        },
        _ => ShrinkError::Damaged {
            path: input.to_path_buf(),
            reason: "the archive could not be read".into(),
        },
    }
}

enum FinalizeOutcome {
    Done,
    NameTaken,
    Failed(std::io::Error),
}

/// Give a finished `.part` file the first free numbered name next to the
/// input, without replacing anything and without rewriting the part. Names
/// whose `.part` is owned by another run are left alone; a race at link time
/// simply advances to the next candidate.
fn publish_output(input: &Path, part_path: &Path) -> Result<PathBuf, std::io::Error> {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let raw_stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("book");

    for attempt in 1..10_000u32 {
        let (final_path, candidate_part_path) = output_candidate(dir, raw_stem, attempt);
        if final_path.exists() {
            continue;
        }
        if candidate_part_path != part_path && candidate_part_path.exists() {
            continue;
        }
        match finalize_output(part_path, &final_path) {
            FinalizeOutcome::Done => return Ok(final_path),
            FinalizeOutcome::NameTaken => continue,
            FinalizeOutcome::Failed(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "10000 shrunk copies already exist",
    ))
}

/// Publish the finished `.part` under its final name without ever replacing
/// an existing file. A hard link is atomic and fails with `AlreadyExists`
/// when the destination is taken; the `.part` is removed once linked.
fn finalize_output(part_path: &Path, final_path: &Path) -> FinalizeOutcome {
    match fs::hard_link(part_path, final_path) {
        Ok(()) => {
            let _ = fs::remove_file(part_path);
            FinalizeOutcome::Done
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            FinalizeOutcome::NameTaken
        }
        Err(_) => {
            // Filesystems without hard links (some FAT/network mounts) still
            // need a fallback. Re-check the destination immediately before the
            // rename so an ordinary collision still becomes the next suffix.
            if final_path.exists() {
                return FinalizeOutcome::NameTaken;
            }
            match fs::rename(part_path, final_path) {
                Ok(()) => FinalizeOutcome::Done,
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists || final_path.exists() =>
                {
                    FinalizeOutcome::NameTaken
                }
                Err(error) => FinalizeOutcome::Failed(error),
            }
        }
    }
}

/// An EPUB must either declare the OCF mimetype or at least carry the OCF
/// container manifest. Anything else is rejected before any output exists.
/// DRM-encrypted books are refused too; ordinary font obfuscation is allowed.
fn validate_epub<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    input: &Path,
) -> Result<(), ShrinkError> {
    let mimetype_ok = archive.by_name("mimetype").is_ok_and(|entry| {
        let mut declared = String::new();
        entry
            .take(MAX_VALIDATION_ENTRY_BYTES)
            .read_to_string(&mut declared)
            .is_ok()
            && declared.trim() == EPUB_MIMETYPE
    });
    let container_ok = mimetype_ok || archive.by_name("META-INF/container.xml").is_ok();
    if !container_ok {
        return Err(ShrinkError::NotAnEpub {
            path: input.to_path_buf(),
            reason: "no EPUB mimetype or META-INF/container.xml entry".into(),
        });
    }
    if is_drm_protected(archive) {
        return Err(ShrinkError::Protected {
            path: input.to_path_buf(),
        });
    }
    Ok(())
}

/// True when `META-INF/encryption.xml` declares an encrypted resource with
/// anything other than the two standard identifier-based font obfuscation
/// algorithms. Those fonts stay readable because the book identifier (OPF)
/// passes through unchanged, so they must not trigger the DRM refusal.
fn is_drm_protected<R: Read + std::io::Seek>(archive: &mut ZipArchive<R>) -> bool {
    let Ok(entry) = archive.by_name("META-INF/encryption.xml") else {
        return false;
    };
    let mut xml = Vec::new();
    if entry
        .take(MAX_VALIDATION_ENTRY_BYTES + 1)
        .read_to_end(&mut xml)
        .is_err()
        || xml.len() as u64 > MAX_VALIDATION_ENTRY_BYTES
    {
        return true;
    }
    let Ok(xml) = String::from_utf8(xml) else {
        return true;
    };
    encryption_algorithms(&xml)
        .into_iter()
        .any(|algorithm| !FONT_OBFUSCATION_ALGORITHMS.contains(&algorithm))
}

/// Pull the `Algorithm="..."` values out of an XML declaration without a full
/// XML parser; the container manifest format is fixed and tiny.
fn encryption_algorithms(xml: &str) -> Vec<&str> {
    let mut algorithms = Vec::new();
    let mut rest = xml;
    while let Some(position) = rest.find("Algorithm") {
        let after = &rest[position + "Algorithm".len()..];
        let Some(after_eq) = after.trim_start().strip_prefix('=') else {
            rest = after;
            continue;
        };
        let after_eq = after_eq.trim_start();
        let Some(quote) = after_eq.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            rest = after_eq;
            continue;
        };
        let value_rest = &after_eq[quote.len_utf8()..];
        let Some(end) = value_rest.find(quote) else {
            break;
        };
        algorithms.push(&value_rest[..end]);
        rest = &value_rest[end + quote.len_utf8()..];
    }
    algorithms
}

/// A claimed output slot: bytes stream into the already-created `part_file`
/// at `part_path`, which is renamed to `final_path` once the shrink succeeds.
struct OutputSlot {
    final_path: PathBuf,
    part_path: PathBuf,
    part_file: File,
}

/// Shorten a string to at most `max_bytes` without splitting a UTF-8 character.
fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Claim a collision-free output slot next to the input. The `.part` file is
/// claimed with `create_new`, which makes the probe atomic against concurrent
/// shrinks; the final name is only ever created at publish time.
/// An existing `.part` (a concurrent run, or junk from a killed process) is
/// never touched — the next numbered name is used instead.
fn create_output(input: &Path) -> Result<OutputSlot, ShrinkError> {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let raw_stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("book");

    for attempt in 1..10_000u32 {
        let (final_path, part_path) = output_candidate(dir, raw_stem, attempt);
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
                    path: final_path,
                    source,
                })
            }
        }
    }
    let (path, _) = output_candidate(dir, raw_stem, 1);
    Err(ShrinkError::CreateOutput {
        path,
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "10000 shrunk copies already exist",
        ),
    })
}

/// Names for one numbered output slot, leaving room for both the final name
/// and its `.part` sibling so an input right at NAME_MAX can still be shrunk.
fn output_candidate(dir: &Path, raw_stem: &str, attempt: u32) -> (PathBuf, PathBuf) {
    let suffix = if attempt == 1 {
        " (shrunk).epub".to_string()
    } else {
        format!(" (shrunk {attempt}).epub")
    };
    let max_stem_bytes = MAX_FILE_NAME_BYTES.saturating_sub(suffix.len() + ".part".len());
    let stem = truncate_utf8(raw_stem, max_stem_bytes);
    let final_name = format!("{stem}{suffix}");
    let final_path = dir.join(&final_name);
    let part_path = dir.join(format!("{final_name}.part"));
    (final_path, part_path)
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

    writer.finish()?.flush()?;
    Ok(outcome)
}

fn read_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
) -> Option<Vec<u8>> {
    let mut entry = archive.by_index(index).ok()?;
    if entry.size() > MAX_IMAGE_BYTES {
        return None;
    }
    // Do not trust the header alone: cap the actual decompressed payload too.
    read_bounded(&mut entry, MAX_IMAGE_BYTES)
}

fn read_bounded<R: Read>(reader: R, limit: u64) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > limit {
        return None;
    }
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bounded_read_rejects_payloads_over_the_limit() {
        assert_eq!(read_bounded(Cursor::new(b"short"), 10).unwrap(), b"short");
        assert_eq!(
            read_bounded(Cursor::new(b"0123456789"), 10).unwrap().len(),
            10
        );
        assert!(read_bounded(Cursor::new(b"0123456789A"), 10).is_none());
    }

    #[test]
    fn encryption_algorithms_are_parsed_with_either_quote() {
        let xml = r#"<EncryptionMethod Algorithm="http://example.test/a"/><EncryptionMethod Algorithm='http://example.test/b'/>"#;
        assert_eq!(
            encryption_algorithms(xml),
            vec!["http://example.test/a", "http://example.test/b"]
        );
        assert!(encryption_algorithms("<encryption/>").is_empty());
    }

    #[test]
    fn font_obfuscation_is_not_drm() {
        let xml = r#"<encryption><EncryptionMethod Algorithm="http://www.idpf.org/2008/embedding"/><EncryptionMethod Algorithm="http://ns.adobe.com/pdf/enc#RC"/></encryption>"#;
        let algorithms = encryption_algorithms(xml);
        assert!(algorithms
            .iter()
            .all(|algorithm| FONT_OBFUSCATION_ALGORITHMS.contains(algorithm)));
        let drm = r#"<EncryptionMethod Algorithm="http://www.w3.org/2001/04/xmlenc#aes128-cbc"/>"#;
        assert!(encryption_algorithms(drm)
            .iter()
            .any(|algorithm| !FONT_OBFUSCATION_ALGORITHMS.contains(algorithm)));
    }
}
