//! LSP client: JSON-RPC 2.0 over stdio.
//!
//! Mirrors the pty architecture so the single-threaded event loop never blocks:
//!
//! - **Reader thread**: reads `Content-Length`-framed messages from the server's
//!   stdout and delivers them as [`Incoming`] over a channel.
//! - **Writer thread**: owns the server's stdin and exits when its sender drops.
//! - **Main thread**: sends requests/notifications and polls [`LspServer::try_recv`].
//!
//! Dropping an [`LspServer`] kills the child process.

use crate::config;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

/// An incoming message from a server, classified by the reader thread.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// A reply to one of our requests. `error` is `None` on success.
    Response {
        /// The id we sent with the request.
        id: i64,
        /// The result payload, when the call succeeded.
        result: Option<Value>,
        /// The error payload, when the call failed.
        error: Option<Value>,
    },
    /// A server-initiated request that expects a reply from us.
    Request {
        /// The id the server assigned.
        id: i64,
        /// The method name.
        method: String,
    },
    /// A one-way notification from the server.
    Notification {
        /// The method name.
        method: String,
        /// The parameters.
        params: Value,
    },
    /// The server closed its stdout (it exited or crashed).
    Exited,
}

/// A spawned LSP server process and its I/O threads.
#[derive(Debug)]
pub(crate) struct LspServer {
    /// The child handle, kept to kill and reap the process.
    child: Child,
    /// Sender to the writer thread; dropping it sends EOF to the server.
    writer_tx: Sender<Vec<u8>>,
    /// Receiver for classified messages from the reader thread.
    rx: Receiver<Incoming>,
    /// Next id to hand out for our requests.
    next_id: i64,
    /// Set once the server has been observed to exit.
    exited: bool,
}

impl LspServer {
    /// Spawns `command` with `args` and wires up the reader/writer threads.
    pub(crate) fn spawn(
        command: &str,
        args: &[&str],
        cwd: Option<&std::path::Path>,
    ) -> io::Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // LSP servers locate their own toolchain; keep the environment.
            .stderr(Stdio::null());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "no stdout"))?;

        let (writer_tx, writer_rx) = channel::<Vec<u8>>();
        thread::Builder::new()
            .name(String::from("lsp-write"))
            .spawn(move || write_loop(stdin, writer_rx))?;

        let (event_tx, event_rx) = channel::<Incoming>();
        thread::Builder::new()
            .name(String::from("lsp-read"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(message)) = read_message(&mut reader) {
                    let incoming = classify(&message);
                    if event_tx.send(incoming).is_err() {
                        break;
                    }
                }
                // EOF or a broken pipe: tell the main thread the server is gone.
                drop(event_tx.send(Incoming::Exited));
            })?;

        Ok(Self {
            child,
            writer_tx,
            rx: event_rx,
            next_id: 1,
            exited: false,
        })
    }

    /// Sends a request and returns the id assigned to it.
    pub(crate) fn request(&mut self, method: &str, params: &Value) -> i64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send(&message);
        id
    }

    /// Sends a one-way notification.
    pub(crate) fn notify(&self, method: &str, params: &Value) {
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send(&message);
    }

    /// Replies to a server-initiated request with an empty result.
    pub(crate) fn respond(&self, id: i64, result: &Value) {
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        self.send(&message);
    }

    /// Serializes, frames, and queues one message for the writer thread.
    fn send(&self, message: &Value) {
        if self.exited {
            return;
        }
        // A frame that will not serialize, or a full writer channel (thread
        // gone), is not worth surfacing; the server will simply not get it.
        if let Ok(bytes) = frame(message) {
            drop(self.writer_tx.send(bytes));
        }
    }

    /// Receives the next incoming message, if one is ready.
    pub(crate) fn try_recv(&self) -> Option<Incoming> {
        self.rx.try_recv().ok()
    }

    /// True once the server has been observed to exit.
    pub(crate) const fn is_exited(&self) -> bool {
        self.exited
    }

    /// Records that the server exited.
    pub(crate) const fn mark_exited(&mut self) {
        self.exited = true;
    }
}

impl Drop for LspServer {
    fn drop(&mut self) {
        // Closing the writer signals EOF; killing reaps a stuck server. The
        // reader thread sees EOF and stops once its receiver is dropped.
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

/// Writes queued bytes to the server's stdin until the channel closes.
fn write_loop(mut stdin: impl Write, rx: Receiver<Vec<u8>>) {
    for bytes in rx {
        if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() {
            break;
        }
    }
}

/// Reads one `Content-Length`-framed JSON message. `Ok(None)` on clean EOF.
fn read_message(reader: &mut BufReader<impl Read>) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, value)) = trimmed.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().ok();
        }
    }
    let Some(length) = content_length else {
        return Ok(None);
    };
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

/// Serializes a message and prefixes the `Content-Length` header.
fn frame(message: &Value) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut out = Vec::with_capacity(body.len().saturating_add(32));
    out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Classifies a parsed message by the presence of `id` and `method`.
fn classify(message: &Value) -> Incoming {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").and_then(Value::as_i64);
    match (id, method) {
        (Some(id), Some(method)) => Incoming::Request {
            id,
            method: String::from(method),
        },
        (Some(id), None) => Incoming::Response {
            id,
            result: message.get("result").cloned(),
            error: message.get("error").cloned(),
        },
        (None, _) => Incoming::Notification {
            method: method.map_or_else(String::new, String::from),
            params: message.get("params").cloned().unwrap_or(Value::Null),
        },
    }
}

/// Parses a `file://` URL or plain path into a path.
pub(crate) fn uri_to_path(uri: &str) -> std::path::PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    // We emit an empty authority, so an absolute path follows directly:
    // "file:///tmp/x" -> "/tmp/x". Skip a host component if one is present.
    let path = if rest.starts_with('/') {
        rest
    } else {
        rest.split_once('/').map_or(rest, |(_, after)| after)
    };
    std::path::PathBuf::from(percent_decode(path))
}

/// Builds a `file://` URI from a path, percent-encoding the risky characters.
pub(crate) fn path_to_uri(path: &std::path::Path) -> String {
    let mut out = String::from("file://");
    for c in path.to_string_lossy().chars() {
        match c {
            ' ' => out.push_str("%20"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            other => out.push(other),
        }
    }
    out
}

/// Percent-decodes a URI path component.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let is_percent = bytes.get(i).is_some_and(|b| *b == b'%');
        if is_percent && i + 2 < bytes.len() {
            let high = bytes.get(i + 1).copied().and_then(hex_value);
            let low = bytes.get(i + 2).copied().and_then(hex_value);
            if let (Some(h), Some(l)) = (high, low) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        if let Some(&b) = bytes.get(i) {
            out.push(b);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decodes one hex digit, or `None` if not a hex digit.
const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// LSP severity, matching the spec's numeric values.
pub(crate) mod severity {
    /// An error.
    pub(crate) const ERROR: u8 = 1;
    /// A warning.
    pub(crate) const WARNING: u8 = 2;
    /// Informational.
    pub(crate) const INFO: u8 = 3;
    /// A hint.
    pub(crate) const HINT: u8 = 4;
}

/// A unified diagnostic, with char-based (not UTF-16) positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    /// Zero-based buffer line of the range start.
    pub(crate) line: usize,
    /// Zero-based char column of the range start.
    pub(crate) col: usize,
    /// Zero-based char column of the range end (same line for single-line).
    pub(crate) end_col: usize,
    /// One of [`severity`].
    pub(crate) severity: u8,
    /// Diagnostic code, e.g. `E0308` or `MD013`.
    pub(crate) code: String,
    /// Tool that produced it, e.g. `rust-analyzer`.
    pub(crate) source: String,
    /// The human-readable message.
    pub(crate) message: String,
}

/// Converts a UTF-16 code-unit column to a char column within `line`.
pub(crate) fn utf16_col_to_char(line: &str, target: usize) -> usize {
    let mut units = 0;
    for (idx, c) in line.chars().enumerate() {
        if units >= target {
            return idx;
        }
        units += c.len_utf16();
    }
    line.chars().count()
}

/// Converts a char column to a UTF-16 code-unit column within `line`.
pub(crate) fn char_to_utf16_col(line: &str, char_col: usize) -> usize {
    line.chars().take(char_col).map(char::len_utf16).sum()
}

/// Renders an LSP `code` (string or number) as a string.
fn code_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => String::new(),
    }
}

/// Compiled-in diagnostic filter rules (from the reference config).
fn is_filtered(source: &str, severity: u8, code: &str) -> bool {
    // Markdown line-length noise, regardless of source.
    code == "MD013" || (source == "ty" && severity == severity::HINT)
}

/// Parses `textDocument/publishDiagnostics` params into char-based diagnostics.
///
/// `line_text` maps a zero-based line to its text, used to translate UTF-16
/// columns to char columns. Diagnostics matching a filter rule are dropped.
pub(crate) fn parse_diagnostics(
    params: &Value,
    line_text: &dyn Fn(usize) -> Option<String>,
) -> Vec<Diagnostic> {
    let Some(items) = params.get("diagnostics").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(message) = item.get("message").and_then(Value::as_str) else {
            continue;
        };
        let Some(range) = item.get("range") else {
            continue;
        };
        let (Some(start), Some(end)) = (range.get("start"), range.get("end")) else {
            continue;
        };
        let start_line = start.get("line").and_then(Value::as_u64).unwrap_or(0);
        let start_col16 = start.get("character").and_then(Value::as_u64).unwrap_or(0);
        let end_line = end.get("line").and_then(Value::as_u64).unwrap_or(0);
        let end_col16 = end.get("character").and_then(Value::as_u64).unwrap_or(0);
        let severity = item
            .get("severity")
            .and_then(Value::as_u64)
            .and_then(|value| u8::try_from(value).ok())
            .unwrap_or(severity::INFO);
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let code = item.get("code").map_or_else(String::new, code_to_string);

        if is_filtered(&source, severity, &code) {
            continue;
        }

        let line = usize::try_from(start_line).unwrap_or(usize::MAX);
        let (col, end_col) = line_text(line).map_or_else(
            || {
                (
                    usize::try_from(start_col16).unwrap_or(0),
                    usize::try_from(end_col16).unwrap_or(0),
                )
            },
            |text| {
                let col = utf16_col_to_char(&text, usize::try_from(start_col16).unwrap_or(0));
                let end_col = if end_line == start_line {
                    utf16_col_to_char(&text, usize::try_from(end_col16).unwrap_or(0))
                } else {
                    text.chars().count()
                };
                (col, end_col)
            },
        );

        out.push(Diagnostic {
            line,
            col,
            end_col,
            severity,
            code,
            source,
            message: message.to_owned(),
        });
    }
    out
}

/// One completion candidate from a server.
#[derive(Clone, Debug)]
pub(crate) struct CompletionItem {
    /// The primary text shown in the popup.
    pub(crate) label: String,
    /// Secondary text (e.g. a function signature).
    pub(crate) detail: Option<String>,
    /// An LSP `CompletionItemKind`, if provided.
    pub(crate) kind: Option<u8>,
    /// Text to insert: `textEdit.newText`, else `insertText`.
    pub(crate) new_text: Option<String>,
    /// The range `textEdit` replaces, as `((line, utf16col), (line, utf16col))`.
    pub(crate) range: Option<((usize, usize), (usize, usize))>,
}

/// Parses a `textDocument/completion` result — either a bare item array or a
/// `CompletionList` — into completion items.
pub(crate) fn parse_completions(result: &Value) -> Vec<CompletionItem> {
    let items: Vec<&Value> = match result {
        Value::Array(array) => array.iter().collect(),
        Value::Object(_) => result
            .get("items")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |array| array.iter().collect()),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Vec::new(),
    };
    items
        .iter()
        .filter_map(|item| parse_completion_item(item))
        .collect()
}

/// Parses one completion item; a `label` is required.
fn parse_completion_item(item: &Value) -> Option<CompletionItem> {
    let label = item.get("label").and_then(Value::as_str)?.to_owned();
    let detail = item.get("detail").and_then(Value::as_str).map(String::from);
    let kind = item
        .get("kind")
        .and_then(Value::as_u64)
        .and_then(|value| u8::try_from(value).ok());
    // `textEdit.newText` wins, falling back to `insertText`.
    let edit = item.get("textEdit");
    let new_text = edit
        .and_then(|e| e.get("newText"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            item.get("insertText")
                .and_then(Value::as_str)
                .map(String::from)
        });
    let range = edit.and_then(|e| parse_edit_range(e.get("range")));
    Some(CompletionItem {
        label,
        detail,
        kind,
        new_text,
        range,
    })
}

/// Parses an LSP range into `((line, utf16col), (line, utf16col))`.
fn parse_edit_range(range: Option<&Value>) -> Option<((usize, usize), (usize, usize))> {
    let range = range?;
    let start = range.get("start")?;
    let end = range.get("end")?;
    Some((lsp_point(start), lsp_point(end)))
}

/// One document symbol from a `documentSymbol` reply.
#[derive(Debug)]
pub(crate) struct Symbol {
    /// The symbol's name.
    pub(crate) name: String,
    /// Secondary text (e.g. a signature), when the server provides one.
    pub(crate) detail: Option<String>,
    /// Line of the symbol's selection-range start.
    pub(crate) line: usize,
    /// UTF-16 column of the selection-range start.
    pub(crate) col16: usize,
}

/// Parses a `textDocument/documentSymbol` result into a flat list in
/// document order; `children` follow their parent.
pub(crate) fn parse_symbols(result: &Value) -> Vec<Symbol> {
    let items: Vec<&Value> = match result {
        Value::Array(array) => array.iter().collect(),
        Value::Object(_) => vec![result],
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        collect_symbol(item, &mut out);
    }
    out
}

/// Adds one symbol (and its children, recursively) to the flat list.
fn collect_symbol(item: &Value, out: &mut Vec<Symbol>) {
    if let Some(name) = item.get("name").and_then(Value::as_str) {
        // The selection range is the preferred jump target; the full range
        // and a nested `location.range` (some servers) are fallbacks.
        let range = item
            .get("selectionRange")
            .or_else(|| item.get("range"))
            .or_else(|| item.get("location").and_then(|loc| loc.get("range")));
        if let Some(start) = range.and_then(|r| r.get("start")) {
            let (line, col16) = lsp_point(start);
            out.push(Symbol {
                name: String::from(name),
                detail: item.get("detail").and_then(Value::as_str).map(String::from),
                line,
                col16,
            });
        }
    }
    if let Some(children) = item.get("children").and_then(Value::as_array) {
        for child in children {
            collect_symbol(child, out);
        }
    }
}

/// One cursor destination from a definition or references reply.
#[derive(Debug)]
pub(crate) struct JumpTarget {
    /// The file the destination lives in.
    pub(crate) uri: String,
    /// Zero-based line of the selection start.
    pub(crate) line: usize,
    /// UTF-16 column of the selection start.
    pub(crate) col16: usize,
}

/// Parses a definition/references result — a single object, or an array of
/// `Location` or `LocationLink` — into jump targets.
pub(crate) fn parse_jump_result(result: &Value) -> Vec<JumpTarget> {
    let items: Vec<&Value> = match result {
        Value::Array(array) => array.iter().collect(),
        Value::Object(_) => vec![result],
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Vec::new(),
    };
    items
        .iter()
        .filter_map(|item| parse_jump_target(item))
        .collect()
}

/// Parses one `Location` or `LocationLink` into a jump target. A
/// `LocationLink`'s selection range wins over its full range.
fn parse_jump_target(item: &Value) -> Option<JumpTarget> {
    let uri = item
        .get("targetUri")
        .or_else(|| item.get("uri"))
        .and_then(Value::as_str)?;
    let range = item
        .get("targetSelectionRange")
        .or_else(|| item.get("targetRange"))
        .or_else(|| item.get("range"))?;
    let start = range.get("start")?;
    let (line, col16) = lsp_point(start);
    Some(JumpTarget {
        uri: String::from(uri),
        line,
        col16,
    })
}

/// One inlay hint, with char-based (not UTF-16) positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InlayHint {
    /// Zero-based buffer line.
    pub(crate) line: usize,
    /// Zero-based char column the hint is drawn before.
    pub(crate) col: usize,
    /// The hint text, including any server-requested padding.
    pub(crate) label: String,
}

/// Parses a `textDocument/inlayHint` result into char-based hints, sorted
/// by position.
///
/// `line_text` maps a zero-based line to its text, used to translate UTF-16
/// columns to char columns.
pub(crate) fn parse_inlay_hints(
    result: &Value,
    line_text: &dyn Fn(usize) -> Option<String>,
) -> Vec<InlayHint> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(position) = item.get("position") else {
            continue;
        };
        let (line, col16) = lsp_point(position);
        let mut label = hint_label(item.get("label"));
        if item
            .get("paddingLeft")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !label.starts_with(' ')
        {
            label.insert(0, ' ');
        }
        if item
            .get("paddingRight")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !label.ends_with(' ')
        {
            label.push(' ');
        }
        if label.is_empty() {
            continue;
        }
        let col = line_text(line).map_or_else(|| col16, |text| utf16_col_to_char(&text, col16));
        out.push(InlayHint { line, col, label });
    }
    out.sort_by_key(|hint| (hint.line, hint.col));
    out
}

/// Flattens an inlay hint label — a string or an array of `{value}` parts —
/// into one string. Parts may carry link targets, which we drop.
fn hint_label(label: Option<&Value>) -> String {
    match label {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("value").and_then(Value::as_str))
            .collect(),
        Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_)) | None => {
            String::new()
        }
    }
}

/// Reads one LSP `{line, character}` position.
fn lsp_point(point: &Value) -> (usize, usize) {
    let line = point.get("line").and_then(Value::as_u64).unwrap_or(0);
    let character = point.get("character").and_then(Value::as_u64).unwrap_or(0);
    (
        usize::try_from(line).unwrap_or(0),
        usize::try_from(character).unwrap_or(0),
    )
}

/// One running LSP server: its transport plus per-language bookkeeping.
#[derive(Debug)]
pub(crate) struct LspClient {
    /// The JSON-RPC transport.
    pub(crate) transport: LspServer,
    /// The language this server handles.
    pub(crate) language: &'static str,
    /// Whether the `initialized` notification has been sent.
    notified: bool,
    /// uri -> buffer index for documents opened here.
    pub(crate) documents: BTreeMap<String, usize>,
    /// Per-uri document version, for `didChange`.
    versions: BTreeMap<String, i64>,
}

impl LspClient {
    /// Spawns a server for `spec` and sends the `initialize` request.
    pub(crate) fn spawn(
        spec: &config::ServerSpec,
        language: &'static str,
        root_uri: &str,
        cwd: Option<&std::path::Path>,
    ) -> io::Result<Self> {
        let transport = LspServer::spawn(spec.command, spec.args, cwd)?;
        let mut client = Self {
            transport,
            language,
            notified: false,
            documents: BTreeMap::new(),
            versions: BTreeMap::new(),
        };
        let options: Value = serde_json::from_str(spec.initialization_options)
            .unwrap_or_else(|_| Value::Object(Map::default()));
        let params = serde_json::json!({
            "processId": null,
            "clientInfo": {"name": "myde", "version": "0.1.0"},
            "rootUri": root_uri,
            // rust-analyzer only returns full DocumentSymbols (selection
            // ranges, details, children) to clients that advertise this.
            "capabilities": {
                "textDocument": {
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                },
            },
            "initializationOptions": options,
        });
        client.transport.request("initialize", &params);
        Ok(client)
    }

    /// Sends `textDocument/didOpen` and records the document.
    pub(crate) fn did_open(&mut self, uri: String, text: &str, buffer: usize) {
        if !self.notified {
            self.notified = true;
            self.transport
                .notify("initialized", &Value::Object(Map::default()));
        }
        let language_id = language_id(self.language);
        self.transport.notify(
            "textDocument/didOpen",
            &serde_json::json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                }
            }),
        );
        self.versions.insert(uri.clone(), 1);
        self.documents.insert(uri, buffer);
    }

    /// Sends a full-text `textDocument/didChange` for `uri`.
    pub(crate) fn did_change(&mut self, uri: &str, text: &str) {
        let version = self.versions.get(uri).copied().unwrap_or(1) + 1;
        self.versions.insert(uri.to_owned(), version);
        self.transport.notify(
            "textDocument/didChange",
            &serde_json::json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}],
            }),
        );
    }

    /// Sends `textDocument/completion` at a UTF-16 position and returns the
    /// request id its reply will carry.
    pub(crate) fn request_completion(&mut self, uri: &str, line: usize, col16: usize) -> i64 {
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": col16},
            "context": {"triggerKind": 1},
        });
        self.transport.request("textDocument/completion", &params)
    }

    /// Sends `textDocument/definition` at a UTF-16 position and returns the
    /// request id its reply will carry.
    pub(crate) fn request_definition(&mut self, uri: &str, line: usize, col16: usize) -> i64 {
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": col16},
        });
        self.transport.request("textDocument/definition", &params)
    }

    /// Sends `textDocument/references` at a UTF-16 position, excluding the
    /// declaration itself, and returns the request id its reply will carry.
    pub(crate) fn request_references(&mut self, uri: &str, line: usize, col16: usize) -> i64 {
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": col16},
            "context": {"includeDeclaration": false},
        });
        self.transport.request("textDocument/references", &params)
    }

    /// Sends `textDocument/documentSymbol` and returns the request id its
    /// reply will carry.
    pub(crate) fn request_document_symbol(&mut self, uri: &str) -> i64 {
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
        });
        self.transport
            .request("textDocument/documentSymbol", &params)
    }

    /// Sends `textDocument/inlayHint` for a whole document — `end_line` is
    /// the exclusive end of the requested range — and returns the request id
    /// its reply will carry.
    pub(crate) fn request_inlay_hints(&mut self, uri: &str, end_line: usize) -> i64 {
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": end_line, "character": 0},
            },
        });
        self.transport.request("textDocument/inlayHint", &params)
    }
}

/// Maps a myde language name to an LSP `languageId`.
fn language_id(language: &str) -> &'static str {
    match language {
        "rust" => "rust",
        "python" => "python",
        "nix" => "nix",
        "shell" => "shellscript",
        _ => "plaintext",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_prefixes_content_length() {
        let message = serde_json::json!({"jsonrpc": "2.0", "method": "x"});
        let framed = frame(&message).ok();
        let text = String::from_utf8_lossy(&framed.unwrap_or_default()).into_owned();
        assert!(text.starts_with("Content-Length: "));
        assert!(text.contains("\r\n\r\n"));
        let (_, body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
        assert_eq!(serde_json::from_str::<Value>(body).ok(), Some(message));
    }

    #[test]
    fn read_message_round_trip() {
        let message = serde_json::json!({"jsonrpc": "2.0", "id": 7, "result": [1, 2, 3]});
        let framed = frame(&message).ok().unwrap_or_default();
        let mut reader = BufReader::new(framed.as_slice());
        let parsed = read_message(&mut reader).ok().flatten();
        assert_eq!(parsed, Some(message));
    }

    #[test]
    fn read_message_returns_none_at_eof() {
        let mut reader = BufReader::new(io::empty());
        let parsed = read_message(&mut reader);
        assert!(parsed.ok().flatten().is_none());
    }

    #[test]
    fn read_message_ignores_extra_headers() {
        let body = r#"{"jsonrpc":"2.0","method":"note"}"#;
        let raw = format!(
            "Content-Length: {}\r\nContent-Type: application/vscode-jsonrpc\r\n\r\n{body}",
            body.len()
        );
        let bytes = raw.into_bytes();
        let mut reader = BufReader::new(bytes.as_slice());
        let parsed = read_message(&mut reader).ok().flatten();
        assert_eq!(
            parsed,
            Some(serde_json::json!({"jsonrpc": "2.0", "method": "note"}))
        );
    }

    #[test]
    fn classify_response_notification_request() {
        let response = classify(&serde_json::json!({"jsonrpc": "2.0", "id": 3, "result": null}));
        assert!(matches!(response, Incoming::Response { id: 3, .. }));

        let notification = classify(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage"
        }));
        assert!(matches!(notification, Incoming::Notification { .. }));

        let request = classify(&serde_json::json!(
            {"jsonrpc": "2.0", "id": 9, "method": "workspace/configuration", "params": {}}
        ));
        assert!(matches!(request, Incoming::Request { id: 9, .. }));
    }

    #[test]
    fn path_uri_round_trip() {
        let path = std::path::Path::new("/tmp/a b#c.txt");
        let uri = path_to_uri(path);
        assert!(uri.starts_with("file://"));
        let back = uri_to_path(&uri);
        assert_eq!(back, path.to_path_buf());
    }

    #[test]
    fn percent_decode_handles_spaces_and_hex() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%C3%A9"), "é");
    }

    #[test]
    fn server_spawn_and_exit() {
        use std::time::Duration;
        // Spawn a trivial server that closes immediately; the reader should
        // report Exited rather than hang.
        let Ok(mut server) = LspServer::spawn("/bin/sh", &["-c", "exit 0"], None) else {
            return;
        };
        let mut saw_exit = false;
        for _ in 0..200 {
            if server.is_exited() {
                saw_exit = true;
                break;
            }
            if matches!(server.try_recv(), Some(Incoming::Exited)) {
                server.mark_exited();
                saw_exit = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_exit);
    }

    #[test]
    fn request_ids_increase() {
        // `cat` echoes our requests back but never answers; we only care that
        // the id counter advances.
        let Ok(mut server) = LspServer::spawn("/bin/cat", &[], None) else {
            return;
        };
        let a = server.request("x", &Value::Null);
        let b = server.request("y", &Value::Null);
        assert_eq!(b, a.saturating_add(1));
    }

    #[test]
    fn response_classifies_with_payload() {
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {"items": []},
        });
        let classified = classify(&message);
        assert!(matches!(classified, Incoming::Response { id: 7, .. }));
        let items = match classified {
            Incoming::Response { result, .. } => result.and_then(|r| r.get("items").cloned()),
            Incoming::Request { .. } | Incoming::Notification { .. } | Incoming::Exited => None,
        };
        assert_eq!(items, Some(Value::Array(Vec::new())));
    }

    #[test]
    fn utf16_round_trip() {
        // Only astral chars cost two UTF-16 units: a=1, é=1, 😀=2, z=1.
        let line = "aé😀z";
        assert_eq!(char_to_utf16_col(line, 0), 0);
        assert_eq!(char_to_utf16_col(line, 2), 2);
        assert_eq!(char_to_utf16_col(line, 3), 4);
        assert_eq!(char_to_utf16_col(line, 4), 5);
        // A unit column inside an astral char resolves to the next char.
        assert_eq!(utf16_col_to_char(line, 2), 2);
        assert_eq!(utf16_col_to_char(line, 3), 3);
        assert_eq!(utf16_col_to_char(line, 4), 3);
        assert_eq!(utf16_col_to_char(line, 5), 4);
        // Clamping past the end lands on the last char column.
        assert_eq!(utf16_col_to_char(line, 99), 4);
    }

    #[test]
    fn parse_completions_handles_both_shapes() {
        // A CompletionList.
        let list = serde_json::json!({
            "isIncomplete": false,
            "items": [
                {
                    "label": "main",
                    "kind": 3,
                    "detail": "fn()",
                    "textEdit": {
                        "range": {
                            "start": {"line": 1, "character": 4},
                            "end": {"line": 1, "character": 6},
                        },
                        "newText": "main",
                    },
                },
                {"label": "x", "insertText": "xx"},
                {"kind": 1},
            ],
        });
        let items = parse_completions(&list);
        assert_eq!(items.len(), 2, "label-less items are dropped");
        assert_eq!(items.first().map_or("", |i| i.label.as_str()), "main");
        assert_eq!(items.first().and_then(|i| i.range), Some(((1, 4), (1, 6))));
        assert_eq!(items.get(1).and_then(|i| i.new_text.as_deref()), Some("xx"));

        // A bare array.
        let array = serde_json::json!([{"label": "a"}]);
        assert_eq!(parse_completions(&array).len(), 1);

        // Null and other shapes yield nothing.
        assert!(parse_completions(&Value::Null).is_empty());
    }

    #[test]
    fn parse_jump_result_handles_all_shapes() {
        // An array of Locations (references).
        let locations = serde_json::json!([
            {"uri": "file:///a.rs", "range": {"start": {"line": 3, "character": 7}, "end": {"line": 3, "character": 9}}},
            {"uri": "file:///b.rs", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}},
        ]);
        let targets = parse_jump_result(&locations);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets.first().map_or(0, |t| t.line), 3);
        assert_eq!(targets.first().map_or(0, |t| t.col16), 7);
        assert_eq!(
            targets.first().map_or("", |t| t.uri.as_str()),
            "file:///a.rs"
        );

        // An array of LocationLinks (definition): selection range wins.
        let links = serde_json::json!([
            {
                "targetUri": "file:///a.rs",
                "targetRange": {"start": {"line": 9, "character": 0}, "end": {"line": 9, "character": 20}},
                "targetSelectionRange": {"start": {"line": 9, "character": 4}, "end": {"line": 9, "character": 8}},
            },
        ]);
        let targets = parse_jump_result(&links);
        assert_eq!(targets.first().map_or(0, |t| t.line), 9);
        assert_eq!(targets.first().map_or(0, |t| t.col16), 4);

        // A single object (definition can answer with one Location).
        let single = serde_json::json!({
            "uri": "file:///c.rs",
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}},
        });
        assert_eq!(parse_jump_result(&single).len(), 1);

        // Null yields nothing.
        assert!(parse_jump_result(&Value::Null).is_empty());
    }

    #[test]
    fn parse_symbols_flattens_children_in_order() {
        let symbols = serde_json::json!([
            {
                "name": "outer",
                "detail": "struct",
                "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 12}},
                "children": [
                    {
                        "name": "field",
                        "selectionRange": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 9}},
                    },
                ],
            },
            {"name": "main", "range": {"start": {"line": 5, "character": 3}, "end": {"line": 5, "character": 7}}},
            {"detail": "no name, skipped"},
        ]);
        let parsed = parse_symbols(&symbols);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed.first().map_or("", |s| s.name.as_str()), "outer");
        assert_eq!(parsed.first().map_or(0, |s| s.line), 0);
        // The child follows its parent; the range-only symbol falls back to
        // `range`; the nameless symbol is skipped.
        assert_eq!(parsed.get(1).map_or("", |s| s.name.as_str()), "field");
        assert_eq!(parsed.get(1).map_or(0, |s| s.col16), 4);
        assert_eq!(parsed.get(2).map_or("", |s| s.name.as_str()), "main");
        assert_eq!(parsed.get(2).map_or(0, |s| s.line), 5);
        assert!(parse_symbols(&Value::Null).is_empty());
    }

    #[test]
    fn parse_symbols_falls_back_to_location_range() {
        // Some servers answer with a nested `location` and no selection
        // range; the jump target then comes from `location.range.start`.
        let symbols = serde_json::json!([
            {
                "name": "degraded",
                "location": {
                    "uri": "file:///a.rs",
                    "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 8}},
                },
            },
        ]);
        let parsed = parse_symbols(&symbols);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed.first().map_or("", |s| s.name.as_str()), "degraded");
        assert_eq!(parsed.first().map_or(0, |s| s.line), 2);
        assert_eq!(parsed.first().map_or(0, |s| s.col16), 4);
    }

    #[test]
    fn parse_inlay_hints_flattens_labels_and_pads() {
        let result = serde_json::json!([
            {
                "position": {"line": 1, "character": 9},
                "label": [{"value": ": "}, {"value": "Vec", "location": {"uri": "x"}}, {"value": "<i32>"}],
            },
            {
                "position": {"line": 0, "character": 4},
                "label": "&str",
                "paddingRight": true,
            },
            {
                "position": {"line": 2, "character": 0},
                "label": "x",
                "paddingLeft": true,
            },
        ]);
        // Line 0 is `let v = 1;` — one UTF-16 unit per char.
        let parsed = parse_inlay_hints(&result, &|line| {
            (line == 0).then(|| "let v = 1;".to_owned())
        });
        assert_eq!(parsed.len(), 3);
        // Sorted by position: the line-0 hint first, paddingRight applied.
        assert_eq!(parsed.first().map_or("", |h| h.label.as_str()), "&str ");
        assert_eq!(parsed.first().map_or(0, |h| h.col), 4);
        // Rich labels flatten to their part values, link targets dropped.
        assert_eq!(parsed.get(1).map_or("", |h| h.label.as_str()), ": Vec<i32>");
        assert_eq!(parsed.get(1).map_or(0, |h| h.line), 1);
        // paddingLeft prepends a space.
        assert_eq!(parsed.get(2).map_or("", |h| h.label.as_str()), " x");
    }

    #[test]
    fn parse_inlay_hints_handles_null_and_missing_fields() {
        assert_eq!(parse_inlay_hints(&Value::Null, &|_| None), Vec::new());
        let result = serde_json::json!([
            {"position": {"line": 0, "character": 0}},
            {"label": "no position"},
            {"position": {"line": 0, "character": 0}, "label": ""},
        ]);
        assert_eq!(parse_inlay_hints(&result, &|_| None), Vec::new());
    }
}
