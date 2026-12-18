//! Embedded PTY + terminal-emulation engine for Kurode.
//!
//! Sessions are spawned through `portable-pty` (ConPTY on Windows, Unix PTYs
//! elsewhere), parsed with `alacritty_terminal`'s VT state machine, isolated in
//! a Windows Job Object (or Unix process group), and exposed to the UI as
//! immutable snapshots.

pub mod activity;
pub mod command;
mod emulator;
mod error;
mod event;
mod manager;
mod notification;
mod process_tree;
mod query;
mod session;
mod types;

pub use activity::{ACTIVE_WINDOW, ActivityState, ActivityTracker};
pub use command::{
    ResolvedCommand, command_available, default_shell, find_executable, resolve_command,
};
pub use error::TermError;
pub use event::{SessionId, TerminalEvent};
pub use manager::TerminalManager;
pub use session::{SpawnOptions, TerminalSession, bracketed_paste, format_paste};
pub use types::{
    CursorShape, ExitInfo, RgbColor, SnapCell, SnapCursor, SnapFlags, TermPalette, TerminalModes,
    TerminalSnapshot,
};
