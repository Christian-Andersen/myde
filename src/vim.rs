//! Faithful-ish vim editing: modes, motions as ranges, operators, registers.
//!
//! Free functions over [`Editor`] because `multiple_inherent_impl` keeps the
//! editor in a single impl block.

use crate::app::Editor;
use crate::buffer::Buffer;
use crate::command::Command;
use crate::key::{Key, KeyPress, Mods};
use crate::layout;
use crate::prompt::Kind;
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Which operator is waiting for a motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operator {
    Delete,
    Change,
    Yank,
}

/// The editing mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Normal,
    Insert,
    Replace,
    VisualChar,
    VisualLine,
    Operator(Operator),
    /// Terminal pane: all keys go to the pty except the leader `C-\`.
    Terminal,
}

impl Mode {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Insert => "INSERT",
            Self::Replace => "REPLACE",
            Self::VisualChar | Self::VisualLine => "VISUAL",
            Self::Operator(Operator::Delete) => "DELETE",
            Self::Operator(Operator::Change) => "CHANGE",
            Self::Operator(Operator::Yank) => "YANK",
            Self::Terminal => "TERMINAL",
        }
    }
}

/// A yank/delete destination.
#[derive(Clone, Debug, Default)]
pub(crate) struct Register {
    pub(crate) text: String,
    pub(crate) linewise: bool,
}

/// Unnamed and `a-z` registers. `+`/`*` read the unnamed register; yanks also
/// go to the system clipboard via OSC 52.
#[derive(Clone, Debug, Default)]
pub(crate) struct Registers {
    pub(crate) unnamed: Register,
    pub(crate) named: BTreeMap<char, Register>,
}

impl Registers {
    pub(crate) fn write(&mut self, name: Option<char>, text: String, linewise: bool) {
        let register = Register { text, linewise };
        match name {
            Some('_') => return,
            Some(c) => {
                self.named.insert(c.to_ascii_lowercase(), register.clone());
            }
            None => {}
        }
        self.unnamed = register;
    }

    pub(crate) fn read(&self, name: Option<char>) -> Register {
        match name {
            Some('_') => Register::default(),
            Some(c) => self
                .named
                .get(&c.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| self.unnamed.clone()),
            None => self.unnamed.clone(),
        }
    }
}

/// Keys collected for the command currently in progress, used by `.`.
#[derive(Clone, Debug, Default)]
pub(crate) struct Recording {
    pub(crate) keys: Vec<KeyPress>,
    /// Buffer generation when the command started; a change commits it.
    pub(crate) generation: u64,
}

impl Recording {
    const fn new(generation: u64) -> Self {
        Self {
            keys: Vec::new(),
            generation,
        }
    }
}

/// A key sequence waiting for its next key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pending {
    /// `"` waits for a register name.
    Register,
    /// `q` waits for the register to record the macro into.
    Record,
    /// `g` waits for its second key.
    G,
    /// `Ctrl-W` waits for its second key.
    Window,
    /// `>` or `<` waits for a motion or their own repeat.
    Shift(bool),
    /// `m`, `'`, or the grave accent.
    Mark(PendingMark),
    /// `@` waits for a macro register.
    Macro,
    /// `r` waits for the character to replace with.
    Replace,
    /// `f`, `t`, `F`, or `T` waits for the character to search for.
    Find(FindKind),
    /// `]` or `[` waits for the motion it applies to (`d`: diagnostics).
    Bracket(bool),
}

/// Which of `f`, `t`, `F`, and `T` was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindKind {
    Forward,
    Till,
    Backward,
    BackTill,
}

impl FindKind {
    const fn forward(self) -> bool {
        matches!(self, Self::Forward | Self::Till)
    }

    const fn till(self) -> bool {
        matches!(self, Self::Till | Self::BackTill)
    }
}

/// The last `f`/`t`/`F`/`T` search, repeated by `;` and `,`. The direction
/// stored here is the one the key pressed: `;` repeats it and `,` reverses
/// it, and neither overwrites it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FindState {
    pub(crate) c: char,
    pub(crate) forward: bool,
    pub(crate) till: bool,
    /// The character the last successful search matched; repeats scan past
    /// this position rather than the cursor.
    pub(crate) pos: usize,
}

/// What `m`, `'`, and the grave accent are waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingMark {
    Set,
    Quote,
    Grave,
}

/// How a motion's endpoint translates into a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MotionKind {
    Exclusive,
    Inclusive,
    Linewise,
}

/// A motion expressed independently of counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Motion {
    Left,
    Right,
    /// `w`, or `W` when `big` (a WORD: any non-whitespace run).
    WordForward(bool),
    /// `b`, or `B` when `big`.
    WordBack(bool),
    /// `e`, or `E` when `big`.
    WordEnd(bool),
    LineStart,
    LineFirst,
    LineEnd,
    Down,
    Up,
    Goto(usize),
    PageDown,
    PageUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Punct,
}

/// Dispatches one key according to the current mode, recording commands so
/// `.` can repeat them.
pub(crate) fn handle(ed: &mut Editor, key: KeyPress) {
    if ed.replaying {
        dispatch(ed, key);
        return;
    }
    if let Some(name) = ed.macro_recording {
        if key.key == Key::Char('q') && ed.mode == Mode::Normal {
            ed.macro_recording = None;
            ed.macros.insert(name, std::mem::take(&mut ed.macro_keys));
            ed.message_info(format!("recorded @{name}"));
            return;
        }
        ed.macro_keys.push(key);
    }
    if key.key == Key::Char('.') && ed.mode == Mode::Normal {
        repeat_last(ed);
        return;
    }
    let generation = ed.buffer().map_or(0, Buffer::generation);
    let mut record = ed
        .recording
        .take()
        .unwrap_or_else(|| Recording::new(generation));
    record.keys.push(key);
    dispatch(ed, key);
    if !command_finished(ed) {
        ed.recording = Some(record);
        return;
    }
    ed.recording = None;
    let changed = ed
        .buffer()
        .is_some_and(|buffer| buffer.generation() != record.generation);
    if changed && repeatable(&record) {
        ed.last_change = Some(record.keys);
    }
}

fn dispatch(ed: &mut Editor, key: KeyPress) {
    match ed.mode {
        Mode::Normal => handle_normal(ed, key),
        Mode::Insert | Mode::Replace => handle_insert(ed, key),
        Mode::VisualChar | Mode::VisualLine => handle_visual(ed, key),
        Mode::Operator(operator) => handle_operator(ed, operator, key),
        Mode::Terminal => {} // Handled in app.rs handle_key.
    }
}

/// True when no pending state survives, so the command is over.
fn command_finished(ed: &Editor) -> bool {
    ed.mode == Mode::Normal
        && ed.count.is_none()
        && ed.pending.is_none()
        && ed.textobj_inner.is_none()
}

/// Undo and redo are not changes worth repeating.
fn repeatable(record: &Recording) -> bool {
    let Some(first) = record.keys.first() else {
        return false;
    };
    !(first.key == Key::Char('u')
        || (first.key == Key::Char('r') && first.mods.contains(Mods::CTRL)))
}

/// Replays the last change: `.` in vim.
fn repeat_last(ed: &mut Editor) {
    let Some(sequence) = ed.last_change.clone() else {
        ed.message_error("E785: there is nothing to repeat");
        return;
    };
    reset_pending(ed);
    ed.replaying = true;
    for key in sequence {
        dispatch(ed, key);
    }
    ed.replaying = false;
}

/// Plays a macro back, `count` times.
fn play_macro(ed: &mut Editor, name: char, count: usize) {
    let Some(keys) = ed.macros.get(&name).cloned() else {
        ed.message_error(format!("E850: invalid register name: {name}"));
        return;
    };
    ed.last_macro = Some(name);
    for _ in 0..count.max(1) {
        ed.replaying = true;
        for key in &keys {
            dispatch(ed, *key);
        }
        ed.replaying = false;
    }
}

const fn reset_pending(ed: &mut Editor) {
    ed.mode = Mode::Normal;
    ed.count = None;
    ed.register = None;
    ed.pending = None;
    ed.textobj_inner = None;
    ed.visual_anchor = None;
}

#[expect(
    clippy::too_many_lines,
    reason = "one flat dispatch table is easier to audit than indirection"
)]
fn handle_normal(ed: &mut Editor, key: KeyPress) {
    // `r` and `f`-style motions take their argument literally, digits
    // included, so they are handled before counts accumulate.
    if ed.pending == Some(Pending::Replace) {
        ed.pending = None;
        let count = take_count(ed);
        if let Some(c) = replace_char_for(key) {
            replace_chars(ed, c, count);
        }
        return;
    }
    if let Some(Pending::Find(kind)) = ed.pending {
        ed.pending = None;
        let count = take_count(ed);
        if let Key::Char(c) = key.key {
            find_motion(ed, c, kind, count);
        }
        return;
    }
    if accumulate_count(ed, key) {
        return;
    }
    if ed.pending == Some(Pending::Register) {
        if let Key::Char(c) = key.key {
            ed.register = Some(c);
        }
        ed.pending = None;
        return;
    }
    if ed.pending == Some(Pending::Record) {
        // `q` waits for the register letter, like vim: `qq` records into q,
        // `qa` into a. Anything else cancels, as vim does.
        ed.pending = None;
        ed.count = None;
        if let Key::Char(c) = key.key
            && c.is_ascii_alphabetic()
        {
            ed.macro_recording = Some(c);
            ed.macro_keys = Vec::new();
            ed.message_info(format!("recording @{c}"));
        }
        return;
    }
    if let Some(Pending::Mark(pending)) = ed.pending {
        ed.pending = None;
        match pending {
            PendingMark::Set => {
                if let Key::Char(c) = key.key
                    && c.is_ascii_alphabetic()
                    && let Some(buffer) = ed.buffer()
                {
                    ed.marks.insert(c, buffer.cursor);
                }
            }
            PendingMark::Quote | PendingMark::Grave => {
                let exact = pending == PendingMark::Grave;
                match key.key {
                    Key::Char('\'' | '`') => {
                        if let Some(index) = ed.mark_prev {
                            jump_to_mark(ed, index, exact);
                        }
                    }
                    Key::Char(c) if c.is_ascii_alphabetic() => {
                        if let Some(index) = ed.marks.get(&c).copied() {
                            jump_to_mark(ed, index, exact);
                        }
                    }
                    Key::Char(_)
                    | Key::Enter
                    | Key::Esc
                    | Key::Tab
                    | Key::Backspace
                    | Key::Delete
                    | Key::Insert
                    | Key::Home
                    | Key::End
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Up
                    | Key::Down
                    | Key::Left
                    | Key::Right
                    | Key::F(_)
                    | Key::Null => {}
                }
            }
        }
        return;
    }
    if ed.pending == Some(Pending::Macro) {
        ed.pending = None;
        let count = take_count(ed);
        match key.key {
            Key::Char('@') => {
                if let Some(name) = ed.last_macro {
                    play_macro(ed, name, count);
                }
            }
            Key::Char(c) if c.is_ascii_alphabetic() => play_macro(ed, c, count),
            Key::Char(_)
            | Key::Enter
            | Key::Esc
            | Key::Tab
            | Key::Backspace
            | Key::Delete
            | Key::Insert
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::F(_)
            | Key::Null => {}
        }
        return;
    }
    if ed.pending == Some(Pending::G) {
        ed.pending = None;
        let count = take_count(ed);
        match key.key {
            Key::Char('g') => {
                let line = count.saturating_sub(1);
                goto_line(ed, line);
            }
            Key::Char('j') => move_screen(ed, true, count),
            Key::Char('k') => move_screen(ed, false, count),
            Key::Char('d') => ed.request_definition(),
            Key::Char('r') => ed.request_references(),
            Key::Char(_)
            | Key::Enter
            | Key::Esc
            | Key::Tab
            | Key::Backspace
            | Key::Delete
            | Key::Insert
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::F(_)
            | Key::Null => {}
        }
        return;
    }
    if ed.pending == Some(Pending::Window) {
        ed.pending = None;
        handle_window_key(ed, key);
        return;
    }
    if key.key == Key::Char('\'') {
        ed.pending = Some(Pending::Mark(PendingMark::Quote));
        return;
    }
    if key.key == Key::Char('`') {
        ed.pending = Some(Pending::Mark(PendingMark::Grave));
        return;
    }
    if key.key == Key::Char('m') {
        ed.pending = Some(Pending::Mark(PendingMark::Set));
        return;
    }
    if let Some(Pending::Shift(right)) = ed.pending {
        ed.pending = None;
        let count = take_count(ed);
        if key.key == Key::Char(if right { '>' } else { '<' }) {
            shift_lines(ed, right, count);
        } else if let Some(motion) = motion_for_key(key) {
            shift_motion(ed, right, motion, count);
        } else {
            ed.count = None;
        }
        return;
    }
    if let Some(Pending::Bracket(forward)) = ed.pending {
        ed.pending = None;
        ed.count = None;
        if key.key == Key::Char('d') {
            ed.diagnostic_jump(forward);
        }
        return;
    }
    if key.mods.contains(Mods::CTRL) && key.key == Key::Char('w') {
        ed.pending = Some(Pending::Window);
        return;
    }
    if key.mods.contains(Mods::ALT) && key.key == Key::Char('x') {
        ed.execute(Command::Palette);
        return;
    }

    let had_count = ed.count.is_some();
    let count = take_count(ed);
    match key.key {
        Key::Esc => {
            ed.count = None;
            ed.register = None;
            ed.message_clear();
        }
        Key::Char('h') | Key::Left => move_by(ed, Motion::Left, count),
        Key::Char('j') | Key::Down => move_by(ed, Motion::Down, count),
        Key::Char('k') | Key::Up => move_by(ed, Motion::Up, count),
        Key::Char('l') | Key::Right => move_by(ed, Motion::Right, count),
        Key::Char('w') => move_by(ed, Motion::WordForward(false), count),
        Key::Char('W') => move_by(ed, Motion::WordForward(true), count),
        Key::Char('b') => move_by(ed, Motion::WordBack(false), count),
        Key::Char('B') => move_by(ed, Motion::WordBack(true), count),
        Key::Char('e') => move_by(ed, Motion::WordEnd(false), count),
        Key::Char('E') => move_by(ed, Motion::WordEnd(true), count),
        Key::Char('0') | Key::Home => move_by(ed, Motion::LineStart, 1),
        Key::Char('^') => move_by(ed, Motion::LineFirst, 1),
        Key::Char('$') | Key::End => {
            if count > 1 {
                move_by(ed, Motion::Down, count - 1);
            }
            move_by(ed, Motion::LineEnd, 1);
        }
        Key::Char('G') => {
            let last = ed.buffer().map_or(0, Buffer::line_count).saturating_sub(1);
            let line = if had_count { count - 1 } else { last };
            goto_line(ed, line.min(last));
        }
        Key::Char('g') => {
            ed.pending = Some(Pending::G);
            ed.count = Some(u32::try_from(count).unwrap_or(u32::MAX));
        }
        Key::Enter => {
            // In a list buffer (`:grep` results, `:git` status) Enter jumps
            // to the target on the line (quickfix convention); elsewhere it
            // is the usual vim down-and-first-non-blank.
            if !ed.jump_from_list() {
                move_by(ed, Motion::Down, count);
                move_by(ed, Motion::LineFirst, 1);
            }
        }
        Key::PageDown => move_by(ed, Motion::PageDown, count),
        Key::PageUp => move_by(ed, Motion::PageUp, count),
        Key::Char('i') => start_insert(ed, false),
        Key::Char('a') => {
            if let Some(buffer) = ed.buffer_mut() {
                let line = buffer.line_of(buffer.cursor);
                let end = buffer.line_end(line);
                if buffer.cursor < end {
                    buffer.cursor += 1;
                }
            }
            start_insert(ed, false);
        }
        Key::Char('I') => {
            move_by(ed, Motion::LineFirst, 1);
            start_insert(ed, false);
        }
        Key::Char('A') => {
            if let Some(buffer) = ed.buffer_mut() {
                let line = buffer.line_of(buffer.cursor);
                buffer.cursor = buffer.line_end(line);
            }
            clear_desired(ed);
            start_insert(ed, false);
        }
        Key::Char('o') => open_line(ed, true),
        Key::Char('O') => open_line(ed, false),
        Key::Char('R') => start_insert(ed, true),
        Key::Char('x') | Key::Delete => delete_chars(ed, count, false),
        Key::Char('X') => delete_chars(ed, count, true),
        Key::Char('D') => delete_to_end(ed),
        Key::Char('C') => {
            delete_to_end(ed);
            start_insert(ed, false);
        }
        Key::Char('s') => {
            delete_chars(ed, count, false);
            start_insert(ed, false);
        }
        Key::Char('S') => linewise_operator(ed, Operator::Change, count),
        Key::Char('r') if !key.mods.contains(Mods::CTRL) => {
            ed.pending = Some(Pending::Replace);
            ed.count = (count > 1).then(|| u32::try_from(count).unwrap_or(u32::MAX));
        }
        Key::Char('f') => enter_find(ed, FindKind::Forward, count),
        Key::Char('t') => enter_find(ed, FindKind::Till, count),
        Key::Char('F') => enter_find(ed, FindKind::Backward, count),
        Key::Char('T') => enter_find(ed, FindKind::BackTill, count),
        Key::Char(';') => repeat_char_search(ed, false, count),
        Key::Char(',') => repeat_char_search(ed, true, count),
        Key::Char('d') => enter_operator(ed, Operator::Delete, count),
        Key::Char('c') => enter_operator(ed, Operator::Change, count),
        Key::Char('y') => enter_operator(ed, Operator::Yank, count),
        Key::Char('p') => paste(ed, true),
        Key::Char('P') => paste(ed, false),
        Key::Char('u') => {
            if let Some(buffer) = ed.buffer_mut() {
                buffer.undo();
            }
            clear_desired(ed);
        }
        Key::Char('r') if key.mods.contains(Mods::CTRL) => {
            if let Some(buffer) = ed.buffer_mut() {
                buffer.redo();
            }
            clear_desired(ed);
        }
        Key::Char('v') => enter_visual(ed, Mode::VisualChar),
        Key::Char('V') => enter_visual(ed, Mode::VisualLine),
        Key::Char('"') => ed.pending = Some(Pending::Register),
        Key::Char('q') => ed.pending = Some(Pending::Record),
        Key::Char('@') => {
            ed.pending = Some(Pending::Macro);
            ed.count = (count > 1).then(|| u32::try_from(count).unwrap_or(u32::MAX));
        }
        Key::Char(':') => ed.start_prompt(Kind::Ex),
        Key::Char('/') => ed.start_prompt(Kind::Search),
        Key::Char('n') => ed.search_next(true),
        Key::Char('N') => ed.search_next(false),
        Key::Char('J') => join_lines(ed, count),
        Key::Char('>') => {
            ed.pending = Some(Pending::Shift(true));
            ed.count = (count > 1).then(|| u32::try_from(count).unwrap_or(u32::MAX));
        }
        Key::Char('<') => {
            ed.pending = Some(Pending::Shift(false));
            ed.count = (count > 1).then(|| u32::try_from(count).unwrap_or(u32::MAX));
        }
        Key::Char(']') => ed.pending = Some(Pending::Bracket(true)),
        Key::Char('[') => ed.pending = Some(Pending::Bracket(false)),
        // Breakpoints are an editor-level convention (F9 in most IDEs),
        // not a vim motion.
        Key::F(9) => ed.toggle_breakpoint(),
        Key::Char(_) | Key::Tab | Key::Backspace | Key::Insert | Key::F(_) | Key::Null => {}
    }
}

fn handle_window_key(ed: &mut Editor, key: KeyPress) {
    match key.key {
        Key::Char('s') => ed.execute(Command::SplitRows),
        Key::Char('v') => ed.execute(Command::SplitCols),
        Key::Char('c') => ed.execute(Command::ClosePane),
        Key::Char('w') => ed.execute(Command::NextPane),
        Key::Char('h') | Key::Left => ed.focus_dir('h'),
        Key::Char('j') | Key::Down => ed.focus_dir('j'),
        Key::Char('k') | Key::Up => ed.focus_dir('k'),
        Key::Char('l') | Key::Right => ed.focus_dir('l'),
        Key::Char(_)
        | Key::Enter
        | Key::Esc
        | Key::Tab
        | Key::Backspace
        | Key::Delete
        | Key::Insert
        | Key::Home
        | Key::End
        | Key::PageUp
        | Key::PageDown
        | Key::F(_)
        | Key::Null => {}
    }
}

fn handle_insert(ed: &mut Editor, key: KeyPress) {
    let ctrl = key.mods.contains(Mods::CTRL);
    // While the completion popup is open it takes key precedence; a key it
    // does not consume dismisses the popup and falls through to insertion.
    if ed.completion.is_some() && completion_key(ed, key) {
        return;
    }
    // C-Space (crossterm parses NUL as Ctrl+Space) or C-n asks the server
    // for completions.
    if key.key == Key::Null || (ctrl && matches!(key.key, Key::Char(' ' | 'n'))) {
        ed.request_completion();
        return;
    }
    if key.key == Key::Esc {
        finish_insert(ed);
        return;
    }
    match key.key {
        Key::Char('r') if ctrl => {
            if let Some(buffer) = ed.buffer_mut() {
                buffer.redo();
            }
        }
        Key::Char(c) if !ctrl && !key.mods.contains(Mods::ALT) => insert_char(ed, c),
        Key::Enter => insert_newline(ed),
        Key::Tab => insert_tab(ed),
        Key::Backspace => backspace(ed),
        Key::Delete => {
            if let Some(buffer) = ed.buffer_mut() {
                let at = buffer.cursor;
                buffer.delete(at, at.saturating_add(1));
            }
        }
        Key::Left => move_insert(ed, Motion::Left),
        Key::Right => move_insert(ed, Motion::Right),
        Key::Up => move_insert(ed, Motion::Up),
        Key::Down => move_insert(ed, Motion::Down),
        Key::Home => move_insert(ed, Motion::LineStart),
        Key::End => move_insert(ed, Motion::LineEnd),
        Key::Char(_)
        | Key::Esc
        | Key::Insert
        | Key::PageUp
        | Key::PageDown
        | Key::F(_)
        | Key::Null => {}
    }
}

/// Handles a key while the completion popup is open. Returns true when the
/// key was consumed; false means the popup was dismissed and the key should
/// fall through to normal insert handling.
fn completion_key(ed: &mut Editor, key: KeyPress) -> bool {
    let ctrl = key.mods.contains(Mods::CTRL);
    let is_tab = key.key == Key::Tab;
    let next = (is_tab && !key.mods.contains(Mods::SHIFT))
        || key.key == Key::Down
        || (ctrl && key.key == Key::Char('n'));
    if next {
        ed.completion_next();
        return true;
    }
    let prev = (is_tab && key.mods.contains(Mods::SHIFT))
        || key.key == Key::Up
        || (ctrl && key.key == Key::Char('p'));
    if prev {
        ed.completion_prev();
        return true;
    }
    if key.key == Key::Enter || (ctrl && key.key == Key::Char('y')) {
        ed.completion_accept();
        return true;
    }
    if key.key == Key::Esc || (ctrl && matches!(key.key, Key::Char('g' | 'e'))) {
        ed.completion_dismiss();
        return true;
    }
    ed.completion_dismiss();
    false
}

fn handle_visual(ed: &mut Editor, key: KeyPress) {
    if let Some(Pending::Find(kind)) = ed.pending {
        ed.pending = None;
        let count = take_count(ed);
        if let Key::Char(c) = key.key {
            find_motion(ed, c, kind, count);
        }
        return;
    }
    if accumulate_count(ed, key) {
        return;
    }
    // `i`/`a` start a text object that re-selects the current selection,
    // like vim: `vi(` selects the inner parentheses, `vaW` the whole WORD.
    if matches!(key.key, Key::Char('i' | 'a')) && !key.mods.contains(Mods::CTRL) {
        ed.textobj_inner = Some(key.key == Key::Char('i'));
        return;
    }
    if let Some(inner) = ed.textobj_inner {
        ed.textobj_inner = None;
        let range = match key.key {
            Key::Char(object) => text_object(ed, inner, object),
            Key::Enter
            | Key::Esc
            | Key::Tab
            | Key::Backspace
            | Key::Delete
            | Key::Insert
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::F(_)
            | Key::Null => None,
        };
        if let Some((start, end)) = range {
            // The anchor stays at the range start; the cursor lands on its
            // last character, so selection() covers [start, end).
            ed.visual_anchor = Some(start);
            if let Some(buffer) = ed.buffer_mut() {
                buffer.cursor = end.saturating_sub(1);
            }
        }
        return;
    }
    let had_count = ed.count.is_some();
    let count = take_count(ed);
    match key.key {
        Key::Esc => exit_visual(ed),
        Key::Char('h') | Key::Left => move_by(ed, Motion::Left, count),
        Key::Char('j') | Key::Down => move_by(ed, Motion::Down, count),
        Key::Char('k') | Key::Up => move_by(ed, Motion::Up, count),
        Key::Char('l') | Key::Right => move_by(ed, Motion::Right, count),
        Key::Char('w') => move_by(ed, Motion::WordForward(false), count),
        Key::Char('W') => move_by(ed, Motion::WordForward(true), count),
        Key::Char('b') => move_by(ed, Motion::WordBack(false), count),
        Key::Char('B') => move_by(ed, Motion::WordBack(true), count),
        Key::Char('e') => move_by(ed, Motion::WordEnd(false), count),
        Key::Char('E') => move_by(ed, Motion::WordEnd(true), count),
        Key::Char('0') => move_by(ed, Motion::LineStart, 1),
        Key::Char('$') => move_by(ed, Motion::LineEnd, 1),
        Key::Char('G') => {
            let last = ed.buffer().map_or(0, Buffer::line_count).saturating_sub(1);
            let line = if had_count { count - 1 } else { last };
            goto_line(ed, line.min(last));
        }
        Key::Char('v') => {
            ed.mode = if ed.mode == Mode::VisualChar {
                Mode::VisualLine
            } else {
                Mode::VisualChar
            };
        }
        Key::Char('o') => swap_anchor(ed),
        Key::Char('d' | 'x') => apply_visual(ed, Operator::Delete),
        Key::Char('y') => apply_visual(ed, Operator::Yank),
        Key::Char('c') => apply_visual(ed, Operator::Change),
        Key::Char('>') => apply_shift_visual(ed, true),
        Key::Char('<') => apply_shift_visual(ed, false),
        Key::Char('f') => enter_find(ed, FindKind::Forward, count),
        Key::Char('t') => enter_find(ed, FindKind::Till, count),
        Key::Char('F') => enter_find(ed, FindKind::Backward, count),
        Key::Char('T') => enter_find(ed, FindKind::BackTill, count),
        Key::Char(';') => repeat_char_search(ed, false, count),
        Key::Char(',') => repeat_char_search(ed, true, count),
        Key::Char(_)
        | Key::Enter
        | Key::Tab
        | Key::Backspace
        | Key::Delete
        | Key::Insert
        | Key::Home
        | Key::End
        | Key::PageUp
        | Key::PageDown
        | Key::F(_)
        | Key::Null => {}
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one flat dispatch table is easier to audit than indirection"
)]
fn handle_operator(ed: &mut Editor, operator: Operator, key: KeyPress) {
    // The `f`-style character is literal, so it is handled before counts.
    if let Some(Pending::Find(kind)) = ed.pending {
        ed.pending = None;
        let count = take_count(ed);
        if let Key::Char(c) = key.key {
            let forward = kind.forward();
            let till = kind.till();
            let from = ed.buffer().map_or(0, |buffer| buffer.cursor);
            match find_operator(ed, c, forward, till, count, from, forward) {
                Some((start, end)) => apply_operator(ed, operator, start, end, false),
                None => cancel_operator(ed),
            }
        } else {
            cancel_operator(ed);
        }
        return;
    }
    if accumulate_count(ed, key) {
        return;
    }
    if ed.pending == Some(Pending::Register) {
        if let Key::Char(c) = key.key {
            ed.register = Some(c);
        }
        ed.pending = None;
        return;
    }
    if ed.pending == Some(Pending::G) {
        ed.pending = None;
        if key.key == Key::Char('g') {
            let count = take_count(ed);
            apply_motion_operator(ed, operator, Motion::Goto(0), count);
        } else {
            cancel_operator(ed);
        }
        return;
    }
    if let Some(inner) = ed.textobj_inner {
        ed.textobj_inner = None;
        if let Key::Char(object) = key.key {
            if let Some((start, end)) = text_object(ed, inner, object) {
                apply_operator(ed, operator, start, end, false);
            } else {
                cancel_operator(ed);
            }
        } else {
            cancel_operator(ed);
        }
        return;
    }

    let count = take_count(ed);
    if key.key == Key::Esc {
        cancel_operator(ed);
        return;
    }
    if key.key == Key::Char('"') {
        ed.pending = Some(Pending::Register);
        ed.count = Some(u32::try_from(count).unwrap_or(u32::MAX));
        ed.mode = Mode::Operator(operator);
        return;
    }
    match key.key {
        Key::Char('i') => {
            ed.textobj_inner = Some(true);
            ed.count = Some(u32::try_from(count).unwrap_or(u32::MAX));
            ed.mode = Mode::Operator(operator);
        }
        Key::Char('a') => {
            ed.textobj_inner = Some(false);
            ed.count = Some(u32::try_from(count).unwrap_or(u32::MAX));
            ed.mode = Mode::Operator(operator);
        }
        Key::Char('g') => {
            ed.pending = Some(Pending::G);
            ed.count = Some(u32::try_from(count).unwrap_or(u32::MAX));
        }
        Key::Char('d') if operator == Operator::Delete => {
            linewise_operator(ed, operator, count);
        }
        Key::Char('c') if operator == Operator::Change => {
            linewise_operator(ed, operator, count);
        }
        Key::Char('y') if operator == Operator::Yank => {
            linewise_operator(ed, operator, count);
        }
        Key::Char('f') => enter_find(ed, FindKind::Forward, count),
        Key::Char('t') => enter_find(ed, FindKind::Till, count),
        Key::Char('F') => enter_find(ed, FindKind::Backward, count),
        Key::Char('T') => enter_find(ed, FindKind::BackTill, count),
        Key::Char(';') => repeat_find_operator(ed, operator, false, count),
        Key::Char(',') => repeat_find_operator(ed, operator, true, count),
        Key::Char(_)
        | Key::Enter
        | Key::Esc
        | Key::Tab
        | Key::Backspace
        | Key::Delete
        | Key::Insert
        | Key::Home
        | Key::End
        | Key::PageUp
        | Key::PageDown
        | Key::Up
        | Key::Down
        | Key::Left
        | Key::Right
        | Key::F(_)
        | Key::Null => {
            if let Some(motion) = motion_for_key(key) {
                apply_motion_operator(ed, operator, motion, count);
            } else {
                cancel_operator(ed);
            }
        }
    }
}

const fn motion_for_key(key: KeyPress) -> Option<Motion> {
    match key.key {
        Key::Char('h') | Key::Left => Some(Motion::Left),
        Key::Char('j') | Key::Down => Some(Motion::Down),
        Key::Char('k') | Key::Up => Some(Motion::Up),
        Key::Char('l') | Key::Right => Some(Motion::Right),
        Key::Char('w') => Some(Motion::WordForward(false)),
        Key::Char('W') => Some(Motion::WordForward(true)),
        Key::Char('b') => Some(Motion::WordBack(false)),
        Key::Char('B') => Some(Motion::WordBack(true)),
        Key::Char('e') => Some(Motion::WordEnd(false)),
        Key::Char('E') => Some(Motion::WordEnd(true)),
        Key::Char('0') | Key::Home => Some(Motion::LineStart),
        Key::Char('^') => Some(Motion::LineFirst),
        Key::Char('$') | Key::End => Some(Motion::LineEnd),
        Key::Char('G') => Some(Motion::Goto(usize::MAX)),
        Key::Char(_)
        | Key::Enter
        | Key::Esc
        | Key::Tab
        | Key::Backspace
        | Key::Delete
        | Key::Insert
        | Key::PageUp
        | Key::PageDown
        | Key::F(_)
        | Key::Null => None,
    }
}

fn accumulate_count(ed: &mut Editor, key: KeyPress) -> bool {
    let Key::Char(c) = key.key else {
        return false;
    };
    if !c.is_ascii_digit() {
        return false;
    }
    if c == '0' && ed.count.is_none() {
        return false;
    }
    let digit = u32::from(c) - u32::from('0');
    let next = ed
        .count
        .unwrap_or(0)
        .saturating_mul(10)
        .saturating_add(digit);
    ed.count = Some(next.max(1));
    true
}

fn take_count(ed: &mut Editor) -> usize {
    let count = ed.count.take().unwrap_or(1);
    usize::try_from(count).unwrap_or(usize::MAX).max(1)
}

fn enter_operator(ed: &mut Editor, operator: Operator, count: usize) {
    ed.mode = Mode::Operator(operator);
    ed.count = (count > 1).then(|| u32::try_from(count).unwrap_or(u32::MAX));
}

const fn cancel_operator(ed: &mut Editor) {
    ed.mode = Mode::Normal;
    ed.count = None;
    ed.textobj_inner = None;
    ed.pending = None;
}

/// Jumps to a mark. The grave-accent form lands exactly; the quote form lands
/// on the line's first non-blank.
fn jump_to_mark(ed: &mut Editor, index: usize, exact: bool) {
    let target = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let last = buffer.len_chars().saturating_sub(1);
        let index = index.min(last);
        if exact {
            index
        } else {
            first_non_blank(buffer, buffer.line_of(index))
        }
    };
    let previous = ed.buffer().map(|buffer| buffer.cursor);
    if let Some(buffer) = ed.buffer_mut() {
        buffer.cursor = target;
    }
    ed.mark_prev = previous;
    clear_desired(ed);
}

fn enter_visual(ed: &mut Editor, mode: Mode) {
    ed.mode = mode;
    ed.count = None;
    ed.visual_anchor = ed.buffer().map(|buffer| buffer.cursor);
}

fn exit_visual(ed: &mut Editor) {
    ed.mode = Mode::Normal;
    ed.visual_anchor = None;
    if let Some(buffer) = ed.buffer_mut() {
        let line_start = buffer.line_start(buffer.line_of(buffer.cursor));
        if buffer.cursor > line_start {
            buffer.cursor -= 1;
        }
    }
    clear_desired(ed);
}

fn swap_anchor(ed: &mut Editor) {
    let cursor = ed.buffer().map(|buffer| buffer.cursor);
    if let (Some(anchor), Some(cursor)) = (ed.visual_anchor, cursor) {
        ed.visual_anchor = Some(cursor);
        if let Some(buffer) = ed.buffer_mut() {
            buffer.cursor = anchor;
        }
    }
}

fn start_insert(ed: &mut Editor, replacing: bool) {
    ed.mode = if replacing {
        Mode::Replace
    } else {
        Mode::Insert
    };
    ed.visual_anchor = None;
    ed.count = None;
    if let Some(buffer) = ed.buffer_mut() {
        buffer.begin_group();
    }
}

fn finish_insert(ed: &mut Editor) {
    ed.mode = Mode::Normal;
    if let Some(buffer) = ed.buffer_mut() {
        buffer.end_group();
        let line_start = buffer.line_start(buffer.line_of(buffer.cursor));
        if buffer.cursor > line_start {
            buffer.cursor -= 1;
        }
    }
    clear_desired(ed);
}

fn insert_char(ed: &mut Editor, c: char) {
    let mut encoded = [0_u8; 4];
    let text = c.encode_utf8(&mut encoded);
    let replacing = ed.mode == Mode::Replace;
    if let Some(buffer) = ed.buffer_mut() {
        let at = buffer.cursor;
        if replacing {
            let line_end = buffer.line_end(buffer.line_of(at));
            if at < line_end && buffer.char_at(at) != Some('\n') {
                buffer.replace(at, at.saturating_add(1), text);
                buffer.cursor = at.saturating_add(1);
                return;
            }
        }
        buffer.insert(at, text);
        buffer.cursor = at.saturating_add(1);
    }
}

fn insert_newline(ed: &mut Editor) {
    let autoindent = ed.config.options.autoindent;
    let indent = if autoindent {
        indent_of_current_line(ed)
    } else {
        String::new()
    };
    let mut text = String::with_capacity(indent.len() + 1);
    text.push('\n');
    text.push_str(&indent);
    if let Some(buffer) = ed.buffer_mut() {
        let at = buffer.cursor;
        buffer.insert(at, &text);
        buffer.cursor = at.saturating_add(text.chars().count());
    }
}

fn insert_tab(ed: &mut Editor) {
    let expand = ed.config.options.expandtab;
    if let Some(buffer) = ed.buffer_mut() {
        let at = buffer.cursor;
        if expand {
            let stop = buffer.tabstop.max(1);
            let column = buffer.column_at(at);
            let spaces = stop - column % stop;
            let text = " ".repeat(usize::from(spaces));
            buffer.insert(at, &text);
            buffer.cursor = at.saturating_add(usize::from(spaces));
        } else {
            buffer.insert(at, "\t");
            buffer.cursor = at.saturating_add(1);
        }
    }
}

fn backspace(ed: &mut Editor) {
    if let Some(buffer) = ed.buffer_mut() {
        let at = buffer.cursor;
        if at == 0 {
            return;
        }
        buffer.delete(at.saturating_sub(1), at);
        buffer.cursor = at.saturating_sub(1);
    }
}

fn indent_of_current_line(ed: &Editor) -> String {
    let Some(buffer) = ed.buffer() else {
        return String::new();
    };
    let line = buffer.line_of(buffer.cursor);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let mut chars = Vec::new();
    let mut index = start;
    while index < end {
        let Some(c) = buffer.char_at(index) else {
            break;
        };
        if c != ' ' && c != '\t' {
            break;
        }
        chars.push(c);
        index += 1;
    }
    chars.into_iter().collect()
}

fn move_insert(ed: &mut Editor, motion: Motion) {
    let count = 1;
    match motion {
        Motion::LineStart | Motion::LineEnd => {
            if let Some(buffer) = ed.buffer_mut() {
                let line = buffer.line_of(buffer.cursor);
                buffer.cursor = if motion == Motion::LineEnd {
                    buffer.line_end(line)
                } else {
                    buffer.line_start(line)
                };
            }
        }
        Motion::Up | Motion::Down => {
            // Keep the remembered (desired) column across vertical moves,
            // like vim: moving through shorter lines must not drift.
            let (line, desired) = {
                let Some(buffer) = ed.buffer() else {
                    return;
                };
                let desired = ed
                    .leaf()
                    .and_then(|leaf| leaf.desired)
                    .unwrap_or_else(|| buffer.column_at(buffer.cursor));
                (buffer.line_of(buffer.cursor), desired)
            };
            let target_line = {
                let Some(buffer) = ed.buffer() else {
                    return;
                };
                let last = buffer.line_count().saturating_sub(1);
                let target = if motion == Motion::Down {
                    line.saturating_add(count)
                } else {
                    line.saturating_sub(count)
                };
                target.min(last)
            };
            let index = {
                let Some(buffer) = ed.buffer() else {
                    return;
                };
                char_at_column(buffer, target_line, desired)
            };
            if let Some(buffer) = ed.buffer_mut() {
                buffer.cursor = index;
            }
            if let Some(leaf) = ed.leaf_mut() {
                leaf.desired = Some(desired);
            }
        }
        Motion::Left
        | Motion::Right
        | Motion::WordForward(_)
        | Motion::WordBack(_)
        | Motion::WordEnd(_)
        | Motion::LineFirst
        | Motion::Goto(_)
        | Motion::PageDown
        | Motion::PageUp => {
            move_by(ed, motion, count);
        }
    }
}

fn move_by(ed: &mut Editor, motion: Motion, count: usize) {
    match motion {
        Motion::Down | Motion::Up => vertical(ed, motion == Motion::Down, count),
        Motion::PageDown | Motion::PageUp => {
            let page = ed.page_lines().max(1);
            vertical(ed, motion == Motion::PageDown, page.saturating_mul(count));
        }
        Motion::Left
        | Motion::Right
        | Motion::WordForward(_)
        | Motion::WordBack(_)
        | Motion::WordEnd(_)
        | Motion::LineStart
        | Motion::LineFirst
        | Motion::LineEnd
        | Motion::Goto(_) => {
            let Some(buffer) = ed.buffer() else {
                return;
            };
            let (target, _kind) = motion_target(buffer, motion, count);
            if let Some(buffer) = ed.buffer_mut() {
                set_normal_cursor(buffer, target);
            }
            clear_desired(ed);
        }
    }
}

fn vertical(ed: &mut Editor, down: bool, count: usize) {
    let (line, desired) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let line = buffer.line_of(buffer.cursor);
        let desired = ed
            .leaf()
            .and_then(|leaf| leaf.desired)
            .unwrap_or_else(|| buffer.column_at(buffer.cursor));
        (line, desired)
    };
    let target_line = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let last = buffer.line_count().saturating_sub(1);
        let target = if down {
            line.saturating_add(count)
        } else {
            line.saturating_sub(count)
        };
        target.min(last)
    };
    let index = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        char_at_column(buffer, target_line, desired)
    };
    if let Some(buffer) = ed.buffer_mut() {
        buffer.cursor = index;
    }
    if let Some(leaf) = ed.leaf_mut() {
        leaf.desired = Some(desired);
    }
}

/// Moves by visual (wrapped) rows, keeping the screen column where it fits.
fn move_screen(ed: &mut Editor, down: bool, count: usize) {
    let (width, wrap) = ed.text_geometry();
    let target = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let line = buffer.line_of(buffer.cursor);
        let rows = layout::line_rows(buffer, line, width, wrap);
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        let (seg, column) = layout::row_of(buffer, line, buffer.cursor, width, wrap);
        let seg = if down {
            seg.saturating_add(count)
        } else {
            seg.saturating_sub(count)
        }
        .min(last);
        let Some(row) = rows.get(seg) else {
            return;
        };
        let text = buffer.line_text(line);
        let tabstop = buffer.tabstop.max(1);
        let offset = layout::offset_at_column(&text, column, tabstop);
        let width = row.end.saturating_sub(row.start).saturating_sub(1);
        row.start.saturating_add(offset.min(width))
    };
    if let Some(buffer) = ed.buffer_mut() {
        buffer.cursor = target;
    }
    clear_desired(ed);
}

fn goto_line(ed: &mut Editor, line: usize) {
    let first = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        first_non_blank(buffer, line.min(buffer.line_count().saturating_sub(1)))
    };
    if let Some(buffer) = ed.buffer_mut() {
        set_normal_cursor(buffer, first);
    }
    clear_desired(ed);
}

fn motion_target(buffer: &Buffer, motion: Motion, count: usize) -> (usize, MotionKind) {
    let cursor = buffer.cursor;
    let line = buffer.line_of(cursor);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let target = match motion {
        Motion::Left => cursor.saturating_sub(count).max(start),
        Motion::Right => cursor.saturating_add(count).min(end),
        Motion::WordForward(big) => word_forward(buffer, cursor, count, big),
        Motion::WordBack(big) => word_back(buffer, cursor, count, big),
        Motion::WordEnd(big) => word_end(buffer, cursor, count, big),
        Motion::LineStart => start,
        Motion::LineFirst => first_non_blank(buffer, line),
        Motion::LineEnd => end,
        Motion::Down | Motion::Up => {
            let last = buffer.line_count().saturating_sub(1);
            let target = if motion == Motion::Down {
                line.saturating_add(count)
            } else {
                line.saturating_sub(count)
            };
            return (buffer.line_start(target.min(last)), MotionKind::Linewise);
        }
        Motion::Goto(line_number) => {
            let last = buffer.line_count().saturating_sub(1);
            let target = if line_number == usize::MAX {
                last
            } else {
                line_number.min(last)
            };
            return (buffer.line_start(target), MotionKind::Linewise);
        }
        Motion::PageDown | Motion::PageUp => {
            let last = buffer.line_count().saturating_sub(1);
            let target = if motion == Motion::PageDown {
                line.saturating_add(count)
            } else {
                line.saturating_sub(count)
            };
            return (buffer.line_start(target.min(last)), MotionKind::Linewise);
        }
    };
    let kind = if matches!(motion, Motion::WordEnd(_)) {
        MotionKind::Inclusive
    } else {
        MotionKind::Exclusive
    };
    (target, kind)
}

fn apply_motion_operator(ed: &mut Editor, operator: Operator, motion: Motion, count: usize) {
    let (start, end, linewise) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let cursor = buffer.cursor;
        let (target, kind) = motion_target(buffer, motion, count);
        if kind == MotionKind::Linewise {
            let first = buffer.line_of(cursor.min(target));
            let last = buffer.line_of(cursor.max(target));
            let start = buffer.line_start(first);
            let end = if last + 1 < buffer.line_count() {
                buffer.line_start(last + 1)
            } else {
                buffer.len_chars()
            };
            (start, end, true)
        } else {
            let (start, mut end) = if target >= cursor {
                (cursor, target)
            } else {
                (target, cursor)
            };
            if kind == MotionKind::Inclusive {
                end = end.saturating_add(1).min(buffer.len_chars());
            }
            (start, end, false)
        }
    };
    apply_operator(ed, operator, start, end, linewise);
}

fn linewise_operator(ed: &mut Editor, operator: Operator, count: usize) {
    let (start, end, content_end) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let line = buffer.line_of(buffer.cursor);
        let last = line
            .saturating_add(count.saturating_sub(1))
            .min(buffer.line_count().saturating_sub(1));
        let start = buffer.line_start(line);
        let content_end = buffer.line_end(last);
        let end = if last + 1 < buffer.line_count() {
            buffer.line_start(last + 1)
        } else {
            buffer.len_chars()
        };
        (start, end, content_end)
    };
    if operator == Operator::Change {
        let text = ed
            .buffer()
            .map_or_default(|buffer| buffer.slice_text(start, content_end));
        store(ed, text, true, false);
        if let Some(buffer) = ed.buffer_mut() {
            buffer.delete(start, content_end);
            buffer.cursor = start;
        }
        start_insert(ed, false);
    } else {
        apply_operator(ed, operator, start, end, true);
    }
}

fn apply_operator(ed: &mut Editor, operator: Operator, start: usize, end: usize, linewise: bool) {
    if start >= end {
        cancel_operator(ed);
        return;
    }
    let Some(text) = ed.buffer().map(|buffer| buffer.slice_text(start, end)) else {
        return;
    };
    store(ed, text, linewise, operator == Operator::Yank);
    match operator {
        Operator::Yank => {
            if let Some(buffer) = ed.buffer_mut() {
                set_normal_cursor(buffer, start);
            }
            ed.mode = Mode::Normal;
            clear_desired(ed);
        }
        Operator::Delete => {
            if let Some(buffer) = ed.buffer_mut() {
                buffer.delete(start, end);
                let target = start.min(buffer.len_chars().saturating_sub(1));
                buffer.cursor = target;
            }
            ed.mode = Mode::Normal;
            clear_desired(ed);
        }
        Operator::Change => {
            if let Some(buffer) = ed.buffer_mut() {
                buffer.begin_group();
                buffer.delete(start, end);
                buffer.cursor = start.min(buffer.len_chars());
            }
            start_insert(ed, false);
        }
    }
}

fn apply_shift_visual(ed: &mut Editor, right: bool) {
    let Some(selection) = ed.selection() else {
        return;
    };
    let last_index = selection.end.saturating_sub(1);
    let (first, last) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        (buffer.line_of(selection.start), buffer.line_of(last_index))
    };
    ed.visual_anchor = None;
    ed.mode = Mode::Normal;
    shift_range(ed, right, first, last);
}

fn apply_visual(ed: &mut Editor, operator: Operator) {
    let Some(selection) = ed.selection() else {
        return;
    };
    let (start, end, linewise) = (selection.start, selection.end, selection.linewise);
    ed.visual_anchor = None;
    ed.mode = Mode::Normal;
    apply_operator(ed, operator, start, end, linewise);
}

pub(crate) fn store(ed: &mut Editor, text: String, linewise: bool, clipboard: bool) {
    let name = ed.register.take();
    ed.registers.write(name, text.clone(), linewise);
    if clipboard {
        ed.clipboard = Some(text);
    }
}

fn text_object(ed: &Editor, inner: bool, object: char) -> Option<(usize, usize)> {
    let buffer = ed.buffer()?;
    let cursor = buffer.cursor;
    match object {
        'w' => word_object(buffer, cursor, inner, false),
        'W' => word_object(buffer, cursor, inner, true),
        '"' => quoted_object(buffer, cursor, '"', inner),
        '\'' => quoted_object(buffer, cursor, '\'', inner),
        '`' => quoted_object(buffer, cursor, '`', inner),
        '(' | ')' | 'b' => bracket_object(buffer, cursor, '(', ')', inner),
        '[' => bracket_object(buffer, cursor, '[', ']', inner),
        '{' | 'B' => bracket_object(buffer, cursor, '{', '}', inner),
        '<' => bracket_object(buffer, cursor, '<', '>', inner),
        _ => None,
    }
}

fn word_object(buffer: &Buffer, cursor: usize, inner: bool, big: bool) -> Option<(usize, usize)> {
    let line = buffer.line_of(cursor);
    let line_start = buffer.line_start(line);
    let line_end = buffer.line_end(line);
    let class = class_at(buffer, cursor, big);
    let mut start = cursor.min(line_end.saturating_sub(1));
    let mut end = cursor.min(line_end.saturating_sub(1));
    while start > line_start && class_at(buffer, start.saturating_sub(1), big) == class {
        start -= 1;
    }
    while end + 1 < line_end && class_at(buffer, end + 1, big) == class {
        end += 1;
    }
    if end < line_end {
        end += 1;
    }
    if !inner {
        let mut trailing = end;
        while trailing < line_end && class_at(buffer, trailing, big) == Class::Space {
            trailing += 1;
        }
        if trailing > end {
            end = trailing;
        } else {
            while start > line_start && class_at(buffer, start - 1, big) == Class::Space {
                start -= 1;
            }
        }
    }
    (start < end).then_some((start, end))
}

fn quoted_object(
    buffer: &Buffer,
    cursor: usize,
    quote: char,
    inner: bool,
) -> Option<(usize, usize)> {
    let line = buffer.line_of(cursor);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let mut positions = Vec::new();
    let mut index = start;
    while index < end {
        if buffer.char_at(index) == Some(quote) {
            positions.push(index);
        }
        index += 1;
    }
    let pair = positions
        .as_chunks::<2>()
        .0
        .iter()
        .find(|&&[first, last]| first <= cursor && cursor <= last)?;
    let &[first, last] = pair;
    if inner {
        (first + 1 < last).then_some((first + 1, last))
    } else {
        Some((first, last + 1))
    }
}

fn bracket_object(
    buffer: &Buffer,
    cursor: usize,
    open: char,
    close: char,
    inner: bool,
) -> Option<(usize, usize)> {
    let line = buffer.line_of(cursor);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let mut stack: Vec<usize> = Vec::new();
    let mut index = start;
    while index < end {
        let Some(c) = buffer.char_at(index) else {
            break;
        };
        if c == open {
            stack.push(index);
        } else if c == close
            && let Some(open_index) = stack.pop()
            // The cursor may sit on the opening delimiter itself (vim's
            // `ci(` works from there), so `<=`, not `<`.
            && open_index <= cursor
            && cursor <= index
        {
            if inner {
                return (open_index < index).then_some((open_index + 1, index));
            }
            return Some((open_index, index + 1));
        }
        index += 1;
    }
    None
}

/// The character `r` replaces with: Enter becomes a line break and Tab a tab.
const fn replace_char_for(key: KeyPress) -> Option<char> {
    match key.key {
        Key::Char(c) => Some(c),
        Key::Enter => Some('\n'),
        Key::Tab => Some('\t'),
        Key::Esc
        | Key::Backspace
        | Key::Delete
        | Key::Insert
        | Key::Home
        | Key::End
        | Key::PageUp
        | Key::PageDown
        | Key::Up
        | Key::Down
        | Key::Left
        | Key::Right
        | Key::F(_)
        | Key::Null => None,
    }
}

/// `r{char}`: replaces `count` characters starting at the cursor. Vim does
/// nothing when the count reaches past the end of the line, and `r<CR>`
/// replaces the characters with a single line break.
fn replace_chars(ed: &mut Editor, c: char, count: usize) {
    let Some(buffer) = ed.buffer_mut() else {
        return;
    };
    let line = buffer.line_of(buffer.cursor);
    let start = buffer.cursor;
    let end = buffer.line_end(line);
    if start >= end || count > end - start {
        return;
    }
    let stop = start + count;
    buffer.begin_group();
    if c == '\n' {
        buffer.delete(start, stop);
        buffer.insert(start, "\n");
        buffer.cursor = start + 1;
    } else {
        let mut encoded = [0_u8; 4];
        let text = c.encode_utf8(&mut encoded);
        let mut at = start;
        while at < stop {
            buffer.replace(at, at + 1, text);
            at += 1;
        }
        buffer.cursor = stop - 1;
    }
    buffer.end_group();
    clear_desired(ed);
}

/// Finds the `count`-th occurrence of `c` strictly past `from` on its line,
/// returning the matched position and the cursor target after the till
/// offset.
fn find_occurrence(
    buffer: &Buffer,
    c: char,
    forward: bool,
    till: bool,
    count: usize,
    from: usize,
) -> Option<(usize, usize)> {
    let line = buffer.line_of(from);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let mut hits = 0_usize;
    if forward {
        for index in (from.saturating_add(1))..end {
            if buffer.char_at(index) == Some(c) {
                hits += 1;
                if hits == count {
                    return Some((index, if till { index - 1 } else { index }));
                }
            }
        }
    } else {
        for index in (start..from).rev() {
            if buffer.char_at(index) == Some(c) {
                hits += 1;
                if hits == count {
                    return Some((index, if till { index + 1 } else { index }));
                }
            }
        }
    }
    None
}

/// Enters the state where `f`, `t`, `F`, or `T` waits for its character.
fn enter_find(ed: &mut Editor, kind: FindKind, count: usize) {
    ed.pending = Some(Pending::Find(kind));
    ed.count = (count > 1).then(|| u32::try_from(count).unwrap_or(u32::MAX));
}

/// Moves the cursor to the `count`-th occurrence of `c` past it, applying the
/// till offset. Nothing moves when the search fails.
fn find_motion(ed: &mut Editor, c: char, kind: FindKind, count: usize) {
    let (forward, till) = (kind.forward(), kind.till());
    let found = ed
        .buffer()
        .and_then(|buffer| find_occurrence(buffer, c, forward, till, count, buffer.cursor));
    let Some((pos, target)) = found else {
        return;
    };
    ed.last_find = Some(FindState {
        c,
        forward,
        till,
        pos,
    });
    if let Some(buffer) = ed.buffer_mut() {
        buffer.cursor = target;
    }
    clear_desired(ed);
}

/// `;` repeats the last `f`-style search, `,` reverses its direction. Repeats
/// scan past the character the last search matched, not the cursor.
fn repeat_char_search(ed: &mut Editor, comma: bool, count: usize) {
    let Some(state) = ed.last_find else {
        return;
    };
    let forward = if comma { !state.forward } else { state.forward };
    let found = ed
        .buffer()
        .and_then(|buffer| find_occurrence(buffer, state.c, forward, state.till, count, state.pos));
    let Some((pos, target)) = found else {
        return;
    };
    ed.last_find = Some(FindState {
        c: state.c,
        forward: state.forward,
        till: state.till,
        pos,
    });
    if let Some(buffer) = ed.buffer_mut() {
        buffer.cursor = target;
    }
    clear_desired(ed);
}

/// Runs an `f`-style search for an operator and returns the charwise range it
/// covers: from the cursor through the matched character, stopping before it
/// for the till forms. `store_forward` is the direction kept for `;`/`,`
/// repeats, which differs from the search direction for `,`.
fn find_operator(
    ed: &mut Editor,
    c: char,
    forward: bool,
    till: bool,
    count: usize,
    from: usize,
    store_forward: bool,
) -> Option<(usize, usize)> {
    let cursor = ed.buffer().map_or(0, |buffer| buffer.cursor);
    let (pos, _) = {
        let buffer = ed.buffer()?;
        find_occurrence(buffer, c, forward, till, count, from)?
    };
    ed.last_find = Some(FindState {
        c,
        forward: store_forward,
        till,
        pos,
    });
    if forward {
        let end = if till { pos } else { pos.saturating_add(1) };
        Some((cursor.min(end), end))
    } else {
        let start = if till { pos.saturating_add(1) } else { pos };
        Some((start, cursor.saturating_add(1)))
    }
}

/// `;` and `,` as operator motions: repeat the last `f`-style search.
fn repeat_find_operator(ed: &mut Editor, operator: Operator, comma: bool, count: usize) {
    let Some(state) = ed.last_find else {
        cancel_operator(ed);
        return;
    };
    let forward = if comma { !state.forward } else { state.forward };
    match find_operator(
        ed,
        state.c,
        forward,
        state.till,
        count,
        state.pos,
        state.forward,
    ) {
        Some((start, end)) => apply_operator(ed, operator, start, end, false),
        None => cancel_operator(ed),
    }
}

fn delete_chars(ed: &mut Editor, count: usize, backwards: bool) {
    let (start, end) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let cursor = buffer.cursor;
        let line = buffer.line_of(cursor);
        let line_start = buffer.line_start(line);
        let line_end = buffer.line_end(line);
        if backwards {
            if cursor <= line_start {
                return;
            }
            (cursor.saturating_sub(count).max(line_start), cursor)
        } else {
            if cursor >= line_end {
                return;
            }
            (cursor, cursor.saturating_add(count).min(line_end))
        }
    };
    let Some(text) = ed.buffer().map(|buffer| buffer.slice_text(start, end)) else {
        return;
    };
    store(ed, text, false, false);
    if let Some(buffer) = ed.buffer_mut() {
        buffer.delete(start, end);
        buffer.cursor = start.min(buffer.len_chars());
    }
}

fn delete_to_end(ed: &mut Editor) {
    let (start, end) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let line = buffer.line_of(buffer.cursor);
        (buffer.cursor, buffer.line_end(line))
    };
    if start >= end {
        return;
    }
    let Some(text) = ed.buffer().map(|buffer| buffer.slice_text(start, end)) else {
        return;
    };
    store(ed, text, false, false);
    if let Some(buffer) = ed.buffer_mut() {
        buffer.delete(start, end);
        buffer.cursor = start.min(buffer.len_chars());
    }
}

fn open_line(ed: &mut Editor, below: bool) {
    let indent = if ed.config.options.autoindent {
        indent_of_current_line(ed)
    } else {
        String::new()
    };
    let indent_len = indent.chars().count();
    let Some((at, text, cursor)) = ed.buffer().map(|buffer| {
        let line = buffer.line_of(buffer.cursor);
        if below {
            let end = buffer.line_end(line);
            let at = if end < buffer.len_chars() {
                end + 1
            } else {
                buffer.len_chars()
            };
            let mut text = String::with_capacity(indent_len + 1);
            let has_next_line = at < buffer.len_chars()
                || (at > 0 && buffer.char_at(at.saturating_sub(1)) == Some('\n'));
            if has_next_line {
                text.push_str(&indent);
                text.push('\n');
                (at, text, at + indent_len)
            } else {
                text.push('\n');
                text.push_str(&indent);
                (at, text, at + 1 + indent_len)
            }
        } else {
            let at = buffer.line_start(line);
            let mut text = String::with_capacity(indent_len + 1);
            text.push_str(&indent);
            text.push('\n');
            (at, text, at + indent_len)
        }
    }) else {
        return;
    };
    if let Some(buffer) = ed.buffer_mut() {
        buffer.begin_group();
        buffer.insert(at, &text);
        buffer.cursor = cursor;
    }
    start_insert(ed, false);
}

fn paste(ed: &mut Editor, after: bool) {
    let register = ed.registers.read(ed.register.take());
    if register.text.is_empty() {
        return;
    }
    if register.linewise {
        paste_linewise(ed, &register.text, after);
    } else {
        paste_charwise(ed, &register.text, after);
    }
}

fn paste_linewise(ed: &mut Editor, text: &str, after: bool) {
    let Some(buffer) = ed.buffer_mut() else {
        return;
    };
    let line = buffer.line_of(buffer.cursor);
    let target_line = if after { line + 1 } else { line };
    let at = if target_line < buffer.line_count() {
        buffer.line_start(target_line)
    } else {
        buffer.len_chars()
    };
    let mut payload = String::from(text);
    if !payload.ends_with('\n') {
        payload.push('\n');
    }
    let needs_leading_newline =
        at == buffer.len_chars() && at > 0 && buffer.char_at(at.saturating_sub(1)) != Some('\n');
    let cursor = if needs_leading_newline { at + 1 } else { at };
    if needs_leading_newline {
        payload.insert(0, '\n');
    }
    buffer.insert(at, &payload);
    buffer.cursor = cursor.min(buffer.len_chars());
    clear_desired(ed);
}

fn paste_charwise(ed: &mut Editor, text: &str, after: bool) {
    let Some(buffer) = ed.buffer_mut() else {
        return;
    };
    let cursor = buffer.cursor;
    let line = buffer.line_of(cursor);
    let line_end = buffer.line_end(line);
    let at = if after && cursor < line_end {
        cursor + 1
    } else {
        cursor
    };
    buffer.insert(at, text);
    let length = text.chars().count();
    buffer.cursor = at + length.saturating_sub(1);
    clear_desired(ed);
}

fn join_lines(ed: &mut Editor, count: usize) {
    let Some(buffer) = ed.buffer_mut() else {
        return;
    };
    let line = buffer.line_of(buffer.cursor);
    if line + 1 >= buffer.line_count() {
        return;
    }
    // `N J` folds N lines together, and a bare `J` behaves as two.
    let joins = count.max(2).saturating_sub(1);
    buffer.begin_group();
    for _ in 0..joins {
        let line = buffer.line_of(buffer.cursor);
        if line + 1 >= buffer.line_count() {
            break;
        }
        let newline = buffer.line_end(line);
        if buffer.char_at(newline) != Some('\n') {
            break;
        }
        let next_end = buffer.line_end(line + 1);
        let mut content = newline + 1;
        while content < next_end && matches!(buffer.char_at(content), Some(' ' | '\t')) {
            content += 1;
        }
        buffer.delete(newline, content);
        if next_end > content {
            buffer.insert(newline, " ");
        }
        buffer.cursor = newline;
    }
    buffer.end_group();
    clear_desired(ed);
}

fn shift_lines(ed: &mut Editor, right: bool, count: usize) {
    let (first, last) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let line = buffer.line_of(buffer.cursor);
        let last = line
            .saturating_add(count.saturating_sub(1))
            .min(buffer.line_count().saturating_sub(1));
        (line, last)
    };
    shift_range(ed, right, first, last);
}

fn shift_motion(ed: &mut Editor, right: bool, motion: Motion, count: usize) {
    let (first, last) = {
        let Some(buffer) = ed.buffer() else {
            return;
        };
        let cursor = buffer.cursor;
        let (target, kind) = motion_target(buffer, motion, count);
        let lower = cursor.min(target);
        let upper = cursor.max(target);
        let first = buffer.line_of(lower);
        let last = match kind {
            MotionKind::Linewise | MotionKind::Inclusive => buffer.line_of(upper),
            MotionKind::Exclusive => buffer.line_of(upper.saturating_sub(1).max(lower)),
        };
        (first, last.min(buffer.line_count().saturating_sub(1)))
    };
    shift_range(ed, right, first, last);
}

fn shift_range(ed: &mut Editor, right: bool, first: usize, last: usize) {
    let expandtab = ed.config.options.expandtab;
    let tabstop = ed.buffer().map_or(4, |buffer| buffer.tabstop).max(1);
    let Some(buffer) = ed.buffer_mut() else {
        return;
    };
    buffer.begin_group();
    for current in first..=last {
        if current >= buffer.line_count() {
            break;
        }
        let start = buffer.line_start(current);
        if right {
            let indent = if expandtab {
                " ".repeat(usize::from(tabstop))
            } else {
                String::from("\t")
            };
            buffer.insert(start, &indent);
        } else {
            let end = buffer.line_end(current);
            let mut remove = 0_usize;
            while start + remove < end && remove < usize::from(tabstop) {
                match buffer.char_at(start + remove) {
                    Some(' ') => remove += 1,
                    Some('\t') if remove == 0 => {
                        remove = 1;
                        break;
                    }
                    Some(_) | None => break,
                }
            }
            if remove > 0 {
                buffer.delete(start, start + remove);
            }
        }
    }
    buffer.end_group();
    if let Some(buffer) = ed.buffer_mut() {
        let line = first.min(buffer.line_count().saturating_sub(1));
        buffer.cursor = first_non_blank(buffer, line);
    }
    clear_desired(ed);
}

fn set_normal_cursor(buffer: &mut Buffer, index: usize) {
    let line = buffer.line_of(index);
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let max = if end > start { end - 1 } else { start };
    buffer.cursor = index.clamp(start, max).min(buffer.len_chars());
}

fn clear_desired(ed: &mut Editor) {
    if let Some(leaf) = ed.leaf_mut() {
        leaf.desired = None;
    }
}

fn first_non_blank(buffer: &Buffer, line: usize) -> usize {
    let start = buffer.line_start(line);
    let end = buffer.line_end(line);
    let mut index = start;
    while index < end {
        match buffer.char_at(index) {
            Some(' ' | '\t') => index += 1,
            _ => break,
        }
    }
    index
}

fn char_at_column(buffer: &Buffer, line: usize, column: u16) -> usize {
    let start = buffer.line_start(line);
    let text = buffer.line_text(line);
    let tabstop = buffer.tabstop.max(1);
    let mut current = 0_u16;
    let mut chars = 0_usize;
    let mut best = 0_usize;
    for grapheme in text.graphemes(true) {
        let width = if grapheme == "\t" {
            tabstop - current % tabstop
        } else {
            u16::try_from(UnicodeWidthStr::width(grapheme)).unwrap_or(u16::MAX)
        };
        if current.saturating_add(width) > column {
            return start + chars;
        }
        current = current.saturating_add(width);
        best = chars;
        chars += grapheme.chars().count();
    }
    start + best
}

fn class_of(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

fn class_at(buffer: &Buffer, index: usize, big: bool) -> Class {
    match buffer.char_at(index) {
        Some('\n') | None => Class::Space,
        Some(c) if big && !c.is_whitespace() => Class::Word,
        Some(c) => class_of(c),
    }
}

fn word_forward(buffer: &Buffer, mut index: usize, count: usize, big: bool) -> usize {
    let len = buffer.len_chars();
    for _ in 0..count {
        if index >= len {
            break;
        }
        let class = class_at(buffer, index, big);
        if class != Class::Space {
            while index < len && class_at(buffer, index, big) == class {
                index += 1;
            }
        }
        while index < len && class_at(buffer, index, big) == Class::Space {
            index += 1;
        }
    }
    index.min(len)
}

fn word_back(buffer: &Buffer, mut index: usize, count: usize, big: bool) -> usize {
    for _ in 0..count {
        if index == 0 {
            break;
        }
        index -= 1;
        while index > 0 && class_at(buffer, index, big) == Class::Space {
            index -= 1;
        }
        let class = class_at(buffer, index, big);
        if class == Class::Space {
            break;
        }
        while index > 0 && class_at(buffer, index - 1, big) == class {
            index -= 1;
        }
    }
    index
}

fn word_end(buffer: &Buffer, mut index: usize, count: usize, big: bool) -> usize {
    let len = buffer.len_chars();
    for _ in 0..count {
        if index + 1 >= len {
            break;
        }
        index += 1;
        while index < len && class_at(buffer, index, big) == Class::Space {
            index += 1;
        }
        let class = class_at(buffer, index, big);
        if class == Class::Space {
            break;
        }
        while index + 1 < len && class_at(buffer, index + 1, big) == class {
            index += 1;
        }
    }
    index.min(len.saturating_sub(1))
}
