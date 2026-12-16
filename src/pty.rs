//! PTY spawn and I/O for terminal panes.
//!
//! This module wraps `portable-pty` to provide a clean interface for spawning
//! child processes in a pseudo-terminal and reading/writing their I/O. The
//! architecture is:
//!
//! - **Reader thread**: reads from the pty master and sends data via mpsc channel
//! - **Writer thread**: owns the pty writer and exits when the sender drops (EOF)
//! - **Main thread**: polls the child with `try_wait` and sends `kill` on drop
//!
//! Events are delivered as [`TermEvent::Data`] and [`TermEvent::Exited`].

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::fmt;
use std::io::Read;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

/// Events delivered from the pty to the editor loop.
#[derive(Debug)]
pub(crate) enum TermEvent {
    /// Data read from the pty (stdout + stderr).
    Data(Vec<u8>),
    /// The child process exited with this code.
    Exited(i32),
}

/// A spawned terminal child process.
///
/// Drop this to kill the child and close the pty.
pub(crate) struct PtyChild {
    /// The pty master for resize and I/O.
    master: Box<dyn MasterPty + Send>,
    /// The child process handle.
    child: Box<dyn Child + Send>,
    /// Receiver for events from the reader thread.
    rx: Receiver<TermEvent>,
    /// Sender to the writer thread (dropping this sends EOF to the child).
    writer_tx: Sender<Vec<u8>>,
    /// The last size signalled to the pty, so redundant resizes are skipped.
    rows: u16,
    cols: u16,
    /// Set once the child has been observed to exit.
    exited: bool,
    /// The child's exit code, once observed via [`PtyChild::try_wait`].
    exit_code: Option<i32>,
}

impl fmt::Debug for PtyChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PtyChild")
            .field("rx", &self.rx)
            .finish_non_exhaustive()
    }
}

impl PtyChild {
    /// Spawns a command in a new pty with the given size.
    ///
    /// # Errors
    ///
    /// Returns an error if the pty cannot be created or the command cannot be
    /// spawned.
    pub(crate) fn spawn(cmd: CommandBuilder, rows: u16, cols: u16) -> std::io::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let master = pair.master;

        // Channel for events from the reader thread.
        let (event_tx, event_rx) = channel();

        // Reader thread: reads from pty master and sends events.
        let mut reader = master
            .try_clone_reader()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        thread::spawn(move || {
            let mut buf = vec![0_u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        // EOF or error: child exited. The reader owns no
                        // child handle, so the code here is a placeholder;
                        // the main thread's `try_wait` records the real one.
                        drop(event_tx.send(TermEvent::Exited(-1)));
                        break;
                    }
                    Ok(n) => {
                        let data = buf.get(..n).unwrap_or(&[]).to_vec();
                        if event_tx.send(TermEvent::Data(data)).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        // Channel for writing to the pty.
        let (writer_tx, writer_rx) = channel::<Vec<u8>>();

        // Writer thread: owns the pty writer and exits when sender drops.
        let mut writer = master
            .take_writer()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        thread::spawn(move || {
            // Block on receiving data; exit when sender drops (EOF).
            while let Ok(data) = writer_rx.recv() {
                if std::io::Write::write_all(&mut writer, &data).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            master,
            child,
            rx: event_rx,
            writer_tx,
            rows,
            cols,
            exited: false,
            exit_code: None,
        })
    }

    /// Writes data to the pty (stdin of the child).
    pub(crate) fn write(&self, data: &[u8]) {
        // Ignore errors: the writer thread may have exited if the child died.
        drop(self.writer_tx.send(data.to_vec()));
    }

    /// Tries to wait for the child to exit, returning the exit code if done.
    ///
    /// The exit code is remembered (see [`PtyChild::exit_status`]) so the
    /// status line can report it after the reader thread is gone.
    pub(crate) fn try_wait(&mut self) -> Option<i32> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                let code = i32::try_from(status.exit_code()).unwrap_or(-1);
                self.exit_code = Some(code);
                Some(code)
            }
            Ok(None) => None,
            Err(_) => {
                // Already reaped or unwaitable; keep the first code seen.
                self.exit_code.get_or_insert(-1);
                Some(-1)
            }
        }
    }

    /// The child's exit code, once observed via [`PtyChild::try_wait`].
    pub(crate) const fn exit_status(&self) -> Option<i32> {
        self.exit_code
    }

    /// Kills the child process.
    pub(crate) fn kill(&mut self) {
        drop(self.child.kill());
    }

    /// Resizes the pty, skipping the signal when the size is unchanged.
    pub(crate) fn resize(&mut self, rows: u16, cols: u16) {
        if self.rows == rows && self.cols == cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        // Ignore errors: the pty may have been closed.
        drop(self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }));
    }

    /// True once the child has been observed to exit.
    pub(crate) const fn is_exited(&self) -> bool {
        self.exited
    }

    /// Records that the child exited.
    pub(crate) const fn mark_exited(&mut self) {
        self.exited = true;
    }

    /// Receives the next event from the reader thread.
    pub(crate) fn try_recv(&self) -> Option<TermEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn echo_round_trip() {
        let mut cmd = CommandBuilder::new("/bin/echo");
        cmd.arg("hello");
        let Ok(pty) = PtyChild::spawn(cmd, 24, 80) else {
            return; // Skip test if pty spawn fails
        };

        // Wait for the child to exit and produce output.
        thread::sleep(Duration::from_millis(100));

        let mut output = Vec::new();
        while let Some(TermEvent::Data(data)) = pty.try_recv() {
            output.extend(data);
        }

        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("hello"));
    }

    #[test]
    fn exit_code_is_reported_by_try_wait() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("exit 7");
        let Ok(mut pty) = PtyChild::spawn(cmd, 24, 80) else {
            return; // Skip test if pty spawn fails
        };

        let mut code = None;
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(20));
            while pty.try_recv().is_some() {}
            if let Some(observed) = pty.try_wait() {
                code = Some(observed);
                break;
            }
        }
        assert_eq!(code, Some(7));
        assert_eq!(pty.exit_status(), Some(7));
    }
}
