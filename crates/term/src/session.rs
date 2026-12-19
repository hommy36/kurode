//! Live PTY session backed by `portable-pty` (ConPTY on Windows) and
//! `alacritty_terminal`'s VT state machine.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::{Config as TermConfig, Osc52, Term};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc::UnboundedSender;

use crate::activity::{ActivityState, ActivityTracker};
use crate::command::ResolvedCommand;
use crate::emulator::{SnapshotMeta, build_snapshot, color_for_index, map_modes};
use crate::error::TermError;
use crate::event::{SessionId, TerminalEvent};
use crate::notification::OscNotificationScanner;
use crate::osc_metadata::{OscMetadataScanner, TerminalMetadata};
use crate::process_tree::ProcessTreeGuard;
use crate::query::CsiSizeQueryScanner;
use crate::search::{extract_grid, search_extracted};
use crate::types::{ExitInfo, TermPalette, TerminalModes, TerminalSearchMatch, TerminalSnapshot};

/// Everything needed to launch one PTY session.
#[derive(Debug, Clone)]
pub struct SpawnOptions {
    pub name: String,
    pub icon: String,
    pub command: ResolvedCommand,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
    pub scrollback: usize,
    pub palette: TermPalette,
}

/// Trait object bounds required by portable-pty readers and writers.
struct DimensionsForTerm {
    cols: usize,
    rows: usize,
}

impl Dimensions for DimensionsForTerm {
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

type ColorFormatter = Arc<dyn Fn(Rgb) -> String + Sync + Send + 'static>;

enum DeferredResponse {
    Text(String),
    Color {
        index: usize,
        formatter: ColorFormatter,
    },
}

const MIN_COLS: u16 = 2;
const MIN_ROWS: u16 = 1;
const MAX_COLS: u16 = 1_000;
const MAX_ROWS: u16 = 500;
const MIN_CELL_SIZE: u16 = 1;
const MAX_CELL_SIZE: u16 = 64;

const PTY_WRITE_QUEUE_CAPACITY: usize = 64;
const PTY_WRITE_QUEUE_MAX_BYTES: usize = 512 * 1024;
const PTY_WRITER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

fn validate_dimensions(cols: u16, rows: u16) -> Result<(), TermError> {
    if !(MIN_COLS..=MAX_COLS).contains(&cols) || !(MIN_ROWS..=MAX_ROWS).contains(&rows) {
        return Err(TermError::InvalidDimensions { cols, rows });
    }
    Ok(())
}

fn validate_cell_size(cell_width: u16, cell_height: u16) -> Result<(), TermError> {
    if !(MIN_CELL_SIZE..=MAX_CELL_SIZE).contains(&cell_width)
        || !(MIN_CELL_SIZE..=MAX_CELL_SIZE).contains(&cell_height)
    {
        return Err(TermError::InvalidCellSize {
            cell_width,
            cell_height,
        });
    }
    Ok(())
}

fn pixel_size(cols: u16, rows: u16, cell_width: u16, cell_height: u16) -> (u16, u16) {
    let width = (cols as u32)
        .saturating_mul(cell_width as u32)
        .min(u16::MAX as u32) as u16;
    let height = (rows as u32)
        .saturating_mul(cell_height as u32)
        .min(u16::MAX as u32) as u16;
    (width, height)
}

fn pack_cell_size(cell_width: u16, cell_height: u16) -> u32 {
    pack_size(cell_height, cell_width)
}

fn unpack_cell_size(packed: u32) -> (u16, u16) {
    let (cell_height, cell_width) = unpack_size(packed);
    (cell_width, cell_height)
}

#[derive(Debug, Default)]
struct OscSegmentScanner {
    state: OscScanState,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum OscScanState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    DcsEntry,
    DcsPassthrough,
    SosPmApcString,
}

impl OscSegmentScanner {
    /// Record segment end offsets at the end of each completed OSC sequence and
    /// at the end of `bytes`. Splitting at OSC boundaries lets the reader flush
    /// color-query responses while the VT parser still holds the colors that
    /// were active when the query was parsed.
    fn segment_ends(&mut self, bytes: &[u8], ends: &mut Vec<usize>) {
        ends.clear();
        if bytes.is_empty() {
            return;
        }
        for (index, &byte) in bytes.iter().enumerate() {
            let ended_osc = self.advance(byte);
            let is_last = index + 1 == bytes.len();
            if ended_osc || is_last {
                ends.push(index + 1);
            }
        }
    }

    fn advance(&mut self, byte: u8) -> bool {
        match self.state {
            OscScanState::Ground => {
                if byte == 0x1b {
                    self.state = OscScanState::Escape;
                }
                false
            }
            OscScanState::Escape => match byte {
                b'[' => {
                    self.state = OscScanState::Csi;
                    false
                }
                b']' => {
                    self.state = OscScanState::Osc;
                    false
                }
                b'P' => {
                    self.state = OscScanState::DcsEntry;
                    false
                }
                b'X' | b'^' | b'_' => {
                    self.state = OscScanState::SosPmApcString;
                    false
                }
                0x1b => false,
                0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    false
                }
                0x20..=0x2f => {
                    self.state = OscScanState::EscapeIntermediate;
                    false
                }
                0x30..=0x7e => {
                    self.state = OscScanState::Ground;
                    false
                }
                _ => false,
            },
            OscScanState::EscapeIntermediate => match byte {
                0x30..=0x7e => {
                    self.state = OscScanState::Ground;
                    false
                }
                0x1b => {
                    self.state = OscScanState::Escape;
                    false
                }
                0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    false
                }
                _ => false,
            },
            OscScanState::Csi => match byte {
                0x40..=0x7e => {
                    self.state = OscScanState::Ground;
                    false
                }
                0x1b => {
                    self.state = OscScanState::Escape;
                    false
                }
                0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    false
                }
                _ => false,
            },
            OscScanState::Osc => match byte {
                0x07 | 0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    true
                }
                0x1b => {
                    self.state = OscScanState::Escape;
                    true
                }
                _ => false,
            },
            OscScanState::DcsEntry => match byte {
                0x40..=0x7e => {
                    self.state = OscScanState::DcsPassthrough;
                    false
                }
                0x1b => {
                    self.state = OscScanState::Escape;
                    false
                }
                0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    false
                }
                _ => false,
            },
            OscScanState::DcsPassthrough => match byte {
                0x9c => {
                    self.state = OscScanState::Ground;
                    false
                }
                0x1b => {
                    self.state = OscScanState::Escape;
                    false
                }
                0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    false
                }
                _ => false,
            },
            OscScanState::SosPmApcString => match byte {
                0x1b => {
                    self.state = OscScanState::Escape;
                    false
                }
                0x18 | 0x1a => {
                    self.state = OscScanState::Ground;
                    false
                }
                _ => false,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnqueueError {
    Full,
    Closed,
}

struct WriteQueueState {
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    closed: bool,
}

/// Bounded byte queue feeding the dedicated PTY writer thread. Enqueueing is
/// non-blocking so a child that stops reading stdin cannot stall the UI or the
/// PTY reader thread.
struct PtyWriteQueue {
    state: Mutex<WriteQueueState>,
    ready: Condvar,
    max_chunks: usize,
    max_bytes: usize,
}

impl PtyWriteQueue {
    fn new(max_chunks: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(WriteQueueState {
                chunks: VecDeque::new(),
                queued_bytes: 0,
                closed: false,
            }),
            ready: Condvar::new(),
            max_chunks,
            max_bytes,
        }
    }

    fn enqueue(&self, bytes: Vec<u8>) -> Result<(), EnqueueError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = lock_unpoisoned(&self.state);
        if state.closed {
            return Err(EnqueueError::Closed);
        }
        if state.chunks.len() >= self.max_chunks
            || state.queued_bytes.saturating_add(bytes.len()) > self.max_bytes
        {
            return Err(EnqueueError::Full);
        }
        state.queued_bytes += bytes.len();
        state.chunks.push_back(bytes);
        self.ready.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<Vec<u8>> {
        let mut state = lock_unpoisoned(&self.state);
        loop {
            if state.closed {
                return None;
            }
            if let Some(chunk) = state.chunks.pop_front() {
                state.queued_bytes -= chunk.len();
                return Some(chunk);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    #[cfg(test)]
    fn try_pop(&self) -> Option<Vec<u8>> {
        let mut state = lock_unpoisoned(&self.state);
        if state.closed {
            return None;
        }
        let chunk = state.chunks.pop_front()?;
        state.queued_bytes -= chunk.len();
        Some(chunk)
    }

    fn close(&self) {
        let mut state = lock_unpoisoned(&self.state);
        state.closed = true;
        state.chunks.clear();
        state.queued_bytes = 0;
        self.ready.notify_all();
    }
}

fn writer_loop(queue: Arc<PtyWriteQueue>, mut writer: Box<dyn Write + Send>) {
    while let Some(chunk) = queue.pop() {
        if writer
            .write_all(&chunk)
            .and_then(|()| writer.flush())
            .is_err()
        {
            queue.close();
            return;
        }
    }
}

fn shutdown_writer(queue: &PtyWriteQueue, handle: Option<JoinHandle<()>>, timeout: Duration) {
    queue.close();
    let Some(handle) = handle else {
        return;
    };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
    // Otherwise drop the handle and detach: the writer is stuck in the OS
    // write, and joining forever would block the UI thread.
}

#[derive(Clone)]
struct TerminalListener {
    id: SessionId,
    events: UnboundedSender<TerminalEvent>,
    writer: Arc<PtyWriteQueue>,
    palette: Arc<Mutex<TermPalette>>,
    clipboard: Arc<Mutex<String>>,
    pending: Arc<AtomicBool>,
    size: Arc<AtomicU32>,
    cell_size: Arc<AtomicU32>,
    title: Arc<Mutex<Option<String>>>,
    activity: Arc<Mutex<ActivityTracker>>,
    deferred: Arc<Mutex<Vec<DeferredResponse>>>,
}

impl TerminalListener {
    fn record_output(&self) {
        lock_unpoisoned(&self.activity).record_output(Instant::now());
    }

    fn record_attention(&self) {
        lock_unpoisoned(&self.activity).record_attention();
    }

    fn notify_activity(&self) {
        // Coalesce bursts of PTY reads into one app wakeup. The app clears the
        // flag when it handles the event.
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.events.send(TerminalEvent::Output { id: self.id });
        }
    }

    /// Enqueue a parser response. Never blocks; drops the response when the
    /// write queue is full because responses can be regenerated by the child.
    fn write_pty(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let _ = self.writer.enqueue(text.as_bytes().to_vec());
    }

    fn defer_text(&self, text: String) {
        if !text.is_empty() {
            lock_unpoisoned(&self.deferred).push(DeferredResponse::Text(text));
        }
    }

    fn defer_size_queries(&self, count: usize, cols: u16, rows: u16) {
        if count == 0 {
            return;
        }
        let response = format!("\x1b[9;{};{}t", rows.max(1), cols.max(2));
        let mut deferred = lock_unpoisoned(&self.deferred);
        for _ in 0..count {
            deferred.push(DeferredResponse::Text(response.clone()));
        }
    }

    /// Flush parser responses after the terminal state lock has been released.
    fn flush_deferred(&self, shared: &SharedSession) {
        let responses = {
            let mut deferred = lock_unpoisoned(&self.deferred);
            if deferred.is_empty() {
                return;
            }
            std::mem::take(&mut *deferred)
        };
        let needs_colors = responses
            .iter()
            .any(|response| matches!(response, DeferredResponse::Color { .. }));
        let colors = needs_colors.then(|| *lock_unpoisoned(&shared.state).term.colors());
        let palette = lock_unpoisoned(&self.palette).clone();
        let mut output = String::new();
        for response in responses {
            match response {
                DeferredResponse::Text(text) => output.push_str(&text),
                DeferredResponse::Color { index, formatter } => {
                    let colors = colors.as_ref().expect("color response requires colors");
                    let rgb: Rgb = color_for_index(index, &palette, colors).into();
                    output.push_str(&formatter(rgb));
                }
            }
        }
        self.write_pty(&output);
    }

    fn current_size(&self) -> (u16, u16) {
        let (rows, cols) = unpack_size(self.size.load(Ordering::Acquire));
        (cols, rows)
    }

    fn current_cell_size(&self) -> (u16, u16) {
        unpack_cell_size(self.cell_size.load(Ordering::Acquire))
    }
}

impl EventListener for TerminalListener {
    fn send_event(&self, event: AlacrittyEvent) {
        match event {
            AlacrittyEvent::Wakeup => self.notify_activity(),
            AlacrittyEvent::Bell => {
                self.record_attention();
                let _ = self.events.send(TerminalEvent::Bell { id: self.id });
            }
            AlacrittyEvent::Title(title) => {
                *lock_unpoisoned(&self.title) = Some(title.clone());
                let _ = self.events.send(TerminalEvent::Title {
                    id: self.id,
                    title: Some(title),
                });
            }
            AlacrittyEvent::ResetTitle => {
                *lock_unpoisoned(&self.title) = None;
                let _ = self.events.send(TerminalEvent::Title {
                    id: self.id,
                    title: None,
                });
            }
            AlacrittyEvent::ColorRequest(index, formatter) => {
                lock_unpoisoned(&self.deferred).push(DeferredResponse::Color { index, formatter });
            }
            AlacrittyEvent::ClipboardStore(_kind, text) => {
                *lock_unpoisoned(&self.clipboard) = text.clone();
                let _ = self
                    .events
                    .send(TerminalEvent::ClipboardStore { id: self.id, text });
            }
            AlacrittyEvent::ClipboardLoad(_kind, formatter) => {
                let text = lock_unpoisoned(&self.clipboard).clone();
                self.defer_text(formatter(&text));
            }
            AlacrittyEvent::TextAreaSizeRequest(formatter) => {
                let (cols, rows) = self.current_size();
                let (cell_width, cell_height) = self.current_cell_size();
                let window = WindowSize {
                    num_lines: rows.max(1),
                    num_cols: cols.max(2),
                    cell_width,
                    cell_height,
                };
                self.defer_text(formatter(window));
            }
            AlacrittyEvent::PtyWrite(text) => self.defer_text(text),
            AlacrittyEvent::MouseCursorDirty
            | AlacrittyEvent::CursorBlinkingChange
            | AlacrittyEvent::Exit
            | AlacrittyEvent::ChildExit(_) => {}
        }
    }
}

struct SessionState {
    parser: Processor,
    term: Term<TerminalListener>,
    cols: u16,
    rows: u16,
    exited: Option<ExitInfo>,
    snapshot: Option<Arc<TerminalSnapshot>>,
    metadata: TerminalMetadata,
}

struct SharedSession {
    state: Mutex<SessionState>,
    pending: Arc<AtomicBool>,
    size: Arc<AtomicU32>,
    cell_size: Arc<AtomicU32>,
    title: Arc<Mutex<Option<String>>>,
    clipboard: Arc<Mutex<String>>,
}

impl SharedSession {
    fn set_cell_size(&self, cell_width: u16, cell_height: u16) -> Result<(), TermError> {
        validate_cell_size(cell_width, cell_height)?;
        self.cell_size
            .store(pack_cell_size(cell_width, cell_height), Ordering::Release);
        Ok(())
    }

    /// Extract grid rows under the state lock, then run text matching and
    /// result construction after releasing it so PTY readers are not blocked.
    fn search_scrollback(
        &self,
        query: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Vec<TerminalSearchMatch> {
        let extracted = {
            let state = lock_unpoisoned(&self.state);
            extract_grid(state.term.grid())
        };
        search_extracted(&extracted, query, case_sensitive, limit)
    }
}

/// Advance the VT parser over one chunk, splitting at OSC boundaries so each
/// color query is flushed before any later color update in the same chunk.
fn advance_chunk(
    shared: &SharedSession,
    listener: &TerminalListener,
    osc_scanner: &mut OscSegmentScanner,
    bytes: &[u8],
    segment_ends: &mut Vec<usize>,
) -> (u16, u16) {
    osc_scanner.segment_ends(bytes, segment_ends);
    let mut start = 0;
    let mut size = listener.current_size();
    for &end in segment_ends.iter() {
        let segment = &bytes[start..end];
        start = end;
        let (cols, rows) = {
            let mut state = lock_unpoisoned(&shared.state);
            let SessionState {
                parser,
                term,
                snapshot,
                ..
            } = &mut *state;
            parser.advance(term, segment);
            *snapshot = None;
            (state.cols, state.rows)
        };
        size = (cols, rows);
        listener.flush_deferred(shared);
    }
    size
}

/// Resize the VT grid and its atomic size mirror while holding the state lock,
/// so CSI 18/19 handlers never observe a grid/atomic split.
fn apply_resize(shared: &SharedSession, cols: u16, rows: u16) {
    let mut state = lock_unpoisoned(&shared.state);
    let dimensions = DimensionsForTerm {
        cols: cols as usize,
        rows: rows as usize,
    };
    state.term.resize(dimensions);
    state.cols = cols;
    state.rows = rows;
    state.snapshot = None;
    shared.size.store(pack_size(rows, cols), Ordering::Release);
}

/// A live process attached to a pseudo terminal and parsed into a grid.
pub struct TerminalSession {
    id: SessionId,
    name: String,
    icon: String,
    palette: Arc<Mutex<TermPalette>>,
    shared: Arc<SharedSession>,
    writer: Arc<PtyWriteQueue>,
    writer_thread: Option<JoinHandle<()>>,
    activity: Arc<Mutex<ActivityTracker>>,
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    process_tree: Option<ProcessTreeGuard>,
    reader_thread: Option<JoinHandle<()>>,
    waiter_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for TerminalSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalSession")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("exited", &self.is_exited())
            .finish()
    }
}

impl TerminalSession {
    pub(crate) fn spawn(
        id: SessionId,
        options: SpawnOptions,
        events: UnboundedSender<TerminalEvent>,
    ) -> Result<Self, TermError> {
        validate_dimensions(options.cols, options.rows)?;
        validate_cell_size(options.cell_width, options.cell_height)?;
        let cols = options.cols;
        let rows = options.rows;
        let cell_width = options.cell_width;
        let cell_height = options.cell_height;
        if !options.cwd.is_dir() {
            return Err(TermError::InvalidWorkingDirectory(options.cwd));
        }

        let (pixel_width, pixel_height) = pixel_size(cols, rows, cell_width, cell_height);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(|error| TermError::OpenPty(error.to_string()))?;
        let master = pair.master;
        let slave = pair.slave;

        let program_display = options.command.program.display().to_string();
        let mut command = CommandBuilder::new(&options.command.program);
        command.args(&options.command.args);
        command.cwd(&options.cwd);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "Kurode");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        #[cfg(windows)]
        {
            // Placeholders used by `command::cmd_wrap_arg` to hand cmd.exe a
            // safely quoted command line through portable-pty's MSVC quoting.
            command.env(crate::command::CMD_ENV_SPACE, " ");
            command.env(crate::command::CMD_ENV_TAB, "\t");
            command.env(crate::command::CMD_ENV_LF, "\n");
            command.env(crate::command::CMD_ENV_CR, "\r");
            command.env(crate::command::CMD_ENV_QUOTE, "\"");
            command.env(crate::command::CMD_ENV_PERCENT, "%");
        }

        let mut process_tree = ProcessTreeGuard::prepare().map_err(TermError::ProcessTree)?;
        let mut child = slave
            .spawn_command(command)
            .map_err(|error| TermError::Spawn {
                program: program_display,
                message: error.to_string(),
            })?;
        if let Err(message) = process_tree.assign(child.as_ref()) {
            let _ = child.kill();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                }
            }
            return Err(TermError::ProcessTree(message));
        }
        // The slave side must be closed in the parent so EOF is observed when
        // the child exits.
        drop(slave);

        let writer_handle = master
            .take_writer()
            .map_err(|error| TermError::OpenPty(error.to_string()))?;
        let mut reader_handle = master
            .try_clone_reader()
            .map_err(|error| TermError::OpenPty(error.to_string()))?;
        let writer = Arc::new(PtyWriteQueue::new(
            PTY_WRITE_QUEUE_CAPACITY,
            PTY_WRITE_QUEUE_MAX_BYTES,
        ));
        let writer_queue = writer.clone();
        let writer_thread = match thread::Builder::new()
            .name(format!("kurode-pty-write-{id}"))
            .spawn(move || writer_loop(writer_queue, writer_handle))
        {
            Ok(handle) => handle,
            Err(error) => {
                let _ = child.kill();
                return Err(TermError::Io(format!(
                    "failed to start PTY writer: {error}"
                )));
            }
        };
        let killer = child.clone_killer();

        let pending = Arc::new(AtomicBool::new(false));
        let size = Arc::new(AtomicU32::new(pack_size(rows, cols)));
        let cell_size = Arc::new(AtomicU32::new(pack_cell_size(cell_width, cell_height)));
        let title = Arc::new(Mutex::new(None));
        let clipboard = Arc::new(Mutex::new(String::new()));
        let palette = Arc::new(Mutex::new(options.palette.clone()));
        let activity = Arc::new(Mutex::new(ActivityTracker::default()));
        let deferred = Arc::new(Mutex::new(Vec::new()));

        let listener = TerminalListener {
            id,
            events: events.clone(),
            writer: writer.clone(),
            palette: palette.clone(),
            clipboard: clipboard.clone(),
            pending: pending.clone(),
            size: size.clone(),
            cell_size: cell_size.clone(),
            title: title.clone(),
            activity: activity.clone(),
            deferred,
        };

        let term_config = TermConfig {
            scrolling_history: options.scrollback,
            // Allow child TUIs to enable progressive keyboard enhancement
            // (CSI > flags u); otherwise Shift+Enter cannot be disambiguated.
            kitty_keyboard: true,
            // OSC 52 copy requests are surfaced as ClipboardStore events; child
            // processes cannot read the host clipboard back through the PTY.
            osc52: Osc52::OnlyCopy,
            ..TermConfig::default()
        };
        let dimensions = DimensionsForTerm {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(term_config, &dimensions, listener.clone());
        let shared = Arc::new(SharedSession {
            state: Mutex::new(SessionState {
                parser: Processor::new(),
                term,
                cols,
                rows,
                exited: None,
                snapshot: None,
                metadata: TerminalMetadata::default(),
            }),
            pending,
            size,
            cell_size,
            title,
            clipboard,
        });

        let reader_shared = shared.clone();
        let reader_listener = listener.clone();
        let reader_thread = thread::Builder::new()
            .name(format!("kurode-pty-read-{id}"))
            .spawn(move || {
                let mut buffer = [0_u8; 16 * 1024];
                let mut scanner = OscNotificationScanner::new();
                let mut meta_scanner = OscMetadataScanner::new();
                let mut size_query_scanner = CsiSizeQueryScanner::new();
                let mut osc_scanner = OscSegmentScanner::default();
                let mut segment_ends = Vec::new();
                loop {
                    match reader_handle.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            let chunk = &buffer[..read];
                            reader_listener.record_output();
                            if scanner.feed_and_take(chunk) {
                                reader_listener.record_attention();
                                let _ = reader_listener.events.send(TerminalEvent::Notification {
                                    id: reader_listener.id,
                                });
                            }
                            if meta_scanner.feed(chunk) {
                                let mut state = lock_unpoisoned(&reader_shared.state);
                                if state.metadata != *meta_scanner.metadata() {
                                    state.metadata = meta_scanner.metadata().clone();
                                    state.snapshot = None;
                                }
                            }
                            let size_queries = size_query_scanner.feed(chunk);
                            let (cols, rows) = advance_chunk(
                                &reader_shared,
                                &reader_listener,
                                &mut osc_scanner,
                                chunk,
                                &mut segment_ends,
                            );
                            reader_listener.defer_size_queries(size_queries, cols, rows);
                            reader_listener.flush_deferred(&reader_shared);
                            reader_listener.notify_activity();
                        }
                        Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                reader_listener.notify_activity();
            })
            .map_err(|error| TermError::Io(format!("failed to start PTY reader: {error}")))?;

        let waiter_shared = shared.clone();
        let waiter_events = events.clone();
        let waiter_thread = thread::Builder::new()
            .name(format!("kurode-pty-wait-{id}"))
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code());
                {
                    let mut state = lock_unpoisoned(&waiter_shared.state);
                    state.exited = Some(ExitInfo { code });
                    state.snapshot = None;
                }
                let _ = waiter_events.send(TerminalEvent::Exited { id, code });
            })
            .map_err(|error| TermError::Io(format!("failed to start PTY waiter: {error}")))?;

        Ok(Self {
            id,
            name: options.name,
            icon: options.icon,
            palette,
            shared,
            writer,
            writer_thread: Some(writer_thread),
            activity,
            master: Some(master),
            killer,
            process_tree: Some(process_tree),
            reader_thread: Some(reader_thread),
            waiter_thread: Some(waiter_thread),
        })
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn icon(&self) -> &str {
        &self.icon
    }

    pub fn current_size(&self) -> (u16, u16) {
        let state = lock_unpoisoned(&self.shared.state);
        (state.cols, state.rows)
    }

    pub fn cell_size(&self) -> (u16, u16) {
        unpack_cell_size(self.shared.cell_size.load(Ordering::Acquire))
    }

    /// Update the cell pixel size used for `CSI 14 t` / text-area pixel queries
    /// and PTY pixel dimensions.
    pub fn set_cell_size(&self, cell_width: u16, cell_height: u16) -> Result<(), TermError> {
        validate_cell_size(cell_width, cell_height)?;
        if let Some(master) = self.master.as_ref() {
            let (cols, rows) = self.current_size();
            let (pixel_width, pixel_height) = pixel_size(cols, rows, cell_width, cell_height);
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width,
                    pixel_height,
                })
                .map_err(|error| TermError::Io(error.to_string()))?;
        }
        self.shared.set_cell_size(cell_width, cell_height)
    }

    pub fn is_exited(&self) -> bool {
        lock_unpoisoned(&self.shared.state).exited.is_some()
    }

    pub fn activity_state(&self, now: Instant) -> ActivityState {
        if self.is_exited() {
            return ActivityState::Ready;
        }
        lock_unpoisoned(&self.activity).state(now)
    }

    pub fn activity_deadline(&self, now: Instant) -> Option<Instant> {
        if self.is_exited() {
            return None;
        }
        lock_unpoisoned(&self.activity).deadline(now)
    }

    pub fn clear_attention(&self) {
        lock_unpoisoned(&self.activity).clear_attention();
    }

    pub fn title(&self) -> Option<String> {
        lock_unpoisoned(&self.shared.title).clone()
    }

    pub fn clipboard_text(&self) -> String {
        lock_unpoisoned(&self.shared.clipboard).clone()
    }

    pub fn set_clipboard_text(&self, text: &str) {
        *lock_unpoisoned(&self.shared.clipboard) = text.to_owned();
    }

    /// Send raw bytes to the child process.
    pub fn write(&self, bytes: &[u8]) -> Result<(), TermError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.writer
            .enqueue(bytes.to_vec())
            .map_err(|error| match error {
                EnqueueError::Full => TermError::Io("PTY write queue is full".to_owned()),
                EnqueueError::Closed => TermError::Io("PTY writer is closed".to_owned()),
            })
    }

    /// Paste text respecting whether the child enabled bracketed paste.
    pub fn paste(&self, text: &str) -> Result<(), TermError> {
        let bracketed = self.modes().bracketed_paste;
        self.write(&format_paste(text, bracketed))
    }

    /// Update the palette used for rendering and `OSC 10/11/12` queries.
    pub fn set_palette(&self, palette: TermPalette) {
        let mut state = lock_unpoisoned(&self.shared.state);
        state.snapshot = None;
        *lock_unpoisoned(&self.palette) = palette;
    }

    /// Scroll the viewport by `lines` (positive scrolls up toward history).
    pub fn scroll(&self, lines: i32) {
        if lines == 0 {
            return;
        }
        let mut state = lock_unpoisoned(&self.shared.state);
        state.term.scroll_display(Scroll::Delta(lines));
        state.snapshot = None;
    }

    /// Scroll back to the live bottom of the terminal viewport.
    pub fn scroll_to_bottom(&self) {
        let mut state = lock_unpoisoned(&self.shared.state);
        state.term.scroll_display(Scroll::Bottom);
        state.snapshot = None;
    }

    /// Resize both the kernel/ConPTY and the VT grid.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TermError> {
        validate_dimensions(cols, rows)?;
        {
            let state = lock_unpoisoned(&self.shared.state);
            if state.cols == cols && state.rows == rows {
                return Ok(());
            }
        }
        let master = self
            .master
            .as_ref()
            .ok_or_else(|| TermError::Io("PTY master is already closed".to_owned()))?;
        let (cell_width, cell_height) = self.cell_size();
        let (pixel_width, pixel_height) = pixel_size(cols, rows, cell_width, cell_height);
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(|error| TermError::Io(error.to_string()))?;
        apply_resize(&self.shared, cols, rows);
        Ok(())
    }

    pub fn snapshot(&self) -> Arc<TerminalSnapshot> {
        let mut state = lock_unpoisoned(&self.shared.state);
        if let Some(snapshot) = state.snapshot.as_ref() {
            return snapshot.clone();
        }
        let title = lock_unpoisoned(&self.shared.title).clone();
        let palette = lock_unpoisoned(&self.palette).clone();
        let snapshot = Arc::new(build_snapshot(
            &state.term,
            SnapshotMeta {
                cols: state.cols,
                rows: state.rows,
                palette: &palette,
                title,
                exit: state.exited,
                progress: state.metadata.progress,
                shell: state.metadata.shell.clone(),
            },
        ));
        state.snapshot = Some(snapshot.clone());
        snapshot
    }

    /// Search the retained scrollback and viewport for `query`. `line` in the
    /// results counts from the topmost retained row (0 = oldest scrollback).
    pub fn search_scrollback(
        &self,
        query: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Vec<TerminalSearchMatch> {
        self.shared.search_scrollback(query, case_sensitive, limit)
    }

    pub fn modes(&self) -> TerminalModes {
        let state = lock_unpoisoned(&self.shared.state);
        map_modes(*state.term.mode())
    }

    pub(crate) fn acknowledge_output(&self) {
        self.shared.pending.store(false, Ordering::Release);
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        #[cfg(unix)]
        let foreground_group = self
            .master
            .as_ref()
            .and_then(|master| master.process_group_leader());
        let _ = self.killer.kill();
        #[cfg(unix)]
        if let (Some(pgid), Some(guard)) = (foreground_group, self.process_tree.as_mut()) {
            guard.include_process_group(pgid);
        }
        // Closing the Job Object terminates all descendants on Windows; on Unix
        // the process-tree guard sends SIGTERM and escalates to SIGKILL.
        drop(self.process_tree.take());
        // Closing the master lets blocked reader threads observe EOF.
        drop(self.master.take());
        if let Some(waiter) = self.waiter_thread.take() {
            let _ = waiter.join();
        }
        shutdown_writer(
            &self.writer,
            self.writer_thread.take(),
            PTY_WRITER_SHUTDOWN_TIMEOUT,
        );
        // Reader threads exit after EOF; drop their handle without blocking the
        // UI thread if a descendant still holds a pipe briefly.
        self.reader_thread.take();
    }
}

/// Format clipboard text for PTY input, wrapping in bracketed-paste markers
/// only when the child application has enabled mode `?2004`.
pub fn format_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        bracketed_paste(text)
    } else {
        sanitize_paste_text(text, '\r').into_bytes()
    }
}

/// Wrap clipboard text in bracketed-paste markers.
pub fn bracketed_paste(text: &str) -> Vec<u8> {
    let sanitized = sanitize_paste_text(text, '\n');
    let mut output = Vec::with_capacity(sanitized.len() + 12);
    output.extend_from_slice(b"\x1b[200~");
    output.extend_from_slice(sanitized.as_bytes());
    output.extend_from_slice(b"\x1b[201~");
    output
}

/// Normalize line endings and strip escape/C0/C1 control characters so pasted
/// text cannot terminate bracketed-paste framing or inject terminal key
/// sequences into the child process.
fn sanitize_paste_text(text: &str, newline: char) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut output = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\n' => output.push(newline),
            '\t' => output.push('\t'),
            '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' => {}
            _ => output.push(ch),
        }
    }
    output
}

fn pack_size(rows: u16, cols: u16) -> u32 {
    ((rows as u32) << 16) | cols as u32
}

/// Unpack `(rows, cols)` previously stored by [`pack_size`].
fn unpack_size(packed: u32) -> (u16, u16) {
    ((packed >> 16) as u16, packed as u16)
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;

    use super::*;

    #[test]
    fn bracketed_paste_wraps_and_normalizes_newlines() {
        let payload = bracketed_paste("line1\r\nline2\rline3\n");
        assert_eq!(payload, b"\x1b[200~line1\nline2\nline3\n\x1b[201~");
        assert_eq!(
            format_paste("line1\r\nline2\nline3", true),
            b"\x1b[200~line1\nline2\nline3\x1b[201~"
        );
        assert_eq!(
            format_paste("line1\r\nline2\nline3", false),
            b"line1\rline2\rline3"
        );
    }

    #[test]
    fn paste_strips_escape_and_control_sequences_from_untrusted_payloads() {
        let malicious =
            "safe\x1b[201~inject\x1b]52;c;ZGF0YQ==\x07\x03\x08\x7f\u{009b}\tline\r\n中文🚀";
        let bracketed = bracketed_paste(malicious);
        assert!(bracketed.starts_with(b"\x1b[200~"));
        assert!(bracketed.ends_with(b"\x1b[201~"));
        let payload = &bracketed[6..bracketed.len() - 6];
        assert!(!payload.contains(&0x1b));
        assert!(
            payload
                .iter()
                .all(|&byte| byte == b'\t' || byte == b'\n' || byte >= 0x20)
        );
        assert_eq!(
            payload,
            "safe[201~inject]52;c;ZGF0YQ==\tline\n中文🚀".as_bytes()
        );
        assert_eq!(
            bracketed.iter().filter(|&&byte| byte == 0x1b).count(),
            2,
            "only bracketed-paste framing may contain ESC"
        );
        assert_eq!(format_paste(malicious, true), bracketed);

        let plain = format_paste(malicious, false);
        assert!(!plain.contains(&0x1b));
        assert_eq!(
            plain,
            "safe[201~inject]52;c;ZGF0YQ==\tline\r中文🚀".as_bytes()
        );
    }

    #[derive(Clone, Default)]
    struct RecordingWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
    }

    impl RecordingWriter {
        fn append(&self, buf: &[u8]) {
            lock_unpoisoned(&self.bytes).extend_from_slice(buf);
        }

        fn take(&self) -> String {
            let mut bytes = lock_unpoisoned(&self.bytes);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            bytes.clear();
            text
        }
    }

    struct ListenerHarness {
        shared: Arc<SharedSession>,
        listener: TerminalListener,
        palette: Arc<Mutex<TermPalette>>,
        writer: RecordingWriter,
        events: mpsc::UnboundedReceiver<TerminalEvent>,
        clipboard: Arc<Mutex<String>>,
        size_scanner: CsiSizeQueryScanner,
        osc_scanner: OscSegmentScanner,
        segment_ends: Vec<usize>,
    }

    fn listener_harness(cols: u16, rows: u16, osc52: Osc52) -> ListenerHarness {
        listener_harness_with_cell(cols, rows, 8, 16, osc52)
    }

    fn listener_harness_with_cell(
        cols: u16,
        rows: u16,
        cell_width: u16,
        cell_height: u16,
        osc52: Osc52,
    ) -> ListenerHarness {
        let writer = RecordingWriter::default();
        let queue = Arc::new(PtyWriteQueue::new(64, 64 * 1024));
        let palette = Arc::new(Mutex::new(TermPalette::default()));
        let clipboard = Arc::new(Mutex::new(String::new()));
        let pending = Arc::new(AtomicBool::new(false));
        let size = Arc::new(AtomicU32::new(pack_size(rows, cols)));
        let cell_size = Arc::new(AtomicU32::new(pack_cell_size(cell_width, cell_height)));
        let title = Arc::new(Mutex::new(None));
        let activity = Arc::new(Mutex::new(ActivityTracker::default()));
        let deferred = Arc::new(Mutex::new(Vec::new()));
        let (events, rx) = mpsc::unbounded_channel();
        let listener = TerminalListener {
            id: 1,
            events,
            writer: queue,
            palette: palette.clone(),
            clipboard: clipboard.clone(),
            pending: pending.clone(),
            size: size.clone(),
            cell_size: cell_size.clone(),
            title: title.clone(),
            activity: activity.clone(),
            deferred,
        };
        let config = TermConfig {
            scrolling_history: 100,
            kitty_keyboard: true,
            osc52,
            ..TermConfig::default()
        };
        let dimensions = DimensionsForTerm {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(config, &dimensions, listener.clone());
        let shared = Arc::new(SharedSession {
            state: Mutex::new(SessionState {
                parser: Processor::new(),
                term,
                cols,
                rows,
                exited: None,
                snapshot: None,
                metadata: TerminalMetadata::default(),
            }),
            pending,
            size,
            cell_size,
            title,
            clipboard: clipboard.clone(),
        });
        ListenerHarness {
            shared,
            listener,
            palette,
            writer,
            events: rx,
            clipboard,
            size_scanner: CsiSizeQueryScanner::new(),
            osc_scanner: OscSegmentScanner::default(),
            segment_ends: Vec::new(),
        }
    }

    impl ListenerHarness {
        fn drain_writer(&self) {
            while let Some(chunk) = self.listener.writer.try_pop() {
                self.writer.append(&chunk);
            }
        }

        fn feed(&mut self, bytes: &[u8]) {
            let size_queries = self.size_scanner.feed(bytes);
            let (cols, rows) = advance_chunk(
                &self.shared,
                &self.listener,
                &mut self.osc_scanner,
                bytes,
                &mut self.segment_ends,
            );
            self.listener.defer_size_queries(size_queries, cols, rows);
            self.listener.flush_deferred(&self.shared);
            self.drain_writer();
        }

        fn resize(&mut self, cols: u16, rows: u16) {
            apply_resize(&self.shared, cols, rows);
        }

        fn set_cell_size(&self, cell_width: u16, cell_height: u16) -> Result<(), TermError> {
            self.shared.set_cell_size(cell_width, cell_height)
        }

        fn cell_size(&self) -> (u16, u16) {
            self.listener.current_cell_size()
        }
    }

    #[test]
    fn shared_session_search_scrollback_matches_outside_lock() {
        let mut harness = listener_harness(24, 2, Osc52::OnlyCopy);
        harness.feed(b"first Alpha line\r\nsecond line\r\nthird alpha here\r\nfourth ALPHA\r\n");
        let insensitive = harness.shared.search_scrollback("alpha", false, 100);
        assert_eq!(insensitive.len(), 3, "{insensitive:?}");
        assert_eq!((insensitive[0].start_col, insensitive[0].end_col), (6, 11));
        assert_eq!(insensitive[0].preview, "first Alpha line");
        assert!(insensitive[1].preview.contains("third alpha"));
        assert!(insensitive[2].preview.contains("ALPHA"));
        let sensitive = harness.shared.search_scrollback("Alpha", true, 100);
        assert_eq!(sensitive.len(), 1);
        assert_eq!(sensitive[0].preview, "first Alpha line");
        assert_eq!(harness.shared.search_scrollback("alpha", false, 2).len(), 2);
        // The state lock is free again after searching.
        let state = lock_unpoisoned(&harness.shared.state);
        assert_eq!(state.cols, 24);
    }

    #[test]
    fn text_area_size_and_csi_size_queries_report_rows_then_cols() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        assert_eq!(harness.listener.current_size(), (80, 24));
        harness.feed(b"\x1b[14t");
        assert_eq!(harness.writer.take(), "\x1b[4;384;640t");
        harness.feed(b"\x1b[18t");
        assert_eq!(harness.writer.take(), "\x1b[8;24;80t");
        harness.feed(b"\x1b[19t");
        assert_eq!(harness.writer.take(), "\x1b[9;24;80t");
        harness.feed(b"\x1b[1");
        harness.feed(b"9t");
        assert_eq!(harness.writer.take(), "\x1b[9;24;80t");
    }

    #[test]
    fn text_area_size_query_uses_configured_cell_size_and_updates() {
        let mut harness = listener_harness_with_cell(80, 24, 10, 20, Osc52::OnlyCopy);
        harness.feed(b"\x1b[14t");
        assert_eq!(harness.writer.take(), "\x1b[4;480;800t");
        harness.set_cell_size(12, 24).unwrap();
        harness.feed(b"\x1b[14t");
        assert_eq!(harness.writer.take(), "\x1b[4;576;960t");
        assert_eq!(harness.cell_size(), (12, 24));
        assert!(matches!(
            harness.set_cell_size(0, 24),
            Err(TermError::InvalidCellSize {
                cell_width: 0,
                cell_height: 24
            })
        ));
        assert!(matches!(
            harness.set_cell_size(12, 0),
            Err(TermError::InvalidCellSize {
                cell_width: 12,
                cell_height: 0
            })
        ));
        assert!(matches!(
            harness.set_cell_size(65, 24),
            Err(TermError::InvalidCellSize {
                cell_width: 65,
                cell_height: 24
            })
        ));
        harness.set_cell_size(64, 64).unwrap();
        assert_eq!(harness.cell_size(), (64, 64));
    }

    #[test]
    fn multiple_csi_19_queries_in_one_chunk_each_get_a_reply_in_order() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.feed(b"\x1b[19t\x1b[18t\x1b[19t\x1b[19t");
        let output = harness.writer.take();
        assert_eq!(output.matches("\x1b[9;24;80t").count(), 3, "{output:?}");
        // CSI 18 is answered by alacritty before the deferred CSI 19 replies.
        let text_area = output.find("\x1b[8;24;80t").expect("CSI 18 reply");
        let first_size = output.find("\x1b[9;24;80t").expect("CSI 19 reply");
        assert!(text_area < first_size, "{output:?}");
        assert_eq!(output.matches("\x1b[9;24;80t").count(), 3);
    }

    #[test]
    fn size_query_replies_follow_resized_dimensions_and_atomic_size() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.resize(100, 30);
        assert_eq!(harness.listener.current_size(), (100, 30));
        assert_eq!(
            unpack_size(harness.shared.size.load(Ordering::Acquire)),
            (30, 100)
        );
        {
            let state = lock_unpoisoned(&harness.shared.state);
            assert_eq!((state.cols, state.rows), (100, 30));
        }
        harness.feed(b"\x1b[19t\x1b[19t");
        assert_eq!(harness.writer.take(), "\x1b[9;30;100t\x1b[9;30;100t");
        harness.feed(b"\x1b[18t");
        assert_eq!(harness.writer.take(), "\x1b[8;30;100t");
    }

    #[test]
    fn concurrent_resize_keeps_state_and_atomic_size_consistent() {
        let harness = listener_harness(80, 24, Osc52::OnlyCopy);
        let shared = harness.shared.clone();
        let writer = std::thread::spawn(move || {
            for step in 0..500_u16 {
                let cols = 2 + (step % 200);
                let rows = 1 + (step % 100);
                apply_resize(&shared, cols, rows);
            }
        });
        for _ in 0..500 {
            let state = lock_unpoisoned(&harness.shared.state);
            let (rows, cols) = unpack_size(harness.shared.size.load(Ordering::Acquire));
            assert_eq!((state.cols, state.rows), (cols, rows));
        }
        writer.join().unwrap();
        let state = lock_unpoisoned(&harness.shared.state);
        let (rows, cols) = unpack_size(harness.shared.size.load(Ordering::Acquire));
        assert_eq!((state.cols, state.rows), (cols, rows));
    }

    #[test]
    fn dimension_validation_enforces_min_and_max_bounds() {
        assert!(validate_dimensions(2, 1).is_ok());
        assert!(validate_dimensions(1_000, 500).is_ok());
        for (cols, rows) in [(0, 1), (1, 1), (2, 0), (1_001, 10), (80, 501)] {
            assert!(
                matches!(
                    validate_dimensions(cols, rows),
                    Err(TermError::InvalidDimensions { .. })
                ),
                "{cols}x{rows} should be rejected"
            );
        }
    }

    #[test]
    fn spawn_and_resize_reject_dimensions_above_shared_limits() {
        let temp = tempfile::tempdir().unwrap();
        let command = ResolvedCommand {
            program: PathBuf::from("anything"),
            args: Vec::new(),
        };
        let base = SpawnOptions {
            name: "bad".to_owned(),
            icon: "".to_owned(),
            command,
            cwd: temp.path().to_path_buf(),
            cols: 1_001,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
            scrollback: 100,
            palette: TermPalette::default(),
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(matches!(
            TerminalSession::spawn(1, base.clone(), tx.clone()),
            Err(TermError::InvalidDimensions {
                cols: 1_001,
                rows: 10
            })
        ));
        let mut tall = base;
        tall.cols = 80;
        tall.rows = 501;
        assert!(matches!(
            TerminalSession::spawn(2, tall, tx.clone()),
            Err(TermError::InvalidDimensions {
                cols: 80,
                rows: 501
            })
        ));
        let mut bad_cell = SpawnOptions {
            name: "bad cell".to_owned(),
            icon: "".to_owned(),
            command: ResolvedCommand {
                program: PathBuf::from("anything"),
                args: Vec::new(),
            },
            cwd: temp.path().to_path_buf(),
            cols: 80,
            rows: 24,
            cell_width: 0,
            cell_height: 16,
            scrollback: 100,
            palette: TermPalette::default(),
        };
        assert!(matches!(
            TerminalSession::spawn(3, bad_cell.clone(), tx.clone()),
            Err(TermError::InvalidCellSize {
                cell_width: 0,
                cell_height: 16
            })
        ));
        bad_cell.cell_width = 8;
        bad_cell.cell_height = 65;
        assert!(matches!(
            TerminalSession::spawn(4, bad_cell, tx),
            Err(TermError::InvalidCellSize {
                cell_width: 8,
                cell_height: 65
            })
        ));
    }

    struct BlockingWriter {
        entered: Arc<AtomicBool>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Write for BlockingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.entered.store(true, Ordering::Release);
            let (lock, ready) = &*self.release;
            let mut released = lock_unpoisoned(lock);
            while !*released {
                released = ready
                    .wait(released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_queue_is_bounded_and_does_not_block_when_writer_is_stuck() {
        let queue = Arc::new(PtyWriteQueue::new(2, 8));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let writer = BlockingWriter {
            entered: entered.clone(),
            release: release.clone(),
        };
        let thread_queue = queue.clone();
        let handle = thread::spawn(move || writer_loop(thread_queue, Box::new(writer)));

        let started = Instant::now();
        queue.enqueue(b"abcd".to_vec()).unwrap();
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::Acquire) {
            assert!(Instant::now() < wait_deadline, "writer never entered write");
            thread::sleep(Duration::from_millis(5));
        }
        // The writer is now stuck in write(); the queue is empty again, so
        // fill it to its chunk/byte bounds.
        queue.enqueue(b"1234".to_vec()).unwrap();
        queue.enqueue(b"5678".to_vec()).unwrap();
        assert_eq!(queue.enqueue(b"x".to_vec()), Err(EnqueueError::Full));
        assert!(started.elapsed() < Duration::from_millis(500));

        // A larger single write over the byte budget is rejected immediately.
        let small = PtyWriteQueue::new(4, 4);
        assert_eq!(small.enqueue(b"12345".to_vec()), Err(EnqueueError::Full));
        assert!(small.enqueue(b"1234".to_vec()).is_ok());
        assert_eq!(small.enqueue(b"5".to_vec()), Err(EnqueueError::Full));
        assert_eq!(small.try_pop().as_deref(), Some(b"1234".as_slice()));
        assert_eq!(small.enqueue(b"5".to_vec()), Ok(()));
        small.close();
        assert_eq!(small.enqueue(b"6".to_vec()), Err(EnqueueError::Closed));
        assert_eq!(small.try_pop(), None);

        // Shutdown is bounded even while the writer is blocked in write().
        let shutdown_started = Instant::now();
        shutdown_writer(&queue, Some(handle), Duration::from_millis(50));
        assert!(shutdown_started.elapsed() < Duration::from_secs(1));
        let (lock, ready) = &*release;
        *lock_unpoisoned(lock) = true;
        ready.notify_all();
    }

    #[test]
    fn writer_loop_drains_enqueued_chunks_in_order() {
        struct ChunkRecorder {
            chunks: Arc<Mutex<Vec<Vec<u8>>>>,
        }
        impl Write for ChunkRecorder {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                lock_unpoisoned(&self.chunks).push(buf.to_vec());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let queue = Arc::new(PtyWriteQueue::new(4, 64));
        let chunks = Arc::new(Mutex::new(Vec::new()));
        let thread_queue = queue.clone();
        let thread_chunks = chunks.clone();
        let handle = thread::spawn(move || {
            writer_loop(
                thread_queue,
                Box::new(ChunkRecorder {
                    chunks: thread_chunks,
                }),
            )
        });
        queue.enqueue(b"one".to_vec()).unwrap();
        queue.enqueue(b"two".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if lock_unpoisoned(&chunks).len() >= 2 {
                break;
            }
            assert!(Instant::now() < deadline, "writer did not drain chunks");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            lock_unpoisoned(&chunks).as_slice(),
            [b"one".to_vec(), b"two".to_vec()]
        );
        shutdown_writer(&queue, Some(handle), Duration::from_secs(1));
    }

    #[test]
    fn color_queries_prefer_dynamic_overrides_then_configured_palette() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        lock_unpoisoned(&harness.palette).foreground =
            crate::types::RgbColor::new(0x12, 0x34, 0x56);
        harness.feed(b"\x1b]10;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]10;rgb:1212/3434/5656\x07");

        harness.feed(b"\x1b]4;1;rgb:11/22/33\x07");
        harness.feed(b"\x1b]4;1;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]4;1;rgb:1111/2222/3333\x07");

        harness.feed(b"\x1b]11;rgb:aa/bb/cc\x07\x1b]11;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]11;rgb:aaaa/bbbb/cccc\x07");

        harness.feed(b"\x1b]12;rgb:01/02/03\x07");
        harness.feed(b"\x1b]12;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]12;rgb:0101/0202/0303\x07");

        harness.feed(b"\x1b]110\x07");
        harness.feed(b"\x1b]10;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]10;rgb:1212/3434/5656\x07");
    }

    #[test]
    fn color_query_responses_use_query_time_colors_within_one_chunk() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.feed(
            b"\x1b]11;?\x07\x1b]11;rgb:aa/bb/cc\x07\x1b]11;?\x07\
              \x1b]11;rgb:01/02/03\x07\x1b]11;?\x07",
        );
        assert_eq!(
            harness.writer.take(),
            concat!(
                "\x1b]11;rgb:1a1a/1b1b/2626\x07",
                "\x1b]11;rgb:aaaa/bbbb/cccc\x07",
                "\x1b]11;rgb:0101/0202/0303\x07",
            )
        );
    }

    #[test]
    fn dynamic_color_queries_snapshot_each_step_including_cursor() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.feed(
            b"\x1b]10;?\x07\x1b]10;rgb:11/22/33\x07\x1b]10;?\x07\
              \x1b]12;?\x07\x1b]12;rgb:44/55/66\x07\x1b]12;?\x07",
        );
        assert_eq!(
            harness.writer.take(),
            concat!(
                "\x1b]10;rgb:c0c0/caca/f5f5\x07",
                "\x1b]10;rgb:1111/2222/3333\x07",
                "\x1b]12;rgb:c0c0/caca/f5f5\x07",
                "\x1b]12;rgb:4444/5555/6666\x07",
            )
        );
    }

    #[test]
    fn osc_color_resets_restore_configured_palette_at_query_time() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.feed(b"\x1b]10;rgb:11/22/33\x07\x1b]10;?\x07\x1b]110\x07\x1b]10;?\x07");
        assert_eq!(
            harness.writer.take(),
            concat!(
                "\x1b]10;rgb:1111/2222/3333\x07",
                "\x1b]10;rgb:c0c0/caca/f5f5\x07",
            )
        );
        harness.feed(b"\x1b]11;rgb:aa/bb/cc\x07\x1b]11;?\x07\x1b]111\x07\x1b]11;?\x07");
        assert_eq!(
            harness.writer.take(),
            concat!(
                "\x1b]11;rgb:aaaa/bbbb/cccc\x07",
                "\x1b]11;rgb:1a1a/1b1b/2626\x07",
            )
        );
        harness.feed(b"\x1b]12;rgb:01/02/03\x07\x1b]12;?\x07\x1b]112\x07\x1b]12;?\x07");
        assert_eq!(
            harness.writer.take(),
            concat!(
                "\x1b]12;rgb:0101/0202/0303\x07",
                "\x1b]12;rgb:c0c0/caca/f5f5\x07",
            )
        );
    }

    #[test]
    fn indexed_osc4_set_query_and_104_reset_snapshot_per_sequence() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.feed(
            b"\x1b]4;2;?\x07\x1b]4;2;rgb:10/20/30\x07\x1b]4;2;?\x07\
              \x1b]104;2\x07\x1b]4;2;?\x07",
        );
        assert_eq!(
            harness.writer.take(),
            concat!(
                "\x1b]4;2;rgb:9e9e/cece/6a6a\x07",
                "\x1b]4;2;rgb:1010/2020/3030\x07",
                "\x1b]4;2;rgb:9e9e/cece/6a6a\x07",
            )
        );
        harness.feed(b"\x1b]4;1;rgb:11/22/33\x07\x1b]104\x07\x1b]4;1;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]4;1;rgb:f7f7/7676/8e8e\x07");
    }

    #[test]
    fn color_query_split_across_chunks_keeps_colors_at_query_time() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        harness.feed(b"\x1b]11;?");
        assert_eq!(harness.writer.take(), "");
        harness.feed(b"\x07\x1b]11;rgb:aa/bb/cc\x07");
        assert_eq!(harness.writer.take(), "\x1b]11;rgb:1a1a/1b1b/2626\x07");
        harness.feed(b"\x1b]11;?\x07");
        assert_eq!(harness.writer.take(), "\x1b]11;rgb:aaaa/bbbb/cccc\x07");
    }

    #[test]
    fn osc52_copy_is_surfaced_and_reads_follow_term_policy() {
        let mut harness = listener_harness(80, 24, Osc52::OnlyCopy);
        *lock_unpoisoned(&harness.clipboard) = "secret".to_owned();
        harness.feed(b"\x1b]52;c;?\x07");
        assert_eq!(harness.writer.take(), "");
        harness.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(harness.writer.take(), "");
        assert_eq!(lock_unpoisoned(&harness.clipboard).as_str(), "hello");
        match harness.events.try_recv().expect("clipboard store event") {
            TerminalEvent::ClipboardStore { id: 1, text } => assert_eq!(text, "hello"),
            other => panic!("unexpected event: {other:?}"),
        }

        let mut copy_paste = listener_harness(80, 24, Osc52::CopyPaste);
        *lock_unpoisoned(&copy_paste.clipboard) = "hello".to_owned();
        copy_paste.feed(b"\x1b]52;c;?\x07");
        assert_eq!(copy_paste.writer.take(), "\x1b]52;c;aGVsbG8=\x07");

        let mut only_paste = listener_harness(80, 24, Osc52::OnlyPaste);
        *lock_unpoisoned(&only_paste.clipboard) = "hi".to_owned();
        only_paste.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(lock_unpoisoned(&only_paste.clipboard).as_str(), "hi");
        assert!(only_paste.events.try_recv().is_err());
        only_paste.feed(b"\x1b]52;c;?\x07");
        assert_eq!(only_paste.writer.take(), "\x1b]52;c;aGk=\x07");
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn real_pty_runs_shell_streams_resizes_and_exits() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (program, args) = (
            crate::command::find_executable("cmd").expect("cmd.exe must exist on Windows"),
            vec!["/Q".to_owned()],
        );
        #[cfg(unix)]
        let (program, args) = (
            crate::command::find_executable("sh").expect("sh must exist"),
            Vec::new(),
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut session = TerminalSession::spawn(
            7,
            SpawnOptions {
                name: "Test Shell".to_owned(),
                icon: ">".to_owned(),
                command: ResolvedCommand { program, args },
                cwd: temp.path().to_path_buf(),
                cols: 80,
                rows: 20,
                cell_width: 8,
                cell_height: 16,
                scrollback: 500,
                palette: TermPalette::default(),
            },
            tx,
        )
        .expect("shell session must spawn");

        assert_eq!(session.id(), 7);
        assert_eq!(session.name(), "Test Shell");
        assert_eq!(session.current_size(), (80, 20));
        assert_eq!(session.cell_size(), (8, 16));
        assert!(matches!(
            session.set_cell_size(0, 16),
            Err(TermError::InvalidCellSize {
                cell_width: 0,
                cell_height: 16
            })
        ));
        session.set_cell_size(10, 20).unwrap();
        assert_eq!(session.cell_size(), (10, 20));

        let started = Instant::now();
        let deadline = started + Duration::from_secs(20);
        let mut saw_marker = false;
        let mut sent = false;
        while Instant::now() < deadline {
            if !sent && Instant::now().duration_since(started) > Duration::from_millis(150) {
                session.write(b"echo KURODE_PTY_READY\r").unwrap();
                sent = true;
            }
            // Drain events so coalesced wakeups do not go stale.
            while let Ok(event) = rx.try_recv() {
                if matches!(event, TerminalEvent::Output { id: 7 }) {
                    session.acknowledge_output();
                }
            }
            let snapshot = session.snapshot();
            if snapshot.row_text(0).contains("KURODE_PTY_READY")
                || (0..snapshot.rows as usize)
                    .any(|row| snapshot.row_text(row).contains("KURODE_PTY_READY\r"))
                || snapshot
                    .row_text(snapshot.cursor.row as usize)
                    .contains("KURODE_PTY_READY")
            {
                saw_marker = true;
                break;
            }
            // The echoed input line may scroll; search every row.
            if (0..snapshot.rows as usize)
                .any(|row| snapshot.row_text(row).contains("KURODE_PTY_READY"))
            {
                saw_marker = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            saw_marker,
            "shell output marker not found; last snapshot:\n{}",
            (0..session.snapshot().rows as usize)
                .map(|row| session.snapshot().row_text(row))
                .collect::<Vec<_>>()
                .join("\n")
        );

        session.resize(64, 16).unwrap();
        assert_eq!(session.current_size(), (64, 16));
        let resized = session.snapshot();
        assert_eq!((resized.cols, resized.rows), (64, 16));

        session.write(b"exit\r").unwrap();
        let exit_deadline = Instant::now() + Duration::from_secs(10);
        let mut exited_event = false;
        while Instant::now() < exit_deadline {
            if session.is_exited() && session.snapshot().exit.is_some() {
                exited_event = true;
            }
            while let Ok(event) = rx.try_recv() {
                match event {
                    TerminalEvent::Output { id: 7 } => session.acknowledge_output(),
                    TerminalEvent::Exited { id: 7, .. } => exited_event = true,
                    _ => {}
                }
            }
            if exited_event {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(exited_event, "shell session did not report exit");
    }

    #[cfg(windows)]
    #[test]
    fn resolved_cmd_shim_with_spaces_runs_in_real_conpty() {
        let temp = tempfile::tempdir().unwrap();
        let spaced = temp.path().join("dir with space");
        std::fs::create_dir_all(&spaced).unwrap();
        let script = spaced.join("hello.cmd");
        std::fs::write(
            &script,
            "@echo off\r\necho KURODE_CMD_SHIM_OK \"%~1\"\r\nexit /b 0\r\n",
        )
        .unwrap();
        let resolved = crate::command::resolve_command(
            &script.to_string_lossy(),
            &["a & b %PATH%".to_owned()],
        )
        .unwrap();
        assert_eq!(
            resolved
                .program
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase(),
            "cmd.exe"
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = TerminalSession::spawn(
            91,
            SpawnOptions {
                name: "cmd shim".to_owned(),
                icon: ">".to_owned(),
                command: resolved,
                cwd: temp.path().to_path_buf(),
                cols: 80,
                rows: 20,
                cell_width: 8,
                cell_height: 16,
                scrollback: 200,
                palette: TermPalette::default(),
            },
            tx,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_marker = false;
        while Instant::now() < deadline {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, TerminalEvent::Output { id: 91 }) {
                    session.acknowledge_output();
                }
            }
            let snapshot = session.snapshot();
            if (0..snapshot.rows as usize).any(|row| {
                let text = snapshot.row_text(row);
                text.contains("KURODE_CMD_SHIM_OK") && text.contains("\"a & b %PATH%\"")
            }) {
                saw_marker = true;
                if session.is_exited() {
                    break;
                }
            }
            if saw_marker && session.is_exited() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_marker,
            "cmd shim output missing; screen:\n{}",
            (0..session.snapshot().rows as usize)
                .map(|row| session.snapshot().row_text(row))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(session.is_exited());
    }

    #[cfg(windows)]
    #[test]
    fn dropping_session_kills_nested_windows_child_process() {
        fn process_exists(pid: u32) -> bool {
            let output = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .expect("run tasklist");
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .any(|field| field == pid.to_string())
        }

        let temp = tempfile::tempdir().unwrap();
        let powershell = crate::command::find_executable("powershell")
            .or_else(|| crate::command::find_executable("pwsh"))
            .expect("powershell must be available");
        let script = "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','30','127.0.0.1' -PassThru -WindowStyle Hidden; Write-Output ('KURODE_KID=' + $p.Id); Start-Sleep -Seconds 30";
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = TerminalSession::spawn(
            55,
            SpawnOptions {
                name: "job test".to_owned(),
                icon: ">".to_owned(),
                command: ResolvedCommand {
                    program: powershell,
                    args: vec![
                        "-NoLogo".to_owned(),
                        "-NoProfile".to_owned(),
                        "-NonInteractive".to_owned(),
                        "-Command".to_owned(),
                        script.to_owned(),
                    ],
                },
                cwd: temp.path().to_path_buf(),
                cols: 120,
                rows: 30,
                cell_width: 8,
                cell_height: 16,
                scrollback: 200,
                palette: TermPalette::default(),
            },
            tx,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut nested_pid = None;
        while Instant::now() < deadline {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, TerminalEvent::Output { id: 55 }) {
                    session.acknowledge_output();
                }
            }
            let text: String = (0..session.snapshot().rows as usize)
                .map(|row| session.snapshot().row_text(row))
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(start) = text.find("KURODE_KID=") {
                let digits: String = text[start + "KURODE_KID=".len()..]
                    .chars()
                    .take_while(|ch| ch.is_ascii_digit())
                    .collect();
                if let Ok(pid) = digits.parse::<u32>() {
                    nested_pid = Some(pid);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(30));
        }
        let nested_pid = nested_pid.expect("nested child PID marker");
        assert!(
            process_exists(nested_pid),
            "nested child {nested_pid} should be alive before session drop"
        );

        drop(session);
        let kill_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < kill_deadline {
            if !process_exists(nested_pid) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("nested child {nested_pid} survived session drop (Job Object leak)");
    }

    #[test]
    fn real_session_reports_active_attention_and_ready() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (program, args) = (
            crate::command::find_executable("powershell")
                .or_else(|| crate::command::find_executable("pwsh"))
                .expect("powershell must exist on Windows"),
            vec![
                "-NoLogo".to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "[Console]::Out.Write([char]27 + ']9;AttentionTest' + [char]7); Start-Sleep -Seconds 10".to_owned(),
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            crate::command::find_executable("sh").expect("sh must exist"),
            vec![
                "-c".to_owned(),
                "printf '\\033]9;AttentionTest\\007'; sleep 10".to_owned(),
            ],
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = TerminalSession::spawn(
            61,
            SpawnOptions {
                name: "activity".to_owned(),
                icon: ">".to_owned(),
                command: ResolvedCommand { program, args },
                cwd: temp.path().to_path_buf(),
                cols: 80,
                rows: 20,
                cell_width: 8,
                cell_height: 16,
                scrollback: 100,
                palette: TermPalette::default(),
            },
            tx,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut saw_notification = false;
        while Instant::now() < deadline {
            while let Ok(event) = rx.try_recv() {
                match event {
                    TerminalEvent::Output { id: 61 } => session.acknowledge_output(),
                    TerminalEvent::Notification { id: 61 } => saw_notification = true,
                    _ => {}
                }
            }
            if saw_notification
                && session.activity_state(Instant::now()) == ActivityState::Attention
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_notification, "OSC 9 notification event was not emitted");
        assert_eq!(
            session.activity_state(Instant::now()),
            ActivityState::Attention
        );

        session.clear_attention();
        assert_ne!(
            session.activity_state(Instant::now()),
            ActivityState::Attention
        );
        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < ready_deadline {
            if session.activity_state(Instant::now()) == ActivityState::Ready {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("session never returned to Ready after clearing attention");
    }

    #[test]
    fn spawn_rejects_invalid_dimensions_and_missing_cwd() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let command = ResolvedCommand {
            program: PathBuf::from("anything"),
            args: Vec::new(),
        };
        let base = SpawnOptions {
            name: "bad".to_owned(),
            icon: "".to_owned(),
            command,
            cwd: std::env::temp_dir(),
            cols: 1,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
            scrollback: 100,
            palette: TermPalette::default(),
        };
        assert!(matches!(
            TerminalSession::spawn(1, base.clone(), tx.clone()),
            Err(TermError::InvalidDimensions { .. })
        ));
        let mut bad_cwd = base;
        bad_cwd.cols = 80;
        bad_cwd.cwd = std::env::temp_dir().join("kurode-missing-cwd-dir-xyz");
        assert!(matches!(
            TerminalSession::spawn(2, bad_cwd, tx),
            Err(TermError::InvalidWorkingDirectory(_))
        ));
    }
    #[cfg(any(windows, unix))]
    #[test]
    fn snapshot_cache_reuses_arc_until_invalidated() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (program, args) = (
            crate::command::find_executable("cmd").expect("cmd.exe must exist on Windows"),
            vec![
                "/Q".to_owned(),
                "/C".to_owned(),
                "echo READY & set /p x=".to_owned(),
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            crate::command::find_executable("sh").expect("sh must exist"),
            vec!["-c".to_owned(), "echo READY; read _".to_owned()],
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = TerminalSession::spawn(
            11,
            SpawnOptions {
                name: "Quiet".to_owned(),
                icon: ">".to_owned(),
                command: ResolvedCommand { program, args },
                cwd: temp.path().to_path_buf(),
                cols: 40,
                rows: 8,
                cell_width: 8,
                cell_height: 16,
                scrollback: 100,
                palette: TermPalette::default(),
            },
            tx,
        )
        .expect("quiet session must spawn");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_ready = false;
        let mut quiet_since: Option<Instant> = None;
        while Instant::now() < deadline {
            let mut saw_event = false;
            while let Ok(event) = rx.try_recv() {
                saw_event = true;
                if matches!(event, TerminalEvent::Output { id: 11 }) {
                    session.acknowledge_output();
                }
            }
            let snapshot = session.snapshot();
            if (0..snapshot.rows as usize).any(|row| snapshot.row_text(row).contains("READY")) {
                saw_ready = true;
            }
            if saw_event || session.shared.pending.load(Ordering::Acquire) {
                quiet_since = None;
            } else if saw_ready {
                match quiet_since {
                    Some(since) if since.elapsed() >= Duration::from_millis(150) => break,
                    Some(_) => {}
                    None => quiet_since = Some(Instant::now()),
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_ready, "quiet session never produced READY marker");
        assert!(
            !session.shared.pending.load(Ordering::Acquire),
            "session still has pending output before snapshot cache check"
        );

        let first = session.snapshot();
        let second = session.snapshot();
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged terminal must reuse the cached snapshot"
        );
        session.scroll(1);
        let third = session.snapshot();
        assert!(
            !Arc::ptr_eq(&first, &third),
            "scrolling must invalidate the cached snapshot"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_session_kills_process_group_that_ignores_signals() {
        fn process_running(pid: i32) -> bool {
            #[cfg(target_os = "linux")]
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some(state) = stat
                    .rsplit(')')
                    .next()
                    .and_then(|rest| rest.split_whitespace().next())
                && state == "Z"
            {
                return false;
            }
            let result = unsafe { libc::kill(pid, 0) };
            if result == 0 {
                return true;
            }
            std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        }

        if crate::command::find_executable("sleep").is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let sh = crate::command::find_executable("sh").expect("sh must exist");
        let script = "trap '' HUP TERM; sleep 30 & echo KURODE_CHILD=$!; wait";
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = TerminalSession::spawn(
            71,
            SpawnOptions {
                name: "kill test".to_owned(),
                icon: ">".to_owned(),
                command: ResolvedCommand {
                    program: sh,
                    args: vec!["-c".to_owned(), script.to_owned()],
                },
                cwd: temp.path().to_path_buf(),
                cols: 100,
                rows: 20,
                cell_width: 8,
                cell_height: 16,
                scrollback: 100,
                palette: TermPalette::default(),
            },
            tx,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut child_pid = None;
        while Instant::now() < deadline {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, TerminalEvent::Output { id: 71 }) {
                    session.acknowledge_output();
                }
            }
            let snapshot = session.snapshot();
            let text: String = (0..snapshot.rows as usize)
                .map(|row| snapshot.row_text(row))
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(start) = text.find("KURODE_CHILD=") {
                let digits: String = text[start + "KURODE_CHILD=".len()..]
                    .chars()
                    .take_while(|ch| ch.is_ascii_digit())
                    .collect();
                if let Ok(pid) = digits.parse::<i32>() {
                    child_pid = Some(pid);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        let child_pid = child_pid.expect("background child PID marker");
        assert!(
            process_running(child_pid),
            "background child {child_pid} should be alive before drop"
        );

        drop(session);
        let kill_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < kill_deadline {
            if !process_running(child_pid) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("process-group child {child_pid} survived session drop");
    }
}
