#!/usr/bin/env python3
"""Zero-dependency MCP (JSON-RPC 2.0 over stdio) server for selkies-qemu's :9090 API.

All protocol traffic travels on stdout as newline-delimited JSON-RPC 2.0 messages.
Diagnostics are written strictly to stderr so stdout is never corrupted.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import sys
from typing import Any, BinaryIO, Callable, Mapping, TextIO

try:
    from .client import AutomationClient, AutomationError
except ImportError:  # Direct script execution: python3 tools/automation-mcp/selkies_mcp.py
    from client import AutomationClient, AutomationError  # type: ignore[no-redef]


SUPPORTED_PROTOCOL_VERSIONS = ("2025-03-26", "2024-11-05")
DEFAULT_PROTOCOL_VERSION = "2024-11-05"
SERVER_NAME = "selkies-qemu-automation"
SERVER_VERSION = "1.6.1"


TOOLS_SCHEMA: list[dict[str, Any]] = [
    {
        "name": "desktop_info",
        "description": "Return display geometry, backend, active input transport, frame_seq, frame_age_ms, and selkies-qemu version.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_ui_tree",
        "description": "Return a token-efficient ui.1 structured UI tree or incremental delta since a previous rev.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "since": {"type": "integer", "minimum": 0, "description": "Prior rev integer for incremental diff."},
                "scope": {"type": "string", "enum": ["active", "full"], "default": "active"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 2048, "default": 256},
                "console_idx": {"type": "integer", "minimum": 0, "default": 0},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_crop",
        "description": "Return a padded, annotated JPEG/PNG crop around specific ui.1 element IDs from an exact (epoch, rev) snapshot.",
        "inputSchema": {
            "type": "object",
            "required": ["epoch", "rev"],
            "properties": {
                "epoch": {"type": "string"},
                "rev": {"type": "integer", "minimum": 0},
                "ids": {"type": "array", "items": {"type": "string"}},
                "pad": {"type": "integer", "minimum": 0, "maximum": 512, "default": 32},
                "max_edge": {"type": "integer", "minimum": 64, "maximum": 4096, "default": 1024},
                "annotate": {"type": "boolean", "default": True},
                "neutral_labels": {"type": "boolean", "default": True},
                "format": {"type": "string", "enum": ["jpeg", "png"], "default": "jpeg"},
                "quality": {"type": "integer", "minimum": 1, "maximum": 100, "default": 80},
                "console_idx": {"type": "integer", "minimum": 0, "default": 0},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_plan",
        "description": "Execute a bounded local conditional micro-plan (up to 64 steps) in one round-trip with NEEDS_DECISION and irreversible safety.",
        "inputSchema": {
            "type": "object",
            "required": ["steps"],
            "properties": {
                "steps": {"type": "array", "items": {"type": "object"}, "minItems": 1, "maxItems": 64},
                "plan_id": {"type": "string"},
                "session_id": {"type": "string"},
                "idempotency_key": {"type": "string"},
                "console_idx": {"type": "integer", "minimum": 0, "default": 0},
                "deadline_ms": {"type": "integer", "minimum": 100, "maximum": 60000, "default": 15000},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_resume",
        "description": "Atomically resume a paused NEEDS_DECISION micro-plan with choose_id, choose_point, skip, abort, or override_step.",
        "inputSchema": {
            "type": "object",
            "required": ["resume_token", "decision"],
            "properties": {
                "resume_token": {"type": "string"},
                "session_id": {"type": "string"},
                "decision": {"type": "object"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_screenshot",
        "description": "Capture a JPEG or PNG screenshot with optional crop (x, y, w, h) and integer downscale (1, 2, or 4).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "format": {"type": "string", "enum": ["jpeg", "png"], "default": "jpeg"},
                "quality": {"type": "integer", "minimum": 1, "maximum": 100, "default": 80},
                "x": {"type": "integer", "minimum": 0},
                "y": {"type": "integer", "minimum": 0},
                "w": {"type": "integer", "minimum": 1},
                "h": {"type": "integer", "minimum": 1},
                "scale": {"type": "integer", "enum": [1, 2, 4]},
                "console_idx": {"type": "integer", "minimum": 0, "default": 0},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_clipboard_get",
        "description": "Read the current guest clipboard contents (UTF-8 text or PNG base64).",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_clipboard_set",
        "description": "Write UTF-8 text or PNG base64 to the guest clipboard (provide exactly one of text or png_base64).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {"type": "string"},
                "png_base64": {"type": "string"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_upload",
        "description": "Atomically stage a file into the guest transfer directory (provide filename plus exactly one of content_base64 or content_text).",
        "inputSchema": {
            "type": "object",
            "required": ["filename"],
            "properties": {
                "filename": {"type": "string"},
                "content_base64": {"type": "string"},
                "content_text": {"type": "string"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_wait_stable",
        "description": "Wait until the framebuffer (or rect) settles within max_changed_ratio for quiet_ms.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "quiet_ms": {"type": "integer", "minimum": 1, "maximum": 30000, "default": 80},
                "timeout_ms": {"type": "integer", "minimum": 1, "maximum": 60000, "default": 5000},
                "max_changed_ratio": {"type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.002},
                "channel_tol": {"type": "integer", "minimum": 0, "maximum": 255, "default": 6},
                "rect": {"type": "array", "items": {"type": "integer"}, "minItems": 4, "maxItems": 4},
                "console_idx": {"type": "integer", "minimum": 0, "default": 0},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "desktop_find_template",
        "description": "Search the live framebuffer for a registered NCC icon/sprite template.",
        "inputSchema": {
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type": "string"},
                "threshold": {"type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.85},
                "max_matches": {"type": "integer", "minimum": 1, "maximum": 64, "default": 5},
                "region": {"type": "array", "items": {"type": "integer"}, "minItems": 4, "maxItems": 4},
                "console_idx": {"type": "integer", "minimum": 0, "default": 0},
            },
            "additionalProperties": False,
        },
    },
]


def _json_text_result(payload: Mapping[str, Any], *, is_error: bool = False) -> dict[str, Any]:
    res: dict[str, Any] = {
        "content": [
            {
                "type": "text",
                "text": json.dumps(payload, separators=(",", ":"), sort_keys=True),
            }
        ]
    }
    if is_error:
        res["isError"] = True
    return res


def _error_response(req_id: Any, code: int, message: str) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {"code": code, "message": message},
    }


def _is_valid_jsonrpc_id(value: Any) -> bool:
    return value is None or (isinstance(value, (str, int)) and not isinstance(value, bool))


def _ok_response(req_id: Any, result: Any) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "result": result,
    }


class McpServer:
    """JSON-RPC 2.0 MCP server backed by :class:`AutomationClient`."""

    def __init__(self, client: AutomationClient, *, stderr: TextIO | None = None) -> None:
        self._client = client
        self._stderr = stderr if stderr is not None else sys.stderr
        self._dispatch: dict[str, Callable[[dict[str, Any]], dict[str, Any]]] = {
            "desktop_info": self._tool_info,
            "desktop_ui_tree": self._tool_ui_tree,
            "desktop_crop": self._tool_crop,
            "desktop_plan": self._tool_plan,
            "desktop_resume": self._tool_resume,
            "desktop_screenshot": self._tool_screenshot,
            "desktop_clipboard_get": self._tool_clipboard_get,
            "desktop_clipboard_set": self._tool_clipboard_set,
            "desktop_upload": self._tool_upload,
            "desktop_wait_stable": self._tool_wait_stable,
            "desktop_find_template": self._tool_find_template,
        }

    def _log(self, msg: str) -> None:
        self._stderr.write(f"[selkies-mcp] {msg}\n")
        self._stderr.flush()

    def handle_message(self, message: Any) -> dict[str, Any] | None:
        """Process one decoded JSON-RPC message; return a response dict or ``None`` for notifications."""
        if not isinstance(message, dict) or message.get("jsonrpc") != "2.0":
            raw_id = message.get("id") if isinstance(message, dict) else None
            safe_id = raw_id if _is_valid_jsonrpc_id(raw_id) else None
            return _error_response(safe_id, -32600, "Invalid JSON-RPC 2.0 request")

        has_id = "id" in message
        req_id = message.get("id")
        if has_id and not _is_valid_jsonrpc_id(req_id):
            return _error_response(None, -32600, "Invalid JSON-RPC id (must be string, integer, or null)")

        method = message.get("method")
        if not isinstance(method, str) or not method:
            return _error_response(req_id if has_id else None, -32600, "Missing or invalid method")

        # Notifications carry no id and must not receive a response.
        if not has_id:
            return None

        params = message.get("params")
        if params is None:
            params = {}
        if not isinstance(params, dict):
            return _error_response(req_id, -32602, "params must be a JSON object")

        if method == "initialize":
            requested = params.get("protocolVersion")
            version = (
                requested
                if isinstance(requested, str) and requested in SUPPORTED_PROTOCOL_VERSIONS
                else DEFAULT_PROTOCOL_VERSION
            )
            return _ok_response(
                req_id,
                {
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
                },
            )

        if method == "ping":
            return _ok_response(req_id, {})

        if method == "tools/list":
            return _ok_response(req_id, {"tools": TOOLS_SCHEMA})

        if method == "tools/call":
            name = params.get("name")
            arguments = params.get("arguments")
            if arguments is None:
                arguments = {}
            if not isinstance(name, str) or not isinstance(arguments, dict):
                return _error_response(req_id, -32602, "tools/call requires string name and object arguments")
            handler = self._dispatch.get(name)
            if handler is None:
                return _error_response(req_id, -32602, f"Unknown tool: {name}")
            try:
                return _ok_response(req_id, handler(arguments))
            except (ValueError, TypeError, KeyError) as exc:
                return _json_tool_error(req_id, str(exc))
            except AutomationError as exc:
                err_payload: dict[str, Any] = {"error": exc.message}
                if exc.status is not None:
                    err_payload["status"] = exc.status
                if exc.body is not None:
                    err_payload["detail"] = exc.body
                return _ok_response(req_id, _json_text_result(err_payload, is_error=True))
            except Exception as exc:  # pragma: no cover - defensive boundary
                self._log(f"unexpected error in tool {name}: {exc}")
                return _error_response(req_id, -32603, "Internal tool error")

        return _error_response(req_id, -32601, f"Method not found: {method}")

    def serve_stdio(self, stdin: TextIO | BinaryIO | None = None, stdout: TextIO | None = None) -> None:
        """Serve newline-delimited JSON-RPC 2.0 messages until EOF."""
        in_stream = sys.stdin if stdin is None else stdin
        out_stream = sys.stdout if stdout is None else stdout
        for raw_line in in_stream:
            try:
                line = (
                    raw_line.decode("utf-8")
                    if isinstance(raw_line, (bytes, bytearray))
                    else raw_line
                )
            except UnicodeDecodeError as exc:
                resp = _error_response(None, -32700, f"Parse error: invalid UTF-8 ({exc.reason})")
                out_stream.write(json.dumps(resp, separators=(",", ":")) + "\n")
                out_stream.flush()
                continue
            stripped = line.strip()
            if not stripped:
                continue
            try:
                msg = json.loads(stripped)
            except json.JSONDecodeError as exc:
                resp = _error_response(None, -32700, f"Parse error: {exc.msg}")
            else:
                resp = self.handle_message(msg)
            if resp is not None:
                out_stream.write(json.dumps(resp, separators=(",", ":")) + "\n")
                out_stream.flush()

    # ---- Tool handlers ------------------------------------------------------

    def _tool_info(self, _args: dict[str, Any]) -> dict[str, Any]:
        return _json_text_result(self._client.info())

    def _tool_ui_tree(self, args: dict[str, Any]) -> dict[str, Any]:
        res = self._client.ui_tree(
            since=args.get("since"),
            scope=str(args.get("scope", "active")),
            limit=int(args.get("limit", 256)),
            console_idx=int(args.get("console_idx", 0)),
        )
        return _json_text_result(res)

    def _tool_crop(self, args: dict[str, Any]) -> dict[str, Any]:
        if "epoch" not in args or "rev" not in args:
            raise ValueError("desktop_crop requires epoch and rev")
        ids = args.get("ids")
        if ids is not None and (
            not isinstance(ids, list) or not all(isinstance(item, str) for item in ids)
        ):
            raise ValueError("ids must be an array of strings")
        capture = self._client.ui_tree_crop(
            epoch=str(args["epoch"]),
            rev=int(args["rev"]),
            ids=ids,
            pad=int(args.get("pad", 32)),
            max_edge=int(args.get("max_edge", 1024)),
            annotate=bool(args.get("annotate", True)),
            neutral_labels=bool(args.get("neutral_labels", True)),
            fmt=str(args.get("format", "jpeg")),
            quality=int(args.get("quality", 80)),
            console_idx=int(args.get("console_idx", 0)),
        )
        meta = {
            "epoch": capture.epoch,
            "rev": capture.rev,
            "width": capture.width,
            "height": capture.height,
            "crop_rect": capture.crop_rect,
            "encode_ms": capture.encode_ms,
            "label_map": [[k, v] for k, v in capture.label_map],
        }
        return {
            "content": [
                {
                    "type": "image",
                    "data": capture.to_base64(),
                    "mimeType": capture.content_type,
                },
                {
                    "type": "text",
                    "text": json.dumps(meta, separators=(",", ":"), sort_keys=True),
                },
            ]
        }

    def _tool_plan(self, args: dict[str, Any]) -> dict[str, Any]:
        steps = args.get("steps")
        if not isinstance(steps, list) or not steps:
            raise ValueError("desktop_plan requires a non-empty steps list")
        res = self._client.plan(
            steps,
            plan_id=args.get("plan_id"),
            session_id=args.get("session_id"),
            idempotency_key=args.get("idempotency_key"),
            console_idx=int(args.get("console_idx", 0)),
            deadline_ms=int(args.get("deadline_ms", 15000)),
        )
        return _json_text_result(res)

    def _tool_resume(self, args: dict[str, Any]) -> dict[str, Any]:
        token = args.get("resume_token")
        decision = args.get("decision")
        if not isinstance(token, str) or not token:
            raise ValueError("desktop_resume requires resume_token")
        if not isinstance(decision, dict):
            raise ValueError("desktop_resume requires decision object")
        res = self._client.plan_resume(
            token,
            decision,
            session_id=args.get("session_id"),
        )
        return _json_text_result(res)

    def _tool_screenshot(self, args: dict[str, Any]) -> dict[str, Any]:
        capture = self._client.screenshot(
            fmt=str(args.get("format", "jpeg")),
            quality=int(args.get("quality", 80)),
            x=args.get("x"),
            y=args.get("y"),
            w=args.get("w"),
            h=args.get("h"),
            scale=args.get("scale"),
            console_idx=int(args.get("console_idx", 0)),
        )
        meta = {
            "frame_seq": capture.frame_seq,
            "width": capture.width,
            "height": capture.height,
            "encode_ms": capture.encode_ms,
            "bytes": len(capture.data),
        }
        return {
            "content": [
                {
                    "type": "image",
                    "data": capture.to_base64(),
                    "mimeType": capture.content_type,
                },
                {
                    "type": "text",
                    "text": json.dumps(meta, separators=(",", ":"), sort_keys=True),
                },
            ]
        }

    def _tool_clipboard_get(self, _args: dict[str, Any]) -> dict[str, Any]:
        return _json_text_result(self._client.clipboard_get())

    def _tool_clipboard_set(self, args: dict[str, Any]) -> dict[str, Any]:
        return _json_text_result(
            self._client.clipboard_set(
                text=args.get("text"),
                png_base64=args.get("png_base64"),
            )
        )

    def _tool_upload(self, args: dict[str, Any]) -> dict[str, Any]:
        filename = args.get("filename")
        if not isinstance(filename, str) or not filename:
            raise ValueError("desktop_upload requires filename")
        b64 = args.get("content_base64")
        txt = args.get("content_text")
        if (b64 is None) == (txt is None):
            raise ValueError("provide exactly one of content_base64 or content_text")
        if b64 is not None:
            if not isinstance(b64, str):
                raise ValueError("content_base64 must be a string")
            try:
                content = base64.b64decode(b64, validate=True)
            except Exception as exc:
                raise ValueError(f"invalid base64 content: {exc}") from exc
        else:
            if not isinstance(txt, str):
                raise ValueError("content_text must be a string")
            content = txt.encode("utf-8")
        return _json_text_result(self._client.upload(filename, content))

    def _tool_wait_stable(self, args: dict[str, Any]) -> dict[str, Any]:
        rect = args.get("rect")
        if rect is not None and (not isinstance(rect, list) or len(rect) != 4):
            raise ValueError("rect must be a 4-integer array [x, y, w, h]")
        res = self._client.wait_stable(
            quiet_ms=int(args.get("quiet_ms", 80)),
            timeout_ms=int(args.get("timeout_ms", 5000)),
            max_changed_ratio=float(args.get("max_changed_ratio", 0.002)),
            channel_tol=int(args.get("channel_tol", 6)),
            rect=rect,
            console_idx=int(args.get("console_idx", 0)),
        )
        return _json_text_result(res)

    def _tool_find_template(self, args: dict[str, Any]) -> dict[str, Any]:
        tid = args.get("id")
        if not isinstance(tid, str) or not tid:
            raise ValueError("desktop_find_template requires id")
        region = args.get("region")
        if region is not None and (not isinstance(region, list) or len(region) != 4):
            raise ValueError("region must be a 4-integer array [x, y, w, h]")
        res = self._client.find_template(
            tid,
            threshold=float(args.get("threshold", 0.85)),
            max_matches=int(args.get("max_matches", 5)),
            region=region,
            console_idx=int(args.get("console_idx", 0)),
        )
        return _json_text_result(res)


def _json_tool_error(req_id: Any, message: str) -> dict[str, Any]:
    return _ok_response(req_id, _json_text_result({"error": message}, is_error=True))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="selkies_mcp.py",
        description="Zero-dependency MCP (JSON-RPC 2.0 over stdio) server for selkies-qemu :9090.",
    )
    parser.add_argument(
        "--url",
        default=None,
        help="Automation API HTTP(S) base URL (overrides AUTOMATION_URL/AUTOMATION_LISTEN).",
    )
    parser.add_argument(
        "--socket",
        default=None,
        help="Automation API Unix domain socket path (overrides AUTOMATION_SOCKET).",
    )
    parser.add_argument(
        "--token-env",
        default="AUTOMATION_TOKEN",
        help="Environment variable holding the Bearer token (default: AUTOMATION_TOKEN).",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=35.0,
        help="Per-request HTTP timeout in seconds (default: 35).",
    )
    args = parser.parse_args(argv)

    if args.socket and args.url:
        sys.stderr.write("[selkies-mcp] specify at most one of --socket or --url\n")
        return 2

    if args.socket:
        client = AutomationClient(socket_path=args.socket, timeout=args.timeout)
    elif args.url:
        token = (os.environ.get(args.token_env) or "").strip() or None
        client = AutomationClient(base_url=args.url, token=token, timeout=args.timeout)
    else:
        env = dict(os.environ)
        if args.token_env != "AUTOMATION_TOKEN" and args.token_env in env:
            env["AUTOMATION_TOKEN"] = env[args.token_env]
        env.setdefault("AUTOMATION_TIMEOUT", str(args.timeout))
        client = AutomationClient.from_env(env)

    server = McpServer(client)
    try:
        server.serve_stdio()
    finally:
        client.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
