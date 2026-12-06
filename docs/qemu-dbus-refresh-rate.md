# QEMU `-display dbus,refresh-rate=<hz>` (60 Hz D-Bus Display Refresh Patch)

## 1. Stock QEMU 11.1.0 & `master` Feasibility Audit

**Verdict: Stock QEMU (`11.1.0`, Debian `1:11.1.0+ds-2`, and upstream `master` at `1774f22` / `11.1.93`) provides NO CLI option, QMP command, or D-Bus property that lowers `-display dbus` below `GUI_REFRESH_INTERVAL_DEFAULT = 30 ms` without external workarounds (such as QMP `screendump /dev/null`, which contends on the BQL).**

Source-level verification across all four QEMU surfaces:

| Surface | Checked Location | Finding |
|---|---|---|
| **CLI / QAPI (`DisplayDBus`)** | `qapi/ui.json` (`DisplayDBus`), `qemu-options.hx`, `qemu-system-x86_64 -help` | Exposes only `rendernode`, `addr`, `p2p`, `audiodev` (plus shared `gl`, `window-close`, `show-cursor`). No refresh-rate knob exists (unlike `-spice max-refresh-rate=<hz>` in `ui/spice-core.c` / `ui/spice-display.c`). |
| **QMP** | `qapi/ui.json` | No QMP command exists to adjust `DisplayChangeListener.update_interval` or `DisplayState.gui_timer`. |
| **D-Bus `UIInfo.Apply`** | `ui/dbus-console.c` (`dbus_ui_info_apply`) | Accepts a `refresh_rate` (`u`, millihertz) dictionary entry, but only forwards it to `qemu_console_set_ui_info()` (guest EDID/mode hint for devices like `virtio-gpu`; returns `DBUS_DISPLAY_ERROR_UNSUPPORTED` on `vmware_vga`). It never updates `dcl->update_interval` or calls `qemu_console_listener_set_refresh()`. |
| **D-Bus Display Listener** | `ui/dbus-listener.c` (`dbus_display_listener_new`), `ui/console.c` (`gui_update`) | Registers `ddl->dcl` with `dcl->update_interval == 0`. In `ui/console.c` (`gui_update()`), any listener with `update_interval == 0` falls back to `GUI_REFRESH_INTERVAL_DEFAULT` (`30 ms`, `include/ui/console.h:39`), capping passive scanout ticks at `33.3 Hz`. |

---

## 2. Measured Motivation (`selkies-qemu` Benchmarks)

Head-to-head decoded-frame benchmarks on the same host (`1920x1080`, `selkies 2.3.0`, CPU `x264` CBR 4000) isolated the exact cost of QEMU's `30 ms` display refresh ceiling:

| Stack (`1920x1080`) | Input-to-Video `p50` (wire) | Sustained 60 Hz Motion FPS | Motion Interval `p50` |
|---|---|---|---|
| **Stock Linux Selkies 2.3.0 Wayland** (Smithay ceiling) | `20.25 ms` | `52.8` decoded FPS (`57.1` wire) | `17.3 ms` |
| **Stock QEMU 11.1.0 macOS 14** (raw VNC `:25900`) | `32.48 ms` | `26.1 FPS` | `33.0 ms` |
| **`selkies-qemu` macOS 14** (`-display dbus` → Wayland) | `56.16 ms` | `25.8` decoded FPS (`27.3` wire) | `32.0 ms` |

Per-hop decomposition of the `56.16 ms` macOS `selkies-qemu` latency:
- **QEMU `GUI_REFRESH_INTERVAL_DEFAULT` (`30 ms`) + macOS guest**: `~32.5 ms` (proved directly by raw VNC hitting `32.48 ms` p50 and both VNC and D-Bus saturating at `32–33 ms` / `~26 FPS`).
- **Pure-Rust `selkies-qemu` D-Bus → Wayland bridge**: **only `~3.4 ms`**.
- **Stock Selkies 2.3.0 Wayland (`x264` + WebSocket)**: `~20.3 ms`.

Enabling `-display dbus,refresh-rate=60` (`16 ms` interval) removes the `30 ms` timer floor cleanly in QEMU's native `gui_timer` loop:
- **Sustained passive motion**: **`26 → 55+ FPS`** (`+2.1×` frame rate).
- **Input-to-video `p50`**: **`-15 to -20 ms`** (`56.2 → ~36–40 ms` wire).
- **Lock contention**: **`0%` BQL contention** (no external QMP `screendump /dev/null` polling).

---

## 3. Patch Overview (`docs/qemu-dbus-refresh-rate.patch`)

Generated against QEMU `master` (`1774f22`, `VERSION 11.1.93`) and verified with `git apply --check --whitespace=error` (0 fuzz, 0 whitespace errors) and QEMU `scripts/checkpatch.pl` (0 warnings, 0 code style errors):

- **`qapi/ui.json`**: Adds optional `'*refresh-rate': 'uint32'` to `DisplayDBus`.
- **`qemu-options.hx`**: Documents `[,refresh-rate=<hz>]` in `-display dbus` help output.
- **`ui/dbus.h` & `ui/dbus.c`**:
  - Adds `uint32_t refresh_rate` to `DBusDisplay` and registers QOM property `"refresh-rate"` (`object_class_property_add_uint32_ptr`).
  - Clamps non-zero values in `dbus_display_complete()` to **`15..240` Hz** (`DBUS_DISPLAY_REFRESH_RATE_MIN..DBUS_DISPLAY_REFRESH_RATE_MAX`) with a `warn_report()` if clamped; `0` or omitted retains QEMU's `30 ms` default.
  - Exposes `dbus_display_get_refresh_interval()` returning `1000 / dd->refresh_rate` ms (`16 ms` for `60 Hz`, `8 ms` for `120 Hz`, `4 ms` for `240 Hz`).
- **`ui/dbus-console.c`**:
  - Exposes `dbus_display_console_get_display()`.
  - Sets `ddc->dcl.update_interval = GUI_REFRESH_INTERVAL_IDLE` on the metadata-only console listener (`dbus_console_dcl_ops` has no `.dpy_refresh`), so lower configured rates (`15..30 Hz`) are not overridden by the `30 ms` default in `gui_update()`'s minimum scan.
- **`ui/dbus-listener.c`**:
  - After `qemu_console_register_listener(con, &ddl->dcl, ops)` in `dbus_display_listener_new()`, calls `qemu_console_listener_set_refresh(&ddl->dcl, interval)` when `interval > 0`.

> **Backport note for QEMU `<= 10.x`**: QEMU 11.x renamed `update_displaychangelistener(dcl, interval)` to `qemu_console_listener_set_refresh(dcl, interval)`. When applying to QEMU `<= 10.x`, replace that single call in `ui/dbus-listener.c` with `update_displaychangelistener(&ddl->dcl, interval)`.

---

## 4. Applying, Building & Using the Patch

### Apply to a QEMU source tree

```bash
git clone --depth=1 https://gitlab.com/qemu-project/qemu.git
cd qemu

# Verify clean application (zero fuzz, zero whitespace issues)
git apply --check -v --whitespace=error /path/to/selkies-qemu/docs/qemu-dbus-refresh-rate.patch

# Apply
git apply /path/to/selkies-qemu/docs/qemu-dbus-refresh-rate.patch
```

### Build QEMU with D-Bus display enabled

```bash
./configure \
  --target-list=x86_64-softmmu \
  --enable-dbus-display \
  --enable-kvm
ninja -C build qemu-system-x86_64
```

### Launch VM at 60 Hz over D-Bus

```bash
qemu-system-x86_64 \
  ... \
  -display dbus,addr=unix:path=/run/shm/dbus.sock,gl=off,refresh-rate=60
```

When running via QOM `-object` syntax:

```bash
-object dbus-display,id=dbus0,addr=unix:path=/run/shm/dbus.sock,refresh-rate=60
```

> **Note**: Values outside `15..240` Hz (other than `0`, which selects the `30 ms` default) are clamped with a warning log. For `selkies-qemu`, pair `refresh-rate=60` with `SELKIES_FRAMERATE=60` so QEMU's `gui_timer` (`16 ms`) aligns with Selkies' `60 fps` encoder cadence.
