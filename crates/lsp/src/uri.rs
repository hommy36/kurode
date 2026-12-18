//! `file://` URI encoding/decoding with Windows drive, UNC and `\\?\`
//! verbatim path handling. All normalization is purely lexical; no filesystem
//! calls are made.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

/// Lexically normalize a path into a stable map key.
///
/// On Windows this strips `\\?\` verbatim prefixes, removes `.`/`..` segments
/// and lowercases ASCII characters. On Unix it only removes `.`/`..`.
pub fn normalize_path_key(path: &Path) -> PathBuf {
    lexical_clean(path, cfg!(windows))
}

fn lexical_clean(path: &Path, lowercase_ascii: bool) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped: Cow<'_, str> = if cfg!(windows) {
        strip_verbatim(&raw)
    } else {
        raw
    };

    let mut has_prefix_or_root = false;
    let mut parts: Vec<PathBuf> = Vec::new();
    for component in Path::new(stripped.as_ref()).components() {
        match component {
            Component::Prefix(prefix) => {
                has_prefix_or_root = true;
                let text = prefix.as_os_str().to_string_lossy();
                let owned = if lowercase_ascii {
                    text.to_ascii_lowercase()
                } else {
                    text.into_owned()
                };
                parts.push(PathBuf::from(owned));
            }
            Component::RootDir => {
                has_prefix_or_root = true;
                parts.push(PathBuf::from(component.as_os_str()));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = parts.last().is_some_and(|last| {
                    let mut comps = last.components();
                    matches!(comps.next(), Some(Component::Normal(name)) if name != "..")
                });
                if can_pop {
                    parts.pop();
                } else if !has_prefix_or_root {
                    parts.push(PathBuf::from(".."));
                }
            }
            Component::Normal(name) => {
                let text = name.to_string_lossy();
                let owned = if lowercase_ascii {
                    text.to_ascii_lowercase()
                } else {
                    text.into_owned()
                };
                parts.push(PathBuf::from(owned));
            }
        }
    }

    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    out
}

fn strip_verbatim(raw: &str) -> Cow<'_, str> {
    fn is_slash(byte: u8) -> bool {
        byte == b'\\' || byte == b'/'
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 4
        && is_slash(bytes[0])
        && is_slash(bytes[1])
        && bytes[2] == b'?'
        && is_slash(bytes[3])
    {
        let rest = &raw[4..];
        let rest_bytes = rest.as_bytes();
        if rest_bytes.len() >= 4
            && rest_bytes[..3].eq_ignore_ascii_case(b"UNC")
            && is_slash(rest_bytes[3])
        {
            return Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(raw)
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for &byte in path.as_bytes() {
        if is_unreserved(byte) || matches!(byte, b'/' | b':') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(hex_upper(byte >> 4));
            encoded.push(hex_upper(byte & 0x0f));
        }
    }
    encoded
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Encode an absolute path into a `file://` URI.
///
/// * Windows drive paths become `file:///C:/dir/file.ext` (drive uppercase,
///   spaces and non-ASCII UTF-8 bytes percent-encoded, verbatim `\\?\`
///   stripped).
/// * UNC paths become `file://server/share/...`.
/// * Unix paths become `file:///home/user/file.ext`.
pub fn path_to_file_uri(path: &Path) -> String {
    let raw_text = path.to_string_lossy();
    let raw = strip_verbatim(&raw_text);
    let slashed = raw.replace('\\', "/");
    if let Some(rest) = slashed.strip_prefix("//") {
        let (authority, path_part) = rest.split_once('/').unwrap_or((rest, ""));
        if path_part.is_empty() {
            return format!("file://{}", encode_path(authority));
        }
        return format!(
            "file://{}/{}",
            encode_path(authority),
            encode_path(path_part)
        );
    }
    let bytes = slashed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let has_root_slash = bytes.get(2) == Some(&b'/');
        let rest = slashed[2..].trim_start_matches('/');
        if rest.is_empty() {
            if has_root_slash {
                return format!("file:///{drive}:/");
            }
            return format!("file:///{drive}:");
        }
        return format!("file:///{drive}:/{}", encode_path(rest));
    }
    if slashed.starts_with('/') {
        return format!("file://{}", encode_path(&slashed));
    }
    format!("file:///{}", encode_path(&slashed))
}

/// Decode a `file://` URI into a local path. Returns `None` for non-file URIs,
/// invalid percent escapes, or invalid UTF-8.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    if !uri
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file://"))
    {
        return None;
    }
    let mut remainder = &uri[7..];
    if let Some(query) = remainder.find('?') {
        remainder = &remainder[..query];
    }
    if let Some(fragment) = remainder.find('#') {
        remainder = &remainder[..fragment];
    }

    let (authority, raw_path) = if let Some(rest) = remainder.strip_prefix('/') {
        ("", format!("/{rest}"))
    } else if let Some((authority, rest)) = remainder.split_once('/') {
        (authority, format!("/{rest}"))
    } else {
        (remainder, String::new())
    };

    // Some tools emit `file://C:/...` without the third slash.
    let (authority, raw_path) = if authority.len() == 2
        && authority.as_bytes()[0].is_ascii_alphabetic()
        && authority.as_bytes()[1] == b':'
    {
        ("", format!("{authority}{raw_path}"))
    } else {
        (authority, raw_path)
    };

    let decoded_path = percent_decode(&raw_path)?;
    let decoded_authority = percent_decode(authority)?;

    if !decoded_authority.is_empty() && !decoded_authority.eq_ignore_ascii_case("localhost") {
        // UNC share.
        let rest = decoded_path.trim_start_matches('/');
        #[cfg(windows)]
        {
            let unc = format!(r"\\{}\{}", decoded_authority, rest.replace('/', "\\"));
            return Some(PathBuf::from(unc));
        }
        #[cfg(not(windows))]
        {
            return Some(PathBuf::from(format!("//{decoded_authority}/{rest}")));
        }
    }

    let bytes = decoded_path.as_bytes();
    let has_drive =
        bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':';
    if has_drive {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let has_root_slash = bytes.get(3) == Some(&b'/');
        let rest = decoded_path[3..].trim_start_matches('/');
        #[cfg(windows)]
        {
            let converted = rest.replace('/', "\\");
            if converted.is_empty() {
                if has_root_slash {
                    return Some(PathBuf::from(format!("{drive}:\\")));
                }
                return Some(PathBuf::from(format!("{drive}:")));
            }
            return Some(PathBuf::from(format!("{drive}:\\{converted}")));
        }
        #[cfg(not(windows))]
        {
            if rest.is_empty() {
                if has_root_slash {
                    return Some(PathBuf::from(format!("/{drive}:/")));
                }
                return Some(PathBuf::from(format!("/{drive}:")));
            }
            return Some(PathBuf::from(format!("/{drive}:/{rest}")));
        }
    }

    if decoded_path.is_empty() {
        return None;
    }
    Some(PathBuf::from(decoded_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_windows_verbatim_paths_with_spaces_and_unicode() {
        let path = Path::new(r"\\?\C:\Users\Me\My File\中文.rs");
        let uri = path_to_file_uri(path);
        assert_eq!(uri, "file:///C:/Users/Me/My%20File/%E4%B8%AD%E6%96%87.rs");

        let lower = path_to_file_uri(Path::new(r"c:\repo\src\main.rs"));
        assert_eq!(lower, "file:///C:/repo/src/main.rs");
    }

    #[cfg(windows)]
    #[test]
    fn decodes_windows_drive_uris_case_and_percent_variants() {
        let path = file_uri_to_path("file:///c:/Users/Me/My%20File/%E4%B8%AD%E6%96%87.rs")
            .expect("decoded");
        assert_eq!(path, PathBuf::from(r"C:\Users\Me\My File\中文.rs"));
        let upper = file_uri_to_path("file:///C:/Users/Me/My%20File/%E4%B8%AD%E6%96%87.rs")
            .expect("decoded");
        assert_eq!(normalize_path_key(&path), normalize_path_key(&upper));

        let encoded_colon =
            file_uri_to_path("file:///d%3A/repo/My%20File.rs").expect("decoded colon");
        assert_eq!(encoded_colon, PathBuf::from(r"D:\repo\My File.rs"));

        let roundtrip_path = PathBuf::from(r"\\?\D:\Repo\src\Main.rs");
        let uri = path_to_file_uri(&roundtrip_path);
        let decoded = file_uri_to_path(&uri).unwrap();
        assert_eq!(
            normalize_path_key(&decoded),
            normalize_path_key(Path::new(r"d:\repo\src\main.rs"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn encodes_and_decodes_unc_share_uris() {
        let path = Path::new(r"\\?\UNC\server\share\dir\file name.txt");
        let uri = path_to_file_uri(path);
        assert_eq!(uri, "file://server/share/dir/file%20name.txt");
        let decoded = file_uri_to_path(&uri).unwrap();
        assert_eq!(decoded, PathBuf::from(r"\\server\share\dir\file name.txt"));
    }

    #[test]
    fn handles_unix_style_uris_and_non_file_uris() {
        let unix_path = Path::new("/home/user/a b/caf\u{e9}.rs");
        let uri = path_to_file_uri(unix_path);
        assert_eq!(uri, "file:///home/user/a%20b/caf%C3%A9.rs");
        let decoded = file_uri_to_path(&uri).unwrap();
        assert_eq!(decoded, unix_path);

        let localhost = file_uri_to_path("file://localhost/home/user/file.rs").unwrap();
        assert_eq!(localhost, PathBuf::from("/home/user/file.rs"));

        assert!(file_uri_to_path("https://example.com/file.rs").is_none());
        assert!(file_uri_to_path("file:///bad%ZZpath").is_none());
        assert!(file_uri_to_path("file:///bad%FFpath").is_none());
    }

    #[test]
    fn non_ascii_boundaries_do_not_panic() {
        // Multi-byte characters crossing the fixed prefix lengths used to
        // panic on byte-slice indexing.
        assert!(file_uri_to_path("file:\u{4e2d}\u{6587}/a.rs").is_none());
        assert!(file_uri_to_path("\u{4e2d}\u{6587}").is_none());
        assert_eq!(strip_verbatim(r"\\?\C:\中文\a.rs"), r"C:\中文\a.rs");
        assert_eq!(strip_verbatim(r"\\?\UNC\server\中文"), r"\\server\中文");
    }

    #[test]
    fn lexical_normalization_matches_review_key_semantics() {
        let lex = normalize_path_key(Path::new("/workspace/src/../src/./main.rs"));
        assert_eq!(lex, PathBuf::from("/workspace/src/main.rs"));
        #[cfg(windows)]
        {
            let a = normalize_path_key(Path::new(r"d:\Repo\Src\..\src\Main.rs"));
            let b = normalize_path_key(Path::new(r"\\?\D:/repo/src/main.rs"));
            assert_eq!(a, b);
        }
    }

    #[cfg(windows)]
    #[test]
    fn normalizes_mixed_case_verbatim_unc_and_drive_prefixes() {
        let mixed = normalize_path_key(Path::new(r"\\?\Unc\Server\Share\Dir\..\File.rs"));
        let plain = normalize_path_key(Path::new(r"\\server\share\file.rs"));
        assert_eq!(mixed, plain);
        assert_eq!(plain, PathBuf::from(r"\\server\share\file.rs"));

        let verbatim_drive = normalize_path_key(Path::new(r"\\?\C:\Repo\..\Src\Main.rs"));
        assert_eq!(verbatim_drive, PathBuf::from(r"c:\src\main.rs"));

        let mixed_unc_uri = path_to_file_uri(Path::new(r"\\?\UnC\Server\Share\a b.rs"));
        assert_eq!(mixed_unc_uri, "file://Server/Share/a%20b.rs");
    }

    #[cfg(windows)]
    #[test]
    fn roundtrips_windows_drive_root() {
        let root = PathBuf::from(r"C:\");
        let uri = path_to_file_uri(&root);
        assert_eq!(uri, "file:///C:/");
        assert_eq!(file_uri_to_path(&uri).unwrap(), root);

        let lower = path_to_file_uri(Path::new(r"d:\"));
        assert_eq!(lower, "file:///D:/");
        assert_eq!(file_uri_to_path(&lower).unwrap(), PathBuf::from(r"D:\"));
    }

    #[test]
    fn root_drive_uri_preserves_trailing_slash_across_platforms() {
        let uri = path_to_file_uri(Path::new(r"C:\"));
        assert_eq!(uri, "file:///C:/");
        let decoded = file_uri_to_path(&uri).unwrap();
        #[cfg(windows)]
        assert_eq!(decoded, PathBuf::from(r"C:\"));
        #[cfg(not(windows))]
        assert_eq!(decoded, PathBuf::from("/C:/"));
    }

    #[test]
    fn strips_forward_slash_verbatim_prefixes() {
        assert_eq!(strip_verbatim(r"//?/C:/Repo/Main.rs"), r"C:/Repo/Main.rs");
        assert_eq!(
            strip_verbatim(r"//?/UNC/server/share/a.rs"),
            r"\\server/share/a.rs"
        );
        assert_eq!(strip_verbatim(r"\\?\C:\a"), r"C:\a");
        assert_eq!(
            path_to_file_uri(Path::new(r"//?/C:/Repo/Main.rs")),
            "file:///C:/Repo/Main.rs"
        );
    }

    #[test]
    fn lexical_clean_preserves_leading_parent_segments() {
        assert_eq!(
            lexical_clean(Path::new("../../a"), false),
            PathBuf::from("../../a")
        );
        assert_eq!(
            lexical_clean(Path::new("../../../a/b"), false),
            PathBuf::from("../../../a/b")
        );
        assert_eq!(
            lexical_clean(Path::new("a/../../b"), false),
            PathBuf::from("../b")
        );
        assert_eq!(
            lexical_clean(Path::new("/a/../../b"), false),
            PathBuf::from("/b")
        );
    }

    #[test]
    fn roundtrips_windows_style_paths_and_uris_across_platforms() {
        // Encoding/decoding of Windows-shaped inputs is pure lexical and works
        // on every platform.
        let verbatim = Path::new(r"\\?\C:\Users\Me\My File\中文.rs");
        let uri = path_to_file_uri(verbatim);
        assert_eq!(uri, "file:///C:/Users/Me/My%20File/%E4%B8%AD%E6%96%87.rs");
        let decoded = file_uri_to_path("file:///c:/Users/Me/My%20File/%E4%B8%AD%E6%96%87.rs")
            .expect("decoded");
        #[cfg(windows)]
        assert_eq!(decoded, PathBuf::from(r"C:\Users\Me\My File\中文.rs"));
        #[cfg(not(windows))]
        assert_eq!(decoded, PathBuf::from("/C:/Users/Me/My File/中文.rs"));

        let unc = path_to_file_uri(Path::new(r"\\?\Unc\server\share\dir\file name.txt"));
        assert_eq!(unc, "file://server/share/dir/file%20name.txt");
        let unc_decoded = file_uri_to_path(&unc).expect("decoded unc");
        #[cfg(windows)]
        assert_eq!(
            unc_decoded,
            PathBuf::from(r"\\server\share\dir\file name.txt")
        );
        #[cfg(not(windows))]
        assert_eq!(
            unc_decoded,
            PathBuf::from("//server/share/dir/file name.txt")
        );

        let lower_percent =
            file_uri_to_path("file:///d:/repo/my%20file%2e%2e/%e4%b8%ad%e6%96%87.rs")
                .expect("lowercase percent escapes");
        #[cfg(windows)]
        assert_eq!(lower_percent, PathBuf::from(r"D:\repo\my file../中文.rs"));
        #[cfg(not(windows))]
        assert_eq!(lower_percent, PathBuf::from("/D:/repo/my file../中文.rs"));
    }
}
