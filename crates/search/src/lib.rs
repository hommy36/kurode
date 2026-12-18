//! Workspace search: fuzzy Quick Open file index and ripgrep-powered global
//! text search. All scans and searches run off the UI thread and report back
//! over an async channel.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, Sink, SinkMatch};
use ignore::{WalkBuilder, WalkState};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;

/// Directories always excluded from workspace scans and searches.
pub const IGNORED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

/// Errors surfaced by search setup.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SearchError {
    #[error("invalid search pattern: {0}")]
    Pattern(String),
    #[error("workspace root is not a directory: {0}")]
    InvalidRoot(String),
}

/// Whether `name` is one of the ignored directory names.
pub fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS
        .iter()
        .any(|ignored| name.eq_ignore_ascii_case(ignored))
}

/// Build an `ignore` workspace walker honoring `.gitignore` while ignoring
/// `.git`, `target` and `node_modules`.
pub fn workspace_walk_builder(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !is_ignored_dir_name(&name);
            }
            true
        });
    builder
}

fn normalize_display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Parse an optional `:line` suffix from a Quick Open query.
pub fn parse_line_suffix(query: &str) -> (&str, Option<usize>) {
    if let Some(index) = query.rfind(':') {
        let suffix = &query[index + 1..];
        if !suffix.is_empty()
            && suffix.bytes().all(|byte| byte.is_ascii_digit())
            && let Ok(line) = suffix.parse::<usize>()
            && line >= 1
        {
            return (&query[..index], Some(line));
        }
    }
    (query, None)
}

/// One indexed workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub relative_path: String,
    pub path: PathBuf,
}

/// Workspace file index used by Quick Open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileIndex {
    root: PathBuf,
    files: Vec<IndexedFile>,
}

impl FileIndex {
    /// Scan `root` synchronously using `ignore` rules.
    pub fn scan(root: &Path) -> Self {
        let mut files = Vec::new();
        for result in workspace_walk_builder(root).build() {
            let Ok(entry) = result else {
                continue;
            };
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(root) else {
                continue;
            };
            files.push(IndexedFile {
                relative_path: normalize_display_path(relative),
                path: entry.path().to_path_buf(),
            });
        }
        files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        files.dedup_by(|a, b| a.relative_path == b.relative_path);
        Self {
            root: root.to_path_buf(),
            files,
        }
    }

    /// Build an index from explicit paths (mostly useful for tests).
    pub fn from_paths<I>(root: &Path, paths: I) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut files: Vec<IndexedFile> = paths
            .into_iter()
            .filter_map(|path| {
                let relative = path.strip_prefix(root).ok()?;
                Some(IndexedFile {
                    relative_path: normalize_display_path(relative),
                    path,
                })
            })
            .collect();
        files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        files.dedup_by(|a, b| a.relative_path == b.relative_path);
        Self {
            root: root.to_path_buf(),
            files,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn files(&self) -> &[IndexedFile] {
        &self.files
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Fuzzy-rank files against `query` (with optional `:line` suffix).
    pub fn search(&self, query: &str, limit: usize) -> Vec<FileSearchMatch> {
        search_file_index(self, query, limit)
    }
}

/// One fuzzy-ranked Quick Open match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchMatch {
    pub relative_path: String,
    pub path: PathBuf,
    pub line: Option<usize>,
    pub score: u32,
    /// Matched character indices within `relative_path` for UI highlighting.
    pub match_indices: Vec<usize>,
}

/// A generic fuzzy match result including matched character indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: u32,
    pub indices: Vec<usize>,
}

thread_local! {
    static DEFAULT_MATCHER: RefCell<Matcher> = RefCell::new(Matcher::new(Config::DEFAULT));
    static PATH_MATCHER: RefCell<Matcher> =
        RefCell::new(Matcher::new(Config::DEFAULT.match_paths()));
}

fn with_cached_matcher<R>(match_paths: bool, f: impl FnOnce(&mut Matcher) -> R) -> R {
    if match_paths {
        PATH_MATCHER.with(|matcher| f(&mut matcher.borrow_mut()))
    } else {
        DEFAULT_MATCHER.with(|matcher| f(&mut matcher.borrow_mut()))
    }
}

/// Run `nucleo-matcher` once against a single candidate string.
pub fn fuzzy_match(pattern: &str, candidate: &str) -> Option<FuzzyMatch> {
    if pattern.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            indices: Vec::new(),
        });
    }
    let parsed = Pattern::parse(pattern, CaseMatching::Ignore, Normalization::Smart);
    let mut buffer = Vec::new();
    let mut indices = Vec::new();
    let score = with_cached_matcher(true, |matcher| {
        parsed.indices(
            Utf32Str::new(candidate, &mut buffer),
            &mut *matcher,
            &mut indices,
        )
    })?;
    indices.sort_unstable();
    indices.dedup();
    Some(FuzzyMatch {
        score,
        indices: indices.into_iter().map(|index| index as usize).collect(),
    })
}

/// Fuzzy-rank a slice of candidate strings (used by the Command Palette).
pub fn fuzzy_rank(pattern: &str, candidates: &[&str], limit: usize) -> Vec<(usize, FuzzyMatch)> {
    if pattern.is_empty() {
        return (0..candidates.len().min(limit))
            .map(|index| {
                (
                    index,
                    FuzzyMatch {
                        score: 0,
                        indices: Vec::new(),
                    },
                )
            })
            .collect();
    }
    let parsed = Pattern::parse(pattern, CaseMatching::Ignore, Normalization::Smart);
    let mut buffer = Vec::new();
    with_cached_matcher(false, |matcher| {
        let mut scored: Vec<(usize, u32)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| {
                parsed
                    .score(Utf32Str::new(candidate, &mut buffer), &mut *matcher)
                    .map(|score| (index, score))
            })
            .collect();
        scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.truncate(limit);
        scored
            .into_iter()
            .map(|(index, score)| {
                let candidate = candidates[index];
                let mut indices = Vec::new();
                buffer.clear();
                let _ = parsed.indices(
                    Utf32Str::new(candidate, &mut buffer),
                    &mut *matcher,
                    &mut indices,
                );
                indices.sort_unstable();
                indices.dedup();
                (
                    index,
                    FuzzyMatch {
                        score,
                        indices: indices.into_iter().map(|value| value as usize).collect(),
                    },
                )
            })
            .collect()
    })
}

fn search_file_index(index: &FileIndex, query: &str, limit: usize) -> Vec<FileSearchMatch> {
    if limit == 0 {
        return Vec::new();
    }
    let (pattern_text, line) = parse_line_suffix(query);
    if pattern_text.is_empty() {
        return index
            .files
            .iter()
            .take(limit)
            .map(|file| FileSearchMatch {
                relative_path: file.relative_path.clone(),
                path: file.path.clone(),
                line,
                score: 0,
                match_indices: Vec::new(),
            })
            .collect();
    }
    let pattern = Pattern::parse(pattern_text, CaseMatching::Ignore, Normalization::Smart);
    let mut buffer = Vec::new();
    with_cached_matcher(true, |matcher| {
        let mut scored: Vec<(usize, u32)> = index
            .files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| {
                pattern
                    .score(
                        Utf32Str::new(&file.relative_path, &mut buffer),
                        &mut *matcher,
                    )
                    .map(|score| (index, score))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| {
                    index.files[a.0]
                        .relative_path
                        .len()
                        .cmp(&index.files[b.0].relative_path.len())
                })
                .then_with(|| {
                    index.files[a.0]
                        .relative_path
                        .cmp(&index.files[b.0].relative_path)
                })
        });
        scored.truncate(limit);
        scored
            .into_iter()
            .map(|(file_index, score)| {
                let file = &index.files[file_index];
                let mut indices = Vec::new();
                buffer.clear();
                let _ = pattern.indices(
                    Utf32Str::new(&file.relative_path, &mut buffer),
                    &mut *matcher,
                    &mut indices,
                );
                indices.sort_unstable();
                indices.dedup();
                FileSearchMatch {
                    relative_path: file.relative_path.clone(),
                    path: file.path.clone(),
                    line,
                    score,
                    match_indices: indices.into_iter().map(|value| value as usize).collect(),
                }
            })
            .collect()
    })
}

/// Options for workspace global search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    pub regex: bool,
    pub case_sensitive: bool,
    pub max_results: usize,
    pub max_file_matches: usize,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            regex: false,
            case_sensitive: false,
            max_results: 1000,
            max_file_matches: 100,
        }
    }
}

/// One matching line (with one occurrence per entry when a line contains
/// multiple hits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// Zero-based line number.
    pub line: usize,
    /// Zero-based character column of the hit.
    pub column: usize,
    /// Hit length in characters.
    pub length: usize,
    /// The matching line text without trailing line terminator.
    pub line_text: String,
}

impl SearchMatch {
    pub fn end_column(&self) -> usize {
        self.column.saturating_add(self.length)
    }
}

/// All matches within one file, grouped for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchResult {
    pub relative_path: String,
    pub path: PathBuf,
    pub matches: Vec<SearchMatch>,
}

/// Summary returned when a search job finishes or is cancelled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchSummary {
    pub files: usize,
    pub matches: usize,
    pub truncated: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

/// Completed synchronous search outcome.
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    pub results: Vec<FileSearchResult>,
    pub summary: SearchSummary,
}

/// Events emitted by background search workers.
#[derive(Debug, Clone)]
pub enum SearchEvent {
    FileIndexReady { id: u64, index: Arc<FileIndex> },
    SearchFileResult { id: u64, result: FileSearchResult },
    SearchFinished { id: u64, summary: SearchSummary },
}

/// Handle allowing a UI caller to cancel an in-flight background search.
#[derive(Debug, Clone)]
pub struct SearchHandle {
    cancel: Arc<AtomicBool>,
}

impl SearchHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

fn build_regex(query: &str, options: &SearchOptions) -> Result<regex::Regex, SearchError> {
    let pattern = if options.regex {
        query.to_owned()
    } else {
        regex::escape(query)
    };
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(!options.case_sensitive)
        .multi_line(false)
        .dot_matches_new_line(false)
        .size_limit(10 * 1024 * 1024)
        .build()
        .map_err(|error| SearchError::Pattern(error.to_string()))
}

fn build_grep_matcher(
    query: &str,
    options: &SearchOptions,
) -> Result<grep_regex::RegexMatcher, SearchError> {
    let mut builder = RegexMatcherBuilder::new();
    builder.case_insensitive(!options.case_sensitive);
    builder.multi_line(true);
    builder.crlf(true);
    // Keep the matcher's line terminator unset so grep-searcher's default
    // `\n` terminator matches; crlf mode still makes `$` accept `\r\n`.
    builder.line_terminator(None);
    if !options.regex {
        builder.fixed_strings(true);
    }
    builder
        .build(query)
        .map_err(|error| SearchError::Pattern(error.to_string()))
}

/// Skip files larger than this during workspace text search.
const MAX_SEARCH_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn search_pattern_error(error: SearchError, query: &str) -> String {
    match &error {
        SearchError::Pattern(message) if message.trim().is_empty() => {
            format!("invalid search pattern: {query}")
        }
        _ => {
            let message = error.to_string();
            if message.trim().is_empty() {
                format!("invalid search pattern: {query}")
            } else {
                message
            }
        }
    }
}

#[derive(Default)]
struct SinkState {
    matches: Vec<SearchMatch>,
    file_truncated: bool,
}

struct FileSearchSink {
    state: Arc<Mutex<SinkState>>,
    regex: regex::Regex,
    max_file_matches: usize,
    cancel: Arc<AtomicBool>,
}

impl Sink for FileSearchSink {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let line_number = mat
            .line_number()
            .map(|number| number.saturating_sub(1) as usize)
            .unwrap_or(0);
        let raw_line = String::from_utf8_lossy(mat.bytes());
        let line_text = raw_line.trim_end_matches(['\r', '\n']).to_owned();
        for found in self.regex.find_iter(&line_text) {
            if found.start() == found.end() {
                continue;
            }
            if state.matches.len() >= self.max_file_matches {
                // Only report truncation once an extra occurrence is actually
                // observed beyond the limit.
                state.file_truncated = true;
                return Ok(false);
            }
            let column = line_text[..found.start()].chars().count();
            let length = found.as_str().chars().count();
            state.matches.push(SearchMatch {
                line: line_number,
                column,
                length,
                line_text: line_text.clone(),
            });
        }
        Ok(true)
    }
}

fn search_one_file(
    path: &Path,
    relative_path: String,
    matcher: &grep_regex::RegexMatcher,
    regex: &regex::Regex,
    searcher: &mut grep_searcher::Searcher,
    max_file_matches: usize,
    cancel: &Arc<AtomicBool>,
) -> Option<(FileSearchResult, bool)> {
    let state = Arc::new(Mutex::new(SinkState::default()));
    let sink = FileSearchSink {
        state: state.clone(),
        regex: regex.clone(),
        max_file_matches: max_file_matches.max(1),
        cancel: cancel.clone(),
    };
    let _ = searcher.search_path(matcher, path, sink);
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.matches.is_empty() {
        return None;
    }
    let truncated = state.file_truncated;
    let matches = std::mem::take(&mut state.matches);
    Some((
        FileSearchResult {
            relative_path,
            path: path.to_path_buf(),
            matches,
        },
        truncated,
    ))
}

fn run_walk_search(
    root: &Path,
    query: &str,
    options: &SearchOptions,
    cancel: Arc<AtomicBool>,
    emit: Arc<dyn Fn(FileSearchResult) + Send + Sync>,
) -> SearchSummary {
    let mut summary = SearchSummary::default();
    if !root.is_dir() {
        summary.error = Some(format!(
            "workspace root is not a directory: {}",
            root.display()
        ));
        return summary;
    }
    if cancel.load(Ordering::Relaxed) {
        summary.cancelled = true;
        return summary;
    }
    let regex = match build_regex(query, options) {
        Ok(regex) => Arc::new(regex),
        Err(error) => {
            summary.error = Some(search_pattern_error(error, query));
            return summary;
        }
    };
    let matcher = match build_grep_matcher(query, options) {
        Ok(matcher) => Arc::new(matcher),
        Err(error) => {
            summary.error = Some(search_pattern_error(error, query));
            return summary;
        }
    };
    if options.max_results == 0 {
        return summary;
    }
    let max_file_matches = if options.max_file_matches == 0 {
        usize::MAX
    } else {
        options.max_file_matches
    };
    let total_matches = Arc::new(AtomicUsize::new(0));
    let total_files = Arc::new(AtomicUsize::new(0));
    let truncated = Arc::new(AtomicBool::new(false));
    let max_results = options.max_results;
    let walk = workspace_walk_builder(root).build_parallel();
    let root_owned = root.to_path_buf();
    walk.run(|| {
        let root = root_owned.clone();
        let cancel = cancel.clone();
        let emit = emit.clone();
        let total_matches = total_matches.clone();
        let total_files = total_files.clone();
        let truncated = truncated.clone();
        let regex = regex.clone();
        let matcher = matcher.clone();
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .build();
        Box::new(move |result| {
            if cancel.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = result else {
                return WalkState::Continue;
            };
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_file()) {
                return WalkState::Continue;
            }
            if entry
                .metadata()
                .is_ok_and(|metadata| metadata.len() > MAX_SEARCH_FILE_BYTES)
            {
                return WalkState::Continue;
            }
            let Ok(relative) = entry.path().strip_prefix(&root) else {
                return WalkState::Continue;
            };
            let relative_path = normalize_display_path(relative);
            // Once the global limit is reached we only need to know whether any
            // additional match exists, so stop each probe file at its first hit.
            let probe_only = total_matches.load(Ordering::Relaxed) >= max_results;
            let file_limit = if probe_only { 1 } else { max_file_matches };
            let Some((mut file_result, file_truncated)) = search_one_file(
                entry.path(),
                relative_path,
                &matcher,
                &regex,
                &mut searcher,
                file_limit,
                &cancel,
            ) else {
                return WalkState::Continue;
            };
            if cancel.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            if file_truncated {
                truncated.store(true, Ordering::Relaxed);
            }
            let mut allowed = file_result.matches.len();
            let mut stop_after = false;
            loop {
                let current = total_matches.load(Ordering::Relaxed);
                if current >= max_results {
                    allowed = 0;
                    truncated.store(true, Ordering::Relaxed);
                    stop_after = true;
                    break;
                }
                let take = allowed.min(max_results - current);
                if total_matches
                    .compare_exchange(
                        current,
                        current + take,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    if take < allowed {
                        allowed = take;
                        truncated.store(true, Ordering::Relaxed);
                        stop_after = true;
                    }
                    break;
                }
            }
            if allowed == 0 {
                return if stop_after {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                };
            }
            if allowed < file_result.matches.len() {
                file_result.matches.truncate(allowed);
            }
            total_files.fetch_add(1, Ordering::Relaxed);
            emit(file_result);
            if stop_after {
                WalkState::Quit
            } else {
                WalkState::Continue
            }
        })
    });
    summary.files = total_files.load(Ordering::Relaxed);
    summary.matches = total_matches.load(Ordering::Relaxed);
    summary.truncated = truncated.load(Ordering::Relaxed);
    summary.cancelled = cancel.load(Ordering::Relaxed);
    summary
}

/// Blocking workspace search used by tests and ad-hoc callers. Results are
/// sorted by relative path for deterministic output.
pub fn search_workspace_blocking(
    root: &Path,
    query: &str,
    options: &SearchOptions,
    cancel: Arc<AtomicBool>,
) -> SearchOutcome {
    let collected: Arc<Mutex<Vec<FileSearchResult>>> = Arc::new(Mutex::new(Vec::new()));
    let collected_clone = collected.clone();
    let emit = Arc::new(move |result: FileSearchResult| {
        collected_clone
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(result);
    });
    let summary = run_walk_search(root, query, options, cancel, emit);
    let mut results = std::mem::take(
        &mut *collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    results.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    SearchOutcome { results, summary }
}

/// Scan the workspace file index on a background thread and send
/// [`SearchEvent::FileIndexReady`] when complete.
pub fn spawn_file_index(root: PathBuf, id: u64, tx: UnboundedSender<SearchEvent>) {
    std::thread::spawn(move || {
        let index = Arc::new(FileIndex::scan(&root));
        let _ = tx.send(SearchEvent::FileIndexReady { id, index });
    });
}

/// Short coalescing window so rapid keystrokes cancel superseded searches
/// before they touch the filesystem.
const SPAWN_SEARCH_DEBOUNCE: Duration = Duration::from_millis(60);

/// Run a global search on background worker threads (via `ignore`'s parallel
/// walker) and stream per-file results plus a final summary over `tx`.
pub fn spawn_search(
    root: PathBuf,
    id: u64,
    query: String,
    options: SearchOptions,
    tx: UnboundedSender<SearchEvent>,
) -> SearchHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = cancel.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + SPAWN_SEARCH_DEBOUNCE;
        while Instant::now() < deadline {
            if cancel_thread.load(Ordering::Relaxed) {
                let summary = SearchSummary {
                    cancelled: true,
                    ..SearchSummary::default()
                };
                let _ = tx.send(SearchEvent::SearchFinished { id, summary });
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let tx_emit = tx.clone();
        let emit = Arc::new(move |result: FileSearchResult| {
            let _ = tx_emit.send(SearchEvent::SearchFileResult { id, result });
        });
        let summary = run_walk_search(&root, &query, &options, cancel_thread, emit);
        let _ = tx.send(SearchEvent::SearchFinished { id, summary });
    });
    SearchHandle { cancel }
}

/// Build a simple map of relative path to first match line for tests or
/// external navigation helpers.
pub fn group_first_lines(outcome: &SearchOutcome) -> BTreeMap<String, usize> {
    outcome
        .results
        .iter()
        .filter_map(|file| {
            file.matches
                .first()
                .map(|matched| (file.relative_path.clone(), matched.line))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn quick_open_fuzzy_ranks_and_highlights_line_suffix() {
        let root = Path::new("/workspace");
        let index = FileIndex::from_paths(
            root,
            [
                root.join("src/app/main.rs"),
                root.join("docs/mainframe.txt"),
                root.join("src/main.rs"),
                root.join("README.md"),
            ],
        );
        let results = index.search("main", 10);
        assert!(!results.is_empty());
        assert_eq!(results[0].relative_path, "src/main.rs");
        assert!(!results[0].match_indices.is_empty());
        assert!(
            results
                .iter()
                .any(|item| item.relative_path == "src/app/main.rs")
        );
        assert!(results.iter().all(|item| item.line.is_none()));

        let results = index.search("main:42", 10);
        assert!(!results.is_empty());
        assert!(results.iter().all(|item| item.line == Some(42)));

        let suffix = parse_line_suffix("src/main.rs:12");
        assert_eq!(suffix, ("src/main.rs", Some(12)));
        assert_eq!(parse_line_suffix("path:abc"), ("path:abc", None));
        assert_eq!(parse_line_suffix("path:0"), ("path:0", None));
    }

    #[test]
    fn quick_open_scan_respects_gitignore_and_ignored_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "ignored.txt\nignored_dir/\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("README.md"), "# demo\n").unwrap();
        fs::write(root.join("ignored.txt"), "no\n").unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(root.join("ignored_dir/hidden.txt"), "no\n").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(root.join("target/debug/out.txt"), "no\n").unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "no\n").unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/config"), "no\n").unwrap();

        let index = FileIndex::scan(root);
        let paths: Vec<&str> = index
            .files()
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"README.md"));
        assert!(!paths.contains(&"ignored.txt"));
        assert!(!paths.iter().any(|path| path.contains("ignored_dir")));
        assert!(!paths.iter().any(|path| path.starts_with("target/")));
        assert!(!paths.iter().any(|path| path.starts_with("node_modules/")));
        assert!(!paths.iter().any(|path| path.starts_with(".git/")));
    }

    #[test]
    fn global_search_finds_grouped_matches_with_columns_and_options() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    let Foo = foo(1);\n    // foo bar\n}\n",
        )
        .unwrap();
        fs::write(root.join("README.md"), "foo in readme\n").unwrap();
        fs::write(root.join("ignored.txt"), "foo\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let outcome =
            search_workspace_blocking(root, "foo", &SearchOptions::default(), cancel.clone());
        assert_eq!(outcome.summary.error, None);
        assert_eq!(outcome.summary.files, 2);
        assert_eq!(outcome.summary.matches, 4);
        assert!(!outcome.summary.truncated);
        let main = outcome
            .results
            .iter()
            .find(|result| result.relative_path == "src/main.rs")
            .unwrap();
        assert_eq!(main.matches.len(), 3);
        assert_eq!(main.matches[0].line, 1);
        assert_eq!(main.matches[0].column, 8);
        assert_eq!(main.matches[0].line_text, "    let Foo = foo(1);");
        assert_eq!(main.matches[1].line, 1);
        assert_eq!(main.matches[1].column, 14);
        assert_eq!(main.matches[2].line, 2);
        assert_eq!(
            outcome
                .results
                .iter()
                .find(|result| result.relative_path == "README.md")
                .unwrap()
                .matches
                .len(),
            1
        );

        let case = search_workspace_blocking(
            root,
            "Foo",
            &SearchOptions {
                case_sensitive: true,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(case.summary.matches, 1);

        let regex = search_workspace_blocking(
            root,
            "f.o\\(\\d\\)",
            &SearchOptions {
                regex: true,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(regex.summary.matches, 1);
        assert_eq!(regex.results[0].matches[0].line, 1);

        let invalid = search_workspace_blocking(
            root,
            "(",
            &SearchOptions {
                regex: true,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert!(invalid.summary.error.is_some());
    }

    #[test]
    fn global_search_honors_result_limits_and_ignored_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("many.txt"),
            (0..20).map(|_| "needle\n").collect::<String>(),
        )
        .unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/ignored.txt"), "needle\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 5,
                max_file_matches: 3,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert!(outcome.summary.truncated);
        assert!(outcome.summary.matches <= 5);
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].relative_path, "many.txt");
        assert!(outcome.results[0].matches.len() <= 3);
    }

    #[test]
    fn global_search_honors_pre_cancelled_token() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "needle\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let outcome = search_workspace_blocking(
            temp.path(),
            "needle",
            &SearchOptions::default(),
            cancel.clone(),
        );
        assert!(outcome.summary.cancelled);
        assert!(outcome.results.is_empty());
        assert_eq!(outcome.summary.matches, 0);
    }

    #[tokio::test]
    async fn async_workers_emit_index_results_and_summary() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        fs::write(root.join("a.txt"), "hello world\n").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_file_index(root.clone(), 11, tx.clone());
        match rx.recv().await.unwrap() {
            SearchEvent::FileIndexReady { id, index } => {
                assert_eq!(id, 11);
                assert_eq!(index.len(), 1);
                assert_eq!(index.files()[0].relative_path, "a.txt");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let handle = spawn_search(root, 7, "hello".to_owned(), SearchOptions::default(), tx);
        let mut saw_result = false;
        let mut saw_finished = false;
        while let Some(event) = rx.recv().await {
            match event {
                SearchEvent::SearchFileResult { id, result } => {
                    assert_eq!(id, 7);
                    assert_eq!(result.relative_path, "a.txt");
                    assert_eq!(result.matches[0].line, 0);
                    saw_result = true;
                }
                SearchEvent::SearchFinished { id, summary } => {
                    assert_eq!(id, 7);
                    assert_eq!(summary.matches, 1);
                    assert_eq!(summary.files, 1);
                    saw_finished = true;
                    break;
                }
                SearchEvent::FileIndexReady { .. } => {}
            }
        }
        assert!(saw_result && saw_finished);
        assert!(!handle.is_cancelled());
    }

    #[tokio::test]
    async fn spawned_search_handle_cancel_sets_flag_and_still_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        fs::write(root.join("a.txt"), "needle\n").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = spawn_search(root, 42, "needle".to_owned(), SearchOptions::default(), tx);
        assert!(!handle.is_cancelled());
        handle.cancel();
        assert!(handle.is_cancelled());

        let mut finished = false;
        while let Some(event) = rx.recv().await {
            match event {
                SearchEvent::SearchFileResult { .. } => {
                    panic!("cancelled search must not emit file results");
                }
                SearchEvent::SearchFinished { id, summary } => {
                    assert_eq!(id, 42);
                    assert!(summary.cancelled, "summary must report cancellation");
                    assert_eq!(summary.matches, 0);
                    finished = true;
                    break;
                }
                SearchEvent::FileIndexReady { .. } => {}
            }
        }
        assert!(finished);
    }

    #[test]
    fn global_search_truncated_only_when_extra_matches_are_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("a.txt"),
            (0..2).map(|_| "needle\n").collect::<String>(),
        )
        .unwrap();
        fs::write(
            root.join("b.txt"),
            (0..3).map(|_| "needle\n").collect::<String>(),
        )
        .unwrap();
        fs::write(root.join("z.txt"), "nothing here\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        // Exactly at the global limit: no extra match exists, so not truncated.
        let exact = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 5,
                max_file_matches: 100,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(exact.summary.matches, 5);
        assert_eq!(exact.summary.files, 2);
        assert!(
            !exact.summary.truncated,
            "reaching the limit exactly must not report truncation"
        );

        // One more match than the global limit: truncated.
        let over_global = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 4,
                max_file_matches: 100,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(over_global.summary.matches, 4);
        assert!(over_global.summary.truncated);

        // Exactly at the per-file limit with no more hits in that file.
        let exact_file = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 100,
                max_file_matches: 3,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(exact_file.summary.matches, 5);
        assert_eq!(exact_file.summary.files, 2);
        assert!(
            !exact_file.summary.truncated,
            "exact per-file limit without extra occurrences must not truncate"
        );

        // One extra occurrence in b.txt beyond the per-file limit.
        let over_file = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 100,
                max_file_matches: 2,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(over_file.summary.matches, 4);
        assert!(over_file.summary.truncated);
        let b_result = over_file
            .results
            .iter()
            .find(|result| result.relative_path == "b.txt")
            .unwrap();
        assert_eq!(b_result.matches.len(), 2);
    }

    #[test]
    fn global_search_exact_limit_with_multiple_hits_on_one_line() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("one.txt"), "needle needle needle\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let exact = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 3,
                max_file_matches: 3,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(exact.summary.matches, 3);
        assert!(!exact.summary.truncated);

        let over = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 3,
                max_file_matches: 2,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(over.summary.matches, 2);
        assert!(over.summary.truncated);
    }

    #[test]
    fn fuzzy_match_and_rank_highlight_indices() {
        let matched = fuzzy_match("mrs", "src/main.rs").unwrap();
        assert_eq!(matched.indices.len(), 3);
        assert!(matched.indices.windows(2).all(|pair| pair[0] < pair[1]));
        let ranked = fuzzy_rank("tog", &["Toggle Sidebar", "Open File", "Toggle Dock"], 10);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].0, 0);
    }

    #[test]
    fn regex_line_anchors_and_crlf_are_supported() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("anchors.txt"),
            "foo first\nlast foo\nmiddle foo middle\n",
        )
        .unwrap();
        fs::write(root.join("crlf.txt"), "foo\r\nbar foo\r\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let options = SearchOptions {
            regex: true,
            ..SearchOptions::default()
        };

        let start = search_workspace_blocking(root, "^foo", &options, cancel.clone());
        assert_eq!(start.summary.error, None);
        let mut start_hits: Vec<(String, usize)> = start
            .results
            .iter()
            .flat_map(|file| {
                file.matches
                    .iter()
                    .map(|matched| (file.relative_path.clone(), matched.line))
            })
            .collect();
        start_hits.sort();
        assert_eq!(
            start_hits,
            vec![("anchors.txt".to_owned(), 0), ("crlf.txt".to_owned(), 0)]
        );

        let end = search_workspace_blocking(root, "foo$", &options, cancel.clone());
        assert_eq!(end.summary.error, None);
        let mut end_hits: Vec<(String, usize)> = end
            .results
            .iter()
            .flat_map(|file| {
                file.matches
                    .iter()
                    .map(|matched| (file.relative_path.clone(), matched.line))
            })
            .collect();
        end_hits.sort();
        assert_eq!(
            end_hits,
            vec![
                ("anchors.txt".to_owned(), 1),
                ("crlf.txt".to_owned(), 0),
                ("crlf.txt".to_owned(), 1)
            ]
        );
        for result in &end.results {
            for matched in &result.matches {
                assert!(!matched.line_text.contains('\r'), "{:?}", matched.line_text);
                assert!(!matched.line_text.contains('\n'), "{:?}", matched.line_text);
            }
        }

        let exact_crlf = search_workspace_blocking(root, "^foo$", &options, cancel.clone());
        assert_eq!(exact_crlf.summary.error, None);
        assert_eq!(exact_crlf.summary.matches, 1);
        assert_eq!(exact_crlf.results[0].relative_path, "crlf.txt");
        assert_eq!(exact_crlf.results[0].matches[0].line_text, "foo");
    }

    #[test]
    fn invalid_regex_reports_non_empty_error() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "needle\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let invalid = search_workspace_blocking(
            temp.path(),
            "(",
            &SearchOptions {
                regex: true,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        let error = invalid.summary.error.expect("error must be reported");
        assert!(!error.trim().is_empty(), "error must not be empty");
        assert!(invalid.results.is_empty());
        assert_eq!(invalid.summary.matches, 0);
    }

    #[test]
    fn cancelling_during_traversal_stops_emitting_results() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for index in 0..300 {
            let content = (0..200).map(|_| "needle\n").collect::<String>();
            fs::write(root.join(format!("file-{index:03}.txt")), content).unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let emitted: Arc<Mutex<Vec<FileSearchResult>>> = Arc::new(Mutex::new(Vec::new()));
        let emitted_clone = emitted.clone();
        let cancel_emit = cancel.clone();
        let emit = Arc::new(move |result: FileSearchResult| {
            emitted_clone
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(result);
            cancel_emit.store(true, Ordering::Relaxed);
        });
        let summary = run_walk_search(root, "needle", &SearchOptions::default(), cancel, emit);
        assert!(summary.cancelled);
        let results = emitted.lock().unwrap();
        assert!(!results.is_empty(), "the first result should be emitted");
        assert!(
            results.len() < 300,
            "cancellation must stop further file results (got {})",
            results.len()
        );
        assert_eq!(summary.files, results.len());
        let emitted_matches: usize = results.iter().map(|result| result.matches.len()).sum();
        assert_eq!(summary.matches, emitted_matches);
    }

    #[test]
    fn zero_limits_disable_results_or_per_file_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("many.txt"),
            (0..20).map(|_| "needle\n").collect::<String>(),
        )
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let no_results = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 0,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(no_results.summary.error, None);
        assert_eq!(no_results.summary.matches, 0);
        assert_eq!(no_results.summary.files, 0);
        assert!(!no_results.summary.truncated);
        assert!(no_results.results.is_empty());

        let unlimited_file = search_workspace_blocking(
            root,
            "needle",
            &SearchOptions {
                max_results: 1000,
                max_file_matches: 0,
                ..SearchOptions::default()
            },
            cancel.clone(),
        );
        assert_eq!(unlimited_file.summary.error, None);
        assert_eq!(unlimited_file.summary.matches, 20);
        assert_eq!(unlimited_file.results.len(), 1);
        assert_eq!(unlimited_file.results[0].matches.len(), 20);
        assert!(!unlimited_file.summary.truncated);
    }

    #[test]
    fn workspace_walk_honors_parent_gitignore() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path();
        fs::write(parent.join(".gitignore"), "secret.txt\n").unwrap();
        let root = parent.join("child");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("secret.txt"), "no\n").unwrap();
        fs::write(root.join("keep.txt"), "yes\n").unwrap();
        let index = FileIndex::scan(&root);
        let paths: Vec<&str> = index
            .files()
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert!(paths.contains(&"keep.txt"), "{paths:?}");
        assert!(!paths.contains(&"secret.txt"), "{paths:?}");
    }

    #[test]
    fn oversized_files_are_skipped() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let big = root.join("big.txt");
        let mut file = fs::File::create(&big).unwrap();
        file.write_all(b"needle\n").unwrap();
        file.set_len(MAX_SEARCH_FILE_BYTES + 1).unwrap();
        drop(file);
        fs::write(root.join("small.txt"), "needle\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = search_workspace_blocking(root, "needle", &SearchOptions::default(), cancel);
        assert_eq!(outcome.summary.error, None);
        assert_eq!(outcome.summary.matches, 1);
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].relative_path, "small.txt");
    }
}
