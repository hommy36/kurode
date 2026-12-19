//! Raw-byte scanner for terminal metadata carried by OSC sequences:
//! `OSC 7` (cwd), `OSC 9;4` (progress) and `OSC 133` (shell integration).

use crate::types::{ProgressState, ShellIntegration, TerminalProgress};

/// Metadata extracted from OSC sequences (attached to each snapshot).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalMetadata {
    pub progress: Option<TerminalProgress>,
    pub shell: ShellIntegration,
}

/// Incremental parser tolerant of arbitrary chunk boundaries.
#[derive(Debug, Default)]
pub struct OscMetadataScanner {
    state: MetaState,
    code: Vec<u8>,
    payload: Vec<u8>,
    metadata: TerminalMetadata,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum MetaState {
    #[default]
    Ground,
    Esc,
    Code,
    Payload,
    EscInOsc,
    Dcs,
    DcsEsc,
    Apc,
    ApcEsc,
    Sos,
    SosEsc,
    Pm,
    PmEsc,
}

const MAX_OSC_PAYLOAD: usize = 16 * 1024;

impl OscMetadataScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn metadata(&self) -> &TerminalMetadata {
        &self.metadata
    }

    /// Feed raw PTY bytes; returns true when metadata changed.
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut changed = false;
        for &byte in bytes {
            match self.state {
                MetaState::Ground => {
                    if byte == 0x1b {
                        self.state = MetaState::Esc;
                    }
                }
                MetaState::Esc => match byte {
                    b']' => {
                        self.state = MetaState::Code;
                        self.code.clear();
                        self.payload.clear();
                    }
                    b'P' => self.state = MetaState::Dcs,
                    b'_' => self.state = MetaState::Apc,
                    b'X' => self.state = MetaState::Sos,
                    b'^' => self.state = MetaState::Pm,
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = MetaState::Ground,
                },
                MetaState::Code => match byte {
                    b';' => self.state = MetaState::Payload,
                    0x07 => self.reset(),
                    0x1b => self.state = MetaState::EscInOsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {
                        if self.code.len() < 8 && !byte.is_ascii_control() {
                            self.code.push(byte);
                        }
                    }
                },
                MetaState::Payload => match byte {
                    0x07 => {
                        changed |= self.finish();
                        self.reset();
                    }
                    0x1b => self.state = MetaState::EscInOsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {
                        if self.payload.len() < MAX_OSC_PAYLOAD {
                            self.payload.push(byte);
                        }
                    }
                },
                MetaState::EscInOsc => match byte {
                    b'\\' | 0x07 => {
                        changed |= self.finish();
                        self.reset();
                    }
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => {
                        self.state = MetaState::Payload;
                        if self.payload.len() < MAX_OSC_PAYLOAD {
                            self.payload.push(byte);
                        }
                    }
                },
                MetaState::Dcs => match byte {
                    0x1b => self.state = MetaState::DcsEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                MetaState::DcsEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = MetaState::Dcs,
                },
                MetaState::Apc => match byte {
                    0x1b => self.state = MetaState::ApcEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                MetaState::ApcEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = MetaState::Apc,
                },
                MetaState::Sos => match byte {
                    0x1b => self.state = MetaState::SosEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                MetaState::SosEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = MetaState::Sos,
                },
                MetaState::Pm => match byte {
                    0x1b => self.state = MetaState::PmEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                MetaState::PmEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = MetaState::Pm,
                },
            }
        }
        changed
    }

    fn reset(&mut self) {
        self.state = MetaState::Ground;
        self.code.clear();
        self.payload.clear();
    }

    fn finish(&mut self) -> bool {
        let code = String::from_utf8_lossy(&self.code).into_owned();
        let payload = String::from_utf8_lossy(&self.payload).into_owned();
        let before = self.metadata.clone();
        match code.as_str() {
            "9" => {
                if let Some(progress) = parse_progress(&payload) {
                    self.metadata.progress = progress;
                }
            }
            "7" => {
                if let Some(cwd) = parse_osc7_cwd(&payload) {
                    self.metadata.shell.cwd = Some(cwd);
                }
            }
            "133" => apply_shell_integration(&mut self.metadata.shell, &payload),
            _ => {}
        }
        self.metadata != before
    }
}

/// Parse `9;4;<state>[;<percent>]` payload (the `9;` part is stripped by the
/// scanner, so `payload` starts with `4;`).
fn parse_progress(payload: &str) -> Option<Option<TerminalProgress>> {
    let mut parts = payload.split(';');
    if parts.next()? != "4" {
        return None;
    }
    let state = parts.next()?;
    let state = match state {
        "0" => return Some(None),
        "1" => ProgressState::Normal,
        "2" => ProgressState::Error,
        "3" => ProgressState::Indeterminate,
        "4" => ProgressState::Warning,
        _ => return None,
    };
    let percent = parts
        .next()
        .and_then(|value| value.trim().parse::<i32>().ok())
        .map(|value| value.clamp(0, 100) as u8);
    Some(Some(TerminalProgress { state, percent }))
}

fn apply_shell_integration(shell: &mut ShellIntegration, payload: &str) {
    let mut parts = payload.split(';');
    let markup = parts.next().unwrap_or_default().trim();
    match markup {
        "A" => {
            shell.prompt_ready = true;
            shell.input_started = false;
            shell.command_running = false;
        }
        "B" => {
            shell.prompt_ready = false;
            shell.input_started = true;
            shell.command_running = false;
        }
        "C" => {
            shell.prompt_ready = false;
            shell.input_started = false;
            shell.command_running = true;
            shell.last_exit_code = None;
        }
        "D" => {
            shell.prompt_ready = false;
            shell.command_running = false;
            shell.last_exit_code = parts
                .next()
                .and_then(|value| value.trim().parse::<i32>().ok());
        }
        _ => {}
    }
}

/// Decode an `OSC 7` `file://[host]/path` payload into a filesystem path string.
pub fn parse_osc7_cwd(payload: &str) -> Option<String> {
    let rest = payload.trim().strip_prefix("file://")?;
    let (authority, encoded_path) = if rest.starts_with('/') {
        ("", rest)
    } else {
        let slash = rest.find('/')?;
        (&rest[..slash], &rest[slash..])
    };
    let authority = percent_decode(authority);
    let mut decoded = percent_decode(encoded_path);
    if decoded.is_empty() {
        return None;
    }
    // `file://C:/...` (drive in the authority slot, possibly `%3A`-encoded).
    let authority_bytes = authority.as_bytes();
    if authority_bytes.len() == 2
        && authority_bytes[0].is_ascii_alphabetic()
        && authority_bytes[1] == b':'
    {
        let mut combined = String::with_capacity(authority.len() + decoded.len());
        combined.push_str(&authority);
        combined.push_str(&decoded);
        return Some(combined);
    }
    // Windows drive paths arrive as `/C:/...`; strip the leading slash.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        decoded.remove(0);
        return Some(decoded);
    }
    Some(decoded)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hi = hex_value(bytes[index + 1]);
            let lo = hex_value(bytes[index + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4) | lo);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(bytes: &[u8]) -> OscMetadataScanner {
        let mut scanner = OscMetadataScanner::new();
        for chunk in bytes.chunks(2) {
            scanner.feed(chunk);
        }
        scanner
    }

    #[test]
    fn parses_osc_9_4_progress_states_and_clears() {
        let mut scanner = OscMetadataScanner::new();
        assert!(scanner.feed(b"\x1b]9;4;1;50\x07"));
        assert_eq!(
            scanner.metadata().progress,
            Some(TerminalProgress {
                state: ProgressState::Normal,
                percent: Some(50)
            })
        );
        assert!(scanner.feed(b"\x1b]9;4;2;250\x1b\\"));
        assert_eq!(
            scanner.metadata().progress,
            Some(TerminalProgress {
                state: ProgressState::Error,
                percent: Some(100)
            })
        );
        assert!(scanner.feed(b"\x1b]9;4;3\x07"));
        assert_eq!(
            scanner.metadata().progress,
            Some(TerminalProgress {
                state: ProgressState::Indeterminate,
                percent: None
            })
        );
        assert!(scanner.feed(b"\x1b]9;4;4;10\x07"));
        assert_eq!(
            scanner.metadata().progress.unwrap().state,
            ProgressState::Warning
        );
        assert!(scanner.feed(b"\x1b]9;4;0;0\x07"));
        assert_eq!(scanner.metadata().progress, None);
        // Invalid progress payloads are ignored and plain notifications do not
        // alter progress state.
        assert!(!scanner.feed(b"\x1b]9;4;9;10\x07"));
        assert!(!scanner.feed(b"\x1b]9;Build done\x07"));
        assert_eq!(scanner.metadata().progress, None);
    }

    #[test]
    fn parses_osc7_cwd_with_percent_decoding_and_windows_drives() {
        assert_eq!(
            parse_osc7_cwd("file://localhost/home/user/My%20Project"),
            Some("/home/user/My Project".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file://host/C:/Users/Me/My%20Repo"),
            Some("C:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file:///C:/Users/Me/My%20Repo"),
            Some("C:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file:///c:/Users/Me/My%20Repo"),
            Some("c:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file://C:/Users/Me/My%20Repo"),
            Some("C:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file://d:/Users/Me/My%20Repo"),
            Some("d:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file://c%3A/Users/Me/My%20Repo"),
            Some("c:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(
            parse_osc7_cwd("file://C%3a/Users/Me/My%20Repo"),
            Some("C:/Users/Me/My Repo".to_owned())
        );
        assert_eq!(parse_osc7_cwd("file://"), None);
        assert_eq!(parse_osc7_cwd("file://host"), None);
        assert_eq!(parse_osc7_cwd("not-a-file-uri"), None);
        let scanner = feed_all(b"\x1b]7;file://localhost/tmp/a%20b\x1b\\");
        assert_eq!(scanner.metadata().shell.cwd.as_deref(), Some("/tmp/a b"));
    }

    #[test]
    fn parses_osc133_shell_integration_state_machine() {
        let mut scanner = OscMetadataScanner::new();
        assert!(scanner.feed(b"\x1b]133;A\x07"));
        assert!(scanner.metadata().shell.prompt_ready);
        assert!(!scanner.metadata().shell.command_running);
        assert!(scanner.feed(b"\x1b]133;B\x07"));
        assert!(scanner.metadata().shell.input_started);
        assert!(scanner.feed(b"\x1b]133;C\x07"));
        assert!(scanner.metadata().shell.command_running);
        assert_eq!(scanner.metadata().shell.last_exit_code, None);
        assert!(scanner.feed(b"\x1b]133;D;7\x07"));
        assert!(!scanner.metadata().shell.command_running);
        assert_eq!(scanner.metadata().shell.last_exit_code, Some(7));
        assert!(scanner.feed(b"\x1b]133;A\x07"));
        assert!(scanner.metadata().shell.prompt_ready);
    }

    #[test]
    fn ignores_osc_inside_dcs_and_unknown_sequences() {
        for sequence in [
            b"\x1bPtmux;\x1b\x1b]9;4;1;50\x07\x1b\\".as_slice(),
            b"\x1b_apc\x1b]133;A\x07\x1b\\".as_slice(),
            b"\x1b^pm\x1b]7;file:///tmp\x07\x1b\\".as_slice(),
            b"\x1b]0;Title\x07".as_slice(),
            b"\x1b]52;c;YWJj\x07".as_slice(),
        ] {
            let scanner = feed_all(sequence);
            assert_eq!(scanner.metadata(), &TerminalMetadata::default());
        }
    }

    #[test]
    fn handles_chunk_boundaries_and_embedded_bel_in_osc7_percent_escape() {
        let mut scanner = OscMetadataScanner::new();
        let bytes = b"pre\x1b]7;file:///tmp/a%20b\x1b\\mid\x1b]9;4;1;75\x07post";
        for byte in bytes {
            scanner.feed(std::slice::from_ref(byte));
        }
        assert_eq!(scanner.metadata().shell.cwd.as_deref(), Some("/tmp/a b"));
        assert_eq!(scanner.metadata().progress.unwrap().percent, Some(75));
    }
}
