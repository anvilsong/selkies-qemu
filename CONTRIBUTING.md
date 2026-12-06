# Contributing to selkies-qemu

Thank you for your interest in contributing to `selkies-qemu`!

## Design Principles

1. **Zero external Go dependencies:** `go.mod` must remain pure Go standard library (`CGO_ENABLED=0`, zero `require` directives). Keeping the sidecar self-contained and dependency-free is a core design invariant enforced by CI.
2. **Clean license hygiene:** All code in this repository is licensed under **Apache-2.0**. Do not introduce GPL-licensed base images or dependencies into the Go binary or `Dockerfile`.
3. **Security first:**
   - Never pass guest passwords or auth tokens on process command lines (`argv`). Use `/from-stdin` pipes or mounted secret files (`RDP_PASSWORD_FILE`).
   - Keep `SELKIES_MASTER_TOKEN` pinned empty whenever Basic auth is enabled so WebSocket upgrades cannot bypass authentication.
   - Keep Python dependencies hash-locked in `scripts/selkies-requirements.txt` and URL wheels verified by SHA-256 in `Dockerfile`.
4. **Upstream where appropriate:** Generic improvements to Selkies itself (encoder rate control, transport, core web client) belong upstream in [`selkies-project/selkies`](https://github.com/selkies-project/selkies). This repository focuses strictly on the QEMU D-Bus/QMP and FreeRDP 3.x sidecar bridge.

## Local Development

### Prerequisites

- Go 1.24+
- Python 3.12+ (for verifying helper scripts)
- Docker with Buildx (for container builds on `linux/amd64`)

### Running Checks Locally

```bash
# Verify zero external Go dependencies
! grep -E '^[[:space:]]*require[[:space:]]' go.mod

# Go vet, race tests, and static build
CGO_ENABLED=0 go vet ./...
go test -race -count=1 ./...
CGO_ENABLED=0 go test -count=1 ./...
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags="-s -w" -o /tmp/selkies-qemu ./cmd/selkies-qemu

# Script syntax checks
python3 -m py_compile scripts/*.py
bash -n examples/qemu-launch.sh

# Container build
docker build --platform linux/amd64 -t selkies-qemu:dev .
```

## Updating Pinned Python Dependencies

When bumping `selkies`, `pixelflux`, or `pcmflux`:

1. Update the wheel URLs and SHA-256 digests in `Dockerfile`.
2. Regenerate `scripts/selkies-requirements.txt` inside `python:3.12-slim-bookworm` after pre-installing the pinned `pixelflux`, `pcmflux`, and `python-xlib` wheels (`pip install --dry-run --report report.json selkies==<version>`).
3. Verify `scripts/patch_selkies_clipboard.py` against the new bundle with `--check` (or re-derive its anchors if the upstream web bundle changed).
4. Verify a full `docker build` passes the build-time import and binary checks.

## Submitting Pull Requests

- Keep PRs focused on a single bug fix or feature.
- Add unit tests for new protocol, config, or supervision logic (using fakes/interfaces so tests run without a live QEMU or Xvfb daemon).
- Update `README.md` if you add or change environment variables, CLI flags, or Compose examples.
- Ensure all CI checks pass before requesting review.

By submitting a pull request, you agree that your contributions will be licensed under the [Apache License 2.0](LICENSE).
