//! Project tasks (`:task`): run a compiled-in check tool as a child
//! process with captured output, parse its JSON diagnostics into the
//! unified model, and report through a channel the editor pumps — the
//! same framing as the search worker.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use serde_json::Value;

use crate::lsp::{Diagnostic, severity};

/// One compiled-in task: what runs, and how its output is parsed. The
/// tools are fixed (zero config); `:task <name>` picks one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TaskSpec {
    pub(crate) name: &'static str,
    pub(crate) program: &'static str,
    pub(crate) args: &'static [&'static str],
    /// Turns the tool's stdout into diagnostics; `root` is the directory
    /// the tool ran in, for resolving the paths it reports.
    pub(crate) parse: fn(stdout: &str, root: &Path) -> Vec<TaskDiagnostic>,
}

/// The tasks `:task` knows.
pub(crate) const TASKS: [TaskSpec; 3] = [
    TaskSpec {
        name: "cargo",
        program: "cargo",
        args: &["check", "--message-format=json"],
        parse: parse_cargo,
    },
    TaskSpec {
        name: "ruff",
        program: "ruff",
        args: &["check", "--output-format=json"],
        parse: parse_ruff,
    },
    TaskSpec {
        name: "ty",
        program: "ty",
        args: &["check", "--output-format=gitlab"],
        parse: parse_ty,
    },
];

/// One diagnostic a task reported: the unified diagnostic, the absolute
/// file path it belongs to, and its UTF-16 column so jumps reuse the LSP
/// path.
#[derive(Clone, Debug)]
pub(crate) struct TaskDiagnostic {
    pub(crate) path: PathBuf,
    pub(crate) diagnostic: Diagnostic,
    pub(crate) col16: usize,
}

/// The task's final report. `error` carries a user-ready message when the
/// tool could not run, or produced nothing parseable and failed.
#[derive(Debug)]
pub(crate) struct TaskReport {
    pub(crate) name: String,
    /// The directory the task ran in, for showing relative paths.
    pub(crate) root: PathBuf,
    pub(crate) diagnostics: Vec<TaskDiagnostic>,
    /// True when [`MAX_DIAGNOSTICS`] was reached and the rest was dropped.
    pub(crate) truncated: bool,
    pub(crate) error: Option<String>,
}

/// Diagnostics collected before the report stops.
const MAX_DIAGNOSTICS: usize = 10_000;

/// Characters of a tool's stderr kept in an error message.
const STDERR_HINT_CHARS: usize = 200;

/// Spawns the task worker for `spec` in `root` and returns the receiving
/// end the editor pumps. The worker never panics: a dropped receiver
/// simply ends it.
pub(crate) fn spawn(spec: TaskSpec, root: PathBuf) -> mpsc::Receiver<TaskReport> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let report = run(&spec, &root);
        // A dropped receiver (the task was replaced) simply ends the
        // worker; the send error is the intended exit path.
        drop(tx.send(report));
    });
    rx
}

/// Runs the task to completion and parses its output. Spawn failures, and
/// tool failures with nothing parseable, become `error`s; a tool that runs
/// and reports nothing is clean.
fn run(spec: &TaskSpec, root: &Path) -> TaskReport {
    let mut child = match Command::new(spec.program)
        .args(spec.args)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return TaskReport {
                name: spec.name.to_owned(),
                root: root.to_path_buf(),
                diagnostics: Vec::new(),
                truncated: false,
                error: Some(format!("task {}: {error}", spec.name)),
            };
        }
    };
    // Drain stderr on its own thread so a chatty tool cannot fill the
    // pipe while stdout is being read.
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            drop(pipe.read_to_string(&mut text));
            text
        })
    });
    let mut out = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        drop(pipe.read_to_end(&mut out));
    }
    let status = child.wait();
    let stderr_text = stderr.map_or_else(String::new, |handle| handle.join().unwrap_or_default());
    let text = String::from_utf8_lossy(&out);
    let mut diagnostics = (spec.parse)(&text, root);
    diagnostics.sort_by(|a, b| {
        (a.path.as_path(), a.diagnostic.line, a.diagnostic.col).cmp(&(
            b.path.as_path(),
            b.diagnostic.line,
            b.diagnostic.col,
        ))
    });
    let truncated = diagnostics.len() > MAX_DIAGNOSTICS;
    diagnostics.truncate(MAX_DIAGNOSTICS);
    let failed = !status.is_ok_and(|status| status.success());
    let error = (diagnostics.is_empty() && failed && !stderr_text.is_empty())
        .then(|| format!("task {}: {}", spec.name, stderr_hint(&stderr_text)));
    TaskReport {
        name: spec.name.to_owned(),
        root: root.to_path_buf(),
        diagnostics,
        truncated,
        error,
    }
}

/// Parses cargo's JSON-lines output: one diagnostic per `compiler-message`
/// that carries a position. Cargo reports file names relative to the
/// package's manifest.
fn parse_cargo(text: &str, root: &Path) -> Vec<TaskDiagnostic> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(diagnostic) = entry.get("message") else {
            continue;
        };
        if diagnostic.get("$message_type").and_then(Value::as_str) != Some("diagnostic") {
            continue;
        }
        let severity = match diagnostic.get("level").and_then(Value::as_str) {
            Some("error") => severity::ERROR,
            Some("warning") => severity::WARNING,
            Some("note" | "help") => severity::INFO,
            // failure-note and anything unknown carry no position.
            _ => continue,
        };
        // The first primary span locates the diagnostic; failing that the
        // first span; without any, there is nothing to point at.
        let Some(span) = diagnostic
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|span| span.get("is_primary").and_then(Value::as_bool) == Some(true))
                    .or_else(|| spans.first())
            })
        else {
            continue;
        };
        let file_name = span
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if file_name.is_empty() {
            continue;
        }
        let file = Path::new(file_name);
        let path = if file.is_absolute() {
            file.to_path_buf()
        } else {
            let manifest = entry
                .get("manifest_path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Path::new(manifest)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(root)
                .join(file)
        };
        // Cargo's positions are 1-based; `column_end` is exclusive.
        let line = json_usize(span, "line_start").saturating_sub(1);
        let col = json_usize(span, "column_start").saturating_sub(1);
        let end_col = json_usize(span, "column_end").saturating_sub(1).max(col);
        let mut message = one_line(
            diagnostic
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        // The primary span's label carries the concrete detail.
        let label = one_line(
            span.get("label")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        if !label.is_empty() && label != message {
            message = format!("{message}: {label}");
        }
        let code = diagnostic
            .get("code")
            .and_then(|code| code.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let col16 = utf16_col(&path, line, col);
        out.push(TaskDiagnostic {
            path,
            diagnostic: Diagnostic {
                line,
                col,
                end_col,
                severity,
                code,
                source: "cargo".to_owned(),
                message,
            },
            col16,
        });
    }
    out
}

/// Parses ruff's JSON output: an array of diagnostics with 1-based
/// `location`/`end_location` and absolute `filename`s.
fn parse_ruff(text: &str, _root: &Path) -> Vec<TaskDiagnostic> {
    let Ok(items) = serde_json::from_str::<Vec<Value>>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in &items {
        let filename = item
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if filename.is_empty() {
            continue;
        }
        let severity = match item.get("severity").and_then(Value::as_str) {
            Some("error") => severity::ERROR,
            Some("warning") => severity::WARNING,
            _ => severity::INFO,
        };
        let Some((line, col)) = point(item.get("location"), "row", "column") else {
            continue;
        };
        // An end on another line still underlines the start's range.
        let end_col = point(item.get("end_location"), "row", "column")
            .filter(|(end_line, _)| *end_line == line)
            .map_or_else(|| col + 1, |(_, end_col)| end_col.max(col));
        let path = PathBuf::from(filename);
        let col16 = utf16_col(&path, line, col);
        out.push(TaskDiagnostic {
            path,
            diagnostic: Diagnostic {
                line,
                col,
                end_col,
                severity,
                code: item
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                source: "ruff".to_owned(),
                message: one_line(
                    item.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
            },
            col16,
        });
    }
    out
}

/// Parses ty's GitLab JSON report: one entry per diagnostic with 1-based
/// `positions` and a path relative to the directory the tool ran in.
fn parse_ty(text: &str, root: &Path) -> Vec<TaskDiagnostic> {
    let Ok(items) = serde_json::from_str::<Vec<Value>>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in &items {
        let code = item
            .get("check_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let severity = match item.get("severity").and_then(Value::as_str) {
            Some("major" | "critical" | "blocker") => severity::ERROR,
            Some("minor") => severity::WARNING,
            _ => severity::INFO,
        };
        let location = item.get("location");
        let raw = location
            .and_then(|location| location.get("path"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let path = {
            let path = Path::new(raw);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(path)
            }
        };
        let positions = location.and_then(|location| location.get("positions"));
        let Some((line, col)) = point(
            positions.and_then(|positions| positions.get("begin")),
            "line",
            "column",
        ) else {
            continue;
        };
        let end_col = point(
            positions.and_then(|positions| positions.get("end")),
            "line",
            "column",
        )
        .filter(|(end_line, _)| *end_line == line)
        .map_or_else(|| col + 1, |(_, end_col)| end_col.max(col));
        // The description repeats the rule name as a prefix; drop it.
        let description = one_line(
            item.get("description")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let prefix = format!("{code}: ");
        let stripped = description.strip_prefix(&prefix).map(str::to_owned);
        let message = stripped.unwrap_or(description);
        let col16 = utf16_col(&path, line, col);
        out.push(TaskDiagnostic {
            path,
            diagnostic: Diagnostic {
                line,
                col,
                end_col,
                severity,
                code: code.to_owned(),
                source: "ty".to_owned(),
                message,
            },
            col16,
        });
    }
    out
}

/// A JSON object's field as a `usize`, or 0 when absent or out of range.
fn json_usize(value: &Value, key: &str) -> usize {
    usize::try_from(value.get(key).and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0)
}

/// A JSON position object's two fields as zero-based (line, column), or
/// `None` when either is absent.
fn point(value: Option<&Value>, line_key: &str, column_key: &str) -> Option<(usize, usize)> {
    let value = value?;
    let line = usize::try_from(value.get(line_key).and_then(Value::as_u64)?).ok()?;
    let column = usize::try_from(value.get(column_key).and_then(Value::as_u64)?).ok()?;
    Some((line.saturating_sub(1), column.saturating_sub(1)))
}

/// Collapses newlines so a diagnostic stays on one buffer line.
fn one_line(text: &str) -> String {
    text.trim().replace(['\n', '\r'], " ")
}

/// The UTF-16 column of `col` within the file's zero-based line, so jumps
/// reuse the LSP path; unreadable files fall back to the char column.
fn utf16_col(path: &Path, line: usize, col: usize) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        return col;
    };
    let Some(line_text) = text.lines().nth(line) else {
        return col;
    };
    crate::lsp::char_to_utf16_col(line_text, col)
}

/// The first stretch of a tool's stderr as a one-line hint.
fn stderr_hint(stderr: &str) -> String {
    let text = one_line(stderr);
    if text.chars().count() <= STDERR_HINT_CHARS {
        return text;
    }
    let cut: String = text.chars().take(STDERR_HINT_CHARS).collect();
    format!("{cut}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory with a manifest and a source file, for the
    /// parsers to resolve against.
    fn fixture(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("myde-task-test-{}-{name}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        assert!(std::fs::create_dir_all(root.join("src")).is_ok());
        assert!(std::fs::write(root.join("Cargo.toml"), "[package]\n").is_ok());
        assert!(
            std::fs::write(
                root.join("src/m.py"),
                "one\ntwo\nthree\nfour\nfive\n    let x: i32 = \"nope\";\n"
            )
            .is_ok()
        );
        root
    }

    #[test]
    fn cargo_parses_diagnostics_with_positions() {
        let root = fixture("cargo");
        // Real `cargo check --message-format=json` shapes: a diagnostic
        // with a primary and a secondary span, a position-less
        // failure-note, a build-finished marker, and junk.
        let entry = serde_json::json!({
            "reason": "compiler-message",
            "manifest_path": root.join("Cargo.toml"),
            "message": {
                "$message_type": "diagnostic",
                "level": "error",
                "message": "mismatched types",
                "code": {"code": "E0308"},
                "spans": [
                    {"file_name": "src/m.py", "line_start": 6, "column_start": 18,
                     "column_end": 24, "is_primary": true,
                     "label": "expected `i32`, found `&str`"},
                    {"file_name": "src/m.py", "line_start": 6, "column_start": 12,
                     "column_end": 15, "is_primary": false,
                     "label": "expected due to this"},
                ],
            },
        });
        let note = serde_json::json!({
            "reason": "compiler-message",
            "message": {"$message_type": "diagnostic", "level": "failure-note",
                        "message": "For more information", "spans": []},
        });
        let finished = serde_json::json!({"reason": "build-finished", "success": false});
        let text = format!(
            "{}\n{}\n{}\nnot json\n",
            serde_json::to_string(&entry).unwrap_or_default(),
            serde_json::to_string(&note).unwrap_or_default(),
            serde_json::to_string(&finished).unwrap_or_default(),
        );

        let result = parse_cargo(&text, &root);
        assert_eq!(result.len(), 1);
        let first = result.first();
        assert_eq!(
            first.map(|entry| entry.path.clone()),
            Some(root.join("src/m.py"))
        );
        let (line, col, end_col, severity, code, source, message, col16) =
            first.map_or((0, 0, 0, 0, "", "", "", 0), |entry| {
                let diagnostic = &entry.diagnostic;
                (
                    diagnostic.line,
                    diagnostic.col,
                    diagnostic.end_col,
                    diagnostic.severity,
                    diagnostic.code.as_str(),
                    diagnostic.source.as_str(),
                    diagnostic.message.as_str(),
                    entry.col16,
                )
            });
        assert_eq!(line, 5);
        assert_eq!(col, 17);
        assert_eq!(end_col, 23);
        assert_eq!(severity, severity::ERROR);
        assert_eq!(code, "E0308");
        assert_eq!(source, "cargo");
        assert_eq!(message, "mismatched types: expected `i32`, found `&str`");
        // The fixture line is ASCII, so the UTF-16 column matches.
        assert_eq!(col16, 17);
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn ruff_parses_location_array() {
        let root = fixture("ruff");
        let file = root.join("src/m.py");
        let items = serde_json::json!([
            {"code": "F401", "message": "`os` imported but unused",
             "severity": "error", "filename": file,
             "location": {"row": 1, "column": 8},
             "end_location": {"row": 1, "column": 10}},
            {"code": "F401", "message": "`sys` imported but unused",
             "severity": "warning", "filename": file,
             "location": {"row": 2, "column": 8},
             "end_location": {"row": 2, "column": 11}},
        ]);
        let text = serde_json::to_string(&items).unwrap_or_default();

        let result = parse_ruff(&text, &root);
        assert_eq!(result.len(), 2);
        let (line, col, end_col, severity, code, source, message) =
            result.first().map_or((0, 0, 0, 0, "", "", ""), |entry| {
                let diagnostic = &entry.diagnostic;
                (
                    diagnostic.line,
                    diagnostic.col,
                    diagnostic.end_col,
                    diagnostic.severity,
                    diagnostic.code.as_str(),
                    diagnostic.source.as_str(),
                    diagnostic.message.as_str(),
                )
            });
        assert_eq!(line, 0);
        assert_eq!(col, 7);
        assert_eq!(end_col, 9);
        assert_eq!(severity, severity::ERROR);
        assert_eq!(code, "F401");
        assert_eq!(source, "ruff");
        assert_eq!(message, "`os` imported but unused");
        let second_severity = result.get(1).map_or(0, |entry| entry.diagnostic.severity);
        assert_eq!(second_severity, severity::WARNING);

        // Broken output parses to nothing.
        assert!(parse_ruff("not json", &root).is_empty());
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn ty_parses_gitlab_report() {
        let root = fixture("ty");
        let file = root.join("src/m.py");
        let items = serde_json::json!([
            {"check_name": "invalid-assignment",
             "description": "invalid-assignment: Object of type `Literal[\"nope\"]` is not assignable to `int`",
             "severity": "major",
             "location": {"path": "src/m.py", "positions": {
                 "begin": {"line": 6, "column": 10},
                 "end": {"line": 6, "column": 16}}}},
        ]);
        let text = serde_json::to_string(&items).unwrap_or_default();

        let result = parse_ty(&text, &root);
        assert_eq!(result.len(), 1);
        let first = result.first();
        assert_eq!(first.map(|entry| entry.path.clone()), Some(file));
        let (line, col, end_col, severity, code, source, message) =
            first.map_or((0, 0, 0, 0, "", "", ""), |entry| {
                let diagnostic = &entry.diagnostic;
                (
                    diagnostic.line,
                    diagnostic.col,
                    diagnostic.end_col,
                    diagnostic.severity,
                    diagnostic.code.as_str(),
                    diagnostic.source.as_str(),
                    diagnostic.message.as_str(),
                )
            });
        assert_eq!(line, 5);
        assert_eq!(col, 9);
        assert_eq!(end_col, 15);
        assert_eq!(severity, severity::ERROR);
        assert_eq!(code, "invalid-assignment");
        assert_eq!(source, "ty");
        assert_eq!(
            message,
            "Object of type `Literal[\"nope\"]` is not assignable to `int`"
        );

        // Broken output parses to nothing.
        assert!(parse_ty("", &root).is_empty());
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn spawn_reports_missing_program() {
        let root = std::env::temp_dir();
        let spec = TaskSpec {
            name: "ghost",
            program: "myde-no-such-task-tool",
            args: &[],
            parse: parse_cargo,
        };
        let report = run(&spec, &root);
        assert!(report.error.is_some());
        assert!(report.diagnostics.is_empty());
    }
}
