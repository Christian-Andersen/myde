//! Content-Length message framing, shared by the LSP and DAP clients.
//!
//! Both protocols carry JSON messages over stdio behind the same
//! `Content-Length: N\r\n\r\n<body>` header, so the wire format lives here
//! once instead of being reinvented per client.

use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::Receiver;

/// Reads one `Content-Length`-framed JSON message. `Ok(None)` on clean EOF.
///
/// Stray output before the first header block (a server printing a banner to
/// stdout, say) is skipped rather than treated as end-of-stream: only a
/// header block with a parseable `Content-Length` starts a message.
pub(crate) fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    loop {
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
            // Not a header block: stray output. Skip it and keep scanning.
            continue;
        };
        let mut body = vec![0_u8; length];
        reader.read_exact(&mut body)?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        return Ok(Some(value));
    }
}

/// Serializes a message and prefixes the `Content-Length` header.
pub(crate) fn frame(message: &Value) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut out = Vec::with_capacity(body.len().saturating_add(32));
    out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Writes queued bytes to a pipe until the channel closes.
pub(crate) fn write_loop(mut pipe: impl Write, rx: Receiver<Vec<u8>>) {
    for bytes in rx {
        if pipe.write_all(&bytes).is_err() || pipe.flush().is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, empty};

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
        let mut reader = BufReader::new(empty());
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
    fn read_message_skips_stray_output_before_the_first_message() {
        let body = r#"{"jsonrpc":"2.0","method":"note"}"#;
        let raw = format!(
            "stray banner line\r\nWarning: also stray\r\n\r\nContent-Length: {}\r\n\r\n{body}",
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
}
