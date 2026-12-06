package bridge

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"testing"
	"time"
)

func TestTabletAlreadyPresent(t *testing.T) {
	present := []string{
		"Device 'sq-tab0' already exists",
		"device with id sq-tab0 already exists",
		"Duplicate ID 'sq-tab0' for device",
		"Property 'id' can't be set: conflicts with device sq-tab0",
		"qom: Duplicate device id sq-tab0",
	}
	absent := []string{
		"Bus 'xhci.0' not found",
		"Device 'usb-tablet' not found",
		"GenericError",
		"",
	}
	for _, msg := range present {
		if !tabletAlreadyPresent(errors.New(msg)) {
			t.Errorf("expected present: %q", msg)
		}
	}
	for _, msg := range absent {
		if tabletAlreadyPresent(fmt.Errorf("%s", msg)) {
			t.Errorf("expected absent: %q", msg)
		}
	}
}

func TestQMPDialHandshake(t *testing.T) {
	dir := t.TempDir()
	path := dir + "/qmp.sock"
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		fmt.Fprintf(c, `{"QMP":{"version":{"qemu":{"major":9,"minor":2,"micro":0}},"capabilities":[]}}`+"\n")
		dec := json.NewDecoder(c)
		for {
			var m map[string]json.RawMessage
			if err := dec.Decode(&m); err != nil {
				return
			}
			var id int
			_ = json.Unmarshal(m["id"], &id)
			fmt.Fprintf(c, `{"return":{},"id":%d}`+"\n", id)
		}
	}()

	done := make(chan *qmpClient, 1)
	go func() {
		q, err := qmpDial(path)
		if err == nil {
			done <- q
		}
	}()
	select {
	case q := <-done:
		q.close()
	case <-time.After(5 * time.Second):
		t.Fatal("qmpDial hung")
	}
}

func TestEnsureXhciTabletCommand(t *testing.T) {
	dir := t.TempDir()
	path := dir + "/qmp.sock"
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()

	gotArgs := make(chan map[string]any, 1)
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		fmt.Fprintf(c, `{"QMP":{"version":{"qemu":{"major":9,"minor":2,"micro":0}},"capabilities":[]}}`+"\n")
		dec := json.NewDecoder(c)
		for {
			var req struct {
				Execute   string         `json:"execute"`
				ID        int            `json:"id"`
				Arguments map[string]any `json:"arguments"`
			}
			if err := dec.Decode(&req); err != nil {
				return
			}
			if req.Execute == "device_add" {
				gotArgs <- req.Arguments
			}
			fmt.Fprintf(c, `{"return":{},"id":%d}`+"\n", req.ID)
		}
	}()

	q, err := qmpDial(path)
	if err != nil {
		t.Fatal(err)
	}
	defer q.close()

	ensureXhciTablet(q, slog.New(slog.NewTextHandler(io.Discard, nil)))
	select {
	case args := <-gotArgs:
		if args["driver"] != "usb-tablet" || args["bus"] != "xhci.0" || args["id"] != xhciTabletDeviceID {
			t.Fatalf("device_add args = %v", args)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("device_add never received")
	}
}
