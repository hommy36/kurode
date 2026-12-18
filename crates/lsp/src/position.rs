//! Conversion between LSP UTF-16 positions and Kurode's Unicode scalar
//! character columns.

use crate::types::LspPosition;

/// Convert an LSP UTF-16 code-unit column into a Unicode scalar (`char`)
/// column on the same line.
///
/// Columns past the end of the line clamp to the line length. A column that
/// falls inside a surrogate pair clamps to the start of that character so a
/// cursor can never land in the middle of an emoji.
pub fn utf16_col_to_char_col(line: &str, utf16_col: u32) -> usize {
    let mut units = 0u32;
    for (index, ch) in line.chars().enumerate() {
        if units >= utf16_col {
            return index;
        }
        let width = ch.len_utf16() as u32;
        if units + width > utf16_col {
            return index;
        }
        units += width;
    }
    line.chars().count()
}

/// Convert a Unicode scalar (`char`) column into an LSP UTF-16 code-unit
/// column. Columns past the end clamp to the line's UTF-16 length.
pub fn char_col_to_utf16_col(line: &str, char_col: usize) -> u32 {
    line.chars()
        .take(char_col)
        .map(|ch| ch.len_utf16() as u32)
        .sum()
}

/// Convert an LSP position on `line_text` to a scalar column.
pub fn lsp_position_col(line_text: &str, position: LspPosition) -> usize {
    utf16_col_to_char_col(line_text, position.character)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_between_utf16_and_char_columns() {
        let ascii = "let value = 1;";
        assert_eq!(utf16_col_to_char_col(ascii, 4), 4);
        assert_eq!(char_col_to_utf16_col(ascii, 4), 4);
        assert_eq!(utf16_col_to_char_col(ascii, 999), ascii.chars().count());
        assert_eq!(char_col_to_utf16_col(ascii, 999), 14);
    }

    #[test]
    fn handles_cjk_and_emoji_surrogate_pairs() {
        let line = "a中文😀b";
        // char columns: a=0, 中=1, 文=2, 😀=3, b=4, end=5
        // UTF-16 units:  a=0, 中=1, 文=2, 😀=3..5, b=5, end=6
        assert_eq!(char_col_to_utf16_col(line, 0), 0);
        assert_eq!(char_col_to_utf16_col(line, 1), 1);
        assert_eq!(char_col_to_utf16_col(line, 3), 3);
        assert_eq!(char_col_to_utf16_col(line, 4), 5);
        assert_eq!(char_col_to_utf16_col(line, 5), 6);
        assert_eq!(utf16_col_to_char_col(line, 0), 0);
        assert_eq!(utf16_col_to_char_col(line, 1), 1);
        assert_eq!(utf16_col_to_char_col(line, 3), 3);
        assert_eq!(utf16_col_to_char_col(line, 5), 4);
        assert_eq!(utf16_col_to_char_col(line, 6), 5);
        assert_eq!(utf16_col_to_char_col(line, 99), 5);
        // Mid-surrogate columns clamp to the start of the emoji.
        assert_eq!(utf16_col_to_char_col(line, 4), 3);
    }

    #[test]
    fn round_trips_every_char_boundary() {
        let samples = [
            "hello",
            "中文测试",
            "emoji 😀🚀 mixed 中文",
            "e\u{0301} combining",
        ];
        for line in samples {
            let chars = line.chars().count();
            for col in 0..=chars {
                let utf16 = char_col_to_utf16_col(line, col);
                assert_eq!(utf16_col_to_char_col(line, utf16), col, "line={line}");
            }
        }
    }

    #[test]
    fn converts_lsp_position_helper() {
        let line = "fn 你好() {}";
        let pos = LspPosition {
            line: 4,
            character: 3,
        };
        assert_eq!(lsp_position_col(line, pos), 3);
        let pos = LspPosition {
            line: 4,
            character: 4,
        };
        assert_eq!(lsp_position_col(line, pos), 4);
    }
}
