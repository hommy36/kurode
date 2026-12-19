//! Rope-backed editable text buffer with grapheme-aware cursor movement and
//! a coalescing undo/redo stack.

use std::borrow::Cow;

use ropey::Rope;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Zero-based logical line and character column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Position {
    pub line: usize,
    pub col: usize,
}

impl Position {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

/// Selection expressed as normalized start/end positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: Position,
    pub end: Position,
}

/// A search match range (start inclusive, end exclusive) used by the editor
/// find bar and search result navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindMatch {
    pub start: Position,
    pub end: Position,
}

impl Selection {
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

const MAX_UNDO_ENTRIES: usize = 500;
/// Fixed budget for the text payloads (removed + inserted bytes) retained in
/// the undo stack. Keeps memory bounded for large documents or huge atomic
/// edits; the oldest entries are evicted first.
const MAX_UNDO_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndoKind {
    Typing,
    DeleteBack,
    DeleteForward,
    Sync,
    Other,
}

#[derive(Debug, Clone)]
struct TextEdit {
    start: usize,
    removed: String,
    inserted: String,
}

#[derive(Debug, Clone, Copy)]
struct CursorSnapshot {
    cursor: Position,
    anchor: Option<Position>,
}

#[derive(Debug, Clone)]
struct UndoEntry {
    kind: UndoKind,
    edits: Vec<TextEdit>,
    before: CursorSnapshot,
    after: CursorSnapshot,
    before_state: u64,
    after_state: u64,
}

/// Editable Unicode text buffer backed by [`Rope`].
///
/// Positions use zero-based logical lines and char columns. Cursor movement
/// operates on extended grapheme clusters, while vertical movement preserves
/// the desired cell column using Unicode display widths.
#[derive(Debug, Clone)]
pub struct TextBuffer {
    rope: Rope,
    cursor: Position,
    anchor: Option<Position>,
    preferred_visual_col: Option<usize>,
    tab_width: usize,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    next_state_id: u64,
    state_id: u64,
    revision: u64,
    merge_pending: bool,
    sync_merge_allowed: bool,
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl TextBuffer {
    pub fn new() -> Self {
        Self::from_text("")
    }

    pub fn from_text(text: &str) -> Self {
        let normalized = normalize_line_endings(text);
        Self {
            rope: Rope::from_str(&normalized),
            cursor: Position::default(),
            anchor: None,
            preferred_visual_col: None,
            tab_width: 4,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            next_state_id: 1,
            state_id: 0,
            revision: 0,
            merge_pending: false,
            sync_merge_allowed: false,
        }
    }

    pub fn set_tab_width(&mut self, tab_width: usize) {
        self.tab_width = tab_width.max(1);
    }

    /// Replace the whole buffer with clean text while preserving the tab width
    /// and clamping the cursor to the new content. Undo history, selection and
    /// preferred visual columns are reset. The new content receives a fresh
    /// monotonic state id so background parses can never mistake stale results
    /// for the reloaded content. Used by external hot-reload and hunk reject
    /// flows.
    pub fn replace_text_clean(&mut self, text: &str) {
        let old_cursor = self.cursor();
        let old_tab_width = self.tab_width;
        let old_revision = self.revision;
        let state_id = self.next_state_id;
        let mut fresh = Self::from_text(text);
        fresh.tab_width = old_tab_width;
        fresh.cursor = fresh.clamp_position(old_cursor);
        fresh.revision = old_revision.wrapping_add(1);
        fresh.state_id = state_id;
        fresh.next_state_id = state_id.saturating_add(1);
        *self = fresh;
    }

    pub fn tab_width(&self) -> usize {
        self.tab_width
    }

    /// Monotonic identity of the current edit state; used by save points and
    /// dirty tracking (`Document::saved_state_id`). Distinct from `revision`,
    /// which advances on every content transition including clean reloads.
    pub fn state_id(&self) -> u64 {
        self.state_id
    }

    /// Monotonic content revision that advances on every edit, undo/redo and
    /// clean reload. Used to invalidate derived caches such as find matches and
    /// syntax highlighting.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Stop merging subsequent typing/deletion and peer-sync replacements into
    /// the current undo entry. Also seals the peer-sync coalescing boundary so
    /// later syncs start a fresh undo entry.
    pub fn break_undo_coalescing(&mut self) {
        self.merge_pending = false;
        self.sync_merge_allowed = false;
    }

    pub fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    pub fn is_empty(&self) -> bool {
        self.rope.len_chars() == 0
    }

    pub fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    /// Full text with internal LF line endings.
    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    /// Number of characters on a logical line, excluding its trailing newline.
    pub fn line_len(&self, line: usize) -> usize {
        if line >= self.rope.len_lines() {
            return 0;
        }
        let text = self.rope.line(line);
        let mut len = text.len_chars();
        if len > 0 && text.char(len - 1) == '\n' {
            len -= 1;
        }
        len
    }

    /// Text of a logical line without its trailing newline.
    pub fn line_text(&self, line: usize) -> String {
        let len = self.line_len(line);
        if len == 0 {
            return String::new();
        }
        let start = self.rope.line_to_char(line);
        self.rope.slice(start..start + len).to_string()
    }

    pub fn cursor(&self) -> Position {
        self.clamp_position(self.cursor)
    }

    pub fn anchor(&self) -> Option<Position> {
        self.anchor.map(|anchor| self.clamp_position(anchor))
    }

    pub fn has_selection(&self) -> bool {
        self.anchor.is_some_and(|anchor| anchor != self.cursor)
    }

    pub fn selection(&self) -> Option<Selection> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            return None;
        }
        let (start, end) = if anchor <= self.cursor {
            (anchor, self.cursor)
        } else {
            (self.cursor, anchor)
        };
        Some(Selection {
            start: self.clamp_position(start),
            end: self.clamp_position(end),
        })
    }

    pub fn selected_text(&self) -> Option<String> {
        let selection = self.selection()?;
        let start = self.position_to_char(selection.start);
        let end = self.position_to_char(selection.end);
        Some(self.rope.slice(start..end).to_string())
    }

    pub fn select_all(&mut self) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;
        let end = self.position_at_end();
        self.anchor = Some(Position::new(0, 0));
        self.cursor = end;
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    /// Select the word (or punctuation/whitespace run) around `position`.
    pub fn select_word_at(&mut self, position: Position) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;
        let position = self.clamp_position(position);
        let line = position.line;
        let chars: Vec<char> = self.line_text(line).chars().collect();
        if chars.is_empty() {
            self.cursor = Position::new(line, 0);
            self.anchor = None;
            return;
        }
        let mut index = position.col.min(chars.len());
        if index >= chars.len() {
            index = chars.len() - 1;
        }
        if char_class(chars[index]) == CharClass::Whitespace
            && index > 0
            && char_class(chars[index - 1]) != CharClass::Whitespace
        {
            index -= 1;
        }
        let class = char_class(chars[index]);
        let mut start = index;
        while start > 0 && char_class(chars[start - 1]) == class {
            start -= 1;
        }
        let mut end = index + 1;
        while end < chars.len() && char_class(chars[end]) == class {
            end += 1;
        }
        self.anchor = Some(Position::new(line, start));
        self.cursor = Position::new(line, end);
    }

    /// Select the whole logical line containing `position` (excluding the line
    /// terminator).
    pub fn select_line_at(&mut self, position: Position) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;
        let position = self.clamp_position(position);
        let line = position.line;
        let len = self.line_len(line);
        self.anchor = Some(Position::new(line, 0));
        self.cursor = Position::new(line, len);
    }

    /// Replace multiple non-overlapping ranges with new text as one atomic
    /// undo step. Used by Replace All and regex replacements.
    ///
    /// Returns `false` without modifying the buffer when any position is out
    /// of bounds, a range is reversed, or the ranges are unsorted/overlapping.
    /// Inserted CRLF/CR line endings are normalized to LF.
    pub fn replace_spans(&mut self, replacements: &[(Position, Position, String)]) -> bool {
        let mut items: Vec<(usize, usize, String)> = Vec::new();
        let mut previous_end: Option<usize> = None;
        for (start, end, text) in replacements {
            let Some(start_char) = self.try_position_to_char(*start) else {
                return false;
            };
            let Some(end_char) = self.try_position_to_char(*end) else {
                return false;
            };
            if start_char > end_char {
                return false;
            }
            if let Some(previous_end) = previous_end
                && start_char < previous_end
            {
                return false;
            }
            previous_end = Some(end_char);
            let normalized = normalize_line_endings(text);
            if start_char == end_char && normalized.is_empty() {
                continue;
            }
            items.push((start_char, end_char, normalized.into_owned()));
        }
        if items.is_empty() {
            return false;
        }
        let first_start = items[0].0;
        let mut edits = Vec::with_capacity(items.len());
        let mut delta: isize = 0;
        let mut unchanged = true;
        for (start, end, text) in &items {
            let removed = self.rope.slice(*start..*end).to_string();
            if removed != *text {
                unchanged = false;
            }
            let adjusted_start = (*start as isize + delta) as usize;
            let inserted_chars = text.chars().count();
            let removed_chars = end - start;
            delta += inserted_chars as isize - removed_chars as isize;
            edits.push(TextEdit {
                start: adjusted_start,
                removed,
                inserted: text.clone(),
            });
        }
        if unchanged {
            return false;
        }
        let first_inserted_chars = items[0].2.chars().count();
        let before = self.snapshot();
        self.apply_forward(&edits);
        self.cursor = self.char_to_position(first_start + first_inserted_chars);
        self.anchor = None;
        self.preferred_visual_col = None;
        self.merge_pending = false;
        self.sync_merge_allowed = false;
        let after = self.snapshot();
        self.push_undo_entry(UndoKind::Other, edits, before, after);
        true
    }

    /// Place the cursor, optionally extending the existing selection.
    pub fn set_cursor(&mut self, position: Position, extend_selection: bool) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;
        let position = self.clamp_position(position);
        if extend_selection {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = position;
    }

    pub fn move_left(&mut self, extend_selection: bool) {
        self.horizontal_move(-1, extend_selection);
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        self.horizontal_move(1, extend_selection);
    }

    fn horizontal_move(&mut self, direction: i8, extend_selection: bool) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;

        if !extend_selection && let Some(selection) = self.selection() {
            self.cursor = if direction < 0 {
                selection.start
            } else {
                selection.end
            };
            self.anchor = None;
            return;
        }

        if extend_selection && self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }

        let cursor = self.cursor();
        let next = if direction < 0 {
            self.previous_grapheme_position(cursor)
        } else {
            self.next_grapheme_position(cursor)
        };
        self.cursor = next;
        if !extend_selection {
            self.anchor = None;
        }
    }

    pub fn move_up(&mut self, extend_selection: bool) {
        self.vertical_move(-1, extend_selection);
    }

    pub fn move_down(&mut self, extend_selection: bool) {
        self.vertical_move(1, extend_selection);
    }

    fn vertical_move(&mut self, delta: i32, extend_selection: bool) {
        self.break_undo_coalescing();
        let cursor = self.cursor();
        let desired = self
            .preferred_visual_col
            .unwrap_or_else(|| self.visual_col(cursor.line, cursor.col, self.tab_width));
        let last_line = self.rope.len_lines().saturating_sub(1);
        let target_line =
            (cursor.line as isize + delta as isize).clamp(0, last_line as isize) as usize;
        let target_col = self.char_col_for_visual_col(target_line, desired, self.tab_width);

        if extend_selection && self.anchor.is_none() {
            self.anchor = Some(cursor);
        }
        self.cursor = Position::new(target_line, target_col);
        if !extend_selection {
            self.anchor = None;
        }
        self.preferred_visual_col = Some(desired);
    }

    pub fn move_word_left(&mut self, extend_selection: bool) {
        self.word_move(-1, extend_selection);
    }

    pub fn move_word_right(&mut self, extend_selection: bool) {
        self.word_move(1, extend_selection);
    }

    fn word_move(&mut self, direction: i8, extend_selection: bool) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;

        if !extend_selection && let Some(selection) = self.selection() {
            self.cursor = if direction < 0 {
                selection.start
            } else {
                selection.end
            };
            self.anchor = None;
            return;
        }

        if extend_selection && self.anchor.is_none() {
            self.anchor = Some(self.cursor());
        }

        let mut index = self.position_to_char(self.cursor());
        index = self.word_boundary_char(index, direction);

        self.cursor = self.char_to_position(index);
        if !extend_selection {
            self.anchor = None;
        }
    }

    fn word_boundary_char(&self, mut index: usize, direction: i8) -> usize {
        let total = self.rope.len_chars();
        if direction < 0 {
            while index > 0 && self.rope.char(index - 1).is_whitespace() {
                index -= 1;
            }
            if index > 0 {
                let class = char_class(self.rope.char(index - 1));
                if class != CharClass::Whitespace {
                    while index > 0 && char_class(self.rope.char(index - 1)) == class {
                        index -= 1;
                    }
                }
            }
        } else {
            while index < total && self.rope.char(index).is_whitespace() {
                index += 1;
            }
            if index < total {
                let class = char_class(self.rope.char(index));
                if class != CharClass::Whitespace {
                    while index < total && char_class(self.rope.char(index)) == class {
                        index += 1;
                    }
                }
            }
        }
        index
    }

    pub fn move_home(&mut self, extend_selection: bool) {
        self.move_to_position(Position::new(self.cursor().line, 0), extend_selection);
    }

    pub fn move_end(&mut self, extend_selection: bool) {
        let line = self.cursor().line;
        let col = self.line_len(line);
        self.move_to_position(Position::new(line, col), extend_selection);
    }

    pub fn move_document_start(&mut self, extend_selection: bool) {
        self.move_to_position(Position::new(0, 0), extend_selection);
    }

    pub fn move_document_end(&mut self, extend_selection: bool) {
        let end = self.position_at_end();
        self.move_to_position(end, extend_selection);
    }

    fn move_to_position(&mut self, position: Position, extend_selection: bool) {
        self.break_undo_coalescing();
        self.preferred_visual_col = None;
        if extend_selection && self.anchor.is_none() {
            self.anchor = Some(self.cursor());
        }
        self.cursor = self.clamp_position(position);
        if !extend_selection {
            self.anchor = None;
        }
    }

    /// First and last logical line covered by the current selection (or the
    /// cursor line when there is no selection). A selection ending at column 0
    /// does not include that trailing line.
    fn selected_line_bounds(&self) -> (usize, usize) {
        let Some(selection) = self.selection() else {
            let line = self.cursor().line;
            return (line, line);
        };
        let mut last = selection.end.line;
        if selection.end.col == 0 && last > selection.start.line {
            last -= 1;
        }
        (selection.start.line, last)
    }

    fn line_full_end_char(&self, line: usize) -> usize {
        if line + 1 < self.rope.len_lines() {
            self.rope.line_to_char(line + 1)
        } else {
            self.rope.line_to_char(line) + self.line_len(line)
        }
    }

    fn line_block_span(&self, first: usize, last: usize) -> (usize, usize, bool) {
        let start = self.rope.line_to_char(first);
        let end = self.line_full_end_char(last);
        let trailing_newline = end > self.rope.line_to_char(last) + self.line_len(last);
        (start, end, trailing_newline)
    }

    fn line_contents(&self, first: usize, last: usize) -> Vec<String> {
        (first..=last).map(|line| self.line_text(line)).collect()
    }

    fn last_content_line(&self) -> usize {
        let lines = self.rope.len_lines();
        if lines > 1
            && self.line_len(lines - 1) == 0
            && self.rope.len_chars() > 0
            && self.rope.char(self.rope.len_chars() - 1) == '\n'
        {
            lines - 2
        } else {
            lines.saturating_sub(1)
        }
    }

    fn apply_structural_replacement(
        &mut self,
        start: usize,
        end: usize,
        inserted: &str,
        cursor_after: Position,
        anchor_after: Option<Position>,
    ) -> bool {
        let removed = self.rope.slice(start..end).to_string();
        if removed == inserted {
            let cursor_after = self.clamp_position(cursor_after);
            let anchor_after = anchor_after.map(|anchor| self.clamp_position(anchor));
            if cursor_after == self.cursor() && anchor_after == self.anchor() {
                return false;
            }
            let before = self.snapshot();
            self.cursor = cursor_after;
            self.anchor = anchor_after;
            self.preferred_visual_col = None;
            self.merge_pending = false;
            self.sync_merge_allowed = false;
            let after = self.snapshot();
            self.push_undo_entry(UndoKind::Other, Vec::new(), before, after);
            return true;
        }
        let edit = TextEdit {
            start,
            removed,
            inserted: inserted.to_owned(),
        };
        let before = self.snapshot();
        self.apply_forward(std::slice::from_ref(&edit));
        self.cursor = self.clamp_position(cursor_after);
        self.anchor = anchor_after.map(|anchor| self.clamp_position(anchor));
        self.preferred_visual_col = None;
        self.merge_pending = false;
        self.sync_merge_allowed = false;
        let after = self.snapshot();
        self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
        true
    }

    fn position_after_replacement(
        &self,
        start: usize,
        end: usize,
        replacement: &str,
        new_offset: usize,
    ) -> Position {
        let replacement_chars = replacement.chars().count();
        if new_offset <= start {
            self.char_to_position(new_offset)
        } else if new_offset <= start + replacement_chars {
            let start_pos = self.char_to_position(start);
            let prefix_chars = new_offset - start;
            let mut line = start_pos.line;
            let mut col = start_pos.col;
            for ch in replacement.chars().take(prefix_chars) {
                if ch == '\n' {
                    line += 1;
                    col = 0;
                } else {
                    col += 1;
                }
            }
            Position::new(line, col)
        } else {
            let old_offset = end + (new_offset - start - replacement_chars);
            self.char_to_position(old_offset)
        }
    }

    /// Toggle a line-comment prefix on the current line or all selected lines.
    /// Blank lines are left untouched; a single undo step restores the text,
    /// cursor and selection.
    pub fn toggle_line_comment(&mut self, prefix: &str) -> bool {
        let prefix = prefix.trim();
        if prefix.is_empty() {
            return false;
        }
        let (first, last) = self.selected_line_bounds();
        let contents = self.line_contents(first, last);
        let nonblank = |line: &str| !line.trim().is_empty();
        if !contents.iter().any(|line| nonblank(line)) {
            return false;
        }
        let leading_ws = |line: &str| {
            line.chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .count()
        };
        let is_commented = |line: &str| line.trim_start_matches([' ', '\t']).starts_with(prefix);
        let all_commented = contents
            .iter()
            .filter(|line| nonblank(line))
            .all(|line| is_commented(line));
        let mut new_contents = Vec::with_capacity(contents.len());
        let mut deltas = Vec::with_capacity(contents.len());
        if all_commented {
            let prefix_chars = prefix.chars().count();
            for line in &contents {
                if !nonblank(line) {
                    new_contents.push(line.clone());
                    deltas.push(0isize);
                    continue;
                }
                let indent = leading_ws(line);
                let mut chars: Vec<char> = line.chars().collect();
                let remove_count = prefix_chars
                    + usize::from(
                        indent + prefix_chars < chars.len() && chars[indent + prefix_chars] == ' ',
                    );
                chars.drain(indent..indent + remove_count);
                deltas.push(-(remove_count as isize));
                new_contents.push(chars.into_iter().collect());
            }
        } else {
            let insertion = if prefix.ends_with(' ') {
                prefix.to_owned()
            } else {
                format!("{prefix} ")
            };
            let insertion_chars = insertion.chars().count();
            for line in &contents {
                if !nonblank(line) || is_commented(line) {
                    new_contents.push(line.clone());
                    deltas.push(0);
                    continue;
                }
                let indent = leading_ws(line);
                let mut chars: Vec<char> = line.chars().collect();
                let inserted: Vec<char> = insertion.chars().collect();
                chars.splice(indent..indent, inserted);
                deltas.push(insertion_chars as isize);
                new_contents.push(chars.into_iter().collect());
            }
        }
        let (start, end, trailing_newline) = self.line_block_span(first, last);
        let mut replacement = new_contents.join("\n");
        if trailing_newline {
            replacement.push('\n');
        }
        let map_pos = |position: Position| -> Position {
            if position.line >= first && position.line <= last {
                let delta = deltas[position.line - first];
                let col = (position.col as isize + delta).max(0) as usize;
                Position::new(position.line, col)
            } else {
                position
            }
        };
        let cursor_after = map_pos(self.cursor());
        let anchor_after = self.anchor().map(map_pos);
        self.apply_structural_replacement(start, end, &replacement, cursor_after, anchor_after)
    }

    /// Wrap or unwrap the current line/selected lines with block comment tokens.
    pub fn toggle_block_comment(&mut self, start_marker: &str, end_marker: &str) -> bool {
        if start_marker.is_empty() || end_marker.is_empty() {
            return false;
        }
        let (first, last) = self.selected_line_bounds();
        let start = self.rope.line_to_char(first);
        let end = self.rope.line_to_char(last) + self.line_len(last);
        let block = self.rope.slice(start..end).to_string();
        if block.trim().is_empty() {
            return false;
        }
        let marker_chars = start_marker.chars().count();
        let (replacement, map_local): (String, Box<dyn Fn(usize) -> usize>) =
            if block.trim_start().starts_with(start_marker)
                && block.trim_end().ends_with(end_marker)
            {
                let lead = block.len() - block.trim_start().len();
                let trailing = block.len() - block.trim_end().len();
                let inner_end = block.len().saturating_sub(trailing + end_marker.len());
                if lead + start_marker.len() <= inner_end {
                    let lead_chars = block[..lead].chars().count();
                    let marker_chars = start_marker.chars().count();
                    let inner_end_chars = block[..inner_end].chars().count();
                    let replacement = format!(
                        "{}{}",
                        &block[..lead],
                        &block[lead + start_marker.len()..inner_end]
                    );
                    let map: Box<dyn Fn(usize) -> usize> = Box::new(move |local: usize| {
                        if local <= lead_chars {
                            local
                        } else if local < lead_chars + marker_chars {
                            lead_chars
                        } else if local <= inner_end_chars {
                            local - marker_chars
                        } else {
                            inner_end_chars - marker_chars
                        }
                    });
                    (replacement, map)
                } else {
                    let replacement = format!("{start_marker}{block}{end_marker}");
                    let map: Box<dyn Fn(usize) -> usize> =
                        Box::new(move |local: usize| marker_chars + local);
                    (replacement, map)
                }
            } else {
                let replacement = format!("{start_marker}{block}{end_marker}");
                let map: Box<dyn Fn(usize) -> usize> =
                    Box::new(move |local: usize| marker_chars + local);
                (replacement, map)
            };
        let replacement_chars = replacement.chars().count();
        let map_pos = |position: Position| -> Position {
            let old_offset = self.position_to_char(position);
            let new_offset = if old_offset < start {
                old_offset
            } else if old_offset <= end {
                start + map_local(old_offset - start)
            } else {
                let delta = replacement_chars as isize - (end - start) as isize;
                (old_offset as isize + delta) as usize
            };
            self.position_after_replacement(start, end, &replacement, new_offset)
        };
        let cursor_after = map_pos(self.cursor());
        let anchor_after = self.anchor().map(map_pos);
        self.apply_structural_replacement(start, end, &replacement, cursor_after, anchor_after)
    }

    /// Move the current line or selected line range up by one line.
    pub fn move_lines_up(&mut self) -> bool {
        let (first, last) = self.selected_line_bounds();
        if first == 0 {
            return false;
        }
        let previous = first - 1;
        let (start, end, trailing_newline) = self.line_block_span(previous, last);
        let contents = self.line_contents(previous, last);
        let mut rotated = Vec::with_capacity(contents.len());
        rotated.extend(contents[1..].iter().cloned());
        rotated.push(contents[0].clone());
        let mut replacement = rotated.join("\n");
        if trailing_newline {
            replacement.push('\n');
        }
        let has_selection = self.has_selection();
        let boundary = Position::new(last + 1, 0);
        let map_pos = |position: Position| -> Position {
            if has_selection && position == boundary {
                return Position::new(last, 0);
            }
            let line = if position.line == previous {
                last
            } else if position.line > previous && position.line <= last {
                position.line - 1
            } else {
                position.line
            };
            Position::new(line, position.col)
        };
        let cursor_after = map_pos(self.cursor());
        let anchor_after = self.anchor().map(map_pos);
        self.apply_structural_replacement(start, end, &replacement, cursor_after, anchor_after)
    }

    /// Move the current line or selected line range down by one line.
    pub fn move_lines_down(&mut self) -> bool {
        let (first, last) = self.selected_line_bounds();
        if last >= self.last_content_line() {
            return false;
        }
        let next = last + 1;
        let (start, end, trailing_newline) = self.line_block_span(first, next);
        let contents = self.line_contents(first, next);
        let mut rotated = Vec::with_capacity(contents.len());
        rotated.push(contents.last().cloned().unwrap_or_default());
        rotated.extend(contents[..contents.len().saturating_sub(1)].iter().cloned());
        let mut replacement = rotated.join("\n");
        if trailing_newline {
            replacement.push('\n');
        }
        let has_selection = self.has_selection();
        let boundary = Position::new(last + 1, 0);
        let map_pos = |position: Position| -> Position {
            if has_selection && position == boundary {
                return Position::new(last + 2, 0);
            }
            let line = if position.line == next {
                first
            } else if position.line >= first && position.line <= last {
                position.line + 1
            } else {
                position.line
            };
            Position::new(line, position.col)
        };
        let cursor_after = map_pos(self.cursor());
        let anchor_after = self.anchor().map(map_pos);
        self.apply_structural_replacement(start, end, &replacement, cursor_after, anchor_after)
    }

    /// Duplicate the current line or selected line range below itself.
    pub fn duplicate_lines_down(&mut self) -> bool {
        if self.rope.len_chars() == 0 {
            return false;
        }
        let (first, last) = self.selected_line_bounds();
        let (start, end, trailing_newline) = self.line_block_span(first, last);
        let contents = self.line_contents(first, last);
        let block_join = contents.join("\n");
        let original = self.rope.slice(start..end).to_string();
        let replacement = if trailing_newline {
            format!("{original}{block_join}\n")
        } else {
            format!("{original}\n{block_join}")
        };
        let shift = last - first + 1;
        let has_selection = self.has_selection();
        let boundary = Position::new(last + 1, 0);
        let map_pos = |position: Position| -> Position {
            if has_selection && position == boundary {
                return Position::new(last + 1 + shift, 0);
            }
            let line = if position.line >= first && position.line <= last {
                position.line + shift
            } else {
                position.line
            };
            Position::new(line, position.col)
        };
        let cursor_after = map_pos(self.cursor());
        let anchor_after = self.anchor().map(map_pos);
        self.apply_structural_replacement(start, end, &replacement, cursor_after, anchor_after)
    }

    /// Delete the current line or selected line range.
    pub fn delete_lines(&mut self) -> bool {
        if self.rope.len_chars() == 0 {
            return false;
        }
        let (first, last) = self.selected_line_bounds();
        if last + 1 < self.rope.len_lines() {
            let start = self.rope.line_to_char(first);
            let end = self.line_full_end_char(last);
            let cursor_after = Position::new(first, 0);
            return self.apply_structural_replacement(start, end, "", cursor_after, None);
        }
        let end = self.rope.line_to_char(last) + self.line_len(last);
        if first == 0 {
            return self.apply_structural_replacement(0, end, "", Position::new(0, 0), None);
        }
        let start = self.rope.line_to_char(first);
        let previous_line = first - 1;
        let previous_len = self.line_len(previous_line);
        self.apply_structural_replacement(
            start - 1,
            end,
            "",
            Position::new(previous_line, previous_len),
            None,
        )
    }

    /// Insert text at the cursor, replacing any active selection.
    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.preferred_visual_col = None;
        let before = self.snapshot();
        let had_selection = self.has_selection();

        let (start_char, removed) = if let Some(selection) = self.selection() {
            let start = self.position_to_char(selection.start);
            let end = self.position_to_char(selection.end);
            (start, self.rope.slice(start..end).to_string())
        } else {
            (self.position_to_char(self.cursor()), String::new())
        };

        let inserted = normalize_line_endings(text);
        let inserted_text = inserted.as_ref();
        let inserted_chars = inserted_text.chars().count();
        let edit = TextEdit {
            start: start_char,
            removed,
            inserted: inserted_text.to_owned(),
        };
        self.apply_forward(std::slice::from_ref(&edit));

        let after_char = start_char + inserted_chars;
        self.cursor = self.char_to_position(after_char);
        self.anchor = None;
        let after = self.snapshot();

        let single_char =
            inserted_text.chars().count() == 1 && inserted_text != "\n" && !had_selection;
        let char = inserted_text.chars().next().unwrap_or_default();
        let kind = if !had_selection && single_char && (char.is_alphanumeric() || char == '_') {
            UndoKind::Typing
        } else {
            UndoKind::Other
        };
        let can_merge = single_char
            && kind == UndoKind::Typing
            && self.merge_pending
            && before.anchor.is_none()
            && self.undo_stack.last().is_some_and(|entry| {
                entry.kind == UndoKind::Typing
                    && entry.after.cursor == before.cursor
                    && entry.after.anchor.is_none()
            });

        if can_merge {
            self.merge_into_top(kind, vec![edit], before, after);
        } else {
            self.push_undo_entry(kind, vec![edit], before, after);
        }
        self.merge_pending = kind == UndoKind::Typing;
    }

    pub fn newline(&mut self) {
        self.insert_text("\n");
        self.merge_pending = false;
    }

    /// Delete the character before the cursor, or the active selection.
    pub fn backspace(&mut self) {
        self.preferred_visual_col = None;
        let before = self.snapshot();

        if let Some(selection) = self.selection() {
            let start = self.position_to_char(selection.start);
            let end = self.position_to_char(selection.end);
            let removed = self.rope.slice(start..end).to_string();
            let edit = TextEdit {
                start,
                removed,
                inserted: String::new(),
            };
            self.apply_forward(std::slice::from_ref(&edit));
            self.cursor = selection.start;
            self.anchor = None;
            let after = self.snapshot();
            self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
            self.merge_pending = false;
            return;
        }

        let cursor = self.cursor();
        if cursor.line == 0 && cursor.col == 0 {
            return;
        }
        let start = self.previous_grapheme_position(cursor);
        let start_char = self.position_to_char(start);
        let end_char = self.position_to_char(cursor);
        let removed = self.rope.slice(start_char..end_char).to_string();
        let edit = TextEdit {
            start: start_char,
            removed,
            inserted: String::new(),
        };
        self.apply_forward(std::slice::from_ref(&edit));
        self.cursor = start;
        self.anchor = None;
        let after = self.snapshot();

        let can_merge = self.merge_pending
            && before.anchor.is_none()
            && self.undo_stack.last().is_some_and(|entry| {
                entry.kind == UndoKind::DeleteBack
                    && entry.after.cursor == before.cursor
                    && entry.after.anchor.is_none()
            });
        if can_merge {
            self.merge_into_top(UndoKind::DeleteBack, vec![edit], before, after);
        } else {
            self.push_undo_entry(UndoKind::DeleteBack, vec![edit], before, after);
        }
        self.merge_pending = true;
    }

    /// Delete the character after the cursor, or the active selection.
    pub fn delete(&mut self) {
        self.preferred_visual_col = None;
        let before = self.snapshot();

        if let Some(selection) = self.selection() {
            let start = self.position_to_char(selection.start);
            let end = self.position_to_char(selection.end);
            let removed = self.rope.slice(start..end).to_string();
            let edit = TextEdit {
                start,
                removed,
                inserted: String::new(),
            };
            self.apply_forward(std::slice::from_ref(&edit));
            self.cursor = selection.start;
            self.anchor = None;
            let after = self.snapshot();
            self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
            self.merge_pending = false;
            return;
        }

        let cursor = self.cursor();
        let end = self.next_grapheme_position(cursor);
        if end == cursor {
            return;
        }
        let start_char = self.position_to_char(cursor);
        let end_char = self.position_to_char(end);
        let removed = self.rope.slice(start_char..end_char).to_string();
        let edit = TextEdit {
            start: start_char,
            removed,
            inserted: String::new(),
        };
        self.apply_forward(std::slice::from_ref(&edit));
        self.cursor = self.char_to_position(start_char);
        self.anchor = None;
        let after = self.snapshot();

        let can_merge = self.merge_pending
            && before.anchor.is_none()
            && self.undo_stack.last().is_some_and(|entry| {
                entry.kind == UndoKind::DeleteForward
                    && entry.after.cursor == before.cursor
                    && entry.after.anchor.is_none()
            });
        if can_merge {
            self.merge_into_top(UndoKind::DeleteForward, vec![edit], before, after);
        } else {
            self.push_undo_entry(UndoKind::DeleteForward, vec![edit], before, after);
        }
        self.merge_pending = true;
    }

    /// Delete from the cursor to the previous word boundary (or delete selection).
    pub fn delete_word_left(&mut self) {
        if self.has_selection() {
            self.backspace();
            return;
        }
        let cursor = self.cursor();
        let end_char = self.position_to_char(cursor);
        let start_char = self.word_boundary_char(end_char, -1);
        if start_char >= end_char {
            return;
        }
        self.preferred_visual_col = None;
        let before = self.snapshot();
        let removed = self.rope.slice(start_char..end_char).to_string();
        let edit = TextEdit {
            start: start_char,
            removed,
            inserted: String::new(),
        };
        self.apply_forward(std::slice::from_ref(&edit));
        self.cursor = self.char_to_position(start_char);
        self.anchor = None;
        let after = self.snapshot();
        self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
        self.merge_pending = false;
    }

    /// Delete from the cursor to the next word boundary (or delete selection).
    pub fn delete_word_right(&mut self) {
        if self.has_selection() {
            self.delete();
            return;
        }
        let cursor = self.cursor();
        let start_char = self.position_to_char(cursor);
        let end_char = self.word_boundary_char(start_char, 1);
        if end_char <= start_char {
            return;
        }
        self.preferred_visual_col = None;
        let before = self.snapshot();
        let removed = self.rope.slice(start_char..end_char).to_string();
        let edit = TextEdit {
            start: start_char,
            removed,
            inserted: String::new(),
        };
        self.apply_forward(std::slice::from_ref(&edit));
        self.cursor = self.char_to_position(start_char);
        self.anchor = None;
        let after = self.snapshot();
        self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
        self.merge_pending = false;
    }

    /// Indent all lines in `start_line..=end_line` as a single atomic undo step.
    pub fn indent_lines(&mut self, start_line: usize, end_line: usize, indent: &str) {
        let last_line = self.rope.len_lines().saturating_sub(1);
        let start_line = start_line.min(last_line);
        let end_line = end_line.min(last_line);
        if start_line > end_line || indent.is_empty() {
            return;
        }
        let indent = normalize_line_endings(indent);
        let indent = indent.as_ref();
        self.preferred_visual_col = None;
        let before = self.snapshot();
        let start_char = self.rope.line_to_char(start_line);
        let end_char = self.position_to_char(Position::new(end_line, self.line_len(end_line)));
        let removed = self.rope.slice(start_char..end_char).to_string();

        let indent_chars = indent.chars().count();
        let mut inserted =
            String::with_capacity(removed.len() + (end_line - start_line + 1) * indent.len());
        let mut added_per_line = Vec::with_capacity(end_line - start_line + 1);
        for line in start_line..=end_line {
            if line > start_line {
                inserted.push('\n');
            }
            let text = self.line_text(line);
            if start_line == end_line || !text.is_empty() {
                inserted.push_str(indent);
                added_per_line.push(indent_chars);
            } else {
                added_per_line.push(0);
            }
            inserted.push_str(&text);
        }
        if inserted == removed {
            return;
        }

        let edit = TextEdit {
            start: start_char,
            removed,
            inserted,
        };
        self.apply_forward(std::slice::from_ref(&edit));

        let shift_pos = |pos: Position| -> Position {
            if pos.line >= start_line && pos.line <= end_line {
                let delta = added_per_line[pos.line - start_line];
                if pos.line == start_line || pos.col > 0 {
                    Position::new(pos.line, pos.col + delta)
                } else {
                    pos
                }
            } else {
                pos
            }
        };
        self.cursor = self.clamp_position(shift_pos(before.cursor));
        self.anchor = before
            .anchor
            .map(|anchor| self.clamp_position(shift_pos(anchor)));
        let after = self.snapshot();
        self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
        self.merge_pending = false;
    }

    /// Outdent all lines in `start_line..=end_line` as a single atomic undo step.
    pub fn outdent_lines(&mut self, start_line: usize, end_line: usize, tab_width: usize) {
        let last_line = self.rope.len_lines().saturating_sub(1);
        let start_line = start_line.min(last_line);
        let end_line = end_line.min(last_line);
        let tab_width = tab_width.max(1);
        if start_line > end_line {
            return;
        }
        self.preferred_visual_col = None;
        let before = self.snapshot();
        let start_char = self.rope.line_to_char(start_line);
        let end_char = self.position_to_char(Position::new(end_line, self.line_len(end_line)));
        let removed = self.rope.slice(start_char..end_char).to_string();

        let mut inserted = String::with_capacity(removed.len());
        let mut removed_per_line = Vec::with_capacity(end_line - start_line + 1);
        let mut any_changed = false;
        for line in start_line..=end_line {
            if line > start_line {
                inserted.push('\n');
            }
            let text = self.line_text(line);
            let mut remove_chars = 0;
            let mut remove_bytes = 0;
            for ch in text.chars().take(tab_width) {
                if ch == ' ' {
                    remove_chars += 1;
                    remove_bytes += 1;
                } else if ch == '\t' && remove_chars == 0 {
                    remove_chars = 1;
                    remove_bytes = 1;
                    break;
                } else {
                    break;
                }
            }
            if remove_chars > 0 {
                any_changed = true;
            }
            removed_per_line.push(remove_chars);
            inserted.push_str(&text[remove_bytes..]);
        }
        if !any_changed {
            return;
        }

        let edit = TextEdit {
            start: start_char,
            removed,
            inserted,
        };
        self.apply_forward(std::slice::from_ref(&edit));

        let shift_pos = |pos: Position| -> Position {
            if pos.line >= start_line && pos.line <= end_line {
                let delta = removed_per_line[pos.line - start_line];
                Position::new(pos.line, pos.col.saturating_sub(delta))
            } else {
                pos
            }
        };
        self.cursor = self.clamp_position(shift_pos(before.cursor));
        self.anchor = before
            .anchor
            .map(|anchor| self.clamp_position(shift_pos(anchor)));
        let after = self.snapshot();
        self.push_undo_entry(UndoKind::Other, vec![edit], before, after);
        self.merge_pending = false;
    }

    /// Replace the whole buffer as a single undoable edit for peer-pane
    /// synchronization. Consecutive calls coalesce into one entry so split
    /// panes do not accumulate full-document undo snapshots; the cursor is
    /// preserved and the selection is cleared. Coalescing stops at
    /// `break_undo_coalescing` boundaries (save / clean sync).
    pub(crate) fn replace_text_coalesced(&mut self, text: &str) -> bool {
        let normalized = normalize_line_endings(text);
        let inserted = normalized.as_ref();
        let removed = self.rope.to_string();
        if removed == inserted {
            return false;
        }
        let before = self.snapshot();
        let mut edit = TextEdit {
            start: 0,
            removed,
            inserted: inserted.to_owned(),
        };
        self.apply_forward(std::slice::from_ref(&edit));
        self.cursor = self.clamp_position(before.cursor);
        self.anchor = None;
        self.preferred_visual_col = None;
        self.merge_pending = false;
        let after = self.snapshot();

        let merge_index = if self.sync_merge_allowed && self.redo_stack.is_empty() {
            self.undo_stack.len().checked_sub(1).filter(|&index| {
                let entry = &self.undo_stack[index];
                entry.kind == UndoKind::Sync && entry.after_state == self.state_id
            })
        } else {
            None
        };
        self.redo_stack.clear();
        if let Some(index) = merge_index {
            let original_removed_len = self.undo_stack[index]
                .edits
                .first()
                .map(|edit| edit.removed.len())
                .unwrap_or(0);
            let merged_entry_bytes = original_removed_len + edit.inserted.len();
            if merged_entry_bytes <= MAX_UNDO_BYTES {
                let after_state = self.allocate_state_id();
                let inserted = std::mem::take(&mut edit.inserted);
                let entry = &mut self.undo_stack[index];
                let original_removed = entry
                    .edits
                    .first()
                    .map(|edit| edit.removed.clone())
                    .unwrap_or_default();
                entry.edits = vec![TextEdit {
                    start: 0,
                    removed: original_removed,
                    inserted,
                }];
                entry.after = after;
                entry.after_state = after_state;
                self.state_id = after_state;
                self.revision = self.revision.wrapping_add(1);
                self.sync_merge_allowed = true;
                self.trim_undo_stack();
                return true;
            }
        }
        self.push_undo_entry(UndoKind::Sync, vec![edit], before, after);
        self.sync_merge_allowed = true;
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo_stack.pop() else {
            self.merge_pending = false;
            return false;
        };
        self.apply_inverse(&entry.edits);
        self.cursor = self.clamp_position(entry.before.cursor);
        self.anchor = entry
            .before
            .anchor
            .map(|anchor| self.clamp_position(anchor));
        self.state_id = entry.before_state;
        self.revision = self.revision.wrapping_add(1);
        self.redo_stack.push(entry);
        self.preferred_visual_col = None;
        self.merge_pending = false;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.redo_stack.pop() else {
            self.merge_pending = false;
            return false;
        };
        self.apply_forward(&entry.edits);
        self.cursor = self.clamp_position(entry.after.cursor);
        self.anchor = entry.after.anchor.map(|anchor| self.clamp_position(anchor));
        self.state_id = entry.after_state;
        self.revision = self.revision.wrapping_add(1);
        self.undo_stack.push(entry);
        self.preferred_visual_col = None;
        self.merge_pending = false;
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn push_undo_entry(
        &mut self,
        kind: UndoKind,
        edits: Vec<TextEdit>,
        before: CursorSnapshot,
        after: CursorSnapshot,
    ) {
        self.redo_stack.clear();
        self.sync_merge_allowed = false;
        let before_state = self.state_id;
        let after_state = self.allocate_state_id();
        let entry = UndoEntry {
            kind,
            edits,
            before,
            after,
            before_state,
            after_state,
        };
        if undo_entry_bytes(&entry) <= MAX_UNDO_BYTES {
            self.undo_stack.push(entry);
            self.trim_undo_stack();
        }
        self.state_id = after_state;
        self.revision = self.revision.wrapping_add(1);
    }

    fn merge_into_top(
        &mut self,
        kind: UndoKind,
        edits: Vec<TextEdit>,
        before: CursorSnapshot,
        after: CursorSnapshot,
    ) {
        let edits_bytes: usize = edits
            .iter()
            .map(|edit| edit.removed.len() + edit.inserted.len())
            .sum();
        let merged_bytes = self
            .undo_stack
            .last()
            .map(|entry| undo_entry_bytes(entry) + edits_bytes)
            .unwrap_or(usize::MAX);
        if self.undo_stack.is_empty() || merged_bytes > MAX_UNDO_BYTES {
            self.push_undo_entry(kind, edits, before, after);
            return;
        }
        self.redo_stack.clear();
        self.sync_merge_allowed = false;
        let after_state = self.allocate_state_id();
        if let Some(entry) = self.undo_stack.last_mut() {
            debug_assert_eq!(entry.kind, kind);
            entry.edits.extend(edits);
            entry.after = after;
            entry.after_state = after_state;
        }
        self.trim_undo_stack();
        self.state_id = after_state;
        self.revision = self.revision.wrapping_add(1);
    }

    fn trim_undo_stack(&mut self) {
        while self.undo_stack.len() > MAX_UNDO_ENTRIES {
            self.undo_stack.remove(0);
        }
        let mut total: usize = self.undo_stack.iter().map(undo_entry_bytes).sum();
        while total > MAX_UNDO_BYTES && self.undo_stack.len() > 1 {
            let removed = self.undo_stack.remove(0);
            total -= undo_entry_bytes(&removed);
        }
    }

    fn allocate_state_id(&mut self) -> u64 {
        let id = self.next_state_id;
        self.next_state_id = self.next_state_id.saturating_add(1);
        id
    }

    fn snapshot(&self) -> CursorSnapshot {
        CursorSnapshot {
            cursor: self.cursor(),
            anchor: self.anchor.map(|anchor| self.clamp_position(anchor)),
        }
    }

    fn apply_forward(&mut self, edits: &[TextEdit]) {
        for edit in edits {
            let removed_chars = edit.removed.chars().count();
            if removed_chars > 0 {
                self.rope.remove(edit.start..edit.start + removed_chars);
            }
            if !edit.inserted.is_empty() {
                self.rope.insert(edit.start, &edit.inserted);
            }
        }
    }

    fn apply_inverse(&mut self, edits: &[TextEdit]) {
        for edit in edits.iter().rev() {
            let inserted_chars = edit.inserted.chars().count();
            if inserted_chars > 0 {
                self.rope.remove(edit.start..edit.start + inserted_chars);
            }
            if !edit.removed.is_empty() {
                self.rope.insert(edit.start, &edit.removed);
            }
        }
    }

    pub fn position_to_char(&self, position: Position) -> usize {
        let position = self.clamp_position(position);
        self.rope.line_to_char(position.line) + position.col
    }

    fn try_position_to_char(&self, position: Position) -> Option<usize> {
        if position.line >= self.rope.len_lines() || position.col > self.line_len(position.line) {
            return None;
        }
        Some(self.rope.line_to_char(position.line) + position.col)
    }

    pub fn char_to_position(&self, char_index: usize) -> Position {
        let index = char_index.min(self.rope.len_chars());
        let line = self.rope.char_to_line(index);
        let col = index - self.rope.line_to_char(line);
        self.clamp_position(Position::new(line, col))
    }

    fn position_at_end(&self) -> Position {
        self.char_to_position(self.rope.len_chars())
    }

    pub fn clamp_position(&self, position: Position) -> Position {
        let last_line = self.rope.len_lines().saturating_sub(1);
        let line = position.line.min(last_line);
        let col = position.col.min(self.line_len(line));
        Position::new(line, col)
    }

    fn previous_grapheme_position(&self, position: Position) -> Position {
        let position = self.clamp_position(position);
        if position.col > 0 {
            let line_text = self.line_text(position.line);
            let byte_limit = line_text
                .char_indices()
                .nth(position.col)
                .map(|(byte, _)| byte)
                .unwrap_or(line_text.len());
            let prefix = &line_text[..byte_limit];
            let mut col = 0;
            for grapheme in prefix.graphemes(true) {
                if grapheme.is_empty() {
                    continue;
                }
                let prev = col;
                col += grapheme.chars().count();
                if col >= position.col {
                    return Position::new(position.line, prev);
                }
            }
            Position::new(position.line, 0)
        } else if position.line > 0 {
            let line = position.line - 1;
            Position::new(line, self.line_len(line))
        } else {
            position
        }
    }

    fn next_grapheme_position(&self, position: Position) -> Position {
        let position = self.clamp_position(position);
        let line_len = self.line_len(position.line);
        if position.col < line_len {
            let line_text = self.line_text(position.line);
            let mut col = 0;
            for grapheme in line_text.graphemes(true) {
                if grapheme.is_empty() {
                    continue;
                }
                col += grapheme.chars().count();
                if col > position.col {
                    return Position::new(position.line, col.min(line_len));
                }
            }
            Position::new(position.line, line_len)
        } else if position.line + 1 < self.rope.len_lines() {
            Position::new(position.line + 1, 0)
        } else {
            position
        }
    }

    /// Convert a character column on `line` to a terminal cell column.
    pub fn visual_col(&self, line: usize, char_col: usize, tab_width: usize) -> usize {
        let tab_width = tab_width.max(1);
        let text = self.line_text(line);
        let char_limit = char_col.min(self.line_len(line));
        let byte_limit = text
            .char_indices()
            .nth(char_limit)
            .map(|(byte, _)| byte)
            .unwrap_or(text.len());
        let mut cell = 0;
        for grapheme in text[..byte_limit].graphemes(true) {
            cell += grapheme_cell_width(grapheme, cell, tab_width);
        }
        cell
    }

    /// Convert a desired terminal cell column to the nearest character boundary.
    pub fn char_col_for_visual_col(
        &self,
        line: usize,
        visual_col: usize,
        tab_width: usize,
    ) -> usize {
        let tab_width = tab_width.max(1);
        let text = self.line_text(line);
        let mut cell = 0;
        let mut char_col = 0;
        for grapheme in text.graphemes(true) {
            if grapheme.is_empty() {
                continue;
            }
            if cell >= visual_col {
                return char_col;
            }
            let width = grapheme_cell_width(grapheme, cell, tab_width);
            let chars = grapheme.chars().count();
            if cell + width > visual_col {
                return char_col;
            }
            cell += width;
            char_col += chars;
        }
        char_col
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punctuation,
}

fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Whitespace
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punctuation
    }
}

fn undo_entry_bytes(entry: &UndoEntry) -> usize {
    entry
        .edits
        .iter()
        .map(|edit| edit.removed.len() + edit.inserted.len())
        .sum()
}

/// Normalize CRLF and lone CR line endings to LF for internal storage.
fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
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
    Cow::Owned(normalized)
}

/// Display width of a grapheme cluster, handling tabs relative to `cell`.
pub fn grapheme_cell_width(grapheme: &str, cell: usize, tab_width: usize) -> usize {
    if grapheme == "\t" {
        let tab_width = tab_width.max(1);
        tab_width - (cell % tab_width)
    } else if grapheme.chars().any(char::is_control) {
        // Renderers replace control characters with spaces, so measure the
        // same replacement to keep cursor/click columns aligned with drawing.
        let clean: String = grapheme
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        UnicodeWidthStr::width(clean.as_str())
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_unicode_and_navigates_graphemes() {
        let mut buffer = TextBuffer::new();
        buffer.insert_text("a中b");
        assert_eq!(buffer.text(), "a中b");
        assert_eq!(buffer.cursor(), Position::new(0, 3));

        buffer.move_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 2));
        buffer.move_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 1));
        buffer.move_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 0));

        let mut flag = TextBuffer::from_text("👨‍👩‍👧‍👦x");
        flag.move_right(false);
        assert_eq!(flag.cursor(), Position::new(0, 7));
        flag.move_right(false);
        assert_eq!(flag.cursor(), Position::new(0, 8));
        flag.move_left(false);
        assert_eq!(flag.cursor(), Position::new(0, 7));
    }

    #[test]
    fn newline_and_backspace_cross_lines() {
        let mut buffer = TextBuffer::new();
        buffer.insert_text("hello");
        buffer.newline();
        buffer.insert_text("world");
        assert_eq!(buffer.text(), "hello\nworld");
        assert_eq!(buffer.cursor(), Position::new(1, 5));
        buffer.move_home(false);
        buffer.backspace();
        assert_eq!(buffer.text(), "helloworld");
        assert_eq!(buffer.cursor(), Position::new(0, 5));

        buffer.set_cursor(Position::new(0, 5), false);
        buffer.insert_text("\n");
        assert_eq!(buffer.text(), "hello\nworld");
        buffer.set_cursor(Position::new(0, 5), false);
        buffer.delete();
        assert_eq!(buffer.text(), "helloworld");
        assert_eq!(buffer.cursor(), Position::new(0, 5));
        buffer.move_left(false);
        buffer.delete();
        assert_eq!(buffer.text(), "hellworld");
        assert_eq!(buffer.cursor(), Position::new(0, 4));
    }

    #[test]
    fn selection_replacement_and_delete() {
        let mut buffer = TextBuffer::from_text("alpha beta gamma");
        buffer.set_cursor(Position::new(0, 6), false);
        buffer.set_cursor(Position::new(0, 10), true);
        assert_eq!(buffer.selected_text().as_deref(), Some("beta"));
        buffer.insert_text("中");
        assert_eq!(buffer.text(), "alpha 中 gamma");
        assert_eq!(buffer.cursor(), Position::new(0, 7));
        assert!(!buffer.has_selection());

        buffer.select_all();
        buffer.backspace();
        assert_eq!(buffer.text(), "");
        assert_eq!(buffer.cursor(), Position::new(0, 0));
    }

    #[test]
    fn typing_coalesces_into_one_undo_step_but_movement_breaks_it() {
        let mut buffer = TextBuffer::new();
        for ch in "hello".chars() {
            buffer.insert_text(&ch.to_string());
        }
        buffer.insert_text(" ");
        for ch in "world".chars() {
            buffer.insert_text(&ch.to_string());
        }
        buffer.move_left(false);
        buffer.move_right(false);
        // The cursor return breaks the merge boundary; one undo removes the last run.
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "hello ");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "hello");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "");
        assert!(!buffer.undo());
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "hello");
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "hello ");
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "hello world");
    }

    #[test]
    fn save_point_state_ids_track_undo_and_branching() {
        let mut buffer = TextBuffer::new();
        buffer.insert_text("a");
        let saved = buffer.state_id();
        buffer.break_undo_coalescing();
        buffer.insert_text("b");
        assert_ne!(buffer.state_id(), saved);
        buffer.undo();
        assert_eq!(buffer.state_id(), saved);
        buffer.redo();
        assert_eq!(buffer.text(), "ab");
        buffer.break_undo_coalescing();
        buffer.insert_text("c");
        assert_eq!(buffer.text(), "abc");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "ab");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "a");
        assert_eq!(buffer.state_id(), saved);
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "ab");
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "abc");
    }

    #[test]
    fn backspace_and_delete_coalesce() {
        let mut buffer = TextBuffer::from_text("abcdef");
        buffer.set_cursor(Position::new(0, 6), false);
        buffer.backspace();
        buffer.backspace();
        assert_eq!(buffer.text(), "abcd");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "abcdef");
        assert_eq!(buffer.cursor(), Position::new(0, 6));

        buffer.set_cursor(Position::new(0, 1), false);
        buffer.delete();
        buffer.delete();
        assert_eq!(buffer.text(), "adef");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "abcdef");
    }

    #[test]
    fn vertical_movement_preserves_visual_column_with_cjk_and_tabs() {
        let mut buffer = TextBuffer::from_text("a中b\n1234\nx");
        buffer.set_cursor(Position::new(0, 2), false); // after 中, still cell 3
        assert_eq!(buffer.visual_col(0, 2, 4), 3);
        buffer.move_down(false);
        assert_eq!(buffer.cursor(), Position::new(1, 3));
        buffer.move_down(false);
        assert_eq!(buffer.cursor(), Position::new(2, 1));
        buffer.move_up(false);
        assert_eq!(buffer.cursor(), Position::new(1, 3));
        buffer.move_up(false);
        assert_eq!(buffer.cursor(), Position::new(0, 2));

        let mut tabs = TextBuffer::from_text("\ta\n12345");
        tabs.set_cursor(Position::new(0, 1), false);
        assert_eq!(tabs.visual_col(0, 1, 4), 4);
        tabs.move_down(false);
        assert_eq!(tabs.cursor(), Position::new(1, 4));
        tabs.move_up(false);
        assert_eq!(tabs.cursor(), Position::new(0, 1));
    }

    #[test]
    fn word_movement_crosses_lines_and_punctuation() {
        let mut buffer = TextBuffer::from_text("foo_bar baz\nqux");
        buffer.move_word_right(false);
        assert_eq!(buffer.cursor(), Position::new(0, 7));
        buffer.move_word_right(false);
        assert_eq!(buffer.cursor(), Position::new(0, 11));
        buffer.move_word_right(false);
        assert_eq!(buffer.cursor(), Position::new(1, 3));
        buffer.move_word_left(false);
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        buffer.move_word_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 8));
        buffer.move_word_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 0));
        buffer.move_word_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 0));
    }

    #[test]
    fn shift_selection_extends_from_anchor_and_collapses() {
        let mut buffer = TextBuffer::from_text("hello");
        buffer.move_right(true);
        buffer.move_right(true);
        assert_eq!(buffer.selected_text().as_deref(), Some("he"));
        assert_eq!(buffer.selection().unwrap().start, Position::new(0, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(0, 2));
        buffer.move_left(false);
        assert_eq!(buffer.cursor(), Position::new(0, 0));
        assert!(!buffer.has_selection());
        buffer.move_document_end(true);
        assert_eq!(buffer.selected_text().as_deref(), Some("hello"));
    }

    #[test]
    fn empty_line_and_newline_metadata_stay_valid() {
        let buffer = TextBuffer::from_text("a\n");
        assert_eq!(buffer.len_lines(), 2);
        assert_eq!(buffer.line_len(0), 1);
        assert_eq!(buffer.line_len(1), 0);
        assert_eq!(buffer.line_text(0), "a");
        assert_eq!(buffer.line_text(1), "");
        let end = buffer.char_to_position(buffer.len_chars());
        assert_eq!(end, Position::new(1, 0));
    }

    #[test]
    fn indent_outdent_and_word_delete_are_single_undo_steps() {
        let mut buffer = TextBuffer::from_text("alpha\nbeta\ngamma");
        buffer.set_cursor(Position::new(0, 2), false);
        buffer.set_cursor(Position::new(1, 3), true);
        buffer.indent_lines(0, 1, "    ");
        assert_eq!(buffer.text(), "    alpha\n    beta\ngamma");
        assert!(buffer.has_selection());
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "alpha\nbeta\ngamma");
        assert_eq!(buffer.selection().unwrap().end, Position::new(1, 3));

        buffer.indent_lines(0, 2, "  ");
        assert_eq!(buffer.text(), "  alpha\n  beta\n  gamma");
        buffer.outdent_lines(0, 2, 4);
        assert_eq!(buffer.text(), "alpha\nbeta\ngamma");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "  alpha\n  beta\n  gamma");

        let mut words = TextBuffer::from_text("foo_bar baz");
        words.set_cursor(Position::new(0, 11), false);
        words.delete_word_left();
        assert_eq!(words.text(), "foo_bar ");
        assert!(!words.has_selection());
        assert!(words.undo());
        assert_eq!(words.text(), "foo_bar baz");

        words.set_cursor(Position::new(0, 0), false);
        words.delete_word_right();
        assert_eq!(words.text(), " baz");
        assert!(words.undo());
        assert_eq!(words.text(), "foo_bar baz");
    }

    #[test]
    fn select_word_line_and_atomic_replace_spans() {
        let mut buffer = TextBuffer::from_text(
            "alpha beta_gamma
第二行 foo
",
        );
        buffer.select_word_at(Position::new(0, 8));
        assert_eq!(buffer.selected_text().as_deref(), Some("beta_gamma"));
        buffer.select_word_at(Position::new(1, 1));
        assert_eq!(buffer.selected_text().as_deref(), Some("第二行"));
        buffer.select_line_at(Position::new(1, 3));
        assert_eq!(buffer.selected_text().as_deref(), Some("第二行 foo"));

        // Multiple non-overlapping spans become a single undo step.
        let mut buffer = TextBuffer::from_text(
            "one foo two foo
foo end
",
        );
        assert!(buffer.replace_spans(&[
            (Position::new(0, 4), Position::new(0, 7), "X".to_owned()),
            (Position::new(0, 12), Position::new(0, 15), "YZ".to_owned()),
            (Position::new(1, 0), Position::new(1, 3), String::new()),
        ]));
        assert_eq!(
            buffer.text(),
            "one X two YZ
 end
"
        );
        assert!(buffer.undo());
        assert_eq!(
            buffer.text(),
            "one foo two foo
foo end
"
        );
        assert!(!buffer.can_undo());
        assert!(buffer.redo());
        assert_eq!(
            buffer.text(),
            "one X two YZ
 end
"
        );
    }

    #[test]
    fn replace_text_clean_preserves_tab_width_clamps_cursor_and_clears_history() {
        let mut buffer = TextBuffer::from_text("alpha\n\tbeta");
        buffer.set_tab_width(2);
        buffer.move_document_end(false);
        buffer.insert_text("!");
        assert!(buffer.can_undo());
        buffer.set_cursor(Position::new(0, 0), false);
        buffer.move_document_end(true);
        assert!(buffer.has_selection());

        let revision_before = buffer.revision();
        let state_before = buffer.state_id();
        buffer.replace_text_clean("one\n\ttwo");
        assert_eq!(buffer.text(), "one\n\ttwo");
        assert_eq!(buffer.tab_width(), 2);
        assert_eq!(buffer.cursor(), Position::new(1, 4));
        assert!(!buffer.has_selection());
        assert!(!buffer.can_undo());
        assert!(!buffer.can_redo());
        assert_ne!(buffer.state_id(), state_before);
        assert_ne!(buffer.state_id(), 0);
        assert!(
            buffer.revision() > revision_before,
            "clean reloads must advance the monotonic revision"
        );
        let clean_state = buffer.state_id();
        buffer.replace_text_clean("three");
        assert_ne!(buffer.state_id(), clean_state);
        buffer.insert_text("!");
        assert_ne!(buffer.state_id(), clean_state);
    }

    #[test]
    fn replace_spans_supports_zero_length_insertions_and_single_step_undo() {
        let mut buffer = TextBuffer::from_text("let value = 1;\n");
        assert!(buffer.replace_spans(&[(
            Position::new(0, 0),
            Position::new(0, 0),
            "// note\n".to_owned(),
        )]));
        assert_eq!(buffer.text(), "// note\nlet value = 1;\n");
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "let value = 1;\n");

        // Mixed replacements + insertion across lines form one undo entry.
        assert!(buffer.replace_spans(&[
            (
                Position::new(0, 4),
                Position::new(0, 9),
                "result".to_owned(),
            ),
            (
                Position::new(0, 13),
                Position::new(0, 13),
                " + 2".to_owned(),
            ),
        ]));
        assert_eq!(buffer.text(), "let result = 1 + 2;\n");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "let value = 1;\n");
    }
    #[test]
    fn undo_stack_is_bounded_but_keeps_recent_history() {
        let mut buffer = TextBuffer::from_text("");
        for index in 0..(MAX_UNDO_ENTRIES + 50) {
            buffer.break_undo_coalescing();
            buffer.insert_text("x");
            let _ = index;
        }
        assert_eq!(buffer.undo_stack.len(), MAX_UNDO_ENTRIES);
        let mut undone = 0usize;
        while buffer.undo() {
            undone += 1;
        }
        assert_eq!(undone, MAX_UNDO_ENTRIES);
    }

    #[test]
    fn control_characters_measure_as_spaces_for_cursor_alignment() {
        assert_eq!(grapheme_cell_width("", 0, 4), 1);
        assert_eq!(grapheme_cell_width("a", 0, 4), 1);
        let buffer = TextBuffer::from_text(
            "ab
",
        );
        assert_eq!(buffer.visual_col(0, 3, 4), 3);
        assert_eq!(buffer.char_col_for_visual_col(0, 2, 4), 2);
    }

    #[test]
    fn replace_spans_rejects_invalid_ranges_without_partial_edits() {
        let mut buffer = TextBuffer::from_text("alpha\nbeta\n");
        let before = buffer.text();

        // Out-of-bounds line / column.
        assert!(!buffer.replace_spans(&[(
            Position::new(0, 0),
            Position::new(3, 0),
            "X".to_owned(),
        )]));
        assert!(!buffer.replace_spans(&[(
            Position::new(0, 0),
            Position::new(0, 6),
            "X".to_owned(),
        )]));
        // Reversed range.
        assert!(!buffer.replace_spans(&[(
            Position::new(0, 4),
            Position::new(0, 2),
            "X".to_owned(),
        )]));
        // Unsorted / overlapping ranges, including a valid span mixed with an
        // invalid one, must leave the buffer untouched.
        assert!(!buffer.replace_spans(&[
            (Position::new(0, 2), Position::new(0, 4), "X".to_owned()),
            (Position::new(0, 0), Position::new(0, 1), "Y".to_owned()),
        ]));
        assert!(!buffer.replace_spans(&[
            (Position::new(0, 0), Position::new(0, 3), "X".to_owned()),
            (Position::new(0, 2), Position::new(0, 4), "Y".to_owned()),
        ]));
        assert!(!buffer.replace_spans(&[
            (Position::new(0, 0), Position::new(0, 1), "X".to_owned()),
            (Position::new(1, 5), Position::new(1, 4), "Y".to_owned()),
        ]));
        assert_eq!(buffer.text(), before);
        assert!(!buffer.can_undo());

        // Empty replacement list and empty zero-length ranges are no-ops.
        assert!(!buffer.replace_spans(&[]));
        assert!(!buffer.replace_spans(&[(
            Position::new(0, 2),
            Position::new(0, 2),
            String::new(),
        )]));
        assert_eq!(buffer.text(), before);
        assert!(!buffer.can_undo());

        // Insertion at the very end (including the trailing empty line).
        assert!(buffer.replace_spans(&[(
            Position::new(2, 0),
            Position::new(2, 0),
            "omega".to_owned(),
        )]));
        assert_eq!(buffer.text(), "alpha\nbeta\nomega");
        assert_eq!(buffer.cursor(), Position::new(2, 5));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), before);

        // Touching spans are accepted as a single atomic step.
        assert!(buffer.replace_spans(&[
            (Position::new(0, 0), Position::new(0, 1), "A".to_owned()),
            (Position::new(0, 1), Position::new(0, 2), "B".to_owned()),
        ]));
        assert_eq!(buffer.text(), "ABpha\nbeta\n");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), before);
    }

    #[test]
    fn insert_and_replace_spans_normalize_crlf_to_lf() {
        let mut buffer = TextBuffer::from_text("one\ntwo");
        buffer.set_cursor(Position::new(1, 3), false);
        buffer.insert_text("\r\nthree\rfour");
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour");
        assert_eq!(buffer.cursor(), Position::new(3, 4));
        assert!(!buffer.text().contains('\r'));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo");

        assert!(buffer.replace_spans(&[
            (
                Position::new(0, 0),
                Position::new(0, 3),
                "ONE\r\nTWO".to_owned(),
            ),
            (
                Position::new(1, 0),
                Position::new(1, 3),
                "three\r\n".to_owned(),
            ),
        ]));
        assert_eq!(buffer.text(), "ONE\nTWO\nthree\n");
        assert!(!buffer.text().contains('\r'));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo");
    }

    #[test]
    fn char_col_for_visual_col_handles_zero_width_combining_and_cjk() {
        let buffer = TextBuffer::from_text("\u{200b}ab");
        assert_eq!(buffer.visual_col(0, 0, 4), 0);
        assert_eq!(buffer.visual_col(0, 1, 4), 0);
        assert_eq!(buffer.char_col_for_visual_col(0, 0, 4), 0);
        assert_eq!(buffer.char_col_for_visual_col(0, 1, 4), 2);
        assert_eq!(buffer.char_col_for_visual_col(0, 2, 4), 3);

        let mut combining = TextBuffer::from_text("e\u{301}x\nabcd");
        assert_eq!(combining.visual_col(0, 2, 4), 1);
        assert_eq!(combining.char_col_for_visual_col(0, 0, 4), 0);
        assert_eq!(combining.char_col_for_visual_col(0, 1, 4), 2);
        combining.set_cursor(Position::new(0, 2), false);
        combining.move_down(false);
        assert_eq!(combining.cursor(), Position::new(1, 1));
        combining.move_up(false);
        assert_eq!(combining.cursor(), Position::new(0, 2));

        let cjk = TextBuffer::from_text("中a");
        assert_eq!(cjk.char_col_for_visual_col(0, 0, 4), 0);
        assert_eq!(cjk.char_col_for_visual_col(0, 1, 4), 0);
        assert_eq!(cjk.char_col_for_visual_col(0, 2, 4), 1);
        assert_eq!(cjk.char_col_for_visual_col(0, 3, 4), 2);
        assert_eq!(cjk.char_col_for_visual_col(0, 99, 4), 2);
    }

    #[test]
    fn undo_byte_budget_evicts_old_entries_and_keeps_recent_history() {
        let mut buffer = TextBuffer::new();
        let mut texts = Vec::new();
        for ch in ["b", "c", "d", "e"] {
            buffer.break_undo_coalescing();
            let replacement = ch.repeat(MAX_UNDO_BYTES / 4);
            assert!(buffer.replace_spans(&[(
                Position::new(0, 0),
                Position::new(0, buffer.line_len(0)),
                replacement.clone(),
            )]));
            texts.push(replacement);
        }
        assert!(buffer.undo_stack.len() < texts.len());
        let total: usize = buffer.undo_stack.iter().map(undo_entry_bytes).sum();
        assert!(total <= MAX_UNDO_BYTES, "undo bytes {total} exceed budget");
        assert_eq!(buffer.text(), texts[3]);
        assert!(buffer.undo());
        assert_eq!(buffer.text(), texts[2]);
        assert!(buffer.redo());
        assert_eq!(buffer.text(), texts[3]);
    }

    #[test]
    fn oversized_single_undo_entry_is_dropped_to_respect_budget() {
        let mut buffer = TextBuffer::new();
        let big = "x".repeat(MAX_UNDO_BYTES + 1);
        buffer.insert_text(&big);
        assert_eq!(buffer.text().len(), MAX_UNDO_BYTES + 1);
        assert!(!buffer.can_undo());
        assert!(buffer.undo_stack.is_empty());
    }

    #[test]
    fn coalesced_remote_sync_uses_single_undo_entry() {
        let mut buffer = TextBuffer::from_text("base");
        buffer.set_cursor(Position::new(0, 2), false);
        let saved = buffer.state_id();
        assert!(buffer.replace_text_coalesced("one"));
        assert!(buffer.replace_text_coalesced("two\nlines"));
        assert_eq!(buffer.text(), "two\nlines");
        assert_eq!(buffer.cursor(), Position::new(0, 2));
        assert_eq!(buffer.undo_stack.len(), 1);
        assert_eq!(buffer.undo_stack[0].kind, UndoKind::Sync);
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "base");
        assert_eq!(buffer.state_id(), saved);
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "two\nlines");
        assert!(!buffer.replace_text_coalesced("two\nlines"));
        assert_eq!(buffer.undo_stack.len(), 1);
    }

    #[test]
    fn sync_merge_stops_at_break_boundary_and_reopens_after_new_sync() {
        let mut buffer = TextBuffer::from_text("base");
        assert!(buffer.replace_text_coalesced("one"));
        assert!(buffer.replace_text_coalesced("two"));
        assert_eq!(buffer.undo_stack.len(), 1);
        buffer.break_undo_coalescing();
        assert!(buffer.replace_text_coalesced("three"));
        assert_eq!(buffer.undo_stack.len(), 2);
        assert!(buffer.replace_text_coalesced("four"));
        assert_eq!(buffer.undo_stack.len(), 2);
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "two");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "base");
    }

    #[test]
    fn from_text_and_replace_text_clean_normalize_crlf() {
        let buffer = TextBuffer::from_text("a\r\nb\rc");
        assert_eq!(buffer.text(), "a\nb\nc");
        assert!(!buffer.text().contains('\r'));

        let mut buffer = TextBuffer::new();
        buffer.replace_text_clean("x\r\ny\r\n");
        assert_eq!(buffer.text(), "x\ny\n");
        assert!(!buffer.text().contains('\r'));
    }

    #[test]
    fn oversized_edit_preserves_existing_history_clears_redo_and_advances_state() {
        let mut buffer = TextBuffer::from_text("base");
        buffer.insert_text("a");
        buffer.break_undo_coalescing();
        buffer.insert_text("b");
        assert!(buffer.undo());
        assert!(buffer.can_redo());
        let entries_before = buffer.undo_stack.len();
        let state_before = buffer.state_id();
        let revision_before = buffer.revision();

        let big = "x".repeat(MAX_UNDO_BYTES + 1);
        buffer.insert_text(&big);

        assert_eq!(buffer.undo_stack.len(), entries_before);
        assert!(buffer.can_undo());
        assert!(!buffer.can_redo());
        assert_ne!(buffer.state_id(), state_before);
        assert!(buffer.revision() > revision_before);
        assert_eq!(buffer.text().len(), big.len() + "base".len() + 1);
    }

    #[test]
    fn replace_text_coalesced_does_not_merge_past_budget() {
        let base = "a".repeat(MAX_UNDO_BYTES / 2 + MAX_UNDO_BYTES / 10);
        let first = "b".repeat(MAX_UNDO_BYTES / 2 - MAX_UNDO_BYTES / 10);
        let second = "c".repeat(MAX_UNDO_BYTES / 2);
        let mut buffer = TextBuffer::from_text(&base);
        assert!(buffer.replace_text_coalesced(&first));
        assert!(buffer.replace_text_coalesced(&second));
        let total: usize = buffer.undo_stack.iter().map(undo_entry_bytes).sum();
        assert!(total <= MAX_UNDO_BYTES, "undo bytes {total} exceed budget");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), first);
    }

    #[test]
    fn toggle_block_comment_remaps_cursor_anchor_and_undoes() {
        let mut buffer = TextBuffer::from_text("x");
        buffer.set_cursor(Position::new(0, 1), false);
        assert!(buffer.toggle_block_comment("/*", "*/"));
        assert_eq!(buffer.text(), "/*x*/");
        assert_eq!(buffer.cursor(), Position::new(0, 3));
        assert!(buffer.toggle_block_comment("/*", "*/"));
        assert_eq!(buffer.text(), "x");
        assert_eq!(buffer.cursor(), Position::new(0, 1));

        let mut buffer = TextBuffer::from_text("first\nsecond\nlast");
        buffer.set_cursor(Position::new(0, 2), false);
        buffer.set_cursor(Position::new(1, 4), true);
        assert_eq!(buffer.selection().unwrap().start, Position::new(0, 2));
        assert_eq!(buffer.selection().unwrap().end, Position::new(1, 4));
        assert!(buffer.toggle_block_comment("/*", "*/"));
        assert_eq!(buffer.text(), "/*first\nsecond*/\nlast");
        assert_eq!(buffer.cursor(), Position::new(1, 4));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 4)));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "first\nsecond\nlast");
        assert_eq!(buffer.cursor(), Position::new(1, 4));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 2)));
        assert!(buffer.redo());
        assert_eq!(buffer.cursor(), Position::new(1, 4));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 4)));
        assert!(buffer.toggle_block_comment("/*", "*/"));
        assert_eq!(buffer.text(), "first\nsecond\nlast");
        assert_eq!(buffer.cursor(), Position::new(1, 4));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 2)));

        let mut buffer = TextBuffer::from_text("αβ\nγ\nδ");
        buffer.set_cursor(Position::new(0, 1), false);
        buffer.set_cursor(Position::new(2, 1), true);
        assert!(buffer.toggle_block_comment("⟪", "⟫"));
        assert_eq!(buffer.text(), "⟪αβ\nγ\nδ⟫");
        assert_eq!(buffer.cursor(), Position::new(2, 1));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 2)));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "αβ\nγ\nδ");
        assert_eq!(buffer.cursor(), Position::new(2, 1));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 1)));
        assert!(buffer.toggle_block_comment("⟪", "⟫"));
        assert_eq!(buffer.text(), "⟪αβ\nγ\nδ⟫");
        assert_eq!(buffer.cursor(), Position::new(2, 1));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 2)));
        assert!(buffer.toggle_block_comment("⟪", "⟫"));
        assert_eq!(buffer.text(), "αβ\nγ\nδ");
        assert_eq!(buffer.cursor(), Position::new(2, 1));
        assert_eq!(buffer.anchor(), Some(Position::new(0, 1)));
    }

    #[test]
    fn line_operations_map_selection_boundary_and_undo() {
        for (original, operation, expected_text, expected_start, expected_end, expected_cursor) in [
            (
                "one\ntwo\nthree\nfour",
                "up",
                "two\none\nthree\nfour",
                Position::new(0, 0),
                Position::new(1, 0),
                Position::new(1, 0),
            ),
            (
                "one\ntwo\nthree\nfour",
                "down",
                "one\nthree\ntwo\nfour",
                Position::new(2, 0),
                Position::new(3, 0),
                Position::new(3, 0),
            ),
            (
                "one\ntwo\nthree\nfour",
                "duplicate",
                "one\ntwo\ntwo\nthree\nfour",
                Position::new(2, 0),
                Position::new(3, 0),
                Position::new(3, 0),
            ),
        ] {
            let mut buffer = TextBuffer::from_text(original);
            buffer.set_cursor(Position::new(1, 0), false);
            buffer.set_cursor(Position::new(2, 0), true);
            let changed = match operation {
                "up" => buffer.move_lines_up(),
                "down" => buffer.move_lines_down(),
                _ => buffer.duplicate_lines_down(),
            };
            assert!(changed);
            assert_eq!(buffer.text(), expected_text);
            let selection = buffer.selection().unwrap();
            assert_eq!(selection.start, expected_start);
            assert_eq!(selection.end, expected_end);
            assert_eq!(buffer.cursor(), expected_cursor);
            assert!(buffer.undo());
            assert_eq!(buffer.text(), original);
            let selection = buffer.selection().unwrap();
            assert_eq!(selection.start, Position::new(1, 0));
            assert_eq!(selection.end, Position::new(2, 0));
            assert_eq!(buffer.cursor(), Position::new(2, 0));
            assert_eq!(buffer.anchor(), Some(Position::new(1, 0)));
        }

        // Reverse selection: the boundary endpoint is the anchor.
        let mut buffer = TextBuffer::from_text("one\ntwo\nthree\nfour");
        buffer.set_cursor(Position::new(2, 0), false);
        buffer.set_cursor(Position::new(1, 0), true);
        assert!(buffer.move_lines_down());
        assert_eq!(buffer.text(), "one\nthree\ntwo\nfour");
        assert_eq!(buffer.selection().unwrap().start, Position::new(2, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(3, 0));
        assert_eq!(buffer.cursor(), Position::new(2, 0));
        assert_eq!(buffer.anchor(), Some(Position::new(3, 0)));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour");
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        assert_eq!(buffer.anchor(), Some(Position::new(2, 0)));

        // Multi-line selection with trailing newline.
        let mut buffer = TextBuffer::from_text("one\ntwo\nthree\nfour\n");
        buffer.set_cursor(Position::new(1, 0), false);
        buffer.set_cursor(Position::new(3, 0), true);
        assert!(buffer.move_lines_down());
        assert_eq!(buffer.text(), "one\nfour\ntwo\nthree\n");
        assert_eq!(buffer.selection().unwrap().start, Position::new(2, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(4, 0));
        assert_eq!(buffer.cursor(), Position::new(4, 0));
        assert_eq!(buffer.anchor(), Some(Position::new(2, 0)));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour\n");
        assert_eq!(buffer.selection().unwrap().start, Position::new(1, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(3, 0));
        assert_eq!(buffer.cursor(), Position::new(3, 0));
        assert_eq!(buffer.anchor(), Some(Position::new(1, 0)));

        buffer.set_cursor(Position::new(3, 0), false);
        buffer.set_cursor(Position::new(1, 0), true);
        assert!(buffer.move_lines_up());
        assert_eq!(buffer.text(), "two\nthree\none\nfour\n");
        assert_eq!(buffer.selection().unwrap().start, Position::new(0, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(2, 0));
        assert_eq!(buffer.cursor(), Position::new(0, 0));
        assert_eq!(buffer.anchor(), Some(Position::new(2, 0)));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour\n");
        assert_eq!(buffer.selection().unwrap().start, Position::new(1, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(3, 0));
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        assert_eq!(buffer.anchor(), Some(Position::new(3, 0)));
    }

    #[test]
    fn structural_move_with_unchanged_text_still_updates_cursor_and_undo() {
        let mut buffer = TextBuffer::from_text("a\na\nb\n");
        buffer.set_cursor(Position::new(0, 0), false);
        assert!(buffer.move_lines_down());
        assert_eq!(buffer.text(), "a\na\nb\n");
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        assert!(buffer.can_undo());
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "a\na\nb\n");
        assert_eq!(buffer.cursor(), Position::new(0, 0));
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "a\na\nb\n");
        assert_eq!(buffer.cursor(), Position::new(1, 0));

        buffer.set_cursor(Position::new(1, 0), false);
        assert!(buffer.move_lines_up());
        assert_eq!(buffer.text(), "a\na\nb\n");
        assert_eq!(buffer.cursor(), Position::new(0, 0));

        // True no-op with unchanged text and cursor must not pollute undo.
        let mut buffer = TextBuffer::from_text("abc");
        assert!(!buffer.apply_structural_replacement(0, 3, "abc", Position::new(0, 0), None));
        assert!(!buffer.can_undo());
    }

    #[test]
    fn toggle_line_comment_adds_removes_and_undoes() {
        let mut buffer = TextBuffer::from_text("fn main() {\n    let x = 1;\n}\n");
        buffer.set_cursor(Position::new(1, 8), false);
        assert!(buffer.toggle_line_comment("//"));
        assert_eq!(buffer.text(), "fn main() {\n    // let x = 1;\n}\n");
        assert!(buffer.toggle_line_comment("//"));
        assert_eq!(buffer.text(), "fn main() {\n    let x = 1;\n}\n");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "fn main() {\n    // let x = 1;\n}\n");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "fn main() {\n    let x = 1;\n}\n");
        assert!(!buffer.toggle_line_comment("   "));
        assert!(buffer.can_redo());
    }

    #[test]
    fn toggle_line_comment_mixed_multiline_leaves_blank_lines() {
        let mut buffer = TextBuffer::from_text("a\n\n  // b\nc\n");
        buffer.set_cursor(Position::new(0, 0), false);
        buffer.set_cursor(Position::new(3, 1), true);
        assert!(buffer.toggle_line_comment("//"));
        assert_eq!(buffer.text(), "// a\n\n  // b\n// c\n");
        assert!(buffer.toggle_line_comment("//"));
        assert_eq!(buffer.text(), "a\n\n  b\nc\n");
    }

    #[test]
    fn move_lines_up_and_down_preserve_selection_and_undo() {
        let mut buffer = TextBuffer::from_text("one\ntwo\nthree\nfour\n");
        buffer.set_cursor(Position::new(2, 1), false);
        assert!(buffer.move_lines_up());
        assert_eq!(buffer.text(), "one\nthree\ntwo\nfour\n");
        assert_eq!(buffer.cursor(), Position::new(1, 1));
        assert!(buffer.move_lines_down());
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour\n");
        assert_eq!(buffer.cursor(), Position::new(2, 1));
        assert!(buffer.move_lines_down());
        assert_eq!(buffer.text(), "one\ntwo\nfour\nthree\n");
        assert!(!buffer.move_lines_down());
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour\n");
        assert_eq!(buffer.cursor(), Position::new(2, 1));

        buffer.set_cursor(Position::new(0, 0), false);
        assert!(!buffer.move_lines_up());
        buffer.set_cursor(Position::new(1, 0), false);
        buffer.set_cursor(Position::new(2, 3), true);
        assert!(buffer.move_lines_up());
        assert_eq!(buffer.text(), "two\nthree\none\nfour\n");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "one\ntwo\nthree\nfour\n");
        assert_eq!(buffer.selection().unwrap().start, Position::new(1, 0));
        assert_eq!(buffer.selection().unwrap().end, Position::new(2, 3));
    }

    #[test]
    fn duplicate_and_delete_lines_are_single_undo_steps() {
        let mut buffer = TextBuffer::from_text("alpha\nbeta\ngamma");
        buffer.set_cursor(Position::new(0, 2), false);
        assert!(buffer.duplicate_lines_down());
        assert_eq!(buffer.text(), "alpha\nalpha\nbeta\ngamma");
        assert_eq!(buffer.cursor(), Position::new(1, 2));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "alpha\nbeta\ngamma");

        buffer.set_cursor(Position::new(0, 0), false);
        buffer.set_cursor(Position::new(1, 2), true);
        assert!(buffer.duplicate_lines_down());
        assert_eq!(buffer.text(), "alpha\nbeta\nalpha\nbeta\ngamma");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "alpha\nbeta\ngamma");

        buffer.set_cursor(Position::new(1, 1), false);
        assert!(buffer.delete_lines());
        assert_eq!(buffer.text(), "alpha\ngamma");
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "alpha\nbeta\ngamma");
        assert_eq!(buffer.cursor(), Position::new(1, 1));

        buffer.set_cursor(Position::new(2, 1), false);
        assert!(buffer.delete_lines());
        assert_eq!(buffer.text(), "alpha\nbeta");
        assert_eq!(buffer.cursor(), Position::new(1, 4));
        assert!(buffer.delete_lines());
        assert_eq!(buffer.text(), "alpha");
        assert!(buffer.delete_lines());
        assert_eq!(buffer.text(), "");
        assert!(!buffer.delete_lines());
    }

    #[test]
    fn toggle_block_comment_wraps_and_unwraps_selection() {
        let mut buffer = TextBuffer::from_text("first\nsecond\n");
        buffer.set_cursor(Position::new(0, 0), false);
        buffer.set_cursor(Position::new(1, 6), true);
        assert!(buffer.toggle_block_comment("/*", "*/"));
        assert_eq!(buffer.text(), "/*first\nsecond*/\n");
        assert!(buffer.toggle_block_comment("/*", "*/"));
        assert_eq!(buffer.text(), "first\nsecond\n");
        assert!(!buffer.toggle_block_comment("", "*/"));
    }

    #[test]
    fn move_lines_handles_no_trailing_newline_and_crlf_normalization() {
        let mut buffer = TextBuffer::from_text("a\r\nb\r\nc");
        buffer.set_cursor(Position::new(1, 0), false);
        assert!(buffer.move_lines_down());
        assert_eq!(buffer.text(), "a\nc\nb");
        assert!(buffer.move_lines_up());
        assert_eq!(buffer.text(), "a\nb\nc");
        buffer.set_cursor(Position::new(2, 1), false);
        assert!(buffer.duplicate_lines_down());
        assert_eq!(buffer.text(), "a\nb\nc\nc");
        assert_eq!(buffer.cursor(), Position::new(3, 1));
    }

    #[test]
    fn merge_into_top_respects_budget_without_dropping_new_edit() {
        let mut buffer = TextBuffer::from_text("");
        buffer.insert_text("a");
        let huge = "x".repeat(MAX_UNDO_BYTES - 1);
        buffer.undo_stack[0].edits.push(TextEdit {
            start: 0,
            removed: huge,
            inserted: String::new(),
        });
        buffer.insert_text("b");
        assert_eq!(buffer.undo_stack.len(), 1);
        assert!(buffer.can_undo());
        let total: usize = buffer.undo_stack.iter().map(undo_entry_bytes).sum();
        assert!(total <= MAX_UNDO_BYTES, "undo bytes {total} exceed budget");
    }
}
