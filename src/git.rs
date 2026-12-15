//! Read-only git integration via gix: porcelain status and unified diff.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use gix::bstr::BStr;
use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use gix::diff::blob::{Algorithm, InternedInput, UnifiedDiff, diff_with_slider_heuristics};

/// One status entry: the rendered `XY path` line and the file it names.
#[derive(Clone, Debug)]
pub(crate) struct GitEntry {
    /// Absolute path of the file, for jumping.
    pub(crate) path: PathBuf,
    /// The rendered line: two state characters and the repo-relative path,
    /// in `git status --porcelain` form.
    pub(crate) line: String,
}

/// The repository state both commands build on, resolved once.
struct Snapshot {
    repo: gix::Repository,
    /// Absolute worktree root.
    workdir: PathBuf,
    /// One `[index, worktree]` state pair per changed path, sorted by path.
    /// The first character is the index (staged) state, the second the
    /// worktree state; `'?'` marks untracked files.
    states: BTreeMap<PathBuf, [char; 2]>,
}

/// The porcelain status of the repository containing `root`: one entry per
/// changed path, sorted by path. `Err` carries a user-ready message.
pub(crate) fn status(root: &Path) -> Result<Vec<GitEntry>, String> {
    let snap = snapshot(root)?;
    let mut entries = Vec::new();
    for (path, [index, worktree]) in &snap.states {
        let shown = path.strip_prefix(&snap.workdir).unwrap_or(path);
        entries.push(GitEntry {
            line: format!("{index}{worktree} {}", shown.display()),
            path: path.clone(),
        });
    }
    Ok(entries)
}

/// The unified diff of the unstaged changes — `git diff`. With `path`
/// (relative to `root`), only that file. Files without unstaged changes
/// produce no entry, matching git; untracked files never do. Each entry is
/// one file's rendered diff: `diff --git` header plus hunks,
/// newline-terminated.
pub(crate) fn diff(root: &Path, path: Option<&Path>) -> Result<Vec<String>, String> {
    let snap = snapshot(root)?;
    let wanted: Option<PathBuf> = match path {
        None => None,
        Some(requested) => {
            let joined = if requested.is_absolute() {
                requested.to_path_buf()
            } else {
                root.join(requested)
            };
            // Resolve `..` lexically so the path matches the map's keys;
            // symlinks are not chased.
            let mut absolute = PathBuf::new();
            for component in joined.components() {
                match component {
                    std::path::Component::ParentDir => {
                        absolute.pop();
                    }
                    std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
                    | std::path::Component::CurDir
                    | std::path::Component::Normal(_) => {
                        absolute.push(component.as_os_str());
                    }
                }
            }
            if !absolute.starts_with(&snap.workdir) {
                return Err(format!(
                    "git: {} is outside the repository",
                    requested.display()
                ));
            }
            Some(absolute)
        }
    };
    let index = snap
        .repo
        .index_or_empty()
        .map_err(|error| format!("git: {error}"))?;
    let mut files = Vec::new();
    for (file, states) in &snap.states {
        let selected = wanted.as_ref().map_or_else(
            || unstaged(*states),
            |wanted| wanted == file && unstaged(*states),
        );
        if !selected {
            continue;
        }
        push_diff(&snap, &index, file, &mut files)?;
    }
    Ok(files)
}

/// Discovers the repository and collects the status of every changed path.
fn snapshot(root: &Path) -> Result<Snapshot, String> {
    let repo = gix::discover(root).map_err(|error| format!("git: {error}"))?;
    let Some(workdir) = repo.workdir() else {
        return Err("git: a bare repository has no worktree".to_owned());
    };
    let workdir = workdir.to_path_buf();
    let iter = repo
        .status(gix::progress::Discard)
        .map_err(|error| format!("git: {error}"))?
        .into_iter(Vec::new())
        .map_err(|error| format!("git: {error}"))?;
    // gix's iteration order is undefined, so everything lands in a
    // path-sorted map first; one path can carry both an index and a
    // worktree change at once.
    let mut states: BTreeMap<PathBuf, [char; 2]> = BTreeMap::new();
    for item in iter {
        let item = item.map_err(|error| format!("git: {error}"))?;
        match item {
            gix::status::Item::TreeIndex(change) => {
                let (location, letter) = match change {
                    gix::diff::index::Change::Addition { location, .. } => (location, 'A'),
                    gix::diff::index::Change::Deletion { location, .. } => (location, 'D'),
                    gix::diff::index::Change::Modification { location, .. } => (location, 'M'),
                    // Rename detection is off by default; when it fires,
                    // the underlying add/delete still shows up.
                    gix::diff::index::Change::Rewrite { .. } => continue,
                };
                set_state(&repo, &mut states, &location, 0, letter);
            }
            gix::status::Item::IndexWorktree(change) => match change {
                gix::status::index_worktree::Item::Modification {
                    rela_path, status, ..
                } => {
                    if let Some(letter) = worktree_letter(&status) {
                        set_state(&repo, &mut states, BStr::new(&rela_path), 1, letter);
                    }
                }
                gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                    set_state(&repo, &mut states, BStr::new(&entry.rela_path), 0, '?');
                    set_state(&repo, &mut states, BStr::new(&entry.rela_path), 1, '?');
                }
                // Rename/copy detection is rare without the rewrite
                // tracker configured, and the underlying add/delete still
                // shows up on its own.
                gix::status::index_worktree::Item::Rewrite { .. } => {}
            },
        }
    }
    Ok(Snapshot {
        repo,
        workdir,
        states,
    })
}

/// Records one state character for a repo-relative path, resolving it
/// against the worktree. Paths that cannot be resolved are skipped.
fn set_state(
    repo: &gix::Repository,
    states: &mut BTreeMap<PathBuf, [char; 2]>,
    rela: &BStr,
    slot: usize,
    letter: char,
) {
    let Some(path) = repo.workdir_path(rela) else {
        return;
    };
    let entry = states.entry(path).or_insert([' ', ' ']);
    if let Some(letter_slot) = entry.get_mut(slot) {
        *letter_slot = letter;
    }
}

/// The worktree-side porcelain letter of a modification entry, or `None`
/// when the file is clean (a stat-only freshness update).
const fn worktree_letter(
    status: &gix::status::plumbing::index_as_worktree::EntryStatus<(), gix::submodule::Status>,
) -> Option<char> {
    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
    match status {
        EntryStatus::Change(Change::Modification { .. } | Change::SubmoduleModification(_)) => {
            Some('M')
        }
        EntryStatus::Change(Change::Removed) => Some('D'),
        EntryStatus::Change(Change::Type { .. }) => Some('T'),
        EntryStatus::Conflict { .. } => Some('U'),
        EntryStatus::IntentToAdd => Some('A'),
        EntryStatus::NeedsUpdate(_) => None,
    }
}

/// True when the worktree side of a state pair is an unstaged change.
fn unstaged(states: [char; 2]) -> bool {
    matches!(states.get(1), Some('M' | 'D' | 'T'))
}

/// Renders one file's unstaged diff into `files`. Files that are not in the
/// index (untracked) produce nothing, like git.
fn push_diff(
    snap: &Snapshot,
    index: &gix::index::State,
    file: &Path,
    files: &mut Vec<String>,
) -> Result<(), String> {
    let rela = file.strip_prefix(&snap.workdir).unwrap_or(file);
    let Some(entry) = index
        .entries()
        .iter()
        .find(|entry| gix::path::from_bstr(entry.path(index)).is_ok_and(|path| &*path == rela))
    else {
        return Ok(());
    };
    let blob = snap
        .repo
        .find_blob(entry.id)
        .map_err(|error| format!("git: {error}"))?;
    let new = match std::fs::read(file) {
        Ok(bytes) => bytes,
        // Deleted in the worktree: everything is a removal.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("git: {}: {error}", file.display())),
    };
    let shown = rela.display().to_string();
    let mut text = format!("diff --git a/{shown} b/{shown}\n--- a/{shown}\n+++ b/{shown}\n");
    let input = InternedInput::new(blob.data.as_slice(), new.as_slice());
    let diff = diff_with_slider_heuristics(Algorithm::Histogram, &input);
    let body = UnifiedDiff::new(
        &diff,
        &input,
        HunkRenderer::default(),
        ContextSize::symmetrical(3),
    )
    .consume()
    .map_err(|error| format!("git: {error}"))?;
    if body.is_empty() {
        return Ok(());
    }
    text.push_str(&body);
    files.push(text);
    Ok(())
}

/// Collects rendered hunks into unified-diff text, git-style.
#[derive(Default)]
struct HunkRenderer {
    out: String,
}

impl ConsumeHunk for HunkRenderer {
    type Out = String;

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        // Writing to a String never fails; the trait's Result is nominal.
        #[expect(clippy::let_underscore_must_use, reason = "String writes cannot fail")]
        let _ = writeln!(
            self.out,
            "@@ -{},{} +{},{} @@",
            header.before_hunk_start,
            header.before_hunk_len,
            header.after_hunk_start,
            header.after_hunk_len
        );
        for (kind, line) in lines {
            let prefix = match kind {
                DiffLineKind::Context => " ",
                DiffLineKind::Add => "+",
                DiffLineKind::Remove => "-",
            };
            // Tokens carry their trailing newline, except a file's last
            // line; normalize so every rendered line ends with one.
            self.out.push_str(prefix);
            self.out.push_str(&String::from_utf8_lossy(line));
            if !line.ends_with(b"\n") {
                self.out.push('\n');
            }
        }
        Ok(())
    }

    fn finish(self) -> String {
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) {
        // A failing git command surfaces through the assertions in the
        // tests; the captured stderr explains why.
        let Ok(output) = Command::new("git").arg("-C").arg(root).args(args).output() else {
            return;
        };
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A fresh repository with one empty commit, for the tests below. The
    /// name keeps parallel tests in their own directory.
    fn fixture(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("myde-git-test-{}-{name}", std::process::id()));
        // The directory may not exist yet; the cleanup error is fine.
        drop(std::fs::remove_dir_all(&root));
        assert!(std::fs::create_dir_all(&root).is_ok());
        git(&root, &["init", "-q"]);
        git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "init",
                "--allow-empty",
            ],
        );
        root
    }

    #[test]
    fn status_lists_index_and_worktree_changes() {
        let root = fixture("status");
        assert!(std::fs::write(root.join("a.txt"), "one\n").is_ok());
        assert!(std::fs::write(root.join("staged.txt"), "same\n").is_ok());
        assert!(std::fs::write(root.join("deleted.txt"), "gone\n").is_ok());
        git(&root, &["add", "a.txt", "staged.txt", "deleted.txt"]);
        git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "init",
            ],
        );
        // Four states: worktree-modified, staged-modified, worktree-deleted,
        // and untracked.
        assert!(std::fs::write(root.join("a.txt"), "two\n").is_ok());
        assert!(std::fs::write(root.join("staged.txt"), "changed\n").is_ok());
        git(&root, &["add", "staged.txt"]);
        drop(std::fs::remove_file(root.join("deleted.txt")));
        assert!(std::fs::write(root.join("untracked.txt"), "new\n").is_ok());

        let result = status(&root);
        assert!(result.is_ok(), "status failed: {:?}", result.as_ref().err());
        let entries = result.unwrap_or_default();
        let line_of = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.path.ends_with(name))
                .map_or(String::new(), |entry| entry.line.clone())
        };
        assert_eq!(line_of("a.txt"), " M a.txt");
        assert_eq!(line_of("staged.txt"), "M  staged.txt");
        assert_eq!(line_of("deleted.txt"), " D deleted.txt");
        assert_eq!(line_of("untracked.txt"), "?? untracked.txt");
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn diff_renders_unified_hunks() {
        let root = fixture("diff-hunks");
        assert!(std::fs::write(root.join("f.txt"), "one\ntwo\nthree\n").is_ok());
        git(&root, &["add", "-A"]);
        git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "add",
            ],
        );
        assert!(std::fs::write(root.join("f.txt"), "one\nTWO\nthree\n").is_ok());

        let result = diff(&root, None);
        assert!(result.is_ok(), "diff failed: {:?}", result.as_ref().err());
        let files = result.unwrap_or_default();
        assert_eq!(files.len(), 1);
        let text = files.first().cloned().unwrap_or_default();
        assert!(text.starts_with("diff --git a/f.txt b/f.txt\n"), "{text}");
        assert!(text.contains("-two\n"), "{text}");
        assert!(text.contains("+TWO\n"), "{text}");
        assert!(text.contains("@@ "), "{text}");

        // The staged-only variant: stage the change, then nothing is
        // unstaged any more.
        git(&root, &["add", "f.txt"]);
        let result = diff(&root, None);
        assert!(result.is_ok());
        assert_eq!(result.unwrap_or_default().len(), 0);
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn diff_one_path_filters() {
        let root = fixture("diff-filter");
        assert!(std::fs::write(root.join("a.txt"), "x\n").is_ok());
        assert!(std::fs::write(root.join("b.txt"), "y\n").is_ok());
        git(&root, &["add", "-A"]);
        git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "add",
            ],
        );
        assert!(std::fs::write(root.join("a.txt"), "x2\n").is_ok());
        assert!(std::fs::write(root.join("b.txt"), "y2\n").is_ok());

        let result = diff(&root, Some(Path::new("b.txt")));
        assert!(result.is_ok(), "diff failed: {:?}", result.as_ref().err());
        let files = result.unwrap_or_default();
        assert_eq!(files.len(), 1);
        let text = files.first().cloned().unwrap_or_default();
        assert!(text.contains("diff --git a/b.txt b/b.txt\n"), "{text}");
        assert!(!text.contains("a.txt"), "{text}");

        // A path outside the repository is an error.
        let result = diff(&root, Some(Path::new("../outside.txt")));
        assert!(result.is_err());
        drop(std::fs::remove_dir_all(&root));
    }
}
