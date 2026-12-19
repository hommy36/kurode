//! Source-control (Git working tree/index/commit/branch/conflict) helpers.
//!
//! All returned paths are worktree-relative with `/` separators.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use git2::{
    BranchType, Index, IndexAddOption, IndexEntry, IndexTime, Oid, Repository, Status,
    StatusOptions,
};
use thiserror::Error;

use kurode_core::document::normalize_newlines;

use crate::diff::{Hunk, diff_hunks};
use crate::git::normalize_path_key;

/// Errors produced by [`ScmRepository`] operations.
#[derive(Debug, Error)]
pub enum ScmError {
    #[error("not a git repository")]
    NotARepository,
    #[error("git error: {0}")]
    Git(#[from] git2::Error),
    #[error("path not found: {}", path.display())]
    PathNotFound { path: PathBuf },
    #[error("path is not a file: {}", path.display())]
    PathNotAFile { path: PathBuf },
    #[error("path is outside the repository workdir: {}", path.display())]
    PathOutsideWorkdir { path: PathBuf },
    #[error("commit message must not be empty")]
    EmptyCommitMessage,
    #[error("no staged changes to commit")]
    EmptyStagedChanges,
    #[error("git user signature is not configured")]
    MissingSignature,
    #[error("invalid branch name: {0}")]
    InvalidBranchName(String),
    #[error("no conflict for path: {}", path.display())]
    ConflictNotFound { path: PathBuf },
    #[error("binary or non-UTF-8 file cannot be shown as a text diff: {}", path.display())]
    NonText { path: PathBuf },
    #[error("failed to read {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Kind of change for a staged, unstaged, untracked or conflicted file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScmChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    TypeChanged,
    Untracked,
    Conflicted,
}

/// One changed file entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmFileChange {
    pub path: PathBuf,
    pub status: ScmChangeKind,
}

impl ScmChangeKind {
    /// Short one-character status badge used by Explorer and SCM views.
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::TypeChanged => "T",
            Self::Untracked => "U",
            Self::Conflicted => "!",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Modified => "Modified",
            Self::Deleted => "Deleted",
            Self::Renamed => "Renamed",
            Self::TypeChanged => "Type changed",
            Self::Untracked => "Untracked",
            Self::Conflicted => "Conflicted",
        }
    }
}

/// Grouping used by the Source Control sidebar and keyboard navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScmGroup {
    Conflicts,
    Staged,
    Changes,
    Untracked,
}

impl ScmGroup {
    pub fn title(self) -> &'static str {
        match self {
            Self::Conflicts => "MERGE CHANGES",
            Self::Staged => "STAGED CHANGES",
            Self::Changes => "CHANGES",
            Self::Untracked => "UNTRACKED",
        }
    }

    pub fn is_staged(self) -> bool {
        matches!(self, Self::Staged)
    }
}

/// One flattened status entry in the canonical sidebar order:
/// conflicts, staged, changes, untracked.
#[derive(Debug, Clone, Copy)]
pub struct ScmStatusEntry<'a> {
    pub group: ScmGroup,
    pub change: &'a ScmFileChange,
}

impl ScmStatus {
    /// Flattened entries in the canonical UI order. Both the renderer and
    /// keyboard/mouse handlers use this order for selection indices.
    pub fn grouped_entries(&self) -> Vec<ScmStatusEntry<'_>> {
        let mut entries = Vec::with_capacity(
            self.conflicted.len() + self.staged.len() + self.unstaged.len() + self.untracked.len(),
        );
        for change in &self.conflicted {
            entries.push(ScmStatusEntry {
                group: ScmGroup::Conflicts,
                change,
            });
        }
        for change in &self.staged {
            entries.push(ScmStatusEntry {
                group: ScmGroup::Staged,
                change,
            });
        }
        for change in &self.unstaged {
            entries.push(ScmStatusEntry {
                group: ScmGroup::Changes,
                change,
            });
        }
        for change in &self.untracked {
            entries.push(ScmStatusEntry {
                group: ScmGroup::Untracked,
                change,
            });
        }
        entries
    }

    /// Total number of changed files across every group.
    pub fn change_count(&self) -> usize {
        self.conflicted.len() + self.staged.len() + self.unstaged.len() + self.untracked.len()
    }
}

/// Repository status split into index, worktree, untracked and conflict lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScmStatus {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub staged: Vec<ScmFileChange>,
    pub unstaged: Vec<ScmFileChange>,
    pub untracked: Vec<ScmFileChange>,
    pub conflicted: Vec<ScmFileChange>,
}

/// Line-level text diff between two Git stages for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmFileDiff {
    /// Label of the left/old side (e.g. `HEAD`, `Index`, `Ours`, `Empty`).
    pub old_label: &'static str,
    /// Label of the right/new side (e.g. `Index`, `Working Tree`).
    pub new_label: &'static str,
    pub hunks: Vec<Hunk>,
    /// Right-side text used for diff display (normalized LF).
    pub new_text: String,
}

/// Committed revision summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmCommit {
    pub oid: String,
    pub summary: String,
}

/// Local branch descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmBranch {
    pub name: String,
    pub is_current: bool,
}

/// Path with an unresolved merge conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmConflict {
    pub path: PathBuf,
}

/// Text contents of the three merge stages for a conflicted path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScmConflictStages {
    pub base: Option<String>,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

/// Git repository handle for SCM operations.
pub struct ScmRepository {
    repo: Repository,
    workdir: PathBuf,
}

impl ScmRepository {
    pub fn open(root: &Path) -> Result<Self, ScmError> {
        let repo = Repository::open(root)?;
        Self::from_repo(repo)
    }

    pub fn discover(start: &Path) -> Option<Self> {
        let repo = Repository::discover(start).ok()?;
        Self::from_repo(repo).ok()
    }

    fn from_repo(repo: Repository) -> Result<Self, ScmError> {
        let workdir = repo
            .workdir()
            .ok_or(ScmError::NotARepository)?
            .to_path_buf();
        Ok(Self { repo, workdir })
    }

    pub fn root(&self) -> &Path {
        &self.workdir
    }

    pub fn status(&self) -> Result<ScmStatus, ScmError> {
        let mut options = StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false)
            .renames_head_to_index(true)
            .renames_index_to_workdir(true);
        let statuses = self.repo.statuses(Some(&mut options))?;
        let mut status = ScmStatus {
            branch: self.current_branch(),
            upstream: None,
            ahead: 0,
            behind: 0,
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            conflicted: Vec::new(),
        };
        for entry in statuses.iter() {
            let raw_path = entry.path_bytes();
            if raw_path.is_empty() {
                continue;
            }
            let base_path = git_path_from_bytes(raw_path);
            let raw = entry.status();
            let staged_path = if raw.contains(Status::INDEX_RENAMED) {
                entry
                    .head_to_index()
                    .and_then(|delta| delta.new_file().path_bytes())
                    .map(git_path_from_bytes)
                    .unwrap_or_else(|| base_path.clone())
            } else {
                base_path.clone()
            };
            let worktree_path = match entry.index_to_workdir() {
                Some(delta) if raw.contains(Status::WT_RENAMED) => delta
                    .new_file()
                    .path_bytes()
                    .map(git_path_from_bytes)
                    .unwrap_or_else(|| base_path.clone()),
                Some(delta) => delta
                    .old_file()
                    .path_bytes()
                    .map(git_path_from_bytes)
                    .unwrap_or_else(|| base_path.clone()),
                None => base_path.clone(),
            };
            if raw.contains(Status::CONFLICTED) {
                status.conflicted.push(ScmFileChange {
                    path: base_path,
                    status: ScmChangeKind::Conflicted,
                });
                continue;
            }
            if let Some(kind) = index_change_kind(raw) {
                status.staged.push(ScmFileChange {
                    path: staged_path,
                    status: kind,
                });
            }
            if raw.contains(Status::WT_NEW) {
                status.untracked.push(ScmFileChange {
                    path: worktree_path,
                    status: ScmChangeKind::Untracked,
                });
            } else if let Some(kind) = worktree_change_kind(raw) {
                status.unstaged.push(ScmFileChange {
                    path: worktree_path,
                    status: kind,
                });
            }
        }
        status.staged.sort_by(|a, b| a.path.cmp(&b.path));
        status.unstaged.sort_by(|a, b| a.path.cmp(&b.path));
        status.untracked.sort_by(|a, b| a.path.cmp(&b.path));
        status.conflicted.sort_by(|a, b| a.path.cmp(&b.path));
        if let Some(branch_name) = status.branch.clone()
            && let Ok(branch) = self.repo.find_branch(&branch_name, BranchType::Local)
            && let Ok(upstream) = branch.upstream()
        {
            status.upstream = upstream.name().ok().flatten().map(str::to_owned);
            if let (Some(local), Some(remote)) = (branch.get().target(), upstream.get().target())
                && let Ok((ahead, behind)) = self.repo.graph_ahead_behind(local, remote)
            {
                status.ahead = ahead as u32;
                status.behind = behind as u32;
            }
        }
        Ok(status)
    }

    fn current_branch(&self) -> Option<String> {
        if let Ok(head) = self.repo.head() {
            return head.shorthand().map(str::to_owned);
        }
        self.repo.find_reference("HEAD").ok().and_then(|reference| {
            reference.symbolic_target().map(|target| {
                target
                    .strip_prefix("refs/heads/")
                    .unwrap_or(target)
                    .to_owned()
            })
        })
    }

    fn with_index<T>(
        &self,
        operation: impl FnOnce(&mut Index) -> Result<T, ScmError>,
    ) -> Result<T, ScmError> {
        let mut index = self.repo.index()?;
        index.read(true)?;
        match operation(&mut index) {
            Ok(value) => Ok(value),
            Err(error) => {
                let _ = index.read(true);
                Err(error)
            }
        }
    }

    fn rename_pairs(
        &self,
        staged: bool,
        worktree: bool,
    ) -> Result<Vec<(PathBuf, PathBuf)>, ScmError> {
        let mut options = StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false)
            .renames_head_to_index(staged)
            .renames_index_to_workdir(worktree);
        let statuses = self.repo.statuses(Some(&mut options))?;
        let mut pairs = Vec::new();
        for entry in statuses.iter() {
            let raw = entry.status();
            if staged
                && raw.contains(Status::INDEX_RENAMED)
                && let Some(delta) = entry.head_to_index()
                && let (Some(old), Some(new)) =
                    (delta.old_file().path_bytes(), delta.new_file().path_bytes())
            {
                pairs.push((git_path_from_bytes(old), git_path_from_bytes(new)));
            }
            if worktree
                && raw.contains(Status::WT_RENAMED)
                && let Some(delta) = entry.index_to_workdir()
                && let (Some(old), Some(new)) =
                    (delta.old_file().path_bytes(), delta.new_file().path_bytes())
            {
                pairs.push((git_path_from_bytes(old), git_path_from_bytes(new)));
            }
        }
        Ok(pairs)
    }

    fn rename_old_for(pairs: &[(PathBuf, PathBuf)], new: &Path) -> Option<PathBuf> {
        let key = normalize_path_key(new);
        pairs
            .iter()
            .find(|(_, candidate)| normalize_path_key(candidate) == key)
            .map(|(old, _)| old.clone())
    }

    pub fn stage(&self, paths: &[PathBuf]) -> Result<(), ScmError> {
        let resolved = self.resolve_many(paths, true)?;
        let renames = self.rename_pairs(false, true)?;
        let mut to_add = Vec::new();
        let mut to_remove = Vec::new();
        for relative in &resolved {
            let absolute = self.workdir.join(relative);
            match std::fs::symlink_metadata(&absolute) {
                Ok(metadata) => {
                    if metadata.is_dir() {
                        return Err(ScmError::PathNotAFile {
                            path: relative.clone(),
                        });
                    }
                    to_add.push(relative.clone());
                    if let Some(old) = Self::rename_old_for(&renames, relative)
                        && !paths_equal(&old, relative)
                    {
                        to_remove.push(old);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    to_remove.push(relative.clone());
                    if let Some(old) = Self::rename_old_for(&renames, relative)
                        && !paths_equal(&old, relative)
                    {
                        to_remove.push(old);
                    }
                }
                Err(source) => {
                    return Err(ScmError::Io {
                        path: absolute,
                        source,
                    });
                }
            }
        }
        dedup_paths(&mut to_add);
        dedup_paths(&mut to_remove);
        to_remove.retain(|path| !to_add.iter().any(|added| paths_equal(added, path)));
        self.with_index(|index| {
            for relative in &to_remove {
                if index_has_path(index, relative) {
                    index.remove_path(relative)?;
                }
            }
            for relative in &to_add {
                index.add_path(relative)?;
            }
            index.write()?;
            Ok(())
        })
    }

    pub fn stage_all(&self) -> Result<(), ScmError> {
        self.with_index(|index| {
            index.add_all(["*"], IndexAddOption::DEFAULT, None)?;
            let mut missing = Vec::new();
            for entry in index.iter() {
                if entry.flags & 0x3000 != 0 {
                    continue;
                }
                let relative = git_path_from_bytes(&entry.path);
                match std::fs::symlink_metadata(self.workdir.join(&relative)) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing.push(relative);
                    }
                    Err(_) => {}
                }
            }
            dedup_paths(&mut missing);
            for relative in missing {
                if index_has_path(index, &relative) {
                    index.remove_path(&relative)?;
                }
            }
            index.write()?;
            Ok(())
        })
    }

    pub fn unstage(&self, paths: &[PathBuf]) -> Result<(), ScmError> {
        let mut resolved = self.resolve_many(paths, true)?;
        let head = self.repo.head().ok();
        if head.is_some() {
            let renames = self.rename_pairs(true, false)?;
            let mut extra = Vec::new();
            for (old, new) in renames {
                let new_requested = resolved.iter().any(|relative| paths_equal(relative, &new));
                let old_requested = resolved.iter().any(|relative| paths_equal(relative, &old))
                    || extra.iter().any(|p: &PathBuf| paths_equal(p, &old));
                if new_requested && !old_requested {
                    extra.push(old);
                }
            }
            resolved.extend(extra);
            dedup_paths(&mut resolved);
        }
        self.with_index(|index| {
            if let Some(head) = &head {
                let tree = head.peel_to_tree()?;
                for relative in &resolved {
                    let head_path = find_tree_path(&self.repo, &tree, relative);
                    remove_index_path(index, relative)?;
                    if let Some(head_path) = head_path {
                        if !paths_equal(&head_path, relative) {
                            remove_index_path(index, &head_path)?;
                        }
                        let entry = tree.get_path(&head_path)?;
                        let index_entry = IndexEntry {
                            ctime: IndexTime::new(0, 0),
                            mtime: IndexTime::new(0, 0),
                            dev: 0,
                            ino: 0,
                            mode: entry.filemode() as u32,
                            uid: 0,
                            gid: 0,
                            file_size: 0,
                            id: entry.id(),
                            flags: 0,
                            flags_extended: 0,
                            path: path_to_git_bytes(&head_path),
                        };
                        index.add(&index_entry)?;
                    }
                }
            } else {
                for relative in &resolved {
                    remove_index_path(index, relative)?;
                }
            }
            index.write()?;
            Ok(())
        })
    }

    fn merge_head_oids(&self) -> Result<Vec<Oid>, ScmError> {
        let path = self.repo.path().join("MERGE_HEAD");
        let mut oids = Vec::new();
        match std::fs::read_to_string(&path) {
            Ok(contents) => {
                for line in contents.lines() {
                    if let Ok(oid) = Oid::from_str(line.trim()) {
                        oids.push(oid);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(ScmError::Io { path, source }),
        }
        if oids.is_empty()
            && self.repo.state() == git2::RepositoryState::Merge
            && let Ok(oid) = self.repo.refname_to_id("MERGE_HEAD")
        {
            oids.push(oid);
        }
        Ok(oids)
    }

    pub fn commit(&self, message: &str) -> Result<ScmCommit, ScmError> {
        let cleaned = message.trim();
        if cleaned.is_empty() {
            return Err(ScmError::EmptyCommitMessage);
        }
        let signature = self.repo.signature();
        self.commit_with_signature(cleaned, signature)
    }

    fn commit_with_signature(
        &self,
        cleaned: &str,
        signature: Result<git2::Signature<'static>, git2::Error>,
    ) -> Result<ScmCommit, ScmError> {
        let signature = signature.map_err(|_| ScmError::MissingSignature)?;
        let merge_oids = self.merge_head_oids()?;
        let merging = !merge_oids.is_empty() || self.repo.state() == git2::RepositoryState::Merge;
        self.with_index(|index| {
            let tree_id = index.write_tree()?;
            let tree = self.repo.find_tree(tree_id)?;
            let head_commit = match self.repo.head() {
                Ok(head) => {
                    let commit = head.peel_to_commit()?;
                    if !merging && commit.tree_id() == tree_id {
                        return Err(ScmError::EmptyStagedChanges);
                    }
                    Some(commit)
                }
                Err(_) => {
                    if index.is_empty() {
                        return Err(ScmError::EmptyStagedChanges);
                    }
                    None
                }
            };
            let mut parent_commits: Vec<git2::Commit<'_>> = Vec::new();
            if let Some(commit) = head_commit {
                parent_commits.push(commit);
            }
            for oid in &merge_oids {
                if parent_commits.iter().any(|commit| commit.id() == *oid) {
                    continue;
                }
                parent_commits.push(self.repo.find_commit(*oid)?);
            }
            let parents: Vec<&git2::Commit<'_>> = parent_commits.iter().collect();
            let oid = self.repo.commit(
                Some("HEAD"),
                &signature,
                &signature,
                cleaned,
                &tree,
                &parents,
            )?;
            if merging && let Err(error) = self.repo.cleanup_state() {
                for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE"] {
                    let _ = std::fs::remove_file(self.repo.path().join(name));
                }
                if self.repo.state() != git2::RepositoryState::Clean {
                    return Err(error.into());
                }
            }
            let summary = cleaned.lines().next().unwrap_or("").trim().to_owned();
            Ok(ScmCommit {
                oid: oid.to_string(),
                summary,
            })
        })
    }

    pub fn head_summary(&self) -> Result<Option<ScmCommit>, ScmError> {
        let Ok(head) = self.repo.head() else {
            return Ok(None);
        };
        let commit = head.peel_to_commit()?;
        Ok(Some(ScmCommit {
            oid: commit.id().to_string(),
            summary: commit.summary().unwrap_or("").to_owned(),
        }))
    }

    pub fn create_branch(&self, name: &str) -> Result<ScmBranch, ScmError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ScmError::InvalidBranchName(name.to_owned()));
        }
        let commit = self.repo.head()?.peel_to_commit()?;
        self.repo.branch(name, &commit, false)?;
        Ok(ScmBranch {
            name: name.to_owned(),
            is_current: false,
        })
    }

    pub fn branches(&self) -> Result<Vec<ScmBranch>, ScmError> {
        let mut branches = Vec::new();
        for entry in self.repo.branches(Some(BranchType::Local))? {
            let (branch, _) = entry?;
            let Some(name) = branch.name()? else {
                continue;
            };
            branches.push(ScmBranch {
                name: name.to_owned(),
                is_current: branch.is_head(),
            });
        }
        branches.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(branches)
    }

    pub fn checkout_branch(&self, name: &str) -> Result<(), ScmError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ScmError::InvalidBranchName(name.to_owned()));
        }
        let refname = format!("refs/heads/{name}");
        let reference = self.repo.find_reference(&refname)?;
        let commit = reference.peel_to_commit()?;
        let tree = commit.tree()?;
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.safe();
        self.repo
            .checkout_tree(tree.as_object(), Some(&mut checkout))?;
        self.repo.set_head(&refname)?;
        Ok(())
    }

    pub fn conflicts(&self) -> Result<Vec<ScmConflict>, ScmError> {
        let mut index = self.repo.index()?;
        index.read(true)?;
        let mut paths = BTreeSet::new();
        for conflict in index.conflicts()? {
            let conflict = conflict?;
            let entry = conflict
                .our
                .as_ref()
                .or(conflict.their.as_ref())
                .or(conflict.ancestor.as_ref());
            if let Some(entry) = entry {
                paths.insert(git_path_from_bytes(&entry.path));
            }
        }
        Ok(paths.into_iter().map(|path| ScmConflict { path }).collect())
    }

    pub fn conflict_stages(&self, path: &Path) -> Result<ScmConflictStages, ScmError> {
        let relative = self.resolve_path(path)?;
        let wanted = normalize_path_key(&relative);
        let mut index = self.repo.index()?;
        index.read(true)?;
        for conflict in index.conflicts()? {
            let conflict = conflict?;
            let entry_path = conflict
                .our
                .as_ref()
                .or(conflict.their.as_ref())
                .or(conflict.ancestor.as_ref())
                .map(|entry| git_path_from_bytes(&entry.path));
            let matches = entry_path
                .as_ref()
                .is_some_and(|entry_path| normalize_path_key(entry_path) == wanted);
            if !matches {
                continue;
            }
            return Ok(ScmConflictStages {
                base: self.stage_text(conflict.ancestor.as_ref(), path)?,
                ours: self.stage_text(conflict.our.as_ref(), path)?,
                theirs: self.stage_text(conflict.their.as_ref(), path)?,
            });
        }
        Err(ScmError::ConflictNotFound {
            path: path.to_path_buf(),
        })
    }

    fn stage_text(
        &self,
        entry: Option<&git2::IndexEntry>,
        path: &Path,
    ) -> Result<Option<String>, ScmError> {
        let Some(entry) = entry else {
            return Ok(None);
        };
        let blob = self.repo.find_blob(entry.id)?;
        self.blob_text(&blob, path).map(Some)
    }

    /// HEAD version of `path` as normalized LF text, or `None` when the file
    /// is not present in HEAD (new/untracked or unborn repository). Binary or
    /// non-UTF-8 content is reported as [`ScmError::NonText`].
    pub fn head_file_text(&self, path: &Path) -> Result<Option<String>, ScmError> {
        let relative = self.resolve_path(path)?;
        let Ok(head) = self.repo.head() else {
            return Ok(None);
        };
        let tree = head.peel_to_tree()?;
        let entry = find_tree_path(&self.repo, &tree, &relative)
            .and_then(|resolved| tree.get_path(&resolved).ok());
        let Some(entry) = entry else {
            return Ok(None);
        };
        let object = entry.to_object(&self.repo)?;
        let Ok(blob) = object.peel_to_blob() else {
            return Ok(None);
        };
        self.blob_text(&blob, path).map(Some)
    }

    /// Staged (index) version of `path` as normalized LF text, or `None` when
    /// the path has no index entry. Looks up stage 0 first, then falls back to
    /// merge stages 2 (ours), 1 (base) and 3 (theirs). Binary or non-UTF-8
    /// content is reported as [`ScmError::NonText`].
    pub fn index_file_text(&self, path: &Path) -> Result<Option<String>, ScmError> {
        let relative = self.resolve_path(path)?;
        let mut index = self.repo.index()?;
        index.read(true)?;
        for stage in [0, 2, 1, 3] {
            if let Some(entry) = find_index_entry(&index, &relative, stage) {
                let blob = self.repo.find_blob(entry.id)?;
                return self.blob_text(&blob, path).map(Some);
            }
        }
        Ok(None)
    }

    /// Working-tree version of `path` as normalized LF text, or `None` when
    /// the file is absent (deleted/not created yet). Symbolic links are read
    /// as the link target string itself (Git blob semantics) instead of
    /// following the link.
    pub fn working_tree_text(&self, path: &Path) -> Result<Option<String>, ScmError> {
        let relative = self.resolve_path(path)?;
        let absolute = self.workdir.join(&relative);
        let metadata = match std::fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ScmError::Io {
                    path: absolute,
                    source,
                });
            }
        };
        if metadata.file_type().is_symlink() {
            let target = match std::fs::read_link(&absolute) {
                Ok(target) => target,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(source) => {
                    return Err(ScmError::Io {
                        path: absolute,
                        source,
                    });
                }
            };
            let bytes = os_path_bytes(&target);
            if bytes.contains(&0) {
                return Err(ScmError::NonText {
                    path: path.to_path_buf(),
                });
            }
            let raw = String::from_utf8(bytes).map_err(|_| ScmError::NonText {
                path: path.to_path_buf(),
            })?;
            return Ok(Some(normalize_newlines(&raw).0));
        }
        match std::fs::read(&absolute) {
            Ok(bytes) => {
                if bytes.contains(&0) {
                    return Err(ScmError::NonText {
                        path: path.to_path_buf(),
                    });
                }
                let raw = String::from_utf8(bytes).map_err(|_| ScmError::NonText {
                    path: path.to_path_buf(),
                })?;
                Ok(Some(normalize_newlines(&raw).0))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(ScmError::Io {
                path: absolute,
                source,
            }),
        }
    }

    /// Compute the text diff for one entry in `group`:
    /// - Staged: HEAD ↔ Index (renames use the old path as the HEAD baseline)
    /// - Changes: Index ↔ Working Tree (renames use the old path as baseline)
    /// - Untracked: Empty ↔ Working Tree
    /// - Conflicts: Ours (Index stage 2 only) ↔ Working Tree
    pub fn file_diff(&self, path: &Path, group: ScmGroup) -> Result<ScmFileDiff, ScmError> {
        let resolved = self.resolve_path(path)?;
        let (old_label, new_label, old_text, new_text) = match group {
            ScmGroup::Conflicts => (
                "Ours",
                "Working Tree",
                self.conflict_ours_text(&resolved, path)?,
                self.working_tree_text(path)?,
            ),
            ScmGroup::Staged => {
                let old_path = self
                    .rename_pairs(true, false)?
                    .into_iter()
                    .find(|(_, new)| paths_equal(new, &resolved))
                    .map(|(old, _)| old)
                    .unwrap_or_else(|| resolved.clone());
                (
                    "HEAD",
                    "Index",
                    self.head_file_text(&old_path)?,
                    self.index_file_text(path)?,
                )
            }
            ScmGroup::Changes => {
                let old_path = self
                    .rename_pairs(false, true)?
                    .into_iter()
                    .find(|(_, new)| paths_equal(new, &resolved))
                    .map(|(old, _)| old)
                    .unwrap_or_else(|| resolved.clone());
                (
                    "Index",
                    "Working Tree",
                    self.index_file_text(&old_path)?,
                    self.working_tree_text(path)?,
                )
            }
            ScmGroup::Untracked => ("Empty", "Working Tree", None, self.working_tree_text(path)?),
        };
        let old_text = old_text.unwrap_or_default();
        let new_text = new_text.unwrap_or_default();
        let hunks = diff_hunks(&old_text, &new_text);
        Ok(ScmFileDiff {
            old_label,
            new_label,
            hunks,
            new_text,
        })
    }

    fn conflict_ours_text(
        &self,
        relative: &Path,
        display_path: &Path,
    ) -> Result<Option<String>, ScmError> {
        let mut index = self.repo.index()?;
        index.read(true)?;
        let Some(entry) = find_index_entry(&index, relative, 2) else {
            return Ok(None);
        };
        let blob = self.repo.find_blob(entry.id)?;
        self.blob_text(&blob, display_path).map(Some)
    }

    fn blob_text(&self, blob: &git2::Blob<'_>, path: &Path) -> Result<String, ScmError> {
        if blob.is_binary() {
            return Err(ScmError::NonText {
                path: path.to_path_buf(),
            });
        }
        let raw = String::from_utf8(blob.content().to_vec()).map_err(|_| ScmError::NonText {
            path: path.to_path_buf(),
        })?;
        Ok(normalize_newlines(&raw).0)
    }

    fn resolve_many(&self, paths: &[PathBuf], must_exist: bool) -> Result<Vec<PathBuf>, ScmError> {
        let mut resolved = Vec::with_capacity(paths.len());
        for path in paths {
            let relative = self.resolve_path(path)?;
            if must_exist && !self.is_known(&relative) {
                return Err(ScmError::PathNotFound { path: path.clone() });
            }
            if let Ok(metadata) = std::fs::symlink_metadata(self.workdir.join(&relative))
                && metadata.is_dir()
            {
                return Err(ScmError::PathNotAFile { path: path.clone() });
            }
            resolved.push(relative);
        }
        Ok(resolved)
    }

    fn resolve_path(&self, path: &Path) -> Result<PathBuf, ScmError> {
        let outside = || ScmError::PathOutsideWorkdir {
            path: path.to_path_buf(),
        };
        if path.as_os_str().is_empty() {
            return Err(outside());
        }
        let relative = if path.is_absolute() {
            let cleaned = lexical_clean(path);
            let workdir = lexical_clean(&self.workdir);
            let key_path = normalize_path_key(&cleaned);
            let key_root = normalize_path_key(&workdir);
            if !key_path.starts_with(&key_root) || key_path == key_root {
                return Err(outside());
            }
            if let Ok(stripped) = cleaned.strip_prefix(&workdir) {
                stripped.to_path_buf()
            } else {
                let skip = workdir.components().count();
                cleaned.components().skip(skip).collect::<PathBuf>()
            }
        } else {
            let mut cleaned = PathBuf::new();
            for component in path.components() {
                match component {
                    Component::CurDir => {}
                    Component::Normal(name) => {
                        if is_git_dir_component(name) {
                            return Err(outside());
                        }
                        cleaned.push(name);
                    }
                    Component::ParentDir => {
                        if !cleaned.pop() {
                            return Err(outside());
                        }
                    }
                    Component::Prefix(_) | Component::RootDir => return Err(outside()),
                }
            }
            cleaned
        };
        if relative.as_os_str().is_empty()
            || relative.components().any(|component| match component {
                Component::Normal(name) => is_git_dir_component(name),
                _ => true,
            })
        {
            return Err(outside());
        }
        self.ensure_within_workdir(&relative, path)?;
        Ok(relative_with_slashes(&relative))
    }

    fn ensure_within_workdir(&self, relative: &Path, display: &Path) -> Result<(), ScmError> {
        let outside = || ScmError::PathOutsideWorkdir {
            path: display.to_path_buf(),
        };
        let Ok(canonical_workdir) = std::fs::canonicalize(&self.workdir) else {
            return Ok(());
        };
        let root_key = normalize_path_key(&canonical_workdir);
        let components: Vec<Component<'_>> = relative.components().collect();
        let mut prefix = PathBuf::new();
        for (index, component) in components.iter().enumerate() {
            let Component::Normal(name) = component else {
                return Err(outside());
            };
            prefix.push(name);
            let candidate = self.workdir.join(&prefix);
            let is_last = index + 1 == components.len();
            let metadata = match std::fs::symlink_metadata(&candidate) {
                Ok(metadata) => metadata,
                Err(_) => break,
            };
            if is_last && metadata.file_type().is_symlink() {
                continue;
            }
            match std::fs::canonicalize(&candidate) {
                Ok(real) => {
                    if !normalize_path_key(&real).starts_with(&root_key) {
                        return Err(outside());
                    }
                }
                Err(_) => {
                    if !is_last {
                        return Err(outside());
                    }
                }
            }
        }
        Ok(())
    }

    fn is_known(&self, relative: &Path) -> bool {
        if std::fs::symlink_metadata(self.workdir.join(relative)).is_ok() {
            return true;
        }
        let wanted = normalize_path_key(relative);
        if let Ok(mut index) = self.repo.index() {
            let _ = index.read(true);
            if index
                .iter()
                .any(|entry| normalize_path_key(&git_path_from_bytes(&entry.path)) == wanted)
            {
                return true;
            }
        }
        if let Ok(head) = self.repo.head()
            && let Ok(tree) = head.peel_to_tree()
            && find_tree_path(&self.repo, &tree, relative).is_some()
        {
            return true;
        }
        false
    }
}

fn find_tree_path(repo: &Repository, tree: &git2::Tree<'_>, relative: &Path) -> Option<PathBuf> {
    if tree.get_path(relative).is_ok() {
        return Some(relative.to_path_buf());
    }
    crate::git::resolve_tree_path(repo, tree, relative)
}

fn find_index_entry(index: &Index, relative: &Path, stage: i32) -> Option<IndexEntry> {
    if let Some(entry) = index.get_path(relative, stage) {
        return Some(entry);
    }
    let wanted = normalize_path_key(relative);
    let wanted_stage = (stage as u16) << 12;
    index.iter().find(|entry| {
        entry.flags & 0x3000 == wanted_stage
            && normalize_path_key(&git_path_from_bytes(&entry.path)) == wanted
    })
}

fn index_has_path(index: &Index, relative: &Path) -> bool {
    (0..=3).any(|stage| find_index_entry(index, relative, stage).is_some())
}

fn remove_index_path(index: &mut Index, relative: &Path) -> Result<(), ScmError> {
    if index_has_path(index, relative) {
        index.remove_path(relative)?;
    }
    Ok(())
}

fn dedup_paths(paths: &mut Vec<PathBuf>) {
    let mut seen = BTreeSet::new();
    paths.retain(|path| seen.insert(normalize_path_key(path)));
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    normalize_path_key(left) == normalize_path_key(right)
}

fn is_git_dir_component(name: &OsStr) -> bool {
    if cfg!(windows) {
        let text = name.to_string_lossy();
        let trimmed = text.trim_end_matches(['.', ' ']);
        trimmed.eq_ignore_ascii_case(".git")
    } else {
        name == OsStr::new(".git")
    }
}

fn git_path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn os_path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

fn path_to_git_bytes(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        if !out.is_empty() {
            out.push(b'/');
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            out.extend_from_slice(name.as_bytes());
        }
        #[cfg(not(unix))]
        {
            out.extend_from_slice(name.to_string_lossy().as_bytes());
        }
    }
    out
}

fn relative_with_slashes(relative: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        let mut out = PathBuf::new();
        for component in relative.components() {
            if let Component::Normal(name) = component {
                out.push(name);
            }
        }
        out
    }
    #[cfg(not(unix))]
    {
        let slash = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        PathBuf::from(slash)
    }
}

fn index_change_kind(status: Status) -> Option<ScmChangeKind> {
    if status.contains(Status::INDEX_RENAMED) {
        Some(ScmChangeKind::Renamed)
    } else if status.contains(Status::INDEX_NEW) {
        Some(ScmChangeKind::Added)
    } else if status.contains(Status::INDEX_DELETED) {
        Some(ScmChangeKind::Deleted)
    } else if status.contains(Status::INDEX_TYPECHANGE) {
        Some(ScmChangeKind::TypeChanged)
    } else if status.contains(Status::INDEX_MODIFIED) {
        Some(ScmChangeKind::Modified)
    } else {
        None
    }
}

fn worktree_change_kind(status: Status) -> Option<ScmChangeKind> {
    if status.contains(Status::WT_RENAMED) {
        Some(ScmChangeKind::Renamed)
    } else if status.contains(Status::WT_DELETED) {
        Some(ScmChangeKind::Deleted)
    } else if status.contains(Status::WT_TYPECHANGE) {
        Some(ScmChangeKind::TypeChanged)
    } else if status.contains(Status::WT_MODIFIED) {
        Some(ScmChangeKind::Modified)
    } else {
        None
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    #[cfg(not(windows))]
    {
        let mut has_base = false;
        let mut parts: Vec<PathBuf> = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => {
                    has_base = true;
                    parts.push(PathBuf::from(prefix.as_os_str()));
                }
                Component::RootDir => {
                    has_base = true;
                    parts.push(PathBuf::from(component.as_os_str()));
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    let can_pop = parts.last().is_some_and(|last| {
                        matches!(last.components().next(), Some(Component::Normal(_)))
                    });
                    if can_pop {
                        parts.pop();
                    } else if !has_base {
                        parts.push(PathBuf::from(".."));
                    }
                }
                Component::Normal(name) => parts.push(PathBuf::from(name)),
            }
        }
        let mut out = PathBuf::new();
        for part in parts {
            out.push(part);
        }
        out
    }
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        let stripped: std::borrow::Cow<'_, str> = if let Some(rest) = raw
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        {
            std::borrow::Cow::Owned(format!(r"\\{rest}"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            std::borrow::Cow::Borrowed(rest)
        } else {
            raw
        };
        let mut has_base = false;
        let mut parts: Vec<PathBuf> = Vec::new();
        for component in Path::new(stripped.as_ref()).components() {
            match component {
                Component::Prefix(prefix) => {
                    has_base = true;
                    parts.push(PathBuf::from(prefix.as_os_str()));
                }
                Component::RootDir => {
                    has_base = true;
                    parts.push(PathBuf::from(component.as_os_str()));
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    let can_pop = parts.last().is_some_and(|last| {
                        matches!(last.components().next(), Some(Component::Normal(_)))
                    });
                    if can_pop {
                        parts.pop();
                    } else if !has_base {
                        parts.push(PathBuf::from(".."));
                    }
                }
                Component::Normal(name) => parts.push(PathBuf::from(name)),
            }
        }
        let mut out = PathBuf::new();
        for part in parts {
            out.push(part);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Repository};

    use super::{ScmChangeKind, ScmError, ScmGroup, ScmRepository};

    fn init_repo(root: &Path) -> Repository {
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("master");
        let repo = Repository::init_opts(root, &options).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Kurode Test").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();
        drop(config);
        repo
    }

    fn commit_all(repo: &Repository, message: &str) -> git2::Oid {
        let mut index = repo.index().unwrap();
        index.add_all(["*"], IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = repo.signature().unwrap();
        let parents = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
        let parent_refs: Vec<_> = parents.iter().collect();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &parent_refs,
        )
        .unwrap()
    }

    fn initialized(root: &Path) -> ScmRepository {
        let repo = init_repo(root);
        fs::write(root.join("tracked.txt"), "base\n").unwrap();
        commit_all(&repo, "initial");
        ScmRepository::open(root).unwrap()
    }

    fn change(changes: &[super::ScmFileChange], path: &str) -> Option<ScmChangeKind> {
        changes
            .iter()
            .find(|change| change.path == Path::new(path))
            .map(|change| change.status)
    }

    #[test]
    fn non_repository_open_fails_and_discover_returns_none() {
        let temp = tempfile::tempdir().unwrap();
        assert!(ScmRepository::discover(temp.path()).is_none());
        assert!(ScmRepository::open(temp.path()).is_err());
    }

    #[test]
    fn discovers_from_nested_directory_and_reports_unborn_branch() {
        let temp = tempfile::tempdir().unwrap();
        let raw = init_repo(temp.path());
        let nested = temp.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let repo = ScmRepository::discover(&nested).unwrap();
        assert_eq!(repo.root(), raw.workdir().unwrap());
        assert!(repo.status().unwrap().branch.is_some());
        assert!(repo.head_summary().unwrap().is_none());
    }

    #[test]
    fn status_separates_untracked_modified_deleted_and_special_paths() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(temp.path().join("gone.txt"), "gone\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("add gone").unwrap();
        fs::write(temp.path().join("tracked.txt"), "changed\n").unwrap();
        fs::create_dir(temp.path().join("space dir")).unwrap();
        fs::write(temp.path().join("space dir/a b #.txt"), "new\n").unwrap();
        fs::remove_file(temp.path().join("gone.txt")).unwrap();

        let status = repo.status().unwrap();
        assert_eq!(status.branch.as_deref(), Some("master"));
        assert_eq!(
            change(&status.unstaged, "tracked.txt"),
            Some(ScmChangeKind::Modified)
        );
        assert_eq!(
            change(&status.unstaged, "gone.txt"),
            Some(ScmChangeKind::Deleted)
        );
        assert_eq!(
            change(&status.untracked, "space dir/a b #.txt"),
            Some(ScmChangeKind::Untracked)
        );
        assert!(status.staged.is_empty());
        assert!(status.conflicted.is_empty());
    }

    #[test]
    fn stage_and_unstage_move_new_modified_and_deleted_changes() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(temp.path().join("gone.txt"), "gone\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("add gone").unwrap();
        fs::remove_file(temp.path().join("gone.txt")).unwrap();
        fs::write(temp.path().join("new.txt"), "new\n").unwrap();
        fs::write(temp.path().join("tracked.txt"), "changed\n").unwrap();

        repo.stage(&[PathBuf::from("new.txt")]).unwrap();
        repo.stage(&[temp.path().join("tracked.txt")]).unwrap();
        repo.stage(&[PathBuf::from("gone.txt")]).unwrap();
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.staged, "new.txt"),
            Some(ScmChangeKind::Added)
        );
        assert_eq!(
            change(&status.staged, "tracked.txt"),
            Some(ScmChangeKind::Modified)
        );
        assert_eq!(
            change(&status.staged, "gone.txt"),
            Some(ScmChangeKind::Deleted)
        );
        assert!(status.unstaged.is_empty());
        assert!(status.untracked.is_empty());

        repo.unstage(&[PathBuf::from("new.txt")]).unwrap();
        repo.unstage(&[temp.path().join("tracked.txt")]).unwrap();
        repo.unstage(&[PathBuf::from("gone.txt")]).unwrap();
        let status = repo.status().unwrap();
        assert!(status.staged.is_empty());
        assert_eq!(
            change(&status.untracked, "new.txt"),
            Some(ScmChangeKind::Untracked)
        );
        assert_eq!(
            change(&status.unstaged, "tracked.txt"),
            Some(ScmChangeKind::Modified)
        );
        assert_eq!(
            change(&status.unstaged, "gone.txt"),
            Some(ScmChangeKind::Deleted)
        );
    }

    #[test]
    fn stage_all_stages_every_kind_and_unborn_unstage_clears_index() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(temp.path().join("new.txt"), "new\n").unwrap();
        fs::write(temp.path().join("tracked.txt"), "changed\n").unwrap();
        repo.stage_all().unwrap();
        assert_eq!(repo.status().unwrap().staged.len(), 2);

        let empty = tempfile::tempdir().unwrap();
        let unborn = ScmRepository::open(init_repo(empty.path()).path()).unwrap();
        fs::write(empty.path().join("first.txt"), "first\n").unwrap();
        unborn.stage_all().unwrap();
        assert_eq!(
            change(&unborn.status().unwrap().staged, "first.txt"),
            Some(ScmChangeKind::Added)
        );
        unborn.unstage(&[PathBuf::from("first.txt")]).unwrap();
        assert!(unborn.status().unwrap().staged.is_empty());
        assert_eq!(
            change(&unborn.status().unwrap().untracked, "first.txt"),
            Some(ScmChangeKind::Untracked)
        );
    }

    #[test]
    fn invalid_paths_are_rejected_without_touching_index() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        assert!(matches!(
            repo.stage(&[PathBuf::from("missing.txt")]),
            Err(ScmError::PathNotFound { .. })
        ));
        assert!(matches!(
            repo.stage(&[PathBuf::from("../outside.txt")]),
            Err(ScmError::PathOutsideWorkdir { .. })
        ));
        assert!(matches!(
            repo.stage(&[PathBuf::from(".git/config")]),
            Err(ScmError::PathOutsideWorkdir { .. })
        ));
        assert!(matches!(
            repo.unstage(&[PathBuf::from("missing.txt")]),
            Err(ScmError::PathNotFound { .. })
        ));
        assert!(repo.status().unwrap().staged.is_empty());
    }

    #[test]
    fn commit_validates_input_and_only_commits_staged_content() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        assert!(matches!(
            repo.commit(" \n "),
            Err(ScmError::EmptyCommitMessage)
        ));
        assert!(matches!(
            repo.commit("nothing"),
            Err(ScmError::EmptyStagedChanges)
        ));

        fs::write(temp.path().join("tracked.txt"), "staged\n").unwrap();
        fs::write(temp.path().join("unstaged.txt"), "not staged\n").unwrap();
        repo.stage(&[PathBuf::from("tracked.txt")]).unwrap();
        let commit = repo.commit("  useful change\n\nbody  ").unwrap();
        assert_eq!(commit.summary, "useful change");
        assert_eq!(repo.head_summary().unwrap(), Some(commit));
        assert_eq!(
            fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "staged\n"
        );
        assert_eq!(
            change(&repo.status().unwrap().untracked, "unstaged.txt"),
            Some(ScmChangeKind::Untracked)
        );
        assert!(repo.status().unwrap().staged.is_empty());
    }

    #[test]
    fn commit_requires_a_repository_signature() {
        let temp = tempfile::tempdir().unwrap();
        let _raw = init_repo(temp.path());
        let repo = ScmRepository::open(temp.path()).unwrap();
        fs::write(temp.path().join("new.txt"), "new\n").unwrap();
        repo.stage_all().unwrap();
        assert!(matches!(
            repo.commit_with_signature("no name", Err(git2::Error::from_str("missing signature"))),
            Err(ScmError::MissingSignature)
        ));
        assert!(!repo.status().unwrap().staged.is_empty());
    }

    #[test]
    fn lists_creates_and_safely_switches_local_branches() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        let branch = repo.create_branch("feature").unwrap();
        assert_eq!(branch.name, "feature");
        assert!(!branch.is_current);
        repo.checkout_branch("feature").unwrap();
        assert_eq!(repo.status().unwrap().branch.as_deref(), Some("feature"));
        assert!(
            repo.branches()
                .unwrap()
                .iter()
                .any(|branch| branch.name == "feature" && branch.is_current)
        );

        repo.checkout_branch("master").unwrap();
        fs::write(temp.path().join("master.txt"), "master\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("master only").unwrap();
        fs::write(temp.path().join("master.txt"), "local edit\n").unwrap();
        assert!(repo.checkout_branch("feature").is_err());
        assert_eq!(repo.status().unwrap().branch.as_deref(), Some("master"));
        assert_eq!(
            fs::read_to_string(temp.path().join("master.txt")).unwrap(),
            "local edit\n"
        );
    }

    #[test]
    fn staged_rename_is_reported_and_can_be_unstaged() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::rename(
            temp.path().join("tracked.txt"),
            temp.path().join("renamed.txt"),
        )
        .unwrap();
        repo.stage(&[PathBuf::from("tracked.txt"), PathBuf::from("renamed.txt")])
            .unwrap();
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.staged, "renamed.txt"),
            Some(ScmChangeKind::Renamed)
        );
        repo.unstage(&[PathBuf::from("tracked.txt"), PathBuf::from("renamed.txt")])
            .unwrap();
        assert!(repo.status().unwrap().staged.is_empty());
    }

    #[test]
    fn merge_conflicts_expose_base_ours_and_theirs() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        repo.create_branch("incoming").unwrap();
        fs::write(temp.path().join("tracked.txt"), "ours\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("ours").unwrap();
        repo.checkout_branch("incoming").unwrap();
        fs::write(temp.path().join("tracked.txt"), "theirs\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("theirs").unwrap();
        repo.checkout_branch("master").unwrap();

        let raw = Repository::open(temp.path()).unwrap();
        let incoming = raw
            .find_reference("refs/heads/incoming")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let annotated = raw.find_annotated_commit(incoming.id()).unwrap();
        raw.merge(&[&annotated], None, None).unwrap();

        assert_eq!(
            repo.conflicts().unwrap(),
            vec![super::ScmConflict {
                path: PathBuf::from("tracked.txt")
            }]
        );
        let stages = repo.conflict_stages(Path::new("tracked.txt")).unwrap();
        assert_eq!(stages.base.as_deref(), Some("base\n"));
        assert_eq!(stages.ours.as_deref(), Some("ours\n"));
        assert_eq!(stages.theirs.as_deref(), Some("theirs\n"));
        assert_eq!(
            change(&repo.status().unwrap().conflicted, "tracked.txt"),
            Some(ScmChangeKind::Conflicted)
        );
    }

    #[test]
    fn file_diff_covers_staged_unstaged_untracked_new_and_deleted_files() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(temp.path().join("tracked.txt"), "base\nchanged\n").unwrap();
        let changes = repo
            .file_diff(Path::new("tracked.txt"), ScmGroup::Changes)
            .unwrap();
        assert_eq!(
            (changes.old_label, changes.new_label),
            ("Index", "Working Tree")
        );
        assert_eq!(changes.new_text, "base\nchanged\n");
        assert!(
            changes
                .hunks
                .iter()
                .any(|hunk| hunk.new_lines.iter().any(|line| line == "changed"))
        );

        repo.stage(&[PathBuf::from("tracked.txt")]).unwrap();
        let staged = repo
            .file_diff(Path::new("tracked.txt"), ScmGroup::Staged)
            .unwrap();
        assert_eq!((staged.old_label, staged.new_label), ("HEAD", "Index"));
        assert_eq!(staged.new_text, "base\nchanged\n");
        assert!(!staged.hunks.is_empty());
        let clean = repo
            .file_diff(Path::new("tracked.txt"), ScmGroup::Changes)
            .unwrap();
        assert!(clean.hunks.is_empty());

        fs::write(temp.path().join("new.txt"), "new\n").unwrap();
        let untracked = repo
            .file_diff(Path::new("new.txt"), ScmGroup::Untracked)
            .unwrap();
        assert_eq!(
            (untracked.old_label, untracked.new_label),
            ("Empty", "Working Tree")
        );
        assert_eq!(untracked.new_text, "new\n");
        assert!(!untracked.hunks.is_empty());

        repo.stage(&[PathBuf::from("new.txt")]).unwrap();
        let added = repo
            .file_diff(Path::new("new.txt"), ScmGroup::Staged)
            .unwrap();
        assert_eq!((added.old_label, added.new_label), ("HEAD", "Index"));
        assert_eq!(added.new_text, "new\n");
        assert!(!added.hunks.is_empty());

        fs::remove_file(temp.path().join("tracked.txt")).unwrap();
        let deleted = repo
            .file_diff(Path::new("tracked.txt"), ScmGroup::Changes)
            .unwrap();
        assert_eq!(
            (deleted.old_label, deleted.new_label),
            ("Index", "Working Tree")
        );
        assert_eq!(deleted.new_text, "");
        assert!(!deleted.hunks.is_empty());
    }

    #[test]
    fn file_diff_rejects_binary_and_non_utf8_files() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(temp.path().join("bin.dat"), [0_u8, 159, 146, 150]).unwrap();
        let error = repo
            .file_diff(Path::new("bin.dat"), ScmGroup::Untracked)
            .unwrap_err();
        assert!(matches!(error, ScmError::NonText { .. }));
        fs::write(temp.path().join("bad.txt"), [0xff, 0xfe]).unwrap();
        let error = repo
            .file_diff(Path::new("bad.txt"), ScmGroup::Untracked)
            .unwrap_err();
        assert!(matches!(error, ScmError::NonText { .. }));
    }

    #[test]
    fn staging_worktree_rename_with_new_path_removes_old_and_restores_on_unstage() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::rename(
            temp.path().join("tracked.txt"),
            temp.path().join("renamed.txt"),
        )
        .unwrap();
        fs::write(temp.path().join("renamed.txt"), "base\nchanged\n").unwrap();

        let changes = repo
            .file_diff(Path::new("renamed.txt"), ScmGroup::Changes)
            .unwrap();
        assert_eq!(changes.new_text, "base\nchanged\n");
        assert!(
            !changes
                .hunks
                .iter()
                .any(|hunk| hunk.new_lines.iter().any(|line| line == "base"))
        );

        repo.stage(&[PathBuf::from("renamed.txt")]).unwrap();
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.staged, "renamed.txt"),
            Some(ScmChangeKind::Renamed)
        );
        assert!(
            !status
                .staged
                .iter()
                .any(|c| c.path == Path::new("tracked.txt"))
        );
        let staged = repo
            .file_diff(Path::new("renamed.txt"), ScmGroup::Staged)
            .unwrap();
        assert_eq!(staged.new_text, "base\nchanged\n");
        assert!(
            !staged
                .hunks
                .iter()
                .any(|hunk| hunk.new_lines.iter().any(|line| line == "base"))
        );

        let raw = Repository::open(temp.path()).unwrap();
        let index = raw.index().unwrap();
        assert!(index.get_path(Path::new("tracked.txt"), 0).is_none());
        assert!(index.get_path(Path::new("renamed.txt"), 0).is_some());

        repo.unstage(&[PathBuf::from("renamed.txt")]).unwrap();
        assert!(repo.status().unwrap().staged.is_empty());
        let raw = Repository::open(temp.path()).unwrap();
        let index = raw.index().unwrap();
        assert!(index.get_path(Path::new("tracked.txt"), 0).is_some());
        assert!(index.get_path(Path::new("renamed.txt"), 0).is_none());
    }

    #[test]
    fn status_keeps_staged_and_worktree_rename_paths_separate() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::rename(
            temp.path().join("tracked.txt"),
            temp.path().join("renamed.txt"),
        )
        .unwrap();
        repo.stage(&[PathBuf::from("renamed.txt")]).unwrap();
        fs::write(temp.path().join("renamed.txt"), "base\nchanged\n").unwrap();
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.staged, "renamed.txt"),
            Some(ScmChangeKind::Renamed)
        );
        assert_eq!(
            change(&status.unstaged, "renamed.txt"),
            Some(ScmChangeKind::Modified)
        );
        assert!(
            !status
                .staged
                .iter()
                .chain(status.unstaged.iter())
                .any(|entry| entry.path == Path::new("tracked.txt"))
        );
    }

    #[test]
    fn index_reloads_changes_written_by_another_handle() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        let _ = repo.status().unwrap();

        fs::write(temp.path().join("external.txt"), "external\n").unwrap();
        {
            let other = Repository::open(temp.path()).unwrap();
            let mut index = other.index().unwrap();
            index.add_path(Path::new("external.txt")).unwrap();
            index.write().unwrap();
        }
        repo.commit("commit external").unwrap();
        let raw = Repository::open(temp.path()).unwrap();
        let tree = raw.head().unwrap().peel_to_tree().unwrap();
        assert!(tree.get_path(Path::new("external.txt")).is_ok());

        fs::write(temp.path().join("external2.txt"), "external2\n").unwrap();
        {
            let other = Repository::open(temp.path()).unwrap();
            let mut index = other.index().unwrap();
            index.add_path(Path::new("external2.txt")).unwrap();
            index.write().unwrap();
        }
        fs::write(temp.path().join("tracked.txt"), "changed\n").unwrap();
        repo.stage(&[PathBuf::from("tracked.txt")]).unwrap();
        repo.commit("commit both").unwrap();
        let raw = Repository::open(temp.path()).unwrap();
        let tree = raw.head().unwrap().peel_to_tree().unwrap();
        assert!(tree.get_path(Path::new("external2.txt")).is_ok());
        assert!(tree.get_path(Path::new("tracked.txt")).is_ok());
    }

    #[test]
    fn failed_batch_stage_does_not_modify_index_or_dirty_it() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(temp.path().join("tracked.txt"), "changed\n").unwrap();
        fs::create_dir(temp.path().join("adir")).unwrap();
        let error = repo
            .stage(&[PathBuf::from("tracked.txt"), PathBuf::from("adir")])
            .unwrap_err();
        assert!(matches!(error, ScmError::PathNotAFile { .. }));
        assert!(repo.status().unwrap().staged.is_empty());
        assert!(matches!(
            repo.commit("nothing"),
            Err(ScmError::EmptyStagedChanges)
        ));
    }

    #[test]
    fn wt_new_with_index_deleted_is_reported_as_untracked() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        {
            let raw = Repository::open(temp.path()).unwrap();
            let mut index = raw.index().unwrap();
            index.remove_path(Path::new("tracked.txt")).unwrap();
            index.write().unwrap();
        }
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.staged, "tracked.txt"),
            Some(ScmChangeKind::Deleted)
        );
        assert_eq!(
            change(&status.untracked, "tracked.txt"),
            Some(ScmChangeKind::Untracked)
        );
        assert!(status.unstaged.is_empty());
    }

    #[test]
    fn conflict_diff_uses_stage_two_only_for_deleted_ours() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        repo.create_branch("incoming").unwrap();
        repo.checkout_branch("incoming").unwrap();
        fs::write(temp.path().join("tracked.txt"), "theirs\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("theirs").unwrap();
        repo.checkout_branch("master").unwrap();
        fs::remove_file(temp.path().join("tracked.txt")).unwrap();
        repo.stage_all().unwrap();
        repo.commit("delete ours").unwrap();

        let raw = Repository::open(temp.path()).unwrap();
        let incoming = raw
            .find_reference("refs/heads/incoming")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let annotated = raw.find_annotated_commit(incoming.id()).unwrap();
        raw.merge(&[&annotated], None, None).unwrap();

        let stages = repo.conflict_stages(Path::new("tracked.txt")).unwrap();
        assert_eq!(stages.base.as_deref(), Some("base\n"));
        assert_eq!(stages.ours, None);
        assert_eq!(stages.theirs.as_deref(), Some("theirs\n"));

        let diff = repo
            .file_diff(Path::new("tracked.txt"), ScmGroup::Conflicts)
            .unwrap();
        assert_eq!(diff.old_label, "Ours");
        assert_eq!(diff.new_text, "theirs\n");
        assert!(diff.hunks.iter().all(|hunk| hunk.old_lines.is_empty()));
    }

    #[test]
    fn resolving_conflict_and_committing_creates_merge_commit() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        repo.create_branch("incoming").unwrap();
        fs::write(temp.path().join("tracked.txt"), "ours\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("ours").unwrap();
        repo.checkout_branch("incoming").unwrap();
        fs::write(temp.path().join("tracked.txt"), "theirs\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("theirs").unwrap();
        repo.checkout_branch("master").unwrap();

        let raw = Repository::open(temp.path()).unwrap();
        let incoming = raw
            .find_reference("refs/heads/incoming")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let annotated = raw.find_annotated_commit(incoming.id()).unwrap();
        raw.merge(&[&annotated], None, None).unwrap();
        assert_eq!(raw.state(), git2::RepositoryState::Merge);

        fs::write(temp.path().join("tracked.txt"), "resolved\n").unwrap();
        repo.stage(&[PathBuf::from("tracked.txt")]).unwrap();
        let commit = repo.commit("merge resolved").unwrap();
        let raw = Repository::open(temp.path()).unwrap();
        let head = raw.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.id().to_string(), commit.oid);
        assert_eq!(head.parent_count(), 2);
        assert_eq!(head.parent_id(1).unwrap(), incoming.id());
        assert_eq!(raw.state(), git2::RepositoryState::Clean);
        assert!(!temp.path().join(".git/MERGE_HEAD").exists());
        assert!(repo.status().unwrap().conflicted.is_empty());
    }

    #[test]
    fn unstage_treats_pathspec_characters_as_literal() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::create_dir(temp.path().join("pages")).unwrap();
        fs::write(temp.path().join("pages/[id].txt"), "a\n").unwrap();
        fs::write(temp.path().join("pages/i.txt"), "b\n").unwrap();
        repo.stage(&[
            PathBuf::from("pages/[id].txt"),
            PathBuf::from("pages/i.txt"),
        ])
        .unwrap();
        repo.commit("pages").unwrap();
        fs::write(temp.path().join("pages/[id].txt"), "a changed\n").unwrap();
        fs::write(temp.path().join("pages/i.txt"), "b changed\n").unwrap();
        repo.stage(&[
            PathBuf::from("pages/[id].txt"),
            PathBuf::from("pages/i.txt"),
        ])
        .unwrap();
        repo.unstage(&[PathBuf::from("pages/[id].txt")]).unwrap();
        let status = repo.status().unwrap();
        assert!(
            !status
                .staged
                .iter()
                .any(|c| c.path == Path::new("pages/[id].txt"))
        );
        assert!(
            status
                .staged
                .iter()
                .any(|c| c.path == Path::new("pages/i.txt"))
        );
        assert_eq!(
            status
                .unstaged
                .iter()
                .find(|c| c.path == Path::new("pages/[id].txt"))
                .map(|c| c.status),
            Some(ScmChangeKind::Modified)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_git_component_variants_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        for path in [
            ".GIT/config",
            ".git./config",
            ".git /config",
            r".Git.\config",
        ] {
            assert!(matches!(
                repo.stage(&[PathBuf::from(path)]),
                Err(ScmError::PathOutsideWorkdir { .. })
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_paths_cannot_escape_workdir() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        fs::write(outside.path().join("secret.txt"), "secret\n").unwrap();
        symlink(outside.path(), temp.path().join("escape")).unwrap();

        assert!(matches!(
            repo.stage(&[PathBuf::from("escape/secret.txt")]),
            Err(ScmError::PathOutsideWorkdir { .. })
        ));
        assert!(matches!(
            repo.working_tree_text(Path::new("escape/secret.txt")),
            Err(ScmError::PathOutsideWorkdir { .. })
        ));

        symlink("/some/outside/target", temp.path().join("outlink")).unwrap();
        assert_eq!(
            repo.working_tree_text(Path::new("outlink"))
                .unwrap()
                .as_deref(),
            Some("/some/outside/target")
        );
        let diff = repo
            .file_diff(Path::new("outlink"), ScmGroup::Untracked)
            .unwrap();
        assert_eq!(diff.new_text, "/some/outside/target");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_not_deleted_and_can_be_staged() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        symlink("target-one", temp.path().join("link")).unwrap();
        repo.stage_all().unwrap();
        repo.commit("symlink").unwrap();

        fs::remove_file(temp.path().join("link")).unwrap();
        symlink("missing-target", temp.path().join("link")).unwrap();
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.unstaged, "link"),
            Some(ScmChangeKind::Modified)
        );
        assert_eq!(
            repo.working_tree_text(Path::new("link"))
                .unwrap()
                .as_deref(),
            Some("missing-target")
        );
        repo.stage(&[PathBuf::from("link")]).unwrap();
        let status = repo.status().unwrap();
        assert_eq!(
            change(&status.staged, "link"),
            Some(ScmChangeKind::Modified)
        );
        repo.commit("updated link").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_is_staged_and_reported() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        let repo = initialized(temp.path());
        let name = OsString::from_vec(b"bad-\xff.txt".to_vec());
        let relative = PathBuf::from(&name);
        fs::write(temp.path().join(&relative), "raw\n").unwrap();
        repo.stage(&[relative.clone()]).unwrap();
        let status = repo.status().unwrap();
        assert!(
            status
                .staged
                .iter()
                .any(|c| c.path == relative && c.status == ScmChangeKind::Added)
        );
        repo.commit("non utf8").unwrap();
        let raw = Repository::open(temp.path()).unwrap();
        let tree = raw.head().unwrap().peel_to_tree().unwrap();
        assert_eq!(
            tree.get_path(&relative).unwrap().name_bytes(),
            b"bad-\xff.txt"
        );
    }
}
