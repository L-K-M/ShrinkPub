//! Command-line frontend for `shrinkpub-core`: shrink EPUBs from the
//! terminal or from scripts, no GUI required.
//!
//! Exit codes: 0 = every file shrunk (or was skipped), 1 = at least one file
//! failed, 2 = bad arguments (clap's default).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

use clap::Parser;
use shrinkpub_core::{
    has_epub_extension, shrink_epub_with_options, Progress, Quality, ShrinkOptions, ShrinkReport,
};

#[derive(Parser)]
#[command(
    name = "shrinkpub",
    version,
    about = "Shrink EPUB files by recompressing the images inside them",
    after_help = "Each input gets a \"<name> (shrunk).epub\" sibling; with --output-dir, results go there. Originals are never touched."
)]
struct Args {
    /// EPUB files or folders to shrink. Folders are searched recursively for .epub files.
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Quality tier: veryhigh, high, medium, low, verylow, terrible or atrocious.
    #[arg(short, long, default_value = "medium", value_parser = parse_quality)]
    quality: Quality,

    /// Print per-entry progress while shrinking.
    #[arg(short, long)]
    verbose: bool,

    /// Write outputs into this folder instead of next to each input.
    #[arg(short = 'o', long, value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Report what would be saved without writing any files.
    #[arg(long)]
    dry_run: bool,

    /// Number of books to shrink concurrently.
    #[arg(short = 'j', long, default_value = "1", value_parser = parse_jobs)]
    jobs: usize,

    /// Print one JSON object per input instead of human lines.
    #[arg(long)]
    json: bool,

    /// Suppress success lines; errors still go to stderr.
    #[arg(long)]
    quiet: bool,

    /// Skip a book when its "<name> (shrunk).epub" already exists in the target folder.
    #[arg(long)]
    skip_existing: bool,

    /// Maximum output size, for example 25MB or 25MiB. Tries lower quality tiers until it fits.
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    max_size: Option<u64>,
}

#[derive(Clone)]
struct Config {
    quality: Quality,
    output_dir: Option<PathBuf>,
    dry_run: bool,
    verbose: bool,
    skip_existing: bool,
    max_size: Option<u64>,
}

enum Outcome {
    Success {
        input: PathBuf,
        report: ShrinkReport,
        quality: Quality,
        dry_run: bool,
    },
    Skipped {
        input: PathBuf,
        output: PathBuf,
    },
    Error {
        input: PathBuf,
        message: String,
    },
}

struct InputItem {
    path: PathBuf,
    /// Folder structure below a folder argument, preserved under --output-dir.
    relative_parent: PathBuf,
}

struct Collected {
    inputs: Vec<InputItem>,
    errors: Vec<(PathBuf, String)>,
    skipped_shrunk: usize,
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

fn parse_jobs(raw: &str) -> Result<usize, String> {
    let jobs: usize = raw
        .parse()
        .map_err(|_| "jobs must be a whole number between 1 and 64".to_string())?;
    if (1..=64).contains(&jobs) {
        Ok(jobs)
    } else {
        Err("jobs must be a whole number between 1 and 64".to_string())
    }
}

/// Parse a byte size with an optional unit: 25000000, 25MB (decimal) or
/// 25MiB (binary), plus the short K/M/G and KiB/MiB/GiB forms.
fn parse_size(raw: &str) -> Result<u64, String> {
    let text = raw.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid size \"{raw}\" (try 25MB or 25MiB)"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("invalid size \"{raw}\" (try 25MB or 25MiB)"));
    }
    let multiplier: f64 = match unit.trim().to_ascii_uppercase().as_str() {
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
    if bytes > u64::MAX as f64 {
        return Err(format!("size \"{raw}\" is too large"));
    }
    Ok(bytes.round() as u64)
}

fn main() -> ExitCode {
    let args = Args::parse();

    if let Some(dir) = &args.output_dir {
        if let Err(error) = fs::create_dir_all(dir) {
            eprintln!("error: cannot create folder {}: {error}", dir.display());
            return ExitCode::FAILURE;
        }
    }

    match run(args) {
        Ok(failures) => {
            if failures > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: cannot write output: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> io::Result<usize> {
    let collected = collect_inputs(&args.paths);
    let mut failures = 0;

    if collected.skipped_shrunk > 0 && !args.quiet {
        let noun = if collected.skipped_shrunk == 1 {
            "file"
        } else {
            "files"
        };
        eprintln!(
            "note: skipped {} already-shrunk {} found in folders",
            collected.skipped_shrunk, noun
        );
    }

    for (path, message) in &collected.errors {
        if args.json {
            write_stdout_line(&error_json(path, message))?;
        } else {
            eprintln!("error: {message}");
        }
        failures += 1;
    }

    if collected.inputs.is_empty() && collected.errors.is_empty() {
        let message = "no EPUB files found";
        if args.json {
            write_stdout_line(&error_json(Path::new(""), message))?;
        } else {
            eprintln!("error: {message}");
        }
        return Ok(failures + 1);
    }

    let config = Config {
        quality: args.quality,
        output_dir: args.output_dir.clone(),
        dry_run: args.dry_run,
        verbose: args.verbose,
        skip_existing: args.skip_existing,
        max_size: args.max_size,
    };
    let total_inputs = collected.inputs.len();
    let multiple = total_inputs > 1;

    if args.jobs <= 1 || total_inputs <= 1 {
        for item in &collected.inputs {
            if print_outcome(&process_one(item, &config, multiple), &args)? {
                failures += 1;
            }
        }
    } else {
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let (sender, receiver) = mpsc::channel();
        let workers = args.jobs.min(total_inputs);
        let result: io::Result<()> = std::thread::scope(|scope| {
            for _ in 0..workers {
                let sender = sender.clone();
                let inputs = &collected.inputs;
                let next = &next;
                let stop = &stop;
                let config = &config;
                scope.spawn(move || loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= inputs.len() {
                        break;
                    }
                    if sender
                        .send(process_one(&inputs[index], config, true))
                        .is_err()
                    {
                        break;
                    }
                });
            }
            drop(sender);
            for outcome in receiver {
                match print_outcome(&outcome, &args) {
                    Ok(true) => failures += 1,
                    Ok(false) => {}
                    Err(error) => {
                        stop.store(true, Ordering::Relaxed);
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
        result?;
    }

    Ok(failures)
}

fn write_stdout_line(line: &str) -> io::Result<()> {
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    writeln!(lock, "{line}")
}

/// Expand folder arguments into sorted `.epub` files, leaving explicit file
/// arguments in order. Hidden entries, `__MACOSX`, and already-shrunk names
/// found inside folders are skipped.
fn collect_inputs(paths: &[PathBuf]) -> Collected {
    let mut collected = Collected {
        inputs: Vec::new(),
        errors: Vec::new(),
        skipped_shrunk: 0,
    };

    for path in paths {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                let mut stack = vec![(path.clone(), PathBuf::new())];
                while let Some((dir, relative_parent)) = stack.pop() {
                    let read_dir = match fs::read_dir(&dir) {
                        Ok(entries) => entries,
                        Err(error) => {
                            collected.errors.push((
                                dir.clone(),
                                format!("cannot read folder {}: {error}", dir.display()),
                            ));
                            continue;
                        }
                    };
                    let mut entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
                    entries.sort_by_key(|entry| entry.file_name());
                    let mut child_dirs = Vec::new();
                    for entry in entries {
                        let name = entry.file_name();
                        if name.to_string_lossy().starts_with('.') || name == "__MACOSX" {
                            continue;
                        }
                        let child = entry.path();
                        match entry.file_type() {
                            Ok(file_type) if file_type.is_dir() => {
                                child_dirs.push((child, relative_parent.join(&name)))
                            }
                            Ok(_) => {
                                if has_epub_extension(&child) {
                                    if looks_like_shrunk_output(&child) {
                                        collected.skipped_shrunk += 1;
                                    } else {
                                        collected.inputs.push(InputItem {
                                            path: child,
                                            relative_parent: relative_parent.clone(),
                                        });
                                    }
                                }
                            }
                            Err(error) => collected.errors.push((
                                child.clone(),
                                format!("cannot read {}: {error}", child.display()),
                            )),
                        }
                    }
                    while let Some(child) = child_dirs.pop() {
                        stack.push(child);
                    }
                }
            }
            Ok(_) => collected.inputs.push(InputItem {
                path: path.clone(),
                relative_parent: PathBuf::new(),
            }),
            Err(error) => collected.errors.push((
                path.clone(),
                format!("cannot read {}: {error}", path.display()),
            )),
        }
    }

    collected
}

/// Match only names ShrinkPub writes itself: stem ending in " (shrunk)" or
/// " (shrunk N)" for a positive number.
fn looks_like_shrunk_output(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if let Some(prefix) = stem.strip_suffix(" (shrunk)") {
        return !prefix.is_empty();
    }
    let Some(rest) = stem.strip_suffix(')') else {
        return false;
    };
    let Some((prefix, number)) = rest.rsplit_once(" (shrunk ") else {
        return false;
    };
    !prefix.is_empty()
        && !number.is_empty()
        && number.chars().all(|character| character.is_ascii_digit())
        && !number.starts_with('0')
}

fn default_output_path(input: &Path, output_dir: Option<&Path>) -> PathBuf {
    let dir = output_dir.unwrap_or_else(|| input.parent().unwrap_or_else(|| Path::new(".")));
    let stem = input
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("book");
    dir.join(format!("{stem} (shrunk).epub"))
}

fn process_one(item: &InputItem, config: &Config, multiple: bool) -> Outcome {
    let input = item.path.as_path();
    let destination = config
        .output_dir
        .as_ref()
        .map(|root| root.join(&item.relative_parent));
    if !config.dry_run {
        if let Some(dir) = &destination {
            if let Err(error) = fs::create_dir_all(dir) {
                return Outcome::Error {
                    input: input.to_path_buf(),
                    message: format!("cannot create folder {}: {error}", dir.display()),
                };
            }
        }
    }
    if config.skip_existing {
        let target = default_output_path(input, destination.as_deref());
        if target.exists() {
            return Outcome::Skipped {
                input: input.to_path_buf(),
                output: target,
            };
        }
    }

    let options = ShrinkOptions {
        output_dir: destination.clone(),
        dry_run: config.dry_run,
    };
    let mut progress = |entry: Progress<'_>| {
        if !config.verbose {
            return;
        }
        if multiple {
            eprintln!(
                "  {}: [{}/{}] {}",
                input.display(),
                entry.index + 1,
                entry.total,
                entry.entry_name
            );
        } else {
            eprintln!(
                "  [{}/{}] {}",
                entry.index + 1,
                entry.total,
                entry.entry_name
            );
        }
    };

    if let Some(limit) = config.max_size {
        let start = Quality::ALL
            .iter()
            .position(|quality| *quality == config.quality)
            .unwrap_or(0);
        let mut chosen = None;
        let mut last = None;
        let mut chosen_report = None;
        for quality in Quality::ALL[start..].iter().copied() {
            let probe_options = ShrinkOptions {
                output_dir: destination.clone(),
                dry_run: true,
            };
            match shrink_epub_with_options(input, quality, &probe_options, |_| {}) {
                Ok(report) => {
                    if report.output_bytes <= limit {
                        chosen = Some(quality);
                        chosen_report = Some(report);
                        break;
                    }
                    last = Some((quality, report.output_bytes));
                }
                Err(error) => {
                    return Outcome::Error {
                        input: input.to_path_buf(),
                        message: error.to_string(),
                    }
                }
            }
        }
        let Some(quality) = chosen else {
            let (quality, bytes) = last.unwrap_or((Quality::Atrocious, 0));
            return Outcome::Error {
                input: input.to_path_buf(),
                message: format!(
                    "{}: cannot fit under {} (smallest is {} at {})",
                    input.display(),
                    format_bytes(limit),
                    format_bytes(bytes),
                    quality.label()
                ),
            };
        };
        if config.dry_run {
            return Outcome::Success {
                input: input.to_path_buf(),
                report: chosen_report.expect("chosen tier has a report"),
                quality,
                dry_run: true,
            };
        }
        return match shrink_epub_with_options(input, quality, &options, &mut progress) {
            Ok(report) => Outcome::Success {
                input: input.to_path_buf(),
                report,
                quality,
                dry_run: false,
            },
            Err(error) => Outcome::Error {
                input: input.to_path_buf(),
                message: error.to_string(),
            },
        };
    }

    match shrink_epub_with_options(input, config.quality, &options, &mut progress) {
        Ok(report) => Outcome::Success {
            input: input.to_path_buf(),
            report,
            quality: config.quality,
            dry_run: config.dry_run,
        },
        Err(error) => Outcome::Error {
            input: input.to_path_buf(),
            message: error.to_string(),
        },
    }
}

fn print_outcome(outcome: &Outcome, args: &Args) -> io::Result<bool> {
    match outcome {
        Outcome::Success {
            input,
            report,
            quality,
            dry_run,
        } => {
            if args.json {
                write_stdout_line(&success_json(input, report, *quality, *dry_run))?;
            } else if !args.quiet {
                let prefix = if *dry_run { "would shrink " } else { "" };
                let suffix = if *quality != args.quality {
                    format!(" (quality {})", quality.id())
                } else {
                    String::new()
                };
                write_stdout_line(&format!("{prefix}{}{suffix}", summarize(input, report)))?;
            }
            Ok(false)
        }
        Outcome::Skipped { input, output } => {
            if args.json {
                write_stdout_line(&format!(
                    "{{\"input\":\"{}\",\"output\":\"{}\",\"status\":\"skipped\"}}",
                    json_escape(&input.to_string_lossy()),
                    json_escape(&output.to_string_lossy())
                ))?;
            } else if !args.quiet {
                write_stdout_line(&format!(
                    "{} -> {} (skipped: output already exists)",
                    input.display(),
                    output.display()
                ))?;
            }
            Ok(false)
        }
        Outcome::Error { input, message } => {
            if args.json {
                write_stdout_line(&error_json(input, message))?;
            } else {
                eprintln!("error: {message}");
            }
            Ok(true)
        }
    }
}

fn success_json(input: &Path, report: &ShrinkReport, quality: Quality, dry_run: bool) -> String {
    let saved = report.input_bytes.saturating_sub(report.output_bytes);
    let percent = if report.input_bytes > 0 && report.output_bytes < report.input_bytes {
        format!("{:.0}", saved as f64 / report.input_bytes as f64 * 100.0)
    } else {
        "null".to_string()
    };
    format!(
        "{{\"input\":\"{}\",\"output\":\"{}\",\"status\":\"ok\",\"dry_run\":{},\"quality\":\"{}\",\"input_bytes\":{},\"output_bytes\":{},\"saved_bytes\":{},\"saved_percent\":{},\"images_recompressed\":{},\"images_kept\":{},\"entries_total\":{}}}",
        json_escape(&input.to_string_lossy()),
        json_escape(&report.output_path.to_string_lossy()),
        dry_run,
        quality.id(),
        report.input_bytes,
        report.output_bytes,
        saved,
        percent,
        report.images_recompressed,
        report.images_kept,
        report.entries_total,
    )
}

fn error_json(input: &Path, message: &str) -> String {
    format!(
        "{{\"input\":\"{}\",\"status\":\"error\",\"error\":\"{}\"}}",
        json_escape(&input.to_string_lossy()),
        json_escape(message)
    )
}

fn json_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if (c as u32) < 0x20 => escaped.push_str(&format!("\\u{:04x}", c as u32)),
            c => escaped.push(c),
        }
    }
    escaped
}

fn summarize(input: &Path, report: &ShrinkReport) -> String {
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
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_all_tiers_case_insensitively() {
        assert_eq!(parse_quality("medium"), Ok(Quality::Medium));
        assert_eq!(parse_quality("VeryHigh"), Ok(Quality::VeryHigh));
        assert_eq!(parse_quality("ATROCIOUS"), Ok(Quality::Atrocious));
        assert!(parse_quality("ultra").is_err());
    }

    #[test]
    fn parses_sizes_with_units() {
        assert_eq!(parse_size("25000000"), Ok(25_000_000));
        assert_eq!(parse_size("25MB"), Ok(25_000_000));
        assert_eq!(parse_size("25MiB"), Ok(25 * 1024 * 1024));
        assert_eq!(parse_size("1.5 MiB"), Ok(1_572_864));
        assert_eq!(parse_size("2KiB"), Ok(2048));
        assert!(parse_size("").is_err());
        assert!(parse_size("0").is_err());
        assert!(parse_size("-5MB").is_err());
        assert!(parse_size("5 parsecs").is_err());
    }

    #[test]
    fn parses_jobs_range() {
        assert_eq!(parse_jobs("1"), Ok(1));
        assert_eq!(parse_jobs("8"), Ok(8));
        assert!(parse_jobs("0").is_err());
        assert!(parse_jobs("65").is_err());
        assert!(parse_jobs("many").is_err());
    }

    #[test]
    fn json_escape_quotes_and_controls() {
        assert_eq!(json_escape("a\"b\\c\nd\te"), "a\\\"b\\\\c\\nd\\te");
        assert_eq!(json_escape("\u{1}"), "\\u0001");
    }

    #[test]
    fn folders_are_searched_recursively_without_shrunk_outputs() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("shrinkpub-cli-{}-{unique}", std::process::id()));
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("a.epub"), b"a").unwrap();
        fs::write(root.join("notes.txt"), b"not a book").unwrap();
        fs::write(root.join(".hidden.epub"), b"hidden").unwrap();
        fs::write(nested.join("b.EPUB"), b"b").unwrap();
        fs::write(nested.join("b (shrunk).epub"), b"already").unwrap();

        let collected = collect_inputs(std::slice::from_ref(&root));
        assert!(collected.errors.is_empty());
        let names: Vec<String> = collected
            .inputs
            .iter()
            .map(|item| item.path.strip_prefix(&root).unwrap().display().to_string())
            .collect();
        assert_eq!(names, vec!["a.epub", "nested/b.EPUB"]);
        assert_eq!(collected.inputs[0].relative_parent, PathBuf::new());
        assert_eq!(collected.inputs[1].relative_parent, PathBuf::from("nested"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recognizes_only_its_own_shrunk_suffixes() {
        assert!(looks_like_shrunk_output(Path::new("Book (shrunk).epub")));
        assert!(looks_like_shrunk_output(Path::new("Book (shrunk 2).epub")));
        assert!(looks_like_shrunk_output(Path::new("Book (shrunk 12).epub")));
        assert!(!looks_like_shrunk_output(Path::new(
            "Honey (shrunk edition).epub"
        )));
        assert!(!looks_like_shrunk_output(Path::new("Book (shrunk 0).epub")));
        assert!(!looks_like_shrunk_output(Path::new("Book.epub")));
        assert!(!looks_like_shrunk_output(Path::new(" (shrunk).epub")));
    }

    #[test]
    fn help_mentions_output_dir() {
        use clap::CommandFactory;
        let help = Args::command().render_help().to_string();
        assert!(help.contains("with --output-dir"));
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
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }
}
