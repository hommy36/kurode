//! End-to-end tests that launch the real `kurode` binary inside a ConPTY/PTY.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

struct ScreenSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for ScreenSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

struct Screen {
    term: Term<VoidListener>,
    parser: Processor,
    cols: usize,
    rows: usize,
}

impl Screen {
    fn new(cols: usize, rows: usize) -> Self {
        let config = TermConfig {
            scrolling_history: 1000,
            kitty_keyboard: true,
            ..TermConfig::default()
        };
        let term = Term::new(config, &ScreenSize { cols, rows }, VoidListener);
        Self {
            term,
            parser: Processor::new(),
            cols,
            rows,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    fn text(&self) -> String {
        let mut rows = vec![String::new(); self.rows];
        let render = self.term.renderable_content();
        let offset = render.display_offset as i32;
        for indexed in render.display_iter {
            let row = indexed.point.line.0 + offset;
            let col = indexed.point.column.0;
            if row < 0 || row >= self.rows as i32 || col >= self.cols {
                continue;
            }
            let cell = indexed.cell;
            if cell.flags.intersects(
                alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER
                    | alacritty_terminal::term::cell::Flags::LEADING_WIDE_CHAR_SPACER,
            ) {
                continue;
            }
            rows[row as usize].push(cell.c);
            if let Some(extra) = cell.zerowidth() {
                rows[row as usize].extend(extra.iter());
            }
        }
        rows.join("\n")
    }

    fn alt_screen_active(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }
}

struct RunningKurode {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    chunks: mpsc::Receiver<Vec<u8>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    query_scan: Vec<u8>,
    reaped: bool,
}

const TERMINAL_QUERIES: &[(&[u8], &[u8])] = &[
    (b"\x1b[6n", b"\x1b[1;1R"),
    (b"\x1b[?u", b"\x1b[?0u"),
    (b"\x1b[0c", b"\x1b[?1;2c"),
    (b"\x1b[c", b"\x1b[?1;2c"),
];

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn take_query_responses(tail: &mut Vec<u8>) -> Vec<u8> {
    let mut responses = Vec::new();
    loop {
        let mut earliest: Option<(usize, usize, &[u8])> = None;
        for (query, response) in TERMINAL_QUERIES {
            if let Some(position) = find_bytes(tail, query)
                && earliest.is_none_or(|(best, _, _)| position < best)
            {
                earliest = Some((position, query.len(), *response));
            }
        }
        let Some((position, query_len, response)) = earliest else {
            break;
        };
        responses.extend_from_slice(response);
        tail.drain(..position + query_len);
    }
    if tail.len() > 32 {
        let keep_from = tail.len() - 32;
        tail.drain(..keep_from);
    }
    responses
}

impl Drop for RunningKurode {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
        drop(self.writer.take());
        drop(self.master.take());
        if let Some(thread) = self.reader_thread.take() {
            let _ = thread.join();
        }
    }
}

impl RunningKurode {
    fn launch(workspace: &Path, config_dir: &Path, args: &[&str], cols: u16, rows: u16) -> Self {
        Self::launch_with_env(workspace, config_dir, args, cols, rows, &[])
    }

    fn launch_with_env(
        workspace: &Path,
        config_dir: &Path,
        args: &[&str],
        cols: u16,
        rows: u16,
        envs: &[(&str, &str)],
    ) -> Self {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_kurode"));
        command.args(args.iter().copied());
        command.cwd(workspace);
        command.env("KURODE_CONFIG_DIR", config_dir);
        command.env("TERM", "xterm-256color");
        command.env("RUST_BACKTRACE", "0");
        command.env_remove("KURODE_KEYBOARD_ENHANCEMENT");
        for (key, value) in envs {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).expect("spawn kurode");
        drop(pair.slave);
        let writer = pair.master.take_writer().expect("pty writer");
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let (tx, chunks) = mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if tx.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            writer: Some(writer),
            master: Some(pair.master),
            chunks,
            reader_thread: Some(reader_thread),
            query_scan: Vec::new(),
            reaped: false,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        if let Some(writer) = self.writer.as_mut() {
            writer.write_all(bytes).expect("write to pty");
            writer.flush().expect("flush pty input");
        }
    }

    fn drain_into(&mut self, screen: &mut Screen, raw: &mut Vec<u8>, timeout: Duration) {
        match self.chunks.recv_timeout(timeout) {
            Ok(chunk) => {
                raw.extend_from_slice(&chunk);
                screen.feed(&chunk);
                // The test PTY is the host terminal; answer terminal queries
                // (DSR cursor position, primary DA, Kitty flags) the way a real
                // terminal emulator would so the app never waits for a reply.
                self.query_scan.extend_from_slice(&chunk);
                let responses = take_query_responses(&mut self.query_scan);
                if !responses.is_empty() {
                    self.send(&responses);
                }
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
        }
    }

    fn wait_for<F>(&mut self, screen: &mut Screen, raw: &mut Vec<u8>, mut predicate: F)
    where
        F: FnMut(&str) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            self.drain_into(screen, raw, Duration::from_millis(30));
            if predicate(&screen.text()) {
                return;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                self.reaped = true;
                panic!(
                    "kurode exited early ({status})\nraw:\n{}\nscreen:\n{}",
                    String::from_utf8_lossy(raw),
                    screen.text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for screen state\nraw:\n{}\nscreen:\n{}",
                String::from_utf8_lossy(raw),
                screen.text()
            );
        }
    }

    fn wait_exit(&mut self, screen: &mut Screen, raw: &mut Vec<u8>) -> portable_pty::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.drain_into(screen, raw, Duration::from_millis(30));
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    return status;
                }
                Ok(None) => {}
                Err(error) => panic!("wait failed: {error}"),
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.reaped = true;
                panic!(
                    "timed out waiting for kurode to exit\nraw:\n{}\nscreen:\n{}",
                    String::from_utf8_lossy(raw),
                    screen.text()
                );
            }
        }
    }

    fn finish(mut self, raw: &mut Vec<u8>) {
        while let Ok(chunk) = self.chunks.try_recv() {
            raw.extend_from_slice(&chunk);
        }
        drop(self.writer.take());
        drop(self.master.take());
        if let Some(thread) = self.reader_thread.take() {
            let _ = thread.join();
        }
        while let Ok(chunk) = self.chunks.try_recv() {
            raw.extend_from_slice(&chunk);
        }
    }
}

fn workspace_config_fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("m1-workspace");
    let config_dir = temp.path().join("config");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(workspace.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        workspace.join("hello.txt"),
        "hello from disk\nsecond line\n",
    )
    .unwrap();
    fs::write(
        config_dir.join("config.toml"),
        r#"
[ui]
theme = "tokyo-night"
sidebar_width_percent = 20
ai_dock_size_percent = 36

[editor]
tab_size = 4
line_numbers = "absolute"

[terminal]
default_preset = "shell"
scrollback_lines = 1000

[[terminal.presets]]
name = "Shell"
cmd = "auto"
icon = ">"
"#,
    )
    .unwrap();
    temp
}

#[test]
fn binary_opens_three_panes_runs_shell_and_restores_terminal_on_exit() {
    let temp = workspace_config_fixture();
    let workspace = temp.path().join("m1-workspace");
    let config_dir = temp.path().join("config");
    let mut kurode = RunningKurode::launch(
        &workspace,
        &config_dir,
        &[workspace.to_str().unwrap()],
        140,
        40,
    );
    let mut screen = Screen::new(140, 40);
    let mut raw = Vec::new();

    kurode.wait_for(&mut screen, &mut raw, |text| {
        text.contains("Kurode")
            && text.contains("M1-WORKSPACE")
            && text.contains("Shell")
            && !text.contains("No AI CLI")
    });
    assert!(screen.alt_screen_active(), "app runs on alternate screen");
    let text = screen.text();
    assert!(text.contains("hello.txt"), "explorer shows workspace files");
    assert!(text.contains("src"));
    assert!(text.contains("Shell"));
    assert!(text.contains("Kurode"));

    // Ctrl+Q quits from the editor focus.
    kurode.send(&[0x11]);
    let status = kurode.wait_exit(&mut screen, &mut raw);
    assert!(status.success(), "kurode exited cleanly: {status}");
    kurode.finish(&mut raw);

    let raw_text = String::from_utf8_lossy(&raw);
    for sequence in ["\x1b[?1049l", "\x1b[?2004l", "\x1b[?25h"] {
        assert!(
            raw_text.contains(sequence),
            "terminal restore sequence {sequence:?} missing"
        );
    }
    let mut final_screen = Screen::new(140, 40);
    final_screen.feed(&raw);
    assert!(
        !final_screen.alt_screen_active(),
        "alternate screen must be left on clean exit"
    );
}

#[test]
fn binary_runs_fake_ai_cli_version_preset_with_shim() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ai-workspace");
    let config_dir = temp.path().join("config");
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let command_name = "kurode-fake-ai";
    let expected_output = "Kurode Fake CLI 1.0";
    #[cfg(windows)]
    {
        fs::write(
            bin_dir.join("kurode-fake-ai.cmd"),
            format!(
                "@echo off
echo {expected_output}
"
            ),
        )
        .unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = bin_dir.join(command_name);
        fs::write(
            &script,
            format!(
                "#!/bin/sh
echo {expected_output}
"
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
    }

    fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"
[terminal]
default_preset = "fakeai"

[[terminal.presets]]
name = "FakeAI"
cmd = "{command_name}"
args = ["--version"]
icon = ">"
"#
        ),
    )
    .unwrap();

    let old_path = std::env::var("PATH").unwrap_or_default();
    let separator = if cfg!(windows) { ";" } else { ":" };
    let path = format!("{}{separator}{old_path}", bin_dir.display());
    let mut kurode = RunningKurode::launch_with_env(
        &workspace,
        &config_dir,
        &[workspace.to_str().unwrap()],
        120,
        36,
        &[("PATH", &path)],
    );
    let mut screen = Screen::new(120, 36);
    let mut raw = Vec::new();
    kurode.wait_for(&mut screen, &mut raw, |text| {
        text.contains("FakeAI") && text.contains(expected_output)
    });
    assert!(
        screen.text().contains(expected_output),
        "fake AI CLI version output did not render:
{}",
        screen.text()
    );
    kurode.send(&[0x11]);
    let status = kurode.wait_exit(&mut screen, &mut raw);
    assert!(status.success(), "kurode exited cleanly: {status}");
    kurode.finish(&mut raw);
}

#[test]
fn binary_opens_file_argument_in_editor_and_quits_cleanly() {
    let temp = workspace_config_fixture();
    let workspace = temp.path().join("m1-workspace");
    let config_dir = temp.path().join("config");
    let file = workspace.join("hello.txt");
    let mut kurode =
        RunningKurode::launch(&workspace, &config_dir, &[file.to_str().unwrap()], 140, 40);
    let mut screen = Screen::new(140, 40);
    let mut raw = Vec::new();

    kurode.wait_for(&mut screen, &mut raw, |text| {
        text.contains("hello.txt")
            && text.contains("hello from disk")
            && text.contains("second line")
            && text.contains("Ln 1, Col 1")
            && text.contains("Plain Text")
            && text.contains("Shell")
    });
    assert!(screen.text().contains("Shell"));

    kurode.send(&[0x11]);
    let status = kurode.wait_exit(&mut screen, &mut raw);
    assert!(status.success());
    kurode.finish(&mut raw);
}
