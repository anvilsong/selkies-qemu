package bridge

import (
	"bytes"
	"encoding/binary"
	"io"
	"net"
	"testing"
	"time"
)

func TestXframeSmallRequestHeader(t *testing.T) {
	client, server := net.Pipe()
	defer server.Close()
	x := &xframeWriter{conn: client, root: 0x4B, depth: 24, gc: 0x200001}

	go func() {
		p := make([]byte, 12)
		binary.LittleEndian.PutUint32(p[0:], x.gc)
		binary.LittleEndian.PutUint32(p[4:], x.root)
		x.request(xReqCreateGC, 0, p)
		client.Close()
	}()

	got, err := io.ReadAll(server)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 4+12 {
		t.Fatalf("CreateGC = %d bytes, want 16", len(got))
	}
	if got[0] != xReqCreateGC || got[1] != 0 {
		t.Fatalf("header = %v", got[:4])
	}
	if binary.LittleEndian.Uint16(got[2:]) != 4 {
		t.Fatalf("length = %d, want 4", binary.LittleEndian.Uint16(got[2:]))
	}
}

func TestXframeBigRequestHeader(t *testing.T) {
	client, server := net.Pipe()
	defer server.Close()
	x := &xframeWriter{conn: client, root: 0x4B, depth: 24, gc: 0x200001, maxReq: 1 << 24}

	frame := make([]byte, 1280*800*4)
	go func() {
		_ = x.PutRect(0, 0, 1280, 800, frame)
		client.Close()
	}()

	head := make([]byte, 8+24)
	readDeadline(server, 2*time.Second)
	if _, err := io.ReadFull(server, head); err != nil {
		t.Fatal(err)
	}
	if head[0] != xReqPutImage || head[1] != 2 || head[2] != 0 || head[3] != 0 {
		t.Fatalf("extended header = %v", head[:8])
	}
	ln := binary.LittleEndian.Uint32(head[4:])
	if want := uint32((28 + len(frame)) / 4); ln != want {
		t.Fatalf("32-bit length = %d, want %d", ln, want)
	}
}

func readDeadline(c net.Conn, d time.Duration) {
	_ = c.SetReadDeadline(time.Now().Add(d))
}

func TestXframeQueryExtensionRequest(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	x := &xframeWriter{conn: client}

	go func() {
		req := make([]byte, 4+4+12)
		if _, err := io.ReadFull(server, req); err != nil {
			return
		}
		if got := binary.LittleEndian.Uint16(req[4:]); got != 12 {
			t.Errorf("namelen = %d, want 12", got)
		}
		if string(req[8:]) != "BIG-REQUESTS" {
			t.Errorf("name = %q", req[8:])
		}
		reply := make([]byte, 32)
		reply[0] = xReply
		reply[8] = 1
		reply[9] = 99
		_, _ = server.Write(reply)
	}()

	major, err := x.queryExtension("BIG-REQUESTS")
	if err != nil {
		t.Fatal(err)
	}
	if major != 99 {
		t.Fatalf("major = %d, want 99", major)
	}
}

func TestXframePutImagePacking(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	x := &xframeWriter{conn: client, root: 0x4B, depth: 24, gc: 0x200001, maxReq: 1 << 24}

	pixels := make([]byte, 1024*1024*4)
	go func() {
		head := make([]byte, 8+20)
		if _, err := io.ReadFull(server, head); err != nil {
			return
		}
		if head[0] != xReqPutImage || head[1] != 2 {
			t.Errorf("PutImage header = %v, want opcode 72 minor 2 (ZPixmap)", head[:4])
		}
		if lp := head[24]; lp != 0 {
			t.Errorf("leftPad = %d, want 0", lp)
		}
		if d := head[25]; d != 24 {
			t.Errorf("depth = %d, want 24", d)
		}
		if head[26] != 0 || head[27] != 0 {
			t.Errorf("pad bytes = %v, want 0 0", head[26:28])
		}
		if binary.LittleEndian.Uint32(head[8:]) != 0x4B || binary.LittleEndian.Uint32(head[12:]) != 0x200001 {
			t.Errorf("drawable/gc = %x/%x", head[8:], head[12:])
		}
		rest := make([]byte, len(pixels)+4)
		if _, err := io.ReadFull(server, rest); err != nil {
			return
		}
		if rest[len(pixels)] != xReqGetInputFocus {
			t.Errorf("sync request = %d, want GetInputFocus", rest[len(pixels)])
		}
		reply := make([]byte, 32)
		reply[0] = xReply
		_, _ = server.Write(reply)
	}()

	if err := x.PutRect(1, 2, 1024, 1024, pixels); err != nil {
		t.Fatal(err)
	}
}

func TestXframePutRectWritesHeaderThenPixels(t *testing.T) {
	client, server := net.Pipe()
	defer server.Close()
	x := &xframeWriter{conn: client, root: 0x4B, depth: 24, gc: 0x200001, maxReq: 1 << 16}

	pixels := make([]byte, 4*3*4)
	go func() {
		_ = x.PutRect(2, 3, 4, 3, pixels)
		client.Close()
	}()

	head := make([]byte, 4+20)
	readDeadline(server, 2*time.Second)
	if _, err := io.ReadFull(server, head); err != nil {
		t.Fatal(err)
	}
	if head[0] != xReqPutImage || head[1] != 2 {
		t.Fatalf("header = %v, want opcode 72 minor 2 (ZPixmap)", head[:4])
	}
	if ln := binary.LittleEndian.Uint16(head[2:]); ln != uint16((4+20+len(pixels))/4) {
		t.Fatalf("length = %d, want %d", ln, (4+20+len(pixels))/4)
	}
	if lp := head[20]; lp != 0 {
		t.Fatalf("leftPad = %d, want 0", lp)
	}
	if d := head[21]; d != 24 {
		t.Fatalf("depth = %d, want 24", d)
	}

	rest := make([]byte, len(pixels)+4)
	if _, err := io.ReadFull(server, rest); err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(rest[:len(pixels)], pixels) {
		t.Fatal("pixel write did not carry framebuffer bytes verbatim")
	}
	if rest[len(pixels)] != xReqGetInputFocus {
		t.Fatalf("sync request = %d, want GetInputFocus", rest[len(pixels)])
	}

	reply := make([]byte, 32)
	reply[0] = xReply
	if _, err := server.Write(reply); err != nil {
		t.Fatal(err)
	}
}

func TestXframePutRectDrainsMappingNotify(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	x := &xframeWriter{conn: client, root: 0x4B, depth: 24, gc: 0x200001, maxReq: 1 << 16}

	pixels := make([]byte, 2*2*4)
	go func() {
		req := make([]byte, 4+20+len(pixels)+4)
		if _, err := io.ReadFull(server, req); err != nil {
			return
		}
		// Inject unsolicited MappingNotify (34), SendEvent|MappingNotify (0x80|34),
		// and a GenericEvent (35) with 4 extra bytes ahead of the GetInputFocus reply.
		ev1 := make([]byte, 32)
		ev1[0] = 34 // MappingNotify
		ev2 := make([]byte, 32)
		ev2[0] = 0x80 | 34 // SendEvent MappingNotify
		ev3 := make([]byte, 36)
		ev3[0] = xGenericEvent
		binary.LittleEndian.PutUint32(ev3[4:], 1) // 1 * 4 = 4 extra bytes
		reply := make([]byte, 32)
		reply[0] = xReply
		_, _ = server.Write(ev1)
		_, _ = server.Write(ev2)
		_, _ = server.Write(ev3)
		_, _ = server.Write(reply)
	}()

	if err := x.PutRect(0, 0, 2, 2, pixels); err != nil {
		t.Fatalf("PutRect failed after unsolicited events: %v", err)
	}
}

func TestXframePutRectReturnsXErrorAfterEvent(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	x := &xframeWriter{conn: client, root: 0x4B, depth: 24, gc: 0x200001, maxReq: 1 << 16}

	pixels := make([]byte, 2*2*4)
	go func() {
		req := make([]byte, 4+20+len(pixels)+4)
		if _, err := io.ReadFull(server, req); err != nil {
			return
		}
		ev := make([]byte, 32)
		ev[0] = 34
		errPkt := make([]byte, 32)
		errPkt[0] = xError
		errPkt[1] = 8 // BadMatch
		errPkt[10] = xReqPutImage
		_, _ = server.Write(ev)
		_, _ = server.Write(errPkt)
	}()

	err := x.PutRect(0, 0, 2, 2, pixels)
	if err == nil {
		t.Fatal("expected X error, got nil")
	}
}
