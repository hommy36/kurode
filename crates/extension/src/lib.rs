//! Extension manifest model, validation and registry.
//!
//! Extensions are static declarations bundled with the host: a manifest
//! contributes languages (extensions, root markers, LSP server commands and
//! language-id mappings) on top of the built-in language matrix.

use std::collections::{BTreeMap, BTreeSet};

use kurode_config::{ConfigError, LanguageConfig, LanguagesConfig, LspServerConfig};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// File name of an extension manifest.
pub const EXTENSION_MANIFEST_FILE: &str = "extension.toml";

/// Errors raised while parsing or validating extension manifests.
#[derive(Debug, Error)]
pub enum ExtensionError {
    #[error("failed to parse extension manifest: {message}")]
    Parse { message: String },
    #[error("invalid extension manifest: {0}")]
    Invalid(String),
}

/// Parsed `extension.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ExtensionManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub activation: Vec<String>,
    pub languages: Vec<LanguageContribution>,
}

/// Language contributed by an extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LanguageContribution {
    pub id: String,
    pub extensions: Vec<String>,
    pub root_markers: Vec<String>,
    pub lsp: Option<LspServerContribution>,
    pub fallbacks: Vec<LspServerContribution>,
    pub language_ids: BTreeMap<String, String>,
}

/// LSP server command line contributed by an extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LspServerContribution {
    pub cmd: String,
    pub args: Vec<String>,
}

/// Parse and validate an `extension.toml` document.
pub fn parse_manifest(source: &str) -> Result<ExtensionManifest, ExtensionError> {
    let manifest: ExtensionManifest =
        toml::from_str(source).map_err(|error| ExtensionError::Parse {
            message: error.to_string(),
        })?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &ExtensionManifest) -> Result<(), ExtensionError> {
    validate_id(&manifest.id)?;
    if manifest.name.trim().is_empty() {
        return Err(ExtensionError::Invalid(
            "extension name must not be empty".to_owned(),
        ));
    }
    let mut seen_activations: BTreeSet<String> = BTreeSet::new();
    for (index, activation) in manifest.activation.iter().enumerate() {
        if activation.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' activation[{index}] must not be empty",
                manifest.id
            )));
        }
        if activation.trim() != activation {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' activation[{index}] '{activation}' must not have leading or trailing whitespace",
                manifest.id
            )));
        }
        let payload = activation
            .strip_prefix("onLanguage:")
            .or_else(|| activation.strip_prefix("onWorkspaceContains:"))
            .ok_or_else(|| {
                ExtensionError::Invalid(format!(
                    "extension '{}' activation[{index}] '{activation}' must start with 'onLanguage:' or 'onWorkspaceContains:'",
                    manifest.id
                ))
            })?;
        if payload.is_empty() || payload.trim() != payload {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' activation[{index}] '{activation}' must have a non-empty payload without leading or trailing whitespace",
                manifest.id
            )));
        }
        if !seen_activations.insert(activation.clone()) {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' lists activation '{activation}' more than once",
                manifest.id
            )));
        }
    }
    let mut seen_languages: BTreeSet<String> = BTreeSet::new();
    for (index, language) in manifest.languages.iter().enumerate() {
        let id = &language.id;
        if id.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' languages[{index}] has an empty id",
                manifest.id
            )));
        }
        if id.trim() != id || !is_valid_language_id(id) {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' languages[{index}] id '{id}' must be a lowercase language id matching [a-z][a-z0-9_-]* without surrounding whitespace",
                manifest.id
            )));
        }
        if !seen_languages.insert(id.to_ascii_lowercase()) {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' defines language '{id}' more than once",
                manifest.id
            )));
        }
    }
    let mut languages = LanguagesConfig::builtin();
    languages
        .overlay(manifest_languages(manifest)?)
        .map_err(config_error_to_extension)?;
    languages.validate().map_err(config_error_to_extension)?;
    Ok(())
}

fn is_valid_language_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_lowercase())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
}

fn config_error_to_extension(error: ConfigError) -> ExtensionError {
    ExtensionError::Invalid(error.to_string())
}

fn validate_id(id: &str) -> Result<(), ExtensionError> {
    if id.trim().is_empty() {
        return Err(ExtensionError::Invalid(
            "extension id must not be empty".to_owned(),
        ));
    }
    let mut chars = id.chars();
    let first = chars.next().expect("non-empty id checked above");
    if !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
    {
        return Err(ExtensionError::Invalid(format!(
            "extension id '{id}' must start with a lowercase letter or digit and contain only lowercase letters, digits, '.', '_' or '-'"
        )));
    }
    Ok(())
}

fn manifest_languages(manifest: &ExtensionManifest) -> Result<LanguagesConfig, ExtensionError> {
    let mut languages = BTreeMap::new();
    for contribution in &manifest.languages {
        let id = contribution.id.trim();
        if id.is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "extension '{}' has a language with an empty id",
                manifest.id
            )));
        }
        languages.insert(id.to_owned(), language_config(contribution));
    }
    Ok(LanguagesConfig { languages })
}

fn language_config(contribution: &LanguageContribution) -> LanguageConfig {
    let convert = |server: &LspServerContribution| LspServerConfig {
        cmd: server.cmd.clone(),
        args: server.args.clone(),
    };
    LanguageConfig {
        extensions: contribution.extensions.clone(),
        root_markers: contribution.root_markers.clone(),
        lsp: contribution.lsp.as_ref().map(convert),
        fallbacks: contribution.fallbacks.iter().map(convert).collect(),
        language_ids: contribution.language_ids.clone(),
    }
}

/// Ordered collection of validated extension manifests.
#[derive(Debug, Clone, Default)]
pub struct ExtensionRegistry {
    manifests: Vec<ExtensionManifest>,
}

impl ExtensionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse, validate and register a manifest source.
    pub fn register_source(&mut self, source: &str) -> Result<&ExtensionManifest, ExtensionError> {
        let manifest = parse_manifest(source)?;
        self.register_manifest(manifest)
    }

    /// Validate and register a manifest; duplicate ids and language
    /// conflicts are rejected without modifying the registry.
    pub fn register_manifest(
        &mut self,
        manifest: ExtensionManifest,
    ) -> Result<&ExtensionManifest, ExtensionError> {
        validate_manifest(&manifest)?;
        if self
            .manifests
            .iter()
            .any(|existing| existing.id == manifest.id)
        {
            return Err(ExtensionError::Invalid(format!(
                "duplicate extension id '{}'",
                manifest.id
            )));
        }
        let mut candidate = self.manifests.clone();
        candidate.push(manifest);
        build_languages_config(&candidate)?;
        self.manifests = candidate;
        self.manifests
            .last()
            .ok_or_else(|| ExtensionError::Invalid("extension registry is empty".to_owned()))
    }

    pub fn manifests(&self) -> &[ExtensionManifest] {
        &self.manifests
    }

    /// Built-in language matrix overlaid with every registered extension.
    pub fn languages_config(&self) -> Result<LanguagesConfig, ExtensionError> {
        build_languages_config(&self.manifests)
    }
}

fn build_languages_config(
    manifests: &[ExtensionManifest],
) -> Result<LanguagesConfig, ExtensionError> {
    let mut languages = LanguagesConfig::builtin();
    for manifest in manifests {
        languages
            .overlay(manifest_languages(manifest)?)
            .map_err(config_error_to_extension)?;
    }
    languages.validate().map_err(config_error_to_extension)?;
    Ok(languages)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPP_SOURCE: &str = r#"
id = "kurode.cpp"
name = "C/C++"
version = "0.1.0"
description = "C and C++ language support backed by clangd"
activation = ["onLanguage:cpp"]

[[languages]]
id = "cpp"
extensions = ["c", "h", "cpp", "hpp", "cc", "cxx", "hh", "hxx", "inl"]
root_markers = ["compile_commands.json", "build/compile_commands.json", "CMakeLists.txt", ".clangd", "compile_flags.txt"]

[languages.lsp]
cmd = "clangd"
args = ["--background-index"]

[languages.language_ids]
"*" = "cpp"
"c" = "c"
"h" = "cpp"
"#;

    const CMAKE_SOURCE: &str = r#"
id = "kurode.cmake"
name = "CMake"
version = "0.1.0"
description = "CMake project discovery and build tasks"
activation = ["onWorkspaceContains:CMakeLists.txt", "onWorkspaceContains:CMakePresets.json"]
"#;

    #[test]
    fn parses_cpp_manifest_with_nested_tables() {
        let manifest = parse_manifest(CPP_SOURCE).unwrap();
        assert_eq!(manifest.id, "kurode.cpp");
        assert_eq!(manifest.activation, vec!["onLanguage:cpp"]);
        assert_eq!(manifest.languages.len(), 1);
        let cpp = &manifest.languages[0];
        assert_eq!(cpp.id, "cpp");
        assert!(cpp.extensions.contains(&"inl".to_owned()));
        let lsp = cpp.lsp.as_ref().unwrap();
        assert_eq!(lsp.cmd, "clangd");
        assert_eq!(lsp.args, vec!["--background-index"]);
        assert_eq!(cpp.language_ids["*"], "cpp");
        assert_eq!(cpp.language_ids["c"], "c");
        assert_eq!(cpp.language_ids["h"], "cpp");
    }

    #[test]
    fn parses_cmake_manifest() {
        let manifest = parse_manifest(CMAKE_SOURCE).unwrap();
        assert_eq!(manifest.id, "kurode.cmake");
        assert_eq!(manifest.name, "CMake");
        assert!(manifest.languages.is_empty());
        assert_eq!(manifest.activation.len(), 2);
    }

    #[test]
    fn rejects_invalid_or_duplicate_ids() {
        let invalid = [
            r#"id = ""
name = "x""#,
            r#"id = "-bad"
name = "x""#,
            r#"id = "Bad"
name = "x""#,
            r#"id = "has space"
name = "x""#,
            r#"id = "kurode.x"
name = " ""#,
            r#"id = "kurode.x"
name = "x"
activation = [""]"#,
            r#"id = "kurode.x"
name = "x"
[[languages]]
id = """#,
            r#"id = "kurode.x"
name = "x"
[[languages]]
id = "cpp"
extensions = ["cpp"]
[[languages]]
id = "CPP"
extensions = ["cxx"]"#,
        ];
        for source in invalid {
            let error = parse_manifest(source).unwrap_err();
            assert!(
                matches!(error, ExtensionError::Invalid(_)),
                "{source:?}: {error}"
            );
        }
        assert!(matches!(
            parse_manifest("not = [valid"),
            Err(ExtensionError::Parse { .. })
        ));
    }

    #[test]
    fn rejects_invalid_and_duplicate_activations() {
        let invalid_activations = [
            "\"\"",
            "\"   \"",
            "\"onLanguage:\"",
            "\"onLanguage: cpp\"",
            "\"onLanguage:cpp \"",
            "\" onLanguage:cpp\"",
            "\"onWorkspaceContains:\"",
            "\"onWorkspaceContains: CMakeLists.txt\"",
            "\"onLanguage\"",
            "\"unknown:cpp\"",
            "\"onlanguage:cpp\"",
        ];
        for activation in invalid_activations {
            let source = format!(
                r#"
                id = "kurode.bad"
                name = "Bad"
                activation = [{activation}]
                "#
            );
            let error = parse_manifest(&source).unwrap_err();
            assert!(
                matches!(error, ExtensionError::Invalid(_)),
                "{activation}: {error}"
            );
        }

        let duplicate = parse_manifest(
            r#"
            id = "kurode.bad"
            name = "Bad"
            activation = ["onLanguage:cpp", "onLanguage:cpp"]
            "#,
        )
        .unwrap_err();
        assert!(
            duplicate.to_string().contains("more than once"),
            "{duplicate}"
        );

        let valid = parse_manifest(
            r#"
            id = "kurode.ok"
            name = "Ok"
            activation = ["onLanguage:cpp", "onWorkspaceContains:CMakeLists.txt"]
            "#,
        )
        .unwrap();
        assert_eq!(valid.activation.len(), 2);
    }

    #[test]
    fn rejects_invalid_language_ids_and_language_ids_maps() {
        for id in [
            "Cpp", "cpp ", " cpp", "-cpp", "_cpp", "1cpp", "c.pp", "cpp lang",
        ] {
            let source = format!(
                r#"
                id = "kurode.bad"
                name = "Bad"
                [[languages]]
                id = "{id}"
                extensions = ["x"]
                "#
            );
            let error = parse_manifest(&source).unwrap_err();
            assert!(
                matches!(error, ExtensionError::Invalid(_)),
                "id {id:?}: {error}"
            );
        }

        let invalid_maps = [
            (
                "undeclared extension key",
                r#""h" = "cpp""#,
                r#"extensions = ["cpp"]"#,
            ),
            (
                "value with whitespace",
                r#""cpp" = "c pp""#,
                r#"extensions = ["cpp"]"#,
            ),
            (
                "duplicate normalized keys",
                r#""h" = "cpp"
                   "H" = "cpp""#,
                r#"extensions = ["cpp", "h"]"#,
            ),
            ("dot-only key", r#""." = "cpp""#, r#"extensions = ["cpp"]"#),
        ];
        for (label, ids, extensions) in invalid_maps {
            let source = format!(
                r#"
                id = "kurode.bad"
                name = "Bad"
                [[languages]]
                id = "cpp"
                {extensions}
                [languages.language_ids]
                {ids}
                "#
            );
            let error = parse_manifest(&source).unwrap_err();
            assert!(
                matches!(error, ExtensionError::Invalid(_)),
                "{label}: {error}"
            );
        }
    }

    #[test]
    fn normalizes_language_ids_from_manifest_overlay() {
        let source = r#"
            id = "kurode.moon"
            name = "Moon"
            activation = ["onLanguage:moon"]
            [[languages]]
            id = "moon"
            extensions = ["moon"]
            [languages.language_ids]
            " .MOON " = " moon-id "
            "*" = " moon "
        "#;
        let mut registry = ExtensionRegistry::new();
        registry.register_source(source).unwrap();
        let languages = registry.languages_config().unwrap();
        let moon = languages.language("moon").unwrap();
        assert_eq!(
            moon.language_ids.get("moon").map(String::as_str),
            Some("moon-id")
        );
        assert_eq!(moon.language_ids.get("*").map(String::as_str), Some("moon"));
        assert_eq!(moon.language_ids.len(), 2);
    }

    #[test]
    fn rejects_duplicate_registration_without_mutating_registry() {
        let mut registry = ExtensionRegistry::new();
        let first = registry.register_source(CPP_SOURCE).unwrap();
        assert_eq!(first.id, "kurode.cpp");
        let error = registry.register_source(CPP_SOURCE).unwrap_err();
        assert!(error.to_string().contains("duplicate"), "{error}");
        assert_eq!(registry.manifests().len(), 1);
    }

    #[test]
    fn language_ids_and_extensions_merge_from_registry() {
        let mut registry = ExtensionRegistry::new();
        registry.register_source(CPP_SOURCE).unwrap();
        registry.register_source(CMAKE_SOURCE).unwrap();
        let languages = registry.languages_config().unwrap();

        let cpp = languages.language("cpp").unwrap();
        assert_eq!(cpp.lsp.as_ref().unwrap().cmd, "clangd");
        assert!(cpp.extensions.contains(&"inl".to_owned()));
        assert_eq!(cpp.language_ids["*"], "cpp");
        assert_eq!(cpp.language_ids["h"], "cpp");
        assert_eq!(
            languages
                .language_for_path(std::path::Path::new("src/main.cpp"))
                .map(|(name, _)| name),
            Some("cpp")
        );
        assert_eq!(
            languages
                .language_for_path(std::path::Path::new("include/a.h"))
                .map(|(name, _)| name),
            Some("cpp")
        );
        for core in ["rust", "typescript", "javascript", "python"] {
            assert!(languages.language(core).is_some(), "missing {core}");
        }
        assert_eq!(registry.manifests().len(), 2);
    }

    #[test]
    fn language_conflict_does_not_partially_register() {
        let mut registry = ExtensionRegistry::new();
        registry.register_source(CPP_SOURCE).unwrap();
        let conflicting = r#"
id = "kurode.conflict"
name = "Conflict"
[[languages]]
id = "other"
extensions = ["cpp"]
"#;
        let error = registry.register_source(conflicting).unwrap_err();
        assert!(matches!(error, ExtensionError::Invalid(_)), "{error}");
        assert_eq!(registry.manifests().len(), 1);
        assert!(
            registry
                .languages_config()
                .unwrap()
                .language("other")
                .is_none()
        );
    }
}
