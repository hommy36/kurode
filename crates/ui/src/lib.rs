//! TUI layout, themes, icons, rendering and hit-testing for Kurode.

pub mod icons;
pub mod layout;
mod m3_render;
mod m4_render;
mod m5_render;
mod render;
mod review_render;
pub mod theme;

use kurode_config::Config;
use ratatui::Frame;
use ratatui::layout::Rect;

pub use layout::{BottomPanelTab, Layout, LayoutState, SeparatorKind, SidebarView, SplitAxis};
pub use render::{
    CodeActionItemView, CodeActionView, CodeIntelView, CompletionItemView, CompletionView,
    ConflictView, DiagnosticCounts, DiagnosticSeverity, DiagnosticView, DiffLayout, DiffPaneKind,
    DiffPaneView, EditorTabView, FindBarView, GlobalSearchView, HitMap, HitRegion, HitTarget,
    HoverView, LspStatusState, LspStatusView, OutputLevel, OutputLineView, OutputView, OverlayItem,
    OverlayModel, PaletteItemView, PaletteView, ProblemView, ProblemsView, RenamePromptView,
    ReviewView, ScmPanelView, SearchFileView, SearchHitView, SecondaryEditorView,
    SignatureParameterView, SignatureView, ToastView, TopBarView, TopMenu, TopMenuItemView,
    TopMenuView, View,
};
pub use review_render::diff_view_row_layout;
pub use theme::{BUILTIN_THEMES, BuiltinThemeInfo, Theme, ThemeError};

/// Stateful UI facade owned by the application.
pub struct Ui {
    pub theme: Theme,
    pub layout_state: LayoutState,
    pub hits: HitMap,
    pub last_layout: Option<Layout>,
    pub last_cursor: Option<(u16, u16)>,
}

impl Ui {
    pub fn new(theme: Theme, config: &Config) -> Self {
        Self {
            theme,
            layout_state: LayoutState::from_config(config),
            hits: HitMap::default(),
            last_layout: None,
            last_cursor: None,
        }
    }

    /// Compute the layout for a viewport without rendering.
    pub fn layout(&self, area: Rect) -> Layout {
        Layout::compute(area, &self.layout_state)
    }

    /// Render a frame, rebuild the hit map, and return the computed layout.
    pub fn draw(&mut self, frame: &mut Frame<'_>, view: &View<'_>) -> Layout {
        let area = frame.area();
        let layout = Layout::compute(area, &self.layout_state);
        self.hits.clear();
        let mut cursor = None;
        {
            let buffer = frame.buffer_mut();
            render::render_frame(
                buffer,
                &layout,
                &self.theme,
                view,
                &mut self.hits,
                &mut cursor,
            );
        }
        if let Some((x, y)) = cursor {
            frame.set_cursor_position((x, y));
        }
        self.last_layout = Some(layout);
        self.last_cursor = cursor;
        layout
    }
}
