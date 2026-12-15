//! Read-only git integration via gix: a porcelain-style status listing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gix::bstr::BStr;

/// One status entry: the rendered `XY path` line and the file it names.
#[derive(Clone, Debug)]
pub(crate) struct GitEntry {
    /// Absolute path of the file, for jumping.
    pub(crate) path: PathBuf,
    /// The rendered line: two state characters and the repo-relative path,
    /// in `git status --porcelain` form.
    pub(crate) line: String,
}

/// The porcelain status of the repository containing `root`: one entry per
/// changed path, sorted by path. The first character is the index (staged)
/// state, the second the worktree state; `'?'` marks untracked files.
/// `Err` carries a user-ready message.
pub(crate) fn status(root: &Path) -> Result<Vec<GitEntry>, String> {
    let repo = gix::discover(root).map_err(|error| format!("git: {error}"))?;
    let Some(workdir) = repo.workdir() else {
        return Err("git: a bare repository has no worktree".to_owned());
    };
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
    let mut entries = Vec::new();
    for (path, [index, worktree]) in states {
        let shown = path.strip_prefix(workdir).unwrap_or(&path);
        entries.push(GitEntry {
            line: format!("{index}{worktree} {}", shown.display()),
            path,
        });
    }
    Ok(entries)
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

    #[test]
    fn status_lists_index_and_worktree_changes() {
        let root = std::env::temp_dir().join(format!("myde-git-test-{}", std::process::id()));
        // The directory may not exist yet; the cleanup error is fine.
        drop(std::fs::remove_dir_all(&root));
        assert!(std::fs::create_dir_all(&root).is_ok());
        git(&root, &["init", "-q"]);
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
}
