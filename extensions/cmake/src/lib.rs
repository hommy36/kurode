//! Bundled CMake extension manifest.

use kurode_extension::{ExtensionError, ExtensionManifest, parse_manifest};

pub const MANIFEST_SOURCE: &str = include_str!("../extension.toml");

pub fn manifest() -> Result<ExtensionManifest, ExtensionError> {
    parse_manifest(MANIFEST_SOURCE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kurode_extension::ExtensionRegistry;

    #[test]
    fn bundled_manifest_declares_cmake_activation() {
        let manifest = manifest().unwrap();
        assert_eq!(manifest.id, "kurode.cmake");
        assert_eq!(manifest.name, "CMake");
        assert_eq!(
            manifest.activation,
            vec![
                "onWorkspaceContains:CMakeLists.txt",
                "onWorkspaceContains:CMakePresets.json",
            ]
        );
        assert!(manifest.languages.is_empty());
    }

    #[test]
    fn registers_alongside_cpp_manifest() {
        let mut registry = ExtensionRegistry::new();
        registry.register_source(MANIFEST_SOURCE).unwrap();
        registry
            .register_source(include_str!("../../cpp/extension.toml"))
            .unwrap();
        let languages = registry.languages_config().unwrap();
        assert_eq!(
            languages.language("cpp").unwrap().lsp.as_ref().unwrap().cmd,
            "clangd"
        );
        assert!(languages.language("rust").is_some());
        assert_eq!(registry.manifests().len(), 2);
    }
}
