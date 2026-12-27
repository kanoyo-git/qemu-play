//! BlissOS 20.2 / Android 17. All outputs are staged on the cache filesystem
//! and published atomically so concurrent starts cannot observe partial images.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
mod ndk;

pub const REQUIRED_GKI612_MODULES: [&str; 20] = [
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
    "vmw_vsock_virtio_transport.ko",
    "zsmalloc.ko",
    "zram.ko",
    "rfkill.ko",
    "bluetooth.ko",
    "hci_vhci.ko",
];
pub const INITRD_A17_SCHEMA_VERSION: u32 = 7;
pub const BLUEZ: ArtifactSpec = ArtifactSpec {
    id: "bluez_vhci",
    filename: "bluez-5.88.tar.xz",
    url: "https://www.kernel.org/pub/linux/bluetooth/bluez-5.88.tar.xz",
    size_bytes: 2_486_116,
    sha256: "6952c39eb5f8b0ee712cc50ab3bcff03be17c410dd97ca640f4849d9a1653ba3",
};
const A17_BRIDGE_STAMP: &str = "a17-bridge.v1.sha256";
const A17_GAPPS_STAMP: &str = "a17-gapps.v2.sha256";

fn invalid(msg: impl std::fmt::Display) -> QemuError {
    QemuError::InitrdPatch(format!("Android 17: {msg}"))
}

type Progress<'a> = dyn FnMut(ProvisionProgress) + 'a;

fn stage(cb: &mut Progress, stage: ProvisionStage, path: &Path) {
    cb(ProvisionProgress {
        stage,
        artifact: path.file_name().unwrap().to_string_lossy().into_owned(),
        downloaded_bytes: 0,
        total_bytes: None,
        fraction: 0.0,
    });
}

// A normal launch needs only the finished images. Track both build inputs
// and output metadata so truncated or replaced images are never a cache hit.
fn signature(path: &Path, inputs: &str) -> std::io::Result<String> {
    let m = path.metadata()?;
    Ok(format!(
        "{inputs}:{}:{}:{}",
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ))
}

fn current(image: &Path, stamp: &str, inputs: &str) -> bool {
    let Ok(expected) = signature(image, inputs) else {
        return false;
    };
    fs::read_to_string(image.with_file_name(stamp)).is_ok_and(|s| s == expected)
}

fn publish(tmp: &Path, image: &Path, stamp: &str, inputs: &str) -> QemuResult<()> {
    let marker = tmp.with_file_name(stamp);
    fs::write(&marker, signature(tmp, inputs)?)?;
    fs::rename(tmp, image)?;
    fs::rename(marker, image.with_file_name(stamp))?;
    Ok(())
}

const SYSTEM_STAMP: &str = "system-a17.v1.sha256";
const KERNEL_STAMP: &str = "kernel-a17.v1.sha256";
const PREBUILT_KERNEL_STAMP: &str = "kernel-a17-prebuilt.v1.sha256";
const PREBUILT_KERNEL_INPUT: &str = "prebuilt-a17-kernel-v1";

fn local_teto_a17_so(paths: &AppPaths) -> Option<PathBuf> {
    let p = paths.cache_dir.join("teto/local/libberberis_arm64.so");
    p.is_file().then_some(p)
}

fn bridge_inputs(paths: &AppPaths) -> String {
    let local_tag = local_teto_a17_so(paths)
        .and_then(|p| fs::read(&p).ok())
        .map(|bytes| format!(":local:{:x}", Sha256::digest(&bytes)))
        .unwrap_or_default();
    format!(
        "{}:{}:{:x}{local_tag}",
        TETO_A17_BUNDLE.sha256,
        EMU_API37_SYSIMG.sha256,
        Sha256::digest(QP_BRIDGE_C_SOURCE)
    )
}

pub fn a17_runtime_ready(paths: &AppPaths) -> bool {
    let kernel_ok = current(&paths.a17_kernel(), KERNEL_STAMP, GKI612_BZIMAGE.sha256)
        || current(
            &paths.kernels_dir().join(QEMUPLAY_A17_KERNEL_FILENAME),
            PREBUILT_KERNEL_STAMP,
            PREBUILT_KERNEL_INPUT,
        );
    current(&paths.a17_system(), SYSTEM_STAMP, BLISS20_ISO.sha256)
        && kernel_ok
        && current(&paths.a17_bridge(), A17_BRIDGE_STAMP, &bridge_inputs(paths))
        && current(&paths.a17_gapps(), A17_GAPPS_STAMP, MTG_A17_ZIP.sha256)
        && current(&paths.a17_initrd(), &initrd_stamp(), initrd_inputs())
}

pub(super) fn stamp_prebuilt_outputs(paths: &AppPaths, kernel_path: Option<&Path>) -> QemuResult<()> {
    let write_stamp = |image: &Path, stamp: &str, inputs: &str| -> QemuResult<()> {
        let marker = image.with_file_name(stamp);
        fs::write(&marker, signature(image, inputs)?)?;
        Ok(())
    };
    write_stamp(&paths.a17_system(), SYSTEM_STAMP, BLISS20_ISO.sha256)?;
    write_stamp(&paths.a17_bridge(), A17_BRIDGE_STAMP, &bridge_inputs(paths))?;
    write_stamp(&paths.a17_gapps(), A17_GAPPS_STAMP, MTG_A17_ZIP.sha256)?;
    write_stamp(&paths.a17_initrd(), &initrd_stamp(), initrd_inputs())?;
    let kpath = kernel_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| resolve_a17_kernel_bzimage(paths));
    if kpath.file_name().and_then(|n| n.to_str()) == Some(QEMUPLAY_A17_KERNEL_FILENAME) {
        write_stamp(&kpath, PREBUILT_KERNEL_STAMP, PREBUILT_KERNEL_INPUT)?;
    } else {
        write_stamp(&kpath, KERNEL_STAMP, GKI612_BZIMAGE.sha256)?;
    }
    Ok(())
}

/// Reuse finished caches even when users have removed the source archives.
pub fn ensure_a17_runtime(paths: &AppPaths, cb: &mut Progress) -> QemuResult<()> {
    prepare(paths, cb, false)
}

/// Explicit provisioning always verifies all upstream SHA-256 digests.
pub fn provision_bliss20_gki612(paths: &AppPaths, cb: &mut Progress) -> QemuResult<()> {
    prepare(paths, cb, true)
}

fn prepare(paths: &AppPaths, cb: &mut Progress, verify: bool) -> QemuResult<()> {
    let dir = paths.runtime_cache_dir();
    fs::create_dir_all(&dir)?;
    let lock = File::create(dir.join(".a17.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    if !verify && a17_runtime_ready(paths) {
        return Ok(());
    }
    if prebuilt::try_provision_prebuilt(paths, 37, cb)? {
        cb(ProvisionProgress {
            stage: ProvisionStage::Completed,
            artifact: "initrd-a17-gki612.img".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            fraction: 1.0,
        });
        return Ok(());
    }
    let iso = ensure_artifact(&paths.images_dir(), &BLISS20_ISO, cb)?;
    let kernel = ensure_artifact(&paths.kernels_dir(), &GKI612_BZIMAGE, cb)?;
    fs::write(
        kernel.with_file_name(KERNEL_STAMP),
        signature(&kernel, GKI612_BZIMAGE.sha256)?,
    )?;
    ensure_artifact(&paths.kernels_dir(), &GKI612_INITRAMFS, cb)?;
    if !current(&paths.a17_system(), SYSTEM_STAMP, BLISS20_ISO.sha256)
        || paths.a17_base_initrd().metadata().map(|m| m.len()).ok() != Some(1_858_520)
    {
        stage(cb, ProvisionStage::ExtractingIso, &paths.a17_system());
        let work = tempdir_in(&dir)?;
        let (system, base) = extract_bliss_from_iso(&iso, work.path())?;
        if system.metadata()?.len() != 2_982_305_792 || base.metadata()?.len() != 1_858_520 {
            return Err(invalid("unexpected ISO contents"));
        }
        publish(
            &system,
            &paths.a17_system(),
            SYSTEM_STAMP,
            BLISS20_ISO.sha256,
        )?;
        fs::rename(base, paths.a17_base_initrd())?;
    }
    ensure_a17_dual_bridge(paths, cb)?;
    ensure_a17_gapps_image(paths, cb)?;
    let bluez = ensure_artifact(&paths.images_dir(), &BLUEZ, cb)?;
    ensure_a17_initrd_current(paths, &bluez, cb)?;
    cb(ProvisionProgress {
        stage: ProvisionStage::Completed,
        artifact: "initrd-a17-gki612.img".into(),
        downloaded_bytes: 0,
        total_bytes: None,
        fraction: 1.0,
    });
    Ok(())
}

fn normalize(dir: &Path, bin: &Path) -> QemuResult<u64> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    let mut bytes = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            bytes += normalize(&path, bin)?;
        } else if kind.is_file() {
            let mode = if path.starts_with(bin) || path.extension().is_some_and(|ext| ext == "sh") {
                0o755
            } else {
                0o644
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            bytes += entry.metadata()?.len();
        }
    }
    Ok(bytes)
}

fn pack_ext4(root: &Path, image: &Path, label: &str, min_mb: u64, extra_mb: u64) -> QemuResult<()> {
    let mb = normalize(root, &root.join("system/bin"))?.div_ceil(1024 * 1024);
    File::create(image)?.set_len(min_mb.max(mb + extra_mb) * 1024 * 1024)?;
    let mkfs = require_tool("mkfs.ext4")?;
    let mut cmd = if let Ok(fake) = which::which("fakeroot") {
        let mut cmd = Command::new(fake);
        cmd.arg(mkfs);
        cmd
    } else {
        Command::new(mkfs)
    };
    run_checked(
        cmd.args(["-F", "-m", "0", "-L", label, "-d"])
            .arg(root)
            .arg(image),
        "mkfs.ext4",
    )?;
    run_checked(
        Command::new(require_tool("e2fsck")?).arg("-fn").arg(image),
        "e2fsck",
    )
}

fn ensure_a17_dual_bridge(paths: &AppPaths, cb: &mut Progress) -> QemuResult<()> {
    let bundle = ensure_artifact(&paths.cache_dir.join("teto"), &TETO_A17_BUNDLE, cb)?;
    let zip = ensure_artifact(&paths.images_dir(), &EMU_API37_SYSIMG, cb)?;
    let out = paths.a17_bridge();
    let inputs = bridge_inputs(paths);
    if current(&out, A17_BRIDGE_STAMP, &inputs) {
        return Ok(());
    }
    stage(cb, ProvisionStage::BuildingBridge, &out);
    let work = tempdir_in(paths.runtime_cache_dir())?;
    let root = work.path().join("stage");
    fs::create_dir(&root)?;
    let prefix = TETO_A17_BUNDLE.filename.trim_end_matches(".tar.zst");
    run_checked(
        Command::new(require_tool("bsdtar")?)
            .arg("-xf")
            .arg(bundle)
            .arg("-C")
            .arg(&root)
            .arg("--strip-components=1")
            .arg(format!("{prefix}/system")),
        "bsdtar",
    )?;
    let system = root.join("system");
    if let Some(local_so) = local_teto_a17_so(paths) {
        fs::copy(&local_so, system.join("lib64/libberberis_arm64.so"))?;
    }
    ndk::stage(&zip, &system)?;
    compile_bridge_for(
        &system.join("lib64/libqp_bridge.so"),
        "x86_64-linux-android37",
    )?;
    let tmp = work.path().join("bridge.img");
    pack_ext4(&root, &tmp, "QP_A17_BRIDGE", 96, 32)?;
    publish(&tmp, &out, A17_BRIDGE_STAMP, &inputs)
}

fn include_gapp(path: &Path) -> bool {
    path.starts_with("system")
        && !path.iter().any(|name| {
            matches!(
                name.to_str(),
                Some(
                    "addon.d"
                        | "SetupWizard"
                        | "SetupWizardPrebuilt"
                        | "GmsSetupWizardOverlay.apk"
                        | "Velvet"
                        | "VelvetTitan"
                        | "Wellbeing"
                        | "GoogleRestore"
                        | "wellbeing.xml"
                        | "GoogleCalendarSyncAdapter"
                        | "GoogleContactsSyncAdapter"
                        | "PrebuiltExchange3Google"
                        | "AndroidAutoStub"
                )
            )
        })
}

fn ensure_a17_gapps_image(paths: &AppPaths, cb: &mut Progress) -> QemuResult<()> {
    let zip = ensure_artifact(&paths.images_dir(), &MTG_A17_ZIP, cb)?;
    let out = paths.a17_gapps();
    if current(&out, A17_GAPPS_STAMP, MTG_A17_ZIP.sha256) {
        return Ok(());
    }
    stage(cb, ProvisionStage::BuildingGapps, &out);
    let work = tempdir_in(paths.runtime_cache_dir())?;
    let root = work.path().join("stage");
    let mut archive = zip::ZipArchive::new(File::open(zip)?).map_err(invalid)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(invalid)?;
        let rel = entry
            .enclosed_name()
            .ok_or_else(|| invalid("unsafe GApps path"))?;
        if entry.is_dir() || !include_gapp(&rel) {
            continue;
        }
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap())?;
        std::io::copy(&mut entry, &mut File::create(path)?)?;
    }
    let tmp = work.path().join("gapps.img");
    pack_ext4(&root, &tmp, "QP_A17_GAPPS", 128, 64)?;
    publish(&tmp, &out, A17_GAPPS_STAMP, MTG_A17_ZIP.sha256)
}

const PROPS: &str = include_str!("../../assets/a17/props.sh");
const ADB_OFF: &str = include_str!("../../assets/a17/adb_off.rc");
const INIT: &str = include_str!("../../assets/a17/init.sh");
const VHCI: &str = include_str!("../../assets/a17/qp_vhci.c");
const COMPAT_RC: &str = include_str!("../../assets/a17/compat.rc");
const COMPAT: &str = include_str!("../../assets/a17/compat.sh");
const BINPATCH: &str = include_str!("../../assets/a17/qp_binpatch.c");
const POST: &str = include_str!("../../assets/a17/post_boot.sh");
const PROC: &str = include_str!("../../assets/a17/post_fs.sh");

fn initrd_stamp() -> String {
    format!("initrd-a17.v{INITRD_A17_SCHEMA_VERSION}.sha256")
}

fn initrd_inputs() -> &'static str {
    static DIGEST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DIGEST.get_or_init(|| {
        let mut hash = Sha256::new();
        for input in [
            INIT,
            VHCI,
            COMPAT_RC,
            COMPAT,
            BLUEZ.sha256,
            &REQUIRED_GKI612_MODULES.join(" "),
            PROPS,
            ADB_OFF,
            QP_BOOT_RC,
            QP_WALLPAPER_SCRIPT,
            BINPATCH,
            POST,
            PROC,
            QP_PROC_SPOOF_SCRIPT,
            QP_FG_WATCH_SCRIPT,
            QP_POWEROFF_SCRIPT,
            QP_VK_SHIM_C_SOURCE,
            QP_APK_LABEL_C_SOURCE,
            QP_WALLPAPER_GEN_C_SOURCE,
            BLISS20_ISO.sha256,
            GKI612_INITRAMFS.sha256,
            &profile_script(37),
        ] {
            hash.update(input);
        }
        for asset in [
            QP_EMBLEM_PNG,
            QP_BOOTANIMATION_ZIP,
            QP_OVERLAY_FRAMEWORK_APK,
            QP_OVERLAY_SETTINGS_APK,
            QP_IME_APK,
        ] {
            hash.update(asset);
        }
        hex::encode(hash.finalize())
    })
}

fn ensure_a17_initrd_current(paths: &AppPaths, bluez: &Path, cb: &mut Progress) -> QemuResult<()> {
    let out = paths.a17_initrd();
    let stamp = initrd_stamp();
    let inputs = initrd_inputs();
    if current(&out, &stamp, inputs) {
        return Ok(());
    }
    stage(cb, ProvisionStage::BuildingInitrd, &out);
    let work = tempdir_in(paths.runtime_cache_dir())?;
    let tmp = work.path().join("initrd.img");
    build_a17_gki612_initrd(paths, work.path(), &tmp, bluez)?;
    publish(&tmp, &out, &stamp, inputs)
}

fn patch_init(script: &str) -> QemuResult<String> {
    let dev = "\tbusybox mount -t devtmpfs devtmpfs /dev\n\tmkdir -p /dev/block\n";
    let marker = "# Wait for ROOT to appear";
    if !script.contains(dev) || !script.contains(marker) {
        return Err(invalid("unexpected BlissOS init"));
    }
    let load = format!(
        "{dev}\tif [ ! -d /sys/bus/virtio/drivers/virtio_blk ]; then\n\t\tfor mod in {}; do\n\t\t\tbusybox insmod /gki-mods/$mod || echo \"[qp-a17] insmod $mod failed\" >/dev/ttyS0\n\t\tdone\n\tfi\n",
        REQUIRED_GKI612_MODULES.join(" ")
    );
    Ok(script
        .replacen(dev, &load, 1)
        .replacen(marker, &format!("{INIT}\n{marker}"), 1))
}

/// Build only the local controller backend from the verified BlueZ sources.
fn compile_vhci(archive: &Path, work: &Path, out: &Path) -> QemuResult<()> {
    let src = work.join("bluez");
    fs::create_dir(&src)?;
    run_checked(
        Command::new(require_tool("bsdtar")?)
            .args(["--strip-components", "1", "-xf"])
            .arg(archive)
            .arg("-C")
            .arg(&src),
        "extract-bluez",
    )?;
    fs::write(src.join("qp_vhci.c"), VHCI)?;
    let cc = require_tool("gcc")
        .or_else(|_| require_tool("cc"))
        .or_else(|_| require_tool("clang"))?;
    let mut compiler = Command::new(cc);
    // Arch installs Mbed TLS 3 alongside other versions.
    if Path::new("/usr/lib/mbedtls3/libmbedcrypto.a").is_file() {
        compiler.args(["-I/usr/include/mbedtls3", "-L/usr/lib/mbedtls3"]);
    }
    run_checked(
        compiler
            .current_dir(src)
            .args([
                "-static",
                "-Os",
                "-s",
                "-ffunction-sections",
                "-fdata-sections",
                "-Wl,--gc-sections",
                "-I.",
                "-Ilib",
                "qp_vhci.c",
                "emulator/vhci.c",
                "emulator/btdev.c",
                "src/shared/util.c",
                "src/shared/ecc.c",
                "src/shared/queue.c",
                "src/shared/io-mainloop.c",
                "src/shared/mainloop.c",
                "src/shared/timeout-mainloop.c",
                "src/shared/mainloop-notify.c",
                "lib/bluetooth/bluetooth.c",
                "-lmbedcrypto",
                "-o",
            ])
            .arg(out),
        "compile-qp-vhci",
    )
}

fn build_a17_gki612_initrd(
    paths: &AppPaths,
    work: &Path,
    tmp: &Path,
    bluez: &Path,
) -> QemuResult<()> {
    let root = unpack_gki(
        work,
        &paths.a17_base_initrd(),
        &paths.a17_modules(),
        &REQUIRED_GKI612_MODULES,
    )?;
    let mods = root.join("gki-mods");
    compile_vhci(bluez, work, &mods.join("qp_vhci"))?;
    fs::write(mods.join("compat.rc"), COMPAT_RC)?;
    let rt = mods.join("rt");
    fs::create_dir(&rt)?;
    fs::write(mods.join("wallpaper.sh"), QP_WALLPAPER_SCRIPT)?;
    fs::write(mods.join("props.sh"), PROPS)?;
    fs::write(mods.join("adb_off.rc"), ADB_OFF)?;
    fs::write(
        mods.join("qp_boot.rc"),
        QP_BOOT_RC
            .replace("/data/local/tmp/", "/system/etc/.qp_rt/")
            .replace(
                "on property:sys.boot_completed=1",
                "on property:sys.qp.compat_ready=1",
            ),
    )?;
    fs::write(mods.join("profile.sh"), profile_script(37))?;
    fs::write(
        rt.join("qp_proc_spoof.sh"),
        format!("{PROC}\n{QP_PROC_SPOOF_SCRIPT}"),
    )?;
    fs::write(rt.join("compat.sh"), COMPAT)?;
    fs::write(rt.join("qp_post_boot.sh"), POST)?;
    fs::write(rt.join("qp_poweroff.sh"), QP_POWEROFF_SCRIPT)?;
    fs::write(
        rt.join("qp_fg_watch.sh"),
        QP_FG_WATCH_SCRIPT.replace(
            "/data/local/tmp/qp_apk_label",
            "/system/etc/.qp_rt/qp_apk_label",
        ),
    )?;
    compile_qp_vk_shim("x86_64-linux-android37", &mods.join("vulkan.adreno64.so"))?;
    // Launcher3QuickStep has the expected package name but reports STATE_NO_IDMAP
    // for the A13 launcher overlay. Settings and framework both have valid idmaps.
    for (name, apk) in [
        ("Settings", QP_OVERLAY_SETTINGS_APK),
        ("Framework", QP_OVERLAY_FRAMEWORK_APK),
    ] {
        fs::write(mods.join(format!("QemuPlay{name}Overlay.apk")), apk)?;
    }
    fs::write(mods.join("QemuPlayIME.apk"), QP_IME_APK)?;
    compile_qp_apk_label(&rt.join("qp_apk_label"))?;
    compile_qp_wallpaper_gen(&mods.join("qp_wallpaper_gen"))?;
    compile_static_c_helper(
        "qp_binpatch.c",
        BINPATCH,
        &mods.join("qp_binpatch"),
        "qp_binpatch",
    )?;
    fs::write(mods.join("qp_emblem.png"), QP_EMBLEM_PNG)?;
    fs::write(mods.join("qp_bootanimation.zip"), QP_BOOTANIMATION_ZIP)?;
    let init = root.join("init");
    fs::write(&init, patch_init(&fs::read_to_string(&init)?)?)?;
    pack_dir_to_cpio_gzip(&root, &require_tool("cpio")?, &require_tool("gzip")?, tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compat_restarts_only_after_package_state_is_saved_and_keeps_driver_choices() {
        let work = tempfile::tempdir().unwrap();
        let base = work.path();
        let script = COMPAT
            .replace("/data/system/", "./")
            .replace("/system/etc/permissions/", "./")
            .replace("/sys/class/bluetooth/hci0", ".")
            .replace("/dev/ttyS0", "./serial");
        let run = |record: &str| {
            let result = Command::new("sh")
                .current_dir(base)
                .env("RECORD", record)
                .arg("-c")
                .arg(format!(
                    r#"
                    pm() {{
                        case "$1" in
                            default-state|has-feature) return 0 ;;
                            list) echo package:com.android.bluetooth ;;
                            *) return 1 ;;
                        esac
                    }}
                    abx2xml() {{ echo "$RECORD"; }}
                    sleep() {{ :; }}
                    setprop() {{ echo "$*"; }}
                    settings() {{
                        case "$1" in
                            get) cat "$3" ;;
                            put) echo "$4" > "$3" ;;
                            *) return 1 ;;
                        esac
                    }}
                    {script}
                    "#
                ))
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            String::from_utf8(result.stdout).unwrap()
        };
        let pkgs = base.join("angle_gl_driver_selection_pkgs");
        let values = base.join("angle_gl_driver_selection_values");
        fs::write(&pkgs, "com.example.other").unwrap();
        fs::write(&values, "angle").unwrap();
        let migration = base.join("qp_bt_migration.xml");
        fs::write(&migration, "").unwrap();
        assert_eq!(
            run(r#"<pkg name="com.android.bluetooth" enabled="2" />"#),
            "sys.qp.compat_ready 1\n"
        );
        assert!(migration.exists());
        assert!(!base.join("qp_vhci_ready").exists());
        assert_eq!(
            run(r#"<pkg name="com.android.bluetooth" />"#),
            "sys.boot_completed 0\nctl.restart zygote\n"
        );
        assert!(!migration.exists());
        assert_eq!(run(""), "sys.qp.compat_ready 1\n");
        assert!(base.join("qp_vhci_ready").exists());
        assert_eq!(
            fs::read_to_string(&pkgs).unwrap(),
            "com.example.other,com.fingersoft.hcr2\n"
        );
        assert_eq!(fs::read_to_string(&values).unwrap(), "angle,native\n");
        fs::write(&values, "angle,angle").unwrap();
        assert_eq!(run(""), "sys.qp.compat_ready 1\n");
        assert_eq!(fs::read_to_string(&values).unwrap(), "angle,angle");
    }

    #[test]
    fn boot_scripts_and_vendor_identity() {
        for script in [INIT, PROPS, PROC, POST, COMPAT, &profile_script(37)] {
            assert!(Command::new("sh")
                .args(["-n", "-c", script])
                .status()
                .unwrap()
                .success());
        }
        let work = tempfile::tempdir().unwrap();
        let base = work.path();
        let vendor = "system/vendor/build.prop";
        let paths = [
            "system/build.prop",
            vendor,
            "system/product/etc/build.prop",
            "system/system_ext/etc/build.prop",
            "system/system_dlkm/etc/build.prop",
            "system/vendor/odm/etc/build.prop",
            "system/vendor/odm_dlkm/etc/build.prop",
            "system/vendor/vendor_dlkm/etc/build.prop",
        ];
        for path in paths {
            let file = base.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "ro.product.vendor.device=x86_64_tablet\nro.board.platform=android-x86\nro.hardware.vulkan=virtio\nro.vendor.build.tags=test-keys\nro.build.version.release=old\n").unwrap();
        }
        let script = PROPS
            .replace("/tmp/qp_device.prop", "./device.prop")
            .replace("/dev/.qp_s/", "./")
            .replace("/proc/cmdline", "/dev/null");
        // Exercise the real awk merge in a temporary tree without touching a mount.
        let status = Command::new("sh")
            .current_dir(base)
            .arg("-c")
            .arg(format!(
                r#"
                qp_fail() {{ exit 1; }}
                busybox() {{ "$@"; }}
                mount() {{ cp "$2" "$3"; }}
                QP_TARGET_FPS=1000
                {script}
            "#
            ))
            .status()
            .unwrap();
        assert!(status.success());
        for path in paths {
            let props = fs::read_to_string(base.join(path)).unwrap();
            assert!(props.contains("ro.vendor.build.tags=release-keys\n"));
            assert!(props.contains("ro.build.version.release=17\n"));
        }
        let props = fs::read_to_string(base.join(vendor)).unwrap();
        for line in [
            "ro.product.vendor.device=x86_64_tablet",
            "ro.board.platform=android-x86",
            "ro.hardware.vulkan=virtio",
            "ro.debuggable=0",
            "ro.adb.secure=1",
            "ro.surface_flinger.game_default_frame_rate_override=1000",
            "ro.input.resampling=0",
            "ro.sf.disable_blurs=1",
            "dalvik.vm.usejitprofiles=true",
            "ro.lmk.use_psi=true",
        ] {
            assert!(props.lines().any(|s| s == line), "{line}");
        }
        assert!(!props.contains("ro.hardware.vulkan=adreno"));
        assert!(INIT.contains("losetup --direct-io=on"));
        for needle in [
            "set-fixed-performance-mode-enabled true",
            "window_animation_scale 0",
            "animator_duration_scale 0.1",
            "show_ime_with_hard_keyboard 0",
            "com.qemuplay.ime/.HostKeyboardService",
            ".qp_debloat_a17_v1",
            "trust_warnings",
            "navbar.gestural",
            "stop thermal-daemon",
            "cached_apps_freezer enabled",
            "/dev/cpuctl/top-app/cpu.shares",
            "/dev/cpuctl/background/cpu.shares",
            "echo \"${_bg_start}-${_last}\" > /dev/cpuset/background/cpus",
            "/proc/irq/${_irq}/smp_affinity",
            "echo fq > /proc/sys/net/core/default_qdisc",
            "echo bbr > /proc/sys/net/ipv4/tcp_congestion_control",
        ] {
            assert!(POST.contains(needle), "missing in A17 post_boot.sh: {needle}");
        }
    }

    #[test]
    fn generated_image_cache_rejects_truncation_and_stale_inputs() {
        let work = tempfile::tempdir().unwrap();
        let image = work.path().join("bridge.img");
        let temp = work.path().join("build");
        fs::create_dir(&temp).unwrap();
        let tmp = temp.join("image");
        fs::write(&tmp, "image").unwrap();
        publish(&tmp, &image, A17_BRIDGE_STAMP, "a").unwrap();
        assert!(current(&image, A17_BRIDGE_STAMP, "a"));
        assert!(!current(&image, A17_BRIDGE_STAMP, "b"));
        fs::write(&image, "x").unwrap();
        assert!(!current(&image, A17_BRIDGE_STAMP, "a"));
    }

    #[test]
    fn gapps_payload_excludes_setup_but_preserves_play_store() {
        assert!(include_gapp(Path::new(
            "system/product/priv-app/Phonesky/Phonesky.apk"
        )));
        for path in [
            "META-INF/x",
            "system/addon.d/run.sh",
            "system/system_ext/priv-app/SetupWizard/x.apk",
            "system/product/overlay/GmsSetupWizardOverlay.apk",
            "system/product/app/GoogleCalendarSyncAdapter/GoogleCalendarSyncAdapter.apk",
            "system/product/app/GoogleContactsSyncAdapter/GoogleContactsSyncAdapter.apk",
            "system/product/app/PrebuiltExchange3Google/PrebuiltExchange3Google.apk",
            "system/product/priv-app/AndroidAutoStub/AndroidAutoStub.apk",
        ] {
            assert!(!include_gapp(Path::new(path)));
        }
    }
}
