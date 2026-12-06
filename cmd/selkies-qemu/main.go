package main

import (
	"context"
	"flag"
	"fmt"
	"io"
	"log/slog"
	"net"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/selkies-qemu/selkies-qemu/internal/bridge"
)

var version = "dev"

func main() {
	os.Exit(run(os.Args[1:], os.Getenv, os.Stdout, os.Stderr))
}

func run(args []string, getenv func(string) string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("selkies-qemu", flag.ContinueOnError)
	fs.SetOutput(stderr)

	var (
		healthcheck     bool
		showVersion     bool
		backend         string
		qmpSocket       string
		audioSocket     string
		healXHCITablet  bool
		rdpHost         string
		rdpPort         int
		rdpUser         string
		rdpPasswordFile string
		rdpGFXMode      string
		displayNum      string
		displayWidth    int
		displayHeight   int
		fps             int
		selkiesPort     int
		selkiesBindHost string
		selkiesEncoder  string
		selkiesBitrate  string
		logLevel        string
	)

	fs.BoolVar(&healthcheck, "healthcheck", false, "dial the Selkies port and exit 0 when accepting connections")
	fs.BoolVar(&showVersion, "version", false, "print version and exit")
	fs.StringVar(&backend, "backend", "", "backend mode: dbus or rdp (env: BACKEND)")
	fs.StringVar(&qmpSocket, "qmp-socket", "", "path to QEMU QMP Unix socket (env: QMP_SOCKET)")
	fs.StringVar(&audioSocket, "audio-socket", "", "optional path to QEMU PCM audio Unix socket (env: AUDIO_SOCKET)")
	fs.BoolVar(&healXHCITablet, "heal-xhci-tablet", false, "hot-add usb-tablet on xhci.0 via QMP (env: QEMU_HEAL_XHCI_TABLET)")
	fs.StringVar(&rdpHost, "rdp-host", "", "RDP server host (env: RDP_HOST)")
	fs.IntVar(&rdpPort, "rdp-port", 0, "RDP server port (env: RDP_PORT)")
	fs.StringVar(&rdpUser, "rdp-user", "", "RDP username (env: RDP_USER)")
	fs.StringVar(&rdpPasswordFile, "rdp-password-file", "", "path to file containing RDP password (env: RDP_PASSWORD_FILE)")
	fs.StringVar(&rdpGFXMode, "rdp-gfx-mode", "", "RDP graphics mode: rfx, avc444, avc420, or progressive (env: RDP_GFX_MODE)")
	fs.StringVar(&displayNum, "display", "", "X11 display number (env: DISPLAY_NUM)")
	fs.IntVar(&displayWidth, "width", 0, "virtual display width (env: DISPLAY_WIDTH)")
	fs.IntVar(&displayHeight, "height", 0, "virtual display height (env: DISPLAY_HEIGHT)")
	fs.IntVar(&fps, "fps", 0, "target framerate (env: FPS)")
	fs.IntVar(&selkiesPort, "port", 0, "Selkies listen port (env: SELKIES_PORT)")
	fs.StringVar(&selkiesBindHost, "bind-host", "", "Selkies bind host (env: SELKIES_BIND_HOST)")
	fs.StringVar(&selkiesEncoder, "encoder", "", "Selkies video encoder (env: SELKIES_ENCODER)")
	fs.StringVar(&selkiesBitrate, "bitrate", "", "Selkies video bitrate in kbps (env: SELKIES_BITRATE)")
	fs.StringVar(&logLevel, "log-level", "", "log level: debug, info, warn, error (env: LOG_LEVEL)")

	if err := fs.Parse(args); err != nil {
		return 2
	}
	if showVersion {
		fmt.Fprintf(stdout, "selkies-qemu %s\n", version)
		return 0
	}

	setFlags := map[string]bool{}
	fs.Visit(func(f *flag.Flag) { setFlags[f.Name] = true })

	if healthcheck {
		return runHealthcheck(getenv, setFlags, selkiesBindHost, selkiesPort)
	}

	// Build effective getenv layering explicit CLI overrides on top of env vars.
	cfg, err := bridge.LoadConfig(func(key string) string {
		switch key {
		case "BACKEND":
			if setFlags["backend"] {
				return backend
			}
		case "QMP_SOCKET":
			if setFlags["qmp-socket"] {
				return qmpSocket
			}
		case "AUDIO_SOCKET":
			if setFlags["audio-socket"] {
				return audioSocket
			}
		case "QEMU_HEAL_XHCI_TABLET":
			if setFlags["heal-xhci-tablet"] {
				return strconv.FormatBool(healXHCITablet)
			}
		case "RDP_HOST":
			if setFlags["rdp-host"] {
				return rdpHost
			}
		case "RDP_PORT":
			if setFlags["rdp-port"] {
				return strconv.Itoa(rdpPort)
			}
		case "RDP_USER":
			if setFlags["rdp-user"] {
				return rdpUser
			}
		case "RDP_PASSWORD_FILE":
			if setFlags["rdp-password-file"] {
				return rdpPasswordFile
			}
		case "RDP_GFX_MODE":
			if setFlags["rdp-gfx-mode"] {
				return rdpGFXMode
			}
		case "DISPLAY_NUM":
			if setFlags["display"] {
				return displayNum
			}
		case "DISPLAY_WIDTH":
			if setFlags["width"] {
				return strconv.Itoa(displayWidth)
			}
		case "DISPLAY_HEIGHT":
			if setFlags["height"] {
				return strconv.Itoa(displayHeight)
			}
		case "FPS":
			if setFlags["fps"] {
				return strconv.Itoa(fps)
			}
		case "SELKIES_PORT":
			if setFlags["port"] {
				return strconv.Itoa(selkiesPort)
			}
		case "SELKIES_BIND_HOST":
			if setFlags["bind-host"] {
				return selkiesBindHost
			}
		case "SELKIES_ENCODER":
			if setFlags["encoder"] {
				return selkiesEncoder
			}
		case "SELKIES_BITRATE":
			if setFlags["bitrate"] {
				return selkiesBitrate
			}
		case "LOG_LEVEL":
			if setFlags["log-level"] {
				return logLevel
			}
		}
		return getenv(key)
	})
	if err != nil {
		fmt.Fprintf(stderr, "selkies-qemu: configuration error: %v\n", err)
		return 2
	}

	log := slog.New(slog.NewTextHandler(stdout, &slog.HandlerOptions{Level: cfg.SlogLevel()}))
	log.Info("selkies-qemu starting",
		"version", version,
		"backend", cfg.Backend,
		"display", cfg.DisplayNum,
		"size", cfg.Size(),
		"fps", cfg.FPS,
		"selkies_bind", cfg.SelkiesBindHost,
		"selkies_port", cfg.SelkiesPort,
		"basic_auth", cfg.AuthEnabled(),
		"encoder", cfg.SelkiesEncoder,
	)

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT)
	defer stop()

	if err := bridge.Run(ctx, cfg, log); err != nil {
		log.Error("selkies-qemu failed", "err", err)
		return 1
	}
	log.Info("selkies-qemu stopped")
	return 0
}

func runHealthcheck(getenv func(string) string, setFlags map[string]bool, bindFlag string, portFlag int) int {
	port := 8080
	if setFlags["port"] {
		port = portFlag
	} else if raw := strings.TrimSpace(getenv("SELKIES_PORT")); raw != "" {
		if p, err := strconv.Atoi(raw); err == nil && p > 0 && p <= 65535 {
			port = p
		}
	}
	host := "127.0.0.1"
	bind := strings.TrimSpace(getenv("SELKIES_BIND_HOST"))
	if setFlags["bind-host"] {
		bind = strings.TrimSpace(bindFlag)
	}
	if bind != "" && bind != "0.0.0.0" && bind != "::" {
		host = bind
	}
	conn, err := net.DialTimeout("tcp", net.JoinHostPort(host, strconv.Itoa(port)), 2*time.Second)
	if err != nil {
		return 1
	}
	conn.Close()
	return 0
}
