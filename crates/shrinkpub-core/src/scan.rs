//! Recursive folder scanning for EPUB inputs.
//!
//! Folder drops are convenience input, not a license to walk the whole disk:
//! scans do not follow symlinked directories, are depth- and count-capped, and
//! skip ShrinkPub's own generated outputs so monthly library re-runs do not
//! recursively feed old copies back into the tool.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::has_epub_extension;

const MAX_SCAN_DEPTH: usize = 32;
const MAX_SCANNED_ENTRIES: usize = 50_000;
const MAX_SCANNED_EPUBS: usize = 2_000;

/// EPUBs found below a dropped or passed folder.
#[derive(Debug, Clone)]
pub struct FolderScan {
    pub epubs: Vec<PathBuf>,
    /// True when a safety limit stopped the scan before every entry was seen.
    pub truncated: bool,
}

/// Recursively find EPUB files below `root`. Entries inside folders that are
/// not EPUBs are ignored; explicit non-EPUB inputs remain the caller's error
/// to report.
pub fn scan_folder_for_epubs(root: &Path) -> io::Result<FolderScan> {
    let metadata = fs::metadata(root).map_err(|source| context_error("inspect", root, source))?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a folder", root.display()),
        ));
    }

    let mut result = FolderScan {
        epubs: Vec::new(),
        truncated: false,
    };
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    let mut scanned_entries = 0usize;

    'scan: while let Some((dir, depth)) = pending.pop() {
        let mut entries = Vec::new();
        for entry in
            fs::read_dir(&dir).map_err(|source| context_error("read folder", &dir, source))?
        {
            let entry = entry.map_err(|source| context_error("read folder", &dir, source))?;
            entries.push(entry);
        }
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            scanned_entries += 1;
            if scanned_entries > MAX_SCANNED_ENTRIES {
                result.truncated = true;
                break 'scan;
            }

            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|source| context_error("inspect", &path, source))?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if depth >= MAX_SCAN_DEPTH {
                    result.truncated = true;
                } else {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() || !has_epub_extension(&path) || is_shrunk_output_name(&path) {
                continue;
            }

            result.epubs.push(path);
            if result.epubs.len() >= MAX_SCANNED_EPUBS {
                result.truncated = true;
                break 'scan;
            }
        }
    }

    result.epubs.sort();
    Ok(result)
}

fn context_error(action: &str, path: &Path, source: io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        format!("cannot {action} {}: {source}", path.display()),
    )
}

/// True for the exact output shapes produced by `create_output`:
/// `name (shrunk).epub` and `name (shrunk 2).epub` and later numbers.
fn is_shrunk_output_name(path: &Path) -> bool {
    if !has_epub_extension(path) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    // `.epub` is five ASCII bytes in every accepted capitalization.
    let stem = &name[..name.len() - ".epub".len()];
    if stem.ends_with(" (shrunk)") {
        return true;
    }
    let Some(numbered) = stem.strip_suffix(')') else {
        return false;
    };
    let Some((_, number)) = numbered.rsplit_once(" (shrunk ") else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"book").unwrap();
    }

    fn relative_names(scan: &FolderScan, root: &Path) -> Vec<String> {
        scan.epubs
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn finds_epubs_recursively_and_skips_generated_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("root.epub"));
        touch(&root.join("root (shrunk).epub"));
        touch(&root.join("root (shrunk 2).epub"));
        touch(&root.join("root (shrunk 9999).epub"));
        touch(&root.join("root (shrunk x).epub"));
        touch(&root.join("notes.txt"));
        touch(&root.join("nested/de.epub"));
        touch(&root.join("deep/fr.EPUB"));

        let scan = scan_folder_for_epubs(root).unwrap();

        assert!(!scan.truncated);
        assert_eq!(
            relative_names(&scan, root),
            vec![
                "deep/fr.EPUB",
                "nested/de.epub",
                "root (shrunk x).epub",
                "root.epub"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("real/book.epub"));
        std::os::unix::fs::symlink(root, root.join("real/loop")).unwrap();

        let scan = scan_folder_for_epubs(root).unwrap();

        assert_eq!(relative_names(&scan, root), vec!["real/book.epub"]);
    }

    #[test]
    fn rejects_a_file_as_scan_root() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("book.epub");
        touch(&file);

        let error = scan_folder_for_epubs(&file).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
