//! Line-level hunk diff computation and hunk application helpers.

use std::ops::Range;

use similar::{DiffOp, TextDiff};

use crate::error::ReviewError;

/// One contiguous block of changed lines between an old (baseline) text and a
/// new (current disk) text. All indices are zero-based line numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
}

impl Hunk {
    pub fn old_range(&self) -> Range<usize> {
        self.old_start..self.old_start + self.old_len
    }

    pub fn new_range(&self) -> Range<usize> {
        self.new_start..self.new_start + self.new_len
    }

    pub fn is_insertion(&self) -> bool {
        self.old_len == 0 && self.new_len > 0
    }

    pub fn is_deletion(&self) -> bool {
        self.old_len > 0 && self.new_len == 0
    }

    pub fn is_modification(&self) -> bool {
        self.old_len > 0 && self.new_len > 0
    }

    /// Unified-style header with one-based starts, e.g. `@@ -12,3 +12,4 @@`.
    pub fn header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start + 1,
            self.old_len,
            self.new_start + 1,
            self.new_len
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineText {
    pub lines: Vec<String>,
}

/// Split normalized LF text into line segments. A trailing newline produces a
/// final empty segment, so `"a"` becomes `["a"]` and `"a\n"` becomes
/// `["a", ""]`; joining with `\n` round-trips both forms exactly.
pub(crate) fn parse_lines(text: &str) -> LineText {
    LineText {
        lines: text.split('\n').map(str::to_owned).collect(),
    }
}

pub(crate) fn render_lines(lines: &[String]) -> String {
    lines.join("\n")
}

/// Compute zero-context line hunks between `old` (baseline) and `new` (disk).
pub fn diff_hunks(old: &str, new: &str) -> Vec<Hunk> {
    let old_doc = parse_lines(old);
    let new_doc = parse_lines(new);
    if old_doc.lines == new_doc.lines {
        return Vec::new();
    }
    let old_refs: Vec<&str> = old_doc.lines.iter().map(String::as_str).collect();
    let new_refs: Vec<&str> = new_doc.lines.iter().map(String::as_str).collect();
    let diff = TextDiff::from_slices(&old_refs, &new_refs);

    let mut hunks = Vec::new();
    let mut pending: Option<(usize, usize, usize, usize)> = None;

    for op in diff.ops() {
        match op {
            DiffOp::Equal { .. } => {
                if let Some((old_start, old_end, new_start, new_end)) = pending.take() {
                    hunks.push(build_hunk(
                        &old_doc.lines,
                        &new_doc.lines,
                        old_start,
                        old_end,
                        new_start,
                        new_end,
                    ));
                }
            }
            DiffOp::Delete { .. } | DiffOp::Insert { .. } | DiffOp::Replace { .. } => {
                let old_range = op.old_range();
                let new_range = op.new_range();
                pending = match pending {
                    Some((old_start, _old_end, new_start, _new_end)) => {
                        Some((old_start, old_range.end, new_start, new_range.end))
                    }
                    None => Some((
                        old_range.start,
                        old_range.end,
                        new_range.start,
                        new_range.end,
                    )),
                };
            }
        }
    }
    if let Some((old_start, old_end, new_start, new_end)) = pending.take() {
        hunks.push(build_hunk(
            &old_doc.lines,
            &new_doc.lines,
            old_start,
            old_end,
            new_start,
            new_end,
        ));
    }
    hunks
}

fn build_hunk(
    old_lines: &[String],
    new_lines: &[String],
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
) -> Hunk {
    Hunk {
        old_start,
        old_len: old_end.saturating_sub(old_start),
        new_start,
        new_len: new_end.saturating_sub(new_start),
        old_lines: old_lines.get(old_start..old_end).unwrap_or(&[]).to_vec(),
        new_lines: new_lines.get(new_start..new_end).unwrap_or(&[]).to_vec(),
    }
}

/// Update a baseline text by accepting `hunk` (replacing its old line range
/// with the hunk's new lines). Disk content is not touched.
pub(crate) fn accept_hunk_in_baseline(baseline: &str, hunk: &Hunk) -> Result<String, ReviewError> {
    let mut doc = parse_lines(baseline);
    let start = hunk.old_start;
    let end = start + hunk.old_len;
    if end > doc.lines.len() {
        return Err(ReviewError::HunkOutOfRange {
            index: 0,
            count: doc.lines.len(),
        });
    }
    doc.lines.splice(start..end, hunk.new_lines.iter().cloned());
    Ok(render_lines(&doc.lines))
}

/// Revert one hunk in disk text by replacing its new line range with the
/// hunk's old (baseline) lines. The baseline is not touched.
pub(crate) fn reject_hunk_in_disk(disk: &str, hunk: &Hunk) -> Result<String, ReviewError> {
    let mut doc = parse_lines(disk);
    let start = hunk.new_start;
    let end = start + hunk.new_len;
    if end > doc.lines.len() {
        return Err(ReviewError::HunkOutOfRange {
            index: 0,
            count: doc.lines.len(),
        });
    }
    doc.lines.splice(start..end, hunk.old_lines.iter().cloned());
    Ok(render_lines(&doc.lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_insertions_deletions_modifications_and_multiple_hunks() {
        let old = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
        let new = "alpha\nBETA\ngamma\ndelta added\nnew line\nepsilon\nomega\n";
        let hunks = diff_hunks(old, new);
        assert_eq!(hunks.len(), 3);
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].old_len, 1);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].new_len, 1);
        assert_eq!(hunks[0].old_lines, vec!["beta"]);
        assert_eq!(hunks[0].new_lines, vec!["BETA"]);
        assert_eq!(hunks[1].old_start, 3);
        assert_eq!(hunks[1].old_len, 1);
        assert_eq!(hunks[1].new_start, 3);
        assert_eq!(hunks[1].new_len, 2);
        assert_eq!(hunks[1].old_lines, vec!["delta"]);
        assert_eq!(hunks[1].new_lines, vec!["delta added", "new line"]);
        assert!(hunks[2].is_insertion());
        assert_eq!(hunks[2].new_start, 6);
        assert_eq!(hunks[2].new_lines, vec!["omega"]);
    }

    #[test]
    fn detects_pure_deletion_and_empty_to_content() {
        let old = "one\ntwo\nthree\n";
        let new = "one\nthree\n";
        let hunks = diff_hunks(old, new);
        assert_eq!(hunks.len(), 1);
        assert!(hunks[0].is_deletion());
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].old_lines, vec!["two"]);
        assert!(hunks[0].new_lines.is_empty());

        let from_empty = diff_hunks("", "a\nb\n");
        assert_eq!(from_empty.len(), 1);
        assert!(from_empty[0].is_insertion());
        assert_eq!(from_empty[0].new_lines, vec!["a", "b"]);
        assert!(diff_hunks("same\n", "same\n").is_empty());
        assert!(diff_hunks("", "").is_empty());
    }

    #[test]
    fn line_parse_and_render_roundtrip_trailing_newlines() {
        for text in ["", "\n", "\n\n", "a", "a\n", "a\n\n", "a\nb"] {
            let doc = parse_lines(text);
            assert_eq!(render_lines(&doc.lines), text);
        }
    }

    #[test]
    fn trailing_newline_only_changes_produce_applicable_hunks() {
        let add = diff_hunks("a", "a\n");
        assert_eq!(add.len(), 1);
        assert_eq!(add[0].old_start, 1);
        assert_eq!(add[0].old_len, 0);
        assert_eq!(add[0].new_start, 1);
        assert_eq!(add[0].new_len, 1);
        assert!(add[0].old_lines.is_empty());
        assert_eq!(add[0].new_lines, vec![String::new()]);
        assert_eq!(accept_hunk_in_baseline("a", &add[0]).unwrap(), "a\n");
        assert_eq!(reject_hunk_in_disk("a\n", &add[0]).unwrap(), "a");

        let remove = diff_hunks("a\n", "a");
        assert_eq!(remove.len(), 1);
        assert_eq!(remove[0].old_start, 1);
        assert_eq!(remove[0].old_len, 1);
        assert_eq!(remove[0].new_start, 1);
        assert_eq!(remove[0].new_len, 0);
        assert_eq!(remove[0].old_lines, vec![String::new()]);
        assert!(remove[0].new_lines.is_empty());
        assert_eq!(accept_hunk_in_baseline("a\n", &remove[0]).unwrap(), "a");
        assert_eq!(reject_hunk_in_disk("a", &remove[0]).unwrap(), "a\n");

        assert!(diff_hunks("a", "a").is_empty());
        assert!(diff_hunks("a\n", "a\n").is_empty());

        let empty_to_newline = diff_hunks("", "\n");
        assert_eq!(empty_to_newline.len(), 1);
        assert_eq!(
            accept_hunk_in_baseline("", &empty_to_newline[0]).unwrap(),
            "\n"
        );
        assert_eq!(reject_hunk_in_disk("\n", &empty_to_newline[0]).unwrap(), "");
    }

    #[test]
    fn accept_updates_only_baseline_and_reject_updates_only_disk() {
        let baseline = "a\nold\nc\n";
        let disk = "a\nnew\nextra\nc\n";
        let hunks = diff_hunks(baseline, disk);
        assert_eq!(hunks.len(), 1);
        let hunk = &hunks[0];

        let accepted = accept_hunk_in_baseline(baseline, hunk).unwrap();
        assert_eq!(accepted, disk);
        assert_eq!(disk, "a\nnew\nextra\nc\n");

        let rejected = reject_hunk_in_disk(disk, hunk).unwrap();
        assert_eq!(rejected, baseline);
    }

    #[test]
    fn hunk_reject_handles_multiple_hunks_and_unicode() {
        let baseline = "第一行\n旧值\n中间\n保留\n尾部\n";
        let disk = "第一行\n新值\n中间\n保留\n新增\n尾部\n";
        let hunks = diff_hunks(baseline, disk);
        assert_eq!(hunks.len(), 2);
        let after_first = reject_hunk_in_disk(disk, &hunks[0]).unwrap();
        assert_eq!(after_first, "第一行\n旧值\n中间\n保留\n新增\n尾部\n");
        let after_second = reject_hunk_in_disk(&after_first, &hunks[1]).unwrap();
        assert_eq!(after_second, baseline);
    }
}
