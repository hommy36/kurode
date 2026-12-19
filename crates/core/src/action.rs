//! Shared actions and domain events for Kurode's unified input/render bus.

use std::path::PathBuf;

/// Keyboard focus owner. Mouse clicks update focus directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Focus {
    Explorer,
    Editor,
    AiDock,
}

impl Focus {
    pub const ALL: [Focus; 3] = [Focus::Explorer, Focus::Editor, Focus::AiDock];

    /// Spatial focus movement used by `Alt+Arrow` escape hatches.
    pub fn moved(self, direction: Direction, dock_bottom: bool) -> Self {
        match (self, direction, dock_bottom) {
            (Focus::Explorer, Direction::Right, _) => Focus::Editor,
            (Focus::Editor, Direction::Left, _) => Focus::Explorer,
            (Focus::Editor, Direction::Right, false) => Focus::AiDock,
            (Focus::Editor, Direction::Down, true) => Focus::AiDock,
            (Focus::AiDock, Direction::Left, false) => Focus::Editor,
            (Focus::AiDock, Direction::Up, true) => Focus::Editor,
            (focus, _, _) => focus,
        }
    }
}

/// Directional input used by focus movement, cursor movement and overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub const fn delta(self) -> i32 {
        match self {
            Self::Left | Self::Up => -1,
            Self::Right | Self::Down => 1,
        }
    }

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// Severity of a status/toast message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToastLevel {
    Info,
    Warn,
    Error,
}

/// Every semantic command the M1 application can execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Quit,
    Save,
    Undo,
    Redo,
    Focus(Focus),
    FocusDirection(Direction),
    ToggleSidebar,
    FocusDock,
    ToggleDockVisible,
    ToggleDockMaximize,
    SetSidebarPercent(u16),
    SetAiDockPercent(u16),

    ExplorerMove(i32),
    ExplorerActivate,
    ExplorerCollapse,
    ExplorerExpand,

    TabNext,
    TabPrevious,
    TabSelect(usize),
    TabClose,

    CursorMove(Direction, bool),
    CursorWord(Direction, bool),
    CursorHome(bool),
    CursorEnd(bool),
    CursorDocumentStart(bool),
    CursorDocumentEnd(bool),
    CursorPage(i32, bool),
    InsertText(String),
    Newline,
    Backspace,
    Delete,
    Indent,
    Outdent,
    SelectAll,

    NewTerminalPicker,
    TerminalSelectPreset(usize),
    TerminalInput(Vec<u8>),
    TerminalPaste(String),
    TerminalScroll(i32),
    TerminalNextTab,
    TerminalPreviousTab,
    TerminalSelectTab(u64),
    TerminalCloseTab,

    OverlayMove(i32),
    OverlayConfirm,
    OverlayCancel,
    OpenThemePicker,

    InjectContext,
    ToggleReviewMode,
    ReviewAcceptHunk,
    ReviewRejectHunk,
    ReviewPreviousHunk,
    ReviewNextHunk,
    ReviewAcceptAll,
    ReviewRejectAll,
    ReviewOpenDiff,
    ReviewCloseDiff,
    ReviewToggleDiffStyle,
    ReviewResetBaseline,
    ConflictReload,
    ConflictOpenDiff,
    ConflictKeepMine,

    OpenCommandPalette,
    OpenQuickOpen,
    OpenGlobalSearch,
    OpenFind,
    OpenReplace,
    FindNext,
    FindPrevious,
    FindClose,
    FindReplaceOne,
    FindReplaceAll,
    FindToggleCase,
    FindToggleRegex,
    SplitEditorVertical,
    SplitEditorHorizontal,
    CloseEditorSplit,
    ToggleLineNumbers,
    SetTheme(String),
    ToggleProblems,
    ToggleBottomPanel,
    GoToDefinition,
    GoToDeclaration,
    GoToImplementation,
    GoToTypeDefinition,
    ShowDocumentSymbols,
    OpenWorkspaceSymbols,
    FindReferences,
    FormatDocument,
    FormatSelection,
    ShowHover,
    NavigateBack,
    NavigateForward,
    ReloadPlugins,
    TrustWorkspacePlugins,
    RestartLsp,
    TriggerCompletion,
    TriggerSignatureHelp,
    RenameSymbol,
    ShowCodeActions,
}

/// Domain notifications emitted by the application. Later milestones attach the
/// review/LSP/plugin engines to the same event vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    FocusChanged(Focus),
    LayoutChanged,
    DocumentOpened { path: PathBuf },
    DocumentSaved { path: Option<PathBuf> },
    DocumentClosed { path: Option<PathBuf> },
    TerminalSpawned { id: u64, name: String },
    TerminalExited { id: u64, code: Option<u32> },
    Toast { level: ToastLevel, message: String },
    ExitRequested,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_focus_follows_dock_edge() {
        assert_eq!(Focus::Editor.moved(Direction::Right, false), Focus::AiDock);
        assert_eq!(Focus::Editor.moved(Direction::Right, true), Focus::Editor);
        assert_eq!(Focus::Editor.moved(Direction::Down, true), Focus::AiDock);
        assert_eq!(Focus::AiDock.moved(Direction::Up, true), Focus::Editor);
        assert_eq!(Focus::AiDock.moved(Direction::Left, false), Focus::Editor);
        assert_eq!(
            Focus::Explorer.moved(Direction::Left, false),
            Focus::Explorer
        );
    }
}
