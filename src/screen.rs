//! The cell grid the editor renders into.
//!
//! The core never emits ANSI. It produces a [`Screen`] and backends decide what
//! to do with it. The TUI backend diffs two screens so redraws only touch cells
//! that actually changed, which keeps large panes cheap.

use compact_str::CompactString;
use std::io::{self, Write};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A terminal colour, kept small so cells stay cheap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Color {
    /// Terminal default.
    #[default]
    Default,
    /// One of the 256 indexed colours.
    Indexed(u8),
    /// 24-bit colour; backends may approximate.
    Rgb(u8, u8, u8),
}

/// Text attributes, packed into a byte so [`Style`] is `Copy`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Attrs(u8);

impl Attrs {
    pub(crate) const BOLD: Self = Self(1 << 0);
    pub(crate) const DIM: Self = Self(1 << 1);
    pub(crate) const ITALIC: Self = Self(1 << 2);
    pub(crate) const UNDERLINE: Self = Self(1 << 3);
    pub(crate) const REVERSE: Self = Self(1 << 4);

    #[must_use]
    pub(crate) const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The attributes with `other` cleared.
    #[must_use]
    pub(crate) const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// Foreground, background and attributes for one cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Style {
    pub(crate) fg: Color,
    pub(crate) bg: Color,
    pub(crate) attrs: Attrs,
}

impl Style {
    pub(crate) const fn new(fg: Color, bg: Color) -> Self {
        Self {
            fg,
            bg,
            attrs: Attrs(0),
        }
    }

    #[must_use]
    pub(crate) const fn bold(self) -> Self {
        Self {
            attrs: self.attrs.with(Attrs::BOLD),
            ..self
        }
    }

    #[must_use]
    pub(crate) const fn dim(self) -> Self {
        Self {
            attrs: self.attrs.with(Attrs::DIM),
            ..self
        }
    }

    #[must_use]
    pub(crate) const fn underline(self) -> Self {
        Self {
            attrs: self.attrs.with(Attrs::UNDERLINE),
            ..self
        }
    }
}

/// The contents of a single grid cell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Grapheme {
    /// A blank with the cell's background.
    #[default]
    Blank,
    /// The continuation of a double-width grapheme to the left.
    Tail,
    /// A visible grapheme cluster (possibly several `char`s).
    Text(CompactString),
}

/// One addressable cell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cell {
    pub(crate) grapheme: Grapheme,
    pub(crate) style: Style,
}

/// A position in grid coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Position {
    pub(crate) x: u16,
    pub(crate) y: u16,
}

/// A grid size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) width: u16,
    pub(crate) height: u16,
}

/// A rectangle in grid coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl Rect {
    pub(crate) const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub(crate) const fn right(self) -> u16 {
        self.x.saturating_add(self.width)
    }

    pub(crate) const fn bottom(self) -> u16 {
        self.y.saturating_add(self.height)
    }
}

/// A complete frame.
#[derive(Clone, Debug)]
pub(crate) struct Screen {
    size: Size,
    cells: Vec<Cell>,
    cursor: Option<Position>,
}

impl Screen {
    pub(crate) fn new(size: Size) -> Self {
        Self {
            size,
            cells: vec![Cell::default(); usize::from(size.width) * usize::from(size.height)],
            cursor: None,
        }
    }

    pub(crate) const fn size(&self) -> Size {
        self.size
    }

    pub(crate) const fn set_cursor(&mut self, cursor: Option<Position>) {
        self.cursor = cursor;
    }

    pub(crate) fn clear(&mut self, style: Style) {
        for cell in &mut self.cells {
            *cell = Cell {
                grapheme: Grapheme::Blank,
                style,
            };
        }
        self.cursor = None;
    }

    pub(crate) fn fill(&mut self, rect: Rect, style: Style) {
        for y in rect.y..rect.bottom().min(self.size.height) {
            for x in rect.x..rect.right().min(self.size.width) {
                self.put(x, y, Grapheme::Blank, style);
            }
        }
    }

    pub(crate) fn cell(&self, x: u16, y: u16) -> Option<&Cell> {
        self.cells.get(self.index(x, y)?)
    }

    /// Writes one grapheme, handling the tail cell of double-width glyphs.
    pub(crate) fn put(&mut self, x: u16, y: u16, grapheme: Grapheme, style: Style) {
        let Some(index) = self.index(x, y) else {
            return;
        };
        if let Some(cell) = self.cells.get_mut(index) {
            *cell = Cell { grapheme, style };
        }
    }

    /// Draws `text` from `(x, y)` without crossing `max_x`, returning the next
    /// free column.
    pub(crate) fn draw_str(&mut self, x: u16, y: u16, max_x: u16, text: &str, style: Style) -> u16 {
        let mut cursor = x;
        for grapheme in text.graphemes(true) {
            if cursor >= max_x {
                break;
            }
            let width = u16::try_from(UnicodeWidthStr::width(grapheme)).unwrap_or(u16::MAX);
            if width == 0 {
                self.append_combining(cursor.saturating_sub(1), y, grapheme);
                continue;
            }
            if cursor.saturating_add(width) > max_x {
                break;
            }
            if width >= 2 {
                self.put(
                    cursor,
                    y,
                    Grapheme::Text(CompactString::from(grapheme)),
                    style,
                );
                self.put(cursor.saturating_add(1), y, Grapheme::Tail, style);
            } else if grapheme == " " {
                self.put(cursor, y, Grapheme::Blank, style);
            } else {
                self.put(
                    cursor,
                    y,
                    Grapheme::Text(CompactString::from(grapheme)),
                    style,
                );
            }
            cursor = cursor.saturating_add(width);
        }
        cursor
    }

    /// True when rendering `other` instead would produce the same frame:
    /// identical size, cells, and cursor. Callers can skip the wire entirely.
    #[must_use]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.size == other.size && self.cells == other.cells && self.cursor == other.cursor
    }

    /// Emits the minimal escape sequences needed to turn `prev` into `self`.
    pub(crate) fn present<W: Write>(&self, prev: &mut Self, out: &mut W) -> io::Result<()> {
        write!(out, "\x1b[?2026h\x1b[?25l")?;
        if self.size == prev.size {
            self.draw_diff(prev, out)?;
            prev.cells.clone_from(&self.cells);
            prev.cursor = self.cursor;
        } else {
            write!(out, "\x1b[2J")?;
            self.draw_all(out)?;
            *prev = self.clone();
        }
        match self.cursor {
            Some(pos) if self.size.width > 0 && self.size.height > 0 => {
                let x = pos.x.min(self.size.width.saturating_sub(1));
                let y = pos.y.min(self.size.height.saturating_sub(1));
                write!(out, "\x1b[{};{}H\x1b[?25h", y + 1, x + 1)?;
            }
            _ => write!(out, "\x1b[?25l")?,
        }
        write!(out, "\x1b[?2026l")?;
        Ok(())
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        if x >= self.size.width || y >= self.size.height {
            return None;
        }
        usize::from(y)
            .checked_mul(usize::from(self.size.width))?
            .checked_add(usize::from(x))
    }

    fn append_combining(&mut self, x: u16, y: u16, grapheme: &str) {
        let Some(index) = self.index(x, y) else {
            return;
        };
        let Some(cell) = self.cells.get_mut(index) else {
            return;
        };
        if let Grapheme::Text(text) = &mut cell.grapheme {
            text.push_str(grapheme);
        }
    }

    fn draw_all<W: Write>(&self, out: &mut W) -> io::Result<()> {
        for y in 0..self.size.height {
            write!(out, "\x1b[{};1H", y + 1)?;
            self.write_row(0, self.size.width, y, out)?;
        }
        Ok(())
    }

    fn draw_diff<W: Write>(&self, prev: &Self, out: &mut W) -> io::Result<()> {
        for y in 0..self.size.height {
            let Some(row) = self.row(y) else {
                continue;
            };
            let Some(old) = prev.row(y) else {
                continue;
            };
            let changed: Vec<usize> = row
                .iter()
                .zip(old.iter())
                .enumerate()
                .filter_map(|(x, (a, b))| (a != b).then_some(x))
                .collect();
            let Some(first) = changed.first().copied() else {
                continue;
            };
            let last = changed.last().copied().unwrap_or(first);
            write!(out, "\x1b[{};{}H", y + 1, first + 1)?;
            self.write_row(
                u16::try_from(first).unwrap_or(0),
                u16::try_from(last.saturating_add(1)).unwrap_or(self.size.width),
                y,
                out,
            )?;
        }
        Ok(())
    }

    fn row(&self, y: u16) -> Option<&[Cell]> {
        let width = usize::from(self.size.width);
        let base = usize::from(y).checked_mul(width)?;
        self.cells.get(base..base.checked_add(width)?)
    }

    fn write_row<W: Write>(&self, from: u16, to: u16, y: u16, out: &mut W) -> io::Result<()> {
        let mut last_style: Option<Style> = None;
        for x in from..to {
            let Some(cell) = self.cell(x, y) else {
                continue;
            };
            match &cell.grapheme {
                Grapheme::Tail => {}
                Grapheme::Blank => {
                    if last_style != Some(cell.style) {
                        write_sgr(cell.style, out)?;
                        last_style = Some(cell.style);
                    }
                    write!(out, " ")?;
                }
                Grapheme::Text(text) => {
                    if last_style != Some(cell.style) {
                        write_sgr(cell.style, out)?;
                        last_style = Some(cell.style);
                    }
                    out.write_all(text.as_bytes())?;
                }
            }
        }
        Ok(())
    }
}

fn write_sgr<W: Write>(style: Style, out: &mut W) -> io::Result<()> {
    write!(out, "\x1b[0")?;
    let attrs = style.attrs;
    if attrs.contains(Attrs::BOLD) {
        write!(out, ";1")?;
    }
    if attrs.contains(Attrs::DIM) {
        write!(out, ";2")?;
    }
    if attrs.contains(Attrs::ITALIC) {
        write!(out, ";3")?;
    }
    if attrs.contains(Attrs::UNDERLINE) {
        write!(out, ";4")?;
    }
    if attrs.contains(Attrs::REVERSE) {
        write!(out, ";7")?;
    }
    match style.fg {
        Color::Default => write!(out, ";39")?,
        Color::Indexed(n) => write!(out, ";38;5;{n}")?,
        Color::Rgb(r, g, b) => write!(out, ";38;2;{r};{g};{b}")?,
    }
    match style.bg {
        Color::Default => write!(out, ";49")?,
        Color::Indexed(n) => write!(out, ";48;5;{n}")?,
        Color::Rgb(r, g, b) => write!(out, ";48;2;{r};{g};{b}")?,
    }
    write!(out, "m")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_graphemes_reserve_a_tail() {
        let mut screen = Screen::new(Size {
            width: 4,
            height: 1,
        });
        screen.draw_str(0, 0, 4, "界a", Style::default());
        assert_eq!(
            screen.cell(0, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Text(CompactString::from("界")))
        );
        assert_eq!(
            screen.cell(1, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Tail)
        );
        assert_eq!(
            screen.cell(2, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Text(CompactString::from("a")))
        );
    }

    #[test]
    fn drawing_does_not_cross_the_right_edge() {
        let mut screen = Screen::new(Size {
            width: 1,
            height: 1,
        });
        let end = screen.draw_str(0, 0, 1, "界", Style::default());
        assert_eq!(end, 0);
        assert_eq!(
            screen.cell(0, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Blank)
        );
    }
}
