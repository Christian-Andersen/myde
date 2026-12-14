//! The terminal pane model: a [`vte`]-driven grid with scrollback.
//!
//! All parser state lives here; the pty child process lives in [`crate::pty`].
//! Grid rows reuse the screen cell types so rendering a pane is a straight
//! copy. The model is deliberately single-threaded: output is fed through
//! [`Terminal::feed`] from the editor loop.

use crate::key::{Key, KeyPress, Mods};
use crate::screen::{Attrs, Cell, Color, Grapheme, Style};
use compact_str::CompactString;
use std::collections::VecDeque;
use std::fmt;
use unicode_width::UnicodeWidthChar;
use vte::{Params, Parser, Perform};

/// Rows kept in the scrollback ring, oldest first.
const SCROLLBACK: usize = 1000;

/// Tab stop width.
const TABSTOP: u16 = 8;

/// One grid row.
type Row = Vec<Cell>;

/// Flattens CSI parameters into one list of values.
///
/// Parameters (`;` separated) and sub-parameters (`:` separated) both become
/// plain values; missing or empty parameters read as 0, the terminal default.
fn param_values(params: &Params) -> Vec<u16> {
    params.iter().flat_map(|sub| sub.iter().copied()).collect()
}

/// A count parameter: absent or zero means one.
fn count_param(values: &[u16]) -> usize {
    usize::from(values.first().copied().unwrap_or(1).max(1))
}

/// The first parameter as a signed count, for cursor movement.
fn count_i64(values: &[u16]) -> i64 {
    i64::from(values.first().copied().unwrap_or(1).max(1))
}

/// A blank cell with the given background.
fn blank_cell(bg: Color) -> Cell {
    Cell {
        grapheme: Grapheme::Blank,
        style: Style {
            bg,
            ..Style::default()
        },
    }
}

/// A full row of blank cells.
fn blank_row(width: u16, bg: Color) -> Row {
    vec![blank_cell(bg); usize::from(width)]
}

/// A grid of blank rows.
fn blank_grid(width: u16, height: u16, bg: Color) -> Vec<Row> {
    (0..height).map(|_| blank_row(width, bg)).collect()
}

/// Mode bits packed into one byte, so [`Terminal`] stays a tidy struct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Flags(u8);

impl Flags {
    /// Alternate screen active (`?1049`).
    const ALT_ACTIVE: Self = Self(1 << 0);
    /// Deferred wrap pending.
    const WRAP_PENDING: Self = Self(1 << 1);
    /// DECOM origin mode (`?6`).
    const ORIGIN_MODE: Self = Self(1 << 2);
    /// DECAWM autowrap (`?7`).
    const AUTOWRAP: Self = Self(1 << 3);
    /// DECTCEM cursor visible (`?25`).
    const CURSOR_VISIBLE: Self = Self(1 << 4);
    /// Bracketed paste mode (`?2004`).
    const BRACKETED_PASTE: Self = Self(1 << 5);

    /// The power-on state: autowrap on, cursor visible.
    const fn power_on() -> Self {
        Self(Self::AUTOWRAP.0 | Self::CURSOR_VISIBLE.0)
    }

    #[must_use]
    const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[must_use]
    const fn set(self, bit: Self, on: bool) -> Self {
        if on {
            self.with(bit)
        } else {
            self.without(bit)
        }
    }
}

/// A terminal pane: the grid, the scrollback, and the parser state that
/// drives them.
pub(crate) struct Terminal {
    parser: Parser,
    /// The main screen, top row first.
    rows: Vec<Row>,
    /// The alternate screen, valid while `alt_active`.
    alt: Vec<Row>,
    #[expect(dead_code, reason = "reserved for future alt-screen support")]
    alt_active: bool,
    /// Rows that scrolled off the main screen, oldest first.
    history: VecDeque<Row>,
    width: u16,
    height: u16,
    /// Cursor column and row, in grid coordinates.
    x: u16,
    y: u16,
    /// Scroll region, both ends inclusive.
    region_top: u16,
    region_bottom: u16,
    /// The SGR state applied to new output.
    style: Style,
    /// All on/off modes, packed into [`Flags`].
    flags: Flags,
    saved_cursor: Option<(u16, u16)>,
    /// Viewport offset into the scrollback; 0 follows the live bottom.
    scroll: usize,
    /// Sequences to write back to the pty (DSR and DA replies).
    responses: Vec<String>,
    clipboard: Option<String>,
    title: Option<String>,
    cwd: Option<String>,
    /// Absolute line index of the last OSC 133 `A` prompt mark, if any.
    prompt_mark: Option<usize>,
}

impl Terminal {
    /// A blank terminal of `width` by `height` cells.
    pub(crate) fn new(width: u16, height: u16) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            parser: Parser::new(),
            rows: blank_grid(width, height, Color::Default),
            alt: Vec::new(),
            alt_active: false,
            history: VecDeque::new(),
            width,
            height,
            x: 0,
            y: 0,
            region_top: 0,
            region_bottom: height - 1,
            style: Style::default(),
            flags: Flags::power_on(),
            saved_cursor: None,
            scroll: 0,
            responses: Vec::new(),
            clipboard: None,
            title: None,
            cwd: None,
            prompt_mark: None,
        }
    }

    /// Feeds raw pty output through the parser.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        // The parser borrows the terminal as its Performer; take it out so
        // the two mutable borrows do not overlap.
        let mut parser = std::mem::take(&mut self.parser);
        parser.advance(self, bytes);
        self.parser = parser;
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future terminal pane integration")
    )]
    pub(crate) const fn width(&self) -> u16 {
        self.width
    }

    // Reserved for future terminal pane integration.
    #[allow(dead_code)]
    pub(crate) const fn height(&self) -> u16 {
        self.height
    }

    /// The cursor position in grid coordinates.
    pub(crate) const fn cursor(&self) -> (u16, u16) {
        (self.x, self.y)
    }

    pub(crate) const fn cursor_visible(&self) -> bool {
        self.flags.contains(Flags::CURSOR_VISIBLE)
    }

    /// True while the viewport follows the live bottom row.
    pub(crate) const fn at_bottom(&self) -> bool {
        self.scroll == 0
    }

    /// True while the child has bracketed paste mode enabled.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future paste handling")
    )]
    pub(crate) const fn bracketed_paste(&self) -> bool {
        self.flags.contains(Flags::BRACKETED_PASTE)
    }

    /// The window title, set with OSC 0 or 2.
    pub(crate) fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The working directory reported with OSC 7.
    pub(crate) fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// The line index of the last OSC 133 prompt-start mark, for job
    /// tracking. Best effort: history eviction can shift it.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future job tracking")
    )]
    pub(crate) const fn prompt_mark(&self) -> Option<usize> {
        self.prompt_mark
    }

    /// Drains the sequences the child asked us to answer (DSR and DA replies).
    pub(crate) fn take_responses(&mut self) -> Vec<String> {
        std::mem::take(&mut self.responses)
    }

    /// Takes the payload of an OSC 52 clipboard set, if one arrived.
    pub(crate) const fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }
    /// The rows to paint into a `height`-row pane, honouring the scrollback
    /// offset. Fewer rows than requested means the viewport is shorter than
    /// the pane; the renderer pads.
    pub(crate) fn viewport(&self, height: usize) -> Vec<&[Cell]> {
        let grid = self.grid();
        let history_len = if self.flags.contains(Flags::ALT_ACTIVE) {
            0
        } else {
            self.history.len()
        };
        let total = history_len.saturating_add(grid.len());
        let end = total.saturating_sub(self.scroll);
        let start = end.saturating_sub(height);
        let mut out = Vec::with_capacity(end - start);
        for line in start..end {
            let row = if line < history_len {
                self.history.get(line).map(Vec::as_slice)
            } else {
                grid.get(line - history_len).map(Vec::as_slice)
            };
            if let Some(row) = row {
                out.push(row);
            }
        }
        out
    }

    /// Scrolls the viewport up (into the scrollback) by `n` rows.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future scrollback navigation")
    )]
    pub(crate) fn scroll_up(&mut self, n: usize) {
        let limit = self
            .total_lines()
            .saturating_sub(usize::from(self.height.max(1)));
        self.scroll = self.scroll.saturating_add(n).min(limit);
    }

    /// Scrolls the viewport down (towards the live bottom) by `n` rows.
    // Reserved for future scrollback navigation.
    #[allow(dead_code)]
    pub(crate) const fn scroll_down(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_sub(n);
    }

    /// Follows the live bottom again.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future scrollback navigation")
    )]
    pub(crate) const fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
    }

    /// Jumps to the oldest line still available.
    // Reserved for future scrollback navigation.
    #[allow(dead_code)]
    pub(crate) fn scroll_to_top(&mut self) {
        let limit = self
            .total_lines()
            .saturating_sub(usize::from(self.height.max(1)));
        self.scroll = limit;
    }

    /// Resizes the grid, keeping the bottom-aligned content. Overflowing rows
    /// on a shrink move into the scrollback, matching a real terminal.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future pane resize handling")
    )]
    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        let width = width.max(1);
        let height = height.max(1);
        if width == self.width && height == self.height {
            return;
        }
        let keep = usize::from(height).min(self.rows.len());
        let mut resized: Vec<Row> = (0..height)
            .map(|_| blank_row(width, Color::Default))
            .collect();
        // Keep the bottom-aligned content, bottom row first.
        for offset in 0..keep {
            let Some(old) = self.rows.get(self.rows.len() - 1 - offset) else {
                continue;
            };
            let mut row: Row = old.iter().take(usize::from(width)).cloned().collect();
            row.resize(usize::from(width), blank_cell(Color::Default));
            if let Some(target) = resized.get_mut(usize::from(height) - 1 - offset) {
                *target = row;
            }
        }
        // Overflow on a shrink becomes scrollback, oldest first.
        if self.rows.len() > keep {
            let overflow = self.rows.len() - keep;
            for row in self.rows.drain(0..overflow) {
                self.history.push_back(row);
            }
            while self.history.len() > SCROLLBACK {
                self.history.pop_front();
            }
        }
        self.rows = resized;
        self.alt = blank_grid(width, height, Color::Default);
        self.width = width;
        self.height = height;
        self.region_top = 0;
        self.region_bottom = height - 1;
        self.x = self.x.min(width - 1);
        self.y = self.y.min(height - 1);
        self.flags = self.flags.without(Flags::WRAP_PENDING);
        self.scroll = self.scroll.min(self.total_lines().saturating_sub(1));
    }

    /// The number of lines the scrollback plus the grid can show.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for future scrollback navigation")
    )]
    fn total_lines(&self) -> usize {
        self.history.len().saturating_add(self.grid().len())
    }

    fn grid(&self) -> &[Row] {
        if self.flags.contains(Flags::ALT_ACTIVE) {
            &self.alt
        } else {
            &self.rows
        }
    }

    const fn grid_mut(&mut self) -> &mut Vec<Row> {
        if self.flags.contains(Flags::ALT_ACTIVE) {
            &mut self.alt
        } else {
            &mut self.rows
        }
    }

    fn cell_at(&self, x: u16, y: u16) -> Option<&Cell> {
        self.grid()
            .get(usize::from(y))
            .and_then(|row| row.get(usize::from(x)))
    }

    fn cell_mut(&mut self, x: u16, y: u16) -> Option<&mut Cell> {
        let grid = self.grid_mut();
        let row = grid.get_mut(usize::from(y))?;
        row.get_mut(usize::from(x))
    }

    fn put_cell(&mut self, x: u16, y: u16, cell: Cell) {
        let Some(row) = self.grid_mut().get_mut(usize::from(y)) else {
            return;
        };
        if let Some(slot) = row.get_mut(usize::from(x)) {
            *slot = cell;
        }
    }

    /// One line feed: down a row, scrolling the region when at its bottom.
    fn line_feed(&mut self) {
        if self.y == self.region_bottom {
            self.scroll_region_up(1);
        } else {
            self.y = (self.y + 1).min(self.height - 1);
        }
        self.x = 0;
    }

    /// Scrolls the scroll region up by `n` rows. On a full-screen region the
    /// rows that leave the top become scrollback.
    fn scroll_region_up(&mut self, n: usize) {
        for _ in 0..n {
            if self.region_top >= self.region_bottom {
                return;
            }
            let full_screen = !self.flags.contains(Flags::ALT_ACTIVE)
                && self.region_top == 0
                && self.region_bottom + 1 == self.height;
            if full_screen {
                let removed = self.grid_mut().remove(0);
                let ring_full = self.history.len() >= SCROLLBACK;
                self.history.push_back(removed);
                if ring_full {
                    self.history.pop_front();
                    // The oldest line is gone; keep the viewport on the same
                    // content.
                    self.scroll = self.scroll.saturating_sub(1);
                } else if self.scroll > 0 {
                    // A line entered the scrollback; keep the viewport on the
                    // same content.
                    self.scroll = self.scroll.saturating_add(1);
                }
                let blank = blank_row(self.width, Color::Default);
                self.grid_mut().push(blank);
            } else {
                let blank = blank_row(self.width, Color::Default);
                let (top, bottom) = (self.region_top, self.region_bottom);
                let grid = self.grid_mut();
                for y in top..bottom {
                    let Some(next) = grid.get(usize::from(y) + 1).cloned() else {
                        continue;
                    };
                    if let Some(row) = grid.get_mut(usize::from(y)) {
                        *row = next;
                    }
                }
                if let Some(row) = grid.get_mut(usize::from(bottom)) {
                    *row = blank;
                }
            }
        }
    }

    /// Scrolls the scroll region down by `n` rows, blanking the top.
    fn scroll_region_down(&mut self, n: usize) {
        for _ in 0..n {
            if self.region_top >= self.region_bottom {
                return;
            }
            let blank = blank_row(self.width, Color::Default);
            let (top, bottom) = (self.region_top, self.region_bottom);
            let grid = self.grid_mut();
            for y in (top + 1..=bottom).rev() {
                let Some(prev) = grid.get(usize::from(y) - 1).cloned() else {
                    continue;
                };
                if let Some(row) = grid.get_mut(usize::from(y)) {
                    *row = prev;
                }
            }
            if let Some(row) = grid.get_mut(usize::from(top)) {
                *row = blank;
            }
        }
    }

    /// Erases cells `from..=to` on row `y` with the current background.
    fn erase_line(&mut self, from: u16, to: u16, y: u16) {
        let blank = blank_cell(self.style.bg);
        let last = to.min(self.width - 1);
        if let Some(row) = self.grid_mut().get_mut(usize::from(y)) {
            for x in from..=last {
                if let Some(cell) = row.get_mut(usize::from(x)) {
                    *cell = blank.clone();
                }
            }
        }
    }

    /// Blanks a whole row with the current background.
    fn clear_row(&mut self, y: u16) {
        self.erase_line(0, self.width - 1, y);
    }

    /// Erases from `mode` (ED): 0 cursor to end, 1 start to cursor, 2 the
    /// whole screen, 3 the whole screen plus the scrollback.
    fn erase_display(&mut self, mode: u16) {
        match mode {
            0 => {
                self.erase_line(self.x, self.width - 1, self.y);
                for y in (self.y + 1)..self.height {
                    self.clear_row(y);
                }
            }
            1 => {
                self.erase_line(0, self.x, self.y);
                for y in 0..self.y {
                    self.clear_row(y);
                }
            }
            2 | 3 => {
                let rows = self.grid().len();
                for y in 0..u16::try_from(rows).unwrap_or(u16::MAX) {
                    self.clear_row(y);
                }
                if mode == 3 {
                    self.history.clear();
                    self.scroll = 0;
                }
            }
            _ => {}
        }
    }

    /// Positions the cursor, clamping to the grid (`set_cursor` takes signed
    /// deltas so movements can underflow safely).
    fn set_cursor(&mut self, x: i64, y: i64) {
        self.x = u16::try_from(x.clamp(0, i64::from(self.width) - 1)).unwrap_or(0);
        self.y = u16::try_from(y.clamp(0, i64::from(self.height) - 1)).unwrap_or(0);
        self.flags = self.flags.without(Flags::WRAP_PENDING);
    }

    /// Moves the cursor by signed deltas.
    fn move_by(&mut self, dx: i64, dy: i64) {
        self.set_cursor(i64::from(self.x) + dx, i64::from(self.y) + dy);
    }

    /// Positions the cursor (CUP), honouring origin mode. Row and column are
    /// one-based.
    fn cursor_to(&mut self, row: u16, col: u16) {
        let base = if self.flags.contains(Flags::ORIGIN_MODE) {
            self.region_top
        } else {
            0
        };
        let max_row = if self.flags.contains(Flags::ORIGIN_MODE) {
            self.region_bottom
        } else {
            self.height - 1
        };
        self.y = base.saturating_add(row.saturating_sub(1)).min(max_row);
        self.x = col.saturating_sub(1).min(self.width - 1);
        self.flags = self.flags.without(Flags::WRAP_PENDING);
    }

    /// Inserts `n` blank lines above the cursor row (IL), within the region.
    fn insert_lines(&mut self, n: usize) {
        if self.y < self.region_top || self.y > self.region_bottom {
            return;
        }
        let grid_len = self.grid().len();
        let y = usize::from(self.y);
        let bottom = usize::from(self.region_bottom).min(grid_len.saturating_sub(1));
        let count = n.min(bottom.saturating_add(1).saturating_sub(y));
        if count == 0 {
            return;
        }
        let blank = blank_row(self.width, Color::Default);
        let grid = self.grid_mut();
        // Shift the rows below the cursor down by `count`; any that fall off
        // the region bottom are lost.
        for dst in (y + count..=bottom).rev() {
            let moved = grid.get(dst.saturating_sub(count)).cloned();
            if let (Some(slot), Some(row)) = (grid.get_mut(dst), moved) {
                *slot = row;
            }
        }
        for slot in grid.iter_mut().take(y + count).skip(y) {
            slot.clone_from(&blank);
        }
    }

    /// Deletes `n` lines starting at the cursor row (DL), within the region.
    fn delete_lines(&mut self, n: usize) {
        if self.y < self.region_top || self.y > self.region_bottom {
            return;
        }
        let grid_len = self.grid().len();
        let y = usize::from(self.y);
        let bottom = usize::from(self.region_bottom).min(grid_len.saturating_sub(1));
        let count = n.min(bottom.saturating_add(1).saturating_sub(y));
        if count == 0 {
            return;
        }
        let blank = blank_row(self.width, Color::Default);
        let grid = self.grid_mut();
        // Shift the rows below the deleted span up by `count`.
        for src in y + count..=bottom {
            let moved = grid.get(src).cloned();
            if let (Some(slot), Some(row)) = (grid.get_mut(src.saturating_sub(count)), moved) {
                *slot = row;
            }
        }
        for slot in grid.iter_mut().take(bottom + 1).skip(bottom + 1 - count) {
            slot.clone_from(&blank);
        }
    }

    /// Inserts `n` blank cells at the cursor (ICH), shifting the row right.
    fn insert_chars(&mut self, n: usize) {
        let width = usize::from(self.width);
        let x = usize::from(self.x);
        let count = n.min(width.saturating_sub(x));
        if count == 0 {
            return;
        }
        let blank = blank_cell(self.style.bg);
        let y = self.y;
        let Some(row) = self.grid_mut().get_mut(usize::from(y)) else {
            return;
        };
        for dst in (x + count..width).rev() {
            let moved = row.get(dst.saturating_sub(count)).cloned();
            if let (Some(slot), Some(cell)) = (row.get_mut(dst), moved) {
                *slot = cell;
            }
        }
        for cell in row.iter_mut().take(x + count).skip(x) {
            *cell = blank.clone();
        }
    }

    /// Deletes `n` cells at the cursor (DCH), shifting the row left.
    fn delete_chars(&mut self, n: usize) {
        let width = usize::from(self.width);
        let x = usize::from(self.x);
        let count = n.min(width.saturating_sub(x));
        if count == 0 {
            return;
        }
        let blank = blank_cell(self.style.bg);
        let y = self.y;
        let Some(row) = self.grid_mut().get_mut(usize::from(y)) else {
            return;
        };
        for src in x..width.saturating_sub(count) {
            let moved = row.get(src + count).cloned();
            if let (Some(slot), Some(cell)) = (row.get_mut(src), moved) {
                *slot = cell;
            }
        }
        for cell in row.iter_mut().take(width).skip(width - count) {
            *cell = blank.clone();
        }
    }

    /// Erases `n` cells at the cursor (ECH) without moving it.
    fn erase_chars(&mut self, n: usize) {
        let width = usize::from(self.width);
        let x = usize::from(self.x);
        let count = n.min(width.saturating_sub(x));
        let blank = blank_cell(self.style.bg);
        let y = self.y;
        let Some(row) = self.grid_mut().get_mut(usize::from(y)) else {
            return;
        };
        for cell in row.iter_mut().take(x + count).skip(x) {
            *cell = blank.clone();
        }
    }

    /// Handles a private CSI (`?` intermediate): mode set and reset.
    fn private_mode(&mut self, params: &Params, action: char) {
        let values = param_values(params);
        let set = action == 'h';
        for &value in &values {
            match value {
                6 => self.flags = self.flags.set(Flags::ORIGIN_MODE, set),
                7 => self.flags = self.flags.set(Flags::AUTOWRAP, set),
                25 => self.flags = self.flags.set(Flags::CURSOR_VISIBLE, set),
                2004 => self.flags = self.flags.set(Flags::BRACKETED_PASTE, set),
                47 => {
                    if set {
                        self.enter_alt(false);
                    } else if self.flags.contains(Flags::ALT_ACTIVE) {
                        self.exit_alt();
                    }
                }
                1049 => {
                    if set {
                        self.enter_alt(true);
                    } else if self.flags.contains(Flags::ALT_ACTIVE) {
                        self.exit_alt();
                    }
                }
                _ => {}
            }
        }
    }

    /// Switches to the alternate screen, optionally saving the cursor.
    fn enter_alt(&mut self, save_cursor: bool) {
        if self.flags.contains(Flags::ALT_ACTIVE) {
            return;
        }
        if save_cursor {
            self.saved_cursor = Some((self.x, self.y));
        }
        self.alt = blank_grid(self.width, self.height, Color::Default);
        self.flags = self.flags.with(Flags::ALT_ACTIVE);
        self.region_top = 0;
        self.region_bottom = self.height - 1;
        self.x = 0;
        self.y = 0;
        self.flags = self.flags.without(Flags::WRAP_PENDING);
    }

    /// Switches back to the main screen and restores the cursor.
    fn exit_alt(&mut self) {
        if !self.flags.contains(Flags::ALT_ACTIVE) {
            return;
        }
        self.flags = self.flags.without(Flags::ALT_ACTIVE);
        self.region_top = 0;
        self.region_bottom = self.height - 1;
        if let Some((x, y)) = self.saved_cursor {
            self.x = x.min(self.width - 1);
            self.y = y.min(self.height - 1);
        }
        self.flags = self.flags.without(Flags::WRAP_PENDING);
    }

    /// Applies an SGR sequence to the current style.
    fn apply_sgr(&mut self, values: &[u16]) {
        let mut style = self.style;
        let mut i = 0_usize;
        while i < values.len() {
            let value = values.get(i).copied().unwrap_or(0);
            i = i.saturating_add(1);
            match value {
                0 => style = Style::default(),
                1 => style.attrs = style.attrs.with(Attrs::BOLD),
                2 => style.attrs = style.attrs.with(Attrs::DIM),
                3 => style.attrs = style.attrs.with(Attrs::ITALIC),
                4 | 21 => style.attrs = style.attrs.with(Attrs::UNDERLINE),
                24 => style.attrs = style.attrs.without(Attrs::UNDERLINE),
                7 => style.attrs = style.attrs.with(Attrs::REVERSE),
                27 => style.attrs = style.attrs.without(Attrs::REVERSE),
                22 => style.attrs = style.attrs.without(Attrs::BOLD.with(Attrs::DIM)),
                23 => style.attrs = style.attrs.without(Attrs::ITALIC),
                30..=37 => style.fg = Color::Indexed(u8::try_from(value - 30).unwrap_or(0)),
                39 => style.fg = Color::Default,
                38 => i = extended_color(&mut style, true, values, i),
                40..=47 => style.bg = Color::Indexed(u8::try_from(value - 40).unwrap_or(0)),
                49 => style.bg = Color::Default,
                48 => i = extended_color(&mut style, false, values, i),
                90..=97 => style.fg = Color::Indexed(u8::try_from(value - 82).unwrap_or(8)),
                100..=107 => style.bg = Color::Indexed(u8::try_from(value - 92).unwrap_or(8)),
                _ => {}
            }
        }
        self.style = style;
    }

    /// Full reset (RIS): everything back to power-on state except the size.
    fn reset(&mut self) {
        self.rows = blank_grid(self.width, self.height, Color::Default);
        self.alt = Vec::new();
        self.history.clear();
        self.x = 0;
        self.y = 0;
        self.region_top = 0;
        self.region_bottom = self.height - 1;
        self.style = Style::default();
        self.flags = Flags::power_on();
        self.saved_cursor = None;
        self.scroll = 0;
        self.responses.clear();
        self.prompt_mark = None;
    }

    /// Appends a zero-width grapheme to the cell left of the cursor.
    fn append_combining(&mut self, c: char) {
        if self.x == 0 {
            return;
        }
        let x = self.x - 1;
        // A tail cell belongs to the wide glyph at its left.
        let tail = self
            .cell_at(x, self.y)
            .is_some_and(|cell| cell.grapheme == Grapheme::Tail);
        let target = if tail { x.saturating_sub(1) } else { x };
        let Some(cell) = self.cell_mut(target, self.y) else {
            return;
        };
        if let Grapheme::Text(text) = &mut cell.grapheme {
            text.push(c);
        }
    }
}

impl Perform for Terminal {
    fn print(&mut self, c: char) {
        let width = u16::try_from(UnicodeWidthChar::width(c).unwrap_or(0)).unwrap_or(0);
        if width == 0 {
            self.append_combining(c);
            return;
        }
        if self.flags.contains(Flags::WRAP_PENDING) {
            self.flags = self.flags.without(Flags::WRAP_PENDING);
            self.line_feed();
            self.x = 0;
        }
        if self.x.saturating_add(width) > self.width {
            // The glyph does not fit; drop it rather than corrupt the grid.
            return;
        }
        let cell = Cell {
            grapheme: Grapheme::Text(CompactString::from(c.to_string())),
            style: self.style,
        };
        self.put_cell(self.x, self.y, cell);
        if width >= 2 {
            self.put_cell(
                self.x.saturating_add(1),
                self.y,
                Cell {
                    grapheme: Grapheme::Tail,
                    style: self.style,
                },
            );
        }
        let next = self.x.saturating_add(width);
        if self.flags.contains(Flags::AUTOWRAP) && next >= self.width {
            self.x = self.width - 1;
            self.flags = self.flags.with(Flags::WRAP_PENDING);
        } else {
            self.x = next.min(self.width - 1);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' | 0x0b | 0x0c => self.line_feed(),
            b'\r' => {
                self.x = 0;
                self.flags = self.flags.without(Flags::WRAP_PENDING);
            }
            b'\x08' => {
                self.x = self.x.saturating_sub(1);
                self.flags = self.flags.without(Flags::WRAP_PENDING);
            }
            b'\t' => {
                let stop = u32::from(self.x / TABSTOP + 1) * u32::from(TABSTOP);
                self.x = u16::try_from(stop).unwrap_or(u16::MAX).min(self.width - 1);
                self.flags = self.flags.without(Flags::WRAP_PENDING);
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        if intermediates.first() == Some(&b'?') {
            self.private_mode(params, action);
            return;
        }
        let values = param_values(params);
        match action {
            'A' => self.move_by(0, -count_i64(&values)),
            'B' => self.move_by(0, count_i64(&values)),
            'C' => self.move_by(count_i64(&values), 0),
            'D' => self.move_by(-count_i64(&values), 0),
            'E' => self.set_cursor(0, i64::from(self.y) + count_i64(&values)),
            'F' => self.set_cursor(0, i64::from(self.y) - count_i64(&values)),
            'G' => self.set_cursor(count_i64(&values) - 1, i64::from(self.y)),
            'H' | 'f' => {
                let row = values.first().copied().unwrap_or(1).max(1);
                let col = values.get(1).copied().unwrap_or(1).max(1);
                self.cursor_to(row, col);
            }
            'J' => self.erase_display(values.first().copied().unwrap_or(0)),
            'K' => match values.first().copied().unwrap_or(0) {
                0 => self.erase_line(self.x, self.width - 1, self.y),
                1 => self.erase_line(0, self.x, self.y),
                2 => self.clear_row(self.y),
                _ => {}
            },
            'L' => self.insert_lines(count_param(&values)),
            'M' => self.delete_lines(count_param(&values)),
            'P' => self.delete_chars(count_param(&values)),
            '@' => self.insert_chars(count_param(&values)),
            'X' => self.erase_chars(count_param(&values)),
            'S' => self.scroll_region_up(count_param(&values)),
            'T' => self.scroll_region_down(count_param(&values)),
            'd' => {
                let row = values.first().copied().unwrap_or(1).max(1);
                self.cursor_to(row, self.x);
            }
            'r' => {
                let top = values.first().copied().unwrap_or(1).max(1);
                let bottom = values.get(1).copied().unwrap_or(self.height).max(top);
                let bottom = bottom.min(self.height);
                if top < bottom {
                    self.region_top = top - 1;
                    self.region_bottom = bottom - 1;
                    self.cursor_to(1, 1);
                }
            }
            'm' => self.apply_sgr(&values),
            's' => self.saved_cursor = Some((self.x, self.y)),
            'u' => {
                if let Some((x, y)) = self.saved_cursor {
                    self.x = x.min(self.width - 1);
                    self.y = y.min(self.height - 1);
                    self.flags = self.flags.without(Flags::WRAP_PENDING);
                }
            }
            'n' => match values.first().copied().unwrap_or(0) {
                5 => self.responses.push(String::from("\x1b[0n")),
                6 => {
                    let (x, y) = self.cursor();
                    self.responses.push(format!(
                        "\x1b[{};{}R",
                        y.saturating_add(1),
                        x.saturating_add(1)
                    ));
                }
                _ => {}
            },
            'c' => self.responses.push(String::from("\x1b[?62;1;6c")),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, byte: u8) {
        match byte {
            b'M' => {
                // RI: reverse index.
                if self.y == self.region_top {
                    self.scroll_region_down(1);
                } else {
                    self.y = self.y.saturating_sub(1);
                }
                self.flags = self.flags.without(Flags::WRAP_PENDING);
            }
            b'D' => self.line_feed(),
            b'E' => {
                // NEL: to column 0, then index.
                self.x = 0;
                self.flags = self.flags.without(Flags::WRAP_PENDING);
                self.line_feed();
            }
            b'7' => self.saved_cursor = Some((self.x, self.y)),
            b'8' => {
                if let Some((x, y)) = self.saved_cursor {
                    self.x = x.min(self.width - 1);
                    self.y = y.min(self.height - 1);
                    self.flags = self.flags.without(Flags::WRAP_PENDING);
                }
            }
            b'c' => self.reset(),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(&code) = params.first() else {
            return;
        };
        let command = std::str::from_utf8(code)
            .unwrap_or("")
            .parse::<u16>()
            .unwrap_or(0);
        match command {
            0 | 2 => {
                if let Some(title) = params.get(1) {
                    self.title = Some(String::from_utf8_lossy(title).into_owned());
                }
            }
            7 => {
                if let Some(url) = params.get(1) {
                    let text = String::from_utf8_lossy(url);
                    if let Some(path) = text.strip_prefix("file://") {
                        // Drop the host component: file://host/path -> /path
                        let path = path.split_once('/').map_or(path, |(_, rest)| rest);
                        self.cwd = Some(format!("/{path}"));
                    }
                }
            }
            52 => {
                // params: [b"52", selection, base64 data]
                if let Some(text) = params.get(2).and_then(|data| base64_decode(data)) {
                    self.clipboard = Some(text);
                }
            }
            133 if params
                .get(1)
                .and_then(|part| part.first())
                .is_some_and(|marker| *marker == b'A') =>
            {
                self.prompt_mark = Some(self.history.len().saturating_add(usize::from(self.y)));
            }
            _ => {}
        }
    }
}

/// Consumes a `38`/`48` extended-colour spec starting at `i`, returning the
/// next index to read.
fn extended_color(style: &mut Style, foreground: bool, values: &[u16], i: usize) -> usize {
    match values.get(i).copied().unwrap_or(0) {
        5 => {
            let index = values.get(i + 1).copied().unwrap_or(0);
            let color = Color::Indexed(u8::try_from(index).unwrap_or(0));
            if foreground {
                style.fg = color;
            } else {
                style.bg = color;
            }
            i + 2
        }
        2 => {
            let red = values.get(i + 1).copied().unwrap_or(0);
            let green = values.get(i + 2).copied().unwrap_or(0);
            let blue = values.get(i + 3).copied().unwrap_or(0);
            let color = Color::Rgb(
                u8::try_from(red).unwrap_or(0),
                u8::try_from(green).unwrap_or(0),
                u8::try_from(blue).unwrap_or(0),
            );
            if foreground {
                style.fg = color;
            } else {
                style.bg = color;
            }
            i + 4
        }
        _ => i,
    }
}

/// Decodes RFC 4648 base64, with or without padding. Returns None on invalid
/// input.
fn base64_decode(data: &[u8]) -> Option<String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut value = 0_u32;
    let mut bits = 0_u32;
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    for &byte in data {
        if byte == b'=' {
            break;
        }
        let index = TABLE.iter().position(|&table| table == byte)?;
        value = (value << 6) | u32::from(u8::try_from(index).ok()?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((value >> bits) & 0xff).unwrap_or(0));
        }
    }
    String::from_utf8(out).ok()
}

impl fmt::Debug for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Terminal")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("cursor", &(self.x, self.y))
            .field("history", &self.history.len())
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

/// Encodes a key press as the bytes the pty child would receive.
///
/// Returns None for keys that have no terminal representation.
pub(crate) fn encode_key(press: KeyPress) -> Option<Vec<u8>> {
    let KeyPress { key, mods } = press;
    let mut out = Vec::new();
    match key {
        Key::Null => return None,
        Key::Char(c) => {
            if mods.contains(Mods::CTRL) {
                let code = ctrl_code(c)?;
                if mods.contains(Mods::ALT) {
                    out.push(0x1b);
                }
                out.push(code);
            } else if mods.contains(Mods::ALT) {
                out.push(0x1b);
                push_char(&mut out, c);
            } else {
                push_char(&mut out, c);
            }
        }
        Key::Enter => out.push(b'\r'),
        Key::Tab => out.push(b'\t'),
        Key::Backspace => out.push(if mods.contains(Mods::CTRL) {
            0x08
        } else {
            0x7f
        }),
        Key::Esc => out.push(0x1b),
        Key::Delete => tilde(&mut out, 3, mods),
        Key::Insert => tilde(&mut out, 2, mods),
        Key::PageUp => tilde(&mut out, 5, mods),
        Key::PageDown => tilde(&mut out, 6, mods),
        Key::Home => {
            if modifier_code(mods) > 1 {
                csi_mod(&mut out, b'H', mods);
            } else {
                out.extend_from_slice(b"\x1b[H");
            }
        }
        Key::End => {
            if modifier_code(mods) > 1 {
                csi_mod(&mut out, b'F', mods);
            } else {
                out.extend_from_slice(b"\x1b[F");
            }
        }
        Key::Up => arrow(&mut out, b'A', mods),
        Key::Down => arrow(&mut out, b'B', mods),
        Key::Right => arrow(&mut out, b'C', mods),
        Key::Left => arrow(&mut out, b'D', mods),
        Key::F(n) => match n {
            1 => function(&mut out, b'P', mods),
            2 => function(&mut out, b'Q', mods),
            3 => function(&mut out, b'R', mods),
            4 => function(&mut out, b'S', mods),
            5 => tilde(&mut out, 15, mods),
            6 => tilde(&mut out, 17, mods),
            7 => tilde(&mut out, 18, mods),
            8 => tilde(&mut out, 19, mods),
            9 => tilde(&mut out, 20, mods),
            10 => tilde(&mut out, 21, mods),
            11 => tilde(&mut out, 23, mods),
            12 => tilde(&mut out, 24, mods),
            _ => return None,
        },
    }
    Some(out)
}

/// Appends a zero-width char's UTF-8 bytes.
fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0_u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Appends a u16 as decimal digits.
fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(value.to_string().as_bytes());
}

/// The xterm modifier code: 1 plus the shift, alt and ctrl bits.
const fn modifier_code(mods: Mods) -> u16 {
    let mut code = 1_u16;
    if mods.contains(Mods::SHIFT) {
        code += 1;
    }
    if mods.contains(Mods::ALT) {
        code += 2;
    }
    if mods.contains(Mods::CTRL) {
        code += 4;
    }
    code
}

/// The control byte for Ctrl+`char`, if there is one.
fn ctrl_code(c: char) -> Option<u8> {
    match c {
        'a'..='z' => u8::try_from(c as u32 - 0x60).ok(),
        'A'..='Z' => u8::try_from(c as u32 - 0x40).ok(),
        '@' | ' ' => Some(0x00),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

/// Appends `CSI <code>;<mod>~`, omitting the modifier when there is none.
fn tilde(out: &mut Vec<u8>, code: u16, mods: Mods) {
    out.push(0x1b);
    out.push(b'[');
    push_u16(out, code);
    let modifier = modifier_code(mods);
    if modifier > 1 {
        out.push(b';');
        push_u16(out, modifier);
    }
    out.push(b'~');
}

/// Appends `CSI 1;<mod><final>`.
fn csi_mod(out: &mut Vec<u8>, final_byte: u8, mods: Mods) {
    out.push(0x1b);
    out.push(b'[');
    out.push(b'1');
    out.push(b';');
    push_u16(out, modifier_code(mods));
    out.push(final_byte);
}

/// Appends an arrow key: plain `CSI A` or modified `CSI 1;<mod>A`.
fn arrow(out: &mut Vec<u8>, final_byte: u8, mods: Mods) {
    if modifier_code(mods) > 1 {
        csi_mod(out, final_byte, mods);
    } else {
        out.push(0x1b);
        out.push(b'[');
        out.push(final_byte);
    }
}

/// Appends F1-F4: plain `CSI P`..`CSI S` or modified `CSI 1;<mod>P`.
fn function(out: &mut Vec<u8>, final_byte: u8, mods: Mods) {
    if modifier_code(mods) > 1 {
        csi_mod(out, final_byte, mods);
    } else {
        out.push(0x1b);
        out.push(b'O');
        out.push(final_byte);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_term() -> Terminal {
        Terminal::new(20, 5)
    }

    fn feed(term: &mut Terminal, text: &str) {
        term.feed(text.as_bytes());
    }

    fn row_text(line: &[Cell]) -> String {
        let mut out = String::new();
        for cell in line {
            match &cell.grapheme {
                Grapheme::Text(text) => out.push_str(text),
                Grapheme::Blank => out.push(' '),
                Grapheme::Tail => {}
            }
        }
        out.trim_end().to_owned()
    }

    fn grid_text(term: &Terminal) -> Vec<String> {
        term.grid().iter().map(|row| row_text(row)).collect()
    }

    fn row_at(term: &Terminal, row: usize) -> String {
        term.grid()
            .get(row)
            .map_or_else(String::new, |line| row_text(line))
    }

    #[test]
    fn print_text_and_cursor() {
        let mut term = new_term();
        feed(&mut term, "hello");
        assert_eq!(
            row_text(term.grid().first().map_or(&[], Vec::as_slice)),
            "hello"
        );
        assert_eq!(term.cursor(), (5, 0));
    }

    #[test]
    fn newline_and_carriage_return() {
        let mut term = new_term();
        feed(&mut term, "ab\ncd\rX");
        assert_eq!(row_at(&term, 0), "ab");
        assert_eq!(row_at(&term, 1), "Xd");
        assert_eq!(term.cursor(), (1, 1));
    }

    #[test]
    fn backspace_and_tab() {
        let mut term = new_term();
        feed(&mut term, "ab\x08X");
        assert_eq!(row_at(&term, 0), "aX");
        let mut term = new_term();
        feed(&mut term, "\tx");
        assert_eq!(term.cursor(), (9, 0));
        assert_eq!(row_at(&term, 0), "        x");
    }

    #[test]
    fn deferred_wrap_moves_on_next_print() {
        let mut term = Terminal::new(4, 3);
        feed(&mut term, "abcd");
        assert_eq!(term.cursor(), (3, 0));
        feed(&mut term, "e");
        assert_eq!(row_at(&term, 0), "abcd");
        assert_eq!(row_at(&term, 1), "e");
        assert_eq!(term.cursor(), (1, 1));
    }

    #[test]
    fn wide_graphemes_reserve_a_tail() {
        let mut term = Terminal::new(4, 2);
        feed(&mut term, "界a");
        assert_eq!(
            term.cell_at(0, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Text(CompactString::from("界")))
        );
        assert_eq!(
            term.cell_at(1, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Tail)
        );
        assert_eq!(
            term.cell_at(2, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Text(CompactString::from("a")))
        );
        assert_eq!(term.cursor(), (3, 0));
    }

    #[test]
    fn combining_chars_attach_to_the_previous_cell() {
        let mut term = new_term();
        feed(&mut term, "e\u{0301}");
        assert_eq!(
            term.cell_at(0, 0).map(|c| c.grapheme.clone()),
            Some(Grapheme::Text(CompactString::from("e\u{0301}")))
        );
    }

    #[test]
    fn scroll_into_history() {
        let mut term = Terminal::new(10, 3);
        feed(&mut term, "one\ntwo\nthree\nfour");
        assert_eq!(grid_text(&term), vec!["two", "three", "four"]);
        assert_eq!(term.history.len(), 1);
        let oldest = term.history.front().map(|row| row_text(row));
        assert_eq!(oldest.as_deref(), Some("one"));
    }

    #[test]
    fn scrollback_viewport_navigation() {
        let mut term = Terminal::new(10, 3);
        feed(&mut term, "one\ntwo\nthree");
        assert_eq!(grid_text(&term), vec!["one", "two", "three"]);
        term.scroll_up(10);
        // Everything fits, so the viewport stays at the bottom.
        assert!(term.at_bottom());
        feed(&mut term, "\nfour");
        assert_eq!(grid_text(&term), vec!["two", "three", "four"]);
        term.scroll_up(5);
        assert!(!term.at_bottom());
        let lines: Vec<String> = term.viewport(3).iter().map(|row| row_text(row)).collect();
        assert_eq!(lines, vec!["one", "two", "three"]);
        term.scroll_to_bottom();
        assert!(term.at_bottom());
        let lines: Vec<String> = term.viewport(3).iter().map(|row| row_text(row)).collect();
        assert_eq!(lines, vec!["two", "three", "four"]);
    }

    #[test]
    fn cursor_movement() {
        let mut term = new_term();
        feed(&mut term, "\x1b[3;5H");
        assert_eq!(term.cursor(), (4, 2));
        feed(&mut term, "\x1b[2A");
        assert_eq!(term.cursor(), (4, 0));
        feed(&mut term, "\x1b[1B\x1b[3C");
        assert_eq!(term.cursor(), (7, 1));
        feed(&mut term, "\x1b[2D");
        assert_eq!(term.cursor(), (5, 1));
        feed(&mut term, "\x1b[G");
        assert_eq!(term.cursor(), (0, 1));
        feed(&mut term, "\x1b[4d");
        assert_eq!(term.cursor(), (0, 3));
        feed(&mut term, "\x1b[99;99H");
        assert_eq!(term.cursor(), (19, 4));
    }

    #[test]
    fn origin_mode_is_relative_to_the_region() {
        let mut term = new_term();
        feed(&mut term, "\x1b[3;5r");
        assert_eq!(term.cursor(), (0, 0));
        feed(&mut term, "\x1b[?6h\x1b[1;1H");
        assert_eq!(term.cursor(), (0, 2));
        feed(&mut term, "\x1b[2;1H");
        assert_eq!(term.cursor(), (0, 3));
        feed(&mut term, "\x1b[99;1H");
        assert_eq!(term.cursor(), (0, 4));
    }

    #[test]
    fn erase_line_variants() {
        let mut term = new_term();
        feed(&mut term, "abcdef\x1b[3D\x1b[K");
        assert_eq!(row_at(&term, 0), "abc");
        let mut term = new_term();
        feed(&mut term, "abcdef\x1b[4D\x1b[1K");
        assert_eq!(row_at(&term, 0), "   def");
    }

    #[test]
    fn erase_display_variants() {
        let mut term = new_term();
        feed(&mut term, "one\ntwo\nthree");
        feed(&mut term, "\x1b[0J");
        assert_eq!(grid_text(&term), vec!["one", "two", "three", "", ""]);
        let mut term = new_term();
        feed(&mut term, "one\ntwo\n");
        feed(&mut term, "\x1b[2J");
        assert_eq!(grid_text(&term), vec!["", "", "", "", ""]);
    }

    #[test]
    fn insert_and_delete_lines() {
        let mut term = Terminal::new(6, 3);
        feed(&mut term, "aaa\nbbb\nccc");
        feed(&mut term, "\x1b[1;1H\x1b[1L");
        assert_eq!(grid_text(&term), vec!["", "aaa", "bbb"]);
        feed(&mut term, "\x1b[1M");
        assert_eq!(grid_text(&term), vec!["aaa", "bbb", ""]);
    }

    #[test]
    fn insert_and_delete_chars() {
        let mut term = Terminal::new(8, 1);
        feed(&mut term, "abcdef");
        feed(&mut term, "\x1b[1;3H\x1b[2@");
        assert_eq!(row_at(&term, 0), "ab  cdef");
        feed(&mut term, "\x1b[1;1H\x1b[2P");
        assert_eq!(row_at(&term, 0), "  cdef");
    }

    #[test]
    fn erase_chars_does_not_move_the_cursor() {
        let mut term = Terminal::new(8, 1);
        feed(&mut term, "abcdef\x1b[1;3H\x1b[2X");
        assert_eq!(row_at(&term, 0), "ab  ef");
        assert_eq!(term.cursor(), (2, 0));
    }

    #[test]
    fn scroll_region_keeps_lines_outside_it() {
        let mut term = Terminal::new(6, 4);
        feed(&mut term, "\x1b[1;3r");
        feed(&mut term, "\x1b[4;1Hfooter");
        feed(&mut term, "\x1b[1;1Ha\nb\nc\n");
        assert_eq!(grid_text(&term), vec!["b", "c", "", "footer"]);
    }

    #[test]
    fn reverse_index_at_the_top_scrolls_down() {
        let mut term = Terminal::new(6, 3);
        feed(&mut term, "aaa\nbbb");
        feed(&mut term, "\x1b[1;1H\x1bM");
        assert_eq!(grid_text(&term), vec!["", "aaa", "bbb"]);
        assert_eq!(term.cursor(), (0, 0));
        feed(&mut term, "\x1b[2;1H\x1bM");
        assert_eq!(term.cursor(), (0, 0));
    }

    #[test]
    fn sgr_colors_and_attributes() {
        let mut term = new_term();
        feed(&mut term, "\x1b[1;31mX");
        let cell = term.cell_at(0, 0).map(|c| c.style);
        assert_eq!(cell.map(|s| s.attrs.contains(Attrs::BOLD)), Some(true));
        assert_eq!(cell.map(|s| s.fg), Some(Color::Indexed(1)));
        feed(&mut term, "\x1b[0m\x1b[42mY");
        let cell = term.cell_at(1, 0).map(|c| c.style);
        assert_eq!(cell.map(|s| s.attrs.contains(Attrs::BOLD)), Some(false));
        assert_eq!(cell.map(|s| s.bg), Some(Color::Indexed(2)));
    }

    #[test]
    fn sgr_extended_colors() {
        let mut term = new_term();
        feed(&mut term, "\x1b[38;5;196mX\x1b[38;2;1;2;3mY");
        assert_eq!(
            term.cell_at(0, 0).map(|c| c.style.fg),
            Some(Color::Indexed(196))
        );
        assert_eq!(
            term.cell_at(1, 0).map(|c| c.style.fg),
            Some(Color::Rgb(1, 2, 3))
        );
        let mut term = new_term();
        feed(&mut term, "\x1b[38:5:22mZ");
        assert_eq!(
            term.cell_at(0, 0).map(|c| c.style.fg),
            Some(Color::Indexed(22))
        );
    }

    #[test]
    fn alt_screen_switches_and_restores() {
        let mut term = new_term();
        feed(&mut term, "main");
        feed(&mut term, "\x1b[?1049h");
        assert_eq!(grid_text(&term), vec!["", "", "", "", ""]);
        feed(&mut term, "alt");
        assert_eq!(row_at(&term, 0), "alt");
        feed(&mut term, "\x1b[?1049l");
        assert_eq!(row_at(&term, 0), "main");
        assert_eq!(term.cursor(), (4, 0));
    }

    #[test]
    fn cursor_save_and_restore() {
        let mut term = new_term();
        feed(&mut term, "ab\x1b7");
        feed(&mut term, "\x1b[3;4H\x1b8");
        assert_eq!(term.cursor(), (2, 0));
        feed(&mut term, "\x1b[5;5H\x1b7\x1b[1;1H\x1b8");
        assert_eq!(term.cursor(), (4, 4));
    }

    #[test]
    fn dsr_and_da_replies() {
        let mut term = new_term();
        feed(&mut term, "\x1b[3;5H\x1b[6n");
        assert_eq!(term.take_responses(), vec![String::from("\x1b[3;5R")]);
        feed(&mut term, "\x1b[5n");
        assert_eq!(term.take_responses(), vec![String::from("\x1b[0n")]);
        feed(&mut term, "\x1b[c");
        assert_eq!(term.take_responses(), vec![String::from("\x1b[?62;1;6c")]);
    }

    #[test]
    fn osc_title_and_cwd() {
        let mut term = new_term();
        feed(&mut term, "\x1b]0;my title\x07");
        assert_eq!(term.title(), Some("my title"));
        feed(&mut term, "\x1b]7;file://host/home/christian\x1b\\");
        assert_eq!(term.cwd(), Some("/home/christian"));
    }

    #[test]
    fn osc52_sets_the_clipboard() {
        let mut term = new_term();
        // base64("hi") = "aGk="
        feed(&mut term, "\x1b]52;c;aGk=\x07");
        assert_eq!(term.take_clipboard().as_deref(), Some("hi"));
        assert_eq!(term.take_clipboard(), None);
    }

    #[test]
    fn base64_decode_round_trips() {
        assert_eq!(base64_decode(b"aGVsbG8=").as_deref(), Some("hello"));
        assert_eq!(base64_decode(b"aGkh").as_deref(), Some("hi!"));
        assert_eq!(base64_decode(b"!!!!"), None);
    }

    #[test]
    fn osc133_prompt_mark() {
        let mut term = new_term();
        feed(&mut term, "prompt\x1b]133;A\x07more");
        assert_eq!(term.prompt_mark(), Some(0));
    }

    #[test]
    fn resize_shrink_moves_overflow_to_history() {
        let mut term = Terminal::new(6, 4);
        feed(&mut term, "a\nb\nc\nd");
        term.resize(6, 2);
        assert_eq!(grid_text(&term), vec!["c", "d"]);
        assert_eq!(term.history.len(), 2);
    }

    #[test]
    fn resize_grow_pads_on_top() {
        let mut term = Terminal::new(6, 2);
        feed(&mut term, "a\nb");
        term.resize(8, 4);
        assert_eq!(grid_text(&term), vec!["", "", "a", "b"]);
        assert_eq!(term.width(), 8);
    }

    #[test]
    fn modes_report_back() {
        let mut term = new_term();
        assert!(!term.bracketed_paste());
        assert!(term.cursor_visible());
        feed(&mut term, "\x1b[?2004h\x1b[?25l");
        assert!(term.bracketed_paste());
        assert!(!term.cursor_visible());
        feed(&mut term, "\x1b[?2004l\x1b[?25h");
        assert!(!term.bracketed_paste());
        assert!(term.cursor_visible());
    }

    #[test]
    fn autowrap_off_overwrites_at_the_margin() {
        let mut term = Terminal::new(4, 2);
        feed(&mut term, "\x1b[?7l");
        feed(&mut term, "abcdef");
        assert_eq!(row_at(&term, 0), "abcf");
        assert_eq!(term.cursor(), (3, 0));
    }

    #[test]
    fn ris_resets_everything() {
        let mut term = new_term();
        feed(&mut term, "\x1b[1;31mhello");
        feed(&mut term, "\nworld");
        feed(&mut term, "\x1bc");
        assert_eq!(grid_text(&term), vec!["", "", "", "", ""]);
        assert_eq!(term.cursor(), (0, 0));
        feed(&mut term, "x");
        assert_eq!(term.cell_at(0, 0).map(|c| c.style.fg), Some(Color::Default));
    }

    #[test]
    fn viewport_is_short_when_the_grid_is_shorter() {
        let term = Terminal::new(4, 2);
        assert_eq!(term.viewport(10).len(), 2);
    }

    #[test]
    fn encode_plain_and_modified_keys() {
        let plain = KeyPress::new(Key::Char('a'), Mods::NONE);
        assert_eq!(encode_key(plain), Some(vec![b'a']));
        let ctrl_c = KeyPress::ctrl(Key::Char('c'));
        assert_eq!(encode_key(ctrl_c), Some(vec![0x03]));
        let ctrl_bracket = KeyPress::ctrl(Key::Char('['));
        assert_eq!(encode_key(ctrl_bracket), Some(vec![0x1b]));
        let enter = KeyPress::new(Key::Enter, Mods::NONE);
        assert_eq!(encode_key(enter), Some(vec![b'\r']));
        let up = KeyPress::new(Key::Up, Mods::NONE);
        assert_eq!(encode_key(up), Some(vec![0x1b, b'[', b'A']));
        let shift_up = KeyPress::new(Key::Up, Mods::SHIFT);
        assert_eq!(
            encode_key(shift_up),
            Some(vec![0x1b, b'[', b'1', b';', b'2', b'A'])
        );
        let alt_x = KeyPress::new(Key::Char('x'), Mods::ALT);
        assert_eq!(encode_key(alt_x), Some(vec![0x1b, b'x']));
        let f1 = KeyPress::new(Key::F(1), Mods::NONE);
        assert_eq!(encode_key(f1), Some(vec![0x1b, b'O', b'P']));
        let f5 = KeyPress::new(Key::F(5), Mods::NONE);
        assert_eq!(encode_key(f5), Some(vec![0x1b, b'[', b'1', b'5', b'~']));
        let backspace = KeyPress::new(Key::Backspace, Mods::NONE);
        assert_eq!(encode_key(backspace), Some(vec![0x7f]));
        let null = KeyPress::new(Key::Null, Mods::NONE);
        assert_eq!(encode_key(null), None);
        let ctrl_unknown = KeyPress::ctrl(Key::Char(';'));
        assert_eq!(encode_key(ctrl_unknown), None);
    }
}
