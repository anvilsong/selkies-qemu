package bridge

import (
	"bytes"
	"crypto/sha1"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"
)

// TestDBusMarshalGolden pins the exact wire bytes of a three-field method
// call validated against GLib's decoder (g_dbus_message_new_from_blob) and
// live QEMU D-Bus display servers.
func TestDBusMarshalGolden(t *testing.T) {
	d := &dbusConn{}
	msg, err := d.marshal(dbusTypeMethodCall, 9, []dbusHeaderField{
		{dbusFieldPath, 'o', "/org/qemu/Display1/VM"},
		{dbusFieldInterface, 's', "org.freedesktop.DBus.Introspectable"},
		{dbusFieldMember, 's', "Introspect"},
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	want := "6c010001000000000900000063000000" +
		"01016f00150000002f6f72672f71656d752f446973706c6179312f564d000000" +
		"02017300230000006f72672e667265656465736b746f702e444275732e496e7472" +
		"6f737065637461626c650000000000" +
		"030173000a000000496e74726f7370656374000000000000"
	raw, derr := hex.DecodeString(want)
	if derr != nil {
		t.Fatalf("hex decode: %v", derr)
	}
	if !bytes.Equal(msg, raw) {
		for i := 0; i < len(msg) && i < len(raw); i++ {
			if msg[i] != raw[i] {
				t.Fatalf("first diff at byte %d: msg=%02x raw=%02x\nmsg  %x\nwant %x", i, msg[i], raw[i], msg, raw)
			}
		}
		t.Fatalf("marshal mismatch: msglen=%d rawlen=%d\n got %x\nwant %s", len(msg), len(raw), msg, want)
	}
	if got := msg[12:16]; got[0] != 0x63 || got[1] != 0 || got[2] != 0 || got[3] != 0 {
		t.Fatalf("fields length = %x, want 63 00 00 00", got)
	}
}

func TestDBusRoundTrip(t *testing.T) {
	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	defer pair[0].Close()
	defer pair[1].Close()

	a, err := unixConnFromFile(pair[0])
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	b, err := unixConnFromFile(pair[1])
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	w := &dbusConn{c: a}
	fields := []dbusHeaderField{
		{dbusFieldPath, 'o', "/org/qemu/Display1/Console_0"},
		{dbusFieldInterface, 's', "org.qemu.Display1.Keyboard"},
		{dbusFieldMember, 's', "Press"},
		{dbusFieldSignature, 'g', "u"},
		{6, 's', ""}, // empty DESTINATION as GLib sends on p2p
	}
	var body bytes.Buffer
	encBasic(&body, 'u', uint32(0x153), 0)
	msg, err := w.marshal(dbusTypeMethodCall, 77, fields, body.Bytes())
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := a.WriteMsgUnix(msg, nil, nil); err != nil {
		t.Fatal(err)
	}

	r := &dbusConn{c: b}
	m, err := r.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	if m.typ != dbusTypeMethodCall || m.serial != 77 {
		t.Fatalf("type/serial = %d/%d", m.typ, m.serial)
	}
	if m.path != "/org/qemu/Display1/Console_0" || m.iface != "org.qemu.Display1.Keyboard" || m.member != "Press" || m.signature != "u" {
		t.Fatalf("fields = %+v", m)
	}
	if len(m.body) != 4 || m.body[0] != 0x53 {
		t.Fatalf("body = %x, want 53 01 00 00", m.body)
	}
}

func TestDBusReplyRoundTrip(t *testing.T) {
	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	defer pair[0].Close()
	defer pair[1].Close()
	a, _ := unixConnFromFile(pair[0])
	defer a.Close()
	b, _ := unixConnFromFile(pair[1])
	defer b.Close()

	w := &dbusConn{c: a}
	if err := w.replyMethodReturn(42, "a{sv}", []byte{0, 0, 0, 0}); err != nil {
		t.Fatal(err)
	}
	r := &dbusConn{c: b}
	m, err := r.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	if m.typ != dbusTypeMethodReturn || m.replySerial != 42 || m.signature != "a{sv}" {
		t.Fatalf("reply = %+v", m)
	}
	if len(m.body) != 4 {
		t.Fatalf("body len = %d", len(m.body))
	}
}

func TestDBusHeaderElementAlignment(t *testing.T) {
	var fb bytes.Buffer
	encHeaderElement(&fb, 1, 'o', "/x")
	encHeaderElement(&fb, 8, 'g', "u")
	if fb.Len() != 23 {
		t.Fatalf("elements buffer = %d, want 23", fb.Len())
	}
	msg, err := (&dbusConn{}).marshal(dbusTypeMethodCall, 1, []dbusHeaderField{
		{dbusFieldPath, 'o', "/x"},
		{dbusFieldSignature, 'g', "u"},
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if got := msg[12:16]; got[0] != 23 {
		t.Fatalf("fields length = %x, want 17", got)
	}
	if len(msg) != 40 {
		t.Fatalf("message = %d bytes, want 40", len(msg))
	}
}

func authTestPair(t *testing.T) (client, server *net.UnixConn) {
	t.Helper()
	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	client, err = unixConnFromFile(pair[0])
	if err != nil {
		t.Fatal(err)
	}
	pair[0].Close()
	server, err = unixConnFromFile(pair[1])
	if err != nil {
		t.Fatal(err)
	}
	pair[1].Close()
	t.Cleanup(func() { client.Close() })
	return client, server
}

func readAuthLine(t *testing.T, c *net.UnixConn) []byte {
	t.Helper()
	var line []byte
	one := make([]byte, 1)
	for len(line) < 512 {
		n, _, _, _, err := c.ReadMsgUnix(one, nil)
		if err != nil || n == 0 {
			t.Fatalf("readAuthLine: %v (after %q)", err, line)
		}
		if one[0] == '\n' {
			return bytes.TrimSuffix(line, []byte{'\r'})
		}
		line = append(line, one[0])
	}
	t.Fatalf("auth line overlong: %q", line)
	return nil
}

func readAuthByte(t *testing.T, c *net.UnixConn) byte {
	t.Helper()
	one := make([]byte, 1)
	if n, _, _, _, err := c.ReadMsgUnix(one, nil); err != nil || n != 1 {
		t.Fatalf("readAuthByte: %v", err)
	}
	return one[0]
}

func writeAuth(t *testing.T, c *net.UnixConn, b []byte) {
	t.Helper()
	if _, _, err := c.WriteMsgUnix(b, nil, nil); err != nil {
		t.Fatalf("writeAuth: %v", err)
	}
}

func uidHex(t *testing.T) string {
	t.Helper()
	return hex.EncodeToString([]byte(strconv.Itoa(os.Getuid())))
}

func TestDBusAuthExternalLineBytes(t *testing.T) {
	client, server := authTestPair(t)
	go func() {
		defer server.Close()
		if b := readAuthByte(t, server); b != 0 {
			t.Errorf("first auth byte = %q, want NUL", b)
			return
		}
		if l := readAuthLine(t, server); string(l) != "AUTH EXTERNAL "+uidHex(t) {
			t.Errorf("EXTERNAL line = %q, want %q", l, "AUTH EXTERNAL "+uidHex(t))
			return
		}
		writeAuth(t, server, []byte("OK 0123456789abcdef0123456789abcdef\r\n"))
		if l := readAuthLine(t, server); string(l) != "NEGOTIATE_UNIX_FD" {
			t.Errorf("NEGOTIATE line = %q", l)
			return
		}
		writeAuth(t, server, []byte("AGREE_UNIX_FD\r\n"))
		if l := readAuthLine(t, server); string(l) != "BEGIN" {
			t.Errorf("BEGIN line = %q", l)
			return
		}
	}()
	if _, err := dbusConnect(client, true, ""); err != nil {
		t.Fatalf("dbusConnect: %v", err)
	}
}

func TestDBusAuthCookieSHA1(t *testing.T) {
	dir := t.TempDir()
	const serverChallenge = "sErvErandCHal1nge"
	const cookieID = 7
	const cookie = "49faddfc2328096e93bfe0c6ac3eed3f825cc1b2efd1bfa484e73628d76c1ad0"
	if err := os.WriteFile(filepath.Join(dir, cookieAuthContext),
		[]byte(fmt.Sprintf("%d %d %s\n", cookieID, 1700000000, cookie)), 0o600); err != nil {
		t.Fatal(err)
	}

	client, server := authTestPair(t)
	go func() {
		defer server.Close()
		if b := readAuthByte(t, server); b != 0 {
			t.Errorf("first auth byte = %q, want NUL", b)
			return
		}
		if l := readAuthLine(t, server); string(l) != "AUTH EXTERNAL "+uidHex(t) {
			t.Errorf("EXTERNAL line = %q", l)
			return
		}
		writeAuth(t, server, []byte("REJECTED EXTERNAL DBUS_COOKIE_SHA1\r\n"))
		if l := readAuthLine(t, server); string(l) != "AUTH DBUS_COOKIE_SHA1 "+uidHex(t) {
			t.Errorf("SHA1 initiate line = %q", l)
			return
		}
		chal := cookieAuthContext + " " + strconv.Itoa(cookieID) + " " + serverChallenge
		writeAuth(t, server, []byte("DATA "+hex.EncodeToString([]byte(chal))+"\r\n"))

		proof := readAuthLine(t, server)
		raw, err := hex.DecodeString(strings.TrimPrefix(string(proof), "DATA "))
		if err != nil {
			t.Errorf("proof decode: %v", err)
			return
		}
		parts := strings.Split(string(raw), " ")
		if len(parts) != 2 {
			t.Errorf("proof payload = %q, want \"<challenge> <sha1 hex>\"", raw)
			return
		}
		if len(parts[0]) != 16 {
			t.Errorf("client challenge = %q, want 16 chars", parts[0])
		}
		sum := sha1.Sum([]byte(serverChallenge + ":" + parts[0] + ":" + cookie))
		if parts[1] != hex.EncodeToString(sum[:]) {
			t.Errorf("proof sha1 = %q, want %q", parts[1], hex.EncodeToString(sum[:]))
			return
		}
		writeAuth(t, server, []byte("OK 0123456789abcdef0123456789abcdef\r\n"))
		if l := readAuthLine(t, server); string(l) != "NEGOTIATE_UNIX_FD" {
			t.Errorf("NEGOTIATE line = %q", l)
			return
		}
		writeAuth(t, server, []byte("AGREE_UNIX_FD\r\n"))
		if l := readAuthLine(t, server); string(l) != "BEGIN" {
			t.Errorf("BEGIN line = %q", l)
			return
		}
	}()

	conn, err := dbusConnect(client, true, dir)
	if err != nil {
		t.Fatalf("dbusConnect: %v", err)
	}
	if conn.c != client {
		t.Fatalf("conn wraps wrong socket: %+v", conn)
	}
}

func TestDBusAuthDeadlineErrors(t *testing.T) {
	old := dbusAuthTimeout
	dbusAuthTimeout = 150 * time.Millisecond
	defer func() { dbusAuthTimeout = old }()

	client, server := authTestPair(t)
	go func() {
		defer server.Close()
		if b := readAuthByte(t, server); b != 0 {
			return
		}
		_ = readAuthLine(t, server)
		one := make([]byte, 1)
		_, _, _, _, _ = server.ReadMsgUnix(one, nil)
	}()

	start := time.Now()
	_, err := dbusConnect(client, false, "")
	if err == nil {
		t.Fatal("dbusConnect succeeded against a silent server")
	}
	elapsed := time.Since(start)
	var nerr net.Error
	if !errors.As(err, &nerr) || !nerr.Timeout() {
		t.Fatalf("err = %v, want a net timeout", err)
	}
	if elapsed > 2*time.Second {
		t.Fatalf("deadline not enforced: handshake took %v (timeout %v)", elapsed, dbusAuthTimeout)
	}
}

func TestKeyringCookieLookup(t *testing.T) {
	oldWait, oldPoll := dbusKeyringWait, dbusKeyringPoll
	dbusKeyringWait = 120 * time.Millisecond
	dbusKeyringPoll = 20 * time.Millisecond
	defer func() { dbusKeyringWait, dbusKeyringPoll = oldWait, oldPoll }()

	dir := t.TempDir()
	data := "3 1700000000 aaa\n" +
		"not a cookie line with too many fields\n" +
		"9 1700000000 zzz\n" +
		"5 1700000100 49faddfc2328096e93bfe0c6ac3eed3f825cc1b2efd1bfa484e73628d76c1ad0\n"
	if err := os.WriteFile(filepath.Join(dir, cookieAuthContext), []byte(data), 0o600); err != nil {
		t.Fatal(err)
	}
	cookie, err := keyringCookie(dir, cookieAuthContext, 5)
	if err != nil {
		t.Fatal(err)
	}
	if cookie != "49faddfc2328096e93bfe0c6ac3eed3f825cc1b2efd1bfa484e73628d76c1ad0" {
		t.Fatalf("cookie = %q", cookie)
	}
	if _, err := keyringCookie(dir, cookieAuthContext, 42); err == nil ||
		!strings.Contains(err.Error(), "not shared") {
		t.Fatalf("missing id err = %v, want the not-shared hint", err)
	}
	if _, err := keyringCookie(filepath.Join(dir, "absent"), cookieAuthContext, 5); err == nil ||
		!errors.Is(err, os.ErrNotExist) || !strings.Contains(err.Error(), "not shared") {
		t.Fatalf("missing keyring err = %v, want os.ErrNotExist with not-shared hint", err)
	}
}

func TestKeyringCookieRetriesUntilFileAppears(t *testing.T) {
	oldWait, oldPoll := dbusKeyringWait, dbusKeyringPoll
	dbusKeyringWait = time.Second
	dbusKeyringPoll = 20 * time.Millisecond
	defer func() { dbusKeyringWait, dbusKeyringPoll = oldWait, oldPoll }()

	keyringDir := filepath.Join(t.TempDir(), "dbus-keyrings")
	const want = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

	errCh := make(chan error, 1)
	go func() {
		time.Sleep(80 * time.Millisecond)
		if err := os.MkdirAll(keyringDir, 0o700); err != nil {
			errCh <- err
			return
		}
		errCh <- os.WriteFile(
			filepath.Join(keyringDir, cookieAuthContext),
			[]byte("11 1700000200 "+want+"\n"),
			0o600,
		)
	}()

	got, err := keyringCookie(keyringDir, cookieAuthContext, 11)
	if werr := <-errCh; werr != nil {
		t.Fatalf("delayed keyring write: %v", werr)
	}
	if err != nil {
		t.Fatalf("keyringCookie failed on delayed file: %v", err)
	}
	if got != want {
		t.Fatalf("cookie = %q, want %q", got, want)
	}
}

func TestDBusReadBufferPinnedAcrossMessages(t *testing.T) {
	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	defer pair[0].Close()
	defer pair[1].Close()

	a, err := unixConnFromFile(pair[0])
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	b, err := unixConnFromFile(pair[1])
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	w := &dbusConn{c: a}
	for _, serial := range []uint32{11, 22} {
		msg, err := w.marshal(dbusTypeMethodCall, serial, []dbusHeaderField{
			{dbusFieldPath, 'o', "/org/qemu/Display1/Console_0"},
			{dbusFieldInterface, 's', "org.qemu.Display1.Keyboard"},
			{dbusFieldMember, 's', "Press"},
			{dbusFieldSignature, 'g', "u"},
		}, []byte{byte(serial), 1, 0, 0})
		if err != nil {
			t.Fatal(err)
		}
		if _, _, err := a.WriteMsgUnix(msg, nil, nil); err != nil {
			t.Fatal(err)
		}
	}

	r := &dbusConn{c: b}
	for _, want := range []uint32{11, 22} {
		m, err := r.readMessage()
		if err != nil {
			t.Fatal(err)
		}
		if m.serial != want || len(m.body) != 4 || m.body[0] != byte(want) {
			t.Fatalf("message = serial %d body %x, want serial %d body[0]=%d", m.serial, m.body, want, want)
		}
	}
	if len(r.buf) != 0 {
		t.Fatalf("accumulation buffer holds %d unparsed bytes after both messages", len(r.buf))
	}
	if r.rbuf == nil || cap(r.rbuf) != 1<<20 {
		t.Fatalf("read chunk not pinned as a 1MiB buffer: cap=%d", cap(r.rbuf))
	}
	if r.oob == nil || cap(r.oob) != 64 {
		t.Fatalf("oob buffer not pinned: cap=%d", cap(r.oob))
	}
}

func TestEncodeGetAllInterfacesReply(t *testing.T) {
	if got := encodeGetAllInterfacesReply(nil); !bytes.Equal(got, []byte{0, 0, 0, 0}) {
		t.Fatalf("empty reply = %x, want 00000000", got)
	}
	body := encodeGetAllInterfacesReply([]string{"org.qemu.Display1.Listener.Unix.Map"})
	// 4B outer len (64) + 4B struct align pad + 64B dict entry = 72 bytes.
	if len(body) != 72 {
		t.Fatalf("body len = %d, want 72", len(body))
	}
	if outerLen := binary.LittleEndian.Uint32(body[0:4]); outerLen != 64 {
		t.Fatalf("outer dict len = %d, want 64", outerLen)
	}
	if !bytes.Equal(body[4:8], []byte{0, 0, 0, 0}) {
		t.Fatalf("struct align pad = %x, want 00000000", body[4:8])
	}
	key, next, ok := parseDBusString(body, 8)
	if !ok || key != "Interfaces" {
		t.Fatalf("key = %q (ok=%v), want Interfaces", key, ok)
	}
	if body[next] != 2 || string(body[next+1:next+3]) != "as" || body[next+3] != 0 {
		t.Fatalf("variant sig = %x, want 02 61 73 00", body[next:next+4])
	}
	arrOff := align(next+4, 4)
	if arrLen := binary.LittleEndian.Uint32(body[arrOff : arrOff+4]); arrLen != 40 {
		t.Fatalf("as byte len = %d, want 40", arrLen)
	}
	elem, _, ok := parseDBusString(body, arrOff+4)
	if !ok || elem != "org.qemu.Display1.Listener.Unix.Map" {
		t.Fatalf("elem = %q (ok=%v)", elem, ok)
	}
}

func TestDBusReadMessageReceivesUnixFDs(t *testing.T) {
	pair, err := socketPair()
	if err != nil {
		t.Fatal(err)
	}
	defer pair[0].Close()
	defer pair[1].Close()

	a, err := unixConnFromFile(pair[0])
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	b, err := unixConnFromFile(pair[1])
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	f, err := os.CreateTemp(t.TempDir(), "scanout-*")
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if _, err := f.Write([]byte("hello-shm")); err != nil {
		t.Fatal(err)
	}

	w := &dbusConn{c: a}
	if err := w.call("/org/qemu/Display1/Listener", "org.qemu.Display1.Listener.Unix.Map", "ScanoutMap",
		"huuuuu", []any{uint32(0), uint32(0), uint32(1), uint32(1), uint32(4), uint32(pixmanX8R8G8B8)}, int(f.Fd())); err != nil {
		t.Fatal(err)
	}

	r := &dbusConn{c: b}
	m, err := r.readMessage()
	if err != nil {
		t.Fatal(err)
	}
	defer closeFDs(m.fds)
	if m.member != "ScanoutMap" || m.unixFds != 1 || len(m.fds) != 1 {
		t.Fatalf("msg = member:%q unixFds:%d fds:%v", m.member, m.unixFds, m.fds)
	}
	var st syscall.Stat_t
	if err := syscall.Fstat(m.fds[0], &st); err != nil || st.Size != 9 {
		t.Fatalf("received fd stat = size:%d err:%v, want size 9", st.Size, err)
	}
}
