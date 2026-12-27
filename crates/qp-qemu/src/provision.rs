//! Zero-debug auto-provisioner for BlissOS 16.9.7 + clean AOSP GKI 6.1.182,
//! rootless `initrd-gki61.img` builder, sparse disk management, and `.tar.zst` backups.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use qp_core::config::{
    DEFAULT_COUNTRY_CODE, DEFAULT_LOCALE_TAG, DEFAULT_TIMEZONE, DeviceProfileCatalog,
};
use qp_core::paths::AppPaths;
use sha2::{Digest, Sha256};
use tempfile::{tempdir, tempdir_in};

use crate::{QemuError, QemuResult};

/// Verified upstream artifact descriptor stored under XDG cache directories.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactSpec {
    pub id: &'static str,
    pub filename: &'static str,
    pub url: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
}

pub const BLISS16_ISO: ArtifactSpec = ArtifactSpec {
    id: "bliss16_iso",
    filename: "Bliss-v16.9.7-x86_64-OFFICIAL-gapps-20241011.iso",
    url: "https://sourceforge.net/projects/blissos-x86/files/Official/BlissOS16/Gapps/Generic/Bliss-v16.9.7-x86_64-OFFICIAL-gapps-20241011.iso/download",
    size_bytes: 2_429_550_592,
    sha256: "17137711fb42236640ac6fe4421fcb3bd15710065fcf75c20807c018f42e3751",
};

pub const GKI61_BZIMAGE: ArtifactSpec = ArtifactSpec {
    id: "gki61_bzimage",
    filename: "gki-android14-6.1-17289402-bzImage",
    url: "https://ci.android.com/builds/submitted/17289402/kernel_virt_x86_64/latest/raw/bzImage",
    size_bytes: 18_494_464,
    sha256: "2347987067331d60667c16ec244d366505ee5e61d36b5d6410aa27a2e9d6e172",
};

pub const GKI61_INITRAMFS: ArtifactSpec = ArtifactSpec {
    id: "gki61_initramfs",
    filename: "gki-android14-6.1-17289402-initramfs.img",
    url: "https://ci.android.com/builds/submitted/17289402/kernel_virt_x86_64/latest/raw/initramfs.img",
    size_bytes: 34_273_972,
    sha256: "c893acebf5a54355a692f717104e4d137719f11c2cba6209de18e8e4b909deb4",
};

pub const TETO_A13_BUNDLE: ArtifactSpec = ArtifactSpec {
    id: "teto_a13",
    filename: "teto-a13-files.zip",
    url: "https://github.com/YuryenUcahh/teto-waydroid-a13/releases/download/v1.0.0/teto-a13-files.zip",
    size_bytes: 7_755_889,
    sha256: "8a70cd0129ab9a6fedc3c53088ae031e9e3db0797df41e99990463080b085030",
};

mod a17;
mod prebuilt;
pub use a17::*;
pub use prebuilt::*;

pub const BLISS20_ISO: ArtifactSpec = ArtifactSpec {
    id: "bliss20_iso",
    filename: "BlissOS-v20.2-x86_64_tablet-OFFICIAL-vanilla-DesktopAlpha-2026120418.iso",
    url: "https://sourceforge.net/projects/blissos-dev/files/Official/BlissOS20/Vanilla/BlissOS-v20.2-x86_64_tablet-OFFICIAL-vanilla-DesktopAlpha-2026120418/BlissOS-v20.2-x86_64_tablet-OFFICIAL-vanilla-DesktopAlpha-2026120418.iso/download",
    size_bytes: 3_412_891_648,
    sha256: "200786e4d8bc28c69d26e362674ee05ad47daea2e436368ed60696001ee3f917",
};

pub const GKI612_BZIMAGE: ArtifactSpec = ArtifactSpec {
    id: "gki612_bzimage",
    filename: "gki-android16-6.12-17292244-bzImage",
    url: "https://ci.android.com/builds/submitted/17292244/kernel_virt_x86_64/latest/raw/bzImage",
    size_bytes: 24_101_888,
    sha256: "ae2234c6da84a8cb91b838b3c4e702b161b93d0c89bc188479cde177c103fcfe",
};

pub const GKI612_INITRAMFS: ArtifactSpec = ArtifactSpec {
    id: "gki612_initramfs",
    filename: "gki-android16-6.12-17292244-initramfs.img",
    url: "https://ci.android.com/builds/submitted/17292244/kernel_virt_x86_64/latest/raw/initramfs.img",
    size_bytes: 10_383_065,
    sha256: "a1f1b2c19ddbecd10358bef719284d86ded9b0a53a6b0b71670d6adfd4a50e4b",
};

pub const TETO_A17_BUNDLE: ArtifactSpec = ArtifactSpec {
    id: "teto_a17_bundle",
    filename: "teto-18e25b04619a-android17-15885347-x86_64.tar.zst",
    url: "https://github.com/denialwm/droidloom/releases/download/packages/teto-18e25b04619a-android17-15885347-x86_64.tar.zst",
    size_bytes: 5_783_161,
    sha256: "9892265c0b8df1f2f7f2fc572f46584907c1240816286dd6e9709a5ef4fcef77",
};

pub const EMU_API37_SYSIMG: ArtifactSpec = ArtifactSpec {
    id: "emu_api37_sysimg",
    filename: "x86_64-37.0_r08.zip",
    url:
        "https://dl.google.com/android/repository/sys-img/google_apis_playstore/x86_64-37.0_r08.zip",
    size_bytes: 2_233_472_201,
    sha256: "3886378ca65f04cf2b05bd0e53fb83b74ae0aa674e7da612c21461136051e926",
};

pub const MTG_A17_ZIP: ArtifactSpec = ArtifactSpec {
    id: "mtg_a17_zip",
    filename: "MindTheGapps-17.0.0-x86_64-20261128_194424.zip",
    url: "https://github.com/BlissOS/vendor_gapps/releases/download/17.0.0/MindTheGapps-17.0.0-x86_64-20261128_194424.zip",
    size_bytes: 261_270_032,
    sha256: "89330f156abcb483472d0225e3bc9176a49444f405bad1f2a4e7f6322068c88c",
};

pub const TETO_OVERLAY_FILENAME: &str = "teto-overlay.img";
const TETO_OVERLAY_STAMP: &str = "teto-overlay.v3.sha256";
const TETO_OVERLAY_SIZE_MB: u64 = 64;
const QP_BRIDGE_C_SOURCE: &str = include_str!("../assets/qp_bridge.c");
const QP_VK_SHIM_C_SOURCE: &str = include_str!("../assets/qp_vk_shim.c");
const QP_APK_LABEL_C_SOURCE: &str = include_str!("../assets/qp_apk_label.c");
const QP_WALLPAPER_GEN_C_SOURCE: &str = include_str!("../assets/qp_wallpaper_gen.c");
const QP_BOOTANIMATION_ZIP: &[u8] = include_bytes!("../../../assets/boot/bootanimation.zip");
const QP_WALLPAPER_PNG: &[u8] = include_bytes!("../../../assets/brand/wallpaper.png");
const QP_EMBLEM_PNG: &[u8] = include_bytes!("../../../assets/brand/emblem-stacked.png");
const QP_OVERLAY_LAUNCHER_APK: &[u8] =
    include_bytes!("../../../assets/overlays/QemuPlayLauncherOverlay.apk");
const QP_OVERLAY_SETTINGS_APK: &[u8] =
    include_bytes!("../../../assets/overlays/QemuPlaySettingsOverlay.apk");
const QP_OVERLAY_FRAMEWORK_APK: &[u8] =
    include_bytes!("../../../assets/overlays/QemuPlayFrameworkOverlay.apk");
const QP_IME_APK: &[u8] = include_bytes!("../../../assets/ime/QemuPlayIME.apk");

/// 14 GKI VirtIO kernel modules required in dependency order inside `initrd-gki61.img`.
pub const REQUIRED_GKI61_MODULES: [&str; 14] = [
    "virtio_pci_legacy_dev.ko",
    "virtio_pci_modern_dev.ko",
    "virtio_pci.ko",
    "virtio_blk.ko",
    "virtio_console.ko",
    "virtio_dma_buf.ko",
    "virtio-gpu.ko",
    "failover.ko",
    "net_failover.ko",
    "virtio_net.ko",
    "virtio_balloon.ko",
    "virtio-rng.ko",
    "virtio_input.ko",
    "virtio_snd.ko",
];

/// Optional GKI modules loaded when present on stock GKI fallback (`zram` is built-in on custom kernel).
pub const OPTIONAL_GKI61_MODULES: [&str; 2] = ["zsmalloc.ko", "zram.ko"];

/// Mandatory guest `device.prop` entries preventing `composer@2.1` / `zygote` restart loops
/// and unlocking smooth high refresh rates up to 240 Hz in `SurfaceFlinger`.
/// BlissOS 16.9.7 ignores zero phase offsets unless `use_phase_offsets_as_durations=0` and the
/// `high_fps_*` offsets are set; 500 us matches `mTimerSlack` (0.50 ms) and avoids the 5-in-6
/// VSync sawtooth cap (~202 FPS at 240 Hz) seen with default 2 ms / 1 ms offsets.
pub const DEFAULT_DEVICE_PROPS: [(&str, &str); 22] = [
    ("ro.hardware.hwcomposer", "drm_minigbm"),
    ("ro.hardware.gralloc", "minigbm_gbm_mesa"),
    ("ro.hardware.vulkan", "virtio"),
    ("ro.hardware.egl", "mesa"),
    ("ro.surface_flinger.use_content_detection_for_refresh_rate", "false"),
    ("ro.surface_flinger.set_idle_timer_ms", "0"),
    ("ro.surface_flinger.set_touch_timer_ms", "0"),
    ("ro.surface_flinger.set_display_power_timer_ms", "0"),
    ("ro.surface_flinger.vsync_event_phase_offset_ns", "500000"),
    ("ro.surface_flinger.vsync_sf_event_phase_offset_ns", "500000"),
    ("debug.sf.use_phase_offsets_as_durations", "0"),
    ("debug.sf.early_phase_offset_ns", "500000"),
    ("debug.sf.early_app_phase_offset_ns", "500000"),
    ("debug.sf.early_gl_phase_offset_ns", "500000"),
    ("debug.sf.early_gl_app_phase_offset_ns", "500000"),
    ("debug.sf.high_fps_early_phase_offset_ns", "500000"),
    ("debug.sf.high_fps_early_app_phase_offset_ns", "500000"),
    ("debug.sf.high_fps_early_gl_phase_offset_ns", "500000"),
    ("debug.sf.high_fps_early_gl_app_phase_offset_ns", "500000"),
    ("debug.sf.high_fps_late_app_phase_offset_ns", "500000"),
    ("debug.sf.high_fps_late_sf_phase_offset_ns", "500000"),
    ("ro.surface_flinger.max_frame_buffer_acquired_buffers", "3"),
];

pub const DEFAULT_USERDATA_SIZE_GB: u64 = 24;

pub const QEMUPLAY_KERNEL_FILENAME: &str = "qemuplay-6.1-bzImage";
pub const QEMUPLAY_A17_KERNEL_FILENAME: &str = "qemuplay-6.12-bzImage";
pub const QEMUPLAY_QEMU_REL: &str = "qemu/bin/qemuplay-qemu";
pub const QEMUPLAY_LIB_REL: &str = "qemu/lib";

/// Returns the custom QemuPlay 6.1 kernel when present, otherwise falls back to stock GKI 6.1.
pub fn resolve_kernel_bzimage(paths: &AppPaths) -> PathBuf {
    let custom = paths.kernels_dir().join(QEMUPLAY_KERNEL_FILENAME);
    if custom.is_file() {
        custom
    } else {
        paths.kernels_dir().join(GKI61_BZIMAGE.filename)
    }
}

/// Returns the custom QemuPlay 6.12 kernel when present, otherwise falls back to stock GKI 6.12.
pub fn resolve_a17_kernel_bzimage(paths: &AppPaths) -> PathBuf {
    let custom = paths.kernels_dir().join(QEMUPLAY_A17_KERNEL_FILENAME);
    if custom.is_file() {
        custom
    } else {
        paths.a17_kernel()
    }
}

fn bundled_rel_paths(rels: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(appdir) = std::env::var_os("APPDIR").filter(|v| !v.is_empty()) {
        let root = PathBuf::from(appdir).join("usr");
        for rel in rels {
            out.push(root.join(rel));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if let Some(parent) = exe_dir.parent() {
                for rel in rels {
                    out.push(parent.join(rel));
                }
            }
            for rel in rels {
                if let Some(fname) = Path::new(rel).file_name() {
                    out.push(exe_dir.join(fname));
                }
            }
        }
    }
    out
}

/// Returns the custom patched `qemuplay-qemu` binary when present (`true`), otherwise falls back
/// to stock `qemu-system-x86_64` on `PATH` (`false`).
pub fn resolve_qemu_binary(paths: &AppPaths) -> (PathBuf, bool) {
    if let Some(env_bin) = std::env::var_os("QEMUPLAY_QEMU_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return (p, true);
        }
    }
    let custom = paths.cache_dir.join(QEMUPLAY_QEMU_REL);
    if custom.is_file() {
        return (custom, true);
    }
    for cand in bundled_rel_paths(&[
        "libexec/qemuplay/qemuplay-qemu",
        "lib/qemuplay/qemuplay-qemu",
        "bin/qemuplay-qemu",
    ]) {
        if cand.is_file() {
            return (cand, true);
        }
    }
    (PathBuf::from("qemu-system-x86_64"), false)
}

/// Returns the custom patched `virglrenderer` library directory when present.
pub fn resolve_custom_qemu_lib_dir(paths: &AppPaths) -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("QEMUPLAY_QEMU_LIB_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_dir);
        if p.join("libvirglrenderer.so.1").is_file() {
            return Some(p);
        }
    }
    let lib_dir = paths.cache_dir.join(QEMUPLAY_LIB_REL);
    if lib_dir.join("libvirglrenderer.so.1").is_file() {
        return Some(lib_dir);
    }
    bundled_rel_paths(&["lib/qemuplay", "lib"])
        .into_iter()
        .find(|cand| cand.join("libvirglrenderer.so.1").is_file())
}

/// Returns the QEMU firmware/BIOS data directory containing `bios-256k.bin` when available.
pub fn resolve_qemu_firmware_dir() -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("QEMUPLAY_QEMU_DATA_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_dir);
        if p.join("bios-256k.bin").is_file() {
            return Some(p);
        }
    }
    for cand in bundled_rel_paths(&["share/qemuplay/qemu", "share/qemu"]) {
        if cand.join("bios-256k.bin").is_file() {
            return Some(cand);
        }
    }
    let sys = PathBuf::from("/usr/share/qemu");
    if sys.join("bios-256k.bin").is_file() {
        Some(sys)
    } else {
        None
    }
}

/// Schema revision embedded inside repacked `initrd-gki61.img` archives so older images rebuild.
pub const INITRD_SCHEMA_VERSION: u32 = 42;
pub const INITRD_SCHEMA_MARKER_REL: &str = "gki-mods/.qp_initrd_v42";

const INIT_PATCH_MARKER_V1: &str = "# QemuPlay GKI initrd hook";
const INIT_PATCH_MARKER: &str = "# QemuPlay GKI initrd hook v28";

const QP_BOOT_RC: &str = include_str!("../assets/qp_boot.rc");
const QP_WALLPAPER_SCRIPT: &str = include_str!("../assets/qp_wallpaper.sh");
const QP_PROC_SPOOF_SCRIPT: &str = r#"#!/system/bin/sh
RAM_KB="12582912"
CPU_CORES="8"
SOC_MODEL="SM8350"
CPUINFO_HARDWARE="Qualcomm Technologies, Inc SM8350"
SERIAL="R5CW10QP9X2A"

if [ -f /data/local/tmp/qp_gpu_profile.conf ]; then
    while IFS='=' read -r k v; do
        case "$k" in
            RAM_KB) [ -n "$v" ] && RAM_KB="$v" ;;
            CPU_CORES) [ -n "$v" ] && CPU_CORES="$v" ;;
            SOC_MODEL) [ -n "$v" ] && SOC_MODEL="$v" ;;
            CPUINFO_HARDWARE) [ -n "$v" ] && CPUINFO_HARDWARE="$v" ;;
            SERIAL) [ -n "$v" ] && SERIAL="$v" ;;
        esac
    done < /data/local/tmp/qp_gpu_profile.conf
fi

mkdir -p /dev/.qp_realproc /dev/.qp_mask
chmod 0700 /dev/.qp_realproc 2>/dev/null || true
chmod 0755 /dev/.qp_mask 2>/dev/null || true
if ! grep -q " /dev/.qp_realproc " /proc/mounts 2>/dev/null; then
    mount -t proc proc /dev/.qp_realproc 2>/dev/null || true
fi

REAL_MEM="/dev/.qp_realproc/meminfo"
[ -r "$REAL_MEM" ] || REAL_MEM="/proc/meminfo"
if [ -r "$REAL_MEM" ] && ! grep -q " /proc/meminfo " /proc/mounts 2>/dev/null; then
    awk -v target="$RAM_KB" '
        NR == FNR {
            if ($1 == "MemTotal:") real_total = $2 + 0
            if ($1 == "MemAvailable:") real_avail = $2 + 0
            next
        }
        $1 == "MemTotal:" {
            printf "%-16s%8d kB\n", "MemTotal:", target
            next
        }
        $1 == "MemAvailable:" {
            avail = $2 + 0
            if (target > real_total && real_avail > 1048576) {
                delta = target - real_total
                over = real_avail - 1048576
                ramp = (over >= 1048576) ? 1048576 : over
                scaled = int((delta * ramp) / 1048576)
                avail = real_avail + scaled
                used = (real_total > real_avail) ? (real_total - real_avail) : 0
                cap = (target > used) ? (target - used) : real_avail
                if (avail > cap) avail = cap
            }
            printf "%-16s%8d kB\n", "MemAvailable:", avail
            next
        }
        { print }
    ' "$REAL_MEM" "$REAL_MEM" > /dev/.qp_mask/meminfo 2>/dev/null || true
    if [ -s /dev/.qp_mask/meminfo ]; then
        chmod 0444 /dev/.qp_mask/meminfo 2>/dev/null || true
        mount --bind /dev/.qp_mask/meminfo /proc/meminfo 2>/dev/null || true
    fi
fi

# Keep ARM64 /proc/cpuinfo spoofing scoped to system/etc/cpuinfo.arm{64,}.txt so native x86_64
# ART, SurfaceFlinger, and Mesa see real vCPU count and x86 SIMD extensions.
printf "androidboot.hardware=qcom androidboot.verifiedbootstate=green androidboot.flash.locked=1 androidboot.vbmeta.device_state=locked androidboot.serialno=%s buildvariant=user\n" "$SERIAL" > /dev/.qp_mask/cmdline
chmod 0444 /dev/.qp_mask/cmdline 2>/dev/null || true
if ! grep -q " /proc/cmdline " /proc/mounts 2>/dev/null; then
    mount --bind /dev/.qp_mask/cmdline /proc/cmdline 2>/dev/null || true
fi

: > /dev/.qp_mask/modules
chmod 0444 /dev/.qp_mask/modules 2>/dev/null || true
if ! grep -q " /proc/modules " /proc/mounts 2>/dev/null; then
    mount --bind /dev/.qp_mask/modules /proc/modules 2>/dev/null || true
fi

REAL_INPUT="/dev/.qp_realproc/bus/input/devices"
[ -r "$REAL_INPUT" ] || REAL_INPUT="/proc/bus/input/devices"
if [ -r "$REAL_INPUT" ] && ! grep -q " /proc/bus/input/devices " /proc/mounts 2>/dev/null; then
    sed \
        -e 's/QEMU Virtio MultiTouch/fts_ts/g' \
        -e 's/QEMU Virtio Keyboard/gpio-keys/g' \
        -e 's/QEMU Virtio Tablet/fts_ts_aux/g' \
        -e 's/QEMU Virtio Mouse/input_mouse/g' \
        -e 's|virtio[0-9]*/input[0-9]*|i2c-2/2-0038/input0|g' \
        -e 's/virtio/i2c/g' \
        "$REAL_INPUT" > /dev/.qp_mask/input_devices 2>/dev/null || true
    if [ -s /dev/.qp_mask/input_devices ]; then
        chmod 0444 /dev/.qp_mask/input_devices 2>/dev/null || true
        mount --bind /dev/.qp_mask/input_devices /proc/bus/input/devices 2>/dev/null || true
    fi
fi

# BlissOS linkerconfig appends /system/${LIB} after /system/${LIB}/arm64 in APEX sphal
# namespaces, causing x86_64 processes like media.swcodec to dlopen EM_AARCH64 libcutils.so
# and abort with "gralloc-mapper is missing". Move /system/${LIB} ahead of /system/${LIB}/arm.
for _lc in /linkerconfig/ld.config.txt /linkerconfig/*/ld.config.txt; do
    [ -f "$_lc" ] || continue
    grep -q '^namespace\.sphal\.search\.paths += /system/\${LIB}/arm$' "$_lc" 2>/dev/null || continue
    awk '
        { lines[NR] = $0 }
        END {
            has_sys = 0; sys_pos = 0; arm_pos = 0
            has_asan_data = 0; has_asan_sys = 0; asan_sys_pos = 0; asan_arm_pos = 0
            for (i = 1; i <= NR; i++) {
                l = lines[i]
                if (l == "namespace.sphal.search.paths += /system/${LIB}") { has_sys = 1; sys_pos = i }
                if (arm_pos == 0 && l == "namespace.sphal.search.paths += /system/${LIB}/arm") { arm_pos = i }
                if (l == "namespace.sphal.asan.search.paths += /data/asan/system/${LIB}") { has_asan_data = 1 }
                if (l == "namespace.sphal.asan.search.paths += /system/${LIB}") { has_asan_sys = 1; asan_sys_pos = i }
                if (asan_arm_pos == 0 && l == "namespace.sphal.asan.search.paths += /data/asan/system/${LIB}/arm") { asan_arm_pos = i }
            }
            move_norm = (has_sys && arm_pos > 0 && sys_pos > arm_pos)
            move_asan = (has_asan_sys && asan_arm_pos > 0 && asan_sys_pos > asan_arm_pos)
            for (i = 1; i <= NR; i++) {
                l = lines[i]
                if (move_norm) {
                    if (i == arm_pos) print "namespace.sphal.search.paths += /system/${LIB}"
                    if (l == "namespace.sphal.search.paths += /system/${LIB}") continue
                }
                if (move_asan) {
                    if (i == asan_arm_pos) {
                        if (has_asan_data) print "namespace.sphal.asan.search.paths += /data/asan/system/${LIB}"
                        print "namespace.sphal.asan.search.paths += /system/${LIB}"
                    }
                    if (has_asan_data && l == "namespace.sphal.asan.search.paths += /data/asan/system/${LIB}") continue
                    if (l == "namespace.sphal.asan.search.paths += /system/${LIB}") continue
                }
                print l
            }
        }
    ' "$_lc" > /dev/.qp_mask/.ld.config.tmp 2>/dev/null || continue
    if [ -s /dev/.qp_mask/.ld.config.tmp ]; then
        cat /dev/.qp_mask/.ld.config.tmp > "$_lc" 2>/dev/null || true
    fi
    rm -f /dev/.qp_mask/.ld.config.tmp
done

echo 0 > /proc/sys/vm/compaction_proactiveness 2>/dev/null || true
echo 50 > /proc/sys/vm/vfs_cache_pressure 2>/dev/null || true
echo 5 > /proc/sys/vm/dirty_background_ratio 2>/dev/null || true
echo 15 > /proc/sys/vm/dirty_ratio 2>/dev/null || true
echo 20 > /proc/sys/vm/swappiness 2>/dev/null || true
echo 0 > /proc/sys/vm/page-cluster 2>/dev/null || true
if [ -b /dev/block/zram0 ] && ! grep -q '/dev/block/zram0' /proc/swaps 2>/dev/null; then
    _z_real_kb=$(awk '/^MemTotal:/{print $2; exit}' /dev/.qp_realproc/meminfo 2>/dev/null)
    [ -n "$_z_real_kb" ] || _z_real_kb=$(awk '/^MemTotal:/{print $2; exit}' /proc/meminfo 2>/dev/null)
    case "$_z_real_kb" in ''|*[!0-9]*) _z_real_kb=0 ;; esac
    if [ "$_z_real_kb" -gt 0 ]; then
        _z_kb=$((_z_real_kb / 4))
        [ "$_z_kb" -lt 524288 ] && _z_kb=524288
        [ "$_z_kb" -gt 2097152 ] && _z_kb=2097152
        _z_bytes=$((_z_kb * 1024))
        echo lz4 > /sys/block/zram0/comp_algorithm 2>/dev/null || true
        if echo "$_z_bytes" > /sys/block/zram0/disksize 2>/dev/null; then
            mkswap /dev/block/zram0 >/dev/null 2>&1 || true
            swapon /dev/block/zram0 -p 100 >/dev/null 2>&1 || true
        fi
    fi
fi
for _q in /sys/block/vd*/queue /sys/block/loop*/queue; do
    [ -d "$_q" ] || continue
    echo none > "$_q/scheduler" 2>/dev/null || true
    echo 2 > "$_q/rq_affinity" 2>/dev/null || true
    echo 0 > "$_q/add_random" 2>/dev/null || true
    echo 0 > "$_q/iostats" 2>/dev/null || true
    echo 128 > "$_q/read_ahead_kb" 2>/dev/null || true
done
_ncpu=$(nproc 2>/dev/null || echo 4)
case "$_ncpu" in ''|*[!0-9]*) _ncpu=4 ;; esac
if [ "$_ncpu" -ge 4 ]; then
    _last=$((_ncpu - 1))
    _bg_start=$((_ncpu - 2))
    if [ -w /dev/cpuset/background/cpus ]; then
        echo "0-${_last}" > /dev/cpuset/top-app/cpus 2>/dev/null || true
        echo "${_bg_start}-${_last}" > /dev/cpuset/background/cpus 2>/dev/null || true
        echo "${_bg_start}-${_last}" > /dev/cpuset/system-background/cpus 2>/dev/null || true
        echo "${_bg_start}-${_last}" > /dev/cpuset/restricted/cpus 2>/dev/null || true
    fi
    for _vdrv in virtio_input virtio_gpu virtio_snd; do
        for _vdev in /sys/bus/virtio/drivers/"$_vdrv"/virtio*; do
            [ -d "$_vdev" ] || continue
            _vname="${_vdev##*/}"
            for _irqf in "$_vdev"/../msi_irqs/*; do
                [ -e "$_irqf" ] || continue
                _irq="${_irqf##*/}"
                echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
            done
            if [ -r "$_vdev/../irq" ]; then
                _irq=$(cat "$_vdev/../irq" 2>/dev/null || true)
                case "$_irq" in ''|0|*[!0-9]*) ;; *)
                    echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
                ;; esac
            fi
            awk -v pat="${_vname}" '$0 ~ pat { sub(/:$/, "", $1); if ($1 ~ /^[0-9]+$/) print $1 }' /proc/interrupts 2>/dev/null | while IFS= read -r _irq; do
                echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
            done
        done
    done
fi

QP_CTRL="/dev/ttyS0"
for _vp in /sys/class/virtio-ports/*; do
    [ -r "$_vp/name" ] || continue
    if [ "$(cat "$_vp/name" 2>/dev/null)" = "qemuplay.ctrl" ]; then
        _dev="/dev/${_vp##*/}"
        [ -c "$_dev" ] && QP_CTRL="$_dev" && break
    fi
done
echo "QP_PROC_SPOOF ram_kb=${RAM_KB} cores=${CPU_CORES} soc=${SOC_MODEL}" > "$QP_CTRL" 2>/dev/null || echo "QP_PROC_SPOOF ram_kb=${RAM_KB} cores=${CPU_CORES} soc=${SOC_MODEL}" > /dev/ttyS0 2>/dev/null || true
"#;

const QP_POST_BOOT_SCRIPT: &str = r#"#!/system/bin/sh
TARGET_FPS=240
VID_W=""
VID_H=""
CMDLINE_SRC="/dev/.qp_realproc/cmdline"
[ -r "$CMDLINE_SRC" ] || CMDLINE_SRC="/proc/cmdline"
CMDLINE_RAW=$(cat "$CMDLINE_SRC" 2>/dev/null || true)
for tok in $CMDLINE_RAW; do
    case "$tok" in
        QP_TARGET_FPS=*)
            val="${tok#QP_TARGET_FPS=}"
            case "$val" in
                ''|*[!0-9]*) ;;
                *) TARGET_FPS="$val" ;;
            esac
            ;;
        video=Virtual-1:*)
            spec="${tok#video=Virtual-1:}"
            spec="${spec%%MR*}"
            VID_W="${spec%x*}"
            VID_H="${spec#*x}"
            ;;
    esac
done

TIMEZONE="America/New_York"
SERIAL="R5CW10QP9X2A"
MODEL=""
if [ -f /data/local/tmp/qp_gpu_profile.conf ]; then
    while IFS='=' read -r k v; do
        case "$k" in
            TIMEZONE) [ -n "$v" ] && TIMEZONE="$v" ;;
            SERIAL) [ -n "$v" ] && SERIAL="$v" ;;
            MODEL) [ -n "$v" ] && MODEL="$v" ;;
        esac
    done < /data/local/tmp/qp_gpu_profile.conf
fi

# Idempotent fallback procfs masks in case qp_proc_spoof did not run earlier.
mkdir -p /dev/.qp_mask
chmod 0755 /dev/.qp_mask 2>/dev/null || true

if ! grep -q " /proc/cmdline " /proc/mounts 2>/dev/null; then
    printf "androidboot.hardware=qcom androidboot.verifiedbootstate=green androidboot.flash.locked=1 androidboot.vbmeta.device_state=locked androidboot.serialno=%s buildvariant=user\n" "$SERIAL" > /dev/.qp_mask/cmdline
    chmod 0444 /dev/.qp_mask/cmdline 2>/dev/null || true
    mount --bind /dev/.qp_mask/cmdline /proc/cmdline 2>/dev/null || true
fi

if ! grep -q " /proc/modules " /proc/mounts 2>/dev/null; then
    : > /dev/.qp_mask/modules
    chmod 0444 /dev/.qp_mask/modules 2>/dev/null || true
    mount --bind /dev/.qp_mask/modules /proc/modules 2>/dev/null || true
fi

if [ -r /proc/bus/input/devices ] && ! grep -q " /proc/bus/input/devices " /proc/mounts 2>/dev/null; then
    sed \
        -e 's/QEMU Virtio MultiTouch/fts_ts/g' \
        -e 's/QEMU Virtio Keyboard/gpio-keys/g' \
        -e 's/QEMU Virtio Tablet/fts_ts_aux/g' \
        -e 's/QEMU Virtio Mouse/input_mouse/g' \
        -e 's|virtio[0-9]*/input[0-9]*|i2c-2/2-0038/input0|g' \
        -e 's/virtio/i2c/g' \
        /proc/bus/input/devices > /dev/.qp_mask/input_devices 2>/dev/null || true
    if [ -s /dev/.qp_mask/input_devices ]; then
        chmod 0444 /dev/.qp_mask/input_devices 2>/dev/null || true
        mount --bind /dev/.qp_mask/input_devices /proc/bus/input/devices 2>/dev/null || true
    fi
fi

MATCH_W="$VID_W"
MATCH_FPS=""
if [ -n "$VID_W" ] && [ -n "$VID_H" ]; then
    VID_W_ALIGNED=$((VID_W - (VID_W % 8)))
    MATCH_PAIR=$(dumpsys display 2>/dev/null \
        | tr -d '\r' \
        | grep -oE "width=${VID_W}, height=${VID_H}, fps=[0-9.]+|width=${VID_W_ALIGNED}, height=${VID_H}, fps=[0-9.]+" \
        | sed 's/width=\([0-9]*\), height=[0-9]*, fps=\([0-9.]*\)/\1 \2/' \
        | awk -v max="$TARGET_FPS" '
            {
                w = $1
                v = $2 + 0
                if (v <= max + 5.0 && v > best) {
                    best = v
                    best_w = w
                    best_str = $2
                }
            }
            END { if (best_str != "") print best_w, best_str }
        ')
    if [ -n "$MATCH_PAIR" ]; then
        MATCH_W="${MATCH_PAIR%% *}"
        MATCH_FPS="${MATCH_PAIR#* }"
    fi
fi

# Widen min/peak refresh bounds slightly around the actual mode FPS (e.g. 239.96324 -> 237.0..244.0)
# so DisplayModeDirector does not reject 239.96 Hz for being < 240.0 and fall back to 59.97 Hz.
if [ -n "$MATCH_FPS" ]; then
    MIN_RR=$(awk -v f="$MATCH_FPS" 'BEGIN { m = int(f) - 2; if (m < 1) m = 1; printf "%.1f", m }')
    PEAK_RR=$(awk -v f="$MATCH_FPS" 'BEGIN { printf "%.1f", int(f) + 5 }')
    USER_RR="$MATCH_FPS"
else
    MIN_RR=$(awk -v f="$TARGET_FPS" 'BEGIN { m = int(f) - 2; if (m < 1) m = 1; printf "%.1f", m }')
    PEAK_RR=$(awk -v f="$TARGET_FPS" 'BEGIN { printf "%.1f", int(f) + 5 }')
    USER_RR="${TARGET_FPS}.0"
fi

settings put system min_refresh_rate "$MIN_RR" >/dev/null 2>&1 || true
settings put system peak_refresh_rate "$PEAK_RR" >/dev/null 2>&1 || true
settings put system user_refresh_rate "$USER_RR" >/dev/null 2>&1 || true
settings put global stay_on_while_plugged_in 7 >/dev/null 2>&1 || true
settings put system screen_off_timeout 2147483647 >/dev/null 2>&1 || true
settings put global window_animation_scale 0 >/dev/null 2>&1 || true
settings put global transition_animation_scale 0 >/dev/null 2>&1 || true
# Keep animator_duration_scale > 0 so Launcher3QuickStep RecentsAnimationController completes
# asynchronously and never leaves a black leash + stuck recents_animation_input_consumer on swipe-up.
settings put global animator_duration_scale 0.1 >/dev/null 2>&1 || true
settings put secure one_handed_mode_enabled 0 >/dev/null 2>&1 || true
settings put secure assist_touch_gesture_enabled 0 >/dev/null 2>&1 || true
settings put secure assist_long_press_home_enabled 0 >/dev/null 2>&1 || true
settings put secure show_ime_with_hard_keyboard 0 >/dev/null 2>&1 || true
settings put global cached_apps_freezer enabled >/dev/null 2>&1 || true
settings put global verifier_verify_adb_installs 0 >/dev/null 2>&1 || true
settings put global package_verifier_enable 0 >/dev/null 2>&1 || true
settings put global package_verifier_user_consent -1 >/dev/null 2>&1 || true
settings put secure immersive_mode_confirmations confirmed >/dev/null 2>&1 || true
dumpsys deviceidle disable >/dev/null 2>&1 || true
cmd power set-fixed-performance-mode-enabled true >/dev/null 2>&1 || true
setprop persist.sys.timezone "$TIMEZONE" >/dev/null 2>&1 || true
service call alarm 3 s16 "$TIMEZONE" >/dev/null 2>&1 || true
locksettings set-disabled true >/dev/null 2>&1 || true
settings put secure lockscreen.disabled 1 >/dev/null 2>&1 || true
wm dismiss-keyguard >/dev/null 2>&1 || true
# Set powered/level/health before present=1 so BatteryService never sees (present=true, level=0, unplugged) and triggers ShutdownActivity.
dumpsys battery set ac 1 >/dev/null 2>&1 || true
dumpsys battery set usb 0 >/dev/null 2>&1 || true
dumpsys battery set wireless 0 >/dev/null 2>&1 || true
dumpsys battery set level 100 >/dev/null 2>&1 || true
dumpsys battery set status 5 >/dev/null 2>&1 || true
dumpsys battery set health 2 >/dev/null 2>&1 || true
dumpsys battery set temp 290 >/dev/null 2>&1 || true
dumpsys battery set present 1 >/dev/null 2>&1 || true
BAT_LVL=$(dumpsys battery 2>/dev/null | awk '/^[[:space:]]*level:/{print $2; exit}')

ACTIVE_MODE_ID=$(dumpsys display 2>/dev/null \
    | tr -d '\r' \
    | sed -n 's/.*mActiveModeId=\([0-9][0-9]*\).*/\1/p' \
    | head -n 1)
ACTIVE_MATCHES=0
USER_PREF_MATCHES=0
if [ -n "$ACTIVE_MODE_ID" ] && [ -n "$MATCH_FPS" ] && [ -n "$MATCH_W" ] && [ -n "$VID_H" ]; then
    DISPLAY_DUMP=$(dumpsys display 2>/dev/null | tr -d '\r')
    if echo "$DISPLAY_DUMP" | grep -q "id=${ACTIVE_MODE_ID}, width=${MATCH_W}, height=${VID_H}, fps=${MATCH_FPS}"; then
        ACTIVE_MATCHES=1
    fi
    if echo "$DISPLAY_DUMP" | grep -qE "mUserPreferredMode=.*width=${MATCH_W}, height=${VID_H}, fps=${MATCH_FPS}"; then
        USER_PREF_MATCHES=1
    fi
fi
if [ -n "$MATCH_FPS" ] && { [ "$ACTIVE_MATCHES" != "1" ] || [ "$USER_PREF_MATCHES" != "1" ]; }; then
    cmd display set-user-preferred-display-mode "$MATCH_W" "$VID_H" "$MATCH_FPS" >/dev/null 2>&1 || true
fi

pm disable-user --user 0 org.blissroms.aboutbliss >/dev/null 2>&1 || true
pm disable-user --user 0 org.lineageos.updater >/dev/null 2>&1 || true
pm disable-user --user 0 org.blisslabs.blissos.backgrounds >/dev/null 2>&1 || true
pm disable-user --user 0 com.google.android.setupwizard >/dev/null 2>&1 || true
pm disable-user --user 0 com.android.cellbroadcastreceiver.module >/dev/null 2>&1 || true
pm disable-user --user 0 com.google.android.gm.exchange >/dev/null 2>&1 || true
pm disable-user --user 0 com.google.android.projection.gearhead >/dev/null 2>&1 || true
pm disable-user --user 0 com.android.printspooler >/dev/null 2>&1 || true
pm disable-user --user 0 com.android.dynsystem >/dev/null 2>&1 || true
pm disable-user --user 0 com.android.imsserviceentitlement >/dev/null 2>&1 || true
pm disable-user --user 0 org.omnirom.omnijaws >/dev/null 2>&1 || true
pm disable-user --user 0 player.phonograph.plus >/dev/null 2>&1 || true
pm uninstall --user 0 me.weishu.kernelsu >/dev/null 2>&1 || true
[ -n "$MODEL" ] && settings put global device_name "$MODEL" >/dev/null 2>&1 || true

echo fq > /proc/sys/net/core/default_qdisc 2>/dev/null || true
echo bbr > /proc/sys/net/ipv4/tcp_congestion_control 2>/dev/null || true
echo 0 > /proc/sys/vm/compaction_proactiveness 2>/dev/null || true
echo 50 > /proc/sys/vm/vfs_cache_pressure 2>/dev/null || true
echo 5 > /proc/sys/vm/dirty_background_ratio 2>/dev/null || true
echo 15 > /proc/sys/vm/dirty_ratio 2>/dev/null || true
echo 20 > /proc/sys/vm/swappiness 2>/dev/null || true
echo 0 > /proc/sys/vm/page-cluster 2>/dev/null || true
if [ -b /dev/block/zram0 ] && ! grep -q '/dev/block/zram0' /proc/swaps 2>/dev/null; then
    _z_real_kb=$(awk '/^MemTotal:/{print $2; exit}' /dev/.qp_realproc/meminfo 2>/dev/null)
    [ -n "$_z_real_kb" ] || _z_real_kb=$(awk '/^MemTotal:/{print $2; exit}' /proc/meminfo 2>/dev/null)
    case "$_z_real_kb" in ''|*[!0-9]*) _z_real_kb=0 ;; esac
    if [ "$_z_real_kb" -gt 0 ]; then
        _z_kb=$((_z_real_kb / 4))
        [ "$_z_kb" -lt 524288 ] && _z_kb=524288
        [ "$_z_kb" -gt 2097152 ] && _z_kb=2097152
        _z_bytes=$((_z_kb * 1024))
        echo lz4 > /sys/block/zram0/comp_algorithm 2>/dev/null || true
        if echo "$_z_bytes" > /sys/block/zram0/disksize 2>/dev/null; then
            mkswap /dev/block/zram0 >/dev/null 2>&1 || true
            swapon /dev/block/zram0 -p 100 >/dev/null 2>&1 || true
        fi
    fi
fi
if [ -w /dev/cpuctl/top-app/cpu.uclamp.min ]; then
    echo 20 > /dev/cpuctl/top-app/cpu.uclamp.min 2>/dev/null || true
fi
if [ -w /dev/cpuctl/top-app/cpu.shares ]; then
    echo 2048 > /dev/cpuctl/top-app/cpu.shares 2>/dev/null || true
fi
if [ -w /dev/cpuctl/background/cpu.uclamp.max ]; then
    echo 30 > /dev/cpuctl/background/cpu.uclamp.max 2>/dev/null || true
fi
if [ -w /dev/cpuctl/background/cpu.shares ]; then
    echo 128 > /dev/cpuctl/background/cpu.shares 2>/dev/null || true
fi
_ncpu=$(nproc 2>/dev/null || echo 4)
case "$_ncpu" in ''|*[!0-9]*) _ncpu=4 ;; esac
if [ "$_ncpu" -ge 4 ]; then
    _last=$((_ncpu - 1))
    _bg_start=$((_ncpu - 2))
    if [ -w /dev/cpuset/background/cpus ]; then
        echo "0-${_last}" > /dev/cpuset/top-app/cpus 2>/dev/null || true
        echo "${_bg_start}-${_last}" > /dev/cpuset/background/cpus 2>/dev/null || true
        echo "${_bg_start}-${_last}" > /dev/cpuset/system-background/cpus 2>/dev/null || true
        echo "${_bg_start}-${_last}" > /dev/cpuset/restricted/cpus 2>/dev/null || true
    fi
    for _vdrv in virtio_input virtio_gpu virtio_snd; do
        for _vdev in /sys/bus/virtio/drivers/"$_vdrv"/virtio*; do
            [ -d "$_vdev" ] || continue
            _vname="${_vdev##*/}"
            for _irqf in "$_vdev"/../msi_irqs/*; do
                [ -e "$_irqf" ] || continue
                _irq="${_irqf##*/}"
                echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
            done
            if [ -r "$_vdev/../irq" ]; then
                _irq=$(cat "$_vdev/../irq" 2>/dev/null || true)
                case "$_irq" in ''|0|*[!0-9]*) ;; *)
                    echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
                ;; esac
            fi
            awk -v pat="${_vname}" '$0 ~ pat { sub(/:$/, "", $1); if ($1 ~ /^[0-9]+$/) print $1 }' /proc/interrupts 2>/dev/null | while IFS= read -r _irq; do
                echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
            done
        done
    done
fi
for _q in /sys/block/vd*/queue /sys/block/loop*/queue; do
    [ -d "$_q" ] || continue
    echo none > "$_q/scheduler" 2>/dev/null || true
    echo 2 > "$_q/rq_affinity" 2>/dev/null || true
    echo 0 > "$_q/add_random" 2>/dev/null || true
    echo 0 > "$_q/iostats" 2>/dev/null || true
    echo 128 > "$_q/read_ahead_kb" 2>/dev/null || true
done

if [ ! -f /data/local/tmp/.qp_notif_defaults_v1 ]; then
    settings put global heads_up_notifications_enabled 0 >/dev/null 2>&1 || true
    settings put secure notification_bubbles 0 >/dev/null 2>&1 || true
    settings put system notification_sound_set 1 >/dev/null 2>&1 || true
    # Android 13 SettingsProvider ignores empty/null strings for notification_sound; deleting
    # the row while notification_sound_set=1 leaves it null (silent) without fallback.
    settings delete system notification_sound >/dev/null 2>&1 || true
    settings delete system notification_sound_cache >/dev/null 2>&1 || true
    MUSIC_VOL=$(cmd media_session volume --stream 3 --get 2>/dev/null \
        | sed -n 's/.*volume is \([0-9][0-9]*\).*/\1/p' | head -n 1)
    cmd media_session volume --stream 5 --set 0 >/dev/null 2>&1 || true
    MUSIC_AFTER=$(cmd media_session volume --stream 3 --get 2>/dev/null \
        | sed -n 's/.*volume is \([0-9][0-9]*\).*/\1/p' | head -n 1)
    if [ -n "$MUSIC_VOL" ] && [ "$MUSIC_VOL" -gt 0 ] 2>/dev/null && [ "$MUSIC_AFTER" = "0" ]; then
        cmd media_session volume --stream 3 --set "$MUSIC_VOL" >/dev/null 2>&1 || true
    fi
    if [ "$(settings get global heads_up_notifications_enabled 2>/dev/null | tr -d '\r\n')" = "0" ]; then
        : > /data/local/tmp/.qp_notif_defaults_v1
    fi
fi

if [ ! -f /data/local/tmp/.qp_ime_v1 ]; then
    _ime_try=0
    while [ "$_ime_try" -lt 6 ]; do
        if pm list packages com.qemuplay.ime 2>/dev/null | grep -q "com.qemuplay.ime"; then
            ime enable com.qemuplay.ime/.HostKeyboardService >/dev/null 2>&1 || true
            ime set com.qemuplay.ime/.HostKeyboardService >/dev/null 2>&1 || true
            if [ "$(settings get secure default_input_method 2>/dev/null | tr -d '\r\n')" = "com.qemuplay.ime/.HostKeyboardService" ]; then
                : > /data/local/tmp/.qp_ime_v1
                break
            fi
        fi
        _ime_try=$((_ime_try + 1))
        sleep 1
    done
fi

if [ ! -f /data/local/tmp/.qp_grid_v1 ]; then
    _g=0
    while [ "$_g" -lt 6 ]; do
        _opts=$(content query --uri content://com.android.launcher3.grid_control/list_options 2>/dev/null || true)
        case "$_opts" in
            *"name=6_by_5,"*)
                if echo "$_opts" | grep -q "name=6_by_5,.*is_default=true"; then
                    : > /data/local/tmp/.qp_grid_v1
                    break
                fi
                content update --uri content://com.android.launcher3.grid_control/default_grid --bind name:s:6_by_5 >/dev/null 2>&1 || true
                sleep 1
                if content query --uri content://com.android.launcher3.grid_control/list_options 2>/dev/null | grep -q "name=6_by_5,.*is_default=true"; then
                    : > /data/local/tmp/.qp_grid_v1
                    break
                fi
                ;;
        esac
        _g=$((_g + 1))
        sleep 1
    done
fi
HU_VAL=$(settings get global heads_up_notifications_enabled 2>/dev/null | tr -d '\r\n')
QP_CTRL="/dev/ttyS0"
if [ -p /dev/.qp_ctrl_tx ]; then
    QP_CTRL="/dev/.qp_ctrl_tx"
else
    for _vp in /sys/class/virtio-ports/*; do
        [ -r "$_vp/name" ] || continue
        if [ "$(cat "$_vp/name" 2>/dev/null)" = "qemuplay.ctrl" ]; then
            _dev="/dev/${_vp##*/}"
            [ -c "$_dev" ] && QP_CTRL="$_dev" && break
        fi
    done
fi
echo "QP_POST_BOOT fps=${TARGET_FPS} rr=${MIN_RR}-${PEAK_RR} mode=${MATCH_W}x${VID_H}@${MATCH_FPS} tz=${TIMEZONE} bat=${BAT_LVL} hu=${HU_VAL}" > "$QP_CTRL" 2>/dev/null || echo "QP_POST_BOOT fps=${TARGET_FPS} rr=${MIN_RR}-${PEAK_RR} mode=${MATCH_W}x${VID_H}@${MATCH_FPS} tz=${TIMEZONE} bat=${BAT_LVL} hu=${HU_VAL}" > /dev/ttyS0 2>/dev/null || true
"#;

const QP_POWEROFF_SCRIPT: &str = r#"#!/system/bin/sh
PWR_DEV=""
_try=0
while [ "$_try" -lt 20 ] && [ -z "$PWR_DEV" ]; do
    for _f in /sys/class/input/event*/device/name; do
        [ -r "$_f" ] || continue
        if [ "$(cat "$_f" 2>/dev/null)" = "Power Button" ]; then
            _ev="${_f#/sys/class/input/}"
            _ev="${_ev%/device/name}"
            PWR_DEV="/dev/input/${_ev}"
            break
        fi
    done
    [ -z "$PWR_DEV" ] && sleep 1
    _try=$((_try + 1))
done
[ -c "$PWR_DEV" ] || exit 0
getevent -l "$PWR_DEV" 2>/dev/null | while IFS= read -r _line; do
    case "$_line" in
        *KEY_POWER*DOWN*)
            echo "QP_ACPI_POWEROFF" > /dev/ttyS0 2>/dev/null || true
            sync
            setprop sys.powerctl shutdown,userrequested
            exit 0
            ;;
    esac
done
"#;

const QP_FG_WATCH_SCRIPT: &str = r#"#!/system/bin/sh
last_pkg=""
last_ime=""
RAM_KB=""
if [ -f /data/local/tmp/qp_gpu_profile.conf ]; then
    while IFS='=' read -r k v; do
        case "$k" in
            RAM_KB) [ -n "$v" ] && RAM_KB="$v" ;;
        esac
    done < /data/local/tmp/qp_gpu_profile.conf
fi

# Prefer virtio-serial (qemuplay.ctrl) to keep high-rate icon/event traffic off the 16550A UART BQL.
# virtio_console allows only one open fd per port (-EBUSY on concurrent open), so qp_apk_label
# owns the virtio-serial fd O_RDWR and multiplexes guest TX lines from QP_CTRL_FIFO.
QP_CTRL_DEV="/dev/ttyS0"
QP_XFER_DEV=""
for _vp in /sys/class/virtio-ports/*; do
    [ -r "$_vp/name" ] || continue
    _vp_name=$(cat "$_vp/name" 2>/dev/null)
    if [ "$_vp_name" = "qemuplay.ctrl" ]; then
        _dev="/dev/${_vp##*/}"
        [ -c "$_dev" ] && QP_CTRL_DEV="$_dev"
    elif [ "$_vp_name" = "qemuplay.xfer" ]; then
        _dev="/dev/${_vp##*/}"
        [ -c "$_dev" ] && QP_XFER_DEV="$_dev"
    fi
done
if [ -n "$QP_XFER_DEV" ] && [ -x /data/local/tmp/qp_apk_label ]; then
    (
        while true; do
            /data/local/tmp/qp_apk_label --xfer-rx "$QP_XFER_DEV" >/dev/null 2>&1
            sleep 1
        done
    ) &
fi
QP_CTRL="/dev/ttyS0"
QP_CTRL_FIFO=""
if [ "$QP_CTRL_DEV" != "/dev/ttyS0" ] && [ -x /data/local/tmp/qp_apk_label ]; then
    QP_CTRL_FIFO="/dev/.qp_ctrl_tx"
    rm -f "$QP_CTRL_FIFO" 2>/dev/null || true
fi
QP_CTRL_TX="${QP_CTRL_FIFO:-$QP_CTRL_DEV}"

QP_LOCALE=$(getprop persist.sys.locale 2>/dev/null)
[ -n "$QP_LOCALE" ] || QP_LOCALE=$(getprop ro.product.locale 2>/dev/null)
QP_LANG=$(printf '%s' "$QP_LOCALE" | cut -c1-2 | tr 'A-Z' 'a-z')
LABEL_CACHE="/dev/.qp_app_labels"
LAST_PKG_FILE="/dev/.qp_fg_last"
ICON_SENT_SET="|"
touch "$LABEL_CACHE" 2>/dev/null || true
: > "$LAST_PKG_FILE" 2>/dev/null || true

# Android STREAM_MUSIC volume bridge: host slider 0..100 -> AudioService index range.
# Event-driven FIFO worker reads the latest tmpfs target (0 Hz idle, zero sleep polling) so rapid
# slider drags coalesce to the newest index without queueing stale calls or UI popups.
# QP_VOLUME_FUNC_BEGIN
qp_set_music_range_from_info() {
    case "$1" in
        *"in range ["*".."*"]"*)
            _qp_r="${1#*in range [}"
            _qp_r="${_qp_r%%]*}"
            _qp_mn="${_qp_r%%..*}"
            _qp_mx="${_qp_r#*..}"
            case "$_qp_mn:$_qp_mx" in
                *[!0-9:]*|:*) return 1 ;;
            esac
            if [ "$_qp_mx" -gt "$_qp_mn" ] 2>/dev/null; then
                QP_VOL_MIN="$_qp_mn"
                QP_VOL_MAX="$_qp_mx"
                return 0
            fi
            ;;
    esac
    return 1
}

qp_write_volume_target() {
    case "$1" in ''|*[!0-9]*) return 1 ;; esac
    [ "$1" -gt 100 ] 2>/dev/null && return 1
    printf '%s\n' "$1" > "${QP_VOL_TARGET}.tmp" 2>/dev/null || return 1
    mv -f "${QP_VOL_TARGET}.tmp" "$QP_VOL_TARGET" 2>/dev/null || return 1
    if [ -n "${QP_VOL_FIFO:-}" ] && [ -p "$QP_VOL_FIFO" ]; then
        printf '1\n' 1<>"$QP_VOL_FIFO" 2>/dev/null || true
    fi
    return 0
}

qp_music_index_for_pct() {
    case "$1" in ''|*[!0-9]*) return 1 ;; esac
    [ "$1" -gt 100 ] 2>/dev/null && return 1
    QP_VOL_INDEX=$((QP_VOL_MIN + ($1 * (QP_VOL_MAX - QP_VOL_MIN) + 50) / 100))
    return 0
}
# QP_VOLUME_FUNC_END

QP_VOL_TARGET="/dev/.qp_music_vol_target"
QP_VOL_FIFO="/dev/.qp_music_vol_fifo"
rm -f "$QP_VOL_FIFO" 2>/dev/null || true
mkfifo "$QP_VOL_FIFO" 2>/dev/null || QP_VOL_FIFO=""
_vol_cmdline="/dev/.qp_realproc/cmdline"
[ -r "$_vol_cmdline" ] || _vol_cmdline="/proc/cmdline"
QP_VOL_INITIAL="80"
for _qp_vtok in $(cat "$_vol_cmdline" 2>/dev/null); do
    case "$_qp_vtok" in
        QP_AUDIO_VOLUME=*) QP_VOL_INITIAL="${_qp_vtok#QP_AUDIO_VOLUME=}" ;;
    esac
done
case "$QP_VOL_INITIAL" in ''|*[!0-9]*) QP_VOL_INITIAL=80 ;; esac
if [ "$QP_VOL_INITIAL" -le 100 ] 2>/dev/null; then
    printf '%s\n' "$QP_VOL_INITIAL" > "$QP_VOL_TARGET" 2>/dev/null || true
else
    printf '80\n' > "$QP_VOL_TARGET" 2>/dev/null || true
fi

if [ -n "$QP_VOL_FIFO" ] && [ -p "$QP_VOL_FIFO" ]; then
    (
        QP_VOL_MIN=""
        QP_VOL_MAX=""
        _last_idx=""
        qp_apply_volume_now() {
            _target=""
            if [ -r "$QP_VOL_TARGET" ]; then
                IFS= read -r _target < "$QP_VOL_TARGET" 2>/dev/null || true
            fi
            case "$_target" in ''|*[!0-9]*) return 1 ;; esac
            [ "$_target" -le 100 ] 2>/dev/null || return 1
            if [ -z "$QP_VOL_MIN" ] || [ -z "$QP_VOL_MAX" ]; then
                _info=$(cmd media_session volume --stream 3 --get 2>/dev/null || true)
                qp_set_music_range_from_info "$_info" || {
                    QP_VOL_MIN=0
                    QP_VOL_MAX=25
                }
            fi
            qp_music_index_for_pct "$_target" 2>/dev/null || return 1
            if [ "$QP_VOL_INDEX" != "$_last_idx" ]; then
                cmd media_session volume --stream 3 --set "$QP_VOL_INDEX" >/dev/null 2>&1 || return 1
                _last_idx="$QP_VOL_INDEX"
            fi
            return 0
        }
        exec 3<>"$QP_VOL_FIFO"
        _boot_try=0
        while [ "$_boot_try" -lt 10 ]; do
            qp_apply_volume_now && break
            _boot_try=$((_boot_try + 1))
            sleep 1
        done
        while IFS= read -r _wake <&3; do
            qp_apply_volume_now || true
        done
    ) &
fi

is_protected_pkg() {
    case "$1" in
        android|com.android.systemui|com.android.launcher3|com.google.android.apps.nexuslauncher|com.android.launcher|org.blissos.launcher)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

emit_app_icon() {
    _pkg="$1"
    case "$_pkg" in
        com.android.launcher3|com.google.android.apps.nexuslauncher|com.android.launcher|org.blissos.launcher)
            return 0
            ;;
    esac
    [ -x /data/local/tmp/qp_apk_label ] || return 0
    case "$ICON_SENT_SET" in
        *"|${_pkg}|"*) return 0 ;;
    esac
    ICON_SENT_SET="${ICON_SENT_SET}${_pkg}|"
    (
        _apks=$(pm path "$_pkg" 2>/dev/null | sed -n 's/^package://p' | tr -d '\r')
        [ -n "$_apks" ] || exit 0
        IFS='
'
        set -f
        # shellcheck disable=SC2086
        set -- $_apks
        set +f
        _sent_any=0
        /data/local/tmp/qp_apk_label --icon "$@" 2>/dev/null | {
            while IFS= read -r _b64; do
                [ -n "$_b64" ] || continue
                if [ "$_sent_any" -eq 0 ]; then
                    printf 'QP_APP_ICON_BEGIN=%s\n' "$_pkg" > "$QP_CTRL" 2>/dev/null || true
                    _sent_any=1
                fi
                printf 'QP_APP_ICON_DATA=%s|%s\n' "$_pkg" "$_b64" > "$QP_CTRL" 2>/dev/null || true
            done
            if [ "$_sent_any" -eq 1 ]; then
                printf 'QP_APP_ICON_END=%s\n' "$_pkg" > "$QP_CTRL" 2>/dev/null || true
            fi
        }
    ) &
}

is_ignored_pkg() {
    case "$1" in
        android|com.android.systemui|com.android.permissioncontroller|com.google.android.permissioncontroller|com.android.packageinstaller|com.google.android.packageinstaller|com.android.inputmethod.latin|com.google.android.inputmethod.latin|com.qemuplay.ime)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

resolve_label() {
    _pkg="$1"
    case "$_pkg" in
        com.android.launcher3|com.google.android.apps.nexuslauncher|com.android.launcher|org.blissos.launcher)
            return 0
            ;;
    esac
    if [ -r "$LABEL_CACHE" ]; then
        while IFS='|' read -r _cp _cl; do
            if [ "$_cp" = "$_pkg" ] && [ -n "$_cl" ]; then
                printf '%s' "$_cl"
                return 0
            fi
        done < "$LABEL_CACHE"
    fi
    if [ -x /data/local/tmp/qp_apk_label ]; then
        _apk=$(pm path "$_pkg" 2>/dev/null | sed -n 's/^package://p' | head -n 1 | tr -d '\r')
        if [ -n "$_apk" ] && [ -f "$_apk" ]; then
            _lbl=$(/data/local/tmp/qp_apk_label "$_apk" "$QP_LANG" 2>/dev/null | tr -d '\r\n|' | head -c 128)
            if [ -n "$_lbl" ]; then
                printf '%s|%s\n' "$_pkg" "$_lbl" >> "$LABEL_CACHE" 2>/dev/null || true
                printf '%s' "$_lbl"
                return 0
            fi
        fi
    fi
}

emit_fg_app() {
    _pkg="$1"
    case "$_pkg" in
        ''|*[!A-Za-z0-9._-]*) return 0 ;;
        *.*) ;;
        *) return 0 ;;
    esac
    is_ignored_pkg "$_pkg" && return 0
    _prev=""
    [ -r "$LAST_PKG_FILE" ] && IFS= read -r _prev < "$LAST_PKG_FILE" 2>/dev/null || true
    if [ "$_pkg" = "$_prev" ]; then
        return 0
    fi
    printf '%s\n' "$_pkg" > "$LAST_PKG_FILE" 2>/dev/null || true
    _lbl=$(resolve_label "$_pkg")
    if [ -n "$_lbl" ]; then
        printf 'QP_FG_APP=%s|%s\n' "$_pkg" "$_lbl" > "$QP_CTRL" 2>/dev/null || true
    else
        printf 'QP_FG_APP=%s\n' "$_pkg" > "$QP_CTRL" 2>/dev/null || true
    fi
    emit_app_icon "$_pkg"
}

extract_comp() {
    printf '%s\n' "$1" | sed -n 's/.* u[0-9][0-9]* \([A-Za-z0-9._][A-Za-z0-9._-]*\/[^ }]*\).*/\1/p' | head -n 1
}

# Persistent atomic-in-place /proc/meminfo mask refresh (zero fork/exec churn).
if [ -n "$RAM_KB" ] && [ -x /data/local/tmp/qp_apk_label ] && [ -r /dev/.qp_realproc/meminfo ] && [ -f /dev/.qp_mask/meminfo ]; then
    /data/local/tmp/qp_apk_label --meminfo-loop "$RAM_KB" /dev/.qp_realproc/meminfo /dev/.qp_mask/meminfo 5 >/dev/null 2>&1 &
fi

emit_ime() {
    [ -f /dev/.qp_ime_connected ] && return 0
    ime_val="$1"
    if [ -n "$ime_val" ] && [ "$ime_val" != "$last_ime" ]; then
        last_ime="$ime_val"
        printf 'QP_IME=%s\n' "$ime_val" > "$QP_CTRL" 2>/dev/null || true
    fi
}

# Host-to-guest control command receiver over virtio-serial (or ttyS0 fallback), auto-restarted on exit.
if [ -x /data/local/tmp/qp_apk_label ]; then
    (
        while true; do
            if [ -n "$QP_CTRL_FIFO" ]; then
                /data/local/tmp/qp_apk_label --serial-rx "$QP_CTRL_DEV" "$QP_CTRL_FIFO" 2>/dev/null
            else
                /data/local/tmp/qp_apk_label --serial-rx "$QP_CTRL_DEV" 2>/dev/null
            fi | while IFS= read -r _cmd; do
                case "$_cmd" in
                    QP_CMD:TEXT:*)
                        # Fallback when QemuPlayIME is not yet connected (e.g. user switched IME).
                        _text=$(printf '%s' "${_cmd#QP_CMD:TEXT:}" | base64 -d 2>/dev/null) || continue
                        [ -n "$_text" ] && input text "$_text" >/dev/null 2>&1 || true
                        ;;
                    QP_CMD:NAV:RECENTS)
                        input keyevent 187 >/dev/null 2>&1 || true
                        ;;
                    QP_CMD:CLIP:*)
                        _payload="${_cmd#QP_CMD:CLIP:}"
                        case "$_payload" in
                            key:66|key:61) input keyevent "${_payload#key:}" ;;
                            text:*)
                                _text=$(printf '%s' "${_payload#text:}" | base64 -d) || continue
                                input text "$_text"
                                ;;
                        esac
                        ;;
                    QP_CMD:VOL:*)
                        _vol_pct="${_cmd#QP_CMD:VOL:}"
                        if qp_write_volume_target "$_vol_pct" && [ -z "$QP_VOL_FIFO" ]; then
                            QP_VOL_MIN=0
                            QP_VOL_MAX=25
                            _info=$(cmd media_session volume --stream 3 --get 2>/dev/null || true)
                            qp_set_music_range_from_info "$_info" || true
                            if qp_music_index_for_pct "$_vol_pct" 2>/dev/null; then
                                cmd media_session volume --stream 3 --set "$QP_VOL_INDEX" >/dev/null 2>&1 || true
                            fi
                        fi
                        ;;
                    QP_CMD:STOP:*)
                        _pkg="${_cmd#QP_CMD:STOP:}"
                        case "$_pkg" in
                            ''|*[!A-Za-z0-9._-]*) continue ;;
                            *.*) ;;
                            *) continue ;;
                        esac
                        is_protected_pkg "$_pkg" && continue
                        am force-stop "$_pkg" >/dev/null 2>&1 || true
                        _prev=""
                        [ -r "$LAST_PKG_FILE" ] && IFS= read -r _prev < "$LAST_PKG_FILE" 2>/dev/null || true
                        if [ "$_prev" = "$_pkg" ]; then
                            : > "$LAST_PKG_FILE" 2>/dev/null || true
                        fi
                        if [ -p "$QP_CTRL_TX" ] || [ -c "$QP_CTRL_TX" ]; then
                            printf 'QP_APP_STOPPED=%s\n' "$_pkg" > "$QP_CTRL_TX" 2>/dev/null || true
                        fi
                        ;;
                    QP_CMD:LAUNCH:*)
                        _pkg="${_cmd#QP_CMD:LAUNCH:}"
                        case "$_pkg" in
                            ''|*[!A-Za-z0-9._-]*) continue ;;
                            *.*) ;;
                            *) continue ;;
                        esac
                        _comp=$(cmd package resolve-activity --brief "$_pkg" 2>/dev/null | tr -d '\r' | tail -n 1)
                        case "$_comp" in
                            */*) am start -n "$_comp" >/dev/null 2>&1 || true ;;
                            *) monkey -p "$_pkg" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true ;;
                        esac
                        ;;
                esac
            done
            sleep 1
        done
    ) &
    if [ -n "$QP_CTRL_FIFO" ]; then
        _wait_tx=0
        while [ "$_wait_tx" -lt 20 ] && [ ! -p "$QP_CTRL_FIFO" ]; do
            sleep 0.1 2>/dev/null || sleep 1
            _wait_tx=$((_wait_tx + 1))
        done
        [ -p "$QP_CTRL_FIFO" ] && QP_CTRL="$QP_CTRL_FIFO"
    fi
fi

# Start on a clean control line so QP_FG_APP= is never concatenated to QP_BOOT_COMPLETED.
printf '\n' > "$QP_CTRL" 2>/dev/null || true

# One-shot initial foreground snapshot right before tailing events to minimize the startup gap.
win_dump=$(dumpsys window displays 2>/dev/null)
focus_line=$(printf '%s\n' "$win_dump" | grep -m1 'mCurrentFocus=')
comp=$(extract_comp "$focus_line")
if [ -z "$comp" ]; then
    app_line=$(printf '%s\n' "$win_dump" | grep -m1 'mFocusedApp=')
    comp=$(extract_comp "$app_line")
fi
case "$comp" in
    *FallbackHome*|'') ;;
    */*)
        emit_fg_app "${comp%%/*}"
        ;;
esac

# Event-driven foreground package and IME focus tracking (zero periodic dumpsys polling).
logcat -b events -T 1 -v brief input_focus:I '*:S' 2>/dev/null | while IFS= read -r line; do
    case "$line" in
        *"Focus entering "*)
            rest="${line#*Focus entering }"
            rest="${rest#* }"
            case "$rest" in
                *InputMethod*)
                    emit_ime 1
                    ;;
                "Splash Screen "*)
                    emit_ime 0
                    tok="${rest#Splash Screen }"
                    tok="${tok%% *}"
                    emit_fg_app "$tok"
                    ;;
                *)
                    emit_ime 0
                    comp="${rest%% *}"
                    case "$comp" in
                        *FallbackHome*) continue ;;
                        */*)
                            tok="${comp%%/*}"
                            emit_fg_app "$tok"
                            ;;
                    esac
                    ;;
            esac
            ;;
        *"Focus leaving "*"InputMethod"*)
            emit_ime 0
            ;;
    esac
done
"#;

pub const TANGORPRO_FINGERPRINT: &str =
    "google/tangorpro/tangorpro:13/TQ3A.230901.001.C1/10546950:user/release-keys";
const TANGORPRO_DESCRIPTION: &str =
    "tangorpro-user 13 TQ3A.230901.001.C1 10546950 release-keys";

/// Hardened non-root, non-QEMU identity, storage, and build properties for `device.prop`.
pub const HARDENED_DEVICE_PROPS: [(&str, &str); 33] = [
    ("ro.product.bliss.device", "tangorpro"),
    ("ro.product.bliss.name", "tangorpro"),
    ("ro.product.bliss.brand", "google"),
    ("ro.product.bliss.manufacturer", "Google"),
    ("ro.product.bliss.model", "Pixel Tablet"),
    ("ro.product.board", "tangorpro"),
    ("ro.product.brand", "google"),
    ("ro.product.device", "tangorpro"),
    ("ro.product.manufacturer", "Google"),
    ("ro.product.model", "Pixel Tablet"),
    ("ro.product.name", "tangorpro"),
    ("ro.build.type", "user"),
    ("ro.build.tags", "release-keys"),
    ("ro.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.bootimage.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.odm.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.product.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.system.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.system_ext.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.vendor.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.vendor_dlkm.build.fingerprint", TANGORPRO_FINGERPRINT),
    ("ro.build.description", TANGORPRO_DESCRIPTION),
    ("ro.build.flavor", "tangorpro-user"),
    ("ro.bliss.fingerprint", TANGORPRO_FINGERPRINT),
    ("external_storage.sdcardfs.enabled", "0"),
    ("external_storage.projid.enabled", "0"),
    ("external_storage.casefold.enabled", "0"),
    ("ro.sys.sdcardfs", "false"),
    ("persist.sys.sdcardfs", "force_off"),
    ("persist.sys.fuse", "true"),
    ("ro.debuggable", "0"),
    ("ro.secure", "1"),
    ("service.adb.root", "0"),
];

/// Generates `/gki-mods/qp_profile_apply.sh` from `DeviceProfileCatalog` (single source of truth).
pub fn generate_profile_apply_script() -> String {
    profile_script(33)
}

fn profile_script(api: u32) -> String {
    let presets = DeviceProfileCatalog::presets_for(api);
    let mut s = String::new();
    s.push_str("#!/bin/sh\n");
    s.push_str(&format!("QP_PROFILE=\"{}\"\n", presets[0].id));
    s.push_str("QP_CARRIER=\"310260\"\n");
    s.push_str("QP_SERIAL=\"R5CW10QP9X2A\"\n");
    s.push_str("QP_CUSTOM_MFR=\"\"\n");
    s.push_str("QP_CUSTOM_BRAND=\"\"\n");
    s.push_str("QP_CUSTOM_MODEL=\"\"\n");
    s.push_str("QP_DPI=\"\"\n");
    s.push_str("QP_TARGET_FPS=\"240\"\n");
    s.push_str("for _tok in $(cat /proc/cmdline 2>/dev/null); do\n");
    s.push_str("    case \"$_tok\" in\n");
    s.push_str("        QP_PROFILE=*) QP_PROFILE=\"${_tok#QP_PROFILE=}\" ;;\n");
    s.push_str("        QP_CARRIER=*) QP_CARRIER=\"${_tok#QP_CARRIER=}\" ;;\n");
    s.push_str("        QP_SERIAL=*) QP_SERIAL=\"${_tok#QP_SERIAL=}\" ;;\n");
    s.push_str("        QP_CUSTOM_MFR=*) QP_CUSTOM_MFR=\"${_tok#QP_CUSTOM_MFR=}\" ;;\n");
    s.push_str("        QP_CUSTOM_BRAND=*) QP_CUSTOM_BRAND=\"${_tok#QP_CUSTOM_BRAND=}\" ;;\n");
    s.push_str("        QP_CUSTOM_MODEL=*) QP_CUSTOM_MODEL=\"${_tok#QP_CUSTOM_MODEL=}\" ;;\n");
    s.push_str("        DPI=*) QP_DPI=\"${_tok#DPI=}\" ;;\n");
    s.push_str("        QP_TARGET_FPS=*) QP_TARGET_FPS=\"${_tok#QP_TARGET_FPS=}\" ;;\n");
    s.push_str("    esac\n");
    s.push_str("done\n");
    s.push_str("case \"$QP_TARGET_FPS\" in ''|*[!0-9]*) QP_TARGET_FPS=240 ;; esac\n");
    s.push_str("QP_VSYNC_OFFSET_NS=\"500000\"\n");
    s.push_str("if [ \"$QP_TARGET_FPS\" -gt 240 ]; then\n");
    s.push_str("    QP_VSYNC_OFFSET_NS=\"100000\"\n");
    s.push_str("fi\n\n");

    s.push_str("case \"$QP_PROFILE\" in\n");
    for (idx, p) in presets
        .iter()
        .enumerate()
        .skip(1)
        .chain(presets.iter().enumerate().take(1))
    {
        let pattern = if idx == 0 {
            format!("{}|*)", p.id)
        } else {
            format!("{})", p.id)
        };
        s.push_str(&format!("    {pattern}\n"));
        s.push_str(&format!("        P_ANDROID_VER=\"{}\"\n", sh_dq_escape(p.android_version)));
        s.push_str(&format!("        P_MFR=\"{}\"\n", sh_dq_escape(p.manufacturer)));
        s.push_str(&format!("        P_BRAND=\"{}\"\n", sh_dq_escape(p.brand)));
        s.push_str(&format!("        P_MODEL=\"{}\"\n", sh_dq_escape(p.model)));
        s.push_str(&format!("        P_DEVICE=\"{}\"\n", sh_dq_escape(p.device)));
        s.push_str(&format!("        P_NAME=\"{}\"\n", sh_dq_escape(p.product_name)));
        s.push_str(&format!("        P_BOARD=\"{}\"\n", sh_dq_escape(p.board)));
        s.push_str(&format!("        P_CHIP=\"{}\"\n", sh_dq_escape(p.chipname)));
        s.push_str(&format!("        P_SOC_MFR=\"{}\"\n", sh_dq_escape(p.soc_manufacturer)));
        s.push_str(&format!("        P_SOC_MODEL=\"{}\"\n", sh_dq_escape(p.soc_model)));
        s.push_str(&format!("        P_CPU_HW=\"{}\"\n", sh_dq_escape(p.cpuinfo_hardware)));
        s.push_str(&format!("        P_CPU_CORES=\"{}\"\n", p.cpu_cores));
        s.push_str(&format!("        P_CPU_MAX_KHZ=\"{}\"\n", p.cpu_max_mhz * 1000));
        s.push_str(&format!("        P_RAM_MB=\"{}\"\n", p.ram_mb));
        s.push_str(&format!("        P_RAM_KB=\"{}\"\n", p.ram_mb * 1024));
        s.push_str(&format!("        P_DPI=\"{}\"\n", p.default_dpi));
        s.push_str(&format!("        P_GL_VENDOR=\"{}\"\n", sh_dq_escape(p.gl_vendor)));
        s.push_str(&format!("        P_GL_RENDERER=\"{}\"\n", sh_dq_escape(p.gl_renderer)));
        s.push_str(&format!("        P_GL_VERSION=\"{}\"\n", sh_dq_escape(p.gl_version)));
        s.push_str(&format!("        P_VK_VENDOR_ID=\"0x{:04x}\"\n", p.vk_vendor_id));
        s.push_str(&format!("        P_VK_DEVICE_ID=\"0x{:08x}\"\n", p.vk_device_id));
        s.push_str(&format!("        P_BUILD_ID=\"{}\"\n", sh_dq_escape(p.build_id)));
        s.push_str(&format!("        P_DISPLAY_ID=\"{}\"\n", sh_dq_escape(p.display_id)));
        s.push_str(&format!("        P_INCR=\"{}\"\n", sh_dq_escape(p.incremental)));
        s.push_str(&format!("        P_FLAVOR=\"{}\"\n", sh_dq_escape(p.flavor)));
        s.push_str(&format!("        P_PATCH=\"{}\"\n", sh_dq_escape(p.security_patch)));
        s.push_str(&format!("        P_FP=\"{}\"\n", sh_dq_escape(p.fingerprint)));
        s.push_str(&format!("        P_DESC=\"{}\"\n", sh_dq_escape(p.description)));
        s.push_str(&format!("        P_CHARS=\"{}\"\n", sh_dq_escape(p.characteristics)));
        s.push_str("        ;;\n");
    }
    s.push_str("esac\n\n");

    s.push_str("[ -n \"$QP_CUSTOM_MFR\" ] && P_MFR=\"$QP_CUSTOM_MFR\"\n");
    s.push_str("[ -n \"$QP_CUSTOM_BRAND\" ] && P_BRAND=\"$QP_CUSTOM_BRAND\"\n");
    s.push_str("[ -n \"$QP_CUSTOM_MODEL\" ] && P_MODEL=\"$QP_CUSTOM_MODEL\"\n");
    s.push_str("[ -n \"$QP_DPI\" ] && P_DPI=\"$QP_DPI\"\n\n");

    s.push_str("case \"$QP_CARRIER\" in\n");
    for (idx, c) in DeviceProfileCatalog::CARRIERS
        .iter()
        .enumerate()
        .skip(1)
        .chain(DeviceProfileCatalog::CARRIERS.iter().enumerate().take(1))
    {
        let pattern = if idx == 0 {
            format!("{}|*)", c.code)
        } else {
            format!("{})", c.code)
        };
        s.push_str(&format!("    {pattern}\n"));
        s.push_str(&format!("        C_ALPHA=\"{}\"\n", sh_dq_escape(c.alpha)));
        s.push_str(&format!("        C_NUM=\"{}\"\n", sh_dq_escape(c.code)));
        s.push_str(&format!("        C_ISO=\"{}\"\n", sh_dq_escape(c.iso_country)));
        s.push_str("        ;;\n");
    }
    s.push_str("esac\n\n");

    s.push_str(&format!(
        "P_LOCALE=\"{}\"\nP_LANG=\"en\"\nP_REGION=\"{}\"\nP_TZ=\"{}\"\n\n",
        sh_dq_escape(DEFAULT_LOCALE_TAG),
        sh_dq_escape(DEFAULT_COUNTRY_CODE),
        sh_dq_escape(DEFAULT_TIMEZONE),
    ));

    if api == 37 {
        s.push_str("P_CPU_CORES=$(grep -c '^processor' /proc/cpuinfo)\n");
        append_gpu_profile(&mut s);
        append_cpuinfo(&mut s);
        return s;
    }

    s.push_str("VK_HAL=\"virtio\"\n");
    s.push_str("if [ -f /tmp/qp_vhw64/vulkan.adreno.so ]; then VK_HAL=\"adreno\"; fi\n");
    s.push_str("QP_DEX2OAT_THREADS=$(grep -c '^processor' /proc/cpuinfo 2>/dev/null || echo 4)\n");
    s.push_str("case \"$QP_DEX2OAT_THREADS\" in ''|*[!0-9]*) QP_DEX2OAT_THREADS=4 ;; esac\n");
    s.push_str("QP_DEX2OAT_THREADS=$((QP_DEX2OAT_THREADS - 1))\n");
    s.push_str("[ \"$QP_DEX2OAT_THREADS\" -lt 2 ] && QP_DEX2OAT_THREADS=2\n");
    s.push_str("[ \"$QP_DEX2OAT_THREADS\" -gt 6 ] && QP_DEX2OAT_THREADS=6\n");
    s.push_str("QP_REAL_RAM_KB=$(busybox awk '/^MemTotal:/{print $2; exit}' /proc/meminfo 2>/dev/null || echo 0)\n");
    s.push_str("case \"$QP_REAL_RAM_KB\" in ''|*[!0-9]*) QP_REAL_RAM_KB=0 ;; esac\n");
    // Cap heapsize at 512m: ART's low-4GB RegionSpace mmaps 2 * heapsize (1024 MB);
    // 768m (1536 MB) fails anonymous mmap with ENOMEM in zygote64 on x86_64.
    s.push_str("if [ \"$QP_REAL_RAM_KB\" -ge 3670016 ]; then\n");
    s.push_str("    QP_HEAP_GROWTH=\"384m\"\n");
    s.push_str("    QP_HEAP_SIZE=\"512m\"\n");
    s.push_str("else\n");
    s.push_str("    QP_HEAP_GROWTH=\"256m\"\n");
    s.push_str("    QP_HEAP_SIZE=\"512m\"\n");
    s.push_str("fi\n\n");

    s.push_str("cat <<QP_PROP_EOF > /tmp/device.prop\n");
    for prefix in [
        "ro.product.",
        "ro.product.system.",
        "ro.product.system_ext.",
        "ro.product.odm.",
        "ro.product.product.",
        "ro.product.bliss.",
    ] {
        s.push_str(&format!("{prefix}manufacturer=$P_MFR\n"));
        s.push_str(&format!("{prefix}brand=$P_BRAND\n"));
        s.push_str(&format!("{prefix}model=$P_MODEL\n"));
        s.push_str(&format!("{prefix}device=$P_DEVICE\n"));
        s.push_str(&format!("{prefix}name=$P_NAME\n"));
    }
    s.push_str("ro.product.board=$P_BOARD\n");
    s.push_str("ro.board.platform=$P_BOARD\n");
    s.push_str("ro.hardware.chipname=$P_CHIP\n");
    s.push_str("ro.soc.manufacturer=$P_SOC_MFR\n");
    s.push_str("ro.soc.model=$P_SOC_MODEL\n");
    s.push_str("ro.bliss.cpuname=$P_CPU_HW\n");
    s.push_str("ro.opengles.version=196610\n");
    s.push_str("ro.sf.lcd_density=$P_DPI\n");
    s.push_str("ro.build.id=$P_BUILD_ID\n");
    s.push_str("ro.build.display.id=$P_DISPLAY_ID\n");
    s.push_str("ro.build.version.incremental=$P_INCR\n");
    s.push_str("ro.build.version.security_patch=$P_PATCH\n");
    s.push_str("ro.vendor.build.security_patch=$P_PATCH\n");
    s.push_str("ro.build.type=user\n");
    s.push_str("ro.build.tags=release-keys\n");
    s.push_str("ro.build.user=android-build\n");
    s.push_str("ro.build.host=android-build\n");
    s.push_str("ro.build.flavor=$P_FLAVOR\n");
    s.push_str("ro.build.description=$P_DESC\n");
    s.push_str("ro.build.characteristics=$P_CHARS\n");
    for fp_key in [
        "ro.build.fingerprint",
        "ro.bootimage.build.fingerprint",
        "ro.odm.build.fingerprint",
        "ro.product.build.fingerprint",
        "ro.system.build.fingerprint",
        "ro.system_ext.build.fingerprint",
        "ro.vendor.build.fingerprint",
        "ro.vendor_dlkm.build.fingerprint",
        "ro.bliss.fingerprint",
    ] {
        s.push_str(&format!("{fp_key}=$P_FP\n"));
    }
    s.push_str("gsm.operator.alpha=$C_ALPHA\n");
    s.push_str("gsm.operator.numeric=$C_NUM\n");
    s.push_str("gsm.operator.iso-country=$C_ISO\n");
    s.push_str("gsm.sim.operator.alpha=$C_ALPHA\n");
    s.push_str("gsm.sim.operator.numeric=$C_NUM\n");
    s.push_str("gsm.sim.operator.iso-country=$C_ISO\n");
    s.push_str("gsm.sim.state=READY\n");
    s.push_str("gsm.network.type=LTE\n");
    s.push_str("ro.telephony.default_network=26\n");
    s.push_str("ro.product.locale=$P_LOCALE\n");
    s.push_str("ro.product.locale.language=$P_LANG\n");
    s.push_str("ro.product.locale.region=$P_REGION\n");
    s.push_str("persist.sys.locale=$P_LOCALE\n");
    s.push_str("persist.sys.country=$P_REGION\n");
    s.push_str("persist.sys.timezone=$P_TZ\n");
    s.push_str("ro.csc.country_code=$P_REGION\n");
    s.push_str("ro.csc.countryiso_code=$P_REGION\n");
    s.push_str("external_storage.sdcardfs.enabled=0\n");
    s.push_str("external_storage.projid.enabled=0\n");
    s.push_str("external_storage.casefold.enabled=0\n");
    s.push_str("ro.sys.sdcardfs=false\n");
    s.push_str("persist.sys.sdcardfs=force_off\n");
    s.push_str("persist.sys.fuse=true\n");
    s.push_str("ro.debuggable=0\n");
    s.push_str("ro.secure=1\n");
    s.push_str("service.adb.root=0\n");
    s.push_str("ro.kernel.qemu=0\n");
    s.push_str("ro.boot.qemu=0\n");
    s.push_str("ro.serialno=$QP_SERIAL\n");
    s.push_str("ro.boot.serialno=$QP_SERIAL\n");
    s.push_str("ro.boot.verifiedbootstate=green\n");
    s.push_str("ro.boot.flash.locked=1\n");
    s.push_str("ro.boot.vbmeta.device_state=locked\n");
    s.push_str("ro.hardware.hwcomposer=drm_minigbm\n");
    s.push_str("ro.hardware.gralloc=minigbm_gbm_mesa\n");
    s.push_str("ro.hardware.vulkan=$VK_HAL\n");
    s.push_str("ro.hardware.egl=mesa\n");
    s.push_str("ro.surface_flinger.use_content_detection_for_refresh_rate=false\n");
    s.push_str("ro.surface_flinger.set_idle_timer_ms=0\n");
    s.push_str("ro.surface_flinger.set_touch_timer_ms=0\n");
    s.push_str("ro.surface_flinger.set_display_power_timer_ms=0\n");
    s.push_str("ro.surface_flinger.vsync_event_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("ro.surface_flinger.vsync_sf_event_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.use_phase_offsets_as_durations=0\n");
    s.push_str("debug.sf.early_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.early_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.early_gl_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.early_gl_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.high_fps_early_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.high_fps_early_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.high_fps_early_gl_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.high_fps_early_gl_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.high_fps_late_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("debug.sf.high_fps_late_sf_phase_offset_ns=$QP_VSYNC_OFFSET_NS\n");
    s.push_str("ro.surface_flinger.max_frame_buffer_acquired_buffers=3\n");
    s.push_str("ro.surface_flinger.force_hwc_copy_for_virtual_displays=false\n");
    s.push_str("debug.sf.latch_unsignaled=1\n");
    s.push_str("debug.sf.auto_latch_unsignaled=true\n");
    s.push_str("debug.sf.disable_backpressure=1\n");
    s.push_str("debug.sf.enable_gl_backpressure=0\n");
    s.push_str("debug.sf.predict_hwc_composition_strategy=0\n");
    s.push_str("ro.input.resampling=0\n");
    s.push_str("persist.sys.sf.native_mode=1\n");
    s.push_str("ro.sf.disable_blurs=1\n");
    s.push_str("ro.surface_flinger.enable_frame_rate_override=false\n");
    s.push_str("dalvik.vm.usejitprofiles=true\n");
    s.push_str("dalvik.vm.heapstartsize=16m\n");
    s.push_str("dalvik.vm.heapgrowthlimit=$QP_HEAP_GROWTH\n");
    s.push_str("dalvik.vm.heapsize=$QP_HEAP_SIZE\n");
    s.push_str("dalvik.vm.heapminfree=8m\n");
    s.push_str("dalvik.vm.heapmaxfree=32m\n");
    s.push_str("dalvik.vm.heaptargetutilization=0.75\n");
    s.push_str("dalvik.vm.image-dex2oat-filter=speed\n");
    s.push_str("dalvik.vm.dex2oat64.enabled=true\n");
    s.push_str("dalvik.vm.dex2oat-threads=$QP_DEX2OAT_THREADS\n");
    s.push_str("pm.dexopt.install=speed-profile\n");
    s.push_str("pm.dexopt.bg-dexopt=speed-profile\n");
    s.push_str("ro.lmk.use_psi=true\n");
    s.push_str("ro.lmk.psi_partial_stall_ms=70\n");
    s.push_str("ro.lmk.psi_complete_stall_ms=700\n");
    s.push_str("ro.lmk.kill_heaviest_task=true\n");
    s.push_str("QP_PROP_EOF\n\n");

    append_gpu_profile(&mut s);
    append_cpuinfo(&mut s);

    let bp_targets = HARDENED_BUILD_PROP_TARGETS.join(" ");
    s.push_str(&format!(
        "for bp in {bp_targets}; do\n\
\tif [ -f \"$bp\" ]; then\n\
\t\ttmpbp=\"/tmp/bp_$(echo \"$bp\" | busybox tr / _)\"\n\
\t\tbusybox sed \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.fingerprint\\)=.*|\\1=$P_FP|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.id\\)=.*|\\1=$P_BUILD_ID|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.display\\.id\\)=.*|\\1=$P_DISPLAY_ID|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.version\\.incremental\\)=.*|\\1=$P_INCR|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.version\\.security_patch\\)=.*|\\1=$P_PATCH|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.type\\)=.*|\\1=user|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.tags\\)=.*|\\1=release-keys|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.description\\)=.*|\\1=$P_DESC|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.[a-z0-9_.]*build\\.characteristics\\)=.*|\\1=$P_CHARS|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.debuggable\\)=.*|\\1=0|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.secure\\)=.*|\\1=1|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.build\\.flavor\\)=.*|\\1=$P_FLAVOR|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.product\\.[a-z0-9_.]*brand\\)=.*|\\1=$P_BRAND|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.product\\.[a-z0-9_.]*manufacturer\\)=.*|\\1=$P_MFR|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.product\\.[a-z0-9_.]*model\\)=.*|\\1=$P_MODEL|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.product\\.[a-z0-9_.]*device\\)=.*|\\1=$P_DEVICE|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.product\\.[a-z0-9_.]*name\\)=.*|\\1=$P_NAME|\" \\\n\
\t\t\t-e \"s|^\\(ro\\.hardware\\.vulkan\\)=.*|\\1=$VK_HAL|\" \\\n\
\t\t\t-e \"/[Qq][Ee][Mm][Uu]/d\" \\\n\
\t\t\t-e \"/[Vv][Ii][Rr][Tt][Ii][Oo]/d\" \\\n\
\t\t\t\"$bp\" > \"$tmpbp\"\n\
\t\tif grep -q \"QP_BRIDGE=teto\" /proc/cmdline && [ -s \"$tmpbp\" ]; then\n\
\t\t\tbusybox sed -i \\\n\
\t\t\t\t-e 's|^\\(ro\\.dalvik\\.vm\\.native\\.bridge\\)=.*|\\1=libqp_bridge.so|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.dalvik\\.vm\\.isa\\.arm\\)=.*|\\1=x86|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.dalvik\\.vm\\.isa\\.arm64\\)=.*|\\1=x86_64|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.vendor\\.enable\\.native\\.bridge\\.exec\\)=.*|\\1=0|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.vendor\\.enable\\.native\\.bridge\\.exec64\\)=.*|\\1=0|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.enable\\.native\\.bridge\\.exec\\)=.*|\\1=0|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.enable\\.native\\.bridge\\.exec64\\)=.*|\\1=0|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.[a-z0-9_.]*product\\.cpu\\.abilist\\)=.*|\\1=x86_64,arm64-v8a,x86,armeabi-v7a,armeabi|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.[a-z0-9_.]*product\\.cpu\\.abilist32\\)=.*|\\1=x86,armeabi-v7a,armeabi|' \\\n\
\t\t\t\t-e 's|^\\(ro\\.[a-z0-9_.]*product\\.cpu\\.abilist64\\)=.*|\\1=x86_64,arm64-v8a|' \\\n\
\t\t\t\t\"$tmpbp\"\n\
\t\tfi\n\
\t\tif [ -s \"$tmpbp\" ]; then\n\
\t\t\tbusybox chmod 0644 \"$tmpbp\"\n\
\t\t\tif ! grep -q \" /android/$bp \" /proc/mounts; then\n\
\t\t\t\tmount --bind \"$tmpbp\" \"$bp\"\n\
\t\t\tfi\n\
\t\telse\n\
\t\t\techo \"[gki61] WARN empty patched $bp, skipping\"\n\
\t\tfi\n\
\tfi\n\
done\n"
    ));

    s.push_str(
        r#"# Verified D1 subset for system/build.prop; product/type/tags/debuggable/secure come safely
# from /vendor/etc/device.prop without stalling Android init/boot.
if [ -f system/build.prop ] && ! grep -q " /android/system/build.prop " /proc/mounts; then
	tmpnb="/tmp/bp_system_build.prop"
	busybox sed \
		-e "s|^\(ro\.[a-z0-9_.]*build\.fingerprint\)=.*|\1=$P_FP|" \
		-e "s|^\(ro\.build\.id\)=.*|\1=$P_BUILD_ID|" \
		-e "s|^\(ro\.build\.display\.id\)=.*|\1=$P_DISPLAY_ID|" \
		-e "s|^\(ro\.build\.version\.incremental\)=.*|\1=$P_INCR|" \
		-e "s|^\(ro\.build\.version\.security_patch\)=.*|\1=$P_PATCH|" \
		-e "s|^\(ro\.build\.description\)=.*|\1=$P_DESC|" \
		-e "s|^\(ro\.build\.flavor\)=.*|\1=$P_FLAVOR|" \
		-e "s|^\(ro\.bliss\.device\)=.*|\1=$P_DEVICE|" \
		-e "s|^\(ro\.bliss\.codename\)=.*|\1=$P_BOARD|" \
		-e "s|^\(ro\.bliss\.version\)=.*|\1=$P_ANDROID_VER|" \
		-e "s|^\(ro\.bliss\.build\.status\)=.*|\1=release-keys|" \
		-e "s|^\(ro\.bliss\.changelog\.version\)=.*|\1=$P_BUILD_ID|" \
		-e "s|^\(ro\.bliss\.fingerprint\)=.*|\1=$P_FP|" \
		-e "s|^\(ro\.bliss\.build\)=.*|\1=$P_DISPLAY_ID|" \
		-e "s|^\(ro\.hardware\.vulkan\)=.*|\1=$VK_HAL|" \
		-e "s|^\(dalvik\.vm\.heapgrowthlimit\)=.*|\1=$QP_HEAP_GROWTH|" \
		-e "s|^\(dalvik\.vm\.heapsize\)=.*|\1=$QP_HEAP_SIZE|" \
		system/build.prop > "$tmpnb"
	if grep -q "QP_BRIDGE=teto" /proc/cmdline && [ -s "$tmpnb" ]; then
		busybox sed -i \
			-e 's|^ro\.dalvik\.vm\.native\.bridge=.*|ro.dalvik.vm.native.bridge=libqp_bridge.so|' \
			-e 's|^ro\.dalvik\.vm\.isa\.arm=.*|ro.dalvik.vm.isa.arm=x86|' \
			-e 's|^ro\.dalvik\.vm\.isa\.arm64=.*|ro.dalvik.vm.isa.arm64=x86_64|' \
			-e 's|^ro\.vendor\.enable\.native\.bridge\.exec=.*|ro.vendor.enable.native.bridge.exec=0|' \
			-e 's|^ro\.vendor\.enable\.native\.bridge\.exec64=.*|ro.vendor.enable.native.bridge.exec64=0|' \
			-e 's|^ro\.enable\.native\.bridge\.exec=.*|ro.enable.native.bridge.exec=0|' \
			-e 's|^ro\.enable\.native\.bridge\.exec64=.*|ro.enable.native.bridge.exec64=0|' \
			-e 's|^\(ro\.[a-z0-9_.]*product\.cpu\.abilist\)=.*|\1=x86_64,arm64-v8a,x86,armeabi-v7a,armeabi|' \
			-e 's|^\(ro\.[a-z0-9_.]*product\.cpu\.abilist32\)=.*|\1=x86,armeabi-v7a,armeabi|' \
			-e 's|^\(ro\.[a-z0-9_.]*product\.cpu\.abilist64\)=.*|\1=x86_64,arm64-v8a|' \
			"$tmpnb"
	fi
	if [ -s "$tmpnb" ]; then
		busybox chmod 0644 "$tmpnb"
		mount --bind "$tmpnb" system/build.prop
		echo "[gki61] patched system/build.prop for profile $QP_PROFILE"
	fi
fi

# Only patch safe non-ro.product.vendor.* keys in system/vendor/build.prop so surfaceflinger stays healthy.
# Keep ro.board.platform untouched for BlissOS HAL lookup.
if [ -f system/vendor/build.prop ] && ! grep -q " /android/system/vendor/build.prop " /proc/mounts; then
	tmpvb="/tmp/bp_vendor_build.prop"
	busybox sed \
		-e "s|^\(ro\.vendor\.build\.fingerprint\)=.*|\1=$P_FP|" \
		-e "s|^\(ro\.vendor\.build\.security_patch\)=.*|\1=$P_PATCH|" \
		-e "s|^\(ro\.product\.board\)=.*|\1=$P_BOARD|" \
		-e "s|^\(ro\.hardware\.vulkan\)=.*|\1=$VK_HAL|" \
		-e "s|^\(dalvik\.vm\.heapgrowthlimit\)=.*|\1=$QP_HEAP_GROWTH|" \
		-e "s|^\(dalvik\.vm\.heapsize\)=.*|\1=$QP_HEAP_SIZE|" \
		-e "/[Qq][Ee][Mm][Uu]/d" \
		-e "/[Vv][Ii][Rr][Tt][Ii][Oo]/d" \
		system/vendor/build.prop > "$tmpvb"
	if grep -q "QP_BRIDGE=teto" /proc/cmdline && [ -s "$tmpvb" ]; then
		busybox sed -i \
			-e 's|^ro\.dalvik\.vm\.native\.bridge=.*|ro.dalvik.vm.native.bridge=libqp_bridge.so|' \
			-e 's|^ro\.dalvik\.vm\.isa\.arm=.*|ro.dalvik.vm.isa.arm=x86|' \
			-e 's|^ro\.dalvik\.vm\.isa\.arm64=.*|ro.dalvik.vm.isa.arm64=x86_64|' \
			-e 's|^ro\.vendor\.enable\.native\.bridge\.exec=.*|ro.vendor.enable.native.bridge.exec=0|' \
			-e 's|^ro\.vendor\.enable\.native\.bridge\.exec64=.*|ro.vendor.enable.native.bridge.exec64=0|' \
			-e 's|^ro\.enable\.native\.bridge\.exec=.*|ro.enable.native.bridge.exec=0|' \
			-e 's|^ro\.enable\.native\.bridge\.exec64=.*|ro.enable.native.bridge.exec64=0|' \
			-e 's|^\(ro\.[a-z0-9_.]*product\.cpu\.abilist\)=.*|\1=x86_64,arm64-v8a,x86,armeabi-v7a,armeabi|' \
			-e 's|^\(ro\.[a-z0-9_.]*product\.cpu\.abilist32\)=.*|\1=x86,armeabi-v7a,armeabi|' \
			-e 's|^\(ro\.[a-z0-9_.]*product\.cpu\.abilist64\)=.*|\1=x86_64,arm64-v8a|' \
			"$tmpvb"
	fi
	if [ -s "$tmpvb" ]; then
		busybox chmod 0644 "$tmpvb"
		mount --bind "$tmpvb" system/vendor/build.prop
		echo "[gki61] patched safe keys in system/vendor/build.prop"
	fi
fi
"#,
    );
    s
}

fn append_gpu_profile(s: &mut String) {
    s.push_str("cat <<QP_GPU_EOF > /tmp/qp_gpu_profile.conf\n");
    s.push_str("GL_VENDOR=$P_GL_VENDOR\n");
    s.push_str("GL_RENDERER=$P_GL_RENDERER\n");
    s.push_str("GL_VERSION=$P_GL_VERSION\n");
    s.push_str("VK_DEVICE_NAME=$P_GL_RENDERER\n");
    s.push_str("VK_VENDOR_ID=$P_VK_VENDOR_ID\n");
    s.push_str("VK_DEVICE_ID=$P_VK_DEVICE_ID\n");
    s.push_str("SOC_MODEL=$P_SOC_MODEL\n");
    s.push_str("CPUINFO_HARDWARE=$P_CPU_HW\n");
    s.push_str("CPU_CORES=$P_CPU_CORES\n");
    s.push_str("CPU_MAX_KHZ=$P_CPU_MAX_KHZ\n");
    s.push_str("RAM_MB=$P_RAM_MB\n");
    s.push_str("RAM_KB=$P_RAM_KB\n");
    s.push_str("TIMEZONE=$P_TZ\n");
    s.push_str("CARRIER_ALPHA=$C_ALPHA\n");
    s.push_str("CARRIER_NUMERIC=$C_NUM\n");
    s.push_str("CARRIER_ISO=$C_ISO\n");
    s.push_str("SERIAL=$QP_SERIAL\n");
    s.push_str("MODEL=$P_MODEL\n");
    s.push_str("QP_GPU_EOF\n");
    s.push_str("busybox chmod 0644 /tmp/qp_gpu_profile.conf\n");
    s.push_str("if [ -d /tmp/qp_vhw64 ]; then busybox cp -f /tmp/qp_gpu_profile.conf /tmp/qp_vhw64/.vk_profile.conf && busybox chmod 0644 /tmp/qp_vhw64/.vk_profile.conf; fi\n");
    s.push_str("if [ -d /tmp/qp_vhw32 ]; then busybox cp -f /tmp/qp_gpu_profile.conf /tmp/qp_vhw32/.vk_profile.conf && busybox chmod 0644 /tmp/qp_vhw32/.vk_profile.conf; fi\n\n");
}

fn append_cpuinfo(s: &mut String) {
    s.push_str(
        r#"IS_KALAMA=0
case "$P_SOC_MODEL:$P_CPU_HW" in
    *8550*|*KALAMA*|*kalama*) IS_KALAMA=1 ;;
esac
: > /tmp/qp_cpuinfo.txt
_ci=0
while [ "$_ci" -lt "$P_CPU_CORES" ]; do
    if [ "$IS_KALAMA" = "1" ]; then
        case "$_ci" in
            0|1|2) _var="0x1"; _part="0xd46"; _rev="0" ;;
            3|4) _var="0x1"; _part="0xd47"; _rev="0" ;;
            5|6) _var="0x1"; _part="0xd4d"; _rev="0" ;;
            *) _var="0x1"; _part="0xd4e"; _rev="0" ;;
        esac
    else
        case "$_ci" in
            0|1|2|3) _var="0x2"; _part="0xd05"; _rev="0" ;;
            4|5|6) _var="0x1"; _part="0xd41"; _rev="1" ;;
            *) _var="0x1"; _part="0xd44"; _rev="0" ;;
        esac
    fi
    printf "processor\t: %d\nBogoMIPS\t: 38.40\nFeatures\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm lrcpc dcpop asimddp\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: %s\nCPU part\t: %s\nCPU revision\t: %s\n\n" \
        "$_ci" "$_var" "$_part" "$_rev" >> /tmp/qp_cpuinfo.txt
    _ci=$((_ci + 1))
done
printf "Hardware\t: %s\n" "$P_CPU_HW" >> /tmp/qp_cpuinfo.txt
busybox chmod 0444 /tmp/qp_cpuinfo.txt
for _cf in system/etc/cpuinfo.arm64.txt system/etc/cpuinfo.arm.txt; do
    if [ -f "$_cf" ] && ! grep -q " /android/$_cf " /proc/mounts; then
        mount --bind /tmp/qp_cpuinfo.txt "$_cf" 2>/dev/null || true
    fi
done

"#,
    );
}

fn sh_dq_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// `build.prop` overlays rewritten via `busybox sed` + bind-mount.
/// Explicitly excludes `system/vendor/build.prop`: rewriting it triggers a `surfaceflinger` SIGABRT loop.
const HARDENED_BUILD_PROP_TARGETS: [&str; 4] = [
    "system/product/etc/build.prop",
    "system/vendor/odm/etc/build.prop",
    "system/system_ext/etc/build.prop",
    "system/vendor/vendor_dlkm/etc/build.prop",
];

// Decimal offsets match verified Wave 2B BlissOS 16.9.7 / Mesa 24.0.8 binaries:
// - libinputreader.so:  0x49867 = 301159 (bypass VT7 check on non-VT GKI 6.1.182)
// - vulkan.virtio64.so: 0xd2ffd = 864253 (bypass mandatory CROSS_DEVICE check)
// - vulkan.virtio32.so: 0xb0f21 = 724769 (bypass mandatory CROSS_DEVICE check)
const GUARDED_NOP6_PATCHES: [(&str, &str, u64, &str); 3] = [
    (
        "/android/system/lib64/libinputreader.so",
        "/tmp/libinputreader.novt.so",
        0x49867,
        "0f859bfcffff",
    ),
    (
        "/android/system/vendor/lib64/hw/vulkan.virtio.so",
        "/tmp/vulkan.virtio64.nocross.so",
        0xd2ffd,
        "0f84bc010000",
    ),
    (
        "/android/system/vendor/lib/hw/vulkan.virtio.so",
        "/tmp/vulkan.virtio32.nocross.so",
        0xb0f21,
        "0f84f8010000",
    ),
];

/// Shell helper that verifies the exact 6-byte signature before patching a tmpfs copy with NOPs.
/// Uses octal `\220` (`0x90`) for POSIX `printf` portability and `0644` because initramfs runs
/// before SELinux policy load (and BlissOS initrd busybox omits `chcon`).
const QP_PATCH_SO_FN: &str = r#"qp_patch_so_nop6() {
	src="$1"
	dst="$2"
	off="$3"
	expected="$4"
	[ -f "$src" ] || return 0
	actual=$(busybox od -An -tx1 -j "$off" -N 6 "$src" 2>/dev/null | busybox tr -d ' \n\t')
	if [ "$actual" != "$expected" ]; then
		echo "[gki61] skip patch $src @$off (got=$actual want=$expected)"
		return 0
	fi
	if ! busybox cp -f "$src" "$dst"; then
		echo "[gki61] WARN cp failed for $src"
		return 0
	fi
	if ! busybox printf '\220\220\220\220\220\220' | busybox dd of="$dst" bs=1 seek="$off" count=6 conv=notrunc 2>/dev/null; then
		echo "[gki61] WARN dd failed for $dst"
		busybox rm -f "$dst"
		return 0
	fi
	verify=$(busybox od -An -tx1 -j "$off" -N 6 "$dst" 2>/dev/null | busybox tr -d ' \n\t')
	if [ "$verify" != "909090909090" ]; then
		echo "[gki61] WARN verify failed for $dst (got=$verify)"
		busybox rm -f "$dst"
		return 0
	fi
	# Match system library mode; initramfs runs prior to SELinux policy load and lacks chcon.
	busybox chmod 0644 "$dst"
	if ! grep -q " $src " /proc/mounts; then
		mount --bind "$dst" "$src" && echo "[gki61] patched and bound $src"
	fi
}
qp_patch_so_bytes4() {
	src="$1"
	dst="$2"
	guard_off="$3"
	expected="$4"
	patch_off="$5"
	octal_bytes="$6"
	want_hex="$7"
	[ -f "$src" ] || return 0
	actual=$(busybox od -An -tx1 -j "$guard_off" -N 5 "$src" 2>/dev/null | busybox tr -d ' \n\t')
	if [ "$actual" != "$expected" ]; then
		echo "[gki61] skip bytes4 patch $src @$guard_off (got=$actual want=$expected)"
		return 0
	fi
	if ! busybox cp -f "$src" "$dst"; then
		echo "[gki61] WARN cp failed for $src"
		return 0
	fi
	if ! busybox printf "$octal_bytes" | busybox dd of="$dst" bs=1 seek="$patch_off" count=4 conv=notrunc 2>/dev/null; then
		echo "[gki61] WARN dd failed for $dst"
		busybox rm -f "$dst"
		return 0
	fi
	verify=$(busybox od -An -tx1 -j "$guard_off" -N 5 "$dst" 2>/dev/null | busybox tr -d ' \n\t')
	if [ "$verify" != "$want_hex" ]; then
		echo "[gki61] WARN verify failed for $dst (got=$verify want=$want_hex)"
		busybox rm -f "$dst"
		return 0
	fi
	busybox chmod 0644 "$dst"
	if ! grep -q " $src " /proc/mounts; then
		mount --bind "$dst" "$src" && echo "[gki61] patched and bound $src"
	fi
}
qp_patch_exec_bytes11() {
	src="$1"
	dst="$2"
	off="$3"
	expected="$4"
	octal_bytes="$5"
	want_hex="$6"
	[ -f "$src" ] || return 0
	actual=$(busybox od -An -tx1 -j "$off" -N 11 "$src" 2>/dev/null | busybox tr -d ' \n\t')
	if [ "$actual" != "$expected" ]; then
		echo "[gki61] skip exec11 patch $src @$off (got=$actual want=$expected)"
		return 0
	fi
	if ! busybox cp -f "$src" "$dst"; then
		echo "[gki61] WARN cp failed for $src"
		return 0
	fi
	if ! busybox printf "$octal_bytes" | busybox dd of="$dst" bs=1 seek="$off" count=11 conv=notrunc 2>/dev/null; then
		echo "[gki61] WARN dd failed for $dst"
		busybox rm -f "$dst"
		return 0
	fi
	verify=$(busybox od -An -tx1 -j "$off" -N 11 "$dst" 2>/dev/null | busybox tr -d ' \n\t')
	if [ "$verify" != "$want_hex" ]; then
		echo "[gki61] WARN verify failed for $dst (got=$verify want=$want_hex)"
		busybox rm -f "$dst"
		return 0
	fi
	busybox chmod 0755 "$dst"
	if ! grep -q " $src " /proc/mounts; then
		mount --bind "$dst" "$src" && echo "[gki61] patched and bound $src"
	fi
}
"#;

/// Extension point for extra `device.prop` entries and vendor `.idc` input configs.
#[derive(Debug, Clone, Default)]
pub struct InitrdPatchConfig {
    pub extra_device_props: Vec<(String, String)>,
    /// Pairs of `(filename, contents)` injected into `system/vendor/usr/idc/` at boot.
    pub idc_files: Vec<(String, String)>,
}

/// Progress phases reported by the auto-provisioner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisionStage {
    VerifyingCache,
    Downloading,
    ExtractingIso,
    BuildingInitrd,
    BuildingBridge,
    BuildingGapps,
    Completed,
}

/// Live progress update passed to UI callbacks.
#[derive(Debug, Clone)]
pub struct ProvisionProgress {
    pub stage: ProvisionStage,
    pub artifact: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub fraction: f32,
}

/// Local paths to all verified and built runtime assets in `~/.cache/qemuplay/`.
#[derive(Debug, Clone)]
pub struct ProvisionedAssets {
    pub iso_path: PathBuf,
    pub kernel_bzimage: PathBuf,
    pub kernel_initramfs: PathBuf,
    pub system_efs: PathBuf,
    pub base_initrd: PathBuf,
    pub initrd_gki61: PathBuf,
    pub teto_overlay: PathBuf,
}

/// Computes the lowercase hex SHA-256 digest of `path`.
pub fn sha256_file(path: &Path) -> QemuResult<String> {
    let mut file = File::open(path).map_err(|err| QemuError::io_path(path, err))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|err| QemuError::io_path(path, err))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Returns `true` if `path` exists and its SHA-256 matches `expected_hex`.
pub fn verify_sha256(path: &Path, expected_hex: &str) -> QemuResult<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let actual = sha256_file(path)?;
    Ok(actual.eq_ignore_ascii_case(expected_hex.trim()))
}

/// Ensures `spec` is present in `dest_dir` with matching SHA-256, reusing cached files immediately.
pub fn ensure_artifact(
    dest_dir: &Path,
    spec: &ArtifactSpec,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<PathBuf> {
    fs::create_dir_all(dest_dir).map_err(|err| QemuError::io_path(dest_dir, err))?;
    let dest = dest_dir.join(spec.filename);

    on_progress(ProvisionProgress {
        stage: ProvisionStage::VerifyingCache,
        artifact: spec.filename.to_string(),
        downloaded_bytes: 0,
        total_bytes: Some(spec.size_bytes),
        fraction: 0.0,
    });

    if dest.is_file() {
        let meta = fs::metadata(&dest).map_err(|err| QemuError::io_path(&dest, err))?;
        if meta.len() == spec.size_bytes && verify_sha256(&dest, spec.sha256)? {
            on_progress(ProvisionProgress {
                stage: ProvisionStage::Completed,
                artifact: spec.filename.to_string(),
                downloaded_bytes: spec.size_bytes,
                total_bytes: Some(spec.size_bytes),
                fraction: 1.0,
            });
            return Ok(dest);
        }
        tracing::warn!(
            path = %dest.display(),
            expected_size = spec.size_bytes,
            actual_size = meta.len(),
            "cached artifact failed verification; re-downloading"
        );
    }

    let part_path = dest_dir.join(format!("{}.part", spec.filename));
    let download_result = (|| -> QemuResult<()> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("QemuPlay/0.1")
            .build()
            .map_err(|err| QemuError::DownloadFailed {
                artifact: spec.id.to_string(),
                url: spec.url.to_string(),
                detail: err.to_string(),
            })?;
        let mut resp = client.get(spec.url).send().map_err(|err| QemuError::DownloadFailed {
            artifact: spec.id.to_string(),
            url: spec.url.to_string(),
            detail: err.to_string(),
        })?;
        if !resp.status().is_success() {
            return Err(QemuError::DownloadFailed {
                artifact: spec.id.to_string(),
                url: spec.url.to_string(),
                detail: format!("HTTP {}", resp.status()),
            });
        }

        let total = resp.content_length().or(Some(spec.size_bytes));
        let mut out = File::create(&part_path).map_err(|err| QemuError::io_path(&part_path, err))?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let mut buf = vec![0u8; 128 * 1024];

        loop {
            let n = resp.read(&mut buf).map_err(|err| QemuError::DownloadFailed {
                artifact: spec.id.to_string(),
                url: spec.url.to_string(),
                detail: err.to_string(),
            })?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .map_err(|err| QemuError::io_path(&part_path, err))?;
            hasher.update(&buf[..n]);
            downloaded += n as u64;
            let fraction = total
                .filter(|&t| t > 0)
                .map(|t| (downloaded as f64 / t as f64).clamp(0.0, 1.0) as f32)
                .unwrap_or(0.0);
            on_progress(ProvisionProgress {
                stage: ProvisionStage::Downloading,
                artifact: spec.filename.to_string(),
                downloaded_bytes: downloaded,
                total_bytes: total,
                fraction,
            });
        }
        out.sync_all()
            .map_err(|err| QemuError::io_path(&part_path, err))?;
        drop(out);

        if downloaded != spec.size_bytes {
            return Err(QemuError::SizeMismatch {
                artifact: spec.id.to_string(),
                expected: spec.size_bytes,
                actual: downloaded,
            });
        }
        let actual_hash = hex::encode(hasher.finalize());
        if !actual_hash.eq_ignore_ascii_case(spec.sha256) {
            return Err(QemuError::ChecksumMismatch {
                artifact: spec.id.to_string(),
                expected: spec.sha256.to_string(),
                actual: actual_hash,
            });
        }

        fs::rename(&part_path, &dest).map_err(|err| QemuError::io_path(&dest, err))?;
        Ok(())
    })();

    if let Err(err) = download_result {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    on_progress(ProvisionProgress {
        stage: ProvisionStage::Completed,
        artifact: spec.filename.to_string(),
        downloaded_bytes: spec.size_bytes,
        total_bytes: Some(spec.size_bytes),
        fraction: 1.0,
    });
    Ok(dest)
}

pub use extract_bliss_from_iso as extract_bliss16_from_iso;

/// Extracts `system.efs` and `initrd.img` from a BlissOS ISO without root via `bsdtar`.
pub fn extract_bliss_from_iso(
    iso_path: &Path,
    runtime_dir: &Path,
) -> QemuResult<(PathBuf, PathBuf)> {
    let bsdtar = require_tool("bsdtar")?;
    fs::create_dir_all(runtime_dir).map_err(|err| QemuError::io_path(runtime_dir, err))?;

    let system_efs = runtime_dir.join("system.efs");
    let base_initrd = runtime_dir.join("initrd.img");
    if system_efs.is_file() && base_initrd.is_file() {
        return Ok((system_efs, base_initrd));
    }

    let staging = tempdir_in(runtime_dir).map_err(|err| QemuError::io_path(runtime_dir, err))?;
    run_checked(
        Command::new(&bsdtar)
            .arg("-xf")
            .arg(iso_path)
            .arg("-C")
            .arg(staging.path())
            .arg("system.efs")
            .arg("initrd.img"),
        "bsdtar",
    )?;

    let extracted_efs = staging.path().join("system.efs");
    let extracted_initrd = staging.path().join("initrd.img");
    if !extracted_efs.is_file() || !extracted_initrd.is_file() {
        return Err(QemuError::InitrdPatch(
            "ISO did not contain expected system.efs and initrd.img entries".to_string(),
        ));
    }

    fs::rename(&extracted_efs, &system_efs).map_err(|err| QemuError::io_path(&system_efs, err))?;
    fs::rename(&extracted_initrd, &base_initrd)
        .map_err(|err| QemuError::io_path(&base_initrd, err))?;
    Ok((system_efs, base_initrd))
}

/// Patches BlissOS 16's initramfs `init` script to load the 14 GKI VirtIO modules, mount raw
/// EROFS `system.efs` on `/dev/vdb`, write hardened `device.prop` and `build.prop` overlays
/// (excluding `system/vendor/build.prop`), apply guarded 6-byte NOP bind-mounts for
/// `libinputreader.so` and `vulkan.virtio.so`, and optionally overlay vendor `.idc` configs.
pub fn patch_bliss16_init_script(script: &str, patch: &InitrdPatchConfig) -> QemuResult<String> {
    if script.contains(INIT_PATCH_MARKER) {
        return Ok(script.to_string());
    }
    if script.contains(INIT_PATCH_MARKER_V1) {
        return Err(QemuError::InitrdPatch(
            "init script uses an older QemuPlay patch schema; pass the unpatched base init script"
                .to_string(),
        ));
    }

    let loop_marker = "cd /\nwhile :; do";
    // Match the call site rather than the `device_information()` function definition.
    let devinfo_marker = "\ndevice_information\n";
    let switch_marker = "exec ${SWITCH:-switch_root} /android /init";

    if !script.contains(loop_marker) {
        return Err(QemuError::InitrdPatch(
            "could not locate root scan loop marker in BlissOS init script".to_string(),
        ));
    }
    if !script.contains(devinfo_marker) {
        return Err(QemuError::InitrdPatch(
            "could not locate device_information call marker in BlissOS init script".to_string(),
        ));
    }
    if !script.contains(switch_marker) {
        return Err(QemuError::InitrdPatch(
            "could not locate switch_root marker in BlissOS init script".to_string(),
        ));
    }

    let mut insmod_block = String::new();
    insmod_block.push_str(INIT_PATCH_MARKER);
    insmod_block.push('\n');
    insmod_block.push_str("if [ ! -d /sys/bus/virtio/drivers/virtio_blk ]; then\n");
    for module in REQUIRED_GKI61_MODULES {
        insmod_block.push_str(&format!(
            "\t[ -f /gki-mods/{module} ] && busybox insmod /gki-mods/{module}\n"
        ));
    }
    for module in OPTIONAL_GKI61_MODULES {
        insmod_block.push_str(&format!(
            "\t[ -f /gki-mods/{module} ] && busybox insmod /gki-mods/{module} 2>/dev/null || true\n"
        ));
    }
    insmod_block.push_str("fi\n");
    insmod_block.push_str(
        "busybox mdev -s\n\
for _qp_i in $(seq 1 20); do\n\
\t[ -b /dev/vdb ] && break\n\
\tsleep 0.2\n\
\tbusybox mdev -s\n\
done\n\
mkdir -p /sfs\n\
[ -b /dev/loop0 ] || mknod -m 660 /dev/loop0 b 7 0\n\
QP_EROFS_MOUNTED=0\n\
if [ -b /dev/vdb ] && mount -t erofs -o ro /dev/vdb /sfs 2>/dev/null; then\n\
\tif [ -f /sfs/system/build.prop ] && [ -x /sfs/init ] && mount --move /sfs /android; then\n\
\t\tQP_EROFS_MOUNTED=1\n\
\telif [ -f /sfs/system.img ]; then\n\
\t\tif (losetup --direct-io=on /dev/loop0 /sfs/system.img 2>/dev/null && mount -o ro /dev/loop0 /android 2>/dev/null); then\n\
\t\t\tQP_EROFS_MOUNTED=1\n\
\t\telif mount -o loop,ro /sfs/system.img /android 2>/dev/null; then\n\
\t\t\tQP_EROFS_MOUNTED=1\n\
\t\telse\n\
\t\t\tlosetup -d /dev/loop0 2>/dev/null || true\n\
\t\t\tumount /sfs 2>/dev/null || true\n\
\t\tfi\n\
\telse\n\
\t\tumount /sfs 2>/dev/null || true\n\
\tfi\n\
fi\n\
cd /\n\
if [ \"$QP_EROFS_MOUNTED\" != \"1\" ]; then\n\
while :; do",
    );

    let patched = script.replacen(loop_marker, &insmod_block, 1);

    // Close the conditional wrapper around the fallback `while :; do ... done` scan loop.
    let after_loop_end = "\techo -n .\ndone";
    if !patched.contains(after_loop_end) {
        return Err(QemuError::InitrdPatch(
            "could not locate end of root scan loop in BlissOS init script".to_string(),
        ));
    }
    let patched = patched.replacen(after_loop_end, "\techo -n .\ndone\nfi", 1);

    // Mount the dual ARM translation overlayfs before bliss_feature so bliss_feature's fakeboot.xml
    // bind-mount stays visible above /android/system instead of being masked by the overlayfs lowerdir.
    // Also preserve stock BlissOS NDK64 under /system/{lib64,bin}/ndk64 with same-length ELF path rewrites.
    let teto_overlay_block = r#"
if grep -q "QP_BRIDGE=teto" /proc/cmdline; then
	for _qp_j in $(seq 1 15); do
		[ -b /dev/vdc ] && break
		sleep 0.1
		busybox mdev -s
	done
	mkdir -p /qp_ov /qp_orig_arm64 /qp_orig_bin_arm64
	if [ -b /dev/vdc ] && mount -t ext4 -o ro /dev/vdc /qp_ov 2>/dev/null; then
		if [ -d /android/system/lib64/arm64 ]; then
			mount --bind /android/system/lib64/arm64 /qp_orig_arm64 && echo "[gki61] saved stock arm64 libs"
		fi
		if [ -d /android/system/bin/arm64 ]; then
			mount --bind /android/system/bin/arm64 /qp_orig_bin_arm64 && echo "[gki61] saved stock arm64 bin"
		fi
		if [ -f /android/system/etc/ld.config.arm64.txt ]; then
			busybox sed 's|/arm64|/ndk64|g' /android/system/etc/ld.config.arm64.txt > /tmp/ld.config.ndk64.txt
			busybox chmod 0644 /tmp/ld.config.ndk64.txt
		fi
		if [ -f /android/system/bin/arm64/linker64 ]; then
			_orig_sz=$(busybox wc -c < /android/system/bin/arm64/linker64)
			LC_ALL=C busybox sed \
				-e 's|/system/etc/ld\.config\.arm64\.txt|/system/etc/ld.config.ndk64.txt|g' \
				-e 's|/system/lib64/arm64/|/system/lib64/ndk64/|g' \
				/android/system/bin/arm64/linker64 > /tmp/ndk64_linker64
			_new_sz=$(busybox wc -c < /tmp/ndk64_linker64)
			if [ "$_orig_sz" = "$_new_sz" ]; then
				busybox chmod 0755 /tmp/ndk64_linker64
				echo "[gki61] prepared isolated ndk64/linker64 ($_new_sz bytes)"
			else
				echo "[gki61] WARN ndk64 linker64 size mismatch ($_orig_sz vs $_new_sz)"
				rm -f /tmp/ndk64_linker64
			fi
		fi
		if [ -f /android/system/lib64/libndk_translation.so ]; then
			_orig_sz=$(busybox wc -c < /android/system/lib64/libndk_translation.so)
			LC_ALL=C busybox sed \
				-e 's|/system/bin/arm64/|/system/bin/ndk64/|g' \
				-e 's|/system/lib64/arm64/|/system/lib64/ndk64/|g' \
				/android/system/lib64/libndk_translation.so > /tmp/libndk_translation_iso.so
			_new_sz=$(busybox wc -c < /tmp/libndk_translation_iso.so)
			if [ "$_orig_sz" = "$_new_sz" ]; then
				busybox chmod 0755 /tmp/libndk_translation_iso.so
				echo "[gki61] prepared isolated libndk_translation_iso.so ($_new_sz bytes)"
			else
				echo "[gki61] WARN libndk_translation_iso.so size mismatch ($_orig_sz vs $_new_sz)"
				rm -f /tmp/libndk_translation_iso.so
			fi
		fi
		if mount -t overlay overlay -o ro,lowerdir=/qp_ov/system:/android/system /android/system 2>/dev/null; then
			echo "[gki61] mounted teto overlayfs on /android/system"
			if [ -d /qp_ov/system/lib64/arm64 ] && [ -d /android/system/lib64/arm64 ]; then
				mount --bind /qp_ov/system/lib64/arm64 /android/system/lib64/arm64 && echo "[gki61] bound clean /system/lib64/arm64"
			fi
			if [ -d /qp_ov/system/bin/arm64 ] && [ -d /android/system/bin/arm64 ]; then
				mount --bind /qp_ov/system/bin/arm64 /android/system/bin/arm64 && echo "[gki61] bound clean /system/bin/arm64"
			fi
			if [ -d /android/system/lib64/ndk64 ] && [ -d /qp_orig_arm64 ]; then
				mount --bind /qp_orig_arm64 /android/system/lib64/ndk64 && echo "[gki61] bound /system/lib64/ndk64"
			fi
			if [ -d /android/system/bin/ndk64 ] && [ -d /qp_orig_bin_arm64 ]; then
				mount --bind /qp_orig_bin_arm64 /android/system/bin/ndk64 && echo "[gki61] bound /system/bin/ndk64"
			fi
			if [ -f /tmp/ndk64_linker64 ] && [ -f /android/system/bin/ndk64/linker64 ]; then
				mount --bind /tmp/ndk64_linker64 /android/system/bin/ndk64/linker64 && echo "[gki61] bound isolated ndk64/linker64"
			fi
			if [ -f /tmp/ld.config.ndk64.txt ] && [ -f /android/system/etc/ld.config.ndk64.txt ]; then
				mount --bind /tmp/ld.config.ndk64.txt /android/system/etc/ld.config.ndk64.txt && echo "[gki61] bound /system/etc/ld.config.ndk64.txt"
			fi
			if [ -f /tmp/libndk_translation_iso.so ] && [ -f /android/system/lib64/libndk_translation_iso.so ]; then
				mount --bind /tmp/libndk_translation_iso.so /android/system/lib64/libndk_translation_iso.so && echo "[gki61] bound /system/lib64/libndk_translation_iso.so"
			fi
			if [ -f /android/system/lib/libndk_translation.so ] && [ -f /android/system/lib/libqp_bridge.so ]; then
				mount --bind /android/system/lib/libndk_translation.so /android/system/lib/libqp_bridge.so && echo "[gki61] bound 32-bit libqp_bridge.so -> libndk_translation.so"
			fi
		else
			echo "[gki61] WARN overlayfs mount failed on /android/system"
		fi
	else
		echo "[gki61] WARN /dev/vdc teto overlay not mounted"
	fi
fi
"#;
    let bliss_marker = "\nbliss_feature\n";
    let patched = if patched.contains(bliss_marker) {
        patched.replacen(bliss_marker, &format!("{teto_overlay_block}bliss_feature\n"), 1)
    } else {
        patched
    };

    let mut prop_block = String::from("\n");
    if !patched.contains("mounted teto overlayfs on /android/system") {
        prop_block.push_str(teto_overlay_block);
    }
    prop_block.push_str(QP_PATCH_SO_FN);
    for (src, dst, off, expected) in GUARDED_NOP6_PATCHES {
        prop_block.push_str(&format!(
            "qp_patch_so_nop6 \"{src}\" \"{dst}\" {off} \"{expected}\"\n"
        ));
    }
    // Return DRM_FORMAT_INVALID (0x30303030) for HAL_PIXEL_FORMAT_YV12 in minigbm_gbm_mesa when
    // running on stock virglrenderer so Codec2 AVC/H.264 output fails cleanly instead of poisoning
    // SurfaceFlinger. Patched virglrenderer sets QP_NATIVE_YUV=1 and keeps native YV12 enabled.
    prop_block.push_str(&format!(
        "if ! grep -q \"QP_NATIVE_YUV=1\" /proc/cmdline 2>/dev/null; then\n\
         qp_patch_so_bytes4 \"/android/system/vendor/lib64/libminigbm_gralloc_gbm_mesa.so\" \
         \"/tmp/libminigbm_gralloc_gbm_mesa.noyv12.so\" {} \"b839393937\" {} '\\060\\060\\060\\060' \"b830303030\"\n\
         fi\n",
        0x10483u64, 0x10484u64
    ));
    // Lower SurfaceFlinger VSyncDispatchTimerQueue mTimerSlack (0.50 ms -> 0.05 ms) and
    // mMinVsyncDistance (3.00 ms -> 0.50 ms) only above 240 Hz so the hardcoded 3.00 ms floor
    // does not cap 1000 Hz gameplay to ~333 FPS.
    prop_block.push_str(
        r#"_qp_sf_fps=240
for _tok in $(cat /proc/cmdline 2>/dev/null); do
	case "$_tok" in
		QP_TARGET_FPS=*) _qp_sf_fps="${_tok#QP_TARGET_FPS=}" ;;
	esac
done
case "$_qp_sf_fps" in ''|*[!0-9]*) _qp_sf_fps=240 ;; esac
if [ "$_qp_sf_fps" -gt 240 ]; then
	qp_patch_exec_bytes11 "/android/system/bin/surfaceflinger" \
		"/tmp/surfaceflinger.hfr" 1973778 "b920a1070041b8c0c62d00" \
		'\271\120\303\000\000\101\270\040\241\007\000' "b950c3000041b820a10700"
fi
"#,
    );
    prop_block.push_str(
        r#"for _vk_bits in 64 32; do
	if [ "$_vk_bits" = "64" ]; then
		_vk_dir="/android/system/vendor/lib64/hw"
		_vk_patched="/tmp/vulkan.virtio64.nocross.so"
		_vk_shim="/gki-mods/vulkan.adreno64.so"
		_vk_stage="/tmp/qp_vhw64"
	else
		_vk_dir="/android/system/vendor/lib/hw"
		_vk_patched="/tmp/vulkan.virtio32.nocross.so"
		_vk_shim="/gki-mods/vulkan.adreno32.so"
		_vk_stage="/tmp/qp_vhw32"
	fi
	if [ -f "$_vk_shim" ] && [ -d "$_vk_dir" ] && [ -f "$_vk_dir/vulkan.virtio.so" ]; then
		mkdir -p "$_vk_stage"
		for _hw_entry in "$_vk_dir"/*; do
			[ -e "$_hw_entry" ] || continue
			_hw_base=$(basename "$_hw_entry")
			[ "$_hw_base" = "vulkan.virtio.so" ] && continue
			busybox cp -af "$_hw_entry" "$_vk_stage/$_hw_base"
		done
		if [ -f "$_vk_patched" ]; then
			busybox cp -f "$_vk_patched" "$_vk_stage/.vk_backend.so"
		else
			busybox cp -f "$_vk_dir/vulkan.virtio.so" "$_vk_stage/.vk_backend.so"
		fi
		busybox cp -f "$_vk_shim" "$_vk_stage/vulkan.adreno.so"
		busybox chmod 0644 "$_vk_stage/.vk_backend.so" "$_vk_stage/vulkan.adreno.so"
		umount "$_vk_dir/vulkan.virtio.so" 2>/dev/null || true
		if mount --bind "$_vk_stage" "$_vk_dir"; then
			echo "[gki61] mounted Adreno Vulkan proxy on $_vk_dir"
		else
			echo "[gki61] WARN failed to mount Vulkan proxy on $_vk_dir"
		fi
	fi
done
if [ -f /gki-mods/qp_profile_apply.sh ]; then
	. /gki-mods/qp_profile_apply.sh
fi
"#,
    );
    for (k, v) in &patch.extra_device_props {
        validate_prop_line(k, v)?;
        prop_block.push_str(&format!("echo \"{k}={v}\" >> /tmp/device.prop\n"));
    }
    prop_block.push_str(
        "if grep -q \"QP_BRIDGE=teto\" /proc/cmdline; then\n\
\techo \"ro.dalvik.vm.native.bridge=libqp_bridge.so\" >> /tmp/device.prop\n\
\techo \"ro.dalvik.vm.isa.arm=x86\" >> /tmp/device.prop\n\
\techo \"ro.dalvik.vm.isa.arm64=x86_64\" >> /tmp/device.prop\n\
\techo \"ro.enable.native.bridge.exec=0\" >> /tmp/device.prop\n\
\techo \"ro.enable.native.bridge.exec64=0\" >> /tmp/device.prop\n\
\techo \"ro.vendor.enable.native.bridge.exec=0\" >> /tmp/device.prop\n\
\techo \"ro.vendor.enable.native.bridge.exec64=0\" >> /tmp/device.prop\n\
\techo \"ro.product.cpu.abilist=x86_64,arm64-v8a,x86,armeabi-v7a,armeabi\" >> /tmp/device.prop\n\
\techo \"ro.product.cpu.abilist32=x86,armeabi-v7a,armeabi\" >> /tmp/device.prop\n\
\techo \"ro.product.cpu.abilist64=x86_64,arm64-v8a\" >> /tmp/device.prop\n\
\techo \"ro.berberis.flags=android-mmap-noreserve,disable-ir-check\" >> /tmp/device.prop\n\
\techo \"log.tag.berberis=W\" >> /tmp/device.prop\n\
\techo \"persist.log.tag.berberis=W\" >> /tmp/device.prop\n\
fi\n\
echo \"log.tag.android.hardware.thermal@2.0-service.intel=S\" >> /tmp/device.prop\n\
if ! grep -q \"QP_DEV_ADB=1\" /proc/cmdline; then\n\
\techo \"ro.adb.secure=1\" >> /tmp/device.prop\n\
\techo \"persist.sys.usb.config=none\" >> /tmp/device.prop\n\
fi\n\
busybox chmod 0644 /tmp/device.prop\n\
if [ -f system/vendor/etc/device.prop ] && ! grep -q \" /android/system/vendor/etc/device.prop \" /proc/mounts; then\n\
\tmount --bind /tmp/device.prop system/vendor/etc/device.prop\n\
fi\n",
    );

    prop_block.push_str(
        r#"for _qp_rc in /android/system/etc/init/hw/init.rc /android/init.rc; do
	if [ -f "$_qp_rc" ] && ! grep -q " $_qp_rc " /proc/mounts; then
		cp "$_qp_rc" /tmp/qp_init.rc
		if ! grep -q "QP_DEV_ADB=1" /proc/cmdline; then
			cat <<'QP_ADB_EOF' >> /tmp/qp_init.rc

on early-init
    setprop persist.sys.usb.config none
    setprop service.adb.root 0

on post-fs-data
    stop adbd

on boot
    stop adbd

on property:init.svc.adbd=running
    stop adbd

on property:init.svc.adbd=restarting
    stop adbd

on property:sys.boot_completed=1
    stop adbd
QP_ADB_EOF
		fi
		cat <<'QP_RC_EOF' >> /tmp/qp_init.rc

"#,
    );
    prop_block.push_str(QP_BOOT_RC);
    prop_block.push_str(
        r#"QP_RC_EOF
		busybox chmod 0644 /tmp/qp_init.rc
		mount --bind /tmp/qp_init.rc "$_qp_rc"
		echo "[gki61] hooked $_qp_rc for boot completion"
		break
	fi
done
"#,
    );

    prop_block.push_str(
        r#"if [ -f /gki-mods/qp_bootanimation.zip ] && [ -f /android/system/media/bootanimation.zip ] && ! grep -q " /android/system/media/bootanimation.zip " /proc/mounts; then
	busybox cp -f /gki-mods/qp_bootanimation.zip /tmp/qp_bootanimation.zip
	busybox chmod 0644 /tmp/qp_bootanimation.zip
	if mount --bind /tmp/qp_bootanimation.zip /android/system/media/bootanimation.zip; then
		echo "[gki61] mounted QemuPlay bootanimation.zip"
	fi
fi
if [ -d /android/system/product/overlay ] && [ -f /gki-mods/QemuPlayLauncherOverlay.apk ] && ! grep -q " /android/system/product/overlay " /proc/mounts; then
	mkdir -p /tmp/qp_rro_upper
	for _ov in QemuPlayLauncherOverlay.apk QemuPlaySettingsOverlay.apk QemuPlayFrameworkOverlay.apk; do
		if [ -f "/gki-mods/$_ov" ]; then
			busybox cp -f "/gki-mods/$_ov" "/tmp/qp_rro_upper/$_ov"
			busybox chmod 0644 "/tmp/qp_rro_upper/$_ov"
		fi
	done
	if mount -t overlay overlay -o ro,lowerdir=/tmp/qp_rro_upper:/android/system/product/overlay /android/system/product/overlay; then
		echo "[gki61] mounted QemuPlay RRO overlays on /android/system/product/overlay"
	fi
fi
if [ -d /android/system/product/app ] && [ -f /gki-mods/QemuPlayIME.apk ] && ! grep -q " /android/system/product/app " /proc/mounts; then
	mkdir -p /tmp/qp_ime_upper/QemuPlayIME
	busybox cp -f /gki-mods/QemuPlayIME.apk /tmp/qp_ime_upper/QemuPlayIME/QemuPlayIME.apk
	busybox chmod 0755 /tmp/qp_ime_upper /tmp/qp_ime_upper/QemuPlayIME
	busybox chmod 0644 /tmp/qp_ime_upper/QemuPlayIME/QemuPlayIME.apk
	if mount -t overlay overlay -o ro,lowerdir=/tmp/qp_ime_upper:/android/system/product/app /android/system/product/app; then
		echo "[gki61] mounted QemuPlayIME on /android/system/product/app"
	fi
fi
"#,
    );

    if !patch.idc_files.is_empty() {
        prop_block.push_str(
            "if [ -d /gki-idc ] && [ -d system/vendor/usr/idc ]; then\n\
\tmkdir -p /tmp/qp-idc\n\
\tcp -af system/vendor/usr/idc/. /tmp/qp-idc/\n\
\tfor f in /gki-idc/*.idc; do [ -f \"$f\" ] && cp -f \"$f\" \"/tmp/qp-idc/$(basename \"$f\")\"; done\n\
\tmount --bind /tmp/qp-idc system/vendor/usr/idc\n\
fi\n",
        );
    }

    let patched = patched.replacen(devinfo_marker, &prop_block, 1);

    let data_mount_hook = r#"mkdir -p /dev/block /android/data
[ -e /dev/block/vda ] || [ ! -b /dev/vda ] || ln -s /dev/vda /dev/block/vda
if [ -b /dev/vda ] && ! mountpoint -q /android/data; then
	mount -t ext4 -o noatime /dev/vda /android/data
fi
if mountpoint -q /android/data; then
	mkdir -p /android/data/local/tmp
	if [ -f /gki-mods/qp_proc_spoof.sh ]; then
		cp -f /gki-mods/qp_proc_spoof.sh /android/data/local/tmp/qp_proc_spoof.sh
		busybox chmod 0700 /android/data/local/tmp/qp_proc_spoof.sh
	fi
	if [ -f /gki-mods/qp_post_boot.sh ]; then
		cp -f /gki-mods/qp_post_boot.sh /android/data/local/tmp/qp_post_boot.sh
		busybox chmod 0700 /android/data/local/tmp/qp_post_boot.sh
	fi
	if [ -f /gki-mods/qp_fg_watch.sh ]; then
		cp -f /gki-mods/qp_fg_watch.sh /android/data/local/tmp/qp_fg_watch.sh
		busybox chmod 0700 /android/data/local/tmp/qp_fg_watch.sh
	fi
	if [ -f /gki-mods/qp_apk_label ]; then
		cp -f /gki-mods/qp_apk_label /android/data/local/tmp/qp_apk_label
		busybox chmod 0700 /android/data/local/tmp/qp_apk_label
	fi
	if [ -f /gki-mods/qp_poweroff.sh ]; then
		cp -f /gki-mods/qp_poweroff.sh /android/data/local/tmp/qp_poweroff.sh
		busybox chmod 0700 /android/data/local/tmp/qp_poweroff.sh
	fi
"#;
    let data_mount_after_wallpaper = r#"	if [ -f /tmp/qp_gpu_profile.conf ]; then
		cp -f /tmp/qp_gpu_profile.conf /android/data/local/tmp/qp_gpu_profile.conf
		busybox chmod 644 /android/data/local/tmp/qp_gpu_profile.conf
	fi
	for _qp_tok in $(cat /proc/cmdline 2>/dev/null); do
		case "$_qp_tok" in
			QP_BRIDGE_RULES=*)
				_qp_raw="${_qp_tok#QP_BRIDGE_RULES=}"
				: > /android/data/local/tmp/qp_bridge_rules.conf
				_old_ifs="$IFS"
				IFS=','
				for _qp_entry in $_qp_raw; do
					_k="${_qp_entry%%:*}"
					_v="${_qp_entry#*:}"
					if [ "$_k" != "$_qp_entry" ] && [ -n "$_k" ] && { [ "$_v" = "teto" ] || [ "$_v" = "ndk" ]; }; then
						echo "${_k}=${_v}" >> /android/data/local/tmp/qp_bridge_rules.conf
					fi
				done
				IFS="$_old_ifs"
				busybox chmod 0644 /android/data/local/tmp/qp_bridge_rules.conf
				echo "[gki61] wrote /data/local/tmp/qp_bridge_rules.conf"
				;;
		esac
	done
fi
exec ${SWITCH:-switch_root} /android /init"#;
    let hook = [
        data_mount_hook,
        QP_WALLPAPER_SCRIPT,
        data_mount_after_wallpaper,
    ]
    .concat();
    let patched = patched.replacen(switch_marker, &hook, 1);

    Ok(patched)
}

/// Builds a bootable rootless `initrd-gki61.img` combining BlissOS's initrd with the 14 GKI
/// VirtIO `.ko` modules and `device.prop` bind-mount hook.
pub fn build_gki61_initrd(
    base_initrd: &Path,
    kernel_initramfs: &Path,
    out_path: &Path,
    patch: &InitrdPatchConfig,
) -> QemuResult<PathBuf> {
    let work = tempdir().map_err(QemuError::io)?;
    let initrd_dir = unpack_gki(
        work.path(),
        base_initrd,
        kernel_initramfs,
        &REQUIRED_GKI61_MODULES,
    )?;
    let mods_dest = initrd_dir.join("gki-mods");
    let gzip = require_tool("gzip")?;
    let cpio = require_tool("cpio")?;
    let parent = out_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let schema_marker = initrd_dir.join(INITRD_SCHEMA_MARKER_REL);
    fs::write(&schema_marker, format!("{INITRD_SCHEMA_VERSION}\n"))
        .map_err(|err| QemuError::io_path(&schema_marker, err))?;

    let proc_spoof_path = mods_dest.join("qp_proc_spoof.sh");
    fs::write(&proc_spoof_path, QP_PROC_SPOOF_SCRIPT)
        .map_err(|err| QemuError::io_path(&proc_spoof_path, err))?;
    let post_boot_path = mods_dest.join("qp_post_boot.sh");
    fs::write(&post_boot_path, QP_POST_BOOT_SCRIPT)
        .map_err(|err| QemuError::io_path(&post_boot_path, err))?;
    let fg_watch_path = mods_dest.join("qp_fg_watch.sh");
    fs::write(&fg_watch_path, QP_FG_WATCH_SCRIPT)
        .map_err(|err| QemuError::io_path(&fg_watch_path, err))?;
    let poweroff_path = mods_dest.join("qp_poweroff.sh");
    fs::write(&poweroff_path, QP_POWEROFF_SCRIPT)
        .map_err(|err| QemuError::io_path(&poweroff_path, err))?;
    let profile_apply_path = mods_dest.join("qp_profile_apply.sh");
    fs::write(&profile_apply_path, generate_profile_apply_script())
        .map_err(|err| QemuError::io_path(&profile_apply_path, err))?;
    let bootanim_path = mods_dest.join("qp_bootanimation.zip");
    fs::write(&bootanim_path, QP_BOOTANIMATION_ZIP)
        .map_err(|err| QemuError::io_path(&bootanim_path, err))?;
    let wallpaper_path = mods_dest.join("qp_wallpaper.png");
    fs::write(&wallpaper_path, QP_WALLPAPER_PNG)
        .map_err(|err| QemuError::io_path(&wallpaper_path, err))?;
    let emblem_path = mods_dest.join("qp_emblem.png");
    fs::write(&emblem_path, QP_EMBLEM_PNG)
        .map_err(|err| QemuError::io_path(&emblem_path, err))?;
    let ov_launcher_path = mods_dest.join("QemuPlayLauncherOverlay.apk");
    fs::write(&ov_launcher_path, QP_OVERLAY_LAUNCHER_APK)
        .map_err(|err| QemuError::io_path(&ov_launcher_path, err))?;
    let ov_settings_path = mods_dest.join("QemuPlaySettingsOverlay.apk");
    fs::write(&ov_settings_path, QP_OVERLAY_SETTINGS_APK)
        .map_err(|err| QemuError::io_path(&ov_settings_path, err))?;
    let ov_framework_path = mods_dest.join("QemuPlayFrameworkOverlay.apk");
    fs::write(&ov_framework_path, QP_OVERLAY_FRAMEWORK_APK)
        .map_err(|err| QemuError::io_path(&ov_framework_path, err))?;
    let ime_apk_path = mods_dest.join("QemuPlayIME.apk");
    fs::write(&ime_apk_path, QP_IME_APK).map_err(|err| QemuError::io_path(&ime_apk_path, err))?;
    {
        use std::os::unix::fs::PermissionsExt;
        for script_path in [
            &proc_spoof_path,
            &post_boot_path,
            &fg_watch_path,
            &poweroff_path,
            &profile_apply_path,
        ] {
            let mut perms = fs::metadata(script_path)
                .map_err(|err| QemuError::io_path(script_path, err))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(script_path, perms)
                .map_err(|err| QemuError::io_path(script_path, err))?;
        }
        for asset_path in [
            &bootanim_path,
            &wallpaper_path,
            &emblem_path,
            &ov_launcher_path,
            &ov_settings_path,
            &ov_framework_path,
            &ime_apk_path,
        ] {
            let mut perms = fs::metadata(asset_path)
                .map_err(|err| QemuError::io_path(asset_path, err))?
                .permissions();
            perms.set_mode(0o644);
            fs::set_permissions(asset_path, perms)
                .map_err(|err| QemuError::io_path(asset_path, err))?;
        }
    }

    let apk_label_out = mods_dest.join("qp_apk_label");
    if let Err(err) = compile_qp_apk_label(&apk_label_out) {
        tracing::warn!(?err, "failed to compile static qp_apk_label helper; continuing without guest label extraction");
        let _ = fs::remove_file(&apk_label_out);
    }

    let wall_gen_out = mods_dest.join("qp_wallpaper_gen");
    if let Err(err) = compile_qp_wallpaper_gen(&wall_gen_out) {
        tracing::warn!(?err, "failed to compile static qp_wallpaper_gen helper; continuing with fallback wallpaper");
        let _ = fs::remove_file(&wall_gen_out);
    }

    if which::which("clang").is_ok() && which::which("ld.lld").is_ok() {
        let vk64_out = mods_dest.join("vulkan.adreno64.so");
        compile_qp_vk_shim("x86_64-linux-android33", &vk64_out)?;
        let vk32_out = mods_dest.join("vulkan.adreno32.so");
        if let Err(err) = compile_qp_vk_shim("i686-linux-android33", &vk32_out) {
            tracing::warn!(?err, "failed to compile 32-bit Vulkan proxy shim; continuing with 64-bit shim");
            let _ = fs::remove_file(&vk32_out);
        }
    } else {
        tracing::warn!("clang/ld.lld unavailable; skipping Vulkan GPU profile proxy shims");
    }

    if !patch.idc_files.is_empty() {
        let idc_dir = initrd_dir.join("gki-idc");
        fs::create_dir_all(&idc_dir).map_err(|err| QemuError::io_path(&idc_dir, err))?;
        for (name, content) in &patch.idc_files {
            if name.contains('/') || name.contains("..") || !name.ends_with(".idc") {
                return Err(QemuError::InitrdPatch(format!(
                    "invalid .idc filename '{name}'"
                )));
            }
            let dest = idc_dir.join(name);
            fs::write(&dest, content).map_err(|err| QemuError::io_path(&dest, err))?;
        }
    }

    let init_path = initrd_dir.join("init");
    let orig_init =
        fs::read_to_string(&init_path).map_err(|err| QemuError::io_path(&init_path, err))?;
    let patched_init = patch_bliss16_init_script(&orig_init, patch)?;
    fs::write(&init_path, patched_init).map_err(|err| QemuError::io_path(&init_path, err))?;

    let tmp_out = parent.join(format!(
        ".{}.tmp",
        out_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("initrd-gki61.img")
    ));
    let pack_res = pack_dir_to_cpio_gzip(&initrd_dir, &cpio, &gzip, &tmp_out);
    if let Err(err) = pack_res {
        let _ = fs::remove_file(&tmp_out);
        return Err(err);
    }
    fs::rename(&tmp_out, out_path).map_err(|err| QemuError::io_path(out_path, err))?;
    Ok(out_path.to_path_buf())
}

/// Returns `true` when all ready-to-boot Android 13 runtime images are present and current
/// (without requiring the upstream BlissOS ISO or GKI initramfs archive on disk).
pub fn a13_runtime_ready(paths: &AppPaths) -> bool {
    let runtime = paths.runtime_cache_dir();
    let system_efs = runtime.join("system.efs");
    let initrd = runtime.join("initrd-gki61.img");
    let teto = runtime.join(TETO_OVERLAY_FILENAME);
    let kernel = resolve_kernel_bzimage(paths);
    let non_empty = |p: &Path| fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0);
    non_empty(&system_efs)
        && non_empty(&kernel)
        && non_empty(&teto)
        && non_empty(&initrd)
        && !initrd_needs_rebuild(&initrd)
}

/// Ensures ready-to-boot Android 13 runtime images exist, reusing finished local caches first,
/// then trying prebuilt ready-to-boot images, and falling back to BlissOS ISO provisioning.
pub fn ensure_a13_runtime(
    paths: &AppPaths,
    patch: &InitrdPatchConfig,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<()> {
    fs::create_dir_all(paths.runtime_cache_dir())?;
    let lock = File::create(paths.runtime_cache_dir().join(".a13.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    if a13_runtime_ready(paths) {
        return Ok(());
    }
    if prebuilt::try_provision_prebuilt(paths, 33, on_progress)? {
        on_progress(ProvisionProgress {
            stage: ProvisionStage::Completed,
            artifact: "initrd-gki61.img".to_string(),
            downloaded_bytes: 0,
            total_bytes: None,
            fraction: 1.0,
        });
        return Ok(());
    }
    provision_bliss16_gki61_locked(paths, patch, on_progress).map(|_| ())
}

/// Downloads/verifies BlissOS 16.9.7 + clean GKI 6.1.182 and builds `initrd-gki61.img` in XDG cache,
/// preferring ready-to-boot prebuilt images when a matching verified manifest is available.
pub fn provision_bliss16_gki61(
    paths: &AppPaths,
    patch: &InitrdPatchConfig,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<ProvisionedAssets> {
    // A batch started from the manager may share a cold cache.
    fs::create_dir_all(paths.runtime_cache_dir())?;
    let lock = File::create(paths.runtime_cache_dir().join(".a13.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    if prebuilt::try_provision_prebuilt(paths, 33, on_progress)? {
        let runtime_dir = paths.runtime_cache_dir();
        on_progress(ProvisionProgress {
            stage: ProvisionStage::Completed,
            artifact: "initrd-gki61.img".to_string(),
            downloaded_bytes: 0,
            total_bytes: None,
            fraction: 1.0,
        });
        return Ok(ProvisionedAssets {
            iso_path: paths.images_dir().join(BLISS16_ISO.filename),
            kernel_bzimage: resolve_kernel_bzimage(paths),
            kernel_initramfs: paths.kernels_dir().join(GKI61_INITRAMFS.filename),
            system_efs: runtime_dir.join("system.efs"),
            base_initrd: runtime_dir.join("initrd.img"),
            initrd_gki61: runtime_dir.join("initrd-gki61.img"),
            teto_overlay: runtime_dir.join(TETO_OVERLAY_FILENAME),
        });
    }
    provision_bliss16_gki61_locked(paths, patch, on_progress)
}

fn provision_bliss16_gki61_locked(
    paths: &AppPaths,
    patch: &InitrdPatchConfig,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<ProvisionedAssets> {
    let iso_path = ensure_artifact(&paths.images_dir(), &BLISS16_ISO, on_progress)?;
    let _stock_bzimage = ensure_artifact(&paths.kernels_dir(), &GKI61_BZIMAGE, on_progress)?;
    let kernel_bzimage = resolve_kernel_bzimage(paths);
    let kernel_initramfs = ensure_artifact(&paths.kernels_dir(), &GKI61_INITRAMFS, on_progress)?;

    let runtime_dir = paths.runtime_cache_dir();
    on_progress(ProvisionProgress {
        stage: ProvisionStage::ExtractingIso,
        artifact: "system.efs".to_string(),
        downloaded_bytes: 0,
        total_bytes: None,
        fraction: 0.0,
    });
    let (system_efs, base_initrd) = extract_bliss16_from_iso(&iso_path, &runtime_dir)?;

    let initrd_gki61 = runtime_dir.join("initrd-gki61.img");
    if initrd_needs_rebuild(&initrd_gki61) {
        on_progress(ProvisionProgress {
            stage: ProvisionStage::BuildingInitrd,
            artifact: "initrd-gki61.img".to_string(),
            downloaded_bytes: 0,
            total_bytes: None,
            fraction: 0.0,
        });
        build_gki61_initrd(&base_initrd, &kernel_initramfs, &initrd_gki61, patch)?;
    }

    let teto_overlay = ensure_teto_overlay(paths, on_progress)?;

    on_progress(ProvisionProgress {
        stage: ProvisionStage::Completed,
        artifact: "initrd-gki61.img".to_string(),
        downloaded_bytes: 0,
        total_bytes: None,
        fraction: 1.0,
    });

    Ok(ProvisionedAssets {
        iso_path,
        kernel_bzimage,
        kernel_initramfs,
        system_efs,
        base_initrd,
        initrd_gki61,
        teto_overlay,
    })
}

fn local_teto_a13_so(paths: &AppPaths) -> Option<PathBuf> {
    let p = paths.cache_dir.join("teto/local/libberberis_arm64_real.so");
    p.is_file().then_some(p)
}

fn teto_a13_overlay_stamp(paths: &AppPaths) -> QemuResult<String> {
    let mut h = Sha256::new();
    h.update(TETO_A13_BUNDLE.sha256);
    h.update(b":");
    h.update(QP_BRIDGE_C_SOURCE);
    if let Some(local_so) = local_teto_a13_so(paths) {
        let bytes = fs::read(&local_so).map_err(|err| QemuError::io_path(&local_so, err))?;
        h.update(b":local:");
        h.update(&bytes);
    }
    Ok(hex::encode(h.finalize()))
}

/// Downloads/verifies the open-source Teto 16.0.0 Android 13 ARM64 native bridge bundle and
/// builds a readonly 64 MB ext4 overlay image (`teto-overlay.img`) owned `0:0` when `fakeroot`
/// is available. Returns immediately when the stamped overlay already exists.
/// When `~/.cache/qemuplay/teto/local/libberberis_arm64_real.so` exists, it overrides the
/// bundled translator binary and is folded into the cache stamp.
pub fn ensure_teto_overlay(
    paths: &AppPaths,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<PathBuf> {
    let runtime_dir = paths.runtime_cache_dir();
    fs::create_dir_all(&runtime_dir).map_err(|err| QemuError::io_path(&runtime_dir, err))?;
    let out_img = runtime_dir.join(TETO_OVERLAY_FILENAME);
    let stamp_path = runtime_dir.join(TETO_OVERLAY_STAMP);
    let expected_stamp = teto_a13_overlay_stamp(paths)?;

    if out_img.is_file() {
        if let Ok(stamp) = fs::read_to_string(&stamp_path) {
            if stamp.trim().eq_ignore_ascii_case(&expected_stamp) {
                return Ok(out_img);
            }
        }
    }

    let teto_dir = paths.cache_dir.join("teto");
    let zip_path = ensure_artifact(&teto_dir, &TETO_A13_BUNDLE, on_progress)?;

    let bsdtar = require_tool("bsdtar")?;
    let truncate = require_tool("truncate")?;
    let mkfs = require_tool("mkfs.ext4")?;

    let staging = tempdir_in(&runtime_dir).map_err(|err| QemuError::io_path(&runtime_dir, err))?;
    run_checked(
        Command::new(&bsdtar)
            .arg("-xf")
            .arg(&zip_path)
            .arg("-C")
            .arg(staging.path()),
        "bsdtar",
    )?;

    let stage_root = staging.path().join("teto-a13");
    let system_dir = stage_root.join("system");
    if !system_dir.is_dir() {
        return Err(QemuError::InitrdPatch(
            "teto-a13-files.zip did not contain teto-a13/system/".to_string(),
        ));
    }

    if let Some(local_so) = local_teto_a13_so(paths) {
        let dst = system_dir.join("lib64/libberberis_arm64_real.so");
        fs::copy(&local_so, &dst).map_err(|err| QemuError::io_path(&dst, err))?;
    }

    // Prepare dual-bridge mount points, placeholders, and compiled libqp_bridge.so dispatcher.
    for rel in ["lib64/ndk64", "bin/ndk64", "lib", "etc"] {
        let p = system_dir.join(rel);
        fs::create_dir_all(&p).map_err(|err| QemuError::io_path(&p, err))?;
    }
    for rel in [
        "lib/libqp_bridge.so",
        "lib64/libndk_translation_iso.so",
        "etc/ld.config.ndk64.txt",
    ] {
        let p = system_dir.join(rel);
        if !p.exists() {
            fs::write(&p, b"").map_err(|err| QemuError::io_path(&p, err))?;
        }
    }
    let bridge_out = system_dir.join("lib64/libqp_bridge.so");
    compile_qp_bridge(&bridge_out)?;

    let vk2_out = system_dir.join("lib64/libvk2.so");
    compile_qp_libvk2(&vk2_out)?;

    set_teto_permissions(&system_dir)?;

    // Build an isolated ext4 root containing only `system/` (omit tools/docs/snippets).
    let img_root = staging.path().join("img_root");
    fs::create_dir_all(&img_root).map_err(|err| QemuError::io_path(&img_root, err))?;
    fs::rename(&system_dir, img_root.join("system"))
        .map_err(|err| QemuError::io_path(img_root.join("system"), err))?;

    let tmp_img = runtime_dir.join(format!(".{TETO_OVERLAY_FILENAME}.tmp"));
    let build_res = (|| -> QemuResult<()> {
        run_checked(
            Command::new(&truncate)
                .args(["-s", &format!("{TETO_OVERLAY_SIZE_MB}M")])
                .arg(&tmp_img),
            "truncate",
        )?;
        if let Ok(fakeroot) = which::which("fakeroot") {
            let status = Command::new(&fakeroot)
                .arg("--")
                .arg("sh")
                .arg("-c")
                .arg("chown -R 0:0 \"$1\" && \"$2\" -q -F -L qp_teto -d \"$1\" \"$3\"")
                .arg("qp-teto-mkfs")
                .arg(&img_root)
                .arg(&mkfs)
                .arg(&tmp_img)
                .status()
                .map_err(QemuError::io)?;
            if !status.success() {
                return Err(QemuError::ExternalCommand {
                    program: "fakeroot mkfs.ext4".to_string(),
                    code: status.code(),
                    detail: "failed to pack teto-overlay.img with root ownership".to_string(),
                });
            }
        } else {
            run_checked(
                Command::new(&mkfs)
                    .args(["-q", "-F", "-L", "qp_teto", "-d"])
                    .arg(&img_root)
                    .arg(&tmp_img),
                "mkfs.ext4",
            )?;
        }
        label_teto_overlay_selinux(&tmp_img, &img_root)?;
        fs::rename(&tmp_img, &out_img).map_err(|err| QemuError::io_path(&out_img, err))?;
        fs::write(&stamp_path, format!("{expected_stamp}\n"))
            .map_err(|err| QemuError::io_path(&stamp_path, err))?;
        Ok(())
    })();
    if build_res.is_err() {
        let _ = fs::remove_file(&tmp_img);
    }
    build_res?;
    Ok(out_img)
}

fn compile_static_c_helper(src_name: &str, source: &str, out_path: &Path, label: &str) -> QemuResult<()> {
    let work = tempdir().map_err(QemuError::io)?;
    let src = work.path().join(src_name);
    fs::write(&src, source).map_err(|err| QemuError::io_path(&src, err))?;

    let mut last_err = None;
    for candidate in ["gcc", "cc", "clang"] {
        let Ok(cc) = which::which(candidate) else {
            continue;
        };
        let mut cmd = Command::new(&cc);
        cmd.args(["-O2", "-static", "-s"]).arg(&src).arg("-o").arg(out_path);
        match run_checked(&mut cmd, label) {
            Ok(()) => {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(out_path)
                    .map_err(|err| QemuError::io_path(out_path, err))?
                    .permissions();
                perms.set_mode(0o755);
                fs::set_permissions(out_path, perms)
                    .map_err(|err| QemuError::io_path(out_path, err))?;
                return Ok(());
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        QemuError::InitrdPatch(format!("no static C compiler (gcc/cc/clang) available for {src_name}"))
    }))
}

fn compile_qp_apk_label(out_path: &Path) -> QemuResult<()> {
    compile_static_c_helper("qp_apk_label.c", QP_APK_LABEL_C_SOURCE, out_path, "compile-qp-apk-label")
}

fn compile_qp_wallpaper_gen(out_path: &Path) -> QemuResult<()> {
    compile_static_c_helper(
        "qp_wallpaper_gen.c",
        QP_WALLPAPER_GEN_C_SOURCE,
        out_path,
        "compile-qp-wallpaper-gen",
    )
}

fn compile_qp_vk_shim(target_triple: &str, out_path: &Path) -> QemuResult<()> {
    let clang = require_tool("clang")?;
    let _lld = require_tool("ld.lld")?;
    let work = tempdir().map_err(QemuError::io)?;

    let stubs = [
        (
            "libc.so",
            "#include <stddef.h>\n\
             #include <stdint.h>\n\
             int open(const char *p, int f, ...) { return -1; }\n\
             long read(int fd, void *b, size_t c) { return -1; }\n\
             int close(int fd) { return 0; }\n\
             uint32_t getuid(void) { return 0; }\n\
             void *memcpy(void *d, const void *s, size_t n) { return d; }\n\
             void *memset(void *d, int c, size_t n) { return d; }\n\
             size_t strlen(const char *s) { return 0; }\n\
             int strcmp(const char *a, const char *b) { return 0; }\n\
             int strncmp(const char *a, const char *b, size_t n) { return 0; }\n",
        ),
        (
            "libdl.so",
            "void *dlopen(const char *f, int fl) { return (void*)0; }\n\
             void *dlsym(void *h, const char *s) { return (void*)0; }\n\
             int dlclose(void *h) { return 0; }\n\
             const char *dlerror(void) { return \"\"; }\n",
        ),
    ];

    for (soname, code) in stubs {
        let src = work.path().join(format!("{soname}.c"));
        let dst = work.path().join(soname);
        fs::write(&src, code).map_err(|err| QemuError::io_path(&src, err))?;
        run_checked(
            Command::new(&clang)
                .args([
                    "-target",
                    target_triple,
                    "-fPIC",
                    "-shared",
                    "-nostdlib",
                    "-fuse-ld=lld",
                ])
                .arg(format!("-Wl,-soname,{soname}"))
                .arg(&src)
                .arg("-o")
                .arg(&dst),
            "clang-vk-stub",
        )?;
    }

    let shim_src = work.path().join("qp_vk_shim.c");
    fs::write(&shim_src, QP_VK_SHIM_C_SOURCE)
        .map_err(|err| QemuError::io_path(&shim_src, err))?;
    run_checked(
        Command::new(&clang)
            .args([
                "-target",
                target_triple,
                "-fPIC",
                "-O2",
                "-shared",
                "-nostdlib",
                "-fuse-ld=lld",
                "-Wl,-soname,vulkan.adreno.so",
            ])
            .arg(format!("-L{}", work.path().display()))
            .arg(&shim_src)
            .args(["-lc", "-ldl", "-o"])
            .arg(out_path),
        "clang-qp-vk-shim",
    )?;
    Ok(())
}

fn compile_qp_bridge(out_path: &Path) -> QemuResult<()> {
    compile_bridge_for(out_path, "x86_64-linux-android33")
}

fn compile_bridge_for(out_path: &Path, target: &str) -> QemuResult<()> {
    let clang = require_tool("clang")?;
    let _lld = require_tool("ld.lld")?;
    let work = tempdir().map_err(QemuError::io)?;

    let stubs = [
        (
            "libc.so",
            "int open(const char *p, int f, ...) { return -1; }\n\
             long read(int fd, void *b, unsigned long c) { return -1; }\n\
             int setenv(const char *k, const char *v, int o) { return 0; }\n\
             int close(int fd) { return 0; }\n\
             int *__errno(void) { static int e = 0; return &e; }\n\
             void *memcpy(void *d, const void *s, unsigned long n) { return d; }\n\
             void *memset(void *d, int c, unsigned long n) { return d; }\n\
             unsigned long strlen(const char *s) { return 0; }\n\
             int strcmp(const char *a, const char *b) { return 0; }\n\
             int strncmp(const char *a, const char *b, unsigned long n) { return 0; }\n\
             char *strchr(const char *s, int c) { return (char*)0; }\n",
        ),
        (
            "libdl.so",
            "void *dlopen(const char *f, int fl) { return (void*)0; }\n\
             void *dlsym(void *h, const char *s) { return (void*)0; }\n\
             int dlclose(void *h) { return 0; }\n\
             const char *dlerror(void) { return \"\"; }\n",
        ),
        (
            "liblog.so",
            "int __android_log_print(int p, const char *t, const char *f, ...) { return 0; }\n",
        ),
    ];

    for (soname, code) in stubs {
        let src = work.path().join(format!("{soname}.c"));
        let dst = work.path().join(soname);
        fs::write(&src, code).map_err(|err| QemuError::io_path(&src, err))?;
        run_checked(
            Command::new(&clang)
                .args([
                    "-target",
                    target,
                    "-fPIC",
                    "-shared",
                    "-nostdlib",
                    "-fuse-ld=lld",
                ])
                .arg(format!("-Wl,-soname,{soname}"))
                .arg(&src)
                .arg("-o")
                .arg(&dst),
            "clang-stub",
        )?;
    }

    let bridge_src = work.path().join("qp_bridge.c");
    fs::write(&bridge_src, QP_BRIDGE_C_SOURCE)
        .map_err(|err| QemuError::io_path(&bridge_src, err))?;
    run_checked(
        Command::new(&clang)
            .args([
                "-target",
                target,
                "-fPIC",
                "-O2",
                "-shared",
                "-nostdlib",
                "-fuse-ld=lld",
                "-Wl,-soname,libqp_bridge.so",
            ])
            .arg(format!("-L{}", work.path().display()))
            .arg(&bridge_src)
            .args(["-lc", "-ldl", "-llog", "-o"])
            .arg(out_path),
        "clang-qp-bridge",
    )?;
    Ok(())
}

// Stubs for Vulkan 1.4 symbols absent on Android 13 plus Android 14+ NDK symbols referenced by
// Teto 16.0.0 proxy libraries via DT_NEEDED (libvk2.so is linked by all libberberis_proxy_*.so).
const QP_LIBVK2_C_SOURCE: &str = r#"
void vkCmdBindDescriptorSets2(void) {}
void vkCmdPushConstants2(void) {}
void vkCmdPushDescriptorSet(void) {}
void vkCmdPushDescriptorSet2(void) {}
void vkCmdPushDescriptorSetWithTemplate2(void) {}
void vkCmdSetRenderingAttachmentLocations(void) {}
void vkCmdSetRenderingInputAttachmentIndices(void) {}
int vkCopyImageToImage(void) { return -8; }
int vkCopyImageToMemory(void) { return -8; }
int vkCopyMemoryToImage(void) { return -8; }
void vkGetDeviceImageSubresourceLayout(void) {}
void vkGetImageSubresourceLayout2(void) {}
void vkGetRenderingAreaGranularity(void) {}
int vkMapMemory2(void) { return -8; }
void vkTransitionImageLayout(void) {}
int vkUnmapMemory2(void) { return -8; }

int ACameraManager_openSharedCamera(void *manager, const char *camera_id,
                                    void *callback, void **device,
                                    unsigned char *is_primary_client) {
    (void)manager;
    (void)camera_id;
    (void)callback;
    if (device) {
        *device = (void *)0;
    }
    if (is_primary_client) {
        *is_primary_client = 0;
    }
    return -10011; /* ACAMERA_ERROR_UNSUPPORTED_OPERATION */
}
"#;

const QP_LIBVK2_VERSION_SCRIPT: &str = r#"LIBCAMERA2NDK {
    global:
        ACameraManager_openSharedCamera;
};
"#;

fn compile_qp_libvk2(out_path: &Path) -> QemuResult<()> {
    let clang = require_tool("clang")?;
    let _lld = require_tool("ld.lld")?;
    let work = tempdir().map_err(QemuError::io)?;
    let src = work.path().join("libvk2.c");
    let map = work.path().join("libvk2.map");
    fs::write(&src, QP_LIBVK2_C_SOURCE).map_err(|err| QemuError::io_path(&src, err))?;
    fs::write(&map, QP_LIBVK2_VERSION_SCRIPT).map_err(|err| QemuError::io_path(&map, err))?;
    run_checked(
        Command::new(&clang)
            .args([
                "-target",
                "x86_64-linux-android33",
                "-fPIC",
                "-O2",
                "-shared",
                "-nostdlib",
                "-fuse-ld=lld",
                "-Wl,-soname,libvk2.so",
            ])
            .arg(format!("-Wl,--version-script={}", map.display()))
            .arg(&src)
            .args(["-o"])
            .arg(out_path),
        "clang-qp-libvk2",
    )?;
    Ok(())
}

fn label_teto_overlay_selinux(img_path: &Path, img_root: &Path) -> QemuResult<()> {
    let Ok(debugfs) = which::which("debugfs") else {
        return Ok(());
    };
    let mut cmds = String::from("ea_set / security.selinux u:object_r:system_file:s0\\000\n");
    fn walk_labels(base: &Path, cur: &Path, cmds: &mut String) -> QemuResult<()> {
        for entry in fs::read_dir(cur).map_err(|err| QemuError::io_path(cur, err))? {
            let entry = entry.map_err(|err| QemuError::io_path(cur, err))?;
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .map_err(|_| QemuError::InitrdPatch("failed to strip teto img root".to_string()))?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.contains('"') || rel_str.contains('\n') {
                continue;
            }
            let is_lib_so = (rel_str.starts_with("system/lib/") || rel_str.starts_with("system/lib64/"))
                && rel_str.ends_with(".so")
                && path.is_file();
            let ctx = if is_lib_so {
                "u:object_r:system_lib_file:s0\\000"
            } else {
                "u:object_r:system_file:s0\\000"
            };
            cmds.push_str(&format!("ea_set \"/{rel_str}\" security.selinux {ctx}\n"));
            if path.is_dir() {
                walk_labels(base, &path, cmds)?;
            }
        }
        Ok(())
    }
    walk_labels(img_root, img_root, &mut cmds)?;

    let work = tempdir().map_err(QemuError::io)?;
    let cmd_file = work.path().join("selinux.debugfs");
    fs::write(&cmd_file, cmds).map_err(|err| QemuError::io_path(&cmd_file, err))?;
    run_checked(
        Command::new(&debugfs)
            .arg("-w")
            .arg("-f")
            .arg(&cmd_file)
            .arg(img_path),
        "debugfs-selinux",
    )?;
    Ok(())
}

fn set_teto_permissions(dir: &Path) -> QemuResult<()> {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(dir).map_err(|err| QemuError::io_path(dir, err))? {
        let entry = entry.map_err(|err| QemuError::io_path(dir, err))?;
        let path = entry.path();
        if path.is_dir() {
            set_teto_permissions(&path)?;
            let mut perms = fs::metadata(&path)
                .map_err(|err| QemuError::io_path(&path, err))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).map_err(|err| QemuError::io_path(&path, err))?;
        } else if path.is_file() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let mode = if name.ends_with(".so") || name == "linker64" || name == "app_process64" {
                0o755
            } else {
                0o644
            };
            let mut perms = fs::metadata(&path)
                .map_err(|err| QemuError::io_path(&path, err))?
                .permissions();
            perms.set_mode(mode);
            fs::set_permissions(&path, perms).map_err(|err| QemuError::io_path(&path, err))?;
        }
    }
    Ok(())
}

fn mkfs_ext4_userdata_args(target: &Path) -> Vec<std::ffi::OsString> {
    vec![
        "-F".into(),
        "-O".into(),
        "project,quota".into(),
        "-E".into(),
        "lazy_itable_init=0,lazy_journal_init=0".into(),
        "-L".into(),
        "QP_DATA".into(),
        target.as_os_str().to_os_string(),
    ]
}

/// Creates a sparse ext4 userdata image (`mkfs.ext4 -F -O project,quota -L QP_DATA`).
pub fn create_sparse_userdata(path: &Path, size_gb: u64) -> QemuResult<()> {
    let truncate = require_tool("truncate")?;
    let mkfs = require_tool("mkfs.ext4")?;
    let size_gb = size_gb.max(1);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| QemuError::io_path(parent, err))?;

    let tmp_path = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("userdata.ext4")
    ));
    let res = (|| -> QemuResult<()> {
        // Set FS_NOCOW_FL on the empty file before allocation so Btrfs skips CoW metadata
        // overhead and permits safe O_DIRECT (`cache=none`) for userdata.ext4.
        {
            use std::os::fd::AsRawFd;
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&tmp_path)
                .map_err(|err| QemuError::io_path(&tmp_path, err))?;
            const FS_IOC_GETFLAGS: nix::libc::Ioctl = 0x8008_6601u32 as nix::libc::Ioctl;
            const FS_IOC_SETFLAGS: nix::libc::Ioctl = 0x4008_6602u32 as nix::libc::Ioctl;
            const FS_NOCOW_FL: nix::libc::c_long = 0x0080_0000;
            let mut flags: nix::libc::c_long = 0;
            // SAFETY: FS_IOC_GETFLAGS/SETFLAGS operate on a valid open regular file fd and a c_long.
            unsafe {
                if nix::libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) == 0 {
                    flags |= FS_NOCOW_FL;
                    let _ = nix::libc::ioctl(file.as_raw_fd(), FS_IOC_SETFLAGS, &flags);
                }
            }
        }
        run_checked(
            Command::new(&truncate)
                .arg("-s")
                .arg(format!("{size_gb}G"))
                .arg(&tmp_path),
            "truncate",
        )?;
        run_checked(
            Command::new(&mkfs).args(mkfs_ext4_userdata_args(&tmp_path)),
            "mkfs.ext4",
        )?;
        fs::rename(&tmp_path, path).map_err(|err| QemuError::io_path(path, err))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

/// Ensures an existing `userdata.ext4` enables ext4 `project` and `quota` features required by
/// `vold` `fixupAppDir` and Unity 6000 scoped storage. Returns `Ok(true)` if modified.
pub fn ensure_userdata_project_quota(path: &Path) -> QemuResult<bool> {
    let tune2fs = require_tool("tune2fs")?;
    let out = Command::new(&tune2fs)
        .arg("-l")
        .arg(path)
        .output()
        .map_err(QemuError::io)?;
    if !out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: "tune2fs".to_string(),
            code: out.status.code(),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    let superblock = String::from_utf8_lossy(&out.stdout);
    let features = superblock
        .lines()
        .find_map(|line| line.strip_prefix("Filesystem features:"))
        .unwrap_or("");
    let has_project = features.split_whitespace().any(|f| f == "project");
    let has_quota = features.split_whitespace().any(|f| f == "quota");
    if has_project && has_quota {
        return Ok(false);
    }
    run_checked(
        Command::new(&tune2fs)
            .arg("-O")
            .arg("project,quota")
            .arg(path),
        "tune2fs",
    )?;
    tracing::info!(path = %path.display(), "enabled ext4 project,quota on userdata image");
    Ok(true)
}

/// Rebuilds `initrd-gki61.img` atomically if its schema marker is outdated and cached inputs exist.
/// Returns `Ok(true)` if rebuilt, `Ok(false)` if already current or inputs are absent.
pub fn ensure_initrd_current(paths: &AppPaths, patch: &InitrdPatchConfig) -> QemuResult<bool> {
    let runtime_dir = paths.runtime_cache_dir();
    let initrd_gki61 = runtime_dir.join("initrd-gki61.img");
    if !initrd_needs_rebuild(&initrd_gki61) {
        return Ok(false);
    }
    let base_initrd = runtime_dir.join("initrd.img");
    let kernel_initramfs = paths.kernels_dir().join(GKI61_INITRAMFS.filename);
    if base_initrd.is_file() && kernel_initramfs.is_file() {
        build_gki61_initrd(&base_initrd, &kernel_initramfs, &initrd_gki61, patch)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Returns `true` if `path` is missing, unreadable, or lacks `INITRD_SCHEMA_MARKER_REL`.
pub fn initrd_needs_rebuild(path: &Path) -> bool {
    if !path.is_file() {
        return true;
    }
    let Ok(gzip) = require_tool("gzip") else {
        return true;
    };
    let Ok(cpio) = require_tool("cpio") else {
        return true;
    };
    let mut gzip_child = match Command::new(&gzip)
        .args(["-dc"])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(?err, path = %path.display(), "failed to inspect existing initrd");
            return true;
        }
    };
    let Some(gzip_stdout) = gzip_child.stdout.take() else {
        let _ = gzip_child.wait();
        return true;
    };
    let cpio_out = match Command::new(&cpio)
        .args(["-t", "--quiet"])
        .stdin(gzip_stdout)
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            tracing::warn!(?err, path = %path.display(), "failed to list existing initrd entries");
            let _ = gzip_child.wait();
            return true;
        }
    };
    let gzip_status = match gzip_child.wait() {
        Ok(status) => status,
        Err(_) => return true,
    };
    if !gzip_status.success() || !cpio_out.status.success() {
        tracing::warn!(
            path = %path.display(),
            gzip_ok = gzip_status.success(),
            cpio_ok = cpio_out.status.success(),
            "existing initrd archive unreadable; scheduling rebuild"
        );
        return true;
    }
    let listing = String::from_utf8_lossy(&cpio_out.stdout);
    let has_marker = listing
        .lines()
        .any(|line| line.trim_start_matches("./") == INITRD_SCHEMA_MARKER_REL);
    if !has_marker {
        tracing::info!(
            path = %path.display(),
            version = INITRD_SCHEMA_VERSION,
            "existing initrd predates schema marker; rebuilding"
        );
    }
    !has_marker
}

/// Clones a stopped instance's disk using sparse-preserving reflink copy when supported.
pub fn clone_instance_disk(src: &Path, dst: &Path) -> QemuResult<()> {
    let cp = require_tool("cp")?;
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| QemuError::io_path(parent, err))?;
    let tmp = parent.join(format!(
        ".{}.clone",
        dst.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("userdata.ext4")
    ));
    let res = run_checked(
        Command::new(&cp)
            .arg("--sparse=always")
            .arg("--reflink=auto")
            .arg(src)
            .arg(&tmp),
        "cp",
    )
    .and_then(|()| fs::rename(&tmp, dst).map_err(|err| QemuError::io_path(dst, err)));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Punches zeroed holes in a sparse disk image via `fallocate --dig-holes` and returns bytes freed.
pub fn compact_sparse_disk(path: &Path) -> QemuResult<u64> {
    let fallocate = require_tool("fallocate")?;
    let before = fs::metadata(path)
        .map_err(|err| QemuError::io_path(path, err))?
        .blocks()
        * 512;
    run_checked(
        Command::new(&fallocate).arg("--dig-holes").arg(path),
        "fallocate",
    )?;
    let after = fs::metadata(path)
        .map_err(|err| QemuError::io_path(path, err))?
        .blocks()
        * 512;
    Ok(before.saturating_sub(after))
}

/// Archives an instance data directory to a sparse-aware `.tar.zst` backup atomically.
pub fn backup_userdata_tar_zst(instance_data_dir: &Path, archive_path: &Path) -> QemuResult<()> {
    let tar = require_tool("tar")?;
    let zstd = require_tool("zstd")?;
    let parent = archive_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| QemuError::io_path(parent, err))?;

    let tmp_out = parent.join(format!(
        ".{}.tmp",
        archive_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("backup.tar.zst")
    ));

    let res = (|| -> QemuResult<()> {
        let mut tar_child = Command::new(&tar)
            .arg("--sparse")
            .arg("-C")
            .arg(instance_data_dir)
            .arg("-cf")
            .arg("-")
            .arg(".")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

        let tar_stdout = tar_child
            .stdout
            .take()
            .ok_or_else(|| {
                let _ = tar_child.kill();
                let _ = tar_child.wait();
                QemuError::ExternalCommand {
                    program: "tar".to_string(),
                    code: None,
                    detail: "missing tar stdout pipe".to_string(),
                }
            })?;
        let tar_stderr_handle = tar_child.stderr.take().map(spawn_bounded_stderr_drain);

        let out_file = match File::create(&tmp_out) {
            Ok(f) => f,
            Err(err) => {
                let _ = tar_child.kill();
                let _ = tar_child.wait();
                return Err(QemuError::io_path(&tmp_out, err));
            }
        };
        let zstd_child = match Command::new(&zstd)
            .arg("-T4")
            .arg("-3")
            .arg("-q")
            .arg("-f")
            .stdin(tar_stdout)
            .stdout(out_file)
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                let _ = tar_child.kill();
                let _ = tar_child.wait();
                return Err(QemuError::SpawnFailed(err.to_string()));
            }
        };

        let zstd_out = zstd_child.wait_with_output().map_err(QemuError::io)?;
        let tar_status = tar_child.wait().map_err(QemuError::io)?;
        let tar_stderr = tar_stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        if !tar_status.success() {
            return Err(QemuError::ExternalCommand {
                program: "tar".to_string(),
                code: tar_status.code(),
                detail: tar_stderr,
            });
        }
        if !zstd_out.status.success() {
            return Err(QemuError::ExternalCommand {
                program: "zstd".to_string(),
                code: zstd_out.status.code(),
                detail: String::from_utf8_lossy(&zstd_out.stderr).trim().to_string(),
            });
        }
        fs::rename(&tmp_out, archive_path).map_err(|err| QemuError::io_path(archive_path, err))?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_out);
    }
    res
}

/// Restores a `.tar.zst` backup into `instance_data_dir` with path-traversal validation and
/// atomic rollback if extraction or swap fails.
pub fn restore_userdata_tar_zst(archive_path: &Path, instance_data_dir: &Path) -> QemuResult<()> {
    let tar = require_tool("tar")?;
    let zstd = require_tool("zstd")?;
    validate_tar_zst_entries(&tar, &zstd, archive_path)?;

    let parent = instance_data_dir.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| QemuError::io_path(parent, err))?;
    let staging = tempdir_in(parent).map_err(|err| QemuError::io_path(parent, err))?;

    let mut zstd_child = Command::new(&zstd)
        .arg("-dc")
        .arg(archive_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

    let zstd_stdout = zstd_child
        .stdout
        .take()
        .ok_or_else(|| {
            let _ = zstd_child.kill();
            let _ = zstd_child.wait();
            QemuError::ExternalCommand {
                program: "zstd".to_string(),
                code: None,
                detail: "missing zstd stdout pipe".to_string(),
            }
        })?;
    let zstd_stderr_handle = zstd_child.stderr.take().map(spawn_bounded_stderr_drain);

    let tar_out = match Command::new(&tar)
        .arg("--sparse")
        .arg("--no-same-owner")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(staging.path())
        .stdin(zstd_stdout)
        .output()
    {
        Ok(o) => o,
        Err(err) => {
            let _ = zstd_child.kill();
            let _ = zstd_child.wait();
            return Err(QemuError::io(err));
        }
    };
    let zstd_status = zstd_child.wait().map_err(QemuError::io)?;
    let zstd_stderr = zstd_stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !zstd_status.success() {
        return Err(QemuError::ExternalCommand {
            program: "zstd".to_string(),
            code: zstd_status.code(),
            detail: zstd_stderr,
        });
    }
    if !tar_out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: "tar".to_string(),
            code: tar_out.status.code(),
            detail: String::from_utf8_lossy(&tar_out.stderr).trim().to_string(),
        });
    }

    let backup_old = parent.join(format!(
        ".{}.restore-bak",
        instance_data_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("instance")
    ));
    if backup_old.exists() {
        let _ = fs::remove_dir_all(&backup_old);
    }

    let had_existing = instance_data_dir.exists();
    if had_existing {
        fs::rename(instance_data_dir, &backup_old)
            .map_err(|err| QemuError::io_path(instance_data_dir, err))?;
    }

    let staging_path = staging.keep();
    if let Err(err) = fs::rename(&staging_path, instance_data_dir) {
        if had_existing {
            if let Err(rb_err) = fs::rename(&backup_old, instance_data_dir) {
                tracing::error!(?rb_err, "failed to roll back instance data directory");
            }
        }
        let _ = fs::remove_dir_all(&staging_path);
        return Err(QemuError::io_path(instance_data_dir, err));
    }

    if had_existing {
        let _ = fs::remove_dir_all(&backup_old);
    }
    Ok(())
}

fn spawn_bounded_stderr_drain(mut stderr: std::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() < 64 * 1024 {
                        let keep = n.min(64 * 1024 - buf.len());
                        buf.extend_from_slice(&chunk[..keep]);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    })
}

fn validate_tar_zst_entries(tar: &Path, zstd: &Path, archive_path: &Path) -> QemuResult<()> {
    let mut zstd_child = Command::new(zstd)
        .arg("-dc")
        .arg(archive_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

    let zstd_stdout = zstd_child
        .stdout
        .take()
        .ok_or_else(|| {
            let _ = zstd_child.kill();
            let _ = zstd_child.wait();
            QemuError::ExternalCommand {
                program: "zstd".to_string(),
                code: None,
                detail: "missing zstd stdout pipe".to_string(),
            }
        })?;
    let zstd_stderr_handle = zstd_child.stderr.take().map(spawn_bounded_stderr_drain);

    let list_out = match Command::new(tar)
        .arg("-tf")
        .arg("-")
        .stdin(zstd_stdout)
        .output()
    {
        Ok(o) => o,
        Err(err) => {
            let _ = zstd_child.kill();
            let _ = zstd_child.wait();
            return Err(QemuError::io(err));
        }
    };
    let zstd_status = zstd_child.wait().map_err(QemuError::io)?;
    let zstd_stderr = zstd_stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !zstd_status.success() {
        return Err(QemuError::ExternalCommand {
            program: "zstd".to_string(),
            code: zstd_status.code(),
            detail: zstd_stderr,
        });
    }
    if !list_out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: "tar".to_string(),
            code: list_out.status.code(),
            detail: String::from_utf8_lossy(&list_out.stderr).trim().to_string(),
        });
    }

    let listing = String::from_utf8_lossy(&list_out.stdout);
    for entry in listing.lines() {
        if !is_safe_archive_entry(entry) {
            return Err(QemuError::PathTraversal {
                entry: entry.to_string(),
            });
        }
    }
    Ok(())
}

fn is_safe_archive_entry(entry: &str) -> bool {
    let path = Path::new(entry);
    if path.is_absolute() {
        return false;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return false;
        }
    }
    true
}

fn validate_prop_line(key: &str, value: &str) -> QemuResult<()> {
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(QemuError::InitrdPatch(format!("invalid property key '{key}'")));
    }
    if value.contains('\n') || value.contains('\r') || value.contains('\0') {
        return Err(QemuError::InitrdPatch(format!(
            "property value for '{key}' contains illegal control character"
        )));
    }
    Ok(())
}

fn unpack_gki(
    work: &Path,
    base_initrd: &Path,
    kernel_initramfs: &Path,
    modules: &[&str],
) -> QemuResult<PathBuf> {
    let gzip = require_tool("gzip")?;
    let lz4 = require_tool("lz4")?;
    let cpio = require_tool("cpio")?;

    let initrd_dir = work.join("initrd");
    let gki_dir = work.join("gki");
    fs::create_dir_all(&initrd_dir).map_err(|err| QemuError::io_path(&initrd_dir, err))?;
    fs::create_dir_all(&gki_dir).map_err(|err| QemuError::io_path(&gki_dir, err))?;

    // Unpack BlissOS initrd (gzip-compressed cpio).
    pipe_decompress_to_cpio(
        &gzip,
        &["-dc"],
        base_initrd,
        &cpio,
        &["-idmu", "--quiet"],
        &initrd_dir,
    )?;
    // Unpack GKI module initramfs (lz4-compressed cpio).
    pipe_decompress_to_cpio(
        &lz4,
        &["-dc"],
        kernel_initramfs,
        &cpio,
        &["-id", "--quiet"],
        &gki_dir,
    )?;

    let mut module_index = HashMap::<String, PathBuf>::new();
    collect_ko_files(&gki_dir, &mut module_index)?;

    let mods_dest = initrd_dir.join("gki-mods");
    fs::create_dir_all(&mods_dest).map_err(|err| QemuError::io_path(&mods_dest, err))?;

    for &name in modules {
        let src = module_index.get(name).ok_or_else(|| {
            QemuError::InitrdPatch(format!("missing required GKI module '{name}' in initramfs"))
        })?;
        let dst = mods_dest.join(name);
        fs::copy(src, &dst).map_err(|err| QemuError::io_path(&dst, err))?;
    }

    Ok(initrd_dir)
}

fn collect_ko_files(dir: &Path, out: &mut HashMap<String, PathBuf>) -> QemuResult<()> {
    for entry in fs::read_dir(dir).map_err(|err| QemuError::io_path(dir, err))? {
        let entry = entry.map_err(|err| QemuError::io_path(dir, err))?;
        let path = entry.path();
        if path.is_dir() {
            collect_ko_files(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".ko") {
                out.entry(name.to_string()).or_insert(path);
            }
        }
    }
    Ok(())
}

fn pipe_decompress_to_cpio(
    decomp: &Path,
    decomp_args: &[&str],
    archive: &Path,
    cpio: &Path,
    cpio_args: &[&str],
    dest_dir: &Path,
) -> QemuResult<()> {
    let mut dec_child = Command::new(decomp)
        .args(decomp_args)
        .arg(archive)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

    let dec_stdout = dec_child
        .stdout
        .take()
        .ok_or_else(|| QemuError::ExternalCommand {
            program: decomp.display().to_string(),
            code: None,
            detail: "missing decompressor stdout pipe".to_string(),
        })?;

    let cpio_out = Command::new(cpio)
        .args(cpio_args)
        .current_dir(dest_dir)
        .stdin(dec_stdout)
        .output()
        .map_err(QemuError::io)?;
    let dec_out = dec_child.wait_with_output().map_err(QemuError::io)?;

    if !dec_out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: decomp.display().to_string(),
            code: dec_out.status.code(),
            detail: String::from_utf8_lossy(&dec_out.stderr).trim().to_string(),
        });
    }
    if !cpio_out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: cpio.display().to_string(),
            code: cpio_out.status.code(),
            detail: String::from_utf8_lossy(&cpio_out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

fn pack_dir_to_cpio_gzip(dir: &Path, cpio: &Path, gzip: &Path, out_path: &Path) -> QemuResult<()> {
    let mut file_list = Vec::new();
    collect_relative_paths(dir, Path::new("."), &mut file_list)?;
    file_list.sort();

    let mut cpio_child = Command::new(cpio)
        .args(["-H", "newc", "-o", "--quiet"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

    let mut cpio_stdin = cpio_child
        .stdin
        .take()
        .ok_or_else(|| QemuError::ExternalCommand {
            program: "cpio".to_string(),
            code: None,
            detail: "missing cpio stdin pipe".to_string(),
        })?;
    let cpio_stdout = cpio_child
        .stdout
        .take()
        .ok_or_else(|| QemuError::ExternalCommand {
            program: "cpio".to_string(),
            code: None,
            detail: "missing cpio stdout pipe".to_string(),
        })?;

    let out_file = File::create(out_path).map_err(|err| QemuError::io_path(out_path, err))?;
    let gzip_child = Command::new(gzip)
        .arg("-1")
        .stdin(cpio_stdout)
        .stdout(out_file)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

    let mut write_err = None;
    for rel in &file_list {
        if let Err(err) = writeln!(cpio_stdin, "{}", rel.display()) {
            write_err = Some(err);
            break;
        }
    }
    drop(cpio_stdin);

    let gzip_out = gzip_child.wait_with_output().map_err(QemuError::io)?;
    let cpio_out = cpio_child.wait_with_output().map_err(QemuError::io)?;

    if let Some(err) = write_err {
        return Err(QemuError::io(err));
    }
    if !cpio_out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: "cpio".to_string(),
            code: cpio_out.status.code(),
            detail: String::from_utf8_lossy(&cpio_out.stderr).trim().to_string(),
        });
    }
    if !gzip_out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: "gzip".to_string(),
            code: gzip_out.status.code(),
            detail: String::from_utf8_lossy(&gzip_out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

fn collect_relative_paths(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> QemuResult<()> {
    let full = if rel == Path::new(".") {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    out.push(rel.to_path_buf());
    let meta = fs::symlink_metadata(&full).map_err(|err| QemuError::io_path(&full, err))?;
    if !meta.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&full).map_err(|err| QemuError::io_path(&full, err))? {
        let entry = entry.map_err(|err| QemuError::io_path(&full, err))?;
        let child_rel = if rel == Path::new(".") {
            PathBuf::from(entry.file_name())
        } else {
            rel.join(entry.file_name())
        };
        let child_meta =
            fs::symlink_metadata(entry.path()).map_err(|err| QemuError::io_path(entry.path(), err))?;
        if child_meta.is_dir() {
            collect_relative_paths(root, &child_rel, out)?;
        } else {
            out.push(child_rel);
        }
    }
    Ok(())
}

fn require_tool(name: &'static str) -> QemuResult<PathBuf> {
    if let Ok(found) = which::which(name) {
        return Ok(found);
    }
    for cand in bundled_rel_paths(&["bin", "libexec/qemuplay"]) {
        let p = cand.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    for sbin in ["/usr/sbin", "/sbin"] {
        let p = Path::new(sbin).join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(QemuError::MissingHostTool { tool: name })
}

fn run_checked(cmd: &mut Command, program: &str) -> QemuResult<()> {
    let out = cmd.output().map_err(QemuError::io)?;
    if !out.status.success() {
        return Err(QemuError::ExternalCommand {
            program: program.to_string(),
            code: out.status.code(),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_verification_matches_and_rejects_mismatch() {
        let tmp = tempdir().expect("tempdir");
        let file = tmp.path().join("sample.bin");
        fs::write(&file, b"qemuplay").expect("write");

        let digest = sha256_file(&file).expect("digest");
        assert!(verify_sha256(&file, &digest).expect("verify ok"));
        assert!(!verify_sha256(&file, "0000").expect("verify mismatch"));
    }

    #[test]
    fn gki61_module_list_has_14_unique_virtio_modules() {
        assert_eq!(REQUIRED_GKI61_MODULES.len(), 14);
        let mut sorted = REQUIRED_GKI61_MODULES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 14);
        assert!(REQUIRED_GKI61_MODULES.contains(&"virtio_snd.ko"));
        assert!(REQUIRED_GKI61_MODULES.contains(&"virtio-rng.ko"));
        assert!(REQUIRED_GKI61_MODULES.contains(&"virtio_input.ko"));
    }

    #[test]
    fn init_patch_injects_modules_hardening_nop_guards_and_excludes_vendor_build_prop() {
        let fake_init = "\
device_information()\n{\n\techo orig\n}\n\
cd /\nwhile :; do\n\tcheck_root /dev/sda\n\techo -n .\ndone\n\
bliss_feature\ndevice_information\n\
exec ${SWITCH:-switch_root} /android /init\n";
        let patch = InitrdPatchConfig {
            extra_device_props: vec![("ro.custom.flag".to_string(), "1".to_string())],
            idc_files: vec![(
                "Vendor_0627_Product_0003.idc".to_string(),
                "touch.deviceType = touchScreen\n".to_string(),
            )],
        };
        let once = patch_bliss16_init_script(fake_init, &patch).expect("patch once");

        // Function definition must remain untouched; only the call site is replaced.
        assert!(once.contains("device_information()\n{\n\techo orig\n}"));
        assert!(once.contains(INIT_PATCH_MARKER));
        assert!(once.contains("if [ ! -d /sys/bus/virtio/drivers/virtio_blk ]; then"));
        assert!(once.contains("insmod /gki-mods/virtio_snd.ko"));
        assert!(QP_POST_BOOT_SCRIPT.contains("tcp_congestion_control"));
        assert!(QP_POST_BOOT_SCRIPT.contains("cached_apps_freezer enabled"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/dev/block/zram0"));
        assert!(QP_POST_BOOT_SCRIPT.contains("cpu.uclamp.min"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/sys/block/vd*/queue"));
        assert!(once.contains("mount -t erofs -o ro /dev/vdb /sfs"));
        assert!(once.contains("[ -x /sfs/init ] && mount --move /sfs /android; then"));
        assert!(once.contains("elif [ -f /sfs/system.img ]; then"));

        // Dynamic Android 13 profile script, Vulkan proxy setup, and foreground watcher.
        assert!(once.contains("/gki-mods/qp_profile_apply.sh"));
        assert!(once.contains("vulkan.adreno64.so"));
        assert!(once.contains("vulkan.adreno32.so"));
        assert!(once.contains("mounted Adreno Vulkan proxy"));
        assert!(once.contains("ro.custom.flag=1"));
        assert!(once.contains("if ! grep -q \"QP_DEV_ADB=1\" /proc/cmdline; then"));
        assert!(once.contains("echo \"ro.adb.secure=1\" >> /tmp/device.prop"));
        assert!(once.contains("echo \"persist.sys.usb.config=none\" >> /tmp/device.prop"));
        assert!(once.contains("/gki-idc/*.idc"));

        // Guarded 6-byte NOP patch targets and chmod 0644.
        for (src, dst, off, expected) in GUARDED_NOP6_PATCHES {
            assert!(once.contains(&format!(
                "qp_patch_so_nop6 \"{src}\" \"{dst}\" {off} \"{expected}\""
            )));
        }
        assert!(once.contains("busybox od -An -tx1 -j \"$off\" -N 6 \"$src\""));
        assert!(once.contains("busybox printf '\\220\\220\\220\\220\\220\\220'"));
        assert!(once.contains("busybox chmod 0644 \"$dst\""));
        assert!(once.contains("909090909090"));

        // Android init property trigger notifying QemuPlay over serial without ADB.
        assert!(once.contains("on property:sys.boot_completed=1"));
        assert!(once.contains("QP_BOOT_COMPLETED sys.boot_completed=1"));
        assert!(once.contains("service qp_proc_spoof /system/bin/sh /data/local/tmp/qp_proc_spoof.sh"));
        assert!(once.contains("exec_start qp_proc_spoof"));
        assert!(once.contains("service qp_fg_watch /system/bin/sh /data/local/tmp/qp_fg_watch.sh"));
        assert!(once.contains("start qp_fg_watch"));
        assert!(once.contains("qp_bootanimation.zip"));
        assert!(once.contains("/android/system/media/bootanimation.zip"));
        assert!(once.contains("QemuPlayLauncherOverlay.apk"));
        assert!(once.contains("QemuPlaySettingsOverlay.apk"));
        assert!(once.contains("QemuPlayFrameworkOverlay.apk"));
        assert!(once.contains("/android/system/product/overlay"));
        assert!(once.contains("mounted QemuPlay RRO overlays"));
        assert!(once.contains("qp_wallpaper.png"));
        assert!(once.contains("qp_wallpaper_gen"));
        assert!(once.contains("qp_emblem.png"));
        assert!(once.contains(".qp_wallpaper_state"));
        assert!(once.contains("QP_BRIDGE=teto"));
        assert!(once.contains("ro.dalvik.vm.native.bridge=libqp_bridge.so"));
        assert!(once.contains("ro.dalvik.vm.isa.arm=x86"));
        assert!(once.contains("ro.product.cpu.abilist=x86_64,arm64-v8a,x86,armeabi-v7a,armeabi"));
        assert!(once.contains("ro.product.cpu.abilist32=x86,armeabi-v7a,armeabi"));
        assert!(once.contains("ro.berberis.flags=android-mmap-noreserve,disable-ir-check"));
        assert!(once.contains("log.tag.berberis=W"));
        assert!(once.contains("persist.log.tag.berberis=W"));
        assert!(once.contains("log.tag.android.hardware.thermal@2.0-service.intel=S"));
        assert!(once.contains("libndk_translation_iso.so"));
        assert!(once.contains("ndk64/linker64"));
        assert!(once.contains("ld.config.ndk64.txt"));
        assert!(once.contains("QP_BRIDGE_RULES="));
        assert!(once.contains("qp_proc_spoof.sh"));
        assert!(once.contains("qp_post_boot.sh"));
        assert!(once.contains("qp_fg_watch.sh"));
        assert!(once.contains("qp_poweroff.sh"));
        assert!(once.contains("start qp_poweroff"));
        assert!(QP_POWEROFF_SCRIPT.contains("QP_ACPI_POWEROFF"));
        assert!(QP_POWEROFF_SCRIPT.contains("sys.powerctl shutdown,userrequested"));
        assert!(QP_PROC_SPOOF_SCRIPT.contains("/dev/.qp_realproc"));
        assert!(QP_PROC_SPOOF_SCRIPT.contains("/proc/meminfo"));
        assert!(!QP_PROC_SPOOF_SCRIPT.contains("mount --bind /dev/.qp_mask/cpuinfo /proc/cpuinfo"));
        assert!(QP_PROC_SPOOF_SCRIPT.contains("/linkerconfig/*/ld.config.txt"));
        assert!(QP_POST_BOOT_SCRIPT.contains("locksettings set-disabled true"));
        assert!(QP_POST_BOOT_SCRIPT.contains("MIN_RR="));
        assert!(QP_POST_BOOT_SCRIPT.contains("wm dismiss-keyguard"));
        assert!(QP_POST_BOOT_SCRIPT.contains("dumpsys battery set level 100"));
        assert!(QP_POST_BOOT_SCRIPT.contains("dumpsys battery set ac 1"));
        assert!(QP_POST_BOOT_SCRIPT.contains("dumpsys battery set status 5"));
        assert!(QP_POST_BOOT_SCRIPT.contains("dumpsys battery set health 2"));
        let lvl_pos = QP_POST_BOOT_SCRIPT.find("dumpsys battery set level 100").expect("battery level");
        let ac_pos = QP_POST_BOOT_SCRIPT.find("dumpsys battery set ac 1").expect("battery ac");
        let pres_pos = QP_POST_BOOT_SCRIPT.find("dumpsys battery set present 1").expect("battery present");
        assert!(ac_pos < pres_pos && lvl_pos < pres_pos, "must set ac/level before present=1");
        assert!(QP_POST_BOOT_SCRIPT.contains("bat=${BAT_LVL}"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/dev/.qp_realproc/cmdline"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/proc/cmdline"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/proc/modules"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/proc/bus/input/devices"));
        assert!(QP_POST_BOOT_SCRIPT.contains("window_animation_scale 0"));
        assert!(QP_POST_BOOT_SCRIPT.contains("org.blissroms.aboutbliss"));
        assert!(QP_POST_BOOT_SCRIPT.contains("org.lineageos.updater"));
        assert!(QP_POST_BOOT_SCRIPT.contains("org.blisslabs.blissos.backgrounds"));
        assert!(QP_POST_BOOT_SCRIPT.contains(".qp_grid_v1"));
        assert!(QP_POST_BOOT_SCRIPT.contains("com.android.launcher3.grid_control/default_grid"));
        assert!(QP_POST_BOOT_SCRIPT.contains("name:s:6_by_5"));
        assert!(QP_POST_BOOT_SCRIPT.contains(".qp_notif_defaults_v1"));
        assert!(QP_POST_BOOT_SCRIPT.contains("heads_up_notifications_enabled 0"));
        assert!(QP_POST_BOOT_SCRIPT.contains("notification_bubbles 0"));
        assert!(QP_POST_BOOT_SCRIPT.contains("settings delete system notification_sound"));
        assert!(QP_POST_BOOT_SCRIPT.contains("notification_sound_set 1"));
        assert!(QP_POST_BOOT_SCRIPT.contains("cmd media_session volume --stream 5 --set 0"));
        assert!(QP_POST_BOOT_SCRIPT.contains("hu=${HU_VAL}"));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_FG_APP="));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_APP_ICON_BEGIN="));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_APP_STOPPED="));
        assert!(QP_FG_WATCH_SCRIPT.contains("--serial-rx \"$QP_CTRL_DEV\""));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_CTRL_FIFO=\"/dev/.qp_ctrl_tx\""));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_CMD:STOP:"));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_CMD:VOL:*)"));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_IME="));
        assert!(!QP_FG_WATCH_SCRIPT.contains("dumpsys input_method"));
        assert!(QP_FG_WATCH_SCRIPT.contains("qemuplay.ctrl"));
        assert!(QP_FG_WATCH_SCRIPT.contains("/sys/class/virtio-ports/"));
        assert!(QP_FG_WATCH_SCRIPT.contains("--meminfo-loop"));
        assert!(QP_FG_WATCH_SCRIPT.contains("ICON_SENT_SET"));
        assert!(QP_FG_WATCH_SCRIPT.contains("qp_apk_label"));
        assert!(QP_FG_WATCH_SCRIPT.contains("FallbackHome"));
        assert!(QP_FG_WATCH_SCRIPT.contains("\"Splash Screen \"*"));
        let serial_rx_pos = QP_FG_WATCH_SCRIPT
            .find("--serial-rx \"$QP_CTRL_DEV\"")
            .expect("serial-rx launcher");
        let init_dump_pos = QP_FG_WATCH_SCRIPT
            .find("win_dump=$(dumpsys window displays")
            .expect("initial foreground snapshot");
        let logcat_pos = QP_FG_WATCH_SCRIPT
            .find("logcat -b events -T 1")
            .expect("logcat events loop");
        assert!(
            serial_rx_pos < init_dump_pos && init_dump_pos < logcat_pos,
            "initial dumpsys snapshot must run after background subshells and immediately before logcat"
        );
        assert!(QP_FG_WATCH_SCRIPT.contains("LAST_PKG_FILE=\"/dev/.qp_fg_last\""));
        assert!(!QP_FG_WATCH_SCRIPT.contains("sleep 0.05"));
        assert!(QP_FG_WATCH_SCRIPT.contains("QP_VOL_FIFO=\"/dev/.qp_music_vol_fifo\""));
        assert_eq!(
            QP_PROC_SPOOF_SCRIPT.matches("compaction_proactiveness").count(),
            1,
            "duplicate sysctls must be removed from QP_PROC_SPOOF_SCRIPT"
        );
        assert!(QP_PROC_SPOOF_SCRIPT.contains("echo \"${_bg_start}-${_last}\" > /dev/cpuset/background/cpus"));
        assert!(QP_PROC_SPOOF_SCRIPT.contains("/proc/irq/${_irq}/smp_affinity"));
        assert!(QP_POST_BOOT_SCRIPT.contains("echo \"${_bg_start}-${_last}\" > /dev/cpuset/background/cpus"));
        assert!(QP_POST_BOOT_SCRIPT.contains("/proc/irq/${_irq}/smp_affinity"));
        assert_eq!(INITRD_SCHEMA_VERSION, 42);
        assert_eq!(INITRD_SCHEMA_MARKER_REL, "gki-mods/.qp_initrd_v42");
        assert!(once.contains("if [ \"$_qp_sf_fps\" -gt 240 ]; then"));
        assert!(once.contains("qp_patch_exec_bytes11 \"/android/system/bin/surfaceflinger\""));
        assert!(QP_POST_BOOT_SCRIPT.contains("USER_PREF_MATCHES=1"));
        assert!(QP_POST_BOOT_SCRIPT.contains("VID_W_ALIGNED"));
        assert!(once.contains("qp_apk_label"));
        assert!(once.contains("stop adbd"));
        let ov_pos = once
            .find("mounted teto overlayfs on /android/system")
            .expect("teto overlay mount");
        let save_pos = once
            .find("saved stock arm64 libs")
            .expect("stock arm64 bind before overlayfs");
        assert!(save_pos < ov_pos, "must save stock arm64 libs before overlayfs");
        let bliss_pos = once.find("\nbliss_feature\n").expect("bliss_feature call");
        assert!(
            ov_pos < bliss_pos,
            "teto overlayfs must mount before bliss_feature so fakeboot.xml stays visible"
        );
        let vk_pos = once
            .find("mounted Adreno Vulkan proxy")
            .expect("vulkan proxy mount");
        let prof_pos = once
            .find(". /gki-mods/qp_profile_apply.sh")
            .expect("profile apply call");
        assert!(vk_pos < prof_pos, "vulkan proxy must mount before profile apply picks VK_HAL");
        assert!(once.contains("    setprop persist.sys.usb.config none"));
        assert!(once.contains("    class late_start"));
        assert!(once.contains("    write /dev/ttyS0 \"QP_BOOT_COMPLETED sys.boot_completed=1\\n\""));
        assert!(!once.contains("for nb_bp in system/build.prop system/vendor/build.prop; do"));
        assert!(once.contains("busybox chmod 0700 /android/data/local/tmp/qp_apk_label"));
        assert!(once.contains("export MESA_SHADER_CACHE_MAX_SIZE 1G"));

        let twice = patch_bliss16_init_script(&once, &patch).expect("patch idempotent");
        assert_eq!(once, twice);

        // Older v1/v2-patched scripts must be rejected explicitly rather than silently skipped.
        let v1_script = format!("{INIT_PATCH_MARKER_V1}\n{fake_init}");
        assert!(patch_bliss16_init_script(&v1_script, &patch).is_err());
        let v2_script = format!("{INIT_PATCH_MARKER_V1} v2\n{fake_init}");
        assert!(patch_bliss16_init_script(&v2_script, &patch).is_err());
    }

    #[test]
    fn mkfs_ext4_args_enable_project_and_quota() {
        let args: Vec<String> = mkfs_ext4_userdata_args(Path::new("/tmp/userdata.ext4"))
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let o_pos = args.iter().position(|a| a == "-O").expect("-O flag");
        assert_eq!(args.get(o_pos + 1).map(String::as_str), Some("project,quota"));
        let l_pos = args.iter().position(|a| a == "-L").expect("-L flag");
        assert_eq!(args.get(l_pos + 1).map(String::as_str), Some("QP_DATA"));
    }

    #[test]
    fn ensure_userdata_project_quota_upgrades_legacy_ext4_idempotently() {
        let tmp = tempdir().expect("tempdir");
        let img = tmp.path().join("legacy.ext4");
        let truncate = require_tool("truncate").expect("truncate");
        let mkfs = require_tool("mkfs.ext4").expect("mkfs.ext4");
        let tune2fs = require_tool("tune2fs").expect("tune2fs");

        run_checked(
            Command::new(&truncate).args(["-s", "64M"]).arg(&img),
            "truncate",
        )
        .expect("truncate");
        run_checked(
            Command::new(&mkfs).args(["-q", "-F", "-L", "QP_DATA"]).arg(&img),
            "mkfs.ext4",
        )
        .expect("mkfs legacy");

        assert!(ensure_userdata_project_quota(&img).expect("upgrade"));
        assert!(!ensure_userdata_project_quota(&img).expect("idempotent"));

        let out = Command::new(&tune2fs)
            .arg("-l")
            .arg(&img)
            .output()
            .expect("tune2fs -l");
        let text = String::from_utf8_lossy(&out.stdout);
        let features = text
            .lines()
            .find_map(|l| l.strip_prefix("Filesystem features:"))
            .expect("features line");
        assert!(features.split_whitespace().any(|f| f == "project"));
        assert!(features.split_whitespace().any(|f| f == "quota"));
    }

    #[test]
    fn guarded_nop6_shell_helper_patches_matching_bytes_and_skips_mismatch() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("input.so");
        let dst_ok = tmp.path().join("patched.so");
        let dst_skip = tmp.path().join("skipped.so");
        let mut payload = vec![0x41u8; 64];
        let orig_bytes = [0x0f, 0x85, 0x9b, 0xfc, 0xff, 0xff];
        payload[16..22].copy_from_slice(&orig_bytes);
        fs::write(&src, &payload).expect("write src");

        // Strip `busybox ` when running on a host without busybox installed; stub `mount` so the
        // test verifies file bytes and mode without root privileges.
        let helper = if which::which("busybox").is_ok() {
            QP_PATCH_SO_FN.to_string()
        } else {
            QP_PATCH_SO_FN.replace("busybox ", "")
        };
        let script = format!(
            "mount() {{ return 0; }}\n{helper}\n\
             qp_patch_so_nop6 \"$1\" \"$2\" 16 \"0f859bfcffff\"\n\
             qp_patch_so_nop6 \"$1\" \"$3\" 16 \"deadbeef0000\"\n"
        );
        let status = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("qp-test")
            .arg(&src)
            .arg(&dst_ok)
            .arg(&dst_skip)
            .status()
            .expect("run sh");
        assert!(status.success());

        // Source file must remain untouched; matching dst gets 6x 0x90 and mode 0644.
        assert_eq!(fs::read(&src).expect("read src"), payload);
        let patched = fs::read(&dst_ok).expect("read dst_ok");
        assert_eq!(&patched[..16], &payload[..16]);
        assert_eq!(&patched[16..22], &[0x90; 6]);
        assert_eq!(&patched[22..], &payload[22..]);
        assert_eq!(
            fs::metadata(&dst_ok).expect("meta").permissions().mode() & 0o777,
            0o644
        );
        assert!(!dst_skip.exists());
    }

    #[test]
    fn qp_patch_exec_bytes11_patches_exact_match_with_exec_mode_and_skips_mismatch() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("surfaceflinger");
        let dst_ok = tmp.path().join("surfaceflinger.hfr");
        let dst_skip = tmp.path().join("surfaceflinger.skip");
        let mut payload = vec![0x42u8; 64];
        let orig_bytes = [0xb9, 0x20, 0xa1, 0x07, 0x00, 0x41, 0xb8, 0xc0, 0xc6, 0x2d, 0x00];
        let want_bytes = [0xb9, 0x50, 0xc3, 0x00, 0x00, 0x41, 0xb8, 0x20, 0xa1, 0x07, 0x00];
        payload[20..31].copy_from_slice(&orig_bytes);
        fs::write(&src, &payload).expect("write src");

        let helper = if which::which("busybox").is_ok() {
            QP_PATCH_SO_FN.to_string()
        } else {
            QP_PATCH_SO_FN.replace("busybox ", "")
        };
        let script = format!(
            "mount() {{ return 0; }}\n{helper}\n\
             qp_patch_exec_bytes11 \"$1\" \"$2\" 20 \"b920a1070041b8c0c62d00\" \
             '\\271\\120\\303\\000\\000\\101\\270\\040\\241\\007\\000' \"b950c3000041b820a10700\"\n\
             qp_patch_exec_bytes11 \"$1\" \"$3\" 20 \"deadbeef00000000000000\" \
             '\\271\\120\\303\\000\\000\\101\\270\\040\\241\\007\\000' \"b950c3000041b820a10700\"\n"
        );
        let status = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("qp-test")
            .arg(&src)
            .arg(&dst_ok)
            .arg(&dst_skip)
            .status()
            .expect("run sh");
        assert!(status.success());

        assert_eq!(fs::read(&src).expect("read src"), payload);
        let patched = fs::read(&dst_ok).expect("read dst_ok");
        assert_eq!(&patched[..20], &payload[..20]);
        assert_eq!(&patched[20..31], &want_bytes);
        assert_eq!(&patched[31..], &payload[31..]);
        assert_eq!(
            fs::metadata(&dst_ok).expect("meta").permissions().mode() & 0o777,
            0o755
        );
        assert!(!dst_skip.exists());
    }

    #[test]
    fn guest_volume_bridge_maps_percent_to_stream_range() {
        let funcs = QP_FG_WATCH_SCRIPT
            .split("# QP_VOLUME_FUNC_BEGIN\n")
            .nth(1)
            .and_then(|s| s.split("# QP_VOLUME_FUNC_END").next())
            .expect("volume helper block");
        let tmp = tempdir().expect("tempdir");
        let target = tmp.path().join("target");
        let script = format!(
            r#"
QP_VOL_TARGET="{}"
{funcs}
qp_set_music_range_from_info '[V] volume is 5 in range [0..25]' || exit 1
qp_music_index_for_pct 0 || exit 2
[ "$QP_VOL_INDEX" = "0" ] || exit 3
qp_music_index_for_pct 20 || exit 4
[ "$QP_VOL_INDEX" = "5" ] || exit 5
qp_music_index_for_pct 50 || exit 6
[ "$QP_VOL_INDEX" = "13" ] || exit 7
qp_music_index_for_pct 100 || exit 8
[ "$QP_VOL_INDEX" = "25" ] || exit 9
qp_write_volume_target 73 || exit 10
qp_write_volume_target 101 && exit 11
qp_write_volume_target abc && exit 12
qp_write_volume_target '' && exit 13
[ "$(cat "$QP_VOL_TARGET")" = "73" ] || exit 14
qp_set_music_range_from_info '[V] volume is 5 in range [1..15]' || exit 15
qp_music_index_for_pct 0 && [ "$QP_VOL_INDEX" = "1" ] || exit 16
qp_music_index_for_pct 100 && [ "$QP_VOL_INDEX" = "15" ] || exit 17
qp_set_music_range_from_info 'garbage' && exit 18
[ "$QP_VOL_MIN" = "1" ] && [ "$QP_VOL_MAX" = "15" ] || exit 19
"#,
            target.display()
        );
        let out = Command::new("sh")
            .args(["-c", &script])
            .output()
            .expect("run volume helper test");
        assert!(
            out.status.success(),
            "volume helper failed: status={:?} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read_to_string(&target).unwrap().trim(), "73");

        // Verify event-driven FIFO wakeups apply updated volume without polling.
        let fifo = tmp.path().join("vol.fifo");
        let log = tmp.path().join("cmd.log");
        let fifo_script = format!(
            r#"
QP_VOL_TARGET="{}"
QP_VOL_FIFO="{}"
LOG="{}"
mkfifo "$QP_VOL_FIFO" || exit 20
{funcs}
cmd() {{
    if [ "$5" = "--get" ]; then
        echo '[V] volume is 5 in range [0..25]'
        return 0
    fi
    if [ "$5" = "--set" ]; then
        echo "$6" >> "$LOG"
        return 0
    fi
    return 1
}}
qp_write_volume_target 40 || exit 21
(
    QP_VOL_MIN=""
    QP_VOL_MAX=""
    _last_idx=""
    qp_apply_volume_now() {{
        _target=""
        [ -r "$QP_VOL_TARGET" ] && IFS= read -r _target < "$QP_VOL_TARGET"
        case "$_target" in ''|*[!0-9]*) return 1 ;; esac
        [ "$_target" -le 100 ] || return 1
        if [ -z "$QP_VOL_MIN" ] || [ -z "$QP_VOL_MAX" ]; then
            _info=$(cmd media_session volume --stream 3 --get)
            qp_set_music_range_from_info "$_info" || {{ QP_VOL_MIN=0; QP_VOL_MAX=25; }}
        fi
        qp_music_index_for_pct "$_target" || return 1
        if [ "$QP_VOL_INDEX" != "$_last_idx" ]; then
            cmd media_session volume --stream 3 --set "$QP_VOL_INDEX" || return 1
            _last_idx="$QP_VOL_INDEX"
        fi
        return 0
    }}
    exec 3<>"$QP_VOL_FIFO"
    qp_apply_volume_now || exit 22
    while IFS= read -r _wake <&3; do
        [ "$_wake" = "QUIT" ] && break
        qp_apply_volume_now || true
    done
) &
_wpid=$!
_wait=0
while [ ! -s "$LOG" ] && [ "$_wait" -lt 50 ]; do
    sleep 0.01 2>/dev/null || sleep 1
    _wait=$((_wait + 1))
done
qp_write_volume_target 60 || exit 23
qp_write_volume_target 80 || exit 24
qp_write_volume_target 100 || exit 25
printf 'QUIT\n' 1<>"$QP_VOL_FIFO"
wait "$_wpid"
"#,
            target.display(),
            fifo.display(),
            log.display(),
        );
        let fifo_out = Command::new("sh")
            .args(["-c", &fifo_script])
            .output()
            .expect("run fifo volume bridge test");
        assert!(
            fifo_out.status.success(),
            "fifo volume worker failed: status={:?} stderr={}",
            fifo_out.status.code(),
            String::from_utf8_lossy(&fifo_out.stderr)
        );
        let applied: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(applied.first().map(String::as_str), Some("10"));
        assert_eq!(applied.last().map(String::as_str), Some("25"));
    }

    #[test]
    fn initrd_schema_marker_triggers_rebuild_when_missing() {
        let tmp = tempdir().expect("tempdir");
        let missing = tmp.path().join("missing.img");
        assert!(initrd_needs_rebuild(&missing));

        let cpio = require_tool("cpio").expect("cpio");
        let gzip = require_tool("gzip").expect("gzip");

        let old_dir = tmp.path().join("old");
        fs::create_dir_all(old_dir.join("gki-mods")).expect("mkdir old");
        let old_img = tmp.path().join("old.img");
        pack_dir_to_cpio_gzip(&old_dir, &cpio, &gzip, &old_img).expect("pack old");
        assert!(initrd_needs_rebuild(&old_img));

        let new_dir = tmp.path().join("new");
        fs::create_dir_all(new_dir.join("gki-mods")).expect("mkdir new");
        fs::write(
            new_dir.join(INITRD_SCHEMA_MARKER_REL),
            format!("{INITRD_SCHEMA_VERSION}\n"),
        )
        .expect("write marker");
        let new_img = tmp.path().join("new.img");
        pack_dir_to_cpio_gzip(&new_dir, &cpio, &gzip, &new_img).expect("pack new");
        assert!(!initrd_needs_rebuild(&new_img));
    }

    #[test]
    fn profile_apply_and_shell_scripts_are_valid_posix_sh() {
        let profile_script = generate_profile_apply_script();
        for preset in DeviceProfileCatalog::presets_for(33) {
            assert!(profile_script.contains(preset.id));
            assert!(profile_script.contains(preset.fingerprint));
            assert!(profile_script.contains(preset.gl_renderer));
            assert!(profile_script.contains(preset.soc_model));
            assert!(profile_script.contains(preset.security_patch));
        }
        assert!(profile_script.contains("T-Mobile"));
        assert!(profile_script.contains("310260"));
        assert!(profile_script.contains("America/New_York"));
        assert!(profile_script.contains("ro.kernel.qemu=0"));
        assert!(profile_script.contains("ro.boot.qemu=0"));
        assert!(profile_script.contains("QP_VSYNC_OFFSET_NS=\"500000\""));
        assert!(profile_script.contains("QP_VSYNC_OFFSET_NS=\"100000\""));
        assert!(profile_script.contains("ro.surface_flinger.vsync_event_phase_offset_ns=$QP_VSYNC_OFFSET_NS"));
        assert!(profile_script.contains("ro.surface_flinger.vsync_sf_event_phase_offset_ns=$QP_VSYNC_OFFSET_NS"));
        assert!(profile_script.contains("debug.sf.use_phase_offsets_as_durations=0"));
        assert!(profile_script.contains("debug.sf.high_fps_early_phase_offset_ns=$QP_VSYNC_OFFSET_NS"));
        assert!(profile_script.contains("debug.sf.high_fps_late_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS"));
        assert!(profile_script.contains("debug.sf.high_fps_late_sf_phase_offset_ns=$QP_VSYNC_OFFSET_NS"));
        assert!(profile_script.contains("debug.sf.latch_unsignaled=1"));
        assert!(profile_script.contains("debug.sf.enable_gl_backpressure=0"));
        assert!(profile_script.contains("debug.sf.auto_latch_unsignaled=true"));
        assert!(profile_script.contains("debug.sf.predict_hwc_composition_strategy=0"));
        assert!(profile_script.contains("ro.input.resampling=0"));
        assert!(profile_script.contains("dalvik.vm.heapsize=$QP_HEAP_SIZE"));
        assert!(profile_script.contains("QP_HEAP_SIZE=\"512m\""));
        assert!(profile_script.contains("QP_HEAP_GROWTH=\"384m\""));
        assert!(profile_script.contains("ro.sf.disable_blurs=1"));
        assert!(profile_script.contains("pm.dexopt.install=speed-profile"));
        assert!(profile_script.contains("ro.dalvik.vm.isa.arm64"));
        assert!(profile_script.contains("ro.csc.country_code=$P_REGION"));
        assert!(profile_script.contains("RAM_KB=$P_RAM_KB"));
        assert!(profile_script.contains("CPU_CORES=$P_CPU_CORES"));
        assert!(profile_script.contains("system/etc/cpuinfo.arm64.txt"));
        let sys_bp_sec = profile_script
            .split("tmpnb=\"/tmp/bp_system_build.prop\"")
            .nth(1)
            .expect("system/build.prop section");
        let sys_bp_end = sys_bp_sec.find("system/vendor/build.prop").expect("end of system/build.prop");
        assert!(!sys_bp_sec[..sys_bp_end].contains("ro\\.product\\.[a-z0-9_.]*brand"));
        assert!(!sys_bp_sec[..sys_bp_end].contains("ro\\.build\\.type"));
        assert!(!sys_bp_sec[..sys_bp_end].contains("ro\\.debuggable"));

        // Wildcard fallback must appear after all specific preset/carrier branches.
        let s23_pos = profile_script.find("    galaxy_s23_ultra_a13)").expect("s23 arm");
        let op9_pos = profile_script.find("    oneplus_9_pro_a13)").expect("op9 arm");
        let def_pos = profile_script.find("    rog_phone_5_a13|*)").expect("default preset arm");
        assert!(s23_pos < def_pos && op9_pos < def_pos);
        let c_def_pos = profile_script.find("    310260|*)").expect("default carrier arm");
        for c in DeviceProfileCatalog::CARRIERS.iter().skip(1) {
            let pos = profile_script
                .find(&format!("    {})", c.code))
                .expect("non-default carrier arm");
            assert!(pos < c_def_pos, "carrier {} must precede default wildcard", c.code);
        }

        // Execute the generated preset case dispatch in POSIX sh for every preset + fallback.
        let case_start = profile_script
            .find("case \"$QP_PROFILE\" in\n")
            .expect("case start");
        let case_end = profile_script[case_start..]
            .find("esac\n")
            .expect("case end")
            + case_start
            + "esac\n".len();
        let case_block = &profile_script[case_start..case_end];
        for (input_id, expected_model) in [
            ("rog_phone_5_a13", "ASUS_I005DA"),
            ("galaxy_s23_ultra_a13", "SM-S918B"),
            ("oneplus_9_pro_a13", "LE2123"),
            ("unknown_profile", "ASUS_I005DA"),
        ] {
            let snippet = format!("QP_PROFILE=\"{input_id}\"\n{case_block}\necho \"$P_MODEL\"\n");
            let out = Command::new("sh")
                .args(["-c", &snippet])
                .output()
                .expect("run case block");
            assert!(out.status.success());
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected_model,
                "preset {input_id} resolved wrong model"
            );
        }

        for target in HARDENED_BUILD_PROP_TARGETS {
            assert!(profile_script.contains(target));
        }

        let tmp = tempdir().expect("tempdir");
        for (name, body) in [
            ("qp_profile_apply.sh", profile_script.as_str()),
            ("qp_proc_spoof.sh", QP_PROC_SPOOF_SCRIPT),
            ("qp_post_boot.sh", QP_POST_BOOT_SCRIPT),
            ("qp_fg_watch.sh", QP_FG_WATCH_SCRIPT),
        ] {
            let p = tmp.path().join(name);
            fs::write(&p, body).expect("write script");
            let out = Command::new("sh")
                .args(["-n"])
                .arg(&p)
                .output()
                .expect("sh -n");
            assert!(
                out.status.success(),
                "{name} syntax error: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn compile_qp_vk_shim_produces_valid_64_and_32_bit_sos() {
        if which::which("clang").is_err() || which::which("ld.lld").is_err() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        for (triple, name) in [
            ("x86_64-linux-android33", "vulkan.adreno64.so"),
            ("i686-linux-android33", "vulkan.adreno32.so"),
        ] {
            let out = tmp.path().join(name);
            compile_qp_vk_shim(triple, &out).unwrap_or_else(|e| panic!("compile {name}: {e}"));
            assert!(out.is_file());
            let nm = Command::new("readelf")
                .args(["-Ws"])
                .arg(&out)
                .output()
                .expect("readelf");
            let txt = String::from_utf8_lossy(&nm.stdout);
            assert!(txt.contains("HMI"), "{name} missing HMI");
            assert!(
                txt.contains("vk_icdGetInstanceProcAddr"),
                "{name} missing vk_icdGetInstanceProcAddr"
            );
            assert!(
                txt.contains("vk_icdNegotiateLoaderICDInterfaceVersion"),
                "{name} missing vk_icdNegotiateLoaderICDInterfaceVersion"
            );
        }
    }

    #[test]
    fn compile_qp_bridge_produces_valid_so() {
        if which::which("clang").is_err() || which::which("ld.lld").is_err() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let out = tmp.path().join("libqp_bridge.so");
        compile_qp_bridge(&out).expect("compile qp_bridge.c");
        assert!(out.is_file());
        let nm = Command::new("readelf")
            .args(["-Ws"])
            .arg(&out)
            .output()
            .expect("readelf");
        let txt = String::from_utf8_lossy(&nm.stdout);
        assert!(txt.contains("NativeBridgeItf"), "missing NativeBridgeItf export");
        assert!(txt.contains(" 168 "), "NativeBridgeItf must be 168 bytes");
    }

    #[test]
    fn compile_qp_apk_label_extracts_compressed_apk_label() {
        if which::which("gcc").is_err() && which::which("cc").is_err() && which::which("clang").is_err() {
            return;
        }
        let Ok(py) = which::which("python3") else {
            return;
        };
        let tmp = tempdir().expect("tempdir");
        let bin = tmp.path().join("qp_apk_label");
        compile_qp_apk_label(&bin).expect("compile qp_apk_label.c");

        // Build minimal AXML with direct UTF-8 android:label="Standoff 2".
        let strings = ["label", "application", "Standoff 2"];
        let mut offsets = Vec::new();
        let mut payload = Vec::new();
        for s in strings {
            offsets.push(payload.len() as u32);
            payload.push(s.encode_utf16().count() as u8);
            payload.push(s.len() as u8);
            payload.extend_from_slice(s.as_bytes());
            payload.push(0);
        }
        while payload.len() % 4 != 0 {
            payload.push(0);
        }
        let str_start = 28 + offsets.len() * 4;
        let pool_size = str_start + payload.len();
        let mut pool = Vec::new();
        pool.extend_from_slice(&0x0001u16.to_le_bytes());
        pool.extend_from_slice(&28u16.to_le_bytes());
        pool.extend_from_slice(&(pool_size as u32).to_le_bytes());
        pool.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        pool.extend_from_slice(&(1u32 << 8).to_le_bytes());
        pool.extend_from_slice(&(str_start as u32).to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        for off in offsets {
            pool.extend_from_slice(&off.to_le_bytes());
        }
        pool.extend_from_slice(&payload);

        let mut rmap = Vec::new();
        rmap.extend_from_slice(&0x0180u16.to_le_bytes());
        rmap.extend_from_slice(&8u16.to_le_bytes());
        rmap.extend_from_slice(&12u32.to_le_bytes());
        rmap.extend_from_slice(&0x0101_0001u32.to_le_bytes());

        let mut elem = Vec::new();
        elem.extend_from_slice(&0x0102u16.to_le_bytes());
        elem.extend_from_slice(&16u16.to_le_bytes());
        elem.extend_from_slice(&56u32.to_le_bytes());
        elem.extend_from_slice(&1u32.to_le_bytes());
        elem.extend_from_slice(&u32::MAX.to_le_bytes());
        elem.extend_from_slice(&u32::MAX.to_le_bytes());
        elem.extend_from_slice(&1u32.to_le_bytes()); // "application"
        elem.extend_from_slice(&20u16.to_le_bytes());
        elem.extend_from_slice(&20u16.to_le_bytes());
        elem.extend_from_slice(&1u16.to_le_bytes());
        elem.extend_from_slice(&[0u8; 6]);
        elem.extend_from_slice(&u32::MAX.to_le_bytes());
        elem.extend_from_slice(&0u32.to_le_bytes()); // "label"
        elem.extend_from_slice(&u32::MAX.to_le_bytes());
        elem.extend_from_slice(&8u16.to_le_bytes());
        elem.push(0);
        elem.push(0x03); // TYPE_STRING
        elem.extend_from_slice(&2u32.to_le_bytes()); // "Standoff 2"

        let total = 8 + pool.len() + rmap.len() + elem.len();
        let mut axml = Vec::new();
        axml.extend_from_slice(&0x0003u16.to_le_bytes());
        axml.extend_from_slice(&8u16.to_le_bytes());
        axml.extend_from_slice(&(total as u32).to_le_bytes());
        axml.extend_from_slice(&pool);
        axml.extend_from_slice(&rmap);
        axml.extend_from_slice(&elem);

        let xml_path = tmp.path().join("AndroidManifest.xml");
        let apk = tmp.path().join("sample.apk");
        fs::write(&xml_path, &axml).expect("write axml");
        let status = Command::new(&py)
            .args([
                "-c",
                "import sys, zipfile; z=zipfile.ZipFile(sys.argv[1],'w',zipfile.ZIP_DEFLATED); z.write(sys.argv[2],'AndroidManifest.xml'); z.close()",
            ])
            .arg(&apk)
            .arg(&xml_path)
            .status()
            .expect("pack apk");
        assert!(status.success());

        let out = Command::new(&bin)
            .arg(&apk)
            .arg("ru")
            .output()
            .expect("run qp_apk_label");
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Standoff 2");

        // Verify --icon mode extracts a valid PNG icon encoded as base64 lines.
        let icon_apk = tmp.path().join("with_icon.apk");
        let icon_status = Command::new(&py)
            .args([
                "-c",
                r#"
import struct, sys, zipfile
def sp_utf8(strs):
    offs, pay = [], bytearray()
    for s in strs:
        b = s.encode('utf-8')
        offs.append(len(pay))
        pay += bytes([len(s), len(b)]) + b + b'\x00'
    while len(pay) % 4: pay += b'\x00'
    sstart = 28 + len(offs)*4
    size = sstart + len(pay)
    return struct.pack('<HHIIIIII', 1, 28, size, len(strs), 0, 1<<8, sstart, 0) + b''.join(struct.pack('<I', o) for o in offs) + bytes(pay)
pool = sp_utf8(['icon', 'application', 'res/mipmap-xhdpi-v4/ic_launcher.png'])
rmap = struct.pack('<HHII', 0x0180, 8, 12, 0x01010002)
elem = struct.pack('<HHI I I I I HHH HHH I I I H BB I',
    0x0102, 16, 56, 1, 0xffffffff, 0xffffffff, 1, 20, 20, 1, 0, 0, 0,
    0xffffffff, 0, 0xffffffff, 8, 0, 0x01, 0x7f010000)
axml = struct.pack('<HHI', 0x0003, 8, 8+len(pool)+len(rmap)+len(elem)) + pool + rmap + elem
gpool = sp_utf8(['res/mipmap-xhdpi-v4/ic_launcher.png'])
t_hdr = 84
cfg = bytearray(64)
struct.pack_into('<I', cfg, 0, 64)
struct.pack_into('<H', cfg, 14, 320)
entry = struct.pack('<HH', 8, 0) + struct.pack('<I', 0) + struct.pack('<HBB I', 8, 0, 0x03, 0)
t_body = struct.pack('<I', 0) + entry
ttype = struct.pack('<HHIBBHI I', 0x0201, t_hdr, t_hdr+len(t_body), 1, 0, 0, 1, t_hdr+4) + bytes(cfg) + t_body
pkg_name = 'com.test'.encode('utf-16le').ljust(256, b'\x00')
pkg_hdr = 288
pkg = struct.pack('<HHI I', 0x0200, pkg_hdr, pkg_hdr+len(ttype), 0x7f) + pkg_name + struct.pack('<IIIII', 0,0,0,0,0) + ttype
arsc = struct.pack('<HHI I', 0x0002, 12, 12+len(gpool)+len(pkg), 1) + gpool + pkg
png = b'\x89PNG\r\n\x1a\n' + b'\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4'
with zipfile.ZipFile(sys.argv[1], 'w', zipfile.ZIP_DEFLATED) as z:
    z.writestr('AndroidManifest.xml', axml)
    z.writestr('resources.arsc', arsc)
    z.writestr('res/mipmap-xhdpi-v4/ic_launcher.png', png)
"#,
            ])
            .arg(&icon_apk)
            .status()
            .expect("pack icon apk");
        assert!(icon_status.success());

        let icon_out = Command::new(&bin)
            .args(["--icon"])
            .arg(&icon_apk)
            .output()
            .expect("run qp_apk_label --icon");
        assert!(
            icon_out.status.success(),
            "icon stderr={}",
            String::from_utf8_lossy(&icon_out.stderr)
        );
        let b64 = String::from_utf8_lossy(&icon_out.stdout).trim().to_string();
        assert!(b64.starts_with("iVBORw0KGgo"), "unexpected b64={b64}");
    }

    #[test]
    fn compile_qp_wallpaper_gen_renders_valid_adaptive_pngs() {
        if which::which("gcc").is_err() && which::which("cc").is_err() && which::which("clang").is_err() {
            return;
        }
        let Ok(py) = which::which("python3") else {
            return;
        };
        let tmp = tempdir().expect("tempdir");
        let bin = tmp.path().join("qp_wallpaper_gen");
        compile_qp_wallpaper_gen(&bin).expect("compile qp_wallpaper_gen.c");

        let emblem = tmp.path().join("emblem.png");
        fs::write(&emblem, QP_EMBLEM_PNG).expect("write emblem");

        for (w, h) in [(1440u32, 1080u32), (900u32, 1600u32), (2560u32, 1440u32)] {
            let out_png = tmp.path().join(format!("wall_{w}x{h}.png"));
            let out = Command::new(&bin)
                .arg(&emblem)
                .arg(&out_png)
                .arg(w.to_string())
                .arg(h.to_string())
                .output()
                .expect("run qp_wallpaper_gen");
            assert!(
                out.status.success(),
                "{w}x{h} failed: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let meta = fs::metadata(&out_png).expect("stat generated png");
            assert!(meta.len() > 20_000, "{w}x{h} png unexpectedly tiny: {}", meta.len());

            let check = Command::new(&py)
                .args([
                    "-c",
                    r#"
import sys
from PIL import Image
p, ew, eh = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
im = Image.open(p).convert("RGB")
assert im.size == (ew, eh), f"bad size {im.size}"
cx, cy = ew // 2, int(eh * 0.47)
# Check bright emblem pixels exist centered near (cx, cy)
box = im.crop((cx - ew // 6, cy - eh // 8, cx + ew // 6, cy + eh // 8))
bright = sum(1 for r, g, b in box.getdata() if max(r, g, b) > 150)
assert bright > 500, f"missing centered emblem pixels ({bright})"
# Check corner navy background is dark
cr, cg, cb = im.getpixel((4, 4))
assert max(cr, cg, cb) < 40, f"corner too bright: {(cr, cg, cb)}"
# Check mint top-left dash and violet bottom-right dash
tl = im.crop((0, 0, ew // 6, eh // 6))
mint = sum(1 for r, g, b in tl.getdata() if g > 200 and b > 160 and r < 140)
br = im.crop((ew - ew // 6, eh - eh // 6, ew, eh))
violet = sum(1 for r, g, b in br.getdata() if b > 210 and r > 110 and g < 140)
assert mint >= 60, f"missing mint dash ({mint})"
assert violet >= 60, f"missing violet dash ({violet})"
print(f"OK {ew}x{eh} bright={bright} mint={mint} violet={violet}")
"#,
                ])
                .arg(&out_png)
                .arg(w.to_string())
                .arg(h.to_string())
                .output()
                .expect("verify generated png with PIL");
            assert!(
                check.status.success(),
                "{w}x{h} PIL check failed: stdout={} stderr={}",
                String::from_utf8_lossy(&check.stdout),
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }

    #[test]
    fn archive_entry_safety_rejects_traversal() {
        assert!(is_safe_archive_entry("./userdata.ext4"));
        assert!(is_safe_archive_entry("shared/photo.png"));
        assert!(!is_safe_archive_entry("../escape"));
        assert!(!is_safe_archive_entry("/etc/passwd"));
    }

    #[test]
    fn backup_and_restore_roundtrip_tar_zst() {
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("src_data");
        let archive = tmp.path().join("backup.tar.zst");
        let dst = tmp.path().join("dst_data");
        fs::create_dir_all(&src).expect("mkdir src");
        fs::write(src.join("userdata.txt"), b"hello-android").expect("write");

        backup_userdata_tar_zst(&src, &archive).expect("backup");
        assert!(archive.is_file());
        restore_userdata_tar_zst(&archive, &dst).expect("restore");
        assert_eq!(
            fs::read(dst.join("userdata.txt")).expect("read"),
            b"hello-android"
        );
    }

    #[test]
    fn resolve_kernel_bzimage_prefers_custom_and_falls_back() {
        let tmp = tempdir().expect("tempdir");
        let paths = AppPaths::with_base(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("run"),
        );
        let kdir = paths.kernels_dir();
        fs::create_dir_all(&kdir).expect("mkdir kernels");
        let stock = kdir.join(GKI61_BZIMAGE.filename);
        let custom = kdir.join(QEMUPLAY_KERNEL_FILENAME);
        fs::write(&stock, b"stock").expect("write stock");
        assert_eq!(resolve_kernel_bzimage(&paths), stock);
        fs::write(&custom, b"custom").expect("write custom");
        assert_eq!(resolve_kernel_bzimage(&paths), custom);
    }

    #[test]
    fn resolve_a17_kernel_bzimage_prefers_custom_and_falls_back() {
        let tmp = tempdir().expect("tempdir");
        let paths = AppPaths::with_base(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("run"),
        );
        let kdir = paths.kernels_dir();
        fs::create_dir_all(&kdir).expect("mkdir kernels");
        let stock = paths.a17_kernel();
        let custom = kdir.join(QEMUPLAY_A17_KERNEL_FILENAME);
        fs::write(&stock, b"stock").expect("write stock");
        assert_eq!(resolve_a17_kernel_bzimage(&paths), stock);
        fs::write(&custom, b"custom").expect("write custom");
        assert_eq!(resolve_a17_kernel_bzimage(&paths), custom);
    }

    #[test]
    fn resolve_qemu_binary_and_lib_dir_prefer_custom_and_fall_back() {
        let tmp = tempdir().expect("tempdir");
        let paths = AppPaths::with_base(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("run"),
        );
        assert_eq!(
            resolve_qemu_binary(&paths),
            (PathBuf::from("qemu-system-x86_64"), false)
        );
        assert_eq!(resolve_custom_qemu_lib_dir(&paths), None);

        let custom_bin = paths.cache_dir.join(QEMUPLAY_QEMU_REL);
        fs::create_dir_all(custom_bin.parent().expect("bin parent")).expect("mkdir bin");
        fs::write(&custom_bin, b"qemu").expect("write bin");
        assert_eq!(resolve_qemu_binary(&paths), (custom_bin, true));

        let custom_lib = paths.cache_dir.join(QEMUPLAY_LIB_REL);
        fs::create_dir_all(&custom_lib).expect("mkdir lib");
        assert_eq!(resolve_custom_qemu_lib_dir(&paths), None);
        fs::write(custom_lib.join("libvirglrenderer.so.1"), b"so").expect("write so");
        assert_eq!(resolve_custom_qemu_lib_dir(&paths), Some(custom_lib));
    }

    #[test]
    fn compile_qp_libvk2_exports_vk14_and_versioned_camera2ndk_stubs() {
        if which::which("clang").is_err() || which::which("ld.lld").is_err() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let out = tmp.path().join("libvk2.so");
        compile_qp_libvk2(&out).expect("compile libvk2.so");
        assert!(out.is_file());

        let dyn_out = Command::new("readelf")
            .args(["-d"])
            .arg(&out)
            .output()
            .expect("readelf -d");
        assert!(dyn_out.status.success());
        let dyn_text = String::from_utf8_lossy(&dyn_out.stdout);
        assert!(dyn_text.contains("libvk2.so"));
        assert!(!dyn_text.contains("(NEEDED)"));

        let syms_out = Command::new("readelf")
            .args(["-Ws", "--wide"])
            .arg(&out)
            .output()
            .expect("readelf -Ws");
        assert!(syms_out.status.success());
        let syms_text = String::from_utf8_lossy(&syms_out.stdout);
        for sym in [
            "vkCmdBindDescriptorSets2",
            "vkCmdPushConstants2",
            "vkCmdPushDescriptorSet",
            "vkCmdPushDescriptorSet2",
            "vkCmdPushDescriptorSetWithTemplate2",
            "vkCmdSetRenderingAttachmentLocations",
            "vkCmdSetRenderingInputAttachmentIndices",
            "vkCopyImageToImage",
            "vkCopyImageToMemory",
            "vkCopyMemoryToImage",
            "vkGetDeviceImageSubresourceLayout",
            "vkGetImageSubresourceLayout2",
            "vkGetRenderingAreaGranularity",
            "vkMapMemory2",
            "vkTransitionImageLayout",
            "vkUnmapMemory2",
            "ACameraManager_openSharedCamera@@LIBCAMERA2NDK",
        ] {
            assert!(syms_text.contains(sym), "missing symbol {sym} in libvk2.so");
        }
    }

    #[test]
    fn sphal_linkerconfig_fix_moves_system_lib_before_arm_idempotently() {
        let tmp = tempdir().expect("tempdir");
        let lc_dir = tmp.path().join("com.android.media.swcodec");
        fs::create_dir_all(&lc_dir).expect("mkdir");
        let lc = lc_dir.join("ld.config.txt");
        let input = "\
namespace.sphal.search.paths = /odm/${LIB}
namespace.sphal.search.paths += /vendor/${LIB}/hw
namespace.sphal.search.paths += /system/${LIB}/arm
namespace.sphal.search.paths += /system/${LIB}/arm64
namespace.sphal.search.paths += /system/${LIB}
namespace.sphal.asan.search.paths = /vendor/${LIB}
namespace.sphal.asan.search.paths += /data/asan/system/${LIB}/arm
namespace.sphal.asan.search.paths += /system/${LIB}/arm
namespace.sphal.asan.search.paths += /data/asan/system/${LIB}
namespace.sphal.asan.search.paths += /system/${LIB}
";
        fs::write(&lc, input).expect("write ld.config.txt");

        let start = QP_PROC_SPOOF_SCRIPT
            .find("for _lc in /linkerconfig/ld.config.txt /linkerconfig/*/ld.config.txt; do")
            .expect("linkerconfig loop start");
        let end = QP_PROC_SPOOF_SCRIPT[start..]
            .find("\ndone\n")
            .expect("linkerconfig loop end")
            + start
            + "\ndone\n".len();
        let mask_dir = tmp.path().join("mask");
        fs::create_dir_all(&mask_dir).expect("mkdir mask");
        let snippet = QP_PROC_SPOOF_SCRIPT[start..end]
            .replace("/linkerconfig", &tmp.path().display().to_string())
            .replace("/dev/.qp_mask", &mask_dir.display().to_string());

        let run_once = || {
            let st = Command::new("sh")
                .args(["-c", &snippet])
                .status()
                .expect("run awk snippet");
            assert!(st.success());
            fs::read_to_string(&lc).expect("read rewritten ld.config.txt")
        };

        let first = run_once();
        let expected = "\
namespace.sphal.search.paths = /odm/${LIB}
namespace.sphal.search.paths += /vendor/${LIB}/hw
namespace.sphal.search.paths += /system/${LIB}
namespace.sphal.search.paths += /system/${LIB}/arm
namespace.sphal.search.paths += /system/${LIB}/arm64
namespace.sphal.asan.search.paths = /vendor/${LIB}
namespace.sphal.asan.search.paths += /data/asan/system/${LIB}
namespace.sphal.asan.search.paths += /system/${LIB}
namespace.sphal.asan.search.paths += /data/asan/system/${LIB}/arm
namespace.sphal.asan.search.paths += /system/${LIB}/arm
";
        assert_eq!(first, expected);
        assert_eq!(run_once(), expected);
    }

    #[test]
    fn qp_apk_label_meminfo_once_smooths_ramp_and_writes_in_place() {
        let tmp = tempdir().expect("tempdir");
        let bin = tmp.path().join("qp_apk_label");
        compile_qp_apk_label(&bin).expect("compile qp_apk_label");

        let src_hi = tmp.path().join("mem_hi");
        let dst_hi = tmp.path().join("dst_hi");
        fs::write(
            &src_hi,
            "MemTotal:        4194304 kB\nMemFree:          500000 kB\nMemAvailable:    1048576 kB\nBuffers:           12345 kB\n",
        )
        .expect("write hi");
        let st = Command::new(&bin)
            .args([
                "--meminfo-once",
                "8388608",
                src_hi.to_str().unwrap(),
                dst_hi.to_str().unwrap(),
            ])
            .status()
            .expect("run meminfo-once hi");
        assert!(st.success());
        let out_hi = fs::read_to_string(&dst_hi).expect("read dst_hi");
        assert!(out_hi.contains("MemTotal:        8388608 kB\n"), "got: {out_hi}");
        // real_avail=1048576 (at 1 GiB truthfulness threshold) => exact real_avail so lmkd reacts
        assert!(out_hi.contains("MemAvailable:    1048576 kB\n"), "got: {out_hi}");
        assert!(out_hi.contains("Buffers:           12345 kB\n"), "got: {out_hi}");

        let src_lo = tmp.path().join("mem_lo");
        fs::write(
            &src_lo,
            "MemTotal:        4194304 kB\nMemAvailable:     393216 kB\n",
        )
        .expect("write lo");
        let st_lo = Command::new(&bin)
            .args([
                "--meminfo-once",
                "8388608",
                src_lo.to_str().unwrap(),
                dst_hi.to_str().unwrap(),
            ])
            .status()
            .expect("run meminfo-once lo");
        assert!(st_lo.success());
        let out_lo = fs::read_to_string(&dst_hi).expect("read dst_lo");
        // real_avail=393216 < 1048576 => truthful real_avail (no inflated free memory under pressure)
        assert!(out_lo.contains("MemAvailable:     393216 kB\n"), "got: {out_lo}");
        assert!(!out_lo.contains("Buffers:"), "ftruncate must trim shorter rewrite");

        let src_mid = tmp.path().join("mem_mid");
        fs::write(
            &src_mid,
            "MemTotal:        4194304 kB\nMemAvailable:    1572864 kB\n",
        )
        .expect("write mid");
        let st_mid = Command::new(&bin)
            .args([
                "--meminfo-once",
                "8388608",
                src_mid.to_str().unwrap(),
                dst_hi.to_str().unwrap(),
            ])
            .status()
            .expect("run meminfo-once mid");
        assert!(st_mid.success());
        let out_mid = fs::read_to_string(&dst_hi).expect("read dst_mid");
        // real_avail=1572864 (halfway 1..2 GiB), delta=4194304 => avail = 1572864 + 2097152 = 3670016
        assert!(out_mid.contains("MemAvailable:    3670016 kB\n"), "got: {out_mid}");
    }
}
