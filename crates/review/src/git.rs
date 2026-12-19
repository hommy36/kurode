//! Workspace Git status and HEAD content lookup via libgit2.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use git2::{Repository, Status, StatusOptions};

use kurode_core::document::normalize_newlines;

/// Coarse change class used by the Explorer markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitChange {
    Modified,
    Added,
    Deleted,
    Untracked,
    Renamed,
    Conflicted,
}

impl GitChange {
    /// One-character badge displayed in the Explorer.
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Untracked => "U",
            Self::Renamed => "R",
            Self::Conflicted => "!",
        }
    }
}

/// Normalize `path` into a lexical comparison key without performing any
/// filesystem syscalls. Strips Windows verbatim (`\\?\`) prefixes, resolves `.`
/// and `..` lexically, normalizes separators, and lowercases ASCII on Windows.
pub fn normalize_path_key(path: &Path) -> PathBuf {
    lexical_clean(path, cfg!(windows))
}

fn lexical_clean(path: &Path, lowercase_ascii: bool) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped: std::borrow::Cow<'_, str> = if cfg!(windows) {
        if let Some(rest) = raw
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        {
            std::borrow::Cow::Owned(format!(r"\\{rest}"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            std::borrow::Cow::Borrowed(rest)
        } else {
            raw
        }
    } else {
        raw
    };

    let mut has_prefix_or_root = false;
    let mut parts: Vec<PathBuf> = Vec::new();
    for component in Path::new(stripped.as_ref()).components() {
        match component {
            Component::Prefix(prefix) => {
                has_prefix_or_root = true;
                let text = prefix.as_os_str().to_string_lossy();
                let owned = if lowercase_ascii {
                    text.to_ascii_lowercase()
                } else {
                    text.into_owned()
                };
                parts.push(PathBuf::from(owned));
            }
            Component::RootDir => {
                has_prefix_or_root = true;
                parts.push(PathBuf::from(component.as_os_str()));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = parts.last().is_some_and(|last| {
                    let mut comps = last.components();
                    matches!(comps.next(), Some(Component::Normal(_)))
                });
                if can_pop {
                    parts.pop();
                } else if !has_prefix_or_root {
                    parts.push(PathBuf::from(".."));
                }
            }
            Component::Normal(name) => {
                let text = name.to_string_lossy();
                let owned = if lowercase_ascii {
                    text.to_ascii_lowercase()
                } else {
                    text.into_owned()
                };
                parts.push(PathBuf::from(owned));
            }
        }
    }

    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    out
}

/// Current working-tree changes known for the workspace repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStatus {
    changes: BTreeMap<PathBuf, GitChange>,
    changed_dirs: BTreeSet<PathBuf>,
}

impl GitStatus {
    pub fn new(changes: BTreeMap<PathBuf, GitChange>) -> Self {
        let mut normalized_changes = BTreeMap::new();
        let mut changed_dirs = BTreeSet::new();
        for (path, change) in changes {
            let key = normalize_path_key(&path);
            for ancestor in key.ancestors().skip(1) {
                if ancestor.as_os_str().is_empty() {
                    break;
                }
                changed_dirs.insert(ancestor.to_path_buf());
            }
            normalized_changes.insert(key, change);
        }
        Self {
            changes: normalized_changes,
            changed_dirs,
        }
    }

    pub fn get(&self, path: &Path) -> Option<GitChange> {
        self.changes.get(&normalize_path_key(path)).copied()
    }

    pub fn has_changes_under(&self, directory: &Path) -> bool {
        self.changed_dirs.contains(&normalize_path_key(directory))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&PathBuf, &GitChange)> {
        self.changes.iter()
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// Open workspace Git repository.
pub struct GitRepo {
    repo: Repository,
    workdir: PathBuf,
}

impl std::fmt::Debug for GitRepo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitRepo")
            .field("workdir", &self.workdir)
            .finish()
    }
}

impl GitRepo {
    pub fn discover(workspace: &Path) -> Option<Self> {
        let repo = Repository::discover(workspace).ok()?;
        let workdir = repo.workdir()?.to_path_buf();
        Some(Self { repo, workdir })
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    pub fn status(&self) -> GitStatus {
        let mut options = StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false)
            .renames_head_to_index(true);
        let mut changes = BTreeMap::new();
        let Ok(statuses) = self.repo.statuses(Some(&mut options)) else {
            return GitStatus::default();
        };
        for entry in statuses.iter() {
            let Some(relative) = entry.path() else {
                continue;
            };
            let Some(change) = map_status(entry.status()) else {
                continue;
            };
            let path = self.workdir.join(relative);
            changes.insert(absolute_lexical(&path), change);
        }
        GitStatus::new(changes)
    }

    /// Read `path` from the HEAD tree, normalized to LF. Returns `None` when
    /// the file is untracked, the repository has no HEAD, or reading fails.
    pub fn head_file_content(&self, path: &Path) -> Option<String> {
        let abs_path = absolute_lexical(path);
        let relative = relative_in_workdir(&abs_path, &self.workdir).or_else(|| {
            let canonical_workdir = std::fs::canonicalize(&self.workdir).ok()?;
            let canonical_path = std::fs::canonicalize(&abs_path).ok()?;
            relative_in_workdir(&canonical_path, &canonical_workdir)
        })?;
        let head = self.repo.head().ok()?;
        let tree = head.peel_to_tree().ok()?;
        let entry = tree
            .get_path(&relative)
            .ok()
            .or_else(|| {
                let canonical_workdir = std::fs::canonicalize(&self.workdir).ok()?;
                let canonical_path = std::fs::canonicalize(&abs_path).ok()?;
                let real_relative = relative_in_workdir(&canonical_path, &canonical_workdir)?;
                tree.get_path(&real_relative).ok()
            })
            .or_else(|| {
                let resolved = resolve_tree_path(&self.repo, &tree, &relative)?;
                tree.get_path(&resolved).ok()
            })?;
        let object = entry.to_object(&self.repo).ok()?;
        let blob = object.peel_to_blob().ok()?;
        let raw = String::from_utf8(blob.content().to_vec()).ok()?;
        Some(normalize_newlines(&raw).0)
    }
}

fn relative_in_workdir(path: &Path, workdir: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(workdir) {
        return Some(rel.to_path_buf());
    }
    let norm_workdir = normalize_path_key(&absolute_lexical(workdir));
    let norm_path = normalize_path_key(&absolute_lexical(path));
    if norm_path.strip_prefix(&norm_workdir).is_ok() {
        let clean_workdir = lexical_clean(&absolute_lexical(workdir), false);
        let clean_path = lexical_clean(&absolute_lexical(path), false);
        let skip_count = clean_workdir.components().count();
        let mut rel = PathBuf::new();
        for component in clean_path.components().skip(skip_count) {
            rel.push(component.as_os_str());
        }
        return Some(rel);
    }
    None
}

pub(crate) fn resolve_tree_path(
    repo: &Repository,
    tree: &git2::Tree,
    relative: &Path,
) -> Option<PathBuf> {
    let mut current_oid = tree.id();
    let mut actual = PathBuf::new();
    let mut components = 0usize;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let wanted = name.to_string_lossy();
        let current = repo.find_tree(current_oid).ok()?;
        let mut exact = None;
        let mut folded = None;
        for entry in current.iter() {
            let Some(entry_name) = entry.name() else {
                continue;
            };
            if entry_name == wanted.as_ref() {
                exact = Some((entry.id(), entry_name.to_owned()));
                break;
            }
            if folded.is_none() && entry_name.eq_ignore_ascii_case(wanted.as_ref()) {
                folded = Some((entry.id(), entry_name.to_owned()));
            }
        }
        let (oid, entry_name) = exact.or(folded)?;
        actual.push(entry_name);
        current_oid = oid;
        components += 1;
    }
    if components == 0 {
        return None;
    }
    Some(actual)
}

fn map_status(status: Status) -> Option<GitChange> {
    if status.is_empty() || status.contains(Status::IGNORED) {
        return None;
    }
    if status.contains(Status::CONFLICTED) {
        return Some(GitChange::Conflicted);
    }
    if status.intersects(Status::INDEX_RENAMED | Status::WT_RENAMED) {
        return Some(GitChange::Renamed);
    }
    if status.contains(Status::INDEX_NEW) {
        return Some(GitChange::Added);
    }
    if status.contains(Status::WT_NEW) {
        return Some(GitChange::Untracked);
    }
    if status.intersects(Status::INDEX_DELETED | Status::WT_DELETED) {
        return Some(GitChange::Deleted);
    }
    if status.intersects(
        Status::INDEX_MODIFIED
            | Status::WT_MODIFIED
            | Status::INDEX_TYPECHANGE
            | Status::WT_TYPECHANGE,
    ) {
        return Some(GitChange::Modified);
    }
    None
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn signature() -> git2::Signature<'static> {
        git2::Signature::now("Kurode Test", "test@example.com").unwrap()
    }

    fn repository_with_commit(root: &Path) {
        let repo = Repository::init(root).unwrap();
        fs::write(root.join("tracked.txt"), "old line\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("tracked.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(
            Some("HEAD"),
            &signature(),
            &signature(),
            "initial",
            &tree,
            &[],
        )
        .unwrap();
    }

    #[test]
    fn reports_modified_added_deleted_and_untracked_files() {
        let temp = tempfile::tempdir().unwrap();
        repository_with_commit(temp.path());
        fs::write(temp.path().join("tracked.txt"), "new line\n").unwrap();
        fs::write(temp.path().join("untracked.txt"), "u\n").unwrap();
        let other = temp.path().join("other.txt");
        fs::write(&other, "other\n").unwrap();
        {
            let repo = Repository::open(temp.path()).unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("other.txt")).unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            repo.commit(
                Some("HEAD"),
                &signature(),
                &signature(),
                "add other",
                &tree,
                &[&repo.head().unwrap().peel_to_commit().unwrap()],
            )
            .unwrap();
        }
        fs::remove_file(&other).unwrap();

        let repo = GitRepo::discover(temp.path()).unwrap();
        let status = repo.status();
        assert_eq!(
            status.get(&temp.path().join("tracked.txt")),
            Some(GitChange::Modified)
        );
        assert_eq!(
            status.get(&temp.path().join("untracked.txt")),
            Some(GitChange::Untracked)
        );
        assert_eq!(
            status.get(&temp.path().join("other.txt")),
            Some(GitChange::Deleted)
        );
        assert!(status.has_changes_under(temp.path()));
    }

    #[test]
    fn reads_head_content_and_returns_none_outside_git() {
        let temp = tempfile::tempdir().unwrap();
        assert!(GitRepo::discover(temp.path()).is_none());

        repository_with_commit(temp.path());
        let repo = GitRepo::discover(temp.path()).unwrap();
        assert_eq!(
            repo.head_file_content(&temp.path().join("tracked.txt"))
                .as_deref(),
            Some("old line\n")
        );
        assert!(
            repo.head_file_content(&temp.path().join("missing.txt"))
                .is_none()
        );
    }

    #[test]
    fn reads_head_content_for_uppercase_paths_with_lowercase_input() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        fs::write(temp.path().join("README.md"), "upper content\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        repo.commit(Some("HEAD"), &signature(), &signature(), "init", &tree, &[])
            .unwrap();

        let discovered = GitRepo::discover(temp.path()).unwrap();
        let lowercase = temp.path().join("readme.md");
        assert_eq!(
            discovered.head_file_content(&lowercase).as_deref(),
            Some("upper content\n")
        );
        let nested = temp.path().join("README.md");
        assert_eq!(
            discovered.head_file_content(&nested).as_deref(),
            Some("upper content\n")
        );
    }

    #[test]
    fn staged_new_file_is_reported_as_added() {
        let temp = tempfile::tempdir().unwrap();
        repository_with_commit(temp.path());
        fs::write(temp.path().join("added.txt"), "a\n").unwrap();
        let repo = Repository::open(temp.path()).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("added.txt")).unwrap();
        index.write().unwrap();
        let discovered = GitRepo::discover(temp.path()).unwrap();
        assert_eq!(
            discovered.status().get(&temp.path().join("added.txt")),
            Some(GitChange::Added)
        );
    }

    #[test]
    fn normalize_path_key_and_git_status_match_without_syscalls() {
        let lex = normalize_path_key(Path::new("/workspace/src/../src/./main.rs"));
        assert_eq!(lex, PathBuf::from("/workspace/src/main.rs"));

        #[cfg(windows)]
        {
            let a = normalize_path_key(Path::new(r"d:\Repo\Src\..\src\Main.rs"));
            let b = normalize_path_key(Path::new(r"\\?\D:/repo/src/main.rs"));
            assert_eq!(a, b);

            let status = GitStatus::new(BTreeMap::from([(
                PathBuf::from(r"\\?\D:\Repo\src\Main.rs"),
                GitChange::Modified,
            )]));
            assert_eq!(
                status.get(Path::new(r"d:/repo/src/main.rs")),
                Some(GitChange::Modified)
            );
            assert!(status.has_changes_under(Path::new(r"D:\repo\src")));
            assert!(status.has_changes_under(Path::new(r"d:\repo")));
            assert!(!status.has_changes_under(Path::new(r"d:\repo\other")));
        }

        let status = GitStatus::new(BTreeMap::from([(
            PathBuf::from("/workspace/src/main.rs"),
            GitChange::Modified,
        )]));
        assert_eq!(
            status.get(Path::new("/workspace/src/./main.rs")),
            Some(GitChange::Modified)
        );
        assert!(status.has_changes_under(Path::new("/workspace/src")));
        assert!(status.has_changes_under(Path::new("/workspace")));
        assert!(!status.has_changes_under(Path::new("/workspace/tests")));
    }
}
