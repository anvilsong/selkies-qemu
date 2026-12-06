package bridge

import (
	"bytes"
	"errors"
	"io"
	"strings"
	"testing"
	"time"
)

func TestCountEstablished(t *testing.T) {
	table := `  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1 0000000000000000 100 0 0 10 0
   1: 0B001BAC:1F90 01001BAC:A4F2 01 00000000:00000000 00:00000000 00000000     0        0 2 1 0000000000000000 20 4 30 10 -1
   2: 0B001BAC:1F90 01001BAC:A4F4 01 00000000:00000000 00:00000000 00:00000000     0        0 3 1 0000000000000000 20 4 30 10 -1
   3: 0B001BAC:1F90 01001BAC:A4F6 06 00000000:00000000 00:00000000 00:00000000     0        0 0 3 0000000000000000
   4: 0B001BAC:9A12 01001BAC:1F90 01 00000000:00000000 00:00000000 00:00000000     0        0 4 1 0000000000000000 20 4 30 10 -1
`
	if n := countEstablished([]byte(table), 8080); n != 2 {
		t.Errorf("established on :8080 = %d, want 2", n)
	}
	if n := countEstablished([]byte(table), 22); n != 0 {
		t.Errorf("established on :22 = %d, want 0", n)
	}
}

func TestTCPPeerCounterCaches(t *testing.T) {
	reads := 0
	now := time.Unix(0, 0)
	c := &tcpPeerCounter{
		port: 8080,
		ttl:  500 * time.Millisecond,
		now:  func() time.Time { return now },
		read: func(p string) ([]byte, error) {
			reads++
			if strings.HasSuffix(p, "tcp6") {
				return nil, errors.New("no ipv6")
			}
			return []byte("0: 0100007F:1F90 0100007F:0001 01 x\n"), nil
		},
	}
	if c.Count() != 1 || c.Count() != 1 || reads != 2 {
		t.Fatalf("count/reads = %d/%d, want 1 and one scan of both tables", c.Count(), reads)
	}
	now = now.Add(time.Second)
	c.Count()
	if reads != 4 {
		t.Errorf("reads after ttl = %d, want 4", reads)
	}
}

func TestPumpPCMFrameAlignment(t *testing.T) {
	q := make(chan []byte, 16)
	src := &chunkReader{chunks: [][]byte{{1, 2, 3}, {4, 5, 6, 7, 8}, {9, 10, 11, 12, 13}}}
	if err := pumpPCM(src, q); err != nil {
		t.Fatal(err)
	}
	var got []byte
	for c := range q {
		if len(c)%pcmFrameBytes != 0 {
			t.Errorf("chunk of %d bytes is not frame-aligned", len(c))
		}
		got = append(got, c...)
	}
	if !bytes.Equal(got, []byte{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12}) {
		t.Errorf("forwarded %v; trailing partial frame must be held back", got)
	}
}

type chunkReader struct{ chunks [][]byte }

func (r *chunkReader) Read(p []byte) (int, error) {
	if len(r.chunks) == 0 {
		return 0, io.EOF
	}
	n := copy(p, r.chunks[0])
	r.chunks = r.chunks[1:]
	return n, nil
}

func TestEnqueueDropOldest(t *testing.T) {
	q := make(chan []byte, 2)
	for i := byte(1); i <= 4; i++ {
		enqueueDropOldest(q, []byte{i})
	}
	if a, b := <-q, <-q; a[0] != 3 || b[0] != 4 {
		t.Errorf("queue = %v %v, want 3 and 4", a, b)
	}
}

func TestPacatArgs(t *testing.T) {
	got := strings.Join(pacatArgs(), " ")
	for _, want := range []string{
		"--playback", "--raw", "--format=s16le", "--rate=48000", "--channels=2",
		"--device=" + pulseSinkName, "--client-name=sq-audio",
	} {
		if !strings.Contains(got, want) {
			t.Errorf("pacat args %q lack %q", got, want)
		}
	}
}
