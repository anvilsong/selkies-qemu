package bridge

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"net"
	"os"
	"sync"
	"syscall"
	"time"
)

// QEMU D-Bus display capture and input bridge.
//
// PIPELINE (three non-blocking goroutines):
//
//   - reader (listener socket): consumes QEMU's Scanout/Update calls immediately
//     into a shadow framebuffer + dirty-rect list, waking the flusher without
//     ever blocking on X11. Because QEMU's GDBus worker queues outgoing calls
//     unboundedly, never stalling the reader prevents QEMU RSS growth.
//   - flusher (wake-on-dirty): arms a <= 1 ms coalesce window to merge burst
//     damage into one XPutImage batch onto Xvfb. A 2 s safety ticker guarantees
//     idle-but-dirty frames always reach the display, and a 1 s retry backoff
//     avoids hammering a restarting Xvfb.
//   - pump (viewer-gated 60 Hz QMP screendump to /dev/null): overcomes QEMU's
//     30 ms console refresh timer floor (~33 Hz cap) by forcing console surface
//     materialization at up to 60 Hz while a viewer is connected, plus a
//     leading-edge input-driven boost (+8/+16/+24/+32/+48 ms) with 3 ms dedup.
//
// Any read/write failure or unexpected panic tears down the session cleanly
// and reconnects with backoff.
const (
	dbusRetryBackoff         = 2 * time.Second
	pixmanX8R8G8B8           = 0x20020888
	pixmanA8R8G8B8           = 0x20028888
	dbusConsoleObj           = "/org/qemu/Display1/Console_0"
	dbusConsoleIface         = "org.qemu.Display1.Console"
	dbusKeyboardIface        = "org.qemu.Display1.Keyboard"
	dbusMouseIface           = "org.qemu.Display1.Mouse"
	dbusListenerIface        = "org.qemu.Display1.Listener"
	dbusListenerUnixMapIface = "org.qemu.Display1.Listener.Unix.Map"
)

// Package variables so unit tests can adjust timings deterministically.
var (
	dbusFlushCoalesce = time.Millisecond // burst-merge window before publishing
	dbusFlushSafety   = 2 * time.Second  // idle-but-dirty safety backstop
	dbusFlushRetry    = time.Second      // backoff after a failed publish
	dbusPumpInterval  = time.Second / 60 // default 60 Hz free-running pump cadence
)

var errUnmappedKey = errors.New("key has no QEMU AT set-1 mapping")

// EventSink receives translated guest pointer and keyboard events.
type EventSink interface {
	Move(x, y int)
	Button(name string, x, y int, down bool)
	Wheel(d, x, y int)
	Key(code string, down bool)
	LegacyKey(name string)
	ReleaseAll()
}

// qemuDBusCapture supervises a QEMU `-display dbus` + QMP capture session.
type qemuDBusCapture struct {
	cfg Config
	log *slog.Logger

	viewers func() int // viewer count gate for the QMP screendump pump

	connMu   sync.Mutex
	qmp      *qmpClient
	client   *dbusConn // Console_0 lives here (input methods)
	listener *dbusConn // Scanout/Update arrive here

	mu      sync.Mutex
	fb      []byte // shadow framebuffer, stride fbW*4 (little-endian XRGB)
	fbW     int
	fbH     int
	dirty   [][4]int // x, y, w, h
	full    bool
	dirtyAt time.Time
	frames  uint64

	// Shared-memory scanout mapping (org.qemu.Display1.Listener.Unix.Map).
	mapBuf    []byte // raw syscall.Mmap backing slice (passed to Munmap)
	mapView   []byte // slice starting at ScanoutMap offset, length mapH*mapStride
	mapW      int
	mapH      int
	mapStride int
	mapFmt    uint32

	wake chan struct{} // cap 1: reader -> flusher
	kick chan struct{} // cap 1: input -> pump boost

	x       *xframeWriter
	xmu     sync.Mutex
	scratch []byte   // pinned per-flush pixel snapshot (flusher goroutine only)
	offs    []int    // pinned rect offsets into scratch
	rects   [][4]int // pinned drain copy of dirty

	publishFn func(w, h int, full bool, rects [][4]int) error // test seam
	onConnect func()                                         // invoked after each connect
}

func newQemuDBusCapture(cfg Config, viewers func() int, log *slog.Logger) *qemuDBusCapture {
	if cfg.PumpFile == "" {
		cfg.PumpFile = "/dev/null"
	}
	return &qemuDBusCapture{
		cfg:     cfg,
		log:     log,
		viewers: viewers,
		wake:    make(chan struct{}, 1),
		kick:    make(chan struct{}, 1),
	}
}

// Run connects to QEMU and serves frames until ctx ends, reconnecting after
// any session error or panic.
func (c *qemuDBusCapture) Run(ctx context.Context) {
	for ctx.Err() == nil {
		err := c.runSessionSafe(ctx)
		if ctx.Err() != nil {
			break
		}
		c.log.Warn("dbus capture session ended — reconnecting", "err", err)
		sleepCtx(ctx, dbusRetryBackoff)
	}
	c.closeAll()
}

func (c *qemuDBusCapture) runSessionSafe(ctx context.Context) (err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("session panic: %v", r)
		}
	}()
	return c.session(ctx)
}

func (c *qemuDBusCapture) session(ctx context.Context) error {
	qmp, err := qmpDial(c.cfg.QMPSocket)
	if err != nil {
		return fmt.Errorf("qmp dial: %w", err)
	}
	if err := qmp.conn.SetDeadline(time.Now().Add(dbusAuthTimeout)); err != nil {
		qmp.close()
		return fmt.Errorf("qmp deadline: %w", err)
	}
	pair, err := socketPair()
	if err != nil {
		qmp.close()
		return fmt.Errorf("socketpair: %w", err)
	}
	if err := qmp.getfd("display", pair[1]); err != nil {
		pair[0].Close()
		pair[1].Close()
		qmp.close()
		return fmt.Errorf("qmp getfd: %w", err)
	}
	pair[1].Close()
	our, err := unixConnFromFile(pair[0])
	pair[0].Close()
	if err != nil {
		qmp.close()
		return fmt.Errorf("display conn: %w", err)
	}
	if err := qmp.addDBusDisplay("display"); err != nil {
		our.Close()
		qmp.close()
		return fmt.Errorf("qmp add_client: %w", err)
	}
	client, err := dbusConnect(our, true, c.cfg.DBusKeyringDir)
	if err != nil {
		our.Close()
		qmp.close()
		return fmt.Errorf("dbus display connect: %w", err)
	}
	lp, err := socketPair()
	if err != nil {
		our.Close()
		qmp.close()
		return fmt.Errorf("listener socketpair: %w", err)
	}
	if err := client.call(dbusConsoleObj, dbusConsoleIface, "RegisterListener", "h", []any{uint32(0)}, int(lp[1].Fd())); err != nil {
		lp[0].Close()
		lp[1].Close()
		our.Close()
		qmp.close()
		return fmt.Errorf("register listener: %w", err)
	}
	lp[1].Close()
	lOur, err := unixConnFromFile(lp[0])
	lp[0].Close()
	if err != nil {
		our.Close()
		qmp.close()
		return fmt.Errorf("listener conn: %w", err)
	}
	listener, err := dbusConnect(lOur, true, c.cfg.DBusKeyringDir)
	if err != nil {
		lOur.Close()
		our.Close()
		qmp.close()
		return fmt.Errorf("dbus listener connect: %w", err)
	}

	c.connMu.Lock()
	c.qmp = qmp
	c.client = client
	c.listener = listener
	c.connMu.Unlock()

	if c.cfg.HealXHCITablet {
		if err := qmp.conn.SetDeadline(time.Now().Add(45 * time.Second)); err != nil {
			c.dropConns()
			return fmt.Errorf("qmp heal deadline: %w", err)
		}
		ensureXhciTablet(qmp, c.log)
	}
	if err := qmp.conn.SetDeadline(time.Time{}); err != nil {
		c.dropConns()
		return fmt.Errorf("qmp deadline clear: %w", err)
	}

	c.log.Info("dbus capture connected", "qmp", c.cfg.QMPSocket)
	if c.onConnect != nil {
		c.onConnect()
	}

	done := make(chan struct{})
	defer close(done)
	go c.pump(ctx, done)
	go c.flush(ctx, done)

	stop := context.AfterFunc(ctx, func() { c.dropConns() })
	defer stop()

	serveErr := c.serveListener(listener)
	c.dropConns()
	if serveErr != nil {
		return serveErr
	}
	return fmt.Errorf("listener closed")
}

func (c *qemuDBusCapture) serveListener(l *dbusConn) (retErr error) {
	defer func() {
		if r := recover(); r != nil {
			retErr = fmt.Errorf("listener panic: %v", r)
		}
	}()
	for {
		m, err := l.readMessage()
		if err != nil {
			return err
		}
		if err := c.dispatchListenerMsg(l, m); err != nil {
			return err
		}
	}
}

func (c *qemuDBusCapture) dispatchListenerMsg(l *dbusConn, m *dbusMessage) error {
	defer closeFDs(m.fds)
	switch {
	case m.typ == dbusTypeError:
		c.log.Warn("dbus error from qemu", "body", string(m.body))
	case m.typ == dbusTypeMethodCall && m.member == "GetAll":
		iface, _, _ := parseDBusString(m.body, 0)
		var ifaces []string
		if c.cfg.DBusSharedMap && (iface == "" || iface == dbusListenerIface) {
			ifaces = []string{dbusListenerUnixMapIface}
		}
		if err := l.replyMethodReturn(m.serial, "a{sv}", encodeGetAllInterfacesReply(ifaces)); err != nil {
			return err
		}
	case m.typ == dbusTypeMethodCall && m.member == "Get":
		iface, next, ok1 := parseDBusString(m.body, 0)
		prop, _, ok2 := parseDBusString(m.body, next)
		if ok1 && ok2 && c.cfg.DBusSharedMap && iface == dbusListenerIface && prop == "Interfaces" {
			if err := l.replyMethodReturn(m.serial, "v", encodeVariantStringArray([]string{dbusListenerUnixMapIface})); err != nil {
				return err
			}
			return nil
		}
		if err := l.replyError(m.serial, "org.freedesktop.DBus.Error.UnknownProperty", "unknown property"); err != nil {
			return err
		}
	case m.typ == dbusTypeMethodCall && m.member == "ScanoutMap":
		if err := c.applyScanoutMap(m); err != nil {
			c.log.Warn("dbus capture scanout_map rejected — falling back to inline", "err", err)
			if rerr := l.replyError(m.serial, "org.qemu.Display1.Error.Failed", err.Error()); rerr != nil {
				return rerr
			}
			return nil
		}
		// QEMU invokes ScanoutMap synchronously; reply promptly so it commits SHARE_KIND_MAPPED.
		if err := l.replyMethodReturn(m.serial, "", nil); err != nil {
			return err
		}
	case m.typ == dbusTypeMethodCall && m.member == "UpdateMap":
		c.applyUpdateMap(m)
	case m.typ == dbusTypeMethodCall:
		c.applyDisplayCall(m)
	}
	return nil
}

func (c *qemuDBusCapture) unmapLocked() {
	if c.mapBuf != nil {
		_ = syscall.Munmap(c.mapBuf)
		c.mapBuf = nil
		c.mapView = nil
		c.mapW = 0
		c.mapH = 0
		c.mapStride = 0
		c.mapFmt = 0
	}
}

func (c *qemuDBusCapture) unmap() {
	c.mu.Lock()
	c.unmapLocked()
	c.mu.Unlock()
}

// applyScanoutMap validates and read-only mmaps a QEMU Unix.Map shared-memory
// scanout FD (ScanoutMap(handle: h, offset: u, width: u, height: u, stride: u,
// pixman_format: u)), then snapshots the initial full frame into c.fb.
func (c *qemuDBusCapture) applyScanoutMap(m *dbusMessage) error {
	if len(m.body) < 24 {
		return fmt.Errorf("short ScanoutMap body (%d bytes)", len(m.body))
	}
	handleIdx := binary.LittleEndian.Uint32(m.body[0:4])
	offset := binary.LittleEndian.Uint32(m.body[4:8])
	w := binary.LittleEndian.Uint32(m.body[8:12])
	h := binary.LittleEndian.Uint32(m.body[12:16])
	stride := binary.LittleEndian.Uint32(m.body[16:20])
	format := binary.LittleEndian.Uint32(m.body[20:24])

	if format != pixmanX8R8G8B8 && format != pixmanA8R8G8B8 {
		return fmt.Errorf("unsupported pixman format 0x%x", format)
	}
	if w == 0 || h == 0 || w > 16384 || h > 16384 {
		return fmt.Errorf("invalid dimensions %dx%d", w, h)
	}
	if uint64(stride) < uint64(w)*4 {
		return fmt.Errorf("stride %d smaller than row width %d", stride, uint64(w)*4)
	}
	if int(handleIdx) >= len(m.fds) || m.fds[handleIdx] < 0 {
		return fmt.Errorf("missing SCM_RIGHTS fd for handle %d (have %d)", handleIdx, len(m.fds))
	}
	fd := m.fds[handleIdx]

	var st syscall.Stat_t
	if err := syscall.Fstat(fd, &st); err != nil {
		return fmt.Errorf("fstat scanout map fd: %w", err)
	}
	if st.Size <= 0 {
		return fmt.Errorf("empty scanout map backing file (size=%d)", st.Size)
	}

	surfaceBytes := uint64(h) * uint64(stride)
	end := uint64(offset) + surfaceBytes
	if end < uint64(offset) || end > uint64(st.Size) || end > math.MaxInt {
		return fmt.Errorf("scanout map bounds overflow: offset=%d surface=%d file=%d", offset, surfaceBytes, st.Size)
	}

	pageSize := int64(os.Getpagesize())
	if pageSize <= 0 {
		pageSize = 4096
	}
	mapOff := (int64(offset) / pageSize) * pageSize
	delta := int(int64(offset) - mapOff)
	mapLen64 := int64(end) - mapOff
	if mapLen64 <= 0 || mapLen64 > math.MaxInt {
		return fmt.Errorf("invalid mmap length %d", mapLen64)
	}
	buf, err := syscall.Mmap(fd, mapOff, int(mapLen64), syscall.PROT_READ, syscall.MAP_SHARED)
	if err != nil {
		return fmt.Errorf("mmap scanout map: %w", err)
	}
	view := buf[delta : delta+int(surfaceBytes)]

	c.mu.Lock()
	c.unmapLocked()
	c.mapBuf = buf
	c.mapView = view
	c.mapW = int(w)
	c.mapH = int(h)
	c.mapStride = int(stride)
	c.mapFmt = format
	c.fbW, c.fbH = int(w), int(h)
	need := int(w) * int(h) * 4
	if cap(c.fb) < need {
		c.fb = make([]byte, need)
	} else {
		c.fb = c.fb[:need]
	}
	row := int(w) * 4
	for i := 0; i < int(h); i++ {
		off := i * int(stride)
		copy(c.fb[i*row:(i+1)*row], view[off:off+row])
	}
	c.full = true
	c.dirty = c.dirty[:0]
	c.dirtyAt = time.Now()
	c.signalFlush()
	c.mu.Unlock()

	c.log.Info("dbus capture scanout_map",
		"width", w,
		"height", h,
		"stride", stride,
		"offset", offset,
		"format", fmt.Sprintf("0x%x", format),
	)
	return nil
}

// applyUpdateMap reads a dirty rectangle from the active ScanoutMap mmap into
// the shadow framebuffer without transferring pixel bytes over the D-Bus socket.
func (c *qemuDBusCapture) applyUpdateMap(m *dbusMessage) {
	if len(m.body) < 16 {
		return
	}
	x := int(int32(binary.LittleEndian.Uint32(m.body[0:4])))
	y := int(int32(binary.LittleEndian.Uint32(m.body[4:8])))
	w := int(int32(binary.LittleEndian.Uint32(m.body[8:12])))
	h := int(int32(binary.LittleEndian.Uint32(m.body[12:16])))
	c.shadowUpdateFromMap(x, y, w, h)
}

func (c *qemuDBusCapture) shadowUpdateFromMap(x, y, w, h int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.mapView == nil || c.fbW == 0 || w <= 0 || h <= 0 {
		return
	}
	if x < 0 {
		w += x
		x = 0
	}
	if y < 0 {
		h += y
		y = 0
	}
	if x+w > c.mapW {
		w = c.mapW - x
	}
	if y+h > c.mapH {
		h = c.mapH - y
	}
	if w <= 0 || h <= 0 {
		return
	}
	row := w * 4
	for i := 0; i < h; i++ {
		src := (y+i)*c.mapStride + x*4
		if src < 0 || src+row > len(c.mapView) {
			return
		}
		dst := (y+i)*c.fbW*4 + x*4
		copy(c.fb[dst:dst+row], c.mapView[src:src+row])
	}
	if c.full {
		return
	}
	if len(c.dirty) < 256 {
		c.dirty = append(c.dirty, [4]int{x, y, w, h})
	} else {
		c.full = true
	}
	c.dirtyAt = time.Now()
	c.signalFlush()
}

func (c *qemuDBusCapture) applyDisplayCall(m *dbusMessage) {
	if m.member != "Scanout" && m.member != "Update" {
		return
	}
	body := m.body
	if m.member == "Scanout" {
		if len(body) < 20 {
			return
		}
		w := int(binary.LittleEndian.Uint32(body[0:]))
		h := int(binary.LittleEndian.Uint32(body[4:]))
		stride := int(binary.LittleEndian.Uint32(body[8:]))
		format := binary.LittleEndian.Uint32(body[12:])
		n := int(binary.LittleEndian.Uint32(body[16:]))
		if 20+n > len(body) {
			return
		}
		c.shadowScanout(w, h, stride, format, body[20:20+n])
		return
	}
	if len(body) < 28 {
		return
	}
	x := int(int32(binary.LittleEndian.Uint32(body[0:])))
	y := int(int32(binary.LittleEndian.Uint32(body[4:])))
	w := int(binary.LittleEndian.Uint32(body[8:]))
	h := int(binary.LittleEndian.Uint32(body[12:]))
	stride := int(binary.LittleEndian.Uint32(body[16:]))
	format := binary.LittleEndian.Uint32(body[20:])
	n := int(binary.LittleEndian.Uint32(body[24:]))
	if 28+n > len(body) {
		return
	}
	c.shadowUpdate(x, y, w, h, stride, format, body[28:28+n])
}

func (c *qemuDBusCapture) shadowScanout(w, h, stride int, format uint32, data []byte) {
	if format != pixmanX8R8G8B8 && format != pixmanA8R8G8B8 {
		c.log.Warn("unsupported pixman format from qemu", "format", fmt.Sprintf("0x%x", format))
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
		return
	}
	c.unmapLocked()
	c.fbW, c.fbH = w, h
	need := w * h * 4
	if cap(c.fb) < need {
		c.fb = make([]byte, need)
	} else {
		c.fb = c.fb[:need]
	}
	row := w * 4
	for i := 0; i < h; i++ {
		off := i * stride
		if off < 0 || off+row > len(data) {
			return
		}
		copy(c.fb[i*row:], data[off:off+row])
	}
	c.full = true
	c.dirty = c.dirty[:0]
	c.dirtyAt = time.Now()
	c.signalFlush()
}

func (c *qemuDBusCapture) signalFlush() {
	select {
	case c.wake <- struct{}{}:
	default:
	}
}

func (c *qemuDBusCapture) shadowUpdate(x, y, w, h, stride int, format uint32, data []byte) {
	if format != pixmanX8R8G8B8 && format != pixmanA8R8G8B8 {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.fbW == 0 || w <= 0 || h <= 0 {
		return
	}
	if x < 0 {
		x = 0
	}
	if y < 0 {
		y = 0
	}
	if x+w > c.fbW {
		w = c.fbW - x
	}
	if y+h > c.fbH {
		h = c.fbH - y
	}
	if w <= 0 || h <= 0 {
		return
	}
	row := w * 4
	for i := 0; i < h; i++ {
		off := i * stride
		if off < 0 || off+row > len(data) {
			return
		}
		dst := (y+i)*c.fbW*4 + x*4
		copy(c.fb[dst:], data[off:off+row])
	}
	if c.full {
		return
	}
	if len(c.dirty) < 256 {
		c.dirty = append(c.dirty, [4]int{x, y, w, h})
	} else {
		c.full = true
	}
	c.dirtyAt = time.Now()
	c.signalFlush()
}

func (c *qemuDBusCapture) flush(ctx context.Context, done <-chan struct{}) {
	safety := time.NewTicker(dbusFlushSafety)
	defer safety.Stop()
	var coalesce, retry *time.Timer
	defer func() {
		if coalesce != nil {
			coalesce.Stop()
		}
		if retry != nil {
			retry.Stop()
		}
	}()
	for {
		var coalesceC, retryC <-chan time.Time
		if coalesce != nil {
			coalesceC = coalesce.C
		}
		if retry != nil {
			retryC = retry.C
		}
		select {
		case <-ctx.Done():
			return
		case <-done:
			return
		case <-c.wake:
			if coalesce == nil && retry == nil {
				coalesce = time.NewTimer(dbusFlushCoalesce)
			}
			continue
		case <-safety.C:
		case <-coalesceC:
			coalesce = nil
		case <-retryC:
			retry = nil
		}
		if retry != nil {
			continue
		}
		if err := c.flushPending(); err != nil {
			c.log.Warn("dbus capture flush failed", "err", err)
			c.mu.Lock()
			c.full = true
			c.mu.Unlock()
			retry = time.NewTimer(dbusFlushRetry)
		}
	}
}

func (c *qemuDBusCapture) flushPending() error {
	c.mu.Lock()
	if c.fbW == 0 || (len(c.dirty) == 0 && !c.full) {
		c.mu.Unlock()
		return nil
	}
	w, h := c.fbW, c.fbH
	full := c.full
	c.rects = c.rects[:0]
	if !full {
		c.rects = append(c.rects, c.dirty...)
	}
	c.full = false
	c.dirty = c.dirty[:0]
	c.mu.Unlock()

	publish := c.publish
	if c.publishFn != nil {
		publish = c.publishFn
	}
	if err := publish(w, h, full, c.rects); err != nil {
		return err
	}
	c.mu.Lock()
	c.frames++
	c.mu.Unlock()
	return nil
}

func (c *qemuDBusCapture) publish(w, h int, full bool, rects [][4]int) error {
	c.xmu.Lock()
	defer c.xmu.Unlock()
	if c.x == nil {
		x, err := xframeConnect(c.cfg.DisplayNum)
		if err != nil {
			return fmt.Errorf("xframe connect: %w", err)
		}
		c.x = x
	}
	if full {
		rects = [][4]int{{0, 0, w, h}}
	}
	c.mu.Lock()
	total := 0
	for _, r := range rects {
		total += r[2] * 4 * r[3]
	}
	if cap(c.scratch) < total {
		c.scratch = make([]byte, total)
	}
	c.scratch = c.scratch[:total]
	c.offs = c.offs[:0]
	at := 0
	for _, r := range rects {
		row := r[2] * 4
		for j := 0; j < r[3]; j++ {
			src := (r[1]+j)*w*4 + r[0]*4
			copy(c.scratch[at+j*row:at+(j+1)*row], c.fb[src:src+row])
		}
		c.offs = append(c.offs, at)
		at += row * r[3]
	}
	c.mu.Unlock()

	for i, r := range rects {
		n := r[2] * 4 * r[3]
		if err := c.x.PutRect(r[0], r[1], r[2], r[3], c.scratch[c.offs[i]:c.offs[i]+n]); err != nil {
			c.x.Close()
			c.x = nil
			return err
		}
	}
	return nil
}

// pumpBoostDeltas is the leading-edge input-driven screendump burst schedule
// (+8, +16, +24, +32, +48 ms) that brackets guest render completion ahead of
// the free-running 60 Hz ticker.
var pumpBoostDeltas = []time.Duration{
	8 * time.Millisecond,
	8 * time.Millisecond,
	8 * time.Millisecond,
	8 * time.Millisecond,
	16 * time.Millisecond,
}

func (c *qemuDBusCapture) pumpInterval() time.Duration {
	if dbusPumpInterval != time.Second/60 {
		return dbusPumpInterval
	}
	if c.cfg.FPS > 0 {
		return time.Second / time.Duration(c.cfg.FPS)
	}
	return dbusPumpInterval
}

func (c *qemuDBusCapture) pump(ctx context.Context, done <-chan struct{}) {
	t := time.NewTicker(c.pumpInterval())
	defer t.Stop()
	var boost *time.Timer
	var boostC <-chan time.Time
	var boostIdx int
	var lastDump time.Time
	defer func() {
		if boost != nil {
			boost.Stop()
		}
	}()
	for {
		select {
		case <-ctx.Done():
			return
		case <-done:
			return
		case <-c.kick:
			// Leading-edge arming avoids starvation during high-rate pointer motion.
			if boost == nil {
				boostIdx = 0
				boost = time.NewTimer(pumpBoostDeltas[0])
				boostC = boost.C
			}
			continue
		case <-boostC:
			boostIdx++
			if boostIdx < len(pumpBoostDeltas) {
				boost.Reset(pumpBoostDeltas[boostIdx])
			} else {
				boost, boostC = nil, nil
			}
		case <-t.C:
		}
		if c.viewers != nil && c.viewers() == 0 {
			continue
		}
		if time.Since(lastDump) < 3*time.Millisecond {
			continue
		}
		c.connMu.Lock()
		q := c.qmp
		c.connMu.Unlock()
		if q == nil {
			return
		}
		lastDump = time.Now()
		_ = q.pumpScreendump(c.cfg.PumpFile)
	}
}

// KickPump requests a leading-edge boost burst of QMP screendumps after input.
func (c *qemuDBusCapture) KickPump() {
	select {
	case c.kick <- struct{}{}:
	default:
	}
}

func (c *qemuDBusCapture) dropConns() {
	c.connMu.Lock()
	if c.listener != nil {
		c.listener.close()
		c.listener = nil
	}
	if c.client != nil {
		c.client.close()
		c.client = nil
	}
	if c.qmp != nil {
		c.qmp.close()
		c.qmp = nil
	}
	c.connMu.Unlock()

	c.unmap()

	c.xmu.Lock()
	if c.x != nil {
		c.x.Close()
		c.x = nil
	}
	c.xmu.Unlock()
}

func (c *qemuDBusCapture) closeAll() {
	c.dropConns()
}

// Stall returns how long the oldest unpublished dirty region has waited.
func (c *qemuDBusCapture) Stall() time.Duration {
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(c.dirty) == 0 && !c.full {
		return 0
	}
	return time.Since(c.dirtyAt)
}

// Frames returns the number of published frames.
func (c *qemuDBusCapture) Frames() uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.frames
}

// --- input over the D-Bus console connection ---

// dbusInputSink sends keyboard and pointer input over QEMU's D-Bus display
// interfaces (org.qemu.Display1.Keyboard and org.qemu.Display1.Mouse) and
// tracks held state so ReleaseAll can lift stuck keys/buttons on disconnect.
type dbusInputSink struct {
	cap *qemuDBusCapture

	callFn func(path, iface, member, sig string, args []any) error // test seam

	opMu    sync.Mutex
	mu      sync.Mutex
	pressed map[uint32]bool
	btnDown map[int]bool
}

func (c *qemuDBusCapture) newInputSink() *dbusInputSink {
	return &dbusInputSink{cap: c, pressed: map[uint32]bool{}, btnDown: map[int]bool{}}
}

func (s *dbusInputSink) call(path, iface, member, sig string, args []any) error {
	if s.callFn != nil {
		return s.callFn(path, iface, member, sig, args)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.cap.connMu.Lock()
	client := s.cap.client
	s.cap.connMu.Unlock()
	if client == nil {
		return fmt.Errorf("dbus input: not connected")
	}
	return client.callNoReply(path, iface, member, sig, args)
}

func (s *dbusInputSink) Key(code string, down bool) {
	s.opMu.Lock()
	defer s.opMu.Unlock()
	_ = s.keyErr(code, down)
}

func (s *dbusInputSink) keyErr(code string, down bool) error {
	n, ok := domKeyNumber(code)
	if !ok {
		return errUnmappedKey
	}
	member := "Press"
	if !down {
		member = "Release"
	}
	if err := s.call(dbusConsoleObj, dbusKeyboardIface, member, "u", []any{n}); err != nil {
		return err
	}
	s.mu.Lock()
	if down {
		s.pressed[n] = true
	} else {
		delete(s.pressed, n)
	}
	s.mu.Unlock()
	return nil
}

// dbusLegacyKeyGap spaces Press/Release transitions inside LegacyKey so rapid
// key taps cannot overflow QEMU's 16-entry keyboard HID queue.
var dbusLegacyKeyGap = 2 * time.Millisecond

// LegacyKey taps a key identified by DOM code, X11/xdotool alias, or single
// printable US-ASCII character. Unmapped names are dropped.
func (s *dbusInputSink) LegacyKey(name string) {
	code, shift, ok := resolveLegacyKey(name)
	if !ok {
		return
	}
	s.opMu.Lock()
	defer s.opMu.Unlock()
	needShift := false
	if shift {
		if sn, ok := domKeyNumber("ShiftLeft"); ok {
			s.mu.Lock()
			needShift = !s.pressed[sn]
			s.mu.Unlock()
		}
	}
	if needShift {
		_ = s.keyErr("ShiftLeft", true)
		if dbusLegacyKeyGap > 0 {
			time.Sleep(dbusLegacyKeyGap)
		}
	}
	_ = s.keyErr(code, true)
	if dbusLegacyKeyGap > 0 {
		time.Sleep(dbusLegacyKeyGap)
	}
	_ = s.keyErr(code, false)
	if needShift {
		if dbusLegacyKeyGap > 0 {
			time.Sleep(dbusLegacyKeyGap)
		}
		_ = s.keyErr("ShiftLeft", false)
	}
}

func (s *dbusInputSink) Move(x, y int) {
	s.opMu.Lock()
	defer s.opMu.Unlock()
	s.move(x, y)
}

func (s *dbusInputSink) move(x, y int) {
	_ = s.call(dbusConsoleObj, dbusMouseIface, "SetAbsPosition", "uu", []any{uint32(x), uint32(y)})
}

func (s *dbusInputSink) Button(name string, x, y int, down bool) {
	s.opMu.Lock()
	defer s.opMu.Unlock()
	btn := map[string]int{"left": 0, "middle": 1, "right": 2}[name]
	if name == "" {
		btn = 0
	}
	s.move(x, y)
	s.mu.Lock()
	if down == s.btnDown[btn] {
		s.mu.Unlock()
		return
	}
	s.mu.Unlock()
	member := "Press"
	if !down {
		member = "Release"
	}
	if err := s.call(dbusConsoleObj, dbusMouseIface, member, "u", []any{uint32(btn)}); err != nil {
		return
	}
	s.mu.Lock()
	s.btnDown[btn] = down
	s.mu.Unlock()
}

// Wheel delivers |d| scroll detents as |d| Presses of QEMU mouse button 3
// (wheel-up, d > 0) or 4 (wheel-down, d < 0) after positioning the pointer.
// No Release is sent because QEMU's HID tablet wheel has no button-map bit.
func (s *dbusInputSink) Wheel(d, x, y int) {
	if d == 0 {
		return
	}
	s.opMu.Lock()
	defer s.opMu.Unlock()
	s.move(x, y)
	btn := uint32(4)
	if d > 0 {
		btn = 3
	}
	for i := 0; i < abs(d); i++ {
		_ = s.call(dbusConsoleObj, dbusMouseIface, "Press", "u", []any{btn})
	}
}

func abs(n int) int {
	if n < 0 {
		return -n
	}
	return n
}

// ReleaseAll releases every tracked held key and pointer button so a client or
// X11 disconnect never leaves stuck modifiers or dragged buttons in the guest.
func (s *dbusInputSink) ReleaseAll() {
	s.opMu.Lock()
	defer s.opMu.Unlock()

	s.mu.Lock()
	held := make([]uint32, 0, len(s.pressed))
	for n := range s.pressed {
		held = append(held, n)
	}
	buttons := make([]int, 0, len(s.btnDown))
	for b, down := range s.btnDown {
		if down {
			buttons = append(buttons, b)
		}
	}
	s.mu.Unlock()

	for _, n := range held {
		if err := s.call(dbusConsoleObj, dbusKeyboardIface, "Release", "u", []any{n}); err != nil {
			continue
		}
		s.mu.Lock()
		delete(s.pressed, n)
		s.mu.Unlock()
	}
	for _, b := range buttons {
		if err := s.call(dbusConsoleObj, dbusMouseIface, "Release", "u", []any{uint32(b)}); err != nil {
			continue
		}
		s.mu.Lock()
		s.btnDown[b] = false
		s.mu.Unlock()
	}
}

// ReleaseMeta releases both Meta/Super keys regardless of tracked state.
func (s *dbusInputSink) ReleaseMeta() {
	s.opMu.Lock()
	defer s.opMu.Unlock()
	_ = s.keyErr("MetaLeft", false)
	_ = s.keyErr("MetaRight", false)
}

func socketPair() ([2]*os.File, error) {
	var pair [2]*os.File
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		return pair, err
	}
	for i, fd := range fds {
		syscall.CloseOnExec(fd)
		pair[i] = os.NewFile(uintptr(fd), "dbuspairsock")
		if pair[i] == nil {
			_ = syscall.Close(fds[0])
			_ = syscall.Close(fds[1])
			return pair, fmt.Errorf("socketpair: file wrap failed")
		}
	}
	return pair, nil
}

func unixConnFromFile(f *os.File) (*net.UnixConn, error) {
	c, err := net.FileConn(f)
	if err != nil {
		return nil, err
	}
	uc, ok := c.(*net.UnixConn)
	if !ok {
		c.Close()
		return nil, fmt.Errorf("not a unix conn")
	}
	return uc, nil
}
