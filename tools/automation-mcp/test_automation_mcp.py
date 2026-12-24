#!/usr/bin/env python3
"""Comprehensive stdlib-only unittest suite for tools/automation-mcp."""

from __future__ import annotations

import base64
import http.server
import io
import json
import os
import random
import socket
import socketserver
import tempfile
import threading
import unittest
import urllib.parse
from typing import Any, Sequence

from client import AutomationClient, AutomationError
from decision_loop import (
    ABSTAIN_LABEL,
    DecisionResult,
    HttpDecisionModel,
    RiskTier,
    build_aa_symmetry_prompt,
    run_plan_with_decisions,
)
from selkies_mcp import McpServer


FAKE_JPEG = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9"
TEST_TOKEN = "test-bearer-token-0123456789abcdef"


class _MockAutomationState:
    def __init__(self, *, require_auth: bool = True) -> None:
        self.require_auth = require_auth
        self.client_addrs: list[tuple[str, int]] = []
        self.requests: list[tuple[str, str]] = []
        self.clipboard_text = "initial-guest-clip"
        self.clipboard_seq = 1
        self.uploads: list[tuple[str, bytes]] = []
        self.templates: dict[str, dict[str, Any]] = {}
        self.plan_script: list[dict[str, Any]] = []
        self.resume_script: list[dict[str, Any]] = []
        self.resume_calls: list[dict[str, Any]] = []
        self.crop_calls: list[str] = []
        self.omit_label_map: bool = False
        self.echo_token_on_401: bool = False


def _make_handler(state: _MockAutomationState) -> type[http.server.BaseHTTPRequestHandler]:
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send_json(self, status: int, payload: dict[str, Any]) -> None:
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.end_headers()
            self.wfile.write(raw)

        def _check_auth(self) -> bool:
            if not state.require_auth:
                return True
            auth = self.headers.get("Authorization")
            if auth != f"Bearer {TEST_TOKEN}":
                msg = f"unauthorized token {auth}" if state.echo_token_on_401 else "unauthorized"
                self._send_json(401, {"error": msg})
                return False
            return True

        def _record_conn(self) -> None:
            if isinstance(self.client_address, tuple) and len(self.client_address) >= 2:
                state.client_addrs.append((str(self.client_address[0]), int(self.client_address[1])))
            state.requests.append((self.command, self.path))

        def _read_body(self) -> bytes:
            length = int(self.headers.get("Content-Length") or "0")
            return self.rfile.read(length) if length > 0 else b""

        def do_GET(self) -> None:  # noqa: N802
            self._record_conn()
            if not self._check_auth():
                return
            parsed = urllib.parse.urlsplit(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            if parsed.path == "/api/v1/info":
                self._send_json(
                    200,
                    {
                        "width": 1920,
                        "height": 1080,
                        "backend": "dbus",
                        "input_transport": "usbredir-1000hz",
                        "usbredir_ready": True,
                        "frame_seq": 42,
                        "frame_age_ms": 5,
                        "version": "1.6.1",
                    },
                )
            elif parsed.path == "/api/v1/ui-tree":
                since = qs.get("since", [None])[0]
                if since is not None:
                    self._send_json(
                        200,
                        {
                            "schema": "ui.1",
                            "epoch": "e1",
                            "rev": int(since) + 1,
                            "delta": True,
                            "screen_hash": "sh-2",
                            "state_hash": "st-2",
                            "added": [["el_9", "button", "Confirm", 200, 300, 90, 32, 1, 1, 990, 980, 990]],
                            "updated": [],
                            "removed": [],
                        },
                    )
                else:
                    self._send_json(
                        200,
                        {
                            "schema": "ui.1",
                            "epoch": "e1",
                            "rev": 1,
                            "screen_hash": "sh-1",
                            "state_hash": "st-1",
                            "cols": ["id", "role", "text", "x", "y", "w", "h"],
                            "rows": [
                                ["el_1", "button", "Continue", 100, 200, 120, 36],
                                ["el_2", "button", "Cancel", 240, 200, 100, 36],
                            ],
                        },
                    )
            elif parsed.path == "/api/v1/ui-tree/crop":
                state.crop_calls.append(self.path)
                ids = [x for x in (qs.get("ids", [""])[0]).split(",") if x]
                label_map = [[chr(ord("A") + i), eid] for i, eid in enumerate(ids)]
                self.send_response(200)
                self.send_header("Content-Type", "image/jpeg")
                self.send_header("Content-Length", str(len(FAKE_JPEG)))
                self.send_header("X-Epoch", qs.get("epoch", ["e1"])[0])
                self.send_header("X-Rev", qs.get("rev", ["1"])[0])
                self.send_header("X-Frame-Width", "320")
                self.send_header("X-Frame-Height", "180")
                self.send_header("X-Crop-Rect", "80,180,320,180")
                if not state.omit_label_map:
                    self.send_header("X-Label-Map", json.dumps(label_map))
                self.send_header("X-Encode-Ms", "6")
                self.end_headers()
                self.wfile.write(FAKE_JPEG)
            elif parsed.path == "/api/v1/screenshot":
                self.send_response(200)
                self.send_header("Content-Type", "image/jpeg")
                self.send_header("Content-Length", str(len(FAKE_JPEG)))
                self.send_header("X-Frame-Seq", "42")
                self.send_header("X-Frame-Width", "1920")
                self.send_header("X-Frame-Height", "1080")
                self.send_header("X-Encode-Ms", "12")
                self.end_headers()
                self.wfile.write(FAKE_JPEG)
            elif parsed.path == "/api/v1/clipboard":
                self._send_json(
                    200,
                    {
                        "available": True,
                        "text": state.clipboard_text,
                        "png_base64": None,
                        "seq": state.clipboard_seq,
                    },
                )
            else:
                self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:  # noqa: N802
            self._record_conn()
            if not self._check_auth():
                return
            raw = self._read_body()
            parsed = urllib.parse.urlsplit(self.path)
            body = json.loads(raw.decode("utf-8")) if raw else {}
            if parsed.path == "/api/v1/clipboard":
                state.clipboard_text = body.get("text", "")
                state.clipboard_seq += 1
                self._send_json(200, {"ok": True, "seq": state.clipboard_seq})
            elif parsed.path == "/api/v1/upload":
                data = base64.b64decode(body["content_base64"])
                state.uploads.append((body["filename"], data))
                self._send_json(200, {"ok": True, "filename": body["filename"], "bytes": len(data)})
            elif parsed.path == "/api/v1/wait-stable":
                self._send_json(
                    200,
                    {
                        "stable": True,
                        "frame_seq": 43,
                        "changed_ratio": 0.0,
                        "elapsed_ms": 85,
                        "console_idx": body.get("console_idx", 0),
                    },
                )
            elif parsed.path == "/api/v1/templates":
                state.templates[body["id"]] = body
                self._send_json(200, {"ok": True, "id": body["id"]})
            elif parsed.path == "/api/v1/find-template":
                self._send_json(
                    200,
                    {
                        "id": body["id"],
                        "matches": [{"x": 1880, "y": 8, "score": 0.98}],
                    },
                )
            elif parsed.path == "/api/v1/plan":
                if state.plan_script:
                    reply = state.plan_script.pop(0)
                else:
                    reply = {"status": "completed", "plan_id": body.get("plan_id", "p1")}
                self._send_json(200, reply)
            elif parsed.path == "/api/v1/plan/resume":
                state.resume_calls.append(body)
                if state.resume_script:
                    reply = state.resume_script.pop(0)
                else:
                    reply = {"status": "completed", "plan_id": "p1"}
                self._send_json(200, reply)
            else:
                self._send_json(404, {"error": "not found"})

        def do_DELETE(self) -> None:  # noqa: N802
            self._record_conn()
            if not self._check_auth():
                return
            parsed = urllib.parse.urlsplit(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            if parsed.path == "/api/v1/templates":
                tid = qs.get("id", [""])[0]
                state.templates.pop(tid, None)
                self._send_json(200, {"ok": True, "id": tid})
            else:
                self._send_json(404, {"error": "not found"})

    return Handler


class _ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class _UnixStreamHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


class AutomationClientTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state = _MockAutomationState(require_auth=True)
        self.server = _ThreadedHTTPServer(("127.0.0.1", 0), _make_handler(self.state))
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def test_http11_keep_alive_reuses_single_tcp_socket_and_enforces_bearer(self) -> None:
        url = f"http://127.0.0.1:{self.port}"
        self.state.echo_token_on_401 = True
        with AutomationClient(base_url=url, token="wrong-token") as bad:
            with self.assertRaises(AutomationError) as ctx:
                bad.info()
            self.assertEqual(ctx.exception.status, 401)
            # Token must never leak into repr, exception message, or body even if echoed!
            self.assertNotIn("wrong-token", repr(bad))
            self.assertNotIn("wrong-token", str(ctx.exception))
            self.assertNotIn("wrong-token", json.dumps(ctx.exception.body))
            self.assertIn("[REDACTED]", str(ctx.exception))
        self.state.echo_token_on_401 = False

        self.state.client_addrs.clear()
        with AutomationClient(base_url=url, token=TEST_TOKEN) as client:
            info = client.info()
            self.assertEqual(info["version"], "1.6.1")
            tree1 = client.ui_tree(scope="active")
            self.assertEqual(tree1["rev"], 1)
            tree2 = client.ui_tree(since=1, scope="active")
            self.assertTrue(tree2["delta"])
            self.assertEqual(tree2["rev"], 2)
            shot = client.screenshot(fmt="jpeg", quality=80)
            self.assertEqual(shot.data, FAKE_JPEG)
            self.assertEqual(shot.frame_seq, 42)
            self.assertEqual(shot.encode_ms, 12)
            # All 4 calls reused the exact same client TCP ephemeral port (keep-alive!).
            self.assertEqual(len(self.state.client_addrs), 4)
            self.assertEqual(len(set(self.state.client_addrs)), 1)

    def test_unix_domain_socket_transport_works_without_bearer(self) -> None:
        uds_state = _MockAutomationState(require_auth=False)
        with tempfile.TemporaryDirectory(prefix="sq-mcp-") as tmp:
            sock_path = os.path.join(tmp, "automation.sock")
            uds_server = _UnixStreamHTTPServer(sock_path, _make_handler(uds_state))
            t = threading.Thread(target=uds_server.serve_forever, daemon=True)
            t.start()
            try:
                with AutomationClient(socket_path=sock_path) as client:
                    info = client.info()
                    self.assertEqual(info["backend"], "dbus")
                    clip = client.clipboard_set(text="via-uds")
                    self.assertTrue(clip["ok"])
                    self.assertEqual(client.clipboard_get()["text"], "via-uds")
                    up = client.upload("hello.txt", b"hello world")
                    self.assertEqual(up["bytes"], 11)
                    self.assertEqual(uds_state.uploads, [("hello.txt", b"hello world")])
            finally:
                uds_server.shutdown()
                uds_server.server_close()


class McpServerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state = _MockAutomationState(require_auth=True)
        self.server = _ThreadedHTTPServer(("127.0.0.1", 0), _make_handler(self.state))
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.client = AutomationClient(
            base_url=f"http://127.0.0.1:{self.port}",
            token=TEST_TOKEN,
        )

    def tearDown(self) -> None:
        self.client.close()
        self.server.shutdown()
        self.server.server_close()

    def test_mcp_stdio_initialize_tools_list_and_calls_zero_stdout_pollution(self) -> None:
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "desktop_info", "arguments": {}}},
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "desktop_ui_tree", "arguments": {"since": 1, "scope": "active"}},
            },
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "desktop_crop",
                    "arguments": {"epoch": "e1", "rev": 2, "ids": ["el_1", "el_2"]},
                },
            },
            {
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {"name": "desktop_screenshot", "arguments": {"format": "jpeg", "quality": 80}},
            },
            {
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {"name": "desktop_upload", "arguments": {"filename": "note.txt", "content_text": "hi"}},
            },
            {
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {"name": "desktop_wait_stable", "arguments": {"quiet_ms": 50}},
            },
            {
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {"name": "desktop_find_template", "arguments": {"id": "close_btn"}},
            },
        ]
        stdin = io.StringIO("\n".join(json.dumps(r) for r in requests) + "\n")
        stdout = io.StringIO()
        stderr = io.StringIO()

        mcp = McpServer(self.client, stderr=stderr)
        mcp.serve_stdio(stdin=stdin, stdout=stdout)

        # Every stdout line MUST be valid JSON-RPC 2.0 (9 responses; notification produces 0).
        lines = [line for line in stdout.getvalue().splitlines() if line.strip()]
        self.assertEqual(len(lines), 9)
        responses = {json.loads(line)["id"]: json.loads(line) for line in lines}

        self.assertEqual(responses[1]["result"]["protocolVersion"], "2024-11-05")
        tool_names = {t["name"] for t in responses[2]["result"]["tools"]}
        self.assertEqual(
            tool_names,
            {
                "desktop_info",
                "desktop_ui_tree",
                "desktop_crop",
                "desktop_plan",
                "desktop_resume",
                "desktop_screenshot",
                "desktop_clipboard_get",
                "desktop_clipboard_set",
                "desktop_upload",
                "desktop_wait_stable",
                "desktop_find_template",
            },
        )
        info_payload = json.loads(responses[3]["result"]["content"][0]["text"])
        self.assertEqual(info_payload["width"], 1920)
        delta_payload = json.loads(responses[4]["result"]["content"][0]["text"])
        self.assertTrue(delta_payload["delta"])

        crop_content = responses[5]["result"]["content"]
        self.assertEqual(crop_content[0]["type"], "image")
        self.assertEqual(crop_content[0]["mimeType"], "image/jpeg")
        self.assertEqual(base64.b64decode(crop_content[0]["data"]), FAKE_JPEG)
        crop_meta = json.loads(crop_content[1]["text"])
        self.assertEqual(crop_meta["label_map"], [["A", "el_1"], ["B", "el_2"]])

        shot_content = responses[6]["result"]["content"]
        self.assertEqual(shot_content[0]["type"], "image")
        self.assertEqual(base64.b64decode(shot_content[0]["data"]), FAKE_JPEG)

        upload_payload = json.loads(responses[7]["result"]["content"][0]["text"])
        self.assertEqual(upload_payload["bytes"], 2)
        self.assertTrue(json.loads(responses[8]["result"]["content"][0]["text"])["stable"])
        self.assertEqual(json.loads(responses[9]["result"]["content"][0]["text"])["matches"][0]["x"], 1880)

    def test_mcp_rejects_invalid_ids_missing_method_bad_utf8_and_non_string_upload(self) -> None:
        mcp = McpServer(self.client, stderr=io.StringIO())
        # Invalid id types (bool, list) -> -32600 with id=None
        self.assertEqual(
            mcp.handle_message({"jsonrpc": "2.0", "id": True, "method": "ping"})["error"]["code"],
            -32600,
        )
        self.assertIsNone(
            mcp.handle_message({"jsonrpc": "2.0", "id": [1], "method": "ping"})["id"]
        )
        # Missing method without id -> -32600 (not silently dropped as notification)
        missing_method = mcp.handle_message({"jsonrpc": "2.0"})
        self.assertIsNotNone(missing_method)
        self.assertEqual(missing_method["error"]["code"], -32600)

        # Non-string upload content must return tool error
        bad_up = mcp.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "desktop_upload",
                    "arguments": {"filename": "a.txt", "content_text": 12345},
                },
            }
        )
        self.assertTrue(bad_up["result"]["isError"])

        # Invalid UTF-8 bytes on binary stdin -> -32700 parse error without crashing
        bad_stdin = io.BytesIO(b"\xff\xfe\n" + b'{"jsonrpc":"2.0","id":2,"method":"ping"}\n')
        stdout = io.StringIO()
        mcp.serve_stdio(stdin=bad_stdin, stdout=stdout)
        out_lines = [json.loads(line) for line in stdout.getvalue().splitlines() if line.strip()]
        self.assertEqual(len(out_lines), 2)
        self.assertEqual(out_lines[0]["error"]["code"], -32700)
        self.assertEqual(out_lines[1]["id"], 2)
        self.assertEqual(out_lines[1]["result"], {})


class _ScriptedDecisionModel:
    """Deterministic DecisionModel mock inspecting prompts and image escalations."""

    def __init__(self, selector) -> None:
        self._selector = selector
        self.calls: list[dict[str, Any]] = []

    def choose(
        self,
        prompt: str,
        options: Sequence[str],
        image_bytes: bytes | None = None,
        image_mime: str | None = None,
    ) -> DecisionResult:
        self.calls.append(
            {
                "prompt": prompt,
                "options": list(options),
                "has_image": image_bytes is not None,
                "image_mime": image_mime,
            }
        )
        return self._selector(prompt, list(options), image_bytes)


class DecisionLoopTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state = _MockAutomationState(require_auth=True)
        self.server = _ThreadedHTTPServer(("127.0.0.1", 0), _make_handler(self.state))
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.client = AutomationClient(
            base_url=f"http://127.0.0.1:{self.port}",
            token=TEST_TOKEN,
        )

    def tearDown(self) -> None:
        self.client.close()
        self.server.shutdown()
        self.server.server_close()

    def test_aa_symmetry_hides_element_ids_and_permutes_labels(self) -> None:
        cands = [
            {"id": "opaque_991", "role": "button", "text": "Continue", "box": [10, 10, 80, 30]},
            {"id": "opaque_442", "role": "button", "text": "Cancel", "box": [100, 10, 80, 30]},
        ]
        prompt, options, mapping = build_aa_symmetry_prompt(
            "Proceed", "two buttons", cands, rng=random.Random(7)
        )
        self.assertNotIn("opaque_991", prompt)
        self.assertNotIn("opaque_442", prompt)
        self.assertEqual(options, ["A", "B", ABSTAIN_LABEL])
        self.assertEqual(set(mapping.values()), {"opaque_991", "opaque_442"})

    def test_needs_decision_text_high_confidence_resumes_without_crop(self) -> None:
        self.state.plan_script = [
            {
                "status": "needs_decision",
                "plan_id": "p-nav",
                "step": 0,
                "reason": "ambiguous Continue button",
                "epoch": "e1",
                "rev": 5,
                "resume_token": "a" * 64,
                "candidates": [
                    {"id": "el_cancel", "role": "button", "text": "Cancel", "box": [10, 10, 80, 30]},
                    {"id": "el_continue", "role": "button", "text": "Continue", "box": [110, 10, 90, 30]},
                ],
            }
        ]
        self.state.resume_script = [{"status": "completed", "plan_id": "p-nav"}]

        def pick_continue(prompt: str, options: list[str], image_bytes: bytes | None) -> DecisionResult:
            for line in prompt.splitlines():
                if "text='Continue'" in line:
                    label = line.strip().split("]")[0].lstrip("[")
                    return DecisionResult(choice=label, confidence=0.995, calibrated=True)
            return DecisionResult(choice=ABSTAIN_LABEL, confidence=0.0, calibrated=True)

        model = _ScriptedDecisionModel(pick_continue)
        outcome = run_plan_with_decisions(
            self.client,
            model,
            goal="Click Continue",
            steps=[{"op": "click_text", "text": "Continue"}],
            risk_tier=RiskTier.NAV,
            rng=random.Random(42),
        )
        self.assertEqual(outcome.status, "completed")
        self.assertEqual(outcome.decisions_made, 1)
        self.assertEqual(outcome.crop_escalations, 0)
        self.assertEqual(len(self.state.crop_calls), 0)
        self.assertEqual(
            self.state.resume_calls[0]["decision"],
            {"action": "choose_id", "element_id": "el_continue"},
        )

    def test_low_text_confidence_escalates_to_multimodal_crop_then_resumes(self) -> None:
        self.state.plan_script = [
            {
                "status": "needs_decision",
                "plan_id": "p-crop",
                "step": 0,
                "reason": "two unlabeled icon buttons",
                "epoch": "e2",
                "rev": 9,
                "resume_token": "b" * 64,
                "candidates": [
                    {"id": "el_left", "role": "button", "text": "", "box": [10, 10, 32, 32]},
                    {"id": "el_right", "role": "button", "text": "", "box": [60, 10, 32, 32]},
                ],
            }
        ]
        self.state.resume_script = [{"status": "completed", "plan_id": "p-crop"}]

        def escalate_selector(_prompt: str, _options: list[str], image_bytes: bytes | None) -> DecisionResult:
            if image_bytes is None:
                # Below RiskTier.FORM (0.995) -> must escalate to crop.
                return DecisionResult(choice="A", confidence=0.72, calibrated=True)
            # On crop, X-Label-Map maps B -> el_right.
            return DecisionResult(choice="B", confidence=0.998, calibrated=True)

        model = _ScriptedDecisionModel(escalate_selector)
        outcome = run_plan_with_decisions(
            self.client,
            model,
            goal="Submit form via checkmark icon",
            steps=[{"op": "decide", "reason": "pick submit icon"}],
            risk_tier=RiskTier.FORM,
            rng=random.Random(1),
        )
        self.assertEqual(outcome.status, "completed")
        self.assertEqual(outcome.crop_escalations, 1)
        self.assertEqual(len(self.state.crop_calls), 1)
        self.assertFalse(model.calls[0]["has_image"])
        self.assertTrue(model.calls[1]["has_image"])
        self.assertEqual(
            self.state.resume_calls[0]["decision"],
            {"action": "choose_id", "element_id": "el_right"},
        )

    def test_state_changed_reobserves_and_replans_boundedly(self) -> None:
        self.state.plan_script = [
            {
                "status": "needs_decision",
                "plan_id": "p-race",
                "step": 0,
                "reason": "pick button",
                "epoch": "e1",
                "rev": 1,
                "resume_token": "c" * 64,
                "candidates": [{"id": "el_1", "role": "button", "text": "Go", "box": [0, 0, 50, 20]}],
            },
            {"status": "completed", "plan_id": "p-race"},
        ]
        self.state.resume_script = [{"status": "state_changed", "plan_id": "p-race"}]

        replan_seen: list[int] = []

        def replan(tree: dict[str, Any], _resp: dict[str, Any]):
            replan_seen.append(int(tree["rev"]))
            return [{"op": "click_text", "text": "Go"}]

        model = _ScriptedDecisionModel(
            lambda _p, _o, _img: DecisionResult(choice="A", confidence=0.999, calibrated=True)
        )
        outcome = run_plan_with_decisions(
            self.client,
            model,
            goal="Click Go",
            steps=[{"op": "click_text", "text": "Go"}],
            risk_tier=RiskTier.NAV,
            replan_fn=replan,
        )
        self.assertEqual(outcome.status, "completed")
        self.assertEqual(outcome.state_retries, 1)
        self.assertEqual(replan_seen, [1])

    def test_outcome_unknown_fails_closed_without_retry(self) -> None:
        self.state.plan_script = [
            {
                "status": "outcome_unknown",
                "plan_id": "p-pay",
                "step": 0,
                "reason": "irreversible step timed out",
            }
        ]
        model = _ScriptedDecisionModel(
            lambda _p, _o, _img: DecisionResult(choice="A", confidence=1.0, calibrated=True)
        )
        outcome = run_plan_with_decisions(
            self.client,
            model,
            goal="Confirm payment",
            steps=[{"op": "click_text", "text": "Pay", "irreversible": True}],
            risk_tier=RiskTier.IRREVERSIBLE,
            allow_irreversible=True,
        )
        self.assertEqual(outcome.status, "outcome_unknown")
        self.assertEqual(outcome.state_retries, 0)
        self.assertEqual(outcome.decisions_made, 0)
        plan_posts = [r for r in self.state.requests if r == ("POST", "/api/v1/plan")]
        self.assertEqual(len(plan_posts), 1)

    def test_irreversible_gate_abstains_and_aborts_when_not_explicitly_allowed(self) -> None:
        self.state.plan_script = [
            {
                "status": "needs_decision",
                "plan_id": "p-del",
                "step": 0,
                "reason": "confirm delete",
                "epoch": "e1",
                "rev": 3,
                "resume_token": "d" * 64,
                "candidates": [{"id": "el_del", "role": "button", "text": "Delete", "box": [0, 0, 80, 30]}],
            }
        ]
        self.state.resume_script = [{"status": "aborted", "plan_id": "p-del"}]
        model = _ScriptedDecisionModel(
            lambda _p, _o, _img: DecisionResult(choice="A", confidence=0.9999, calibrated=True)
        )
        outcome = run_plan_with_decisions(
            self.client,
            model,
            goal="Delete account",
            steps=[{"op": "decide", "reason": "delete?"}],
            risk_tier=RiskTier.IRREVERSIBLE,
            allow_irreversible=False,
        )
        self.assertEqual(outcome.status, "abstained")
        self.assertEqual(outcome.crop_escalations, 0)
        self.assertEqual(self.state.resume_calls[0]["decision"], {"action": "abort"})

    def test_http_decision_model_parses_openai_compatible_json(self) -> None:
        class ModelHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or "0")
                _ = self.rfile.read(length)
                body = json.dumps(
                    {
                        "choices": [
                            {
                                "message": {
                                    "content": json.dumps(
                                        {"choice": "A", "confidence": 0.992, "calibrated": True}
                                    )
                                }
                            }
                        ]
                    }
                ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        srv = _ThreadedHTTPServer(("127.0.0.1", 0), ModelHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            url = f"http://127.0.0.1:{srv.server_address[1]}/v1/chat/completions"
            dm = HttpDecisionModel(url, model="local-d1")
            res = dm.choose("Pick A", ["A", "B", ABSTAIN_LABEL])
            self.assertEqual(res.choice, "A")
            self.assertAlmostEqual(res.confidence, 0.992)
            self.assertTrue(res.calibrated)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_http_decision_model_rejects_nan_string_false_and_missing_calibrated(self) -> None:
        replies = [
            '{"choice":"A","confidence":NaN,"calibrated":true}',
            '{"choice":"A","confidence":0.999,"calibrated":"false"}',
            '{"choice":"A","confidence":0.999}',
        ]

        class EdgeHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or "0")
                _ = self.rfile.read(length)
                content = replies.pop(0)
                body = json.dumps({"choices": [{"message": {"content": content}}]}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        srv = _ThreadedHTTPServer(("127.0.0.1", 0), EdgeHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            url = f"http://127.0.0.1:{srv.server_address[1]}/v1/chat/completions"
            dm = HttpDecisionModel(url)
            r_nan = dm.choose("Pick", ["A", ABSTAIN_LABEL])
            self.assertEqual(r_nan.choice, ABSTAIN_LABEL)
            self.assertFalse(r_nan.calibrated)

            r_str_false = dm.choose("Pick", ["A", ABSTAIN_LABEL])
            self.assertFalse(r_str_false.calibrated)

            r_missing_cal = dm.choose("Pick", ["A", ABSTAIN_LABEL])
            self.assertFalse(r_missing_cal.calibrated)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_no_crop_on_abstain_or_uncalibrated_and_fail_closed_on_missing_label_map(self) -> None:
        # 1. Explicit ABSTAIN must not escalate to crop
        self.state.plan_script = [
            {
                "status": "needs_decision",
                "plan_id": "p-abstain",
                "step": 0,
                "reason": "unclear",
                "epoch": "e1",
                "rev": 2,
                "resume_token": "e" * 64,
                "candidates": [{"id": "el_1", "role": "button", "text": "X", "box": [0, 0, 20, 20]}],
            }
        ]
        self.state.resume_script = [{"status": "aborted", "plan_id": "p-abstain"}]
        abstain_model = _ScriptedDecisionModel(
            lambda _p, _o, _img: DecisionResult(choice=ABSTAIN_LABEL, confidence=0.1, calibrated=True)
        )
        out1 = run_plan_with_decisions(
            self.client,
            abstain_model,
            goal="Do X",
            steps=[{"op": "decide", "reason": "x"}],
            risk_tier=RiskTier.NAV,
        )
        self.assertEqual(out1.status, "abstained")
        self.assertEqual(out1.crop_escalations, 0)
        self.assertEqual(len(self.state.crop_calls), 0)

        # 2. Missing X-Label-Map on crop must fail closed (never fabricate labels)
        self.state.omit_label_map = True
        self.state.plan_script = [
            {
                "status": "needs_decision",
                "plan_id": "p-nolbl",
                "step": 0,
                "reason": "ambiguous",
                "epoch": "e1",
                "rev": 3,
                "resume_token": "f" * 64,
                "candidates": [{"id": "el_1", "role": "button", "text": "A", "box": [0, 0, 20, 20]}],
            }
        ]
        self.state.resume_script = [{"status": "aborted", "plan_id": "p-nolbl"}]
        low_conf_model = _ScriptedDecisionModel(
            lambda _p, _o, _img: DecisionResult(choice="A", confidence=0.60, calibrated=True)
        )
        out2 = run_plan_with_decisions(
            self.client,
            low_conf_model,
            goal="Pick A",
            steps=[{"op": "decide", "reason": "pick"}],
            risk_tier=RiskTier.NAV,
        )
        self.state.omit_label_map = False
        self.assertEqual(out2.status, "abstained")
        self.assertEqual(out2.crop_escalations, 1)
        self.assertEqual(len(low_conf_model.calls), 1)  # never called model on mismatched crop
        self.assertEqual(self.state.resume_calls[-1]["decision"], {"action": "abort"})


if __name__ == "__main__":
    unittest.main()
