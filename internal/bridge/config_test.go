package bridge

import (
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func envMap(m map[string]string) func(string) string {
	return func(k string) string { return m[k] }
}

func TestLoadConfigDBusDefaults(t *testing.T) {
	cfg, err := LoadConfig(envMap(map[string]string{
		"QMP_SOCKET": "/run/qemu/qmp.sock",
	}))
	if err != nil {
		t.Fatalf("LoadConfig: %v", err)
	}
	if cfg.Backend != BackendDBus {
		t.Errorf("Backend = %q, want %q", cfg.Backend, BackendDBus)
	}
	if cfg.QMPSocket != "/run/qemu/qmp.sock" {
		t.Errorf("QMPSocket = %q", cfg.QMPSocket)
	}
	if cfg.HealXHCITablet {
		t.Errorf("HealXHCITablet = true, want false by default")
	}
	if !cfg.DBusSharedMap {
		t.Errorf("DBusSharedMap = false, want true by default")
	}
	if cfg.DisplayNum != ":99" || cfg.DisplayWidth != 1920 || cfg.DisplayHeight != 1080 || cfg.FPS != 60 {
		t.Errorf("display = %s %dx%d@%d", cfg.DisplayNum, cfg.DisplayWidth, cfg.DisplayHeight, cfg.FPS)
	}
	if cfg.Size() != "1920x1080" {
		t.Errorf("Size() = %q", cfg.Size())
	}
	if cfg.SelkiesPort != 8080 || cfg.SelkiesBindHost != "0.0.0.0" || cfg.SelkiesEncoder != "x264enc" {
		t.Errorf("selkies = %s:%d enc=%q", cfg.SelkiesBindHost, cfg.SelkiesPort, cfg.SelkiesEncoder)
	}
	if cfg.AuthEnabled() {
		t.Errorf("AuthEnabled = true, want false")
	}
	if cfg.SlogLevel() != slog.LevelInfo {
		t.Errorf("SlogLevel = %v, want info", cfg.SlogLevel())
	}
}

func TestLoadConfigDBusRequiresQMPSocket(t *testing.T) {
	if _, err := LoadConfig(envMap(map[string]string{})); err == nil || !strings.Contains(err.Error(), "QMP_SOCKET") {
		t.Fatalf("err = %v, want QMP_SOCKET required error", err)
	}
}

func TestLoadConfigRDPAndPasswordFile(t *testing.T) {
	dir := t.TempDir()
	pwFile := filepath.Join(dir, "rdp.pass")
	if err := os.WriteFile(pwFile, []byte("S3cr3t!Pass\r\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	cfg, err := LoadConfig(envMap(map[string]string{
		"BACKEND":               "rdp",
		"RDP_HOST":              "10.0.0.5",
		"RDP_PORT":              "3390",
		"RDP_USER":              "Administrator",
		"RDP_PASSWORD":          "ignored-when-file-set",
		"RDP_PASSWORD_FILE":     pwFile,
		"DISPLAY_NUM":           ":42",
		"DISPLAY_WIDTH":         "2560",
		"DISPLAY_HEIGHT":        "1440",
		"FPS":                   "30",
		"SELKIES_PORT":          "9090",
		"SELKIES_BIND_HOST":     "127.0.0.1",
		"SELKIES_AUTH_USER":     "admin",
		"SELKIES_AUTH_PASSWORD": "pw",
		"SELKIES_ENCODER":       "h264enc",
		"SELKIES_BITRATE":       "8000",
		"LOG_LEVEL":             "debug",
	}))
	if err != nil {
		t.Fatalf("LoadConfig: %v", err)
	}
	if cfg.Backend != BackendRDP || cfg.RDPHost != "10.0.0.5" || cfg.RDPPort != 3390 || cfg.RDPUser != "Administrator" {
		t.Errorf("rdp config = %+v", cfg)
	}
	if cfg.RDPPassword != "S3cr3t!Pass" {
		t.Errorf("RDPPassword = %q, want trimmed file contents", cfg.RDPPassword)
	}
	if !cfg.AuthEnabled() {
		t.Error("AuthEnabled = false, want true")
	}
	if cfg.SelkiesBitrate != "8000" || cfg.SelkiesEncoder != "h264enc" || cfg.SelkiesBindHost != "127.0.0.1" {
		t.Errorf("selkies config = %+v", cfg)
	}
	if cfg.SlogLevel() != slog.LevelDebug {
		t.Errorf("SlogLevel = %v, want debug", cfg.SlogLevel())
	}
}

func TestLoadConfigValidationErrors(t *testing.T) {
	cases := map[string]map[string]string{
		"bad backend":          {"BACKEND": "vnc"},
		"bad heal bool":        {"QMP_SOCKET": "/q.sock", "QEMU_HEAL_XHCI_TABLET": "maybe"},
		"bad rdp port":         {"BACKEND": "rdp", "RDP_PORT": "99999"},
		"missing pw file":      {"BACKEND": "rdp", "RDP_PASSWORD_FILE": "/nonexistent/rdp.pass"},
		"bad display":          {"QMP_SOCKET": "/q.sock", "DISPLAY_NUM": "99"},
		"bad width":            {"QMP_SOCKET": "/q.sock", "DISPLAY_WIDTH": "0"},
		"bad height":           {"QMP_SOCKET": "/q.sock", "DISPLAY_HEIGHT": "99999"},
		"bad fps":              {"QMP_SOCKET": "/q.sock", "FPS": "500"},
		"bad selkies port":     {"QMP_SOCKET": "/q.sock", "SELKIES_PORT": "0"},
		"half auth user only":  {"QMP_SOCKET": "/q.sock", "SELKIES_AUTH_USER": "alice"},
		"half auth pass only":  {"QMP_SOCKET": "/q.sock", "SELKIES_AUTH_PASSWORD": "secret"},
		"bad log level":        {"QMP_SOCKET": "/q.sock", "LOG_LEVEL": "verbose"},
		"bad rdp gfx mode":     {"BACKEND": "rdp", "RDP_GFX_MODE": "hevc"},
		"bad shared map bool":  {"QMP_SOCKET": "/q.sock", "QEMU_DBUS_SHARED_MAP": "maybe"},
	}
	for name, env := range cases {
		t.Run(name, func(t *testing.T) {
			if _, err := LoadConfig(envMap(env)); err == nil {
				t.Fatalf("expected error for %s, got nil", name)
			}
		})
	}
}

func TestLoadConfigRDPGFXModes(t *testing.T) {
	for _, mode := range []string{"rfx", "avc444", "avc420", "progressive"} {
		cfg, err := LoadConfig(envMap(map[string]string{
			"BACKEND":      "rdp",
			"RDP_GFX_MODE": mode,
		}))
		if err != nil {
			t.Fatalf("RDP_GFX_MODE=%q failed: %v", mode, err)
		}
		if cfg.RDPGFXMode != mode {
			t.Errorf("RDPGFXMode = %q, want %q", cfg.RDPGFXMode, mode)
		}
	}
}
