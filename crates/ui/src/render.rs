//! Frame renderer, hit map and overlay widgets for Kurode.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kurode_config::{Config, IconStyle, LineNumberMode, ReviewMode};
use kurode_core::{Document, FindMatch, Focus, Selection, TextBuffer, ToastLevel};
use kurode_review::{
    FileReview, GitChange, GitStatus, Hunk, ScmChangeKind, ScmGroup, ScmStatus, normalize_path_key,
};
use kurode_syntax::LineHighlights;
use kurode_term::{
    ActivityState, ProgressState, RgbColor, SessionId, SnapCell, SnapFlags, TerminalManager,
    TerminalSnapshot,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::icons::{self, IconTone};
use crate::layout::{BottomPanelTab, Layout, SeparatorKind, SidebarView, SplitAxis};
use crate::theme::Theme;

/// One editable tab passed to the renderer.
#[derive(Debug, Clone, Copy)]
pub struct EditorTabView<'a> {
    pub document: &'a Document,
    pub scroll_top: usize,
    pub scroll_left: usize,
}

/// Toast message displayed above the status bar.
#[derive(Debug, Clone, Copy)]
pub struct ToastView<'a> {
    pub level: ToastLevel,
    pub message: &'a str,
}

/// One selectable row in a modal overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayItem {
    pub id: usize,
    pub icon: String,
    pub label: String,
    pub hint: String,
    pub enabled: bool,
}

/// Modal picker state rendered above the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayModel {
    pub title: String,
    pub items: Vec<OverlayItem>,
    pub selected: usize,
}

impl OverlayModel {
    pub fn new(title: impl Into<String>, items: Vec<OverlayItem>) -> Self {
        let selected = items.iter().position(|item| item.enabled).unwrap_or(0);
        Self {
            title: title.into(),
            items,
            selected,
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        if self.items.is_empty() {
            None
        } else {
            Some(self.selected.min(self.items.len() - 1))
        }
    }

    pub fn move_selection(&mut self, delta: i32) {
        if self.items.is_empty() {
            return;
        }
        let len = self.items.len() as i32;
        let mut next = self.selected as i32;
        for _ in 0..len {
            next = (next + delta).rem_euclid(len);
            if self.items[next as usize].enabled {
                self.selected = next as usize;
                return;
            }
        }
        self.selected = next.rem_euclid(len) as usize;
    }

    pub fn selected_item(&self) -> Option<&OverlayItem> {
        self.items.get(self.selected_index()?)
    }
}

/// Dedicated diff view layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffLayout {
    #[default]
    Unified,
    SideBySide,
}

impl DiffLayout {
    pub fn toggle(self) -> Self {
        match self {
            Self::Unified => Self::SideBySide,
            Self::SideBySide => Self::Unified,
        }
    }
}

/// Top conflict banner for an open dirty buffer changed on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictView<'a> {
    pub file_name: &'a str,
    pub incoming_hunks: usize,
}

/// Data for the dedicated diff view pane.
/// Origin of the dedicated diff view: synthetic review hunks or a Git SCM diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffPaneKind<'a> {
    Review,
    Git {
        old_label: &'a str,
        new_label: &'a str,
    },
}

pub struct DiffPaneView<'a> {
    pub file_name: &'a str,
    pub relative_path: &'a str,
    pub file_review: &'a FileReview,
    pub selected_hunk: usize,
    pub layout: DiffLayout,
    pub scroll: usize,
    pub kind: DiffPaneKind<'a>,
}

/// Review data exposed to the renderer for the active file.
pub struct ReviewView<'a> {
    pub mode: ReviewMode,
    pub hunks: &'a [Hunk],
    pub selected_hunk: usize,
    pub git_status: &'a GitStatus,
    pub pending_files: &'a [PathBuf],
    pub conflict: Option<ConflictView<'a>>,
    pub diff: Option<DiffPaneView<'a>>,
}

/// Secondary editor group rendered when the editor is split.
pub struct SecondaryEditorView<'a> {
    pub tabs: &'a [EditorTabView<'a>],
    pub active_tab: Option<usize>,
    pub syntax: Option<&'a LineHighlights>,
}

/// One row inside a command palette / Quick Open popup.
#[derive(Debug, Clone, Copy)]
pub struct PaletteItemView<'a> {
    pub label: &'a str,
    pub hint: &'a str,
    pub icon: &'a str,
    pub match_indices: &'a [usize],
}

/// Input-driven fuzzy picker popup (Command Palette / Quick Open).
pub struct PaletteView<'a> {
    pub title: &'a str,
    pub query: &'a str,
    pub items: &'a [PaletteItemView<'a>],
    pub selected: usize,
    pub footer: &'a str,
    pub status: Option<&'a str>,
}

/// State of the in-editor find/replace bar.
pub struct FindBarView<'a> {
    pub query: &'a str,
    pub replacement: &'a str,
    pub replace_mode: bool,
    pub query_focused: bool,
    pub replace_focused: bool,
    pub case_sensitive: bool,
    pub regex: bool,
    pub matches: &'a [FindMatch],
    pub current: Option<usize>,
    pub error: Option<&'a str>,
}

/// One hit row rendered under a file header in global search results.
#[derive(Debug, Clone, Copy)]
pub struct SearchHitView<'a> {
    pub line: usize,
    pub column: usize,
    pub text: &'a str,
    /// Character-column highlight ranges within `text`.
    pub spans: &'a [(usize, usize)],
}

/// One file group in global search results.
pub struct SearchFileView<'a> {
    pub relative_path: &'a str,
    pub matches: &'a [SearchHitView<'a>],
}

/// Modal global search panel state.
pub struct GlobalSearchView<'a> {
    pub query: &'a str,
    pub regex: bool,
    pub case_sensitive: bool,
    pub status: &'a str,
    pub files: &'a [SearchFileView<'a>],
    pub selected_match: usize,
    pub loading: bool,
}

/// Diagnostic severity rendered in the gutter, summaries and Problems panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl DiagnosticSeverity {
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Error => "✖",
            Self::Warning => "⚠",
            Self::Information => "ℹ",
            Self::Hint => "·",
        }
    }
}

/// One diagnostic attached to an editor line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticView {
    pub line: usize,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
}

/// Active-file or workspace diagnostic totals shown in the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiagnosticCounts {
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
}

/// Language server lifecycle shown in the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspStatusState {
    Starting,
    Ready,
    Offline,
}

/// Status-bar language server indicator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspStatusView {
    pub server: String,
    pub state: LspStatusState,
}

/// Lightweight floating hover popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverView<'a> {
    pub title: &'a str,
    pub text: &'a str,
    pub anchor: Option<(u16, u16)>,
}

/// One row in the bottom Problems panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProblemView<'a> {
    pub relative_path: &'a str,
    /// Zero-based line number; rendered as `line + 1`.
    pub line: usize,
    pub severity: DiagnosticSeverity,
    pub message: &'a str,
    pub source: Option<&'a str>,
}

/// Bottom Problems panel state.
pub struct ProblemsView<'a> {
    pub items: &'a [ProblemView<'a>],
    pub selected: usize,
    pub focused: bool,
}

/// One completion row rendered in the completion popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionItemView<'a> {
    pub label: &'a str,
    pub kind_glyph: &'a str,
    pub kind_label: &'a str,
    pub detail: Option<&'a str>,
}

/// Completion popup state anchored near the editor cursor.
pub struct CompletionView<'a> {
    pub items: &'a [CompletionItemView<'a>],
    pub selected: usize,
    pub filter: &'a str,
}

/// One parameter label in a signature-help popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureParameterView<'a> {
    pub label: &'a str,
}

/// Lightweight one/two-line signature-help popup.
pub struct SignatureView<'a> {
    pub signature: &'a str,
    pub documentation: Option<&'a str>,
    pub parameters: &'a [SignatureParameterView<'a>],
    pub active_parameter: Option<usize>,
}

/// Floating rename symbol input prompt.
pub struct RenamePromptView<'a> {
    pub original: &'a str,
    pub input: &'a str,
    pub select_all: bool,
}

/// One row in the code-action picker popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeActionItemView<'a> {
    pub title: &'a str,
    pub kind_label: &'a str,
    pub icon: &'a str,
    pub preferred: bool,
}

/// Code-action list popup anchored near the editor cursor.
pub struct CodeActionView<'a> {
    pub items: &'a [CodeActionItemView<'a>],
    pub selected: usize,
}

/// M4/M5 code-intelligence rendering data (diagnostics, hover, Problems and
/// LSP phase-2 popups).
pub struct CodeIntelView<'a> {
    pub primary_diagnostics: &'a [DiagnosticView],
    pub secondary_diagnostics: &'a [DiagnosticView],
    pub diagnostic_counts: Option<DiagnosticCounts>,
    pub lsp_status: Option<LspStatusView>,
    pub hover: Option<HoverView<'a>>,
    pub problems: Option<ProblemsView<'a>>,
    pub problems_focused: bool,
    pub completion: Option<CompletionView<'a>>,
    pub signature: Option<SignatureView<'a>>,
    pub rename: Option<RenamePromptView<'a>>,
    pub code_actions: Option<CodeActionView<'a>>,
}

impl CodeIntelView<'_> {
    /// Whether an active code-intelligence overlay hides the hardware editor
    /// cursor (hover, focused Problems, completion, rename or code actions).
    pub(crate) fn suppresses_editor_cursor(&self) -> bool {
        self.hover.is_some()
            || self.problems_focused
            || self.completion.is_some()
            || self.rename.is_some()
            || self.code_actions.is_some()
    }
}

/// Immutable per-frame application view consumed by the renderer.
/// Menus available in the VSCode-style top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TopMenu {
    File,
    Edit,
    Selection,
    View,
    Go,
    Terminal,
    Help,
}

impl TopMenu {
    pub const ALL: [TopMenu; 7] = [
        TopMenu::File,
        TopMenu::Edit,
        TopMenu::Selection,
        TopMenu::View,
        TopMenu::Go,
        TopMenu::Terminal,
        TopMenu::Help,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Edit => "Edit",
            Self::Selection => "Selection",
            Self::View => "View",
            Self::Go => "Go",
            Self::Terminal => "Terminal",
            Self::Help => "Help",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|menu| *menu == self).unwrap_or(0)
    }
}

/// One command row inside an open top-bar dropdown menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopMenuItemView<'a> {
    pub label: &'a str,
    pub hint: &'a str,
}

/// Open top-bar dropdown menu state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopMenuView<'a> {
    pub menu: TopMenu,
    pub items: &'a [TopMenuItemView<'a>],
    pub selected: usize,
}

/// State rendered by the VSCode-style top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TopBarView<'a> {
    pub menu: Option<TopMenuView<'a>>,
    pub back_enabled: bool,
    pub forward_enabled: bool,
    pub sidebar_visible: bool,
    pub dock_visible: bool,
    pub dock_maximized: bool,
    pub bottom_panel_open: bool,
    pub split_active: bool,
}

/// Visual severity for one Output panel entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLevel {
    Info,
    Warn,
    Error,
}

/// One line shown in the bottom Output panel.
#[derive(Debug, Clone, Copy)]
pub struct OutputLineView<'a> {
    pub level: OutputLevel,
    pub source: &'a str,
    pub message: &'a str,
}

/// Contents and scroll state of the Output panel. `scroll` is measured in
/// lines scrolled up from the tail (0 follows the newest line).
#[derive(Debug, Clone, Copy, Default)]
pub struct OutputView<'a> {
    pub lines: &'a [OutputLineView<'a>],
    pub scroll: usize,
    pub focused: bool,
}

/// Source Control sidebar state passed to the renderer.
pub struct ScmPanelView<'a> {
    pub repo_available: bool,
    pub status: Option<&'a ScmStatus>,
    pub error: Option<&'a str>,
    pub selected: usize,
    pub commit_message: &'a str,
    pub commit_focused: bool,
}

pub struct View<'a> {
    pub focus: Focus,
    pub config: &'a Config,
    pub workspace_name: &'a str,
    pub tree: &'a kurode_core::FileTree,
    pub explorer_scroll: usize,
    pub tabs: &'a [EditorTabView<'a>],
    pub active_tab: Option<usize>,
    pub terminals: &'a TerminalManager,
    pub active_terminal: Option<SessionId>,
    pub terminal_selection: Option<((u16, u16), (u16, u16))>,
    pub terminal_states: &'a [(SessionId, ActivityState)],
    pub review: Option<ReviewView<'a>>,
    pub primary_syntax: Option<&'a LineHighlights>,
    pub secondary_editor: Option<SecondaryEditorView<'a>>,
    pub active_group: usize,
    pub find_bar: Option<FindBarView<'a>>,
    pub palette: Option<PaletteView<'a>>,
    pub global_search: Option<GlobalSearchView<'a>>,
    pub code_intel: Option<CodeIntelView<'a>>,
    pub overlay: Option<&'a OverlayModel>,
    pub toast: Option<ToastView<'a>>,
    pub top_bar: TopBarView<'a>,
    pub bottom_panel_tab: BottomPanelTab,
    pub output: OutputView<'a>,
    pub panel_terminal: Option<SessionId>,
    pub panel_terminal_focused: bool,
    pub sidebar_view: SidebarView,
    pub scm: Option<ScmPanelView<'a>>,
}

/// Clickable region produced during rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    TopMenu { menu: TopMenu },
    TopMenuItem { index: usize },
    TopMenuPanel,
    TopSearch,
    TopNavBack,
    TopNavForward,
    TopToggleSidebar,
    TopToggleAiDock,
    TopToggleBottomPanel,
    TopSplitEditor,
    ActivityExplorer,
    ActivitySourceControl,
    ActivityTheme,
    ScmRefresh,
    ScmCommitInput,
    ScmCommitButton,
    ScmFile { index: usize },
    ScmStageAction { index: usize },
    SidebarEntry { index: usize },
    Separator(SeparatorKind),
    EditorTab { index: usize },
    EditorTabClose { index: usize },
    EditorTabPrev,
    EditorTabNext,
    EditorContent,
    SecondaryEditorTab { index: usize },
    SecondaryEditorTabClose { index: usize },
    SecondaryEditorTabPrev,
    SecondaryEditorTabNext,
    SecondaryEditorContent,
    FindFieldQuery,
    FindFieldReplace,
    FindToggleCase,
    FindToggleRegex,
    FindPrev,
    FindNext,
    FindClose,
    FindReplace,
    FindReplaceAll,
    PaletteItem { index: usize },
    SearchToggleCase,
    SearchToggleRegex,
    SearchResult { index: usize },
    ProblemsPanel,
    BottomPanelTab { tab: BottomPanelTab },
    BottomPanelContent,
    ProblemItem { index: usize },
    CompletionItem { index: usize },
    CodeActionItem { index: usize },
    DockTab { id: SessionId },
    DockTabClose { id: SessionId },
    DockTabPrev,
    DockTabNext,
    DockCollapseButton,
    DockMaximizeButton,
    DockNewButton,
    DockContent,
    ReviewAccept,
    ReviewReject,
    ReviewPrev,
    ReviewNext,
    ReviewAcceptAll,
    ReviewRejectAll,
    ReviewOpenDiff,
    ReviewToggleLayout,
    DiffLayoutUnified,
    DiffLayoutSideBySide,
    DiffClose,
    DiffOpenFile,
    DiffToggleStage,
    ConflictReload,
    ConflictDiff,
    ConflictKeepMine,
    OverlayBackdrop,
    OverlayPanel,
    OverlayItem { index: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRegion {
    pub target: HitTarget,
    pub rect: Rect,
}

#[derive(Debug, Clone, Default)]
pub struct HitMap {
    regions: Vec<HitRegion>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.regions.clear();
    }

    pub fn push(&mut self, target: HitTarget, rect: Rect) {
        if rect.width > 0 && rect.height > 0 {
            self.regions.push(HitRegion { target, rect });
        }
    }

    pub fn regions(&self) -> &[HitRegion] {
        &self.regions
    }

    /// Return the topmost target under a terminal cell.
    pub fn hit(&self, x: u16, y: u16) -> Option<&HitTarget> {
        self.regions
            .iter()
            .rev()
            .find(|region| rect_contains(region.rect, x, y))
            .map(|region| &region.target)
    }
}

pub(crate) fn activity_for(view: &View<'_>, id: SessionId) -> ActivityState {
    view.terminal_states
        .iter()
        .find(|(candidate, _)| *candidate == id)
        .map(|(_, state)| *state)
        .unwrap_or(ActivityState::Ready)
}

pub(crate) fn activity_color(state: ActivityState, theme: &Theme) -> Color {
    match state {
        ActivityState::Active => theme.accent_green,
        ActivityState::Attention => theme.accent_amber,
        ActivityState::Ready => theme.fg_muted,
    }
}

/// Whether a modal surface is open above the editor/terminal panes.
pub(crate) fn modal_overlay_open(view: &View<'_>) -> bool {
    view.overlay.is_some()
        || view.palette.is_some()
        || view.global_search.is_some()
        || view.top_bar.menu.is_some()
}

/// Modifier for active surfaces; transparent themes have no hover background,
/// so underline keeps the active state distinguishable.
fn active_emphasis(theme: &Theme) -> Modifier {
    if theme.transparent_background || theme.bg_hover == Color::Reset {
        Modifier::BOLD | Modifier::UNDERLINED
    } else {
        Modifier::BOLD
    }
}

pub(crate) fn render_frame(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
    cursor: &mut Option<(u16, u16)>,
) {
    render_top_bar(buffer, layout, theme, view, hits);
    render_activity(buffer, layout, theme, view, hits);
    render_sidebar(buffer, layout, theme, view, hits);
    render_separators(buffer, layout, theme, view, hits);
    let primary_anchor = render_editor(buffer, layout, theme, view, hits, cursor, 0);
    let secondary_anchor = if layout.secondary_editor.is_some() {
        render_editor(buffer, layout, theme, view, hits, cursor, 1)
    } else {
        None
    };
    let dock_needs_snapshot =
        layout.ai_dock.is_some() && layout.dock_content.width > 0 && layout.dock_content.height > 0;
    let active_snapshot = if dock_needs_snapshot {
        view.active_terminal
            .and_then(|id| view.terminals.snapshot(id))
    } else {
        None
    };
    render_dock(
        buffer,
        layout,
        theme,
        view,
        active_snapshot.as_deref(),
        hits,
        cursor,
    );
    if let Some(panel_rect) = layout.bottom_panel {
        crate::m4_render::render_bottom_panel(
            buffer,
            panel_rect,
            theme,
            view.bottom_panel_tab,
            Some(view),
            hits,
            cursor,
        );
    }
    render_status_bar(buffer, layout, theme, view);
    if let Some(intel) = view.code_intel.as_ref() {
        let (editor_area, group_anchor) =
            if view.active_group == 1 && layout.secondary_editor.is_some() {
                (layout.secondary_editor_content, secondary_anchor)
            } else {
                (layout.editor_content, primary_anchor)
            };
        if let Some(signature) = intel.signature.as_ref() {
            crate::m5_render::render_signature(buffer, editor_area, theme, signature, group_anchor);
        }
        if let Some(hover) = intel.hover.as_ref() {
            crate::m4_render::render_hover(
                buffer,
                editor_area,
                theme,
                hover,
                hover.anchor.or(group_anchor),
            );
        }
        if let Some(completion) = intel.completion.as_ref() {
            crate::m5_render::render_completion(
                buffer,
                editor_area,
                theme,
                completion,
                group_anchor,
                hits,
            );
        }
        if let Some(code_actions) = intel.code_actions.as_ref() {
            crate::m5_render::render_code_actions(
                buffer,
                editor_area,
                theme,
                code_actions,
                group_anchor,
                hits,
            );
        }
        if let Some(rename) = intel.rename.as_ref() {
            crate::m5_render::render_rename_prompt(
                buffer,
                editor_area,
                theme,
                rename,
                group_anchor,
            );
        }
    }
    if let Some(overlay) = view.overlay {
        render_overlay(buffer, layout, theme, overlay, hits);
    }
    if let Some(palette) = view.palette.as_ref() {
        crate::m3_render::render_palette(buffer, layout.area, theme, palette, hits);
    }
    if let Some(search) = view.global_search.as_ref() {
        crate::m3_render::render_global_search(buffer, layout.area, theme, search, hits);
    }
    if let Some(toast) = view.toast {
        render_toast(buffer, layout, theme, toast);
    }
    render_top_menu(buffer, layout, theme, view, hits);
    let code_intel_cursor_hidden = view
        .code_intel
        .as_ref()
        .is_some_and(CodeIntelView::suppresses_editor_cursor);
    let find_hides_cursor = view.find_bar.is_some() && view.focus != Focus::AiDock;
    if find_hides_cursor
        || view.palette.is_some()
        || view.global_search.is_some()
        || view.overlay.is_some()
        || view.top_bar.menu.is_some()
        || code_intel_cursor_hidden
        || view.output.focused
    {
        *cursor = None;
    }
}

fn render_top_bar(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    let area = layout.top_bar;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let y = area.y;
    fill(
        buffer,
        area,
        Style::default().bg(theme.bg_status).fg(theme.fg_primary),
    );
    let icon_style = view.config.ui.icons;
    let open_menu = view.top_bar.menu.map(|menu| menu.menu);
    let ai_icon = if view.top_bar.dock_visible || view.top_bar.dock_maximized {
        icons::topbar_ai_icon(icon_style)
    } else {
        let restore = icons::topbar_ai_restore_icon(icon_style);
        if UnicodeWidthStr::width(restore) as u16 + 2 <= area.width {
            restore
        } else {
            "+"
        }
    };

    // Right-aligned layout controls. The AI Dock toggle is rightmost so it
    // remains reachable on narrow terminals and after the dock is collapsed.
    let controls: [(HitTarget, &'static str, bool); 4] = [
        (
            HitTarget::TopToggleAiDock,
            ai_icon,
            view.top_bar.dock_visible || view.top_bar.dock_maximized,
        ),
        (
            HitTarget::TopToggleSidebar,
            icons::topbar_sidebar_icon(icon_style),
            view.top_bar.sidebar_visible,
        ),
        (
            HitTarget::TopToggleBottomPanel,
            icons::topbar_panel_icon(icon_style),
            view.top_bar.bottom_panel_open,
        ),
        (
            HitTarget::TopSplitEditor,
            icons::topbar_split_icon(icon_style),
            view.top_bar.split_active,
        ),
    ];
    let mut right_x = area.right();
    for (target, icon, active) in controls {
        let width = UnicodeWidthStr::width(icon) as u16 + 2;
        if width == 0 || width > right_x.saturating_sub(area.x) {
            // Skip a control that does not fit and keep trying the smaller
            // ones further left instead of abandoning the whole row.
            continue;
        }
        let x = right_x.saturating_sub(width);
        let rect = Rect::new(x, y, width, 1);
        let bg = if active {
            theme.bg_hover
        } else {
            theme.bg_status
        };
        let fg = if active {
            theme.fg_accent
        } else {
            theme.fg_primary
        };
        let style = if active {
            Style::default()
                .fg(fg)
                .bg(bg)
                .add_modifier(active_emphasis(theme))
        } else {
            Style::default().fg(fg).bg(bg)
        };
        fill(buffer, rect, style);
        draw_text(buffer, x + 1, y, icon, rect.right(), style);
        hits.push(target, rect);
        right_x = x;
    }

    let mut x = area.x;
    let brand = "◆ Kurode";
    let brand_width = UnicodeWidthStr::width(brand) as u16;
    if x + brand_width + 2 <= right_x {
        draw_text(
            buffer,
            x + 1,
            y,
            brand,
            right_x,
            Style::default()
                .fg(theme.fg_accent)
                .bg(theme.bg_status)
                .add_modifier(Modifier::BOLD),
        );
        x += brand_width + 2;
    }

    let menu_limit = right_x.saturating_sub(2);
    for menu in TopMenu::ALL {
        let label = menu.label();
        let width = UnicodeWidthStr::width(label) as u16 + 2;
        if x + width > menu_limit {
            break;
        }
        let rect = Rect::new(x, y, width, 1);
        let active = open_menu == Some(menu);
        let style = if active {
            Style::default()
                .fg(theme.fg_bright)
                .bg(theme.bg_hover)
                .add_modifier(active_emphasis(theme))
        } else {
            Style::default().fg(theme.fg_primary).bg(theme.bg_status)
        };
        fill(buffer, rect, style);
        draw_text(buffer, x + 1, y, label, rect.right(), style);
        hits.push(HitTarget::TopMenu { menu }, rect);
        x += width;
    }

    let available = right_x.saturating_sub(x);
    if available >= 12 {
        let arrow_style = |enabled: bool| {
            if enabled {
                Style::default().fg(theme.fg_primary).bg(theme.bg_status)
            } else {
                Style::default().fg(theme.fg_muted).bg(theme.bg_status)
            }
        };
        let mut nav_x = x + 1;
        let back_rect = Rect::new(nav_x, y, 3, 1);
        draw_text(
            buffer,
            nav_x + 1,
            y,
            "←",
            back_rect.right(),
            arrow_style(view.top_bar.back_enabled),
        );
        hits.push(HitTarget::TopNavBack, back_rect);
        nav_x += 3;
        let forward_rect = Rect::new(nav_x, y, 3, 1);
        draw_text(
            buffer,
            nav_x + 1,
            y,
            "→",
            forward_rect.right(),
            arrow_style(view.top_bar.forward_enabled),
        );
        hits.push(HitTarget::TopNavForward, forward_rect);
        nav_x += 3;

        let search_left = nav_x + 1;
        let search_right = right_x.saturating_sub(1);
        if search_right > search_left {
            let region_width = search_right - search_left;
            let placeholder = "⌕ Search files (Ctrl+P)";
            let placeholder_width = UnicodeWidthStr::width(placeholder) as u16;
            if region_width >= placeholder_width.saturating_add(2) {
                let width = 46.min(region_width);
                let x = search_left + (region_width - width) / 2;
                let rect = Rect::new(x, y, width, 1);
                let style = Style::default().bg(theme.bg_editor).fg(theme.fg_muted);
                fill(buffer, rect, style);
                draw_text(
                    buffer,
                    x + 1,
                    y,
                    placeholder,
                    rect.right().saturating_sub(1),
                    style,
                );
                hits.push(HitTarget::TopSearch, rect);
            } else if region_width >= 3 {
                let width = 3u16.min(region_width);
                let x = search_left + (region_width - width) / 2;
                let rect = Rect::new(x, y, width, 1);
                let style = Style::default().bg(theme.bg_editor).fg(theme.fg_muted);
                fill(buffer, rect, style);
                draw_text(buffer, x + 1, y, "⌕", x + 2, style);
                hits.push(HitTarget::TopSearch, rect);
            }
        }
    }
}

fn render_top_menu(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    let Some(menu) = view.top_bar.menu else {
        return;
    };
    let area = layout.area;
    if area.width < 8 || area.height < 4 {
        return;
    }
    let items = menu.items;
    let desired_width = items
        .iter()
        .map(|item| {
            UnicodeWidthStr::width(item.label) as u16 + UnicodeWidthStr::width(item.hint) as u16 + 6
        })
        .max()
        .unwrap_or(18)
        .max(20);
    let width = desired_width.min(area.width.saturating_sub(2)).max(8);
    let below = area.bottom().saturating_sub(layout.top_bar.bottom());
    if below < 3 {
        return;
    }
    let rows_capacity = (below - 2) as usize;
    let visible_rows = items.len().min(rows_capacity).max(1);
    let height = (visible_rows as u16 + 2).min(below);
    let anchor_x = hits
        .regions()
        .iter()
        .find(|region| region.target == HitTarget::TopMenu { menu: menu.menu })
        .map(|region| region.rect.x)
        .unwrap_or(area.x + 2);
    let x = anchor_x.min(area.right().saturating_sub(width));
    let y = layout.top_bar.bottom();
    let rect = Rect::new(x, y, width, height);
    clear_rect(
        buffer,
        rect,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, rect, theme.border_focused, theme.bg_panel);
    hits.push(HitTarget::TopMenuPanel, rect);
    let visible_rows = height.saturating_sub(2) as usize;
    if visible_rows == 0 {
        return;
    }
    if items.is_empty() {
        draw_text(
            buffer,
            rect.x + 2,
            rect.y + 1,
            "No commands",
            rect.right().saturating_sub(2),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
        return;
    }
    let selected = menu.selected.min(items.len() - 1);
    let start = if items.len() <= visible_rows {
        0
    } else {
        selected
            .saturating_sub(visible_rows.saturating_sub(1))
            .min(items.len() - visible_rows)
    };
    for (row, index) in (start..items.len()).take(visible_rows).enumerate() {
        let item = &items[index];
        let row_y = rect.y + 1 + row as u16;
        let row_rect = Rect::new(rect.x + 1, row_y, rect.width.saturating_sub(2), 1);
        let is_selected = index == selected;
        let bg = if is_selected {
            theme.bg_hover
        } else {
            theme.bg_panel
        };
        let fg = if is_selected {
            theme.fg_bright
        } else {
            theme.fg_primary
        };
        let row_modifier = if is_selected {
            active_emphasis(theme)
        } else {
            Modifier::empty()
        };
        fill(
            buffer,
            row_rect,
            Style::default().bg(bg).fg(fg).add_modifier(row_modifier),
        );
        let hint_width = UnicodeWidthStr::width(item.hint) as u16;
        let hint_x = (!item.hint.is_empty() && row_rect.width > hint_width + 2)
            .then(|| row_rect.right().saturating_sub(hint_width + 1));
        let label_x = row_rect.x + 1;
        let label_max_x = hint_x
            .map(|hint_x| hint_x.saturating_sub(1))
            .unwrap_or_else(|| row_rect.right().saturating_sub(1));
        if label_max_x > label_x {
            let label = truncate_display(item.label, label_max_x.saturating_sub(label_x) as usize);
            draw_text(
                buffer,
                label_x,
                row_y,
                &label,
                label_max_x,
                Style::default().bg(bg).fg(fg).add_modifier(row_modifier),
            );
        }
        if let Some(hint_x) = hint_x {
            draw_text(
                buffer,
                hint_x,
                row_y,
                item.hint,
                row_rect.right().saturating_sub(1),
                Style::default()
                    .bg(bg)
                    .fg(theme.fg_muted)
                    .add_modifier(row_modifier),
            );
        }
        hits.push(HitTarget::TopMenuItem { index }, row_rect);
    }
}

fn render_activity(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    let rect = layout.activity;
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    fill(buffer, rect, Style::default().bg(theme.bg_activity));
    let icons_style = view.config.ui.icons;
    let active_column = !layout.dock_maximized;
    let explorer_active = active_column && view.sidebar_view == SidebarView::Explorer;
    let scm_active = active_column && view.sidebar_view == SidebarView::SourceControl;
    hits.push(HitTarget::ActivityExplorer, rect);

    let icon = icons::explorer_activity_icon(icons_style);
    let icon_width = UnicodeWidthStr::width(icon) as u16;
    let icon_x = rect.x + rect.width.saturating_sub(icon_width) / 2;
    let icon_y = rect.y;
    let icon_style = if explorer_active {
        Style::default()
            .fg(theme.fg_accent)
            .bg(theme.bg_activity)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.fg_muted).bg(theme.bg_activity)
    };
    draw_text(buffer, icon_x, icon_y, icon, rect.right(), icon_style);

    // Active view indicator bars.
    if explorer_active && view.focus == Focus::Explorer {
        buffer.cell_mut((rect.x, icon_y)).map(|cell| {
            cell.set_symbol("▎")
                .set_style(Style::default().fg(theme.fg_accent).bg(theme.bg_activity))
        });
    } else if explorer_active && !view.tree.entries().is_empty() {
        // Keep a subtle marker for the open Explorer view.
        buffer.cell_mut((rect.x, icon_y)).map(|cell| {
            cell.set_symbol("▏").set_style(
                Style::default()
                    .fg(theme.border_focused)
                    .bg(theme.bg_activity),
            )
        });
    }

    // Source Control icon directly below Explorer.
    let scm_y = rect.y.saturating_add(2);
    let theme_reserved = u16::from(rect.height >= 4);
    if rect.height >= 3 && scm_y < rect.bottom().saturating_sub(theme_reserved) {
        let scm_row = Rect::new(rect.x, scm_y, rect.width, 1);
        hits.push(HitTarget::ActivitySourceControl, scm_row);
        let scm_icon = icons::source_control_activity_icon(icons_style);
        let scm_width = UnicodeWidthStr::width(scm_icon) as u16;
        let scm_x = rect.x + rect.width.saturating_sub(scm_width) / 2;
        let scm_style = if scm_active {
            Style::default()
                .fg(theme.fg_accent)
                .bg(theme.bg_activity)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg_muted).bg(theme.bg_activity)
        };
        draw_text(buffer, scm_x, scm_y, scm_icon, rect.right(), scm_style);
        let scm_has_status = view
            .scm
            .as_ref()
            .is_some_and(|scm| scm.status.is_some_and(|status| status.change_count() > 0));
        if scm_active && view.focus == Focus::Explorer {
            buffer.cell_mut((rect.x, scm_y)).map(|cell| {
                cell.set_symbol("▎")
                    .set_style(Style::default().fg(theme.fg_accent).bg(theme.bg_activity))
            });
        } else if scm_active && scm_has_status {
            buffer.cell_mut((rect.x, scm_y)).map(|cell| {
                cell.set_symbol("▏").set_style(
                    Style::default()
                        .fg(theme.border_focused)
                        .bg(theme.bg_activity),
                )
            });
        }
    }

    // Theme picker icon pinned to the bottom of the activity bar.
    if rect.height >= 4 {
        let theme_icon = icons::theme_activity_icon(icons_style);
        let theme_w = UnicodeWidthStr::width(theme_icon) as u16;
        let theme_x = rect.x + rect.width.saturating_sub(theme_w) / 2;
        let theme_y = rect.bottom() - 1;
        draw_text(
            buffer,
            theme_x,
            theme_y,
            theme_icon,
            rect.right(),
            Style::default().fg(theme.fg_muted).bg(theme.bg_activity),
        );
        hits.push(
            HitTarget::ActivityTheme,
            Rect::new(rect.x, theme_y, rect.width, 1),
        );
    }
}

fn render_sidebar(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    let Some(sidebar) = layout.sidebar else {
        return;
    };
    fill(
        buffer,
        sidebar,
        Style::default().bg(theme.bg_sidebar).fg(theme.fg_primary),
    );
    buffer.cell_mut((sidebar.x, sidebar.y)).map(|cell| {
        cell.set_symbol(" ")
            .set_style(Style::default().bg(theme.bg_sidebar))
    });

    // Header row: folder icon + workspace name, or Source Control header.
    let header_style = Style::default()
        .fg(theme.fg_muted)
        .bg(theme.bg_sidebar)
        .add_modifier(Modifier::BOLD);
    if view.sidebar_view == SidebarView::SourceControl {
        let icons_style = view.config.ui.icons;
        let header_icon = icons::source_control_activity_icon(icons_style);
        let refresh_icon = icons::scm_refresh_icon(icons_style);
        let refresh_width = UnicodeWidthStr::width(refresh_icon) as u16;
        let header_right = if sidebar.width >= refresh_width + 8 {
            let refresh_x = sidebar.right().saturating_sub(refresh_width + 1);
            draw_text(
                buffer,
                refresh_x,
                sidebar.y,
                refresh_icon,
                sidebar.right().saturating_sub(1),
                Style::default().fg(theme.fg_muted).bg(theme.bg_sidebar),
            );
            let hit_x = refresh_x.saturating_sub(1).max(sidebar.x);
            hits.push(
                HitTarget::ScmRefresh,
                Rect::new(hit_x, sidebar.y, sidebar.right().saturating_sub(hit_x), 1),
            );
            refresh_x.saturating_sub(1)
        } else {
            sidebar.right().saturating_sub(1)
        };
        let raw_header = format!("{header_icon} SOURCE CONTROL");
        let header_max = header_right.saturating_sub(sidebar.x + 1) as usize;
        let header = truncate_display(&raw_header, header_max);
        draw_text(
            buffer,
            sidebar.x + 1,
            sidebar.y,
            &header,
            header_right,
            header_style,
        );
    } else {
        let header_icon = icons::file_glyph(view.workspace_name, true, true, view.config.ui.icons);
        let raw_header = format!("{} {}", header_icon, view.workspace_name.to_uppercase());
        let header_max = sidebar.width.saturating_sub(2) as usize;
        let header = truncate_display(&raw_header, header_max);
        draw_text(
            buffer,
            sidebar.x + 1,
            sidebar.y,
            &header,
            sidebar.right().saturating_sub(1),
            header_style,
        );
    }

    let entries_rect = layout.sidebar_entries;
    if entries_rect.width == 0 || entries_rect.height == 0 {
        return;
    }
    fill(
        buffer,
        entries_rect,
        Style::default().bg(theme.bg_sidebar).fg(theme.fg_primary),
    );
    if view.sidebar_view == SidebarView::SourceControl {
        render_scm_sidebar(buffer, entries_rect, theme, view, hits);
        return;
    }
    let entries = view.tree.entries();
    if entries.is_empty() {
        draw_text(
            buffer,
            entries_rect.x + 2,
            entries_rect.y,
            "No files in workspace",
            entries_rect.right().saturating_sub(2),
            Style::default().fg(theme.fg_muted).bg(theme.bg_sidebar),
        );
        return;
    }

    let height = entries_rect.height as usize;
    let has_scrollbar = entries.len() > height && entries_rect.width >= 6;
    let entry_width = if has_scrollbar {
        entries_rect.width - 1
    } else {
        entries_rect.width
    };
    let max_start = entries.len().saturating_sub(height);
    let start = view.explorer_scroll.min(max_start);
    let icon_style = view.config.ui.icons;
    for (row, index) in (start..entries.len()).take(height).enumerate() {
        let entry = &entries[index];
        let y = entries_rect.y + row as u16;
        let selected = index == view.tree.selected_index();
        let focused = view.focus == Focus::Explorer;
        let row_rect = Rect::new(entries_rect.x, y, entry_width, 1);
        let bg = if selected {
            if focused {
                theme.bg_selection
            } else {
                theme.bg_hover
            }
        } else {
            theme.bg_sidebar
        };
        fill(
            buffer,
            row_rect,
            Style::default().bg(bg).fg(theme.fg_primary),
        );
        hits.push(HitTarget::SidebarEntry { index }, row_rect);

        if selected && focused {
            buffer.cell_mut((row_rect.x, y)).map(|cell| {
                cell.set_symbol("▎")
                    .set_style(Style::default().fg(theme.fg_accent).bg(bg))
            });
        }

        let git_marker = view.review.as_ref().and_then(|review| {
            if entry.is_dir {
                review
                    .git_status
                    .has_changes_under(&entry.path)
                    .then_some(("●", theme.accent_amber))
            } else {
                review
                    .git_status
                    .get(&entry.path)
                    .map(|change| (change.symbol(), git_change_color(change, theme)))
            }
        });
        let marker = git_marker.or_else(|| {
            review_pending_marker(view, &entry.path, entry.is_dir)
                .then_some(("●", theme.accent_amber))
        });
        let content_right = if marker.is_some() {
            row_rect.right().saturating_sub(2)
        } else {
            row_rect.right()
        };
        let indent = (entry.depth as u16 * 2).min(row_rect.width.saturating_sub(8));
        let mut x = row_rect.x + 1 + indent;
        let disclosure = icons::disclosure_glyph(entry.is_dir, entry.expanded, icon_style);
        draw_text(
            buffer,
            x,
            y,
            disclosure,
            content_right,
            Style::default().fg(theme.fg_muted).bg(bg),
        );
        x = x.saturating_add(UnicodeWidthStr::width(disclosure) as u16);
        x = x.saturating_add(1);

        let glyph = icons::file_glyph(&entry.name, entry.is_dir, entry.expanded, icon_style);
        let tone = icons::icon_tone(&entry.name, entry.is_dir);
        let glyph_color = tone_color(tone, theme);
        let glyph_width = UnicodeWidthStr::width(glyph) as u16;
        draw_text(
            buffer,
            x,
            y,
            glyph,
            content_right,
            Style::default().fg(glyph_color).bg(bg),
        );
        x = x.saturating_add(glyph_width);
        if glyph_width > 0 {
            x = x.saturating_add(1);
        }
        if x < content_right {
            let name_style = Style::default()
                .fg(if selected {
                    theme.fg_bright
                } else {
                    theme.fg_primary
                })
                .bg(bg);
            let max_name = content_right.saturating_sub(x) as usize;
            let display_name = truncate_display(&entry.name, max_name);
            draw_text(buffer, x, y, &display_name, content_right, name_style);
        }
        if let Some((symbol, color)) = marker {
            let marker_x = row_rect.right().saturating_sub(2);
            draw_text(
                buffer,
                marker_x,
                y,
                symbol,
                row_rect.right(),
                Style::default().fg(color).bg(bg),
            );
        }
    }
    if has_scrollbar {
        render_scrollbar(
            buffer,
            entries_rect.right() - 1,
            entries_rect.y,
            entries_rect.height,
            entries.len(),
            height,
            start,
            theme.bg_sidebar,
            theme,
        );
    }
}

fn scm_group_color(group: ScmGroup, theme: &Theme) -> Color {
    match group {
        ScmGroup::Conflicts => theme.diag_error,
        ScmGroup::Staged => theme.accent_green,
        ScmGroup::Changes => theme.accent_amber,
        ScmGroup::Untracked => theme.accent_cyan,
    }
}

fn scm_change_color(kind: ScmChangeKind, theme: &Theme) -> Color {
    match kind {
        ScmChangeKind::Added | ScmChangeKind::Untracked => theme.accent_green,
        ScmChangeKind::Modified => theme.accent_amber,
        ScmChangeKind::Deleted | ScmChangeKind::Conflicted => theme.diag_error,
        ScmChangeKind::Renamed => theme.accent_blue,
        ScmChangeKind::TypeChanged => theme.accent_purple,
    }
}

fn render_scm_sidebar(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    let bg = theme.bg_sidebar;
    let Some(scm) = view.scm.as_ref() else {
        draw_text(
            buffer,
            area.x + 2,
            area.y,
            &truncate_display(
                "No Git repository in workspace",
                area.width.saturating_sub(4) as usize,
            ),
            area.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
        return;
    };
    if !scm.repo_available {
        draw_text(
            buffer,
            area.x + 2,
            area.y,
            &truncate_display("No Git repository", area.width.saturating_sub(4) as usize),
            area.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
        return;
    }
    if let Some(error) = scm.error {
        draw_text(
            buffer,
            area.x + 2,
            area.y,
            &truncate_display(
                "Source control error",
                area.width.saturating_sub(4) as usize,
            ),
            area.right().saturating_sub(1),
            Style::default()
                .fg(theme.diag_error)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        );
        if area.height >= 2 {
            draw_text(
                buffer,
                area.x + 2,
                area.y + 1,
                &truncate_display(error, area.width.saturating_sub(4) as usize),
                area.right().saturating_sub(1),
                Style::default().fg(theme.fg_muted).bg(bg),
            );
        }
        if area.height >= 3 {
            draw_text(
                buffer,
                area.x + 2,
                area.y + 2,
                "Press r to refresh",
                area.right().saturating_sub(1),
                Style::default().fg(theme.fg_muted).bg(bg),
            );
        }
        return;
    }
    let Some(status) = scm.status else {
        draw_text(
            buffer,
            area.x + 2,
            area.y,
            &truncate_display(
                "Loading source control…",
                area.width.saturating_sub(4) as usize,
            ),
            area.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
        return;
    };
    let icon_style = view.config.ui.icons;
    let y0 = area.y;

    // Branch and upstream summary.
    let branch = status.branch.as_deref().unwrap_or("(no branch)");
    let mut branch_line = format!("{} {}", icons::git_branch_icon(icon_style), branch);
    if let Some(upstream) = status.upstream.as_deref() {
        branch_line.push_str(" → ");
        branch_line.push_str(upstream);
    }
    if status.ahead > 0 || status.behind > 0 {
        branch_line.push_str(&format!(" ↑{} ↓{}", status.ahead, status.behind));
    }
    draw_text(
        buffer,
        area.x + 1,
        y0,
        &truncate_display(&branch_line, area.width.saturating_sub(2) as usize),
        area.right(),
        Style::default()
            .fg(theme.fg_bright)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
    );
    if area.height <= 1 {
        return;
    }

    // Commit message input box.
    let input_rect = Rect::new(area.x, y0 + 1, area.width, 1);
    let input_bg = if scm.commit_focused {
        theme.bg_selection
    } else {
        theme.bg_hover
    };
    fill(buffer, input_rect, Style::default().bg(input_bg));
    hits.push(HitTarget::ScmCommitInput, input_rect);
    let (marker, marker_color) = if scm.commit_focused {
        ("▎", theme.fg_accent)
    } else {
        ("│", theme.border_normal)
    };
    if let Some(cell) = buffer.cell_mut((area.x, y0 + 1)) {
        cell.set_symbol(marker)
            .set_style(Style::default().fg(marker_color).bg(input_bg));
    }
    let placeholder = "Message (click or m)";
    let input_width = area.width.saturating_sub(3) as usize;
    let (input_text, input_fg) = if scm.commit_message.is_empty() {
        (truncate_display(placeholder, input_width), theme.fg_muted)
    } else {
        (
            truncate_tail_display(scm.commit_message, input_width),
            theme.fg_bright,
        )
    };
    draw_text(
        buffer,
        area.x + 2,
        y0 + 1,
        &input_text,
        area.right().saturating_sub(1),
        Style::default().fg(input_fg).bg(input_bg),
    );
    if area.height <= 2 {
        return;
    }

    // Commit button.
    let staged_count = status.staged.len();
    let label = if staged_count > 0 {
        format!("✓ Commit ({staged_count})")
    } else {
        "Commit".to_owned()
    };
    let button_width =
        (UnicodeWidthStr::width(label.as_str()) as u16 + 2).min(area.width.saturating_sub(2));
    let button_rect = Rect::new(area.x + 1, y0 + 2, button_width, 1);
    let enabled = staged_count > 0;
    let button_bg = if enabled { theme.bg_hover } else { bg };
    fill(buffer, button_rect, Style::default().bg(button_bg));
    draw_text(
        buffer,
        area.x + 1,
        y0 + 2,
        &truncate_display(&label, button_width as usize),
        area.right().saturating_sub(1),
        Style::default()
            .fg(if enabled {
                theme.accent_green
            } else {
                theme.fg_muted
            })
            .bg(button_bg)
            .add_modifier(if enabled {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
    );
    if enabled {
        hits.push(HitTarget::ScmCommitButton, button_rect);
    }
    if area.height <= 3 {
        return;
    }

    draw_text(
        buffer,
        area.x,
        y0 + 3,
        &"─".repeat(area.width as usize),
        area.right(),
        Style::default().fg(theme.border_normal).bg(bg),
    );
    if area.height <= 4 {
        return;
    }
    let list_y = y0 + 4;
    let viewport_rows = area.bottom().saturating_sub(list_y) as usize;
    if viewport_rows == 0 {
        return;
    }

    let groups = [
        (ScmGroup::Conflicts, status.conflicted.as_slice()),
        (ScmGroup::Staged, status.staged.as_slice()),
        (ScmGroup::Changes, status.unstaged.as_slice()),
        (ScmGroup::Untracked, status.untracked.as_slice()),
    ];
    let entry_count: usize = groups.iter().map(|(_, changes)| changes.len()).sum();
    if entry_count == 0 {
        draw_text(
            buffer,
            area.x + 2,
            list_y,
            &truncate_display("Working tree clean", area.width.saturating_sub(4) as usize),
            area.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
        return;
    }
    let selected = scm.selected.min(entry_count - 1);
    let mut row_count = 0usize;
    let mut selected_row = 0usize;
    let mut entry_base = 0usize;
    for (_, changes) in &groups {
        if changes.is_empty() {
            continue;
        }
        row_count += 1;
        let first_item_row = row_count;
        row_count += changes.len();
        if selected >= entry_base && selected < entry_base + changes.len() {
            selected_row = first_item_row + (selected - entry_base);
        }
        entry_base += changes.len();
    }
    let max_start = row_count.saturating_sub(viewport_rows);
    let start = if selected_row >= viewport_rows {
        (selected_row + 1 - viewport_rows).min(max_start)
    } else {
        0
    };
    let visible_end = (start + viewport_rows).min(row_count);
    let mut row_index = 0usize;
    let mut entry_base = 0usize;
    for (group, changes) in groups.iter().copied() {
        if changes.is_empty() {
            continue;
        }
        let section_row = row_index;
        row_index += 1;
        if section_row >= start && section_row < visible_end {
            let y = list_y + (section_row - start) as u16;
            let disclosure = icons::disclosure_glyph(true, true, icon_style);
            let title = format!("{disclosure} {} ({})", group.title(), changes.len());
            draw_text(
                buffer,
                area.x + 1,
                y,
                &truncate_display(&title, area.width.saturating_sub(2) as usize),
                area.right().saturating_sub(1),
                Style::default()
                    .fg(scm_group_color(group, theme))
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
        for (local, change) in changes.iter().enumerate() {
            let item_row = row_index;
            row_index += 1;
            if item_row < start || item_row >= visible_end {
                continue;
            }
            let index = entry_base + local;
            let y = list_y + (item_row - start) as u16;
            let selected_item = index == selected;
            let focused = view.focus == Focus::Explorer;
            let row_rect = Rect::new(area.x, y, area.width, 1);
            let row_bg = if selected_item {
                if focused {
                    theme.bg_selection
                } else {
                    theme.bg_hover
                }
            } else {
                bg
            };
            fill(buffer, row_rect, Style::default().bg(row_bg));
            let action_width = 2.min(area.width.saturating_sub(1));
            let content_right = area.right().saturating_sub(action_width);
            hits.push(
                HitTarget::ScmFile { index },
                Rect::new(area.x, y, area.width.saturating_sub(action_width), 1),
            );
            if selected_item
                && focused
                && let Some(cell) = buffer.cell_mut((area.x, y))
            {
                cell.set_symbol("▎")
                    .set_style(Style::default().fg(theme.fg_accent).bg(row_bg));
            }
            let badge = change.status.symbol();
            draw_text(
                buffer,
                area.x + 1,
                y,
                badge,
                content_right,
                Style::default()
                    .fg(scm_change_color(change.status, theme))
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            );
            let path_text = change.path.to_string_lossy();
            let (dir, name) = match path_text.rfind('/') {
                Some(position) => (&path_text[..position], &path_text[position + 1..]),
                None => ("", path_text.as_ref()),
            };
            let mut x = area.x.saturating_add(3);
            if x < content_right {
                let available = content_right.saturating_sub(x) as usize;
                let name_text = truncate_display(name, available);
                let name_width = UnicodeWidthStr::width(name_text.as_str()) as u16;
                draw_text(
                    buffer,
                    x,
                    y,
                    &name_text,
                    content_right,
                    Style::default()
                        .fg(if selected_item {
                            theme.fg_bright
                        } else {
                            theme.fg_primary
                        })
                        .bg(row_bg),
                );
                x = x.saturating_add(name_width);
                if x + 1 < content_right && !dir.is_empty() {
                    x = x.saturating_add(1);
                    let available = content_right.saturating_sub(x) as usize;
                    let dir_text = truncate_display(dir, available);
                    draw_text(
                        buffer,
                        x,
                        y,
                        &dir_text,
                        content_right,
                        Style::default().fg(theme.muted_on(row_bg)).bg(row_bg),
                    );
                }
            }
            if action_width > 0 {
                let action_rect = Rect::new(content_right, y, action_width, 1);
                let (glyph, color) = if group.is_staged() {
                    (icons::scm_unstage_icon(icon_style), theme.muted_on(row_bg))
                } else {
                    (icons::scm_stage_icon(icon_style), theme.accent_green)
                };
                let glyph_width = UnicodeWidthStr::width(glyph) as u16;
                let action_x = content_right + action_width.saturating_sub(glyph_width) / 2;
                draw_text(
                    buffer,
                    action_x,
                    y,
                    glyph,
                    area.right(),
                    Style::default()
                        .fg(color)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                );
                hits.push(HitTarget::ScmStageAction { index }, action_rect);
            }
        }
        entry_base += changes.len();
    }
}
fn review_pending_marker(view: &View<'_>, path: &Path, is_dir: bool) -> bool {
    let Some(review) = view.review.as_ref() else {
        return false;
    };
    if review.pending_files.is_empty() {
        return false;
    }
    let normalized = normalize_path_key(path);
    if is_dir {
        review
            .pending_files
            .iter()
            .any(|pending| normalize_path_key(pending).starts_with(&normalized))
    } else {
        review
            .pending_files
            .iter()
            .any(|pending| normalize_path_key(pending) == normalized)
    }
}

fn render_separators(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    if let Some(rect) = layout.sidebar_separator {
        let focused = view.focus == Focus::Explorer;
        let color = if focused {
            theme.border_focused
        } else {
            theme.border_normal
        };
        fill(buffer, rect, Style::default().bg(theme.bg_activity));
        for y in rect.y..rect.bottom() {
            buffer.cell_mut((rect.x, y)).map(|cell| {
                cell.set_symbol("│")
                    .set_style(Style::default().fg(color).bg(theme.bg_activity))
            });
        }
        hits.push(HitTarget::Separator(SeparatorKind::Sidebar), rect);
    }
    if let Some(rect) = layout.dock_separator {
        let focused = view.focus == Focus::AiDock;
        let color = if focused {
            theme.border_focused
        } else {
            theme.border_normal
        };
        fill(buffer, rect, Style::default().bg(theme.bg_activity));
        for y in rect.y..rect.bottom() {
            buffer.cell_mut((rect.x, y)).map(|cell| {
                cell.set_symbol("│")
                    .set_style(Style::default().fg(color).bg(theme.bg_activity))
            });
        }
        hits.push(HitTarget::Separator(SeparatorKind::AiDock), rect);
    }
    if let Some(rect) = layout.editor_split_separator {
        fill(buffer, rect, Style::default().bg(theme.bg_activity));
        let color = if view.focus == Focus::Editor {
            theme.border_focused
        } else {
            theme.border_normal
        };
        if layout.editor_split_axis == Some(SplitAxis::Vertical) {
            for y in rect.y..rect.bottom() {
                buffer.cell_mut((rect.x, y)).map(|cell| {
                    cell.set_symbol("│")
                        .set_style(Style::default().fg(color).bg(theme.bg_activity))
                });
            }
        } else {
            for x in rect.x..rect.right() {
                buffer.cell_mut((x, rect.y)).map(|cell| {
                    cell.set_symbol("─")
                        .set_style(Style::default().fg(color).bg(theme.bg_activity))
                });
            }
        }
        hits.push(HitTarget::Separator(SeparatorKind::EditorSplit), rect);
    }
}

fn render_editor(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
    cursor: &mut Option<(u16, u16)>,
    group: usize,
) -> Option<(u16, u16)> {
    let (rect, tabs_rect, content) = if group == 0 {
        (layout.editor, layout.editor_tabs, layout.editor_content)
    } else {
        let secondary = layout.secondary_editor?;
        (
            secondary,
            layout.secondary_editor_tabs,
            layout.secondary_editor_content,
        )
    };
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    fill(
        buffer,
        rect,
        Style::default().bg(theme.bg_editor).fg(theme.fg_primary),
    );
    let tabs: &[EditorTabView<'_>] = if group == 0 {
        view.tabs
    } else {
        view.secondary_editor
            .as_ref()
            .map(|secondary| secondary.tabs)
            .unwrap_or(&[])
    };
    let active_tab = if group == 0 {
        view.active_tab
    } else {
        view.secondary_editor
            .as_ref()
            .and_then(|secondary| secondary.active_tab)
    };
    if tabs_rect.height > 0 {
        render_editor_tabs(
            buffer, tabs_rect, theme, view, hits, tabs, active_tab, group,
        );
    }
    if content.width == 0 || content.height == 0 {
        return None;
    }
    fill(
        buffer,
        content,
        Style::default().bg(theme.bg_editor).fg(theme.fg_primary),
    );
    hits.push(
        if group == 0 {
            HitTarget::EditorContent
        } else {
            HitTarget::SecondaryEditorContent
        },
        content,
    );

    let focused = view.focus == Focus::Editor && view.active_group == group;
    let is_active_group = view.active_group == group;
    if is_active_group
        && let Some(pane) = view.review.as_ref().and_then(|review| review.diff.as_ref())
    {
        let mut body = content;
        if let Some(find_bar) = view.find_bar.as_ref() {
            let used = crate::m3_render::render_find_bar(buffer, body, theme, find_bar, hits);
            body.y = body.y.saturating_add(used);
            body.height = body.height.saturating_sub(used);
            if body.height == 0 || body.width == 0 {
                return None;
            }
        }
        crate::review_render::render_diff_view(buffer, body, theme, pane, hits);
        return None;
    }
    let active = active_tab.and_then(|index| tabs.get(index));
    match active {
        Some(tab) => {
            use crate::review_render;
            let review = if is_active_group {
                view.review.as_ref()
            } else {
                None
            };
            let syntax = if group == 0 {
                view.primary_syntax
            } else {
                view.secondary_editor
                    .as_ref()
                    .and_then(|secondary| secondary.syntax)
            };
            let find = if is_active_group {
                view.find_bar.as_ref()
            } else {
                None
            };
            let diagnostics: &[DiagnosticView] = view
                .code_intel
                .as_ref()
                .map(|intel| {
                    if group == 0 {
                        intel.primary_diagnostics
                    } else {
                        intel.secondary_diagnostics
                    }
                })
                .unwrap_or(&[]);
            let mut body = content;
            if is_active_group && let Some(find_bar) = find {
                let used = crate::m3_render::render_find_bar(buffer, body, theme, find_bar, hits);
                body.y = body.y.saturating_add(used);
                body.height = body.height.saturating_sub(used);
                if body.height == 0 || body.width == 0 {
                    return None;
                }
            }
            if let Some(pane) = review.and_then(|review| review.diff.as_ref()) {
                review_render::render_diff_view(buffer, body, theme, pane, hits);
                return None;
            }
            let conflict = review.and_then(|review| review.conflict.as_ref());
            let mode = review
                .map(|review| review.mode)
                .unwrap_or(ReviewMode::Passive);
            let hunks = review.map(|review| review.hunks).unwrap_or(&[]);
            let selected_hunk = review.map(|review| review.selected_hunk).unwrap_or(0);
            if let Some(conflict) = conflict {
                review_render::render_conflict_banner(
                    buffer,
                    Rect::new(body.x, body.y, body.width, 1),
                    theme,
                    conflict,
                    hits,
                );
                body.y = body.y.saturating_add(1);
                body.height = body.height.saturating_sub(1);
            } else if mode == ReviewMode::Interactive && !hunks.is_empty() {
                review_render::render_review_action_bar(
                    buffer,
                    Rect::new(body.x, body.y, body.width, 1),
                    theme,
                    review.expect("review exists"),
                    hits,
                );
                body.y = body.y.saturating_add(1);
                body.height = body.height.saturating_sub(1);
            }
            if body.height == 0 || body.width == 0 {
                return None;
            }
            if conflict.is_none() && mode == ReviewMode::Interactive && !hunks.is_empty() {
                review_render::render_inline_document(
                    buffer,
                    body,
                    theme,
                    view,
                    tab,
                    hunks,
                    selected_hunk,
                    cursor,
                    syntax,
                    find,
                    diagnostics,
                    focused,
                )
            } else {
                let anchor = render_document(
                    buffer,
                    body,
                    theme,
                    view,
                    tab,
                    cursor,
                    syntax,
                    find,
                    diagnostics,
                    focused,
                );
                if conflict.is_none() && !hunks.is_empty() {
                    review_render::render_gutter_markers(buffer, body, theme, view, tab, hunks);
                }
                anchor
            }
        }
        None => {
            render_welcome(buffer, content, theme);
            None
        }
    }
}

fn editor_tab_width(tab: &EditorTabView<'_>) -> u16 {
    let name = tab.document.file_name();
    let name_width = UnicodeWidthStr::width(name.as_str()).min(18) as u16;
    let dirty_width = if tab.document.is_dirty() { 2 } else { 0 };
    (5 + name_width + dirty_width).clamp(10, 27)
}

#[allow(clippy::too_many_arguments)]
fn render_editor_tabs(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
    tabs: &[EditorTabView<'_>],
    active_tab: Option<usize>,
    group: usize,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill(buffer, area, Style::default().bg(theme.bg_tab_inactive));
    if tabs.is_empty() {
        return;
    }
    let widths: Vec<u16> = tabs.iter().map(editor_tab_width).collect();
    let (placed, has_left, has_right) = place_tabs(&widths, area, active_tab);
    let icon_style = view.config.ui.icons;
    let editor_focused = view.focus == Focus::Editor && view.active_group == group;
    for (pos, placed_tab) in placed.iter().enumerate() {
        let index = placed_tab.index;
        let Some(tab) = tabs.get(index) else {
            continue;
        };
        let rect = placed_tab.rect;
        let active = active_tab == Some(index);
        let prev_active = pos > 0 && active_tab == Some(placed[pos - 1].index);
        let bg = if active {
            theme.bg_tab_active
        } else {
            theme.bg_tab_inactive
        };
        let fg = if active {
            theme.fg_bright
        } else {
            theme.fg_muted
        };
        fill(buffer, rect, Style::default().bg(bg).fg(fg));
        let close_rect = Rect::new(rect.right().saturating_sub(2), rect.y, 2, 1);
        if group == 0 {
            hits.push(HitTarget::EditorTab { index }, rect);
            hits.push(HitTarget::EditorTabClose { index }, close_rect);
        } else {
            hits.push(HitTarget::SecondaryEditorTab { index }, rect);
            hits.push(HitTarget::SecondaryEditorTabClose { index }, close_rect);
        }
        let mut x = rect.x;
        if active {
            let (bar, color) = if editor_focused {
                ("▎", theme.fg_accent)
            } else {
                ("▏", theme.border_focused)
            };
            buffer.cell_mut((x, rect.y)).map(|cell| {
                cell.set_symbol(bar)
                    .set_style(Style::default().fg(color).bg(bg))
            });
        } else if pos > 0 && !prev_active {
            buffer.cell_mut((x, rect.y)).map(|cell| {
                cell.set_symbol("│")
                    .set_style(Style::default().fg(theme.border_normal).bg(bg))
            });
        }
        x = x.saturating_add(1);
        let name = tab.document.file_name();
        let glyph = icons::file_glyph(&name, false, false, icon_style);
        draw_text(
            buffer,
            x,
            rect.y,
            glyph,
            rect.right(),
            Style::default()
                .fg(if active {
                    theme.fg_accent
                } else {
                    theme.fg_muted
                })
                .bg(bg),
        );
        x = x.saturating_add(UnicodeWidthStr::width(glyph) as u16);
        if x < rect.right() {
            x = x.saturating_add(1);
        }
        let dirty_width = if tab.document.is_dirty() { 2 } else { 0 };
        let name_width = rect
            .right()
            .saturating_sub(2)
            .saturating_sub(x)
            .saturating_sub(dirty_width);
        let display_name = truncate_display(&name, name_width as usize);
        let mut name_style = Style::default().fg(fg).bg(bg);
        if active && editor_focused {
            name_style = name_style.add_modifier(Modifier::BOLD);
        }
        draw_text(
            buffer,
            x,
            rect.y,
            &display_name,
            x.saturating_add(name_width),
            name_style,
        );
        if tab.document.is_dirty() {
            let dot_x = x
                .saturating_add(name_width)
                .min(rect.right().saturating_sub(4));
            draw_text(
                buffer,
                dot_x,
                rect.y,
                " ●",
                rect.right().saturating_sub(2),
                Style::default().fg(theme.fg_accent).bg(bg),
            );
        }
        draw_text(
            buffer,
            rect.right().saturating_sub(2),
            rect.y,
            " ×",
            rect.right(),
            Style::default().fg(theme.fg_muted).bg(bg),
        );
    }
    if has_left && area.width >= 4 {
        let prev_rect = Rect::new(area.x, area.y, 1, 1);
        buffer.cell_mut((area.x, area.y)).map(|cell| {
            cell.set_symbol("◀").set_style(
                Style::default()
                    .fg(theme.fg_accent)
                    .bg(theme.bg_tab_inactive),
            )
        });
        hits.push(
            if group == 0 {
                HitTarget::EditorTabPrev
            } else {
                HitTarget::SecondaryEditorTabPrev
            },
            prev_rect,
        );
    }
    if has_right && area.width >= 4 {
        let next_rect = Rect::new(area.right() - 1, area.y, 1, 1);
        buffer.cell_mut((area.right() - 1, area.y)).map(|cell| {
            cell.set_symbol("▶").set_style(
                Style::default()
                    .fg(theme.fg_accent)
                    .bg(theme.bg_tab_inactive),
            )
        });
        hits.push(
            if group == 0 {
                HitTarget::EditorTabNext
            } else {
                HitTarget::SecondaryEditorTabNext
            },
            next_rect,
        );
    }
}

struct PlacedTab {
    index: usize,
    rect: Rect,
}

fn visible_tab_range(widths: &[u16], available: u16, active: Option<usize>) -> (usize, usize) {
    if widths.is_empty() || available == 0 {
        return (0, 0);
    }
    let total: u32 = widths.iter().map(|width| *width as u32).sum();
    if total <= available as u32 {
        return (0, widths.len());
    }
    let active = active.unwrap_or(0).min(widths.len() - 1);
    let mut start = active;
    let mut used = widths[active].min(available);
    while start > 0 && used.saturating_add(widths[start - 1]) <= available {
        start -= 1;
        used = used.saturating_add(widths[start]);
    }
    let mut end = active + 1;
    while end < widths.len() && used.saturating_add(widths[end]) <= available {
        used = used.saturating_add(widths[end]);
        end += 1;
    }
    (start, end)
}

fn place_tabs(widths: &[u16], area: Rect, active: Option<usize>) -> (Vec<PlacedTab>, bool, bool) {
    let total: u32 = widths.iter().map(|width| *width as u32).sum();
    let (inner, has_left, has_right) = if total > area.width as u32 && area.width >= 4 {
        let inner = Rect::new(area.x + 1, area.y, area.width - 2, 1);
        let (start, end) = visible_tab_range(widths, inner.width, active);
        (inner, start > 0, end < widths.len())
    } else {
        (area, false, false)
    };
    let (start, end) = visible_tab_range(widths, inner.width, active);
    let mut placed = Vec::new();
    let mut x = inner.x;
    for (offset, &tab_width) in widths[start..end].iter().enumerate() {
        let index = start + offset;
        if x >= inner.right() {
            break;
        }
        let width = tab_width.min(inner.right().saturating_sub(x));
        if width == 0 {
            break;
        }
        placed.push(PlacedTab {
            index,
            rect: Rect::new(x, inner.y, width, 1),
        });
        x = x.saturating_add(width);
    }
    (placed, has_left, has_right)
}

fn wrap_welcome_line(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for word in text.split_whitespace() {
        let word_width = UnicodeWidthStr::width(word);
        let separator = usize::from(!current.is_empty());
        if !current.is_empty() && current_width + separator + word_width > max_width {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        if word_width <= max_width {
            if !current.is_empty() {
                current.push(' ');
                current_width += 1;
            }
            current.push_str(word);
            current_width += word_width;
            continue;
        }
        // A single word wider than the line is hard-wrapped by grapheme width.
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        for grapheme in word.graphemes(true) {
            let width = UnicodeWidthStr::width(grapheme);
            if width == 0 {
                continue;
            }
            if width > max_width {
                if !current.is_empty() {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                continue;
            }
            if !current.is_empty() && current_width + width > max_width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push_str(grapheme);
            current_width += width;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn render_welcome(buffer: &mut Buffer, area: Rect, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    const LOGO_GLYPHS: [[&str; 5]; 6] = [
        ["█  █", "█ █ ", "██  ", "█ █ ", "█  █"],
        ["█  █", "█  █", "█  █", "█  █", " ██ "],
        ["███ ", "█  █", "███ ", "█ █ ", "█  █"],
        [" ██ ", "█  █", "█  █", "█  █", " ██ "],
        ["███ ", "█  █", "█  █", "█  █", "███ "],
        ["████", "█   ", "███ ", "█   ", "████"],
    ];
    const LOGO_ROWS: usize = 5;
    // Six 4x5 glyphs rendered two terminal columns per pixel, one column gap.
    const LOGO_WIDTH: u16 = 53;
    const SHORTCUTS: [(&str, &str); 4] = [
        ("Ctrl+P", "Quick Open"),
        ("F1", "Command Palette"),
        ("Ctrl+L", "Send Context to AI"),
        ("Ctrl+B", "Toggle Sidebar"),
    ];
    let text_width = area.width.saturating_sub(4).min(86) as usize;
    let subtitle_lines =
        wrap_welcome_line("A zero-VRAM TUI IDE built for the AI CLI era", text_width);
    let key_width = SHORTCUTS
        .iter()
        .map(|(key, _)| UnicodeWidthStr::width(*key))
        .max()
        .unwrap_or(0) as u16;
    let desc_width = SHORTCUTS
        .iter()
        .map(|(_, desc)| UnicodeWidthStr::width(*desc))
        .max()
        .unwrap_or(0) as u16;
    let gap = 2;
    let block_width = key_width + gap + desc_width;
    let column_width = |items: &[(&str, &str)]| {
        let desc_width = items
            .iter()
            .map(|(_, desc)| UnicodeWidthStr::width(*desc))
            .max()
            .unwrap_or(0) as u16;
        key_width + gap + desc_width
    };
    let left_column_width = column_width(&SHORTCUTS[..2]);
    let right_column_width = column_width(&SHORTCUTS[2..]);
    let column_gap = 4;
    let two_columns = area.width
        >= left_column_width
            .saturating_add(column_gap)
            .saturating_add(right_column_width)
            .saturating_add(4);
    let shortcut_rows = if two_columns {
        2
    } else {
        SHORTCUTS.len() as u16
    };
    let big_logo = area.width >= LOGO_WIDTH;
    let logo_height = if big_logo { LOGO_ROWS as u16 } else { 1 };
    let total_height = logo_height + 1 + subtitle_lines.len() as u16 + 1 + shortcut_rows;
    let start_y = area.y + area.height.saturating_sub(total_height) / 2;
    let mut y = start_y;

    if big_logo {
        let glyph_width: u16 = 8;
        let gap: u16 = 1;
        let start_x = area.x + area.width.saturating_sub(LOGO_WIDTH) / 2;
        for row in 0..LOGO_ROWS {
            if y >= area.bottom() {
                break;
            }
            let mut x = start_x;
            for (glyph_index, glyph) in LOGO_GLYPHS.iter().enumerate() {
                let pattern = glyph[row];
                let style = if glyph_index < 2 {
                    Style::default()
                        .fg(theme.fg_accent)
                        .bg(theme.bg_editor)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(theme.fg_primary)
                        .bg(theme.bg_editor)
                        .add_modifier(Modifier::BOLD)
                };
                let mut scaled = String::with_capacity(pattern.len() * 2);
                for ch in pattern.chars() {
                    scaled.push(ch);
                    scaled.push(ch);
                }
                draw_text(buffer, x, y, &scaled, area.right(), style);
                x = x.saturating_add(glyph_width + gap);
            }
            y = y.saturating_add(1);
        }
    } else {
        if y < area.bottom() {
            let brand = "◆  KURODE";
            let width = UnicodeWidthStr::width(brand) as u16;
            let x = area.x + area.width.saturating_sub(width) / 2;
            draw_text(
                buffer,
                x,
                y,
                brand,
                area.right(),
                Style::default()
                    .fg(theme.fg_accent)
                    .bg(theme.bg_editor)
                    .add_modifier(Modifier::BOLD),
            );
        }
        y = y.saturating_add(1);
    }
    y = y.saturating_add(1);

    for line in &subtitle_lines {
        if y >= area.bottom() {
            return;
        }
        let width = UnicodeWidthStr::width(line.as_str()) as u16;
        let x = area.x + area.width.saturating_sub(width) / 2;
        draw_text(
            buffer,
            x,
            y,
            line,
            area.right(),
            Style::default().fg(theme.fg_muted).bg(theme.bg_editor),
        );
        y = y.saturating_add(1);
    }
    y = y.saturating_add(1);

    let shortcuts_width = if two_columns {
        left_column_width + column_gap + right_column_width
    } else {
        block_width
    };
    let block_x = area.x + area.width.saturating_sub(shortcuts_width) / 2;
    for (index, (key, desc)) in SHORTCUTS.into_iter().enumerate() {
        let column = if two_columns { index / 2 } else { 0 };
        let row = if two_columns { index % 2 } else { index };
        let column_x = if column == 1 {
            block_x + left_column_width + column_gap
        } else {
            block_x
        };
        let row_y = y.saturating_add(row as u16);
        if row_y >= area.bottom() {
            continue;
        }
        draw_text(
            buffer,
            column_x,
            row_y,
            key,
            area.right(),
            Style::default()
                .fg(theme.fg_accent)
                .bg(theme.bg_editor)
                .add_modifier(Modifier::BOLD),
        );
        draw_text(
            buffer,
            column_x.saturating_add(key_width + gap),
            row_y,
            desc,
            area.right(),
            Style::default().fg(theme.fg_primary).bg(theme.bg_editor),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_document(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    view: &View<'_>,
    tab: &EditorTabView<'_>,
    cursor: &mut Option<(u16, u16)>,
    syntax: Option<&LineHighlights>,
    find: Option<&FindBarView<'_>>,
    diagnostics: &[DiagnosticView],
    focused: bool,
) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let mut cursor_anchor = None;
    let diagnostics_by_line = best_diagnostics_by_line(diagnostics);
    let document = tab.document;
    let text_buffer = document.buffer();
    let line_count = text_buffer.len_lines();
    let tab_width = view.config.editor.tab_size as usize;
    let cursor_pos = text_buffer.cursor();
    let selection = text_buffer.selection();
    let digits = line_count.max(1).to_string().len();
    let desired_gutter = (digits + 3) as u16;
    let gutter_width = desired_gutter.min(area.width);
    let content_x = area.x.saturating_add(gutter_width);
    let raw_content_width = area.right().saturating_sub(content_x);
    let has_scrollbar = line_count > area.height as usize && raw_content_width >= 4;
    let content_width = if has_scrollbar {
        raw_content_width - 1
    } else {
        raw_content_width
    };
    let scroll_top = tab.scroll_top;
    let scroll_left = tab.scroll_left;

    let modal_open = modal_overlay_open(view);
    let suppress_cursor = modal_open
        || view
            .code_intel
            .as_ref()
            .is_some_and(CodeIntelView::suppresses_editor_cursor);
    let live_cursor_allowed = focused && !suppress_cursor;

    for row in 0..area.height {
        let line_index = scroll_top + row as usize;
        let y = area.y + row;
        if line_index >= line_count {
            break;
        }
        let active_line = line_index == cursor_pos.line && focused;
        let line_bg = if active_line {
            theme.bg_hover
        } else {
            theme.bg_editor
        };

        let line_diagnostic = diagnostics_by_line.get(&line_index).copied();
        // Gutter.
        if gutter_width > 0 {
            fill(
                buffer,
                Rect::new(area.x, y, gutter_width, 1),
                Style::default().bg(line_bg),
            );
            let number = match view.config.editor.line_numbers {
                LineNumberMode::Absolute => (line_index + 1).to_string(),
                LineNumberMode::Relative => {
                    if line_index == cursor_pos.line {
                        (line_index + 1).to_string()
                    } else {
                        line_index.abs_diff(cursor_pos.line).to_string()
                    }
                }
            };
            let current = line_index == cursor_pos.line;
            let number_style = Style::default().bg(line_bg).fg(if current {
                theme.fg_bright
            } else {
                theme.fg_muted
            });
            let number_width = UnicodeWidthStr::width(number.as_str()) as u16;
            let number_x = area
                .x
                .saturating_add(1)
                .saturating_add(digits.saturating_sub(number_width as usize) as u16);
            draw_text(
                buffer,
                number_x.min(area.x.saturating_add(gutter_width)),
                y,
                &number,
                area.x.saturating_add(gutter_width),
                number_style,
            );
            if active_line && gutter_width >= 4 {
                buffer.cell_mut((area.x, y)).map(|cell| {
                    cell.set_symbol("▎")
                        .set_style(Style::default().fg(theme.fg_accent).bg(line_bg))
                });
            }
            let separator_x = area.x.saturating_add(gutter_width).saturating_sub(1);
            if let Some(diagnostic) = line_diagnostic
                && gutter_width >= digits as u16 + 3
            {
                draw_gutter_diagnostic(
                    buffer,
                    separator_x.saturating_sub(1),
                    y,
                    line_bg,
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
                Style::default().fg(theme.border_normal).bg(line_bg),
            );
        }

        if content_width == 0 {
            continue;
        }
        fill(
            buffer,
            Rect::new(content_x, y, content_width, 1),
            Style::default().bg(line_bg).fg(theme.fg_primary),
        );
        render_document_line(
            buffer,
            text_buffer,
            line_index,
            content_x,
            y,
            content_width,
            scroll_left,
            tab_width,
            selection,
            line_index == cursor_pos.line && !suppress_cursor,
            live_cursor_allowed,
            line_bg,
            theme,
            cursor,
            syntax,
            find,
        );
        if line_index == cursor_pos.line
            && let Some(x) = cursor_cell_x(
                text_buffer,
                line_index,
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
                line_index,
                content_x,
                y,
                content_width,
                scroll_left,
                tab_width,
                line_bg,
                theme,
                diagnostic,
            );
        }
    }

    if has_scrollbar {
        render_scrollbar(
            buffer,
            area.right() - 1,
            area.y,
            area.height,
            line_count,
            area.height as usize,
            scroll_top,
            theme.bg_editor,
            theme,
        );
    }
    cursor_anchor
}

pub(crate) fn diagnostic_color(severity: DiagnosticSeverity, theme: &Theme) -> Color {
    match severity {
        DiagnosticSeverity::Error => theme.diag_error,
        DiagnosticSeverity::Warning => theme.diag_warning,
        DiagnosticSeverity::Information => theme.diag_info,
        DiagnosticSeverity::Hint => theme.diag_hint,
    }
}

/// Pick the highest-priority diagnostic (Error > Warning > Info > Hint) for
/// each line.
pub(crate) fn best_diagnostics_by_line(
    diagnostics: &[DiagnosticView],
) -> BTreeMap<usize, &DiagnosticView> {
    let mut by_line: BTreeMap<usize, &DiagnosticView> = BTreeMap::new();
    for diagnostic in diagnostics {
        match by_line.get(&diagnostic.line) {
            Some(existing) if existing.severity <= diagnostic.severity => {}
            _ => {
                by_line.insert(diagnostic.line, diagnostic);
            }
        }
    }
    by_line
}

pub(crate) fn draw_gutter_diagnostic(
    buffer: &mut Buffer,
    x: u16,
    y: u16,
    line_bg: Color,
    theme: &Theme,
    severity: DiagnosticSeverity,
) {
    draw_text(
        buffer,
        x,
        y,
        severity.glyph(),
        x.saturating_add(1),
        Style::default()
            .fg(diagnostic_color(severity, theme))
            .bg(line_bg)
            .add_modifier(Modifier::BOLD),
    );
}

/// Draw a compact virtual diagnostic summary after the end of a code line.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_line_diagnostic_summary(
    buffer: &mut Buffer,
    text_buffer: &TextBuffer,
    line_index: usize,
    content_x: u16,
    y: u16,
    content_width: u16,
    scroll_left: usize,
    tab_width: usize,
    line_bg: Color,
    theme: &Theme,
    diagnostic: &DiagnosticView,
) {
    if content_width < 8 {
        return;
    }
    let line_text = text_buffer.line_text(line_index);
    let visual_end = text_buffer.visual_col(line_index, line_text.chars().count(), tab_width);
    if visual_end < scroll_left {
        return;
    }
    let relative = visual_end - scroll_left;
    if relative >= content_width as usize {
        return;
    }
    let max_x = content_x.saturating_add(content_width);
    let x = content_x.saturating_add(relative as u16).saturating_add(2);
    if max_x.saturating_sub(x) < 4 {
        return;
    }
    let message = diagnostic.message.lines().next().unwrap_or("").trim();
    if message.is_empty() {
        return;
    }
    let available = max_x.saturating_sub(x) as usize;
    let summary = truncate_display(
        &format!("{} {message}", diagnostic.severity.glyph()),
        available,
    );
    draw_text(
        buffer,
        x,
        y,
        &summary,
        max_x,
        Style::default()
            .fg(diagnostic_color(diagnostic.severity, theme))
            .bg(line_bg)
            .add_modifier(Modifier::ITALIC),
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_document_line(
    buffer: &mut Buffer,
    text_buffer: &TextBuffer,
    line_index: usize,
    content_x: u16,
    y: u16,
    content_width: u16,
    scroll_left: usize,
    tab_width: usize,
    selection: Option<Selection>,
    is_cursor_line: bool,
    show_live_cursor: bool,
    line_bg: Color,
    theme: &Theme,
    cursor: &mut Option<(u16, u16)>,
    syntax: Option<&LineHighlights>,
    find: Option<&FindBarView<'_>>,
) {
    if content_width == 0 {
        return;
    }
    let line_text = text_buffer.line_text(line_index);
    let units = visual_units(&line_text, tab_width);
    let syntax_spans = syntax
        .map(|layer| layer.spans_for_line(line_index))
        .unwrap_or(&[]);
    let find_spans = crate::m3_render::line_find_spans(find, line_index);
    let selection_cols = selection.and_then(|selection| {
        if line_index < selection.start.line || line_index > selection.end.line {
            return None;
        }
        let start_col = if line_index == selection.start.line {
            selection.start.col
        } else {
            0
        };
        let end_col = if line_index == selection.end.line {
            selection.end.col
        } else {
            usize::MAX
        };
        Some((start_col, end_col))
    });

    for unit in &units {
        let cell_start = unit.cell_start;
        let cell_end = unit.cell_start + unit.width;
        if cell_end <= scroll_left || cell_start < scroll_left {
            // Clip a partially visible wide grapheme rather than drawing a
            // corrupted half-cell.
            continue;
        }
        let relative = cell_start - scroll_left;
        if relative >= content_width as usize {
            break;
        }
        let draw_x = content_x + relative as u16;
        let selected = selection_cols.is_some_and(|(start_col, end_col)| {
            unit.char_end > start_col && unit.char_start < end_col
        });
        let syntax_fg = syntax_spans
            .iter()
            .find(|span| unit.char_start >= span.start_char && unit.char_start < span.end_char)
            .map(|span| crate::m3_render::syntax_color(span.token, theme))
            .unwrap_or(theme.fg_primary);
        let current_match = find_spans.iter().any(|span| {
            span.current && unit.char_end > span.start_char && unit.char_start < span.end_char
        });
        let any_match = find_spans
            .iter()
            .any(|span| unit.char_end > span.start_char && unit.char_start < span.end_char);
        let style = if current_match {
            Style::default()
                .fg(theme.contrast_text_color(theme.accent_amber))
                .bg(theme.accent_amber)
                .add_modifier(Modifier::BOLD)
        } else if any_match {
            Style::default()
                .fg(theme.contrast_text_color(theme.bg_selection))
                .bg(theme.bg_selection)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(syntax_fg).bg(if selected {
                theme.bg_selection
            } else {
                line_bg
            })
        };
        let max_width = content_x
            .saturating_add(content_width)
            .saturating_sub(draw_x) as usize;
        if max_width == 0 {
            break;
        }
        draw_styled_text(buffer, draw_x, y, unit.text.as_ref(), max_width, style);
    }

    if let Some(sel) = selection
        && line_index >= sel.start.line
        && line_index < sel.end.line
    {
        let line_visual_end =
            text_buffer.visual_col(line_index, line_text.chars().count(), tab_width);
        if line_visual_end >= scroll_left {
            let relative = line_visual_end - scroll_left;
            if relative < content_width as usize {
                let sx = content_x + relative as u16;
                if let Some(cell) = buffer.cell_mut((sx, y)) {
                    cell.set_symbol(" ")
                        .set_style(Style::default().fg(theme.fg_primary).bg(theme.bg_selection));
                }
            }
        }
    }

    if is_cursor_line
        && let Some(x) = cursor_cell_x(
            text_buffer,
            line_index,
            content_x,
            content_width,
            scroll_left,
            tab_width,
        )
    {
        if show_live_cursor {
            *cursor = Some((x, y));
        } else if let Some(cell) = buffer.cell_mut((x, y)) {
            cell.set_style(
                Style::default()
                    .fg(inverse_text_color(theme, theme.fg_primary))
                    .bg(theme.fg_primary),
            );
        }
    }
}

pub(crate) fn cursor_cell_x(
    text_buffer: &TextBuffer,
    line_index: usize,
    content_x: u16,
    content_width: u16,
    scroll_left: usize,
    tab_width: usize,
) -> Option<u16> {
    let cursor_pos = text_buffer.cursor();
    let cursor_visual = text_buffer.visual_col(line_index, cursor_pos.col, tab_width);
    if cursor_visual < scroll_left {
        return None;
    }
    let relative = cursor_visual - scroll_left;
    (relative < content_width as usize).then_some(content_x + relative as u16)
}

pub(crate) struct VisualUnit<'a> {
    pub(crate) char_start: usize,
    pub(crate) char_end: usize,
    pub(crate) cell_start: usize,
    pub(crate) width: usize,
    pub(crate) text: Cow<'a, str>,
}

pub(crate) fn visual_units<'a>(line: &'a str, tab_width: usize) -> Vec<VisualUnit<'a>> {
    let tab_width = tab_width.max(1);
    let mut units = Vec::new();
    let mut char_pos = 0;
    let mut cell_pos = 0;
    for grapheme in line.graphemes(true) {
        if grapheme.is_empty() {
            continue;
        }
        let chars = grapheme.chars().count();
        let (text, width) = if grapheme == "\t" {
            let width = tab_width - (cell_pos % tab_width);
            (Cow::Owned(" ".repeat(width)), width)
        } else if grapheme.chars().any(char::is_control) {
            let clean: String = grapheme
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let width = UnicodeWidthStr::width(clean.as_str());
            (Cow::Owned(clean), width)
        } else {
            let width = UnicodeWidthStr::width(grapheme);
            (Cow::Borrowed(grapheme), width)
        };
        units.push(VisualUnit {
            char_start: char_pos,
            char_end: char_pos + chars,
            cell_start: cell_pos,
            width,
            text,
        });
        char_pos += chars;
        cell_pos += width;
    }
    units
}

fn render_dock(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    snapshot: Option<&TerminalSnapshot>,
    hits: &mut HitMap,
    cursor: &mut Option<(u16, u16)>,
) {
    let Some(dock) = layout.ai_dock else {
        return;
    };
    if dock.width == 0 || dock.height == 0 {
        return;
    }
    fill(
        buffer,
        dock,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    if layout.dock_tabs.height > 0 {
        render_dock_tabs(buffer, layout.dock_tabs, layout, theme, view, hits);
    }
    let content = layout.dock_content;
    if content.width == 0 || content.height == 0 {
        return;
    }
    hits.push(HitTarget::DockContent, content);
    let terminal_bg = terminal_bg_color(theme);
    fill(
        buffer,
        content,
        Style::default()
            .bg(terminal_bg)
            .fg(rgb_color(theme.terminal.foreground)),
    );

    if !view
        .active_terminal
        .is_some_and(|id| view.terminals.contains(id))
    {
        render_dock_empty(buffer, content, theme);
        return;
    }
    let Some(snapshot) = snapshot else {
        render_dock_empty(buffer, content, theme);
        return;
    };
    let focused = view.focus == Focus::AiDock;
    let modal_open = modal_overlay_open(view);
    render_terminal_snapshot(
        buffer,
        content,
        theme,
        snapshot,
        focused,
        modal_open,
        view.terminal_selection,
        cursor,
    );
}

fn render_dock_tabs(
    buffer: &mut Buffer,
    area: Rect,
    layout: &Layout,
    theme: &Theme,
    view: &View<'_>,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill(buffer, area, Style::default().bg(theme.bg_tab_inactive));
    let sessions: Vec<_> = view
        .terminals
        .sessions()
        .iter()
        .filter(|session| Some(session.id()) != view.panel_terminal)
        .collect();
    let active_index = view
        .active_terminal
        .and_then(|id| sessions.iter().position(|session| session.id() == id));
    let icon_style = view.config.ui.icons;
    let two_rows = area.height >= 2;
    let header = Rect::new(area.x, area.y, area.width, 1);
    let tabs_row = if two_rows {
        Rect::new(area.x, area.y + 1, area.width, 1)
    } else {
        area
    };

    let width = tabs_row.width;
    let show_maximize = width >= 20;
    let show_new = width >= 14;
    let show_collapse = width >= 6;
    let action_reserve: u16 = if show_maximize {
        9
    } else if show_new {
        6
    } else if show_collapse {
        3
    } else {
        0
    };

    if two_rows {
        let title_x = header.x.saturating_add(1);
        let title_limit = header
            .right()
            .saturating_sub(action_reserve)
            .saturating_sub(1);
        if title_limit > title_x.saturating_add(1) {
            let title =
                truncate_display("AI SESSIONS", title_limit.saturating_sub(title_x) as usize);
            draw_text(
                buffer,
                title_x,
                header.y,
                &title,
                title_limit,
                Style::default()
                    .fg(theme.fg_muted)
                    .bg(theme.bg_tab_inactive)
                    .add_modifier(Modifier::BOLD),
            );
        }
    }

    let reserve: u16 = if two_rows { 0 } else { action_reserve };
    let tabs_area = Rect::new(tabs_row.x, tabs_row.y, width.saturating_sub(reserve), 1);
    let widths: Vec<u16> = sessions
        .iter()
        .map(|session| {
            let name_width = UnicodeWidthStr::width(session.name()).min(14) as u16;
            (7 + name_width).clamp(12, 25)
        })
        .collect();
    let (placed, has_left, has_right) = place_tabs(&widths, tabs_area, active_index);
    for (pos, placed_tab) in placed.iter().enumerate() {
        let index = placed_tab.index;
        let Some(session) = sessions.get(index) else {
            continue;
        };
        let rect = placed_tab.rect;
        let active = active_index == Some(index);
        let prev_active = pos > 0 && active_index == Some(placed[pos - 1].index);
        let bg = if active {
            theme.bg_tab_active
        } else {
            theme.bg_tab_inactive
        };
        let fg = if session.is_exited() {
            theme.fg_muted
        } else if active {
            theme.fg_bright
        } else {
            theme.fg_primary
        };
        fill(buffer, rect, Style::default().bg(bg).fg(fg));
        hits.push(HitTarget::DockTab { id: session.id() }, rect);
        if rect.width >= 2 {
            hits.push(
                HitTarget::DockTabClose { id: session.id() },
                Rect::new(rect.right().saturating_sub(2), rect.y, 2, 1),
            );
        }
        let mut x = rect.x;
        if active {
            let (bar, color) = if view.focus == Focus::AiDock {
                ("▎", theme.fg_accent)
            } else {
                ("▏", theme.border_focused)
            };
            buffer.cell_mut((x, rect.y)).map(|cell| {
                cell.set_symbol(bar)
                    .set_style(Style::default().fg(color).bg(bg))
            });
        } else if pos > 0 && !prev_active {
            buffer.cell_mut((x, rect.y)).map(|cell| {
                cell.set_symbol("│")
                    .set_style(Style::default().fg(theme.border_normal).bg(bg))
            });
        }
        x = x.saturating_add(1);
        let state = activity_for(view, session.id());
        draw_text(
            buffer,
            x,
            rect.y,
            state.glyph(),
            rect.right(),
            Style::default()
                .fg(activity_color(state, theme))
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        );
        x = x.saturating_add(1);
        if x < rect.right() {
            x = x.saturating_add(1);
        }
        let icon = if session.icon().is_empty() {
            if icon_style == IconStyle::Ascii {
                ">"
            } else {
                "󰞷"
            }
        } else {
            session.icon()
        };
        draw_text(
            buffer,
            x,
            rect.y,
            icon,
            rect.right(),
            Style::default().fg(theme.accent_purple).bg(bg),
        );
        x = x.saturating_add(UnicodeWidthStr::width(icon) as u16);
        if x < rect.right() {
            x = x.saturating_add(1);
        }
        let close_x = rect.right().saturating_sub(2);
        let content_end = close_x;
        let progress = if content_end > x {
            let snapshot = session.snapshot();
            dock_tab_progress(&snapshot, theme, content_end.saturating_sub(x))
        } else {
            None
        };
        let (name_end, progress_draw) = match progress {
            Some((text, color)) => {
                let width = UnicodeWidthStr::width(text.as_str()) as u16;
                let indicator_x = content_end.saturating_sub(width);
                let name_end = if indicator_x > x {
                    indicator_x.saturating_sub(1)
                } else {
                    x
                };
                (name_end, Some((text, color, indicator_x)))
            }
            None => (content_end, None),
        };
        let name_limit = name_end.saturating_sub(x) as usize;
        let name = truncate_display(session.name(), name_limit);
        draw_text(
            buffer,
            x,
            rect.y,
            &name,
            name_end,
            Style::default().fg(fg).bg(bg),
        );
        if let Some((text, color, indicator_x)) = progress_draw {
            draw_text(
                buffer,
                indicator_x,
                rect.y,
                &text,
                content_end,
                Style::default()
                    .fg(color)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
        if rect.width >= 2 {
            draw_text(
                buffer,
                rect.right().saturating_sub(2),
                rect.y,
                " ×",
                rect.right(),
                Style::default()
                    .fg(if session.is_exited() {
                        theme.diag_error
                    } else {
                        theme.fg_muted
                    })
                    .bg(bg),
            );
        }
    }
    if has_left && tabs_area.width >= 4 {
        let prev_rect = Rect::new(tabs_area.x, tabs_area.y, 1, 1);
        buffer.cell_mut((tabs_area.x, tabs_area.y)).map(|cell| {
            cell.set_symbol("◀").set_style(
                Style::default()
                    .fg(theme.fg_accent)
                    .bg(theme.bg_tab_inactive),
            )
        });
        hits.push(HitTarget::DockTabPrev, prev_rect);
    }
    if has_right && tabs_area.width >= 4 {
        let next_rect = Rect::new(tabs_area.right() - 1, tabs_area.y, 1, 1);
        buffer
            .cell_mut((tabs_area.right() - 1, tabs_area.y))
            .map(|cell| {
                cell.set_symbol("▶").set_style(
                    Style::default()
                        .fg(theme.fg_accent)
                        .bg(theme.bg_tab_inactive),
                )
            });
        hits.push(HitTarget::DockTabNext, next_rect);
    }

    let action_row = header;
    let action_right = action_row.right();
    if show_collapse {
        let collapse_x = action_right.saturating_sub(action_reserve);
        let collapse_rect = Rect::new(collapse_x, action_row.y, 3, 1);
        draw_dock_action_button(
            buffer,
            theme,
            collapse_rect,
            icons::dock_collapse_icon(icon_style),
            theme.fg_muted,
            HitTarget::DockCollapseButton,
            hits,
        );
    }
    if show_maximize {
        let max_rect = Rect::new(action_right.saturating_sub(6), action_row.y, 3, 1);
        draw_dock_action_button(
            buffer,
            theme,
            max_rect,
            icons::dock_maximize_icon(layout.dock_maximized, icon_style),
            theme.fg_muted,
            HitTarget::DockMaximizeButton,
            hits,
        );
    }
    if show_new {
        let plus_rect = Rect::new(action_right.saturating_sub(3), action_row.y, 3, 1);
        draw_dock_action_button(
            buffer,
            theme,
            plus_rect,
            icons::dock_new_icon(icon_style),
            theme.fg_accent,
            HitTarget::DockNewButton,
            hits,
        );
    }
}

fn dock_tab_progress(
    snapshot: &TerminalSnapshot,
    theme: &Theme,
    available_width: u16,
) -> Option<(String, Color)> {
    let full = terminal_progress_badge(snapshot, theme, ProgressBadgeLevel::Full)?;
    let full_width = UnicodeWidthStr::width(full.0.as_str()) as u16;
    if available_width >= full_width.saturating_add(4) {
        return Some(full);
    }
    if let Some(percent) = terminal_progress_badge(snapshot, theme, ProgressBadgeLevel::Percent) {
        let width = UnicodeWidthStr::width(percent.0.as_str()) as u16;
        if available_width >= width.saturating_add(3) {
            return Some(percent);
        }
    }
    let glyph = terminal_progress_badge(snapshot, theme, ProgressBadgeLevel::Glyph)?;
    let width = UnicodeWidthStr::width(glyph.0.as_str()) as u16;
    (available_width >= width).then_some(glyph)
}

fn draw_dock_action_button(
    buffer: &mut Buffer,
    theme: &Theme,
    rect: Rect,
    icon: &str,
    fg: Color,
    target: HitTarget,
    hits: &mut HitMap,
) {
    fill(buffer, rect, Style::default().bg(theme.bg_tab_inactive));
    let icon_width = UnicodeWidthStr::width(icon) as u16;
    draw_text(
        buffer,
        rect.x + rect.width.saturating_sub(icon_width) / 2,
        rect.y,
        icon,
        rect.right(),
        Style::default().fg(fg).bg(theme.bg_tab_inactive),
    );
    hits.push(target, rect);
}

fn render_dock_empty(buffer: &mut Buffer, area: Rect, theme: &Theme) {
    let terminal_bg = terminal_bg_color(theme);
    let primary = Style::default()
        .fg(rgb_color(theme.terminal.foreground))
        .bg(terminal_bg)
        .add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(theme.fg_muted).bg(terminal_bg);
    let title = "No AI session";
    let hint = "Use + above to start a session";
    let center_y = area.y + area.height / 2;
    for (offset, (text, style)) in [(0i32, (hint, muted)), (-2i32, (title, primary))] {
        let y = center_y as i32 + offset;
        if y < area.y as i32 || y >= area.bottom() as i32 {
            continue;
        }
        let width = UnicodeWidthStr::width(text) as u16;
        let x = area.x + area.width.saturating_sub(width) / 2;
        draw_text(buffer, x, y as u16, text, area.right(), style);
    }
}

fn terminal_cell_style(cell: &SnapCell, theme: &Theme) -> Style {
    let default_background = theme.transparent_background && cell.bg == theme.terminal.background;
    let mut fg = rgb_color(cell.fg);
    let mut bg = if default_background {
        Color::Reset
    } else {
        rgb_color(cell.bg)
    };
    if cell.flags.contains(SnapFlags::INVERSE) {
        if default_background {
            // Swapping `Color::Reset` into the foreground would make the text
            // use the host terminal's default *foreground*, not background.
            // Keep the inverted background concrete and pick a readable ink.
            let inverted_bg = fg;
            fg = theme.contrast_text_color(inverted_bg);
            bg = inverted_bg;
        } else {
            std::mem::swap(&mut fg, &mut bg);
        }
    }
    let mut modifiers = Modifier::empty();
    if cell.flags.contains(SnapFlags::BOLD) {
        modifiers |= Modifier::BOLD;
    }
    if cell.flags.contains(SnapFlags::ITALIC) {
        modifiers |= Modifier::ITALIC;
    }
    if cell.flags.contains(SnapFlags::UNDERLINE) || cell.flags.contains(SnapFlags::DOUBLE_UNDERLINE)
    {
        modifiers |= Modifier::UNDERLINED;
    }
    if cell.flags.contains(SnapFlags::DIM) {
        modifiers |= Modifier::DIM;
    }
    if cell.flags.contains(SnapFlags::STRIKEOUT) {
        modifiers |= Modifier::CROSSED_OUT;
    }
    Style::default().fg(fg).bg(bg).add_modifier(modifiers)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_terminal_snapshot(
    buffer: &mut Buffer,
    area: Rect,
    theme: &Theme,
    snapshot: &TerminalSnapshot,
    focused: bool,
    suppress_cursor: bool,
    selection: Option<((u16, u16), (u16, u16))>,
    cursor: &mut Option<(u16, u16)>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let bg = terminal_bg_color(theme);
    fill(
        buffer,
        area,
        Style::default()
            .bg(bg)
            .fg(rgb_color(theme.terminal.foreground)),
    );
    let norm_selection = selection.map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
    let max_rows = snapshot.rows.min(area.height) as usize;
    let max_cols = snapshot.cols.min(area.width) as usize;
    let mut encoded = [0_u8; 4];
    let mut extra_buf = String::new();
    for row in 0..max_rows {
        let y = area.y + row as u16;
        for col in 0..max_cols {
            let Some(cell) = snapshot.cell(row, col) else {
                continue;
            };
            if cell.flags.contains(SnapFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(SnapFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let x = area.x + col as u16;
            let max_width = area.right().saturating_sub(x) as usize;
            if max_width == 0 {
                break;
            }
            let hidden = cell.flags.contains(SnapFlags::HIDDEN);
            let base = if hidden || cell.ch == '\0' {
                ' '
            } else {
                cell.ch
            };
            let glyph: &str = if let Some(extra) = &cell.zero_width {
                extra_buf.clear();
                extra_buf.push(base);
                extra_buf.extend(extra.iter());
                extra_buf.as_str()
            } else {
                base.encode_utf8(&mut encoded)
            };
            let mut style = terminal_cell_style(cell, theme);
            if let Some(((r0, c0), (r1, c1))) = norm_selection {
                let pos = (row as u16, col as u16);
                let in_span = if r0 == r1 {
                    pos.0 == r0 && pos.1 >= c0 && pos.1 <= c1
                } else {
                    (pos.0 == r0 && pos.1 >= c0)
                        || (pos.0 > r0 && pos.0 < r1)
                        || (pos.0 == r1 && pos.1 <= c1)
                };
                if in_span {
                    style = style.bg(theme.bg_selection);
                }
            }
            if cell.flags.contains(SnapFlags::WIDE_CHAR) {
                if col + 1 >= max_cols {
                    if let Some(buf_cell) = buffer.cell_mut((x, y)) {
                        buf_cell.set_symbol(" ").set_style(style);
                    }
                } else {
                    let end_x = draw_styled_text(buffer, x, y, glyph, 2.min(max_width), style);
                    if end_x <= x.saturating_add(1)
                        && let Some(spacer) = buffer.cell_mut((x + 1, y))
                    {
                        spacer.set_symbol(" ").set_style(style);
                    }
                }
            } else if cell.zero_width.is_some() {
                let safe_glyph = single_cell_terminal_glyph(glyph, cell.ch);
                if let Some(buf_cell) = buffer.cell_mut((x, y)) {
                    buf_cell.set_symbol(&safe_glyph).set_style(style);
                }
            } else {
                let safe = if hidden || cell.ch == '\0' || cell.ch.is_control() {
                    ' '
                } else if UnicodeWidthChar::width(cell.ch).unwrap_or(1) <= 1 {
                    cell.ch
                } else {
                    '?'
                };
                let mut safe_buf = [0_u8; 4];
                let safe_glyph = safe.encode_utf8(&mut safe_buf);
                if let Some(buf_cell) = buffer.cell_mut((x, y)) {
                    buf_cell.set_symbol(safe_glyph).set_style(style);
                }
            }
        }
    }

    if snapshot.display_offset > 0 && area.width >= 10 {
        let badge = format!(" ↑ {} lines ", snapshot.display_offset);
        let badge_w = (UnicodeWidthStr::width(badge.as_str()) as u16).min(area.width);
        let badge_x = area.right().saturating_sub(badge_w);
        draw_text(
            buffer,
            badge_x,
            area.y,
            &badge,
            area.right(),
            Style::default()
                .fg(theme.fg_bright)
                .bg(theme.border_focused)
                .add_modifier(Modifier::BOLD),
        );
    }

    let exited = snapshot.exit.is_some();
    if snapshot.cursor.visible && !exited && !suppress_cursor {
        let col = snapshot.cursor.col.min(snapshot.cols.saturating_sub(1));
        let row = snapshot.cursor.row.min(snapshot.rows.saturating_sub(1));
        if (col as usize) < max_cols && (row as usize) < max_rows {
            let x = area.x + col;
            let y = area.y + row;
            if focused {
                // Terminal cursor shape is preserved in the snapshot; ratatui
                // uses the terminal's block cursor for the live insertion point.
                let _ = snapshot.cursor.shape;
                *cursor = Some((x, y));
            } else if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_style(Style::default().fg(bg).bg(rgb_color(theme.terminal.cursor)));
            }
        }
    }

    if let Some(exit) = snapshot.exit {
        let message = match exit.code {
            Some(code) => format!(" Process exited (code {code}) · close with × or middle-click "),
            None => " Process terminated · close with × or middle-click ".to_owned(),
        };
        let width = (UnicodeWidthStr::width(message.as_str()) as u16).min(area.width);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(1);
        let rect = Rect::new(x, y, width, 1);
        fill(
            buffer,
            rect,
            Style::default()
                .bg(theme.bg_panel)
                .fg(theme.diag_warning)
                .add_modifier(Modifier::BOLD),
        );
        draw_text(
            buffer,
            x,
            y,
            &message,
            rect.right(),
            Style::default()
                .bg(theme.bg_panel)
                .fg(theme.diag_warning)
                .add_modifier(Modifier::BOLD),
        );
    }
}

const PROGRESS_BAR_CELLS: usize = 6;
const BUSY_GLYPH: &str = "◐";
const STATUS_SEPARATOR: &str = " │ ";
const STATUS_SEPARATOR_WIDTH: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressBadgeLevel {
    Full,
    Percent,
    Glyph,
}

#[derive(Debug, Clone)]
struct StatusPiece {
    text: String,
    style: Style,
}

#[derive(Debug, Clone)]
struct StatusSlot {
    pieces: Vec<StatusPiece>,
    width: u16,
}

impl StatusSlot {
    fn from_pieces(pieces: Vec<StatusPiece>) -> Self {
        let width = pieces
            .iter()
            .map(|piece| UnicodeWidthStr::width(piece.text.as_str()) as u16)
            .sum();
        Self { pieces, width }
    }
}

struct StatusSegment {
    text: String,
    style: Style,
    /// Lower values are kept first when the left side runs out of room.
    priority: u8,
}

fn progress_bar_text(percent: u8) -> String {
    let percent = percent.min(100) as usize;
    let filled = ((percent * PROGRESS_BAR_CELLS) + 50) / 100;
    let filled = filled.min(PROGRESS_BAR_CELLS);
    let mut out = String::with_capacity(PROGRESS_BAR_CELLS * 3);
    for index in 0..PROGRESS_BAR_CELLS {
        out.push(if index < filled { '█' } else { '░' });
    }
    out
}

fn progress_badge_color(state: ProgressState, theme: &Theme) -> Color {
    match state {
        ProgressState::Normal => theme.accent_green,
        ProgressState::Warning => theme.accent_amber,
        ProgressState::Error => theme.diag_error,
        ProgressState::Indeterminate => theme.accent_blue,
    }
}

/// Progress / busy badge for a terminal snapshot. `level` degrades the badge
/// from a mini bar plus percent to a percent label or a single glyph.
fn terminal_progress_badge(
    snapshot: &TerminalSnapshot,
    theme: &Theme,
    level: ProgressBadgeLevel,
) -> Option<(String, Color)> {
    if let Some(progress) = snapshot.progress {
        let color = progress_badge_color(progress.state, theme);
        let text = match progress.state {
            ProgressState::Indeterminate => match level {
                ProgressBadgeLevel::Glyph => "›".to_owned(),
                ProgressBadgeLevel::Full | ProgressBadgeLevel::Percent => "›››".to_owned(),
            },
            ProgressState::Normal | ProgressState::Warning | ProgressState::Error => {
                let percent = progress.percent.unwrap_or(0).min(100);
                match level {
                    ProgressBadgeLevel::Full => {
                        format!("{} {}%", progress_bar_text(percent), percent)
                    }
                    ProgressBadgeLevel::Percent => format!("{percent}%"),
                    ProgressBadgeLevel::Glyph => "█".to_owned(),
                }
            }
        };
        Some((text, color))
    } else if snapshot.shell.command_running {
        Some((BUSY_GLYPH.to_owned(), theme.fg_accent))
    } else {
        None
    }
}

fn terminal_slot(
    view: &View<'_>,
    theme: &Theme,
    level: ProgressBadgeLevel,
    name_max: Option<usize>,
) -> StatusSlot {
    let Some(session) = view
        .active_terminal
        .and_then(|id| view.terminals.session(id))
    else {
        return StatusSlot::from_pieces(vec![StatusPiece {
            text: " AI: none ".to_owned(),
            style: Style::default().fg(theme.fg_muted).bg(theme.bg_status),
        }]);
    };
    let state = activity_for(view, session.id());
    let snapshot = session.snapshot();
    let base_style = Style::default()
        .fg(theme.fg_bright)
        .bg(theme.bg_tab_active)
        .add_modifier(active_emphasis(theme));
    let icon = if session.icon().is_empty() {
        ""
    } else {
        session.icon()
    };
    let name = match name_max {
        Some(max) => truncate_display(session.name(), max),
        None => session.name().to_owned(),
    };
    let mut pieces = vec![
        StatusPiece {
            text: " ".to_owned(),
            style: base_style,
        },
        StatusPiece {
            text: state.glyph().to_owned(),
            style: base_style.fg(activity_color(state, theme)),
        },
        StatusPiece {
            text: format!(" {icon} {name}"),
            style: base_style,
        },
    ];
    if let Some((badge, color)) = terminal_progress_badge(&snapshot, theme, level) {
        pieces.push(StatusPiece {
            text: format!(" {badge}"),
            style: base_style.fg(color),
        });
    }
    pieces.push(StatusPiece {
        text: " ".to_owned(),
        style: base_style,
    });
    StatusSlot::from_pieces(pieces)
}

fn terminal_badge_levels(snapshot: &TerminalSnapshot) -> &'static [ProgressBadgeLevel] {
    if snapshot.progress.is_some() {
        &[
            ProgressBadgeLevel::Full,
            ProgressBadgeLevel::Percent,
            ProgressBadgeLevel::Glyph,
        ]
    } else {
        &[ProgressBadgeLevel::Full]
    }
}

fn terminal_natural_slot(view: &View<'_>, theme: &Theme, max_width: u16) -> Option<StatusSlot> {
    if max_width == 0 {
        return None;
    }
    let Some(session) = view
        .active_terminal
        .and_then(|id| view.terminals.session(id))
    else {
        let slot = terminal_slot(view, theme, ProgressBadgeLevel::Full, None);
        return (slot.width <= max_width).then_some(slot);
    };
    let snapshot = session.snapshot();
    for &level in terminal_badge_levels(&snapshot) {
        let slot = terminal_slot(view, theme, level, None);
        if slot.width <= max_width {
            return Some(slot);
        }
    }
    None
}

fn terminal_truncated_slot(view: &View<'_>, theme: &Theme, max_width: u16) -> Option<StatusSlot> {
    if max_width == 0 {
        return None;
    }
    let Some(session) = view
        .active_terminal
        .and_then(|id| view.terminals.session(id))
    else {
        if max_width < 4 {
            return None;
        }
        let text = truncate_display("AI: none", max_width as usize);
        return Some(StatusSlot::from_pieces(vec![StatusPiece {
            text,
            style: Style::default().fg(theme.fg_muted).bg(theme.bg_status),
        }]));
    };
    let snapshot = session.snapshot();
    for &level in terminal_badge_levels(&snapshot) {
        let overhead = terminal_slot(view, theme, level, Some(0)).width;
        if max_width > overhead {
            let name_budget = (max_width - overhead) as usize;
            let slot = terminal_slot(view, theme, level, Some(name_budget));
            if slot.width <= max_width {
                return Some(slot);
            }
        }
    }
    None
}

fn terminal_minimal_slot(view: &View<'_>, theme: &Theme, max_width: u16) -> Option<StatusSlot> {
    if max_width == 0 {
        return None;
    }
    let Some(session) = view
        .active_terminal
        .and_then(|id| view.terminals.session(id))
    else {
        let text = truncate_display("AI: none", max_width as usize);
        return (!text.is_empty()).then(|| {
            StatusSlot::from_pieces(vec![StatusPiece {
                text,
                style: Style::default().fg(theme.fg_muted).bg(theme.bg_status),
            }])
        });
    };
    let glyph = activity_for(view, session.id()).glyph();
    let raw = format!(" {glyph} {}", session.name());
    let text = truncate_display(&raw, max_width as usize);
    if text.is_empty() {
        return None;
    }
    let style = Style::default()
        .fg(theme.fg_bright)
        .bg(theme.bg_tab_active)
        .add_modifier(active_emphasis(theme));
    Some(StatusSlot::from_pieces(vec![StatusPiece { text, style }]))
}

fn fit_terminal_slot(view: &View<'_>, theme: &Theme, max_width: u16) -> Option<StatusSlot> {
    terminal_natural_slot(view, theme, max_width)
        .or_else(|| terminal_truncated_slot(view, theme, max_width))
        .or_else(|| terminal_minimal_slot(view, theme, max_width))
}

fn focus_capsule(view: &View<'_>) -> Option<(&'static str, &'static str)> {
    if view.focus == Focus::AiDock {
        Some((" AI FOCUS · Alt+←/→ ", " AI "))
    } else if view.output.focused {
        Some((" OUTPUT FOCUS ", " OUT "))
    } else if view
        .code_intel
        .as_ref()
        .is_some_and(|intel| intel.problems_focused)
    {
        Some((" PROBLEMS FOCUS ", " PROB "))
    } else if view.panel_terminal_focused {
        Some((" TERMINAL FOCUS ", " TERM "))
    } else if view.scm.as_ref().is_some_and(|scm| scm.commit_focused) {
        Some((" SCM COMMIT FOCUS ", " SCM "))
    } else {
        None
    }
}

fn status_pill_style(theme: &Theme) -> Style {
    let background = theme.fg_accent;
    Style::default()
        .fg(inverse_text_color(theme, background))
        .bg(background)
        .add_modifier(Modifier::BOLD)
}

fn build_status_segments(view: &View<'_>, theme: &Theme) -> Vec<StatusSegment> {
    const PRIORITY_CONTEXT: u8 = 0;
    const PRIORITY_CURSOR: u8 = 1;
    const PRIORITY_DIAGNOSTICS: u8 = 2;
    const PRIORITY_LSP: u8 = 3;
    const PRIORITY_REVIEW: u8 = 4;
    const PRIORITY_META: u8 = 5;

    let mut segments = Vec::new();
    let git_diff = view.review.as_ref().and_then(|review| {
        review.diff.as_ref().and_then(|diff| match diff.kind {
            DiffPaneKind::Git {
                old_label,
                new_label,
            } => Some((diff, old_label, new_label)),
            DiffPaneKind::Review => None,
        })
    });
    let active_status_tab = if view.active_group == 1 {
        view.secondary_editor
            .as_ref()
            .and_then(|group| group.active_tab.and_then(|index| group.tabs.get(index)))
    } else {
        view.active_tab.and_then(|index| view.tabs.get(index))
    };
    if let Some((diff, _, _)) = git_diff {
        if diff.relative_path.is_empty() {
            segments.push(StatusSegment {
                text: format!("Diff: {}", diff.file_name),
                style: Style::default().fg(theme.fg_primary).bg(theme.bg_status),
                priority: PRIORITY_CONTEXT,
            });
        } else {
            segments.push(StatusSegment {
                text: format!("Diff: {}", diff.relative_path),
                style: Style::default().fg(theme.fg_primary).bg(theme.bg_status),
                priority: PRIORITY_CONTEXT,
            });
        }
        if let Some(tab) = active_status_tab {
            segments.push(StatusSegment {
                text: "UTF-8".to_owned(),
                style: status_muted(theme),
                priority: PRIORITY_META,
            });
            segments.push(StatusSegment {
                text: tab.document.language().label().to_owned(),
                style: status_muted(theme),
                priority: PRIORITY_META,
            });
        }
    } else {
        match active_status_tab {
            Some(tab) => {
                let document = tab.document;
                let dirty = if document.is_dirty() { " ●" } else { "" };
                segments.push(StatusSegment {
                    text: format!("{}{}", document.file_name(), dirty),
                    style: Style::default().fg(theme.fg_primary).bg(theme.bg_status),
                    priority: PRIORITY_CONTEXT,
                });
                segments.push(StatusSegment {
                    text: "UTF-8".to_owned(),
                    style: status_muted(theme),
                    priority: PRIORITY_META,
                });
                segments.push(StatusSegment {
                    text: document.language().label().to_owned(),
                    style: status_muted(theme),
                    priority: PRIORITY_META,
                });
                let cursor = document.cursor();
                segments.push(StatusSegment {
                    text: format!("Ln {}, Col {}", cursor.line + 1, cursor.col + 1),
                    style: status_muted(theme),
                    priority: PRIORITY_CURSOR,
                });
            }
            None => {
                segments.push(StatusSegment {
                    text: "Kurode".to_owned(),
                    style: Style::default()
                        .fg(theme.fg_accent)
                        .bg(theme.bg_status)
                        .add_modifier(Modifier::BOLD),
                    priority: PRIORITY_CONTEXT,
                });
                segments.push(StatusSegment {
                    text: format!("Workspace: {}", view.workspace_name),
                    style: status_muted(theme),
                    priority: PRIORITY_CURSOR,
                });
            }
        }
    }
    if let Some(intel) = view.code_intel.as_ref() {
        if let Some(counts) = intel.diagnostic_counts {
            let any = counts.errors > 0 || counts.warnings > 0 || counts.infos > 0;
            if any || intel.lsp_status.is_some() {
                let error_style = if counts.errors > 0 {
                    Style::default()
                        .fg(theme.diag_error)
                        .bg(theme.bg_status)
                        .add_modifier(Modifier::BOLD)
                } else {
                    status_muted(theme)
                };
                segments.push(StatusSegment {
                    text: format!("✖ {}", counts.errors),
                    style: error_style,
                    priority: PRIORITY_DIAGNOSTICS,
                });
                let warning_style = if counts.warnings > 0 {
                    Style::default()
                        .fg(theme.diag_warning)
                        .bg(theme.bg_status)
                        .add_modifier(Modifier::BOLD)
                } else {
                    status_muted(theme)
                };
                segments.push(StatusSegment {
                    text: format!("⚠ {}", counts.warnings),
                    style: warning_style,
                    priority: PRIORITY_DIAGNOSTICS,
                });
                if counts.infos > 0 {
                    segments.push(StatusSegment {
                        text: format!("ℹ {}", counts.infos),
                        style: Style::default().fg(theme.diag_info).bg(theme.bg_status),
                        priority: PRIORITY_DIAGNOSTICS,
                    });
                }
            }
        }
        if let Some(lsp) = intel.lsp_status.as_ref() {
            let (text, style) = match lsp.state {
                LspStatusState::Ready => (
                    format!("LSP: {}", lsp.server),
                    Style::default().fg(theme.accent_green).bg(theme.bg_status),
                ),
                LspStatusState::Starting => (
                    "LSP: starting".to_owned(),
                    Style::default().fg(theme.accent_amber).bg(theme.bg_status),
                ),
                LspStatusState::Offline => (
                    "LSP: offline".to_owned(),
                    Style::default().fg(theme.diag_error).bg(theme.bg_status),
                ),
            };
            segments.push(StatusSegment {
                text,
                style,
                priority: PRIORITY_LSP,
            });
        }
    }
    if let Some(review) = view.review.as_ref() {
        if let Some((_, old_label, new_label)) = git_diff {
            segments.push(StatusSegment {
                text: format!("Git Diff: {old_label} → {new_label}"),
                style: Style::default().fg(theme.accent_purple).bg(theme.bg_status),
                priority: PRIORITY_REVIEW,
            });
        } else {
            let mode = match review.mode {
                ReviewMode::Passive => "Passive",
                ReviewMode::Interactive => "Interactive",
            };
            let hunks = review.hunks.len();
            let plural = if hunks == 1 { "" } else { "s" };
            let style = if hunks > 0 {
                Style::default()
                    .fg(theme.accent_amber)
                    .bg(theme.bg_status)
                    .add_modifier(Modifier::BOLD)
            } else if review.mode == ReviewMode::Interactive {
                Style::default().fg(theme.accent_purple).bg(theme.bg_status)
            } else {
                status_muted(theme)
            };
            segments.push(StatusSegment {
                text: format!("Review: {mode} · {hunks} hunk{plural}"),
                style,
                priority: PRIORITY_REVIEW,
            });
        }
    }
    if view.secondary_editor.is_some() {
        segments.push(StatusSegment {
            text: format!("Pane {}/2", view.active_group.min(1) + 1),
            style: status_muted(theme),
            priority: PRIORITY_META,
        });
    }
    segments
}

fn status_segments_width(segments: &[StatusSegment]) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let text_width: usize = segments
        .iter()
        .map(|segment| UnicodeWidthStr::width(segment.text.as_str()))
        .sum();
    text_width + (segments.len() - 1) * STATUS_SEPARATOR_WIDTH
}

fn render_status_segments(
    buffer: &mut Buffer,
    start_x: u16,
    y: u16,
    budget: usize,
    segments: &[StatusSegment],
    theme: &Theme,
) {
    if segments.is_empty() || budget == 0 {
        return;
    }
    let separator_style = Style::default().fg(theme.border_normal).bg(theme.bg_status);
    let full_width = u16::try_from(budget).unwrap_or(u16::MAX);
    let full_end = start_x.saturating_add(full_width);
    if status_segments_width(segments) <= budget {
        // Wide screens keep every segment in its original display order.
        let mut x = start_x;
        for (index, segment) in segments.iter().enumerate() {
            if index > 0 {
                x = draw_status_segment(buffer, x, y, full_end, STATUS_SEPARATOR, separator_style);
            }
            x = draw_status_segment(buffer, x, y, full_end, &segment.text, segment.style);
        }
        return;
    }
    // Constrained widths: keep higher-priority segments first, degrade the
    // first segment that no longer fits to an ellipsis, and stop.
    let mut ordered: Vec<&StatusSegment> = segments.iter().collect();
    ordered.sort_by_key(|segment| segment.priority);
    let soft_width = budget.saturating_sub(1);
    let soft_end = start_x.saturating_add(u16::try_from(soft_width).unwrap_or(u16::MAX));
    let mut x = start_x;
    for (index, segment) in ordered.iter().enumerate() {
        let separator_width = if index > 0 { STATUS_SEPARATOR_WIDTH } else { 0 };
        let available = soft_end.saturating_sub(x) as usize;
        let text_width = UnicodeWidthStr::width(segment.text.as_str());
        if separator_width + text_width <= available {
            if index > 0 {
                x = draw_status_segment(buffer, x, y, soft_end, STATUS_SEPARATOR, separator_style);
            }
            x = draw_status_segment(buffer, x, y, soft_end, &segment.text, segment.style);
            continue;
        }
        let drew_marker = if separator_width > 0 && available > separator_width {
            x = draw_status_segment(buffer, x, y, soft_end, STATUS_SEPARATOR, separator_style);
            let remaining = soft_end.saturating_sub(x) as usize;
            let truncated = truncate_display(&segment.text, remaining);
            draw_status_segment(buffer, x, y, soft_end, &truncated, segment.style);
            true
        } else if available >= 1 {
            if separator_width == 0 {
                let truncated = truncate_display(&segment.text, available);
                draw_status_segment(buffer, x, y, soft_end, &truncated, segment.style);
            } else {
                draw_status_segment(buffer, x, y, soft_end, "…", segment.style);
            }
            true
        } else {
            false
        };
        if !drew_marker && x < full_end {
            draw_status_segment(buffer, x, y, full_end, "…", segment.style);
        }
        break;
    }
}

fn draw_status_slot(buffer: &mut Buffer, mut x: u16, y: u16, max_x: u16, slot: &StatusSlot) -> u16 {
    for piece in &slot.pieces {
        if x >= max_x {
            break;
        }
        x = draw_status_segment(buffer, x, y, max_x, &piece.text, piece.style);
    }
    x
}

fn render_status_bar(buffer: &mut Buffer, layout: &Layout, theme: &Theme, view: &View<'_>) {
    let area = layout.status;
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill(
        buffer,
        area,
        Style::default().bg(theme.bg_status).fg(theme.fg_muted),
    );

    let left_start = area.x.saturating_add(1);
    let right_end = area.right().saturating_sub(1);
    let usable_width = right_end.saturating_sub(left_start);
    if usable_width == 0 {
        return;
    }

    // Reserve the right-side slots before drawing the left segments so they
    // can never be overwritten. Degradation rule at narrow widths:
    // 1. keep the focus capsule, degrading the terminal progress badge
    //    (bar+percent -> percent -> glyph) and then truncating the session name;
    // 2. shorten the capsule to its compact label;
    // 3. if both still cannot fit, show the capsule alone, and if even the
    //    compact capsule does not fit, show the (truncated) terminal status.
    let capsule = focus_capsule(view);
    let gap: u16 = 1;
    let cap_full_width = capsule
        .map(|(full, _)| UnicodeWidthStr::width(full) as u16)
        .unwrap_or(0);
    let cap_short_width = capsule
        .map(|(_, short)| UnicodeWidthStr::width(short) as u16)
        .unwrap_or(0);
    let mut chosen_capsule: Option<(&'static str, u16)> = None;
    let mut chosen_terminal: Option<StatusSlot> = None;
    if let Some((full, short)) = capsule {
        if cap_full_width <= usable_width {
            let max_terminal = usable_width.saturating_sub(cap_full_width.saturating_add(gap));
            if let Some(slot) = fit_terminal_slot(view, theme, max_terminal) {
                chosen_capsule = Some((full, cap_full_width));
                chosen_terminal = Some(slot);
            }
        }
        if chosen_capsule.is_none() && cap_short_width <= usable_width {
            let max_terminal = usable_width.saturating_sub(cap_short_width.saturating_add(gap));
            if let Some(slot) = fit_terminal_slot(view, theme, max_terminal) {
                chosen_capsule = Some((short, cap_short_width));
                chosen_terminal = Some(slot);
            }
        }
        if chosen_capsule.is_none() {
            if cap_full_width <= usable_width {
                chosen_capsule = Some((full, cap_full_width));
            } else if cap_short_width <= usable_width {
                chosen_capsule = Some((short, cap_short_width));
            } else {
                chosen_terminal = fit_terminal_slot(view, theme, usable_width);
            }
        }
    } else {
        chosen_terminal = fit_terminal_slot(view, theme, usable_width);
    }

    let mut right_cursor = right_end;
    let terminal_x = chosen_terminal.as_ref().map(|slot| {
        let x = right_cursor.saturating_sub(slot.width);
        right_cursor = x;
        x
    });
    let capsule_x = chosen_capsule.map(|(_, width)| {
        if chosen_terminal.is_some() {
            right_cursor = right_cursor.saturating_sub(gap);
        }
        let x = right_cursor.saturating_sub(width);
        right_cursor = x;
        x
    });
    let right_start = right_cursor;
    let left_max = if right_start > left_start {
        right_start.saturating_sub(1).max(left_start)
    } else {
        left_start
    };
    let left_budget = left_max.saturating_sub(left_start) as usize;
    if left_budget > 0 {
        let segments = build_status_segments(view, theme);
        render_status_segments(buffer, left_start, area.y, left_budget, &segments, theme);
    }
    if let (Some(slot), Some(x)) = (chosen_terminal.as_ref(), terminal_x) {
        draw_status_slot(buffer, x, area.y, right_end, slot);
    }
    if let (Some((text, width)), Some(x)) = (chosen_capsule, capsule_x) {
        draw_status_segment(
            buffer,
            x,
            area.y,
            x.saturating_add(width),
            text,
            status_pill_style(theme),
        );
    }
}

fn draw_status_segment(
    buffer: &mut Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    style: Style,
) -> u16 {
    if x >= max_x {
        return max_x;
    }
    let max_width = max_x.saturating_sub(x) as usize;
    let width = UnicodeWidthStr::width(text).min(max_width) as u16;
    draw_styled_text(buffer, x, y, text, max_width, style);
    x.saturating_add(width)
}

fn render_overlay(
    buffer: &mut Buffer,
    layout: &Layout,
    theme: &Theme,
    overlay: &OverlayModel,
    hits: &mut HitMap,
) {
    let area = layout.area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    hits.push(HitTarget::OverlayBackdrop, area);

    let items_len = overlay.items.len();
    let desired_height = items_len as u16 + 5;
    let popup_width = if area.width > 4 {
        area.width.saturating_sub(4).min(64)
    } else {
        area.width
    };
    let popup_height = desired_height.min(area.height);
    if popup_width == 0 || popup_height == 0 {
        return;
    }
    let popup = Rect::new(
        area.x + (area.width.saturating_sub(popup_width)) / 2,
        area.y + (area.height.saturating_sub(popup_height)) / 2,
        popup_width,
        popup_height,
    );
    clear_rect(
        buffer,
        popup,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    draw_box(buffer, popup, theme.border_focused, theme.bg_panel);
    hits.push(HitTarget::OverlayPanel, popup);

    // Title row.
    if popup.height >= 4 {
        draw_text(
            buffer,
            popup.x + 2,
            popup.y + 1,
            &overlay.title,
            popup.right().saturating_sub(2),
            Style::default()
                .fg(theme.fg_bright)
                .bg(theme.bg_panel)
                .add_modifier(Modifier::BOLD),
        );
    }
    if popup.height >= 5 {
        let div_y = popup.y + 2;
        let div_style = Style::default().fg(theme.border_normal).bg(theme.bg_panel);
        let border_cap_style = Style::default().fg(theme.border_focused).bg(theme.bg_panel);
        if let Some(cell) = buffer.cell_mut((popup.x, div_y)) {
            cell.set_symbol("├").set_style(border_cap_style);
        }
        for x in popup.x + 1..popup.right().saturating_sub(1) {
            if let Some(cell) = buffer.cell_mut((x, div_y)) {
                cell.set_symbol("─").set_style(div_style);
            }
        }
        if let Some(cell) = buffer.cell_mut((popup.right().saturating_sub(1), div_y)) {
            cell.set_symbol("┤").set_style(border_cap_style);
        }
    }

    let list_top = if popup.height >= 5 {
        popup.y + 3
    } else {
        popup.y + 2
    };
    let footer_y = popup.bottom().saturating_sub(2);
    let visible_rows = footer_y.saturating_sub(list_top) as usize;
    if visible_rows > 0 && items_len > 0 {
        let selected = overlay.selected.min(items_len - 1);
        let start = if items_len <= visible_rows {
            0
        } else {
            selected
                .saturating_sub(visible_rows.saturating_sub(1))
                .min(items_len - visible_rows)
        };
        for (row, index) in (start..items_len).take(visible_rows).enumerate() {
            let item = &overlay.items[index];
            let y = list_top + row as u16;
            let row_rect = Rect::new(popup.x + 1, y, popup.width.saturating_sub(2), 1);
            let is_selected = index == selected;
            let bg = if is_selected {
                theme.bg_selection
            } else {
                theme.bg_panel
            };
            let fg = if !item.enabled {
                theme.fg_muted
            } else if is_selected {
                theme.fg_bright
            } else {
                theme.fg_primary
            };
            fill(buffer, row_rect, Style::default().bg(bg).fg(fg));
            hits.push(HitTarget::OverlayItem { index }, row_rect);

            let icon = if item.icon.is_empty() {
                " "
            } else {
                item.icon.as_str()
            };
            let icon_color = if item.enabled {
                theme.fg_accent
            } else {
                theme.fg_muted
            };
            let mut x = row_rect.x + 1;
            draw_text(
                buffer,
                x,
                y,
                icon,
                row_rect.right().saturating_sub(1),
                Style::default().fg(icon_color).bg(bg),
            );
            x = x
                .saturating_add(UnicodeWidthStr::width(icon) as u16)
                .saturating_add(2);
            let hint_width = UnicodeWidthStr::width(item.hint.as_str()) as u16;
            let hint_x = row_rect
                .right()
                .saturating_sub(2)
                .saturating_sub(hint_width);
            let label_right = if item.hint.is_empty() || hint_x <= x {
                row_rect.right().saturating_sub(1)
            } else {
                hint_x.saturating_sub(1)
            };
            if x < label_right {
                draw_text(
                    buffer,
                    x,
                    y,
                    &item.label,
                    label_right,
                    Style::default().fg(fg).bg(bg),
                );
            }
            if !item.hint.is_empty() && hint_x > x && hint_x + hint_width < row_rect.right() {
                draw_text(
                    buffer,
                    hint_x,
                    y,
                    &item.hint,
                    row_rect.right().saturating_sub(1),
                    Style::default().fg(theme.muted_on(bg)).bg(bg),
                );
            }
            if is_selected {
                buffer.cell_mut((row_rect.x, y)).map(|cell| {
                    cell.set_symbol("▎")
                        .set_style(Style::default().fg(theme.fg_accent).bg(bg))
                });
            }
        }
    }

    if popup.height >= 3 {
        let footer = "↑↓ Select   Enter Open   Esc Cancel";
        let inner_width = popup.width.saturating_sub(2);
        let footer = truncate_display(footer, inner_width as usize);
        let footer_width = UnicodeWidthStr::width(footer.as_str()) as u16;
        let footer_x = popup.x + 1 + inner_width.saturating_sub(footer_width) / 2;
        draw_text(
            buffer,
            footer_x,
            footer_y,
            &footer,
            popup.right().saturating_sub(1),
            Style::default().fg(theme.fg_muted).bg(theme.bg_panel),
        );
    }
}

fn render_toast(buffer: &mut Buffer, layout: &Layout, theme: &Theme, toast: ToastView<'_>) {
    let area = layout.area;
    if area.height < 2 || area.width < 8 {
        return;
    }
    let accent = match toast.level {
        ToastLevel::Info => theme.diag_info,
        ToastLevel::Warn => theme.diag_warning,
        ToastLevel::Error => theme.diag_error,
    };
    let icon = match toast.level {
        ToastLevel::Info => "ℹ",
        ToastLevel::Warn => "⚠",
        ToastLevel::Error => "✖",
    };
    let max_message_width = area.width.saturating_sub(10).min(52) as usize;
    let mut message = toast.message.to_owned();
    if UnicodeWidthStr::width(message.as_str()) > max_message_width {
        message = truncate_display(&message, max_message_width);
    }
    let content = format!("{icon} {message}");
    let width = (UnicodeWidthStr::width(content.as_str()) as u16 + 5)
        .min(area.width)
        .max(8);
    let y = if layout.status.height > 0 {
        layout.status.y.saturating_sub(1)
    } else {
        area.bottom().saturating_sub(1)
    };
    let rect = Rect::new(area.right().saturating_sub(width), y, width, 1);
    clear_rect(
        buffer,
        rect,
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
    buffer.cell_mut((rect.x, y)).map(|cell| {
        cell.set_symbol("▎")
            .set_style(Style::default().fg(accent).bg(theme.bg_panel))
    });
    draw_text(
        buffer,
        rect.x + 2,
        y,
        &content,
        rect.right().saturating_sub(1),
        Style::default().bg(theme.bg_panel).fg(theme.fg_primary),
    );
}

fn single_cell_terminal_glyph(glyph: &str, base: char) -> String {
    let sanitized: String = glyph
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if UnicodeWidthStr::width(sanitized.as_str()) <= 1 {
        return if sanitized.is_empty() {
            " ".to_owned()
        } else {
            sanitized
        };
    }
    let stripped: String = sanitized.chars().filter(|ch| *ch != '\u{fe0f}').collect();
    if !stripped.is_empty() && UnicodeWidthStr::width(stripped.as_str()) <= 1 {
        return stripped;
    }
    if base.is_control() {
        " ".to_owned()
    } else if UnicodeWidthChar::width(base).unwrap_or(1) <= 1 {
        base.to_string()
    } else {
        "?".to_owned()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_scrollbar(
    buffer: &mut Buffer,
    x: u16,
    y: u16,
    height: u16,
    total: usize,
    visible: usize,
    offset: usize,
    bg: Color,
    theme: &Theme,
) {
    if height < 3 || total <= visible || visible == 0 {
        return;
    }
    let track_len = height as usize;
    let thumb_len = ((visible * track_len) / total).clamp(1, track_len);
    let max_offset = total.saturating_sub(visible);
    let max_thumb_pos = track_len.saturating_sub(thumb_len);
    let thumb_start = offset
        .min(max_offset)
        .saturating_mul(max_thumb_pos)
        .checked_div(max_offset)
        .unwrap_or(0);
    let thumb_end = thumb_start + thumb_len;
    for row in 0..track_len {
        let cy = y + row as u16;
        let is_thumb = row >= thumb_start && row < thumb_end;
        if let Some(cell) = buffer.cell_mut((x, cy)) {
            if is_thumb {
                cell.set_symbol("┃")
                    .set_style(Style::default().fg(theme.border_focused).bg(bg));
            } else {
                cell.set_symbol("│")
                    .set_style(Style::default().fg(theme.border_normal).bg(bg));
            }
        }
    }
}

fn git_change_color(change: GitChange, theme: &Theme) -> Color {
    match change {
        GitChange::Modified => theme.accent_amber,
        GitChange::Added | GitChange::Untracked => theme.accent_green,
        GitChange::Deleted => theme.accent_red,
        GitChange::Renamed => theme.accent_purple,
        GitChange::Conflicted => theme.diag_error,
    }
}

fn tone_color(tone: IconTone, theme: &Theme) -> Color {
    match tone {
        IconTone::Folder => theme.accent_blue,
        IconTone::Blue => theme.accent_blue,
        IconTone::Purple => theme.accent_purple,
        IconTone::Green => theme.accent_green,
        IconTone::Amber => theme.accent_amber,
        IconTone::Red => theme.accent_red,
        IconTone::Cyan => theme.accent_cyan,
        IconTone::Muted => theme.fg_muted,
    }
}

fn status_muted(theme: &Theme) -> Style {
    Style::default().fg(theme.fg_muted).bg(theme.bg_status)
}

fn terminal_bg_color(theme: &Theme) -> Color {
    if theme.transparent_background {
        Color::Reset
    } else {
        rgb_color(theme.terminal.background)
    }
}

/// Foreground color for text drawn on an inverted/accent background. When the
/// background is `Color::Reset`, fall back to a dark ink so highlighted text
/// stays readable regardless of host terminal color; otherwise pick a readable
/// contrast color based on the actual drawn background.
pub(crate) fn inverse_text_color(theme: &Theme, background: Color) -> Color {
    if background == Color::Reset {
        Color::Rgb(0x0a, 0x0a, 0x0a)
    } else {
        theme.contrast_text_color(background)
    }
}

fn rgb_color(color: RgbColor) -> Color {
    Color::Rgb(color.r, color.g, color.b)
}

pub(crate) fn fill(buffer: &mut Buffer, rect: Rect, style: Style) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    buffer.set_style(rect, style);
}

pub(crate) fn clear_rect(buffer: &mut Buffer, rect: Rect, style: Style) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_symbol(" ").set_style(style);
            }
        }
    }
}

/// Draw one grapheme (or run of spaces) with `style`, restoring the style on
/// wide-character continuation cells that `Buffer::set_stringn` resets.
pub(crate) fn draw_styled_text(
    buffer: &mut Buffer,
    x: u16,
    y: u16,
    text: &str,
    max_width: usize,
    style: Style,
) -> u16 {
    if max_width == 0 || x >= buffer.area.right() {
        return x;
    }
    if text.is_ascii() {
        let (end_x, _) = buffer.set_stringn(x, y, text, max_width, style);
        return end_x;
    }
    let mut cursor_x = x;
    let mut remaining = max_width;
    for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text, true) {
        if grapheme.contains(char::is_control) {
            continue;
        }
        let width = UnicodeWidthStr::width(grapheme);
        if width == 0 {
            continue;
        }
        if width > remaining {
            break;
        }
        let (next_x, _) = buffer.set_stringn(cursor_x, y, grapheme, width, style);
        for cell_x in cursor_x.saturating_add(1)..next_x {
            if let Some(cell) = buffer.cell_mut((cell_x, y)) {
                cell.set_symbol(" ").set_style(style);
            }
        }
        cursor_x = next_x;
        remaining -= width;
        if cursor_x >= buffer.area.right() {
            break;
        }
    }
    cursor_x
}

pub(crate) fn draw_text(buffer: &mut Buffer, x: u16, y: u16, text: &str, max_x: u16, style: Style) {
    if x >= max_x {
        return;
    }
    let max_width = max_x.saturating_sub(x) as usize;
    draw_styled_text(buffer, x, y, text, max_width, style);
}

pub(crate) fn draw_box(buffer: &mut Buffer, rect: Rect, border: Color, bg: Color) {
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    let style = Style::default().fg(border).bg(bg);
    let right = rect.right() - 1;
    let bottom = rect.bottom() - 1;
    for x in rect.x + 1..right {
        if let Some(cell) = buffer.cell_mut((x, rect.y)) {
            cell.set_symbol("─").set_style(style);
        }
        if let Some(cell) = buffer.cell_mut((x, bottom)) {
            cell.set_symbol("─").set_style(style);
        }
    }
    for y in rect.y + 1..bottom {
        if let Some(cell) = buffer.cell_mut((rect.x, y)) {
            cell.set_symbol("│").set_style(style);
        }
        if let Some(cell) = buffer.cell_mut((right, y)) {
            cell.set_symbol("│").set_style(style);
        }
    }
    let corners = [
        (rect.x, rect.y, "╭"),
        (right, rect.y, "╮"),
        (rect.x, bottom, "╰"),
        (right, bottom, "╯"),
    ];
    for (x, y, symbol) in corners {
        if let Some(cell) = buffer.cell_mut((x, y)) {
            cell.set_symbol(symbol).set_style(style);
        }
    }
}

pub(crate) fn truncate_display(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut width = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > max_width.saturating_sub(1) {
            break;
        }
        out.push_str(grapheme);
        width += grapheme_width;
    }
    out.push('…');
    out
}

/// Keep the trailing part of `text` when it exceeds `max_width`, prefixed by
/// an ellipsis so typing at the end of a long commit message stays visible.
fn truncate_tail_display(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let budget = max_width - 1;
    let mut width = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > budget {
            break;
        }
        width += grapheme_width;
        start = index;
    }
    format!("…{}", &text[start..])
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use kurode_config::Config;
    use kurode_core::{Document, FileTree, Focus};
    use kurode_syntax::{SyntaxLanguage, SyntaxState};
    use kurode_term::{
        CursorShape, ExitInfo, ProgressState, RgbColor, ShellIntegration, SnapCell, SnapCursor,
        SnapFlags, TerminalManager, TerminalProgress, TerminalSnapshot,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc;

    use super::*;
    use crate::Ui;
    use crate::layout::LayoutState;

    fn buffer_text(buffer: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    fn workspace_fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("README.md"), "# Demo\n\nHello\n").unwrap();
        fs::write(
            temp.path().join("src/main.rs"),
            fs::read_to_string(temp.path().join("README.md")).unwrap(),
        )
        .unwrap();
        temp
    }

    fn draw_ui(
        ui: &mut Ui,
        view: &View<'_>,
        width: u16,
        height: u16,
    ) -> (Buffer, Option<(u16, u16)>) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let _ = ui.draw(frame, view);
            })
            .unwrap();
        (terminal.backend().buffer().clone(), ui.last_cursor)
    }

    #[test]
    fn renders_three_pane_skeleton_tree_and_hit_targets() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Explorer,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &[],
            active_tab: None,
            terminals: &manager,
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
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("src"), "sidebar lists directories");
        assert!(text.contains("README.md"));
        assert!(text.contains("No AI session"));
        assert!(text.contains("Use + above to start a session"));
        assert!(!text.contains("Claude, Codex, Kimi"));
        assert!(text.contains("A zero-VRAM TUI IDE"));
        assert!(text.contains("Kurode"));
        assert!(cursor.is_none());

        let dock_layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        assert_eq!(dock_layout.dock_tabs.height, 2);
        assert_eq!(dock_layout.dock_content.y, dock_layout.dock_tabs.bottom());
        assert!(text.contains("AI SESSIONS"));

        // Hit testing: sidebar row, activity icon, separator, dock plus button.
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let sidebar = layout.sidebar.unwrap();
        assert!(matches!(
            ui.hits.hit(sidebar.x + 3, sidebar.y + 1),
            Some(HitTarget::SidebarEntry { .. })
        ));
        assert_eq!(
            ui.hits.hit(layout.activity.x + 1, layout.activity.y),
            Some(&HitTarget::ActivityExplorer)
        );
        let sep = layout.sidebar_separator.unwrap();
        assert_eq!(
            ui.hits.hit(sep.x, sep.y + 3),
            Some(&HitTarget::Separator(SeparatorKind::Sidebar))
        );
        let dock_tabs = layout.dock_tabs;
        assert_eq!(
            ui.hits.hit(dock_tabs.right() - 1, dock_tabs.y),
            Some(&HitTarget::DockNewButton)
        );
        assert_eq!(ui.hits.hit(layout.status.x + 1, layout.status.y), None);
    }

    #[test]
    fn renders_document_tabs_gutter_cursor_and_dirty_marker() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut document = Document::open(temp.path().join("src/main.rs")).unwrap();
        document.buffer_mut().move_document_end(false);
        document.buffer_mut().insert_text("x");
        assert!(document.is_dirty());
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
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
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("main.rs"));
        assert!(text.contains("●"));
        assert!(text.contains("Hello"));
        assert!(text.contains("Rust"));
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let cursor_pos = cursor.expect("focused editor must place the terminal cursor");
        assert!(cursor_pos.0 >= layout.editor_content.x);
        assert!(cursor_pos.1 >= layout.editor_content.y);
        assert_eq!(
            ui.hits.hit(layout.editor_tabs.x + 2, layout.editor_tabs.y),
            Some(&HitTarget::EditorTab { index: 0 })
        );
        let close_x = layout.editor_tabs.right().min(layout.editor_tabs.x + 14);
        let _ = close_x;
    }

    #[test]
    fn modal_overlay_hides_background_editor_cursor() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let document = Document::open(temp.path().join("src/main.rs")).unwrap();
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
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
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 40);
        let cursor_pos = cursor.expect("focused editor shows hardware cursor");
        let before = buffer.cell(cursor_pos).expect("cursor cell").style();
        let overlay = OverlayModel::new(
            "Pick",
            vec![OverlayItem {
                id: 0,
                icon: ">".to_owned(),
                label: "Shell".to_owned(),
                hint: String::new(),
                enabled: true,
            }],
        );
        let modal_view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            overlay: Some(&overlay),
            ..view
        };
        let (buffer, cursor) = draw_ui(&mut ui, &modal_view, 140, 40);
        assert!(cursor.is_none(), "modal overlay hides the hardware cursor");
        let after = buffer.cell(cursor_pos).expect("cursor cell").style();
        assert_eq!(
            after, before,
            "editor must not paint a static cursor block behind the modal"
        );
    }

    #[test]
    fn renders_overlay_items_footer_and_toast() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::catppuccin_mocha(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let overlay = OverlayModel::new(
            "New AI CLI Tab",
            vec![
                OverlayItem {
                    id: 0,
                    icon: "󰚩".to_owned(),
                    label: "Claude".to_owned(),
                    hint: "installed".to_owned(),
                    enabled: true,
                },
                OverlayItem {
                    id: 1,
                    icon: "".to_owned(),
                    label: "Codex".to_owned(),
                    hint: "not found".to_owned(),
                    enabled: false,
                },
                OverlayItem {
                    id: 2,
                    icon: "".to_owned(),
                    label: "Shell".to_owned(),
                    hint: "cmd.exe".to_owned(),
                    enabled: true,
                },
            ],
        );
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &[],
            active_tab: None,
            terminals: &manager,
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
            overlay: Some(&overlay),
            toast: Some(ToastView {
                level: ToastLevel::Warn,
                message: "config.toml was reloaded",
            }),
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("New AI CLI Tab"));
        assert!(text.contains("Claude"));
        assert!(text.contains("not found"));
        assert!(text.contains("Select"));
        assert!(text.contains("config.toml was reloaded"));
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        assert!(matches!(
            ui.hits.hit(layout.area.x, layout.area.y),
            Some(HitTarget::OverlayBackdrop)
        ));
        let item_hit = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::OverlayItem { index: 0 })
            .expect("overlay item hit region");
        assert_eq!(
            ui.hits.hit(item_hit.rect.x + 2, item_hit.rect.y),
            Some(&HitTarget::OverlayItem { index: 0 })
        );
    }

    #[test]
    fn terminal_cells_render_truecolor_inverse_and_cursor_block() {
        let theme = Theme::tokyo_night();
        let mut snapshot = TerminalSnapshot::empty(8, 2);
        snapshot.cells[0] = SnapCell {
            ch: 'A',
            zero_width: None,
            fg: RgbColor::new(1, 2, 3),
            bg: RgbColor::new(4, 5, 6),
            flags: SnapFlags::BOLD,
        };
        snapshot.cells[1] = SnapCell {
            ch: 'B',
            zero_width: None,
            fg: RgbColor::new(10, 20, 30),
            bg: RgbColor::new(40, 50, 60),
            flags: SnapFlags::INVERSE,
        };
        snapshot.cells[2] = SnapCell {
            ch: '中',
            zero_width: None,
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::WIDE_CHAR,
        };
        snapshot.cells[3] = SnapCell {
            ch: ' ',
            zero_width: None,
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::WIDE_CHAR_SPACER,
        };
        snapshot.cursor = SnapCursor {
            row: 1,
            col: 0,
            shape: CursorShape::Block,
            visible: true,
        };
        let area = Rect::new(0, 0, 40, 3);
        let mut buffer = Buffer::empty(area);
        let mut cursor = None;
        render_terminal_snapshot(
            &mut buffer,
            Rect::new(0, 0, 40, 2),
            &theme,
            &snapshot,
            false,
            false,
            None,
            &mut cursor,
        );
        assert_eq!(buffer[(0, 0)].symbol(), "A");
        assert_eq!(buffer[(0, 0)].fg, Color::Rgb(1, 2, 3));
        assert_eq!(buffer[(1, 0)].symbol(), "B");
        assert_eq!(buffer[(1, 0)].fg, Color::Rgb(40, 50, 60));
        assert_eq!(buffer[(1, 0)].bg, Color::Rgb(10, 20, 30));
        assert_eq!(buffer[(2, 0)].symbol(), "中");
        assert_eq!(buffer[(0, 1)].bg, rgb_color(theme.terminal.cursor));
        assert!(cursor.is_none());

        let mut focused_cursor = None;
        render_terminal_snapshot(
            &mut buffer,
            Rect::new(0, 0, 40, 2),
            &theme,
            &snapshot,
            true,
            false,
            None,
            &mut focused_cursor,
        );
        assert_eq!(focused_cursor, Some((0, 1)));

        let mut scrolled = snapshot.clone();
        scrolled.display_offset = 12;
        let mut scroll_cursor = None;
        render_terminal_snapshot(
            &mut buffer,
            Rect::new(0, 0, 40, 2),
            &theme,
            &scrolled,
            true,
            false,
            Some(((0, 0), (0, 1))),
            &mut scroll_cursor,
        );
        assert!(buffer_text(&buffer).contains("↑ 12 lines"));
        assert_eq!(buffer[(0, 0)].bg, theme.bg_selection);

        let mut exited = snapshot.clone();
        exited.exit = Some(ExitInfo { code: Some(7) });
        let mut no_cursor = None;
        render_terminal_snapshot(
            &mut buffer,
            Rect::new(0, 0, 40, 2),
            &theme,
            &exited,
            true,
            false,
            None,
            &mut no_cursor,
        );
        assert!(no_cursor.is_none());
        assert!(buffer_text(&buffer).contains("Process exited (code 7)"));
    }

    #[test]
    fn overlay_selection_skips_disabled_items() {
        let mut overlay = OverlayModel::new(
            "Pick",
            vec![
                OverlayItem {
                    id: 0,
                    icon: String::new(),
                    label: "Disabled".to_owned(),
                    hint: String::new(),
                    enabled: false,
                },
                OverlayItem {
                    id: 1,
                    icon: String::new(),
                    label: "Enabled".to_owned(),
                    hint: String::new(),
                    enabled: true,
                },
                OverlayItem {
                    id: 2,
                    icon: String::new(),
                    label: "Disabled 2".to_owned(),
                    hint: String::new(),
                    enabled: false,
                },
            ],
        );
        assert_eq!(overlay.selected_index(), Some(1));
        overlay.move_selection(1);
        assert_eq!(overlay.selected_index(), Some(1));
        overlay.move_selection(-1);
        assert_eq!(overlay.selected_index(), Some(1));
        assert_eq!(overlay.selected_item().unwrap().label, "Enabled");
    }

    #[test]
    fn text_truncation_is_width_aware() {
        assert_eq!(truncate_display("abcdef", 4), "abc…");
        assert_eq!(truncate_display("中文测试", 5), "中文…");
        assert_eq!(truncate_display("abc", 5), "abc");
    }

    #[test]
    fn status_bar_shows_ai_focus_pill_and_activity_has_theme_button() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::AiDock,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &[],
            active_tab: None,
            terminals: &manager,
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
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("AI FOCUS"));
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        assert_eq!(
            ui.hits
                .hit(layout.activity.x + 1, layout.activity.bottom() - 1),
            Some(&HitTarget::ActivityTheme)
        );
        assert_eq!(
            ui.hits
                .hit(layout.dock_tabs.right() - 1, layout.dock_tabs.y),
            Some(&HitTarget::DockNewButton)
        );
        assert_eq!(
            ui.hits
                .hit(layout.dock_tabs.right() - 5, layout.dock_tabs.y),
            Some(&HitTarget::DockMaximizeButton)
        );
        assert_eq!(
            ui.hits
                .hit(layout.dock_tabs.right() - 8, layout.dock_tabs.y),
            Some(&HitTarget::DockCollapseButton)
        );
    }

    #[test]
    fn overflowing_tabs_keep_close_buttons_and_vs16_does_not_overwrite_neighbor() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let mut docs = Vec::new();
        for idx in 0..8 {
            let path = temp.path().join(format!("long_file_name_{idx}.rs"));
            fs::write(&path, "fn f() {}\n").unwrap();
            docs.push(Document::open(path).unwrap());
        }
        let tabs: Vec<EditorTabView<'_>> = docs
            .iter()
            .map(|doc| EditorTabView {
                document: doc,
                scroll_top: 0,
                scroll_left: 0,
            })
            .collect();
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(3),
            terminals: &manager,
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
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 90, 30);
        let layout = Layout::compute(Rect::new(0, 0, 90, 30), &ui.layout_state);
        assert_eq!(
            ui.hits.hit(layout.editor_tabs.x, layout.editor_tabs.y),
            Some(&HitTarget::EditorTabPrev)
        );
        assert_eq!(
            ui.hits
                .hit(layout.editor_tabs.right() - 1, layout.editor_tabs.y),
            Some(&HitTarget::EditorTabNext)
        );
        assert_eq!(
            buffer[(layout.editor_tabs.x, layout.editor_tabs.y)].symbol(),
            "◀"
        );
        assert_eq!(
            buffer[(layout.editor_tabs.right() - 1, layout.editor_tabs.y)].symbol(),
            "▶"
        );

        // Single-cell VS16 character (e.g. ⚠ + \u{fe0f}) must not overwrite col+1.
        let theme = Theme::tokyo_night();
        let mut snap = TerminalSnapshot::empty(6, 1);
        snap.cells[0] = SnapCell {
            ch: '⚠',
            zero_width: Some(vec!['\u{fe0f}'].into_boxed_slice()),
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::empty(),
        };
        snap.cells[1] = SnapCell {
            ch: 'X',
            zero_width: None,
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::empty(),
        };
        let mut term_buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        let mut cursor = None;
        render_terminal_snapshot(
            &mut term_buf,
            Rect::new(0, 0, 6, 1),
            &theme,
            &snap,
            true,
            false,
            None,
            &mut cursor,
        );
        assert_eq!(term_buf[(1, 0)].symbol(), "X");
    }

    fn review_tab_document(path: PathBuf) -> Document {
        let mut document = Document::open(path).unwrap();
        document
            .replace_normalized_clean("fn main() {\n    new();\n}\n", kurode_core::LineEnding::Lf);
        document
    }

    fn sample_hunk() -> Hunk {
        Hunk {
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            old_lines: vec!["    old();".to_owned()],
            new_lines: vec!["    new();".to_owned()],
        }
    }

    fn sample_file_review(path: PathBuf, hunks: Vec<Hunk>) -> FileReview {
        FileReview {
            path,
            disk_text: "fn main() {\n    new();\n}\n".to_owned(),
            line_ending: kurode_core::LineEnding::Lf,
            hunks,
        }
    }

    #[test]
    fn interactive_inline_hunks_render_delete_add_and_action_bar() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        let document = review_tab_document(path);
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![sample_hunk()];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Interactive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("[Accept]"), "action bar buttons");
        assert!(text.contains("[Reject]"));
        assert!(text.contains("[Diff]"));
        assert!(text.contains("[All OK]"));
        assert!(text.contains("[All No]"));
        assert!(text.contains("old();"));
        assert!(text.contains("new();"));
        assert!(
            text.contains("Review: Interactive · 1 hunk"),
            "status bar shows mode and hunk count: {text}"
        );
        assert!(cursor.is_some());

        let theme = Theme::tokyo_night();
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let content = layout.editor_content;
        let deleted_cell = buffer.cell((content.x + 2, content.y + 2));
        let added_cell = buffer.cell((content.x + 2, content.y + 3));
        assert_eq!(deleted_cell.unwrap().bg, theme.diff_removed_bg);
        assert_eq!(added_cell.unwrap().bg, theme.diff_added_bg);
        let old_cell = (content.x..content.right())
            .find_map(|x| {
                let cell = buffer.cell((x, content.y + 2))?;
                (cell.symbol() == "o").then_some((x, content.y + 2))
            })
            .or_else(|| {
                (content.x..content.right()).find_map(|x| {
                    let cell = buffer.cell((x, content.y + 2))?;
                    cell.symbol().starts_with('o').then_some((x, content.y + 2))
                })
            });
        assert!(old_cell.is_some(), "deleted virtual row is visible");
        for target in [
            HitTarget::ReviewAccept,
            HitTarget::ReviewReject,
            HitTarget::ReviewOpenDiff,
            HitTarget::ReviewAcceptAll,
            HitTarget::ReviewRejectAll,
        ] {
            let region = ui
                .hits
                .regions()
                .iter()
                .find(|region| region.target == target)
                .unwrap_or_else(|| panic!("missing hit region for {target:?}"));
            assert_eq!(ui.hits.hit(region.rect.x + 1, region.rect.y), Some(&target));
        }
    }

    #[test]
    fn passive_gutter_markers_and_conflict_banner_render() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        let document = review_tab_document(path.clone());
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![sample_hunk()];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Passive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let content = layout.editor_content;
        assert_eq!(
            buffer[(content.x, content.y + 1)].symbol(),
            "▎",
            "passive mode renders gutter marker on changed line"
        );
        assert_eq!(
            buffer[(content.x, content.y + 1)].fg,
            Theme::tokyo_night().accent_blue
        );
        let text = buffer_text(&buffer);
        assert!(text.contains("Review: Passive · 1 hunk"));
        assert!(!text.contains("[Accept]"));

        // Dirty conflict banner.
        let conflict = ConflictView {
            file_name: "main.rs",
            incoming_hunks: 2,
        };
        let conflict_review = ReviewView {
            mode: ReviewMode::Passive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: Some(conflict),
            diff: None,
        };
        let conflict_view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(conflict_review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &conflict_view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("main.rs changed on disk · 2 hunks"));
        assert!(text.contains("[Reload]"));
        assert!(text.contains("[Diff]"));
        assert!(text.contains("[Keep Mine]"));
        for target in [
            HitTarget::ConflictReload,
            HitTarget::ConflictDiff,
            HitTarget::ConflictKeepMine,
        ] {
            let region = ui
                .hits
                .regions()
                .iter()
                .find(|region| region.target == target)
                .unwrap_or_else(|| panic!("missing hit region for {target:?}"));
            assert_eq!(ui.hits.hit(region.rect.x + 1, region.rect.y), Some(&target));
        }
        // The conflict banner occupies the first editor content row, shifting
        // the document down; the gutter marker for line 1 is not drawn while
        // a conflict is active.
        assert_ne!(buffer[(content.x, content.y + 2)].symbol(), "▎");
    }

    #[test]
    fn diff_view_renders_unified_and_side_by_side_with_button_hits() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        let document = review_tab_document(path.clone());
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![sample_hunk()];
        let review_file = sample_file_review(path, hunks.clone());
        let git_status = GitStatus::new(BTreeMap::new());
        let pending = Vec::new();
        for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
            let review = ReviewView {
                mode: ReviewMode::Passive,
                hunks: &hunks,
                selected_hunk: 0,
                git_status: &git_status,
                pending_files: &pending,
                conflict: None,
                diff: Some(DiffPaneView {
                    file_name: "main.rs",
                    relative_path: "src/main.rs",
                    file_review: &review_file,
                    selected_hunk: 0,
                    layout,
                    scroll: 0,
                    kind: DiffPaneKind::Review,
                }),
            };
            let view = View {
                top_bar: TopBarView::default(),
                bottom_panel_tab: BottomPanelTab::default(),
                output: OutputView::default(),
                panel_terminal: None,
                panel_terminal_focused: false,
                sidebar_view: SidebarView::Explorer,
                scm: None,
                focus: Focus::Editor,
                config: &config,
                workspace_name: &tree.root_name(),
                tree: &tree,
                explorer_scroll: 0,
                tabs: &tabs,
                active_tab: Some(0),
                terminals: &manager,
                active_terminal: None,
                terminal_selection: None,
                terminal_states: &[],
                review: Some(review),
                primary_syntax: None,
                secondary_editor: None,
                active_group: 0,
                find_bar: None,
                palette: None,
                global_search: None,
                overlay: None,
                toast: None,
                code_intel: None,
            };
            let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
            let text = buffer_text(&buffer);
            assert!(text.contains("Diff: src/main.rs · 1/1"));
            assert!(text.contains("@@ -2,1 +2,1 @@"));
            assert!(text.contains("old();"));
            assert!(text.contains("new();"));
            assert!(text.contains("[Close]"));
            match layout {
                DiffLayout::Unified => {
                    assert!(text.contains("• Unified"));
                    assert!(text.contains("-    2 │     old();"));
                    assert!(text.contains("+    2 │     new();"));
                }
                DiffLayout::SideBySide => {
                    assert!(text.contains("• Split"));
                    assert!(text.contains("-    2     old();"));
                    assert!(text.contains("+    2     new();"));
                }
            }
            for target in [
                HitTarget::DiffLayoutUnified,
                HitTarget::DiffLayoutSideBySide,
                HitTarget::ReviewPrev,
                HitTarget::ReviewNext,
                HitTarget::ReviewAccept,
                HitTarget::ReviewReject,
                HitTarget::ReviewAcceptAll,
                HitTarget::ReviewRejectAll,
                HitTarget::DiffClose,
            ] {
                let region = ui
                    .hits
                    .regions()
                    .iter()
                    .find(|region| region.target == target)
                    .unwrap_or_else(|| panic!("missing hit region for {target:?}"));
                assert_eq!(ui.hits.hit(region.rect.x + 1, region.rect.y), Some(&target));
            }
        }

        // Empty diff view shows the clean-state placeholder.
        let clean_file = sample_file_review(temp.path().join("src/main.rs"), Vec::new());
        let empty_hunks: Vec<Hunk> = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Passive,
            hunks: &empty_hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: Some(DiffPaneView {
                file_name: "main.rs",
                relative_path: "src/main.rs",
                file_review: &clean_file,
                selected_hunk: 0,
                layout: DiffLayout::Unified,
                scroll: 0,
                kind: DiffPaneKind::Review,
            }),
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("No pending hunks — baseline matches disk"));
    }

    #[test]
    fn sidebar_marks_git_changes_and_pending_review_files() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let readme = temp.path().join("README.md");
        let main = temp.path().join("src/main.rs");
        let git_status = GitStatus::new(BTreeMap::from([(readme.clone(), GitChange::Modified)]));
        let pending = vec![std::fs::canonicalize(&main).unwrap()];
        let hunks: Vec<Hunk> = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Passive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Explorer,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &[],
            active_tab: None,
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("README.md"));
        assert!(text.contains("src"));
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let sidebar = layout.sidebar.unwrap();
        let row_text = |row: u16| -> String {
            (sidebar.x..sidebar.right())
                .map(|x| buffer.cell((x, row)).unwrap().symbol())
                .collect::<Vec<_>>()
                .join("")
        };
        let entries = layout.sidebar_entries;
        let rows: Vec<String> = (entries.y..entries.bottom()).map(row_text).collect();
        let readme_row = rows
            .iter()
            .position(|row| row.contains("README.md"))
            .unwrap();
        let src_row = rows
            .iter()
            .position(|row| row.trim_start().starts_with('▸') || row.contains("src"))
            .unwrap();
        // Git status marker for the file.
        let readme_marker = buffer[(
            sidebar.right().saturating_sub(2),
            entries.y + readme_row as u16,
        )]
            .symbol();
        assert_eq!(readme_marker, "M");
        // Pending review file bubbles up to its parent directory as a dot.
        let src_marker = buffer[(
            sidebar.right().saturating_sub(2),
            entries.y + src_row as u16,
        )]
            .symbol();
        assert_eq!(src_marker, "●");
    }

    #[test]
    fn diff_view_scrolls_tall_hunks_and_inline_renders_selection_highlight() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        let mut document = Document::open(path.clone()).unwrap();
        document.replace_normalized_clean(
            "fn main() {\n    selected_token();\n}\n",
            kurode_core::LineEnding::Lf,
        );
        document
            .buffer_mut()
            .set_cursor(kurode_core::Position::new(1, 4), false);
        document
            .buffer_mut()
            .set_cursor(kurode_core::Position::new(1, 12), true);

        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![sample_hunk()];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Interactive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let content = layout.editor_content;
        let theme = Theme::tokyo_night();
        let selected_row = content.y + 3;
        let has_selection_bg = (content.x..content.right()).any(|x| {
            buffer
                .cell((x, selected_row))
                .is_some_and(|cell| cell.bg == theme.bg_selection)
        });
        assert!(
            has_selection_bg,
            "inline review document should highlight active selection"
        );

        let tall_new: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
        let tall_hunk = Hunk {
            old_start: 0,
            old_len: 1,
            new_start: 0,
            new_len: tall_new.len(),
            old_lines: vec!["line 0".to_owned()],
            new_lines: tall_new,
        };
        let tall_review = sample_file_review(path, vec![tall_hunk]);
        let scrolled_review = ReviewView {
            mode: ReviewMode::Passive,
            hunks: &tall_review.hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: Some(DiffPaneView {
                file_name: "main.rs",
                relative_path: "src/main.rs",
                file_review: &tall_review,
                selected_hunk: 0,
                layout: DiffLayout::Unified,
                scroll: 36,
                kind: DiffPaneKind::Review,
            }),
        };
        let scrolled_view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(scrolled_review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &scrolled_view, 140, 24);
        let text = buffer_text(&buffer);
        assert!(
            text.contains("line 53"),
            "scrolled diff view shows tail lines: {text}"
        );
        assert!(
            text.contains('┃'),
            "tall diff view renders scrollbar thumb: {text}"
        );
        assert!(!text.contains("line 1 "), "scrolled past top lines");
    }

    #[test]
    fn syntax_highlights_render_in_normal_and_inline_editors() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        fs::write(
            &path,
            "fn main() {
    let x = 42;
}
",
        )
        .unwrap();
        let document = Document::open(&path).unwrap();
        let text = document.text();
        let syntax_state = SyntaxState::from_text(SyntaxLanguage::Rust, &text);
        let highlights = syntax_state.highlight_text(&text, 0..document.line_count());
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let find_matches = [
            kurode_core::FindMatch {
                start: kurode_core::Position::new(0, 0),
                end: kurode_core::Position::new(0, 2),
            },
            kurode_core::FindMatch {
                start: kurode_core::Position::new(1, 4),
                end: kurode_core::Position::new(1, 7),
            },
        ];
        let find_bar = FindBarView {
            query: "fn",
            replacement: "",
            replace_mode: false,
            query_focused: true,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches: &find_matches,
            current: Some(0),
            error: None,
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: None,
            primary_syntax: Some(&highlights),
            secondary_editor: None,
            active_group: 0,
            find_bar: Some(find_bar),
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let theme = Theme::tokyo_night();
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text_out = buffer_text(&buffer);
        assert!(text_out.contains("1/2"), "find count: {text_out}");
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let content = layout.editor_content;
        let body_y = content.y + 1;
        let content_x = content.x + 4;
        assert_eq!(buffer[(content_x, body_y)].symbol(), "f");
        assert_eq!(buffer[(content_x, body_y)].bg, theme.accent_amber);
        assert_eq!(buffer[(content_x, body_y)].fg, theme.bg_editor);
        assert_eq!(buffer[(content_x + 4, body_y + 1)].symbol(), "l");
        assert_eq!(buffer[(content_x + 4, body_y + 1)].bg, theme.bg_selection);
        let number_cell = (content_x..content.right())
            .find_map(|x| {
                let cell = buffer.cell((x, body_y + 1))?;
                (cell.symbol() == "4").then_some(cell.clone())
            })
            .expect("number literal 42 should be rendered");
        assert_eq!(number_cell.fg, theme.syn_number);
        assert_eq!(number_cell.bg, theme.bg_editor);

        let hunks = vec![Hunk {
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            old_lines: vec!["    let x = 1;".to_owned()],
            new_lines: vec!["    let x = 42;".to_owned()],
        }];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending: Vec<PathBuf> = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Interactive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let inline_view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: Some(&highlights),
            secondary_editor: None,
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &inline_view, 140, 40);
        let text_out = buffer_text(&buffer);
        assert!(text_out.contains("[Accept]"));
        assert!(text_out.contains("x = 1"));
        assert!(text_out.contains("x = 42"));
        let mut found_number = false;
        let mut found_deleted = false;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = buffer.cell((x, y)).unwrap();
                if cell.symbol() == "4"
                    && cell.bg == theme.diff_added_bg
                    && cell.fg == theme.syn_number
                {
                    found_number = true;
                }
                if cell.symbol() == "1" && cell.bg == theme.diff_removed_bg {
                    found_deleted = true;
                }
            }
        }
        assert!(
            found_number,
            "added line keeps syntax number color over diff bg"
        );
        assert!(
            found_deleted,
            "deleted virtual line uses removed background"
        );
    }

    #[test]
    fn find_bar_widget_renders_controls_counts_and_hit_regions() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        fs::write(
            &path,
            "foo bar
baz foo
FOO end
",
        )
        .unwrap();
        let document = Document::open(&path).unwrap();
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let matches = [
            kurode_core::FindMatch {
                start: kurode_core::Position::new(0, 0),
                end: kurode_core::Position::new(0, 3),
            },
            kurode_core::FindMatch {
                start: kurode_core::Position::new(1, 0),
                end: kurode_core::Position::new(1, 3),
            },
            kurode_core::FindMatch {
                start: kurode_core::Position::new(2, 0),
                end: kurode_core::Position::new(2, 3),
            },
        ];
        let find = FindBarView {
            query: "foo",
            replacement: "bar",
            replace_mode: true,
            query_focused: true,
            replace_focused: false,
            case_sensitive: true,
            regex: true,
            matches: &matches,
            current: Some(0),
            error: None,
        };
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &tree.root_name(),
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: None,
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: Some(find),
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("1/3"), "count: {text}");
        assert!(text.contains("•Aa"));
        assert!(text.contains("•.*"));
        assert!(text.contains("Repl"));
        assert!(text.contains("[Replace]"));
        assert!(text.contains("[Replace All]"));
        assert!(text.contains("[Prev]"));
        assert!(text.contains("[Next]"));
        assert!(text.contains("[Close]"));
        for target in [
            HitTarget::FindToggleCase,
            HitTarget::FindToggleRegex,
            HitTarget::FindPrev,
            HitTarget::FindNext,
            HitTarget::FindClose,
            HitTarget::FindReplace,
            HitTarget::FindReplaceAll,
            HitTarget::FindFieldQuery,
            HitTarget::FindFieldReplace,
        ] {
            let region = ui
                .hits
                .regions()
                .iter()
                .find(|region| region.target == target)
                .unwrap_or_else(|| panic!("missing find hit region {target:?}"));
            assert_eq!(ui.hits.hit(region.rect.x + 1, region.rect.y), Some(&target));
        }
    }

    fn base_m3_view<'a>(
        config: &'a Config,
        tree: &'a FileTree,
        manager: &'a TerminalManager,
        ui_name: &'a str,
    ) -> View<'a> {
        View {
            focus: Focus::Editor,
            config,
            workspace_name: ui_name,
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
            overlay: None,
            toast: None,
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            code_intel: None,
        }
    }

    #[test]
    fn palette_and_global_search_widgets_render_items_and_hits() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let theme = Theme::tokyo_night();

        let item_indices = [4usize, 5];
        let items = [PaletteItemView {
            label: "src/main.rs",
            hint: "L2",
            icon: "",
            match_indices: &item_indices,
        }];
        let palette = PaletteView {
            title: "Quick Open",
            query: "ma",
            items: &items,
            selected: 0,
            footer: "↑↓ Select  Enter Open  Esc Cancel",
            status: Some("2 files"),
        };
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let workspace_name = tree.root_name();
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.palette = Some(palette);
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("Quick Open"));
        assert!(text.contains("> ma▏"));
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("L2"));
        assert!(text.contains("2 files"));
        let region = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::PaletteItem { index: 0 })
            .unwrap();
        assert_eq!(
            ui.hits.hit(region.rect.x + 2, region.rect.y),
            Some(&HitTarget::PaletteItem { index: 0 })
        );
        let mut highlighted = false;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = buffer.cell((x, y)).unwrap();
                if cell.symbol() == "m" && cell.fg == theme.accent_amber {
                    highlighted = true;
                }
            }
        }
        assert!(highlighted, "fuzzy matched character is highlighted");

        let spans = [(14usize, 20usize)];
        let hits = [SearchHitView {
            line: 1,
            column: 14,
            text: "    println!(\"needle token\");",
            spans: &spans,
        }];
        let files = [SearchFileView {
            relative_path: "src/main.rs",
            matches: &hits,
        }];
        let search = GlobalSearchView {
            query: "needle",
            regex: false,
            case_sensitive: false,
            status: "1 match in 1 file",
            files: &files,
            selected_match: 0,
            loading: false,
        };
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.global_search = Some(search);
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("Global Search"));
        assert!(text.contains("> needle▏"));
        assert!(text.contains("src/main.rs (1)"));
        assert!(text.contains("1 match in 1 file"));
        assert!(text.contains("needle token"));
        assert!(text.contains("[Aa]"));
        assert!(text.contains("[.*]"));
        for target in [
            HitTarget::SearchToggleCase,
            HitTarget::SearchToggleRegex,
            HitTarget::SearchResult { index: 0 },
        ] {
            let region = ui
                .hits
                .regions()
                .iter()
                .find(|region| region.target == target)
                .unwrap_or_else(|| panic!("missing search hit region {target:?}"));
            assert_eq!(ui.hits.hit(region.rect.x + 1, region.rect.y), Some(&target));
        }
        let mut matched_cell = false;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = buffer.cell((x, y)).unwrap();
                if cell.bg == theme.accent_amber && cell.fg == theme.bg_editor {
                    matched_cell = true;
                }
            }
        }
        assert!(matched_cell, "search match characters use strong highlight");
    }

    #[test]
    fn secondary_editor_group_renders_tabs_content_cursor_and_status() {
        use crate::layout::SplitAxis;
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        ui.layout_state.split_editor(SplitAxis::Vertical);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let a_path = temp.path().join("a.rs");
        let b_path = temp.path().join("b.txt");
        fs::write(
            &a_path, "AAAA
",
        )
        .unwrap();
        fs::write(
            &b_path, "BBBB
",
        )
        .unwrap();
        let a_doc = Document::open(&a_path).unwrap();
        let b_doc = Document::open(&b_path).unwrap();
        let tabs = [EditorTabView {
            document: &a_doc,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let secondary_tabs = [EditorTabView {
            document: &b_doc,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let secondary = SecondaryEditorView {
            tabs: &secondary_tabs,
            active_tab: Some(0),
            syntax: None,
        };
        let workspace_name = tree.root_name();
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &workspace_name,
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: None,
            primary_syntax: None,
            secondary_editor: Some(secondary),
            active_group: 1,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, cursor) = draw_ui(&mut ui, &view, 160, 48);
        let text = buffer_text(&buffer);
        assert!(text.contains("AAAA"));
        assert!(text.contains("BBBB"));
        assert!(text.contains("Pane 2/2"), "{text}");
        let layout = Layout::compute(Rect::new(0, 0, 160, 48), &ui.layout_state);
        let secondary_rect = layout.secondary_editor.unwrap();
        assert!(secondary_rect.x > layout.editor.x);
        assert_eq!(
            ui.hits.hit(
                layout.secondary_editor_tabs.x + 1,
                layout.secondary_editor_tabs.y
            ),
            Some(&HitTarget::SecondaryEditorTab { index: 0 })
        );
        assert_eq!(
            ui.hits.hit(
                layout.secondary_editor_content.x + 2,
                layout.secondary_editor_content.y + 1
            ),
            Some(&HitTarget::SecondaryEditorContent)
        );
        let cursor = cursor.expect("focused secondary group places live cursor");
        assert!(cursor.0 >= layout.secondary_editor_content.x);
        assert!(cursor.1 >= layout.secondary_editor_content.y);
        let status = text.lines().last().unwrap();
        assert!(
            status.contains("b.txt"),
            "status shows active group file: {status}"
        );
        assert!(status.contains("Pane 2/2"));
    }

    #[test]
    fn find_bar_stacks_above_review_action_bar_without_overlap() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        fs::write(
            &path,
            "fn main() {
    new();
}
",
        )
        .unwrap();
        let document = Document::open(&path).unwrap();
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![Hunk {
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            old_lines: vec!["    old();".to_owned()],
            new_lines: vec!["    new();".to_owned()],
        }];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending: Vec<PathBuf> = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Interactive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let matches = [kurode_core::FindMatch {
            start: kurode_core::Position::new(0, 0),
            end: kurode_core::Position::new(0, 2),
        }];
        let find = FindBarView {
            query: "fn",
            replacement: "",
            replace_mode: false,
            query_focused: true,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches: &matches,
            current: Some(0),
            error: None,
        };
        let workspace_name = tree.root_name();
        let view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &workspace_name,
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: Some(review),
            primary_syntax: None,
            secondary_editor: None,
            active_group: 0,
            find_bar: Some(find),
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let content = layout.editor_content;
        let lines: Vec<String> = buffer_text(&buffer).lines().map(str::to_owned).collect();
        let find_row = &lines[content.y as usize];
        let review_row = &lines[(content.y + 1) as usize];
        let doc_row = &lines[(content.y + 2) as usize];
        assert!(find_row.contains("[Next]"), "find bar row: {find_row}");
        assert!(
            !find_row.contains("[Accept]"),
            "bars do not overlap: {find_row}"
        );
        assert!(
            review_row.contains("[Accept]"),
            "review bar row: {review_row}"
        );
        assert!(
            doc_row.contains("fn main"),
            "document starts below bars: {doc_row}"
        );
    }

    #[test]
    fn live_cursor_stays_in_active_split_group_and_hides_behind_find_or_palette() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        ui.layout_state.split_editor(SplitAxis::Vertical);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let a_path = temp.path().join("a.rs");
        let b_path = temp.path().join("b.txt");
        fs::write(&a_path, "AAAA\n").unwrap();
        fs::write(&b_path, "BBBB\n").unwrap();
        let a_doc = Document::open(&a_path).unwrap();
        let b_doc = Document::open(&b_path).unwrap();
        let tabs = [EditorTabView {
            document: &a_doc,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let secondary_tabs = [EditorTabView {
            document: &b_doc,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let secondary = SecondaryEditorView {
            tabs: &secondary_tabs,
            active_tab: Some(0),
            syntax: None,
        };
        let workspace_name = tree.root_name();
        let mut view = View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config: &config,
            workspace_name: &workspace_name,
            tree: &tree,
            explorer_scroll: 0,
            tabs: &tabs,
            active_tab: Some(0),
            terminals: &manager,
            active_terminal: None,
            terminal_selection: None,
            terminal_states: &[],
            review: None,
            primary_syntax: None,
            secondary_editor: Some(secondary),
            active_group: 0,
            find_bar: None,
            palette: None,
            global_search: None,
            overlay: None,
            toast: None,
            code_intel: None,
        };
        let (_buffer, cursor) = draw_ui(&mut ui, &view, 160, 48);
        let layout = Layout::compute(Rect::new(0, 0, 160, 48), &ui.layout_state);
        let cursor = cursor.expect("primary group places live cursor");
        assert!(
            cursor.0 >= layout.editor_content.x && cursor.0 < layout.editor_content.right(),
            "cursor {cursor:?} must remain inside group 0 editor_content {:?}",
            layout.editor_content
        );

        view.find_bar = Some(FindBarView {
            query: "AA",
            replacement: "",
            replace_mode: false,
            query_focused: true,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches: &[],
            current: None,
            error: None,
        });
        let (_buffer, cursor_with_find) = draw_ui(&mut ui, &view, 160, 48);
        assert!(
            cursor_with_find.is_none(),
            "find bar suppresses editor live cursor"
        );
        view.find_bar = None;
        view.palette = Some(PaletteView {
            title: "Command Palette",
            query: "",
            items: &[],
            selected: 0,
            footer: "",
            status: None,
        });
        let (_buffer, cursor_with_palette) = draw_ui(&mut ui, &view, 160, 48);
        assert!(
            cursor_with_palette.is_none(),
            "palette suppresses editor live cursor"
        );
    }

    #[test]
    fn diagnostic_line_priority_prefers_error_over_warning_and_info() {
        let diagnostics = [
            DiagnosticView {
                line: 3,
                severity: DiagnosticSeverity::Information,
                message: "info".to_owned(),
                source: None,
            },
            DiagnosticView {
                line: 3,
                severity: DiagnosticSeverity::Warning,
                message: "warn".to_owned(),
                source: None,
            },
            DiagnosticView {
                line: 3,
                severity: DiagnosticSeverity::Error,
                message: "err".to_owned(),
                source: None,
            },
        ];
        let by_line = best_diagnostics_by_line(&diagnostics);
        assert_eq!(by_line[&3].severity, DiagnosticSeverity::Error);
        assert_eq!(by_line[&3].message, "err");
    }

    #[test]
    fn diagnostics_render_gutter_summary_status_problems_and_hover_popup() {
        let temp = workspace_fixture();
        let file = temp.path().join("src/main.rs");
        fs::write(&file, "fn main() {\n    let value = 1;\n}\n").unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let workspace_name = tree.root_name();
        let document = Document::open(&file).unwrap();
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let diagnostics = [
            DiagnosticView {
                line: 0,
                severity: DiagnosticSeverity::Error,
                message: "cannot find value `x`".to_owned(),
                source: Some("rustc".to_owned()),
            },
            DiagnosticView {
                line: 1,
                severity: DiagnosticSeverity::Warning,
                message: "unused variable".to_owned(),
                source: None,
            },
        ];
        let counts = DiagnosticCounts {
            errors: 2,
            warnings: 1,
            infos: 0,
        };
        let lsp_status = LspStatusView {
            server: "rust-analyzer".to_owned(),
            state: LspStatusState::Ready,
        };
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &diagnostics,
            secondary_diagnostics: &[],
            diagnostic_counts: Some(counts),
            lsp_status: Some(lsp_status.clone()),
            hover: None,
            problems: None,
            problems_focused: false,
            completion: None,
            signature: None,
            rename: None,
            code_actions: None,
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 36);
        let text = buffer_text(&buffer);
        assert!(text.contains('✖'), "{text}");
        assert!(text.contains('⚠'), "{text}");
        assert!(text.contains("cannot find value `x`"), "{text}");
        assert!(text.contains("unused variable"), "{text}");
        assert!(text.contains("✖ 2"), "{text}");
        assert!(text.contains("⚠ 1"), "{text}");
        assert!(text.contains("LSP: rust-analyzer"), "{text}");
        assert!(cursor.is_some(), "normal editor keeps the live cursor");

        let problems_items = [
            ProblemView {
                relative_path: "src/main.rs",
                line: 0,
                severity: DiagnosticSeverity::Error,
                message: "cannot find value `x`",
                source: Some("rustc"),
            },
            ProblemView {
                relative_path: "src/main.rs",
                line: 1,
                severity: DiagnosticSeverity::Warning,
                message: "unused variable",
                source: None,
            },
        ];
        let problems = ProblemsView {
            items: &problems_items,
            selected: 0,
            focused: true,
        };
        let hover = HoverView {
            title: "Hover",
            text: "```rust\nlet value: i32\n```\n\nDocumentation summary",
            anchor: None,
        };
        ui.layout_state.set_bottom_panel_open(true);
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &diagnostics,
            secondary_diagnostics: &[],
            diagnostic_counts: Some(counts),
            lsp_status: Some(lsp_status),
            hover: Some(hover),
            problems: Some(problems),
            problems_focused: true,
            completion: None,
            signature: None,
            rename: None,
            code_actions: None,
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 36);
        let text = buffer_text(&buffer);
        assert!(text.contains("Problems"), "{text}");
        assert!(text.contains("src/main.rs:1"), "{text}");
        assert!(text.contains("src/main.rs:2"), "{text}");
        assert!(text.contains("unused variable"), "{text}");
        assert!(text.contains("Hover"), "{text}");
        assert!(text.contains("let value: i32"), "{text}");
        assert!(text.contains("Documentation summary"), "{text}");
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::ProblemItem { index: 0 }),
            "problems rows expose click hit regions"
        );
        assert!(
            cursor.is_none(),
            "hover / focused problems hide the editor live cursor"
        );
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::ProblemsPanel),
            "problems panel exposes panel focus hit region"
        );
        assert!(
            ui.hits.regions().iter().any(|region| {
                region.target
                    == HitTarget::BottomPanelTab {
                        tab: BottomPanelTab::Output,
                    }
            }),
            "bottom panel renders clickable tabs"
        );
        assert!(text.contains("Output"), "{text}");
        assert!(text.contains("Terminal"), "{text}");

        // Output and Terminal tabs render real panels instead of problems.
        view.bottom_panel_tab = BottomPanelTab::Output;
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 36);
        let output_text = buffer_text(&buffer);
        assert!(output_text.contains("No output yet"), "{output_text}");
        assert!(
            output_text.contains("Tool, LSP and review messages"),
            "{output_text}"
        );
        view.bottom_panel_tab = BottomPanelTab::Terminal;
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 36);
        let terminal_text = buffer_text(&buffer);
        assert!(
            terminal_text.contains("No terminal running — press Enter to start"),
            "{terminal_text}"
        );
    }

    #[test]
    fn hover_anchors_near_cursor_and_avoids_spurious_ellipsis() {
        let mut ui = Ui::new(Theme::tokyo_night(), &Config::default());
        let doc = Document::from_untitled_text("line0\nline1\nline2\nline3\nline4\n");
        let tab = EditorTabView {
            document: &doc,
            scroll_top: 0,
            scroll_left: 0,
        };
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let workspace_name = "demo".to_owned();
        let config = Config::default();
        let tabs = [tab];

        // Text fitting in exactly 2 lines should not gain a spurious ellipsis.
        let hover = HoverView {
            title: "Hover",
            text: "first line\nsecond line",
            anchor: Some((35, 10)),
        };
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: None,
            lsp_status: None,
            hover: Some(hover),
            problems: None,
            problems_focused: false,
            completion: None,
            signature: None,
            rename: None,
            code_actions: None,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 120, 30);
        let text = buffer_text(&buffer);
        assert!(text.contains("second line"), "{text}");
        assert!(!text.contains("second line…"), "{text}");

        // Popup border should appear below cursor row y = 10 (i.e. row 11), not pinned at row 1.
        let row11: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 11)].symbol())
            .collect();
        assert!(
            row11.contains("Hover"),
            "expected hover near row 11: {row11}"
        );
    }

    #[test]
    fn m5_completion_signature_rename_and_code_action_popups_render_with_hits_and_cursor_rules() {
        let temp = workspace_fixture();
        let file = temp.path().join("src/main.rs");
        fs::write(&file, "fn main() {\n    let value = 1;\n}\n").unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let workspace_name = tree.root_name();
        let document = Document::open(&file).unwrap();
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let theme = ui.theme.clone();
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.tabs = &tabs;
        view.active_tab = Some(0);

        // Completion popup: items, kind glyph/label, filter, hit regions, hidden cursor.
        let completion_items = [
            CompletionItemView {
                label: "println!",
                kind_glyph: "s",
                kind_label: "snippet",
                detail: Some("macro"),
            },
            CompletionItemView {
                label: "print",
                kind_glyph: "ƒ",
                kind_label: "fn",
                detail: None,
            },
        ];
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: None,
            lsp_status: None,
            hover: None,
            problems: None,
            problems_focused: false,
            completion: Some(CompletionView {
                items: &completion_items,
                selected: 1,
                filter: "pr",
            }),
            signature: None,
            rename: None,
            code_actions: None,
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 36);
        let text = buffer_text(&buffer);
        assert!(text.contains("Completion"), "{text}");
        assert!(text.contains("[pr]"), "{text}");
        assert!(text.contains("println!"), "{text}");
        assert!(text.contains("print"), "{text}");
        assert!(text.contains("snippet"), "{text}");
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::CompletionItem { index: 1 }),
            "completion rows expose hit regions"
        );
        assert!(cursor.is_none(), "completion popup hides the editor cursor");

        // Code action popup: quickfix/refactor labels, preferred star, hits, hidden cursor.
        let code_action_items = [
            CodeActionItemView {
                title: "Add import",
                kind_label: "quickfix",
                icon: "⚡",
                preferred: true,
            },
            CodeActionItemView {
                title: "Extract function",
                kind_label: "refactor.extract",
                icon: "✦",
                preferred: false,
            },
        ];
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: None,
            lsp_status: None,
            hover: None,
            problems: None,
            problems_focused: false,
            completion: None,
            signature: None,
            rename: None,
            code_actions: Some(CodeActionView {
                items: &code_action_items,
                selected: 0,
            }),
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 36);
        let text = buffer_text(&buffer);
        assert!(text.contains("Code Actions"), "{text}");
        assert!(text.contains("quickfix"), "{text}");
        assert!(text.contains("Add import"), "{text}");
        assert!(text.contains("Extract function"), "{text}");
        assert!(text.contains('★'), "{text}");
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::CodeActionItem { index: 0 }),
            "code action rows expose hit regions"
        );
        assert!(
            cursor.is_none(),
            "code action popup hides the editor cursor"
        );

        // Rename prompt: original/input, hint and hidden cursor.
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: None,
            lsp_status: None,
            hover: None,
            problems: None,
            problems_focused: false,
            completion: None,
            signature: None,
            rename: Some(RenamePromptView {
                original: "value",
                input: "renamed_value",
                select_all: true,
            }),
            code_actions: None,
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 36);
        let text = buffer_text(&buffer);
        assert!(text.contains("Rename Symbol"), "{text}");
        assert!(text.contains("value"), "{text}");
        assert!(text.contains("renamed_value"), "{text}");
        assert!(text.contains("[Enter] Rename"), "{text}");
        assert!(cursor.is_none(), "rename prompt hides the editor cursor");

        // Signature help: one/two-line strip, active parameter highlight, cursor stays.
        let signature_parameters = [
            SignatureParameterView {
                label: "text: &str",
            },
            SignatureParameterView { label: "x: i32" },
        ];
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: None,
            lsp_status: None,
            hover: None,
            problems: None,
            problems_focused: false,
            completion: None,
            signature: Some(SignatureView {
                signature: "fn draw(text: &str, x: i32)",
                documentation: Some("Draws text at the cursor"),
                parameters: &signature_parameters,
                active_parameter: Some(1),
            }),
            rename: None,
            code_actions: None,
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 140, 36);
        let text = buffer_text(&buffer);
        assert!(text.contains("fn draw(text: &str, x: i32)"), "{text}");
        assert!(text.contains("Draws text at the cursor"), "{text}");
        assert!(
            cursor.is_some(),
            "signature help keeps the editor hardware cursor visible"
        );
        let signature_row = (0..buffer.area.height)
            .find(|y| {
                (0..buffer.area.width)
                    .map(|x| {
                        buffer
                            .cell((x, *y))
                            .map(|cell| cell.symbol())
                            .unwrap_or(" ")
                    })
                    .collect::<String>()
                    .contains("fn draw(text: &str, x: i32)")
            })
            .expect("signature row rendered");
        let active_highlighted = (0..buffer.area.width).any(|x| {
            buffer
                .cell((x, signature_row))
                .is_some_and(|cell| cell.fg == theme.accent_amber)
        });
        assert!(
            active_highlighted,
            "active parameter should be highlighted with the accent color"
        );
    }
    #[test]
    fn styled_wide_graphemes_preserve_background_on_continuation_cells() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        let style = Style::default().fg(Color::White).bg(Color::Red);
        let end = draw_styled_text(&mut buffer, 0, 0, "中a文", 10, style);
        assert_eq!(end, 5);
        let first = buffer.cell((0, 0)).expect("first cell");
        assert_eq!(first.symbol(), "中");
        assert_eq!(first.bg, Color::Red);
        let spacer = buffer.cell((1, 0)).expect("spacer cell");
        assert_eq!(spacer.symbol(), " ");
        assert_eq!(spacer.bg, Color::Red);
        let second = buffer.cell((2, 0)).expect("second cell");
        assert_eq!(second.symbol(), "a");
        assert_eq!(second.bg, Color::Red);
        assert_eq!(buffer.cell((3, 0)).expect("third cell").symbol(), "文");
        assert_eq!(
            buffer.cell((4, 0)).expect("wide continuation").bg,
            Color::Red
        );
    }
    #[test]
    fn small_terminal_popup_layouts_do_not_overlap_borders() {
        let theme = Theme::tokyo_night();
        let items = [PaletteItemView {
            label: "Open File",
            hint: "Ctrl+P",
            icon: "",
            match_indices: &[],
        }];
        let palette = PaletteView {
            title: "Commands",
            query: "op",
            items: &items,
            selected: 0,
            footer: "[Enter] Run  [Esc] Close",
            status: None,
        };
        for (width, height) in [(40, 6), (40, 7), (40, 8), (40, 12)] {
            let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
            let mut hits = HitMap::default();
            crate::m3_render::render_palette(
                &mut buffer,
                Rect::new(0, 0, width, height),
                &theme,
                &palette,
                &mut hits,
            );
        }
        // Palette needs 8 rows (7-row popup + margin) to render cleanly.
        let mut hits = HitMap::default();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 8));
        crate::m3_render::render_palette(
            &mut buffer,
            Rect::new(0, 0, 40, 8),
            &theme,
            &palette,
            &mut hits,
        );
        let panel = hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::OverlayPanel)
            .map(|region| region.rect)
            .expect("palette panel at height 8");
        assert_eq!(panel.height, 7);

        let search = GlobalSearchView {
            query: "needle",
            regex: false,
            case_sensitive: false,
            status: "1 result",
            files: &[],
            selected_match: 0,
            loading: false,
        };
        for (width, height) in [(40, 6), (40, 7), (40, 8), (40, 9)] {
            let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
            let mut hits = HitMap::default();
            crate::m3_render::render_global_search(
                &mut buffer,
                Rect::new(0, 0, width, height),
                &theme,
                &search,
                &mut hits,
            );
        }
        // Global search needs 9 rows (8-row popup + margin); smaller terminals
        // skip the popup instead of overlapping divider/footer/border rows.
        let mut hits = HitMap::default();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 8));
        crate::m3_render::render_global_search(
            &mut buffer,
            Rect::new(0, 0, 40, 8),
            &theme,
            &search,
            &mut hits,
        );
        assert!(
            hits.regions()
                .iter()
                .all(|region| region.target == HitTarget::OverlayBackdrop)
        );
        let mut hits = HitMap::default();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 9));
        crate::m3_render::render_global_search(
            &mut buffer,
            Rect::new(0, 0, 40, 9),
            &theme,
            &search,
            &mut hits,
        );
        assert!(
            hits.regions()
                .iter()
                .any(|region| region.target == HitTarget::OverlayPanel)
        );
    }
    #[test]
    fn transparent_inverse_cells_use_readable_foreground() {
        let theme = Theme::transparent();
        let default_cell = SnapCell {
            ch: 'a',
            zero_width: None,
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::INVERSE,
        };
        let style = terminal_cell_style(&default_cell, &theme);
        assert_eq!(style.bg, Some(rgb_color(theme.terminal.foreground)));
        assert_ne!(style.fg, Some(Color::Reset));
        assert_ne!(style.fg, style.bg);
        assert_eq!(
            style.fg,
            Some(theme.contrast_text_color(rgb_color(theme.terminal.foreground)))
        );

        let colored = SnapCell {
            fg: RgbColor::new(10, 20, 30),
            bg: RgbColor::new(40, 50, 60),
            ..default_cell.clone()
        };
        let colored_style = terminal_cell_style(&colored, &theme);
        assert_eq!(colored_style.fg, Some(Color::Rgb(40, 50, 60)));
        assert_eq!(colored_style.bg, Some(Color::Rgb(10, 20, 30)));

        let opaque = Theme::obsidian();
        let opaque_cell = SnapCell {
            fg: RgbColor::new(10, 20, 30),
            bg: RgbColor::new(40, 50, 60),
            flags: SnapFlags::INVERSE,
            ..default_cell
        };
        let opaque_style = terminal_cell_style(&opaque_cell, &opaque);
        assert_eq!(opaque_style.fg, Some(Color::Rgb(40, 50, 60)));
        assert_eq!(opaque_style.bg, Some(Color::Rgb(10, 20, 30)));
    }

    #[test]
    fn light_theme_match_highlights_use_contrast_foreground() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let theme = Theme::catppuccin_latte();
        let mut ui = Ui::new(theme.clone(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let doc = Document::from_untitled_text("foo bar\nbaz foo\n");
        let tabs = [EditorTabView {
            document: &doc,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let matches = [
            kurode_core::FindMatch {
                start: kurode_core::Position::new(0, 0),
                end: kurode_core::Position::new(0, 3),
            },
            kurode_core::FindMatch {
                start: kurode_core::Position::new(1, 4),
                end: kurode_core::Position::new(1, 7),
            },
        ];
        let find = FindBarView {
            query: "foo",
            replacement: "",
            replace_mode: false,
            query_focused: true,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches: &matches,
            current: Some(0),
            error: None,
        };
        let workspace_name = "demo".to_owned();
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.find_bar = Some(find);
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let content = layout.editor_content;
        let body_y = content.y + 1;
        let content_x = content.x + 4;
        let current = &buffer[(content_x, body_y)];
        assert_eq!(current.symbol(), "f");
        assert_eq!(current.bg, theme.accent_amber);
        assert_eq!(current.fg, theme.contrast_text_color(theme.accent_amber));
        assert_ne!(current.fg, theme.bg_editor);
        let normal = &buffer[(content_x + 4, body_y + 1)];
        assert_eq!(normal.symbol(), "f");
        assert_eq!(normal.bg, theme.bg_selection);
        assert_eq!(normal.fg, theme.contrast_text_color(theme.bg_selection));
        assert_ne!(normal.fg, theme.bg_selection);
    }

    #[test]
    fn signature_highlights_active_parameter_occurrence_with_wide_chars() {
        let theme = Theme::tokyo_night();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 60, 2));
        let parameters = [
            SignatureParameterView { label: "draw: i32" },
            SignatureParameterView { label: "x: i32" },
        ];
        let signature = SignatureView {
            signature: "fn draw(draw: i32, x: i32)",
            documentation: None,
            parameters: &parameters,
            active_parameter: Some(0),
        };
        crate::m5_render::render_signature(
            &mut buffer,
            Rect::new(0, 0, 60, 2),
            &theme,
            &signature,
            None,
        );
        let row = 1u16;
        let highlighted: Vec<u16> = (0..60)
            .filter(|x| buffer[(*x, row)].fg == theme.accent_amber)
            .collect();
        // "fn draw(" is 8 columns; the strip starts at x=3, so the parameter
        // starts at column 11. The function name "draw" at columns 6..10 must
        // not be highlighted.
        assert_eq!(highlighted.first().copied(), Some(11));
        assert_eq!(highlighted.last().copied(), Some(19));
        assert!(highlighted.iter().all(|x| *x >= 11 && *x <= 19));

        let wide_parameters = [
            SignatureParameterView {
                label: "名前: &str",
            },
            SignatureParameterView { label: "x: i32" },
        ];
        let wide_signature = SignatureView {
            signature: "fn f(名前: &str, x: i32)",
            documentation: None,
            parameters: &wide_parameters,
            active_parameter: Some(1),
        };
        let mut wide_buffer = Buffer::empty(Rect::new(0, 0, 60, 2));
        crate::m5_render::render_signature(
            &mut wide_buffer,
            Rect::new(0, 0, 60, 2),
            &theme,
            &wide_signature,
            None,
        );
        let active_start = 3 + UnicodeWidthStr::width("fn f(名前: &str, ") as u16;
        let active_cells: Vec<u16> = (0..60)
            .filter(|x| wide_buffer[(*x, row)].fg == theme.accent_amber)
            .collect();
        assert_eq!(active_cells.first().copied(), Some(active_start));
        assert_eq!(
            active_cells.last().copied(),
            Some(active_start + UnicodeWidthStr::width("x: i32") as u16 - 1)
        );
        assert!(
            !active_cells.contains(&(3 + UnicodeWidthStr::width("fn f(") as u16)),
            "wide parameter label must not be highlighted when another parameter is active"
        );

        let empty_parameters = [SignatureParameterView { label: "" }];
        let fallback = SignatureView {
            signature: "fn f(x: i32)",
            documentation: None,
            parameters: &empty_parameters,
            active_parameter: Some(0),
        };
        let mut fallback_buffer = Buffer::empty(Rect::new(0, 0, 60, 2));
        crate::m5_render::render_signature(
            &mut fallback_buffer,
            Rect::new(0, 0, 60, 2),
            &theme,
            &fallback,
            None,
        );
        assert!(
            (0..60).all(|x| fallback_buffer[(x, row)].fg != theme.accent_amber),
            "empty parameter label falls back to unhighlighted signature"
        );
        assert!(buffer_text(&fallback_buffer).contains("fn f(x: i32)"));
    }

    #[test]
    fn overlay_footer_truncates_within_inner_width() {
        let theme = Theme::tokyo_night();
        let overlay = OverlayModel::new(
            "Pick",
            vec![OverlayItem {
                id: 0,
                icon: ">".to_owned(),
                label: "Shell".to_owned(),
                hint: String::new(),
                enabled: true,
            }],
        );
        let area = Rect::new(0, 0, 24, 10);
        let layout = Layout::compute(area, &LayoutState::from_config(&Config::default()));
        let mut buffer = Buffer::empty(area);
        let mut hits = HitMap::default();
        render_overlay(&mut buffer, &layout, &theme, &overlay, &mut hits);
        let popup = hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::OverlayPanel)
            .expect("overlay panel")
            .rect;
        let footer_y = popup.bottom().saturating_sub(2);
        assert_eq!(buffer[(popup.x, footer_y)].symbol(), "│");
        assert_eq!(buffer[(popup.right() - 1, footer_y)].symbol(), "│");
        let footer_row: String = (popup.x + 1..popup.right() - 1)
            .map(|x| buffer[(x, footer_y)].symbol())
            .collect();
        assert!(
            footer_row.contains('…') && footer_row.contains("Select"),
            "truncated footer stays inside borders: {footer_row}"
        );
    }

    #[test]
    fn hover_title_truncates_without_overwriting_border() {
        let theme = Theme::tokyo_night();
        let area = Rect::new(0, 0, 16, 6);
        let hover = HoverView {
            title: "A very long hover title",
            text: "body",
            anchor: None,
        };
        let mut buffer = Buffer::empty(area);
        crate::m4_render::render_hover(&mut buffer, area, &theme, &hover, None);
        let rect = Rect::new(1, 1, 14, 3);
        assert_eq!(buffer[(rect.x, rect.y)].symbol(), "╭");
        assert_eq!(buffer[(rect.right() - 1, rect.y)].symbol(), "╮");
        let title_row: String = (rect.x + 1..rect.right() - 1)
            .map(|x| buffer[(x, rect.y)].symbol())
            .collect();
        assert!(
            title_row.contains("A very") && title_row.contains('…'),
            "title stays inside the border: {title_row}"
        );
    }

    #[test]
    fn narrow_dock_tabs_keep_actions_reachable_without_overlap() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let theme = Theme::tokyo_night();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let workspace_name = "demo".to_owned();
        let view = base_m3_view(&config, &tree, &manager, &workspace_name);
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &LayoutState::from_config(&config));
        let actions = [
            HitTarget::DockCollapseButton,
            HitTarget::DockMaximizeButton,
            HitTarget::DockNewButton,
        ];
        for width in 1u16..=32 {
            let area = Rect::new(0, 0, width, 1);
            let mut buffer = Buffer::empty(area);
            let mut hits = HitMap::default();
            render_dock_tabs(&mut buffer, area, &layout, &theme, &view, &mut hits);
            let present: Vec<HitRegion> = hits
                .regions()
                .iter()
                .filter(|region| actions.contains(&region.target))
                .cloned()
                .collect();
            let has = |target: HitTarget| present.iter().any(|region| region.target == target);
            assert_eq!(
                has(HitTarget::DockMaximizeButton),
                width >= 20,
                "maximize button at width {width}"
            );
            assert_eq!(
                has(HitTarget::DockNewButton),
                width >= 14,
                "new button at width {width}"
            );
            assert_eq!(
                has(HitTarget::DockCollapseButton),
                width >= 6,
                "collapse button at width {width}"
            );
            for (index, region) in present.iter().enumerate() {
                assert!(region.rect.right() <= width, "width {width}: {region:?}");
                assert!(
                    region.rect.x < region.rect.right(),
                    "width {width}: empty action rect"
                );
                for other in present.iter().skip(index + 1) {
                    let overlaps =
                        region.rect.x < other.rect.right() && other.rect.x < region.rect.right();
                    assert!(
                        !overlaps,
                        "width {width}: overlapping actions {region:?} and {other:?}"
                    );
                }
                let center_x = region.rect.x + region.rect.width / 2;
                assert_eq!(
                    hits.hit(center_x, region.rect.y),
                    Some(&region.target),
                    "width {width}: hit matches drawn action"
                );
                let drawn = (region.rect.x..region.rect.right())
                    .any(|x| buffer[(x, region.rect.y)].symbol() != " ");
                assert!(drawn, "width {width}: action icon was drawn");
            }
        }
    }

    #[test]
    fn find_bar_adapts_to_narrow_widths_with_matching_hit_regions() {
        let theme = Theme::tokyo_night();
        let matches: &[kurode_core::FindMatch] = &[];
        let find = FindBarView {
            query: "needle",
            replacement: "repl",
            replace_mode: true,
            query_focused: true,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches,
            current: None,
            error: None,
        };
        let controls = [
            HitTarget::FindToggleCase,
            HitTarget::FindToggleRegex,
            HitTarget::FindPrev,
            HitTarget::FindNext,
            HitTarget::FindClose,
            HitTarget::FindReplace,
            HitTarget::FindReplaceAll,
        ];
        for width in [45u16, 36, 30, 24, 18, 12, 8] {
            let area = Rect::new(0, 0, width, 2);
            let mut buffer = Buffer::empty(area);
            let mut hits = HitMap::default();
            crate::m3_render::render_find_bar(&mut buffer, area, &theme, &find, &mut hits);
            let query = hits
                .regions()
                .iter()
                .find(|region| region.target == HitTarget::FindFieldQuery)
                .unwrap_or_else(|| panic!("missing query hit at width {width}"))
                .rect;
            let replace = hits
                .regions()
                .iter()
                .find(|region| region.target == HitTarget::FindFieldReplace)
                .unwrap_or_else(|| panic!("missing replace hit at width {width}"))
                .rect;
            assert!(query.width > 0, "query field width at {width}");
            assert!(replace.width > 0, "replace field width at {width}");
            assert_eq!(
                hits.hit(query.right() - 1, query.y),
                Some(&HitTarget::FindFieldQuery),
                "query hit must not be covered at width {width}"
            );
            assert_eq!(
                hits.hit(replace.right() - 1, replace.y),
                Some(&HitTarget::FindFieldReplace),
                "replace hit must not be covered at width {width}"
            );
            for region in hits.regions() {
                assert!(region.rect.right() <= width, "width {width}: {region:?}");
                if controls.contains(&region.target) {
                    let overlaps_query = region.rect.x < query.right()
                        && query.x < region.rect.right()
                        && region.rect.y == query.y;
                    let overlaps_replace = region.rect.x < replace.right()
                        && replace.x < region.rect.right()
                        && region.rect.y == replace.y;
                    assert!(
                        !overlaps_query && !overlaps_replace,
                        "width {width}: control {region:?} overlaps field"
                    );
                }
            }
            let query_row: String = (query.x..query.right())
                .map(|x| buffer[(x, query.y)].symbol())
                .collect();
            assert!(
                query_row.contains('n'),
                "query text visible at width {width}: {query_row}"
            );
        }
    }

    #[test]
    fn find_bar_does_not_hide_ai_dock_cursor() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let theme = Theme::tokyo_night();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let workspace_name = "demo".to_owned();
        let matches: &[kurode_core::FindMatch] = &[];
        let find = FindBarView {
            query: "foo",
            replacement: "",
            replace_mode: false,
            query_focused: true,
            replace_focused: false,
            case_sensitive: false,
            regex: false,
            matches,
            current: None,
            error: None,
        };
        let mut view = base_m3_view(&config, &tree, &manager, &workspace_name);
        view.find_bar = Some(find);
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &LayoutState::from_config(&config));
        let mut buffer = Buffer::empty(layout.area);

        view.focus = Focus::AiDock;
        let mut cursor = Some((5, 5));
        let mut hits = HitMap::default();
        render_frame(&mut buffer, &layout, &theme, &view, &mut hits, &mut cursor);
        assert_eq!(
            cursor,
            Some((5, 5)),
            "editor find bar must not hide the AI dock terminal cursor"
        );

        view.focus = Focus::Editor;
        let mut cursor = Some((5, 5));
        render_frame(&mut buffer, &layout, &theme, &view, &mut hits, &mut cursor);
        assert!(
            cursor.is_none(),
            "find bar still hides the editor cursor when the editor is focused"
        );

        let overlay = OverlayModel::new(
            "Pick",
            vec![OverlayItem {
                id: 0,
                icon: ">".to_owned(),
                label: "Shell".to_owned(),
                hint: String::new(),
                enabled: true,
            }],
        );
        view.focus = Focus::AiDock;
        view.overlay = Some(&overlay);
        let mut cursor = Some((5, 5));
        render_frame(&mut buffer, &layout, &theme, &view, &mut hits, &mut cursor);
        assert!(
            cursor.is_none(),
            "modal overlays keep priority over the AI dock cursor"
        );
    }

    #[test]
    fn transparent_theme_uses_terminal_default_backgrounds() {
        let theme = Theme::transparent();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 2));
        fill(
            &mut buffer,
            Rect::new(0, 0, 20, 2),
            Style::default().bg(theme.bg_editor),
        );
        assert_eq!(buffer.cell((0, 0)).unwrap().bg, Color::Reset);
        assert_eq!(terminal_bg_color(&theme), Color::Reset);

        let default_cell = SnapCell {
            ch: 'a',
            zero_width: None,
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::empty(),
        };
        assert_eq!(
            terminal_cell_style(&default_cell, &theme).bg,
            Some(Color::Reset)
        );
        let colored_cell = SnapCell {
            bg: RgbColor::new(1, 2, 3),
            ..default_cell.clone()
        };
        assert_eq!(
            terminal_cell_style(&colored_cell, &theme).bg,
            Some(Color::Rgb(1, 2, 3))
        );

        let opaque = Theme::obsidian();
        assert_eq!(terminal_bg_color(&opaque), Color::Rgb(0x0a, 0x0a, 0x0a));
        let opaque_cell = SnapCell {
            fg: opaque.terminal.foreground,
            bg: opaque.terminal.background,
            ..default_cell.clone()
        };
        assert_eq!(
            terminal_cell_style(&opaque_cell, &opaque).bg,
            Some(Color::Rgb(0x0a, 0x0a, 0x0a))
        );
    }

    #[test]
    fn top_bar_renders_menus_controls_dropdown_and_big_welcome_logo() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let mut view = base_m3_view(&config, &tree, &manager, "demo");
        view.top_bar = TopBarView {
            sidebar_visible: true,
            dock_visible: true,
            ..TopBarView::default()
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("Kurode"));
        for label in [
            "File",
            "Edit",
            "Selection",
            "View",
            "Go",
            "Terminal",
            "Help",
        ] {
            assert!(text.contains(label), "missing top menu {label}");
        }
        assert!(text.contains("AI"), "AI dock toggle visible");
        assert!(text.contains('█'), "welcome screen uses big block logo");
        assert!(text.contains("A zero-VRAM TUI IDE"));
        let layout = ui.last_layout.unwrap();
        assert_eq!(layout.top_bar.height, 1);
        assert!(ui.hits.regions().iter().any(|region| region.target
            == HitTarget::TopMenu {
                menu: TopMenu::File
            }));
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::TopToggleAiDock)
        );
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::TopSearch)
        );

        // Collapsed dock still exposes the AI toggle in the top bar.
        ui.layout_state.dock_visible = false;
        view.top_bar.dock_visible = false;
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("File"));
        assert!(
            text.contains("AI+"),
            "collapsed dock has a restore affordance"
        );
        let ai_region = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopToggleAiDock)
            .expect("AI toggle hit region")
            .rect;
        assert_eq!(ai_region.y, layout.top_bar.y);

        // Narrow widths keep the AI toggle reachable.
        for width in [24u16, 30, 60] {
            draw_ui(&mut ui, &view, width, 24);
            assert!(
                ui.hits
                    .regions()
                    .iter()
                    .any(|region| region.target == HitTarget::TopToggleAiDock),
                "AI toggle missing at width {width}"
            );
        }

        // Dropdown menu renders items and hit targets.
        let items = [TopMenuItemView {
            label: "Toggle Sidebar",
            hint: "Ctrl+B",
        }];
        view.top_bar.menu = Some(TopMenuView {
            menu: TopMenu::View,
            items: &items,
            selected: 0,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("Toggle Sidebar"));
        assert!(text.contains("Ctrl+B"));
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::TopMenuItem { index: 0 })
        );
    }

    #[test]
    fn welcome_logo_and_shortcuts_adapt_to_narrow_panes() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        ui.layout_state.set_sidebar_collapsed(true);
        ui.layout_state.set_dock_visible(false);
        let view = base_m3_view(&config, &tree, &manager, "demo");

        // 70 columns: editor content is 67 columns, so the wide 53-column
        // chunky logo fits and hints wrap without clipping.
        let (buffer, _) = draw_ui(&mut ui, &view, 70, 30);
        let text = buffer_text(&buffer);
        assert!(text.contains('█'), "wide pane uses chunky block logo");
        assert!(text.contains("A zero-VRAM TUI IDE"));
        assert!(text.contains("Quick Open"));
        assert!(text.contains("Toggle Sidebar"));
        assert!(text.contains("Command Palette"));
        assert!(text.contains("Send Context to AI"));
        assert!(!text.contains("Global Search"));
        assert!(!text.contains("Toggle AI Dock"));
        assert!(!text.contains("Toggle Bottom Panel"));

        // 50 columns: editor content is 47 columns, so fall back to the clean
        // wordmark instead of squeezing the block logo horizontally.
        let (buffer, _) = draw_ui(&mut ui, &view, 50, 30);
        let text = buffer_text(&buffer);
        assert!(text.contains("◆  KURODE"));
        assert!(
            !text.contains('█'),
            "narrow pane avoids skinny block glyphs"
        );
        assert!(text.contains("Send Context to AI"));
        assert!(!text.contains("Toggle Bottom Panel"));
        assert!(!text.contains("Toggle AI Dock"));

        let wrapped = wrap_welcome_line("one two three four five six", 10);
        assert_eq!(wrapped, vec!["one two", "three four", "five six"]);
        assert!(
            wrapped
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 10)
        );
    }

    fn status_row(buffer: &Buffer) -> String {
        let y = buffer.area.height.saturating_sub(1);
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
            .collect()
    }

    fn contrast_ratio(a: Color, b: Color) -> f32 {
        fn channel(value: u8) -> f32 {
            let value = value as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        }
        fn luminance(color: Color) -> f32 {
            let Color::Rgb(r, g, b) = color else {
                return 0.0;
            };
            0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
        }
        let a = luminance(a);
        let b = luminance(b);
        let lighter = a.max(b);
        let darker = a.min(b);
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn status_bar_reserves_right_slot_and_truncates_left_without_overlap() {
        let temp = workspace_fixture();
        let file = temp.path().join("src/main.rs");
        fs::write(&file, "fn main() {\n}\n").unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let document = Document::open(&file).unwrap();
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let diagnostics = DiagnosticCounts {
            errors: 2,
            warnings: 1,
            infos: 0,
        };
        let lsp = LspStatusView {
            server: "rust-analyzer".to_owned(),
            state: LspStatusState::Ready,
        };
        let mut view = base_m3_view(&config, &tree, &manager, "demo");
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: Some(diagnostics),
            lsp_status: Some(lsp),
            hover: None,
            problems: None,
            problems_focused: false,
            completion: None,
            signature: None,
            rename: None,
            code_actions: None,
        });
        for width in [140u16, 80, 60, 40] {
            let (buffer, _) = draw_ui(&mut ui, &view, width, 30);
            let row = status_row(&buffer);
            assert_eq!(row.chars().count(), width as usize);
            assert!(row.contains("AI: none"), "width {width}: {row}");
            let chars: Vec<char> = row.chars().collect();
            let start = row.find("AI: none").unwrap();
            let start = row[..start].chars().count();
            assert_eq!(chars[start - 1], ' ', "width {width}: right slot padding");
            assert_eq!(
                chars[start - 2],
                ' ',
                "width {width}: left must stop before right slot: {row}"
            );
            assert_eq!(
                chars[chars.len() - 1],
                ' ',
                "width {width}: right edge padding"
            );
        }
        // Wide screen retains every status segment.
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 30);
        let wide = status_row(&buffer);
        for expected in [
            "main.rs",
            "Ln 1, Col 1",
            "✖ 2",
            "⚠ 1",
            "LSP: rust-analyzer",
            "UTF-8",
            "Rust",
        ] {
            assert!(wide.contains(expected), "missing {expected}: {wide}");
        }
        // Narrow screens truncate with an ellipsis instead of hard-cutting.
        for width in [80u16, 60, 40] {
            let (buffer, _) = draw_ui(&mut ui, &view, width, 30);
            let row = status_row(&buffer);
            assert!(row.contains('…'), "width {width}: {row}");
            assert!(row.contains("main.rs"), "width {width}: {row}");
        }
    }

    #[test]
    fn focus_capsules_cover_panel_states_and_degrade_on_narrow_widths() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let mut output = base_m3_view(&config, &tree, &manager, "demo");
        output.output = OutputView {
            focused: true,
            ..OutputView::default()
        };
        let (buffer, _) = draw_ui(&mut ui, &output, 140, 30);
        assert!(status_row(&buffer).contains("OUTPUT FOCUS"));

        let mut problems_view = base_m3_view(&config, &tree, &manager, "demo");
        problems_view.code_intel = Some(CodeIntelView {
            primary_diagnostics: &[],
            secondary_diagnostics: &[],
            diagnostic_counts: None,
            lsp_status: None,
            hover: None,
            problems: None,
            problems_focused: true,
            completion: None,
            signature: None,
            rename: None,
            code_actions: None,
        });
        let (buffer, _) = draw_ui(&mut ui, &problems_view, 140, 30);
        assert!(status_row(&buffer).contains("PROBLEMS FOCUS"));

        let mut terminal = base_m3_view(&config, &tree, &manager, "demo");
        terminal.panel_terminal_focused = true;
        let (buffer, _) = draw_ui(&mut ui, &terminal, 140, 30);
        assert!(status_row(&buffer).contains("TERMINAL FOCUS"));

        let scm = ScmPanelView {
            repo_available: true,
            status: None,
            error: None,
            selected: 0,
            commit_message: "",
            commit_focused: true,
        };
        let mut scm_view = base_m3_view(&config, &tree, &manager, "demo");
        scm_view.scm = Some(scm);
        let (buffer, _) = draw_ui(&mut ui, &scm_view, 140, 30);
        assert!(status_row(&buffer).contains("SCM COMMIT FOCUS"));

        // Both the full capsule and terminal slot fit at 40 columns.
        let mut ai_focus = base_m3_view(&config, &tree, &manager, "demo");
        ai_focus.focus = Focus::AiDock;
        let (buffer, _) = draw_ui(&mut ui, &ai_focus, 40, 30);
        let row = status_row(&buffer);
        assert!(row.contains("AI FOCUS · Alt+←/→"), "{row}");
        assert!(row.contains("AI: none"), "{row}");

        // At 20 columns the capsule degrades to its compact label while the
        // terminal slot stays visible.
        let (buffer, _) = draw_ui(&mut ui, &ai_focus, 20, 30);
        let row = status_row(&buffer);
        assert!(!row.contains("AI FOCUS"), "{row}");
        assert!(row.contains(" AI "), "{row}");
        assert!(row.contains("AI: none"), "{row}");

        // At 6 columns only the compact capsule remains, without panicking.
        let (buffer, _) = draw_ui(&mut ui, &ai_focus, 6, 30);
        let row = status_row(&buffer);
        assert!(row.contains(" AI "), "{row}");
    }

    #[test]
    fn terminal_progress_badges_cover_states_busy_and_degrade() {
        let theme = Theme::tokyo_night();
        let mut snapshot = TerminalSnapshot::empty(10, 2);
        assert_eq!(
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Full),
            None
        );
        snapshot.shell = ShellIntegration {
            command_running: true,
            ..ShellIntegration::default()
        };
        let (busy, busy_color) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Full).expect("busy");
        assert_eq!(busy, BUSY_GLYPH);
        assert_eq!(busy_color, theme.fg_accent);
        let (busy_glyph, _) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Glyph).expect("busy");
        assert_eq!(busy_glyph, BUSY_GLYPH);

        snapshot.progress = Some(TerminalProgress {
            state: ProgressState::Normal,
            percent: Some(42),
        });
        let (full, color) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Full).expect("normal");
        assert_eq!(full, "███░░░ 42%");
        assert_eq!(color, theme.accent_green);
        let (percent, _) = terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Percent)
            .expect("percent");
        assert_eq!(percent, "42%");
        let (glyph, _) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Glyph).expect("glyph");
        assert_eq!(glyph, "█");
        assert_eq!(UnicodeWidthStr::width(glyph.as_str()), 1);

        snapshot.progress = Some(TerminalProgress {
            state: ProgressState::Warning,
            percent: Some(100),
        });
        let (warning, warning_color) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Full).expect("warning");
        assert!(warning.ends_with("100%"));
        assert_eq!(warning_color, theme.accent_amber);

        snapshot.progress = Some(TerminalProgress {
            state: ProgressState::Error,
            percent: Some(7),
        });
        let (_, error_color) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Full).expect("error");
        assert_eq!(error_color, theme.diag_error);

        snapshot.progress = Some(TerminalProgress {
            state: ProgressState::Indeterminate,
            percent: None,
        });
        let (indeterminate, indeterminate_color) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Full)
                .expect("indeterminate");
        assert_eq!(indeterminate, "›››");
        assert_eq!(indeterminate_color, theme.accent_blue);
        let (indeterminate_glyph, _) =
            terminal_progress_badge(&snapshot, &theme, ProgressBadgeLevel::Glyph)
                .expect("indeterminate glyph");
        assert_eq!(indeterminate_glyph, "›");

        // Dock tabs degrade the badge as the tab narrows.
        snapshot.progress = Some(TerminalProgress {
            state: ProgressState::Normal,
            percent: Some(42),
        });
        let wide = dock_tab_progress(&snapshot, &theme, 20).expect("wide tab progress");
        assert_eq!(wide.0, "███░░░ 42%");
        let compact = dock_tab_progress(&snapshot, &theme, 10).expect("compact tab progress");
        assert_eq!(compact.0, "42%");
        let tiny = dock_tab_progress(&snapshot, &theme, 4).expect("tiny tab progress");
        assert_eq!(tiny.0, "█");
        assert!(dock_tab_progress(&snapshot, &theme, 0).is_none());

        snapshot.progress = None;
        snapshot.shell.command_running = true;
        let busy_tiny = dock_tab_progress(&snapshot, &theme, 1).expect("busy tab progress");
        assert_eq!(busy_tiny.0, BUSY_GLYPH);
    }

    #[test]
    fn inverse_text_color_and_status_pill_stay_readable_on_light_and_dark_themes() {
        for theme in [Theme::tokyo_night(), Theme::catppuccin_latte()] {
            let accent = theme.fg_accent;
            let pill_fg = inverse_text_color(&theme, accent);
            assert_eq!(pill_fg, theme.contrast_text_color(accent));
            assert_ne!(pill_fg, accent);
            assert!(
                contrast_ratio(pill_fg, accent) >= 3.0,
                "pill contrast on {}",
                theme.name
            );

            let cursor_fg = inverse_text_color(&theme, theme.fg_primary);
            assert_eq!(cursor_fg, theme.contrast_text_color(theme.fg_primary));
            assert_ne!(cursor_fg, theme.fg_primary);
            assert!(contrast_ratio(cursor_fg, theme.fg_primary) >= 3.0);
        }

        let latte = Theme::catppuccin_latte();
        assert_eq!(
            inverse_text_color(&latte, latte.fg_accent),
            latte.contrast_text_color(latte.fg_accent)
        );
        assert_ne!(inverse_text_color(&latte, latte.fg_accent), latte.bg_status);

        let config = Config::default();
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let mut ui = Ui::new(latte.clone(), &config);
        let mut view = base_m3_view(&config, &tree, &manager, "demo");
        view.focus = Focus::AiDock;
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 30);
        let y = buffer.area.height.saturating_sub(1);
        let pill_cells: Vec<_> = (0..buffer.area.width)
            .filter_map(|x| buffer.cell((x, y)))
            .filter(|cell| cell.bg == latte.fg_accent)
            .collect();
        assert!(!pill_cells.is_empty(), "AI focus pill rendered");
        let expected_fg = latte.contrast_text_color(latte.fg_accent);
        for cell in pill_cells {
            assert_eq!(cell.fg, expected_fg);
            assert_ne!(cell.fg, cell.bg);
        }
    }

    #[test]
    fn top_bar_search_uses_compact_icon_instead_of_truncated_placeholder() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let mut view = base_m3_view(&config, &tree, &manager, "demo");
        view.top_bar = TopBarView {
            sidebar_visible: true,
            dock_visible: true,
            ..TopBarView::default()
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 30);
        let layout = ui.last_layout.unwrap();
        let wide_row: String = (0..140)
            .map(|x| buffer[(x, layout.top_bar.y)].symbol())
            .collect();
        assert!(wide_row.contains("Search files (Ctrl+P)"), "{wide_row}");
        let wide_hit = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopSearch)
            .expect("wide search hit")
            .rect;
        assert!(wide_hit.width > 3);

        let (buffer, _) = draw_ui(&mut ui, &view, 100, 30);
        let layout = ui.last_layout.unwrap();
        let narrow_row: String = (0..100)
            .map(|x| buffer[(x, layout.top_bar.y)].symbol())
            .collect();
        assert!(!narrow_row.contains("Search f"), "{narrow_row}");
        assert!(!narrow_row.contains('…'), "{narrow_row}");
        let narrow_hit = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopSearch)
            .expect("compact search hit")
            .rect;
        assert_eq!(narrow_hit.width, 3);
        assert!(
            narrow_row
                .chars()
                .skip(narrow_hit.x as usize)
                .take(narrow_hit.width as usize)
                .collect::<String>()
                .contains('⌕'),
            "{narrow_row}"
        );
    }
}

#[cfg(test)]
mod extra_regression_tests {
    use std::borrow::Cow;
    use std::collections::BTreeMap;
    use std::fs;

    use kurode_config::{Config, ReviewMode};
    use kurode_core::{Document, FileTree, Focus};
    use kurode_review::{GitStatus, Hunk};
    use kurode_term::{
        CursorShape, SnapCell, SnapCursor, SnapFlags, TerminalManager, TerminalSnapshot,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};
    use tokio::sync::mpsc;
    use unicode_width::UnicodeWidthStr;

    use super::*;
    use crate::Ui;
    use crate::icons;
    use crate::layout::{BottomPanelTab, LayoutState};

    fn fixture() -> (tempfile::TempDir, FileTree) {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("README.md"), "# Demo\n\nHello\n").unwrap();
        fs::write(temp.path().join("src/main.rs"), "fn main() {\n}\n").unwrap();
        let tree = FileTree::new(temp.path()).unwrap();
        (temp, tree)
    }

    fn manager() -> TerminalManager {
        let (tx, _rx) = mpsc::unbounded_channel();
        TerminalManager::new(tx)
    }

    fn base_view<'a>(
        config: &'a Config,
        tree: &'a FileTree,
        manager: &'a TerminalManager,
        name: &'a str,
    ) -> View<'a> {
        View {
            top_bar: TopBarView::default(),
            bottom_panel_tab: BottomPanelTab::default(),
            output: OutputView::default(),
            panel_terminal: None,
            panel_terminal_focused: false,
            sidebar_view: SidebarView::Explorer,
            scm: None,
            focus: Focus::Editor,
            config,
            workspace_name: name,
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
            overlay: None,
            toast: None,
            code_intel: None,
        }
    }

    fn draw_ui(
        ui: &mut Ui,
        view: &View<'_>,
        width: u16,
        height: u16,
    ) -> (Buffer, Option<(u16, u16)>) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let _ = ui.draw(frame, view);
            })
            .unwrap();
        (terminal.backend().buffer().clone(), ui.last_cursor)
    }

    #[test]
    fn top_menu_dropdown_truncates_label_before_hint_on_narrow_width() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let theme = Theme::tokyo_night();
        let items = [TopMenuItemView {
            label: "Open Something Very Long",
            hint: "Ctrl+Shift+X",
        }];
        let view = View {
            top_bar: TopBarView {
                menu: Some(TopMenuView {
                    menu: TopMenu::View,
                    items: &items,
                    selected: 0,
                }),
                ..TopBarView::default()
            },
            ..base_view(&config, &tree, &manager, "demo")
        };

        let area = Rect::new(0, 0, 24, 10);
        let layout = Layout::compute(area, &LayoutState::from_config(&config));
        let mut buffer = Buffer::empty(area);
        let mut hits = HitMap::default();
        render_top_menu(&mut buffer, &layout, &theme, &view, &mut hits);
        let panel = hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopMenuPanel)
            .expect("menu panel")
            .rect;
        let row_y = panel.y + 1;
        let row: String = (0..area.width)
            .map(|x| buffer[(x, row_y)].symbol())
            .collect();
        assert!(row.contains("Ctrl+Shift+X"), "hint visible: {row:?}");
        let hint_byte = row.find("Ctrl+Shift+X").unwrap();
        let hint_x = row[..hint_byte].chars().count() as u16;
        assert_eq!(
            buffer[(hint_x - 1, row_y)].symbol(),
            " ",
            "label must stop before the hint gap: {row:?}"
        );
        assert!(row.contains('…'), "label truncated: {row:?}");
        assert!(hint_x > panel.x + 2, "label has room before hint: {row:?}");

        // Very narrow popup drops the hint and keeps the label.
        let narrow = Rect::new(0, 0, 14, 10);
        let narrow_layout = Layout::compute(narrow, &LayoutState::from_config(&config));
        let mut narrow_buffer = Buffer::empty(narrow);
        let mut narrow_hits = HitMap::default();
        render_top_menu(
            &mut narrow_buffer,
            &narrow_layout,
            &theme,
            &view,
            &mut narrow_hits,
        );
        let narrow_panel = narrow_hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopMenuPanel)
            .expect("narrow menu panel")
            .rect;
        let narrow_row: String = (0..narrow.width)
            .map(|x| narrow_buffer[(x, narrow_panel.y + 1)].symbol())
            .collect();
        assert!(
            !narrow_row.contains("Ctrl+Shift+X"),
            "hint omitted at narrow width: {narrow_row:?}"
        );
        assert!(
            narrow_row.contains("Open"),
            "label still rendered: {narrow_row:?}"
        );
    }

    #[test]
    fn top_bar_bottom_panel_toggle_uses_a_recognizable_panel_glyph() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let view = base_view(&config, &tree, &manager, "demo");
        let (buffer, _) = draw_ui(&mut ui, &view, 80, 10);
        let button = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopToggleBottomPanel)
            .expect("bottom panel toggle")
            .rect;

        assert_eq!(buffer[(button.x + 1, button.y)].symbol(), "▤");
    }

    #[test]
    fn extreme_narrow_top_bar_keeps_small_controls_that_fit() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let theme = Theme::tokyo_night();
        let mut ui = Ui::new(theme, &config);
        let view = base_view(&config, &tree, &manager, "demo");
        let style = config.ui.icons;
        let widths = [
            (
                HitTarget::TopToggleAiDock,
                UnicodeWidthStr::width(icons::topbar_ai_icon(style)) as u16 + 2,
            ),
            (
                HitTarget::TopToggleSidebar,
                UnicodeWidthStr::width(icons::topbar_sidebar_icon(style)) as u16 + 2,
            ),
            (
                HitTarget::TopToggleBottomPanel,
                UnicodeWidthStr::width(icons::topbar_panel_icon(style)) as u16 + 2,
            ),
            (
                HitTarget::TopSplitEditor,
                UnicodeWidthStr::width(icons::topbar_split_icon(style)) as u16 + 2,
            ),
        ];
        let ai_width = widths[0].1;
        let ai_min_width = 3;
        let min_width = widths.iter().map(|(_, width)| *width).min().unwrap();
        for width in 1u16..=(ai_width + 4).max(12) {
            let _ = draw_ui(&mut ui, &view, width, 10);
            let controls: Vec<_> = ui
                .hits
                .regions()
                .iter()
                .filter(|region| widths.iter().any(|(target, _)| region.target == *target))
                .collect();
            for (index, region) in controls.iter().enumerate() {
                assert!(region.rect.right() <= width, "width {width}: {region:?}");
                for other in controls.iter().skip(index + 1) {
                    let overlaps =
                        region.rect.x < other.rect.right() && other.rect.x < region.rect.right();
                    assert!(!overlaps, "width {width}: overlapping controls");
                }
            }
            let ai = controls
                .iter()
                .find(|region| region.target == HitTarget::TopToggleAiDock);
            if width >= ai_min_width {
                let ai = ai.unwrap_or_else(|| panic!("AI control missing at width {width}"));
                assert_eq!(
                    ai.rect.right(),
                    width,
                    "AI toggle keeps rightmost priority at width {width}"
                );
            } else {
                assert!(ai.is_none(), "AI control cannot fit at width {width}");
                if width >= min_width {
                    assert!(
                        !controls.is_empty(),
                        "width {width}: smaller controls must still be placed instead of breaking"
                    );
                }
            }
        }
    }

    #[test]
    fn top_menu_dropdown_uses_absolute_area_bottom_when_offset() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let theme = Theme::tokyo_night();
        let labels: Vec<String> = (0..15).map(|index| format!("Item {index}")).collect();
        let items: Vec<TopMenuItemView<'_>> = labels
            .iter()
            .map(|label| TopMenuItemView {
                label: label.as_str(),
                hint: "Ctrl+A",
            })
            .collect();
        let view = View {
            top_bar: TopBarView {
                menu: Some(TopMenuView {
                    menu: TopMenu::View,
                    items: &items,
                    selected: 0,
                }),
                ..TopBarView::default()
            },
            ..base_view(&config, &tree, &manager, "demo")
        };
        let area = Rect::new(0, 5, 80, 20);
        let layout = Layout::compute(area, &LayoutState::from_config(&config));
        assert_eq!(layout.top_bar.y, 5);
        assert_eq!(layout.top_bar.bottom(), 6);
        let mut buffer = Buffer::empty(area);
        let mut hits = HitMap::default();
        render_top_menu(&mut buffer, &layout, &theme, &view, &mut hits);
        let panel = hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopMenuPanel)
            .expect("menu panel")
            .rect;
        assert_eq!(panel.y, 6);
        assert_eq!(panel.height, 17, "panel uses rows below top bar");
        assert_eq!(panel.bottom(), 23);
        assert!(panel.bottom() <= area.bottom());
    }

    #[test]
    fn open_top_menu_suppresses_editor_and_terminal_cursors() {
        let config = Config::default();
        let (temp, tree) = fixture();
        let manager = manager();
        let mut document = Document::open(temp.path().join("src/main.rs")).unwrap();
        document.buffer_mut().move_document_end(false);
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let theme = Theme::tokyo_night();
        let mut ui = Ui::new(theme.clone(), &config);
        let items = [TopMenuItemView {
            label: "Toggle Sidebar",
            hint: "Ctrl+B",
        }];
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.focus = Focus::Editor;
        let (buffer, cursor) = draw_ui(&mut ui, &view, 160, 40);
        let cursor_pos = cursor.expect("focused editor places cursor");
        let before = buffer.cell(cursor_pos).unwrap().style();

        view.top_bar.menu = Some(TopMenuView {
            menu: TopMenu::View,
            items: &items,
            selected: 0,
        });
        assert!(modal_overlay_open(&view));
        let (buffer, cursor) = draw_ui(&mut ui, &view, 160, 40);
        assert!(cursor.is_none(), "open menu hides the hardware cursor");
        let after = buffer.cell(cursor_pos).unwrap().style();
        assert_eq!(
            after, before,
            "editor must not paint a static cursor block behind an open menu"
        );

        let mut snapshot = TerminalSnapshot::empty(8, 2);
        snapshot.cursor = SnapCursor {
            row: 1,
            col: 0,
            shape: CursorShape::Block,
            visible: true,
        };
        let area = Rect::new(0, 0, 40, 3);
        let mut term_buffer = Buffer::empty(area);
        let mut term_cursor = None;
        render_terminal_snapshot(
            &mut term_buffer,
            Rect::new(0, 0, 40, 2),
            &theme,
            &snapshot,
            false,
            modal_overlay_open(&view),
            None,
            &mut term_cursor,
        );
        assert_ne!(
            term_buffer[(0, 1)].bg,
            rgb_color(theme.terminal.cursor),
            "non-focused terminal block cursor is suppressed while the menu is open"
        );
        assert!(term_cursor.is_none());
    }

    #[test]
    fn inline_review_document_suppresses_cursor_when_menu_open() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let mut document = Document::from_untitled_text("fn main() {\n    new();\n}\n");
        document.buffer_mut().move_document_end(false);
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![Hunk {
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            old_lines: vec!["    old();".to_owned()],
            new_lines: vec!["    new();".to_owned()],
        }];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending = Vec::new();
        let review = ReviewView {
            mode: ReviewMode::Interactive,
            hunks: &hunks,
            selected_hunk: 0,
            git_status: &git_status,
            pending_files: &pending,
            conflict: None,
            diff: None,
        };
        let items = [TopMenuItemView {
            label: "Toggle Sidebar",
            hint: "Ctrl+B",
        }];
        let theme = Theme::tokyo_night();
        let mut ui = Ui::new(theme, &config);
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.focus = Focus::Editor;
        view.review = Some(review);
        let (buffer, cursor) = draw_ui(&mut ui, &view, 160, 40);
        let cursor_pos = cursor.expect("inline review places cursor");
        let before = buffer.cell(cursor_pos).unwrap().style();

        view.top_bar.menu = Some(TopMenuView {
            menu: TopMenu::View,
            items: &items,
            selected: 0,
        });
        let (buffer, cursor) = draw_ui(&mut ui, &view, 160, 40);
        assert!(cursor.is_none());
        let after = buffer.cell(cursor_pos).unwrap().style();
        assert_eq!(
            after, before,
            "inline review hides static cursor behind menu"
        );
    }

    #[test]
    fn welcome_logo_boundary_uses_full_width_at_exact_logo_width() {
        let theme = Theme::tokyo_night();
        let render = |width: u16| {
            let area = Rect::new(0, 0, width, 20);
            let mut buffer = Buffer::empty(area);
            render_welcome(&mut buffer, area, &theme);
            buffer
        };
        let b53 = render(53);
        let row53 = (0..20)
            .find(|y| (0..53).any(|x| b53[(x, *y)].symbol() == "█"))
            .expect("53-wide big logo row");
        assert_eq!(
            b53[(52, row53)].symbol(),
            "█",
            "53-column logo fits exactly at width 53"
        );

        let b52 = render(52);
        let text52: String = (0..20)
            .map(|y| (0..52).map(|x| b52[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text52.contains("◆  KURODE"));
        assert!(!text52.contains('█'));

        let b54 = render(54);
        let row54 = (0..20)
            .find(|y| (0..54).any(|x| b54[(x, *y)].symbol() == "█"))
            .expect("54-wide big logo row");
        assert_eq!(b54[(0, row54)].symbol(), "█");
        assert_ne!(b54[(53, row54)].symbol(), "█");
    }

    #[test]
    fn welcome_wraps_long_words_and_is_safe_at_tiny_widths() {
        let lines = wrap_welcome_line("supercalifragilistic", 5);
        assert!(!lines.is_empty());
        assert!(
            lines
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 5)
        );
        assert_eq!(lines.concat(), "supercalifragilistic");
        assert!(wrap_welcome_line("abc", 0).is_empty());

        let mixed = wrap_welcome_line("ab supercalifragilistic cd", 6);
        assert!(
            mixed
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 6)
        );
        assert_eq!(mixed.join(" ").replace(' ', ""), "absupercalifragilisticcd");

        let theme = Theme::tokyo_night();
        for width in 0u16..=12 {
            let area = Rect::new(0, 0, width, 8);
            let mut buffer = Buffer::empty(area);
            render_welcome(&mut buffer, area, &theme);
        }
    }

    #[test]
    fn single_cell_terminal_glyph_filters_control_characters() {
        let cases = [
            ("\u{1}", '\u{2}'),
            ("\u{1}", 'x'),
            ("a\u{1}", 'a'),
            ("\u{1}\u{fe0f}", '⚠'),
            ("⚠\u{fe0f}\u{1}", '⚠'),
            ("中", '中'),
        ];
        for (glyph, base) in cases {
            let out = single_cell_terminal_glyph(glyph, base);
            assert!(!out.is_empty(), "glyph {glyph:?}");
            assert!(
                out.chars().all(|ch| !ch.is_control()),
                "{glyph:?} -> {out:?}"
            );
            assert!(
                UnicodeWidthStr::width(out.as_str()) <= 1,
                "{glyph:?} -> {out:?}"
            );
        }
        assert_eq!(single_cell_terminal_glyph("\u{1}", '\u{2}'), " ");
        assert_eq!(single_cell_terminal_glyph("a\u{1}", 'a'), "a");

        let theme = Theme::tokyo_night();
        let mut snapshot = TerminalSnapshot::empty(4, 1);
        snapshot.cells[0] = SnapCell {
            ch: 'A',
            zero_width: Some(vec!['\u{1}'].into_boxed_slice()),
            fg: theme.terminal.foreground,
            bg: theme.terminal.background,
            flags: SnapFlags::empty(),
        };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut cursor = None;
        render_terminal_snapshot(
            &mut buffer,
            Rect::new(0, 0, 4, 1),
            &theme,
            &snapshot,
            true,
            false,
            None,
            &mut cursor,
        );
        let symbol = buffer[(0, 0)].symbol();
        assert!(
            symbol.chars().all(|ch| !ch.is_control()),
            "zero-width branch sanitizes controls: {symbol:?}"
        );
    }

    #[test]
    fn visual_units_borrow_plain_graphemes_and_sanitize_specials() {
        let units = visual_units("a\t中\u{1}", 4);
        assert_eq!(units.len(), 4);
        assert!(matches!(&units[0].text, Cow::Borrowed(s) if *s == "a"));
        assert_eq!(units[0].char_start, 0);
        assert_eq!(units[0].char_end, 1);
        assert_eq!(units[0].cell_start, 0);
        assert_eq!(units[0].width, 1);
        assert_eq!(units[1].text, "   ");
        assert_eq!(units[1].width, 3);
        assert_eq!(units[1].cell_start, 1);
        assert!(matches!(&units[2].text, Cow::Borrowed(s) if *s == "中"));
        assert_eq!(units[2].width, 2);
        assert_eq!(units[2].cell_start, 4);
        assert_eq!(units[3].text, " ");
        assert_eq!(units[3].char_start, 3);
        assert_eq!(units[3].char_end, 4);
        assert_eq!(units[3].cell_start, 6);
        assert_eq!(units[3].width, 1);
    }

    #[test]
    fn gutter_markers_clip_to_visible_range_and_saturate_hunk_bounds() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let text: String = (0..100).map(|index| format!("line {index}\n")).collect();
        let document = Document::from_untitled_text(&text);
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 50,
            scroll_left: 0,
        }];
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.tabs = &tabs;
        view.active_tab = Some(0);
        view.focus = Focus::Editor;
        let theme = Theme::tokyo_night();
        let area = Rect::new(0, 0, 40, 10);
        let hunks = vec![
            Hunk {
                old_start: 10,
                old_len: 2,
                new_start: 10,
                new_len: 2,
                old_lines: vec!["a".to_owned(), "b".to_owned()],
                new_lines: vec!["c".to_owned(), "d".to_owned()],
            },
            Hunk {
                old_start: 53,
                old_len: 2,
                new_start: 53,
                new_len: 2,
                old_lines: vec!["a".to_owned(), "b".to_owned()],
                new_lines: vec!["c".to_owned(), "d".to_owned()],
            },
            Hunk {
                old_start: 0,
                old_len: 1,
                new_start: usize::MAX,
                new_len: usize::MAX,
                old_lines: vec!["a".to_owned()],
                new_lines: vec!["b".to_owned()],
            },
            Hunk {
                old_start: 0,
                old_len: 1,
                new_start: usize::MAX - 1,
                new_len: 5,
                old_lines: vec!["a".to_owned()],
                new_lines: vec!["b".to_owned()],
            },
        ];
        let mut buffer = Buffer::empty(area);
        crate::review_render::render_gutter_markers(
            &mut buffer,
            area,
            &theme,
            &view,
            &tabs[0],
            &hunks,
        );
        assert_eq!(buffer[(0, 3)].symbol(), "▎");
        assert_eq!(buffer[(0, 3)].fg, theme.accent_blue);
        assert_eq!(buffer[(0, 4)].symbol(), "▎");
        assert_eq!(buffer[(0, 4)].fg, theme.accent_blue);
        assert_eq!(buffer[(0, 2)].symbol(), " ");

        let huge = vec![Hunk {
            old_start: 0,
            old_len: 0,
            new_start: 0,
            new_len: usize::MAX,
            old_lines: Vec::new(),
            new_lines: Vec::new(),
        }];
        let mut buffer = Buffer::empty(area);
        crate::review_render::render_gutter_markers(
            &mut buffer,
            area,
            &theme,
            &view,
            &tabs[0],
            &huge,
        );
        assert_eq!(buffer[(0, 0)].symbol(), "▎");
        assert_eq!(buffer[(0, 0)].fg, theme.diff_added_fg);
        assert_eq!(buffer[(0, 9)].symbol(), "▎");
    }

    #[test]
    fn transparent_theme_top_bar_active_states_stay_distinguishable() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let theme = Theme::transparent();
        let mut ui = Ui::new(theme.clone(), &config);
        let items = [TopMenuItemView {
            label: "Toggle Sidebar",
            hint: "Ctrl+B",
        }];
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.top_bar = TopBarView {
            sidebar_visible: true,
            dock_visible: true,
            menu: Some(TopMenuView {
                menu: TopMenu::View,
                items: &items,
                selected: 0,
            }),
            ..TopBarView::default()
        };
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 30);
        let ai = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopToggleAiDock)
            .expect("AI toggle")
            .rect;
        let ai_cell = buffer.cell((ai.x, ai.y)).unwrap();
        assert_eq!(ai_cell.fg, theme.fg_accent);
        assert!(ai_cell.modifier.contains(Modifier::BOLD));
        assert!(
            ai_cell.modifier.contains(Modifier::UNDERLINED),
            "transparent active control needs non-background emphasis"
        );

        let menu_tab = ui
            .hits
            .regions()
            .iter()
            .find(|region| {
                region.target
                    == HitTarget::TopMenu {
                        menu: TopMenu::View,
                    }
            })
            .expect("View menu tab")
            .rect;
        let menu_cell = buffer.cell((menu_tab.x + 1, menu_tab.y)).unwrap();
        assert!(menu_cell.modifier.contains(Modifier::BOLD));
        assert!(menu_cell.modifier.contains(Modifier::UNDERLINED));

        let item = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::TopMenuItem { index: 0 })
            .expect("menu item")
            .rect;
        let item_cell = buffer.cell((item.x + 1, item.y)).unwrap();
        assert_eq!(item_cell.bg, Color::Reset);
        assert_eq!(item_cell.fg, theme.fg_bright);
        assert!(item_cell.modifier.contains(Modifier::BOLD));
        assert!(item_cell.modifier.contains(Modifier::UNDERLINED));
    }
    #[test]
    fn dock_header_title_does_not_overlap_action_buttons() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let ui = Ui::new(Theme::tokyo_night(), &config);
        let view = base_view(&config, &tree, &manager, "demo");
        let layout = Layout::compute(Rect::new(0, 0, 140, 40), &ui.layout_state);
        let theme = Theme::tokyo_night();
        for (width, reserve) in [
            (6u16, 3u16),
            (13, 3),
            (14, 6),
            (17, 6),
            (18, 6),
            (20, 9),
            (24, 9),
            (40, 9),
        ] {
            let area = Rect::new(0, 0, width, 2);
            let mut buffer = Buffer::empty(area);
            let mut hits = HitMap::default();
            render_dock_tabs(&mut buffer, area, &layout, &theme, &view, &mut hits);
            let button_start = width.saturating_sub(reserve);
            if button_start >= 2 {
                let boundary_cell = buffer
                    .cell((button_start.saturating_sub(1), 0))
                    .expect("boundary cell")
                    .symbol();
                assert_eq!(
                    boundary_cell, " ",
                    "AI SESSIONS must stop before action buttons at width {width}"
                );
            }
        }
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn source_control_sidebar_renders_groups_actions_and_hit_regions() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        ui.layout_state.set_sidebar_view(SidebarView::SourceControl);
        let status = ScmStatus {
            branch: Some("main".to_owned()),
            upstream: Some("origin/main".to_owned()),
            ahead: 1,
            behind: 2,
            staged: vec![kurode_review::ScmFileChange {
                path: PathBuf::from("src/staged.rs"),
                status: ScmChangeKind::Added,
            }],
            unstaged: vec![kurode_review::ScmFileChange {
                path: PathBuf::from("src/main.rs"),
                status: ScmChangeKind::Modified,
            }],
            untracked: vec![kurode_review::ScmFileChange {
                path: PathBuf::from("notes.txt"),
                status: ScmChangeKind::Untracked,
            }],
            conflicted: Vec::new(),
        };
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.focus = Focus::Explorer;
        view.sidebar_view = SidebarView::SourceControl;
        view.scm = Some(ScmPanelView {
            repo_available: true,
            status: Some(&status),
            error: None,
            selected: 1,
            commit_message: "initial commit",
            commit_focused: false,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("SOURCE CONTROL"), "{text}");
        assert!(text.contains("main"), "{text}");
        assert!(text.contains("origin/main"), "{text}");
        assert!(text.contains("↑1"), "{text}");
        assert!(text.contains("STAGED CHANGES (1)"), "{text}");
        assert!(text.contains("CHANGES (1)"), "{text}");
        assert!(text.contains("UNTRACKED (1)"), "{text}");
        assert!(text.contains("staged.rs"), "{text}");
        assert!(text.contains("initial commit"), "{text}");
        let targets: Vec<HitTarget> = ui.hits.regions().iter().map(|r| r.target).collect();
        assert!(targets.contains(&HitTarget::ActivityExplorer));
        assert!(targets.contains(&HitTarget::ActivitySourceControl));
        assert!(targets.contains(&HitTarget::ScmRefresh));
        assert!(targets.contains(&HitTarget::ScmCommitInput));
        assert!(targets.contains(&HitTarget::ScmCommitButton));
        assert_eq!(
            targets
                .iter()
                .filter(|target| matches!(target, HitTarget::ScmFile { .. }))
                .count(),
            3
        );
        assert!(targets.contains(&HitTarget::ScmStageAction { index: 0 }));
        let activity = ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::ActivitySourceControl)
            .expect("SCM activity hit")
            .rect;
        assert_eq!(
            ui.hits.hit(activity.x + 1, activity.y),
            Some(&HitTarget::ActivitySourceControl)
        );

        // Clicking the commit input exposes a focused state with the entry.
        view.scm = Some(ScmPanelView {
            repo_available: true,
            status: Some(&status),
            error: None,
            selected: 0,
            commit_message: "",
            commit_focused: true,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("Message (click or m)"), "{text}");

        // Missing repository and error states render clear guidance.
        view.scm = Some(ScmPanelView {
            repo_available: false,
            status: None,
            error: None,
            selected: 0,
            commit_message: "",
            commit_focused: false,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("No Git repository"), "{text}");
        view.scm = Some(ScmPanelView {
            repo_available: true,
            status: None,
            error: Some("status failed"),
            selected: 0,
            commit_message: "",
            commit_focused: false,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(text.contains("Source control error"), "{text}");
        assert!(text.contains("status failed"), "{text}");
    }
    fn workspace_fixture() -> tempfile::TempDir {
        fixture().0
    }

    fn review_tab_document(path: PathBuf) -> Document {
        let mut document = Document::open(path).unwrap();
        document.replace_normalized_clean(
            "fn main() {
    new();
}
",
            kurode_core::LineEnding::Lf,
        );
        document
    }

    fn sample_hunk() -> Hunk {
        Hunk {
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            old_lines: vec!["    old();".to_owned()],
            new_lines: vec!["    new();".to_owned()],
        }
    }

    fn sample_file_review(path: PathBuf, hunks: Vec<Hunk>) -> kurode_review::FileReview {
        kurode_review::FileReview {
            path,
            disk_text: "fn main() {
    new();
}
"
            .to_owned(),
            line_ending: kurode_core::LineEnding::Lf,
            hunks,
        }
    }

    #[test]
    fn scm_commit_input_shows_tail_and_disabled_commit_has_no_hit() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        ui.layout_state.set_sidebar_view(SidebarView::SourceControl);
        let status = ScmStatus {
            branch: Some("main".to_owned()),
            upstream: None,
            ahead: 0,
            behind: 0,
            staged: Vec::new(),
            unstaged: vec![kurode_review::ScmFileChange {
                path: PathBuf::from("src/main.rs"),
                status: ScmChangeKind::Modified,
            }],
            untracked: Vec::new(),
            conflicted: Vec::new(),
        };
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.focus = Focus::Explorer;
        view.sidebar_view = SidebarView::SourceControl;
        let message = format!("STARTHEAD-{}-TAIL-END", "a".repeat(200));
        view.scm = Some(ScmPanelView {
            repo_available: true,
            status: Some(&status),
            error: None,
            selected: 0,
            commit_message: &message,
            commit_focused: true,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        let text = buffer_text(&buffer);
        assert!(
            text.contains("TAIL-END"),
            "tail of long commit message visible: {text}"
        );
        assert!(
            !text.contains("STARTHEAD"),
            "leading part of long commit message should scroll off: {text}"
        );
        assert!(text.contains('…'), "overflow ellipsis shown: {text}");
        assert!(
            !ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::ScmCommitButton),
            "disabled commit button must not register a hit target"
        );
        assert!(
            text.contains("Commit"),
            "disabled commit button still drawn"
        );

        let staged_status = ScmStatus {
            branch: Some("main".to_owned()),
            upstream: None,
            ahead: 0,
            behind: 0,
            staged: vec![kurode_review::ScmFileChange {
                path: PathBuf::from("src/staged.rs"),
                status: ScmChangeKind::Added,
            }],
            unstaged: Vec::new(),
            untracked: Vec::new(),
            conflicted: Vec::new(),
        };
        view.scm = Some(ScmPanelView {
            repo_available: true,
            status: Some(&staged_status),
            error: None,
            selected: 0,
            commit_message: "ready",
            commit_focused: false,
        });
        let (_buffer, _) = draw_ui(&mut ui, &view, 140, 40);
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::ScmCommitButton),
            "enabled commit button registers a hit target"
        );
    }

    #[test]
    fn activity_bar_full_column_falls_back_to_explorer_and_overlays_icons() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        for activity_height in 3u16..=40 {
            let total_height = activity_height + 2;
            let mut ui = Ui::new(Theme::tokyo_night(), &config);
            let view = base_view(&config, &tree, &manager, "demo");
            let _ = draw_ui(&mut ui, &view, 80, total_height);
            let layout = Layout::compute(Rect::new(0, 0, 80, total_height), &ui.layout_state);
            let activity = layout.activity;
            assert_eq!(activity.height, activity_height);
            let scm_y = activity.y + 2;
            let theme_y = activity.bottom() - 1;
            for y in activity.y..activity.bottom() {
                let expected = if y == scm_y {
                    HitTarget::ActivitySourceControl
                } else if activity_height >= 4 && y == theme_y {
                    HitTarget::ActivityTheme
                } else {
                    HitTarget::ActivityExplorer
                };
                assert_eq!(
                    ui.hits.hit(activity.x + 1, y),
                    Some(&expected),
                    "height {activity_height}: row {y} should hit {expected:?}"
                );
            }
            let target_rect = |target: HitTarget| -> Rect {
                ui.hits
                    .regions()
                    .iter()
                    .find(|region| region.target == target)
                    .unwrap_or_else(|| panic!("height {activity_height}: missing {target:?}"))
                    .rect
            };
            for target in [
                HitTarget::ActivityExplorer,
                HitTarget::ActivitySourceControl,
                HitTarget::ActivityTheme,
            ] {
                if target == HitTarget::ActivityTheme && activity_height < 4 {
                    continue;
                }
                let rect = target_rect(target);
                assert!(
                    rect.x >= activity.x
                        && rect.right() <= activity.right()
                        && rect.y >= activity.y
                        && rect.bottom() <= activity.bottom(),
                    "height {activity_height}: {target:?} rect {rect:?} out of bounds {activity:?}"
                );
            }
            let explorer = target_rect(HitTarget::ActivityExplorer);
            assert_eq!(explorer, activity, "Explorer fallback covers whole bar");
            if activity_height >= 4 {
                let scm_rect = target_rect(HitTarget::ActivitySourceControl);
                let theme_rect = target_rect(HitTarget::ActivityTheme);
                let overlaps = scm_rect.x < theme_rect.right()
                    && theme_rect.x < scm_rect.right()
                    && scm_rect.y < theme_rect.bottom()
                    && theme_rect.y < scm_rect.bottom();
                assert!(
                    !overlaps,
                    "height {activity_height}: SCM/theme rows overlap"
                );
            }
        }
    }

    #[test]
    fn status_bar_shows_git_diff_labels_instead_of_review_summary() {
        let temp = workspace_fixture();
        let tree = FileTree::new(temp.path()).unwrap();
        let config = Config::default();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let manager = TerminalManager::new(tx);
        let path = temp.path().join("src/main.rs");
        let document = review_tab_document(path.clone());
        let tabs = [EditorTabView {
            document: &document,
            scroll_top: 0,
            scroll_left: 0,
        }];
        let hunks = vec![sample_hunk()];
        let git_status = GitStatus::new(BTreeMap::new());
        let pending = Vec::new();
        let file_review = sample_file_review(path, hunks.clone());
        for (kind, expected, unexpected) in [
            (
                DiffPaneKind::Git {
                    old_label: "HEAD",
                    new_label: "Index",
                },
                "Git Diff: HEAD → Index",
                "Review:",
            ),
            (
                DiffPaneKind::Review,
                "Review: Interactive · 1 hunk",
                "Git Diff:",
            ),
        ] {
            let review = ReviewView {
                mode: ReviewMode::Interactive,
                hunks: &hunks,
                selected_hunk: 0,
                git_status: &git_status,
                pending_files: &pending,
                conflict: None,
                diff: Some(DiffPaneView {
                    file_name: "main.rs",
                    relative_path: "src/main.rs",
                    file_review: &file_review,
                    selected_hunk: 0,
                    layout: DiffLayout::Unified,
                    scroll: 0,
                    kind,
                }),
            };
            let mut view = base_view(&config, &tree, &manager, "demo");
            view.tabs = &tabs;
            view.active_tab = Some(0);
            view.review = Some(review);
            let (buffer, _) = draw_ui(&mut ui, &view, 140, 30);
            let text = buffer_text(&buffer);
            let status = text.lines().last().unwrap();
            assert!(status.contains(expected), "{kind:?}: {status}");
            assert!(!status.contains(unexpected), "{kind:?}: {status}");
            if matches!(kind, DiffPaneKind::Git { .. }) {
                assert!(
                    status.contains("Diff: src/main.rs"),
                    "git diff status starts with diff context: {status}"
                );
                assert!(
                    !status.contains("Ln "),
                    "git diff status hides cursor position: {status}"
                );
            } else {
                assert!(
                    !status.contains("Diff: src/main.rs"),
                    "review diff keeps tab context: {status}"
                );
                assert!(
                    status.contains("main.rs"),
                    "review diff keeps file name: {status}"
                );
            }
        }
    }

    #[test]
    fn scm_sidebar_selection_scrolls_and_keeps_canonical_group_order() {
        let config = Config::default();
        let (_temp, tree) = fixture();
        let manager = manager();
        let mut ui = Ui::new(Theme::tokyo_night(), &config);
        ui.layout_state.set_sidebar_view(SidebarView::SourceControl);
        let change = |name: &str, status: ScmChangeKind| kurode_review::ScmFileChange {
            path: PathBuf::from(name),
            status,
        };
        let status = ScmStatus {
            branch: Some("main".to_owned()),
            upstream: None,
            ahead: 0,
            behind: 0,
            conflicted: vec![change("conflict_item.rs", ScmChangeKind::Conflicted)],
            staged: vec![change("staged_item.rs", ScmChangeKind::Added)],
            unstaged: (0..10)
                .map(|index| change(&format!("changed_{index}.rs"), ScmChangeKind::Modified))
                .collect(),
            untracked: vec![
                change("sel_target.txt", ScmChangeKind::Untracked),
                change("untracked_other.txt", ScmChangeKind::Untracked),
                change("untracked_last.txt", ScmChangeKind::Untracked),
            ],
        };
        let mut view = base_view(&config, &tree, &manager, "demo");
        view.focus = Focus::Explorer;
        view.sidebar_view = SidebarView::SourceControl;
        view.scm = Some(ScmPanelView {
            repo_available: true,
            status: Some(&status),
            error: None,
            selected: 12,
            commit_message: "",
            commit_focused: false,
        });
        let (buffer, _) = draw_ui(&mut ui, &view, 120, 16);
        let layout = Layout::compute(Rect::new(0, 0, 120, 16), &ui.layout_state);
        let sidebar = layout.sidebar.expect("sidebar");
        let text = buffer_text(&buffer);
        assert!(
            !text.contains("conflict_item.rs"),
            "viewport should scroll past the first group: {text}"
        );
        assert!(
            text.contains("sel_target.txt"),
            "selected untracked item scrolled into view: {text}"
        );
        let selected_y = (sidebar.y..sidebar.bottom())
            .find(|&y| {
                let row: String = (sidebar.x..sidebar.right())
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect();
                row.contains("sel_target.txt")
            })
            .expect("selected row visible in sidebar");
        let theme = Theme::tokyo_night();
        assert_eq!(buffer.cell((sidebar.x, selected_y)).unwrap().symbol(), "▎");
        assert_eq!(
            buffer.cell((sidebar.x, selected_y)).unwrap().bg,
            theme.bg_selection
        );
        assert_eq!(
            ui.hits.hit(sidebar.x + 1, selected_y),
            Some(&HitTarget::ScmFile { index: 12 })
        );
        assert!(
            ui.hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::ScmStageAction { index: 12 }),
            "selected item exposes its stage action"
        );
    }
}
