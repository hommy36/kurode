//! Incremental raw-byte scanner for xterm terminal-size queries that
//! `alacritty_terminal`'s VTE parser does not dispatch itself.
//!
//! `CSI 18 t` (text area size in characters) is answered by `alacritty_terminal`
//! directly. `CSI 19 t` (screen size in characters, response
//! `CSI 9 ; rows ; cols t`) is ignored by the bundled `vte` parser, so the PTY
//! reader observes it in parallel without altering the byte stream fed to the
//! VT parser.

#[derive(Debug, Default)]
pub struct CsiSizeQueryScanner {
    state: ScanState,
    params: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Dcs,
    DcsEsc,
    Apc,
    ApcEsc,
    Sos,
    SosEsc,
    Pm,
    PmEsc,
}

impl CsiSizeQueryScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw PTY bytes. Returns the number of `CSI 19 t` queries completed
    /// during this call, in the order they appeared.
    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut queried = 0;
        for &byte in bytes {
            match self.state {
                ScanState::Ground => {
                    if byte == 0x1b {
                        self.state = ScanState::Esc;
                    }
                }
                ScanState::Esc => match byte {
                    b'[' => {
                        self.params.clear();
                        self.state = ScanState::Csi;
                    }
                    b']' => self.state = ScanState::Osc,
                    b'P' => self.state = ScanState::Dcs,
                    b'_' => self.state = ScanState::Apc,
                    b'X' => self.state = ScanState::Sos,
                    b'^' => self.state = ScanState::Pm,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Ground,
                },
                ScanState::Csi => match byte {
                    0x1b => {
                        self.params.clear();
                        self.state = ScanState::Esc;
                    }
                    0x18 | 0x1a => {
                        self.params.clear();
                        self.state = ScanState::Ground;
                    }
                    0x20..=0x3f => {
                        if self.params.len() < 16 {
                            self.params.push(byte);
                        }
                    }
                    0x40..=0x7e => {
                        if byte == b't' && self.params == b"19" {
                            queried += 1;
                        }
                        self.params.clear();
                        self.state = ScanState::Ground;
                    }
                    _ => {}
                },
                ScanState::Osc => match byte {
                    0x07 => self.state = ScanState::Ground,
                    0x1b => self.state = ScanState::OscEsc,
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => {}
                },
                ScanState::OscEsc => match byte {
                    b'\\' => self.state = ScanState::Ground,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Osc,
                },
                ScanState::Dcs => match byte {
                    0x1b => self.state = ScanState::DcsEsc,
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => {}
                },
                ScanState::DcsEsc => match byte {
                    b'\\' => self.state = ScanState::Ground,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Dcs,
                },
                ScanState::Apc => match byte {
                    0x1b => self.state = ScanState::ApcEsc,
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => {}
                },
                ScanState::ApcEsc => match byte {
                    b'\\' => self.state = ScanState::Ground,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Apc,
                },
                ScanState::Sos => match byte {
                    0x1b => self.state = ScanState::SosEsc,
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => {}
                },
                ScanState::SosEsc => match byte {
                    b'\\' => self.state = ScanState::Ground,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Sos,
                },
                ScanState::Pm => match byte {
                    0x1b => self.state = ScanState::PmEsc,
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => {}
                },
                ScanState::PmEsc => match byte {
                    b'\\' => self.state = ScanState::Ground,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Pm,
                },
            }
        }
        queried
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_csi_19_t_across_chunk_boundaries() {
        let bytes = b"prefix\x1b[19t";
        for split in 0..=bytes.len() {
            let mut scanner = CsiSizeQueryScanner::new();
            let mut fired = scanner.feed(&bytes[..split]);
            fired += scanner.feed(&bytes[split..]);
            assert_eq!(fired, 1, "split {split}");
        }
    }

    #[test]
    fn counts_multiple_queries_in_order_across_chunks() {
        let mut scanner = CsiSizeQueryScanner::new();
        assert_eq!(scanner.feed(b"\x1b[19t\x1b[19t"), 2);
        assert_eq!(scanner.feed(b"\x1b[19"), 0);
        assert_eq!(scanner.feed(b"t\x1b[19t"), 2);
        assert_eq!(scanner.feed(b"\x1b[18t\x1b[19;1t\x1b[?19t"), 0);
    }

    #[test]
    fn ignores_other_csi_queries_and_osc_payloads() {
        let mut scanner = CsiSizeQueryScanner::new();
        assert_eq!(scanner.feed(b"\x1b[18t"), 0);
        assert_eq!(scanner.feed(b"\x1b[14t"), 0);
        assert_eq!(scanner.feed(b"\x1b[19;1t"), 0);
        assert_eq!(scanner.feed(b"\x1b[?19t"), 0);
        assert_eq!(scanner.feed(b"\x1b]0;\x1b[19t\x07"), 0);
        assert_eq!(scanner.feed(b"\x1b]0;title\x1b\\"), 0);
        assert_eq!(scanner.feed(b"\x1b[19t"), 1);
        assert_eq!(scanner.feed(b"plain text"), 0);
    }

    #[test]
    fn dcs_apc_sos_pm_strings_swallow_embedded_queries_until_st() {
        for sequence in [
            b"\x1bPtmux;\x1b\x1b[19t\x1b\\".as_slice(),
            b"\x1bP0;1|17/ab\x1b[19t\x1b\\".as_slice(),
            b"\x1b_apc\x1b[19t\x1b\\".as_slice(),
            b"\x1bXsos\x1b[19t\x1b\\".as_slice(),
            b"\x1b^pm\x1b[19t\x1b\\".as_slice(),
        ] {
            for split in 0..=sequence.len() {
                let mut scanner = CsiSizeQueryScanner::new();
                let mut fired = scanner.feed(&sequence[..split]);
                fired += scanner.feed(&sequence[split..]);
                assert_eq!(
                    fired,
                    0,
                    "split {split}: {:?}",
                    String::from_utf8_lossy(sequence)
                );
                assert_eq!(
                    scanner.feed(b"\x1b[19t"),
                    1,
                    "scanner must recover after ST"
                );
            }
        }
    }

    #[test]
    fn can_and_sub_abort_sequences() {
        let mut scanner = CsiSizeQueryScanner::new();
        assert_eq!(scanner.feed(b"\x1b[19\x18t"), 0);
        assert_eq!(scanner.feed(b"\x1b[19\x1at"), 0);
        assert_eq!(scanner.feed(b"\x1b]0;title\x18"), 0);
        assert_eq!(scanner.feed(b"\x1b[19t"), 1);
        assert_eq!(scanner.feed(b"\x1b]0;title\x1a"), 0);
        assert_eq!(scanner.feed(b"\x1b[19t"), 1);
        // CAN/SUB also abort DCS/APC/SOS/PM strings.
        for prefix in [
            b"\x1bPtmux;".as_slice(),
            b"\x1b_apc".as_slice(),
            b"\x1bXsos".as_slice(),
            b"\x1b^pm".as_slice(),
        ] {
            for abort in [0x18_u8, 0x1a] {
                let mut scanner = CsiSizeQueryScanner::new();
                assert_eq!(scanner.feed(prefix), 0);
                assert_eq!(scanner.feed(&[abort]), 0);
                assert_eq!(scanner.feed(b"\x1b[19t"), 1);
            }
        }
        // OSC payload containing an aborted query sequence must not fire.
        assert_eq!(scanner.feed(b"\x1b]0;\x1b[19\x18t\x07"), 0);
        assert_eq!(scanner.feed(b"\x1b]0;\x1b[19\x1at\x07"), 0);
    }
}
