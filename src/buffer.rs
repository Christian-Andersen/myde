//! Text buffers: plain edit/undo data, no viewport state.

use crate::config::{self, Language};
use ropey::Rope;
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
        Ok(Self::from_text(
            &display_name(path),
            &text,
            Some(path),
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
            self.rope.remove(start..end);
        }
        if !text.is_empty() {
            self.rope.insert(start, text);
        }
        self.dirty = true;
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
                self.rope.remove(edit.at..end.min(self.len_chars()));
            }
            if !edit.removed.is_empty() {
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
                self.rope.remove(edit.at..end.min(self.len_chars()));
            }
            if !edit.inserted.is_empty() {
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
}
