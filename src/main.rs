//! myde: a terminal-first, single-process editor.

mod app;
mod backend;
mod buffer;
mod command;
mod config;
mod dap;
mod git;
mod key;
mod layout;
mod lsp;
mod prompt;
mod pty;
mod render;
mod screen;
mod search;
mod task;
mod term;
mod view;
mod vim;
mod wire;

use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            note(&format!("myde: {error}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<ExitCode> {
    let invocation = match app::parse_args(std::env::args_os().skip(1)) {
        Ok(invocation) => invocation,
        Err(message) => {
            note(&format!("myde: {message}"));
            return Ok(ExitCode::FAILURE);
        }
    };
    match invocation {
        app::Invocation::Help => {
            write_stdout(app::HELP)?;
            Ok(ExitCode::SUCCESS)
        }
        app::Invocation::Version => {
            write_stdout(&format!("{}\n", app::version()))?;
            Ok(ExitCode::SUCCESS)
        }
        app::Invocation::Run(args) => backend::run(&args),
    }
}

fn write_stdout(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

#[expect(
    clippy::print_stderr,
    reason = "used before the terminal is initialised or after it is torn down"
)]
fn note(text: &str) {
    eprintln!("{text}");
}
