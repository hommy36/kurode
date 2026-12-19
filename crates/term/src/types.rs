//! Terminal snapshot types shared between the PTY engine and the renderer.

use alacritty_terminal::term::cell::Flags as CellFlags;
use bitflags::bitflags;

/// Concrete 24-bit color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn to_tuple(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }
}

impl From<alacritty_terminal::vte::ansi::Rgb> for RgbColor {
    fn from(rgb: alacritty_terminal::vte::ansi::Rgb) -> Self {
        Self {
            r: rgb.r,
            g: rgb.g,
            b: rgb.b,
        }
    }
}

impl From<RgbColor> for alacritty_terminal::vte::ansi::Rgb {
    fn from(rgb: RgbColor) -> Self {
        Self {
            r: rgb.r,
            g: rgb.g,
            b: rgb.b,
        }
    }
}

/// Terminal color palette used for default colors, ANSI 0–15, cursor and
/// OSC 10/11/12 color query responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermPalette {
    pub foreground: RgbColor,
    pub background: RgbColor,
    pub cursor: RgbColor,
    pub ansi: [RgbColor; 16],
}

impl Default for TermPalette {
    fn default() -> Self {
        Self {
            foreground: RgbColor::new(0xc0, 0xca, 0xf5),
            background: RgbColor::new(0x1a, 0x1b, 0x26),
            cursor: RgbColor::new(0xc0, 0xca, 0xf5),
            ansi: [
                RgbColor::new(0x15, 0x16, 0x1e),
                RgbColor::new(0xf7, 0x76, 0x8e),
                RgbColor::new(0x9e, 0xce, 0x6a),
                RgbColor::new(0xe0, 0xaf, 0x68),
                RgbColor::new(0x7a, 0xa2, 0xf7),
                RgbColor::new(0xbb, 0x9a, 0xf7),
                RgbColor::new(0x7d, 0xcf, 0xff),
                RgbColor::new(0xa9, 0xb1, 0xd6),
                RgbColor::new(0x41, 0x48, 0x68),
                RgbColor::new(0xf7, 0x76, 0x8e),
                RgbColor::new(0x9e, 0xce, 0x6a),
                RgbColor::new(0xe0, 0xaf, 0x68),
                RgbColor::new(0x7a, 0xa2, 0xf7),
                RgbColor::new(0xbb, 0x9a, 0xf7),
                RgbColor::new(0x7d, 0xcf, 0xff),
                RgbColor::new(0xc0, 0xca, 0xf5),
            ],
        }
    }
}

/// Terminal cursor shape parsed from DECSCUSR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
    HollowBlock,
    Hidden,
}

bitflags! {
    /// Renderer-neutral cell attribute flags.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct SnapFlags: u16 {
        const INVERSE = 1 << 0;
        const BOLD = 1 << 1;
        const ITALIC = 1 << 2;
        const UNDERLINE = 1 << 3;
        const DOUBLE_UNDERLINE = 1 << 4;
        const DIM = 1 << 5;
        const HIDDEN = 1 << 6;
        const STRIKEOUT = 1 << 7;
        const WIDE_CHAR = 1 << 8;
        const WIDE_CHAR_SPACER = 1 << 9;
        const LEADING_WIDE_CHAR_SPACER = 1 << 10;
        const WRAPLINE = 1 << 11;
    }
}

impl SnapFlags {
    pub(crate) fn from_cell_flags(flags: CellFlags) -> Self {
        let mut out = Self::empty();
        out.set(Self::INVERSE, flags.contains(CellFlags::INVERSE));
        out.set(Self::BOLD, flags.contains(CellFlags::BOLD));
        out.set(Self::ITALIC, flags.contains(CellFlags::ITALIC));
        out.set(
            Self::UNDERLINE,
            flags.intersects(
                CellFlags::UNDERLINE
                    | CellFlags::UNDERCURL
                    | CellFlags::DOTTED_UNDERLINE
                    | CellFlags::DASHED_UNDERLINE,
            ),
        );
        out.set(
            Self::DOUBLE_UNDERLINE,
            flags.contains(CellFlags::DOUBLE_UNDERLINE),
        );
        out.set(Self::DIM, flags.contains(CellFlags::DIM));
        out.set(Self::HIDDEN, flags.contains(CellFlags::HIDDEN));
        out.set(Self::STRIKEOUT, flags.contains(CellFlags::STRIKEOUT));
        out.set(Self::WIDE_CHAR, flags.contains(CellFlags::WIDE_CHAR));
        out.set(
            Self::WIDE_CHAR_SPACER,
            flags.contains(CellFlags::WIDE_CHAR_SPACER),
        );
        out.set(
            Self::LEADING_WIDE_CHAR_SPACER,
            flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER),
        );
        out.set(Self::WRAPLINE, flags.contains(CellFlags::WRAPLINE));
        out
    }
}

/// One terminal grid cell with resolved 24-bit colors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapCell {
    pub ch: char,
    pub zero_width: Option<Box<[char]>>,
    pub fg: RgbColor,
    pub bg: RgbColor,
    pub flags: SnapFlags,
}

impl SnapCell {
    /// Full grapheme text for this cell (base char plus combining characters).
    pub fn glyph(&self) -> String {
        let mut text = String::new();
        if self.flags.contains(SnapFlags::WIDE_CHAR_SPACER)
            || self.flags.contains(SnapFlags::LEADING_WIDE_CHAR_SPACER)
        {
            return text;
        }
        text.push(if self.flags.contains(SnapFlags::HIDDEN) {
            ' '
        } else {
            self.ch
        });
        if let Some(extra) = &self.zero_width {
            text.extend(extra.iter());
        }
        text
    }
}

/// Renderer-neutral terminal mode flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalModes {
    pub bracketed_paste: bool,
    pub alt_screen: bool,
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub show_cursor: bool,
    pub mouse_report_click: bool,
    pub mouse_motion: bool,
    pub mouse_drag: bool,
    pub sgr_mouse: bool,
    pub kitty_keyboard: bool,
    pub line_wrap: bool,
}

impl TerminalModes {
    pub fn mouse_reporting(&self) -> bool {
        self.mouse_report_click || self.mouse_motion || self.mouse_drag
    }
}

/// Visible terminal cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapCursor {
    pub row: u16,
    pub col: u16,
    pub shape: CursorShape,
    pub visible: bool,
}

/// Exit information for a terminated PTY session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<u32>,
}

/// ConEmu / Windows Terminal progress state (OSC 9;4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProgressState {
    #[default]
    Normal,
    Error,
    Indeterminate,
    Warning,
}

/// Progress indicator reported by the child via `OSC 9;4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalProgress {
    pub state: ProgressState,
    pub percent: Option<u8>,
}

/// Current working directory and shell-integration markers (OSC 7 / OSC 133).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellIntegration {
    pub cwd: Option<String>,
    pub prompt_ready: bool,
    pub input_started: bool,
    pub command_running: bool,
    pub last_exit_code: Option<i32>,
}

/// Contiguous run of cells carrying one OSC 8 hyperlink.
/// `end_col` is exclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapHyperlink {
    pub uri: String,
    pub id: Option<String>,
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
}

/// One scrollback search match. `line` counts from the topmost retained row
/// (0 = oldest scrollback line), and `end_col` is exclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSearchMatch {
    pub line: usize,
    pub start_col: usize,
    pub end_col: usize,
    pub preview: String,
}

/// Complete renderable terminal viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<SnapCell>,
    pub cursor: SnapCursor,
    pub modes: TerminalModes,
    pub display_offset: usize,
    pub history_size: usize,
    pub title: Option<String>,
    pub exit: Option<ExitInfo>,
    pub progress: Option<TerminalProgress>,
    pub shell: ShellIntegration,
    pub hyperlinks: Vec<SnapHyperlink>,
}

impl TerminalSnapshot {
    pub fn empty(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            cells: vec![SnapCell::default(); cols as usize * rows as usize],
            cursor: SnapCursor::default(),
            modes: TerminalModes::default(),
            display_offset: 0,
            history_size: 0,
            title: None,
            exit: None,
            progress: None,
            shell: ShellIntegration::default(),
            hyperlinks: Vec::new(),
        }
    }

    /// OSC 8 hyperlink covering the cell at `(row, col)`, if any.
    pub fn hyperlink_at(&self, row: u16, col: u16) -> Option<&SnapHyperlink> {
        self.hyperlinks
            .iter()
            .find(|link| link.row == row && col >= link.start_col && col < link.end_col)
    }

    pub fn cell(&self, row: usize, col: usize) -> Option<&SnapCell> {
        if row >= self.rows as usize || col >= self.cols as usize {
            return None;
        }
        self.cells.get(row * self.cols as usize + col)
    }

    /// Text of one row, skipping wide-char spacer cells and preserving
    /// combining characters.
    pub fn row_text(&self, row: usize) -> String {
        if row >= self.rows as usize {
            return String::new();
        }
        let mut out = String::new();
        for col in 0..self.cols as usize {
            if let Some(cell) = self.cell(row, col) {
                out.push_str(&cell.glyph());
            }
        }
        out
    }

    /// Extract selected text between two 0-based `(row, col)` viewport positions
    /// (inclusive), normalizing drag direction and skipping wide-char spacers.
    pub fn extract_selection(&self, start: (u16, u16), end: (u16, u16)) -> String {
        if self.rows == 0 || self.cols == 0 {
            return String::new();
        }
        let max_row = self.rows - 1;
        let max_col = self.cols - 1;
        let a = (start.0.min(max_row), start.1.min(max_col));
        let b = (end.0.min(max_row), end.1.min(max_col));
        let ((r0, c0), (r1, c1)) = if a <= b { (a, b) } else { (b, a) };

        let mut out = String::new();
        let mut prev_wrapped = false;
        for row in r0..=r1 {
            if row > r0 && !prev_wrapped {
                out.push('\n');
            }
            let col_start = if row == r0 { c0 as usize } else { 0 };
            let col_end = if row == r1 {
                c1 as usize
            } else {
                max_col as usize
            };
            let mut line = String::new();
            for col in col_start..=col_end {
                if let Some(cell) = self.cell(row as usize, col) {
                    line.push_str(&cell.glyph());
                }
            }
            let row_wrapped = row < r1
                && self
                    .cell(row as usize, max_col as usize)
                    .is_some_and(|cell| cell.flags.contains(SnapFlags::WRAPLINE));
            if row_wrapped {
                out.push_str(&line);
            } else {
                out.push_str(line.trim_end_matches(' '));
            }
            prev_wrapped = row_wrapped;
        }
        out
    }
}

pub(crate) fn map_cursor_shape(shape: alacritty_terminal::vte::ansi::CursorShape) -> CursorShape {
    use alacritty_terminal::vte::ansi::CursorShape as VteShape;
    match shape {
        VteShape::Block => CursorShape::Block,
        VteShape::Underline => CursorShape::Underline,
        VteShape::Beam => CursorShape::Beam,
        VteShape::HollowBlock => CursorShape::HollowBlock,
        VteShape::Hidden => CursorShape::Hidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_selection_handles_single_multi_reversed_and_wide_chars() {
        let mut snap = TerminalSnapshot::empty(6, 3);
        let fill_row = |snap: &mut TerminalSnapshot, row: usize, text: &str| {
            let mut col = 0;
            for ch in text.chars() {
                if col >= snap.cols as usize {
                    break;
                }
                let wide = ch > '\u{7f}';
                let idx = row * snap.cols as usize + col;
                snap.cells[idx].ch = ch;
                if wide {
                    snap.cells[idx].flags.insert(SnapFlags::WIDE_CHAR);
                    if col + 1 < snap.cols as usize {
                        snap.cells[idx + 1].ch = ' ';
                        snap.cells[idx + 1]
                            .flags
                            .insert(SnapFlags::WIDE_CHAR_SPACER);
                    }
                    col += 2;
                } else {
                    col += 1;
                }
            }
        };
        fill_row(&mut snap, 0, "hello ");
        fill_row(&mut snap, 1, "中文cd");
        fill_row(&mut snap, 2, "end");

        assert_eq!(snap.extract_selection((0, 1), (0, 4)), "ello");
        assert_eq!(snap.extract_selection((1, 4), (0, 3)), "lo\n中文c");
        assert_eq!(snap.extract_selection((1, 0), (2, 2)), "中文cd\nend");
    }
}
