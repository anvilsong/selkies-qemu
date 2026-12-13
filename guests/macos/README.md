<!-- SPDX-License-Identifier: Apache-2.0 -->
# Selkies macOS guest components

This directory contains the Apache-2.0 user-space macOS guest agent and
CoreAudio HAL plug-in. Both are built from scratch against Apple/public system
APIs, with no third-party audio driver code. macOS 13.0 or newer is required.

- `selkies-mac-agent/`: universal SQFF video, audio, clipboard, display, and
  sidecar client.
- `selkies-mac-audio-hal/`: universal `SelkiesAudio.driver` virtual stereo
  speaker and microphone, using loopback TCP only.

## Install

Run from the logged-in macOS desktop user. The script uses `sudo` for system
files, builds and verifies both universal binaries, installs the HAL as
`root:wheel`, restarts `coreaudiod`, installs `/usr/local/bin/selkies-mac-agent`,
and bootstraps the user's LaunchAgent:

```sh
./install.sh --host sidecar.example --port 47100
```

Audio-only installation (no Screen Recording permission request or capture):

```sh
./install.sh --host sidecar.example --port 47100 --no-video
```

`--port` defaults to 47100. `--prebuilt` skips rebuilding and instead verifies
existing `build/` artifacts. Use `./install.sh --help` for the complete command
syntax. Installation is idempotent: an existing LaunchAgent is unloaded before
the new plist is bootstrapped.

The installer finishes with `selkies-mac-agent --check`, including macOS and SIP
versions, HAL bundle presence, Screen Recording status (unless `--no-video`),
runtime display/capture API probes, and confirmation that no active audio stream
was contacted. For video, enable **System Settings → Privacy & Security →
Screen Recording** for `selkies-mac-agent`, then restart the agent. Without
`--strict-video`, a missing permission automatically selects `--no-video` (audio + bidirectional clipboard, no Screen Recording TCC required).

The LaunchAgent uses TCP audio ports 47101 (speaker) and 47102 (microphone).
Application diagnostics rotate at 5 MiB with one backup in
`~/Library/Logs/selkies-mac-agent.log{,.1}`; early launchd output goes to
`/tmp/selkies-mac-agent.launchd.log`.

Remove the LaunchAgent, agent binary, and HAL, then restart `coreaudiod`:

```sh
./uninstall.sh
```

User log files are retained. The component Makefiles also provide
`install`/`uninstall` targets; the agent Makefile installs only its binary,
while the top-level scripts perform the full LaunchAgent setup.

## Build and verify

Apple Clang and the macOS SDK are required. On Apple Silicon, install Rosetta
to run the x86_64 test pass.

```sh
make -C selkies-mac-audio-hal clean all test
make -C selkies-mac-agent clean all test
codesign --verify --strict \
  selkies-mac-audio-hal/build/SelkiesAudio.driver \
  selkies-mac-agent/build/selkies-mac-agent
bash -n install.sh uninstall.sh
shellcheck install.sh uninstall.sh  # when installed
```

Compilation uses `-Wall -Wextra -Werror -mmacosx-version-min=13.0`; warnings are
errors. Each product contains `x86_64` and `arm64` slices and is ad-hoc signed
and verified on disk. Tests run natively and, on Apple Silicon, through
`arch -x86_64`.

## Protocol limits

- Video: at most 8192 pixels per dimension and 64 MiB payload per frame.
- Clipboard: at most 16 MiB for UTF-8 text or PNG data.
- Audio: at most 1 MiB per SQFF audio payload; the HAL speaker bridge emits
  exact 960-byte (5 ms, 48 kHz stereo s16le) chunks.

Oversized outbound frames and clipboard objects are rejected before sending.
Non-audio writes have a shared 2-second header-plus-payload deadline. Audio has
a 200 ms deadline; pre-header backpressure drops one chunk without resetting
video or the sidecar connection.

See the component READMEs for all flags, environment variables, wire formats,
and test coverage.
