package bridge

// domKeyNumbers maps W3C DOM KeyboardEvent.code values to QEMU key numbers for
// org.qemu.Display1.Keyboard Press/Release: PC AT set-1 scancodes with
// E0-prefixed extended keys OR'd with 0x100.
//
// Codes without a clean AT set-1 spelling (Pause, PrintScreen) are omitted and
// dropped by callers.
var domKeyNumbers = map[string]uint32{
	// Letters (set-1 QWERTY row order).
	"KeyA": 0x1E, "KeyB": 0x30, "KeyC": 0x2E, "KeyD": 0x20, "KeyE": 0x12,
	"KeyF": 0x21, "KeyG": 0x22, "KeyH": 0x23, "KeyI": 0x17, "KeyJ": 0x24,
	"KeyK": 0x25, "KeyL": 0x26, "KeyM": 0x32, "KeyN": 0x31, "KeyO": 0x18,
	"KeyP": 0x19, "KeyQ": 0x10, "KeyR": 0x13, "KeyS": 0x1F, "KeyT": 0x14,
	"KeyU": 0x16, "KeyV": 0x2F, "KeyW": 0x11, "KeyX": 0x2D, "KeyY": 0x15,
	"KeyZ": 0x2C,
	// Digits.
	"Digit1": 0x02, "Digit2": 0x03, "Digit3": 0x04, "Digit4": 0x05,
	"Digit5": 0x06, "Digit6": 0x07, "Digit7": 0x08, "Digit8": 0x09,
	"Digit9": 0x0A, "Digit0": 0x0B,
	// Punctuation and control row.
	"Escape": 0x01, "Backspace": 0x0E, "Tab": 0x0F, "Minus": 0x0C,
	"Equal": 0x0D, "BracketLeft": 0x1A, "BracketRight": 0x1B,
	"Backslash": 0x2B, "IntlBackslash": 0x56, "Semicolon": 0x27,
	"Quote": 0x28, "Backquote": 0x29, "Enter": 0x1C, "Space": 0x39,
	"Comma": 0x33, "Period": 0x34, "Slash": 0x35,
	// Modifiers.
	"ShiftLeft": 0x2A, "ShiftRight": 0x36, "ControlLeft": 0x1D,
	"ControlRight": 0x100 | 0x1D, "AltLeft": 0x38, "AltRight": 0x100 | 0x38,
	"MetaLeft": 0xDB, "MetaRight": 0xDC, "ContextMenu": 0x100 | 0x5D,
	"CapsLock": 0x3A,
	// Navigation cluster (E0-prefixed).
	"Insert": 0x100 | 0x52, "Delete": 0x100 | 0x53, "Home": 0x100 | 0x47,
	"End": 0x100 | 0x4F, "PageUp": 0x100 | 0x49, "PageDown": 0x100 | 0x51,
	"ArrowUp": 0x100 | 0x48, "ArrowDown": 0x100 | 0x50,
	"ArrowLeft": 0x100 | 0x4B, "ArrowRight": 0x100 | 0x4D,
	// Function keys.
	"F1": 0x3B, "F2": 0x3C, "F3": 0x3D, "F4": 0x3E, "F5": 0x3F, "F6": 0x40,
	"F7": 0x41, "F8": 0x42, "F9": 0x43, "F10": 0x44, "F11": 0x57, "F12": 0x58,
	// Numpad.
	"NumLock": 0x45, "NumpadDivide": 0x100 | 0x35, "NumpadMultiply": 0x37,
	"NumpadSubtract": 0x4A, "NumpadAdd": 0x4E,
	"NumpadEnter": 0x100 | 0x1C, "NumpadDecimal": 0x53,
	"Numpad0": 0x52, "Numpad1": 0x4F, "Numpad2": 0x50, "Numpad3": 0x51,
	"Numpad4": 0x4B, "Numpad5": 0x4C, "Numpad6": 0x4D, "Numpad7": 0x47,
	"Numpad8": 0x48, "Numpad9": 0x49,
	// Locks.
	"ScrollLock": 0x46,
}

// domKeyNumber resolves a DOM KeyboardEvent.code to a QEMU AT set-1 key number.
func domKeyNumber(code string) (uint32, bool) {
	n, ok := domKeyNumbers[code]
	return n, ok
}

// legacyKeyAliases maps common X11 keysym and xdotool names onto DOM
// KeyboardEvent.code names.
var legacyKeyAliases = map[string]string{
	"Return":       "Enter",
	"KP_Enter":     "NumpadEnter",
	"BackSpace":    "Backspace",
	"Escape":       "Escape",
	"Tab":          "Tab",
	"space":        "Space",
	"Left":         "ArrowLeft",
	"Right":        "ArrowRight",
	"Up":           "ArrowUp",
	"Down":         "ArrowDown",
	"Delete":       "Delete",
	"Insert":       "Insert",
	"Home":         "Home",
	"End":          "End",
	"Prior":        "PageUp",
	"Page_Up":      "PageUp",
	"Next":         "PageDown",
	"Page_Down":    "PageDown",
	"Control_L":    "ControlLeft",
	"Control_R":    "ControlRight",
	"ctrl":         "ControlLeft",
	"control":      "ControlLeft",
	"Shift_L":      "ShiftLeft",
	"Shift_R":      "ShiftRight",
	"shift":        "ShiftLeft",
	"Alt_L":        "AltLeft",
	"Alt_R":        "AltRight",
	"alt":          "AltLeft",
	"Super_L":      "MetaLeft",
	"Super_R":      "MetaRight",
	"Meta_L":       "MetaLeft",
	"Meta_R":       "MetaRight",
	"super":        "MetaLeft",
	"win":          "MetaLeft",
	"Caps_Lock":    "CapsLock",
	"minus":        "Minus",
	"equal":        "Equal",
	"bracketleft":  "BracketLeft",
	"bracketright": "BracketRight",
	"backslash":    "Backslash",
	"semicolon":    "Semicolon",
	"apostrophe":   "Quote",
	"grave":        "Backquote",
	"comma":        "Comma",
	"period":       "Period",
	"slash":        "Slash",
}

// asciiTextKey maps a printable US-ASCII byte (plus newline and tab) onto its
// US-QWERTY DOM KeyboardEvent.code and whether ShiftLeft is required.
func asciiTextKey(ch byte) (code string, shift, ok bool) {
	switch {
	case ch >= 'a' && ch <= 'z':
		return "Key" + string(ch-'a'+'A'), false, true
	case ch >= 'A' && ch <= 'Z':
		return "Key" + string(ch), true, true
	case ch >= '0' && ch <= '9':
		return "Digit" + string(ch), false, true
	}
	switch ch {
	case '\n':
		return "Enter", false, true
	case '\t':
		return "Tab", false, true
	case ' ':
		return "Space", false, true
	case '-':
		return "Minus", false, true
	case '=':
		return "Equal", false, true
	case ',':
		return "Comma", false, true
	case '.':
		return "Period", false, true
	case '/':
		return "Slash", false, true
	case '\'':
		return "Quote", false, true
	case ';':
		return "Semicolon", false, true
	case '[':
		return "BracketLeft", false, true
	case ']':
		return "BracketRight", false, true
	case '\\':
		return "Backslash", false, true
	case '`':
		return "Backquote", false, true
	case '!':
		return "Digit1", true, true
	case '@':
		return "Digit2", true, true
	case '#':
		return "Digit3", true, true
	case '$':
		return "Digit4", true, true
	case '%':
		return "Digit5", true, true
	case '^':
		return "Digit6", true, true
	case '&':
		return "Digit7", true, true
	case '*':
		return "Digit8", true, true
	case '(':
		return "Digit9", true, true
	case ')':
		return "Digit0", true, true
	case '_':
		return "Minus", true, true
	case '+':
		return "Equal", true, true
	case ':':
		return "Semicolon", true, true
	case '"':
		return "Quote", true, true
	case '<':
		return "Comma", true, true
	case '>':
		return "Period", true, true
	case '?':
		return "Slash", true, true
	case '{':
		return "BracketLeft", true, true
	case '}':
		return "BracketRight", true, true
	case '|':
		return "Backslash", true, true
	case '~':
		return "Backquote", true, true
	default:
		return "", false, false
	}
}

// resolveLegacyKey translates a DOM code, X11/xdotool keysym alias, or single
// printable US-ASCII character into a DOM code and shift requirement.
func resolveLegacyKey(name string) (code string, shift, ok bool) {
	if _, ok := domKeyNumber(name); ok {
		return name, false, true
	}
	if alias, ok := legacyKeyAliases[name]; ok {
		if _, mapped := domKeyNumber(alias); mapped {
			return alias, false, true
		}
	}
	if len(name) == 1 {
		if c, sh, ok := asciiTextKey(name[0]); ok {
			if _, mapped := domKeyNumber(c); mapped {
				return c, sh, true
			}
		}
	}
	return "", false, false
}
