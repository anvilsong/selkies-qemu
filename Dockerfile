# syntax=docker/dockerfile:1.7

# selkies-qemu — Pure-Rust sidecar bridging QEMU (-display dbus + QMP) and
# FreeRDP 3.x (xfreerdp3 / wlfreerdp3) into Selkies 2.3.0 (pure-Rust server +
# embedded Smithay Wayland compositor + patched XLibre Xvfb).
#
# License hygiene:
#   - selkies-qemu Rust binary: Apache-2.0 (separate process from upstream Selkies)
#   - Selkies 2.3.0 / pixelflux / pcmflux: MPL-2.0 (official SHA-256-verified bundle)
#   - FreeRDP 3.x: Apache-2.0
#   - Base images: official public Docker Hub Rust & Debian images only (zero Python runtime).
#
# Platform note: the sha256-pinned Selkies 2.3.0 glibc bundles target
# linux/amd64 (x86_64) and linux/arm64 (aarch64).

# ---- Stage 1: build the pure-Rust selkies-qemu binary ------------------------
# Built on Debian bookworm (glibc 2.36) for full forward compatibility with
# debian:trixie-slim (glibc 2.41); supports Rust edition 2024 / MSRV 1.89+.
FROM rust:1-bookworm AS rust-builder
WORKDIR /src

COPY Cargo.toml Cargo.lock* ./
COPY src ./src
COPY ui ./ui

RUN if [ -f Cargo.lock ]; then \
      cargo test --locked && cargo build --release --locked --bin selkies-qemu; \
    else \
      cargo test && cargo build --release --bin selkies-qemu; \
    fi \
 && mkdir -p /out \
 && cp /src/target/release/selkies-qemu /out/selkies-qemu \
 && strip /out/selkies-qemu

# ---- Stage 2: runtime (Debian trixie + Selkies 2.3.0 Rust bundle) ------------
# Selkies 2.3.0 ships a self-contained glibc (>=2.17) bundle containing the pure-Rust
# `selkies` server (with linked pixelflux 2.3.0, pcmflux 2.3.0, embedded Smithay
# Wayland compositor, and embedded web UI) plus the patched XLibre Xvfb exposing
# the `SELKIES-FRAMEBUFFER` zero-copy memfd extension.
FROM debian:trixie-slim

ARG TARGETARCH
ARG SELKIES_VERSION=2.3.0
ARG SELKIES_BUNDLE_SHA256_AMD64=ff9a276e0396d4630eb2d54311bfda35bba62ca0bdb717cba520e755d1a42530
ARG SELKIES_BUNDLE_SHA256_ARM64=5c27fa6a4d2ebda71fa1ef6dbe1a9bcccd983ca177258ab423eb58463b635751

LABEL org.opencontainers.image.title="selkies-qemu" \
      org.opencontainers.image.description="Pure-Rust QEMU D-Bus/QMP (Wayland 0-copy) and FreeRDP 3.x sidecar for Selkies 2.3.0" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/selkies-qemu/selkies-qemu"

# Debian trixie provides FreeRDP 3.x for both X11 (freerdp3-x11) and Wayland
# (freerdp3-wayland / wlfreerdp3), PulseAudio 17.0 (daemon + pactl/pacat for the
# container-local null-sink relay), xsetroot, and xclip.
# Debian's stock `xvfb` package is intentionally omitted so `/usr/local/bin/Xvfb`
# resolves unambiguously to the bundled patched XLibre Xvfb when X11 mode is used.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      freerdp3-x11 \
      freerdp3-wayland \
      pulseaudio \
      pulseaudio-utils \
      x11-xserver-utils \
      xclip \
      libgbm1 \
      ca-certificates \
      curl \
      procps \
 && rm -rf /var/lib/apt/lists/*

# Download, SHA-256 verify, and install the official Selkies 2.3.0 glibc bundle.
RUN set -eu; \
    case "${TARGETARCH}" in \
      amd64) SELKIES_ARCH="x86_64";  SELKIES_SHA256="${SELKIES_BUNDLE_SHA256_AMD64}" ;; \
      arm64) SELKIES_ARCH="aarch64"; SELKIES_SHA256="${SELKIES_BUNDLE_SHA256_ARM64}" ;; \
      *) echo "unsupported TARGETARCH: ${TARGETARCH:-<unset>}" >&2; exit 1 ;; \
    esac; \
    curl --proto '=https' --tlsv1.2 --fail --show-error --location --silent -o /tmp/selkies.tar.gz \
      "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/selkies-${SELKIES_VERSION}-${SELKIES_ARCH}-linux-gnu.tar.gz"; \
    echo "${SELKIES_SHA256}  /tmp/selkies.tar.gz" | sha256sum -c -; \
    mkdir -p /opt; \
    tar -xzf /tmp/selkies.tar.gz -C /opt; \
    mv "/opt/selkies-${SELKIES_VERSION}-${SELKIES_ARCH}-linux-gnu" /opt/selkies; \
    rm -f /tmp/selkies.tar.gz; \
    ln -sf /opt/selkies/bin/selkies /usr/local/bin/selkies; \
    ln -sf /opt/selkies/libexec/selkies/Xvfb /usr/local/bin/Xvfb

# Install the pure-Rust selkies-qemu binary, symlink FreeRDP 3.x wrappers, and
# create runtime directories (/tmp/selkies-runtime 0700 for Wayland/CUPS/webcam
# sockets, /var/lib/xkb 1777 for XLibre Xvfb compiled keymaps, /transfer 0755
# for confined Selkies file transfers / FreeRDP /drive:Selkies,/transfer).
COPY --from=rust-builder /out/selkies-qemu /usr/local/bin/selkies-qemu
RUN ln -sf /usr/bin/xfreerdp3 /usr/local/bin/xfreerdp \
 && ln -sf /usr/bin/wlfreerdp3 /usr/local/bin/wlfreerdp \
 && mkdir -p /var/run/pulse /run/qemu /var/lib/xkb /tmp/selkies-runtime /transfer \
 && chmod 0755 /usr/local/bin/selkies-qemu /var/run/pulse /run/qemu /transfer \
 && chmod 1777 /var/lib/xkb \
 && chmod 0700 /tmp/selkies-runtime

ENV BACKEND=dbus \
    DBUS_DISPLAY_SERVER=wayland \
    RDP_DISPLAY_SERVER=x11 \
    DISPLAY_NUM=:99 \
    DISPLAY_WIDTH=1920 \
    DISPLAY_HEIGHT=1080 \
    FPS=60 \
    SELKIES_PORT=8080 \
    SELKIES_BIND_HOST=0.0.0.0 \
    SELKIES_ENCODER=h264enc \
    XKB_CONFIG_ROOT=/opt/selkies/share/selkies/xkb \
    XDG_RUNTIME_DIR=/tmp/selkies-runtime \
    LOG_LEVEL=info

# Build-time runtime verification: confirm Selkies 2.3.0 runs, Xvfb is the
# bundled XLibre build (with -glamor / SELKIES-FRAMEBUFFER), bundled XKB/CUPS/
# V4L2 interposer assets are intact, runtime dirs exist, and all supervised
# binaries resolve.
RUN ldconfig \
 && selkies --version \
 && selkies-qemu --version \
 && test "$(command -v Xvfb)" = "/usr/local/bin/Xvfb" \
 && (Xvfb -help 2>&1 || true) | grep -q -- '-glamor' \
 && test -x /opt/selkies/libexec/selkies/xkbcomp \
 && test -f /opt/selkies/share/selkies/xkb/rules/evdev \
 && test -f /opt/selkies/lib/selkies/preload/selkies_v4l2_interposer.so \
 && test -x /opt/selkies/libexec/selkies/cups/sbin/cupsd \
 && test -d /tmp/selkies-runtime \
 && test -d /transfer \
 && for b in Xvfb xfreerdp3 xfreerdp wlfreerdp3 wlfreerdp pulseaudio pactl pacat xsetroot xclip selkies selkies-qemu; do \
      command -v "$b" >/dev/null || { echo "missing binary: $b" >&2; exit 1; }; \
    done

EXPOSE 8080

# Selkies 2.3.0 serves /api/health without requiring Basic auth.
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=3 \
  CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${SELKIES_PORT:-8080}/api/health >/dev/null || exit 1"]

ENTRYPOINT ["/usr/local/bin/selkies-qemu"]
