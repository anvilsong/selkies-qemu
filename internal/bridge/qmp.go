package bridge

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"os"
	"strings"
	"sync"
	"time"
)

const xhciTabletDeviceID = "sq-tab0"

// qmpClient implements the subset of the QEMU Machine Protocol required by the
// D-Bus display bridge: capabilities handshake, fd handover (`getfd` +
// `add_client` for `@dbus-display`), `screendump /dev/null` console refresh
// pumping, and optional xHCI USB tablet hot-add.
//
// QEMU's QMP Unix listener accepts one active client at a time and serves
// queued connections only after the active peer reaches EOF, so the bridge
// closes the previous connection before redialing on reconnect.
type qmpClient struct {
	conn net.Conn
	r    *bufio.Reader
	mu   sync.Mutex
	id   int
}

func qmpDial(path string) (*qmpClient, error) {
	conn, err := net.Dial("unix", path)
	if err != nil {
		return nil, err
	}
	if err := conn.SetDeadline(time.Now().Add(dbusAuthTimeout)); err != nil {
		conn.Close()
		return nil, err
	}
	q := &qmpClient{conn: conn, r: bufio.NewReader(conn)}
	if _, err := q.readLine(); err != nil {
		conn.Close()
		return nil, fmt.Errorf("qmp greeting: %w", err)
	}
	if _, err := q.cmd("qmp_capabilities", nil); err != nil {
		conn.Close()
		return nil, err
	}
	if err := conn.SetDeadline(time.Time{}); err != nil {
		conn.Close()
		return nil, fmt.Errorf("qmp deadline clear: %w", err)
	}
	return q, nil
}

func (q *qmpClient) close() { q.conn.Close() }

func (q *qmpClient) readLine() (map[string]any, error) {
	for {
		line, err := q.r.ReadBytes('\n')
		if err != nil {
			return nil, err
		}
		var m map[string]any
		if err := json.Unmarshal(line, &m); err != nil {
			continue
		}
		if _, isEvent := m["event"]; isEvent {
			continue
		}
		return m, nil
	}
}

// cmd executes one QMP command synchronously and returns its "return" field.
func (q *qmpClient) cmd(execute string, args map[string]any) (any, error) {
	q.mu.Lock()
	defer q.mu.Unlock()
	q.id++
	req := map[string]any{"execute": execute, "id": q.id}
	if args != nil {
		req["arguments"] = args
	}
	if err := json.NewEncoder(q.conn).Encode(req); err != nil {
		return nil, err
	}
	for {
		m, err := q.readLine()
		if err != nil {
			return nil, err
		}
		if id, _ := m["id"].(float64); int(id) != q.id {
			continue
		}
		if e, ok := m["error"].(map[string]any); ok {
			return nil, fmt.Errorf("qmp %s: %v", execute, e["desc"])
		}
		return m["return"], nil
	}
}

// send fires one QMP command without waiting for its reply. Used by the 60 Hz
// screendump pump so a slow screendump never stalls the pump ticker.
func (q *qmpClient) send(execute string, args map[string]any) error {
	q.mu.Lock()
	defer q.mu.Unlock()
	req := map[string]any{"execute": execute}
	if args != nil {
		req["arguments"] = args
	}
	return json.NewEncoder(q.conn).Encode(req)
}

func tabletAlreadyPresent(err error) bool {
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "already exist") ||
		strings.Contains(msg, "duplicate") ||
		strings.Contains(msg, "conflict")
}

// ensureXhciTablet hot-adds a usb-tablet on xhci.0 if one with xhciTabletDeviceID
// is not already present. Useful for guests (such as macOS on QEMU) where an
// anonymous default-bus usb-tablet can intermittently enumerate dead while
// devices on xhci.0 bind reliably.
//
// Uses structured QMP device_add (rather than HMP) so duplicate-ID errors arrive
// as proper QMP error objects. Failures are logged and non-fatal.
func ensureXhciTablet(q *qmpClient, log *slog.Logger) {
	var err error
	for attempt := 1; attempt <= 3; attempt++ {
		_, err = q.cmd("device_add", map[string]any{
			"driver": "usb-tablet",
			"bus":    "xhci.0",
			"id":     xhciTabletDeviceID,
		})
		if err == nil {
			log.Info("hot-added xhci usb-tablet", "id", xhciTabletDeviceID, "bus", "xhci.0")
			return
		}
		if tabletAlreadyPresent(err) {
			return
		}
		if attempt < 3 && strings.Contains(strings.ToLower(err.Error()), "timeout") {
			time.Sleep(3 * time.Second)
			continue
		}
		break
	}
	log.Warn("xhci usb-tablet heal failed — pointer input may not bind on this boot", "err", err)
}

// getfd transfers one file descriptor to QEMU via SCM_RIGHTS for a subsequent
// add_client call.
func (q *qmpClient) getfd(name string, file *os.File) error {
	q.mu.Lock()
	defer q.mu.Unlock()
	req := []byte(fmt.Sprintf(`{"execute":"getfd","arguments":{"fdname":%q}}`+"\n", name))
	u, ok := q.conn.(*net.UnixConn)
	if !ok {
		return errors.New("qmp connection is not a unix socket")
	}
	oob := unixRights(file.Fd())
	if _, _, err := u.WriteMsgUnix(req, oob, nil); err != nil {
		return err
	}
	for {
		m, err := q.readLine()
		if err != nil {
			return err
		}
		if _, isEvent := m["event"]; isEvent {
			continue
		}
		if e, ok := m["error"].(map[string]any); ok {
			return fmt.Errorf("qmp getfd: %v", e["desc"])
		}
		return nil
	}
}

// addDBusDisplay asks QEMU to attach the fd handed over under name as a p2p
// D-Bus display connection.
func (q *qmpClient) addDBusDisplay(name string) error {
	_, err := q.cmd("add_client", map[string]any{"protocol": "@dbus-display", "fdname": name})
	return err
}

// pumpScreendump triggers one console surface materialization. Passing
// "/dev/null" discards the dump bytes while forcing QEMU's display device to
// flush guest damage immediately (overcoming the 30 ms console timer floor).
func (q *qmpClient) pumpScreendump(filename string) error {
	return q.send("screendump", map[string]any{"filename": filename})
}
