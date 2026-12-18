//! Key chord normalization and terminal key encoding.
//!
//! AI CLI focus uses a strict escape-hatch policy: only configured chords and
//! the fixed pane-focus chords are intercepted; everything else is encoded for
//! the child PTY.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use kurode_term::TerminalModes;

const FIXED_ESCAPE_HATCHES: &[&str] = &[
    "Alt+Left",
    "Alt+Right",
    "Alt+Up",
    "Alt+Down",
    "Alt+1",
    "Alt+2",
    "Alt+3",
    "Alt+T",
    "Ctrl+`",
    "Ctrl+~",
    "Ctrl+Shift+`",
    "Ctrl+Shift+~",
    "Ctrl+Shift+M",
    "Ctrl+Shift+B",
    "Ctrl+J",
    "F1",
    "Ctrl+Shift+P",
];

/// Compile the configured escape hatches together with the fixed pane-focus
/// chords into a canonical chord set.
pub fn compile_escape_hatches(configured: &[String]) -> HashSet<String> {
    let mut set: HashSet<String> = FIXED_ESCAPE_HATCHES
        .iter()
        .map(|chord| (*chord).to_owned())
        .collect();
    for spec in configured {
        if let Some(chord) = normalize_chord_spec(spec) {
            set.insert(chord);
        }
    }
    set
}

/// Normalize a configured chord such as `Ctrl+Shift+P` or `F1`.
pub fn normalize_chord_spec(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let key = parts.pop()?;
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_key = false;
    for modifier in parts {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" => alt = true,
            "shift" => shift = true,
            "super" | "meta" | "cmd" | "command" => super_key = true,
            _ => return None,
        }
    }
    let canonical_key = canonical_spec_key(key)?;
    Some(join_chord(ctrl, alt, shift, super_key, &canonical_key))
}

fn canonical_spec_key(key: &str) -> Option<String> {
    if key.chars().count() == 1 {
        let ch = key.chars().next()?;
        if ch == ' ' {
            return Some("Space".to_owned());
        }
        return Some(if ch.is_ascii_alphabetic() {
            ch.to_ascii_uppercase().to_string()
        } else {
            ch.to_string()
        });
    }
    let normalized = match key.to_ascii_lowercase().as_str() {
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "pgup" => "PageUp".to_owned(),
        "pagedown" | "pgdn" => "PageDown".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "esc" | "escape" => "Esc".to_owned(),
        "tab" => "Tab".to_owned(),
        "backtab" => "BackTab".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "space" => "Space".to_owned(),
        lower if lower.starts_with('f') && lower[1..].chars().all(|ch| ch.is_ascii_digit()) => {
            format!("F{}", &lower[1..])
        }
        _ => {
            let mut chars = key.chars();
            let first = chars.next()?;
            let mut out = first.to_uppercase().to_string();
            out.push_str(chars.as_str());
            out
        }
    };
    Some(normalized)
}

/// Canonical chord string for a crossterm key event, if it is a named or
/// character key.
pub fn normalize_key_event(key: &KeyEvent) -> Option<String> {
    let key_name = match key.code {
        KeyCode::Char(ch) => {
            if ch == ' ' {
                "Space".to_owned()
            } else if ch.is_ascii_alphabetic() {
                ch.to_ascii_uppercase().to_string()
            } else {
                ch.to_string()
            }
        }
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Esc => "Esc".to_owned(),
        KeyCode::Tab => "Tab".to_owned(),
        KeyCode::BackTab => "BackTab".to_owned(),
        KeyCode::Backspace => "Backspace".to_owned(),
        KeyCode::Delete => "Delete".to_owned(),
        KeyCode::Insert => "Insert".to_owned(),
        KeyCode::Home => "Home".to_owned(),
        KeyCode::End => "End".to_owned(),
        KeyCode::PageUp => "PageUp".to_owned(),
        KeyCode::PageDown => "PageDown".to_owned(),
        KeyCode::Up => "Up".to_owned(),
        KeyCode::Down => "Down".to_owned(),
        KeyCode::Left => "Left".to_owned(),
        KeyCode::Right => "Right".to_owned(),
        KeyCode::F(number) => format!("F{number}"),
        _ => return None,
    };
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    Some(join_chord(
        key.modifiers.contains(KeyModifiers::CONTROL),
        key.modifiers.contains(KeyModifiers::ALT),
        shift,
        key.modifiers.contains(KeyModifiers::SUPER),
        &key_name,
    ))
}

fn join_chord(ctrl: bool, alt: bool, shift: bool, super_key: bool, key: &str) -> String {
    let mut parts = Vec::new();
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if super_key {
        parts.push("Super");
    }
    parts.push(key);
    parts.join("+")
}

/// Encode a key event into bytes appropriate for the child terminal modes.
pub fn encode_key_event(key: &KeyEvent, modes: &TerminalModes) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let modifier_param =
        1 + if shift { 1 } else { 0 } + if alt { 2 } else { 0 } + if ctrl { 4 } else { 0 };

    let mut output = Vec::new();
    match key.code {
        KeyCode::Char(ch) => {
            if ctrl
                && !alt
                && !shift
                && let Some(byte) = control_byte(ch)
            {
                output.push(byte);
                return Some(output);
            }
            if ctrl && alt && is_altgr_symbol(ch) {
                // AltGr on Windows/European layouts reports Ctrl+Alt+Char for
                // printable symbols like `@`, `{`, `}`, `[`, `]`, `\`, `€`.
                // Emit the character itself before the Kitty CSI-u branch or
                // the control-byte aliases (`@` -> NUL, `[` -> ESC, ...) can
                // swallow it.
                let mut buffer = [0_u8; 4];
                output.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                return Some(output);
            }
            if ctrl && (shift || alt) && modes.kitty_keyboard {
                let codepoint = if ch.is_ascii_alphabetic() {
                    ch.to_ascii_lowercase() as u32
                } else {
                    ch as u32
                };
                return Some(csi_u(codepoint, modifier_param));
            }
            if ctrl {
                if let Some(byte) = control_byte(ch) {
                    if alt {
                        output.push(0x1b);
                    }
                    output.push(byte);
                    return Some(output);
                }
                if alt {
                    let mut buffer = [0_u8; 4];
                    output.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                    return Some(output);
                }
                return None;
            }
            if alt {
                output.push(0x1b);
            }
            let mut buffer = [0_u8; 4];
            output.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
            Some(output)
        }
        KeyCode::Enter => {
            if (shift || ctrl || alt) && modes.kitty_keyboard {
                Some(csi_u(13, modifier_param))
            } else if alt && !ctrl {
                Some(b"\x1b\r".to_vec())
            } else {
                Some(b"\r".to_vec())
            }
        }
        KeyCode::Tab => {
            if shift {
                Some(b"\x1b[Z".to_vec())
            } else if (ctrl || alt) && modes.kitty_keyboard {
                Some(csi_u(9, modifier_param))
            } else if alt {
                Some(b"\x1b\t".to_vec())
            } else {
                Some(b"\t".to_vec())
            }
        }
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => {
            if alt {
                Some(b"\x1b\x7f".to_vec())
            } else if ctrl {
                Some(vec![0x17])
            } else {
                Some(vec![0x7f])
            }
        }
        KeyCode::Esc => {
            if alt {
                Some(b"\x1b\x1b".to_vec())
            } else {
                Some(b"\x1b".to_vec())
            }
        }
        KeyCode::Up => Some(arrow(
            b'A',
            modifier_param,
            modes.app_cursor,
            shift || alt || ctrl,
        )),
        KeyCode::Down => Some(arrow(
            b'B',
            modifier_param,
            modes.app_cursor,
            shift || alt || ctrl,
        )),
        KeyCode::Right => Some(arrow(
            b'C',
            modifier_param,
            modes.app_cursor,
            shift || alt || ctrl,
        )),
        KeyCode::Left => Some(arrow(
            b'D',
            modifier_param,
            modes.app_cursor,
            shift || alt || ctrl,
        )),
        KeyCode::Home => Some(named_key(
            b'H',
            modifier_param,
            modes.app_cursor,
            shift || alt || ctrl,
        )),
        KeyCode::End => Some(named_key(
            b'F',
            modifier_param,
            modes.app_cursor,
            shift || alt || ctrl,
        )),
        KeyCode::Insert => Some(tilde_key(2, modifier_param, shift || alt || ctrl)),
        KeyCode::Delete => Some(tilde_key(3, modifier_param, shift || alt || ctrl)),
        KeyCode::PageUp => Some(tilde_key(5, modifier_param, shift || alt || ctrl)),
        KeyCode::PageDown => Some(tilde_key(6, modifier_param, shift || alt || ctrl)),
        KeyCode::F(number) => encode_function_key(number, modifier_param, shift || alt || ctrl),
        KeyCode::Null => Some(vec![0]),
        _ => None,
    }
}

fn is_altgr_symbol(ch: char) -> bool {
    !ch.is_control() && (!ch.is_ascii() || !ch.is_ascii_alphanumeric())
}

fn control_byte(ch: char) -> Option<u8> {
    match ch {
        'a'..='z' => Some((ch as u8) - b'a' + 1),
        'A'..='Z' => Some((ch as u8) - b'A' + 1),
        ' ' | '@' => Some(0),
        '[' => Some(27),
        '\\' => Some(28),
        ']' => Some(29),
        '^' => Some(30),
        '_' => Some(31),
        '?' => Some(127),
        _ => None,
    }
}

fn csi_u(codepoint: u32, modifier_param: u8) -> Vec<u8> {
    if modifier_param <= 1 {
        format!("\x1b[{codepoint}u").into_bytes()
    } else {
        format!("\x1b[{codepoint};{modifier_param}u").into_bytes()
    }
}

fn arrow(final_byte: u8, modifier_param: u8, app_cursor: bool, modified: bool) -> Vec<u8> {
    if modified {
        format!("\x1b[1;{}{}", modifier_param, final_byte as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

fn named_key(final_byte: u8, modifier_param: u8, app_cursor: bool, modified: bool) -> Vec<u8> {
    if modified {
        format!("\x1b[1;{}{}", modifier_param, final_byte as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

fn tilde_key(number: u8, modifier_param: u8, modified: bool) -> Vec<u8> {
    if modified {
        format!("\x1b[{number};{modifier_param}~").into_bytes()
    } else {
        format!("\x1b[{number}~").into_bytes()
    }
}

fn encode_function_key(number: u8, modifier_param: u8, modified: bool) -> Option<Vec<u8>> {
    if (1..=4).contains(&number) {
        let final_byte = b'P' + (number - 1);
        return Some(if modified {
            format!("\x1b[1;{}{}", modifier_param, final_byte as char).into_bytes()
        } else {
            vec![0x1b, b'O', final_byte]
        });
    }
    let code = match number {
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        13 => 25,
        14 => 26,
        15 => 28,
        16 => 29,
        17 => 31,
        18 => 32,
        19 => 33,
        20 => 34,
        _ => return None,
    };
    Some(tilde_key(code, modifier_param, modified))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn compiles_configured_and_fixed_escape_hatches() {
        let set = compile_escape_hatches(&[
            "Ctrl+Shift+P".to_owned(),
            "F1".to_owned(),
            "alt+left".to_owned(),
            "bogus+x".to_owned(),
        ]);
        assert!(set.contains("Alt+Left"));
        assert!(set.contains("Alt+1"));
        assert!(set.contains("Ctrl+`"));
        assert!(set.contains("Ctrl+Shift+`"));
        assert!(set.contains("Ctrl+Shift+B"));
        assert!(set.contains("Ctrl+Shift+M"));
        assert!(set.contains("Ctrl+J"));
        assert!(set.contains("Alt+T"));
        assert!(set.contains("Ctrl+Shift+P"));
        assert!(set.contains("F1"));
        assert!(!set.contains("bogus+x"));
        assert_eq!(
            normalize_key_event(&key(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ))
            .as_deref(),
            Some("Ctrl+Shift+P")
        );
        assert_eq!(
            normalize_key_event(&key(KeyCode::F(1), KeyModifiers::NONE)).as_deref(),
            Some("F1")
        );
        assert_eq!(
            normalize_key_event(&key(KeyCode::Char('`'), KeyModifiers::CONTROL)).as_deref(),
            Some("Ctrl+`")
        );
    }

    #[test]
    fn encodes_plain_text_and_control_chars() {
        let modes = TerminalModes::default();
        assert_eq!(
            encode_key_event(&key(KeyCode::Char('a'), KeyModifiers::NONE), &modes),
            Some(b"a".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Char('A'), KeyModifiers::SHIFT), &modes),
            Some(b"A".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), &modes),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Char('d'), KeyModifiers::CONTROL), &modes),
            Some(vec![0x04])
        );
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('z'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                ),
                &modes
            ),
            Some(vec![0x1b, 0x1a])
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Char('x'), KeyModifiers::ALT), &modes),
            Some(b"\x1bx".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Char('中'), KeyModifiers::NONE), &modes),
            Some("中".as_bytes().to_vec())
        );
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('€'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                ),
                &modes
            ),
            Some("€".as_bytes().to_vec())
        );
    }

    #[test]
    fn encodes_enter_tab_escape_and_chords_with_kitty_modes() {
        let legacy = TerminalModes::default();
        let kitty = TerminalModes {
            kitty_keyboard: true,
            ..TerminalModes::default()
        };
        assert_eq!(
            encode_key_event(&key(KeyCode::Enter, KeyModifiers::NONE), &legacy),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Enter, KeyModifiers::SHIFT), &legacy),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Enter, KeyModifiers::SHIFT), &kitty),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                &kitty
            ),
            Some(b"\x1b[99;6u".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Esc, KeyModifiers::NONE), &kitty),
            Some(b"\x1b".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Tab, KeyModifiers::SHIFT), &kitty),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::BackTab, KeyModifiers::SHIFT), &kitty),
            Some(b"\x1b[Z".to_vec())
        );
    }

    #[test]
    fn encodes_arrows_named_and_function_keys() {
        let normal = TerminalModes::default();
        let cursor = TerminalModes {
            app_cursor: true,
            ..TerminalModes::default()
        };
        assert_eq!(
            encode_key_event(&key(KeyCode::Up, KeyModifiers::NONE), &normal),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Up, KeyModifiers::NONE), &cursor),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key_event(
                &key(KeyCode::Left, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
                &normal
            ),
            Some(b"\x1b[1;6D".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Delete, KeyModifiers::NONE), &normal),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::PageUp, KeyModifiers::SHIFT), &normal),
            Some(b"\x1b[5;2~".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::F(5), KeyModifiers::NONE), &normal),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Home, KeyModifiers::NONE), &normal),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::End, KeyModifiers::NONE), &cursor),
            Some(b"\x1bOF".to_vec())
        );
        assert_eq!(
            encode_key_event(&key(KeyCode::Backspace, KeyModifiers::NONE), &normal),
            Some(vec![0x7f])
        );
    }

    #[test]
    fn encodes_altgr_symbols_as_utf8_without_control_aliases() {
        let modes = TerminalModes::default();
        for ch in ['@', '[', ']', '\\', '{', '}', '€'] {
            assert_eq!(
                encode_key_event(
                    &key(KeyCode::Char(ch), KeyModifiers::CONTROL | KeyModifiers::ALT),
                    &modes
                ),
                Some(ch.to_string().into_bytes()),
                "AltGr symbol {ch:?}"
            );
        }
        // Genuine Ctrl+Alt+letter shortcuts keep the legacy ESC + control byte form.
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('z'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                ),
                &modes
            ),
            Some(vec![0x1b, 0x1a])
        );
    }

    #[test]
    fn altgr_symbols_emit_text_under_kitty_keyboard() {
        let kitty = TerminalModes {
            kitty_keyboard: true,
            ..TerminalModes::default()
        };
        for ch in ['@', '[', ']', '\\', '{', '}', '€'] {
            assert_eq!(
                encode_key_event(
                    &key(KeyCode::Char(ch), KeyModifiers::CONTROL | KeyModifiers::ALT),
                    &kitty
                ),
                Some(ch.to_string().into_bytes()),
                "AltGr symbol {ch:?} under Kitty keyboard"
            );
        }
        // Genuine Ctrl+Alt+letter shortcuts still use CSI-u when Kitty is on.
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('z'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                ),
                &kitty
            ),
            Some(b"\x1b[122;7u".to_vec())
        );
        // Ctrl+Shift and Ctrl-only modified keys keep their CSI-u encoding.
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                &kitty
            ),
            Some(b"\x1b[99;6u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                &key(
                    KeyCode::Char('1'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                &kitty
            ),
            Some(b"\x1b[49;6u".to_vec())
        );
    }

    #[test]
    fn normalizes_backtab_without_implicit_shift() {
        assert_eq!(
            normalize_key_event(&key(KeyCode::BackTab, KeyModifiers::NONE)).as_deref(),
            Some("BackTab")
        );
        assert_eq!(
            normalize_key_event(&key(KeyCode::BackTab, KeyModifiers::CONTROL)).as_deref(),
            Some("Ctrl+BackTab")
        );
        assert_eq!(
            normalize_key_event(&key(KeyCode::BackTab, KeyModifiers::SHIFT)).as_deref(),
            Some("Shift+BackTab")
        );
        assert_eq!(
            normalize_key_event(&key(KeyCode::Tab, KeyModifiers::SHIFT)).as_deref(),
            Some("Shift+Tab")
        );
        assert_eq!(
            normalize_key_event(&key(KeyCode::Tab, KeyModifiers::CONTROL)).as_deref(),
            Some("Ctrl+Tab")
        );
        assert_eq!(normalize_chord_spec("backtab").as_deref(), Some("BackTab"));
        assert_eq!(
            normalize_chord_spec("ctrl+backtab").as_deref(),
            Some("Ctrl+BackTab")
        );
        assert_eq!(
            normalize_chord_spec("shift+tab").as_deref(),
            Some("Shift+Tab")
        );
    }

    #[test]
    fn preserves_super_modifier_in_chord_specs_and_key_events() {
        assert_eq!(normalize_chord_spec("super+k").as_deref(), Some("Super+K"));
        assert_eq!(
            normalize_chord_spec("Meta+Shift+Space").as_deref(),
            Some("Shift+Super+Space")
        );
        assert_eq!(
            normalize_chord_spec("cmd+alt+left").as_deref(),
            Some("Alt+Super+Left")
        );
        assert_eq!(
            normalize_chord_spec("command+ctrl+p").as_deref(),
            Some("Ctrl+Super+P")
        );
        let set = compile_escape_hatches(&["super+k".to_owned()]);
        assert!(set.contains("Super+K"));
        assert_eq!(
            normalize_key_event(&key(KeyCode::Char('k'), KeyModifiers::SUPER)).as_deref(),
            Some("Super+K")
        );
        assert_eq!(
            normalize_key_event(&key(
                KeyCode::Char('k'),
                KeyModifiers::CONTROL | KeyModifiers::SUPER
            ))
            .as_deref(),
            Some("Ctrl+Super+K")
        );
    }
}
