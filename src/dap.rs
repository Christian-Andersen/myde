//! DAP client: the Debug Adapter Protocol over stdio.
//!
//! The same framing and thread architecture as the LSP client (`crate::lsp`
//! on `crate::wire`): a reader thread classifies messages onto a channel,
//! a writer thread owns the adapter's stdin, and dropping the client kills
//! the adapter. DAP messages carry `seq`/`type` where JSON-RPC has
//! `id`/`method`.

use serde_json::Value;
use std::io::{self, BufReader};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

/// An incoming message from the adapter, classified by the reader thread.
#[derive(Debug)]
pub(crate) enum DapIncoming {
    /// A reply to one of our requests.
    Response {
        /// Whether the request succeeded.
        success: bool,
        /// The command the reply answers.
        command: String,
        /// The error text when `success` is false.
        message: Option<String>,
        /// The reply payload (`stackFrames`, `variables`, ...).
        body: Value,
    },
    /// An event from the adapter (`initialized`, `stopped`, `output`, ...).
    Event {
        /// The event name.
        event: String,
        /// The event payload.
        body: Value,
    },
    /// The adapter closed its stdout (it exited or crashed).
    Exited,
}

/// A spawned debug adapter process and its I/O threads.
#[derive(Debug)]
pub(crate) struct DapClient {
    /// The child handle, kept to kill and reap the process.
    child: Child,
    /// Sender to the writer thread; dropping it sends EOF to the adapter.
    writer_tx: Sender<Vec<u8>>,
    /// Receiver for classified messages from the reader thread.
    rx: Receiver<DapIncoming>,
    /// Next seq to hand out for our requests.
    next_seq: i64,
    /// Set once the adapter has been observed to exit.
    exited: bool,
}

impl DapClient {
    /// Spawns `command` with `args` and wires up the reader/writer threads.
    pub(crate) fn spawn(command: &str, args: &[&str], cwd: Option<&Path>) -> io::Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Adapters locate their own toolchain; keep the environment.
            .stderr(Stdio::null());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        // The adapter and everything it spawns must leave our session.
        // debugpy hands the controlling terminal to the debuggee
        // (tcsetpgrp on /dev/tty), which would demote us to a background
        // process group and turn every tty read of ours into EIO. In its own
        // session the debuggee's /dev/tty open fails and debugpy skips the
        // handover.
        #[expect(
            unsafe_code,
            reason = "pre_exec runs setsid in the forked child before exec; it captures nothing, does not allocate, and setsid is async-signal-safe"
        )]
        // SAFETY: pre_exec runs its closure in the forked child between fork
        // and exec. The closure captures nothing and allocates nothing;
        // setsid(2) is async-signal-safe, so this is safe in the child.
        let _ = unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()
                    .map(|_session| ())
                    .map_err(io::Error::from)
            })
        };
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
            .name(String::from("dap-write"))
            .spawn(move || crate::wire::write_loop(stdin, writer_rx))?;

        let (event_tx, event_rx) = channel::<DapIncoming>();
        thread::Builder::new()
            .name(String::from("dap-read"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(message)) = crate::wire::read_message(&mut reader) {
                    // Messages that are not DAP traffic are skipped; EOF ends
                    // the loop and reports the adapter as gone.
                    let Some(incoming) = classify(&message) else {
                        continue;
                    };
                    if event_tx.send(incoming).is_err() {
                        break;
                    }
                }
                drop(event_tx.send(DapIncoming::Exited));
            })?;

        Ok(Self {
            child,
            writer_tx,
            rx: event_rx,
            next_seq: 1,
            exited: false,
        })
    }

    /// Sends a request and returns the seq assigned to it.
    pub(crate) fn request(&mut self, command: &str, arguments: &Value) -> i64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let message = serde_json::json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        self.send(&message);
        seq
    }

    /// Serializes, frames, and queues one message for the writer thread.
    fn send(&self, message: &Value) {
        if self.exited {
            return;
        }
        // A frame that will not serialize, or a full writer channel (thread
        // gone), is not worth surfacing; the adapter will simply not get it.
        if let Ok(bytes) = crate::wire::frame(message) {
            drop(self.writer_tx.send(bytes));
        }
    }

    /// Receives the next incoming message, if one is ready.
    pub(crate) fn try_recv(&self) -> Option<DapIncoming> {
        self.rx.try_recv().ok()
    }

    /// Records that the adapter exited.
    pub(crate) const fn mark_exited(&mut self) {
        self.exited = true;
    }
}

impl Drop for DapClient {
    fn drop(&mut self) {
        // Closing the writer signals EOF; killing reaps a stuck adapter. The
        // reader thread sees EOF and stops once its receiver is dropped.
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

/// Classifies a parsed message by its `type`, or `None` when it is not DAP
/// traffic we care about (adapter-initiated requests included: our flows
/// trigger none).
fn classify(message: &Value) -> Option<DapIncoming> {
    match message.get("type").and_then(Value::as_str) {
        Some("response") => Some(DapIncoming::Response {
            success: message
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or_default(),
            command: message
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            message: message
                .get("message")
                .and_then(Value::as_str)
                .map(String::from),
            body: message.get("body").cloned().unwrap_or(Value::Null),
        }),
        Some("event") => Some(DapIncoming::Event {
            event: message
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            body: message.get("body").cloned().unwrap_or(Value::Null),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_response() {
        let message = serde_json::json!({
            "seq": 9, "type": "response", "request_seq": 2, "success": true,
            "command": "launch", "body": {"allThreadsContinued": true},
        });
        assert!(matches!(
            classify(&message),
            Some(DapIncoming::Response {
                success: true,
                command,
                body,
                ..
            }) if command == "launch"
                && body.get("allThreadsContinued").and_then(Value::as_bool) == Some(true)
        ));
    }

    #[test]
    fn classify_response_error_text() {
        let message = serde_json::json!({
            "seq": 9, "type": "response", "request_seq": 3, "success": false,
            "command": "variables", "message": "bad reference",
        });
        assert!(matches!(
            classify(&message),
            Some(DapIncoming::Response {
                success: false,
                message,
                ..
            }) if message.as_deref() == Some("bad reference")
        ));
    }

    #[test]
    fn classify_event() {
        let message = serde_json::json!({
            "seq": 10, "type": "event", "event": "stopped",
            "body": {"reason": "breakpoint", "threadId": 1},
        });
        assert!(matches!(
            classify(&message),
            Some(DapIncoming::Event { event, body })
                if event == "stopped"
                    && body.get("reason").and_then(Value::as_str) == Some("breakpoint")
        ));
    }

    #[test]
    fn classify_requests_and_unknown_are_skipped() {
        let request = serde_json::json!({"seq": 11, "type": "request", "command": "runInTerminal"});
        assert!(classify(&request).is_none());
        let unknown = serde_json::json!({"hello": "world"});
        assert!(classify(&unknown).is_none());
    }

    #[test]
    fn spawn_reports_missing_adapter() {
        let result = DapClient::spawn("myde-no-such-debug-adapter", &[], None);
        assert!(result.is_err());
    }
}
