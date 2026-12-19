//! Conversion from `alacritty_terminal::Term` state to renderer snapshots.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor};

use crate::types::{
    ExitInfo, RgbColor, ShellIntegration, SnapCell, SnapCursor, SnapFlags, SnapHyperlink,
    TermPalette, TerminalModes, TerminalProgress, TerminalSnapshot, map_cursor_shape,
};

pub(crate) fn map_modes(mode: alacritty_terminal::term::TermMode) -> TerminalModes {
    use alacritty_terminal::term::TermMode;
    TerminalModes {
        bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
        alt_screen: mode.contains(TermMode::ALT_SCREEN),
        app_cursor: mode.contains(TermMode::APP_CURSOR),
        app_keypad: mode.contains(TermMode::APP_KEYPAD),
        show_cursor: mode.contains(TermMode::SHOW_CURSOR),
        mouse_report_click: mode.contains(TermMode::MOUSE_REPORT_CLICK),
        mouse_motion: mode.contains(TermMode::MOUSE_MOTION),
        mouse_drag: mode.contains(TermMode::MOUSE_DRAG),
        sgr_mouse: mode.contains(TermMode::SGR_MOUSE),
        kitty_keyboard: mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL),
        line_wrap: mode.contains(TermMode::LINE_WRAP),
    }
}

/// Resolve a palette index used by `ColorRequest` (NamedColor numeric values).
pub(crate) fn palette_color_for_index(index: usize, palette: &TermPalette) -> RgbColor {
    match index {
        0..=15 => palette.ansi[index],
        256 | 267 => palette.foreground,
        257 => palette.background,
        258 => palette.cursor,
        259..=266 => dim_color(palette.ansi[index - 259]),
        268 => dim_color(palette.foreground),
        _ => indexed_256(index.min(255) as u8, palette),
    }
}

/// Resolve a color index for `ColorRequest`, preferring dynamic overrides set
/// by `OSC 4/10/11/12` inside the terminal over the configured palette.
pub(crate) fn color_for_index(index: usize, palette: &TermPalette, colors: &Colors) -> RgbColor {
    if index < alacritty_terminal::term::color::COUNT
        && let Some(rgb) = colors[index]
    {
        return rgb.into();
    }
    palette_color_for_index(index, palette)
}

fn dim_color(color: RgbColor) -> RgbColor {
    RgbColor::new(
        ((color.r as u16 * 2) / 3) as u8,
        ((color.g as u16 * 2) / 3) as u8,
        ((color.b as u16 * 2) / 3) as u8,
    )
}

fn indexed_256(index: u8, palette: &TermPalette) -> RgbColor {
    match index {
        0..=15 => palette.ansi[index as usize],
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let offset = index - 16;
            let r = LEVELS[(offset / 36) as usize];
            let g = LEVELS[((offset % 36) / 6) as usize];
            let b = LEVELS[(offset % 6) as usize];
            RgbColor::new(r, g, b)
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            RgbColor::new(level, level, level)
        }
    }
}

fn resolve_named(named: NamedColor, palette: &TermPalette, colors: &Colors) -> RgbColor {
    if let Some(rgb) = colors[named as usize] {
        return rgb.into();
    }
    palette_color_for_index(named as usize, palette)
}

fn resolve_indexed(index: u8, palette: &TermPalette, colors: &Colors) -> RgbColor {
    if let Some(rgb) = colors[index as usize] {
        return rgb.into();
    }
    indexed_256(index, palette)
}

fn resolve_color(color: AnsiColor, palette: &TermPalette, colors: &Colors) -> RgbColor {
    match color {
        AnsiColor::Named(named) => resolve_named(named, palette, colors),
        AnsiColor::Indexed(index) => resolve_indexed(index, palette, colors),
        AnsiColor::Spec(rgb) => rgb.into(),
    }
}

pub(crate) struct SnapshotMeta<'a> {
    pub cols: u16,
    pub rows: u16,
    pub palette: &'a TermPalette,
    pub title: Option<String>,
    pub exit: Option<ExitInfo>,
    pub progress: Option<TerminalProgress>,
    pub shell: ShellIntegration,
}

/// Build a full viewport snapshot from a terminal instance.
pub(crate) fn build_snapshot<T: EventListener>(
    term: &Term<T>,
    meta: SnapshotMeta<'_>,
) -> TerminalSnapshot {
    let cols = meta.cols;
    let rows = meta.rows;
    let cell_count = cols as usize * rows as usize;
    let blank = SnapCell {
        ch: ' ',
        zero_width: None,
        fg: meta.palette.foreground,
        bg: meta.palette.background,
        flags: SnapFlags::empty(),
    };
    let mut cells = vec![blank; cell_count];
    let render = term.renderable_content();
    let display_offset = render.display_offset;
    let mode = map_modes(render.mode);
    let colors = render.colors;
    let render_cursor = render.cursor;
    let mut hyperlink_cells: Vec<(u16, u16, String, Option<String>)> = Vec::new();

    for indexed in render.display_iter {
        let row = indexed.point.line.0 + display_offset as i32;
        let col = indexed.point.column.0;
        if row < 0 || row >= rows as i32 || col >= cols as usize {
            continue;
        }
        let cell: &Cell = indexed.cell;
        if let Some(link) = cell.hyperlink() {
            hyperlink_cells.push((
                row as u16,
                col as u16,
                link.uri().to_owned(),
                Some(link.id().to_owned()),
            ));
        }
        let target = &mut cells[row as usize * cols as usize + col];
        *target = SnapCell {
            ch: if cell.c == '\0' { ' ' } else { cell.c },
            zero_width: cell
                .zerowidth()
                .map(|extra| extra.to_vec().into_boxed_slice()),
            fg: resolve_color(cell.fg, meta.palette, colors),
            bg: resolve_color(cell.bg, meta.palette, colors),
            flags: SnapFlags::from_cell_flags(cell.flags),
        };
    }

    hyperlink_cells.sort_by_key(|(row, col, ..)| (*row, *col));
    let mut hyperlinks: Vec<SnapHyperlink> = Vec::new();
    for (row, col, uri, id) in hyperlink_cells {
        if let Some(last) = hyperlinks.last_mut()
            && last.row == row
            && last.end_col == col
            && last.uri == uri
            && last.id == id
        {
            last.end_col = col.saturating_add(1);
            continue;
        }
        hyperlinks.push(SnapHyperlink {
            uri,
            id,
            row,
            start_col: col,
            end_col: col.saturating_add(1),
        });
    }

    let cursor_row = render_cursor.point.line.0 + display_offset as i32;
    let cursor_col = render_cursor.point.column.0;
    let cursor_shape = map_cursor_shape(render_cursor.shape);
    let cursor_visible = cursor_shape != crate::types::CursorShape::Hidden
        && cursor_row >= 0
        && cursor_row < rows as i32
        && cursor_col < cols as usize;
    let cursor = SnapCursor {
        row: cursor_row.clamp(0, rows.saturating_sub(1) as i32) as u16,
        col: cursor_col.min(cols.saturating_sub(1) as usize) as u16,
        shape: cursor_shape,
        visible: cursor_visible,
    };

    TerminalSnapshot {
        cols,
        rows,
        cells,
        cursor,
        modes: mode,
        display_offset,
        history_size: term.history_size(),
        title: meta.title,
        exit: meta.exit,
        progress: meta.progress,
        shell: meta.shell,
        hyperlinks,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alacritty_terminal::event::{Event as TermEvent, EventListener};
    use alacritty_terminal::grid::{Dimensions, Scroll};
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    use super::*;
    use crate::types::CursorShape;

    #[derive(Clone, Default)]
    struct CaptureListener {
        responses: Arc<Mutex<Vec<String>>>,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl EventListener for CaptureListener {
        fn send_event(&self, event: TermEvent) {
            match event {
                TermEvent::ColorRequest(index, formatter) => {
                    let rgb: alacritty_terminal::vte::ansi::Rgb =
                        palette_color_for_index(index, &TermPalette::default()).into();
                    self.responses.lock().unwrap().push(formatter(rgb));
                }
                TermEvent::Bell => self.events.lock().unwrap().push("bell".to_owned()),
                TermEvent::Title(title) => {
                    self.events.lock().unwrap().push(format!("title:{title}"))
                }
                TermEvent::PtyWrite(text) => self.responses.lock().unwrap().push(text),
                _ => {}
            }
        }
    }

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

    fn harness(
        cols: usize,
        rows: usize,
        history: usize,
    ) -> (Term<CaptureListener>, Processor, CaptureListener) {
        let listener = CaptureListener::default();
        let config = Config {
            scrolling_history: history,
            kitty_keyboard: true,
            ..Config::default()
        };
        let size = Size { cols, rows };
        let term = Term::new(config, &size, listener.clone());
        (term, Processor::new(), listener)
    }

    fn feed(parser: &mut Processor, term: &mut Term<CaptureListener>, bytes: &[u8]) {
        parser.advance(term, bytes);
    }

    fn snapshot(term: &Term<CaptureListener>, cols: u16, rows: u16) -> TerminalSnapshot {
        build_snapshot(
            term,
            SnapshotMeta {
                cols,
                rows,
                palette: &TermPalette::default(),
                title: None,
                exit: None,
                progress: None,
                shell: ShellIntegration::default(),
            },
        )
    }

    #[test]
    fn parses_text_and_truecolor_cells() {
        let (mut term, mut parser, _) = harness(12, 3, 100);
        feed(
            &mut parser,
            &mut term,
            b"hello\x1b[31mR\x1b[0m\x1b[38;2;1;2;3mT\x1b[0m",
        );
        let snap = snapshot(&term, 12, 3);
        assert_eq!(snap.row_text(0).trim_end(), "helloRT");
        let palette = TermPalette::default();
        assert_eq!(snap.cell(0, 5).unwrap().fg, palette.ansi[1]);
        assert_eq!(snap.cell(0, 6).unwrap().fg, RgbColor::new(1, 2, 3));
        assert_eq!(snap.cell(0, 0).unwrap().bg, palette.background);
        assert_eq!(snap.cursor.col, 7);
        assert!(snap.cursor.visible);
    }

    #[test]
    fn captures_osc8_hyperlinks_as_cell_runs() {
        let (mut term, mut parser, _) = harness(20, 2, 100);
        feed(
            &mut parser,
            &mut term,
            b"\x1b]8;;https://example.com\x1b\\LINK\x1b]8;;\x1b\\ plain",
        );
        let snap = snapshot(&term, 20, 2);
        assert_eq!(snap.row_text(0).trim_end(), "LINK plain");
        assert_eq!(snap.hyperlinks.len(), 1, "{:?}", snap.hyperlinks);
        let link = &snap.hyperlinks[0];
        assert_eq!(link.uri, "https://example.com");
        assert_eq!((link.row, link.start_col, link.end_col), (0, 0, 4));
        assert_eq!(
            snap.hyperlink_at(0, 0).map(|l| l.uri.as_str()),
            Some("https://example.com")
        );
        assert_eq!(
            snap.hyperlink_at(0, 3).map(|l| l.uri.as_str()),
            Some("https://example.com")
        );
        assert!(snap.hyperlink_at(0, 4).is_none());
    }

    #[test]
    fn handles_wide_chars_and_incremental_escape_splits() {
        let (mut term, mut parser, _) = harness(8, 2, 100);
        feed(&mut parser, &mut term, b"a\xe4\xb8");
        feed(&mut parser, &mut term, b"\xadb\x1b[");
        feed(&mut parser, &mut term, b"1;32mg");
        let snap = snapshot(&term, 8, 2);
        assert_eq!(snap.row_text(0).trim_end(), "a中bg");
        let wide = snap.cell(0, 1).unwrap();
        assert!(wide.flags.contains(SnapFlags::WIDE_CHAR));
        let spacer = snap.cell(0, 2).unwrap();
        assert!(spacer.flags.contains(SnapFlags::WIDE_CHAR_SPACER));
        assert_eq!(spacer.glyph(), "");
        let green = snap.cell(0, 4).unwrap();
        assert_eq!(green.fg, TermPalette::default().ansi[2]);
        assert_eq!(snap.cursor.col, 5);
    }

    #[test]
    fn tracks_alternate_screen_bracketed_paste_app_cursor_and_matrix_modes() {
        let (mut term, mut parser, _) = harness(10, 2, 100);
        feed(
            &mut parser,
            &mut term,
            b"base\x1b[?1049h\x1b[H\x1b[?2004h\x1b[?1h\x1b[?1000h\x1b[?1006hALT",
        );
        let snap = snapshot(&term, 10, 2);
        assert!(snap.modes.alt_screen);
        assert!(snap.modes.bracketed_paste);
        assert!(snap.modes.app_cursor);
        assert!(snap.modes.mouse_report_click);
        assert!(snap.modes.sgr_mouse);
        assert!(snap.modes.mouse_reporting());
        assert_eq!(snap.row_text(0).trim_end(), "ALT");

        feed(&mut parser, &mut term, b"\x1b[?1049l");
        let snap = snapshot(&term, 10, 2);
        assert!(!snap.modes.alt_screen);
        assert_eq!(snap.row_text(0).trim_end(), "base");
    }

    #[test]
    fn scrollback_preserves_viewport_and_hides_live_cursor() {
        let (mut term, mut parser, _) = harness(10, 2, 100);
        feed(&mut parser, &mut term, b"one\r\ntwo\r\nthree");
        let snap = snapshot(&term, 10, 2);
        assert_eq!(snap.row_text(0).trim_end(), "two");
        assert_eq!(snap.row_text(1).trim_end(), "three");
        assert_eq!(snap.display_offset, 0);
        assert!(snap.history_size >= 1);

        term.scroll_display(Scroll::Delta(1));
        let snap = snapshot(&term, 10, 2);
        assert_eq!(snap.display_offset, 1);
        assert_eq!(snap.row_text(0).trim_end(), "one");
        assert_eq!(snap.row_text(1).trim_end(), "two");
        assert!(!snap.cursor.visible);

        term.scroll_display(Scroll::Delta(-10));
        assert_eq!(snapshot(&term, 10, 2).display_offset, 0);
    }

    #[test]
    fn answers_osc_color_queries_with_configured_palette() {
        let (mut term, mut parser, listener) = harness(10, 2, 100);
        feed(&mut parser, &mut term, b"\x1b]11;?\x07");
        feed(&mut parser, &mut term, b"\x1b]10;?\x07");
        let responses = listener.responses.lock().unwrap();
        assert_eq!(responses.len(), 2);
        assert!(
            responses[0].starts_with("\x1b]11;rgb:1a1a/1b1b/2626"),
            "{:?}",
            responses[0]
        );
        assert!(
            responses[1].starts_with("\x1b]10;rgb:c0c0/caca/f5f5"),
            "{:?}",
            responses[1]
        );
    }

    #[test]
    fn parses_bell_title_cursor_shape_and_visibility() {
        let (mut term, mut parser, listener) = harness(10, 2, 100);
        feed(
            &mut parser,
            &mut term,
            b"\x07\x1b]0;Claude Code\x07\x1b[3 q",
        );
        let snap = snapshot(&term, 10, 2);
        assert_eq!(snap.cursor.shape, CursorShape::Underline);
        assert!(snap.cursor.visible);
        let events = listener.events.lock().unwrap();
        assert!(events.iter().any(|event| event == "bell"));
        assert!(events.iter().any(|event| event == "title:Claude Code"));

        feed(&mut parser, &mut term, b"\x1b[?25l");
        let snap = snapshot(&term, 10, 2);
        assert!(!snap.cursor.visible);
        assert_eq!(snap.cursor.shape, CursorShape::Hidden);
    }

    #[test]
    fn resize_reflows_terminal_grid() {
        let (mut term, mut parser, _) = harness(10, 2, 100);
        feed(&mut parser, &mut term, b"abcdef");
        let new_size = Size { cols: 4, rows: 3 };
        term.resize(new_size);
        let snap = snapshot(&term, 4, 3);
        assert_eq!(snap.cols, 4);
        assert_eq!(snap.rows, 3);
        assert_eq!(snap.cells.len(), 12);
        assert!(snap.history_size >= 1);
        // Alacritty keeps the cursor content stable and pushes displaced cells
        // into history; the key contract here is that the grid is resized.
        assert_eq!(snap.row_text(0).trim_end(), "ef");
        assert!(snap.cursor.col < 4);
        assert!(snap.cursor.row < 3);
    }

    #[test]
    fn kitty_keyboard_protocol_enable_and_pop_are_parsed() {
        let (mut term, mut parser, _) = harness(10, 2, 100);
        assert!(!snapshot(&term, 10, 2).modes.kitty_keyboard);
        feed(&mut parser, &mut term, b"\x1b[>1u");
        assert!(snapshot(&term, 10, 2).modes.kitty_keyboard);
        feed(&mut parser, &mut term, b"\x1b[<u");
        assert!(!snapshot(&term, 10, 2).modes.kitty_keyboard);
    }

    #[test]
    fn indexed_256_and_dim_palette_mapping() {
        let palette = TermPalette::default();
        assert_eq!(
            palette_color_for_index(196, &palette),
            RgbColor::new(255, 0, 0)
        );
        assert_eq!(
            palette_color_for_index(232, &palette),
            RgbColor::new(8, 8, 8)
        );
        assert_eq!(
            palette_color_for_index(255, &palette),
            RgbColor::new(238, 238, 238)
        );
        assert_eq!(
            palette_color_for_index(268, &palette),
            dim_color(palette.foreground)
        );
    }
}
