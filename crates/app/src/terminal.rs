//! Terminal lifecycle guard and panic-safe restoration.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

static RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALT_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static MAIN_THREAD: std::sync::OnceLock<std::thread::ThreadId> = std::sync::OnceLock::new();

/// Raw ANSI fallback written in addition to crossterm's commands so restoration
/// works even when a backend chooses not to emit ANSI itself.
const RESTORE_ANSI: &[u8] =
    b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[0m";
#[cfg(unix)]
const POP_KITTY_ANSI: &[u8] = b"\x1b[<1u";

/// Install the global panic hook. Must be called at the very top of `main()`.
///
/// Before the previous hook prints the panic message/backtrace, the hook exits
/// the alternate screen, disables mouse capture and bracketed paste, pops the
/// Kitty keyboard enhancement stack if active, shows the cursor, resets SGR
/// attributes, and finally disables raw mode. This applies to background
/// thread panics too: printing into the raw alternate screen would corrupt the
/// display, and a background panic cannot unwind the UI loop, so the process
/// aborts after the message is written to the restored terminal.
pub fn install_panic_hook() {
    if HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let main_thread = *MAIN_THREAD.get_or_init(|| std::thread::current().id());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
        if std::thread::current().id() != main_thread {
            std::process::abort();
        }
    }));
}

/// Idempotently restore the host terminal from raw/fullscreen TUI state.
pub fn restore_terminal() {
    let raw = RAW_ACTIVE.swap(false, Ordering::SeqCst);
    let alt = ALT_ACTIVE.swap(false, Ordering::SeqCst);
    let kitty = KITTY_ACTIVE.swap(false, Ordering::SeqCst);
    if !raw && !alt && !kitty {
        return;
    }

    let mut out = io::stdout();
    if alt {
        let _ = execute!(
            out,
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
    }
    #[cfg(unix)]
    if kitty {
        // crossterm emits the Kitty pop sequence; only write the raw ANSI
        // fallback if that failed so the host stack is popped exactly once.
        if execute!(out, PopKeyboardEnhancementFlags).is_err() {
            let _ = out.write_all(POP_KITTY_ANSI);
        }
    }
    let _ = execute!(out, Show, ResetColor);

    // Unconditional ANSI fallback.
    if alt {
        let _ = out.write_all(RESTORE_ANSI);
    }
    let _ = out.flush();
    if raw {
        let _ = disable_raw_mode();
    }
}

/// RAII owner of the host terminal mode. Dropping it restores the terminal.
pub struct TerminalGuard {
    _private: (),
}

impl TerminalGuard {
    /// Enter raw mode, alternate screen, mouse capture and bracketed paste.
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        RAW_ACTIVE.store(true, Ordering::SeqCst);
        let mut out = io::stdout();
        if let Err(error) = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            restore_terminal();
            return Err(error);
        }
        ALT_ACTIVE.store(true, Ordering::SeqCst);
        let _ = out.flush();

        #[cfg(unix)]
        if keyboard_enhancement_requested() {
            // crossterm's `supports_keyboard_enhancement` blocks for up to two
            // seconds waiting for a terminal reply on Unix, which breaks the
            // cold-start budget and hangs headless PTYs. Enable the enhanced
            // keyboard protocol only when explicitly requested; terminals that
            // do not support it simply ignore the push sequence.
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
            if execute!(out, PushKeyboardEnhancementFlags(flags)).is_ok() {
                KITTY_ACTIVE.store(true, Ordering::SeqCst);
            }
        }

        Ok(Self { _private: () })
    }
}

#[cfg(unix)]
fn keyboard_enhancement_requested() -> bool {
    keyboard_enhancement_requested_from(|key| std::env::var(key).ok())
}

#[cfg(unix)]
fn keyboard_enhancement_requested_from<F>(lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    lookup("KURODE_KEYBOARD_ENHANCEMENT").is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    use super::*;

    #[test]
    #[ignore = "spawned by panic_hook_restores_terminal_in_child_pty"]
    fn panic_child_helper() {
        if std::env::var_os("KURODE_PANIC_CHILD").is_none() {
            return;
        }
        install_panic_hook();
        let _guard = TerminalGuard::enter().expect("enter terminal in child");
        panic!("kurode-panic-sentinel");
    }

    #[cfg(windows)]
    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[test]
    fn panic_hook_restores_terminal_in_child_pty() {
        let exe = std::env::current_exe().expect("current test executable");
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut command = CommandBuilder::new(exe);
        command.args([
            "--exact",
            "terminal::tests::panic_child_helper",
            "--ignored",
            "--nocapture",
        ]);
        command.cwd(std::env::temp_dir());
        command.env("KURODE_PANIC_CHILD", "1");
        command.env("RUST_BACKTRACE", "0");
        let mut child = pair.slave.spawn_command(command).expect("spawn child");
        drop(pair.slave);
        #[cfg(windows)]
        let mut query_writer = pair.master.take_writer().expect("writer");
        let mut reader = pair.master.try_clone_reader().expect("child reader");
        let reader_thread = std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut buffer = [0_u8; 4096];
            #[cfg(windows)]
            let mut scan_tail: Vec<u8> = Vec::new();
            loop {
                match std::io::Read::read(&mut reader, &mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        let chunk = &buffer[..read];
                        output.extend_from_slice(chunk);
                        // ConPTY queries the host cursor position when a child
                        // enters advanced screen modes. A real terminal answers
                        // DSR; this test PTY host must emulate that response.
                        #[cfg(windows)]
                        {
                            scan_tail.extend_from_slice(chunk);
                            while let Some(position) = find_bytes(&scan_tail, b"\x1b[6n") {
                                let _ = query_writer.write_all(b"\x1b[1;1R");
                                let _ = query_writer.flush();
                                scan_tail.drain(..position + 4);
                            }
                            if scan_tail.len() > 16 {
                                let keep_from = scan_tail.len() - 16;
                                scan_tail.drain(..keep_from);
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            output
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut status = None;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    status = Some(exit);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(30)),
                Err(error) => panic!("wait for child failed: {error}"),
            }
        }
        if status.is_none() {
            let _ = child.kill();
        }
        drop(pair.master);
        let output = reader_thread.join().expect("reader thread");
        let text = String::from_utf8_lossy(&output);
        assert!(status.is_some(), "panic child timed out; output:\n{text}");
        assert!(
            text.contains("kurode-panic-sentinel"),
            "panic message missing; output:\n{text}"
        );
        for sequence in ["\x1b[?1049l", "\x1b[?2004l", "\x1b[?25h"] {
            assert!(
                text.contains(sequence),
                "restore sequence {sequence:?} missing; output:\n{text}"
            );
        }
        assert!(
            text.contains("\x1b[?1003;1006l") || text.contains("\x1b[?1000l"),
            "mouse-capture disable missing; output:\n{text}"
        );
        assert!(
            text.contains("\x1b[0m") || text.contains("\x1b[m"),
            "SGR reset missing; output:\n{text}"
        );
        #[cfg(unix)]
        assert!(
            !text.contains("\x1b[?u") && !text.contains("\x1b[c"),
            "startup must not probe keyboard enhancement; output:\n{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn keyboard_enhancement_requires_explicit_opt_in() {
        let env = |value: Option<&'static str>| {
            move |key: &str| {
                if key == "KURODE_KEYBOARD_ENHANCEMENT" {
                    value.map(str::to_owned)
                } else {
                    None
                }
            }
        };
        assert!(!keyboard_enhancement_requested_from(env(None)));
        assert!(!keyboard_enhancement_requested_from(env(Some(""))));
        assert!(!keyboard_enhancement_requested_from(env(Some("0"))));
        assert!(!keyboard_enhancement_requested_from(env(Some("off"))));
        assert!(keyboard_enhancement_requested_from(env(Some("1"))));
        assert!(keyboard_enhancement_requested_from(env(Some("true"))));
        assert!(keyboard_enhancement_requested_from(env(Some("YES"))));
        assert!(keyboard_enhancement_requested_from(env(Some(" on "))));
    }
}
