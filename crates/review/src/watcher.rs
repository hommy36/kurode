//! Debounced workspace file watcher with path filtering.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::ReviewError;
use crate::git::{GitStatus, normalize_path_key};

/// Directories ignored by the review watcher.
pub const IGNORED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

/// Events emitted to the application loop by the workspace watcher and its
/// background refresh helpers.
#[derive(Debug, Clone)]
pub enum ReviewEvent {
    FilesChanged(Vec<PathBuf>),
    /// Background Git status refresh completed.
    GitStatus(GitStatus),
    /// Background Explorer tree refresh completed.
    TreeRefreshed(kurode_core::FileTree),
}

/// Whether `path` is the watch root itself, outside the root, or inside one of
/// the ignored build/VCS directories.
pub fn is_ignored_path(root: &Path, path: &Path) -> bool {
    let norm_root;
    let norm_path;
    let relative = if let Ok(rel) = path.strip_prefix(root) {
        rel
    } else {
        norm_root = normalize_path_key(root);
        norm_path = normalize_path_key(path);
        let Ok(rel) = norm_path.strip_prefix(&norm_root) else {
            return true;
        };
        rel
    };
    if relative.as_os_str().is_empty() {
        return true;
    }
    let mut has_normal = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                has_normal = true;
                let name = name.to_string_lossy();
                if IGNORED_DIRS
                    .iter()
                    .any(|ignored| name.eq_ignore_ascii_case(ignored))
                {
                    return true;
                }
            }
            _ => return true,
        }
    }
    !has_normal
}

/// Debounce accumulator with a trailing-edge delay and a hard maximum wait.
/// New events extend the trailing deadline, but a continuous stream still
/// flushes once `max_wait` has elapsed since the first pending event.
#[derive(Debug)]
pub struct Debouncer {
    delay: Duration,
    max_wait: Duration,
    pending: BTreeSet<PathBuf>,
    deadline: Option<Instant>,
    hard_deadline: Option<Instant>,
}

impl Debouncer {
    pub fn new(delay: Duration) -> Self {
        let max_wait = delay.saturating_mul(4).max(delay);
        Self::with_max_wait(delay, max_wait)
    }

    pub fn with_max_wait(delay: Duration, max_wait: Duration) -> Self {
        Self {
            delay,
            max_wait: max_wait.max(delay),
            pending: BTreeSet::new(),
            deadline: None,
            hard_deadline: None,
        }
    }

    pub fn push(&mut self, path: PathBuf, now: Instant) {
        if self.pending.is_empty() {
            self.hard_deadline = Some(now + self.max_wait);
        }
        self.pending.insert(path);
        let trailing = now + self.delay;
        let hard = self.hard_deadline.unwrap_or(trailing);
        self.deadline = Some(trailing.min(hard));
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn take_due(&mut self, now: Instant) -> Option<Vec<PathBuf>> {
        let deadline = self.deadline?;
        if now < deadline {
            return None;
        }
        self.deadline = None;
        self.hard_deadline = None;
        if self.pending.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.pending).into_iter().collect())
    }
}

enum WatchMessage {
    Path(PathBuf),
    Stop,
}

/// Recursively watches a workspace and emits debounced file batches on a Tokio
/// unbounded channel. Dropping this handle stops and joins the debounce thread.
pub struct WorkspaceWatcher {
    _watcher: Arc<Mutex<RecommendedWatcher>>,
    control: Sender<WatchMessage>,
    thread: Option<JoinHandle<()>>,
}

impl WorkspaceWatcher {
    pub fn start(
        root: &Path,
        debounce_ms: u64,
        events: UnboundedSender<ReviewEvent>,
    ) -> Result<Self, ReviewError> {
        let root = absolute_lexical(root);
        if !root.is_dir() {
            return Err(ReviewError::Watcher(format!(
                "workspace root is not a directory: {}",
                root.display()
            )));
        }
        let (raw_tx, raw_rx) = mpsc::channel::<WatchMessage>();
        let callback_tx = raw_tx.clone();
        let callback_root = root.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else {
                return;
            };
            if event.kind.is_access() {
                return;
            }
            for path in event.paths {
                if !is_ignored_path(&callback_root, &path) {
                    let _ = callback_tx.send(WatchMessage::Path(path));
                }
            }
        })
        .map_err(|error| ReviewError::Watcher(error.to_string()))?;
        let watcher = Arc::new(Mutex::new(watcher));
        {
            let mut guard = watcher
                .lock()
                .map_err(|_| ReviewError::Watcher("watcher lock poisoned".to_owned()))?;
            guard
                .watch(&root, RecursiveMode::NonRecursive)
                .map_err(|error| ReviewError::Watcher(error.to_string()))?;
        }
        let mut watched = BTreeMap::new();
        watched.insert(normalize_path_key(&root), root.clone());
        let _ = watch_directory_tree(&watcher, &root, &root, &mut watched, false);

        let thread_root = root.clone();
        let watcher_for_thread = Arc::clone(&watcher);
        let thread = thread::Builder::new()
            .name("kurode-review-watch".to_owned())
            .spawn(move || {
                let mut debouncer = Debouncer::new(Duration::from_millis(debounce_ms.max(1)));
                loop {
                    if let Some(batch) = debouncer.take_due(Instant::now()) {
                        let _ = events.send(ReviewEvent::FilesChanged(batch));
                    }
                    let message = if debouncer.is_empty() {
                        match raw_rx.recv() {
                            Ok(message) => message,
                            Err(_) => break,
                        }
                    } else {
                        let deadline = debouncer.deadline().unwrap_or_else(Instant::now);
                        let wait = deadline.saturating_duration_since(Instant::now());
                        match raw_rx.recv_timeout(wait) {
                            Ok(message) => message,
                            Err(RecvTimeoutError::Timeout) => {
                                if let Some(batch) = debouncer.take_due(Instant::now()) {
                                    let _ = events.send(ReviewEvent::FilesChanged(batch));
                                }
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    };
                    match message {
                        WatchMessage::Path(path) => {
                            let path = absolute_lexical(&path);
                            if is_ignored_path(&thread_root, &path) {
                                continue;
                            }
                            match fs::symlink_metadata(&path) {
                                Ok(metadata) if metadata.is_dir() => {
                                    debouncer.push(path.clone(), Instant::now());
                                    let key = normalize_path_key(&path);
                                    if !watched.contains_key(&key) {
                                        let files = watch_directory_tree(
                                            &watcher_for_thread,
                                            &thread_root,
                                            &path,
                                            &mut watched,
                                            true,
                                        );
                                        for file in files {
                                            if !is_ignored_path(&thread_root, &file) {
                                                debouncer.push(file, Instant::now());
                                            }
                                        }
                                    }
                                }
                                Ok(_) => {
                                    debouncer.push(path, Instant::now());
                                }
                                Err(_) => {
                                    unwatch_removed_tree(&watcher_for_thread, &path, &mut watched);
                                    debouncer.push(path, Instant::now());
                                }
                            }
                        }
                        WatchMessage::Stop => break,
                    }
                }
            })
            .map_err(|error| ReviewError::Watcher(error.to_string()))?;

        Ok(Self {
            _watcher: watcher,
            control: raw_tx,
            thread: Some(thread),
        })
    }
}

/// Register non-recursive watches for `start` and every non-ignored descendant
/// directory. Ignored directories (`.git`, `target`, `node_modules`) are never
/// watched. When `collect_files` is true, existing files are returned so newly
/// created directories can be reconciled immediately.
fn watch_directory_tree(
    watcher: &Arc<Mutex<RecommendedWatcher>>,
    root: &Path,
    start: &Path,
    watched: &mut BTreeMap<PathBuf, PathBuf>,
    collect_files: bool,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![start.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if dir != root && is_ignored_path(root, &dir) {
            continue;
        }
        if dir != root {
            let Ok(metadata) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                continue;
            }
        }
        let key = normalize_path_key(&dir);
        if let std::collections::btree_map::Entry::Vacant(entry) = watched.entry(key) {
            let watched_ok = watcher
                .lock()
                .ok()
                .map(|mut guard| guard.watch(&dir, RecursiveMode::NonRecursive).is_ok())
                .unwrap_or(false);
            if !watched_ok {
                continue;
            }
            entry.insert(dir.clone());
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_ignored_path(root, &path) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
            } else if collect_files && file_type.is_file() {
                files.push(path);
            }
        }
    }
    files
}

fn prefix_keys(watched: &BTreeMap<PathBuf, PathBuf>, key: &Path) -> Vec<(PathBuf, PathBuf)> {
    watched
        .range(key.to_path_buf()..)
        .take_while(|(watched_key, _)| watched_key.starts_with(key))
        .map(|(watched_key, actual)| (watched_key.clone(), actual.clone()))
        .collect()
}

fn unwatch_removed_tree(
    watcher: &Arc<Mutex<RecommendedWatcher>>,
    path: &Path,
    watched: &mut BTreeMap<PathBuf, PathBuf>,
) {
    let key = normalize_path_key(path);
    let removed = prefix_keys(watched, &key);
    if removed.is_empty() {
        return;
    }
    if let Ok(mut guard) = watcher.lock() {
        for (watched_key, actual) in removed {
            let _ = guard.unwatch(&actual);
            watched.remove(&watched_key);
        }
    }
}

impl Drop for WorkspaceWatcher {
    fn drop(&mut self) {
        let _ = self.control.send(WatchMessage::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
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

    #[test]
    fn filters_vcs_and_dependency_directories() {
        let root = Path::new("/workspace");
        assert!(is_ignored_path(root, Path::new("/workspace")));
        assert!(is_ignored_path(root, Path::new("/other/file.rs")));
        assert!(is_ignored_path(root, Path::new("/workspace/.git/index")));
        assert!(is_ignored_path(
            root,
            Path::new("/workspace/target/debug/a")
        ));
        assert!(is_ignored_path(
            root,
            Path::new("/workspace/node_modules/pkg/index.js")
        ));
        assert!(!is_ignored_path(root, Path::new("/workspace/src/main.rs")));
        assert!(!is_ignored_path(root, Path::new("/workspace/targets.txt")));
        assert!(is_ignored_path(root, Path::new("/workspace/../secret.txt")));
        assert!(is_ignored_path(
            root,
            Path::new("/workspace/src/../main.rs")
        ));
        assert!(is_ignored_path(root, Path::new("/workspace/./src/../../x")));

        #[cfg(windows)]
        {
            assert!(!is_ignored_path(
                Path::new(r"d:\workspace"),
                Path::new(r"D:\workspace\src\lib.rs")
            ));
            assert!(is_ignored_path(
                Path::new(r"\\?\D:\workspace"),
                Path::new(r"d:\workspace\target\debug\app.exe")
            ));
            assert!(is_ignored_path(
                Path::new(r"d:\workspace"),
                Path::new(r"D:\other\file.rs")
            ));
        }
    }

    #[test]
    fn debouncer_resets_deadline_and_flushes_sorted_unique_batch() {
        let mut debouncer = Debouncer::new(Duration::from_millis(80));
        let base = Instant::now();
        debouncer.push(PathBuf::from("b.rs"), base);
        assert_eq!(debouncer.deadline(), Some(base + Duration::from_millis(80)));
        assert!(
            debouncer
                .take_due(base + Duration::from_millis(79))
                .is_none()
        );

        debouncer.push(PathBuf::from("a.rs"), base + Duration::from_millis(50));
        debouncer.push(PathBuf::from("b.rs"), base + Duration::from_millis(60));
        assert_eq!(debouncer.len(), 2);
        assert_eq!(
            debouncer.deadline(),
            Some(base + Duration::from_millis(140))
        );
        assert!(
            debouncer
                .take_due(base + Duration::from_millis(139))
                .is_none()
        );
        let batch = debouncer
            .take_due(base + Duration::from_millis(140))
            .unwrap();
        assert_eq!(batch, vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")]);
        assert!(debouncer.is_empty());
        assert!(debouncer.take_due(base + Duration::from_secs(1)).is_none());
    }

    #[test]
    fn debouncer_flushes_continuous_events_after_max_wait() {
        let mut debouncer =
            Debouncer::with_max_wait(Duration::from_millis(80), Duration::from_millis(200));
        let base = Instant::now();
        debouncer.push(PathBuf::from("a.rs"), base);
        assert_eq!(debouncer.deadline(), Some(base + Duration::from_millis(80)));

        debouncer.push(PathBuf::from("b.rs"), base + Duration::from_millis(50));
        assert_eq!(
            debouncer.deadline(),
            Some(base + Duration::from_millis(130))
        );
        debouncer.push(PathBuf::from("c.rs"), base + Duration::from_millis(100));
        assert_eq!(
            debouncer.deadline(),
            Some(base + Duration::from_millis(180))
        );
        debouncer.push(PathBuf::from("d.rs"), base + Duration::from_millis(160));
        // Hard deadline wins over the trailing edge.
        assert_eq!(
            debouncer.deadline(),
            Some(base + Duration::from_millis(200))
        );
        debouncer.push(PathBuf::from("e.rs"), base + Duration::from_millis(190));
        assert_eq!(
            debouncer.deadline(),
            Some(base + Duration::from_millis(200))
        );
        assert!(
            debouncer
                .take_due(base + Duration::from_millis(199))
                .is_none()
        );
        let batch = debouncer
            .take_due(base + Duration::from_millis(200))
            .unwrap();
        assert_eq!(batch.len(), 5);
        assert!(debouncer.is_empty());
    }

    #[test]
    fn os_watcher_emits_file_batch_and_ignores_target() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = WorkspaceWatcher::start(&root, 40, tx).unwrap();
        let target = root.join("file.txt");
        let ignored = root.join("target").join("ignored.txt");
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(&ignored, "ignored").unwrap();
        fs::write(&target, "hello").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_target = false;
        while Instant::now() < deadline && !saw_target {
            match rx.try_recv() {
                Ok(ReviewEvent::FilesChanged(batch)) => {
                    for path in &batch {
                        assert!(
                            !is_ignored_path(&root, path),
                            "ignored path leaked into batch: {path:?}"
                        );
                    }
                    if batch.iter().any(|path| paths_match(path, &target)) {
                        saw_target = true;
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        drop(watcher);
        assert!(saw_target, "watcher did not emit the created file");
    }

    #[test]
    fn watcher_emits_batches_during_continuous_writes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = WorkspaceWatcher::start(&root, 40, tx).unwrap();
        let target = root.join("stream.txt");
        let writer = thread::spawn({
            let target = target.clone();
            move || {
                for index in 0..15 {
                    let _ = fs::write(&target, format!("line {index}\n"));
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_batch = false;
        while Instant::now() < deadline && !saw_batch {
            match rx.try_recv() {
                Ok(ReviewEvent::FilesChanged(batch)) => {
                    if batch.iter().any(|path| paths_match(path, &target)) {
                        saw_batch = true;
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        let _ = writer.join();
        drop(watcher);
        assert!(
            saw_batch,
            "continuous writes must flush once the maximum wait elapses"
        );
    }

    #[test]
    fn watcher_does_not_watch_preexisting_ignored_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let target_dir = root.join("target");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("existing.bin"), "x").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = WorkspaceWatcher::start(&root, 30, tx).unwrap();
        fs::write(target_dir.join("build.bin"), "y").unwrap();
        let visible = root.join("visible.txt");
        fs::write(&visible, "ok").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_visible = false;
        while Instant::now() < deadline && !saw_visible {
            match rx.try_recv() {
                Ok(ReviewEvent::FilesChanged(batch)) => {
                    for path in &batch {
                        assert!(
                            !is_ignored_path(&root, path),
                            "ignored path leaked into batch: {path:?}"
                        );
                    }
                    if batch.iter().any(|path| paths_match(path, &visible)) {
                        saw_visible = true;
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        drop(watcher);
        assert!(saw_visible, "watcher did not emit the visible file");
    }

    #[test]
    fn watcher_emits_file_changes_in_preexisting_nested_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let nested = root.join("src").join("deep");
        fs::create_dir_all(&nested).unwrap();
        let target = nested.join("existing.txt");
        fs::write(&target, "v1").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = WorkspaceWatcher::start(&root, 40, tx).unwrap();
        thread::sleep(Duration::from_millis(50));
        fs::write(&target, "v2").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_target = false;
        while Instant::now() < deadline && !saw_target {
            match rx.try_recv() {
                Ok(ReviewEvent::FilesChanged(batch)) => {
                    if batch.iter().any(|path| paths_match(path, &target)) {
                        saw_target = true;
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        drop(watcher);
        assert!(
            saw_target,
            "watcher did not emit changes from a preexisting nested directory"
        );
    }

    #[test]
    fn watcher_flushes_max_wait_during_high_frequency_writes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = WorkspaceWatcher::start(&root, 120, tx).unwrap();
        let target = root.join("hot.txt");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = thread::spawn({
            let target = target.clone();
            let stop = Arc::clone(&stop);
            move || {
                let mut index = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = fs::write(&target, format!("tick {index}\n"));
                    index += 1;
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let deadline = Instant::now() + Duration::from_millis(1800);
        let mut saw_batch = false;
        while Instant::now() < deadline && !saw_batch {
            match rx.try_recv() {
                Ok(ReviewEvent::FilesChanged(batch)) => {
                    if batch.iter().any(|path| paths_match(path, &target)) {
                        saw_batch = true;
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = writer.join();
        drop(watcher);
        assert!(
            saw_batch,
            "continuous high-frequency writes must still flush at max_wait"
        );
    }

    #[test]
    fn watcher_emits_directory_path_for_empty_directory_creation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = WorkspaceWatcher::start(&root, 40, tx).unwrap();
        let directory = root.join("empty-dir");
        fs::create_dir(&directory).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_directory = false;
        while Instant::now() < deadline && !saw_directory {
            match rx.try_recv() {
                Ok(ReviewEvent::FilesChanged(batch)) => {
                    if batch.iter().any(|path| paths_match(path, &directory)) {
                        saw_directory = true;
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        drop(watcher);
        assert!(
            saw_directory,
            "empty directory creation must produce a files-changed batch"
        );
    }

    #[test]
    fn prefix_keys_matches_path_component_prefixes_only() {
        let mut watched = BTreeMap::new();
        let entries = [
            "/workspace/src/a.rs",
            "/workspace/src/sub/b.rs",
            "/workspace/src/sub2/c.rs",
            "/workspace/srcx/d.rs",
            "/workspace/tests/e.rs",
        ];
        for entry in entries {
            let path = PathBuf::from(entry);
            watched.insert(normalize_path_key(&path), path);
        }
        let removed: Vec<PathBuf> = prefix_keys(&watched, Path::new("/workspace/src"))
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            removed,
            vec![
                normalize_path_key(Path::new("/workspace/src/a.rs")),
                normalize_path_key(Path::new("/workspace/src/sub/b.rs")),
                normalize_path_key(Path::new("/workspace/src/sub2/c.rs")),
            ]
        );
    }

    #[test]
    fn watch_directory_tree_does_not_follow_directory_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        fs::write(root.join("real.txt"), "real").unwrap();
        let link = root.join("link");
        if create_dir_symlink(&outside, &link).is_err() {
            return;
        }
        let watcher = Arc::new(Mutex::new(
            notify::recommended_watcher(|_result: notify::Result<notify::Event>| {}).unwrap(),
        ));
        let mut watched = BTreeMap::new();
        let files = watch_directory_tree(&watcher, &root, &root, &mut watched, true);
        assert!(
            watched
                .keys()
                .all(|key| !key.starts_with(normalize_path_key(&link)))
        );
        assert!(
            files
                .iter()
                .any(|path| paths_match(path, &root.join("real.txt")))
        );
        assert!(
            files
                .iter()
                .all(|path| !paths_match(path, &outside.join("secret.txt")))
        );
    }

    #[cfg(unix)]
    fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    fn paths_match(a: &Path, b: &Path) -> bool {
        if a == b {
            return true;
        }
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}
