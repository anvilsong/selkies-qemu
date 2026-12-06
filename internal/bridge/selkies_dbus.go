package bridge

import (
	"bufio"
	"bytes"
	"context"
	"io"
	"log/slog"
	"net"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"time"
)

// QEMU D-Bus backend (BACKEND=dbus): works with any QEMU guest exposing
// `-display dbus,p2p=yes` and `-qmp unix:...` (macOS, Linux, Windows, BSD).
//
// Wires together:
//   - Xvfb with a 1x1 transparent root cursor (blanked on start and re-blanked
//     after Selkies startup so no static X cursor overlays the guest pointer)
//   - qemuDBusCapture painting guest Scanout/Update frames into Xvfb and
//     running the viewer-gated 60 Hz QMP screendump pump + KickPump boost
//   - xinputRelay capturing Selkies' XTEST events via a full-screen InputOnly
//     window and forwarding them to QEMU's D-Bus Keyboard/Mouse interfaces
//   - PulseAudio null-sink + optional drop-oldest pacat PCM feeder from
//     AUDIO_SOCKET (raw 48 kHz s16le stereo PCM)
//   - /proc/net/tcp{,6} ESTABLISHED connection counter gating the QMP pump
//   - Supervised Selkies 2.0 server

func runDBusBackend(ctx context.Context, cfg Config, log *slog.Logger) {
	pulse := newPulseSupervisor(log.With("src", "pulse"))
	go pulse.Run(ctx)
	if cfg.AudioSocket != "" {
		go runPulsePCMFeeder(ctx, cfg.AudioSocket, pulse.WaitReady, log.With("src", "audio"))
	}

	viewers := newTCPPeerCounter(cfg.SelkiesPort).Count
	cap := newQemuDBusCapture(cfg, viewers, log.With("src", "qemudbus"))
	sink := cap.newInputSink()
	cap.onConnect = sink.ReleaseMeta

	go superviseXvfb(ctx, cfg, log.With("src", "xvfb"), true, nil)
	go cap.Run(ctx)
	go RunXInputRelay(ctx, cfg.DisplayNum, sink, cap.KickPump, log.With("src", "xinput"))

	// Selkies installs the default X-shaped root cursor during startup.
	// Re-apply the transparent 1x1 cursor once the child is running.
	superviseSelkies(ctx, cfg, log, func() {
		go func() {
			if !sleepCtx(ctx, 1500*time.Millisecond) {
				return
			}
			blankRootCursor(ctx, cfg.DisplayNum, log)
		}()
	})
}

// --- viewer-gated pump counter (/proc/net/tcp{,6}) ---

// tcpPeerCounter counts ESTABLISHED TCP connections whose local port matches
// port, reading /proc/net/tcp and /proc/net/tcp6 with a short cache TTL so the
// 60 Hz QMP pump does not re-parse procfs on every tick.
type tcpPeerCounter struct {
	port  int
	read  func(string) ([]byte, error)
	now   func() time.Time
	ttl   time.Duration
	mu    sync.Mutex
	at    time.Time
	count int
}

func newTCPPeerCounter(port int) *tcpPeerCounter {
	return &tcpPeerCounter{
		port: port,
		read: os.ReadFile,
		now:  time.Now,
		ttl:  500 * time.Millisecond,
	}
}

func (c *tcpPeerCounter) Count() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	now := c.now()
	if !c.at.IsZero() && now.Sub(c.at) < c.ttl {
		return c.count
	}
	n := 0
	for _, p := range []string{"/proc/net/tcp", "/proc/net/tcp6"} {
		if b, err := c.read(p); err == nil {
			n += countEstablished(b, c.port)
		}
	}
	c.at, c.count = now, n
	return n
}

// countEstablished parses a Linux /proc/net/tcp{,6} table: column 1 is
// local_address (HEXADDR:HEXPORT) and column 3 is state (01 = ESTABLISHED).
func countEstablished(table []byte, port int) int {
	want := strings.ToUpper(strconv.FormatInt(int64(port), 16))
	for len(want) < 4 {
		want = "0" + want
	}
	n := 0
	sc := bufio.NewScanner(bytes.NewReader(table))
	for sc.Scan() {
		f := strings.Fields(sc.Text())
		if len(f) < 4 || f[3] != "01" {
			continue
		}
		if _, p, ok := strings.Cut(f[1], ":"); ok && strings.EqualFold(p, want) {
			n++
		}
	}
	return n
}

// --- QEMU PCM socket -> PulseAudio null-sink feeder ---

const (
	pcmSampleRate = 48000
	pcmChannels   = 2
	// pcmFrameBytes is one 16-bit little-endian stereo frame (4 bytes).
	pcmFrameBytes = 4
	// pcmFeederQueue bounds buffered chunks between the audio Unix socket and
	// pacat. When full, the oldest chunk is dropped so live audio is preferred
	// and a slow pacat never backpressures QEMU's audio socket.
	pcmFeederQueue = 8
)

// runPulsePCMFeeder reads raw 48 kHz s16le stereo PCM from sock and plays it
// into the PulseAudio null-sink via pacat.
func runPulsePCMFeeder(ctx context.Context, sock string, pulseReady func(context.Context) error, log *slog.Logger) {
	backoff := time.Second
	connected := false
	for ctx.Err() == nil {
		if err := pulseReady(ctx); err != nil {
			if !sleepCtx(ctx, 2*time.Second) {
				return
			}
			continue
		}
		conn, err := net.Dial("unix", sock)
		if err != nil {
			if connected || backoff == time.Second {
				log.Info("audio feeder: socket not available — retrying", "socket", sock, "err", err)
			}
			connected = false
			if !sleepCtx(ctx, backoff) {
				return
			}
			backoff = min(backoff*2, 30*time.Second)
			continue
		}
		backoff = time.Second
		if !connected {
			log.Info("audio feeder: connected", "socket", sock)
			connected = true
		}
		err = feedPacat(ctx, conn)
		conn.Close()
		if ctx.Err() != nil {
			return
		}
		log.Warn("audio feeder: stream ended — reconnecting", "err", err)
		if !sleepCtx(ctx, time.Second) {
			return
		}
	}
}

func pacatArgs() []string {
	return []string{
		"--playback", "--raw", "--format=s16le",
		"--rate=" + strconv.Itoa(pcmSampleRate),
		"--channels=" + strconv.Itoa(pcmChannels),
		"--device=" + pulseSinkName,
		"--latency-msec=40",
		"--client-name=sq-audio",
		"--stream-name=guest",
	}
}

func feedPacat(ctx context.Context, src io.Reader) error {
	pctx, cancel := context.WithCancel(ctx)
	defer cancel()
	cmd := exec.CommandContext(pctx, "pacat", pacatArgs()...)
	cmd.Env = append(os.Environ(), "PULSE_SERVER=unix:"+pulseSock)
	stderr := newRing(4 << 10)
	cmd.Stderr = stderr
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	if err := cmd.Start(); err != nil {
		return err
	}
	q := make(chan []byte, pcmFeederQueue)
	readErr := make(chan error, 1)
	go func() { readErr <- pumpPCM(src, q) }()

	var werr error
	for chunk := range q {
		if _, werr = stdin.Write(chunk); werr != nil {
			cancel()
			break
		}
	}
	stdin.Close()
	cancel()
	_ = cmd.Wait()
	if werr != nil {
		if tail := strings.TrimSpace(stderr.String()); tail != "" {
			return &feederError{err: werr, tail: tail}
		}
		return werr
	}
	return <-readErr
}

type feederError struct {
	err  error
	tail string
}

func (e *feederError) Error() string { return e.err.Error() + ": " + e.tail }

// pumpPCM reads PCM bytes from src into frame-aligned chunks on q, dropping
// the oldest queued chunk on overflow and closing q on EOF or error.
func pumpPCM(src io.Reader, q chan []byte) error {
	defer close(q)
	buf := make([]byte, 16<<10)
	var rem []byte
	for {
		n, err := src.Read(buf)
		if n > 0 {
			data := append(rem, buf[:n]...)
			whole := len(data) / pcmFrameBytes * pcmFrameBytes
			if whole > 0 {
				chunk := make([]byte, whole)
				copy(chunk, data[:whole])
				enqueueDropOldest(q, chunk)
			}
			rem = append(rem[:0:0], data[whole:]...)
		}
		if err != nil {
			if err == io.EOF {
				return nil
			}
			return err
		}
	}
}

func enqueueDropOldest(q chan []byte, chunk []byte) {
	for {
		select {
		case q <- chunk:
			return
		default:
		}
		select {
		case <-q:
		default:
		}
	}
}
