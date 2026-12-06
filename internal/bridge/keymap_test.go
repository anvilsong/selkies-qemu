package bridge

import "testing"

// canonicalDomKeyNumbers is an independent reference table mapping DOM
// KeyboardEvent.code values to QEMU AT set-1 key numbers.
var canonicalDomKeyNumbers = map[string]uint32{
	"KeyQ": 0x10, "KeyW": 0x11, "KeyE": 0x12, "KeyR": 0x13, "KeyT": 0x14,
	"KeyY": 0x15, "KeyU": 0x16, "KeyI": 0x17, "KeyO": 0x18, "KeyP": 0x19,
	"KeyA": 0x1E, "KeyS": 0x1F, "KeyD": 0x20, "KeyF": 0x21, "KeyG": 0x22,
	"KeyH": 0x23, "KeyJ": 0x24, "KeyK": 0x25, "KeyL": 0x26,
	"KeyZ": 0x2C, "KeyX": 0x2D, "KeyC": 0x2E, "KeyV": 0x2F, "KeyB": 0x30,
	"KeyN": 0x31, "KeyM": 0x32,
	"Digit1": 0x02, "Digit2": 0x03, "Digit3": 0x04, "Digit4": 0x05,
	"Digit5": 0x06, "Digit6": 0x07, "Digit7": 0x08, "Digit8": 0x09,
	"Digit9": 0x0A, "Digit0": 0x0B,
	"Escape": 0x01, "Minus": 0x0C, "Equal": 0x0D, "Backspace": 0x0E,
	"Tab": 0x0F, "BracketLeft": 0x1A, "BracketRight": 0x1B, "Enter": 0x1C,
	"Semicolon": 0x27, "Quote": 0x28, "Backquote": 0x29, "Backslash": 0x2B,
	"IntlBackslash": 0x56, "Space": 0x39, "Comma": 0x33, "Period": 0x34,
	"Slash": 0x35,
	"ControlLeft": 0x1D, "ShiftLeft": 0x2A, "ShiftRight": 0x36,
	"AltLeft": 0x38, "CapsLock": 0x3A,
	"ControlRight": 0x100 | 0x1D, "AltRight": 0x100 | 0x38,
	"MetaLeft": 0xDB, "MetaRight": 0xDC,
	"ContextMenu": 0x100 | 0x5D,
	"Insert": 0x100 | 0x52, "Delete": 0x100 | 0x53, "Home": 0x100 | 0x47,
	"End": 0x100 | 0x4F, "PageUp": 0x100 | 0x49, "PageDown": 0x100 | 0x51,
	"ArrowUp": 0x100 | 0x48, "ArrowDown": 0x100 | 0x50,
	"ArrowLeft": 0x100 | 0x4B, "ArrowRight": 0x100 | 0x4D,
	"F1": 0x3B, "F2": 0x3C, "F3": 0x3D, "F4": 0x3E, "F5": 0x3F, "F6": 0x40,
	"F7": 0x41, "F8": 0x42, "F9": 0x43, "F10": 0x44, "F11": 0x57, "F12": 0x58,
	"NumLock": 0x45, "NumpadDivide": 0x100 | 0x35, "NumpadMultiply": 0x37,
	"NumpadSubtract": 0x4A, "NumpadAdd": 0x4E,
	"NumpadEnter": 0x100 | 0x1C, "NumpadDecimal": 0x53,
	"Numpad0": 0x52, "Numpad1": 0x4F, "Numpad2": 0x50, "Numpad3": 0x51,
	"Numpad4": 0x4B, "Numpad5": 0x4C, "Numpad6": 0x4D, "Numpad7": 0x47,
	"Numpad8": 0x48, "Numpad9": 0x49,
	"ScrollLock": 0x46,
}

func TestDomKeyNumberMatchesCanonicalTable(t *testing.T) {
	if len(domKeyNumbers) != len(canonicalDomKeyNumbers) {
		t.Errorf("domKeyNumbers has %d entries, canonical has %d", len(domKeyNumbers), len(canonicalDomKeyNumbers))
	}
	for code, want := range canonicalDomKeyNumbers {
		got, ok := domKeyNumber(code)
		if !ok || got != want {
			t.Errorf("domKeyNumber(%q) = %x, %v; want %x", code, got, ok, want)
		}
	}
	for code := range domKeyNumbers {
		if _, ok := canonicalDomKeyNumbers[code]; !ok {
			t.Errorf("domKeyNumbers has unexpected entry %q = %x", code, domKeyNumbers[code])
		}
	}
}

func TestDomKeyNumberLettersAreQWERTYOrdered(t *testing.T) {
	rows := [][]string{
		{"KeyQ", "KeyW", "KeyE", "KeyR", "KeyT", "KeyY", "KeyU", "KeyI", "KeyO", "KeyP"},
		{"KeyA", "KeyS", "KeyD", "KeyF", "KeyG", "KeyH", "KeyJ", "KeyK", "KeyL"},
		{"KeyZ", "KeyX", "KeyC", "KeyV", "KeyB", "KeyN", "KeyM"},
	}
	starts := []uint32{0x10, 0x1E, 0x2C}
	for r, row := range rows {
		for i, code := range row {
			want := starts[r] + uint32(i)
			if got, _ := domKeyNumber(code); got != want {
				t.Errorf("domKeyNumber(%q) = %x, want %x", code, got, want)
			}
		}
	}
}

func TestDomKeyNumberOnlyCapsLockIs3A(t *testing.T) {
	for code, n := range domKeyNumbers {
		if n == 0x3A && code != "CapsLock" {
			t.Errorf("domKeyNumber(%q) = 0x3A (CapsLock)", code)
		}
		if code == "CapsLock" && n != 0x3A {
			t.Errorf("domKeyNumber(CapsLock) = %x, want 0x3A", n)
		}
	}
}

func TestDomKeyNumberNoDuplicateScancodes(t *testing.T) {
	seen := map[uint32]string{}
	for code, n := range domKeyNumbers {
		if prev, ok := seen[n]; ok {
			t.Errorf("scancode %x shared by %q and %q", n, prev, code)
		}
		seen[n] = code
	}
}

func TestDomKeyNumberExtendedFlagMatchesSet1Encoding(t *testing.T) {
	extended := map[string]bool{
		"ControlRight": true, "AltRight": true,
		"ContextMenu": true, "Insert": true, "Delete": true, "Home": true, "End": true,
		"PageUp": true, "PageDown": true, "ArrowUp": true, "ArrowDown": true,
		"ArrowLeft": true, "ArrowRight": true, "NumpadDivide": true, "NumpadEnter": true,
	}
	for code, n := range domKeyNumbers {
		if want := extended[code]; want != (n&0x100 != 0) {
			t.Errorf("domKeyNumber(%q) = %#x; extended flag = %v, want %v", code, n, n&0x100 != 0, want)
		}
		if n&^0x1FF != 0 {
			t.Errorf("domKeyNumber(%q) = %#x; bits above 0x1FF set", code, n)
		}
	}
}

func TestDomKeyNumberUnmappedDrops(t *testing.T) {
	for _, code := range []string{"Pause", "PrintScreen", "Fn", "KeyZZ", ""} {
		if n, ok := domKeyNumber(code); ok {
			t.Errorf("domKeyNumber(%q) = %x, true; want drop", code, n)
		}
	}
}

func TestResolveLegacyKey(t *testing.T) {
	cases := []struct {
		in    string
		code  string
		shift bool
		ok    bool
	}{
		{"KeyA", "KeyA", false, true},
		{"Return", "Enter", false, true},
		{"BackSpace", "Backspace", false, true},
		{"Super_L", "MetaLeft", false, true},
		{"a", "KeyA", false, true},
		{"A", "KeyA", true, true},
		{"5", "Digit5", false, true},
		{"!", "Digit1", true, true},
		{"~", "Backquote", true, true},
		{"|", "Backslash", true, true},
		{"\n", "Enter", false, true},
		{"\t", "Tab", false, true},
		{" ", "Space", false, true},
		{"", "", false, false},
		{"UnknownKey", "", false, false},
		{"\x00", "", false, false},
	}
	for _, tc := range cases {
		code, shift, ok := resolveLegacyKey(tc.in)
		if code != tc.code || shift != tc.shift || ok != tc.ok {
			t.Errorf("resolveLegacyKey(%q) = (%q, %v, %v), want (%q, %v, %v)",
				tc.in, code, shift, ok, tc.code, tc.shift, tc.ok)
		}
	}
}
