//! M4 code-intelligence widgets: Problems panel and Hover popup.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::layout::BottomPanelTab;
use crate::render::{
    HitMap, HitTarget, HoverView, ProblemsView, clear_rect, diagnostic_color, draw_box, draw_text,
    fill, truncate_display,
};
use crate::theme::Theme;

pub(crate) fn render_bottom_panel(
    buffer: &mut Buffer,
    rect: Rect,
    theme: &Theme,
    tab: BottomPanelTab,
    problems: Option<&ProblemsView<'_>>,
    hits: &mut HitMap,
) {
    if rect.width < 4 || rect.height < 2 {
        return;
    }
    let bg = theme.bg_panel;
    fill(buffer, rect, Style::default().bg(bg).fg(theme.fg_primary));
    hits.push(HitTarget::ProblemsPanel, rect);

    let total = problems.map(|view| view.items.len()).unwrap_or(0);
    let mut x = rect.x;
    for candidate in BottomPanelTab::ALL {
        let label = if candidate == BottomPanelTab::Problems && total > 0 {
            format!("{} {}", candidate.label(), total)
        } else {
            candidate.label().to_owned()
        };
        let width = UnicodeWidthStr::width(label.as_str()) as u16 + 2;
        if x + width > rect.right() {
            break;
        }
        let tab_rect = Rect::new(x, rect.y, width, 1);
        let active = candidate == tab;
        let style = if active {
            let mut modifiers = Modifier::BOLD;
            if theme.transparent_background || bg == ratatui::style::Color::Reset {
                modifiers |= Modifier::UNDERLINED;
            }
            Style::default()
                .fg(theme.fg_bright)
                .bg(bg)
                .add_modifier(modifiers)
        } else {
            Style::default().fg(theme.fg_muted).bg(bg)
        };
        fill(buffer, tab_rect, style);
        if active && let Some(cell) = buffer.cell_mut((x, rect.y)) {
            cell.set_symbol("▎")
                .set_style(Style::default().fg(theme.fg_accent).bg(bg));
        }
        draw_text(buffer, x + 1, rect.y, &label, tab_rect.right(), style);
        hits.push(HitTarget::BottomPanelTab { tab: candidate }, tab_rect);
        x += width;
    }
    let hint = "Ctrl+J";
    let hint_width = UnicodeWidthStr::width(hint) as u16;
    let hint_x = rect.right().saturating_sub(hint_width + 1);
    if rect.width > hint_width + 4 && hint_x > x.saturating_add(1) {
        draw_text(
            buffer,
            hint_x,
            rect.y,
            hint,
            rect.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
    }
    draw_text(
        buffer,
        rect.x,
        rect.y.saturating_add(1),
        &"─".repeat(rect.width as usize),
        rect.right(),
        Style::default().fg(theme.border_normal).bg(bg),
    );
    let list_y = rect.y.saturating_add(2);
    let visible_rows = rect.bottom().saturating_sub(list_y) as usize;
    if visible_rows == 0 {
        return;
    }
    match tab {
        BottomPanelTab::Problems => {
            let Some(problems) = problems else {
                draw_text(
                    buffer,
                    rect.x.saturating_add(2),
                    list_y,
                    "No problems detected",
                    rect.right(),
                    Style::default().fg(theme.fg_muted).bg(bg),
                );
                return;
            };
            if problems.items.is_empty() {
                draw_text(
                    buffer,
                    rect.x.saturating_add(2),
                    list_y,
                    "No problems detected",
                    rect.right(),
                    Style::default().fg(theme.fg_muted).bg(bg),
                );
                return;
            }
            let selected = problems.selected.min(problems.items.len() - 1);
            let has_scrollbar = problems.items.len() > visible_rows && rect.width >= 10;
            let start = if selected >= visible_rows {
                selected + 1 - visible_rows
            } else {
                0
            };
            let row_width = if has_scrollbar {
                rect.width.saturating_sub(1)
            } else {
                rect.width
            };
            for (row, index) in (start..problems.items.len()).take(visible_rows).enumerate() {
                let item = &problems.items[index];
                let y = list_y + row as u16;
                let is_selected = index == selected;
                let row_bg = if is_selected { theme.bg_selection } else { bg };
                fill(
                    buffer,
                    Rect::new(rect.x, y, row_width, 1),
                    Style::default().bg(row_bg),
                );
                hits.push(
                    HitTarget::ProblemItem { index },
                    Rect::new(rect.x, y, row_width, 1),
                );
                let marker = if is_selected && problems.focused {
                    "▎"
                } else {
                    " "
                };
                draw_text(
                    buffer,
                    rect.x,
                    y,
                    marker,
                    rect.right(),
                    Style::default().fg(theme.fg_accent).bg(row_bg),
                );
                draw_text(
                    buffer,
                    rect.x.saturating_add(1),
                    y,
                    item.severity.glyph(),
                    rect.right(),
                    Style::default()
                        .fg(diagnostic_color(item.severity, theme))
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                );
                let location = format!("{}:{}", item.relative_path, item.line + 1);
                let location_x = rect.x.saturating_add(3);
                let location_width = UnicodeWidthStr::width(location.as_str()) as u16;
                let max_x = rect.x.saturating_add(row_width).saturating_sub(1);
                draw_text(
                    buffer,
                    location_x,
                    y,
                    &location,
                    max_x,
                    Style::default().fg(theme.fg_accent).bg(row_bg),
                );
                let message_x = location_x.saturating_add(location_width).saturating_add(1);
                if message_x < max_x {
                    let message_width = max_x.saturating_sub(message_x) as usize;
                    let message = if let Some(source) = item.source {
                        format!("{} ({source})", item.message)
                    } else {
                        item.message.to_owned()
                    };
                    draw_text(
                        buffer,
                        message_x,
                        y,
                        &truncate_display(&message, message_width),
                        max_x,
                        Style::default()
                            .fg(if is_selected {
                                theme.fg_bright
                            } else {
                                theme.fg_primary
                            })
                            .bg(row_bg),
                    );
                }
            }
            if has_scrollbar {
                crate::render::render_scrollbar(
                    buffer,
                    rect.right() - 1,
                    list_y,
                    visible_rows as u16,
                    problems.items.len(),
                    visible_rows,
                    start,
                    bg,
                    theme,
                );
            }
        }
        BottomPanelTab::Output => {
            draw_text(
                buffer,
                rect.x.saturating_add(2),
                list_y,
                &truncate_display(
                    "No output yet. Build, task and tool output will appear here.",
                    rect.width.saturating_sub(4) as usize,
                ),
                rect.right().saturating_sub(1),
                Style::default().fg(theme.fg_muted).bg(bg),
            );
            if visible_rows >= 2 {
                draw_text(
                    buffer,
                    rect.x.saturating_add(2),
                    list_y.saturating_add(1),
                    &truncate_display(
                        "Reserved for future tool output channels.",
                        rect.width.saturating_sub(4) as usize,
                    ),
                    rect.right().saturating_sub(1),
                    Style::default().fg(theme.fg_muted).bg(bg),
                );
            }
        }
        BottomPanelTab::Terminal => {
            draw_text(
                buffer,
                rect.x.saturating_add(2),
                list_y,
                &truncate_display(
                    "Integrated bottom terminal panel is reserved for a future milestone.",
                    rect.width.saturating_sub(4) as usize,
                ),
                rect.right().saturating_sub(1),
                Style::default().fg(theme.fg_muted).bg(bg),
            );
            if visible_rows >= 2 {
                draw_text(
                    buffer,
                    rect.x.saturating_add(2),
                    list_y.saturating_add(1),
                    &truncate_display(
                        "AI CLIs run in the right AI Dock (Ctrl+Shift+B toggles it).",
                        rect.width.saturating_sub(4) as usize,
                    ),
                    rect.right().saturating_sub(1),
                    Style::default().fg(theme.fg_muted).bg(bg),
                );
            }
        }
    }
}

fn wrap_hover_text(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut truncated = false;
    'outer: for raw in text.lines() {
        let trimmed = raw.trim_end();
        if trimmed.trim_start().starts_with("```") {
            continue;
        }
        if trimmed.is_empty() {
            if lines.len() >= max_lines {
                truncated = true;
                break 'outer;
            }
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0usize;
        for ch in trimmed.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if current_width > 0 && current_width + ch_width > width {
                if lines.len() >= max_lines {
                    truncated = true;
                    break 'outer;
                }
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            if lines.len() >= max_lines {
                truncated = true;
                break 'outer;
            }
            current.push(ch);
            current_width += ch_width;
        }
        if !current.is_empty() {
            if lines.len() >= max_lines {
                truncated = true;
                break 'outer;
            }
            lines.push(current);
        }
    }
    if truncated && let Some(last) = lines.last_mut() {
        while UnicodeWidthStr::width(last.as_str()) >= width && !last.is_empty() {
            last.pop();
        }
        if UnicodeWidthStr::width(last.as_str()) < width {
            last.push('…');
        }
    }
    lines
}

pub(crate) fn render_hover(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    hover: &HoverView<'_>,
    anchor: Option<(u16, u16)>,
) {
    if area.width < 8 || area.height < 4 {
        return;
    }
    let width = area.width.saturating_sub(2).clamp(8, 64);
    let inner_width = width.saturating_sub(2) as usize;
    let max_text_lines = area.height.saturating_sub(4).clamp(1, 12) as usize;
    let lines = wrap_hover_text(hover.text, inner_width, max_text_lines);
    if lines.is_empty() {
        return;
    }
    let height = (lines.len() as u16 + 2).min(area.height).max(3);
    let (x, y) = if let Some((ax, ay)) = anchor {
        let min_x = area.x;
        let max_x = area.right().saturating_sub(width).max(min_x);
        let x = ax.saturating_sub(2).clamp(min_x, max_x);
        let below_y = ay.saturating_add(1);
        let min_y = area.y;
        let max_y = area.bottom().saturating_sub(height).max(min_y);
        let y = if below_y.saturating_add(height) <= area.bottom() {
            below_y
        } else if ay >= area.y.saturating_add(height) {
            ay.saturating_sub(height)
        } else {
            below_y.clamp(min_y, max_y)
        };
        (x, y)
    } else {
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + 1.min(area.height.saturating_sub(height));
        (x, y)
    };
    let rect = Rect::new(x, y, width, height);
    clear_rect(
        buffer,
        rect,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, rect, theme.border_focused, theme.bg_panel);
    let title = format!(" {} ", hover.title);
    let title_x = rect.x.saturating_add(2);
    let title_max_x = rect.right().saturating_sub(1);
    let title = truncate_display(&title, title_max_x.saturating_sub(title_x) as usize);
    draw_text(
        buffer,
        title_x,
        rect.y,
        &title,
        title_max_x,
        Style::default()
            .fg(theme.fg_accent)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    for (index, line) in lines.iter().enumerate() {
        let line_y = rect.y.saturating_add(1 + index as u16);
        if line_y >= rect.bottom().saturating_sub(1) {
            break;
        }
        draw_text(
            buffer,
            rect.x.saturating_add(1),
            line_y,
            &truncate_display(line, inner_width),
            rect.right().saturating_sub(1),
            Style::default().fg(theme.fg_primary).bg(theme.bg_panel),
        );
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;

    use super::*;
    use crate::render::HitMap;

    fn row_text(buffer: &Buffer, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
            .collect()
    }

    #[test]
    fn narrow_bottom_panel_omits_hint_instead_of_overlapping_tabs() {
        let theme = Theme::tokyo_night();
        for width in 20u16..=24 {
            let area = Rect::new(0, 0, width, 6);
            let mut buffer = Buffer::empty(area);
            let mut hits = HitMap::default();
            render_bottom_panel(
                &mut buffer,
                area,
                &theme,
                BottomPanelTab::Output,
                None,
                &mut hits,
            );
            let row = row_text(&buffer, 0, width);
            assert!(
                !row.contains("Ctrl+J"),
                "width {width}: hint must be omitted when it would cover tabs: {row:?}"
            );
            let tabs: Vec<_> = hits
                .regions()
                .iter()
                .filter(|region| matches!(region.target, HitTarget::BottomPanelTab { .. }))
                .collect();
            assert!(!tabs.is_empty(), "width {width}: tabs remain visible");
            for (index, tab) in tabs.iter().enumerate() {
                assert!(tab.rect.right() <= width, "width {width}: {tab:?}");
                let center_x = tab.rect.x + tab.rect.width / 2;
                assert_eq!(
                    hits.hit(center_x, tab.rect.y),
                    Some(&tab.target),
                    "width {width}: tab hit region matches drawn tab"
                );
                for other in tabs.iter().skip(index + 1) {
                    let overlaps =
                        tab.rect.x < other.rect.right() && other.rect.x < tab.rect.right();
                    assert!(!overlaps, "width {width}: overlapping tabs");
                }
            }
        }

        let width = 37u16;
        let area = Rect::new(0, 0, width, 6);
        let mut buffer = Buffer::empty(area);
        let mut hits = HitMap::default();
        render_bottom_panel(
            &mut buffer,
            area,
            &theme,
            BottomPanelTab::Problems,
            None,
            &mut hits,
        );
        let row = row_text(&buffer, 0, width);
        assert!(
            row.contains("Ctrl+J"),
            "wide panel still shows hint: {row:?}"
        );
        let tabs_end = hits
            .regions()
            .iter()
            .filter(|region| matches!(region.target, HitTarget::BottomPanelTab { .. }))
            .map(|region| region.rect.right())
            .max()
            .unwrap();
        let hint_x = row.find("Ctrl+J").unwrap() as u16;
        assert!(
            hint_x > tabs_end + 1,
            "hint starts after tabs with a gap: hint_x={hint_x} tabs_end={tabs_end}"
        );
    }

    #[test]
    fn transparent_bottom_panel_active_tab_keeps_accent_and_underline() {
        let theme = Theme::transparent();
        let area = Rect::new(0, 0, 60, 6);
        let mut buffer = Buffer::empty(area);
        let mut hits = HitMap::default();
        render_bottom_panel(
            &mut buffer,
            area,
            &theme,
            BottomPanelTab::Output,
            None,
            &mut hits,
        );
        let output = hits
            .regions()
            .iter()
            .find(|region| {
                region.target
                    == HitTarget::BottomPanelTab {
                        tab: BottomPanelTab::Output,
                    }
            })
            .expect("output tab region")
            .rect;
        let marker = buffer.cell((output.x, output.y)).unwrap();
        assert_eq!(marker.symbol(), "▎");
        assert_eq!(marker.fg, theme.fg_accent);
        let label = buffer.cell((output.x + 1, output.y)).unwrap();
        assert_eq!(label.fg, theme.fg_bright);
        assert!(
            label.modifier.contains(Modifier::BOLD)
                && label.modifier.contains(Modifier::UNDERLINED),
            "transparent active tab keeps bold + underline: {:?}",
            label.modifier
        );
    }
}
