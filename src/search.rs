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
    /// One entry per match, in walk order.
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

/// Walks `root` and collects every match of the pattern. The walk honours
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
        hits.extend(scan_file(entry.path(), &needle, sensitive));
        if hits.len() >= MAX_HITS {
            hits.truncate(MAX_HITS);
            return (hits, true);
        }
    }
    (hits, false)
}

/// Every match in `path`, or empty when the file is unreadable, binary, or
/// has no match. One hit per non-overlapping occurrence, like a quickfix
/// list from `vimgrep`.
fn scan_file(path: &Path, needle: &[char], sensitive: bool) -> Vec<SearchHit> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    if bytes.iter().take(SNIFF_BYTES).any(|byte| *byte == 0) {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut hits = Vec::new();
    for (line, text) in text.lines().enumerate() {
        for col in all_match_cols(text, needle, sensitive) {
            hits.push(SearchHit {
                path: path.to_path_buf(),
                line,
                col16: crate::lsp::char_to_utf16_col(text, col),
                text: text.to_owned(),
            });
        }
    }
    hits
}

/// The char columns of every non-overlapping occurrence of the pattern in
/// `line`, smartcase: a pattern with an uppercase character matches
/// case-sensitively, matching how the in-buffer `/` search behaves.
fn all_match_cols(line: &str, needle: &[char], sensitive: bool) -> Vec<usize> {
    let haystack: Vec<char> = line.chars().collect();
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let last = haystack.len() - needle.len();
    let mut cols = Vec::new();
    let mut start = 0;
    while start <= last {
        let Some(candidate) = haystack.get(start..start + needle.len()) else {
            break;
        };
        if candidate
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| crate::app::char_eq(*a, *b, sensitive))
        {
            cols.push(start);
            start += needle.len();
        } else {
            start += 1;
        }
    }
    cols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_match_cols_finds_smartcase_positions() {
        let needle: Vec<char> = "hello".chars().collect();
        assert_eq!(all_match_cols("say hello", &needle, true), vec![4]);
        assert_eq!(all_match_cols("hello hello", &needle, true), vec![0, 6]);
        assert_eq!(all_match_cols("HELLO", &needle, true), Vec::<usize>::new());
        // Case-insensitive: any casing of the pattern matches.
        assert_eq!(all_match_cols("HeLLo", &needle, false), vec![0]);
        // Non-overlapping: "aa" in "aaaa" matches at 0 and 2; in "aaa" only
        // at 0, since the next occurrence would overlap the consumed text.
        let aa: Vec<char> = "aa".chars().collect();
        assert_eq!(all_match_cols("aaaa", &aa, true), vec![0, 2]);
        assert_eq!(all_match_cols("aaa", &aa, true), vec![0]);
        // A needle longer than the line, or empty, never matches.
        assert_eq!(all_match_cols("ab", &needle, false), Vec::<usize>::new());
        assert_eq!(all_match_cols("ab", &[], false), Vec::<usize>::new());
    }

    #[test]
    fn scan_finds_matches_and_skips_binaries() {
        let root = std::env::temp_dir().join(format!("myde-search-test-{}", std::process::id()));
        // The directory may not exist yet; the cleanup error is fine.
        drop(std::fs::remove_dir_all(&root));
        assert!(std::fs::create_dir_all(root.join("sub")).is_ok());
        assert!(std::fs::write(root.join("a.txt"), "hello\nsecond\nhello again\n").is_ok());
        assert!(std::fs::write(root.join("sub").join("b.txt"), "say hello\n").is_ok());
        // A binary file whose head contains the pattern must be skipped.
        assert!(std::fs::write(root.join("bin.dat"), [0_u8, b'h', b'e', b'l', b'l', b'o']).is_ok());

        let (hits, truncated) = scan(&root, "hello");
        assert!(!truncated);
        assert_eq!(hits.len(), 3);
        // Walk order is not defined, so match on content instead.
        let a: Vec<&SearchHit> = hits
            .iter()
            .filter(|hit| hit.path.ends_with("a.txt"))
            .collect();
        assert_eq!(a.len(), 2);
        assert_eq!(a.first().map_or(usize::MAX, |hit| hit.line), 0);
        assert_eq!(a.first().map_or(usize::MAX, |hit| hit.col16), 0);
        assert_eq!(a.get(1).map_or(usize::MAX, |hit| hit.line), 2);
        assert_eq!(a.get(1).map_or(usize::MAX, |hit| hit.col16), 0);
        let b: Vec<&SearchHit> = hits
            .iter()
            .filter(|hit| hit.path.ends_with("b.txt"))
            .collect();
        assert_eq!(b.len(), 1);
        assert_eq!(b.first().map_or(usize::MAX, |hit| hit.line), 0);
        assert_eq!(b.first().map_or(usize::MAX, |hit| hit.col16), 4);
        assert!(hits.iter().all(|hit| !hit.path.ends_with("bin.dat")));

        drop(std::fs::remove_dir_all(&root));
    }
}
