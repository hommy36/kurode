//! Bundled C/C++ extension manifest.

use kurode_extension::{ExtensionError, ExtensionManifest, parse_manifest};

pub const MANIFEST_SOURCE: &str = include_str!("../extension.toml");

pub fn manifest() -> Result<ExtensionManifest, ExtensionError> {
    parse_manifest(MANIFEST_SOURCE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_manifest_declares_cpp_with_clangd_and_language_ids() {
        let manifest = manifest().unwrap();
        assert_eq!(manifest.id, "kurode.cpp");
        assert_eq!(manifest.name, "C/C++");
        assert_eq!(manifest.activation, vec!["onLanguage:cpp"]);
        let cpp = &manifest.languages[0];
        assert_eq!(cpp.id, "cpp");
        assert!(cpp.extensions.contains(&"inl".to_owned()));
        assert!(cpp.extensions.contains(&"c".to_owned()));
        assert!(cpp.extensions.contains(&"hpp".to_owned()));
        let lsp = cpp.lsp.as_ref().unwrap();
        assert_eq!(lsp.cmd, "clangd");
        assert_eq!(lsp.args, vec!["--background-index"]);
        assert_eq!(cpp.language_ids.get("*").map(String::as_str), Some("cpp"));
        assert_eq!(cpp.language_ids.get("c").map(String::as_str), Some("c"));
        assert_eq!(cpp.language_ids.get("h").map(String::as_str), Some("cpp"));
        assert_eq!(
            cpp.root_markers,
            vec![
                "compile_commands.json",
                "build/compile_commands.json",
                "CMakeLists.txt",
                ".clangd",
                "compile_flags.txt",
            ]
        );
    }
}
