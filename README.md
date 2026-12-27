# QemuPlay

Android emulator for Linux built in Rust on top of QEMU/KVM, GTK4/Wayland, and virtio-gpu.

Website: https://kanoyo-git.github.io/qemu-play/

## What it does

- Runs Android 13 (BlissOS 16.9.7, GKI 6.1, VirGL) and Android 17 (BlissOS 20.2, GKI 6.12, Mesa Venus) without root on the host.
- Presents frames directly into GTK4 via DMABUF (`dbus` display, PipeWire audio, `virtio-multitouch-pci`, Wayland relative pointer lock).
- Includes an on-screen controls editor, macros, gamepad support, multi-instance management, action sync, and host-layout text input without the soft-IME bar.
- Installs `.apk`, `.xapk`, `.apkm`, `.apks`, and `.obb` packages directly by dropping them into the window, even with ADB disabled.
- Ships as a single self-contained Linux AppImage bundling patched QEMU 11.1.4, virglrenderer 1.3.0, and BIOS firmware.

## Install

### AppImage

Download `QemuPlay-x86_64.AppImage` from [GitHub Releases](https://github.com/kanoyo-git/qemu-play/releases/latest):

```bash
chmod +x QemuPlay-x86_64.AppImage
./QemuPlay-x86_64.AppImage
```

### One-line install

Downloads the latest AppImage into `~/.local/bin/qemuplay` and creates a desktop entry:

```bash
curl -fsSL https://raw.githubusercontent.com/kanoyo-git/qemu-play/main/scripts/install.sh | bash
```

### KVM access without root

Add your user to the `kvm` group once and re-login:

```bash
sudo usermod -aG kvm "$USER"
```

On first launch, QemuPlay downloads the prebuilt Android 13 or Android 17 image from GitHub Releases and verifies its SHA-256 checksums. Runtime data stays in standard XDG directories (`~/.config/qemuplay`, `~/.local/share/qemuplay`, `~/.cache/qemuplay`).

## Build from source

Requires Rust, GTK4 development headers, Wayland protocols, PipeWire/FFmpeg tools, `e2fsprogs`, `libarchive`, `zstd`, and a C toolchain.

```bash
# Build QemuPlay
cargo build --workspace --release

# Build the patched QEMU 11.1.4 + virglrenderer 1.3.0 stack
bash scripts/build_qemu_stack.sh

# Run tests and lints
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Package a self-contained AppImage (optional: --container builds on Ubuntu 24.04)
bash scripts/build_appimage.sh --container
```

## Workspace layout

- `crates/qp-core` — XDG paths, settings and instance schemas, shortcuts, keymaps, macros, and `en_us` / `ru_ru` translations.
- `crates/qp-qemu` — GPU selection, QEMU command builder, QMP/D-Bus display client, and prebuilt image provisioning.
- `crates/qp-input` — input thread, multi-touch mapping, control primitives, macros, gamepad support, and instance sync.
- `crates/qp-guest` — APK/OBB installer, app list and icon cache, screenshots/recording, clipboard sync, and host-guest IPC.
- `crates/qp-ui` — GTK4 window, DMABUF viewport, HUD overlay, controls editor, settings, multi-instance manager, and setup wizard.

## CLI options

```text
qemuplay                  Open the setup wizard on first run, then the main window
qemuplay --start          Start the active instance immediately
qemuplay --no-start       Open the main window without booting Android
qemuplay --fullscreen     Start in fullscreen mode
qemuplay --launch <pkg>   Boot Android and launch a specific package
qemuplay --manager        Open the Multi-Instance Manager
qemuplay --setup          Re-open the first-run setup wizard
qemuplay --provision      Download and verify the selected Android runtime
qemuplay --panel <name>   Open a panel (settings, manager, macros, sync, controls, guide, gps, media, gamepad)
```

## Limitations

- Requires Linux `x86_64` with `/dev/kvm` enabled.
- Android 17 supports `x86_64` and `arm64-v8a` only (32-bit ARM apps require Android 13).
- Host Bluetooth hardware is not passed through to the guest.
- Wayland compositors do not allow applications to programmatically position sibling top-level windows, so window arrangement preferences apply best-effort.

## License

`GPL-3.0-or-later`. No third-party proprietary binaries are stored in this repository.
