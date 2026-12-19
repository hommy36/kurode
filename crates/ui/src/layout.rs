//! Pane layout calculation and drag-resize mapping.

use kurode_config::Config;
use ratatui::layout::Rect;

/// Fixed width of the VSCode-style activity bar on the left.
pub const ACTIVITY_BAR_WIDTH: u16 = 3;
/// Fixed height of the VSCode-style top bar (menu bar + layout controls).
pub const TOP_BAR_HEIGHT: u16 = 1;
/// Fixed height of the bottom status bar.
pub const STATUS_BAR_HEIGHT: u16 = 1;

/// Tabs hosted by the VSCode-style bottom panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BottomPanelTab {
    #[default]
    Problems,
    Output,
    Terminal,
}

/// Active view shown in the left sidebar (Explorer or Source Control).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SidebarView {
    #[default]
    Explorer,
    SourceControl,
}

impl BottomPanelTab {
    pub const ALL: [BottomPanelTab; 3] = [
        BottomPanelTab::Problems,
        BottomPanelTab::Output,
        BottomPanelTab::Terminal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Problems => "Problems",
            Self::Output => "Output",
            Self::Terminal => "Terminal",
        }
    }
}

/// User-adjustable layout preferences and collapse state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitAxis {
    Vertical,
    Horizontal,
}

impl SplitAxis {
    pub fn toggled(self) -> Self {
        match self {
            Self::Vertical => Self::Horizontal,
            Self::Horizontal => Self::Vertical,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutState {
    pub sidebar_width_percent: u16,
    pub ai_dock_size_percent: u16,
    pub sidebar_collapsed: bool,
    pub dock_visible: bool,
    pub dock_maximized: bool,
    pub editor_split_axis: Option<SplitAxis>,
    pub editor_split_percent: u16,
    pub bottom_panel_open: bool,
    pub bottom_panel_tab: BottomPanelTab,
    pub sidebar_view: SidebarView,
}

impl LayoutState {
    pub fn from_config(config: &Config) -> Self {
        Self {
            sidebar_width_percent: config.ui.sidebar_width_percent,
            ai_dock_size_percent: config.ui.ai_dock_size_percent,
            sidebar_collapsed: false,
            dock_visible: true,
            dock_maximized: false,
            editor_split_axis: None,
            editor_split_percent: 50,
            bottom_panel_open: false,
            bottom_panel_tab: BottomPanelTab::Problems,
            sidebar_view: SidebarView::Explorer,
        }
    }

    pub fn set_sidebar_view(&mut self, view: SidebarView) {
        self.sidebar_view = view;
    }

    pub fn toggle_bottom_panel(&mut self) -> bool {
        self.bottom_panel_open = !self.bottom_panel_open;
        self.bottom_panel_open
    }

    pub fn set_bottom_panel_open(&mut self, open: bool) {
        self.bottom_panel_open = open;
    }

    pub fn set_bottom_panel_tab(&mut self, tab: BottomPanelTab) {
        self.bottom_panel_tab = tab;
    }

    pub fn toggle_sidebar(&mut self) {
        if self.dock_maximized {
            // While the dock owns the full pane the sidebar is not drawn; the
            // first toggle exits maximize and reveals an expanded sidebar.
            self.dock_maximized = false;
            self.sidebar_collapsed = false;
            return;
        }
        self.sidebar_collapsed = !self.sidebar_collapsed;
        if !self.sidebar_collapsed {
            // Restoring a sidebar exits full-pane dock maximize so both panes
            // are reachable again.
            self.dock_maximized = false;
        }
    }

    pub fn set_sidebar_collapsed(&mut self, collapsed: bool) {
        self.sidebar_collapsed = collapsed;
        if !collapsed {
            self.dock_maximized = false;
        }
    }

    pub fn toggle_dock_visible(&mut self) {
        if self.dock_visible {
            self.dock_visible = false;
            self.dock_maximized = false;
        } else {
            self.dock_visible = true;
        }
    }

    pub fn set_dock_visible(&mut self, visible: bool) {
        self.dock_visible = visible;
        if !visible {
            self.dock_maximized = false;
        }
    }

    pub fn toggle_dock_maximized(&mut self) {
        if !self.dock_visible {
            if self.dock_maximized {
                self.dock_maximized = false;
                return;
            }
            self.dock_visible = true;
        }
        self.dock_maximized = !self.dock_maximized;
    }

    pub fn set_sidebar_percent(&mut self, percent: u16) {
        self.sidebar_width_percent = percent.clamp(10, 45);
    }

    pub fn set_dock_percent(&mut self, percent: u16) {
        self.ai_dock_size_percent = percent.clamp(20, 80);
    }

    pub fn split_editor(&mut self, axis: SplitAxis) {
        // Keep the configured/persisted ratio on the first split; 50% is only
        // the fallback provided by `from_config` when no value was loaded.
        self.editor_split_axis = Some(axis);
    }

    pub fn close_editor_split(&mut self) {
        self.editor_split_axis = None;
    }

    pub fn toggle_editor_split_axis(&mut self) -> SplitAxis {
        let next = self
            .editor_split_axis
            .map(SplitAxis::toggled)
            .unwrap_or(SplitAxis::Vertical);
        self.split_editor(next);
        next
    }

    pub fn set_editor_split_percent(&mut self, percent: u16) {
        self.editor_split_percent = percent.clamp(20, 80);
    }

    pub fn drag_editor_split(&mut self, area: Rect, x: u16, y: u16) {
        let Some(axis) = self.editor_split_axis else {
            return;
        };
        let layout = Layout::compute(area, self);
        let Some(secondary) = layout.secondary_editor else {
            return;
        };
        match axis {
            SplitAxis::Vertical => {
                let available = layout.editor.width.saturating_add(secondary.width);
                if available == 0 {
                    return;
                }
                let width = x.saturating_sub(layout.editor.x);
                let percent =
                    ((width as u32 * 100 + available as u32 / 2) / available as u32) as u16;
                self.set_editor_split_percent(percent);
            }
            SplitAxis::Horizontal => {
                let available = layout.editor.height.saturating_add(secondary.height);
                if available == 0 {
                    return;
                }
                let height = y.saturating_sub(layout.editor.y);
                let percent =
                    ((height as u32 * 100 + available as u32 / 2) / available as u32) as u16;
                self.set_editor_split_percent(percent);
            }
        }
    }

    /// Update the sidebar width percentage from a drag at terminal column `x`.
    pub fn drag_sidebar(&mut self, area: Rect, x: u16) {
        if self.dock_maximized {
            return;
        }
        let body = body_rect(area);
        if body.width == 0 {
            return;
        }
        let width = x.saturating_sub(body.x);
        let percent = ((width as u32 * 100) / body.width.max(1) as u32) as u16;
        self.set_sidebar_percent(percent);
    }

    /// Update the right-side AI dock width percentage from a drag at `x`.
    pub fn drag_dock(&mut self, area: Rect, x: u16, _y: u16) {
        if self.dock_maximized {
            return;
        }
        let body = body_rect(area);
        let current = Layout::compute(area, self);
        let workspace_x = current
            .sidebar_separator
            .map(|sep| sep.right())
            .or_else(|| current.sidebar.map(|sidebar| sidebar.right()))
            .unwrap_or(body.x);
        let workspace_width = body.right().saturating_sub(workspace_x);
        if workspace_width == 0 {
            return;
        }
        let width = body.right().saturating_sub(x.saturating_add(1));
        let percent =
            ((width as u32 * 100 + workspace_width as u32 / 2) / workspace_width as u32) as u16;
        self.set_dock_percent(percent);
    }
}

/// Identifies a draggable pane separator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeparatorKind {
    Sidebar,
    AiDock,
    EditorSplit,
}

/// Computed terminal rectangles for every visible surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub area: Rect,
    pub top_bar: Rect,
    pub activity: Rect,
    pub body: Rect,
    pub sidebar: Option<Rect>,
    pub sidebar_entries: Rect,
    pub editor: Rect,
    pub editor_tabs: Rect,
    pub editor_content: Rect,
    pub secondary_editor: Option<Rect>,
    pub secondary_editor_tabs: Rect,
    pub secondary_editor_content: Rect,
    pub editor_split_separator: Option<Rect>,
    pub editor_split_axis: Option<SplitAxis>,
    pub ai_dock: Option<Rect>,
    pub dock_tabs: Rect,
    pub dock_content: Rect,
    pub bottom_panel: Option<Rect>,
    pub status: Rect,
    pub sidebar_separator: Option<Rect>,
    pub dock_separator: Option<Rect>,
    pub dock_maximized: bool,
}

impl Layout {
    pub fn empty(area: Rect) -> Self {
        let zero = Rect::new(area.x, area.y, 0, 0);
        Self {
            area,
            top_bar: zero,
            activity: zero,
            body: zero,
            sidebar: None,
            sidebar_entries: zero,
            editor: zero,
            editor_tabs: zero,
            editor_content: zero,
            secondary_editor: None,
            secondary_editor_tabs: zero,
            secondary_editor_content: zero,
            editor_split_separator: None,
            editor_split_axis: None,
            ai_dock: None,
            dock_tabs: zero,
            dock_content: zero,
            bottom_panel: None,
            status: zero,
            sidebar_separator: None,
            dock_separator: None,
            dock_maximized: false,
        }
    }

    pub fn compute(area: Rect, state: &LayoutState) -> Self {
        if area.width == 0 || area.height == 0 {
            return Self::empty(area);
        }
        let mut layout = Self::empty(area);
        let top_bar_height = if area.height >= 3 { TOP_BAR_HEIGHT } else { 0 };
        if top_bar_height > 0 {
            layout.top_bar = Rect::new(area.x, area.y, area.width, top_bar_height);
        }
        let content_y = area.y.saturating_add(top_bar_height);
        let status_height = if area.height >= STATUS_BAR_HEIGHT {
            STATUS_BAR_HEIGHT
        } else {
            0
        };
        let body_height = area
            .height
            .saturating_sub(top_bar_height)
            .saturating_sub(status_height);
        if status_height > 0 {
            layout.status = Rect::new(area.x, content_y + body_height, area.width, status_height);
        }

        let activity_width = if area.width >= 12 {
            ACTIVITY_BAR_WIDTH.min(area.width)
        } else {
            0
        };
        let workspace_width = area.width.saturating_sub(activity_width);
        let mut workspace_height = body_height;
        let mut panel_rect = None;
        if state.bottom_panel_open && body_height >= 10 && workspace_width >= 20 {
            let panel_height = (body_height / 4).clamp(4, 8).min(body_height - 6);
            workspace_height = body_height - panel_height;
            panel_rect = Some(Rect::new(
                area.x + activity_width,
                content_y + workspace_height,
                workspace_width,
                panel_height,
            ));
        }
        layout.bottom_panel = panel_rect;
        let body = Rect::new(
            area.x + activity_width,
            content_y,
            workspace_width,
            workspace_height,
        );
        layout.body = body;

        if state.dock_visible && state.dock_maximized && body_height > 0 {
            let full_body = Rect::new(area.x, content_y, area.width, body_height);
            layout.body = full_body;
            layout.bottom_panel = None;
            layout.activity = Rect::new(area.x, content_y, 0, body_height);
            layout.ai_dock = Some(full_body);
            split_dock(full_body, &mut layout);
            layout.dock_maximized = true;
            return layout;
        }

        layout.activity = Rect::new(area.x, content_y, activity_width, body_height);

        let mut workspace_x = body.x;
        if !state.sidebar_collapsed && body.width >= 28 && body.height > 0 {
            let max_sidebar = body
                .width
                .saturating_sub(22)
                .min((body.width as u32 * 45 / 100) as u16)
                .max(10)
                .min(body.width);
            let desired =
                ((body.width as u32 * state.sidebar_width_percent as u32 + 50) / 100) as u16;
            let min_sidebar = 10.min(max_sidebar);
            let width = clamp_desired(desired, min_sidebar, max_sidebar);
            if width > 0 {
                let sidebar = Rect::new(body.x, body.y, width, body.height);
                layout.sidebar = Some(sidebar);
                layout.sidebar_entries = Rect::new(
                    sidebar.x,
                    sidebar.y + 1.min(sidebar.height),
                    sidebar.width,
                    sidebar.height.saturating_sub(1),
                );
                let separator_width = 1.min(body.width.saturating_sub(width));
                if separator_width > 0 {
                    let separator =
                        Rect::new(sidebar.right(), body.y, separator_width, body.height);
                    layout.sidebar_separator = Some(separator);
                    workspace_x = separator.right();
                } else {
                    workspace_x = sidebar.right();
                }
            }
        }

        let workspace_x = workspace_x.min(body.right());
        let workspace_width = body.right().saturating_sub(workspace_x);
        let workspace = Rect::new(workspace_x, body.y, workspace_width, body.height);

        if state.dock_visible && workspace.width >= 28 && workspace.height >= 8 {
            let min_editor = 16.min(workspace.width / 2);
            let max_dock = workspace.width.saturating_sub(min_editor.saturating_add(1));
            if max_dock > 0 {
                let desired = ((workspace.width as u32 * state.ai_dock_size_percent as u32 + 50)
                    / 100) as u16;
                let min_dock = 16.min(max_dock);
                let dock_width = clamp_desired(desired, min_dock, max_dock);
                let dock_rect = Rect::new(
                    workspace.right().saturating_sub(dock_width),
                    workspace.y,
                    dock_width,
                    workspace.height,
                );
                let editor_width = dock_rect.x.saturating_sub(1).saturating_sub(workspace.x);
                let editor_rect =
                    Rect::new(workspace.x, workspace.y, editor_width, workspace.height);
                layout.dock_separator = Some(Rect::new(
                    dock_rect.x.saturating_sub(1),
                    workspace.y,
                    1,
                    workspace.height,
                ));
                layout.ai_dock = Some(dock_rect);
                split_dock(dock_rect, &mut layout);
                split_editor_area(editor_rect, state, &mut layout);
                return layout;
            }
        }

        split_editor_area(workspace, state, &mut layout);
        layout
    }

    pub fn separator(&self, kind: SeparatorKind) -> Option<Rect> {
        match kind {
            SeparatorKind::Sidebar => self.sidebar_separator,
            SeparatorKind::AiDock => self.dock_separator,
            SeparatorKind::EditorSplit => self.editor_split_separator,
        }
    }

    /// Terminal grid size available inside the AI dock content area.
    pub fn terminal_size(&self) -> Option<(u16, u16)> {
        let dock = self.dock_content;
        if dock.width == 0 || dock.height == 0 {
            None
        } else {
            Some((dock.width, dock.height))
        }
    }

    /// Whether the AI dock was actually placed by this layout. Callers should
    /// use this instead of `LayoutState::dock_visible` for focus/PTY routing:
    /// narrow viewports suppress the dock even when it is requested visible.
    pub fn dock_visible(&self) -> bool {
        self.ai_dock.is_some()
    }
}

fn split_editor_area(rect: Rect, state: &LayoutState, layout: &mut Layout) {
    let zero = Rect::new(rect.x, rect.y, 0, 0);
    layout.secondary_editor = None;
    layout.secondary_editor_tabs = zero;
    layout.secondary_editor_content = zero;
    layout.editor_split_separator = None;
    layout.editor_split_axis = None;
    let Some(axis) = state.editor_split_axis else {
        split_editor(rect, layout);
        return;
    };
    match axis {
        SplitAxis::Vertical if rect.width >= 5 && rect.height > 0 => {
            let available = rect.width - 1;
            let desired =
                ((available as u32 * state.editor_split_percent as u32 + 50) / 100) as u16;
            let primary_width = clamp_desired(desired, 1, available.saturating_sub(1).max(1));
            let secondary_width = available.saturating_sub(primary_width);
            if secondary_width > 0 {
                let primary = Rect::new(rect.x, rect.y, primary_width, rect.height);
                let separator = Rect::new(rect.x + primary_width, rect.y, 1, rect.height);
                let secondary = Rect::new(separator.right(), rect.y, secondary_width, rect.height);
                split_editor(primary, layout);
                split_secondary_editor(secondary, layout);
                layout.editor_split_separator = Some(separator);
                layout.editor_split_axis = Some(axis);
                return;
            }
        }
        SplitAxis::Horizontal if rect.height >= 5 => {
            let available = rect.height - 1;
            let desired =
                ((available as u32 * state.editor_split_percent as u32 + 50) / 100) as u16;
            let max_primary = available.saturating_sub(2).max(1);
            let primary_height = clamp_desired(desired, 2.min(max_primary), max_primary);
            let secondary_height = available.saturating_sub(primary_height);
            if secondary_height >= 2 {
                let primary = Rect::new(rect.x, rect.y, rect.width, primary_height);
                let separator = Rect::new(rect.x, rect.y + primary_height, rect.width, 1);
                let secondary = Rect::new(rect.x, separator.bottom(), rect.width, secondary_height);
                split_editor(primary, layout);
                split_secondary_editor(secondary, layout);
                layout.editor_split_separator = Some(separator);
                layout.editor_split_axis = Some(axis);
                return;
            }
        }
        _ => {}
    }
    split_editor(rect, layout);
}

fn split_secondary_editor(rect: Rect, layout: &mut Layout) {
    layout.secondary_editor = Some(rect);
    if rect.width == 0 || rect.height == 0 {
        layout.secondary_editor_tabs = Rect::new(rect.x, rect.y, rect.width, 0);
        layout.secondary_editor_content = rect;
        return;
    }
    if rect.height >= 2 {
        layout.secondary_editor_tabs = Rect::new(rect.x, rect.y, rect.width, 1);
        layout.secondary_editor_content =
            Rect::new(rect.x, rect.y + 1, rect.width, rect.height - 1);
    } else {
        layout.secondary_editor_tabs = Rect::new(rect.x, rect.y, rect.width, 0);
        layout.secondary_editor_content = rect;
    }
}

fn split_editor(rect: Rect, layout: &mut Layout) {
    layout.editor = rect;
    if rect.width == 0 || rect.height == 0 {
        layout.editor_tabs = Rect::new(rect.x, rect.y, rect.width, 0);
        layout.editor_content = rect;
        return;
    }
    if rect.height >= 2 {
        layout.editor_tabs = Rect::new(rect.x, rect.y, rect.width, 1);
        layout.editor_content = Rect::new(rect.x, rect.y + 1, rect.width, rect.height - 1);
    } else {
        layout.editor_tabs = Rect::new(rect.x, rect.y, rect.width, 0);
        layout.editor_content = rect;
    }
}

fn split_dock(rect: Rect, layout: &mut Layout) {
    if rect.width == 0 || rect.height == 0 {
        layout.dock_tabs = Rect::new(rect.x, rect.y, rect.width, 0);
        layout.dock_content = rect;
        return;
    }
    if rect.height >= 2 {
        // The first row belongs to Kurode's dock chrome; the second row hosts
        // CLI session tabs. Very small docks keep the single-row fallback.
        let chrome_height = if rect.height >= 5 { 2 } else { 1 };
        layout.dock_tabs = Rect::new(rect.x, rect.y, rect.width, chrome_height);
        layout.dock_content = Rect::new(
            rect.x,
            rect.y + chrome_height,
            rect.width,
            rect.height - chrome_height,
        );
    } else {
        layout.dock_tabs = Rect::new(rect.x, rect.y, rect.width, 0);
        layout.dock_content = rect;
    }
}

fn body_rect(area: Rect) -> Rect {
    let top_bar_height = if area.height >= 3 { TOP_BAR_HEIGHT } else { 0 };
    let status_height = if area.height >= STATUS_BAR_HEIGHT {
        STATUS_BAR_HEIGHT
    } else {
        0
    };
    let activity_width = if area.width >= 12 {
        ACTIVITY_BAR_WIDTH.min(area.width)
    } else {
        0
    };
    Rect::new(
        area.x.saturating_add(activity_width),
        area.y.saturating_add(top_bar_height),
        area.width.saturating_sub(activity_width),
        area.height
            .saturating_sub(top_bar_height)
            .saturating_sub(status_height),
    )
}

fn clamp_desired(desired: u16, min: u16, max: u16) -> u16 {
    if max <= min {
        max
    } else {
        desired.clamp(min, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> LayoutState {
        LayoutState::from_config(&Config::default())
    }

    fn assert_partition(layout: &Layout) {
        let area = layout.area;
        for rect in [
            Some(layout.top_bar),
            Some(layout.activity),
            layout.sidebar,
            Some(layout.editor),
            layout.ai_dock,
            layout.sidebar_separator,
            layout.dock_separator,
        ]
        .into_iter()
        .flatten()
        {
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            assert!(rect.x >= area.x, "{rect:?} starts outside {area:?}");
            assert!(rect.y >= area.y, "{rect:?} starts outside {area:?}");
            assert!(rect.right() <= area.right(), "{rect:?} overflows {area:?}");
            assert!(
                rect.bottom() <= area.bottom(),
                "{rect:?} overflows {area:?}"
            );
        }
    }

    #[test]
    fn default_layout_has_three_columns_and_status() {
        let area = Rect::new(0, 0, 140, 40);
        let layout = Layout::compute(area, &state());
        assert_eq!(layout.top_bar, Rect::new(0, 0, 140, 1));
        assert_eq!(layout.status, Rect::new(0, 39, 140, 1));
        assert_eq!(layout.activity, Rect::new(0, 1, 3, 38));
        assert_eq!(layout.body, Rect::new(3, 1, 137, 38));
        let sidebar = layout.sidebar.unwrap();
        assert_eq!(sidebar.width, 27);
        assert_eq!(sidebar.x, 3);
        assert_eq!(layout.sidebar_entries.height, sidebar.height - 1);
        let sep = layout.sidebar_separator.unwrap();
        assert_eq!(sep.x, sidebar.right());
        assert_eq!(sep.width, 1);

        let dock = layout.ai_dock.unwrap();
        assert_eq!(dock.width, 39);
        assert_eq!(dock.x + dock.width, layout.body.right());
        assert_eq!(layout.dock_tabs.height, 2);
        assert_eq!(
            layout.dock_content.height,
            dock.height - layout.dock_tabs.height
        );
        assert_eq!(layout.dock_separator.unwrap().x + 1, dock.x);

        let editor = layout.editor;
        assert_eq!(editor.x, sep.right());
        assert_eq!(editor.right() + 1, dock.x);
        assert_eq!(layout.editor_tabs.height, 1);
        assert_eq!(layout.editor_content.height, editor.height - 1);
        assert_partition(&layout);
        assert_eq!(
            layout.terminal_size(),
            Some((layout.dock_content.width, layout.dock_content.height))
        );
    }

    #[test]
    fn collapsed_sidebar_keeps_right_dock() {
        let area = Rect::new(0, 0, 140, 40);
        let mut s = state();
        s.toggle_sidebar();
        let layout = Layout::compute(area, &s);
        assert!(layout.sidebar.is_none());
        assert!(layout.sidebar_separator.is_none());
        let dock = layout.ai_dock.unwrap();
        assert_eq!(dock.x + dock.width, layout.body.right());
        assert_eq!(dock.height, layout.body.height);
        let sep = layout.dock_separator.unwrap();
        assert_eq!(sep.x + 1, dock.x);
        assert_eq!(sep.height, dock.height);
        assert_eq!(layout.editor.right() + 1, dock.x);
        assert_partition(&layout);
    }

    #[test]
    fn maximizing_dock_hides_other_panes_but_keeps_status() {
        let area = Rect::new(0, 0, 140, 40);
        let mut s = state();
        s.toggle_dock_maximized();
        let layout = Layout::compute(area, &s);
        assert!(layout.dock_maximized);
        assert!(layout.sidebar.is_none());
        assert_eq!(layout.activity.width, 0);
        assert_eq!(layout.editor.width, 0);
        let dock = layout.ai_dock.unwrap();
        assert_eq!(dock, Rect::new(0, 1, 140, 38));
        assert_eq!(layout.top_bar, Rect::new(0, 0, 140, 1));
        assert_eq!(layout.status, Rect::new(0, 39, 140, 1));
        assert!(layout.dock_separator.is_none());
        assert_partition(&layout);

        s.toggle_dock_maximized();
        let restored = Layout::compute(area, &s);
        assert!(!restored.dock_maximized);
        assert!(restored.editor.width > 0);
        assert!(restored.sidebar.is_some());
    }

    #[test]
    fn dragging_updates_percentages_and_resizes_panes() {
        let area = Rect::new(0, 0, 140, 40);
        let mut s = state();
        let layout = Layout::compute(area, &s);
        let sep = layout.sidebar_separator.unwrap();
        s.drag_sidebar(area, sep.x + 10);
        assert_eq!(s.sidebar_width_percent, 27);
        let resized = Layout::compute(area, &s);
        assert_eq!(resized.sidebar.unwrap().width, 37);

        let dock_sep = resized.dock_separator.unwrap();
        let target_x = dock_sep.x - 15;
        s.drag_dock(area, target_x, 10);
        let resized2 = Layout::compute(area, &s);
        let new_sep = resized2.dock_separator.unwrap();
        assert!(
            new_sep.x.abs_diff(target_x) <= 1,
            "drag_dock must track pointer with sidebar open: expected ~{target_x}, got {}",
            new_sep.x
        );
        assert!(resized2.ai_dock.unwrap().width > resized.ai_dock.unwrap().width);
        assert!(s.ai_dock_size_percent <= 80 && s.ai_dock_size_percent >= 20);
    }

    #[test]
    fn percentages_are_clamped() {
        let mut s = state();
        s.set_sidebar_percent(1);
        assert_eq!(s.sidebar_width_percent, 10);
        s.set_sidebar_percent(99);
        assert_eq!(s.sidebar_width_percent, 45);
        s.set_dock_percent(1);
        assert_eq!(s.ai_dock_size_percent, 20);
        s.set_dock_percent(99);
        assert_eq!(s.ai_dock_size_percent, 80);

        s.toggle_dock_visible();
        assert!(!s.dock_visible);
        s.toggle_dock_maximized();
        assert!(s.dock_visible && s.dock_maximized);
        s.toggle_dock_visible();
        assert!(!s.dock_visible && !s.dock_maximized);
    }

    #[test]
    fn extreme_terminal_sizes_never_panic_and_stay_inside_area() {
        for width in [0, 1, 2, 5, 10, 11, 12, 20, 28, 40, 80, 200] {
            for height in [0, 1, 2, 5, 8, 24, 60] {
                let area = Rect::new(0, 0, width, height);
                let mut s = state();
                for collapsed in [true, false] {
                    s.sidebar_collapsed = collapsed;
                    let layout = Layout::compute(area, &s);
                    assert_partition(&layout);
                }
            }
        }
    }

    #[test]
    fn problems_panel_layout_reserves_bottom_band_and_toggles_cleanly() {
        let area = Rect::new(0, 0, 140, 40);
        let mut s = state();
        let closed = Layout::compute(area, &s);
        assert!(closed.bottom_panel.is_none());

        assert!(s.toggle_bottom_panel());
        let open = Layout::compute(area, &s);
        let panel = open.bottom_panel.expect("problems panel rect");
        assert!((4..=8).contains(&panel.height));
        assert_eq!(panel.bottom(), open.status.y);
        assert_eq!(open.body.bottom(), panel.y);
        assert_eq!(open.editor.bottom(), open.body.bottom());
        assert_eq!(open.activity.bottom(), open.status.y);
        assert!(panel.x >= open.activity.right());
        assert!(panel.right() <= area.right());
        assert_partition(&open);

        // Maximizing the dock temporarily hides the panel without losing state.
        s.toggle_dock_maximized();
        let maximized = Layout::compute(area, &s);
        assert!(maximized.bottom_panel.is_none());
        s.toggle_dock_maximized();
        assert!(Layout::compute(area, &s).bottom_panel.is_some());

        s.set_bottom_panel_open(false);
        assert!(Layout::compute(area, &s).bottom_panel.is_none());

        // Tiny viewports never panic or overlap the status bar.
        for width in [0, 1, 5, 20, 40] {
            for height in [0, 1, 5, 10, 12, 24] {
                let mut state = state();
                state.set_bottom_panel_open(true);
                let layout = Layout::compute(Rect::new(0, 0, width, height), &state);
                if let Some(panel) = layout.bottom_panel {
                    assert!(panel.bottom() <= layout.status.y || height < 12);
                    assert!(layout.body.bottom() <= panel.y);
                }
            }
        }
    }

    #[test]
    fn tiny_terminals_respect_status_and_body_height() {
        let area = Rect::new(0, 0, 40, 1);
        let layout = Layout::compute(area, &state());
        assert_eq!(layout.status, Rect::new(0, 0, 40, 1));
        assert_eq!(layout.body.height, 0);
        assert!(layout.editor.height == 0 || layout.editor.y < 1);
        assert!(layout.editor.bottom() <= 1);
    }

    #[test]
    fn editor_split_layout_partitions_axes_and_supports_drag_resize() {
        let area = Rect::new(0, 0, 140, 40);
        for axis in [SplitAxis::Vertical, SplitAxis::Horizontal] {
            let mut s = state();
            let base = Layout::compute(area, &s);
            s.split_editor(axis);
            let layout = Layout::compute(area, &s);
            assert_eq!(layout.editor_split_axis, Some(axis));
            let secondary = layout.secondary_editor.unwrap();
            let separator = layout.editor_split_separator.unwrap();
            assert_eq!(layout.secondary_editor_tabs.height, 1);
            assert_eq!(layout.secondary_editor_content.height, secondary.height - 1);
            assert_partition(&layout);
            assert!(secondary.x >= area.x && secondary.right() <= area.right());
            assert!(secondary.y >= area.y && secondary.bottom() <= layout.body.bottom());
            match axis {
                SplitAxis::Vertical => {
                    assert_eq!(layout.editor.x, base.editor.x);
                    assert_eq!(layout.editor.y, base.editor.y);
                    assert_eq!(layout.editor.height, base.editor.height);
                    assert_eq!(layout.editor.width + 1 + secondary.width, base.editor.width);
                    assert_eq!(separator.x, layout.editor.right());
                    assert_eq!(separator.width, 1);
                    let before = s.editor_split_percent;
                    s.drag_editor_split(area, separator.x + 10, separator.y + 2);
                    assert!(s.editor_split_percent > before);
                    let dragged = Layout::compute(area, &s);
                    assert!(dragged.editor_split_separator.unwrap().x > separator.x);
                }
                SplitAxis::Horizontal => {
                    assert_eq!(layout.editor.x, base.editor.x);
                    assert_eq!(layout.editor.width, base.editor.width);
                    assert_eq!(
                        layout.editor.height + 1 + secondary.height,
                        base.editor.height
                    );
                    assert_eq!(separator.y, layout.editor.bottom());
                    assert_eq!(separator.height, 1);
                    let before = s.editor_split_percent;
                    s.drag_editor_split(area, separator.x + 2, separator.y + 8);
                    assert!(s.editor_split_percent > before);
                }
            }
        }
        for width in [0, 1, 2, 5, 10, 20, 40, 200] {
            for height in [0, 1, 2, 5, 8, 24, 60] {
                let mut s = state();
                s.split_editor(SplitAxis::Vertical);
                let layout = Layout::compute(Rect::new(0, 4, width, height), &s);
                assert_partition(&layout);
                let mut s = state();
                s.split_editor(SplitAxis::Horizontal);
                let layout = Layout::compute(Rect::new(0, 4, width, height), &s);
                assert_partition(&layout);
            }
        }
    }

    #[test]
    fn maximized_dock_reclaims_problems_panel_height() {
        let area = Rect::new(0, 0, 120, 40);
        let mut s = state();
        s.set_bottom_panel_open(true);
        s.toggle_dock_maximized();
        let layout = Layout::compute(area, &s);
        assert!(layout.bottom_panel.is_none());
        let dock = layout.ai_dock.unwrap();
        assert_eq!(layout.top_bar, Rect::new(0, 0, 120, 1));
        assert_eq!(dock.y, 1);
        assert_eq!(dock.bottom(), layout.status.y);
        assert_eq!(layout.body.height, 38);
    }

    #[test]
    fn first_editor_split_preserves_configured_percent() {
        let area = Rect::new(0, 0, 140, 40);
        let mut s = state();
        assert_eq!(s.editor_split_percent, 50);
        s.editor_split_percent = 63;
        s.split_editor(SplitAxis::Vertical);
        assert_eq!(s.editor_split_percent, 63);
        let layout = Layout::compute(area, &s);
        let base = Layout::compute(area, &state());
        let expected_primary =
            ((base.editor.width.saturating_sub(1) as u32 * 63 + 50) / 100) as u16;
        assert_eq!(layout.editor.width, expected_primary);
        assert_eq!(layout.editor_split_axis, Some(SplitAxis::Vertical));
    }

    #[test]
    fn narrow_workspace_reports_dock_hidden_when_not_rendered() {
        let mut s = state();
        s.sidebar_collapsed = true;
        // Body width 27 < 28: the dock is requested visible but suppressed.
        let hidden = Layout::compute(Rect::new(0, 0, 30, 24), &s);
        assert!(s.dock_visible);
        assert!(hidden.ai_dock.is_none());
        assert!(!hidden.dock_visible());
        assert!(hidden.dock_separator.is_none());
        assert_eq!(hidden.dock_tabs, Rect::new(0, 0, 0, 0));
        assert_eq!(hidden.dock_content, Rect::new(0, 0, 0, 0));
        assert_eq!(hidden.terminal_size(), None);

        // Body width 28 meets the threshold and renders the dock.
        let shown = Layout::compute(Rect::new(0, 0, 31, 24), &s);
        assert!(shown.ai_dock.is_some());
        assert!(shown.dock_visible());
        assert!(shown.terminal_size().is_some());
    }

    #[test]
    fn toggle_sidebar_from_maximized_dock_restores_expanded_sidebar() {
        let area = Rect::new(0, 0, 140, 40);
        for collapsed in [false, true] {
            let mut s = state();
            s.sidebar_collapsed = collapsed;
            s.toggle_dock_maximized();
            assert!(s.dock_maximized);
            let maximized = Layout::compute(area, &s);
            assert!(maximized.sidebar.is_none());
            assert!(maximized.dock_maximized);

            s.toggle_sidebar();
            assert!(!s.dock_maximized, "first click must leave maximize");
            assert!(!s.sidebar_collapsed, "first click must expand the sidebar");
            let restored = Layout::compute(area, &s);
            assert!(!restored.dock_maximized);
            assert!(restored.sidebar.is_some());
            assert!(restored.editor.width > 0);
            assert!(restored.ai_dock.is_some());
        }

        let mut s = state();
        s.toggle_dock_maximized();
        s.set_sidebar_collapsed(false);
        assert!(!s.dock_maximized);
        assert!(!s.sidebar_collapsed);
        assert!(Layout::compute(area, &s).sidebar.is_some());
    }

    #[test]
    fn right_dock_drag_accounts_for_open_bottom_panel() {
        let area = Rect::new(0, 0, 120, 41);
        let mut s = state();
        s.set_bottom_panel_open(true);
        let layout = Layout::compute(area, &s);
        assert!(layout.bottom_panel.is_some());
        let workspace_x = layout.editor.x;
        let workspace_width = layout.body.right().saturating_sub(workspace_x);
        let target_x = layout.body.right().saturating_sub(workspace_width / 2 + 1);
        let mid_y = layout.body.y + layout.body.height / 2;
        s.drag_dock(area, target_x, mid_y);
        assert!(
            (45..=55).contains(&s.ai_dock_size_percent),
            "expected ~50%, got {}",
            s.ai_dock_size_percent
        );
    }
    #[test]
    fn dock_chrome_rows_adapt_to_small_heights() {
        for (height, expected_chrome) in [(1u16, 0u16), (2, 1), (3, 1), (4, 1), (5, 2), (8, 2)] {
            let mut layout = Layout::empty(Rect::new(0, 0, 40, height));
            split_dock(Rect::new(0, 0, 40, height), &mut layout);
            assert_eq!(
                layout.dock_tabs.height, expected_chrome,
                "chrome rows at dock height {height}"
            );
            assert_eq!(
                layout.dock_tabs.height + layout.dock_content.height,
                height,
                "content rows at dock height {height}"
            );
        }
    }
}
