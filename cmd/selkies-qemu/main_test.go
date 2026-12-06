package main

import (
	"bytes"
	"net"
	"strconv"
	"strings"
	"testing"
)

func TestCLIVersion(t *testing.T) {
	var out, errOut bytes.Buffer
	code := run([]string{"-version"}, func(string) string { return "" }, &out, &errOut)
	if code != 0 || !strings.Contains(out.String(), "selkies-qemu") {
		t.Fatalf("code=%d out=%q err=%q", code, out.String(), errOut.String())
	}
}

func TestCLIHealthcheck(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()

	_, portStr, _ := net.SplitHostPort(ln.Addr().String())
	port, _ := strconv.Atoi(portStr)

	var out, errOut bytes.Buffer
	code := run([]string{"-healthcheck"}, func(k string) string {
		if k == "SELKIES_PORT" {
			return portStr
		}
		return ""
	}, &out, &errOut)
	if code != 0 {
		t.Fatalf("healthcheck against open port returned %d, want 0", code)
	}

	ln.Close()
	code = run([]string{"-healthcheck", "-port", strconv.Itoa(port)}, func(string) string { return "" }, &out, &errOut)
	if code == 0 {
		t.Fatalf("healthcheck against closed port returned 0, want non-zero")
	}
}

func TestCLIBadConfigExits2(t *testing.T) {
	var out, errOut bytes.Buffer
	code := run(nil, func(string) string { return "" }, &out, &errOut)
	if code != 2 || !strings.Contains(errOut.String(), "QMP_SOCKET") {
		t.Fatalf("code=%d stderr=%q, want exit 2 mentioning QMP_SOCKET", code, errOut.String())
	}
}
