//! GPUI keystrokes and mouse events to the bytes an xterm-256color app expects.

use alacritty_terminal::term::TermMode;
use gpui::Keystroke;

/// xterm's modifier parameter: 1 + shift + 2·alt + 4·ctrl.
fn modifier_param(k: &Keystroke) -> u8 {
    1 + k.modifiers.shift as u8 + 2 * k.modifiers.alt as u8 + 4 * k.modifiers.control as u8
}

/// True when Option should act as Meta: Left Option sends ESC + key (for
/// readline's Alt-b, Alt-f, Alt-.). Right Option types the layout's character
/// (`#`, `@`, `€`). Dead keys (Option-e, Option-u, …) have no `key_char`; the
/// platform hands them to the input method first, so they compose on either side.
fn alt_is_meta(k: &Keystroke) -> bool {
    if !k.modifiers.alt {
        return false;
    }
    #[cfg(target_os = "macos")]
    if k.option_side == Some(gpui::OptionSide::Right) {
        return false;
    }
    true
}

/// Keys that always go through `encode`, never through the text input path.
const SPECIAL: &[&str] = &[
    "up", "down", "left", "right", "home", "end", "insert", "delete", "pageup", "pagedown", "backspace", "tab", "enter", "escape", "f1", "f2", "f3", "f4", "f5", "f6",
    "f7", "f8", "f9", "f10", "f11", "f12",
];

/// True when `k` is plain text that the platform input handler will deliver
/// (`replace_text_in_range`), so the key-down path must leave it alone or the
/// character would be sent twice. Ctrl, Cmd, Fn, Option-as-Meta and the
/// special keys stay on the key-down path.
pub fn is_text_input(k: &Keystroke) -> bool {
    let m = &k.modifiers;
    if m.control || m.platform || m.function || SPECIAL.contains(&k.key.as_str()) {
        return false;
    }
    if alt_is_meta(k) {
        return false;
    }
    k.key_char.as_deref().is_some_and(|c| !c.is_empty() && !c.chars().any(char::is_control))
}

/// What the key-down handler should send for `k`: None for Cmd shortcuts and
/// for text that arrives through the input handler instead.
pub fn key_down_bytes(k: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    if is_text_input(k) { None } else { encode(k, mode) }
}

/// Committed text from the input handler (IME, dead keys, emoji, dictation).
pub fn text_bytes(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// Bytes for `k`, or None if the terminal should not handle it.
pub fn encode(k: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = &k.modifiers;
    if m.platform {
        return None;
    }
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let param = modifier_param(k);
    let meta = alt_is_meta(k);
    let csi = |s: &str| Some(format!("\x1b[{s}").into_bytes());

    // Cursor keys: SS3 in application mode, CSI otherwise, CSI 1;m with modifiers.
    let cursor = |c: char| {
        if param > 1 {
            csi(&format!("1;{param}{c}"))
        } else if app_cursor {
            Some(format!("\x1bO{c}").into_bytes())
        } else {
            csi(&c.to_string())
        }
    };
    let tilde = |n: u8| if param > 1 { csi(&format!("{n};{param}~")) } else { csi(&format!("{n}~")) };
    let with_meta = |mut b: Vec<u8>| {
        if meta {
            b.insert(0, 0x1b);
        }
        Some(b)
    };

    match k.key.as_str() {
        "up" => return cursor('A'),
        "down" => return cursor('B'),
        "right" => return cursor('C'),
        "left" => return cursor('D'),
        "home" => return cursor('H'),
        "end" => return cursor('F'),
        "insert" => return tilde(2),
        "delete" => return tilde(3),
        "pageup" => return tilde(5),
        "pagedown" => return tilde(6),
        "f1" | "f2" | "f3" | "f4" => {
            let c = (b'P' + k.key[1..].parse::<u8>().unwrap_or(1) - 1) as char;
            return if param > 1 { csi(&format!("1;{param}{c}")) } else { Some(format!("\x1bO{c}").into_bytes()) };
        }
        "f5" => return tilde(15),
        "f6" => return tilde(17),
        "f7" => return tilde(18),
        "f8" => return tilde(19),
        "f9" => return tilde(20),
        "f10" => return tilde(21),
        "f11" => return tilde(23),
        "f12" => return tilde(24),
        "backspace" => {
            return if m.control { with_meta(vec![0x08]) } else { with_meta(vec![0x7f]) };
        }
        "tab" => {
            return if m.shift { csi("Z") } else { with_meta(vec![b'\t']) };
        }
        "enter" => return with_meta(vec![b'\r']),
        "escape" => return with_meta(vec![0x1b]),
        "space" => {
            return if m.control { with_meta(vec![0]) } else { with_meta(vec![b' ']) };
        }
        _ => {}
    }

    if m.control {
        let base = k.key.chars().next().filter(|_| k.key.chars().count() == 1)?;
        let byte = match base.to_ascii_lowercase() {
            c @ 'a'..='z' => c as u8 - b'a' + 1,
            '@' | '2' | ' ' => 0,
            '[' | '3' => 0x1b,
            '\\' | '4' => 0x1c,
            ']' | '5' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '-' | '7' => 0x1f,
            '/' => 0x1f,
            '?' | '8' => 0x7f,
            _ => return None,
        };
        return with_meta(vec![byte]);
    }

    if meta {
        // Option as Meta: ESC + the unmodified key (shifted if Shift is held).
        let mut ch = k.key.clone();
        if ch.chars().count() != 1 {
            return None;
        }
        if m.shift {
            ch = ch.to_uppercase();
        }
        return with_meta(ch.into_bytes());
    }

    let text = k.key_char.clone().or_else(|| (k.key.chars().count() == 1).then(|| if m.shift { k.key.to_uppercase() } else { k.key.clone() }))?;
    if text.is_empty() { None } else { Some(text.into_bytes()) }
}

/// Text from the clipboard as the shell should receive it.
pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    let normalised = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let clean = normalised.replace('\x1b', "");
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        normalised.into_bytes()
    }
}

/// Mouse buttons as xterm numbers them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left = 0,
    Middle = 1,
    Right = 2,
    WheelUp = 64,
    WheelDown = 65,
}

/// An xterm mouse report for a cell (0-based), in SGR or legacy encoding.
pub fn mouse_report(button: MouseButton, pressed: bool, motion: bool, col: usize, line: usize, mods: &gpui::Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    let mut code = button as u8;
    if motion {
        code += 32;
    }
    if mods.shift {
        code += 4;
    }
    if mods.alt {
        code += 8;
    }
    if mods.control {
        code += 16;
    }
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{code};{};{}{end}", col + 1, line + 1).into_bytes());
    }
    // Legacy X10 encoding: releases are button 3; coordinates are capped at 223.
    let code = if pressed { code } else { (code & !3) | 3 };
    if col >= 223 || line >= 223 {
        return None;
    }
    Some(vec![0x1b, b'[', b'M', 32 + code, 32 + col as u8 + 1, 32 + line as u8 + 1])
}
