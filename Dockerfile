# syntax=docker/dockerfile:1.7

# selkies-qemu — Standalone zero-CGO Go sidecar bridging QEMU (-display dbus + QMP)
# and FreeRDP 3.x into Selkies 2.3.0 (pure-Rust server + XLibre Xvfb).
#
# License hygiene:
#   - selkies-qemu Go binary: Apache-2.0
#   - Selkies 2.3.0 / pixelflux / pcmflux: MPL-2.0
#   - FreeRDP 3.x: Apache-2.0
#   - Base images: official public Docker Hub Go & Debian images only (zero Python runtime).
#
# Platform note: the sha256-pinned Selkies 2.3.0 glibc bundle targets linux/amd64 (x86_64).

# ---- Stage 1: build the zero-dependency Go binary ----------------------------
FROM golang:1.26-bookworm AS go-builder
WORKDIR /src

COPY go.mod ./
COPY cmd ./cmd
COPY internal ./internal

ENV CGO_ENABLED=0
RUN go vet ./... \
 && go test -count=1 ./... \
 && GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/selkies-qemu ./cmd/selkies-qemu

# ---- Stage 2: runtime (Debian trixie + Selkies 2.3.0 Rust bundle + XLibre Xvfb)
# Selkies 2.3.0 ships a self-contained glibc (>=2.17) bundle containing the pure-Rust
# `selkies` server (with linked pixelflux 2.3.0, pcmflux 2.3.0, and embedded web UI)
# plus the patched XLibre Xvfb exposing the `SELKIES-FRAMEBUFFER` zero-copy memfd
# extension (with relative xkbcomp + xkeyboard-config 2.44 via /proc/self/exe).
FROM debian:trixie-slim

ARG SELKIES_VERSION=2.3.0
ARG SELKIES_BUNDLE_SHA256=ff9a276e0396d4630eb2d54311bfda35bba62ca0bdb717cba520e755d1a42530

LABEL org.opencontainers.image.title="selkies-qemu" \
      org.opencontainers.image.description="Headless QEMU D-Bus/QMP and FreeRDP 3.x sidecar for Selkies 2.3.0" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/selkies-qemu/selkies-qemu"

# Debian trixie provides FreeRDP 3.x (freerdp3-x11), PulseAudio 17.0 (daemon +
# pactl/pacat for the container-local null-sink relay), xsetroot, and xclip.
# Debian's stock `xvfb` package is intentionally omitted so `/usr/local/bin/Xvfb`
# resolves unambiguously to the bundled patched XLibre Xvfb.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      freerdp3-x11 \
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
RUN curl -fsSL -o /tmp/selkies.tar.gz \
      "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/selkies-${SELKIES_VERSION}-x86_64-linux-gnu.tar.gz" \
 && echo "${SELKIES_BUNDLE_SHA256}  /tmp/selkies.tar.gz" | sha256sum -c - \
 && mkdir -p /opt \
 && tar -xzf /tmp/selkies.tar.gz -C /opt \
 && mv "/opt/selkies-${SELKIES_VERSION}-x86_64-linux-gnu" /opt/selkies \
 && rm -f /tmp/selkies.tar.gz \
 && ln -sf /opt/selkies/bin/selkies /usr/local/bin/selkies \
 && ln -sf /opt/selkies/libexec/selkies/Xvfb /usr/local/bin/Xvfb

# Install the selkies-qemu Go binary, symlink xfreerdp -> xfreerdp3, and create
# runtime directories (/var/lib/xkb is XLibre Xvfb's compiled-keymap output dir).
COPY --from=go-builder /out/selkies-qemu /usr/local/bin/selkies-qemu
RUN ln -sf /usr/bin/xfreerdp3 /usr/local/bin/xfreerdp \
 && mkdir -p /var/run/pulse /run/qemu /var/lib/xkb \
 && chmod 0755 /usr/local/bin/selkies-qemu /var/run/pulse /run/qemu \
 && chmod 1777 /var/lib/xkb

ENV BACKEND=dbus \
    DISPLAY_NUM=:99 \
    DISPLAY_WIDTH=1920 \
    DISPLAY_HEIGHT=1080 \
    FPS=60 \
    SELKIES_PORT=8080 \
    SELKIES_BIND_HOST=0.0.0.0 \
    SELKIES_ENCODER=h264enc \
    XKB_CONFIG_ROOT=/opt/selkies/share/selkies/xkb \
    LOG_LEVEL=info

# Build-time runtime verification: confirm Selkies 2.3.0 runs, Xvfb is the
# bundled XLibre build (with -glamor / SELKIES-FRAMEBUFFER), bundled XKB data
# is intact, and all supervised runtime binaries resolve cleanly on PATH.
RUN ldconfig \
 && selkies --version \
 && test "$(command -v Xvfb)" = "/usr/local/bin/Xvfb" \
 && (Xvfb -help 2>&1 || true) | grep -q -- '-glamor' \
 && test -x /opt/selkies/libexec/selkies/xkbcomp \
 && test -f /opt/selkies/share/selkies/xkb/rules/evdev \
 && for b in Xvfb xfreerdp3 xfreerdp pulseaudio pactl pacat xsetroot xclip selkies selkies-qemu; do \
      command -v "$b" >/dev/null || { echo "missing binary: $b" >&2; exit 1; }; \
    done

EXPOSE 8080

# Selkies 2.3.0 serves /api/health without requiring Basic auth.
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=3 \
  CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${SELKIES_PORT:-8080}/api/health >/dev/null || exit 1"]

ENTRYPOINT ["/usr/local/bin/selkies-qemu"]
