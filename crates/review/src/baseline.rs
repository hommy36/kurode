//! Baseline snapshot storage for review comparisons.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Stores normalized baseline text for tracked files.
#[derive(Debug, Clone, Default)]
pub struct BaselineStore {
    entries: HashMap<PathBuf, String>,
}

impl BaselineStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, path: PathBuf, text: String) {
        self.entries.insert(path, text);
    }

    pub fn get(&self, path: &Path) -> Option<&str> {
        self.entries.get(path).map(String::as_str)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    pub fn remove(&mut self, path: &Path) -> Option<String> {
        self.entries.remove(path)
    }

    pub(crate) fn remove_prefix(&mut self, prefix: &Path) {
        self.entries.retain(|path, _| !path.starts_with(prefix));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&PathBuf, &String)> {
        self.entries.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_updates_and_removes_baselines() {
        let mut store = BaselineStore::new();
        let path = PathBuf::from("src/main.rs");
        assert!(store.is_empty());
        store.set(path.clone(), "a\n".to_owned());
        assert!(store.contains(&path));
        assert_eq!(store.get(&path), Some("a\n"));
        store.set(path.clone(), "b\n".to_owned());
        assert_eq!(store.get(&path), Some("b\n"));
        assert_eq!(store.len(), 1);
        assert_eq!(store.remove(&path).as_deref(), Some("b\n"));
        assert!(store.get(&path).is_none());
        store.set(path, "c\n".to_owned());
        store.clear();
        assert!(store.is_empty());
    }
}
