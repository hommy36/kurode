//! Bounded text search over the terminal's retained scrollback + viewport.

use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::{Cell, Flags};

use crate::types::TerminalSearchMatch;

const MAX_PREVIEW_CHARS: usize = 160;

/// Compact text snapshot of the terminal grid, extracted while the session
/// state lock is held so matching can run outside the lock.
pub(crate) struct ExtractedGrid {
    rows: Vec<ExtractedRow>,
}

struct ExtractedRow {
    line: usize,
    chars: Vec<char>,
    cols: Vec<(u32, u32)>,
}

/// Copy non-blank grid rows into a compact buffer without building per-row
/// temporary strings or duplicate character vectors.
pub(crate) fn extract_grid(grid: &Grid<Cell>) -> ExtractedGrid {
    let columns = grid.columns();
    let top = grid.topmost_line().0;
    let bottom = grid.bottommost_line().0;
    let mut rows = Vec::new();
    for (line_index, line) in (top..=bottom).enumerate() {
        let mut chars = Vec::with_capacity(columns);
        let mut cols = Vec::with_capacity(columns);
        for column in 0..columns {
            let cell = &grid[Point::new(Line(line), Column(column))];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let base = if cell.c == '\0' { ' ' } else { cell.c };
            let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            chars.push(base);
            cols.push((column as u32, (column + width) as u32));
            if let Some(extra) = cell.zerowidth() {
                for ch in extra {
                    chars.push(*ch);
                    cols.push((column as u32, (column + width) as u32));
                }
            }
        }
        while chars.last() == Some(&' ') {
            chars.pop();
            cols.pop();
        }
        if !chars.is_empty() {
            rows.push(ExtractedRow {
                line: line_index,
                chars,
                cols,
            });
        }
    }
    ExtractedGrid { rows }
}

fn char_matches(candidate: char, target: char, case_sensitive: bool) -> bool {
    if case_sensitive {
        candidate == target
    } else {
        candidate.to_lowercase().eq(target.to_lowercase())
    }
}

/// Match `query` against extracted rows without holding any session lock.
pub(crate) fn search_extracted(
    grid: &ExtractedGrid,
    query: &str,
    case_sensitive: bool,
    limit: usize,
) -> Vec<TerminalSearchMatch> {
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let needle: Vec<char> = query.chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    for row in &grid.rows {
        let haystack = &row.chars;
        if haystack.len() < needle.len() {
            continue;
        }
        let mut preview: Option<String> = None;
        let mut index = 0;
        while index + needle.len() <= haystack.len() {
            let matched = haystack[index..index + needle.len()]
                .iter()
                .zip(&needle)
                .all(|(&candidate, &target)| char_matches(candidate, target, case_sensitive));
            if matched {
                let end_char = index + needle.len();
                let (start_col, _) = row.cols.get(index).copied().unwrap_or((0, 1));
                let (_, end_col) = row
                    .cols
                    .get(end_char - 1)
                    .copied()
                    .unwrap_or((start_col, start_col + 1));
                let preview = preview
                    .get_or_insert_with(|| {
                        haystack.iter().take(MAX_PREVIEW_CHARS).collect::<String>()
                    })
                    .clone();
                results.push(TerminalSearchMatch {
                    line: row.line,
                    start_col: start_col as usize,
                    end_col: end_col as usize,
                    preview,
                });
                if results.len() >= limit {
                    return results;
                }
                index += needle.len().max(1);
            } else {
                index += 1;
            }
        }
    }
    results
}

/// Search `grid` row by row from the topmost retained scrollback line.
/// `line` in results is the 0-based index from that topmost row.
#[cfg(test)]
pub(crate) fn search_grid(
    grid: &Grid<Cell>,
    query: &str,
    case_sensitive: bool,
    limit: usize,
) -> Vec<TerminalSearchMatch> {
    let extracted = extract_grid(grid);
    search_extracted(&extracted, query, case_sensitive, limit)
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::EventListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::term::{Config, Term};
    use alacritty_terminal::vte::ansi::Processor;

    use super::*;

    #[derive(Clone, Default)]
    struct DummyListener;
    impl EventListener for DummyListener {}

    struct Size {
        cols: usize,
        rows: usize,
    }
    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            self.rows
        }
        fn screen_lines(&self) -> usize {
            self.rows
        }
        fn columns(&self) -> usize {
            self.cols
        }
    }

    fn terminal_with_history(history: usize) -> Term<DummyListener> {
        let config = Config {
            scrolling_history: history,
            ..Config::default()
        };
        Term::new(config, &Size { cols: 24, rows: 2 }, DummyListener)
    }

    #[test]
    fn searches_history_and_viewport_case_insensitively_and_sensitively() {
        let mut term = terminal_with_history(20);
        let mut processor: Processor = Processor::new();
        processor.advance(
            &mut term,
            b"first Alpha line\r\nsecond line\r\nthird alpha here\r\nfourth ALPHA\r\n",
        );
        let grid = term.grid();
        let insensitive = search_grid(grid, "alpha", false, 100);
        assert_eq!(insensitive.len(), 3, "{insensitive:?}");
        assert_eq!(insensitive[0].start_col, 6);
        assert_eq!(insensitive[1].start_col, 6);
        assert_eq!(insensitive[2].start_col, 7);
        assert_eq!(insensitive[0].preview, "first Alpha line");
        assert_eq!((insensitive[0].start_col, insensitive[0].end_col), (6, 11));
        assert!(insensitive[1].preview.contains("third alpha"));
        assert!(insensitive[2].preview.contains("ALPHA"));
        assert!(
            insensitive
                .windows(2)
                .all(|pair| pair[0].line < pair[1].line)
        );

        let sensitive = search_grid(grid, "Alpha", true, 100);
        assert_eq!(sensitive.len(), 1);
        assert_eq!(sensitive[0].preview, "first Alpha line");

        let limited = search_grid(grid, "alpha", false, 2);
        assert_eq!(limited.len(), 2);
        assert!(search_grid(grid, "", false, 100).is_empty());
        assert!(search_grid(grid, "missing", false, 100).is_empty());
    }

    #[test]
    fn search_ignores_wide_spacers_and_handles_unicode() {
        let mut term = terminal_with_history(10);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, "中文 alpha 测试 done\r\n".as_bytes());
        let matches = search_grid(term.grid(), "alpha", true, 10);
        assert_eq!(matches.len(), 1);
        // Two wide chars (each 2 columns) + a space before "alpha".
        assert_eq!(matches[0].start_col, 5);
        assert_eq!(matches[0].end_col, 10);
        let cjk = search_grid(term.grid(), "测试", false, 10);
        assert_eq!(cjk.len(), 1);
        assert_eq!(cjk[0].start_col, 11);
        assert_eq!(cjk[0].end_col, 15);
    }

    #[test]
    fn case_insensitive_search_handles_unicode_case_mapping_lengths() {
        let mut term = terminal_with_history(10);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, "xİy а test straße done\r\n".as_bytes());
        let grid = term.grid();

        // `İ` lowercases to two code points; matching must still treat it as
        // one query character and preserve column offsets.
        let dotted = search_grid(grid, "İ", false, 10);
        assert_eq!(dotted.len(), 1, "{dotted:?}");
        assert_eq!(dotted[0].preview, "xİy а test straße done");
        assert_eq!((dotted[0].start_col, dotted[0].end_col), (1, 2));
        assert!(search_grid(grid, "i", false, 10).is_empty());

        // Cyrillic case pair.
        let cyrillic = search_grid(grid, "А", false, 10);
        assert_eq!(cyrillic.len(), 1, "{cyrillic:?}");
        assert_eq!(cyrillic[0].start_col, 4);

        // Sharp s matches itself and its uppercase form, not an ASCII `SS`
        // sequence that lowercases differently per character.
        let sharp = search_grid(grid, "ß", false, 10);
        assert_eq!(sharp.len(), 1, "{sharp:?}");
        assert_eq!(sharp[0].start_col, 15);
        let upper_sharp = search_grid(grid, "ẞ", false, 10);
        assert_eq!(upper_sharp.len(), 1, "{upper_sharp:?}");
        assert_eq!(upper_sharp[0].start_col, 15);
        assert!(search_grid(grid, "SS", false, 10).is_empty());

        // Raw-length needle mapping keeps exact case-sensitive matching intact.
        assert_eq!(search_grid(grid, "İ", true, 10).len(), 1);
        assert_eq!(search_grid(grid, "ß", true, 10).len(), 1);
    }
}
