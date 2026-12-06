package bridge

import (
	"bufio"
	"bytes"
	"context"
	"encoding/binary"
	"io"
	"log/slog"
	"net"
	"os"
	"strings"
	"testing"
	"time"
)

func testCapture() *qemuDBusCapture {
	return newQemuDBusCapture(Config{DisplayNum: ":99", PumpFile: "/dev/null"}, nil, slog.New(slog.NewTextHandler(io.Discard, nil)))
}

func TestShadowScanoutMarksFull(t *testing.T) {
	c := testCapture()
	c.shadowScanout(4, 2, 16, pixmanX8R8G8B8, make([]byte, 4*2*4))
	c.shadowUpdate(1, 1, 2, 1, 8, pixmanX8R8G8B8, make([]byte, 8))
	if !c.full || len(c.dirty) != 0 {
		t.Fatalf("scanout should leave only full-dirty: full=%v dirty=%v", c.full, c.dirty)
	}
	px := make([]byte, 4*2*4)
	px[16] = 0xAB
	c.shadowScanout(4, 2, 16, pixmanX8R8G8B8, px)
	if c.fb[16] != 0xAB {
		t.Fatalf("row copy landed wrong: fb[16]=%x, want 0xab", c.fb[16])
	}
}

func TestShadowUpdateCoalescing(t *testing.T) {
	c := testCapture()
	c.shadowScanout(100, 100, 400, pixmanX8R8G8B8, make([]byte, 100*100*4))
	c.mu.Lock()
	c.full = false
	c.mu.Unlock()

	c.shadowUpdate(5, 5, 10, 10, 40, pixmanX8R8G8B8, make([]byte, 10*10*4))
	c.shadowUpdate(50, 50, 10, 10, 40, pixmanX8R8G8B8, make([]byte, 10*10*4))
	if c.full || len(c.dirty) != 2 {
		t.Fatalf("want 2 pending rects, full=%v dirty=%v", c.full, c.dirty)
	}

	c.shadowUpdate(95, 95, 20, 20, 80, pixmanX8R8G8B8, make([]byte, 20*20*4))
	if got := c.dirty[2]; got != [4]int{95, 95, 5, 5} {
		t.Fatalf("clamped rect = %v, want {95 95 5 5}", got)
	}

	before := len(c.dirty)
	c.shadowUpdate(0, 0, 10, 10, 40, pixmanX8R8G8B8, make([]byte, 3))
	if len(c.dirty) != before {
		t.Fatalf("short payload changed dirty: %v", c.dirty)
	}

	c.mu.Lock()
	c.full = false
	c.mu.Unlock()
	for i := 0; i < 300; i++ {
		c.shadowUpdate(0, 0, 1, 1, 4, pixmanX8R8G8B8, make([]byte, 4))
	}
	if !c.full {
		t.Fatalf("rect flood should collapse to full-dirty: dirty=%d", len(c.dirty))
	}
}

func TestShadowUpdateWithoutSurfaceDrops(t *testing.T) {
	c := testCapture()
	c.shadowUpdate(0, 0, 4, 4, 16, pixmanX8R8G8B8, make([]byte, 64))
	if c.full || len(c.dirty) != 0 || len(c.fb) != 0 {
		t.Fatalf("update without scanout must drop: full=%v dirty=%v fb=%d", c.full, c.dirty, len(c.fb))
	}
}

func TestShadowRejectsUnknownFormat(t *testing.T) {
	c := testCapture()
	c.shadowScanout(4, 4, 16, 0x10040602, make([]byte, 4*4*2))
	if len(c.fb) != 0 || c.full {
		t.Fatalf("unknown format must drop the frame")
	}
}

func TestStallReportsUnflushedAge(t *testing.T) {
	c := testCapture()
	if c.Stall() != 0 {
		t.Fatalf("clean capture stalls at 0")
	}
	c.mu.Lock()
	c.dirtyAt = time.Now().Add(-2 * time.Second)
	c.dirty = append(c.dirty, [4]int{0, 0, 1, 1})
	c.mu.Unlock()
	if s := c.Stall(); s < time.Second {
		t.Fatalf("stall = %v, want ~2s", s)
	}
}

func TestApplyDisplayCallIgnoresCursor(t *testing.T) {
	c := testCapture()
	c.applyDisplayCall(&dbusMessage{typ: dbusTypeMethodCall, member: "MouseSet", body: []byte{1, 2, 3, 4}})
	c.applyDisplayCall(&dbusMessage{typ: dbusTypeMethodCall, member: "CursorDefine", body: make([]byte, 40)})
	c.applyDisplayCall(&dbusMessage{typ: dbusTypeMethodCall, member: "Update", body: make([]byte, 8)})
	if c.full || len(c.dirty) != 0 || len(c.fb) != 0 {
		t.Fatalf("cursor calls must not touch the shadow")
	}
}

func TestFlushFailureRetriesInsteadOfDying(t *testing.T) {
	c := testCapture()
	c.shadowScanout(4, 4, 16, pixmanX8R8G8B8, make([]byte, 4*4*4))
	done := make(chan struct{})
	exited := make(chan struct{})
	go func() {
		c.flush(context.Background(), done)
		close(exited)
	}()
	time.Sleep(150 * time.Millisecond)
	close(done)
	<-exited
	c.mu.Lock()
	defer c.mu.Unlock()
	if !c.full {
		t.Fatal("a failed flush must re-mark the whole frame dirty so the next tick retries")
	}
}

type publishedFrame struct {
	w, h  int
	full  bool
	rects [][4]int
}

func waitForPublish(t *testing.T, ch <-chan publishedFrame, d time.Duration) publishedFrame {
	t.Helper()
	select {
	case p := <-ch:
		return p
	case <-time.After(d):
		t.Fatal("no publish within the deadline")
		return publishedFrame{}
	}
}

func TestFlushWakePublishesDirty(t *testing.T) {
	defer func(s time.Duration) { dbusFlushSafety = s }(dbusFlushSafety)
	dbusFlushSafety = time.Hour
	c := testCapture()
	pubs := make(chan publishedFrame, 8)
	c.publishFn = func(w, h int, full bool, rects [][4]int) error {
		pubs <- publishedFrame{w, h, full, append([][4]int(nil), rects...)}
		return nil
	}
	done := make(chan struct{})
	exited := make(chan struct{})
	go func() {
		c.flush(context.Background(), done)
		close(exited)
	}()
	defer func() { close(done); <-exited }()

	c.shadowScanout(16, 8, 64, pixmanX8R8G8B8, make([]byte, 16*8*4))
	p := waitForPublish(t, pubs, 2*time.Second)
	if !p.full || p.w != 16 || p.h != 8 {
		t.Fatalf("publish = %+v, want full 16x8", p)
	}
}

func TestFlushCoalesceMergesBurst(t *testing.T) {
	defer func(v time.Duration) { dbusFlushCoalesce = v }(dbusFlushCoalesce)
	dbusFlushCoalesce = 50 * time.Millisecond
	c := testCapture()
	pubs := make(chan publishedFrame, 8)
	c.publishFn = func(w, h int, full bool, rects [][4]int) error {
		pubs <- publishedFrame{w, h, full, append([][4]int(nil), rects...)}
		return nil
	}
	done := make(chan struct{})
	exited := make(chan struct{})
	go func() {
		c.flush(context.Background(), done)
		close(exited)
	}()
	defer func() { close(done); <-exited }()

	c.shadowScanout(16, 16, 64, pixmanX8R8G8B8, make([]byte, 16*16*4))
	waitForPublish(t, pubs, 2*time.Second)

	c.shadowUpdate(1, 1, 2, 2, 8, pixmanX8R8G8B8, make([]byte, 2*2*4))
	c.shadowUpdate(5, 5, 2, 2, 8, pixmanX8R8G8B8, make([]byte, 2*2*4))
	c.shadowUpdate(9, 9, 2, 2, 8, pixmanX8R8G8B8, make([]byte, 2*2*4))
	p := waitForPublish(t, pubs, 2*time.Second)
	if p.full {
		t.Fatal("updates after a full publish must drain as rects, not full")
	}
	if len(p.rects) != 3 {
		t.Fatalf("rects = %d, want 3", len(p.rects))
	}
	select {
	case extra := <-pubs:
		t.Fatalf("burst leaked an extra publish: %+v", extra)
	case <-time.After(2 * dbusFlushCoalesce):
	}
}

func TestFlushSafetyTickerFires(t *testing.T) {
	defer func(v time.Duration) { dbusFlushSafety = v }(dbusFlushSafety)
	dbusFlushSafety = 50 * time.Millisecond
	c := testCapture()
	pubs := make(chan publishedFrame, 8)
	c.publishFn = func(w, h int, full bool, rects [][4]int) error {
		pubs <- publishedFrame{w, h, full, append([][4]int(nil), rects...)}
		return nil
	}
	done := make(chan struct{})
	exited := make(chan struct{})
	go func() {
		c.flush(context.Background(), done)
		close(exited)
	}()
	defer func() { close(done); <-exited }()

	select {
	case <-c.wake:
	default:
	}
	c.mu.Lock()
	c.fbW, c.fbH = 4, 4
	c.full = true
	c.dirtyAt = time.Now()
	c.mu.Unlock()
	p := waitForPublish(t, pubs, 5*time.Second)
	if !p.full {
		t.Fatal("safety tick must publish the pending full frame")
	}
}

func TestFlushRectsSlicePinnedAcrossDrains(t *testing.T) {
	c := testCapture()
	var drains [][][4]int
	c.publishFn = func(w, h int, full bool, rects [][4]int) error {
		drains = append(drains, rects)
		return nil
	}
	c.shadowScanout(8, 8, 32, pixmanX8R8G8B8, make([]byte, 8*8*4))
	if err := c.flushPending(); err != nil {
		t.Fatal(err)
	}
	c.mu.Lock()
	c.full = false
	c.dirty = append(c.dirty, [4]int{1, 1, 2, 2})
	c.mu.Unlock()
	if err := c.flushPending(); err != nil {
		t.Fatal(err)
	}
	c.mu.Lock()
	c.dirty = append(c.dirty, [4]int{3, 3, 2, 2})
	c.mu.Unlock()
	if err := c.flushPending(); err != nil {
		t.Fatal(err)
	}
	if len(drains) != 3 || len(drains[1]) != 1 || len(drains[2]) != 1 {
		t.Fatalf("drains = %v, want full + two single-rect flushes", drains)
	}
	if &drains[1][:cap(drains[1])][0] != &drains[2][:cap(drains[2])][0] {
		t.Fatal("rects drain buffer was reallocated between flushes")
	}
}

func TestSinkWheelPressesWithoutRelease(t *testing.T) {
	type call struct {
		member string
		args   []any
	}
	var calls []call
	s := (&qemuDBusCapture{}).newInputSink()
	s.callFn = func(_, _, member, _ string, args []any) error {
		calls = append(calls, call{member, args})
		return nil
	}

	s.Wheel(3, 10, 20)
	if len(calls) != 4 {
		t.Fatalf("calls = %v, want SetAbsPosition + 3 Press", calls)
	}
	if calls[0].member != "SetAbsPosition" {
		t.Fatalf("first call = %s, want SetAbsPosition", calls[0].member)
	}
	for i, c := range calls[1:] {
		if c.member != "Press" {
			t.Fatalf("call %d = %s, want Press", i+1, c.member)
		}
		if b, ok := c.args[0].(uint32); !ok || b != 3 {
			t.Fatalf("press %d button = %v, want uint32(3)", i, c.args[0])
		}
	}

	calls = nil
	s.Wheel(-2, 10, 20)
	if len(calls) != 3 || calls[1].member != "Press" {
		t.Fatalf("calls = %v, want SetAbsPosition + 2 Press", calls)
	}
	if b := calls[1].args[0].(uint32); b != 4 {
		t.Fatalf("down press button = %d, want 4", b)
	}

	calls = nil
	s.Wheel(0, 10, 20)
	if len(calls) != 0 {
		t.Fatalf("d=0 must be a no-op, got %v", calls)
	}
}

func TestSinkReleaseAllLiftsKeysAndButtons(t *testing.T) {
	type call struct {
		iface  string
		member string
		args   []any
	}
	var calls []call
	s := (&qemuDBusCapture{}).newInputSink()
	s.callFn = func(_, iface, member, _ string, args []any) error {
		calls = append(calls, call{iface, member, args})
		return nil
	}

	s.Key("ShiftLeft", true)
	s.Button("left", 50, 60, true)
	s.Button("left", 50, 60, true) // duplicate down deduped
	calls = nil

	s.ReleaseAll()
	if len(calls) != 2 {
		t.Fatalf("ReleaseAll calls = %+v, want 1 key release + 1 button release", calls)
	}
	// Calling ReleaseAll again is a no-op.
	calls = nil
	s.ReleaseAll()
	if len(calls) != 0 {
		t.Fatalf("second ReleaseAll emitted %+v", calls)
	}
}

func TestSinkLegacyKeyShiftsUppercase(t *testing.T) {
	old := dbusLegacyKeyGap
	dbusLegacyKeyGap = 0
	defer func() { dbusLegacyKeyGap = old }()

	var seq []string
	s := (&qemuDBusCapture{}).newInputSink()
	s.callFn = func(_, _, member, _ string, args []any) error {
		seq = append(seq, member)
		return nil
	}
	s.LegacyKey("A")
	// ShiftLeft down, KeyA down, KeyA up, ShiftLeft up
	if len(seq) != 4 || seq[0] != "Press" || seq[1] != "Press" || seq[2] != "Release" || seq[3] != "Release" {
		t.Fatalf("LegacyKey(A) seq = %v", seq)
	}
}

func TestPumpInputDrivenDumpCoalesces(t *testing.T) {
	defer func(prev time.Duration) { dbusPumpInterval = prev }(dbusPumpInterval)
	dbusPumpInterval = time.Hour

	c := testCapture()
	viewers := 1
	c.viewers = func() int { return viewers }

	wr, rd := net.Pipe()
	defer wr.Close()
	defer rd.Close()
	c.connMu.Lock()
	c.qmp = &qmpClient{conn: wr, r: bufio.NewReader(rd)}
	c.connMu.Unlock()

	dumps := make(chan struct{}, 32)
	go func() {
		buf := make([]byte, 256)
		for {
			n, err := rd.Read(buf)
			if err != nil {
				return
			}
			if bytes.Contains(buf[:n], []byte("screendump")) {
				dumps <- struct{}{}
			}
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan struct{})
	defer close(done)
	go c.pump(ctx, done)

	time.Sleep(50 * time.Millisecond)
	select {
	case <-dumps:
		t.Fatal("dump fired without input or ticker")
	default:
	}

	for i := 0; i < 5; i++ {
		c.KickPump()
		time.Sleep(2 * time.Millisecond)
	}
	want := len(pumpBoostDeltas)
	for i := 0; i < want; i++ {
		select {
		case <-dumps:
		case <-time.After(2 * time.Second):
			t.Fatalf("boost produced %d dumps, want %d", i, want)
		}
	}
	select {
	case <-dumps:
		t.Fatal("boost produced more dumps than pumpBoostDeltas")
	case <-time.After(100 * time.Millisecond):
	}

	viewers = 0
	c.KickPump()
	select {
	case <-dumps:
		t.Fatal("dump fired with no viewers")
	case <-time.After(100 * time.Millisecond):
	}
}

func TestScanoutMapAndUpdateMapOverSocketPair(t *testing.T) {
	logBuf := newRing(8 << 10)
	log := slog.New(slog.NewTextHandler(logBuf, &slog.HandlerOptions{Level: slog.LevelDebug}))
	c := newQemuDBusCapture(Config{DisplayNum: ":99", PumpFile: "/dev/null", DBusSharedMap: true}, nil, log)
	defer c.unmap()

	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	qemuEnd, err := unixConnFromFile(pair[0])
	pair[0].Close()
	if err != nil {
		pair[1].Close()
		t.Fatal(err)
	}
	defer qemuEnd.Close()
	ourEnd, err := unixConnFromFile(pair[1])
	pair[1].Close()
	if err != nil {
		t.Fatal(err)
	}
	defer ourEnd.Close()

	listener := &dbusConn{c: ourEnd}
	qemu := &dbusConn{c: qemuEnd}

	serveDone := make(chan error, 1)
	go func() {
		serveDone <- c.serveListener(listener)
	}()

	// 1. GetAll("org.qemu.Display1.Listener") must advertise Listener.Unix.Map.
	if err := qemu.call("/org/qemu/Display1/Listener", "org.freedesktop.DBus.Properties", "GetAll", "s", []any{dbusListenerIface}, -1); err != nil {
		t.Fatal(err)
	}
	reply, err := qemu.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	if reply.typ != dbusTypeMethodReturn || reply.signature != "a{sv}" || !bytes.Contains(reply.body, []byte(dbusListenerUnixMapIface)) {
		t.Fatalf("GetAll(Listener) reply = typ:%d sig:%q body:%q", reply.typ, reply.signature, reply.body)
	}

	// 2. GetAll("org.qemu.Display1.Listener.Unix.Map") returns empty a{sv}.
	if err := qemu.call("/org/qemu/Display1/Listener", "org.freedesktop.DBus.Properties", "GetAll", "s", []any{dbusListenerUnixMapIface}, -1); err != nil {
		t.Fatal(err)
	}
	reply, err = qemu.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	if reply.typ != dbusTypeMethodReturn || !bytes.Equal(reply.body, []byte{0, 0, 0, 0}) {
		t.Fatalf("GetAll(Unix.Map) reply = typ:%d body:%x, want empty a{sv}", reply.typ, reply.body)
	}

	// 3. Create backing shm file with non-zero, non-page-aligned offset (128) and padded stride (20 for 4px width).
	const (
		offset = 128
		w      = 4
		h      = 4
		stride = 20
	)
	f, err := os.CreateTemp(t.TempDir(), "qemu-map-*")
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	backing := make([]byte, offset+h*stride)
	// Row 0 pixel 0 = 0x11, 0x22, 0x33, 0x00; row 2 pixel 1 = 0xAA, 0xBB, 0xCC, 0x00.
	copy(backing[offset+0*stride+0*4:], []byte{0x11, 0x22, 0x33, 0x00})
	copy(backing[offset+2*stride+1*4:], []byte{0xAA, 0xBB, 0xCC, 0x00})
	if _, err := f.Write(backing); err != nil {
		t.Fatal(err)
	}

	// Send ScanoutMap with SCM_RIGHTS fd and expect synchronous METHOD_RETURN.
	if err := qemu.call("/org/qemu/Display1/Listener", dbusListenerUnixMapIface, "ScanoutMap",
		"huuuuu", []any{uint32(0), uint32(offset), uint32(w), uint32(h), uint32(stride), uint32(pixmanX8R8G8B8)}, int(f.Fd())); err != nil {
		t.Fatal(err)
	}
	reply, err = qemu.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	if reply.typ != dbusTypeMethodReturn {
		t.Fatalf("ScanoutMap reply typ = %d, want METHOD_RETURN (body=%q)", reply.typ, reply.body)
	}

	c.mu.Lock()
	if c.mapBuf == nil || c.fbW != w || c.fbH != h || !c.full {
		c.mu.Unlock()
		t.Fatalf("after ScanoutMap: mapBuf=%v fb=%dx%d full=%v", c.mapBuf != nil, c.fbW, c.fbH, c.full)
	}
	if !bytes.Equal(c.fb[0:4], []byte{0x11, 0x22, 0x33, 0x00}) ||
		!bytes.Equal(c.fb[(2*w+1)*4:(2*w+2)*4], []byte{0xAA, 0xBB, 0xCC, 0x00}) {
		c.mu.Unlock()
		t.Fatalf("ScanoutMap pixels mismatch: fb=%x", c.fb)
	}
	c.full = false
	c.dirty = c.dirty[:0]
	c.mu.Unlock()

	if !strings.Contains(logBuf.String(), "dbus capture scanout_map") {
		t.Fatalf("expected scanout_map log line, got:\n%s", logBuf.String())
	}

	// 4. Modify backing file in place at (1,1,2,2) and send UpdateMap(1,1,2,2).
	if _, err := f.WriteAt([]byte{0xDE, 0xAD, 0xBE, 0xEF}, offset+1*stride+1*4); err != nil {
		t.Fatal(err)
	}
	if _, err := f.WriteAt([]byte{0xCA, 0xFE, 0xBA, 0xBE}, offset+2*stride+2*4); err != nil {
		t.Fatal(err)
	}
	if err := qemu.call("/org/qemu/Display1/Listener", dbusListenerUnixMapIface, "UpdateMap",
		"iiii", []any{1, 1, 2, 2}, -1); err != nil {
		t.Fatal(err)
	}

	// Sync via a quick GetAll so we know UpdateMap has been processed.
	if err := qemu.call("/org/qemu/Display1/Listener", "org.freedesktop.DBus.Properties", "GetAll", "s", []any{dbusListenerUnixMapIface}, -1); err != nil {
		t.Fatal(err)
	}
	if _, err := qemu.readMessage(); err != nil {
		t.Fatal(err)
	}

	c.mu.Lock()
	if len(c.dirty) != 1 || c.dirty[0] != [4]int{1, 1, 2, 2} {
		c.mu.Unlock()
		t.Fatalf("UpdateMap dirty = %v, want [{1 1 2 2}]", c.dirty)
	}
	if !bytes.Equal(c.fb[(1*w+1)*4:(1*w+2)*4], []byte{0xDE, 0xAD, 0xBE, 0xEF}) ||
		!bytes.Equal(c.fb[(2*w+2)*4:(2*w+3)*4], []byte{0xCA, 0xFE, 0xBA, 0xBE}) {
		c.mu.Unlock()
		t.Fatalf("UpdateMap pixels not copied from mmap: fb=%x", c.fb)
	}
	c.mu.Unlock()

	// 5. Re-ScanoutMap replaces and unmaps the previous mmap cleanly.
	f2, err := os.CreateTemp(t.TempDir(), "qemu-map2-*")
	if err != nil {
		t.Fatal(err)
	}
	defer f2.Close()
	b2 := make([]byte, 2*2*4)
	copy(b2[0:4], []byte{0x44, 0x55, 0x66, 0x00})
	if _, err := f2.Write(b2); err != nil {
		t.Fatal(err)
	}
	if err := qemu.call("/org/qemu/Display1/Listener", dbusListenerUnixMapIface, "ScanoutMap",
		"huuuuu", []any{uint32(0), uint32(0), uint32(2), uint32(2), uint32(8), uint32(pixmanX8R8G8B8)}, int(f2.Fd())); err != nil {
		t.Fatal(err)
	}
	reply, err = qemu.readMessage()
	if err != nil || reply.typ != dbusTypeMethodReturn {
		t.Fatalf("second ScanoutMap reply = %+v err=%v", reply, err)
	}
	c.mu.Lock()
	if c.fbW != 2 || c.fbH != 2 || !bytes.Equal(c.fb[0:4], []byte{0x44, 0x55, 0x66, 0x00}) {
		c.mu.Unlock()
		t.Fatalf("re-ScanoutMap state mismatch: %dx%d fb=%x", c.fbW, c.fbH, c.fb)
	}
	c.mu.Unlock()

	// 6. Inline Scanout fallback must cleanly unmap mapBuf and apply inline pixels.
	var scanBody bytes.Buffer
	for _, u := range []uint32{2, 1, 8, pixmanX8R8G8B8, 8} {
		var tmp [4]byte
		binary.LittleEndian.PutUint32(tmp[:], u)
		scanBody.Write(tmp[:])
	}
	scanBody.Write([]byte{0x77, 0x88, 0x99, 0x00, 0x10, 0x20, 0x30, 0x00})
	msg, err := qemu.marshal(dbusTypeMethodCall, 999, []dbusHeaderField{
		{dbusFieldPath, 'o', "/org/qemu/Display1/Listener"},
		{dbusFieldInterface, 's', dbusListenerIface},
		{dbusFieldMember, 's', "Scanout"},
		{dbusFieldSignature, 'g', "uuuuay"},
	}, scanBody.Bytes())
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := qemuEnd.WriteMsgUnix(msg, nil, nil); err != nil {
		t.Fatal(err)
	}
	if err := qemu.call("/org/qemu/Display1/Listener", "org.freedesktop.DBus.Properties", "GetAll", "s", []any{dbusListenerUnixMapIface}, -1); err != nil {
		t.Fatal(err)
	}
	if _, err := qemu.readMessage(); err != nil {
		t.Fatal(err)
	}
	c.mu.Lock()
	if c.mapBuf != nil || c.fbW != 2 || c.fbH != 1 || !bytes.Equal(c.fb[0:4], []byte{0x77, 0x88, 0x99, 0x00}) {
		c.mu.Unlock()
		t.Fatalf("inline Scanout fallback mismatch: mapBuf=%v %dx%d fb=%x", c.mapBuf != nil, c.fbW, c.fbH, c.fb)
	}
	c.mu.Unlock()

	qemuEnd.Close()
	<-serveDone
}

func TestScanoutMapBoundsRejectionReturnsError(t *testing.T) {
	c := newQemuDBusCapture(Config{DisplayNum: ":99", PumpFile: "/dev/null", DBusSharedMap: true}, nil, slog.New(slog.NewTextHandler(io.Discard, nil)))
	defer c.unmap()

	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	qemuEnd, err := unixConnFromFile(pair[0])
	pair[0].Close()
	if err != nil {
		pair[1].Close()
		t.Fatal(err)
	}
	defer qemuEnd.Close()
	ourEnd, err := unixConnFromFile(pair[1])
	pair[1].Close()
	if err != nil {
		t.Fatal(err)
	}
	defer ourEnd.Close()

	listener := &dbusConn{c: ourEnd}
	qemu := &dbusConn{c: qemuEnd}

	serveDone := make(chan error, 1)
	go func() { serveDone <- c.serveListener(listener) }()

	// Tiny 16-byte backing file cannot satisfy a 4x4 (64-byte) scanout.
	f, err := os.CreateTemp(t.TempDir(), "qemu-small-*")
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if _, err := f.Write(make([]byte, 16)); err != nil {
		t.Fatal(err)
	}

	if err := qemu.call("/org/qemu/Display1/Listener", dbusListenerUnixMapIface, "ScanoutMap",
		"huuuuu", []any{uint32(0), uint32(0), uint32(4), uint32(4), uint32(16), uint32(pixmanX8R8G8B8)}, int(f.Fd())); err != nil {
		t.Fatal(err)
	}
	reply, err := qemu.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	if reply.typ != dbusTypeError {
		t.Fatalf("out-of-bounds ScanoutMap reply typ = %d, want ERROR", reply.typ)
	}
	c.mu.Lock()
	if c.mapBuf != nil {
		c.mu.Unlock()
		t.Fatal("rejected ScanoutMap must not leave mapBuf populated")
	}
	c.mu.Unlock()

	qemuEnd.Close()
	<-serveDone
}
