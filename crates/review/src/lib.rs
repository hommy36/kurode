//! Unified review and diff engine for Kurode.
//!
//! Provides line-level hunk diffs (`similar`), baseline tracking, debounced
//! workspace watching (`notify`), Git status / HEAD content (`git2`) and the
//! state shared by passive and interactive review modes.

pub mod baseline;
pub mod diff;
pub mod engine;
pub mod error;
pub mod git;
pub mod scm;
pub mod watcher;

pub use baseline::BaselineStore;
pub use diff::{Hunk, diff_hunks};
pub use engine::{FileReview, ReviewEngine, compute_git_status};
pub use error::ReviewError;
pub use git::{GitChange, GitRepo, GitStatus, normalize_path_key};
pub use scm::{
    ScmBranch, ScmChangeKind, ScmCommit, ScmConflict, ScmConflictStages, ScmError, ScmFileChange,
    ScmFileDiff, ScmGroup, ScmRepository, ScmStatus, ScmStatusEntry,
};
pub use watcher::{Debouncer, IGNORED_DIRS, ReviewEvent, WorkspaceWatcher, is_ignored_path};
