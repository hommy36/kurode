//! Incremental raw-byte scanner for OSC 9 / OSC 99 / OSC 777 desktop
//! notifications.
//!
//! `alacritty_terminal`/`vte` handle title, color and clipboard OSC sequences
//! but drop OSC 9/99/777, so the PTY reader observes them in parallel without
//! altering the byte stream fed to the VT parser.

#[derive(Debug, Default)]
pub struct OscNotificationScanner {
    state: ScanState,
    code: Vec<u8>,
    candidate: Candidate,
    first_param: Vec<u8>,
    first_param_open: bool,
    pending: bool,
}

#[derive(Debug, Default)]
enum ScanState {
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Candidate {
    #[default]
    None,
    Osc9,
    Other,
}

impl OscNotificationScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw PTY bytes. Returns true if at least one notification completed
    /// during this call.
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut completed = false;
        for &byte in bytes {
            match self.state {
                ScanState::Ground => {
                    if byte == 0x1b {
                        self.state = ScanState::Esc;
                    }
                }
                ScanState::Esc => match byte {
                    b']' => {
                        self.state = ScanState::Code;
                        self.code.clear();
                        self.candidate = Candidate::None;
                        self.first_param.clear();
                        self.first_param_open = true;
                    }
                    b'P' => self.state = ScanState::Dcs,
                    b'_' => self.state = ScanState::Apc,
                    b'X' => self.state = ScanState::Sos,
                    b'^' => self.state = ScanState::Pm,
                    0x1b => {}
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    _ => self.state = ScanState::Ground,
                },
                ScanState::Code => match byte {
                    b';' => {
                        self.candidate = candidate_for_code(&self.code);
                        self.code.clear();
                        self.first_param.clear();
                        self.first_param_open = true;
                        self.state = ScanState::Payload;
                    }
                    0x07 => {
                        if is_notification_code(&self.code) {
                            self.pending = true;
                            completed = true;
                        }
                        self.reset();
                    }
                    0x1b => {
                        self.candidate = candidate_for_code(&self.code);
                        self.code.clear();
                        self.state = ScanState::EscInOsc;
                    }
                    0x18 | 0x1a => self.reset(),
                    _ => {
                        if self.code.len() < 4 && !byte.is_ascii_control() {
                            self.code.push(byte);
                        } else if self.code.len() >= 4 {
                            self.code.clear();
                            self.code.extend_from_slice(b"----");
                        }
                    }
                },
                ScanState::Payload => match byte {
                    0x07 => {
                        completed |= self.finish_sequence();
                        self.reset();
                    }
                    0x1b => self.state = ScanState::EscInOsc,
                    0x18 | 0x1a => self.reset(),
                    _ => self.record_first_param(byte),
                },
                ScanState::EscInOsc => match byte {
                    b'\\' | 0x07 => {
                        completed |= self.finish_sequence();
                        self.reset();
                    }
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => {
                        self.state = ScanState::Payload;
                        self.record_first_param(byte);
                    }
                },
                ScanState::Dcs => match byte {
                    0x1b => self.state = ScanState::DcsEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                ScanState::DcsEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = ScanState::Dcs,
                },
                ScanState::Apc => match byte {
                    0x1b => self.state = ScanState::ApcEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                ScanState::ApcEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = ScanState::Apc,
                },
                ScanState::Sos => match byte {
                    0x1b => self.state = ScanState::SosEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                ScanState::SosEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = ScanState::Sos,
                },
                ScanState::Pm => match byte {
                    0x1b => self.state = ScanState::PmEsc,
                    0x18 | 0x1a => self.reset(),
                    _ => {}
                },
                ScanState::PmEsc => match byte {
                    b'\\' => self.reset(),
                    0x1b => {}
                    0x18 | 0x1a => self.reset(),
                    _ => self.state = ScanState::Pm,
                },
            }
        }
        completed
    }

    pub fn take_notification(&mut self) -> bool {
        std::mem::take(&mut self.pending)
    }

    /// Feed a chunk and unconditionally consume any pending notification so a
    /// completed notification fires exactly once.
    pub fn feed_and_take(&mut self, bytes: &[u8]) -> bool {
        let completed = self.feed(bytes);
        let pending = self.take_notification();
        completed || pending
    }

    #[cfg(test)]
    pub fn has_pending(&self) -> bool {
        self.pending
    }

    fn record_first_param(&mut self, byte: u8) {
        if !self.first_param_open {
            return;
        }
        if byte == b';' {
            self.first_param_open = false;
        } else if self.first_param.len() < 16 {
            self.first_param.push(byte);
        } else {
            self.first_param_open = false;
        }
    }

    fn finish_sequence(&mut self) -> bool {
        let notify = match self.candidate {
            Candidate::None => false,
            // OSC 9;4;state;progress is ConEmu/Windows Terminal progress
            // reporting, not a desktop notification.
            Candidate::Osc9 => self.first_param != b"4",
            Candidate::Other => true,
        };
        if notify {
            self.pending = true;
        }
        notify
    }

    fn reset(&mut self) {
        self.state = ScanState::Ground;
        self.code.clear();
        self.candidate = Candidate::None;
        self.first_param.clear();
        self.first_param_open = true;
    }
}

fn is_notification_code(code: &[u8]) -> bool {
    matches!(code, b"9" | b"99" | b"777")
}

fn candidate_for_code(code: &[u8]) -> Candidate {
    match code {
        b"9" => Candidate::Osc9,
        b"99" | b"777" => Candidate::Other,
        _ => Candidate::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_osc9_bel_and_osc99_st_with_chunk_boundaries() {
        let bytes = b"\x1b]9;Build\x07";
        for split in 0..=bytes.len() {
            let mut scanner = OscNotificationScanner::new();
            let mut fired = scanner.feed(&bytes[..split]);
            fired |= scanner.feed(&bytes[split..]);
            assert!(fired);
            assert!(scanner.take_notification());
            assert!(!scanner.take_notification());
        }

        let st = b"prefix\x1b]99;i=1;Claude needs input\x1b\\suffix";
        let mut scanner = OscNotificationScanner::new();
        let mut fired = false;
        for chunk in st.chunks(3) {
            fired |= scanner.feed(chunk);
        }
        assert!(fired);
        assert!(scanner.take_notification());
    }

    #[test]
    fn ignores_non_notification_and_malformed_osc_sequences() {
        let mut scanner = OscNotificationScanner::new();
        assert!(!scanner.feed(b"\x1b]0;Window title\x07"));
        assert!(!scanner.feed(b"\x1b]2;Another title\x1b\\"));
        assert!(!scanner.feed(b"\x1b]52;c;YWJj\x07"));
        assert!(!scanner.feed(b"\x1b]90;not a notification\x07"));
        assert!(!scanner.feed(b"\x1b]999;still not\x07"));
        assert!(!scanner.feed(b"\x1b[31mred\x1b[0m"));
        assert!(!scanner.has_pending());

        assert!(scanner.feed(b"\x1b]9;one\x07"));
        assert!(scanner.has_pending());
        assert!(scanner.take_notification());
        assert!(!scanner.feed(b"plain text"));
        assert!(!scanner.has_pending());
    }

    #[test]
    fn handles_title_then_notification_in_same_stream() {
        let mut scanner = OscNotificationScanner::new();
        assert!(scanner.feed(b"\x1b]0;Title\x07\x1b]99;Done\x07"));
        assert!(scanner.has_pending());
        assert!(scanner.take_notification());
    }

    #[test]
    fn feed_and_take_consumes_pending_once() {
        let mut scanner = OscNotificationScanner::new();
        assert!(scanner.feed_and_take(b"\x1b]9;one\x07"));
        assert!(!scanner.has_pending());
        assert!(!scanner.feed_and_take(b"plain output after notification"));
        assert!(!scanner.has_pending());
    }

    #[test]
    fn ignores_osc9_progress_reports() {
        for sequence in [
            b"\x1b]9;4;1;50\x07".as_slice(),
            b"\x1b]9;4;0;0\x07".as_slice(),
            b"\x1b]9;4;3;100\x1b\\".as_slice(),
            b"\x1b]9;4\x07".as_slice(),
        ] {
            for split in 0..=sequence.len() {
                let mut scanner = OscNotificationScanner::new();
                let mut fired = scanner.feed(&sequence[..split]);
                fired |= scanner.feed(&sequence[split..]);
                assert!(
                    !fired,
                    "progress report fired: {:?}",
                    String::from_utf8_lossy(sequence)
                );
                assert!(!scanner.has_pending());
            }
        }
    }

    #[test]
    fn retains_osc9_variants_777_and_99_notifications() {
        for sequence in [
            b"\x1b]9;1;Build\x07".as_slice(),
            b"\x1b]9;2;Build\x07".as_slice(),
            b"\x1b]9;3;Build\x1b\\".as_slice(),
            b"\x1b]9;AttentionTest\x07".as_slice(),
            b"\x1b]777;notify;Title;Body\x07".as_slice(),
            b"\x1b]99;i=1;Needs input\x1b\\".as_slice(),
        ] {
            let mut scanner = OscNotificationScanner::new();
            assert!(
                scanner.feed_and_take(sequence),
                "notification not detected: {:?}",
                String::from_utf8_lossy(sequence)
            );
        }
    }

    #[test]
    fn progress_report_does_not_suppress_following_notification() {
        let mut scanner = OscNotificationScanner::new();
        assert!(!scanner.feed(b"\x1b]9;4;1;50\x07"));
        assert!(scanner.feed(b"\x1b]9;1;Done\x07"));
        assert!(scanner.take_notification());
        assert!(!scanner.take_notification());
    }

    #[test]
    fn dcs_apc_sos_pm_strings_do_not_trigger_embedded_osc_notifications() {
        for sequence in [
            b"\x1bPtmux;\x1b\x1b]9;fake\x07\x1b\\".as_slice(),
            b"\x1bP0;1|17/ab\x1b]9;fake\x07\x1b\\".as_slice(),
            b"\x1b_apc\x1b]99;fake\x07\x1b\\".as_slice(),
            b"\x1bXsos\x1b]777;notify;T;B\x1b\\".as_slice(),
            b"\x1b^pm\x1b]9;fake\x07\x1b\\".as_slice(),
        ] {
            for split in 0..=sequence.len() {
                let mut scanner = OscNotificationScanner::new();
                let mut fired = scanner.feed(&sequence[..split]);
                fired |= scanner.feed(&sequence[split..]);
                assert!(
                    !fired,
                    "split {split} fired: {:?}",
                    String::from_utf8_lossy(sequence)
                );
                assert!(!scanner.has_pending());
                assert!(scanner.feed(b"\x1b]9;real\x07"));
                assert!(scanner.take_notification());
            }
        }
    }

    #[test]
    fn can_and_sub_abort_osc_and_string_sequences() {
        for abort in [0x18_u8, 0x1a] {
            let mut scanner = OscNotificationScanner::new();
            assert!(!scanner.feed(b"\x1b]9;hello"));
            assert!(!scanner.feed(&[abort]));
            assert!(!scanner.feed(b"\x07"));
            assert!(!scanner.has_pending());
            assert!(scanner.feed(b"\x1b]9;real\x07"));
            assert!(scanner.take_notification());

            // Abort inside the OSC code before ';'.
            assert!(!scanner.feed(b"\x1b]9"));
            assert!(!scanner.feed(&[abort]));
            assert!(!scanner.feed(b";payload\x07"));
            assert!(!scanner.has_pending());

            // Abort terminates an ESC-in-OSC pending state.
            assert!(!scanner.feed(b"\x1b]9;hello\x1b"));
            assert!(!scanner.feed(&[abort]));
            assert!(!scanner.has_pending());

            // CAN/SUB also abort DCS/APC/SOS/PM strings.
            for prefix in [
                b"\x1bPtmux;".as_slice(),
                b"\x1b_apc".as_slice(),
                b"\x1bXsos".as_slice(),
                b"\x1b^pm".as_slice(),
            ] {
                let mut scanner = OscNotificationScanner::new();
                assert!(!scanner.feed(prefix));
                assert!(!scanner.feed(&[abort]));
                assert!(!scanner.has_pending());
                assert!(scanner.feed(b"\x1b]9;real\x07"));
                assert!(scanner.take_notification());
            }
        }
    }
}
