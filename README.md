# QemuPlay

Open-source Linux Android gaming emulator built in Rust on top of QEMU/KVM, P2P D-Bus zero-copy DMABUF scanout, `virtio-multitouch-pci`, PipeWire audio, and GTK4/Wayland.

Designed around low input latency, high frame rates (`1600×900 @ 240 Hz`), zero host-root execution, and a non-commercial dark desktop interface localized in `en_us` and `ru_ru`.

## Architecture

The workspace splits into five crates (documented in [docs/architecture.md](docs/architecture.md)):

- `crates/qp-core` — XDG paths, 3-tier TOML/JSON configuration (`GlobalSettings`, `InstanceSettings`, `AppSettings`), 25 bindable shortcuts with conflict detection, 7 generic device profile presets, keymap & macro schemas, 5 embedded default profiles, and 678-key `en_us`/`ru_ru` i18n with automated parity tests.
- `crates/qp-qemu` — DRM GPU auto-selector with strict vendor-matched EGL/Vulkan env vars, pure-Rust QMP Unix `SCM_RIGHTS` client, QEMU 11.1.4 command builder (VirGL, Mesa Venus, Rutabaga gfxstream, Software, SMBIOS identity, `virtio-multitouch-pci` without `virtio-tablet-pci`, `vmport=off`, `virtio-sound-pci`), daemonless P2P D-Bus `Display1` client (`ScanoutDMABUF2` with `AB24→XB24`, `y0_top` flip, and zero-stride guard; `NO_REPLY_EXPECTED` pixel-space `MultiTouch.SendEvent`), SHA-256 cached provisioning with dynamic byte-guarded `initrd-gki61.img` v2 patching, and scoped lifecycle management.
- `crates/qp-input` — dedicated lock-free input thread (`crossbeam-channel`), 16-slot multi-touch pool capped to QEMU `MaxSlots=10`, all 15 control primitives (Tap, Repeat, D-Pad, Aim/Pan/Shoot, Free Look, Swipe, Zoom, MOBA D-Pad/Skill, Rotate, Edge Scroll, Scroll, Tilt, bounded Script interpreter, Gamepad via `gilrs`), macro recorder/player with working live pause/resume and composite merge, leader-to-follower sync mirroring, and Eco Mode.
- `crates/qp-guest` — conflict-free port allocator, ADB client with gaming isolation mode, single-job serialized `.apk`/`.xapk`/`.apkm`/`.apks`/`.obb` installer with zip-slip checks, app grid & icon cache, `.desktop` shortcut generator, shared media manager, clipboard echo-loop guard, pure-Rust PNG encoder & `ffmpeg` MP4 recorder, rotation, shake, mock GPS, memory trim, PipeWire volume control, and redacted `.tar.gz` diagnostic exporter.
- `crates/qp-ui` (`qemuplay` binary) — GTK4 shell (`40 px` topbar, `60 px` collapsible sidebar with 15 dynamic tools + `More` overflow + 5 lower utilities), zero-copy `gdk4::DmabufTextureBuilder` viewport, native zero-`unsafe` Wayland raw relative pointer lock (`zwp_pointer_constraints_v1` + `zwp_relative_pointer_manager_v1`), Cairo click-through HUD overlay, live Controls Editor (`320 px` palette, `352 px` inspector, script editor, `280 px` guide), 10-pane Settings window, Multi-Instance Manager, Macro Manager, Operations Synchronizer, Virtual GPS, Media Manager, Notification Center, Recovery/Exit dialogs, and First-Run Setup Wizard.

## Host Prerequisites (Arch / CachyOS)

```bash
sudo pacman -S --needed qemu-desktop virglrenderer gfxstream rutabaga-ffi \
  qemu-audio-pipewire android-tools libarchive cpio gzip zstd e2fsprogs ffmpeg \
  gtk4 wayland wayland-protocols pkgconf mbedtls3
sudo usermod -aG kvm "$USER"
```

Re-login after adding your user to the `kvm` group so `/dev/kvm` is accessible without `root`. On hybrid GPU systems, QemuPlay dynamically prefers the discrete GPU (`/sys/class/drm/renderD*/device/vendor`) and sets vendor-matching EGL/Vulkan ICD variables automatically.

## Build & Test

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --release
```

Binary output: `target/release/qemuplay`.

## Android versions

Choose Android 13 or 17 in Setup Wizard or when creating a fresh instance in the manager. A clone keeps the source OS. Existing disks keep their Android version, with API 33 as the default for older profiles.

- Android 13 uses BlissOS 16.9.7, GKI 6.1 and VirGL. It supports both 32-bit and 64-bit ARM applications.
- Android 17 uses BlissOS 20.2, GKI 6.12.97, Mesa Venus, MindTheGapps 17 and a separate ARM64 bridge. It supports x86, x86_64 and arm64-v8a. Teto is the default, with NDK Translation selected for Standoff 2. Edit per-game rules under Graphics. The guest runs SELinux in permissive mode. ADB is off by default.

Run `bash scripts/build_qemu_stack.sh` to build the patched QEMU and virglrenderer with NVIDIA DMA-BUF export support. The first launch prepares version-specific images in the XDG cache. Android 17 verifies seven downloads against pinned SHA-256 digests and extracts the emulator EROFS partition without root. Provisioning needs clang, a C compiler with static libc, bsdtar, cpio, gzip and e2fsprogs. The Android 17 virtual Bluetooth controller also needs the Mbed TLS 3 headers and static libmbedcrypto. Use `--instance <id> --provision` to recheck the selected runtime, including cached downloads.

Android 17 builds a guest-local Bluetooth controller from BlueZ 5.88. Google Play can match Bluetooth requirements, including those of Standoff 2. Physical Bluetooth devices on the host are inaccessible to this controller. On older disks, the first boot restores the disabled Bluetooth package and restarts the Android framework once.

For Hill Climb Racing 2 from Google Play on Android 17, enable **Hide hypervisor** in the instance settings and restart the instance. KVM acceleration stays active. QemuPlay selects native Mesa OpenGL ES for this game to avoid a hang in ANGLE on Venus. Existing per-app driver preferences take precedence.

## Run & CLI Options

```bash
./target/release/qemuplay                 # Opens Setup Wizard on first run, then Player Home
./target/release/qemuplay --provision     # Verifies and prepares the selected instance runtime
./target/release/qemuplay --start         # Starts the active Android instance immediately
./target/release/qemuplay --launch <pkg>  # Starts Android and launches a package
./target/release/qemuplay --manager       # Opens Multi-Instance Manager on startup
./target/release/qemuplay --setup         # Re-opens the First-Run Setup Wizard
./target/release/qemuplay --panel <name>  # Opens a panel: settings, manager, macros, sync, controls, guide, gps, media
```

Runtime files stay strictly in XDG directories (`~/.config/qemuplay/`, `~/.local/share/qemuplay/`, `~/.cache/qemuplay/`).

## Verified Performance & Games

Measured on CachyOS Linux 7.3.8, 16 threads, 30 GiB RAM, NVIDIA GeForce RTX 5060 (`/dev/dri/renderD129`), KDE Wayland, DP-3 `2560×1440 @ 240 Hz`, guest `1600×900 @ 239.96 Hz` (`VSYNC period: 4167425 ns`), BlissOS 16.9.7 (Android 13, `libndk_translation.so`) on clean non-KernelSU AOSP GKI `6.1.182` (`virtio-sound-pci` PipeWire, `ext4 -O project,quota`, `GRALLOC=minigbm_gbm_mesa`):

- **Input dispatch overhead (`qp-input` debug microbenchmark, 10,000 taps)**: `mean = 2.04 µs`, `p50 = 1.88 µs`, `p99 = 4.72 µs`.
- **QEMU P2P D-Bus `MultiTouch.SendEvent` (`NO_REPLY_EXPECTED`)**: `min = 11.0 µs`, `p50 = 18.3 µs`, `max = 33.0 µs` (`virtio-multitouch-pci`, `MaxSlots=10`, verified `INPUT_PROP_DIRECT` `SOURCE_TOUCHSCREEN`).
- **Standoff 2 1.2.0 + 2.0 GB OBB (`arm64-v8a`)**: `239.99 FPS` (`avg 4.17 ms`) inside QemuPlay, zero root/tamper warnings, working `MultiTouch` taps and auto-switched FPS control scheme (reaches Google/VK/Facebook login screen; the game has no guest mode).
- **SuperTuxKart 1.5 (GLES3)**: `240.3 FPS` in 3D race (`Oliver's Math Class`, standalone benchmark); `199.6–204.1 FPS` menu inside QemuPlay with auto-switched racing scheme.
- **Pixel Wheels 1.0.1**: `238.00 FPS` (`avg 4.20 ms`) menu inside QemuPlay; `200–202 FPS` in race.
- **Luanti 5.18.1 (`x86_64`)**: `59.97 FPS` (game's 60 FPS menu cap); dual-finger camera + joystick verified in 3D Minetest Game.
- **AudioFlinger (`virtio-snd` PipeWire)**: `48000 Hz`, `512` frames, `jitter std = 0.0529 ms`.

## Licensing

No third-party proprietary binaries, `.so` patches, or game assets are stored in this repository. Provisioning downloads official upstream images directly for the end user with SHA-256 verification and applies guarded runtime compatibility patches inside the guest initramfs.

Source code license: `GPL-3.0-or-later`.

## Known Limitations

- **Hill Climb Racing 2 (Promon SHIELD)**: still exits immediately (`vnujq.L: 02`) on BlissOS 16.9.7 + GKI `6.1.182` even with SMBIOS identity, hardened `user/release-keys` properties, and `me.weishu.kernelsu` removed. Remaining likely triggers are guest `SELinux=Permissive`, `ro.vendor.build.tags=test-keys` (patching `system/vendor/build.prop` crashes `surfaceflinger`), and `persist.sys.usb.config=adb` inside existing userdata. In addition, current `arm64-v8a` APK mirrors and Aurora Store anonymous auth return Cloudflare `403` challenges.
- **Guest Vulkan**: on BlissOS 16.9.7 (`Mesa 24.0.8`), the guarded cross-device patch lets `VulkanCapsViewer 4.14` (`arm64-v8a`) create a Vulkan `1.3.269` instance (`Virtio-GPU Venus`), but SuperTuxKart's Vulkan swapchain aborts on `gralloc0` ring errors. GLES3 VirGL is the default renderer. BlissOS 20.2 (`Mesa 26.0.8`) uses Venus by default on hardware GPUs. Vulkan Caps Viewer reports Vulkan 1.4.334 with the QemuPlay profile shim.
- **Android guest `screenrecord`**: fails under `FFMPEG_HWACCEL_DISABLE=1` (`err=-38`); host-side recording uses `ffmpeg` directly from QemuPlay.
- **Wayland window arrangement**: compositors restrict moving sibling top-level windows programmatically, so Auto-Arrange persists layout preferences rather than forcing window coordinates on Wayland.
- **Non-ADB `--launch <pkg>`**: launching a specific package automatically requires the guest debug bridge (ADB) toggle to be enabled; strict non-ADB mode boots to the Android lock screen/desktop cleanly with port `5555` unforwarded.
- **Physical gamepad hardware**: `gilrs` deadzone/curve shaping and graceful init are unit-tested, not exercised against a physical controller in this environment.
- **QemuPlay topbar FPS badge vs guest FPS**: `SurfaceFlinger` reaches `240 FPS` while the viewer tick badge currently samples presented Wayland frames (~`82–90 FPS` during heavy overlays).
