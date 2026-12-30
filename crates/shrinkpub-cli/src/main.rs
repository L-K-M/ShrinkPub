//! Command-line frontend for `shrinkpub-core`: shrink EPUBs from the
//! terminal or from scripts, no GUI required.
//!
//! Exit codes: 0 = every file shrunk, 1 = at least one file failed,
//! 2 = bad arguments (clap's default).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use shrinkpub_core::{
    shrink_epub, shrink_epub_to_fit, FitPhase, FitShrinkOutcome, Quality, ShrinkReport,
};

#[derive(Parser)]
#[command(
    name = "shrinkpub",
    version,
    about = "Shrink EPUB files by recompressing the images inside them",
    after_help = "Each input gets a \"<name> (shrunk).epub\" sibling; originals are never touched."
)]
struct Args {
    /// EPUB files to shrink.
    #[arg(required = true, value_name = "EPUB")]
    files: Vec<PathBuf>,

    /// Quality tier: veryhigh, high, medium, low, verylow, terrible or atrocious
    /// (default: medium).
    #[arg(short, long, value_parser = parse_quality)]
    quality: Option<Quality>,

    /// Print per-entry progress while shrinking.
    #[arg(short, long)]
    verbose: bool,

    /// Maximum output size, for example 25MB or 25MiB. Tries quality from
    /// Very High to Atrocious and keeps the first level that fits.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, conflicts_with = "quality")]
    max_size: Option<u64>,
}

fn parse_quality(raw: &str) -> Result<Quality, String> {
    Quality::from_id(&raw.to_lowercase()).ok_or_else(|| {
        let tiers: Vec<&str> = Quality::ALL.iter().map(|q| q.id()).collect();
        format!(
            "unknown quality tier (expected one of: {})",
            tiers.join(", ")
        )
    })
}

/// Parse a byte size with an optional unit: bytes by default, decimal
/// KB/MB/GB, binary KiB/MiB/GiB, and the short K/M/G decimal forms.
fn parse_size(raw: &str) -> Result<u64, String> {
    let text = raw.trim();
    let split = text
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid size \"{raw}\" (try 25MB or 25MiB)"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("invalid size \"{raw}\" (try 25MB or 25MiB)"));
    }
    let multiplier = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1.0,
        "K" | "KB" => 1_000.0,
        "KIB" => 1024.0,
        "M" | "MB" => 1_000_000.0,
        "MIB" => 1024.0 * 1024.0,
        "G" | "GB" => 1_000_000_000.0,
        "GIB" => 1024.0 * 1024.0 * 1024.0,
        _ => {
            return Err(format!(
                "invalid size unit in \"{raw}\" (try 25MB or 25MiB)"
            ))
        }
    };
    let bytes = value * multiplier;
    if bytes > u64::MAX as f64 || bytes.round() < 1.0 {
        return Err(format!("invalid size \"{raw}\" (try 25MB or 25MiB)"));
    }
    Ok(bytes.round() as u64)
}

fn main() -> ExitCode {
    let args = Args::parse();

    let mut failures = 0;
    for file in &args.files {
        let result: Result<(ShrinkReport, Option<Quality>), String> =
            if let Some(limit) = args.max_size {
                let progress = |fit: shrinkpub_core::FitProgress<'_>| {
                    if args.verbose {
                        let action = match fit.phase {
                            FitPhase::Measuring => "Trying",
                            FitPhase::Writing => "Writing",
                        };
                        eprintln!(
                            "  [{}/{}] {} {}, pass {}/{}: {}",
                            fit.entry.index + 1,
                            fit.entry.total,
                            action,
                            fit.quality.label(),
                            fit.quality_index + 1,
                            fit.quality_count,
                            fit.entry.entry_name
                        );
                    }
                };
                match shrink_epub_to_fit(file, limit, progress) {
                    Ok(FitShrinkOutcome::Fit { report, quality }) => Ok((report, Some(quality))),
                    Ok(FitShrinkOutcome::TooLarge {
                        smallest_bytes,
                        quality,
                    }) => Err(format!(
                        "{} cannot fit under {} (even {} is {})",
                        file.display(),
                        format_bytes(limit),
                        quality.label(),
                        format_bytes(smallest_bytes)
                    )),
                    Err(error) => Err(error.to_string()),
                }
            } else {
                let progress = |progress: shrinkpub_core::Progress<'_>| {
                    if args.verbose {
                        eprintln!(
                            "  [{}/{}] {}",
                            progress.index + 1,
                            progress.total,
                            progress.entry_name
                        );
                    }
                };
                shrink_epub(file, args.quality.unwrap_or(Quality::Medium), progress)
                    .map(|report| (report, None))
                    .map_err(|error| error.to_string())
            };
        match result {
            Ok((report, quality)) => {
                let mut line = summarize(file, &report);
                if let Some(quality) = quality {
                    line.push_str(&format!(" (quality {})", quality.id()));
                }
                println!("{line}");
            }
            Err(error) => {
                eprintln!("error: {error}");
                failures += 1;
            }
        }
    }

    if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn summarize(input: &std::path::Path, report: &ShrinkReport) -> String {
    format!(
        "{} -> {} ({} -> {}, saved {}, {} images recompressed, {} kept as-is)",
        input.display(),
        report.output_path.display(),
        format_bytes(report.input_bytes),
        format_bytes(report.output_bytes),
        format_saving(report.input_bytes, report.output_bytes),
        report.images_recompressed,
        report.images_kept,
    )
}

/// Human byte size, binary units, one decimal ("4.2 MiB").
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Saved percentage, or a note when nothing was gained.
fn format_saving(input: u64, output: u64) -> String {
    if output >= input || input == 0 {
        return "nothing".to_string();
    }
    let percent = (input - output) as f64 / input as f64 * 100.0;
    format!("{percent:.0}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_tiers_case_insensitively() {
        assert_eq!(parse_quality("medium"), Ok(Quality::Medium));
        assert_eq!(parse_quality("VeryHigh"), Ok(Quality::VeryHigh));
        assert_eq!(parse_quality("ATROCIOUS"), Ok(Quality::Atrocious));
        assert!(parse_quality("ultra").is_err());
    }

    #[test]
    fn formats_bytes_humanely() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(4 * 1024 * 1024 + 200 * 1024), "4.2 MiB");
    }

    #[test]
    fn formats_savings() {
        assert_eq!(format_saving(100, 40), "60%");
        assert_eq!(format_saving(100, 100), "nothing");
        assert_eq!(format_saving(100, 120), "nothing");
        assert_eq!(format_saving(0, 0), "nothing");
    }

    #[test]
    fn fixed_quality_and_target_size_conflict() {
        assert!(Args::try_parse_from(["shrinkpub", "book.epub"]).is_ok());
        assert!(Args::try_parse_from([
            "shrinkpub",
            "--quality",
            "low",
            "--max-size",
            "25MB",
            "book.epub"
        ])
        .is_err());
    }

    #[test]
    fn parses_decimal_and_binary_sizes() {
        assert_eq!(parse_size("25000000"), Ok(25_000_000));
        assert_eq!(parse_size("25MB"), Ok(25_000_000));
        assert_eq!(parse_size("25 MB"), Ok(25_000_000));
        assert_eq!(parse_size("25MiB"), Ok(25 * 1024 * 1024));
        assert_eq!(parse_size("1.5KiB"), Ok(1536));
        assert!(parse_size("zero").is_err());
        assert!(parse_size("0").is_err());
        assert!(parse_size("1XB").is_err());
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }
}
