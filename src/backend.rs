//! The terminal backend: crossterm for mode/input, our own diffed ANSI output.

use crate::app::{Args, Editor};
use crate::key::KeyPress;
use crate::screen::{Screen, Size};
use crossterm::cursor;
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use std::io::{self, BufWriter, Stdout, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

/// Something the UI must react to.
#[derive(Debug)]
pub(crate) enum InputEvent {
    Key(KeyPress),
    Resize(u16, u16),
    Paste(String),
    /// A periodic wake-up so asynchronous sources (LSP, PTYs) are pumped and
    /// rendered even while the user is idle.
    Tick,
    Disconnected,
}

/// What the core needs from a display. The TUI implements this today; a GUI
/// backend can implement the same surface later.
pub(crate) trait Backend {
    fn size(&self) -> Size;
    fn present(&mut self, screen: &Screen) -> io::Result<()>;
    fn next_event(&mut self) -> io::Result<InputEvent>;
    fn write_raw(&mut self, text: &str) -> io::Result<()>;
}

/// The crossterm-backed terminal.
#[derive(Debug)]
pub(crate) struct Tui {
    out: BufWriter<Stdout>,
    events: Receiver<InputEvent>,
    size: Size,
    previous: Screen,
}

impl Tui {
    pub(crate) fn new() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        if let Err(error) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            cursor::Hide
        ) {
            ignore(terminal::disable_raw_mode());
            return Err(error);
        }

        let (width, height) = terminal::size()?;
        let size = Size { width, height };
        let (sender, receiver) = mpsc::channel();
        spawn_input(sender.clone())?;
        spawn_tick(sender)?;
        Ok(Self {
            out: BufWriter::new(io::stdout()),
            events: receiver,
            size,
            previous: Screen::new(size),
        })
    }
}

impl Backend for Tui {
    fn size(&self) -> Size {
        self.size
    }

    fn present(&mut self, screen: &Screen) -> io::Result<()> {
        // An unchanged frame — an idle tick, or a pump with nothing new —
        // costs nothing on the wire.
        if screen.same_as(&self.previous) {
            return Ok(());
        }
        screen.present(&mut self.previous, &mut self.out)?;
        self.out.flush()
    }

    fn next_event(&mut self) -> io::Result<InputEvent> {
        let event = match self.events.recv() {
            Ok(event) => event,
            Err(_error) => InputEvent::Disconnected,
        };
        if let InputEvent::Resize(width, height) = event {
            self.size = Size { width, height };
            return Ok(InputEvent::Resize(width, height));
        }
        Ok(event)
    }

    fn write_raw(&mut self, text: &str) -> io::Result<()> {
        self.out.write_all(text.as_bytes())?;
        self.out.flush()
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        ignore(self.out.flush());
        ignore(execute!(
            self.out,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            cursor::Show
        ));
        ignore(terminal::disable_raw_mode());
    }
}

fn spawn_input(sender: Sender<InputEvent>) -> io::Result<()> {
    drop(
        thread::Builder::new()
            .name(String::from("input"))
            .spawn(move || {
                loop {
                    match event::read() {
                        Ok(Event::Key(key)) => {
                            if let Some(press) = KeyPress::from_crossterm(key)
                                && sender.send(InputEvent::Key(press)).is_err()
                            {
                                return;
                            }
                        }
                        Ok(Event::Resize(width, height)) => {
                            if sender.send(InputEvent::Resize(width, height)).is_err() {
                                return;
                            }
                        }
                        Ok(Event::Paste(text)) => {
                            if sender.send(InputEvent::Paste(text)).is_err() {
                                return;
                            }
                        }
                        Ok(_other) => {}
                        Err(_error) => {
                            if sender.send(InputEvent::Disconnected).is_err() {
                                return;
                            }
                            return;
                        }
                    }
                }
            })?,
    );
    Ok(())
}

/// Wakes the event loop every `TICK` so LSP and terminal output are pumped and
/// rendered without waiting for a keypress. The thread ends when the receiver
/// drops (the editor quits).
fn spawn_tick(sender: Sender<InputEvent>) -> io::Result<()> {
    const TICK: Duration = Duration::from_millis(150);
    drop(
        thread::Builder::new()
            .name(String::from("tick"))
            .spawn(move || {
                loop {
                    thread::sleep(TICK);
                    if sender.send(InputEvent::Tick).is_err() {
                        return;
                    }
                }
            })?,
    );
    Ok(())
}

/// Runs the event loop until the editor quits.
pub(crate) fn run(args: &Args) -> io::Result<ExitCode> {
    let mut backend = Tui::new()?;
    let mut editor = Editor::new(args);
    // Adopt the real terminal size before anything is laid out, so a workspace
    // terminal spawns at the right grid.
    editor.resize(backend.size());
    // Start language servers for any files opened on the command line.
    editor.init_lsp();
    // No files on the command line: a terminal workspace (tmux replacement)
    // is the first thing on screen, in terminal mode and ready to type.
    if args.files.is_empty() {
        editor.init_workspace_terminal();
    }
    let mut code = 0_u8;
    loop {
        editor.resize(backend.size());
        editor.pump_terminals();
        editor.pump_lsp();
        editor.pump_search();
        editor.pump_task();
        editor.pump_dap();
        let screen = editor.render();
        backend.present(&screen)?;
        if let Some(clipboard) = editor.take_clipboard() {
            backend.write_raw(&osc52(&clipboard))?;
        }
        match backend.next_event()? {
            InputEvent::Key(key) => editor.handle_key(key),
            InputEvent::Paste(text) => editor.handle_paste(&text),
            InputEvent::Resize(_width, _height) => {}
            // The pump and render at the top of the loop do the work.
            InputEvent::Tick => {}
            InputEvent::Disconnected => break,
        }
        if let Some(quit) = editor.take_quit() {
            code = quit;
            break;
        }
    }
    Ok(ExitCode::from(code))
}

/// The OSC 52 sequence that puts text on the system clipboard.
pub(crate) fn osc52(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len().saturating_mul(4) / 3 + 8);
    base64(text.as_bytes(), &mut encoded);
    let mut out = String::from("\x1b]52;c;");
    out.push_str(&encoded);
    out.push('\x07');
    out
}

fn base64(bytes: &[u8], out: &mut String) {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk.first().copied().unwrap_or(0));
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let value = (first << 16) | (second << 8) | third;
        push_base64(out, TABLE, ((value >> 18) & 0x3f) as usize);
        push_base64(out, TABLE, ((value >> 12) & 0x3f) as usize);
        if chunk.len() > 1 {
            push_base64(out, TABLE, ((value >> 6) & 0x3f) as usize);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            push_base64(out, TABLE, (value & 0x3f) as usize);
        } else {
            out.push('=');
        }
    }
}

fn push_base64(out: &mut String, table: &[u8; 64], index: usize) {
    if let Some(byte) = table.get(index) {
        out.push(char::from(*byte));
    }
}

/// Explicitly drop a result we cannot act on (terminal teardown paths).
fn ignore<T>(_value: T) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        let mut encoded = String::new();
        base64(b"hello", &mut encoded);
        assert_eq!(encoded, "aGVsbG8=");
        let mut encoded = String::new();
        base64(b"hi!", &mut encoded);
        assert_eq!(encoded, "aGkh");
    }

    #[test]
    fn osc52_wraps_the_payload() {
        let sequence = osc52("hi");
        assert!(sequence.starts_with("\x1b]52;c;"));
        assert!(sequence.ends_with('\x07'));
    }
}
