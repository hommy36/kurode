//! Tree-sitter incremental syntax highlighting for Kurode.
//!
//! `SyntaxState` owns one incremental parse tree per open document. Edits are
//! applied with `Tree::edit` and reparsed against the previous tree; rendering
//! only queries the visible line range, never the whole file.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use kurode_core::{Document, Language, TextBuffer};
use tokio::sync::mpsc::UnboundedSender;
use tree_sitter::{
    InputEdit, Language as TsLanguage, Parser, Point, Query, QueryCursor, StreamingIterator, Tree,
};

/// Documents larger than this are initially parsed on a background thread so
/// opening them never stalls the UI event loop.
pub const BACKGROUND_PARSE_THRESHOLD: usize = 64 * 1024;

/// Documents larger than this skip syntax highlighting entirely to avoid
/// pathological parse times and memory use.
pub const MAX_SYNTAX_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Language selected for tree-sitter highlighting. Extensions that use a
/// distinct grammar (`.tsx`, `.jsx`) are separated from their base language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SyntaxLanguage {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
    C,
    Cpp,
    Markdown,
    Json,
    Toml,
    #[default]
    PlainText,
}

impl SyntaxLanguage {
    pub fn from_core(language: Language) -> Self {
        match language {
            Language::Rust => Self::Rust,
            Language::TypeScript => Self::TypeScript,
            Language::JavaScript => Self::JavaScript,
            Language::Python => Self::Python,
            Language::C => Self::C,
            Language::Cpp => Self::Cpp,
            Language::Markdown => Self::Markdown,
            Language::Json => Self::Json,
            Language::Toml => Self::Toml,
            Language::PlainText => Self::PlainText,
        }
    }

    pub fn from_path(path: &Path) -> Self {
        let base = Self::from_core(Language::from_path(path));
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "tsx" => Self::Tsx,
            "jsx" => Self::Jsx,
            _ => base,
        }
    }

    pub fn from_document(document: &Document) -> Self {
        let base = Self::from_core(document.language());
        let extension = document
            .path()
            .and_then(|path| path.extension())
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        if extension.eq_ignore_ascii_case("tsx") {
            Self::Tsx
        } else if extension.eq_ignore_ascii_case("jsx") {
            Self::Jsx
        } else {
            base
        }
    }

    pub fn is_highlighted(self) -> bool {
        !matches!(self, Self::PlainText)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript",
            Self::Tsx => "TSX",
            Self::JavaScript => "JavaScript",
            Self::Jsx => "JSX",
            Self::Python => "Python",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::PlainText => "Plain Text",
        }
    }

    fn ts_language(self) -> Option<TsLanguage> {
        let language: TsLanguage = match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript | Self::Jsx => tree_sitter_javascript::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::C => tree_sitter_c::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Self::Markdown => tree_sitter_md::LANGUAGE.into(),
            Self::Json => tree_sitter_json::LANGUAGE.into(),
            Self::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Self::PlainText => return None,
        };
        Some(language)
    }

    fn query_sources(self) -> Vec<&'static str> {
        match self {
            Self::Rust => vec![tree_sitter_rust::HIGHLIGHTS_QUERY],
            Self::TypeScript => vec![
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY,
            ],
            Self::Tsx => vec![
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
            ],
            Self::JavaScript | Self::Jsx => vec![
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
            ],
            Self::Python => vec![tree_sitter_python::HIGHLIGHTS_QUERY],
            Self::C => vec![tree_sitter_c::HIGHLIGHT_QUERY],
            Self::Cpp => vec![
                tree_sitter_c::HIGHLIGHT_QUERY,
                tree_sitter_cpp::HIGHLIGHT_QUERY,
            ],
            Self::Markdown => vec![tree_sitter_md::HIGHLIGHT_QUERY_BLOCK],
            Self::Json => vec![tree_sitter_json::HIGHLIGHTS_QUERY],
            Self::Toml => vec![tree_sitter_toml_ng::HIGHLIGHTS_QUERY],
            Self::PlainText => Vec::new(),
        }
    }
}

/// Semantic token category mapped onto `Theme` syntax colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxToken {
    Keyword,
    String,
    Comment,
    Type,
    Function,
    Number,
    Operator,
    Constant,
    Property,
    Variable,
    Attribute,
    Heading,
    Punctuation,
    Literal,
}

/// One highlighted character range within a line (zero-based char columns,
/// end exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start_char: usize,
    pub end_char: usize,
    pub token: SyntaxToken,
}

/// Highlight spans for one logical line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineHighlight {
    pub spans: Vec<HighlightSpan>,
}

/// Visible-range highlight cache. `start_line` is the absolute zero-based line
/// number of `lines[0]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineHighlights {
    start_line: usize,
    lines: Vec<LineHighlight>,
}

impl LineHighlights {
    pub fn new(start_line: usize, lines: Vec<LineHighlight>) -> Self {
        Self { start_line, lines }
    }

    pub fn empty(start_line: usize) -> Self {
        Self {
            start_line,
            lines: Vec::new(),
        }
    }

    pub fn start_line(&self) -> usize {
        self.start_line
    }

    pub fn lines(&self) -> &[LineHighlight] {
        &self.lines
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Spans for an absolute zero-based document line. Returns an empty slice
    /// when the line is outside the queried visible range.
    pub fn spans_for_line(&self, line: usize) -> &[HighlightSpan] {
        line.checked_sub(self.start_line)
            .and_then(|index| self.lines.get(index))
            .map(|highlight| highlight.spans.as_slice())
            .unwrap_or(&[])
    }
}

#[derive(Debug)]
struct CompiledQueries {
    queries: Vec<Query>,
    capture_tokens: Vec<Vec<Option<SyntaxToken>>>,
}

#[derive(Debug, Clone)]
struct RawSpan {
    start_char: usize,
    end_char: usize,
    token: SyntaxToken,
}

fn capture_token(name: &str) -> Option<SyntaxToken> {
    if name == "none" {
        return None;
    }
    if name == "escape" || name == "string.escape" || name.starts_with("string") {
        if name == "string.special.key" {
            return Some(SyntaxToken::Property);
        }
        return Some(SyntaxToken::String);
    }
    if name.starts_with("comment") {
        return Some(SyntaxToken::Comment);
    }
    if name.starts_with("keyword") {
        return Some(SyntaxToken::Keyword);
    }
    if name.starts_with("type") || name == "constructor" {
        return Some(SyntaxToken::Type);
    }
    if name.starts_with("function") {
        return Some(SyntaxToken::Function);
    }
    if name == "number" || name == "integer" || name == "float" {
        return Some(SyntaxToken::Number);
    }
    if name.starts_with("operator") {
        return Some(SyntaxToken::Operator);
    }
    if name.starts_with("constant") || name == "boolean" {
        return Some(SyntaxToken::Constant);
    }
    if name.starts_with("property") || name == "field" {
        return Some(SyntaxToken::Property);
    }
    if name.starts_with("attribute") || name == "label" {
        return Some(SyntaxToken::Attribute);
    }
    if name.starts_with("variable") {
        return Some(SyntaxToken::Variable);
    }
    if name == "text.title" || name.starts_with("heading") {
        return Some(SyntaxToken::Heading);
    }
    if name.starts_with("text.literal") {
        return Some(SyntaxToken::Literal);
    }
    if name.starts_with("text.uri") || name.starts_with("text.reference") {
        return Some(SyntaxToken::String);
    }
    if name.starts_with("text.emphasis") || name.starts_with("text.strong") {
        return Some(SyntaxToken::Keyword);
    }
    if name.starts_with("punctuation") || name == "delimiter" {
        return Some(SyntaxToken::Punctuation);
    }
    if name.starts_with("tag") {
        return Some(SyntaxToken::Function);
    }
    if name == "embedded" {
        return Some(SyntaxToken::String);
    }
    None
}

fn refined_token(token: SyntaxToken, node_kind: &str) -> SyntaxToken {
    if node_kind.contains("integer") || node_kind.contains("float") || node_kind == "number" {
        return SyntaxToken::Number;
    }
    if node_kind == "boolean" || node_kind == "boolean_literal" {
        return SyntaxToken::Constant;
    }
    token
}

fn compiled_queries(language: SyntaxLanguage) -> Option<Arc<CompiledQueries>> {
    static CACHE: OnceLock<Mutex<HashMap<SyntaxLanguage, Option<Arc<CompiledQueries>>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get(&language) {
            return entry.clone();
        }
    }
    // Compile outside the global lock so a slow query build in one language
    // does not block lookups or compilation of other languages.
    let compiled = build_compiled_queries(language).map(Arc::new);
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = guard.get(&language) {
        return entry.clone();
    }
    guard.insert(language, compiled.clone());
    compiled
}

fn build_compiled_queries(language: SyntaxLanguage) -> Option<CompiledQueries> {
    let ts_language = language.ts_language()?;
    let mut queries = Vec::new();
    let mut capture_tokens = Vec::new();
    for source in language.query_sources() {
        let Ok(query) = Query::new(&ts_language, source) else {
            continue;
        };
        let table: Vec<Option<SyntaxToken>> = query
            .capture_names()
            .iter()
            .map(|name| capture_token(name))
            .collect();
        queries.push(query);
        capture_tokens.push(table);
    }
    if queries.is_empty() {
        return None;
    }
    Some(CompiledQueries {
        queries,
        capture_tokens,
    })
}

/// Result of incremental synchronization between a document and a syntax
/// state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Ready,
    /// The document is large and has no tree yet; the caller should parse
    /// `text` on a background thread and deliver a [`SyntaxParseResult`].
    /// `state_id` is the buffer's monotonic `revision()`.
    NeedsBackground {
        state_id: u64,
        text: String,
    },
    /// A background parse for the current document state is already in flight.
    PendingBackground,
}

/// A collapsible line range (`start_line`..=`end_line`, zero-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FoldRange {
    pub start_line: usize,
    pub end_line: usize,
}

impl FoldRange {
    /// Whether the range hides at least one line.
    pub fn is_valid(&self) -> bool {
        self.end_line > self.start_line
    }

    /// Number of hidden lines when folded.
    pub fn line_count(&self) -> usize {
        self.end_line.saturating_sub(self.start_line)
    }
}

/// Compute fold ranges for `text` using a fresh parse (convenience for
/// tests and callers without a live `SyntaxState`).
pub fn compute_fold_ranges(language: SyntaxLanguage, text: &str) -> Vec<FoldRange> {
    if !language.is_highlighted() || text.len() > MAX_SYNTAX_FILE_BYTES {
        return Vec::new();
    }
    let Some(ts_language) = language.ts_language() else {
        return Vec::new();
    };
    let mut parser = Parser::new();
    if parser.set_language(&ts_language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(text, None) else {
        return Vec::new();
    };
    fold_ranges_from_tree(language, &tree, text)
}

/// Upper bound on named syntax nodes visited while computing fold ranges for
/// one document state. Files are already bounded by [`MAX_SYNTAX_FILE_BYTES`];
/// this guards pathological trees and keeps incremental fold recomputation
/// time predictable. It is far above normal files (and the 8000-function
/// stress test), so regular documents always fold completely.
const MAX_FOLD_NODES: usize = 1_000_000;

fn record_fold(best: &mut BTreeMap<usize, usize>, start: usize, end: usize) {
    if end <= start {
        return;
    }
    best.entry(start)
        .and_modify(|existing| {
            if end > *existing {
                *existing = end;
            }
        })
        .or_insert(end);
}

/// Trim trailing blank lines from a TOML node without allocating a line table
/// for the whole document. `cursor_end` is the byte offset just past the line
/// content of `end_row` (excluding its trailing newline).
fn trim_toml_blank_tail(
    text: &str,
    start_row: usize,
    mut end_row: usize,
    mut cursor_end: usize,
) -> usize {
    while end_row > start_row {
        let cursor_end_clamped = cursor_end.min(text.len());
        let line_start = text.as_bytes()[..cursor_end_clamped]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let line = &text[line_start..cursor_end_clamped];
        if !line.trim_end_matches('\r').trim().is_empty() {
            break;
        }
        end_row -= 1;
        cursor_end = line_start.saturating_sub(1);
    }
    end_row
}

fn fold_ranges_from_tree(language: SyntaxLanguage, tree: &Tree, text: &str) -> Vec<FoldRange> {
    let root = tree.root_node();
    let max_line = root.end_position().row;
    let root_id = root.id();
    let mut best: BTreeMap<usize, usize> = BTreeMap::new();
    let mut rust_comment_rows: Vec<usize> = Vec::new();
    let mut stack = vec![root];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > MAX_FOLD_NODES {
            break;
        }
        let kind = node.kind();
        if language == SyntaxLanguage::Rust && kind == "line_comment" {
            rust_comment_rows.push(node.start_position().row);
        }
        let skip_container = matches!(
            kind,
            "block" | "statement_block" | "compound_statement" | "string_content"
        );
        if node.id() != root_id && node.is_named() && !skip_container {
            let start = node.start_position().row;
            let end_position = node.end_position();
            let adjusted_end = end_position.column == 0 && end_position.row > start;
            let mut end = if adjusted_end {
                end_position.row - 1
            } else {
                end_position.row
            };
            if language == SyntaxLanguage::Toml && end > start {
                let end_byte = node.end_byte().min(text.len());
                let cursor_end = if adjusted_end {
                    end_byte.saturating_sub(1)
                } else {
                    end_byte + text[end_byte..].find('\n').unwrap_or(text.len() - end_byte)
                };
                end = trim_toml_blank_tail(text, start, end, cursor_end);
            }
            let end = end.min(max_line);
            record_fold(&mut best, start, end);
        }
        let count = node.named_child_count();
        for index in (0..count).rev() {
            if let Some(child) = node.named_child(index as u32) {
                stack.push(child);
            }
        }
    }
    if language == SyntaxLanguage::Rust && !rust_comment_rows.is_empty() {
        rust_comment_rows.sort_unstable();
        rust_comment_rows.dedup();
        let mut block_start = rust_comment_rows[0];
        let mut block_end = block_start;
        for &row in &rust_comment_rows[1..] {
            if row == block_end + 1 {
                block_end = row;
            } else {
                record_fold(&mut best, block_start, block_end);
                block_start = row;
                block_end = row;
            }
        }
        record_fold(&mut best, block_start, block_end);
    }
    best.into_iter()
        .filter(|(start, end)| end > start)
        .map(|(start_line, end_line)| FoldRange {
            start_line,
            end_line,
        })
        .collect()
}

/// Background initial parse payload sent back to the UI loop. `state_id` is
/// the buffer revision the parse was requested for.
#[derive(Debug)]
pub struct SyntaxParseResult {
    pub key: PathBuf,
    pub state_id: u64,
    pub language: SyntaxLanguage,
    pub text: String,
    tree: Option<Tree>,
}

impl SyntaxParseResult {
    /// Fold ranges derived from this parse result (empty when parsing failed).
    pub fn fold_ranges(&self) -> Vec<FoldRange> {
        self.tree
            .as_ref()
            .map(|tree| fold_ranges_from_tree(self.language, tree, &self.text))
            .unwrap_or_default()
    }
}

/// Incremental Tree-sitter state for one open document.
pub struct SyntaxState {
    language: SyntaxLanguage,
    compiled: Option<Arc<CompiledQueries>>,
    parser: Option<Parser>,
    tree: Option<Tree>,
    text: String,
    line_index: LineIndex,
    fold_ranges: Vec<FoldRange>,
    /// Set when `invalidate` clears folds while retaining the tree/text, so a
    /// same-text sync can recompute them instead of returning a stale empty set.
    folds_stale: bool,
    /// Revision of the installed tree (the buffer's monotonic `revision()`)
    /// so clean reloads cannot masquerade as an already-parsed document.
    last_state_id: Option<u64>,
    /// Revision whose background parse failed (or was rejected as too large).
    /// While the tree is missing and the document stays at this revision,
    /// `sync_document` returns `Ready` without re-requesting a parse.
    failed_revision: Option<u64>,
    loading: bool,
    loading_state_id: Option<u64>,
    loading_text_hash: Option<u64>,
    observed_revision: Option<u64>,
    full_parses: u64,
    incremental_updates: u64,
    #[cfg(test)]
    fail_incremental_parse: bool,
}

impl fmt::Debug for SyntaxState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SyntaxState")
            .field("language", &self.language)
            .field("ready", &self.tree.is_some())
            .field("loading", &self.loading)
            .field("full_parses", &self.full_parses)
            .field("incremental_updates", &self.incremental_updates)
            .finish()
    }
}

impl SyntaxState {
    pub fn new(language: SyntaxLanguage) -> Self {
        let compiled = compiled_queries(language);
        let mut parser = Parser::new();
        let parser_ok = language
            .ts_language()
            .and_then(|ts_language| parser.set_language(&ts_language).ok())
            .is_some();
        Self {
            language,
            compiled,
            parser: parser_ok.then_some(parser),
            tree: None,
            text: String::new(),
            line_index: LineIndex::default(),
            fold_ranges: Vec::new(),
            folds_stale: false,
            last_state_id: None,
            failed_revision: None,
            loading: false,
            loading_state_id: None,
            loading_text_hash: None,
            observed_revision: None,
            full_parses: 0,
            incremental_updates: 0,
            #[cfg(test)]
            fail_incremental_parse: false,
        }
    }

    pub fn from_text(language: SyntaxLanguage, text: &str) -> Self {
        let mut state = Self::new(language);
        if state.parser.is_some() && state.compiled.is_some() {
            state.parse_full_text_owned(text.to_owned());
            state.last_state_id = None;
        }
        state
    }

    pub fn language(&self) -> SyntaxLanguage {
        self.language
    }

    pub fn is_ready(&self) -> bool {
        self.tree.is_some()
    }

    pub fn full_parses(&self) -> u64 {
        self.full_parses
    }

    pub fn incremental_updates(&self) -> u64 {
        self.incremental_updates
    }

    /// Collapsible line ranges for the currently installed syntax tree.
    pub fn fold_ranges(&self) -> &[FoldRange] {
        &self.fold_ranges
    }

    /// Mark the cached document identity as stale (used after whole-buffer
    /// clean replacements that reset the buffer identity). Any in-flight
    /// background parse is also invalidated so its result is rejected.
    pub fn invalidate(&mut self) {
        self.last_state_id = None;
        self.failed_revision = None;
        self.loading = false;
        self.loading_state_id = None;
        self.loading_text_hash = None;
        self.observed_revision = None;
        self.fold_ranges.clear();
        self.folds_stale = true;
    }

    fn parse_full_text_owned(&mut self, text: String) -> bool {
        self.loading = false;
        self.loading_state_id = None;
        self.loading_text_hash = None;
        if text.len() > MAX_SYNTAX_FILE_BYTES {
            self.tree = None;
            self.text.clear();
            self.line_index = LineIndex::default();
            self.fold_ranges.clear();
            self.last_state_id = None;
            return false;
        }
        let tree = self
            .parser
            .as_mut()
            .and_then(|parser| parser.parse(&text, None));
        match tree {
            Some(tree) => {
                self.fold_ranges = fold_ranges_from_tree(self.language, &tree, &text);
                self.folds_stale = false;
                self.line_index = LineIndex::new(&text);
                self.text = text;
                self.tree = Some(tree);
                self.last_state_id = None;
                self.failed_revision = None;
                self.full_parses += 1;
                true
            }
            None => {
                // A failed parse must not leave the state stuck in a loading
                // state; the next sync is free to retry.
                self.tree = None;
                self.fold_ranges.clear();
                self.folds_stale = false;
                self.last_state_id = None;
                false
            }
        }
    }

    fn parse_full_text(&mut self, text: &str) -> bool {
        self.parse_full_text_owned(text.to_owned())
    }

    fn parse_incremental(&mut self, text: &str, edited_tree: &Tree) -> Option<Tree> {
        #[cfg(test)]
        if self.fail_incremental_parse {
            return None;
        }
        self.parser
            .as_mut()
            .and_then(|parser| parser.parse(text, Some(edited_tree)))
    }

    /// Incrementally synchronize with raw text (used by unit tests and
    /// non-document callers). Returns true when the parse tree was updated.
    pub fn sync_text(&mut self, text: &str) -> bool {
        if self.parser.is_none() || self.compiled.is_none() {
            return false;
        }
        if text.len() > MAX_SYNTAX_FILE_BYTES {
            self.tree = None;
            self.fold_ranges.clear();
            self.last_state_id = None;
            self.text.clear();
            self.line_index = LineIndex::default();
            return false;
        }
        if self.tree.is_none() {
            return self.parse_full_text(text);
        }
        if self.text == text {
            if self.folds_stale {
                if let Some(tree) = self.tree.as_ref() {
                    self.fold_ranges = fold_ranges_from_tree(self.language, tree, &self.text);
                }
                self.folds_stale = false;
            }
            return false;
        }
        let old_tree = self.tree.take().expect("tree checked above");
        let new_index = LineIndex::new(text);
        let edit = compute_input_edit(&self.text, &self.line_index, text, &new_index);
        let mut edited_tree = old_tree;
        edited_tree.edit(&edit);
        let Some(new_tree) = self.parse_incremental(text, &edited_tree) else {
            // Never keep a tree whose edits were applied without a successful
            // reparse; drop it so the next sync performs a full parse.
            self.tree = None;
            self.fold_ranges.clear();
            self.last_state_id = None;
            return false;
        };
        self.fold_ranges = fold_ranges_from_tree(self.language, &new_tree, text);
        self.folds_stale = false;
        self.tree = Some(new_tree);
        self.text.clear();
        self.text.push_str(text);
        self.line_index = new_index;
        self.incremental_updates += 1;
        true
    }

    /// Keep the parse tree in sync with a document buffer. Uses the buffer's
    /// monotonic `revision()` to skip work on unchanged frames; for large
    /// initial documents returns [`SyncOutcome::NeedsBackground`] so the caller
    /// can parse off-thread.
    pub fn sync_document(&mut self, document: &Document) -> SyncOutcome {
        if self.parser.is_none() || self.compiled.is_none() {
            return SyncOutcome::Ready;
        }
        let revision = document.buffer().revision();
        self.observed_revision = Some(revision);
        if self.tree.is_some() && self.last_state_id == Some(revision) {
            return SyncOutcome::Ready;
        }
        if self.failed_revision.is_some() && self.failed_revision != Some(revision) {
            self.failed_revision = None;
        }
        if self.tree.is_none() && self.failed_revision == Some(revision) {
            // A background parse for this exact revision already failed (or
            // the file is too large to highlight); stay quiet until an edit
            // produces a new revision.
            return SyncOutcome::Ready;
        }
        if self.loading {
            // Only one background parse per tab may be in flight; a result for
            // an older revision is discarded when it arrives and the next sync
            // requests a fresh parse.
            return SyncOutcome::PendingBackground;
        }
        if document.buffer().len_chars() > MAX_SYNTAX_FILE_BYTES {
            self.disable_for_revision(revision);
            return SyncOutcome::Ready;
        }
        let new_text = document.text();
        if new_text.len() > MAX_SYNTAX_FILE_BYTES {
            self.disable_for_revision(revision);
            return SyncOutcome::Ready;
        }
        if self.tree.is_none() {
            if new_text.len() > BACKGROUND_PARSE_THRESHOLD {
                self.loading = true;
                self.loading_state_id = Some(revision);
                self.loading_text_hash = Some(text_hash(&new_text));
                return SyncOutcome::NeedsBackground {
                    state_id: revision,
                    text: new_text,
                };
            }
            let parsed = self.parse_full_text_owned(new_text);
            self.last_state_id = parsed.then_some(revision);
            return SyncOutcome::Ready;
        }
        if self.text == new_text {
            if (self.folds_stale || self.fold_ranges.is_empty())
                && let Some(tree) = self.tree.as_ref()
            {
                self.fold_ranges = fold_ranges_from_tree(self.language, tree, &self.text);
            }
            self.folds_stale = false;
            self.last_state_id = Some(revision);
            return SyncOutcome::Ready;
        }
        let old_tree = self.tree.take().expect("tree checked above");
        let new_index = LineIndex::new(&new_text);
        let edit = compute_input_edit(&self.text, &self.line_index, &new_text, &new_index);
        let mut edited_tree = old_tree;
        edited_tree.edit(&edit);
        let Some(new_tree) = self.parse_incremental(&new_text, &edited_tree) else {
            // The incremental parse failed; drop the edited tree so the next
            // sync re-parses from scratch instead of rendering stale spans.
            self.tree = None;
            self.fold_ranges.clear();
            self.last_state_id = None;
            return SyncOutcome::Ready;
        };
        self.fold_ranges = fold_ranges_from_tree(self.language, &new_tree, &new_text);
        self.folds_stale = false;
        self.tree = Some(new_tree);
        self.text = new_text;
        self.line_index = new_index;
        self.incremental_updates += 1;
        self.last_state_id = Some(revision);
        SyncOutcome::Ready
    }

    fn disable_for_revision(&mut self, revision: u64) {
        self.tree = None;
        self.fold_ranges.clear();
        self.folds_stale = false;
        self.text.clear();
        self.line_index = LineIndex::default();
        self.last_state_id = None;
        self.failed_revision = Some(revision);
        self.loading = false;
        self.loading_state_id = None;
        self.loading_text_hash = None;
    }

    /// Whether a background parse is currently in flight.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Discard an in-flight background parse (for example because the document
    /// changed while it was running) so the next sync can request a fresh one.
    pub fn abort_background(&mut self, state_id: u64) {
        if self.loading_state_id == Some(state_id) {
            self.loading = false;
            self.loading_state_id = None;
            self.loading_text_hash = None;
        }
    }

    /// Install a tree produced by [`spawn_background_parse`].
    ///
    /// Only a result matching the currently expected background request
    /// (language, revision and exact requested text) is accepted. Stale
    /// results are dropped without touching the installed tree. A matching
    /// failed result records the failed revision so the next sync for the same
    /// revision does not request another parse.
    pub fn install_background(&mut self, result: &SyntaxParseResult) -> bool {
        if result.language != self.language {
            return false;
        }
        if !self.loading || self.loading_state_id != Some(result.state_id) {
            return false;
        }
        let expected_hash = self.loading_text_hash;
        let stale_observation = self
            .observed_revision
            .is_some_and(|observed| observed != result.state_id);
        let Some(tree) = result.tree.as_ref() else {
            self.loading = false;
            self.loading_state_id = None;
            self.loading_text_hash = None;
            self.failed_revision = Some(result.state_id);
            self.fold_ranges.clear();
            return false;
        };
        if expected_hash != Some(text_hash(&result.text)) || stale_observation {
            self.loading = false;
            self.loading_state_id = None;
            self.loading_text_hash = None;
            self.fold_ranges.clear();
            return false;
        }
        if result.text.len() > MAX_SYNTAX_FILE_BYTES {
            self.loading = false;
            self.loading_state_id = None;
            self.loading_text_hash = None;
            self.failed_revision = Some(result.state_id);
            self.fold_ranges.clear();
            return false;
        }
        self.fold_ranges = fold_ranges_from_tree(self.language, tree, &result.text);
        self.folds_stale = false;
        self.tree = Some(tree.clone());
        self.line_index = LineIndex::new(&result.text);
        self.text = result.text.clone();
        self.last_state_id = Some(result.state_id);
        self.failed_revision = None;
        self.loading = false;
        self.loading_state_id = None;
        self.loading_text_hash = None;
        self.observed_revision = Some(result.state_id);
        self.full_parses += 1;
        true
    }

    /// Query highlight spans for the visible line range of `buffer`.
    pub fn highlight_buffer(&self, buffer: &TextBuffer, visible: Range<usize>) -> LineHighlights {
        let line_count = buffer.len_lines();
        let start = visible.start.min(line_count);
        let end = visible.end.min(line_count);
        if start >= end || self.tree.is_none() || self.compiled.is_none() {
            return LineHighlights::empty(start);
        }
        let tree = self.tree.as_ref().expect("tree checked above");
        let compiled = self.compiled.as_ref().expect("queries checked above");
        let visible_lines: Vec<VisibleLine> = (start..end)
            .map(|line| VisibleLine::new(buffer.line_text(line)))
            .collect();
        let rows = end - start;
        let mut per_line_raw: Vec<Vec<RawSpan>> = (0..rows).map(|_| Vec::new()).collect();
        let text_bytes = self.text.as_bytes();
        let root = tree.root_node();
        let mut cursor = QueryCursor::new();
        cursor.set_point_range(Point::new(start, 0)..Point::new(end, 0));
        for (query_index, query) in compiled.queries.iter().enumerate() {
            let Some(capture_tokens) = compiled.capture_tokens.get(query_index) else {
                continue;
            };
            let mut buffer1 = Vec::new();
            let mut buffer2 = Vec::new();
            let mut provider: &[u8] = text_bytes;
            let mut matches = cursor.matches(query, root, text_bytes);
            while let Some(query_match) = matches.next() {
                if !query_match.satisfies_text_predicates(
                    query,
                    &mut buffer1,
                    &mut buffer2,
                    &mut provider,
                ) {
                    continue;
                }
                for capture in query_match.captures {
                    let Some(token) = capture_tokens
                        .get(capture.index as usize)
                        .copied()
                        .flatten()
                    else {
                        continue;
                    };
                    let node = capture.node;
                    let token = refined_token(token, node.kind());
                    let start_pos = node.start_position();
                    let end_pos = node.end_position();
                    let first_row = start_pos.row.max(start);
                    let last_row = end_pos.row.min(end.saturating_sub(1));
                    if start_pos.row > end_pos.row || first_row > last_row {
                        continue;
                    }
                    for row in first_row..=last_row {
                        let Some(line) = visible_lines.get(row - start) else {
                            continue;
                        };
                        let line_len = line.text.len();
                        let start_byte = if row == start_pos.row {
                            start_pos.column.min(line_len)
                        } else {
                            0
                        };
                        let end_byte = if row == end_pos.row {
                            end_pos.column.min(line_len)
                        } else {
                            line_len
                        };
                        if start_byte >= end_byte {
                            continue;
                        }
                        let start_char = line.char_col(start_byte);
                        let end_char = line.char_col(end_byte);
                        if start_char < end_char {
                            per_line_raw[row - start].push(RawSpan {
                                start_char,
                                end_char,
                                token,
                            });
                        }
                    }
                }
            }
        }
        let lines = per_line_raw
            .into_iter()
            .zip(visible_lines.iter())
            .map(|(raw, line)| normalize_spans(raw, line.char_count))
            .collect();
        LineHighlights::new(start, lines)
    }

    /// Convenience for standalone string tests.
    pub fn highlight_text(&self, text: &str, visible: Range<usize>) -> LineHighlights {
        let buffer = TextBuffer::from_text(text);
        self.highlight_buffer(&buffer, visible)
    }
}

fn token_priority(token: SyntaxToken) -> u8 {
    match token {
        SyntaxToken::Comment => 9,
        SyntaxToken::Keyword | SyntaxToken::Attribute | SyntaxToken::Heading => 8,
        SyntaxToken::Function | SyntaxToken::Type => 7,
        SyntaxToken::Property | SyntaxToken::Constant => 6,
        SyntaxToken::String | SyntaxToken::Number | SyntaxToken::Literal => 5,
        SyntaxToken::Operator | SyntaxToken::Punctuation => 3,
        SyntaxToken::Variable => 1,
    }
}

fn normalize_spans(mut raw: Vec<RawSpan>, line_chars: usize) -> LineHighlight {
    if raw.is_empty() || line_chars == 0 {
        return LineHighlight::default();
    }
    raw.sort_by(|a, b| {
        (b.end_char - b.start_char)
            .cmp(&(a.end_char - a.start_char))
            .then(a.start_char.cmp(&b.start_char))
            .then(token_priority(a.token).cmp(&token_priority(b.token)))
    });
    // Overlay spans in sorted order onto a sorted, non-overlapping interval
    // list so a line with few highlighted regions never allocates one slot per
    // character.
    let mut segments: Vec<HighlightSpan> = Vec::new();
    for span in raw {
        let start = span.start_char.min(line_chars);
        let end = span.end_char.min(line_chars);
        if start >= end {
            continue;
        }
        let mut next: Vec<HighlightSpan> = Vec::with_capacity(segments.len() + 1);
        let mut inserted = false;
        for segment in segments {
            if segment.end_char <= start || segment.start_char >= end {
                if !inserted && segment.start_char >= end {
                    next.push(HighlightSpan {
                        start_char: start,
                        end_char: end,
                        token: span.token,
                    });
                    inserted = true;
                }
                next.push(segment);
                continue;
            }
            if segment.start_char < start {
                next.push(HighlightSpan {
                    start_char: segment.start_char,
                    end_char: start,
                    token: segment.token,
                });
            }
            if !inserted {
                next.push(HighlightSpan {
                    start_char: start,
                    end_char: end,
                    token: span.token,
                });
                inserted = true;
            }
            if segment.end_char > end {
                next.push(HighlightSpan {
                    start_char: end,
                    end_char: segment.end_char,
                    token: segment.token,
                });
            }
        }
        if !inserted {
            next.push(HighlightSpan {
                start_char: start,
                end_char: end,
                token: span.token,
            });
        }
        segments = next;
    }
    let mut spans: Vec<HighlightSpan> = Vec::with_capacity(segments.len());
    for segment in segments {
        if let Some(last) = spans.last_mut()
            && last.end_char == segment.start_char
            && last.token == segment.token
        {
            last.end_char = segment.end_char;
            continue;
        }
        spans.push(segment);
    }
    LineHighlight { spans }
}

/// Cached visible line metadata so converting tree-sitter byte columns to
/// character columns is a binary search instead of a per-span line scan.
struct VisibleLine {
    text: String,
    char_count: usize,
    char_starts: Option<Vec<usize>>,
}

impl VisibleLine {
    fn new(text: String) -> Self {
        let (char_count, char_starts) = if text.is_ascii() {
            (text.len(), None)
        } else {
            let starts: Vec<usize> = text.char_indices().map(|(byte, _)| byte).collect();
            (starts.len(), Some(starts))
        };
        Self {
            text,
            char_count,
            char_starts,
        }
    }

    fn char_col(&self, byte_col: usize) -> usize {
        let byte_col = byte_col.min(self.text.len());
        let Some(starts) = self.char_starts.as_ref() else {
            return byte_col;
        };
        let mut boundary = byte_col;
        while boundary > 0 && !self.text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        starts.partition_point(|&start| start < boundary)
    }
}

/// Byte offset of each line start within a snapshot of document text.
#[derive(Debug, Clone, Default)]
struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut starts = Vec::new();
        starts.push(0);
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(index + 1);
            }
        }
        Self { starts }
    }

    fn point_for_byte(&self, text_len: usize, byte_index: usize) -> Point {
        let byte_index = byte_index.min(text_len);
        let line = self
            .starts
            .partition_point(|&start| start <= byte_index)
            .saturating_sub(1);
        let line_start = self.starts.get(line).copied().unwrap_or(0);
        Point::new(line, byte_index - line_start)
    }
}

fn point_for_byte(index: &LineIndex, text_len: usize, byte_index: usize) -> Point {
    index.point_for_byte(text_len, byte_index)
}

fn text_hash(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in text.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn compute_input_edit(
    old: &str,
    old_index: &LineIndex,
    new: &str,
    new_index: &LineIndex,
) -> InputEdit {
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let max_prefix = old_bytes.len().min(new_bytes.len());
    let mut prefix = 0;
    while prefix < max_prefix && old_bytes[prefix] == new_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let mut suffix = 0;
    let max_suffix = old_bytes.len().min(new_bytes.len()).saturating_sub(prefix);
    while suffix < max_suffix
        && old_bytes[old_bytes.len() - 1 - suffix] == new_bytes[new_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(old_bytes.len() - suffix)
            || !new.is_char_boundary(new_bytes.len() - suffix))
    {
        suffix -= 1;
    }
    let old_end = old_bytes.len() - suffix;
    let new_end = new_bytes.len() - suffix;
    InputEdit {
        start_byte: prefix,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: point_for_byte(old_index, old_bytes.len(), prefix),
        old_end_position: point_for_byte(old_index, old_bytes.len(), old_end),
        new_end_position: point_for_byte(new_index, new_bytes.len(), new_end),
    }
}

/// Full initial parse on a background thread. The result is delivered on the
/// provided channel and can be installed with
/// [`SyntaxState::install_background`]. `state_id` is the buffer revision the
/// parse was requested for.
pub fn spawn_background_parse(
    key: PathBuf,
    language: SyntaxLanguage,
    state_id: u64,
    text: String,
    tx: UnboundedSender<SyntaxParseResult>,
) {
    spawn_background_parse_with(key, language, state_id, text, tx, parse_background_tree);
}

fn parse_background_tree(language: SyntaxLanguage, text: &str) -> Option<Tree> {
    language.ts_language().and_then(|ts_language| {
        let mut parser = Parser::new();
        parser.set_language(&ts_language).ok()?;
        parser.parse(text, None)
    })
}

fn spawn_background_parse_with<F>(
    key: PathBuf,
    language: SyntaxLanguage,
    state_id: u64,
    text: String,
    tx: UnboundedSender<SyntaxParseResult>,
    parse: F,
) where
    F: FnOnce(SyntaxLanguage, &str) -> Option<Tree> + Send + 'static,
{
    std::thread::spawn(move || {
        let tree =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse(language, &text)))
                .unwrap_or(None);
        let _ = tx.send(SyntaxParseResult {
            key,
            state_id,
            language,
            text,
            tree,
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_token(highlights: &LineHighlights, line: usize, token: SyntaxToken) -> bool {
        highlights
            .spans_for_line(line)
            .iter()
            .any(|span| span.token == token)
    }

    fn highlight(language: SyntaxLanguage, source: &str) -> (SyntaxState, LineHighlights) {
        let state = SyntaxState::from_text(language, source);
        let line_count = source.lines().count().max(1);
        let highlights = state.highlight_text(source, 0..line_count);
        (state, highlights)
    }

    #[test]
    fn highlights_all_eight_language_families() {
        let cases: &[(SyntaxLanguage, &str)] = &[
            (
                SyntaxLanguage::Rust,
                "// comment\nfn add(x: i32) -> i32 {\n    let msg = \"hi\";\n    x + 42\n}\n",
            ),
            (
                SyntaxLanguage::TypeScript,
                "// comment\nfunction greet(name: string): number {\n  const s = \"hi\";\n  return 42;\n}\n",
            ),
            (
                SyntaxLanguage::Tsx,
                "// comment\nconst el = <div className=\"x\">{\"hi\"}</div>;\n",
            ),
            (
                SyntaxLanguage::JavaScript,
                "// comment\nfunction f(x) { return \"s\" + 42; }\n",
            ),
            (
                SyntaxLanguage::Python,
                "# comment\ndef f(x: int):\n    s = \"hi\"\n    return 42\n",
            ),
            (
                SyntaxLanguage::C,
                "// comment\nint f(int x) { const char *s = \"hi\"; return 42; }\n",
            ),
            (
                SyntaxLanguage::Cpp,
                "// comment\nclass Foo { public: int f() { return 42; } };\n",
            ),
            (
                SyntaxLanguage::Markdown,
                "# Heading\n\nSome **bold** text and `code` here.\n",
            ),
            (
                SyntaxLanguage::Json,
                "{\n  \"key\": 42,\n  \"name\": \"value\"\n}\n",
            ),
            (
                SyntaxLanguage::Toml,
                "# comment\nkey = \"value\"\ncount = 42\n",
            ),
        ];

        for (language, source) in cases {
            let (_, highlights) = highlight(*language, source);
            assert!(
                !highlights.is_empty(),
                "no highlight lines for {:?}",
                language
            );
            assert!(
                highlights.lines().iter().any(|line| !line.spans.is_empty()),
                "no spans produced for {:?}",
                language
            );
        }

        // Spot-check representative token categories.
        let (_, rust) = highlight(
            SyntaxLanguage::Rust,
            "// c\nfn add(x: i32) -> i32 {\n    let msg = \"hi\";\n    x + 42\n}\n",
        );
        assert!(has_token(&rust, 0, SyntaxToken::Comment));
        assert!(has_token(&rust, 1, SyntaxToken::Keyword));
        assert!(has_token(&rust, 1, SyntaxToken::Type));
        assert!(has_token(&rust, 2, SyntaxToken::String));
        assert!(has_token(&rust, 2, SyntaxToken::Keyword));

        let (_, ts) = highlight(
            SyntaxLanguage::TypeScript,
            "// comment\nfunction greet(name: string): number {\n  const s = \"hi\";\n  return 42;\n}\n",
        );
        assert!(has_token(&ts, 0, SyntaxToken::Comment));
        assert!(has_token(&ts, 1, SyntaxToken::Keyword), "TS keyword");
        assert!(has_token(&ts, 2, SyntaxToken::String), "TS string");
        assert!(has_token(&ts, 3, SyntaxToken::Number), "TS number");

        let (_, python) = highlight(
            SyntaxLanguage::Python,
            "# comment\ndef f(x: int):\n    s = \"hi\"\n    return 42\n",
        );
        assert!(has_token(&python, 0, SyntaxToken::Comment));
        assert!(has_token(&python, 1, SyntaxToken::Keyword));
        assert!(has_token(&python, 2, SyntaxToken::String));

        let (_, json) = highlight(
            SyntaxLanguage::Json,
            "{\n  \"key\": 42,\n  \"name\": \"value\"\n}\n",
        );
        assert!(has_token(&json, 1, SyntaxToken::Property));
        assert!(has_token(&json, 1, SyntaxToken::Number));
        assert!(has_token(&json, 2, SyntaxToken::String));

        let (_, toml) = highlight(
            SyntaxLanguage::Toml,
            "# comment\nkey = \"value\"\ncount = 42\n",
        );
        assert!(has_token(&toml, 0, SyntaxToken::Comment));
        assert!(has_token(&toml, 1, SyntaxToken::String));
        assert!(has_token(&toml, 2, SyntaxToken::Number));

        let (_, markdown) = highlight(
            SyntaxLanguage::Markdown,
            "# Heading\n\nSome text.\n\n```rust\nfn main() {}\n```\n",
        );
        assert!(has_token(&markdown, 0, SyntaxToken::Heading));
        assert!(
            markdown.lines().iter().any(|line| line
                .spans
                .iter()
                .any(|span| span.token == SyntaxToken::Literal)),
            "markdown fenced code block should produce literal spans: {markdown:?}"
        );
    }

    #[test]
    fn incremental_edit_reuses_tree_and_updates_spans() {
        let source = "fn main() {\n    let value = 1;\n}\n";
        let mut state = SyntaxState::from_text(SyntaxLanguage::Rust, source);
        assert!(state.is_ready());
        assert_eq!(state.full_parses(), 1);
        assert_eq!(state.incremental_updates(), 0);

        let edited = "fn main() {\n    let value = 123;\n    // added\n}\n";
        assert!(state.sync_text(edited));
        assert_eq!(state.incremental_updates(), 1);
        assert_eq!(state.full_parses(), 1);
        let highlights = state.highlight_text(edited, 0..4);
        assert!(has_token(&highlights, 1, SyntaxToken::Number));
        assert!(has_token(&highlights, 2, SyntaxToken::Comment));

        // Unchanged text is a cheap no-op.
        assert!(!state.sync_text(edited));
        assert_eq!(state.incremental_updates(), 1);
    }

    #[test]
    fn visible_range_query_only_returns_requested_lines() {
        let mut source = String::new();
        for index in 0..80 {
            source.push_str(&format!("let value_{index} = \"text\";\n"));
        }
        let state = SyntaxState::from_text(SyntaxLanguage::Rust, &source);
        assert!(state.is_ready());
        let highlights = state.highlight_text(&source, 40..45);
        assert_eq!(highlights.start_line(), 40);
        assert_eq!(highlights.len(), 5);
        assert!(highlights.spans_for_line(10).is_empty());
        assert!(!highlights.spans_for_line(42).is_empty());
        assert!(
            highlights
                .spans_for_line(42)
                .iter()
                .any(|span| span.token == SyntaxToken::String)
        );
    }

    #[test]
    fn document_sync_tracks_state_id_and_utf8_edits() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        std::fs::write(&path, "fn main() {\n    let s = \"héllo\";\n}\n").unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        match state.sync_document(&document) {
            SyncOutcome::Ready => {}
            other => panic!("expected Ready, got {other:?}"),
        }
        assert!(state.is_ready());
        assert_eq!(state.full_parses(), 1);

        let unchanged = state.sync_document(&document);
        assert_eq!(unchanged, SyncOutcome::Ready);
        assert_eq!(state.full_parses(), 1);
        assert_eq!(state.incremental_updates(), 0);

        // Insert a Chinese comment; UTF-8 boundary math must remain correct.
        document.buffer_mut().move_document_end(false);
        document.buffer_mut().insert_text("// 中文注释\n");
        match state.sync_document(&document) {
            SyncOutcome::Ready => {}
            other => panic!("expected Ready, got {other:?}"),
        }
        assert_eq!(state.incremental_updates(), 1);
        let line_count = document.line_count();
        let highlights = state.highlight_buffer(document.buffer(), 0..line_count);
        assert!(
            highlights
                .spans_for_line(3)
                .iter()
                .any(|span| span.token == SyntaxToken::Comment)
        );
    }

    #[test]
    fn large_document_defers_initial_parse_and_accepts_background_result() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {\n    // filler\n}\n".repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let document = Document::open(&path).unwrap();
        assert!(source.len() > BACKGROUND_PARSE_THRESHOLD);
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => {
                assert_eq!(state_id, document.buffer().revision());
                assert_eq!(text.len(), document.text().len());
                let work = text.clone();
                let tree = {
                    let ts_language: TsLanguage = SyntaxLanguage::Rust.ts_language().unwrap();
                    let mut parser = Parser::new();
                    parser.set_language(&ts_language).unwrap();
                    parser.parse(&work, None).unwrap()
                };
                let result = SyntaxParseResult {
                    key: path.clone(),
                    state_id,
                    language: SyntaxLanguage::Rust,
                    text,
                    tree: Some(tree),
                };
                assert!(state.install_background(&result));
                assert!(state.is_ready());
            }
            other => panic!("expected NeedsBackground, got {other:?}"),
        }
        let highlights = state.highlight_buffer(document.buffer(), 0..2);
        assert!(
            highlights
                .spans_for_line(0)
                .iter()
                .any(|span| span.token == SyntaxToken::Keyword)
        );
    }

    #[test]
    fn stale_background_parse_is_aborted_and_replaced_by_latest_state() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {
    // filler
}
"
        .repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);

        let first = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        assert!(state.is_loading());
        // Edits while the first parse is in flight must not spawn another parse.
        document.buffer_mut().insert_text(
            "// edit
",
        );
        assert_eq!(
            state.sync_document(&document),
            SyncOutcome::PendingBackground
        );
        assert!(state.is_loading());

        // The caller rejects the stale result (document state moved on) and
        // aborts the in-flight marker; the next sync requests the latest state.
        state.abort_background(first.0);
        assert!(!state.is_loading());
        let latest_state_id = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, .. } => {
                assert_eq!(state_id, document.buffer().revision());
                state_id
            }
            other => panic!("expected fresh NeedsBackground, got {other:?}"),
        };
        assert_ne!(latest_state_id, first.0);
        let stale_tree = {
            let ts_language: TsLanguage = SyntaxLanguage::Rust.ts_language().unwrap();
            let mut parser = Parser::new();
            parser.set_language(&ts_language).unwrap();
            parser.parse(&first.1, None)
        };
        let stale = SyntaxParseResult {
            key: path.clone(),
            state_id: first.0,
            language: SyntaxLanguage::Rust,
            text: first.1,
            tree: stale_tree,
        };
        assert!(
            !state.install_background(&stale),
            "a stale result must not replace a newer in-flight request"
        );
    }

    #[test]
    fn stale_background_result_is_discarded_after_invalidate_and_retries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {\n    // filler\n}\n".repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        let (state_id, text) = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        assert!(state.is_loading());

        state.invalidate();
        assert!(!state.is_loading());
        let stale = SyntaxParseResult {
            key: path.clone(),
            state_id,
            language: SyntaxLanguage::Rust,
            text: text.clone(),
            tree: parse_tree(SyntaxLanguage::Rust, &text),
        };
        assert!(
            !state.install_background(&stale),
            "invalidated background result must be rejected"
        );
        assert!(!state.is_ready());
        assert!(!state.is_loading());

        // A fresh request must be possible after dropping the stale result.
        match state.sync_document(&document) {
            SyncOutcome::NeedsBackground {
                state_id: fresh_id,
                text: fresh_text,
            } => {
                assert_eq!(fresh_id, document.buffer().revision());
                let fresh = SyntaxParseResult {
                    key: path.clone(),
                    state_id: fresh_id,
                    language: SyntaxLanguage::Rust,
                    text: fresh_text.clone(),
                    tree: parse_tree(SyntaxLanguage::Rust, &fresh_text),
                };
                assert!(state.install_background(&fresh));
                assert!(state.is_ready());
                assert!(!state.is_loading());
            }
            other => panic!("expected fresh NeedsBackground, got {other:?}"),
        }
    }

    #[test]
    fn stale_background_result_is_discarded_after_content_change() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {\n    // filler\n}\n".repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        let (first_id, first_text) = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        document.buffer_mut().insert_text("// 新注释\n");
        assert_eq!(
            state.sync_document(&document),
            SyncOutcome::PendingBackground
        );
        assert!(state.is_loading());
        let stale = SyntaxParseResult {
            key: path.clone(),
            state_id: first_id,
            language: SyntaxLanguage::Rust,
            text: first_text.clone(),
            tree: parse_tree(SyntaxLanguage::Rust, &first_text),
        };
        assert!(
            !state.install_background(&stale),
            "result for an older revision must be rejected"
        );
        assert!(!state.is_ready());
        assert!(
            !state.is_loading(),
            "rejected stale result must clear the loading marker"
        );

        match state.sync_document(&document) {
            SyncOutcome::NeedsBackground {
                state_id: fresh_id,
                text: fresh_text,
            } => {
                assert_eq!(fresh_id, document.buffer().revision());
                assert_ne!(fresh_id, first_id);
                let fresh = SyntaxParseResult {
                    key: path.clone(),
                    state_id: fresh_id,
                    language: SyntaxLanguage::Rust,
                    text: fresh_text.clone(),
                    tree: parse_tree(SyntaxLanguage::Rust, &fresh_text),
                };
                assert!(state.install_background(&fresh));
                assert!(state.is_ready());
                let highlights = state.highlight_buffer(document.buffer(), 0..2);
                assert!(
                    highlights
                        .spans_for_line(0)
                        .iter()
                        .any(|span| span.token == SyntaxToken::Comment),
                    "fresh tree must reflect edited content: {highlights:?}"
                );
            }
            other => panic!("expected fresh NeedsBackground, got {other:?}"),
        }
    }

    #[test]
    fn background_failure_skips_same_revision_and_retries_after_edit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {\n    // filler\n}\n".repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        let (state_id, text) = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        assert!(state.is_loading());

        let failed = SyntaxParseResult {
            key: path.clone(),
            state_id,
            language: SyntaxLanguage::Rust,
            text: text.clone(),
            tree: None,
        };
        assert!(!state.install_background(&failed));
        assert!(!state.is_loading(), "failed parse must reset loading");
        assert!(!state.is_ready());
        assert_eq!(state.failed_revision, Some(state_id));

        // The same revision must not request another background parse (or
        // report PendingBackground) on every frame.
        assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
        assert!(!state.is_loading());
        assert!(!state.is_ready());
        assert_eq!(state.failed_revision, Some(state_id));

        // An edit produces a new revision and allows a fresh parse.
        document.buffer_mut().insert_text("// changed\n");
        match state.sync_document(&document) {
            SyncOutcome::NeedsBackground {
                state_id: retry_id,
                text: retry_text,
            } => {
                assert_ne!(retry_id, state_id);
                assert_eq!(retry_id, document.buffer().revision());
                assert_eq!(state.failed_revision, None);
                let retry = SyntaxParseResult {
                    key: path.clone(),
                    state_id: retry_id,
                    language: SyntaxLanguage::Rust,
                    text: retry_text.clone(),
                    tree: parse_tree(SyntaxLanguage::Rust, &retry_text),
                };
                assert!(state.install_background(&retry));
                assert!(state.is_ready());
                assert!(!state.is_loading());
            }
            other => panic!("expected retry NeedsBackground, got {other:?}"),
        }

        // A result carrying different content for the same identity is also
        // rejected and must not poison the installed tree.
        let temp2 = tempfile::tempdir().unwrap();
        let path2 = temp2.path().join("other.rs");
        std::fs::write(&path2, &source).unwrap();
        let mut other_doc = Document::open(&path2).unwrap();
        let mut other_state = SyntaxState::new(SyntaxLanguage::Rust);
        let (other_id, other_text) = match other_state.sync_document(&other_doc) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        other_doc.buffer_mut().insert_text("// changed\n");
        let mismatched = SyntaxParseResult {
            key: path2.clone(),
            state_id: other_id,
            language: SyntaxLanguage::Rust,
            text: other_text.clone(),
            tree: parse_tree(SyntaxLanguage::Rust, &other_text),
        };
        // Content revision is observed only on the next sync; simulate it.
        assert_eq!(
            other_state.sync_document(&other_doc),
            SyncOutcome::PendingBackground
        );
        assert!(!other_state.install_background(&mismatched));
        assert!(!other_state.is_loading());
        assert!(!other_state.is_ready());
    }

    #[test]
    fn invalidate_clears_failed_revision_and_allows_retry() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {\n    // filler\n}\n".repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        let (state_id, text) = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        let failed = SyntaxParseResult {
            key: path.clone(),
            state_id,
            language: SyntaxLanguage::Rust,
            text,
            tree: None,
        };
        assert!(!state.install_background(&failed));
        assert_eq!(state.failed_revision, Some(state_id));

        state.invalidate();
        assert_eq!(state.failed_revision, None);
        match state.sync_document(&document) {
            SyncOutcome::NeedsBackground {
                state_id: fresh_id, ..
            } => assert_eq!(fresh_id, document.buffer().revision()),
            other => panic!("expected NeedsBackground after invalidate, got {other:?}"),
        }
    }

    #[test]
    fn failed_incremental_parse_drops_tree_and_reparses_next_sync() {
        let source = "fn main() {\n    let value = 1;\n}\n";
        let mut state = SyntaxState::from_text(SyntaxLanguage::Rust, source);
        assert!(state.is_ready());
        assert_eq!(state.full_parses(), 1);

        state.fail_incremental_parse = true;
        let edited = "fn main() {\n    let value = 123;\n}\n";
        assert!(!state.sync_text(edited));
        assert!(!state.is_ready());
        assert_eq!(state.last_state_id, None);
        assert_eq!(state.incremental_updates(), 0);

        state.fail_incremental_parse = false;
        assert!(state.sync_text(edited));
        assert!(state.is_ready());
        assert_eq!(state.full_parses(), 2);
        assert_eq!(state.incremental_updates(), 0);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        std::fs::write(&path, source).unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut doc_state = SyntaxState::new(SyntaxLanguage::Rust);
        assert_eq!(doc_state.sync_document(&document), SyncOutcome::Ready);
        assert!(doc_state.is_ready());

        doc_state.fail_incremental_parse = true;
        document.buffer_mut().insert_text("// edited\n");
        assert_eq!(doc_state.sync_document(&document), SyncOutcome::Ready);
        assert!(!doc_state.is_ready());
        assert_eq!(doc_state.last_state_id, None);
        assert_eq!(doc_state.incremental_updates(), 0);

        doc_state.fail_incremental_parse = false;
        assert_eq!(doc_state.sync_document(&document), SyncOutcome::Ready);
        assert!(doc_state.is_ready());
        assert_eq!(doc_state.full_parses(), 2);
        assert_eq!(doc_state.incremental_updates(), 0);
    }

    #[test]
    fn background_parse_panic_still_delivers_failure_result() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let key = PathBuf::from("panic.rs");
        spawn_background_parse_with(
            key.clone(),
            SyntaxLanguage::Rust,
            42,
            "fn main() {}".to_owned(),
            tx,
            |_, _| panic!("simulated parser panic"),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let result = loop {
            match rx.try_recv() {
                Ok(result) => break result,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "background parse panic did not deliver a result"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(other) => panic!("unexpected channel error: {other:?}"),
            }
        };
        assert_eq!(result.key, key);
        assert_eq!(result.state_id, 42);
        assert_eq!(result.language, SyntaxLanguage::Rust);
        assert_eq!(result.text, "fn main() {}");
        assert!(result.tree.is_none());
    }

    #[test]
    fn oversized_document_disables_highlighting_until_shrunk() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("huge.rs");
        let huge = "a".repeat(MAX_SYNTAX_FILE_BYTES + 1);
        std::fs::write(&path, &huge).unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);

        assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
        assert!(!state.is_ready());
        assert!(!state.is_loading());
        assert_eq!(state.failed_revision, Some(document.buffer().revision()));
        assert_eq!(state.full_parses(), 0);

        // Same revision stays quiet and never starts a background parse.
        assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
        assert!(!state.is_loading());

        document.buffer_mut().replace_text_clean("fn main() {}\n");
        assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
        assert!(state.is_ready());
        assert_eq!(state.full_parses(), 1);

        let mut text_state = SyntaxState::new(SyntaxLanguage::Rust);
        assert!(!text_state.sync_text(&huge));
        assert!(!text_state.is_ready());
        assert_eq!(text_state.full_parses(), 0);
    }

    #[test]
    fn normalize_spans_matches_slot_overlay_reference() {
        fn reference(mut raw: Vec<RawSpan>, line_chars: usize) -> LineHighlight {
            if raw.is_empty() || line_chars == 0 {
                return LineHighlight::default();
            }
            raw.sort_by(|a, b| {
                (b.end_char - b.start_char)
                    .cmp(&(a.end_char - a.start_char))
                    .then(a.start_char.cmp(&b.start_char))
                    .then(token_priority(a.token).cmp(&token_priority(b.token)))
            });
            let mut slots = vec![None; line_chars];
            for span in raw {
                let start = span.start_char.min(line_chars);
                let end = span.end_char.min(line_chars);
                for slot in slots.iter_mut().take(end).skip(start) {
                    *slot = Some(span.token);
                }
            }
            let mut spans = Vec::new();
            let mut index = 0;
            while index < slots.len() {
                let Some(token) = slots[index] else {
                    index += 1;
                    continue;
                };
                let start = index;
                index += 1;
                while index < slots.len() && slots[index] == Some(token) {
                    index += 1;
                }
                spans.push(HighlightSpan {
                    start_char: start,
                    end_char: index,
                    token,
                });
            }
            LineHighlight { spans }
        }

        let cases = vec![
            vec![
                RawSpan {
                    start_char: 0,
                    end_char: 6,
                    token: SyntaxToken::Comment,
                },
                RawSpan {
                    start_char: 0,
                    end_char: 4,
                    token: SyntaxToken::Keyword,
                },
                RawSpan {
                    start_char: 3,
                    end_char: 8,
                    token: SyntaxToken::String,
                },
                RawSpan {
                    start_char: 10,
                    end_char: 99,
                    token: SyntaxToken::Number,
                },
            ],
            vec![
                RawSpan {
                    start_char: 0,
                    end_char: 2,
                    token: SyntaxToken::Variable,
                },
                RawSpan {
                    start_char: 2,
                    end_char: 4,
                    token: SyntaxToken::Variable,
                },
                RawSpan {
                    start_char: 4,
                    end_char: 6,
                    token: SyntaxToken::Keyword,
                },
                RawSpan {
                    start_char: 0,
                    end_char: 4,
                    token: SyntaxToken::String,
                },
            ],
            vec![RawSpan {
                start_char: 5,
                end_char: 5,
                token: SyntaxToken::Comment,
            }],
        ];
        for raw in cases {
            for line_chars in [0, 3, 8, 12] {
                assert_eq!(
                    normalize_spans(raw.clone(), line_chars),
                    reference(raw.clone(), line_chars)
                );
            }
        }
    }

    #[test]
    fn large_document_incremental_edit_and_visible_range_query() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.rs");
        let source = "fn main() {\n    // filler\n}\n".repeat(3000);
        std::fs::write(&path, &source).unwrap();
        let mut document = Document::open(&path).unwrap();
        let mut state = SyntaxState::new(SyntaxLanguage::Rust);
        let (state_id, text) = match state.sync_document(&document) {
            SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
            other => panic!("expected NeedsBackground, got {other:?}"),
        };
        let result = SyntaxParseResult {
            key: path.clone(),
            state_id,
            language: SyntaxLanguage::Rust,
            text: text.clone(),
            tree: parse_tree(SyntaxLanguage::Rust, &text),
        };
        assert!(state.install_background(&result));
        assert_eq!(state.full_parses(), 1);

        let visible = state.highlight_buffer(document.buffer(), 100..105);
        assert_eq!(visible.start_line(), 100);
        assert_eq!(visible.len(), 5);
        assert!(
            visible
                .spans_for_line(100)
                .iter()
                .any(|span| span.token == SyntaxToken::Comment)
        );
        assert!(visible.spans_for_line(99).is_empty());

        document.buffer_mut().insert_text("// 顶部注释\n");
        assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
        assert_eq!(state.incremental_updates(), 1);
        assert_eq!(state.full_parses(), 1);
        let top = state.highlight_buffer(document.buffer(), 0..3);
        assert!(
            top.spans_for_line(0)
                .iter()
                .any(|span| span.token == SyntaxToken::Comment),
            "incremental edit must update highlights: {top:?}"
        );
    }

    fn parse_tree(language: SyntaxLanguage, text: &str) -> Option<Tree> {
        let ts_language = language.ts_language()?;
        let mut parser = Parser::new();
        parser.set_language(&ts_language).ok()?;
        parser.parse(text, None)
    }

    #[test]
    fn invalidate_retains_tree_and_recomputes_folds_on_same_text_sync() {
        let source = "fn main() {
    let value = 1;
}
";
        let mut state = SyntaxState::from_text(SyntaxLanguage::Rust, source);
        assert_eq!(
            state.fold_ranges(),
            &[FoldRange {
                start_line: 0,
                end_line: 2
            }]
        );
        state.invalidate();
        assert!(state.is_ready());
        assert!(state.fold_ranges().is_empty());
        assert!(!state.sync_text(source));
        assert_eq!(
            state.fold_ranges(),
            &[FoldRange {
                start_line: 0,
                end_line: 2
            }]
        );
        assert_eq!(state.full_parses(), 1);
        assert_eq!(state.incremental_updates(), 0);
    }

    #[test]
    fn syntax_language_maps_c_family_extensions() {
        assert_eq!(
            SyntaxLanguage::from_path(Path::new("a.h")),
            SyntaxLanguage::Cpp
        );
        assert_eq!(
            SyntaxLanguage::from_path(Path::new("a.c")),
            SyntaxLanguage::C
        );
        assert_eq!(
            SyntaxLanguage::from_path(Path::new("a.inl")),
            SyntaxLanguage::Cpp
        );
        assert_eq!(
            SyntaxLanguage::from_path(Path::new("a.hpp")),
            SyntaxLanguage::Cpp
        );
    }

    #[test]
    fn syntax_language_from_document_resolves_header_context() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();

        let lone_header = dir.join("lone.h");
        std::fs::write(&lone_header, "int f();\n").unwrap();
        let lone = Document::open(&lone_header).unwrap();
        assert_eq!(SyntaxLanguage::from_document(&lone), SyntaxLanguage::Cpp);

        let c_header = dir.join("c_header.h");
        std::fs::write(&c_header, "int f(void);\n").unwrap();
        std::fs::write(dir.join("c_header.c"), "int f(void) { return 0; }\n").unwrap();
        let c_document = Document::open(&c_header).unwrap();
        assert_eq!(
            SyntaxLanguage::from_document(&c_document),
            SyntaxLanguage::C
        );
        assert_eq!(
            SyntaxLanguage::from_core(c_document.language()),
            SyntaxLanguage::C
        );
    }

    #[test]
    fn syntax_language_from_document_tracks_header_override_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let header = dir.join("tracked.h");
        let c_source = dir.join("tracked.c");
        std::fs::write(&header, "int f(void);\n").unwrap();

        let mut document = Document::open(&header).unwrap();
        assert_eq!(
            SyntaxLanguage::from_document(&document),
            SyntaxLanguage::Cpp
        );

        std::fs::write(&c_source, "int f(void) { return 0; }\n").unwrap();
        document.reload_from_disk().unwrap();
        assert_eq!(SyntaxLanguage::from_document(&document), SyntaxLanguage::C);

        std::fs::remove_file(&c_source).unwrap();
        document.replace_normalized_clean("int f(void);\n", kurode_core::LineEnding::Lf);
        assert_eq!(
            SyntaxLanguage::from_document(&document),
            SyntaxLanguage::Cpp
        );

        document.set_path(Some(dir.join("tracked_again.h")));
        assert_eq!(
            SyntaxLanguage::from_document(&document),
            SyntaxLanguage::Cpp
        );
        std::fs::write(dir.join("tracked_again.c"), "").unwrap();
        std::fs::write(dir.join("tracked_again.h"), "").unwrap();
        document.set_path(Some(dir.join("tracked_again.h")));
        assert_eq!(SyntaxLanguage::from_document(&document), SyntaxLanguage::C);
    }

    #[test]
    fn plain_text_produces_no_highlights() {
        let state = SyntaxState::from_text(SyntaxLanguage::PlainText, "just text");
        assert!(!state.is_ready());
        assert!(state.highlight_text("just text", 0..1).is_empty());
        assert!(!SyntaxLanguage::from_core(Language::PlainText).is_highlighted());
    }
}
