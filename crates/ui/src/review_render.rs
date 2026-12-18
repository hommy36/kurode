//! Review-specific widgets: action bar, conflict banner, inline hunks, gutter
//! markers and the dedicated diff view.

use std::collections::BTreeMap;

use kurode_config::LineNumberMode;
use kurode_core::Focus;
use kurode_review::Hunk;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::render::{
    ConflictView, DiagnosticView, DiffLayout, DiffPaneView, EditorTabView, HitMap, HitTarget,
    ReviewView, View, best_diagnostics_by_line, cursor_cell_x, draw_gutter_diagnostic,
    draw_line_diagnostic_summary, draw_styled_text, draw_text, fill, render_document_line,
    render_scrollbar, truncate_display, visual_units,
};
use crate::theme::Theme;

#[allow(clippy::too_many_arguments)]
fn draw_button(
    buffer: &mut Buffer,
    x: &mut u16,
    y: u16,
    right: u16,
    label: &str,
    target: HitTarget,
    hits: &mut HitMap,
    fg: Color,
    bg: Color,
) -> bool {
    if *x >= right {
        return false;
    }
    let text = format!("[{label}]");
    let width = UnicodeWidthStr::width(text.as_str()) as u16;
    if x.saturating_add(width) > right {
        return false;
    }
    draw_text(
        buffer,
        *x,
        y,
        &text,
        right,
        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
    );
    hits.push(target, Rect::new(*x, y, width, 1));
    *x = x.saturating_add(width).saturating_add(1);
    true
}

pub(crate) fn render_review_action_bar(
    buffer: &mut Buffer,
    rect: Rect,
    theme: &Theme,
    review: &ReviewView<'_>,
    hits: &mut HitMap,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let bg = theme.bg_panel;
    fill(buffer, rect, Style::default().bg(bg));
    buffer.cell_mut((rect.x, rect.y)).map(|cell| {
        cell.set_symbol("▎")
            .set_style(Style::default().fg(theme.accent_amber).bg(bg))
    });
    let count = review.hunks.len();
    let selected = review.selected_hunk.min(count.saturating_sub(1));
    let title = format!("Review {}/{}", selected + 1, count);
    let buttons = [
        ("Accept", HitTarget::ReviewAccept, theme.accent_green),
        ("Reject", HitTarget::ReviewReject, theme.accent_red),
        ("Diff", HitTarget::ReviewOpenDiff, theme.fg_accent),
        ("Prev", HitTarget::ReviewPrev, theme.fg_muted),
        ("Next", HitTarget::ReviewNext, theme.fg_muted),
        ("All OK", HitTarget::ReviewAcceptAll, theme.accent_green),
        ("All No", HitTarget::ReviewRejectAll, theme.accent_red),
    ];
    let mut buttons_width: u16 = 0;
    for (label, _, _) in &buttons {
        buttons_width = buttons_width.saturating_add(UnicodeWidthStr::width(*label) as u16 + 3);
    }
    let title_width = UnicodeWidthStr::width(title.as_str()) as u16;
    // On narrow editors, drop the title so every action button stays
    // reachable with the mouse.
    let fits_with_title = rect.width.saturating_sub(3).saturating_sub(buttons_width) > title_width;
    let mut x = rect.x.saturating_add(2);
    let right = rect.right().saturating_sub(1);
    if fits_with_title {
        draw_text(
            buffer,
            x,
            rect.y,
            &title,
            right,
            Style::default()
                .fg(theme.fg_bright)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        );
        x = x.saturating_add(title_width).saturating_add(1);
    }
    for (label, target, color) in buttons {
        draw_button(
            buffer, &mut x, rect.y, right, label, target, hits, color, bg,
        );
    }
}

pub(crate) fn render_conflict_banner(
    buffer: &mut Buffer,
    rect: Rect,
    theme: &Theme,
    conflict: &ConflictView<'_>,
    hits: &mut HitMap,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let bg = theme.bg_panel;
    fill(buffer, rect, Style::default().bg(bg));
    buffer.cell_mut((rect.x, rect.y)).map(|cell| {
        cell.set_symbol("▎")
            .set_style(Style::default().fg(theme.diag_warning).bg(bg))
    });

    // Reserve space for buttons first so they remain reachable on narrow panes.
    let labels = [
        ("Reload", HitTarget::ConflictReload),
        ("Diff", HitTarget::ConflictDiff),
        ("Keep Mine", HitTarget::ConflictKeepMine),
    ];
    let buttons_width: u16 = labels
        .iter()
        .map(|(label, _)| UnicodeWidthStr::width(*label) as u16 + 3)
        .sum();
    let right = rect.right().saturating_sub(1);
    let message = format!(
        " {} changed on disk · {} hunk{} ",
        conflict.file_name,
        conflict.incoming_hunks,
        if conflict.incoming_hunks == 1 {
            ""
        } else {
            "s"
        }
    );
    let message_max = rect.width.saturating_sub(buttons_width.saturating_add(3)) as usize;
    let message = if message_max > 0 {
        truncate_display(&message, message_max)
    } else {
        String::new()
    };
    let mut x = rect.x.saturating_add(2);
    draw_text(
        buffer,
        x,
        rect.y,
        &message,
        right,
        Style::default()
            .fg(theme.fg_bright)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
    );
    x = x
        .saturating_add(UnicodeWidthStr::width(message.as_str()) as u16)
        .saturating_add(1);
    let button_x = x.max(right.saturating_sub(buttons_width.saturating_sub(1)));
    let mut button_x = button_x;
    draw_button(
        buffer,
        &mut button_x,
        rect.y,
        right,
        "Reload",
        HitTarget::ConflictReload,
        hits,
        theme.accent_green,
        bg,
    );
    draw_button(
        buffer,
        &mut button_x,
        rect.y,
        right,
        "Diff",
        HitTarget::ConflictDiff,
        hits,
        theme.fg_accent,
        bg,
    );
    draw_button(
        buffer,
        &mut button_x,
        rect.y,
        right,
        "Keep Mine",
        HitTarget::ConflictKeepMine,
        hits,
        theme.accent_amber,
        bg,
    );
}

fn render_diff_header(
    buffer: &mut Buffer,
    rect: Rect,
    theme: &Theme,
    pane: &DiffPaneView<'_>,
    hits: &mut HitMap,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let bg = theme.bg_panel;
    fill(buffer, rect, Style::default().bg(bg));
    buffer.cell_mut((rect.x, rect.y)).map(|cell| {
        cell.set_symbol("▎")
            .set_style(Style::default().fg(theme.accent_purple).bg(bg))
    });
    let count = pane.file_review.hunks.len();
    let selected = pane.selected_hunk.min(count.saturating_sub(1));
    let title = if count == 0 {
        format!("Diff: {} ", pane.relative_path)
    } else {
        format!("Diff: {} · {}/{}", pane.relative_path, selected + 1, count)
    };
    let right = rect.right().saturating_sub(1);
    let nav_buttons = [
        ("Prev", HitTarget::ReviewPrev, theme.fg_muted),
        ("Next", HitTarget::ReviewNext, theme.fg_muted),
        ("Close", HitTarget::DiffClose, theme.fg_accent),
    ];
    let nav_width: u16 = nav_buttons
        .iter()
        .map(|(label, _, _)| UnicodeWidthStr::width(*label) as u16 + 3)
        .sum();
    let title_max = rect.width.saturating_sub(nav_width.saturating_add(3)) as usize;
    if title_max > 0 {
        draw_text(
            buffer,
            rect.x.saturating_add(2),
            rect.y,
            &truncate_display(&title, title_max),
            right,
            Style::default()
                .fg(theme.fg_bright)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        );
    }
    let mut nav_x = right
        .saturating_sub(nav_width.saturating_sub(1))
        .max(rect.x.saturating_add(2));
    for (label, target, color) in nav_buttons {
        draw_button(
            buffer, &mut nav_x, rect.y, right, label, target, hits, color, bg,
        );
    }
    if rect.height < 2 {
        return;
    }
    let row = rect.y.saturating_add(1);
    buffer.cell_mut((rect.x, row)).map(|cell| {
        cell.set_symbol("▎")
            .set_style(Style::default().fg(theme.border_normal).bg(bg))
    });
    let mut x = rect.x.saturating_add(2);
    let unified_active = pane.layout == DiffLayout::Unified;
    let split_active = pane.layout == DiffLayout::SideBySide;
    draw_button(
        buffer,
        &mut x,
        row,
        right,
        if unified_active {
            "• Unified"
        } else {
            "Unified"
        },
        HitTarget::DiffLayoutUnified,
        hits,
        if unified_active {
            theme.fg_bright
        } else {
            theme.fg_muted
        },
        bg,
    );
    draw_button(
        buffer,
        &mut x,
        row,
        right,
        if split_active { "• Split" } else { "Split" },
        HitTarget::DiffLayoutSideBySide,
        hits,
        if split_active {
            theme.fg_bright
        } else {
            theme.fg_muted
        },
        bg,
    );
    let actions = [
        ("Accept", HitTarget::ReviewAccept, theme.accent_green),
        ("Reject", HitTarget::ReviewReject, theme.accent_red),
        ("All OK", HitTarget::ReviewAcceptAll, theme.accent_green),
        ("All No", HitTarget::ReviewRejectAll, theme.accent_red),
    ];
    for (label, target, color) in actions {
        draw_button(buffer, &mut x, row, right, label, target, hits, color, bg);
    }
}

enum DiffRow<'a> {
    Header {
        hunk: usize,
        hunk_ref: &'a Hunk,
    },
    Old {
        line_no: usize,
        text: &'a str,
    },
    New {
        line_no: usize,
        text: &'a str,
    },
    Split {
        old: Option<(usize, &'a str)>,
        new: Option<(usize, &'a str)>,
    },
}

/// Compute `(total_rows, hunk_starts)` for the dedicated diff view.
pub fn diff_view_row_layout(hunks: &[Hunk], layout: DiffLayout) -> (usize, Vec<usize>) {
    let mut total = 0;
    let mut hunk_starts = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        hunk_starts.push(total);
        total += 1;
        match layout {
            DiffLayout::Unified => {
                total += hunk.old_lines.len() + hunk.new_lines.len();
            }
            DiffLayout::SideBySide => {
                total += hunk.old_len.max(hunk.new_len);
            }
        }
    }
    (total, hunk_starts)
}

pub(crate) fn render_diff_view(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    pane: &DiffPaneView<'_>,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill(
        buffer,
        area,
        Style::default().bg(theme.bg_editor).fg(theme.fg_primary),
    );
    let header_height = area.height.min(2);
    let header = Rect::new(area.x, area.y, area.width, header_height);
    render_diff_header(buffer, header, theme, pane, hits);
    if area.height <= header_height {
        return;
    }
    let body = Rect::new(
        area.x,
        area.y + header_height,
        area.width,
        area.height - header_height,
    );
    let hunks = &pane.file_review.hunks;
    if hunks.is_empty() {
        let message = "No pending hunks — baseline matches disk";
        let width = UnicodeWidthStr::width(message) as u16;
        let x = body.x + body.width.saturating_sub(width) / 2;
        let y = body.y + body.height / 2;
        draw_text(
            buffer,
            x,
            y,
            message,
            body.right(),
            Style::default().fg(theme.fg_muted).bg(theme.bg_editor),
        );
        return;
    }

    let selected = pane.selected_hunk.min(hunks.len() - 1);
    let height = body.height as usize;
    let (total_rows, hunk_starts) = diff_view_row_layout(hunks, pane.layout);
    let max_scroll = total_rows.saturating_sub(height);
    let scroll = pane.scroll.min(max_scroll);
    let has_scrollbar = total_rows > height && body.width >= 6;
    let content_body = if has_scrollbar {
        Rect::new(body.x, body.y, body.width - 1, body.height)
    } else {
        body
    };
    let visible_end = scroll.saturating_add(height);
    let mut rows: Vec<DiffRow<'_>> =
        Vec::with_capacity(height.min(total_rows.saturating_sub(scroll)));
    for (hunk_index, hunk) in hunks.iter().enumerate() {
        let hunk_start = hunk_starts.get(hunk_index).copied().unwrap_or(0);
        let hunk_end = hunk_starts
            .get(hunk_index + 1)
            .copied()
            .unwrap_or(total_rows);
        if hunk_end <= scroll || hunk_start >= visible_end {
            continue;
        }
        let hunk_rows = hunk_end.saturating_sub(hunk_start);
        for local in 0..hunk_rows {
            let global = hunk_start + local;
            if global < scroll || global >= visible_end {
                continue;
            }
            let row = if local == 0 {
                DiffRow::Header {
                    hunk: hunk_index,
                    hunk_ref: hunk,
                }
            } else {
                match pane.layout {
                    DiffLayout::Unified => {
                        let old_count = hunk.old_lines.len();
                        let offset = local - 1;
                        if offset < old_count {
                            DiffRow::Old {
                                line_no: hunk.old_start + offset + 1,
                                text: &hunk.old_lines[offset],
                            }
                        } else {
                            let new_offset = offset - old_count;
                            DiffRow::New {
                                line_no: hunk.new_start + new_offset + 1,
                                text: &hunk.new_lines[new_offset],
                            }
                        }
                    }
                    DiffLayout::SideBySide => {
                        let offset = local - 1;
                        let old = hunk
                            .old_lines
                            .get(offset)
                            .map(|line| (hunk.old_start + offset + 1, line.as_str()));
                        let new = hunk
                            .new_lines
                            .get(offset)
                            .map(|line| (hunk.new_start + offset + 1, line.as_str()));
                        DiffRow::Split { old, new }
                    }
                }
            };
            rows.push(row);
        }
    }

    for (row_offset, row) in rows.iter().enumerate() {
        let y = content_body.y + row_offset as u16;
        match row {
            DiffRow::Header { hunk, hunk_ref } => {
                let is_selected = *hunk == selected;
                let bg = theme.bg_panel;
                fill(
                    buffer,
                    Rect::new(content_body.x, y, content_body.width, 1),
                    Style::default().bg(bg),
                );
                let prefix = if is_selected { "▎ " } else { "  " };
                let text = format!("{prefix}{}  hunk {}", hunk_ref.header(), *hunk + 1);
                draw_text(
                    buffer,
                    content_body.x,
                    y,
                    &truncate_display(&text, content_body.width as usize),
                    content_body.right(),
                    Style::default()
                        .fg(if is_selected {
                            theme.accent_amber
                        } else {
                            theme.fg_muted
                        })
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                );
            }
            DiffRow::Old { line_no, text } => {
                let bg = theme.diff_removed_bg;
                fill(
                    buffer,
                    Rect::new(content_body.x, y, content_body.width, 1),
                    Style::default().bg(bg),
                );
                let line = format!("- {line_no:>4} │ {text}");
                draw_text(
                    buffer,
                    content_body.x,
                    y,
                    &truncate_display(&line, content_body.width as usize),
                    content_body.right(),
                    Style::default()
                        .fg(theme.diff_removed_fg)
                        .bg(bg)
                        .add_modifier(Modifier::CROSSED_OUT),
                );
            }
            DiffRow::New { line_no, text } => {
                let bg = theme.diff_added_bg;
                fill(
                    buffer,
                    Rect::new(content_body.x, y, content_body.width, 1),
                    Style::default().bg(bg),
                );
                let line = format!("+ {line_no:>4} │ {text}");
                draw_text(
                    buffer,
                    content_body.x,
                    y,
                    &truncate_display(&line, content_body.width as usize),
                    content_body.right(),
                    Style::default().fg(theme.fg_bright).bg(bg),
                );
            }
            DiffRow::Split { old, new } => {
                let left_width = content_body.width.saturating_sub(1) / 2;
                let sep_x = content_body.x.saturating_add(left_width);
                let right_x = sep_x.saturating_add(1);
                let right_width = content_body.right().saturating_sub(right_x);
                fill(
                    buffer,
                    Rect::new(content_body.x, y, left_width, 1),
                    Style::default().bg(theme.diff_removed_bg),
                );
                fill(
                    buffer,
                    Rect::new(sep_x, y, 1, 1),
                    Style::default().fg(theme.border_normal).bg(theme.bg_editor),
                );
                draw_text(
                    buffer,
                    sep_x,
                    y,
                    "│",
                    content_body.right(),
                    Style::default().fg(theme.border_normal).bg(theme.bg_editor),
                );
                fill(
                    buffer,
                    Rect::new(right_x, y, right_width, 1),
                    Style::default().bg(theme.diff_added_bg),
                );
                if let Some((line_no, text)) = old {
                    let line = format!("- {line_no:>4} {text}");
                    draw_text(
                        buffer,
                        content_body.x,
                        y,
                        &truncate_display(&line, left_width as usize),
                        sep_x,
                        Style::default()
                            .fg(theme.diff_removed_fg)
                            .bg(theme.diff_removed_bg),
                    );
                }
                if let Some((line_no, text)) = new {
                    let line = format!("+ {line_no:>4} {text}");
                    draw_text(
                        buffer,
                        right_x,
                        y,
                        &truncate_display(&line, right_width as usize),
                        content_body.right(),
                        Style::default().fg(theme.fg_bright).bg(theme.diff_added_bg),
                    );
                }
            }
        }
    }

    if has_scrollbar {
        render_scrollbar(
            buffer,
            body.right() - 1,
            body.y,
            body.height,
            total_rows,
            height,
            scroll,
            theme.bg_editor,
            theme,
        );
    }
}

enum InlineRow<'a> {
    Doc {
        line: usize,
        hunk: Option<usize>,
        selected: bool,
    },
    Deleted {
        old_line_no: usize,
        text: &'a str,
        selected: bool,
    },
}

#[allow(clippy::too_many_arguments)]
fn draw_clipped_line(
    buffer: &mut Buffer,
    text: &str,
    x: u16,
    y: u16,
    width: u16,
    scroll_left: usize,
    tab_width: usize,
    style: Style,
) {
    if width == 0 {
        return;
    }
    for unit in visual_units(text, tab_width) {
        let cell_start = unit.cell_start;
        let cell_end = unit.cell_start + unit.width;
        if cell_end <= scroll_left || cell_start < scroll_left {
            continue;
        }
        let relative = cell_start - scroll_left;
        if relative >= width as usize {
            break;
        }
        let draw_x = x + relative as u16;
        let max_width = width.saturating_sub(relative as u16) as usize;
        draw_styled_text(buffer, draw_x, y, unit.text.as_ref(), max_width, style);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_inline_document(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    view: &View<'_>,
    tab: &EditorTabView<'_>,
    hunks: &[Hunk],
    selected_hunk: usize,
    cursor: &mut Option<(u16, u16)>,
    syntax: Option<&kurode_syntax::LineHighlights>,
    find: Option<&crate::render::FindBarView<'_>>,
    diagnostics: &[DiagnosticView],
    focused: bool,
) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 || hunks.is_empty() {
        return None;
    }
    let mut cursor_anchor = None;
    let diagnostics_by_line = best_diagnostics_by_line(diagnostics);
    let document = tab.document;
    let text_buffer = document.buffer();
    let line_count = text_buffer.len_lines();
    let selected_hunk = selected_hunk.min(hunks.len().saturating_sub(1));
    let cursor_pos = text_buffer.cursor();
    let selection = text_buffer.selection();
    let tab_width = view.config.editor.tab_size as usize;
    let modal_open = crate::render::modal_overlay_open(view);
    let suppress_cursor = modal_open
        || view
            .code_intel
            .as_ref()
            .is_some_and(crate::render::CodeIntelView::suppresses_editor_cursor);
    let live_cursor_allowed = focused && !suppress_cursor;

    enum InlineSegment<'a> {
        Docs {
            start_line: usize,
            count: usize,
            hunk: Option<usize>,
            selected: bool,
        },
        Deleted {
            hunk: &'a Hunk,
            selected: bool,
        },
    }
    impl InlineSegment<'_> {
        fn len(&self) -> usize {
            match self {
                Self::Docs { count, .. } => *count,
                Self::Deleted { hunk, .. } => hunk.old_lines.len(),
            }
        }
    }

    // Build a compact segment table (one entry per doc gap / hunk) instead of
    // materializing one row per document line on every frame.
    let mut segments: Vec<InlineSegment<'_>> = Vec::new();
    let mut line = 0usize;
    for (hunk_index, hunk) in hunks.iter().enumerate() {
        let selected = hunk_index == selected_hunk;
        let gap_end = hunk.new_start.min(line_count);
        if gap_end > line {
            segments.push(InlineSegment::Docs {
                start_line: line,
                count: gap_end - line,
                hunk: None,
                selected: false,
            });
        }
        if !hunk.old_lines.is_empty() {
            segments.push(InlineSegment::Deleted { hunk, selected });
        }
        let new_start = hunk.new_start.min(line_count);
        let new_end = hunk.new_start.saturating_add(hunk.new_len).min(line_count);
        if new_end > new_start {
            segments.push(InlineSegment::Docs {
                start_line: new_start,
                count: new_end - new_start,
                hunk: Some(hunk_index),
                selected,
            });
        }
        line = line.max(new_end).max(new_start);
    }
    if line < line_count {
        segments.push(InlineSegment::Docs {
            start_line: line,
            count: line_count - line,
            hunk: None,
            selected: false,
        });
    }
    let seg_starts: Vec<usize> = {
        let mut starts = Vec::with_capacity(segments.len() + 1);
        let mut total = 0usize;
        for segment in &segments {
            starts.push(total);
            total += segment.len();
        }
        starts.push(total);
        starts
    };
    let total_rows = *seg_starts.last().unwrap_or(&0);

    let scroll_top = tab.scroll_top;
    let scroll_left = tab.scroll_left;
    let mut start_row = total_rows;
    for (index, segment) in segments.iter().enumerate() {
        if let InlineSegment::Docs {
            start_line, count, ..
        } = segment
            && *count > 0
            && *start_line + *count > scroll_top
        {
            let offset = scroll_top
                .saturating_sub(*start_line)
                .min(count.saturating_sub(1));
            start_row = seg_starts[index] + offset;
            break;
        }
    }
    // Include virtual deletions that precede the first visible document line,
    // but never let a huge deletion block push every real code line off-screen.
    let max_back = area.height.saturating_sub(1) as usize;
    let mut walked = 0;
    while start_row > 0 && walked < max_back && !segments.is_empty() {
        let prev_row = start_row - 1;
        let seg_index = seg_starts[..segments.len()]
            .partition_point(|start| *start <= prev_row)
            .saturating_sub(1);
        if !matches!(segments[seg_index], InlineSegment::Deleted { .. }) {
            break;
        }
        start_row = prev_row;
        walked += 1;
    }

    let mut visible_rows: Vec<InlineRow<'_>> = Vec::with_capacity(area.height as usize);
    let mut seg_start = 0usize;
    for segment in &segments {
        if visible_rows.len() >= area.height as usize {
            break;
        }
        let seg_len = segment.len();
        let seg_end = seg_start + seg_len;
        if start_row < seg_end {
            let mut local = start_row.saturating_sub(seg_start);
            while local < seg_len && visible_rows.len() < area.height as usize {
                visible_rows.push(match segment {
                    InlineSegment::Docs {
                        start_line,
                        hunk,
                        selected,
                        ..
                    } => InlineRow::Doc {
                        line: start_line + local,
                        hunk: *hunk,
                        selected: *selected,
                    },
                    InlineSegment::Deleted { hunk, selected } => InlineRow::Deleted {
                        old_line_no: hunk.old_start + local + 1,
                        text: hunk.old_lines[local].as_str(),
                        selected: *selected,
                    },
                });
                local += 1;
            }
        }
        seg_start = seg_end;
    }

    let max_old = hunks
        .iter()
        .filter_map(|hunk| hunk.old_start.checked_add(hunk.old_len))
        .max()
        .unwrap_or(0);
    let digits = line_count.max(max_old).max(1).to_string().len();
    let gutter_width = (digits as u16 + 3).min(area.width);
    let content_x = area.x.saturating_add(gutter_width);
    let content_width = area.right().saturating_sub(content_x);

    for (row_offset, row) in visible_rows.iter().enumerate() {
        let y = area.y + row_offset as u16;
        match row {
            InlineRow::Deleted {
                old_line_no,
                text,
                selected,
            } => {
                let bg = theme.diff_removed_bg;
                fill(
                    buffer,
                    Rect::new(area.x, y, gutter_width, 1),
                    Style::default().bg(bg),
                );
                fill(
                    buffer,
                    Rect::new(content_x, y, content_width, 1),
                    Style::default().bg(bg),
                );
                let marker = if *selected { "▎" } else { "-" };
                draw_text(
                    buffer,
                    area.x,
                    y,
                    marker,
                    area.x.saturating_add(gutter_width),
                    Style::default()
                        .fg(if *selected {
                            theme.accent_amber
                        } else {
                            theme.diff_removed_fg
                        })
                        .bg(bg),
                );
                let number = old_line_no.to_string();
                let number_width = UnicodeWidthStr::width(number.as_str()) as u16;
                let number_x = area
                    .x
                    .saturating_add(1)
                    .saturating_add((digits as u16).saturating_sub(number_width));
                draw_text(
                    buffer,
                    number_x,
                    y,
                    &number,
                    area.x.saturating_add(gutter_width),
                    Style::default().fg(theme.diff_removed_fg).bg(bg),
                );
                if gutter_width > 0 {
                    draw_text(
                        buffer,
                        area.x.saturating_add(gutter_width).saturating_sub(1),
                        y,
                        "│",
                        area.right(),
                        Style::default().fg(theme.border_normal).bg(bg),
                    );
                }
                draw_clipped_line(
                    buffer,
                    text,
                    content_x,
                    y,
                    content_width,
                    scroll_left,
                    tab_width,
                    Style::default()
                        .fg(theme.diff_removed_fg)
                        .bg(bg)
                        .add_modifier(Modifier::CROSSED_OUT),
                );
            }
            InlineRow::Doc {
                line: doc_line,
                hunk,
                selected,
            } => {
                let active_line = *doc_line == cursor_pos.line;
                let bg = if hunk.is_some() {
                    theme.diff_added_bg
                } else if active_line && focused {
                    theme.bg_hover
                } else {
                    theme.bg_editor
                };
                fill(
                    buffer,
                    Rect::new(area.x, y, gutter_width, 1),
                    Style::default().bg(bg),
                );
                fill(
                    buffer,
                    Rect::new(content_x, y, content_width, 1),
                    Style::default().bg(bg),
                );
                let marker = if *selected && hunk.is_some() {
                    Some(("▎", theme.accent_amber))
                } else if hunk.is_some() {
                    Some(("+", theme.diff_added_fg))
                } else if active_line && focused {
                    Some(("▎", theme.fg_accent))
                } else {
                    None
                };
                if let Some((glyph, color)) = marker {
                    draw_text(
                        buffer,
                        area.x,
                        y,
                        glyph,
                        area.x.saturating_add(gutter_width),
                        Style::default().fg(color).bg(bg),
                    );
                }
                let number = match view.config.editor.line_numbers {
                    LineNumberMode::Absolute => (doc_line + 1).to_string(),
                    LineNumberMode::Relative => {
                        if *doc_line == cursor_pos.line {
                            (doc_line + 1).to_string()
                        } else {
                            doc_line.abs_diff(cursor_pos.line).to_string()
                        }
                    }
                };
                let number_width = UnicodeWidthStr::width(number.as_str()) as u16;
                let number_x = area
                    .x
                    .saturating_add(1)
                    .saturating_add((digits as u16).saturating_sub(number_width));
                draw_text(
                    buffer,
                    number_x,
                    y,
                    &number,
                    area.x.saturating_add(gutter_width),
                    Style::default()
                        .fg(if active_line {
                            theme.fg_bright
                        } else {
                            theme.fg_muted
                        })
                        .bg(bg),
                );
                let line_diagnostic = diagnostics_by_line.get(doc_line).copied();
                if gutter_width > 0 {
                    let separator_x = area.x.saturating_add(gutter_width).saturating_sub(1);
                    if let Some(diagnostic) = line_diagnostic
                        && gutter_width >= digits as u16 + 3
                    {
                        draw_gutter_diagnostic(
                            buffer,
                            separator_x.saturating_sub(1),
                            y,
                            bg,
                            theme,
                            diagnostic.severity,
                        );
                    }
                    draw_text(
                        buffer,
                        separator_x,
                        y,
                        "│",
                        area.right(),
                        Style::default().fg(theme.border_normal).bg(bg),
                    );
                }
                render_document_line(
                    buffer,
                    text_buffer,
                    *doc_line,
                    content_x,
                    y,
                    content_width,
                    scroll_left,
                    tab_width,
                    selection,
                    active_line && !suppress_cursor,
                    active_line && live_cursor_allowed,
                    bg,
                    theme,
                    cursor,
                    syntax,
                    find,
                );
                if active_line
                    && let Some(x) = cursor_cell_x(
                        text_buffer,
                        *doc_line,
                        content_x,
                        content_width,
                        scroll_left,
                        tab_width,
                    )
                {
                    cursor_anchor = Some((x, y));
                }
                if let Some(diagnostic) = line_diagnostic {
                    draw_line_diagnostic_summary(
                        buffer,
                        text_buffer,
                        *doc_line,
                        content_x,
                        y,
                        content_width,
                        scroll_left,
                        tab_width,
                        bg,
                        theme,
                        diagnostic,
                    );
                }
            }
        }
    }
    cursor_anchor
}

pub(crate) fn render_gutter_markers(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    view: &View<'_>,
    tab: &EditorTabView<'_>,
    hunks: &[Hunk],
) {
    if area.width == 0 || area.height == 0 || hunks.is_empty() {
        return;
    }
    let line_count = tab.document.line_count();
    if line_count == 0 {
        return;
    }
    let cursor = tab.document.cursor();
    let visible_start = tab.scroll_top;
    let visible_end = visible_start.saturating_add(area.height as usize);
    let mut markers: BTreeMap<usize, Color> = BTreeMap::new();
    for hunk in hunks {
        if hunk.is_insertion() {
            let end = hunk.new_start.saturating_add(hunk.new_len);
            if end <= visible_start || hunk.new_start >= visible_end {
                continue;
            }
            let start = hunk.new_start.max(visible_start);
            let end = end.min(visible_end);
            for line in start..end {
                markers.insert(line, theme.diff_added_fg);
            }
        } else if hunk.is_deletion() {
            let line = hunk.new_start.min(line_count.saturating_sub(1));
            if line < visible_start || line >= visible_end {
                continue;
            }
            markers.insert(line, theme.diff_removed_fg);
        } else {
            let end = hunk.new_start.saturating_add(hunk.new_len);
            if end <= visible_start || hunk.new_start >= visible_end {
                continue;
            }
            let start = hunk.new_start.max(visible_start);
            let end = end.min(visible_end);
            for line in start..end {
                markers.insert(line, theme.accent_blue);
            }
        }
    }
    for (line, color) in markers {
        if line < visible_start {
            continue;
        }
        let row = line - visible_start;
        if row >= area.height as usize {
            break;
        }
        let y = area.y + row as u16;
        let bg = if line == cursor.line && view.focus == Focus::Editor {
            theme.bg_hover
        } else {
            theme.bg_editor
        };
        draw_text(
            buffer,
            area.x,
            y,
            "▎",
            area.x.saturating_add(1),
            Style::default().fg(color).bg(bg),
        );
    }
}
