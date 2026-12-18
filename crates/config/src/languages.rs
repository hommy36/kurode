//! Language and LSP server configuration loaded from an optional
//! `languages.toml` file in the user config directory.
//!
//! The built-in language matrix mirrors `docs/DESIGN.md` section 6.1/8.2 and
//! can be overlaid per language without discarding unspecified fields.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ConfigError, LANGUAGES_FILE_NAME};

/// One LSP server command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LspServerConfig {
    pub cmd: String,
    pub args: Vec<String>,
}

/// Language definition used for extension matching, root detection and LSP
/// server startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LanguageConfig {
    pub extensions: Vec<String>,
    pub root_markers: Vec<String>,
    pub lsp: Option<LspServerConfig>,
    /// Optional fallback servers tried in order when the primary executable
    /// is not installed (for example `pyright-langserver` for Python).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<LspServerConfig>,
}

impl LanguageConfig {
    /// Primary server followed by any configured fallbacks.
    pub fn lsp_candidates(&self) -> Vec<&LspServerConfig> {
        self.lsp.iter().chain(self.fallbacks.iter()).collect()
    }
}

/// Parsed `languages.toml` / resolved language matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguagesConfig {
    #[serde(default)]
    pub languages: BTreeMap<String, LanguageConfig>,
}

impl Default for LanguagesConfig {
    fn default() -> Self {
        Self::builtin()
    }
}

impl LanguagesConfig {
    /// Built-in language matrix from the design document.
    pub fn builtin() -> Self {
        let server = |cmd: &str, args: &[&str]| {
            Some(LspServerConfig {
                cmd: cmd.to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            })
        };
        let mut languages = BTreeMap::new();
        languages.insert(
            "rust".to_owned(),
            LanguageConfig {
                extensions: vec!["rs".to_owned()],
                root_markers: vec!["Cargo.toml".to_owned()],
                lsp: server("rust-analyzer", &[]),
                fallbacks: Vec::new(),
            },
        );
        languages.insert(
            "typescript".to_owned(),
            LanguageConfig {
                extensions: vec![
                    "ts".to_owned(),
                    "tsx".to_owned(),
                    "mts".to_owned(),
                    "cts".to_owned(),
                ],
                root_markers: vec!["tsconfig.json".to_owned(), "package.json".to_owned()],
                lsp: server("typescript-language-server", &["--stdio"]),
                fallbacks: Vec::new(),
            },
        );
        languages.insert(
            "javascript".to_owned(),
            LanguageConfig {
                extensions: vec![
                    "js".to_owned(),
                    "jsx".to_owned(),
                    "mjs".to_owned(),
                    "cjs".to_owned(),
                ],
                root_markers: vec!["package.json".to_owned(), "jsconfig.json".to_owned()],
                lsp: server("typescript-language-server", &["--stdio"]),
                fallbacks: Vec::new(),
            },
        );
        languages.insert(
            "python".to_owned(),
            LanguageConfig {
                extensions: vec!["py".to_owned(), "pyi".to_owned()],
                root_markers: vec![
                    "pyproject.toml".to_owned(),
                    "pyrightconfig.json".to_owned(),
                    ".venv".to_owned(),
                ],
                lsp: server("basedpyright-langserver", &["--stdio"]),
                fallbacks: vec![LspServerConfig {
                    cmd: "pyright-langserver".to_owned(),
                    args: vec!["--stdio".to_owned()],
                }],
            },
        );
        languages.insert(
            "cpp".to_owned(),
            LanguageConfig {
                extensions: vec![
                    "c".to_owned(),
                    "h".to_owned(),
                    "cpp".to_owned(),
                    "hpp".to_owned(),
                    "cc".to_owned(),
                    "cxx".to_owned(),
                    "hh".to_owned(),
                    "hxx".to_owned(),
                ],
                root_markers: vec![
                    "compile_commands.json".to_owned(),
                    "CMakeLists.txt".to_owned(),
                    ".clangd".to_owned(),
                ],
                lsp: server("clangd", &["--background-index"]),
                fallbacks: Vec::new(),
            },
        );
        Self { languages }
    }

    /// Parse a `languages.toml` string, overlaying it on the built-in matrix.
    pub fn parse(input: &str) -> Result<Self, ConfigError> {
        let overlay: LanguagesConfig =
            toml::from_str(input).map_err(|error| ConfigError::Parse {
                path: PathBuf::from(LANGUAGES_FILE_NAME),
                message: error.to_string(),
            })?;
        let mut merged = Self::builtin();
        merged.overlay(overlay);
        merged.validate()?;
        Ok(merged)
    }

    /// Merge an overlay on top of this matrix. Existing languages are matched
    /// case-insensitively and keep their extensions/root markers when the
    /// overlay omits them. New language keys are normalized to lowercase.
    pub fn overlay(&mut self, overlay: LanguagesConfig) {
        for (name, incoming) in overlay.languages {
            let existing_key = if self.languages.contains_key(&name) {
                Some(name.clone())
            } else {
                self.languages
                    .keys()
                    .find(|key| key.eq_ignore_ascii_case(&name))
                    .cloned()
            };
            match existing_key {
                Some(key) => {
                    let existing = self
                        .languages
                        .get_mut(&key)
                        .expect("matched language key must exist");
                    if !incoming.extensions.is_empty() {
                        existing.extensions = incoming.extensions;
                    }
                    if !incoming.root_markers.is_empty() {
                        existing.root_markers = incoming.root_markers;
                    }
                    if incoming.lsp.is_some() {
                        existing.lsp = incoming.lsp;
                    }
                    if !incoming.fallbacks.is_empty() {
                        existing.fallbacks = incoming.fallbacks;
                    }
                }
                None => {
                    self.languages.insert(name.to_lowercase(), incoming);
                }
            }
        }
    }

    /// Validate semantic constraints of every language entry.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut seen_extensions: BTreeMap<String, String> = BTreeMap::new();
        let mut seen_names: BTreeMap<String, String> = BTreeMap::new();
        for (name, language) in &self.languages {
            if name.trim().is_empty() {
                return Err(ConfigError::Invalid(
                    "language names in languages.toml must not be empty".to_owned(),
                ));
            }
            let folded = name.to_lowercase();
            if let Some(previous) = seen_names.insert(folded, name.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate language name '{name}' (conflicts with '{previous}'; names are case-insensitive)"
                )));
            }
            if language.extensions.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "language '{name}' must define at least one extension"
                )));
            }
            let mut own_extensions = BTreeSet::new();
            for extension in &language.extensions {
                let trimmed = extension.trim();
                let normalized = normalize_extension(trimmed);
                let after_leading_dots = trimmed.trim_start_matches('.');
                if trimmed.is_empty()
                    || trimmed.contains(['/', '\\'])
                    || trimmed.chars().any(char::is_whitespace)
                    || normalized.is_empty()
                    || after_leading_dots.contains('.')
                {
                    return Err(ConfigError::Invalid(format!(
                        "language '{name}' has an invalid extension '{}'",
                        extension
                    )));
                }
                if !own_extensions.insert(normalized.clone()) {
                    return Err(ConfigError::Invalid(format!(
                        "language '{name}' lists duplicate extension '{}'",
                        extension
                    )));
                }
                if let Some(previous) = seen_extensions.insert(normalized.clone(), name.clone()) {
                    return Err(ConfigError::Invalid(format!(
                        "extension '{}' is claimed by both '{previous}' and '{name}'",
                        extension
                    )));
                }
            }
            for marker in &language.root_markers {
                if marker.trim().is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "language '{name}' has an empty root marker"
                    )));
                }
            }
            for candidate in language.lsp_candidates() {
                if candidate.cmd.trim().is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "language '{name}' has an LSP server with an empty cmd"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Find the language owning `path` based on its extension.
    pub fn language_for_path(&self, path: &Path) -> Option<(&str, &LanguageConfig)> {
        let extension = path.extension()?.to_str()?;
        let extension = normalize_extension(extension);
        self.languages.iter().find_map(|(name, language)| {
            language
                .extensions
                .iter()
                .any(|candidate| normalize_extension(candidate) == extension)
                .then_some((name.as_str(), language))
        })
    }

    /// Look up a language by its configuration key. Exact matches win, then
    /// fall back to a case-insensitive match.
    pub fn language(&self, name: &str) -> Option<&LanguageConfig> {
        if let Some(language) = self.languages.get(name) {
            return Some(language);
        }
        self.languages
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, language)| language)
    }
}

fn normalize_extension(extension: &str) -> String {
    extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

/// Load an optional `languages.toml` from `config_dir`, falling back to the
/// built-in matrix when the file is absent.
pub fn load_languages(config_dir: &Path) -> Result<LanguagesConfig, ConfigError> {
    let path = config_dir.join(LANGUAGES_FILE_NAME);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let overlay: LanguagesConfig =
                toml::from_str(&text).map_err(|error| ConfigError::Parse {
                    path: path.clone(),
                    message: error.to_string(),
                })?;
            let mut merged = LanguagesConfig::builtin();
            merged.overlay(overlay);
            merged.validate()?;
            Ok(merged)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let languages = LanguagesConfig::builtin();
            languages.validate()?;
            Ok(languages)
        }
        Err(source) => Err(ConfigError::Io { path, source }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_matrix_matches_design_defaults() {
        let languages = LanguagesConfig::builtin();
        languages.validate().unwrap();

        let (name, rust) = languages
            .language_for_path(Path::new("src/lib.rs"))
            .expect("rust mapping");
        assert_eq!(name, "rust");
        assert_eq!(rust.root_markers, vec!["Cargo.toml"]);
        let manager = rust.lsp.as_ref().unwrap();
        assert_eq!(manager.cmd, "rust-analyzer");

        let (name, ts) = languages
            .language_for_path(Path::new("app/Page.tsx"))
            .unwrap();
        assert_eq!(name, "typescript");
        assert_eq!(ts.lsp.as_ref().unwrap().cmd, "typescript-language-server");
        assert_eq!(ts.lsp.as_ref().unwrap().args, vec!["--stdio"]);

        let (name, js) = languages
            .language_for_path(Path::new("web/index.jsx"))
            .unwrap();
        assert_eq!(name, "javascript");
        assert_eq!(js.lsp.as_ref().unwrap().cmd, "typescript-language-server");

        let (name, python) = languages.language_for_path(Path::new("tool.py")).unwrap();
        assert_eq!(name, "python");
        let candidates: Vec<&str> = python
            .lsp_candidates()
            .iter()
            .map(|server| server.cmd.as_str())
            .collect();
        assert_eq!(
            candidates,
            vec!["basedpyright-langserver", "pyright-langserver"]
        );

        let (name, cpp) = languages
            .language_for_path(Path::new("native/main.cpp"))
            .unwrap();
        assert_eq!(name, "cpp");
        assert_eq!(cpp.lsp.as_ref().unwrap().cmd, "clangd");
        assert!(
            languages
                .language_for_path(Path::new("notes.txt"))
                .is_none()
        );
    }

    #[test]
    fn overriding_lsp_preserves_builtin_fallbacks_when_omitted() {
        let parsed = LanguagesConfig::parse(
            r#"
            [languages.python]
            lsp = { cmd = "basedpyright-langserver", args = ["--stdio"] }
            "#,
        )
        .unwrap();
        let python = parsed.language("python").unwrap();
        assert_eq!(python.lsp.as_ref().unwrap().cmd, "basedpyright-langserver");
        assert_eq!(
            python.fallbacks.len(),
            1,
            "omitting fallbacks must keep the built-in fallback server"
        );
        assert_eq!(python.fallbacks[0].cmd, "pyright-langserver");
    }

    #[test]
    fn parses_design_sample_and_overlays_existing_languages() {
        let parsed = LanguagesConfig::parse(
            r#"
            [languages.rust]
            lsp = { cmd = "custom-ra", args = ["--stdio"] }

            [languages.typescript]
            extensions = ["ts", "tsx", "mts"]
            root_markers = ["tsconfig.json", "package.json"]
            lsp = { cmd = "typescript-language-server", args = ["--stdio"] }

            [languages.cpp]
            extensions = ["c", "h", "cpp", "hpp", "cc"]
            root_markers = ["compile_commands.json", "CMakeLists.txt"]
            lsp = { cmd = "clangd", args = ["--background-index"] }

            [languages.moon]
            extensions = ["moon"]
            root_markers = ["moon.toml"]
            lsp = { cmd = "moon-lsp", args = ["--stdio"] }
            "#,
        )
        .unwrap();
        assert_eq!(
            parsed.language("rust").unwrap().lsp.as_ref().unwrap().cmd,
            "custom-ra"
        );
        // Unspecified fields are retained from the built-in overlay base.
        assert_eq!(parsed.language("rust").unwrap().extensions, vec!["rs"]);
        assert_eq!(
            parsed.language("rust").unwrap().root_markers,
            vec!["Cargo.toml"]
        );
        assert!(parsed.language("rust").unwrap().fallbacks.is_empty());
        let moon = parsed.language("moon").unwrap();
        assert_eq!(moon.lsp.as_ref().unwrap().cmd, "moon-lsp");
        assert_eq!(
            parsed
                .language_for_path(Path::new("probe.moon"))
                .map(|(name, _)| name),
            Some("moon")
        );
    }

    #[test]
    fn overlay_matches_existing_language_keys_case_insensitively() {
        let parsed = LanguagesConfig::parse(
            r#"
            [languages.Rust]
            lsp = { cmd = "custom-ra", args = ["--stdio"] }

            [languages.Moon]
            extensions = ["moon"]
            root_markers = ["moon.toml"]
            "#,
        )
        .unwrap();
        assert_eq!(
            parsed.languages.len(),
            LanguagesConfig::builtin().languages.len() + 1
        );
        assert!(!parsed.languages.contains_key("Rust"));
        assert!(parsed.languages.contains_key("moon"));
        let rust = parsed.language("rust").unwrap();
        assert_eq!(rust.lsp.as_ref().unwrap().cmd, "custom-ra");
        assert_eq!(rust.extensions, vec!["rs"]);
        assert_eq!(parsed.language("RUST").unwrap(), rust);
        assert_eq!(
            parsed.language("Moon").unwrap(),
            parsed.language("moon").unwrap()
        );
        assert_eq!(
            parsed
                .language_for_path(Path::new("src/lib.rs"))
                .map(|(name, _)| name),
            Some("rust")
        );
    }

    #[test]
    fn validate_rejects_case_insensitive_duplicate_language_names() {
        let mut languages = LanguagesConfig::builtin();
        languages.languages.insert(
            "Rust".to_owned(),
            LanguageConfig {
                extensions: vec!["rrs".to_owned()],
                root_markers: vec!["Cargo.toml".to_owned()],
                lsp: None,
                fallbacks: Vec::new(),
            },
        );
        let error = languages.validate().unwrap_err();
        assert!(
            error.to_string().contains("duplicate language name"),
            "{error}"
        );
    }

    #[test]
    fn language_lookup_prefers_exact_match() {
        let mut languages = LanguagesConfig::builtin();
        languages.languages.insert(
            "Rust".to_owned(),
            LanguageConfig {
                extensions: vec!["rrs".to_owned()],
                root_markers: vec!["Cargo.toml".to_owned()],
                lsp: None,
                fallbacks: Vec::new(),
            },
        );
        let exact = languages.language("Rust").unwrap();
        let folded = languages.language("rust").unwrap();
        assert_ne!(exact, folded);
        assert_eq!(folded.extensions, vec!["rs"]);
        assert_eq!(exact.extensions, vec!["rrs"]);
    }

    #[test]
    fn rejects_dot_only_and_invalid_dot_extensions() {
        for extension in [".", "...", "rs.x", ".rs.x", "  .  "] {
            let parsed = LanguagesConfig::parse(&format!(
                r#"
                [languages.moon]
                extensions = ["{extension}"]
                "#
            ));
            assert!(
                matches!(parsed, Err(ConfigError::Invalid(_))),
                "extension {extension:?} must be rejected"
            );
        }
        let parsed = LanguagesConfig::parse(
            r#"
            [languages.moon]
            extensions = [".moon"]
            "#,
        )
        .unwrap();
        assert_eq!(parsed.language("moon").unwrap().extensions, vec![".moon"]);
    }

    #[test]
    fn rejects_invalid_languages_config() {
        let invalid_cmd = LanguagesConfig::parse(
            r#"
            [languages.moon]
            extensions = ["moon"]
            lsp = { cmd = "  ", args = [] }
            "#,
        );
        assert!(matches!(invalid_cmd, Err(ConfigError::Invalid(_))));

        let empty_ext = LanguagesConfig::parse(
            r#"
            [languages.moon]
            extensions = []
            "#,
        );
        assert!(matches!(empty_ext, Err(ConfigError::Invalid(_))));

        let duplicate_ext = LanguagesConfig::parse(
            r#"
            [languages.moon]
            extensions = ["rs"]
            "#,
        );
        assert!(matches!(duplicate_ext, Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn loads_optional_languages_file_from_config_dir() {
        let temp = tempfile::tempdir().unwrap();
        let missing = load_languages(&temp.path().join("absent")).unwrap();
        assert_eq!(missing, LanguagesConfig::builtin());

        let root = temp.path();
        fs::write(
            root.join("languages.toml"),
            r#"
            [languages.rust]
            lsp = { cmd = "mock-lsp", args = ["--stdio"] }
            "#,
        )
        .unwrap();
        let loaded = load_languages(root).unwrap();
        let rust = loaded.language("rust").unwrap();
        assert_eq!(rust.lsp.as_ref().unwrap().cmd, "mock-lsp");
        assert_eq!(rust.lsp.as_ref().unwrap().args, vec!["--stdio"]);
        assert_eq!(rust.extensions, vec!["rs"]);

        fs::write(root.join("languages.toml"), "[languages.rust\nbroken").unwrap();
        assert!(matches!(
            load_languages(root),
            Err(ConfigError::Parse { .. })
        ));
    }
}
