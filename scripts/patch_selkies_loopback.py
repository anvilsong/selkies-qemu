#!/usr/bin/env python3
"""Optional Selkies 1.x bind-host hardening patch (`SELKIES_BIND_HOST`).

Background:
  Selkies 2.0.0 natively controls its bind interface via `--public` vs default
  loopback binding. Older Selkies 1.x installations, however, hardcode
  `"0.0.0.0"` for both the data WebSocket server (`ws_async.serve`) and the
  control-plane listener (`web.TCPSite`). When a reverse proxy terminates
  authentication in front of Selkies inside the same container or network
  namespace, leaving those sockets bound to `0.0.0.0` exposes unauthenticated
  desktop streaming and input to peer containers on the bridge network.

What this script does:
  Rewrites the two hardcoded `"0.0.0.0"` bind addresses in Selkies 1.x's
  `selkies.py` to read `os.environ.get("SELKIES_BIND_HOST", "127.0.0.1")`,
  defaulting safely to loopback while still allowing explicit opt-in via
  `SELKIES_BIND_HOST=0.0.0.0`.

Anchored and idempotent: fails with a non-zero exit code if an expected anchor
is missing so an image build never silently ships an unpatched Selkies 1.x.

Usage:
    patch_selkies_loopback.py [--path /path/to/selkies.py] [--check]
"""
import argparse
import glob
import sys
from pathlib import Path

DEFAULT_SEARCH_GLOBS = (
    "/usr/local/lib/python3*/site-packages/selkies/selkies.py",
    "/usr/lib/python3*/dist-packages/selkies/selkies.py",
    "/opt/*/lib/python3*/site-packages/selkies/selkies.py",
)

PATCHES = [
    (
        "ws-data-bind",
        """                async with ws_async.serve(
                    self.ws_handler,
                    "0.0.0.0",
                    self.port,""",
        """                async with ws_async.serve(
                    self.ws_handler,
                    os.environ.get("SELKIES_BIND_HOST", "127.0.0.1"),
                    self.port,""",
    ),
    (
        "control-plane-bind",
        "web.TCPSite(control_plane_runner, '0.0.0.0', settings.control_port)",
        "web.TCPSite(control_plane_runner, os.environ.get('SELKIES_BIND_HOST', '127.0.0.1'), settings.control_port)",
    ),
]


def locate_selkies_py(explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            raise SystemExit(f"patch_selkies_loopback: file not found: {p}")
        return p

    found: list[str] = []
    for pattern in DEFAULT_SEARCH_GLOBS:
        found.extend(glob.glob(pattern))
    found = sorted(set(found))
    if len(found) != 1:
        raise SystemExit(
            f"patch_selkies_loopback: expected 1 selkies.py, found {found}; "
            "pass --path explicitly"
        )
    return Path(found[0])


def patch_selkies_py(path: Path, check: bool) -> str:
    src = path.read_text(encoding="utf-8")
    already = all(new in src for _, _, new in PATCHES)
    if already:
        return f"already-patched: {path}"

    changed = False
    for name, old, new in PATCHES:
        if new in src:
            continue
        count = src.count(old)
        if count != 1:
            raise SystemExit(
                f"patch_selkies_loopback: anchor {name!r} found {count} times "
                f"in {path} (expected 1)"
            )
        src = src.replace(old, new)
        changed = True

    if check:
        return f"would-patch: {path}"
    if changed:
        path.write_text(src, encoding="utf-8")
    return f"patched: {path}"


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Make Selkies 1.x bind addresses configurable via SELKIES_BIND_HOST (default 127.0.0.1)."
    )
    parser.add_argument(
        "--path",
        help="Path to selkies/selkies.py (auto-detected if omitted)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify anchors without modifying files",
    )
    args = parser.parse_args()
    target = locate_selkies_py(args.path)
    print(patch_selkies_py(target, check=args.check))


if __name__ == "__main__":
    main()
