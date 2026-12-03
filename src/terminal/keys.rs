use gpui_kit::{Keystroke, Modifiers, MouseButton};

pub(super) fn button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        _ => None,
    }
}

pub(super) fn modifier_bits(modifiers: &Modifiers) -> u8 {
    4 * u8::from(modifiers.shift) + 8 * u8::from(modifiers.alt) + 16 * u8::from(modifiers.control)
}

/// An xterm mouse report for 0-based `col`/`row`: SGR (1006) when `sgr`, else the X10 encoding,
/// which can't address cells past 222 and marks every release as button 3.
pub(super) fn mouse_report(
    button: u8,
    col: usize,
    row: usize,
    pressed: bool,
    sgr: bool,
) -> Option<Vec<u8>> {
    if sgr {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{button};{};{}{end}", col + 1, row + 1).into_bytes());
    }
    let button = if pressed {
        button
    } else {
        3 | (button & !3 & !64)
    };
    let coord = |n: usize| u8::try_from(n + 33).ok().filter(|&b| b < 255);
    Some(vec![
        0x1b,
        b'[',
        b'M',
        32 + button,
        coord(col)?,
        coord(row)?,
    ])
}

pub(super) fn key_bytes(keystroke: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let held = &keystroke.modifiers;
    if held.platform {
        return None;
    }
    let code = 1 + u8::from(held.shift) + 2 * u8::from(held.alt) + 4 * u8::from(held.control);
    let cursor = |end: char| match (code, app_cursor) {
        (1, true) => format!("\x1bO{end}"),
        (1, false) => format!("\x1b[{end}"),
        _ => format!("\x1b[1;{code}{end}"),
    };
    let tilde = |number: u8| match code {
        1 => format!("\x1b[{number}~"),
        _ => format!("\x1b[{number};{code}~"),
    };
    let function = |end: char| match code {
        1 => format!("\x1bO{end}"),
        _ => format!("\x1b[1;{code}{end}"),
    };
    let key = keystroke.key.as_str();
    // Quay moves tabs with these, as GNOME Terminal does.
    if *held == Modifiers::control_shift() && matches!(key, "pageup" | "pagedown") {
        return None;
    }
    if held.control && !held.shift && !held.alt {
        match key {
            "backspace" => return Some(b"\x1b\x7f".to_vec()),
            "delete" => return Some(b"\x1bd".to_vec()),
            _ => {}
        }
    }
    let modified = match key {
        "up" => Some(cursor('A')),
        "down" => Some(cursor('B')),
        "right" => Some(cursor('C')),
        "left" => Some(cursor('D')),
        "home" => Some(cursor('H')),
        "end" => Some(cursor('F')),
        "insert" => Some(tilde(2)),
        "delete" => Some(tilde(3)),
        "pageup" => Some(tilde(5)),
        "pagedown" => Some(tilde(6)),
        "f1" => Some(function('P')),
        "f2" => Some(function('Q')),
        "f3" => Some(function('R')),
        "f4" => Some(function('S')),
        "f5" => Some(tilde(15)),
        "f6" => Some(tilde(17)),
        "f7" => Some(tilde(18)),
        "f8" => Some(tilde(19)),
        "f9" => Some(tilde(20)),
        "f10" => Some(tilde(21)),
        "f11" => Some(tilde(23)),
        "f12" => Some(tilde(24)),
        _ => None,
    };
    if let Some(sequence) = modified {
        return Some(sequence.into_bytes());
    }
    let mut bytes = match key {
        "enter" => vec![b'\r'],
        "backspace" => vec![0x7f],
        "tab" if held.shift => b"\x1b[Z".to_vec(),
        "tab" => vec![b'\t'],
        "escape" => vec![0x1b],
        // Ctrl+Shift+letter is left to the app (copy, paste, inspector), as in most terminals.
        _ if held.control && held.shift => return None,
        _ if held.control => vec![control(key)?],
        _ if held.alt => keystroke.key_char.clone()?.into_bytes(),
        // Text goes through the input handler instead, which also gets dead keys and IME commits.
        _ => return None,
    };
    // Alt as Meta: xterm's ESC prefix.
    if held.alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

/// Pasted text as a typed shell expects it: line ends as Enter, and wrapped when the program
/// asked for bracketed paste. ESC is dropped there so the text can't end the bracket early.
pub(super) fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.into_bytes()
    }
}

fn control(key: &str) -> Option<u8> {
    match key {
        "space" | "@" => Some(0),
        "[" => Some(0x1b),
        "\\" => Some(0x1c),
        "]" => Some(0x1d),
        "^" => Some(0x1e),
        "_" | "-" => Some(0x1f),
        _ => match key.as_bytes() {
            [letter @ b'a'..=b'z'] => Some(letter - b'a' + 1),
            _ => None,
        },
    }
}
