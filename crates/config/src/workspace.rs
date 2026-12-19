//! Optional `.kurode/workspace.toml` multi-root workspace model.
//!
//! This module only provides the configuration model, parsing and validation
//! baseline; multi-root workspace support is not yet wired into the main
//! application UI.
//!
//! Folder paths may be relative to the workspace root, absolute, written with
//! either `/` or `\` separators, and are normalized lexically without requiring
//! the target to exist. Semantic issues become warnings; TOML/type errors are
//! returned as `ConfigError`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// Directory holding workspace metadata (`.kurode/`).
pub const WORKSPACE_DIR_NAME: &str = ".kurode";
/// Workspace configuration file name.
pub const WORKSPACE_FILE_NAME: &str = "workspace.toml";

/// Path of the workspace configuration file under `root`.
pub fn workspace_config_path(root: &Path) -> PathBuf {
    root.join(WORKSPACE_DIR_NAME).join(WORKSPACE_FILE_NAME)
}

/// One configured workspace folder entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceFolder {
    pub path: String,
    pub name: Option<String>,
}

/// Contents of `.kurode/workspace.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub name: Option<String>,
    pub folders: Vec<WorkspaceFolder>,
    /// Shorthand list appended after explicit `[[folders]]` entries.
    pub roots: Vec<String>,
    /// Opaque workspace-level settings table for future application wiring.
    pub settings: Option<toml::Table>,
}

/// Folder after lexical normalization and name resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedWorkspaceFolder {
    pub path: PathBuf,
    pub name: String,
}

/// Result of resolving or loading a workspace configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedWorkspaceConfig {
    pub config: WorkspaceConfig,
    pub folders: Vec<ResolvedWorkspaceFolder>,
    pub warnings: Vec<String>,
}

impl WorkspaceConfig {
    /// Resolve folders and collect warnings (empty/duplicate/missing paths).
    pub fn resolve_folders(&self, base_root: &Path) -> (Vec<ResolvedWorkspaceFolder>, Vec<String>) {
        let warnings = Vec::new();
        let mut warnings = warnings;
        let root = absolute_lexical(base_root);
        let mut resolved: Vec<ResolvedWorkspaceFolder> = Vec::new();
        let mut warned_missing = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let entries: Vec<(&str, Option<&str>)> = self
            .folders
            .iter()
            .map(|folder| (folder.path.as_str(), folder.name.as_deref()))
            .chain(
                self.roots
                    .iter()
                    .map(|root_path| (root_path.as_str(), None)),
            )
            .collect();
        let mut configured = false;
        for (raw_path, raw_name) in entries {
            configured = true;
            let trimmed = raw_path.trim();
            if trimmed.is_empty() {
                warnings.push("workspace folder path must not be empty; entry ignored".to_owned());
                continue;
            }
            let raw = Path::new(trimmed);
            let path = if raw.is_absolute() {
                lexical_clean(raw)
            } else {
                lexical_clean(&root.join(raw))
            };
            let key = folder_key(&path);
            if seen.iter().any(|existing| existing == &key) {
                warnings.push(format!(
                    "duplicate workspace folder '{}'; entry ignored",
                    path.display()
                ));
                continue;
            }
            seen.push(key);
            let name = raw_name
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    (same_path(&path, &root))
                        .then(|| {
                            self.name
                                .as_deref()
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                                .map(str::to_owned)
                        })
                        .flatten()
                })
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "workspace".to_owned());
            if !path.is_dir() {
                let missing_key = folder_key(&path);
                if !warned_missing.contains(&missing_key) {
                    warned_missing.push(missing_key);
                    warnings.push(format!(
                        "workspace folder does not exist or is not a directory: {}",
                        path.display()
                    ));
                }
            }
            resolved.push(ResolvedWorkspaceFolder { path, name });
        }
        if resolved.is_empty() {
            if configured {
                warnings.push(
                    "no valid workspace folders configured; falling back to the workspace root"
                        .to_owned(),
                );
            }
            let name = self
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    root.file_name()
                        .and_then(|name| name.to_str())
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "workspace".to_owned());
            resolved.push(ResolvedWorkspaceFolder { path: root, name });
        }
        (resolved, warnings)
    }

    /// Convenience wrapper returning only the resolved folders.
    pub fn resolved_folders(&self, base_root: &Path) -> Vec<ResolvedWorkspaceFolder> {
        self.resolve_folders(base_root).0
    }
}

/// Load `.kurode/workspace.toml` under `root`. A missing file yields the
/// default single-root workspace.
pub fn load_from_root(root: &Path) -> Result<LoadedWorkspaceConfig, ConfigError> {
    let path = workspace_config_path(root);
    load_from_file(&path, root)
}

/// Load a workspace file located at `path`; relative folder paths are resolved
/// against `base_root` (the workspace root, not the `.kurode` directory).
pub fn load_from_file(path: &Path, base_root: &Path) -> Result<LoadedWorkspaceConfig, ConfigError> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let config = WorkspaceConfig::default();
            let (folders, warnings) = config.resolve_folders(base_root);
            return Ok(LoadedWorkspaceConfig {
                config,
                folders,
                warnings,
            });
        }
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let config: WorkspaceConfig =
        toml::from_str(&contents).map_err(|error| ConfigError::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    let (folders, warnings) = config.resolve_folders(base_root);
    Ok(LoadedWorkspaceConfig {
        config,
        folders,
        warnings,
    })
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        lexical_clean(path)
    } else if let Ok(current) = std::env::current_dir() {
        lexical_clean(&current.join(path))
    } else {
        lexical_clean(path)
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped: std::borrow::Cow<'_, str> = if cfg!(windows) {
        if let Some(rest) = raw
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        {
            std::borrow::Cow::Owned(format!(r"\\{rest}"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            std::borrow::Cow::Borrowed(rest)
        } else {
            raw
        }
    } else {
        raw
    };
    let mut has_base = false;
    let mut parts: Vec<PathBuf> = Vec::new();
    for component in Path::new(stripped.as_ref()).components() {
        match component {
            Component::Prefix(prefix) => {
                has_base = true;
                parts.push(PathBuf::from(prefix.as_os_str()));
            }
            Component::RootDir => {
                has_base = true;
                parts.push(PathBuf::from(component.as_os_str()));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = parts.last().is_some_and(|last| {
                    matches!(last.components().next(), Some(Component::Normal(_)))
                });
                if can_pop {
                    parts.pop();
                } else if !has_base {
                    parts.push(PathBuf::from(".."));
                }
            }
            Component::Normal(name) => parts.push(PathBuf::from(name)),
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    out
}

fn folder_key(path: &Path) -> String {
    let text = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    folder_key(left) == folder_key(right)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn write_workspace(root: &Path, text: &str) {
        let dir = root.join(WORKSPACE_DIR_NAME);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(WORKSPACE_FILE_NAME), text).unwrap();
    }

    #[test]
    fn path_helper_points_to_dot_kurode() {
        let root = Path::new("D:/repo");
        assert_eq!(
            workspace_config_path(root),
            root.join(WORKSPACE_DIR_NAME).join(WORKSPACE_FILE_NAME)
        );
    }

    #[test]
    fn missing_file_resolves_default_single_root() {
        let temp = tempfile::tempdir().unwrap();
        let loaded = load_from_root(temp.path()).unwrap();
        assert_eq!(loaded.config, WorkspaceConfig::default());
        assert_eq!(loaded.folders.len(), 1);
        assert_eq!(loaded.folders[0].path, lexical_clean(temp.path()));
        assert_eq!(
            loaded.folders[0].name,
            temp.path().file_name().unwrap().to_string_lossy()
        );
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn parses_folders_roots_names_settings_and_warnings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let missing = root.join("missing-dir");
        fs::create_dir_all(root.join("crates/app")).unwrap();
        let missing_text = missing.to_string_lossy().replace('\\', "/");
        let absolute = root.join("crates").to_string_lossy().replace('\\', "/");
        let text = format!(
            r#"
name = "Demo Workspace"
roots = ["crates", "docs"]

[[folders]]
path = "crates/app"
name = "App"

[[folders]]
path = "{absolute}"
name = "Crates"

[[folders]]
path = ""
name = "Empty"

[[folders]]
path = "crates/app"

[[folders]]
path = "{missing_text}"

[settings]
tab_size = 4
"#
        );
        write_workspace(root, &text);
        let loaded = load_from_root(root).unwrap();
        assert_eq!(loaded.config.name.as_deref(), Some("Demo Workspace"));
        assert_eq!(loaded.config.folders.len(), 5);
        assert!(
            loaded
                .config
                .settings
                .as_ref()
                .unwrap()
                .contains_key("tab_size")
        );
        let paths: Vec<_> = loaded.folders.iter().map(|folder| &folder.path).collect();
        assert_eq!(loaded.folders.len(), 4, "{loaded:?}");
        assert_eq!(loaded.folders[0].name, "App");
        assert_eq!(
            loaded.folders[0].path,
            lexical_clean(&root.join("crates/app"))
        );
        assert_eq!(loaded.folders[1].name, "Crates");
        assert_eq!(loaded.folders[1].path, lexical_clean(&root.join("crates")));
        assert!(paths[1].ends_with("crates"));
        assert!(loaded.folders[2].path.ends_with("missing-dir"));
        assert_eq!(loaded.folders[2].name, "missing-dir");
        assert!(loaded.folders[3].path.ends_with("docs"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("must not be empty"))
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("duplicate workspace folder"))
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("does not exist"))
        );
    }

    #[test]
    fn normalizes_relative_parent_segments_and_honors_workspace_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        let config = WorkspaceConfig {
            name: Some("Named Root".to_owned()),
            folders: vec![WorkspaceFolder {
                path: "sub/../.".to_owned(),
                name: None,
            }],
            roots: Vec::new(),
            settings: None,
        };
        let (folders, warnings) = config.resolve_folders(root);
        assert!(warnings.is_empty());
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].path, lexical_clean(root));
        assert_eq!(folders[0].name, "Named Root");
    }

    #[test]
    fn all_invalid_folders_fall_back_to_root_with_warning() {
        let temp = tempfile::tempdir().unwrap();
        write_workspace(temp.path(), "[[folders]]\npath = '   '\n");
        let loaded = load_from_root(temp.path()).unwrap();
        assert_eq!(loaded.folders.len(), 1);
        assert_eq!(loaded.folders[0].path, lexical_clean(temp.path()));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("falling back"))
        );
    }

    #[test]
    fn broken_toml_and_unknown_fields_are_errors() {
        let temp = tempfile::tempdir().unwrap();
        write_workspace(temp.path(), "folders = [");
        assert!(load_from_root(temp.path()).is_err());
        let temp2 = tempfile::tempdir().unwrap();
        write_workspace(temp2.path(), "mystery = true");
        assert!(load_from_root(temp2.path()).is_err());
    }
}
