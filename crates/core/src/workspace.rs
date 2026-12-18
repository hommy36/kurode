//! Workspace file tree with lazy directory expansion and stable selection.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors produced while reading the workspace tree.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("workspace root is not a directory: {path}")]
    NotDirectory { path: PathBuf },
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// One visible row in the flattened file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
}

/// Result of activating the selected explorer row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    File(PathBuf),
    DirectoryToggled,
}

/// Lazily expanded project file tree.
#[derive(Debug, Clone)]
pub struct FileTree {
    root: PathBuf,
    entries: Vec<FileEntry>,
    expanded: BTreeSet<PathBuf>,
    selected_path: Option<PathBuf>,
    selected_index: usize,
}

impl FileTree {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let root = absolute_path(root.as_ref());
        if !root.is_dir() {
            return Err(WorkspaceError::NotDirectory { path: root });
        }
        let mut tree = Self {
            root,
            entries: Vec::new(),
            expanded: BTreeSet::new(),
            selected_path: None,
            selected_index: 0,
        };
        tree.rebuild()?;
        Ok(tree)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn root_name(&self) -> String {
        self.root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    pub fn selected(&self) -> Option<&FileEntry> {
        self.entries.get(self.selected_index)
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        self.expanded.contains(path)
    }

    /// Move the selection by `delta` visible rows, clamped to the list.
    pub fn move_selection(&mut self, delta: i32) {
        if self.entries.is_empty() {
            self.selected_index = 0;
            self.selected_path = None;
            return;
        }
        let last = self.entries.len() - 1;
        let next = (self.selected_index as isize + delta as isize).clamp(0, last as isize);
        self.select_index(next as usize);
    }

    pub fn select_index(&mut self, index: usize) {
        if self.entries.is_empty() {
            self.selected_index = 0;
            self.selected_path = None;
            return;
        }
        self.selected_index = index.min(self.entries.len() - 1);
        self.selected_path = self
            .entries
            .get(self.selected_index)
            .map(|entry| entry.path.clone());
    }

    pub fn select_path(&mut self, path: &Path) -> bool {
        if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
            self.select_index(index);
            true
        } else {
            false
        }
    }

    /// Toggle the selected directory, or open the selected file.
    pub fn activate_selected(&mut self) -> Result<Option<Activation>, WorkspaceError> {
        let Some(entry) = self.selected().cloned() else {
            return Ok(None);
        };
        if !entry.is_dir {
            return Ok(Some(Activation::File(entry.path)));
        }
        self.toggle_directory(&entry.path)?;
        Ok(Some(Activation::DirectoryToggled))
    }

    /// Collapse an expanded directory, or jump to the parent of a file/collapsed dir.
    pub fn collapse_selected(&mut self) -> Result<(), WorkspaceError> {
        let contents = self.entries.get(self.selected_index).cloned();
        let Some(entry) = contents else {
            return Ok(());
        };
        let index = self.selected_index;
        if entry.is_dir && entry.expanded {
            self.expanded.remove(&entry.path);
            self.rebuild()?;
            self.reselect_or_nearest(&entry.path);
            return Ok(());
        }
        // Walk upward to the nearest visible row with a smaller depth.
        let depth = entry.depth;
        if let Some(parent_index) = self.entries[..index]
            .iter()
            .rposition(|candidate| candidate.depth < depth)
        {
            self.select_index(parent_index);
        }
        Ok(())
    }

    /// Expand the selected directory, if expanded/collapsed accordingly.
    pub fn expand_selected(&mut self) -> Result<bool, WorkspaceError> {
        let Some(entry) = self.selected().cloned() else {
            return Ok(false);
        };
        if !entry.is_dir || entry.expanded {
            return Ok(false);
        }
        self.toggle_directory(&entry.path)?;
        Ok(true)
    }

    fn toggle_directory(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        if self.expanded.remove(path) {
            self.rebuild()?;
            self.reselect_or_nearest(path);
            return Ok(());
        }
        // Verify readability before marking expanded so an access error does not
        // leave a phantom expanded directory in the tree.
        fs::read_dir(path).map_err(|source| WorkspaceError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        self.expanded.insert(path.to_path_buf());
        self.rebuild()?;
        self.reselect_or_nearest(path);
        Ok(())
    }

    /// Re-read the filesystem while preserving expanded directories and selection.
    pub fn refresh(&mut self) -> Result<(), WorkspaceError> {
        self.rebuild()
    }

    /// Whether two trees represent the same user-visible view state (expanded
    /// directories and selected path), used to safely adopt a background
    /// refresh. The numeric selected index may legitimately shift when entries
    /// are added or removed before the selected path. If this tree's selected
    /// path no longer exists in `other`, the fallback selection chosen by
    /// `rebuild` is accepted as the same view.
    pub fn has_same_view_state(&self, other: &FileTree) -> bool {
        if self.expanded != other.expanded {
            return false;
        }
        match (&self.selected_path, &other.selected_path) {
            (Some(old), Some(new)) => old == new || !other.contains_path(old),
            (Some(old), None) => !other.contains_path(old),
            (None, None) => self.selected_index == other.selected_index,
            (None, Some(_)) => false,
        }
    }

    fn contains_path(&self, path: &Path) -> bool {
        self.entries.iter().any(|entry| entry.path == path)
    }

    fn rebuild(&mut self) -> Result<(), WorkspaceError> {
        let mut entries = Vec::new();
        self.collect_children(&self.root, 0, &mut entries)?;
        self.entries = entries;
        if let Some(path) = self.selected_path.clone() {
            if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
                self.selected_index = index;
            } else if self.entries.is_empty() {
                self.selected_index = 0;
                self.selected_path = None;
            } else {
                self.selected_index = self.selected_index.min(self.entries.len() - 1);
                self.selected_path = Some(self.entries[self.selected_index].path.clone());
            }
        } else if !self.entries.is_empty() {
            self.selected_path = Some(self.entries[0].path.clone());
        }
        Ok(())
    }

    fn reselect_or_nearest(&mut self, path: &Path) {
        if self.select_path(path) {
            return;
        }
        if let Some(index) = self
            .entries
            .iter()
            .rposition(|entry| entry.path.starts_with(path))
        {
            self.select_index(index);
            return;
        }
        if self.entries.is_empty() {
            self.selected_index = 0;
            self.selected_path = None;
        } else {
            self.select_index(self.selected_index.min(self.entries.len() - 1));
        }
    }

    fn collect_children(
        &self,
        directory: &Path,
        depth: usize,
        output: &mut Vec<FileEntry>,
    ) -> Result<(), WorkspaceError> {
        let mut children = Vec::new();
        let read_dir = fs::read_dir(directory).map_err(|source| WorkspaceError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            let is_dir = file_type.is_dir();
            children.push((name, entry.path(), is_dir));
        }
        children.sort_by(|left, right| {
            right
                .2
                .cmp(&left.2)
                .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
                .then_with(|| left.0.cmp(&right.0))
        });

        for (name, path, is_dir) in children {
            let expanded = is_dir && self.expanded.contains(&path);
            output.push(FileEntry {
                path: path.clone(),
                name,
                depth,
                is_dir,
                expanded,
            });
            if expanded {
                // Unreadable descendants are simply omitted; the parent remains visible.
                let _ = self.collect_children(&path, depth + 1, output);
            }
        }
        Ok(())
    }
}

fn absolute_path(path: &Path) -> PathBuf {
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
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::write(root.join("README.md"), "# demo\n").unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
        fs::write(root.join("src/nested/deep.txt"), "deep\n").unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        temp
    }

    #[test]
    fn lists_sorted_children_and_hides_git() {
        let temp = fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let names: Vec<_> = tree
            .entries()
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["src", "Cargo.toml", "README.md"]);
        assert!(tree.entries()[0].is_dir);
        assert!(!tree.entries()[0].expanded);
        assert_eq!(tree.selected().unwrap().name, "src");
        assert_eq!(tree.selected_index(), 0);
        assert_eq!(
            tree.root_name(),
            temp.path().file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn expand_collapse_nested_tree_preserves_selection() {
        let temp = fixture();
        let mut tree = FileTree::new(temp.path()).unwrap();
        assert!(tree.expand_selected().unwrap());
        let names: Vec<_> = tree
            .entries()
            .iter()
            .map(|e| (e.name.as_str(), e.depth))
            .collect();
        assert_eq!(
            names,
            [
                ("src", 0),
                ("nested", 1),
                ("lib.rs", 1),
                ("main.rs", 1),
                ("Cargo.toml", 0),
                ("README.md", 0),
            ]
        );
        assert_eq!(tree.selected().unwrap().name, "src");

        tree.move_selection(1);
        assert_eq!(tree.selected().unwrap().name, "nested");
        assert!(tree.expand_selected().unwrap());
        assert_eq!(tree.selected().unwrap().name, "nested");
        assert!(
            tree.entries()
                .iter()
                .any(|e| e.name == "deep.txt" && e.depth == 2)
        );

        // Collapsing the selected nested directory keeps its row selected.
        tree.collapse_selected().unwrap();
        assert_eq!(tree.selected().unwrap().name, "nested");
        assert!(!tree.entries().iter().any(|e| e.name == "deep.txt"));

        // Collapsing a file jumps to the nearest visible parent.
        tree.move_selection(2); // main.rs
        assert_eq!(tree.selected().unwrap().name, "main.rs");
        tree.collapse_selected().unwrap();
        assert_eq!(tree.selected().unwrap().name, "src");
    }

    #[test]
    fn activate_file_returns_path_and_directory_toggles() {
        let temp = fixture();
        let mut tree = FileTree::new(temp.path()).unwrap();
        assert_eq!(
            tree.activate_selected().unwrap(),
            Some(Activation::DirectoryToggled)
        );
        tree.select_path(&temp.path().join("README.md"));
        assert_eq!(
            tree.activate_selected().unwrap(),
            Some(Activation::File(temp.path().join("README.md")))
        );
    }

    #[test]
    fn refresh_keeps_selection_when_path_still_exists_and_falls_back() {
        let temp = fixture();
        let mut tree = FileTree::new(temp.path()).unwrap();
        tree.select_path(&temp.path().join("README.md"));
        fs::write(temp.path().join("new.txt"), "new\n").unwrap();
        tree.refresh().unwrap();
        assert_eq!(tree.selected().unwrap().name, "README.md");

        fs::remove_file(temp.path().join("README.md")).unwrap();
        tree.refresh().unwrap();
        assert!(tree.selected().is_some());
        assert_ne!(tree.selected().unwrap().name, "README.md");
    }

    #[test]
    fn rejects_non_directory_root() {
        let temp = fixture();
        assert!(matches!(
            FileTree::new(temp.path().join("README.md")),
            Err(WorkspaceError::NotDirectory { .. })
        ));
    }

    #[test]
    fn has_same_view_state_accepts_fallback_when_selected_file_was_deleted() {
        let temp = fixture();
        let mut old_tree = FileTree::new(temp.path()).unwrap();
        old_tree.select_path(&temp.path().join("README.md"));
        let mut refreshed = old_tree.clone();

        fs::remove_file(temp.path().join("README.md")).unwrap();
        refreshed.refresh().unwrap();
        assert_ne!(
            refreshed.selected().unwrap().path,
            temp.path().join("README.md")
        );
        assert!(
            old_tree.has_same_view_state(&refreshed),
            "fallback selection after deleting the selected file must be adoptable"
        );
    }

    #[test]
    fn has_same_view_state_rejects_selection_change_when_old_path_still_exists() {
        let temp = fixture();
        let mut current = FileTree::new(temp.path()).unwrap();
        current.select_path(&temp.path().join("README.md"));
        let mut snapshot = current.clone();
        snapshot.select_path(&temp.path().join("Cargo.toml"));

        assert!(
            !current.has_same_view_state(&snapshot),
            "user selection change to another existing path must be preserved"
        );

        snapshot.select_path(&temp.path().join("README.md"));
        assert!(current.has_same_view_state(&snapshot));
    }

    #[test]
    fn has_same_view_state_requires_matching_expanded_directories() {
        let temp = fixture();
        let current = FileTree::new(temp.path()).unwrap();
        let mut snapshot = current.clone();
        snapshot.expand_selected().unwrap();
        assert!(!current.has_same_view_state(&snapshot));
    }
}
