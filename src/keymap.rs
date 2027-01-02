//! Keymap and pointer-button translation into QEMU AT set-1 scancodes and
//! `org.qemu.Display1.Mouse` button indices.
//!
//! Supports both:
//! - Linux `evdev` keycodes emitted directly by Wayland `wl_keyboard::Event::Key`
//!   (NO X11 `+8` offset), and
//! - W3C DOM `KeyboardEvent.code` / legacy X11 keysym aliases for parity with the
//!   Go `internal/bridge/keymap.go` implementation.

/// QEMU `org.qemu.Display1.Mouse` button indices (`qapi/ui.json` `InputButton`).
pub const QEMU_BTN_LEFT: u32 = 0;
pub const QEMU_BTN_MIDDLE: u32 = 1;
pub const QEMU_BTN_RIGHT: u32 = 2;
pub const QEMU_BTN_WHEEL_UP: u32 = 3;
pub const QEMU_BTN_WHEEL_DOWN: u32 = 4;
pub const QEMU_BTN_SIDE: u32 = 5;
pub const QEMU_BTN_EXTRA: u32 = 6;
pub const QEMU_BTN_WHEEL_LEFT: u32 = 7;
pub const QEMU_BTN_WHEEL_RIGHT: u32 = 8;

/// QEMU AT set-1 key numbers for left/right Meta (Super / macOS Command).
pub const QEMU_KEY_META_LEFT: u32 = 0xDB;
pub const QEMU_KEY_META_RIGHT: u32 = 0xDC;

/// Translates a Linux `BTN_*` evdev mouse button code (`wl_pointer::Event::Button`)
/// into a QEMU `org.qemu.Display1.Mouse` button index.
pub fn linux_button_to_qemu(linux_button: u32) -> Option<u32> {
    match linux_button {
        0x110 => Some(QEMU_BTN_LEFT),   // BTN_LEFT
        0x112 => Some(QEMU_BTN_MIDDLE), // BTN_MIDDLE
        0x111 => Some(QEMU_BTN_RIGHT),  // BTN_RIGHT
        0x113 => Some(QEMU_BTN_SIDE),   // BTN_SIDE
        0x114 => Some(QEMU_BTN_EXTRA),  // BTN_EXTRA
        _ => None,
    }
}

/// Translates a raw Linux `evdev` keycode (`<linux/input-event-codes.h>`, as
/// delivered by `wl_keyboard::Event::Key`) directly into a QEMU AT set-1 key
/// number (`E0`-prefixed extended keys OR'd with `0x100`).
pub fn evdev_to_qemu_key_number(evdev_code: u32) -> Option<u32> {
    match evdev_code {
        // 1..=83 map 1:1 with PC AT set-1 scancodes (except 84/85/etc.).
        1 => Some(0x01),  // KEY_ESC
        2 => Some(0x02),  // KEY_1
        3 => Some(0x03),  // KEY_2
        4 => Some(0x04),  // KEY_3
        5 => Some(0x05),  // KEY_4
        6 => Some(0x06),  // KEY_5
        7 => Some(0x07),  // KEY_6
        8 => Some(0x08),  // KEY_7
        9 => Some(0x09),  // KEY_8
        10 => Some(0x0A), // KEY_9
        11 => Some(0x0B), // KEY_0
        12 => Some(0x0C), // KEY_MINUS
        13 => Some(0x0D), // KEY_EQUAL
        14 => Some(0x0E), // KEY_BACKSPACE
        15 => Some(0x0F), // KEY_TAB
        16 => Some(0x10), // KEY_Q
        17 => Some(0x11), // KEY_W
        18 => Some(0x12), // KEY_E
        19 => Some(0x13), // KEY_R
        20 => Some(0x14), // KEY_T
        21 => Some(0x15), // KEY_Y
        22 => Some(0x16), // KEY_U
        23 => Some(0x17), // KEY_I
        24 => Some(0x18), // KEY_O
        25 => Some(0x19), // KEY_P
        26 => Some(0x1A), // KEY_LEFTBRACE
        27 => Some(0x1B), // KEY_RIGHTBRACE
        28 => Some(0x1C), // KEY_ENTER
        29 => Some(0x1D), // KEY_LEFTCTRL
        30 => Some(0x1E), // KEY_A
        31 => Some(0x1F), // KEY_S
        32 => Some(0x20), // KEY_D
        33 => Some(0x21), // KEY_F
        34 => Some(0x22), // KEY_G
        35 => Some(0x23), // KEY_H
        36 => Some(0x24), // KEY_J
        37 => Some(0x25), // KEY_K
        38 => Some(0x26), // KEY_L
        39 => Some(0x27), // KEY_SEMICOLON
        40 => Some(0x28), // KEY_APOSTROPHE
        41 => Some(0x29), // KEY_GRAVE
        42 => Some(0x2A), // KEY_LEFTSHIFT
        43 => Some(0x2B), // KEY_BACKSLASH
        44 => Some(0x2C), // KEY_Z
        45 => Some(0x2D), // KEY_X
        46 => Some(0x2E), // KEY_C
        47 => Some(0x2F), // KEY_V
        48 => Some(0x30), // KEY_B
        49 => Some(0x31), // KEY_N
        50 => Some(0x32), // KEY_M
        51 => Some(0x33), // KEY_COMMA
        52 => Some(0x34), // KEY_DOT
        53 => Some(0x35), // KEY_SLASH
        54 => Some(0x36), // KEY_RIGHTSHIFT
        55 => Some(0x37), // KEY_KPASTERISK
        56 => Some(0x38), // KEY_LEFTALT
        57 => Some(0x39), // KEY_SPACE
        58 => Some(0x3A), // KEY_CAPSLOCK
        59 => Some(0x3B), // KEY_F1
        60 => Some(0x3C), // KEY_F2
        61 => Some(0x3D), // KEY_F3
        62 => Some(0x3E), // KEY_F4
        63 => Some(0x3F), // KEY_F5
        64 => Some(0x40), // KEY_F6
        65 => Some(0x41), // KEY_F7
        66 => Some(0x42), // KEY_F8
        67 => Some(0x43), // KEY_F9
        68 => Some(0x44), // KEY_F10
        69 => Some(0x45), // KEY_NUMLOCK
        70 => Some(0x46), // KEY_SCROLLLOCK
        71 => Some(0x47), // KEY_KP7
        72 => Some(0x48), // KEY_KP8
        73 => Some(0x49), // KEY_KP9
        74 => Some(0x4A), // KEY_KPMINUS
        75 => Some(0x4B), // KEY_KP4
        76 => Some(0x4C), // KEY_KP5
        77 => Some(0x4D), // KEY_KP6
        78 => Some(0x4E), // KEY_KPPLUS
        79 => Some(0x4F), // KEY_KP1
        80 => Some(0x50), // KEY_KP2
        81 => Some(0x51), // KEY_KP3
        82 => Some(0x52), // KEY_KP0
        83 => Some(0x53), // KEY_KPDOT
        86 => Some(0x56), // KEY_102ND (IntlBackslash)
        87 => Some(0x57), // KEY_F11
        88 => Some(0x58), // KEY_F12
        // Extended E0-prefixed keys (OR'd with 0x100 in QEMU AT set-1).
        96 => Some(0x100 | 0x1C),         // KEY_KPENTER
        97 => Some(0x100 | 0x1D),         // KEY_RIGHTCTRL
        98 => Some(0x100 | 0x35),         // KEY_KPSLASH
        99 => Some(0x54),                 // KEY_SYSRQ / PRINTSCREEN
        100 => Some(0x100 | 0x38),        // KEY_RIGHTALT
        102 => Some(0x100 | 0x47),        // KEY_HOME
        103 => Some(0x100 | 0x48),        // KEY_UP
        104 => Some(0x100 | 0x49),        // KEY_PAGEUP
        105 => Some(0x100 | 0x4B),        // KEY_LEFT
        106 => Some(0x100 | 0x4D),        // KEY_RIGHT
        107 => Some(0x100 | 0x4F),        // KEY_END
        108 => Some(0x100 | 0x50),        // KEY_DOWN
        109 => Some(0x100 | 0x51),        // KEY_PAGEDOWN
        110 => Some(0x100 | 0x52),        // KEY_INSERT
        111 => Some(0x100 | 0x53),        // KEY_DELETE
        113 => Some(0x100 | 0x20),        // KEY_MUTE
        114 => Some(0x100 | 0x2E),        // KEY_VOLUMEDOWN
        115 => Some(0x100 | 0x30),        // KEY_VOLUMEUP
        116 => Some(0x100 | 0x5E),        // KEY_POWER (Q_KEY_CODE_POWER)
        117 => Some(0x59),                // KEY_KPEQUAL
        119 => Some(0x100 | 0x46),        // KEY_PAUSE
        125 => Some(QEMU_KEY_META_LEFT),  // KEY_LEFTMETA (0xDB / E0 5B)
        126 => Some(QEMU_KEY_META_RIGHT), // KEY_RIGHTMETA (0xDC / E0 5C)
        127 => Some(0x100 | 0x5D),        // KEY_COMPOSE (ContextMenu)
        139 => Some(0x100 | 0x1E),        // KEY_MENU (Q_KEY_CODE_MENU)
        142 => Some(0x100 | 0x5F),        // KEY_SLEEP (Q_KEY_CODE_SLEEP)
        143 => Some(0x100 | 0x63),        // KEY_WAKEUP (Q_KEY_CODE_WAKE)
        158 => Some(0x100 | 0x6A),        // KEY_BACK (Q_KEY_CODE_AC_BACK)
        172 => Some(0x100 | 0x32),        // KEY_HOMEPAGE (Q_KEY_CODE_AC_HOME)
        183 => Some(0x5D),                // KEY_F13
        184 => Some(0x5E),                // KEY_F14
        185 => Some(0x5F),                // KEY_F15
        186 => Some(0x55),                // KEY_F16
        187 => Some(0x100 | 0x03),        // KEY_F17
        188 => Some(0x100 | 0x77),        // KEY_F18
        189 => Some(0x100 | 0x04),        // KEY_F19
        190 => Some(0x5A),                // KEY_F20
        191 => Some(0x74),                // KEY_F21
        192 => Some(0x100 | 0x79),        // KEY_F22
        193 => Some(0x6D),                // KEY_F23
        194 => Some(0x6F),                // KEY_F24
        _ => None,
    }
}

/// Resolves a W3C DOM `KeyboardEvent.code` to a QEMU AT set-1 key number.
pub fn dom_key_number(code: &str) -> Option<u32> {
    match code {
        // Letters (QWERTY order).
        "KeyA" => Some(0x1E),
        "KeyB" => Some(0x30),
        "KeyC" => Some(0x2E),
        "KeyD" => Some(0x20),
        "KeyE" => Some(0x12),
        "KeyF" => Some(0x21),
        "KeyG" => Some(0x22),
        "KeyH" => Some(0x23),
        "KeyI" => Some(0x17),
        "KeyJ" => Some(0x24),
        "KeyK" => Some(0x25),
        "KeyL" => Some(0x26),
        "KeyM" => Some(0x32),
        "KeyN" => Some(0x31),
        "KeyO" => Some(0x18),
        "KeyP" => Some(0x19),
        "KeyQ" => Some(0x10),
        "KeyR" => Some(0x13),
        "KeyS" => Some(0x1F),
        "KeyT" => Some(0x14),
        "KeyU" => Some(0x16),
        "KeyV" => Some(0x2F),
        "KeyW" => Some(0x11),
        "KeyX" => Some(0x2D),
        "KeyY" => Some(0x15),
        "KeyZ" => Some(0x2C),
        // Digits.
        "Digit1" => Some(0x02),
        "Digit2" => Some(0x03),
        "Digit3" => Some(0x04),
        "Digit4" => Some(0x05),
        "Digit5" => Some(0x06),
        "Digit6" => Some(0x07),
        "Digit7" => Some(0x08),
        "Digit8" => Some(0x09),
        "Digit9" => Some(0x0A),
        "Digit0" => Some(0x0B),
        // Punctuation and control row.
        "Escape" => Some(0x01),
        "Backspace" => Some(0x0E),
        "Tab" => Some(0x0F),
        "Minus" => Some(0x0C),
        "Equal" => Some(0x0D),
        "BracketLeft" => Some(0x1A),
        "BracketRight" => Some(0x1B),
        "Backslash" => Some(0x2B),
        "IntlBackslash" => Some(0x56),
        "Semicolon" => Some(0x27),
        "Quote" => Some(0x28),
        "Backquote" => Some(0x29),
        "Enter" => Some(0x1C),
        "Space" => Some(0x39),
        "Comma" => Some(0x33),
        "Period" => Some(0x34),
        "Slash" => Some(0x35),
        // Modifiers.
        "ShiftLeft" => Some(0x2A),
        "ShiftRight" => Some(0x36),
        "ControlLeft" => Some(0x1D),
        "ControlRight" => Some(0x100 | 0x1D),
        "AltLeft" => Some(0x38),
        "AltRight" => Some(0x100 | 0x38),
        "MetaLeft" => Some(QEMU_KEY_META_LEFT),
        "MetaRight" => Some(QEMU_KEY_META_RIGHT),
        "ContextMenu" => Some(0x100 | 0x5D),
        "CapsLock" => Some(0x3A),
        // Navigation cluster.
        "Insert" => Some(0x100 | 0x52),
        "Delete" => Some(0x100 | 0x53),
        "Home" => Some(0x100 | 0x47),
        "End" => Some(0x100 | 0x4F),
        "PageUp" => Some(0x100 | 0x49),
        "PageDown" => Some(0x100 | 0x51),
        "ArrowUp" => Some(0x100 | 0x48),
        "ArrowDown" => Some(0x100 | 0x50),
        "ArrowLeft" => Some(0x100 | 0x4B),
        "ArrowRight" => Some(0x100 | 0x4D),
        // Function keys.
        "F1" => Some(0x3B),
        "F2" => Some(0x3C),
        "F3" => Some(0x3D),
        "F4" => Some(0x3E),
        "F5" => Some(0x3F),
        "F6" => Some(0x40),
        "F7" => Some(0x41),
        "F8" => Some(0x42),
        "F9" => Some(0x43),
        "F10" => Some(0x44),
        "F11" => Some(0x57),
        "F12" => Some(0x58),
        // Numpad.
        "NumLock" => Some(0x45),
        "NumpadDivide" => Some(0x100 | 0x35),
        "NumpadMultiply" => Some(0x37),
        "NumpadSubtract" => Some(0x4A),
        "NumpadAdd" => Some(0x4E),
        "NumpadEnter" => Some(0x100 | 0x1C),
        "NumpadDecimal" => Some(0x53),
        "Numpad0" => Some(0x52),
        "Numpad1" => Some(0x4F),
        "Numpad2" => Some(0x50),
        "Numpad3" => Some(0x51),
        "Numpad4" => Some(0x4B),
        "Numpad5" => Some(0x4C),
        "Numpad6" => Some(0x4D),
        "Numpad7" => Some(0x47),
        "Numpad8" => Some(0x48),
        "Numpad9" => Some(0x49),
        // Locks.
        "ScrollLock" => Some(0x46),
        _ => None,
    }
}

/// Maps a W3C DOM `KeyboardEvent.code` string directly into a Linux `evdev`
/// keycode (`<linux/input-event-codes.h>`).
pub fn dom_code_to_evdev(code: &str) -> Option<u32> {
    match code {
        // Letters.
        "KeyA" => Some(30),
        "KeyB" => Some(48),
        "KeyC" => Some(46),
        "KeyD" => Some(32),
        "KeyE" => Some(18),
        "KeyF" => Some(33),
        "KeyG" => Some(34),
        "KeyH" => Some(35),
        "KeyI" => Some(23),
        "KeyJ" => Some(36),
        "KeyK" => Some(37),
        "KeyL" => Some(38),
        "KeyM" => Some(50),
        "KeyN" => Some(49),
        "KeyO" => Some(24),
        "KeyP" => Some(25),
        "KeyQ" => Some(16),
        "KeyR" => Some(19),
        "KeyS" => Some(31),
        "KeyT" => Some(20),
        "KeyU" => Some(22),
        "KeyV" => Some(47),
        "KeyW" => Some(17),
        "KeyX" => Some(45),
        "KeyY" => Some(21),
        "KeyZ" => Some(44),
        // Digits.
        "Digit1" => Some(2),
        "Digit2" => Some(3),
        "Digit3" => Some(4),
        "Digit4" => Some(5),
        "Digit5" => Some(6),
        "Digit6" => Some(7),
        "Digit7" => Some(8),
        "Digit8" => Some(9),
        "Digit9" => Some(10),
        "Digit0" => Some(11),
        // Punctuation and control row.
        "Escape" => Some(1),
        "Backspace" => Some(14),
        "Tab" => Some(15),
        "Minus" => Some(12),
        "Equal" => Some(13),
        "BracketLeft" => Some(26),
        "BracketRight" => Some(27),
        "Backslash" => Some(43),
        "IntlBackslash" => Some(86),
        "Semicolon" => Some(39),
        "Quote" => Some(40),
        "Backquote" => Some(41),
        "Enter" => Some(28),
        "Space" => Some(57),
        "Comma" => Some(51),
        "Period" => Some(52),
        "Slash" => Some(53),
        // Modifiers.
        "ShiftLeft" => Some(42),
        "ShiftRight" => Some(54),
        "ControlLeft" => Some(29),
        "ControlRight" => Some(97),
        "AltLeft" => Some(56),
        "AltRight" => Some(100),
        "MetaLeft" => Some(125),
        "MetaRight" => Some(126),
        "ContextMenu" => Some(127),
        "CapsLock" => Some(58),
        // Navigation cluster.
        "Insert" => Some(110),
        "Delete" => Some(111),
        "Home" => Some(102),
        "End" => Some(107),
        "PageUp" => Some(104),
        "PageDown" => Some(109),
        "ArrowUp" => Some(103),
        "ArrowDown" => Some(108),
        "ArrowLeft" => Some(105),
        "ArrowRight" => Some(106),
        // Function keys.
        "F1" => Some(59),
        "F2" => Some(60),
        "F3" => Some(61),
        "F4" => Some(62),
        "F5" => Some(63),
        "F6" => Some(64),
        "F7" => Some(65),
        "F8" => Some(66),
        "F9" => Some(67),
        "F10" => Some(68),
        "F11" => Some(87),
        "F12" => Some(88),
        // Numpad.
        "NumLock" => Some(69),
        "NumpadDivide" => Some(98),
        "NumpadMultiply" => Some(55),
        "NumpadSubtract" => Some(74),
        "NumpadAdd" => Some(78),
        "NumpadEnter" => Some(96),
        "NumpadDecimal" => Some(83),
        "Numpad0" => Some(82),
        "Numpad1" => Some(79),
        "Numpad2" => Some(80),
        "Numpad3" => Some(81),
        "Numpad4" => Some(75),
        "Numpad5" => Some(76),
        "Numpad6" => Some(77),
        "Numpad7" => Some(71),
        "Numpad8" => Some(72),
        "Numpad9" => Some(73),
        // Locks.
        "ScrollLock" => Some(70),
        _ => None,
    }
}

/// Maps common X11 keysym / xdotool names onto DOM `KeyboardEvent.code`.
pub fn legacy_key_alias(name: &str) -> Option<&'static str> {
    match name {
        "Return" => Some("Enter"),
        "KP_Enter" => Some("NumpadEnter"),
        "BackSpace" => Some("Backspace"),
        "Escape" => Some("Escape"),
        "Tab" => Some("Tab"),
        "space" => Some("Space"),
        "Left" => Some("ArrowLeft"),
        "Right" => Some("ArrowRight"),
        "Up" => Some("ArrowUp"),
        "Down" => Some("ArrowDown"),
        "Delete" => Some("Delete"),
        "Insert" => Some("Insert"),
        "Home" => Some("Home"),
        "End" => Some("End"),
        "Prior" | "Page_Up" => Some("PageUp"),
        "Next" | "Page_Down" => Some("PageDown"),
        "Control_L" | "ctrl" | "control" => Some("ControlLeft"),
        "Control_R" => Some("ControlRight"),
        "Shift_L" | "shift" => Some("ShiftLeft"),
        "Shift_R" => Some("ShiftRight"),
        "Alt_L" | "alt" => Some("AltLeft"),
        "Alt_R" => Some("AltRight"),
        "Super_L" | "Meta_L" | "super" | "win" => Some("MetaLeft"),
        "Super_R" | "Meta_R" => Some("MetaRight"),
        "Caps_Lock" => Some("CapsLock"),
        "minus" => Some("Minus"),
        "equal" => Some("Equal"),
        "bracketleft" => Some("BracketLeft"),
        "bracketright" => Some("BracketRight"),
        "backslash" => Some("Backslash"),
        "semicolon" => Some("Semicolon"),
        "apostrophe" => Some("Quote"),
        "grave" => Some("Backquote"),
        "comma" => Some("Comma"),
        "period" => Some("Period"),
        "slash" => Some("Slash"),
        _ => None,
    }
}

/// Maps a printable US-ASCII byte (plus `\n` and `\t`) to `(dom_code, shift)`.
pub fn ascii_text_key(ch: u8) -> Option<(&'static str, bool)> {
    const LOWER: [&str; 26] = [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK",
        "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV",
        "KeyW", "KeyX", "KeyY", "KeyZ",
    ];
    const DIGITS: [&str; 10] = [
        "Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8",
        "Digit9",
    ];
    match ch {
        b'a'..=b'z' => Some((LOWER[(ch - b'a') as usize], false)),
        b'A'..=b'Z' => Some((LOWER[(ch - b'A') as usize], true)),
        b'0'..=b'9' => Some((DIGITS[(ch - b'0') as usize], false)),
        b'\n' => Some(("Enter", false)),
        b'\t' => Some(("Tab", false)),
        b' ' => Some(("Space", false)),
        b'-' => Some(("Minus", false)),
        b'=' => Some(("Equal", false)),
        b',' => Some(("Comma", false)),
        b'.' => Some(("Period", false)),
        b'/' => Some(("Slash", false)),
        b'\'' => Some(("Quote", false)),
        b';' => Some(("Semicolon", false)),
        b'[' => Some(("BracketLeft", false)),
        b']' => Some(("BracketRight", false)),
        b'\\' => Some(("Backslash", false)),
        b'`' => Some(("Backquote", false)),
        b'!' => Some(("Digit1", true)),
        b'@' => Some(("Digit2", true)),
        b'#' => Some(("Digit3", true)),
        b'$' => Some(("Digit4", true)),
        b'%' => Some(("Digit5", true)),
        b'^' => Some(("Digit6", true)),
        b'&' => Some(("Digit7", true)),
        b'*' => Some(("Digit8", true)),
        b'(' => Some(("Digit9", true)),
        b')' => Some(("Digit0", true)),
        b'_' => Some(("Minus", true)),
        b'+' => Some(("Equal", true)),
        b':' => Some(("Semicolon", true)),
        b'"' => Some(("Quote", true)),
        b'<' => Some(("Comma", true)),
        b'>' => Some(("Period", true)),
        b'?' => Some(("Slash", true)),
        b'{' => Some(("BracketLeft", true)),
        b'}' => Some(("BracketRight", true)),
        b'|' => Some(("Backslash", true)),
        b'~' => Some(("Backquote", true)),
        _ => None,
    }
}

/// Resolves a DOM code, X11 keysym alias, or single US-ASCII character into
/// `(qemu_key_number, shift)`.
pub fn resolve_legacy_key(name: &str) -> Option<(u32, bool)> {
    if let Some(n) = dom_key_number(name) {
        return Some((n, false));
    }
    if let Some(alias) = legacy_key_alias(name)
        && let Some(n) = dom_key_number(alias)
    {
        return Some((n, false));
    }
    let bytes = name.as_bytes();
    if bytes.len() == 1
        && let Some((code, shift)) = ascii_text_key(bytes[0])
        && let Some(n) = dom_key_number(code)
    {
        return Some((n, shift));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_and_dom_agree_on_core_keys() {
        let pairs = [
            (1, "Escape"),
            (14, "Backspace"),
            (15, "Tab"),
            (28, "Enter"),
            (29, "ControlLeft"),
            (30, "KeyA"),
            (42, "ShiftLeft"),
            (57, "Space"),
            (59, "F1"),
            (68, "F10"),
            (87, "F11"),
            (88, "F12"),
            (96, "NumpadEnter"),
            (97, "ControlRight"),
            (100, "AltRight"),
            (102, "Home"),
            (103, "ArrowUp"),
            (105, "ArrowLeft"),
            (106, "ArrowRight"),
            (107, "End"),
            (108, "ArrowDown"),
            (111, "Delete"),
            (125, "MetaLeft"),
            (126, "MetaRight"),
            (127, "ContextMenu"),
        ];
        for (evdev, dom) in pairs {
            assert_eq!(
                evdev_to_qemu_key_number(evdev),
                dom_key_number(dom),
                "evdev {evdev} vs DOM {dom}"
            );
        }
    }

    #[test]
    fn automation_extended_keys_use_qemu_at_set1_numbers() {
        for (evdev, qemu) in [
            (99, 0x54),
            (119, 0x146),
            (183, 0x5D),
            (184, 0x5E),
            (185, 0x5F),
            (186, 0x55),
            (187, 0x103),
            (188, 0x177),
            (189, 0x104),
            (190, 0x5A),
            (191, 0x74),
            (192, 0x179),
            (193, 0x6D),
            (194, 0x6F),
        ] {
            assert_eq!(evdev_to_qemu_key_number(evdev), Some(qemu));
        }
    }

    #[test]
    fn mouse_buttons_map_to_qemu_indices() {
        assert_eq!(linux_button_to_qemu(0x110), Some(QEMU_BTN_LEFT));
        assert_eq!(linux_button_to_qemu(0x112), Some(QEMU_BTN_MIDDLE));
        assert_eq!(linux_button_to_qemu(0x111), Some(QEMU_BTN_RIGHT));
        assert_eq!(linux_button_to_qemu(0x113), Some(QEMU_BTN_SIDE));
        assert_eq!(linux_button_to_qemu(0x114), Some(QEMU_BTN_EXTRA));
        assert_eq!(linux_button_to_qemu(0x100), None);
    }

    #[test]
    fn ascii_and_legacy_key_resolution() {
        assert_eq!(resolve_legacy_key("a"), Some((0x1E, false)));
        assert_eq!(resolve_legacy_key("A"), Some((0x1E, true)));
        assert_eq!(resolve_legacy_key("!"), Some((0x02, true)));
        assert_eq!(resolve_legacy_key("Return"), Some((0x1C, false)));
        assert_eq!(resolve_legacy_key("Super_L"), Some((0xDB, false)));
        assert_eq!(resolve_legacy_key("unknown_key"), None);
    }

    #[test]
    fn dom_code_to_evdev_round_trips_through_qemu_key_numbers() {
        let codes = [
            "Escape",
            "Backspace",
            "Tab",
            "Enter",
            "Space",
            "KeyA",
            "KeyZ",
            "Digit0",
            "Digit9",
            "Minus",
            "Equal",
            "BracketLeft",
            "BracketRight",
            "Backslash",
            "IntlBackslash",
            "Semicolon",
            "Quote",
            "Backquote",
            "Comma",
            "Period",
            "Slash",
            "ShiftLeft",
            "ShiftRight",
            "ControlLeft",
            "ControlRight",
            "AltLeft",
            "AltRight",
            "MetaLeft",
            "MetaRight",
            "ContextMenu",
            "CapsLock",
            "Insert",
            "Delete",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "F1",
            "F12",
            "NumLock",
            "Numpad0",
            "NumpadEnter",
            "ScrollLock",
        ];
        assert_eq!(dom_code_to_evdev("Backspace"), Some(14));
        for code in codes {
            let evdev = dom_code_to_evdev(code).expect(code);
            assert_eq!(
                evdev_to_qemu_key_number(evdev),
                dom_key_number(code),
                "dom_code_to_evdev({code}) -> evdev {evdev} disagreed with dom_key_number"
            );
        }
        assert_eq!(dom_code_to_evdev("NotAKey"), None);
    }
}
