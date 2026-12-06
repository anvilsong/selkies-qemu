#!/usr/bin/env bash
# Example QEMU invocation configured for selkies-qemu (BACKEND=dbus).
#
# Required QEMU flags for selkies-qemu:
#   -display dbus,p2p=yes
#       Exposes QEMU's org.qemu.Display1 peer-to-peer D-Bus display interface.
#       selkies-qemu attaches via QMP `getfd` + `add_client("@dbus-display")`
#       without needing a D-Bus session daemon.
#
#   -qmp unix:/run/qemu/qmp.sock,server=on,wait=off
#       Control socket used for `add_client`, the 60 Hz viewer-gated
#       `screendump /dev/null` refresh pump, and optional USB tablet healing.
#
#   -device qemu-xhci,id=xhci.0 -device usb-tablet,bus=xhci.0
#       Absolute USB pointer so browser mouse coordinates map 1:1 to guest
#       pixels without PS/2 pointer drift. (Set QEMU_HEAL_XHCI_TABLET=1 if
#       your guest or launch wrapper omits usb-tablet and needs hotplug.)
#
# Usage:
#   DISK_IMAGE=/path/to/vm.qcow2 ./examples/qemu-launch.sh
#   DISK_IMAGE=/path/to/vm.qcow2 RAM=8G CPUS=4 QMP_DIR=/run/qemu ./examples/qemu-launch.sh

set -euo pipefail

DISK_IMAGE="${DISK_IMAGE:-./disk.qcow2}"
QMP_DIR="${QMP_DIR:-/run/qemu}"
QMP_SOCKET="${QMP_DIR}/qmp.sock"
RAM="${RAM:-4G}"
CPUS="${CPUS:-4}"
QEMU_BIN="${QEMU_BIN:-qemu-system-x86_64}"

if [[ ! -f "${DISK_IMAGE}" ]]; then
  echo "error: DISK_IMAGE not found: ${DISK_IMAGE}" >&2
  echo "Set DISK_IMAGE=/path/to/guest.qcow2 before running." >&2
  exit 1
fi

mkdir -p "${QMP_DIR}"
rm -f "${QMP_SOCKET}"

# Enable KVM when available on the host.
ACCEL_ARGS=(-accel tcg)
if [[ -r /dev/kvm && -w /dev/kvm ]]; then
  ACCEL_ARGS=(-enable-kvm -cpu host)
fi

exec "${QEMU_BIN}" \
  -name "selkies-qemu-guest" \
  -machine q35 \
  "${ACCEL_ARGS[@]}" \
  -smp "${CPUS}" \
  -m "${RAM}" \
  -drive "file=${DISK_IMAGE},if=virtio,cache=writeback" \
  -device virtio-vga,xres=1920,yres=1080 \
  -display dbus,p2p=yes \
  -qmp "unix:${QMP_SOCKET},server=on,wait=off" \
  -device qemu-xhci,id=xhci.0 \
  -device usb-tablet,bus=xhci.0 \
  -device usb-kbd,bus=xhci.0 \
  -nic user,model=virtio-net-pci \
  "$@"
