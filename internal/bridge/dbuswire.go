package bridge

import (
	"bytes"
	"crypto/rand"
	"crypto/sha1"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// Minimal zero-CGO peer-to-peer D-Bus wire client for QEMU's `-display dbus`
// export. Implements only the subset needed for display capture and input:
// SASL auth (EXTERNAL with automatic DBUS_COOKIE_SHA1 fallback for peers across
// PID namespaces), NEGOTIATE_UNIX_FD + SCM_RIGHTS fd passing, method calls
// (including NO_REPLY_EXPECTED fire-and-forget input), and incoming method
// calls (Scanout, Update, GetAll).
//
// Framing is validated byte-for-byte against GLib's decoder
// (g_dbus_message_new_from_blob) and live QEMU D-Bus displays.

const (
	dbusTypeMethodCall   = 1
	dbusTypeMethodReturn = 2
	dbusTypeError        = 3
	dbusFieldPath        = 1
	dbusFieldInterface   = 2
	dbusFieldMember      = 3
	dbusFieldErrorName   = 4
	dbusFieldReplySerial = 5
	dbusFieldSignature   = 8
	dbusFieldUnixFds     = 9

	// cookieAuthContext is the keyring context hardcoded by GLib's auth server
	// (gdbusauthmechanismsha1.c).
	cookieAuthContext = "org_gtk_gdbus_general"
)

// dbusAuthTimeout bounds one connection's entire connect+auth handshake
// (QMP greeting included, via qmpDial). A GDBus auth server blocks indefinitely
// on an incomplete auth line, so a bounded deadline ensures a wedged handshake
// errors out into the reconnect loop.
var (
	dbusAuthTimeout = 15 * time.Second
	dbusKeyringWait = 2 * time.Second
	dbusKeyringPoll = 100 * time.Millisecond
)

// dbusHeaderField is one (code, variant value) pair.
type dbusHeaderField struct {
	code  byte
	sig   byte // 'o','s','g','u','t'
	value any
}

type dbusMessage struct {
	typ         byte
	serial      uint32
	replySerial uint32
	unixFds     uint32
	path        string
	iface       string
	member      string
	signature   string
	body        []byte
	fds         []int
}

// dbusConn is one authenticated p2p D-Bus connection over a Unix socket.
// rbuf and oob are pinned scratch buffers reused across reads so the 60 Hz
// frame path stays allocation-free.
type dbusConn struct {
	c      *net.UnixConn
	serial uint32
	buf    []byte // partial message accumulation (parsed from the front)
	rbuf   []byte // pinned 1 MiB read chunk
	oob    []byte // pinned ancillary-data buffer
	fds    []int  // FIFO queue of SCM_RIGHTS fds received ahead of parsed messages
}

// close closes the underlying socket and any queued unconsumed SCM_RIGHTS fds.
func (d *dbusConn) close() {
	if d == nil {
		return
	}
	if d.c != nil {
		_ = d.c.Close()
	}
	if len(d.fds) > 0 {
		closeFDs(d.fds)
		d.fds = nil
	}
}

// dbusConnect runs the client half of the SASL handshake. fds negotiates
// Unix fd passing (required before RegisterListener can attach a socket fd).
// keyringDir overrides the DBUS_COOKIE_SHA1 keyring directory (empty resolves
// via G_DBUS_COOKIE_SHA1_KEYRING_DIR then $HOME/.dbus-keyrings).
//
// Auth lines are read byte-wise: the auth reply and the first D-Bus message
// can arrive in one TCP/Unix segment, so a buffered reader would swallow bytes
// past the CRLF.
func dbusConnect(c *net.UnixConn, fds bool, keyringDir string) (*dbusConn, error) {
	if err := c.SetDeadline(time.Now().Add(dbusAuthTimeout)); err != nil {
		return nil, fmt.Errorf("dbus auth deadline: %w", err)
	}
	if err := dbusAuth(c, keyringDir); err != nil {
		return nil, err
	}
	if fds {
		if _, _, err := c.WriteMsgUnix([]byte("NEGOTIATE_UNIX_FD\r\n"), nil, nil); err != nil {
			return nil, fmt.Errorf("dbus fd negotiate: %w", err)
		}
		if err := authExpectLine(c, "AGREE_UNIX_FD"); err != nil {
			return nil, err
		}
	}
	if _, _, err := c.WriteMsgUnix([]byte("BEGIN\r\n"), nil, nil); err != nil {
		return nil, fmt.Errorf("dbus begin: %w", err)
	}
	if err := c.SetDeadline(time.Time{}); err != nil {
		return nil, fmt.Errorf("dbus auth deadline clear: %w", err)
	}
	return &dbusConn{c: c}, nil
}

// dbusAuth runs the SASL mechanism exchange.
//
// EXTERNAL is tried first. GLib >= 2.84 rejects EXTERNAL for peers outside its
// own PID namespace (SO_PEERCRED yields pid 0 -> linux_ucred_check_valid fails
// -> REJECTED), which is the standard sidecar-container topology. On REJECTED,
// dbusAuth falls through to DBUS_COOKIE_SHA1 using the shared keyring volume.
func dbusAuth(c *net.UnixConn, keyringDir string) error {
	uidHex := []byte(hex.EncodeToString([]byte(strconv.Itoa(os.Getuid()))))
	write := func(b []byte) error {
		_, _, err := c.WriteMsgUnix(b, nil, nil)
		return err
	}

	// EXTERNAL: NUL, mechanism, hex(decimal uid), CRLF. The leading NUL opens
	// the auth stream and must be sent exactly once per connection; CRLF is
	// required by GDBus's line reader.
	line := append([]byte("AUTH EXTERNAL "), uidHex...)
	line = append(line, '\r', '\n')
	if err := write(append([]byte{0}, line...)); err != nil {
		return fmt.Errorf("dbus auth: %w", err)
	}
	resp, err := authReadLine(c)
	if err != nil {
		return err
	}
	switch {
	case bytes.HasPrefix(resp, []byte("OK ")):
		return nil
	case bytes.HasPrefix(resp, []byte("REJECTED")):
		// EXTERNAL unavailable for this peer — fall back to DBUS_COOKIE_SHA1.
	default:
		return fmt.Errorf("dbus auth refused: %q", resp)
	}

	// DBUS_COOKIE_SHA1 exchange:
	//   C: AUTH DBUS_COOKIE_SHA1 <hex(decimal uid)>
	//   S: DATA <hex("<context> <cookie id> <server challenge>")>
	//   C: DATA <hex("<client challenge> <sha1 hex>")>
	//      sha1 = SHA1(server_challenge ":" client_challenge ":" cookie_hex)
	//   S: OK <guid>
	line = append([]byte("AUTH DBUS_COOKIE_SHA1 "), uidHex...)
	line = append(line, '\r', '\n')
	if err := write(line); err != nil {
		return fmt.Errorf("dbus cookie auth: %w", err)
	}
	resp, err = authReadLine(c)
	if err != nil {
		return err
	}
	if !bytes.HasPrefix(resp, []byte("DATA ")) {
		return fmt.Errorf("dbus cookie auth: expected DATA, got %q", resp)
	}
	context, cookieID, serverChallenge, err := parseCookieChallenge(resp)
	if err != nil {
		return err
	}
	cookie, err := keyringCookie(keyringDir, context, cookieID)
	if err != nil {
		return err
	}
	clientChallenge, err := randomChallenge(16)
	if err != nil {
		return err
	}
	sum := sha1.Sum([]byte(serverChallenge + ":" + clientChallenge + ":" + cookie))
	proof := clientChallenge + " " + hex.EncodeToString(sum[:])
	line = append([]byte("DATA "), hex.EncodeToString([]byte(proof))...)
	line = append(line, '\r', '\n')
	if err := write(line); err != nil {
		return fmt.Errorf("dbus cookie proof: %w", err)
	}
	resp, err = authReadLine(c)
	if err != nil {
		return err
	}
	if !bytes.HasPrefix(resp, []byte("OK ")) {
		return fmt.Errorf("dbus cookie auth refused: %q", resp)
	}
	return nil
}

// parseCookieChallenge decodes the hex DATA payload from the server:
// "<context> <cookie id> <server challenge>".
func parseCookieChallenge(line []byte) (context string, cookieID int, serverChallenge string, err error) {
	raw, err := hex.DecodeString(strings.TrimSpace(string(line[len("DATA "):])))
	if err != nil {
		return "", 0, "", fmt.Errorf("dbus cookie challenge decode: %w", err)
	}
	parts := strings.Split(string(raw), " ")
	if len(parts) != 3 {
		return "", 0, "", fmt.Errorf("dbus cookie challenge malformed: %q", raw)
	}
	cookieID, err = strconv.Atoi(parts[1])
	if err != nil {
		return "", 0, "", fmt.Errorf("dbus cookie id %q: %w", parts[1], err)
	}
	return parts[0], cookieID, parts[2], nil
}

// keyringCookie reads a cookie entry from GLib's keyring file:
// "<id> <unix timestamp> <cookie hex>". Directory resolution mirrors GLib:
// explicit dir, then G_DBUS_COOKIE_SHA1_KEYRING_DIR, then $HOME/.dbus-keyrings.
func keyringCookie(dir, context string, cookieID int) (string, error) {
	if dir == "" {
		dir = os.Getenv("G_DBUS_COOKIE_SHA1_KEYRING_DIR")
	}
	if dir == "" {
		home, err := os.UserHomeDir()
		if err != nil {
			return "", fmt.Errorf("dbus keyring: no directory and no home: %w", err)
		}
		dir = filepath.Join(home, ".dbus-keyrings")
	}
	path := filepath.Join(dir, context)
	deadline := time.Now().Add(dbusKeyringWait)
	for {
		cookie, err := readKeyringCookie(path, cookieID)
		if err == nil {
			return cookie, nil
		}
		if !errors.Is(err, errCookieNotFound) && !errors.Is(err, os.ErrNotExist) {
			return "", err
		}
		if time.Now().After(deadline) {
			if errors.Is(err, os.ErrNotExist) {
				return "", fmt.Errorf("dbus keyring %s: not found after %v (keyring not shared with the QEMU server?): %w", path, dbusKeyringWait, err)
			}
			return "", fmt.Errorf("dbus keyring %s: cookie id %d not found after %v (keyring not shared with the QEMU server?)", path, cookieID, dbusKeyringWait)
		}
		time.Sleep(dbusKeyringPoll)
	}
}

var errCookieNotFound = errors.New("cookie id not in keyring")

func readKeyringCookie(path string, cookieID int) (string, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return "", fmt.Errorf("dbus keyring %s: %w", path, err)
	}
	for _, ln := range strings.Split(string(data), "\n") {
		f := strings.Fields(ln)
		if len(f) != 3 {
			continue
		}
		if n, err := strconv.Atoi(f[0]); err == nil && n == cookieID {
			return f[2], nil
		}
	}
	return "", errCookieNotFound
}

// randomChallenge returns an n-character alphanumeric client challenge.
func randomChallenge(n int) (string, error) {
	const alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
	buf := make([]byte, n)
	if _, err := rand.Read(buf); err != nil {
		return "", fmt.Errorf("dbus cookie challenge: %w", err)
	}
	for i := range buf {
		buf[i] = alphabet[int(buf[i])%len(alphabet)]
	}
	return string(buf), nil
}

// authReadLine reads one CRLF-terminated auth line byte-wise and returns it
// without the line terminator.
func authReadLine(c *net.UnixConn) ([]byte, error) {
	line := make([]byte, 0, 64)
	one := make([]byte, 1)
	for len(line) < 512 {
		n, _, _, _, err := c.ReadMsgUnix(one, nil)
		if err != nil {
			return nil, fmt.Errorf("dbus auth response: %w", err)
		}
		if n == 0 {
			return nil, fmt.Errorf("dbus auth response: EOF")
		}
		if one[0] == '\n' {
			break
		}
		line = append(line, one[0])
	}
	return bytes.TrimSuffix(line, []byte{'\r'}), nil
}

func authExpectLine(c *net.UnixConn, want string) error {
	line, err := authReadLine(c)
	if err != nil {
		return err
	}
	if !bytes.HasPrefix(line, []byte(want)) {
		return fmt.Errorf("dbus auth refused: %q", line)
	}
	return nil
}

// align rounds n up to a multiple of a (power of two).
func align(n, a int) int { return (n + a - 1) &^ (a - 1) }

func dbusTypeAlign(sig byte) int {
	switch sig {
	case 'y', 'g':
		return 1
	case 'u', 'i', 's', 'o', 'b', 'h':
		return 4
	case 't':
		return 8
	default:
		return 1
	}
}

// encBasic appends one basic D-Bus value at absolute wire offset off, padding
// before the value according to its alignment.
func encBasic(b *bytes.Buffer, sig byte, v any, off int) {
	b.Write(make([]byte, align(off+b.Len(), dbusTypeAlign(sig))-(off+b.Len())))
	var tmp [8]byte
	switch sig {
	case 'y':
		b.WriteByte(v.(byte))
	case 'u', 'h':
		binary.LittleEndian.PutUint32(tmp[:4], v.(uint32))
		b.Write(tmp[:4])
	case 'i':
		binary.LittleEndian.PutUint32(tmp[:4], uint32(int32(v.(int))))
		b.Write(tmp[:4])
	case 't':
		binary.LittleEndian.PutUint64(tmp[:], v.(uint64))
		b.Write(tmp[:])
	case 'b':
		if v.(bool) {
			binary.LittleEndian.PutUint32(tmp[:4], 1)
		}
		b.Write(tmp[:4])
	case 's', 'o':
		s := v.(string)
		binary.LittleEndian.PutUint32(tmp[:4], uint32(len(s)))
		b.Write(tmp[:4])
		b.WriteString(s)
		b.WriteByte(0)
	case 'g':
		s := v.(string)
		b.WriteByte(byte(len(s)))
		b.WriteString(s)
		b.WriteByte(0)
	}
}

// encHeaderElement appends one header-fields array element: code byte, variant
// signature ('g' value: len, sig, NUL), then aligned value. Element starts are
// 8-byte aligned inside the array; padding after the final element is excluded
// from the declared array length.
func encHeaderElement(fields *bytes.Buffer, code byte, sig byte, v any) {
	fields.Write(make([]byte, align(fields.Len(), 8)-fields.Len()))
	var e bytes.Buffer
	encBasic(&e, 'y', code, 0)
	e.WriteByte(1) // variant signature length
	e.WriteByte(sig)
	e.WriteByte(0) // NUL-terminated variant signature
	encBasic(&e, sig, v, 3+1)
	fields.Write(e.Bytes())
}

// marshal serializes one little-endian D-Bus message.
func (d *dbusConn) marshal(typ byte, serial uint32, fields []dbusHeaderField, body []byte) ([]byte, error) {
	sort.SliceStable(fields, func(i, j int) bool { return fields[i].code < fields[j].code })
	var fb bytes.Buffer
	for _, f := range fields {
		encHeaderElement(&fb, f.code, f.sig, f.value)
	}
	hdr := append(fb.Bytes(), make([]byte, align(16+fb.Len(), 8)-(16+fb.Len()))...)
	out := make([]byte, 16)
	out[0] = 'l'
	out[1] = typ
	out[2] = 0
	out[3] = 1
	binary.LittleEndian.PutUint32(out[4:], uint32(len(body)))
	binary.LittleEndian.PutUint32(out[8:], serial)
	binary.LittleEndian.PutUint32(out[12:], uint32(fb.Len()))
	out = append(out, hdr...)
	return append(out, body...), nil
}

// call sends a method call. If fd >= 0, attaches the fd via SCM_RIGHTS as
// handle 0 in the message body.
func (d *dbusConn) call(path, iface, member, sig string, args []any, fd int) error {
	d.serial++
	fields := []dbusHeaderField{
		{dbusFieldPath, 'o', path},
		{dbusFieldInterface, 's', iface},
		{dbusFieldMember, 's', member},
	}
	var body bytes.Buffer
	for i, a := range args {
		encBasic(&body, sig[i], a, body.Len())
	}
	if sig != "" {
		fields = append(fields, dbusHeaderField{dbusFieldSignature, 'g', sig})
	}
	if fd >= 0 {
		fields = append(fields, dbusHeaderField{dbusFieldUnixFds, 'u', uint32(1)})
	}
	msg, err := d.marshal(dbusTypeMethodCall, d.serial, fields, body.Bytes())
	if err != nil {
		return err
	}
	var oob []byte
	if fd >= 0 {
		oob = unixRights(uintptr(fd))
	}
	_, _, err = d.c.WriteMsgUnix(msg, oob, nil)
	return err
}

// callNoReply sends a method call with the NO_REPLY_EXPECTED flag set so the
// peer never allocates or queues a reply. Input events use this to prevent
// unread reply accumulation inside QEMU's main loop.
func (d *dbusConn) callNoReply(path, iface, member, sig string, args []any) error {
	d.serial++
	fields := []dbusHeaderField{
		{dbusFieldPath, 'o', path},
		{dbusFieldInterface, 's', iface},
		{dbusFieldMember, 's', member},
	}
	var body bytes.Buffer
	for i, a := range args {
		encBasic(&body, sig[i], a, body.Len())
	}
	if sig != "" {
		fields = append(fields, dbusHeaderField{dbusFieldSignature, 'g', sig})
	}
	msg, err := d.marshal(dbusTypeMethodCall, d.serial, fields, body.Bytes())
	if err != nil {
		return err
	}
	msg[2] = 1 // flags: NO_REPLY_EXPECTED
	_, _, err = d.c.WriteMsgUnix(msg, nil, nil)
	return err
}

// replyMethodReturn answers an incoming method call (e.g. empty a{sv} for GetAll).
func (d *dbusConn) replyMethodReturn(replyTo uint32, sig string, body []byte) error {
	d.serial++
	fields := []dbusHeaderField{{dbusFieldReplySerial, 'u', replyTo}}
	if sig != "" {
		fields = append(fields, dbusHeaderField{dbusFieldSignature, 'g', sig})
	}
	msg, err := d.marshal(dbusTypeMethodReturn, d.serial, fields, body)
	if err != nil {
		return err
	}
	_, _, err = d.c.WriteMsgUnix(msg, nil, nil)
	return err
}

// replyError answers an incoming method call with a D-Bus ERROR message.
func (d *dbusConn) replyError(replyTo uint32, errName, errMsg string) error {
	d.serial++
	var body bytes.Buffer
	encBasic(&body, 's', errMsg, 0)
	fields := []dbusHeaderField{
		{dbusFieldErrorName, 's', errName},
		{dbusFieldReplySerial, 'u', replyTo},
		{dbusFieldSignature, 'g', "s"},
	}
	msg, err := d.marshal(dbusTypeError, d.serial, fields, body.Bytes())
	if err != nil {
		return err
	}
	_, _, err = d.c.WriteMsgUnix(msg, nil, nil)
	return err
}

// encodeVariantStringArray encodes a D-Bus variant `v` wrapping `as` (array of
// strings) starting at offset 0 (8-byte aligned body start).
func encodeVariantStringArray(ifaces []string) []byte {
	var b bytes.Buffer
	// Variant signature 'g' = "as": len(2), 'a', 's', NUL -> 4 bytes.
	b.WriteByte(2)
	b.WriteString("as")
	b.WriteByte(0)
	var arr bytes.Buffer
	for _, s := range ifaces {
		encBasic(&arr, 's', s, arr.Len())
	}
	encBasic(&b, 'u', uint32(arr.Len()), b.Len())
	b.Write(arr.Bytes())
	return b.Bytes()
}

// encodeGetAllInterfacesReply encodes a D-Bus `a{sv}` body containing the
// single entry `{"Interfaces": <as ifaces>}` (or an empty `a{sv}` when ifaces
// is empty), aligned to D-Bus little-endian wire rules.
func encodeGetAllInterfacesReply(ifaces []string) []byte {
	if len(ifaces) == 0 {
		return []byte{0, 0, 0, 0}
	}
	var entry bytes.Buffer
	// Dict entry {sv} begins at absolute offset 8 (8-byte aligned).
	encBasic(&entry, 's', "Interfaces", 0)
	// Variant signature "as": len(2), "as", NUL.
	entry.WriteByte(2)
	entry.WriteString("as")
	entry.WriteByte(0)
	// Align 'as' array length to 4 bytes relative to entry start (8-byte aligned).
	if pad := align(entry.Len(), 4) - entry.Len(); pad > 0 {
		entry.Write(make([]byte, pad))
	}
	var arr bytes.Buffer
	for _, s := range ifaces {
		encBasic(&arr, 's', s, arr.Len())
	}
	var tmp [4]byte
	binary.LittleEndian.PutUint32(tmp[:], uint32(arr.Len()))
	entry.Write(tmp[:])
	entry.Write(arr.Bytes())

	// Outer a{sv}: uint32 byte length of dict entries, 4 bytes padding to align
	// the first {sv} struct to offset 8, followed by entry bytes.
	out := make([]byte, 8+entry.Len())
	binary.LittleEndian.PutUint32(out[0:4], uint32(entry.Len()))
	copy(out[8:], entry.Bytes())
	return out
}

// parseDBusString decodes one little-endian D-Bus string starting at aligned off.
func parseDBusString(body []byte, off int) (string, int, bool) {
	off = align(off, 4)
	if off+4 > len(body) {
		return "", off, false
	}
	n := int(binary.LittleEndian.Uint32(body[off:]))
	if n < 0 || off+4+n+1 > len(body) {
		return "", off, false
	}
	return string(body[off+4 : off+4+n]), off + 4 + n + 1, true
}

// readMessage reads one complete D-Bus message, attaching any SCM_RIGHTS fds
// declared by its UNIX_FDS header field to m.fds.
func (d *dbusConn) readMessage() (*dbusMessage, error) {
	for {
		if len(d.buf) >= 16 {
			hlen := int(binary.LittleEndian.Uint32(d.buf[12:]))
			blen := int(binary.LittleEndian.Uint32(d.buf[4:]))
			total := align(16+hlen, 8) + blen
			if len(d.buf) >= total {
				raw := d.buf[:total]
				d.buf = d.buf[total:]
				m, err := parseMessage(raw)
				if err != nil {
					return nil, err
				}
				if m.unixFds > 0 && len(d.fds) > 0 {
					take := int(m.unixFds)
					if take > len(d.fds) {
						take = len(d.fds)
					}
					m.fds = append([]int(nil), d.fds[:take]...)
					d.fds = d.fds[take:]
				}
				return m, nil
			}
		}
		chunk := d.rbuf
		if chunk == nil {
			chunk = make([]byte, 1<<20)
			d.rbuf = chunk
			d.oob = make([]byte, 64)
		}
		n, oobn, _, _, err := d.c.ReadMsgUnix(chunk, d.oob)
		if err != nil {
			return nil, err
		}
		if oobn > 0 {
			d.fds = append(d.fds, parseUnixRights(d.oob[:oobn])...)
		}
		d.buf = append(d.buf, chunk[:n]...)
	}
}

func parseMessage(raw []byte) (*dbusMessage, error) {
	m := &dbusMessage{typ: raw[1]}
	hlen := int(binary.LittleEndian.Uint32(raw[12:]))
	blen := int(binary.LittleEndian.Uint32(raw[4:]))
	m.serial = binary.LittleEndian.Uint32(raw[8:])
	end := 16 + hlen
	off := 16
	for off < end {
		code := raw[off]
		off++
		glen := int(raw[off])
		off++
		vsig := raw[off : off+glen]
		off += glen
		off++ // variant signature NUL
		off = align(off, dbusTypeAlign(vsig[0]))
		switch vsig[0] {
		case 's', 'o':
			n := int(binary.LittleEndian.Uint32(raw[off:]))
			s := string(raw[off+4 : off+4+n])
			off += 4 + n + 1
			switch code {
			case dbusFieldPath:
				m.path = s
			case dbusFieldInterface:
				m.iface = s
			case dbusFieldMember:
				m.member = s
			case dbusFieldSignature:
				m.signature = s
			}
		case 'g':
			n := int(raw[off])
			off++
			s := string(raw[off : off+n])
			off += n + 1
			if code == dbusFieldSignature {
				m.signature = s
			}
		case 'u':
			v := binary.LittleEndian.Uint32(raw[off:])
			off += 4
			switch code {
			case dbusFieldReplySerial:
				m.replySerial = v
			case dbusFieldUnixFds:
				m.unixFds = v
			}
		case 't':
			off += 8
		}
		off = align(off, 8)
	}
	m.body = raw[align(16+hlen, 8) : align(16+hlen, 8)+blen]
	return m, nil
}

// unixRights builds one SCM_RIGHTS control message carrying fd.
func unixRights(fd uintptr) []byte {
	return syscall.UnixRights(int(fd))
}

// parseUnixRights extracts all file descriptors from an ancillary control message.
func parseUnixRights(oob []byte) []int {
	cmsgs, err := syscall.ParseSocketControlMessage(oob)
	if err != nil {
		return nil
	}
	var out []int
	for _, m := range cmsgs {
		fds, err := syscall.ParseUnixRights(&m)
		if err != nil {
			continue
		}
		out = append(out, fds...)
	}
	return out
}

// closeFDs closes every valid fd in fds.
func closeFDs(fds []int) {
	for _, fd := range fds {
		if fd >= 0 {
			_ = syscall.Close(fd)
		}
	}
}
