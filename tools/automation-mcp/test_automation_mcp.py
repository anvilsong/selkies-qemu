#!/usr/bin/env python3
"""Comprehensive stdlib-only unittest suite for tools/automation-mcp."""

from __future__ import annotations

import base64
import hashlib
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
        # Mock serial console state
        self.serial_enabled: bool = True
        self.serial_attached: bool = True
        self.serial_chardev: str = "org.qemu.console.serial.0"
        self.serial_rx_buf: bytearray = bytearray(b"login: ")
        self.serial_tx_bytes: int = 0
        self.serial_lease: dict[str, Any] | None = None
        self.serial_lease_counter: int = 0
        self.serial_writes: list[bytes] = []
        self.serial_breaks: int = 0
        self.serial_execs: list[dict[str, Any]] = []
        self.serial_bootstraps: list[dict[str, Any]] = []
        self.serial_fail_next_exec: bool = False
        # Mock jailed files state (rel_path -> bytes for files, None for dirs)
        self.files: dict[str, bytes | None] = {}
        self.files_mode: str = "both"
        self.last_auth_header: str | None = None
        # Mock checkpoint state
        self.checkpoints_enabled: bool = True
        self.vm_generation: int = 1
        self.checkpoints: dict[str, dict[str, Any]] = {}
        self.checkpoint_jobs: dict[str, dict[str, Any]] = {}
        self.checkpoint_counter: int = 0
        self.checkpoint_busy: bool = False
        # Mock HID input & plan payload log
        self.input_calls: list[tuple[str, dict[str, Any]]] = []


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
            state.last_auth_header = self.headers.get("Authorization")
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

        def _serial_subpath(self, path: str) -> str | None:
            for prefix in ("/v1/serial/", "/api/v1/serial/"):
                if path.startswith(prefix):
                    return path[len(prefix) :]
            return None

        def _require_serial_lease(self, body: dict[str, Any]) -> bool:
            if not state.serial_enabled:
                self._send_json(403, {"error": "serial console disabled"})
                return False
            lid = body.get("lease_id")
            if state.serial_lease is None or lid != state.serial_lease["lease_id"]:
                self._send_json(409, {"error": "invalid or missing serial lease_id"})
                return False
            return True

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
            elif parsed.path == "/api/v1/health":
                self._send_json(200, {"ok": True})
            elif parsed.path == "/api/v1/capabilities":
                self._send_json(
                    200,
                    {
                        "serial_enabled": state.serial_enabled,
                        "serial_attached": state.serial_attached,
                        "files_enabled": state.files_mode != "none",
                        "files_mode": state.files_mode,
                        "ui_tools_enabled": True,
                        "supported_shells": ["posix", "powershell", "cmd"],
                        "max_upload_bytes": 268435456,
                    },
                )
            elif parsed.path == "/api/v1/vm/checkpoints/capabilities":
                self._send_json(
                    200,
                    {
                        "enabled": state.checkpoints_enabled,
                        "full": {
                            "available": state.checkpoints_enabled,
                            "blockers": [],
                            "vmstate": "rootdisk",
                            "devices": ["rootdisk"],
                        },
                        "disk_only": {"available": False, "requires_reboot": True},
                        "active_job": None,
                        "vm_generation": state.vm_generation,
                        "free_bytes": 10 * 1024 * 1024 * 1024,
                    },
                )
            elif parsed.path == "/api/v1/vm/checkpoints":
                self._send_json(
                    200,
                    {
                        "vm_generation": state.vm_generation,
                        "free_bytes": 10 * 1024 * 1024 * 1024,
                        "max_unpinned": 3,
                        "max_pinned": 5,
                        "checkpoints": list(state.checkpoints.values()),
                    },
                )
            elif parsed.path.startswith("/api/v1/vm/checkpoints/jobs/"):
                jid = parsed.path.rsplit("/", 1)[-1]
                job = state.checkpoint_jobs.get(jid)
                if job is None:
                    self._send_json(404, {"error": "job not found"})
                else:
                    self._send_json(200, job)
            elif parsed.path == "/api/v1/files/list":
                rel = qs.get("path", [""])[0].strip("/")
                entries = []
                for k, v in sorted(state.files.items()):
                    parent = k.rsplit("/", 1)[0] if "/" in k else ""
                    if parent == rel:
                        name = k.rsplit("/", 1)[-1]
                        entries.append(
                            {
                                "name": name,
                                "is_dir": v is None,
                                "size": 0 if v is None else len(v),
                                "modified_ms": 1700000000000,
                            }
                        )
                self._send_json(200, {"path": rel, "mode": state.files_mode, "entries": entries})
            elif parsed.path == "/api/v1/files/download":
                rel = qs.get("path", [""])[0].strip("/")
                data = state.files.get(rel)
                if data is None:
                    self._send_json(404, {"error": "file not found"})
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(data)))
                self.send_header("X-Content-Type-Options", "nosniff")
                self.end_headers()
                self.wfile.write(data)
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
            elif self._serial_subpath(parsed.path) == "status":
                self._send_json(
                    200,
                    {
                        "enabled": state.serial_enabled,
                        "attached": state.serial_attached,
                        "chardev": state.serial_chardev if state.serial_attached else None,
                        "rx_cursor": len(state.serial_rx_buf),
                        "tx_bytes": state.serial_tx_bytes,
                        "rx_bytes": len(state.serial_rx_buf),
                        "lease": state.serial_lease,
                    },
                )
            elif self._serial_subpath(parsed.path) == "read":
                if not state.serial_enabled:
                    self._send_json(403, {"error": "serial console disabled"})
                    return
                since = int(qs.get("since", ["0"])[0])
                max_bytes = int(qs.get("max_bytes", ["65536"])[0])
                chunk = bytes(state.serial_rx_buf[since : since + max_bytes])
                self._send_json(
                    200,
                    {
                        "cursor": since + len(chunk),
                        "text": chunk.decode("utf-8", errors="replace"),
                        "base64": base64.b64encode(chunk).decode("ascii"),
                        "dropped_bytes": 0,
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
            qs = urllib.parse.parse_qs(parsed.query)
            if parsed.path == "/api/v1/files/upload":
                fname = self.headers.get("X-Filename") or ""
                rel_dir = qs.get("path", [""])[0].strip("/")
                rel = f"{rel_dir}/{fname}" if rel_dir else fname
                state.files[rel] = raw
                self._send_json(
                    200,
                    {
                        "ok": True,
                        "path": rel,
                        "size": len(raw),
                        "sha256": hashlib.sha256(raw).hexdigest(),
                    },
                )
                return
            body = json.loads(raw.decode("utf-8")) if raw else {}
            if parsed.path == "/api/v1/files/mkdir":
                rel = str(body.get("path", "")).strip("/")
                state.files[rel] = None
                self._send_json(200, {"ok": True, "path": rel})
                return
            if parsed.path == "/api/v1/vm/checkpoints":
                if state.checkpoint_busy:
                    self._send_json(423, {"error": "checkpoint operation in progress"})
                    return
                state.checkpoint_counter += 1
                cid = f"sq_{state.checkpoint_counter}"
                jid = f"job_save_{state.checkpoint_counter}"
                ckpt = {
                    "id": cid,
                    "tag": cid,
                    "label": body.get("label") or "",
                    "pinned": bool(body.get("pinned", False)),
                    "vm_generation": state.vm_generation,
                }
                state.checkpoints[cid] = ckpt
                state.checkpoint_jobs[jid] = {
                    "job_id": jid,
                    "kind": "save",
                    "checkpoint_id": cid,
                    "status": "succeeded",
                    "error": None,
                    "vm_generation": state.vm_generation,
                }
                self._send_json(202, {"job_id": jid, "checkpoint_id": cid, "status": "running"})
                return
            if parsed.path.startswith("/api/v1/vm/checkpoints/") and parsed.path.endswith("/restore"):
                if state.checkpoint_busy:
                    self._send_json(423, {"error": "checkpoint operation in progress"})
                    return
                cid = parsed.path[len("/api/v1/vm/checkpoints/") : -len("/restore")]
                if cid not in state.checkpoints:
                    self._send_json(404, {"error": "checkpoint not found"})
                    return
                if not body.get("allow_irreversible") or body.get("confirm_checkpoint_id") != cid:
                    self._send_json(400, {"error": "restore requires explicit confirmation"})
                    return
                if int(body.get("expected_vm_generation", -1)) != state.vm_generation:
                    self._send_json(409, {"error": "stale vm_generation"})
                    return
                state.vm_generation += 1
                state.checkpoint_counter += 1
                jid = f"job_restore_{state.checkpoint_counter}"
                state.checkpoint_jobs[jid] = {
                    "job_id": jid,
                    "kind": "restore",
                    "checkpoint_id": cid,
                    "status": "succeeded",
                    "error": None,
                    "clock_sync": "unverified",
                    "vm_generation": state.vm_generation,
                }
                self._send_json(202, {"job_id": jid, "checkpoint_id": cid, "status": "running"})
                return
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
                state.input_calls.append((parsed.path, body))
                if state.plan_script:
                    reply = state.plan_script.pop(0)
                else:
                    reply = {"status": "completed", "plan_id": body.get("plan_id", "p1")}
                self._send_json(200, reply)
            elif parsed.path in (
                "/api/v1/mouse/move",
                "/api/v1/mouse/click",
                "/api/v1/mouse/drag",
                "/api/v1/mouse/scroll",
                "/api/v1/touch",
                "/api/v1/keyboard/key",
                "/api/v1/keyboard/type",
                "/api/v1/batch",
            ):
                state.input_calls.append((parsed.path, body))
                self._send_json(200, {"ok": True})
            elif parsed.path == "/api/v1/plan/resume":
                state.resume_calls.append(body)
                if state.resume_script:
                    reply = state.resume_script.pop(0)
                else:
                    reply = {"status": "completed", "plan_id": "p1"}
                self._send_json(200, reply)
            elif self._serial_subpath(parsed.path) == "lease":
                if not state.serial_enabled:
                    self._send_json(403, {"error": "serial console disabled"})
                    return
                owner = str(body.get("owner") or "unknown")
                ttl_ms = min(300000, max(1000, int(body.get("ttl_ms", 60000))))
                req_id = body.get("lease_id")
                if state.serial_lease is not None:
                    if req_id and req_id == state.serial_lease["lease_id"]:
                        state.serial_lease["expires_in_ms"] = ttl_ms
                        self._send_json(200, dict(state.serial_lease))
                        return
                    self._send_json(
                        409,
                        {"error": f"serial lease already held by {state.serial_lease['owner']}"},
                    )
                    return
                state.serial_lease_counter += 1
                state.serial_lease = {
                    "lease_id": f"lease-{state.serial_lease_counter}",
                    "owner": owner,
                    "expires_in_ms": ttl_ms,
                }
                self._send_json(200, dict(state.serial_lease))
            elif self._serial_subpath(parsed.path) == "write":
                if not self._require_serial_lease(body):
                    return
                if "text" in body:
                    data = str(body["text"]).encode("utf-8")
                elif "base64" in body:
                    data = base64.b64decode(body["base64"])
                else:
                    self._send_json(400, {"error": "missing text or base64"})
                    return
                state.serial_writes.append(data)
                state.serial_tx_bytes += len(data)
                state.serial_rx_buf.extend(data)
                self._send_json(
                    200,
                    {"written": len(data), "rx_cursor": len(state.serial_rx_buf)},
                )
            elif self._serial_subpath(parsed.path) == "break":
                if not self._require_serial_lease(body):
                    return
                state.serial_breaks += 1
                self._send_json(200, {"sent": True})
            elif self._serial_subpath(parsed.path) == "exec":
                if not self._require_serial_lease(body):
                    return
                state.serial_execs.append(dict(body))
                if state.serial_fail_next_exec:
                    state.serial_fail_next_exec = False
                    self._send_json(500, {"error": "simulated serial exec failure"})
                    return
                cmd = str(body.get("command", ""))
                self._send_json(
                    200,
                    {
                        "ok": True,
                        "exit_code": 0,
                        "output": f"ran:{cmd}\n",
                        "duration_ms": 12,
                        "timed_out": False,
                    },
                )
            elif self._serial_subpath(parsed.path) == "bootstrap":
                if not self._require_serial_lease(body):
                    return
                state.serial_bootstraps.append(dict(body))
                os_name = str(body.get("os", "linux"))
                shell = str(
                    body.get("shell")
                    or ("powershell" if os_name == "windows" else "zsh" if os_name == "macos" else "sh")
                )
                self._send_json(
                    200,
                    {
                        "ok": True,
                        "os": os_name,
                        "shell": shell,
                        "ready": True,
                        "detail": "__SQ_READY__",
                    },
                )
            else:
                self._send_json(404, {"error": "not found"})

        def do_PUT(self) -> None:  # noqa: N802
            self._record_conn()
            if not self._check_auth():
                return
            raw = self._read_body()
            parsed = urllib.parse.urlsplit(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            if parsed.path == "/api/v1/files/upload":
                fname = self.headers.get("X-Filename") or ""
                rel_dir = qs.get("path", [""])[0].strip("/")
                rel = f"{rel_dir}/{fname}" if rel_dir else fname
                state.files[rel] = raw
                self._send_json(
                    200,
                    {
                        "ok": True,
                        "path": rel,
                        "size": len(raw),
                        "sha256": hashlib.sha256(raw).hexdigest(),
                    },
                )
            else:
                self._send_json(404, {"error": "not found"})

        def do_PATCH(self) -> None:  # noqa: N802
            self._record_conn()
            if not self._check_auth():
                return
            raw = self._read_body()
            parsed = urllib.parse.urlsplit(self.path)
            body = json.loads(raw.decode("utf-8")) if raw else {}
            if parsed.path.startswith("/api/v1/vm/checkpoints/"):
                cid = parsed.path[len("/api/v1/vm/checkpoints/") :]
                ckpt = state.checkpoints.get(cid)
                if ckpt is None:
                    self._send_json(404, {"error": "checkpoint not found"})
                    return
                if "label" in body:
                    ckpt["label"] = body["label"]
                if "pinned" in body:
                    ckpt["pinned"] = bool(body["pinned"])
                self._send_json(200, {"checkpoint": ckpt})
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
            elif parsed.path == "/api/v1/files/item":
                rel = qs.get("path", [""])[0].strip("/")
                if rel in state.files:
                    del state.files[rel]
                    self._send_json(200, {"ok": True})
                else:
                    self._send_json(404, {"error": "not found"})
            elif parsed.path.startswith("/api/v1/vm/checkpoints/"):
                cid = parsed.path[len("/api/v1/vm/checkpoints/") :]
                raw = self._read_body()
                body = json.loads(raw.decode("utf-8")) if raw else {}
                if not body.get("allow_irreversible"):
                    self._send_json(400, {"error": "delete requires allow_irreversible"})
                    return
                if cid not in state.checkpoints:
                    self._send_json(404, {"error": "checkpoint not found"})
                    return
                del state.checkpoints[cid]
                state.checkpoint_counter += 1
                jid = f"job_del_{state.checkpoint_counter}"
                state.checkpoint_jobs[jid] = {
                    "job_id": jid,
                    "kind": "delete",
                    "checkpoint_id": cid,
                    "status": "succeeded",
                    "error": None,
                    "vm_generation": state.vm_generation,
                }
                self._send_json(202, {"job_id": jid, "checkpoint_id": cid, "status": "running"})
            elif self._serial_subpath(parsed.path) == "lease":
                raw = self._read_body()
                body = json.loads(raw.decode("utf-8")) if raw else {}
                lid = body.get("lease_id") or qs.get("lease_id", [""])[0]
                if state.serial_lease is not None and state.serial_lease["lease_id"] == lid:
                    state.serial_lease = None
                    self._send_json(200, {"released": True})
                else:
                    self._send_json(200, {"released": False})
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
                "desktop_capabilities",
                "desktop_ui_tree",
                "desktop_crop",
                "desktop_plan",
                "desktop_mouse_move",
                "desktop_mouse_click",
                "desktop_mouse_drag",
                "desktop_mouse_scroll",
                "desktop_touch",
                "desktop_key",
                "desktop_type",
                "desktop_batch",
                "desktop_resume",
                "desktop_screenshot",
                "desktop_clipboard_get",
                "desktop_clipboard_set",
                "desktop_upload",
                "desktop_wait_stable",
                "desktop_find_template",
                "serial_status",
                "serial_lease",
                "serial_read",
                "serial_write",
                "serial_exec",
                "serial_bootstrap",
                "files_list",
                "files_upload",
                "files_download",
                "files_mkdir",
                "files_delete",
                "files_upload_from_path",
                "files_download_to_path",
                "vm_checkpoint_capabilities",
                "vm_checkpoint_list",
                "vm_checkpoint_create",
                "vm_checkpoint_restore",
                "vm_checkpoint_delete",
                "vm_checkpoint_update",
                "vm_checkpoint_job",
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


class SerialConsoleTests(unittest.TestCase):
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

    def test_client_serial_lease_lifecycle_and_409_contention(self) -> None:
        status = self.client.serial_status()
        self.assertTrue(status["enabled"])
        self.assertTrue(status["attached"])
        self.assertEqual(status["chardev"], "org.qemu.console.serial.0")
        self.assertIsNone(status["lease"])

        lease = self.client.serial_lease_acquire(owner="agent-a", ttl_ms=30000)
        lid = lease["lease_id"]
        self.assertEqual(lease["owner"], "agent-a")

        # Renewing with the active lease_id succeeds
        renewed = self.client.serial_lease_acquire(owner="agent-a", ttl_ms=45000, lease_id=lid)
        self.assertEqual(renewed["lease_id"], lid)
        self.assertEqual(renewed["expires_in_ms"], 45000)

        # Competing owner gets 409 Conflict
        with self.assertRaises(AutomationError) as ctx:
            self.client.serial_lease_acquire(owner="agent-b", ttl_ms=30000)
        self.assertEqual(ctx.exception.status, 409)

        # Releasing clears the lease
        rel = self.client.serial_lease_release(lid)
        self.assertTrue(rel["released"])
        self.assertIsNone(self.state.serial_lease)

    def test_client_serial_read_write_break_exec_and_bootstrap_auto_lease(self) -> None:
        # 1. Read initial UART prompt
        r0 = self.client.serial_read(since=0, wait_ms=0, max_bytes=1024)
        self.assertEqual(r0["text"], "login: ")
        self.assertEqual(r0["cursor"], 7)

        # 2. Write text and base64 with auto-lease (lease is released automatically)
        w1 = self.client.serial_write(text="root\n")
        self.assertEqual(w1["written"], 5)
        self.assertIsNone(self.state.serial_lease)

        w2 = self.client.serial_write(base64_data=base64.b64encode(b"\x03").decode("ascii"))
        self.assertEqual(w2["written"], 1)
        self.assertIsNone(self.state.serial_lease)
        self.assertEqual(self.state.serial_writes, [b"root\n", b"\x03"])

        with self.assertRaises(ValueError):
            self.client.serial_write()
        with self.assertRaises(ValueError):
            self.client.serial_write(text="a", base64_data="YQ==")

        # 3. Break with auto-lease
        brk = self.client.serial_break()
        self.assertTrue(brk["sent"])
        self.assertEqual(self.state.serial_breaks, 1)
        self.assertIsNone(self.state.serial_lease)

        # 4. One-call serial_exec auto-acquires and releases lease
        ex = self.client.serial_exec("uname -a", shell="posix", timeout_ms=5000)
        self.assertTrue(ex["ok"])
        self.assertEqual(ex["exit_code"], 0)
        self.assertEqual(ex["output"], "ran:uname -a\n")
        self.assertIsNone(self.state.serial_lease)

        # 5. Auto-acquired lease is STILL released when exec fails with HTTP 500
        self.state.serial_fail_next_exec = True
        with self.assertRaises(AutomationError) as ctx:
            self.client.serial_exec("boom")
        self.assertEqual(ctx.exception.status, 500)
        self.assertIsNone(self.state.serial_lease)

        # 6. Explicit lease_id is preserved across serial_bootstrap and serial_exec
        explicit = self.client.serial_lease_acquire(owner="sticky-agent", ttl_ms=60000)["lease_id"]
        boot = self.client.serial_bootstrap(
            "windows",
            lease_id=explicit,
            shell="powershell",
            idle_timeout_secs=180,
            ready_timeout_ms=10000,
        )
        self.assertTrue(boot["ok"])
        self.assertTrue(boot["ready"])
        self.assertEqual(boot["shell"], "powershell")
        self.assertIsNotNone(self.state.serial_lease)
        self.assertEqual(self.state.serial_lease["lease_id"], explicit)

        ex2 = self.client.serial_exec("whoami", lease_id=explicit, shell="powershell")
        self.assertEqual(ex2["output"], "ran:whoami\n")
        self.assertEqual(self.state.serial_lease["lease_id"], explicit)
        self.client.serial_lease_release(explicit)
        self.assertIsNone(self.state.serial_lease)

    def test_mcp_serial_tools_end_to_end_and_validation(self) -> None:
        mcp = McpServer(self.client, stderr=io.StringIO())

        def call(req_id: int, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], bool]:
            resp = mcp.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }
            )
            assert resp is not None
            result = resp["result"]
            payload = json.loads(result["content"][0]["text"])
            return payload, bool(result.get("isError", False))

        # 1. serial_status
        st, is_err = call(1, "serial_status", {})
        self.assertFalse(is_err)
        self.assertTrue(st["enabled"])
        self.assertTrue(st["attached"])

        # 2. serial_exec one-call (auto-acquires and releases lease)
        ex, is_err = call(2, "serial_exec", {"command": "id -u", "shell": "posix", "timeout_ms": 5000})
        self.assertFalse(is_err)
        self.assertEqual(ex["exit_code"], 0)
        self.assertEqual(ex["output"], "ran:id -u\n")
        self.assertIsNone(self.state.serial_lease)

        # 3. serial_bootstrap one-call (macos -> default zsh)
        boot, is_err = call(3, "serial_bootstrap", {"os": "macos", "idle_timeout_secs": 120})
        self.assertFalse(is_err)
        self.assertTrue(boot["ready"])
        self.assertEqual(boot["os"], "macos")
        self.assertEqual(boot["shell"], "zsh")
        self.assertIsNone(self.state.serial_lease)

        # 4. serial_lease acquire + 409 contention + serial_write (text + send_break) + release
        acq, is_err = call(4, "serial_lease", {"action": "acquire", "owner": "mcp-1", "ttl_ms": 30000})
        self.assertFalse(is_err)
        lid = acq["lease_id"]

        conflict, is_err = call(5, "serial_lease", {"action": "acquire", "owner": "mcp-2"})
        self.assertTrue(is_err)
        self.assertIn("409", conflict["error"])

        wr, is_err = call(6, "serial_write", {"lease_id": lid, "text": "echo hi\n"})
        self.assertFalse(is_err)
        self.assertEqual(wr["written"], 8)

        brk, is_err = call(7, "serial_write", {"lease_id": lid, "send_break": True})
        self.assertFalse(is_err)
        self.assertTrue(brk["sent"])

        rd, is_err = call(8, "serial_read", {"since": 0, "wait_ms": 0, "max_bytes": 1024})
        self.assertFalse(is_err)
        self.assertIn("echo hi\n", rd["text"])

        rel, is_err = call(9, "serial_lease", {"action": "release", "lease_id": lid})
        self.assertFalse(is_err)
        self.assertTrue(rel["released"])

        # 5. Validation errors return isError=True cleanly
        _, err_bad_action = call(10, "serial_lease", {"action": "explode"})
        self.assertTrue(err_bad_action)
        _, err_bad_write = call(11, "serial_write", {"send_break": True, "text": "nope"})
        self.assertTrue(err_bad_write)
        _, err_empty_cmd = call(12, "serial_exec", {"command": ""})
        self.assertTrue(err_empty_cmd)
        _, err_missing_os = call(13, "serial_bootstrap", {})
        self.assertTrue(err_missing_os)

        # 6. Verify canonical /v1/serial/* paths were used by AutomationClient
        serial_paths = [p for _m, p in self.state.requests if "/serial/" in p]
        self.assertTrue(serial_paths)
        self.assertTrue(all(p.startswith("/v1/serial/") for p in serial_paths))


class FilesCapabilitiesAndAuthTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state = _MockAutomationState(require_auth=True)
        self.server = _ThreadedHTTPServer(("127.0.0.1", 0), _make_handler(self.state))
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.client = AutomationClient(
            base_url=f"http://127.0.0.1:{self.port}",
            token=TEST_TOKEN,
            timeout=5.0,
        )

    def tearDown(self) -> None:
        self.client.close()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)

    def test_mcp_initialize_includes_hybrid_instructions_and_files_tools(self) -> None:
        mcp = McpServer(self.client, stderr=io.StringIO())
        init = mcp.handle_message({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        assert init is not None
        self.assertIn("desktop_capabilities", init["result"]["instructions"])
        self.assertIn("serial_exec", init["result"]["instructions"])

        tools_resp = mcp.handle_message({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        assert tools_resp is not None
        names = {t["name"] for t in tools_resp["result"]["tools"]}
        for expected in (
            "desktop_capabilities",
            "files_list",
            "files_upload",
            "files_download",
            "files_mkdir",
            "files_delete",
        ):
            self.assertIn(expected, names)

    def test_mcp_capabilities_and_files_crud_roundtrip(self) -> None:
        mcp = McpServer(self.client, stderr=io.StringIO())

        def call(req_id: int, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], bool]:
            resp = mcp.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }
            )
            assert resp is not None
            result = resp["result"]
            return json.loads(result["content"][0]["text"]), bool(result.get("isError", False))

        # Health + Capabilities
        self.assertTrue(self.client.health()["ok"])
        caps, is_err = call(1, "desktop_capabilities", {})
        self.assertFalse(is_err)
        self.assertTrue(caps["serial_enabled"])
        self.assertEqual(caps["files_mode"], "both")

        # mkdir -> upload -> list -> download (text + base64 + sha256) -> delete
        mk, is_err = call(2, "files_mkdir", {"path": "docs"})
        self.assertFalse(is_err)
        self.assertTrue(mk["ok"])

        up, is_err = call(3, "files_upload", {"filename": "hello.txt", "path": "docs", "content_text": "hello world"})
        self.assertFalse(is_err)
        self.assertEqual(up["path"], "docs/hello.txt")
        self.assertEqual(up["size"], 11)
        self.assertEqual(up["sha256"], hashlib.sha256(b"hello world").hexdigest())

        ls, is_err = call(4, "files_list", {"path": "docs"})
        self.assertFalse(is_err)
        self.assertEqual(len(ls["entries"]), 1)
        self.assertEqual(ls["entries"][0]["name"], "hello.txt")

        dl_txt, is_err = call(5, "files_download", {"path": "docs/hello.txt", "as_text": True})
        self.assertFalse(is_err)
        self.assertEqual(dl_txt["text"], "hello world")
        self.assertEqual(dl_txt["sha256"], hashlib.sha256(b"hello world").hexdigest())
        self.assertFalse(dl_txt["truncated"])

        dl_b64, is_err = call(6, "files_download", {"path": "docs/hello.txt", "max_bytes": 5})
        self.assertFalse(is_err)
        self.assertTrue(dl_b64["truncated"])
        self.assertEqual(base64.b64decode(dl_b64["base64"]), b"hello")

        # 3. Streaming 64 KiB upload/download from/to path + MCP_FILES_ALLOWED_ROOTS
        with tempfile.TemporaryDirectory() as td:
            src_path = os.path.join(td, "big.bin")
            dst_path = os.path.join(td, "big_out.bin")
            raw_data = os.urandom(200_000)  # > 3x 64 KiB chunks
            with open(src_path, "wb") as fh:
                fh.write(raw_data)
            want_sha = hashlib.sha256(raw_data).hexdigest()

            up_s = self.client.files_upload_from_path(src_path, path="stream", overwrite=True, allowed_roots=[td])
            self.assertEqual(up_s["path"], "stream/big.bin")
            self.assertEqual(up_s["size"], len(raw_data))
            self.assertEqual(up_s["sha256"], want_sha)

            dl_s = self.client.files_download_to_path("stream/big.bin", dst_path, allowed_roots=[td])
            self.assertTrue(dl_s["ok"])
            self.assertEqual(dl_s["sha256"], want_sha)
            with open(dst_path, "rb") as fh:
                self.assertEqual(fh.read(), raw_data)

            # Enforce allowed_roots rejection (outside root AND fail-closed when unset/empty: T2-04)
            with self.assertRaises(ValueError):
                self.client.files_upload_from_path(src_path, allowed_roots=["/nonexistent_jail_root"])
            with self.assertRaises(ValueError):
                self.client.files_upload_from_path(src_path, allowed_roots=[])
            with self.assertRaises(ValueError):
                self.client.files_download_to_path("stream/big.bin", dst_path, allowed_roots=[])

            # Bounded inline files_download stops reading at max_bytes + 1 (T2-03)
            bounded_raw, _hdrs = self.client.files_download("stream/big.bin", max_bytes=32)
            self.assertEqual(len(bounded_raw), 33)

            # Explicit overwrite=false is always transmitted on PUT /api/v1/files/upload (T2-11)
            self.state.requests.clear()
            self.client.files_upload_from_path(src_path, path="stream", overwrite=False, allowed_roots=[td])
            put_reqs = [p for m, p in self.state.requests if m == "PUT" and "/files/upload" in p]
            self.assertTrue(put_reqs and "overwrite=false" in put_reqs[-1])

        # 4. Tier 1 Checkpoints MCP end-to-end (capabilities, create, job, update, 409 stale gen, restore, delete)
        ccaps, is_err = call(20, "vm_checkpoint_capabilities", {})
        self.assertFalse(is_err)
        self.assertTrue(ccaps["full"]["available"])
        self.assertEqual(ccaps["vm_generation"], 1)

        created, is_err = call(21, "vm_checkpoint_create", {"label": "before-upgrade", "pinned": False})
        self.assertFalse(is_err)
        cid = created["checkpoint_id"]
        job = call(22, "vm_checkpoint_job", {"job_id": created["job_id"]})[0]
        self.assertEqual(job["status"], "succeeded")

        upd, is_err = call(23, "vm_checkpoint_update", {"checkpoint_id": cid, "pinned": True, "label": "golden"})
        self.assertFalse(is_err)
        self.assertTrue(upd["checkpoint"]["pinned"])

        # Irreversible gate enforced locally
        _, err_no_irrev = call(
            24,
            "vm_checkpoint_restore",
            {"checkpoint_id": cid, "confirm_checkpoint_id": cid, "expected_vm_generation": 1, "allow_irreversible": False},
        )
        self.assertTrue(err_no_irrev)

        # Stale generation returns 409
        stale, is_err = call(
            25,
            "vm_checkpoint_restore",
            {"checkpoint_id": cid, "confirm_checkpoint_id": cid, "expected_vm_generation": 99, "allow_irreversible": True},
        )
        self.assertTrue(is_err)
        self.assertEqual(stale["status"], 409)

        # Valid restore succeeds and bumps vm_generation -> 2
        restored, is_err = call(
            26,
            "vm_checkpoint_restore",
            {"checkpoint_id": cid, "confirm_checkpoint_id": cid, "expected_vm_generation": 1, "allow_irreversible": True},
        )
        self.assertFalse(is_err)
        rjob, is_err = call(27, "vm_checkpoint_job", {"job_id": restored["job_id"]})
        self.assertFalse(is_err)
        self.assertEqual(rjob["vm_generation"], 2)
        self.assertEqual(rjob["clock_sync"], "unverified")

        # Delete requires allow_irreversible=True
        _, err_del = call(28, "vm_checkpoint_delete", {"checkpoint_id": cid, "allow_irreversible": False})
        self.assertTrue(err_del)
        deleted, is_err = call(29, "vm_checkpoint_delete", {"checkpoint_id": cid, "allow_irreversible": True})
        self.assertFalse(is_err)
        self.assertEqual(deleted["checkpoint_id"], cid)

    def test_unix_socket_forwards_bearer_token_when_configured(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock_path = os.path.join(td, "auto.sock")
            unix_state = _MockAutomationState(require_auth=True)
            srv = _UnixStreamHTTPServer(sock_path, _make_handler(unix_state))
            t = threading.Thread(target=srv.serve_forever, daemon=True)
            t.start()
            try:
                client = AutomationClient.from_env(
                    {"AUTOMATION_SOCKET": sock_path, "AUTOMATION_TOKEN": TEST_TOKEN}
                )
                try:
                    st = client.serial_status()
                    self.assertTrue(st["enabled"])
                    self.assertEqual(unix_state.last_auth_header, f"Bearer {TEST_TOKEN}")
                finally:
                    client.close()
            finally:
                srv.shutdown()
                srv.server_close()
                t.join(timeout=2.0)

    def test_humanize_flag_forwarding_and_omission(self) -> None:
        mcp = McpServer(self.client, stderr=io.StringIO())

        def call(req_id: int, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], bool]:
            resp = mcp.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }
            )
            assert resp is not None
            result = resp["result"]
            return json.loads(result["content"][0]["text"]), bool(result.get("isError", False))

        tool_cases: list[tuple[str, str, dict[str, Any]]] = [
            ("desktop_mouse_move", "/api/v1/mouse/move", {"x": 100, "y": 200}),
            ("desktop_mouse_click", "/api/v1/mouse/click", {"x": 100, "y": 200}),
            ("desktop_mouse_drag", "/api/v1/mouse/drag", {"from": [10, 20], "to": [300, 400]}),
            ("desktop_mouse_scroll", "/api/v1/mouse/scroll", {"x": 100, "y": 200, "dy": -3}),
            ("desktop_key", "/api/v1/keyboard/key", {"key": "Return"}),
            ("desktop_type", "/api/v1/keyboard/type", {"text": "hello"}),
            ("desktop_batch", "/api/v1/batch", {"actions": [{"op": "sleep", "ms": 5}]}),
            ("desktop_plan", "/api/v1/plan", {"steps": [{"op": "wait_stable"}]}),
        ]

        req_id = 100
        for tool_name, expected_path, base_args in tool_cases:
            # 1. Omitted -> "humanize" MUST NOT appear in JSON payload (backwards compat)
            self.state.input_calls.clear()
            _, is_err = call(req_id, tool_name, dict(base_args))
            req_id += 1
            self.assertFalse(is_err, f"{tool_name} failed without humanize")
            path, body = self.state.input_calls[-1]
            self.assertEqual(path, expected_path)
            self.assertNotIn("humanize", body)

            # 2. humanize=True -> forwarded as true
            args_true = dict(base_args, humanize=True)
            _, is_err = call(req_id, tool_name, args_true)
            req_id += 1
            self.assertFalse(is_err, f"{tool_name} failed with humanize=True")
            _, body = self.state.input_calls[-1]
            self.assertIs(body.get("humanize"), True)

            # 3. humanize=False -> forwarded as false
            args_false = dict(base_args, humanize=False)
            _, is_err = call(req_id, tool_name, args_false)
            req_id += 1
            self.assertFalse(is_err, f"{tool_name} failed with humanize=False")
            _, body = self.state.input_calls[-1]
            self.assertIs(body.get("humanize"), False)

        # Non-boolean humanize rejected cleanly
        _, is_err = call(req_id, "desktop_mouse_move", {"x": 1, "y": 2, "humanize": "yes"})
        self.assertTrue(is_err)

    def test_hid_input_strict_validation_and_unknown_keys(self) -> None:
        mcp = McpServer(self.client, stderr=io.StringIO())

        def call(req_id: int, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], bool]:
            resp = mcp.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }
            )
            assert resp is not None
            result = resp["result"]
            return json.loads(result["content"][0]["text"]), bool(result.get("isError", False))

        self.state.input_calls.clear()
        invalid_cases: list[tuple[str, dict[str, Any], str]] = [
            # Bool-as-int rejection (T2-01)
            ("desktop_mouse_move", {"x": True, "y": 10}, "x"),
            ("desktop_mouse_move", {"x": 10, "y": 20, "steps": False}, "steps"),
            ("desktop_mouse_move", {"x": 10, "y": 20, "console_idx": True}, "console_idx"),
            ("desktop_mouse_click", {"x": 10, "y": 20, "count": True}, "count"),
            ("desktop_mouse_click", {"x": 10, "y": 20, "hold_ms": False}, "hold_ms"),
            ("desktop_mouse_drag", {"from": [True, 10], "to": [20, 30]}, "from[0]"),
            ("desktop_mouse_drag", {"from": [10, 10], "to": [20, False]}, "to[1]"),
            ("desktop_mouse_scroll", {"x": 10, "y": 20, "dy": True}, "dy"),
            ("desktop_mouse_scroll", {"x": 10, "y": 20, "dx": False}, "dx"),
            ("desktop_key", {"key": "Return", "hold_ms": True}, "hold_ms"),
            ("desktop_type", {"text": "hi", "key_delay_ms": True}, "key_delay_ms"),
            ("desktop_type", {"text": "hi", "paste": "yes"}, "paste"),
            ("desktop_batch", {"actions": [{"op": "sleep", "ms": 1}], "console_idx": True}, "console_idx"),
            # Bounds enforcement (T2-01)
            ("desktop_mouse_scroll", {"x": 10, "y": 20, "dy": 2147483647, "humanize": True}, "dy"),
            ("desktop_mouse_scroll", {"x": 10, "y": 20, "dy": 101}, "dy"),
            ("desktop_mouse_scroll", {"x": 10, "y": 20, "dx": -101}, "dx"),
            ("desktop_mouse_click", {"x": 10, "y": 20, "count": 0}, "count"),
            ("desktop_mouse_click", {"x": 10, "y": 20, "count": 6}, "count"),
            ("desktop_mouse_click", {"x": 10, "y": 20, "hold_ms": -1}, "hold_ms"),
            ("desktop_mouse_click", {"x": 10, "y": 20, "hold_ms": 5001}, "hold_ms"),
            ("desktop_mouse_move", {"x": 10, "y": 20, "steps": 0}, "steps"),
            ("desktop_mouse_move", {"x": 10, "y": 20, "steps": 257}, "steps"),
            ("desktop_mouse_move", {"x": 10, "y": 20, "duration_ms": 5001}, "duration_ms"),
            ("desktop_key", {"key": "a", "action": "hold"}, "action"),
            ("desktop_key", {"key": "a", "hold_ms": 5001}, "hold_ms"),
            ("desktop_type", {"text": "hi", "key_delay_ms": 501}, "key_delay_ms"),
            ("desktop_type", {"text": "x" * 4097}, "4096"),
            ("desktop_type", {"text": "hi", "paste_fallback": "maybe"}, "paste_fallback"),
            ("desktop_touch", {"mode": "wave", "x": 10, "y": 20}, "mode"),
            ("desktop_touch", {"x": 10, "y": 20, "expected_frame": -1}, "expected_frame"),
            ("desktop_touch", {"x": 10, "y": 20, "region_tol": 1.5}, "region_tol"),
            ("desktop_touch", {"x": 10, "y": 20, "settle": {"bad_key": 1}}, "settle"),
            ("desktop_key", {"key": "volumeup", "settle": {"timeout_ms": 30001}}, "timeout_ms"),
            ("desktop_batch", {"actions": [{"op": "sleep", "ms": 1}] * 65}, "64"),
            ("desktop_batch", {"actions": ["not-a-dict"]}, "actions[0]"),
            # Unknown top-level argument rejection (T2-07 additionalProperties: False)
            ("desktop_mouse_move", {"x": 10, "y": 20, "humanized": True}, "humanized"),
            ("desktop_info", {"unexpected": 1}, "unexpected"),
        ]

        for idx, (tool_name, args, expected_substr) in enumerate(invalid_cases, start=200):
            payload, is_err = call(idx, tool_name, args)
            self.assertTrue(is_err, f"{tool_name} should reject {args!r}")
            self.assertIn(expected_substr, payload.get("error", ""), f"unexpected error for {tool_name}: {payload}")

        # None of the invalid calls should have reached the HTTP server
        self.assertEqual(self.state.input_calls, [])

        # Direct AutomationClient validation also fails closed before HTTP
        with self.assertRaises(ValueError):
            self.client.mouse_scroll(10, 20, dy=True)  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            self.client.mouse_scroll(10, 20, dy=101)
        with self.assertRaises(ValueError):
            self.client.keyboard_key("a", action="invalid")
        with self.assertRaises(ValueError):
            self.client.batch(["not-a-mapping"])  # type: ignore[list-item]
        self.assertEqual(self.state.input_calls, [])

    def test_mcp_touch_and_frame_guard_paste_fallback_forwarding(self) -> None:
        server = McpServer(self.client, stderr=io.StringIO())
        self.state.input_calls.clear()

        def call(req_id: int, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], bool]:
            resp = server.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }
            )
            assert resp is not None and "result" in resp
            res = resp["result"]
            return json.loads(res["content"][0]["text"]), bool(res.get("isError", False))

        _, is_err = call(
            1,
            "desktop_touch",
            {
                "mode": "tap",
                "x": 120,
                "y": 340,
                "expected_frame": 7,
                "region_tol": 0.05,
                "settle": {"first_ms": 500, "quiet_ms": 200, "timeout_ms": 2000},
            },
        )
        self.assertFalse(is_err)
        _, is_err = call(
            2,
            "desktop_type",
            {
                "text": "你好\n",
                "paste_fallback": "auto",
                "expected_frame": 8,
                "settle": {"first_ms": 300, "quiet_ms": 100, "timeout_ms": 1000},
            },
        )
        self.assertFalse(is_err)
        _, is_err = call(
            3,
            "desktop_key",
            {
                "key": "volup",
                "expected_frame": 9,
                "region_tol": 0.1,
            },
        )
        self.assertFalse(is_err)

        self.assertEqual(len(self.state.input_calls), 3)
        self.assertEqual(self.state.input_calls[0][0], "/api/v1/touch")
        self.assertEqual(self.state.input_calls[0][1]["expected_frame"], 7)
        self.assertEqual(self.state.input_calls[0][1]["region_tol"], 0.05)
        self.assertEqual(
            self.state.input_calls[0][1]["settle"],
            {"first_ms": 500, "quiet_ms": 200, "timeout_ms": 2000},
        )
        self.assertEqual(self.state.input_calls[1][0], "/api/v1/keyboard/type")
        self.assertEqual(self.state.input_calls[1][1]["paste_fallback"], "auto")
        self.assertEqual(self.state.input_calls[1][1]["expected_frame"], 8)
        self.assertEqual(self.state.input_calls[2][0], "/api/v1/keyboard/key")
        self.assertEqual(self.state.input_calls[2][1]["key"], "volup")
        self.assertEqual(self.state.input_calls[2][1]["expected_frame"], 9)
        self.assertEqual(self.state.input_calls[2][1]["region_tol"], 0.1)


if __name__ == "__main__":
    unittest.main()
