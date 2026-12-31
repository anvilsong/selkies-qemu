#!/usr/bin/env python3
"""Zero-dependency cloud VM driver for selkies-qemu RSI benchmarks.

Lifecycle (always tears down ephemeral VMs in a `finally` block unless `--keep`):
  1. POST   /v1/vms                         (strict vmwire.CreateBody schema)
  2. GET    /v1/vms/{id}                    (poll until status == "running")
  3. POST   /v1/vms/{id}/wait               (optional guest_ready/desktop_ready wait)
  4. GET    /v1/vms/{id} + POST /v1/vms/{id}/monitor/ticket (endpoint resolution)
  5. Run suite (`smoke`, `s1..s6`/`rsi`, or custom `--cmd`) and score rounds
  6. DELETE /v1/vms/{id}                    (guaranteed teardown with 5xx retries)

Authentication:
  Reads `VM_API_URL` (default `https://vm-api.example.invalid`) and
  `VM_API_KEY` from the environment. The key is never hardcoded, never
  passed on argv, and redacted from all logs, errors, and scorecard JSON.

Use `--dry-run` to validate the full request/lifecycle plan with zero API calls
and zero cost.
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import shlex
import ssl
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from typing import Any, Callable, Dict, List, Optional, Tuple

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_API_URL = "https://vm-api.example.invalid"
DRIVER_VERSION = "1.0.0"

# Live remote VM API CreateBody schema
# is strict and admits windows|macos|android|ios. `linux` is accepted here for
# forward compatibility and mock testing, with an explicit warning (or error
# under `--strict-schema`).
ALLOWED_OS = ("linux", "windows", "macos", "android", "ios")
SUPPORTED_VM_OS = frozenset(("windows", "macos", "android", "ios"))
CONTROL_PROFILES = (
    "user_owned",
    "agent_owned",
    "disposable",
    "disposable_automation",
)
STORAGE_TYPES = ("nvme", "sata_ssd", "hdd")
EGRESS_MODES = ("direct", "pool", "byo")
IP_TYPES = ("residential", "isp", "datacenter", "mobile")
WAIT_UNTIL_CHOICES = ("running", "guest_ready", "desktop_ready", "stopped")
RSI_PROFILES = ("quick", "standard", "endurance")
TERMINAL_ERROR_STATES = frozenset(("error", "errored", "failed", "deleted", "terminated", "orphaned"))

SIZE_PRESETS: Dict[str, Dict[str, Any]] = {
    "small": {"cpu_cores": 2, "ram_size": "4G", "disk_size": "64G"},
    "medium": {"cpu_cores": 4, "ram_size": "8G", "disk_size": "80G"},
    "large": {"cpu_cores": 8, "ram_size": "16G", "disk_size": "120G"},
    "xlarge": {"cpu_cores": 12, "ram_size": "32G", "disk_size": "160G"},
}

CREATE_BODY_KEYS = frozenset(
    (
        "name",
        "os",
        "version",
        "ram_size",
        "cpu_cores",
        "disk_size",
        "storage_type",
        "image_id",
        "golden",
        "fresh_install",
        "macos_variant",
        "edition_index",
        "proxy",
        "port_routes",
        "control_profile",
        "hardware_profile_id",
        "hardware_overrides",
        "target_machine_id",
    )
)

_SIZE_RE = re.compile(r"^(\d+)([MG])$")
_UUID_RE = re.compile(
    r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"
)
_GOLDEN_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_HW_PROFILE_RE = re.compile(r"^(auto|[a-z0-9][a-z0-9-]{1,63})$")
_URL_USERINFO_RE = re.compile(r"(://)([^/@\s]+:[^/@\s]+)@")
_BEARER_RE = re.compile(r"(?i)(Bearer\s+)[A-Za-z0-9._~+/=-]+")


class DriverError(RuntimeError):
    """Structured error with optional HTTP status code."""

    def __init__(self, message: str, status: Optional[int] = None, path: str = "") -> None:
        super().__init__(message)
        self.status = status
        self.path = path


def _utc_now_iso() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _redact(text: str, secrets: Tuple[str, ...] = ()) -> str:
    """Scrub API keys, bearer headers, and URL userinfo credentials from text."""
    out = str(text)
    for secret in secrets:
        if secret and len(secret) >= 4:
            out = out.replace(secret, "[REDACTED]")
    out = _BEARER_RE.sub(r"\1[REDACTED]", out)
    out = _URL_USERINFO_RE.sub(r"\1[REDACTED]@", out)
    return out


def _redact_obj(obj: Any, secrets: Tuple[str, ...] = ()) -> Any:
    if isinstance(obj, str):
        return _redact(obj, secrets)
    if isinstance(obj, list):
        return [_redact_obj(x, secrets) for x in obj]
    if isinstance(obj, dict):
        return {k: _redact_obj(v, secrets) for k, v in obj.items()}
    return obj


def _parse_size_mb(value: str, field: str, lo_mb: int, hi_mb: int) -> int:
    m = _SIZE_RE.match(value)
    if not m:
        raise ValueError(f"{field} must match /^\\d+[MG]$/ (got {value!r})")
    amount = int(m.group(1))
    unit = m.group(2)
    mb = amount if unit == "M" else amount * 1024
    if mb < lo_mb or mb > hi_mb:
        raise ValueError(
            f"{field} must be between {lo_mb}M and {hi_mb}M (got {value!r})"
        )
    return mb


def _strip_query_token(url_str: Optional[str]) -> Optional[str]:
    """Remove query string secrets (like ?ticket=... or ?t=...) from recorded URLs."""
    if not url_str:
        return None
    parts = urllib.parse.urlsplit(url_str)
    if not parts.query:
        return url_str
    return urllib.parse.urlunsplit((parts.scheme, parts.netloc, parts.path, "", ""))


def _validate_base_url(raw_url: str) -> str:
    url = raw_url.strip().rstrip("/")
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise ValueError(f"VM_API_URL must be an http(s) URL (got {raw_url!r})")
    return url


def _validate_proxy_url(raw_url: str) -> str:
    parsed = urllib.parse.urlsplit(raw_url.strip())
    if parsed.scheme.lower() not in ("http", "https", "socks5") or not parsed.hostname:
        raise ValueError("BYO egress URL must use http, https, or socks5 with a hostname")
    if len(raw_url) > 2048:
        raise ValueError("BYO egress URL exceeds 2048 characters")
    return raw_url.strip()


def _default_vm_name(guest_os: str) -> str:
    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%d%H%M%S")
    return f"rsi-{guest_os}-{ts}-{uuid.uuid4().hex[:6]}"


def build_create_payload(args: argparse.Namespace) -> Tuple[Dict[str, Any], List[str], Dict[str, Any]]:
    """Build and strictly validate a POST /v1/vms request body.

    Returns `(payload, warnings, request_meta)`.
    """
    warnings: List[str] = []
    guest_os = args.os.strip().lower()
    if guest_os not in ALLOWED_OS:
        raise ValueError(f"unsupported --os {args.os!r}; expected one of {', '.join(ALLOWED_OS)}")
    if guest_os not in SUPPORTED_VM_OS:
        msg = (
            f"os={guest_os!r} is not currently admitted by remote VM API CreateBody schema "
            f"(live enum: {', '.join(sorted(SUPPORTED_VM_OS))})"
        )
        if args.strict_schema:
            raise ValueError(msg)
        warnings.append(msg)

    name = (args.name or _default_vm_name(guest_os)).strip()
    if not (1 <= len(name) <= 64):
        raise ValueError(f"--name must be 1..64 characters after trim (got len={len(name)})")

    payload: Dict[str, Any] = {
        "name": name,
        "os": guest_os,
    }

    if args.control_profile:
        if args.control_profile not in CONTROL_PROFILES:
            raise ValueError(f"invalid --control-profile {args.control_profile!r}")
        payload["control_profile"] = args.control_profile

    preset = SIZE_PRESETS.get(args.size, {}) if args.size else {}
    ram_size = args.ram_size or preset.get("ram_size")
    cpu_cores = args.cpu_cores if args.cpu_cores is not None else preset.get("cpu_cores")
    disk_size = args.disk_size or preset.get("disk_size")

    if ram_size:
        _parse_size_mb(ram_size, "--ram-size", 1, 64 * 1024)
        payload["ram_size"] = ram_size
    if cpu_cores is not None:
        if not isinstance(cpu_cores, int) or cpu_cores < 1 or cpu_cores > 16:
            raise ValueError(f"--cpu-cores must be an integer in 1..16 (got {cpu_cores!r})")
        payload["cpu_cores"] = cpu_cores
    if disk_size:
        _parse_size_mb(disk_size, "--disk-size", 64 * 1024, 2048 * 1024)
        payload["disk_size"] = disk_size

    if args.storage_type:
        if args.storage_type not in STORAGE_TYPES:
            raise ValueError(f"invalid --storage-type {args.storage_type!r}")
        payload["storage_type"] = args.storage_type

    if args.version:
        if not (1 <= len(args.version) <= 16):
            raise ValueError("--version must be 1..16 characters")
        payload["version"] = args.version

    if args.golden:
        if not _GOLDEN_RE.match(args.golden):
            raise ValueError(f"invalid --golden slug {args.golden!r}")
        payload["golden"] = args.golden

    if args.hardware_profile:
        hp = args.hardware_profile.strip().lower()
        if not _HW_PROFILE_RE.match(hp):
            raise ValueError(
                f"invalid --hardware-profile {args.hardware_profile!r} "
                "(expected 'auto' or 2..64 chars matching ^[a-z0-9][a-z0-9-]{1,63}$)"
            )
        payload["hardware_profile_id"] = hp

    if args.target_machine_id:
        tm = args.target_machine_id.strip()
        if tm.lower() != "auto" and not _UUID_RE.match(tm):
            raise ValueError(f"invalid --target-machine-id {args.target_machine_id!r} (expected 'auto' or UUID)")
        payload["target_machine_id"] = tm

    if args.egress_mode:
        mode = args.egress_mode.strip().lower()
        if mode not in EGRESS_MODES:
            raise ValueError(f"invalid --egress-mode {args.egress_mode!r}")
        proxy: Dict[str, Any] = {"mode": mode}
        if args.egress_country:
            country = args.egress_country.strip()
            if not (2 <= len(country) <= 64):
                raise ValueError("--egress-country must be 2..64 characters")
            proxy["country"] = country
        if args.egress_city:
            city = args.egress_city.strip()
            if len(city) > 64:
                raise ValueError("--egress-city must be <= 64 characters")
            proxy["city"] = city
        if args.egress_ip_type:
            ip_type = args.egress_ip_type.strip().lower()
            if ip_type not in IP_TYPES:
                raise ValueError(f"invalid --egress-ip-type {args.egress_ip_type!r}")
            proxy["ip_type"] = ip_type
        if args.egress_provider_id:
            pid = args.egress_provider_id.strip()
            if not _UUID_RE.match(pid):
                raise ValueError("--egress-provider-id must be a UUID")
            proxy["provider_id"] = pid
        if mode == "byo":
            env_name = (args.egress_url_env or "VM_EGRESS_URL").strip()
            raw_proxy_url = os.environ.get(env_name, "").strip()
            if not raw_proxy_url:
                if args.dry_run:
                    warnings.append(
                        f"egress mode=byo expects env var {env_name} to be set at runtime (placeholder omitted from payload)"
                    )
                    proxy["url"] = f"socks5://placeholder.invalid:1080"
                else:
                    raise ValueError(f"--egress-mode byo requires env var {env_name} to be set")
            else:
                proxy["url"] = _validate_proxy_url(raw_proxy_url)
        payload["proxy"] = proxy

    unknown_keys = sorted(set(payload) - CREATE_BODY_KEYS)
    if unknown_keys:
        raise ValueError(f"internal error: unknown CreateBody keys: {unknown_keys}")

    meta: Dict[str, Any] = {
        "os": guest_os,
        "size": args.size or None,
        "arch": args.arch or None,
        "hardware_profile": args.hardware_profile or None,
        "suite": args.suite,
        "profile": args.profile,
        "rounds": args.rounds,
        "target": args.target or None,
    }
    if args.arch:
        warnings.append(
            f"arch={args.arch!r} is recorded as run metadata only (not a vmwire.CreateBody field; use --target-machine-id or --hardware-profile to pin placement)"
        )

    return payload, warnings, meta


def _mask_payload_for_report(payload: Dict[str, Any]) -> Dict[str, Any]:
    """Return a copy of the create payload safe to emit in logs/scorecards."""
    safe = json.loads(json.dumps(payload))
    proxy = safe.get("proxy")
    if isinstance(proxy, dict) and proxy.get("url"):
        parsed = urllib.parse.urlsplit(str(proxy["url"]))
        host = parsed.hostname or "redacted"
        port = f":{parsed.port}" if parsed.port else ""
        proxy["url"] = f"{parsed.scheme}://{host}{port}"
    return safe


def validate_runtime_args(args: argparse.Namespace) -> None:
    if args.rounds < 1 or args.rounds > 100:
        raise ValueError(f"--rounds must be between 1 and 100 (got {args.rounds})")
    if args.wait_timeout_ms < 1000 or args.wait_timeout_ms > 420000:
        raise ValueError(
            f"--wait-timeout-ms must be between 1000 and 420000 (got {args.wait_timeout_ms})"
        )
    if args.boot_timeout_s <= 0:
        raise ValueError("--boot-timeout-s must be > 0")
    if args.poll_interval_s <= 0:
        raise ValueError("--poll-interval-s must be > 0")
    if args.http_timeout_s <= 0:
        raise ValueError("--http-timeout-s must be > 0")
    if args.wait_until not in WAIT_UNTIL_CHOICES:
        raise ValueError(f"invalid --wait-until {args.wait_until!r}")
    if args.profile not in RSI_PROFILES:
        raise ValueError(f"invalid --profile {args.profile!r}")
    if not args.suite.strip():
        raise ValueError("--suite must be non-empty")


class CloudVMClient:
    """Minimal stdlib HTTP client for /v1/vms/* lifecycle endpoints."""

    def __init__(
        self,
        base_url: str,
        api_key: str,
        timeout_s: float = 30.0,
        insecure: bool = False,
        extra_secrets: Tuple[str, ...] = (),
    ) -> None:
        self.base_url = _validate_base_url(base_url)
        self._api_key = api_key
        self.timeout_s = timeout_s
        self.api_calls = 0
        self._secrets = tuple(s for s in (api_key, *extra_secrets) if s)
        self._ssl_ctx: Optional[ssl.SSLContext] = None
        if insecure:
            ctx = ssl.create_default_context()
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            self._ssl_ctx = ctx

    def request_json(
        self,
        method: str,
        path: str,
        body: Optional[Dict[str, Any]] = None,
        timeout_s: Optional[float] = None,
        allow_statuses: Tuple[int, ...] = (),
    ) -> Tuple[int, Any]:
        url = f"{self.base_url}{path}"
        data = None
        headers = {
            "Accept": "application/json",
            "User-Agent": f"selkies-qemu-rsi-driver/{DRIVER_VERSION}",
        }
        if self._api_key:
            headers["Authorization"] = f"Bearer {self._api_key}"
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        eff_timeout = timeout_s if timeout_s is not None else self.timeout_s
        self.api_calls += 1
        try:
            with urllib.request.urlopen(req, timeout=eff_timeout, context=self._ssl_ctx) as resp:
                status = int(resp.getcode())
                raw = resp.read(2 * 1024 * 1024)
                return status, _decode_json_body(raw)
        except urllib.error.HTTPError as exc:
            status = int(exc.code)
            raw = exc.read(64 * 1024) if exc.fp is not None else b""
            if status in allow_statuses:
                return status, _decode_json_body(raw)
            msg = _redact(raw.decode("utf-8", errors="replace").strip(), self._secrets)
            if len(msg) > 400:
                msg = msg[:400] + "..."
            raise DriverError(
                f"{method} {path} failed with HTTP {status}: {msg or exc.reason}",
                status=status,
                path=path,
            ) from None
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            msg = _redact(str(exc), self._secrets)
            raise DriverError(f"{method} {path} transport error: {msg}", path=path) from None


def _decode_json_body(raw: bytes) -> Any:
    if not raw or not raw.strip():
        return None
    try:
        return json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return {"raw_text": raw.decode("utf-8", errors="replace")[:400]}


def resolve_vm_endpoints(
    vm_row: Dict[str, Any],
    monitor_resp: Optional[Dict[str, Any]] = None,
    prefer_lan: bool = False,
) -> Dict[str, Any]:
    """Resolve safe, token-scrubbed automation/monitor endpoints from a cloud VM row."""
    raw_ep = vm_row.get("endpoints") if isinstance(vm_row.get("endpoints"), dict) else {}
    safe_ep: Dict[str, Optional[str]] = {}
    for key in (
        "console_dbus",
        "console_dbus_lan",
        "console",
        "console_lan",
        "web",
        "web_lan",
        "shell",
        "shell_lan",
        "rdp",
        "vnc",
    ):
        val = raw_ep.get(key)
        safe_ep[key] = _strip_query_token(val) if isinstance(val, str) else None

    if prefer_lan:
        candidates = (
            "console_dbus_lan",
            "console_dbus",
            "console_lan",
            "console",
            "web_lan",
            "web",
        )
    else:
        candidates = (
            "console_dbus",
            "console_dbus_lan",
            "console",
            "console_lan",
            "web",
            "web_lan",
        )

    primary_key = None
    primary_url = None
    for key in candidates:
        if safe_ep.get(key):
            primary_key = key
            primary_url = safe_ep[key]
            break

    monitor: Dict[str, Any] = {"ticket_issued": False, "mode": None, "monitor_path": None}
    if isinstance(monitor_resp, dict):
        monitor["ticket_issued"] = bool(monitor_resp.get("ticket"))
        monitor["mode"] = monitor_resp.get("mode")
        monitor["expires_at"] = monitor_resp.get("expires_at")
        raw_mon_url = monitor_resp.get("monitor_url")
        if isinstance(raw_mon_url, str):
            monitor["monitor_path"] = _strip_query_token(raw_mon_url)

    return {
        "primary_kind": primary_key,
        "primary_url": primary_url,
        "endpoints": safe_ep,
        "monitor": monitor,
    }


def _poll_vm_running(
    client: CloudVMClient,
    vm_id: str,
    boot_timeout_s: float,
    poll_interval_s: float,
    log: Callable[[str], None],
) -> Tuple[Dict[str, Any], float]:
    start = time.monotonic()
    deadline = start + boot_timeout_s
    last_status = "unknown"
    while True:
        _, row = client.request_json("GET", f"/v1/vms/{urllib.parse.quote(vm_id, safe='')}")
        if not isinstance(row, dict):
            raise DriverError(f"GET /v1/vms/{vm_id} returned non-object response")
        status = str(row.get("status") or "").strip().lower()
        if status != last_status:
            log(f"[cloud-vm] vm={vm_id} status={status or 'unknown'}")
            last_status = status
        if status == "running":
            return row, round(time.monotonic() - start, 3)
        if status in TERMINAL_ERROR_STATES:
            raise DriverError(f"VM {vm_id} entered terminal status {status!r}")
        if time.monotonic() >= deadline:
            raise DriverError(
                f"timed out after {boot_timeout_s:.1f}s waiting for VM {vm_id} to reach running (last status={status!r})"
            )
        sleep_s = min(poll_interval_s, max(0.05, deadline - time.monotonic()))
        time.sleep(sleep_s)


def _delete_vm_with_retries(
    client: CloudVMClient,
    vm_id: str,
    attempts: int = 3,
    retry_delay_s: float = 0.5,
    log: Callable[[str], None] = lambda _m: None,
) -> Dict[str, Any]:
    path = f"/v1/vms/{urllib.parse.quote(vm_id, safe='')}"
    last_err: Optional[str] = None
    for attempt in range(1, attempts + 1):
        try:
            status, _ = client.request_json(
                "DELETE",
                path,
                timeout_s=max(client.timeout_s, 60.0),
                allow_statuses=(404,),
            )
            if status in (200, 202, 204, 404):
                log(f"[cloud-vm] teardown vm={vm_id} deleted status={status} attempt={attempt}")
                return {
                    "attempted": True,
                    "kept": False,
                    "deleted": True,
                    "status_code": status,
                    "attempts": attempt,
                    "error": None,
                }
            last_err = f"unexpected HTTP {status}"
        except DriverError as exc:
            last_err = str(exc)
            # Do not spin on 4xx client errors other than 429/404.
            if exc.status is not None and 400 <= exc.status < 500 and exc.status != 429:
                break
        if attempt < attempts:
            time.sleep(retry_delay_s * attempt)
    log(f"[cloud-vm] teardown FAILED vm={vm_id}: {last_err}")
    return {
        "attempted": True,
        "kept": False,
        "deleted": False,
        "status_code": None,
        "attempts": attempts,
        "error": last_err,
    }


def _run_smoke_suite(
    client: CloudVMClient,
    vm_id: str,
    guest_os: str,
    endpoints: Dict[str, Any],
    rounds: int,
    exec_probe: bool,
) -> Dict[str, Any]:
    q_id = urllib.parse.quote(vm_id, safe="")
    round_results: List[Dict[str, Any]] = []
    all_passed = True

    for rnd in range(1, rounds + 1):
        t0 = time.monotonic()
        checks: List[Dict[str, Any]] = []

        # Check 1: desktop/availability probe (409/404/501 recorded as non-passing check)
        avail_status, avail_body = client.request_json(
            "GET",
            f"/v1/vms/{q_id}/desktop/availability",
            allow_statuses=(404, 409, 501),
        )
        capabilities: Dict[str, Optional[bool]] = {}
        if isinstance(avail_body, dict):
            for cap in ("screenshot", "input", "windows"):
                val = avail_body.get(cap)
                if isinstance(val, dict) and isinstance(val.get("available"), bool):
                    capabilities[cap] = val["available"]
                elif isinstance(val, bool):
                    capabilities[cap] = val
        checks.append(
            {
                "name": "desktop_availability",
                "passed": avail_status == 200,
                "status_code": avail_status,
                "capabilities": capabilities or None,
                "detail": avail_body if isinstance(avail_body, dict) else None,
            }
        )

        # Check 2: resolved endpoint or monitor ticket present
        has_ep = bool(endpoints.get("primary_url")) or bool(
            (endpoints.get("monitor") or {}).get("ticket_issued")
        )
        checks.append(
            {
                "name": "endpoint_resolved",
                "passed": has_ep,
                "primary_kind": endpoints.get("primary_kind"),
                "ticket_issued": bool((endpoints.get("monitor") or {}).get("ticket_issued")),
            }
        )

        # Check 3: optional non-mutating guest exec probe
        if exec_probe and guest_os in ("windows", "macos"):
            script = "Write-Output rsi-ok" if guest_os == "windows" else "echo rsi-ok"
            shell = "powershell" if guest_os == "windows" else "sh"
            ex_status, ex_body = client.request_json(
                "POST",
                f"/v1/vms/{q_id}/exec",
                body={"script": script, "shell": shell, "timeout_ms": 15000},
                timeout_s=30.0,
                allow_statuses=(404, 409, 501),
            )
            stdout = ""
            exit_code = None
            if isinstance(ex_body, dict):
                stdout = str(ex_body.get("stdout") or "")
                exit_code = ex_body.get("exit_code")
            checks.append(
                {
                    "name": "guest_exec_echo",
                    "passed": ex_status == 200 and exit_code == 0 and "rsi-ok" in stdout,
                    "status_code": ex_status,
                    "exit_code": exit_code,
                }
            )

        rnd_passed = all(c["passed"] for c in checks)
        if not rnd_passed:
            all_passed = False
        round_results.append(
            {
                "round": rnd,
                "passed": rnd_passed,
                "duration_ms": round((time.monotonic() - t0) * 1000.0, 2),
                "checks": checks,
            }
        )

    return {
        "suite": "smoke",
        "rounds_requested": rounds,
        "rounds_completed": len(round_results),
        "rounds_passed": sum(1 for r in round_results if r["passed"]),
        "rounds_failed": sum(1 for r in round_results if not r["passed"]),
        "passed": all_passed,
        "rounds": round_results,
    }


def _run_custom_cmd(
    cmd_template: str,
    vm_id: str,
    api_url: str,
    guest_os: str,
    suite: str,
    profile: str,
    rounds: int,
    target: str,
    endpoints: Dict[str, Any],
    secrets: Tuple[str, ...],
    strip_env_keys: Tuple[str, ...] = ("VM_API_KEY", "VM_EGRESS_URL"),
) -> Dict[str, Any]:
    fmt_vars = {
        "vm_id": vm_id,
        "endpoint": endpoints.get("primary_url") or "",
        "api_url": api_url,
        "os": guest_os,
        "suite": suite,
        "profile": profile,
        "rounds": str(rounds),
        "target": target,
    }
    argv = [tok.format(**fmt_vars) for tok in shlex.split(cmd_template)]
    if not argv:
        raise ValueError("--cmd resolved to an empty command")

    env = dict(os.environ)
    for secret_env in strip_env_keys:
        if secret_env:
            env.pop(secret_env, None)
    env["CLOUD_VM_ID"] = vm_id
    env["CLOUD_VM_AUTOMATION_URL"] = endpoints.get("primary_url") or ""
    env["CLOUD_VM_MONITOR_MODE"] = str((endpoints.get("monitor") or {}).get("mode") or "")
    env["RSI_SUITE"] = suite
    env["RSI_PROFILE"] = profile
    env["RSI_ROUNDS"] = str(rounds)
    env["RSI_TARGET"] = target

    t0 = time.monotonic()
    res = subprocess.run(argv, env=env, capture_output=True, text=True)
    dur_ms = round((time.monotonic() - t0) * 1000.0, 2)
    stdout = _redact(res.stdout[-4000:], secrets)
    stderr = _redact(res.stderr[-4000:], secrets)
    return {
        "suite": suite,
        "mode": "custom_cmd",
        "exit_code": res.returncode,
        "duration_ms": dur_ms,
        "passed": res.returncode == 0,
        "stdout_tail": stdout,
        "stderr_tail": stderr,
    }


def _run_rsi_suite_invocation(
    args: argparse.Namespace,
    vm_id: str,
    api_url: str,
    endpoints: Dict[str, Any],
    secrets: Tuple[str, ...],
) -> Dict[str, Any]:
    """Run an RSI suite (`s1..s6`/`rsi`) via bench/rsi/rsi.py if target is configured."""
    rsi_py = os.path.join(HERE, "rsi.py")
    if not args.target:
        return {
            "suite": args.suite,
            "mode": "rsi_cli",
            "passed": False,
            "error": (
                "RSI media suites (s1..s6) require --target (and a local decoder container / "
                "loopback target) or --cmd to execute a custom harness against the VM endpoint. "
                "Use --suite smoke for API/endpoint verification without a decoder container."
            ),
            "rounds_requested": args.rounds,
            "rounds_completed": 0,
        }
    suites_csv = "s1,s2,s3,s4,s5,s6" if args.suite in ("rsi", "all") else args.suite
    round_results: List[Dict[str, Any]] = []
    all_passed = True
    for rnd in range(1, args.rounds + 1):
        cmd = [
            sys.executable,
            rsi_py,
            "eval",
            "--target",
            args.target,
            "--profile",
            args.profile,
            "--suites",
            suites_csv,
            "--label",
            f"bp_{args.os}_r{rnd}",
        ]
        env = dict(os.environ)
        env["CLOUD_VM_ID"] = vm_id
        env["CLOUD_VM_AUTOMATION_URL"] = endpoints.get("primary_url") or ""
        t0 = time.monotonic()
        res = subprocess.run(cmd, env=env, capture_output=True, text=True)
        rnd_ok = res.returncode == 0
        if not rnd_ok:
            all_passed = False
        round_results.append(
            {
                "round": rnd,
                "exit_code": res.returncode,
                "duration_ms": round((time.monotonic() - t0) * 1000.0, 2),
                "passed": rnd_ok,
                "stdout_tail": _redact(res.stdout[-2000:], secrets),
                "stderr_tail": _redact(res.stderr[-2000:], secrets),
            }
        )
    return {
        "suite": suites_csv,
        "mode": "rsi_cli",
        "target": args.target,
        "profile": args.profile,
        "rounds_requested": args.rounds,
        "rounds_completed": len(round_results),
        "rounds_passed": sum(1 for r in round_results if r["passed"]),
        "rounds_failed": sum(1 for r in round_results if not r["passed"]),
        "passed": all_passed,
        "rounds": round_results,
    }


def _build_dry_run_plan(
    api_url: str,
    create_payload: Dict[str, Any],
    args: argparse.Namespace,
    warnings: List[str],
    meta: Dict[str, Any],
) -> Dict[str, Any]:
    safe_payload = _mask_payload_for_report(create_payload)
    wait_payload = {"until": args.wait_until, "timeout_ms": args.wait_timeout_ms}
    return {
        "driver_version": DRIVER_VERSION,
        "timestamp": _utc_now_iso(),
        "dry_run": True,
        "api_url": api_url,
        "api_calls": 0,
        "passed": True,
        "warnings": warnings,
        "request_meta": meta,
        "plan": {
            "create": {"method": "POST", "path": "/v1/vms", "body": safe_payload},
            "poll": {
                "method": "GET",
                "path": "/v1/vms/{vm_id}",
                "until_status": "running",
                "boot_timeout_s": args.boot_timeout_s,
                "poll_interval_s": args.poll_interval_s,
            },
            "wait": {
                "enabled": not args.skip_wait,
                "method": "POST",
                "path": "/v1/vms/{vm_id}/wait",
                "body": wait_payload,
            },
            "resolve_endpoints": {
                "monitor_ticket": {
                    "enabled": not args.skip_monitor_ticket,
                    "method": "POST",
                    "path": "/v1/vms/{vm_id}/monitor/ticket",
                },
                "desktop_availability": {
                    "method": "GET",
                    "path": "/v1/vms/{vm_id}/desktop/availability",
                },
            },
            "benchmark": {
                "suite": args.suite,
                "profile": args.profile,
                "rounds": args.rounds,
                "target": args.target or None,
                "custom_cmd": bool(args.cmd),
                "exec_probe": bool(args.exec_probe),
            },
            "teardown": {
                "method": "DELETE",
                "path": "/v1/vms/{vm_id}",
                "guaranteed_finally": not args.keep,
                "keep": bool(args.keep),
            },
        },
        "teardown": {
            "attempted": False,
            "kept": bool(args.keep),
            "deleted": False,
            "status_code": None,
            "attempts": 0,
            "error": None,
        },
    }


def _write_scorecard(scorecard: Dict[str, Any], out_path: str, secrets: Tuple[str, ...]) -> None:
    clean = _redact_obj(scorecard, secrets)
    rendered = json.dumps(clean, indent=2, sort_keys=True)
    for secret in secrets:
        if secret and len(secret) >= 4 and secret in rendered:
            raise DriverError("refusing to emit scorecard containing sensitive credential material")
    if out_path:
        parent = os.path.dirname(os.path.abspath(out_path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        tmp = out_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            fh.write(rendered + "\n")
        os.replace(tmp, out_path)
    print(rendered)


def run_driver(args: argparse.Namespace) -> int:
    log = lambda msg: print(msg, file=sys.stderr, flush=True)
    raw_api_url = args.api_url or os.environ.get("VM_API_URL") or DEFAULT_API_URL
    api_key = os.environ.get(args.api_key_env, "").strip()
    egress_env = (args.egress_url_env or "VM_EGRESS_URL").strip()
    egress_secret = os.environ.get(egress_env, "").strip()
    secrets = tuple(s for s in (api_key, egress_secret) if s)

    try:
        api_url = _validate_base_url(raw_api_url)
        validate_runtime_args(args)
        create_payload, warnings, meta = build_create_payload(args)
    except ValueError as exc:
        err_card = {
            "driver_version": DRIVER_VERSION,
            "timestamp": _utc_now_iso(),
            "dry_run": bool(args.dry_run),
            "passed": False,
            "error": _redact(str(exc), secrets),
        }
        _write_scorecard(err_card, args.out, secrets)
        return 2

    if args.dry_run:
        card = _build_dry_run_plan(api_url, create_payload, args, warnings, meta)
        _write_scorecard(card, args.out, secrets)
        return 0

    if not api_key:
        err_card = {
            "driver_version": DRIVER_VERSION,
            "timestamp": _utc_now_iso(),
            "dry_run": False,
            "api_url": api_url,
            "api_calls": 0,
            "passed": False,
            "error": f"missing API key: set environment variable {args.api_key_env}",
        }
        _write_scorecard(err_card, args.out, secrets)
        return 2

    insecure = bool(args.insecure or os.environ.get("VM_API_INSECURE", "").strip() in ("1", "true", "yes"))
    client = CloudVMClient(
        base_url=api_url,
        api_key=api_key,
        timeout_s=args.http_timeout_s,
        insecure=insecure,
        extra_secrets=(egress_secret,) if egress_secret else (),
    )

    started = time.monotonic()
    vm_id: Optional[str] = None
    boot_elapsed_s: Optional[float] = None
    endpoints: Optional[Dict[str, Any]] = None
    wait_result: Optional[Dict[str, Any]] = None
    suite_result: Optional[Dict[str, Any]] = None
    error_msg: Optional[str] = None
    passed = False
    teardown: Dict[str, Any] = {
        "attempted": False,
        "kept": bool(args.keep),
        "deleted": False,
        "status_code": None,
        "attempts": 0,
        "error": None,
    }

    try:
        log(f"[cloud-vm] creating ephemeral VM os={create_payload['os']} name={create_payload['name']}")
        create_status, created = client.request_json(
            "POST",
            "/v1/vms",
            body=create_payload,
            timeout_s=max(args.http_timeout_s, 60.0),
        )
        if not isinstance(created, dict) or not created.get("id"):
            raise DriverError(
                f"POST /v1/vms returned HTTP {create_status} without a VM id"
            )
        vm_id = str(created["id"])
        log(f"[cloud-vm] created vm={vm_id} (status={created.get('status')})")

        vm_row, boot_elapsed_s = _poll_vm_running(
            client, vm_id, args.boot_timeout_s, args.poll_interval_s, log
        )

        if not args.skip_wait:
            wait_http_timeout = max(args.http_timeout_s, (args.wait_timeout_ms / 1000.0) + 15.0)
            w_status, w_body = client.request_json(
                "POST",
                f"/v1/vms/{urllib.parse.quote(vm_id, safe='')}/wait",
                body={"until": args.wait_until, "timeout_ms": args.wait_timeout_ms},
                timeout_s=wait_http_timeout,
                allow_statuses=(404, 409, 501),
            )
            wait_met: Optional[bool] = None
            if isinstance(w_body, dict) and isinstance(w_body.get("met"), bool):
                wait_met = w_body["met"]
            wait_ok = (w_status == 200) and (wait_met is not False)
            wait_result = {
                "status_code": w_status,
                "until": args.wait_until,
                "met": wait_met,
                "ok": wait_ok,
            }
            if isinstance(w_body, dict):
                for field in ("state", "guest_ready", "desktop_ready"):
                    if field in w_body:
                        wait_result[field] = w_body[field]
                if not wait_ok:
                    wait_result["detail"] = w_body.get("error") or w_body.get("message") or (
                        "wait_condition_not_met" if wait_met is False else None
                    )

        monitor_resp = None
        if not args.skip_monitor_ticket:
            m_status, m_body = client.request_json(
                "POST",
                f"/v1/vms/{urllib.parse.quote(vm_id, safe='')}/monitor/ticket",
                allow_statuses=(404, 409, 501),
            )
            if m_status == 200 and isinstance(m_body, dict):
                monitor_resp = m_body

        endpoints = resolve_vm_endpoints(vm_row, monitor_resp=monitor_resp, prefer_lan=args.prefer_lan)

        if args.cmd:
            suite_result = _run_custom_cmd(
                args.cmd,
                vm_id=vm_id,
                api_url=api_url,
                guest_os=create_payload["os"],
                suite=args.suite,
                profile=args.profile,
                rounds=args.rounds,
                target=args.target,
                endpoints=endpoints,
                secrets=secrets,
                strip_env_keys=(args.api_key_env, egress_env, "VM_API_KEY", "VM_EGRESS_URL"),
            )
        elif args.suite.strip().lower() == "smoke":
            suite_result = _run_smoke_suite(
                client,
                vm_id=vm_id,
                guest_os=create_payload["os"],
                endpoints=endpoints,
                rounds=args.rounds,
                exec_probe=args.exec_probe,
            )
        else:
            suite_result = _run_rsi_suite_invocation(
                args,
                vm_id=vm_id,
                api_url=api_url,
                endpoints=endpoints,
                secrets=secrets,
            )

        passed = bool(suite_result and suite_result.get("passed"))
    except KeyboardInterrupt:
        error_msg = "interrupted by user"
        passed = False
    except Exception as exc:  # noqa: BLE001 — guaranteed teardown path
        error_msg = _redact(str(exc), secrets)
        passed = False
    finally:
        if vm_id is not None:
            if args.keep:
                log(f"[cloud-vm] --keep set; leaving vm={vm_id} running")
                teardown = {
                    "attempted": False,
                    "kept": True,
                    "deleted": False,
                    "status_code": None,
                    "attempts": 0,
                    "error": None,
                }
            else:
                teardown = _delete_vm_with_retries(
                    client,
                    vm_id,
                    attempts=args.teardown_retries,
                    retry_delay_s=args.teardown_retry_delay_s,
                    log=log,
                )

    scorecard = {
        "driver_version": DRIVER_VERSION,
        "timestamp": _utc_now_iso(),
        "dry_run": False,
        "api_url": api_url,
        "api_calls": client.api_calls,
        "duration_s": round(time.monotonic() - started, 3),
        "vm_id": vm_id,
        "boot_elapsed_s": boot_elapsed_s,
        "request_meta": meta,
        "create_payload": _mask_payload_for_report(create_payload),
        "wait": wait_result,
        "endpoints": endpoints,
        "suite_result": suite_result,
        "warnings": warnings,
        "error": error_msg,
        "teardown": teardown,
        "passed": passed and (args.keep or vm_id is None or bool(teardown.get("deleted"))),
    }
    _write_scorecard(scorecard, args.out, secrets)
    return 0 if scorecard["passed"] else 1


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        prog="cloud_vm_driver.py",
        description="Run selkies-qemu RSI/smoke benchmarks against ephemeral Cloud VMs.",
    )
    ap.add_argument("--api-url", default="", help=f"cloud VM API base URL (env VM_API_URL, default {DEFAULT_API_URL})")
    ap.add_argument("--api-key-env", default="VM_API_KEY", help="Env var holding the cloud VM API Bearer key")
    ap.add_argument("--insecure", action="store_true", help="Disable TLS verification (for LAN self-signed certs)")

    # VM provisioning options
    ap.add_argument("--os", default="windows", choices=ALLOWED_OS, help="Guest OS for ephemeral VM")
    ap.add_argument("--name", default="", help="Optional VM name (1..64 chars; auto-generated if omitted)")
    ap.add_argument("--size", default="medium", choices=sorted(SIZE_PRESETS), help="Named CPU/RAM/disk preset")
    ap.add_argument("--ram-size", default="", help="Explicit RAM size (e.g. 8G, 4096M)")
    ap.add_argument("--cpu-cores", type=int, default=None, help="Explicit vCPU count (1..16)")
    ap.add_argument("--disk-size", default="", help="Explicit disk size (e.g. 80G)")
    ap.add_argument("--storage-type", default="", choices=("", *STORAGE_TYPES))
    ap.add_argument("--version", default="", help="Optional OS/golden version string (1..16 chars)")
    ap.add_argument("--golden", default="", help="Optional golden image slug")
    ap.add_argument("--hardware-profile", default="", help="Optional hardware_profile_id slug or 'auto'")
    ap.add_argument("--control-profile", default="disposable_automation", choices=CONTROL_PROFILES)
    ap.add_argument("--target-machine-id", default="", help="Optional compute machine UUID or 'auto'")
    ap.add_argument("--arch", default="", help="Optional architecture metadata hint (e.g. amd64, arm64)")

    # Optional egress policy
    ap.add_argument("--egress-mode", default="", choices=("", *EGRESS_MODES))
    ap.add_argument("--egress-country", default="")
    ap.add_argument("--egress-city", default="")
    ap.add_argument("--egress-ip-type", default="", choices=("", *IP_TYPES))
    ap.add_argument("--egress-provider-id", default="")
    ap.add_argument("--egress-url-env", default="VM_EGRESS_URL", help="Env var holding BYO proxy URL when --egress-mode=byo")

    # Wait / endpoint options
    ap.add_argument("--wait-until", default="guest_ready", choices=WAIT_UNTIL_CHOICES)
    ap.add_argument("--wait-timeout-ms", type=int, default=120000)
    ap.add_argument("--skip-wait", action="store_true")
    ap.add_argument("--skip-monitor-ticket", action="store_true")
    ap.add_argument("--prefer-lan", action="store_true")
    ap.add_argument("--boot-timeout-s", type=float, default=300.0)
    ap.add_argument("--poll-interval-s", type=float, default=3.0)
    ap.add_argument("--http-timeout-s", type=float, default=30.0)

    # Suite options
    ap.add_argument("--profile", default="quick", choices=RSI_PROFILES, help="RSI benchmark profile")
    ap.add_argument("--suite", default="smoke", help="Suite to run: smoke, rsi, all, s1..s6, or label for --cmd")
    ap.add_argument("--rounds", type=int, default=1, help="Number of benchmark rounds to run (1..100)")
    ap.add_argument("--target", default="", help="RSI target name (from bench/rsi/config.py) when running s1..s6")
    ap.add_argument("--cmd", default="", help="Custom command template (no shell; supports {vm_id},{endpoint},{api_url},{os},{suite},{profile},{rounds},{target})")
    ap.add_argument("--exec-probe", action="store_true", help="Include guest /exec echo probe during smoke suite (windows/macos)")

    # Safety / output options
    ap.add_argument("--dry-run", action="store_true", help="Validate full payload & lifecycle with zero API calls")
    ap.add_argument("--strict-schema", action="store_true", help="Reject os values not yet in live vmwire.CreateBody")
    ap.add_argument("--keep", action="store_true", help="Keep VM running after benchmark (debugging opt-in)")
    ap.add_argument("--teardown-retries", type=int, default=3)
    ap.add_argument("--teardown-retry-delay-s", type=float, default=0.5)
    ap.add_argument("--out", default="", help="Write JSON scorecard to this path")
    return ap


def main(argv: Optional[List[str]] = None) -> int:
    ap = build_parser()
    args = ap.parse_args(argv)
    return run_driver(args)


if __name__ == "__main__":
    sys.exit(main())
