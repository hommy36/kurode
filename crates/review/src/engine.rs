//! Unified review engine: baselines, disk snapshots, hunks and Git state.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kurode_config::{BaselineStrategy, ReviewConfig, ReviewMode};
use kurode_core::LineEnding;
use kurode_core::document::normalize_newlines;

use crate::baseline::BaselineStore;
use crate::diff::{Hunk, accept_hunk_in_baseline, diff_hunks, reject_hunk_in_disk};
use crate::error::ReviewError;
use crate::git::{GitRepo, GitStatus};

/// Disk snapshot and pending hunks for one tracked file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReview {
    pub path: PathBuf,
    /// Current disk content normalized to LF.
    pub disk_text: String,
    pub line_ending: LineEnding,
    pub hunks: Vec<Hunk>,
}

impl FileReview {
    pub fn is_clean(&self) -> bool {
        self.hunks.is_empty()
    }
}

/// Unified review state shared by passive and interactive modes.
pub struct ReviewEngine {
    root: PathBuf,
    mode: ReviewMode,
    strategy: BaselineStrategy,
    baseline: BaselineStore,
    files: BTreeMap<PathBuf, FileReview>,
    closed: BTreeSet<PathBuf>,
    git: Option<GitRepo>,
    git_status: GitStatus,
}

impl std::fmt::Debug for ReviewEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReviewEngine")
            .field("root", &self.root)
            .field("mode", &self.mode)
            .field("strategy", &self.strategy)
            .field("baselines", &self.baseline.len())
            .field("files", &self.files.keys().collect::<Vec<_>>())
            .field("git_status", &self.git_status)
            .finish()
    }
}

impl ReviewEngine {
    pub fn new(root: impl AsRef<Path>, config: &ReviewConfig) -> Self {
        Self::with_mode(root, config.mode, config.baseline_strategy)
    }

    pub fn with_mode(root: impl AsRef<Path>, mode: ReviewMode, strategy: BaselineStrategy) -> Self {
        let root = normalize_key(root.as_ref());
        // Discovering the repository is cheap; the full status scan is left to
        // `refresh_git`/background refresh so startup does not block on it.
        let git = GitRepo::discover(&root);
        Self {
            root,
            mode,
            strategy,
            baseline: BaselineStore::new(),
            files: BTreeMap::new(),
            closed: BTreeSet::new(),
            git,
            git_status: GitStatus::default(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn mode(&self) -> ReviewMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ReviewMode) {
        self.mode = mode;
    }

    pub fn toggle_mode(&mut self) -> ReviewMode {
        self.mode = match self.mode {
            ReviewMode::Passive => ReviewMode::Interactive,
            ReviewMode::Interactive => ReviewMode::Passive,
        };
        self.mode
    }

    pub fn strategy(&self) -> BaselineStrategy {
        self.strategy
    }

    pub fn set_strategy(&mut self, strategy: BaselineStrategy) {
        self.strategy = strategy;
    }

    pub fn baseline(&self) -> &BaselineStore {
        &self.baseline
    }

    pub fn git_status(&self) -> &GitStatus {
        &self.git_status
    }

    pub fn refresh_git(&mut self) {
        if self.git.is_none() {
            self.git = GitRepo::discover(&self.root);
        }
        self.git_status = self.git.as_ref().map(GitRepo::status).unwrap_or_default();
    }

    /// Replace the cached Git status with a result computed off-thread.
    pub fn apply_git_status(&mut self, status: GitStatus) {
        self.git_status = status;
    }

    fn key_for(&self, path: &Path) -> PathBuf {
        normalize_key(path)
    }

    /// Canonical key used for internal review maps.
    pub fn key(&self, path: &Path) -> PathBuf {
        normalize_key(path)
    }

    /// Establish a baseline for `path` if it does not already have one, then
    /// compute its current disk diff. Strategy `git_head` seeds the baseline
    /// from HEAD when available; other strategies seed from current disk.
    pub fn ensure_baseline(&mut self, path: &Path) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        self.closed.remove(&key);
        if self.baseline.contains(&key) {
            let review = self.refresh_key(&key)?;
            self.files.insert(key, review.clone());
            return Ok(review);
        }
        let (disk_text, line_ending) = read_normalized_file(&key)?;
        let baseline_text = match self.strategy {
            BaselineStrategy::GitHead => self
                .git
                .as_ref()
                .and_then(|git| git.head_file_content(&key))
                .unwrap_or_else(|| disk_text.clone()),
            BaselineStrategy::OnOpen | BaselineStrategy::OnAiActive => disk_text.clone(),
        };
        self.baseline.set(key.clone(), baseline_text.clone());
        let review = FileReview {
            path: key.clone(),
            hunks: diff_hunks(&baseline_text, &disk_text),
            disk_text,
            line_ending,
        };
        self.files.insert(key, review.clone());
        Ok(review)
    }

    /// Record a successful editor save as the new baseline (the user's own
    /// save is not an external AI change).
    pub fn sync_saved_content(
        &mut self,
        path: &Path,
        normalized: &str,
        line_ending: LineEnding,
    ) -> FileReview {
        let key = self.key_for(path);
        self.closed.remove(&key);
        self.baseline.set(key.clone(), normalized.to_owned());
        let review = FileReview {
            path: key.clone(),
            disk_text: normalized.to_owned(),
            line_ending,
            hunks: Vec::new(),
        };
        self.files.insert(key, review.clone());
        review
    }

    /// Stop tracking a closed file. Closed files are not re-seeded by later
    /// watcher refreshes until they are opened again.
    pub fn forget_file(&mut self, path: &Path) {
        let key = self.key_for(path);
        self.files.remove(&key);
        self.baseline.remove(&key);
        self.closed.insert(key);
    }

    /// Refresh all baseline-tracked files in `paths` without running the
    /// repository-wide Git status scan. Callers follow up with
    /// [`compute_git_status`] on a background worker and apply it via
    /// [`ReviewEngine::apply_git_status`].
    pub fn refresh_paths(&mut self, paths: &[PathBuf]) -> Vec<FileReview> {
        self.refresh_paths_local_report(paths).0
    }

    /// Refresh file diffs for `paths` without running the repository-wide Git
    /// status scan. Callers on the UI thread follow up with [`compute_git_status`]
    /// on a background worker and apply it via [`ReviewEngine::apply_git_status`].
    pub fn refresh_paths_local(&mut self, paths: &[PathBuf]) -> Vec<FileReview> {
        self.refresh_paths_local_report(paths).0
    }

    /// Like [`ReviewEngine::refresh_paths_local`], but also returns non-NotFound
    /// read errors (for example transient I/O failures or invalid UTF-8) while
    /// preserving the previous baseline and cached file snapshot for those paths.
    pub fn refresh_paths_local_report(
        &mut self,
        paths: &[PathBuf],
    ) -> (Vec<FileReview>, Vec<ReviewError>) {
        let mut keys = BTreeSet::new();
        let mut errors = Vec::new();
        for path in paths {
            let key = self.key_for(path);
            match fs::symlink_metadata(&key) {
                Ok(metadata) if metadata.is_dir() => {
                    self.files.remove(&key);
                    self.baseline.remove(&key);
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.remove_tracked_tree(&key);
                    continue;
                }
                _ => {}
            }
            if self.baseline.contains(&key) {
                keys.insert(key);
            } else if self.mode == ReviewMode::Passive
                && !self.closed.contains(&key)
                && let Some(git) = self.git.as_ref()
                && let Some(head_content) = git.head_file_content(&key)
            {
                match read_normalized_file(&key) {
                    Ok((disk_text, _)) => {
                        if disk_text != head_content {
                            self.baseline.set(key.clone(), head_content);
                            keys.insert(key);
                        } else {
                            self.files.remove(&key);
                        }
                    }
                    Err(error) => {
                        if read_error_is_not_found(&error) {
                            self.remove_tracked_tree(&key);
                        } else {
                            record_error(&mut errors, error);
                        }
                    }
                }
            } else {
                self.files.remove(&key);
            }
        }
        let mut results = Vec::new();
        for key in keys {
            match self.refresh_key(&key) {
                Ok(review) => {
                    self.files.insert(key, review.clone());
                    results.push(review);
                }
                Err(error) => {
                    if read_error_is_not_found(&error) {
                        self.remove_tracked_tree(&key);
                    } else {
                        record_error(&mut errors, error);
                    }
                }
            }
        }
        (results, errors)
    }

    fn remove_tracked_tree(&mut self, key: &Path) {
        self.files.retain(|path, _| !path.starts_with(key));
        self.closed.retain(|path| !path.starts_with(key));
        self.baseline.remove_prefix(key);
    }

    pub fn refresh_path(&mut self, path: &Path) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let review = self.refresh_key(&key)?;
        self.files.insert(key, review.clone());
        Ok(review)
    }

    fn refresh_key(&self, key: &Path) -> Result<FileReview, ReviewError> {
        let Some(baseline_text) = self.baseline.get(key) else {
            return Err(ReviewError::NoBaseline {
                path: key.to_path_buf(),
            });
        };
        let (disk_text, line_ending) = read_normalized_file(key)?;
        Ok(FileReview {
            path: key.to_path_buf(),
            hunks: diff_hunks(baseline_text, &disk_text),
            disk_text,
            line_ending,
        })
    }

    pub fn file_review(&self, path: &Path) -> Option<&FileReview> {
        self.files.get(&self.key_for(path))
    }

    pub fn hunks(&self, path: &Path) -> Option<&[Hunk]> {
        self.file_review(path).map(|review| review.hunks.as_slice())
    }

    /// Files with pending hunks that have not been accepted or reverted.
    pub fn pending_files(&self) -> Vec<PathBuf> {
        self.files
            .values()
            .filter(|review| !review.hunks.is_empty())
            .map(|review| review.path.clone())
            .collect()
    }

    fn resolve_hunk_for_action(
        &self,
        key: &Path,
        index: usize,
        current: &FileReview,
    ) -> Result<Hunk, ReviewError> {
        if let Some(snapshot) = self.files.get(key) {
            let Some(expected) = snapshot.hunks.get(index) else {
                return Err(ReviewError::HunkOutOfRange {
                    index,
                    count: snapshot.hunks.len(),
                });
            };
            return current
                .hunks
                .iter()
                .find(|hunk| *hunk == expected)
                .cloned()
                .ok_or_else(|| ReviewError::HunkChanged {
                    path: key.to_path_buf(),
                    index,
                });
        }
        current
            .hunks
            .get(index)
            .cloned()
            .ok_or(ReviewError::HunkOutOfRange {
                index,
                count: current.hunks.len(),
            })
    }

    /// Accept one hunk: update only the baseline for that range. Disk and the
    /// open editor buffer remain unchanged. The cached snapshot is used to
    /// verify hunk identity against the freshly recomputed diff so stale
    /// indices cannot modify the wrong range.
    pub fn accept_hunk(&mut self, path: &Path, index: usize) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let review = self.refresh_key(&key)?;
        let hunk = self.resolve_hunk_for_action(&key, index, &review)?;
        let baseline_text = self
            .baseline
            .get(&key)
            .ok_or_else(|| ReviewError::NoBaseline { path: key.clone() })?
            .to_owned();
        let new_baseline =
            accept_hunk_in_baseline(&baseline_text, &hunk).map_err(|error| match error {
                ReviewError::HunkOutOfRange { .. } => ReviewError::HunkOutOfRange {
                    index,
                    count: review.hunks.len(),
                },
                other => other,
            })?;
        self.closed.remove(&key);
        self.baseline.set(key.clone(), new_baseline.clone());
        let updated = FileReview {
            path: key.clone(),
            hunks: diff_hunks(&new_baseline, &review.disk_text),
            disk_text: review.disk_text,
            line_ending: review.line_ending,
        };
        self.files.insert(key, updated.clone());
        Ok(updated)
    }

    /// Reject one hunk: restore its baseline lines in the disk file and refresh
    /// the review snapshot. The hunk identity is re-validated against the
    /// current disk diff before any write occurs.
    pub fn reject_hunk(&mut self, path: &Path, index: usize) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let review = self.refresh_key(&key)?;
        let hunk = self.resolve_hunk_for_action(&key, index, &review)?;
        let new_disk =
            reject_hunk_in_disk(&review.disk_text, &hunk).map_err(|error| match error {
                ReviewError::HunkOutOfRange { .. } => ReviewError::HunkOutOfRange {
                    index,
                    count: review.hunks.len(),
                },
                other => other,
            })?;
        write_normalized_file(
            &key,
            &review.disk_text,
            &new_disk,
            review.line_ending,
            index,
        )?;
        let baseline_text = self
            .baseline
            .get(&key)
            .ok_or_else(|| ReviewError::NoBaseline { path: key.clone() })?
            .to_owned();
        let updated = FileReview {
            path: key.clone(),
            hunks: diff_hunks(&baseline_text, &new_disk),
            disk_text: new_disk,
            line_ending: review.line_ending,
        };
        self.closed.remove(&key);
        self.files.insert(key, updated.clone());
        Ok(updated)
    }

    /// Accept all pending hunks in a file: baseline becomes current disk.
    pub fn accept_all(&mut self, path: &Path) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let (disk_text, line_ending) = read_normalized_file(&key)?;
        self.closed.remove(&key);
        self.baseline.set(key.clone(), disk_text.clone());
        let updated = FileReview {
            path: key.clone(),
            disk_text,
            line_ending,
            hunks: Vec::new(),
        };
        self.files.insert(key, updated.clone());
        Ok(updated)
    }

    /// Reject all pending hunks in a file: restore baseline content to disk.
    pub fn reject_all(&mut self, path: &Path) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let baseline_text = self
            .baseline
            .get(&key)
            .ok_or_else(|| ReviewError::NoBaseline { path: key.clone() })?
            .to_owned();
        let (expected_disk, line_ending) = match self.files.get(&key) {
            Some(review) => (review.disk_text.clone(), review.line_ending),
            None => read_normalized_file(&key)?,
        };
        write_normalized_file(&key, &expected_disk, &baseline_text, line_ending, 0)?;
        let updated = FileReview {
            path: key.clone(),
            disk_text: baseline_text,
            line_ending,
            hunks: Vec::new(),
        };
        self.closed.remove(&key);
        self.files.insert(key, updated.clone());
        Ok(updated)
    }

    /// Capture a new baseline from current disk for `path`.
    pub fn reset_baseline_to_disk(&mut self, path: &Path) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let (disk_text, line_ending) = read_normalized_file(&key)?;
        self.closed.remove(&key);
        self.baseline.set(key.clone(), disk_text.clone());
        let updated = FileReview {
            path: key.clone(),
            disk_text,
            line_ending,
            hunks: Vec::new(),
        };
        self.files.insert(key, updated.clone());
        Ok(updated)
    }

    /// Reset the baseline for `path` to its Git HEAD revision.
    pub fn reset_baseline_to_head(&mut self, path: &Path) -> Result<FileReview, ReviewError> {
        let key = self.key_for(path);
        let baseline_text = self
            .git
            .as_ref()
            .and_then(|git| git.head_file_content(&key))
            .ok_or_else(|| ReviewError::Git(format!("no HEAD content for {}", key.display())))?;
        let (disk_text, line_ending) = read_normalized_file(&key)?;
        self.closed.remove(&key);
        self.baseline.set(key.clone(), baseline_text.clone());
        let updated = FileReview {
            path: key.clone(),
            hunks: diff_hunks(&baseline_text, &disk_text),
            disk_text,
            line_ending,
        };
        self.files.insert(key, updated.clone());
        Ok(updated)
    }

    /// Called when AI CLI state transitions to Active. Under `on_ai_active`,
    /// clean or newly tracked open files start a fresh baseline cycle from
    /// current disk, while files with unreviewed pending hunks are preserved.
    /// Tracked files are reconciled against disk first so edits still inside
    /// the watcher debounce window are never mistaken for a clean file.
    pub fn on_ai_active(&mut self, open_paths: &[PathBuf]) -> Vec<FileReview> {
        if self.strategy != BaselineStrategy::OnAiActive {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut open_keys = BTreeSet::new();
        for path in open_paths {
            open_keys.insert(self.key_for(path));
        }

        let tracked: Vec<PathBuf> = self
            .baseline
            .iter()
            .map(|(key, _)| key.clone())
            .filter(|key| !open_keys.contains(key))
            .collect();
        for key in tracked {
            let prior_dirty = self
                .files
                .get(&key)
                .is_some_and(|review| !review.hunks.is_empty());
            match self.refresh_key(&key) {
                Ok(review) => {
                    let dirty = !review.hunks.is_empty();
                    self.files.insert(key, review.clone());
                    if dirty && !prior_dirty {
                        results.push(review);
                    }
                }
                Err(error) => {
                    if read_error_is_not_found(&error) {
                        self.remove_tracked_tree(&key);
                    }
                }
            }
        }

        for key in open_keys {
            self.closed.remove(&key);
            let prior_dirty = self
                .files
                .get(&key)
                .is_some_and(|review| !review.hunks.is_empty());
            if self.baseline.contains(&key) {
                match self.refresh_key(&key) {
                    Ok(review) if !review.hunks.is_empty() => {
                        self.files.insert(key, review.clone());
                        if !prior_dirty {
                            results.push(review);
                        }
                    }
                    Ok(review) => {
                        self.baseline.set(key.clone(), review.disk_text.clone());
                        let clean = FileReview {
                            hunks: Vec::new(),
                            ..review
                        };
                        self.files.insert(key, clean.clone());
                        results.push(clean);
                    }
                    Err(error) => {
                        if read_error_is_not_found(&error) {
                            self.remove_tracked_tree(&key);
                        }
                    }
                }
            } else if let Ok(review) = self.reset_baseline_to_disk_inner(&key) {
                results.push(review);
            }
        }
        results
    }

    fn reset_baseline_to_disk_inner(&mut self, key: &Path) -> Result<FileReview, ReviewError> {
        let (disk_text, line_ending) = read_normalized_file(key)?;
        self.closed.remove(key);
        self.baseline.set(key.to_path_buf(), disk_text.clone());
        let updated = FileReview {
            path: key.to_path_buf(),
            disk_text,
            line_ending,
            hunks: Vec::new(),
        };
        self.files.insert(key.to_path_buf(), updated.clone());
        Ok(updated)
    }
}

fn normalize_key(path: &Path) -> PathBuf {
    crate::git::normalize_path_key(path)
}

fn read_normalized_file(path: &Path) -> Result<(String, LineEnding), ReviewError> {
    let bytes = fs::read(path).map_err(|source| ReviewError::Read {
        path: path.to_path_buf(),
        message: source.to_string(),
    })?;
    let raw = String::from_utf8(bytes).map_err(|_| ReviewError::InvalidUtf8 {
        path: path.to_path_buf(),
    })?;
    Ok(normalize_newlines(&raw))
}

fn record_error(errors: &mut Vec<ReviewError>, error: ReviewError) {
    if !errors.contains(&error) {
        errors.push(error);
    }
}

fn read_error_is_not_found(error: &ReviewError) -> bool {
    match error {
        ReviewError::Read { path, .. } => matches!(
            fs::symlink_metadata(path),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound
        ),
        _ => false,
    }
}

fn write_normalized_file(
    path: &Path,
    expected_normalized: &str,
    normalized: &str,
    line_ending: LineEnding,
    mismatch_index: usize,
) -> Result<(), ReviewError> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let out = match line_ending {
        LineEnding::Lf => normalized.to_owned(),
        LineEnding::CrLf => normalized.replace('\n', "\r\n"),
    };
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let mut temp_path = None;
    for attempt in 0..16u32 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.kurode-{}-{sequence}-{attempt}.tmp",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(source) = file.write_all(out.as_bytes()).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(ReviewError::Write {
                        path: path.to_path_buf(),
                        message: source.to_string(),
                    });
                }
                temp_path = Some(candidate);
                break;
            }
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(ReviewError::Write {
                    path: path.to_path_buf(),
                    message: source.to_string(),
                });
            }
        }
    }
    let Some(temp_path) = temp_path else {
        return Err(ReviewError::Write {
            path: path.to_path_buf(),
            message: "failed to allocate temporary file".to_owned(),
        });
    };
    match read_normalized_file(path) {
        Ok((current, _)) if current == expected_normalized => {}
        Ok(_) => {
            let _ = fs::remove_file(&temp_path);
            return Err(ReviewError::HunkChanged {
                path: path.to_path_buf(),
                index: mismatch_index,
            });
        }
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
    }
    let permissions = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    if let Err(source) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(ReviewError::Write {
            path: path.to_path_buf(),
            message: source.to_string(),
        });
    }
    if let Some(permissions) = permissions {
        let _ = fs::set_permissions(path, permissions);
    }
    Ok(())
}

/// Compute the workspace Git status. Safe to call from a background thread.
pub fn compute_git_status(root: &Path) -> GitStatus {
    GitRepo::discover(root)
        .map(|git| git.status())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn engine(root: &Path, mode: ReviewMode, strategy: BaselineStrategy) -> ReviewEngine {
        ReviewEngine::with_mode(root, mode, strategy)
    }

    #[test]
    fn external_change_computes_hunks_and_accept_updates_baseline_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("main.rs");
        fs::write(&path, "fn main() {\n    old();\n}\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        let opened = review.ensure_baseline(&path).unwrap();
        assert!(opened.is_clean());

        fs::write(&path, "fn main() {\n    new();\n}\n").unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].hunks.len(), 1);
        assert_eq!(refreshed[0].hunks[0].old_lines, vec!["    old();"]);
        assert_eq!(refreshed[0].hunks[0].new_lines, vec!["    new();"]);
        assert_eq!(review.pending_files(), vec![normalize_key(&path)]);

        let accepted = review.accept_hunk(&path, 0).unwrap();
        assert!(accepted.is_clean());
        assert!(review.pending_files().is_empty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
    }

    #[test]
    fn reject_hunk_restores_disk_and_preserves_crlf() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("notes.txt");
        fs::write(&path, "a\r\nold\r\nc\r\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();

        fs::write(&path, "a\r\nnew\r\nc\r\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        let updated = review.reject_hunk(&path, 0).unwrap();
        assert!(updated.is_clean());
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nold\r\nc\r\n");
        assert_eq!(updated.line_ending, LineEnding::CrLf);
    }

    #[test]
    fn accept_all_and_reject_all_operate_on_whole_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("file.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();

        fs::write(&path, "one\nTWO\nthree\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        assert!(!review.hunks(&path).unwrap().is_empty());
        let accepted = review.accept_all(&path).unwrap();
        assert!(accepted.is_clean());
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "one\nTWO\nthree\n"
        );

        fs::write(&path, "completely different\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        let rejected = review.reject_all(&path).unwrap();
        assert!(rejected.is_clean());
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\nTWO\nthree\n");
    }

    #[test]
    fn on_ai_active_refreshes_baselines_only_for_that_strategy() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("a.txt");
        fs::write(&path, "v1\n").unwrap();

        let mut on_open = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        on_open.ensure_baseline(&path).unwrap();
        fs::write(&path, "v2\n").unwrap();
        on_open.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(on_open.hunks(&path).unwrap().len(), 1);
        assert!(on_open.on_ai_active(std::slice::from_ref(&path)).is_empty());
        assert_eq!(on_open.hunks(&path).unwrap().len(), 1);

        let mut on_ai = engine(root, ReviewMode::Interactive, BaselineStrategy::OnAiActive);
        on_ai.ensure_baseline(&path).unwrap();
        fs::write(&path, "v3\n").unwrap();
        on_ai.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(on_ai.hunks(&path).unwrap().len(), 1);
        // Pending unreviewed hunks must not be wiped by a Ready -> Active flicker.
        assert!(on_ai.on_ai_active(std::slice::from_ref(&path)).is_empty());
        assert_eq!(on_ai.hunks(&path).unwrap().len(), 1);

        // Once hunks are accepted (clean), the next AI active cycle resets cleanly.
        on_ai.accept_all(&path).unwrap();
        let reset = on_ai.on_ai_active(std::slice::from_ref(&path));
        assert_eq!(reset.len(), 1);
        assert!(reset[0].is_clean());
        assert!(on_ai.hunks(&path).unwrap().is_empty());
        assert_eq!(on_ai.baseline().get(&normalize_key(&path)).unwrap(), "v3\n");
    }

    #[test]
    fn refresh_paths_seeds_head_baseline_for_unopened_tracked_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let repo = git2::Repository::init(root).unwrap();
        let path = root.join("unopened.rs");
        fs::write(&path, "fn orig() {}\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("unopened.rs")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("T", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnAiActive);
        assert!(review.file_review(&path).is_none());
        fs::write(&path, "fn ai_edited() {}\n").unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].hunks.len(), 1);
        assert_eq!(review.pending_files(), vec![normalize_key(&path)]);
    }

    #[test]
    fn sync_saved_content_clears_pending_hunks_and_forget_removes_tracking() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("save.txt");
        fs::write(&path, "base\n").unwrap();
        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();
        fs::write(&path, "base\nedited\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(review.hunks(&path).unwrap().len(), 1);
        let synced = review.sync_saved_content(&path, "base\nedited\n", LineEnding::Lf);
        assert!(synced.is_clean());
        assert!(review.hunks(&path).unwrap().is_empty());

        review.forget_file(&path);
        assert!(review.file_review(&path).is_none());
        assert!(!review.baseline().contains(&normalize_key(&path)));
    }

    #[test]
    fn git_head_strategy_uses_head_as_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let repo = git2::Repository::init(root).unwrap();
        let path = root.join("tracked.rs");
        fs::write(&path, "head content\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("tracked.rs")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("T", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        fs::write(&path, "working tree content\n").unwrap();
        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::GitHead);
        let opened = review.ensure_baseline(&path).unwrap();
        assert_eq!(opened.hunks.len(), 1);
        assert_eq!(opened.hunks[0].old_lines, vec!["head content"]);
        assert_eq!(opened.hunks[0].new_lines, vec!["working tree content"]);
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "head content\n"
        );
        review.refresh_git();
        assert!(!review.git_status().is_empty());
    }

    #[test]
    fn hunk_out_of_range_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("a.txt");
        fs::write(&path, "a\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();
        assert!(matches!(
            review.accept_hunk(&path, 3),
            Err(ReviewError::HunkOutOfRange { index: 3, count: 0 })
        ));
        assert!(matches!(
            review.reject_hunk(&path, 0),
            Err(ReviewError::HunkOutOfRange { index: 0, count: 0 })
        ));
    }

    #[test]
    fn mode_toggle_and_git_discovery_for_non_repo() {
        let temp = tempfile::tempdir().unwrap();
        let mut review = engine(temp.path(), ReviewMode::Passive, BaselineStrategy::OnOpen);
        assert_eq!(review.mode(), ReviewMode::Passive);
        assert_eq!(review.toggle_mode(), ReviewMode::Interactive);
        assert_eq!(review.mode(), ReviewMode::Interactive);
        review.toggle_mode();
        assert_eq!(review.mode(), ReviewMode::Passive);
        assert!(review.git_status().is_empty());
    }

    fn init_repo_with_file(root: &Path, name: &str, content: &str) {
        let repo = git2::Repository::init(root).unwrap();
        fs::write(root.join(name), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(name)).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("T", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
    }

    #[test]
    fn mutating_operations_do_not_run_sync_git_status_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo_with_file(root, "tracked.rs", "v1\n");
        let path = root.join("tracked.rs");

        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();
        assert!(review.git_status().is_empty());

        fs::write(&path, "v2\n").unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].hunks.len(), 1);
        assert!(review.git_status().is_empty());

        review.accept_hunk(&path, 0).unwrap();
        assert!(review.git_status().is_empty());

        review.sync_saved_content(&path, "v3\n", LineEnding::Lf);
        assert!(review.git_status().is_empty());

        review.refresh_git();
        assert!(!review.git_status().is_empty());
    }

    #[test]
    fn on_ai_active_reconciles_disk_changes_inside_debounce_window() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("ai.rs");
        let other = root.join("other.rs");
        fs::write(&path, "v1\n").unwrap();
        fs::write(&other, "o1\n").unwrap();

        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnAiActive);
        review.ensure_baseline(&path).unwrap();
        review.ensure_baseline(&other).unwrap();

        // Write to disk and call on_ai_active immediately without a manual refresh.
        fs::write(&path, "v2\n").unwrap();
        fs::write(&other, "o2\n").unwrap();
        let updated = review.on_ai_active(std::slice::from_ref(&path));
        assert_eq!(review.hunks(&path).unwrap().len(), 1);
        assert_eq!(review.hunks(&other).unwrap().len(), 1);
        assert!(
            updated
                .iter()
                .any(|item| item.path == normalize_key(&path) && !item.hunks.is_empty())
        );
        // The pending change must not be swallowed into the baseline.
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "v1\n"
        );
        assert_eq!(
            review.baseline().get(&normalize_key(&other)).unwrap(),
            "o1\n"
        );

        // A second Active transition preserves the already-pending hunks.
        assert!(review.on_ai_active(std::slice::from_ref(&path)).is_empty());
        assert_eq!(review.hunks(&path).unwrap().len(), 1);
    }

    #[test]
    fn stale_hunk_index_is_rejected_without_touching_disk_or_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("a.txt");
        fs::write(&path, "a\nb\nc\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();

        fs::write(&path, "A\nb\nc\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(review.hunks(&path).unwrap().len(), 1);

        // Concurrent external edit shifts ranges and changes the hunk identity.
        fs::write(&path, "prefix\nA\nb\nc\n").unwrap();
        let accept_error = review.accept_hunk(&path, 0).unwrap_err();
        assert!(matches!(accept_error, ReviewError::HunkChanged { .. }));
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "a\nb\nc\n"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "prefix\nA\nb\nc\n");

        let reject_error = review.reject_hunk(&path, 0).unwrap_err();
        assert!(matches!(reject_error, ReviewError::HunkChanged { .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), "prefix\nA\nb\nc\n");

        // Reverting the disk to the snapshot makes the old index stale too.
        fs::write(&path, "a\nb\nc\n").unwrap();
        let stale_error = review.accept_hunk(&path, 0).unwrap_err();
        assert!(matches!(stale_error, ReviewError::HunkChanged { .. }));
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "a\nb\nc\n"
        );
    }

    #[test]
    fn accept_hunk_matches_hunk_identity_when_indices_shift() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("shift.txt");
        fs::write(&path, "a\nb\nc\nd\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();

        fs::write(&path, "A\nb\nC\nd\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(review.hunks(&path).unwrap().len(), 2);

        // The first hunk disappears, so the second hunk moves to index 0.
        fs::write(&path, "a\nb\nC\nd\n").unwrap();
        let updated = review.accept_hunk(&path, 1).unwrap();
        assert!(updated.is_clean());
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "a\nb\nC\nd\n"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\nC\nd\n");
    }

    #[test]
    fn refresh_paths_clears_deleted_files_and_preserves_unreadable_baselines() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("gone.txt");
        fs::write(&path, "base\n").unwrap();
        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();
        fs::write(&path, "changed\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(review.hunks(&path).unwrap().len(), 1);

        fs::remove_file(&path).unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&path));
        assert!(refreshed.is_empty());
        assert!(review.file_review(&path).is_none());
        assert!(!review.baseline().contains(&normalize_key(&path)));
        assert!(review.pending_files().is_empty());

        let invalid = root.join("invalid.txt");
        fs::write(&invalid, "valid\n").unwrap();
        review.ensure_baseline(&invalid).unwrap();
        fs::write(&invalid, [0xff, 0xfe, 0xfc]).unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&invalid));
        assert!(refreshed.is_empty());
        assert!(review.file_review(&invalid).is_some());
        assert!(review.baseline().contains(&normalize_key(&invalid)));
        assert_eq!(
            review.baseline().get(&normalize_key(&invalid)).unwrap(),
            "valid\n"
        );

        fs::write(&invalid, "recovered\n").unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&invalid));
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].hunks.len(), 1);
        assert_eq!(
            review.baseline().get(&normalize_key(&invalid)).unwrap(),
            "valid\n"
        );
    }

    #[test]
    fn ensure_baseline_refreshes_cached_file_review_when_baseline_exists() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("cached.txt");
        fs::write(&path, "base\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        let first = review.ensure_baseline(&path).unwrap();
        assert!(first.is_clean());

        fs::write(&path, "changed\n").unwrap();
        let second = review.ensure_baseline(&path).unwrap();
        assert_eq!(second.hunks.len(), 1);
        assert_eq!(review.file_review(&path).unwrap().hunks, second.hunks);
        assert_eq!(review.pending_files(), vec![normalize_key(&path)]);
    }

    #[test]
    fn refresh_paths_removes_nested_tracked_files_under_deleted_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let directory = root.join("dir");
        let nested_dir = directory.join("sub");
        fs::create_dir_all(&nested_dir).unwrap();
        let nested = nested_dir.join("a.txt");
        let sibling = root.join("sibling.txt");
        fs::write(&nested, "a\n").unwrap();
        fs::write(&sibling, "s\n").unwrap();
        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&nested).unwrap();
        review.ensure_baseline(&sibling).unwrap();
        fs::write(&nested, "a changed\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&nested));
        assert_eq!(review.hunks(&nested).unwrap().len(), 1);

        fs::remove_dir_all(&directory).unwrap();
        let refreshed = review.refresh_paths(std::slice::from_ref(&directory));
        assert!(refreshed.is_empty());
        assert!(review.file_review(&nested).is_none());
        assert!(!review.baseline().contains(&normalize_key(&nested)));
        assert!(review.pending_files().is_empty());
        assert!(review.file_review(&sibling).is_some());
        assert!(review.baseline().contains(&normalize_key(&sibling)));
    }

    #[test]
    fn reject_all_rejects_concurrent_disk_modification() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("file.txt");
        fs::write(&path, "base\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();
        fs::write(&path, "changed\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));

        fs::write(&path, "concurrent\n").unwrap();
        let error = review.reject_all(&path).unwrap_err();
        assert!(matches!(error, ReviewError::HunkChanged { .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), "concurrent\n");
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "base\n"
        );
        assert_eq!(review.hunks(&path).unwrap().len(), 1);
    }

    #[test]
    fn write_normalized_file_validates_expected_content_and_cleans_up() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("atomic.txt");
        fs::write(&path, "actual\n").unwrap();

        let error =
            write_normalized_file(&path, "expected\n", "new\n", LineEnding::Lf, 3).unwrap_err();
        assert!(matches!(error, ReviewError::HunkChanged { index: 3, .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), "actual\n");
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);

        write_normalized_file(&path, "actual\n", "new\n", LineEnding::CrLf, 0).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new\r\n");
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);

        let directory = root.join("dir");
        fs::create_dir(&directory).unwrap();
        let error = write_normalized_file(&directory, "", "new\n", LineEnding::Lf, 0).unwrap_err();
        assert!(matches!(error, ReviewError::Read { .. }));
        assert!(directory.is_dir());
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }

    #[test]
    fn closed_files_are_not_reseeded_and_interactive_skips_unopened_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo_with_file(root, "tracked.rs", "orig\n");
        let path = root.join("tracked.rs");

        let mut passive = engine(root, ReviewMode::Passive, BaselineStrategy::OnAiActive);
        passive.ensure_baseline(&path).unwrap();
        passive.forget_file(&path);
        assert!(!passive.baseline().contains(&normalize_key(&path)));

        fs::write(&path, "changed\n").unwrap();
        let refreshed = passive.refresh_paths(std::slice::from_ref(&path));
        assert!(refreshed.is_empty());
        assert!(passive.file_review(&path).is_none());
        assert!(!passive.baseline().contains(&normalize_key(&path)));

        // Reopening clears the closed mark and tracks the file again.
        passive.ensure_baseline(&path).unwrap();
        assert!(passive.baseline().contains(&normalize_key(&path)));

        let mut interactive = engine(root, ReviewMode::Interactive, BaselineStrategy::OnAiActive);
        let refreshed = interactive.refresh_paths(std::slice::from_ref(&path));
        assert!(refreshed.is_empty());
        assert!(interactive.file_review(&path).is_none());
        assert!(!interactive.baseline().contains(&normalize_key(&path)));
    }

    #[test]
    fn refresh_paths_local_report_matches_compat_wrappers_and_reports_no_errors_normally() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("normal.txt");
        fs::write(&path, "base\n").unwrap();
        let mut review = engine(root, ReviewMode::Interactive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();

        fs::write(&path, "changed\n").unwrap();
        let (reported, errors) = review.refresh_paths_local_report(std::slice::from_ref(&path));
        assert!(errors.is_empty());
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].hunks.len(), 1);

        let local = review.refresh_paths_local(std::slice::from_ref(&path));
        assert_eq!(local, reported);
        let legacy = review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(legacy, reported);
    }

    #[test]
    fn refresh_paths_local_report_returns_temporary_errors_and_preserves_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("invalid.txt");
        fs::write(&path, "base\n").unwrap();
        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&path).unwrap();

        fs::write(&path, "changed\n").unwrap();
        review.refresh_paths(std::slice::from_ref(&path));
        assert_eq!(review.hunks(&path).unwrap().len(), 1);

        fs::write(&path, [0xff, 0xfe, 0xfc]).unwrap();
        let (refreshed, errors) = review.refresh_paths_local_report(std::slice::from_ref(&path));
        assert!(refreshed.is_empty());
        assert_eq!(
            errors,
            vec![ReviewError::InvalidUtf8 {
                path: normalize_key(&path)
            }]
        );
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "base\n"
        );
        assert_eq!(review.hunks(&path).unwrap().len(), 1);
        assert!(review.file_review(&path).is_some());

        // Repeated reports deduplicate identical errors for the same path.
        let (_, repeated) = review.refresh_paths_local_report(std::slice::from_ref(&path));
        assert_eq!(repeated, errors);

        fs::write(&path, "recovered\n").unwrap();
        let (refreshed, errors) = review.refresh_paths_local_report(std::slice::from_ref(&path));
        assert!(errors.is_empty());
        assert_eq!(refreshed.len(), 1);
        assert_eq!(
            review.baseline().get(&normalize_key(&path)).unwrap(),
            "base\n"
        );
    }

    #[test]
    fn refresh_paths_local_report_ignores_deleted_files_and_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("gone.txt");
        let directory = root.join("dir");
        let nested = directory.join("nested.txt");
        fs::create_dir_all(&directory).unwrap();
        fs::write(&file, "a\n").unwrap();
        fs::write(&nested, "b\n").unwrap();
        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnOpen);
        review.ensure_baseline(&file).unwrap();
        review.ensure_baseline(&nested).unwrap();

        fs::remove_file(&file).unwrap();
        let (refreshed, errors) = review.refresh_paths_local_report(std::slice::from_ref(&file));
        assert!(refreshed.is_empty());
        assert!(errors.is_empty());
        assert!(review.file_review(&file).is_none());
        assert!(!review.baseline().contains(&normalize_key(&file)));

        fs::remove_dir_all(&directory).unwrap();
        let (refreshed, errors) =
            review.refresh_paths_local_report(std::slice::from_ref(&directory));
        assert!(refreshed.is_empty());
        assert!(errors.is_empty());
        assert!(review.file_review(&nested).is_none());
        assert!(!review.baseline().contains(&normalize_key(&nested)));
        assert!(review.pending_files().is_empty());
    }

    #[test]
    fn refresh_paths_local_report_collects_passive_seeding_read_errors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo_with_file(root, "tracked.rs", "orig\n");
        let path = root.join("tracked.rs");
        fs::write(&path, [0xff, 0xfe, 0xfc]).unwrap();

        let mut review = engine(root, ReviewMode::Passive, BaselineStrategy::OnAiActive);
        let (refreshed, errors) = review.refresh_paths_local_report(std::slice::from_ref(&path));
        assert!(refreshed.is_empty());
        assert_eq!(
            errors,
            vec![ReviewError::InvalidUtf8 {
                path: normalize_key(&path)
            }]
        );
        assert!(!review.baseline().contains(&normalize_key(&path)));
        assert!(review.file_review(&path).is_none());
    }
}
