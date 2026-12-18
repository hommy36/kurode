//! System clipboard wrapper with SSH/OSC 52 fallback.
//!
//! Local sessions prefer the native OS clipboard (`arboard`). When running
//! inside an SSH session without a local display server, or when the native
//! clipboard is unavailable, writes fall back to an OSC 52 escape sequence
//! (`\x1b]52;c;<base64>\x07`) that the host terminal copies on our behalf.

/// Result of a clipboard copy attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardOutcome {
    /// Written directly to the native OS clipboard.
    Native,
    /// Native clipboard unavailable or remote SSH session: write this escape
    /// sequence to the host terminal after the next frame flush.
    Osc52(String),
    /// Neither native nor OSC 52 delivery was possible.
    Unavailable(String),
}

/// Read UTF-8 text from the OS clipboard.
pub fn read_text() -> Result<String, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
    clipboard.get_text().map_err(|error| error.to_string())
}

/// Write text to the native OS clipboard (no OSC 52 fallback).
pub fn write_text(text: &str) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
    clipboard
        .set_text(text.to_owned())
        .map_err(|error| error.to_string())
}

/// Detect an SSH session without a local display server using the process
/// environment.
pub fn is_ssh_session() -> bool {
    is_ssh_session_from(|key| std::env::var(key).ok())
}

/// Pure environment probe used by tests: true when `SSH_CONNECTION` or
/// `SSH_TTY` is non-empty and neither `DISPLAY` nor `WAYLAND_DISPLAY` exists.
pub fn is_ssh_session_from<F>(lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| lookup(key).is_some_and(|value| !value.trim().is_empty());
    if !non_empty("SSH_CONNECTION") && !non_empty("SSH_TTY") {
        return false;
    }
    !non_empty("DISPLAY") && !non_empty("WAYLAND_DISPLAY")
}

/// Standard base64 encoding (RFC 4648, with padding, no line breaks).
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(first >> 2) as usize] as char);
        out.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(third & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Encode text as an OSC 52 clipboard-set sequence without a length limit.
#[cfg(test)]
pub fn encode_osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

/// Number of bytes in the base64 payload of an OSC 52 clipboard sequence for
/// `text` (the raw UTF-8 bytes encoded, not the UTF-8 length of `text`).
///
/// This matches the length checked by [`encode_osc52_with_limit`], so callers
/// can gate OSC 52 delivery without allocating the encoded sequence.
pub fn osc52_encoded_len(text: &str) -> usize {
    base64_encode(text.as_bytes()).len()
}

/// Encode text as OSC 52 while enforcing a maximum base64 payload size.
///
/// `max_payload_bytes` is compared against the length in bytes of the base64
/// encoding of the UTF-8 text (see [`osc52_encoded_len`]), not against the
/// raw text length. The escape sequence framing (`\x1b]52;c;` and `\x07`) is
/// not counted toward the limit.
pub fn encode_osc52_with_limit(text: &str, max_payload_bytes: usize) -> Result<String, String> {
    let payload = base64_encode(text.as_bytes());
    if payload.len() > max_payload_bytes {
        return Err(format!(
            "OSC 52 payload too large ({} bytes > limit {} bytes)",
            payload.len(),
            max_payload_bytes
        ));
    }
    Ok(format!("\x1b]52;c;{payload}\x07"))
}

/// Pure strategy resolver shared by [`copy_text`] and unit tests.
///
/// Native clipboard wins when not in SSH and `native` succeeded. Otherwise
/// OSC 52 is attempted under the configured payload limit.
pub fn resolve_copy_result(
    ssh_session: bool,
    native: Result<(), String>,
    text: &str,
    max_payload_bytes: usize,
) -> ClipboardOutcome {
    if !ssh_session && native.is_ok() {
        return ClipboardOutcome::Native;
    }
    match encode_osc52_with_limit(text, max_payload_bytes) {
        Ok(sequence) => ClipboardOutcome::Osc52(sequence),
        Err(osc_error) => {
            let message = match native {
                Err(native_error) if !ssh_session => {
                    format!("{native_error}; {osc_error}")
                }
                _ => osc_error,
            };
            ClipboardOutcome::Unavailable(message)
        }
    }
}

/// Copy text using the native clipboard when available, falling back to OSC 52
/// for SSH sessions or native clipboard failures.
pub fn copy_text(text: &str, max_payload_bytes: usize) -> ClipboardOutcome {
    let ssh_session = is_ssh_session();
    let native = if ssh_session {
        Err("SSH session".to_owned())
    } else {
        write_text(text)
    };
    resolve_copy_result(ssh_session, native, text, max_payload_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_vectors_and_unicode() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode("中文".as_bytes()), "5Lit5paH");
        assert_eq!(base64_encode("🚀".as_bytes()), "8J+agA==");
    }

    #[test]
    fn encodes_osc52_sequences_and_enforces_payload_limit() {
        assert_eq!(encode_osc52("hello"), "\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(encode_osc52(""), "\x1b]52;c;\x07");
        assert_eq!(encode_osc52("中文"), "\x1b]52;c;5Lit5paH\x07");
        let sequence = encode_osc52_with_limit("hello", 8).unwrap();
        assert_eq!(sequence, "\x1b]52;c;aGVsbG8=\x07");
        let error = encode_osc52_with_limit("hello", 7).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        assert!(error.contains("8 bytes"), "{error}");
        assert!(encode_osc52_with_limit("", 0).is_ok());
        assert!(encode_osc52_with_limit("x", 0).is_err());
    }

    #[test]
    fn base64_chunks_longer_inputs_without_line_breaks() {
        let text = "The quick brown fox jumps over the lazy dog";
        let encoded = base64_encode(text.as_bytes());
        assert_eq!(
            encoded,
            "VGhlIHF1aWNrIGJyb3duIGZveCBqdW1wcyBvdmVyIHRoZSBsYXp5IGRvZw=="
        );
        assert!(!encoded.contains('\n'));
        assert!(!encoded.contains('\r'));
        for len in 1..=8 {
            let input = vec![b'A'; len];
            let encoded = base64_encode(&input);
            assert_eq!(encoded.len(), len.div_ceil(3) * 4, "len {len}");
            assert_eq!(encoded.len() % 4, 0, "len {len}");
            assert!(
                encoded
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=')),
                "unexpected character in {encoded}"
            );
        }
    }

    #[test]
    fn osc52_payload_limit_uses_encoded_length_and_exact_boundary() {
        let payload = base64_encode("中文".as_bytes());
        assert_eq!(payload.len(), 8);
        assert_eq!(
            encode_osc52_with_limit("中文", 8).unwrap(),
            "\x1b]52;c;5Lit5paH\x07"
        );
        let error = encode_osc52_with_limit("中文", 7).unwrap_err();
        assert!(error.contains("8 bytes"), "{error}");
        assert!(error.contains("limit 7"), "{error}");
        assert_eq!(
            encode_osc52_with_limit("hello", 8).unwrap(),
            encode_osc52("hello")
        );
    }

    #[test]
    fn osc52_encoded_len_matches_encoded_payload_and_boundaries() {
        assert_eq!(osc52_encoded_len(""), 0);
        assert_eq!(osc52_encoded_len("f"), 4);
        assert_eq!(osc52_encoded_len("fo"), 4);
        assert_eq!(osc52_encoded_len("foo"), 4);
        assert_eq!(osc52_encoded_len("foob"), 8);
        assert_eq!(osc52_encoded_len("hello"), 8);
        assert_eq!(osc52_encoded_len("中文"), 8);
        assert_eq!(osc52_encoded_len("🚀"), 8);
        // 1/2/3 raw bytes map to 4 base64 bytes; 4/5/6 map to 8.
        for raw_len in 0..=32 {
            let text = "a".repeat(raw_len);
            let expected = raw_len.div_ceil(3) * 4;
            assert_eq!(osc52_encoded_len(&text), expected, "raw len {raw_len}");
            let encoded = base64_encode(text.as_bytes());
            assert_eq!(osc52_encoded_len(&text), encoded.len());
            // Exact boundary: limit == encoded length succeeds, one less fails.
            assert!(encode_osc52_with_limit(&text, expected).is_ok());
            if expected > 0 {
                let error = encode_osc52_with_limit(&text, expected - 1).unwrap_err();
                assert!(error.contains("too large"), "{error}");
            }
        }
        let text = "中文 clipboard 测试";
        assert_eq!(
            osc52_encoded_len(text),
            encode_osc52_with_limit(text, usize::MAX).unwrap().len() - "\x1b]52;c;\x07".len()
        );
        assert_eq!(
            osc52_encoded_len(text),
            encode_osc52(text).len() - "\x1b]52;c;\x07".len()
        );
    }

    #[test]
    fn detects_ssh_session_only_without_local_display() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert!(!is_ssh_session_from(env(&[])));
        assert!(!is_ssh_session_from(env(&[("DISPLAY", ":0")])));
        assert!(is_ssh_session_from(env(&[(
            "SSH_CONNECTION",
            "1.2.3.4 1234"
        )])));
        assert!(is_ssh_session_from(env(&[("SSH_TTY", "/dev/pts/1")])));
        assert!(is_ssh_session_from(env(&[
            ("SSH_CONNECTION", "1.2.3.4 1234"),
            ("SSH_TTY", "/dev/pts/1"),
        ])));
        assert!(!is_ssh_session_from(env(&[
            ("SSH_CONNECTION", "1.2.3.4 1234"),
            ("DISPLAY", ":0"),
        ])));
        assert!(!is_ssh_session_from(env(&[
            ("SSH_TTY", "/dev/pts/1"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ])));
        assert!(!is_ssh_session_from(env(&[("SSH_CONNECTION", "   ")])));
        assert!(is_ssh_session_from(env(&[
            ("SSH_CONNECTION", "1.2.3.4 1234"),
            ("DISPLAY", "   "),
        ])));
        assert!(is_ssh_session_from(env(&[
            ("SSH_TTY", "/dev/pts/2"),
            ("WAYLAND_DISPLAY", ""),
        ])));
        assert!(!is_ssh_session_from(env(&[("DISPLAY", ":0")])));
        assert!(!is_ssh_session_from(env(&[
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ])));
    }

    #[test]
    fn copy_strategy_prefers_native_then_falls_back_to_osc52() {
        assert_eq!(
            resolve_copy_result(false, Ok(()), "hello", 100),
            ClipboardOutcome::Native
        );
        // Local native success wins even when the OSC 52 limit is zero.
        assert_eq!(
            resolve_copy_result(false, Ok(()), "hello", 0),
            ClipboardOutcome::Native
        );
        assert_eq!(
            resolve_copy_result(false, Err("no clipboard".to_owned()), "hello", 100),
            ClipboardOutcome::Osc52("\x1b]52;c;aGVsbG8=\x07".to_owned())
        );
        assert_eq!(
            resolve_copy_result(true, Ok(()), "hello", 100),
            ClipboardOutcome::Osc52("\x1b]52;c;aGVsbG8=\x07".to_owned())
        );
        match resolve_copy_result(false, Err("no clipboard".to_owned()), "hello", 4) {
            ClipboardOutcome::Unavailable(message) => {
                assert!(message.contains("no clipboard"), "{message}");
                assert!(message.contains("too large"), "{message}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        match resolve_copy_result(true, Err("SSH".to_owned()), "hello", 4) {
            ClipboardOutcome::Unavailable(message) => {
                assert!(message.contains("too large"), "{message}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
}
