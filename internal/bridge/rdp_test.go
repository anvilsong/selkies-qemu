package bridge

import (
	"context"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestRDPCredentialsUseStdinNotArgv(t *testing.T) {
	cfg := Config{
		Backend:       BackendRDP,
		RDPHost:       "10.0.0.10",
		RDPPort:       3389,
		RDPUser:       "AdminUser",
		RDPPassword:   "Aa1!TestPassword123",
		DisplayWidth:  1920,
		DisplayHeight: 1080,
		RDPGFXMode:    "rfx",
	}
	args := rdpFullArgs(cfg)
	joined := strings.Join(args, " ")
	if strings.Contains(joined, cfg.RDPPassword) || strings.Contains(joined, "/p:") {
		t.Fatalf("password or /p: leaked into argv: %q", joined)
	}
	hasStdin := false
	for _, a := range args {
		if a == "/from-stdin" {
			hasStdin = true
		}
	}
	if !hasStdin {
		t.Fatalf("FreeRDP args missing /from-stdin: %q", joined)
	}
}

func TestRDPArgsAvoidFreeRDP3Traps(t *testing.T) {
	cfg := Config{
		Backend:       BackendRDP,
		RDPHost:       "127.0.0.1",
		RDPPort:       3389,
		RDPUser:       "user",
		DisplayWidth:  1280,
		DisplayHeight: 720,
		RDPGFXMode:    "rfx",
	}
	args := rdpFullArgs(cfg)
	joined := strings.Join(args, " ")

	for _, want := range []string{
		"/v:127.0.0.1:3389",
		"/u:user",
		"/from-stdin",
		"/size:1280x720",
		"+dynamic-resolution",
		"/cert:tofu",
		"/network:lan",
		"/bpp:32",
		"-decorations",
		"/clipboard:direction-to:all,files-to:off",
		"+rfx",
		"/rfx-mode:image",
		"/sound:sys:pulse,dev:" + pulseSinkName + ",format:1,quality:high,latency:30",
	} {
		if !strings.Contains(joined, want) {
			t.Errorf("rdp args missing %q in %q", want, joined)
		}
	}

	// FreeRDP 3.x traps that must never appear in argv.
	for _, forbidden := range []string{
		"-microphone", "-usb", "-printer", "-drives", "-home-drive",
		"+async-update", "+async-channels", "/p:",
	} {
		if strings.Contains(joined, forbidden) {
			t.Errorf("rdp args contain forbidden FreeRDP 3.x flag %q: %q", forbidden, joined)
		}
	}
}

func TestRDPGFXArgsModes(t *testing.T) {
	if got := strings.Join(rdpGFXArgs("rfx"), " "); got != "+rfx /rfx-mode:image" {
		t.Errorf("rfx = %q", got)
	}
	if got := strings.Join(rdpGFXArgs(""), " "); got != "+rfx /rfx-mode:image" {
		t.Errorf("default = %q", got)
	}
	if got := strings.Join(rdpGFXArgs("avc444"), " "); got != "/gfx:AVC444" {
		t.Errorf("avc444 = %q", got)
	}
	if got := strings.Join(rdpGFXArgs("avc420"), " "); got != "/gfx:AVC420" {
		t.Errorf("avc420 = %q", got)
	}
	if got := strings.Join(rdpGFXArgs("progressive"), " "); got != "/gfx:progressive" {
		t.Errorf("progressive = %q", got)
	}
}

func TestSuperviseRDPPipesPasswordOnStdin(t *testing.T) {
	tmp := t.TempDir()
	stdinLog := filepath.Join(tmp, "stdin.txt")
	argvLog := filepath.Join(tmp, "argv.txt")
	writeExecScript(t, tmp, "xfreerdp3", "#!/bin/sh\necho \"$@\" > \""+argvLog+"\"\ncat > \""+stdinLog+"\"\n")
	t.Setenv("PATH", tmp+":"+os.Getenv("PATH"))

	ctx, cancel := context.WithCancel(context.Background())
	cfg := Config{
		Backend:       BackendRDP,
		RDPHost:       "127.0.0.1",
		RDPPort:       3389,
		RDPUser:       "tester",
		RDPPassword:   "SuperSecret!99",
		DisplayNum:    ":99",
		DisplayWidth:  1280,
		DisplayHeight: 720,
		RDPGFXMode:    "rfx",
	}

	done := make(chan struct{})
	go func() {
		superviseRDP(ctx, cfg, slog.New(slog.NewTextHandler(io.Discard, nil)))
		close(done)
	}()

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if b, err := os.ReadFile(stdinLog); err == nil && len(b) > 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	cancel()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("superviseRDP did not exit on cancel")
	}

	gotStdin, err := os.ReadFile(stdinLog)
	if err != nil {
		t.Fatalf("read stdin log: %v", err)
	}
	if strings.TrimSpace(string(gotStdin)) != cfg.RDPPassword {
		t.Fatalf("stdin password = %q, want %q", strings.TrimSpace(string(gotStdin)), cfg.RDPPassword)
	}
	gotArgv, err := os.ReadFile(argvLog)
	if err != nil {
		t.Fatalf("read argv log: %v", err)
	}
	if strings.Contains(string(gotArgv), cfg.RDPPassword) || strings.Contains(string(gotArgv), "/p:") {
		t.Fatalf("password leaked into argv: %q", string(gotArgv))
	}
}
