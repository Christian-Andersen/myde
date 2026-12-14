//! The editor: state, event handling, commands, and the ex parser.

use crate::buffer::Buffer;
use crate::command::Command;
use crate::config::{self, Config};
use crate::key::{Key, KeyPress, Mods};
use crate::layout;
use crate::prompt::{Kind, Prompt};
use crate::render;
use crate::screen::{Rect, Screen, Size};
use crate::view::{Leaf, Node, Split};
use crate::vim::{self, Mode, Pending, Recording, Registers};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Command-line invocation.
#[derive(Debug)]
pub(crate) enum Invocation {
    Run(Args),
    Help,
    Version,
}

/// Parsed command-line arguments.
#[derive(Debug, Default)]
pub(crate) struct Args {
    pub(crate) files: Vec<PathBuf>,
    /// Zero-based line to jump to; `usize::MAX` means the last line.
    pub(crate) line: Option<usize>,
}

/// A highlighted range in the active buffer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Selection {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) linewise: bool,
}

/// Everything the editor knows.
#[derive(Debug)]
pub(crate) struct Editor {
    pub(crate) config: Config,
    pub(crate) buffers: Vec<Buffer>,
    pub(crate) root: Option<Node>,
    pub(crate) active: u64,
    next_pane: u64,
    pub(crate) mode: Mode,
    pub(crate) count: Option<u32>,
    pub(crate) register: Option<char>,
    /// A key sequence waiting for its next key.
    pub(crate) pending: Option<Pending>,
    pub(crate) textobj_inner: Option<bool>,
    pub(crate) visual_anchor: Option<usize>,
    /// Keys of the command in progress, for `.`.
    pub(crate) recording: Option<Recording>,
    /// The last command that changed the buffer.
    pub(crate) last_change: Option<Vec<KeyPress>>,
    /// True while replaying `last_change`, so the replay is not recorded.
    pub(crate) replaying: bool,
    /// Register name while `q{register}` records.
    pub(crate) macro_recording: Option<char>,
    pub(crate) macro_keys: Vec<KeyPress>,
    pub(crate) macros: BTreeMap<char, Vec<KeyPress>>,
    pub(crate) last_macro: Option<char>,
    pub(crate) marks: BTreeMap<char, usize>,
    /// Where the last mark jump started, the target of the bare quote and
    /// bare grave-accent marks.
    pub(crate) mark_prev: Option<usize>,
    pub(crate) registers: Registers,
    pub(crate) clipboard: Option<String>,
    pub(crate) last_search: Option<String>,
    pub(crate) prompt: Option<Prompt>,
    pub(crate) message: Option<(String, bool)>,
    pub(crate) quit: Option<u8>,
    pub(crate) size: Size,
}

impl Editor {
    pub(crate) fn new(args: &Args) -> Self {
        let mut buffers = Vec::new();
        let mut error: Option<String> = None;
        for path in &args.files {
            match Buffer::open(path) {
                Ok(buffer) => buffers.push(buffer),
                Err(problem) => {
                    error = Some(format!("{}: {problem}", path.display()));
                    buffers.push(Buffer::scratch());
                }
            }
        }
        if buffers.is_empty() {
            buffers.push(Buffer::scratch());
        }

        let mut editor = Self {
            config: Config::default(),
            buffers,
            root: Some(Node::leaf(Leaf {
                id: 0,
                buffer: 0,
                top_line: 0,
                top_seg: 0,
                desired: None,
            })),
            active: 0,
            next_pane: 1,
            mode: Mode::Normal,
            count: None,
            register: None,
            pending: None,
            textobj_inner: None,
            visual_anchor: None,
            recording: None,
            last_change: None,
            replaying: false,
            macro_recording: None,
            macro_keys: Vec::new(),
            macros: BTreeMap::new(),
            last_macro: None,
            marks: BTreeMap::new(),
            mark_prev: None,
            registers: Registers::default(),
            clipboard: None,
            last_search: None,
            prompt: None,
            message: error.map(|text| (text, true)),
            quit: None,
            size: Size {
                width: 80,
                height: 24,
            },
        };

        for index in 1..editor.buffers.len() {
            if let Some(last) = editor
                .root
                .as_ref()
                .and_then(|root| root.leaves().last().copied())
            {
                let id = editor.next_pane;
                editor.next_pane += 1;
                let leaf = Leaf {
                    id,
                    buffer: index,
                    top_line: 0,
                    top_seg: 0,
                    desired: None,
                };
                if let Some(root) = editor.root.as_mut() {
                    root.split(last.id, leaf, Split::Cols);
                }
            }
        }

        if let Some(line) = args.line
            && let Some(buffer) = editor.buffer_mut()
        {
            let last = buffer.line_count().saturating_sub(1);
            let line = if line == usize::MAX {
                last
            } else {
                line.min(last)
            };
            buffer.cursor = buffer.line_start(line);
        }

        editor.ensure_visible();
        editor
    }

    pub(crate) fn handle_key(&mut self, key: KeyPress) {
        if self.quit.is_some() {
            return;
        }
        if self.prompt.is_some() {
            self.handle_prompt_key(key);
            return;
        }
        if !matches!(self.mode, Mode::Insert | Mode::Replace) {
            let binding = config::bindings()
                .iter()
                .find(|(binding, _command)| *binding == key)
                .map(|(_binding, command)| *command);
            if let Some(command) = binding {
                self.execute(command);
                self.ensure_visible();
                return;
            }
        }
        vim::handle(self, key);
        self.ensure_visible();
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "");
        if let Some(prompt) = &mut self.prompt {
            for c in normalized.chars() {
                prompt.insert(c);
            }
            return;
        }
        let grouped = !matches!(self.mode, Mode::Insert | Mode::Replace);
        if let Some(buffer) = self.buffer_mut() {
            if grouped {
                buffer.begin_group();
            }
            let at = buffer.cursor;
            buffer.insert(at, &normalized);
            buffer.cursor = at.saturating_add(normalized.chars().count());
            if grouped {
                buffer.end_group();
            }
        }
    }

    pub(crate) fn resize(&mut self, size: Size) {
        self.size = size;
        self.ensure_visible();
    }

    pub(crate) fn render(&self) -> Screen {
        render::render(self, self.size)
    }

    pub(crate) const fn take_quit(&mut self) -> Option<u8> {
        self.quit.take()
    }

    pub(crate) const fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }

    pub(crate) fn start_prompt(&mut self, kind: Kind) {
        self.prompt = Some(Prompt::new(kind));
    }

    fn handle_prompt_key(&mut self, key: KeyPress) {
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        let ctrl = key.mods.contains(Mods::CTRL);
        match key.key {
            Key::Esc => self.prompt = None,
            Key::Enter => self.submit_prompt(),
            Key::Backspace => prompt.backspace(),
            Key::Delete => prompt.delete(),
            Key::Left => prompt.left(),
            Key::Right => prompt.right(),
            Key::Home => prompt.home(),
            Key::End => prompt.end(),
            Key::Tab | Key::Down => prompt.select_next(),
            Key::Up => prompt.select_prev(),
            Key::Char('n') if ctrl => prompt.select_next(),
            Key::Char('p') if ctrl => prompt.select_prev(),
            Key::Char(c) if !ctrl && !key.mods.contains(Mods::ALT) => prompt.insert(c),
            Key::Char(_) | Key::Insert | Key::PageUp | Key::PageDown | Key::F(_) | Key::Null => {}
        }
    }

    fn submit_prompt(&mut self) {
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        match prompt.kind {
            Kind::Ex => {
                let text = prompt.text.trim().to_owned();
                self.run_ex(&text);
            }
            Kind::Search => {
                if !prompt.text.is_empty() {
                    self.last_search = Some(prompt.text);
                }
                self.search_next(true);
            }
            Kind::Palette => {
                if let Some(name) = prompt.selected_match()
                    && let Some(command) = Command::from_name(name)
                {
                    self.execute(command);
                }
            }
        }
    }

    fn run_ex(&mut self, line: &str) {
        if line.is_empty() {
            return;
        }
        if let Ok(number) = line.parse::<usize>() {
            if let Some(buffer) = self.buffer_mut() {
                let last = buffer.line_count().saturating_sub(1);
                let target = number.saturating_sub(1).min(last);
                buffer.cursor = buffer.line_start(target);
            }
            self.ensure_visible();
            return;
        }
        let mut parts = line.split_whitespace();
        let Some(command) = parts.next() else {
            return;
        };
        let arguments: Vec<&str> = parts.collect();
        match command {
            "w" | "write" => match arguments.first() {
                Some(path) => {
                    self.save_active_to(Path::new(path));
                }
                None => {
                    self.save_active();
                }
            },
            "q" | "quit" => self.request_quit(false),
            "q!" => self.quit_now(0),
            "wq" | "x" | "xit" => {
                if self.save_active() {
                    self.quit_now(0);
                }
            }
            "cq" => self.quit_now(1),
            "e" | "edit" => match arguments.first() {
                Some(path) => self.edit_path(Path::new(path)),
                None => self.message_error("usage: :e path"),
            },
            "sp" | "split" => {
                let buffer = arguments
                    .first()
                    .and_then(|path| self.open_buffer(Path::new(path)));
                self.split_active(Split::Rows, buffer);
            }
            "vsp" | "vsplit" => {
                let buffer = arguments
                    .first()
                    .and_then(|path| self.open_buffer(Path::new(path)));
                self.split_active(Split::Cols, buffer);
            }
            "set" => self.apply_set(&arguments),
            "cd" => match arguments.first() {
                Some(path) => match std::env::set_current_dir(path) {
                    Ok(()) => self.message_info(format!("cwd: {path}")),
                    Err(error) => self.message_error(format!("cd: {error}")),
                },
                None => self.message_error("usage: :cd path"),
            },
            _ => {
                let message = format!("not an editor command: {command}");
                self.message_error(message);
            }
        }
    }

    fn apply_set(&mut self, arguments: &[&str]) {
        if arguments.is_empty() {
            self.message_info(format!(
                "number={} wrap={} expandtab={} autoindent={} tabstop={}",
                self.config.options.number,
                self.config.options.wrap,
                self.config.options.expandtab,
                self.config.options.autoindent,
                self.buffer().map_or(0, |buffer| buffer.tabstop),
            ));
            return;
        }
        for argument in arguments {
            match *argument {
                "number" => self.config.options.number = true,
                "nonumber" => self.config.options.number = false,
                "wrap" => self.config.options.wrap = true,
                "nowrap" => self.config.options.wrap = false,
                "expandtab" => self.config.options.expandtab = true,
                "noexpandtab" => self.config.options.expandtab = false,
                "autoindent" => self.config.options.autoindent = true,
                "noautoindent" => self.config.options.autoindent = false,
                _ => {
                    let value = argument
                        .strip_prefix("tabstop=")
                        .or_else(|| argument.strip_prefix("ts="));
                    let Some(value) = value else {
                        self.message_error(format!("unknown option: {argument}"));
                        return;
                    };
                    match value.parse::<u16>() {
                        Ok(stop) if (1..=32).contains(&stop) => {
                            if let Some(buffer) = self.buffer_mut() {
                                buffer.tabstop = stop;
                            }
                        }
                        Ok(_) | Err(_) => {
                            self.message_error(format!("invalid tabstop: {value}"));
                            return;
                        }
                    }
                }
            }
        }
        self.ensure_visible();
    }

    pub(crate) fn execute(&mut self, command: Command) {
        match command {
            Command::Save => {
                self.save_active();
            }
            Command::WriteQuit => {
                if self.save_active() {
                    self.quit_now(0);
                }
            }
            Command::Quit => self.request_quit(false),
            Command::ForceQuit => self.quit_now(0),
            Command::SplitRows => self.split_active(Split::Rows, None),
            Command::SplitCols => self.split_active(Split::Cols, None),
            Command::ClosePane => self.close_active(),
            Command::NextPane => self.next_pane(),
            Command::Palette => self.start_prompt(Kind::Palette),
            Command::About => {
                let message = format!(
                    "myde {} — {} buffer(s), {} pane(s), single process",
                    env!("CARGO_PKG_VERSION"),
                    self.buffers.len(),
                    self.root.as_ref().map_or(0, |root| root.leaves().len()),
                );
                self.message_info(message);
            }
        }
    }

    pub(crate) fn request_quit(&mut self, force: bool) {
        if !force && self.buffers.iter().any(|buffer| buffer.dirty) {
            self.message_error("unsaved changes (use :q! or :wq)");
            return;
        }
        self.quit_now(0);
    }

    const fn quit_now(&mut self, code: u8) {
        self.quit = Some(code);
    }

    fn save_active(&mut self) -> bool {
        let outcome = self.buffer_mut().map(|buffer| {
            (
                buffer.save(),
                buffer.name.clone(),
                buffer.line_count(),
                buffer.len_bytes(),
            )
        });
        match outcome {
            Some((Ok(()), name, lines, bytes)) => {
                self.message_info(format!("\"{name}\" {lines}L, {bytes}B written"));
                true
            }
            Some((Err(error), _name, _lines, _bytes)) => {
                self.message_error(error.to_string());
                false
            }
            None => false,
        }
    }

    fn save_active_to(&mut self, path: &Path) -> bool {
        let outcome = self.buffer_mut().map(|buffer| {
            let result = buffer.save_to(path);
            (
                result,
                buffer.name.clone(),
                buffer.line_count(),
                buffer.len_bytes(),
            )
        });
        match outcome {
            Some((Ok(()), name, lines, bytes)) => {
                self.message_info(format!("\"{name}\" {lines}L, {bytes}B written"));
                true
            }
            Some((Err(error), _name, _lines, _bytes)) => {
                self.message_error(error.to_string());
                false
            }
            None => false,
        }
    }

    fn edit_path(&mut self, path: &Path) {
        let Some(id) = self.open_buffer(path) else {
            return;
        };
        let Some(leaf) = self.leaf() else {
            return;
        };
        if let Some(leaf) = self.root.as_mut().and_then(|root| root.find_mut(leaf.id)) {
            leaf.buffer = id;
            leaf.top_line = 0;
            leaf.top_seg = 0;
        }
        self.mode = Mode::Normal;
        self.visual_anchor = None;
        self.count = None;
        self.ensure_visible();
    }

    fn open_buffer(&mut self, path: &Path) -> Option<usize> {
        match Buffer::open(path) {
            Ok(buffer) => {
                self.buffers.push(buffer);
                Some(self.buffers.len().saturating_sub(1))
            }
            Err(error) => {
                self.message_error(format!("{}: {error}", path.display()));
                None
            }
        }
    }

    fn split_active(&mut self, direction: Split, buffer: Option<usize>) {
        let Some(leaf) = self.leaf() else {
            return;
        };
        let id = self.next_pane;
        self.next_pane += 1;
        let new_leaf = Leaf {
            id,
            buffer: buffer.unwrap_or(leaf.buffer),
            top_line: leaf.top_line,
            top_seg: leaf.top_seg,
            desired: None,
        };
        if let Some(root) = self.root.as_mut() {
            root.split(leaf.id, new_leaf, direction);
        }
        self.active = id;
        self.ensure_visible();
    }

    fn close_active(&mut self) {
        let count = self.root.as_ref().map_or(0, |root| root.leaves().len());
        if count <= 1 {
            self.message_error("cannot close the last pane");
            return;
        }
        let Some(root) = self.root.take() else {
            return;
        };
        self.root = root.remove(self.active);
        let next = self
            .root
            .as_ref()
            .and_then(|root| root.leaves().first().map(|leaf| leaf.id))
            .unwrap_or(0);
        self.active = next;
        self.ensure_visible();
    }

    fn next_pane(&mut self) {
        let leaves = self.root.as_ref().map_or_default(Node::leaves);
        if leaves.is_empty() {
            return;
        }
        let index = leaves
            .iter()
            .position(|leaf| leaf.id == self.active)
            .unwrap_or(0);
        let next = leaves
            .get((index + 1) % leaves.len())
            .map_or(0, |leaf| leaf.id);
        self.active = next;
        self.ensure_visible();
    }

    pub(crate) fn focus_dir(&mut self, direction: char) {
        let rects = self.pane_rects();
        let Some(current) = rects
            .iter()
            .find(|(id, _rect)| *id == self.active)
            .map(|(_id, rect)| *rect)
        else {
            return;
        };
        let center = |rect: Rect| {
            (
                i32::from(rect.x) + i32::from(rect.width) / 2,
                i32::from(rect.y) + i32::from(rect.height) / 2,
            )
        };
        let (cx, cy) = center(current);
        let mut best: Option<(i32, u64)> = None;
        for (id, rect) in rects {
            if id == self.active {
                continue;
            }
            let (ox, oy) = center(rect);
            let (dx, dy) = (ox - cx, oy - cy);
            let valid = match direction {
                'h' => dx < 0,
                'l' => dx > 0,
                'k' => dy < 0,
                'j' => dy > 0,
                _ => false,
            };
            if !valid {
                continue;
            }
            let score = match direction {
                'h' | 'l' => dx.abs().saturating_mul(2).saturating_add(dy.abs()),
                _ => dy.abs().saturating_mul(2).saturating_add(dx.abs()),
            };
            if best.is_none_or(|(best_score, _id)| score < best_score) {
                best = Some((score, id));
            }
        }
        if let Some((_score, id)) = best {
            self.active = id;
            self.ensure_visible();
        }
    }

    pub(crate) fn selection(&self) -> Option<Selection> {
        let anchor = self.visual_anchor?;
        let buffer = self.buffer()?;
        let cursor = buffer.cursor;
        let linewise = self.mode == Mode::VisualLine;
        if linewise {
            let first = buffer.line_of(anchor.min(cursor));
            let last = buffer.line_of(anchor.max(cursor));
            let start = buffer.line_start(first);
            let end = if last + 1 < buffer.line_count() {
                buffer.line_start(last + 1)
            } else {
                buffer.len_chars()
            };
            Some(Selection {
                start,
                end,
                linewise: true,
            })
        } else {
            let start = anchor.min(cursor);
            let end = anchor.max(cursor).saturating_add(1).min(buffer.len_chars());
            Some(Selection {
                start,
                end,
                linewise: false,
            })
        }
    }

    pub(crate) fn search_next(&mut self, forwards: bool) {
        let Some(pattern) = self.last_search.clone() else {
            self.message_error("no previous search");
            return;
        };
        let Some(buffer) = self.buffer() else {
            return;
        };
        let haystack: Vec<char> = buffer.slice_text(0, buffer.len_chars()).chars().collect();
        let needle: Vec<char> = pattern.chars().collect();
        if haystack.is_empty() || needle.is_empty() {
            return;
        }
        let sensitive = needle.iter().any(|c| c.is_uppercase());
        let found = search_chars(&haystack, &needle, buffer.cursor, forwards, sensitive);
        match found {
            Some(index) => {
                if let Some(buffer) = self.buffer_mut() {
                    buffer.cursor = index.min(buffer.len_chars().saturating_sub(1));
                }
                self.message_info(format!("/{pattern}"));
            }
            None => self.message_error(format!("pattern not found: {pattern}")),
        }
        self.ensure_visible();
    }

    pub(crate) fn message_info(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    pub(crate) fn message_error(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    pub(crate) fn message_clear(&mut self) {
        self.message = None;
    }

    pub(crate) fn buffer(&self) -> Option<&Buffer> {
        let leaf = self.leaf()?;
        self.buffers.get(leaf.buffer)
    }

    pub(crate) fn buffer_mut(&mut self) -> Option<&mut Buffer> {
        let leaf = self.leaf()?;
        self.buffers.get_mut(leaf.buffer)
    }

    pub(crate) fn leaf(&self) -> Option<Leaf> {
        self.root
            .as_ref()
            .and_then(|root| root.find(self.active))
            .copied()
    }

    pub(crate) fn leaf_mut(&mut self) -> Option<&mut Leaf> {
        let active = self.active;
        self.root.as_mut().and_then(|root| root.find_mut(active))
    }

    pub(crate) const fn content_rect(&self) -> Rect {
        Rect::new(0, 0, self.size.width, self.size.height.saturating_sub(1))
    }

    pub(crate) fn pane_rects(&self) -> Vec<(u64, Rect)> {
        let mut rects = Vec::new();
        if let Some(root) = &self.root {
            root.rects(self.content_rect(), &mut rects);
        }
        rects
    }

    pub(crate) fn pane_rect(&self, id: u64) -> Option<Rect> {
        self.root
            .as_ref()
            .and_then(|root| root.rect_of(self.content_rect(), id))
    }

    pub(crate) fn page_lines(&self) -> usize {
        let height = self.pane_rect(self.active).map_or(10, |rect| rect.height);
        usize::from(height.saturating_sub(1).max(1))
    }

    pub(crate) fn gutter_width(&self, rect: Rect, buffer: &Buffer) -> u16 {
        if !self.config.options.number {
            return 0;
        }
        let digits = buffer.line_count().max(1).to_string().len();
        let digits = u16::try_from(digits).unwrap_or(u16::MAX);
        if rect.width > digits.saturating_add(4) {
            digits.saturating_add(1)
        } else {
            0
        }
    }

    pub(crate) fn text_width(&self, rect: Rect, buffer: &Buffer) -> u16 {
        rect.width
            .saturating_sub(self.gutter_width(rect, buffer))
            .max(1)
    }

    pub(crate) fn text_geometry(&self) -> (u16, bool) {
        let fallback = (self.size.width.max(1), self.config.options.wrap);
        let Some(leaf) = self.leaf() else {
            return fallback;
        };
        let Some(rect) = self.pane_rect(leaf.id) else {
            return fallback;
        };
        let Some(buffer) = self.buffers.get(leaf.buffer) else {
            return fallback;
        };
        (self.text_width(rect, buffer), self.config.options.wrap)
    }

    pub(crate) fn ensure_visible(&mut self) {
        let Some(leaf) = self.leaf() else {
            return;
        };
        let Some(rect) = self.pane_rect(leaf.id) else {
            return;
        };
        let Some(buffer) = self.buffers.get(leaf.buffer) else {
            return;
        };
        let height = rect.height.saturating_sub(1);
        if height == 0 {
            return;
        }
        let width = self.text_width(rect, buffer);
        let mut top = (leaf.top_line, leaf.top_seg);
        layout::ensure_visible(
            buffer,
            width,
            self.config.options.wrap,
            height,
            &mut top,
            buffer.cursor,
        );
        if let Some(leaf) = self.root.as_mut().and_then(|root| root.find_mut(leaf.id)) {
            leaf.top_line = top.0;
            leaf.top_seg = top.1;
        }
    }
}

fn search_chars(
    haystack: &[char],
    needle: &[char],
    cursor: usize,
    forwards: bool,
    sensitive: bool,
) -> Option<usize> {
    let length = haystack.len();
    if needle.len() > length {
        return None;
    }
    let start = if forwards {
        cursor.saturating_add(1) % length
    } else {
        cursor
    };
    for step in 0..length {
        let index = if forwards {
            (start + step) % length
        } else {
            (start + length - step) % length
        };
        if index + needle.len() > length {
            continue;
        }
        let candidate = haystack.get(index..index + needle.len())?;
        if candidate
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| char_eq(*a, *b, sensitive))
        {
            return Some(index);
        }
    }
    None
}

fn char_eq(a: char, b: char, sensitive: bool) -> bool {
    if sensitive {
        return a == b;
    }
    a.to_lowercase().eq(b.to_lowercase())
}

/// Parses argv, handling `+N`, `--`, `--help` and `--version`.
pub(crate) fn parse_args(arguments: impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let mut files = Vec::new();
    let mut line = None;
    let mut options_done = false;
    for argument in arguments {
        let text = argument.to_string_lossy().into_owned();
        if !options_done && text == "--" {
            options_done = true;
            continue;
        }
        if !options_done && matches!(text.as_str(), "-h" | "--help") {
            return Ok(Invocation::Help);
        }
        if !options_done && matches!(text.as_str(), "-V" | "--version") {
            return Ok(Invocation::Version);
        }
        if !options_done {
            if let Some(rest) = text.strip_prefix('+') {
                if rest.is_empty() {
                    line = Some(usize::MAX);
                } else {
                    let number = rest
                        .parse::<usize>()
                        .map_err(|_error| format!("invalid line: {text}"))?;
                    line = Some(number.saturating_sub(1));
                }
                continue;
            }
            if text.starts_with('-') && text != "-" {
                return Err(format!("unknown option: {text}"));
            }
        }
        files.push(PathBuf::from(argument));
    }
    Ok(Invocation::Run(Args { files, line }))
}

pub(crate) const HELP: &str = "\
usage: myde [options] [file ...]

  +N            open at line N (a bare + means the last line)
  -h, --help    print this help
  -V, --version print the version

myde is a terminal editor. :q quits, :w writes, M-x or : runs commands.
";

pub(crate) fn version() -> String {
    format!("myde {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor_with(text: &str) -> Editor {
        let mut editor = Editor::new(&Args::default());
        if let Some(buffer) = editor.buffer_mut() {
            buffer.insert(0, text);
            buffer.cursor = 0;
        }
        editor
    }

    fn press(editor: &mut Editor, key: KeyPress) {
        editor.handle_key(key);
    }

    fn type_keys(editor: &mut Editor, keys: &str) {
        for key in keys.chars() {
            let key = if key == '\u{1b}' {
                Key::Esc
            } else {
                Key::Char(key)
            };
            press(editor, KeyPress::new(key, Mods::NONE));
        }
    }

    fn text_of(editor: &Editor) -> String {
        editor
            .buffer()
            .map_or_default(|buffer| buffer.slice_text(0, buffer.len_chars()))
    }

    #[test]
    fn marks_set_and_jump_back() {
        let mut editor = editor_with("one\ntwo\nthree\n");
        type_keys(&mut editor, "Gmagg'a''x");
        assert_eq!(text_of(&editor), "ne\ntwo\nthree\n");
    }

    #[test]
    fn grave_accent_jumps_exactly() {
        let mut editor = editor_with("  indented\n");
        type_keys(&mut editor, "$ma0`ax");
        assert_eq!(text_of(&editor), "  indente\n");
    }

    #[test]
    fn quote_jumps_to_first_non_blank() {
        let mut editor = editor_with("  indented\n");
        type_keys(&mut editor, "$ma0'ax");
        assert_eq!(text_of(&editor), "  ndented\n");
    }

    #[test]
    fn dot_repeats_a_deletion() {
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "x.");
        assert_eq!(text_of(&editor), "cd\n");
    }

    #[test]
    fn dot_repeats_a_counted_deletion() {
        let mut editor = editor_with("abcdef\n");
        type_keys(&mut editor, "2x.");
        assert_eq!(text_of(&editor), "ef\n");
    }

    #[test]
    fn dot_repeats_linewise_delete() {
        let mut editor = editor_with("a\nb\nc\n");
        type_keys(&mut editor, "dd.");
        assert_eq!(text_of(&editor), "c\n");
    }

    #[test]
    fn dot_repeats_an_insertion() {
        let mut editor = editor_with("x\n");
        type_keys(&mut editor, "iab\x1b.");
        assert_eq!(text_of(&editor), "aabbx\n");
    }

    #[test]
    fn dot_repeats_a_change_to_insert() {
        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, "ccZ\x1b.");
        assert_eq!(text_of(&editor), "Z\n");
    }

    #[test]
    fn dot_without_a_change_reports() {
        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, ".");
        assert_eq!(text_of(&editor), "abc\n");
        assert!(editor.message.as_ref().is_some_and(|(_text, error)| *error));
    }

    #[test]
    fn motions_do_not_replace_the_repeat() {
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "xll.");
        assert_eq!(text_of(&editor), "bc\n");
    }

    #[test]
    fn macro_records_and_replays() {
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "qxq@q@q@@");
        assert_eq!(text_of(&editor), "\n");
    }

    #[test]
    fn macro_with_count_plays_repeatedly() {
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "qxq3@q");
        assert_eq!(text_of(&editor), "\n");
    }

    #[test]
    fn macro_survives_insert_mode() {
        let mut editor = editor_with("ab\n");
        type_keys(&mut editor, "qqA!\x1bq@q");
        assert_eq!(text_of(&editor), "ab!\n");
    }

    #[test]
    fn macro_uses_a_named_register() {
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "\"aqxq@a");
        assert_eq!(text_of(&editor), "cd\n");
    }

    #[test]
    fn missing_macro_reports() {
        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, "@z");
        assert_eq!(text_of(&editor), "abc\n");
        assert!(editor.message.as_ref().is_some_and(|(_text, error)| *error));
    }

    #[test]
    fn join_counts_lines() {
        let mut editor = editor_with("a\nb\nc\nd\n");
        type_keys(&mut editor, "J");
        assert_eq!(text_of(&editor), "a b\nc\nd\n");

        let mut editor = editor_with("a\nb\nc\nd\n");
        type_keys(&mut editor, "3J");
        assert_eq!(text_of(&editor), "a b c\nd\n");
    }

    #[test]
    fn gj_moves_by_visual_rows() {
        let mut editor = editor_with(&"a".repeat(20));
        editor.config.options.number = false;
        editor.size = Size {
            width: 10,
            height: 5,
        };
        editor.ensure_visible();
        type_keys(&mut editor, "gj");
        assert_eq!(editor.buffer().map_or(0, |buffer| buffer.cursor), 10);
        type_keys(&mut editor, "gk");
        assert_eq!(editor.buffer().map_or(0, |buffer| buffer.cursor), 0);
    }

    #[test]
    fn gj_counts_and_clamps() {
        let mut editor = editor_with(&"a".repeat(30));
        editor.config.options.number = false;
        editor.size = Size {
            width: 10,
            height: 5,
        };
        editor.ensure_visible();
        type_keys(&mut editor, "9gj");
        assert_eq!(editor.buffer().map_or(0, |buffer| buffer.cursor), 20);
        type_keys(&mut editor, "gk");
        assert_eq!(editor.buffer().map_or(0, |buffer| buffer.cursor), 10);
    }

    #[test]
    fn parses_line_suffix_and_files() {
        let arguments = ["+12", "notes.txt"].into_iter().map(OsString::from);
        let parsed = parse_args(arguments);
        assert!(matches!(&parsed, Ok(Invocation::Run(_))));
        if let Ok(Invocation::Run(args)) = parsed {
            assert_eq!(args.line, Some(11));
            assert_eq!(args.files.len(), 1);
        }
    }

    #[test]
    fn double_dash_stops_option_parsing() {
        let arguments = ["--", "-weird"].into_iter().map(OsString::from);
        let parsed = parse_args(arguments);
        assert!(matches!(&parsed, Ok(Invocation::Run(_))));
        if let Ok(Invocation::Run(args)) = parsed {
            assert_eq!(args.files.len(), 1);
        }
    }
}
