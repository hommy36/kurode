//! Application state, focus routing, input handling and terminal coordination.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use crossterm::event::{
    Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use kurode_config::{
    BaselineStrategy, Config, ContextInjectionMode, LanguagesConfig, ReviewMode, ThemeSpec,
};
use kurode_core::{
    Action, Direction, Document, FileTree, FindMatch, Focus, Position, TextBuffer, ToastLevel,
    WorkspaceError,
};
use kurode_lsp::{
    CodeActionItem, CompletionItem, DiagnosticSeverity as LspSeverity, LspDiagnostic, LspEvent,
    LspHover, LspLocation, LspManager, LspPosition, LspRange, LspServerState, LspTextEdit,
    SignatureInformation, WorkspaceEdit, char_col_to_utf16_col, strip_snippet_placeholders,
    utf16_col_to_char_col,
};
use kurode_plugin::{
    PluginContext, PluginDiagnostic, PluginEffect, PluginEvent, PluginLoadOutcome, PluginManager,
    PluginNotifyLevel, PluginPty, PluginRunOutcome, PluginSelection,
};
use kurode_review::{FileReview, Hunk, ReviewEngine, ReviewEvent, WorkspaceWatcher};
use kurode_search::{FileIndex, FileSearchResult, SearchEvent, SearchHandle, SearchOptions};
use kurode_syntax::{LineHighlights, SyncOutcome, SyntaxLanguage, SyntaxParseResult, SyntaxState};
use kurode_term::{
    ActivityState, ResolvedCommand, SessionId, SpawnOptions, TerminalEvent, TerminalManager,
    TerminalModes, command_available, resolve_command,
};
use kurode_ui::layout::{Layout, SeparatorKind, SplitAxis};
use kurode_ui::{
    BUILTIN_THEMES, BottomPanelTab, CodeActionItemView, CodeActionView, CodeIntelView,
    CompletionItemView, CompletionView, ConflictView, DiagnosticCounts,
    DiagnosticSeverity as UiDiagnosticSeverity, DiagnosticView, DiffLayout, DiffPaneView,
    EditorTabView, FindBarView, GlobalSearchView, HitTarget, HoverView, LspStatusState,
    LspStatusView, OverlayItem, OverlayModel, PaletteItemView, PaletteView, ProblemView,
    ProblemsView, RenamePromptView, ReviewView, SearchFileView, SearchHitView, SecondaryEditorView,
    SignatureParameterView, SignatureView, Theme, ToastView, TopBarView, TopMenu, TopMenuItemView,
    TopMenuView, Ui, View, diff_view_row_layout,
};
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui::layout::Rect;
use tokio::sync::mpsc::UnboundedSender;

use crate::clipboard;
use crate::input::{
    compile_escape_hatches, encode_key_event, normalize_chord_spec, normalize_key_event,
};

const PTY_RESIZE_DEBOUNCE: Duration = Duration::from_millis(30);
const MAX_NAVIGATION_HISTORY: usize = 100;

/// One open editor tab.
#[derive(Debug)]
pub struct Tab {
    document: Document,
    scroll_top: usize,
    scroll_left: usize,
    syntax: SyntaxState,
    syntax_cache: Option<(u64, usize, usize, Arc<LineHighlights>)>,
    untitled_key: PathBuf,
}

impl Tab {
    fn new(document: Document) -> Self {
        static NEXT_UNTITLED_TAB: AtomicU64 = AtomicU64::new(1);
        let untitled_key = document.path().map(PathBuf::from).unwrap_or_else(|| {
            let id = NEXT_UNTITLED_TAB.fetch_add(1, Ordering::Relaxed);
            PathBuf::from(format!("untitled://tab-{id}"))
        });
        let syntax = SyntaxState::new(SyntaxLanguage::from_document(&document));
        Self {
            document,
            scroll_top: 0,
            scroll_left: 0,
            syntax,
            syntax_cache: None,
            untitled_key,
        }
    }

    fn syntax_parse_key(&self) -> PathBuf {
        self.document
            .path()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.untitled_key.clone())
    }

    fn invalidate_syntax(&mut self) {
        self.syntax.invalidate();
        self.syntax_cache = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteMode {
    Commands,
    Files,
}

#[derive(Debug, Clone)]
enum PaletteAction {
    Command(Action),
    OpenFile { path: PathBuf, line: Option<usize> },
    PluginCommand(String),
    About,
}

#[derive(Debug, Clone)]
struct TopMenuEntry {
    label: String,
    hint: String,
    action: PaletteAction,
}

#[derive(Debug)]
struct TopMenuState {
    menu: TopMenu,
    selected: usize,
    items: Vec<TopMenuEntry>,
}

/// Channels connecting the application to background engines.
pub struct AppChannels {
    pub events: UnboundedSender<TerminalEvent>,
    pub review: UnboundedSender<ReviewEvent>,
    pub search: UnboundedSender<SearchEvent>,
    pub syntax: UnboundedSender<SyntaxParseResult>,
    pub lsp: UnboundedSender<LspEvent>,
}

#[derive(Debug, Clone)]
struct PaletteItemState {
    label: String,
    hint: String,
    icon: String,
    match_indices: Vec<usize>,
    action: PaletteAction,
}

#[derive(Debug)]
struct PaletteState {
    mode: PaletteMode,
    query: String,
    selected: usize,
    items: Vec<PaletteItemState>,
    status: Option<String>,
}

#[derive(Debug)]
struct GlobalSearchState {
    query: String,
    regex: bool,
    case_sensitive: bool,
    results: Vec<FileSearchResult>,
    selected_match: usize,
    request_id: u64,
    handle: Option<SearchHandle>,
    loading: bool,
    status: String,
    error: Option<String>,
    truncated: bool,
    completed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindField {
    Query,
    Replace,
}

#[derive(Debug)]
struct FindState {
    query: String,
    replacement: String,
    replace_mode: bool,
    field: FindField,
    case_sensitive: bool,
    regex: bool,
    matches: Vec<FindMatch>,
    current: Option<usize>,
    error: Option<String>,
    source: Option<(usize, usize, u64)>,
    text_source: Option<(usize, usize, u64)>,
    text_snapshot: String,
    pattern: Option<CachedFindPattern>,
}

#[derive(Debug)]
struct CachedFindPattern {
    query: String,
    regex: bool,
    case_sensitive: bool,
    compiled: Result<regex::Regex, String>,
}

#[derive(Debug, Clone)]
struct CommandSpec {
    title: &'static str,
    shortcut: &'static str,
    action: Action,
}

#[derive(Debug, Clone, Copy)]
struct EditorClickState {
    at: Instant,
    column: u16,
    row: u16,
    group: usize,
    count: u8,
}

#[derive(Debug)]
pub(crate) struct ActiveToast {
    pub(crate) level: ToastLevel,
    pub(crate) message: String,
    pub(crate) expires_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct TerminalMouseCapture {
    id: SessionId,
    button: u8,
    cell: (u16, u16),
}

#[derive(Debug, Clone, Copy)]
struct TerminalSelectionDrag {
    id: SessionId,
    start: (u16, u16),
    current: (u16, u16),
}

#[derive(Debug, Clone)]
enum OverlayKind {
    TerminalPreset,
    ThemePicker {
        original_theme: Box<Theme>,
        theme_ids: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct PendingConflict {
    path: PathBuf,
    incoming: FileReview,
}

#[derive(Debug, Clone)]
struct DiffViewState {
    path: PathBuf,
    relative: String,
    layout: DiffLayout,
    scroll: usize,
}

#[derive(Debug, Clone)]
struct StoredDiagnostics {
    path: PathBuf,
    relative: String,
    diagnostics: Vec<LspDiagnostic>,
}

#[derive(Debug, Clone)]
struct ProblemItemState {
    path: PathBuf,
    relative: String,
    line: u32,
    character: u32,
    severity: LspSeverity,
    message: String,
    source: Option<String>,
}

#[derive(Debug, Clone)]
struct HoverState {
    path_key: PathBuf,
    text: String,
}

#[derive(Debug, Clone)]
enum PendingLspRequest {
    Definition {
        path_key: PathBuf,
    },
    Hover {
        path_key: PathBuf,
        line: usize,
        col: usize,
    },
    Completion {
        path_key: PathBuf,
        line: usize,
        col: usize,
        trigger_character: Option<String>,
    },
    SignatureHelp {
        path_key: PathBuf,
        line: usize,
    },
    PrepareRename {
        path_key: PathBuf,
    },
    Rename {
        path_key: PathBuf,
        new_name: String,
    },
    CodeAction {
        path_key: PathBuf,
    },
}

#[derive(Debug)]
struct CompletionState {
    path_key: PathBuf,
    items: Vec<CompletionItem>,
    filtered: Vec<usize>,
    selected: usize,
    filter: String,
}

#[derive(Debug)]
struct SignatureState {
    path_key: PathBuf,
    line: usize,
    signatures: Vec<SignatureInformation>,
    signature_index: usize,
    active_parameter: Option<usize>,
}

#[derive(Debug)]
struct RenameState {
    path_key: PathBuf,
    path: PathBuf,
    lsp_position: LspPosition,
    original: String,
    input: String,
    select_all: bool,
    prepare_request: Option<u64>,
}

#[derive(Debug)]
struct CodeActionState {
    path_key: PathBuf,
    actions: Vec<CodeActionItem>,
    selected: usize,
}

#[derive(Debug, Clone)]
struct NavigationLocation {
    path: PathBuf,
    line: usize,
    col: usize,
}

/// Top-level application state.
pub struct App {
    config: Config,
    custom_themes: BTreeMap<String, ThemeSpec>,
    workspace_root: PathBuf,
    workspace_name: String,
    config_dir: PathBuf,
    tree: FileTree,
    focus: Focus,
    tabs: Vec<Tab>,
    active_tab: Option<usize>,
    secondary_tabs: Vec<Tab>,
    secondary_active_tab: Option<usize>,
    active_group: usize,
    ui: Ui,
    terminals: TerminalManager,
    active_terminal: Option<SessionId>,
    terminal_states: BTreeMap<SessionId, ActivityState>,
    review: ReviewEngine,
    review_tx: UnboundedSender<ReviewEvent>,
    _review_watcher: Option<WorkspaceWatcher>,
    git_refresh_pending: bool,
    git_refresh_again: bool,
    tree_refresh_pending: bool,
    tree_refresh_again: bool,
    pending_conflicts: BTreeMap<PathBuf, PendingConflict>,
    diff_view: Option<DiffViewState>,
    hunk_selection: BTreeMap<PathBuf, usize>,
    overlay: Option<OverlayModel>,
    overlay_kind: Option<OverlayKind>,
    toast: Option<ActiveToast>,
    explorer_scroll: usize,
    drag: Option<SeparatorKind>,
    editor_drag: bool,
    editor_click: Option<EditorClickState>,
    find: Option<FindState>,
    palette: Option<PaletteState>,
    top_menu: Option<TopMenuState>,
    global_search: Option<GlobalSearchState>,
    file_index: Option<Arc<FileIndex>>,
    file_index_requested: bool,
    file_index_request_id: u64,
    commands: Vec<CommandSpec>,
    search_request_id: u64,
    search_tx: UnboundedSender<SearchEvent>,
    syntax_tx: UnboundedSender<SyntaxParseResult>,
    lsp: LspManager,
    diagnostics: BTreeMap<PathBuf, StoredDiagnostics>,
    problem_items: Vec<ProblemItemState>,
    pending_lsp: BTreeMap<u64, PendingLspRequest>,
    pending_lsp_sync: BTreeMap<PathBuf, (PathBuf, Instant)>,
    hover: Option<HoverState>,
    completion: Option<CompletionState>,
    signature: Option<SignatureState>,
    rename_prompt: Option<RenameState>,
    code_actions: Option<CodeActionState>,
    navigation_back: Vec<NavigationLocation>,
    navigation_forward: Vec<NavigationLocation>,
    pending_ctrl_k: Option<Instant>,
    problems_focused: bool,
    problems_selected: usize,
    plugins: PluginManager,
    plugin_keybindings: BTreeMap<String, String>,
    terminal_mouse: Option<TerminalMouseCapture>,
    terminal_selection: Option<TerminalSelectionDrag>,
    escape_hatches: HashSet<String>,
    pending_resize_at: Option<Instant>,
    viewport: (u16, u16),
    reveal_cursor: bool,
    reveal_explorer: bool,
    clipboard_cache: String,
    pending_terminal_output: Vec<String>,
    should_quit: bool,
    syntax_inflight: HashSet<(PathBuf, u64, SyntaxLanguage)>,
    syntax_failed: HashSet<(PathBuf, u64, SyntaxLanguage)>,
    tree_view_generation: u64,
    tree_refresh_generation: u64,
    #[cfg(test)]
    clipboard_read_override: Option<Result<String, String>>,
    #[cfg(test)]
    clipboard_outcome_override: Option<clipboard::ClipboardOutcome>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workspace_root: PathBuf,
        config: Config,
        languages: LanguagesConfig,
        custom_themes: BTreeMap<String, ThemeSpec>,
        config_dir: PathBuf,
        channels: AppChannels,
        viewport: (u16, u16),
        mut startup_warnings: Vec<String>,
    ) -> anyhow::Result<Self> {
        let tree = FileTree::new(&workspace_root)
            .with_context(|| format!("failed to open workspace {}", workspace_root.display()))?;
        let workspace_root = tree.root().to_path_buf();
        let workspace_name = tree.root_name();
        let theme = match Theme::resolve(&config.ui.theme, &custom_themes) {
            Ok(theme) => theme,
            Err(error) => {
                startup_warnings.push(format!(
                    "theme '{}' failed to load: {error}; using tokyo-night",
                    config.ui.theme
                ));
                Theme::tokyo_night()
            }
        };
        let escape_hatches = compile_escape_hatches(&config.terminal.escape_hatches);
        let mut ui = Ui::new(theme, &config);
        startup_warnings.extend(load_layout_preferences(&config_dir, &mut ui.layout_state));
        let AppChannels {
            events: events_tx,
            review: review_tx,
            search: search_tx,
            syntax: syntax_tx,
            lsp: lsp_tx,
        } = channels;
        let terminals = TerminalManager::new(events_tx);
        let review = ReviewEngine::new(&workspace_root, &config.review);
        let review_tx_app = review_tx.clone();
        let review_watcher =
            match WorkspaceWatcher::start(&workspace_root, config.review.debounce_ms, review_tx) {
                Ok(watcher) => Some(watcher),
                Err(error) => {
                    startup_warnings.push(format!("review watcher: {error}"));
                    None
                }
            };
        let lsp = LspManager::new(workspace_root.clone(), languages, lsp_tx);
        let (plugins, mut plugin_outcome) = PluginManager::new(&config_dir, &workspace_root);
        let plugin_effects = std::mem::take(&mut plugin_outcome.effects);
        if plugin_outcome.untrusted_workspace_plugins > 0 {
            startup_warnings.push(format!(
                "Workspace plugins in .kurode/plugins are untrusted ({} pending) — run 'Plugins: Trust Workspace Plugins' to load them",
                plugin_outcome.untrusted_workspace_plugins
            ));
        }
        for warning in &plugin_outcome.warnings {
            startup_warnings.push(warning.clone());
        }
        let mut app = Self {
            config,
            custom_themes,
            workspace_root,
            workspace_name,
            config_dir,
            tree,
            focus: Focus::Editor,
            tabs: Vec::new(),
            active_tab: None,
            secondary_tabs: Vec::new(),
            secondary_active_tab: None,
            active_group: 0,
            ui,
            terminals,
            active_terminal: None,
            terminal_states: BTreeMap::new(),
            review,
            review_tx: review_tx_app,
            _review_watcher: review_watcher,
            git_refresh_pending: false,
            git_refresh_again: false,
            tree_refresh_pending: false,
            tree_refresh_again: false,
            pending_conflicts: BTreeMap::new(),
            diff_view: None,
            hunk_selection: BTreeMap::new(),
            overlay: None,
            overlay_kind: None,
            toast: None,
            explorer_scroll: 0,
            drag: None,
            editor_drag: false,
            editor_click: None,
            find: None,
            palette: None,
            top_menu: None,
            global_search: None,
            file_index: None,
            file_index_requested: false,
            file_index_request_id: 0,
            commands: builtin_commands(),
            search_request_id: 0,
            search_tx,
            syntax_tx,
            lsp,
            diagnostics: BTreeMap::new(),
            problem_items: Vec::new(),
            pending_lsp: BTreeMap::new(),
            pending_lsp_sync: BTreeMap::new(),
            hover: None,
            completion: None,
            signature: None,
            rename_prompt: None,
            code_actions: None,
            navigation_back: Vec::new(),
            navigation_forward: Vec::new(),
            pending_ctrl_k: None,
            problems_focused: false,
            problems_selected: 0,
            plugins,
            plugin_keybindings: BTreeMap::new(),
            terminal_mouse: None,
            terminal_selection: None,
            escape_hatches,
            pending_resize_at: None,
            viewport: (viewport.0.max(1), viewport.1.max(1)),
            reveal_cursor: true,
            reveal_explorer: true,
            clipboard_cache: String::new(),
            pending_terminal_output: Vec::new(),
            should_quit: false,
            syntax_inflight: HashSet::new(),
            syntax_failed: HashSet::new(),
            tree_view_generation: 0,
            tree_refresh_generation: 0,
            #[cfg(test)]
            clipboard_read_override: Some(Err("system clipboard disabled in tests".to_owned())),
            #[cfg(test)]
            clipboard_outcome_override: Some(clipboard::ClipboardOutcome::Native),
        };
        app.rebuild_plugin_keybindings();
        app.schedule_git_refresh();
        if !startup_warnings.is_empty() {
            app.set_toast(
                ToastLevel::Warn,
                startup_warnings.join(" | "),
                Duration::from_secs(6),
            );
        }
        if !plugin_effects.is_empty() {
            app.apply_plugin_outcome(PluginRunOutcome {
                effects: plugin_effects,
                warnings: Vec::new(),
            });
        }
        Ok(app)
    }

    /// Gracefully stop background language servers and release child processes.
    pub fn shutdown_services(&mut self) {
        self.lsp.shutdown_blocking(Duration::from_millis(500));
    }

    /// Register an in-memory mock language server for a command name in tests.
    #[cfg(test)]
    pub fn register_mock_lsp(&mut self, cmd: &str, handler: kurode_lsp::MockHandler) {
        self.lsp.register_mock_server(cmd, handler);
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn request_quit(&mut self) {
        self.should_quit = true;
    }

    pub fn pending_resize_at(&self) -> Option<Instant> {
        self.pending_resize_at
    }

    pub fn toast_deadline(&self) -> Option<Instant> {
        self.toast.as_ref().map(|toast| toast.expires_at)
    }

    pub fn expire_toast(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|toast| Instant::now() >= toast.expires_at)
        {
            self.toast = None;
        }
    }

    pub fn set_toast(&mut self, level: ToastLevel, message: impl Into<String>, duration: Duration) {
        self.toast = Some(ActiveToast {
            level,
            message: message.into(),
            expires_at: Instant::now() + duration,
        });
    }

    fn notify_planned(&mut self, message: &str) {
        self.set_toast(ToastLevel::Info, message, Duration::from_secs(3));
    }

    /// Copy to the native clipboard with SSH/OSC 52 fallback. Returns an error
    /// string only when neither path succeeded.
    fn copy_to_clipboard(&mut self, text: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(outcome) = self.clipboard_outcome_override.clone() {
            return self.apply_clipboard_outcome(outcome);
        }
        let outcome = clipboard::copy_text(text, self.config.terminal.osc52_max_bytes);
        self.apply_clipboard_outcome(outcome)
    }

    fn cache_clipboard_text(&mut self, text: &str) {
        let limit = self.config.terminal.osc52_max_bytes;
        if limit == 0 {
            return;
        }
        if clipboard::osc52_encoded_len(text) <= limit {
            self.clipboard_cache = text.to_owned();
        }
    }

    fn apply_clipboard_outcome(&mut self, outcome: clipboard::ClipboardOutcome) -> Option<String> {
        match outcome {
            clipboard::ClipboardOutcome::Native => None,
            clipboard::ClipboardOutcome::Osc52(sequence) => {
                self.pending_terminal_output.push(sequence);
                None
            }
            clipboard::ClipboardOutcome::Unavailable(error) => Some(error),
        }
    }

    // ------------------------------------------------------------------
    // LSP, diagnostics, hover, navigation and plugins (Milestone 4)
    // ------------------------------------------------------------------

    fn cancel_pending_lsp(&mut self, predicate: impl Fn(&PendingLspRequest) -> bool) {
        let ids: Vec<u64> = self
            .pending_lsp
            .iter()
            .filter(|(_, request)| predicate(request))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.pending_lsp.remove(&id);
            self.lsp.cancel_request(id);
        }
    }

    fn cancel_pending_lsp_for_path(&mut self, key: &Path) {
        self.cancel_pending_lsp(|request| match request {
            PendingLspRequest::Definition { path_key }
            | PendingLspRequest::Hover { path_key, .. }
            | PendingLspRequest::Completion { path_key, .. }
            | PendingLspRequest::SignatureHelp { path_key, .. }
            | PendingLspRequest::PrepareRename { path_key }
            | PendingLspRequest::Rename { path_key, .. }
            | PendingLspRequest::CodeAction { path_key } => path_key.as_path() == key,
        });
    }

    fn close_hover(&mut self) {
        self.hover = None;
        self.cancel_pending_lsp(|request| matches!(request, PendingLspRequest::Hover { .. }));
    }

    fn close_completion(&mut self) {
        self.completion = None;
        self.cancel_pending_lsp(|request| matches!(request, PendingLspRequest::Completion { .. }));
    }

    fn close_signature(&mut self) {
        self.signature = None;
        self.cancel_pending_lsp(|request| {
            matches!(request, PendingLspRequest::SignatureHelp { .. })
        });
    }

    fn close_rename_prompt(&mut self) {
        self.rename_prompt = None;
        self.cancel_pending_lsp(|request| {
            matches!(request, PendingLspRequest::PrepareRename { .. })
        });
    }

    fn close_code_actions(&mut self) {
        self.code_actions = None;
        self.cancel_pending_lsp(|request| matches!(request, PendingLspRequest::CodeAction { .. }));
    }

    fn close_all_lsp_popups(&mut self) {
        self.close_hover();
        self.close_completion();
        self.close_signature();
        self.close_rename_prompt();
        self.close_code_actions();
    }

    fn active_path_matches(&self, path_key: &Path) -> bool {
        self.active_plugin_context_path()
            .is_some_and(|path| kurode_review::normalize_path_key(&path) == path_key)
    }

    fn active_path_matches_target(&self, target: &Path) -> bool {
        let resolved = if target.is_absolute() {
            target.to_path_buf()
        } else {
            self.workspace_root.join(target)
        };
        let target_key = kurode_review::normalize_path_key(&resolved);
        self.active_tab()
            .and_then(|tab| tab.document.path())
            .is_some_and(|active| kurode_review::normalize_path_key(active) == target_key)
    }

    // ------------------------------------------------------------------
    // LSP phase 2: completion, signature help, rename, code actions
    // ------------------------------------------------------------------

    fn request_completion(&mut self, trigger_character: Option<&str>) {
        self.set_focus(Focus::Editor);
        self.close_hover();
        self.close_completion();
        self.close_code_actions();
        self.close_signature();
        let Some((path, lsp_position, line, col)) = self.cursor_lsp_position() else {
            return;
        };
        self.flush_lsp_change_for_path(&path);
        if let Some(id) = self.lsp.completion(&path, lsp_position, trigger_character) {
            self.pending_lsp.insert(
                id,
                PendingLspRequest::Completion {
                    path_key: kurode_review::normalize_path_key(&path),
                    line,
                    col,
                    trigger_character: trigger_character.map(str::to_owned),
                },
            );
        } else if trigger_character.is_none() {
            self.set_toast(
                ToastLevel::Info,
                "LSP server unavailable for completion",
                Duration::from_secs(2),
            );
        }
    }

    fn refresh_completion_filter(&mut self) {
        let Some(state) = self.completion.as_mut() else {
            return;
        };
        if state.filter.is_empty() {
            state.filtered = (0..state.items.len()).collect();
        } else {
            let candidates: Vec<&str> = state
                .items
                .iter()
                .map(|item| item.filter_text.as_deref().unwrap_or(item.label.as_str()))
                .collect();
            let ranked = kurode_search::fuzzy_rank(&state.filter, &candidates, 200);
            state.filtered = ranked.into_iter().map(|(index, _)| index).collect();
        }
        state.selected = 0;
    }

    fn move_completion_selection(&mut self, delta: i32) {
        let Some(state) = self.completion.as_mut() else {
            return;
        };
        if state.filtered.is_empty() {
            state.selected = 0;
            return;
        }
        let max = state.filtered.len().saturating_sub(1) as i32;
        state.selected = (state.selected as i32 + delta).clamp(0, max) as usize;
    }

    fn accept_completion(&mut self) {
        let Some(state) = self.completion.take() else {
            return;
        };
        self.cancel_pending_lsp(|request| matches!(request, PendingLspRequest::Completion { .. }));
        let Some(item) = state
            .filtered
            .get(state.selected)
            .and_then(|index| state.items.get(*index))
            .cloned()
        else {
            return;
        };
        if !self.active_path_matches(&state.path_key) {
            return;
        }
        let raw_text = item
            .text_edit
            .as_ref()
            .map(|edit| edit.new_text.as_str())
            .or(item.insert_text.as_deref())
            .unwrap_or(item.label.as_str());
        let text = strip_snippet_placeholders(raw_text);
        let mut applied = false;
        if let Some(tab) = self.active_tab_mut() {
            let replacements = if let Some(edit) = item.text_edit.as_ref() {
                let start =
                    lsp_position_to_editor_position(tab.document.buffer(), edit.range.start);
                let end = lsp_position_to_editor_position(tab.document.buffer(), edit.range.end);
                vec![(start, end, text)]
            } else {
                let cursor = tab.document.buffer().cursor();
                vec![(cursor, cursor, text)]
            };
            applied = tab.document.buffer_mut().replace_spans(&replacements);
            if applied {
                tab.invalidate_syntax();
            }
        }
        if applied {
            self.reveal_cursor = true;
            self.sync_peer_tabs_from_active();
        }
    }

    fn handle_completion_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let Some(ch) = altgr_char(&key) {
            if let Some(state) = self.completion.as_mut() {
                state.filter.push(ch);
            }
            self.refresh_completion_filter();
            return;
        }
        if ctrl || alt {
            if let Some(chord) = normalize_key_event(&key) {
                if chord == "Ctrl+Space" {
                    return;
                }
                if self.handle_chord_action(&chord, &key) {
                    self.close_completion();
                    return;
                }
                if !alt
                    && !key.modifiers.contains(KeyModifiers::SHIFT)
                    && matches!(key.code, KeyCode::Char('c' | 'C' | 'x' | 'X' | 'v' | 'V'))
                {
                    self.close_completion();
                    self.handle_editor_key(key);
                    return;
                }
                self.close_completion();
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.close_completion(),
            KeyCode::Up | KeyCode::BackTab => self.move_completion_selection(-1),
            KeyCode::Down | KeyCode::Tab => self.move_completion_selection(1),
            KeyCode::Enter => self.accept_completion(),
            KeyCode::Backspace => {
                if let Some(state) = self.completion.as_mut() {
                    state.filter.pop();
                }
                self.refresh_completion_filter();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::SUPER) => {
                if let Some(state) = self.completion.as_mut() {
                    state.filter.push(ch);
                }
                self.refresh_completion_filter();
            }
            _ => {}
        }
    }

    fn request_signature_help(&mut self, explicit: bool) {
        self.set_focus(Focus::Editor);
        let Some((path, lsp_position, line, _col)) = self.cursor_lsp_position() else {
            return;
        };
        self.flush_lsp_change_for_path(&path);
        self.cancel_pending_lsp(|request| {
            matches!(request, PendingLspRequest::SignatureHelp { .. })
        });
        if let Some(id) = self.lsp.signature_help(&path, lsp_position) {
            self.pending_lsp.insert(
                id,
                PendingLspRequest::SignatureHelp {
                    path_key: kurode_review::normalize_path_key(&path),
                    line,
                },
            );
        } else if explicit {
            self.set_toast(
                ToastLevel::Info,
                "LSP server unavailable for signature help",
                Duration::from_secs(2),
            );
        }
    }

    fn after_editor_char_inserted(&mut self, ch: char) {
        match ch {
            '.' => {
                self.close_signature();
                self.request_completion(Some("."));
            }
            ':' => {
                let double_colon = self.active_tab().is_some_and(|tab| {
                    let cursor = tab.document.cursor();
                    let line = tab.document.buffer().line_text(cursor.line);
                    line.chars()
                        .take(cursor.col)
                        .collect::<String>()
                        .ends_with("::")
                });
                if double_colon {
                    self.close_signature();
                    self.request_completion(Some(":"));
                }
            }
            '(' => {
                self.request_signature_help(false);
            }
            ',' => {
                let active_key = self
                    .active_plugin_context_path()
                    .map(|path| kurode_review::normalize_path_key(&path));
                let current_line = self.active_tab().map(|tab| tab.document.cursor().line);
                if let Some(state) = self.signature.as_mut()
                    && active_key.as_ref() == Some(&state.path_key)
                    && current_line == Some(state.line)
                    && let Some(index) = state.active_parameter
                    && let Some(signature) = state.signatures.get(state.signature_index)
                {
                    let max = signature.parameters.len().saturating_sub(1);
                    state.active_parameter = Some((index + 1).min(max));
                }
                self.request_signature_help(false);
            }
            ')' => self.close_signature(),
            _ => {}
        }
    }

    fn trigger_rename_symbol(&mut self) {
        self.set_focus(Focus::Editor);
        self.close_all_lsp_popups();
        let Some((path, lsp_position, _line, _col)) = self.cursor_lsp_position() else {
            return;
        };
        let original = self
            .active_tab()
            .map(|tab| word_at_cursor(tab.document.buffer(), tab.document.cursor()))
            .unwrap_or_default();
        let path_key = kurode_review::normalize_path_key(&path);
        self.flush_lsp_change_for_path(&path);
        self.rename_prompt = Some(RenameState {
            path_key: path_key.clone(),
            path: path.clone(),
            lsp_position,
            original: original.clone(),
            input: original,
            select_all: true,
            prepare_request: None,
        });
        if let Some(id) = self.lsp.prepare_rename(&path, lsp_position) {
            if let Some(rename) = self.rename_prompt.as_mut() {
                rename.prepare_request = Some(id);
            }
            self.pending_lsp
                .insert(id, PendingLspRequest::PrepareRename { path_key });
        }
    }

    fn handle_rename_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        match key.code {
            KeyCode::Esc => self.close_rename_prompt(),
            KeyCode::Enter => self.submit_rename_symbol(),
            KeyCode::Backspace => {
                if let Some(rename) = self.rename_prompt.as_mut() {
                    if rename.select_all {
                        rename.input.clear();
                        rename.select_all = false;
                    } else {
                        rename.input.pop();
                    }
                }
            }
            KeyCode::Char('a') | KeyCode::Char('A') if ctrl => {
                if let Some(rename) = self.rename_prompt.as_mut() {
                    rename.select_all = true;
                }
            }
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                if let Some(rename) = self.rename_prompt.as_mut() {
                    rename.input.clear();
                    rename.select_all = false;
                }
            }
            KeyCode::Char('v') | KeyCode::Char('V') if ctrl && !alt => {
                if let Ok(text) = self.read_clipboard_text() {
                    let clean = sanitize_single_line_paste(&text);
                    if let Some(rename) = self.rename_prompt.as_mut() {
                        if rename.select_all {
                            rename.input.clear();
                            rename.select_all = false;
                        }
                        rename.input.push_str(&clean);
                    }
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                if let Some(rename) = self.rename_prompt.as_mut() {
                    rename.select_all = false;
                }
            }
            KeyCode::Char(ch)
                if !super_key
                    && ((!ctrl && !alt) || (ctrl && alt && is_altgr_symbol(ch)))
                    && !ch.is_control() =>
            {
                if let Some(rename) = self.rename_prompt.as_mut() {
                    if rename.select_all {
                        rename.input.clear();
                        rename.select_all = false;
                    }
                    if !ch.is_control() {
                        rename.input.push(ch);
                    }
                }
            }
            _ => {}
        }
    }

    fn submit_rename_symbol(&mut self) {
        let Some(rename) = self.rename_prompt.take() else {
            return;
        };
        let new_name = rename.input.trim().to_owned();
        if new_name.is_empty() {
            self.set_toast(
                ToastLevel::Warn,
                "Rename name must not be empty",
                Duration::from_secs(2),
            );
            self.rename_prompt = Some(rename);
            return;
        }
        self.cancel_pending_lsp(|request| {
            matches!(request, PendingLspRequest::PrepareRename { .. })
        });
        self.flush_lsp_change_for_path(&rename.path);
        if let Some(id) = self
            .lsp
            .rename(&rename.path, rename.lsp_position, &new_name)
        {
            self.pending_lsp.insert(
                id,
                PendingLspRequest::Rename {
                    path_key: rename.path_key,
                    new_name,
                },
            );
        } else {
            self.set_toast(
                ToastLevel::Info,
                "LSP server unavailable for rename",
                Duration::from_secs(2),
            );
        }
    }

    fn request_code_actions(&mut self, explicit: bool) {
        self.set_focus(Focus::Editor);
        self.close_all_lsp_popups();
        let Some((path, range)) = (|| {
            let tab = self.active_tab()?;
            let path = tab.document.path()?.to_path_buf();
            let buffer = tab.document.buffer();
            let range = if let Some(selection) = buffer.selection() {
                LspRange {
                    start: editor_position_to_lsp_position(buffer, selection.start),
                    end: editor_position_to_lsp_position(buffer, selection.end),
                }
            } else {
                let position = editor_position_to_lsp_position(buffer, buffer.cursor());
                LspRange {
                    start: position,
                    end: position,
                }
            };
            Some((path, range))
        })() else {
            return;
        };
        let path_key = kurode_review::normalize_path_key(&path);
        let diagnostics: Vec<LspDiagnostic> = self
            .diagnostics
            .get(&path_key)
            .map(|stored| {
                stored
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| ranges_overlap(diagnostic.range, range))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        self.flush_lsp_change_for_path(&path);
        if let Some(id) = self.lsp.code_actions(&path, range, &diagnostics) {
            self.pending_lsp
                .insert(id, PendingLspRequest::CodeAction { path_key });
        } else if explicit {
            self.set_toast(
                ToastLevel::Info,
                "LSP server unavailable for code actions",
                Duration::from_secs(2),
            );
        }
    }

    fn handle_code_action_key(&mut self, key: KeyEvent) {
        let len = self
            .code_actions
            .as_ref()
            .map(|state| state.actions.len())
            .unwrap_or(0);
        match key.code {
            KeyCode::Esc => self.close_code_actions(),
            KeyCode::Up | KeyCode::Char('k') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(state) = self.code_actions.as_mut()
                    && len > 0
                {
                    state.selected = state.selected.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j')
                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                if let Some(state) = self.code_actions.as_mut()
                    && len > 0
                {
                    state.selected = (state.selected + 1).min(len - 1);
                }
            }
            KeyCode::Home => {
                if let Some(state) = self.code_actions.as_mut() {
                    state.selected = 0;
                }
            }
            KeyCode::End => {
                if let Some(state) = self.code_actions.as_mut() {
                    state.selected = len.saturating_sub(1);
                }
            }
            KeyCode::Enter => self.apply_selected_code_action(),
            _ => {}
        }
    }

    fn apply_selected_code_action(&mut self) {
        let Some(state) = self.code_actions.take() else {
            return;
        };
        let Some(action) = state.actions.get(state.selected).cloned() else {
            return;
        };
        if let Some(edit) = action.edit.as_ref() {
            match self.apply_workspace_edit(edit) {
                Ok((files, edits)) if edits > 0 => {
                    self.set_toast(
                        ToastLevel::Info,
                        format!(
                            "Applied: {} ({edits} edit(s) in {files} file(s))",
                            action.title
                        ),
                        Duration::from_secs(3),
                    );
                }
                Ok(_) => {
                    self.set_toast(
                        ToastLevel::Info,
                        format!("No changes from: {}", action.title),
                        Duration::from_secs(2),
                    );
                }
                Err(error) => {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("Code action failed: {error}"),
                        Duration::from_secs(4),
                    );
                }
            }
        } else if let Some(command) = action.command {
            self.set_toast(
                ToastLevel::Info,
                format!(
                    "Code action '{}' requires unsupported command '{}'",
                    action.title, command
                ),
                Duration::from_secs(3),
            );
        } else {
            self.set_toast(
                ToastLevel::Info,
                "Code action has no edit to apply",
                Duration::from_secs(2),
            );
        }
    }

    fn resolve_edit_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace_root.join(path)
        }
    }

    fn workspace_contains_path(&self, path: &Path) -> bool {
        let target = self.resolve_edit_path(path);
        let root_lex = kurode_review::normalize_path_key(&self.workspace_root);
        let path_lex = kurode_review::normalize_path_key(&target);
        let root_real = std::fs::canonicalize(&self.workspace_root)
            .ok()
            .map(|path| kurode_review::normalize_path_key(&path));
        let path_real = canonicalize_existing_or_parent(&target);
        match (root_real, path_real) {
            (Some(root), Some(real)) => real.starts_with(&root),
            _ => path_lex.starts_with(&root_lex),
        }
    }

    /// Apply a `WorkspaceEdit` per file. All targets are validated (workspace
    /// containment, document version) and unopened files are prepared before
    /// anything is mutated. Disk writes are committed with rollback so a
    /// failure never leaves a half-applied workspace edit. Open tabs are edited
    /// as a single undoable step each; unopened files are written back
    /// preserving their line endings.
    fn apply_workspace_edit(&mut self, edit: &WorkspaceEdit) -> Result<(usize, usize), String> {
        struct DiskPlan {
            path: PathBuf,
            document: Document,
            replacements: Vec<(Position, Position, String)>,
            count: usize,
            original: Vec<u8>,
        }
        let mut disk_plans: Vec<DiskPlan> = Vec::new();
        for document_edit in &edit.edits {
            if document_edit.edits.is_empty() {
                continue;
            }
            let target = self.resolve_edit_path(&document_edit.path);
            if !self.workspace_contains_path(&target) {
                return Err(format!(
                    "Refusing to edit a file outside the workspace: {}",
                    document_edit.path.display()
                ));
            }
            let open = self
                .tabs
                .iter()
                .chain(self.secondary_tabs.iter())
                .any(|tab| {
                    tab.document
                        .path()
                        .is_some_and(|path| paths_match(path, &target))
                });
            // Flush the debounced didChange before comparing versions so an
            // edit computed against an older document version is rejected
            // instead of being applied at stale coordinates.
            self.flush_lsp_change_for_path(&target);
            if let Some(version) = document_edit.version
                && let Some(actual) = self.lsp.document_version(&target)
                && i64::from(actual) != version
            {
                return Err(format!(
                    "Refusing stale edit for {} (version {} != {})",
                    document_edit.path.display(),
                    version,
                    actual
                ));
            }
            if open {
                continue;
            }
            let document = Document::open(&target)
                .map_err(|error| format!("{}: {error}", document_edit.path.display()))?;
            let original = std::fs::read(&target)
                .map_err(|error| format!("{}: {error}", document_edit.path.display()))?;
            let replacements =
                build_workspace_replacements(document.buffer(), &document_edit.edits);
            let count = replacements.len();
            disk_plans.push(DiskPlan {
                path: target,
                document,
                replacements,
                count,
                original,
            });
        }

        let mut applied_paths: BTreeMap<PathBuf, ()> = BTreeMap::new();
        let mut applied_edits = 0usize;
        let mut written: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        for mut plan in disk_plans {
            if !plan.document.buffer_mut().replace_spans(&plan.replacements) {
                continue;
            }
            let path = plan.path.clone();
            written.push((path.clone(), plan.original));
            if let Err(error) = plan.document.save() {
                let mut rollback_errors = Vec::new();
                for (written_path, original) in written.into_iter().rev() {
                    if std::fs::read(&written_path).ok().as_deref() == Some(original.as_slice()) {
                        continue;
                    }
                    if let Err(rollback_error) = std::fs::write(&written_path, &original) {
                        rollback_errors
                            .push(format!("{}: {rollback_error}", written_path.display()));
                    }
                }
                let mut message = format!("{}: {error}", plan.path.display());
                if !rollback_errors.is_empty() {
                    message.push_str(&format!(
                        " (rollback failed for {})",
                        rollback_errors.join(", ")
                    ));
                } else {
                    message.push_str(" (previous writes rolled back)");
                }
                return Err(message);
            }
            applied_edits += plan.count;
            applied_paths.insert(kurode_review::normalize_path_key(&path), ());
        }

        let mut modified_open: BTreeMap<PathBuf, (PathBuf, String)> = BTreeMap::new();
        for document_edit in &edit.edits {
            if document_edit.edits.is_empty() {
                continue;
            }
            let target = self.resolve_edit_path(&document_edit.path);
            let active_group = self.active_group_index();
            let mut chosen: Option<(usize, usize)> = None;
            if let Some(index) = self.group_active_tab(active_group) {
                let matches = if active_group == 1 {
                    self.secondary_tabs.get(index).is_some_and(|tab| {
                        tab.document
                            .path()
                            .is_some_and(|path| paths_match(path, &target))
                    })
                } else {
                    self.tabs.get(index).is_some_and(|tab| {
                        tab.document
                            .path()
                            .is_some_and(|path| paths_match(path, &target))
                    })
                };
                if matches {
                    chosen = Some((active_group, index));
                }
            }
            if chosen.is_none() {
                chosen = self
                    .tabs
                    .iter()
                    .position(|tab| {
                        tab.document
                            .path()
                            .is_some_and(|path| paths_match(path, &target))
                    })
                    .map(|index| (0, index));
            }
            if chosen.is_none() {
                chosen = self
                    .secondary_tabs
                    .iter()
                    .position(|tab| {
                        tab.document
                            .path()
                            .is_some_and(|path| paths_match(path, &target))
                    })
                    .map(|index| (1, index));
            }
            let Some((group, index)) = chosen else {
                continue;
            };
            let mut peer_sync = None;
            {
                let tab = if group == 1 {
                    self.secondary_tabs.get_mut(index)
                } else {
                    self.tabs.get_mut(index)
                };
                if let Some(tab) = tab {
                    let replacements =
                        build_workspace_replacements(tab.document.buffer(), &document_edit.edits);
                    let count = replacements.len();
                    if tab.document.buffer_mut().replace_spans(&replacements) {
                        tab.invalidate_syntax();
                        applied_edits += count;
                        if let Some(path) = tab.document.path() {
                            let key = kurode_review::normalize_path_key(path);
                            applied_paths.insert(key.clone(), ());
                            modified_open.insert(key, (path.to_path_buf(), tab.document.text()));
                        }
                        peer_sync = Some((
                            target.clone(),
                            tab.document.text(),
                            tab.document.line_ending(),
                            tab.document.is_dirty(),
                        ));
                    }
                }
            }
            // Mirror the edit into peer split panes through the shared sync
            // path rather than applying replace_spans a second time, so the
            // same edit never pushes a duplicate undo entry.
            if let Some((target, text, line_ending, dirty)) = peer_sync {
                for (other_index, other) in self.tabs.iter_mut().enumerate() {
                    if group == 0 && other_index == index {
                        continue;
                    }
                    if other
                        .document
                        .path()
                        .is_some_and(|path| paths_match(path, &target))
                    {
                        other.document.sync_from_parts(&text, line_ending, dirty);
                        other.invalidate_syntax();
                    }
                }
                for (other_index, other) in self.secondary_tabs.iter_mut().enumerate() {
                    if group == 1 && other_index == index {
                        continue;
                    }
                    if other
                        .document
                        .path()
                        .is_some_and(|path| paths_match(path, &target))
                    {
                        other.document.sync_from_parts(&text, line_ending, dirty);
                        other.invalidate_syntax();
                    }
                }
            }
        }
        for (_key, (path, text)) in modified_open {
            self.sync_lsp_changed(&path, &text);
        }
        if applied_edits > 0 {
            self.reveal_cursor = true;
        }
        Ok((applied_paths.len(), applied_edits))
    }

    pub fn pending_lsp_sync_at(&self) -> Option<Instant> {
        self.pending_lsp_sync.values().map(|(_, at)| *at).min()
    }

    pub fn flush_due_lsp_changes(&mut self) {
        let now = Instant::now();
        let due: Vec<PathBuf> = self
            .pending_lsp_sync
            .iter()
            .filter(|(_, (_, at))| *at <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            self.flush_lsp_change_for_key(&key);
        }
    }

    pub fn flush_all_lsp_changes(&mut self) {
        let keys: Vec<PathBuf> = self.pending_lsp_sync.keys().cloned().collect();
        for key in keys {
            self.flush_lsp_change_for_key(&key);
        }
    }

    fn flush_lsp_change_for_path(&mut self, path: &Path) {
        let key = kurode_review::normalize_path_key(path);
        self.flush_lsp_change_for_key(&key);
    }

    fn flush_lsp_change_for_key(&mut self, key: &Path) {
        let Some((path, _)) = self.pending_lsp_sync.remove(key) else {
            return;
        };
        let text = self
            .active_tab()
            .filter(|tab| {
                tab.document
                    .path()
                    .is_some_and(|existing| paths_match(existing, &path))
            })
            .or_else(|| {
                self.tabs
                    .iter()
                    .chain(self.secondary_tabs.iter())
                    .find(|tab| {
                        tab.document
                            .path()
                            .is_some_and(|existing| paths_match(existing, &path))
                    })
            })
            .map(|tab| tab.document.text());
        if let Some(text) = text
            && self.lsp.supports_path(&path)
        {
            self.lsp.document_changed(&path, &text);
        }
    }

    fn sync_lsp_changed(&mut self, path: &Path, text: &str) {
        let key = kurode_review::normalize_path_key(path);
        self.pending_lsp_sync.remove(&key);
        if self.lsp.supports_path(path) {
            self.lsp.document_changed(path, text);
        }
    }

    fn sync_active_document_to_lsp(&mut self) {
        const LSP_CHANGE_DEBOUNCE: Duration = Duration::from_millis(180);
        let Some(path) = self
            .active_tab()
            .and_then(|tab| tab.document.path().map(PathBuf::from))
        else {
            return;
        };
        if self.lsp.supports_path(&path) {
            let key = kurode_review::normalize_path_key(&path);
            self.pending_lsp_sync
                .insert(key, (path, Instant::now() + LSP_CHANGE_DEBOUNCE));
        }
    }

    fn active_plugin_context_path(&self) -> Option<PathBuf> {
        self.active_tab()
            .and_then(|tab| tab.document.path().map(PathBuf::from))
    }

    fn plugin_context(&self) -> PluginContext {
        self.plugin_context_for_path(None)
    }

    fn plugin_context_for_path(&self, target_path: Option<&Path>) -> PluginContext {
        let mut context = PluginContext::default();
        let active = self.active_tab();
        let matched_tab = match target_path {
            Some(path) => active
                .filter(|tab| {
                    tab.document
                        .path()
                        .is_some_and(|existing| paths_match(existing, path))
                })
                .or_else(|| {
                    self.tabs
                        .iter()
                        .chain(self.secondary_tabs.iter())
                        .find(|tab| {
                            tab.document
                                .path()
                                .is_some_and(|existing| paths_match(existing, path))
                        })
                }),
            None => active,
        };
        let resolved_path = target_path
            .map(Path::to_path_buf)
            .or_else(|| matched_tab.and_then(|tab| tab.document.path().map(PathBuf::from)));

        if let Some(tab) = matched_tab {
            context.text = tab.document.text();
        }
        if let Some(path) = resolved_path.as_deref() {
            context.path = Some(lexical_relative_display(&self.workspace_root, path));
            let key = kurode_review::normalize_path_key(path);
            if let Some(stored) = self.diagnostics.get(&key) {
                let buffer = matched_tab.map(|tab| tab.document.buffer());
                context.diagnostics = stored
                    .diagnostics
                    .iter()
                    .map(|diagnostic| {
                        let start_line = diagnostic.range.start.line as usize;
                        let end_line = diagnostic.range.end.line as usize;
                        let (column, end_column) = if let Some(buffer) = buffer {
                            let start_text = buffer.line_text(start_line);
                            let end_text = buffer.line_text(end_line);
                            (
                                utf16_col_to_char_col(
                                    &start_text,
                                    diagnostic.range.start.character,
                                ) + 1,
                                utf16_col_to_char_col(&end_text, diagnostic.range.end.character)
                                    + 1,
                            )
                        } else {
                            (
                                diagnostic.range.start.character as usize + 1,
                                diagnostic.range.end.character as usize + 1,
                            )
                        };
                        PluginDiagnostic {
                            line: start_line + 1,
                            column,
                            end_line: end_line + 1,
                            end_column,
                            severity: diagnostic.severity.as_lua_str().to_owned(),
                            message: diagnostic.message.clone(),
                            source: diagnostic.source.clone(),
                        }
                    })
                    .collect();
            }
        }
        let is_active_target = match (
            resolved_path.as_deref(),
            active.and_then(|t| t.document.path()),
        ) {
            (Some(target), Some(active_path)) => paths_match(target, active_path),
            (None, None) => true,
            _ => false,
        };
        if is_active_target
            && let Some(tab) = active
            && let Some(selection) = tab.document.buffer().selection()
        {
            let buffer = tab.document.buffer();
            context.selection = Some(PluginSelection {
                text: buffer.selected_text().unwrap_or_default(),
                start_line: selection.start.line + 1,
                start_col: selection.start.col + 1,
                end_line: selection.end.line + 1,
                end_col: selection.end.col + 1,
            });
        }
        if let Some(id) = self.active_terminal
            && let Some(session) = self.terminals.session(id)
        {
            context.active_pty = Some(PluginPty {
                id,
                name: session.name().to_owned(),
            });
        }
        context
    }

    fn apply_plugin_outcome(&mut self, outcome: PluginRunOutcome) {
        if !outcome.warnings.is_empty() {
            self.set_toast(
                ToastLevel::Warn,
                outcome.warnings.join(" | "),
                Duration::from_secs(5),
            );
        }
        for effect in outcome.effects {
            match effect {
                PluginEffect::Notify { level, message } => {
                    let level = match level {
                        PluginNotifyLevel::Info => ToastLevel::Info,
                        PluginNotifyLevel::Warn => ToastLevel::Warn,
                        PluginNotifyLevel::Error => ToastLevel::Error,
                    };
                    self.set_toast(level, message, Duration::from_secs(3));
                }
                PluginEffect::PtySend { id, text, submit } => {
                    if !self.terminals.contains(id) {
                        self.set_toast(
                            ToastLevel::Warn,
                            format!("Plugin tried to send to missing terminal #{id}"),
                            Duration::from_secs(3),
                        );
                        continue;
                    }
                    let _ = self.terminals.scroll_to_bottom(id);
                    match self.terminals.paste(id, &text) {
                        Ok(()) => {
                            if submit {
                                let _ = self.terminals.write(id, b"\r");
                            }
                        }
                        Err(error) => {
                            self.set_toast(
                                ToastLevel::Warn,
                                format!("Plugin terminal send failed: {error}"),
                                Duration::from_secs(4),
                            );
                        }
                    }
                }
            }
        }
    }

    fn dispatch_plugin_event(&mut self, event: PluginEvent) {
        self.dispatch_plugin_event_for_path(event, None);
    }

    fn dispatch_plugin_event_for_path(&mut self, event: PluginEvent, path: Option<&Path>) {
        if !self.plugins.has_hooks_for(event) {
            return;
        }
        let context = self.plugin_context_for_path(path);
        let outcome = self.plugins.dispatch_event(event, &context);
        self.apply_plugin_outcome(outcome);
    }

    fn run_plugin_command(&mut self, id: &str) {
        let context = self.plugin_context();
        let outcome = self.plugins.invoke_command(id, &context);
        self.apply_plugin_outcome(outcome);
    }

    fn rebuild_plugin_keybindings(&mut self) {
        self.plugin_keybindings.clear();
        for command in self.plugins.commands() {
            if let Some(chord) = command.keybinding.as_deref().and_then(normalize_chord_spec) {
                self.plugin_keybindings.entry(chord).or_insert(command.id);
            }
        }
    }

    fn after_plugin_reload(&mut self, mut outcome: PluginLoadOutcome, success_label: &str) {
        let effects = std::mem::take(&mut outcome.effects);
        self.rebuild_plugin_keybindings();
        if self.palette.is_some() {
            self.refresh_palette_items();
        }
        if !outcome.warnings.is_empty() {
            self.set_toast(
                ToastLevel::Warn,
                outcome.warnings.join(" | "),
                Duration::from_secs(5),
            );
        } else if outcome.untrusted_workspace_plugins > 0 {
            self.set_toast(
                ToastLevel::Warn,
                format!(
                    "Workspace plugins are untrusted ({} pending) — run 'Plugins: Trust Workspace Plugins'",
                    outcome.untrusted_workspace_plugins
                ),
                Duration::from_secs(5),
            );
        } else {
            let failed = if outcome.failed > 0 {
                format!(", {} failed", outcome.failed)
            } else {
                String::new()
            };
            self.set_toast(
                ToastLevel::Info,
                format!("{success_label}: {} loaded{failed}", outcome.loaded),
                Duration::from_secs(3),
            );
        }
        if !effects.is_empty() {
            self.apply_plugin_outcome(PluginRunOutcome {
                effects,
                warnings: Vec::new(),
            });
        }
    }

    pub fn handle_lsp_event(&mut self, event: LspEvent) {
        self.lsp.apply_event(&event);
        if let Some(request_id) = event.request_id() {
            self.lsp.complete_request(request_id);
        }
        match event {
            LspEvent::ServerState { state, .. } => {
                if state == LspServerState::Offline {
                    self.cancel_pending_lsp(|_| true);
                }
            }
            LspEvent::Diagnostics { path, diagnostics } => {
                let key = kurode_review::normalize_path_key(&path);
                if diagnostics.is_empty() {
                    self.diagnostics.remove(&key);
                } else {
                    let relative = lexical_relative_display(&self.workspace_root, &path);
                    self.diagnostics.insert(
                        key,
                        StoredDiagnostics {
                            path: path.clone(),
                            relative,
                            diagnostics,
                        },
                    );
                }
                self.rebuild_problem_items();
                self.dispatch_plugin_event_for_path(PluginEvent::Diagnostics, Some(&path));
            }
            LspEvent::DefinitionResult {
                request_id,
                locations,
            } => {
                if !matches!(
                    self.pending_lsp.remove(&request_id),
                    Some(PendingLspRequest::Definition { .. })
                ) {
                    return;
                }
                if let Some(location) = locations.into_iter().next() {
                    self.jump_to_definition(location);
                } else {
                    self.set_toast(
                        ToastLevel::Info,
                        "No definition found",
                        Duration::from_secs(2),
                    );
                }
            }
            LspEvent::HoverResult { request_id, hover } => {
                let Some(PendingLspRequest::Hover {
                    path_key,
                    line,
                    col,
                }) = self.pending_lsp.remove(&request_id)
                else {
                    return;
                };
                if !self.active_path_matches(&path_key) {
                    return;
                }
                let Some(cursor) = self.active_tab().map(|tab| tab.document.cursor()) else {
                    return;
                };
                if cursor.line != line || cursor.col != col {
                    return;
                }
                match hover {
                    Some(LspHover { contents, .. }) => {
                        self.hover = Some(HoverState {
                            path_key,
                            text: contents,
                        });
                    }
                    None => self.hover = None,
                }
            }
            LspEvent::CompletionResult { request_id, result } => {
                let Some(PendingLspRequest::Completion {
                    path_key,
                    line,
                    col,
                    trigger_character,
                }) = self.pending_lsp.remove(&request_id)
                else {
                    return;
                };
                if !self.active_path_matches(&path_key) {
                    return;
                }
                let Some(cursor) = self.active_tab().map(|tab| tab.document.cursor()) else {
                    return;
                };
                if cursor.line != line || cursor.col != col {
                    return;
                }
                if result.items.is_empty() {
                    if trigger_character.is_none() {
                        self.set_toast(
                            ToastLevel::Info,
                            "No completions available",
                            Duration::from_secs(2),
                        );
                    }
                    return;
                }
                let selected = result
                    .items
                    .iter()
                    .position(|item| item.preselect)
                    .unwrap_or(0);
                let filtered = (0..result.items.len()).collect();
                self.completion = Some(CompletionState {
                    path_key,
                    items: result.items,
                    filtered,
                    selected,
                    filter: String::new(),
                });
            }
            LspEvent::SignatureHelpResult { request_id, help } => {
                let Some(PendingLspRequest::SignatureHelp { path_key, line, .. }) =
                    self.pending_lsp.remove(&request_id)
                else {
                    return;
                };
                if !self.active_path_matches(&path_key) {
                    return;
                }
                let Some(cursor) = self.active_tab().map(|tab| tab.document.cursor()) else {
                    return;
                };
                if cursor.line != line {
                    return;
                }
                match help {
                    Some(help) => {
                        let signature_index = help
                            .active_signature
                            .min(help.signatures.len().saturating_sub(1));
                        self.signature = Some(SignatureState {
                            path_key,
                            line,
                            signatures: help.signatures,
                            signature_index,
                            active_parameter: help.active_parameter,
                        });
                    }
                    None => {
                        if self
                            .signature
                            .as_ref()
                            .is_some_and(|state| state.path_key == path_key && state.line == line)
                        {
                            self.signature = None;
                        }
                    }
                }
            }
            LspEvent::PrepareRenameResult { request_id, result } => {
                let Some(PendingLspRequest::PrepareRename { path_key }) =
                    self.pending_lsp.remove(&request_id)
                else {
                    return;
                };
                if let Some(rename) = self.rename_prompt.as_mut()
                    && rename.path_key == path_key
                    && rename.prepare_request == Some(request_id)
                {
                    rename.prepare_request = None;
                    if let Some(placeholder) = result.and_then(|prepared| prepared.placeholder)
                        && rename.select_all
                        && rename.input == rename.original
                    {
                        rename.original = placeholder.clone();
                        rename.input = placeholder;
                    }
                }
            }
            LspEvent::RenameResult { request_id, edit } => {
                let Some(PendingLspRequest::Rename { new_name, .. }) =
                    self.pending_lsp.remove(&request_id)
                else {
                    return;
                };
                let Some(edit) = edit.filter(|edit| edit.edit_count() > 0) else {
                    self.set_toast(
                        ToastLevel::Info,
                        "Rename produced no edits",
                        Duration::from_secs(2),
                    );
                    return;
                };
                match self.apply_workspace_edit(&edit) {
                    Ok((files, edits)) if edits > 0 => {
                        self.set_toast(
                            ToastLevel::Info,
                            format!("Renamed to {new_name} ({edits} edit(s) in {files} file(s))"),
                            Duration::from_secs(3),
                        );
                    }
                    Ok(_) => {
                        self.set_toast(
                            ToastLevel::Info,
                            "Rename produced no changes",
                            Duration::from_secs(2),
                        );
                    }
                    Err(error) => {
                        self.set_toast(
                            ToastLevel::Warn,
                            format!("Rename failed: {error}"),
                            Duration::from_secs(4),
                        );
                    }
                }
            }
            LspEvent::CodeActionResult {
                request_id,
                actions,
            } => {
                let Some(PendingLspRequest::CodeAction { path_key }) =
                    self.pending_lsp.remove(&request_id)
                else {
                    return;
                };
                if !self.active_path_matches(&path_key) {
                    return;
                }
                if actions.is_empty() {
                    self.set_toast(
                        ToastLevel::Info,
                        "No code actions available",
                        Duration::from_secs(2),
                    );
                    return;
                }
                self.code_actions = Some(CodeActionState {
                    path_key,
                    actions,
                    selected: 0,
                });
            }
            LspEvent::RequestError {
                request_id,
                message,
            } => match self.pending_lsp.remove(&request_id) {
                None => {}
                Some(PendingLspRequest::PrepareRename { path_key }) => {
                    if let Some(rename) = self.rename_prompt.as_mut()
                        && rename.path_key == path_key
                    {
                        rename.prepare_request = None;
                    }
                }
                Some(PendingLspRequest::Completion { .. })
                | Some(PendingLspRequest::SignatureHelp { .. }) => {}
                Some(PendingLspRequest::Rename { .. }) => {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("Rename failed: {message}"),
                        Duration::from_secs(4),
                    );
                }
                Some(PendingLspRequest::CodeAction { .. }) => {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("Code actions failed: {message}"),
                        Duration::from_secs(4),
                    );
                }
                Some(_) => {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("LSP request failed: {message}"),
                        Duration::from_secs(4),
                    );
                }
            },
        }
    }

    fn rebuild_problem_items(&mut self) {
        let mut items = Vec::new();
        for stored in self.diagnostics.values() {
            for diagnostic in &stored.diagnostics {
                items.push(ProblemItemState {
                    path: stored.path.clone(),
                    relative: stored.relative.clone(),
                    line: diagnostic.range.start.line,
                    character: diagnostic.range.start.character,
                    severity: diagnostic.severity,
                    message: diagnostic.message.clone(),
                    source: diagnostic.source.clone(),
                });
            }
        }
        items.sort_by(|a, b| {
            a.relative
                .cmp(&b.relative)
                .then(a.line.cmp(&b.line))
                .then(a.character.cmp(&b.character))
                .then(a.severity.cmp(&b.severity))
        });
        self.problem_items = items;
        if self.problem_items.is_empty() {
            self.problems_selected = 0;
        } else {
            self.problems_selected = self
                .problems_selected
                .min(self.problem_items.len().saturating_sub(1));
        }
    }

    fn diagnostic_counts_for_path(&self, path: Option<&Path>) -> DiagnosticCounts {
        let mut counts = DiagnosticCounts::default();
        let Some(path) = path else {
            return counts;
        };
        let key = kurode_review::normalize_path_key(path);
        let Some(stored) = self.diagnostics.get(&key) else {
            return counts;
        };
        for diagnostic in &stored.diagnostics {
            match diagnostic.severity {
                LspSeverity::Error => counts.errors += 1,
                LspSeverity::Warning => counts.warnings += 1,
                LspSeverity::Information | LspSeverity::Hint => counts.infos += 1,
            }
        }
        counts
    }

    fn workspace_diagnostic_counts(&self) -> DiagnosticCounts {
        let mut counts = DiagnosticCounts::default();
        for stored in self.diagnostics.values() {
            for diagnostic in &stored.diagnostics {
                match diagnostic.severity {
                    LspSeverity::Error => counts.errors += 1,
                    LspSeverity::Warning => counts.warnings += 1,
                    LspSeverity::Information | LspSeverity::Hint => counts.infos += 1,
                }
            }
        }
        counts
    }

    fn ui_diagnostics_for_path(&self, path: Option<&Path>) -> Vec<DiagnosticView> {
        let Some(path) = path else {
            return Vec::new();
        };
        let key = kurode_review::normalize_path_key(path);
        let Some(stored) = self.diagnostics.get(&key) else {
            return Vec::new();
        };
        stored
            .diagnostics
            .iter()
            .map(|diagnostic| DiagnosticView {
                line: diagnostic.range.start.line as usize,
                severity: ui_diagnostic_severity(diagnostic.severity),
                message: diagnostic.message.clone(),
                source: diagnostic.source.clone(),
            })
            .collect()
    }

    fn current_navigation_location(&self) -> Option<NavigationLocation> {
        let tab = self.active_tab()?;
        let path = tab.document.path()?.to_path_buf();
        let cursor = tab.document.cursor();
        Some(NavigationLocation {
            path,
            line: cursor.line,
            col: cursor.col,
        })
    }

    fn cursor_lsp_position(&self) -> Option<(PathBuf, LspPosition, usize, usize)> {
        let tab = self.active_tab()?;
        let path = tab.document.path()?.to_path_buf();
        let cursor = tab.document.cursor();
        let line_text = tab.document.buffer().line_text(cursor.line);
        let character = char_col_to_utf16_col(&line_text, cursor.col);
        Some((
            path,
            LspPosition {
                line: cursor.line as u32,
                character,
            },
            cursor.line,
            cursor.col,
        ))
    }

    fn request_definition_at(&mut self, position: Option<Position>) {
        self.close_hover();
        let Some((path, lsp_position)) = (|| {
            let tab = self.active_tab()?;
            let path = tab.document.path()?.to_path_buf();
            let position = position.unwrap_or_else(|| tab.document.cursor());
            let last_line = tab.document.line_count().saturating_sub(1);
            let line = position.line.min(last_line);
            let line_text = tab.document.buffer().line_text(line);
            let character = char_col_to_utf16_col(&line_text, position.col);
            Some((
                path,
                LspPosition {
                    line: line as u32,
                    character,
                },
            ))
        })() else {
            return;
        };
        let path_key = kurode_review::normalize_path_key(&path);
        if let Some(id) = {
            self.flush_lsp_change_for_path(&path);
            self.lsp.definition(&path, lsp_position)
        } {
            self.pending_lsp
                .insert(id, PendingLspRequest::Definition { path_key });
        } else {
            self.set_toast(
                ToastLevel::Info,
                "LSP server unavailable for definition",
                Duration::from_secs(2),
            );
        }
    }

    fn request_hover_at_cursor(&mut self) {
        self.set_focus(Focus::Editor);
        self.close_hover();
        let Some((path, lsp_position, line, col)) = self.cursor_lsp_position() else {
            return;
        };
        if let Some(id) = {
            self.flush_lsp_change_for_path(&path);
            self.lsp.hover(&path, lsp_position)
        } {
            self.pending_lsp.insert(
                id,
                PendingLspRequest::Hover {
                    path_key: kurode_review::normalize_path_key(&path),
                    line,
                    col,
                },
            );
        } else {
            self.set_toast(
                ToastLevel::Info,
                "LSP server unavailable for hover",
                Duration::from_secs(2),
            );
        }
    }

    fn move_cursor_to_lsp_position(&mut self, position: LspPosition) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let last_line = tab.document.line_count().saturating_sub(1);
        let line = (position.line as usize).min(last_line);
        let line_text = tab.document.buffer().line_text(line);
        let col = utf16_col_to_char_col(&line_text, position.character);
        tab.document
            .buffer_mut()
            .set_cursor(Position::new(line, col), false);
        self.reveal_cursor = true;
        self.set_focus(Focus::Editor);
        self.close_hover();
    }

    fn clear_closed_path_state(&mut self, path: &Path) {
        self.clear_review_state_for_path(path);
        let key = kurode_review::normalize_path_key(path);
        self.pending_lsp_sync.remove(&key);
        self.lsp.document_closed(path);
        if self.diagnostics.remove(&key).is_some() {
            self.rebuild_problem_items();
        }
        self.cancel_pending_lsp_for_path(&key);
        self.syntax_inflight
            .retain(|(inflight, _, _)| *inflight != key);
        self.syntax_failed.retain(|(failed, _, _)| *failed != key);
    }

    fn jump_to_definition(&mut self, location: LspLocation) {
        let target_key = kurode_review::normalize_path_key(&location.path);
        if let Some(current) = self.current_navigation_location() {
            let same_place = kurode_review::normalize_path_key(&current.path) == target_key
                && current.line == location.range.start.line as usize;
            if !same_place {
                push_navigation(&mut self.navigation_back, current);
            }
        }
        self.navigation_forward.clear();
        self.open_file(&location.path);
        let landed = self
            .active_plugin_context_path()
            .is_some_and(|path| kurode_review::normalize_path_key(&path) == target_key);
        if landed {
            self.move_cursor_to_lsp_position(location.range.start);
        }
    }

    fn navigate_through_history(&mut self, backward: bool) {
        let target = if backward {
            self.navigation_back.pop()
        } else {
            self.navigation_forward.pop()
        };
        let Some(target) = target else {
            return;
        };
        if let Some(current) = self.current_navigation_location() {
            if backward {
                push_navigation(&mut self.navigation_forward, current);
            } else {
                push_navigation(&mut self.navigation_back, current);
            }
        }
        self.open_file(&target.path);
        let landed = self.active_plugin_context_path().is_some_and(|path| {
            kurode_review::normalize_path_key(&path)
                == kurode_review::normalize_path_key(&target.path)
        });
        if landed {
            self.reveal_cursor = true;
            if let Some(tab) = self.active_tab_mut() {
                let last_line = tab.document.line_count().saturating_sub(1);
                let line = target.line.min(last_line);
                let max_col = tab.document.buffer().line_len(line);
                tab.document
                    .buffer_mut()
                    .set_cursor(Position::new(line, target.col.min(max_col)), false);
            }
            self.set_focus(Focus::Editor);
            self.close_hover();
        }
    }

    fn problems_panel_visible(&self) -> bool {
        self.ui.layout_state.bottom_panel_open && self.current_layout().bottom_panel.is_some()
    }

    fn focus_bottom_panel_if_visible(&mut self) -> bool {
        if !self.problems_panel_visible() {
            return false;
        }
        if self.ui.layout_state.bottom_panel_tab != BottomPanelTab::Problems {
            self.problems_focused = false;
            return true;
        }
        self.set_focus(Focus::Editor);
        self.close_find();
        self.problems_focused = true;
        if self.problem_items.is_empty() {
            self.problems_selected = 0;
        } else {
            self.problems_selected = self
                .problems_selected
                .min(self.problem_items.len().saturating_sub(1));
        }
        true
    }

    fn bottom_panel_unavailable_toast(&mut self) {
        let message = if self.ui.layout_state.dock_maximized {
            "Bottom panel is hidden while the AI Dock is maximized"
        } else {
            "Bottom panel requires a larger window"
        };
        self.set_toast(ToastLevel::Warn, message, Duration::from_secs(3));
    }

    fn toggle_problems_action(&mut self) {
        let showing_problems = self.ui.layout_state.bottom_panel_open
            && self.ui.layout_state.bottom_panel_tab == BottomPanelTab::Problems;
        if showing_problems {
            self.ui.layout_state.set_bottom_panel_open(false);
            self.problems_focused = false;
            self.schedule_pty_resize();
            return;
        }
        self.ui.layout_state.set_bottom_panel_open(true);
        self.ui
            .layout_state
            .set_bottom_panel_tab(BottomPanelTab::Problems);
        self.schedule_pty_resize();
        if !self.focus_bottom_panel_if_visible() {
            self.bottom_panel_unavailable_toast();
        }
    }

    fn toggle_bottom_panel_action(&mut self) {
        let open = self.ui.layout_state.toggle_bottom_panel();
        self.schedule_pty_resize();
        if open {
            if !self.focus_bottom_panel_if_visible() {
                self.bottom_panel_unavailable_toast();
            }
        } else {
            self.problems_focused = false;
        }
    }

    fn select_bottom_panel_tab(&mut self, tab: BottomPanelTab) {
        self.ui.layout_state.set_bottom_panel_tab(tab);
        if self.ui.layout_state.bottom_panel_open && tab == BottomPanelTab::Problems {
            self.focus_bottom_panel_if_visible();
        } else {
            self.problems_focused = false;
        }
    }

    fn open_problem(&mut self, index: usize) {
        let Some(item) = self.problem_items.get(index).cloned() else {
            return;
        };
        let target_key = kurode_review::normalize_path_key(&item.path);
        if let Some(current) = self.current_navigation_location() {
            let same_place = kurode_review::normalize_path_key(&current.path) == target_key
                && current.line == item.line as usize;
            if !same_place {
                push_navigation(&mut self.navigation_back, current);
            }
        }
        self.navigation_forward.clear();
        self.problems_selected = index;
        self.problems_focused = false;
        self.open_file(&item.path);
        let landed = self
            .active_plugin_context_path()
            .is_some_and(|path| kurode_review::normalize_path_key(&path) == target_key);
        if landed {
            self.move_cursor_to_lsp_position(LspPosition {
                line: item.line,
                character: item.character,
            });
        }
    }

    fn restart_active_lsp(&mut self) {
        self.flush_all_lsp_changes();
        let Some(path) = self.active_plugin_context_path() else {
            self.set_toast(
                ToastLevel::Info,
                "Open a file before restarting LSP",
                Duration::from_secs(2),
            );
            return;
        };
        let mut seen = HashSet::new();
        let mut open_docs = Vec::new();
        for tab in self.tabs.iter().chain(self.secondary_tabs.iter()) {
            let Some(doc_path) = tab.document.path() else {
                continue;
            };
            let key = kurode_review::normalize_path_key(doc_path);
            if seen.insert(key) {
                open_docs.push((doc_path.to_path_buf(), tab.document.text()));
            }
        }
        match self.lsp.restart_for_path(&path, &open_docs) {
            Some(status) => {
                self.set_toast(
                    ToastLevel::Info,
                    format!("Restarting LSP: {}", status.server),
                    Duration::from_secs(2),
                );
            }
            None => {
                self.set_toast(
                    ToastLevel::Info,
                    format!("LSP unavailable for {}", path.display()),
                    Duration::from_secs(2),
                );
            }
        }
    }

    fn handle_problems_key(&mut self, key: KeyEvent) -> bool {
        let len = self.problem_items.len();
        match key.code {
            KeyCode::Esc => {
                self.ui.layout_state.set_bottom_panel_open(false);
                self.problems_focused = false;
                self.schedule_pty_resize();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if len > 0 {
                    self.problems_selected = self.problems_selected.saturating_sub(1).min(len - 1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 {
                    self.problems_selected = (self.problems_selected + 1).min(len - 1);
                }
            }
            KeyCode::PageUp => {
                if len > 0 {
                    self.problems_selected = self.problems_selected.saturating_sub(5);
                }
            }
            KeyCode::PageDown => {
                if len > 0 {
                    self.problems_selected = (self.problems_selected + 5).min(len - 1);
                }
            }
            KeyCode::Home => self.problems_selected = 0,
            KeyCode::End => self.problems_selected = len.saturating_sub(1),
            KeyCode::Enter if self.ui.layout_state.bottom_panel_tab == BottomPanelTab::Problems => {
                self.open_problem(self.problems_selected)
            }
            _ => {}
        }
        true
    }

    pub fn start_default_terminal(&mut self) {
        let Some(default_preset) = self
            .config
            .resolve_preset(&self.config.terminal.default_preset)
            .cloned()
        else {
            return;
        };
        let chosen = if self.preset_available(&default_preset) {
            Some(default_preset.name.clone())
        } else {
            self.config
                .terminal
                .presets
                .iter()
                .find(|preset| {
                    preset.cmd.eq_ignore_ascii_case("auto") && self.preset_available(preset)
                })
                .or_else(|| {
                    self.config
                        .terminal
                        .presets
                        .iter()
                        .find(|preset| self.preset_available(preset))
                })
                .map(|preset| preset.name.clone())
        };
        let Some(name) = chosen else {
            self.set_toast(
                ToastLevel::Warn,
                "No AI CLI or shell was found on PATH. Click + to retry.",
                Duration::from_secs(5),
            );
            return;
        };
        if let Some(index) = self
            .config
            .terminal
            .presets
            .iter()
            .position(|preset| preset.name == name)
        {
            self.spawn_preset(index, false);
        }
    }

    fn preset_available(&self, preset: &kurode_config::TerminalPreset) -> bool {
        command_available(&preset.cmd)
    }

    pub fn open_file(&mut self, path: impl AsRef<Path>) {
        self.diff_view = None;
        self.close_all_lsp_popups();
        let path = path.as_ref();
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace_root.join(path)
        };
        let group = self.active_group_index();
        let existing = if group == 1 {
            self.secondary_tabs.iter().position(|tab| {
                tab.document
                    .path()
                    .is_some_and(|existing| paths_match(existing, &path))
            })
        } else {
            self.tabs.iter().position(|tab| {
                tab.document
                    .path()
                    .is_some_and(|existing| paths_match(existing, &path))
            })
        };
        if let Some(index) = existing {
            if group == 1 {
                self.secondary_active_tab = Some(index);
            } else {
                self.active_tab = Some(index);
            }
            self.active_group = group;
            self.reveal_cursor = true;
            self.set_focus(Focus::Editor);
            self.dispatch_plugin_event(PluginEvent::Open);
            return;
        }
        let peer_doc = if group == 1 {
            self.tabs.iter().find(|tab| {
                tab.document
                    .path()
                    .is_some_and(|existing| paths_match(existing, &path))
            })
        } else {
            self.secondary_tabs.iter().find(|tab| {
                tab.document
                    .path()
                    .is_some_and(|existing| paths_match(existing, &path))
            })
        }
        .map(|tab| tab.document.clone());
        let doc_result = if let Some(document) = peer_doc {
            Ok(document)
        } else {
            Document::open(&path).map(|mut document| {
                document
                    .buffer_mut()
                    .set_tab_width(self.config.editor.tab_size as usize);
                document
            })
        };
        match doc_result {
            Ok(document) => {
                let tab = Tab::new(document);
                if group == 1 {
                    self.secondary_tabs.push(tab);
                    self.secondary_active_tab = Some(self.secondary_tabs.len() - 1);
                } else {
                    self.tabs.push(tab);
                    self.active_tab = Some(self.tabs.len() - 1);
                }
                self.active_group = group;
                self.reveal_cursor = true;
                self.reveal_explorer = true;
                self.set_focus(Focus::Editor);
                if self.tree.select_path(&path) {
                    self.tree_view_generation = self.tree_view_generation.wrapping_add(1);
                }
                if let Err(error) = self.review.ensure_baseline(&path) {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("Review baseline failed: {error}"),
                        Duration::from_secs(4),
                    );
                }
                let text = self.active_tab().map(|tab| tab.document.text());
                if let Some(text) = text {
                    self.lsp.document_opened(&path, &text);
                }
                self.dispatch_plugin_event(PluginEvent::Open);
            }
            Err(error) => {
                self.set_toast(
                    ToastLevel::Error,
                    format!("Failed to open {}: {error}", path.display()),
                    Duration::from_secs(5),
                );
            }
        }
    }

    fn current_layout(&self) -> Layout {
        let area = Rect::new(0, 0, self.viewport.0, self.viewport.1);
        self.ui.layout(area)
    }

    fn set_focus(&mut self, focus: Focus) {
        if self.focus == Focus::AiDock && focus != Focus::AiDock {
            self.release_terminal_mouse();
        }
        if self.focus != focus {
            self.close_all_lsp_popups();
        }
        self.problems_focused = false;
        self.focus = focus;
        let state = &mut self.ui.layout_state;
        let before = state.clone();
        match focus {
            Focus::Explorer => {
                if state.dock_maximized {
                    state.toggle_dock_maximized();
                }
                if state.sidebar_collapsed {
                    state.set_sidebar_collapsed(false);
                }
            }
            Focus::Editor => {
                if state.dock_maximized {
                    state.toggle_dock_maximized();
                }
            }
            Focus::AiDock => {
                if !state.dock_visible {
                    state.set_dock_visible(true);
                }
            }
        }
        let changed = *state != before;
        if focus == Focus::AiDock && !self.dock_actually_visible() {
            self.release_terminal_mouse();
            self.focus = Focus::Editor;
            let mut restored = before;
            restored.dock_maximized = false;
            self.ui.layout_state = restored;
            if changed {
                self.schedule_pty_resize();
            }
            self.set_toast(
                ToastLevel::Warn,
                "AI Dock requires a larger window (at least 28 columns wide)",
                Duration::from_secs(3),
            );
            return;
        }
        if changed {
            self.schedule_pty_resize();
        }
        if focus == Focus::AiDock {
            if let Some(id) = self.active_terminal {
                self.terminals.clear_attention(id);
            }
            self.poll_terminal_activity();
        }
    }

    fn dock_actually_visible(&self) -> bool {
        self.current_layout().terminal_size().is_some()
    }

    pub fn activity_deadline(&self) -> Option<Instant> {
        self.terminals.next_activity_deadline(Instant::now())
    }

    /// Recompute terminal activity states after PTY output or the activity
    /// timer fires, updating the UI map and triggering Ready→Active hooks.
    pub fn poll_terminal_activity(&mut self) {
        let now = Instant::now();
        let observed: Vec<(SessionId, bool, ActivityState)> = self
            .terminals
            .sessions()
            .iter()
            .map(|session| {
                let is_ai = !session.name().eq_ignore_ascii_case("shell");
                (session.id(), is_ai, session.activity_state(now))
            })
            .collect();
        let live_ids: Vec<SessionId> = observed.iter().map(|(id, _, _)| *id).collect();
        let mut became_active = false;
        for (id, is_ai, state) in observed {
            let previous = self
                .terminal_states
                .insert(id, state)
                .unwrap_or(ActivityState::Ready);
            if is_ai && previous == ActivityState::Ready && state == ActivityState::Active {
                became_active = true;
            }
        }
        self.terminal_states
            .retain(|id, _| live_ids.iter().any(|live| live == id));
        if became_active {
            self.on_ai_became_active();
        }
    }

    fn on_ai_became_active(&mut self) {
        if self.config.review.baseline_strategy != BaselineStrategy::OnAiActive {
            return;
        }
        let open_paths: Vec<PathBuf> = self
            .tabs
            .iter()
            .chain(self.secondary_tabs.iter())
            .filter_map(|tab| tab.document.path().map(PathBuf::from))
            .collect();
        if open_paths.is_empty() {
            return;
        }
        let updated = self.review.on_ai_active(&open_paths);
        for review in updated {
            self.hunk_selection.insert(self.review.key(&review.path), 0);
            self.apply_external_review(review);
        }
    }

    fn schedule_pty_resize(&mut self) {
        self.reveal_cursor = true;
        if self.terminals.is_empty() {
            self.pending_resize_at = None;
            return;
        }
        if self.current_layout().terminal_size().is_some() {
            self.pending_resize_at = Some(Instant::now() + PTY_RESIZE_DEBOUNCE);
        } else {
            self.pending_resize_at = None;
        }
    }

    pub fn flush_pending_resize(&mut self) {
        self.pending_resize_at = None;
        let Some((cols, rows)) = self.current_layout().terminal_size() else {
            return;
        };
        let ids: Vec<SessionId> = self
            .terminals
            .sessions()
            .iter()
            .filter(|session| !session.is_exited())
            .map(|session| session.id())
            .collect();
        for id in ids {
            let _ = self.terminals.resize(id, cols, rows);
        }
    }

    fn current_dock_size(&self) -> Option<(u16, u16)> {
        self.current_layout().terminal_size().or(self
            .ui
            .last_layout
            .and_then(|layout| layout.terminal_size()))
    }

    fn spawn_preset(&mut self, index: usize, focus_after: bool) {
        let Some(preset) = self.config.terminal.presets.get(index).cloned() else {
            return;
        };
        let resolved = match resolve_command(&preset.cmd, &preset.args) {
            Ok(command) => command,
            Err(error) => {
                self.set_toast(
                    ToastLevel::Error,
                    format!("{}: {error}", preset.name),
                    Duration::from_secs(5),
                );
                return;
            }
        };
        if !self.ui.layout_state.dock_visible {
            self.ui.layout_state.set_dock_visible(true);
        }
        let (cols, rows) = self.current_dock_size().unwrap_or((80, 24));
        let options = SpawnOptions {
            name: preset.name.clone(),
            icon: preset.icon.clone(),
            command: ResolvedCommand {
                program: resolved.program,
                args: resolved.args,
            },
            cwd: self.workspace_root.clone(),
            cols,
            rows,
            scrollback: self.config.terminal.scrollback_lines,
            cell_width: self.config.terminal.cell_width_px,
            cell_height: self.config.terminal.cell_height_px,
            palette: self.ui.theme.terminal.clone(),
        };
        match self.terminals.spawn(options) {
            Ok(id) => {
                self.active_terminal = Some(id);
                self.terminal_states.insert(id, ActivityState::Ready);
                if focus_after {
                    self.set_focus(Focus::AiDock);
                }
                self.schedule_pty_resize();
            }
            Err(error) => {
                self.set_toast(
                    ToastLevel::Error,
                    format!("Failed to start {}: {error}", preset.name),
                    Duration::from_secs(5),
                );
            }
        }
    }

    fn open_preset_picker(&mut self) {
        self.top_menu = None;
        let items: Vec<OverlayItem> = self
            .config
            .terminal
            .presets
            .iter()
            .enumerate()
            .map(|(index, preset)| {
                let available = self.preset_available(preset);
                let hint = if !available {
                    "not found".to_owned()
                } else if preset.cmd.eq_ignore_ascii_case("auto") {
                    "shell".to_owned()
                } else if preset.args.is_empty() {
                    preset.cmd.clone()
                } else {
                    format!("{} {}", preset.cmd, preset.args.join(" "))
                };
                OverlayItem {
                    id: index,
                    icon: preset.icon.clone(),
                    label: preset.name.clone(),
                    hint,
                    enabled: available,
                }
            })
            .collect();
        if items.iter().all(|item| !item.enabled) {
            self.set_toast(
                ToastLevel::Warn,
                "No AI CLI or shell was found on PATH.",
                Duration::from_secs(4),
            );
            return;
        }
        self.overlay = Some(OverlayModel::new("New AI CLI Tab", items));
        self.overlay_kind = Some(OverlayKind::TerminalPreset);
    }

    fn open_theme_picker(&mut self) {
        self.top_menu = None;
        let original_theme = self.ui.theme.clone();
        let current_id = self.config.ui.theme.to_ascii_lowercase();
        let mut items = Vec::new();
        let mut theme_ids = Vec::new();

        for info in BUILTIN_THEMES {
            let id = info.id.to_owned();
            let is_active = current_id == info.id;
            let hint = if is_active {
                "active".to_owned()
            } else if info.is_light {
                "light".to_owned()
            } else {
                "dark".to_owned()
            };
            items.push(OverlayItem {
                id: theme_ids.len(),
                icon: if is_active { "●" } else { "○" }.to_owned(),
                label: info.label.to_owned(),
                hint,
                enabled: true,
            });
            theme_ids.push(id);
        }

        for (key, spec) in &self.custom_themes {
            if BUILTIN_THEMES.iter().any(|info| info.id == key) {
                continue;
            }
            let is_active = current_id == *key;
            let label = if spec.name.trim().is_empty() {
                key.clone()
            } else {
                spec.name.clone()
            };
            items.push(OverlayItem {
                id: theme_ids.len(),
                icon: if is_active { "●" } else { "○" }.to_owned(),
                label,
                hint: if is_active {
                    "active · custom".to_owned()
                } else {
                    "custom".to_owned()
                },
                enabled: true,
            });
            theme_ids.push(key.clone());
        }

        let mut model = OverlayModel::new("Select Color Theme", items);
        if let Some(pos) = theme_ids.iter().position(|id| id == &current_id) {
            model.selected = pos;
        }
        self.overlay = Some(model);
        self.overlay_kind = Some(OverlayKind::ThemePicker {
            original_theme: Box::new(original_theme),
            theme_ids,
        });
    }

    fn apply_theme(&mut self, theme: Theme) {
        self.terminals.set_palette_all(&theme.terminal);
        self.ui.theme = theme;
    }

    fn preview_theme_if_active(&mut self) {
        let Some(OverlayKind::ThemePicker {
            original_theme,
            theme_ids,
        }) = &self.overlay_kind
        else {
            return;
        };
        let Some(selected) = self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.selected_item())
            .map(|item| item.id)
        else {
            return;
        };
        let Some(id) = theme_ids.get(selected).cloned() else {
            return;
        };
        match Theme::resolve(&id, &self.custom_themes) {
            Ok(theme) => self.apply_theme(theme),
            Err(error) => {
                let original = (**original_theme).clone();
                self.apply_theme(original);
                self.set_toast(
                    ToastLevel::Warn,
                    format!("Theme '{id}' failed to load: {error}"),
                    Duration::from_secs(3),
                );
            }
        }
    }

    fn cancel_overlay(&mut self) {
        self.overlay = None;
        if let Some(OverlayKind::ThemePicker { original_theme, .. }) = self.overlay_kind.take() {
            self.apply_theme(*original_theme);
        }
    }

    fn confirm_overlay(&mut self) {
        let Some(overlay) = self.overlay.take() else {
            self.overlay_kind = None;
            return;
        };
        let Some(item) = overlay.selected_item().cloned() else {
            self.overlay_kind = None;
            return;
        };
        if !item.enabled {
            self.overlay = Some(overlay);
            return;
        }
        match self.overlay_kind.take() {
            Some(OverlayKind::ThemePicker {
                original_theme,
                theme_ids,
            }) => {
                let key = theme_ids.get(item.id).cloned();
                let resolved = key
                    .as_deref()
                    .ok_or_else(|| "unknown theme id".to_owned())
                    .and_then(|id| {
                        Theme::resolve(id, &self.custom_themes).map_err(|error| error.to_string())
                    });
                match resolved {
                    Ok(theme) => {
                        if let Some(key) = key {
                            self.config.ui.theme = key;
                        }
                        self.apply_theme(theme);
                        self.set_toast(
                            ToastLevel::Info,
                            format!("Theme: {}", item.label),
                            Duration::from_secs(2),
                        );
                    }
                    Err(error) => {
                        self.apply_theme(*original_theme);
                        self.set_toast(
                            ToastLevel::Warn,
                            format!("Theme '{}' failed to load: {error}", item.label),
                            Duration::from_secs(3),
                        );
                    }
                }
            }
            Some(OverlayKind::TerminalPreset) | None => {
                self.spawn_preset(item.id, true);
            }
        }
    }

    /// Render the application to a ratatui terminal backend.
    pub fn render<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<(), B::Error> {
        let size = terminal.size()?;
        let viewport = (size.width.max(1), size.height.max(1));
        if viewport != self.viewport {
            self.viewport = viewport;
            self.reveal_cursor = true;
            self.schedule_pty_resize();
        }
        let area = Rect::new(0, 0, self.viewport.0, self.viewport.1);
        self.ensure_visible(area);
        self.clamp_active_hunk_selection();
        self.refresh_find_matches();
        let mut layout = self.ui.layout(area);
        if self.focus == Focus::AiDock && layout.terminal_size().is_none() {
            self.set_focus(Focus::Editor);
            layout = self.ui.layout(area);
        }
        if self.top_menu.is_some()
            && (self.viewport.0 < 8
                || self.viewport.1 < 4
                || layout.top_bar.bottom().saturating_add(3) > area.bottom())
        {
            self.top_menu = None;
        }
        if self.problems_focused
            && (layout.bottom_panel.is_none()
                || self.ui.layout_state.bottom_panel_tab != BottomPanelTab::Problems)
        {
            self.problems_focused = false;
        }
        let group = self.active_group_index();
        let primary_syntax = self.prepare_group_syntax(&layout, 0);
        let secondary_syntax = if layout.secondary_editor.is_some() {
            self.prepare_group_syntax(&layout, 1)
        } else {
            None
        };
        let diff_relative = self.diff_view.as_ref().map(|diff| diff.relative.clone());
        let pending_files = self.review.pending_files();
        let primary_diag_path = self
            .group_active_tab(0)
            .and_then(|index| self.tabs.get(index))
            .and_then(|tab| tab.document.path().map(PathBuf::from));
        let secondary_diag_path = if layout.secondary_editor.is_some() {
            self.group_active_tab(1)
                .and_then(|index| self.secondary_tabs.get(index))
                .and_then(|tab| tab.document.path().map(PathBuf::from))
        } else {
            None
        };
        let primary_diagnostics = self.ui_diagnostics_for_path(primary_diag_path.as_deref());
        let secondary_diagnostics = self.ui_diagnostics_for_path(secondary_diag_path.as_deref());
        let status_path = if group == 1 {
            secondary_diag_path.as_deref()
        } else {
            primary_diag_path.as_deref()
        };
        let diagnostic_counts = if let Some(path) = status_path {
            let counts = self.diagnostic_counts_for_path(Some(path));
            let has_server = self.lsp.status_for_path(path).is_some();
            if has_server || counts.errors + counts.warnings + counts.infos > 0 {
                Some(counts)
            } else {
                let workspace = self.workspace_diagnostic_counts();
                (workspace.errors + workspace.warnings + workspace.infos > 0).then_some(workspace)
            }
        } else {
            let counts = self.workspace_diagnostic_counts();
            (counts.errors + counts.warnings + counts.infos > 0).then_some(counts)
        };
        let lsp_status = status_path
            .and_then(|path| self.lsp.status_for_path(path))
            .map(|status| LspStatusView {
                server: status.server,
                state: match status.state {
                    LspServerState::Starting => LspStatusState::Starting,
                    LspServerState::Ready => LspStatusState::Ready,
                    LspServerState::Offline => LspStatusState::Offline,
                },
            });

        let App {
            config,
            workspace_name,
            tree,
            focus,
            tabs,
            active_tab,
            secondary_tabs,
            secondary_active_tab,
            ui,
            terminals,
            active_terminal,
            terminal_states,
            review,
            diff_view,
            pending_conflicts,
            hunk_selection,
            overlay,
            toast,
            explorer_scroll,
            terminal_selection,
            find,
            palette,
            top_menu,
            navigation_back,
            navigation_forward,
            global_search,
            problem_items,
            hover,
            completion,
            signature,
            rename_prompt,
            code_actions,
            problems_selected,
            problems_focused,
            pending_terminal_output,
            ..
        } = self;
        let tab_views: Vec<EditorTabView<'_>> = tabs
            .iter()
            .map(|tab| EditorTabView {
                document: &tab.document,
                scroll_top: tab.scroll_top,
                scroll_left: tab.scroll_left,
            })
            .collect();
        let secondary_tab_views: Vec<EditorTabView<'_>> = secondary_tabs
            .iter()
            .map(|tab| EditorTabView {
                document: &tab.document,
                scroll_top: tab.scroll_top,
                scroll_left: tab.scroll_left,
            })
            .collect();
        let active_tab_ref = if group == 1 {
            secondary_active_tab.and_then(|index| secondary_tabs.get(index))
        } else {
            active_tab.and_then(|index| tabs.get(index))
        };
        let toast_view = toast.as_ref().map(|toast| ToastView {
            level: toast.level,
            message: toast.message.as_str(),
        });
        let terminal_selection_span = terminal_selection
            .filter(|sel| Some(sel.id) == *active_terminal && sel.start != sel.current)
            .map(|sel| (sel.start, sel.current));
        let terminal_states_vec: Vec<(SessionId, ActivityState)> = terminals
            .sessions()
            .iter()
            .map(|session| {
                (
                    session.id(),
                    terminal_states
                        .get(&session.id())
                        .copied()
                        .unwrap_or(ActivityState::Ready),
                )
            })
            .collect();

        let active_path: Option<PathBuf> =
            active_tab_ref.and_then(|tab| tab.document.path().map(PathBuf::from));
        let active_key = active_path.as_ref().map(|path| review.key(path));
        let active_hunks: &[Hunk] = active_key
            .as_ref()
            .and_then(|key| review.hunks(key))
            .unwrap_or(&[]);
        let selected_hunk = active_key
            .as_ref()
            .and_then(|key| hunk_selection.get(key).copied())
            .unwrap_or(0);
        let conflict_file_name = active_tab_ref.map(|tab| tab.document.file_name());
        let conflict_record = active_key
            .as_ref()
            .and_then(|key| pending_conflicts.get(key));
        let conflict_view = conflict_record.map(|conflict| ConflictView {
            file_name: conflict_file_name.as_deref().unwrap_or("file"),
            incoming_hunks: conflict.incoming.hunks.len(),
        });
        let diff_file_name = diff_view
            .as_ref()
            .and_then(|diff| review.file_review(&diff.path))
            .map(|review_file| {
                review_file
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let diff_file_review = diff_view
            .as_ref()
            .and_then(|diff| review.file_review(&diff.path));
        let diff_selected = diff_view
            .as_ref()
            .and_then(|diff| hunk_selection.get(&diff.path).copied())
            .unwrap_or(0);
        let diff_pane = match (
            diff_view.as_ref(),
            diff_file_review,
            diff_file_name.as_deref(),
            diff_relative.as_deref(),
        ) {
            (Some(diff), Some(file_review), Some(file_name), Some(relative)) => {
                Some(DiffPaneView {
                    file_name,
                    relative_path: relative,
                    file_review,
                    selected_hunk: diff_selected,
                    layout: diff.layout,
                    scroll: diff.scroll,
                })
            }
            _ => None,
        };
        let review_view = ReviewView {
            mode: review.mode(),
            hunks: active_hunks,
            selected_hunk,
            git_status: review.git_status(),
            pending_files: &pending_files,
            conflict: conflict_view,
            diff: diff_pane,
        };
        let secondary_editor = layout.secondary_editor.map(|_| SecondaryEditorView {
            tabs: &secondary_tab_views,
            active_tab: *secondary_active_tab,
            syntax: secondary_syntax.as_deref(),
        });
        let find_bar = find.as_ref().map(|find| FindBarView {
            query: &find.query,
            replacement: &find.replacement,
            replace_mode: find.replace_mode,
            query_focused: find.field == FindField::Query,
            replace_focused: find.field == FindField::Replace,
            case_sensitive: find.case_sensitive,
            regex: find.regex,
            matches: &find.matches,
            current: find.current,
            error: find.error.as_deref(),
        });
        let palette_items: Vec<PaletteItemView<'_>> = palette
            .as_ref()
            .map(|palette| {
                palette
                    .items
                    .iter()
                    .map(|item| PaletteItemView {
                        label: &item.label,
                        hint: &item.hint,
                        icon: &item.icon,
                        match_indices: &item.match_indices,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let palette_view = palette.as_ref().map(|palette| PaletteView {
            title: match palette.mode {
                PaletteMode::Commands => "Command Palette",
                PaletteMode::Files => "Quick Open",
            },
            query: &palette.query,
            items: &palette_items,
            selected: palette.selected,
            footer: match palette.mode {
                PaletteMode::Commands => "↑↓ Select  Enter Run  Esc Cancel",
                PaletteMode::Files => "↑↓ Select  Enter Open  Esc Cancel  (:line jumps)",
            },
            status: palette.status.as_deref(),
        });
        let mut search_spans: Vec<(usize, usize)> = Vec::new();
        if let Some(search) = global_search.as_ref() {
            for file in &search.results {
                for matched in &file.matches {
                    search_spans.push((matched.column, matched.column + matched.length));
                }
            }
        }
        let mut search_hit_groups: Vec<Vec<SearchHitView<'_>>> = Vec::new();
        if let Some(search) = global_search.as_ref() {
            let mut flat = 0usize;
            for file in &search.results {
                let mut hits = Vec::with_capacity(file.matches.len());
                for matched in &file.matches {
                    hits.push(SearchHitView {
                        line: matched.line,
                        column: matched.column,
                        text: &matched.line_text,
                        spans: std::slice::from_ref(&search_spans[flat]),
                    });
                    flat += 1;
                }
                search_hit_groups.push(hits);
            }
        }
        let search_files: Vec<SearchFileView<'_>> = if let Some(search) = global_search.as_ref() {
            search
                .results
                .iter()
                .zip(search_hit_groups.iter())
                .map(|(file, hits)| SearchFileView {
                    relative_path: &file.relative_path,
                    matches: hits,
                })
                .collect()
        } else {
            Vec::new()
        };
        let search_view = global_search.as_ref().map(|search| GlobalSearchView {
            query: &search.query,
            regex: search.regex,
            case_sensitive: search.case_sensitive,
            status: &search.status,
            files: &search_files,
            selected_match: search.selected_match,
            loading: search.loading,
        });
        let active_hover_key = active_path
            .as_ref()
            .map(|path| kurode_review::normalize_path_key(path));
        let hover_view = hover
            .as_ref()
            .filter(|state| active_hover_key.as_ref() == Some(&state.path_key))
            .map(|state| HoverView {
                title: "Hover",
                text: state.text.as_str(),
                anchor: None,
            });
        let bottom_panel_open = ui.layout_state.bottom_panel_open;
        let problem_views: Vec<ProblemView<'_>> = if bottom_panel_open {
            problem_items
                .iter()
                .map(|item| ProblemView {
                    relative_path: item.relative.as_str(),
                    line: item.line as usize,
                    severity: ui_diagnostic_severity(item.severity),
                    message: item.message.as_str(),
                    source: item.source.as_deref(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let problems_view = if bottom_panel_open {
            Some(ProblemsView {
                items: &problem_views,
                selected: (*problems_selected).min(problem_views.len().saturating_sub(1)),
                focused: *problems_focused,
            })
        } else {
            None
        };
        let active_popup_key = active_path
            .as_ref()
            .map(|path| kurode_review::normalize_path_key(path));
        let completion_items: Vec<CompletionItemView<'_>> = completion
            .as_ref()
            .map(|state| {
                state
                    .filtered
                    .iter()
                    .filter_map(|index| state.items.get(*index))
                    .map(|item| CompletionItemView {
                        label: item.label.as_str(),
                        kind_glyph: item.kind.glyph(),
                        kind_label: item.kind.label(),
                        detail: item.detail.as_deref(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let completion_view = completion
            .as_ref()
            .filter(|state| active_popup_key.as_ref() == Some(&state.path_key))
            .map(|state| CompletionView {
                items: &completion_items,
                selected: state.selected,
                filter: state.filter.as_str(),
            });
        let active_signature = signature
            .as_ref()
            .filter(|state| active_popup_key.as_ref() == Some(&state.path_key))
            .and_then(|state| {
                state
                    .signatures
                    .get(state.signature_index)
                    .map(|info| (state, info))
            });
        let signature_parameters: Vec<SignatureParameterView<'_>> = active_signature
            .map(|(_, info)| {
                info.parameters
                    .iter()
                    .map(|parameter| SignatureParameterView {
                        label: parameter.label.as_str(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let signature_view = active_signature.map(|(state, info)| SignatureView {
            signature: info.label.as_str(),
            documentation: info.documentation.as_deref(),
            parameters: &signature_parameters,
            active_parameter: state.active_parameter,
        });
        let rename_view = rename_prompt
            .as_ref()
            .filter(|state| active_popup_key.as_ref() == Some(&state.path_key))
            .map(|state| RenamePromptView {
                original: state.original.as_str(),
                input: state.input.as_str(),
                select_all: state.select_all,
            });
        let code_action_items: Vec<CodeActionItemView<'_>> = code_actions
            .as_ref()
            .map(|state| {
                state
                    .actions
                    .iter()
                    .map(|action| CodeActionItemView {
                        title: action.title.as_str(),
                        kind_label: action.kind.as_deref().unwrap_or("action"),
                        icon: code_action_icon(action.kind.as_deref()),
                        preferred: action.is_preferred,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let code_actions_view = code_actions
            .as_ref()
            .filter(|state| active_popup_key.as_ref() == Some(&state.path_key))
            .map(|state| CodeActionView {
                items: &code_action_items,
                selected: state.selected,
            });
        let code_intel = CodeIntelView {
            primary_diagnostics: &primary_diagnostics,
            secondary_diagnostics: &secondary_diagnostics,
            diagnostic_counts,
            lsp_status,
            hover: hover_view,
            problems: problems_view,
            problems_focused: *problems_focused,
            completion: completion_view,
            signature: signature_view,
            rename: rename_view,
            code_actions: code_actions_view,
        };
        let view_active_terminal = *active_terminal;
        let top_menu_items: Vec<TopMenuItemView<'_>> = top_menu
            .as_ref()
            .map(|state| {
                state
                    .items
                    .iter()
                    .map(|entry| TopMenuItemView {
                        label: &entry.label,
                        hint: &entry.hint,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let top_bar = TopBarView {
            menu: top_menu.as_ref().map(|state| TopMenuView {
                menu: state.menu,
                items: &top_menu_items,
                selected: state.selected,
            }),
            back_enabled: !navigation_back.is_empty(),
            forward_enabled: !navigation_forward.is_empty(),
            sidebar_visible: !ui.layout_state.sidebar_collapsed,
            dock_visible: ui.layout_state.dock_visible,
            dock_maximized: ui.layout_state.dock_maximized,
            bottom_panel_open: ui.layout_state.bottom_panel_open,
            split_active: ui.layout_state.editor_split_axis.is_some(),
        };
        let view = View {
            focus: *focus,
            config,
            workspace_name,
            tree,
            explorer_scroll: *explorer_scroll,
            tabs: &tab_views,
            active_tab: *active_tab,
            terminals,
            active_terminal: view_active_terminal,
            terminal_selection: terminal_selection_span,
            terminal_states: &terminal_states_vec,
            review: Some(review_view),
            primary_syntax: primary_syntax.as_deref(),
            secondary_editor,
            active_group: group,
            find_bar,
            palette: palette_view,
            global_search: search_view,
            code_intel: Some(code_intel),
            overlay: overlay.as_ref(),
            toast: toast_view,
            top_bar,
            bottom_panel_tab: ui.layout_state.bottom_panel_tab,
        };
        terminal.draw(|frame| {
            ui.draw(frame, &view);
        })?;
        // OSC 52 sequences are written only after Ratatui finishes a frame so
        // they never interleave with cell diff output or dirty the buffer.
        flush_terminal_output(pending_terminal_output);
        Ok(())
    }

    fn prepare_group_syntax(
        &mut self,
        layout: &Layout,
        group: usize,
    ) -> Option<Arc<LineHighlights>> {
        let content_height = if group == 1 {
            layout.secondary_editor?;
            layout.secondary_editor_content.height
        } else {
            layout.editor_content.height
        };
        let active_index = if group == 1 {
            self.secondary_active_tab?
        } else {
            self.active_tab?
        };
        let (key, language, revision) = {
            let tab = if group == 1 {
                self.secondary_tabs.get(active_index)?
            } else {
                self.tabs.get(active_index)?
            };
            (
                tab.syntax_parse_key(),
                tab.syntax.language(),
                tab.document.buffer().revision(),
            )
        };
        let normalized_key = kurode_review::normalize_path_key(&key);
        let dedupe_key = (normalized_key.clone(), revision, language);
        self.syntax_inflight
            .retain(|(k, rev, _)| *k != normalized_key || *rev >= revision);
        self.syntax_failed
            .retain(|(k, rev, _)| *k != normalized_key || *rev >= revision);
        let tx = self.syntax_tx.clone();
        let tab = if group == 1 {
            self.secondary_tabs.get_mut(active_index)?
        } else {
            self.tabs.get_mut(active_index)?
        };
        if self.syntax_failed.contains(&dedupe_key) {
            self.syntax_inflight.remove(&dedupe_key);
            tab.syntax.abort_background(revision);
        } else {
            match tab.syntax.sync_document(&tab.document) {
                SyncOutcome::NeedsBackground { state_id, text } => {
                    let current_dedupe = (normalized_key.clone(), state_id, tab.syntax.language());
                    if self.syntax_failed.contains(&current_dedupe) {
                        tab.syntax.abort_background(state_id);
                    } else if self.syntax_inflight.insert(current_dedupe) {
                        kurode_syntax::spawn_background_parse(key, language, state_id, text, tx);
                    }
                }
                SyncOutcome::Ready | SyncOutcome::PendingBackground => {}
            }
        }
        if tab.syntax.is_ready() {
            let state_id = tab.document.buffer().revision();
            let scroll_top = tab.scroll_top;
            let height = content_height.max(1) as usize;
            if let Some((cached_state, cached_top, cached_height, cached)) = &tab.syntax_cache
                && *cached_state == state_id
                && *cached_top == scroll_top
                && *cached_height == height
            {
                return Some(Arc::clone(cached));
            }
            let visible = scroll_top..scroll_top.saturating_add(height);
            let highlights = Arc::new(tab.syntax.highlight_buffer(tab.document.buffer(), visible));
            tab.syntax_cache = Some((state_id, scroll_top, height, Arc::clone(&highlights)));
            Some(highlights)
        } else {
            None
        }
    }

    pub fn handle_syntax_event(&mut self, result: SyntaxParseResult) {
        let result_key = kurode_review::normalize_path_key(&result.key);
        let dedupe_key = (result_key.clone(), result.state_id, result.language);
        self.syntax_inflight.remove(&dedupe_key);
        let mut installed_any = false;
        let mut had_current_tab = false;
        for tab in self.tabs.iter_mut().chain(self.secondary_tabs.iter_mut()) {
            let tab_key = kurode_review::normalize_path_key(&tab.syntax_parse_key());
            if tab_key != result_key || tab.syntax.language() != result.language {
                continue;
            }
            if tab.document.buffer().revision() == result.state_id {
                had_current_tab = true;
                if tab.syntax.install_background(&result) {
                    tab.syntax_cache = None;
                    installed_any = true;
                } else {
                    tab.syntax.abort_background(result.state_id);
                }
            } else {
                // The document moved on while this parse was running; drop the
                // stale tree and let the next frame request a fresh parse.
                tab.syntax.abort_background(result.state_id);
            }
        }
        self.syntax_inflight
            .retain(|(k, rev, _)| *k != result_key || *rev >= result.state_id);
        if installed_any {
            self.syntax_failed
                .retain(|(k, rev, _)| *k != result_key || *rev > result.state_id);
        } else {
            self.syntax_failed
                .retain(|(k, rev, _)| *k != result_key || *rev >= result.state_id);
        }
        if !installed_any && had_current_tab {
            // A parse that produced no tree must not cause an endless retry
            // loop on every frame; wait for the document state to change.
            self.syntax_failed.insert(dedupe_key);
        }
    }

    fn open_find(&mut self, replace_mode: bool) {
        if self.active_tab().is_none() {
            self.set_toast(
                ToastLevel::Warn,
                "No active file to search",
                Duration::from_secs(3),
            );
            return;
        }
        if self.focus != Focus::Editor {
            self.set_focus(Focus::Editor);
        }
        if self.find.is_some() {
            if let Some(find) = self.find.as_mut() {
                find.replace_mode = replace_mode;
                find.field = FindField::Query;
            }
        } else {
            let seed = self
                .active_tab()
                .and_then(|tab| tab.document.buffer().selected_text())
                .filter(|text| !text.is_empty() && !text.contains('\n'))
                .unwrap_or_default();
            self.find = Some(FindState {
                query: seed,
                replacement: String::new(),
                replace_mode,
                field: FindField::Query,
                case_sensitive: false,
                regex: false,
                matches: Vec::new(),
                current: None,
                error: None,
                source: None,
                text_source: None,
                text_snapshot: String::new(),
                pattern: None,
            });
        }
        self.recompute_find(true);
        self.reveal_current_find_match();
    }

    fn close_find(&mut self) {
        self.find = None;
        self.reveal_cursor = true;
    }

    fn recompute_find(&mut self, reset_current: bool) {
        let Some(revision) = self
            .active_tab()
            .map(|tab| tab.document.buffer().revision())
        else {
            return;
        };
        let group = self.active_group_index();
        let tab_index = self.group_active_tab(group).unwrap_or(0);
        let needs_text = self
            .find
            .as_ref()
            .is_some_and(|find| find.text_source != Some((group, tab_index, revision)));
        let fresh_text = if needs_text {
            self.active_tab().map(|tab| tab.document.text())
        } else {
            None
        };
        let Some(find) = self.find.as_mut() else {
            return;
        };
        if let Some(text) = fresh_text {
            find.text_snapshot = text;
            find.text_source = Some((group, tab_index, revision));
        }
        if find.query.is_empty() {
            find.matches.clear();
            find.error = None;
            find.current = None;
            find.source = Some((group, tab_index, revision));
            return;
        }
        let pattern_stale = !matches!(
            find.pattern.as_ref(),
            Some(pattern)
                if pattern.query == find.query
                    && pattern.regex == find.regex
                    && pattern.case_sensitive == find.case_sensitive
        );
        if pattern_stale {
            let compiled = build_find_regex(&find.query, find.regex, find.case_sensitive);
            find.pattern = Some(CachedFindPattern {
                query: find.query.clone(),
                regex: find.regex,
                case_sensitive: find.case_sensitive,
                compiled,
            });
        }
        let outcome: Result<Vec<FindMatch>, String> = match find.pattern.as_ref() {
            Some(pattern) => match &pattern.compiled {
                Ok(compiled) => Ok(collect_find_matches(&find.text_snapshot, compiled)),
                Err(error) => Err(error.clone()),
            },
            None => Ok(Vec::new()),
        };
        match outcome {
            Ok(matches) => {
                find.matches = matches;
                find.error = None;
            }
            Err(error) => {
                find.matches = Vec::new();
                find.error = Some(error);
            }
        }
        let len = find.matches.len();
        if len == 0 {
            find.current = None;
        } else if reset_current || find.current.is_none() {
            find.current = Some(0);
        } else {
            find.current = Some(find.current.unwrap_or(0).min(len - 1));
        }
        find.source = Some((group, tab_index, revision));
    }

    fn refresh_find_matches(&mut self) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        if self.active_tab().is_none() {
            self.find = None;
            return;
        }
        let group = self.active_group_index();
        let tab_index = self.group_active_tab(group).unwrap_or(0);
        let Some(revision) = self
            .active_tab()
            .map(|tab| tab.document.buffer().revision())
        else {
            return;
        };
        if find.source == Some((group, tab_index, revision)) {
            return;
        }
        self.recompute_find(false);
    }

    fn reveal_current_find_match(&mut self) {
        let Some(range) = self.find.as_ref().and_then(|find| {
            find.current
                .and_then(|index| find.matches.get(index).copied())
                .map(|matched| (matched.start, matched.end))
        }) else {
            return;
        };
        if let Some(tab) = self.active_tab_mut() {
            let buffer = tab.document.buffer_mut();
            buffer.set_cursor(range.0, false);
            buffer.set_cursor(range.1, true);
        }
        self.reveal_cursor = true;
    }

    fn handle_find_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if key.code == KeyCode::Esc {
            self.close_find();
            return;
        }
        if key.code == KeyCode::F(1) {
            self.handle_action(Action::OpenCommandPalette);
            return;
        }
        if key.code == KeyCode::F(3) {
            self.find_navigate(if shift { -1 } else { 1 });
            return;
        }
        if let Some(ch) = altgr_char(&key) {
            self.append_find_text(&ch.to_string());
            return;
        }
        if alt {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('C') => self.toggle_find_case(),
                KeyCode::Char('x') | KeyCode::Char('X') => self.toggle_find_regex(),
                _ => {
                    if let Some(chord) = normalize_key_event(&key) {
                        self.handle_chord_action(&chord, &key);
                    }
                }
            }
            return;
        }
        if ctrl {
            match key.code {
                KeyCode::Enter => {
                    if self
                        .find
                        .as_ref()
                        .is_some_and(|find| find.replace_mode && find.field == FindField::Replace)
                    {
                        self.find_replace_all();
                    }
                }
                KeyCode::Char('f') | KeyCode::Char('F') if !shift => {
                    if let Some(find) = self.find.as_mut() {
                        find.field = FindField::Query;
                    }
                }
                KeyCode::Char('h') | KeyCode::Char('H') if !shift => {
                    if let Some(find) = self.find.as_mut() {
                        find.replace_mode = true;
                        find.field = FindField::Replace;
                    }
                }
                KeyCode::Char('v') | KeyCode::Char('V') if !shift => {
                    if let Ok(text) = self.read_clipboard_text() {
                        let clean = sanitize_single_line_paste(&text);
                        self.append_find_text(&clean);
                    }
                }
                _ => {
                    if let Some(chord) = normalize_key_event(&key) {
                        self.handle_chord_action(&chord, &key);
                    }
                }
            }
            return;
        }
        match key.code {
            KeyCode::Enter => {
                let in_replace_field = self
                    .find
                    .as_ref()
                    .is_some_and(|find| find.replace_mode && find.field == FindField::Replace);
                if in_replace_field {
                    self.find_replace_one();
                } else {
                    self.find_navigate(if shift { -1 } else { 1 });
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                if let Some(find) = self.find.as_mut()
                    && find.replace_mode
                {
                    find.field = if find.field == FindField::Query {
                        FindField::Replace
                    } else {
                        FindField::Query
                    };
                }
            }
            KeyCode::Backspace => {
                let changed = if let Some(find) = self.find.as_mut() {
                    match find.field {
                        FindField::Query => {
                            find.query.pop();
                            true
                        }
                        FindField::Replace => {
                            find.replacement.pop();
                            false
                        }
                    }
                } else {
                    false
                };
                if changed {
                    self.recompute_find(true);
                    self.reveal_current_find_match();
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::SUPER) => {
                self.append_find_text(&ch.to_string());
            }
            _ => {}
        }
    }

    fn append_find_text(&mut self, text: &str) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        match find.field {
            FindField::Query => {
                find.query.push_str(text);
                self.recompute_find(true);
                self.reveal_current_find_match();
            }
            FindField::Replace => find.replacement.push_str(text),
        }
    }

    fn toggle_find_case(&mut self) {
        if let Some(find) = self.find.as_mut() {
            find.case_sensitive = !find.case_sensitive;
            self.recompute_find(true);
            self.reveal_current_find_match();
        }
    }

    fn toggle_find_regex(&mut self) {
        if let Some(find) = self.find.as_mut() {
            find.regex = !find.regex;
            self.recompute_find(true);
            self.reveal_current_find_match();
        }
    }

    fn find_navigate(&mut self, delta: i32) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        let len = find.matches.len();
        if len == 0 {
            return;
        }
        let current = find.current.unwrap_or(0) as i32;
        let next = (current + delta).rem_euclid(len as i32) as usize;
        find.current = Some(next);
        self.reveal_current_find_match();
    }

    fn find_replace_one(&mut self) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        if !find.replace_mode {
            return;
        }
        let Some(index) = find.current else {
            return;
        };
        let Some(matched) = find.matches.get(index).copied() else {
            return;
        };
        let query = find.query.clone();
        let replacement = find.replacement.clone();
        let regex_mode = find.regex;
        let case_sensitive = find.case_sensitive;
        let replaced = {
            let Some(tab) = self.active_tab_mut() else {
                return;
            };
            let text = tab.document.text();
            let start_byte = position_to_byte_offset(&text, matched.start);
            let end_byte = position_to_byte_offset(&text, matched.end);
            if start_byte >= end_byte {
                return;
            }
            let new_text = expand_replacement(
                regex_mode,
                &query,
                &text[start_byte..end_byte],
                &replacement,
                case_sensitive,
            );
            tab.document
                .buffer_mut()
                .replace_spans(&[(matched.start, matched.end, new_text)])
        };
        if !replaced {
            return;
        }
        self.sync_peer_tabs_from_active();
        self.recompute_find(false);
        self.reveal_current_find_match();
        self.reveal_cursor = true;
        self.set_toast(ToastLevel::Info, "Replaced 1 match", Duration::from_secs(2));
    }

    fn find_replace_all(&mut self) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        if find.matches.is_empty() {
            return;
        }
        let query = find.query.clone();
        let replacement = find.replacement.clone();
        let regex_mode = find.regex;
        let case_sensitive = find.case_sensitive;
        let matches = find.matches.clone();
        let compiled_regex = if regex_mode {
            regex::RegexBuilder::new(&query)
                .case_insensitive(!case_sensitive)
                .multi_line(false)
                .build()
                .ok()
        } else {
            None
        };
        let replaced_count = {
            let Some(tab) = self.active_tab_mut() else {
                return;
            };
            let text = tab.document.text();
            let mut spans = Vec::with_capacity(matches.len());
            let mut cursor_byte = 0usize;
            let mut cursor_line = 0usize;
            let mut cursor_col = 0usize;
            for matched in &matches {
                let start_byte = advance_byte_to_position(
                    &text,
                    &mut cursor_byte,
                    &mut cursor_line,
                    &mut cursor_col,
                    matched.start,
                );
                let end_byte = advance_byte_to_position(
                    &text,
                    &mut cursor_byte,
                    &mut cursor_line,
                    &mut cursor_col,
                    matched.end,
                );
                if start_byte >= end_byte {
                    continue;
                }
                let new_text = match compiled_regex.as_ref() {
                    Some(compiled) => compiled
                        .replace(&text[start_byte..end_byte], &replacement)
                        .into_owned(),
                    None => replacement.clone(),
                };
                spans.push((matched.start, matched.end, new_text));
            }
            if spans.is_empty() {
                0
            } else if tab.document.buffer_mut().replace_spans(&spans) {
                spans.len()
            } else {
                0
            }
        };
        if replaced_count == 0 {
            return;
        }
        self.sync_peer_tabs_from_active();
        self.recompute_find(false);
        self.reveal_current_find_match();
        self.reveal_cursor = true;
        self.set_toast(
            ToastLevel::Info,
            format!("Replaced {replaced_count} matches"),
            Duration::from_secs(2),
        );
    }

    fn open_command_palette(&mut self) {
        self.top_menu = None;
        self.palette = Some(PaletteState {
            mode: PaletteMode::Commands,
            query: String::new(),
            selected: 0,
            items: Vec::new(),
            status: None,
        });
        self.refresh_palette_items();
    }

    fn request_file_index(&mut self) {
        self.file_index_request_id = self.file_index_request_id.wrapping_add(1);
        let id = self.file_index_request_id;
        self.file_index_requested = true;
        kurode_search::spawn_file_index(self.workspace_root.clone(), id, self.search_tx.clone());
    }

    fn open_quick_open(&mut self) {
        self.top_menu = None;
        if self.file_index.is_none() && !self.file_index_requested {
            self.request_file_index();
        }
        self.palette = Some(PaletteState {
            mode: PaletteMode::Files,
            query: String::new(),
            selected: 0,
            items: Vec::new(),
            status: None,
        });
        self.refresh_palette_items();
    }

    fn refresh_palette_items(&mut self) {
        let Some(palette) = self.palette.as_ref() else {
            return;
        };
        let mode = palette.mode;
        let query = palette.query.clone();
        let (items, mut status): (Vec<PaletteItemState>, Option<String>) = match mode {
            PaletteMode::Commands => {
                let plugin_commands = self.plugins.commands();
                let mut titles: Vec<&str> = self.commands.iter().map(|spec| spec.title).collect();
                titles.extend(plugin_commands.iter().map(|command| command.title.as_str()));
                let ranked = kurode_search::fuzzy_rank(&query, &titles, 100);
                let builtin_len = self.commands.len();
                let items = ranked
                    .into_iter()
                    .filter_map(|(index, matched)| {
                        if index < builtin_len {
                            let spec = self.commands.get(index)?;
                            Some(PaletteItemState {
                                label: spec.title.to_owned(),
                                hint: spec.shortcut.to_owned(),
                                icon: String::new(),
                                match_indices: matched.indices,
                                action: PaletteAction::Command(spec.action.clone()),
                            })
                        } else {
                            let command = plugin_commands.get(index - builtin_len)?;
                            Some(PaletteItemState {
                                label: command.title.clone(),
                                hint: command.keybinding.clone().unwrap_or_default(),
                                icon: String::new(),
                                match_indices: matched.indices,
                                action: PaletteAction::PluginCommand(command.id.clone()),
                            })
                        }
                    })
                    .collect::<Vec<_>>();
                (items, None)
            }
            PaletteMode::Files => match self.file_index.as_ref() {
                Some(index) => {
                    let matches = index.search(&query, 200);
                    let items = matches
                        .into_iter()
                        .map(|matched| PaletteItemState {
                            label: matched.relative_path,
                            hint: matched
                                .line
                                .map(|line| format!("L{line}"))
                                .unwrap_or_default(),
                            icon: String::new(),
                            match_indices: matched.match_indices,
                            action: PaletteAction::OpenFile {
                                path: matched.path,
                                line: matched.line,
                            },
                        })
                        .collect::<Vec<_>>();
                    (items, None)
                }
                None => (Vec::new(), Some("Scanning workspace files...".to_owned())),
            },
        };
        if items.is_empty() && status.is_none() {
            status = Some(match mode {
                PaletteMode::Commands => "No matching commands".to_owned(),
                PaletteMode::Files if query.is_empty() => "No files in workspace".to_owned(),
                PaletteMode::Files => "No matching files".to_owned(),
            });
        }
        if let Some(palette) = self.palette.as_mut() {
            palette.items = items;
            palette.status = status;
            palette.selected = if palette.items.is_empty() {
                0
            } else {
                palette.selected.min(palette.items.len() - 1)
            };
        }
    }

    fn palette_move(&mut self, delta: i32) {
        if let Some(palette) = self.palette.as_mut() {
            let len = palette.items.len();
            if len == 0 {
                return;
            }
            palette.selected = (palette.selected as i32 + delta).rem_euclid(len as i32) as usize;
        }
    }

    fn confirm_palette(&mut self) {
        let Some(palette) = self.palette.take() else {
            return;
        };
        let Some(item) = palette.items.get(palette.selected).cloned() else {
            return;
        };
        self.execute_palette_action(item.action);
    }

    fn execute_palette_action(&mut self, action: PaletteAction) {
        match action {
            PaletteAction::Command(action) => self.handle_action(action),
            PaletteAction::PluginCommand(id) => self.run_plugin_command(&id),
            PaletteAction::OpenFile { path, line } => {
                self.open_file(&path);
                if self.active_path_matches_target(&path) {
                    if let Some(line) = line
                        && let Some(tab) = self.active_tab_mut()
                    {
                        let last = tab.document.line_count().saturating_sub(1);
                        let line_index = line.saturating_sub(1).min(last);
                        tab.document
                            .buffer_mut()
                            .set_cursor(Position::new(line_index, 0), false);
                        tab.scroll_top = line_index.saturating_sub(2);
                    }
                    self.close_find();
                    self.reveal_cursor = true;
                }
                self.set_focus(Focus::Editor);
            }
            PaletteAction::About => {
                self.set_toast(
                    ToastLevel::Info,
                    format!(
                        "Kurode {} — zero-VRAM TUI IDE built for the AI CLI era",
                        env!("CARGO_PKG_VERSION")
                    ),
                    Duration::from_secs(4),
                );
            }
        }
    }

    fn open_top_menu(&mut self, menu: TopMenu) {
        self.close_all_lsp_popups();
        let mut items = Vec::new();
        if menu == TopMenu::Help {
            items.push(TopMenuEntry {
                label: "Command Palette".to_owned(),
                hint: "F1 / Ctrl+Shift+P".to_owned(),
                action: PaletteAction::Command(Action::OpenCommandPalette),
            });
            items.push(TopMenuEntry {
                label: "Quick Open".to_owned(),
                hint: "Ctrl+P".to_owned(),
                action: PaletteAction::Command(Action::OpenQuickOpen),
            });
            items.push(TopMenuEntry {
                label: "About Kurode".to_owned(),
                hint: String::new(),
                action: PaletteAction::About,
            });
        } else {
            for spec in &self.commands {
                if menu_for_command(spec.title) == Some(menu) {
                    items.push(TopMenuEntry {
                        label: strip_menu_prefix(spec.title).to_owned(),
                        hint: spec.shortcut.to_owned(),
                        action: PaletteAction::Command(spec.action.clone()),
                    });
                }
            }
            if menu == TopMenu::View {
                for command in self.plugins.commands() {
                    items.push(TopMenuEntry {
                        label: command.title,
                        hint: command.keybinding.unwrap_or_default(),
                        action: PaletteAction::PluginCommand(command.id),
                    });
                }
            }
        }
        self.top_menu = Some(TopMenuState {
            menu,
            selected: 0,
            items,
        });
    }

    fn top_menu_move(&mut self, delta: i32) {
        if let Some(state) = self.top_menu.as_mut() {
            let len = state.items.len();
            if len == 0 {
                return;
            }
            state.selected = (state.selected as i32 + delta).rem_euclid(len as i32) as usize;
        }
    }

    fn confirm_top_menu(&mut self) {
        let Some(state) = self.top_menu.take() else {
            return;
        };
        let Some(entry) = state.items.get(state.selected).cloned() else {
            return;
        };
        self.execute_palette_action(entry.action);
    }

    fn handle_top_menu_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.top_menu = None,
            KeyCode::Up => self.top_menu_move(-1),
            KeyCode::Down => self.top_menu_move(1),
            KeyCode::Left | KeyCode::Right if key.modifiers.is_empty() => {
                let Some(current) = self.top_menu.as_ref().map(|state| state.menu) else {
                    return;
                };
                let len = TopMenu::ALL.len();
                let index = current.index();
                let next = if key.code == KeyCode::Left {
                    (index + len - 1) % len
                } else {
                    (index + 1) % len
                };
                self.open_top_menu(TopMenu::ALL[next]);
            }
            KeyCode::Enter => self.confirm_top_menu(),
            _ => {}
        }
    }

    fn handle_top_menu_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {}
            MouseEventKind::Moved | MouseEventKind::Up(_) | MouseEventKind::Drag(_) => return,
            _ => {
                self.top_menu = None;
                return;
            }
        }
        match self.ui.hits.hit(mouse.column, mouse.row).copied() {
            Some(HitTarget::TopMenuItem { index }) => {
                if let Some(state) = self.top_menu.as_mut() {
                    state.selected = index;
                }
                self.confirm_top_menu();
            }
            Some(HitTarget::TopMenu { menu }) => {
                let same = self
                    .top_menu
                    .as_ref()
                    .is_some_and(|state| state.menu == menu);
                if same {
                    self.top_menu = None;
                } else {
                    self.open_top_menu(menu);
                }
            }
            Some(HitTarget::TopMenuPanel) => {}
            Some(
                HitTarget::TopToggleSidebar
                | HitTarget::TopToggleAiDock
                | HitTarget::TopToggleBottomPanel
                | HitTarget::TopSplitEditor
                | HitTarget::TopSearch
                | HitTarget::TopNavBack
                | HitTarget::TopNavForward,
            ) => {
                self.top_menu = None;
                self.handle_mouse_left_down(mouse);
            }
            _ => self.top_menu = None,
        }
    }

    fn handle_palette_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => self.palette = None,
            KeyCode::Up => self.palette_move(-1),
            KeyCode::Down | KeyCode::Tab => self.palette_move(1),
            KeyCode::BackTab => self.palette_move(-1),
            KeyCode::Char('p') | KeyCode::Char('P') if ctrl => self.palette_move(-1),
            KeyCode::Char('n') | KeyCode::Char('N') if ctrl => self.palette_move(1),
            KeyCode::Char('v') | KeyCode::Char('V') if ctrl && !alt => {
                if let Ok(text) = self.read_clipboard_text() {
                    let clean = sanitize_single_line_paste(&text);
                    if let Some(palette) = self.palette.as_mut() {
                        palette.query.push_str(&clean);
                        palette.selected = 0;
                    }
                    self.refresh_palette_items();
                }
            }
            KeyCode::Enter => self.confirm_palette(),
            KeyCode::Backspace => {
                let changed = self
                    .palette
                    .as_mut()
                    .is_some_and(|palette| palette.query.pop().is_some());
                if changed {
                    if let Some(palette) = self.palette.as_mut() {
                        palette.selected = 0;
                    }
                    self.refresh_palette_items();
                }
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::SUPER)
                    && ((!ctrl && !alt) || (ctrl && alt && is_altgr_symbol(ch)))
                    && !ch.is_control() =>
            {
                if let Some(palette) = self.palette.as_mut() {
                    palette.query.push(ch);
                    palette.selected = 0;
                }
                self.refresh_palette_items();
            }
            _ => {}
        }
    }

    fn handle_palette_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.palette_move(-1),
            MouseEventKind::ScrollDown => self.palette_move(1),
            MouseEventKind::Down(MouseButton::Left) => {
                match self.ui.hits.hit(mouse.column, mouse.row).copied() {
                    Some(HitTarget::PaletteItem { index }) => {
                        if let Some(palette) = self.palette.as_mut() {
                            palette.selected = index;
                        }
                        self.confirm_palette();
                    }
                    Some(HitTarget::OverlayBackdrop) => self.palette = None,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn open_global_search(&mut self) {
        self.top_menu = None;
        if let Some(mut previous) = self.global_search.take()
            && let Some(handle) = previous.handle.take()
        {
            handle.cancel();
        }
        self.global_search = Some(GlobalSearchState {
            query: String::new(),
            regex: false,
            case_sensitive: false,
            results: Vec::new(),
            selected_match: 0,
            request_id: 0,
            handle: None,
            loading: false,
            status: "Type to search...".to_owned(),
            error: None,
            truncated: false,
            completed: false,
        });
    }

    pub fn handle_search_event(&mut self, event: SearchEvent) {
        match event {
            SearchEvent::FileIndexReady { id, index } => {
                if id != self.file_index_request_id {
                    return;
                }
                self.file_index = Some(index);
                self.file_index_requested = false;
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|palette| palette.mode == PaletteMode::Files)
                {
                    self.refresh_palette_items();
                }
            }
            SearchEvent::SearchFileResult { id, result } => {
                let Some(state) = self.global_search.as_mut() else {
                    return;
                };
                if state.request_id != id {
                    return;
                }
                state.results.push(result);
                state
                    .results
                    .sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
                let total: usize = state.results.iter().map(|file| file.matches.len()).sum();
                state.selected_match = state.selected_match.min(total.saturating_sub(1));
                state.loading = true;
            }
            SearchEvent::SearchFinished { id, summary } => {
                let Some(state) = self.global_search.as_mut() else {
                    return;
                };
                if state.request_id != id {
                    return;
                }
                state.loading = false;
                state.completed = true;
                state.handle = None;
                if let Some(error) = summary.error {
                    state.error = Some(error.clone());
                    state.status = format!("Error: {error}");
                } else {
                    state.error = None;
                    state.truncated = summary.truncated;
                    state.status = format!(
                        "{} match{} in {} file{}{}",
                        summary.matches,
                        if summary.matches == 1 { "" } else { "es" },
                        summary.files,
                        if summary.files == 1 { "" } else { "s" },
                        if summary.truncated {
                            " · limit reached"
                        } else {
                            ""
                        }
                    );
                }
                let total: usize = state.results.iter().map(|file| file.matches.len()).sum();
                state.selected_match = state.selected_match.min(total.saturating_sub(1));
            }
        }
    }

    fn restart_global_search(&mut self) {
        self.search_request_id = self.search_request_id.saturating_add(1);
        let id = self.search_request_id;
        let root = self.workspace_root.clone();
        let tx = self.search_tx.clone();
        let Some(state) = self.global_search.as_mut() else {
            return;
        };
        if let Some(handle) = state.handle.take() {
            handle.cancel();
        }
        state.results.clear();
        state.selected_match = 0;
        state.error = None;
        state.truncated = false;
        state.completed = false;
        state.request_id = id;
        if state.query.is_empty() {
            state.loading = false;
            state.status = "Type to search...".to_owned();
            return;
        }
        state.loading = true;
        state.status = "Searching...".to_owned();
        let query = state.query.clone();
        let options = SearchOptions {
            regex: state.regex,
            case_sensitive: state.case_sensitive,
            ..SearchOptions::default()
        };
        state.handle = Some(kurode_search::spawn_search(root, id, query, options, tx));
    }

    fn toggle_search_case(&mut self) {
        if let Some(state) = self.global_search.as_mut() {
            state.case_sensitive = !state.case_sensitive;
        }
        self.restart_global_search();
    }

    fn toggle_search_regex(&mut self) {
        if let Some(state) = self.global_search.as_mut() {
            state.regex = !state.regex;
        }
        self.restart_global_search();
    }

    fn move_search_selection(&mut self, delta: i32) {
        let Some(state) = self.global_search.as_mut() else {
            return;
        };
        let total: usize = state.results.iter().map(|file| file.matches.len()).sum();
        if total == 0 {
            return;
        }
        state.selected_match =
            (state.selected_match as i32 + delta).clamp(0, total as i32 - 1) as usize;
    }

    fn close_global_search(&mut self) {
        if let Some(mut state) = self.global_search.take()
            && let Some(handle) = state.handle.take()
        {
            handle.cancel();
        }
    }

    fn handle_global_search_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc {
            self.close_global_search();
            return;
        }
        if let Some(ch) = altgr_char(&key) {
            if let Some(state) = self.global_search.as_mut() {
                state.query.push(ch);
            }
            self.restart_global_search();
            return;
        }
        if alt {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('C') => self.toggle_search_case(),
                KeyCode::Char('x') | KeyCode::Char('X') => self.toggle_search_regex(),
                _ => {}
            }
            return;
        }
        if ctrl {
            if matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
                && let Ok(text) = self.read_clipboard_text()
            {
                let clean = sanitize_single_line_paste(&text);
                if let Some(state) = self.global_search.as_mut() {
                    state.query.push_str(&clean);
                }
                self.restart_global_search();
            }
            return;
        }
        match key.code {
            KeyCode::Enter => self.open_selected_search_result(),
            KeyCode::Up => self.move_search_selection(-1),
            KeyCode::Down => self.move_search_selection(1),
            KeyCode::PageUp => self.move_search_selection(-10),
            KeyCode::PageDown => self.move_search_selection(10),
            KeyCode::Backspace => {
                let changed = self
                    .global_search
                    .as_mut()
                    .is_some_and(|state| state.query.pop().is_some());
                if changed {
                    self.restart_global_search();
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::SUPER) => {
                if let Some(state) = self.global_search.as_mut() {
                    state.query.push(ch);
                }
                self.restart_global_search();
            }
            _ => {}
        }
    }

    fn handle_global_search_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.move_search_selection(-1),
            MouseEventKind::ScrollDown => self.move_search_selection(1),
            MouseEventKind::Down(MouseButton::Left) => {
                match self.ui.hits.hit(mouse.column, mouse.row).copied() {
                    Some(HitTarget::SearchToggleCase) => self.toggle_search_case(),
                    Some(HitTarget::SearchToggleRegex) => self.toggle_search_regex(),
                    Some(HitTarget::SearchResult { index }) => {
                        if let Some(state) = self.global_search.as_mut() {
                            state.selected_match = index;
                        }
                        self.open_selected_search_result();
                    }
                    Some(HitTarget::OverlayBackdrop) => self.close_global_search(),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn open_selected_search_result(&mut self) {
        let Some(mut state) = self.global_search.take() else {
            return;
        };
        if let Some(handle) = state.handle.take() {
            handle.cancel();
        }
        let mut flat = 0usize;
        let mut target = None;
        'outer: for file in &state.results {
            for matched in &file.matches {
                if flat == state.selected_match {
                    target = Some((file.path.clone(), matched.clone()));
                    break 'outer;
                }
                flat += 1;
            }
        }
        let Some((path, matched)) = target else {
            return;
        };
        self.open_file(&path);
        if self.active_path_matches_target(&path) {
            self.close_find();
            if let Some(tab) = self.active_tab_mut() {
                let last_line = tab.document.line_count().saturating_sub(1);
                let line = matched.line.min(last_line);
                let buffer = tab.document.buffer_mut();
                buffer.set_cursor(Position::new(line, matched.column), false);
                if matched.length > 0 {
                    buffer.set_cursor(
                        Position::new(line, matched.column.saturating_add(matched.length)),
                        true,
                    );
                } else {
                    buffer.clear_selection();
                }
                tab.scroll_top = line.saturating_sub(2);
            }
            self.reveal_cursor = true;
        }
        self.set_focus(Focus::Editor);
    }

    fn focus_direction(&mut self, direction: Direction) {
        let area = Rect::new(0, 0, self.viewport.0.max(1), self.viewport.1.max(1));
        let layout = self.ui.layout(area);
        let current_group = self.active_group_index();
        let current_rect = match self.focus {
            Focus::Explorer => layout
                .sidebar
                .or(Some(layout.activity))
                .unwrap_or(layout.body),
            Focus::Editor => {
                if current_group == 1 {
                    layout.secondary_editor.unwrap_or(layout.editor)
                } else {
                    layout.editor
                }
            }
            Focus::AiDock => layout.ai_dock.unwrap_or(layout.body),
        };
        if current_rect.width == 0 || current_rect.height == 0 {
            return;
        }
        #[derive(Clone, Copy)]
        struct Candidate {
            focus: Focus,
            group: usize,
            rect: Rect,
        }
        let candidates = [
            layout.sidebar.map(|rect| Candidate {
                focus: Focus::Explorer,
                group: 0,
                rect,
            }),
            (layout.editor.width > 0 && layout.editor.height > 0).then_some(Candidate {
                focus: Focus::Editor,
                group: 0,
                rect: layout.editor,
            }),
            layout
                .secondary_editor
                .filter(|rect| rect.width > 0 && rect.height > 0)
                .map(|rect| Candidate {
                    focus: Focus::Editor,
                    group: 1,
                    rect,
                }),
            layout
                .ai_dock
                .filter(|rect| rect.width > 0 && rect.height > 0)
                .map(|rect| Candidate {
                    focus: Focus::AiDock,
                    group: 0,
                    rect,
                }),
        ];
        let cur_cx = current_rect.x as i32 * 2 + current_rect.width as i32;
        let cur_cy = current_rect.y as i32 * 2 + current_rect.height as i32;
        let mut best: Option<(i64, Candidate)> = None;
        for candidate in candidates.into_iter().flatten() {
            if candidate.focus == self.focus
                && (self.focus != Focus::Editor || candidate.group == current_group)
            {
                continue;
            }
            let cand_cx = candidate.rect.x as i32 * 2 + candidate.rect.width as i32;
            let cand_cy = candidate.rect.y as i32 * 2 + candidate.rect.height as i32;
            let dx = cand_cx - cur_cx;
            let dy = cand_cy - cur_cy;
            let in_direction = match direction {
                Direction::Left => dx < 0,
                Direction::Right => dx > 0,
                Direction::Up => dy < 0,
                Direction::Down => dy > 0,
            };
            if !in_direction {
                continue;
            }
            let (primary, perpendicular) = match direction {
                Direction::Left | Direction::Right => (dx.abs() as i64, dy.abs() as i64),
                Direction::Up | Direction::Down => (dy.abs() as i64, dx.abs() as i64),
            };
            let score = primary + perpendicular * 2;
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score < *best_score)
            {
                best = Some((score, candidate));
            }
        }
        if let Some((_, candidate)) = best {
            if candidate.focus == Focus::Editor {
                self.active_group = candidate.group;
                self.reveal_cursor = true;
            }
            self.set_focus(candidate.focus);
        }
    }

    fn relative_workspace_path(&self, path: &Path) -> String {
        lexical_relative_display(&self.workspace_root, path)
    }

    fn clamp_active_hunk_selection(&mut self) {
        let path = self
            .diff_view
            .as_ref()
            .map(|diff| diff.path.clone())
            .or_else(|| {
                self.active_tab()
                    .and_then(|tab| tab.document.path().map(PathBuf::from))
            });
        let Some(path) = path else {
            return;
        };
        let count = self.review.hunks(&path).map(<[Hunk]>::len).unwrap_or(0);
        let key = self.review.key(&path);
        let max = count.saturating_sub(1);
        let selected = self.hunk_selection.get(&key).copied().unwrap_or(0);
        if selected > max {
            self.hunk_selection.insert(key, max);
        }
    }

    fn ensure_visible(&mut self, area: Rect) {
        let layout = self.ui.layout(area);

        let sidebar_height = layout.sidebar_entries.height as usize;
        if sidebar_height > 0 {
            let count = self.tree.entries().len();
            let max_start = count.saturating_sub(sidebar_height);
            if self.reveal_explorer {
                self.reveal_explorer = false;
                let selected = self.tree.selected_index();
                if selected < self.explorer_scroll {
                    self.explorer_scroll = selected;
                } else if selected >= self.explorer_scroll.saturating_add(sidebar_height) {
                    self.explorer_scroll = selected.saturating_sub(sidebar_height - 1);
                }
            }
            self.explorer_scroll = self.explorer_scroll.min(max_start);
        }

        let group = self.active_group_index();
        let content = if group == 1 && layout.secondary_editor.is_some() {
            layout.secondary_editor_content
        } else {
            layout.editor_content
        };
        if content.width == 0 || content.height == 0 || !self.reveal_cursor {
            return;
        }
        self.reveal_cursor = false;
        if self.diff_view.is_some() {
            return;
        }

        let key = self
            .active_tab()
            .and_then(|tab| tab.document.path())
            .map(|path| self.review.key(path));
        let conflict = key
            .as_ref()
            .is_some_and(|key| self.pending_conflicts.contains_key(key));
        let hunks: Vec<Hunk> = key
            .as_ref()
            .and_then(|key| self.review.hunks(key))
            .map(<[Hunk]>::to_vec)
            .unwrap_or_default();
        let inline_mode =
            self.review.mode() == ReviewMode::Interactive && !hunks.is_empty() && !conflict;
        let find_rows: u16 = self
            .find
            .as_ref()
            .map(|find| if find.replace_mode { 2 } else { 1 })
            .unwrap_or(0);
        let chrome_rows: u16 = find_rows + if conflict || inline_mode { 1 } else { 0 };
        let height = content.height.saturating_sub(chrome_rows).max(1) as usize;
        let tab_width = self.config.editor.tab_size as usize;
        let active_index = self.group_active_tab(group);
        let tab = if group == 1 {
            active_index.and_then(|index| self.secondary_tabs.get_mut(index))
        } else {
            active_index.and_then(|index| self.tabs.get_mut(index))
        };
        if let Some(tab) = tab {
            let line_count = tab.document.line_count();
            let cursor = tab.document.cursor();
            let mut gutter_digits = line_count.max(1).to_string().len() as u16;
            let has_scrollbar;
            if inline_mode {
                let rows = inline_display_rows(&hunks, line_count);
                if line_count > 0 {
                    tab.scroll_top = tab.scroll_top.min(line_count - 1);
                } else {
                    tab.scroll_top = 0;
                }
                let cursor_row = doc_row(&rows, cursor.line).unwrap_or(0);
                let mut scroll = tab.scroll_top;
                let mut start = inline_start_row(&rows, scroll, height);
                if cursor_row < start {
                    scroll = cursor.line;
                } else if cursor_row >= start.saturating_add(height) {
                    scroll = cursor.line.saturating_sub(height.saturating_sub(1));
                    loop {
                        start = inline_start_row(&rows, scroll, height);
                        if cursor_row < start.saturating_add(height) || scroll >= cursor.line {
                            break;
                        }
                        scroll = scroll.saturating_add(1);
                    }
                }
                if line_count > 0 {
                    tab.scroll_top = scroll.min(line_count - 1);
                } else {
                    tab.scroll_top = 0;
                }
                has_scrollbar = false;
                let max_old = hunks
                    .iter()
                    .filter_map(|hunk| hunk.old_start.checked_add(hunk.old_len))
                    .max()
                    .unwrap_or(0);
                gutter_digits = line_count.max(max_old).max(1).to_string().len() as u16;
            } else {
                let max_top = line_count.saturating_sub(height);
                if cursor.line < tab.scroll_top {
                    tab.scroll_top = cursor.line;
                } else if cursor.line >= tab.scroll_top.saturating_add(height) {
                    tab.scroll_top = cursor.line.saturating_add(1).saturating_sub(height);
                }
                tab.scroll_top = tab.scroll_top.min(max_top);
                let raw_content_width = content
                    .width
                    .saturating_sub(gutter_digits.saturating_add(3).min(content.width));
                has_scrollbar = line_count > height && raw_content_width >= 4;
            }

            let gutter_width = gutter_digits.saturating_add(3).min(content.width);
            let raw_content_width = content.width.saturating_sub(gutter_width);
            let content_width = if has_scrollbar {
                raw_content_width.saturating_sub(1) as usize
            } else {
                raw_content_width as usize
            };
            if content_width > 0 {
                let buffer = tab.document.buffer();
                let cursor_visual = buffer.visual_col(cursor.line, cursor.col, tab_width);
                let line_visual =
                    buffer.visual_col(cursor.line, buffer.line_len(cursor.line), tab_width);
                let max_left = line_visual.saturating_sub(content_width).saturating_add(1);
                if cursor_visual < tab.scroll_left {
                    tab.scroll_left = cursor_visual;
                } else if cursor_visual >= tab.scroll_left.saturating_add(content_width) {
                    tab.scroll_left = cursor_visual
                        .saturating_add(1)
                        .saturating_sub(content_width);
                }
                tab.scroll_left = tab.scroll_left.min(max_left);
            }
        }
    }

    fn active_document_path(&self) -> Option<PathBuf> {
        self.active_tab()
            .and_then(|tab| tab.document.path().map(PathBuf::from))
    }

    fn review_target_path(&self) -> Option<PathBuf> {
        if let Some(diff) = &self.diff_view {
            Some(diff.path.clone())
        } else {
            self.active_document_path()
                .map(|path| self.review.key(&path))
        }
    }

    fn selected_hunk_index(&self, path: &Path) -> usize {
        let key = self.review.key(path);
        self.hunk_selection.get(&key).copied().unwrap_or(0)
    }

    fn set_selected_hunk(&mut self, path: &Path, index: usize) {
        let key = self.review.key(path);
        self.hunk_selection.insert(key, index);
    }

    /// Handle debounced filesystem batches and background refresh results.
    pub fn handle_review_event(&mut self, event: ReviewEvent) {
        match event {
            ReviewEvent::FilesChanged(paths) => {
                let (refreshed, errors) = self.review.refresh_paths_local_report(&paths);
                for review in refreshed {
                    self.apply_external_review(review);
                }
                if let Some(first) = errors.first() {
                    let extra = if errors.len() > 1 {
                        format!(" (+{} more)", errors.len() - 1)
                    } else {
                        String::new()
                    };
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("Review refresh warning: {first}{extra}"),
                        Duration::from_secs(4),
                    );
                }
                self.schedule_tree_refresh();
                self.schedule_git_refresh();
                self.file_index = None;
                self.file_index_requested = false;
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|palette| palette.mode == PaletteMode::Files)
                {
                    self.request_file_index();
                    self.refresh_palette_items();
                }
            }
            ReviewEvent::GitStatus(status) => {
                self.review.apply_git_status(status);
                self.git_refresh_pending = false;
                if self.git_refresh_again {
                    self.git_refresh_again = false;
                    self.schedule_git_refresh();
                }
            }
            ReviewEvent::TreeRefreshed(tree) => {
                self.tree_refresh_pending = false;
                let generation_unchanged =
                    self.tree_refresh_generation == self.tree_view_generation;
                if generation_unchanged || tree_refresh_adoptable(&self.tree, &tree) {
                    self.tree = tree;
                } else {
                    // The user changed expansion/selection while the refresh
                    // ran; discard the snapshot and refresh again.
                    self.tree_refresh_again = true;
                }
                if self.tree_refresh_again {
                    self.tree_refresh_again = false;
                    self.schedule_tree_refresh();
                }
            }
        }
    }

    fn save_layout_preferences(&self) {
        save_layout_preferences(&self.config_dir, &self.ui.layout_state);
    }

    fn schedule_git_refresh(&mut self) {
        if self.git_refresh_pending {
            self.git_refresh_again = true;
            return;
        }
        self.git_refresh_pending = true;
        self.git_refresh_again = false;
        let root = self.workspace_root.clone();
        let tx = self.review_tx.clone();
        std::thread::spawn(move || {
            let status = kurode_review::compute_git_status(&root);
            let _ = tx.send(ReviewEvent::GitStatus(status));
        });
    }

    fn schedule_tree_refresh(&mut self) {
        if self.tree_refresh_pending {
            self.tree_refresh_again = true;
            return;
        }
        self.tree_refresh_pending = true;
        self.tree_refresh_again = false;
        self.tree_refresh_generation = self.tree_view_generation;
        let mut tree = self.tree.clone();
        let tx = self.review_tx.clone();
        std::thread::spawn(move || {
            let _ = tree.refresh();
            // Always report completion (including refresh failures) so the
            // pending flag is cleared and the UI can retry on later events.
            let _ = tx.send(ReviewEvent::TreeRefreshed(tree));
        });
    }

    fn apply_external_review(&mut self, incoming: FileReview) {
        let primary_indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                tab.document
                    .path()
                    .is_some_and(|path| paths_match(path, &incoming.path))
            })
            .map(|(index, _)| index)
            .collect();
        let secondary_indices: Vec<usize> = self
            .secondary_tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                tab.document
                    .path()
                    .is_some_and(|path| paths_match(path, &incoming.path))
            })
            .map(|(index, _)| index)
            .collect();
        if primary_indices.is_empty() && secondary_indices.is_empty() {
            return;
        }
        let key = self.review.key(&incoming.path);
        let disk_text = incoming.disk_text.clone();
        let line_ending = incoming.line_ending;
        let mut conflict = false;
        let mut reloaded = false;
        for (group, indices) in [(0usize, primary_indices), (1, secondary_indices)] {
            for index in indices {
                let tabs = if group == 0 {
                    &mut self.tabs
                } else {
                    &mut self.secondary_tabs
                };
                let Some(tab) = tabs.get_mut(index) else {
                    continue;
                };
                let same_as_buffer = tab.document.text() == disk_text;
                if same_as_buffer {
                    continue;
                }
                if tab.document.is_dirty() || !self.config.editor.auto_reload_clean_buffers {
                    conflict = true;
                    continue;
                }
                tab.document
                    .replace_normalized_clean(&disk_text, line_ending);
                tab.invalidate_syntax();
                reloaded = true;
            }
        }
        if conflict {
            self.pending_conflicts.insert(
                key,
                PendingConflict {
                    path: incoming.path.clone(),
                    incoming,
                },
            );
        } else {
            self.pending_conflicts.remove(&key);
            if reloaded {
                self.reveal_cursor = true;
                self.sync_lsp_changed(&incoming.path, &disk_text);
            }
        }
    }

    fn build_context_reference(&self) -> Result<String, String> {
        match self.focus {
            Focus::Explorer => {
                let Some(entry) = self.tree.selected() else {
                    return Err("No file selected in Explorer".to_owned());
                };
                let mut relative = self.relative_workspace_path(&entry.path);
                if relative.is_empty() {
                    relative = ".".to_owned();
                }
                if entry.is_dir && !relative.ends_with('/') {
                    relative.push('/');
                }
                Ok(format!("@{relative} "))
            }
            Focus::Editor => self.build_editor_context_reference(),
            Focus::AiDock => Err("Focus is in the AI terminal".to_owned()),
        }
    }

    fn build_editor_context_reference(&self) -> Result<String, String> {
        let Some(tab) = self.active_tab() else {
            return Err("No active file for context injection".to_owned());
        };
        let Some(path) = tab.document.path() else {
            return Err("Active buffer has no file path".to_owned());
        };
        let relative = self.relative_workspace_path(path);
        if relative.is_empty() {
            return Err("Active file is outside the workspace".to_owned());
        }
        let buffer = tab.document.buffer();
        if let Some(selection) = buffer.selection() {
            let start_line = selection.start.line;
            let end_line = if selection.end.col == 0 && selection.end.line > start_line {
                selection.end.line - 1
            } else {
                selection.end.line
            };
            return Ok(if start_line == end_line {
                format!("@{relative}:L{} ", start_line + 1)
            } else {
                format!("@{relative}:L{}-L{} ", start_line + 1, end_line + 1)
            });
        }
        Ok(match self.config.editor.context_injection {
            ContextInjectionMode::Line => {
                format!("@{relative}:L{} ", buffer.cursor().line + 1)
            }
            ContextInjectionMode::File => format!("@{relative} "),
        })
    }

    fn inject_context_to_ai(&mut self) {
        let reference = match self.build_context_reference() {
            Ok(reference) => reference,
            Err(message) => {
                self.set_toast(ToastLevel::Warn, message, Duration::from_secs(3));
                return;
            }
        };
        let Some(id) = self.active_terminal else {
            self.set_toast(
                ToastLevel::Warn,
                "No active AI CLI terminal to receive context",
                Duration::from_secs(3),
            );
            return;
        };
        let _ = self.terminals.scroll_to_bottom(id);
        if let Err(error) = self.terminals.paste(id, &reference) {
            self.set_toast(
                ToastLevel::Warn,
                format!("Context injection failed: {error}"),
                Duration::from_secs(3),
            );
            return;
        }
        self.set_focus(Focus::AiDock);
    }

    fn toggle_review_mode(&mut self) {
        let mode = self.review.toggle_mode();
        self.config.review.mode = mode;
        self.clamp_active_hunk_selection();
        let label = match mode {
            ReviewMode::Passive => "Passive",
            ReviewMode::Interactive => "Interactive",
        };
        self.set_toast(
            ToastLevel::Info,
            format!("Review mode: {label}"),
            Duration::from_secs(2),
        );
    }

    fn conflict_for_target(&self) -> Option<&PendingConflict> {
        let path = self.review_target_path()?;
        let key = self.review.key(&path);
        self.pending_conflicts.get(&key)
    }

    fn target_tab_is_dirty(&self) -> bool {
        let Some(path) = self.review_target_path() else {
            return false;
        };
        self.tabs
            .iter()
            .chain(self.secondary_tabs.iter())
            .any(|tab| {
                tab.document
                    .path()
                    .is_some_and(|tab_path| paths_match(tab_path, &path))
                    && tab.document.is_dirty()
            })
    }

    fn accept_selected_hunk(&mut self) {
        if self.review.mode() != ReviewMode::Interactive {
            self.notify_planned("Switch to Interactive review (Alt+R) to accept hunks");
            return;
        }
        if self.conflict_for_target().is_some() {
            self.set_toast(
                ToastLevel::Warn,
                "Resolve the file conflict first",
                Duration::from_secs(3),
            );
            return;
        }
        let Some(path) = self.review_target_path() else {
            return;
        };
        let count = self.review.hunks(&path).map(<[Hunk]>::len).unwrap_or(0);
        if count == 0 {
            self.set_toast(ToastLevel::Info, "No pending hunks", Duration::from_secs(2));
            return;
        }
        let index = self.selected_hunk_index(&path).min(count - 1);
        match self.review.accept_hunk(&path, index) {
            Ok(updated) => {
                let remaining = updated.hunks.len();
                let next = index.min(remaining.saturating_sub(1));
                self.set_selected_hunk(&path, next);
                self.sync_diff_scroll_to_selected_hunk();
                self.schedule_git_refresh();
                self.set_toast(
                    ToastLevel::Info,
                    format!("Accepted hunk {} · {remaining} remaining", index + 1),
                    Duration::from_secs(2),
                );
            }
            Err(error) => self.set_toast(
                ToastLevel::Error,
                format!("Accept hunk failed: {error}"),
                Duration::from_secs(4),
            ),
        }
    }

    fn reject_selected_hunk(&mut self) {
        if self.conflict_for_target().is_some() {
            self.set_toast(
                ToastLevel::Warn,
                "Resolve the file conflict first",
                Duration::from_secs(3),
            );
            return;
        }
        if self.review.mode() == ReviewMode::Passive && self.diff_view.is_none() {
            self.notify_planned("Open Diff (Alt+D) or switch to Interactive (Alt+R) to revert");
            return;
        }
        if self.target_tab_is_dirty() {
            self.set_toast(
                ToastLevel::Warn,
                "Unsaved edits present — save before reverting a hunk",
                Duration::from_secs(3),
            );
            return;
        }
        let Some(path) = self.review_target_path() else {
            return;
        };
        let count = self.review.hunks(&path).map(<[Hunk]>::len).unwrap_or(0);
        if count == 0 {
            self.set_toast(ToastLevel::Info, "No pending hunks", Duration::from_secs(2));
            return;
        }
        let index = self.selected_hunk_index(&path).min(count - 1);
        match self.review.reject_hunk(&path, index) {
            Ok(updated) => {
                self.apply_rejected_disk_result(&updated);
                let remaining = updated.hunks.len();
                let next = index.min(remaining.saturating_sub(1));
                self.set_selected_hunk(&path, next);
                self.sync_diff_scroll_to_selected_hunk();
                self.schedule_git_refresh();
                self.set_toast(
                    ToastLevel::Info,
                    format!("Reverted hunk {} · {remaining} remaining", index + 1),
                    Duration::from_secs(2),
                );
            }
            Err(error) => self.set_toast(
                ToastLevel::Error,
                format!("Reject hunk failed: {error}"),
                Duration::from_secs(4),
            ),
        }
    }

    fn accept_all_hunks(&mut self) {
        if self.review.mode() != ReviewMode::Interactive {
            self.notify_planned("Switch to Interactive review (Alt+R) to accept changes");
            return;
        }
        if self.conflict_for_target().is_some() {
            self.set_toast(
                ToastLevel::Warn,
                "Resolve the file conflict first",
                Duration::from_secs(3),
            );
            return;
        }
        let Some(path) = self.review_target_path() else {
            return;
        };
        match self.review.accept_all(&path) {
            Ok(updated) => {
                let key = self.review.key(&updated.path);
                self.hunk_selection.insert(key, 0);
                self.schedule_git_refresh();
                self.set_toast(
                    ToastLevel::Info,
                    "Accepted all hunks in file",
                    Duration::from_secs(2),
                );
            }
            Err(error) => self.set_toast(
                ToastLevel::Error,
                format!("Accept all failed: {error}"),
                Duration::from_secs(4),
            ),
        }
    }

    fn reject_all_hunks(&mut self) {
        if self.conflict_for_target().is_some() {
            self.set_toast(
                ToastLevel::Warn,
                "Resolve the file conflict first",
                Duration::from_secs(3),
            );
            return;
        }
        if self.review.mode() == ReviewMode::Passive && self.diff_view.is_none() {
            self.notify_planned("Open Diff (Alt+D) or switch to Interactive (Alt+R) to revert");
            return;
        }
        if self.target_tab_is_dirty() {
            self.set_toast(
                ToastLevel::Warn,
                "Unsaved edits present — save before reverting the file",
                Duration::from_secs(3),
            );
            return;
        }
        let Some(path) = self.review_target_path() else {
            return;
        };
        match self.review.reject_all(&path) {
            Ok(updated) => {
                self.apply_rejected_disk_result(&updated);
                let key = self.review.key(&updated.path);
                self.hunk_selection.insert(key, 0);
                self.schedule_git_refresh();
                self.set_toast(
                    ToastLevel::Info,
                    "Reverted all hunks in file",
                    Duration::from_secs(2),
                );
            }
            Err(error) => self.set_toast(
                ToastLevel::Error,
                format!("Revert all failed: {error}"),
                Duration::from_secs(4),
            ),
        }
    }

    fn apply_rejected_disk_result(&mut self, updated: &FileReview) {
        let key = self.review.key(&updated.path);
        self.pending_conflicts.remove(&key);
        for tabs in [&mut self.tabs, &mut self.secondary_tabs] {
            for tab in tabs.iter_mut() {
                if tab
                    .document
                    .path()
                    .is_some_and(|path| paths_match(path, &updated.path))
                {
                    tab.document
                        .replace_normalized_clean(&updated.disk_text, updated.line_ending);
                    tab.invalidate_syntax();
                }
            }
        }
        self.sync_lsp_changed(&updated.path, &updated.disk_text);
        self.reveal_cursor = true;
    }

    fn navigate_hunk(&mut self, delta: i32) {
        let Some(path) = self.review_target_path() else {
            return;
        };
        let count = self.review.hunks(&path).map(<[Hunk]>::len).unwrap_or(0);
        if count == 0 {
            return;
        }
        let current = self.selected_hunk_index(&path) as i32;
        let next = (current + delta).rem_euclid(count as i32) as usize;
        self.set_selected_hunk(&path, next);
        if self.diff_view.is_none() {
            let target_line = self
                .review
                .hunks(&path)
                .and_then(|hunks| hunks.get(next))
                .map(|hunk| hunk.new_start);
            let inline = self.review.mode() == ReviewMode::Interactive;
            if let Some(target_line) = target_line {
                for tab in self
                    .tabs
                    .iter_mut()
                    .chain(self.secondary_tabs.iter_mut())
                    .filter(|tab| {
                        tab.document
                            .path()
                            .is_some_and(|tab_path| paths_match(tab_path, &path))
                    })
                {
                    tab.scroll_top = if inline {
                        target_line
                    } else {
                        target_line.saturating_sub(2)
                    };
                }
            }
            self.reveal_cursor = false;
        } else {
            self.sync_diff_scroll_to_selected_hunk();
        }
    }

    fn diff_body_height(&self) -> usize {
        let group = self.active_group_index();
        let find_rows = self
            .find
            .as_ref()
            .map(|find| if find.replace_mode { 2 } else { 1 })
            .unwrap_or(0);
        self.ui
            .last_layout
            .map(|layout| {
                let content = if group == 1 && layout.secondary_editor.is_some() {
                    layout.secondary_editor_content
                } else {
                    layout.editor_content
                };
                content.height.saturating_sub(2 + find_rows).max(1) as usize
            })
            .unwrap_or(10)
    }

    fn diff_max_scroll(&self, path: &Path, layout: DiffLayout) -> usize {
        let Some(hunks) = self.review.hunks(path) else {
            return 0;
        };
        let (total_rows, _) = diff_view_row_layout(hunks, layout);
        total_rows.saturating_sub(self.diff_body_height())
    }

    fn sync_diff_scroll_to_selected_hunk(&mut self) {
        let Some(diff) = self.diff_view.as_ref() else {
            return;
        };
        let path = diff.path.clone();
        let layout = diff.layout;
        let selected = self.selected_hunk_index(&path);
        let target = self
            .review
            .hunks(&path)
            .map(|hunks| {
                let (total_rows, starts) = diff_view_row_layout(hunks, layout);
                let idx = selected.min(starts.len().saturating_sub(1));
                let start = starts.get(idx).copied().unwrap_or(0);
                let max_scroll = total_rows.saturating_sub(self.diff_body_height());
                start.min(max_scroll)
            })
            .unwrap_or(0);
        if let Some(diff) = self.diff_view.as_mut() {
            diff.scroll = target;
        }
    }

    fn scroll_diff_view(&mut self, delta: i32) {
        let Some(diff) = self.diff_view.as_ref() else {
            return;
        };
        let max_scroll = self.diff_max_scroll(&diff.path, diff.layout);
        if let Some(diff) = self.diff_view.as_mut() {
            diff.scroll = (diff.scroll as i32 + delta).clamp(0, max_scroll as i32) as usize;
        }
    }

    fn scroll_diff_view_to(&mut self, target: usize) {
        let Some(diff) = self.diff_view.as_ref() else {
            return;
        };
        let max_scroll = self.diff_max_scroll(&diff.path, diff.layout);
        if let Some(diff) = self.diff_view.as_mut() {
            diff.scroll = target.min(max_scroll);
        }
    }

    fn open_diff_view(&mut self) {
        let Some(path) = self.active_document_path() else {
            self.set_toast(
                ToastLevel::Warn,
                "No active file to diff",
                Duration::from_secs(3),
            );
            return;
        };
        let key = self.review.key(&path);
        if self.review.file_review(&key).is_none() {
            self.set_toast(
                ToastLevel::Warn,
                "No review snapshot for the active file",
                Duration::from_secs(3),
            );
            return;
        }
        let layout = self
            .diff_view
            .as_ref()
            .map(|diff| diff.layout)
            .unwrap_or_default();
        let relative = self.relative_workspace_path(&path);
        self.diff_view = Some(DiffViewState {
            path: key,
            relative,
            layout,
            scroll: 0,
        });
        self.sync_diff_scroll_to_selected_hunk();
        self.reveal_cursor = true;
    }

    fn close_diff_view(&mut self) {
        self.diff_view = None;
        self.reveal_cursor = true;
    }

    fn toggle_diff_layout(&mut self) {
        if let Some(diff) = self.diff_view.as_mut() {
            diff.layout = diff.layout.toggle();
        }
        self.sync_diff_scroll_to_selected_hunk();
    }

    fn reset_baseline_to_head(&mut self) {
        let Some(path) = self.review_target_path() else {
            return;
        };
        match self.review.reset_baseline_to_head(&path) {
            Ok(updated) => {
                let key = self.review.key(&updated.path);
                self.hunk_selection.insert(key, 0);
                self.schedule_git_refresh();
                self.set_toast(
                    ToastLevel::Info,
                    "Review baseline reset to HEAD",
                    Duration::from_secs(2),
                );
            }
            Err(error) => self.set_toast(
                ToastLevel::Warn,
                format!("Reset baseline failed: {error}"),
                Duration::from_secs(4),
            ),
        }
    }

    fn conflict_reload(&mut self) {
        let Some(conflict) = self.conflict_for_target().cloned() else {
            return;
        };
        let key = self.review.key(&conflict.path);
        self.pending_conflicts.remove(&key);
        let mut reloaded_name = None;
        for tabs in [&mut self.tabs, &mut self.secondary_tabs] {
            for tab in tabs.iter_mut() {
                if tab
                    .document
                    .path()
                    .is_some_and(|path| paths_match(path, &conflict.path))
                {
                    tab.document.replace_normalized_clean(
                        &conflict.incoming.disk_text,
                        conflict.incoming.line_ending,
                    );
                    tab.invalidate_syntax();
                    reloaded_name = Some(tab.document.file_name());
                }
            }
        }
        if let Some(name) = reloaded_name {
            self.reveal_cursor = true;
            self.sync_lsp_changed(&conflict.path, &conflict.incoming.disk_text);
            self.set_toast(
                ToastLevel::Info,
                format!("Reloaded {name}"),
                Duration::from_secs(2),
            );
        }
    }

    fn conflict_keep_mine(&mut self) {
        let Some(path) = self.review_target_path() else {
            return;
        };
        let key = self.review.key(&path);
        if self.pending_conflicts.remove(&key).is_some() {
            self.set_toast(
                ToastLevel::Info,
                "Kept local buffer (disk changes remain available in Diff)",
                Duration::from_secs(3),
            );
        }
    }

    fn conflict_open_diff(&mut self) {
        let Some(conflict) = self.conflict_for_target().cloned() else {
            return;
        };
        let key = self.review.key(&conflict.path);
        let layout = self
            .diff_view
            .as_ref()
            .map(|diff| diff.layout)
            .unwrap_or_default();
        let relative = self.relative_workspace_path(&conflict.path);
        self.diff_view = Some(DiffViewState {
            path: key,
            relative,
            layout,
            scroll: 0,
        });
        self.sync_diff_scroll_to_selected_hunk();
        self.reveal_cursor = true;
    }

    fn clear_review_state_for_path(&mut self, path: &Path) {
        let key = self.review.key(path);
        self.review.forget_file(path);
        self.pending_conflicts.remove(&key);
        self.hunk_selection.remove(&key);
        if self.diff_view.as_ref().is_some_and(|diff| diff.path == key) {
            self.diff_view = None;
        }
    }

    // ------------------------------------------------------------------
    // Event input
    // ------------------------------------------------------------------

    pub fn handle_crossterm_event(&mut self, event: CrosstermEvent) -> bool {
        match event {
            CrosstermEvent::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    return false;
                }
                self.handle_key(key);
                true
            }
            CrosstermEvent::Mouse(mouse) => self.handle_mouse(mouse),
            CrosstermEvent::Paste(text) => {
                self.handle_paste_event(text);
                true
            }
            CrosstermEvent::Resize(cols, rows) => {
                self.viewport = (cols.max(1), rows.max(1));
                self.reveal_cursor = true;
                self.schedule_pty_resize();
                true
            }
            CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => false,
        }
    }

    pub fn handle_terminal_event(&mut self, event: TerminalEvent) {
        match event {
            TerminalEvent::Output { id } => {
                self.terminals.acknowledge_output(id);
                self.poll_terminal_activity();
            }
            TerminalEvent::Bell { id } | TerminalEvent::Notification { id } => {
                if self.focus == Focus::AiDock && self.active_terminal == Some(id) {
                    self.terminals.clear_attention(id);
                }
                self.poll_terminal_activity();
            }
            TerminalEvent::Title { .. } => {}
            TerminalEvent::ClipboardStore { id, text } => {
                if !self.config.terminal.allow_pty_clipboard {
                    return;
                }
                let limit = self.config.terminal.osc52_max_bytes;
                let encoded_len = clipboard::osc52_encoded_len(&text);
                if encoded_len > limit {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!(
                            "Ignored OSC 52 clipboard payload ({} bytes > limit {} bytes)",
                            encoded_len, limit
                        ),
                        Duration::from_secs(3),
                    );
                    return;
                }
                self.terminals.set_clipboard_text(id, &text);
                self.cache_clipboard_text(&text);
                if let Some(error) = self.copy_to_clipboard(&text) {
                    self.set_toast(
                        ToastLevel::Warn,
                        format!("System clipboard unavailable: {error}"),
                        Duration::from_secs(3),
                    );
                }
            }
            TerminalEvent::Exited { .. } => {
                self.poll_terminal_activity();
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && normalize_key_event(&key).as_deref() == Some("Ctrl+Q")
        {
            self.request_quit();
            return;
        }
        if self.top_menu.is_some() {
            self.handle_top_menu_key(key);
            return;
        }
        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }
        if self.palette.is_some() {
            self.handle_palette_key(key);
            return;
        }
        if self.global_search.is_some() {
            self.handle_global_search_key(key);
            return;
        }
        if self.focus == Focus::Editor {
            if self.rename_prompt.is_some() {
                self.handle_rename_key(key);
                return;
            }
            if self.code_actions.is_some() {
                self.handle_code_action_key(key);
                return;
            }
            if self.completion.is_some() {
                self.handle_completion_key(key);
                return;
            }
        }
        if self.find.is_some() && key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.close_find();
            if self.focus != Focus::Editor {
                self.set_focus(Focus::Editor);
            }
            return;
        }
        if self.focus == Focus::Editor && self.find.is_some() {
            self.handle_find_key(key);
            return;
        }
        if self.focus == Focus::Editor && self.hover.is_some() {
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.close_hover();
                return;
            }
            self.close_hover();
        }
        if self.focus == Focus::Editor
            && self.signature.is_some()
            && key.code == KeyCode::Esc
            && key.modifiers.is_empty()
        {
            self.close_signature();
            return;
        }
        if self.problems_focused && self.problems_panel_visible() {
            if let Some(chord) = normalize_key_event(&key)
                && self.handle_chord_action(&chord, &key)
            {
                return;
            }
            self.handle_problems_key(key);
            return;
        }
        if self.problems_focused {
            self.problems_focused = false;
        }
        if self.focus == Focus::AiDock {
            self.handle_terminal_key(key);
            return;
        }
        if self.diff_view.is_some() {
            if key.code == KeyCode::Esc {
                self.handle_action(Action::ReviewCloseDiff);
                return;
            }
            if let Some(chord) = normalize_key_event(&key)
                && self.handle_chord_action(&chord, &key)
            {
                return;
            }
            if self.focus == Focus::Explorer {
                self.handle_explorer_key(key);
            } else if key.modifiers.is_empty() {
                let page = self.diff_body_height().saturating_sub(1).max(1) as i32;
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => self.scroll_diff_view(-1),
                    KeyCode::Down | KeyCode::Char('j') => self.scroll_diff_view(1),
                    KeyCode::PageUp => self.scroll_diff_view(-page),
                    KeyCode::PageDown => self.scroll_diff_view(page),
                    KeyCode::Home => self.scroll_diff_view_to(0),
                    KeyCode::End => self.scroll_diff_view_to(usize::MAX),
                    _ => {}
                }
            }
            return;
        }
        self.handle_application_key(key);
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.cancel_overlay(),
            KeyCode::Char('c') | KeyCode::Char('C') if ctrl => self.cancel_overlay(),
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(-1);
                }
                self.preview_theme_if_active();
            }
            KeyCode::Down | KeyCode::Tab => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(1);
                }
                self.preview_theme_if_active();
            }
            KeyCode::Char('k') if key.modifiers.is_empty() => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(-1);
                }
                self.preview_theme_if_active();
            }
            KeyCode::Char('j') if key.modifiers.is_empty() => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(1);
                }
                self.preview_theme_if_active();
            }
            KeyCode::Enter => self.confirm_overlay(),
            _ => {}
        }
    }

    fn handle_terminal_key(&mut self, key: KeyEvent) {
        if let Some(chord) = normalize_key_event(&key)
            && self.escape_hatches.contains(&chord)
        {
            if !self.handle_chord_action(&chord, &key) {
                self.notify_planned(&format!(
                    "Escape hatch '{chord}' is not bound to a command yet"
                ));
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if shift
            && !ctrl
            && !alt
            && let Some(id) = self.active_terminal
            && let Some(modes) = self.terminals.modes(id)
            && !modes.alt_screen
        {
            let page = self
                .ui
                .last_layout
                .map(|layout| layout.dock_content.height.saturating_sub(2).max(1) as i32)
                .unwrap_or(10);
            match key.code {
                KeyCode::PageUp => {
                    let _ = self.terminals.scroll(id, page);
                    return;
                }
                KeyCode::PageDown => {
                    let _ = self.terminals.scroll(id, -page);
                    return;
                }
                KeyCode::End => {
                    let _ = self.terminals.scroll_to_bottom(id);
                    return;
                }
                _ => {}
            }
        }
        if ctrl && !alt && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
            self.paste_clipboard_into_terminal();
            return;
        }
        self.send_terminal_key(&key);
    }

    fn send_terminal_key(&self, key: &KeyEvent) {
        let Some(id) = self.active_terminal else {
            return;
        };
        let modes = self.terminals.modes(id).unwrap_or_default();
        if let Some(bytes) = encode_key_event(key, &modes) {
            let _ = self.terminals.scroll_to_bottom(id);
            let _ = self.terminals.write(id, &bytes);
        }
    }

    fn handle_application_key(&mut self, key: KeyEvent) {
        if self.focus == Focus::Editor {
            self.reveal_cursor = true;
        }
        if let Some(chord) = normalize_key_event(&key)
            && self.handle_chord_action(&chord, &key)
        {
            return;
        }
        match self.focus {
            Focus::Explorer => self.handle_explorer_key(key),
            Focus::Editor => self.handle_editor_key(key),
            Focus::AiDock => self.handle_terminal_key(key),
        }
    }

    /// Handle global/application chords. Returns true if the chord was consumed.
    fn handle_chord_action(&mut self, chord: &str, _key: &KeyEvent) -> bool {
        let now = Instant::now();
        if let Some(at) = self.pending_ctrl_k.take()
            && now.duration_since(at) <= Duration::from_secs(2)
            && chord == "Ctrl+I"
        {
            self.handle_action(Action::ShowHover);
            return true;
        }
        if chord == "Ctrl+K" {
            self.pending_ctrl_k = Some(now);
            return true;
        }
        match chord {
            "Ctrl+Q" => self.request_quit(),
            "Ctrl+S" => self.handle_action(Action::Save),
            "Ctrl+B" => self.handle_action(Action::ToggleSidebar),
            "Ctrl+`" => self.handle_action(Action::FocusDock),
            "Ctrl+Shift+`" | "Ctrl+Shift+~" | "Ctrl+~" => {
                self.handle_action(Action::NewTerminalPicker);
            }
            "Alt+T" => self.handle_action(Action::OpenThemePicker),
            "Ctrl+J" => self.handle_action(Action::ToggleBottomPanel),
            "Ctrl+Shift+M" => self.handle_action(Action::ToggleDockMaximize),
            "Ctrl+Shift+B" => self.handle_action(Action::ToggleDockVisible),
            "Alt+Left" => self.handle_action(Action::FocusDirection(Direction::Left)),
            "Alt+Right" => self.handle_action(Action::FocusDirection(Direction::Right)),
            "Alt+Up" => self.handle_action(Action::FocusDirection(Direction::Up)),
            "Alt+Down" => self.handle_action(Action::FocusDirection(Direction::Down)),
            "Alt+1" => self.handle_action(Action::Focus(Focus::Explorer)),
            "Alt+2" => self.handle_action(Action::Focus(Focus::Editor)),
            "Alt+3" => self.handle_action(Action::Focus(Focus::AiDock)),
            "Ctrl+Tab" => {
                if self.focus != Focus::AiDock {
                    self.handle_action(Action::TabNext);
                }
            }
            "Ctrl+Shift+Tab" | "Ctrl+Shift+BackTab" | "Ctrl+BackTab" => {
                if self.focus != Focus::AiDock {
                    self.handle_action(Action::TabPrevious);
                }
            }
            "Ctrl+W" => {
                if self.focus != Focus::AiDock {
                    self.handle_action(Action::TabClose);
                }
            }
            "Ctrl+Z" if self.focus == Focus::Editor => {
                self.handle_action(Action::Undo);
            }
            "Ctrl+Y" | "Ctrl+Shift+Z" if self.focus == Focus::Editor => {
                self.handle_action(Action::Redo);
            }
            "Ctrl+A" if self.focus == Focus::Editor => {
                self.handle_action(Action::SelectAll);
            }
            "F1" | "Ctrl+Shift+P" => {
                self.handle_action(Action::OpenCommandPalette);
            }
            "Ctrl+P" | "Alt+P" => {
                self.handle_action(Action::OpenQuickOpen);
            }
            "Ctrl+F" => {
                self.handle_action(Action::OpenFind);
            }
            "Ctrl+H" => {
                self.handle_action(Action::OpenReplace);
            }
            "Ctrl+Shift+F" | "Alt+Shift+F" => {
                self.handle_action(Action::OpenGlobalSearch);
            }
            "Ctrl+\\" => {
                self.handle_action(Action::SplitEditorVertical);
            }
            "Ctrl+L" => {
                self.handle_action(Action::InjectContext);
            }
            "Alt+R" => self.handle_action(Action::ToggleReviewMode),
            "Alt+Y" => self.handle_action(Action::ReviewAcceptHunk),
            "Alt+N" => self.handle_action(Action::ReviewRejectHunk),
            "Alt+[" => self.handle_action(Action::ReviewPreviousHunk),
            "Alt+]" => self.handle_action(Action::ReviewNextHunk),
            "Alt+Shift+Y" => self.handle_action(Action::ReviewAcceptAll),
            "Alt+Shift+N" => self.handle_action(Action::ReviewRejectAll),
            "Alt+D" => self.handle_action(Action::ReviewOpenDiff),
            "Alt+V" => self.handle_action(Action::ReviewToggleDiffStyle),
            "Alt+Shift+R" => self.handle_action(Action::ReviewResetBaseline),
            "F12" => self.handle_action(Action::GoToDefinition),
            "Alt+E" => self.handle_action(Action::ToggleProblems),
            "Alt+-" => self.handle_action(Action::NavigateBack),
            "Alt+=" | "Alt+Shift+=" => self.handle_action(Action::NavigateForward),
            "Ctrl+Space" => self.handle_action(Action::TriggerCompletion),
            "F2" => self.handle_action(Action::RenameSymbol),
            "Ctrl+." => self.handle_action(Action::ShowCodeActions),
            _ => {
                if let Some(id) = self.plugin_keybindings.get(chord).cloned() {
                    self.run_plugin_command(&id);
                    return true;
                }
                return false;
            }
        }
        true
    }

    fn handle_explorer_key(&mut self, key: KeyEvent) {
        let page = self
            .ui
            .last_layout
            .map(|layout| layout.sidebar_entries.height.max(5) as i32)
            .unwrap_or(10);
        let action = match key.code {
            KeyCode::Up => Some(Action::ExplorerMove(-1)),
            KeyCode::Down => Some(Action::ExplorerMove(1)),
            KeyCode::PageUp => Some(Action::ExplorerMove(-page)),
            KeyCode::PageDown => Some(Action::ExplorerMove(page)),
            KeyCode::Home => Some(Action::ExplorerMove(-100_000)),
            KeyCode::End => Some(Action::ExplorerMove(100_000)),
            KeyCode::Enter => Some(Action::ExplorerActivate),
            KeyCode::Right => Some(Action::ExplorerExpand),
            KeyCode::Left => Some(Action::ExplorerCollapse),
            _ => None,
        };
        if let Some(action) = action {
            self.handle_action(action);
        }
    }

    fn handle_editor_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && !alt {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('C') if !shift => {
                    self.copy_selection(false);
                    return;
                }
                KeyCode::Char('x') | KeyCode::Char('X') if !shift => {
                    self.copy_selection(true);
                    return;
                }
                KeyCode::Char('v') | KeyCode::Char('V') if !shift => {
                    self.paste_clipboard_into_editor();
                    return;
                }
                KeyCode::Left => {
                    self.handle_action(Action::CursorWord(Direction::Left, shift));
                    return;
                }
                KeyCode::Right => {
                    self.handle_action(Action::CursorWord(Direction::Right, shift));
                    return;
                }
                KeyCode::Home => {
                    self.handle_action(Action::CursorDocumentStart(shift));
                    return;
                }
                KeyCode::End => {
                    self.handle_action(Action::CursorDocumentEnd(shift));
                    return;
                }
                KeyCode::Backspace if !shift => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.document.buffer_mut().delete_word_left();
                    }
                    self.sync_peer_tabs_from_active();
                    return;
                }
                KeyCode::Delete if !shift => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.document.buffer_mut().delete_word_right();
                    }
                    self.sync_peer_tabs_from_active();
                    return;
                }
                _ => {}
            }
        }

        let action = match key.code {
            KeyCode::Up => Some(Action::CursorMove(Direction::Up, shift)),
            KeyCode::Down => Some(Action::CursorMove(Direction::Down, shift)),
            KeyCode::Left => Some(Action::CursorMove(Direction::Left, shift)),
            KeyCode::Right => Some(Action::CursorMove(Direction::Right, shift)),
            KeyCode::Home => Some(Action::CursorHome(shift)),
            KeyCode::End => Some(Action::CursorEnd(shift)),
            KeyCode::PageUp => Some(Action::CursorPage(-1, shift)),
            KeyCode::PageDown => Some(Action::CursorPage(1, shift)),
            KeyCode::Enter => Some(Action::Newline),
            KeyCode::Backspace => Some(Action::Backspace),
            KeyCode::Delete => Some(Action::Delete),
            KeyCode::Tab if shift => Some(Action::Outdent),
            KeyCode::Tab => Some(Action::Indent),
            KeyCode::BackTab => Some(Action::Outdent),
            KeyCode::Esc => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().clear_selection();
                }
                None
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::SUPER)
                    && ((!ctrl && !alt) || (ctrl && alt && is_altgr_symbol(ch)))
                    && !ch.is_control() =>
            {
                Some(Action::InsertText(ch.to_string()))
            }
            _ => None,
        };
        if let Some(action) = action {
            let inserted_char = match &action {
                Action::InsertText(text) if text.chars().count() == 1 => text.chars().next(),
                _ => None,
            };
            self.handle_action(action);
            if let Some(ch) = inserted_char {
                self.after_editor_char_inserted(ch);
            }
        }
    }

    fn active_group_index(&self) -> usize {
        if self.active_group == 1 && !self.secondary_tabs.is_empty() {
            let area = Rect::new(0, 0, self.viewport.0.max(1), self.viewport.1.max(1));
            let layout = self.ui.layout(area);
            if layout.secondary_editor.is_some() {
                return 1;
            }
        }
        0
    }

    fn group_tabs(&self, group: usize) -> &[Tab] {
        if group == 1 {
            &self.secondary_tabs
        } else {
            &self.tabs
        }
    }

    fn group_active_tab(&self, group: usize) -> Option<usize> {
        if group == 1 {
            self.secondary_active_tab
        } else {
            self.active_tab
        }
    }

    fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        let group = self.active_group_index();
        if group == 1 {
            let index = self.secondary_active_tab?;
            self.secondary_tabs.get_mut(index)
        } else {
            let index = self.active_tab?;
            self.tabs.get_mut(index)
        }
    }

    fn active_tab(&self) -> Option<&Tab> {
        let group = self.active_group_index();
        if group == 1 {
            self.secondary_active_tab
                .and_then(|index| self.secondary_tabs.get(index))
        } else {
            self.active_tab.and_then(|index| self.tabs.get(index))
        }
    }

    fn copy_selection(&mut self, cut: bool) {
        let Some(text) = self
            .active_tab()
            .and_then(|tab| tab.document.buffer().selected_text())
        else {
            return;
        };
        self.cache_clipboard_text(&text);
        if let Some(error) = self.copy_to_clipboard(&text) {
            self.set_toast(
                ToastLevel::Warn,
                format!("System clipboard unavailable: {error} (internal clipboard used)"),
                Duration::from_secs(3),
            );
        }
        if cut {
            if let Some(tab) = self.active_tab_mut() {
                tab.document.buffer_mut().backspace();
            }
            self.sync_peer_tabs_from_active();
        }
    }

    fn read_clipboard_text(&self) -> Result<String, String> {
        #[cfg(test)]
        if let Some(result) = &self.clipboard_read_override {
            return match result {
                Ok(text) if !text.is_empty() => Ok(text.clone()),
                Ok(_) if !self.clipboard_cache.is_empty() => Ok(self.clipboard_cache.clone()),
                Ok(text) => Ok(text.clone()),
                Err(_) if !self.clipboard_cache.is_empty() => Ok(self.clipboard_cache.clone()),
                Err(error) => Err(error.clone()),
            };
        }
        match clipboard::read_text() {
            Ok(text) if !text.is_empty() => Ok(text),
            Ok(_) if !self.clipboard_cache.is_empty() => Ok(self.clipboard_cache.clone()),
            Ok(text) => Ok(text),
            Err(_) if !self.clipboard_cache.is_empty() => Ok(self.clipboard_cache.clone()),
            Err(error) => Err(error),
        }
    }

    fn paste_clipboard_into_editor(&mut self) {
        let text = match self.read_clipboard_text() {
            Ok(text) => text,
            Err(error) => {
                self.set_toast(
                    ToastLevel::Warn,
                    format!("Clipboard unavailable: {error}"),
                    Duration::from_secs(3),
                );
                return;
            }
        };
        if text.is_empty() {
            return;
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.handle_action(Action::InsertText(normalized));
    }

    fn paste_clipboard_into_terminal(&mut self) {
        let Some(id) = self.active_terminal else {
            return;
        };
        let text = match self.read_clipboard_text() {
            Ok(text) => text,
            Err(error) => {
                self.set_toast(
                    ToastLevel::Warn,
                    format!("Clipboard unavailable: {error}"),
                    Duration::from_secs(3),
                );
                return;
            }
        };
        let _ = self.terminals.scroll_to_bottom(id);
        if let Err(error) = self.terminals.paste(id, &text) {
            self.set_toast(
                ToastLevel::Warn,
                format!("Paste failed: {error}"),
                Duration::from_secs(3),
            );
        }
    }

    fn handle_paste_event(&mut self, text: String) {
        if self.top_menu.is_some() {
            self.top_menu = None;
            return;
        }
        if self.overlay.is_some() {
            return;
        }
        if self.palette.is_some() {
            let clean = sanitize_single_line_paste(&text);
            if let Some(palette) = self.palette.as_mut() {
                palette.query.push_str(&clean);
                palette.selected = 0;
            }
            self.refresh_palette_items();
            return;
        }
        if self.global_search.is_some() {
            let clean = sanitize_single_line_paste(&text);
            if let Some(state) = self.global_search.as_mut() {
                state.query.push_str(&clean);
            }
            self.restart_global_search();
            return;
        }
        if self.problems_focused && self.problems_panel_visible() {
            return;
        }
        if self.focus == Focus::Editor && self.rename_prompt.is_some() {
            let clean = sanitize_single_line_paste(&text);
            if let Some(rename) = self.rename_prompt.as_mut() {
                if rename.select_all {
                    rename.input.clear();
                    rename.select_all = false;
                }
                rename.input.push_str(&clean);
            }
            return;
        }
        if self.focus == Focus::Editor && self.completion.is_some() {
            let clean = sanitize_single_line_paste(&text);
            if let Some(state) = self.completion.as_mut() {
                state.filter.push_str(&clean);
            }
            self.refresh_completion_filter();
            return;
        }
        if self.focus == Focus::Editor && self.code_actions.is_some() {
            return;
        }
        if self.focus == Focus::Editor && self.find.is_some() {
            let clean = sanitize_single_line_paste(&text);
            self.append_find_text(&clean);
            return;
        }
        if self.focus == Focus::Editor && self.diff_view.is_some() {
            return;
        }
        match self.focus {
            Focus::Editor => {
                self.reveal_cursor = true;
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                if !normalized.is_empty() {
                    self.handle_action(Action::InsertText(normalized));
                }
            }
            Focus::AiDock => {
                if let Some(id) = self.active_terminal {
                    let _ = self.terminals.scroll_to_bottom(id);
                    let _ = self.terminals.paste(id, &text);
                }
            }
            Focus::Explorer => {}
        }
    }

    // ------------------------------------------------------------------
    // Semantic actions
    // ------------------------------------------------------------------

    pub fn handle_action(&mut self, action: Action) {
        self.close_hover();
        if !matches!(action, Action::InsertText(_) | Action::TriggerSignatureHelp) {
            self.close_completion();
            self.close_signature();
            self.close_rename_prompt();
            self.close_code_actions();
        }
        let should_sync_peers = matches!(
            action,
            Action::Undo
                | Action::Redo
                | Action::InsertText(_)
                | Action::Newline
                | Action::Backspace
                | Action::Delete
                | Action::Indent
                | Action::Outdent
        );
        match action {
            Action::Quit => self.request_quit(),
            Action::Save => self.save_active_document(),
            Action::Undo => {
                self.reveal_cursor = true;
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().undo();
                }
            }
            Action::Redo => {
                self.reveal_cursor = true;
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().redo();
                }
            }
            Action::Focus(focus) => self.set_focus(focus),
            Action::FocusDirection(direction) => self.focus_direction(direction),
            Action::ToggleSidebar => {
                let was_explorer = self.focus == Focus::Explorer;
                self.ui.layout_state.toggle_sidebar();
                if self.ui.layout_state.sidebar_collapsed && was_explorer {
                    self.set_focus(Focus::Editor);
                }
                self.schedule_pty_resize();
            }
            Action::FocusDock => {
                if self.focus == Focus::AiDock {
                    self.ui.layout_state.set_dock_visible(false);
                    self.set_focus(Focus::Editor);
                    self.schedule_pty_resize();
                } else {
                    if !self.ui.layout_state.dock_visible {
                        self.ui.layout_state.set_dock_visible(true);
                        self.schedule_pty_resize();
                    }
                    self.set_focus(Focus::AiDock);
                }
            }
            Action::ToggleDockVisible => {
                self.ui.layout_state.toggle_dock_visible();
                if self.ui.layout_state.dock_visible {
                    if self.dock_actually_visible() {
                        self.set_toast(ToastLevel::Info, "AI Dock shown", Duration::from_secs(2));
                    } else {
                        self.set_toast(
                            ToastLevel::Warn,
                            "AI Dock needs a larger window (at least 28 columns wide) — not shown",
                            Duration::from_secs(3),
                        );
                    }
                } else {
                    if self.focus == Focus::AiDock {
                        self.set_focus(Focus::Editor);
                    }
                    self.set_toast(
                        ToastLevel::Info,
                        "AI Dock collapsed — click AI in the top bar or Ctrl+Shift+B to restore",
                        Duration::from_secs(2),
                    );
                }
                self.schedule_pty_resize();
            }
            Action::ToggleDockMaximize => {
                self.ui.layout_state.toggle_dock_maximized();
                if self.ui.layout_state.dock_maximized {
                    self.set_focus(Focus::AiDock);
                }
                self.schedule_pty_resize();
            }
            Action::SetSidebarPercent(percent) => {
                self.ui.layout_state.set_sidebar_percent(percent);
                self.schedule_pty_resize();
            }
            Action::SetAiDockPercent(percent) => {
                self.ui.layout_state.set_dock_percent(percent);
                self.schedule_pty_resize();
            }
            Action::ExplorerMove(delta) => {
                self.reveal_explorer = true;
                self.tree.move_selection(delta);
                self.tree_view_generation = self.tree_view_generation.wrapping_add(1);
            }
            Action::ExplorerActivate => {
                self.reveal_explorer = true;
                match self.tree.activate_selected() {
                    Ok(Some(kurode_core::Activation::File(path))) => self.open_file(path),
                    Ok(Some(kurode_core::Activation::DirectoryToggled)) | Ok(None) => {
                        self.tree_view_generation = self.tree_view_generation.wrapping_add(1);
                    }
                    Err(error) => self.workspace_error(error),
                }
            }
            Action::ExplorerCollapse => {
                self.reveal_explorer = true;
                if let Err(error) = self.tree.collapse_selected() {
                    self.workspace_error(error);
                } else {
                    self.tree_view_generation = self.tree_view_generation.wrapping_add(1);
                }
            }
            Action::ExplorerExpand => {
                self.reveal_explorer = true;
                if self.tree.selected().is_some_and(|entry| entry.is_dir) {
                    if let Err(error) = self.tree.expand_selected() {
                        self.workspace_error(error);
                    } else {
                        self.tree_view_generation = self.tree_view_generation.wrapping_add(1);
                    }
                } else if let Some(entry) = self.tree.selected() {
                    let path = entry.path.clone();
                    if !entry.is_dir {
                        self.open_file(path);
                    }
                }
            }
            Action::TabNext => self.cycle_tab(1),
            Action::TabPrevious => self.cycle_tab(-1),
            Action::TabSelect(index) => {
                let group = self.active_group_index();
                if index < self.group_tabs(group).len() {
                    self.diff_view = None;
                    if group == 1 {
                        self.secondary_active_tab = Some(index);
                    } else {
                        self.active_tab = Some(index);
                    }
                    self.reveal_cursor = true;
                    self.set_focus(Focus::Editor);
                }
            }
            Action::TabClose => {
                let group = self.active_group_index();
                if let Some(index) = self.group_active_tab(group) {
                    self.close_tab_in_group(group, index);
                }
            }
            Action::CursorMove(direction, extend) => {
                if let Some(tab) = self.active_tab_mut() {
                    let buffer = tab.document.buffer_mut();
                    match direction {
                        Direction::Left => buffer.move_left(extend),
                        Direction::Right => buffer.move_right(extend),
                        Direction::Up => buffer.move_up(extend),
                        Direction::Down => buffer.move_down(extend),
                    }
                }
            }
            Action::CursorWord(direction, extend) => {
                if let Some(tab) = self.active_tab_mut() {
                    match direction {
                        Direction::Left => tab.document.buffer_mut().move_word_left(extend),
                        Direction::Right => tab.document.buffer_mut().move_word_right(extend),
                        Direction::Up => tab.document.buffer_mut().move_up(extend),
                        Direction::Down => tab.document.buffer_mut().move_down(extend),
                    }
                }
            }
            Action::CursorHome(extend) => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().move_home(extend);
                }
            }
            Action::CursorEnd(extend) => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().move_end(extend);
                }
            }
            Action::CursorDocumentStart(extend) => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().move_document_start(extend);
                }
            }
            Action::CursorDocumentEnd(extend) => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().move_document_end(extend);
                }
            }
            Action::CursorPage(direction, extend) => {
                let rows = self
                    .ui
                    .last_layout
                    .map(|layout| layout.editor_content.height.saturating_sub(1).max(1) as i32)
                    .unwrap_or(10);
                if let Some(tab) = self.active_tab_mut() {
                    let buffer = tab.document.buffer_mut();
                    for _ in 0..rows {
                        if direction < 0 {
                            buffer.move_up(extend);
                        } else {
                            buffer.move_down(extend);
                        }
                    }
                }
            }
            Action::InsertText(text) => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().insert_text(&text);
                }
            }
            Action::Newline => self.insert_newline_with_indent(),
            Action::Backspace => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().backspace();
                }
            }
            Action::Delete => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().delete();
                }
            }
            Action::Indent => self.indent_current_line(),
            Action::Outdent => self.outdent_current_line(),
            Action::SelectAll => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.document.buffer_mut().select_all();
                }
            }
            Action::NewTerminalPicker => self.open_preset_picker(),
            Action::TerminalSelectPreset(index) => {
                self.spawn_preset(index, true);
            }
            Action::TerminalInput(bytes) => {
                if let Some(id) = self.active_terminal {
                    let _ = self.terminals.scroll_to_bottom(id);
                    let _ = self.terminals.write(id, &bytes);
                }
            }
            Action::TerminalPaste(text) => {
                if let Some(id) = self.active_terminal {
                    let _ = self.terminals.scroll_to_bottom(id);
                    let _ = self.terminals.paste(id, &text);
                }
            }
            Action::TerminalScroll(lines) => {
                if let Some(id) = self.active_terminal {
                    let _ = self.terminals.scroll(id, lines);
                }
            }
            Action::TerminalNextTab => self.cycle_terminal(1),
            Action::TerminalPreviousTab => self.cycle_terminal(-1),
            Action::TerminalSelectTab(id) => self.select_terminal(id),
            Action::TerminalCloseTab => {
                if let Some(id) = self.active_terminal {
                    self.close_terminal(id);
                }
            }
            Action::OverlayMove(delta) => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(delta);
                }
                self.preview_theme_if_active();
            }
            Action::OverlayConfirm => self.confirm_overlay(),
            Action::OverlayCancel => self.cancel_overlay(),
            Action::OpenThemePicker => self.open_theme_picker(),
            Action::InjectContext => self.inject_context_to_ai(),
            Action::ToggleReviewMode => self.toggle_review_mode(),
            Action::ReviewAcceptHunk => self.accept_selected_hunk(),
            Action::ReviewRejectHunk => self.reject_selected_hunk(),
            Action::ReviewPreviousHunk => self.navigate_hunk(-1),
            Action::ReviewNextHunk => self.navigate_hunk(1),
            Action::ReviewAcceptAll => self.accept_all_hunks(),
            Action::ReviewRejectAll => self.reject_all_hunks(),
            Action::ReviewOpenDiff => self.open_diff_view(),
            Action::ReviewCloseDiff => self.close_diff_view(),
            Action::ReviewToggleDiffStyle => self.toggle_diff_layout(),
            Action::ReviewResetBaseline => self.reset_baseline_to_head(),
            Action::ConflictReload => self.conflict_reload(),
            Action::ConflictOpenDiff => self.conflict_open_diff(),
            Action::ConflictKeepMine => self.conflict_keep_mine(),
            Action::OpenCommandPalette => self.open_command_palette(),
            Action::OpenQuickOpen => self.open_quick_open(),
            Action::OpenGlobalSearch => self.open_global_search(),
            Action::OpenFind => self.open_find(false),
            Action::OpenReplace => self.open_find(true),
            Action::FindNext => self.find_navigate(1),
            Action::FindPrevious => self.find_navigate(-1),
            Action::FindClose => self.close_find(),
            Action::FindReplaceOne => self.find_replace_one(),
            Action::FindReplaceAll => self.find_replace_all(),
            Action::FindToggleCase => self.toggle_find_case(),
            Action::FindToggleRegex => self.toggle_find_regex(),
            Action::SplitEditorVertical => self.open_editor_split(SplitAxis::Vertical),
            Action::SplitEditorHorizontal => self.open_editor_split(SplitAxis::Horizontal),
            Action::CloseEditorSplit => self.close_editor_split_action(),
            Action::ToggleLineNumbers => self.toggle_line_numbers(),
            Action::SetTheme(id) => self.apply_theme_by_id(&id),
            Action::ToggleProblems => self.toggle_problems_action(),
            Action::ToggleBottomPanel => self.toggle_bottom_panel_action(),
            Action::GoToDefinition => self.request_definition_at(None),
            Action::ShowHover => self.request_hover_at_cursor(),
            Action::NavigateBack => self.navigate_through_history(true),
            Action::NavigateForward => self.navigate_through_history(false),
            Action::ReloadPlugins => {
                let outcome = self.plugins.reload_all();
                self.after_plugin_reload(outcome, "Plugins reloaded");
            }
            Action::TrustWorkspacePlugins => {
                let had_pending = self.plugins.pending_workspace_plugins() > 0;
                let outcome = self.plugins.trust_workspace_plugins();
                if outcome.warnings.is_empty() && !had_pending {
                    self.after_plugin_reload(outcome, "Workspace plugins trusted");
                } else {
                    self.after_plugin_reload(outcome, "Workspace plugins loaded");
                }
            }
            Action::RestartLsp => self.restart_active_lsp(),
            Action::TriggerCompletion => self.request_completion(None),
            Action::TriggerSignatureHelp => self.request_signature_help(true),
            Action::RenameSymbol => self.trigger_rename_symbol(),
            Action::ShowCodeActions => self.request_code_actions(true),
        }
        if should_sync_peers {
            self.sync_peer_tabs_from_active();
        }
    }

    fn toggle_line_numbers(&mut self) {
        self.config.editor.line_numbers = match self.config.editor.line_numbers {
            kurode_config::LineNumberMode::Absolute => kurode_config::LineNumberMode::Relative,
            kurode_config::LineNumberMode::Relative => kurode_config::LineNumberMode::Absolute,
        };
        let label = match self.config.editor.line_numbers {
            kurode_config::LineNumberMode::Absolute => "Absolute",
            kurode_config::LineNumberMode::Relative => "Relative",
        };
        self.set_toast(
            ToastLevel::Info,
            format!("Line numbers: {label}"),
            Duration::from_secs(2),
        );
    }

    fn apply_theme_by_id(&mut self, id: &str) {
        match Theme::resolve(id, &self.custom_themes) {
            Ok(theme) => {
                self.config.ui.theme = id.to_ascii_lowercase();
                let label = theme.name.clone();
                self.apply_theme(theme);
                self.set_toast(
                    ToastLevel::Info,
                    format!("Theme: {label}"),
                    Duration::from_secs(2),
                );
            }
            Err(error) => {
                self.set_toast(
                    ToastLevel::Warn,
                    format!("Theme failed: {error}"),
                    Duration::from_secs(3),
                );
            }
        }
    }

    fn workspace_error(&mut self, error: WorkspaceError) {
        self.set_toast(ToastLevel::Error, error.to_string(), Duration::from_secs(4));
    }

    fn save_active_document(&mut self) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        match tab.document.save() {
            Ok(()) => {
                let message = format!("Saved {}", tab.document.file_name());
                let saved = tab.document.path().map(|path| {
                    (
                        PathBuf::from(path),
                        tab.document.text(),
                        tab.document.line_ending(),
                    )
                });
                if let Some((path, text, line_ending)) = saved {
                    self.review.sync_saved_content(&path, &text, line_ending);
                    let key = self.review.key(&path);
                    self.pending_conflicts.remove(&key);
                    self.pending_lsp_sync
                        .remove(&kurode_review::normalize_path_key(&path));
                    self.lsp.document_saved(&path, &text);
                    self.schedule_git_refresh();
                }
                self.sync_peer_tabs_from_active();
                self.set_toast(ToastLevel::Info, message, Duration::from_secs(2));
                self.dispatch_plugin_event(PluginEvent::Save);
            }
            Err(error) => {
                self.set_toast(
                    ToastLevel::Error,
                    format!("Save failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
    }

    fn insert_newline_with_indent(&mut self) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let cursor = tab.document.cursor();
        let line_text = tab.document.buffer().line_text(cursor.line);
        let indent: String = line_text
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .collect();
        let payload = format!("\n{indent}");
        tab.document.buffer_mut().insert_text(&payload);
    }

    fn indent_current_line(&mut self) {
        let tab_width = self.config.editor.tab_size as usize;
        let use_spaces = self.config.editor.insert_spaces;
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let indent = if use_spaces {
            " ".repeat(tab_width)
        } else {
            "\t".to_owned()
        };
        let buffer = tab.document.buffer_mut();
        if let Some((start_line, end_line)) = multi_line_selection_range(buffer) {
            buffer.indent_lines(start_line, end_line, &indent);
        } else {
            buffer.insert_text(&indent);
        }
    }

    fn outdent_current_line(&mut self) {
        let tab_width = self.config.editor.tab_size as usize;
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let buffer = tab.document.buffer_mut();
        let (start_line, end_line) = if let Some(range) = multi_line_selection_range(buffer) {
            range
        } else {
            let line = buffer.cursor().line;
            (line, line)
        };
        buffer.outdent_lines(start_line, end_line, tab_width);
    }

    fn cycle_tab(&mut self, delta: i32) {
        self.cycle_tab_in_group(self.active_group_index(), delta);
    }

    fn cycle_tab_in_group(&mut self, group: usize, delta: i32) {
        let len = self.group_tabs(group).len();
        if len == 0 {
            return;
        }
        let current = self.group_active_tab(group).unwrap_or(0) as i32;
        let next = (current + delta).rem_euclid(len as i32) as usize;
        self.diff_view = None;
        self.close_all_lsp_popups();
        if group == 1 {
            self.secondary_active_tab = Some(next);
        } else {
            self.active_tab = Some(next);
        }
        self.reveal_cursor = true;
    }

    fn close_tab_in_group(&mut self, group: usize, index: usize) {
        let Some(tab) = self.group_tabs(group).get(index) else {
            return;
        };
        let has_peer_copy = tab.document.path().is_some_and(|path| {
            let peer_tabs = if group == 1 {
                &self.tabs
            } else {
                &self.secondary_tabs
            };
            peer_tabs.iter().any(|peer| {
                peer.document
                    .path()
                    .is_some_and(|other| paths_match(other, path))
            })
        });
        if tab.document.is_dirty() && !has_peer_copy {
            let message = format!(
                "Unsaved changes in {} — save before closing",
                tab.document.file_name()
            );
            self.set_toast(ToastLevel::Warn, message, Duration::from_secs(4));
            return;
        }
        let closed_path = tab.document.path().map(PathBuf::from);
        let active_before = self.group_active_tab(group);
        if group == 1 {
            self.secondary_tabs.remove(index);
            self.secondary_active_tab =
                adjust_active_index(active_before, index, self.secondary_tabs.len());
        } else {
            self.tabs.remove(index);
            self.active_tab = adjust_active_index(active_before, index, self.tabs.len());
        }
        if group == 1 && self.secondary_tabs.is_empty() {
            self.merge_editor_split_after_empty();
        } else if group == 0 && self.tabs.is_empty() && !self.secondary_tabs.is_empty() {
            self.tabs = std::mem::take(&mut self.secondary_tabs);
            self.active_tab = self.secondary_active_tab.take();
            self.active_group = 0;
            self.ui.layout_state.close_editor_split();
            self.set_focus(Focus::Editor);
        }
        if let Some(path) = closed_path
            && !self.any_tab_matches_path(&path)
        {
            self.clear_closed_path_state(&path);
        }
        if self.active_tab().is_none() {
            self.find = None;
        } else if let Some(find) = self.find.as_mut() {
            // Closing a tab shifts tab indices; force the next frame to
            // recompute matches instead of trusting the cached source/text.
            find.source = None;
            find.text_source = None;
        }
        self.diff_view = None;
        self.close_all_lsp_popups();
        self.reveal_cursor = true;
    }

    fn any_tab_matches_path(&self, path: &Path) -> bool {
        self.tabs
            .iter()
            .chain(self.secondary_tabs.iter())
            .any(|tab| {
                tab.document
                    .path()
                    .is_some_and(|other| paths_match(other, path))
            })
    }

    fn merge_editor_split_after_empty(&mut self) {
        self.secondary_tabs.clear();
        self.secondary_active_tab = None;
        self.ui.layout_state.close_editor_split();
        if self.active_group == 1 {
            self.active_group = 0;
        }
        if self.focus == Focus::Editor {
            self.reveal_cursor = true;
        }
    }

    fn open_editor_split(&mut self, axis: SplitAxis) {
        if self.ui.layout_state.editor_split_axis.is_some() {
            self.ui.layout_state.split_editor(axis);
            return;
        }
        let Some(tab) = self.active_tab() else {
            self.set_toast(
                ToastLevel::Warn,
                "Open a file before splitting the editor",
                Duration::from_secs(3),
            );
            return;
        };
        let document = tab.document.clone();
        let scroll_top = tab.scroll_top;
        let scroll_left = tab.scroll_left;
        let mut secondary = Tab::new(document);
        secondary.scroll_top = scroll_top;
        secondary.scroll_left = scroll_left;
        self.secondary_tabs = vec![secondary];
        self.secondary_active_tab = Some(0);
        self.ui.layout_state.split_editor(axis);
        self.active_group = 1;
        self.set_focus(Focus::Editor);
        self.reveal_cursor = true;
    }

    fn close_editor_split_action(&mut self) {
        if self.ui.layout_state.editor_split_axis.is_none() {
            return;
        }
        let has_unique_dirty = self.secondary_tabs.iter().any(|tab| {
            tab.document.is_dirty()
                && !tab.document.path().is_some_and(|path| {
                    self.tabs.iter().any(|primary| {
                        primary
                            .document
                            .path()
                            .is_some_and(|other| paths_match(other, path))
                    })
                })
        });
        if has_unique_dirty {
            self.set_toast(
                ToastLevel::Warn,
                "Unsaved changes in split pane — save before closing the split",
                Duration::from_secs(4),
            );
            return;
        }
        let closed_paths: Vec<PathBuf> = self
            .secondary_tabs
            .iter()
            .filter_map(|tab| tab.document.path().map(PathBuf::from))
            .collect();
        self.merge_editor_split_after_empty();
        for path in closed_paths {
            if !self.any_tab_matches_path(&path) {
                self.clear_closed_path_state(&path);
            }
        }
        if self.active_tab().is_none() {
            self.find = None;
        }
    }

    fn sync_peer_tabs_from_active(&mut self) {
        self.sync_active_document_to_lsp();
        if self.ui.layout_state.editor_split_axis.is_none() {
            return;
        }
        let group = self.active_group_index();
        let Some(index) = self.group_active_tab(group) else {
            return;
        };
        let Some((path, text, line_ending, dirty)) = (|| {
            let tab = self.group_tabs(group).get(index)?;
            let path = tab.document.path().map(PathBuf::from)?;
            let other_tabs: &[Tab] = if group == 0 {
                &self.secondary_tabs
            } else {
                &self.tabs
            };
            let has_peer = other_tabs.iter().any(|other| {
                other
                    .document
                    .path()
                    .is_some_and(|other_path| paths_match(other_path, &path))
            });
            has_peer.then(|| {
                (
                    path,
                    tab.document.text(),
                    tab.document.line_ending(),
                    tab.document.is_dirty(),
                )
            })
        })() else {
            return;
        };
        let other_tabs = if group == 0 {
            &mut self.secondary_tabs
        } else {
            &mut self.tabs
        };
        for other in other_tabs.iter_mut() {
            if other
                .document
                .path()
                .is_some_and(|other_path| paths_match(other_path, &path))
            {
                other.document.sync_from_parts(&text, line_ending, dirty);
                other.invalidate_syntax();
            }
        }
    }

    fn select_terminal(&mut self, id: SessionId) {
        if self.terminals.contains(id) {
            self.active_terminal = Some(id);
            self.set_focus(Focus::AiDock);
        }
    }

    fn cycle_terminal(&mut self, delta: i32) {
        let ids: Vec<SessionId> = self
            .terminals
            .sessions()
            .iter()
            .map(|session| session.id())
            .collect();
        if ids.is_empty() {
            self.active_terminal = None;
            return;
        }
        let current = self
            .active_terminal
            .and_then(|id| ids.iter().position(|candidate| *candidate == id))
            .unwrap_or(0) as i32;
        let next = (current + delta).rem_euclid(ids.len() as i32) as usize;
        self.active_terminal = Some(ids[next]);
        self.set_focus(Focus::AiDock);
    }

    fn close_terminal(&mut self, id: SessionId) {
        let ids: Vec<SessionId> = self
            .terminals
            .sessions()
            .iter()
            .map(|session| session.id())
            .collect();
        let Some(index) = ids.iter().position(|candidate| *candidate == id) else {
            return;
        };
        if self.terminal_mouse.is_some_and(|capture| capture.id == id) {
            self.release_terminal_mouse();
        }
        let was_active = self.active_terminal == Some(id);
        self.terminals.close(id);
        self.terminal_states.remove(&id);
        let remaining: Vec<SessionId> = self
            .terminals
            .sessions()
            .iter()
            .map(|session| session.id())
            .collect();
        if remaining.is_empty() {
            self.active_terminal = None;
        } else if was_active {
            self.active_terminal = Some(remaining[index.min(remaining.len() - 1)]);
        }
        if self.active_terminal.is_none() && self.focus == Focus::AiDock {
            self.set_focus(Focus::Editor);
        } else if self.focus == Focus::AiDock {
            self.poll_terminal_activity();
        }
        self.schedule_pty_resize();
    }

    // ------------------------------------------------------------------
    // Mouse input
    // ------------------------------------------------------------------

    fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        if self.top_menu.is_some() {
            self.handle_top_menu_mouse(mouse);
            return !matches!(mouse.kind, MouseEventKind::Moved);
        }
        if self.overlay.is_some() {
            self.handle_overlay_mouse(mouse);
            return !matches!(mouse.kind, MouseEventKind::Moved);
        }
        if self.palette.is_some() {
            self.handle_palette_mouse(mouse);
            return !matches!(mouse.kind, MouseEventKind::Moved);
        }
        if self.global_search.is_some() {
            self.handle_global_search_mouse(mouse);
            return !matches!(mouse.kind, MouseEventKind::Moved);
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.handle_mouse_scroll(mouse);
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_mouse_left_down(mouse);
                true
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                self.handle_mouse_middle_down(mouse);
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.handle_mouse_drag(mouse);
                true
            }
            MouseEventKind::Drag(_) => {
                if self.terminal_mouse.is_some() {
                    self.handle_terminal_mouse_motion(mouse, true);
                    true
                } else {
                    false
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.handle_mouse_left_up(mouse);
                true
            }
            MouseEventKind::Moved => {
                let motion_sent = self.handle_terminal_mouse_motion(mouse, false);
                self.drag.is_some()
                    || self.editor_drag
                    || self.terminal_selection.is_some()
                    || self.terminal_mouse.is_some()
                    || motion_sent
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.handle_mouse_right_down(mouse);
                true
            }
            MouseEventKind::Up(_) => {
                if let Some(capture) = self.terminal_mouse.take() {
                    self.send_terminal_mouse_release(capture, mouse.column, mouse.row);
                    return true;
                }
                false
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => false,
        }
    }

    fn handle_mouse_right_down(&mut self, mouse: MouseEvent) {
        if let Some(HitTarget::DockContent) = self.ui.hits.hit(mouse.column, mouse.row).copied()
            && let Some(id) = self.active_terminal
        {
            let modes = self.terminals.modes(id).unwrap_or_default();
            if mouse.modifiers.contains(KeyModifiers::SHIFT) || !modes.mouse_reporting() {
                self.set_focus(Focus::AiDock);
                self.paste_clipboard_into_terminal();
            } else {
                self.set_focus(Focus::AiDock);
                self.forward_terminal_mouse_down(mouse);
            }
        }
    }

    fn handle_overlay_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(-1);
                }
                self.preview_theme_if_active();
            }
            MouseEventKind::ScrollDown => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.move_selection(1);
                }
                self.preview_theme_if_active();
            }
            MouseEventKind::Down(MouseButton::Left) => {
                match self.ui.hits.hit(mouse.column, mouse.row).copied() {
                    Some(HitTarget::OverlayItem { index }) => {
                        if let Some(overlay) = self.overlay.as_mut()
                            && index < overlay.items.len()
                        {
                            overlay.selected = index;
                        }
                        self.confirm_overlay();
                    }
                    Some(HitTarget::OverlayPanel) => {}
                    _ => self.cancel_overlay(),
                }
            }
            _ => {}
        }
    }

    fn handle_mouse_left_down(&mut self, mouse: MouseEvent) {
        if self.rename_prompt.is_some() {
            if self.point_in_rename_popup(mouse.column, mouse.row) {
                return;
            }
            self.close_rename_prompt();
        }
        self.close_hover();
        let Some(target) = self.ui.hits.hit(mouse.column, mouse.row).copied() else {
            self.close_all_lsp_popups();
            return;
        };
        if self.completion.is_some() && !matches!(target, HitTarget::CompletionItem { .. }) {
            self.close_completion();
        }
        if self.code_actions.is_some() && !matches!(target, HitTarget::CodeActionItem { .. }) {
            self.close_code_actions();
        }
        match target {
            HitTarget::CompletionItem { index } => {
                if let Some(state) = self.completion.as_mut()
                    && index < state.filtered.len()
                {
                    state.selected = index;
                }
                self.accept_completion();
            }
            HitTarget::CodeActionItem { index } => {
                if let Some(state) = self.code_actions.as_mut()
                    && index < state.actions.len()
                {
                    state.selected = index;
                }
                self.apply_selected_code_action();
            }
            HitTarget::Separator(kind) => {
                self.drag = Some(kind);
            }
            HitTarget::TopMenu { menu } => {
                let same = self
                    .top_menu
                    .as_ref()
                    .is_some_and(|state| state.menu == menu);
                if same {
                    self.top_menu = None;
                } else {
                    self.open_top_menu(menu);
                }
            }
            HitTarget::TopMenuItem { .. } | HitTarget::TopMenuPanel => {}
            HitTarget::TopSearch => self.open_quick_open(),
            HitTarget::TopNavBack => self.handle_action(Action::NavigateBack),
            HitTarget::TopNavForward => self.handle_action(Action::NavigateForward),
            HitTarget::TopToggleSidebar => self.handle_action(Action::ToggleSidebar),
            HitTarget::TopToggleAiDock => self.handle_action(Action::ToggleDockVisible),
            HitTarget::TopToggleBottomPanel => self.handle_action(Action::ToggleBottomPanel),
            HitTarget::TopSplitEditor => self.handle_action(Action::SplitEditorVertical),
            HitTarget::ActivityExplorer => {
                let was_explorer = self.focus == Focus::Explorer;
                self.ui.layout_state.toggle_sidebar();
                if self.ui.layout_state.sidebar_collapsed {
                    if was_explorer {
                        self.set_focus(Focus::Editor);
                    }
                } else {
                    self.set_focus(Focus::Explorer);
                }
                self.schedule_pty_resize();
            }
            HitTarget::ActivityTheme => {
                self.handle_action(Action::OpenThemePicker);
            }
            HitTarget::SidebarEntry { index } => {
                self.set_focus(Focus::Explorer);
                self.reveal_explorer = true;
                self.tree.select_index(index);
                self.tree_view_generation = self.tree_view_generation.wrapping_add(1);
                self.handle_action(Action::ExplorerActivate);
            }
            HitTarget::EditorTab { index } => {
                self.active_group = 0;
                self.set_focus(Focus::Editor);
                self.handle_action(Action::TabSelect(index));
            }
            HitTarget::EditorTabClose { index } => self.close_tab_in_group(0, index),
            HitTarget::EditorTabPrev => {
                self.active_group = 0;
                self.set_focus(Focus::Editor);
                self.cycle_tab_in_group(0, -1);
            }
            HitTarget::EditorTabNext => {
                self.active_group = 0;
                self.set_focus(Focus::Editor);
                self.cycle_tab_in_group(0, 1);
            }
            HitTarget::EditorContent => self.handle_editor_content_click(mouse, 0),
            HitTarget::SecondaryEditorTab { index } => {
                if self.secondary_tabs.get(index).is_some() {
                    self.active_group = 1;
                    self.secondary_active_tab = Some(index);
                    self.reveal_cursor = true;
                    self.set_focus(Focus::Editor);
                }
            }
            HitTarget::SecondaryEditorTabClose { index } => self.close_tab_in_group(1, index),
            HitTarget::SecondaryEditorTabPrev => {
                self.active_group = 1;
                self.cycle_tab_in_group(1, -1);
                self.set_focus(Focus::Editor);
            }
            HitTarget::SecondaryEditorTabNext => {
                self.active_group = 1;
                self.cycle_tab_in_group(1, 1);
                self.set_focus(Focus::Editor);
            }
            HitTarget::SecondaryEditorContent => self.handle_editor_content_click(mouse, 1),
            HitTarget::FindFieldQuery => {
                if let Some(find) = self.find.as_mut() {
                    find.field = FindField::Query;
                }
            }
            HitTarget::FindFieldReplace => {
                if let Some(find) = self.find.as_mut()
                    && find.replace_mode
                {
                    find.field = FindField::Replace;
                }
            }
            HitTarget::FindToggleCase => self.toggle_find_case(),
            HitTarget::FindToggleRegex => self.toggle_find_regex(),
            HitTarget::FindPrev => self.find_navigate(-1),
            HitTarget::FindNext => self.find_navigate(1),
            HitTarget::FindClose => self.close_find(),
            HitTarget::FindReplace => self.find_replace_one(),
            HitTarget::FindReplaceAll => self.find_replace_all(),
            HitTarget::DockTab { id } => {
                self.select_terminal(id);
            }
            HitTarget::DockTabClose { id } => {
                self.close_terminal(id);
            }
            HitTarget::DockTabPrev => {
                self.handle_action(Action::TerminalPreviousTab);
            }
            HitTarget::DockTabNext => {
                self.handle_action(Action::TerminalNextTab);
            }
            HitTarget::DockCollapseButton => {
                self.handle_action(Action::ToggleDockVisible);
            }
            HitTarget::DockMaximizeButton => {
                self.handle_action(Action::ToggleDockMaximize);
            }
            HitTarget::DockNewButton => {
                self.open_preset_picker();
            }
            HitTarget::DockContent => {
                self.terminal_selection = None;
                self.set_focus(Focus::AiDock);
                self.forward_terminal_mouse_down(mouse);
                if self.terminal_mouse.is_none()
                    && let Some(id) = self.active_terminal
                    && let Some(layout) = self.ui.last_layout
                    && let Some(pos) =
                        terminal_zero_cell(layout.dock_content, mouse.column, mouse.row)
                {
                    self.terminal_selection = Some(TerminalSelectionDrag {
                        id,
                        start: pos,
                        current: pos,
                    });
                }
            }
            HitTarget::ReviewAccept => self.handle_action(Action::ReviewAcceptHunk),
            HitTarget::ReviewReject => self.handle_action(Action::ReviewRejectHunk),
            HitTarget::ReviewPrev => self.handle_action(Action::ReviewPreviousHunk),
            HitTarget::ReviewNext => self.handle_action(Action::ReviewNextHunk),
            HitTarget::ReviewAcceptAll => self.handle_action(Action::ReviewAcceptAll),
            HitTarget::ReviewRejectAll => self.handle_action(Action::ReviewRejectAll),
            HitTarget::ReviewOpenDiff => self.handle_action(Action::ReviewOpenDiff),
            HitTarget::ReviewToggleLayout => self.handle_action(Action::ReviewToggleDiffStyle),
            HitTarget::DiffLayoutUnified => {
                if let Some(diff) = self.diff_view.as_mut() {
                    diff.layout = DiffLayout::Unified;
                }
                self.sync_diff_scroll_to_selected_hunk();
            }
            HitTarget::DiffLayoutSideBySide => {
                if let Some(diff) = self.diff_view.as_mut() {
                    diff.layout = DiffLayout::SideBySide;
                }
                self.sync_diff_scroll_to_selected_hunk();
            }
            HitTarget::DiffClose => self.handle_action(Action::ReviewCloseDiff),
            HitTarget::ConflictReload => self.handle_action(Action::ConflictReload),
            HitTarget::ConflictDiff => self.handle_action(Action::ConflictOpenDiff),
            HitTarget::ConflictKeepMine => self.handle_action(Action::ConflictKeepMine),
            HitTarget::BottomPanelTab { tab } => self.select_bottom_panel_tab(tab),
            HitTarget::ProblemsPanel => {
                if self.ui.layout_state.bottom_panel_tab == BottomPanelTab::Problems {
                    self.set_focus(Focus::Editor);
                    self.close_find();
                    self.problems_focused = true;
                    if self.problem_items.is_empty() {
                        self.problems_selected = 0;
                    } else {
                        self.problems_selected = self
                            .problems_selected
                            .min(self.problem_items.len().saturating_sub(1));
                    }
                } else {
                    self.problems_focused = false;
                }
            }
            HitTarget::ProblemItem { index } => self.open_problem(index),
            HitTarget::PaletteItem { .. }
            | HitTarget::SearchResult { .. }
            | HitTarget::SearchToggleCase
            | HitTarget::SearchToggleRegex
            | HitTarget::OverlayBackdrop
            | HitTarget::OverlayPanel
            | HitTarget::OverlayItem { .. } => {}
        }
    }

    fn handle_editor_content_click(&mut self, mouse: MouseEvent, group: usize) {
        self.terminal_selection = None;
        self.close_all_lsp_popups();
        if group == 1
            && self
                .secondary_tabs
                .get(self.secondary_active_tab.unwrap_or(0))
                .is_some()
        {
            self.active_group = 1;
        } else {
            self.active_group = group.min(1);
        }
        self.set_focus(Focus::Editor);
        if self.find.is_some() {
            self.find = None;
        }
        if self.diff_view.is_some() || self.active_tab().is_none() {
            return;
        }
        if mouse.modifiers.contains(KeyModifiers::CONTROL) {
            self.editor_click = None;
            self.editor_drag = false;
            let Some(position) = self.editor_position_from_mouse(mouse.column, mouse.row, false)
            else {
                return;
            };
            if let Some(tab) = self.active_tab_mut() {
                tab.document.buffer_mut().set_cursor(position, false);
            }
            self.request_definition_at(Some(position));
            return;
        }
        let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);
        if shift {
            self.editor_click = None;
            self.set_editor_cursor_from_mouse(mouse, true, false);
            self.editor_drag = true;
            return;
        }
        let now = Instant::now();
        let click_count = self
            .editor_click
            .as_ref()
            .filter(|previous| {
                previous.group == group
                    && previous.column == mouse.column
                    && previous.row == mouse.row
                    && now.duration_since(previous.at) <= Duration::from_millis(400)
            })
            .map(|previous| (previous.count % 3) + 1)
            .unwrap_or(1);
        self.editor_click = Some(EditorClickState {
            at: now,
            column: mouse.column,
            row: mouse.row,
            group,
            count: click_count,
        });
        let Some(position) = self.editor_position_from_mouse(mouse.column, mouse.row, false) else {
            return;
        };
        self.reveal_cursor = true;
        if let Some(tab) = self.active_tab_mut() {
            match click_count {
                2 => tab.document.buffer_mut().select_word_at(position),
                3 => tab.document.buffer_mut().select_line_at(position),
                _ => tab.document.buffer_mut().set_cursor(position, false),
            }
        }
        self.editor_drag = click_count == 1;
    }

    fn handle_mouse_middle_down(&mut self, mouse: MouseEvent) {
        match self.ui.hits.hit(mouse.column, mouse.row).copied() {
            Some(HitTarget::EditorTab { index }) => self.close_tab_in_group(0, index),
            Some(HitTarget::SecondaryEditorTab { index }) => self.close_tab_in_group(1, index),
            Some(HitTarget::DockTab { id }) | Some(HitTarget::DockTabClose { id }) => {
                self.close_terminal(id);
            }
            Some(HitTarget::DockContent) => {
                self.set_focus(Focus::AiDock);
                self.forward_terminal_mouse_down(mouse);
            }
            Some(HitTarget::ActivityExplorer) => {
                self.ui.layout_state.set_sidebar_collapsed(true);
                if self.focus == Focus::Explorer {
                    self.set_focus(Focus::Editor);
                }
                self.schedule_pty_resize();
            }
            _ => {}
        }
    }

    fn handle_mouse_drag(&mut self, mouse: MouseEvent) {
        if let Some(kind) = self.drag {
            let area = self
                .ui
                .last_layout
                .map(|layout| layout.area)
                .unwrap_or_else(|| Rect::new(0, 0, self.viewport.0, self.viewport.1));
            match kind {
                SeparatorKind::Sidebar => {
                    self.ui.layout_state.drag_sidebar(area, mouse.column);
                }
                SeparatorKind::AiDock => {
                    self.ui
                        .layout_state
                        .drag_dock(area, mouse.column, mouse.row);
                }
                SeparatorKind::EditorSplit => {
                    self.ui
                        .layout_state
                        .drag_editor_split(area, mouse.column, mouse.row);
                }
            }
            self.schedule_pty_resize();
            return;
        }
        if self.editor_drag {
            self.drag_editor_selection(mouse);
            return;
        }
        if let Some(mut sel) = self.terminal_selection {
            if let Some(layout) = self.ui.last_layout
                && let Some(pos) = terminal_zero_cell(layout.dock_content, mouse.column, mouse.row)
            {
                sel.current = pos;
                self.terminal_selection = Some(sel);
            }
            return;
        }
        self.handle_terminal_mouse_motion(mouse, true);
    }

    fn drag_editor_selection(&mut self, mouse: MouseEvent) {
        let Some(layout) = self.ui.last_layout else {
            return;
        };
        let group = self.active_group_index();
        let content = if group == 1 && layout.secondary_editor.is_some() {
            layout.secondary_editor_content
        } else {
            layout.editor_content
        };
        if content.width == 0 || content.height == 0 {
            return;
        }
        let key = self
            .active_tab()
            .and_then(|tab| tab.document.path())
            .map(|path| self.review.key(path));
        let conflict = key
            .as_ref()
            .is_some_and(|key| self.pending_conflicts.contains_key(key));
        let hunks: Vec<Hunk> = key
            .as_ref()
            .and_then(|key| self.review.hunks(key))
            .map(<[Hunk]>::to_vec)
            .unwrap_or_default();
        let inline_mode =
            !conflict && self.review.mode() == ReviewMode::Interactive && !hunks.is_empty();
        let find_rows: u16 = self
            .find
            .as_ref()
            .map(|find| if find.replace_mode { 2 } else { 1 })
            .unwrap_or(0);
        let chrome_rows = find_rows + if conflict || inline_mode { 1 } else { 0 };
        let body_top = content
            .y
            .saturating_add(chrome_rows)
            .min(content.bottom().saturating_sub(1));
        let body_bottom = content.bottom();
        let body_height = body_bottom.saturating_sub(body_top).max(1) as usize;
        let tab_width = self.config.editor.tab_size as usize;
        if let Some(tab) = self.active_tab_mut() {
            let line_count = tab.document.line_count();
            let max_top = if inline_mode {
                let rows = inline_display_rows(&hunks, line_count);
                (0..line_count)
                    .find(|&candidate| {
                        inline_start_row(&rows, candidate, body_height).saturating_add(body_height)
                            >= rows.len()
                    })
                    .unwrap_or_else(|| line_count.saturating_sub(1))
            } else {
                line_count.saturating_sub(body_height)
            };
            if mouse.row < body_top {
                let step = ((body_top - mouse.row) as usize).div_ceil(2).clamp(1, 8);
                tab.scroll_top = tab.scroll_top.saturating_sub(step);
            } else if mouse.row >= body_bottom {
                let step = ((mouse.row + 1 - body_bottom) as usize)
                    .div_ceil(2)
                    .clamp(1, 8);
                tab.scroll_top = (tab.scroll_top + step).min(max_top);
            }
            let cursor = tab.document.cursor();
            let line_visual = tab.document.buffer().visual_col(
                cursor.line,
                tab.document.buffer().line_len(cursor.line),
                tab_width,
            );
            let gutter_digits = line_count.max(1).to_string().len() as u16;
            let gutter_width = gutter_digits.saturating_add(3).min(content.width);
            let content_width = content.width.saturating_sub(gutter_width) as usize;
            let max_left = line_visual.saturating_sub(content_width).saturating_add(1);
            if mouse.column < content.x {
                tab.scroll_left = tab.scroll_left.saturating_sub(2);
            } else if mouse.column >= content.right() {
                tab.scroll_left = (tab.scroll_left + 2).min(max_left);
            }
        }
        let adjusted = MouseEvent {
            kind: mouse.kind,
            column: mouse
                .column
                .clamp(content.x, content.right().saturating_sub(1)),
            row: mouse.row.clamp(body_top, body_bottom.saturating_sub(1)),
            modifiers: mouse.modifiers,
        };
        self.set_editor_cursor_from_mouse(adjusted, true, true);
    }

    fn handle_mouse_left_up(&mut self, mouse: MouseEvent) {
        if self.drag.take().is_some() {
            self.save_layout_preferences();
            self.schedule_pty_resize();
            return;
        }
        if self.editor_drag {
            self.editor_drag = false;
            return;
        }
        if let Some(sel) = self.terminal_selection.take() {
            if sel.start != sel.current
                && let Some(snapshot) = self.terminals.snapshot(sel.id)
            {
                let text = snapshot.extract_selection(sel.start, sel.current);
                if !text.is_empty() {
                    self.cache_clipboard_text(&text);
                    if let Some(error) = self.copy_to_clipboard(&text) {
                        self.set_toast(
                            ToastLevel::Warn,
                            format!(
                                "System clipboard unavailable: {error} (internal clipboard used)"
                            ),
                            Duration::from_secs(3),
                        );
                    } else {
                        self.set_toast(
                            ToastLevel::Info,
                            format!("Copied {} chars from terminal", text.chars().count()),
                            Duration::from_secs(2),
                        );
                    }
                }
            }
            return;
        }
        if let Some(capture) = self.terminal_mouse.take() {
            self.send_terminal_mouse_release(capture, mouse.column, mouse.row);
        }
    }

    fn handle_mouse_scroll(&mut self, mouse: MouseEvent) {
        let scroll_up = mouse.kind == MouseEventKind::ScrollUp;
        let layout = self.ui.last_layout.unwrap_or_else(|| self.current_layout());

        if let Some(problems_rect) = layout.bottom_panel
            && rect_contains(problems_rect, mouse.column, mouse.row)
        {
            if self.ui.layout_state.bottom_panel_tab == BottomPanelTab::Problems
                && !self.problem_items.is_empty()
            {
                let len = self.problem_items.len();
                let delta = if scroll_up { -1 } else { 1 };
                self.problems_selected =
                    (self.problems_selected as i32 + delta).clamp(0, (len - 1) as i32) as usize;
            }
            return;
        }

        if rect_contains(layout.dock_content, mouse.column, mouse.row) {
            if let Some(id) = self.active_terminal {
                let modes = self.terminals.modes(id).unwrap_or_default();
                if !mouse.modifiers.contains(KeyModifiers::SHIFT) && modes.mouse_reporting() {
                    let (col, row) = terminal_cell(layout.dock_content, mouse.column, mouse.row);
                    let button = if scroll_up { 64 } else { 65 };
                    let event = if modes.sgr_mouse {
                        sgr_mouse_event(button, col, row, false).into_bytes()
                    } else {
                        legacy_mouse_event(button, col, row)
                    };
                    let _ = self.terminals.write(id, &event);
                    return;
                }
                let lines = if scroll_up { 3 } else { -3 };
                let _ = self.terminals.scroll(id, lines);
            }
            return;
        }

        let editor_hit = if rect_contains(layout.editor_content, mouse.column, mouse.row) {
            Some((0usize, layout.editor_content))
        } else if layout.secondary_editor.is_some()
            && rect_contains(layout.secondary_editor_content, mouse.column, mouse.row)
        {
            Some((1usize, layout.secondary_editor_content))
        } else {
            None
        };
        if let Some((group, content)) = editor_hit {
            let active_group = self.active_group_index();
            if self.diff_view.is_some() && group == active_group {
                let delta = if scroll_up { -3 } else { 3 };
                self.scroll_diff_view(delta);
                return;
            }
            let is_active = group == active_group;
            let find_rows: u16 = if is_active {
                self.find
                    .as_ref()
                    .map(|find| if find.replace_mode { 2 } else { 1 })
                    .unwrap_or(0)
            } else {
                0
            };
            let key = self
                .group_tabs(group)
                .get(self.group_active_tab(group).unwrap_or(usize::MAX))
                .and_then(|tab| tab.document.path())
                .map(|path| self.review.key(path));
            let conflict = is_active
                && key
                    .as_ref()
                    .is_some_and(|key| self.pending_conflicts.contains_key(key));
            let hunks: Vec<Hunk> = if is_active {
                key.as_ref()
                    .and_then(|key| self.review.hunks(key))
                    .map(<[Hunk]>::to_vec)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let inline_mode = is_active
                && !conflict
                && self.review.mode() == ReviewMode::Interactive
                && !hunks.is_empty();
            let chrome_rows = find_rows + if conflict || inline_mode { 1 } else { 0 };
            let height = content.height.saturating_sub(chrome_rows).max(1) as usize;
            let active_index = self.group_active_tab(group);
            let tab = if group == 1 {
                active_index.and_then(|index| self.secondary_tabs.get_mut(index))
            } else {
                active_index.and_then(|index| self.tabs.get_mut(index))
            };
            if let Some(tab) = tab {
                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                    let delta = if scroll_up { -4 } else { 4 };
                    tab.scroll_left = (tab.scroll_left as i32 + delta).max(0) as usize;
                } else {
                    let line_count = tab.document.line_count();
                    let max_top = if inline_mode {
                        let rows = inline_display_rows(&hunks, line_count);
                        (0..line_count)
                            .find(|&candidate| {
                                inline_start_row(&rows, candidate, height).saturating_add(height)
                                    >= rows.len()
                            })
                            .unwrap_or_else(|| line_count.saturating_sub(1))
                    } else {
                        line_count.saturating_sub(height)
                    };
                    let delta = if scroll_up { -3 } else { 3 };
                    tab.scroll_top =
                        (tab.scroll_top as i32 + delta).clamp(0, max_top as i32) as usize;
                }
            }
            return;
        }

        if !layout.sidebar_entries.is_empty()
            && rect_contains(layout.sidebar_entries, mouse.column, mouse.row)
        {
            let height = layout.sidebar_entries.height as usize;
            let max_start = self.tree.entries().len().saturating_sub(height);
            let delta = if scroll_up { -2 } else { 2 };
            self.explorer_scroll =
                (self.explorer_scroll as i32 + delta).clamp(0, max_start as i32) as usize;
        }
    }

    fn set_editor_cursor_from_mouse(&mut self, mouse: MouseEvent, extend: bool, clamp: bool) {
        let Some(position) = self.editor_position_from_mouse(mouse.column, mouse.row, clamp) else {
            return;
        };
        self.reveal_cursor = true;
        if let Some(tab) = self.active_tab_mut() {
            tab.document.buffer_mut().set_cursor(position, extend);
        }
    }

    fn editor_position_from_mouse(
        &self,
        column: u16,
        row: u16,
        clamp_position: bool,
    ) -> Option<Position> {
        let layout = self.ui.last_layout?;
        let group = self.active_group_index();
        let content = if group == 1 && layout.secondary_editor.is_some() {
            layout.secondary_editor_content
        } else {
            layout.editor_content
        };
        if content.width == 0 || content.height == 0 {
            return None;
        }
        if !clamp_position && !rect_contains(content, column, row) {
            return None;
        }
        let tab = self.active_tab()?;
        let document = &tab.document;
        let key = document.path().map(|path| self.review.key(path));
        let conflict = key
            .as_ref()
            .is_some_and(|key| self.pending_conflicts.contains_key(key));
        let hunks: Vec<Hunk> = key
            .as_ref()
            .and_then(|key| self.review.hunks(key))
            .map(<[Hunk]>::to_vec)
            .unwrap_or_default();
        let inline_mode =
            !conflict && self.review.mode() == ReviewMode::Interactive && !hunks.is_empty();
        let find_rows: u16 = self
            .find
            .as_ref()
            .map(|find| if find.replace_mode { 2 } else { 1 })
            .unwrap_or(0);
        let chrome_rows: u16 = find_rows + if conflict || inline_mode { 1 } else { 0 };
        let body_top = content.y.saturating_add(chrome_rows);
        let body_height = content.height.saturating_sub(chrome_rows).max(1);
        let hit_y = row.clamp(content.y, content.bottom().saturating_sub(1));
        if hit_y < body_top {
            return None;
        }
        let y_rel = (hit_y - body_top) as usize;
        let line_count = document.line_count();
        let digits = if inline_mode {
            let max_old = hunks
                .iter()
                .filter_map(|hunk| hunk.old_start.checked_add(hunk.old_len))
                .max()
                .unwrap_or(0);
            line_count.max(max_old).max(1).to_string().len() as u16
        } else {
            line_count.max(1).to_string().len() as u16
        };
        let gutter_width = digits.saturating_add(3).min(content.width);
        let raw_content_width = content.width.saturating_sub(gutter_width);
        let has_scrollbar =
            !inline_mode && line_count > body_height as usize && raw_content_width >= 4;
        let max_x = if has_scrollbar {
            content.right().saturating_sub(2)
        } else {
            content.right().saturating_sub(1)
        };
        let x = column.clamp(content.x, max_x.max(content.x));
        let line = if inline_mode {
            let rows = inline_display_rows(&hunks, line_count);
            let start = inline_start_row(&rows, tab.scroll_top, body_height as usize);
            match rows.get(start.saturating_add(y_rel)) {
                Some(InlineDisplayRow::Doc(line)) => *line,
                Some(InlineDisplayRow::Deleted) => rows
                    .iter()
                    .skip(start.saturating_add(y_rel))
                    .find_map(|row| match row {
                        InlineDisplayRow::Doc(line) => Some(*line),
                        InlineDisplayRow::Deleted => None,
                    })
                    .unwrap_or_else(|| line_count.saturating_sub(1)),
                None if clamp_position => line_count.saturating_sub(1),
                None => return None,
            }
        } else {
            (tab.scroll_top + y_rel).min(line_count.saturating_sub(1))
        };
        let char_col = if x < content.x.saturating_add(gutter_width) {
            0
        } else {
            let cell =
                tab.scroll_left + x.saturating_sub(content.x.saturating_add(gutter_width)) as usize;
            document.buffer().char_col_for_visual_col(
                line,
                cell,
                self.config.editor.tab_size as usize,
            )
        };
        Some(Position::new(line, char_col))
    }

    fn rename_popup_rect(&self) -> Option<Rect> {
        let layout = self.ui.last_layout?;
        let group = self.active_group_index();
        let area = if group == 1 && layout.secondary_editor.is_some() {
            layout.secondary_editor_content
        } else {
            layout.editor_content
        };
        if area.width < 16 || area.height < 3 {
            return None;
        }
        let tab = self.active_tab()?;
        let buffer = tab.document.buffer();
        let line_count = buffer.len_lines();
        let cursor = buffer.cursor();
        let digits = line_count.max(1).to_string().len() as u16;
        let gutter_width = digits.saturating_add(3).min(area.width);
        let content_x = area.x.saturating_add(gutter_width);
        let raw_content_width = area.right().saturating_sub(content_x);
        let has_scrollbar = line_count > area.height as usize && raw_content_width >= 4;
        let content_width = if has_scrollbar {
            raw_content_width.saturating_sub(1)
        } else {
            raw_content_width
        };
        let anchor = cursor.line.checked_sub(tab.scroll_top).and_then(|row| {
            if cursor.line >= line_count || row >= area.height as usize {
                return None;
            }
            let cursor_visual = buffer.visual_col(
                cursor.line,
                cursor.col,
                self.config.editor.tab_size as usize,
            );
            if cursor_visual < tab.scroll_left {
                return None;
            }
            let relative = cursor_visual - tab.scroll_left;
            if relative >= content_width as usize {
                return None;
            }
            Some((
                content_x.saturating_add(relative as u16),
                area.y.saturating_add(row as u16),
            ))
        });
        let width = area
            .width
            .saturating_sub(2)
            .clamp(24, 64)
            .min(area.width)
            .max(1);
        let height = (if area.height >= 6 { 4 } else { 3 })
            .min(area.height)
            .max(1);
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
        Some(Rect::new(x, y, width, height))
    }

    fn point_in_rename_popup(&self, column: u16, row: u16) -> bool {
        self.rename_popup_rect()
            .is_some_and(|rect| rect_contains(rect, column, row))
    }

    fn forward_terminal_mouse_down(&mut self, mouse: MouseEvent) {
        let Some(id) = self.active_terminal else {
            return;
        };
        if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            return;
        }
        let Some(layout) = self.ui.last_layout else {
            return;
        };
        let content = layout.dock_content;
        let modes = self.terminals.modes(id).unwrap_or_default();
        if !modes.mouse_reporting() {
            return;
        }
        let Some(button) = mouse_button_code(&mouse.kind) else {
            return;
        };
        let (col, row) = terminal_cell(content, mouse.column, mouse.row);
        let event = terminal_mouse_report(&modes, button, col, row, false);
        let _ = self.terminals.write(id, &event);
        self.terminal_mouse = Some(TerminalMouseCapture {
            id,
            button,
            cell: (col, row),
        });
    }

    fn handle_terminal_mouse_motion(&mut self, mouse: MouseEvent, dragged: bool) -> bool {
        if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            return false;
        }
        let Some(layout) = self.ui.last_layout else {
            return false;
        };
        if let Some(mut capture) = self.terminal_mouse {
            let modes = self.terminals.modes(capture.id).unwrap_or_default();
            if !modes.mouse_reporting() || !(modes.mouse_drag || modes.mouse_motion) {
                return false;
            }
            let (col, row) = terminal_cell(layout.dock_content, mouse.column, mouse.row);
            let event = terminal_mouse_report(&modes, capture.button + 32, col, row, false);
            let _ = self.terminals.write(capture.id, &event);
            capture.cell = (col, row);
            self.terminal_mouse = Some(capture);
            return true;
        }
        if dragged {
            return false;
        }
        let Some(id) = self.active_terminal else {
            return false;
        };
        let modes = self.terminals.modes(id).unwrap_or_default();
        if !modes.mouse_reporting()
            || !modes.mouse_motion
            || !rect_contains(layout.dock_content, mouse.column, mouse.row)
        {
            return false;
        }
        let (col, row) = terminal_cell(layout.dock_content, mouse.column, mouse.row);
        let event = terminal_mouse_report(&modes, 35, col, row, false);
        let _ = self.terminals.write(id, &event);
        true
    }

    fn send_terminal_mouse_release(
        &mut self,
        capture: TerminalMouseCapture,
        column: u16,
        row: u16,
    ) {
        let Some(layout) = self.ui.last_layout else {
            return;
        };
        let modes = self.terminals.modes(capture.id).unwrap_or_default();
        if !modes.mouse_reporting() {
            return;
        }
        let (col, row) = terminal_cell(layout.dock_content, column, row);
        let event = if modes.sgr_mouse {
            sgr_mouse_event(capture.button, col, row, true).into_bytes()
        } else {
            legacy_mouse_event(3, col, row)
        };
        let _ = self.terminals.write(capture.id, &event);
    }

    fn release_terminal_mouse(&mut self) {
        if let Some(capture) = self.terminal_mouse.take() {
            let modes = self.terminals.modes(capture.id).unwrap_or_default();
            if modes.mouse_reporting() {
                let (col, row) = capture.cell;
                let event = if modes.sgr_mouse {
                    sgr_mouse_event(capture.button, col, row, true).into_bytes()
                } else {
                    legacy_mouse_event(3, col, row)
                };
                let _ = self.terminals.write(capture.id, &event);
            }
        }
    }
}

fn mouse_button_code(kind: &MouseEventKind) -> Option<u8> {
    match kind {
        MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {
            Some(0)
        }
        MouseEventKind::Down(MouseButton::Middle) | MouseEventKind::Drag(MouseButton::Middle) => {
            Some(1)
        }
        MouseEventKind::Down(MouseButton::Right) | MouseEventKind::Drag(MouseButton::Right) => {
            Some(2)
        }
        _ => None,
    }
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.right()
        && y >= rect.y
        && y < rect.bottom()
}

fn terminal_cell(area: Rect, x: u16, y: u16) -> (u16, u16) {
    if area.width == 0 || area.height == 0 {
        return (1, 1);
    }
    let cx = x.clamp(area.x, area.right().saturating_sub(1));
    let cy = y.clamp(area.y, area.bottom().saturating_sub(1));
    (cx - area.x + 1, cy - area.y + 1)
}

fn terminal_zero_cell(area: Rect, x: u16, y: u16) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let cx = x.clamp(area.x, area.right().saturating_sub(1));
    let cy = y.clamp(area.y, area.bottom().saturating_sub(1));
    Some((cy - area.y, cx - area.x))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineDisplayRow {
    Doc(usize),
    Deleted,
}

/// Mirror the row order used by the inline hunk renderer so scroll and
/// visibility calculations stay aligned with virtual deleted lines.
fn inline_display_rows(hunks: &[Hunk], line_count: usize) -> Vec<InlineDisplayRow> {
    let mut rows = Vec::new();
    let mut line = 0;
    for hunk in hunks {
        while line < hunk.new_start.min(line_count) {
            rows.push(InlineDisplayRow::Doc(line));
            line += 1;
        }
        for _ in 0..hunk.old_lines.len() {
            rows.push(InlineDisplayRow::Deleted);
        }
        let new_end = hunk.new_start.saturating_add(hunk.new_len).min(line_count);
        for doc_line in hunk.new_start.min(line_count)..new_end {
            rows.push(InlineDisplayRow::Doc(doc_line));
        }
        line = line.max(new_end).max(hunk.new_start.min(line_count));
    }
    while line < line_count {
        rows.push(InlineDisplayRow::Doc(line));
        line += 1;
    }
    rows
}

fn doc_row(rows: &[InlineDisplayRow], line: usize) -> Option<usize> {
    rows.iter()
        .position(|row| matches!(row, InlineDisplayRow::Doc(doc_line) if *doc_line == line))
}

fn inline_start_row(rows: &[InlineDisplayRow], scroll_top: usize, height: usize) -> usize {
    let mut start = rows
        .iter()
        .position(|row| matches!(row, InlineDisplayRow::Doc(line) if *line >= scroll_top))
        .unwrap_or(rows.len());
    let max_back = height.saturating_sub(1);
    let mut walked = 0;
    while start > 0 && walked < max_back && rows[start - 1] == InlineDisplayRow::Deleted {
        start -= 1;
        walked += 1;
    }
    start
}

const MAX_FIND_MATCHES: usize = 50_000;

fn build_find_regex(
    query: &str,
    regex_mode: bool,
    case_sensitive: bool,
) -> Result<regex::Regex, String> {
    if query.is_empty() {
        return Err(String::new());
    }
    let pattern = if regex_mode {
        query.to_owned()
    } else {
        regex::escape(query)
    };
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .multi_line(false)
        .dot_matches_new_line(false)
        .size_limit(10 * 1024 * 1024)
        .build()
        .map_err(|error| error.to_string())
}

fn collect_find_matches(text: &str, compiled: &regex::Regex) -> Vec<FindMatch> {
    let mut matches = Vec::new();
    let mut cursor_byte = 0usize;
    let mut line = 0usize;
    let mut col = 0usize;
    for found in compiled.find_iter(text) {
        if found.start() == found.end() {
            continue;
        }
        advance_text_position(text, &mut cursor_byte, &mut line, &mut col, found.start());
        let start = Position::new(line, col);
        advance_text_position(text, &mut cursor_byte, &mut line, &mut col, found.end());
        let end = Position::new(line, col);
        matches.push(FindMatch { start, end });
        if matches.len() >= MAX_FIND_MATCHES {
            break;
        }
    }
    matches
}

fn advance_text_position(
    text: &str,
    cursor_byte: &mut usize,
    line: &mut usize,
    col: &mut usize,
    target_byte: usize,
) {
    let target_byte = target_byte.min(text.len()).max(*cursor_byte);
    if target_byte <= *cursor_byte
        || !text.is_char_boundary(*cursor_byte)
        || !text.is_char_boundary(target_byte)
    {
        *cursor_byte = target_byte;
        return;
    }
    for ch in text[*cursor_byte..target_byte].chars() {
        if ch == '\n' {
            *line += 1;
            *col = 0;
        } else {
            *col += 1;
        }
    }
    *cursor_byte = target_byte;
}

fn sanitize_single_line_paste(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

fn advance_byte_to_position(
    text: &str,
    cursor_byte: &mut usize,
    cursor_line: &mut usize,
    cursor_col: &mut usize,
    target: Position,
) -> usize {
    let bytes = text.as_bytes();
    while *cursor_byte < bytes.len()
        && (*cursor_line < target.line || (*cursor_line == target.line && *cursor_col < target.col))
    {
        let rest = &text[*cursor_byte..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        *cursor_byte += ch.len_utf8();
        if ch == '\n' {
            *cursor_line += 1;
            *cursor_col = 0;
        } else {
            *cursor_col += 1;
        }
    }
    *cursor_byte
}

fn position_to_byte_offset(text: &str, position: Position) -> usize {
    let mut line = 0usize;
    let mut col = 0usize;
    for (byte, ch) in text.char_indices() {
        if line > position.line || (line == position.line && col >= position.col) {
            return byte;
        }
        if ch == '\n' {
            line += 1;
            col = 0;
        } else if line == position.line {
            col += 1;
        }
    }
    text.len()
}

fn expand_replacement(
    regex_mode: bool,
    pattern: &str,
    matched_text: &str,
    replacement: &str,
    case_sensitive: bool,
) -> String {
    if !regex_mode {
        return replacement.to_owned();
    }
    match regex::RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .multi_line(false)
        .build()
    {
        Ok(compiled) => compiled.replace(matched_text, replacement).into_owned(),
        Err(_) => replacement.to_owned(),
    }
}

fn adjust_active_index(
    active: Option<usize>,
    removed: usize,
    remaining_len: usize,
) -> Option<usize> {
    let active = active?;
    if remaining_len == 0 {
        None
    } else if active == removed {
        Some(removed.min(remaining_len - 1))
    } else if active > removed {
        Some(active - 1)
    } else {
        Some(active)
    }
}

fn multi_line_selection_range(buffer: &kurode_core::TextBuffer) -> Option<(usize, usize)> {
    let sel = buffer.selection()?;
    if sel.start.line == sel.end.line {
        return None;
    }
    let end_line = if sel.end.col == 0 && sel.end.line > sel.start.line {
        sel.end.line - 1
    } else {
        sel.end.line
    };
    Some((sel.start.line, end_line))
}

fn ui_diagnostic_severity(severity: LspSeverity) -> UiDiagnosticSeverity {
    match severity {
        LspSeverity::Error => UiDiagnosticSeverity::Error,
        LspSeverity::Warning => UiDiagnosticSeverity::Warning,
        LspSeverity::Information => UiDiagnosticSeverity::Information,
        LspSeverity::Hint => UiDiagnosticSeverity::Hint,
    }
}

/// Purely lexical workspace-relative path for UI and Lua contexts (never
/// touches the filesystem, safe to call from the render path).
fn lexical_relative_display(workspace_root: &Path, path: &Path) -> String {
    let root_key = kurode_review::normalize_path_key(workspace_root);
    let path_key = kurode_review::normalize_path_key(path);
    if let Ok(relative) = path_key.strip_prefix(&root_key) {
        let count = relative.components().count();
        let components: Vec<_> = path.components().collect();
        if count > 0 && components.len() >= count {
            let tail: PathBuf = components[components.len() - count..].iter().collect();
            return tail.to_string_lossy().replace('\\', "/");
        }
        return relative.to_string_lossy().replace('\\', "/");
    }
    if let Ok(relative) = path.strip_prefix(workspace_root) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"))
}

fn lsp_position_to_editor_position(buffer: &TextBuffer, position: LspPosition) -> Position {
    let last_line = buffer.len_lines().saturating_sub(1);
    let line = (position.line as usize).min(last_line);
    let line_text = buffer.line_text(line);
    let col = utf16_col_to_char_col(&line_text, position.character).min(buffer.line_len(line));
    Position::new(line, col)
}

fn editor_position_to_lsp_position(buffer: &TextBuffer, position: Position) -> LspPosition {
    let last_line = buffer.len_lines().saturating_sub(1);
    let line = position.line.min(last_line);
    let line_text = buffer.line_text(line);
    let col = position.col.min(buffer.line_len(line));
    LspPosition {
        line: line as u32,
        character: char_col_to_utf16_col(&line_text, col),
    }
}

/// Windows and European layouts report AltGr combinations as `Ctrl+Alt+Char`.
/// Once global chords have had their chance, treat printable `Ctrl+Alt` input
/// as text so characters like `@`, `{`, `[` and `\` remain typeable.
fn push_navigation(stack: &mut Vec<NavigationLocation>, location: NavigationLocation) {
    if stack.last().is_some_and(|last| {
        last.path == location.path && last.line == location.line && last.col == location.col
    }) {
        return;
    }
    stack.push(location);
    if stack.len() > MAX_NAVIGATION_HISTORY {
        let excess = stack.len() - MAX_NAVIGATION_HISTORY;
        stack.drain(..excess);
    }
}

fn is_altgr_symbol(ch: char) -> bool {
    !ch.is_control() && (!ch.is_ascii() || !ch.is_ascii_alphanumeric())
}

fn altgr_char(key: &KeyEvent) -> Option<char> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if !ctrl || !alt || key.modifiers.contains(KeyModifiers::SUPER) {
        return None;
    }
    match key.code {
        KeyCode::Char(ch) if is_altgr_symbol(ch) => Some(ch),
        _ => None,
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn word_at_cursor(buffer: &TextBuffer, cursor: Position) -> String {
    let line = buffer.line_text(cursor.line);
    let chars: Vec<char> = line.chars().collect();
    let col = cursor.col.min(chars.len());
    let mut start = col;
    while start > 0 && is_word_char(chars[start - 1]) {
        start -= 1;
    }
    let mut end = col;
    while end < chars.len() && is_word_char(chars[end]) {
        end += 1;
    }
    chars[start..end].iter().collect()
}

fn position_lt(a: LspPosition, b: LspPosition) -> bool {
    (a.line, a.character) < (b.line, b.character)
}

fn ranges_overlap(a: LspRange, b: LspRange) -> bool {
    !(position_lt(a.end, b.start) || position_lt(b.end, a.start))
}

fn build_workspace_replacements(
    buffer: &TextBuffer,
    edits: &[LspTextEdit],
) -> Vec<(Position, Position, String)> {
    let mut replacements: Vec<(Position, Position, String)> = edits
        .iter()
        .filter_map(|edit| {
            let start = lsp_position_to_editor_position(buffer, edit.range.start);
            let end = lsp_position_to_editor_position(buffer, edit.range.end);
            if (start.line, start.col) > (end.line, end.col) {
                return None;
            }
            Some((start, end, edit.new_text.replace("\r\n", "\n")))
        })
        .collect();
    replacements.sort_by_key(|(start, end, _)| (start.line, start.col, end.line, end.col));
    replacements
}

fn code_action_icon(kind: Option<&str>) -> &'static str {
    match kind.unwrap_or_default() {
        "quickfix" => "⚡",
        kind if kind.starts_with("refactor") => "✦",
        kind if kind.starts_with("source") => "⇧",
        _ => "◆",
    }
}

const LAYOUT_FILE_NAME: &str = "layout.toml";

/// Load explicit user layout overrides from `layout.toml`.
///
/// Precedence: `config.toml` supplies the baseline layout; `layout.toml` is
/// written only after the user drags/resizes panes and its present keys
/// override that baseline. Missing files are silent; read/parse errors fall
/// back to the config values and are returned as warnings for the caller to
/// surface.
fn load_layout_preferences(config_dir: &Path, state: &mut kurode_ui::LayoutState) -> Vec<String> {
    let path = config_dir.join(LAYOUT_FILE_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            return vec![format!("layout.toml: failed to read: {error}")];
        }
    };
    let mut warnings = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            warnings.push(format!("layout.toml:{}: expected 'key = value'", index + 1));
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        let Ok(percent) = value.parse::<u16>() else {
            warnings.push(format!(
                "layout.toml:{}: invalid number for '{key}': '{value}'",
                index + 1
            ));
            continue;
        };
        match key {
            "sidebar_width_percent" => {
                if !(10..=45).contains(&percent) {
                    warnings.push(format!(
                        "layout.toml:{}: sidebar_width_percent {percent} clamped to 10..=45",
                        index + 1
                    ));
                }
                state.set_sidebar_percent(percent);
            }
            "ai_dock_size_percent" => {
                if !(20..=80).contains(&percent) {
                    warnings.push(format!(
                        "layout.toml:{}: ai_dock_size_percent {percent} clamped to 20..=80",
                        index + 1
                    ));
                }
                state.set_dock_percent(percent);
            }
            "editor_split_percent" => {
                if !(20..=80).contains(&percent) {
                    warnings.push(format!(
                        "layout.toml:{}: editor_split_percent {percent} clamped to 20..=80",
                        index + 1
                    ));
                }
                state.editor_split_percent = percent.clamp(20, 80);
            }
            other => warnings.push(format!("layout.toml:{}: unknown key '{other}'", index + 1)),
        }
    }
    warnings
}

fn save_layout_preferences(config_dir: &Path, state: &kurode_ui::LayoutState) {
    let text = format!(
        "sidebar_width_percent = {}
ai_dock_size_percent = {}
editor_split_percent = {}
",
        state.sidebar_width_percent, state.ai_dock_size_percent, state.editor_split_percent
    );
    let _ = std::fs::create_dir_all(config_dir);
    let _ = std::fs::write(config_dir.join(LAYOUT_FILE_NAME), text);
}

fn flush_terminal_output(sequences: &mut Vec<String>) {
    let mut stdout = std::io::stdout();
    flush_terminal_output_to(&mut stdout, sequences);
}

fn flush_terminal_output_to(writer: &mut impl std::io::Write, sequences: &mut Vec<String>) {
    if sequences.is_empty() {
        return;
    }
    for sequence in sequences.drain(..) {
        let _ = writer.write_all(sequence.as_bytes());
    }
    let _ = writer.flush();
}

fn paths_match(a: &Path, b: &Path) -> bool {
    kurode_review::normalize_path_key(a) == kurode_review::normalize_path_key(b)
}

fn canonicalize_existing_or_parent(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(kurode_review::normalize_path_key(&canonical));
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    let canonical_parent = std::fs::canonicalize(parent).ok()?;
    Some(kurode_review::normalize_path_key(
        &canonical_parent.join(name),
    ))
}

/// A background tree refresh is adoptable even when the selected path had to
/// fall back (for example the selected file was deleted), as long as the
/// visible directory expansion state did not change under the user.
fn tree_refresh_adoptable(current: &FileTree, incoming: &FileTree) -> bool {
    if current.has_same_view_state(incoming) {
        return true;
    }
    let selected_missing = current.selected().is_some_and(|entry| {
        !incoming
            .entries()
            .iter()
            .any(|candidate| candidate.path == entry.path)
    });
    if !selected_missing {
        return false;
    }
    for entry in current.entries().iter().filter(|entry| entry.is_dir) {
        if let Some(other) = incoming
            .entries()
            .iter()
            .find(|candidate| candidate.path == entry.path)
            && other.expanded != entry.expanded
        {
            return false;
        }
    }
    for entry in incoming
        .entries()
        .iter()
        .filter(|entry| entry.is_dir && entry.expanded)
    {
        if let Some(other) = current
            .entries()
            .iter()
            .find(|candidate| candidate.path == entry.path)
            && !other.expanded
        {
            return false;
        }
    }
    true
}

fn sgr_mouse_event(button: u8, col: u16, row: u16, release: bool) -> String {
    format!(
        "\x1b[<{button};{col};{row}{}",
        if release { 'm' } else { 'M' }
    )
}

fn terminal_mouse_report(
    modes: &TerminalModes,
    button: u8,
    col: u16,
    row: u16,
    release: bool,
) -> Vec<u8> {
    if modes.sgr_mouse {
        sgr_mouse_event(button, col, row, release).into_bytes()
    } else if release {
        legacy_mouse_event(3, col, row)
    } else {
        legacy_mouse_event(button, col, row)
    }
}

/// Legacy X10/normal mouse report: `ESC [ M` + three biased bytes. `button`
/// uses SGR button codes (0/1/2, +32 for motion, 3 for release, 64/65 wheel).
fn legacy_mouse_event(button: u8, col: u16, row: u16) -> Vec<u8> {
    let cb = button.saturating_add(32).min(223);
    let cx = col.clamp(1, 223).saturating_add(32) as u8;
    let cy = row.clamp(1, 223).saturating_add(32) as u8;
    vec![0x1b, b'[', b'M', cb, cx, cy]
}

impl App {
    /// Expose shell-compiled mode flags for future extension/plugins.
    #[allow(dead_code)]
    pub fn terminal_modes(&self) -> TerminalModes {
        self.active_terminal
            .and_then(|id| self.terminals.modes(id))
            .unwrap_or_default()
    }
}

fn menu_for_command(title: &str) -> Option<TopMenu> {
    if title.starts_with("File:") || title.starts_with("Tab:") {
        Some(TopMenu::File)
    } else if title == "Edit: Select All" {
        Some(TopMenu::Selection)
    } else if title.starts_with("Edit:") {
        Some(TopMenu::Edit)
    } else if title.starts_with("View:")
        || title.starts_with("Theme:")
        || title.starts_with("Review:")
        || title.starts_with("Plugins:")
    {
        Some(TopMenu::View)
    } else if title.starts_with("Navigation:")
        || title.starts_with("LSP:")
        || title.starts_with("Search:")
    {
        Some(TopMenu::Go)
    } else if title.starts_with("Terminal:") || title.starts_with("AI:") {
        Some(TopMenu::Terminal)
    } else {
        None
    }
}

fn strip_menu_prefix(title: &str) -> &str {
    title
        .split_once(": ")
        .map(|(_, rest)| rest)
        .unwrap_or(title)
}

fn builtin_commands() -> Vec<CommandSpec> {
    let mut commands = vec![
        CommandSpec {
            title: "File: Save",
            shortcut: "Ctrl+S",
            action: Action::Save,
        },
        CommandSpec {
            title: "File: Quit",
            shortcut: "Ctrl+Q",
            action: Action::Quit,
        },
        CommandSpec {
            title: "File: Close Tab",
            shortcut: "Ctrl+W",
            action: Action::TabClose,
        },
        CommandSpec {
            title: "File: Quick Open",
            shortcut: "Ctrl+P / Alt+P",
            action: Action::OpenQuickOpen,
        },
        CommandSpec {
            title: "Tab: Next Tab",
            shortcut: "Ctrl+Tab",
            action: Action::TabNext,
        },
        CommandSpec {
            title: "Tab: Previous Tab",
            shortcut: "Ctrl+Shift+Tab",
            action: Action::TabPrevious,
        },
        CommandSpec {
            title: "Edit: Undo",
            shortcut: "Ctrl+Z",
            action: Action::Undo,
        },
        CommandSpec {
            title: "Edit: Redo",
            shortcut: "Ctrl+Y",
            action: Action::Redo,
        },
        CommandSpec {
            title: "Edit: Select All",
            shortcut: "Ctrl+A",
            action: Action::SelectAll,
        },
        CommandSpec {
            title: "Edit: Find in File",
            shortcut: "Ctrl+F",
            action: Action::OpenFind,
        },
        CommandSpec {
            title: "Edit: Replace in File",
            shortcut: "Ctrl+H",
            action: Action::OpenReplace,
        },
        CommandSpec {
            title: "Search: Find in Files",
            shortcut: "Ctrl+Shift+F",
            action: Action::OpenGlobalSearch,
        },
        CommandSpec {
            title: "View: Command Palette",
            shortcut: "F1 / Ctrl+Shift+P",
            action: Action::OpenCommandPalette,
        },
        CommandSpec {
            title: "View: Toggle Sidebar",
            shortcut: "Ctrl+B",
            action: Action::ToggleSidebar,
        },
        CommandSpec {
            title: "View: Focus Explorer",
            shortcut: "Alt+1",
            action: Action::Focus(Focus::Explorer),
        },
        CommandSpec {
            title: "View: Focus Editor",
            shortcut: "Alt+2",
            action: Action::Focus(Focus::Editor),
        },
        CommandSpec {
            title: "View: Focus AI Dock",
            shortcut: "Alt+3",
            action: Action::Focus(Focus::AiDock),
        },
        CommandSpec {
            title: "View: Focus / Collapse AI Dock",
            shortcut: "Ctrl+`",
            action: Action::FocusDock,
        },
        CommandSpec {
            title: "View: Toggle AI Dock",
            shortcut: "Ctrl+Shift+B",
            action: Action::ToggleDockVisible,
        },
        CommandSpec {
            title: "View: Toggle Maximize AI Dock",
            shortcut: "Ctrl+Shift+M",
            action: Action::ToggleDockMaximize,
        },
        CommandSpec {
            title: "View: Split Editor Right",
            shortcut: "Ctrl+\\",
            action: Action::SplitEditorVertical,
        },
        CommandSpec {
            title: "View: Split Editor Down",
            shortcut: "",
            action: Action::SplitEditorHorizontal,
        },
        CommandSpec {
            title: "View: Close Editor Split",
            shortcut: "",
            action: Action::CloseEditorSplit,
        },
        CommandSpec {
            title: "View: Toggle Line Numbers",
            shortcut: "",
            action: Action::ToggleLineNumbers,
        },
        CommandSpec {
            title: "Theme: Select Theme...",
            shortcut: "Alt+T",
            action: Action::OpenThemePicker,
        },
        CommandSpec {
            title: "Terminal: New AI CLI Tab...",
            shortcut: "Ctrl+Shift+`",
            action: Action::NewTerminalPicker,
        },
        CommandSpec {
            title: "AI: Send Context to Active CLI",
            shortcut: "Ctrl+L",
            action: Action::InjectContext,
        },
        CommandSpec {
            title: "Review: Toggle Review Mode",
            shortcut: "Alt+R",
            action: Action::ToggleReviewMode,
        },
        CommandSpec {
            title: "Review: Open Diff View",
            shortcut: "Alt+D",
            action: Action::ReviewOpenDiff,
        },
        CommandSpec {
            title: "Review: Toggle Diff Layout",
            shortcut: "Alt+V",
            action: Action::ReviewToggleDiffStyle,
        },
        CommandSpec {
            title: "Review: Reset Baseline to HEAD",
            shortcut: "Alt+Shift+R",
            action: Action::ReviewResetBaseline,
        },
        CommandSpec {
            title: "Review: Accept Hunk",
            shortcut: "Alt+Y",
            action: Action::ReviewAcceptHunk,
        },
        CommandSpec {
            title: "Review: Reject Hunk",
            shortcut: "Alt+N",
            action: Action::ReviewRejectHunk,
        },
        CommandSpec {
            title: "Review: Next Hunk",
            shortcut: "Alt+]",
            action: Action::ReviewNextHunk,
        },
        CommandSpec {
            title: "Review: Previous Hunk",
            shortcut: "Alt+[",
            action: Action::ReviewPreviousHunk,
        },
        CommandSpec {
            title: "Review: Accept All Hunks",
            shortcut: "Alt+Shift+Y",
            action: Action::ReviewAcceptAll,
        },
        CommandSpec {
            title: "Review: Reject All Hunks",
            shortcut: "Alt+Shift+N",
            action: Action::ReviewRejectAll,
        },
        CommandSpec {
            title: "LSP: Go to Definition",
            shortcut: "F12",
            action: Action::GoToDefinition,
        },
        CommandSpec {
            title: "LSP: Restart Server",
            shortcut: "",
            action: Action::RestartLsp,
        },
        CommandSpec {
            title: "LSP: Show Hover",
            shortcut: "Ctrl+K Ctrl+I",
            action: Action::ShowHover,
        },
        CommandSpec {
            title: "Navigation: Back",
            shortcut: "Alt+-",
            action: Action::NavigateBack,
        },
        CommandSpec {
            title: "Navigation: Forward",
            shortcut: "Alt+=",
            action: Action::NavigateForward,
        },
        CommandSpec {
            title: "View: Toggle Problems",
            shortcut: "Alt+E",
            action: Action::ToggleProblems,
        },
        CommandSpec {
            title: "View: Toggle Bottom Panel",
            shortcut: "Ctrl+J",
            action: Action::ToggleBottomPanel,
        },
        CommandSpec {
            title: "Plugins: Reload All",
            shortcut: "",
            action: Action::ReloadPlugins,
        },
        CommandSpec {
            title: "Plugins: Trust Workspace Plugins",
            shortcut: "",
            action: Action::TrustWorkspacePlugins,
        },
        CommandSpec {
            title: "LSP: Trigger Completion",
            shortcut: "Ctrl+Space",
            action: Action::TriggerCompletion,
        },
        CommandSpec {
            title: "LSP: Signature Help",
            shortcut: "",
            action: Action::TriggerSignatureHelp,
        },
        CommandSpec {
            title: "LSP: Rename Symbol",
            shortcut: "F2",
            action: Action::RenameSymbol,
        },
        CommandSpec {
            title: "LSP: Code Actions",
            shortcut: "Ctrl+.",
            action: Action::ShowCodeActions,
        },
    ];
    for info in BUILTIN_THEMES {
        commands.push(CommandSpec {
            title: info.label,
            shortcut: "Theme",
            action: Action::SetTheme(info.id.to_owned()),
        });
    }
    commands
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use super::*;
    use crossterm::event::KeyEvent;
    use kurode_config::TerminalPreset;
    use ratatui::backend::TestBackend;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    fn shell_only_config() -> Config {
        let mut config = Config::default();
        config.terminal.presets = vec![TerminalPreset {
            name: "Shell".to_owned(),
            cmd: "auto".to_owned(),
            args: Vec::new(),
            icon: ">".to_owned(),
        }];
        config.terminal.default_preset = "shell".to_owned();
        config.validate().unwrap();
        config
    }

    fn fallback_config() -> Config {
        let mut config = Config::default();
        config.terminal.presets = vec![
            TerminalPreset {
                name: "Claude".to_owned(),
                cmd: "kurode-missing-cli".to_owned(),
                args: Vec::new(),
                icon: "C".to_owned(),
            },
            TerminalPreset {
                name: "Shell".to_owned(),
                cmd: "auto".to_owned(),
                args: Vec::new(),
                icon: ">".to_owned(),
            },
        ];
        config.terminal.default_preset = "claude".to_owned();
        config.validate().unwrap();
        config
    }

    fn activity_script_config() -> Config {
        #[cfg(windows)]
        let preset = TerminalPreset {
            name: "Agent".to_owned(),
            cmd: "powershell".to_owned(),
            args: vec![
                "-NoLogo".to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "1..8 | ForEach-Object { [Console]::Out.Write('tick' + $_ + ' '); Start-Sleep -Milliseconds 150 }; [Console]::Out.Write([char]27 + ']9;KurodeDone' + [char]7); Start-Sleep -Seconds 10".to_owned(),
            ],
            icon: ">".to_owned(),
        };
        #[cfg(unix)]
        let preset = TerminalPreset {
            name: "Agent".to_owned(),
            cmd: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                "for i in 1 2 3 4; do printf 'tick%d ' \"$i\"; sleep 0.25; done; printf '\\033]9;KurodeDone\\007'; sleep 10".to_owned(),
            ],
            icon: ">".to_owned(),
        };
        let mut config = Config::default();
        config.terminal.presets = vec![preset];
        config.terminal.default_preset = "agent".to_owned();
        config.validate().unwrap();
        config
    }

    fn workspace_fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(temp.path().join("notes.txt"), "hello world\n").unwrap();
        temp
    }

    fn default_test_config_dir(_workspace: &Path) -> PathBuf {
        static NEXT_TEST_CONFIG: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_TEST_CONFIG.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("kurode-test-config-{}-{id}", std::process::id()))
    }

    fn no_lsp_languages() -> LanguagesConfig {
        LanguagesConfig {
            languages: BTreeMap::new(),
        }
    }

    fn new_app_with_review(
        workspace: &Path,
        config: Config,
        viewport: (u16, u16),
    ) -> (
        App,
        mpsc::UnboundedReceiver<TerminalEvent>,
        mpsc::UnboundedReceiver<ReviewEvent>,
        mpsc::UnboundedSender<ReviewEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (review_tx, review_rx) = mpsc::unbounded_channel();
        let (search_tx, _search_rx) = mpsc::unbounded_channel();
        let (syntax_tx, _syntax_rx) = mpsc::unbounded_channel();
        let (lsp_tx, _lsp_rx) = mpsc::unbounded_channel();
        let channels = AppChannels {
            events: tx,
            review: review_tx.clone(),
            search: search_tx,
            syntax: syntax_tx,
            lsp: lsp_tx,
        };
        let app = App::new(
            workspace.to_path_buf(),
            config,
            no_lsp_languages(),
            BTreeMap::new(),
            default_test_config_dir(workspace),
            channels,
            viewport,
            Vec::new(),
        )
        .unwrap();
        (app, rx, review_rx, review_tx)
    }

    fn new_app(
        workspace: &Path,
        config: Config,
        viewport: (u16, u16),
    ) -> (App, mpsc::UnboundedReceiver<TerminalEvent>) {
        let (app, rx, _review_rx, _review_tx) = new_app_with_review(workspace, config, viewport);
        (app, rx)
    }

    fn new_app_m3(
        workspace: &Path,
        config: Config,
        viewport: (u16, u16),
    ) -> (
        App,
        mpsc::UnboundedReceiver<TerminalEvent>,
        mpsc::UnboundedReceiver<SearchEvent>,
        mpsc::UnboundedReceiver<SyntaxParseResult>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (review_tx, _review_rx) = mpsc::unbounded_channel();
        let (search_tx, search_rx) = mpsc::unbounded_channel();
        let (syntax_tx, syntax_rx) = mpsc::unbounded_channel();
        let (lsp_tx, _lsp_rx) = mpsc::unbounded_channel();
        let channels = AppChannels {
            events: tx,
            review: review_tx,
            search: search_tx,
            syntax: syntax_tx,
            lsp: lsp_tx,
        };
        let app = App::new(
            workspace.to_path_buf(),
            config,
            no_lsp_languages(),
            BTreeMap::new(),
            default_test_config_dir(workspace),
            channels,
            viewport,
            Vec::new(),
        )
        .unwrap();
        (app, rx, search_rx, syntax_rx)
    }

    #[allow(clippy::type_complexity)]
    fn new_app_m4(
        workspace: &Path,
        config: Config,
        languages: LanguagesConfig,
        config_dir: &Path,
        viewport: (u16, u16),
    ) -> (
        App,
        mpsc::UnboundedReceiver<TerminalEvent>,
        mpsc::UnboundedReceiver<LspEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (review_tx, _review_rx) = mpsc::unbounded_channel();
        let (search_tx, _search_rx) = mpsc::unbounded_channel();
        let (syntax_tx, _syntax_rx) = mpsc::unbounded_channel();
        let (lsp_tx, lsp_rx) = mpsc::unbounded_channel();
        let channels = AppChannels {
            events: tx,
            review: review_tx,
            search: search_tx,
            syntax: syntax_tx,
            lsp: lsp_tx,
        };
        let app = App::new(
            workspace.to_path_buf(),
            config,
            languages,
            BTreeMap::new(),
            config_dir.to_path_buf(),
            channels,
            viewport,
            Vec::new(),
        )
        .unwrap();
        (app, rx, lsp_rx)
    }

    fn pump_lsp_until<F>(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<LspEvent>,
        mut predicate: F,
    ) where
        F: FnMut(&App) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            while let Ok(event) = rx.try_recv() {
                app.handle_lsp_event(event);
            }
            if predicate(app) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "LSP condition was not reached in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn pump_search_until_finished(app: &mut App, rx: &mut mpsc::UnboundedReceiver<SearchEvent>) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            while let Ok(event) = rx.try_recv() {
                app.handle_search_event(event);
            }
            if let Some(state) = app.global_search.as_ref()
                && state.completed
                && !state.loading
                && state.request_id != 0
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "global search did not finish in time"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.handle_crossterm_event(CrosstermEvent::Key(key(code, modifiers)));
    }

    fn render_text(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        app.render(&mut terminal).unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    fn drain_terminal_events(app: &mut App, rx: &mut mpsc::UnboundedReceiver<TerminalEvent>) {
        while let Ok(event) = rx.try_recv() {
            app.handle_terminal_event(event);
        }
    }

    fn wait_for_snapshot(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<TerminalEvent>,
        predicate: impl Fn(&kurode_term::TerminalSnapshot) -> bool,
    ) -> std::sync::Arc<kurode_term::TerminalSnapshot> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            drain_terminal_events(app, rx);
            if let Some(id) = app.active_terminal
                && let Some(snapshot) = app.terminals.snapshot(id)
                && predicate(&snapshot)
            {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "terminal snapshot condition timed out"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn explorer_edit_save_undo_redo_tabs_and_dirty_close_guard() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        let initial = render_text(&mut app, 140, 40);
        assert!(initial.contains("No AI session"));
        assert!(initial.contains("notes.txt"));

        // Alt+1 focuses Explorer; it starts on the "src" directory, Down moves to notes.txt.
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Explorer);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.tree.selected().unwrap().name, "notes.txt");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.focus, Focus::Editor);
        assert_eq!(app.tabs.len(), 1);
        assert!(app.tabs[0].document.path().unwrap().ends_with("notes.txt"));

        // Type into the document, save, undo and redo.
        press(&mut app, KeyCode::Char('X'), KeyModifiers::SHIFT);
        assert_eq!(app.tabs[0].document.text(), "Xhello world\n");
        assert!(app.tabs[0].document.is_dirty());
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(
            fs::read_to_string(temp.path().join("notes.txt")).unwrap(),
            "Xhello world\n"
        );
        assert!(!app.tabs[0].document.is_dirty());
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs[0].document.text(), "hello world\n");
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs[0].document.text(), "Xhello world\n");

        // Open a second tab; Ctrl+Tab cycles; rendering shows both tabs.
        app.open_file(temp.path().join("src/main.rs"));
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab, Some(1));
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("main.rs"));
        assert!(rendered.contains("notes.txt"));
        press(&mut app, KeyCode::Tab, KeyModifiers::CONTROL);
        assert_eq!(app.active_tab, Some(0));
        press(
            &mut app,
            KeyCode::BackTab,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(app.active_tab, Some(1));

        // Dirty tab refuses to close.
        press(&mut app, KeyCode::Char('z'), KeyModifiers::NONE);
        assert!(app.tabs[1].document.is_dirty());
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs.len(), 2);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Unsaved changes"))
        );

        // Save then close with Ctrl+W.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab, Some(0));
        assert_eq!(app.tabs[0].document.file_name(), "notes.txt");
    }

    #[test]
    fn terminal_focus_passthrough_real_pty_and_terminal_tabs() {
        let temp = workspace_fixture();
        let (mut app, mut rx) = new_app(temp.path(), shell_only_config(), (140, 40));
        app.open_file(temp.path().join("notes.txt"));
        // Add an unsaved editor edit to prove Ctrl+Z inside the terminal does not undo it.
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        assert_eq!(app.tabs[0].document.text(), "Ahello world\n");

        app.start_default_terminal();
        assert_eq!(app.terminals.len(), 1);
        let shell_id = app.active_terminal.expect("active terminal");
        assert_eq!(app.focus, Focus::Editor, "startup does not steal focus");

        // Drain initial output and wait for a prompt/echo-ready screen.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut ready = false;
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut rx);
            let snapshot = app.terminals.snapshot(shell_id).unwrap();
            if (0..snapshot.rows as usize).any(|row| !snapshot.row_text(row).trim().is_empty()) {
                ready = true;
                break;
            }
            if Instant::now().duration_since(deadline - Duration::from_secs(20))
                > Duration::from_millis(150)
            {
                app.terminals
                    .write(shell_id, b"echo KURODE_READY\r")
                    .unwrap();
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(ready, "shell produced output");

        // Alt+3 focuses the PTY; Keystrokes go to the child, not the editor.
        press(&mut app, KeyCode::Char('3'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::AiDock);
        for ch in "echo KURODE_KEY_ROUTING".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let snapshot = wait_for_snapshot(&mut app, &mut rx, |snapshot| {
            let text: String = (0..snapshot.rows as usize)
                .map(|row| snapshot.row_text(row))
                .collect::<Vec<_>>()
                .join("\n");
            text.matches("KURODE_KEY_ROUTING").count() >= 1
        });
        let text: String = (0..snapshot.rows as usize)
            .map(|row| snapshot.row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("KURODE_KEY_ROUTING"));

        // Ctrl+Z is encoded as 0x1a to the PTY and must not undo the editor buffer.
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        std::thread::sleep(Duration::from_millis(150));
        drain_terminal_events(&mut app, &mut rx);
        assert_eq!(app.tabs[0].document.text(), "Ahello world\n");

        // Alt+2 returns to the editor; Ctrl+Z now undoes the editor edit.
        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Editor);
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs[0].document.text(), "hello world\n");

        // Render and hit-test separators; drag the sidebar separator and debounce resize.
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Shell"));
        let layout = app.ui.last_layout.expect("layout after render");
        let sep = layout.sidebar_separator.expect("sidebar separator");
        let before_cols = app.terminals.session(shell_id).unwrap().current_size().0;
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sep.x,
            row: sep.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: sep.x + 12,
            row: sep.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: sep.x + 12,
            row: sep.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        let after_layout = app.current_layout();
        assert!(after_layout.sidebar.unwrap().width > layout.sidebar.unwrap().width);
        assert!(
            app.pending_resize_at.is_some(),
            "drag arms the 30ms PTY resize debounce"
        );
        app.flush_pending_resize();
        let expected = after_layout.terminal_size().unwrap();
        assert_eq!(
            app.terminals.session(shell_id).unwrap().current_size(),
            expected
        );
        assert!(expected.0 <= before_cols);

        // Ctrl+J toggles the bottom panel and requests a resize; the AI dock
        // stays fixed on the right.
        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Problems
        );
        app.flush_pending_resize();
        let panel_layout = app.current_layout();
        assert!(panel_layout.bottom_panel.is_some());
        assert!(panel_layout.ai_dock.is_some());
        assert_eq!(
            app.terminals.session(shell_id).unwrap().current_size(),
            panel_layout.terminal_size().unwrap()
        );
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(!app.ui.layout_state.bottom_panel_open);

        // Terminal tabs: open picker, spawn a second Shell, switch and close.
        app.handle_action(Action::NewTerminalPicker);
        assert!(app.overlay.is_some());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        assert_eq!(app.terminals.len(), 2);
        let second_id = app.active_terminal.unwrap();
        assert_ne!(second_id, shell_id);
        app.handle_action(Action::TerminalNextTab);
        assert_eq!(app.active_terminal, Some(shell_id));
        app.handle_action(Action::TerminalCloseTab);
        assert_eq!(app.terminals.len(), 1);
        assert_eq!(app.active_terminal, Some(second_id));
        app.handle_action(Action::TerminalCloseTab);
        assert_eq!(app.terminals.len(), 0);
        assert_eq!(app.active_terminal, None);
    }

    #[test]
    fn default_preset_falls_back_to_shell_and_picker_marks_missing_cli() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), fallback_config(), (120, 36));
        app.start_default_terminal();
        assert_eq!(app.terminals.len(), 1);
        let id = app.active_terminal.unwrap();
        assert_eq!(app.terminals.session(id).unwrap().name(), "Shell");

        app.handle_action(Action::NewTerminalPicker);
        let overlay = app.overlay.as_ref().unwrap();
        assert_eq!(overlay.title, "New AI CLI Tab");
        assert!(!overlay.items[0].enabled);
        assert!(overlay.items[1].enabled);
        assert_eq!(overlay.selected_index(), Some(1));
        assert!(overlay.items[0].hint.contains("not found"));
        app.handle_action(Action::OverlayCancel);
        assert!(app.overlay.is_none());

        // Invalid theme falls back to Tokyo Night with a visible warning toast.
        let mut config = shell_only_config();
        config.ui.theme = "does-not-exist".to_owned();
        let (tx, _rx) = mpsc::unbounded_channel();
        let (review_tx, _review_rx) = mpsc::unbounded_channel();
        let (search_tx, _search_rx) = mpsc::unbounded_channel();
        let (syntax_tx, _syntax_rx) = mpsc::unbounded_channel();
        let (lsp_tx, _lsp_rx) = mpsc::unbounded_channel();
        let channels = AppChannels {
            events: tx,
            review: review_tx,
            search: search_tx,
            syntax: syntax_tx,
            lsp: lsp_tx,
        };
        let app = App::new(
            temp.path().to_path_buf(),
            config,
            no_lsp_languages(),
            BTreeMap::new(),
            default_test_config_dir(temp.path()),
            channels,
            (120, 36),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(app.ui.theme.name, "tokyo-night");
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .message
                .contains("does-not-exist")
        );
    }

    #[test]
    fn overlay_skips_disabled_items_and_mouse_hits_route_to_ui() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), fallback_config(), (120, 36));
        app.handle_action(Action::NewTerminalPicker);
        // First enabled item is Shell (index 1); Up wraps past disabled Claude to Shell.
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.overlay.as_ref().unwrap().selected_index(), Some(1));
        let _ = render_text(&mut app, 120, 36);
        let layout = app.ui.last_layout.unwrap();
        let plus = layout.dock_tabs;
        app.overlay = None;
        let _ = render_text(&mut app, 120, 36);
        let before = app.terminals.len();
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: plus.right() - 1,
            row: plus.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.overlay.is_some());
        assert_eq!(app.terminals.len(), before);
    }

    #[test]
    fn clipboard_selection_copy_cut_paste_roundtrip() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 36));
        app.open_file(temp.path().join("src/main.rs"));
        press(
            &mut app,
            KeyCode::End,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        // Cut removes the selected text and caches it without touching the
        // developer's real OS clipboard (test apps use the internal override).
        assert!(!app.tabs[0].document.text().contains("fn main"));
        assert_eq!(app.clipboard_cache, "fn main() {}\n");
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert!(app.tabs[0].document.text().contains("fn main() {}"));
    }

    #[test]
    fn layout_shortcuts_toggle_focus_dock_sidebar_and_maximize() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        assert_eq!(app.focus, Focus::Editor);

        press(&mut app, KeyCode::Char('`'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::AiDock);
        assert!(app.ui.layout_state.dock_visible);
        press(&mut app, KeyCode::Char('`'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::Editor);
        assert!(!app.ui.layout_state.dock_visible);
        press(&mut app, KeyCode::Char('`'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::AiDock);
        assert!(app.ui.layout_state.dock_visible);

        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Editor);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.sidebar_collapsed);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(!app.ui.layout_state.sidebar_collapsed);

        press(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_maximized);
        assert_eq!(app.focus, Focus::AiDock);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Editor);
        assert!(!app.ui.layout_state.dock_maximized);

        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.bottom_panel_open);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(!app.ui.layout_state.bottom_panel_open);
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Explorer);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.sidebar_collapsed);
        assert_eq!(app.focus, Focus::Editor);

        // F1 opens the command palette; Esc cancels it.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app.palette.is_some());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.palette.is_none());
    }

    #[test]
    fn mouse_wheel_scrolls_editor_and_sidebar_without_panicking() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 36));
        let long_text = (0..100).map(|i| format!("line {i}\n")).collect::<String>();
        fs::write(temp.path().join("long.txt"), long_text).unwrap();
        let _ = render_text(&mut app, 120, 36);
        app.open_file(temp.path().join("long.txt"));
        let _ = render_text(&mut app, 120, 36);
        let layout = app.ui.last_layout.unwrap();
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: layout.editor_content.x + 5,
            row: layout.editor_content.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        let _ = render_text(&mut app, 120, 36);
        assert!(app.tabs[0].scroll_top > 0);
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: layout.editor_content.x + 5,
            row: layout.editor_content.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        let _ = render_text(&mut app, 120, 36);
        assert_eq!(app.tabs[0].scroll_top, 0);
    }

    #[test]
    fn m15_escape_hatches_and_atomic_indent_undo_work() {
        let temp = workspace_fixture();
        fs::write(temp.path().join("indented.rs"), "    let a = 1;").unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));

        // Atomic newline + indent undo: one Ctrl+Z undoes both newline and indent.
        app.open_file(temp.path().join("indented.rs"));
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.tabs[0].document.text(), "    let a = 1;\n    ");
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs[0].document.text(), "    let a = 1;");

        // Ctrl+Shift+M maximizes into AiDock AND un-maximizes from inside AiDock.
        press(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_maximized);
        assert_eq!(app.focus, Focus::AiDock);
        press(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(!app.ui.layout_state.dock_maximized);

        // Ctrl+Shift+` and Ctrl+Shift+~ open NewTerminalPicker even from AiDock.
        press(
            &mut app,
            KeyCode::Char('~'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.overlay.is_some());
        assert_eq!(app.overlay.as_ref().unwrap().title, "New AI CLI Tab");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
    }

    #[test]
    fn m15_theme_picker_live_previews_cancels_and_commits() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        assert_eq!(app.ui.theme.name, "tokyo-night");

        // Alt+T opens Theme Picker and Down previews next theme live.
        press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        assert!(app.overlay.is_some());
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.ui.theme.name, "catppuccin-mocha");

        // Esc reverts to original theme.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        assert_eq!(app.ui.theme.name, "tokyo-night");

        // Reopen, move twice to kanagawa-wave, Enter commits.
        press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.ui.theme.name, "kanagawa-wave");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        assert_eq!(app.ui.theme.name, "kanagawa-wave");
        assert_eq!(app.config.ui.theme, "kanagawa-wave");
    }

    #[test]
    fn round2_explorer_scroll_persists_across_renders_and_folder_click_focuses() {
        let temp = workspace_fixture();
        for idx in 0..45 {
            fs::write(temp.path().join(format!("file_{idx:02}.txt")), "x\n").unwrap();
        }
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 24));
        let _ = render_text(&mut app, 120, 24);
        let layout = app.ui.last_layout.unwrap();
        assert_eq!(app.explorer_scroll, 0);

        // Mouse wheel down scrolls explorer and MUST NOT snap back to 0 on render().
        for _ in 0..4 {
            app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: layout.sidebar_entries.x + 2,
                row: layout.sidebar_entries.y + 2,
                modifiers: KeyModifiers::NONE,
            }));
        }
        let scrolled = app.explorer_scroll;
        assert!(scrolled > 0);
        let _ = render_text(&mut app, 120, 24);
        assert_eq!(app.explorer_scroll, scrolled);

        // Mouse wheel back to top, then click folder "src" -> stays focused in Explorer.
        app.explorer_scroll = 0;
        let _ = render_text(&mut app, 120, 24);
        let layout = app.ui.last_layout.unwrap();
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: layout.sidebar_entries.x + 3,
            row: layout.sidebar_entries.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.focus, Focus::Explorer);
    }

    #[test]
    fn round2_maximize_exits_on_alt1_and_close_last_terminal_and_idle_motion_noops() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), shell_only_config(), (120, 30));
        app.start_default_terminal();
        let id = app.active_terminal.unwrap();

        // Idle MouseEventKind::Moved returns false (no redundant redraw).
        let changed = app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!changed);

        // Maximize dock, then Alt+1 exits maximize into Explorer.
        press(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_maximized);
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Explorer);
        assert!(!app.ui.layout_state.dock_maximized);

        // Maximize dock again, then closing the last terminal exits maximize back to Editor.
        press(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_maximized);
        app.close_terminal(id);
        assert_eq!(app.focus, Focus::Editor);
        assert!(!app.ui.layout_state.dock_maximized);
    }

    #[test]
    fn round2_multiline_tab_outdent_and_ctrl_backspace_and_path_dedup() {
        let temp = workspace_fixture();
        fs::write(temp.path().join("multi.txt"), "one\ntwo\nthree").unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        app.open_file(temp.path().join("multi.txt"));
        // Opening via relative path should deduplicate against absolute path.
        app.open_file("multi.txt");
        assert_eq!(app.tabs.len(), 1);

        // Select lines 0..=1, press Tab -> indents both lines atomically instead of replacing!
        press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::End, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.tabs[0].document.text(), "    one\n    two\nthree");
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.tabs[0].document.text(), "one\ntwo\nthree");

        // Ctrl+Backspace deletes word left cleanly.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::End, KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Backspace, KeyModifiers::CONTROL);
        assert_eq!(app.tabs[0].document.text(), "one\ntwo\n");
    }

    fn review_config(mode: ReviewMode) -> Config {
        let mut config = Config::default();
        config.review.mode = mode;
        config.review.baseline_strategy = BaselineStrategy::OnOpen;
        config
    }

    fn send_mouse(
        app: &mut App,
        kind: MouseEventKind,
        column: u16,
        row: u16,
        modifiers: KeyModifiers,
    ) {
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        }));
    }

    fn click_hit(app: &mut App, target: HitTarget) {
        let region = app
            .ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == target)
            .unwrap_or_else(|| panic!("missing hit region for {target:?}"))
            .rect;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
                kind,
                column: region.x + 1,
                row: region.y,
                modifiers: KeyModifiers::NONE,
            }));
        }
    }

    #[test]
    fn ctrl_l_context_reference_formats_for_editor_and_explorer() {
        let temp = workspace_fixture();
        fs::write(
            temp.path().join("src/main.rs"),
            "fn main() {\n    let x = 1;\n    let y = 2;\n}\n",
        )
        .unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        app.open_file(temp.path().join("src/main.rs"));

        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(2, 3), false);
        assert_eq!(app.build_context_reference().unwrap(), "@src/main.rs:L3 ");

        // Single-line selection.
        {
            let buffer = app.tabs[0].document.buffer_mut();
            buffer.set_cursor(Position::new(1, 4), false);
            buffer.set_cursor(Position::new(1, 7), true);
        }
        assert!(app.tabs[0].document.buffer().has_selection());
        assert_eq!(app.build_context_reference().unwrap(), "@src/main.rs:L2 ");

        // Multi-line selection.
        {
            let buffer = app.tabs[0].document.buffer_mut();
            buffer.set_cursor(Position::new(1, 4), false);
            buffer.set_cursor(Position::new(2, 8), true);
        }
        assert_eq!(
            app.build_context_reference().unwrap(),
            "@src/main.rs:L2-L3 "
        );

        // A selection ending at column 0 of the next line excludes that line.
        {
            let buffer = app.tabs[0].document.buffer_mut();
            buffer.set_cursor(Position::new(1, 4), false);
            buffer.set_cursor(Position::new(2, 0), true);
        }
        assert_eq!(app.build_context_reference().unwrap(), "@src/main.rs:L2 ");

        // No selection in file mode injects the whole file reference.
        app.tabs[0].document.buffer_mut().clear_selection();
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(3, 0), false);
        app.config.editor.context_injection = ContextInjectionMode::File;
        assert_eq!(app.build_context_reference().unwrap(), "@src/main.rs ");
        app.config.editor.context_injection = ContextInjectionMode::Line;
        assert_eq!(app.build_context_reference().unwrap(), "@src/main.rs:L4 ");

        // Explorer selected directory (with trailing slash) and file.
        app.set_focus(Focus::Explorer);
        let dir_index = app
            .tree
            .entries()
            .iter()
            .position(|entry| entry.is_dir && entry.name == "src")
            .unwrap();
        app.tree.select_index(dir_index);
        assert_eq!(app.build_context_reference().unwrap(), "@src/ ");
        app.tree.expand_selected().unwrap();
        let file_index = app
            .tree
            .entries()
            .iter()
            .position(|entry| !entry.is_dir && entry.name == "main.rs")
            .unwrap();
        app.tree.select_index(file_index);
        assert_eq!(app.build_context_reference().unwrap(), "@src/main.rs ");
    }

    #[test]
    fn ctrl_l_pastes_context_into_live_terminal_without_enter_and_focuses_dock() {
        let temp = workspace_fixture();
        fs::write(
            temp.path().join("src/main.rs"),
            "fn main() {\n    let x = 1;\n}\n",
        )
        .unwrap();
        let (mut app, mut rx) = new_app(temp.path(), shell_only_config(), (140, 40));
        app.open_file(temp.path().join("src/main.rs"));
        {
            let buffer = app.tabs[0].document.buffer_mut();
            buffer.set_cursor(Position::new(0, 0), false);
            buffer.set_cursor(Position::new(1, 6), true);
        }
        app.start_default_terminal();
        let shell_id = app.active_terminal.expect("shell spawned");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut ready = false;
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut rx);
            let snapshot = app.terminals.snapshot(shell_id).unwrap();
            if (0..snapshot.rows as usize).any(|row| !snapshot.row_text(row).trim().is_empty()) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(ready, "shell produced initial output");
        std::thread::sleep(Duration::from_millis(80));
        drain_terminal_events(&mut app, &mut rx);

        assert_eq!(app.focus, Focus::Editor);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::AiDock);
        let snapshot = wait_for_snapshot(&mut app, &mut rx, |snapshot| {
            (0..snapshot.rows as usize)
                .any(|row| snapshot.row_text(row).contains("@src/main.rs:L1-L2"))
        });
        assert!(
            (0..snapshot.rows as usize)
                .any(|row| snapshot.row_text(row).contains("@src/main.rs:L1-L2"))
        );

        // Typing after the injected reference lands on the same input line,
        // proving no Enter was appended by the paste.
        for ch in "explain".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let _snapshot = wait_for_snapshot(&mut app, &mut rx, |snapshot| {
            (0..snapshot.rows as usize).any(|row| {
                snapshot
                    .row_text(row)
                    .contains("@src/main.rs:L1-L2 explain")
            })
        });
    }

    #[test]
    fn ctrl_l_warns_without_file_or_active_terminal() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::Editor);
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .message
                .contains("No active file")
        );
        app.open_file(temp.path().join("src/main.rs"));
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Explorer);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .message
                .contains("No active AI CLI terminal")
        );
    }

    #[test]
    fn alt_r_toggles_review_mode_at_runtime_and_status_bar_reflects_it() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), review_config(ReviewMode::Passive), (140, 40));
        app.open_file(temp.path().join("src/main.rs"));
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Passive · 0 hunks"));
        press(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
        assert_eq!(app.review.mode(), ReviewMode::Interactive);
        assert_eq!(app.config.review.mode, ReviewMode::Interactive);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Interactive · 0 hunks"));
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .message
                .contains("Review mode: Interactive")
        );
        press(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
        assert_eq!(app.review.mode(), ReviewMode::Passive);
        assert_eq!(app.config.review.mode, ReviewMode::Passive);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Passive · 0 hunks"));
    }

    #[test]
    fn terminal_activity_states_render_in_dock_and_status_bar_and_clear_on_focus() {
        let temp = workspace_fixture();
        let (mut app, mut rx) = new_app(temp.path(), activity_script_config(), (140, 40));
        app.start_default_terminal();
        let id = app.active_terminal.expect("activity preset spawned");

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut saw_active = false;
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut rx);
            app.poll_terminal_activity();
            if app.terminal_states.get(&id) == Some(&ActivityState::Active) {
                saw_active = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_active, "terminal never entered Active");
        let rendered = render_text(&mut app, 140, 40);
        let active_lines: Vec<&str> = rendered.lines().filter(|line| line.contains('●')).collect();
        assert!(
            active_lines.len() >= 2,
            "dock tab and status bar should both show ●: {rendered}"
        );

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut saw_attention = false;
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut rx);
            app.poll_terminal_activity();
            if app.terminal_states.get(&id) == Some(&ActivityState::Attention) {
                saw_attention = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_attention, "terminal never entered Attention");
        let rendered = render_text(&mut app, 140, 40);
        let attention_lines: Vec<&str> =
            rendered.lines().filter(|line| line.contains('◆')).collect();
        assert!(
            attention_lines.len() >= 2,
            "dock tab and status bar should both show ◆: {rendered}"
        );
        assert!(attention_lines.iter().any(|line| line.contains("Agent")));

        // Focusing the dock clears the Attention state for that tab.
        press(&mut app, KeyCode::Char('3'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::AiDock);
        assert_ne!(
            app.terminal_states.get(&id),
            Some(&ActivityState::Attention)
        );

        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < ready_deadline {
            drain_terminal_events(&mut app, &mut rx);
            app.poll_terminal_activity();
            if app.terminal_states.get(&id) == Some(&ActivityState::Ready) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(app.terminal_states.get(&id), Some(&ActivityState::Ready));
        let rendered = render_text(&mut app, 140, 40);
        let ready_lines: Vec<&str> = rendered.lines().filter(|line| line.contains('○')).collect();
        assert!(
            ready_lines.len() >= 2,
            "dock tab and status bar should both show ○: {rendered}"
        );
    }

    #[test]
    fn interactive_mode_alt_y_accepts_and_alt_n_rejects_hunks_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        let path = temp.path().join("src/main.rs");
        fs::write(&path, "fn main() {\n    old();\n}\n").unwrap();
        let (mut app, _rx) = new_app(
            temp.path(),
            review_config(ReviewMode::Interactive),
            (140, 40),
        );
        app.open_file(&path);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 5), false);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Interactive · 0 hunks"));

        fs::write(&path, "fn main() {\n    new();\n}\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        assert_eq!(app.tabs[0].document.text(), "fn main() {\n    new();\n}\n");
        assert!(!app.tabs[0].document.is_dirty());
        assert_eq!(app.tabs[0].document.cursor(), Position::new(1, 5));
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Interactive · 1 hunk"));
        assert!(rendered.contains("[Accept]"));
        assert!(rendered.contains("[Reject]"));
        assert!(rendered.contains("old();"));
        assert!(rendered.contains("new();"));

        // Alt+Y accepts: baseline moves to disk, disk itself is unchanged.
        press(&mut app, KeyCode::Char('y'), KeyModifiers::ALT);
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
        assert_eq!(
            app.review.baseline().get(&app.review.key(&path)).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Interactive · 0 hunks"));
        assert!(!rendered.contains("[Accept]"));

        // A new external edit arrives; Alt+N rejects and restores disk/buffer.
        fs::write(&path, "fn main() {\n    changed();\n}\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        assert_eq!(
            app.tabs[0].document.text(),
            "fn main() {\n    changed();\n}\n"
        );
        press(&mut app, KeyCode::Char('n'), KeyModifiers::ALT);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
        assert_eq!(app.tabs[0].document.text(), "fn main() {\n    new();\n}\n");
        assert!(!app.tabs[0].document.is_dirty());
        assert!(app.review.hunks(&path).unwrap().is_empty());
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Interactive · 0 hunks"));

        // Mouse click on the inline action bar Accept button also works.
        fs::write(&path, "fn main() {\n    final();\n}\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("[Accept]"));
        click_hit(&mut app, HitTarget::ReviewAccept);
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(
            app.review.baseline().get(&app.review.key(&path)).unwrap(),
            "fn main() {\n    final();\n}\n"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    final();\n}\n"
        );
    }

    #[test]
    fn interactive_navigation_and_whole_file_accept_reject_shortcuts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("many.txt");
        let baseline = "a\nb\nc\nd\ne\nf\ng\nh\n";
        fs::write(&path, baseline).unwrap();
        let (mut app, _rx) = new_app(
            temp.path(),
            review_config(ReviewMode::Interactive),
            (140, 40),
        );
        app.open_file(&path);
        let edited = "A\nb\nc\nd\ne\nf\ng\nH\n";
        fs::write(&path, edited).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 2);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Interactive · 2 hunks"));
        assert_eq!(app.selected_hunk_index(&path), 0);

        press(&mut app, KeyCode::Char(']'), KeyModifiers::ALT);
        assert_eq!(app.selected_hunk_index(&path), 1);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::ALT);
        assert_eq!(app.selected_hunk_index(&path), 0);
        press(&mut app, KeyCode::Char('['), KeyModifiers::ALT);
        assert_eq!(app.selected_hunk_index(&path), 1);

        // Alt+Shift+Y accepts all hunks: baseline equals disk, disk unchanged.
        press(
            &mut app,
            KeyCode::Char('Y'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert_eq!(app.selected_hunk_index(&path), 0);

        // New modifications, then Alt+Shift+N rejects all back to baseline.
        let changed = "X\nb\nc\nd\ne\nf\ng\nY\n";
        fs::write(&path, changed).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 2);
        press(
            &mut app,
            KeyCode::Char('N'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert_eq!(app.tabs[0].document.text(), edited);
        assert!(!app.tabs[0].document.is_dirty());
    }

    #[test]
    fn passive_mode_hot_reloads_clean_files_preserves_cursor_and_handles_dirty_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("big.txt");
        let original: String = (1..=60).map(|index| format!("line {index}\n")).collect();
        fs::write(&path, &original).unwrap();
        let (mut app, _rx) = new_app(temp.path(), review_config(ReviewMode::Passive), (140, 40));
        app.open_file(&path);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(12, 3), false);
        app.tabs[0].scroll_top = 10;
        assert_eq!(app.tabs[0].scroll_top, 10);

        // Clean external edit far from the cursor hot-reloads silently while
        // preserving cursor and scroll positions.
        let updated = original.replace("line 20", "line 20 AI");
        fs::write(&path, &updated).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.tabs[0].document.text(), updated);
        assert!(!app.tabs[0].document.is_dirty());
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("line 20 AI"));
        assert!(rendered.contains("Review: Passive · 1 hunk"));
        assert_eq!(app.tabs[0].document.cursor(), Position::new(12, 3));
        assert_eq!(app.tabs[0].scroll_top, 10);

        // Dirty local buffer + external edit shows a conflict banner.
        {
            let buffer = app.tabs[0].document.buffer_mut();
            buffer.set_cursor(Position::new(0, 0), false);
            buffer.insert_text("local ");
        }
        assert!(app.tabs[0].document.is_dirty());
        let with_line30 = updated.replace("line 30", "line 30 disk");
        fs::write(&path, &with_line30).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert!(app.tabs[0].document.text().starts_with("local line 1"));
        assert!(app.pending_conflicts.contains_key(&app.review.key(&path)));
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("big.txt changed on disk"));
        assert!(rendered.contains("[Reload]"));
        assert!(rendered.contains("[Diff]"));
        assert!(rendered.contains("[Keep Mine]"));
        assert!(!rendered.contains("[Accept]"));

        // Clicking Reload replaces the buffer with incoming disk content.
        click_hit(&mut app, HitTarget::ConflictReload);
        assert!(app.pending_conflicts.is_empty());
        assert_eq!(app.tabs[0].document.text(), with_line30);
        assert!(!app.tabs[0].document.is_dirty());
        let rendered = render_text(&mut app, 140, 40);
        assert!(!rendered.contains("changed on disk"));

        // Keep Mine keeps local dirty edits and clears the banner.
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 0), false);
        app.tabs[0].document.buffer_mut().insert_text("mine ");
        let with_line40 = with_line30.replace("line 40", "line 40 disk");
        fs::write(&path, &with_line40).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert!(app.pending_conflicts.contains_key(&app.review.key(&path)));
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::ConflictKeepMine);
        assert!(app.pending_conflicts.is_empty());
        assert!(app.tabs[0].document.is_dirty());
        assert!(app.tabs[0].document.text().starts_with("mine "));
        assert_eq!(fs::read_to_string(&path).unwrap(), with_line40);

        // Conflict Diff opens the dedicated diff view; Esc closes it.
        let with_line45 = with_line40.replace("line 45", "line 45 disk");
        fs::write(&path, &with_line45).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::ConflictDiff);
        assert!(app.diff_view.is_some());
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Diff: big.txt"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.diff_view.is_none());
    }

    #[test]
    fn passive_diff_view_navigates_hunks_and_reverts_single_hunk_to_disk() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.txt");
        fs::write(&path, "a\nb\nc\nd\ne\nf\ng\n").unwrap();
        let (mut app, _rx) = new_app(temp.path(), review_config(ReviewMode::Passive), (140, 40));
        app.open_file(&path);
        let edited = "A\nb\nc\nd\ne\nf\nG\n";
        fs::write(&path, edited).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 2);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Passive · 2 hunks"));
        assert!(!rendered.contains("[Accept]"));
        assert!(!rendered.contains("[Reject]"));

        // Alt+N is blocked outside the diff view in passive mode.
        press(&mut app, KeyCode::Char('n'), KeyModifiers::ALT);
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(app.toast.as_ref().unwrap().message.contains("Alt+D"));

        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert!(app.diff_view.is_some());
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Diff: sample.txt · 1/2"));
        assert!(rendered.contains("• Unified"));
        assert!(rendered.contains("@@ -1,1 +1,1 @@"));
        assert!(rendered.contains("@@ -7,1 +7,1 @@"));

        press(&mut app, KeyCode::Char(']'), KeyModifiers::ALT);
        assert_eq!(app.selected_hunk_index(&path), 1);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Diff: sample.txt · 2/2"));

        press(&mut app, KeyCode::Char('v'), KeyModifiers::ALT);
        assert_eq!(
            app.diff_view.as_ref().unwrap().layout,
            DiffLayout::SideBySide
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("• Split"));
        click_hit(&mut app, HitTarget::DiffLayoutUnified);
        assert_eq!(app.diff_view.as_ref().unwrap().layout, DiffLayout::Unified);
        let _ = render_text(&mut app, 140, 40);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::ALT);
        assert_eq!(
            app.diff_view.as_ref().unwrap().layout,
            DiffLayout::SideBySide
        );

        // Revert the selected (second) hunk with Alt+N.
        press(&mut app, KeyCode::Char('n'), KeyModifiers::ALT);
        let reverted = "A\nb\nc\nd\ne\nf\ng\n";
        assert_eq!(fs::read_to_string(&path).unwrap(), reverted);
        assert_eq!(app.tabs[0].document.text(), reverted);
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        assert_eq!(app.selected_hunk_index(&path), 0);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Diff: sample.txt · 1/1"));

        // Esc closes the diff view; Alt+R switches to Interactive and Alt+Y
        // accepts the remaining hunk into the baseline.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.diff_view.is_none());
        press(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
        assert_eq!(app.review.mode(), ReviewMode::Interactive);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::ALT);
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), reverted);
        assert_eq!(
            app.review.baseline().get(&app.review.key(&path)).unwrap(),
            reverted
        );
    }

    #[test]
    fn workspace_watcher_feeds_review_events_end_to_end_into_app() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("watched.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let (mut app, _term_rx, mut review_rx, _review_tx) =
            new_app_with_review(temp.path(), review_config(ReviewMode::Passive), (140, 40));
        app.open_file(&path);
        fs::write(&path, "one\nTWO\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut applied = false;
        while Instant::now() < deadline {
            match review_rx.try_recv() {
                Ok(event) => {
                    app.handle_review_event(event);
                    if app.tabs[0].document.text() == "one\nTWO\n" {
                        applied = true;
                        break;
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(applied, "workspace watcher did not deliver the disk change");
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Passive · 1 hunk"));
    }

    #[test]
    fn on_ai_active_baseline_strategy_resets_open_file_baselines() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("ai.rs");
        fs::write(&path, "before\n").unwrap();
        let mut config = Config::default();
        config.review.baseline_strategy = BaselineStrategy::OnAiActive;
        let (mut app, _rx) = new_app(temp.path(), config, (140, 40));
        app.open_file(&path);
        fs::write(&path, "after\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        // Pending unreviewed hunks survive a Ready -> Active flicker.
        app.on_ai_became_active();
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);

        // Once accepted, the next AI active turn seeds cleanly.
        press(&mut app, KeyCode::Char('y'), KeyModifiers::ALT);
        assert!(app.review.hunks(&path).unwrap().is_empty());
        app.on_ai_became_active();
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(
            app.review.baseline().get(&app.review.key(&path)).unwrap(),
            "after\n"
        );
        assert_eq!(app.selected_hunk_index(&path), 0);

        // The OnOpen strategy leaves pending hunks untouched on AI activity.
        let (mut on_open, _rx) =
            new_app(temp.path(), review_config(ReviewMode::Passive), (140, 40));
        on_open.open_file(&path);
        fs::write(&path, "later\n").unwrap();
        on_open.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(on_open.review.hunks(&path).unwrap().len(), 1);
        on_open.on_ai_became_active();
        assert_eq!(on_open.review.hunks(&path).unwrap().len(), 1);
    }

    fn init_git_repo_with_file(root: &Path, name: &str, content: &str) {
        let repo = git2::Repository::init(root).unwrap();
        fs::write(root.join(name), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(name)).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("Kurode Test", "test@example.com").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
            .unwrap();
    }

    #[test]
    fn git_head_baseline_and_git_status_markers_flow_into_the_ui() {
        let temp = tempfile::tempdir().unwrap();
        init_git_repo_with_file(temp.path(), "tracked.rs", "fn main() {}\n");
        let path = temp.path().join("tracked.rs");
        fs::write(&path, "fn main() { println!(\"hi\"); }\n").unwrap();
        let mut config = Config::default();
        config.review.mode = ReviewMode::Passive;
        config.review.baseline_strategy = BaselineStrategy::GitHead;
        let (mut app, _rx) = new_app(temp.path(), config, (140, 40));
        app.open_file(&path);
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        assert_eq!(
            app.review.baseline().get(&app.review.key(&path)).unwrap(),
            "fn main() {}\n"
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Review: Passive · 1 hunk"));
        assert!(
            rendered
                .lines()
                .any(|line| line.contains("tracked.rs") && line.contains('M')),
            "sidebar shows the Git modified marker: {rendered}"
        );
    }

    #[test]
    fn local_save_syncs_baseline_and_closing_tab_clears_review_state() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("saved.txt");
        fs::write(&path, "base\n").unwrap();
        let (mut app, _rx) = new_app(
            temp.path(),
            review_config(ReviewMode::Interactive),
            (140, 40),
        );
        app.open_file(&path);
        app.tabs[0].document.buffer_mut().move_document_end(false);
        app.tabs[0].document.buffer_mut().insert_text("mine\n");
        assert!(app.tabs[0].document.is_dirty());
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(!app.tabs[0].document.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\nmine\n");
        assert!(app.review.hunks(&path).unwrap().is_empty());
        assert_eq!(
            app.review.baseline().get(&app.review.key(&path)).unwrap(),
            "base\nmine\n"
        );

        // A watcher echo for our own save creates neither hunks nor conflict.
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert!(app.pending_conflicts.is_empty());
        assert!(app.review.hunks(&path).unwrap().is_empty());

        // External edit + diff view, then Ctrl+W closes the tab and cleans up.
        fs::write(&path, "external\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert!(app.diff_view.is_some());
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert!(app.tabs.is_empty());
        assert!(app.review.file_review(&path).is_none());
        assert!(app.diff_view.is_none());
    }

    #[test]
    fn interactive_mode_dirty_conflict_shows_banner_and_reload_action() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("conflict.txt");
        fs::write(&path, "alpha\nbeta\n").unwrap();
        let (mut app, _rx) = new_app(
            temp.path(),
            review_config(ReviewMode::Interactive),
            (140, 40),
        );
        app.open_file(&path);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 0), false);
        app.tabs[0].document.buffer_mut().insert_text("local ");
        fs::write(&path, "alpha\nbeta\ndisk\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert!(app.tabs[0].document.is_dirty());
        assert!(app.tabs[0].document.text().starts_with("local "));
        assert!(app.pending_conflicts.contains_key(&app.review.key(&path)));
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("conflict.txt changed on disk"));
        assert!(rendered.contains("[Reload]"));
        assert!(rendered.contains("[Diff]"));
        assert!(rendered.contains("[Keep Mine]"));
        assert!(!rendered.contains("[Accept]"));

        click_hit(&mut app, HitTarget::ConflictReload);
        assert!(app.pending_conflicts.is_empty());
        assert_eq!(app.tabs[0].document.text(), "alpha\nbeta\ndisk\n");
        assert!(!app.tabs[0].document.is_dirty());
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("[Accept]"));
        assert!(rendered.contains("Review: Interactive · 1 hunk"));
    }

    #[test]
    fn m25_diff_and_inline_scroll_tree_refresh_untitled_click_and_focused_bell() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tall.txt");
        let original: String = (1..=60).map(|i| format!("old {i}\n")).collect();
        fs::write(&path, &original).unwrap();
        let mut config = review_config(ReviewMode::Interactive);
        #[cfg(windows)]
        let bell_preset = TerminalPreset {
            name: "Bell".to_owned(),
            cmd: "powershell".to_owned(),
            args: vec![
                "-NoLogo".to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "1..6 | ForEach-Object { [Console]::Out.Write([char]7); [Console]::Out.Flush(); Start-Sleep -Milliseconds 200 }; Start-Sleep -Seconds 5".to_owned(),
            ],
            icon: "B".to_owned(),
        };
        #[cfg(unix)]
        let bell_preset = TerminalPreset {
            name: "Bell".to_owned(),
            cmd: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                "for i in 1 2 3 4 5 6; do printf '\\007'; sleep 0.2; done; sleep 5".to_owned(),
            ],
            icon: "B".to_owned(),
        };
        config.terminal.presets.push(bell_preset);
        let (mut app, mut rx, mut review_rx, _review_tx) =
            new_app_with_review(temp.path(), config, (140, 24));
        app.open_file(&path);

        // 1. Tall hunk in Diff View scrolls via keyboard and mouse wheel.
        let updated: String = (1..=60).map(|i| format!("new {i}\n")).collect();
        fs::write(&path, &updated).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        let initial = render_text(&mut app, 140, 24);
        assert!(initial.contains("old 1"));
        assert!(!initial.contains("new 60"));
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert!(app.diff_view.as_ref().unwrap().scroll > 0);
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        let scrolled = render_text(&mut app, 140, 24);
        assert!(
            scrolled.contains("new 60"),
            "End scrolls diff view to bottom: {scrolled}"
        );
        let layout = app.ui.last_layout.unwrap();
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: layout.editor_content.x + 2,
            row: layout.editor_content.y + 3,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.diff_view.as_ref().unwrap().scroll < 100);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        // 2. Inline mode wheel scrolling reaches the bottom line past virtual deletions.
        let short_path = temp.path().join("short.txt");
        let base_short: String = (1..=18).map(|i| format!("del {i}\n")).collect();
        fs::write(&short_path, &base_short).unwrap();
        app.open_file(&short_path);
        fs::write(&short_path, "kept 1\nkept 2\nkept 3\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![short_path.clone()]));
        let _ = render_text(&mut app, 140, 14);
        let layout = app.ui.last_layout.unwrap();
        for _ in 0..10 {
            app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: layout.editor_content.x + 2,
                row: layout.editor_content.y + 2,
                modifiers: KeyModifiers::NONE,
            }));
        }
        let inline_bottom = render_text(&mut app, 140, 14);
        assert!(
            inline_bottom.contains("kept 3"),
            "inline scroll reaches bottom line: {inline_bottom}"
        );

        // 3. Watcher event refreshes Explorer tree when a new file appears on disk.
        let created = temp.path().join("ai_created.rs");
        fs::write(&created, "pub fn hi() {}\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![created.clone()]));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            while let Ok(event) = review_rx.try_recv() {
                app.handle_review_event(event);
            }
            if app
                .tree
                .entries()
                .iter()
                .any(|entry| entry.name == "ai_created.rs")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.tree
                .entries()
                .iter()
                .any(|entry| entry.name == "ai_created.rs"),
            "Explorer tree should include newly created file"
        );

        // 4. Clicking an untitled buffer moves its cursor normally.
        let untitled = Document::untitled();
        app.tabs.push(Tab::new(untitled));
        app.active_tab = Some(app.tabs.len() - 1);
        app.tabs
            .last_mut()
            .unwrap()
            .document
            .buffer_mut()
            .insert_text("hello world\nsecond line");
        let _ = render_text(&mut app, 140, 24);
        let layout = app.ui.last_layout.unwrap();
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: layout.editor_content.x + 8,
            row: layout.editor_content.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.active_tab().unwrap().document.cursor().line, 1);

        // 5. A real BEL produces Attention while unfocused; once focused the
        // terminal clears Attention and later bells do not stick it again.
        app.spawn_preset(app.config.terminal.presets.len() - 1, false);
        let term_id = app.active_terminal.unwrap();
        assert_eq!(app.focus, Focus::Editor);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_attention = false;
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut rx);
            app.poll_terminal_activity();
            if app.terminal_states.get(&term_id) == Some(&ActivityState::Attention) {
                saw_attention = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            saw_attention,
            "unfocused terminal should enter Attention after a real BEL"
        );

        app.set_focus(Focus::AiDock);
        assert_eq!(app.focus, Focus::AiDock);
        app.poll_terminal_activity();
        assert_ne!(
            app.terminal_states.get(&term_id),
            Some(&ActivityState::Attention)
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut rx);
            app.poll_terminal_activity();
            std::thread::sleep(Duration::from_millis(15));
        }
        drain_terminal_events(&mut app, &mut rx);
        app.poll_terminal_activity();
        assert_ne!(
            app.terminal_states.get(&term_id),
            Some(&ActivityState::Attention),
            "focused terminal must not stick in Attention on Bell"
        );
    }

    #[test]
    fn find_bar_navigates_toggles_and_replace_all_is_one_undo_step() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("find.txt");
        fs::write(
            &path,
            "foo bar
baz foo
FOO end
",
        )
        .unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        app.open_file(&path);

        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert!(app.find.is_some());
        assert!(!app.find.as_ref().unwrap().replace_mode);
        assert_eq!(app.find.as_ref().unwrap().query, "");

        for ch in "foo".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 3);
        assert_eq!(app.find.as_ref().unwrap().current, Some(0));
        assert_eq!(
            app.active_tab()
                .unwrap()
                .document
                .buffer()
                .selected_text()
                .as_deref(),
            Some("foo")
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Find"), "find bar label: {rendered}");
        assert!(
            rendered.contains("1/3"),
            "match count in find bar: {rendered}"
        );
        assert!(rendered.contains("[Prev]"));
        assert!(rendered.contains("[Next]"));

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.find.as_ref().unwrap().current, Some(1));
        assert_eq!(app.active_tab().unwrap().document.cursor().line, 1);
        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.find.as_ref().unwrap().current, Some(2));
        assert_eq!(app.active_tab().unwrap().document.cursor().line, 2);
        press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(app.find.as_ref().unwrap().current, Some(1));

        press(&mut app, KeyCode::Char('c'), KeyModifiers::ALT);
        assert!(app.find.as_ref().unwrap().case_sensitive);
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 2);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("1/2"));
        press(&mut app, KeyCode::Char('c'), KeyModifiers::ALT);
        assert!(!app.find.as_ref().unwrap().case_sensitive);
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 3);

        press(&mut app, KeyCode::Char('x'), KeyModifiers::ALT);
        assert!(app.find.as_ref().unwrap().regex);
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 3);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::ALT);
        assert!(!app.find.as_ref().unwrap().regex);

        // Esc closes the bar and returns to the editor with the selection intact.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.find.is_none());
        assert!(app.focus == Focus::Editor);

        // Replace All (Ctrl+H, Tab to replace field, Ctrl+Enter) is one undo step.
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .clear_selection();
        press(&mut app, KeyCode::Char('h'), KeyModifiers::CONTROL);
        assert!(app.find.as_ref().unwrap().replace_mode);
        for ch in "foo".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.find.as_ref().unwrap().field, FindField::Replace);
        for ch in "ZZ".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Repl"), "replace row: {rendered}");
        assert!(rendered.contains("[Replace All]"));
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            "ZZ bar
baz ZZ
ZZ end
"
        );
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 0);

        // Close find and undo: the whole Replace All reverts atomically.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            "foo bar
baz foo
FOO end
"
        );
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            "ZZ bar
baz ZZ
ZZ end
"
        );

        // Single replace via mouse button works as well.
        press(&mut app, KeyCode::Char('h'), KeyModifiers::CONTROL);
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .clear_selection();
        for ch in "ZZ".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        for ch in "Q".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::FindReplace);
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            "Q bar
baz ZZ
ZZ end
"
        );
    }

    #[test]
    fn command_palette_filters_executes_and_works_from_terminal_focus() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        let titles: Vec<&str> = app.commands.iter().map(|spec| spec.title).collect();
        for required in [
            "File: Save",
            "File: Close Tab",
            "File: Quick Open",
            "Tab: Next Tab",
            "Edit: Find in File",
            "Edit: Replace in File",
            "Search: Find in Files",
            "View: Toggle Sidebar",
            "View: Toggle Bottom Panel",
            "View: Toggle Maximize AI Dock",
            "View: Split Editor Right",
            "View: Split Editor Down",
            "View: Close Editor Split",
            "View: Toggle Line Numbers",
            "Theme: Select Theme...",
            "Terminal: New AI CLI Tab...",
            "AI: Send Context to Active CLI",
            "Review: Toggle Review Mode",
            "Review: Open Diff View",
            "Review: Reset Baseline to HEAD",
            "Tokyo Night",
            "Nord",
        ] {
            assert!(
                titles.contains(&required),
                "command palette missing {required:?}"
            );
        }
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app.palette.is_some());
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Command Palette"));
        assert!(rendered.contains("File: Save"));
        assert!(rendered.contains("Ctrl+S"));
        for ch in "toggle side".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Toggle Sidebar"), "{rendered}");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.palette.is_none());
        assert!(app.ui.layout_state.sidebar_collapsed);

        // Ctrl+Shift+P opens the same palette and can toggle line numbers.
        press(
            &mut app,
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.palette.is_some());
        for ch in "line numbers".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            app.config.editor.line_numbers,
            kurode_config::LineNumberMode::Relative
        );

        // Direct theme commands apply a built-in theme.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        for ch in "nord".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Nord"), "{rendered}");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.ui.theme.name, "nord");

        // Esc cancels without running anything.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        for ch in "evil".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.palette.is_none());

        // F1 is intercepted even while the AI terminal owns focus.
        press(&mut app, KeyCode::Char('3'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::AiDock);
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app.palette.is_some());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.palette.is_none());
        assert_eq!(app.focus, Focus::AiDock);
    }

    #[test]
    fn quick_open_scans_async_respects_gitignore_and_jumps_to_line() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::create_dir_all(root.join("node_modules").join("pkg")).unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() {
    let x = 1;
}
",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn lib() {}
",
        )
        .unwrap();
        fs::write(
            root.join("docs/guide.md"),
            "# guide
",
        )
        .unwrap();
        fs::write(
            root.join(".gitignore"),
            "ignored.txt
",
        )
        .unwrap();
        fs::write(
            root.join("ignored.txt"),
            "hidden
",
        )
        .unwrap();
        fs::write(
            root.join("target/out.rs"),
            "fn out() {}
",
        )
        .unwrap();
        fs::write(
            root.join("node_modules/pkg/index.js"),
            "module.exports = 1;
",
        )
        .unwrap();

        let (mut app, _term_rx, mut search_rx, _syntax_rx) =
            new_app_m3(root, Config::default(), (140, 40));
        app.open_file("src/main.rs");
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert!(app.palette.is_some());
        assert_eq!(app.palette.as_ref().unwrap().mode, PaletteMode::Files);
        assert!(
            app.palette
                .as_ref()
                .unwrap()
                .status
                .as_deref()
                .unwrap_or_default()
                .contains("Scanning")
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut index_ready = false;
        while Instant::now() < deadline {
            if let Ok(event) = search_rx.try_recv() {
                let ready = matches!(&event, SearchEvent::FileIndexReady { .. });
                app.handle_search_event(event);
                if ready {
                    index_ready = true;
                    break;
                }
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        assert!(index_ready, "background file index scan should complete");
        assert!(app.file_index.is_some());
        assert!(app.palette.as_ref().unwrap().status.is_none());
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Quick Open"), "{rendered}");
        let labels: Vec<&str> = app
            .palette
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert!(labels.contains(&"src/main.rs"), "{labels:?}");
        assert!(labels.contains(&"src/lib.rs"), "{labels:?}");
        assert!(
            !labels.iter().any(|label| label.contains("ignored.txt")
                || label.contains("target/")
                || label.contains("node_modules")),
            "{labels:?}"
        );

        // Typing a :line suffix restricts matches and jumps there on Enter.
        for ch in "main.rs:2".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("src/main.rs"), "{rendered}");
        assert!(rendered.contains("L2"), "line hint: {rendered}");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.palette.is_none());
        assert_eq!(app.focus, Focus::Editor);
        let tab = app.active_tab().unwrap();
        assert!(tab.document.path().unwrap().ends_with("main.rs"));
        assert_eq!(tab.document.cursor(), Position::new(1, 0));

        // Ignored files never enter the index.
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        for ch in "ignored".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert!(app.palette.as_ref().unwrap().items.is_empty());
        assert!(
            app.palette
                .as_ref()
                .unwrap()
                .status
                .as_deref()
                .unwrap_or_default()
                .contains("No matching")
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.palette.is_none());

        // Mouse click on a palette row opens the file.
        press(&mut app, KeyCode::Char('P'), KeyModifiers::ALT);
        for ch in "lib".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::PaletteItem { index: 0 });
        assert!(app.palette.is_none());
        assert_eq!(app.active_tab().unwrap().document.file_name(), "lib.rs");
    }

    #[test]
    fn global_search_streams_toggles_and_opens_exact_match() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(
            root.join("docs/note.txt"),
            "Needle here
",
        )
        .unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() {
    println!(\"needle token\");
}
",
        )
        .unwrap();
        fs::write(
            root.join(".gitignore"),
            "ignored.txt
",
        )
        .unwrap();
        fs::write(
            root.join("ignored.txt"),
            "needle
",
        )
        .unwrap();
        fs::write(
            root.join("target/out.txt"),
            "needle
",
        )
        .unwrap();

        let (mut app, _term_rx, mut search_rx, _syntax_rx) =
            new_app_m3(root, Config::default(), (140, 40));
        press(
            &mut app,
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.global_search.is_some());
        assert_eq!(
            app.global_search.as_ref().unwrap().status,
            "Type to search..."
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Global Search"));

        for ch in "needle".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        pump_search_until_finished(&mut app, &mut search_rx);
        let state = app.global_search.as_ref().unwrap();
        assert_eq!(state.results.len(), 2);
        assert_eq!(state.results[0].relative_path, "docs/note.txt");
        assert_eq!(state.results[1].relative_path, "src/main.rs");
        assert!(
            state.status.contains("2 matches in 2 files"),
            "{}",
            state.status
        );

        // Results from a superseded request id are ignored.
        let stale_id = state.request_id + 777;
        app.handle_search_event(SearchEvent::SearchFileResult {
            id: stale_id,
            result: kurode_search::FileSearchResult {
                relative_path: "stale.rs".to_owned(),
                path: root.join("stale.rs"),
                matches: vec![kurode_search::SearchMatch {
                    line: 0,
                    column: 0,
                    length: 1,
                    line_text: "x".to_owned(),
                }],
            },
        });
        assert_eq!(app.global_search.as_ref().unwrap().results.len(), 2);

        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("docs/note.txt"), "{rendered}");
        assert!(rendered.contains("src/main.rs"), "{rendered}");
        assert!(rendered.contains("Needle here"), "{rendered}");
        assert!(rendered.contains("needle token"), "{rendered}");

        // Clicking [Aa] restarts with case sensitivity.
        click_hit(&mut app, HitTarget::SearchToggleCase);
        assert!(app.global_search.as_ref().unwrap().case_sensitive);
        pump_search_until_finished(&mut app, &mut search_rx);
        let state = app.global_search.as_ref().unwrap();
        assert_eq!(state.results.len(), 1);
        assert_eq!(state.results[0].relative_path, "src/main.rs");
        assert!(
            state.status.contains("1 match in 1 file"),
            "{}",
            state.status
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("1 match in 1 file"));

        // Alt+X toggles regex mode and re-runs the search.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::ALT);
        assert!(app.global_search.as_ref().unwrap().regex);
        pump_search_until_finished(&mut app, &mut search_rx);
        assert_eq!(app.global_search.as_ref().unwrap().results.len(), 1);

        // Enter opens the exact file/line/column and selects the hit.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.global_search.is_none());
        assert_eq!(app.focus, Focus::Editor);
        let tab = app.active_tab().unwrap();
        assert!(tab.document.path().unwrap().ends_with("main.rs"));
        let selection = tab.document.buffer().selection().unwrap();
        assert_eq!(selection.start, Position::new(1, 14));
        assert_eq!(
            tab.document.buffer().selected_text().as_deref(),
            Some("needle")
        );

        // Reopen, search case-insensitively, and click a result row to jump.
        press(
            &mut app,
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        for ch in "needle".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        pump_search_until_finished(&mut app, &mut search_rx);
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::SearchResult { index: 0 });
        assert!(app.global_search.is_none());
        let tab = app.active_tab().unwrap();
        assert_eq!(tab.document.file_name(), "note.txt");
        assert_eq!(
            tab.document.buffer().selected_text().as_deref(),
            Some("Needle")
        );
        assert_eq!(
            tab.document.buffer().selection().unwrap().start,
            Position::new(0, 0)
        );
    }

    #[test]
    fn split_editor_groups_sync_edit_focus_and_merge_on_close() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("a.rs"),
            "line one
line two
",
        )
        .unwrap();
        fs::write(
            root.join("b.txt"),
            "beta
",
        )
        .unwrap();
        let (mut app, _rx) = new_app(root, Config::default(), (160, 48));
        app.open_file(root.join("a.rs"));

        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert_eq!(
            app.ui.layout_state.editor_split_axis,
            Some(SplitAxis::Vertical)
        );
        assert_eq!(app.secondary_tabs.len(), 1);
        assert_eq!(app.active_group_index(), 1);
        assert_eq!(app.group_active_tab(1), Some(0));
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .path()
                .unwrap()
                .ends_with("a.rs")
        );

        let rendered = render_text(&mut app, 160, 48);
        assert!(rendered.contains("Pane 2/2"), "{rendered}");
        let layout = app.ui.last_layout.unwrap();
        assert!(layout.secondary_editor.is_some());
        assert!(layout.editor_split_separator.is_some());
        assert!(layout.secondary_editor.unwrap().x > layout.editor.x);
        assert_eq!(
            app.ui.hits.hit(
                layout.secondary_editor_content.x + 2,
                layout.secondary_editor_content.y + 1
            ),
            Some(&HitTarget::SecondaryEditorContent)
        );
        assert_eq!(
            app.ui.hits.hit(
                layout.secondary_editor_tabs.x + 1,
                layout.secondary_editor_tabs.y
            ),
            Some(&HitTarget::SecondaryEditorTab { index: 0 })
        );
        assert_eq!(
            app.ui
                .hits
                .hit(layout.editor_content.x + 2, layout.editor_content.y + 1),
            Some(&HitTarget::EditorContent)
        );

        // Clicking the primary pane focuses editor group 0.
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: layout.editor_content.x + 2,
            row: layout.editor_content.y,
            modifiers: KeyModifiers::NONE,
        }));
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: layout.editor_content.x + 2,
            row: layout.editor_content.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.active_group_index(), 0);
        assert_eq!(app.focus, Focus::Editor);

        // Editing one group mirrors content and dirty state into the peer tab.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::SHIFT);
        let primary_text = app.tabs[0].document.text();
        let secondary_text = app.secondary_tabs[0].document.text();
        assert!(primary_text.starts_with("xline one"), "{primary_text:?}");
        assert_eq!(primary_text, secondary_text);
        assert!(app.tabs[0].document.is_dirty());
        assert!(app.secondary_tabs[0].document.is_dirty());

        // Saving one side writes disk and clears dirty state in both tabs.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(
            fs::read_to_string(root.join("a.rs"))
                .unwrap()
                .starts_with("xline one")
        );
        assert!(!app.tabs[0].document.is_dirty());
        assert!(!app.secondary_tabs[0].document.is_dirty());

        // Alt+Right / Alt+Left move spatially between groups and the AI dock.
        press(&mut app, KeyCode::Right, KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Editor);
        assert_eq!(app.active_group_index(), 1);
        press(&mut app, KeyCode::Left, KeyModifiers::ALT);
        assert_eq!(app.active_group_index(), 0);
        press(&mut app, KeyCode::Right, KeyModifiers::ALT);
        assert_eq!(app.active_group_index(), 1);
        press(&mut app, KeyCode::Right, KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::AiDock);
        press(&mut app, KeyCode::Left, KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Editor);
        assert_eq!(app.active_group_index(), 1);

        // Opening a second file lands in the active (secondary) group.
        app.open_file(root.join("b.txt"));
        assert_eq!(app.secondary_tabs.len(), 2);
        assert_eq!(app.secondary_active_tab, Some(1));
        assert_eq!(app.active_tab().unwrap().document.file_name(), "b.txt");
        assert_eq!(app.tabs.len(), 1);

        // Closing the last secondary tab merges back to a single pane.
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.secondary_tabs.len(), 1);
        assert_eq!(
            app.ui.layout_state.editor_split_axis,
            Some(SplitAxis::Vertical)
        );
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert!(app.secondary_tabs.is_empty());
        assert_eq!(app.ui.layout_state.editor_split_axis, None);
        assert_eq!(app.active_group_index(), 0);
        assert_eq!(app.focus, Focus::Editor);
        assert_eq!(app.tabs.len(), 1);
        let rendered = render_text(&mut app, 160, 48);
        assert!(!rendered.contains("Pane 2/2"), "{rendered}");

        // Ctrl+\ always opens/splits to the right (matching "Split Editor Right");
        // horizontal split is available through its explicit command.
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert_eq!(
            app.ui.layout_state.editor_split_axis,
            Some(SplitAxis::Vertical)
        );
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert_eq!(
            app.ui.layout_state.editor_split_axis,
            Some(SplitAxis::Vertical)
        );
        app.handle_action(Action::SplitEditorHorizontal);
        assert_eq!(
            app.ui.layout_state.editor_split_axis,
            Some(SplitAxis::Horizontal)
        );
        let _ = render_text(&mut app, 160, 48);
        let layout = app.ui.last_layout.unwrap();
        let secondary = layout.secondary_editor.unwrap();
        assert!(secondary.y > layout.editor.y);
        let separator = layout.editor_split_separator.unwrap();
        assert_eq!(separator.height, 1);
        let before_percent = app.ui.layout_state.editor_split_percent;
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            separator.x + 5,
            separator.y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            separator.x + 5,
            separator.y + 6,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            separator.x + 5,
            separator.y + 6,
            KeyModifiers::NONE,
        );
        assert!(app.ui.layout_state.editor_split_percent > before_percent);
        app.handle_action(Action::CloseEditorSplit);
        assert_eq!(app.ui.layout_state.editor_split_axis, None);
        assert!(app.secondary_tabs.is_empty());
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn mouse_double_click_word_triple_click_line_and_drag_auto_scroll() {
        let temp = tempfile::tempdir().unwrap();
        let mut content = String::from(
            "alpha beta gamma
第二行 wide 测试
",
        );
        for index in 0..60 {
            content.push_str(&format!(
                "line {index}
"
            ));
        }
        let path = temp.path().join("words.txt");
        fs::write(&path, &content).unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 30));
        app.open_file(&path);
        let _ = render_text(&mut app, 140, 30);
        let layout = app.ui.last_layout.unwrap();
        let content_rect = layout.editor_content;
        let digits = app.tabs[0].document.line_count().max(1).to_string().len() as u16;
        let gutter = digits + 3;
        let x = content_rect.x + gutter + 7;
        let y = content_rect.y;
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        assert_eq!(
            app.tabs[0].document.buffer().selected_text().as_deref(),
            Some("beta")
        );
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        assert_eq!(
            app.tabs[0].document.buffer().selected_text().as_deref(),
            Some("alpha beta gamma")
        );

        // Wide CJK text maps visual cells to the right word on double click.
        let wide_x = content_rect.x + gutter + 8;
        let wide_y = content_rect.y + 1;
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            wide_x,
            wide_y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            wide_x,
            wide_y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            wide_x,
            wide_y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            wide_x,
            wide_y,
            KeyModifiers::NONE,
        );
        assert_eq!(
            app.tabs[0].document.buffer().selected_text().as_deref(),
            Some("wide")
        );

        // Dragging past the bottom edge auto-scrolls and extends the selection.
        let drag_x = content_rect.x + gutter + 2;
        let drag_y = content_rect.y;
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            drag_x,
            drag_y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            drag_x,
            content_rect.bottom() + 5,
            KeyModifiers::NONE,
        );
        assert!(
            app.tabs[0].scroll_top > 0,
            "dragging below should scroll down"
        );
        let first_scroll = app.tabs[0].scroll_top;
        assert!(app.tabs[0].document.buffer().has_selection());
        assert!(app.tabs[0].document.cursor().line >= first_scroll);
        send_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            drag_x,
            content_rect.bottom() + 15,
            KeyModifiers::NONE,
        );
        assert!(app.tabs[0].scroll_top > first_scroll);
        let scrolled = app.tabs[0].scroll_top;
        send_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            drag_x,
            0,
            KeyModifiers::NONE,
        );
        assert!(
            app.tabs[0].scroll_top < scrolled,
            "dragging above should scroll up"
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            drag_x,
            0,
            KeyModifiers::NONE,
        );
    }

    #[test]
    fn syntax_tracks_incremental_edits_and_large_files_parse_in_background() {
        let temp = tempfile::tempdir().unwrap();
        let small = temp.path().join("small.rs");
        fs::write(
            &small,
            "// comment
fn main() {
    let x = 42;
}
",
        )
        .unwrap();
        let (mut app, _term_rx, _search_rx, mut syntax_rx) =
            new_app_m3(temp.path(), Config::default(), (140, 40));
        app.open_file(&small);
        let _ = render_text(&mut app, 140, 40);
        assert!(app.tabs[0].syntax.is_ready());
        assert_eq!(app.tabs[0].syntax.full_parses(), 1);
        assert_eq!(app.tabs[0].syntax.incremental_updates(), 0);

        press(&mut app, KeyCode::End, KeyModifiers::CONTROL);
        for ch in "// tail".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let _ = render_text(&mut app, 140, 40);
        assert!(app.tabs[0].syntax.is_ready());
        assert_eq!(app.tabs[0].syntax.full_parses(), 1);
        assert!(app.tabs[0].syntax.incremental_updates() >= 1);

        let big = temp.path().join("big.rs");
        let big_source = "fn main() {
    // filler
}
"
        .repeat(3000);
        assert!(big_source.len() > kurode_syntax::BACKGROUND_PARSE_THRESHOLD);
        fs::write(&big, &big_source).unwrap();
        app.open_file(&big);
        let _ = render_text(&mut app, 140, 40);
        let big_index = app.active_tab.unwrap();
        assert!(
            !app.tabs[big_index].syntax.is_ready(),
            "large initial parse must be deferred to a background thread"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                app.handle_syntax_event(event);
            }
            if app.tabs[big_index].syntax.is_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(app.tabs[big_index].syntax.is_ready());
        assert_eq!(app.tabs[big_index].syntax.full_parses(), 1);
        let _ = render_text(&mut app, 140, 40);
        assert_eq!(app.tabs[big_index].syntax.full_parses(), 1);
    }

    #[test]
    fn m35_paste_crlf_find_passthrough_replace_all_split_dirty_quick_open_and_double_click() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.rs");
        let lines: String = (1..=200)
            .map(|i| format!("let val_{i} = item_{i};\n"))
            .collect();
        fs::write(&path, &lines).unwrap();
        let (mut app, _term_rx, mut search_rx, _syntax_rx) =
            new_app_m3(temp.path(), Config::default(), (140, 40));
        app.open_file(&path);

        // 1. CRLF paste strips `\r` cleanly in Find Bar & Global Search.
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        app.handle_crossterm_event(CrosstermEvent::Paste("val_1\r\n".to_owned()));
        assert!(!app.find.as_ref().unwrap().query.contains('\r'));
        assert_eq!(app.find.as_ref().unwrap().query, "val_1 ");

        // Replace All with 200 regex capture matches, then Ctrl+Z and Ctrl+S while Find Bar is open!
        press(&mut app, KeyCode::Char('h'), KeyModifiers::CONTROL);
        {
            let find = app.find.as_mut().unwrap();
            find.query = r"item_(\d+)".to_owned();
            find.replacement = "elem_$1".to_owned();
            find.regex = true;
            find.field = FindField::Replace;
        }
        app.recompute_find(true);
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 200);
        app.find_replace_all();
        assert!(app.tabs[0].document.text().contains("elem_200"));
        assert!(app.tabs[0].document.is_dirty());

        // Ctrl+Z undoes Replace All even while Find Bar is open, and Ctrl+Y redoes, Ctrl+S saves.
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert!(app.tabs[0].document.text().contains("item_200"));
        assert!(!app.tabs[0].document.is_dirty());
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert!(app.tabs[0].document.text().contains("elem_200"));
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(!app.tabs[0].document.is_dirty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        // 2. Dirty buffer opened into secondary split group preserves edits, and CloseEditorSplit succeeds.
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 0), false);
        press(&mut app, KeyCode::Char('z'), KeyModifiers::NONE);
        assert!(app.tabs[0].document.is_dirty());
        app.open_editor_split(SplitAxis::Vertical);
        // Close secondary tab and reopen the same dirty file in group 1: must inherit dirty buffer.
        let b_path = temp.path().join("other.txt");
        fs::write(&b_path, "other\n").unwrap();
        app.open_file(&b_path);
        app.close_tab_in_group(1, 0);
        app.open_file(&path);
        assert!(app.secondary_tabs[1].document.is_dirty());
        assert_eq!(
            app.secondary_tabs[1].document.text(),
            app.tabs[0].document.text()
        );
        // Closing b_path first leaves only the peer-backed dirty file in group 1; CloseEditorSplit succeeds.
        app.close_tab_in_group(1, 0);
        app.handle_action(Action::CloseEditorSplit);
        assert!(app.ui.layout_state.editor_split_axis.is_none());
        assert!(app.secondary_tabs.is_empty());

        // 3. handle_review_event invalidates Quick Open index; confirming Quick Open un-maximizes AI dock.
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(ev) = search_rx.try_recv() {
                app.handle_search_event(ev);
            }
            if app.file_index.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.file_index.is_some());
        let new_file = temp.path().join("fresh_ai.rs");
        fs::write(&new_file, "fn fresh() {}\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![new_file.clone()]));
        assert!(app.file_index.is_none());
        app.ui.layout_state.dock_maximized = true;
        app.focus = Focus::AiDock;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(ev) = search_rx.try_recv() {
                app.handle_search_event(ev);
            }
            if app.file_index.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        app.handle_crossterm_event(CrosstermEvent::Paste("fresh_ai\r\n".to_owned()));
        assert_eq!(app.palette.as_ref().unwrap().query, "fresh_ai ");
        {
            let palette = app.palette.as_mut().unwrap();
            palette.query = "fresh_ai".to_owned();
        }
        app.refresh_palette_items();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.focus, Focus::Editor);
        assert!(!app.ui.layout_state.dock_maximized);
        assert_eq!(
            app.active_tab().unwrap().document.file_name(),
            "fresh_ai.rs"
        );

        // 4. Double-click selection is not clobbered by immediate drag micro-jitter.
        let _ = render_text(&mut app, 140, 40);
        let layout = app.ui.last_layout.unwrap();
        let x = layout.editor_content.x + 8;
        let y = layout.editor_content.y;
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        let selected_word = app.active_tab().unwrap().document.buffer().selected_text();
        assert_eq!(selected_word.as_deref(), Some("fresh"));
        send_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            x + 1,
            y,
            KeyModifiers::NONE,
        );
        assert_eq!(
            app.active_tab()
                .unwrap()
                .document
                .buffer()
                .selected_text()
                .as_deref(),
            Some("fresh")
        );
    }

    // ------------------------------------------------------------------
    // Milestone 4: LSP and plugin integration
    // ------------------------------------------------------------------

    fn mock_rust_languages() -> LanguagesConfig {
        LanguagesConfig::parse(
            r#"
            [languages.rust]
            lsp = { cmd = "mock-lsp", args = [] }
            "#,
        )
        .unwrap()
    }

    fn m4_workspace() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() {\nlet s = \"😀\"; foo();\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/other.rs"),
            "// header\n\npub fn target() {}\n",
        )
        .unwrap();
        temp
    }

    fn install_test_mock_lsp(app: &mut App, root: &Path) -> Arc<Mutex<Vec<Value>>> {
        use kurode_lsp::mock::{notification, response};

        let main_uri = kurode_lsp::path_to_file_uri(&root.join("src/main.rs"));
        let other_uri = kurode_lsp::path_to_file_uri(&root.join("src/other.rs"));
        let diagnostics = json!({
            "uri": main_uri,
            "diagnostics": [
                {
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}},
                    "severity": 1,
                    "source": "rustc",
                    "message": "cannot find value `x`"
                },
                {
                    "range": {"start": {"line": 1, "character": 14}, "end": {"line": 1, "character": 17}},
                    "severity": 2,
                    "source": "rustc",
                    "message": "unused variable"
                }
            ]
        });
        let definition = json!({
            "uri": other_uri,
            "range": {"start": {"line": 2, "character": 7}, "end": {"line": 2, "character": 13}}
        });
        let hover = json!({
            "contents": {
                "kind": "markdown",
                "value": "```rust\nfn foo() -> i32\n```\n\nHover docs for foo"
            },
            "range": {"start": {"line": 1, "character": 14}, "end": {"line": 1, "character": 17}}
        });
        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        app.register_mock_lsp(
            "mock-lsp",
            Arc::new(move |conn: kurode_lsp::MockServerConn| {
                let mut opened = false;
                while let Some(message) = conn.recv() {
                    if let Ok(mut guard) = handler_log.lock() {
                        guard.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({
                                        "capabilities": {
                                            "textDocumentSync": 1,
                                            "definitionProvider": true,
                                            "hoverProvider": true
                                        }
                                    }),
                                ));
                            }
                        }
                        "initialized" => {}
                        "textDocument/didOpen" => {
                            if !opened {
                                opened = true;
                                conn.send(notification(
                                    "textDocument/publishDiagnostics",
                                    diagnostics.clone(),
                                ));
                            }
                        }
                        "textDocument/definition" => {
                            if let Some(id) = id {
                                conn.send(response(id, definition.clone()));
                            }
                        }
                        "textDocument/hover" => {
                            if let Some(id) = id {
                                conn.send(response(id, hover.clone()));
                            }
                        }
                        "shutdown" => {
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        log
    }

    fn wait_for_log(log: &Arc<Mutex<Vec<Value>>>, mut predicate: impl FnMut(&[Value]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let matched = {
                let entries = log.lock().unwrap();
                predicate(&entries)
            };
            if matched {
                return;
            }
            assert!(Instant::now() < deadline, "LSP log condition timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn log_methods(log: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .filter_map(|entry| entry.get("method").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn lsp_mock_diagnostics_problems_hover_definition_and_navigation_history() {
        let temp = m4_workspace();
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_test_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.problem_items.len() >= 2);

        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("LSP: mock-lsp"), "{rendered}");
        assert!(rendered.contains("✖ 1"), "{rendered}");
        assert!(rendered.contains("⚠ 1"), "{rendered}");
        assert!(rendered.contains("cannot find value `x`"), "{rendered}");
        assert!(rendered.contains("unused variable"), "{rendered}");

        // Problems panel: Alt+E opens and focuses it; Down+Enter jumps to the
        // exact character column converted from UTF-16 past an emoji.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::ALT);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert!(app.problems_focused);
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("Problems"), "{rendered}");
        assert!(rendered.contains("src/main.rs:1"), "{rendered}");
        assert!(rendered.contains("src/main.rs:2"), "{rendered}");
        assert!(app.ui.last_cursor.is_none(), "problems focus hides cursor");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.problems_selected, 1);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .path()
                .unwrap()
                .ends_with("main.rs")
        );
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(1, 13)
        );
        assert!(!app.problems_focused);

        // Clicking a Problems row jumps directly to that diagnostic.
        let _ = render_text(&mut app, 150, 42);
        click_hit(&mut app, HitTarget::ProblemItem { index: 0 });
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(0, 0)
        );
        press(&mut app, KeyCode::Char('e'), KeyModifiers::ALT);
        assert!(!app.ui.layout_state.bottom_panel_open);

        // Hover via Ctrl+K Ctrl+I sends UTF-16 columns (emoji adds one unit).
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 13), false);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('i'), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.hover.is_some());
        assert!(
            app.hover
                .as_ref()
                .unwrap()
                .text
                .contains("Hover docs for foo")
        );
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("Hover docs for foo"), "{rendered}");
        assert!(rendered.contains("fn foo() -> i32"), "{rendered}");
        assert!(
            app.ui.last_cursor.is_none(),
            "hover hides the editor cursor"
        );
        {
            let entries = log.lock().unwrap();
            let request = entries
                .iter()
                .find(|entry| {
                    entry.get("method").and_then(Value::as_str) == Some("textDocument/hover")
                })
                .unwrap();
            assert_eq!(request["params"]["position"]["line"], 1);
            assert_eq!(request["params"]["position"]["character"], 14);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.hover.is_none());

        // Moving the cursor also dismisses a visible hover popup.
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('i'), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.hover.is_some());
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert!(app.hover.is_none());

        // F12 jumps cross-file, Alt+- goes back, Alt+= goes forward.
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 13), false);
        press(&mut app, KeyCode::F(12), KeyModifiers::NONE);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.active_tab()
                .and_then(|tab| tab.document.path())
                .is_some_and(|path| path.ends_with("other.rs"))
        });
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(2, 7)
        );
        {
            let entries = log.lock().unwrap();
            let request = entries
                .iter()
                .find(|entry| {
                    entry.get("method").and_then(Value::as_str) == Some("textDocument/definition")
                })
                .unwrap();
            assert_eq!(request["params"]["position"]["character"], 14);
        }
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .path()
                .unwrap()
                .ends_with("main.rs")
        );
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(1, 13)
        );
        press(&mut app, KeyCode::Char('='), KeyModifiers::ALT);
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .path()
                .unwrap()
                .ends_with("other.rs")
        );
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(2, 7)
        );

        // Ctrl+Click in the editor triggers definition at the clicked position.
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        let _ = render_text(&mut app, 150, 42);
        let layout = app.ui.last_layout.unwrap();
        let content = layout.editor_content;
        // Line 1, cell column 14 (after the emoji) inside the code area.
        let click_x = content.x + 4 + 14;
        let click_y = content.y + 1;
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            click_x,
            click_y,
            KeyModifiers::CONTROL,
        );
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.active_tab()
                .and_then(|tab| tab.document.path())
                .is_some_and(|path| path.ends_with("other.rs"))
        });
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(2, 7)
        );

        app.shutdown_services();
        wait_for_log(&log, |entries| {
            entries
                .iter()
                .any(|entry| entry.get("method").and_then(Value::as_str) == Some("exit"))
        });
        let methods = log_methods(&log);
        assert!(methods.contains(&"shutdown".to_owned()));
        assert!(methods.contains(&"exit".to_owned()));
    }

    #[test]
    fn lsp_mock_syncs_did_change_save_close_split_and_shutdown() {
        let temp = m4_workspace();
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_test_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });

        // Typing produces didChange version 2 with full text (coalesced via debounce).
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        app.flush_all_lsp_changes();
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                    && entry["params"]["textDocument"]["version"] == 2
                    && entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("xfn main"))
            })
        });

        // Splitting the editor reuses the server and syncs edits from the
        // secondary group back into the same document stream.
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.editor_split_axis.is_some());
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        app.flush_all_lsp_changes();
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                    && entry["params"]["textDocument"]["version"] == 3
                    && entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("xyfn main"))
            })
        });
        let did_opens = log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didOpen")
            })
            .count();
        assert_eq!(did_opens, 1, "same file in split reuses one didOpen");

        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didSave")
            })
        });

        // Closing all tabs sends didClose once.
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.editor_split_axis.is_none());
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert!(app.active_tab().is_none());
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didClose")
            })
        });

        app.shutdown_services();
        wait_for_log(&log, |entries| {
            entries
                .iter()
                .any(|entry| entry.get("method").and_then(Value::as_str) == Some("exit"))
        });
    }

    #[test]
    fn missing_lsp_binary_only_marks_status_offline_without_toast() {
        let temp = m4_workspace();
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let languages = LanguagesConfig::parse(
            r#"
            [languages.rust]
            lsp = { cmd = "kurode-definitely-missing-lsp-binary-xyz", args = [] }
            "#,
        )
        .unwrap();
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            languages,
            &config_dir,
            (140, 40),
        );
        app.open_file(root.join("src/main.rs"));
        while let Ok(event) = lsp_rx.try_recv() {
            app.handle_lsp_event(event);
        }
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("LSP: offline"), "{rendered}");
        assert!(
            app.toast.as_ref().is_none_or(|toast| {
                !toast.message.contains("LSP")
                    && !toast.message.contains("missing")
                    && !toast.message.contains("binary")
            }),
            "missing LSP binary must not raise a popup/toast: {:?}",
            app.toast
        );
    }

    #[test]
    fn example_plugin_sends_diagnostics_to_ai_cli_end_to_end() {
        let temp = m4_workspace();
        let root = temp.path().to_path_buf();
        fs::create_dir_all(root.join(".kurode/plugins")).unwrap();
        fs::write(
            root.join(".kurode/plugins/send_diagnostics_to_ai.lua"),
            include_str!("../../../examples/plugins/send_diagnostics_to_ai.lua"),
        )
        .unwrap();
        let config_dir = default_test_config_dir(&root);
        let (mut app, mut term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 44),
        );
        let log = install_test_mock_lsp(&mut app, &root);

        // Untrusted workspace plugins are not loaded and the user is told why.
        assert!(!app.plugins.workspace_trusted());
        assert!(app.plugins.commands().is_empty());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Trust Workspace Plugins")),
            "startup must surface the workspace trust prompt: {:?}",
            app.toast
        );

        // Trust via command palette.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app.palette.is_some());
        for ch in "trust workspace".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert!(
            app.palette
                .as_ref()
                .unwrap()
                .items
                .iter()
                .any(|item| item.label.contains("Plugins: Trust Workspace Plugins")),
            "{:?}",
            app.palette.as_ref().unwrap().items
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.plugins.workspace_trusted());
        assert!(
            app.plugins
                .commands()
                .iter()
                .any(|command| command.id == "ai.fix_current_diagnostics")
        );

        // Start the shell terminal (active PTY target for the plugin).
        app.start_default_terminal();
        let shell_id = app.active_terminal.expect("shell spawned");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut ready = false;
        while Instant::now() < deadline {
            drain_terminal_events(&mut app, &mut term_rx);
            let snapshot = app.terminals.snapshot(shell_id).unwrap();
            if (0..snapshot.rows as usize).any(|row| !snapshot.row_text(row).trim().is_empty()) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(ready, "shell produced initial output");

        app.open_file(root.join("src/main.rs"));
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&root.join("src/main.rs"))
                .is_some_and(|status| status.state == LspServerState::Ready)
        });
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.problem_items.len() >= 2);

        // Execute the example plugin command through the command palette.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        for ch in "diagnostics".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let palette = app.palette.as_ref().unwrap();
        assert!(
            palette
                .items
                .iter()
                .any(|item| item.label.contains("Send current file diagnostics")),
            "{:?}",
            palette.items
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            app.toast.as_ref().is_some_and(
                |toast| toast.message.contains("2 条诊断") && toast.message.contains("Shell")
            ),
            "plugin notification toast: {:?}",
            app.toast
        );

        let snapshot = wait_for_snapshot(&mut app, &mut term_rx, |snapshot| {
            let rows: Vec<String> = (0..snapshot.rows as usize)
                .map(|row| snapshot.row_text(row))
                .collect();
            rows.iter().any(|row| row.contains("src/main.rs"))
                && rows.iter().any(|row| {
                    row.contains("cannot find value")
                        || row.contains("unused variable")
                        || row.contains("[error]")
                })
        });
        let snapshot_text: String = (0..snapshot.rows as usize)
            .map(|row| snapshot.row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(snapshot_text.contains("src/main.rs"), "{snapshot_text}");
        assert!(
            snapshot_text.contains("cannot find value")
                || snapshot_text.contains("unused variable"),
            "{snapshot_text}"
        );

        app.shutdown_services();
        wait_for_log(&log, |entries| {
            entries
                .iter()
                .any(|entry| entry.get("method").and_then(Value::as_str) == Some("exit"))
        });
    }

    #[test]
    fn plugin_reload_all_and_on_save_hook_work_from_app() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".kurode/plugins")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        let plugin_path = root.join(".kurode/plugins/demo.lua");
        fs::write(
            &plugin_path,
            r#"
            ide.register_command({ id = "demo.one", title = "Demo: One", keybinding = "Alt+Shift+J" }, function()
                ide.ui.notify("one", "info")
            end)
            ide.on("on_open", function(ev)
                ide.ui.notify("opened:" .. tostring(ev.path), "info")
            end)
            ide.on("on_save", function()
                ide.ui.notify("saved-hook", "info")
            end)
            "#,
        )
        .unwrap();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, _lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            no_lsp_languages(),
            &config_dir,
            (140, 40),
        );
        assert!(app.plugins.commands().is_empty());

        // Trust loads the workspace plugin and registers its command.
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        for ch in "trust workspace".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let commands = app.plugins.commands();
        assert!(commands.iter().any(|command| command.id == "demo.one"));
        assert!(!commands.iter().any(|command| command.id == "demo.two"));

        // on_open hook and plugin keybinding fire through the app.
        app.open_file(root.join("src/main.rs"));
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("opened:src/main.rs")
        );
        press(
            &mut app,
            KeyCode::Char('j'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("one")
        );

        // on_save hook delivers its notification effect after a save.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("saved-hook")
        );

        // Hot reload picks up modified plugin source and clears old commands.
        fs::write(
            &plugin_path,
            r#"
            ide.register_command({ id = "demo.two", title = "Demo: Two" }, function()
                ide.ui.notify("two", "info")
            end)
            "#,
        )
        .unwrap();
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        for ch in "reload all".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert!(
            app.palette
                .as_ref()
                .unwrap()
                .items
                .iter()
                .any(|item| item.label.contains("Plugins: Reload All")),
            "{:?}",
            app.palette.as_ref().unwrap().items
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let commands = app.plugins.commands();
        assert!(commands.iter().any(|command| command.id == "demo.two"));
        assert!(!commands.iter().any(|command| command.id == "demo.one"));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Plugins reloaded")),
            "{:?}",
            app.toast
        );
    }

    #[test]
    fn m45_debounce_review_reject_split_close_diagnostics_context_restart_and_problems_ux() {
        let temp = m4_workspace();
        let root = temp.path().to_path_buf();
        let main_path = root.join("src/main.rs");
        let other_path = root.join("src/other.rs");
        fs::create_dir_all(root.join(".kurode/plugins")).unwrap();
        fs::write(
            root.join(".kurode/plugins/diag_ctx.lua"),
            r#"
            ide.on("on_diagnostics", function(ev)
                local diags = ide.buffer.diagnostics()
                local msg = diags[1] and diags[1].message or ""
                ide.ui.notify(tostring(ev.path) .. ":" .. tostring(#diags) .. ":" .. msg, "info")
            end)
            "#,
        )
        .unwrap();

        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_test_mock_lsp(&mut app, &root);

        // Trust workspace plugin to capture on_diagnostics events.
        app.handle_action(Action::TrustWorkspacePlugins);

        // Open main.rs and wait for Ready.
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });

        // Rapid typing is debounced into a single didChange when flushed, and F12 flushes immediately.
        press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        assert!(app.pending_lsp_sync_at().is_some());
        press(&mut app, KeyCode::F(12), KeyModifiers::NONE);
        assert!(app.pending_lsp_sync_at().is_none());
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                    && entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("abfn main"))
            })
        });
        let did_changes = log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
            })
            .count();
        assert_eq!(
            did_changes, 1,
            "rapid keystrokes coalesce into one didChange"
        );

        // Open other.rs in a split pane, close the split, and confirm didClose is sent for other.rs.
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        app.open_file(&other_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |_| {
            log.lock().unwrap().iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didOpen")
                    && entry["params"]["textDocument"]["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.contains("other.rs"))
            })
        });
        app.handle_action(Action::CloseEditorSplit);
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didClose")
                    && entry["params"]["textDocument"]["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.contains("other.rs"))
            })
        });

        // Background diagnostics for other.rs while main.rs is active pass other.rs to on_diagnostics.
        app.handle_lsp_event(kurode_lsp::LspEvent::Diagnostics {
            path: other_path.clone(),
            diagnostics: vec![kurode_lsp::LspDiagnostic {
                range: kurode_lsp::LspRange {
                    start: kurode_lsp::LspPosition {
                        line: 1,
                        character: 0,
                    },
                    end: kurode_lsp::LspPosition {
                        line: 1,
                        character: 4,
                    },
                },
                severity: kurode_lsp::DiagnosticSeverity::Warning,
                code: None,
                message: "bg problem".to_owned(),
                source: Some("rustc".to_owned()),
            }],
        });
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("src/other.rs:1:bg problem")
        );

        // Save main.rs clean, simulate an external AI edit, then reject it (Alt+N) -> LSP receives didChange.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        let did_changes_before_reject = log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
            })
            .count();
        fs::write(&main_path, "fn main() { let ai_added = 1; }\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![main_path.clone()]));
        assert_eq!(app.review.mode(), ReviewMode::Interactive);
        app.handle_action(Action::ReviewRejectHunk);
        wait_for_log(&log, |entries| {
            let changes: Vec<&Value> = entries
                .iter()
                .filter(|entry| {
                    entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                })
                .collect();
            changes.len() > did_changes_before_reject
                && changes.last().is_some_and(|entry| {
                    entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| {
                            text.starts_with("abfn main") && !text.contains("ai_added")
                        })
                })
        });

        // Problems panel: focus hit region, mouse scroll, open_problem, and Alt+- navigation back.
        app.handle_action(Action::ToggleProblems);
        let _ = render_text(&mut app, 150, 42);
        let layout = app.ui.last_layout.unwrap();
        let problems_rect = layout.bottom_panel.unwrap();
        assert!(app.problem_items.len() >= 2);
        app.problems_selected = 0;
        app.handle_crossterm_event(crossterm::event::Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: problems_rect.x + 2,
            row: problems_rect.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.problems_selected, 1);

        // Clicking problem 1 (src/other.rs) opens it and Alt+- navigates back to main.rs.
        click_hit(&mut app, HitTarget::ProblemsPanel);
        assert!(app.problems_focused);
        app.open_problem(
            app.problem_items
                .iter()
                .position(|item| item.relative.contains("other.rs"))
                .unwrap(),
        );
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .path()
                .unwrap()
                .ends_with("other.rs")
        );
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .path()
                .unwrap()
                .ends_with("main.rs")
        );

        // RestartLsp restarts the server and re-sends didOpen.
        let before_inits = log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.get("method").and_then(Value::as_str) == Some("initialize"))
            .count();
        app.handle_action(Action::RestartLsp);
        wait_for_log(&log, |entries| {
            entries
                .iter()
                .filter(|entry| entry.get("method").and_then(Value::as_str) == Some("initialize"))
                .count()
                > before_inits
        });

        app.shutdown_services();
        wait_for_log(&log, |entries| {
            entries
                .iter()
                .any(|entry| entry.get("method").and_then(Value::as_str) == Some("exit"))
        });
    }

    // ------------------------------------------------------------------
    // Milestone 5: LSP phase 2
    // ------------------------------------------------------------------

    fn m5_workspace(main_content: &str, other_content: &str) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(root.join("src/main.rs"), main_content).unwrap();
        fs::write(root.join("src/other.rs"), other_content).unwrap();
        temp
    }

    fn install_m5_mock_lsp(app: &mut App, root: &Path) -> Arc<Mutex<Vec<Value>>> {
        use kurode_lsp::mock::{notification, response};

        let main_uri = kurode_lsp::path_to_file_uri(&root.join("src/main.rs"));
        let other_uri = kurode_lsp::path_to_file_uri(&root.join("src/other.rs"));
        let diagnostics = json!({
            "uri": main_uri.clone(),
            "diagnostics": [{
                "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 9}},
                "severity": 2,
                "source": "rustc",
                "message": "unused variable"
            }]
        });
        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        app.register_mock_lsp(
            "mock-lsp",
            Arc::new(move |conn: kurode_lsp::MockServerConn| {
                let mut opened = false;
                let mut signature_calls = 0usize;
                while let Some(message) = conn.recv() {
                    if let Ok(mut guard) = handler_log.lock() {
                        guard.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    let respond = |result: Value| {
                        if let Some(id) = id.clone() {
                            conn.send(response(id, result));
                        }
                    };
                    match method {
                        "initialize" => respond(json!({
                            "capabilities": {
                                "textDocumentSync": 1,
                                "completionProvider": {},
                                "signatureHelpProvider": {},
                                "renameProvider": {"prepareProvider": true},
                                "codeActionProvider": true
                            }
                        })),
                        "textDocument/didOpen" => {
                            if !opened {
                                opened = true;
                                conn.send(notification(
                                    "textDocument/publishDiagnostics",
                                    diagnostics.clone(),
                                ));
                            }
                        }
                        "textDocument/completion" => respond(json!({
                            "isIncomplete": false,
                            "items": [
                                {
                                    "label": "println!",
                                    "kind": 15,
                                    "detail": "macro",
                                    "filterText": "println",
                                    "insertTextFormat": 2,
                                    "textEdit": {
                                        "range": {
                                            "start": {"line": 1, "character": 4},
                                            "end": {"line": 1, "character": 7}
                                        },
                                        "newText": "println!(${1:message});$0"
                                    }
                                },
                                {
                                    "label": "print_value",
                                    "kind": 3,
                                    "detail": "fn",
                                    "insertText": "print_value",
                                    "filterText": "print_value"
                                }
                            ]
                        })),
                        "textDocument/signatureHelp" => {
                            signature_calls += 1;
                            let active = if signature_calls <= 1 { 0 } else { 1 };
                            respond(json!({
                                "signatures": [{
                                    "label": "fn draw(x: i32, y: i32)",
                                    "documentation": "Draws values",
                                    "parameters": [{"label": "x: i32"}, {"label": "y: i32"}]
                                }],
                                "activeSignature": 0,
                                "activeParameter": active
                            }));
                        }
                        "textDocument/prepareRename" => respond(json!({
                            "range": {
                                "start": {"line": 1, "character": 4},
                                "end": {"line": 1, "character": 7}
                            },
                            "placeholder": "foo"
                        })),
                        "textDocument/rename" => {
                            let main_edits = json!([
                                {
                                    "range": {
                                        "start": {"line": 0, "character": 0},
                                        "end": {"line": 0, "character": 2}
                                    },
                                    "newText": "pub fn"
                                },
                                {
                                    "range": {
                                        "start": {"line": 1, "character": 4},
                                        "end": {"line": 1, "character": 7}
                                    },
                                    "newText": "bar"
                                }
                            ]);
                            let mut main_changes = serde_json::Map::new();
                            main_changes.insert(main_uri.clone(), main_edits.clone());
                            respond(json!({
                                "changes": Value::Object(main_changes),
                                "documentChanges": [
                                    {
                                        "textDocument": {"uri": main_uri.clone()},
                                        "edits": main_edits
                                    },
                                    {
                                        "textDocument": {"uri": other_uri.clone()},
                                        "edits": [{
                                            "range": {
                                                "start": {"line": 0, "character": 3},
                                                "end": {"line": 0, "character": 6}
                                            },
                                            "newText": "bar"
                                        }]
                                    }
                                ]
                            }));
                        }
                        "textDocument/codeAction" => {
                            let mut quick = serde_json::Map::new();
                            quick.insert(
                                main_uri.clone(),
                                json!([{
                                    "range": {
                                        "start": {"line": 1, "character": 0},
                                        "end": {"line": 1, "character": 0}
                                    },
                                    "newText": "    #[allow(unused)]\n"
                                }]),
                            );
                            let mut refactor = serde_json::Map::new();
                            refactor.insert(
                                main_uri.clone(),
                                json!([{
                                    "range": {
                                        "start": {"line": 0, "character": 0},
                                        "end": {"line": 0, "character": 2}
                                    },
                                    "newText": "pub fn"
                                }]),
                            );
                            respond(json!([
                                {
                                    "title": "Add allow attribute",
                                    "kind": "quickfix",
                                    "isPreferred": true,
                                    "edit": {"changes": Value::Object(quick)}
                                },
                                {
                                    "title": "Make function public",
                                    "kind": "refactor.extract",
                                    "edit": {"changes": Value::Object(refactor)}
                                }
                            ]));
                        }
                        "shutdown" => respond(Value::Null),
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        log
    }

    #[test]
    fn lsp_phase2_completion_filters_accepts_text_edit_insert_text_and_auto_triggers() {
        let temp = m5_workspace("fn main() {\n    pri\n}\n", "fn foo() {}\r\n");
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_m5_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 7), false);

        // Ctrl+Space opens the popup; typing filters in real time.
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.completion.is_some());
        assert_eq!(app.completion.as_ref().unwrap().filtered.len(), 2);
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("Completion"), "{rendered}");
        assert!(rendered.contains("println!"), "{rendered}");
        assert!(rendered.contains("print_value"), "{rendered}");
        assert!(rendered.contains("snippet"), "{rendered}");
        assert!(
            app.ui.last_cursor.is_none(),
            "completion hides editor cursor"
        );

        press(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
        assert_eq!(app.completion.as_ref().unwrap().filter, "v");
        assert_eq!(app.completion.as_ref().unwrap().filtered.len(), 1);
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("print_value"), "{rendered}");
        assert!(!rendered.contains("println!"), "{rendered}");
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(app.completion.as_ref().unwrap().filtered.len(), 2);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.completion.as_ref().unwrap().selected, 1);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.completion.is_none());
        assert_eq!(
            app.active_tab().unwrap().document.buffer().line_text(1),
            "    pri"
        );

        // Accepting the snippet textEdit strips placeholders and replaces the range.
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.completion.is_some());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.completion.is_none());
        assert_eq!(
            app.active_tab().unwrap().document.buffer().line_text(1),
            "    println!(message);"
        );
        assert!(app.active_tab().unwrap().document.is_dirty());
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(
            app.active_tab().unwrap().document.buffer().line_text(1),
            "    pri"
        );

        // insertText path with live filtering.
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 7), false);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.completion.is_some());
        for ch in "value".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert_eq!(app.completion.as_ref().unwrap().filtered.len(), 1);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            app.active_tab().unwrap().document.buffer().line_text(1),
            "    priprint_value"
        );
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(
            app.active_tab().unwrap().document.buffer().line_text(1),
            "    pri"
        );

        // Typing `.` auto-triggers completion and flushes the pending didChange first.
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 7), false);
        let before_dot = log.lock().unwrap().len();
        press(&mut app, KeyCode::Char('.'), KeyModifiers::NONE);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.completion.is_some());
        {
            let entries = log.lock().unwrap();
            let new_entries = &entries[before_dot..];
            let change_index = new_entries.iter().position(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                    && entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("    pri."))
            });
            let completion_index = new_entries.iter().position(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/completion")
                    && entry["params"]["context"]["triggerCharacter"] == "."
            });
            assert!(
                change_index.is_some() && completion_index.is_some(),
                "expected didChange + completion for dot trigger: {new_entries:?}"
            );
            assert!(
                change_index.unwrap() < completion_index.unwrap(),
                "pending didChange must be flushed before completion request"
            );
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.completion.is_none());
        app.shutdown_services();
    }

    #[test]
    fn lsp_phase2_signature_help_tracks_active_parameter_and_keeps_cursor() {
        let temp = m5_workspace("fn main() {\n    draw\n}\n", "fn foo() {}\n");
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_m5_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 8), false);

        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.signature.is_some());
        assert_eq!(app.signature.as_ref().unwrap().active_parameter, Some(0));
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("fn draw(x: i32, y: i32)"), "{rendered}");
        assert!(rendered.contains("Draws values"), "{rendered}");
        assert!(
            app.ui.last_cursor.is_some(),
            "signature help keeps the editor hardware cursor"
        );
        {
            let entries = log.lock().unwrap();
            let request = entries
                .iter()
                .find(|entry| {
                    entry.get("method").and_then(Value::as_str)
                        == Some("textDocument/signatureHelp")
                })
                .unwrap();
            assert_eq!(request["params"]["position"]["line"], 1);
            assert_eq!(request["params"]["position"]["character"], 9);
        }

        press(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(','), KeyModifiers::NONE);
        wait_for_log(&log, |entries| {
            entries
                .iter()
                .filter(|entry| {
                    entry.get("method").and_then(Value::as_str)
                        == Some("textDocument/signatureHelp")
                })
                .count()
                >= 2
        });
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.signature
                .as_ref()
                .is_some_and(|state| state.active_parameter == Some(1))
        });
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("fn draw(x: i32, y: i32)"), "{rendered}");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.signature.is_none());
        press(&mut app, KeyCode::Char(')'), KeyModifiers::NONE);
        assert!(app.signature.is_none());

        // Closing paren after opening a fresh call also hides signature help.
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.signature.is_some());
        press(&mut app, KeyCode::Char(')'), KeyModifiers::NONE);
        assert!(app.signature.is_none());
        app.shutdown_services();
    }

    #[test]
    fn lsp_phase2_rename_applies_cross_file_workspace_edit_single_undo_and_crlf_writeback() {
        let temp = m5_workspace("fn main() {\n    foo();\n}\n", "fn foo() {}\r\n");
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_m5_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });

        // Open the same file in a split group so both tabs receive the edit.
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.editor_split_axis.is_some());
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 5), false);

        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        {
            let rename = app.rename_prompt.as_ref().expect("rename prompt opened");
            assert_eq!(rename.original, "foo");
            assert_eq!(rename.input, "foo");
            assert!(rename.select_all);
        }
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("Rename Symbol"), "{rendered}");
        assert!(app.ui.last_cursor.is_none(), "rename prompt hides cursor");
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.rename_prompt
                .as_ref()
                .is_some_and(|rename| rename.prepare_request.is_none())
        });
        {
            let entries = log.lock().unwrap();
            let request = entries
                .iter()
                .find(|entry| {
                    entry.get("method").and_then(Value::as_str)
                        == Some("textDocument/prepareRename")
                })
                .expect("prepareRename request sent");
            assert_eq!(request["params"]["position"]["line"], 1);
            assert_eq!(request["params"]["position"]["character"], 5);
        }

        // Typing replaces the selected original name.
        for ch in "bar".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert_eq!(app.rename_prompt.as_ref().unwrap().input, "bar");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.rename_prompt.is_none());
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/rename")
                    && entry["params"]["newName"] == "bar"
            })
        });

        let expected = "pub fn main() {\n    bar();\n}\n";
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.tabs
                .first()
                .is_some_and(|tab| tab.document.text() == expected)
                && app
                    .secondary_tabs
                    .first()
                    .is_some_and(|tab| tab.document.text() == expected)
        });
        assert!(app.active_tab().unwrap().document.is_dirty());
        assert_eq!(
            fs::read(root.join("src/other.rs")).unwrap(),
            b"fn bar() {}\r\n",
            "unopened CRLF file is written back preserving CRLF"
        );
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                    && entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text == expected)
            })
        });

        // One undo reverts all edits in the active tab and syncs the peer tab.
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        let original = "fn main() {\n    foo();\n}\n";
        assert_eq!(app.active_tab().unwrap().document.text(), original);
        assert_eq!(app.tabs[0].document.text(), original);
        assert!(!app.active_tab().unwrap().document.buffer().can_undo());
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.active_tab().unwrap().document.text(), expected);
        app.shutdown_services();
    }

    #[test]
    fn lsp_phase2_code_actions_render_apply_edits_click_and_keyboard() {
        let temp = m5_workspace("fn main() {\n    let x = 1;\n}\n", "fn foo() {}\n");
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let log = install_m5_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });
        pump_lsp_until(&mut app, &mut lsp_rx, |app| !app.problem_items.is_empty());
        app.active_tab_mut()
            .unwrap()
            .document
            .buffer_mut()
            .set_cursor(Position::new(1, 4), false);

        press(&mut app, KeyCode::Char('.'), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.code_actions.is_some());
        assert_eq!(app.code_actions.as_ref().unwrap().actions.len(), 2);
        let rendered = render_text(&mut app, 150, 42);
        assert!(rendered.contains("Code Actions"), "{rendered}");
        assert!(rendered.contains("quickfix"), "{rendered}");
        assert!(rendered.contains("Add allow attribute"), "{rendered}");
        assert!(rendered.contains("refactor"), "{rendered}");
        assert!(rendered.contains("Make function public"), "{rendered}");
        assert!(app.ui.last_cursor.is_none(), "code actions hide cursor");
        {
            let entries = log.lock().unwrap();
            let request = entries
                .iter()
                .find(|entry| {
                    entry.get("method").and_then(Value::as_str) == Some("textDocument/codeAction")
                })
                .expect("codeAction request sent");
            assert_eq!(
                request["params"]["context"]["diagnostics"][0]["message"],
                "unused variable"
            );
            assert_eq!(request["params"]["range"]["start"]["line"], 1);
            assert_eq!(request["params"]["range"]["start"]["character"], 4);
        }

        // Clicking the second action applies its refactor edit.
        let _ = render_text(&mut app, 150, 42);
        click_hit(&mut app, HitTarget::CodeActionItem { index: 1 });
        assert!(app.code_actions.is_none());
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .text()
                .starts_with("pub fn main()")
        );
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .text()
                .starts_with("fn main()")
        );

        // Keyboard selection + Enter applies the quickfix insertion edit.
        press(&mut app, KeyCode::Char('.'), KeyModifiers::CONTROL);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| app.code_actions.is_some());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            "fn main() {\n    #[allow(unused)]\n    let x = 1;\n}\n"
        );
        wait_for_log(&log, |entries| {
            entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
                    && entry["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("#[allow(unused)]"))
            })
        });
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            "fn main() {\n    let x = 1;\n}\n"
        );
        app.shutdown_services();
    }

    #[test]
    fn m5_lsp_commands_registered_and_ai_dock_keeps_passthrough() {
        let temp = m4_workspace();
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, _lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            no_lsp_languages(),
            &config_dir,
            (140, 40),
        );
        let titles: Vec<&str> = app.commands.iter().map(|spec| spec.title).collect();
        for expected in [
            "LSP: Trigger Completion",
            "LSP: Signature Help",
            "LSP: Rename Symbol",
            "LSP: Code Actions",
        ] {
            assert!(titles.contains(&expected), "missing command {expected}");
        }
        app.open_file(root.join("src/main.rs"));
        app.focus = Focus::AiDock;
        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('.'), KeyModifiers::CONTROL);
        assert!(app.rename_prompt.is_none());
        assert!(app.completion.is_none());
        assert!(app.code_actions.is_none());
        assert_eq!(app.focus, Focus::AiDock);
    }

    #[test]
    fn split_sync_preserves_peer_undo_history_and_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a.rs"), "alpha\nbeta\n").unwrap();
        let (mut app, _rx) = new_app(root, Config::default(), (160, 48));
        app.open_file(root.join("a.rs"));
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert_eq!(app.active_group_index(), 1);
        press(&mut app, KeyCode::Char('B'), KeyModifiers::SHIFT);
        assert_eq!(app.secondary_tabs[0].document.text(), "Balpha\nbeta\n");
        assert_eq!(app.tabs[0].document.text(), "Balpha\nbeta\n");

        app.active_group = 0;
        app.set_focus(Focus::Editor);
        press(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
        assert_eq!(app.tabs[0].document.text(), "ABalpha\nbeta\n");
        assert_eq!(app.secondary_tabs[0].document.text(), "ABalpha\nbeta\n");

        app.active_group = 1;
        app.set_focus(Focus::Editor);
        assert_eq!(app.secondary_tabs[0].document.cursor(), Position::new(0, 1));
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.secondary_tabs[0].document.text(), "Balpha\nbeta\n");
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.secondary_tabs[0].document.text(), "alpha\nbeta\n");
    }

    #[test]
    fn closing_inactive_terminal_keeps_active_terminal() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), shell_only_config(), (120, 30));
        app.start_default_terminal();
        let first = app.active_terminal.expect("first terminal");
        for _ in 0..2 {
            app.handle_action(Action::NewTerminalPicker);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        }
        let active = app.active_terminal.expect("active terminal");
        assert_eq!(app.terminals.len(), 3);
        app.close_terminal(first);
        assert_eq!(app.terminals.len(), 2);
        assert_eq!(
            app.active_terminal,
            Some(active),
            "closing an inactive tab must keep the active terminal"
        );
    }

    #[test]
    fn lsp_popups_focus_editor_from_explorer_and_close_with_escape() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        app.open_file(temp.path().join("src/main.rs"));
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Explorer);
        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        assert_eq!(
            app.focus,
            Focus::Editor,
            "LSP popups must move focus to the editor so keys route to them"
        );
        assert!(app.rename_prompt.is_some());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.rename_prompt.is_none());
    }

    #[test]
    fn diff_view_closes_on_tab_navigation_and_file_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.txt");
        let other = temp.path().join("b.txt");
        fs::write(&path, "one\n").unwrap();
        fs::write(&other, "beta\n").unwrap();
        let (mut app, _rx) = new_app(temp.path(), review_config(ReviewMode::Passive), (140, 40));
        app.open_file(&path);
        fs::write(&path, "two\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert!(app.diff_view.is_some());

        app.open_file(&other);
        assert!(
            app.diff_view.is_none(),
            "opening a file closes the diff view"
        );
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.active_tab().unwrap().document.text(), "xbeta\n");

        app.open_file(&path);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert!(app.diff_view.is_some());
        app.handle_action(Action::TabSelect(1));
        assert!(
            app.diff_view.is_none(),
            "switching tabs closes the diff view"
        );
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(app.active_tab().unwrap().document.text(), "xybeta\n");
    }

    #[test]
    fn paste_respects_rename_and_diff_modals() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "alpha\n").unwrap();
        let (mut app, _rx) = new_app(
            temp.path(),
            review_config(ReviewMode::Interactive),
            (140, 40),
        );
        app.open_file(&path);
        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        assert!(app.rename_prompt.is_some());
        app.handle_crossterm_event(CrosstermEvent::Paste("renamed\nname".to_owned()));
        assert_eq!(app.rename_prompt.as_ref().unwrap().input, "renamed name");
        assert_eq!(
            app.tabs[0].document.text(),
            "alpha\n",
            "paste must not edit the document behind the rename prompt"
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        fs::write(&path, "omega\n").unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(app.review.hunks(&path).unwrap().len(), 1);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert!(app.diff_view.is_some());
        let before_paste = app.tabs[0].document.text();
        app.handle_crossterm_event(CrosstermEvent::Paste("ignored".to_owned()));
        assert_eq!(app.tabs[0].document.text(), before_paste);
        assert!(app.diff_view.is_some());
    }

    #[test]
    fn workspace_edit_rejects_outside_workspace_and_stale_versions() {
        let temp = m5_workspace("fn main() {}\n", "fn foo() {}\n");
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, mut lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let _log = install_m5_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        pump_lsp_until(&mut app, &mut lsp_rx, |app| {
            app.lsp
                .status_for_path(&main_path)
                .is_some_and(|status| status.state == LspServerState::Ready)
        });

        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("outside.txt");
        fs::write(&outside, "secret\n").unwrap();
        let make_edit = |path: PathBuf, version: Option<i64>, text: &str| WorkspaceEdit {
            edits: vec![kurode_lsp::TextDocumentEdit {
                path,
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 0,
                        },
                    },
                    new_text: text.to_owned(),
                }],
                version,
            }],
        };
        let error = app
            .apply_workspace_edit(&make_edit(outside.clone(), None, "hacked "))
            .unwrap_err();
        assert!(error.contains("outside the workspace"), "{error}");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret\n");

        let stale = app
            .apply_workspace_edit(&make_edit(main_path.clone(), Some(99), "// stale\n"))
            .unwrap_err();
        assert!(stale.contains("stale"), "{stale}");
        assert_eq!(app.active_tab().unwrap().document.text(), "fn main() {}\n");

        let (paths, edits) = app
            .apply_workspace_edit(&make_edit(main_path.clone(), Some(1), "// ok\n"))
            .expect("matching version applies");
        assert_eq!((paths, edits), (1, 1));
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .text()
                .starts_with("// ok\n")
        );
        app.shutdown_services();
    }

    #[test]
    fn find_cache_invalidated_when_tab_close_reuses_index() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        let b = temp.path().join("b.txt");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        app.open_file(&a);
        app.open_file(&b);
        app.handle_action(Action::TabSelect(0));
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        for ch in "alpha".chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 1);
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.active_tab().unwrap().document.file_name(), "b.txt");
        let _ = render_text(&mut app, 120, 30);
        assert!(
            app.find.as_ref().unwrap().matches.is_empty(),
            "stale matches from the closed tab must not survive index reuse"
        );
    }

    #[test]
    fn altgr_symbols_type_into_editor_and_ctrl_alt_letters_do_not() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        app.open_file(temp.path().join("src/main.rs"));
        press(
            &mut app,
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert!(app.active_tab().unwrap().document.text().starts_with('@'));
        let before = app.active_tab().unwrap().document.text();
        press(
            &mut app,
            KeyCode::Char('z'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(
            app.active_tab().unwrap().document.text(),
            before,
            "Ctrl+Alt+letter must not be treated as AltGr text"
        );
    }
    #[test]
    fn osc52_clipboard_outcome_queues_sequence_and_flushes_after_frame() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        let outcome = crate::clipboard::ClipboardOutcome::Osc52("]52;c;aGVsbG8=".to_owned());
        assert_eq!(app.apply_clipboard_outcome(outcome), None);
        assert_eq!(app.pending_terminal_output.len(), 1);
        let mut written = Vec::new();
        flush_terminal_output_to(&mut written, &mut app.pending_terminal_output);
        assert_eq!(written, b"]52;c;aGVsbG8=");
        assert!(app.pending_terminal_output.is_empty());

        let error = app.apply_clipboard_outcome(crate::clipboard::ClipboardOutcome::Unavailable(
            "denied".to_owned(),
        ));
        assert_eq!(error.as_deref(), Some("denied"));

        // PTY OSC 52 stores are ignored unless explicitly enabled.
        let before = app.pending_terminal_output.len();
        app.handle_terminal_event(TerminalEvent::ClipboardStore {
            id: 99,
            text: "from pty".to_owned(),
        });
        assert_eq!(app.pending_terminal_output.len(), before);
    }

    #[test]
    fn legacy_mouse_event_encodes_x10_bytes() {
        assert_eq!(
            legacy_mouse_event(0, 1, 1),
            vec![0x1b, b'[', b'M', 32, 33, 33]
        );
        assert_eq!(
            legacy_mouse_event(3, 10, 5),
            vec![0x1b, b'[', b'M', 35, 42, 37]
        );
        assert_eq!(
            legacy_mouse_event(64, 223, 223),
            vec![0x1b, b'[', b'M', 96, 255, 255]
        );
    }

    #[test]
    fn overlay_panel_interior_click_keeps_palette_open() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        app.handle_action(Action::OpenCommandPalette);
        let _ = render_text(&mut app, 120, 30);
        let panel = app
            .ui
            .hits
            .regions()
            .iter()
            .find(|region| region.target == HitTarget::OverlayPanel)
            .map(|region| region.rect)
            .expect("palette panel hit region");
        let x = panel.x + 2;
        let y = panel.y;
        assert_eq!(app.ui.hits.hit(x, y), Some(&HitTarget::OverlayPanel));
        app.handle_crossterm_event(CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            app.palette.is_some(),
            "clicking the popup border/title must not dismiss the palette"
        );
    }

    #[test]
    fn auto_reload_clean_buffers_false_shows_conflict_instead_of_reloading() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("clean.txt");
        fs::write(
            &path, "base
",
        )
        .unwrap();
        let mut config = review_config(ReviewMode::Passive);
        config.editor.auto_reload_clean_buffers = false;
        let (mut app, _rx) = new_app(temp.path(), config, (120, 30));
        app.open_file(&path);
        fs::write(
            &path,
            "changed on disk
",
        )
        .unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert_eq!(
            app.tabs[0].document.text(),
            "base
",
            "clean buffer must not auto-reload when disabled"
        );
        assert!(
            app.pending_conflicts.contains_key(&app.review.key(&path)),
            "conflict banner should let the user choose Reload/Diff/Keep Mine"
        );
    }

    #[test]
    fn layout_preferences_roundtrip_through_config_dir() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("config");
        let mut state = kurode_ui::LayoutState::from_config(&Config::default());
        state.set_sidebar_percent(31);
        state.set_dock_percent(44);
        state.editor_split_percent = 63;
        save_layout_preferences(&config_dir, &state);
        let mut loaded = kurode_ui::LayoutState::from_config(&Config::default());
        load_layout_preferences(&config_dir, &mut loaded);
        assert_eq!(loaded.sidebar_width_percent, 31);
        assert_eq!(loaded.ai_dock_size_percent, 44);
        assert_eq!(loaded.editor_split_percent, 63);
    }
    #[test]
    fn toggle_dock_visible_collapses_and_restores_right_sidebar() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        assert!(app.ui.layout_state.dock_visible);
        let titles: Vec<&str> = app.commands.iter().map(|spec| spec.title).collect();
        assert!(titles.contains(&"View: Toggle AI Dock"));

        // Shortcut collapses the dock from the editor without focusing it.
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(!app.ui.layout_state.dock_visible);
        assert_eq!(app.focus, Focus::Editor);
        let rendered = render_text(&mut app, 140, 40);
        assert!(!rendered.contains("No AI CLI running"));
        assert!(app.toast.as_ref().unwrap().message.contains("collapsed"));

        // Same shortcut restores it without stealing focus.
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_visible);
        assert_eq!(app.focus, Focus::Editor);

        // Dock header collapse button works with the mouse.
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::DockCollapseButton);
        assert!(!app.ui.layout_state.dock_visible);

        // Collapsing while the AI Dock has focus returns focus to the editor.
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        press(&mut app, KeyCode::Char('`'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::AiDock);
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(!app.ui.layout_state.dock_visible);
        assert_eq!(app.focus, Focus::Editor);
    }

    #[test]
    fn tree_refresh_adopts_deleted_selection_and_recovers_from_refresh_failure() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("keep.txt"), "k\n").unwrap();
        fs::write(temp.path().join("gone.txt"), "g\n").unwrap();
        let (mut app, _rx, mut review_rx, _review_tx) =
            new_app_with_review(temp.path(), Config::default(), (120, 30));
        app.open_file(temp.path().join("gone.txt"));
        assert_eq!(app.tree.selected().unwrap().name, "gone.txt");
        fs::remove_file(temp.path().join("gone.txt")).unwrap();
        app.schedule_tree_refresh();
        assert!(app.tree_refresh_pending);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut refreshed = false;
        while Instant::now() < deadline {
            while let Ok(event) = review_rx.try_recv() {
                if matches!(event, ReviewEvent::TreeRefreshed(_)) {
                    app.handle_review_event(event);
                    refreshed = true;
                    break;
                }
            }
            if refreshed {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(refreshed, "tree refresh completion event should arrive");
        assert!(!app.tree_refresh_pending);
        assert!(!app.tree_refresh_again);
        assert!(
            app.tree
                .entries()
                .iter()
                .all(|entry| entry.name != "gone.txt")
        );
        assert!(
            app.tree.selected().is_some(),
            "selection falls back instead of retrying forever"
        );

        let temp2 = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp2.path().join("sub")).unwrap();
        fs::write(temp2.path().join("sub/x.txt"), "x\n").unwrap();
        let (mut app2, _rx2, mut review_rx2, _review_tx2) =
            new_app_with_review(temp2.path(), Config::default(), (120, 30));
        app2.tree.select_index(0);
        app2.handle_action(Action::ExplorerExpand);
        assert!(
            app2.tree
                .entries()
                .iter()
                .any(|entry| entry.path.ends_with("x.txt"))
        );
        fs::remove_dir_all(temp2.path().join("sub")).unwrap();
        app2.schedule_tree_refresh();
        assert!(app2.tree_refresh_pending);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut refreshed = false;
        while Instant::now() < deadline {
            while let Ok(event) = review_rx2.try_recv() {
                if matches!(event, ReviewEvent::TreeRefreshed(_)) {
                    app2.handle_review_event(event);
                    refreshed = true;
                    break;
                }
            }
            if refreshed {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(refreshed, "failed refresh must still report completion");
        assert!(!app2.tree_refresh_pending);
    }

    #[test]
    fn syntax_untitled_large_parses_in_background_and_split_dedupes() {
        let temp = tempfile::tempdir().unwrap();
        let big_path = temp.path().join("big.rs");
        let big_source = "fn main() {\n    // filler\n}\n".repeat(3000);
        fs::write(&big_path, &big_source).unwrap();
        let (mut app, _term_rx, _search_rx, mut syntax_rx) =
            new_app_m3(temp.path(), Config::default(), (140, 40));
        app.open_file(&big_path);
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        let _ = render_text(&mut app, 140, 40);
        assert!(!app.tabs[0].syntax.is_ready());
        assert!(!app.secondary_tabs[0].syntax.is_ready());

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut first = None;
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                first = Some(event);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let event = first.expect("background parse event");
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            syntax_rx.try_recv().is_err(),
            "split panes must not queue duplicate background parses"
        );
        app.handle_syntax_event(event);
        assert!(app.tabs[0].syntax.is_ready());
        assert!(app.secondary_tabs[0].syntax.is_ready());
        assert_eq!(app.tabs[0].syntax.full_parses(), 1);
        assert_eq!(app.secondary_tabs[0].syntax.full_parses(), 1);

        let mut tab = Tab::new(Document::untitled());
        tab.document.buffer_mut().insert_text(&big_source);
        tab.syntax = SyntaxState::new(SyntaxLanguage::Rust);
        app.tabs.push(tab);
        app.active_group = 0;
        app.active_tab = Some(app.tabs.len() - 1);
        let _ = render_text(&mut app, 140, 40);
        let index = app.active_tab.unwrap();
        assert!(
            !app.tabs[index].syntax.is_ready(),
            "large untitled buffer must parse off the render thread"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut untitled_event = None;
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                untitled_event = Some(event);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let event = untitled_event.expect("untitled background parse event");
        assert!(
            event.key.to_string_lossy().starts_with("untitled://"),
            "unexpected key: {:?}",
            event.key
        );
        app.handle_syntax_event(event);
        assert!(app.tabs[index].syntax.is_ready());
    }

    #[test]
    fn stale_syntax_result_resets_loading_and_retries() {
        let temp = tempfile::tempdir().unwrap();
        let big_path = temp.path().join("big.rs");
        let big_source = "fn main() {\n    // filler\n}\n".repeat(3000);
        fs::write(&big_path, &big_source).unwrap();
        let (mut app, _term_rx, _search_rx, mut syntax_rx) =
            new_app_m3(temp.path(), Config::default(), (140, 40));
        app.open_file(&big_path);
        let _ = render_text(&mut app, 140, 40);
        assert!(app.tabs[0].syntax.is_loading());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stale = None;
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                stale = Some(event);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let stale = stale.expect("first parse event");
        app.tabs[0]
            .document
            .buffer_mut()
            .insert_text("// changed\n");
        assert_ne!(app.tabs[0].document.buffer().revision(), stale.state_id);
        let syntax_key = kurode_review::normalize_path_key(&big_path);
        let stale_id = stale.state_id;
        app.syntax_failed.insert((
            syntax_key.clone(),
            stale_id.saturating_sub(1),
            SyntaxLanguage::Rust,
        ));
        app.handle_syntax_event(stale);
        assert!(
            !app.tabs[0].syntax.is_loading(),
            "stale result must reset loading"
        );
        assert!(!app.tabs[0].syntax.is_ready());
        assert!(
            app.syntax_failed
                .iter()
                .all(|(key, rev, _)| *key != syntax_key || *rev >= stale_id),
            "old failed revisions must be pruned"
        );
        assert!(
            !app.syntax_inflight
                .contains(&(syntax_key, stale_id, SyntaxLanguage::Rust))
        );
        let _ = render_text(&mut app, 140, 40);
        assert!(app.tabs[0].syntax.is_loading());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut fresh = None;
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                fresh = Some(event);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fresh = fresh.expect("fresh parse event");
        app.handle_syntax_event(fresh);
        assert!(app.tabs[0].syntax.is_ready());
    }

    #[test]
    fn workspace_edit_rejects_open_outside_paths_and_debounced_stale_versions() {
        let temp = workspace_fixture();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("secret.txt");
        fs::write(&outside, "secret\n").unwrap();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        app.open_file(&outside);
        let edit = WorkspaceEdit {
            edits: vec![kurode_lsp::TextDocumentEdit {
                path: outside.clone(),
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 0,
                        },
                    },
                    new_text: "hacked ".to_owned(),
                }],
                version: None,
            }],
        };
        let error = app.apply_workspace_edit(&edit).unwrap_err();
        assert!(error.contains("outside the workspace"), "{error}");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret\n");
        assert_eq!(app.tabs[0].document.text(), "secret\n");

        let temp = m5_workspace("fn main() {}\n", "fn foo() {}\n");
        let root = temp.path().to_path_buf();
        let config_dir = default_test_config_dir(&root);
        let (mut app, _term_rx, _lsp_rx) = new_app_m4(
            &root,
            shell_only_config(),
            mock_rust_languages(),
            &config_dir,
            (150, 42),
        );
        let _log = install_m5_mock_lsp(&mut app, &root);
        let main_path = root.join("src/main.rs");
        app.open_file(&main_path);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(app.pending_lsp_sync_at().is_some());
        let edit = WorkspaceEdit {
            edits: vec![kurode_lsp::TextDocumentEdit {
                path: main_path.clone(),
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 0,
                        },
                    },
                    new_text: "// stale\n".to_owned(),
                }],
                version: Some(1),
            }],
        };
        let error = app.apply_workspace_edit(&edit).unwrap_err();
        assert!(error.contains("stale"), "{error}");
        assert!(app.pending_lsp_sync_at().is_none());
        assert_eq!(app.lsp.document_version(&main_path), Some(2));
        assert!(app.tabs[0].document.text().starts_with('x'));
        app.shutdown_services();
    }

    #[test]
    fn workspace_edit_disk_commit_is_atomic_with_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let (mut app, _rx) = new_app(root, Config::default(), (120, 30));
        let doc_edit = |path: PathBuf, text: &str| kurode_lsp::TextDocumentEdit {
            path,
            edits: vec![LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 0,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 0,
                    },
                },
                new_text: text.to_owned(),
            }],
            version: None,
        };
        let dir = root.join("dir");
        fs::create_dir_all(&dir).unwrap();
        let edit = WorkspaceEdit {
            edits: vec![doc_edit(a.clone(), "X"), doc_edit(dir, "Y")],
        };
        let error = app.apply_workspace_edit(&edit).unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(fs::read_to_string(&a).unwrap(), "alpha\n");

        fn set_readonly(path: &std::path::Path, readonly: bool) {
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(readonly);
            fs::set_permissions(path, permissions).unwrap();
        }
        set_readonly(&b, true);
        let edit = WorkspaceEdit {
            edits: vec![doc_edit(a.clone(), "X"), doc_edit(b.clone(), "Y")],
        };
        let result = app.apply_workspace_edit(&edit);
        set_readonly(&b, false);
        let error = result.expect_err("read-only target should fail to write");
        assert!(
            error.contains("rolled back") || error.contains("rollback"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "alpha\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "beta\n");
    }

    #[test]
    fn theme_picker_failures_show_toast_and_restore_previous_theme() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        assert_eq!(app.ui.theme.name, "tokyo-night");
        app.handle_action(Action::OpenThemePicker);
        let selected = app.overlay.as_ref().unwrap().selected_item().unwrap().id;
        if let Some(OverlayKind::ThemePicker { theme_ids, .. }) = app.overlay_kind.as_mut() {
            theme_ids[selected] = "missing-theme".to_owned();
        }
        app.preview_theme_if_active();
        assert_eq!(app.ui.theme.name, "tokyo-night");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("failed to load")),
            "{:?}",
            app.toast
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        assert_eq!(app.ui.theme.name, "tokyo-night");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("failed to load"))
        );
    }

    #[test]
    fn osc52_pty_clipboard_is_gated_and_limited() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), shell_only_config(), (120, 30));
        app.start_default_terminal();
        let id = app.active_terminal.expect("terminal");
        app.handle_terminal_event(TerminalEvent::ClipboardStore {
            id,
            text: "from pty".to_owned(),
        });
        assert!(app.clipboard_cache.is_empty());
        assert!(
            app.terminals
                .session(id)
                .unwrap()
                .clipboard_text()
                .is_empty()
        );
        assert!(app.pending_terminal_output.is_empty());

        app.config.terminal.allow_pty_clipboard = true;
        app.config.terminal.osc52_max_bytes = 4;
        app.handle_terminal_event(TerminalEvent::ClipboardStore {
            id,
            text: "too long".to_owned(),
        });
        assert!(app.clipboard_cache.is_empty());
        assert!(
            app.terminals
                .session(id)
                .unwrap()
                .clipboard_text()
                .is_empty()
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Ignored OSC 52"))
        );
        app.handle_terminal_event(TerminalEvent::ClipboardStore {
            id,
            text: "ok".to_owned(),
        });
        assert_eq!(app.clipboard_cache, "ok");
        assert_eq!(app.terminals.session(id).unwrap().clipboard_text(), "ok");

        // Gating uses the base64 payload length, not the raw text length:
        // "hello" is 5 raw bytes but 8 encoded bytes.
        app.config.terminal.osc52_max_bytes = 7;
        app.handle_terminal_event(TerminalEvent::ClipboardStore {
            id,
            text: "hello".to_owned(),
        });
        assert_eq!(app.clipboard_cache, "ok");
        assert_eq!(app.terminals.session(id).unwrap().clipboard_text(), "ok");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("8 bytes > limit 7")),
            "{:?}",
            app.toast
        );
        app.config.terminal.osc52_max_bytes = 8;
        app.handle_terminal_event(TerminalEvent::ClipboardStore {
            id,
            text: "hello".to_owned(),
        });
        assert_eq!(app.clipboard_cache, "hello");
        assert_eq!(app.terminals.session(id).unwrap().clipboard_text(), "hello");

        app.open_file(temp.path().join("notes.txt"));
        app.tabs[0].document.buffer_mut().select_all();
        app.copy_selection(false);
        assert_eq!(
            app.clipboard_cache, "hello",
            "oversized copy must preserve the previous internal cache"
        );

        // A zero limit disables OSC 52 and must not update the cache.
        app.clipboard_cache.clear();
        app.config.terminal.osc52_max_bytes = 0;
        app.copy_selection(false);
        assert!(
            app.clipboard_cache.is_empty(),
            "zero limit must not cache clipboard text"
        );
    }

    #[test]
    fn lsp_pending_requests_are_cancelled_and_cleaned_on_errors_and_offline() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        let path = temp.path().join("src/main.rs");
        let key = kurode_review::normalize_path_key(&path);
        let other_key = kurode_review::normalize_path_key(&temp.path().join("notes.txt"));

        app.pending_lsp.insert(
            1,
            PendingLspRequest::Completion {
                path_key: key.clone(),
                line: 0,
                col: 0,
                trigger_character: None,
            },
        );
        app.completion = Some(CompletionState {
            path_key: key.clone(),
            items: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            filter: String::new(),
        });
        app.accept_completion();
        assert!(!app.pending_lsp.contains_key(&1));

        app.pending_lsp.insert(
            2,
            PendingLspRequest::PrepareRename {
                path_key: key.clone(),
            },
        );
        app.rename_prompt = Some(RenameState {
            path_key: key.clone(),
            path: path.clone(),
            lsp_position: LspPosition {
                line: 0,
                character: 0,
            },
            original: "foo".to_owned(),
            input: "bar".to_owned(),
            select_all: false,
            prepare_request: Some(2),
        });
        app.submit_rename_symbol();
        assert!(!app.pending_lsp.contains_key(&2));

        app.pending_lsp.insert(
            3,
            PendingLspRequest::Hover {
                path_key: key.clone(),
                line: 0,
                col: 0,
            },
        );
        app.pending_lsp.insert(
            4,
            PendingLspRequest::Definition {
                path_key: key.clone(),
            },
        );
        app.pending_lsp.insert(
            5,
            PendingLspRequest::Rename {
                path_key: key.clone(),
                new_name: "bar".to_owned(),
            },
        );
        app.pending_lsp.insert(
            6,
            PendingLspRequest::Hover {
                path_key: other_key,
                line: 0,
                col: 0,
            },
        );
        app.clear_closed_path_state(&path);
        assert!(!app.pending_lsp.contains_key(&3));
        assert!(!app.pending_lsp.contains_key(&4));
        assert!(!app.pending_lsp.contains_key(&5));
        assert!(app.pending_lsp.contains_key(&6));

        app.handle_lsp_event(LspEvent::RequestError {
            request_id: 6,
            message: "boom".to_owned(),
        });
        assert!(app.pending_lsp.is_empty());

        app.pending_lsp.insert(
            7,
            PendingLspRequest::Definition {
                path_key: key.clone(),
            },
        );
        app.handle_lsp_event(LspEvent::ServerState {
            language: "rust".to_owned(),
            server: "mock".to_owned(),
            root: app.workspace_root.clone(),
            state: LspServerState::Offline,
            message: None,
            instance: 0,
        });
        assert!(app.pending_lsp.is_empty());
    }

    #[test]
    fn find_escape_from_other_focus_and_modal_ctrl_q_quit() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        app.open_file(temp.path().join("src/main.rs"));
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert!(app.find.is_some());
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::Explorer);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.find.is_none());
        assert_eq!(app.focus, Focus::Editor);

        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::ALT);
        assert_eq!(app.focus, Focus::AiDock);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.find.is_none());
        assert_eq!(app.focus, Focus::Editor);

        app.handle_action(Action::OpenCommandPalette);
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(app.should_quit());
        app.should_quit = false;
        app.palette = None;

        app.handle_action(Action::OpenThemePicker);
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(app.should_quit());
        app.should_quit = false;
        app.overlay = None;
        app.overlay_kind = None;

        app.handle_action(Action::OpenGlobalSearch);
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(app.should_quit());
        app.should_quit = false;
        app.close_global_search();

        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        assert!(app.rename_prompt.is_some());
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(app.should_quit());
        app.should_quit = false;
        app.close_rename_prompt();

        app.code_actions = Some(CodeActionState {
            path_key: kurode_review::normalize_path_key(&temp.path().join("src/main.rs")),
            actions: Vec::new(),
            selected: 0,
        });
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(app.should_quit());
    }

    #[test]
    fn paste_routes_to_find_when_diff_open_and_diff_height_accounts_for_find() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tall.txt");
        let original: String = (1..=60).map(|i| format!("old {i}\n")).collect();
        fs::write(&path, &original).unwrap();
        let (mut app, _rx) = new_app(
            temp.path(),
            review_config(ReviewMode::Interactive),
            (140, 24),
        );
        app.open_file(&path);
        let updated: String = (1..=60).map(|i| format!("new {i}\n")).collect();
        fs::write(&path, &updated).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        let before_paste = app.tabs[0].document.text();
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert!(app.diff_view.is_some());
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert!(app.find.is_some());
        app.handle_crossterm_event(CrosstermEvent::Paste("omega".to_owned()));
        assert_eq!(app.find.as_ref().unwrap().query, "omega");
        assert!(app.diff_view.is_some());
        assert_eq!(app.tabs[0].document.text(), before_paste);
        let _ = render_text(&mut app, 140, 24);

        let key = app.diff_view.as_ref().unwrap().path.clone();
        let layout = app.diff_view.as_ref().unwrap().layout;
        let with_find = app.diff_max_scroll(&key, layout);
        app.find = None;
        let without_find = app.diff_max_scroll(&key, layout);
        assert_eq!(with_find, without_find + 1);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        app.scroll_diff_view_to(usize::MAX);
        let rendered = render_text(&mut app, 140, 24);
        assert!(
            rendered.contains("new 60"),
            "bottom row must remain reachable with Find open: {rendered}"
        );
    }

    #[test]
    fn rename_prompt_mouse_click_inside_keeps_prompt_outside_closes() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 36));
        app.open_file(temp.path().join("src/main.rs"));
        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        assert!(app.rename_prompt.is_some());
        let rendered = render_text(&mut app, 120, 36);
        assert!(rendered.contains("Rename Symbol"), "{rendered}");
        let popup = app.rename_popup_rect().expect("rename popup geometry");
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            popup.x + 2,
            popup.y + 1,
            KeyModifiers::NONE,
        );
        assert!(
            app.rename_prompt.is_some(),
            "clicking inside the rename prompt must not close it"
        );
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            0,
            0,
            KeyModifiers::NONE,
        );
        assert!(app.rename_prompt.is_none());
    }

    #[test]
    fn small_workspace_dock_and_problems_visibility_do_not_lie() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (20, 10));
        press(&mut app, KeyCode::Char('`'), KeyModifiers::CONTROL);
        assert_eq!(app.focus, Focus::Editor);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("larger window")),
            "{:?}",
            app.toast
        );
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(!app.ui.layout_state.dock_visible);
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_visible);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("not shown")),
            "{:?}",
            app.toast
        );

        let (mut resized, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        resized.set_focus(Focus::AiDock);
        assert_eq!(resized.focus, Focus::AiDock);
        let _ = render_text(&mut resized, 20, 10);
        assert_eq!(
            resized.focus,
            Focus::Editor,
            "shrinking the window must not leave focus on an invisible dock"
        );

        let (mut small, _rx) = new_app(temp.path(), Config::default(), (18, 8));
        small.open_file(temp.path().join("notes.txt"));
        small.handle_action(Action::ToggleProblems);
        assert!(small.ui.layout_state.bottom_panel_open);
        assert!(!small.problems_focused);
        assert!(
            small
                .toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("larger window"))
        );
        press(&mut small, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(small.active_tab().unwrap().document.text().starts_with('x'));
        small.problems_focused = true;
        press(&mut small, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(!small.problems_focused);
        assert!(
            small
                .active_tab()
                .unwrap()
                .document
                .text()
                .starts_with("xy")
        );

        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("layout.toml"),
            "sidebar_width_percent = nope\nunknown_key = 3\n# comment\n",
        )
        .unwrap();
        let mut state = kurode_ui::LayoutState::from_config(&Config::default());
        let warnings = load_layout_preferences(dir.path(), &mut state);
        assert!(warnings.len() >= 2, "{warnings:?}");
        assert_eq!(
            state.sidebar_width_percent,
            Config::default().ui.sidebar_width_percent
        );
        let (with_warning, _term_rx, _lsp_rx) = new_app_m4(
            temp.path(),
            shell_only_config(),
            no_lsp_languages(),
            dir.path(),
            (120, 30),
        );
        assert!(
            with_warning
                .toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("layout.toml")),
            "{:?}",
            with_warning.toast
        );
    }

    #[test]
    fn sgr_mouse_reporting_encodes_buttons_motion_and_release_coordinates() {
        let sgr = TerminalModes {
            sgr_mouse: true,
            mouse_report_click: true,
            mouse_motion: true,
            ..Default::default()
        };
        assert_eq!(terminal_mouse_report(&sgr, 0, 4, 2, false), b"\x1b[<0;4;2M");
        assert_eq!(terminal_mouse_report(&sgr, 0, 4, 2, true), b"\x1b[<0;4;2m");
        assert_eq!(terminal_mouse_report(&sgr, 2, 7, 3, true), b"\x1b[<2;7;3m");
        assert_eq!(
            terminal_mouse_report(&sgr, 32, 4, 2, false),
            b"\x1b[<32;4;2M"
        );
        assert_eq!(
            terminal_mouse_report(&sgr, 35, 4, 2, false),
            b"\x1b[<35;4;2M"
        );
        assert_eq!(
            terminal_mouse_report(&sgr, 64, 4, 2, false),
            b"\x1b[<64;4;2M"
        );
        assert_eq!(
            mouse_button_code(&MouseEventKind::Down(MouseButton::Right)),
            Some(2)
        );
        assert_eq!(
            mouse_button_code(&MouseEventKind::Down(MouseButton::Middle)),
            Some(1)
        );
        assert_eq!(
            mouse_button_code(&MouseEventKind::Drag(MouseButton::Left)),
            Some(0)
        );
        let legacy = TerminalModes {
            mouse_report_click: true,
            ..Default::default()
        };
        assert_eq!(
            terminal_mouse_report(&legacy, 0, 4, 2, false),
            legacy_mouse_event(0, 4, 2)
        );
        assert_eq!(
            terminal_mouse_report(&legacy, 0, 4, 2, true),
            legacy_mouse_event(3, 4, 2)
        );
        assert_eq!(
            terminal_mouse_report(&legacy, 35, 4, 2, false),
            legacy_mouse_event(35, 4, 2)
        );
    }

    #[test]
    fn top_bar_restores_collapsed_dock_and_sidebar_and_runs_menus() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), shell_only_config(), (140, 40));
        app.spawn_preset(0, false);
        let terminal_id = app.active_terminal.expect("shell preset spawned");
        assert!(app.terminals.contains(terminal_id));
        let _ = render_text(&mut app, 140, 40);
        assert!(
            app.ui
                .hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::TopToggleAiDock)
        );

        // Collapse via the dock header button; the PTY session stays alive and
        // the top bar AI toggle restores the dock without closing anything.
        click_hit(&mut app, HitTarget::DockCollapseButton);
        assert!(!app.ui.layout_state.dock_visible);
        let rendered = render_text(&mut app, 140, 40);
        let top_bar_row = rendered.lines().next().unwrap_or_default();
        assert!(top_bar_row.contains("AI"), "{rendered}");
        for target in [
            HitTarget::TopToggleAiDock,
            HitTarget::TopToggleSidebar,
            HitTarget::TopToggleBottomPanel,
            HitTarget::TopSplitEditor,
        ] {
            assert!(
                app.ui
                    .hits
                    .regions()
                    .iter()
                    .any(|region| region.target == target),
                "top bar hit region missing: {target:?}"
            );
        }
        assert!(!rendered.contains("No AI CLI running"));
        click_hit(&mut app, HitTarget::TopToggleAiDock);
        assert!(app.ui.layout_state.dock_visible);
        assert!(
            app.terminals.contains(terminal_id),
            "collapsing must not close PTY sessions"
        );
        assert_eq!(app.active_terminal, Some(terminal_id));
        let _ = render_text(&mut app, 140, 40);
        let layout = app.ui.last_layout.unwrap();
        assert!(layout.dock_visible());
        assert!(
            app.ui
                .hits
                .regions()
                .iter()
                .any(|region| { region.target == HitTarget::DockContent })
        );

        // Sidebar can also be restored from the top bar.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.sidebar_collapsed);
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::TopToggleSidebar);
        assert!(!app.ui.layout_state.sidebar_collapsed);
        let _ = render_text(&mut app, 140, 40);
        assert!(app.ui.last_layout.unwrap().sidebar.is_some());

        // Top menu opens with a click; clicking an item executes it.
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::View,
            },
        );
        assert!(app.top_menu.is_some());
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Toggle Sidebar"));
        let toggle_index = app
            .top_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .position(|item| item.label == "Toggle Sidebar")
            .expect("Toggle Sidebar in View menu");
        click_hit(
            &mut app,
            HitTarget::TopMenuItem {
                index: toggle_index,
            },
        );
        assert!(app.top_menu.is_none());
        assert!(app.ui.layout_state.sidebar_collapsed);

        // Keyboard navigation switches menus and Esc closes.
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::File,
            },
        );
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(app.top_menu.as_ref().unwrap().menu, TopMenu::Edit);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.top_menu.is_none());

        // Help -> About reports the app identity.
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::Help,
            },
        );
        let about_index = app
            .top_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .position(|item| item.label == "About Kurode")
            .expect("About entry in Help menu");
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::TopMenuItem { index: about_index });
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Kurode"))
        );

        // Top bar search opens Quick Open.
        let _ = render_text(&mut app, 140, 40);
        click_hit(&mut app, HitTarget::TopSearch);
        assert!(matches!(
            app.palette.as_ref().map(|palette| palette.mode),
            Some(PaletteMode::Files)
        ));
    }

    #[test]
    fn bottom_panel_tabs_and_top_bar_toggle_work() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        let _ = render_text(&mut app, 140, 40);

        // Top bar bottom-panel button opens the panel on the Problems tab.
        click_hit(&mut app, HitTarget::TopToggleBottomPanel);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Problems
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("Problems"), "{rendered}");
        assert!(rendered.contains("Output"), "{rendered}");
        assert!(rendered.contains("Terminal"), "{rendered}");
        assert!(app.ui.hits.regions().iter().any(|region| {
            region.target
                == HitTarget::BottomPanelTab {
                    tab: BottomPanelTab::Output,
                }
        }));

        // Output and Terminal are reserved tabs with placeholder content.
        click_hit(
            &mut app,
            HitTarget::BottomPanelTab {
                tab: BottomPanelTab::Output,
            },
        );
        assert_eq!(app.ui.layout_state.bottom_panel_tab, BottomPanelTab::Output);
        let rendered = render_text(&mut app, 140, 40);
        assert!(rendered.contains("No output yet"), "{rendered}");
        assert!(
            rendered.contains("Reserved for future tool output"),
            "{rendered}"
        );

        click_hit(
            &mut app,
            HitTarget::BottomPanelTab {
                tab: BottomPanelTab::Terminal,
            },
        );
        let rendered = render_text(&mut app, 140, 40);
        assert!(
            rendered.contains("reserved for a future milestone"),
            "{rendered}"
        );

        // Alt+E switches back to Problems while keeping the panel open.
        press(&mut app, KeyCode::Char('e'), KeyModifiers::ALT);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Problems
        );

        // Esc closes a focused panel; Ctrl+J toggles it closed and open.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.ui.layout_state.bottom_panel_open);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.bottom_panel_open);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(!app.ui.layout_state.bottom_panel_open);
    }

    #[test]
    fn syntax_failed_guard_aborts_and_retries_after_new_revision() {
        let temp = tempfile::tempdir().unwrap();
        let big_path = temp.path().join("big.rs");
        let big_source = "fn main() {\n    // filler\n}\n".repeat(3000);
        fs::write(&big_path, &big_source).unwrap();
        let (mut app, _term_rx, _search_rx, mut syntax_rx) =
            new_app_m3(temp.path(), Config::default(), (140, 40));
        app.open_file(&big_path);
        let key = kurode_review::normalize_path_key(&big_path);
        let language = SyntaxLanguage::Rust;
        let _ = render_text(&mut app, 140, 40);
        assert!(app.tabs[0].syntax.is_loading());
        assert_eq!(app.syntax_inflight.len(), 1);
        let first_rev = app.tabs[0].document.buffer().revision();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut first_event = None;
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                first_event = Some(event);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _first_event = first_event.expect("initial parse event");

        // Simulate a failed parse for the current revision: the next frame
        // must abort loading and skip sync_document entirely.
        app.syntax_failed.insert((key.clone(), first_rev, language));
        let _ = render_text(&mut app, 140, 40);
        assert!(!app.tabs[0].syntax.is_loading());
        assert!(!app.tabs[0].syntax.is_ready());
        assert!(
            syntax_rx.try_recv().is_err(),
            "failed revision must not spawn another parse"
        );

        // Editing advances the revision; old failed entries are pruned and a
        // fresh background parse is requested.
        app.syntax_failed
            .insert((key.clone(), first_rev.saturating_sub(1), language));
        app.tabs[0]
            .document
            .buffer_mut()
            .insert_text("// changed\n");
        let new_rev = app.tabs[0].document.buffer().revision();
        assert_ne!(new_rev, first_rev);
        let _ = render_text(&mut app, 140, 40);
        assert!(app.tabs[0].syntax.is_loading());
        assert!(
            app.syntax_failed.iter().all(|(_, rev, _)| *rev >= new_rev),
            "old failed revisions must be pruned: {:?}",
            app.syntax_failed
        );
        assert!(
            app.syntax_inflight
                .contains(&(key.clone(), new_rev, language))
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut fresh_event = None;
        while Instant::now() < deadline {
            if let Ok(event) = syntax_rx.try_recv() {
                fresh_event = Some(event);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fresh_event = fresh_event.expect("fresh parse event");
        app.handle_syntax_event(fresh_event);
        assert!(app.tabs[0].syntax.is_ready());
        assert!(app.syntax_inflight.is_empty());
        assert!(app.syntax_failed.is_empty());
    }

    #[test]
    fn bottom_panel_problems_focus_output_paste_scroll_and_esc() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        let notes = temp.path().join("notes.txt");
        app.open_file(&notes);
        for (line, message) in [(0, "first"), (1, "second")] {
            app.problem_items.push(ProblemItemState {
                path: notes.clone(),
                relative: "notes.txt".to_owned(),
                line,
                character: 0,
                severity: LspSeverity::Error,
                message: message.to_owned(),
                source: None,
            });
        }
        app.handle_action(Action::OpenFind);
        assert!(app.find.is_some());
        app.handle_action(Action::ToggleProblems);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Problems
        );
        assert!(app.problems_focused);
        assert_eq!(app.focus, Focus::Editor);
        assert!(app.find.is_none(), "opening Problems closes Find");
        let _ = render_text(&mut app, 140, 40);
        assert!(app.ui.last_cursor.is_none());

        // Paste while Problems is focused must not touch the editor behind it.
        let before = app.active_tab().unwrap().document.text();
        app.handle_crossterm_event(CrosstermEvent::Paste("blocked".to_owned()));
        assert_eq!(app.active_tab().unwrap().document.text(), before);

        // Wheel scroll adjusts problems_selected on the Problems tab.
        let layout = app.ui.last_layout.unwrap();
        let panel = layout.bottom_panel.unwrap();
        app.problems_selected = 0;
        send_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            panel.x + 2,
            panel.y + 2,
            KeyModifiers::NONE,
        );
        assert_eq!(app.problems_selected, 1);

        // Switching to Output clears problems_focused without stealing focus or
        // hiding the editor cursor.
        click_hit(
            &mut app,
            HitTarget::BottomPanelTab {
                tab: BottomPanelTab::Output,
            },
        );
        assert_eq!(app.ui.layout_state.bottom_panel_tab, BottomPanelTab::Output);
        assert!(!app.problems_focused);
        assert_eq!(app.focus, Focus::Editor);
        let _ = render_text(&mut app, 140, 40);
        assert!(app.ui.last_cursor.is_some());

        // Scroll on Output does not change the Problems selection.
        app.problems_selected = 0;
        let layout = app.ui.last_layout.unwrap();
        let panel = layout.bottom_panel.unwrap();
        send_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            panel.x + 2,
            panel.y + 2,
            KeyModifiers::NONE,
        );
        assert_eq!(app.problems_selected, 0);
        // Esc in Output tab (editor focus) does not close the panel.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.ui.layout_state.bottom_panel_open);

        // Terminal tab also does not steal focus from Explorer.
        app.set_focus(Focus::Explorer);
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::BottomPanelTab {
                tab: BottomPanelTab::Terminal,
            },
        );
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Terminal
        );
        assert_eq!(app.focus, Focus::Explorer);
        assert!(!app.problems_focused);

        // Clicking the Problems tab focuses the editor, closes Find and marks
        // the panel focused; clicking the panel body does the same.
        app.set_focus(Focus::Editor);
        app.handle_action(Action::OpenFind);
        assert!(app.find.is_some());
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::BottomPanelTab {
                tab: BottomPanelTab::Problems,
            },
        );
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Problems
        );
        assert!(app.problems_focused);
        assert_eq!(app.focus, Focus::Editor);
        assert!(app.find.is_none());
        app.problems_focused = false;
        click_hit(&mut app, HitTarget::ProblemsPanel);
        assert!(app.problems_focused);

        // Esc closes a focused Problems panel.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.ui.layout_state.bottom_panel_open);
        assert!(!app.problems_focused);
    }

    #[test]
    fn narrow_window_top_bar_ai_toggle_and_focus_failure_restore() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (20, 10));
        let _ = render_text(&mut app, 20, 10);
        let layout = app.ui.last_layout.unwrap();
        assert!(!layout.dock_visible(), "dock is not laid out when narrow");
        assert!(
            app.ui
                .hits
                .regions()
                .iter()
                .any(|region| region.target == HitTarget::TopToggleAiDock)
        );
        assert!(app.ui.layout_state.dock_visible);

        // The top bar reflects request state, so clicking AI collapses the
        // request instead of toggling an invisible layout state.
        click_hit(&mut app, HitTarget::TopToggleAiDock);
        assert!(!app.ui.layout_state.dock_visible);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("collapsed"))
        );
        let _ = render_text(&mut app, 20, 10);
        click_hit(&mut app, HitTarget::TopToggleAiDock);
        assert!(app.ui.layout_state.dock_visible);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("not shown"))
        );

        // Failed set_focus(AiDock) restores the layout state from before.
        app.ui.layout_state.set_dock_visible(false);
        app.ui.layout_state.dock_maximized = false;
        app.set_focus(Focus::AiDock);
        assert_eq!(app.focus, Focus::Editor);
        assert!(!app.ui.layout_state.dock_visible);
        assert!(!app.ui.layout_state.dock_maximized);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("larger window"))
        );
    }

    #[test]
    fn maximized_dock_bottom_panel_shortcuts_report_hidden_panel() {
        let temp = workspace_fixture();
        let mut config = shell_only_config();
        config.terminal.escape_hatches.push("Ctrl+J".to_owned());
        config.terminal.escape_hatches.push("Alt+E".to_owned());
        let (mut app, _rx) = new_app(temp.path(), config, (120, 30));
        app.open_file(temp.path().join("notes.txt"));
        press(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(app.ui.layout_state.dock_maximized);
        assert_eq!(app.focus, Focus::AiDock);

        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert!(!app.problems_focused);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("maximized")),
            "{:?}",
            app.toast
        );

        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(!app.ui.layout_state.bottom_panel_open);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::ALT);
        assert!(app.ui.layout_state.bottom_panel_open);
        assert_eq!(
            app.ui.layout_state.bottom_panel_tab,
            BottomPanelTab::Problems
        );
        assert!(!app.problems_focused);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("maximized")),
            "{:?}",
            app.toast
        );
    }

    #[test]
    fn custom_theme_key_is_used_for_active_selection_and_config_persistence() {
        let temp = workspace_fixture();
        let mut custom = BTreeMap::new();
        custom.insert(
            "ocean".to_owned(),
            kurode_config::ThemeSpec {
                name: "Ocean Blue".to_owned(),
                base: Some("tokyo-night".to_owned()),
                colors: BTreeMap::new(),
            },
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let (review_tx, _review_rx) = mpsc::unbounded_channel();
        let (search_tx, _search_rx) = mpsc::unbounded_channel();
        let (syntax_tx, _syntax_rx) = mpsc::unbounded_channel();
        let (lsp_tx, _lsp_rx) = mpsc::unbounded_channel();
        let channels = AppChannels {
            events: tx,
            review: review_tx,
            search: search_tx,
            syntax: syntax_tx,
            lsp: lsp_tx,
        };
        let mut app = App::new(
            temp.path().to_path_buf(),
            Config::default(),
            no_lsp_languages(),
            custom.clone(),
            default_test_config_dir(temp.path()),
            channels,
            (120, 30),
            Vec::new(),
        )
        .unwrap();
        app.open_theme_picker();
        let overlay = app.overlay.as_ref().unwrap();
        let ocean_id = overlay
            .items
            .iter()
            .find(|item| item.label == "Ocean Blue")
            .expect("custom theme item")
            .id;
        assert_eq!(overlay.items[ocean_id].hint, "custom");
        app.overlay.as_mut().unwrap().selected = ocean_id;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        assert_eq!(app.config.ui.theme, "ocean");
        assert_eq!(app.ui.theme.name, "Ocean Blue");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Ocean Blue"))
        );

        // Reopening selects and highlights the custom theme by key.
        app.open_theme_picker();
        let overlay = app.overlay.as_ref().unwrap();
        assert_eq!(overlay.selected, ocean_id);
        assert_eq!(overlay.items[ocean_id].icon, "●");
        assert!(overlay.items[ocean_id].hint.contains("active"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.ui.theme.name, "Ocean Blue");
        assert_eq!(app.config.ui.theme, "ocean");

        // The SetTheme command persists the key rather than the display name.
        app.apply_theme_by_id("Ocean");
        assert_eq!(app.config.ui.theme, "ocean");
        assert_eq!(app.ui.theme.name, "Ocean Blue");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Ocean Blue"))
        );

        // Restarting with the persisted config resolves the custom theme.
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (review_tx2, _review_rx2) = mpsc::unbounded_channel();
        let (search_tx2, _search_rx2) = mpsc::unbounded_channel();
        let (syntax_tx2, _syntax_rx2) = mpsc::unbounded_channel();
        let (lsp_tx2, _lsp_rx2) = mpsc::unbounded_channel();
        let channels2 = AppChannels {
            events: tx2,
            review: review_tx2,
            search: search_tx2,
            syntax: syntax_tx2,
            lsp: lsp_tx2,
        };
        let mut restarted = App::new(
            temp.path().to_path_buf(),
            app.config.clone(),
            no_lsp_languages(),
            custom,
            default_test_config_dir(temp.path()),
            channels2,
            (120, 30),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(restarted.ui.theme.name, "Ocean Blue");
        restarted.open_theme_picker();
        assert_eq!(restarted.overlay.as_ref().unwrap().selected, ocean_id);
    }

    #[test]
    fn stale_palette_and_search_paths_do_not_move_current_cursor() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        let notes = temp.path().join("notes.txt");
        app.open_file(&notes);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 5), false);
        app.handle_action(Action::OpenFind);
        assert!(app.find.is_some());
        let missing = temp.path().join("missing.rs");
        app.execute_palette_action(PaletteAction::OpenFile {
            path: missing.clone(),
            line: Some(3),
        });
        assert_eq!(
            app.active_tab().unwrap().document.path(),
            Some(notes.as_path())
        );
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(0, 5)
        );
        assert!(app.find.is_some(), "failed open must not close Find");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Failed to open"))
        );

        app.global_search = Some(GlobalSearchState {
            query: "needle".to_owned(),
            regex: false,
            case_sensitive: false,
            results: vec![kurode_search::FileSearchResult {
                relative_path: "gone.rs".to_owned(),
                path: missing,
                matches: vec![kurode_search::SearchMatch {
                    line: 0,
                    column: 0,
                    length: 6,
                    line_text: "needle".to_owned(),
                }],
            }],
            selected_match: 0,
            request_id: 1,
            handle: None,
            loading: false,
            status: String::new(),
            error: None,
            truncated: false,
            completed: true,
        });
        app.open_selected_search_result();
        assert!(app.global_search.is_none());
        assert_eq!(
            app.active_tab().unwrap().document.path(),
            Some(notes.as_path())
        );
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(0, 5)
        );
        assert!(app.find.is_some(), "failed search open must not close Find");

        // A successful palette open still jumps to the requested line.
        app.execute_palette_action(PaletteAction::OpenFile {
            path: notes.clone(),
            line: Some(1),
        });
        assert!(app.find.is_none());
        assert_eq!(
            app.active_tab().unwrap().document.cursor(),
            Position::new(0, 0)
        );
    }

    #[test]
    fn completion_ctrl_clipboard_fallback_and_palette_rename_paste() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        let notes = temp.path().join("notes.txt");
        app.open_file(&notes);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 0), false);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 5), true);
        let path_key = kurode_review::normalize_path_key(&notes);
        let completion = || CompletionState {
            path_key: path_key.clone(),
            items: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            filter: String::new(),
        };
        app.completion = Some(completion());
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.clipboard_cache, "hello");
        assert!(app.completion.is_none());

        app.clipboard_read_override = Some(Ok("XYZ".to_owned()));
        app.completion = Some(completion());
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 0), false);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert!(app.completion.is_none());
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .text()
                .starts_with("XYZhello world\n"),
            "{}",
            app.active_tab().unwrap().document.text()
        );

        app.completion = Some(completion());
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 0), false);
        app.tabs[0]
            .document
            .buffer_mut()
            .set_cursor(Position::new(0, 3), true);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert!(app.completion.is_none());
        assert_eq!(app.clipboard_cache, "XYZ");
        assert!(
            app.active_tab()
                .unwrap()
                .document
                .text()
                .starts_with("hello world\n")
        );

        // Palette Ctrl+V appends sanitized single-line clipboard text.
        app.clipboard_read_override = Some(Ok("one\r\ntwo".to_owned()));
        app.handle_action(Action::OpenCommandPalette);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(app.palette.as_ref().unwrap().query, "one two");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.palette.is_none());

        // Rename Ctrl+V clears select-all and appends sanitized text.
        app.rename_prompt = Some(RenameState {
            path_key,
            path: notes,
            lsp_position: LspPosition {
                line: 0,
                character: 0,
            },
            original: "old".to_owned(),
            input: "old".to_owned(),
            select_all: true,
            prepare_request: None,
        });
        app.set_focus(Focus::Editor);
        app.clipboard_read_override = Some(Ok("new\r\nname".to_owned()));
        press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        let rename = app.rename_prompt.as_ref().unwrap();
        assert_eq!(rename.input, "new name");
        assert!(!rename.select_all);
    }

    #[test]
    fn top_menu_keyboard_wrap_and_mouse_ignore_up_drag_and_close() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), shell_only_config(), (140, 40));
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::Help,
            },
        );
        assert_eq!(app.top_menu.as_ref().unwrap().menu, TopMenu::Help);
        let menu_rect = app
            .ui
            .hits
            .regions()
            .iter()
            .find(|region| matches!(region.target, HitTarget::TopMenu { .. }))
            .unwrap()
            .rect;
        send_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            menu_rect.x + 1,
            menu_rect.y,
            KeyModifiers::NONE,
        );
        assert!(app.top_menu.is_some(), "Up must not close the top menu");
        send_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            menu_rect.x + 1,
            menu_rect.y,
            KeyModifiers::NONE,
        );
        assert!(app.top_menu.is_some(), "Drag must not close the top menu");

        let count = app.top_menu.as_ref().unwrap().items.len();
        assert_eq!(count, 3);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.top_menu.as_ref().unwrap().selected, count - 1);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.top_menu.as_ref().unwrap().selected, 0);
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(app.top_menu.as_ref().unwrap().menu, TopMenu::File);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.top_menu.as_ref().unwrap().menu, TopMenu::Help);

        // Mouse switching between menus while the menu is open.
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::View,
            },
        );
        assert_eq!(app.top_menu.as_ref().unwrap().menu, TopMenu::View);
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::File,
            },
        );
        assert_eq!(app.top_menu.as_ref().unwrap().menu, TopMenu::File);

        // Clicking outside closes the menu.
        let layout = app.ui.last_layout.unwrap();
        send_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            layout.editor_content.x + 1,
            layout.editor_content.y + 1,
            KeyModifiers::NONE,
        );
        assert!(app.top_menu.is_none());

        // Wheel events close; Enter executes the selected item.
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::Help,
            },
        );
        send_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            menu_rect.x + 1,
            menu_rect.y,
            KeyModifiers::NONE,
        );
        assert!(app.top_menu.is_none());
        let _ = render_text(&mut app, 140, 40);
        click_hit(
            &mut app,
            HitTarget::TopMenu {
                menu: TopMenu::Help,
            },
        );
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.top_menu.is_none());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Kurode"))
        );
    }

    #[test]
    fn quick_open_ignores_stale_file_index_generations() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (120, 30));
        app.open_quick_open();
        assert!(app.palette.is_some());
        assert!(app.file_index_requested);
        let first_id = app.file_index_request_id;
        assert!(first_id > 0);
        let index = Arc::new(FileIndex::scan(temp.path()));
        app.handle_search_event(SearchEvent::FileIndexReady {
            id: first_id + 99,
            index: Arc::clone(&index),
        });
        assert!(app.file_index.is_none());
        assert!(app.file_index_requested);
        assert!(
            app.palette
                .as_ref()
                .unwrap()
                .status
                .as_deref()
                .unwrap_or_default()
                .contains("Scanning")
        );
        app.handle_search_event(SearchEvent::FileIndexReady {
            id: first_id,
            index: Arc::clone(&index),
        });
        assert!(app.file_index.is_some());
        assert!(!app.file_index_requested);

        app.handle_review_event(ReviewEvent::FilesChanged(vec![
            temp.path().join("notes.txt"),
        ]));
        assert!(app.file_index.is_none());
        assert!(app.file_index_requested);
        let second_id = app.file_index_request_id;
        assert!(second_id > first_id);
        app.handle_search_event(SearchEvent::FileIndexReady {
            id: first_id,
            index: Arc::clone(&index),
        });
        assert!(
            app.file_index.is_none(),
            "old generation must not overwrite the new request"
        );
        app.handle_search_event(SearchEvent::FileIndexReady {
            id: second_id,
            index,
        });
        assert!(app.file_index.is_some());
        assert!(!app.file_index_requested);
    }

    #[test]
    fn top_menu_closes_when_dropdown_cannot_render() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        app.open_top_menu(TopMenu::File);
        assert!(app.top_menu.is_some());
        let _ = render_text(&mut app, 7, 10);
        assert!(app.top_menu.is_none(), "menu cannot render when width < 8");
        app.open_top_menu(TopMenu::File);
        let _ = render_text(&mut app, 140, 3);
        assert!(app.top_menu.is_none(), "menu cannot render when height < 4");
        app.open_top_menu(TopMenu::File);
        let _ = render_text(&mut app, 140, 40);
        assert!(app.top_menu.is_some());
    }

    #[test]
    fn status_bar_keeps_active_session_when_dock_is_collapsed() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), shell_only_config(), (140, 40));
        app.start_default_terminal();
        assert!(app.active_terminal.is_some());
        let rendered = render_text(&mut app, 140, 40);
        let status_before = rendered.lines().last().unwrap_or_default();
        assert!(status_before.contains("Shell"), "{rendered}");
        assert!(
            status_before.contains('○')
                || status_before.contains('●')
                || status_before.contains('◆'),
            "{rendered}"
        );
        press(
            &mut app,
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(!app.ui.layout_state.dock_visible);
        assert_eq!(app.focus, Focus::Editor);
        let rendered = render_text(&mut app, 140, 40);
        let status_after = rendered.lines().last().unwrap_or_default();
        assert!(
            status_after.contains("Shell"),
            "status bar must keep the active session name: {rendered}"
        );
        assert!(!status_after.contains("AI: none"), "{rendered}");
        assert!(
            status_after.contains('○') || status_after.contains('●') || status_after.contains('◆'),
            "{rendered}"
        );
    }

    #[test]
    fn narrow_split_falls_back_to_primary_group_for_input_and_render() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a.rs"), "alpha\n").unwrap();
        let (mut app, _rx) = new_app(root, Config::default(), (160, 48));
        app.open_file(root.join("a.rs"));
        press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
        assert_eq!(app.active_group_index(), 1);
        assert_eq!(app.secondary_tabs.len(), 1);

        app.viewport = (4, 10);
        let layout = app.current_layout();
        assert!(
            layout.secondary_editor.is_none(),
            "narrow layout must fall back to a single editor pane"
        );
        assert_eq!(
            app.active_group_index(),
            0,
            "input must target the visible primary group when the split collapses"
        );

        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.tabs[0].document.text(), "xalpha\n");
        assert_eq!(
            app.secondary_tabs[0].document.text(),
            "xalpha\n",
            "peer tab mirrors the visible primary edit"
        );
    }
    #[test]
    fn review_refresh_errors_surface_as_warning_toast() {
        let temp = workspace_fixture();
        let (mut app, _rx) = new_app(temp.path(), Config::default(), (140, 40));
        let path = temp.path().join("notes.txt");
        app.open_file(&path);
        assert!(app.review.file_review(&path).is_some());
        fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();
        app.handle_review_event(ReviewEvent::FilesChanged(vec![path.clone()]));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.message.contains("Review refresh warning")),
            "temporary review read errors must surface as a warning toast"
        );
        assert!(
            app.review.file_review(&path).is_some(),
            "the existing baseline review snapshot must be preserved"
        );
    }
}
