//! Optional `keybindings.toml` loading, validation and preset rules.
//!
//! This module only provides the configuration contract, parsing, validation
//! and built-in presets; the keybinding engine and application UI wiring are
//! left to a later layer. `[[keybindings]]` entries carry `key`, `command`,
//! optional `when` and `args`, plus an optional built-in `preset`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// File name of the optional keybindings configuration.
pub const KEYBINDINGS_FILE_NAME: &str = "keybindings.toml";

/// Built-in keybinding preset names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeybindingPreset {
    Vscode,
    Vim,
    Helix,
}

impl KeybindingPreset {
    /// Built-in rules merged beneath user rules (user rules win on identical
    /// `key` + `when`).
    pub fn rules(self) -> Vec<KeybindingRule> {
        let entries: &[(&str, &str, Option<&str>)] = match self {
            Self::Vscode => &[
                ("Ctrl+P", "quick_open", None),
                ("Ctrl+Shift+P", "command_palette", None),
                ("Ctrl+Shift+F", "global_search", None),
                ("Ctrl+S", "save", None),
                ("Ctrl+B", "toggle_sidebar", None),
                ("Ctrl+F", "find", Some("editorFocus")),
                ("Alt+Up", "move_line_up", Some("editorFocus")),
                ("Alt+Down", "move_line_down", Some("editorFocus")),
            ],
            Self::Vim => &[
                ("Escape", "normal_mode", None),
                ("j", "move_down", Some("normalMode")),
                ("k", "move_up", Some("normalMode")),
                ("h", "move_left", Some("normalMode")),
                ("l", "move_right", Some("normalMode")),
                ("w", "next_word", Some("normalMode")),
                ("b", "previous_word", Some("normalMode")),
                ("i", "enter_insert_mode", Some("normalMode")),
                (":", "command_palette", Some("normalMode")),
            ],
            Self::Helix => &[
                ("Escape", "normal_mode", None),
                ("h", "move_left", Some("normalMode")),
                ("j", "move_down", Some("normalMode")),
                ("k", "move_up", Some("normalMode")),
                ("l", "move_right", Some("normalMode")),
                ("w", "next_word", Some("normalMode")),
                ("b", "previous_word", Some("normalMode")),
                ("Space", "space_mode", Some("normalMode")),
                ("/", "find", Some("normalMode")),
            ],
        };
        entries
            .iter()
            .map(|(key, command, when)| KeybindingRule {
                key: (*key).to_owned(),
                command: (*command).to_owned(),
                when: when.map(str::to_owned),
                args: None,
            })
            .collect()
    }
}

/// One keybinding rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct KeybindingRule {
    pub key: String,
    pub command: String,
    pub when: Option<String>,
    pub args: Option<toml::Value>,
}

/// Contents of `keybindings.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct KeybindingsConfig {
    #[serde(rename = "keybindings", alias = "rules")]
    pub rules: Vec<KeybindingRule>,
    pub preset: Option<KeybindingPreset>,
}

/// Result of a lenient load with duplicate/invalid rule warnings.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LoadedKeybindings {
    pub config: KeybindingsConfig,
    pub warnings: Vec<String>,
}

impl KeybindingsConfig {
    /// Merge the selected preset (if any) with explicit user rules. Rules are
    /// keyed by normalized `key` plus trimmed `when`; later entries replace
    /// earlier ones at the original position.
    pub fn effective_rules(&self) -> Vec<KeybindingRule> {
        let mut rules = self.preset.map(KeybindingPreset::rules).unwrap_or_default();
        for rule in &self.rules {
            let mut normalized = rule.clone();
            if let Ok(key) = normalize_key(&rule.key) {
                normalized.key = key;
            }
            normalized.command = normalized.command.trim().to_owned();
            normalized.when = normalized
                .when
                .as_deref()
                .map(str::trim)
                .filter(|when| !when.is_empty())
                .map(str::to_owned);
            let identity = rule_identity(&normalized);
            if let Some(existing) = rules
                .iter()
                .position(|candidate| rule_identity(candidate) == identity)
            {
                rules[existing] = normalized;
            } else {
                rules.push(normalized);
            }
        }
        rules
    }
}

fn rule_identity(rule: &KeybindingRule) -> (String, Option<String>) {
    let key = normalize_key(&rule.key).unwrap_or_else(|_| rule.key.trim().to_owned());
    let when = rule
        .when
        .as_deref()
        .map(str::trim)
        .filter(|when| !when.is_empty())
        .map(str::to_owned);
    (key, when)
}

/// Normalize a chord such as `ctrl+shift+p` to `Ctrl+Shift+P`.
pub fn normalize_key(key: &str) -> Result<String, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("keybinding key must not be empty".to_owned());
    }
    let (modifier_part, main_raw): (&str, &str) = if trimmed == "+" {
        ("", "+")
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        (prefix, "+")
    } else {
        match trimmed.rfind('+') {
            Some(index) => (&trimmed[..index], trimmed[index + 1..].trim()),
            None => ("", trimmed),
        }
    };
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;
    let mut has_meta = false;
    let mut has_super = false;
    if !modifier_part.is_empty() {
        for raw in modifier_part.split('+') {
            let modifier = raw.trim();
            if modifier.is_empty() {
                return Err(format!("invalid keybinding key '{key}': empty modifier"));
            }
            match modifier.to_ascii_lowercase().as_str() {
                "ctrl" => {
                    if has_ctrl {
                        return Err(format!("duplicate Ctrl modifier in '{key}'"));
                    }
                    has_ctrl = true;
                }
                "alt" => {
                    if has_alt {
                        return Err(format!("duplicate Alt modifier in '{key}'"));
                    }
                    has_alt = true;
                }
                "shift" => {
                    if has_shift {
                        return Err(format!("duplicate Shift modifier in '{key}'"));
                    }
                    has_shift = true;
                }
                "meta" => {
                    if has_meta {
                        return Err(format!("duplicate Meta modifier in '{key}'"));
                    }
                    has_meta = true;
                }
                "super" => {
                    if has_super {
                        return Err(format!("duplicate Super modifier in '{key}'"));
                    }
                    has_super = true;
                }
                other => {
                    return Err(format!("unknown modifier '{other}' in '{key}'"));
                }
            }
        }
    }
    if main_raw.is_empty() {
        return Err(format!("keybinding key '{key}' is missing a main key"));
    }
    let has_modifiers = modifier_part.split('+').any(|part| !part.trim().is_empty());
    let main = normalize_main_key(main_raw, has_modifiers)?;
    let mut modifiers = Vec::new();
    if has_ctrl {
        modifiers.push("Ctrl");
    }
    if has_alt {
        modifiers.push("Alt");
    }
    if has_shift {
        modifiers.push("Shift");
    }
    if has_meta {
        modifiers.push("Meta");
    }
    if has_super {
        modifiers.push("Super");
    }
    if modifiers.is_empty() {
        Ok(main)
    } else {
        Ok(format!("{}+{main}", modifiers.join("+")))
    }
}

fn normalize_main_key(main: &str, has_modifiers: bool) -> Result<String, String> {
    let mut chars = main.chars();
    let (Some(first), None) = (chars.next(), chars.next()) else {
        let named: &str = match main.to_ascii_lowercase().as_str() {
            "escape" | "esc" => "Escape",
            "enter" | "return" => "Enter",
            "tab" => "Tab",
            "space" => "Space",
            "backspace" => "Backspace",
            "delete" | "del" => "Delete",
            "insert" | "ins" => "Insert",
            "home" => "Home",
            "end" => "End",
            "pageup" => "PageUp",
            "pagedown" => "PageDown",
            "up" => "Up",
            "down" => "Down",
            "left" => "Left",
            "right" => "Right",
            other => {
                if let Some(number) = other.strip_prefix('f')
                    && let Ok(value) = number.parse::<u8>()
                    && (1..=12).contains(&value)
                {
                    return Ok(format!("F{value}"));
                }
                return Err(format!("unknown key name '{main}'"));
            }
        };
        return Ok(named.to_owned());
    };
    if first.is_control() {
        return Err("key must not be a control character".to_owned());
    }
    let mut normalized = String::new();
    normalized.push(if has_modifiers && first.is_ascii_lowercase() {
        first.to_ascii_uppercase()
    } else {
        first
    });
    Ok(normalized)
}

/// Lightweight structural validation of a `when` clause.
pub fn validate_when(expression: &str) -> Result<(), String> {
    let tokens = tokenize_when(expression)?;
    if tokens.is_empty() {
        return Err("when expression must not be empty".to_owned());
    }
    let mut parser = WhenParser {
        tokens: &tokens,
        index: 0,
    };
    parser.parse_or()?;
    if parser.index != tokens.len() {
        return Err("unexpected trailing tokens in when expression".to_owned());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WhenToken {
    Value,
    LParen,
    RParen,
    Not,
    And,
    Or,
    Eq,
    Ne,
}

fn tokenize_when(expression: &str) -> Result<Vec<WhenToken>, String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = expression.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        if ch.is_control() {
            return Err("when expression contains a control character".to_owned());
        }
        match ch {
            '(' => {
                tokens.push(WhenToken::LParen);
                index += 1;
            }
            ')' => {
                tokens.push(WhenToken::RParen);
                index += 1;
            }
            '&' => {
                if chars.get(index + 1) != Some(&'&') {
                    return Err("expected '&&' in when expression".to_owned());
                }
                tokens.push(WhenToken::And);
                index += 2;
            }
            '|' => {
                if chars.get(index + 1) != Some(&'|') {
                    return Err("expected '||' in when expression".to_owned());
                }
                tokens.push(WhenToken::Or);
                index += 2;
            }
            '=' => {
                if chars.get(index + 1) != Some(&'=') {
                    return Err("expected '==' in when expression".to_owned());
                }
                tokens.push(WhenToken::Eq);
                index += 2;
            }
            '!' => {
                if chars.get(index + 1) == Some(&'=') {
                    tokens.push(WhenToken::Ne);
                    index += 2;
                } else {
                    tokens.push(WhenToken::Not);
                    index += 1;
                }
            }
            '"' | '\'' => {
                let quote = ch;
                index += 1;
                let mut closed = false;
                while index < chars.len() {
                    let current = chars[index];
                    if current == '\\' {
                        index += 2;
                        continue;
                    }
                    if current.is_control() && !matches!(current, '\t' | '\n' | '\r') {
                        return Err(
                            "when expression string contains a control character".to_owned()
                        );
                    }
                    index += 1;
                    if current == quote {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return Err("unterminated string in when expression".to_owned());
                }
                tokens.push(WhenToken::Value);
            }
            '<' | '>' => {
                return Err("unsupported comparison operator in when expression".to_owned());
            }
            _ => {
                let start = index;
                while index < chars.len() {
                    let current = chars[index];
                    if current.is_whitespace()
                        || matches!(
                            current,
                            '(' | ')' | '!' | '&' | '|' | '=' | '\'' | '"' | '<' | '>'
                        )
                    {
                        break;
                    }
                    if current.is_control() {
                        return Err("when expression contains a control character".to_owned());
                    }
                    index += 1;
                }
                if index == start {
                    return Err("unexpected character in when expression".to_owned());
                }
                tokens.push(WhenToken::Value);
            }
        }
    }
    Ok(tokens)
}

struct WhenParser<'a> {
    tokens: &'a [WhenToken],
    index: usize,
}

impl WhenParser<'_> {
    fn peek(&self) -> Option<&WhenToken> {
        self.tokens.get(self.index)
    }

    fn parse_or(&mut self) -> Result<(), String> {
        self.parse_and()?;
        while self.peek() == Some(&WhenToken::Or) {
            self.index += 1;
            self.parse_and()?;
        }
        Ok(())
    }

    fn parse_and(&mut self) -> Result<(), String> {
        self.parse_unary()?;
        while self.peek() == Some(&WhenToken::And) {
            self.index += 1;
            self.parse_unary()?;
        }
        Ok(())
    }

    fn parse_unary(&mut self) -> Result<(), String> {
        if self.peek() == Some(&WhenToken::Not) {
            self.index += 1;
            return self.parse_unary();
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<(), String> {
        match self.peek() {
            Some(WhenToken::Value) => {
                self.index += 1;
                if matches!(self.peek(), Some(WhenToken::Eq | WhenToken::Ne)) {
                    self.index += 1;
                    if self.peek() != Some(&WhenToken::Value) {
                        return Err("expected value after comparison in when expression".to_owned());
                    }
                    self.index += 1;
                } else if matches!(self.peek(), Some(WhenToken::Value)) {
                    return Err(
                        "unexpected value in when expression (missing operator?)".to_owned()
                    );
                }
                Ok(())
            }
            Some(WhenToken::LParen) => {
                self.index += 1;
                self.parse_or()?;
                if self.peek() != Some(&WhenToken::RParen) {
                    return Err("unmatched '(' in when expression".to_owned());
                }
                self.index += 1;
                Ok(())
            }
            Some(WhenToken::RParen) => Err("unexpected ')' in when expression".to_owned()),
            Some(WhenToken::And | WhenToken::Or) => {
                Err("missing operand in when expression".to_owned())
            }
            Some(WhenToken::Eq | WhenToken::Ne) => {
                Err("comparison without left operand in when expression".to_owned())
            }
            Some(WhenToken::Not) => unreachable!("handled by parse_unary"),
            None => Err("incomplete when expression".to_owned()),
        }
    }
}

/// Parse and strictly validate a `keybindings.toml` document.
pub fn parse(input: &str) -> Result<KeybindingsConfig, ConfigError> {
    let mut config: KeybindingsConfig =
        toml::from_str(input).map_err(|error| ConfigError::Parse {
            path: PathBuf::from(KEYBINDINGS_FILE_NAME),
            message: error.to_string(),
        })?;
    let mut normalized_rules: Vec<KeybindingRule> = Vec::new();
    for (index, rule) in config.rules.iter().enumerate() {
        let normalized = validate_rule(index, rule)?;
        let identity = rule_identity(&normalized);
        if let Some(existing) = normalized_rules
            .iter()
            .position(|candidate| rule_identity(candidate) == identity)
        {
            normalized_rules[existing] = normalized;
        } else {
            normalized_rules.push(normalized);
        }
    }
    config.rules = normalized_rules;
    Ok(config)
}

fn validate_rule(index: usize, rule: &KeybindingRule) -> Result<KeybindingRule, ConfigError> {
    let invalid = |message: String| {
        Err(ConfigError::Invalid(format!(
            "keybindings[{index}]: {message}"
        )))
    };
    let key = match normalize_key(&rule.key) {
        Ok(key) => key,
        Err(message) => return invalid(message),
    };
    let command = rule.command.trim();
    if command.is_empty() {
        return invalid("command must not be empty".to_owned());
    }
    let when = rule
        .when
        .as_deref()
        .map(str::trim)
        .filter(|when| !when.is_empty())
        .map(str::to_owned);
    if let Some(when) = when.as_deref()
        && let Err(message) = validate_when(when)
    {
        return invalid(format!("invalid when expression: {message}"));
    }
    Ok(KeybindingRule {
        key,
        command: command.to_owned(),
        when,
        args: rule.args.clone(),
    })
}

/// Load `keybindings.toml`. A missing file yields an empty default. TOML and
/// unknown-field errors are returned; semantically invalid rules are skipped
/// with warnings, and duplicate `key` + `when` rules keep the later entry.
pub fn load_from_dir(config_dir: &Path) -> Result<LoadedKeybindings, ConfigError> {
    let path = config_dir.join(KEYBINDINGS_FILE_NAME);
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedKeybindings::default());
        }
        Err(source) => {
            return Err(ConfigError::Io { path, source });
        }
    };
    let parsed: KeybindingsConfig =
        toml::from_str(&contents).map_err(|error| ConfigError::Parse {
            path: path.clone(),
            message: error.to_string(),
        })?;
    let mut config = KeybindingsConfig {
        rules: Vec::new(),
        preset: parsed.preset,
    };
    let mut warnings = Vec::new();
    let mut seen: BTreeMap<(String, Option<String>), usize> = BTreeMap::new();
    for (index, rule) in parsed.rules.iter().enumerate() {
        let normalized = match validate_rule(index, rule) {
            Ok(rule) => rule,
            Err(error) => {
                warnings.push(format!("{}: {error}; rule ignored", KEYBINDINGS_FILE_NAME));
                continue;
            }
        };
        let identity = rule_identity(&normalized);
        if let Some(existing) = seen.get(&identity).copied() {
            warnings.push(format!(
                "{}: duplicate keybinding '{}'{} at index {}; later rule overrides earlier one",
                KEYBINDINGS_FILE_NAME,
                normalized.key,
                normalized
                    .when
                    .as_deref()
                    .map(|when| format!(" (when: {when})"))
                    .unwrap_or_default(),
                index
            ));
            config.rules[existing] = normalized;
        } else {
            seen.insert(identity, config.rules.len());
            config.rules.push(normalized);
        }
    }
    Ok(LoadedKeybindings { config, warnings })
}

/// Never-failing variant used by callers that prefer warnings over errors.
pub fn load_lenient(config_dir: &Path) -> LoadedKeybindings {
    match load_from_dir(config_dir) {
        Ok(loaded) => loaded,
        Err(error) => LoadedKeybindings {
            config: KeybindingsConfig::default(),
            warnings: vec![format!(
                "{KEYBINDINGS_FILE_NAME}: {error}; using empty keybindings"
            )],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, text: &str) {
        fs::write(dir.join(KEYBINDINGS_FILE_NAME), text).unwrap();
    }

    #[test]
    fn normalizes_modifiers_and_key_names() {
        assert_eq!(normalize_key("ctrl+shift+p").unwrap(), "Ctrl+Shift+P");
        assert_eq!(normalize_key("Shift+Ctrl+Down").unwrap(), "Ctrl+Shift+Down");
        assert_eq!(normalize_key("alt+f5").unwrap(), "Alt+F5");
        assert_eq!(normalize_key("space").unwrap(), "Space");
        assert_eq!(normalize_key("escape").unwrap(), "Escape");
        assert_eq!(normalize_key("Ctrl++").unwrap(), "Ctrl++");
        assert_eq!(normalize_key("j").unwrap(), "j");
        assert_eq!(normalize_key("Ctrl+/").unwrap(), "Ctrl+/");
    }

    #[test]
    fn rejects_invalid_keys() {
        for key in [
            "",
            "   ",
            "Hyper+P",
            "Ctrl",
            "Ctrl+",
            "Ctrl+Ctrl+P",
            "F13",
            "UnknownKey",
            "Ctrl+Ctrl",
        ] {
            assert!(normalize_key(key).is_err(), "{key:?} should be rejected");
        }
    }

    #[test]
    fn validates_when_expressions() {
        for expression in [
            "editorFocus",
            "editorFocus && !findOpen",
            "(editorFocus || terminalFocus) && editorLangId == 'rust'",
            "config.ui.mode != \"insert\"",
            "resourceExtname == .rs && enabled",
            "! (a || b)",
        ] {
            assert!(validate_when(expression).is_ok(), "{expression:?}");
        }
        for expression in [
            "",
            "   ",
            "(editorFocus",
            "editorFocus)",
            "editorFocus &&",
            "&& editorFocus",
            "editorFocus == \"unterminated",
            "editorFocus = true",
            "editorFocus & terminalFocus",
            "editorFocus && || terminalFocus",
            "editorFocus < terminalFocus",
            "editorFocus && \u{0}terminalFocus",
        ] {
            assert!(
                validate_when(expression).is_err(),
                "{expression:?} should be rejected"
            );
        }
    }

    #[test]
    fn parse_normalizes_and_validates_without_mutating_source() {
        let input = r#"
preset = "vscode"

[[keybindings]]
key = "ctrl+shift+p"
command = " command_palette "
when = " editorFocus && !findOpen "
args = { reuse = true }

[[keybindings]]
key = "f5"
command = "continue"
"#;
        let config = parse(input).unwrap();
        assert_eq!(config.preset, Some(KeybindingPreset::Vscode));
        assert_eq!(config.rules[0].key, "Ctrl+Shift+P");
        assert_eq!(config.rules[0].command, "command_palette");
        assert_eq!(
            config.rules[0].when.as_deref(),
            Some("editorFocus && !findOpen")
        );
        assert!(config.rules[0].args.is_some());
        assert_eq!(config.rules[1].key, "F5");

        assert!(parse("[[keybindings]]\nkey = 'nope+x'\ncommand = 'a'\n").is_err());
        assert!(parse("[[keybindings]]\nkey = 'Ctrl+P'\ncommand = ''\n").is_err());
        assert!(parse("[[keybindings]]\nkey = 'Ctrl+P'\ncommand = 'a'\nwhen = '(x'\n").is_err());
        assert!(parse("unknown = true").is_err());
        assert!(parse("[[keybindings]]\nkey = 5\ncommand = 'a'\n").is_err());
    }

    #[test]
    fn load_missing_file_is_default_and_damaged_file_warns_leniently() {
        let temp = tempfile::tempdir().unwrap();
        let loaded = load_from_dir(temp.path()).unwrap();
        assert_eq!(loaded.config, KeybindingsConfig::default());
        assert!(loaded.warnings.is_empty());

        let bad = tempfile::tempdir().unwrap();
        write(bad.path(), "preset = 'bogus'");
        assert!(load_from_dir(bad.path()).is_err());
        let lenient = load_lenient(bad.path());
        assert_eq!(lenient.config, KeybindingsConfig::default());
        assert_eq!(lenient.warnings.len(), 1);
        assert!(lenient.warnings[0].contains("keybindings.toml"));
    }

    #[test]
    fn load_reports_duplicates_and_skips_invalid_rules() {
        let temp = tempfile::tempdir().unwrap();
        let text = r#"
[[keybindings]]
key = "ctrl+p"
command = "first"

[[keybindings]]
key = "Ctrl+S"
command = "save"

[[keybindings]]
key = "ctrl+p"
command = "last"

[[keybindings]]
key = "Bad+Key"
command = "bad"

[[keybindings]]
key = "Alt+X"
command = "ok"
when = "editorFocus &&"
"#;
        write(temp.path(), text);
        let loaded = load_from_dir(temp.path()).unwrap();
        assert_eq!(loaded.config.rules.len(), 2);
        assert_eq!(loaded.config.rules[0].key, "Ctrl+P");
        assert_eq!(loaded.config.rules[0].command, "last");
        assert_eq!(loaded.config.rules[1].key, "Ctrl+S");
        assert_eq!(loaded.warnings.len(), 3, "{:?}", loaded.warnings);
        assert!(loaded.warnings[0].contains("duplicate"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("Bad+Key") || warning.contains("ignored"))
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("when"))
        );
        assert_eq!(
            fs::read_to_string(temp.path().join(KEYBINDINGS_FILE_NAME)).unwrap(),
            text
        );
    }

    #[test]
    fn effective_rules_merge_preset_then_override_in_place() {
        let config = KeybindingsConfig {
            preset: Some(KeybindingPreset::Vscode),
            rules: vec![
                KeybindingRule {
                    key: "ctrl+p".to_owned(),
                    command: "custom_quick_open".to_owned(),
                    when: None,
                    args: None,
                },
                KeybindingRule {
                    key: "Ctrl+G".to_owned(),
                    command: "goto_line".to_owned(),
                    when: None,
                    args: None,
                },
            ],
        };
        let rules = config.effective_rules();
        assert_eq!(rules[0].key, "Ctrl+P");
        assert_eq!(rules[0].command, "custom_quick_open");
        let preset_count = KeybindingPreset::Vscode.rules().len();
        assert_eq!(rules.len(), preset_count + 1);
        assert_eq!(rules.last().unwrap().command, "goto_line");
        for preset in [
            KeybindingPreset::Vscode,
            KeybindingPreset::Vim,
            KeybindingPreset::Helix,
        ] {
            let preset_rules = preset.rules();
            assert!(!preset_rules.is_empty());
            for rule in preset_rules {
                assert_eq!(normalize_key(&rule.key).unwrap(), rule.key);
                assert!(!rule.command.is_empty());
                if let Some(when) = rule.when.as_deref() {
                    assert!(validate_when(when).is_ok(), "{when:?}");
                }
            }
        }
    }
}
