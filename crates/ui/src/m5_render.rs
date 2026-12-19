//! M5 LSP phase-2 popups: completion, signature help, rename prompt and code
//! action picker.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::render::{
    CodeActionView, CompletionView, HitMap, HitTarget, RenamePromptView, SignatureView, clear_rect,
    draw_box, draw_text, fill, truncate_display,
};
use crate::theme::Theme;

fn anchored_popup_rect(area: Rect, width: u16, height: u16, anchor: Option<(u16, u16)>) -> Rect {
    let width = width.min(area.width).max(1);
    let height = height.min(area.height).max(1);
    let (x, y) = if let Some((ax, ay)) = anchor {
        let min_x = area.x;
        let max_x = area.right().saturating_sub(width).max(min_x);
        let x = ax.saturating_sub(2).clamp(min_x, max_x);
        let min_y = area.y;
        let max_y = area.bottom().saturating_sub(height).max(min_y);
        let below_y = ay.saturating_add(1);
        let y = if below_y.saturating_add(height) <= area.bottom() {
            below_y
        } else if ay >= area.y.saturating_add(height) {
            ay.saturating_sub(height)
        } else {
            below_y.clamp(min_y, max_y)
        };
        (x, y)
    } else {
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + 1.min(area.height.saturating_sub(height));
        (x, y)
    };
    Rect::new(x, y, width, height)
}

pub(crate) fn render_completion(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    completion: &CompletionView<'_>,
    anchor: Option<(u16, u16)>,
    hits: &mut HitMap,
) {
    if area.width < 12 || area.height < 3 {
        return;
    }
    let max_rows = area.height.saturating_sub(3).clamp(1, 10) as usize;
    let rows = completion.items.len().min(max_rows).max(1);
    let mut desired_width = 28usize;
    for item in completion.items.iter().take(max_rows) {
        let row_width = 4
            + UnicodeWidthStr::width(item.kind_glyph)
            + 1
            + UnicodeWidthStr::width(item.label)
            + 2
            + UnicodeWidthStr::width(item.kind_label)
            + item
                .detail
                .map(|detail| 2 + UnicodeWidthStr::width(detail))
                .unwrap_or(0);
        desired_width = desired_width.max(row_width);
    }
    let width = (desired_width as u16)
        .min(64)
        .min(area.width.saturating_sub(2).max(12));
    let height = (rows as u16).saturating_add(3).min(area.height);
    let popup = anchored_popup_rect(area, width, height, anchor);
    clear_rect(
        buffer,
        popup,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, popup, theme.border_focused, theme.bg_panel);
    let title = if completion.filter.is_empty() {
        " Completion ".to_owned()
    } else {
        format!(" Completion [{}] ", truncate_display(completion.filter, 16))
    };
    draw_text(
        buffer,
        popup.x.saturating_add(2),
        popup.y,
        &truncate_display(&title, popup.width.saturating_sub(4) as usize),
        popup.right().saturating_sub(1),
        Style::default()
            .fg(theme.fg_accent)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );

    let list_y = popup.y.saturating_add(1);
    let footer_y = popup.bottom().saturating_sub(2);
    let visible_rows = footer_y.saturating_sub(list_y) as usize;
    if completion.items.is_empty() {
        draw_text(
            buffer,
            popup.x.saturating_add(2),
            list_y,
            "(no matching completions)",
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    } else if visible_rows > 0 {
        let selected = completion.selected.min(completion.items.len() - 1);
        let start = if completion.items.len() <= visible_rows {
            0
        } else {
            selected
                .saturating_sub(visible_rows.saturating_sub(1))
                .min(completion.items.len() - visible_rows)
        };
        for (row, index) in (start..completion.items.len())
            .take(visible_rows)
            .enumerate()
        {
            let item = &completion.items[index];
            let y = list_y.saturating_add(row as u16);
            let is_selected = index == selected;
            let row_bg = if is_selected {
                theme.bg_selection
            } else {
                theme.bg_panel
            };
            fill(
                buffer,
                Rect::new(
                    popup.x.saturating_add(1),
                    y,
                    popup.width.saturating_sub(2),
                    1,
                ),
                Style::default().bg(row_bg),
            );
            hits.push(
                HitTarget::CompletionItem { index },
                Rect::new(popup.x, y, popup.width, 1),
            );
            let marker = if is_selected { "▸" } else { " " };
            draw_text(
                buffer,
                popup.x.saturating_add(1),
                y,
                marker,
                popup.right().saturating_sub(1),
                Style::default().fg(theme.fg_accent).bg(row_bg),
            );
            let mut x = popup.x.saturating_add(2);
            let max_x = popup.right().saturating_sub(1);
            let glyph_style = Style::default()
                .fg(if is_selected {
                    theme.accent_amber
                } else {
                    theme.accent_blue
                })
                .bg(row_bg)
                .add_modifier(Modifier::BOLD);
            draw_text(buffer, x, y, item.kind_glyph, max_x, glyph_style);
            x = x
                .saturating_add(UnicodeWidthStr::width(item.kind_glyph) as u16)
                .saturating_add(1);
            let label_max = max_x.saturating_sub(x).min(28) as usize;
            let label = truncate_display(item.label, label_max);
            let label_width = UnicodeWidthStr::width(label.as_str()) as u16;
            draw_text(
                buffer,
                x,
                y,
                &label,
                max_x,
                Style::default()
                    .fg(if is_selected {
                        theme.fg_bright
                    } else {
                        theme.fg_primary
                    })
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            );
            x = x.saturating_add(label_width);
            if x < max_x && !item.kind_label.is_empty() {
                let kind_text = truncate_display(item.kind_label, 8);
                draw_text(
                    buffer,
                    x,
                    y,
                    &format!(" {kind_text}"),
                    max_x,
                    Style::default().fg(theme.muted_on(row_bg)).bg(row_bg),
                );
                x = x
                    .saturating_add(1)
                    .saturating_add(UnicodeWidthStr::width(kind_text.as_str()) as u16);
            }
            if let Some(detail) = item.detail
                && x.saturating_add(2) < max_x
            {
                let remaining = max_x.saturating_sub(x.saturating_add(2)) as usize;
                draw_text(
                    buffer,
                    x.saturating_add(2),
                    y,
                    &truncate_display(detail, remaining),
                    max_x,
                    Style::default().fg(theme.muted_on(row_bg)).bg(row_bg),
                );
            }
        }
    }
    draw_text(
        buffer,
        popup.x.saturating_add(2),
        footer_y,
        "↑↓ Select  Tab/Enter Accept  Esc Cancel  Type to filter",
        popup.right().saturating_sub(1),
        Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
    );
}

fn parameter_byte_range(
    signature: &str,
    parameters: &[crate::render::SignatureParameterView<'_>],
    active: usize,
) -> Option<(usize, usize)> {
    let active_label = parameters.get(active)?.label;
    if active_label.is_empty() {
        return None;
    }
    let search_start = signature.find('(').map_or(0, |index| index + 1);
    let mut search_from = search_start;
    for (index, parameter) in parameters.iter().enumerate() {
        if parameter.label.is_empty() {
            continue;
        }
        let relative = signature.get(search_from..)?.find(parameter.label)?;
        let start = search_from + relative;
        let end = start + parameter.label.len();
        if index == active {
            return Some((start, end));
        }
        search_from = end;
    }
    signature
        .get(search_start..)?
        .find(active_label)
        .map(|relative| {
            let start = search_start + relative;
            (start, start + active_label.len())
        })
}

const MAX_SIGNATURE_DOC_LINES: usize = 8;
const MAX_SIGNATURE_DOC_BYTES: usize = 512;

/// Flatten signature documentation without copying an entire LSP payload on
/// every frame: only the first few non-empty lines and a bounded byte prefix
/// are materialized.
fn bounded_signature_documentation(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut lines = 0usize;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if lines >= MAX_SIGNATURE_DOC_LINES {
            break;
        }
        let separator = usize::from(!out.is_empty());
        if out.len() + separator + trimmed.len() > MAX_SIGNATURE_DOC_BYTES {
            let remaining = MAX_SIGNATURE_DOC_BYTES.saturating_sub(out.len() + separator);
            if remaining > 0 {
                if separator > 0 {
                    out.push(' ');
                }
                let mut end = remaining.min(trimmed.len());
                while end > 0 && !trimmed.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&trimmed[..end]);
            }
            break;
        }
        if separator > 0 {
            out.push(' ');
        }
        out.push_str(trimmed);
        lines += 1;
    }
    (!out.is_empty()).then_some(out)
}

/// Render the lightweight one/two-line signature help strip. Signature help
/// keeps the editor's hardware cursor visible because typing continues.
pub(crate) fn render_signature(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    signature: &SignatureView<'_>,
    anchor: Option<(u16, u16)>,
) {
    if area.width < 10 || area.height == 0 || signature.signature.is_empty() {
        return;
    }
    let doc_text = signature
        .documentation
        .and_then(bounded_signature_documentation);
    let height = if doc_text.is_some() && area.height >= 2 {
        2
    } else {
        1
    };
    let width = area.width.saturating_sub(2).max(8);
    let x = area.x.saturating_add(1);
    let y = if let Some((_, ay)) = anchor {
        let below = ay.saturating_add(1);
        if below.saturating_add(height) <= area.bottom() {
            below
        } else if ay >= area.y.saturating_add(height) {
            ay.saturating_sub(height)
        } else {
            area.bottom().saturating_sub(height).max(area.y)
        }
    } else {
        area.bottom().saturating_sub(height).max(area.y)
    };
    let rect = Rect::new(x, y, width, height);
    clear_rect(
        buffer,
        rect,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_text(
        buffer,
        rect.x,
        rect.y,
        "▎",
        rect.right(),
        Style::default().fg(theme.accent_blue).bg(theme.bg_panel),
    );
    let mut start_x = rect.x.saturating_add(2);
    let max_x = rect.right().saturating_sub(1);
    let active_index = signature.active_parameter.filter(|index| {
        signature
            .parameters
            .get(*index)
            .is_some_and(|parameter| !parameter.label.is_empty())
    });
    let base_style = Style::default().fg(theme.fg_bright).bg(theme.bg_panel);
    let active_style = Style::default()
        .fg(theme.accent_amber)
        .bg(theme.bg_panel)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    if let Some(active_index) = active_index
        && let Some((byte_start, byte_end)) =
            parameter_byte_range(signature.signature, signature.parameters, active_index)
    {
        let prefix = &signature.signature[..byte_start];
        let active = &signature.signature[byte_start..byte_end];
        let suffix = &signature.signature[byte_end..];
        draw_text(buffer, start_x, rect.y, prefix, max_x, base_style);
        let prefix_width =
            UnicodeWidthStr::width(prefix).min(max_x.saturating_sub(start_x) as usize) as u16;
        start_x = start_x.saturating_add(prefix_width);
        draw_text(buffer, start_x, rect.y, active, max_x, active_style);
        let active_width =
            UnicodeWidthStr::width(active).min(max_x.saturating_sub(start_x) as usize) as u16;
        start_x = start_x.saturating_add(active_width);
        draw_text(buffer, start_x, rect.y, suffix, max_x, base_style);
    } else {
        draw_text(
            buffer,
            start_x,
            rect.y,
            signature.signature,
            max_x,
            base_style,
        );
    }
    if let Some(doc) = doc_text
        && height >= 2
    {
        let doc_x = rect.x.saturating_add(2);
        draw_text(
            buffer,
            doc_x,
            rect.y.saturating_add(1),
            &truncate_display(&doc, max_x.saturating_sub(doc_x) as usize),
            max_x,
            Style::default()
                .fg(theme.fg_muted)
                .bg(theme.bg_panel)
                .add_modifier(Modifier::ITALIC),
        );
    }
}

pub(crate) fn render_rename_prompt(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    rename: &RenamePromptView<'_>,
    anchor: Option<(u16, u16)>,
) {
    if area.width < 16 || area.height < 3 {
        return;
    }
    let width = area.width.saturating_sub(2).clamp(24, 64);
    let height = if area.height >= 6 { 4 } else { 3 };
    let popup = anchored_popup_rect(area, width, height, anchor);
    clear_rect(
        buffer,
        popup,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, popup, theme.border_focused, theme.bg_panel);
    let title = if rename.original.is_empty() {
        " Rename Symbol ".to_owned()
    } else {
        format!(
            " Rename Symbol · {} ",
            truncate_display(rename.original, 20)
        )
    };
    draw_text(
        buffer,
        popup.x.saturating_add(2),
        popup.y,
        &truncate_display(&title, popup.width.saturating_sub(4) as usize),
        popup.right().saturating_sub(1),
        Style::default()
            .fg(theme.fg_accent)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    let input_y = popup.y.saturating_add(1);
    let inner_width = popup.width.saturating_sub(4) as usize;
    draw_text(
        buffer,
        popup.x.saturating_add(1),
        input_y,
        "▸",
        popup.right().saturating_sub(1),
        Style::default().fg(theme.fg_accent).bg(theme.bg_panel),
    );
    let input_x = popup.x.saturating_add(3);
    let input_max = popup.right().saturating_sub(1);
    let input_text = truncate_display(rename.input, inner_width);
    if rename.select_all && !rename.input.is_empty() {
        draw_text(
            buffer,
            input_x,
            input_y,
            &input_text,
            input_max,
            Style::default()
                .fg(theme.fg_bright)
                .bg(theme.bg_selection)
                .add_modifier(Modifier::BOLD),
        );
    } else {
        draw_text(
            buffer,
            input_x,
            input_y,
            &format!("{input_text}▏"),
            input_max,
            Style::default()
                .fg(theme.fg_bright)
                .bg(theme.bg_panel)
                .add_modifier(Modifier::BOLD),
        );
    }
    if height >= 4 {
        draw_text(
            buffer,
            popup.x.saturating_add(2),
            popup.y.saturating_add(2),
            "[Enter] Rename   [Esc] Cancel   (typing replaces the old name)",
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    }
}

pub(crate) fn render_code_actions(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    code_actions: &CodeActionView<'_>,
    anchor: Option<(u16, u16)>,
    hits: &mut HitMap,
) {
    if area.width < 12 || area.height < 3 {
        return;
    }
    let max_rows = area.height.saturating_sub(3).clamp(1, 10) as usize;
    let rows = code_actions.items.len().min(max_rows).max(1);
    let mut desired_width = 30usize;
    for item in code_actions.items.iter().take(max_rows) {
        let kind = if item.kind_label.is_empty() {
            "action"
        } else {
            item.kind_label
        };
        desired_width = desired_width.max(
            6 + UnicodeWidthStr::width(kind)
                + 2
                + UnicodeWidthStr::width(item.title)
                + if item.preferred { 2 } else { 0 },
        );
    }
    let width = (desired_width as u16)
        .min(64)
        .min(area.width.saturating_sub(2).max(12));
    let height = (rows as u16).saturating_add(3).min(area.height);
    let popup = anchored_popup_rect(area, width, height, anchor);
    clear_rect(
        buffer,
        popup,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, popup, theme.border_focused, theme.bg_panel);
    draw_text(
        buffer,
        popup.x.saturating_add(2),
        popup.y,
        " Code Actions ",
        popup.right().saturating_sub(1),
        Style::default()
            .fg(theme.fg_accent)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD),
    );
    let list_y = popup.y.saturating_add(1);
    let footer_y = popup.bottom().saturating_sub(2);
    let visible_rows = footer_y.saturating_sub(list_y) as usize;
    if code_actions.items.is_empty() {
        draw_text(
            buffer,
            popup.x.saturating_add(2),
            list_y,
            "(no code actions)",
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    } else if visible_rows > 0 {
        let selected = code_actions.selected.min(code_actions.items.len() - 1);
        let start = if code_actions.items.len() <= visible_rows {
            0
        } else {
            selected
                .saturating_sub(visible_rows.saturating_sub(1))
                .min(code_actions.items.len() - visible_rows)
        };
        for (row, index) in (start..code_actions.items.len())
            .take(visible_rows)
            .enumerate()
        {
            let item = &code_actions.items[index];
            let y = list_y.saturating_add(row as u16);
            let is_selected = index == selected;
            let row_bg = if is_selected {
                theme.bg_selection
            } else {
                theme.bg_panel
            };
            fill(
                buffer,
                Rect::new(
                    popup.x.saturating_add(1),
                    y,
                    popup.width.saturating_sub(2),
                    1,
                ),
                Style::default().bg(row_bg),
            );
            hits.push(
                HitTarget::CodeActionItem { index },
                Rect::new(popup.x, y, popup.width, 1),
            );
            let max_x = popup.right().saturating_sub(1);
            draw_text(
                buffer,
                popup.x.saturating_add(1),
                y,
                if is_selected { "▸" } else { " " },
                max_x,
                Style::default().fg(theme.fg_accent).bg(row_bg),
            );
            let mut x = popup.x.saturating_add(2);
            let icon = if item.icon.is_empty() {
                "◆"
            } else {
                item.icon
            };
            draw_text(
                buffer,
                x,
                y,
                icon,
                max_x,
                Style::default()
                    .fg(match item.icon {
                        "⚡" => theme.accent_amber,
                        "✦" => theme.accent_purple,
                        _ => theme.accent_blue,
                    })
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            );
            x = x
                .saturating_add(UnicodeWidthStr::width(icon) as u16)
                .saturating_add(1);
            let kind = if item.kind_label.is_empty() {
                "action"
            } else {
                item.kind_label
            };
            let kind_text = truncate_display(kind, 14);
            let kind_width = UnicodeWidthStr::width(kind_text.as_str()) as u16;
            draw_text(
                buffer,
                x,
                y,
                &kind_text,
                max_x,
                Style::default().fg(theme.accent_purple).bg(row_bg),
            );
            x = x.saturating_add(kind_width).saturating_add(2);
            if item.preferred {
                let star_x = popup.right().saturating_sub(3);
                if star_x > x {
                    draw_text(
                        buffer,
                        star_x,
                        y,
                        "★",
                        popup.right().saturating_sub(1),
                        Style::default().fg(theme.accent_amber).bg(row_bg),
                    );
                }
            }
            if x < max_x {
                let available = max_x.saturating_sub(x) as usize;
                draw_text(
                    buffer,
                    x,
                    y,
                    &truncate_display(item.title, available),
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
    }
    draw_text(
        buffer,
        popup.x.saturating_add(2),
        footer_y,
        "↑↓ Select  Enter Apply  Esc Cancel",
        popup.right().saturating_sub(1),
        Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
    );
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    use super::*;
    use crate::render::SignatureParameterView;

    #[test]
    fn signature_documentation_is_bounded_by_lines_and_bytes() {
        let many_lines: String = (0..20)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let bounded = bounded_signature_documentation(&many_lines).unwrap();
        assert!(bounded.contains("line 0"));
        assert!(bounded.contains("line 7"));
        assert!(!bounded.contains("line 8"), "{bounded}");
        assert_eq!(bounded.matches("line ").count(), 8);

        let huge_line = "中".repeat(600);
        let bounded = bounded_signature_documentation(&huge_line).unwrap();
        assert!(bounded.len() <= MAX_SIGNATURE_DOC_BYTES);
        assert!(!bounded.is_empty());
        assert!(bounded.chars().all(|ch| ch == '中'));

        let many_lines_and_bytes: String = (0..30)
            .map(|index| format!("{} {index}", "x".repeat(100)))
            .collect::<Vec<_>>()
            .join("\n");
        let bounded = bounded_signature_documentation(&many_lines_and_bytes).unwrap();
        assert!(bounded.len() <= MAX_SIGNATURE_DOC_BYTES);
        assert!(bounded.starts_with("xxxx"));

        assert!(bounded_signature_documentation(" \n\t\n").is_none());
        assert!(bounded_signature_documentation("").is_none());
    }

    #[test]
    fn signature_strip_does_not_render_late_documentation_lines() {
        let theme = Theme::tokyo_night();
        let documentation: String = (0..20)
            .map(|index| format!("doc{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parameters = [SignatureParameterView { label: "x: i32" }];
        let signature = SignatureView {
            signature: "fn f(x: i32)",
            documentation: Some(&documentation),
            parameters: &parameters,
            active_parameter: Some(0),
        };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 120, 2));
        render_signature(
            &mut buffer,
            Rect::new(0, 0, 120, 2),
            &theme,
            &signature,
            None,
        );
        let row: String = (0..120)
            .map(|x| buffer.cell((x, 1)).map(|cell| cell.symbol()).unwrap_or(" "))
            .collect();
        assert!(row.contains("doc0"), "{row}");
        assert!(row.contains("doc7"), "{row}");
        assert!(!row.contains("doc8"), "{row}");
    }
}
