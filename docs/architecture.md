# QemuPlay Architecture

QemuPlay is an open-source Linux desktop Android gaming emulator built in Rust on top of QEMU/KVM, P2P D-Bus zero-copy DMABUF scanout, `virtio-multitouch-pci`, PipeWire audio, and GTK4/Wayland.

## 1. Design Goals

- **Gamer-first zero-debug UX**: Automatic GPU selection, first-run guest image provisioning with SHA-256 verification, friendly localized errors (`ru_ru` / `en_us`), and zero CLI/ADB jargon on primary screens.
- **Ultra-low latency**: Daemonless Unix P2P D-Bus (`-display dbus,p2p=yes`) with `NO_REPLY_EXPECTED` `MultiTouch.SendEvent` (~18 µs host send p50), dedicated lock-free input/keymapper thread (`crossbeam-channel`), and zero-copy `gdk4::DmabufTextureBuilder` display.
- **Maximum FPS**: `q35,accel=kvm,kernel-irqchip=on,vmport=off`, `memory-backend-memfd` shared guest RAM, `GRALLOC=minigbm_gbm_mesa`, unthrottled host presentation (`__GL_SYNC_TO_VBLANK=0`), and high-refresh virtual mode (`video=Virtual-1:WxHMR@HZ`, up to `240 Hz`).
- **Clean non-root guest**: Clean non-KernelSU AOSP GKI kernel (`CONFIG_KSU=n`), `virtio-sound-pci`, `virtio-rng-pci`, raw EROFS `system.efs` on `virtio-blk-pci`, and optional ADB isolation during gaming sessions.

## 2. Five-Crate Workspace

```text
Cargo.toml
assets/
  icons/*.svg            # Original single-stroke SVG icon set
  themes/dark.css        # Stepped dark luminance tokens
  themes/light.css       # Alternate light theme tokens
  profiles/*.json        # Ready-to-play default control schemes (HCR2, SO2, Subway Surfers, STK, default)
crates/
  qp-core/               # Paths, 3-tier settings/profiles/shortcuts, validation, shared models, 100% en_us/ru_ru i18n
  qp-qemu/               # DRM GPU selector + vendor env matcher, QMP SCM_RIGHTS client, QEMU argv builder,
                         #   P2P D-Bus Display1 DMABUF/MultiTouch/Keyboard/Clipboard client, auto-provisioner, lifecycle
  qp-input/              # Low-latency multi-touch slot pool, normalized->pixel mapper, all 15+ control primitives,
                         #   script interpreter, gilrs gamepad engine, macro recorder/player, sync mirroring, eco mode
  qp-guest/              # Port allocator, ADB wrapper + stealth game mode, APK/XAPK/APKM/APKS/OBB installer,
                         #   app enumerator + icon cache + .desktop shortcuts, media manager, clipboard/IME,
                         #   screenshot/ffmpeg recording, sensors/GPS/volume/memory-trim/diagnostics
  qp-ui/                 # Native GTK4 desktop binary `qemuplay` (player shell, DMABUF viewport, Cairo HUD overlay,
                         #   live controls editor, 9-tab settings, MIM, macro manager, sync, dialogs, setup wizard)
```

## 3. Threading Model

```text
[GTK4 Main Thread]
  - Renders window chrome, Home app grid, popovers, dialogs, Controls Editor, Cairo HUD overlay
  - Imports incoming DMABUF FDs zero-copy via gdk4::DmabufTextureBuilder
    (AB24->XB24 / AR24->XR24 rewrite, y0_top flip, ignore strides[0]==0)
  - Captures keyboard/pointer/relative-mouse/scroll/drag-drop events

[D-Bus Display Pump Thread (per running instance)]
  - Owns dedicated GLib MainContext + P2P Gio::DBusConnection to QEMU Console_0
  - Registers /org/qemu/Display1/Listener + Unix.ScanoutDMABUF2
  - Pushes sanitized DMABUF frames to GTK4 via glib::MainContext::invoke
  - Exposes ultra-fast MultiTouch/Keyboard NO_REPLY_EXPECTED sender handle

[Dedicated Input & Keymapper Thread (per running instance)]
  - Receives input events over lock-free crossbeam-channel (zero mutex on hot path)
  - Runs 16-slot pool (capped to QEMU MaxSlots=10), 4-state handling gate,
    all keymapper primitives, script runner, gilrs gamepad polling, macro playback,
    and leader->follower sync forwarding
  - Emits pixel-space MultiTouch.SendEvent / Keyboard.Press|Release directly to D-Bus sender

[Async I/O & Lifecycle Worker Pool]
  - Image downloading + SHA-256 verification + initrd repacking
  - QMP graceful shutdown / crash monitoring / boot milestone detection
  - Serialized APK/XAPK/OBB installation & app icon extraction
  - Media import/export, disk compaction, backup/restore, diagnostics export
```

## 4. QEMU 11.1.4 P2P D-Bus Display & Input Contract

1. QEMU launches with `-display dbus,p2p=yes,gl=on,rendernode=/dev/dri/renderD<N>` and `-qmp unix:<qmp.sock>,server=on,wait=off`.
2. Host opens `UnixStream::pair()` and sends one fd to QEMU over QMP `getfd` (`SCM_RIGHTS`) followed by `add_client` with `protocol: "@dbus-display"`.
3. Host creates `Gio::DBusConnection` with `AUTHENTICATION_CLIENT` on its socket end.
4. Host opens a second `UnixStream::pair()`, registers `/org/qemu/Display1/Listener` on a `Gio::DBusConnection` with `AUTHENTICATION_CLIENT | DELAY_MESSAGE_PROCESSING`, calls `start_message_processing()`, and invokes `Console_0.RegisterListener(fd)` from a worker thread while the listener `MainContext` pumps (prevents deadlock on QEMU's synchronous `Listener.Interfaces` query).
5. **Input correctness invariants**:
   - Never attach `-device virtio-tablet-pci` alongside `-device virtio-multitouch-pci`.
   - Always pass `vmport=off` on `-machine q35`.
   - Send **pixel coordinates** (`0..width`, `0..height`) to `org.qemu.Display1.MultiTouch.SendEvent(u kind, t slot, d x, d y)` with `NO_REPLY_EXPECTED`.
   - Pass `max_hostmem=2G` explicitly whenever `hostmem=2G` is configured.
6. **DMABUF rendering invariants**:
   - Match EGL/Vulkan ICD env vars strictly to the selected DRM render node vendor (`0x10de` NVIDIA vs `0x1002` AMD vs `0x8086` Intel).
   - Rewrite `AB24` -> `XB24` and `AR24` -> `XR24` so opaque frames with `alpha=0` render properly.
   - Ignore transient `ScanoutDMABUF2` calls with `stride[0] == 0` and keep the previous valid texture.
   - Apply vertical flip when `y0_top == true`.

## 5. XDG Filesystem Layout

- **Config** (`~/.config/qemuplay/`):
  - `settings.toml` (global settings + manager preferences + eco mode)
  - `shortcuts.json` (all 25 bindable actions)
  - `instances/<id>/instance.toml` (per-instance VM, display, graphics, device profile)
  - `apps/<package>.toml` (per-app overrides & active scheme)
  - `keymaps/<package>/*.json` (user control schemes)
  - `macros/*.json` (recorded & merged macros)
  - `locations.json` (saved virtual GPS presets)
- **Data** (`~/.local/share/qemuplay/`):
  - `instances/<id>/userdata.ext4`
  - `instances/<id>/shared/` (default host<->guest transfer dir)
  - `media/` (default screenshots & recordings dir)
  - `icons/<package>.png` (cached app icons for Home grid)
  - `logs/` (rotated diagnostic logs)
  - `backups/` (user-data backups)
- **Cache** (`~/.cache/qemuplay/`):
  - `images/` (downloaded upstream ISOs/images, SHA-256 verified)
  - `kernels/` (clean non-KSU AOSP GKI kernels & module initramfs)
  - `runtime/` (extracted `system.efs`, repacked `initrd-gki61.img`, etc.)
- **Runtime** (`$XDG_RUNTIME_DIR/qemuplay/<id>/` or `~/.cache/qemuplay/run/<id>/`):
  - `qmp.sock`, `serial.log`, `qemu.stderr.log`, `instance.lock`
