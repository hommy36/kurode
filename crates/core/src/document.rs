//! File-backed documents and language metadata.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::text::{Position, TextBuffer};

/// Line ending style used when a document is written back to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineEnding {
    #[default]
    Lf,
    CrLf,
}

impl LineEnding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }
}

/// Language classification used for the status bar and future grammar/LSP hookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Language {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    C,
    Cpp,
    Markdown,
    Json,
    Toml,
    #[default]
    PlainText,
}

impl Language {
    pub fn from_path(path: &Path) -> Self {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "rs" => Self::Rust,
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" | "pyi" | "pyw" => Self::Python,
            "c" | "h" => Self::C,
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Self::Cpp,
            "md" | "markdown" | "mdx" => Self::Markdown,
            "json" | "jsonc" => Self::Json,
            "toml" => Self::Toml,
            _ => Self::PlainText,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript",
            Self::JavaScript => "JavaScript",
            Self::Python => "Python",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::PlainText => "Plain Text",
        }
    }
}

/// Errors produced by document I/O.
#[derive(Debug, Error)]
pub enum DocumentError {
    #[error("failed to read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("file is not valid UTF-8: {path}")]
    InvalidUtf8 { path: PathBuf },
    #[error("document has no path; save it with an explicit path first")]
    NoPath,
}

/// Editable document backed by a [`TextBuffer`].
#[derive(Debug, Clone)]
pub struct Document {
    path: Option<PathBuf>,
    buffer: TextBuffer,
    line_ending: LineEnding,
    saved_state_id: u64,
    /// Records `(state_id, revision)` when a dirty peer sync left the buffer
    /// content identical to the saved snapshot. The override only applies to
    /// that exact state/revision pair, so editing and undoing back to the saved
    /// state (which advances `revision`) becomes clean again.
    dirty_override: Option<(u64, u64)>,
}

impl Document {
    /// Create a clean, empty untitled document.
    pub fn untitled() -> Self {
        Self::from_untitled_text("")
    }

    /// Create a clean untitled document initialized with `text`.
    pub fn from_untitled_text(text: &str) -> Self {
        let (normalized, line_ending) = normalize_newlines(text);
        let buffer = TextBuffer::from_text(&normalized);
        let saved_state_id = buffer.state_id();
        Self {
            path: None,
            buffer,
            line_ending,
            saved_state_id,
            dirty_override: None,
        }
    }

    /// Open a UTF-8 file from disk while preserving its line-ending style.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DocumentError> {
        let path = path.as_ref().to_path_buf();
        let bytes = fs::read(&path).map_err(|source| DocumentError::Read {
            path: path.clone(),
            source,
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|_| DocumentError::InvalidUtf8 { path: path.clone() })?;
        let (normalized, line_ending) = normalize_newlines(&text);
        let buffer = TextBuffer::from_text(&normalized);
        let saved_state_id = buffer.state_id();
        Ok(Self {
            path: Some(path),
            buffer,
            line_ending,
            saved_state_id,
            dirty_override: None,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    pub fn file_name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".to_owned())
    }

    pub fn language(&self) -> Language {
        self.path
            .as_deref()
            .map(Language::from_path)
            .unwrap_or(Language::PlainText)
    }

    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    pub fn is_dirty(&self) -> bool {
        let state_id = self.buffer.state_id();
        if state_id != self.saved_state_id {
            return true;
        }
        self.dirty_override == Some((state_id, self.buffer.revision()))
    }

    pub fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }

    pub fn buffer_mut(&mut self) -> &mut TextBuffer {
        &mut self.buffer
    }

    pub fn text(&self) -> String {
        self.buffer.text()
    }

    pub fn line_count(&self) -> usize {
        self.buffer.len_lines()
    }

    /// Monotonic edit identity of the underlying buffer (fresh clean
    /// replacements receive a new unique id). Used for save/dirty tracking;
    /// derived caches such as syntax highlighting key off `buffer().revision()`
    /// so clean reloads also invalidate them.
    pub fn state_id(&self) -> u64 {
        self.buffer.state_id()
    }

    pub fn cursor(&self) -> Position {
        self.buffer.cursor()
    }

    /// Re-read the document's file from disk, normalize its line endings, and
    /// replace the buffer as clean content while preserving the cursor where
    /// possible. Used by review hot-reload and conflict Reload.
    pub fn reload_from_disk(&mut self) -> Result<(), DocumentError> {
        let path = self.path.clone().ok_or(DocumentError::NoPath)?;
        let bytes = fs::read(&path).map_err(|source| DocumentError::Read {
            path: path.clone(),
            source,
        })?;
        let raw = String::from_utf8(bytes)
            .map_err(|_| DocumentError::InvalidUtf8 { path: path.clone() })?;
        let (normalized, line_ending) = normalize_newlines(&raw);
        self.replace_normalized_clean(&normalized, line_ending);
        Ok(())
    }

    /// Replace the buffer with normalized LF disk content and mark the document
    /// clean relative to that disk snapshot.
    pub fn replace_normalized_clean(&mut self, normalized: &str, line_ending: LineEnding) {
        self.buffer.replace_text_clean(normalized);
        self.line_ending = line_ending;
        self.saved_state_id = self.buffer.state_id();
        self.dirty_override = None;
    }

    /// Synchronize content, line ending and dirty state from another document
    /// (used by split panes editing the same file). The replacement is applied
    /// as a single coalesced undoable edit so the peer pane keeps its own undo
    /// history without accumulating one full-document entry per keystroke, and
    /// this document's cursor position is preserved where possible.
    pub fn sync_content_from(&mut self, source: &Document) {
        let source_text = source.text();
        self.sync_from_parts(&source_text, source.line_ending(), source.is_dirty());
    }

    /// Like [`Document::sync_content_from`] but takes pre-read parts so the
    /// caller does not need to clone the whole source document (including its
    /// undo history).
    pub fn sync_from_parts(&mut self, source_text: &str, line_ending: LineEnding, dirty: bool) {
        self.buffer.replace_text_coalesced(source_text);
        self.line_ending = line_ending;
        if dirty {
            let state_id = self.buffer.state_id();
            if state_id == self.saved_state_id {
                self.dirty_override = Some((state_id, self.buffer.revision()));
            } else {
                self.dirty_override = None;
            }
        } else {
            self.saved_state_id = self.buffer.state_id();
            self.dirty_override = None;
            self.buffer.break_undo_coalescing();
        }
    }

    /// Write the document to its current path.
    pub fn save(&mut self) -> Result<(), DocumentError> {
        let path = self.path.clone().ok_or(DocumentError::NoPath)?;
        self.write_to(&path)?;
        self.path = Some(path);
        Ok(())
    }

    /// Write the document to `path` and make that the document's new path.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), DocumentError> {
        let path = path.as_ref().to_path_buf();
        self.write_to(&path)?;
        self.path = Some(path);
        Ok(())
    }

    fn write_to(&mut self, path: &Path) -> Result<(), DocumentError> {
        // A save is a hard boundary for undo coalescing so later typing cannot
        // merge into an entry that predates the saved state.
        self.buffer.break_undo_coalescing();
        let output = match self.line_ending {
            LineEnding::Lf => self.buffer.text(),
            LineEnding::CrLf => self.buffer.text().replace('\n', "\r\n"),
        };
        fs::write(path, output.as_bytes()).map_err(|source| DocumentError::Write {
            path: path.to_path_buf(),
            source,
        })?;
        self.saved_state_id = self.buffer.state_id();
        self.dirty_override = None;
        Ok(())
    }
}

/// Normalize CRLF and lone CR line endings to LF for internal editing.
pub fn normalize_newlines(text: &str) -> (String, LineEnding) {
    let line_ending = if text.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    if !text.contains('\r') {
        return (text.to_owned(), line_ending);
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    (normalized, line_ending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn untitled_is_clean_until_edited_and_undo_returns_clean() {
        let mut document = Document::untitled();
        assert!(!document.is_dirty());
        assert_eq!(document.file_name(), "Untitled");
        assert_eq!(document.language(), Language::PlainText);

        document.buffer_mut().insert_text("x");
        assert!(document.is_dirty());
        assert!(document.buffer_mut().undo());
        assert!(!document.is_dirty());
    }

    #[test]
    fn crlf_is_normalized_in_memory_and_preserved_on_save() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "fn main() {\r\n    let x = 1;\r\n}\r\n").unwrap();

        let mut document = Document::open(&path).unwrap();
        assert_eq!(document.line_ending(), LineEnding::CrLf);
        assert_eq!(document.language(), Language::Rust);
        assert_eq!(document.text(), "fn main() {\n    let x = 1;\n}\n");
        assert!(!document.is_dirty());

        document.buffer_mut().move_document_end(false);
        document.buffer_mut().insert_text("// end");
        assert!(document.is_dirty());
        document.save().unwrap();
        assert!(!document.is_dirty());

        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw, "fn main() {\r\n    let x = 1;\r\n}\r\n// end");
        assert!(!raw.contains("\r\n\n"));
    }

    #[test]
    fn save_breaks_typing_coalescing_and_save_as_sets_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("notes.txt");
        let mut document = Document::untitled();
        document.buffer_mut().insert_text("hello");
        assert!(document.save().is_err());
        document.save_as(&path).unwrap();
        assert!(!document.is_dirty());
        assert_eq!(document.path(), Some(path.as_path()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");

        document.buffer_mut().insert_text("world");
        assert!(document.is_dirty());
        document.buffer_mut().undo();
        assert_eq!(document.text(), "hello");
        assert!(!document.is_dirty());
        document.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    }

    #[test]
    fn invalid_utf8_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("binary.dat");
        fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            Document::open(&path),
            Err(DocumentError::InvalidUtf8 { .. })
        ));
    }

    #[test]
    fn language_detection_covers_design_matrix() {
        let cases = [
            ("a.rs", Language::Rust),
            ("a.tsx", Language::TypeScript),
            ("a.jsx", Language::JavaScript),
            ("a.py", Language::Python),
            ("a.c", Language::C),
            ("a.cpp", Language::Cpp),
            ("a.md", Language::Markdown),
            ("a.json", Language::Json),
            ("a.toml", Language::Toml),
            ("a.txt", Language::PlainText),
        ];
        for (name, expected) in cases {
            assert_eq!(Language::from_path(Path::new(name)), expected, "{name}");
        }
    }

    #[test]
    fn replace_normalized_clean_and_reload_preserve_cursor_and_line_ending() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let mut document = Document::open(&path).unwrap();
        document.buffer_mut().set_tab_width(2);
        document.buffer_mut().set_cursor(Position::new(2, 1), false);
        document.buffer_mut().insert_text("XYZ");
        document.buffer_mut().set_cursor(Position::new(2, 1), false);
        assert!(document.is_dirty());

        document.replace_normalized_clean("one\n\ttwo\nthree", LineEnding::CrLf);
        assert!(!document.is_dirty());
        assert_eq!(document.line_ending(), LineEnding::CrLf);
        assert_eq!(document.text(), "one\n\ttwo\nthree");
        assert_eq!(document.cursor(), Position::new(2, 1));
        assert_eq!(document.buffer().tab_width(), 2);

        document.buffer_mut().set_cursor(Position::new(0, 0), false);
        document.buffer_mut().insert_text("edited");
        assert!(document.is_dirty());
        fs::write(&path, "first\r\nsecond\r\nthird\r\n").unwrap();
        document.reload_from_disk().unwrap();
        assert_eq!(document.text(), "first\nsecond\nthird\n");
        assert_eq!(document.line_ending(), LineEnding::CrLf);
        assert!(!document.is_dirty());
        assert_eq!(document.buffer().tab_width(), 2);
        // Cursor stays at the end of the first line because the old position
        // (0, 6) is clamped to the new line length (5).
        assert_eq!(document.cursor(), Position::new(0, 5));
    }
    #[test]
    fn sync_content_from_preserves_undo_history_and_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(
            &path,
            "alpha
beta
",
        )
        .unwrap();
        let mut source = Document::open(&path).unwrap();
        let mut peer = Document::open(&path).unwrap();

        peer.buffer_mut().set_cursor(Position::new(0, 3), false);
        peer.buffer_mut().insert_text("B");
        source.buffer_mut().set_cursor(Position::new(1, 2), false);
        source.buffer_mut().insert_text("A");
        peer.buffer_mut().set_cursor(Position::new(0, 3), false);

        peer.sync_content_from(&source);
        assert_eq!(peer.text(), source.text());
        assert_eq!(
            peer.text(),
            "alpha
beAta
"
        );
        assert!(peer.is_dirty());
        assert_eq!(peer.cursor(), Position::new(0, 3));
        assert!(peer.buffer().can_undo(), "peer undo history must survive");

        assert!(peer.buffer_mut().undo());
        assert_eq!(
            peer.text(),
            "alpBha
beta
"
        );
        assert!(peer.buffer_mut().undo());
        assert_eq!(
            peer.text(),
            "alpha
beta
"
        );
    }

    #[test]
    fn crlf_document_insert_and_replace_spans_never_double_carriage_returns() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "a\r\nb\r\n").unwrap();
        let mut document = Document::open(&path).unwrap();
        assert_eq!(document.line_ending(), LineEnding::CrLf);

        document.buffer_mut().move_document_end(false);
        document.buffer_mut().insert_text("c\r\nd\r");
        assert_eq!(document.text(), "a\nb\nc\nd\n");
        assert!(!document.text().contains('\r'));

        assert!(document.buffer_mut().replace_spans(&[(
            Position::new(0, 1),
            Position::new(0, 1),
            "\r\nX\r\n".to_owned(),
        )]));
        assert_eq!(document.text(), "a\nX\n\nb\nc\nd\n");
        assert!(!document.text().contains('\r'));

        document.save().unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("\r\r\n"));
        assert_eq!(raw, document.text().replace('\n', "\r\n"));
    }

    #[test]
    fn sync_from_parts_coalesces_full_document_undo_entries() {
        let mut peer = Document::from_untitled_text("base\n");
        assert!(!peer.is_dirty());
        for text in ["one\n", "two\n", "three\n"] {
            peer.sync_from_parts(text, LineEnding::Lf, true);
            assert_eq!(peer.text(), text);
            assert!(peer.is_dirty());
        }
        // Consecutive peer syncs share one undo entry, so undoing returns to
        // the pre-sync saved state instead of replaying full-document steps.
        assert!(peer.buffer_mut().undo());
        assert_eq!(peer.text(), "base\n");
        assert!(!peer.is_dirty());
        assert!(!peer.buffer().can_undo());
        assert!(peer.buffer_mut().redo());
        assert_eq!(peer.text(), "three\n");
        assert!(peer.is_dirty());
    }

    #[test]
    fn sync_dirty_without_content_change_does_not_forge_saved_state() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "base\n").unwrap();
        let mut document = Document::open(&path).unwrap();
        document.buffer_mut().insert_text("x");
        document.save().unwrap();
        assert!(!document.is_dirty());
        let saved_state = document.state_id();
        assert_eq!(document.saved_state_id, saved_state);

        let saved_text = document.text();
        document.sync_from_parts(&saved_text, LineEnding::Lf, true);
        assert!(document.is_dirty());
        assert_eq!(document.saved_state_id, saved_state);
        assert_eq!(document.state_id(), saved_state);
        assert!(document.buffer_mut().undo());
        assert_eq!(document.text(), "base\n");
        assert!(
            document.is_dirty(),
            "undoing to an earlier state must not look clean"
        );

        document.sync_from_parts("base\n", LineEnding::Lf, false);
        assert!(!document.is_dirty());
        document.sync_from_parts("base\n", LineEnding::Lf, true);
        assert!(document.is_dirty());
        document.save().unwrap();
        assert!(!document.is_dirty());
    }

    #[test]
    fn sync_save_sync_undo_returns_saved_version() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "base\n").unwrap();
        let mut document = Document::open(&path).unwrap();

        document.sync_from_parts("one\n", LineEnding::Lf, true);
        assert!(document.is_dirty());
        document.save().unwrap();
        assert!(!document.is_dirty());
        let saved_text = document.text();

        document.sync_from_parts("two\n", LineEnding::Lf, true);
        assert_eq!(document.text(), "two\n");
        assert!(document.is_dirty());
        assert!(document.buffer_mut().undo());
        assert_eq!(document.text(), saved_text);
        assert!(!document.is_dirty());
    }

    #[test]
    fn clean_sync_seals_coalescing_boundary() {
        let mut document = Document::from_untitled_text("base\n");
        document.sync_from_parts("one\n", LineEnding::Lf, true);
        document.sync_from_parts("clean\n", LineEnding::Lf, false);
        assert!(!document.is_dirty());

        document.sync_from_parts("two\n", LineEnding::Lf, true);
        assert!(document.is_dirty());
        assert!(document.buffer_mut().undo());
        assert_eq!(document.text(), "clean\n");
        assert!(!document.is_dirty());
    }

    #[test]
    fn dirty_sync_then_edit_then_undo_to_saved_is_clean() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "base\n").unwrap();
        let mut document = Document::open(&path).unwrap();

        document.sync_from_parts("base\n", LineEnding::Lf, true);
        assert!(document.is_dirty());
        document.buffer_mut().insert_text("x");
        assert!(document.is_dirty());
        assert!(document.buffer_mut().undo());
        assert_eq!(document.text(), "base\n");
        assert!(!document.is_dirty());
    }

    #[test]
    fn crlf_document_replace_text_clean_does_not_double_carriage_returns() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "a\r\nb\r\n").unwrap();
        let mut document = Document::open(&path).unwrap();
        assert_eq!(document.line_ending(), LineEnding::CrLf);

        document.buffer_mut().replace_text_clean("x\r\ny\r\n");
        assert_eq!(document.text(), "x\ny\n");
        assert!(!document.text().contains('\r'));
        document.save().unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw, "x\r\ny\r\n");
        assert!(!raw.contains("\r\r\n"));
    }
}
