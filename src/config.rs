//! Compiled-in configuration: zero files, zero parsing.
//!
//! Anything here can be overridden for the current session with `:set`; nothing
//! is ever persisted. Project convention files are deliberately not consulted
//! for our behavior (formatters still read their own).

use crate::command::Command;
use crate::key::{Key, KeyPress};
use crate::screen::{Color, Style};
use std::path::Path;

/// Per-language defaults, compiled in and keyed by extension.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Language {
    pub(crate) name: &'static str,
    pub(crate) tabstop: u16,
}

const RUST: Language = Language {
    name: "rust",
    tabstop: 4,
};
const PYTHON: Language = Language {
    name: "python",
    tabstop: 4,
};
const NIX: Language = Language {
    name: "nix",
    tabstop: 2,
};
const DATA: Language = Language {
    name: "data",
    tabstop: 2,
};
const SHELL: Language = Language {
    name: "shell",
    tabstop: 4,
};
const PLAIN: Language = Language {
    name: "text",
    tabstop: 4,
};

pub(crate) fn language_for(path: Option<&Path>) -> Language {
    let Some(extension) = path.and_then(Path::extension).and_then(|ext| ext.to_str()) else {
        return PLAIN;
    };
    match extension.to_ascii_lowercase().as_str() {
        "rs" => RUST,
        "py" | "pyi" => PYTHON,
        "nix" => NIX,
        "toml" | "yaml" | "yml" | "json" | "jsonc" | "json5" => DATA,
        "sh" | "bash" | "zsh" | "fish" => SHELL,
        _ => PLAIN,
    }
}

/// How to start an LSP server for a language, compiled in (zero config).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ServerSpec {
    /// Stable identity of the server, used to find and merge it. It matches
    /// the `source` the server stamps its diagnostics with.
    pub(crate) name: &'static str,
    /// Executable name, resolved on `PATH`.
    pub(crate) command: &'static str,
    /// Command-line arguments.
    pub(crate) args: &'static [&'static str],
    /// `initializationOptions` as a JSON object, compiled in.
    pub(crate) initialization_options: &'static str,
}

const RUST_ANALYZER: ServerSpec = ServerSpec {
    name: "rust-analyzer",
    command: "rust-analyzer",
    args: &[],
    // Match `just check`: surface clippy lints, not just rustc diagnostics.
    initialization_options: r#"{"check": {"command": "clippy"}}"#,
};

const RUFF: ServerSpec = ServerSpec {
    name: "ruff",
    command: "ruff",
    args: &["server"],
    initialization_options: r#"{"lint": {"lineLength": 120}}"#,
};

const TY: ServerSpec = ServerSpec {
    name: "ty",
    command: "ty",
    args: &["server"],
    initialization_options: "{}",
};

const RUST_SERVERS: &[ServerSpec] = &[RUST_ANALYZER];
const PYTHON_SERVERS: &[ServerSpec] = &[RUFF, TY];

/// The LSP servers for a language, in priority order (the first one holding
/// a document answers completion, definition, and symbol requests).
pub(crate) fn servers_for(language: &Language) -> &'static [ServerSpec] {
    match language.name {
        "rust" => RUST_SERVERS,
        "python" => PYTHON_SERVERS,
        _ => &[],
    }
}

/// How to start a debug adapter for a language, compiled in (zero config).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdapterSpec {
    /// Executable name, resolved on `PATH`.
    pub(crate) program: &'static str,
    /// Command-line arguments.
    pub(crate) args: &'static [&'static str],
}

const DEBUGPY: AdapterSpec = AdapterSpec {
    program: "debugpy-adapter",
    args: &[],
};

/// The debug adapter for a language, if one is configured.
pub(crate) fn debug_adapter_for(language: &Language) -> Option<AdapterSpec> {
    match language.name {
        "python" => Some(DEBUGPY),
        _ => None,
    }
}

/// Session-mutable editor options. Defaults are compiled in.
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are independent vim options, not a state machine"
)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Options {
    pub(crate) number: bool,
    pub(crate) wrap: bool,
    pub(crate) expandtab: bool,
    pub(crate) autoindent: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            number: true,
            wrap: true,
            expandtab: true,
            autoindent: true,
        }
    }
}

/// A dark theme in true colour. Unknown colours degrade gracefully.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Theme {
    pub(crate) bg: Style,
    pub(crate) fg: Style,
    pub(crate) gutter: Style,
    pub(crate) gutter_active: Style,
    pub(crate) breakpoint: Style,
    pub(crate) current_line: Style,
    pub(crate) selection: Style,
    pub(crate) status: Style,
    pub(crate) status_active: Style,
    pub(crate) message: Style,
    pub(crate) error: Style,
    pub(crate) popup: Style,
    pub(crate) popup_selected: Style,
    pub(crate) hint: Style,
    pub(crate) normal_mode: Style,
    pub(crate) insert_mode: Style,
    pub(crate) visual_mode: Style,
    pub(crate) operator_mode: Style,
    pub(crate) terminal_mode: Style,
    pub(crate) diag_error: Style,
    pub(crate) diag_warn: Style,
    pub(crate) diag_info: Style,
    pub(crate) diag_hint: Style,
}

impl Theme {
    pub(crate) const DARK: Self = Self {
        bg: Style::new(rgb(0x1b, 0x1e, 0x24), rgb(0x1b, 0x1e, 0x24)),
        fg: Style::new(rgb(0xc9, 0xd1, 0xd9), rgb(0x1b, 0x1e, 0x24)),
        gutter: Style::new(rgb(0x5b, 0x63, 0x6d), rgb(0x1b, 0x1e, 0x24)).dim(),
        gutter_active: Style::new(rgb(0xc9, 0xd1, 0xd9), rgb(0x22, 0x28, 0x30)).bold(),
        breakpoint: Style::new(rgb(0xf4, 0x70, 0x67), rgb(0x1b, 0x1e, 0x24)).bold(),
        current_line: Style::new(rgb(0xc9, 0xd1, 0xd9), rgb(0x22, 0x28, 0x30)),
        selection: Style::new(rgb(0xf0, 0xf6, 0xfc), rgb(0x2d, 0x4f, 0x7c)),
        status: Style::new(rgb(0x8b, 0x94, 0x9e), rgb(0x16, 0x1b, 0x22)),
        status_active: Style::new(rgb(0xc9, 0xd1, 0xd9), rgb(0x22, 0x28, 0x30)).bold(),
        message: Style::new(rgb(0x8b, 0x94, 0x9e), rgb(0x16, 0x1b, 0x22)),
        error: Style::new(rgb(0xff, 0x7b, 0x72), rgb(0x16, 0x1b, 0x22)).bold(),
        popup: Style::new(rgb(0xc9, 0xd1, 0xd9), rgb(0x16, 0x1b, 0x22)),
        popup_selected: Style::new(rgb(0xff, 0xff, 0xff), rgb(0x1f, 0x6f, 0xeb)),
        hint: Style::new(rgb(0x5b, 0x63, 0x6d), rgb(0x16, 0x1b, 0x22)).dim(),
        normal_mode: Style::new(rgb(0x7e, 0xe7, 0x87), rgb(0x22, 0x28, 0x30)).bold(),
        insert_mode: Style::new(rgb(0x79, 0xc0, 0xff), rgb(0x22, 0x28, 0x30)).bold(),
        visual_mode: Style::new(rgb(0xd2, 0xa8, 0xff), rgb(0x22, 0x28, 0x30)).bold(),
        operator_mode: Style::new(rgb(0xff, 0xa6, 0x57), rgb(0x22, 0x28, 0x30)).bold(),
        terminal_mode: Style::new(rgb(0x39, 0xc5, 0xcf), rgb(0x22, 0x28, 0x30)).bold(),
        diag_error: Style::new(rgb(0xff, 0x7b, 0x72), rgb(0x1b, 0x1e, 0x24)).underline(),
        diag_warn: Style::new(rgb(0xe5, 0xc0, 0x5b), rgb(0x1b, 0x1e, 0x24)).underline(),
        diag_info: Style::new(rgb(0x79, 0xc0, 0xff), rgb(0x1b, 0x1e, 0x24)).underline(),
        diag_hint: Style::new(rgb(0x8b, 0x94, 0x9e), rgb(0x1b, 0x1e, 0x24)).underline(),
    };
}

impl Default for Theme {
    fn default() -> Self {
        Self::DARK
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

/// The complete compiled-in configuration.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Config {
    pub(crate) options: Options,
    pub(crate) theme: Theme,
}

const BINDINGS: &[(KeyPress, Command)] = &[(KeyPress::ctrl(Key::Char('s')), Command::Save)];

/// Bindings checked before the modal state machine.
pub(crate) const fn bindings() -> &'static [(KeyPress, Command)] {
    BINDINGS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn detects_languages_by_extension() {
        let rust = PathBuf::from("/tmp/x.rs");
        assert_eq!(language_for(Some(&rust)).name, "rust");
        let nix = PathBuf::from("/tmp/x.nix");
        assert_eq!(language_for(Some(&nix)).tabstop, 2);
        assert_eq!(language_for(None).name, "text");
    }

    #[test]
    fn servers_for_lists_the_compiled_in_servers() {
        let rust = language_for(Some(&PathBuf::from("/tmp/x.rs")));
        let names: Vec<&str> = servers_for(&rust).iter().map(|spec| spec.name).collect();
        assert_eq!(names, ["rust-analyzer"]);
        // Python gets two servers: ruff (lint, first/priority) and ty (types).
        let python = language_for(Some(&PathBuf::from("/tmp/x.py")));
        let names: Vec<&str> = servers_for(&python).iter().map(|spec| spec.name).collect();
        assert_eq!(names, ["ruff", "ty"]);
        let plain = language_for(None);
        assert!(servers_for(&plain).is_empty());
    }
}
