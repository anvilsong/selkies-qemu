# Contributing to selkies-qemu

Thank you for your interest in contributing to `selkies-qemu`!

## Design Principles

1. **Pure-Rust, lean dependencies:** `selkies-qemu` stays pure Rust (`edition = "2024"`, MSRV `1.89`, zero C-FFI — `wayland-client` pure-Rust backend with no `libwayland-dev` requirement) so it compiles and tests cleanly on both Linux and macOS.
2. **Clean license hygiene:** All code in this repository is licensed under **Apache-2.0**. Keep `selkies-qemu` out-of-process from upstream Selkies' prebuilt release bundle and never link GPL libraries into the `selkies-qemu` binary.
3. **Security first:**
   - Never pass guest passwords or auth tokens on process command lines (`argv`). Use `/from-stdin` pipes or mounted secret files (`RDP_PASSWORD_FILE`).
   - Keep `SELKIES_MASTER_TOKEN` and `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD` pinned empty whenever Basic auth is enabled so WebSocket upgrades cannot bypass authentication.
   - Keep the upstream Selkies release bundle pinned by exact version and SHA-256 digest in `Dockerfile` and `Cargo.lock` committed.
4. **Upstream where appropriate:** Generic improvements to Selkies itself (encoder rate control, transport, Smithay compositor, core web client) belong upstream in [`selkies-project/selkies`](https://github.com/selkies-project/selkies). This repository focuses strictly on the QEMU D-Bus/QMP and FreeRDP 3.x sidecar bridge.

## Local Development

### Prerequisites

- Rust 1.89+ (`rustfmt` and `clippy` components)
- `shellcheck` (for linting shell harness scripts)
- Docker with Buildx (for container builds on `linux/amd64`)

### Running Checks Locally

```bash
# Rust formatting, lints, locked unit tests, and release build
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked --bin selkies-qemu

# Shell syntax and lint checks
bash -n examples/qemu-launch.sh examples/test-harness/*.sh examples/test-harness/lib/*.sh
shellcheck examples/qemu-launch.sh
shellcheck -x -P examples/test-harness examples/test-harness/*.sh examples/test-harness/lib/*.sh

# Container build
docker build --platform linux/amd64 -t selkies-qemu:dev .
```

## Updating the Pinned Selkies Bundle

When bumping `SELKIES_VERSION` in `Dockerfile`:

1. Fetch the official `SHA256SUMS` from the `selkies-project/selkies` GitHub release and update `SELKIES_VERSION` and `SELKIES_BUNDLE_SHA256` in `Dockerfile`.
2. Verify a full `docker build` passes the build-time `selkies --version`, XLibre `Xvfb -glamor`, XKB, and supervised binary checks.
3. Run the live golden-image harness (`examples/test-harness/verify.sh`) against both macOS (`--wayland`) and Windows (`xfreerdp3`).

## Submitting Pull Requests

- Keep PRs focused on a single bug fix or feature.
- Add unit tests for new protocol, config, or supervision logic (using in-memory fakes/sockets so tests run without a live QEMU or Wayland daemon).
- Update `README.md` if you add or change environment variables, CLI flags, or Compose examples.
- Ensure all CI checks pass before requesting review.

By submitting a pull request, you agree that your contributions will be licensed under the [Apache License 2.0](LICENSE).
