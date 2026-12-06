package bridge

import (
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"strconv"
	"strings"
)

// Minimal zero-CGO X11 client for writing framebuffer rectangles into Xvfb:
// connection setup, BIG-REQUESTS negotiation, CreateGC, and ZPixmap PutImage.
//
// Uses BIG-REQUESTS PutImage rather than MIT-SHM to stay pure Go without
// unsafe.Pointer shmat round-trips. Writing the pinned header and pixel slice
// as two socket writes avoids per-frame header+pixel copies at 60 Hz.

const (
	xReqCreateGC      = 55
	xReqGetInputFocus = 43
	xReqQueryExt      = 98
	xReqPutImage      = 72
	xReply            = 1
	xError            = 0
	xGenericEvent     = 35
)

type xframeWriter struct {
	conn     net.Conn
	root     uint32
	depth    byte
	gc       uint32
	maxReq   int // bytes; updated by BIG-REQUESTS
	bigMajor byte

	// putHead is a pinned PutImage header+fields buffer reused across calls
	// (PutRect runs on a single flusher goroutine guarded by xmu).
	putHead [8 + 20]byte
}

// getInputFocusReq is an immutable 4-byte GetInputFocus sync request appended
// after PutImage pixels to confirm the X server consumed the frame.
var getInputFocusReq = [4]byte{xReqGetInputFocus, 0, 1, 0}

// xframeConnect dials an X display Unix socket (":99" -> /tmp/.X11-unix/X99),
// enables BIG-REQUESTS if supported, and creates a root graphics context.
func xframeConnect(display string) (*xframeWriter, error) {
	num := strings.TrimPrefix(display, ":")
	num = strings.SplitN(num, ".", 2)[0]
	if _, err := strconv.Atoi(num); err != nil {
		return nil, fmt.Errorf("xframe: bad display %q", display)
	}
	conn, err := net.Dial("unix", "/tmp/.X11-unix/X"+num)
	if err != nil {
		return nil, fmt.Errorf("xframe dial: %w", err)
	}
	x := &xframeWriter{conn: conn, maxReq: 1 << 16}
	if err := x.setup(); err != nil {
		conn.Close()
		return nil, err
	}
	major, err := x.queryExtension("BIG-REQUESTS")
	if err != nil {
		conn.Close()
		return nil, err
	}
	if major != 0 {
		x.bigMajor = major
		if n, err := x.enableBigRequests(); err == nil && n > 0 {
			x.maxReq = n
		}
	}
	if err := x.createGC(); err != nil {
		conn.Close()
		return nil, err
	}
	return x, nil
}

func (x *xframeWriter) write(b []byte) error {
	for len(b) > 0 {
		n, err := x.conn.Write(b)
		if err != nil {
			return err
		}
		b = b[n:]
	}
	return nil
}

func (x *xframeWriter) setup() error {
	req := make([]byte, 12)
	req[0] = 'l'
	binary.LittleEndian.PutUint16(req[2:], 11)
	binary.LittleEndian.PutUint16(req[4:], 0)
	if err := x.write(req); err != nil {
		return err
	}
	head := make([]byte, 8)
	if _, err := readFull(x.conn, head); err != nil {
		return err
	}
	if head[0] != 1 {
		return fmt.Errorf("xframe: setup refused (status %d)", head[0])
	}
	extraLen := int(binary.LittleEndian.Uint16(head[6:])) * 4
	extra := make([]byte, extraLen)
	if _, err := readFull(x.conn, extra); err != nil {
		return err
	}
	if extraLen < 32 {
		return fmt.Errorf("xframe: truncated setup reply (%d)", extraLen)
	}
	ridBase := binary.LittleEndian.Uint32(extra[4:])
	ridMask := binary.LittleEndian.Uint32(extra[8:])
	vendorLen := int(binary.LittleEndian.Uint16(extra[16:]))
	numFormats := int(extra[21])
	if extra[20] == 0 {
		return fmt.Errorf("xframe: server reports no screens")
	}
	screenOff := 32 + align(vendorLen, 4) + 8*numFormats
	if screenOff+40 > extraLen {
		return fmt.Errorf("xframe: setup reply too short for a screen (%d < %d)", extraLen, screenOff+40)
	}
	x.root = binary.LittleEndian.Uint32(extra[screenOff:])
	x.depth = extra[screenOff+38]
	x.gc = (ridBase + 0x00100000) & (ridBase | ridMask)
	if x.gc == 0 {
		x.gc = ridBase + 1
	}
	return nil
}

func (x *xframeWriter) request(opcode, minor byte, payload []byte) {
	ln := (4 + len(payload)) / 4
	if ln <= 0xffff {
		buf := make([]byte, 4, 4+len(payload))
		buf[0] = opcode
		buf[1] = minor
		binary.LittleEndian.PutUint16(buf[2:], uint16(ln))
		buf = append(buf, payload...)
		_ = x.write(buf)
		return
	}
	full := make([]byte, 0, 8+len(payload))
	full = append(full, opcode, minor, 0, 0)
	var wide [4]byte
	binary.LittleEndian.PutUint32(wide[:], uint32(ln+1))
	full = append(full, wide[:]...)
	full = append(full, payload...)
	_ = x.write(full)
}

// readReply reads the next X11 reply packet, draining any unsolicited
// non-error event packets (such as MappingNotify, type 34) emitted by the
// server while a request was in flight.
func (x *xframeWriter) readReply(context string) ([32]byte, error) {
	var reply [32]byte
	for {
		if _, err := readFull(x.conn, reply[:]); err != nil {
			return reply, err
		}
		pktType := reply[0] & 0x7f
		if pktType == xError {
			return reply, fmt.Errorf("xframe: X error in %s (code %d, major %d, minor %d, bad value %#x)",
				context, reply[1], reply[10], binary.LittleEndian.Uint16(reply[8:]), binary.LittleEndian.Uint32(reply[4:]))
		}
		if pktType == xReply {
			if extra := int64(binary.LittleEndian.Uint32(reply[4:])) * 4; extra > 0 {
				if _, err := io.CopyN(io.Discard, x.conn, extra); err != nil {
					return reply, err
				}
			}
			return reply, nil
		}
		// Unsolicited event (e.g. MappingNotify = 34). Standard events are
		// exactly 32 bytes; GenericEvent (35) carries an extra payload length.
		if pktType == xGenericEvent {
			if extra := int64(binary.LittleEndian.Uint32(reply[4:])) * 4; extra > 0 {
				if _, err := io.CopyN(io.Discard, x.conn, extra); err != nil {
					return reply, err
				}
			}
		}
	}
}

func (x *xframeWriter) readOne(context string) error {
	_, err := x.readReply(context)
	return err
}

func (x *xframeWriter) createGC() error {
	p := make([]byte, 12)
	binary.LittleEndian.PutUint32(p[0:], x.gc)
	binary.LittleEndian.PutUint32(p[4:], x.root)
	binary.LittleEndian.PutUint32(p[8:], 0)
	x.request(xReqCreateGC, 0, p)
	return nil
}

func (x *xframeWriter) queryExtension(name string) (byte, error) {
	p := make([]byte, 4+align(len(name), 4))
	binary.LittleEndian.PutUint16(p[0:], uint16(len(name)))
	copy(p[4:], name)
	x.request(xReqQueryExt, 0, p)
	reply, err := x.readReply("QueryExtension")
	if err != nil {
		return 0, err
	}
	if reply[8] == 0 {
		return 0, nil
	}
	return reply[9], nil
}

func (x *xframeWriter) enableBigRequests() (int, error) {
	x.request(x.bigMajor, 0, nil)
	reply, err := x.readReply("BIG-REQUESTS Enable")
	if err != nil {
		return 0, err
	}
	n := int(binary.LittleEndian.Uint32(reply[8:]))
	if n <= 0 {
		return 0, nil
	}
	return n * 4, nil
}

// PutRect writes one 32 bpp little-endian XRGB ZPixmap rectangle to the root
// window in a single PutImage (using BIG-REQUESTS when needed) followed by a
// GetInputFocus sync round-trip.
func (x *xframeWriter) PutRect(rx, ry, rw, rh int, pixels []byte) error {
	row := rw * 4
	dataLen := row * rh
	if len(pixels) < dataLen {
		return fmt.Errorf("xframe: short pixel buffer (%d < %d)", len(pixels), dataLen)
	}
	if 24+dataLen > x.maxReq {
		return fmt.Errorf("xframe: frame of %d bytes exceeds max request %d", 24+dataLen, x.maxReq)
	}
	ln := (4 + 20 + dataLen) / 4
	head := x.putHead[:]
	if ln <= 0xffff {
		head = head[:4+20]
		head[0] = xReqPutImage
		head[1] = 2 // ZPixmap
		binary.LittleEndian.PutUint16(head[2:], uint16(ln))
	} else {
		head = head[:8+20]
		head[0] = xReqPutImage
		head[1] = 2 // ZPixmap
		head[2], head[3] = 0, 0
		binary.LittleEndian.PutUint32(head[4:], uint32(ln+1))
	}
	f := head[len(head)-20:]
	binary.LittleEndian.PutUint32(f[0:], x.root)
	binary.LittleEndian.PutUint32(f[4:], x.gc)
	binary.LittleEndian.PutUint16(f[8:], uint16(rw))
	binary.LittleEndian.PutUint16(f[10:], uint16(rh))
	binary.LittleEndian.PutUint16(f[12:], uint16(rx))
	binary.LittleEndian.PutUint16(f[14:], uint16(ry))
	f[16] = 0       // leftPad (CARD8)
	f[17] = x.depth // depth (CARD8)
	f[18], f[19] = 0, 0
	if err := x.write(head); err != nil {
		return err
	}
	if err := x.write(pixels[:dataLen]); err != nil {
		return err
	}
	if err := x.write(getInputFocusReq[:]); err != nil {
		return err
	}
	return x.readOne("PutImage")
}

func (x *xframeWriter) Close() {
	if x.conn != nil {
		x.conn.Close()
	}
}

func readFull(c net.Conn, b []byte) (int, error) {
	n := 0
	for n < len(b) {
		m, err := c.Read(b[n:])
		if err != nil {
			return n, err
		}
		n += m
	}
	return n, nil
}
