package bridge

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func envToMap(t *testing.T, env []string) map[string]string {
	t.Helper()
	seen := make(map[string]string, len(env))
	for _, kv := range env {
		k, v, _ := strings.Cut(kv, "=")
		if _, dup := seen[k]; dup {
			t.Errorf("duplicate env key %s", k)
		}
		seen[k] = v
	}
	return seen
}

func TestSelkiesEnvLockdown(t *testing.T) {
	cfg := Config{
		Backend:         BackendRDP,
		DisplayNum:      ":77",
		DisplayWidth:    1920,
		DisplayHeight:   1080,
		FPS:             60,
		SelkiesPort:     8080,
		SelkiesBindHost: "0.0.0.0",
		SelkiesEncoder:  "x264enc",
		SelkiesBitrate:  "6000",
	}
	base := []string{
		"PATH=/usr/bin",
		"SELKIES_ENABLE_RESIZE=true",
		"SELKIES_MANUAL_RESOLUTION=false",
		"SELKIES_MANUAL_WIDTH=800",
		"SELKIES_MANUAL_HEIGHT=600",
		"DISPLAY=:0",
		"SELKIES_ENCODER=jpeg",
		"SELKIES_MASTER_TOKEN=leaked-token",
	}
	seen := envToMap(t, selkiesEnv(cfg, base))

	for _, k := range []string{
		"ENABLE_BASIC_AUTH", "ENABLE_DUAL_MODE",
		"GAMEPAD_ENABLED", "MICROPHONE_ENABLED", "WEBCAM_ENABLED", "PRINTING_ENABLED", "COMMAND_ENABLED",
	} {
		if got := seen["SELKIES_"+k]; got != "false|locked" {
			t.Errorf("SELKIES_%s = %q, want false|locked", k, got)
		}
	}
	// RDP enables dynamic resize (paired with xfreerdp3 +dynamic-resolution)
	// and strips inherited SELKIES_MANUAL_{WIDTH,HEIGHT} so selkies 2.3.0 does
	// not lock resize off.
	if got := seen["SELKIES_ENABLE_RESIZE"]; got != "true" {
		t.Errorf("SELKIES_ENABLE_RESIZE = %q, want true on rdp backend", got)
	}
	if got := seen["SELKIES_MANUAL_RESOLUTION"]; got != "false" {
		t.Errorf("SELKIES_MANUAL_RESOLUTION = %q, want false on rdp backend", got)
	}
	if _, ok := seen["SELKIES_MANUAL_WIDTH"]; ok {
		t.Errorf("rdp backend must strip SELKIES_MANUAL_WIDTH so dynamic resize works")
	}
	if _, ok := seen["SELKIES_MANUAL_HEIGHT"]; ok {
		t.Errorf("rdp backend must strip SELKIES_MANUAL_HEIGHT so dynamic resize works")
	}
	for k, want := range map[string]string{
		"SELKIES_MODE":              "websockets",
		"SELKIES_FILE_TRANSFERS":    "none",
		"SELKIES_AUDIO_DEVICE_NAME": pulseSinkName + ".monitor",
		"SELKIES_ENCODER":           "x264enc",
		"SELKIES_VIDEO_BITRATE":     "6000",
		"SELKIES_FRAMERATE":         "60",
		"SELKIES_BIND_HOST":         "0.0.0.0",
		"DISPLAY":                   ":77",
		"PULSE_SERVER":              "unix:" + pulseSock,
		"PATH":                      "/usr/bin",
	} {
		if seen[k] != want {
			t.Errorf("%s = %q, want %q", k, seen[k], want)
		}
	}
	if _, ok := seen["SELKIES_MASTER_TOKEN"]; ok {
		t.Errorf("unarmed env must strip inherited SELKIES_MASTER_TOKEN")
	}
	if strings.Contains(seen["SELKIES_ENCODER"], "locked") || strings.Contains(seen["SELKIES_FRAMERATE"], "locked") ||
		strings.Contains(seen["SELKIES_AUDIO_DEVICE_NAME"], "locked") {
		t.Error("encoder/framerate/audio device must stay unlocked")
	}
}

func TestSelkiesEnvAuthPinsMasterTokenEmpty(t *testing.T) {
	base := []string{"SELKIES_MASTER_TOKEN=inherited", "SELKIES_ENABLE_BASIC_AUTH=false", "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD=view"}
	for _, backend := range []string{BackendDBus, BackendRDP} {
		cfg := Config{
			Backend:             backend,
			DisplayNum:          ":99",
			DisplayWidth:        1600,
			DisplayHeight:       900,
			FPS:                 60,
			SelkiesAuthUser:     "operator",
			SelkiesAuthPassword: "secret-password",
		}
		seen := envToMap(t, selkiesEnv(cfg, base))
		for k, want := range map[string]string{
			"SELKIES_ENABLE_BASIC_AUTH":            "true|locked",
			"SELKIES_BASIC_AUTH_USER":              "operator",
			"SELKIES_BASIC_AUTH_PASSWORD":          "secret-password",
			"SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD": "",
			"SELKIES_MASTER_TOKEN":                 "",
		} {
			if got, ok := seen[k]; !ok || got != want {
				t.Errorf("%s: %s = %q (present=%v), want %q", backend, k, got, ok, want)
			}
		}
	}
}

func TestSelkiesEnvDBusClipboardAndMacCmd(t *testing.T) {
	dbusCfg := Config{Backend: BackendDBus, DisplayNum: ":99", HealXHCITablet: true}
	seen := envToMap(t, selkiesEnv(dbusCfg, []string{"SELKIES_MAC_CMD_AS_CTRL=true"}))
	if seen["SELKIES_ENABLE_CLIPBOARD"] != "false" || seen["SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD"] != "false|locked" {
		t.Errorf("dbus clipboard lockdown missing: %v", seen)
	}
	if seen["SELKIES_ENABLE_RESIZE"] != "false|locked" || seen["SELKIES_MANUAL_RESOLUTION"] != "true|locked" {
		t.Errorf("dbus resize lockdown missing: enable=%q manual=%q", seen["SELKIES_ENABLE_RESIZE"], seen["SELKIES_MANUAL_RESOLUTION"])
	}
	if seen["SELKIES_MANUAL_WIDTH"] != "1920" || seen["SELKIES_MANUAL_HEIGHT"] != "1080" {
		t.Errorf("dbus manual resolution size = %sx%s, want 1920x1080", seen["SELKIES_MANUAL_WIDTH"], seen["SELKIES_MANUAL_HEIGHT"])
	}
	if seen["SELKIES_MAC_CMD_AS_CTRL"] != "false|locked" {
		t.Errorf("SELKIES_MAC_CMD_AS_CTRL = %q, want false|locked when HealXHCITablet=true", seen["SELKIES_MAC_CMD_AS_CTRL"])
	}
	if seen["CAPTURE_CURSOR"] != "0" {
		t.Errorf("CAPTURE_CURSOR = %q, want 0 by default on dbus backend", seen["CAPTURE_CURSOR"])
	}

	// Explicit caller overrides for CAPTURE_CURSOR and SELKIES_MAC_CMD_AS_CTRL
	// (when HealXHCITablet=false, e.g. macOS with mac-tab0 already on port=4).
	noHealCfg := Config{Backend: BackendDBus, DisplayNum: ":99", HealXHCITablet: false}
	overrideSeen := envToMap(t, selkiesEnv(noHealCfg, []string{
		"CAPTURE_CURSOR=1",
		"SELKIES_MAC_CMD_AS_CTRL=false|locked",
	}))
	if overrideSeen["CAPTURE_CURSOR"] != "1" {
		t.Errorf("explicit CAPTURE_CURSOR override = %q, want 1", overrideSeen["CAPTURE_CURSOR"])
	}
	if overrideSeen["SELKIES_MAC_CMD_AS_CTRL"] != "false|locked" {
		t.Errorf("explicit SELKIES_MAC_CMD_AS_CTRL override = %q, want false|locked", overrideSeen["SELKIES_MAC_CMD_AS_CTRL"])
	}

	// Empty CAPTURE_CURSOR= still falls back to 0 on dbus backend.
	emptyCursorSeen := envToMap(t, selkiesEnv(noHealCfg, []string{"CAPTURE_CURSOR="}))
	if emptyCursorSeen["CAPTURE_CURSOR"] != "0" {
		t.Errorf("empty CAPTURE_CURSOR = %q, want 0", emptyCursorSeen["CAPTURE_CURSOR"])
	}
	if _, ok := emptyCursorSeen["SELKIES_MAC_CMD_AS_CTRL"]; ok {
		t.Errorf("HealXHCITablet=false without override should not inject SELKIES_MAC_CMD_AS_CTRL")
	}

	rdpCfg := Config{Backend: BackendRDP, DisplayNum: ":99"}
	rdpSeen := envToMap(t, selkiesEnv(rdpCfg, nil))
	if _, ok := rdpSeen["SELKIES_ENABLE_CLIPBOARD"]; ok {
		t.Errorf("rdp backend must not disable clipboard")
	}
	if _, ok := rdpSeen["CAPTURE_CURSOR"]; ok {
		t.Errorf("rdp backend must not force CAPTURE_CURSOR")
	}
}

func TestSelkiesArgs(t *testing.T) {
	if got := strings.Join(selkiesArgs(Config{SelkiesPort: 9090, SelkiesBindHost: "0.0.0.0"}), " "); got != "--public --port 9090" {
		t.Errorf("public args = %q", got)
	}
	if got := strings.Join(selkiesArgs(Config{SelkiesPort: 9090, SelkiesBindHost: "127.0.0.1"}), " "); got != "--port 9090" {
		t.Errorf("loopback args = %q, want --port 9090", got)
	}
	if got := strings.Join(selkiesArgs(Config{SelkiesPort: 8080, SelkiesBindHost: "localhost"}), " "); got != "--port 8080" {
		t.Errorf("localhost args = %q, want --port 8080", got)
	}
}

func TestSelkiesLineLevel(t *testing.T) {
	for line, want := range map[string]slog.Level{
		"2026-10-05 09:53:12,123 INFO selkies: client connected": slog.LevelInfo,
		"WARNING:selkies:webrtc ping timeout":                    slog.LevelWarn,
		"ERROR:selkies:data channel failed":                      slog.LevelError,
		"CRITICAL:selkies:display gone":                          slog.LevelError,
		"Traceback (most recent call last):":                     slog.LevelError,
		"  File \"x.py\", line 1, in <module>":                   slog.LevelInfo,
		"DEBUG:selkies:frame stats":                              slog.LevelDebug,
	} {
		if got := selkiesLineLevel(line); got != want {
			t.Errorf("selkiesLineLevel(%q) = %v, want %v", line, got, want)
		}
	}
}

func TestStreamSelkiesStderr(t *testing.T) {
	var buf bytes.Buffer
	log := slog.New(slog.NewTextHandler(&buf, &slog.HandlerOptions{Level: slog.LevelDebug}))
	in := "INFO one\n\nWARNING two\r\nERROR three\n[X11] Reading the screen in place from the X server's shared framebuffer (1920x1080)\n" + strings.Repeat("x", 200<<10) + "\n"
	streamSelkiesStderr(strings.NewReader(in), log)
	out := buf.String()
	for _, want := range []string{
		"level=INFO", "level=WARN", "level=ERROR",
		"INFO one", "WARNING two", "ERROR three",
		"Reading the screen in place from the X server's shared framebuffer (1920x1080)",
	} {
		if !strings.Contains(out, want) {
			t.Errorf("log missing %q in:\n%s", want, out)
		}
	}
	if strings.Contains(out, "ended early") {
		t.Errorf("200KB line must fit the scanner cap:\n%s", out)
	}
}

func TestEmptyCursorXbmIsReadableByXlib(t *testing.T) {
	lines := strings.Split(strings.TrimSuffix(emptyCursorXbm, "\n"), "\n")
	defs := map[string]int{}
	decl := -1
	for i, l := range lines {
		var name string
		var v int
		if n, _ := fmt.Sscanf(l, "#define %s %d", &name, &v); n == 2 {
			defs[name] = v
			continue
		}
		if strings.HasPrefix(l, "static unsigned char ") {
			decl = i
			if rest := strings.TrimSpace(l[strings.Index(l, "{")+1:]); rest != "" {
				t.Fatalf("values on declaration line %q: XReadBitmapFile ignores them", l)
			}
		}
	}
	if decl < 0 || decl == len(lines)-1 {
		t.Fatalf("no value line after declaration: %q", emptyCursorXbm)
	}
	w, h := defs["e_width"], defs["e_height"]
	x, xok := defs["e_x_hot"]
	y, yok := defs["e_y_hot"]
	if !xok || !yok || x < 0 || y < 0 || x >= w || y >= h {
		t.Fatalf("hotspot (%d,%d) missing or outside %dx%d", x, y, w, h)
	}
	if !strings.Contains(lines[len(lines)-1], "0x00") {
		t.Fatalf("bitmap bit must stay 0x00: %q", lines[len(lines)-1])
	}
}

func TestBlankRootCursorInvokesXsetroot(t *testing.T) {
	tmp := t.TempDir()
	argsLog := filepath.Join(tmp, "xsetroot.args")
	writeExecScript(t, tmp, "xsetroot", "#!/bin/sh\necho \"$@\" >> \""+argsLog+"\"\n")
	t.Setenv("PATH", tmp+":"+os.Getenv("PATH"))

	blankRootCursor(context.Background(), ":99", slog.New(slog.NewTextHandler(io.Discard, nil)))
	raw, err := os.ReadFile(argsLog)
	if err != nil {
		t.Fatalf("read xsetroot log: %v", err)
	}
	got := strings.TrimSpace(string(raw))
	if !strings.HasPrefix(got, "-cursor ") || !strings.Contains(got, "sq-empty-cursor.xbm") {
		t.Fatalf("xsetroot args = %q, want -cursor ...sq-empty-cursor.xbm", got)
	}
}

func TestPulseArgsForUID(t *testing.T) {
	rootArgs := strings.Join(pulseArgsForUID(0), " ")
	if !strings.Contains(rootArgs, "--system") || !strings.Contains(rootArgs, "sink_name="+pulseSinkName) {
		t.Errorf("root pulse args = %q", rootArgs)
	}
	userArgs := strings.Join(pulseArgsForUID(1000), " ")
	if strings.Contains(userArgs, "--system") || !strings.Contains(userArgs, "auth-anonymous=1") {
		t.Errorf("non-root pulse args = %q", userArgs)
	}
}

func writeExecScript(t *testing.T, dir, name, body string) string {
	t.Helper()
	p := filepath.Join(dir, name)
	if err := os.WriteFile(p, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
	return p
}
