//! Text buffers: plain edit/undo data, no viewport state.

use crate::config::{self, Language};
use ropey::Rope;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// One primitive change, stored so it can be inverted.
#[derive(Debug, Clone)]
struct Edit {
    at: usize,
    removed: String,
    inserted: String,
}

/// A group of edits undone together (a vim undo block).
#[derive(Debug)]
struct UndoBlock {
    edits: Vec<Edit>,
    cursor_before: usize,
    cursor_after: usize,
}

/// An open text document.
#[derive(Debug)]
pub(crate) struct Buffer {
    rope: Rope,
    /// Char index of the insertion point. In Normal mode this is the char under
    /// the cursor; in Insert mode it is where text is inserted.
    pub(crate) cursor: usize,
    undo: Vec<UndoBlock>,
    redo: Vec<UndoBlock>,
    open: Option<UndoBlock>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) name: String,
    pub(crate) dirty: bool,
    pub(crate) tabstop: u16,
    pub(crate) language: Language,
    /// Diagnostics published by the language server, in buffer order.
    pub(crate) diagnostics: Vec<crate::lsp::Diagnostic>,
    /// Inlay hints from the language server, sorted by position.
    pub(crate) inlay_hints: Vec<crate::lsp::InlayHint>,
    /// Lines carrying a debug breakpoint (zero-based), kept current across
    /// edits and undo/redo.
    pub(crate) breakpoints: BTreeSet<usize>,
    /// Bumped by every edit, so callers can tell whether a command changed
    /// anything without diffing the rope.
    generation: u64,
}

impl Buffer {
    pub(crate) fn scratch() -> Self {
        Self::from_text("scratch", "", None, config::language_for(None))
    }

    pub(crate) fn from_text(
        name: &str,
        text: &str,
        path: Option<&Path>,
        language: Language,
    ) -> Self {
        Self {
            rope: Rope::from(text),
            cursor: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            open: None,
            path: path.map(Path::to_path_buf),
            name: name.to_owned(),
            dirty: false,
            tabstop: language.tabstop,
            language,
            diagnostics: Vec::new(),
            inlay_hints: Vec::new(),
            breakpoints: BTreeSet::new(),
            generation: 0,
        }
    }

    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let raw = String::from_utf8(bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not valid UTF-8: {error}", path.display()),
            )
        })?;
        let language = config::language_for(Some(path));
        let text = normalize(&raw);
        // Store an absolute path: language servers echo absolute `file://`
        // URIs, and diagnostics must match the buffer's path to land.
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        Ok(Self::from_text(
            &display_name(&absolute),
            &text,
            Some(&absolute),
            language,
        ))
    }

    pub(crate) fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    /// Number of logical lines. A trailing newline terminates the last line
    /// instead of starting an extra empty one, matching vim.
    pub(crate) fn line_count(&self) -> usize {
        let lines = self.rope.len_lines();
        let trailing_newline =
            self.len_chars() > 0 && self.rope.char(self.len_chars().saturating_sub(1)) == '\n';
        lines.saturating_sub(usize::from(trailing_newline))
    }

    pub(crate) fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    /// The size of the file after a save. Vim's default (`'fixeol'` on)
    /// always terminates a non-empty buffer with a newline; an empty
    /// buffer saves as zero bytes.
    pub(crate) fn saved_len_bytes(&self) -> usize {
        self.len_bytes() + usize::from(unterminated_last_line(&self.rope))
    }

    pub(crate) fn line_of(&self, index: usize) -> usize {
        let index = index.min(self.len_chars());
        self.rope
            .char_to_line(index)
            .min(self.line_count().saturating_sub(1))
    }

    pub(crate) fn line_start(&self, line: usize) -> usize {
        self.rope
            .line_to_char(line.min(self.line_count().saturating_sub(1)))
    }

    /// Char index of the newline (or end of buffer) for `line`.
    pub(crate) fn line_end(&self, line: usize) -> usize {
        let line = line.min(self.line_count().saturating_sub(1));
        let start = self.line_start(line);
        let slice = self.rope.line(line);
        let len = slice.len_chars();
        if len > 0 && slice.char(len - 1) == '\n' {
            start + len - 1
        } else {
            start + len
        }
    }

    /// The text of `line` without its trailing newline.
    pub(crate) fn line_text(&self, line: usize) -> String {
        let start = self.line_start(line);
        let end = self.line_end(line);
        let mut text = self.rope.slice(start..end).to_string();
        while text.ends_with('\r') {
            text.pop();
        }
        text
    }

    pub(crate) fn char_at(&self, index: usize) -> Option<char> {
        self.rope.get_char(index)
    }

    /// The whole buffer as text (newlines preserved), for LSP payloads.
    pub(crate) fn text(&self) -> String {
        self.rope.to_string()
    }

    /// Changes monotonically with every edit, including undo and redo.
    #[must_use]
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn slice_text(&self, start: usize, end: usize) -> String {
        let end = end.min(self.len_chars());
        let start = start.min(end);
        self.rope.slice(start..end).to_string()
    }

    pub(crate) fn insert(&mut self, at: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let at = at.min(self.len_chars());
        let after = at.saturating_add(text.chars().count());
        self.record(
            Edit {
                at,
                removed: String::new(),
                inserted: text.to_owned(),
            },
            after,
        );
        self.shift_breakpoints_insert(at, text);
        self.rope.insert(at, text);
        self.dirty = true;
    }

    pub(crate) fn delete(&mut self, start: usize, end: usize) {
        let end = end.min(self.len_chars());
        let start = start.min(end);
        if start == end {
            return;
        }
        let removed = self.rope.slice(start..end).to_string();
        self.record(
            Edit {
                at: start,
                removed,
                inserted: String::new(),
            },
            start,
        );
        self.shift_breakpoints_delete(start, end);
        self.rope.remove(start..end);
        self.dirty = true;
    }

    pub(crate) fn replace(&mut self, start: usize, end: usize, text: &str) {
        let end = end.min(self.len_chars());
        let start = start.min(end);
        let removed = self.rope.slice(start..end).to_string();
        let after = start.saturating_add(text.chars().count());
        self.record(
            Edit {
                at: start,
                removed,
                inserted: text.to_owned(),
            },
            after,
        );
        if start != end {
            self.shift_breakpoints_delete(start, end);
            self.rope.remove(start..end);
        }
        if !text.is_empty() {
            self.shift_breakpoints_insert(start, text);
            self.rope.insert(start, text);
        }
        self.dirty = true;
    }

    /// Keeps breakpoints aligned with an insertion: newlines push the lines
    /// below down by one each. An insertion at a line's very start moves
    /// that line (and its breakpoints) down too; an insertion within a line
    /// leaves the breakpoint on the line it survives in.
    fn shift_breakpoints_insert(&mut self, at: usize, text: &str) {
        let added = text.chars().filter(|&c| c == '\n').count();
        if added == 0 || self.breakpoints.is_empty() {
            return;
        }
        let at = at.min(self.len_chars());
        let line = self.line_of(at);
        let threshold = if at == self.line_start(line) {
            line
        } else {
            line.saturating_add(1)
        };
        let moved: BTreeSet<usize> = self
            .breakpoints
            .iter()
            .map(|&line| {
                if line >= threshold {
                    line.saturating_add(added)
                } else {
                    line
                }
            })
            .collect();
        self.breakpoints = moved;
    }

    /// Keeps breakpoints aligned with a deletion: a line whose whole text
    /// and terminating newline were deleted loses its breakpoints; every
    /// other breakpoint moves up by the newlines deleted above it (deleted
    /// newlines merge lines). An unterminated last line is gone when the
    /// deletion reaches the end of the buffer.
    fn shift_breakpoints_delete(&mut self, start: usize, end: usize) {
        if self.breakpoints.is_empty() || end <= start {
            return;
        }
        let end = end.min(self.len_chars());
        if end <= start {
            return;
        }
        let total = self.line_count();
        let mut next = BTreeSet::new();
        for &line in &self.breakpoints {
            let line_start = self.line_start(line);
            let line_end = self.line_end(line);
            let last = line + 1 == total;
            let terminated = self.char_at(line_end).is_some_and(|c| c == '\n');
            let gone =
                start <= line_start && (end > line_end || (last && !terminated && end >= line_end));
            if gone {
                continue;
            }
            // Every newline above this line that the deletion removed merges
            // two lines into one, shifting everything below up by one.
            let erased = (0..line)
                .filter(|&d| {
                    let newline = self.line_end(d);
                    start <= newline && newline < end
                })
                .count();
            next.insert(line - erased);
        }
        self.breakpoints = next;
    }

    /// Opens one undo block; edits until [`Self::end_group`] undo together.
    pub(crate) fn begin_group(&mut self) {
        if self.open.is_none() {
            self.open = Some(UndoBlock {
                edits: Vec::new(),
                cursor_before: self.cursor,
                cursor_after: self.cursor,
            });
        }
    }

    pub(crate) fn end_group(&mut self) {
        let Some(block) = self.open.take() else {
            return;
        };
        if block.edits.is_empty() {
            return;
        }
        self.redo.clear();
        self.undo.push(block);
    }

    pub(crate) fn undo(&mut self) {
        self.end_group();
        let Some(block) = self.undo.pop() else {
            return;
        };
        for edit in block.edits.iter().rev() {
            if !edit.inserted.is_empty() {
                let end = edit.at.saturating_add(edit.inserted.chars().count());
                let end = end.min(self.len_chars());
                self.shift_breakpoints_delete(edit.at, end);
                self.rope.remove(edit.at..end);
            }
            if !edit.removed.is_empty() {
                self.shift_breakpoints_insert(edit.at, &edit.removed);
                self.rope.insert(edit.at, &edit.removed);
            }
        }
        self.cursor = block.cursor_before.min(self.len_chars());
        self.redo.push(block);
        self.dirty = true;
    }

    pub(crate) fn redo(&mut self) {
        self.end_group();
        let Some(block) = self.redo.pop() else {
            return;
        };
        for edit in &block.edits {
            if !edit.removed.is_empty() {
                let end = edit.at.saturating_add(edit.removed.chars().count());
                let end = end.min(self.len_chars());
                self.shift_breakpoints_delete(edit.at, end);
                self.rope.remove(edit.at..end);
            }
            if !edit.inserted.is_empty() {
                self.shift_breakpoints_insert(edit.at, &edit.inserted);
                self.rope.insert(edit.at, &edit.inserted);
            }
        }
        self.cursor = block.cursor_after.min(self.len_chars());
        self.undo.push(block);
        self.dirty = true;
    }

    pub(crate) fn save(&mut self) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file name (use :w path)",
            ));
        };
        self.save_to(&path)
    }

    pub(crate) fn save_to(&mut self, path: &Path) -> io::Result<()> {
        // Follow symlinks so dotfile managers keep working.
        let target = fs::canonicalize(path).unwrap_or_else(|_error| path.to_path_buf());
        let directory = target.parent().unwrap_or_else(|| Path::new("."));
        let base = target
            .file_name()
            .map_or_else(|| OsString::from("buffer"), OsStr::to_os_string);
        let mut temp_name = OsString::from(".");
        temp_name.push(&base);
        temp_name.push(".myde.tmp");
        let temp = directory.join(temp_name);
        let permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());

        let result = write_atomically(self, &temp, &target, permissions.as_ref());
        if result.is_err() {
            clean_up(&temp);
            return result;
        }

        self.set_path(&target);
        self.dirty = false;
        Ok(())
    }

    /// Re-targets this buffer after a save-as, refreshing language defaults.
    pub(crate) fn set_path(&mut self, path: &Path) {
        self.language = config::language_for(Some(path));
        self.tabstop = self.language.tabstop;
        self.name = display_name(path);
        self.path = Some(path.to_path_buf());
    }

    /// Display width from the start of the line to `index`, expanding tabs.
    pub(crate) fn column_at(&self, index: usize) -> u16 {
        let line = self.line_of(index);
        let start = self.line_start(line);
        let end = index.min(self.line_end(line));
        let text = self.rope.slice(start..end).to_string();
        let mut column = 0_u16;
        for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text.as_str(), true) {
            if grapheme == "\t" {
                let stop = self.tabstop.max(1);
                column = column.saturating_add(stop - column % stop);
            } else {
                let width = u16::try_from(unicode_width::UnicodeWidthStr::width(grapheme))
                    .unwrap_or(u16::MAX);
                column = column.saturating_add(width);
            }
        }
        column
    }

    fn record(&mut self, edit: Edit, cursor_after: usize) {
        self.generation = self.generation.saturating_add(1);
        if let Some(block) = &mut self.open {
            block.edits.push(edit);
            block.cursor_after = cursor_after;
            return;
        }
        self.redo.clear();
        self.undo.push(UndoBlock {
            edits: vec![edit],
            cursor_before: self.cursor,
            cursor_after,
        });
    }
}

fn write_atomically(
    buffer: &Buffer,
    temp: &Path,
    target: &Path,
    permissions: Option<&fs::Permissions>,
) -> io::Result<()> {
    let file = fs::File::create(temp)?;
    let mut writer = io::BufWriter::new(file);
    for chunk in buffer.rope.chunks() {
        writer.write_all(chunk.as_bytes())?;
    }
    if unterminated_last_line(&buffer.rope) {
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    let file = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    if let Some(permissions) = permissions {
        fs::set_permissions(temp, permissions.clone())?;
    }
    fs::rename(temp, target)
}

/// True when saving the rope must append a final newline: every non-empty
/// buffer is terminated, and an empty buffer saves as zero bytes.
fn unterminated_last_line(rope: &Rope) -> bool {
    let chars = rope.len_chars();
    chars > 0 && rope.char(chars - 1) != '\n'
}

fn clean_up(path: &Path) {
    if fs::remove_file(path).is_err() {
        // Nothing useful to do if the temp file never existed.
    }
}

fn normalize(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "")
    } else {
        text.to_owned()
    }
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_normalizes_the_path_to_absolute() {
        // The file need not exist: a NotFound read is an empty buffer, and
        // the path is still recorded. Language servers echo absolute URIs,
        // so a relative path would never match their diagnostics.
        let buffer = Buffer::open(Path::new("nonexistent-myde-test.txt")).ok();
        let path = buffer.and_then(|buffer| buffer.path);
        assert!(path.is_some_and(|path| path.is_absolute()));
    }

    #[test]
    fn edits_undo_and_redo_as_blocks() {
        let mut buffer = Buffer::scratch();
        buffer.begin_group();
        buffer.insert(0, "hello");
        buffer.insert(5, " world");
        buffer.end_group();
        assert_eq!(buffer.line_text(0), "hello world");
        buffer.undo();
        assert_eq!(buffer.line_text(0), "");
        buffer.redo();
        assert_eq!(buffer.line_text(0), "hello world");
    }

    #[test]
    fn delete_joins_lines_when_newline_is_removed() {
        let mut buffer = Buffer::from_text("x", "a\nb\n", None, config::language_for(None));
        let newline = buffer.line_end(0);
        buffer.delete(newline, newline + 1);
        assert_eq!(buffer.line_text(0), "ab");
        assert_eq!(buffer.line_count(), 1);
    }

    #[test]
    fn trailing_newline_terminates_the_last_line() {
        let buffer = Buffer::from_text("x", "a\nb\n", None, config::language_for(None));
        assert_eq!(buffer.line_count(), 2);
        assert_eq!(buffer.line_text(0), "a");
        assert_eq!(buffer.line_text(1), "b");
        assert_eq!(buffer.line_end(1), 3);
    }

    #[test]
    fn saves_terminate_a_nonempty_buffer_with_a_newline() {
        let buffer = Buffer::from_text("x", "abc", None, config::language_for(None));
        assert_eq!(buffer.saved_len_bytes(), 4);
        let buffer = Buffer::from_text("x", "abc\n", None, config::language_for(None));
        assert_eq!(buffer.saved_len_bytes(), 4);
        let buffer = Buffer::from_text("x", "", None, config::language_for(None));
        assert_eq!(buffer.saved_len_bytes(), 0);
    }

    #[test]
    fn columns_expand_tabs() {
        let mut buffer = Buffer::from_text("x", "\tx", None, config::language_for(None));
        buffer.tabstop = 4;
        assert_eq!(buffer.column_at(1), 4);
    }

    #[test]
    fn breakpoints_shift_with_inserted_lines() {
        let mut buffer =
            Buffer::from_text("b", "aaa\nbbb\nccc\n", None, config::language_for(None));
        buffer.breakpoints.insert(2);
        // Insert a line at the very top: everything moves down.
        buffer.insert(0, "new\n");
        assert_eq!(buffer.line_text(3), "ccc");
        assert!(buffer.breakpoints.contains(&3));
        // Insert within a line: breakpoints on that line stay.
        buffer.insert(0, "x");
        assert!(buffer.breakpoints.contains(&3));
    }

    #[test]
    fn breakpoints_die_with_deleted_lines_and_shift_others() {
        let mut buffer = Buffer::from_text(
            "b",
            "aaa\nbbb\nccc\nddd\n",
            None,
            config::language_for(None),
        );
        buffer.breakpoints.insert(1);
        buffer.breakpoints.insert(3);
        // Delete the "bbb" line (text + newline): its breakpoints die and
        // "ddd" moves up.
        buffer.delete(4, 8);
        assert_eq!(buffer.line_text(1), "ccc");
        assert_eq!(buffer.line_text(2), "ddd");
        assert!(!buffer.breakpoints.contains(&1));
        assert!(buffer.breakpoints.contains(&2));
    }

    #[test]
    fn breakpoints_on_an_unterminated_last_line_die_when_deleted() {
        let mut buffer = Buffer::from_text("b", "aaa\nbbb", None, config::language_for(None));
        buffer.breakpoints.insert(1);
        buffer.delete(4, 7);
        assert_eq!(buffer.line_count(), 1);
        assert!(buffer.breakpoints.is_empty());
    }

    #[test]
    fn partial_line_deletes_keep_breakpoints() {
        let mut buffer = Buffer::from_text("b", "hello world\n", None, config::language_for(None));
        buffer.breakpoints.insert(0);
        buffer.delete(0, 5);
        assert_eq!(buffer.line_text(0), " world");
        assert!(buffer.breakpoints.contains(&0));
    }

    #[test]
    fn breakpoints_follow_replace() {
        let mut buffer =
            Buffer::from_text("b", "aaa\nbbb\nccc\n", None, config::language_for(None));
        buffer.breakpoints.insert(2);
        buffer.replace(4, 8, "BBB\nXX\n");
        assert_eq!(buffer.line_count(), 4);
        assert_eq!(buffer.line_text(3), "ccc");
        assert!(buffer.breakpoints.contains(&3));
    }

    #[test]
    fn breakpoints_survive_undo_and_redo() {
        let mut buffer = Buffer::from_text("b", "aaa\nbbb\n", None, config::language_for(None));
        buffer.breakpoints.insert(1);
        buffer.insert(0, "top\n");
        assert!(buffer.breakpoints.contains(&2));
        buffer.undo();
        assert!(buffer.breakpoints.contains(&1));
        assert_eq!(buffer.line_text(1), "bbb");
        buffer.redo();
        assert!(buffer.breakpoints.contains(&2));
        assert_eq!(buffer.line_text(2), "bbb");
    }
}
