package bridge

import (
	"context"
	"log/slog"
	"net"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"time"
)

// FreeRDP 3.x backend (BACKEND=rdp): renders a remote RDP desktop (for example
// a Windows or xrdp Linux VM) into Xvfb with PulseAudio audio forwarding and
// exposes it via Selkies 2.0.
//
// Security and FreeRDP 3.x invariants:
//   - Passwords are ALWAYS piped over stdin via `/from-stdin`, never passed via
//     `/p:` in argv, and the FreeRDP command line is never logged.
//   - Switches without `+/-` semantics in FreeRDP 3.x (such as `-microphone`,
//     `-usb`, `-printer`, `-drives`, `-home-drive`) ignore the leading `-` and
//     ENABLE the channel; omitting them keeps those channels disabled.
//   - `+async-update` and `+async-channels` are omitted to avoid FreeRDP 3.x
//     update-loop deadlocks.
//   - PulseAudio must answer `pactl info` before xfreerdp3 connects, otherwise
//     FreeRDP's pulse backend aborts on startup.

func runRDPBackend(ctx context.Context, cfg Config, log *slog.Logger) {
	pulse := newPulseSupervisor(log.With("src", "pulse"))
	go pulse.Run(ctx)

	var rdpOnce sync.Once
	go superviseXvfb(ctx, cfg, log.With("src", "xvfb"), true, func() {
		rdpOnce.Do(func() {
			go func() {
				if err := pulse.WaitReady(ctx); err != nil {
					if ctx.Err() != nil {
						return
					}
					log.Warn("pulseaudio not ready before xfreerdp3; sound channel may fail", "err", err)
				}
				superviseRDP(ctx, cfg, log.With("src", "rdp"))
			}()
		})
	})

	superviseSelkies(ctx, cfg, log, nil)
}

func resolveFreeRDPBin() string {
	if p, err := exec.LookPath("xfreerdp3"); err == nil {
		return p
	}
	if p, err := exec.LookPath("xfreerdp"); err == nil {
		return p
	}
	return "xfreerdp3"
}

// superviseRDP keeps xfreerdp3 connected to the configured RDP server for the
// lifetime of ctx, respawning with a 2 s backoff on exit.
func superviseRDP(ctx context.Context, cfg Config, log *slog.Logger) {
	bin := resolveFreeRDPBin()
	for ctx.Err() == nil {
		stderr := newRing(4 << 10)
		args := rdpFullArgs(cfg)
		cmd := exec.CommandContext(ctx, bin, args...)
		cmd.Stdin = strings.NewReader(cfg.RDPPassword + "\n")
		cmd.Env = append(os.Environ(),
			"DISPLAY="+cfg.DisplayNum,
			"PULSE_SERVER=unix:"+pulseSock,
		)
		cmd.Stderr = stderr

		log.Info("xfreerdp spawn", "host", cfg.RDPHost, "port", cfg.RDPPort, "size", cfg.Size(), "gfx", cfg.RDPGFXMode)
		err := cmd.Run()
		if ctx.Err() != nil {
			return
		}
		tail := strings.TrimSpace(stderr.String())
		if tail != "" {
			log.Warn("xfreerdp exited — respawning in 2s", "err", err, "stderr", tail)
		} else {
			log.Warn("xfreerdp exited — respawning in 2s", "err", err)
		}
		if !sleepCtx(ctx, 2*time.Second) {
			return
		}
	}
}

func rdpFullArgs(cfg Config) []string {
	args := rdpBaseArgs(cfg)
	args = append(args, rdpGFXArgs(cfg.RDPGFXMode)...)
	args = append(args, rdpSoundArgs()...)
	return args
}

func rdpBaseArgs(cfg Config) []string {
	args := []string{
		"/v:" + net.JoinHostPort(cfg.RDPHost, strconv.Itoa(cfg.RDPPort)),
	}
	if cfg.RDPUser != "" {
		args = append(args, "/u:"+cfg.RDPUser)
	}
	args = append(args,
		"/from-stdin",
		"/d:.",
		"/size:"+cfg.Size(),
		"+dynamic-resolution",
		"/cert:tofu",
		"/network:lan",
		"/bpp:32",
		"-decorations",
		"/clipboard:direction-to:all,files-to:off",
	)
	return args
}

func rdpGFXArgs(gfxMode string) []string {
	switch strings.ToLower(strings.TrimSpace(gfxMode)) {
	case "avc444":
		return []string{"/gfx:AVC444"}
	case "avc420":
		return []string{"/gfx:AVC420"}
	case "progressive":
		return []string{"/gfx:progressive"}
	default:
		return []string{"+rfx", "/rfx-mode:image"}
	}
}

func rdpSoundArgs() []string {
	return []string{
		"/sound:sys:pulse,dev:" + pulseSinkName + ",format:1,quality:high,latency:30",
		"/log-filters:com.freerdp.channels.rdpsnd:DEBUG",
	}
}
