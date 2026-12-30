//! Quality-tier search for a target output size.

use std::io::{Seek, SeekFrom, Write};

use zip::result::ZipError;
use zip::ZipArchive;

use crate::{
    open_epub, write_final_output, write_shrunk, Progress, Quality, ShrinkError, ShrinkReport,
};

/// Which part of a target-size fit is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitPhase {
    /// Measuring one quality tier without writing output bytes.
    Measuring,
    /// Writing the first tier that fits.
    Writing,
}

/// Progress of a target-size fit. `entry` counts entries within the current
/// pass; `quality_index`/`quality_count` identify the pass itself.
#[derive(Debug)]
pub struct FitProgress<'a> {
    pub phase: FitPhase,
    pub quality: Quality,
    pub quality_index: usize,
    pub quality_count: usize,
    pub entry: Progress<'a>,
}

/// Result of searching quality tiers for a target output size.
#[derive(Debug)]
pub enum FitShrinkOutcome {
    /// A fitting output was written. `quality` is the best tier that fit.
    Fit {
        report: ShrinkReport,
        quality: Quality,
    },
    /// No measured tier fits the target. Nothing was written.
    TooLarge {
        smallest_bytes: u64,
        quality: Quality,
    },
}

/// Shrink `input` to no more than `target_bytes`, trying tiers from best to
/// worst and keeping the first one that fits. Measurement happens in a
/// counting writer, so failed attempts never create output files or `.part`
/// siblings. If even Atrocious is too large, nothing is written.
///
/// `progress` reports both measurement and the final write. Entry indexes
/// count within the current pass; use the phase and quality index to explain
/// why a target-size fit can take several passes.
pub fn shrink_epub_to_fit(
    input: &std::path::Path,
    target_bytes: u64,
    mut progress: impl FnMut(FitProgress<'_>),
) -> Result<FitShrinkOutcome, ShrinkError> {
    let (input_bytes, mut archive) = open_epub(input)?;
    let mut smallest: Option<(u64, Quality)> = None;

    for (quality_index, quality) in Quality::ALL.into_iter().enumerate() {
        let measured = {
            let mut measure_progress = |entry: Progress<'_>| {
                progress(FitProgress {
                    phase: FitPhase::Measuring,
                    quality,
                    quality_index,
                    quality_count: Quality::ALL.len(),
                    entry,
                });
            };
            measure_shrunk(&mut archive, quality, &mut measure_progress).map_err(|source| {
                ShrinkError::Write {
                    path: input.to_path_buf(),
                    source,
                }
            })?
        };
        if smallest.is_none_or(|(smallest_bytes, _)| measured < smallest_bytes) {
            smallest = Some((measured, quality));
        }
        if measured <= target_bytes {
            let report = {
                let mut write_progress = |entry: Progress<'_>| {
                    progress(FitProgress {
                        phase: FitPhase::Writing,
                        quality,
                        quality_index,
                        quality_count: Quality::ALL.len(),
                        entry,
                    });
                };
                write_final_output(
                    input,
                    input_bytes,
                    &mut archive,
                    quality,
                    &mut write_progress,
                )?
            };
            return Ok(FitShrinkOutcome::Fit { report, quality });
        }
    }

    let (smallest_bytes, quality) = smallest.expect("Quality::ALL is not empty");
    Ok(FitShrinkOutcome::TooLarge {
        smallest_bytes,
        quality,
    })
}

fn measure_shrunk<R: std::io::Read + Seek>(
    archive: &mut ZipArchive<R>,
    quality: Quality,
    progress: &mut impl FnMut(Progress<'_>),
) -> Result<u64, ZipError> {
    let mut output = CountingSink::default();
    write_shrunk(archive, &mut output, quality, progress)?;
    Ok(output.len())
}

/// A writer that follows the zip writer's position and overwrites but keeps
/// no bytes. Seeking makes this more than a byte counter: local headers are
/// rewritten in place, so adding every written byte would overestimate the
/// finished container.
#[derive(Default)]
struct CountingSink {
    position: u64,
    length: u64,
}

impl CountingSink {
    fn len(&self) -> u64 {
        self.length
    }
}

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = self.position.checked_add(buf.len() as u64).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "size overflow")
        })?;
        self.position = end;
        self.length = self.length.max(end);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Seek for CountingSink {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let base = match position {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::End(offset) => self.length as i128 + offset as i128,
            SeekFrom::Current(offset) => self.position as i128 + offset as i128,
        };
        if base < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot seek before the start",
            ));
        }
        self.position = base as u64;
        Ok(self.position)
    }
}
