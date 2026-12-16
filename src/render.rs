//! Turns the editor state into a frame. Painter's order: panes, then the
//! minibuffer, then overlays.

use crate::app::{Editor, Selection};
use crate::buffer::Buffer;
use crate::command::Command;
use crate::config::Theme;
use crate::layout::{self, Row};
use crate::prompt::{Kind, Prompt};
use crate::screen::{Attrs, Grapheme, Position, Rect, Screen, Size};
use crate::vim::Mode;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Builds one complete frame.
pub(crate) fn render(ed: &Editor, size: Size) -> Screen {
    let theme = ed.config.theme;
    let mut screen = Screen::new(size);
    screen.clear(theme.bg);
    if size.width < 4 || size.height < 3 {
        screen.draw_str(0, 0, size.width, "window too small", theme.error);
        return screen;
    }

    let mut rects = Vec::new();
    if let Some(root) = &ed.root {
        root.rects(ed.content_rect(), &mut rects);
    }
    let mut active_rect = None;
    let mut cursor = None;
    for (id, rect) in rects {
        if rect.width <= 1 || rect.height == 0 {
            continue;
        }
        let position = render_pane(ed, id, rect, &mut screen);
        if id == ed.active {
            active_rect = Some(rect);
            cursor = position;
        }
    }
    draw_completion(ed, active_rect, cursor, &mut screen);
    draw_symbols(ed, &mut screen);
    draw_minibuffer(ed, &mut screen);
    screen
}

/// Draws the symbol picker: a bottom list of the buffer's symbols, the
/// selected row highlighted, details right-aligned. The filter query is
/// echoed in the minibuffer by `draw_minibuffer`.
fn draw_symbols(ed: &Editor, screen: &mut Screen) {
    let Some(picker) = ed.symbol_picker.as_ref() else {
        return;
    };
    let theme = ed.config.theme;
    let matches = picker.filtered();
    if matches.is_empty() {
        return;
    }
    let size = screen.size();
    let available = size.height.saturating_sub(2).min(8);
    if available == 0 {
        return;
    }
    let count = u16::try_from(matches.len())
        .unwrap_or(u16::MAX)
        .min(available);
    let top = size.height.saturating_sub(1).saturating_sub(count);
    let selected = picker.selected.min(matches.len().saturating_sub(1));
    let first = selected.saturating_sub(usize::from(count).saturating_sub(1));

    for (offset, &index) in matches
        .iter()
        .skip(first)
        .take(usize::from(count))
        .enumerate()
    {
        let Some(symbol) = picker.symbols.get(index) else {
            continue;
        };
        let y = top.saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        let is_selected = first + offset == selected;
        let style = if is_selected {
            theme.popup_selected
        } else {
            theme.popup
        };
        screen.fill(Rect::new(0, y, size.width, 1), style);
        let hint_style = if is_selected {
            crate::screen::Style {
                fg: theme.hint.fg,
                bg: theme.popup_selected.bg,
                attrs: theme.hint.attrs,
            }
        } else {
            theme.hint
        };
        let text = format!(" {}", symbol.name);
        let x = screen.draw_str(0, y, size.width, &text, style);
        if let Some(detail) = symbol.detail.as_deref() {
            let detail_w = u16::try_from(UnicodeWidthStr::width(detail)).unwrap_or(u16::MAX);
            let detail_x = size.width.saturating_sub(detail_w.saturating_add(1));
            if x < detail_x {
                screen.draw_str(detail_x, y, size.width, detail, hint_style);
            }
        }
    }
}

/// Maximum rows the completion popup shows before scrolling.
const COMPLETION_MAX_ROWS: usize = 10;

/// Draws the completion popup below the cursor (above it when there is no
/// room below). `rect`/`cursor` come from the active pane; the popup only
/// shows when the active pane is the buffer the completion belongs to.
fn draw_completion(ed: &Editor, rect: Option<Rect>, cursor: Option<Position>, screen: &mut Screen) {
    let Some(completion) = ed.completion.as_ref() else {
        return;
    };
    let Some((rect, cursor)) = rect.zip(cursor) else {
        return;
    };
    let Some(leaf) = ed.root.as_ref().and_then(|root| root.find(ed.active)) else {
        return;
    };
    if leaf.terminal.is_some() || leaf.buffer != completion.buffer_idx {
        return;
    }
    let items = &completion.items;
    if items.is_empty() {
        return;
    }

    let theme = ed.config.theme;
    let visible = items.len().min(COMPLETION_MAX_ROWS);
    let start = completion.selected.min(items.len().saturating_sub(visible));

    // Width: one space of padding per side, a kind column when any item has
    // a kind, the widest label, and the widest detail when any has one.
    let kind_col = usize::from(items.iter().any(|item| item.kind.is_some()));
    let label_width = items
        .iter()
        .map(|item| UnicodeWidthStr::width(item.label.as_str()))
        .max()
        .unwrap_or(0);
    let detail_width = items
        .iter()
        .filter_map(|item| item.detail.as_deref())
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0);
    let wanted = label_width
        .saturating_add(2)
        .saturating_add(3 * kind_col)
        .saturating_add(usize::from(detail_width > 0).saturating_mul(detail_width + 2));
    let width = u16::try_from(wanted).unwrap_or(u16::MAX).min(rect.width);
    if width < 4 {
        return;
    }
    let height = u16::try_from(visible).unwrap_or(u16::MAX);

    // Below the cursor when it fits above the status line, otherwise above
    // the cursor; never above the pane's top edge.
    let status_height = u16::from(rect.height >= 2);
    let content_bottom = rect.bottom().saturating_sub(status_height);
    let mut y = cursor.y.saturating_add(1);
    if y.saturating_add(height) > content_bottom {
        y = cursor.y.saturating_sub(height);
    }
    let y = y.max(rect.y);
    let x = cursor.x.min(rect.right().saturating_sub(width));

    for (offset, item) in items.iter().skip(start).take(visible).enumerate() {
        let row_y = y.saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        let is_selected = start + offset == completion.selected;
        let style = if is_selected {
            theme.popup_selected
        } else {
            theme.popup
        };
        screen.fill(Rect::new(x, row_y, width, 1), style);
        let hint_style = if is_selected {
            crate::screen::Style {
                fg: theme.hint.fg,
                bg: theme.popup_selected.bg,
                attrs: theme.hint.attrs,
            }
        } else {
            theme.hint
        };
        let mut text_x = x.saturating_add(1);
        if let Some(kind) = item.kind {
            screen.draw_str(text_x, row_y, x + width, kind_abbrev(kind), hint_style);
            text_x = text_x.saturating_add(3);
        }
        let after = screen.draw_str(text_x, row_y, x + width, &item.label, style);
        if let Some(detail) = item.detail.as_deref() {
            let detail_w = u16::try_from(UnicodeWidthStr::width(detail)).unwrap_or(u16::MAX);
            let detail_x = (x + width).saturating_sub(detail_w.saturating_add(1));
            if after < detail_x {
                screen.draw_str(detail_x, row_y, x + width, detail, hint_style);
            }
        }
    }
}

/// Two-letter abbreviation for an LSP `CompletionItemKind`.
const fn kind_abbrev(kind: u8) -> &'static str {
    match kind {
        1 => "tx",
        2 => "mt",
        3 => "fn",
        4 => "ct",
        5 => "fd",
        6 => "va",
        7 => "cl",
        8 => "if",
        9 => "md",
        10 => "pr",
        11 => "un",
        12 => "vl",
        13 => "en",
        14 => "kw",
        15 => "sn",
        16 => "co",
        17 => "fi",
        18 => "rf",
        19 => "fo",
        20 => "em",
        21 => "cn",
        22 => "st",
        23 => "ev",
        24 => "op",
        25 => "tp",
        _ => "??",
    }
}

/// Renders one pane and returns the cursor cell when the pane is the active
/// buffer pane; the completion popup anchors to that cell.
#[allow(
    clippy::too_many_lines,
    reason = "terminal and buffer rendering share this function"
)]
fn render_pane(ed: &Editor, id: u64, rect: Rect, screen: &mut Screen) -> Option<Position> {
    let theme = ed.config.theme;
    let active = id == ed.active;
    let leaf = ed.root.as_ref().and_then(|root| root.find(id)).copied()?;

    // Terminal pane: render the terminal grid.
    if let Some(term_idx) = leaf.terminal {
        let Some(terminal) = ed.terminals.get(term_idx) else {
            screen.fill(rect, theme.error);
            return None;
        };

        let status_height = u16::from(rect.height >= 2);
        let content_height = rect.height.saturating_sub(status_height);

        // Render the terminal viewport.
        let viewport = terminal.viewport(usize::from(content_height));
        for (row_idx, row) in viewport.iter().enumerate() {
            let y = rect
                .y
                .saturating_add(u16::try_from(row_idx).unwrap_or(u16::MAX));
            for (col_idx, cell) in row.iter().enumerate().take(usize::from(rect.width)) {
                let x = rect
                    .x
                    .saturating_add(u16::try_from(col_idx).unwrap_or(u16::MAX));
                screen.put(x, y, cell.grapheme.clone(), cell.style);
            }
        }

        // Draw the cursor if the terminal is at the bottom and cursor is visible.
        if active && terminal.at_bottom() && terminal.cursor_visible() {
            let (cx, cy) = terminal.cursor();
            if cy < content_height {
                let x = rect.x.saturating_add(cx);
                let y = rect.y.saturating_add(cy);
                screen.set_cursor(Some(Position { x, y }));
            }
        }

        // Status line: title/cwd on the left, editing mode on the right (the
        // mode is what tells you TERMINAL vs NORMAL-scrollback at a glance).
        if status_height > 0 {
            let y = rect.y.saturating_add(content_height);
            let pty = ed.ptys.get(term_idx);
            let exited = pty.is_some_and(crate::pty::PtyChild::is_exited);
            let status = if exited {
                pty.and_then(crate::pty::PtyChild::exit_status)
                    .map_or_else(|| "[exited]".to_owned(), |code| format!("[exited {code}]"))
            } else {
                terminal
                    .title()
                    .or_else(|| terminal.cwd())
                    .unwrap_or("terminal")
                    .to_owned()
            };
            let style = if active {
                theme.status_active
            } else {
                theme.status
            };
            screen.fill(Rect::new(rect.x, y, rect.width, 1), style);
            screen.draw_str(rect.x, y, rect.right(), &format!(" {status} "), style);
            if active {
                let mode = format!(" {} ", ed.mode.label());
                let width =
                    u16::try_from(UnicodeWidthStr::width(mode.as_str())).unwrap_or(u16::MAX);
                let x = rect.right().saturating_sub(width).max(rect.x);
                screen.draw_str(x, y, rect.right(), &mode, mode_style(ed.mode, &theme));
            }
        }
        return None;
    }

    let Some(buffer) = ed.buffers.get(leaf.buffer) else {
        screen.fill(rect, theme.error);
        return None;
    };

    let status_height = u16::from(rect.height >= 2);
    let content_height = rect.height.saturating_sub(status_height);
    let gutter = ed.gutter_width(rect, buffer);
    let marker_col = u16::from(!buffer.breakpoints.is_empty());
    let text_x = rect.x.saturating_add(gutter);
    let text_width = ed.text_width(rect, buffer);
    let cursor_line = buffer.line_of(buffer.cursor);
    let selection = ed.selection();
    let digits = buffer.line_count().max(1).to_string().len();

    let rows = if content_height == 0 {
        Vec::new()
    } else {
        layout::viewport_rows(
            buffer,
            text_width,
            ed.config.options.wrap,
            content_height,
            (leaf.top_line, leaf.top_seg),
        )
    };

    for (index, row) in rows.iter().enumerate() {
        let y = rect
            .y
            .saturating_add(u16::try_from(index).unwrap_or(u16::MAX));
        if active && row.line == cursor_line {
            screen.fill(Rect::new(rect.x, y, rect.width, 1), theme.current_line);
        }
        if gutter > 0 && row.seg == 0 {
            if marker_col > 0 {
                screen.draw_str(rect.x, y, rect.x.saturating_add(1), "●", theme.breakpoint);
            }
            if ed.config.options.number {
                let label = format!("{:>width$}", row.line + 1, width = digits);
                let style = if active && row.line == cursor_line {
                    theme.gutter_active
                } else {
                    theme.gutter
                };
                screen.draw_str(rect.x.saturating_add(marker_col), y, text_x, &label, style);
            }
        }
        let diags: Vec<&crate::lsp::Diagnostic> = buffer
            .diagnostics
            .iter()
            .filter(|d| d.line == row.line)
            .collect();
        let end_x = draw_row(
            screen,
            buffer,
            *row,
            Rect::new(text_x, y, text_width, 1),
            &theme,
            selection,
            &diags,
        );
        // End-of-line virtual text: the most severe diagnostic's message on
        // the line, on the last visual segment only, never mid-line.
        let last_seg = rows.get(index + 1).is_none_or(|next| next.line != row.line);
        if last_seg && let Some(diag) = diags.iter().min_by_key(|d| d.severity) {
            let message: String = diag
                .message
                .chars()
                .take_while(|c| *c != '\n' && *c != '\r')
                .collect();
            screen.draw_str(
                end_x,
                y,
                rect.right(),
                &format!(" {message}"),
                diag_style(diag.severity, &theme),
            );
        }
    }

    if status_height == 1 {
        draw_status(ed, buffer, rect, active, screen);
    }

    if !active {
        return None;
    }
    let (cursor_seg, column) = layout::row_of(
        buffer,
        cursor_line,
        buffer.cursor,
        text_width,
        ed.config.options.wrap,
    );
    let index = rows
        .iter()
        .position(|row| row.line == cursor_line && row.seg == cursor_seg)?;
    let y = rect
        .y
        .saturating_add(u16::try_from(index).unwrap_or(u16::MAX));
    // Inlay hints drawn before the cursor push it right, or it lands on the
    // wrong character.
    let row_start = rows.get(index).map_or(0, |row| row.start);
    let char_col = buffer.cursor.saturating_sub(buffer.line_start(cursor_line));
    let shift = layout::hint_shift(&buffer.inlay_hints, cursor_line, row_start, char_col);
    let x = text_x.saturating_add(
        column
            .saturating_add(shift)
            .min(text_width.saturating_sub(1)),
    );
    screen.set_cursor(Some(Position { x, y }));
    Some(Position { x, y })
}

/// Draws one visual row and returns the x position after its last cell.
/// `diags` are the diagnostics on the row's buffer line, in position order.
fn draw_row(
    screen: &mut Screen,
    buffer: &Buffer,
    row: Row,
    rect: Rect,
    theme: &Theme,
    selection: Option<Selection>,
    diags: &[&crate::lsp::Diagnostic],
) -> u16 {
    let text = buffer.line_text(row.line);
    let line_start = buffer.line_start(row.line);
    let tabstop = buffer.tabstop.max(1);
    // Hints before the row's first char belong to an earlier segment; ones
    // past the row's end belong to a later one.
    let hints: Vec<&crate::lsp::InlayHint> = buffer
        .inlay_hints
        .iter()
        .filter(|h| h.line == row.line)
        .filter(|h| h.col >= row.start)
        .collect();
    let linewise = selection.is_some_and(|selection| {
        selection.linewise && selection.start <= line_start && line_start < selection.end
    });
    if linewise {
        screen.fill(rect, theme.selection);
    }

    let mut column = 0_u16;
    let mut chars = 0_usize;
    let mut x = rect.x;
    let max_x = rect.right();
    let mut hi = 0_usize;
    for grapheme in text.graphemes(true) {
        if chars >= row.end || x >= max_x {
            break;
        }
        let count = grapheme.chars().count();
        if chars < row.start {
            chars += count;
            continue;
        }
        let index = line_start.saturating_add(chars);
        let selected = linewise
            || selection.is_some_and(|selection| index >= selection.start && index < selection.end);
        // Inlay hints draw before the char they attach to. A hint sitting on
        // this row's first char was drawn by the previous segment, at the
        // wrap boundary.
        while let Some(hint) = hints.get(hi) {
            if hint.col > chars {
                break;
            }
            hi += 1;
            if hint.col == row.start && row.seg > 0 {
                continue;
            }
            x = screen.draw_str(x, rect.y, max_x, &hint.label, hint_style(selected, theme));
        }
        let width = if grapheme == "\t" {
            tabstop - column % tabstop
        } else {
            u16::try_from(UnicodeWidthStr::width(grapheme)).unwrap_or(u16::MAX)
        };
        let mut style = if selected { theme.selection } else { theme.fg };
        // Underline diagnostics in their severity colour, keeping the row's
        // background so current-line and selection highlights stay intact.
        // `chars` is the char column within the line, matching the ranges.
        if let Some(diag) = diags
            .iter()
            .find(|d| chars >= d.col && chars < d.end_col.max(d.col + 1))
        {
            let diag = diag_style(diag.severity, theme);
            style.fg = diag.fg;
            style.attrs = style.attrs.with(Attrs::UNDERLINE);
        }
        if grapheme == "\t" {
            let stop = x.saturating_add(width).min(max_x);
            while x < stop {
                screen.put(x, rect.y, Grapheme::Blank, style);
                x = x.saturating_add(1);
            }
        } else {
            x = screen.draw_str(x, rect.y, max_x, grapheme, style);
        }
        column = column.saturating_add(width);
        chars += count;
    }
    // A hint at the row's end attaches after its last char; hints past the
    // end belong to a later segment.
    while let Some(hint) = hints.get(hi) {
        if hint.col != row.end {
            break;
        }
        hi += 1;
        x = screen.draw_str(x, rect.y, max_x, &hint.label, hint_style(linewise, theme));
    }
    x
}

/// The style for inlay hint text: the hint colour over the row's background,
/// so current-line and selection highlights stay intact — the same rule
/// diagnostic underlines follow.
const fn hint_style(selected: bool, theme: &Theme) -> crate::screen::Style {
    let base = if selected { theme.selection } else { theme.fg };
    crate::screen::Style {
        fg: theme.hint.fg,
        bg: base.bg,
        attrs: theme.hint.attrs,
    }
}

/// The theme style for a diagnostic severity.
const fn diag_style(severity: u8, theme: &Theme) -> crate::screen::Style {
    match severity {
        crate::lsp::severity::ERROR => theme.diag_error,
        crate::lsp::severity::WARNING => theme.diag_warn,
        crate::lsp::severity::HINT => theme.diag_hint,
        // INFO, and anything outside the spec's range, renders as info.
        _ => theme.diag_info,
    }
}

fn draw_status(ed: &Editor, buffer: &Buffer, rect: Rect, active: bool, screen: &mut Screen) {
    let theme = ed.config.theme;
    let y = rect.bottom().saturating_sub(1);
    let style = if active {
        theme.status_active
    } else {
        theme.status
    };
    screen.fill(Rect::new(rect.x, y, rect.width, 1), style);

    let mut left = String::from(" ");
    left.push_str(&buffer.name);
    if buffer.dirty {
        left.push_str(" [+]");
    }
    screen.draw_str(rect.x, y, rect.right(), &left, style);

    let line = buffer.line_of(buffer.cursor);
    let column = buffer.column_at(buffer.cursor);
    let (right, right_style) = if active {
        (
            format!("{}  {}:{} ", ed.mode.label(), line + 1, column + 1),
            mode_style(ed.mode, &theme),
        )
    } else {
        (
            format!("{}  {}:{} ", buffer.language.name, line + 1, column + 1),
            style,
        )
    };
    let width = u16::try_from(UnicodeWidthStr::width(right.as_str())).unwrap_or(u16::MAX);
    let x = rect.right().saturating_sub(width).max(rect.x);
    screen.draw_str(x, y, rect.right(), &right, right_style);
}

const fn mode_style(mode: Mode, theme: &Theme) -> crate::screen::Style {
    match mode {
        Mode::Normal => theme.normal_mode,
        Mode::Insert | Mode::Replace => theme.insert_mode,
        Mode::VisualChar | Mode::VisualLine => theme.visual_mode,
        Mode::Operator(_) => theme.operator_mode,
        Mode::Terminal => theme.terminal_mode,
    }
}

fn draw_minibuffer(ed: &Editor, screen: &mut Screen) {
    let theme = ed.config.theme;
    let size = screen.size();
    let y = size.height.saturating_sub(1);
    let style = match &ed.message {
        Some((_text, true)) => theme.error,
        Some((_text, false)) => theme.message,
        None => theme.message,
    };
    screen.fill(Rect::new(0, y, size.width, 1), style);

    if let Some(prompt) = &ed.prompt {
        draw_prompt(ed, prompt, screen, y, style);
    } else if let Some(picker) = &ed.symbol_picker {
        // The symbol picker echoes its filter query on the minibuffer line.
        let prefix = "symbols> ";
        let x = screen.draw_str(0, y, size.width, prefix, style);
        screen.draw_str(x, y, size.width, &picker.query, style);
        let query_width = UnicodeWidthStr::width(picker.query.as_str());
        let cursor_x = u16::try_from(prefix.len() + query_width).unwrap_or(u16::MAX);
        screen.set_cursor(Some(Position {
            x: cursor_x.min(size.width.saturating_sub(1)),
            y,
        }));
    } else if let Some((text, _error)) = &ed.message {
        screen.draw_str(1, y, size.width, text, style);
    }
}

fn draw_prompt(
    ed: &Editor,
    prompt: &Prompt,
    screen: &mut Screen,
    y: u16,
    style: crate::screen::Style,
) {
    let size = screen.size();
    let prefix = prompt.prefix();
    let x = screen.draw_str(0, y, size.width, prefix, style);
    screen.draw_str(x, y, size.width, &prompt.text, style);

    let before: String = prompt.text.chars().take(prompt.cursor).collect();
    let prefix_width = u16::try_from(UnicodeWidthStr::width(prefix)).unwrap_or(0);
    let text_width = u16::try_from(UnicodeWidthStr::width(before.as_str())).unwrap_or(0);
    let cursor = prefix_width.saturating_add(text_width);
    screen.set_cursor(Some(Position {
        x: cursor.min(size.width.saturating_sub(1)),
        y,
    }));

    if prompt.kind == Kind::Palette {
        draw_palette(ed, prompt, screen);
    }
}

fn draw_palette(ed: &Editor, prompt: &Prompt, screen: &mut Screen) {
    let theme = ed.config.theme;
    let matches = prompt.matches();
    if matches.is_empty() {
        return;
    }
    let size = screen.size();
    let available = size.height.saturating_sub(2).min(8);
    if available == 0 {
        return;
    }
    let count = u16::try_from(matches.len())
        .unwrap_or(u16::MAX)
        .min(available);
    let top = size.height.saturating_sub(1).saturating_sub(count);
    let selected = prompt.selected.min(matches.len().saturating_sub(1));
    let first = selected.saturating_sub(usize::from(count).saturating_sub(1));

    for (offset, name) in matches
        .iter()
        .skip(first)
        .take(usize::from(count))
        .enumerate()
    {
        let y = top.saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        let is_selected = first + offset == selected;
        let style = if is_selected {
            screen.fill(Rect::new(0, y, size.width, 1), theme.popup_selected);
            theme.popup_selected
        } else {
            theme.popup
        };
        let hint_style = if is_selected {
            crate::screen::Style {
                fg: theme.hint.fg,
                bg: theme.popup_selected.bg,
                attrs: theme.hint.attrs,
            }
        } else {
            theme.hint
        };
        let hint = Command::from_name(name).map_or("", |command| command.description());
        let text = format!(" {name}  ");
        let x = screen.draw_str(0, y, size.width, &text, style);
        screen.draw_str(x, y, size.width, hint, hint_style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::InlayHint;

    fn buffer_with(text: &str) -> Buffer {
        Buffer::from_text("t", text, None, crate::config::language_for(None))
    }

    fn text_at(screen: &Screen, x: u16, y: u16) -> String {
        match screen.cell(x, y).map(|cell| &cell.grapheme) {
            Some(Grapheme::Text(text)) => text.to_string(),
            Some(Grapheme::Blank | Grapheme::Tail) | None => String::new(),
        }
    }

    #[test]
    fn draws_hints_inline_before_their_char() {
        let mut buffer = buffer_with("let x = 1;");
        buffer.inlay_hints.push(InlayHint {
            line: 0,
            col: 5,
            label: ": i32".to_owned(),
        });
        let mut screen = Screen::new(Size {
            width: 40,
            height: 1,
        });
        let row = Row {
            line: 0,
            seg: 0,
            start: 0,
            end: 10,
        };
        let end_x = draw_row(
            &mut screen,
            &buffer,
            row,
            Rect::new(0, 0, 40, 1),
            &Theme::DARK,
            None,
            &[],
        );
        // "let x" then the hint, then " = 1;" pushed right by its width.
        // (Spaces render as blanks, so they assert nothing here.)
        assert_eq!(text_at(&screen, 4, 0), "x");
        assert_eq!(text_at(&screen, 5, 0), ":");
        assert_eq!(text_at(&screen, 9, 0), "2");
        assert_eq!(text_at(&screen, 11, 0), "=");
        assert_eq!(text_at(&screen, 13, 0), "1");
        assert_eq!(text_at(&screen, 14, 0), ";");
        assert_eq!(end_x, 15);
    }

    #[test]
    fn wrap_boundary_hint_draws_once() {
        let mut buffer = buffer_with("abcdefghij");
        buffer.inlay_hints.push(InlayHint {
            line: 0,
            col: 5,
            label: "X".to_owned(),
        });
        // Rows [0,5) and [5,10) at width 5; the hint sits on the boundary.
        let first = Row {
            line: 0,
            seg: 0,
            start: 0,
            end: 5,
        };
        let second = Row {
            line: 0,
            seg: 1,
            start: 5,
            end: 10,
        };
        let mut screen = Screen::new(Size {
            width: 10,
            height: 2,
        });
        // The first segment draws it after its last char.
        let end_x = draw_row(
            &mut screen,
            &buffer,
            first,
            Rect::new(0, 0, 10, 1),
            &Theme::DARK,
            None,
            &[],
        );
        assert_eq!(text_at(&screen, 4, 0), "e");
        assert_eq!(text_at(&screen, 5, 0), "X");
        assert_eq!(end_x, 6);
        // The second segment must not draw it again.
        let end_x = draw_row(
            &mut screen,
            &buffer,
            second,
            Rect::new(0, 1, 10, 1),
            &Theme::DARK,
            None,
            &[],
        );
        assert_eq!(text_at(&screen, 0, 1), "f");
        assert_eq!(text_at(&screen, 5, 1), "");
        assert_eq!(end_x, 5);
    }
}
