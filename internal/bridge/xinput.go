package bridge

import (
	"context"
	"encoding/binary"
	"fmt"
	"log/slog"
	"net"
	"strconv"
	"strings"
	"sync"
	"time"
)

// Zero-CGO X11 InputOnly relay for QEMU D-Bus mode.
//
// Selkies injects browser keyboard and pointer events into Xvfb via XTEST.
// Because QEMU D-Bus capture paints frames directly onto the root window with
// no X11 viewer window underneath, XTEST events would otherwise land on the
// root window and reach nobody. This relay creates a full-screen invisible
// override-redirect InputOnly window that selects key/button/motion/focus
// events, disables Xvfb autorepeat (letting the guest USB HID keyboard handle
// repeat), reads the live GetKeyboardMapping table, and forwards physical keys
// and pointer events into the QEMU D-Bus EventSink with 2 ms HID queue pacing.

const (
	xReqCreateWindow          = 1
	xReqMapWindow             = 8
	xReqSetInputFocus         = 42
	xReqGetKeyboardMapping    = 101
	xReqChangeKeyboardControl = 102

	xEvKeyPress      = 2
	xEvKeyRelease    = 3
	xEvButtonPress   = 4
	xEvButtonRelease = 5
	xEvMotionNotify  = 6
	xEvFocusOut      = 10
	xEvMappingNotify = 34

	xMaskKeyPress      = 0x00000001
	xMaskKeyRelease    = 0x00000002
	xMaskButtonPress   = 0x00000004
	xMaskButtonRelease = 0x00000008
	xMaskPointerMotion = 0x00000040
	xMaskFocusChange   = 0x00200000

	xCWOverrideRedirect = 0x00000200
	xCWEventMask        = 0x00000800
	xKBAutoRepeatMode   = 0x00000080
)

const (
	xActKeyDown = iota + 1
	xActKeyUp
	xActButton
	xActWheel
	xActReleaseAll
)

// xinputKeyGap is the minimum spacing between key events sent to the guest so
// Shift-synthesis bursts do not overflow QEMU's 16-entry HID keyboard queue.
var xinputKeyGap = 2 * time.Millisecond

type xinputAct struct {
	kind    int
	code    string
	button  string
	down    bool
	d, x, y int
}

type xinputRelay struct {
	display string
	sink    EventSink
	kick    func()
	log     *slog.Logger

	moves chan [2]int
	acts  chan xinputAct
	dial  func(ctx context.Context) (net.Conn, error)
	retry time.Duration

	mu      sync.Mutex
	dropped int
}

func newXInputRelay(display string, sink EventSink, kick func(), log *slog.Logger) *xinputRelay {
	r := &xinputRelay{
		display: display,
		sink:    sink,
		kick:    kick,
		log:     log,
		moves:   make(chan [2]int, 1),
		acts:    make(chan xinputAct, 512),
		retry:   time.Second,
	}
	r.dial = r.dialDisplay
	return r
}

func (r *xinputRelay) dialDisplay(ctx context.Context) (net.Conn, error) {
	num := strings.TrimPrefix(r.display, ":")
	num = strings.SplitN(num, ".", 2)[0]
	if _, err := strconv.Atoi(num); err != nil {
		return nil, fmt.Errorf("xinput: bad display %q", r.display)
	}
	var d net.Dialer
	conn, err := d.DialContext(ctx, "unix", "/tmp/.X11-unix/X"+num)
	if err != nil {
		return nil, fmt.Errorf("xinput dial: %w", err)
	}
	return conn, nil
}

// RunXInputRelay captures XTEST events injected by Selkies on display and
// forwards them into sink until ctx is cancelled, reconnecting with a 1 s backoff.
func RunXInputRelay(ctx context.Context, display string, sink EventSink, kick func(), log *slog.Logger) {
	r := newXInputRelay(display, sink, kick, log)
	go r.dispatch(ctx)
	r.run(ctx)
}

func (r *xinputRelay) run(ctx context.Context) {
	lastDialErr := false
	for ctx.Err() == nil {
		err := r.session(ctx)
		if ctx.Err() != nil {
			return
		}
		r.act(xinputAct{kind: xActReleaseAll})
		dialErr := err != nil && strings.HasPrefix(err.Error(), "xinput dial")
		if !dialErr || !lastDialErr {
			r.log.Warn("x input relay disconnected — retrying in 1s", "err", err)
		}
		lastDialErr = dialErr
		if !sleepCtx(ctx, r.retry) {
			return
		}
	}
}

func (r *xinputRelay) dispatch(ctx context.Context) {
	var lastKey time.Time
	for {
		select {
		case <-ctx.Done():
			return
		case p := <-r.moves:
			r.sink.Move(p[0], p[1])
		case a := <-r.acts:
			switch a.kind {
			case xActKeyDown, xActKeyUp:
				if wait := xinputKeyGap - time.Since(lastKey); wait > 0 {
					time.Sleep(wait)
				}
				r.sink.Key(a.code, a.kind == xActKeyDown)
				lastKey = time.Now()
			case xActButton:
				r.sink.Button(a.button, a.x, a.y, a.down)
			case xActWheel:
				r.sink.Wheel(a.d, a.x, a.y)
			case xActReleaseAll:
				r.sink.ReleaseAll()
			}
		}
	}
}

func (r *xinputRelay) move(x, y int) {
	p := [2]int{x, y}
	select {
	case r.moves <- p:
	default:
		select {
		case <-r.moves:
		default:
		}
		select {
		case r.moves <- p:
		default:
		}
	}
	if r.kick != nil {
		r.kick()
	}
}

func (r *xinputRelay) act(a xinputAct) {
	select {
	case r.acts <- a:
		if r.kick != nil && a.kind != xActKeyUp && a.kind != xActReleaseAll {
			r.kick()
		}
	default:
		r.mu.Lock()
		r.dropped++
		n := r.dropped
		r.mu.Unlock()
		if n <= 5 || n%100 == 0 {
			r.log.Warn("x input relay queue full — dropping actions", "dropped", n)
		}
	}
}

type xinputSession struct {
	conn       net.Conn
	root       uint32
	wid        uint32
	minKC      int
	maxKC      int
	keymap     [256]string
	down       [256]bool
	mapPending int
	lastFocus  time.Time
	unmapped   int
}

func (r *xinputRelay) session(ctx context.Context) error {
	conn, err := r.dial(ctx)
	if err != nil {
		return err
	}
	defer conn.Close()
	stop := context.AfterFunc(ctx, func() { conn.Close() })
	defer stop()

	s := &xinputSession{conn: conn}
	setup, err := x11Handshake(conn)
	if err != nil {
		return err
	}
	s.root, s.minKC, s.maxKC = setup.root, setup.minKeycode, setup.maxKeycode
	s.wid = (setup.ridBase + 1) & (setup.ridBase | setup.ridMask)
	if err := s.writeAll(xinputSetupRequests(s.wid, s.root, setup.width, setup.height)); err != nil {
		return err
	}
	if err := s.requestKeymap(); err != nil {
		return err
	}
	r.log.Info("x input relay attached", "display", r.display, "size", fmt.Sprintf("%dx%d", setup.width, setup.height))
	return r.readLoop(s)
}

func xinputSetupRequests(wid, root uint32, w, h int) []byte {
	var b []byte
	cw := make([]byte, 40)
	cw[0], cw[1] = xReqCreateWindow, 0
	binary.LittleEndian.PutUint16(cw[2:], 10)
	binary.LittleEndian.PutUint32(cw[4:], wid)
	binary.LittleEndian.PutUint32(cw[8:], root)
	binary.LittleEndian.PutUint16(cw[16:], uint16(w))
	binary.LittleEndian.PutUint16(cw[18:], uint16(h))
	binary.LittleEndian.PutUint16(cw[22:], 2) // InputOnly
	binary.LittleEndian.PutUint32(cw[28:], xCWOverrideRedirect|xCWEventMask)
	binary.LittleEndian.PutUint32(cw[32:], 1)
	binary.LittleEndian.PutUint32(cw[36:], xMaskKeyPress|xMaskKeyRelease|xMaskButtonPress|
		xMaskButtonRelease|xMaskPointerMotion|xMaskFocusChange)
	b = append(b, cw...)
	b = append(b, xMapWindowReq(wid)...)
	b = append(b, xSetInputFocusReq(wid)...)

	kb := make([]byte, 12)
	kb[0] = xReqChangeKeyboardControl
	binary.LittleEndian.PutUint16(kb[2:], 3)
	binary.LittleEndian.PutUint32(kb[4:], xKBAutoRepeatMode)
	binary.LittleEndian.PutUint32(kb[8:], 0) // AutoRepeat Off
	return append(b, kb...)
}

func xMapWindowReq(wid uint32) []byte {
	m := make([]byte, 8)
	m[0] = xReqMapWindow
	binary.LittleEndian.PutUint16(m[2:], 2)
	binary.LittleEndian.PutUint32(m[4:], wid)
	return m
}

func xSetInputFocusReq(wid uint32) []byte {
	f := make([]byte, 12)
	f[0], f[1] = xReqSetInputFocus, 1 // revert-to PointerRoot
	binary.LittleEndian.PutUint16(f[2:], 3)
	binary.LittleEndian.PutUint32(f[4:], wid)
	return f
}

func (s *xinputSession) writeAll(b []byte) error {
	for len(b) > 0 {
		n, err := s.conn.Write(b)
		if err != nil {
			return err
		}
		b = b[n:]
	}
	return nil
}

func (s *xinputSession) requestKeymap() error {
	count := s.maxKC - s.minKC + 1
	if count <= 0 || count > 255 {
		return fmt.Errorf("xinput: keycode range %d..%d", s.minKC, s.maxKC)
	}
	g := make([]byte, 8)
	g[0] = xReqGetKeyboardMapping
	binary.LittleEndian.PutUint16(g[2:], 2)
	g[4] = byte(s.minKC)
	g[5] = byte(count)
	s.mapPending++
	return s.writeAll(g)
}

func (r *xinputRelay) readLoop(s *xinputSession) error {
	var ev [32]byte
	for {
		if _, err := readFull(s.conn, ev[:]); err != nil {
			return err
		}
		switch t := ev[0] & 0x7f; t {
		case xError:
			r.log.Warn("x input relay: X error", "code", ev[1], "major", ev[10])
		case xReply:
			extra := int(binary.LittleEndian.Uint32(ev[4:])) * 4
			body := make([]byte, extra)
			if _, err := readFull(s.conn, body); err != nil {
				return err
			}
			if s.mapPending > 0 {
				s.mapPending--
				s.keymap = buildXKeymap(s.minKC, int(ev[1]), body)
			}
		case xEvMappingNotify:
			if ev[4] == 1 {
				if err := s.requestKeymap(); err != nil {
					return err
				}
			}
		case xEvFocusOut:
			if ev[8] == 0 && time.Since(s.lastFocus) > 100*time.Millisecond {
				s.lastFocus = time.Now()
				if err := s.writeAll(xSetInputFocusReq(s.wid)); err != nil {
					return err
				}
			}
		default:
			r.handleInputEvent(s, t, ev[:])
		}
	}
}

func (r *xinputRelay) handleInputEvent(s *xinputSession, t byte, ev []byte) {
	x := int(int16(binary.LittleEndian.Uint16(ev[20:])))
	y := int(int16(binary.LittleEndian.Uint16(ev[22:])))
	if x < 0 {
		x = 0
	}
	if y < 0 {
		y = 0
	}
	switch t {
	case xEvMotionNotify:
		r.move(x, y)
	case xEvKeyPress, xEvKeyRelease:
		kc := ev[1]
		down := t == xEvKeyPress
		if down == s.down[kc] {
			return
		}
		code := s.keymap[kc]
		if code == "" {
			if down {
				s.unmapped++
				if s.unmapped == 1 || s.unmapped%100 == 0 {
					r.log.Info("x input relay: key with no physical key dropped",
						"keycode", kc, "dropped", s.unmapped)
				}
			}
			return
		}
		s.down[kc] = down
		kind := xActKeyUp
		if down {
			kind = xActKeyDown
		}
		r.act(xinputAct{kind: kind, code: code})
	case xEvButtonPress, xEvButtonRelease:
		down := t == xEvButtonPress
		switch ev[1] {
		case 1:
			r.act(xinputAct{kind: xActButton, button: "left", down: down, x: x, y: y})
		case 2:
			r.act(xinputAct{kind: xActButton, button: "middle", down: down, x: x, y: y})
		case 3:
			r.act(xinputAct{kind: xActButton, button: "right", down: down, x: x, y: y})
		case 4, 5:
			if down {
				d := 1
				if ev[1] == 5 {
					d = -1
				}
				r.act(xinputAct{kind: xActWheel, d: d, x: x, y: y})
			}
		}
	}
}

func buildXKeymap(first, per int, body []byte) [256]string {
	var m [256]string
	if per <= 0 {
		return m
	}
	n := len(body) / 4 / per
	for i := 0; i < n; i++ {
		kc := first + i
		if kc < 0 || kc > 255 {
			continue
		}
		syms := make([]uint32, 0, per)
		for j := 0; j < per; j++ {
			if s := binary.LittleEndian.Uint32(body[(i*per+j)*4:]); s != 0 {
				syms = append(syms, s)
			}
		}
		m[kc] = domCodeForKeycode(kc, syms)
	}
	return m
}

func domCodeForKeycode(kc int, syms []uint32) string {
	if len(syms) == 0 {
		return ""
	}
	overlay := true
	for _, s := range syms {
		if s&0xFF000000 != 0x01000000 {
			overlay = false
			break
		}
	}
	if overlay {
		return ""
	}
	if c, ok := xModifierKeysymDOM[syms[0]]; ok {
		return c
	}
	if kc < 8 || kc > 255 {
		return ""
	}
	return evdevDOMCodes[kc-8]
}

var xModifierKeysymDOM = map[uint32]string{
	0xffe1: "ShiftLeft", 0xffe2: "ShiftRight",
	0xffe3: "ControlLeft", 0xffe4: "ControlRight",
	0xffe5: "CapsLock",
	0xffe7: "MetaLeft", 0xffe8: "MetaRight",
	0xffe9: "AltLeft", 0xffea: "AltRight",
	0xffeb: "MetaLeft", 0xffec: "MetaRight",
	0xff7e: "AltLeft",  // Mode_switch (Option)
	0xfe03: "AltRight", // ISO_Level3_Shift (Right Option / AltGr)
	0xffed: "",         // Hyper_L
	0xffee: "",         // Hyper_R
}

var evdevDOMCodes = func() [256]string {
	var t [256]string
	set := func(code int, dom string) { t[code] = dom }
	set(1, "Escape")
	for i, d := range []string{"Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8", "Digit9", "Digit0"} {
		set(2+i, d)
	}
	set(12, "Minus")
	set(13, "Equal")
	set(14, "Backspace")
	set(15, "Tab")
	for i, c := range "QWERTYUIOP" {
		set(16+i, "Key"+string(c))
	}
	set(26, "BracketLeft")
	set(27, "BracketRight")
	set(28, "Enter")
	set(29, "ControlLeft")
	for i, c := range "ASDFGHJKL" {
		set(30+i, "Key"+string(c))
	}
	set(39, "Semicolon")
	set(40, "Quote")
	set(41, "Backquote")
	set(42, "ShiftLeft")
	set(43, "Backslash")
	for i, c := range "ZXCVBNM" {
		set(44+i, "Key"+string(c))
	}
	set(51, "Comma")
	set(52, "Period")
	set(53, "Slash")
	set(54, "ShiftRight")
	set(55, "NumpadMultiply")
	set(56, "AltLeft")
	set(57, "Space")
	set(58, "CapsLock")
	for i := 0; i < 10; i++ {
		set(59+i, "F"+strconv.Itoa(i+1))
	}
	set(69, "NumLock")
	set(70, "ScrollLock")
	set(71, "Numpad7")
	set(72, "Numpad8")
	set(73, "Numpad9")
	set(74, "NumpadSubtract")
	set(75, "Numpad4")
	set(76, "Numpad5")
	set(77, "Numpad6")
	set(78, "NumpadAdd")
	set(79, "Numpad1")
	set(80, "Numpad2")
	set(81, "Numpad3")
	set(82, "Numpad0")
	set(83, "NumpadDecimal")
	set(86, "IntlBackslash")
	set(87, "F11")
	set(88, "F12")
	set(96, "NumpadEnter")
	set(97, "ControlRight")
	set(98, "NumpadDivide")
	set(100, "AltRight")
	set(102, "Home")
	set(103, "ArrowUp")
	set(104, "PageUp")
	set(105, "ArrowLeft")
	set(106, "ArrowRight")
	set(107, "End")
	set(108, "ArrowDown")
	set(109, "PageDown")
	set(110, "Insert")
	set(111, "Delete")
	set(125, "MetaLeft")
	set(126, "MetaRight")
	set(127, "ContextMenu")
	return t
}()

type x11Setup struct {
	root                   uint32
	ridBase, ridMask       uint32
	minKeycode, maxKeycode int
	width, height          int
}

func x11Handshake(conn net.Conn) (x11Setup, error) {
	req := make([]byte, 12)
	req[0] = 'l'
	binary.LittleEndian.PutUint16(req[2:], 11)
	if _, err := conn.Write(req); err != nil {
		return x11Setup{}, err
	}
	head := make([]byte, 8)
	if _, err := readFull(conn, head); err != nil {
		return x11Setup{}, err
	}
	if head[0] != 1 {
		return x11Setup{}, fmt.Errorf("xinput: setup refused (status %d)", head[0])
	}
	extra := make([]byte, int(binary.LittleEndian.Uint16(head[6:]))*4)
	if _, err := readFull(conn, extra); err != nil {
		return x11Setup{}, err
	}
	return parseX11Setup(extra)
}

func parseX11Setup(extra []byte) (x11Setup, error) {
	if len(extra) < 32 {
		return x11Setup{}, fmt.Errorf("xinput: truncated setup reply (%d)", len(extra))
	}
	if extra[20] == 0 {
		return x11Setup{}, fmt.Errorf("xinput: server reports no screens")
	}
	vendorLen := int(binary.LittleEndian.Uint16(extra[16:]))
	screenOff := 32 + align(vendorLen, 4) + 8*int(extra[21])
	if screenOff+40 > len(extra) {
		return x11Setup{}, fmt.Errorf("xinput: setup reply too short for a screen")
	}
	return x11Setup{
		root:       binary.LittleEndian.Uint32(extra[screenOff:]),
		ridBase:    binary.LittleEndian.Uint32(extra[4:]),
		ridMask:    binary.LittleEndian.Uint32(extra[8:]),
		minKeycode: int(extra[26]),
		maxKeycode: int(extra[27]),
		width:      int(binary.LittleEndian.Uint16(extra[screenOff+20:])),
		height:     int(binary.LittleEndian.Uint16(extra[screenOff+22:])),
	}, nil
}
