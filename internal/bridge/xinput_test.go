package bridge

import (
	"context"
	"encoding/binary"
	"io"
	"log/slog"
	"net"
	"strconv"
	"sync"
	"testing"
	"time"
)

type recordingSink struct {
	mu    sync.Mutex
	calls []string
	at    []time.Time
}

func (s *recordingSink) rec(c string) {
	s.mu.Lock()
	s.calls = append(s.calls, c)
	s.at = append(s.at, time.Now())
	s.mu.Unlock()
}
func (s *recordingSink) Move(x, y int) { s.rec("move " + strconv.Itoa(x) + "," + strconv.Itoa(y)) }
func (s *recordingSink) Button(n string, x, y int, d bool) {
	s.rec("button " + n + " " + boolStr(d) + " " + strconv.Itoa(x) + "," + strconv.Itoa(y))
}
func (s *recordingSink) Wheel(d, x, y int) {
	s.rec("wheel " + strconv.Itoa(d) + " " + strconv.Itoa(x) + "," + strconv.Itoa(y))
}
func (s *recordingSink) Key(c string, d bool) { s.rec("key " + c + " " + boolStr(d)) }
func (s *recordingSink) LegacyKey(n string)   { s.rec("legacy " + n) }
func (s *recordingSink) ReleaseAll()          { s.rec("releaseall") }
func (s *recordingSink) snapshot() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]string(nil), s.calls...)
}

func boolStr(b bool) string {
	if b {
		return "down"
	}
	return "up"
}

func TestEvdevTableAgreesWithTheSink(t *testing.T) {
	for code, dom := range evdevDOMCodes {
		if dom == "" {
			continue
		}
		n, ok := domKeyNumber(dom)
		if !ok {
			t.Errorf("evdev %d -> %q, which the sink cannot spell", code, dom)
			continue
		}
		if code >= 1 && code <= 83 && n != uint32(code) {
			t.Errorf("evdev %d (%s) -> set-1 %#x, want %#x", code, dom, n, code)
		}
	}
	for kc, want := range map[int]string{
		38: "KeyA", 36: "Enter", 50: "ShiftLeft", 37: "ControlLeft",
		133: "MetaLeft", 64: "AltLeft", 111: "ArrowUp", 119: "Delete", 22: "Backspace", 9: "Escape",
	} {
		if got := evdevDOMCodes[kc-8]; got != want {
			t.Errorf("keycode %d = %q, want %q", kc, got, want)
		}
	}
}

func TestDomCodeForKeycode(t *testing.T) {
	for _, c := range []struct {
		name string
		kc   int
		syms []uint32
		want string
	}{
		{"letter by evdev", 38, []uint32{0x61, 0x41}, "KeyA"},
		{"unbound", 97, nil, ""},
		{"mode_switch on a spare keycode", 93, []uint32{0xff7e, 0xff7e, 0xff7e, 0xff7e}, "AltLeft"},
		{"iso_level3_shift", 92, []uint32{0xfe03, 0, 0xfe03}, "AltRight"},
		{"alt on its own keycode", 64, []uint32{0xffe9, 0xffe7}, "AltLeft"},
		{"super_l", 133, []uint32{0xffeb, 0xffeb}, "MetaLeft"},
		{"virtual super", 206, []uint32{0xffeb, 0xffeb}, "MetaLeft"},
		{"hyper drops", 207, []uint32{0xffed}, ""},
		{"latin-1 overlay", 120, []uint32{0xe9, 0xe9}, ""},
		{"unicode-plane overlay", 97, []uint32{0x01002013, 0x01002013}, ""},
		{"charless overlay", 149, []uint32{0xffca, 0xffca}, ""},
		{"bound but not in the table", 191, []uint32{0x1008ff2a}, ""},
	} {
		if got := domCodeForKeycode(c.kc, c.syms); got != c.want {
			t.Errorf("%s: keycode %d %x = %q, want %q", c.name, c.kc, c.syms, got, c.want)
		}
	}
}

func TestXvfbSpareKeycodesHaveNoPhysicalKey(t *testing.T) {
	spares := []int{8, 93, 97, 103, 120, 132, 149, 154, 168, 178, 183, 184, 197, 202, 217, 219, 222, 230, 248}
	for _, kc := range spares {
		if code := evdevDOMCodes[kc-8]; code != "" {
			t.Errorf("spare keycode %d has physical key %q", kc, code)
		}
		for _, syms := range [][]uint32{{0xe9, 0xe9}, {0x010000fc, 0x010000fc}, {0xa3, 0xa3}, {0x01002122, 0x01002122}} {
			if got := domCodeForKeycode(kc, syms); got != "" {
				t.Errorf("overlay %x on spare keycode %d = %q, want drop", syms, kc, got)
			}
		}
	}
}

func TestBuildXKeymap(t *testing.T) {
	body := make([]byte, 3*2*4)
	for i, s := range []uint32{0x61, 0x41, 0x73, 0x53, 0x64, 0x44} {
		binary.LittleEndian.PutUint32(body[i*4:], s)
	}
	m := buildXKeymap(38, 2, body)
	if m[38] != "KeyA" || m[39] != "KeyS" || m[40] != "KeyD" || m[41] != "" {
		t.Errorf("keymap 38..41 = %q %q %q %q", m[38], m[39], m[40], m[41])
	}
	if got := buildXKeymap(8, 0, body); got != ([256]string{}) {
		t.Error("zero keysyms-per-keycode must produce an empty map")
	}
}

func TestXInputSetupRequests(t *testing.T) {
	b := xinputSetupRequests(0x200001, 0x4b, 2560, 1440)
	if len(b) != 40+8+12+12 {
		t.Fatalf("len = %d", len(b))
	}
	cw := b[:40]
	if cw[0] != xReqCreateWindow || cw[1] != 0 || binary.LittleEndian.Uint16(cw[2:]) != 10 {
		t.Errorf("CreateWindow head = %v", cw[:4])
	}
	if binary.LittleEndian.Uint32(cw[4:]) != 0x200001 || binary.LittleEndian.Uint32(cw[8:]) != 0x4b {
		t.Error("wid/parent")
	}
	if binary.LittleEndian.Uint16(cw[16:]) != 2560 || binary.LittleEndian.Uint16(cw[18:]) != 1440 {
		t.Error("size")
	}
	if binary.LittleEndian.Uint16(cw[22:]) != 2 {
		t.Error("class must be InputOnly (2)")
	}
	if binary.LittleEndian.Uint32(cw[28:]) != 0x200|0x800 || binary.LittleEndian.Uint32(cw[32:]) != 1 {
		t.Error("value mask / override-redirect")
	}
	if mask := binary.LittleEndian.Uint32(cw[36:]); mask != 0x1|0x2|0x4|0x8|0x40|0x200000 {
		t.Errorf("event mask = %#x", mask)
	}
	mw := b[40:48]
	if mw[0] != xReqMapWindow || binary.LittleEndian.Uint32(mw[4:]) != 0x200001 {
		t.Errorf("MapWindow = %v", mw)
	}
	fo := b[48:60]
	if fo[0] != xReqSetInputFocus || fo[1] != 1 || binary.LittleEndian.Uint32(fo[4:]) != 0x200001 {
		t.Errorf("SetInputFocus = %v", fo)
	}
	kb := b[60:72]
	if kb[0] != xReqChangeKeyboardControl || binary.LittleEndian.Uint32(kb[4:]) != 0x80 || binary.LittleEndian.Uint32(kb[8:]) != 0 {
		t.Errorf("ChangeKeyboardControl = %v", kb)
	}
}

func xEvent(typ, detail byte, x, y int16) []byte {
	ev := make([]byte, 32)
	ev[0], ev[1] = typ, detail
	binary.LittleEndian.PutUint16(ev[20:], uint16(x))
	binary.LittleEndian.PutUint16(ev[22:], uint16(y))
	return ev
}

func TestXInputEventTranslation(t *testing.T) {
	sink := &recordingSink{}
	r := newXInputRelay(":0", sink, nil, slog.New(slog.NewTextHandler(io.Discard, nil)))
	s := &xinputSession{}
	s.keymap[38] = "KeyA"
	s.keymap[133] = "MetaLeft"
	for _, ev := range [][]byte{
		xEvent(xEvKeyPress, 133, 0, 0),
		xEvent(xEvKeyPress, 38, 0, 0),
		xEvent(xEvKeyPress, 38, 0, 0),
		xEvent(xEvKeyRelease, 38, 0, 0),
		xEvent(xEvKeyRelease, 38, 0, 0),
		xEvent(xEvKeyRelease, 133, 0, 0),
		xEvent(xEvKeyPress, 99, 0, 0),
		xEvent(xEvButtonPress, 1, 10, 20),
		xEvent(xEvButtonRelease, 1, 11, 21),
		xEvent(xEvButtonPress, 3, 5, 6),
		xEvent(xEvButtonRelease, 3, 5, 6),
		xEvent(xEvButtonPress, 4, 7, 8),
		xEvent(xEvButtonRelease, 4, 7, 8),
		xEvent(xEvButtonPress, 5, 7, 8),
		xEvent(xEvButtonPress, 6, 7, 8),
		xEvent(xEvButtonPress, 2, -3, 9),
	} {
		r.handleInputEvent(s, ev[0], ev)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go r.dispatch(ctx)
	want := []string{
		"key MetaLeft down", "key KeyA down", "key KeyA up", "key MetaLeft up",
		"button left down 10,20", "button left up 11,21",
		"button right down 5,6", "button right up 5,6",
		"wheel 1 7,8", "wheel -1 7,8", "button middle down 0,9",
	}
	deadline := time.Now().Add(2 * time.Second)
	for len(sink.snapshot()) < len(want) && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	got := sink.snapshot()
	if len(got) != len(want) {
		t.Fatalf("calls = %q\nwant  %q", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Errorf("call %d = %q, want %q", i, got[i], want[i])
		}
	}
}

func TestXInputPacingCoalescingAndKicks(t *testing.T) {
	old := xinputKeyGap
	xinputKeyGap = 10 * time.Millisecond
	defer func() { xinputKeyGap = old }()

	sink := &recordingSink{}
	var kicks int
	var kmu sync.Mutex
	r := newXInputRelay(":0", sink, func() { kmu.Lock(); kicks++; kmu.Unlock() }, slog.New(slog.NewTextHandler(io.Discard, nil)))
	for i := 0; i < 5; i++ {
		r.move(i, i)
	}
	r.act(xinputAct{kind: xActKeyDown, code: "ShiftLeft"})
	r.act(xinputAct{kind: xActKeyDown, code: "KeyA"})
	r.act(xinputAct{kind: xActKeyUp, code: "KeyA"})
	r.act(xinputAct{kind: xActKeyUp, code: "ShiftLeft"})
	kmu.Lock()
	if kicks != 5+2 {
		t.Errorf("kicks = %d, want 7", kicks)
	}
	kmu.Unlock()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go r.dispatch(ctx)
	deadline := time.Now().Add(2 * time.Second)
	for len(sink.snapshot()) < 5 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	sink.mu.Lock()
	defer sink.mu.Unlock()
	var moves, keys []int
	for i, c := range sink.calls {
		if c[:4] == "move" {
			moves = append(moves, i)
		} else {
			keys = append(keys, i)
		}
	}
	if len(moves) != 1 || sink.calls[moves[0]] != "move 4,4" {
		t.Errorf("moves = %q, want just the newest", sink.calls)
	}
	if len(keys) != 4 {
		t.Fatalf("keys = %q", sink.calls)
	}
	for i := 1; i < len(keys); i++ {
		if gap := sink.at[keys[i]].Sub(sink.at[keys[i-1]]); gap < 9*time.Millisecond {
			t.Errorf("key gap %d = %v, want >= 10ms", i, gap)
		}
	}
}

func TestParseX11Setup(t *testing.T) {
	extra := fakeSetupExtra(0x00200000, 0x001fffff, 8, 255, 0x4b, 2560, 1440)
	s, err := parseX11Setup(extra)
	if err != nil {
		t.Fatal(err)
	}
	if s.root != 0x4b || s.ridBase != 0x00200000 || s.ridMask != 0x001fffff || s.minKeycode != 8 || s.maxKeycode != 255 || s.width != 2560 || s.height != 1440 {
		t.Errorf("setup = %+v", s)
	}
	if _, err := parseX11Setup(extra[:20]); err == nil {
		t.Error("truncated reply accepted")
	}
}

func fakeSetupExtra(ridBase, ridMask uint32, minKC, maxKC byte, root uint32, w, h uint16) []byte {
	vendor := "Fake"
	b := make([]byte, 32+4+8+40)
	binary.LittleEndian.PutUint32(b[4:], ridBase)
	binary.LittleEndian.PutUint32(b[8:], ridMask)
	binary.LittleEndian.PutUint16(b[16:], uint16(len(vendor)))
	b[20], b[21] = 1, 1
	b[26], b[27] = minKC, maxKC
	copy(b[32:], vendor)
	scr := b[32+4+8:]
	binary.LittleEndian.PutUint32(scr[0:], root)
	binary.LittleEndian.PutUint16(scr[20:], w)
	binary.LittleEndian.PutUint16(scr[22:], h)
	return b
}

func TestXInputSessionAgainstAFakeServer(t *testing.T) {
	client, server := net.Pipe()
	defer server.Close()
	sink := &recordingSink{}
	r := newXInputRelay(":0", sink, nil, slog.New(slog.NewTextHandler(io.Discard, nil)))
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go r.dispatch(ctx)

	done := make(chan error, 1)
	go func() {
		s := &xinputSession{conn: client}
		setup, err := x11Handshake(client)
		if err != nil {
			done <- err
			return
		}
		s.root, s.minKC, s.maxKC = setup.root, setup.minKeycode, setup.maxKeycode
		s.wid = (setup.ridBase + 1) & (setup.ridBase | setup.ridMask)
		if err := s.writeAll(xinputSetupRequests(s.wid, s.root, setup.width, setup.height)); err != nil {
			done <- err
			return
		}
		if err := s.requestKeymap(); err != nil {
			done <- err
			return
		}
		done <- r.readLoop(s)
	}()

	readN := func(n int) []byte {
		b := make([]byte, n)
		_ = server.SetReadDeadline(time.Now().Add(2 * time.Second))
		if _, err := io.ReadFull(server, b); err != nil {
			t.Fatalf("read %d: %v", n, err)
		}
		return b
	}
	write := func(b []byte) {
		_ = server.SetWriteDeadline(time.Now().Add(2 * time.Second))
		if _, err := server.Write(b); err != nil {
			t.Fatalf("write: %v", err)
		}
	}
	if hello := readN(12); hello[0] != 'l' || binary.LittleEndian.Uint16(hello[2:]) != 11 {
		t.Fatalf("hello = %v", hello)
	}
	extra := fakeSetupExtra(0x00400000, 0x001fffff, 38, 40, 0x4b, 1280, 800)
	head := make([]byte, 8)
	head[0] = 1
	binary.LittleEndian.PutUint16(head[6:], uint16(len(extra)/4))
	write(append(head, extra...))

	setupReqs := readN(72)
	if wid := binary.LittleEndian.Uint32(setupReqs[4:]); wid != 0x00400001 {
		t.Errorf("wid = %#x, want rid base + 1", wid)
	}
	getMap := readN(8)
	if getMap[0] != xReqGetKeyboardMapping || getMap[4] != 38 || getMap[5] != 3 {
		t.Fatalf("GetKeyboardMapping = %v", getMap)
	}
	keymapReply := func() {
		syms := []uint32{0x61, 0x41, 0xffeb, 0, 0x64, 0x44}
		rep := make([]byte, 32+len(syms)*4)
		rep[0], rep[1] = xReply, 2
		binary.LittleEndian.PutUint32(rep[4:], uint32(len(syms)))
		for i, s := range syms {
			binary.LittleEndian.PutUint32(rep[32+i*4:], s)
		}
		write(rep)
	}
	keymapReply()

	mn := make([]byte, 32)
	mn[0], mn[4] = xEvMappingNotify, 1
	write(mn)
	if again := readN(8); again[0] != xReqGetKeyboardMapping {
		t.Fatalf("after MappingNotify = %v", again)
	}
	keymapReply()

	fo := make([]byte, 32)
	fo[0] = xEvFocusOut
	write(fo)
	if refocus := readN(12); refocus[0] != xReqSetInputFocus || binary.LittleEndian.Uint32(refocus[4:]) != 0x00400001 {
		t.Fatalf("refocus = %v", refocus)
	}

	errPkt := make([]byte, 32)
	errPkt[0], errPkt[1] = xError, 8
	write(errPkt)
	write(xEvent(xEvKeyPress, 39, 0, 0))
	write(xEvent(xEvKeyPress, 38, 0, 0))
	write(xEvent(xEvKeyRelease, 38, 0, 0))
	write(xEvent(xEvKeyRelease, 39, 0, 0))
	write(xEvent(xEvMotionNotify, 0, 100, 200))

	deadline := time.Now().Add(2 * time.Second)
	for len(sink.snapshot()) < 5 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	got := sink.snapshot()
	want := map[string]bool{"key MetaLeft down": true, "key KeyA down": true, "key KeyA up": true, "key MetaLeft up": true, "move 100,200": true}
	for _, c := range got {
		delete(want, c)
	}
	if len(want) != 0 {
		t.Errorf("sink calls %q missing %v", got, want)
	}
	server.Close()
	select {
	case err := <-done:
		if err == nil {
			t.Error("readLoop returned nil on a closed connection")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("readLoop did not end when the server went away")
	}
}

func fakeXSession(t *testing.T, server net.Conn) {
	t.Helper()
	readN := func(n int) []byte {
		b := make([]byte, n)
		_ = server.SetReadDeadline(time.Now().Add(2 * time.Second))
		if _, err := io.ReadFull(server, b); err != nil {
			t.Fatalf("read %d: %v", n, err)
		}
		return b
	}
	readN(12)
	extra := fakeSetupExtra(0x00400000, 0x001fffff, 38, 40, 0x4b, 1280, 800)
	head := make([]byte, 8)
	head[0] = 1
	binary.LittleEndian.PutUint16(head[6:], uint16(len(extra)/4))
	fakeXWrite(t, server, append(head, extra...))
	readN(72)
	readN(8)
	syms := []uint32{0x61, 0x41, 0xffeb, 0, 0x64, 0x44}
	rep := make([]byte, 32+len(syms)*4)
	rep[0], rep[1] = xReply, 2
	binary.LittleEndian.PutUint32(rep[4:], uint32(len(syms)))
	for i, s := range syms {
		binary.LittleEndian.PutUint32(rep[32+i*4:], s)
	}
	fakeXWrite(t, server, rep)
}

func fakeXWrite(t *testing.T, server net.Conn, b []byte) {
	t.Helper()
	_ = server.SetWriteDeadline(time.Now().Add(2 * time.Second))
	if _, err := server.Write(b); err != nil {
		t.Fatalf("write: %v", err)
	}
}

func waitSinkCall(t *testing.T, sink *recordingSink, want string) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		for _, c := range sink.snapshot() {
			if c == want {
				return
			}
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("sink never saw %q: %q", want, sink.snapshot())
}

func TestXInputReconnectReleasesEverythingHeld(t *testing.T) {
	sink := &recordingSink{}
	r := newXInputRelay(":0", sink, nil, slog.New(slog.NewTextHandler(io.Discard, nil)))
	r.retry = 10 * time.Millisecond
	servers := make(chan net.Conn, 2)
	r.dial = func(context.Context) (net.Conn, error) {
		client, server := net.Pipe()
		servers <- server
		return client, nil
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go r.dispatch(ctx)
	runDone := make(chan struct{})
	go func() { r.run(ctx); close(runDone) }()

	first := <-servers
	fakeXSession(t, first)
	fakeXWrite(t, first, xEvent(xEvKeyPress, 38, 0, 0))
	waitSinkCall(t, sink, "key KeyA down")
	first.Close()

	var second net.Conn
	select {
	case second = <-servers:
	case <-time.After(3 * time.Second):
		t.Fatal("the relay did not reconnect")
	}
	defer second.Close()
	fakeXSession(t, second)
	fakeXWrite(t, second, xEvent(xEvKeyPress, 40, 0, 0))
	waitSinkCall(t, sink, "key KeyD down")

	got := sink.snapshot()
	idx := func(c string) int {
		for i, g := range got {
			if g == c {
				return i
			}
		}
		return -1
	}
	a, rel, d := idx("key KeyA down"), idx("releaseall"), idx("key KeyD down")
	if rel < 0 || !(a < rel && rel < d) {
		t.Fatalf("sink calls %q: want KeyA down, then releaseall, then KeyD down", got)
	}
	n := 0
	for _, c := range got {
		if c == "releaseall" {
			n++
		}
	}
	if n != 1 {
		t.Errorf("releaseall %d times in %q, want once per lost session", n, got)
	}
	cancel()
	second.Close()
	select {
	case <-runDone:
	case <-time.After(3 * time.Second):
		t.Fatal("run did not end with its context")
	}
}
