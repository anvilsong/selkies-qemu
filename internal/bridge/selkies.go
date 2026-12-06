package bridge

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	defaultSelkiesBin = "/usr/local/bin/selkies"
	pulseSock         = "/tmp/pulse-native"
	pulseSinkName     = "sq_audio"
)

// Run validates cfg and executes the configured backend ("dbus" or "rdp")
// until ctx is cancelled.
func Run(ctx context.Context, cfg Config, log *slog.Logger) error {
	if err := cfg.Validate(); err != nil {
		return err
	}
	if log == nil {
		log = slog.Default()
	}
	switch cfg.Backend {
	case BackendDBus:
		runDBusBackend(ctx, cfg, log)
	case BackendRDP:
		runRDPBackend(ctx, cfg, log)
	default:
		return fmt.Errorf("unsupported backend %q", cfg.Backend)
	}
	return nil
}

func resolveSelkiesBin() string {
	if _, err := os.Stat(defaultSelkiesBin); err == nil {
		return defaultSelkiesBin
	}
	if p, err := exec.LookPath("selkies"); err == nil {
		return p
	}
	return defaultSelkiesBin
}

// selkiesEnv constructs the environment for the supervised selkies 2.0 child.
// Base entries for any key owned here (and auth-bypass keys when auth is off)
// are stripped so inherited environment variables cannot weaken lockdown.
//
// Note: selkies 2.0 parses the "|locked" suffix on boolean settings only;
// string and list settings remain plain values.
func selkiesEnv(cfg Config, base []string) []string {
	w := cfg.DisplayWidth
	if w <= 0 {
		w = 1920
	}
	h := cfg.DisplayHeight
	if h <= 0 {
		h = 1080
	}
	fps := cfg.FPS
	if fps <= 0 {
		fps = 60
	}
	encoder := cfg.SelkiesEncoder
	if encoder == "" {
		encoder = "x264enc"
	}
	bindHost := cfg.SelkiesBindHost
	if bindHost == "" {
		bindHost = "0.0.0.0"
	}

	set := []string{
		"DISPLAY=" + cfg.DisplayNum,
		"PULSE_SERVER=unix:" + pulseSock,
		"SELKIES_FILE_TRANSFERS=none",
		"SELKIES_MODE=websockets",
		"SELKIES_ENABLE_DUAL_MODE=false|locked",
		"SELKIES_GAMEPAD_ENABLED=false|locked",
		"SELKIES_MICROPHONE_ENABLED=false|locked",
		"SELKIES_WEBCAM_ENABLED=false|locked",
		"SELKIES_PRINTING_ENABLED=false|locked",
		"SELKIES_COMMAND_ENABLED=false|locked",
		"SELKIES_AUDIO_DEVICE_NAME=" + pulseSinkName + ".monitor",
		"SELKIES_ENCODER=" + encoder,
		"SELKIES_FRAMERATE=" + strconv.Itoa(fps),
		"SELKIES_BIND_HOST=" + bindHost,
	}
	if cfg.SelkiesBitrate != "" {
		set = append(set, "SELKIES_VIDEO_BITRATE="+cfg.SelkiesBitrate)
	}
	if cfg.Backend == BackendRDP {
		// Pair browser dynamic resize with xfreerdp3 +dynamic-resolution.
		// Omit SELKIES_MANUAL_{WIDTH,HEIGHT} because selkies 2.3.0 treats any
		// non-zero manual width/height as an override that locks resize off.
		set = append(set,
			"SELKIES_ENABLE_RESIZE=true",
			"SELKIES_MANUAL_RESOLUTION=false",
		)
	} else {
		set = append(set,
			"SELKIES_ENABLE_RESIZE=false|locked",
			"SELKIES_MANUAL_RESOLUTION=true|locked",
			"SELKIES_MANUAL_WIDTH="+strconv.Itoa(w),
			"SELKIES_MANUAL_HEIGHT="+strconv.Itoa(h),
		)
	}
	if cfg.Backend == BackendDBus {
		set = append(set,
			"SELKIES_ENABLE_CLIPBOARD=false",
			"SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD=false|locked",
		)
		if !hasNonEmptyEnv(base, "CAPTURE_CURSOR") {
			// Guests compositing their own cursor (e.g. macOS) should not have
			// pixelflux overlay the Xvfb cursor on top of the guest framebuffer.
			set = append(set, "CAPTURE_CURSOR=0")
		}
		if cfg.HealXHCITablet {
			// Preserve Command as Super for macOS guests instead of mapping it to Ctrl.
			set = append(set, "SELKIES_MAC_CMD_AS_CTRL=false|locked")
		}
	}

	strip := map[string]bool{
		"SELKIES_BASIC_AUTH_USER":              true,
		"SELKIES_BASIC_AUTH_PASSWORD":          true,
		"SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD": true,
		"SELKIES_MASTER_TOKEN":                 true,
	}
	if cfg.Backend == BackendRDP {
		strip["SELKIES_MANUAL_WIDTH"] = true
		strip["SELKIES_MANUAL_HEIGHT"] = true
	}
	if cfg.AuthEnabled() {
		set = append(set, selkiesAuthEnv(cfg.SelkiesAuthUser, cfg.SelkiesAuthPassword)...)
	} else {
		set = append(set, "SELKIES_ENABLE_BASIC_AUTH=false|locked")
	}

	for _, kv := range set {
		k, _, _ := strings.Cut(kv, "=")
		strip[k] = true
	}
	env := make([]string, 0, len(base)+len(set))
	for _, kv := range base {
		if k, _, _ := strings.Cut(kv, "="); !strip[k] {
			env = append(env, kv)
		}
	}
	return append(env, set...)
}

func hasNonEmptyEnv(env []string, key string) bool {
	for _, kv := range env {
		if k, v, ok := strings.Cut(kv, "="); ok && k == key && strings.TrimSpace(v) != "" {
			return true
		}
	}
	return false
}

// selkiesAuthEnv arms Selkies Basic auth and explicitly pins both
// SELKIES_MASTER_TOKEN and SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD empty so an
// inherited token cannot bypass WebSocket authentication.
func selkiesAuthEnv(user, password string) []string {
	return []string{
		"SELKIES_ENABLE_BASIC_AUTH=true|locked",
		"SELKIES_BASIC_AUTH_USER=" + user,
		"SELKIES_BASIC_AUTH_PASSWORD=" + password,
		"SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD=",
		"SELKIES_MASTER_TOKEN=",
	}
}

func isLoopbackHost(host string) bool {
	switch strings.ToLower(strings.TrimSpace(host)) {
	case "127.0.0.1", "localhost", "::1":
		return true
	default:
		return false
	}
}

// selkiesArgs builds the selkies CLI arguments. When SELKIES_BIND_HOST is
// loopback, --public is omitted so selkies binds locally; otherwise --public
// exposes the configured port across the container network.
func selkiesArgs(cfg Config) []string {
	port := strconv.Itoa(cfg.SelkiesPort)
	if isLoopbackHost(cfg.SelkiesBindHost) {
		return []string{"--port", port}
	}
	return []string{"--public", "--port", port}
}

// superviseSelkies runs selkies onto the existing Xvfb display until ctx ends,
// streaming stderr at mapped slog levels with a 2 s respawn backoff.
// Environment variables are never logged.
func superviseSelkies(ctx context.Context, cfg Config, log *slog.Logger, afterStart func()) {
	sock := displayUnixSocket(cfg.DisplayNum)
	selkiesLog := log.With("src", "selkies")
	bin := resolveSelkiesBin()

	for ctx.Err() == nil {
		for {
			if _, err := os.Stat(sock); err == nil {
				break
			}
			if !sleepCtx(ctx, 200*time.Millisecond) {
				return
			}
		}
		cmd := exec.CommandContext(ctx, bin, selkiesArgs(cfg)...)
		cmd.Env = selkiesEnv(cfg, os.Environ())
		// Merge stdout and stderr into one log stream: selkies 2.3.0 / pixelflux
		// prints SELKIES-FRAMEBUFFER / XShm diagnostics to stdout while structured
		// server logs go to stderr.
		pr, pw, err := os.Pipe()
		if err != nil {
			log.Warn("selkies output pipe — respawning in 2s", "err", err)
			if !sleepCtx(ctx, 2*time.Second) {
				return
			}
			continue
		}
		cmd.Stdout = pw
		cmd.Stderr = pw
		log.Info("selkies spawn", "port", cfg.SelkiesPort, "bind", cfg.SelkiesBindHost, "display", cfg.DisplayNum)
		if err := cmd.Start(); err != nil {
			pw.Close()
			pr.Close()
			log.Warn("selkies start failed — respawning in 2s", "err", err)
			if !sleepCtx(ctx, 2*time.Second) {
				return
			}
			continue
		}
		pw.Close()
		if afterStart != nil {
			afterStart()
		}
		done := make(chan struct{})
		go func() {
			defer pr.Close()
			streamSelkiesStderr(pr, selkiesLog)
			close(done)
		}()
		err = cmd.Wait()
		<-done
		if ctx.Err() != nil {
			return
		}
		log.Warn("selkies exited — respawning in 2s", "err", err)
		if !sleepCtx(ctx, 2*time.Second) {
			return
		}
	}
}

// streamSelkiesStderr logs each selkies stderr line at its mapped slog level.
// The scanner cap is 1 MiB so large SDP payloads do not truncate the stream.
func streamSelkiesStderr(r io.Reader, log *slog.Logger) {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 64<<10), 1<<20)
	for sc.Scan() {
		line := strings.TrimRight(sc.Text(), "\r")
		if line == "" {
			continue
		}
		log.Log(context.Background(), selkiesLineLevel(line), line)
	}
	if err := sc.Err(); err != nil {
		log.Warn("selkies stderr stream ended early", "err", err)
	}
}

func selkiesLineLevel(line string) slog.Level {
	switch {
	case strings.Contains(line, "CRITICAL"), strings.Contains(line, "ERROR"),
		strings.Contains(line, "Traceback (most recent call last)"):
		return slog.LevelError
	case strings.Contains(line, "WARNING"):
		return slog.LevelWarn
	case strings.Contains(line, "DEBUG"):
		return slog.LevelDebug
	default:
		return slog.LevelInfo
	}
}

func displayUnixSocket(display string) string {
	num := strings.TrimPrefix(display, ":")
	num = strings.SplitN(num, ".", 2)[0]
	return "/tmp/.X11-unix/X" + num
}

// --- Shared Xvfb + root cursor helpers ---

// emptyCursorXbm is an Xlib-valid 1x1 transparent cursor bitmap.
// XReadBitmapFile reads values starting on the line after `{`, and xsetroot
// requires explicit hotspot coordinates within [0, width) x [0, height).
const emptyCursorXbm = "#define e_width 1\n" +
	"#define e_height 1\n" +
	"#define e_x_hot 0\n" +
	"#define e_y_hot 0\n" +
	"static unsigned char e_bits[] = {\n" +
	"   0x00 };\n"

// blankRootCursor installs a 1x1 transparent X11 cursor bitmap on the root
// window so the static X server cursor does not appear beside a guest-rendered
// pointer.
func blankRootCursor(ctx context.Context, display string, log *slog.Logger) {
	xbm := filepath.Join(os.TempDir(), "sq-empty-cursor.xbm")
	if err := os.WriteFile(xbm, []byte(emptyCursorXbm), 0o644); err != nil {
		log.Warn("cursor blank: xbm write failed", "err", err)
		return
	}
	runCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	cmd := exec.CommandContext(runCtx, "xsetroot", "-cursor", xbm, xbm)
	cmd.Env = append(os.Environ(), "DISPLAY="+display)
	if out, err := cmd.CombinedOutput(); err != nil {
		log.Warn("cursor blank: xsetroot failed", "err", err, "out", strings.TrimSpace(string(out)))
	}
}

// startXvfb launches Xvfb and blocks until its Unix socket appears (or fails).
// The returned channel closes when the Xvfb process exits.
func startXvfb(ctx context.Context, cfg Config, log *slog.Logger) (<-chan struct{}, error) {
	stderr := newRing(4 << 10)
	cmd := exec.CommandContext(ctx, "Xvfb", cfg.DisplayNum, "-screen", "0", cfg.Size()+"x24")
	cmd.Stderr = stderr
	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("start Xvfb: %w", err)
	}
	dead := make(chan struct{})
	go func() {
		err := cmd.Wait()
		close(dead)
		if ctx.Err() == nil {
			log.Warn("Xvfb exited", "err", err, "stderr", strings.TrimSpace(stderr.String()))
		}
	}()

	sock := displayUnixSocket(cfg.DisplayNum)
	deadline := time.Now().Add(5 * time.Second)
	for {
		if _, err := os.Stat(sock); err == nil {
			log.Info("Xvfb up", "display", cfg.DisplayNum, "size", cfg.Size())
			return dead, nil
		}
		select {
		case <-dead:
			return dead, fmt.Errorf("Xvfb died during startup: %s", strings.TrimSpace(stderr.String()))
		default:
		}
		if time.Now().After(deadline) {
			return dead, fmt.Errorf("Xvfb socket %s never appeared", sock)
		}
		if !sleepCtx(ctx, 100*time.Millisecond) {
			return dead, ctx.Err()
		}
	}
}

// superviseXvfb keeps Xvfb running for the lifetime of ctx, optionally
// blanking the root cursor after each startup and notifying onReady once ready.
func superviseXvfb(ctx context.Context, cfg Config, log *slog.Logger, blankCursor bool, onReady func()) {
	for ctx.Err() == nil {
		dead, err := startXvfb(ctx, cfg, log)
		if err != nil {
			log.Warn("Xvfb startup failed — retrying in 2s", "err", err)
			if !sleepCtx(ctx, 2*time.Second) {
				return
			}
			continue
		}
		if blankCursor {
			blankRootCursor(ctx, cfg.DisplayNum, log)
		}
		if onReady != nil {
			onReady()
		}
		select {
		case <-ctx.Done():
			return
		case <-dead:
			log.Warn("Xvfb died — restarting in 2s")
			if !sleepCtx(ctx, 2*time.Second) {
				return
			}
		}
	}
}

// --- Shared PulseAudio null-sink supervisor ---

type pulseSupervisor struct {
	log *slog.Logger
}

func newPulseSupervisor(log *slog.Logger) *pulseSupervisor {
	return &pulseSupervisor{log: log}
}

func pulseArgsForUID(euid int) []string {
	args := make([]string, 0, 10)
	if euid == 0 {
		args = append(args, "--system")
	}
	args = append(args,
		"--disallow-exit", "--disable-shm",
		"--exit-idle-time=-1", "--log-target=stderr",
		"-L", "module-null-sink sink_name="+pulseSinkName+" sink_properties=device.description="+pulseSinkName,
		"-L", "module-native-protocol-unix socket="+pulseSock+" auth-anonymous=1",
	)
	return args
}

func (p *pulseSupervisor) Run(ctx context.Context) {
	args := pulseArgsForUID(os.Geteuid())
	for ctx.Err() == nil {
		stderr := newRing(4 << 10)
		cmd := exec.CommandContext(ctx, "pulseaudio", args...)
		env := append(os.Environ(), "PULSE_SERVER=unix:"+pulseSock)
		if os.Geteuid() == 0 {
			env = append(env, "XDG_RUNTIME_DIR=/var/run/pulse")
		}
		cmd.Env = env
		cmd.Stderr = stderr
		err := cmd.Run()
		if ctx.Err() != nil {
			return
		}
		tail := strings.TrimSpace(stderr.String())
		if tail != "" {
			p.log.Warn("pulseaudio exited — respawning in 2s", "err", err, "stderr", tail)
		} else {
			p.log.Warn("pulseaudio exited — respawning in 2s", "err", err)
		}
		if !sleepCtx(ctx, 2*time.Second) {
			return
		}
	}
}

// WaitReady blocks until the anonymous PulseAudio Unix socket answers `pactl info`.
func (p *pulseSupervisor) WaitReady(ctx context.Context) error {
	deadline := time.Now().Add(10 * time.Second)
	for {
		cmd := exec.CommandContext(ctx, "pactl", "-s", "unix:"+pulseSock, "info")
		if err := cmd.Run(); err == nil {
			return nil
		}
		if time.Now().After(deadline) {
			return fmt.Errorf("pulseaudio did not become ready at %s", pulseSock)
		}
		if !sleepCtx(ctx, 200*time.Millisecond) {
			return ctx.Err()
		}
	}
}

// --- Process supervision helpers ---

type ring struct {
	mu  sync.Mutex
	buf []byte
	max int
}

func newRing(max int) *ring { return &ring{max: max} }

func (r *ring) Write(p []byte) (int, error) {
	r.mu.Lock()
	r.buf = append(r.buf, p...)
	if len(r.buf) > r.max {
		r.buf = append([]byte(nil), r.buf[len(r.buf)-r.max:]...)
	}
	r.mu.Unlock()
	return len(p), nil
}

func (r *ring) String() string {
	r.mu.Lock()
	defer r.mu.Unlock()
	return string(r.buf)
}

func sleepCtx(ctx context.Context, d time.Duration) bool {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-t.C:
		return true
	}
}
