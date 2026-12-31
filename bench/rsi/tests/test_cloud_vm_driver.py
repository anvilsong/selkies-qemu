"""Stdlib-only unit tests for bench/rsi/cloud_vm_driver.py."""

from __future__ import annotations

import contextlib
import http.server
import io
import json
import os
import sys
import tempfile
import threading
import unittest
from typing import Any, Dict, List, Optional, Tuple

RSI_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if RSI_DIR not in sys.path:
    sys.path.insert(0, RSI_DIR)

import cloud_vm_driver as bp  # noqa: E402


class _MockCloudVMState:
    def __init__(self, expected_key: str = "bp_test_secret_1234567890") -> None:
        self.expected_key = expected_key
        self.lock = threading.Lock()
        self.requests: List[Tuple[str, str, Optional[str], Any]] = []
        self.poll_count = 0
        self.polls_before_running = 2
        self.terminal_status: Optional[str] = None
        self.availability_status = 200
        self.availability_body: Dict[str, Any] = {
            "screenshot": {"available": True},
            "input": {"available": True},
            "windows": {"available": True},
        }
        self.wait_met = True
        self.monitor_status = 200
        self.delete_failures_remaining = 0
        self.echo_secret_on_error = False
        self.exec_status = 200
        self.vm_id = "11111111-2222-4333-8444-555555555555"

    def record(self, method: str, path: str, auth: Optional[str], body: Any) -> None:
        with self.lock:
            self.requests.append((method, path, auth, body))


def _make_handler(state: _MockCloudVMState):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send_json(self, code: int, payload: Optional[Dict[str, Any]]) -> None:
            raw = b"" if payload is None else json.dumps(payload).encode("utf-8")
            self.send_response(code)
            if payload is not None:
                self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            if raw:
                self.wfile.write(raw)

        def _read_json(self) -> Any:
            length = int(self.headers.get("Content-Length") or "0")
            if length <= 0:
                return None
            return json.loads(self.rfile.read(length).decode("utf-8"))

        def _check_auth(self) -> bool:
            auth = self.headers.get("Authorization")
            if auth != f"Bearer {state.expected_key}":
                self._send_json(401, {"error": "invalid_api_key", "message": "bad key"})
                return False
            return True

        def do_POST(self) -> None:  # noqa: N802
            body = self._read_json()
            state.record("POST", self.path, self.headers.get("Authorization"), body)
            if not self._check_auth():
                return
            if self.path == "/v1/vms":
                if state.echo_secret_on_error:
                    self._send_json(
                        500,
                        {"error": "boom", "detail": f"leaked {state.expected_key}"},
                    )
                    return
                # Verify strict remote VM API CreateBody schema keys
                bad_keys = set(body or {}) - bp.CREATE_BODY_KEYS
                if bad_keys:
                    self._send_json(400, {"error": "unknown_keys", "keys": sorted(bad_keys)})
                    return
                self._send_json(
                    201,
                    {
                        "id": state.vm_id,
                        "name": body.get("name"),
                        "os": body.get("os"),
                        "status": "provisioning",
                    },
                )
                return
            if self.path == f"/v1/vms/{state.vm_id}/wait":
                self._send_json(
                    200,
                    {
                        "met": state.wait_met,
                        "state": "running",
                        "guest_ready": state.wait_met,
                        "desktop_ready": state.wait_met,
                    },
                )
                return
            if self.path == f"/v1/vms/{state.vm_id}/monitor/ticket":
                if state.monitor_status != 200:
                    self._send_json(
                        state.monitor_status,
                        {"error": "monitor_source_unavailable"},
                    )
                    return
                self._send_json(
                    200,
                    {
                        "ticket": "super-secret-monitor-ticket-xyz",
                        "expires_at": "2026-12-31T03:00:00Z",
                        "gen": 1,
                        "mode": "selkies",
                        "monitor_url": f"/v1/vms/{state.vm_id}/monitor/?ticket=super-secret-monitor-ticket-xyz",
                    },
                )
                return
            if self.path == f"/v1/vms/{state.vm_id}/exec":
                self._send_json(
                    state.exec_status,
                    {"exit_code": 0, "stdout": "rsi-ok\n", "stderr": ""},
                )
                return
            self._send_json(404, {"error": "not_found"})

        def do_GET(self) -> None:  # noqa: N802
            state.record("GET", self.path, self.headers.get("Authorization"), None)
            if not self._check_auth():
                return
            if self.path == f"/v1/vms/{state.vm_id}":
                with state.lock:
                    state.poll_count += 1
                    n = state.poll_count
                if state.terminal_status:
                    status = state.terminal_status
                else:
                    status = "running" if n >= state.polls_before_running else "provisioning"
                self._send_json(
                    200,
                    {
                        "id": state.vm_id,
                        "os": "windows",
                        "status": status,
                        "endpoints": {
                            "web": f"https://vm-api.example.invalid/v1/vms/{state.vm_id}/vnc",
                            "web_lan": None,
                            "console": f"https://vm-api.example.invalid/v1/vms/{state.vm_id}/console?t=secretgrant",
                            "console_lan": None,
                            "console_dbus": None,
                            "console_dbus_lan": None,
                            "shell": None,
                            "shell_lan": None,
                            "rdp": None,
                            "vnc": None,
                        },
                    },
                )
                return
            if self.path == f"/v1/vms/{state.vm_id}/desktop/availability":
                if state.availability_status != 200:
                    self._send_json(
                        state.availability_status,
                        {"error": "unavailable"},
                    )
                    return
                self._send_json(200, state.availability_body)
                return
            self._send_json(404, {"error": "not_found"})

        def do_DELETE(self) -> None:  # noqa: N802
            state.record("DELETE", self.path, self.headers.get("Authorization"), None)
            if not self._check_auth():
                return
            if self.path == f"/v1/vms/{state.vm_id}":
                with state.lock:
                    if state.delete_failures_remaining > 0:
                        state.delete_failures_remaining -= 1
                        fail = True
                    else:
                        fail = False
                if fail:
                    self._send_json(503, {"error": "temporarily_unavailable"})
                    return
                self._send_json(204, None)
                return
            self._send_json(404, {"error": "not_found"})

    return Handler


class _MockServer:
    def __init__(self, state: Optional[_MockCloudVMState] = None) -> None:
        self.state = state or _MockCloudVMState()
        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(self.state))
        host, port = self.httpd.server_address
        self.url = f"http://{host}:{port}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def __enter__(self) -> "_MockServer":
        self.thread.start()
        return self

    def __exit__(self, *args: Any) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=2)


class TestCloudVMDriver(unittest.TestCase):
    def _run_cli(self, argv: List[str], env_overrides: Optional[Dict[str, Optional[str]]] = None) -> Tuple[int, str, str]:
        old_env = dict(os.environ)
        if env_overrides:
            for k, v in env_overrides.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc = bp.main(argv)
        finally:
            os.environ.clear()
            os.environ.update(old_env)
        return rc, out_buf.getvalue(), err_buf.getvalue()

    def test_dry_run_requires_no_key_and_validates_strict_payload(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_path = os.path.join(td, "scorecard.json")
            rc, stdout, _ = self._run_cli(
                [
                    "--dry-run",
                    "--os", "android",
                    "--size", "large",
                    "--hardware-profile", "pixel-9-pro",
                    "--egress-mode", "pool",
                    "--egress-country", "US",
                    "--arch", "arm64",
                    "--suite", "smoke",
                    "--rounds", "2",
                    "--out", out_path,
                ],
                env_overrides={"VM_API_KEY": None},
            )
            self.assertEqual(rc, 0, stdout)
            card = json.loads(stdout)
            self.assertTrue(card["dry_run"])
            self.assertTrue(card["passed"])
            self.assertEqual(card["api_calls"], 0)
            body = card["plan"]["create"]["body"]
            self.assertEqual(body["os"], "android")
            self.assertEqual(body["cpu_cores"], 8)
            self.assertEqual(body["ram_size"], "16G")
            self.assertEqual(body["disk_size"], "120G")
            self.assertEqual(body["hardware_profile_id"], "pixel-9-pro")
            self.assertEqual(body["proxy"], {"mode": "pool", "country": "US"})
            self.assertTrue(set(body).issubset(bp.CREATE_BODY_KEYS))
            self.assertTrue(card["plan"]["teardown"]["guaranteed_finally"])
            self.assertTrue(os.path.exists(out_path))

    def test_dry_run_linux_warns_and_strict_schema_rejects(self) -> None:
        rc, stdout, _ = self._run_cli(
            ["--dry-run", "--os", "linux"],
            env_overrides={"VM_API_KEY": None},
        )
        self.assertEqual(rc, 0)
        card = json.loads(stdout)
        self.assertTrue(any("linux" in w for w in card["warnings"]))

        rc2, stdout2, _ = self._run_cli(
            ["--dry-run", "--os", "linux", "--strict-schema"],
            env_overrides={"VM_API_KEY": None},
        )
        self.assertEqual(rc2, 2)
        self.assertFalse(json.loads(stdout2)["passed"])

    def test_validation_rejects_bad_inputs(self) -> None:
        cases = [
            ["--dry-run", "--ram-size", "999G"],
            ["--dry-run", "--disk-size", "16G"],
            ["--dry-run", "--cpu-cores", "32"],
            ["--dry-run", "--rounds", "0"],
            ["--dry-run", "--wait-timeout-ms", "500"],
            ["--dry-run", "--egress-mode", "pool", "--egress-country", "X"],
            ["--dry-run", "--hardware-profile", "a"],
            ["--dry-run", "--hardware-profile", "bad_profile"],
            ["--dry-run", "--hardware-profile", "bad.profile"],
        ]
        for argv in cases:
            with self.subTest(argv=argv):
                rc, stdout, _ = self._run_cli(argv, env_overrides={"VM_API_KEY": None})
                self.assertEqual(rc, 2)
                self.assertFalse(json.loads(stdout)["passed"])

    def test_full_lifecycle_happy_path_and_no_secret_leak(self) -> None:
        state = _MockCloudVMState()
        with _MockServer(state) as srv:
            rc, stdout, stderr = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--size", "small",
                    "--suite", "smoke",
                    "--rounds", "2",
                    "--exec-probe",
                    "--poll-interval-s", "0.01",
                    "--teardown-retry-delay-s", "0.01",
                ],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 0, stderr + stdout)
            card = json.loads(stdout)
            self.assertTrue(card["passed"])
            self.assertEqual(card["vm_id"], state.vm_id)
            self.assertTrue(card["teardown"]["deleted"])
            self.assertEqual(card["teardown"]["status_code"], 204)
            self.assertEqual(card["suite_result"]["rounds_passed"], 2)
            self.assertEqual(card["endpoints"]["monitor"]["ticket_issued"], True)
            self.assertTrue(card["wait"]["ok"])
            self.assertTrue(card["wait"]["met"])
            self.assertEqual(
                card["suite_result"]["rounds"][0]["checks"][0]["capabilities"],
                {"screenshot": True, "input": True, "windows": True},
            )
            # Tokens & API keys must never appear in emitted JSON or stderr
            self.assertNotIn(state.expected_key, stdout)
            self.assertNotIn(state.expected_key, stderr)
            self.assertNotIn("super-secret-monitor-ticket-xyz", stdout)
            self.assertNotIn("secretgrant", stdout)

            # Verify full lifecycle sequence
            seq = [(m, p) for m, p, _a, _b in state.requests]
            self.assertEqual(seq[0], ("POST", "/v1/vms"))
            self.assertEqual(seq[-1], ("DELETE", f"/v1/vms/{state.vm_id}"))
            self.assertIn(("POST", f"/v1/vms/{state.vm_id}/wait"), seq)
            self.assertIn(("POST", f"/v1/vms/{state.vm_id}/monitor/ticket"), seq)
            self.assertTrue(all(auth == f"Bearer {state.expected_key}" for _m, _p, auth, _b in state.requests))

    def test_guaranteed_teardown_on_suite_failure(self) -> None:
        state = _MockCloudVMState()
        state.availability_status = 503
        with _MockServer(state) as srv:
            rc, stdout, _ = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--suite", "smoke",
                    "--poll-interval-s", "0.01",
                ],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 1)
            card = json.loads(stdout)
            self.assertFalse(card["passed"])
            self.assertTrue(card["teardown"]["attempted"])
            self.assertTrue(card["teardown"]["deleted"])
            self.assertEqual(state.requests[-1][0], "DELETE")
            self.assertEqual(state.requests[-1][1], f"/v1/vms/{state.vm_id}")

    def test_guaranteed_teardown_on_custom_cmd_failure(self) -> None:
        state = _MockCloudVMState()
        with _MockServer(state) as srv:
            cmd = f"{sys.executable} -c 'import sys; sys.exit(7)'"
            rc, stdout, _ = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--suite", "custom",
                    "--cmd", cmd,
                    "--poll-interval-s", "0.01",
                ],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 1)
            card = json.loads(stdout)
            self.assertFalse(card["passed"])
            self.assertEqual(card["suite_result"]["exit_code"], 7)
            self.assertTrue(card["teardown"]["deleted"])

    def test_guaranteed_teardown_on_poll_error_status(self) -> None:
        for bad_status in ("errored", "orphaned", "error"):
            with self.subTest(status=bad_status):
                state = _MockCloudVMState()
                state.terminal_status = bad_status
                with _MockServer(state) as srv:
                    rc, stdout, _ = self._run_cli(
                        [
                            "--api-url", srv.url,
                            "--os", "windows",
                            "--poll-interval-s", "0.01",
                        ],
                        env_overrides={"VM_API_KEY": state.expected_key},
                    )
                    self.assertEqual(rc, 1)
                    card = json.loads(stdout)
                    self.assertFalse(card["passed"])
                    self.assertIn("terminal status", card["error"])
                    self.assertTrue(card["teardown"]["deleted"])

    def test_wait_met_false_is_not_reported_ok(self) -> None:
        state = _MockCloudVMState()
        state.wait_met = False
        with _MockServer(state) as srv:
            rc, stdout, _ = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--suite", "smoke",
                    "--poll-interval-s", "0.01",
                ],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 0)
            card = json.loads(stdout)
            self.assertFalse(card["wait"]["ok"])
            self.assertFalse(card["wait"]["met"])
            self.assertEqual(card["wait"]["detail"], "wait_condition_not_met")
            self.assertTrue(card["teardown"]["deleted"])

    def test_custom_cmd_does_not_inherit_secret_env_vars(self) -> None:
        state = _MockCloudVMState()
        with _MockServer(state) as srv:
            cmd = (
                f"{sys.executable} -c "
                "'import os,sys; sys.exit(0 if not os.environ.get(\"VM_API_KEY\") "
                "and not os.environ.get(\"VM_EGRESS_URL\") else 9)'"
            )
            rc, stdout, _ = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--suite", "custom",
                    "--cmd", cmd,
                    "--poll-interval-s", "0.01",
                ],
                env_overrides={
                    "VM_API_KEY": state.expected_key,
                    "VM_EGRESS_URL": "socks5://user:pass@proxy.example:1080",
                },
            )
            self.assertEqual(rc, 0, stdout)
            card = json.loads(stdout)
            self.assertTrue(card["passed"])
            self.assertTrue(card["teardown"]["deleted"])

    def test_teardown_retries_transient_503(self) -> None:
        state = _MockCloudVMState()
        state.delete_failures_remaining = 1
        with _MockServer(state) as srv:
            rc, stdout, _ = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--suite", "smoke",
                    "--poll-interval-s", "0.01",
                    "--teardown-retry-delay-s", "0.01",
                ],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 0)
            card = json.loads(stdout)
            self.assertTrue(card["teardown"]["deleted"])
            self.assertEqual(card["teardown"]["attempts"], 2)

    def test_keep_flag_skips_teardown(self) -> None:
        state = _MockCloudVMState()
        with _MockServer(state) as srv:
            rc, stdout, _ = self._run_cli(
                [
                    "--api-url", srv.url,
                    "--os", "windows",
                    "--suite", "smoke",
                    "--keep",
                    "--poll-interval-s", "0.01",
                ],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 0)
            card = json.loads(stdout)
            self.assertTrue(card["teardown"]["kept"])
            self.assertFalse(card["teardown"]["deleted"])
            self.assertFalse(any(m == "DELETE" for m, _p, _a, _b in state.requests))

    def test_secret_redacted_on_server_error(self) -> None:
        state = _MockCloudVMState()
        state.echo_secret_on_error = True
        with _MockServer(state) as srv:
            rc, stdout, stderr = self._run_cli(
                ["--api-url", srv.url, "--os", "windows"],
                env_overrides={"VM_API_KEY": state.expected_key},
            )
            self.assertEqual(rc, 1)
            self.assertNotIn(state.expected_key, stdout)
            self.assertNotIn(state.expected_key, stderr)
            card = json.loads(stdout)
            self.assertIn("[REDACTED]", card["error"])


if __name__ == "__main__":
    unittest.main()
