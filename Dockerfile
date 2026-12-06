# syntax=docker/dockerfile:1.7

# selkies-qemu — Standalone zero-CGO Go sidecar bridging QEMU (-display dbus + QMP)
# and FreeRDP 3.x into Selkies 2.0.
#
# License hygiene:
#   - selkies-qemu Go binary: Apache-2.0
#   - Selkies 2.0 / pixelflux / pcmflux: MPL-2.0
#   - FreeRDP 3.x: Apache-2.0
#   - Base images: official public Docker Hub Debian / Go / Python images only.
#
# Platform note: the sha256-pinned pixelflux/pcmflux wheels and
# scripts/selkies-requirements.txt target linux/amd64 (cp312 manylinux x86_64).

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

# ---- Stage 2: hash-locked Python runtime (pixelflux, pcmflux, selkies 2.0) ---
# Install the sha256-pinned pixelflux and pcmflux wheels FIRST so selkies 2.0.0's
# pixelflux~=2.1.0 and pcmflux~=2.1.0 constraints resolve to them; those wheels
# are omitted from scripts/selkies-requirements.txt so pip never replaces them.
FROM python:3.12-slim-bookworm AS pydeps
RUN apt-get update \
 && apt-get install -y --no-install-recommends curl ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && curl -sSfL -o /tmp/pixelflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
      https://github.com/selkies-project/pixelflux/releases/download/d558bc9/pixelflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
 && echo "527703ba5c8b32ba6e15f2c3e170aa9c416879c71b2c782477f24c04ad022af4  /tmp/pixelflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl" | sha256sum -c - \
 && curl -sSfL -o /tmp/pcmflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
      https://github.com/selkies-project/pcmflux/releases/download/1985efa/pcmflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
 && echo "057a913d536b4992f9a7f2852f37614277879cbdaa8603b5ecc8606e9f78eaec  /tmp/pcmflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl" | sha256sum -c - \
 && pip install --no-cache-dir \
      /tmp/pixelflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
      /tmp/pcmflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
      python-xlib==0.33 \
 && rm -f /tmp/pixelflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl \
          /tmp/pcmflux-2.1.0-cp312-cp312-manylinux_2_28_x86_64.whl

COPY scripts/selkies-requirements.txt /tmp/selkies-requirements.txt
RUN pip install --no-cache-dir --require-hashes -r /tmp/selkies-requirements.txt \
 && rm -f /tmp/selkies-requirements.txt

# ---- Stage 3: runtime --------------------------------------------------------
# Debian trixie provides FreeRDP 3.x (freerdp3-x11) alongside Xvfb and
# PulseAudio; pixelflux/pcmflux wheels bundle x264/x265/SVT-AV1/libvpx/libpulse/
# libopus via auditwheel and only require standard X11/GBM/pixman/xkbcommon libs.
FROM debian:trixie-slim

LABEL org.opencontainers.image.title="selkies-qemu" \
      org.opencontainers.image.description="Headless QEMU D-Bus/QMP and FreeRDP 3.x sidecar for Selkies 2.0" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/selkies-qemu/selkies-qemu"

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      xvfb \
      freerdp3-x11 \
      pulseaudio \
      pulseaudio-utils \
      x11-xserver-utils \
      xclip \
      libgbm1 \
      libpixman-1-0 \
      libxkbcommon0 \
      libx11-6 \
      libxext6 \
      libice6 \
      libsm6 \
      libxfixes3 \
      libxtst6 \
      ca-certificates \
      curl \
      procps \
 && rm -rf /var/lib/apt/lists/*

# Copy Python 3.12 + Selkies 2.0.0 + pixelflux + pcmflux from pydeps stage.
COPY --from=pydeps /usr/local /usr/local

# Install the selkies-qemu Go binary and symlink xfreerdp -> xfreerdp3.
COPY --from=go-builder /out/selkies-qemu /usr/local/bin/selkies-qemu
RUN ln -sf /usr/bin/xfreerdp3 /usr/local/bin/xfreerdp \
 && mkdir -p /var/run/pulse /run/qemu \
 && chmod 0755 /usr/local/bin/selkies-qemu /var/run/pulse /run/qemu

# Optional Selkies 2.0 web-client clipboard reliability patch (set
# --build-arg APPLY_CLIPBOARD_PATCH=0 to keep the upstream bundle untouched).
ARG APPLY_CLIPBOARD_PATCH=1
COPY scripts/patch_selkies_clipboard.py /tmp/patch_selkies_clipboard.py
RUN if [ "$APPLY_CLIPBOARD_PATCH" = "1" ]; then \
      python3 /tmp/patch_selkies_clipboard.py /usr/local/lib/python3.12/site-packages/selkies/selkies_web; \
    fi \
 && rm -f /tmp/patch_selkies_clipboard.py

# Build-time runtime verification: confirm shared libraries, Python modules,
# and all supervised runtime binaries resolve cleanly.
RUN ldconfig \
 && python3 -c "import pixelflux, pcmflux, selkies; print('selkies-qemu runtime deps OK')" \
 && for b in Xvfb xfreerdp3 xfreerdp pulseaudio pactl pacat xsetroot xclip selkies selkies-qemu; do \
      command -v "$b" >/dev/null || { echo "missing binary: $b" >&2; exit 1; }; \
    done

ENV BACKEND=dbus \
    DISPLAY_NUM=:99 \
    DISPLAY_WIDTH=1920 \
    DISPLAY_HEIGHT=1080 \
    FPS=60 \
    SELKIES_PORT=8080 \
    SELKIES_BIND_HOST=0.0.0.0 \
    SELKIES_ENCODER=x264enc \
    LOG_LEVEL=info

EXPOSE 8080

# Selkies 2.0 serves /api/health without requiring Basic auth.
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=3 \
  CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${SELKIES_PORT:-8080}/api/health >/dev/null || exit 1"]

ENTRYPOINT ["/usr/local/bin/selkies-qemu"]
