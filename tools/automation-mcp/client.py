#!/usr/bin/env python3
"""Zero-dependency HTTP/1.1 keep-alive & Unix-socket client for selkies-qemu :9090 API."""

from __future__ import annotations

import base64
import hashlib
import http.client
import json
import os
import socket
import ssl
import threading
import urllib.parse
from dataclasses import dataclass
from typing import Any, Mapping, Sequence


class AutomationError(RuntimeError):
    """Typed HTTP or transport error raised by :class:`AutomationClient`."""

    def __init__(
        self,
        message: str,
        *,
        status: int | None = None,
        body: Any = None,
    ) -> None:
        super().__init__(message)
        self.status = status
        self.message = message
        self.body = body


@dataclass(frozen=True)
class ImageCapture:
    """Binary image response from ``/api/v1/screenshot`` or ``/api/v1/ui-tree/crop``."""

    data: bytes
    content_type: str
    headers: dict[str, str]
    label_map: list[tuple[str, str]]
    frame_seq: int | None = None
    width: int | None = None
    height: int | None = None
    encode_ms: int | None = None
    epoch: str | None = None
    rev: int | None = None
    crop_rect: str | None = None

    def to_base64(self) -> str:
        return base64.b64encode(self.data).decode("ascii")


class _KeepAliveHTTPConnection(http.client.HTTPConnection):
    """HTTP/1.1 connection with ``TCP_NODELAY`` for low-latency keep-alive reuse."""

    def connect(self) -> None:
        super().connect()
        if self.sock is not None:
            try:
                self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass


class _KeepAliveHTTPSConnection(http.client.HTTPSConnection):
    """HTTPS/1.1 connection with ``TCP_NODELAY`` for low-latency keep-alive reuse."""

    def connect(self) -> None:
        super().connect()
        if self.sock is not None:
            try:
                self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass


class _UnixHTTPConnection(http.client.HTTPConnection):
    """HTTP/1.1 connection over a local ``AF_UNIX`` stream socket."""

    def __init__(self, socket_path: str, timeout: float = 35.0) -> None:
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        try:
            sock.connect(self._socket_path)
        except OSError:
            sock.close()
            raise
        self.sock = sock


def _require_int(
    val: Any,
    name: str,
    *,
    min_val: int | None = None,
    max_val: int | None = None,
) -> int:
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"{name} must be an integer (got {type(val).__name__})")
    if min_val is not None and val < min_val:
        raise ValueError(f"{name} must be >= {min_val} (got {val})")
    if max_val is not None and val > max_val:
        raise ValueError(f"{name} must be <= {max_val} (got {val})")
    return val


def _require_bool(val: Any, name: str) -> bool:
    if not isinstance(val, bool):
        raise ValueError(f"{name} must be a boolean (got {type(val).__name__})")
    return val


def _opt_humanize(val: Any) -> bool | None:
    if val is None:
        return None
    return _require_bool(val, "humanize")


_VALID_KEY_ACTIONS = frozenset({"tap", "down", "up"})
_VALID_PASTE_FALLBACKS = frozenset({"auto", "never", "always"})
_VALID_TOUCH_MODES = frozenset({"tap", "swipe", "pinch", "sequence"})
_VALID_SETTLE_KEYS = frozenset({"first_ms", "quiet_ms", "timeout_ms"})


def _opt_expected_frame(val: Any) -> int | None:
    if val is None:
        return None
    return _require_int(val, "expected_frame", min_val=0)


def _opt_region_tol(val: Any) -> float | None:
    if val is None:
        return None
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        raise ValueError(f"region_tol must be a number (got {type(val).__name__})")
    fval = float(val)
    if not (0.0 <= fval <= 1.0):
        raise ValueError(f"region_tol must be in 0.0..=1.0 (got {val})")
    return fval


def _opt_settle(val: Any) -> dict[str, int] | None:
    if val is None:
        return None
    if not isinstance(val, Mapping):
        raise ValueError(f"settle must be an object (got {type(val).__name__})")
    unknown = sorted(k for k in val if k not in _VALID_SETTLE_KEYS)
    if unknown:
        raise ValueError(f"unknown settle field(s): {', '.join(str(k) for k in unknown)}")
    out: dict[str, int] = {}
    if "first_ms" in val and val["first_ms"] is not None:
        out["first_ms"] = _require_int(val["first_ms"], "settle.first_ms", min_val=0, max_val=15000)
    if "quiet_ms" in val and val["quiet_ms"] is not None:
        out["quiet_ms"] = _require_int(val["quiet_ms"], "settle.quiet_ms", min_val=0, max_val=15000)
    if "timeout_ms" in val and val["timeout_ms"] is not None:
        out["timeout_ms"] = _require_int(val["timeout_ms"], "settle.timeout_ms", min_val=0, max_val=30000)
    return out


def _apply_frame_guard(
    payload: dict[str, Any],
    *,
    expected_frame: int | None = None,
    region_tol: float | None = None,
    settle: Mapping[str, Any] | None = None,
) -> None:
    ef = _opt_expected_frame(expected_frame)
    if ef is not None:
        payload["expected_frame"] = ef
    tol = _opt_region_tol(region_tol)
    if tol is not None:
        payload["region_tol"] = tol
    st = _opt_settle(settle)
    if st is not None:
        payload["settle"] = st


def _parse_int_header(headers: Mapping[str, str], name: str) -> int | None:
    raw = headers.get(name.lower())
    if raw is None:
        return None
    try:
        return int(raw.strip())
    except ValueError:
        return None


def _parse_label_map(raw: str | None) -> list[tuple[str, str]]:
    if not raw:
        return []
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        return []
    pairs: list[tuple[str, str]] = []
    if isinstance(parsed, dict):
        for label, elem_id in parsed.items():
            pairs.append((str(label), str(elem_id)))
    elif isinstance(parsed, list):
        for item in parsed:
            if isinstance(item, (list, tuple)) and len(item) == 2:
                pairs.append((str(item[0]), str(item[1])))
            elif isinstance(item, dict) and "label" in item and "id" in item:
                pairs.append((str(item["label"]), str(item["id"])))
    return pairs


def _validate_filename(filename: str) -> str:
    if (
        not filename
        or "/" in filename
        or "\\" in filename
        or "\x00" in filename
        or filename in (".", "..")
    ):
        raise ValueError(f"invalid upload filename: {filename!r}")
    return filename


SERIAL_PATH_PREFIX = "/v1/serial"
FILES_PATH_PREFIX = "/api/v1/files"
CHECKPOINTS_PATH_PREFIX = "/api/v1/vm/checkpoints"
STREAM_CHUNK_BYTES = 65536


def _parse_allowed_roots(
    allowed_roots: Sequence[str] | None = None,
    env: Mapping[str, str] | None = None,
) -> list[str]:
    if allowed_roots is not None:
        raw_roots = list(allowed_roots)
    else:
        source = os.environ if env is None else env
        raw_env = (source.get("MCP_FILES_ALLOWED_ROOTS") or "").strip()
        raw_roots = [p.strip() for p in raw_env.split(os.pathsep) if p.strip()]
    return [os.path.realpath(r) for r in raw_roots if r]


def _validate_local_path(local_path: str, allowed_roots: Sequence[str]) -> str:
    if not local_path or "\x00" in local_path:
        raise ValueError("local_path must be a non-empty path without NUL bytes")
    if not allowed_roots:
        raise ValueError(
            "MCP_FILES_ALLOWED_ROOTS must be configured (non-empty) to allow local filesystem access"
        )
    resolved = os.path.realpath(local_path)
    for root in allowed_roots:
        try:
            if os.path.commonpath([root, resolved]) == root:
                return resolved
        except ValueError:
            continue
    raise ValueError(
        f"local_path {local_path!r} is outside MCP_FILES_ALLOWED_ROOTS"
    )


class AutomationClient:
    """Thread-safe persistent HTTP/1.1 keep-alive client for selkies-qemu ``:9090``."""

    def __init__(
        self,
        *,
        base_url: str | None = None,
        socket_path: str | None = None,
        token: str | None = None,
        timeout: float = 35.0,
        ssl_context: ssl.SSLContext | None = None,
    ) -> None:
        if socket_path and base_url:
            raise ValueError("specify only one of base_url or socket_path")
        self._socket_path = socket_path
        self._token = token or None
        self._timeout = float(timeout)
        self._ssl_context = ssl_context
        self._lock = threading.RLock()
        self._conn: http.client.HTTPConnection | None = None

        if socket_path:
            self._scheme = "unix"
            self._host = "localhost"
            self._port = 80
            self._host_header = "localhost"
            self._prefix = ""
        else:
            raw_url = (base_url or "http://127.0.0.1:9090").strip()
            if "://" not in raw_url:
                raw_url = f"http://{raw_url}"
            parsed = urllib.parse.urlsplit(raw_url)
            if parsed.scheme not in ("http", "https"):
                raise ValueError(f"unsupported URL scheme: {parsed.scheme!r}")
            if not parsed.hostname:
                raise ValueError(f"missing host in base_url: {base_url!r}")
            self._scheme = parsed.scheme
            self._host = parsed.hostname
            default_port = 443 if parsed.scheme == "https" else 80
            self._port = parsed.port or default_port
            if ":" in self._host:
                host_fmt = f"[{self._host}]"
            else:
                host_fmt = self._host
            self._host_header = (
                host_fmt if self._port == default_port else f"{host_fmt}:{self._port}"
            )
            self._prefix = parsed.path.rstrip("/")

    def __repr__(self) -> str:
        target = self._socket_path or f"{self._scheme}://{self._host_header}{self._prefix}"
        auth = "bearer" if self._token else "none"
        return f"AutomationClient(target={target!r}, auth={auth})"

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> AutomationClient:
        """Construct a client from ``AUTOMATION_SOCKET`` or ``AUTOMATION_URL``/``AUTOMATION_LISTEN``."""
        source = os.environ if env is None else env
        sock = (source.get("AUTOMATION_SOCKET") or "").strip() or None
        url = (source.get("AUTOMATION_URL") or "").strip() or None
        if not sock and not url:
            listen = (source.get("AUTOMATION_LISTEN") or "").strip()
            if listen:
                url = listen if "://" in listen else f"http://{listen}"
        token = (source.get("AUTOMATION_TOKEN") or "").strip() or None
        timeout_raw = (source.get("AUTOMATION_TIMEOUT") or "").strip()
        timeout = float(timeout_raw) if timeout_raw else 35.0
        if sock:
            return cls(socket_path=sock, token=token, timeout=timeout)
        return cls(base_url=url or "http://127.0.0.1:9090", token=token, timeout=timeout)

    def close(self) -> None:
        with self._lock:
            if self._conn is not None:
                try:
                    self._conn.close()
                finally:
                    self._conn = None

    def __enter__(self) -> AutomationClient:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def _ensure_conn(self) -> http.client.HTTPConnection:
        if self._conn is None:
            if self._socket_path is not None:
                self._conn = _UnixHTTPConnection(self._socket_path, timeout=self._timeout)
            elif self._scheme == "https":
                self._conn = _KeepAliveHTTPSConnection(
                    self._host,
                    self._port,
                    timeout=self._timeout,
                    context=self._ssl_context,
                )
            else:
                self._conn = _KeepAliveHTTPConnection(
                    self._host,
                    self._port,
                    timeout=self._timeout,
                )
        return self._conn

    def _reset_conn(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            finally:
                self._conn = None

    def _redact_text(self, text: str) -> str:
        if self._token and self._token in text:
            return text.replace(self._token, "[REDACTED]")
        return text

    def _redact_body(self, value: Any) -> Any:
        if not self._token:
            return value
        if isinstance(value, str):
            return self._redact_text(value)
        if isinstance(value, dict):
            return {k: self._redact_body(v) for k, v in value.items()}
        if isinstance(value, list):
            return [self._redact_body(v) for v in value]
        return value

    def request_raw(
        self,
        method: str,
        path: str,
        *,
        query: Mapping[str, Any] | None = None,
        body: bytes | None = None,
        content_type: str | None = None,
        extra_headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        """Issue an HTTP/1.1 request reusing the persistent keep-alive socket."""
        full_path = f"{self._prefix}{path}"
        if query:
            items = [
                (k, str(v))
                for k, v in query.items()
                if v is not None
            ]
            if items:
                full_path = f"{full_path}?{urllib.parse.urlencode(items)}"

        headers: dict[str, str] = {
            "Host": self._host_header,
            "Connection": "keep-alive",
            "Accept": "*/*",
        }
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        if content_type is not None:
            headers["Content-Type"] = content_type
        if body is not None:
            headers["Content-Length"] = str(len(body))
        if extra_headers:
            for k, v in extra_headers.items():
                headers[k] = v

        # Restrict stale keep-alive EOF retries strictly to GET requests.
        max_attempts = 2 if method == "GET" else 1
        req_timeout = self._timeout if timeout is None else max(float(timeout), self._timeout)

        with self._lock:
            last_exc: Exception | None = None
            for attempt in range(max_attempts):
                conn = self._ensure_conn()
                prev_timeout = conn.timeout
                if conn.sock is not None and req_timeout != prev_timeout:
                    conn.sock.settimeout(req_timeout)
                conn.timeout = req_timeout
                try:
                    conn.request(method, full_path, body=body, headers=headers)
                    resp = conn.getresponse()
                    raw_body = resp.read()
                    resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                    status = resp.status
                    if resp.will_close or resp_headers.get("connection", "").lower() == "close":
                        self._reset_conn()
                    elif self._conn is not None and req_timeout != prev_timeout:
                        self._conn.timeout = prev_timeout
                        if self._conn.sock is not None:
                            self._conn.sock.settimeout(prev_timeout)
                    return status, resp_headers, raw_body
                except (
                    http.client.RemoteDisconnected,
                    http.client.CannotSendRequest,
                    http.client.ResponseNotReady,
                    http.client.BadStatusLine,
                    BrokenPipeError,
                    ConnectionResetError,
                ) as exc:
                    self._reset_conn()
                    last_exc = exc
                    if attempt + 1 < max_attempts:
                        continue
                    raise AutomationError(
                        self._redact_text(f"HTTP transport error on {method} {path}: {exc}")
                    ) from exc
                except OSError as exc:
                    self._reset_conn()
                    raise AutomationError(
                        self._redact_text(f"socket error on {method} {path}: {exc}")
                    ) from exc
            raise AutomationError(
                self._redact_text(f"HTTP request failed on {method} {path}: {last_exc}")
            )

    def request_json(
        self,
        method: str,
        path: str,
        *,
        query: Mapping[str, Any] | None = None,
        payload: Mapping[str, Any] | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        raw_payload = (
            None
            if payload is None
            else json.dumps(payload, separators=(",", ":")).encode("utf-8")
        )
        status, headers, raw_body = self.request_raw(
            method,
            path,
            query=query,
            body=raw_payload,
            content_type="application/json" if raw_payload is not None else None,
            timeout=timeout,
        )
        parsed: Any = None
        if raw_body:
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                parsed = raw_body.decode("utf-8", errors="replace")
        if status >= 400:
            safe_body = self._redact_body(parsed)
            detail = (
                safe_body.get("error")
                if isinstance(safe_body, dict) and "error" in safe_body
                else safe_body or f"HTTP {status}"
            )
            raise AutomationError(
                self._redact_text(f"{method} {path} failed ({status}): {detail}"),
                status=status,
                body=safe_body,
            )
        if not isinstance(parsed, dict):
            raise AutomationError(
                self._redact_text(
                    f"{method} {path} returned unexpected JSON type ({headers.get('content-type', '')})"
                ),
                status=status,
                body=self._redact_body(parsed),
            )
        return parsed

    def _request_image(
        self,
        path: str,
        *,
        query: Mapping[str, Any],
    ) -> ImageCapture:
        status, headers, raw_body = self.request_raw("GET", path, query=query)
        if status >= 400:
            parsed: Any = None
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                parsed = raw_body.decode("utf-8", errors="replace")
            safe_body = self._redact_body(parsed)
            detail = (
                safe_body.get("error")
                if isinstance(safe_body, dict) and "error" in safe_body
                else safe_body or f"HTTP {status}"
            )
            raise AutomationError(
                self._redact_text(f"GET {path} failed ({status}): {detail}"),
                status=status,
                body=safe_body,
            )
        content_type = headers.get("content-type", "application/octet-stream").split(";")[0].strip()
        return ImageCapture(
            data=raw_body,
            content_type=content_type,
            headers=headers,
            label_map=_parse_label_map(headers.get("x-label-map")),
            frame_seq=_parse_int_header(headers, "x-frame-seq"),
            width=_parse_int_header(headers, "x-frame-width"),
            height=_parse_int_header(headers, "x-frame-height"),
            encode_ms=_parse_int_header(headers, "x-encode-ms"),
            epoch=headers.get("x-epoch"),
            rev=_parse_int_header(headers, "x-rev"),
            crop_rect=headers.get("x-crop-rect"),
        )

    # ---- High-level :9090 v1.6.x endpoints ---------------------------------

    def info(self) -> dict[str, Any]:
        return self.request_json("GET", "/api/v1/info")

    def health(self) -> dict[str, Any]:
        return self.request_json("GET", "/api/v1/health")

    def capabilities(self) -> dict[str, Any]:
        return self.request_json("GET", "/api/v1/capabilities")

    def screenshot(
        self,
        *,
        fmt: str = "jpeg",
        quality: int = 80,
        x: int | None = None,
        y: int | None = None,
        w: int | None = None,
        h: int | None = None,
        scale: int | None = None,
        console_idx: int = 0,
    ) -> ImageCapture:
        query: dict[str, Any] = {
            "format": fmt,
            "console_idx": console_idx,
        }
        if fmt in ("jpeg", "jpg"):
            query["quality"] = quality
        if any(v is not None for v in (x, y, w, h)):
            if not all(v is not None for v in (x, y, w, h)):
                raise ValueError("x, y, w, h must all be provided together")
            query.update({"x": x, "y": y, "w": w, "h": h})
        if scale is not None:
            query["scale"] = scale
        return self._request_image("/api/v1/screenshot", query=query)

    def ui_tree(
        self,
        *,
        since: int | None = None,
        scope: str = "active",
        limit: int = 256,
        console_idx: int = 0,
    ) -> dict[str, Any]:
        query: dict[str, Any] = {
            "scope": scope,
            "limit": limit,
            "console_idx": console_idx,
        }
        if since is not None:
            query["since"] = since
        return self.request_json("GET", "/api/v1/ui-tree", query=query)

    def ui_tree_crop(
        self,
        *,
        epoch: str,
        rev: int,
        ids: Sequence[str] | None = None,
        pad: int = 32,
        max_edge: int = 1024,
        annotate: bool = True,
        neutral_labels: bool = True,
        fmt: str = "jpeg",
        quality: int = 80,
        console_idx: int = 0,
    ) -> ImageCapture:
        query: dict[str, Any] = {
            "epoch": epoch,
            "rev": rev,
            "pad": pad,
            "max_edge": max_edge,
            "annotate": 1 if annotate else 0,
            "neutral_labels": 1 if neutral_labels else 0,
            "format": fmt,
            "console_idx": console_idx,
        }
        if ids:
            query["ids"] = ",".join(ids)
        if fmt in ("jpeg", "jpg"):
            query["quality"] = quality
        return self._request_image("/api/v1/ui-tree/crop", query=query)

    def wait_change(
        self,
        *,
        rect: Sequence[int] | None = None,
        timeout_ms: int = 5000,
        min_changed_pixels: int = 10,
        sample_step: int = 2,
        console_idx: int = 0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "timeout_ms": timeout_ms,
            "min_changed_pixels": min_changed_pixels,
            "sample_step": sample_step,
            "console_idx": console_idx,
        }
        if rect is not None:
            payload["rect"] = list(rect)
        return self.request_json("POST", "/api/v1/wait-change", payload=payload)

    def wait_stable(
        self,
        *,
        quiet_ms: int = 80,
        timeout_ms: int = 5000,
        max_changed_ratio: float = 0.002,
        channel_tol: int = 6,
        rect: Sequence[int] | None = None,
        console_idx: int = 0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "quiet_ms": quiet_ms,
            "timeout_ms": timeout_ms,
            "max_changed_ratio": max_changed_ratio,
            "channel_tol": channel_tol,
            "console_idx": console_idx,
        }
        if rect is not None:
            payload["rect"] = list(rect)
        return self.request_json("POST", "/api/v1/wait-stable", payload=payload)

    def register_template(
        self,
        template_id: str,
        *,
        rect: Sequence[int] | None = None,
        width: int | None = None,
        height: int | None = None,
        bgra_base64: str | None = None,
        console_idx: int = 0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"id": template_id, "console_idx": console_idx}
        if rect is not None:
            payload["rect"] = list(rect)
        else:
            if width is None or height is None or bgra_base64 is None:
                raise ValueError("provide either rect or (width, height, bgra_base64)")
            payload.update({"width": width, "height": height, "bgra_base64": bgra_base64})
        return self.request_json("POST", "/api/v1/templates", payload=payload)

    def delete_template(self, template_id: str) -> dict[str, Any]:
        return self.request_json("DELETE", "/api/v1/templates", query={"id": template_id})

    def find_template(
        self,
        template_id: str,
        *,
        threshold: float = 0.85,
        max_matches: int = 5,
        region: Sequence[int] | None = None,
        console_idx: int = 0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "id": template_id,
            "threshold": threshold,
            "max_matches": max_matches,
            "console_idx": console_idx,
        }
        if region is not None:
            payload["region"] = list(region)
        return self.request_json("POST", "/api/v1/find-template", payload=payload)

    def clipboard_get(self) -> dict[str, Any]:
        return self.request_json("GET", "/api/v1/clipboard")

    def clipboard_set(
        self,
        *,
        text: str | None = None,
        png_base64: str | None = None,
    ) -> dict[str, Any]:
        if (text is None) == (png_base64 is None):
            raise ValueError("provide exactly one of text or png_base64")
        payload = {"text": text} if text is not None else {"png_base64": png_base64}
        return self.request_json("POST", "/api/v1/clipboard", payload=payload)

    def upload(self, filename: str, content: bytes, *, raw_binary: bool = False) -> dict[str, Any]:
        safe_name = _validate_filename(filename)
        if raw_binary:
            status, _, raw_body = self.request_raw(
                "POST",
                "/api/v1/upload",
                body=content,
                content_type="application/octet-stream",
                extra_headers={"X-Filename": safe_name},
            )
            parsed = json.loads(raw_body.decode("utf-8")) if raw_body else {}
            if status >= 400:
                safe_body = self._redact_body(parsed)
                detail = safe_body.get("error", f"HTTP {status}") if isinstance(safe_body, dict) else safe_body
                raise AutomationError(
                    self._redact_text(f"POST /api/v1/upload failed ({status}): {detail}"),
                    status=status,
                    body=safe_body,
                )
            return parsed
        payload = {
            "filename": safe_name,
            "content_base64": base64.b64encode(content).decode("ascii"),
        }
        return self.request_json("POST", "/api/v1/upload", payload=payload)

    def mouse_move(
        self,
        x: int,
        y: int,
        *,
        steps: int = 1,
        duration_ms: int = 0,
        console_idx: int = 0,
        humanize: bool | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "x": _require_int(x, "x", min_val=0, max_val=65535),
            "y": _require_int(y, "y", min_val=0, max_val=65535),
            "steps": _require_int(steps, "steps", min_val=1, max_val=256),
            "duration_ms": _require_int(duration_ms, "duration_ms", min_val=0, max_val=5000),
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        return self.request_json("POST", "/api/v1/mouse/move", payload=payload)

    def mouse_click(
        self,
        x: int,
        y: int,
        *,
        button: str = "left",
        count: int = 1,
        hold_ms: int = 25,
        console_idx: int = 0,
        humanize: bool | None = None,
        expected_frame: int | None = None,
        region_tol: float | None = None,
        settle: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        if not isinstance(button, str) or not button.strip():
            raise ValueError("button must be a non-empty string")
        payload: dict[str, Any] = {
            "x": _require_int(x, "x", min_val=0, max_val=65535),
            "y": _require_int(y, "y", min_val=0, max_val=65535),
            "button": button,
            "count": _require_int(count, "count", min_val=1, max_val=5),
            "hold_ms": _require_int(hold_ms, "hold_ms", min_val=0, max_val=5000),
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        _apply_frame_guard(
            payload,
            expected_frame=expected_frame,
            region_tol=region_tol,
            settle=settle,
        )
        return self.request_json("POST", "/api/v1/mouse/click", payload=payload)

    def mouse_drag(
        self,
        src: Sequence[int],
        dst: Sequence[int],
        *,
        button: str = "left",
        steps: int = 12,
        duration_ms: int = 120,
        console_idx: int = 0,
        humanize: bool | None = None,
    ) -> dict[str, Any]:
        if isinstance(src, (str, bytes)) or len(src) != 2:
            raise ValueError("from must be a 2-integer sequence")
        if isinstance(dst, (str, bytes)) or len(dst) != 2:
            raise ValueError("to must be a 2-integer sequence")
        if not isinstance(button, str) or not button.strip():
            raise ValueError("button must be a non-empty string")
        payload: dict[str, Any] = {
            "from": [
                _require_int(src[0], "from[0]", min_val=0, max_val=65535),
                _require_int(src[1], "from[1]", min_val=0, max_val=65535),
            ],
            "to": [
                _require_int(dst[0], "to[0]", min_val=0, max_val=65535),
                _require_int(dst[1], "to[1]", min_val=0, max_val=65535),
            ],
            "button": button,
            "steps": _require_int(steps, "steps", min_val=1, max_val=256),
            "duration_ms": _require_int(duration_ms, "duration_ms", min_val=0, max_val=5000),
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        return self.request_json("POST", "/api/v1/mouse/drag", payload=payload)

    def mouse_scroll(
        self,
        x: int,
        y: int,
        *,
        dy: int = 0,
        dx: int = 0,
        console_idx: int = 0,
        humanize: bool | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "x": _require_int(x, "x", min_val=0, max_val=65535),
            "y": _require_int(y, "y", min_val=0, max_val=65535),
            "dy": _require_int(dy, "dy", min_val=-100, max_val=100),
            "dx": _require_int(dx, "dx", min_val=-100, max_val=100),
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        return self.request_json("POST", "/api/v1/mouse/scroll", payload=payload)

    def mouse_rel(
        self,
        dx: float,
        dy: float,
        *,
        button: str | None = None,
        pressed: bool | None = None,
        console_idx: int = 0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "dx": dx,
            "dy": dy,
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        if button is not None:
            payload["button"] = button
        if pressed is not None:
            payload["pressed"] = _require_bool(pressed, "pressed")
        return self.request_json("POST", "/api/v1/mouse/rel", payload=payload)

    def touch(
        self,
        *,
        mode: str | None = None,
        x: float | None = None,
        y: float | None = None,
        hold_ms: int | None = None,
        count: int | None = None,
        slot: int | None = None,
        src: Sequence[float] | None = None,
        dst: Sequence[float] | None = None,
        center: Sequence[float] | None = None,
        start_distance: float | None = None,
        end_distance: float | None = None,
        angle_deg: float | None = None,
        rotate_deg: float | None = None,
        slots: Sequence[int] | None = None,
        duration_ms: int | None = None,
        steps: int | None = None,
        events: Sequence[Mapping[str, Any]] | None = None,
        console_idx: int = 0,
        humanize: bool | None = None,
        expected_frame: int | None = None,
        region_tol: float | None = None,
        settle: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        if mode is not None:
            if not isinstance(mode, str) or mode not in _VALID_TOUCH_MODES:
                raise ValueError("mode must be one of: tap, swipe, pinch, sequence")
            payload["mode"] = mode
        for key, val in (("x", x), ("y", y), ("start_distance", start_distance), ("end_distance", end_distance), ("angle_deg", angle_deg), ("rotate_deg", rotate_deg)):
            if val is not None:
                if isinstance(val, bool) or not isinstance(val, (int, float)):
                    raise ValueError(f"{key} must be a number")
                payload[key] = float(val)
        if hold_ms is not None:
            payload["hold_ms"] = _require_int(hold_ms, "hold_ms", min_val=0, max_val=5000)
        if count is not None:
            payload["count"] = _require_int(count, "count", min_val=1, max_val=5)
        if slot is not None:
            payload["slot"] = _require_int(slot, "slot", min_val=0, max_val=9)
        if src is not None:
            if isinstance(src, (str, bytes)) or len(src) != 2:
                raise ValueError("from must be a 2-number sequence")
            payload["from"] = [float(src[0]), float(src[1])]
        if dst is not None:
            if isinstance(dst, (str, bytes)) or len(dst) != 2:
                raise ValueError("to must be a 2-number sequence")
            payload["to"] = [float(dst[0]), float(dst[1])]
        if center is not None:
            if isinstance(center, (str, bytes)) or len(center) != 2:
                raise ValueError("center must be a 2-number sequence")
            payload["center"] = [float(center[0]), float(center[1])]
        if slots is not None:
            if isinstance(slots, (str, bytes)) or len(slots) != 2:
                raise ValueError("slots must be a 2-integer sequence")
            payload["slots"] = [
                _require_int(slots[0], "slots[0]", min_val=0, max_val=9),
                _require_int(slots[1], "slots[1]", min_val=0, max_val=9),
            ]
        if duration_ms is not None:
            payload["duration_ms"] = _require_int(duration_ms, "duration_ms", min_val=0, max_val=5000)
        if steps is not None:
            payload["steps"] = _require_int(steps, "steps", min_val=1, max_val=256)
        if events is not None:
            if isinstance(events, (str, bytes)) or not isinstance(events, Sequence):
                raise ValueError("events must be a sequence of event objects")
            payload["events"] = [dict(ev) for ev in events]
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        _apply_frame_guard(
            payload,
            expected_frame=expected_frame,
            region_tol=region_tol,
            settle=settle,
        )
        return self.request_json("POST", "/api/v1/touch", payload=payload)

    def keyboard_key(
        self,
        key: str,
        *,
        action: str = "tap",
        modifiers: Sequence[str] | None = None,
        hold_ms: int = 20,
        console_idx: int = 0,
        humanize: bool | None = None,
        expected_frame: int | None = None,
        region_tol: float | None = None,
        settle: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        if not isinstance(key, str) or not key:
            raise ValueError("key must be a non-empty string")
        if not isinstance(action, str) or action not in _VALID_KEY_ACTIONS:
            raise ValueError("action must be one of: tap, down, up")
        payload: dict[str, Any] = {
            "key": key,
            "action": action,
            "hold_ms": _require_int(hold_ms, "hold_ms", min_val=0, max_val=5000),
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        if modifiers is not None:
            if isinstance(modifiers, (str, bytes)) or not all(
                isinstance(m, str) and m for m in modifiers
            ):
                raise ValueError("modifiers must be a sequence of non-empty strings")
            if modifiers:
                payload["modifiers"] = list(modifiers)
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        _apply_frame_guard(
            payload,
            expected_frame=expected_frame,
            region_tol=region_tol,
            settle=settle,
        )
        return self.request_json("POST", "/api/v1/keyboard/key", payload=payload)

    def keyboard_type(
        self,
        text: str,
        *,
        key_delay_ms: int = 8,
        paste: bool = False,
        paste_shortcut: str | None = None,
        paste_fallback: str | None = None,
        console_idx: int = 0,
        humanize: bool | None = None,
        expected_frame: int | None = None,
        region_tol: float | None = None,
        settle: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        if not isinstance(text, str):
            raise ValueError("text must be a string")
        if len(text) > 4096:
            raise ValueError(f"text length must be <= 4096 (got {len(text)})")
        if paste_shortcut is not None and (not isinstance(paste_shortcut, str) or not paste_shortcut):
            raise ValueError("paste_shortcut must be a non-empty string")
        if paste_fallback is not None:
            if not isinstance(paste_fallback, str) or paste_fallback not in _VALID_PASTE_FALLBACKS:
                raise ValueError("paste_fallback must be one of: auto, never, always")
        payload: dict[str, Any] = {
            "text": text,
            "key_delay_ms": _require_int(key_delay_ms, "key_delay_ms", min_val=0, max_val=500),
            "paste": _require_bool(paste, "paste"),
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        if paste_shortcut is not None:
            payload["paste_shortcut"] = paste_shortcut
        if paste_fallback is not None:
            payload["paste_fallback"] = paste_fallback
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        _apply_frame_guard(
            payload,
            expected_frame=expected_frame,
            region_tol=region_tol,
            settle=settle,
        )
        return self.request_json("POST", "/api/v1/keyboard/type", payload=payload)

    def keyboard_release_all(self, *, console_idx: int = 0) -> dict[str, Any]:
        return self.request_json(
            "POST",
            "/api/v1/keyboard/release-all",
            payload={"console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64)},
        )

    def batch(
        self,
        actions: Sequence[Mapping[str, Any]],
        *,
        console_idx: int = 0,
        humanize: bool | None = None,
    ) -> dict[str, Any]:
        if isinstance(actions, (str, bytes)) or not isinstance(actions, Sequence):
            raise ValueError("actions must be a sequence of action objects")
        if not (1 <= len(actions) <= 64):
            raise ValueError(f"actions length must be in 1..=64 (got {len(actions)})")
        validated_actions: list[dict[str, Any]] = []
        for idx, item in enumerate(actions):
            if not isinstance(item, Mapping):
                raise ValueError(f"actions[{idx}] must be a JSON object")
            validated_actions.append(dict(item))
        payload: dict[str, Any] = {
            "actions": validated_actions,
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
        }
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        return self.request_json("POST", "/api/v1/batch", payload=payload)

    def plan(
        self,
        steps: Sequence[Mapping[str, Any]],
        *,
        plan_id: str | None = None,
        session_id: str | None = None,
        idempotency_key: str | None = None,
        console_idx: int = 0,
        deadline_ms: int = 15000,
        humanize: bool | None = None,
    ) -> dict[str, Any]:
        if isinstance(steps, (str, bytes)) or not isinstance(steps, Sequence) or not steps:
            raise ValueError("steps must be a non-empty sequence of step objects")
        validated_steps: list[dict[str, Any]] = []
        for idx, step in enumerate(steps):
            if not isinstance(step, Mapping):
                raise ValueError(f"steps[{idx}] must be a JSON object")
            validated_steps.append(dict(step))
        payload: dict[str, Any] = {
            "steps": validated_steps,
            "console_idx": _require_int(console_idx, "console_idx", min_val=0, max_val=64),
            "deadline_ms": _require_int(deadline_ms, "deadline_ms", min_val=1, max_val=60000),
        }
        if plan_id is not None:
            payload["plan_id"] = plan_id
        if session_id is not None:
            payload["session_id"] = session_id
        if idempotency_key is not None:
            payload["idempotency_key"] = idempotency_key
        hum = _opt_humanize(humanize)
        if hum is not None:
            payload["humanize"] = hum
        return self.request_json("POST", "/api/v1/plan", payload=payload)

    def plan_resume(
        self,
        resume_token: str,
        decision: Mapping[str, Any],
        *,
        session_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "resume_token": resume_token,
            "decision": dict(decision),
        }
        if session_id is not None:
            payload["session_id"] = session_id
        return self.request_json("POST", "/api/v1/plan/resume", payload=payload)

    # ---- Opt-in native QEMU D-Bus serial console & zero-install shell -------

    def serial_status(self) -> dict[str, Any]:
        return self.request_json("GET", f"{SERIAL_PATH_PREFIX}/status")

    def serial_lease_acquire(
        self,
        *,
        owner: str = "selkies-mcp",
        ttl_ms: int = 60000,
        lease_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"owner": owner, "ttl_ms": int(ttl_ms)}
        if lease_id is not None:
            payload["lease_id"] = lease_id
        return self.request_json("POST", f"{SERIAL_PATH_PREFIX}/lease", payload=payload)

    def serial_lease_release(self, lease_id: str) -> dict[str, Any]:
        if not lease_id:
            raise ValueError("lease_id must be non-empty")
        return self.request_json(
            "DELETE",
            f"{SERIAL_PATH_PREFIX}/lease",
            payload={"lease_id": lease_id},
        )

    def serial_read(
        self,
        *,
        since: int = 0,
        wait_ms: int = 0,
        max_bytes: int = 65536,
    ) -> dict[str, Any]:
        query = {
            "since": int(since),
            "wait_ms": int(wait_ms),
            "max_bytes": int(max_bytes),
        }
        return self.request_json(
            "GET",
            f"{SERIAL_PATH_PREFIX}/read",
            query=query,
            timeout=max(self._timeout, (int(wait_ms) / 1000.0) + 10.0),
        )

    def serial_write(
        self,
        *,
        lease_id: str | None = None,
        text: str | None = None,
        base64_data: str | None = None,
        owner: str = "selkies-mcp",
    ) -> dict[str, Any]:
        if (text is None) == (base64_data is None):
            raise ValueError("provide exactly one of text or base64_data")
        ephemeral_lease: str | None = None
        active_lease = lease_id
        if not active_lease:
            acquired = self.serial_lease_acquire(owner=owner, ttl_ms=30000)
            ephemeral_lease = str(acquired["lease_id"])
            active_lease = ephemeral_lease
        try:
            payload: dict[str, Any] = {"lease_id": active_lease}
            if text is not None:
                payload["text"] = text
            else:
                payload["base64"] = base64_data
            return self.request_json("POST", f"{SERIAL_PATH_PREFIX}/write", payload=payload)
        finally:
            if ephemeral_lease is not None:
                try:
                    self.serial_lease_release(ephemeral_lease)
                except AutomationError:
                    pass

    def serial_break(
        self,
        *,
        lease_id: str | None = None,
        owner: str = "selkies-mcp",
    ) -> dict[str, Any]:
        ephemeral_lease: str | None = None
        active_lease = lease_id
        if not active_lease:
            acquired = self.serial_lease_acquire(owner=owner, ttl_ms=30000)
            ephemeral_lease = str(acquired["lease_id"])
            active_lease = ephemeral_lease
        try:
            return self.request_json(
                "POST",
                f"{SERIAL_PATH_PREFIX}/break",
                payload={"lease_id": active_lease},
            )
        finally:
            if ephemeral_lease is not None:
                try:
                    self.serial_lease_release(ephemeral_lease)
                except AutomationError:
                    pass

    def serial_exec(
        self,
        command: str,
        *,
        lease_id: str | None = None,
        shell: str = "posix",
        timeout_ms: int = 15000,
        owner: str = "selkies-mcp",
    ) -> dict[str, Any]:
        if not command:
            raise ValueError("command must be non-empty")
        ephemeral_lease: str | None = None
        active_lease = lease_id
        if not active_lease:
            ttl_ms = min(300000, max(30000, int(timeout_ms) + 15000))
            acquired = self.serial_lease_acquire(owner=owner, ttl_ms=ttl_ms)
            ephemeral_lease = str(acquired["lease_id"])
            active_lease = ephemeral_lease
        try:
            payload: dict[str, Any] = {
                "lease_id": active_lease,
                "command": command,
                "shell": shell,
                "timeout_ms": int(timeout_ms),
            }
            return self.request_json(
                "POST",
                f"{SERIAL_PATH_PREFIX}/exec",
                payload=payload,
                timeout=max(self._timeout, (int(timeout_ms) / 1000.0) + 15.0),
            )
        finally:
            if ephemeral_lease is not None:
                try:
                    self.serial_lease_release(ephemeral_lease)
                except AutomationError:
                    pass

    def serial_bootstrap(
        self,
        os_name: str,
        *,
        lease_id: str | None = None,
        shell: str | None = None,
        idle_timeout_secs: int = 300,
        ready_timeout_ms: int = 15000,
        owner: str = "selkies-mcp",
    ) -> dict[str, Any]:
        if not os_name:
            raise ValueError("os_name must be non-empty")
        ephemeral_lease: str | None = None
        active_lease = lease_id
        if not active_lease:
            ttl_ms = min(300000, max(30000, int(ready_timeout_ms) + 15000))
            acquired = self.serial_lease_acquire(owner=owner, ttl_ms=ttl_ms)
            ephemeral_lease = str(acquired["lease_id"])
            active_lease = ephemeral_lease
        try:
            payload: dict[str, Any] = {
                "lease_id": active_lease,
                "os": os_name,
                "idle_timeout_secs": int(idle_timeout_secs),
                "ready_timeout_ms": int(ready_timeout_ms),
            }
            if shell is not None:
                payload["shell"] = shell
            return self.request_json(
                "POST",
                f"{SERIAL_PATH_PREFIX}/bootstrap",
                payload=payload,
                timeout=max(self._timeout, (int(ready_timeout_ms) / 1000.0) + 15.0),
            )
        finally:
            if ephemeral_lease is not None:
                try:
                    self.serial_lease_release(ephemeral_lease)
                except AutomationError:
                    pass

    # ---- Jailed Files API (/api/v1/files/*) ---------------------------------

    def files_list(self, path: str = "") -> dict[str, Any]:
        query = {"path": path} if path else None
        return self.request_json("GET", f"{FILES_PATH_PREFIX}/list", query=query)

    def files_upload(
        self,
        filename: str,
        content: bytes,
        *,
        path: str = "",
    ) -> dict[str, Any]:
        safe_name = _validate_filename(filename)
        query = {"path": path} if path else None
        status, headers, raw_body = self.request_raw(
            "POST",
            f"{FILES_PATH_PREFIX}/upload",
            query=query,
            body=content,
            content_type="application/octet-stream",
            extra_headers={"X-Filename": safe_name},
        )
        parsed: Any = None
        if raw_body:
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                parsed = raw_body.decode("utf-8", errors="replace")
        if status >= 400:
            safe_body = self._redact_body(parsed)
            detail = (
                safe_body.get("error")
                if isinstance(safe_body, dict) and "error" in safe_body
                else safe_body or f"HTTP {status}"
            )
            raise AutomationError(
                self._redact_text(f"POST {FILES_PATH_PREFIX}/upload failed ({status}): {detail}"),
                status=status,
                body=safe_body,
            )
        if not isinstance(parsed, dict):
            raise AutomationError(
                self._redact_text(
                    f"POST {FILES_PATH_PREFIX}/upload returned unexpected JSON type ({headers.get('content-type', '')})"
                ),
                status=status,
                body=self._redact_body(parsed),
            )
        return parsed

    def files_download(
        self,
        path: str,
        *,
        max_bytes: int | None = None,
    ) -> tuple[bytes, dict[str, str]]:
        if not path:
            raise ValueError("files_download requires a non-empty relative path")
        if max_bytes is None:
            status, headers, raw_body = self.request_raw(
                "GET",
                f"{FILES_PATH_PREFIX}/download",
                query={"path": path},
            )
            if status >= 400:
                parsed: Any = None
                try:
                    parsed = json.loads(raw_body.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    parsed = raw_body.decode("utf-8", errors="replace")
                safe_body = self._redact_body(parsed)
                detail = (
                    safe_body.get("error")
                    if isinstance(safe_body, dict) and "error" in safe_body
                    else safe_body or f"HTTP {status}"
                )
                raise AutomationError(
                    self._redact_text(f"GET {FILES_PATH_PREFIX}/download failed ({status}): {detail}"),
                    status=status,
                    body=safe_body,
                )
            return raw_body, headers

        # Bounded incremental read (T2-03): never buffer more than max_bytes + 1 in Python RAM.
        limit = max(1, int(max_bytes)) + 1
        full_path = f"{self._prefix}{FILES_PATH_PREFIX}/download?{urllib.parse.urlencode([('path', path)])}"
        req_headers: dict[str, str] = {
            "Host": self._host_header,
            "Connection": "keep-alive",
            "Accept": "*/*",
        }
        if self._token:
            req_headers["Authorization"] = f"Bearer {self._token}"

        with self._lock:
            conn = self._ensure_conn()
            try:
                conn.request("GET", full_path, headers=req_headers)
                resp = conn.getresponse()
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                status = resp.status
                if status >= 400:
                    raw_err = resp.read(65536)
                    self._reset_conn()
                    parsed_err: Any = None
                    try:
                        parsed_err = json.loads(raw_err.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        parsed_err = raw_err.decode("utf-8", errors="replace")
                    safe_body = self._redact_body(parsed_err)
                    detail = (
                        safe_body.get("error")
                        if isinstance(safe_body, dict) and "error" in safe_body
                        else safe_body or f"HTTP {status}"
                    )
                    raise AutomationError(
                        self._redact_text(f"GET {FILES_PATH_PREFIX}/download failed ({status}): {detail}"),
                        status=status,
                        body=safe_body,
                    )
                buf = bytearray()
                while len(buf) < limit:
                    need = min(STREAM_CHUNK_BYTES, limit - len(buf))
                    chunk = resp.read(need)
                    if not chunk:
                        break
                    buf.extend(chunk)
                # If we stopped early (truncated) or server closes, reset keep-alive socket cleanly.
                if len(buf) >= limit or resp.will_close or resp_headers.get("connection", "").lower() == "close":
                    self._reset_conn()
                return bytes(buf), resp_headers
            except AutomationError:
                raise
            except OSError as exc:
                self._reset_conn()
                raise AutomationError(
                    self._redact_text(f"bounded download error on GET {FILES_PATH_PREFIX}/download: {exc}")
                ) from exc

    def files_mkdir(self, path: str) -> dict[str, Any]:
        if not path:
            raise ValueError("files_mkdir requires a non-empty relative path")
        return self.request_json("POST", f"{FILES_PATH_PREFIX}/mkdir", payload={"path": path})

    def files_delete(self, path: str) -> dict[str, Any]:
        if not path:
            raise ValueError("files_delete requires a non-empty relative path")
        return self.request_json("DELETE", f"{FILES_PATH_PREFIX}/item", query={"path": path})

    def files_upload_from_path(
        self,
        local_path: str,
        *,
        filename: str | None = None,
        path: str = "",
        overwrite: bool = False,
        allowed_roots: Sequence[str] | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """Stream a local file in bounded 64 KiB chunks to ``PUT /api/v1/files/upload`` (zero OOM)."""
        roots = _parse_allowed_roots(allowed_roots)
        resolved = _validate_local_path(local_path, roots)
        if not os.path.isfile(resolved):
            raise ValueError(f"local_path is not a readable file: {local_path!r}")
        safe_name = _validate_filename(filename or os.path.basename(resolved))
        file_size = os.path.getsize(resolved)

        query_items: list[tuple[str, str]] = []
        if path:
            query_items.append(("path", path))
        query_items.append(("overwrite", "true" if overwrite else "false"))
        full_path = f"{self._prefix}{FILES_PATH_PREFIX}/upload"
        if query_items:
            full_path = f"{full_path}?{urllib.parse.urlencode(query_items)}"

        headers: dict[str, str] = {
            "Host": self._host_header,
            "Connection": "keep-alive",
            "Accept": "application/json",
            "Content-Type": "application/octet-stream",
            "Content-Length": str(file_size),
            "X-Filename": safe_name,
        }
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"

        req_timeout = max(self._timeout, float(timeout)) if timeout is not None else max(self._timeout, 300.0)
        with self._lock:
            conn = self._ensure_conn()
            prev_timeout = conn.timeout
            if conn.sock is not None and req_timeout != prev_timeout:
                conn.sock.settimeout(req_timeout)
            conn.timeout = req_timeout
            try:
                conn.putrequest("PUT", full_path, skip_host=True)
                for k, v in headers.items():
                    conn.putheader(k, v)
                conn.endheaders()
                with open(resolved, "rb") as fh:
                    remaining = file_size
                    while remaining > 0:
                        chunk = fh.read(min(STREAM_CHUNK_BYTES, remaining))
                        if not chunk:
                            self._reset_conn()
                            raise AutomationError(
                                f"local file shrank during streaming upload ({remaining} bytes short)"
                            )
                        conn.send(chunk)
                        remaining -= len(chunk)
                resp = conn.getresponse()
                raw_body = resp.read()
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                status = resp.status
                if resp.will_close or resp_headers.get("connection", "").lower() == "close":
                    self._reset_conn()
                elif self._conn is not None and req_timeout != prev_timeout:
                    self._conn.timeout = prev_timeout
                    if self._conn.sock is not None:
                        self._conn.sock.settimeout(prev_timeout)
            except OSError as exc:
                self._reset_conn()
                raise AutomationError(
                    self._redact_text(f"streaming upload error on PUT {FILES_PATH_PREFIX}/upload: {exc}")
                ) from exc

        parsed: Any = None
        if raw_body:
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                parsed = raw_body.decode("utf-8", errors="replace")
        if status >= 400:
            safe_body = self._redact_body(parsed)
            detail = (
                safe_body.get("error")
                if isinstance(safe_body, dict) and "error" in safe_body
                else safe_body or f"HTTP {status}"
            )
            raise AutomationError(
                self._redact_text(f"PUT {FILES_PATH_PREFIX}/upload failed ({status}): {detail}"),
                status=status,
                body=safe_body,
            )
        if not isinstance(parsed, dict):
            raise AutomationError(
                f"PUT {FILES_PATH_PREFIX}/upload returned unexpected JSON type",
                status=status,
                body=self._redact_body(parsed),
            )
        return parsed

    def files_download_to_path(
        self,
        remote_path: str,
        local_path: str,
        *,
        allowed_roots: Sequence[str] | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """Stream ``GET /api/v1/files/download`` in bounded 64 KiB chunks to disk with atomic rename."""
        if not remote_path:
            raise ValueError("files_download_to_path requires a non-empty remote_path")
        roots = _parse_allowed_roots(allowed_roots)
        resolved = _validate_local_path(local_path, roots)
        parent = os.path.dirname(resolved) or "."
        if not os.path.isdir(parent):
            raise ValueError(f"destination parent directory does not exist: {parent!r}")

        full_path = f"{self._prefix}{FILES_PATH_PREFIX}/download?{urllib.parse.urlencode([('path', remote_path)])}"
        headers: dict[str, str] = {
            "Host": self._host_header,
            "Connection": "keep-alive",
            "Accept": "*/*",
        }
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"

        req_timeout = max(self._timeout, float(timeout)) if timeout is not None else max(self._timeout, 300.0)
        tmp_path = f"{resolved}.sqtmp.{os.getpid()}.{threading.get_ident()}"
        hasher = hashlib.sha256()
        total = 0
        with self._lock:
            conn = self._ensure_conn()
            prev_timeout = conn.timeout
            if conn.sock is not None and req_timeout != prev_timeout:
                conn.sock.settimeout(req_timeout)
            conn.timeout = req_timeout
            try:
                conn.request("GET", full_path, headers=headers)
                resp = conn.getresponse()
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                status = resp.status
                if status >= 400:
                    raw_err = resp.read()
                    if resp.will_close or resp_headers.get("connection", "").lower() == "close":
                        self._reset_conn()
                    parsed_err: Any = None
                    try:
                        parsed_err = json.loads(raw_err.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        parsed_err = raw_err.decode("utf-8", errors="replace")
                    safe_body = self._redact_body(parsed_err)
                    detail = (
                        safe_body.get("error")
                        if isinstance(safe_body, dict) and "error" in safe_body
                        else safe_body or f"HTTP {status}"
                    )
                    raise AutomationError(
                        self._redact_text(f"GET {FILES_PATH_PREFIX}/download failed ({status}): {detail}"),
                        status=status,
                        body=safe_body,
                    )
                open_flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
                tmp_fd = os.open(tmp_path, open_flags, 0o600)
                with os.fdopen(tmp_fd, "wb") as out_fh:
                    while True:
                        chunk = resp.read(STREAM_CHUNK_BYTES)
                        if not chunk:
                            break
                        out_fh.write(chunk)
                        hasher.update(chunk)
                        total += len(chunk)
                os.replace(tmp_path, resolved)
                if resp.will_close or resp_headers.get("connection", "").lower() == "close":
                    self._reset_conn()
                elif self._conn is not None and req_timeout != prev_timeout:
                    self._conn.timeout = prev_timeout
                    if self._conn.sock is not None:
                        self._conn.sock.settimeout(prev_timeout)
            except AutomationError:
                raise
            except OSError as exc:
                self._reset_conn()
                try:
                    if os.path.exists(tmp_path):
                        os.unlink(tmp_path)
                except OSError:
                    pass
                raise AutomationError(
                    self._redact_text(f"streaming download error on GET {FILES_PATH_PREFIX}/download: {exc}")
                ) from exc

        content_type = resp_headers.get("content-type", "application/octet-stream").split(";")[0].strip()
        return {
            "ok": True,
            "path": remote_path,
            "local_path": resolved,
            "size": total,
            "sha256": hasher.hexdigest(),
            "content_type": content_type,
        }

    # ---- Tier 1 Agent Checkpoints / Time Machine (/api/v1/vm/checkpoints*) --

    def checkpoint_capabilities(self) -> dict[str, Any]:
        return self.request_json("GET", f"{CHECKPOINTS_PATH_PREFIX}/capabilities")

    def checkpoint_list(self) -> dict[str, Any]:
        return self.request_json("GET", CHECKPOINTS_PATH_PREFIX)

    def checkpoint_create(
        self,
        *,
        label: str | None = None,
        pinned: bool = False,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"pinned": bool(pinned)}
        if label is not None:
            payload["label"] = label
        return self.request_json("POST", CHECKPOINTS_PATH_PREFIX, payload=payload)

    def checkpoint_job(self, job_id: str) -> dict[str, Any]:
        if not job_id:
            raise ValueError("checkpoint_job requires a non-empty job_id")
        return self.request_json(
            "GET",
            f"{CHECKPOINTS_PATH_PREFIX}/jobs/{urllib.parse.quote(job_id, safe='')}",
        )

    def checkpoint_restore(
        self,
        checkpoint_id: str,
        *,
        confirm_checkpoint_id: str,
        expected_vm_generation: int,
        allow_irreversible: bool = False,
    ) -> dict[str, Any]:
        if not checkpoint_id:
            raise ValueError("checkpoint_restore requires a non-empty checkpoint_id")
        if not allow_irreversible:
            raise ValueError("checkpoint_restore requires allow_irreversible=True")
        if confirm_checkpoint_id != checkpoint_id:
            raise ValueError("confirm_checkpoint_id must exactly match checkpoint_id")
        payload = {
            "confirm_checkpoint_id": confirm_checkpoint_id,
            "expected_vm_generation": int(expected_vm_generation),
            "allow_irreversible": True,
        }
        return self.request_json(
            "POST",
            f"{CHECKPOINTS_PATH_PREFIX}/{urllib.parse.quote(checkpoint_id, safe='')}/restore",
            payload=payload,
        )

    def checkpoint_update(
        self,
        checkpoint_id: str,
        *,
        label: str | None = None,
        pinned: bool | None = None,
    ) -> dict[str, Any]:
        if not checkpoint_id:
            raise ValueError("checkpoint_update requires a non-empty checkpoint_id")
        if label is None and pinned is None:
            raise ValueError("checkpoint_update requires at least one of label or pinned")
        payload: dict[str, Any] = {}
        if label is not None:
            payload["label"] = label
        if pinned is not None:
            payload["pinned"] = bool(pinned)
        return self.request_json(
            "PATCH",
            f"{CHECKPOINTS_PATH_PREFIX}/{urllib.parse.quote(checkpoint_id, safe='')}",
            payload=payload,
        )

    def checkpoint_delete(
        self,
        checkpoint_id: str,
        *,
        confirm_checkpoint_id: str | None = None,
        allow_irreversible: bool = False,
    ) -> dict[str, Any]:
        if not checkpoint_id:
            raise ValueError("checkpoint_delete requires a non-empty checkpoint_id")
        if not allow_irreversible:
            raise ValueError("checkpoint_delete requires allow_irreversible=True")
        confirm = confirm_checkpoint_id if confirm_checkpoint_id is not None else checkpoint_id
        if confirm != checkpoint_id:
            raise ValueError("confirm_checkpoint_id must match checkpoint_id")
        return self.request_json(
            "DELETE",
            f"{CHECKPOINTS_PATH_PREFIX}/{urllib.parse.quote(checkpoint_id, safe='')}",
            payload={
                "confirm_checkpoint_id": confirm,
                "allow_irreversible": True,
            },
        )
