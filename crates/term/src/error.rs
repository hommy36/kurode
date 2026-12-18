//! Error types for PTY session management.

use std::path::PathBuf;

use thiserror::Error;

/// Errors from resolving commands or managing PTY sessions.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TermError {
    #[error("command not found: {0}")]
    CommandNotFound(String),
    #[error(
        "invalid terminal size {cols}x{rows}; columns must be 2..=1000 and rows must be 1..=500"
    )]
    InvalidDimensions { cols: u16, rows: u16 },
    #[error(
        "invalid terminal cell size {cell_width}x{cell_height}; cell dimensions must be 1..=64"
    )]
    InvalidCellSize { cell_width: u16, cell_height: u16 },
    #[error("terminal working directory does not exist: {0}")]
    InvalidWorkingDirectory(PathBuf),
    #[error("failed to create PTY: {0}")]
    OpenPty(String),
    #[error("failed to spawn {program}: {message}")]
    Spawn { program: String, message: String },
    #[error("failed to isolate the child process tree: {0}")]
    ProcessTree(String),
    #[error("terminal I/O failed: {0}")]
    Io(String),
    #[error("terminal session not found: {0}")]
    NotFound(u64),
}
