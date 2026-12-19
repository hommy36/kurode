//! Semantic 24-bit TrueColor themes and custom theme-file resolution.

use std::collections::BTreeMap;

use kurode_config::ThemeSpec;
use ratatui::style::Color;
use thiserror::Error;

use kurode_term::{RgbColor, TermPalette};

/// Default built-in theme name.
pub const TOKYO_NIGHT: &str = "tokyo-night";
/// Warm low-glare alternative built into the binary.
pub const CATPPUCCIN_MOCHA: &str = "catppuccin-mocha";
pub const KANAGAWA_WAVE: &str = "kanagawa-wave";
pub const VSCODE_DARK_PLUS: &str = "vscode-dark-plus";
pub const GRUVBOX_DARK: &str = "gruvbox-dark";
pub const NORD: &str = "nord";
pub const ROSE_PINE: &str = "rose-pine";
pub const CATPPUCCIN_LATTE: &str = "catppuccin-latte";
pub const OBSIDIAN: &str = "obsidian";
pub const TRANSPARENT: &str = "transparent";

/// Neutral fallback RGB for `"reset"` terminal background tokens. `TermPalette`
/// carries concrete RGB values only, so the renderer keeps using `Color::Reset`
/// for default-background cells whenever `transparent_background` is set.
const DEFAULT_TERMINAL_BG: RgbColor = RgbColor::new(0x0c, 0x0c, 0x0c);
/// Neutral fallback RGB for `"reset"` terminal foreground/cursor tokens.
const DEFAULT_TERMINAL_FG: RgbColor = RgbColor::new(0xc0, 0xc0, 0xc0);

/// Minimum WCAG AA contrast ratio for secondary/muted text on a background.
const MIN_TEXT_CONTRAST: f32 = 4.5;
/// Shared luminance threshold above which a background is treated as light.
const LIGHT_BACKGROUND_THRESHOLD: f32 = 0.5;
/// Number of RGB blend steps used to approach an accessible muted color.
const MUTED_BLEND_STEPS: u32 = 64;

/// Metadata for a built-in theme shown in the Theme Picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinThemeInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub is_light: bool,
}

/// Ordered list of all 10 built-in themes.
pub const BUILTIN_THEMES: &[BuiltinThemeInfo] = &[
    BuiltinThemeInfo {
        id: TOKYO_NIGHT,
        label: "Tokyo Night",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: CATPPUCCIN_MOCHA,
        label: "Catppuccin Mocha",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: KANAGAWA_WAVE,
        label: "Kanagawa Wave",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: VSCODE_DARK_PLUS,
        label: "VSCode Dark+",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: GRUVBOX_DARK,
        label: "Gruvbox Dark",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: NORD,
        label: "Nord",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: ROSE_PINE,
        label: "Rosé Pine",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: CATPPUCCIN_LATTE,
        label: "Catppuccin Latte",
        is_light: true,
    },
    BuiltinThemeInfo {
        id: OBSIDIAN,
        label: "Obsidian",
        is_light: false,
    },
    BuiltinThemeInfo {
        id: TRANSPARENT,
        label: "Transparent",
        is_light: false,
    },
];

/// Error resolving a theme and its custom overrides.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ThemeError {
    #[error("unknown theme '{0}'")]
    UnknownTheme(String),
    #[error("theme inheritance cycle detected at '{0}'")]
    Cycle(String),
    #[error("theme '{theme}' contains unknown token '{token}'")]
    UnknownToken { theme: String, token: String },
    #[error("theme '{theme}' token '{token}' has invalid color '{value}'")]
    InvalidColor {
        theme: String,
        token: String,
        value: String,
    },
}

/// Complete semantic color palette consumed by the renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub bg_editor: Color,
    pub bg_sidebar: Color,
    pub bg_panel: Color,
    pub bg_status: Color,
    pub bg_activity: Color,
    pub bg_tab_active: Color,
    pub bg_tab_inactive: Color,
    pub bg_selection: Color,
    pub bg_hover: Color,
    pub fg_primary: Color,
    pub fg_muted: Color,
    pub fg_bright: Color,
    pub fg_accent: Color,
    pub border_normal: Color,
    pub border_focused: Color,
    pub diff_added_bg: Color,
    pub diff_added_fg: Color,
    pub diff_removed_bg: Color,
    pub diff_removed_fg: Color,
    pub diag_error: Color,
    pub diag_warning: Color,
    pub diag_info: Color,
    pub diag_hint: Color,
    pub accent_blue: Color,
    pub accent_purple: Color,
    pub accent_green: Color,
    pub accent_amber: Color,
    pub accent_red: Color,
    pub accent_cyan: Color,
    pub syn_keyword: Color,
    pub syn_string: Color,
    pub syn_comment: Color,
    pub syn_type: Color,
    pub syn_function: Color,
    pub syn_number: Color,
    pub syn_operator: Color,
    pub syn_constant: Color,
    pub syn_property: Color,
    pub syn_variable: Color,
    pub syn_attribute: Color,
    pub syn_heading: Color,
    pub terminal: TermPalette,
    /// When true, main pane backgrounds are transparent (`Color::Reset`) and
    /// the terminal's default background is used for the PTY dock as well.
    pub transparent_background: bool,
    /// True when `term.background` was explicitly configured as `"reset"`.
    pub terminal_background_reset: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self::tokyo_night()
    }
}

impl Theme {
    /// Built-in Tokyo Night theme (the default).
    pub fn tokyo_night() -> Self {
        Self {
            name: TOKYO_NIGHT.to_owned(),
            bg_editor: rgb(0x1a, 0x1b, 0x26),
            bg_sidebar: rgb(0x16, 0x16, 0x1e),
            bg_panel: rgb(0x16, 0x16, 0x1e),
            bg_status: rgb(0x16, 0x16, 0x1e),
            bg_activity: rgb(0x16, 0x16, 0x1e),
            bg_tab_active: rgb(0x1a, 0x1b, 0x26),
            bg_tab_inactive: rgb(0x16, 0x16, 0x1e),
            bg_selection: rgb(0x28, 0x34, 0x57),
            bg_hover: rgb(0x1f, 0x23, 0x35),
            fg_primary: rgb(0xc0, 0xca, 0xf5),
            fg_muted: rgb(0x6c, 0x73, 0x93),
            fg_bright: rgb(0xff, 0xff, 0xff),
            fg_accent: rgb(0x7a, 0xa2, 0xf7),
            border_normal: rgb(0x29, 0x2e, 0x42),
            border_focused: rgb(0x3d, 0x59, 0xa1),
            diff_added_bg: rgb(0x1f, 0x2d, 0x28),
            diff_added_fg: rgb(0x9e, 0xce, 0x6a),
            diff_removed_bg: rgb(0x2d, 0x1f, 0x26),
            diff_removed_fg: rgb(0xf7, 0x76, 0x8e),
            diag_error: rgb(0xf7, 0x76, 0x8e),
            diag_warning: rgb(0xe0, 0xaf, 0x68),
            diag_info: rgb(0x7a, 0xa2, 0xf7),
            diag_hint: rgb(0x7d, 0xcf, 0xff),
            accent_blue: rgb(0x7a, 0xa2, 0xf7),
            accent_purple: rgb(0xbb, 0x9a, 0xf7),
            accent_green: rgb(0x9e, 0xce, 0x6a),
            accent_amber: rgb(0xe0, 0xaf, 0x68),
            accent_red: rgb(0xf7, 0x76, 0x8e),
            accent_cyan: rgb(0x7d, 0xcf, 0xff),
            syn_keyword: rgb(0xbb, 0x9a, 0xf7),
            syn_string: rgb(0x9e, 0xce, 0x6a),
            syn_comment: rgb(0x7d, 0x86, 0xad),
            syn_type: rgb(0x2a, 0xc3, 0xde),
            syn_function: rgb(0x7a, 0xa2, 0xf7),
            syn_number: rgb(0xff, 0x9e, 0x64),
            syn_operator: rgb(0x89, 0xdd, 0xff),
            syn_constant: rgb(0xff, 0x75, 0x7f),
            syn_property: rgb(0x73, 0xda, 0xca),
            syn_variable: rgb(0xc0, 0xca, 0xf5),
            syn_attribute: rgb(0xe0, 0xaf, 0x68),
            syn_heading: rgb(0x7a, 0xa2, 0xf7),
            terminal: TermPalette::default(),
            transparent_background: false,
            terminal_background_reset: false,
        }
    }

    /// Warm, low-fatigue Catppuccin Mocha variant.
    pub fn catppuccin_mocha() -> Self {
        Self::from_overrides(
            CATPPUCCIN_MOCHA,
            &[
                ("bg.editor", "#1e1e2e"),
                ("bg.sidebar", "#181825"),
                ("bg.panel", "#181825"),
                ("bg.status", "#11111b"),
                ("bg.activity", "#11111b"),
                ("bg.tab_active", "#1e1e2e"),
                ("bg.tab_inactive", "#181825"),
                ("bg.selection", "#45475a"),
                ("bg.hover", "#313244"),
                ("fg.primary", "#cdd6f4"),
                ("fg.muted", "#7f849c"),
                ("fg.bright", "#f5e0dc"),
                ("fg.accent", "#89b4fa"),
                ("border.normal", "#313244"),
                ("border.focused", "#89b4fa"),
                ("diff.added_bg", "#1f3329"),
                ("diff.added_fg", "#a6e3a1"),
                ("diff.removed_bg", "#3a2230"),
                ("diff.removed_fg", "#f38ba8"),
                ("diag.error", "#f38ba8"),
                ("diag.warning", "#f9e2af"),
                ("diag.info", "#89b4fa"),
                ("diag.hint", "#94e2d5"),
                ("accent.blue", "#89b4fa"),
                ("accent.purple", "#cba6f7"),
                ("accent.green", "#a6e3a1"),
                ("accent.amber", "#fab387"),
                ("accent.red", "#f38ba8"),
                ("accent.cyan", "#94e2d5"),
                ("term.foreground", "#cdd6f4"),
                ("term.background", "#1e1e2e"),
                ("term.cursor", "#f5e0dc"),
                ("term.ansi.0", "#45475a"),
                ("term.ansi.1", "#f38ba8"),
                ("term.ansi.2", "#a6e3a1"),
                ("term.ansi.3", "#f9e2af"),
                ("term.ansi.4", "#89b4fa"),
                ("term.ansi.5", "#f5c2e7"),
                ("term.ansi.6", "#94e2d5"),
                ("term.ansi.7", "#bac2de"),
                ("term.ansi.8", "#585b70"),
                ("term.ansi.9", "#f38ba8"),
                ("term.ansi.10", "#a6e3a1"),
                ("term.ansi.11", "#f9e2af"),
                ("term.ansi.12", "#89b4fa"),
                ("term.ansi.13", "#f5c2e7"),
                ("term.ansi.14", "#94e2d5"),
                ("term.ansi.15", "#a6adc8"),
            ],
        )
    }

    /// Japanese ukiyo-e indigo & warm ink palette.
    pub fn kanagawa_wave() -> Self {
        Self::from_overrides(
            KANAGAWA_WAVE,
            &[
                ("bg.editor", "#1f1f28"),
                ("bg.sidebar", "#16161d"),
                ("bg.panel", "#16161d"),
                ("bg.status", "#16161d"),
                ("bg.activity", "#16161d"),
                ("bg.tab_active", "#1f1f28"),
                ("bg.tab_inactive", "#16161d"),
                ("bg.selection", "#2d4f67"),
                ("bg.hover", "#2a2a37"),
                ("fg.primary", "#dcd7ba"),
                ("fg.muted", "#727169"),
                ("fg.bright", "#f2ecbc"),
                ("fg.accent", "#7e9cd8"),
                ("border.normal", "#363646"),
                ("border.focused", "#7e9cd8"),
                ("diff.added_bg", "#2b3328"),
                ("diff.added_fg", "#76946a"),
                ("diff.removed_bg", "#43242b"),
                ("diff.removed_fg", "#c34043"),
                ("diag.error", "#e82424"),
                ("diag.warning", "#ff9e3b"),
                ("diag.info", "#658594"),
                ("diag.hint", "#6a9589"),
                ("accent.blue", "#7e9cd8"),
                ("accent.purple", "#957fb8"),
                ("accent.green", "#98bb6c"),
                ("accent.amber", "#e6c384"),
                ("accent.red", "#e46876"),
                ("accent.cyan", "#7aa89f"),
                ("term.foreground", "#dcd7ba"),
                ("term.background", "#1f1f28"),
                ("term.cursor", "#c8c093"),
                ("term.ansi.0", "#090618"),
                ("term.ansi.1", "#c34043"),
                ("term.ansi.2", "#76946a"),
                ("term.ansi.3", "#c0a36e"),
                ("term.ansi.4", "#7e9cd8"),
                ("term.ansi.5", "#957fb8"),
                ("term.ansi.6", "#6a9589"),
                ("term.ansi.7", "#c8c093"),
                ("term.ansi.8", "#727169"),
                ("term.ansi.9", "#e82424"),
                ("term.ansi.10", "#98bb6c"),
                ("term.ansi.11", "#e6c384"),
                ("term.ansi.12", "#7fb4ca"),
                ("term.ansi.13", "#938aa9"),
                ("term.ansi.14", "#7aa89f"),
                ("term.ansi.15", "#dcd7ba"),
            ],
        )
    }

    /// Classic VSCode Dark+ palette for zero-friction familiarity.
    pub fn vscode_dark_plus() -> Self {
        Self::from_overrides(
            VSCODE_DARK_PLUS,
            &[
                ("bg.editor", "#1e1e1e"),
                ("bg.sidebar", "#252526"),
                ("bg.panel", "#1e1e1e"),
                ("bg.status", "#181818"),
                ("bg.activity", "#181818"),
                ("bg.tab_active", "#1e1e1e"),
                ("bg.tab_inactive", "#2d2d2d"),
                ("bg.selection", "#264f78"),
                ("bg.hover", "#2a2d2e"),
                ("fg.primary", "#d4d4d4"),
                ("fg.muted", "#858585"),
                ("fg.bright", "#ffffff"),
                ("fg.accent", "#3794ff"),
                ("border.normal", "#3c3c3c"),
                ("border.focused", "#007acc"),
                ("diff.added_bg", "#203424"),
                ("diff.added_fg", "#81b88b"),
                ("diff.removed_bg", "#3b1d20"),
                ("diff.removed_fg", "#f14c4c"),
                ("diag.error", "#f14c4c"),
                ("diag.warning", "#cca700"),
                ("diag.info", "#3794ff"),
                ("diag.hint", "#4ec9b0"),
                ("accent.blue", "#569cd6"),
                ("accent.purple", "#c586c0"),
                ("accent.green", "#6a9955"),
                ("accent.amber", "#dcdcaa"),
                ("accent.red", "#f44747"),
                ("accent.cyan", "#4ec9b0"),
                ("term.foreground", "#cccccc"),
                ("term.background", "#1e1e1e"),
                ("term.cursor", "#aeafad"),
                ("term.ansi.0", "#000000"),
                ("term.ansi.1", "#cd3131"),
                ("term.ansi.2", "#0dbc79"),
                ("term.ansi.3", "#e5e510"),
                ("term.ansi.4", "#2472c8"),
                ("term.ansi.5", "#bc3fbc"),
                ("term.ansi.6", "#11a8cd"),
                ("term.ansi.7", "#e5e5e5"),
                ("term.ansi.8", "#666666"),
                ("term.ansi.9", "#f14c4c"),
                ("term.ansi.10", "#23d18b"),
                ("term.ansi.11", "#f5f543"),
                ("term.ansi.12", "#3b8eea"),
                ("term.ansi.13", "#d670d6"),
                ("term.ansi.14", "#29b8db"),
                ("term.ansi.15", "#ffffff"),
            ],
        )
    }

    /// Retro warm-brown Gruvbox Dark palette.
    pub fn gruvbox_dark() -> Self {
        Self::from_overrides(
            GRUVBOX_DARK,
            &[
                ("bg.editor", "#282828"),
                ("bg.sidebar", "#1d2021"),
                ("bg.panel", "#1d2021"),
                ("bg.status", "#1d2021"),
                ("bg.activity", "#1d2021"),
                ("bg.tab_active", "#282828"),
                ("bg.tab_inactive", "#1d2021"),
                ("bg.selection", "#504945"),
                ("bg.hover", "#3c3836"),
                ("fg.primary", "#ebdbb2"),
                ("fg.muted", "#928374"),
                ("fg.bright", "#fbf1c7"),
                ("fg.accent", "#fabd2f"),
                ("border.normal", "#3c3836"),
                ("border.focused", "#fabd2f"),
                ("diff.added_bg", "#2d3b27"),
                ("diff.added_fg", "#b8bb26"),
                ("diff.removed_bg", "#3c2322"),
                ("diff.removed_fg", "#fb4934"),
                ("diag.error", "#fb4934"),
                ("diag.warning", "#fabd2f"),
                ("diag.info", "#83a598"),
                ("diag.hint", "#8ec07c"),
                ("accent.blue", "#83a598"),
                ("accent.purple", "#d3869b"),
                ("accent.green", "#b8bb26"),
                ("accent.amber", "#fabd2f"),
                ("accent.red", "#fb4934"),
                ("accent.cyan", "#8ec07c"),
                ("term.foreground", "#ebdbb2"),
                ("term.background", "#282828"),
                ("term.cursor", "#ebdbb2"),
                ("term.ansi.0", "#282828"),
                ("term.ansi.1", "#cc241d"),
                ("term.ansi.2", "#98971a"),
                ("term.ansi.3", "#d79921"),
                ("term.ansi.4", "#458588"),
                ("term.ansi.5", "#b16286"),
                ("term.ansi.6", "#689d6a"),
                ("term.ansi.7", "#a89984"),
                ("term.ansi.8", "#928374"),
                ("term.ansi.9", "#fb4934"),
                ("term.ansi.10", "#b8bb26"),
                ("term.ansi.11", "#fabd2f"),
                ("term.ansi.12", "#83a598"),
                ("term.ansi.13", "#d3869b"),
                ("term.ansi.14", "#8ec07c"),
                ("term.ansi.15", "#fbf1c7"),
            ],
        )
    }

    /// Arctic, north-bluish minimal Nord palette.
    pub fn nord() -> Self {
        Self::from_overrides(
            NORD,
            &[
                ("bg.editor", "#2e3440"),
                ("bg.sidebar", "#272c36"),
                ("bg.panel", "#272c36"),
                ("bg.status", "#242933"),
                ("bg.activity", "#242933"),
                ("bg.tab_active", "#2e3440"),
                ("bg.tab_inactive", "#272c36"),
                ("bg.selection", "#434c5e"),
                ("bg.hover", "#3b4252"),
                ("fg.primary", "#eceff4"),
                ("fg.muted", "#7b88a1"),
                ("fg.bright", "#ffffff"),
                ("fg.accent", "#88c0d0"),
                ("border.normal", "#3b4252"),
                ("border.focused", "#88c0d0"),
                ("diff.added_bg", "#2d3b36"),
                ("diff.added_fg", "#a3be8c"),
                ("diff.removed_bg", "#3e2d35"),
                ("diff.removed_fg", "#bf616a"),
                ("diag.error", "#bf616a"),
                ("diag.warning", "#ebcb8b"),
                ("diag.info", "#81a1c1"),
                ("diag.hint", "#88c0d0"),
                ("accent.blue", "#81a1c1"),
                ("accent.purple", "#b48ead"),
                ("accent.green", "#a3be8c"),
                ("accent.amber", "#ebcb8b"),
                ("accent.red", "#bf616a"),
                ("accent.cyan", "#88c0d0"),
                ("term.foreground", "#d8dee9"),
                ("term.background", "#2e3440"),
                ("term.cursor", "#d8dee9"),
                ("term.ansi.0", "#3b4252"),
                ("term.ansi.1", "#bf616a"),
                ("term.ansi.2", "#a3be8c"),
                ("term.ansi.3", "#ebcb8b"),
                ("term.ansi.4", "#81a1c1"),
                ("term.ansi.5", "#b48ead"),
                ("term.ansi.6", "#88c0d0"),
                ("term.ansi.7", "#e5e9f0"),
                ("term.ansi.8", "#4c566a"),
                ("term.ansi.9", "#bf616a"),
                ("term.ansi.10", "#a3be8c"),
                ("term.ansi.11", "#ebcb8b"),
                ("term.ansi.12", "#81a1c1"),
                ("term.ansi.13", "#b48ead"),
                ("term.ansi.14", "#8fbcbb"),
                ("term.ansi.15", "#eceff4"),
            ],
        )
    }

    /// Soho-vibe Rosé Pine palette.
    pub fn rose_pine() -> Self {
        Self::from_overrides(
            ROSE_PINE,
            &[
                ("bg.editor", "#191724"),
                ("bg.sidebar", "#1f1d2e"),
                ("bg.panel", "#1f1d2e"),
                ("bg.status", "#16141f"),
                ("bg.activity", "#16141f"),
                ("bg.tab_active", "#191724"),
                ("bg.tab_inactive", "#1f1d2e"),
                ("bg.selection", "#403d52"),
                ("bg.hover", "#26233a"),
                ("fg.primary", "#e0def4"),
                ("fg.muted", "#6e6a86"),
                ("fg.bright", "#ffffff"),
                ("fg.accent", "#c4a7e7"),
                ("border.normal", "#26233a"),
                ("border.focused", "#ebbcba"),
                ("diff.added_bg", "#212e36"),
                ("diff.added_fg", "#9ccfd8"),
                ("diff.removed_bg", "#35202d"),
                ("diff.removed_fg", "#eb6f92"),
                ("diag.error", "#eb6f92"),
                ("diag.warning", "#f6c177"),
                ("diag.info", "#9ccfd8"),
                ("diag.hint", "#c4a7e7"),
                ("accent.blue", "#31748f"),
                ("accent.purple", "#c4a7e7"),
                ("accent.green", "#9ccfd8"),
                ("accent.amber", "#f6c177"),
                ("accent.red", "#eb6f92"),
                ("accent.cyan", "#ebbcba"),
                ("term.foreground", "#e0def4"),
                ("term.background", "#191724"),
                ("term.cursor", "#524f67"),
                ("term.ansi.0", "#26233a"),
                ("term.ansi.1", "#eb6f92"),
                ("term.ansi.2", "#31748f"),
                ("term.ansi.3", "#f6c177"),
                ("term.ansi.4", "#9ccfd8"),
                ("term.ansi.5", "#c4a7e7"),
                ("term.ansi.6", "#ebbcba"),
                ("term.ansi.7", "#e0def4"),
                ("term.ansi.8", "#6e6a86"),
                ("term.ansi.9", "#eb6f92"),
                ("term.ansi.10", "#31748f"),
                ("term.ansi.11", "#f6c177"),
                ("term.ansi.12", "#9ccfd8"),
                ("term.ansi.13", "#c4a7e7"),
                ("term.ansi.14", "#ebbcba"),
                ("term.ansi.15", "#e0def4"),
            ],
        )
    }

    /// Low-glare daylight Catppuccin Latte theme.
    pub fn catppuccin_latte() -> Self {
        Self::from_overrides(
            CATPPUCCIN_LATTE,
            &[
                ("bg.editor", "#eff1f5"),
                ("bg.sidebar", "#e6e9ef"),
                ("bg.panel", "#e6e9ef"),
                ("bg.status", "#dce0e8"),
                ("bg.activity", "#dce0e8"),
                ("bg.tab_active", "#eff1f5"),
                ("bg.tab_inactive", "#e6e9ef"),
                ("bg.selection", "#bcc0cc"),
                ("bg.hover", "#ccd0da"),
                ("fg.primary", "#4c4f69"),
                ("fg.muted", "#6c6f85"),
                ("fg.bright", "#1e1e2e"),
                ("fg.accent", "#1e66f5"),
                ("border.normal", "#bcc0cc"),
                ("border.focused", "#1e66f5"),
                ("diff.added_bg", "#d7eadc"),
                ("diff.added_fg", "#40a02b"),
                ("diff.removed_bg", "#f2d5de"),
                ("diff.removed_fg", "#d20f39"),
                ("diag.error", "#d20f39"),
                ("diag.warning", "#df8e1d"),
                ("diag.info", "#1e66f5"),
                ("diag.hint", "#179299"),
                ("accent.blue", "#1e66f5"),
                ("accent.purple", "#8839ef"),
                ("accent.green", "#40a02b"),
                ("accent.amber", "#fe640b"),
                ("accent.red", "#d20f39"),
                ("accent.cyan", "#179299"),
                ("term.foreground", "#4c4f69"),
                ("term.background", "#eff1f5"),
                ("term.cursor", "#dc8a78"),
                ("term.ansi.0", "#5c5f77"),
                ("term.ansi.1", "#d20f39"),
                ("term.ansi.2", "#40a02b"),
                ("term.ansi.3", "#df8e1d"),
                ("term.ansi.4", "#1e66f5"),
                ("term.ansi.5", "#ea76cb"),
                ("term.ansi.6", "#179299"),
                ("term.ansi.7", "#acb0be"),
                ("term.ansi.8", "#6c6f85"),
                ("term.ansi.9", "#d20f39"),
                ("term.ansi.10", "#40a02b"),
                ("term.ansi.11", "#df8e1d"),
                ("term.ansi.12", "#1e66f5"),
                ("term.ansi.13", "#ea76cb"),
                ("term.ansi.14", "#179299"),
                ("term.ansi.15", "#bcc0cc"),
            ],
        )
    }

    /// Near-black theme with electric blue accents and warm amber highlights.
    pub fn obsidian() -> Self {
        Self::from_overrides(
            OBSIDIAN,
            &[
                ("bg.editor", "#0a0a0a"),
                ("bg.sidebar", "#0d0d0d"),
                ("bg.panel", "#0f0f0f"),
                ("bg.status", "#0c0c0c"),
                ("bg.activity", "#0c0c0c"),
                ("bg.tab_active", "#0a0a0a"),
                ("bg.tab_inactive", "#0d0d0d"),
                ("bg.selection", "#1d2b4a"),
                ("bg.hover", "#171717"),
                ("fg.primary", "#e4e4e4"),
                ("fg.muted", "#8b8b8b"),
                ("fg.bright", "#ffffff"),
                ("fg.accent", "#6c9cff"),
                ("border.normal", "#242424"),
                ("border.focused", "#5b8cff"),
                ("diff.added_bg", "#10261a"),
                ("diff.added_fg", "#7dd87d"),
                ("diff.removed_bg", "#2e1418"),
                ("diff.removed_fg", "#ff6b7a"),
                ("diag.error", "#ff6b7a"),
                ("diag.warning", "#ffb454"),
                ("diag.info", "#6c9cff"),
                ("diag.hint", "#7dd3fc"),
                ("accent.blue", "#6c9cff"),
                ("accent.purple", "#b48ef0"),
                ("accent.green", "#8bd17c"),
                ("accent.amber", "#ff9d2e"),
                ("accent.red", "#ff6b7a"),
                ("accent.cyan", "#5ec8e5"),
                ("term.foreground", "#e4e4e4"),
                ("term.background", "#0a0a0a"),
                ("term.cursor", "#6c9cff"),
                ("term.ansi.0", "#1a1a1a"),
                ("term.ansi.1", "#ff6b7a"),
                ("term.ansi.2", "#8bd17c"),
                ("term.ansi.3", "#ffb454"),
                ("term.ansi.4", "#6c9cff"),
                ("term.ansi.5", "#b48ef0"),
                ("term.ansi.6", "#5ec8e5"),
                ("term.ansi.7", "#d0d0d0"),
                ("term.ansi.8", "#5a5a5a"),
                ("term.ansi.9", "#ff8a94"),
                ("term.ansi.10", "#a6e3a1"),
                ("term.ansi.11", "#ffd479"),
                ("term.ansi.12", "#8fb3ff"),
                ("term.ansi.13", "#c9a6ff"),
                ("term.ansi.14", "#86d9ee"),
                ("term.ansi.15", "#ffffff"),
            ],
        )
    }

    /// Transparent theme: no pane background color, using the host terminal's
    /// own background while keeping Tokyo Night foreground/syntax colors and
    /// semantic selection/diff highlights.
    pub fn transparent() -> Self {
        let mut theme = Self::from_overrides(
            TRANSPARENT,
            &[
                ("bg.editor", "reset"),
                ("bg.sidebar", "reset"),
                ("bg.panel", "reset"),
                ("bg.status", "reset"),
                ("bg.activity", "reset"),
                ("bg.tab_active", "reset"),
                ("bg.tab_inactive", "reset"),
                ("bg.hover", "reset"),
            ],
        );
        // The renderer maps default-background cells to `Color::Reset`; keep a
        // neutral palette fallback so OSC 11 does not advertise Tokyo Night.
        theme.terminal.background = DEFAULT_TERMINAL_BG;
        theme.terminal_background_reset = false;
        theme.transparent_background = true;
        theme
    }

    fn from_overrides(name: &str, overrides: &[(&str, &str)]) -> Self {
        let mut theme = Self::tokyo_night();
        theme.name = name.to_owned();
        for (token, value) in overrides {
            let color = parse_color(value).expect("built-in colors are valid");
            apply_token(&mut theme, token, color).expect("built-in tokens are valid");
        }
        for (token, value) in syntax_palette(name) {
            let color = parse_color(value).expect("built-in syntax colors are valid");
            apply_token(&mut theme, token, color).expect("built-in tokens are valid");
        }
        refresh_transparency(&mut theme);
        theme
    }

    pub fn builtin(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            TOKYO_NIGHT => Some(Self::tokyo_night()),
            CATPPUCCIN_MOCHA => Some(Self::catppuccin_mocha()),
            KANAGAWA_WAVE => Some(Self::kanagawa_wave()),
            VSCODE_DARK_PLUS => Some(Self::vscode_dark_plus()),
            GRUVBOX_DARK => Some(Self::gruvbox_dark()),
            NORD => Some(Self::nord()),
            ROSE_PINE => Some(Self::rose_pine()),
            CATPPUCCIN_LATTE => Some(Self::catppuccin_latte()),
            OBSIDIAN => Some(Self::obsidian()),
            TRANSPARENT => Some(Self::transparent()),
            _ => None,
        }
    }

    /// Resolve a built-in or custom theme, applying `base` inheritance and
    /// `[colors]` overrides.
    pub fn resolve(name: &str, custom: &BTreeMap<String, ThemeSpec>) -> Result<Self, ThemeError> {
        let mut resolving = Vec::new();
        Self::resolve_inner(name, custom, &mut resolving)
    }

    fn resolve_inner(
        name: &str,
        custom: &BTreeMap<String, ThemeSpec>,
        resolving: &mut Vec<String>,
    ) -> Result<Self, ThemeError> {
        let key = name.to_ascii_lowercase();
        if resolving.iter().any(|entry| entry == &key) {
            return Err(ThemeError::Cycle(name.to_owned()));
        }
        if let Some(spec) = custom.get(&key) {
            resolving.push(key.clone());
            let mut theme = match spec.base.as_deref() {
                Some(base) => Self::resolve_inner(base, custom, resolving)?,
                None => Self::builtin(&key).unwrap_or_else(Self::tokyo_night),
            };
            resolving.pop();
            theme.name = if spec.name.trim().is_empty() {
                key
            } else {
                spec.name.clone()
            };
            for (token, value) in &spec.colors {
                let color = parse_color(value).ok_or_else(|| ThemeError::InvalidColor {
                    theme: theme.name.clone(),
                    token: token.clone(),
                    value: value.clone(),
                })?;
                apply_token(&mut theme, token, color)?;
            }
            refresh_transparency(&mut theme);
            return Ok(theme);
        }
        Self::builtin(&key).ok_or_else(|| ThemeError::UnknownTheme(name.to_owned()))
    }

    /// Convenience for converting semantic theme fields to terminal RGB colors.
    pub fn rgb(value: Color) -> RgbColor {
        color_to_rgb(value)
    }

    /// Whether the theme's main background reads as light.
    pub fn is_light(&self) -> bool {
        match color_luminance(self.bg_editor) {
            Some(luminance) => is_light_luminance(luminance),
            None => color_luminance(self.fg_primary)
                .is_some_and(|luminance| luminance < LIGHT_BACKGROUND_THRESHOLD),
        }
    }

    /// Readable foreground color to draw on top of `background`.
    pub fn contrast_text_color(&self, background: Color) -> Color {
        let background_is_light = match color_luminance(background) {
            Some(luminance) => is_light_luminance(luminance),
            None => self.is_light(),
        };
        let editor_luminance = color_luminance(self.bg_editor);
        let editor_is_dark =
            editor_luminance.is_some_and(|luminance| luminance < LIGHT_BACKGROUND_THRESHOLD);
        let editor_is_light = editor_luminance.is_some_and(is_light_luminance);
        if background_is_light {
            if editor_is_dark {
                self.bg_editor
            } else {
                Color::Rgb(0x1a, 0x1a, 0x1a)
            }
        } else if editor_is_light {
            self.bg_editor
        } else {
            Color::Rgb(0xf5, 0xf5, 0xf5)
        }
    }

    /// Returns `fg_muted` adjusted for readable contrast on `background`.
    ///
    /// Transparent (`Color::Reset`) backgrounds return `fg_muted` unchanged.
    /// When the WCAG contrast ratio is below 4.5:1, the color is blended in
    /// RGB space toward `fg_bright` on dark backgrounds or toward a darker
    /// foreground (`fg_primary` / `fg_bright` / black) on light backgrounds
    /// until 4.5:1 is reached or the endpoint is exhausted.
    pub fn muted_on(&self, background: Color) -> Color {
        if background == Color::Reset {
            return self.fg_muted;
        }
        let Some(background_luminance) = relative_luminance(background) else {
            return self.fg_muted;
        };
        if contrast_ratio(self.fg_muted, background).is_some_and(|ratio| ratio >= MIN_TEXT_CONTRAST)
        {
            return self.fg_muted;
        }
        let Some((from_r, from_g, from_b)) = rgb_components(self.fg_muted) else {
            return self.fg_muted;
        };
        let target = self.muted_target(background, background_luminance);
        let Some((to_r, to_g, to_b)) = rgb_components(target) else {
            return self.fg_muted;
        };
        let mut candidate = self.fg_muted;
        for step in 1..=MUTED_BLEND_STEPS {
            candidate = blend_rgb(
                (from_r, from_g, from_b),
                (to_r, to_g, to_b),
                step,
                MUTED_BLEND_STEPS,
            );
            if contrast_ratio(candidate, background).is_some_and(|ratio| ratio >= MIN_TEXT_CONTRAST)
            {
                return candidate;
            }
        }
        candidate
    }

    fn muted_target(&self, background: Color, background_luminance: f32) -> Color {
        if is_light_luminance(background_luminance) {
            if is_usable_muted_target(self.fg_primary, background, false) {
                self.fg_primary
            } else if is_usable_muted_target(self.fg_bright, background, false) {
                self.fg_bright
            } else {
                Color::Rgb(0, 0, 0)
            }
        } else if is_usable_muted_target(self.fg_bright, background, true) {
            self.fg_bright
        } else {
            Color::Rgb(0xff, 0xff, 0xff)
        }
    }
}

fn is_light_luminance(luminance: f32) -> bool {
    luminance > LIGHT_BACKGROUND_THRESHOLD
}

fn rgb_components(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

fn linear_channel(channel: u8) -> f32 {
    let value = channel as f32 / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(color: Color) -> Option<f32> {
    let (r, g, b) = rgb_components(color)?;
    Some(0.2126 * linear_channel(r) + 0.7152 * linear_channel(g) + 0.0722 * linear_channel(b))
}

fn contrast_ratio(foreground: Color, background: Color) -> Option<f32> {
    let foreground = relative_luminance(foreground)?;
    let background = relative_luminance(background)?;
    let (lighter, darker) = if foreground >= background {
        (foreground, background)
    } else {
        (background, foreground)
    };
    Some((lighter + 0.05) / (darker + 0.05))
}

fn is_usable_muted_target(target: Color, background: Color, lighter: bool) -> bool {
    let Some(target_luminance) = relative_luminance(target) else {
        return false;
    };
    let Some(background_luminance) = relative_luminance(background) else {
        return false;
    };
    let direction_ok = if lighter {
        target_luminance > background_luminance
    } else {
        target_luminance < background_luminance
    };
    direction_ok
        && contrast_ratio(target, background).is_some_and(|ratio| ratio >= MIN_TEXT_CONTRAST)
}

fn blend_rgb(from: (u8, u8, u8), to: (u8, u8, u8), step: u32, steps: u32) -> Color {
    let blend = |a: u8, b: u8| -> u8 {
        ((a as u32 * (steps - step) + b as u32 * step + steps / 2) / steps) as u8
    };
    Color::Rgb(
        blend(from.0, to.0),
        blend(from.1, to.1),
        blend(from.2, to.2),
    )
}

fn color_luminance(color: Color) -> Option<f32> {
    let (r, g, b) = match color {
        Color::Rgb(r, g, b) => (r, g, b),
        _ => return None,
    };
    Some((0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0)
}

fn refresh_transparency(theme: &mut Theme) {
    theme.transparent_background =
        theme.bg_editor == Color::Reset || theme.terminal_background_reset;
}

fn syntax_palette(name: &str) -> &'static [(&'static str, &'static str)] {
    match name {
        CATPPUCCIN_MOCHA => &[
            ("syntax.keyword", "#cba6f7"),
            ("syntax.string", "#a6e3a1"),
            ("syntax.comment", "#6c7086"),
            ("syntax.type", "#89dceb"),
            ("syntax.function", "#89b4fa"),
            ("syntax.number", "#fab387"),
            ("syntax.operator", "#89dceb"),
            ("syntax.constant", "#f38ba8"),
            ("syntax.property", "#94e2d5"),
            ("syntax.variable", "#cdd6f4"),
            ("syntax.attribute", "#f9e2af"),
            ("syntax.heading", "#89b4fa"),
        ],
        KANAGAWA_WAVE => &[
            ("syntax.keyword", "#957fb8"),
            ("syntax.string", "#98bb6c"),
            ("syntax.comment", "#727169"),
            ("syntax.type", "#7fb4ca"),
            ("syntax.function", "#7e9cd8"),
            ("syntax.number", "#d27e99"),
            ("syntax.operator", "#c0a36e"),
            ("syntax.constant", "#ffa066"),
            ("syntax.property", "#95c5a3"),
            ("syntax.variable", "#dcd7ba"),
            ("syntax.attribute", "#e6c384"),
            ("syntax.heading", "#7e9cd8"),
        ],
        VSCODE_DARK_PLUS => &[
            ("syntax.keyword", "#569cd6"),
            ("syntax.string", "#ce9178"),
            ("syntax.comment", "#6a9955"),
            ("syntax.type", "#4ec9b0"),
            ("syntax.function", "#dcdcaa"),
            ("syntax.number", "#b5cea8"),
            ("syntax.operator", "#d4d4d4"),
            ("syntax.constant", "#4fc1ff"),
            ("syntax.property", "#9cdcfe"),
            ("syntax.variable", "#9cdcfe"),
            ("syntax.attribute", "#dcdcaa"),
            ("syntax.heading", "#569cd6"),
        ],
        GRUVBOX_DARK => &[
            ("syntax.keyword", "#fb4934"),
            ("syntax.string", "#b8bb26"),
            ("syntax.comment", "#928374"),
            ("syntax.type", "#fabd2f"),
            ("syntax.function", "#8ec07c"),
            ("syntax.number", "#d3869b"),
            ("syntax.operator", "#fe8019"),
            ("syntax.constant", "#d3869b"),
            ("syntax.property", "#83a598"),
            ("syntax.variable", "#ebdbb2"),
            ("syntax.attribute", "#fabd2f"),
            ("syntax.heading", "#fabd2f"),
        ],
        NORD => &[
            ("syntax.keyword", "#81a1c1"),
            ("syntax.string", "#a3be8c"),
            ("syntax.comment", "#8b98b0"),
            ("syntax.type", "#8fbcbb"),
            ("syntax.function", "#88c0d0"),
            ("syntax.number", "#b48ead"),
            ("syntax.operator", "#81a1c1"),
            ("syntax.constant", "#b48ead"),
            ("syntax.property", "#8fbcbb"),
            ("syntax.variable", "#d8dee9"),
            ("syntax.attribute", "#ebcb8b"),
            ("syntax.heading", "#88c0d0"),
        ],
        ROSE_PINE => &[
            ("syntax.keyword", "#c4a7e7"),
            ("syntax.string", "#f6c177"),
            ("syntax.comment", "#6e6a86"),
            ("syntax.type", "#9ccfd8"),
            ("syntax.function", "#ebbcba"),
            ("syntax.number", "#eb6f92"),
            ("syntax.operator", "#c4a7e7"),
            ("syntax.constant", "#eb6f92"),
            ("syntax.property", "#9ccfd8"),
            ("syntax.variable", "#e0def4"),
            ("syntax.attribute", "#f6c177"),
            ("syntax.heading", "#ebbcba"),
        ],
        OBSIDIAN => &[
            ("syntax.keyword", "#7aa2ff"),
            ("syntax.string", "#a5d6a7"),
            ("syntax.comment", "#5f6368"),
            ("syntax.type", "#7dd3fc"),
            ("syntax.function", "#e5c07b"),
            ("syntax.number", "#ff9d2e"),
            ("syntax.operator", "#c9c9c9"),
            ("syntax.constant", "#ff9d2e"),
            ("syntax.property", "#9cd1ff"),
            ("syntax.variable", "#e4e4e4"),
            ("syntax.attribute", "#ffb454"),
            ("syntax.heading", "#7aa2ff"),
        ],
        CATPPUCCIN_LATTE => &[
            ("syntax.keyword", "#8839ef"),
            ("syntax.string", "#40a02b"),
            ("syntax.comment", "#6c6f85"),
            ("syntax.type", "#179299"),
            ("syntax.function", "#1e66f5"),
            ("syntax.number", "#fe640b"),
            ("syntax.operator", "#04a5e5"),
            ("syntax.constant", "#d20f39"),
            ("syntax.property", "#179299"),
            ("syntax.variable", "#4c4f69"),
            ("syntax.attribute", "#df8e1d"),
            ("syntax.heading", "#1e66f5"),
        ],
        _ => &[
            ("syntax.keyword", "#bb9af7"),
            ("syntax.string", "#9ece6a"),
            ("syntax.comment", "#7d86ad"),
            ("syntax.type", "#2ac3de"),
            ("syntax.function", "#7aa2f7"),
            ("syntax.number", "#ff9e64"),
            ("syntax.operator", "#89ddff"),
            ("syntax.constant", "#ff757f"),
            ("syntax.property", "#73daca"),
            ("syntax.variable", "#c0caf5"),
            ("syntax.attribute", "#e0af68"),
            ("syntax.heading", "#7aa2f7"),
        ],
    }
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

fn parse_color(value: &str) -> Option<Color> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("reset")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("default")
    {
        return Some(Color::Reset);
    }
    let (r, g, b) = kurode_config::parse_hex_color(trimmed)?;
    Some(Color::Rgb(r, g, b))
}

fn color_to_rgb(color: Color) -> RgbColor {
    match color {
        Color::Rgb(r, g, b) => RgbColor::new(r, g, b),
        Color::Reset => DEFAULT_TERMINAL_FG,
        Color::Black => RgbColor::new(0, 0, 0),
        Color::White => RgbColor::new(255, 255, 255),
        Color::Red => RgbColor::new(255, 0, 0),
        Color::Green => RgbColor::new(0, 128, 0),
        Color::Yellow => RgbColor::new(255, 255, 0),
        Color::Blue => RgbColor::new(0, 0, 255),
        Color::Magenta => RgbColor::new(255, 0, 255),
        Color::Cyan => RgbColor::new(0, 255, 255),
        Color::Gray => RgbColor::new(128, 128, 128),
        Color::DarkGray => RgbColor::new(64, 64, 64),
        Color::LightRed => RgbColor::new(255, 128, 128),
        Color::LightGreen => RgbColor::new(128, 255, 128),
        Color::LightYellow => RgbColor::new(255, 255, 128),
        Color::LightBlue => RgbColor::new(128, 128, 255),
        Color::LightMagenta => RgbColor::new(255, 128, 255),
        Color::LightCyan => RgbColor::new(128, 255, 255),
        Color::Indexed(index) => RgbColor::new(index, index, index),
    }
}

fn apply_token(theme: &mut Theme, token: &str, color: Color) -> Result<(), ThemeError> {
    if let Some(index) = token.strip_prefix("term.ansi.") {
        let index: usize = index.parse().map_err(|_| ThemeError::UnknownToken {
            theme: theme.name.clone(),
            token: token.to_owned(),
        })?;
        if index >= 16 {
            return Err(ThemeError::UnknownToken {
                theme: theme.name.clone(),
                token: token.to_owned(),
            });
        }
        theme.terminal.ansi[index] = if color == Color::Reset {
            TermPalette::default().ansi[index]
        } else {
            color_to_rgb(color)
        };
        return Ok(());
    }
    match token {
        "bg.editor" => theme.bg_editor = color,
        "bg.sidebar" => theme.bg_sidebar = color,
        "bg.panel" => theme.bg_panel = color,
        "bg.status" => theme.bg_status = color,
        "bg.activity" => theme.bg_activity = color,
        "bg.tab_active" => theme.bg_tab_active = color,
        "bg.tab_inactive" => theme.bg_tab_inactive = color,
        "bg.selection" => theme.bg_selection = color,
        "bg.hover" => theme.bg_hover = color,
        "fg.primary" => theme.fg_primary = color,
        "fg.muted" => theme.fg_muted = color,
        "fg.bright" => theme.fg_bright = color,
        "fg.accent" => theme.fg_accent = color,
        "border.normal" => theme.border_normal = color,
        "border.focused" => theme.border_focused = color,
        "diff.added_bg" => theme.diff_added_bg = color,
        "diff.added_fg" => theme.diff_added_fg = color,
        "diff.removed_bg" => theme.diff_removed_bg = color,
        "diff.removed_fg" => theme.diff_removed_fg = color,
        "diag.error" => theme.diag_error = color,
        "diag.warning" => theme.diag_warning = color,
        "diag.info" => theme.diag_info = color,
        "diag.hint" => theme.diag_hint = color,
        "accent.blue" => theme.accent_blue = color,
        "accent.purple" => theme.accent_purple = color,
        "accent.green" => theme.accent_green = color,
        "accent.amber" => theme.accent_amber = color,
        "accent.red" => theme.accent_red = color,
        "accent.cyan" => theme.accent_cyan = color,
        "syntax.keyword" => theme.syn_keyword = color,
        "syntax.string" => theme.syn_string = color,
        "syntax.comment" => theme.syn_comment = color,
        "syntax.type" => theme.syn_type = color,
        "syntax.function" => theme.syn_function = color,
        "syntax.number" => theme.syn_number = color,
        "syntax.operator" => theme.syn_operator = color,
        "syntax.constant" => theme.syn_constant = color,
        "syntax.property" => theme.syn_property = color,
        "syntax.variable" => theme.syn_variable = color,
        "syntax.attribute" => theme.syn_attribute = color,
        "syntax.heading" => theme.syn_heading = color,
        "term.foreground" => {
            theme.terminal.foreground = if color == Color::Reset {
                DEFAULT_TERMINAL_FG
            } else {
                color_to_rgb(color)
            }
        }
        "term.background" => {
            if color == Color::Reset {
                theme.terminal.background = DEFAULT_TERMINAL_BG;
                theme.terminal_background_reset = true;
            } else {
                theme.terminal.background = color_to_rgb(color);
                theme.terminal_background_reset = false;
            }
        }
        "term.cursor" => {
            theme.terminal.cursor = if color == Color::Reset {
                DEFAULT_TERMINAL_FG
            } else {
                color_to_rgb(color)
            }
        }
        _ => {
            return Err(ThemeError::UnknownToken {
                theme: theme.name.clone(),
                token: token.to_owned(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_match_design_colors() {
        let tokyo = Theme::tokyo_night();
        assert_eq!(tokyo.bg_editor, rgb(0x1a, 0x1b, 0x26));
        assert_eq!(tokyo.bg_panel, rgb(0x16, 0x16, 0x1e));
        assert_eq!(tokyo.diff_added_bg, rgb(0x1f, 0x2d, 0x28));
        assert_eq!(tokyo.diff_removed_bg, rgb(0x2d, 0x1f, 0x26));
        assert_eq!(tokyo.syn_comment, rgb(0x7d, 0x86, 0xad));

        let mocha = Theme::catppuccin_mocha();
        assert_eq!(mocha.bg_editor, rgb(0x1e, 0x1e, 0x2e));
        assert_eq!(mocha.fg_primary, rgb(0xcd, 0xd6, 0xf4));
        assert_eq!(mocha.terminal.background, RgbColor::new(0x1e, 0x1e, 0x2e));
        assert_ne!(tokyo, mocha);
        assert_eq!(Theme::builtin("TOKYO-NIGHT").unwrap(), tokyo);
        assert!(Theme::builtin("missing").is_none());
    }

    #[test]
    fn all_builtin_themes_resolve_with_distinct_palettes() {
        let empty = BTreeMap::new();
        let mut seen_bg = std::collections::HashSet::new();
        assert_eq!(BUILTIN_THEMES.len(), 10);
        for info in BUILTIN_THEMES {
            let resolved = Theme::resolve(info.id, &empty)
                .unwrap_or_else(|error| panic!("theme {} failed: {error}", info.id));
            assert_eq!(resolved.name, info.id);
            assert!(
                seen_bg.insert(resolved.bg_editor),
                "duplicate bg_editor for {}",
                info.id
            );
        }
        let latte = Theme::resolve(CATPPUCCIN_LATTE, &empty).unwrap();
        assert_eq!(latte.terminal.background, RgbColor::new(0xef, 0xf1, 0xf5));
    }

    #[test]
    fn obsidian_and_transparent_themes_have_expected_palettes() {
        let obsidian = Theme::obsidian();
        assert_eq!(obsidian.bg_editor, rgb(0x0a, 0x0a, 0x0a));
        assert_eq!(obsidian.fg_accent, rgb(0x6c, 0x9c, 0xff));
        assert_eq!(obsidian.accent_amber, rgb(0xff, 0x9d, 0x2e));
        assert!(!obsidian.transparent_background);
        assert_eq!(Theme::builtin("obsidian").unwrap(), obsidian);

        let transparent = Theme::transparent();
        assert!(transparent.transparent_background);
        assert_eq!(transparent.bg_editor, Color::Reset);
        assert_eq!(transparent.bg_sidebar, Color::Reset);
        assert_eq!(transparent.bg_panel, Color::Reset);
        assert_eq!(transparent.bg_status, Color::Reset);
        assert_eq!(transparent.bg_activity, Color::Reset);
        assert_eq!(transparent.bg_tab_active, Color::Reset);
        assert_eq!(transparent.bg_tab_inactive, Color::Reset);
        assert_eq!(transparent.bg_hover, Color::Reset);
        assert_ne!(transparent.bg_selection, Color::Reset);
        assert_eq!(Theme::builtin("transparent").unwrap(), transparent);

        // Custom themes may also opt into terminal transparency with "reset".
        let mut themes = BTreeMap::new();
        themes.insert(
            "clear".to_owned(),
            ThemeSpec {
                name: "Clear".to_owned(),
                base: Some("tokyo-night".to_owned()),
                colors: BTreeMap::from([("bg.editor".to_owned(), "reset".to_owned())]),
            },
        );
        let clear = Theme::resolve("clear", &themes).unwrap();
        assert_eq!(clear.bg_editor, Color::Reset);
        assert!(clear.transparent_background);
    }

    #[test]
    fn custom_theme_inherits_base_and_overrides_semantic_and_terminal_tokens() {
        let mut themes = BTreeMap::new();
        themes.insert(
            "ocean".to_owned(),
            ThemeSpec {
                name: "Ocean".to_owned(),
                base: Some("tokyo-night".to_owned()),
                colors: BTreeMap::from([
                    ("bg.editor".to_owned(), "#0b1020".to_owned()),
                    ("term.ansi.4".to_owned(), "#123456".to_owned()),
                    ("term.cursor".to_owned(), "#abcdef".to_owned()),
                ]),
            },
        );
        let theme = Theme::resolve("Ocean", &themes).unwrap();
        assert_eq!(theme.name, "Ocean");
        assert_eq!(theme.bg_editor, rgb(0x0b, 0x10, 0x20));
        assert_eq!(theme.bg_sidebar, Theme::tokyo_night().bg_sidebar);
        assert_eq!(theme.terminal.ansi[4], RgbColor::new(0x12, 0x34, 0x56));
        assert_eq!(theme.terminal.cursor, RgbColor::new(0xab, 0xcd, 0xef));
    }

    #[test]
    fn builtin_themes_define_syntax_colors_and_custom_tokens_override_them() {
        let empty = BTreeMap::new();
        for info in BUILTIN_THEMES {
            let theme = Theme::resolve(info.id, &empty).unwrap();
            assert_ne!(theme.syn_keyword, theme.syn_comment, "{}", info.id);
            assert_ne!(theme.syn_keyword, theme.bg_editor, "{}", info.id);
            assert_ne!(theme.syn_comment, theme.bg_editor, "{}", info.id);
            assert_ne!(theme.syn_string, theme.syn_number, "{}", info.id);
        }
        let mut themes = BTreeMap::new();
        themes.insert(
            "ocean".to_owned(),
            ThemeSpec {
                name: "Ocean".to_owned(),
                base: Some("tokyo-night".to_owned()),
                colors: BTreeMap::from([("syntax.keyword".to_owned(), "#010203".to_owned())]),
            },
        );
        let theme = Theme::resolve("ocean", &themes).unwrap();
        assert_eq!(theme.syn_keyword, rgb(1, 2, 3));
        assert_eq!(theme.syn_string, Theme::tokyo_night().syn_string);
    }

    #[test]
    fn custom_theme_without_base_defaults_to_tokyo_night() {
        let mut themes = BTreeMap::new();
        themes.insert(
            "minimal".to_owned(),
            ThemeSpec {
                name: "Minimal".to_owned(),
                base: None,
                colors: BTreeMap::from([("fg.accent".to_owned(), "#ff00ff".to_owned())]),
            },
        );
        let theme = Theme::resolve("minimal", &themes).unwrap();
        assert_eq!(theme.fg_accent, rgb(0xff, 0x00, 0xff));
        assert_eq!(theme.bg_editor, Theme::tokyo_night().bg_editor);

        // A custom file may also overlay a built-in theme without cycling.
        let mut override_tokyo = BTreeMap::new();
        override_tokyo.insert(
            "tokyo-night".to_owned(),
            ThemeSpec {
                name: "tokyo-night".to_owned(),
                base: None,
                colors: BTreeMap::from([("bg.editor".to_owned(), "#010203".to_owned())]),
            },
        );
        let overridden = Theme::resolve("tokyo-night", &override_tokyo).unwrap();
        assert_eq!(overridden.bg_editor, rgb(1, 2, 3));
        assert_eq!(overridden.fg_primary, Theme::tokyo_night().fg_primary);
    }

    #[test]
    fn reset_terminal_background_and_override_inheritance_are_consistent() {
        assert_ne!(DEFAULT_TERMINAL_BG, RgbColor::new(0, 0, 0));
        let transparent = Theme::transparent();
        assert_ne!(
            transparent.terminal.background,
            RgbColor::new(0x1a, 0x1b, 0x26)
        );
        assert_ne!(transparent.terminal.background, RgbColor::new(0, 0, 0));
        assert!(transparent.transparent_background);

        let mut themes = BTreeMap::new();
        themes.insert(
            "terminal-clear".to_owned(),
            ThemeSpec {
                name: "Terminal Clear".to_owned(),
                base: Some("tokyo-night".to_owned()),
                colors: BTreeMap::from([("term.background".to_owned(), "reset".to_owned())]),
            },
        );
        let clear = Theme::resolve("terminal-clear", &themes).unwrap();
        assert_eq!(clear.terminal.background, DEFAULT_TERMINAL_BG);
        assert_ne!(clear.terminal.background, RgbColor::new(0, 0, 0));
        assert!(clear.terminal_background_reset);
        assert!(clear.transparent_background);

        themes.insert(
            "opaque-editor".to_owned(),
            ThemeSpec {
                name: "Opaque Editor".to_owned(),
                base: Some("transparent".to_owned()),
                colors: BTreeMap::from([("bg.editor".to_owned(), "#101010".to_owned())]),
            },
        );
        let opaque = Theme::resolve("opaque-editor", &themes).unwrap();
        assert_eq!(opaque.bg_editor, rgb(0x10, 0x10, 0x10));
        assert!(!opaque.transparent_background);

        themes.insert(
            "opaque-terminal".to_owned(),
            ThemeSpec {
                name: "Opaque Terminal".to_owned(),
                base: Some("transparent".to_owned()),
                colors: BTreeMap::from([
                    ("bg.editor".to_owned(), "#101010".to_owned()),
                    ("term.background".to_owned(), "#101010".to_owned()),
                ]),
            },
        );
        let opaque = Theme::resolve("opaque-terminal", &themes).unwrap();
        assert_eq!(opaque.terminal.background, RgbColor::new(0x10, 0x10, 0x10));
        assert!(!opaque.transparent_background);
    }

    #[test]
    fn contrast_text_color_is_readable_on_dark_and_light_themes() {
        let tokyo = Theme::tokyo_night();
        assert!(!tokyo.is_light());
        assert_eq!(
            tokyo.contrast_text_color(tokyo.accent_amber),
            tokyo.bg_editor
        );
        assert_ne!(
            tokyo.contrast_text_color(tokyo.bg_selection),
            tokyo.bg_selection
        );

        let latte = Theme::catppuccin_latte();
        assert!(latte.is_light());
        let on_amber = latte.contrast_text_color(latte.accent_amber);
        let on_selection = latte.contrast_text_color(latte.bg_selection);
        assert_ne!(on_amber, latte.bg_editor);
        assert_ne!(on_selection, latte.bg_selection);
        assert_ne!(on_amber, latte.accent_amber);
        assert!(color_luminance(on_amber).unwrap() < 0.3);
        assert!(color_luminance(on_selection).unwrap() < 0.3);
    }

    #[test]
    fn builtin_muted_and_comment_colors_meet_contrast_targets() {
        let empty = BTreeMap::new();
        for info in BUILTIN_THEMES {
            let theme = Theme::resolve(info.id, &empty).unwrap();
            for (label, background) in
                [("bg_editor", theme.bg_editor), ("bg_panel", theme.bg_panel)]
            {
                if background == Color::Reset {
                    continue;
                }
                let ratio = contrast_ratio(theme.fg_muted, background)
                    .unwrap_or_else(|| panic!("{} {label} is not RGB", info.id));
                assert!(
                    ratio >= 3.0,
                    "{} fg_muted on {label} contrast {ratio:.2} < 3.0",
                    info.id
                );
            }
            assert_eq!(
                theme.muted_on(Color::Reset),
                theme.fg_muted,
                "{} muted_on(Reset)",
                info.id
            );
            if theme.bg_editor != Color::Reset {
                let ratio = contrast_ratio(theme.syn_comment, theme.bg_editor)
                    .unwrap_or_else(|| panic!("{} syn_comment is not RGB", info.id));
                assert!(
                    ratio >= 3.0,
                    "{} syn_comment on bg_editor contrast {ratio:.2} < 3.0",
                    info.id
                );
            }
            for (label, background) in [
                ("bg_editor", theme.bg_editor),
                ("bg_panel", theme.bg_panel),
                ("bg_selection", theme.bg_selection),
                ("bg_hover", theme.bg_hover),
            ] {
                let adjusted = theme.muted_on(background);
                if background == Color::Reset {
                    assert_eq!(
                        adjusted, theme.fg_muted,
                        "{} muted_on({label}) should keep fg_muted on Reset",
                        info.id
                    );
                    continue;
                }
                let ratio = contrast_ratio(adjusted, background).unwrap_or_else(|| {
                    panic!(
                        "{} muted_on({label}) returned non-RGB {adjusted:?}",
                        info.id
                    )
                });
                assert!(
                    ratio >= MIN_TEXT_CONTRAST,
                    "{} muted_on({label}) contrast {ratio:.2} < {}",
                    info.id,
                    MIN_TEXT_CONTRAST
                );
            }
        }
    }

    #[test]
    fn muted_on_blends_toward_readability_in_background_direction() {
        let tokyo = Theme::tokyo_night();
        assert!(!tokyo.is_light());
        let dark_bg = tokyo.bg_selection;
        let tokyo_muted_luminance = relative_luminance(tokyo.fg_muted).unwrap();
        let on_dark = tokyo.muted_on(dark_bg);
        assert_ne!(on_dark, tokyo.fg_muted);
        assert!(relative_luminance(on_dark).unwrap() > tokyo_muted_luminance);
        assert!(contrast_ratio(on_dark, dark_bg).unwrap() >= MIN_TEXT_CONTRAST);

        let latte = Theme::catppuccin_latte();
        assert!(latte.is_light());
        let light_bg = latte.bg_selection;
        let latte_muted_luminance = relative_luminance(latte.fg_muted).unwrap();
        let on_light = latte.muted_on(light_bg);
        assert_ne!(on_light, latte.fg_muted);
        assert!(relative_luminance(on_light).unwrap() < latte_muted_luminance);
        assert!(contrast_ratio(on_light, light_bg).unwrap() >= MIN_TEXT_CONTRAST);

        // Direction follows the supplied background, not the theme's is_light flag.
        let dark_theme_on_light_bg = tokyo.muted_on(light_bg);
        assert!(relative_luminance(dark_theme_on_light_bg).unwrap() < tokyo_muted_luminance);
        assert!(contrast_ratio(dark_theme_on_light_bg, light_bg).unwrap() >= MIN_TEXT_CONTRAST);

        let light_theme_on_dark_bg = latte.muted_on(dark_bg);
        assert!(relative_luminance(light_theme_on_dark_bg).unwrap() > latte_muted_luminance);
        assert!(contrast_ratio(light_theme_on_dark_bg, dark_bg).unwrap() >= MIN_TEXT_CONTRAST);
    }

    #[test]
    fn muted_on_reset_is_safe_and_contrast_math_matches_wcag() {
        let transparent = Theme::transparent();
        assert_eq!(transparent.muted_on(Color::Reset), transparent.fg_muted);
        assert_eq!(
            Theme::tokyo_night().muted_on(Color::Reset),
            Theme::tokyo_night().fg_muted
        );

        let white = rgb(0xff, 0xff, 0xff);
        let black = rgb(0, 0, 0);
        assert!((relative_luminance(white).unwrap() - 1.0).abs() < 0.001);
        assert!(relative_luminance(black).unwrap().abs() < 0.001);
        assert!((contrast_ratio(white, black).unwrap() - 21.0).abs() < 0.01);
        assert!(relative_luminance(Color::Reset).is_none());
        assert!(contrast_ratio(Color::Reset, white).is_none());
    }

    #[test]
    fn resolve_reports_unknown_theme_token_color_and_cycles() {
        let empty = BTreeMap::new();
        assert_eq!(
            Theme::resolve("nope", &empty),
            Err(ThemeError::UnknownTheme("nope".to_owned()))
        );

        let mut themes = BTreeMap::new();
        themes.insert(
            "bad-token".to_owned(),
            ThemeSpec {
                name: "bad-token".to_owned(),
                base: None,
                colors: BTreeMap::from([("not.a.token".to_owned(), "#123456".to_owned())]),
            },
        );
        assert!(matches!(
            Theme::resolve("bad-token", &themes),
            Err(ThemeError::UnknownToken { .. })
        ));

        themes.insert(
            "bad-color".to_owned(),
            ThemeSpec {
                name: "bad-color".to_owned(),
                base: None,
                colors: BTreeMap::from([("bg.editor".to_owned(), "red".to_owned())]),
            },
        );
        assert!(matches!(
            Theme::resolve("bad-color", &themes),
            Err(ThemeError::InvalidColor { .. })
        ));

        themes.insert(
            "a".to_owned(),
            ThemeSpec {
                name: "a".to_owned(),
                base: Some("b".to_owned()),
                colors: BTreeMap::new(),
            },
        );
        themes.insert(
            "b".to_owned(),
            ThemeSpec {
                name: "b".to_owned(),
                base: Some("a".to_owned()),
                colors: BTreeMap::new(),
            },
        );
        assert!(matches!(
            Theme::resolve("a", &themes),
            Err(ThemeError::Cycle(_))
        ));
    }
}
