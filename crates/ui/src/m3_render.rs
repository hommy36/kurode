//! M3 widgets: find/replace bar, fuzzy picker palette, global search panel and
//! small helpers shared by the editor renderer.

use kurode_syntax::SyntaxToken;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::render::{
    FindBarView, GlobalSearchView, HitMap, HitTarget, PaletteView, clear_rect, draw_box,
    draw_styled_text, draw_text, fill, truncate_display,
};
use crate::theme::Theme;

pub(crate) fn syntax_color(token: SyntaxToken, theme: &Theme) -> Color {
    match token {
        SyntaxToken::Keyword => theme.syn_keyword,
        SyntaxToken::String => theme.syn_string,
        SyntaxToken::Comment => theme.syn_comment,
        SyntaxToken::Type => theme.syn_type,
        SyntaxToken::Function => theme.syn_function,
        SyntaxToken::Number => theme.syn_number,
        SyntaxToken::Operator => theme.syn_operator,
        SyntaxToken::Constant => theme.syn_constant,
        SyntaxToken::Property => theme.syn_property,
        SyntaxToken::Variable => theme.syn_variable,
        SyntaxToken::Attribute => theme.syn_attribute,
        SyntaxToken::Heading => theme.syn_heading,
        SyntaxToken::Punctuation => theme.fg_muted,
        SyntaxToken::Literal => theme.syn_string,
    }
}

/// A find match clipped to one rendered line, in char columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineFindSpan {
    pub start_char: usize,
    pub end_char: usize,
    pub current: bool,
}

/// Matches are produced in document order by the find engine, so the first
/// candidate on `line_index` can be found with a binary search over match end
/// lines instead of scanning every match for every visible line.
pub(crate) fn line_find_spans(
    find: Option<&FindBarView<'_>>,
    line_index: usize,
) -> Vec<LineFindSpan> {
    let Some(find) = find else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    let start_index = find
        .matches
        .partition_point(|matched| matched.end.line < line_index);
    for (offset, matched) in find.matches[start_index..].iter().enumerate() {
        if matched.start.line > line_index {
            break;
        }
        if matched.end.line < line_index {
            continue;
        }
        let index = start_index + offset;
        let start_char = if line_index == matched.start.line {
            matched.start.col
        } else {
            0
        };
        let end_char = if line_index == matched.end.line {
            matched.end.col
        } else {
            usize::MAX
        };
        if start_char >= end_char {
            continue;
        }
        spans.push(LineFindSpan {
            start_char,
            end_char,
            current: find.current == Some(index),
        });
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn draw_highlighted(
    buffer: &mut Buffer,
    mut x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    indices: &[usize],
    base: Style,
    highlight: Style,
) -> u16 {
    for (index, ch) in text.chars().enumerate() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if width == 0 {
            continue;
        }
        if x.saturating_add(width) > max_x {
            break;
        }
        let mut encoded = [0u8; 4];
        let symbol = ch.encode_utf8(&mut encoded);
        let style = if indices.binary_search(&index).is_ok() {
            highlight
        } else {
            base
        };
        draw_styled_text(buffer, x, y, symbol, width as usize, style);
        x = x.saturating_add(width);
    }
    x
}

struct BarButton<'a> {
    label: &'a str,
    target: HitTarget,
    active: bool,
}

#[derive(Clone, Copy)]
enum FindButtonSet {
    Full,
    Compact,
    Medium,
    Minimal,
    Tiny,
    None,
}

#[derive(Clone, Copy)]
enum ReplaceButtonSet {
    Full,
    Compact,
    Minimal,
    None,
}

fn find_buttons<'a>(find: &'a FindBarView<'_>, set: FindButtonSet) -> Vec<BarButton<'a>> {
    let case_label = if find.case_sensitive { "•Aa" } else { "Aa" };
    let regex_label = if find.regex { "•.*" } else { ".*" };
    let case = BarButton {
        label: case_label,
        target: HitTarget::FindToggleCase,
        active: find.case_sensitive,
    };
    let regex = BarButton {
        label: regex_label,
        target: HitTarget::FindToggleRegex,
        active: find.regex,
    };
    let button = |label: &'a str, target: HitTarget| BarButton {
        label,
        target,
        active: false,
    };
    match set {
        FindButtonSet::Full => vec![
            case,
            regex,
            button("Prev", HitTarget::FindPrev),
            button("Next", HitTarget::FindNext),
            button("Close", HitTarget::FindClose),
        ],
        FindButtonSet::Compact => vec![
            case,
            regex,
            button("‹", HitTarget::FindPrev),
            button("›", HitTarget::FindNext),
            button("✕", HitTarget::FindClose),
        ],
        FindButtonSet::Medium => vec![case, regex, button("✕", HitTarget::FindClose)],
        FindButtonSet::Minimal => vec![case, button("✕", HitTarget::FindClose)],
        FindButtonSet::Tiny => vec![button("✕", HitTarget::FindClose)],
        FindButtonSet::None => Vec::new(),
    }
}

fn replace_buttons(set: ReplaceButtonSet) -> Vec<BarButton<'static>> {
    let button = |label: &'static str, target: HitTarget| BarButton {
        label,
        target,
        active: false,
    };
    match set {
        ReplaceButtonSet::Full => vec![
            button("Replace", HitTarget::FindReplace),
            button("Replace All", HitTarget::FindReplaceAll),
        ],
        ReplaceButtonSet::Compact => vec![
            button("Rep", HitTarget::FindReplace),
            button("All", HitTarget::FindReplaceAll),
        ],
        ReplaceButtonSet::Minimal => vec![button("All", HitTarget::FindReplaceAll)],
        ReplaceButtonSet::None => Vec::new(),
    }
}

fn controls_width(count_text: &str, show_count: bool, buttons: &[BarButton<'_>]) -> u16 {
    let mut width = if show_count {
        UnicodeWidthStr::width(count_text) as u16
    } else {
        0
    };
    for button in buttons {
        width = width.saturating_add(UnicodeWidthStr::width(button.label) as u16 + 3);
    }
    width
}

const MIN_FIND_FIELD_WIDTH: u16 = 6;

/// Render the find/replace bar starting at `rect.y`. Returns the number of
/// rows consumed (1 in find mode, 2 in replace mode).
pub(crate) fn render_find_bar(
    buffer: &mut Buffer,
    rect: Rect,
    theme: &Theme,
    find: &FindBarView<'_>,
    hits: &mut HitMap,
) -> u16 {
    let rows: u16 = if find.replace_mode { 2 } else { 1 };
    if rect.width == 0 || rect.height == 0 {
        return rows;
    }
    let bg = theme.bg_panel;
    let field_focused_bg = theme.bg_editor;
    let count = find.matches.len();
    let count_text = match find.error {
        Some(error) => format!(" {error} "),
        None => match find.current {
            Some(current) if count > 0 => format!(" {}/{} ", current + 1, count),
            _ => format!(" 0/{count} "),
        },
    };
    let count_style = if find.error.is_some() {
        Style::default()
            .fg(theme.accent_red)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.fg_muted).bg(bg)
    };

    // Row 0: query input + toggles + navigation.
    fill(
        buffer,
        Rect::new(rect.x, rect.y, rect.width, 1),
        Style::default().bg(bg),
    );
    buffer.cell_mut((rect.x, rect.y)).map(|cell| {
        cell.set_symbol("▎")
            .set_style(Style::default().fg(theme.accent_amber).bg(bg))
    });
    let right = rect.right().saturating_sub(1);
    let query_left = rect.x.saturating_add(2);
    let candidates = [
        (true, true, FindButtonSet::Full),
        (false, false, FindButtonSet::Compact),
        (false, false, FindButtonSet::Medium),
        (false, false, FindButtonSet::Minimal),
        (false, false, FindButtonSet::Tiny),
        (false, false, FindButtonSet::None),
    ];
    let mut label = "";
    let mut show_count = false;
    let mut buttons = Vec::new();
    let mut controls_total_width = 0u16;
    for (show_label, candidate_count, set) in candidates {
        let candidate_label = if show_label { "Find " } else { "" };
        let label_width = UnicodeWidthStr::width(candidate_label) as u16;
        let candidate_buttons = find_buttons(find, set);
        let candidate_width = controls_width(&count_text, candidate_count, &candidate_buttons);
        let needed = 3u16
            .saturating_add(label_width)
            .saturating_add(candidate_width)
            .saturating_add(MIN_FIND_FIELD_WIDTH);
        if rect.width >= needed {
            label = candidate_label;
            show_count = candidate_count;
            buttons = candidate_buttons;
            controls_total_width = candidate_width;
            break;
        }
        if matches!(set, FindButtonSet::None) {
            label = candidate_label;
            show_count = candidate_count;
            buttons = candidate_buttons;
            controls_total_width = candidate_width;
        }
    }
    let controls_start = if controls_total_width == 0 {
        right
    } else {
        right
            .saturating_sub(controls_total_width.saturating_sub(1))
            .max(query_left)
    };
    let label_width = UnicodeWidthStr::width(label) as u16;
    let query_x = query_left.saturating_add(label_width);
    let query_max = if controls_total_width == 0 {
        right
    } else {
        controls_start.saturating_sub(1)
    };
    draw_text(
        buffer,
        query_left,
        rect.y,
        label,
        query_max,
        Style::default().fg(theme.fg_muted).bg(bg),
    );
    let query_style = Style::default()
        .fg(if find.query_focused {
            theme.fg_bright
        } else {
            theme.fg_primary
        })
        .bg(if find.query_focused {
            field_focused_bg
        } else {
            bg
        });
    let query_room = query_max.saturating_sub(query_x) as usize;
    let display_query = truncate_display(find.query, query_room);
    draw_text(
        buffer,
        query_x,
        rect.y,
        &display_query,
        query_max,
        query_style,
    );
    let query_end = query_x.saturating_add(UnicodeWidthStr::width(display_query.as_str()) as u16);
    if find.query_focused && query_end < query_max {
        draw_text(
            buffer,
            query_end,
            rect.y,
            "▏",
            query_max,
            Style::default().fg(theme.fg_accent).bg(bg),
        );
    }
    if controls_start > query_left {
        hits.push(
            HitTarget::FindFieldQuery,
            Rect::new(
                query_left,
                rect.y,
                controls_start.saturating_sub(query_left),
                1,
            ),
        );
    }
    draw_controls(
        buffer,
        rect.y,
        right,
        controls_start,
        if show_count { &count_text } else { "" },
        count_style,
        &buttons,
        hits,
        theme,
        bg,
    );

    // Row 1: replacement input + Replace / Replace All.
    if find.replace_mode && rect.height >= 2 {
        let y = rect.y.saturating_add(1);
        fill(
            buffer,
            Rect::new(rect.x, y, rect.width, 1),
            Style::default().bg(bg),
        );
        let right = rect.right().saturating_sub(1);
        let query_left = rect.x.saturating_add(2);
        let candidates = [
            (true, ReplaceButtonSet::Full),
            (false, ReplaceButtonSet::Compact),
            (false, ReplaceButtonSet::Minimal),
            (false, ReplaceButtonSet::None),
        ];
        let mut label = "";
        let mut buttons = Vec::new();
        let mut controls_total_width = 0u16;
        for (show_label, set) in candidates {
            let candidate_label = if show_label { "Repl " } else { "" };
            let label_width = UnicodeWidthStr::width(candidate_label) as u16;
            let candidate_buttons = replace_buttons(set);
            let candidate_width = controls_width("", false, &candidate_buttons);
            let needed = 3u16
                .saturating_add(label_width)
                .saturating_add(candidate_width)
                .saturating_add(MIN_FIND_FIELD_WIDTH);
            if rect.width >= needed {
                label = candidate_label;
                buttons = candidate_buttons;
                controls_total_width = candidate_width;
                break;
            }
            if matches!(set, ReplaceButtonSet::None) {
                label = candidate_label;
                buttons = candidate_buttons;
                controls_total_width = candidate_width;
            }
        }
        let controls_start = if controls_total_width == 0 {
            right
        } else {
            right
                .saturating_sub(controls_total_width.saturating_sub(1))
                .max(query_left)
        };
        let label_width = UnicodeWidthStr::width(label) as u16;
        let input_x = query_left.saturating_add(label_width);
        let input_max = if controls_total_width == 0 {
            right
        } else {
            controls_start.saturating_sub(1)
        };
        draw_text(
            buffer,
            query_left,
            y,
            label,
            input_max,
            Style::default().fg(theme.fg_muted).bg(bg),
        );
        let input_style = Style::default()
            .fg(if find.replace_focused {
                theme.fg_bright
            } else {
                theme.fg_primary
            })
            .bg(if find.replace_focused {
                field_focused_bg
            } else {
                bg
            });
        let room = input_max.saturating_sub(input_x) as usize;
        let display_replacement = truncate_display(find.replacement, room);
        draw_text(
            buffer,
            input_x,
            y,
            &display_replacement,
            input_max,
            input_style,
        );
        let input_end =
            input_x.saturating_add(UnicodeWidthStr::width(display_replacement.as_str()) as u16);
        if find.replace_focused && input_end < input_max {
            draw_text(
                buffer,
                input_end,
                y,
                "▏",
                input_max,
                Style::default().fg(theme.fg_accent).bg(bg),
            );
        }
        if controls_start > query_left {
            hits.push(
                HitTarget::FindFieldReplace,
                Rect::new(query_left, y, controls_start.saturating_sub(query_left), 1),
            );
        }
        draw_controls(
            buffer,
            y,
            right,
            controls_start,
            "",
            count_style,
            &buttons,
            hits,
            theme,
            bg,
        );
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn draw_controls(
    buffer: &mut Buffer,
    y: u16,
    right: u16,
    controls_start: u16,
    count_text: &str,
    count_style: Style,
    buttons: &[BarButton<'_>],
    hits: &mut HitMap,
    theme: &Theme,
    bg: Color,
) {
    let count_width = UnicodeWidthStr::width(count_text) as u16;
    let mut x = controls_start;
    if !count_text.is_empty() {
        let truncated = truncate_display(
            count_text,
            right.saturating_sub(x).min(count_width) as usize,
        );
        draw_text(buffer, x, y, &truncated, right, count_style);
        x = x.saturating_add(count_width);
    }
    for button in buttons {
        if x >= right {
            break;
        }
        let text = format!("[{}]", button.label);
        let width = UnicodeWidthStr::width(text.as_str()) as u16;
        if x.saturating_add(width) > right {
            break;
        }
        let fg = if button.active {
            theme.accent_green
        } else {
            theme.fg_accent
        };
        draw_text(
            buffer,
            x,
            y,
            &text,
            right,
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
        );
        hits.push(button.target, Rect::new(x, y, width, 1));
        x = x.saturating_add(width).saturating_add(1);
    }
}

fn popup_rect(
    area: Rect,
    desired_width: u16,
    desired_height: u16,
    min_height: u16,
) -> Option<Rect> {
    if area.width < 12 || area.height < min_height.saturating_add(1) {
        return None;
    }
    let width = desired_width.min(area.width.saturating_sub(2)).max(8);
    let height = desired_height
        .min(area.height.saturating_sub(2))
        .max(min_height);
    if width < 8 || height < min_height {
        return None;
    }
    Some(Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    ))
}

fn divider(buffer: &mut Buffer, popup: Rect, y: u16, theme: &Theme) {
    if popup.width < 2 {
        return;
    }
    let style = Style::default().fg(theme.border_normal).bg(theme.bg_panel);
    let cap = Style::default().fg(theme.border_focused).bg(theme.bg_panel);
    if let Some(cell) = buffer.cell_mut((popup.x, y)) {
        cell.set_symbol("├").set_style(cap);
    }
    for x in popup.x + 1..popup.right().saturating_sub(1) {
        if let Some(cell) = buffer.cell_mut((x, y)) {
            cell.set_symbol("─").set_style(style);
        }
    }
    if let Some(cell) = buffer.cell_mut((popup.right().saturating_sub(1), y)) {
        cell.set_symbol("┤").set_style(cap);
    }
}

/// Render the Command Palette / Quick Open input popup.
pub(crate) fn render_palette(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    palette: &PaletteView<'_>,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    hits.push(HitTarget::OverlayBackdrop, area);
    let desired_height = (palette.items.len() as u16).saturating_add(6).clamp(8, 24);
    let Some(popup) = popup_rect(area, 88, desired_height, 7) else {
        return;
    };
    clear_rect(
        buffer,
        popup,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, popup, theme.border_focused, theme.bg_panel);
    hits.push(HitTarget::OverlayPanel, popup);

    let title = palette.title;
    draw_text(
        buffer,
        popup.x + 2,
        popup.y + 1,
        title,
        popup.right().saturating_sub(2),
        Style::default()
            .fg(theme.fg_bright)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    if let Some(status) = palette.status {
        let width = UnicodeWidthStr::width(status) as u16;
        let sx = popup
            .right()
            .saturating_sub(2)
            .saturating_sub(width)
            .max(popup.x + 2);
        draw_text(
            buffer,
            sx,
            popup.y + 1,
            status,
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    }

    // Query input line.
    let input_y = popup.y + 2;
    fill(
        buffer,
        Rect::new(popup.x + 1, input_y, popup.width.saturating_sub(2), 1),
        Style::default().bg(theme.bg_panel),
    );
    let query_text = format!("> {}▏", palette.query);
    draw_text(
        buffer,
        popup.x + 2,
        input_y,
        &truncate_display(&query_text, popup.width.saturating_sub(4) as usize),
        popup.right().saturating_sub(1),
        Style::default()
            .fg(theme.fg_bright)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    divider(buffer, popup, popup.y + 3, theme);

    let list_top = popup.y + 4;
    let footer_y = popup.bottom().saturating_sub(2);
    let visible_rows = footer_y.saturating_sub(list_top) as usize;
    if palette.items.is_empty() {
        let message = palette.status.unwrap_or("No matches");
        let message = truncate_display(message, popup.width.saturating_sub(4) as usize);
        let width = UnicodeWidthStr::width(message.as_str()) as u16;
        let x = popup.x + popup.width.saturating_sub(width) / 2;
        draw_text(
            buffer,
            x,
            list_top + 1.min(visible_rows.saturating_sub(1) as u16),
            &message,
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    } else if visible_rows > 0 {
        let selected = palette.selected.min(palette.items.len() - 1);
        let start = if palette.items.len() <= visible_rows {
            0
        } else {
            selected
                .saturating_sub(visible_rows.saturating_sub(1).min(4))
                .min(palette.items.len() - visible_rows)
        };
        for (row, index) in (start..palette.items.len()).take(visible_rows).enumerate() {
            let item = &palette.items[index];
            let y = list_top + row as u16;
            let row_rect = Rect::new(popup.x + 1, y, popup.width.saturating_sub(2), 1);
            let is_selected = index == selected;
            let bg = if is_selected {
                theme.bg_selection
            } else {
                theme.bg_panel
            };
            fill(
                buffer,
                row_rect,
                Style::default().bg(bg).fg(theme.fg_primary),
            );
            hits.push(HitTarget::PaletteItem { index }, row_rect);
            if is_selected {
                buffer.cell_mut((row_rect.x, y)).map(|cell| {
                    cell.set_symbol("▎")
                        .set_style(Style::default().fg(theme.fg_accent).bg(bg))
                });
            }
            let mut x = row_rect.x + 2;
            if !item.icon.is_empty() {
                draw_text(
                    buffer,
                    x,
                    y,
                    item.icon,
                    row_rect.right().saturating_sub(1),
                    Style::default().fg(theme.accent_purple).bg(bg),
                );
                x = x
                    .saturating_add(UnicodeWidthStr::width(item.icon) as u16)
                    .saturating_add(1);
            }
            let hint_width = UnicodeWidthStr::width(item.hint) as u16;
            let hint_x = row_rect
                .right()
                .saturating_sub(2)
                .saturating_sub(hint_width);
            let label_right = if item.hint.is_empty() || hint_x <= x {
                row_rect.right().saturating_sub(1)
            } else {
                hint_x.saturating_sub(1)
            };
            let base = Style::default()
                .fg(if is_selected {
                    theme.fg_bright
                } else {
                    theme.fg_primary
                })
                .bg(bg);
            let highlight = Style::default()
                .fg(theme.accent_amber)
                .bg(bg)
                .add_modifier(Modifier::BOLD);
            draw_highlighted(
                buffer,
                x,
                y,
                label_right,
                item.label,
                item.match_indices,
                base,
                highlight,
            );
            if !item.hint.is_empty() && hint_x > x && hint_x + hint_width < row_rect.right() {
                draw_text(
                    buffer,
                    hint_x,
                    y,
                    item.hint,
                    row_rect.right().saturating_sub(1),
                    Style::default().fg(theme.muted_on(bg)).bg(bg),
                );
            }
        }
    }

    if popup.height >= 3 {
        let footer = palette.footer;
        let footer = truncate_display(footer, popup.width.saturating_sub(4) as usize);
        let width = UnicodeWidthStr::width(footer.as_str()) as u16;
        let x = popup.x + popup.width.saturating_sub(width) / 2;
        draw_text(
            buffer,
            x,
            footer_y,
            &footer,
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    }
}

struct DisplayRow<'a> {
    header: Option<(&'a str, usize)>,
    hit: Option<(usize, &'a crate::render::SearchHitView<'a>)>,
}

/// Render the modal global search panel with grouped results.
pub(crate) fn render_global_search(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    search: &GlobalSearchView<'_>,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    hits.push(HitTarget::OverlayBackdrop, area);
    let Some(popup) = popup_rect(area, 100, 24, 8) else {
        return;
    };
    clear_rect(
        buffer,
        popup,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, popup, theme.border_focused, theme.bg_panel);
    hits.push(HitTarget::OverlayPanel, popup);

    draw_text(
        buffer,
        popup.x + 2,
        popup.y + 1,
        "Global Search",
        popup.right().saturating_sub(2),
        Style::default()
            .fg(theme.fg_bright)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    let right = popup.right().saturating_sub(1);
    let toggles = [
        (
            if search.case_sensitive { "•Aa" } else { "Aa" },
            HitTarget::SearchToggleCase,
            search.case_sensitive,
        ),
        (
            if search.regex { "•.*" } else { ".*" },
            HitTarget::SearchToggleRegex,
            search.regex,
        ),
    ];
    let mut toggle_width: u16 = 0;
    for (label, _, _) in &toggles {
        toggle_width = toggle_width.saturating_add(UnicodeWidthStr::width(*label) as u16 + 3);
    }

    let input_y = popup.y + 2;
    let query_max = right.saturating_sub(toggle_width).max(popup.x + 2);
    let query_text = format!("> {}▏", search.query);
    draw_text(
        buffer,
        popup.x + 2,
        input_y,
        &truncate_display(&query_text, query_max.saturating_sub(popup.x + 2) as usize),
        query_max,
        Style::default()
            .fg(theme.fg_bright)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    let mut x = right
        .saturating_sub(toggle_width.saturating_sub(1))
        .max(popup.x + 2);
    for (label, target, active) in toggles {
        let text = format!("[{label}]");
        let width = UnicodeWidthStr::width(text.as_str()) as u16;
        if x.saturating_add(width) > right {
            break;
        }
        draw_text(
            buffer,
            x,
            input_y,
            &text,
            right,
            Style::default()
                .fg(if active {
                    theme.accent_green
                } else {
                    theme.fg_accent
                })
                .bg(theme.bg_panel)
                .add_modifier(Modifier::BOLD),
        );
        hits.push(target, Rect::new(x, input_y, width, 1));
        x = x.saturating_add(width).saturating_add(1);
    }

    let status_y = popup.y + 3;
    draw_text(
        buffer,
        popup.x + 2,
        status_y,
        &truncate_display(search.status, popup.width.saturating_sub(4) as usize),
        popup.right().saturating_sub(1),
        Style::default()
            .fg(if search.loading {
                theme.accent_amber
            } else {
                theme.fg_muted
            })
            .bg(theme.bg_panel),
    );
    divider(buffer, popup, popup.y + 4, theme);

    let list_top = popup.y + 5;
    let footer_y = popup.bottom().saturating_sub(2);
    let visible_rows = footer_y.saturating_sub(list_top) as usize;

    let mut display_rows: Vec<DisplayRow<'_>> = Vec::new();
    let mut flat = 0usize;
    for file in search.files {
        display_rows.push(DisplayRow {
            header: Some((file.relative_path, file.matches.len())),
            hit: None,
        });
        for hit in file.matches {
            display_rows.push(DisplayRow {
                header: None,
                hit: Some((flat, hit)),
            });
            flat += 1;
        }
    }
    let selected_row = display_rows.iter().position(|row| {
        row.hit
            .is_some_and(|(index, _)| index == search.selected_match)
    });

    if display_rows.is_empty() {
        let message = if search.loading {
            "Searching..."
        } else if search.query.is_empty() {
            "Type a query to search the workspace"
        } else {
            "No matches"
        };
        let width = UnicodeWidthStr::width(message) as u16;
        let mx = popup.x + popup.width.saturating_sub(width) / 2;
        draw_text(
            buffer,
            mx,
            list_top + 1.min(visible_rows.saturating_sub(1) as u16),
            message,
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    } else if visible_rows > 0 {
        let scroll = match selected_row {
            Some(row) if display_rows.len() > visible_rows => row
                .saturating_sub(visible_rows / 2)
                .min(display_rows.len() - visible_rows),
            _ => 0,
        };
        for (offset, row) in display_rows
            .iter()
            .skip(scroll)
            .take(visible_rows)
            .enumerate()
        {
            let y = list_top + offset as u16;
            let row_rect = Rect::new(popup.x + 1, y, popup.width.saturating_sub(2), 1);
            if let Some((path, count)) = row.header {
                let bg = theme.bg_panel;
                fill(buffer, row_rect, Style::default().bg(bg));
                let text = format!("▾ {path} ({count})");
                draw_text(
                    buffer,
                    row_rect.x + 1,
                    y,
                    &truncate_display(&text, row_rect.width.saturating_sub(2) as usize),
                    row_rect.right().saturating_sub(1),
                    Style::default()
                        .fg(theme.fg_accent)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                );
            } else if let Some((flat_index, hit)) = row.hit {
                let selected = flat_index == search.selected_match;
                let bg = if selected {
                    theme.bg_selection
                } else {
                    theme.bg_panel
                };
                fill(
                    buffer,
                    row_rect,
                    Style::default().bg(bg).fg(theme.fg_primary),
                );
                hits.push(HitTarget::SearchResult { index: flat_index }, row_rect);
                if selected {
                    buffer.cell_mut((row_rect.x, y)).map(|cell| {
                        cell.set_symbol("▎")
                            .set_style(Style::default().fg(theme.fg_accent).bg(bg))
                    });
                }
                let location = format!("  {:>4}:{:<3} ", hit.line + 1, hit.column + 1);
                let location_width = UnicodeWidthStr::width(location.as_str()) as u16;
                draw_text(
                    buffer,
                    row_rect.x + 1,
                    y,
                    &location,
                    row_rect.right().saturating_sub(1),
                    Style::default().fg(theme.muted_on(bg)).bg(bg),
                );
                let text_x = row_rect.x + 1 + location_width;
                let base = Style::default()
                    .fg(if selected {
                        theme.fg_bright
                    } else {
                        theme.fg_primary
                    })
                    .bg(bg);
                let highlight = Style::default()
                    .fg(theme.contrast_text_color(theme.accent_amber))
                    .bg(theme.accent_amber)
                    .add_modifier(Modifier::BOLD);
                let mut draw_x = text_x;
                for (char_index, ch) in hit.text.chars().enumerate() {
                    let width = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
                    if width == 0 {
                        continue;
                    }
                    if draw_x.saturating_add(width) > row_rect.right().saturating_sub(1) {
                        break;
                    }
                    let in_span = hit
                        .spans
                        .iter()
                        .any(|(start, end)| char_index >= *start && char_index < *end);
                    let mut encoded = [0u8; 4];
                    let symbol = ch.encode_utf8(&mut encoded);
                    draw_styled_text(
                        buffer,
                        draw_x,
                        y,
                        symbol,
                        width as usize,
                        if in_span { highlight } else { base },
                    );
                    draw_x = draw_x.saturating_add(width);
                }
            }
        }
    }

    if popup.height >= 3 {
        let footer = "↑↓ Select  Enter Open  Esc Cancel  Alt+C Case  Alt+X Regex";
        let footer = truncate_display(footer, popup.width.saturating_sub(4) as usize);
        let width = UnicodeWidthStr::width(footer.as_str()) as u16;
        let x = popup.x + popup.width.saturating_sub(width) / 2;
        draw_text(
            buffer,
            x,
            footer_y,
            &footer,
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    }
}

#[cfg(test)]
mod tests {
    use kurode_core::{FindMatch, Position};

    use super::*;
    use crate::render::FindBarView;

    fn find_bar<'a>(matches: &'a [FindMatch], current: Option<usize>) -> FindBarView<'a> {
        FindBarView {
            query: "x",
            replacement: "",
            replace_mode: false,
            query_focused: false,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches,
            current,
            error: None,
        }
    }

    #[test]
    fn line_find_spans_filters_lines_and_tracks_multiline_current_match() {
        let matches = [
            FindMatch {
                start: Position::new(0, 0),
                end: Position::new(0, 3),
            },
            FindMatch {
                start: Position::new(0, 5),
                end: Position::new(0, 8),
            },
            FindMatch {
                start: Position::new(1, 0),
                end: Position::new(1, 2),
            },
            FindMatch {
                start: Position::new(2, 1),
                end: Position::new(4, 3),
            },
            FindMatch {
                start: Position::new(4, 4),
                end: Position::new(4, 6),
            },
        ];
        let find = find_bar(&matches, Some(3));
        assert_eq!(
            line_find_spans(Some(&find), 0),
            vec![
                LineFindSpan {
                    start_char: 0,
                    end_char: 3,
                    current: false,
                },
                LineFindSpan {
                    start_char: 5,
                    end_char: 8,
                    current: false,
                },
            ]
        );
        assert_eq!(
            line_find_spans(Some(&find), 1),
            vec![LineFindSpan {
                start_char: 0,
                end_char: 2,
                current: false,
            }]
        );
        assert_eq!(
            line_find_spans(Some(&find), 2),
            vec![LineFindSpan {
                start_char: 1,
                end_char: usize::MAX,
                current: true,
            }]
        );
        assert_eq!(
            line_find_spans(Some(&find), 3),
            vec![LineFindSpan {
                start_char: 0,
                end_char: usize::MAX,
                current: true,
            }]
        );
        assert_eq!(
            line_find_spans(Some(&find), 4),
            vec![
                LineFindSpan {
                    start_char: 0,
                    end_char: 3,
                    current: true,
                },
                LineFindSpan {
                    start_char: 4,
                    end_char: 6,
                    current: false,
                },
            ]
        );
        assert!(line_find_spans(Some(&find), 5).is_empty());
        assert!(line_find_spans(None, 0).is_empty());
    }

    #[test]
    fn line_find_spans_skips_matches_outside_requested_line() {
        let matches: Vec<FindMatch> = (0..2000)
            .map(|line| FindMatch {
                start: Position::new(line, 0),
                end: Position::new(line, 1),
            })
            .collect();
        let find = find_bar(&matches, Some(1234));
        assert_eq!(
            line_find_spans(Some(&find), 1234),
            vec![LineFindSpan {
                start_char: 0,
                end_char: 1,
                current: true,
            }]
        );
        assert!(!line_find_spans(Some(&find), 0)[0].current);
        assert_eq!(line_find_spans(Some(&find), 1999).len(), 1);
        assert!(line_find_spans(Some(&find), 2500).is_empty());
    }
}
