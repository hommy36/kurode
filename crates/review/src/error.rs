//! Error types for the review engine.

use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReviewError {
    #[error("failed to read {path}: {message}")]
    Read { path: PathBuf, message: String },
    #[error("failed to write {path}: {message}")]
    Write { path: PathBuf, message: String },
    #[error("file is not valid UTF-8: {path}")]
    InvalidUtf8 { path: PathBuf },
    #[error("no review baseline for {path}")]
    NoBaseline { path: PathBuf },
    #[error("no pending file review for {path}")]
    NoFileReview { path: PathBuf },
    #[error("hunk index {index} out of range ({count} hunks)")]
    HunkOutOfRange { index: usize, count: usize },
    #[error("hunk {index} in {path} changed since the last refresh")]
    HunkChanged { path: PathBuf, index: usize },
    #[error("git error: {0}")]
    Git(String),
    #[error("file watcher error: {0}")]
    Watcher(String),
}
