#!/bin/bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

LABEL="com.selkies.mac-agent"
if [[ $(id -u) -eq 0 && -n ${SUDO_USER:-} ]]; then
    TARGET_USER=$SUDO_USER
elif [[ $(id -u) -eq 0 ]]; then
    TARGET_USER=$(/usr/bin/stat -f '%Su' /dev/console)
else
    TARGET_USER=$(id -un)
fi
TARGET_UID=$(id -u "$TARGET_USER")
if [[ $TARGET_UID -eq 0 ]]; then
    echo "uninstall.sh: run from the logged-in desktop user, not a root-only session" >&2
    exit 1
fi
TARGET_HOME=$(/usr/bin/dscl . -read "/Users/$TARGET_USER" NFSHomeDirectory | /usr/bin/awk '{print $2}')
PLIST="$TARGET_HOME/Library/LaunchAgents/$LABEL.plist"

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

run_as_user launchctl bootout "gui/$TARGET_UID/$LABEL" >/dev/null 2>&1 || true
run_as_user rm -f "$PLIST"
run_root rm -f /usr/local/bin/selkies-mac-agent
run_root rm -rf /Library/Audio/Plug-Ins/HAL/SelkiesAudio.driver
run_root killall coreaudiod >/dev/null 2>&1 || true
echo "Removed $LABEL, selkies-mac-agent, and SelkiesAudio.driver for $TARGET_USER."
