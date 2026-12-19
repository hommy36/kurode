//! Nerd Font icon tables with an ASCII fallback.

use kurode_config::IconStyle;

/// Semantic color bucket for a file-type icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconTone {
    Folder,
    Blue,
    Purple,
    Green,
    Amber,
    Red,
    Cyan,
    Muted,
}

/// Disclosure triangle for expandable directory rows.
pub fn disclosure_glyph(is_dir: bool, expanded: bool, style: IconStyle) -> &'static str {
    if !is_dir {
        return " ";
    }
    match (style, expanded) {
        (IconStyle::NerdFont, true) => "▾",
        (IconStyle::NerdFont, false) => "▸",
        (IconStyle::Ascii, true) => "v",
        (IconStyle::Ascii, false) => ">",
    }
}

/// File/folder glyph shown before the entry name.
pub fn file_glyph(name: &str, is_dir: bool, expanded: bool, style: IconStyle) -> &'static str {
    if style == IconStyle::Ascii {
        return if is_dir {
            if expanded { "[-]" } else { "[+]" }
        } else {
            " "
        };
    }
    if is_dir {
        return if expanded { "󰉓" } else { "󰉋" };
    }
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "cargo.toml" | "cargo.lock" => return "",
        "package.json" | "package-lock.json" => return "",
        "dockerfile" => return "󰡨",
        "makefile" => return "",
        ".gitignore" | ".gitattributes" | ".gitmodules" => return "",
        "readme.md" | "readme" => return "󰂺",
        "license" | "license.md" | "license.txt" => return "󰈙",
        _ => {}
    }
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "rs" => "",
        "ts" | "tsx" | "mts" | "cts" => "",
        "js" | "jsx" | "mjs" | "cjs" => "",
        "py" | "pyi" => "",
        "c" | "h" => "",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "",
        "md" | "markdown" | "mdx" => "",
        "json" | "jsonc" => "",
        "toml" => "",
        "yaml" | "yml" => "",
        "sh" | "bash" | "zsh" | "fish" => "",
        "html" | "htm" => "",
        "css" | "scss" => "",
        "go" => "",
        "lua" => "",
        "lock" => "󰌾",
        _ => "󰈔",
    }
}

/// Color bucket for a file icon.
pub fn icon_tone(name: &str, is_dir: bool) -> IconTone {
    if is_dir {
        return IconTone::Folder;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "cargo.toml" | "cargo.lock") {
        return IconTone::Amber;
    }
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "rs" => IconTone::Amber,
        "ts" | "tsx" | "mts" | "cts" => IconTone::Blue,
        "js" | "jsx" | "mjs" | "cjs" => IconTone::Amber,
        "py" | "pyi" => IconTone::Blue,
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => IconTone::Cyan,
        "md" | "markdown" | "mdx" => IconTone::Purple,
        "json" | "jsonc" | "toml" | "yaml" | "yml" => IconTone::Amber,
        "html" | "htm" => IconTone::Red,
        "css" | "scss" => IconTone::Blue,
        "lua" => IconTone::Blue,
        "go" => IconTone::Cyan,
        "sh" | "bash" | "zsh" | "fish" => IconTone::Green,
        "txt" | "log" => IconTone::Muted,
        _ => IconTone::Muted,
    }
}

pub fn explorer_activity_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "󰉋",
        IconStyle::Ascii => "E",
    }
}

pub fn source_control_activity_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "",
        IconStyle::Ascii => "G",
    }
}

pub fn git_branch_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "",
        IconStyle::Ascii => "git",
    }
}

pub fn scm_refresh_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "󰑓",
        IconStyle::Ascii => "R",
    }
}

pub fn scm_stage_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "+",
        IconStyle::Ascii => "+",
    }
}

pub fn scm_unstage_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "−",
        IconStyle::Ascii => "-",
    }
}

pub fn dock_new_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "󰐕",
        IconStyle::Ascii => "+",
    }
}

pub fn theme_activity_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "󰏘",
        IconStyle::Ascii => "T",
    }
}

pub fn dock_collapse_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "→",
        IconStyle::Ascii => ">",
    }
}

pub fn topbar_sidebar_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "◧",
        IconStyle::Ascii => "SB",
    }
}

pub fn topbar_ai_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "󰚩 AI",
        IconStyle::Ascii => "AI",
    }
}

pub fn topbar_ai_restore_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "󰚩 AI+",
        IconStyle::Ascii => "AI+",
    }
}

pub fn topbar_panel_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "▤",
        IconStyle::Ascii => "PB",
    }
}

pub fn topbar_split_icon(style: IconStyle) -> &'static str {
    match style {
        IconStyle::NerdFont => "◫",
        IconStyle::Ascii => "||",
    }
}

pub fn dock_maximize_icon(maximized: bool, style: IconStyle) -> &'static str {
    match (style, maximized) {
        (IconStyle::NerdFont, true) => "",
        (IconStyle::NerdFont, false) => "",
        (IconStyle::Ascii, true) => "m",
        (IconStyle::Ascii, false) => "M",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_language_and_special_file_icons() {
        assert_eq!(
            file_glyph("main.rs", false, false, IconStyle::NerdFont),
            ""
        );
        assert_eq!(
            file_glyph("Cargo.toml", false, false, IconStyle::NerdFont),
            ""
        );
        assert_eq!(
            file_glyph("app.tsx", false, false, IconStyle::NerdFont),
            ""
        );
        assert_eq!(
            file_glyph("main.py", false, false, IconStyle::NerdFont),
            ""
        );
        assert_eq!(file_glyph("src", true, true, IconStyle::NerdFont), "󰉓");
        assert_eq!(file_glyph("src", true, false, IconStyle::NerdFont), "󰉋");
        assert_eq!(file_glyph("main.rs", false, false, IconStyle::Ascii), " ");
        assert_eq!(file_glyph("src", true, true, IconStyle::Ascii), "[-]");
        assert_eq!(file_glyph("src", true, false, IconStyle::Ascii), "[+]");
        assert_eq!(disclosure_glyph(true, true, IconStyle::NerdFont), "▾");
        assert_eq!(disclosure_glyph(false, true, IconStyle::NerdFont), " ");
        assert_eq!(disclosure_glyph(true, false, IconStyle::Ascii), ">");
    }

    #[test]
    fn maps_icon_tones() {
        assert_eq!(icon_tone("src", true), IconTone::Folder);
        assert_eq!(icon_tone("main.rs", false), IconTone::Amber);
        assert_eq!(icon_tone("main.py", false), IconTone::Blue);
        assert_eq!(icon_tone("README.md", false), IconTone::Purple);
        assert_eq!(icon_tone("notes.unknown", false), IconTone::Muted);
    }
}
