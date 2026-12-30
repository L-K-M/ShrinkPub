//! End-to-end checks for the command-line binary, using books built in-test.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const CONTAINER_XML: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

fn write_epub(path: &Path, marker: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let file = fs::File::create(path).unwrap();
    let mut zip = ZipWriter::new(file);
    zip.start_file(
        "mimetype",
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
    )
    .unwrap();
    zip.write_all(b"application/epub+zip").unwrap();
    for (name, data) in [
        ("META-INF/container.xml", CONTAINER_XML.as_bytes()),
        (
            "OEBPS/chapter.xhtml",
            format!("<html><body>{marker}</body></html>").as_bytes(),
        ),
    ] {
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn read_entry(path: &Path, name: &str) -> String {
    let mut archive = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut entry = archive.by_name(name).unwrap();
    let mut text = String::new();
    entry.read_to_string(&mut text).unwrap();
    text
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_shrinkpub"))
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn output_dir_preserves_folder_structure_and_skip_existing_keeps_both_books() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_epub(&root.join("same/Deutsch/Book.epub"), "Deutsch");
    write_epub(&root.join("same/English/Book.epub"), "English");

    let first = run(root, &["--output-dir", "out", "--skip-existing", "same"]);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let german = root.join("out/Deutsch/Book (shrunk).epub");
    let english = root.join("out/English/Book (shrunk).epub");
    assert!(german.exists(), "missing {}", german.display());
    assert!(english.exists(), "missing {}", english.display());
    assert!(!root.join("out/Book (shrunk).epub").exists());
    assert_eq!(
        read_entry(&german, "OEBPS/chapter.xhtml"),
        "<html><body>Deutsch</body></html>"
    );
    assert_eq!(
        read_entry(&english, "OEBPS/chapter.xhtml"),
        "<html><body>English</body></html>"
    );

    let second = run(
        root,
        &[
            "--output-dir",
            "out",
            "--skip-existing",
            "--json",
            "--quiet",
            "same",
        ],
    );
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let stdout = String::from_utf8_lossy(&second.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "stdout: {stdout}");
    assert!(lines
        .iter()
        .all(|line| line.contains("\"status\":\"skipped\"")));
    assert!(lines.iter().any(|line| line.contains("Deutsch")));
    assert!(lines.iter().any(|line| line.contains("English")));
}

#[test]
fn only_real_shrunk_names_are_skipped_and_counted_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_epub(&root.join("books/kept.epub"), "kept");
    write_epub(&root.join("books/Honey (shrunk edition).epub"), "honey");
    write_epub(&root.join("books/Skip (shrunk).epub"), "skip1");
    write_epub(&root.join("books/Skip (shrunk 2).epub"), "skip2");

    let output = run(root, &["--dry-run", "--json", "books"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "stdout: {stdout}");
    assert!(stdout.contains("kept.epub"), "stdout: {stdout}");
    assert!(
        stdout.contains("Honey (shrunk edition).epub"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("Skip (shrunk)"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("2 already-shrunk files"),
        "stderr: {stderr}"
    );

    let quiet = run(root, &["--dry-run", "--quiet", "books"]);
    assert!(quiet.status.success());
    assert!(
        !String::from_utf8_lossy(&quiet.stderr).contains("already-shrunk"),
        "quiet must not print the note: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );
}

#[test]
fn closed_stdout_pipe_ends_quietly_without_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let long_stem = "x".repeat(140);
    for index in 0..400 {
        write_epub(
            &root.join(format!("books/{long_stem}-{index:04}.epub")),
            "chapter",
        );
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_shrinkpub"))
        .current_dir(root)
        .args(["--dry-run", "--json", "books"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    assert!(!first_line.is_empty());
    drop(reader);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "status {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("panicked"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
