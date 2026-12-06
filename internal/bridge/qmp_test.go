package bridge

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"os"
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
		if args["driver"] != "usb-tablet" || args["bus"] != "xhci.0" || args["port"] != "4" || args["id"] != xhciTabletDeviceID {
			t.Fatalf("device_add args = %v, want driver=usb-tablet bus=xhci.0 port=4 id=%s", args, xhciTabletDeviceID)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("device_add never received")
	}
}

func startFakeQMPServer(t *testing.T, handler func(execute string, args map[string]any) (any, string)) string {
	t.Helper()
	// Use a short directory under /tmp so Darwin's 104-byte sun_path limit is
	// never exceeded by long test names in t.TempDir().
	dir, err := os.MkdirTemp("/tmp", "sq-qmp-*")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := dir + "/qmp.sock"
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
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
			if req.Execute == "qmp_capabilities" {
				fmt.Fprintf(c, `{"return":{},"id":%d}`+"\n", req.ID)
				continue
			}
			ret, errDesc := handler(req.Execute, req.Arguments)
			var resp map[string]any
			if errDesc != "" {
				resp = map[string]any{"error": map[string]any{"class": "GenericError", "desc": errDesc}, "id": req.ID}
			} else {
				resp = map[string]any{"return": ret, "id": req.ID}
			}
			b, _ := json.Marshal(resp)
			fmt.Fprintf(c, "%s\n", b)
		}
	}()
	return path
}

func TestEnsureXhciTabletSkipsWhenMacTab0Present(t *testing.T) {
	deviceAddCalled := make(chan map[string]any, 1)
	path := startFakeQMPServer(t, func(execute string, args map[string]any) (any, string) {
		switch execute {
		case "qom-list":
			if args["path"] == "/machine/peripheral" {
				return []map[string]any{
					{"name": "xhci", "type": "child<qemu-xhci>"},
					{"name": "mac-tab0", "type": "child<usb-tablet>"},
				}, ""
			}
		case "qom-get":
			if args["path"] == "/machine/peripheral/mac-tab0" && args["property"] == "parent_bus" {
				return "/machine/peripheral/xhci/xhci.0", ""
			}
		case "device_add":
			deviceAddCalled <- args
		}
		return map[string]any{}, ""
	})

	q, err := qmpDial(path)
	if err != nil {
		t.Fatal(err)
	}
	defer q.close()

	ensureXhciTablet(q, slog.New(slog.NewTextHandler(io.Discard, nil)))
	select {
	case args := <-deviceAddCalled:
		t.Fatalf("unexpected device_add when mac-tab0 already on xhci.0: %v", args)
	default:
	}
}

func TestEnsureXhciTabletAddsWhenTabletOnDifferentBus(t *testing.T) {
	deviceAddCalled := make(chan map[string]any, 1)
	path := startFakeQMPServer(t, func(execute string, args map[string]any) (any, string) {
		switch execute {
		case "qom-list":
			if args["path"] == "/machine/peripheral" {
				return []map[string]any{
					{"name": "legacy-tab", "type": "child<usb-tablet>"},
				}, ""
			}
		case "qom-get":
			if args["path"] == "/machine/peripheral/legacy-tab" && args["property"] == "parent_bus" {
				return "/machine/peripheral/ehci/usb.0", ""
			}
		case "device_add":
			deviceAddCalled <- args
		}
		return map[string]any{}, ""
	})

	q, err := qmpDial(path)
	if err != nil {
		t.Fatal(err)
	}
	defer q.close()

	ensureXhciTablet(q, slog.New(slog.NewTextHandler(io.Discard, nil)))
	select {
	case args := <-deviceAddCalled:
		if args["driver"] != "usb-tablet" || args["bus"] != "xhci.0" || args["port"] != "4" || args["id"] != xhciTabletDeviceID {
			t.Fatalf("device_add args = %v", args)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("expected device_add when existing tablet is on non-xhci bus")
	}
}
