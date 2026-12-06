package bridge

import (
	"fmt"
	"log/slog"
	"os"
	"strconv"
	"strings"
)

const (
	BackendDBus = "dbus"
	BackendRDP  = "rdp"
)

// Config holds the runtime configuration for selkies-qemu.
// Values are loaded from environment variables via LoadConfig and may be
// selectively overridden by CLI flags before calling Validate.
type Config struct {
	Backend string // "dbus" or "rdp"

	// QEMU D-Bus backend settings.
	QMPSocket      string // QMP_SOCKET (required when Backend == "dbus")
	AudioSocket    string // AUDIO_SOCKET (optional raw 48 kHz s16le stereo PCM socket)
	HealXHCITablet bool   // QEMU_HEAL_XHCI_TABLET (hot-add usb-tablet on xhci.0)
	DBusSharedMap  bool   // QEMU_DBUS_SHARED_MAP (opt into org.qemu.Display1.Listener.Unix.Map; default true)
	DBusKeyringDir string // G_DBUS_COOKIE_SHA1_KEYRING_DIR (optional override)
	PumpFile       string // QMP screendump target (default "/dev/null")

	// FreeRDP backend settings.
	RDPHost         string // RDP_HOST (default "127.0.0.1")
	RDPPort         int    // RDP_PORT (default 3389)
	RDPUser         string // RDP_USER
	RDPPassword     string // RDP_PASSWORD (or loaded from RDP_PASSWORD_FILE)
	RDPPasswordFile string // RDP_PASSWORD_FILE (read during LoadConfig/Resolve)
	RDPGFXMode      string // RDP_GFX_MODE ("rfx", "avc444", "avc420", or "progressive"; default "rfx")

	// Virtual display settings.
	DisplayNum    string // DISPLAY_NUM (default ":99")
	DisplayWidth  int    // DISPLAY_WIDTH (default 1920)
	DisplayHeight int    // DISPLAY_HEIGHT (default 1080)
	FPS           int    // FPS (default 60)

	// Selkies 2.0 server settings.
	SelkiesPort         int    // SELKIES_PORT (default 8080)
	SelkiesBindHost     string // SELKIES_BIND_HOST (default "0.0.0.0")
	SelkiesAuthUser     string // SELKIES_AUTH_USER
	SelkiesAuthPassword string // SELKIES_AUTH_PASSWORD
	SelkiesEncoder      string // SELKIES_ENCODER (default "x264enc")
	SelkiesBitrate      string // SELKIES_BITRATE (optional)

	// Logging.
	LogLevel string // LOG_LEVEL ("debug", "info", "warn", "error"; default "info")
}

// Size returns the display geometry formatted as "<width>x<height>".
func (c Config) Size() string {
	return strconv.Itoa(c.DisplayWidth) + "x" + strconv.Itoa(c.DisplayHeight)
}

// AuthEnabled reports whether Basic authentication is configured for Selkies.
func (c Config) AuthEnabled() bool {
	return c.SelkiesAuthUser != "" && c.SelkiesAuthPassword != ""
}

// SlogLevel parses LogLevel into an slog.Level.
func (c Config) SlogLevel() slog.Level {
	switch strings.ToLower(strings.TrimSpace(c.LogLevel)) {
	case "debug":
		return slog.LevelDebug
	case "warn", "warning":
		return slog.LevelWarn
	case "error":
		return slog.LevelError
	default:
		return slog.LevelInfo
	}
}

// LoadConfig parses configuration from getenv (typically os.Getenv) and
// validates every field. Secret files (RDP_PASSWORD_FILE) are read using
// os.ReadFile.
func LoadConfig(getenv func(string) string) (Config, error) {
	return loadConfigWithReadFile(getenv, os.ReadFile)
}

func loadConfigWithReadFile(getenv func(string) string, readFile func(string) ([]byte, error)) (Config, error) {
	c := Config{
		Backend:             strings.ToLower(strings.TrimSpace(envOr(getenv, "BACKEND", BackendDBus))),
		QMPSocket:           strings.TrimSpace(getenv("QMP_SOCKET")),
		AudioSocket:         strings.TrimSpace(getenv("AUDIO_SOCKET")),
		DBusKeyringDir:      strings.TrimSpace(getenv("G_DBUS_COOKIE_SHA1_KEYRING_DIR")),
		PumpFile:            "/dev/null",
		RDPHost:             strings.TrimSpace(envOr(getenv, "RDP_HOST", "127.0.0.1")),
		RDPUser:             getenv("RDP_USER"),
		RDPPassword:         getenv("RDP_PASSWORD"),
		RDPPasswordFile:     strings.TrimSpace(getenv("RDP_PASSWORD_FILE")),
		RDPGFXMode:          strings.ToLower(strings.TrimSpace(envOr(getenv, "RDP_GFX_MODE", "rfx"))),
		DisplayNum:          strings.TrimSpace(envOr(getenv, "DISPLAY_NUM", ":99")),
		SelkiesBindHost:     strings.TrimSpace(envOr(getenv, "SELKIES_BIND_HOST", "0.0.0.0")),
		SelkiesAuthUser:     getenv("SELKIES_AUTH_USER"),
		SelkiesAuthPassword: getenv("SELKIES_AUTH_PASSWORD"),
		SelkiesEncoder:      strings.TrimSpace(envOr(getenv, "SELKIES_ENCODER", "x264enc")),
		SelkiesBitrate:      strings.TrimSpace(getenv("SELKIES_BITRATE")),
		LogLevel:            strings.ToLower(strings.TrimSpace(envOr(getenv, "LOG_LEVEL", "info"))),
	}

	var err error
	if c.HealXHCITablet, err = parseBoolEnv("QEMU_HEAL_XHCI_TABLET", getenv("QEMU_HEAL_XHCI_TABLET"), false); err != nil {
		return Config{}, err
	}
	if c.DBusSharedMap, err = parseBoolEnv("QEMU_DBUS_SHARED_MAP", getenv("QEMU_DBUS_SHARED_MAP"), true); err != nil {
		return Config{}, err
	}
	if c.RDPPort, err = parsePortEnv("RDP_PORT", envOr(getenv, "RDP_PORT", "3389")); err != nil {
		return Config{}, err
	}
	if c.DisplayWidth, err = parsePositiveIntEnv("DISPLAY_WIDTH", envOr(getenv, "DISPLAY_WIDTH", "1920"), 16384); err != nil {
		return Config{}, err
	}
	if c.DisplayHeight, err = parsePositiveIntEnv("DISPLAY_HEIGHT", envOr(getenv, "DISPLAY_HEIGHT", "1080"), 16384); err != nil {
		return Config{}, err
	}
	if c.FPS, err = parsePositiveIntEnv("FPS", envOr(getenv, "FPS", "60"), 240); err != nil {
		return Config{}, err
	}
	if c.SelkiesPort, err = parsePortEnv("SELKIES_PORT", envOr(getenv, "SELKIES_PORT", "8080")); err != nil {
		return Config{}, err
	}

	if err := c.ResolveSecrets(readFile); err != nil {
		return Config{}, err
	}
	if err := c.Validate(); err != nil {
		return Config{}, err
	}
	return c, nil
}

// ResolveSecrets loads secret files referenced by Config (currently
// RDP_PASSWORD_FILE). If RDP_PASSWORD_FILE is set it overrides RDP_PASSWORD.
func (c *Config) ResolveSecrets(readFile func(string) ([]byte, error)) error {
	if c.RDPPasswordFile == "" {
		return nil
	}
	if readFile == nil {
		readFile = os.ReadFile
	}
	raw, err := readFile(c.RDPPasswordFile)
	if err != nil {
		return fmt.Errorf("read RDP_PASSWORD_FILE %q: %w", c.RDPPasswordFile, err)
	}
	c.RDPPassword = strings.TrimRight(string(raw), "\r\n")
	return nil
}

// Validate checks cross-field invariants and normalizes defaults.
func (c *Config) Validate() error {
	c.Backend = strings.ToLower(strings.TrimSpace(c.Backend))
	switch c.Backend {
	case BackendDBus:
		if c.QMPSocket == "" {
			return fmt.Errorf("QMP_SOCKET is required when BACKEND=%s", BackendDBus)
		}
	case BackendRDP:
		if c.RDPHost == "" {
			return fmt.Errorf("RDP_HOST is required when BACKEND=%s", BackendRDP)
		}
		if c.RDPPort < 1 || c.RDPPort > 65535 {
			return fmt.Errorf("RDP_PORT %d must be between 1 and 65535", c.RDPPort)
		}
		switch c.RDPGFXMode {
		case "", "rfx":
			c.RDPGFXMode = "rfx"
		case "avc444", "avc420", "progressive":
		default:
			return fmt.Errorf("RDP_GFX_MODE %q must be rfx, avc444, avc420, or progressive", c.RDPGFXMode)
		}
	default:
		return fmt.Errorf("BACKEND %q must be %q or %q", c.Backend, BackendDBus, BackendRDP)
	}

	if err := validateDisplayNum(c.DisplayNum); err != nil {
		return err
	}
	if c.DisplayWidth < 1 || c.DisplayWidth > 16384 {
		return fmt.Errorf("DISPLAY_WIDTH %d must be between 1 and 16384", c.DisplayWidth)
	}
	if c.DisplayHeight < 1 || c.DisplayHeight > 16384 {
		return fmt.Errorf("DISPLAY_HEIGHT %d must be between 1 and 16384", c.DisplayHeight)
	}
	if c.FPS < 1 || c.FPS > 240 {
		return fmt.Errorf("FPS %d must be between 1 and 240", c.FPS)
	}
	if c.SelkiesPort < 1 || c.SelkiesPort > 65535 {
		return fmt.Errorf("SELKIES_PORT %d must be between 1 and 65535", c.SelkiesPort)
	}
	if c.SelkiesBindHost == "" {
		c.SelkiesBindHost = "0.0.0.0"
	}
	if (c.SelkiesAuthUser == "") != (c.SelkiesAuthPassword == "") {
		return fmt.Errorf("SELKIES_AUTH_USER and SELKIES_AUTH_PASSWORD must both be set or both be empty")
	}
	if c.SelkiesEncoder == "" {
		c.SelkiesEncoder = "x264enc"
	}
	if c.PumpFile == "" {
		c.PumpFile = "/dev/null"
	}
	switch strings.ToLower(strings.TrimSpace(c.LogLevel)) {
	case "", "debug", "info", "warn", "warning", "error":
		if c.LogLevel == "" {
			c.LogLevel = "info"
		}
	default:
		return fmt.Errorf("LOG_LEVEL %q must be debug, info, warn, or error", c.LogLevel)
	}
	return nil
}

func envOr(getenv func(string) string, key, fallback string) string {
	if v := getenv(key); v != "" {
		return v
	}
	return fallback
}

func parseBoolEnv(name, raw string, fallback bool) (bool, error) {
	raw = strings.ToLower(strings.TrimSpace(raw))
	if raw == "" {
		return fallback, nil
	}
	switch raw {
	case "1", "true", "yes":
		return true, nil
	case "0", "false", "no":
		return false, nil
	default:
		return false, fmt.Errorf("%s %q must be 0|1|true|false", name, raw)
	}
}

func parsePortEnv(name, raw string) (int, error) {
	v, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil || v < 1 || v > 65535 {
		return 0, fmt.Errorf("%s %q is not a valid TCP port (1-65535)", name, raw)
	}
	return v, nil
}

func parsePositiveIntEnv(name, raw string, maxVal int) (int, error) {
	v, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil || v < 1 || v > maxVal {
		return 0, fmt.Errorf("%s %q must be an integer between 1 and %d", name, raw, maxVal)
	}
	return v, nil
}

func validateDisplayNum(display string) error {
	if !strings.HasPrefix(display, ":") {
		return fmt.Errorf("DISPLAY_NUM %q must start with ':' (e.g. :99)", display)
	}
	num := strings.SplitN(strings.TrimPrefix(display, ":"), ".", 2)[0]
	n, err := strconv.Atoi(num)
	if err != nil || n < 0 {
		return fmt.Errorf("DISPLAY_NUM %q has invalid display number", display)
	}
	return nil
}
