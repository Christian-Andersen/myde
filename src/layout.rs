//! Soft-wrapped layout: buffer char offsets to visual rows and back.

use crate::buffer::Buffer;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One visual row: a segment of a buffer line.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Row {
    pub(crate) line: usize,
    /// Index of this segment within the line (0 when not wrapped).
    pub(crate) seg: usize,
    pub(crate) start: usize,
    /// Exclusive char index; the row displays `start..end`.
    pub(crate) end: usize,
}

/// Splits one buffer line into visual rows no wider than `width`.
pub(crate) fn line_rows(buffer: &Buffer, line: usize, width: u16, wrap: bool) -> Vec<Row> {
    let text = buffer.line_text(line);
    let tabstop = buffer.tabstop.max(1);
    let width = width.max(1);
    if !wrap {
        let chars = text.chars().count();
        return vec![Row {
            line,
            seg: 0,
            start: 0,
            end: chars,
        }];
    }

    let mut rows = Vec::new();
    let mut column = 0_u16;
    let mut seg_start = 0_usize;
    let mut chars = 0_usize;
    let mut seg = 0_usize;
    for grapheme in text.graphemes(true) {
        let glyph_width = grapheme_width(grapheme, column, tabstop);
        if column > 0 && column.saturating_add(glyph_width) > width {
            rows.push(Row {
                line,
                seg,
                start: seg_start,
                end: chars,
            });
            seg += 1;
            seg_start = chars;
            column = 0;
        }
        column = column.saturating_add(glyph_width);
        chars += grapheme.chars().count();
    }
    rows.push(Row {
        line,
        seg,
        start: seg_start,
        end: chars,
    });
    rows
}

/// Finds the visual segment containing `index` and its display column.
pub(crate) fn row_of(
    buffer: &Buffer,
    line: usize,
    index: usize,
    width: u16,
    wrap: bool,
) -> (usize, u16) {
    let rows = line_rows(buffer, line, width, wrap);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let rel = index.saturating_sub(start).min(end.saturating_sub(start));
    let text = buffer.line_text(line);
    let tabstop = buffer.tabstop.max(1);
    let mut chosen = rows.last().copied();
    for row in &rows {
        if rel < row.end {
            chosen = Some(*row);
            break;
        }
    }
    let Some(row) = chosen else {
        return (0, 0);
    };
    (
        row.seg,
        column_of(&text, rel, tabstop).saturating_sub(column_of(&text, row.start, tabstop)),
    )
}

/// Total display width of the inlay hints drawn before the cursor: hints on
/// `line` at or after `row_start` (the cursor's visual row's first char) and
/// at or before `char_col` (the cursor's char column within the line). The
/// cursor's screen column shifts by this, or it lands left of the text it
/// belongs to.
pub(crate) fn hint_shift(
    hints: &[crate::lsp::InlayHint],
    line: usize,
    row_start: usize,
    char_col: usize,
) -> u16 {
    let mut width = 0_u16;
    for hint in hints {
        if hint.line == line && hint.col >= row_start && hint.col <= char_col {
            width = width.saturating_add(
                u16::try_from(UnicodeWidthStr::width(hint.label.as_str())).unwrap_or(u16::MAX),
            );
        }
    }
    width
}

/// Scrolls `top` (line, segment) just enough to keep `cursor` visible.
pub(crate) fn ensure_visible(
    buffer: &Buffer,
    width: u16,
    wrap: bool,
    height: u16,
    top: &mut (usize, usize),
    cursor: usize,
) {
    if height == 0 {
        return;
    }
    let cursor_line = buffer.line_of(cursor);
    let (cursor_seg, _) = row_of(buffer, cursor_line, cursor, width, wrap);

    loop {
        let rows = line_rows(buffer, top.0, width, wrap);
        if top.1 < rows.len() {
            break;
        }
        if top.0 + 1 >= buffer.line_count() {
            top.1 = rows.len().saturating_sub(1);
            break;
        }
        top.0 += 1;
        top.1 = 0;
    }

    if cursor_line < top.0 || (cursor_line == top.0 && cursor_seg < top.1) {
        top.0 = cursor_line;
        top.1 = cursor_seg;
        return;
    }

    let mut count = 0_usize;
    for line in top.0..=cursor_line {
        let rows = line_rows(buffer, line, width, wrap);
        let from = if line == top.0 { top.1 } else { 0 };
        let to = if line == cursor_line {
            cursor_seg
        } else {
            rows.len().saturating_sub(1)
        };
        if from <= to {
            count += to - from + 1;
        }
    }

    let height = usize::from(height);
    if count > height {
        for _ in 0..(count - height) {
            advance_one(buffer, width, wrap, top);
        }
    }
}

/// The rows visible starting at `top`.
pub(crate) fn viewport_rows(
    buffer: &Buffer,
    width: u16,
    wrap: bool,
    height: u16,
    top: (usize, usize),
) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut line = top.0;
    let mut skipped = false;
    while rows.len() < usize::from(height) && line < buffer.line_count() {
        for row in line_rows(buffer, line, width, wrap) {
            if !skipped {
                if row.seg < top.1 {
                    continue;
                }
                skipped = true;
            }
            if rows.len() >= usize::from(height) {
                break;
            }
            rows.push(row);
        }
        line += 1;
    }
    rows
}

fn advance_one(buffer: &Buffer, width: u16, wrap: bool, top: &mut (usize, usize)) {
    let rows = line_rows(buffer, top.0, width, wrap);
    if top.1 + 1 < rows.len() {
        top.1 += 1;
    } else if top.0 + 1 < buffer.line_count() {
        top.0 += 1;
        top.1 = 0;
    }
}

/// Char offset within `text` at or just past display column `column`.
pub(crate) fn offset_at_column(text: &str, column: u16, tabstop: u16) -> usize {
    let mut col = 0_u16;
    let mut chars = 0_usize;
    for grapheme in text.graphemes(true) {
        if col >= column {
            break;
        }
        col = col.saturating_add(grapheme_width(grapheme, col, tabstop));
        chars += grapheme.chars().count();
    }
    chars
}

fn column_of(text: &str, chars: usize, tabstop: u16) -> u16 {
    let mut column = 0_u16;
    let mut seen = 0_usize;
    for grapheme in text.graphemes(true) {
        if seen >= chars {
            break;
        }
        column = column.saturating_add(grapheme_width(grapheme, column, tabstop));
        seen += grapheme.chars().count();
    }
    column
}

fn grapheme_width(grapheme: &str, column: u16, tabstop: u16) -> u16 {
    if grapheme == "\t" {
        let stop = tabstop.max(1);
        stop - column % stop
    } else {
        u16::try_from(UnicodeWidthStr::width(grapheme)).unwrap_or(u16::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    fn buffer_with(text: &str) -> Buffer {
        Buffer::from_text("t", text, None, config::language_for(None))
    }

    #[test]
    fn wraps_ascii_lines() {
        let buffer = buffer_with("abcdefghij\n");
        let rows = line_rows(&buffer, 0, 4, true);
        assert_eq!(rows.len(), 3);
        let first = rows.first().map(|row| (row.start, row.end));
        assert_eq!(first, Some((0, 4)));
        let last = rows.last().map(|row| (row.start, row.end));
        assert_eq!(last, Some((8, 10)));
    }

    #[test]
    fn keeps_wide_glyphs_whole() {
        let buffer = buffer_with("a界b\n");
        let rows = line_rows(&buffer, 0, 2, true);
        assert_eq!(rows.len(), 3);
        let first = rows.first().map(|row| (row.start, row.end));
        assert_eq!(first, Some((0, 1)));
        let wide = rows.get(1).map(|row| (row.start, row.end));
        assert_eq!(wide, Some((1, 2)));
        let last = rows.last().map(|row| (row.start, row.end));
        assert_eq!(last, Some((2, 3)));
    }

    #[test]
    fn maps_chars_to_rows_and_back() {
        let buffer = buffer_with("abcdefghij");
        let width = 4;
        assert_eq!(row_of(&buffer, 0, 5, width, true), (1, 1));
        assert_eq!(row_of(&buffer, 0, 9, width, true), (2, 1));
    }

    #[test]
    fn offset_at_column_tracks_display_width() {
        assert_eq!(offset_at_column("ab\tc", 4, 4), 3);
        assert_eq!(offset_at_column("ab\tc", 0, 4), 0);
        assert_eq!(offset_at_column("a界b", 1, 4), 1);
        assert_eq!(offset_at_column("a界b", 2, 4), 2);
    }

    #[test]
    fn hint_shift_counts_hints_before_the_cursor() {
        let hints = vec![
            crate::lsp::InlayHint {
                line: 0,
                col: 2,
                label: ": i32".to_owned(),
            },
            crate::lsp::InlayHint {
                line: 0,
                col: 8,
                label: ": u8".to_owned(),
            },
            crate::lsp::InlayHint {
                line: 1,
                col: 0,
                label: "x".to_owned(),
            },
        ];
        // Before the first hint, between them, and after both.
        assert_eq!(hint_shift(&hints, 0, 0, 1), 0);
        assert_eq!(hint_shift(&hints, 0, 0, 3), 5);
        assert_eq!(hint_shift(&hints, 0, 0, 7), 5);
        assert_eq!(hint_shift(&hints, 0, 0, 9), 9);
        // A hint on an earlier visual row of the line does not shift.
        assert_eq!(hint_shift(&hints, 0, 4, 7), 0);
        // Other lines never shift.
        assert_eq!(hint_shift(&hints, 1, 0, 4), 1);
    }

    #[test]
    fn scrolling_follows_the_cursor() {
        let buffer = buffer_with("0\n1\n2\n3\n4\n5\n");
        let mut top = (0, 0);
        ensure_visible(&buffer, 10, true, 2, &mut top, buffer.line_start(4));
        assert_eq!(top, (3, 0));
    }
}
