#!/bin/bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
AGENT_DIR="$SCRIPT_DIR/selkies-mac-agent"
HAL_DIR="$SCRIPT_DIR/selkies-mac-audio-hal"
LABEL="com.selkies.mac-agent"
HOST=""
PORT="47100"
NO_VIDEO=0
PREBUILT=0

usage() {
    echo "Usage: $0 --host <sidecar-host> [--port <n>] [--no-video] [--prebuilt]"
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --host)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            HOST=$2
            shift 2
            ;;
        --port)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            PORT=$2
            shift 2
            ;;
        --no-video)
            NO_VIDEO=1
            shift
            ;;
        --prebuilt)
            PREBUILT=1
            shift
            ;;
        --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
done

if [[ -z "$HOST" || "$HOST" == *[!A-Za-z0-9._:-]* ]]; then
    echo "install.sh: --host must be a DNS name or IP literal without XML/shell metacharacters" >&2
    exit 2
fi
if [[ ! "$PORT" =~ ^[0-9]+$ ]] || ((10#$PORT < 1 || 10#$PORT > 65535)); then
    echo "install.sh: --port must be in 1..65535" >&2
    exit 2
fi

if [[ $(id -u) -eq 0 && -n ${SUDO_USER:-} ]]; then
    TARGET_USER=$SUDO_USER
elif [[ $(id -u) -eq 0 ]]; then
    TARGET_USER=$(/usr/bin/stat -f '%Su' /dev/console)
else
    TARGET_USER=$(id -un)
fi
TARGET_UID=$(id -u "$TARGET_USER")
if [[ $TARGET_UID -eq 0 ]]; then
    echo "install.sh: run from the logged-in desktop user, not a root-only session" >&2
    exit 1
fi
TARGET_HOME=$(/usr/bin/dscl . -read "/Users/$TARGET_USER" NFSHomeDirectory | /usr/bin/awk '{print $2}')
if [[ -z "$TARGET_HOME" || ! -d "$TARGET_HOME" ]]; then
    echo "install.sh: cannot determine home directory for $TARGET_USER" >&2
    exit 1
fi

run_root() {
    if [[ $(id -u) -eq 0 ]]; then
        "$@"
    else
        sudo "$@"
    fi
}

run_as_user() {
    if [[ $(id -u) -eq $TARGET_UID ]]; then
        "$@"
    else
        sudo -u "$TARGET_USER" "$@"
    fi
}

if [[ $PREBUILT -eq 0 ]]; then
    make -C "$HAL_DIR" clean all
    make -C "$AGENT_DIR" clean all
fi
AGENT_BIN="$AGENT_DIR/build/selkies-mac-agent"
HAL_BUNDLE="$HAL_DIR/build/SelkiesAudio.driver"
HAL_BIN="$HAL_BUNDLE/Contents/MacOS/SelkiesAudio"
[[ -x "$AGENT_BIN" && -x "$HAL_BIN" ]] || { echo "install.sh: universal build artifacts are missing" >&2; exit 1; }
verify_universal() {
    local path=$1
    if /usr/bin/xcode-select -p >/dev/null 2>&1 && command -v lipo >/dev/null 2>&1; then
        lipo "$path" -verify_arch x86_64 arm64
        return
    fi
    local info
    info=$(/usr/bin/file -b "$path")
    if [[ "$info" != *"Mach-O universal binary"* || "$info" != *"x86_64"* || "$info" != *"arm64"* ]]; then
        echo "install.sh: $path is not a universal x86_64 + arm64 Mach-O binary" >&2
        return 1
    fi
}

verify_universal "$AGENT_BIN"
verify_universal "$HAL_BIN"
codesign --verify --strict "$AGENT_BIN" "$HAL_BUNDLE"

HAL_DEST="/Library/Audio/Plug-Ins/HAL/SelkiesAudio.driver"
HAL_STAGE="/Library/Audio/Plug-Ins/HAL/.SelkiesAudio.driver.new"
run_root rm -rf "$HAL_STAGE"
run_root /usr/bin/ditto "$HAL_BUNDLE" "$HAL_STAGE"
run_root chown -R root:wheel "$HAL_STAGE"
run_root find "$HAL_STAGE" -type d -exec chmod 0755 {} +
run_root find "$HAL_STAGE" -type f -exec chmod 0644 {} +
run_root chmod 0755 "$HAL_STAGE/Contents/MacOS/SelkiesAudio"
run_root rm -rf "$HAL_DEST"
run_root mv "$HAL_STAGE" "$HAL_DEST"
run_root install -d -m 0755 /usr/local/bin
run_root install -o root -g wheel -m 0755 "$AGENT_BIN" /usr/local/bin/selkies-mac-agent
run_root codesign --verify --strict "$HAL_DEST" /usr/local/bin/selkies-mac-agent
run_root killall coreaudiod >/dev/null 2>&1 || true

LAUNCH_DIR="$TARGET_HOME/Library/LaunchAgents"
LOG_DIR="$TARGET_HOME/Library/Logs"
LOG_FILE="$LOG_DIR/selkies-mac-agent.log"
PLIST="$LAUNCH_DIR/$LABEL.plist"
run_as_user mkdir -p "$LAUNCH_DIR" "$LOG_DIR"
NO_VIDEO_XML=""
if [[ $NO_VIDEO -eq 1 ]]; then
    NO_VIDEO_XML='<string>--no-video</string>'
fi
LOG_ESCAPED=${LOG_FILE//\\/\\\\}
LOG_ESCAPED=${LOG_ESCAPED//&/\\&}
LOG_ESCAPED=${LOG_ESCAPED//|/\\|}
TMP_PLIST=$(mktemp "${TMPDIR:-/tmp}/selkies-mac-agent.XXXXXX")
trap 'rm -f "$TMP_PLIST"' EXIT
sed -e "s|__SIDECAR_HOST__|$HOST|g" \
    -e "s|__SIDECAR_PORT__|$PORT|g" \
    -e "s|__LOG_FILE__|$LOG_ESCAPED|g" \
    -e "s|<!-- __NO_VIDEO_OPTION__ -->|$NO_VIDEO_XML|g" \
    "$AGENT_DIR/$LABEL.plist" >"$TMP_PLIST"
plutil -lint "$TMP_PLIST"
run_as_user tee "$PLIST" <"$TMP_PLIST" >/dev/null
run_as_user chmod 0644 "$PLIST"
run_as_user launchctl bootout "gui/$TARGET_UID/$LABEL" >/dev/null 2>&1 || true
run_as_user launchctl bootstrap "gui/$TARGET_UID" "$PLIST"
run_as_user launchctl enable "gui/$TARGET_UID/$LABEL"
run_as_user launchctl kickstart -k "gui/$TARGET_UID/$LABEL"

if [[ $NO_VIDEO -eq 1 ]]; then
    run_as_user /usr/bin/env -i "HOME=$TARGET_HOME" PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/selkies-mac-agent --check --no-video
else
    run_as_user /usr/bin/env -i "HOME=$TARGET_HOME" PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/selkies-mac-agent --check
fi
echo "Installed $LABEL for $TARGET_USER (sidecar $HOST:$PORT)."
if [[ $NO_VIDEO -eq 0 ]]; then
    echo "Grant Screen Recording in System Settings -> Privacy & Security, then restart the agent for video."
fi
