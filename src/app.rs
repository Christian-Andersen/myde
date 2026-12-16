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
use crate::vim::{self, FindState, Mode, Pending, Recording, Registers};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write;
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

/// A server request whose reply drives an editor action. Only one request
/// is in flight: a new one replaces the pending slot, and late replies from
/// replaced requests are ignored.
#[derive(Clone, Debug)]
struct PendingRequest {
    client_idx: usize,
    req_id: i64,
    kind: PendingKind,
}

/// What the reply to a pending request should do.
#[derive(Clone, Debug)]
enum PendingKind {
    /// Raise the completion popup for this buffer.
    Completion { buffer_idx: usize },
    /// Jump to the first definition found, in this pane.
    Definition { pane: u64 },
    /// Jump to the first reference found, in this pane.
    References { pane: u64 },
    /// Open the symbol picker for this buffer.
    Symbols { buffer_idx: usize },
}

/// An inlay hint request in flight. Hints get their own slot: they are
/// best-effort background updates, so they must not cancel — or be cancelled
/// by — the one interactive request in [`PendingRequest`].
#[derive(Clone, Debug)]
struct HintRequest {
    client_idx: usize,
    req_id: i64,
    buffer_idx: usize,
}

/// A buffer whose lines are jump targets — `:grep` results and `:git` status
/// both work this way, so Enter on a line jumps to its file position.
#[derive(Debug)]
struct ListBuffer {
    buffer_idx: usize,
    /// One target per buffer line, in line order.
    targets: Vec<LineTarget>,
}

/// Where one line of a list buffer jumps to.
#[derive(Clone, Debug)]
struct LineTarget {
    path: PathBuf,
    line: usize,
    col16: usize,
}

/// A live `:debug` session: the adapter client and where its program's
/// output lands.
#[derive(Debug)]
struct DapSession {
    /// The spawned adapter.
    client: crate::dap::DapClient,
    /// The `[debug]` output buffer.
    output: usize,
    /// The pane showing the output buffer, scrolled to the newest line.
    output_pane: u64,
    /// The debugged source buffer (arena index).
    source: usize,
    /// Its canonical path, as the adapter knows the file.
    path: PathBuf,
    /// The thread stopped at a breakpoint or step; `None` while running.
    thread: Option<i64>,
    /// True while a `:vars` round trip (stackTrace → variables) is in flight.
    vars_pending: bool,
}

/// The open symbol picker (`:symbols`): a filterable list of the buffer's
/// document symbols; Enter jumps to the selected one.
#[derive(Debug)]
pub(crate) struct SymbolPicker {
    /// All symbols of the buffer, in document order.
    pub(crate) symbols: Vec<crate::lsp::Symbol>,
    /// The filter query.
    pub(crate) query: String,
    /// Index into the filtered list.
    pub(crate) selected: usize,
    /// The buffer the symbols belong to.
    pub(crate) buffer_idx: usize,
}

impl SymbolPicker {
    /// The indices of the symbols whose name matches the query, in document
    /// order, best match first.
    pub(crate) fn filtered(&self) -> Vec<usize> {
        let mut scored: Vec<(i32, usize)> = self
            .symbols
            .iter()
            .enumerate()
            .filter_map(|(index, symbol)| {
                crate::prompt::fuzzy(self.query.as_str(), symbol.name.as_str())
                    .map(|score| (score, index))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, index)| index).collect()
    }
}

/// The visible completion popup and its selection.
#[derive(Debug)]
pub(crate) struct Completion {
    /// The items, in server order.
    pub(crate) items: Vec<crate::lsp::CompletionItem>,
    /// The selected item's index.
    pub(crate) selected: usize,
    /// The buffer the completion applies to.
    pub(crate) buffer_idx: usize,
}

/// The display word for a diagnostic's severity.
const fn severity_word(severity: u8) -> &'static str {
    match severity {
        crate::lsp::severity::ERROR => "error",
        crate::lsp::severity::WARNING => "warning",
        _ => "info",
    }
}

/// Everything the editor knows.
#[derive(Debug)]
pub(crate) struct Editor {
    pub(crate) config: Config,
    pub(crate) buffers: Vec<Buffer>,
    /// Terminal panes, indexed by `Leaf.terminal`.
    pub(crate) terminals: Vec<crate::term::Terminal>,
    /// PTY handles for terminal panes, indexed by `Leaf.terminal`.
    pub(crate) ptys: Vec<crate::pty::PtyChild>,
    /// Running language servers, one per language in use.
    pub(crate) lsp: Vec<crate::lsp::LspClient>,
    /// A server request sent to a language server, awaiting its reply.
    lsp_pending: Option<PendingRequest>,
    /// An inlay hint request awaiting its reply, kept separate from the
    /// interactive one.
    lsp_hint_pending: Option<HintRequest>,
    /// The in-flight project search's report channel, pumped by the loop.
    search_rx: Option<std::sync::mpsc::Receiver<crate::search::SearchReport>>,
    /// The in-flight task's report channel, pumped by the loop.
    task_rx: Option<std::sync::mpsc::Receiver<crate::task::TaskReport>>,
    /// The live `:debug` session, once one has been started.
    dap: Option<DapSession>,
    /// The active list buffer (`:grep` results, `:git`/`:task` lists): the
    /// buffer holding it and one jump target per line.
    list: Option<ListBuffer>,
    /// The visible completion popup, once its items have arrived.
    pub(crate) completion: Option<Completion>,
    /// The open symbol picker, once `:symbols` has its reply.
    pub(crate) symbol_picker: Option<SymbolPicker>,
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
    /// The last `f`/`t`/`F`/`T` search, repeated by `;` and `,`.
    pub(crate) last_find: Option<FindState>,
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
            terminals: Vec::new(),
            ptys: Vec::new(),
            lsp: Vec::new(),
            lsp_pending: None,
            lsp_hint_pending: None,
            search_rx: None,
            task_rx: None,
            dap: None,
            list: None,
            completion: None,
            symbol_picker: None,
            root: Some(Node::leaf(Leaf {
                id: 0,
                buffer: 0,
                terminal: None,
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
            last_find: None,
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
                    terminal: None,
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
        // The symbol picker is modal: it owns every key while open.
        if self.symbol_picker.is_some() {
            self.handle_symbol_key(key);
            return;
        }

        // Terminal mode: all keys go to the pty except C-\ which returns to Normal.
        if self.mode == Mode::Terminal {
            // C-\ sends byte 0x1C. crossterm's parser maps 0x1C..=0x1F onto
            // '4'..='7' with CTRL (see crossterm parse.rs), so the event we
            // actually receive for C-\ is Ctrl+4, not Ctrl+backslash.
            if key == KeyPress::ctrl(Key::Char('4')) {
                self.mode = Mode::Normal;
                return;
            }
            // Encode the key and send it to the pty.
            if let Some(leaf) = self.leaf()
                && let Some(term_idx) = leaf.terminal
                && let Some(pty) = self.ptys.get(term_idx)
                && let Some(bytes) = crate::term::encode_key(key)
            {
                pty.write(&bytes);
            }
            return;
        }

        // A terminal leaf in Normal mode is a read-only scrollback view: there
        // is no text buffer to edit, so vim motions and operators do not apply.
        // Window commands (C-w and their follow-up), the ex prompt (`:`), and
        // the palette (M-x) are still meaningful; scrollback navigation and `i`
        // (back to terminal mode) are handled here; every other key is ignored.
        if self.mode == Mode::Normal && self.leaf().is_some_and(|leaf| leaf.terminal.is_some()) {
            let window_followup = self.pending == Some(Pending::Window);
            let global = window_followup
                || (key.mods.contains(Mods::CTRL) && key.key == Key::Char('w'))
                || key.key == Key::Char(':')
                || (key.mods.contains(Mods::ALT) && key.key == Key::Char('x'));
            if !global {
                if self.terminal_nav(key) {
                    self.ensure_visible();
                }
                return;
            }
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

    /// Consumes scrollback-navigation and mode-entry keys when the active
    /// leaf is a terminal in Normal mode. Returns true if the key was used.
    fn terminal_nav(&mut self, key: KeyPress) -> bool {
        let Some(term_idx) = self.leaf().and_then(|leaf| leaf.terminal) else {
            return false;
        };
        // Only bare keys navigate; Ctrl/Alt combinations belong to vim.
        if key.mods.contains(Mods::CTRL) || key.mods.contains(Mods::ALT) {
            return false;
        }
        let page = self.page_lines();
        if key.key == Key::PageUp {
            if let Some(term) = self.terminals.get_mut(term_idx) {
                term.scroll_up(page);
            }
            return true;
        }
        if key.key == Key::PageDown {
            if let Some(term) = self.terminals.get_mut(term_idx) {
                term.scroll_down(page);
            }
            return true;
        }
        if key.key == Key::Char('g') {
            if let Some(term) = self.terminals.get_mut(term_idx) {
                term.scroll_to_top();
            }
            return true;
        }
        if key.key == Key::Char('G') {
            // Shift is implicit in the char (key.rs strips Mods::SHIFT).
            if let Some(term) = self.terminals.get_mut(term_idx) {
                term.scroll_to_bottom();
            }
            return true;
        }
        if key.key == Key::Char('i') {
            self.mode = Mode::Terminal;
            return true;
        }
        false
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

    /// Processes PTY events for all terminal panes.
    ///
    /// This should be called from the backend loop before rendering. It:
    /// - Reads data from PTYs and feeds it to terminal models
    /// - Writes responses (DSR, DA) back to PTYs
    /// - Updates the editor clipboard from OSC 52 sequences
    /// - Detects when child processes exit
    pub(crate) fn pump_terminals(&mut self) {
        for (idx, pty) in self.ptys.iter_mut().enumerate() {
            // Read all pending events from this PTY.
            while let Some(event) = pty.try_recv() {
                match event {
                    crate::pty::TermEvent::Data(data) => {
                        // Feed data to the terminal model.
                        if let Some(terminal) = self.terminals.get_mut(idx) {
                            terminal.feed(&data);

                            // Write any responses (DSR, DA) back to the PTY.
                            let responses = terminal.take_responses();
                            if !responses.is_empty() {
                                for response in responses {
                                    pty.write(response.as_bytes());
                                }
                            }

                            // Update clipboard from OSC 52.
                            if let Some(clipboard) = terminal.take_clipboard() {
                                self.clipboard = Some(clipboard);
                            }
                        }
                    }
                    crate::pty::TermEvent::Exited(_code) => {
                        // The reader's EOF says the output is done; try_wait
                        // here records the child's real exit code.
                        let _ = pty.try_wait();
                        pty.mark_exited();
                    }
                }
            }
            // Secondary exit check: the reader's EOF event is authoritative,
            // but polling catches a child that outlives the reader thread.
            // `try_wait` records the real exit code as a side effect.
            if !pty.is_exited() && pty.try_wait().is_some() {
                pty.mark_exited();
            }
        }
    }

    /// Starts language servers for every file buffer open at launch.
    pub(crate) fn init_lsp(&mut self) {
        let count = self.buffers.len();
        for idx in 0..count {
            self.ensure_lsp_open(idx);
        }
    }

    /// Ensures every configured server for `buffer_idx`'s language is running
    /// and the buffer is opened on it. Called when a file is opened.
    pub(crate) fn ensure_lsp_open(&mut self, buffer_idx: usize) {
        let Some(buffer) = self.buffers.get(buffer_idx) else {
            return;
        };
        // Both values are `'static`, so the borrow of `self` ends here.
        let language = buffer.language.name;
        let specs = config::servers_for(&buffer.language);
        let Some(path) = buffer.path.clone() else {
            return;
        };
        let uri = crate::lsp::path_to_uri(&path);

        // Find or spawn one server per compiled-in spec for the language.
        for spec in specs {
            let server_idx =
                if let Some(idx) = self.lsp.iter().position(|c| c.server_name == spec.name) {
                    idx
                } else {
                    let Some(idx) = self.spawn_lsp(spec, language, &path) else {
                        continue;
                    };
                    idx
                };
            let already_open = self
                .lsp
                .get(server_idx)
                .is_some_and(|client| client.documents.values().any(|b| *b == buffer_idx));
            if !already_open {
                let Some(text) = self.buffers.get(buffer_idx).map(Buffer::text) else {
                    continue;
                };
                if let Some(client) = self.lsp.get_mut(server_idx) {
                    client.did_open(uri.clone(), &text, buffer_idx);
                }
            }
        }
    }

    /// Spawns the server for `language` rooted at `path`'s directory and
    /// returns its index, or `None` when the server is not installed.
    fn spawn_lsp(
        &mut self,
        spec: &config::ServerSpec,
        language: &'static str,
        path: &Path,
    ) -> Option<usize> {
        let root = path.parent().unwrap_or_else(|| Path::new("."));
        let root_uri = crate::lsp::path_to_uri(root);
        match crate::lsp::LspClient::spawn(spec, language, &root_uri, None) {
            Ok(client) => {
                self.lsp.push(client);
                Some(self.lsp.len().saturating_sub(1))
            }
            // The server is not installed; stay silent and carry on.
            Err(_) => None,
        }
    }

    /// Processes pending LSP messages: stores diagnostics, surfaces server
    /// messages, and answers server-initiated requests. Called from the loop.
    pub(crate) fn pump_lsp(&mut self) {
        let count = self.lsp.len();
        for idx in 0..count {
            // A server that has exited has nothing left to deliver.
            if self
                .lsp
                .get(idx)
                .is_some_and(|client| client.transport.is_exited())
            {
                continue;
            }
            // Drain this server's pending messages first, so we never hold a
            // borrow of `self.lsp` across a mutation of `self`.
            let mut events: Vec<crate::lsp::Incoming> = Vec::new();
            if let Some(client) = self.lsp.get_mut(idx) {
                while let Some(event) = client.transport.try_recv() {
                    events.push(event);
                }
            }
            for event in events {
                match event {
                    crate::lsp::Incoming::Notification { method, params } => {
                        if method == "textDocument/publishDiagnostics" {
                            let server_name =
                                self.lsp.get(idx).map_or("", |client| client.server_name);
                            if let Some(buffer_idx) = self.apply_diagnostics(server_name, &params) {
                                // The publish doubles as the readiness signal:
                                // fetch (or refresh) the buffer's inlay hints.
                                self.request_inlay_hints(idx, buffer_idx);
                            }
                        } else if (method == "window/logMessage" || method == "window/showMessage")
                            && let Some(message) = params.get("message").and_then(|m| m.as_str())
                        {
                            self.message_info(message.to_owned());
                        }
                    }
                    crate::lsp::Incoming::Request { id, method } => {
                        // `workspace/configuration` expects an array of
                        // settings; every other server request gets null.
                        let result = if method == "workspace/configuration" {
                            serde_json::Value::Array(Vec::new())
                        } else {
                            serde_json::Value::Null
                        };
                        if let Some(client) = self.lsp.get_mut(idx) {
                            client.transport.respond(id, &result);
                        }
                    }
                    crate::lsp::Incoming::Response { id, result, error } => {
                        if !self.handle_hint_response(idx, id, result.as_ref()) {
                            self.handle_lsp_response(idx, id, result, error);
                        }
                    }
                    crate::lsp::Incoming::Exited => {
                        if let Some(client) = self.lsp.get_mut(idx) {
                            client.transport.mark_exited();
                        }
                    }
                }
            }
        }
    }

    /// Applies a server reply to the pending request it answers: completion
    /// raises the popup, definition/references jump, symbols open the
    /// picker. Replies that match no pending request are late answers to
    /// replaced requests and are ignored.
    fn handle_lsp_response(
        &mut self,
        idx: usize,
        id: i64,
        result: Option<serde_json::Value>,
        error: Option<serde_json::Value>,
    ) {
        // The reply belongs to the pending request when both the client and
        // the id match; anything else is a late answer to a replaced request.
        let matches = self
            .lsp_pending
            .as_ref()
            .is_some_and(|req| req.req_id == id && req.client_idx == idx);
        if !matches {
            return;
        }
        let Some(PendingRequest { kind, .. }) = self.lsp_pending.take() else {
            return;
        };
        if let Some(error) = error {
            let message = error
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("request failed");
            self.message_error(message.to_owned());
            return;
        }
        let result = result.unwrap_or(serde_json::Value::Null);
        match kind {
            PendingKind::Completion { buffer_idx } => {
                let items = crate::lsp::parse_completions(&result);
                if !items.is_empty() && self.buffers.get(buffer_idx).is_some() {
                    self.completion = Some(Completion {
                        items,
                        selected: 0,
                        buffer_idx,
                    });
                }
            }
            PendingKind::Definition { pane } => {
                let targets = crate::lsp::parse_jump_result(&result);
                match targets.first() {
                    Some(target) => {
                        self.jump_to_location(
                            pane,
                            &target.uri,
                            target.line,
                            target.col16,
                            targets.len(),
                        );
                    }
                    None => self.message_info("no definition found"),
                }
            }
            PendingKind::References { pane } => {
                let targets = crate::lsp::parse_jump_result(&result);
                match targets.first() {
                    Some(target) => {
                        self.jump_to_location(
                            pane,
                            &target.uri,
                            target.line,
                            target.col16,
                            targets.len(),
                        );
                    }
                    None => self.message_info("no references found"),
                }
            }
            PendingKind::Symbols { buffer_idx } => {
                let symbols = crate::lsp::parse_symbols(&result);
                if symbols.is_empty() {
                    self.message_info("no symbols found");
                } else {
                    self.symbol_picker = Some(SymbolPicker {
                        symbols,
                        query: String::new(),
                        selected: 0,
                        buffer_idx,
                    });
                }
            }
        }
    }

    /// Stores diagnostics from a `publishDiagnostics` notification on the
    /// buffer whose path matches the notification's uri. Returns that
    /// buffer's index when it was stored.
    fn apply_diagnostics(
        &mut self,
        server_name: &str,
        params: &serde_json::Value,
    ) -> Option<usize> {
        let uri = params.get("uri").and_then(|u| u.as_str())?;
        let uri_path = crate::lsp::uri_to_path(uri);
        let buffer_idx = self
            .buffers
            .iter()
            .position(|b| b.path.as_ref() == Some(&uri_path))?;
        let mut diagnostics = {
            let buffer = self.buffers.get(buffer_idx)?;
            crate::lsp::parse_diagnostics(params, &|line| {
                (line < buffer.line_count()).then(|| buffer.line_text(line))
            })
        };
        // Position order, so `]d`/`[d` and end-of-line messages are stable.
        diagnostics.sort_by_key(|d| (d.line, d.col));
        if let Some(buffer) = self.buffers.get_mut(buffer_idx) {
            // Several servers may publish for one buffer: replace only this
            // server's slice (matched by its diagnostic `source`) and keep
            // the others, then re-sort the merged set.
            buffer.diagnostics.retain(|d| d.source != server_name);
            buffer.diagnostics.extend(diagnostics);
            buffer.diagnostics.sort_by_key(|d| (d.line, d.col));
        }
        Some(buffer_idx)
    }

    /// Requests inlay hints for a buffer. Called whenever diagnostics land,
    /// so the hints track the server's latest view of the document.
    fn request_inlay_hints(&mut self, client_idx: usize, buffer_idx: usize) {
        // One hint request per buffer at a time.
        if self
            .lsp_hint_pending
            .as_ref()
            .is_some_and(|req| req.client_idx == client_idx && req.buffer_idx == buffer_idx)
        {
            return;
        }
        let plan = {
            let Some(buffer) = self.buffers.get(buffer_idx) else {
                return;
            };
            let Some(path) = buffer.path.as_ref() else {
                return;
            };
            (crate::lsp::path_to_uri(path), buffer.line_count())
        };
        let Some(client) = self.lsp.get_mut(client_idx) else {
            return;
        };
        let req_id = client.request_inlay_hints(&plan.0, plan.1);
        self.lsp_hint_pending = Some(HintRequest {
            client_idx,
            req_id,
            buffer_idx,
        });
    }

    /// Applies an inlay hint reply when it answers the pending hint request.
    /// Returns true when the reply was consumed. Hint requests are
    /// best-effort: an error answer just drops the update.
    fn handle_hint_response(
        &mut self,
        idx: usize,
        id: i64,
        result: Option<&serde_json::Value>,
    ) -> bool {
        let Some(HintRequest {
            client_idx,
            req_id,
            buffer_idx,
        }) = self.lsp_hint_pending.as_ref()
        else {
            return false;
        };
        if *client_idx != idx || *req_id != id {
            return false;
        }
        let buffer_idx = *buffer_idx;
        self.lsp_hint_pending = None;
        let Some(result) = result else {
            return true;
        };
        let hints = {
            let Some(buffer) = self.buffers.get(buffer_idx) else {
                return true;
            };
            crate::lsp::parse_inlay_hints(result, &|line| {
                (line < buffer.line_count()).then(|| buffer.line_text(line))
            })
        };
        if let Some(buffer) = self.buffers.get_mut(buffer_idx) {
            buffer.inlay_hints = hints;
        }
        true
    }

    /// Collects a finished project search's report. Called from the loop,
    /// like the LSP and terminal pumps.
    pub(crate) fn pump_search(&mut self) {
        let report = self.search_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        let Some(report) = report else {
            return;
        };
        self.search_rx = None;
        self.show_search_results(&report);
    }

    /// `:help`: the ex vocabulary and global keys in a list buffer.
    fn show_help(&mut self) {
        self.show_list("help", EX_HELP, Vec::new(), "help".to_owned());
    }

    /// Builds the results buffer for a finished search — one `path:line:col`
    /// line per hit — and shows it as the active list buffer.
    fn show_search_results(&mut self, report: &crate::search::SearchReport) {
        let count = report.hits.len();
        if count == 0 {
            self.message_info(format!("grep: no matches for {}", report.pattern));
            return;
        }
        let truncated = report.truncated;
        let mut text = String::new();
        let mut targets = Vec::new();
        for hit in &report.hits {
            let shown = hit.path.strip_prefix(&report.root).unwrap_or(&hit.path);
            let col = crate::lsp::utf16_col_to_char(&hit.text, hit.col16);
            // Writing to a String never fails.
            #[expect(clippy::let_underscore_must_use, reason = "String writes cannot fail")]
            let _ = writeln!(
                text,
                "{}:{}:{}  {}",
                shown.display(),
                hit.line + 1,
                col + 1,
                hit.text
            );
            targets.push(LineTarget {
                path: hit.path.clone(),
                line: hit.line,
                col16: hit.col16,
            });
        }
        let suffix = if truncated { " (truncated)" } else { "" };
        self.show_list(
            "grep",
            &text,
            targets,
            format!("grep: {count} matches{suffix}"),
        );
    }

    /// Processes a finished task report: its diagnostics become a
    /// quickfix-style list buffer with jump targets.
    pub(crate) fn pump_task(&mut self) {
        let report = self.task_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        let Some(report) = report else {
            return;
        };
        self.task_rx = None;
        if let Some(error) = report.error {
            self.message_error(error);
            return;
        }
        self.show_task_results(&report);
    }

    /// `:task <name>`: run one of the compiled-in check tasks (cargo,
    /// ruff, ty) as a child process; its JSON output is parsed into
    /// diagnostics and reported through a channel the loop pumps.
    fn run_task(&mut self, tail: &str) {
        let name = tail.trim();
        let Some(spec) = crate::task::TASKS
            .iter()
            .find(|spec| spec.name == name)
            .copied()
        else {
            let known = "(cargo, ruff, ty)";
            if name.is_empty() {
                self.message_error(format!("usage: :task <name> {known}"));
            } else {
                self.message_error(format!("task: unknown task: {name} {known}"));
            }
            return;
        };
        let Ok(root) = std::env::current_dir() else {
            self.message_error("task: no current directory");
            return;
        };
        // A second task replaces the first; the old worker's send then
        // fails and its thread ends.
        self.task_rx = None;
        self.task_rx = Some(crate::task::spawn(spec, root));
        self.message_info(format!("task {}: running...", spec.name));
    }

    /// Builds the results buffer for a finished task — one
    /// `path:line:col  severity code: message` line per diagnostic — and
    /// shows it as the active list buffer.
    fn show_task_results(&mut self, report: &crate::task::TaskReport) {
        let count = report.diagnostics.len();
        if count == 0 {
            self.message_info(format!("task {}: clean", report.name));
            return;
        }
        let mut text = String::new();
        let mut targets = Vec::new();
        for entry in &report.diagnostics {
            let diagnostic = &entry.diagnostic;
            let shown = entry.path.strip_prefix(&report.root).unwrap_or(&entry.path);
            let code = if diagnostic.code.is_empty() {
                String::new()
            } else {
                format!(" {}", diagnostic.code)
            };
            // Writing to a String never fails.
            #[expect(clippy::let_underscore_must_use, reason = "String writes cannot fail")]
            let _ = writeln!(
                text,
                "{}:{}:{}  {}{code}: {}",
                shown.display(),
                diagnostic.line + 1,
                diagnostic.col + 1,
                severity_word(diagnostic.severity),
                diagnostic.message
            );
            targets.push(LineTarget {
                path: entry.path.clone(),
                line: diagnostic.line,
                col16: entry.col16,
            });
        }
        let suffix = if report.truncated { " (truncated)" } else { "" };
        self.show_list(
            &format!("task-{}", report.name),
            &text,
            targets,
            format!("task {}: {count} diagnostics{suffix}", report.name),
        );
    }

    /// `:debug [file]` / `:debug stop`: runs a compiled-in debug adapter
    /// for a Python file, streams the program's output into a `[debug]`
    /// buffer split below the source, and ends the session on `stop` or
    /// when the program exits.
    fn run_debug(&mut self, tail: &str) {
        let argument = tail.trim();
        if argument == "stop" {
            self.stop_debug();
            return;
        }
        if self.dap.is_some() {
            self.message_error("debug: a session is running (:debug stop ends it)");
            return;
        }
        // The file: the argument, else whatever the active pane shows.
        let resolved = if argument.is_empty() {
            let Some(path) = self
                .leaf()
                .and_then(|leaf| self.buffers.get(leaf.buffer))
                .and_then(|buffer| buffer.path.clone())
            else {
                self.message_error("usage: :debug [file]");
                return;
            };
            path
        } else {
            Path::new(argument).to_path_buf()
        };
        // A buffer may carry the path exactly as it was given; the adapter
        // and its debuggee need an absolute one. Absolute first (works for
        // files that do not exist yet), then canonical for symlink identity.
        let absolute = std::path::absolute(&resolved).unwrap_or_else(|_| resolved.clone());
        let path = std::fs::canonicalize(&absolute).unwrap_or(absolute);
        let language = config::language_for(Some(&path));
        let Some(spec) = config::debug_adapter_for(&language) else {
            self.message_error(format!("debug: no adapter for {} files", language.name));
            return;
        };
        // An open buffer for the file, or a fresh one.
        let buffer_idx = match self.buffers.iter().position(|buffer| {
            buffer.path.as_ref().is_some_and(|open| {
                std::fs::canonicalize(open).is_ok_and(|canonical| canonical == path)
            })
        }) {
            Some(idx) => idx,
            None => match self.open_buffer(&path) {
                Some(idx) => idx,
                None => return,
            },
        };
        let client = match crate::dap::DapClient::spawn(spec.program, spec.args, path.parent()) {
            Ok(client) => client,
            Err(error) => {
                self.message_error(format!("debug: {error}"));
                return;
            }
        };
        // Show the source, then the output buffer below it. Focus lands on
        // the source pane so navigation works there.
        if self.leaf().is_some_and(|leaf| leaf.terminal.is_some()) {
            self.split_active(Split::Rows, Some(buffer_idx));
        } else if let Some(leaf) = self
            .root
            .as_mut()
            .and_then(|root| root.find_mut(self.active))
        {
            leaf.buffer = buffer_idx;
            leaf.top_line = 0;
            leaf.top_seg = 0;
            self.ensure_visible();
        }
        let source_pane = self.active;
        let output_idx = {
            let buffer = Buffer::from_text("[debug]", "", None, config::language_for(None));
            self.buffers.push(buffer);
            self.buffers.len().saturating_sub(1)
        };
        self.split_active(Split::Rows, Some(output_idx));
        let output_pane = self.active;
        self.active = source_pane;
        let mut session = DapSession {
            client,
            output: output_idx,
            output_pane,
            source: buffer_idx,
            path: path.clone(),
            thread: None,
            vars_pending: false,
        };
        // debugpy starts the debuggee on `launch` but holds it until
        // `configurationDone`; the `initialized` event (sent after launch)
        // is the cue to finish the handshake — see pump_dap.
        session.client.request(
            "initialize",
            &serde_json::json!({
                "adapterID": "python",
                "columnsStartAt1": true,
                "linesStartAt1": true,
            }),
        );
        session.client.request(
            "launch",
            &serde_json::json!({
                "program": path,
                "stopOnEntry": false,
            }),
        );
        self.dap = Some(session);
        self.message_info(format!("debug: starting {}...", path.display()));
    }

    /// Processes adapter messages: finishes the handshake when the adapter
    /// is ready, appends program output to the `[debug]` buffer, and ends
    /// the session when the program exits. Called from the loop.
    pub(crate) fn pump_dap(&mut self) {
        let mut events: Vec<crate::dap::DapIncoming> = Vec::new();
        if let Some(session) = self.dap.as_mut() {
            while let Some(event) = session.client.try_recv() {
                if matches!(event, crate::dap::DapIncoming::Exited) {
                    session.client.mark_exited();
                }
                events.push(event);
            }
        }
        for event in events {
            self.handle_dap(event);
        }
    }

    /// Acts on one adapter message.
    fn handle_dap(&mut self, event: crate::dap::DapIncoming) {
        match event {
            crate::dap::DapIncoming::Response {
                command,
                success,
                message,
                body,
            } => {
                if command == "disconnect" {
                    // The adapter confirmed: the session is over, and
                    // dropping the client kills it.
                    self.dap = None;
                    self.message_info("debug: session ended");
                    return;
                }
                if !success {
                    if let Some(session) = self.dap.as_mut() {
                        session.vars_pending = false;
                    }
                    self.message_error(format!(
                        "debug: {command} failed: {}",
                        message.unwrap_or_default()
                    ));
                    return;
                }
                match command.as_str() {
                    "stackTrace" => self.dap_stack_traced(&body),
                    "variables" => self.dap_variables(&body),
                    _ => {}
                }
            }
            crate::dap::DapIncoming::Event { event, body } => match event.as_str() {
                "initialized" => {
                    // The adapter is up; the debuggee waits for
                    // configurationDone before running. Breakpoints go
                    // first so the debuggee starts with them in place.
                    self.send_breakpoints();
                    if let Some(session) = self.dap.as_mut() {
                        session
                            .client
                            .request("configurationDone", &serde_json::json!({}));
                    }
                }
                "output" => self.dap_append_output(&body),
                "stopped" => {
                    let reason = body
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let thread = body.get("threadId").and_then(serde_json::Value::as_i64);
                    if let Some(session) = self.dap.as_mut() {
                        session.thread = thread;
                        // The top frame of the stopped thread moves the
                        // cursor to the stop (and feeds `:vars`).
                        if let Some(thread) = thread {
                            session
                                .client
                                .request("stackTrace", &serde_json::json!({"threadId": thread}));
                        }
                    }
                    self.message_info(format!("debug: stopped ({reason})"));
                }
                "continued" => {
                    // The debuggee is running again; stepping requests
                    // need a stopped thread.
                    if let Some(session) = self.dap.as_mut() {
                        session.thread = None;
                    }
                }
                "exited" => {
                    let code = body
                        .get("exitCode")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or_default();
                    self.dap_append_line(&format!("process exited (code {code})"));
                    self.stop_debug();
                }
                // process/thread/module/debugpySockets and anything else:
                // not part of the session view.
                _ => {}
            },
            crate::dap::DapIncoming::Exited => {
                self.message_error("debug: the adapter exited");
                self.dap = None;
            }
        }
    }

    /// The `stackTrace` reply: the top frame drives `:vars` when one is in
    /// flight; otherwise it moves the source cursor to the stopped line.
    fn dap_stack_traced(&mut self, body: &serde_json::Value) {
        let Some(frame) = body
            .get("stackFrames")
            .and_then(serde_json::Value::as_array)
            .and_then(|frames| frames.first())
        else {
            if let Some(session) = self.dap.as_mut() {
                session.vars_pending = false;
            }
            return;
        };
        let pending = self
            .dap
            .as_ref()
            .is_some_and(|session| session.vars_pending);
        if pending {
            let reference = frame.get("id").and_then(serde_json::Value::as_i64);
            if let (Some(session), Some(reference)) = (self.dap.as_mut(), reference) {
                session.client.request(
                    "variables",
                    &serde_json::json!({"variablesReference": reference}),
                );
            }
            return;
        }
        if let Some(line) = frame.get("line").and_then(serde_json::Value::as_i64) {
            self.dap_jump_to_line(line);
        }
    }

    /// The `variables` reply: the stopped frame's top-level variables, one
    /// `name = value` line each, as a list buffer.
    fn dap_variables(&mut self, body: &serde_json::Value) {
        let Some(session) = self.dap.as_mut() else {
            return;
        };
        if !session.vars_pending {
            return;
        }
        session.vars_pending = false;
        let Some(vars) = body.get("variables").and_then(serde_json::Value::as_array) else {
            return;
        };
        let mut text = String::new();
        for var in vars {
            let name = var
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let value = var
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            // One variable per line, like the other list buffers: keep the
            // first line of a multiline value.
            let first = value.lines().next().unwrap_or_default();
            // Writing to a String never fails.
            #[expect(clippy::let_underscore_must_use, reason = "String writes cannot fail")]
            let _ = writeln!(text, "{name} = {first}");
        }
        let count = vars.len();
        self.show_list(
            "variables",
            &text,
            Vec::new(),
            format!("debug: {count} variables"),
        );
    }

    /// Moves the source cursor to a stopped frame's line (DAP lines are
    /// 1-based) and scrolls it into view.
    fn dap_jump_to_line(&mut self, line: i64) {
        let Some(source) = self.dap.as_ref().map(|session| session.source) else {
            return;
        };
        if line < 1 {
            return;
        }
        if let Some(buffer) = self.buffers.get_mut(source) {
            let last = buffer.line_count().saturating_sub(1);
            let target = usize::try_from(line - 1).unwrap_or(usize::MAX).min(last);
            buffer.cursor = buffer.line_start(target);
        }
        self.ensure_visible();
    }

    /// `:cont`/`:over`/`:in`/`:out`: continue or step the stopped debuggee.
    fn dap_step(&mut self, command: &str) {
        let Some(session) = self.dap.as_mut() else {
            self.message_error("debug: no session");
            return;
        };
        let Some(thread) = session.thread else {
            self.message_error("debug: not stopped");
            return;
        };
        session
            .client
            .request(command, &serde_json::json!({"threadId": thread}));
    }

    /// `:vars`: the top-level variables of the stopped frame. The round
    /// trip is `stackTrace` (for the frame) then `variables`, both async;
    /// a second `:vars` while one is in flight is ignored.
    fn dap_vars(&mut self) {
        let Some(session) = self.dap.as_mut() else {
            self.message_error("debug: no session");
            return;
        };
        if session.vars_pending {
            return;
        }
        let Some(thread) = session.thread else {
            self.message_error("debug: not stopped");
            return;
        };
        session.vars_pending = true;
        session
            .client
            .request("stackTrace", &serde_json::json!({"threadId": thread}));
    }

    /// Appends a program `output` event's text to the `[debug]` buffer.
    /// Adapter telemetry is not program output and is skipped.
    fn dap_append_output(&mut self, body: &serde_json::Value) {
        let category = body
            .get("category")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if category == "telemetry" {
            return;
        }
        if let Some(text) = body.get("output").and_then(serde_json::Value::as_str) {
            self.dap_append(text);
        }
    }

    /// Appends one line to the `[debug]` buffer.
    fn dap_append_line(&mut self, line: &str) {
        self.dap_append(&format!("{line}\n"));
    }

    /// Appends text to the `[debug]` buffer and scrolls its pane to the
    /// newest output, `tail -f` style: the last pane-full of lines stays
    /// visible with the newest at the bottom. Program output is not the
    /// user's edit, so the buffer never becomes dirty.
    fn dap_append(&mut self, text: &str) {
        let Some((output, pane)) = self
            .dap
            .as_ref()
            .map(|session| (session.output, session.output_pane))
        else {
            return;
        };
        if let Some(buffer) = self.buffers.get_mut(output) {
            let at = buffer.len_chars();
            buffer.insert(at, text);
            buffer.dirty = false;
        }
        let top = match (self.root.as_ref(), self.buffers.get(output)) {
            (Some(root), Some(buffer)) => {
                let Some(rect) = root.rect_of(self.content_rect(), pane) else {
                    return;
                };
                // One row of the rect is the pane's status line.
                let status = u16::from(rect.height >= 2);
                let content_height = usize::from(rect.height.saturating_sub(status));
                let text_width = self.text_width(rect, buffer);
                let wrap = self.config.options.wrap;
                // Walk back over a pane-full of visual rows (soft wrap
                // included) so the newest line lands at the bottom.
                let mut top = buffer.line_count();
                let mut rows = 0;
                while top > 0 && rows < content_height {
                    top -= 1;
                    rows += layout::line_rows(buffer, top, text_width, wrap).len();
                }
                top
            }
            _ => return,
        };
        if let Some(leaf) = self.root.as_mut().and_then(|root| root.find_mut(pane)) {
            leaf.top_line = top;
            leaf.top_seg = 0;
        }
    }

    /// Ends the session: asks the adapter to disconnect (which kills the
    /// debuggee); the client is dropped when the adapter replies.
    fn stop_debug(&mut self) {
        let Some(session) = self.dap.as_mut() else {
            self.message_error("debug: no session");
            return;
        };
        session.client.request(
            "disconnect",
            &serde_json::json!({"terminateDebuggee": true}),
        );
    }

    /// F9: toggle a breakpoint on the cursor's line in the active buffer.
    /// Breakpoints are recorded even without a session (they show in the
    /// gutter and go out when `:debug` launches); when the buffer is the
    /// one being debugged, the adapter is updated right away.
    pub(crate) fn toggle_breakpoint(&mut self) {
        let Some(idx) = self.leaf().map(|leaf| leaf.buffer) else {
            return;
        };
        let Some(buffer) = self.buffers.get_mut(idx) else {
            return;
        };
        let line = buffer.line_of(buffer.cursor);
        if !buffer.breakpoints.remove(&line) {
            buffer.breakpoints.insert(line);
        }
        let debugged = self
            .dap
            .as_ref()
            .is_some_and(|session| session.source == idx);
        if debugged {
            self.send_breakpoints();
        }
    }

    /// Pushes the debugged buffer's breakpoints to the adapter. DAP lines
    /// are 1-based.
    fn send_breakpoints(&mut self) {
        let Some(session) = self.dap.as_mut() else {
            return;
        };
        let Some(buffer) = self.buffers.get(session.source) else {
            return;
        };
        let points: Vec<serde_json::Value> = buffer
            .breakpoints
            .iter()
            .map(|line| serde_json::json!({"line": line.saturating_add(1)}))
            .collect();
        let path = session.path.display().to_string();
        session.client.request(
            "setBreakpoints",
            &serde_json::json!({
                "source": {"path": path, "name": buffer.name},
                "breakpoints": points,
            }),
        );
    }

    /// `:git` and its subcommands: status is the default, `diff [path]`
    /// shows the unified diff of the unstaged changes, `blame <path>` the
    /// per-line attribution of a worktree file.
    fn run_git(&mut self, tail: &str) {
        let tail = tail.trim();
        let (command, rest) = tail
            .find(char::is_whitespace)
            .map_or((tail, ""), |index| tail.split_at(index));
        match command {
            "" => self.show_git_status(),
            "diff" => {
                let path = rest.trim();
                if path.is_empty() {
                    self.show_git_diff(None);
                } else {
                    self.show_git_diff(Some(Path::new(path)));
                }
            }
            "blame" => {
                let path = rest.trim();
                if path.is_empty() {
                    self.message_error("git blame: a path is required");
                } else {
                    self.show_git_blame(Path::new(path));
                }
            }
            other => self.message_error(format!("git: unknown subcommand: {other}")),
        }
    }

    /// `:git status`: the porcelain status of the repository containing the
    /// cwd as a list buffer; Enter on a line opens the file it names.
    fn show_git_status(&mut self) {
        let root = match std::env::current_dir() {
            Ok(root) => root,
            Err(error) => {
                self.message_error(format!("git: {error}"));
                return;
            }
        };
        let entries = match crate::git::status(&root) {
            Ok(entries) => entries,
            Err(message) => {
                self.message_error(message);
                return;
            }
        };
        if entries.is_empty() {
            self.message_info("git: no changes");
            return;
        }
        let mut text = String::new();
        let mut targets = Vec::new();
        for entry in &entries {
            // Writing to a String never fails.
            #[expect(clippy::let_underscore_must_use, reason = "String writes cannot fail")]
            let _ = writeln!(text, "{}", entry.line);
            targets.push(LineTarget {
                path: entry.path.clone(),
                line: 0,
                col16: 0,
            });
        }
        let count = entries.len();
        self.show_list("git", &text, targets, format!("git: {count} changes"));
    }

    /// `:git diff [path]`: the unified diff of the unstaged changes, as a
    /// buffer for reading; the lines are not jump targets.
    fn show_git_diff(&mut self, path: Option<&Path>) {
        let root = match std::env::current_dir() {
            Ok(root) => root,
            Err(error) => {
                self.message_error(format!("git: {error}"));
                return;
            }
        };
        let files = match crate::git::diff(&root, path) {
            Ok(files) => files,
            Err(message) => {
                self.message_error(message);
                return;
            }
        };
        if files.is_empty() {
            self.message_info("git diff: no unstaged changes");
            return;
        }
        let mut text = String::new();
        for file in &files {
            // Each rendered file already ends with a newline.
            text.push_str(file);
        }
        let count = files.len();
        self.show_list(
            "git-diff",
            &text,
            Vec::new(),
            format!("git diff: {count} files changed"),
        );
    }

    /// `:git blame <path>`: the per-line attribution of a worktree file
    /// against HEAD, like `git blame`. Each rendered line jumps to the
    /// corresponding line of the file.
    fn show_git_blame(&mut self, path: &Path) {
        let root = match std::env::current_dir() {
            Ok(root) => root,
            Err(error) => {
                self.message_error(format!("git: {error}"));
                return;
            }
        };
        let output = match crate::git::blame(&root, path) {
            Ok(output) => output,
            Err(message) => {
                self.message_error(message);
                return;
            }
        };
        if output.lines.is_empty() {
            self.message_info("git blame: the file is empty");
            return;
        }
        let mut text = String::new();
        let mut targets = Vec::new();
        for (index, line) in output.lines.iter().enumerate() {
            // Writing to a String never fails.
            #[expect(clippy::let_underscore_must_use, reason = "String writes cannot fail")]
            let _ = writeln!(text, "{line}");
            targets.push(LineTarget {
                path: output.path.clone(),
                line: index,
                col16: 0,
            });
        }
        let count = output.lines.len();
        self.show_list(
            "git-blame",
            &text,
            targets,
            format!("git blame: {count} lines"),
        );
    }

    /// Creates a list buffer from `text` with one jump target per line,
    /// records it as the active list, and shows it in the active pane. A
    /// terminal pane keeps its shell and the list opens in its own
    /// horizontal split, quickfix-style.
    fn show_list(&mut self, name: &str, text: &str, targets: Vec<LineTarget>, message: String) {
        let buffer_idx = {
            let buffer = Buffer::from_text(name, text, None, config::language_for(None));
            self.buffers.push(buffer);
            self.buffers.len().saturating_sub(1)
        };
        self.list = Some(ListBuffer {
            buffer_idx,
            targets,
        });
        let pane = self.active;
        let is_terminal = self
            .root
            .as_ref()
            .and_then(|root| root.find(pane))
            .is_some_and(|leaf| leaf.terminal.is_some());
        self.message_info(message);
        if is_terminal {
            // A terminal pane keeps its shell; the list opens beside it.
            self.split_active(Split::Rows, Some(buffer_idx));
        } else if let Some(leaf) = self.root.as_mut().and_then(|root| root.find_mut(pane)) {
            leaf.buffer = buffer_idx;
            leaf.top_line = 0;
            leaf.top_seg = 0;
            self.ensure_visible();
        }
    }

    /// Sends a `didChange` for the active buffer after a save so the server
    /// republishes diagnostics.
    fn lsp_did_change_active(&mut self) {
        let Some(buffer_idx) = self.leaf().map(|leaf| leaf.buffer) else {
            return;
        };
        let Some(uri) = self
            .buffers
            .get(buffer_idx)
            .and_then(|b| b.path.as_ref())
            .map(|p| crate::lsp::path_to_uri(p))
        else {
            return;
        };
        let Some(text) = self.buffers.get(buffer_idx).map(Buffer::text) else {
            return;
        };
        for client in &mut self.lsp {
            if client.documents.values().any(|b| *b == buffer_idx) {
                client.did_change(&uri, &text);
                return;
            }
        }
    }

    pub(crate) fn resize(&mut self, size: Size) {
        self.size = size;
        self.sync_terminal_sizes();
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

    #[allow(
        clippy::too_many_lines,
        reason = "ex command dispatch is a large match"
    )]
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
        let range = match self.ex_range(line) {
            Ok(value) => value,
            Err(message) => {
                self.message_error(message);
                return;
            }
        };
        let (command, tail) = split_command(range.rest);
        if command.is_empty() {
            return;
        }
        // `:g` defaults to the whole file; every other range command defaults
        // to the current line.
        let (first, last) = match command {
            "g" | "global" | "g!" if !range.explicit => {
                let last = self
                    .buffer()
                    .map_or(0, Buffer::line_count)
                    .saturating_sub(1);
                (0, last)
            }
            _ => (range.first, range.last),
        };
        let arguments: Vec<&str> = tail.split_whitespace().collect();
        match command {
            "s" | "substitute" => self.substitute(first, last, tail),
            "g" | "global" => self.global(first, last, tail, false),
            "g!" => self.global(first, last, tail, true),
            "d" | "delete" => self.delete_lines(first, last),
            "y" | "yank" => self.yank_lines(first, last),
            "mark" | "ma" => match arguments.first().and_then(|arg| arg.chars().next()) {
                Some(name) if name.is_ascii_alphabetic() => {
                    if let Some(buffer) = self.buffer() {
                        let mark = buffer.cursor;
                        self.marks.insert(name, mark);
                    }
                }
                _ => self.message_error("usage: :mark <name>"),
            },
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
            "wq" => {
                if self.save_active() {
                    self.quit_now(0);
                }
            }
            "x" | "xit" => {
                // :x writes only when the buffer changed since the last save.
                let changed = self.buffer().is_some_and(|buffer| buffer.dirty);
                if !changed || self.save_active() {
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
            "term" | "terminal" => self.spawn_terminal(),
            "help" | "h" => self.show_help(),
            "symbols" | "sym" => self.request_symbols(),
            "grep" => self.start_grep(tail),
            "git" => self.run_git(tail),
            "task" => self.run_task(tail),
            "debug" => self.run_debug(tail),
            "cont" | "continue" => self.dap_step("continue"),
            "over" | "next" => self.dap_step("next"),
            "in" | "stepin" => self.dap_step("stepIn"),
            "out" | "stepout" => self.dap_step("stepOut"),
            "vars" | "variables" => self.dap_vars(),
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

    /// Resolves the leading range of an ex line, if there is one.
    fn ex_range<'a>(&self, line: &'a str) -> Result<ExRange<'a>, String> {
        let text = line.trim_start();
        let Some(first_char) = text.chars().next() else {
            return Ok(self.ex_current(line, false));
        };
        if !matches!(first_char, '0'..='9' | '%' | '.' | '$' | '\'') {
            return Ok(self.ex_current(line, false));
        }
        let count = self.buffer().map_or(1, Buffer::line_count);
        let last = count.saturating_sub(1);
        let current = self
            .buffer()
            .map_or(0, |buffer| buffer.line_of(buffer.cursor));
        let whole_file = first_char == '%';
        let (first, mut rest) = if whole_file {
            (0, text.get(1..).unwrap_or_default())
        } else {
            self.ex_range_end(text, current, last)?
        };
        let mut second = first;
        if rest.starts_with(',') {
            rest = rest.get(1..).unwrap_or_default();
            let (value, remainder) = self.ex_range_end(rest, current, last)?;
            second = value;
            rest = remainder;
        }
        if whole_file {
            second = last;
        }
        let first = first.min(last);
        let second = second.min(last);
        Ok(ExRange {
            first: first.min(second),
            last: first.max(second),
            rest,
            explicit: true,
        })
    }

    fn ex_current<'a>(&self, line: &'a str, explicit: bool) -> ExRange<'a> {
        let current = self
            .buffer()
            .map_or(0, |buffer| buffer.line_of(buffer.cursor));
        ExRange {
            first: current,
            last: current,
            rest: line,
            explicit,
        }
    }

    /// Parses one range endpoint, returning its line and the remaining text.
    fn ex_range_end<'a>(
        &self,
        text: &'a str,
        current: usize,
        last: usize,
    ) -> Result<(usize, &'a str), String> {
        let mut chars = text.chars();
        let Some(first) = chars.next() else {
            return Err("E471: argument required".to_owned());
        };
        let rest = text.get(first.len_utf8()..).unwrap_or_default();
        match first {
            '.' => Ok((current, rest)),
            '$' => Ok((last, rest)),
            '\'' => {
                let Some(name) = chars.next() else {
                    return Err("E471: argument required".to_owned());
                };
                let index = self
                    .marks
                    .get(&name)
                    .copied()
                    .ok_or_else(|| format!("E20: mark not set: {name}"))?;
                let line = self.buffer().map_or(0, |buffer| buffer.line_of(index));
                Ok((line, rest.get(name.len_utf8()..).unwrap_or_default()))
            }
            '0'..='9' => {
                let mut value = 0_usize;
                let mut used = 0_usize;
                for (offset, c) in text.char_indices() {
                    let Some(digit) = c.to_digit(10) else {
                        break;
                    };
                    value = value
                        .saturating_mul(10)
                        .saturating_add(usize::try_from(digit).unwrap_or(usize::MAX));
                    used = offset + c.len_utf8();
                }
                Ok((
                    value.saturating_sub(1),
                    text.get(used..).unwrap_or_default(),
                ))
            }
            _ => Err(format!("E488: trailing characters: {text}")),
        }
    }

    /// `:[range]s/pattern/replacement/[flags]`
    fn substitute(&mut self, first: usize, last: usize, tail: &str) {
        let Some((pattern, replacement, flags)) = parse_substitute(tail) else {
            self.message_error("usage: :[range]s/pattern/replacement/[g|i]");
            return;
        };
        let mut count = 0_usize;
        let mut lines = 0_usize;
        if let Some(buffer) = self.buffer_mut() {
            let last = last.min(buffer.line_count().saturating_sub(1));
            buffer.begin_group();
            for line in first..=last {
                let text = buffer.line_text(line);
                let Some((replaced, hits)) = substitute_text(&text, &pattern, &replacement, flags)
                else {
                    continue;
                };
                if hits == 0 {
                    continue;
                }
                count += hits;
                lines += 1;
                let start = buffer.line_start(line);
                let end = buffer.line_end(line);
                buffer.replace(start, end, &replaced);
            }
            buffer.end_group();
            let line = first.min(buffer.line_count().saturating_sub(1));
            buffer.cursor = buffer.line_start(line);
        }
        if count == 0 {
            self.message_error("E486: pattern not found");
            return;
        }
        let plural = if lines == 1 { "" } else { "s" };
        self.message_info(format!(
            "{count} substitution{plural} on {lines} line{plural}"
        ));
    }

    /// `:[range]g[/pattern]/command`, with `:g!` inverting the match.
    fn global(&mut self, first: usize, last: usize, tail: &str, invert: bool) {
        let Some((pattern, command)) = parse_global(tail) else {
            self.message_error("usage: :[range]g/pattern/[d|p|s/pat/rep/[flags]]");
            return;
        };
        let hits: Vec<usize> = {
            let Some(buffer) = self.buffer() else {
                return;
            };
            let last = last.min(buffer.line_count().saturating_sub(1));
            (first..=last)
                .filter(|line| {
                    let text = buffer.line_text(*line);
                    let matched =
                        !pattern.is_empty() && find_literal(&text, &pattern, false).is_some();
                    matched != invert
                })
                .collect()
        };
        let mut done = 0_usize;
        for line in hits.iter().rev() {
            match &command {
                GlobalCommand::Delete => self.delete_lines(*line, *line),
                GlobalCommand::Print => {
                    if let Some(buffer) = self.buffer() {
                        let text = buffer.line_text(*line);
                        self.message_info(text);
                    }
                }
                GlobalCommand::Substitute(tail) => self.substitute(*line, *line, tail),
                GlobalCommand::Nothing => {}
            }
            done += 1;
        }
        if done == 0 {
            self.message_error("E486: pattern not found");
        }
    }

    /// `:[range]d`
    fn delete_lines(&mut self, first: usize, last: usize) {
        let Some(buffer) = self.buffer_mut() else {
            return;
        };
        let last = last.min(buffer.line_count().saturating_sub(1));
        if first > last {
            return;
        }
        let start = buffer.line_start(first);
        let mut end = buffer.line_end(last);
        if end < buffer.len_chars() && buffer.char_at(end) == Some('\n') {
            end += 1;
        }
        buffer.begin_group();
        buffer.delete(start, end);
        buffer.end_group();
        let line = first.min(buffer.line_count().saturating_sub(1));
        buffer.cursor = buffer.line_start(line);
        self.reset_vim_state();
    }

    /// `:[range]y`
    fn yank_lines(&mut self, first: usize, last: usize) {
        let text = {
            let Some(buffer) = self.buffer() else {
                return;
            };
            let last = last.min(buffer.line_count().saturating_sub(1));
            if first > last {
                return;
            }
            let start = buffer.line_start(first);
            let mut end = buffer.line_end(last);
            if end < buffer.len_chars() && buffer.char_at(end) == Some('\n') {
                end += 1;
            }
            buffer.slice_text(start, end)
        };
        vim::store(self, text, true, true);
    }

    fn reset_vim_state(&mut self) {
        self.mode = Mode::Normal;
        self.visual_anchor = None;
        self.count = None;
        self.pending = None;
        self.ensure_visible();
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
            Command::Symbols => self.request_symbols(),
            Command::Git => self.show_git_status(),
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
                buffer.saved_len_bytes(),
            )
        });
        match outcome {
            Some((Ok(()), name, lines, bytes)) => {
                self.message_info(format!("\"{name}\" {lines}L, {bytes}B written"));
                self.lsp_did_change_active();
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
                buffer.saved_len_bytes(),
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
        self.ensure_lsp_open(id);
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
            terminal: None,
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

    /// The grid size (rows, cols) a terminal pane of `leaf_id` should use:
    /// the pane rect minus its one-row status line.
    fn terminal_grid_size(&self, leaf_id: u64) -> (u16, u16) {
        let fallback = self.content_rect();
        let rect = self.pane_rect(leaf_id).unwrap_or(fallback);
        let status = u16::from(rect.height >= 2);
        let rows = rect.height.saturating_sub(status).max(1);
        let cols = rect.width.max(1);
        (rows, cols)
    }

    /// Spawns a shell in a new pane split from the active leaf (`:term`).
    fn spawn_terminal(&mut self) {
        let Some(leaf) = self.leaf() else {
            return;
        };
        let id = self.next_pane;
        self.next_pane += 1;
        let new_leaf = Leaf {
            id,
            buffer: leaf.buffer,
            terminal: None,
            top_line: 0,
            top_seg: 0,
            desired: None,
        };
        if let Some(root) = self.root.as_mut() {
            root.split(leaf.id, new_leaf, Split::Rows);
        }
        self.active = id;
        self.ensure_visible();
        self.attach_terminal(id);
    }

    /// Spawns a shell and binds it to the existing leaf `leaf_id`, entering
    /// terminal mode on success.
    fn attach_terminal(&mut self, leaf_id: u64) {
        let (rows, cols) = self.terminal_grid_size(leaf_id);
        let shell = std::env::var("SHELL").unwrap_or_else(|_| String::from("/bin/sh"));
        let mut cmd = portable_pty::CommandBuilder::new(&shell);
        cmd.env("TERM", "xterm-256color");

        match crate::pty::PtyChild::spawn(cmd, rows, cols) {
            Ok(pty) => {
                let term_idx = self.terminals.len();
                self.terminals.push(crate::term::Terminal::new(cols, rows));
                self.ptys.push(pty);
                if let Some(root) = self.root.as_mut()
                    && let Some(leaf) = root.find_mut(leaf_id)
                {
                    leaf.terminal = Some(term_idx);
                }
                self.mode = Mode::Terminal;
            }
            Err(error) => {
                self.message_error(format!("terminal: {error}"));
            }
        }
    }

    /// Workspace launch with no files: turn the root pane into a terminal
    /// (tmux-replacement behaviour — the shell is what you land in).
    pub(crate) fn init_workspace_terminal(&mut self) {
        let Some(root_leaf) = self
            .root
            .as_ref()
            .and_then(|root| root.leaves().first().copied())
        else {
            return;
        };
        self.attach_terminal(root_leaf.id);
    }

    /// Re-syncs every terminal pane's grid and pty to its current pane size.
    fn sync_terminal_sizes(&mut self) {
        let targets: Vec<(usize, u64)> = self.root.as_ref().map_or_else(Vec::new, |root| {
            root.leaves()
                .iter()
                .filter_map(|leaf| leaf.terminal.map(|idx| (idx, leaf.id)))
                .collect()
        });
        for (idx, leaf_id) in targets {
            let (rows, cols) = self.terminal_grid_size(leaf_id);
            if let Some(terminal) = self.terminals.get_mut(idx) {
                terminal.resize(cols, rows);
            }
            if let Some(pty) = self.ptys.get_mut(idx) {
                pty.resize(rows, cols);
            }
        }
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

    /// Moves the cursor to the next (`forward`) or previous diagnostic in the
    /// active buffer, wrapping around, and shows its message.
    pub(crate) fn diagnostic_jump(&mut self, forward: bool) {
        // Compute the cursor destination under an immutable borrow, cloning
        // the target diagnostic so the borrow ends before we mutate.
        let plan = self.buffer().and_then(|buffer| {
            if buffer.diagnostics.is_empty() {
                return None;
            }
            let current = (
                buffer.line_of(buffer.cursor),
                usize::from(buffer.column_at(buffer.cursor)),
            );
            let target = if forward {
                buffer
                    .diagnostics
                    .iter()
                    .find(|d| (d.line, d.col) > current)
                    .or_else(|| buffer.diagnostics.first())
            } else {
                buffer
                    .diagnostics
                    .iter()
                    .rev()
                    .find(|d| (d.line, d.col) < current)
                    .or_else(|| buffer.diagnostics.last())
            }?;
            let line = target.line.min(buffer.line_count().saturating_sub(1));
            let line_start = buffer.line_start(line);
            let line_chars = buffer.line_end(line).saturating_sub(line_start);
            Some((
                line_start.saturating_add(target.col.min(line_chars)),
                target.clone(),
            ))
        });
        let Some((cursor, target)) = plan else {
            return;
        };
        if let Some(buffer) = self.buffer_mut() {
            buffer.cursor = cursor.min(buffer.len_chars());
        }
        let source = if target.source.is_empty() {
            String::new()
        } else {
            format!("{}: ", target.source)
        };
        self.message_info(format!(
            "{source}{}",
            target.message.replace(['\n', '\r'], " ")
        ));
        self.ensure_visible();
    }

    /// The client index, uri, and UTF-16 cursor position for a request on
    /// the active buffer's file. `None` for scratch buffers and when no
    /// running server handles the language.
    fn active_lsp_plan(&self) -> Option<(usize, String, usize, usize)> {
        let buffer_idx = self.leaf().map(|leaf| leaf.buffer)?;
        let (uri, line, col16) = self.buffers.get(buffer_idx).and_then(|buffer| {
            let path = buffer.path.as_ref()?;
            let uri = crate::lsp::path_to_uri(path);
            let line = buffer.line_of(buffer.cursor);
            let line_text = buffer.line_text(line);
            let char_col = usize::from(buffer.column_at(buffer.cursor));
            let col16 = crate::lsp::char_to_utf16_col(&line_text, char_col);
            Some((uri, line, col16))
        })?;
        let client_idx = self
            .lsp
            .iter()
            .position(|c| c.documents.values().any(|b| *b == buffer_idx))?;
        Some((client_idx, uri, line, col16))
    }

    /// Requests completion for the active buffer at the cursor. The popup
    /// appears when the server's reply is pumped in.
    pub(crate) fn request_completion(&mut self) {
        let Some((client_idx, uri, line, col16)) = self.active_lsp_plan() else {
            return;
        };
        let Some(buffer_idx) = self.leaf().map(|leaf| leaf.buffer) else {
            return;
        };
        let Some(client) = self.lsp.get_mut(client_idx) else {
            return;
        };
        let req_id = client.request_completion(&uri, line, col16);
        self.lsp_pending = Some(PendingRequest {
            client_idx,
            req_id,
            kind: PendingKind::Completion { buffer_idx },
        });
    }

    /// Requests the definition of the symbol under the cursor; the reply
    /// jumps there.
    pub(crate) fn request_definition(&mut self) {
        let pane = self.active;
        let Some((client_idx, uri, line, col16)) = self.active_lsp_plan() else {
            return;
        };
        let Some(client) = self.lsp.get_mut(client_idx) else {
            return;
        };
        let req_id = client.request_definition(&uri, line, col16);
        self.lsp_pending = Some(PendingRequest {
            client_idx,
            req_id,
            kind: PendingKind::Definition { pane },
        });
    }

    /// Requests references to the symbol under the cursor; the reply jumps
    /// to the first one and reports how many there are.
    pub(crate) fn request_references(&mut self) {
        let pane = self.active;
        let Some((client_idx, uri, line, col16)) = self.active_lsp_plan() else {
            return;
        };
        let Some(client) = self.lsp.get_mut(client_idx) else {
            return;
        };
        let req_id = client.request_references(&uri, line, col16);
        self.lsp_pending = Some(PendingRequest {
            client_idx,
            req_id,
            kind: PendingKind::References { pane },
        });
    }

    /// Requests the document symbols of the active buffer; the reply opens
    /// the symbol picker.
    pub(crate) fn request_symbols(&mut self) {
        let Some(buffer_idx) = self.leaf().map(|leaf| leaf.buffer) else {
            return;
        };
        let Some((client_idx, uri, _, _)) = self.active_lsp_plan() else {
            self.message_info("no language server for this file");
            return;
        };
        let Some(client) = self.lsp.get_mut(client_idx) else {
            return;
        };
        let req_id = client.request_document_symbol(&uri);
        self.lsp_pending = Some(PendingRequest {
            client_idx,
            req_id,
            kind: PendingKind::Symbols { buffer_idx },
        });
    }

    /// `:grep <pattern>`: search the project directory (the cwd) for a
    /// literal substring, smartcase like the in-buffer `/` search. The
    /// worker reports through a channel the loop pumps; the results land in
    /// their own buffer.
    fn start_grep(&mut self, pattern: &str) {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            self.message_error("usage: :grep <pattern>");
            return;
        }
        let Ok(root) = std::env::current_dir() else {
            self.message_error("grep: no current directory");
            return;
        };
        // A second search replaces the first; the old worker's send then
        // fails and its thread ends.
        self.search_rx = None;
        self.search_rx = Some(crate::search::spawn(root, pattern.to_owned()));
        self.message_info(format!("searching for {pattern}..."));
    }

    /// When the active buffer is a list buffer (`:grep` results, `:git`
    /// status/blame, `:task` diagnostics), jumps to the target on the
    /// cursor's line. Returns true when it consumed the key.
    pub(crate) fn jump_from_list(&mut self) -> bool {
        let Some(list) = self.list.as_ref() else {
            return false;
        };
        let Some(leaf) = self.leaf() else {
            return false;
        };
        if leaf.buffer != list.buffer_idx {
            return false;
        }
        let Some(buffer) = self.buffers.get(list.buffer_idx) else {
            return false;
        };
        let line = buffer.line_of(buffer.cursor);
        // Clone the target so the borrow ends before the jump mutates the
        // editor.
        let Some(target) = list.targets.get(line).cloned() else {
            return false;
        };
        let uri = crate::lsp::path_to_uri(&target.path);
        let pane = self.active;
        self.jump_to_location(pane, &uri, target.line, target.col16, 1);
        true
    }

    /// Handles a key while the symbol picker is open. The picker is modal:
    /// keys it does not consume are ignored.
    fn handle_symbol_key(&mut self, key: KeyPress) {
        let ctrl = key.mods.contains(Mods::CTRL);
        match key.key {
            Key::Esc => self.symbol_picker = None,
            Key::Enter => self.symbol_accept(),
            Key::Tab | Key::Down => self.symbol_move(true),
            Key::Up => self.symbol_move(false),
            Key::Char('n') if ctrl => self.symbol_move(true),
            Key::Char('p') if ctrl => self.symbol_move(false),
            Key::Backspace => {
                if let Some(picker) = &mut self.symbol_picker {
                    picker.query.pop();
                    picker.selected = 0;
                }
            }
            Key::Char(c) if !ctrl && !key.mods.contains(Mods::ALT) => {
                if let Some(picker) = &mut self.symbol_picker {
                    picker.query.push(c);
                    picker.selected = 0;
                }
            }
            Key::Char(_)
            | Key::Delete
            | Key::Insert
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Left
            | Key::Right
            | Key::F(_)
            | Key::Null => {}
        }
    }

    /// Moves the symbol selection down (`forward`) or up, wrapping.
    fn symbol_move(&mut self, forward: bool) {
        let Some(picker) = &mut self.symbol_picker else {
            return;
        };
        let count = picker.filtered().len();
        if count > 0 {
            picker.selected = if forward {
                (picker.selected + 1) % count
            } else {
                (picker.selected + count - 1) % count
            };
        }
    }

    /// Jumps to the selected symbol and closes the picker.
    fn symbol_accept(&mut self) {
        // Compute the jump plan under one borrow of the picker.
        let plan = self.symbol_picker.as_ref().and_then(|picker| {
            let filtered = picker.filtered();
            let &index = filtered.get(picker.selected)?;
            let symbol = picker.symbols.get(index)?;
            Some((picker.buffer_idx, symbol.line, symbol.col16))
        });
        let Some((buffer_idx, line, col16)) = plan else {
            return;
        };
        let uri = self
            .buffers
            .get(buffer_idx)
            .and_then(|buffer| buffer.path.as_ref())
            .map_or_else(String::new, |path| crate::lsp::path_to_uri(path));
        let pane = self.active;
        self.symbol_picker = None;
        if uri.is_empty() {
            return;
        }
        self.jump_to_location(pane, &uri, line, col16, 1);
    }

    /// Moves a pane to a location: reuses the buffer when its file is
    /// already open, otherwise opens it (and starts its server). `count` is
    /// how many locations the server returned; more than one is reported.
    fn jump_to_location(&mut self, pane: u64, uri: &str, line: usize, col16: usize, count: usize) {
        let path = crate::lsp::uri_to_path(uri);
        let existing = self
            .buffers
            .iter()
            .position(|b| b.path.as_deref() == Some(path.as_path()));
        let id = match existing {
            Some(id) => id,
            None => match self.open_buffer(&path) {
                Some(id) => {
                    self.ensure_lsp_open(id);
                    id
                }
                // open_buffer already reported the failure.
                None => return,
            },
        };
        let Some(root) = self.root.as_mut() else {
            return;
        };
        let Some(leaf) = root.find_mut(pane) else {
            // The pane closed while the request was in flight.
            return;
        };
        leaf.buffer = id;
        leaf.top_line = 0;
        leaf.top_seg = 0;
        if let Some(buffer) = self.buffers.get_mut(id) {
            let line = line.min(buffer.line_count().saturating_sub(1));
            let line_text = buffer.line_text(line);
            let col = crate::lsp::utf16_col_to_char(&line_text, col16);
            let line_chars = buffer
                .line_end(line)
                .saturating_sub(buffer.line_start(line));
            buffer.cursor = buffer.line_start(line).saturating_add(col.min(line_chars));
        }
        self.active = pane;
        self.mode = Mode::Normal;
        self.completion = None;
        if count > 1 {
            self.message_info(format!("{count} references"));
        }
        self.ensure_visible();
    }

    /// Moves the completion selection to the next item, wrapping.
    pub(crate) const fn completion_next(&mut self) {
        if let Some(completion) = &mut self.completion {
            let count = completion.items.len();
            if count > 0 {
                completion.selected = (completion.selected + 1) % count;
            }
        }
    }

    /// Moves the completion selection to the previous item, wrapping.
    pub(crate) const fn completion_prev(&mut self) {
        if let Some(completion) = &mut self.completion {
            let count = completion.items.len();
            if count > 0 {
                completion.selected = (completion.selected + count - 1) % count;
            }
        }
    }

    /// Closes the completion popup, leaving the buffer untouched.
    pub(crate) fn completion_dismiss(&mut self) {
        self.completion = None;
    }

    /// Applies the selected item's text edit to its buffer and closes.
    pub(crate) fn completion_accept(&mut self) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let Some(item) = completion.items.get(completion.selected) else {
            return;
        };
        let Some(text) = item.new_text.clone() else {
            return;
        };
        let buffer_idx = completion.buffer_idx;
        let Some(buffer) = self.buffers.get(buffer_idx) else {
            return;
        };
        // The char-index replacement range, from the textEdit (UTF-16 cols).
        let range = if let Some(((s_line, s_col), (e_line, e_col))) = item.range {
            let s_text = buffer.line_text(s_line);
            let e_text = buffer.line_text(e_line);
            let start = buffer.line_start(s_line) + crate::lsp::utf16_col_to_char(&s_text, s_col);
            let end = buffer.line_start(e_line) + crate::lsp::utf16_col_to_char(&e_text, e_col);
            Some((start, end))
        } else {
            // No range: insert at the cursor.
            Some((buffer.cursor, buffer.cursor))
        };
        let Some((start, end)) = range else {
            return;
        };
        if let Some(buffer) = self.buffers.get_mut(buffer_idx) {
            buffer.replace(start, end, &text);
            buffer.cursor = start.saturating_add(text.chars().count());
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
        // A breakpoint marker column appears whenever the buffer has any;
        // it is the only gutter when line numbers are off.
        let marker = u16::from(!buffer.breakpoints.is_empty());
        if !self.config.options.number {
            return marker;
        }
        let digits = buffer.line_count().max(1).to_string().len();
        let digits = u16::try_from(digits).unwrap_or(u16::MAX);
        if rect.width > digits.saturating_add(4).saturating_add(marker) {
            digits.saturating_add(1).saturating_add(marker)
        } else {
            marker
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

/// A parsed ex line range plus the text after it.
struct ExRange<'a> {
    first: usize,
    last: usize,
    rest: &'a str,
    /// False when the line carried no range of its own.
    explicit: bool,
}

/// Splits an ex line into its command word and the text that follows it. The
/// command is the leading run of letters; only `:q!` and `:g!` keep a bang,
/// because `!` is a valid substitute delimiter for every other command.
fn split_command(text: &str) -> (&str, &str) {
    let trimmed = text.trim_start();
    let end = trimmed
        .char_indices()
        .take_while(|(_, c)| c.is_alphabetic())
        .map(|(index, c)| index + c.len_utf8())
        .last()
        .unwrap_or(0);
    let (head, tail) = trimmed.split_at(end);
    if matches!(head, "q" | "g") && tail.starts_with('!') {
        trimmed.split_at(end + 1)
    } else {
        (head, tail)
    }
}

/// Flags accepted after a substitute replacement.
#[derive(Clone, Copy, Debug, Default)]
struct SubstituteFlags {
    global: bool,
    ignore_case: bool,
}

/// What `:g` runs on each matching line.
enum GlobalCommand {
    Delete,
    Print,
    Substitute(String),
    Nothing,
}

/// Strips a one-character delimiter from the front of `text`.
fn strip_delimiter(text: &str, delimiter: char) -> Option<&str> {
    if delimiter.is_alphanumeric() {
        return None;
    }
    text.get(delimiter.len_utf8()..)
}

/// Parses `pattern/replacement/flags`, honouring `\`-escaped delimiters.
fn parse_substitute(tail: &str) -> Option<(String, String, SubstituteFlags)> {
    let text = tail.trim_start();
    let delimiter = text.chars().next()?;
    // Vim treats `|` as a command separator for `:s` (unlike `:g`), so it can
    // never be a substitute delimiter: `:s|a|b|` does not substitute.
    if delimiter == '|' {
        return None;
    }
    let body = strip_delimiter(text, delimiter)?;
    let (pattern, after) = split_at_unescaped(body, delimiter)?;
    let (replacement, after) = split_at_unescaped(after, delimiter)?;
    let mut flags = SubstituteFlags::default();
    for flag in after.chars() {
        match flag {
            'g' => flags.global = true,
            'i' => flags.ignore_case = true,
            _ => return None,
        }
    }
    Some((pattern.to_owned(), replacement.to_owned(), flags))
}

/// Parses `/pattern/command` for `:g`.
fn parse_global(tail: &str) -> Option<(String, GlobalCommand)> {
    let text = tail.trim_start();
    let delimiter = text.chars().next()?;
    let body = strip_delimiter(text, delimiter)?;
    let (pattern, rest) = split_at_unescaped(body, delimiter)?;
    let command = rest.strip_prefix('s').map_or_else(
        || {
            if rest.starts_with('d') {
                GlobalCommand::Delete
            } else if rest.starts_with('p') {
                GlobalCommand::Print
            } else {
                GlobalCommand::Nothing
            }
        },
        |substitute| GlobalCommand::Substitute(substitute.to_owned()),
    );
    Some((pattern.to_owned(), command))
}

/// Splits at the first unescaped `delimiter`, returning the part before it and
/// the part after it.
fn split_at_unescaped(text: &str, delimiter: char) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == delimiter {
            let head = text.get(..index)?;
            let tail = text.get(index + c.len_utf8()..)?;
            return Some((head, tail));
        }
        if c == '\\' {
            escaped = true;
        }
    }
    None
}

/// Finds `pattern` in `text`, returning the byte offset of the match.
fn find_literal(text: &str, pattern: &str, ignore_case: bool) -> Option<usize> {
    if pattern.is_empty() {
        return None;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    for offset in text.char_indices().map(|(index, _)| index) {
        let mut rest = text.get(offset..)?;
        let mut matched = true;
        for expected in &pattern {
            let Some(actual) = rest.chars().next() else {
                matched = false;
                break;
            };
            let same = if ignore_case {
                actual.eq_ignore_ascii_case(expected)
            } else {
                actual == *expected
            };
            if !same {
                matched = false;
                break;
            }
            rest = rest.get(actual.len_utf8()..)?;
        }
        if matched {
            return Some(offset);
        }
    }
    None
}

/// Expands `&` to the whole match and `\x` to `x`.
fn expand_replacement(replacement: &str, matched: &str) -> String {
    let mut out = String::with_capacity(replacement.len());
    let mut chars = replacement.chars();
    while let Some(c) = chars.next() {
        match c {
            '&' => out.push_str(matched),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}

/// Replaces matches in one line, returning the new text and the hit count.
fn substitute_text(
    text: &str,
    pattern: &str,
    replacement: &str,
    flags: SubstituteFlags,
) -> Option<(String, usize)> {
    if pattern.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut count = 0_usize;
    loop {
        let Some(offset) = find_literal(rest, pattern, flags.ignore_case) else {
            out.push_str(rest);
            break;
        };
        let end = offset + pattern.len();
        let matched = rest.get(offset..end)?;
        out.push_str(rest.get(..offset)?);
        out.push_str(&expand_replacement(replacement, matched));
        count += 1;
        rest = rest.get(end..)?;
        if !flags.global {
            out.push_str(rest);
            break;
        }
    }
    Some((out, count))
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

pub(crate) fn char_eq(a: char, b: char, sensitive: bool) -> bool {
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
  --            stop option parsing; everything after is a file

myde is a terminal editor. :q quits, :w writes, M-x or : runs commands.
";

/// The in-editor `:help` text: the ex vocabulary and the global keys.
const EX_HELP: &str = "\
myde help — : runs ex commands, M-x opens the command palette.

Ex commands
  :w [file]            write the buffer (to file, when given)
  :q  :q!  :wq  :x     quit / force quit / write and quit / quit when clean
  :cq                  quit with exit code 1
  :N                   go to line N
  :e <file>            edit a file
  :sp  :vsp            split the pane horizontally / vertically
  :term                open a terminal pane
  :s/pat/rep/[g|i]     substitute within a range (literal, smartcase)
  :g/pat/cmd           global: cmd is d (delete), p (print), or s/pat/rep
  :d  :y               delete / yank the range
  :mark <name>         set a mark at the cursor
  :grep <pattern>      project-wide search; Enter jumps to a hit
  :git [diff|blame]    git status, or a unified diff / blame of a path
  :task <name>         run cargo / ruff / ty and list its diagnostics
  :debug [file]        debug a Python file; :cont :over :in :out :vars
  :debug stop          end the debug session
  :symbols             list the document symbols; Enter jumps
  :cd <path>           change the working directory
  :set <opt>           number wrap expandtab autoindent tabstop=N

Keys
  M-x         command palette
  C-s         save
  C-w         window commands (s v c w and arrows)
  ]d  [d      next / previous diagnostic
  F9          toggle a breakpoint (Normal mode)
  i           insert (or re-enter a terminal pane)
  C-\\         leave Terminal mode for Normal mode
  q{letter}   record a macro; @{letter} plays it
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

    fn ex(editor: &mut Editor, command: &str) {
        press(editor, KeyPress::new(Key::Char(':'), Mods::NONE));
        for c in command.chars() {
            press(editor, KeyPress::new(Key::Char(c), Mods::NONE));
        }
        press(editor, KeyPress::new(Key::Enter, Mods::NONE));
    }

    #[test]
    fn substitute_replaces_the_first_match() {
        let mut editor = editor_with("foo baz foo\n");
        ex(&mut editor, "s/foo/bar/");
        assert_eq!(text_of(&editor), "bar baz foo\n");
    }

    #[test]
    fn substitute_with_percent_and_global_flag() {
        let mut editor = editor_with("foo baz foo\n");
        ex(&mut editor, "%s/foo/bar/g");
        assert_eq!(text_of(&editor), "bar baz bar\n");
    }

    #[test]
    fn substitute_accepts_an_alternate_delimiter() {
        let mut editor = editor_with("a/b/c\n");
        ex(&mut editor, "s!/!-!g");
        assert_eq!(text_of(&editor), "a-b-c\n");
    }

    #[test]
    fn substitute_rejects_a_bar_delimiter() {
        let mut editor = editor_with("a/b/c\n");
        ex(&mut editor, "s|/|-|g");
        assert_eq!(text_of(&editor), "a/b/c\n");
    }

    #[test]
    fn substitute_reports_a_missing_pattern() {
        let mut editor = editor_with("abc\n");
        ex(&mut editor, "s/zz/y/");
        assert_eq!(text_of(&editor), "abc\n");
        assert!(editor.message.as_ref().is_some_and(|(_text, error)| *error));
    }

    #[test]
    fn substitute_ampersand_expands_to_the_match() {
        let mut editor = editor_with("ab\n");
        ex(&mut editor, "s/a/[&]/");
        assert_eq!(text_of(&editor), "[a]b\n");
    }

    #[test]
    fn substitute_can_target_one_line() {
        let mut editor = editor_with("aa\nbb\naa\n");
        ex(&mut editor, "3s/a/b/");
        assert_eq!(text_of(&editor), "aa\nbb\nba\n");
    }

    #[test]
    fn delete_removes_the_current_line() {
        let mut editor = editor_with("a\nb\nc\n");
        ex(&mut editor, "d");
        assert_eq!(text_of(&editor), "b\nc\n");
    }

    #[test]
    fn delete_accepts_a_range() {
        let mut editor = editor_with("a\nb\nc\n");
        ex(&mut editor, "1,2d");
        assert_eq!(text_of(&editor), "c\n");
    }

    #[test]
    fn delete_all_empties_the_buffer() {
        let mut editor = editor_with("a\nb\n");
        ex(&mut editor, "%d");
        assert_eq!(text_of(&editor), "");
    }

    #[test]
    fn global_deletes_matching_lines() {
        let mut editor = editor_with("keep\nskip\nkeep\n");
        ex(&mut editor, "g/skip/d");
        assert_eq!(text_of(&editor), "keep\nkeep\n");
    }

    #[test]
    fn global_inverted_deletes_the_rest() {
        let mut editor = editor_with("keep\nskip\nkeep\n");
        ex(&mut editor, "g!/keep/d");
        assert_eq!(text_of(&editor), "keep\nkeep\n");
    }

    #[test]
    fn mark_command_sets_a_named_mark() {
        let mut editor = editor_with("a\nb\nc\n");
        ex(&mut editor, "mark a");
        ex(&mut editor, "2");
        ex(&mut editor, "'ad");
        assert_eq!(text_of(&editor), "b\nc\n");
    }

    #[test]
    fn yank_copies_lines_to_the_register() {
        let mut editor = editor_with("a\nb\nc\n");
        ex(&mut editor, "1,2y");
        let yanked = editor.registers.unnamed.text.clone();
        assert_eq!(yanked, "a\nb\n");
    }

    fn cursor_of(editor: &Editor) -> usize {
        editor.buffer().map_or(0, |buffer| buffer.cursor)
    }

    #[test]
    fn r_replaces_the_char_under_cursor() {
        let mut editor = editor_with("abcdef\n");
        type_keys(&mut editor, "rX");
        assert_eq!(text_of(&editor), "Xbcdef\n");
        assert_eq!(cursor_of(&editor), 0);
    }

    #[test]
    fn r_count_replaces_and_never_reaches_past_the_line() {
        let mut editor = editor_with("abcdef\n");
        type_keys(&mut editor, "3rX");
        assert_eq!(text_of(&editor), "XXXdef\n");
        assert_eq!(cursor_of(&editor), 2);

        let mut editor = editor_with("ab\n");
        type_keys(&mut editor, "5rX");
        assert_eq!(text_of(&editor), "ab\n");
    }

    #[test]
    fn r_enter_replaces_with_one_line_break() {
        let mut editor = editor_with("ab\ncd\n");
        type_keys(&mut editor, "r");
        press(&mut editor, KeyPress::new(Key::Enter, Mods::NONE));
        assert_eq!(text_of(&editor), "\nb\ncd\n");
        assert_eq!(cursor_of(&editor), 1);
    }

    #[test]
    fn dot_repeats_a_replace() {
        let mut editor = editor_with("abcdef\n");
        type_keys(&mut editor, "3rX.");
        assert_eq!(text_of(&editor), "XXXXXf\n");
    }

    #[test]
    fn s_deletes_one_char_and_inserts() {
        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, "s\u{1b}");
        assert_eq!(text_of(&editor), "bc\n");
        assert_eq!(cursor_of(&editor), 0);

        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, "2s\u{1b}");
        assert_eq!(text_of(&editor), "c\n");
    }

    #[test]
    fn s_yanks_the_deleted_char() {
        let mut editor = editor_with("ab\n");
        type_keys(&mut editor, "s\u{1b}p");
        assert_eq!(text_of(&editor), "ba\n");
    }

    #[test]
    fn s_on_a_blank_line_inserts_at_the_newline() {
        let mut editor = editor_with("a\n\nb\n");
        type_keys(&mut editor, "jsz\u{1b}");
        assert_eq!(text_of(&editor), "a\nz\nb\n");
    }

    #[test]
    fn upper_s_replaces_the_whole_line() {
        let mut editor = editor_with("a\nb\nc\n");
        type_keys(&mut editor, "Sz");
        assert_eq!(editor.mode, Mode::Insert);
        press(&mut editor, KeyPress::new(Key::Esc, Mods::NONE));
        assert_eq!(text_of(&editor), "z\nb\nc\n");

        let mut editor = editor_with("a\nb\nc\nd\n");
        type_keys(&mut editor, "2Sz\u{1b}");
        assert_eq!(text_of(&editor), "z\nc\nd\n");
    }

    #[test]
    fn f_moves_to_the_char() {
        let mut editor = editor_with("a-b-a-b\n");
        type_keys(&mut editor, "f-");
        assert_eq!(cursor_of(&editor), 1);

        let mut editor = editor_with("xaxaxa\n");
        type_keys(&mut editor, "2fx");
        assert_eq!(cursor_of(&editor), 4);
    }

    #[test]
    fn f_that_finds_nothing_does_not_move() {
        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, "fz");
        assert_eq!(cursor_of(&editor), 0);
    }

    #[test]
    fn t_stops_before_the_char() {
        let mut editor = editor_with("ab-cd\n");
        type_keys(&mut editor, "t-");
        assert_eq!(cursor_of(&editor), 1);
    }

    #[test]
    fn upper_f_moves_to_the_char_on_the_left() {
        let mut editor = editor_with("aXbXc\n");
        type_keys(&mut editor, "$Fb");
        assert_eq!(cursor_of(&editor), 2);
    }

    #[test]
    fn semicolon_repeats_and_comma_reverses() {
        let mut editor = editor_with("a-b-a-b\n");
        type_keys(&mut editor, "f-;");
        assert_eq!(cursor_of(&editor), 3);

        let mut editor = editor_with("a-b-a-b\n");
        type_keys(&mut editor, "3lf-,");
        assert_eq!(cursor_of(&editor), 3);
    }

    #[test]
    fn semicolon_without_a_previous_search_does_nothing() {
        let mut editor = editor_with("abc\n");
        type_keys(&mut editor, ";");
        assert_eq!(cursor_of(&editor), 0);
        assert_eq!(editor.mode, Mode::Normal);
    }

    #[test]
    fn df_and_dt_delete_through_the_found_char() {
        let mut editor = editor_with("a-b-c\n");
        type_keys(&mut editor, "df-");
        assert_eq!(text_of(&editor), "b-c\n");

        let mut editor = editor_with("a-b-c\n");
        type_keys(&mut editor, "dt-");
        assert_eq!(text_of(&editor), "-b-c\n");
    }

    #[test]
    fn operator_repeat_finds_the_next_char() {
        let mut editor = editor_with("a-b-c-d\n");
        type_keys(&mut editor, "f-d;");
        assert_eq!(text_of(&editor), "ac-d\n");
    }

    #[test]
    fn visual_f_extends_the_selection() {
        let mut editor = editor_with("a-b-a-b\n");
        type_keys(&mut editor, "vf-");
        assert_eq!(cursor_of(&editor), 1);
        assert_eq!(editor.mode, Mode::VisualChar);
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
        // `qq` starts recording into q (vim waits for the register letter).
        type_keys(&mut editor, "qqxq@q@q@@");
        assert_eq!(text_of(&editor), "\n");
    }

    #[test]
    fn macro_with_count_plays_repeatedly() {
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "qqxq3@q");
        assert_eq!(text_of(&editor), "\n");
    }

    #[test]
    fn macro_survives_insert_mode() {
        let mut editor = editor_with("ab\n");
        // Record `A!` into q across the insert-mode excursion, then replay:
        // recording appended one `!`, the replay a second.
        type_keys(&mut editor, "qqA!\x1bq@q");
        assert_eq!(text_of(&editor), "ab!!\n");
    }

    #[test]
    fn macro_uses_a_named_register() {
        let mut editor = editor_with("abcd\n");
        // `qa` records into register a; no `"` prefix needed, like vim.
        type_keys(&mut editor, "qaxq@a");
        assert_eq!(text_of(&editor), "cd\n");
    }

    #[test]
    fn q_waits_for_a_register_letter() {
        // `q` alone does not record: the next key names the register, and
        // anything non-alphabetic cancels, as in vim.
        let mut editor = editor_with("abcd\n");
        type_keys(&mut editor, "q\x1bx");
        assert_eq!(text_of(&editor), "bcd\n");
        assert!(editor.macro_recording.is_none());
    }

    #[test]
    fn help_lists_the_ex_vocabulary() {
        let mut editor = editor_with("hello\n");
        ex(&mut editor, "help");
        let text = editor
            .list
            .as_ref()
            .and_then(|list| editor.buffers.get(list.buffer_idx))
            .map_or_default(|buffer| buffer.slice_text(0, buffer.len_chars()));
        assert!(text.contains("Ex commands"));
        assert!(text.contains(":grep"));
        assert!(text.contains("C-w"));
    }

    #[test]
    fn lowercase_and_uppercase_word_motions_differ() {
        // `w` treats punctuation as its own word; `W` skips any run of
        // non-whitespace.
        let mut editor = editor_with("a.b cd\n");
        type_keys(&mut editor, "dw");
        assert_eq!(text_of(&editor), ".b cd\n");
        let mut editor = editor_with("a.b cd\n");
        type_keys(&mut editor, "dW");
        assert_eq!(text_of(&editor), "cd\n");
    }

    #[test]
    fn word_uppercase_text_object() {
        let mut editor = editor_with("a.b cd\n");
        type_keys(&mut editor, "daW");
        assert_eq!(text_of(&editor), "cd\n");
        let mut editor = editor_with("a.b cd\n");
        type_keys(&mut editor, "diw");
        assert_eq!(text_of(&editor), ".b cd\n");
    }

    #[test]
    fn visual_text_objects_reselect() {
        let mut editor = editor_with("(hello world)\n");
        if let Some(buffer) = editor.buffer_mut() {
            buffer.cursor = 1; // on `h`
        }
        type_keys(&mut editor, "vi(");
        let selection = editor.selection();
        assert_eq!(selection.map(|s| (s.start, s.end)), Some((1, 12)));
        // Deleting the inner selection leaves the delimiters.
        type_keys(&mut editor, "d");
        assert_eq!(text_of(&editor), "()\n");

        let mut editor = editor_with("(hello world)\n");
        if let Some(buffer) = editor.buffer_mut() {
            buffer.cursor = 1;
        }
        type_keys(&mut editor, "va(");
        let selection = editor.selection();
        assert_eq!(selection.map(|s| (s.start, s.end)), Some((0, 13)));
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

    #[test]
    fn x_quits_a_clean_buffer_without_writing() {
        let mut editor = Editor::new(&Args::default());
        ex(&mut editor, "x");
        assert_eq!(editor.quit, Some(0));
    }

    #[test]
    fn x_stays_when_the_save_of_a_dirty_buffer_fails() {
        let mut editor = editor_with("abc");
        ex(&mut editor, "x");
        // The scratch buffer has no file name, so the save fails and the
        // editor stays open, like vim's :x on an unnamed buffer.
        assert_eq!(editor.quit, None);
    }

    /// An editor whose active leaf is a terminal pane with a live model but
    /// no pty (scrollback navigation never touches the pty).
    fn terminal_editor(rows: u16, cols: u16) -> Editor {
        let mut editor = Editor::new(&Args::default());
        let term_idx = editor.terminals.len();
        editor
            .terminals
            .push(crate::term::Terminal::new(cols, rows));
        if let Some(root) = editor.root.as_mut()
            && let Some(leaf) = root.find_mut(editor.active)
        {
            leaf.terminal = Some(term_idx);
        }
        editor.mode = Mode::Normal;
        editor
    }

    fn viewport_lines(editor: &Editor, height: usize) -> Vec<String> {
        let Some(term) = editor.terminals.first() else {
            return Vec::new();
        };
        term.viewport(height)
            .iter()
            .map(|row| {
                let mut line = String::new();
                for cell in *row {
                    if let crate::screen::Grapheme::Text(text) = &cell.grapheme {
                        line.push_str(text);
                    }
                }
                String::from(line.trim_end())
            })
            .collect()
    }

    fn term_at_bottom(editor: &Editor) -> bool {
        editor
            .terminals
            .first()
            .is_some_and(crate::term::Terminal::at_bottom)
    }

    #[test]
    fn terminal_g_returns_to_the_live_bottom() {
        let mut editor = terminal_editor(3, 10);
        if let Some(term) = editor.terminals.first_mut() {
            term.feed(b"one\ntwo\nthree\nfour");
            term.scroll_up(10);
        }
        assert!(!term_at_bottom(&editor));
        press(&mut editor, KeyPress::new(Key::Char('G'), Mods::NONE));
        assert!(term_at_bottom(&editor));
        assert_eq!(
            viewport_lines(&editor, 3),
            ["two", "three", "four"].map(String::from)
        );
    }

    #[test]
    fn terminal_g_jumps_to_the_oldest_line() {
        let mut editor = terminal_editor(3, 10);
        if let Some(term) = editor.terminals.first_mut() {
            term.feed(b"one\ntwo\nthree\nfour");
        }
        press(&mut editor, KeyPress::new(Key::Char('g'), Mods::NONE));
        assert_eq!(
            viewport_lines(&editor, 3),
            ["one", "two", "three"].map(String::from)
        );
    }

    #[test]
    fn terminal_ctrl_mods_do_not_navigate_the_scrollback() {
        let mut editor = terminal_editor(3, 10);
        if let Some(term) = editor.terminals.first_mut() {
            term.feed(b"one\ntwo\nthree\nfour");
            term.scroll_up(10);
        }
        // Ctrl+G and Alt+G belong to vim, not to scrollback navigation.
        press(&mut editor, KeyPress::new(Key::Char('g'), Mods::CTRL));
        assert!(!term_at_bottom(&editor));
        press(&mut editor, KeyPress::new(Key::Char('G'), Mods::ALT));
        assert!(!term_at_bottom(&editor));
    }

    #[test]
    fn terminal_i_re_enters_terminal_mode() {
        let mut editor = terminal_editor(3, 10);
        press(&mut editor, KeyPress::new(Key::Char('i'), Mods::NONE));
        assert_eq!(editor.mode, Mode::Terminal);
    }

    #[test]
    fn change_inner_paren_from_inside() {
        let mut editor = editor_with("foo(bar) baz\n");
        if let Some(buffer) = editor.buffer_mut() {
            buffer.cursor = 4; // on `a`
        }
        type_keys(&mut editor, "ci(X\x1b");
        assert_eq!(text_of(&editor), "foo(X) baz\n");
    }

    #[test]
    fn change_inner_paren_with_the_cursor_on_the_open_delimiter() {
        let mut editor = editor_with("foo(bar) baz\n");
        if let Some(buffer) = editor.buffer_mut() {
            buffer.cursor = 3; // on `(`
        }
        type_keys(&mut editor, "ci(X\x1b");
        assert_eq!(text_of(&editor), "foo(X) baz\n");
    }

    #[test]
    fn insert_mode_vertical_moves_keep_the_desired_column() {
        let mut editor = editor_with("abcdef\nxy\nabcdef\n");
        if let Some(buffer) = editor.buffer_mut() {
            buffer.cursor = 4; // line 1, column 4
        }
        press(&mut editor, KeyPress::new(Key::Char('i'), Mods::NONE));
        press(&mut editor, KeyPress::new(Key::Down, Mods::NONE));
        press(&mut editor, KeyPress::new(Key::Down, Mods::NONE));
        let (line, column) = editor.buffer().map_or((0, 0), |buffer| {
            (
                buffer.line_of(buffer.cursor),
                buffer.column_at(buffer.cursor),
            )
        });
        // The short middle line must not drag the column back: vim keeps the
        // remembered column across vertical moves in insert mode.
        assert_eq!((line, column), (2, 4));
    }

    #[test]
    fn diagnostics_from_several_servers_merge_per_source() {
        let dir = std::env::temp_dir().join(format!("myde-merge-{}", std::process::id()));
        // The directory may not exist yet; the cleanup error is fine.
        drop(std::fs::remove_dir_all(&dir));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let file = dir.join("x.py");
        assert!(std::fs::write(&file, "x = 1\n").is_ok());

        let mut editor = Editor::new(&Args {
            files: vec![file.clone()],
            line: None,
        });
        let uri = crate::lsp::path_to_uri(&file);
        let publish = |source: &str, message: &str| {
            serde_json::json!({
                "uri": uri,
                "diagnostics": [{
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 1},
                    },
                    "severity": 2,
                    "source": source,
                    "code": "X001",
                    "message": message,
                }],
            })
        };
        let sources = |editor: &Editor| -> Vec<String> {
            editor.buffers.first().map_or_else(Vec::new, |buffer| {
                buffer
                    .diagnostics
                    .iter()
                    .map(|d| d.source.clone())
                    .collect()
            })
        };

        // Two servers publishing for one buffer: both sets survive.
        assert!(
            editor
                .apply_diagnostics("ruff", &publish("ruff", "ruff says hi"))
                .is_some()
        );
        assert!(
            editor
                .apply_diagnostics("ty", &publish("ty", "ty says hi"))
                .is_some()
        );
        assert_eq!(sources(&editor), ["ruff", "ty"]);

        // A server re-publishing with no diagnostics clears only its own
        // slice; the other server's diagnostics stay.
        let empty = serde_json::json!({"uri": uri, "diagnostics": []});
        assert!(editor.apply_diagnostics("ty", &empty).is_some());
        assert_eq!(sources(&editor), ["ruff"]);

        drop(std::fs::remove_dir_all(&dir));
    }
}
