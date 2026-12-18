//! JSON-RPC 2.0 `Content-Length` framing used by stdio language servers.

use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADER_LINES: usize = 64;

/// Encode one JSON value into a `Content-Length` framed message.
pub fn encode_message(value: &Value) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Write and flush one framed JSON-RPC message.
pub fn write_message<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let frame = encode_message(value)?;
    writer.write_all(&frame)?;
    writer.flush()
}

/// Read one header line without letting a peer force an unbounded allocation.
/// Returns `Ok(None)` only on clean EOF before any byte of the line is read.
fn read_header_line<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading LSP header line",
            ));
        }
        let (chunk_len, found_newline) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if line.len() + chunk_len > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("LSP header line exceeds {MAX_HEADER_LINE_BYTES} bytes"),
            ));
        }
        line.extend_from_slice(&available[..chunk_len]);
        reader.consume(chunk_len);
        if found_newline {
            return Ok(Some(line));
        }
    }
}

/// Read one framed JSON-RPC message. Returns `Ok(None)` on clean EOF between
/// messages; truncated frames or malformed JSON are errors.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    let mut header_bytes = 0usize;
    let mut header_lines = 0usize;
    loop {
        let Some(line_bytes) = read_header_line(reader)? else {
            if !saw_header {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading LSP headers",
            ));
        };
        saw_header = true;
        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("too many LSP headers: more than {MAX_HEADER_LINES} lines"),
            ));
        }
        header_bytes += line_bytes.len();
        if header_bytes > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("LSP headers exceed {MAX_HEADER_BYTES} bytes"),
            ));
        }
        let line = String::from_utf8(line_bytes).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "LSP header is not valid UTF-8")
        })?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed LSP header: {trimmed}"),
            ));
        };
        if name.trim().eq_ignore_ascii_case("Content-Length") {
            let length = value.trim().parse::<usize>().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length header: {error}"),
                )
            })?;
            content_length = Some(length);
        }
    }
    let Some(length) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP message is missing Content-Length",
        ));
    };
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("LSP message too large: {length} bytes"),
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

/// Build a JSON-RPC request object.
pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

/// Build a JSON-RPC notification object.
pub fn notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

/// Build a JSON-RPC response object.
pub fn response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};

    /// Reader that yields one byte at a time to exercise partial-frame reads.
    struct SlowReader {
        data: Vec<u8>,
        position: usize,
    }

    impl Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.position >= self.data.len() {
                return Ok(0);
            }
            if buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.position];
            self.position += 1;
            Ok(1)
        }
    }

    #[test]
    fn frames_and_parses_json_rpc_messages() {
        let message = request(
            7,
            "textDocument/hover",
            json!({"textDocument": {"uri": "file:///a.rs"}, "position": {"line": 1, "character": 2}}),
        );
        let frame = encode_message(&message).unwrap();
        assert!(frame.starts_with(b"Content-Length: "));
        let text = String::from_utf8_lossy(&frame);
        assert!(text.contains("\r\n\r\n"));

        let mut cursor = Cursor::new(frame);
        let decoded = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, message);
        assert!(read_message(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn reads_back_to_back_messages_and_one_byte_streams() {
        let first = notification("initialized", json!({}));
        let second = response(json!(1), json!({"ok": true}));
        let mut stream = encode_message(&first).unwrap();
        stream.extend(encode_message(&second).unwrap());

        let mut slow = io::BufReader::new(SlowReader {
            data: stream.clone(),
            position: 0,
        });
        assert_eq!(read_message(&mut slow).unwrap().unwrap(), first);
        assert_eq!(read_message(&mut slow).unwrap().unwrap(), second);
        assert!(read_message(&mut slow).unwrap().is_none());

        let mut cursor = Cursor::new(stream);
        assert_eq!(read_message(&mut cursor).unwrap().unwrap(), first);
        assert_eq!(read_message(&mut cursor).unwrap().unwrap(), second);
    }

    #[test]
    fn ignores_extra_headers_and_rejects_malformed_frames() {
        let body = br#"{"jsonrpc":"2.0","id":3,"result":null}"#;
        let raw = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            String::from_utf8_lossy(body)
        );
        let mut cursor = Cursor::new(raw.into_bytes());
        let message = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(message["id"], 3);

        let mut missing = Cursor::new(b"Content-Type: x\r\n\r\n{}".to_vec());
        assert!(read_message(&mut missing).is_err());

        let mut truncated = Cursor::new(b"Content-Length: 50\r\n\r\n{}".to_vec());
        assert!(read_message(&mut truncated).is_err());

        let mut bad_json = Cursor::new(b"Content-Length: 3\r\n\r\nnot".to_vec());
        assert!(read_message(&mut bad_json).is_err());
    }

    #[test]
    fn rejects_oversized_headers_and_frames_without_large_allocations() {
        // Single header line longer than the limit (no newline at all).
        let mut long_line = Cursor::new(vec![b'a'; MAX_HEADER_LINE_BYTES + 1]);
        let error = read_message(&mut long_line).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        // Long line terminated by a newline.
        let mut long_terminated = Cursor::new(
            format!(
                "Content-Length: 2\r\nX-Pad: {}\r\n\r\n{{}}",
                "a".repeat(MAX_HEADER_LINE_BYTES)
            )
            .into_bytes(),
        );
        assert!(read_message(&mut long_terminated).is_err());

        // Too many header lines.
        let mut many_lines = Vec::new();
        for index in 0..=MAX_HEADER_LINES {
            many_lines.extend_from_slice(format!("X-{index}: v\r\n").as_bytes());
        }
        many_lines.extend_from_slice(b"\r\n{}");
        assert!(read_message(&mut Cursor::new(many_lines)).is_err());

        // Total header bytes over budget while each line stays under the line
        // limit and the line count stays under the line limit.
        let mut huge_headers = Vec::new();
        let line_count = (MAX_HEADER_BYTES / 1024) + 2;
        assert!(line_count <= MAX_HEADER_LINES);
        for index in 0..line_count {
            huge_headers
                .extend_from_slice(format!("X-{index}: {}\r\n", "v".repeat(1000)).as_bytes());
        }
        huge_headers.extend_from_slice(b"\r\n{}");
        assert!(read_message(&mut Cursor::new(huge_headers)).is_err());

        // Oversized Content-Length is rejected before allocating the body.
        let mut oversized =
            Cursor::new(format!("Content-Length: {}\r\n\r\n", MAX_FRAME_BYTES + 1).into_bytes());
        let error = read_message(&mut oversized).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("too large"));

        // A frame at the limit is still accepted when the body is present.
        let body = br#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let mut exact = Cursor::new(
            format!(
                "Content-Length: {}\r\n\r\n{}",
                body.len(),
                String::from_utf8_lossy(body)
            )
            .into_bytes(),
        );
        assert_eq!(read_message(&mut exact).unwrap().unwrap()["id"], 1);
    }
}
