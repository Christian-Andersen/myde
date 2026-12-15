//! In-process project search: a worker thread walks the project directory,
//! skips binaries and git-ignored files, and reports literal-substring
//! matches back to the editor loop through a channel.

use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// One match: where in which file.
#[derive(Clone, Debug)]
pub(crate) struct SearchHit {
    /// The absolute path of the file.
    pub(crate) path: PathBuf,
    /// Zero-based line of the match.
    pub(crate) line: usize,
    /// UTF-16 column of the match start, so jumps reuse the LSP jump path.
    pub(crate) col16: usize,
    /// The text of the matching line.
    pub(crate) text: String,
}

/// The worker's final report.
#[derive(Debug)]
pub(crate) struct SearchReport {
    /// The directory the search walked.
    pub(crate) root: PathBuf,
    /// The pattern that was searched for.
    pub(crate) pattern: String,
    /// One entry per matching line, in walk order.
    pub(crate) hits: Vec<SearchHit>,
    /// True when [`MAX_HITS`] was reached and the rest was not collected.
    pub(crate) truncated: bool,
}

/// Matches collected before the search stops.
const MAX_HITS: usize = 10_000;

/// Bytes of a file's head inspected for binary content.
const SNIFF_BYTES: usize = 8192;

/// Spawns the search worker for `pattern` under `root` and returns the
/// receiving end the editor pumps. The worker never panics: unreadable files
/// are skipped, and a dropped receiver simply ends it.
pub(crate) fn spawn(root: PathBuf, pattern: String) -> mpsc::Receiver<SearchReport> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (hits, truncated) = scan(&root, &pattern);
        // A dropped receiver (the search was replaced) simply ends the
        // worker; the send error is the intended exit path.
        drop(tx.send(SearchReport {
            root,
            pattern,
            hits,
            truncated,
        }));
    });
    rx
}

/// Walks `root` and collects the first match of each file. The walk honours
/// git ignores and skips hidden files, like the other tools in the family.
fn scan(root: &Path, pattern: &str) -> (Vec<SearchHit>, bool) {
    let needle: Vec<char> = pattern.chars().collect();
    let sensitive = needle.iter().any(|c| c.is_uppercase());
    let mut hits = Vec::new();
    let walker = ignore::WalkBuilder::new(root).build();
    for result in walker {
        if hits.len() >= MAX_HITS {
            return (hits, true);
        }
        let Ok(entry) = result else {
            continue;
        };
        // Only regular files: symlinked files, sockets and FIFOs are
        // deliberately not searched.
        #[expect(
            clippy::filetype_is_file,
            reason = "regular-files-only is deliberate, see the comment above"
        )]
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if let Some(hit) = scan_file(entry.path(), &needle, sensitive) {
            hits.push(hit);
        }
    }
    (hits, false)
}

/// The first match in `path`, or `None` when the file is unreadable, binary,
/// or has no match.
fn scan_file(path: &Path, needle: &[char], sensitive: bool) -> Option<SearchHit> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.iter().take(SNIFF_BYTES).any(|byte| *byte == 0) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    for (line, text) in text.lines().enumerate() {
        let Some(col) = first_match(text, needle, sensitive) else {
            continue;
        };
        return Some(SearchHit {
            path: path.to_path_buf(),
            line,
            col16: crate::lsp::char_to_utf16_col(text, col),
            text: text.to_owned(),
        });
    }
    None
}

/// The char column of the pattern's first occurrence in `line`, smartcase:
/// a pattern with an uppercase character matches case-sensitively, matching
/// how the in-buffer `/` search behaves.
fn first_match(line: &str, needle: &[char], sensitive: bool) -> Option<usize> {
    let haystack: Vec<char> = line.chars().collect();
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let last = haystack.len() - needle.len();
    for start in 0..=last {
        let Some(candidate) = haystack.get(start..start + needle.len()) else {
            continue;
        };
        if candidate
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| crate::app::char_eq(*a, *b, sensitive))
        {
            return Some(start);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_match_finds_smartcase_positions() {
        let needle: Vec<char> = "hello".chars().collect();
        assert_eq!(first_match("say hello", &needle, true), Some(4));
        assert_eq!(first_match("HELLO", &needle, true), None);
        // Case-insensitive: any casing of the pattern matches.
        assert_eq!(first_match("HeLLo", &needle, false), Some(0));
        // A needle longer than the line, or empty, never matches.
        assert_eq!(first_match("ab", &needle, false), None);
        assert_eq!(first_match("ab", &[], false), None);
    }

    #[test]
    fn scan_finds_matches_and_skips_binaries() {
        let root = std::env::temp_dir().join(format!("myde-search-test-{}", std::process::id()));
        // The directory may not exist yet; the cleanup error is fine.
        drop(std::fs::remove_dir_all(&root));
        assert!(std::fs::create_dir_all(root.join("sub")).is_ok());
        assert!(std::fs::write(root.join("a.txt"), "hello\nsecond\n").is_ok());
        assert!(std::fs::write(root.join("sub").join("b.txt"), "say hello\n").is_ok());
        // A binary file whose head contains the pattern must be skipped.
        assert!(std::fs::write(root.join("bin.dat"), [0_u8, b'h', b'e', b'l', b'l', b'o']).is_ok());

        let (hits, truncated) = scan(&root, "hello");
        assert!(!truncated);
        assert_eq!(hits.len(), 2);
        // Walk order is not defined, so match on content instead.
        let a = hits.iter().find(|hit| hit.path.ends_with("a.txt"));
        let b = hits.iter().find(|hit| hit.path.ends_with("b.txt"));
        assert_eq!(a.map_or(usize::MAX, |hit| hit.line), 0);
        assert_eq!(a.map_or(usize::MAX, |hit| hit.col16), 0);
        assert_eq!(b.map_or(usize::MAX, |hit| hit.line), 0);
        assert_eq!(b.map_or(usize::MAX, |hit| hit.col16), 4);
        assert!(hits.iter().all(|hit| !hit.path.ends_with("bin.dat")));

        drop(std::fs::remove_dir_all(&root));
    }
}
