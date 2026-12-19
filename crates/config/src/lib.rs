//! Configuration and theme-file loading for Kurode.
//!
//! Milestone 1 loads and validates `config.toml` plus custom theme files under
//! `themes/*.toml`. Keybinding and language configuration files arrive with the
//! features that consume them.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod keybindings;
pub mod languages;
pub mod workspace;

pub use keybindings::{
    KEYBINDINGS_FILE_NAME, KeybindingPreset, KeybindingRule, KeybindingsConfig, LoadedKeybindings,
};
pub use languages::{
    LanguageConfig, LanguagesConfig, LspServerConfig, load_languages, load_languages_with_base,
};
pub use workspace::{
    LoadedWorkspaceConfig, ResolvedWorkspaceFolder, WORKSPACE_DIR_NAME, WORKSPACE_FILE_NAME,
    WorkspaceConfig, WorkspaceFolder, load_from_file as load_workspace_from_file,
    load_from_root as load_workspace_from_root, workspace_config_path,
};

/// Default built-in theme name.
pub const DEFAULT_THEME: &str = "tokyo-night";
/// Environment override used for the config directory (useful for isolated runs).
pub const CONFIG_DIR_ENV: &str = "KURODE_CONFIG_DIR";
/// Relative path to the main configuration file.
pub const CONFIG_FILE_NAME: &str = "config.toml";
/// Relative path to the optional language / LSP configuration file.
pub const LANGUAGES_FILE_NAME: &str = "languages.toml";
/// Relative directory containing custom theme files.
pub const THEMES_DIR_NAME: &str = "themes";

/// Error returned when configuration or theme files are invalid.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid TOML in {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

/// Visual icon mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum IconStyle {
    #[default]
    NerdFont,
    Ascii,
}

/// Gutter line-number mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LineNumberMode {
    #[default]
    Absolute,
    Relative,
}

/// What `Ctrl+L` injects when the editor has no selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ContextInjectionMode {
    /// Inject `@relative/path:L<line> ` at the cursor.
    #[default]
    Line,
    /// Inject `@relative/path ` for the whole file.
    File,
}

/// Unified review mode. Shared by future review milestones; parsed in M1 so the
/// configuration contract is stable from the first release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewMode {
    Passive,
    #[default]
    Interactive,
}

/// Strategy used to establish review baselines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BaselineStrategy {
    #[serde(alias = "on-open")]
    OnOpen,
    #[default]
    #[serde(alias = "on-ai-active")]
    OnAiActive,
    #[serde(alias = "git-head")]
    GitHead,
}

/// Root configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub ui: UiConfig,
    pub editor: EditorConfig,
    pub review: ReviewConfig,
    pub terminal: TerminalConfig,
}

/// UI layout and theme configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: String,
    pub icons: IconStyle,
    pub sidebar_width_percent: u16,
    pub ai_dock_size_percent: u16,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME.to_owned(),
            icons: IconStyle::NerdFont,
            sidebar_width_percent: 20,
            ai_dock_size_percent: 36,
        }
    }
}

/// Code editor configuration available in Milestone 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorConfig {
    pub tab_size: u8,
    pub insert_spaces: bool,
    pub line_numbers: LineNumberMode,
    pub word_wrap: bool,
    pub auto_reload_clean_buffers: bool,
    pub context_injection: ContextInjectionMode,
}

impl Default for EditorConfig {
    fn default() -> Self {
        Self {
            tab_size: 4,
            insert_spaces: true,
            line_numbers: LineNumberMode::Absolute,
            word_wrap: false,
            auto_reload_clean_buffers: true,
            context_injection: ContextInjectionMode::Line,
        }
    }
}

/// Review engine configuration (consumed from Milestone 2 onward).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    pub mode: ReviewMode,
    pub baseline_strategy: BaselineStrategy,
    pub debounce_ms: u64,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            mode: ReviewMode::Interactive,
            baseline_strategy: BaselineStrategy::OnAiActive,
            debounce_ms: 80,
        }
    }
}

/// One spawnable AI CLI / shell preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TerminalPreset {
    pub name: String,
    pub cmd: String,
    pub args: Vec<String>,
    pub icon: String,
}

/// Embedded terminal and AI dock configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    pub escape_hatches: Vec<String>,
    pub scrollback_lines: usize,
    /// Maximum base64 payload length accepted for OSC 52 clipboard writes.
    pub osc52_max_bytes: usize,
    /// Allow child processes in the AI dock to overwrite the host clipboard
    /// via OSC 52. Disabled by default to prevent silent clipboard hijacking.
    pub allow_pty_clipboard: bool,
    /// Reported terminal cell width in pixels for CSI 14 t size queries.
    pub cell_width_px: u16,
    /// Reported terminal cell height in pixels for CSI 14 t size queries.
    pub cell_height_px: u16,
    pub default_preset: String,
    pub presets: Vec<TerminalPreset>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            escape_hatches: vec![
                "Alt+Left".to_owned(),
                "Alt+Right".to_owned(),
                "Alt+Up".to_owned(),
                "Alt+Down".to_owned(),
                "Ctrl+`".to_owned(),
                "Ctrl+Shift+P".to_owned(),
                "F1".to_owned(),
            ],
            scrollback_lines: 10_000,
            osc52_max_bytes: 100_000,
            allow_pty_clipboard: false,
            cell_width_px: 8,
            cell_height_px: 16,
            default_preset: "claude".to_owned(),
            presets: default_presets(),
        }
    }
}

/// Built-in AI CLI and shell presets from the design document.
pub fn default_presets() -> Vec<TerminalPreset> {
    vec![
        TerminalPreset {
            name: "Claude".to_owned(),
            cmd: "claude".to_owned(),
            args: Vec::new(),
            icon: "󰚩".to_owned(),
        },
        TerminalPreset {
            name: "Codex".to_owned(),
            cmd: "codex".to_owned(),
            args: Vec::new(),
            icon: "".to_owned(),
        },
        TerminalPreset {
            name: "Agy".to_owned(),
            cmd: "agy".to_owned(),
            args: Vec::new(),
            icon: "󰀘".to_owned(),
        },
        TerminalPreset {
            name: "Kimi".to_owned(),
            cmd: "kimi".to_owned(),
            args: Vec::new(),
            icon: "󰧑".to_owned(),
        },
        TerminalPreset {
            name: "OpenCode".to_owned(),
            cmd: "opencode".to_owned(),
            args: Vec::new(),
            icon: "".to_owned(),
        },
        TerminalPreset {
            name: "Shell".to_owned(),
            cmd: "auto".to_owned(),
            args: Vec::new(),
            icon: "".to_owned(),
        },
    ]
}

impl Config {
    /// Validate semantic constraints that TOML parsing alone does not enforce.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |message: String| Err(ConfigError::Invalid(message));

        if self.ui.theme.trim().is_empty() {
            return invalid("ui.theme must not be empty".to_owned());
        }
        if !(10..=45).contains(&self.ui.sidebar_width_percent) {
            return invalid(format!(
                "ui.sidebar_width_percent must be between 10 and 45 (got {})",
                self.ui.sidebar_width_percent
            ));
        }
        if !(20..=80).contains(&self.ui.ai_dock_size_percent) {
            return invalid(format!(
                "ui.ai_dock_size_percent must be between 20 and 80 (got {})",
                self.ui.ai_dock_size_percent
            ));
        }
        if !(1..=16).contains(&self.editor.tab_size) {
            return invalid(format!(
                "editor.tab_size must be between 1 and 16 (got {})",
                self.editor.tab_size
            ));
        }
        if !(10..=2_000).contains(&self.review.debounce_ms) {
            return invalid(format!(
                "review.debounce_ms must be between 10 and 2000 (got {})",
                self.review.debounce_ms
            ));
        }
        if !(100..=1_000_000).contains(&self.terminal.scrollback_lines) {
            return invalid(format!(
                "terminal.scrollback_lines must be between 100 and 1000000 (got {})",
                self.terminal.scrollback_lines
            ));
        }
        if self.terminal.osc52_max_bytes > 10_000_000 {
            return invalid(format!(
                "terminal.osc52_max_bytes must be at most 10000000 (got {}); use 0 to disable OSC 52",
                self.terminal.osc52_max_bytes
            ));
        }
        if !(1..=64).contains(&self.terminal.cell_width_px)
            || !(1..=64).contains(&self.terminal.cell_height_px)
        {
            return invalid(format!(
                "terminal.cell_width_px and terminal.cell_height_px must be between 1 and 64 (got {}x{})",
                self.terminal.cell_width_px, self.terminal.cell_height_px
            ));
        }
        if self.terminal.presets.is_empty() {
            return invalid("terminal.presets must contain at least one preset".to_owned());
        }

        let mut seen_names = std::collections::BTreeSet::new();
        for (index, preset) in self.terminal.presets.iter().enumerate() {
            if preset.name.trim().is_empty() {
                return invalid(format!("terminal.presets[{index}].name must not be empty"));
            }
            if preset.cmd.trim().is_empty() {
                return invalid(format!(
                    "terminal.presets[{index}].cmd must not be empty (preset '{}')",
                    preset.name
                ));
            }
            let key = preset.name.to_ascii_lowercase();
            if !seen_names.insert(key) {
                return invalid(format!("duplicate terminal preset name '{}'", preset.name));
            }
        }

        if self.resolve_preset(&self.terminal.default_preset).is_none() {
            return invalid(format!(
                "terminal.default_preset '{}' does not match any preset name or command",
                self.terminal.default_preset
            ));
        }

        for (index, hatch) in self.terminal.escape_hatches.iter().enumerate() {
            if hatch.trim().is_empty() {
                return invalid(format!(
                    "terminal.escape_hatches[{index}] must not be empty"
                ));
            }
        }

        Ok(())
    }

    /// Resolve a preset selector by preset name or command, case-insensitively.
    pub fn resolve_preset(&self, selector: &str) -> Option<&TerminalPreset> {
        self.terminal.presets.iter().find(|preset| {
            preset.name.eq_ignore_ascii_case(selector) || preset.cmd.eq_ignore_ascii_case(selector)
        })
    }

    /// Parse and validate a `config.toml` string.
    pub fn parse(input: &str) -> Result<Self, ConfigError> {
        let config: Config = toml::from_str(input).map_err(|error| ConfigError::Parse {
            path: PathBuf::from(CONFIG_FILE_NAME),
            message: error.to_string(),
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Load `config.toml` from a directory, using defaults when the file is absent.
    pub fn load_from_dir(config_dir: &Path) -> Result<Self, ConfigError> {
        let path = config_dir.join(CONFIG_FILE_NAME);
        match fs::read_to_string(&path) {
            Ok(text) => {
                let config: Config = toml::from_str(&text).map_err(|error| ConfigError::Parse {
                    path: path.clone(),
                    message: error.to_string(),
                })?;
                config.validate()?;
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let config = Config::default();
                config.validate()?;
                Ok(config)
            }
            Err(source) => Err(ConfigError::Io { path, source }),
        }
    }
}

/// Raw custom theme definition loaded from `themes/<name>.toml`.
///
/// A theme may build on a built-in or another custom theme via `base`, then
/// override any semantic token in `[colors]`. Token names are validated and
/// resolved by the UI theme renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
}

/// Locate the user configuration directory.
pub fn config_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os(CONFIG_DIR_ENV) {
        return PathBuf::from(override_dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("kurode")
}

/// Everything loaded from the user configuration directory.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub languages: LanguagesConfig,
    pub themes: BTreeMap<String, ThemeSpec>,
    pub config_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub languages_path: Option<PathBuf>,
    /// Non-fatal configuration problems (each file degrades independently).
    pub warnings: Vec<String>,
}

/// Load `config.toml`, optional `languages.toml` and all `themes/*.toml`
/// from the given directory.
pub fn load_from_dir(config_dir: &Path) -> Result<LoadedConfig, ConfigError> {
    load_from_dir_with_base(config_dir, LanguagesConfig::builtin())
}

/// Like [`load_from_dir`], but overlays `languages.toml` on top of `base`
/// (for example the built-in matrix plus registered extensions).
pub fn load_from_dir_with_base(
    config_dir: &Path,
    base_languages: LanguagesConfig,
) -> Result<LoadedConfig, ConfigError> {
    let config_path = config_dir.join(CONFIG_FILE_NAME);
    let mut warnings = Vec::new();
    if let Ok(text) = fs::read_to_string(&config_path)
        && contains_legacy_ai_dock_position(&text)
    {
        warnings.push(
            "config.toml: ui.ai_dock_position is deprecated and ignored; the AI dock is fixed to the right side"
                .to_owned(),
        );
    }
    let config = match Config::load_from_dir(config_dir) {
        Ok(config) => config,
        Err(error) => {
            warnings.push(format!("config.toml: {error}"));
            Config::default()
        }
    };
    if config.editor.word_wrap {
        warnings.push("editor.word_wrap is not supported yet; lines render unwrapped".to_owned());
    }
    let languages_path = config_dir.join(LANGUAGES_FILE_NAME);
    let languages = match load_languages_with_base(config_dir, base_languages.clone()) {
        Ok(languages) => languages,
        Err(error) => {
            warnings.push(format!("languages.toml: {error}"));
            base_languages
        }
    };
    let (themes, theme_warnings) = load_themes_lenient(&config_dir.join(THEMES_DIR_NAME));
    warnings.extend(theme_warnings);
    let config_path = config_path.exists().then_some(config_path);
    let languages_path = languages_path.exists().then_some(languages_path);
    Ok(LoadedConfig {
        config,
        languages,
        themes,
        config_dir: config_dir.to_path_buf(),
        config_path,
        languages_path,
        warnings,
    })
}

/// Load every valid `*.toml` theme file, skipping broken files with warnings
/// instead of discarding the rest of the user's themes.
///
/// Files are visited in sorted path order. When two files declare the same
/// theme name (case-insensitively), the later file overrides the earlier one
/// and a warning records the override.
fn load_themes_lenient(themes_dir: &Path) -> (BTreeMap<String, ThemeSpec>, Vec<String>) {
    let mut themes: BTreeMap<String, (PathBuf, ThemeSpec)> = BTreeMap::new();
    let mut warnings = Vec::new();
    let entries = match fs::read_dir(themes_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (BTreeMap::new(), warnings);
        }
        Err(source) => {
            warnings.push(format!(
                "themes directory {}: {source}",
                themes_dir.display()
            ));
            return (BTreeMap::new(), warnings);
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
                {
                    paths.push(path);
                }
            }
            Err(source) => warnings.push(format!(
                "themes directory {}: {source}",
                themes_dir.display()
            )),
        }
    }
    paths.sort();
    let mut pending: Vec<(PathBuf, ThemeSpec, String)> = Vec::new();
    for path in paths {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(source) => {
                warnings.push(format!("theme {}: {source}", path.display()));
                continue;
            }
        };
        let mut spec: ThemeSpec = match toml::from_str(&text) {
            Ok(spec) => spec,
            Err(error) => {
                warnings.push(format!("theme {}: {error}", path.display()));
                continue;
            }
        };
        if spec.name.trim().is_empty() {
            spec.name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_owned();
        }
        if spec.name.trim().is_empty() {
            warnings.push(format!("theme {}: theme file has no name", path.display()));
            continue;
        }
        if let Err(error) = validate_theme_spec(&spec, &path) {
            warnings.push(format!("theme {}: {error}", path.display()));
            continue;
        }
        let key = spec.name.to_ascii_lowercase();
        let base_error = {
            let accepted = &themes;
            theme_base_error(&key, |name| {
                if name == key {
                    Some(&spec)
                } else {
                    accepted.get(name).map(|(_, accepted_spec)| accepted_spec)
                }
            })
        };
        if let Some(message) = base_error {
            if message.starts_with("base theme '")
                && message.ends_with("does not match any built-in or custom theme")
            {
                pending.push((path, spec, key));
            } else {
                warnings.push(format!(
                    "theme {}: theme '{}' {message}",
                    path.display(),
                    spec.name
                ));
            }
            continue;
        }
        pending.retain(|(_, _, pending_key)| pending_key != &key);
        insert_theme_candidate(&mut themes, &mut warnings, path, spec, key);
    }

    loop {
        if pending.is_empty() {
            break;
        }
        let mut progress = false;
        let mut remaining = Vec::new();
        for (path, spec, key) in pending {
            let base_error = {
                let accepted = &themes;
                theme_base_error(&key, |name| {
                    if name == key {
                        Some(&spec)
                    } else {
                        accepted.get(name).map(|(_, accepted_spec)| accepted_spec)
                    }
                })
            };
            if base_error.is_none() {
                progress = true;
                insert_theme_candidate(&mut themes, &mut warnings, path, spec, key);
            } else {
                remaining.push((path, spec, key));
            }
        }
        pending = remaining;
        if !progress {
            break;
        }
    }

    let pending_specs: BTreeMap<String, &ThemeSpec> = pending
        .iter()
        .map(|(_, spec, key)| (key.clone(), spec))
        .collect();
    for (path, spec, key) in &pending {
        let base_error = {
            let accepted = &themes;
            theme_base_error(key, |name| {
                if name == key.as_str() {
                    Some(spec)
                } else {
                    pending_specs
                        .get(name)
                        .copied()
                        .or_else(|| accepted.get(name).map(|(_, accepted_spec)| accepted_spec))
                }
            })
        };
        if let Some(message) = base_error {
            warnings.push(format!(
                "theme {}: theme '{}' {message}",
                path.display(),
                spec.name
            ));
        }
    }

    let themes = themes
        .into_iter()
        .map(|(key, (_, spec))| (key, spec))
        .collect();
    (themes, warnings)
}

fn insert_theme_candidate(
    themes: &mut BTreeMap<String, (PathBuf, ThemeSpec)>,
    warnings: &mut Vec<String>,
    path: PathBuf,
    spec: ThemeSpec,
    key: String,
) {
    if let Some((previous_path, _)) = themes.insert(key, (path.clone(), spec.clone())) {
        warnings.push(format!(
            "theme {}: duplicate theme name '{}' overrides earlier theme {}",
            path.display(),
            spec.name,
            previous_path.display()
        ));
    }
}

/// Load and validate every `*.toml` theme file in a directory.
pub fn load_themes(themes_dir: &Path) -> Result<BTreeMap<String, ThemeSpec>, ConfigError> {
    let mut themes = BTreeMap::new();
    let mut theme_paths: BTreeMap<String, PathBuf> = BTreeMap::new();
    let entries = match fs::read_dir(themes_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(themes),
        Err(source) => {
            return Err(ConfigError::Io {
                path: themes_dir.to_path_buf(),
                source,
            });
        }
    };

    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ConfigError::Io {
            path: themes_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        {
            paths.push(path);
        }
    }
    paths.sort();

    for path in paths {
        let text = fs::read_to_string(&path).map_err(|source| ConfigError::Io {
            path: path.clone(),
            source,
        })?;
        let mut spec: ThemeSpec = toml::from_str(&text).map_err(|error| ConfigError::Parse {
            path: path.clone(),
            message: error.to_string(),
        })?;
        if spec.name.trim().is_empty() {
            spec.name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_owned();
        }
        if spec.name.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "theme file {} has no name",
                path.display()
            )));
        }
        validate_theme_spec(&spec, &path)?;
        let key = spec.name.to_ascii_lowercase();
        if themes.insert(key.clone(), spec.clone()).is_some() {
            return Err(ConfigError::Invalid(format!(
                "duplicate theme name '{}' in {}",
                spec.name,
                path.display()
            )));
        }
        theme_paths.insert(key, path);
    }

    for (key, spec) in &themes {
        if let Some(message) = theme_base_error(key, |name| themes.get(name)) {
            let path = theme_paths
                .get(key)
                .map(PathBuf::as_path)
                .unwrap_or_else(|| Path::new("<unknown>"));
            return Err(ConfigError::Invalid(format!(
                "theme '{}' in {}: {message}",
                spec.name,
                path.display()
            )));
        }
    }

    Ok(themes)
}

/// Built-in themes provided by the UI crate; `base` may reference these.
const BUILTIN_THEME_NAMES: &[&str] = &[
    "tokyo-night",
    "catppuccin-mocha",
    "kanagawa-wave",
    "vscode-dark-plus",
    "gruvbox-dark",
    "nord",
    "rose-pine",
    "catppuccin-latte",
    "obsidian",
    "transparent",
];

/// Semantic color tokens understood by the UI theme resolver.
const THEME_TOKENS: &[&str] = &[
    "bg.editor",
    "bg.sidebar",
    "bg.panel",
    "bg.status",
    "bg.activity",
    "bg.tab_active",
    "bg.tab_inactive",
    "bg.selection",
    "bg.hover",
    "fg.primary",
    "fg.muted",
    "fg.bright",
    "fg.accent",
    "border.normal",
    "border.focused",
    "diff.added_bg",
    "diff.added_fg",
    "diff.removed_bg",
    "diff.removed_fg",
    "diag.error",
    "diag.warning",
    "diag.info",
    "diag.hint",
    "accent.blue",
    "accent.purple",
    "accent.green",
    "accent.amber",
    "accent.red",
    "accent.cyan",
    "syntax.keyword",
    "syntax.string",
    "syntax.comment",
    "syntax.type",
    "syntax.function",
    "syntax.number",
    "syntax.operator",
    "syntax.constant",
    "syntax.property",
    "syntax.variable",
    "syntax.attribute",
    "syntax.heading",
    "term.foreground",
    "term.background",
    "term.cursor",
];

fn is_known_theme_token(token: &str) -> bool {
    if THEME_TOKENS.contains(&token) {
        return true;
    }
    if let Some(index) = token.strip_prefix("term.ansi.") {
        if index.is_empty()
            || !index.bytes().all(|byte| byte.is_ascii_digit())
            || (index.len() > 1 && index.starts_with('0'))
        {
            return false;
        }
        return index.parse::<usize>().is_ok_and(|index| index < 16);
    }
    false
}

fn contains_legacy_ai_dock_position(text: &str) -> bool {
    match toml::from_str::<toml::Value>(text) {
        Ok(value) => value
            .get("ui")
            .and_then(toml::Value::as_table)
            .is_some_and(|ui| ui.contains_key("ai_dock_position")),
        Err(_) => text.lines().any(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with('#')
                && trimmed
                    .strip_prefix("ai_dock_position")
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
        }),
    }
}

fn theme_base_error<'a>(
    key: &str,
    lookup: impl Fn(&str) -> Option<&'a ThemeSpec>,
) -> Option<String> {
    let mut chain = vec![key.to_owned()];
    let mut current = key.to_owned();
    loop {
        let Some(spec) = lookup(&current) else {
            if BUILTIN_THEME_NAMES.contains(&current.as_str()) {
                return None;
            }
            return Some(format!(
                "base theme '{current}' does not match any built-in or custom theme"
            ));
        };
        let base = spec.base.as_deref()?;
        let base_key = base.to_ascii_lowercase();
        if chain.contains(&base_key) {
            return Some(format!("theme inheritance cycle detected at '{base}'"));
        }
        if lookup(&base_key).is_some() || BUILTIN_THEME_NAMES.contains(&base_key.as_str()) {
            chain.push(base_key.clone());
            current = base_key;
            continue;
        }
        return Some(format!(
            "base theme '{base}' does not match any built-in or custom theme"
        ));
    }
}

fn validate_theme_spec(spec: &ThemeSpec, path: &Path) -> Result<(), ConfigError> {
    if let Some(base) = &spec.base
        && base.trim().is_empty()
    {
        return Err(ConfigError::Invalid(format!(
            "theme '{}' in {} has an empty base",
            spec.name,
            path.display()
        )));
    }
    for (token, value) in &spec.colors {
        if token.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "theme '{}' in {} contains an empty token name",
                spec.name,
                path.display()
            )));
        }
        if !is_known_theme_token(token) {
            return Err(ConfigError::Invalid(format!(
                "theme '{}' in {} contains unknown token '{}'",
                spec.name,
                path.display(),
                token
            )));
        }
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("reset")
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("default")
        {
            continue;
        }
        parse_hex_color(value).ok_or_else(|| {
            ConfigError::Invalid(format!(
                "theme '{}' token '{}' must be a #RRGGBB color or 'reset' (got '{}')",
                spec.name, token, value
            ))
        })?;
    }
    Ok(())
}

/// Parse a `#RRGGBB` or `RRGGBB` color into RGB bytes.
pub fn parse_hex_color(value: &str) -> Option<(u8, u8, u8)> {
    let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| u8::from_str_radix(&hex[range], 16).ok();
    Some((channel(0..2)?, channel(2..4)?, channel(4..6)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_design_contract() {
        let config = Config::default();
        assert_eq!(config.ui.theme, "tokyo-night");
        assert_eq!(config.ui.sidebar_width_percent, 20);
        assert_eq!(config.ui.ai_dock_size_percent, 36);
        assert_eq!(config.editor.tab_size, 4);
        assert_eq!(config.editor.context_injection, ContextInjectionMode::Line);
        assert_eq!(config.review.mode, ReviewMode::Interactive);
        assert_eq!(
            config.review.baseline_strategy,
            BaselineStrategy::OnAiActive
        );
        assert_eq!(config.review.debounce_ms, 80);
        assert_eq!(config.terminal.scrollback_lines, 10_000);
        assert_eq!(config.terminal.osc52_max_bytes, 100_000);
        assert_eq!(config.terminal.cell_width_px, 8);
        assert_eq!(config.terminal.cell_height_px, 16);
        assert_eq!(config.terminal.default_preset, "claude");
        assert_eq!(config.terminal.presets.len(), 6);
        assert!(config.resolve_preset("Claude").is_some());
        assert!(config.resolve_preset("claude").is_some());
        assert!(config.resolve_preset("shell").is_some());
        config.validate().unwrap();
    }

    #[test]
    fn parses_design_sample_and_partial_tables() {
        let config = Config::parse(
            r#"
            [ui]
            theme = "catppuccin-mocha"
            sidebar_width_percent = 24
            ai_dock_size_percent = 42

            [editor]
            line_numbers = "relative"
            tab_size = 2
            context_injection = "file"

            [review]
            mode = "passive"
            baseline_strategy = "git_head"
            debounce_ms = 120

            [terminal]
            osc52_max_bytes = 2048
            "#,
        )
        .unwrap();
        assert_eq!(config.terminal.osc52_max_bytes, 2048);
        assert_eq!(config.ui.theme, "catppuccin-mocha");
        assert_eq!(config.editor.line_numbers, LineNumberMode::Relative);
        assert_eq!(config.editor.tab_size, 2);
        assert_eq!(config.editor.context_injection, ContextInjectionMode::File);
        assert_eq!(config.review.mode, ReviewMode::Passive);
        assert_eq!(config.review.baseline_strategy, BaselineStrategy::GitHead);
        assert_eq!(config.review.debounce_ms, 120);
        assert_eq!(config.terminal.default_preset, "claude");
    }

    #[test]
    fn rejects_out_of_range_and_unknown_default_preset() {
        let mut config = Config::default();
        config.ui.sidebar_width_percent = 90;
        assert!(matches!(config.validate(), Err(ConfigError::Invalid(_))));

        let mut config = Config::default();
        config.terminal.default_preset = "missing".to_owned();
        assert!(config.validate().is_err());

        let mut config = Config::default();
        config.terminal.presets[0].name = "claude".to_owned();
        config.terminal.presets[1].name = "CLAUDE".to_owned();
        assert!(config.validate().is_err());
    }

    #[test]
    fn loads_missing_directory_as_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let loaded = load_from_dir(&temp.path().join("missing")).unwrap();
        assert_eq!(loaded.config, Config::default());
        assert!(loaded.themes.is_empty());
        assert!(loaded.config_path.is_none());
    }

    #[test]
    fn loads_config_and_custom_theme() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("themes")).unwrap();
        fs::write(
            root.join("config.toml"),
            "[ui]\ntheme = \"ocean\"\nsidebar_width_percent = 25\n",
        )
        .unwrap();
        fs::write(
            root.join("themes/ocean.toml"),
            "name = \"ocean\"\nbase = \"tokyo-night\"\n[colors]\n\"bg.editor\" = \"#0b1020\"\n",
        )
        .unwrap();

        let loaded = load_from_dir(root).unwrap();
        assert_eq!(loaded.config.ui.theme, "ocean");
        assert_eq!(loaded.config.ui.sidebar_width_percent, 25);
        assert!(loaded.config_path.is_some());
        let theme = loaded.themes.get("ocean").unwrap();
        assert_eq!(theme.base.as_deref(), Some("tokyo-night"));
        assert_eq!(theme.colors["bg.editor"], "#0b1020");
    }

    #[test]
    fn loads_optional_languages_toml_alongside_main_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let loaded = load_from_dir(root).unwrap();
        assert_eq!(loaded.languages, LanguagesConfig::builtin());
        assert!(loaded.languages_path.is_none());

        fs::write(
            root.join(LANGUAGES_FILE_NAME),
            "[languages.rust]\nlsp = { cmd = \"mock-lsp\", args = [\"--stdio\"] }\n",
        )
        .unwrap();
        let loaded = load_from_dir(root).unwrap();
        assert!(loaded.languages_path.is_some());
        let rust = loaded.languages.language("rust").unwrap();
        assert_eq!(rust.lsp.as_ref().unwrap().cmd, "mock-lsp");
        assert_eq!(rust.extensions, vec!["rs"]);

        fs::write(
            root.join(LANGUAGES_FILE_NAME),
            "[languages.rust]\nlsp = { cmd = \"\" }\n",
        )
        .unwrap();
        let loaded = load_from_dir(root).unwrap();
        assert_eq!(loaded.languages, LanguagesConfig::builtin());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("languages.toml")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn loads_languages_toml_on_custom_base_and_falls_back_to_base() {
        let mut base = LanguagesConfig::builtin();
        base.languages.insert(
            "cpp".to_owned(),
            LanguageConfig {
                extensions: vec!["cpp".to_owned()],
                root_markers: vec!["CMakeLists.txt".to_owned()],
                lsp: None,
                fallbacks: Vec::new(),
                language_ids: BTreeMap::new(),
            },
        );
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        let loaded = load_from_dir_with_base(root, base.clone()).unwrap();
        assert_eq!(loaded.languages, base);
        assert!(loaded.languages_path.is_none());
        assert!(loaded.languages.language("rust").is_some());

        fs::write(
            root.join(LANGUAGES_FILE_NAME),
            "[languages.cpp]\nlsp = { cmd = \"clangd\", args = [\"--background-index\"] }\n",
        )
        .unwrap();
        let loaded = load_from_dir_with_base(root, base.clone()).unwrap();
        let cpp = loaded.languages.language("cpp").unwrap();
        assert_eq!(cpp.lsp.as_ref().unwrap().cmd, "clangd");
        assert_eq!(cpp.extensions, vec!["cpp"]);
        assert!(loaded.languages_path.is_some());

        fs::write(
            root.join(LANGUAGES_FILE_NAME),
            "[languages.cpp]\nlsp = { cmd = \"\", args = [] }\n",
        )
        .unwrap();
        let loaded = load_from_dir_with_base(root, base.clone()).unwrap();
        assert_eq!(loaded.languages, base);
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("languages.toml")),
            "{:?}",
            loaded.warnings
        );

        fs::write(root.join(LANGUAGES_FILE_NAME), "[languages.cpp\nbroken").unwrap();
        let loaded = load_from_dir_with_base(root, base).unwrap();
        assert!(loaded.languages.language("cpp").is_some());
        assert!(loaded.languages.language("rust").is_some());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("languages.toml")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn rejects_invalid_theme_color_and_malformed_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("themes")).unwrap();
        fs::write(
            root.join("themes/bad.toml"),
            "name = \"bad\"\n[colors]\n\"bg.editor\" = \"blue\"\n",
        )
        .unwrap();
        fs::write(
            root.join("themes/good.toml"),
            "name = \"good\"\nbase = \"tokyo-night\"\n",
        )
        .unwrap();
        fs::write(
            root.join("config.toml"),
            "[ui]\ntheme = \"good\"\nsidebar_width_percent = 27\n",
        )
        .unwrap();
        let loaded = load_from_dir(root).unwrap();
        assert_eq!(loaded.config.ui.sidebar_width_percent, 27);
        assert!(loaded.themes.contains_key("good"));
        assert!(!loaded.themes.contains_key("bad"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("bad.toml")),
            "{:?}",
            loaded.warnings
        );

        fs::write(root.join("config.toml"), "[ui\nbroken").unwrap();
        assert!(matches!(
            Config::load_from_dir(root),
            Err(ConfigError::Parse { .. })
        ));
        let loaded = load_from_dir(root).unwrap();
        assert_eq!(loaded.config, Config::default());
        assert!(loaded.themes.contains_key("good"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("config.toml")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_hex_color("#1a1b26"), Some((0x1a, 0x1b, 0x26)));
        assert_eq!(parse_hex_color("ff00aa"), Some((0xff, 0x00, 0xaa)));
        assert_eq!(parse_hex_color("#fff"), None);
        assert_eq!(parse_hex_color("#gggggg"), None);
    }
    #[test]
    fn word_wrap_and_unused_fields_report_warnings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("config.toml"),
            "[editor]
word_wrap = true
",
        )
        .unwrap();
        let loaded = load_from_dir(root).unwrap();
        assert!(loaded.config.editor.word_wrap);
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("word_wrap")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn theme_spec_accepts_all_supported_tokens() {
        let mut colors = BTreeMap::new();
        for token in THEME_TOKENS {
            colors.insert((*token).to_owned(), "#112233".to_owned());
        }
        for index in 0..16 {
            colors.insert(format!("term.ansi.{index}"), "#445566".to_owned());
        }
        let spec = ThemeSpec {
            name: "all-tokens".to_owned(),
            base: Some("tokyo-night".to_owned()),
            colors,
        };
        validate_theme_spec(&spec, Path::new("all-tokens.toml")).unwrap();
    }

    #[test]
    fn rejects_unknown_theme_tokens_and_invalid_ansi_index() {
        let path = Path::new("bad.toml");
        for token in ["not.a.token", "bg.unknown", "term.ansi.16", "term.ansi.x"] {
            let spec = ThemeSpec {
                name: "bad".to_owned(),
                base: None,
                colors: BTreeMap::from([(token.to_owned(), "#112233".to_owned())]),
            };
            let error = validate_theme_spec(&spec, path).unwrap_err();
            assert!(
                error.to_string().contains("unknown token"),
                "{token}: {error}"
            );
        }

        let temp = tempfile::tempdir().unwrap();
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(
            themes_dir.join("bad.toml"),
            "name = \"bad\"\n[colors]\n\"bg.unknown\" = \"#112233\"\n",
        )
        .unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(loaded.themes.is_empty());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("unknown token")),
            "{:?}",
            loaded.warnings
        );
        assert!(load_themes(&themes_dir).is_err());
    }

    #[test]
    fn validates_theme_base_resolution_and_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(
            themes_dir.join("chain.toml"),
            "name = \"chain\"\nbase = \"mid\"\n",
        )
        .unwrap();
        fs::write(
            themes_dir.join("mid.toml"),
            "name = \"mid\"\nbase = \"tokyo-night\"\n",
        )
        .unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(loaded.themes.contains_key("chain"));
        assert!(loaded.themes.contains_key("mid"));
        assert!(load_themes(&themes_dir).is_ok());

        fs::write(
            themes_dir.join("missing.toml"),
            "name = \"missing\"\nbase = \"does-not-exist\"\n",
        )
        .unwrap();
        assert!(matches!(
            load_themes(&themes_dir),
            Err(ConfigError::Invalid(_))
        ));
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(!loaded.themes.contains_key("missing"));
        assert!(loaded.themes.contains_key("chain"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("does-not-exist")),
            "{:?}",
            loaded.warnings
        );

        let temp = tempfile::tempdir().unwrap();
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(themes_dir.join("a.toml"), "name = \"a\"\nbase = \"b\"\n").unwrap();
        fs::write(themes_dir.join("b.toml"), "name = \"b\"\nbase = \"a\"\n").unwrap();
        let error = load_themes(&themes_dir).unwrap_err();
        assert!(error.to_string().contains("cycle"), "{error}");
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(loaded.themes.is_empty());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("cycle")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn duplicate_theme_names_override_earlier_with_warning() {
        let temp = tempfile::tempdir().unwrap();
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(
            themes_dir.join("a.toml"),
            "name = \"dup\"\nbase = \"tokyo-night\"\n[colors]\n\"bg.editor\" = \"#111111\"\n",
        )
        .unwrap();
        fs::write(
            themes_dir.join("b.toml"),
            "name = \"DUP\"\nbase = \"tokyo-night\"\n[colors]\n\"bg.editor\" = \"#222222\"\n",
        )
        .unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert_eq!(loaded.themes.len(), 1);
        let theme = loaded.themes.get("dup").unwrap();
        assert_eq!(theme.colors["bg.editor"], "#222222");
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("overrides earlier theme")),
            "{:?}",
            loaded.warnings
        );
        assert!(
            !loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("ignored"))
        );
        assert!(load_themes(&themes_dir).is_err());
    }

    #[test]
    fn invalid_duplicate_theme_name_keeps_earlier_valid_theme() {
        let temp = tempfile::tempdir().unwrap();
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(
            themes_dir.join("a.toml"),
            "name = \"dup\"\nbase = \"tokyo-night\"\n[colors]\n\"bg.editor\" = \"#111111\"\n",
        )
        .unwrap();
        fs::write(
            themes_dir.join("b.toml"),
            "name = \"dup\"\nbase = \"does-not-exist\"\n[colors]\n\"bg.editor\" = \"#222222\"\n",
        )
        .unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert_eq!(loaded.themes.len(), 1);
        let theme = loaded.themes.get("dup").unwrap();
        assert_eq!(theme.colors["bg.editor"], "#111111");
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("does-not-exist")),
            "{:?}",
            loaded.warnings
        );

        let temp = tempfile::tempdir().unwrap();
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(
            themes_dir.join("a.toml"),
            "name = \"dup\"\nbase = \"tokyo-night\"\n[colors]\n\"bg.editor\" = \"#111111\"\n",
        )
        .unwrap();
        fs::write(
            themes_dir.join("b.toml"),
            "name = \"dup\"\n[colors]\n\"bg.unknown\" = \"#222222\"\n",
        )
        .unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert_eq!(
            loaded.themes.get("dup").unwrap().colors["bg.editor"],
            "#111111"
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("unknown token")),
            "{:?}",
            loaded.warnings
        );

        fs::write(themes_dir.join("c.toml"), "name = \"   \"\n").unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(loaded.themes.contains_key("dup"));
        assert!(
            loaded.themes.contains_key("c"),
            "whitespace-only name falls back to file stem like the strict loader"
        );
    }

    #[test]
    fn rejects_non_ascii_digit_or_leading_zero_ansi_tokens() {
        let path = Path::new("bad.toml");
        for token in [
            "term.ansi.",
            "term.ansi.+1",
            "term.ansi.01",
            "term.ansi. 1",
            "term.ansi.1 ",
            "term.ansi.1a",
        ] {
            let spec = ThemeSpec {
                name: "bad".to_owned(),
                base: None,
                colors: BTreeMap::from([(token.to_owned(), "#112233".to_owned())]),
            };
            let error = validate_theme_spec(&spec, path).unwrap_err();
            assert!(
                error.to_string().contains("unknown token"),
                "{token}: {error}"
            );
        }
        for token in ["term.ansi.0", "term.ansi.9", "term.ansi.15"] {
            let spec = ThemeSpec {
                name: "ok".to_owned(),
                base: None,
                colors: BTreeMap::from([(token.to_owned(), "#112233".to_owned())]),
            };
            validate_theme_spec(&spec, path).unwrap();
        }
    }

    #[test]
    fn legacy_ai_dock_position_key_is_ignored() {
        let config: Config = toml::from_str(
            r#"
            [ui]
            ai_dock_position = "bottom"
            ai_dock_size_percent = 42
            "#,
        )
        .unwrap();
        assert_eq!(config.ui.ai_dock_size_percent, 42);

        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("config.toml"),
            "[ui]\nai_dock_position = \"bottom\"\n",
        )
        .unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("ai_dock_position")
                    && warning.contains("deprecated")),
            "{:?}",
            loaded.warnings
        );

        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("config.toml"), "[ui]\ntheme = \"nord\"\n").unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert!(
            !loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("ai_dock_position")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn validates_cell_pixel_dimensions() {
        let mut config = Config::default();
        config.terminal.cell_width_px = 0;
        assert!(config.validate().is_err());
        config.terminal.cell_width_px = 65;
        assert!(config.validate().is_err());
        config.terminal.cell_width_px = 10;
        config.terminal.cell_height_px = 20;
        assert!(config.validate().is_ok());
        config.terminal.cell_height_px = 0;
        assert!(config.validate().is_err());
        config.terminal.cell_height_px = 65;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validates_osc52_max_bytes_boundaries() {
        let mut config = Config::default();
        config.terminal.osc52_max_bytes = 0;
        config.validate().unwrap();
        config.terminal.osc52_max_bytes = 10_000_000;
        config.validate().unwrap();
        config.terminal.osc52_max_bytes = 10_000_001;
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("osc52_max_bytes"), "{error}");
        assert!(error.to_string().contains("10000000"), "{error}");
    }
}
