//! M4 code-intelligence widgets: Problems panel and Hover popup.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::layout::BottomPanelTab;
use crate::render::{
    HitMap, HitTarget, HoverView, OutputLevel, View, clear_rect, diagnostic_color, draw_box,
    draw_text, fill, truncate_display,
};
use crate::theme::Theme;

pub(crate) fn render_bottom_panel(
    buffer: &mut Buffer,
    rect: Rect,
    theme: &Theme,
    tab: BottomPanelTab,
    view: Option<&View<'_>>,
    hits: &mut HitMap,
    cursor: &mut Option<(u16, u16)>,
) {
    let problems = view
        .and_then(|view| view.code_intel.as_ref())
        .and_then(|intel| intel.problems.as_ref());
    if rect.width < 4 || rect.height < 2 {
        return;
    }
    // Focus follows the active bottom-panel tab; a missing view degrades to
    // unfocused rather than panicking.
    let focused = match tab {
        BottomPanelTab::Problems => problems.is_some_and(|problems| problems.focused),
        BottomPanelTab::Output => view.is_some_and(|view| view.output.focused),
        BottomPanelTab::Terminal => view.is_some_and(|view| view.panel_terminal_focused),
    };
    let bg = theme.bg_panel;
    fill(buffer, rect, Style::default().bg(bg).fg(theme.fg_primary));
    hits.push(HitTarget::ProblemsPanel, rect);

    let total = problems.map(|view| view.items.len()).unwrap_or(0);
    let tab_label = |candidate: BottomPanelTab, compact: bool| -> String {
        if compact {
            match candidate {
                BottomPanelTab::Problems => "Prob".to_owned(),
                BottomPanelTab::Output => "Out".to_owned(),
                BottomPanelTab::Terminal => "Term".to_owned(),
            }
        } else if candidate == BottomPanelTab::Problems && total > 0 {
            format!("{} {}", candidate.label(), total)
        } else {
            candidate.label().to_owned()
        }
    };
    let full_width: u16 = BottomPanelTab::ALL
        .iter()
        .map(|candidate| UnicodeWidthStr::width(tab_label(*candidate, false).as_str()) as u16 + 2)
        .sum();
    let compact = full_width > rect.width;
    let mut x = rect.x;
    for candidate in BottomPanelTab::ALL {
        let label = tab_label(candidate, compact);
        let width = UnicodeWidthStr::width(label.as_str()) as u16 + 2;
        if x + width > rect.right() {
            break;
        }
        let tab_rect = Rect::new(x, rect.y, width, 1);
        let active = candidate == tab;
        let reset_bg = theme.transparent_background || bg == ratatui::style::Color::Reset;
        let active_bg = if active && focused {
            theme.bg_selection
        } else {
            bg
        };
        let style = if active {
            let mut modifiers = Modifier::BOLD;
            if focused || reset_bg {
                modifiers |= Modifier::UNDERLINED;
            }
            Style::default()
                .fg(theme.fg_bright)
                .bg(active_bg)
                .add_modifier(modifiers)
        } else {
            Style::default().fg(theme.fg_muted).bg(bg)
        };
        fill(buffer, tab_rect, style);
        if active && let Some(cell) = buffer.cell_mut((x, rect.y)) {
            cell.set_symbol("▎")
                .set_style(Style::default().fg(theme.fg_accent).bg(active_bg));
        }
        draw_text(buffer, x + 1, rect.y, &label, tab_rect.right(), style);
        hits.push(HitTarget::BottomPanelTab { tab: candidate }, tab_rect);
        x += width;
    }
    let hint = "Ctrl+J";
    let hint_width = UnicodeWidthStr::width(hint) as u16;
    let hint_x = rect.right().saturating_sub(hint_width + 1);
    if !compact && rect.width > hint_width + 4 && hint_x > x.saturating_add(1) {
        draw_text(
            buffer,
            hint_x,
            rect.y,
            hint,
            rect.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
    }
    let divider_y = rect.y.saturating_add(1);
    let divider_style = Style::default()
        .fg(if focused {
            theme.border_focused
        } else {
            theme.border_normal
        })
        .bg(bg);
    draw_text(
        buffer,
        rect.x,
        divider_y,
        &"─".repeat(rect.width as usize),
        rect.right(),
        divider_style,
    );
    if focused && let Some(cell) = buffer.cell_mut((rect.x, divider_y)) {
        cell.set_symbol("▎").set_style(divider_style);
    }
    let list_y = rect.y.saturating_add(2);
    let visible_rows = rect.bottom().saturating_sub(list_y) as usize;
    if visible_rows == 0 {
        return;
    }
    let content_rect = Rect::new(rect.x, list_y, rect.width, visible_rows as u16);
    if tab != BottomPanelTab::Problems {
        hits.push(HitTarget::BottomPanelContent, content_rect);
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
                let row_bg = if !is_selected {
                    bg
                } else if problems.focused {
                    theme.bg_selection
                } else if theme.bg_hover != bg {
                    theme.bg_hover
                } else {
                    bg
                };
                fill(
                    buffer,
                    Rect::new(rect.x, y, row_width, 1),
                    Style::default().bg(row_bg),
                );
                hits.push(
                    HitTarget::ProblemItem { index },
                    Rect::new(rect.x, y, row_width, 1),
                );
                let marker = if is_selected { "▎" } else { " " };
                let marker_fg = if problems.focused {
                    theme.fg_accent
                } else {
                    theme.muted_on(row_bg)
                };
                draw_text(
                    buffer,
                    rect.x,
                    y,
                    marker,
                    rect.right(),
                    Style::default().fg(marker_fg).bg(row_bg),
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
            if focused {
                for row in 0..visible_rows as u16 {
                    if let Some(cell) = buffer.cell_mut((rect.x, list_y + row)) {
                        cell.set_symbol("▎")
                            .set_style(Style::default().fg(theme.border_focused).bg(bg));
                    }
                }
            }
            let output = view.map(|view| view.output).unwrap_or_default();
            if output.lines.is_empty() {
                draw_text(
                    buffer,
                    rect.x.saturating_add(2),
                    list_y,
                    &truncate_display("No output yet", rect.width.saturating_sub(4) as usize),
                    rect.right().saturating_sub(1),
                    Style::default().fg(theme.fg_muted).bg(bg),
                );
                if visible_rows >= 2 {
                    draw_text(
                        buffer,
                        rect.x.saturating_add(2),
                        list_y.saturating_add(1),
                        &truncate_display(
                            "Tool, LSP and review messages will appear here.",
                            rect.width.saturating_sub(4) as usize,
                        ),
                        rect.right().saturating_sub(1),
                        Style::default().fg(theme.fg_muted).bg(bg),
                    );
                }
            } else {
                let total = output.lines.len();
                let max_scroll = total.saturating_sub(visible_rows);
                let scroll = output.scroll.min(max_scroll);
                let start = total.saturating_sub(visible_rows).saturating_sub(scroll);
                let text_width = rect.width.saturating_sub(3) as usize;
                for (row, line) in output
                    .lines
                    .iter()
                    .skip(start)
                    .take(visible_rows)
                    .enumerate()
                {
                    let y = list_y + row as u16;
                    let color = match line.level {
                        OutputLevel::Info => theme.fg_primary,
                        OutputLevel::Warn => theme.diag_warning,
                        OutputLevel::Error => theme.diag_error,
                    };
                    let text = if line.source.is_empty() {
                        line.message.to_owned()
                    } else {
                        format!("[{}] {}", line.source, line.message)
                    };
                    draw_text(
                        buffer,
                        rect.x.saturating_add(2),
                        y,
                        &truncate_display(&text, text_width),
                        rect.right().saturating_sub(1),
                        Style::default().fg(color).bg(bg),
                    );
                }
            }
        }
        BottomPanelTab::Terminal => {
            let terminal = view.and_then(|view| {
                let id = view.panel_terminal?;
                let snapshot = view.terminals.snapshot(id)?;
                Some((snapshot, view.panel_terminal_focused))
            });
            if let Some((snapshot, focused)) = terminal {
                if focused {
                    *cursor = None;
                }
                crate::render::render_terminal_snapshot(
                    buffer,
                    content_rect,
                    theme,
                    &snapshot,
                    focused,
                    false,
                    None,
                    cursor,
                );
                return;
            }
            if focused {
                for row in 0..visible_rows as u16 {
                    if let Some(cell) = buffer.cell_mut((rect.x, list_y + row)) {
                        cell.set_symbol("▎")
                            .set_style(Style::default().fg(theme.border_focused).bg(bg));
                    }
                }
            }
            draw_text(
                buffer,
                rect.x.saturating_add(2),
                list_y,
                &truncate_display(
                    "No terminal running — press Enter to start",
                    rect.width.saturating_sub(4) as usize,
                ),
                rect.right().saturating_sub(1),
                Style::default().fg(theme.fg_muted).bg(bg),
            );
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
    use kurode_config::Config;
    use kurode_core::{FileTree, Focus};
    use kurode_term::TerminalManager;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use tokio::sync::mpsc;

    use super::*;
    use crate::layout::SidebarView;
    use crate::render::{
        CodeIntelView, DiagnosticSeverity, HitMap, OutputView, ProblemView, ProblemsView,
        TopBarView,
    };

    fn row_text(buffer: &Buffer, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
            .collect()
    }

    fn terminal_manager() -> TerminalManager {
        let (tx, _rx) = mpsc::unbounded_channel();
        TerminalManager::new(tx)
    }

    fn test_view<'a>(
        config: &'a Config,
        tree: &'a FileTree,
        manager: &'a TerminalManager,
        tab: BottomPanelTab,
        output: OutputView<'a>,
        code_intel: Option<CodeIntelView<'a>>,
        panel_terminal_focused: bool,
    ) -> View<'a> {
        View {
            focus: Focus::Editor,
            config,
            workspace_name: "demo",
            tree,
            explorer_scroll: 0,
            tabs: &[],
            active_tab: None,
            terminals: manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: None,
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            code_intel,
            overlay: None,
            toast: None,
            top_bar: TopBarView::default(),
            bottom_panel_tab: tab,
            output,
            panel_terminal: None,
            panel_terminal_focused,
            sidebar_view: SidebarView::Explorer,
            scm: None,
        }
    }

    fn tab_rect(hits: &HitMap, tab: BottomPanelTab) -> Rect {
        hits.regions()
            .iter()
            .find(|region| region.target == HitTarget::BottomPanelTab { tab })
            .expect("tab hit region")
            .rect
    }

    #[test]
    fn narrow_bottom_panel_omits_hint_instead_of_overlapping_tabs() {
        let theme = Theme::tokyo_night();
        for width in 20u16..=27 {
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
                &mut None,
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
            assert_eq!(tabs.len(), 3, "width {width}: all three tabs visible");
            assert!(
                tabs.iter().any(|tab| tab.target
                    == HitTarget::BottomPanelTab {
                        tab: BottomPanelTab::Terminal,
                    }),
                "width {width}: Terminal tab stays reachable: {row:?}"
            );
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
            &mut None,
        );
        let row = row_text(&buffer, 0, width);
        assert!(
            row.contains("Ctrl+J"),
            "wide panel still shows hint: {row:?}"
        );
        assert!(
            row.contains("Problems"),
            "wide panel keeps full labels: {row:?}"
        );
        assert!(
            row.contains("Output"),
            "wide panel keeps full labels: {row:?}"
        );
        assert!(
            row.contains("Terminal"),
            "wide panel keeps full labels: {row:?}"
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
            &mut None,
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

    #[test]
    fn focused_active_tab_style_differs_for_every_panel_tab() {
        let theme = Theme::tokyo_night();
        let temp = tempfile::tempdir().unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let manager = terminal_manager();
        let items = [ProblemView {
            relative_path: "src/main.rs",
            line: 0,
            severity: DiagnosticSeverity::Error,
            message: "boom",
            source: None,
        }];

        for tab in BottomPanelTab::ALL {
            for focused in [false, true] {
                let problems_focused = focused && tab == BottomPanelTab::Problems;
                let problems = ProblemsView {
                    items: &items,
                    selected: 0,
                    focused: problems_focused,
                };
                let code_intel = (tab == BottomPanelTab::Problems).then_some(CodeIntelView {
                    primary_diagnostics: &[],
                    secondary_diagnostics: &[],
                    diagnostic_counts: None,
                    lsp_status: None,
                    hover: None,
                    problems: Some(problems),
                    problems_focused,
                    completion: None,
                    signature: None,
                    rename: None,
                    code_actions: None,
                });
                let output = OutputView {
                    lines: &[],
                    scroll: 0,
                    focused: focused && tab == BottomPanelTab::Output,
                };
                let view = test_view(
                    &config,
                    &tree,
                    &manager,
                    tab,
                    output,
                    code_intel,
                    focused && tab == BottomPanelTab::Terminal,
                );
                let area = Rect::new(0, 0, 60, 6);
                let mut buffer = Buffer::empty(area);
                let mut hits = HitMap::default();
                render_bottom_panel(
                    &mut buffer,
                    area,
                    &theme,
                    tab,
                    Some(&view),
                    &mut hits,
                    &mut None,
                );
                let rect = tab_rect(&hits, tab);
                let marker = buffer.cell((rect.x, rect.y)).unwrap();
                let label = buffer.cell((rect.x + 1, rect.y)).unwrap();
                assert_eq!(marker.symbol(), "▎", "tab {tab:?} focused={focused}");
                assert_eq!(marker.fg, theme.fg_accent);
                assert!(
                    label.modifier.contains(Modifier::BOLD),
                    "tab {tab:?} focused={focused} stays bold"
                );
                if focused {
                    assert_eq!(
                        label.bg, theme.bg_selection,
                        "tab {tab:?} focused active label uses selection bg"
                    );
                    assert!(
                        label.modifier.contains(Modifier::UNDERLINED),
                        "tab {tab:?} focused active label is underlined"
                    );
                } else {
                    assert_eq!(
                        label.bg, theme.bg_panel,
                        "tab {tab:?} unfocused active label drops selection bg"
                    );
                    assert!(
                        !label.modifier.contains(Modifier::UNDERLINED),
                        "tab {tab:?} unfocused active label stays plain bold"
                    );
                }
                let divider = buffer.cell((0, 1)).unwrap();
                if focused {
                    assert_eq!(divider.symbol(), "▎", "tab {tab:?} focused divider marker");
                    assert_eq!(divider.fg, theme.border_focused);
                } else {
                    assert_eq!(divider.symbol(), "─");
                    assert_eq!(divider.fg, theme.border_normal);
                }
            }
        }
    }

    #[test]
    fn unfocused_problems_selected_row_weakens_highlight() {
        let theme = Theme::tokyo_night();
        let temp = tempfile::tempdir().unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let manager = terminal_manager();
        let items = [ProblemView {
            relative_path: "src/main.rs",
            line: 0,
            severity: DiagnosticSeverity::Error,
            message: "boom",
            source: None,
        }];

        for focused in [false, true] {
            let problems = ProblemsView {
                items: &items,
                selected: 0,
                focused,
            };
            let code_intel = CodeIntelView {
                primary_diagnostics: &[],
                secondary_diagnostics: &[],
                diagnostic_counts: None,
                lsp_status: None,
                hover: None,
                problems: Some(problems),
                problems_focused: focused,
                completion: None,
                signature: None,
                rename: None,
                code_actions: None,
            };
            let view = test_view(
                &config,
                &tree,
                &manager,
                BottomPanelTab::Problems,
                OutputView::default(),
                Some(code_intel),
                false,
            );
            let area = Rect::new(0, 0, 60, 6);
            let mut buffer = Buffer::empty(area);
            let mut hits = HitMap::default();
            render_bottom_panel(
                &mut buffer,
                area,
                &theme,
                BottomPanelTab::Problems,
                Some(&view),
                &mut hits,
                &mut None,
            );
            let row = hits
                .regions()
                .iter()
                .find(|region| region.target == HitTarget::ProblemItem { index: 0 })
                .expect("problem row hit region")
                .rect;
            let marker = buffer.cell((row.x, row.y)).unwrap();
            let body = buffer.cell((row.x + 1, row.y)).unwrap();
            assert_eq!(marker.symbol(), "▎", "selected marker stays visible");
            if focused {
                assert_eq!(body.bg, theme.bg_selection);
                assert_eq!(marker.fg, theme.fg_accent);
            } else {
                assert_eq!(body.bg, theme.bg_hover);
                assert_ne!(body.bg, theme.bg_selection);
                assert_eq!(marker.fg, theme.muted_on(theme.bg_hover));
            }
        }
    }

    #[test]
    fn compact_tabs_keep_labels_clickable_and_focus_style() {
        let theme = Theme::tokyo_night();
        let temp = tempfile::tempdir().unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let manager = terminal_manager();
        let view = test_view(
            &config,
            &tree,
            &manager,
            BottomPanelTab::Output,
            OutputView {
                lines: &[],
                scroll: 0,
                focused: true,
            },
            None,
            false,
        );
        for width in 1u16..=27 {
            let area = Rect::new(0, 0, width, 6);
            let mut buffer = Buffer::empty(area);
            let mut hits = HitMap::default();
            render_bottom_panel(
                &mut buffer,
                area,
                &theme,
                BottomPanelTab::Output,
                Some(&view),
                &mut hits,
                &mut None,
            );
            if width < 20 {
                continue;
            }
            let row = row_text(&buffer, 0, width);
            for label in ["Prob", "Out", "Term"] {
                assert!(
                    row.contains(label),
                    "width {width}: missing {label}: {row:?}"
                );
            }
            let tabs: Vec<_> = hits
                .regions()
                .iter()
                .filter(|region| matches!(region.target, HitTarget::BottomPanelTab { .. }))
                .collect();
            assert_eq!(tabs.len(), 3, "width {width}: all compact tabs present");
            for tab in tabs {
                let center_x = tab.rect.x + tab.rect.width / 2;
                assert_eq!(
                    hits.hit(center_x, tab.rect.y),
                    Some(&tab.target),
                    "width {width}: compact tab clickable"
                );
            }
            let rect = tab_rect(&hits, BottomPanelTab::Output);
            assert_eq!(
                buffer.cell((rect.x + 1, rect.y)).unwrap().bg,
                theme.bg_selection
            );
        }
    }
}
